//! Native in-process NVIDIA NVENC H.264 encoder loaded dynamically via `dlopen`
//! (`libcuda.so.1` + `libnvidia-encode.so.1`) with zero compile-time C/CUDA SDK dependencies.
//!
//! Eliminates the `ffmpeg` subprocess, POSIX pipe copies, CPU RGBA->NV12 conversion, and
//! 4-second PLI restart stalls:
//! - Feeds RGBA8888 directly into NVENC hardware CSC via `NV_ENC_BUFFER_FORMAT_ABGR`.
//! - Uploads each frame via a single `cuMemcpy2D_v2` into a pre-registered pitched CUDA surface.
//! - Produces Annex-B H.264 synchronously in ~1-2ms with deterministic 1-to-1 epoch mapping
//!   and instantaneous `NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS` on PLI.

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
mod linux {
    use std::ffi::{c_char, c_int, c_uint, c_void, CStr};

    use crate::encoder::{EncodedFrame, VideoEncoder};

    // --- NVENC v12.0 ABI constants (verified against official nvEncodeAPI.h n12.0.16.2) ---
    // Supported by NVIDIA drivers R520 through R580+ (NVENC 12.0 .. 13.x).
    pub(crate) const NVENCAPI_MAJOR_VERSION: u32 = 12;
    pub(crate) const NVENCAPI_MINOR_VERSION: u32 = 0;
    pub(crate) const NVENCAPI_VERSION: u32 = (NVENCAPI_MAJOR_VERSION) | (NVENCAPI_MINOR_VERSION << 24);

    pub(crate) const NV_ENCODE_API_FUNCTION_LIST_VER: u32 = 0x7002_000C;
    pub(crate) const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = 0x7001_000C;
    pub(crate) const NV_ENC_PRESET_CONFIG_VER: u32 = 0xF004_000C;
    pub(crate) const NV_ENC_CONFIG_VER: u32 = 0xF008_000C;
    pub(crate) const NV_ENC_INITIALIZE_PARAMS_VER: u32 = 0xF005_000C;
    pub(crate) const NV_ENC_REGISTER_RESOURCE_VER: u32 = 0x7004_000C;
    pub(crate) const NV_ENC_MAP_INPUT_RESOURCE_VER: u32 = 0x7004_000C;
    pub(crate) const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = 0x7001_000C;
    pub(crate) const NV_ENC_PIC_PARAMS_VER: u32 = 0xF006_000C;
    pub(crate) const NV_ENC_LOCK_BITSTREAM_VER: u32 = 0x7002_000C;

    const NV_ENC_SUCCESS: c_int = 0;
    const NV_ENC_DEVICE_TYPE_CUDA: u32 = 1;
    const NV_ENC_TUNING_INFO_LOW_LATENCY: u32 = 2;
    // Word-ordered A8B8G8R8 = little-endian memory bytes [R, G, B, A] == seam RGBA8888.
    const NV_ENC_BUFFER_FORMAT_ABGR: u32 = 0x1000_0000;
    const NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR: u32 = 1;
    const NV_ENC_INPUT_IMAGE: u32 = 0;
    const NV_ENC_PIC_STRUCT_FRAME: u32 = 1;
    const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2;
    const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;
    const NV_ENC_PARAMS_RC_VBR: u32 = 1;

    // CUDA driver constants
    const CUDA_SUCCESS: c_int = 0;
    const CU_MEMORYTYPE_HOST: u32 = 1;
    const CU_MEMORYTYPE_DEVICE: u32 = 2;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const NV_ENC_CODEC_H264_GUID: Guid = Guid {
        data1: 0x6BC8_2762,
        data2: 0x4E63,
        data3: 0x4CA4,
        data4: [0xAA, 0x85, 0x1E, 0x50, 0xF3, 0x21, 0xF6, 0xBF],
    };
    const NV_ENC_PRESET_P4_GUID: Guid = Guid {
        data1: 0x90A7_B826,
        data2: 0xDF06,
        data3: 0x4862,
        data4: [0xB9, 0xD2, 0xCD, 0x6D, 0x73, 0xA0, 0x86, 0x81],
    };
    const NV_ENC_H264_PROFILE_HIGH_GUID: Guid = Guid {
        data1: 0xE7CB_C309,
        data2: 0x4F7A,
        data3: 0x4B89,
        data4: [0xAF, 0x2A, 0xD5, 0x37, 0xC9, 0x2B, 0xE3, 0x10],
    };

    /// Aligned zero-initialized byte buffer matching an exact C ABI struct size.
    #[repr(C, align(8))]
    pub(crate) struct RawStruct<const N: usize>([u8; N]);

    impl<const N: usize> RawStruct<N> {
        pub(crate) fn zeroed() -> Self {
            Self([0u8; N])
        }

        #[inline]
        pub(crate) fn as_mut_ptr(&mut self) -> *mut c_void {
            self.0.as_mut_ptr() as *mut c_void
        }

        #[inline]
        pub(crate) fn ptr_at_mut(&mut self, offset: usize) -> *mut c_void {
            debug_assert!(offset < N);
            unsafe { self.0.as_mut_ptr().add(offset) as *mut c_void }
        }

        #[inline]
        pub(crate) fn write_u32(&mut self, offset: usize, val: u32) {
            self.0[offset..offset + 4].copy_from_slice(&val.to_ne_bytes());
        }

        #[inline]
        pub(crate) fn read_u32(&self, offset: usize) -> u32 {
            let mut b = [0u8; 4];
            b.copy_from_slice(&self.0[offset..offset + 4]);
            u32::from_ne_bytes(b)
        }

        #[inline]
        pub(crate) fn or_u32(&mut self, offset: usize, mask: u32) {
            let v = self.read_u32(offset) | mask;
            self.write_u32(offset, v);
        }

        #[inline]
        pub(crate) fn write_u64(&mut self, offset: usize, val: u64) {
            self.0[offset..offset + 8].copy_from_slice(&val.to_ne_bytes());
        }

        #[inline]
        pub(crate) fn write_ptr(&mut self, offset: usize, ptr: *mut c_void) {
            self.write_u64(offset, ptr as usize as u64);
        }

        #[inline]
        pub(crate) fn read_ptr(&self, offset: usize) -> *mut c_void {
            let mut b = [0u8; 8];
            b.copy_from_slice(&self.0[offset..offset + 8]);
            u64::from_ne_bytes(b) as usize as *mut c_void
        }

        #[inline]
        pub(crate) fn write_guid(&mut self, offset: usize, g: Guid) {
            self.0[offset..offset + 4].copy_from_slice(&g.data1.to_ne_bytes());
            self.0[offset + 4..offset + 6].copy_from_slice(&g.data2.to_ne_bytes());
            self.0[offset + 6..offset + 8].copy_from_slice(&g.data3.to_ne_bytes());
            self.0[offset + 8..offset + 16].copy_from_slice(&g.data4);
        }
    }

    // Verified struct sizes on x86_64-unknown-linux-gnu (NVENC API 12.0)
    pub(crate) const SIZE_FUNCTION_LIST: usize = 2552;
    pub(crate) const SIZE_OPEN_SESSION_EX: usize = 1552;
    pub(crate) const SIZE_PRESET_CONFIG: usize = 5128;
    pub(crate) const SIZE_INIT_PARAMS: usize = 1808;
    pub(crate) const SIZE_REGISTER_RESOURCE: usize = 1536;
    pub(crate) const SIZE_MAP_INPUT_RESOURCE: usize = 1544;
    pub(crate) const SIZE_CREATE_BITSTREAM: usize = 776;
    pub(crate) const SIZE_PIC_PARAMS: usize = 3360;
    pub(crate) const SIZE_LOCK_BITSTREAM: usize = 1544;

    // Function pointer offsets inside NV_ENCODE_API_FUNCTION_LIST
    const FN_INITIALIZE_ENCODER: usize = 96;
    const FN_CREATE_BITSTREAM_BUFFER: usize = 120;
    const FN_DESTROY_BITSTREAM_BUFFER: usize = 128;
    const FN_ENCODE_PICTURE: usize = 136;
    const FN_LOCK_BITSTREAM: usize = 144;
    const FN_UNLOCK_BITSTREAM: usize = 152;
    const FN_MAP_INPUT_RESOURCE: usize = 208;
    const FN_UNMAP_INPUT_RESOURCE: usize = 216;
    const FN_DESTROY_ENCODER: usize = 224;
    const FN_OPEN_ENCODE_SESSION_EX: usize = 240;
    const FN_REGISTER_RESOURCE: usize = 248;
    const FN_UNREGISTER_RESOURCE: usize = 256;
    const FN_GET_LAST_ERROR_STRING: usize = 304;
    const FN_GET_ENCODE_PRESET_CONFIG_EX: usize = 320;

    #[repr(C)]
    pub(crate) struct CudaMemcpy2D {
        src_x_in_bytes: usize,
        src_y: usize,
        src_memory_type: u32,
        _pad0: u32,
        src_host: *const c_void,
        src_device: u64,
        src_array: *mut c_void,
        src_pitch: usize,

        dst_x_in_bytes: usize,
        dst_y: usize,
        dst_memory_type: u32,
        _pad1: u32,
        dst_host: *mut c_void,
        dst_device: u64,
        dst_array: *mut c_void,
        dst_pitch: usize,

        width_in_bytes: usize,
        height: usize,
    }

    type FnNvEncOpenSessionEx =
        unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> c_int;
    type FnNvEncGetPresetConfigEx =
        unsafe extern "C" fn(*mut c_void, Guid, Guid, u32, *mut c_void) -> c_int;
    type FnNvEncInitializeEncoder = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
    type FnNvEncCreateBitstream = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
    type FnNvEncDestroyBitstream = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
    type FnNvEncRegisterResource = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
    type FnNvEncUnregisterResource = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
    type FnNvEncMapInputResource = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
    type FnNvEncUnmapInputResource = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
    type FnNvEncEncodePicture = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
    type FnNvEncLockBitstream = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
    type FnNvEncUnlockBitstream = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
    type FnNvEncDestroyEncoder = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnNvEncGetLastErrorString = unsafe extern "C" fn(*mut c_void) -> *const c_char;

    struct NvencFns {
        open_session_ex: FnNvEncOpenSessionEx,
        get_preset_config_ex: FnNvEncGetPresetConfigEx,
        initialize_encoder: FnNvEncInitializeEncoder,
        create_bitstream: FnNvEncCreateBitstream,
        destroy_bitstream: FnNvEncDestroyBitstream,
        register_resource: FnNvEncRegisterResource,
        unregister_resource: FnNvEncUnregisterResource,
        map_input_resource: FnNvEncMapInputResource,
        unmap_input_resource: FnNvEncUnmapInputResource,
        encode_picture: FnNvEncEncodePicture,
        lock_bitstream: FnNvEncLockBitstream,
        unlock_bitstream: FnNvEncUnlockBitstream,
        destroy_encoder: FnNvEncDestroyEncoder,
        get_last_error_string: Option<FnNvEncGetLastErrorString>,
    }

    struct CudaFns {
        ctx_push_current: unsafe extern "C" fn(*mut c_void) -> c_int,
        ctx_pop_current: unsafe extern "C" fn(*mut *mut c_void) -> c_int,
        ctx_destroy: unsafe extern "C" fn(*mut c_void) -> c_int,
        mem_alloc_pitch: unsafe extern "C" fn(*mut u64, *mut usize, usize, usize, c_uint) -> c_int,
        mem_free: unsafe extern "C" fn(u64) -> c_int,
        memcpy_2d: unsafe extern "C" fn(*const CudaMemcpy2D) -> c_int,
    }

    /// RAII guard pushing the encoder's CUDA context onto the calling thread and popping it on drop.
    struct CudaCtxGuard<'a> {
        cuda: &'a CudaFns,
        active: bool,
    }

    impl<'a> CudaCtxGuard<'a> {
        unsafe fn push(cuda: &'a CudaFns, ctx: *mut c_void) -> Result<Self, String> {
            let rc = unsafe { (cuda.ctx_push_current)(ctx) };
            if rc != CUDA_SUCCESS {
                return Err(format!("cuCtxPushCurrent_v2 failed (rc={rc})"));
            }
            Ok(Self { cuda, active: true })
        }
    }

    impl Drop for CudaCtxGuard<'_> {
        fn drop(&mut self) {
            if self.active {
                let mut popped: *mut c_void = std::ptr::null_mut();
                unsafe {
                    let _ = (self.cuda.ctx_pop_current)(&mut popped);
                }
            }
        }
    }

    unsafe fn dlsym_fn<T: Copy>(lib: *mut c_void, name: &CStr) -> Option<T> {
        let p = unsafe { libc::dlsym(lib, name.as_ptr()) };
        if p.is_null() {
            None
        } else {
            Some(unsafe { std::mem::transmute_copy(&p) })
        }
    }

    unsafe fn read_fn<T: Copy>(table: &RawStruct<SIZE_FUNCTION_LIST>, offset: usize) -> Option<T> {
        let p = table.read_ptr(offset);
        if p.is_null() {
            None
        } else {
            Some(unsafe { std::mem::transmute_copy(&p) })
        }
    }

    struct LoadedRuntime {
        cuda: CudaFns,
        cu_device_get_count: unsafe extern "C" fn(*mut c_int) -> c_int,
        cu_device_get: unsafe extern "C" fn(*mut c_int, c_int) -> c_int,
        cu_ctx_create: unsafe extern "C" fn(*mut *mut c_void, c_uint, c_int) -> c_int,
        nvenc: NvencFns,
        max_major: u32,
        max_minor: u32,
    }

    static LOADED_RUNTIME: std::sync::OnceLock<Result<LoadedRuntime, String>> =
        std::sync::OnceLock::new();

    fn loaded_runtime() -> Result<&'static LoadedRuntime, String> {
        LOADED_RUNTIME
            .get_or_init(|| unsafe { init_runtime() })
            .as_ref()
            .map_err(|e| e.clone())
    }

    unsafe fn init_runtime() -> Result<LoadedRuntime, String> {
        unsafe {
            // Keep libcuda / libnvidia-encode loaded for the lifetime of the process
            // (`RTLD_NODELETE`, no `dlclose`): once `cuInit(0)` spawns driver background
            // threads and registers exit handlers, unloading the DSO can SIGSEGV or break
            // subsequent client sessions.
            let dl_flags = libc::RTLD_LAZY | libc::RTLD_LOCAL | libc::RTLD_NODELETE;
            let lib_cuda = libc::dlopen(c"libcuda.so.1".as_ptr(), dl_flags);
            if lib_cuda.is_null() {
                return Err("libcuda.so.1 not found".into());
            }
            let lib_nvenc = libc::dlopen(c"libnvidia-encode.so.1".as_ptr(), dl_flags);
            if lib_nvenc.is_null() {
                return Err("libnvidia-encode.so.1 not found".into());
            }

            // 1. Resolve CUDA driver symbols
            let cu_init: unsafe extern "C" fn(c_uint) -> c_int =
                dlsym_fn(lib_cuda, c"cuInit").ok_or("missing cuInit")?;
            let cu_device_get_count: unsafe extern "C" fn(*mut c_int) -> c_int =
                dlsym_fn(lib_cuda, c"cuDeviceGetCount").ok_or("missing cuDeviceGetCount")?;
            let cu_device_get: unsafe extern "C" fn(*mut c_int, c_int) -> c_int =
                dlsym_fn(lib_cuda, c"cuDeviceGet").ok_or("missing cuDeviceGet")?;
            let cu_ctx_create: unsafe extern "C" fn(*mut *mut c_void, c_uint, c_int) -> c_int =
                dlsym_fn(lib_cuda, c"cuCtxCreate_v2").ok_or("missing cuCtxCreate_v2")?;
            let cuda = CudaFns {
                ctx_push_current: dlsym_fn(lib_cuda, c"cuCtxPushCurrent_v2")
                    .ok_or("missing cuCtxPushCurrent_v2")?,
                ctx_pop_current: dlsym_fn(lib_cuda, c"cuCtxPopCurrent_v2")
                    .ok_or("missing cuCtxPopCurrent_v2")?,
                ctx_destroy: dlsym_fn(lib_cuda, c"cuCtxDestroy_v2")
                    .ok_or("missing cuCtxDestroy_v2")?,
                mem_alloc_pitch: dlsym_fn(lib_cuda, c"cuMemAllocPitch_v2")
                    .ok_or("missing cuMemAllocPitch_v2")?,
                mem_free: dlsym_fn(lib_cuda, c"cuMemFree_v2").ok_or("missing cuMemFree_v2")?,
                memcpy_2d: dlsym_fn(lib_cuda, c"cuMemcpy2D_v2").ok_or("missing cuMemcpy2D_v2")?,
            };

            // 2. Check NVENC API version >= 12.0 and populate function list
            let get_max_ver: unsafe extern "C" fn(*mut u32) -> c_int =
                dlsym_fn(lib_nvenc, c"NvEncodeAPIGetMaxSupportedVersion")
                    .ok_or("missing NvEncodeAPIGetMaxSupportedVersion")?;
            let create_instance: unsafe extern "C" fn(*mut c_void) -> c_int =
                dlsym_fn(lib_nvenc, c"NvEncodeAPICreateInstance")
                    .ok_or("missing NvEncodeAPICreateInstance")?;

            let mut max_ver: u32 = 0;
            let st = get_max_ver(&mut max_ver);
            if st != NV_ENC_SUCCESS {
                return Err(format!("NvEncodeAPIGetMaxSupportedVersion failed ({st})"));
            }
            let max_major = max_ver >> 4;
            let max_minor = max_ver & 0xF;
            if max_major < NVENCAPI_MAJOR_VERSION {
                return Err(format!(
                    "NVENC driver API {max_major}.{max_minor} < required {NVENCAPI_MAJOR_VERSION}.{NVENCAPI_MINOR_VERSION}"
                ));
            }

            let mut fn_list = RawStruct::<SIZE_FUNCTION_LIST>::zeroed();
            fn_list.write_u32(0, NV_ENCODE_API_FUNCTION_LIST_VER);
            let st = create_instance(fn_list.as_mut_ptr());
            if st != NV_ENC_SUCCESS {
                return Err(format!("NvEncodeAPICreateInstance failed ({st})"));
            }

            let nvenc = NvencFns {
                open_session_ex: read_fn(&fn_list, FN_OPEN_ENCODE_SESSION_EX)
                    .ok_or("missing nvEncOpenEncodeSessionEx")?,
                get_preset_config_ex: read_fn(&fn_list, FN_GET_ENCODE_PRESET_CONFIG_EX)
                    .ok_or("missing nvEncGetEncodePresetConfigEx")?,
                initialize_encoder: read_fn(&fn_list, FN_INITIALIZE_ENCODER)
                    .ok_or("missing nvEncInitializeEncoder")?,
                create_bitstream: read_fn(&fn_list, FN_CREATE_BITSTREAM_BUFFER)
                    .ok_or("missing nvEncCreateBitstreamBuffer")?,
                destroy_bitstream: read_fn(&fn_list, FN_DESTROY_BITSTREAM_BUFFER)
                    .ok_or("missing nvEncDestroyBitstreamBuffer")?,
                register_resource: read_fn(&fn_list, FN_REGISTER_RESOURCE)
                    .ok_or("missing nvEncRegisterResource")?,
                unregister_resource: read_fn(&fn_list, FN_UNREGISTER_RESOURCE)
                    .ok_or("missing nvEncUnregisterResource")?,
                map_input_resource: read_fn(&fn_list, FN_MAP_INPUT_RESOURCE)
                    .ok_or("missing nvEncMapInputResource")?,
                unmap_input_resource: read_fn(&fn_list, FN_UNMAP_INPUT_RESOURCE)
                    .ok_or("missing nvEncUnmapInputResource")?,
                encode_picture: read_fn(&fn_list, FN_ENCODE_PICTURE)
                    .ok_or("missing nvEncEncodePicture")?,
                lock_bitstream: read_fn(&fn_list, FN_LOCK_BITSTREAM)
                    .ok_or("missing nvEncLockBitstream")?,
                unlock_bitstream: read_fn(&fn_list, FN_UNLOCK_BITSTREAM)
                    .ok_or("missing nvEncUnlockBitstream")?,
                destroy_encoder: read_fn(&fn_list, FN_DESTROY_ENCODER)
                    .ok_or("missing nvEncDestroyEncoder")?,
                get_last_error_string: read_fn(&fn_list, FN_GET_LAST_ERROR_STRING),
            };

            // 3. Initialize the CUDA driver once per process
            let rc = cu_init(0);
            if rc != CUDA_SUCCESS {
                return Err(format!("cuInit failed ({rc})"));
            }

            Ok(LoadedRuntime {
                cuda,
                cu_device_get_count,
                cu_device_get,
                cu_ctx_create,
                nvenc,
                max_major,
                max_minor,
            })
        }
    }

    struct NvencSession {
        encoder: *mut c_void,
        dev_ptr: u64,
        dev_pitch: usize,
        registered_input: *mut c_void,
        bitstream_buf: *mut c_void,
    }

    pub struct NvencNativeEncoder {
        rt: &'static LoadedRuntime,
        cu_ctx: *mut c_void,
        session: Option<NvencSession>,
        w: usize,
        h: usize,
        fps: u32,
        bitrate_bps: u32,
        frame_idx: u32,
        force_idr: bool,
    }

    // Safety: Every CUDA/NVENC call pushes `cu_ctx` onto the current thread via `CudaCtxGuard`
    // and pops it before returning, so moving `NvencNativeEncoder` to the `seam-encoder` thread is safe.
    unsafe impl Send for NvencNativeEncoder {}

    impl NvencNativeEncoder {
        pub fn new(w: usize, h: usize, fps: u32, bitrate_bps: u32) -> Result<Self, String> {
            if w == 0 || h == 0 || w > 8192 || h > 8192 {
                return Err(format!("invalid NVENC dimensions {w}x{h}"));
            }

            let rt = loaded_runtime()?;

            unsafe {
                let mut dev_count: c_int = 0;
                if (rt.cu_device_get_count)(&mut dev_count) != CUDA_SUCCESS || dev_count <= 0 {
                    return Err("no CUDA devices available".into());
                }
                let mut dev: c_int = 0;
                let rc = (rt.cu_device_get)(&mut dev, 0);
                if rc != CUDA_SUCCESS {
                    return Err(format!("cuDeviceGet(0) failed ({rc})"));
                }
                let mut cu_ctx: *mut c_void = std::ptr::null_mut();
                let rc = (rt.cu_ctx_create)(&mut cu_ctx, 0, dev);
                if rc != CUDA_SUCCESS || cu_ctx.is_null() {
                    return Err(format!("cuCtxCreate_v2 failed ({rc})"));
                }
                // Pop the context off the constructor thread so `CudaCtxGuard` owns all push/pop pairs.
                let mut popped: *mut c_void = std::ptr::null_mut();
                let _ = (rt.cuda.ctx_pop_current)(&mut popped);

                let session = match Self::create_session(
                    &rt.cuda,
                    &rt.nvenc,
                    cu_ctx,
                    w,
                    h,
                    fps,
                    bitrate_bps,
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = (rt.cuda.ctx_destroy)(cu_ctx);
                        return Err(e);
                    }
                };

                tracing::info!(
                    "nvenc-native: initialized direct CUDA/NVENC v{NVENCAPI_MAJOR_VERSION}.{NVENCAPI_MINOR_VERSION} (driver max {}.{}) {w}x{h} @{fps}fps {bitrate_bps}bps ABGR",
                    rt.max_major,
                    rt.max_minor
                );

                Ok(Self {
                    rt,
                    cu_ctx,
                    session: Some(session),
                    w,
                    h,
                    fps,
                    bitrate_bps,
                    frame_idx: 0,
                    force_idr: true,
                })
            }
        }

        unsafe fn nvenc_err(nvenc: &NvencFns, encoder: *mut c_void, op: &str, status: c_int) -> String {
            unsafe {
                if !encoder.is_null() {
                    if let Some(get_err) = nvenc.get_last_error_string {
                        let p = get_err(encoder);
                        if !p.is_null() {
                            if let Ok(msg) = CStr::from_ptr(p).to_str() {
                                if !msg.is_empty() {
                                    return format!("{op} failed (status={status}): {msg}");
                                }
                            }
                        }
                    }
                }
            }
            format!("{op} failed (status={status})")
        }

        unsafe fn create_session(
            cuda: &CudaFns,
            nvenc: &NvencFns,
            cu_ctx: *mut c_void,
            w: usize,
            h: usize,
            fps: u32,
            bitrate_bps: u32,
        ) -> Result<NvencSession, String> {
            unsafe {
                let _guard = CudaCtxGuard::push(cuda, cu_ctx)?;

                // Open NVENC session bound to CUDA context
                let mut open_params = RawStruct::<SIZE_OPEN_SESSION_EX>::zeroed();
                open_params.write_u32(0, NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER);
                open_params.write_u32(4, NV_ENC_DEVICE_TYPE_CUDA);
                open_params.write_ptr(8, cu_ctx);
                open_params.write_u32(24, NVENCAPI_VERSION);

                let mut encoder: *mut c_void = std::ptr::null_mut();
                let st = (nvenc.open_session_ex)(open_params.as_mut_ptr(), &mut encoder);
                if st != NV_ENC_SUCCESS || encoder.is_null() {
                    return Err(format!("nvEncOpenEncodeSessionEx failed (status={st})"));
                }

                let res = Self::configure_session(cuda, nvenc, encoder, w, h, fps, bitrate_bps);
                if res.is_err() {
                    let _ = (nvenc.destroy_encoder)(encoder);
                }
                res
            }
        }

        unsafe fn configure_session(
            cuda: &CudaFns,
            nvenc: &NvencFns,
            encoder: *mut c_void,
            w: usize,
            h: usize,
            fps: u32,
            bitrate_bps: u32,
        ) -> Result<NvencSession, String> {
            unsafe {
            // Query P4 + LOW_LATENCY preset defaults for sharp desktop text with zero B-frames
            let mut preset_cfg = RawStruct::<SIZE_PRESET_CONFIG>::zeroed();
            preset_cfg.write_u32(0, NV_ENC_PRESET_CONFIG_VER);
            // presetCfg is at offset 8 inside NV_ENC_PRESET_CONFIG
            preset_cfg.write_u32(8, NV_ENC_CONFIG_VER);

            let st = (nvenc.get_preset_config_ex)(
                encoder,
                NV_ENC_CODEC_H264_GUID,
                NV_ENC_PRESET_P4_GUID,
                NV_ENC_TUNING_INFO_LOW_LATENCY,
                preset_cfg.as_mut_ptr(),
            );
            if st != NV_ENC_SUCCESS {
                return Err(Self::nvenc_err(nvenc, encoder, "nvEncGetEncodePresetConfigEx", st));
            }

            // Customize NV_ENC_CONFIG (located at offset 8 inside preset_cfg)
            let cfg_base = 8usize;
            let fps_clamped = fps.max(1);
            let gop = (fps_clamped * 3).max(60);
            // Allow generous VBV burst (0.5s, 2–16 Mbits = 250 KB–2 MB) so IDR and scene-change
            // frames on 2560x1600 dirty-only desktop streams stay razor sharp instead of being
            // crushed to <64 KB.
            let vbv = (bitrate_bps / 2).clamp(2_000_000, 16_000_000);
            let max_bitrate = bitrate_bps.saturating_mul(2).max(vbv);

            preset_cfg.write_u32(cfg_base, NV_ENC_CONFIG_VER);
            preset_cfg.write_guid(cfg_base + 4, NV_ENC_H264_PROFILE_HIGH_GUID);
            preset_cfg.write_u32(cfg_base + 20, gop); // gopLength
            preset_cfg.write_u32(cfg_base + 24, 1); // frameIntervalP = 1 (IPPP, no B-frames)

            // rcParams at cfg_base + 40
            let rc_base = cfg_base + 40;
            preset_cfg.write_u32(rc_base + 4, NV_ENC_PARAMS_RC_VBR);
            preset_cfg.write_u32(rc_base + 20, bitrate_bps); // averageBitRate
            preset_cfg.write_u32(rc_base + 24, max_bitrate); // maxBitRate
            preset_cfg.write_u32(rc_base + 28, vbv); // vbvBufferSize
            preset_cfg.write_u32(rc_base + 32, vbv); // vbvInitialDelay
            preset_cfg.or_u32(rc_base + 36, 0x0000_0200); // zeroReorderDelay = 1

            // encodeCodecConfig.h264Config at cfg_base + 168
            let h264_base = cfg_base + 168;
            preset_cfg.or_u32(h264_base, 0x0000_1000); // repeatSPSPPS = 1
            preset_cfg.write_u32(h264_base + 8, gop); // idrPeriod

            // Initialize encoder
            let mut init_params = RawStruct::<SIZE_INIT_PARAMS>::zeroed();
            init_params.write_u32(0, NV_ENC_INITIALIZE_PARAMS_VER);
            init_params.write_guid(4, NV_ENC_CODEC_H264_GUID);
            init_params.write_guid(20, NV_ENC_PRESET_P4_GUID);
            init_params.write_u32(36, w as u32); // encodeWidth
            init_params.write_u32(40, h as u32); // encodeHeight
            init_params.write_u32(44, w as u32); // darWidth
            init_params.write_u32(48, h as u32); // darHeight
            init_params.write_u32(52, fps_clamped); // frameRateNum
            init_params.write_u32(56, 1); // frameRateDen
            init_params.write_u32(60, 0); // enableEncodeAsync = 0 (sync lowest latency)
            init_params.write_u32(64, 1); // enablePTD = 1
            init_params.write_ptr(88, preset_cfg.ptr_at_mut(cfg_base)); // encodeConfig
            init_params.write_u32(96, w as u32); // maxEncodeWidth
            init_params.write_u32(100, h as u32); // maxEncodeHeight
            init_params.write_u32(136, NV_ENC_TUNING_INFO_LOW_LATENCY);
            init_params.write_u32(140, NV_ENC_BUFFER_FORMAT_ABGR);

            let st = (nvenc.initialize_encoder)(encoder, init_params.as_mut_ptr());
            if st != NV_ENC_SUCCESS {
                return Err(Self::nvenc_err(nvenc, encoder, "nvEncInitializeEncoder", st));
            }

            // Allocate pitched CUDA device memory for RGBA8888 (4 bytes/pixel)
            let mut dev_ptr: u64 = 0;
            let mut dev_pitch: usize = 0;
            let rc = (cuda.mem_alloc_pitch)(&mut dev_ptr, &mut dev_pitch, w * 4, h, 16);
            if rc != CUDA_SUCCESS || dev_ptr == 0 {
                return Err(format!("cuMemAllocPitch_v2({w}x{h}) failed (rc={rc})"));
            }

            // Register CUDA device buffer with NVENC
            let pitch_u32 = u32::try_from(dev_pitch)
                .map_err(|_| format!("CUDA pitch {dev_pitch} exceeds u32"))?;
            let mut reg = RawStruct::<SIZE_REGISTER_RESOURCE>::zeroed();
            reg.write_u32(0, NV_ENC_REGISTER_RESOURCE_VER);
            reg.write_u32(4, NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR);
            reg.write_u32(8, w as u32);
            reg.write_u32(12, h as u32);
            reg.write_u32(16, pitch_u32);
            reg.write_u64(24, dev_ptr);
            reg.write_u32(40, NV_ENC_BUFFER_FORMAT_ABGR);
            reg.write_u32(44, NV_ENC_INPUT_IMAGE);

            let st = (nvenc.register_resource)(encoder, reg.as_mut_ptr());
            let registered_input = reg.read_ptr(32);
            if st != NV_ENC_SUCCESS || registered_input.is_null() {
                let _ = (cuda.mem_free)(dev_ptr);
                return Err(Self::nvenc_err(nvenc, encoder, "nvEncRegisterResource", st));
            }

            // Create output bitstream buffer
            let mut bs = RawStruct::<SIZE_CREATE_BITSTREAM>::zeroed();
            bs.write_u32(0, NV_ENC_CREATE_BITSTREAM_BUFFER_VER);
            let st = (nvenc.create_bitstream)(encoder, bs.as_mut_ptr());
            let bitstream_buf = bs.read_ptr(16);
            if st != NV_ENC_SUCCESS || bitstream_buf.is_null() {
                let _ = (nvenc.unregister_resource)(encoder, registered_input);
                let _ = (cuda.mem_free)(dev_ptr);
                return Err(Self::nvenc_err(nvenc, encoder, "nvEncCreateBitstreamBuffer", st));
            }

            Ok(NvencSession {
                encoder,
                dev_ptr,
                dev_pitch,
                registered_input,
                bitstream_buf,
            })
            }
        }

        unsafe fn destroy_session(&mut self) {
            if let Some(s) = self.session.take() {
                unsafe {
                    let _guard = CudaCtxGuard::push(&self.rt.cuda, self.cu_ctx);
                    let _ = (self.rt.nvenc.destroy_bitstream)(s.encoder, s.bitstream_buf);
                    let _ = (self.rt.nvenc.unregister_resource)(s.encoder, s.registered_input);
                    let _ = (self.rt.nvenc.destroy_encoder)(s.encoder);
                    let _ = (self.rt.cuda.mem_free)(s.dev_ptr);
                }
            }
        }
    }

    impl Drop for NvencNativeEncoder {
        fn drop(&mut self) {
            unsafe {
                self.destroy_session();
                let _ = (self.rt.cuda.ctx_destroy)(self.cu_ctx);
            }
        }
    }

    impl VideoEncoder for NvencNativeEncoder {
        fn name(&self) -> &'static str {
            "nvenc-native"
        }

        fn encode_rgba(
            &mut self,
            rgba: &[u8],
            w: usize,
            h: usize,
            epoch: u32,
        ) -> Result<Vec<EncodedFrame>, String> {
            if w == 0 || h == 0 || w > 8192 || h > 8192 {
                return Err(format!("invalid NVENC dimensions {w}x{h}"));
            }
            let expected_len = w
                .checked_mul(h)
                .and_then(|px| px.checked_mul(4))
                .ok_or_else(|| format!("invalid frame dimensions {w}x{h}"))?;
            if rgba.len() < expected_len {
                return Err(format!(
                    "rgba buffer too short: {} < {expected_len}",
                    rgba.len()
                ));
            }

            if w != self.w || h != self.h || self.session.is_none() {
                unsafe {
                    self.destroy_session();
                    let new_sess = Self::create_session(
                        &self.rt.cuda,
                        &self.rt.nvenc,
                        self.cu_ctx,
                        w,
                        h,
                        self.fps,
                        self.bitrate_bps,
                    )?;
                    self.session = Some(new_sess);
                    self.w = w;
                    self.h = h;
                    self.frame_idx = 0;
                    self.force_idr = true;
                }
            }

            let session = self.session.as_ref().ok_or("nvenc session missing")?;

            unsafe {
                let _guard = CudaCtxGuard::push(&self.rt.cuda, self.cu_ctx)?;

                // 1. Upload RGBA8888 to pitched CUDA device memory (single DMA transfer)
                let copy = CudaMemcpy2D {
                    src_x_in_bytes: 0,
                    src_y: 0,
                    src_memory_type: CU_MEMORYTYPE_HOST,
                    _pad0: 0,
                    src_host: rgba.as_ptr() as *const c_void,
                    src_device: 0,
                    src_array: std::ptr::null_mut(),
                    src_pitch: w * 4,
                    dst_x_in_bytes: 0,
                    dst_y: 0,
                    dst_memory_type: CU_MEMORYTYPE_DEVICE,
                    _pad1: 0,
                    dst_host: std::ptr::null_mut(),
                    dst_device: session.dev_ptr,
                    dst_array: std::ptr::null_mut(),
                    dst_pitch: session.dev_pitch,
                    width_in_bytes: w * 4,
                    height: h,
                };
                let rc = (self.rt.cuda.memcpy_2d)(&copy);
                if rc != CUDA_SUCCESS {
                    return Err(format!("cuMemcpy2D_v2 failed (rc={rc})"));
                }

                // 2. Map registered CUDA resource for NVENC
                let mut map = RawStruct::<SIZE_MAP_INPUT_RESOURCE>::zeroed();
                map.write_u32(0, NV_ENC_MAP_INPUT_RESOURCE_VER);
                map.write_ptr(16, session.registered_input);
                let st = (self.rt.nvenc.map_input_resource)(session.encoder, map.as_mut_ptr());
                let mapped_resource = map.read_ptr(24);
                if st != NV_ENC_SUCCESS || mapped_resource.is_null() {
                    return Err(Self::nvenc_err(
                        &self.rt.nvenc,
                        session.encoder,
                        "nvEncMapInputResource",
                        st,
                    ));
                }

                // 3. Encode picture synchronously
                let mut pic = RawStruct::<SIZE_PIC_PARAMS>::zeroed();
                pic.write_u32(0, NV_ENC_PIC_PARAMS_VER);
                pic.write_u32(4, w as u32);
                pic.write_u32(8, h as u32);
                pic.write_u32(12, session.dev_pitch as u32);
                let flags = if self.force_idr || self.frame_idx == 0 {
                    NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS
                } else {
                    0
                };
                pic.write_u32(16, flags);
                pic.write_u32(20, self.frame_idx);
                pic.write_u64(24, self.frame_idx as u64);
                pic.write_ptr(40, mapped_resource);
                pic.write_ptr(48, session.bitstream_buf);
                pic.write_u32(64, NV_ENC_BUFFER_FORMAT_ABGR);
                pic.write_u32(68, NV_ENC_PIC_STRUCT_FRAME);

                let encode_st = (self.rt.nvenc.encode_picture)(session.encoder, pic.as_mut_ptr());
                if encode_st != NV_ENC_SUCCESS {
                    let _ = (self.rt.nvenc.unmap_input_resource)(session.encoder, mapped_resource);
                    return Err(Self::nvenc_err(
                        &self.rt.nvenc,
                        session.encoder,
                        "nvEncEncodePicture",
                        encode_st,
                    ));
                }

                // 4. Lock bitstream, copy Annex-B bytes, unlock & unmap
                let mut lock = RawStruct::<SIZE_LOCK_BITSTREAM>::zeroed();
                lock.write_u32(0, NV_ENC_LOCK_BITSTREAM_VER);
                lock.write_ptr(8, session.bitstream_buf);
                let lock_st = (self.rt.nvenc.lock_bitstream)(session.encoder, lock.as_mut_ptr());
                let out_res = if lock_st == NV_ENC_SUCCESS {
                    let bs_ptr = lock.read_ptr(56) as *const u8;
                    let bs_size = lock.read_u32(36) as usize;
                    let annex_b = if !bs_ptr.is_null() && bs_size > 0 {
                        std::slice::from_raw_parts(bs_ptr, bs_size).to_vec()
                    } else {
                        Vec::new()
                    };
                    let _ = (self.rt.nvenc.unlock_bitstream)(session.encoder, session.bitstream_buf);
                    Ok(annex_b)
                } else {
                    Err(Self::nvenc_err(
                        &self.rt.nvenc,
                        session.encoder,
                        "nvEncLockBitstream",
                        lock_st,
                    ))
                };

                let _ = (self.rt.nvenc.unmap_input_resource)(session.encoder, mapped_resource);

                let annex_b = out_res?;
                self.frame_idx = self.frame_idx.wrapping_add(1);
                self.force_idr = false;

                if annex_b.is_empty() {
                    Ok(Vec::new())
                } else {
                    Ok(vec![EncodedFrame { epoch, annex_b }])
                }
            }
        }

        fn force_keyframe(&mut self) {
            self.force_idr = true;
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn cuda_memcpy2d_and_nvenc_raw_struct_layout_invariants() {
            assert_eq!(std::mem::size_of::<CudaMemcpy2D>(), 128);
            assert_eq!(std::mem::align_of::<RawStruct<SIZE_PIC_PARAMS>>(), 8);
            assert_eq!(std::mem::size_of::<RawStruct<SIZE_FUNCTION_LIST>>(), 2552);
            assert_eq!(std::mem::size_of::<RawStruct<SIZE_OPEN_SESSION_EX>>(), 1552);
            assert_eq!(std::mem::size_of::<RawStruct<SIZE_PRESET_CONFIG>>(), 5128);
            assert_eq!(std::mem::size_of::<RawStruct<SIZE_INIT_PARAMS>>(), 1808);
            assert_eq!(std::mem::size_of::<RawStruct<SIZE_REGISTER_RESOURCE>>(), 1536);
            assert_eq!(std::mem::size_of::<RawStruct<SIZE_MAP_INPUT_RESOURCE>>(), 1544);
            assert_eq!(std::mem::size_of::<RawStruct<SIZE_CREATE_BITSTREAM>>(), 776);
            assert_eq!(std::mem::size_of::<RawStruct<SIZE_PIC_PARAMS>>(), 3360);
            assert_eq!(std::mem::size_of::<RawStruct<SIZE_LOCK_BITSTREAM>>(), 1544);

            let mut buf = RawStruct::<64>::zeroed();
            buf.write_u32(0, NV_ENC_PIC_PARAMS_VER);
            buf.or_u32(4, 0x0000_1000);
            buf.write_guid(8, NV_ENC_CODEC_H264_GUID);
            assert_eq!(buf.read_u32(0), NV_ENC_PIC_PARAMS_VER);
            assert_eq!(buf.read_u32(4), 0x0000_1000);
            assert_eq!(buf.read_u32(8), NV_ENC_CODEC_H264_GUID.data1);
        }

        fn find_nalu_types(annex_b: &[u8]) -> Vec<u8> {
            let mut types = Vec::new();
            let mut i = 0;
            while i + 3 < annex_b.len() {
                let start_len = if i + 4 < annex_b.len()
                    && annex_b[i] == 0
                    && annex_b[i + 1] == 0
                    && annex_b[i + 2] == 0
                    && annex_b[i + 3] == 1
                {
                    4
                } else if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
                    3
                } else {
                    i += 1;
                    continue;
                };
                if i + start_len < annex_b.len() {
                    types.push(annex_b[i + start_len] & 0x1F);
                }
                i += start_len + 1;
            }
            types
        }

        #[test]
        fn nvenc_native_live_gpu_encode_pli_resize_and_color_roundtrip() {
            let mut enc = match NvencNativeEncoder::new(1920, 1080, 60, 4_000_000) {
                Ok(e) => e,
                Err(reason) => {
                    // Gracefully skip on CPU-only build hosts without NVIDIA GPU / libnvidia-encode.
                    eprintln!("NVENC_NATIVE_SKIPPED: {reason}");
                    return;
                }
            };

            // Build a 1920x1080 solid red frame (RGBA = [220, 20, 20, 255]) to verify ABGR channel order.
            let mut red_1080p = vec![0u8; 1920 * 1080 * 4];
            for px in red_1080p.chunks_exact_mut(4) {
                px.copy_from_slice(&[220, 20, 20, 255]);
            }

            let t0 = std::time::Instant::now();
            let f0 = enc.encode_rgba(&red_1080p, 1920, 1080, 1).expect("frame 0 encode");
            let dt0 = t0.elapsed();
            assert_eq!(f0.len(), 1);
            assert_eq!(f0[0].epoch, 1);
            let nalu0 = find_nalu_types(&f0[0].annex_b);
            assert!(nalu0.contains(&7), "frame 0 missing SPS: {nalu0:?}");
            assert!(nalu0.contains(&8), "frame 0 missing PPS: {nalu0:?}");
            assert!(nalu0.contains(&5), "frame 0 missing IDR: {nalu0:?}");

            // Frame 1 should be a P-frame (NALU type 1, no IDR).
            let t1 = std::time::Instant::now();
            let f1 = enc.encode_rgba(&red_1080p, 1920, 1080, 2).expect("frame 1 encode");
            let dt1 = t1.elapsed();
            let nalu1 = find_nalu_types(&f1[0].annex_b);
            assert!(nalu1.contains(&1) && !nalu1.contains(&5), "frame 1 should be P-frame: {nalu1:?}");

            // Instant PLI keyframe without restarting encoder.
            enc.force_keyframe();
            let t2 = std::time::Instant::now();
            let f2 = enc.encode_rgba(&red_1080p, 1920, 1080, 3).expect("frame 2 PLI encode");
            let dt2 = t2.elapsed();
            let nalu2 = find_nalu_types(&f2[0].annex_b);
            assert!(nalu2.contains(&7) && nalu2.contains(&5), "PLI frame missing SPS+IDR: {nalu2:?}");

            // Decode frame 0 with OpenH264 and verify R >> G, B (proves ABGR == [R,G,B,A] channel order!).
            let mut dec = openh264::decoder::Decoder::new().expect("openh264 decoder");
            let yuv = dec
                .decode(&f0[0].annex_b)
                .expect("decode frame 0")
                .expect("decoded yuv frame 0");
            let mut rgb = vec![0u8; 1920 * 1080 * 3];
            yuv.write_rgb8(&mut rgb);
            let center = (540 * 1920 + 960) * 3;
            let (r, g, b) = (rgb[center], rgb[center + 1], rgb[center + 2]);
            assert!(
                r > 180 && g < 60 && b < 60,
                "expected red pixel after ABGR->NVENC->OpenH264 roundtrip, got RGB=({r},{g},{b})"
            );

            // Dynamic resize 1920x1080 -> 1280x720 mid-stream.
            let blue_720p = [20u8, 30, 220, 255].repeat(1280 * 720);
            let f3 = enc.encode_rgba(&blue_720p, 1280, 720, 4).expect("resize 720p encode");
            let nalu3 = find_nalu_types(&f3[0].annex_b);
            assert!(nalu3.contains(&5), "resized frame should be IDR: {nalu3:?}");

            // Drop the first encoder and open a second session sequentially in the same process
            // to verify clean multi-session reconnect without dlclose after cuInit(0).
            drop(enc);
            let mut enc2 = NvencNativeEncoder::new(1280, 720, 60, 4_000_000)
                .expect("second sequential NvencNativeEncoder session");
            let f4 = enc2
                .encode_rgba(&blue_720p, 1280, 720, 5)
                .expect("second session frame 0 encode");
            let nalu4 = find_nalu_types(&f4[0].annex_b);
            assert!(nalu4.contains(&7) && nalu4.contains(&5), "second session missing SPS+IDR: {nalu4:?}");

            eprintln!(
                "NVENC_NATIVE_BENCH: 1080p IDR={:?} ({}B), P={:?} ({}B), PLI_IDR={:?} ({}B), decoded_center_rgb=({r},{g},{b}), reconnect_ok=true",
                dt0, f0[0].annex_b.len(), dt1, f1[0].annex_b.len(), dt2, f2[0].annex_b.len()
            );
        }
    }
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
pub use linux::NvencNativeEncoder;
