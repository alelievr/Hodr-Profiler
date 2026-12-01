//! The GPU workload: case definitions per group, chain construction, K calibration and the measured
//! rounds that GPU Trace captures. Every measured dispatch is wrapped in a debug-utils label
//! `M|<case id>|r<round>` and separated from its neighbours by memory-idle spin dispatches.
use crate::vk::{Bind, Buffer, Gpu, Image, Pipeline, Timestamps};
use anyhow::{Context, Result, bail};
use ash::vk;
use serde::Serialize;
use std::path::PathBuf;

pub const KB: u64 = 1024;
pub const MB: u64 = 1024 * KB;
pub const GB: u64 = 1024 * MB;
const LINE: u64 = 128;
const SPIN_CYCLES: u32 = 80_000; // ~40 us at the 2 GHz base clock
const RESULT_SLOTS: u64 = 4096;

/// Global-load latency sweep (footprint = working set, one node per 128 B line). Index = word slot.
pub const GLOBAL_SIZES: [u64; 32] = [
    4 * KB, 8 * KB, 16 * KB, 24 * KB, 32 * KB, 48 * KB, 64 * KB, 80 * KB, 96 * KB, 112 * KB, 128 * KB, 160 * KB, 192 * KB, 256 * KB,
    384 * KB, 512 * KB, MB, 2 * MB, 4 * MB, 8 * MB, 16 * MB, 32 * MB, 48 * MB, 64 * MB, 80 * MB, 96 * MB, 112 * MB, 128 * MB,
    256 * MB, 512 * MB, GB, 2 * GB,
];
/// Cold (L2 flushed, never-revisited) global spans: VRAM latency vs span, exposes the TLB reach.
pub const COLD_SIZES: [u64; 10] = [MB, 4 * MB, 16 * MB, 64 * MB, 128 * MB, 256 * MB, 512 * MB, GB, 2 * GB, 3 * GB];
/// Texture latency sweep (cache footprint = nodes x 128 B, one node per 8x8-texel block, each size in
/// its own region of the image, see `tex_layout`).
pub const TEX_SIZES: [u64; 16] =
    [4 * KB, 8 * KB, 16 * KB, 24 * KB, 32 * KB, 48 * KB, 64 * KB, 96 * KB, 128 * KB, 192 * KB, 256 * KB, MB, 8 * MB, 32 * MB, 64 * MB, 256 * MB];
pub const TEX_COLD_SIZES: [u64; 2] = [64 * MB, 256 * MB];
pub const SHARED_SIZES: [u64; 3] = [4 * KB, 16 * KB, 48 * KB];
pub const CONST_SIZES: [u64; 7] = [KB, 2 * KB, 4 * KB, 8 * KB, 16 * KB, 32 * KB, 64 * KB];
const TEX_W: u32 = 16384;
const TEX_H: u32 = 12800;

pub const GROUPS: [&str; 9] = ["lat_global", "lat_misc", "lat_tex_a", "lat_tex_b", "bw", "bw_l1", "bw_l2", "bw_vram", "pipes"];

include!(concat!(env!("OUT_DIR"), "/bw_ld_variants.rs"));

#[derive(Clone, Serialize)]
pub struct CaseInfo {
    pub id: String,
    pub group: String,
    /// "latency" | "bandwidth" | "pipe"
    pub kind: String,
    /// global_ld | global_ld_rw | tex_fetch | tex_nearest | tex_linear | shared_ld | const_ld |
    /// bw_global_128 | bw_global_strided | bw_shared_128 | bw_shared_32 | bw_tex_fetch_rgba32f | bw_tex_linear_rgba8
    pub access: String,
    /// Bandwidth kernel variant (bw_ld: w<width words>_u<loads per iteration>_<qualifiers>, mode,
    /// workgroups per SM); empty for the other kernels.
    pub variant: String,
    /// "warm" (L2 pre-warmed, L1 warmed in-kernel when small), "cold" (L2 flushed, chain never revisited), "stream"
    pub mode: String,
    pub footprint_bytes: u64,
    pub span_bytes: u64,
    pub nodes: u64,
    pub iters: u32,
    pub warm_n: u32,
    pub workgroups: u32,
    pub threads: u64,
    /// Bandwidth cases: bytes requested by the shader per loop iteration (all threads).
    pub bytes_per_iter: u64,
    /// Bandwidth cases: 32 B sectors touched per loop iteration (all threads).
    pub sectors_per_iter: u64,
    /// Pipe cases: warp-level source operations per loop iteration (all warps; shaders/pipe.comp runs 128 per
    /// thread per iteration). The SASS they compile to is read from the trace (instruction mix).
    #[serde(default)]
    pub ops_per_iter: u64,
    pub pre_op: String,
    pub expected_level: String,
    pub bank_conflict_ways: u32,
    pub start: u32,
    pub expected_final: u32,
}

#[derive(Clone, Copy)]
enum ChainKind {
    Global { slot: u32 },
    Tex { gw: u32, origin: u32, seed: u32 },
    Shared,
    Const,
}

struct PreOp {
    pipe: usize,
    set: vk::DescriptorSet,
    pc: [u32; 8],
    groups: u32,
    label: String,
}

struct Case {
    info: CaseInfo,
    pipe: usize,
    set: vk::DescriptorSet,
    pc: [u32; 8],
    pre: Vec<PreOp>,
    chain: Option<(ChainKind, std::sync::Arc<Vec<u32>>)>,
    /// Upper bound for iters (cold chains must not revisit; VRAM streams read once).
    max_iters: u32,
}

#[derive(Serialize)]
pub struct Measurement {
    pub case: String,
    pub round: u32,
    pub order: u32,
    pub label: String,
    pub ts_ns: f64,
    pub cycles: u64,
    pub cycles_per_iter: f64,
    pub start: u32,
    pub final_value: u32,
    pub expected_final: u32,
    pub ok: bool,
    pub sm_id: u32,
    pub warp_id: u32,
}

#[derive(Serialize)]
pub struct CalibrationPoint {
    pub case: String,
    pub k1: u32,
    pub d1_ns: f64,
    pub k2: u32,
    pub d2_ns: f64,
    pub ns_per_iter: f64,
    pub chosen_iters: u32,
}

#[derive(Serialize)]
pub struct RunOutput {
    pub tool: String,
    pub group: String,
    pub device: serde_json::Value,
    pub pre_submits: Option<u32>,
    pub setup_submits: u32,
    pub rounds: u32,
    pub target_ms: f64,
    pub spin_cycles: u32,
    pub cuda_context: bool,
    pub cases: Vec<CaseInfo>,
    pub calibration: Vec<CalibrationPoint>,
    pub measurements: Vec<Measurement>,
    pub complete: bool,
}

pub struct RunOptions {
    pub group: String,
    pub rounds: u32,
    pub pre_submits: Option<u32>,
    pub target_ms: f64,
    pub out: PathBuf,
    pub tail_s: u64,
    /// Hold a CUDA context for the whole run (CUDA P2 memory clock, like Vulkan+CUDA apps).
    pub cuda_context: bool,
}

// ---------------------------------------------------------------------------------------------
// chains

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        ((self.next() as u128 * n as u128) >> 64) as u64
    }
}

/// Uniformly random single cycle over n nodes (Sattolo): next[i] = successor of node i.
fn sattolo(n: usize, seed: u64) -> Vec<u32> {
    let mut a: Vec<u32> = (0..n as u32).collect();
    let mut rng = Rng(seed);
    for i in (1..n).rev() {
        let j = rng.below(i as u64) as usize;
        a.swap(i, j);
    }
    a
}

fn walk(perm: &[u32], start: u32, k: u32) -> u32 {
    let mut i = start;
    for _ in 0..k {
        i = perm[i as usize];
    }
    i
}

fn tex_grid(nodes: u64) -> u32 {
    let s = (nodes as f64).sqrt().ceil() as u64;
    s.next_power_of_two().max(1) as u32
}

/// Same as quad_of / tex_coord in shaders/common.glsl.
fn quad_of(n: u32, seed: u32) -> u32 {
    let mut h = n.wrapping_mul(0x9E3779B1) ^ seed;
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B3C6D);
    h ^= h >> 12;
    h & 15
}

fn tex_coord(n: u32, seed: u32, gw: u32, origin: u32) -> (u32, u32) {
    let q = quad_of(n, seed);
    let gx = (origin & 0xffff) + n % gw;
    let gy = (origin >> 16) + n / gw;
    (gx * 8 + 2 * (q & 3), gy * 8 + 2 * (q >> 2))
}

/// Region of every TEX_SIZES case, in 8x8-texel blocks: (width gw, origin x | y << 16), shelf-packed
/// (largest first) into the TEX_W x TEX_H image. Regions are disjoint, so cases never share blocks.
fn tex_layout() -> Vec<(u32, u32)> {
    let max_w = TEX_W / 8;
    let mut order: Vec<usize> = (0..TEX_SIZES.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(TEX_SIZES[i]));
    let mut out = vec![(0, 0); TEX_SIZES.len()];
    let (mut x, mut y, mut shelf_h) = (0u32, 0u32, 0u32);
    for i in order {
        let n = TEX_SIZES[i] / LINE;
        let gw = tex_grid(n);
        let rows = n.div_ceil(gw as u64) as u32;
        if x + gw > max_w {
            y += shelf_h;
            x = 0;
            shelf_h = 0;
        }
        out[i] = (gw, x | (y << 16));
        x += gw;
        shelf_h = shelf_h.max(rows);
        assert!((y + rows) * 8 <= TEX_H, "texture layout does not fit");
    }
    out
}

fn encode(kind: ChainKind, node: u32) -> u32 {
    match kind {
        ChainKind::Global { slot } => node * 32 + slot,
        ChainKind::Tex { gw, origin, seed } => {
            let (x, y) = tex_coord(node, seed, gw, origin);
            x | (y << 16)
        }
        ChainKind::Shared => node,
        ChainKind::Const => node * 4,
    }
}

// ---------------------------------------------------------------------------------------------
// group construction

const P_LAT_GLOBAL: usize = 0;
const P_LAT_GLOBAL_RW: usize = 1;
const P_TEX_FETCH: usize = 2;
const P_TEX_SAMPLE: usize = 3;
const P_SHARED: usize = 4;
const P_CONST: usize = 5;
const P_SPIN: usize = 6;
const P_SCATTER_G: usize = 7;
const P_SCATTER_T: usize = 8;
const P_FILL: usize = 9;
const P_BW_GLOBAL: usize = 10;
const P_BW_SH_V4: usize = 11;
const P_BW_SH_U32: usize = 12;
const P_BW_TEX: usize = 13;
/// First pipeline of the shaders/bw_ld.comp variants (BW_LD order).
const P_BW_LD0: usize = 14;

/// Pipeline of a shaders/pipe.comp variant ("ffma_u16"; after the bw_ld variants).
fn op_pipe(op: &str) -> Result<usize> {
    PIPE_OPS.iter().position(|(n, _)| *n == op).map(|i| P_BW_LD0 + BW_LD.len() + i).with_context(|| format!("no pipe.comp operation {op}"))
}

fn ld_pipe(variant: &str) -> Result<usize> {
    BW_LD.iter().position(|(n, _)| *n == format!("bw_ld_{variant}")).map(|i| P_BW_LD0 + i).with_context(|| format!("no bw_ld variant {variant}"))
}

macro_rules! spv {
    ($n:literal) => {
        include_bytes!(concat!(env!("OUT_DIR"), "/", $n, ".spv")).as_slice()
    };
}

fn pipelines(gpu: &Gpu) -> Result<Vec<Pipeline>> {
    use vk::DescriptorType as D;
    let sb = D::STORAGE_BUFFER;
    let res = (7, sb);
    let mut v = vec![
        gpu.pipeline("memcal_lat_global", spv!("lat_global"), &[(0, sb), res])?,
        gpu.pipeline("memcal_lat_global_rw", spv!("lat_global_rw"), &[(0, sb), res])?,
        gpu.pipeline("memcal_lat_tex_fetch", spv!("lat_tex_fetch"), &[(0, D::COMBINED_IMAGE_SAMPLER), res])?,
        gpu.pipeline("memcal_lat_tex_sample", spv!("lat_tex_sample"), &[(0, D::COMBINED_IMAGE_SAMPLER), res])?,
        gpu.pipeline("memcal_lat_shared", spv!("lat_shared"), &[(0, sb), res])?,
        gpu.pipeline("memcal_lat_const", spv!("lat_const"), &[(0, D::UNIFORM_BUFFER), res])?,
        gpu.pipeline("memcal_spin", spv!("spin"), &[res])?,
        gpu.pipeline("memcal_scatter_global", spv!("scatter_global"), &[(0, sb), (1, sb)])?,
        gpu.pipeline("memcal_scatter_tex", spv!("scatter_tex"), &[(0, D::STORAGE_IMAGE), (1, D::STORAGE_IMAGE), (2, sb)])?,
        gpu.pipeline("memcal_fill", spv!("fill"), &[(0, sb)])?,
        gpu.pipeline("memcal_bw_global", spv!("bw_global"), &[(0, sb), (1, sb), res])?,
        gpu.pipeline("memcal_bw_shared_v4", spv!("bw_shared_v4"), &[res])?,
        gpu.pipeline("memcal_bw_shared_u32", spv!("bw_shared_u32"), &[res])?,
        gpu.pipeline("memcal_bw_tex", spv!("bw_tex"), &[(0, D::COMBINED_IMAGE_SAMPLER), res])?,
    ];
    for (name, spv) in BW_LD {
        v.push(gpu.pipeline(&format!("memcal_{name}"), spv, &[(0, sb), res])?);
    }
    for (op, spv) in PIPE_OPS {
        v.push(gpu.pipeline(&format!("memcal_pipe_{op}"), spv, &[res])?);
    }
    Ok(v)
}

pub struct Group {
    pipes: Vec<Pipeline>,
    cases: Vec<Case>,
    results: Buffer,
    spin_set: vk::DescriptorSet,
    _buffers: Vec<Buffer>,
    _images: Vec<Image>,
}

fn size_label(b: u64) -> String {
    if b >= GB && b % GB == 0 {
        format!("{}G", b / GB)
    } else if b >= MB && b % MB == 0 {
        format!("{}M", b / MB)
    } else {
        format!("{}K", b / KB)
    }
}

fn lat_info(group: &str, id: String, access: &str, mode: &str, footprint: u64, span: u64, nodes: u64, level: &str) -> CaseInfo {
    CaseInfo {
        id,
        group: group.into(),
        kind: "latency".into(),
        access: access.into(),
        variant: String::new(),
        mode: mode.into(),
        footprint_bytes: footprint,
        span_bytes: span,
        nodes,
        iters: 0,
        warm_n: 0,
        workgroups: 1,
        threads: 1,
        bytes_per_iter: 0,
        sectors_per_iter: 0,
        ops_per_iter: 0,
        pre_op: String::new(),
        expected_level: level.into(),
        bank_conflict_ways: 0,
        start: 0,
        expected_final: 0,
    }
}

fn level_hint(footprint: u64) -> &'static str {
    if footprint <= 96 * KB {
        "L1"
    } else if footprint <= 256 * KB {
        "L1/L2 transition"
    } else if footprint <= 64 * MB {
        "L2"
    } else if footprint <= 128 * MB {
        "L2/VRAM transition"
    } else {
        "VRAM"
    }
}

impl Group {
    pub fn build(gpu: &mut Gpu, name: &str) -> Result<Group> {
        let pipes = pipelines(gpu)?;
        let results = gpu.buffer(RESULT_SLOTS * 32, vk::BufferUsageFlags::STORAGE_BUFFER, true, "memcal_results")?;
        let spin_set = gpu.set(&pipes[P_SPIN], &[(7u32, Bind::Storage(&results, 0, vk::WHOLE_SIZE))])?;
        let mut buffers = Vec::new();
        let mut images = Vec::new();
        let mut cases = Vec::new();
        let sms = gpu.sm_count.max(1);
        let usage = vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST | vk::BufferUsageFlags::TRANSFER_SRC;

        match name {
            "lat_global" | "lat_misc" => {
                let chain_bytes = if name == "lat_misc" { 3 * GB } else { 256 * MB };
                let chain = gpu.buffer(chain_bytes, usage, false, "memcal_chain")?;
                fill_random(gpu, &pipes, &chain, 0x1234)?;
                let perm_buf = gpu.buffer(chain_bytes / LINE * 4, vk::BufferUsageFlags::STORAGE_BUFFER, true, "memcal_perm")?;
                let flush = gpu.buffer(256 * MB, usage, false, "memcal_flush")?;
                fill_random(gpu, &pipes, &flush, 0x777)?;
                let chain_set = gpu.set(&pipes[P_LAT_GLOBAL], &[(0, Bind::Storage(&chain, 0, vk::WHOLE_SIZE)), (7u32, Bind::Storage(&results, 0, vk::WHOLE_SIZE))])?;
                let chain_set_rw = gpu.set(&pipes[P_LAT_GLOBAL_RW], &[(0, Bind::Storage(&chain, 0, vk::WHOLE_SIZE)), (7u32, Bind::Storage(&results, 0, vk::WHOLE_SIZE))])?;
                let flush_set = gpu.set(
                    &pipes[P_BW_GLOBAL],
                    &[(0, Bind::Storage(&flush, 0, vk::WHOLE_SIZE)), (1, Bind::Storage(&flush, 0, vk::WHOLE_SIZE)), (7u32, Bind::Storage(&results, 0, vk::WHOLE_SIZE))],
                )?;
                let flush_groups = sms * 6;
                let flush_iters = (256 * MB / (flush_groups as u64 * 256 * 64)) as u32 + 1;
                let flush_op = |label: &str| PreOp {
                    pipe: P_BW_GLOBAL,
                    set: flush_set,
                    pc: [0, flush_iters, 0, 4095, 0, (256 * MB / 16 - 1) as u32, 0, 0],
                    groups: flush_groups,
                    label: label.into(),
                };
                let mut built: Vec<(usize, std::sync::Arc<Vec<u32>>)> = Vec::new();
                // Chains share the buffer: the chain of word slot k uses word k of each 128 B line.
                let mut chain_for = |gpu: &mut Gpu, slot: usize, size: u64| -> Result<std::sync::Arc<Vec<u32>>> {
                    if let Some((_, p)) = built.iter().find(|(s, _)| *s == slot) {
                        return Ok(p.clone());
                    }
                    let n = (size / LINE) as usize;
                    let perm = std::sync::Arc::new(sattolo(n, 0xC0DE_0000 + slot as u64));
                    scatter_global(gpu, &pipes, &chain, &perm_buf, &perm, slot as u32)?;
                    built.push((slot, perm.clone()));
                    Ok(perm)
                };
                let warm_op = |slot: u32, n: u64, label: String| PreOp {
                    pipe: P_LAT_GLOBAL,
                    set: chain_set,
                    pc: [0, 0, n as u32, 4095, slot, 0, 0, 0],
                    groups: sms * 2,
                    label,
                };
                if name == "lat_global" {
                    // Warm sweep up to 256 MB; above that the cold sweep (lat_misc) measures VRAM cleanly
                    // (warm chains larger than L2 would pick up hits on sectors other chains left in L2).
                    for (slot, &size) in GLOBAL_SIZES.iter().enumerate().filter(|(_, s)| **s <= 256 * MB) {
                        let perm = chain_for(gpu, slot, size)?;
                        let n = size / LINE;
                        let id = format!("lat_global_ld_warm_{}", size_label(size));
                        let mut info = lat_info(name, id.clone(), "global_ld", "warm", size, size, n, level_hint(size));
                        let warm_n = if size <= 256 * KB { n as u32 } else { 0 };
                        let mut pre = Vec::new();
                        if size <= 256 * MB {
                            pre.push(warm_op(slot as u32, n, format!("W|{id}")));
                            info.pre_op = "warm_l2".into();
                        } else {
                            info.pre_op = "none".into();
                        }
                        if warm_n > 0 {
                            info.pre_op += "+warm_l1_in_kernel";
                        }
                        info.warm_n = warm_n;
                        cases.push(Case {
                            info,
                            pipe: P_LAT_GLOBAL,
                            set: chain_set,
                            pc: [0, 0, warm_n, 0, slot as u32, 0, 0, 0],
                            pre,
                            chain: Some((ChainKind::Global { slot: slot as u32 }, perm)),
                            max_iters: u32::MAX,
                        });
                    }
                } else {
                    for &size in COLD_SIZES.iter() {
                        // Same chains as the warm sweep; 3G (not in the sweep) takes the free slot 0.
                        let slot = GLOBAL_SIZES.iter().position(|&s| s == size).unwrap_or(0);
                        let perm = chain_for(gpu, slot, size)?;
                        let n = size / LINE;
                        let id = format!("lat_global_ld_cold_{}", size_label(size));
                        let mut info = lat_info(name, id.clone(), "global_ld", "cold", size, size, n, "VRAM");
                        info.pre_op = "flush_l2(256MB stream)".into();
                        cases.push(Case {
                            info,
                            pipe: P_LAT_GLOBAL,
                            set: chain_set,
                            pc: [0, 0, 0, 0, slot as u32, 0, 0, 0],
                            pre: vec![flush_op(&format!("F|{id}"))],
                            chain: Some((ChainKind::Global { slot: slot as u32 }, perm)),
                            max_iters: (n - 1) as u32,
                        });
                    }
                    // Non-readonly SSBO (HLSL RWStructuredBuffer reads) at an L1 and an L2 size.
                    for &size in [32 * KB, 16 * MB].iter() {
                        let slot = GLOBAL_SIZES.iter().position(|&s| s == size).context("rw size")?;
                        let perm = chain_for(gpu, slot, size)?;
                        let n = size / LINE;
                        let id = format!("lat_global_ld_rw_warm_{}", size_label(size));
                        let mut info = lat_info(name, id.clone(), "global_ld_rw", "warm", size, size, n, level_hint(size));
                        let warm_n = if size <= 256 * KB { n as u32 } else { 0 };
                        info.warm_n = warm_n;
                        info.pre_op = if warm_n > 0 { "warm_l2+warm_l1_in_kernel".into() } else { "warm_l2".into() };
                        cases.push(Case {
                            info,
                            pipe: P_LAT_GLOBAL_RW,
                            set: chain_set_rw,
                            pc: [0, 0, warm_n, 0, slot as u32, 0, 0, 0],
                            pre: vec![warm_op(slot as u32, n, format!("W|{id}"))],
                            chain: Some((ChainKind::Global { slot: slot as u32 }, perm)),
                            max_iters: u32::MAX,
                        });
                    }
                    // Shared memory chase.
                    let words_total: u64 = SHARED_SIZES.iter().map(|s| s / 4).sum();
                    let shbuf = gpu.buffer(words_total * 4, usage, false, "memcal_shared_chains")?;
                    let sh_set = gpu.set(&pipes[P_SHARED], &[(0, Bind::Storage(&shbuf, 0, vk::WHOLE_SIZE)), (7u32, Bind::Storage(&results, 0, vk::WHOLE_SIZE))])?;
                    let mut first = 0u64;
                    let cb = gpu.begin()?;
                    for &size in SHARED_SIZES.iter() {
                        let n = size / 4;
                        let perm = std::sync::Arc::new(sattolo(n as usize, 0x5AED + size));
                        upload_words(gpu, cb, &shbuf, first * 4, &perm);
                        let id = format!("lat_shared_ld_{}", size_label(size));
                        let mut info = lat_info(name, id, "shared_ld", "warm", size, size, n, "shared");
                        info.pre_op = "copy_to_shared_in_kernel".into();
                        info.warm_n = n as u32;
                        cases.push(Case {
                            info,
                            pipe: P_SHARED,
                            set: sh_set,
                            pc: [0, 0, n as u32, 0, 0, first as u32, 0, 0],
                            pre: vec![],
                            chain: Some((ChainKind::Shared, perm)),
                            max_iters: u32::MAX,
                        });
                        first += n;
                    }
                    gpu.submit_wait(cb)?;
                    // Constant buffer chase (one 64 KB region per case).
                    let cbuf = gpu.buffer(
                        64 * KB * CONST_SIZES.len() as u64,
                        vk::BufferUsageFlags::UNIFORM_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
                        false,
                        "memcal_const",
                    )?;
                    let cb = gpu.begin()?;
                    for (ci, &size) in CONST_SIZES.iter().enumerate() {
                        let n = size / 64;
                        let perm = std::sync::Arc::new(sattolo(n as usize, 0xC0457 + size));
                        let mut words = vec![0u32; (64 * KB / 4) as usize];
                        for (node, &nx) in perm.iter().enumerate() {
                            words[node * 16] = nx * 4; // uvec4 index of the next node (4 uvec4 per 64 B)
                        }
                        upload_words(gpu, cb, &cbuf, ci as u64 * 64 * KB, &words);
                        let set = gpu.set(&pipes[P_CONST], &[(0, Bind::Uniform(&cbuf, ci as u64 * 64 * KB, 64 * KB)), (7u32, Bind::Storage(&results, 0, vk::WHOLE_SIZE))])?;
                        let id = format!("lat_const_ld_{}", size_label(size));
                        let mut info = lat_info(name, id, "const_ld", "warm", size, size, n, "constant cache");
                        info.warm_n = n as u32;
                        info.pre_op = "warm_const_in_kernel".into();
                        cases.push(Case {
                            info,
                            pipe: P_CONST,
                            set,
                            pc: [0, 0, n as u32, 0, 0, 0, 0, 0],
                            pre: vec![],
                            chain: Some((ChainKind::Const, perm)),
                            max_iters: u32::MAX,
                        });
                    }
                    gpu.submit_wait(cb)?;
                    buffers.push(shbuf);
                    buffers.push(cbuf);
                }
                buffers.push(chain);
                buffers.push(perm_buf);
                buffers.push(flush);
            }
            "lat_tex_a" | "lat_tex_b" => {
                let ff = gpu.format_features(vk::Format::R32G32_SFLOAT);
                if !ff.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR | vk::FormatFeatureFlags::STORAGE_IMAGE) {
                    bail!("R32G32_SFLOAT lacks linear filtering or storage support: {ff:?}");
                }
                let iu = vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::STORAGE;
                let img_u = gpu.image(TEX_W, TEX_H, vk::Format::R32G32_UINT, iu, "memcal_chain_rg32ui")?;
                let img_f = gpu.image(TEX_W, TEX_H, vk::Format::R32G32_SFLOAT, iu, "memcal_chain_rg32f")?;
                let cb = gpu.begin()?;
                gpu.to_general(cb, &img_u);
                gpu.to_general(cb, &img_f);
                gpu.submit_wait(cb)?;
                let perm_buf = gpu.buffer(16 * MB, vk::BufferUsageFlags::STORAGE_BUFFER, true, "memcal_perm")?;
                let flush = gpu.buffer(256 * MB, usage, false, "memcal_flush")?;
                fill_random(gpu, &pipes, &flush, 0x777)?;
                let flush_set = gpu.set(
                    &pipes[P_BW_GLOBAL],
                    &[(0, Bind::Storage(&flush, 0, vk::WHOLE_SIZE)), (1, Bind::Storage(&flush, 0, vk::WHOLE_SIZE)), (7u32, Bind::Storage(&results, 0, vk::WHOLE_SIZE))],
                )?;
                let flush_groups = sms * 6;
                let flush_iters = (256 * MB / (flush_groups as u64 * 256 * 64)) as u32 + 1;
                let nearest = gpu.sampler(vk::Filter::NEAREST)?;
                let linear = gpu.sampler(vk::Filter::LINEAR)?;
                let set_fetch = gpu.set(&pipes[P_TEX_FETCH], &[(0, Bind::Sampled(&img_u, nearest)), (7u32, Bind::Storage(&results, 0, vk::WHOLE_SIZE))])?;
                let set_near = gpu.set(&pipes[P_TEX_SAMPLE], &[(0, Bind::Sampled(&img_f, nearest)), (7u32, Bind::Storage(&results, 0, vk::WHOLE_SIZE))])?;
                let set_lin = gpu.set(&pipes[P_TEX_SAMPLE], &[(0, Bind::Sampled(&img_f, linear)), (7u32, Bind::Storage(&results, 0, vk::WHOLE_SIZE))])?;
                let scatter_set = gpu.set(
                    &pipes[P_SCATTER_T],
                    &[(0, Bind::StorageImage(&img_u)), (1, Bind::StorageImage(&img_f)), (2, Bind::Storage(&perm_buf, 0, vk::WHOLE_SIZE))],
                )?;
                // (variant, uses float image, sizes, cold)
                let variants: Vec<(&str, bool, Vec<u64>, bool)> = if name == "lat_tex_a" {
                    vec![("tex_fetch", false, TEX_SIZES.to_vec(), false), ("tex_linear", true, TEX_SIZES.to_vec(), false)]
                } else {
                    vec![
                        ("tex_nearest", true, TEX_SIZES.to_vec(), false),
                        ("tex_fetch", false, TEX_COLD_SIZES.to_vec(), true),
                        ("tex_nearest", true, TEX_COLD_SIZES.to_vec(), true),
                        ("tex_linear", true, TEX_COLD_SIZES.to_vec(), true),
                    ]
                };
                let layout = tex_layout();
                let wh = TEX_W | (TEX_H << 16);
                let mut built: Vec<(bool, usize, std::sync::Arc<Vec<u32>>)> = Vec::new();
                for (access, float, sizes, cold) in variants {
                    for size in sizes {
                        let slot = TEX_SIZES.iter().position(|&s| s == size).context("tex size")?;
                        let n = size / LINE;
                        let (gw, origin) = layout[slot];
                        let seed = 0x51ED_0000 + slot as u32 * 2 + float as u32;
                        let perm = match built.iter().find(|(f, s, _)| *f == float && *s == slot) {
                            Some((_, _, p)) => p.clone(),
                            None => {
                                let p = std::sync::Arc::new(sattolo(n as usize, 0x7E40 + slot as u64 * 2 + float as u64));
                                // perm upload + scatter
                                unsafe { std::ptr::copy_nonoverlapping(p.as_ptr() as *const u8, perm_buf.ptr, p.len() * 4) };
                                let cb = gpu.begin()?;
                                let which = if float { 2 } else { 1 };
                                gpu.dispatch(cb, &pipes[P_SCATTER_T], scatter_set, &[n as u32, seed, gw, origin, wh, which], sms * 4);
                                gpu.submit_wait(cb)?;
                                built.push((float, slot, p.clone()));
                                p
                            }
                        };
                        let (pipe, set) = match access {
                            "tex_fetch" => (P_TEX_FETCH, set_fetch),
                            "tex_nearest" => (P_TEX_SAMPLE, set_near),
                            _ => (P_TEX_SAMPLE, set_lin),
                        };
                        let mode = if cold { "cold" } else { "warm" };
                        let id = format!("lat_{access}_{mode}_{}", size_label(size));
                        let span = (n.div_ceil(gw as u64)) * gw as u64 * 512;
                        let mut info = lat_info(name, id.clone(), access, mode, size, span, n, if cold { "VRAM" } else { level_hint(size) });
                        let warm_n = if !cold && size <= 256 * KB { n as u32 } else { 0 };
                        info.warm_n = warm_n;
                        let pc = [0, 0, warm_n, 0, seed, gw, origin, wh];
                        let mut pre = Vec::new();
                        if cold {
                            info.pre_op = "flush_l2(256MB stream)".into();
                            pre.push(PreOp {
                                pipe: P_BW_GLOBAL,
                                set: flush_set,
                                pc: [0, flush_iters, 0, 4095, 0, (256 * MB / 16 - 1) as u32, 0, 0],
                                groups: flush_groups,
                                label: format!("F|{id}"),
                            });
                        } else if size <= 64 * MB {
                            info.pre_op = if warm_n > 0 { "warm_l2+warm_l1_in_kernel".into() } else { "warm_l2".into() };
                            let mut wpc = pc;
                            wpc[2] = n as u32;
                            wpc[3] = 4095;
                            pre.push(PreOp { pipe, set, pc: wpc, groups: sms * 2, label: format!("W|{id}") });
                        } else {
                            info.pre_op = "none".into();
                        }
                        cases.push(Case {
                            info,
                            pipe,
                            set,
                            pc,
                            pre,
                            chain: Some((ChainKind::Tex { gw, origin, seed }, perm)),
                            max_iters: if cold { (n - 1) as u32 } else { u32::MAX },
                        });
                    }
                }
                buffers.push(perm_buf);
                buffers.push(flush);
                images.push(img_u);
                images.push(img_f);
            }
            "bw" => {
                let src = gpu.buffer(2 * GB, usage, false, "memcal_bw_src")?;
                fill_random(gpu, &pipes, &src, 0xB0B)?;
                let set_g = gpu.set(
                    &pipes[P_BW_GLOBAL],
                    &[(0, Bind::Storage(&src, 0, vk::WHOLE_SIZE)), (1, Bind::Storage(&src, 0, vk::WHOLE_SIZE)), (7u32, Bind::Storage(&results, 0, vk::WHOLE_SIZE))],
                )?;
                let groups = sms * 6;
                let t = groups as u64 * 256;
                let bw = |id: &str, access: &str, level: &str, pipe: usize, set, pc: [u32; 8], bpi: u64, spi: u64, region: u64, max_iters: u32| Case {
                    info: CaseInfo {
                        id: id.into(),
                        group: "bw".into(),
                        kind: "bandwidth".into(),
                        access: access.into(),
                        variant: String::new(),
                        mode: "stream".into(),
                        footprint_bytes: region,
                        span_bytes: region,
                        nodes: 0,
                        iters: 0,
                        warm_n: 0,
                        workgroups: groups,
                        threads: t,
                        bytes_per_iter: bpi,
                        sectors_per_iter: spi,
                        ops_per_iter: 0,
                        pre_op: "none".into(),
                        expected_level: level.into(),
                        bank_conflict_ways: 0,
                        start: 0,
                        expected_final: 0,
                    },
                    pipe,
                    set,
                    pc,
                    pre: vec![],
                    chain: None,
                    max_iters,
                };
                let m4 = |bytes: u64| (bytes / 16 - 1) as u32;
                let m1 = |bytes: u64| (bytes / 4 - 1) as u32;
                cases.push(bw("bw_global_128_l1_32K", "bw_global_128", "L1", P_BW_GLOBAL, set_g, [0, 0, 0, 0, 1, m4(32 * KB), 0, 0], t * 64, t * 2, 32 * KB, u32::MAX));
                cases.push(bw("bw_global_128_l2_32M", "bw_global_128", "L2", P_BW_GLOBAL, set_g, [0, 0, 0, 0, 0, m4(32 * MB), 0, 0], t * 64, t * 2, 32 * MB, u32::MAX));
                let one_pass = (2 * GB / (t * 64)) as u32;
                cases.push(bw("bw_global_128_vram_2G", "bw_global_128", "VRAM", P_BW_GLOBAL, set_g, [0, 0, 0, 0, 0, m4(2 * GB), 0, 0], t * 64, t * 2, 2 * GB, one_pass));
                cases.push(bw("bw_global_strided_l2_32M", "bw_global_strided", "L2", P_BW_GLOBAL, set_g, [0, 0, 0, 0, 2, m1(32 * MB), 0, 0], t * 16, t * 4, 32 * MB, u32::MAX));
                let one_pass_s = (2 * GB / (t * 4 * 128)) as u32;
                cases.push(bw("bw_global_strided_vram_2G", "bw_global_strided", "VRAM", P_BW_GLOBAL, set_g, [0, 0, 0, 0, 2, m1(2 * GB), 0, 0], t * 16, t * 4, 2 * GB, one_pass_s));
                let mut c = bw("bw_shared_128", "bw_shared_128", "shared", P_BW_SH_V4, spin_set, [0; 8], t * 64, 0, 16 * KB, u32::MAX);
                c.info.bank_conflict_ways = 1;
                cases.push(c);
                for ways in [1u32, 2, 8, 32] {
                    let mut c = bw(&format!("bw_shared_32_conflict{ways}"), "bw_shared_32", "shared", P_BW_SH_U32, spin_set, [0, 0, 0, 0, 0, ways, 0, 0], t * 16, 0, 16 * KB, u32::MAX);
                    c.info.bank_conflict_ways = ways;
                    cases.push(c);
                }
                // Texture throughput. Images are filled from the random source buffer (no fast-clear state).
                let nearest = gpu.sampler(vk::Filter::NEAREST)?;
                let linear = gpu.sampler(vk::Filter::LINEAR)?;
                let specs: [(&str, vk::Format, u32, u32, &str, u32, &str); 5] = [
                    ("bw_tex_fetch_rgba32f_l1_16K", vk::Format::R32G32B32A32_SFLOAT, 32, 16, "L1", 0, "bw_tex_fetch_rgba32f"),
                    ("bw_tex_fetch_rgba32f_l2_16M", vk::Format::R32G32B32A32_SFLOAT, 1024, 16, "L2", 0, "bw_tex_fetch_rgba32f"),
                    ("bw_tex_fetch_rgba32f_vram_1G", vk::Format::R32G32B32A32_SFLOAT, 8192, 16, "VRAM", 0, "bw_tex_fetch_rgba32f"),
                    ("bw_tex_linear_rgba8_l1_16K", vk::Format::R8G8B8A8_UNORM, 64, 4, "L1", 1, "bw_tex_linear_rgba8"),
                    ("bw_tex_linear_rgba8_l2_16M", vk::Format::R8G8B8A8_UNORM, 2048, 4, "L2", 1, "bw_tex_linear_rgba8"),
                ];
                for (id, fmt, dim, bpt, level, mode, access) in specs {
                    let img = gpu.image(dim, dim, fmt, vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST, id)?;
                    let cb = gpu.begin()?;
                    gpu.to_general(cb, &img);
                    let region = vk::BufferImageCopy {
                        buffer_offset: 0,
                        buffer_row_length: 0,
                        buffer_image_height: 0,
                        image_subresource: vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 },
                        image_offset: vk::Offset3D::default(),
                        image_extent: vk::Extent3D { width: dim, height: dim, depth: 1 },
                    };
                    unsafe { gpu.device.cmd_copy_buffer_to_image(cb, src.buf, img.img, vk::ImageLayout::GENERAL, &[region]) };
                    gpu.submit_wait(cb)?;
                    let set = gpu.set(&pipes[P_BW_TEX], &[(0, Bind::Sampled(&img, if mode == 1 { linear } else { nearest })), (7u32, Bind::Storage(&results, 0, vk::WHOLE_SIZE))])?;
                    let bytes = dim as u64 * dim as u64 * bpt as u64;
                    let per_iter = t * 4 * bpt as u64; // one texel (fetch) / one filtered sample (linear) per fetch
                    let cap = if level == "VRAM" { (bytes / per_iter) as u32 } else { u32::MAX };
                    cases.push(bw(id, access, level, P_BW_TEX, set, [0, 0, 0, 0, mode, dim, dim, 0], per_iter, 0, bytes, cap));
                    images.push(img);
                }
                buffers.push(src);
            }
            "bw_l1" | "bw_l2" | "bw_vram" => {
                // Global-load bandwidth variants (shaders/bw_ld.comp): width (32/64/128-bit), loads in
                // flight per thread (unroll 4/8/16), buffer qualifiers, occupancy, footprint, addressing.
                let src_bytes = if name == "bw_vram" { 2 * GB } else { 128 * MB };
                let src = gpu.buffer(src_bytes, usage, false, "memcal_bw_src")?;
                fill_random(gpu, &pipes, &src, 0xB0B)?;
                let full = (gpu.warps_per_sm / 8).max(1); // 256-thread workgroups per SM at full occupancy
                let mut sets: Vec<(usize, vk::DescriptorSet)> = Vec::new();
                // (variant, mode, region bytes, workgroups per SM)
                let mut specs: Vec<(&str, u32, u64, u32)> = Vec::new();
                let level = match name {
                    "bw_l1" => {
                        for v in ["w1_u4_ro", "w1_u8_ro", "w1_u16_ro", "w2_u4_ro", "w2_u8_ro", "w2_u16_ro", "w4_u4_ro", "w4_u8_ro"] {
                            specs.push((v, 0, 32 * KB, full));
                        }
                        specs.push(("w4_u16_ro", 0, 64 * KB, full)); // one chunk = 16 rows x 4 KB
                        for (v, f) in [("w4_u4_ro", 16 * KB), ("w4_u4_ro", 64 * KB), ("w4_u8_ro", 64 * KB), ("w2_u8_ro", 16 * KB), ("w2_u8_ro", 64 * KB)] {
                            specs.push((v, 0, f, full));
                        }
                        for v in ["w4_u8_rr", "w4_u8_rw", "w4_u8_co", "w4_u8_nt", "w4_u4_rr", "w4_u4_nt", "w2_u8_rr", "w2_u8_rw", "w2_u8_nt"] {
                            specs.push((v, 0, 32 * KB, full));
                        }
                        for g in [1, 2, 3] {
                            specs.push(("w4_u8_ro", 0, 32 * KB, g));
                        }
                        specs.push(("w2_u8_ro", 0, 32 * KB, 2));
                        "L1"
                    }
                    "bw_l2" => {
                        for v in ["w1_u4_ro", "w1_u8_ro", "w1_u16_ro", "w2_u4_ro", "w2_u8_ro", "w2_u16_ro", "w4_u4_ro", "w4_u8_ro", "w4_u16_ro"] {
                            specs.push((v, 1, 32 * MB, full));
                        }
                        for v in ["w4_u8_rr", "w4_u8_rw", "w4_u8_co", "w4_u8_nt", "w4_u4_rr", "w4_u4_co", "w4_u4_nt", "w2_u8_rr", "w2_u8_co"] {
                            specs.push((v, 1, 32 * MB, full));
                        }
                        specs.push(("w4_u8_ro", 1, 8 * MB, full));
                        specs.push(("w4_u8_ro", 1, 64 * MB, full));
                        specs.push(("w4_u8_ro", 1, 32 * MB, 2));
                        specs.push(("w4_u8_ro", 1, 32 * MB, 3));
                        specs.push(("w4_u16_ro", 1, 32 * MB, 2));
                        // grid-stride rows are T x 16 B = 3.5 MB: a 48 MB wrap keeps the reuse distance per SM
                        // above the L1 capacity (the counters check it: L1 miss bytes = requested bytes)
                        specs.push(("w4_u8_ro", 2, 48 * MB, full));
                        specs.push(("w4_u4_ro", 2, 48 * MB, full));
                        "L2"
                    }
                    _ => {
                        for v in ["w1_u8_ro", "w1_u16_ro", "w2_u8_ro", "w4_u4_ro", "w4_u8_ro", "w4_u16_ro"] {
                            specs.push((v, 1, 2 * GB, full));
                        }
                        for v in ["w4_u8_rr", "w4_u8_rw", "w4_u8_co", "w4_u8_nt", "w4_u4_co", "w4_u4_nt"] {
                            specs.push((v, 1, 2 * GB, full));
                        }
                        specs.push(("w4_u8_ro", 1, 2 * GB, 2));
                        specs.push(("w4_u8_ro", 1, 2 * GB, 3));
                        specs.push(("w4_u16_ro", 1, 2 * GB, 2));
                        specs.push(("w4_u8_ro", 2, 2 * GB, full));
                        specs.push(("w4_u4_ro", 2, 2 * GB, full));
                        "VRAM"
                    }
                };
                for (variant, mode, region, per_sm) in specs {
                    let pipe = ld_pipe(variant)?;
                    let set = match sets.iter().find(|(p, _)| *p == pipe) {
                        Some((_, s)) => *s,
                        None => {
                            let s = gpu.set(&pipes[pipe], &[(0, Bind::Storage(&src, 0, vk::WHOLE_SIZE)), (7u32, Bind::Storage(&results, 0, vk::WHOLE_SIZE))])?;
                            sets.push((pipe, s));
                            s
                        }
                    };
                    let w: u64 = variant[1..2].parse()?;
                    let u: u64 = variant.split('_').nth(1).and_then(|x| x.strip_prefix('u')).context("unroll")?.parse()?;
                    // Workgroups resident per SM (registers): the grid is exactly one wave of them, so no
                    // partial second wave runs at reduced occupancy.
                    let regs = pipes[pipe].regs;
                    let resident = regs.map_or(full, |r| ((65536 / (r.max(1) * 32)).min(gpu.warps_per_sm) / 8).max(1)).min(full);
                    let per_sm = if per_sm == full { resident } else { per_sm.min(resident) };
                    let elem = 4 * w;
                    let groups = sms * per_sm;
                    let threads = groups as u64 * 256;
                    let bytes_per_iter = threads * u * elem;
                    let chunk = u * 256 * elem;
                    let (b, max_iters) = match mode {
                        0 | 1 if level == "VRAM" => (u32::MAX, (region / chunk / groups as u64) as u32),
                        0 | 1 => {
                            if region < chunk || region % chunk != 0 {
                                bail!("{variant}: region {region} is not a multiple of the chunk {chunk}");
                            }
                            ((region / chunk - 1) as u32, u32::MAX)
                        }
                        _ => {
                            // grid-stride: the thread base wraps at R elements (a multiple of T, not of U * T,
                            // so a thread never re-reads its own addresses right after a wrap; the last
                            // iteration before a wrap reads up to (U - 1) * T elements past R)
                            let tail = (u - 1) * threads;
                            if level == "VRAM" {
                                let r = (src_bytes / elem - tail) / threads * threads;
                                (r as u32, (r / (u * threads)) as u32)
                            } else {
                                ((region / elem / threads * threads) as u32, u32::MAX)
                            }
                        }
                    };
                    let footprint = match mode {
                        2 => (b as u64 + (u - 1) * threads) * elem,
                        _ => region,
                    };
                    if footprint > src_bytes {
                        bail!("{variant}: footprint {footprint} exceeds the buffer");
                    }
                    let mut id = format!("bw_ld_{}_{}_{variant}", level.to_lowercase(), size_label(footprint));
                    if mode == 2 {
                        id += "_gridstride";
                    }
                    if per_sm != resident {
                        id += &format!("_{}warps", per_sm * 8);
                    }
                    if cases.iter().any(|c: &Case| c.info.id == id) {
                        continue;
                    }
                    cases.push(Case {
                        info: CaseInfo {
                            id,
                            group: name.into(),
                            kind: "bandwidth".into(),
                            access: format!("bw_global_ld{}", w * 32),
                            variant: format!(
                                "{variant} {} {} warps/SM ({} regs)",
                                ["l1_region", "stream", "gridstride"][mode as usize],
                                per_sm * 8,
                                regs.map_or("?".to_string(), |r| r.to_string())
                            ),
                            mode: ["l1_region", "stream", "gridstride"][mode as usize].into(),
                            footprint_bytes: footprint,
                            span_bytes: footprint,
                            nodes: 0,
                            iters: 0,
                            warm_n: 0,
                            workgroups: groups,
                            threads,
                            bytes_per_iter,
                            sectors_per_iter: bytes_per_iter / 32,
                            ops_per_iter: 0,
                            pre_op: "none".into(),
                            expected_level: level.into(),
                            bank_conflict_ways: 0,
                            start: 0,
                            expected_final: 0,
                        },
                        pipe,
                        set,
                        pc: [0, 0, 0, 0, mode, b, 0, 0],
                        pre: vec![],
                        chain: None,
                        max_iters,
                    });
                }
                buffers.push(src);
            }
            "pipes" => {
                // Math-pipe throughput (shaders/pipe.comp): one operation per case, full occupancy, one wave.
                let full = (gpu.warps_per_sm / 8).max(1);
                let f = |x: f32| x.to_bits();
                // (operation, target pipe, push constants a, b)
                let specs: [(&str, &str, u32, u32); 11] = [
                    ("ffma", "FMA", f(0.9999), f(1e-4)),
                    ("imad", "FMAHeavy", 1664525, 1013904223),
                    ("iadd3", "ALU", 0, 0x9E37_79B9),
                    ("lop3", "ALU", 0, 0),
                    ("fmnmx", "ALU", f(0.5), 0),
                    ("rsq", "XU", 0, 0),
                    ("ex2", "XU", 0, 0),
                    ("uniform", "Uniform", 0x1234_5678, 0x9E37_79B9),
                    ("i64", "ALU 64-bit", 0x0123_4567, 0x9E37_79B9),
                    ("f64mnmx", "ALU 64-bit", f(0.5), 0),
                    ("mix", "Issue", f(0.9999), 0x9E37_79B9),
                ];
                for ((op, target, a, b), unroll) in specs.iter().flat_map(|s| [16u64, 32].map(|u| (*s, u))) {
                    let pipe = op_pipe(&format!("{op}_u{unroll}"))?;
                    let regs = pipes[pipe].regs;
                    let per_sm = regs.map_or(full, |r| ((65536 / (r.max(1) * 32)).min(gpu.warps_per_sm) / 8).max(1)).min(full);
                    let groups = sms * per_sm;
                    let threads = groups as u64 * 256;
                    cases.push(Case {
                        info: CaseInfo {
                            id: format!("pipe_{op}_u{unroll}"),
                            group: name.into(),
                            kind: "pipe".into(),
                            access: format!("pipe_{op}"),
                            variant: format!("unroll {unroll}, {} warps/SM ({} regs)", per_sm * 8, regs.map_or("?".to_string(), |r| r.to_string())),
                            mode: "compute".into(),
                            footprint_bytes: 0,
                            span_bytes: 0,
                            nodes: 0,
                            iters: 0,
                            warm_n: 0,
                            workgroups: groups,
                            threads,
                            bytes_per_iter: 0,
                            sectors_per_iter: 0,
                            ops_per_iter: threads / 32 * 8 * unroll,
                            pre_op: "none".into(),
                            expected_level: target.into(),
                            bank_conflict_ways: 0,
                            start: 0,
                            expected_final: 0,
                        },
                        pipe,
                        set: spin_set,
                        pc: [0, 0, 0, 0, a, b, 0, u32::MAX],
                        pre: vec![],
                        chain: None,
                        max_iters: u32::MAX,
                    });
                }
            }
            other => bail!("unknown group {other}; groups: {GROUPS:?}"),
        }
        for c in cases.iter_mut() {
            if let Some((kind, _)) = &c.chain {
                c.info.start = encode(*kind, 0);
            }
        }
        Ok(Group { pipes, cases, results, spin_set, _buffers: buffers, _images: images })
    }
}

fn fill_random(gpu: &mut Gpu, pipes: &[Pipeline], buf: &Buffer, seed: u32) -> Result<()> {
    let set = gpu.set(&pipes[P_FILL], &[(0, Bind::Storage(buf, 0, vk::WHOLE_SIZE))])?;
    let words = buf.size / 4;
    let cb = gpu.begin()?;
    let mut first = 0u64;
    while first < words {
        let count = (words - first).min(1 << 30);
        gpu.dispatch(cb, &pipes[P_FILL], set, &[first as u32, count as u32, seed, 0], gpu.sm_count * 8);
        first += count;
    }
    gpu.barrier(cb);
    gpu.submit_wait(cb)
}

fn scatter_global(gpu: &mut Gpu, pipes: &[Pipeline], chain: &Buffer, perm_buf: &Buffer, perm: &[u32], slot: u32) -> Result<()> {
    if perm.len() as u64 * 4 > perm_buf.size {
        bail!("perm too large");
    }
    unsafe { std::ptr::copy_nonoverlapping(perm.as_ptr() as *const u8, perm_buf.ptr, perm.len() * 4) };
    let set = gpu.set(&pipes[P_SCATTER_G], &[(0, Bind::Storage(chain, 0, vk::WHOLE_SIZE)), (1, Bind::Storage(perm_buf, 0, vk::WHOLE_SIZE))])?;
    let cb = gpu.begin()?;
    gpu.dispatch(cb, &pipes[P_SCATTER_G], set, &[perm.len() as u32, slot, 0, 0], gpu.sm_count * 4);
    gpu.barrier(cb);
    gpu.submit_wait(cb)
}

fn upload_words(gpu: &Gpu, cb: vk::CommandBuffer, buf: &Buffer, offset: u64, words: &[u32]) {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    for (i, chunk) in bytes.chunks(65536).enumerate() {
        unsafe { gpu.device.cmd_update_buffer(cb, buf.buf, offset + i as u64 * 65536, chunk) };
    }
    gpu.barrier(cb);
}

// ---------------------------------------------------------------------------------------------
// recording

impl Group {
    #[allow(clippy::too_many_arguments)]
    fn record_case(&self, gpu: &Gpu, cb: vk::CommandBuffer, c: &Case, iters: u32, start: u32, slot: u32, label: Option<&str>, ts: Option<(&Timestamps, u32)>) {
        for p in &c.pre {
            if label.is_some() {
                gpu.label_begin(cb, &p.label);
            }
            gpu.dispatch(cb, &self.pipes[p.pipe], p.set, &p.pc, p.groups);
            if label.is_some() {
                gpu.label_end(cb);
            }
            gpu.barrier(cb);
        }
        self.spin(gpu, cb);
        if let Some((t, i)) = ts {
            t.write(gpu, cb, i);
        }
        if let Some(l) = label {
            gpu.label_begin(cb, l);
        }
        let mut pc = c.pc;
        pc[1] = iters;
        pc[3] = slot;
        if c.chain.is_some() {
            pc[0] = start;
        }
        gpu.dispatch(cb, &self.pipes[c.pipe], c.set, &pc, c.info.workgroups);
        if label.is_some() {
            gpu.label_end(cb);
        }
        if let Some((t, i)) = ts {
            t.write(gpu, cb, i + 1);
        }
        gpu.barrier(cb);
        self.spin(gpu, cb);
    }

    fn spin(&self, gpu: &Gpu, cb: vk::CommandBuffer) {
        gpu.dispatch(cb, &self.pipes[P_SPIN], self.spin_set, &[0, SPIN_CYCLES, 0, (RESULT_SLOTS - 1) as u32], 1);
        gpu.barrier(cb);
    }

    fn read_slot(&self, slot: u32) -> [u32; 8] {
        let mut out = [0u32; 8];
        unsafe { std::ptr::copy_nonoverlapping(self.results.ptr.add(slot as usize * 32) as *const u32, out.as_mut_ptr(), 8) };
        out
    }

    fn clear_results(&self) {
        unsafe { std::ptr::write_bytes(self.results.ptr, 0, (RESULT_SLOTS * 32) as usize) };
    }
}

pub fn device_json(gpu: &Gpu) -> serde_json::Value {
    let l = &gpu.props.limits;
    serde_json::json!({
        "name": gpu.device_name(),
        "vendor_id": gpu.props.vendor_id,
        "device_id": gpu.props.device_id,
        "driver_version": gpu.driver_version(),
        "driver_version_raw": gpu.props.driver_version,
        "api_version": format!("{}.{}.{}", vk::api_version_major(gpu.props.api_version), vk::api_version_minor(gpu.props.api_version), vk::api_version_patch(gpu.props.api_version)),
        "sm_count": gpu.sm_count,
        "warps_per_sm": gpu.warps_per_sm,
        "timestamp_period_ns": l.timestamp_period,
        "max_storage_buffer_range": l.max_storage_buffer_range,
        "max_compute_shared_memory_size": l.max_compute_shared_memory_size,
        "queue_family": gpu.qfam,
    })
}

pub fn run(opts: &RunOptions) -> Result<()> {
    let _cuda = if opts.cuda_context { Some(crate::cuda::CudaContext::create()?) } else { None };
    let mut gpu = Gpu::new()?;
    eprintln!("memcal: {} (driver {}, {} SMs), group {}", gpu.device_name(), gpu.driver_version(), gpu.sm_count, opts.group);
    if (gpu.props.limits.max_storage_buffer_range as u64) < 2 * GB {
        bail!("maxStorageBufferRange {} < 2 GiB", gpu.props.limits.max_storage_buffer_range);
    }
    let t0 = std::time::Instant::now();
    let mut group = Group::build(&mut gpu, &opts.group)?;
    eprintln!("memcal: built {} cases in {:.1} s ({} submits)", group.cases.len(), t0.elapsed().as_secs_f64(), gpu.submits);

    // --- K calibration (before the GPU Trace trigger: not captured) ---
    let n = group.cases.len() as u32;
    let ts = Timestamps::new(&gpu, (n * 4).max(2 * n))?;
    let kcal = |c: &Case| -> u32 {
        if c.info.kind != "latency" {
            4
        } else {
            1024.min(c.max_iters / 2).max(16)
        }
    };
    group.clear_results();
    let cb = gpu.begin()?;
    ts.reset(&gpu, cb);
    for (i, c) in group.cases.iter().enumerate() {
        let k = kcal(c);
        group.record_case(&gpu, cb, c, k, c.info.start, 0, None, Some((&ts, i as u32 * 4)));
        group.record_case(&gpu, cb, c, 2 * k, c.info.start, 0, None, Some((&ts, i as u32 * 4 + 2)));
    }
    gpu.submit_wait(cb)?;
    let t = ts.read(&gpu, n * 4)?;
    let target_ns = opts.target_ms * 1e6;
    let mut calibration = Vec::new();
    for (i, c) in group.cases.iter_mut().enumerate() {
        let k = kcal(c);
        let d1 = t[i * 4 + 1] - t[i * 4];
        let d2 = t[i * 4 + 3] - t[i * 4 + 2];
        let mut per = (d2 - d1) / k as f64;
        if !(per > 0.0) {
            per = d2 / (2 * k) as f64;
        }
        let gran = if c.info.kind != "latency" { 1 } else { 64 };
        let iters = ((target_ns / per) as u64 / gran * gran).max(gran).min(c.max_iters as u64).max(1) as u32;
        c.info.iters = iters;
        calibration.push(CalibrationPoint { case: c.info.id.clone(), k1: k, d1_ns: d1, k2: 2 * k, d2_ns: d2, ns_per_iter: per, chosen_iters: iters });
    }
    // Refinement: run every case once at the estimated K and rescale to the target duration.
    let cb = gpu.begin()?;
    ts.reset(&gpu, cb);
    for (i, c) in group.cases.iter().enumerate() {
        group.record_case(&gpu, cb, c, c.info.iters, c.info.start, 0, None, Some((&ts, i as u32 * 2)));
    }
    gpu.submit_wait(cb)?;
    let t = ts.read(&gpu, n * 2)?;
    for (i, c) in group.cases.iter_mut().enumerate() {
        let d = t[i * 2 + 1] - t[i * 2];
        let per = d / c.info.iters as f64;
        let gran = if c.info.kind != "latency" { 1 } else { 64 };
        let iters = ((target_ns / per) as u64 / gran * gran).max(gran).min(c.max_iters as u64).max(1) as u32;
        c.info.iters = iters;
        calibration[i].ns_per_iter = per;
        calibration[i].chosen_iters = iters;
        if let Some((kind, perm)) = &c.chain {
            c.info.start = encode(*kind, 0);
            c.info.expected_final = encode(*kind, walk(perm, 0, iters));
        }
    }
    drop(ts);

    let mut out = RunOutput {
        tool: format!("memcal {}", env!("CARGO_PKG_VERSION")),
        group: opts.group.clone(),
        device: device_json(&gpu),
        pre_submits: opts.pre_submits,
        setup_submits: gpu.submits,
        rounds: opts.rounds,
        target_ms: opts.target_ms,
        spin_cycles: SPIN_CYCLES,
        cuda_context: opts.cuda_context,
        cases: group.cases.iter().map(|c| c.info.clone()).collect(),
        calibration,
        measurements: Vec::new(),
        complete: false,
    };
    write_json(&opts.out, &out)?;

    // --- pad to the GPU Trace trigger ---
    if let Some(p) = opts.pre_submits {
        if gpu.submits > p {
            bail!("setup used {} submits > --pre-submits {p}", gpu.submits);
        }
        while gpu.submits < p {
            let cb = gpu.begin()?;
            gpu.label_begin(cb, "pad");
            group.spin(&gpu, cb);
            gpu.label_end(cb);
            gpu.submit_wait(cb)?;
        }
    }
    eprintln!("memcal: measuring from submit {} ({} rounds)", gpu.submits, opts.rounds);

    // --- measured rounds: one submit each ---
    let ts = Timestamps::new(&gpu, n * 2)?;
    for r in 0..opts.rounds {
        let mut order: Vec<usize> = (0..group.cases.len()).collect();
        let mut rng = Rng(0xA11CE + r as u64);
        for i in (1..order.len()).rev() {
            let j = rng.below(i as u64 + 1) as usize;
            order.swap(i, j);
        }
        // Fresh chain segment per round: start (r + 3) * K nodes down the cycle, so chains longer than
        // (rounds + 3) * K never revisit a node touched by the calibration or an earlier round.
        let starts: Vec<(u32, u32)> = group
            .cases
            .iter()
            .map(|c| match &c.chain {
                Some((kind, perm)) => {
                    let p = ((r as u64 + 3) * c.info.iters as u64 % perm.len() as u64) as u32;
                    let s0 = walk(perm, 0, p);
                    (encode(*kind, s0), encode(*kind, walk(perm, s0, c.info.iters)))
                }
                None => (0, 0),
            })
            .collect();
        group.clear_results();
        let cb = gpu.begin()?;
        ts.reset(&gpu, cb);
        gpu.label_begin(cb, &format!("round {r}"));
        let mut labels = Vec::new();
        for (pos, &ci) in order.iter().enumerate() {
            let c = &group.cases[ci];
            let label = format!("M|{}|r{r}", c.info.id);
            group.record_case(&gpu, cb, c, c.info.iters, starts[ci].0, pos as u32, Some(&label), Some((&ts, pos as u32 * 2)));
            labels.push(label);
        }
        gpu.label_end(cb);
        gpu.submit_wait(cb)?;
        let t = ts.read(&gpu, n * 2)?;
        for (pos, &ci) in order.iter().enumerate() {
            let c = &group.cases[ci];
            let s = group.read_slot(pos as u32);
            let chain = c.chain.is_some();
            let cycles = s[0] as u64 | ((s[1] as u64) << 32);
            let ok = !chain || (s[7] == 0xC0FFEE && s[2] == starts[ci].1 && s[4] == c.info.iters);
            out.measurements.push(Measurement {
                case: c.info.id.clone(),
                round: r,
                order: pos as u32,
                label: labels[pos].clone(),
                ts_ns: t[pos * 2 + 1] - t[pos * 2],
                cycles,
                cycles_per_iter: if chain { cycles as f64 / c.info.iters as f64 } else { 0.0 },
                start: starts[ci].0,
                final_value: s[2],
                expected_final: starts[ci].1,
                ok,
                sm_id: s[3],
                warp_id: s[6],
            });
        }
        write_json(&opts.out, &out)?;
    }
    out.complete = true;
    write_json(&opts.out, &out)?;
    let bad = out.measurements.iter().filter(|m| !m.ok).count();
    eprintln!("memcal: done, {} measurements, {bad} failed chain checks", out.measurements.len());

    // --- end marker submit + tail (GPU Trace stops on its submit limit and terminates us) ---
    if opts.pre_submits.is_some() {
        let cb = gpu.begin()?;
        gpu.label_begin(cb, "END");
        group.spin(&gpu, cb);
        gpu.label_end(cb);
        gpu.submit_wait(cb)?;
        let until = std::time::Instant::now() + std::time::Duration::from_secs(opts.tail_s);
        while std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
            let cb = gpu.begin()?;
            group.spin(&gpu, cb);
            gpu.submit_wait(cb)?;
        }
    }
    Ok(())
}

fn write_json(path: &PathBuf, v: &impl Serialize) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(v)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Debug: times individual cases per submit (GPU timestamps vs CPU wall clock).
pub fn debug_timing(group: &str, filter: &str) -> Result<()> {
    let mut gpu = Gpu::new()?;
    let group = Group::build(&mut gpu, group)?;
    let ts = Timestamps::new(&gpu, 4)?;
    for c in group.cases.iter().filter(|c| c.info.id.contains(filter)) {
        for k in [4u32, 32, 128] {
            let cb = gpu.begin()?;
            ts.reset(&gpu, cb);
            unsafe { gpu.device.cmd_write_timestamp(cb, vk::PipelineStageFlags::TOP_OF_PIPE, ts.pool, 0) };
            let mut pc = c.pc;
            pc[1] = k;
            pc[3] = 0;
            gpu.dispatch(cb, &group.pipes[c.pipe], c.set, &pc, c.info.workgroups);
            unsafe { gpu.device.cmd_write_timestamp(cb, vk::PipelineStageFlags::COMPUTE_SHADER, ts.pool, 1) };
            unsafe { gpu.device.cmd_write_timestamp(cb, vk::PipelineStageFlags::BOTTOM_OF_PIPE, ts.pool, 2) };
            gpu.barrier(cb);
            unsafe {
                gpu.device.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::ALL_COMMANDS, vk::DependencyFlags::empty(),
                    &[vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::MEMORY_WRITE).dst_access_mask(vk::AccessFlags::MEMORY_READ)], &[], &[]);
                gpu.device.cmd_write_timestamp(cb, vk::PipelineStageFlags::BOTTOM_OF_PIPE, ts.pool, 3)
            };
            let t0 = std::time::Instant::now();
            gpu.submit_wait(cb)?;
            let wall = t0.elapsed().as_secs_f64() * 1e6;
            let t = ts.read(&gpu, 4)?;
            println!("{} k={k}: cs {:.1} bop {:.1} allcmd-barrier {:.1} us, wall {:.1} us", c.info.id, (t[1] - t[0]) / 1e3, (t[2] - t[0]) / 1e3, (t[3] - t[0]) / 1e3, wall);
        }
    }
    Ok(())
}
