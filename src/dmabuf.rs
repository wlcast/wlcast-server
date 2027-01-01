//! Linux DMA-BUF (`zwp_linux_dmabuf_v1`) buffer validation, format-table helpers,
//! and two-tier RGBA8888 pixel readback:
//!
//! 1. **Tier 1 (fast direct `mmap`)**: for single-plane linear DMA-BUFs (`DRM_FORMAT_MOD_LINEAR`
//!    or implicit `DRM_FORMAT_MOD_INVALID`) backed by CPU-mappable memory (`udmabuf`, `memfd`,
//!    `vgem`, `i915`, `amdgpu`, `virtio-gpu`). Synchronizes via `DMA_BUF_IOCTL_SYNC` and uses
//!    page-aligned `mmap` with `fstat` bounds checking (zero GPU library dependencies).
//! 2. **Tier 2 (runtime `dlopen` Surfaceless EGL + GLES2 fallback)**: automatically used when
//!    direct `mmap` fails (e.g. VRAM-only NVIDIA proprietary `nvidia-drm` buffers) or when a
//!    client submits a tiled GPU modifier. Dynamically loads `libEGL.so.1` and `libGLESv2.so.2`
//!    at runtime so there are zero compile-time C library dependencies.

/// DRM fourcc helper (`fourcc_code(a, b, c, d)`).
pub const fn drm_fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
    (a as u32) | ((b as u32) << 8) | ((c as u32) << 16) | ((d as u32) << 24)
}

pub const DRM_FORMAT_ARGB8888: u32 = drm_fourcc(b'A', b'R', b'2', b'4');
pub const DRM_FORMAT_XRGB8888: u32 = drm_fourcc(b'X', b'R', b'2', b'4');
pub const DRM_FORMAT_ABGR8888: u32 = drm_fourcc(b'A', b'B', b'2', b'4');
pub const DRM_FORMAT_XBGR8888: u32 = drm_fourcc(b'X', b'B', b'2', b'4');

pub const DRM_FORMAT_MOD_LINEAR: u64 = 0x0000_0000_0000_0000;
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

pub const SUPPORTED_DRM_FORMATS: [u32; 4] = [
    DRM_FORMAT_ARGB8888,
    DRM_FORMAT_XRGB8888,
    DRM_FORMAT_ABGR8888,
    DRM_FORMAT_XBGR8888,
];

pub const MAX_DMABUF_DIM: u32 = 16_384;
pub const MAX_DMABUF_PLANES: usize = 4;

pub fn is_supported_drm_format(format: u32) -> bool {
    SUPPORTED_DRM_FORMATS.contains(&format)
}

pub fn format_is_opaque(format: u32) -> bool {
    matches!(format, DRM_FORMAT_XRGB8888 | DRM_FORMAT_XBGR8888)
}

/// Converts a single-plane 32-bpp DRM fourcc pixel buffer into tightly packed top-down RGBA8888.
pub fn convert_drm_pixels_to_rgba(
    src: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    format: u32,
    y_invert: bool,
) -> Option<Vec<u8>> {
    if width == 0 || height == 0 || width > MAX_DMABUF_DIM as usize || height > MAX_DMABUF_DIM as usize {
        return None;
    }
    let row_bytes = width.checked_mul(4)?;
    if stride < row_bytes {
        return None;
    }
    let required = height.checked_sub(1)?.checked_mul(stride)?.checked_add(row_bytes)?;
    if src.len() < required {
        return None;
    }
    if !is_supported_drm_format(format) {
        return None;
    }

    let mut out = vec![0u8; width.checked_mul(height)?.checked_mul(4)?];
    for dst_y in 0..height {
        let src_y = if y_invert { height - 1 - dst_y } else { dst_y };
        let src_row = &src[src_y * stride..src_y * stride + row_bytes];
        let dst_row = &mut out[dst_y * row_bytes..(dst_y + 1) * row_bytes];
        match format {
            DRM_FORMAT_ARGB8888 => {
                // Little-endian memory layout: [B, G, R, A]
                for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = s[3];
                }
            }
            DRM_FORMAT_XRGB8888 => {
                // Little-endian memory layout: [B, G, R, X]
                for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 0xFF;
                }
            }
            DRM_FORMAT_ABGR8888 => {
                // Little-endian memory layout: [R, G, B, A]
                dst_row.copy_from_slice(src_row);
            }
            DRM_FORMAT_XBGR8888 => {
                // Little-endian memory layout: [R, G, B, X]
                for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                    d[0] = s[0];
                    d[1] = s[1];
                    d[2] = s[2];
                    d[3] = 0xFF;
                }
            }
            _ => return None,
        }
    }
    Some(out)
}

/// Encodes `(fourcc, modifier)` pairs into the `zwp_linux_dmabuf_feedback_v1` binary
/// `format_table` layout (16 bytes per entry: `u32 format`, `u32 pad=0`, `u64 modifier`).
pub fn encode_format_table(pairs: &[(u32, u64)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pairs.len() * 16);
    for &(fmt, modifier) in pairs {
        out.extend_from_slice(&fmt.to_ne_bytes());
        out.extend_from_slice(&0u32.to_ne_bytes());
        out.extend_from_slice(&modifier.to_ne_bytes());
    }
    out
}

/// Encodes `0..count` indices as little-endian `u16` bytes for `tranche_formats`.
pub fn encode_tranche_indices(count: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(count * 2);
    for i in 0..count {
        if let Ok(idx) = u16::try_from(i) {
            out.extend_from_slice(&idx.to_ne_bytes());
        }
    }
    out
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::linux::fs::MetadataExt;
    use std::sync::Arc;

    use super::{
        convert_drm_pixels_to_rgba, encode_format_table, format_is_opaque,
        is_supported_drm_format, DRM_FORMAT_MOD_INVALID, DRM_FORMAT_MOD_LINEAR, MAX_DMABUF_DIM,
        SUPPORTED_DRM_FORMATS,
    };

    const DMA_BUF_SYNC_READ: u64 = 1 << 0;
    const DMA_BUF_SYNC_START: u64 = 0 << 2;
    const DMA_BUF_SYNC_END: u64 = 1 << 2;
    // `_IOW('b', 0, struct dma_buf_sync)` on Linux (x86_64 / aarch64).
    const DMA_BUF_IOCTL_SYNC: u64 = 0x4008_6200;

    #[repr(C)]
    struct DmaBufSync {
        flags: u64,
    }

    #[derive(Debug)]
    pub struct DmabufPlane {
        pub fd: OwnedFd,
        pub plane_idx: u32,
        pub offset: u32,
        pub stride: u32,
        pub modifier: u64,
    }

    pub struct DmabufBufferData {
        pub width: u32,
        pub height: u32,
        pub format: u32,
        pub y_invert: bool,
        pub planes: Vec<DmabufPlane>,
    }

    impl DmabufBufferData {
        pub fn modifier(&self) -> u64 {
            self.planes
                .first()
                .map(|p| p.modifier)
                .unwrap_or(DRM_FORMAT_MOD_INVALID)
        }
    }

    struct MmapGuard {
        ptr: *mut c_void,
        len: usize,
        fd: c_int,
    }

    impl Drop for MmapGuard {
        fn drop(&mut self) {
            if !self.ptr.is_null() && self.len > 0 {
                unsafe {
                    libc::munmap(self.ptr, self.len);
                }
            }
            let sync_end = DmaBufSync {
                flags: DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ,
            };
            let _ = unsafe { libc::ioctl(self.fd, DMA_BUF_IOCTL_SYNC as _, &sync_end) };
        }
    }

    /// Tier 1: fast direct `DMA_BUF_IOCTL_SYNC` + page-aligned `mmap` readback for
    /// single-plane linear / implicit-modifier DMA-BUFs.
    pub fn read_dmabuf_via_mmap(buf: &DmabufBufferData) -> Option<Vec<u8>> {
        if buf.planes.len() != 1 {
            return None;
        }
        let plane = &buf.planes[0];
        if plane.modifier != DRM_FORMAT_MOD_LINEAR && plane.modifier != DRM_FORMAT_MOD_INVALID {
            return None;
        }
        if buf.width == 0 || buf.height == 0 || buf.width > MAX_DMABUF_DIM || buf.height > MAX_DMABUF_DIM {
            return None;
        }
        let width = buf.width as usize;
        let height = buf.height as usize;
        let stride = plane.stride as usize;
        let offset = plane.offset as usize;
        let row_bytes = width.checked_mul(4)?;
        if stride < row_bytes {
            return None;
        }
        let bytes_needed = height.checked_sub(1)?.checked_mul(stride)?.checked_add(row_bytes)?;
        let end_offset = offset.checked_add(bytes_needed)?;

        let raw_fd = plane.fd.as_raw_fd();

        // Bounds-check against fstat size to prevent SIGBUS on truncated/empty fds.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(raw_fd, &mut st) } != 0
            || st.st_size <= 0
            || (end_offset as u64) > (st.st_size as u64)
        {
            return None;
        }

        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let page_size = if page_size > 0 {
            page_size as usize
        } else {
            4096
        };
        let page_offset = offset & !(page_size - 1);
        let in_page = offset - page_offset;
        let map_len = in_page.checked_add(bytes_needed)?;

        let sync_start = DmaBufSync {
            flags: DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ,
        };
        // Ignore ENOTTY/EINVAL so memfd-backed test buffers also work seamlessly.
        let _ = unsafe { libc::ioctl(raw_fd, DMA_BUF_IOCTL_SYNC as _, &sync_start) };

        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                raw_fd,
                page_offset as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            let sync_end = DmaBufSync {
                flags: DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ,
            };
            let _ = unsafe { libc::ioctl(raw_fd, DMA_BUF_IOCTL_SYNC as _, &sync_end) };
            return None;
        }
        let _guard = MmapGuard {
            ptr,
            len: map_len,
            fd: raw_fd,
        };

        // SAFETY: mmap succeeded for `map_len` bytes and `_guard` keeps it mapped until return.
        let mapped = unsafe { std::slice::from_raw_parts(ptr as *const u8, map_len) };
        convert_drm_pixels_to_rgba(
            &mapped[in_page..in_page + bytes_needed],
            width,
            height,
            stride,
            buf.format,
            buf.y_invert,
        )
    }

    /// Returns `true` when a DRM render node's sysfs `device/uevent` belongs to a
    /// real hardware/virtualized GPU driver rather than software-only `vgem` (which
    /// lacks a bus device and causes `libdrm` `drmGetDeviceFromDevId` / Xwayland glamor
    /// to fail on WSL2 and minimal containers).
    pub(crate) fn is_usable_drm_device_uevent(uevent: &str) -> bool {
        let mut saw_any = false;
        for line in uevent.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            saw_any = true;
            if let Some(drv) = trimmed.strip_prefix("DRIVER=") {
                if drv.eq_ignore_ascii_case("vgem") {
                    return false;
                }
            }
        }
        saw_any
    }

    fn drm_render_node_has_usable_device(idx: u32) -> bool {
        let uevent_path = format!("/sys/class/drm/renderD{idx}/device/uevent");
        let Ok(content) = std::fs::read_to_string(&uevent_path) else {
            return false;
        };
        is_usable_drm_device_uevent(&content)
    }

    /// Discovers a Linux DRM render node's `st_rdev` (`dev_t`) for
    /// `zwp_linux_dmabuf_feedback_v1.main_device`.
    pub fn find_drm_render_device() -> Option<u64> {
        for idx in 128..136 {
            if !drm_render_node_has_usable_device(idx) {
                continue;
            }
            let path = format!("/dev/dri/renderD{idx}");
            if let Ok(file) = std::fs::File::open(&path) {
                if let Ok(meta) = file.metadata() {
                    let rdev = meta.st_rdev();
                    if rdev != 0 {
                        return Some(rdev);
                    }
                }
            }
        }
        None
    }

    /// Creates a sealed anonymous `memfd` containing the v4 `format_table` bytes.
    pub fn build_format_table_memfd(pairs: &[(u32, u64)]) -> std::io::Result<(OwnedFd, u32)> {
        let bytes = encode_format_table(pairs);
        let raw_fd = unsafe {
            libc::memfd_create(
                c"seam-dmabuf-formats".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if raw_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let mut file = std::fs::File::from(owned);
        file.write_all(&bytes)?;
        let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE | libc::F_SEAL_SEAL;
        let _ = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) };
        Ok((OwnedFd::from(file), bytes.len() as u32))
    }

    // ---- Tier 2: runtime dlopen Surfaceless EGL + GLES2 DMA-BUF Importer ----

    type EglDisplay = *mut c_void;
    type EglContext = *mut c_void;
    type EglSurface = *mut c_void;
    type EglConfig = *mut c_void;
    type EglImageKhr = *mut c_void;
    type EglInt = i32;
    type EglEnum = u32;
    type EglBoolean = u32;

    const EGL_FALSE: EglBoolean = 0;
    const EGL_NO_DISPLAY: EglDisplay = std::ptr::null_mut();
    const EGL_NO_CONTEXT: EglContext = std::ptr::null_mut();
    const EGL_NO_SURFACE: EglSurface = std::ptr::null_mut();
    const EGL_NO_IMAGE_KHR: EglImageKhr = std::ptr::null_mut();
    const EGL_DEFAULT_DISPLAY: *mut c_void = std::ptr::null_mut();
    const EGL_NONE: EglInt = 0x3038;
    const EGL_RED_SIZE: EglInt = 0x3024;
    const EGL_GREEN_SIZE: EglInt = 0x3023;
    const EGL_BLUE_SIZE: EglInt = 0x3022;
    const EGL_ALPHA_SIZE: EglInt = 0x3021;
    const EGL_SURFACE_TYPE: EglInt = 0x3033;
    const EGL_PBUFFER_BIT: EglInt = 0x0001;
    const EGL_RENDERABLE_TYPE: EglInt = 0x3040;
    const EGL_OPENGL_ES2_BIT: EglInt = 0x0004;
    const EGL_OPENGL_ES_API: EglEnum = 0x30A0;
    const EGL_CONTEXT_CLIENT_VERSION: EglInt = 0x3098;
    const EGL_EXTENSIONS: EglInt = 0x3055;
    const EGL_PLATFORM_DEVICE_EXT: EglEnum = 0x313F;
    const EGL_PLATFORM_SURFACELESS_MESA: EglEnum = 0x31DD;
    const EGL_LINUX_DMA_BUF_EXT: EglEnum = 0x3270;
    const EGL_WIDTH: EglInt = 0x3057;
    const EGL_HEIGHT: EglInt = 0x3056;
    const EGL_LINUX_DRM_FOURCC_EXT: EglInt = 0x3271;
    const EGL_DMA_BUF_PLANE0_FD_EXT: EglInt = 0x3272;
    const EGL_DMA_BUF_PLANE0_OFFSET_EXT: EglInt = 0x3273;
    const EGL_DMA_BUF_PLANE0_PITCH_EXT: EglInt = 0x3274;
    const EGL_DMA_BUF_PLANE1_FD_EXT: EglInt = 0x3275;
    const EGL_DMA_BUF_PLANE1_OFFSET_EXT: EglInt = 0x3276;
    const EGL_DMA_BUF_PLANE1_PITCH_EXT: EglInt = 0x3277;
    const EGL_DMA_BUF_PLANE2_FD_EXT: EglInt = 0x3278;
    const EGL_DMA_BUF_PLANE2_OFFSET_EXT: EglInt = 0x3279;
    const EGL_DMA_BUF_PLANE2_PITCH_EXT: EglInt = 0x327A;
    const EGL_DMA_BUF_PLANE3_FD_EXT: EglInt = 0x3440;
    const EGL_DMA_BUF_PLANE3_OFFSET_EXT: EglInt = 0x3441;
    const EGL_DMA_BUF_PLANE3_PITCH_EXT: EglInt = 0x3442;
    const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: EglInt = 0x3443;
    const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: EglInt = 0x3444;
    const EGL_DMA_BUF_PLANE1_MODIFIER_LO_EXT: EglInt = 0x3445;
    const EGL_DMA_BUF_PLANE1_MODIFIER_HI_EXT: EglInt = 0x3446;
    const EGL_DMA_BUF_PLANE2_MODIFIER_LO_EXT: EglInt = 0x3447;
    const EGL_DMA_BUF_PLANE2_MODIFIER_HI_EXT: EglInt = 0x3448;
    const EGL_DMA_BUF_PLANE3_MODIFIER_LO_EXT: EglInt = 0x3449;
    const EGL_DMA_BUF_PLANE3_MODIFIER_HI_EXT: EglInt = 0x344A;

    const GL_TEXTURE_2D: c_uint = 0x0DE1;
    const GL_TEXTURE_MIN_FILTER: c_uint = 0x2801;
    const GL_TEXTURE_MAG_FILTER: c_uint = 0x2800;
    const GL_NEAREST: c_int = 0x2600;
    const GL_FRAMEBUFFER: c_uint = 0x8D40;
    const GL_COLOR_ATTACHMENT0: c_uint = 0x8CE0;
    const GL_FRAMEBUFFER_COMPLETE: c_uint = 0x8CD5;
    const GL_RGBA: c_uint = 0x1908;
    const GL_UNSIGNED_BYTE: c_uint = 0x1401;
    const GL_PACK_ALIGNMENT: c_uint = 0x0D05;

    const PLANE_ATTRS: [(EglInt, EglInt, EglInt, EglInt, EglInt); 4] = [
        (
            EGL_DMA_BUF_PLANE0_FD_EXT,
            EGL_DMA_BUF_PLANE0_OFFSET_EXT,
            EGL_DMA_BUF_PLANE0_PITCH_EXT,
            EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
            EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
        ),
        (
            EGL_DMA_BUF_PLANE1_FD_EXT,
            EGL_DMA_BUF_PLANE1_OFFSET_EXT,
            EGL_DMA_BUF_PLANE1_PITCH_EXT,
            EGL_DMA_BUF_PLANE1_MODIFIER_LO_EXT,
            EGL_DMA_BUF_PLANE1_MODIFIER_HI_EXT,
        ),
        (
            EGL_DMA_BUF_PLANE2_FD_EXT,
            EGL_DMA_BUF_PLANE2_OFFSET_EXT,
            EGL_DMA_BUF_PLANE2_PITCH_EXT,
            EGL_DMA_BUF_PLANE2_MODIFIER_LO_EXT,
            EGL_DMA_BUF_PLANE2_MODIFIER_HI_EXT,
        ),
        (
            EGL_DMA_BUF_PLANE3_FD_EXT,
            EGL_DMA_BUF_PLANE3_OFFSET_EXT,
            EGL_DMA_BUF_PLANE3_PITCH_EXT,
            EGL_DMA_BUF_PLANE3_MODIFIER_LO_EXT,
            EGL_DMA_BUF_PLANE3_MODIFIER_HI_EXT,
        ),
    ];

    unsafe fn dlsym_fn<T>(lib: *mut c_void, name: &CStr) -> Option<T> {
        let ptr = unsafe { libc::dlsym(lib, name.as_ptr()) };
        if ptr.is_null() {
            None
        } else {
            Some(unsafe { std::mem::transmute_copy(&ptr) })
        }
    }

    pub struct EglDmabufImporter {
        lib_egl: *mut c_void,
        lib_gles: *mut c_void,
        display: EglDisplay,
        context: EglContext,
        tex: c_uint,
        fbo: c_uint,
        has_modifiers_ext: bool,
        egl_make_current: unsafe extern "C" fn(EglDisplay, EglSurface, EglSurface, EglContext) -> EglBoolean,
        egl_destroy_context: unsafe extern "C" fn(EglDisplay, EglContext) -> EglBoolean,
        egl_terminate: unsafe extern "C" fn(EglDisplay) -> EglBoolean,
        egl_create_image: unsafe extern "C" fn(EglDisplay, EglContext, EglEnum, *mut c_void, *const EglInt) -> EglImageKhr,
        egl_destroy_image: unsafe extern "C" fn(EglDisplay, EglImageKhr) -> EglBoolean,
        egl_query_modifiers: Option<
            unsafe extern "C" fn(EglDisplay, EglInt, EglInt, *mut u64, *mut EglBoolean, *mut EglInt) -> EglBoolean,
        >,
        gl_bind_texture: unsafe extern "C" fn(c_uint, c_uint),
        gl_delete_textures: unsafe extern "C" fn(c_int, *const c_uint),
        gl_egl_image_target_tex_2d: unsafe extern "C" fn(c_uint, EglImageKhr),
        gl_bind_framebuffer: unsafe extern "C" fn(c_uint, c_uint),
        gl_delete_framebuffers: unsafe extern "C" fn(c_int, *const c_uint),
        gl_framebuffer_texture_2d: unsafe extern "C" fn(c_uint, c_uint, c_uint, c_uint, c_int),
        gl_check_framebuffer_status: unsafe extern "C" fn(c_uint) -> c_uint,
        gl_get_error: unsafe extern "C" fn() -> c_uint,
        gl_pixel_storei: unsafe extern "C" fn(c_uint, c_int),
        gl_read_pixels: unsafe extern "C" fn(c_int, c_int, c_int, c_int, c_uint, c_uint, *mut c_void),
    }

    impl EglDmabufImporter {
        /// Attempts to initialize a headless surfaceless EGL + GLES2 context via `dlopen`.
        /// Returns `None` cleanly on systems without EGL/GLES2 or without DMA-BUF import support.
        pub fn try_new() -> Option<Self> {
            unsafe {
                let lib_egl = libc::dlopen(
                    c"libEGL.so.1".as_ptr(),
                    libc::RTLD_LAZY | libc::RTLD_LOCAL,
                );
                if lib_egl.is_null() {
                    return None;
                }
                let lib_gles = libc::dlopen(
                    c"libGLESv2.so.2".as_ptr(),
                    libc::RTLD_LAZY | libc::RTLD_LOCAL,
                );
                if lib_gles.is_null() {
                    libc::dlclose(lib_egl);
                    return None;
                }

                let cleanup_libs = |egl: *mut c_void, gles: *mut c_void| {
                    libc::dlclose(gles);
                    libc::dlclose(egl);
                };

                let egl_get_proc: unsafe extern "C" fn(*const c_char) -> *mut c_void =
                    match dlsym_fn(lib_egl, c"eglGetProcAddress") {
                        Some(f) => f,
                        None => {
                            cleanup_libs(lib_egl, lib_gles);
                            return None;
                        }
                    };
                let egl_get_display: unsafe extern "C" fn(*mut c_void) -> EglDisplay =
                    match dlsym_fn(lib_egl, c"eglGetDisplay") {
                        Some(f) => f,
                        None => {
                            cleanup_libs(lib_egl, lib_gles);
                            return None;
                        }
                    };
                let egl_initialize: unsafe extern "C" fn(EglDisplay, *mut EglInt, *mut EglInt) -> EglBoolean =
                    match dlsym_fn(lib_egl, c"eglInitialize") {
                        Some(f) => f,
                        None => {
                            cleanup_libs(lib_egl, lib_gles);
                            return None;
                        }
                    };
                let egl_query_string: unsafe extern "C" fn(EglDisplay, EglInt) -> *const c_char =
                    match dlsym_fn(lib_egl, c"eglQueryString") {
                        Some(f) => f,
                        None => {
                            cleanup_libs(lib_egl, lib_gles);
                            return None;
                        }
                    };
                let egl_choose_config: unsafe extern "C" fn(
                    EglDisplay,
                    *const EglInt,
                    *mut EglConfig,
                    EglInt,
                    *mut EglInt,
                ) -> EglBoolean = match dlsym_fn(lib_egl, c"eglChooseConfig") {
                    Some(f) => f,
                    None => {
                        cleanup_libs(lib_egl, lib_gles);
                        return None;
                    }
                };
                let egl_bind_api: unsafe extern "C" fn(EglEnum) -> EglBoolean =
                    match dlsym_fn(lib_egl, c"eglBindAPI") {
                        Some(f) => f,
                        None => {
                            cleanup_libs(lib_egl, lib_gles);
                            return None;
                        }
                    };
                let egl_create_context: unsafe extern "C" fn(
                    EglDisplay,
                    EglConfig,
                    EglContext,
                    *const EglInt,
                ) -> EglContext = match dlsym_fn(lib_egl, c"eglCreateContext") {
                    Some(f) => f,
                    None => {
                        cleanup_libs(lib_egl, lib_gles);
                        return None;
                    }
                };
                let egl_make_current: unsafe extern "C" fn(
                    EglDisplay,
                    EglSurface,
                    EglSurface,
                    EglContext,
                ) -> EglBoolean = match dlsym_fn(lib_egl, c"eglMakeCurrent") {
                    Some(f) => f,
                    None => {
                        cleanup_libs(lib_egl, lib_gles);
                        return None;
                    }
                };
                let egl_destroy_context: unsafe extern "C" fn(EglDisplay, EglContext) -> EglBoolean =
                    match dlsym_fn(lib_egl, c"eglDestroyContext") {
                        Some(f) => f,
                        None => {
                            cleanup_libs(lib_egl, lib_gles);
                            return None;
                        }
                    };
                let egl_terminate: unsafe extern "C" fn(EglDisplay) -> EglBoolean =
                    match dlsym_fn(lib_egl, c"eglTerminate") {
                        Some(f) => f,
                        None => {
                            cleanup_libs(lib_egl, lib_gles);
                            return None;
                        }
                    };

                // Prefer EGL_PLATFORM_SURFACELESS_MESA (Mesa), then EGL_PLATFORM_DEVICE_EXT
                // (NVIDIA / headless DRM), then EGL_DEFAULT_DISPLAY.
                let mut candidates: Vec<EglDisplay> = Vec::new();
                let get_plat_ptr = egl_get_proc(c"eglGetPlatformDisplayEXT".as_ptr());
                if !get_plat_ptr.is_null() {
                    let egl_get_platform_display: unsafe extern "C" fn(
                        EglEnum,
                        *mut c_void,
                        *const EglInt,
                    ) -> EglDisplay = std::mem::transmute_copy(&get_plat_ptr);
                    let d = egl_get_platform_display(
                        EGL_PLATFORM_SURFACELESS_MESA,
                        EGL_DEFAULT_DISPLAY,
                        std::ptr::null(),
                    );
                    if d != EGL_NO_DISPLAY {
                        candidates.push(d);
                    }
                    let query_devs_ptr = egl_get_proc(c"eglQueryDevicesEXT".as_ptr());
                    if !query_devs_ptr.is_null() {
                        let egl_query_devices: unsafe extern "C" fn(
                            EglInt,
                            *mut *mut c_void,
                            *mut EglInt,
                        ) -> EglBoolean = std::mem::transmute_copy(&query_devs_ptr);
                        let mut devs: [*mut c_void; 8] = [std::ptr::null_mut(); 8];
                        let mut num_devs: EglInt = 0;
                        if egl_query_devices(
                            devs.len() as EglInt,
                            devs.as_mut_ptr(),
                            &mut num_devs,
                        ) != EGL_FALSE
                        {
                            for dev in devs.iter().take((num_devs.max(0) as usize).min(devs.len())) {
                                if !dev.is_null() {
                                    let d = egl_get_platform_display(
                                        EGL_PLATFORM_DEVICE_EXT,
                                        *dev,
                                        std::ptr::null(),
                                    );
                                    if d != EGL_NO_DISPLAY && !candidates.contains(&d) {
                                        candidates.push(d);
                                    }
                                }
                            }
                        }
                    }
                }
                let def_dpy = egl_get_display(EGL_DEFAULT_DISPLAY);
                if def_dpy != EGL_NO_DISPLAY && !candidates.contains(&def_dpy) {
                    candidates.push(def_dpy);
                }

                let mut chosen: Option<(EglDisplay, EglInt, EglInt, bool, bool)> = None;
                for d in candidates {
                    let mut major = 0;
                    let mut minor = 0;
                    if egl_initialize(d, &mut major, &mut minor) == EGL_FALSE {
                        tracing::debug!("wayland dmabuf: eglInitialize failed on candidate display");
                        continue;
                    }
                    let ext_ptr = egl_query_string(d, EGL_EXTENSIONS);
                    let exts = if ext_ptr.is_null() {
                        ""
                    } else {
                        CStr::from_ptr(ext_ptr).to_str().unwrap_or("")
                    };
                    let has_dmabuf = exts.split_whitespace().any(|e| e == "EGL_EXT_image_dma_buf_import");
                    let has_surfaceless = exts.split_whitespace().any(|e| e == "EGL_KHR_surfaceless_context");
                    let has_no_config = exts.split_whitespace().any(|e| e == "EGL_KHR_no_config_context");
                    tracing::debug!(
                        "wayland dmabuf: EGL {major}.{minor} candidate dmabuf_import={has_dmabuf} surfaceless={has_surfaceless} no_config={has_no_config}"
                    );
                    if has_dmabuf && has_surfaceless {
                        let has_mod = exts
                            .split_whitespace()
                            .any(|e| e == "EGL_EXT_image_dma_buf_import_modifiers");
                        chosen = Some((d, major, minor, has_mod, has_no_config));
                        break;
                    }
                    egl_terminate(d);
                }
                let Some((display, major, minor, has_modifiers_ext, has_no_config)) = chosen else {
                    cleanup_libs(lib_egl, lib_gles);
                    return None;
                };

                if egl_bind_api(EGL_OPENGL_ES_API) == EGL_FALSE {
                    egl_terminate(display);
                    cleanup_libs(lib_egl, lib_gles);
                    return None;
                }

                let mut cfg: EglConfig = std::ptr::null_mut();
                if !has_no_config {
                    let cfg_attribs = [
                        EGL_SURFACE_TYPE,
                        EGL_PBUFFER_BIT,
                        EGL_RED_SIZE,
                        8,
                        EGL_GREEN_SIZE,
                        8,
                        EGL_BLUE_SIZE,
                        8,
                        EGL_ALPHA_SIZE,
                        8,
                        EGL_RENDERABLE_TYPE,
                        EGL_OPENGL_ES2_BIT,
                        EGL_NONE,
                    ];
                    let mut num_cfg: EglInt = 0;
                    if egl_choose_config(display, cfg_attribs.as_ptr(), &mut cfg, 1, &mut num_cfg)
                        == EGL_FALSE
                        || num_cfg == 0
                    {
                        egl_terminate(display);
                        cleanup_libs(lib_egl, lib_gles);
                        return None;
                    }
                }

                let ctx_attribs = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
                let context =
                    egl_create_context(display, cfg, EGL_NO_CONTEXT, ctx_attribs.as_ptr());
                if context == EGL_NO_CONTEXT {
                    egl_terminate(display);
                    cleanup_libs(lib_egl, lib_gles);
                    return None;
                }
                if egl_make_current(display, EGL_NO_SURFACE, EGL_NO_SURFACE, context) == EGL_FALSE {
                    egl_destroy_context(display, context);
                    egl_terminate(display);
                    cleanup_libs(lib_egl, lib_gles);
                    return None;
                }

                let create_img_ptr = egl_get_proc(c"eglCreateImageKHR".as_ptr());
                let destroy_img_ptr = egl_get_proc(c"eglDestroyImageKHR".as_ptr());
                let egl_img_tex_ptr = egl_get_proc(c"glEGLImageTargetTexture2DOES".as_ptr());
                if create_img_ptr.is_null()
                    || destroy_img_ptr.is_null()
                    || egl_img_tex_ptr.is_null()
                {
                    egl_make_current(display, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
                    egl_destroy_context(display, context);
                    egl_terminate(display);
                    cleanup_libs(lib_egl, lib_gles);
                    return None;
                }
                let egl_create_image = std::mem::transmute_copy(&create_img_ptr);
                let egl_destroy_image = std::mem::transmute_copy(&destroy_img_ptr);
                let gl_egl_image_target_tex_2d = std::mem::transmute_copy(&egl_img_tex_ptr);

                let egl_query_modifiers = if has_modifiers_ext {
                    let p = egl_get_proc(c"eglQueryDmaBufModifiersEXT".as_ptr());
                    if p.is_null() {
                        None
                    } else {
                        Some(std::mem::transmute_copy(&p))
                    }
                } else {
                    None
                };

                let (
                    Some(gl_gen_textures),
                    Some(gl_delete_textures),
                    Some(gl_bind_texture),
                    Some(gl_tex_parameteri),
                    Some(gl_gen_framebuffers),
                    Some(gl_delete_framebuffers),
                    Some(gl_bind_framebuffer),
                    Some(gl_framebuffer_texture_2d),
                    Some(gl_check_framebuffer_status),
                    Some(gl_get_error),
                    Some(gl_pixel_storei),
                    Some(gl_read_pixels),
                ) = (
                    dlsym_fn::<unsafe extern "C" fn(c_int, *mut c_uint)>(lib_gles, c"glGenTextures"),
                    dlsym_fn::<unsafe extern "C" fn(c_int, *const c_uint)>(
                        lib_gles,
                        c"glDeleteTextures",
                    ),
                    dlsym_fn::<unsafe extern "C" fn(c_uint, c_uint)>(lib_gles, c"glBindTexture"),
                    dlsym_fn::<unsafe extern "C" fn(c_uint, c_uint, c_int)>(
                        lib_gles,
                        c"glTexParameteri",
                    ),
                    dlsym_fn::<unsafe extern "C" fn(c_int, *mut c_uint)>(
                        lib_gles,
                        c"glGenFramebuffers",
                    ),
                    dlsym_fn::<unsafe extern "C" fn(c_int, *const c_uint)>(
                        lib_gles,
                        c"glDeleteFramebuffers",
                    ),
                    dlsym_fn::<unsafe extern "C" fn(c_uint, c_uint)>(
                        lib_gles,
                        c"glBindFramebuffer",
                    ),
                    dlsym_fn::<unsafe extern "C" fn(c_uint, c_uint, c_uint, c_uint, c_int)>(
                        lib_gles,
                        c"glFramebufferTexture2D",
                    ),
                    dlsym_fn::<unsafe extern "C" fn(c_uint) -> c_uint>(
                        lib_gles,
                        c"glCheckFramebufferStatus",
                    ),
                    dlsym_fn::<unsafe extern "C" fn() -> c_uint>(lib_gles, c"glGetError"),
                    dlsym_fn::<unsafe extern "C" fn(c_uint, c_int)>(lib_gles, c"glPixelStorei"),
                    dlsym_fn::<unsafe extern "C" fn(c_int, c_int, c_int, c_int, c_uint, c_uint, *mut c_void)>(
                        lib_gles,
                        c"glReadPixels",
                    ),
                )
                else {
                    egl_make_current(display, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
                    egl_destroy_context(display, context);
                    egl_terminate(display);
                    cleanup_libs(lib_egl, lib_gles);
                    return None;
                };

                let mut tex: c_uint = 0;
                let mut fbo: c_uint = 0;
                gl_gen_textures(1, &mut tex);
                gl_bind_texture(GL_TEXTURE_2D, tex);
                gl_tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
                gl_tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
                gl_gen_framebuffers(1, &mut fbo);

                tracing::info!(
                    "wayland dmabuf: initialized surfaceless EGL {major}.{minor} DMA-BUF importer (modifiers_ext={has_modifiers_ext})"
                );

                Some(Self {
                    lib_egl,
                    lib_gles,
                    display,
                    context,
                    tex,
                    fbo,
                    has_modifiers_ext,
                    egl_make_current,
                    egl_destroy_context,
                    egl_terminate,
                    egl_create_image,
                    egl_destroy_image,
                    egl_query_modifiers,
                    gl_bind_texture,
                    gl_delete_textures,
                    gl_egl_image_target_tex_2d,
                    gl_bind_framebuffer,
                    gl_delete_framebuffers,
                    gl_framebuffer_texture_2d,
                    gl_check_framebuffer_status,
                    gl_get_error,
                    gl_pixel_storei,
                    gl_read_pixels,
                })
            }
        }

        /// Queries non-external-only modifiers supported by EGL for `fourcc`.
        pub fn query_modifiers(&self, fourcc: u32) -> Vec<u64> {
            let Some(query) = self.egl_query_modifiers else {
                return Vec::new();
            };
            unsafe {
                let mut count: EglInt = 0;
                if query(
                    self.display,
                    fourcc as EglInt,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut count,
                ) == EGL_FALSE
                    || count <= 0
                {
                    return Vec::new();
                }
                let cap = (count as usize).min(64);
                let mut mods = vec![0u64; cap];
                let mut external_only = vec![0u32; cap];
                let mut written: EglInt = 0;
                if query(
                    self.display,
                    fourcc as EglInt,
                    cap as EglInt,
                    mods.as_mut_ptr(),
                    external_only.as_mut_ptr(),
                    &mut written,
                ) == EGL_FALSE
                {
                    return Vec::new();
                }
                mods.into_iter()
                    .zip(external_only)
                    .take((written as usize).min(cap))
                    .filter(|&(_, ext)| ext == EGL_FALSE)
                    .map(|(m, _)| m)
                    .collect()
            }
        }

        /// Imports a DMA-BUF into EGL/GLES2 and reads back top-down RGBA8888 pixels.
        pub fn read_dmabuf(&self, buf: &DmabufBufferData) -> Option<Vec<u8>> {
            if buf.planes.is_empty()
                || buf.planes.len() > 4
                || buf.width == 0
                || buf.height == 0
                || buf.width > MAX_DMABUF_DIM
                || buf.height > MAX_DMABUF_DIM
                || !is_supported_drm_format(buf.format)
            {
                return None;
            }
            let width = buf.width as usize;
            let height = buf.height as usize;
            let byte_len = width.checked_mul(height)?.checked_mul(4)?;

            let mut attribs: Vec<EglInt> = Vec::with_capacity(48);
            attribs.extend_from_slice(&[
                EGL_WIDTH,
                buf.width as EglInt,
                EGL_HEIGHT,
                buf.height as EglInt,
                EGL_LINUX_DRM_FOURCC_EXT,
                buf.format as EglInt,
            ]);
            for plane in &buf.planes {
                let idx = plane.plane_idx as usize;
                if idx >= PLANE_ATTRS.len() {
                    return None;
                }
                let (fd_k, off_k, pitch_k, mod_lo_k, mod_hi_k) = PLANE_ATTRS[idx];
                attribs.extend_from_slice(&[
                    fd_k,
                    plane.fd.as_raw_fd(),
                    off_k,
                    plane.offset as EglInt,
                    pitch_k,
                    plane.stride as EglInt,
                ]);
                if self.has_modifiers_ext && plane.modifier != DRM_FORMAT_MOD_INVALID {
                    attribs.extend_from_slice(&[
                        mod_lo_k,
                        (plane.modifier & 0xffff_ffff) as EglInt,
                        mod_hi_k,
                        (plane.modifier >> 32) as EglInt,
                    ]);
                }
            }
            attribs.push(EGL_NONE);

            unsafe {
                if (self.egl_make_current)(
                    self.display,
                    EGL_NO_SURFACE,
                    EGL_NO_SURFACE,
                    self.context,
                ) == EGL_FALSE
                {
                    return None;
                }
                let image = (self.egl_create_image)(
                    self.display,
                    EGL_NO_CONTEXT,
                    EGL_LINUX_DMA_BUF_EXT,
                    std::ptr::null_mut(),
                    attribs.as_ptr(),
                );
                if image == EGL_NO_IMAGE_KHR {
                    return None;
                }

                // Drain any prior GL error before binding the new EGLImage so we can
                // detect glEGLImageTargetTexture2DOES failure and never leak stale pixels.
                for _ in 0..8 {
                    if (self.gl_get_error)() == 0 {
                        break;
                    }
                }

                (self.gl_bind_texture)(GL_TEXTURE_2D, self.tex);
                (self.gl_egl_image_target_tex_2d)(GL_TEXTURE_2D, image);
                let target_ok = (self.gl_get_error)() == 0;

                let mut out = if target_ok {
                    (self.gl_bind_framebuffer)(GL_FRAMEBUFFER, self.fbo);
                    (self.gl_framebuffer_texture_2d)(
                        GL_FRAMEBUFFER,
                        GL_COLOR_ATTACHMENT0,
                        GL_TEXTURE_2D,
                        self.tex,
                        0,
                    );

                    let complete = (self.gl_check_framebuffer_status)(GL_FRAMEBUFFER)
                        == GL_FRAMEBUFFER_COMPLETE;
                    let res = if complete {
                        let mut px = vec![0u8; byte_len];
                        (self.gl_pixel_storei)(GL_PACK_ALIGNMENT, 1);
                        (self.gl_read_pixels)(
                            0,
                            0,
                            buf.width as c_int,
                            buf.height as c_int,
                            GL_RGBA,
                            GL_UNSIGNED_BYTE,
                            px.as_mut_ptr() as *mut c_void,
                        );
                        if (self.gl_get_error)() == 0 {
                            Some(px)
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    (self.gl_framebuffer_texture_2d)(
                        GL_FRAMEBUFFER,
                        GL_COLOR_ATTACHMENT0,
                        GL_TEXTURE_2D,
                        0,
                        0,
                    );
                    (self.gl_bind_framebuffer)(GL_FRAMEBUFFER, 0);
                    res
                } else {
                    None
                };

                (self.gl_bind_texture)(GL_TEXTURE_2D, 0);
                (self.egl_destroy_image)(self.display, image);

                let px = out.as_mut()?;
                if format_is_opaque(buf.format) {
                    for chunk in px.chunks_exact_mut(4) {
                        chunk[3] = 0xFF;
                    }
                }
                if buf.y_invert && height > 1 {
                    let row_bytes = width * 4;
                    let mut tmp = vec![0u8; row_bytes];
                    for y in 0..height / 2 {
                        let top = y * row_bytes;
                        let bot = (height - 1 - y) * row_bytes;
                        tmp.copy_from_slice(&px[top..top + row_bytes]);
                        px.copy_within(bot..bot + row_bytes, top);
                        px[bot..bot + row_bytes].copy_from_slice(&tmp);
                    }
                }
                out
            }
        }
    }

    impl Drop for EglDmabufImporter {
        fn drop(&mut self) {
            unsafe {
                let _ = (self.egl_make_current)(
                    self.display,
                    EGL_NO_SURFACE,
                    EGL_NO_SURFACE,
                    self.context,
                );
                if self.fbo != 0 {
                    (self.gl_delete_framebuffers)(1, &self.fbo);
                }
                if self.tex != 0 {
                    (self.gl_delete_textures)(1, &self.tex);
                }
                let _ = (self.egl_make_current)(
                    self.display,
                    EGL_NO_SURFACE,
                    EGL_NO_SURFACE,
                    EGL_NO_CONTEXT,
                );
                let _ = (self.egl_destroy_context)(self.display, self.context);
                let _ = (self.egl_terminate)(self.display);
                libc::dlclose(self.lib_gles);
                libc::dlclose(self.lib_egl);
            }
        }
    }

    /// Runtime DMA-BUF context owned by the single Wayland compositor thread.
    pub struct DmabufContext {
        pub drm_device: Option<u64>,
        pub advertised_pairs: Vec<(u32, u64)>,
        egl: Option<EglDmabufImporter>,
    }

    impl DmabufContext {
        pub fn new() -> Self {
            let drm_device = find_drm_render_device();
            let egl = EglDmabufImporter::try_new();
            let mut advertised_pairs = Vec::new();
            for &fmt in &SUPPORTED_DRM_FORMATS {
                // Always advertise LINEAR first so clients prefer CPU-mappable linear surfaces.
                advertised_pairs.push((fmt, DRM_FORMAT_MOD_LINEAR));
                if let Some(ref imp) = egl {
                    for m in imp.query_modifiers(fmt) {
                        if m != DRM_FORMAT_MOD_LINEAR
                            && !advertised_pairs.contains(&(fmt, m))
                        {
                            advertised_pairs.push((fmt, m));
                        }
                    }
                    // Also advertise implicit modifier when EGL fallback is available.
                    if !advertised_pairs.contains(&(fmt, DRM_FORMAT_MOD_INVALID)) {
                        advertised_pairs.push((fmt, DRM_FORMAT_MOD_INVALID));
                    }
                }
            }
            let version = match (drm_device.is_some(), egl.is_some()) {
                (true, true) => Some(4),
                (true, false) => Some(3),
                (false, _) => None,
            };
            tracing::info!(
                "wayland dmabuf: advertised_version={:?} (drm_device={:?}, egl_importer={}, pairs={})",
                version,
                drm_device,
                egl.is_some(),
                advertised_pairs.len()
            );
            Self {
                drm_device,
                advertised_pairs,
                egl,
            }
        }

        /// Returns the `zwp_linux_dmabuf_v1` global version to advertise, or `None` on
        /// headless hosts without an accessible `/dev/dri/renderD*` node (so clients
        /// such as `Xwayland` fall back cleanly to `wl_shm`).
        pub fn advertised_version(&self) -> Option<u32> {
            match (self.drm_device.is_some(), self.egl.is_some()) {
                (true, true) => Some(4),
                (true, false) => Some(3),
                (false, _) => None,
            }
        }

        /// Reads a DMA-BUF into top-down RGBA8888:
        /// - Explicit `DRM_FORMAT_MOD_LINEAR`: tries Tier 1 `mmap` first, then Tier 2 EGL.
        /// - Implicit `DRM_FORMAT_MOD_INVALID` and tiled modifiers: tries Tier 2 EGL first so
        ///   implicitly tiled GPU buffers are detiled properly, falling back to `mmap` only for
        ///   `DRM_FORMAT_MOD_INVALID` when EGL is unavailable or fails.
        pub fn read_to_rgba(&self, buf: &Arc<DmabufBufferData>) -> Option<Vec<u8>> {
            if buf.modifier() == DRM_FORMAT_MOD_LINEAR {
                if let Some(px) = read_dmabuf_via_mmap(buf) {
                    return Some(px);
                }
            }
            if let Some(ref egl) = self.egl {
                if let Some(px) = egl.read_dmabuf(buf) {
                    return Some(px);
                }
            }
            if buf.modifier() == DRM_FORMAT_MOD_INVALID {
                return read_dmabuf_via_mmap(buf);
            }
            None
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::{
    build_format_table_memfd, find_drm_render_device, read_dmabuf_via_mmap, DmabufBufferData,
    DmabufContext, DmabufPlane, EglDmabufImporter,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convert_drm_formats_and_y_invert() {
        // 2x2 ARGB8888 (little-endian [B, G, R, A]) with stride=12 (4-byte padding).
        #[rustfmt::skip]
        let src = [
            // row 0: pixel(0,0) = RGBA(10,20,30,40), pixel(1,0) = RGBA(50,60,70,80), pad(4)
            30, 20, 10, 40,   70, 60, 50, 80,   0, 0, 0, 0,
            // row 1: pixel(0,1) = RGBA(1,2,3,4),     pixel(1,1) = RGBA(5,6,7,8),     pad(4)
            3, 2, 1, 4,       7, 6, 5, 8,       0, 0, 0, 0,
        ];
        let rgba = convert_drm_pixels_to_rgba(&src, 2, 2, 12, DRM_FORMAT_ARGB8888, false).unwrap();
        assert_eq!(
            rgba,
            vec![10, 20, 30, 40, 50, 60, 70, 80, 1, 2, 3, 4, 5, 6, 7, 8]
        );

        let inv = convert_drm_pixels_to_rgba(&src, 2, 2, 12, DRM_FORMAT_XRGB8888, true).unwrap();
        assert_eq!(
            inv,
            vec![1, 2, 3, 255, 5, 6, 7, 255, 10, 20, 30, 255, 50, 60, 70, 255]
        );

        // ABGR8888 is already [R, G, B, A] in little-endian memory.
        let abgr = convert_drm_pixels_to_rgba(&src, 2, 2, 12, DRM_FORMAT_ABGR8888, false).unwrap();
        assert_eq!(&abgr[0..4], &[30, 20, 10, 40]);

        let xbgr = convert_drm_pixels_to_rgba(&src, 2, 2, 12, DRM_FORMAT_XBGR8888, false).unwrap();
        assert_eq!(&xbgr[0..4], &[30, 20, 10, 255]);
    }

    #[test]
    fn encode_format_table_and_tranche_indices_layout() {
        let pairs = [
            (DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_LINEAR),
            (DRM_FORMAT_XRGB8888, DRM_FORMAT_MOD_INVALID),
        ];
        let table = encode_format_table(&pairs);
        assert_eq!(table.len(), 32);
        assert_eq!(&table[0..4], &DRM_FORMAT_ARGB8888.to_ne_bytes());
        assert_eq!(&table[4..8], &0u32.to_ne_bytes());
        assert_eq!(&table[8..16], &DRM_FORMAT_MOD_LINEAR.to_ne_bytes());
        assert_eq!(&table[16..20], &DRM_FORMAT_XRGB8888.to_ne_bytes());
        assert_eq!(&table[24..32], &DRM_FORMAT_MOD_INVALID.to_ne_bytes());

        let indices = encode_tranche_indices(2);
        assert_eq!(indices, [0u16.to_ne_bytes(), 1u16.to_ne_bytes()].concat());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn read_dmabuf_via_mmap_handles_non_page_aligned_offset_and_bounds() {
        use std::io::Write;
        use std::os::fd::{FromRawFd, OwnedFd};

        let raw_fd = unsafe { libc::memfd_create(c"seam-dmabuf-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(raw_fd >= 0);
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let mut file = std::fs::File::from(fd);

        // Place a 2x1 XRGB8888 image at non-page-aligned offset 128.
        let mut backing = vec![0u8; 256];
        backing[128..136].copy_from_slice(&[0x11, 0x22, 0x33, 0x00, 0x44, 0x55, 0x66, 0x00]);
        file.write_all(&backing).unwrap();

        let buf = DmabufBufferData {
            width: 2,
            height: 1,
            format: DRM_FORMAT_XRGB8888,
            y_invert: false,
            planes: vec![DmabufPlane {
                fd: OwnedFd::from(file),
                plane_idx: 0,
                offset: 128,
                stride: 8,
                modifier: DRM_FORMAT_MOD_LINEAR,
            }],
        };
        let rgba = read_dmabuf_via_mmap(&buf).expect("mmap readback should succeed");
        assert_eq!(rgba, vec![0x33, 0x22, 0x11, 0xFF, 0x66, 0x55, 0x44, 0xFF]);

        // Oversized height exceeding fstat(st_size) must return None cleanly (no SIGBUS).
        let oob = DmabufBufferData {
            width: 2,
            height: 64,
            format: DRM_FORMAT_XRGB8888,
            y_invert: false,
            planes: buf.planes,
        };
        assert!(read_dmabuf_via_mmap(&oob).is_none());

        // Empty (0-byte) memfd must also return None cleanly (no SIGBUS).
        let empty_raw = unsafe { libc::memfd_create(c"seam-dmabuf-empty".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(empty_raw >= 0);
        let empty_buf = DmabufBufferData {
            width: 1,
            height: 1,
            format: DRM_FORMAT_ARGB8888,
            y_invert: false,
            planes: vec![DmabufPlane {
                fd: unsafe { OwnedFd::from_raw_fd(empty_raw) },
                plane_idx: 0,
                offset: 0,
                stride: 4,
                modifier: DRM_FORMAT_MOD_LINEAR,
            }],
        };
        assert!(read_dmabuf_via_mmap(&empty_buf).is_none());

        // Sealed format_table memfd must contain the exact 16-byte entries.
        let pairs = [(DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_LINEAR)];
        let (table_fd, table_size) = build_format_table_memfd(&pairs).unwrap();
        assert_eq!(table_size, 16);
        let mut table_file = std::fs::File::from(table_fd);
        let mut read_back = Vec::new();
        use std::io::{Read, Seek};
        table_file.rewind().unwrap();
        table_file.read_to_end(&mut read_back).unwrap();
        assert_eq!(read_back, encode_format_table(&pairs));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn drm_device_uevent_rejects_vgem_and_empty_and_accepts_pci_gpu() {
        assert!(!linux::is_usable_drm_device_uevent(""));
        assert!(!linux::is_usable_drm_device_uevent("   \n\t\n"));
        assert!(!linux::is_usable_drm_device_uevent(
            "DRIVER=vgem\nMODALIAS=platform:vgem\n"
        ));
        assert!(linux::is_usable_drm_device_uevent(
            "DRIVER=amdgpu\nPCI_CLASS=30000\nPCI_ID=1002:73DF\n"
        ));
        assert!(linux::is_usable_drm_device_uevent(
            "DRIVER=nvidia\nPCI_ID=10DE:2860\n"
        ));
    }
}
