//! Optional CUDA context. An active CUDA context moves a GeForce GPU into the "CUDA P2" power state,
//! whose memory clock is lower than the graphics P0 state (RTX 5090 + driver 621.24 under GPU Trace:
//! VRAM Frequency 13788 MHz with a CUDA context vs 13988 MHz without). The user's real captures
//! (e.g. the rt_scene reference: Vulkan + CUDA) run in that state, so the calibration must too when its reference does.
use anyhow::{Context, Result, bail};

pub struct CudaContext {
    _lib: libloading::Library,
    _ctx: usize,
}

type CuInit = unsafe extern "system" fn(u32) -> i32;
type CuDeviceGet = unsafe extern "system" fn(*mut i32, i32) -> i32;
type CuDevicePrimaryCtxRetain = unsafe extern "system" fn(*mut usize, i32) -> i32;
type CuCtxSetCurrent = unsafe extern "system" fn(usize) -> i32;
type CuMemAlloc = unsafe extern "system" fn(*mut u64, usize) -> i32;

impl CudaContext {
    /// Creates (retains) the primary context of CUDA device 0 and makes it current, plus a small
    /// allocation so the context is fully initialised. Device 0 is the NVIDIA dGPU on this machine.
    pub fn create() -> Result<CudaContext> {
        unsafe {
            let lib = libloading::Library::new("nvcuda.dll").context("loading nvcuda.dll")?;
            let cu_init: libloading::Symbol<CuInit> = lib.get(b"cuInit\0")?;
            let cu_device_get: libloading::Symbol<CuDeviceGet> = lib.get(b"cuDeviceGet\0")?;
            let retain: libloading::Symbol<CuDevicePrimaryCtxRetain> = lib.get(b"cuDevicePrimaryCtxRetain\0")?;
            let set_current: libloading::Symbol<CuCtxSetCurrent> = lib.get(b"cuCtxSetCurrent\0")?;
            let mem_alloc: libloading::Symbol<CuMemAlloc> = lib.get(b"cuMemAlloc_v2\0")?;
            let r = cu_init(0);
            if r != 0 {
                bail!("cuInit failed: {r}");
            }
            let mut dev = 0i32;
            if cu_device_get(&mut dev, 0) != 0 {
                bail!("cuDeviceGet failed");
            }
            let mut ctx = 0usize;
            let r = retain(&mut ctx, dev);
            if r != 0 {
                bail!("cuDevicePrimaryCtxRetain failed: {r}");
            }
            if set_current(ctx) != 0 {
                bail!("cuCtxSetCurrent failed");
            }
            let mut ptr = 0u64;
            let r = mem_alloc(&mut ptr, 1 << 20);
            if r != 0 {
                bail!("cuMemAlloc failed: {r}");
            }
            Ok(CudaContext { _lib: lib, _ctx: ctx })
        }
    }
}
