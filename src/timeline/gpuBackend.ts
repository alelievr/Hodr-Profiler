// WebGPU scene backend: everything per trace lives in GPU storage buffers uploaded once; a frame writes one
// 80-byte uniform (view transform, highlights, selection) and encodes a single render pass with ≤ 8 draws
// (static rects, one per visible range kind, lane rects, lane lines, veils). Row toggles only re-upload the tiny
// per-row (y, h) buffer: instances refer to row slots, never to positions.

import type { CategoryChange, FrameParams, SceneBackend } from "./backend.ts";
import {
  barWords,
  buildCategoryVeils,
  buildLaneInstances,
  buildStaticInstances,
  CAT_DESC_BYTES,
  CAT_DESC_STRIDE,
  CAT_KIND,
  COLORS,
  packCatDescs,
  packStallBarsGpu,
  planCategoryDraws,
  splitTime,
  WORDS,
  type CatDraw,
  type LaneInput,
  type StaticInstances,
} from "./instances.ts";
import { CAT_WGSL, LINE_WGSL, RECT_WGSL } from "./gpuShaders.ts";
import { RANGE_ROW_KIND, type Row, type TimelineModel } from "./model.ts";
import { emptyCategoryScene, envSeries, type CategoryScene } from "./categories.ts";
import { visibleRange } from "./spans.ts";

const STRIDE = WORDS * 4;
const UNIFORM_BYTES = 80;

interface DynBuffer {
  buf: GPUBuffer;
  bytes: number;
}

export class GpuBackend implements SceneBackend {
  readonly kind = "webgpu";
  gpuMs: number | null = null;

  private ctx: GPUCanvasContext | null = null;
  private format: GPUTextureFormat;
  private rectPipeline: GPURenderPipeline;
  private linePipeline: GPURenderPipeline;
  private layout: GPUBindGroupLayout;
  private uniform: GPUBuffer;
  private uniformData = new ArrayBuffer(UNIFORM_BYTES);
  private uI32 = new Int32Array(this.uniformData);
  private uU32 = new Uint32Array(this.uniformData);
  private uF32 = new Float32Array(this.uniformData);
  private rowsBuf: DynBuffer;
  private rowsKey: { rows: Row[] | null; dpr: number } = { rows: null, dpr: 0 };
  private staticBuf: DynBuffer;
  private laneRectBuf: DynBuffer;
  private laneLineBuf: DynBuffer;
  private staticGroup!: GPUBindGroup;
  private laneRectGroup!: GPUBindGroup;
  private laneLineGroup!: GPUBindGroup;
  private model: TimelineModel | null = null;
  private stat: StaticInstances | null = null;
  private laneRects = 0;
  private laneLines = 0;
  private lanes: LaneInput[] = [];
  // categories
  private catPipeline: GPURenderPipeline;
  private catLayout: GPUBindGroupLayout;
  private catScene: CategoryScene = emptyCategoryScene();
  private catDraws: CatDraw[] = [];
  private catDescBuf: GPUBuffer;
  private catDescBytes = 0;
  private catTabBuf: DynBuffer;
  /** Envelope buffer per category index (bars categories bind barsBuf instead). */
  private catEnv: DynBuffer[] = [];
  private catGroups: GPUBindGroup[] = [];
  private barsBuf: DynBuffer;
  private barsWords = 0;
  private barsUploaded: CategoryScene["bars"] = null;
  private catVeilBuf: DynBuffer;
  private catVeilGroup!: GPUBindGroup;
  private catVeils = 0;
  private width = 1;
  private height = 1;
  private destroyed = false;
  // timestamp queries (optional)
  private querySet: GPUQuerySet | null = null;
  private resolveBuf: GPUBuffer | null = null;
  private readBufs: GPUBuffer[] = [];

  /** Returns null when WebGPU is unavailable; never touches the canvas in that case. */
  static async create(canvas: HTMLCanvasElement, onLost: () => void): Promise<GpuBackend | null> {
    const gpu = (navigator as Navigator & { gpu?: GPU }).gpu;
    if (!gpu) return null;
    try {
      const adapter = await gpu.requestAdapter({ powerPreference: "high-performance" });
      if (!adapter) return null;
      const features: GPUFeatureName[] = adapter.features.has("timestamp-query") ? ["timestamp-query"] : [];
      const device = await adapter.requestDevice({ requiredFeatures: features });
      device.addEventListener("uncapturederror", (e) => console.error("timeline WebGPU error:", (e as GPUUncapturedErrorEvent).error.message));
      // build and validate everything before touching the canvas: on failure the caller can still get a 2D context
      device.pushErrorScope("validation");
      const b = new GpuBackend(device);
      const err = await device.popErrorScope();
      if (err) {
        console.error("timeline: WebGPU pipeline creation failed, using Canvas2D:", err.message);
        device.destroy();
        return null;
      }
      const ctx = canvas.getContext("webgpu");
      if (!ctx) {
        device.destroy();
        return null;
      }
      b.attach(ctx);
      device.lost.then(() => {
        if (!b.destroyed) onLost();
      });
      return b;
    } catch (e) {
      console.warn("timeline: WebGPU init failed, using Canvas2D", e);
      return null;
    }
  }

  private constructor(private device: GPUDevice) {
    const format = (this.format = navigator.gpu.getPreferredCanvasFormat());

    this.layout = device.createBindGroupLayout({
      entries: [
        { binding: 0, visibility: GPUShaderStage.VERTEX | GPUShaderStage.FRAGMENT, buffer: { type: "uniform" } },
        { binding: 1, visibility: GPUShaderStage.VERTEX, buffer: { type: "read-only-storage" } },
        { binding: 2, visibility: GPUShaderStage.VERTEX, buffer: { type: "read-only-storage" } },
      ],
    });
    const pipelineLayout = device.createPipelineLayout({ bindGroupLayouts: [this.layout] });
    const blend: GPUBlendState = {
      color: { srcFactor: "one", dstFactor: "one-minus-src-alpha", operation: "add" },
      alpha: { srcFactor: "one", dstFactor: "one-minus-src-alpha", operation: "add" },
    };
    const mk = (code: string, label: string) => {
      const module = device.createShaderModule({ code, label });
      return device.createRenderPipeline({
        label,
        layout: pipelineLayout,
        vertex: { module, entryPoint: "vs" },
        fragment: { module, entryPoint: "fs", targets: [{ format, blend }] },
        primitive: { topology: "triangle-list" },
      });
    };
    this.rectPipeline = mk(RECT_WGSL, "timeline-rects");
    this.linePipeline = mk(LINE_WGSL, "timeline-lines");
    this.catLayout = device.createBindGroupLayout({
      entries: [
        { binding: 0, visibility: GPUShaderStage.VERTEX, buffer: { type: "uniform", hasDynamicOffset: true, minBindingSize: CAT_DESC_BYTES } },
        { binding: 1, visibility: GPUShaderStage.VERTEX, buffer: { type: "read-only-storage" } },
        { binding: 2, visibility: GPUShaderStage.VERTEX, buffer: { type: "read-only-storage" } },
      ],
    });
    {
      const module = device.createShaderModule({ code: CAT_WGSL, label: "timeline-categories" });
      this.catPipeline = device.createRenderPipeline({
        label: "timeline-categories",
        layout: device.createPipelineLayout({ bindGroupLayouts: [this.layout, this.catLayout] }),
        vertex: { module, entryPoint: "vs" },
        fragment: { module, entryPoint: "fs", targets: [{ format, blend }] },
        primitive: { topology: "triangle-list" },
      });
    }
    this.uniform = device.createBuffer({ size: UNIFORM_BYTES, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST });
    const storage = (bytes: number): DynBuffer => ({
      buf: device.createBuffer({ size: bytes, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST }),
      bytes,
    });
    this.rowsBuf = storage(256 * 8);
    this.staticBuf = storage(STRIDE * 16);
    this.laneRectBuf = storage(STRIDE * 16);
    this.laneLineBuf = storage(STRIDE * 16);
    this.catTabBuf = storage(256);
    this.barsBuf = storage(256);
    this.catVeilBuf = storage(STRIDE * 16);
    this.catDescBytes = CAT_DESC_STRIDE * 16;
    this.catDescBuf = device.createBuffer({ size: this.catDescBytes, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST });
    this.rebind();

    if (device.features.has("timestamp-query")) {
      this.querySet = device.createQuerySet({ type: "timestamp", count: 2 });
      this.resolveBuf = device.createBuffer({ size: 16, usage: GPUBufferUsage.QUERY_RESOLVE | GPUBufferUsage.COPY_SRC });
      for (let i = 0; i < 3; i++) this.readBufs.push(device.createBuffer({ size: 16, usage: GPUBufferUsage.MAP_READ | GPUBufferUsage.COPY_DST }));
    }
  }

  private attach(ctx: GPUCanvasContext): void {
    this.ctx = ctx;
    ctx.configure({ device: this.device, format: this.format, alphaMode: "opaque" });
  }

  private group(buf: GPUBuffer): GPUBindGroup {
    return this.device.createBindGroup({
      layout: this.layout,
      entries: [
        { binding: 0, resource: { buffer: this.uniform } },
        { binding: 1, resource: { buffer: this.rowsBuf.buf } },
        { binding: 2, resource: { buffer: buf } },
      ],
    });
  }

  private rebind(): void {
    this.staticGroup = this.group(this.staticBuf.buf);
    this.laneRectGroup = this.group(this.laneRectBuf.buf);
    this.laneLineGroup = this.group(this.laneLineBuf.buf);
    this.catVeilGroup = this.group(this.catVeilBuf.buf);
    this.rebindCats();
  }

  private rebindCats(): void {
    const scene = this.catScene;
    this.catGroups = scene.cats.map((c, i) => {
      const env = c.kind === "actionBars" ? this.barsBuf : this.catEnv[i];
      return this.device.createBindGroup({
        layout: this.catLayout,
        entries: [
          { binding: 0, resource: { buffer: this.catDescBuf, offset: 0, size: CAT_DESC_BYTES } },
          { binding: 1, resource: { buffer: env.buf } },
          { binding: 2, resource: { buffer: this.catTabBuf.buf } },
        ],
      });
    });
  }

  private storageBuf(bytes: number): DynBuffer {
    return { buf: this.device.createBuffer({ size: bytes, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST }), bytes };
  }

  setCategories(scene: CategoryScene, change: CategoryChange): void {
    this.catScene = scene;
    let rebind = false;
    let descs = false;
    if (change.bars && scene.bars !== this.barsUploaded) {
      this.barsUploaded = scene.bars;
      if (scene.bars && this.model) {
        const words = packStallBarsGpu(scene.bars, this.model.actions);
        rebind = this.upload(this.barsBuf, words) || rebind;
        this.barsWords = barWords(scene.bars.typeCount);
      }
    }
    if (change.layout || change.bars) {
      while (this.catEnv.length < scene.cats.length) this.catEnv.push(this.storageBuf(256));
      const plan = planCategoryDraws(scene);
      this.catDraws = plan.draws;
      this.upload(this.catTabBuf, plan.table);
      const need = Math.max(1, plan.draws.length) * CAT_DESC_STRIDE;
      if (need > this.catDescBytes) {
        this.catDescBuf.destroy();
        this.catDescBytes = Math.max(need, this.catDescBytes * 2);
        this.catDescBuf = this.device.createBuffer({ size: this.catDescBytes, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST });
      }
      rebind = true; // category count, table or desc buffer may have changed
      descs = true;
    }
    if (change.data && change.data.length) {
      for (const i of change.data) {
        const env = scene.data[i];
        if (!env || !this.catEnv[i]) continue;
        const n = Math.min(env.data.length, env.buckets * envSeries(env) * 3);
        if (n > 0) rebind = this.upload(this.catEnv[i], env.data.subarray(0, n)) || rebind;
      }
      descs = true;
    }
    if (descs) this.device.queue.writeBuffer(this.catDescBuf, 0, packCatDescs(this.catDraws, scene.data, this.barsWords));
    const ownData = !!change.data && change.data.some((i) => scene.cats[i]?.ownCoverage);
    if (change.layout || change.gaps || change.bars || ownData) {
      const v = buildCategoryVeils(scene, this.catDraws.length);
      if (this.upload(this.catVeilBuf, v)) this.catVeilGroup = this.group(this.catVeilBuf.buf);
      this.catVeils = v.length / WORDS;
    }
    if (rebind) this.rebindCats();
  }

  /** Category draws for this frame (skips hidden / collapsed / off-screen rows and rows without data). */
  private drawCategories(pass: GPURenderPassEncoder, p: FrameParams): void {
    const scene = this.catScene;
    if (!this.catDraws.length) return;
    let pipelineSet = false;
    const vs = p.view.start;
    const ve = p.view.end;
    this.catDraws.forEach((d, i) => {
      const mode = p.catModes[d.cat];
      if (!mode || mode === "hidden" || (d.catRow >= 0 && mode !== "expanded")) return;
      const row = p.rows[d.row];
      if (!row || row.h <= 0) return;
      const top = row.y - p.scrollY;
      if (top + row.h < 0 || top > p.plot.h) return;
      let count = 0;
      let first = 0;
      if (d.kind === CAT_KIND.bars) {
        const b = scene.bars;
        if (!b || !d.n || b.index.n === 0 || this.barsUploaded !== b) return;
        const [i0, i1] = visibleRange(b.index, vs, ve);
        if (i1 <= i0) return;
        first = i0 * d.n;
        count = (i1 - i0) * d.n;
      } else {
        const env = scene.data[d.cat];
        if (!env || env.buckets <= 0 || d.maxSeries >= envSeries(env)) return;
        count = d.kind === CAT_KIND.lines ? 2 * d.n * env.buckets : d.kind === CAT_KIND.stack ? d.n * env.buckets : env.buckets;
      }
      if (!pipelineSet) {
        pass.setPipeline(this.catPipeline);
        pass.setBindGroup(0, this.staticGroup);
        pipelineSet = true;
      }
      pass.setBindGroup(1, this.catGroups[d.cat], [i * CAT_DESC_STRIDE]);
      pass.draw(6, count, 0, first);
    });
    pass.setPipeline(this.rectPipeline);
    if (this.catVeils > 0) {
      pass.setBindGroup(0, this.catVeilGroup);
      pass.draw(6, this.catVeils, 0, 0);
    }
  }

  /** Upload words, growing (and re-binding) the buffer when needed. */
  private upload(target: DynBuffer, data: ArrayBufferView & { byteLength: number }): boolean {
    let grown = false;
    if (data.byteLength > target.bytes) {
      target.buf.destroy();
      target.bytes = Math.max(data.byteLength, target.bytes * 2);
      target.buf = this.device.createBuffer({ size: target.bytes, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST });
      grown = true;
    }
    if (data.byteLength > 0) this.device.queue.writeBuffer(target.buf, 0, data.buffer, data.byteOffset, data.byteLength);
    return grown;
  }

  setModel(model: TimelineModel | null): void {
    this.model = model;
    this.stat = model ? buildStaticInstances(model) : null;
    if (this.stat && this.upload(this.staticBuf, this.stat.words)) this.rebind();
    this.setLanes(this.lanes);
    this.barsUploaded = null; // bars are packed against the model's action times: the renderer re-sends them
  }

  setLanes(lanes: LaneInput[]): void {
    this.lanes = lanes;
    if (!this.model) {
      this.laneRects = this.laneLines = 0;
      return;
    }
    const li = buildLaneInstances(lanes, this.model.extentNs, this.model.data.metricCoverageEndNs);
    let grown = this.upload(this.laneRectBuf, li.rects);
    grown = this.upload(this.laneLineBuf, li.lines) || grown;
    if (grown) this.rebind();
    this.laneRects = li.rectCount;
    this.laneLines = li.lineCount;
  }

  resize(width: number, height: number): void {
    this.width = Math.max(1, width);
    this.height = Math.max(1, height);
  }

  private updateRows(rows: Row[], dpr: number): void {
    if (this.rowsKey.rows === rows && this.rowsKey.dpr === dpr) return;
    this.rowsKey = { rows, dpr };
    const a = new Float32Array(Math.max(2, rows.length * 2));
    rows.forEach((r, i) => {
      a[i * 2] = r.y * dpr;
      a[i * 2 + 1] = r.h * dpr;
    });
    if (this.upload(this.rowsBuf, a)) this.rebind();
  }

  render(p: FrameParams): void {
    const ctx = this.ctx;
    if (this.destroyed || !ctx) return;
    const canvas = ctx.canvas as HTMLCanvasElement;
    if (canvas.width !== this.width || canvas.height !== this.height) {
      canvas.width = this.width;
      canvas.height = this.height;
    }
    this.updateRows(p.rows, p.dpr);
    const dpr = p.dpr;
    const [hi, lo] = splitTime(p.view.start);
    const plotW = p.plot.w * dpr;
    const scale = plotW / Math.max(p.view.end - p.view.start, 1e-9);
    this.uI32[0] = hi;
    this.uF32[1] = lo;
    this.uF32[2] = scale;
    this.uF32[3] = dpr;
    this.uF32[4] = p.plot.x * dpr;
    this.uF32[5] = p.plot.y * dpr;
    this.uF32[6] = plotW;
    this.uF32[7] = p.plot.h * dpr;
    this.uF32[8] = this.width;
    this.uF32[9] = this.height;
    this.uF32[10] = p.scrollY * dpr;
    this.uU32[11] = (p.highlightPass ?? 0) >>> 0;
    this.uU32[12] = p.highlightPass === null ? 0 : 1;
    this.uU32[13] = (p.selectedAction ?? 0) >>> 0;
    this.uU32[14] = p.selectedAction === null ? 0 : 1;
    this.uU32[15] = (p.highlightRange ?? 0) >>> 0;
    this.uU32[16] = p.highlightRange === null || p.highlightRangeRow < 0 ? 0xffffffff : p.highlightRangeRow;
    this.device.queue.writeBuffer(this.uniform, 0, this.uniformData);

    const timing = this.querySet !== null && this.readBufs.length > 0;
    const enc = this.device.createCommandEncoder();
    const bg = COLORS.background;
    const pass = enc.beginRenderPass({
      colorAttachments: [
        {
          view: ctx.getCurrentTexture().createView(),
          clearValue: { r: bg[0], g: bg[1], b: bg[2], a: 1 },
          loadOp: "clear",
          storeOp: "store",
        },
      ],
      timestampWrites: timing && this.querySet ? { querySet: this.querySet, beginningOfPassWriteIndex: 0, endOfPassWriteIndex: 1 } : undefined,
    });
    const sx = Math.max(0, Math.floor(p.plot.x * dpr));
    const sy = Math.max(0, Math.floor(p.plot.y * dpr));
    const sw = Math.min(this.width - sx, Math.ceil(plotW));
    const sh = Math.min(this.height - sy, Math.ceil(p.plot.h * dpr));
    if (this.stat && sw > 0 && sh > 0) {
      pass.setScissorRect(sx, sy, sw, sh);
      pass.setPipeline(this.rectPipeline);
      pass.setBindGroup(0, this.staticGroup);
      if (this.stat.segA[1] > 0) pass.draw(6, this.stat.segA[1], 0, this.stat.segA[0]);
      // range rows: hidden kinds are not drawn at all (their rows also have h = 0, culled in the shader)
      this.stat.rangeSegs.forEach(([first, count], k) => {
        const rk = RANGE_ROW_KIND[k];
        if (count > 0 && rk && p.rowVisibility[rk]) pass.draw(6, count, 0, first);
      });
      if (this.laneRects > 0) {
        pass.setBindGroup(0, this.laneRectGroup);
        pass.draw(6, this.laneRects, 0, 0);
      }
      if (this.laneLines > 0) {
        pass.setPipeline(this.linePipeline);
        pass.setBindGroup(0, this.laneLineGroup);
        pass.draw(6, this.laneLines, 0, 0);
        pass.setPipeline(this.rectPipeline);
      }
      this.drawCategories(pass, p);
      if (this.stat.segB[1] > 0) {
        pass.setBindGroup(0, this.staticGroup);
        pass.draw(6, this.stat.segB[1], 0, this.stat.segB[0]);
      }
    }
    pass.end();
    let readBuf: GPUBuffer | undefined;
    if (timing && this.querySet && this.resolveBuf) {
      readBuf = this.readBufs.pop();
      if (readBuf) {
        enc.resolveQuerySet(this.querySet, 0, 2, this.resolveBuf, 0);
        enc.copyBufferToBuffer(this.resolveBuf, 0, readBuf, 0, 16);
      }
    }
    this.device.queue.submit([enc.finish()]);
    if (readBuf) {
      const rb = readBuf;
      rb.mapAsync(GPUMapMode.READ).then(
        () => {
          if (this.destroyed) return;
          const t = new BigUint64Array(rb.getMappedRange());
          const ns = Number(t[1] - t[0]);
          rb.unmap();
          if (ns >= 0 && ns < 1e9) this.gpuMs = ns / 1e6;
          this.readBufs.push(rb);
        },
        () => {},
      );
    }
  }

  destroy(): void {
    if (this.destroyed) return;
    this.destroyed = true;
    try {
      this.ctx?.unconfigure();
    } catch {
      /* ignore */
    }
    this.device.destroy();
  }
}
