//! Headless rootless Wayland compositor (`--mode wayland`) implemented in pure Rust
//! on top of `wayland-server` + `wayland-protocols`.
//!
//! Runs as a persistent server-lifetime compositor thread (so Wayland clients stay
//! alive across WebRTC reconnects) and exposes a `WindowSource` adapter (`WaylandWindowSource`)
//! that packs every mapped `xdg_toplevel` / `xdg_popup` surface into `wlcast_atlas::Atlas`.

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::thread::JoinHandle;

    use wlcast_atlas::AtlasSnapshot;
    use wlcast_proto::{C2S, S2C};

    use crate::source::WindowSource;

    #[derive(Clone)]
    pub struct WaylandCompositorHandle;

    impl WaylandCompositorHandle {
        pub fn socket_name(&self) -> Option<&str> {
            None
        }

        pub fn xwayland_display(&self) -> Option<String> {
            None
        }
    }

    pub fn spawn_wayland_compositor(
        _socket: Option<String>,
        _xwayland: bool,
        _stop: Arc<AtomicBool>,
    ) -> std::io::Result<(WaylandCompositorHandle, JoinHandle<()>)> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Wayland compositor mode is only supported on Linux",
        ))
    }

    pub struct WaylandWindowSource;

    impl WaylandWindowSource {
        pub fn attach(
            _handle: WaylandCompositorHandle,
            _atlas_w: u16,
            _atlas_h: u16,
        ) -> Result<Self, String> {
            Err("Wayland compositor mode is only supported on Linux".into())
        }
    }

    impl WindowSource for WaylandWindowSource {
        fn initial_messages(&self) -> Vec<S2C> {
            Vec::new()
        }
        fn step_frame(&mut self) -> (Vec<S2C>, AtlasSnapshot) {
            unreachable!()
        }
        fn atlas_rgba(&self) -> &[u8] {
            &[]
        }
        fn atlas_dims(&self) -> (usize, usize) {
            (0, 0)
        }
        fn handle_input(&mut self, _msg: C2S) -> Vec<S2C> {
            Vec::new()
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::collections::{HashMap, HashSet};
    use std::io::{Read, Write};
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use wlcast_atlas::{AtlasSnapshot, SlackShelfAtlas};
    use wlcast_proto::{
        BulkAssembler, BulkKind, C2S, CursorShape, MAX_BULK_BYTES, Rect, S2C, WindowKind,
        WindowMeta, WindowMetaPatch, WindowStateAction, split_bulk_s2c,
    };
    use wayland_protocols::wp::cursor_shape::v1::server::{
        wp_cursor_shape_device_v1::{self, Shape as WpCursorShape, WpCursorShapeDeviceV1},
        wp_cursor_shape_manager_v1::{self, WpCursorShapeManagerV1},
    };
    use wayland_protocols::wp::fractional_scale::v1::server::{
        wp_fractional_scale_manager_v1::{self, WpFractionalScaleManagerV1},
        wp_fractional_scale_v1::{self, WpFractionalScaleV1},
    };
    use wayland_protocols::wp::linux_dmabuf::zv1::server::{
        zwp_linux_buffer_params_v1::{self, Error as DmabufParamsError, Flags as DmabufFlags, ZwpLinuxBufferParamsV1},
        zwp_linux_dmabuf_feedback_v1::{self, TrancheFlags, ZwpLinuxDmabufFeedbackV1},
        zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
    };
    use wayland_protocols::wp::text_input::zv3::server::{
        zwp_text_input_manager_v3::{self, ZwpTextInputManagerV3},
        zwp_text_input_v3::{self, ZwpTextInputV3},
    };
    use wayland_protocols::wp::viewporter::server::{
        wp_viewport::{self, WpViewport},
        wp_viewporter::{self, WpViewporter},
    };
    use wayland_protocols::xdg::decoration::zv1::server::{
        zxdg_decoration_manager_v1::{self, ZxdgDecorationManagerV1},
        zxdg_toplevel_decoration_v1::{self, Mode as DecorationMode, ZxdgToplevelDecorationV1},
    };
    use wayland_protocols::xdg::shell::server::{
        xdg_popup::{self, XdgPopup},
        xdg_positioner::{self, Anchor, Gravity, XdgPositioner},
        xdg_surface::{self, XdgSurface},
        xdg_toplevel::{self, ResizeEdge, State as ToplevelState, XdgToplevel},
        xdg_wm_base::{self, XdgWmBase},
    };
    use wayland_server::backend::{ClientData, ClientId, DisconnectReason, ObjectId};
    use wayland_server::protocol::{
        wl_buffer::{self, WlBuffer},
        wl_callback::{self, WlCallback},
        wl_compositor::{self, WlCompositor},
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::{self, WlDataDeviceManager},
        wl_data_offer::{self, WlDataOffer},
        wl_data_source::{self, WlDataSource},
        wl_keyboard::{self, KeyState, KeymapFormat, WlKeyboard},
        wl_output::{self, Subpixel, Transform, WlOutput},
        wl_pointer::{self, Axis, AxisSource, ButtonState, WlPointer},
        wl_region::{self, WlRegion},
        wl_seat::{self, Capability, WlSeat},
        wl_shm::{self, Format as ShmFormat, WlShm},
        wl_shm_pool::{self, WlShmPool},
        wl_subcompositor::{self, WlSubcompositor},
        wl_subsurface::{self, WlSubsurface},
        wl_surface::{self, WlSurface},
    };
    use wayland_server::{
        Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, ListeningSocket, New,
        Resource, WEnum,
    };

    use crate::dmabuf::{
        build_format_table_memfd, encode_tranche_indices, is_supported_drm_format,
        DmabufBufferData, DmabufContext, DmabufPlane, MAX_DMABUF_DIM, MAX_DMABUF_PLANES,
        SUPPORTED_DRM_FORMATS,
    };
    use crate::source::WindowSource;
    use crate::xwayland::{spawn_xwayland_bridge, XWaylandCmd, XWaylandEvent};

    /// Snapshot of a live Wayland window published by the compositor thread.
    #[derive(Clone)]
    struct WindowSnapshot {
        meta: WindowMeta,
        rgba: Arc<Vec<u8>>,
        frame_seq: u64,
        meta_seq: u64,
    }

    /// Tracks XKB modifier state from raw Linux evdev keycodes (since seam-client
    /// sends raw modifier key presses/releases with `modifiers: 0`).
    #[derive(Default)]
    struct ModifierTracker {
        held: HashSet<u32>,
        caps_locked: bool,
        explicit_mask: u32,
    }

    impl ModifierTracker {
        fn is_modifier_keycode(keycode: u32) -> bool {
            matches!(keycode, 29 | 42 | 54 | 56 | 58 | 97 | 100 | 125 | 126)
        }

        fn depressed(&self) -> u32 {
            let mut mask = self.explicit_mask;
            if self.held.contains(&42) || self.held.contains(&54) {
                mask |= 1 << 0; // Shift
            }
            if self.held.contains(&29) || self.held.contains(&97) {
                mask |= 1 << 2; // Control
            }
            if self.held.contains(&56) || self.held.contains(&100) {
                mask |= 1 << 3; // Mod1 (Alt)
            }
            if self.held.contains(&125) || self.held.contains(&126) {
                mask |= 1 << 6; // Mod4 (Super)
            }
            mask
        }

        fn locked(&self) -> u32 {
            if self.caps_locked {
                1 << 1 // Lock (CapsLock)
            } else {
                0
            }
        }

        /// Updates tracked state and returns true if `(depressed, locked)` changed.
        fn update(&mut self, keycode: u32, pressed: bool, explicit_modifiers: u16) -> bool {
            let before = (self.depressed(), self.locked());
            if keycode == 58 && pressed {
                self.caps_locked = !self.caps_locked;
            } else if Self::is_modifier_keycode(keycode) && keycode != 58 {
                if pressed {
                    self.held.insert(keycode);
                } else {
                    self.held.remove(&keycode);
                }
            }
            self.explicit_mask = explicit_modifiers as u32;
            let after = (self.depressed(), self.locked());
            before != after
        }
    }

    #[derive(Clone)]
    struct WindowIconSnapshot {
        seq: u64,
        w: u16,
        h: u16,
        rgba: Arc<Vec<u8>>,
    }

    #[derive(Default)]
    struct SharedState {
        windows: HashMap<u32, WindowSnapshot>,
        icons: HashMap<u32, WindowIconSnapshot>,
        icon_seq: u64,
        /// Per-window `WindowStateAction`s deferred until `S2C::WindowCreate` has been
        /// emitted for `win_id`, preventing initial `MapNotify` states from being dropped.
        pending_window_states: HashMap<u32, Vec<wlcast_proto::WindowStateAction>>,
        outbound_events: Vec<S2C>,
        /// Latest clipboard bulk transfer chunks (stored separately so a >8 MiB PNG
        /// split into up to 2048 chunks is never partially evicted by control events).
        outbound_bulk: Vec<S2C>,
        clipboard: Option<Arc<ClipboardPayload>>,
        clipboard_gen: u64,
    }

    const MAX_OUTBOUND_EVENTS: usize = 512;

    impl SharedState {
        fn set_window_icon(&mut self, win_id: u32, w: u16, h: u16, rgba: Vec<u8>) {
            if let Some(prev) = self.icons.get(&win_id) {
                if prev.w == w && prev.h == h && prev.rgba.as_slice() == rgba.as_slice() {
                    return;
                }
            }
            self.icon_seq = self.icon_seq.wrapping_add(1).max(1);
            self.icons.insert(
                win_id,
                WindowIconSnapshot {
                    seq: self.icon_seq,
                    w,
                    h,
                    rgba: Arc::new(rgba),
                },
            );
        }

        fn push_window_state(&mut self, win_id: u32, action: wlcast_proto::WindowStateAction) {
            let entry = self.pending_window_states.entry(win_id).or_default();
            if entry.len() >= 64 {
                entry.remove(0);
            }
            entry.push(action);
        }

        fn push_outbound_event(&mut self, ev: S2C) {
            if self.outbound_events.len() >= MAX_OUTBOUND_EVENTS {
                let drop_n = self.outbound_events.len() - MAX_OUTBOUND_EVENTS + 1;
                self.outbound_events.drain(..drop_n);
            }
            self.outbound_events.push(ev);
        }

        fn set_outbound_bulk(&mut self, chunks: Vec<S2C>) {
            self.outbound_bulk = chunks;
        }

        fn bump_clipboard_gen(&mut self) -> u64 {
            self.clipboard_gen = self.clipboard_gen.wrapping_add(1).max(1);
            self.clipboard_gen
        }

        fn set_clipboard_immediate(&mut self, payload: Option<Arc<ClipboardPayload>>) -> u64 {
            let generation = self.bump_clipboard_gen();
            self.clipboard = payload;
            self.outbound_bulk.clear();
            generation
        }

        fn commit_clipboard_if_current(
            &mut self,
            expected_gen: u64,
            payload: Arc<ClipboardPayload>,
        ) -> bool {
            if self.clipboard_gen != expected_gen {
                return false;
            }
            self.clipboard = Some(payload);
            self.outbound_bulk.clear();
            true
        }

        fn drain_outbound(&mut self) -> Vec<S2C> {
            let mut out = std::mem::take(&mut self.outbound_events);
            out.append(&mut self.outbound_bulk);
            out
        }
    }

    #[derive(Clone)]
    struct ClipboardPayload {
        entries: Vec<(String, Vec<u8>)>,
    }

    impl ClipboardPayload {
        fn from_text(text: String) -> Self {
            let bytes = text.into_bytes();
            Self {
                entries: vec![
                    ("text/plain;charset=utf-8".into(), bytes.clone()),
                    ("text/plain".into(), bytes.clone()),
                    ("UTF8_STRING".into(), bytes),
                ],
            }
        }

        fn from_png(bytes: Vec<u8>) -> Self {
            Self {
                entries: vec![("image/png".into(), bytes)],
            }
        }

        fn from_file_uri(uri_plain: String) -> Self {
            let uri_crlf = format!("{uri_plain}\r\n").into_bytes();
            let plain = uri_plain.into_bytes();
            Self {
                entries: vec![
                    ("text/uri-list".into(), uri_crlf),
                    ("text/plain;charset=utf-8".into(), plain.clone()),
                    ("text/plain".into(), plain),
                ],
            }
        }

        fn data_for_mime(&self, mime: &str) -> Option<&[u8]> {
            self.entries
                .iter()
                .find(|(m, _)| m == mime)
                .map(|(_, b)| b.as_slice())
        }
    }

    fn choose_selection_mime(mimes: &[String]) -> Option<(&'static str, String)> {
        if let Some(m) = mimes.iter().find(|m| m.as_str() == "image/png") {
            return Some(("image/png", m.clone()));
        }
        for preferred in ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"] {
            if let Some(m) = mimes.iter().find(|m| m.as_str() == preferred) {
                return Some(("text", m.clone()));
            }
        }
        None
    }

    fn sanitize_drop_filename(name: &str) -> String {
        let base = std::path::Path::new(name)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("dropped-file");
        let sanitized: String = base
            .chars()
            .map(|c| {
                if c.is_ascii_control() || c == '/' || c == '\\' {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
            "dropped-file".into()
        } else {
            sanitized
        }
    }

    fn percent_encode_file_uri(path: &std::path::Path) -> String {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        let mut out = String::from("file://");
        for &b in bytes {
            let unreserved = b.is_ascii_alphanumeric()
                || matches!(b, b'/' | b'-' | b'.' | b'_' | b'~');
            if unreserved {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }

    struct TextInputState {
        resource: ZwpTextInputV3,
        entered_surface: Option<ObjectId>,
        enabled: bool,
        pending_enabled: Option<bool>,
        cursor_rect: Rect,
        pending_cursor_rect: Option<Rect>,
        serial: u32,
    }

    struct DataSourceState {
        resource: WlDataSource,
        mime_types: Vec<String>,
    }

    struct DataOfferState {
        resource: WlDataOffer,
        payload: Arc<ClipboardPayload>,
    }

    /// Cloneable handle to the persistent Wayland compositor thread.
    #[derive(Clone)]
    pub struct WaylandCompositorHandle {
        pub socket_name: String,
        xwayland_display: Arc<Mutex<Option<String>>>,
        shared: Arc<Mutex<SharedState>>,
        input_tx: mpsc::Sender<C2S>,
    }

    impl WaylandCompositorHandle {
        pub fn socket_name(&self) -> Option<&str> {
            Some(&self.socket_name)
        }

        pub fn xwayland_display(&self) -> Option<String> {
            self.xwayland_display.lock().ok().and_then(|g| g.clone())
        }
    }

    struct SeamClientData {
        disconnected: Arc<AtomicBool>,
    }
    impl ClientData for SeamClientData {
        fn initialized(&self, _client_id: ClientId) {}
        fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {
            self.disconnected.store(true, Ordering::Release);
        }
    }

    struct ShmPoolInner {
        fd: OwnedFd,
        ptr: *mut libc::c_void,
        size: usize,
    }

    // SAFETY: ShmPoolInner is only accessed from the single compositor thread
    // (or dropped when its Arc refcount reaches 0).
    unsafe impl Send for ShmPoolInner {}
    unsafe impl Sync for ShmPoolInner {}

    impl ShmPoolInner {
        fn new(fd: OwnedFd, size: usize) -> Result<Self, String> {
            if size == 0 {
                return Err("wl_shm_pool size must be > 0".into());
            }
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    size,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(format!(
                    "mmap wl_shm_pool({size}) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(Self { fd, ptr, size })
        }

        fn resize(&mut self, new_size: usize) -> Result<(), String> {
            if new_size <= self.size {
                return Ok(());
            }
            let new_ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    new_size,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    self.fd.as_raw_fd(),
                    0,
                )
            };
            if new_ptr == libc::MAP_FAILED {
                return Err(format!(
                    "mmap resize wl_shm_pool({new_size}) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            unsafe {
                libc::munmap(self.ptr, self.size);
            }
            self.ptr = new_ptr;
            self.size = new_size;
            Ok(())
        }

        fn as_slice(&self) -> &[u8] {
            // SAFETY: ptr is valid for self.size bytes for the lifetime of the mmap.
            unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.size) }
        }
    }

    impl Drop for ShmPoolInner {
        fn drop(&mut self) {
            if !self.ptr.is_null() && self.size > 0 {
                unsafe {
                    libc::munmap(self.ptr, self.size);
                }
            }
        }
    }

    #[derive(Clone)]
    struct ShmPoolData {
        inner: Option<Arc<Mutex<ShmPoolInner>>>,
    }

    #[derive(Clone)]
    struct ShmBufferData {
        resource: WlBuffer,
        pool: ShmPoolData,
        offset: usize,
        width: u32,
        height: u32,
        stride: usize,
        format: ShmFormat,
    }

    #[derive(Clone)]
    enum BufferData {
        Shm(ShmBufferData),
        Dmabuf {
            resource: WlBuffer,
            data: Arc<DmabufBufferData>,
        },
    }

    impl BufferData {
        fn is_alive(&self) -> bool {
            match self {
                BufferData::Shm(b) => b.resource.is_alive(),
                BufferData::Dmabuf { resource, .. } => resource.is_alive(),
            }
        }
    }

    struct DmabufParamsState {
        planes: Vec<DmabufPlane>,
        used: bool,
    }

    enum DmabufParamsFailure {
        ProtocolError,
        SoftFail(&'static str),
    }

    #[derive(Clone, Default)]
    struct PositionerData {
        width: i32,
        height: i32,
        anchor_rect: (i32, i32, i32, i32),
        anchor: Option<Anchor>,
        gravity: Option<Gravity>,
        offset: (i32, i32),
    }

    impl PositionerData {
        fn compute_geometry(&self) -> (i32, i32, i32, i32) {
            let (ax, ay, aw, ah) = self.anchor_rect;
            let anchor_x = match self.anchor {
                Some(Anchor::Left | Anchor::TopLeft | Anchor::BottomLeft) => ax,
                Some(Anchor::Right | Anchor::TopRight | Anchor::BottomRight) => ax + aw,
                _ => ax + aw / 2,
            };
            let anchor_y = match self.anchor {
                Some(Anchor::Top | Anchor::TopLeft | Anchor::TopRight) => ay,
                Some(Anchor::Bottom | Anchor::BottomLeft | Anchor::BottomRight) => ay + ah,
                _ => ay + ah / 2,
            };
            let x = match self.gravity {
                Some(Gravity::Left | Gravity::TopLeft | Gravity::BottomLeft) => {
                    anchor_x - self.width
                }
                Some(Gravity::Right | Gravity::TopRight | Gravity::BottomRight) => anchor_x,
                _ => anchor_x - self.width / 2,
            } + self.offset.0;
            let y = match self.gravity {
                Some(Gravity::Top | Gravity::TopLeft | Gravity::TopRight) => anchor_y - self.height,
                Some(Gravity::Bottom | Gravity::BottomLeft | Gravity::BottomRight) => anchor_y,
                _ => anchor_y - self.height / 2,
            } + self.offset.1;
            (x, y, self.width.max(1), self.height.max(1))
        }
    }

    struct SurfaceState {
        resource: WlSurface,
        pending_buffer: Option<Option<WlBuffer>>,
        current_buffer: Option<WlBuffer>,
        /// True when `wl_surface.damage` or `wl_surface.damage_buffer` arrived since the last commit.
        pending_damage: bool,
        /// Cached RGBA frame for an XWayland surface that committed before `WL_SURFACE_ID` arrived.
        pending_unpaired_frame: Option<(u16, u16, Arc<Vec<u8>>)>,
        frame_callbacks: Vec<WlCallback>,
        buffer_scale: i32,
        /// Double-buffered `wp_viewport.set_destination(w, h)` (`Some(None)` = unset via -1,-1).
        pending_viewport_dst: Option<Option<(i32, i32)>>,
        viewport_dst: Option<(i32, i32)>,
        win_id: Option<u32>,
    }

    struct XWaylandWindowState {
        win_id: u32,
        surface_id: Option<ObjectId>,
        override_redirect: bool,
        is_popup: bool,
        parent_xid: Option<u32>,
        x: i32,
        y: i32,
        w: u16,
        h: u16,
        title: String,
        app_id: String,
    }

    enum XdgRole {
        None,
        Toplevel {
            resource: XdgToplevel,
            title: String,
            app_id: String,
            initial_configured: bool,
            last_w: u16,
            last_h: u16,
            maximized: bool,
            fullscreen: bool,
            /// Negotiated `zxdg_toplevel_decoration_v1` mode (`None` = client did not bind decoration -> CSD).
            decoration_mode: Option<DecorationMode>,
        },
        Popup {
            resource: XdgPopup,
            parent_win_id: Option<u32>,
            rel_x: i32,
            rel_y: i32,
            initial_configured: bool,
            last_w: u16,
            last_h: u16,
        },
    }

    /// Whether a Wayland `xdg_toplevel` should receive native OS window decorations on the client.
    /// Per `xdg-decoration-unstable-v1`, a toplevel without a bound decoration object or with
    /// `ClientSide` draws its own CSD frame, so only `ServerSide` uses native OS decorations.
    fn toplevel_is_decorated(mode: Option<DecorationMode>) -> bool {
        matches!(mode, Some(DecorationMode::ServerSide))
    }

    fn build_toplevel_states(activated: bool, maximized: bool, fullscreen: bool) -> Vec<u8> {
        let mut states = Vec::with_capacity(12);
        if activated {
            states.extend_from_slice(&(ToplevelState::Activated as u32).to_ne_bytes());
        }
        if maximized {
            states.extend_from_slice(&(ToplevelState::Maximized as u32).to_ne_bytes());
        }
        if fullscreen {
            states.extend_from_slice(&(ToplevelState::Fullscreen as u32).to_ne_bytes());
        }
        states
    }

    /// Convert a wheel scroll delta (in wheel detents, Wayland sign convention) to `wl_pointer::axis_value120`.
    /// Returns `None` when the delta is effectively zero (Wayland forbids sending 0 in `axis_value120`).
    fn scroll_delta_to_v120(wayland_detents: f64) -> Option<i32> {
        if !wayland_detents.is_finite() || wayland_detents.abs() <= 1e-4 {
            return None;
        }
        let raw = (wayland_detents * 120.0).round().clamp(-120_000.0, 120_000.0) as i32;
        if raw == 0 {
            Some(if wayland_detents > 0.0 { 1 } else { -1 })
        } else {
            Some(raw)
        }
    }

    struct XdgSurfaceState {
        win_id: u32,
        surface_id: ObjectId,
        resource: XdgSurface,
        role: XdgRole,
        /// Double-buffered `xdg_surface.set_window_geometry` (logical surface coords).
        pending_geometry: Option<(i32, i32, i32, i32)>,
        geometry: Option<(i32, i32, i32, i32)>,
        /// Logical `(x, y)` origin of the currently committed crop inside `wl_surface`.
        effective_geom_origin: (i32, i32),
    }

    /// Convert a floating-point HiDPI scale factor into the `wp_fractional_scale_v1`
    /// fixed-denominator (1/120th) wire value.
    fn fractional_scale_to_v120(scale: f32) -> u32 {
        let clamped = if scale.is_finite() {
            scale.clamp(0.5, 4.0)
        } else {
            1.0
        };
        (clamped * 120.0).round().max(60.0) as u32
    }

    /// Map `xdg_toplevel::ResizeEdge` to EWMH `_NET_WM_MOVERESIZE` direction (0..=7).
    fn xdg_resize_edge_to_ewmh(edges: ResizeEdge) -> Option<u8> {
        match edges {
            ResizeEdge::TopLeft => Some(0),
            ResizeEdge::Top => Some(1),
            ResizeEdge::TopRight => Some(2),
            ResizeEdge::Right => Some(3),
            ResizeEdge::BottomRight => Some(4),
            ResizeEdge::Bottom => Some(5),
            ResizeEdge::BottomLeft => Some(6),
            ResizeEdge::Left => Some(7),
            _ => None,
        }
    }

    /// Map `wp_cursor_shape_device_v1::Shape` to `wlcast_proto::CursorShape`.
    fn wp_cursor_shape_to_proto(shape: WpCursorShape) -> CursorShape {
        match shape {
            WpCursorShape::Default => CursorShape::Default,
            WpCursorShape::ContextMenu => CursorShape::ContextMenu,
            WpCursorShape::Help => CursorShape::Help,
            WpCursorShape::Pointer => CursorShape::Pointer,
            WpCursorShape::Progress => CursorShape::Progress,
            WpCursorShape::Wait => CursorShape::Wait,
            WpCursorShape::Cell => CursorShape::Cell,
            WpCursorShape::Crosshair => CursorShape::Crosshair,
            WpCursorShape::Text => CursorShape::Text,
            WpCursorShape::VerticalText => CursorShape::VerticalText,
            WpCursorShape::Alias => CursorShape::Alias,
            WpCursorShape::Copy => CursorShape::Copy,
            WpCursorShape::Move => CursorShape::Move,
            WpCursorShape::NoDrop => CursorShape::NoDrop,
            WpCursorShape::NotAllowed => CursorShape::NotAllowed,
            WpCursorShape::Grab => CursorShape::Grab,
            WpCursorShape::Grabbing => CursorShape::Grabbing,
            WpCursorShape::EResize => CursorShape::EResize,
            WpCursorShape::NResize => CursorShape::NResize,
            WpCursorShape::NeResize => CursorShape::NeResize,
            WpCursorShape::NwResize => CursorShape::NwResize,
            WpCursorShape::SResize => CursorShape::SResize,
            WpCursorShape::SeResize => CursorShape::SeResize,
            WpCursorShape::SwResize => CursorShape::SwResize,
            WpCursorShape::WResize => CursorShape::WResize,
            WpCursorShape::EwResize => CursorShape::EwResize,
            WpCursorShape::NsResize => CursorShape::NsResize,
            WpCursorShape::NeswResize => CursorShape::NeswResize,
            WpCursorShape::NwseResize => CursorShape::NwseResize,
            WpCursorShape::ColResize => CursorShape::ColResize,
            WpCursorShape::RowResize => CursorShape::RowResize,
            WpCursorShape::AllScroll => CursorShape::AllScroll,
            WpCursorShape::ZoomIn => CursorShape::ZoomIn,
            WpCursorShape::ZoomOut => CursorShape::ZoomOut,
            _ => CursorShape::Default,
        }
    }

    /// Crop a decoded RGBA buffer to the client's `xdg_surface.set_window_geometry`
    /// rectangle (in logical surface coordinates), removing transparent CSD drop-shadow
    /// margins that would otherwise show up as solid black borders on the opaque atlas.
    ///
    /// Supports both integer `wl_surface.set_buffer_scale` and fractional `wp_viewport`
    /// scaling via `(scale_x, scale_y)`.
    ///
    /// Returns `(cropped_w, cropped_h, cropped_rgba, logical_origin)` with zero copies
    /// when no cropping is needed.
    /// Returns true when a `WindowMeta` update should bump `meta_seq` and emit `S2C::WindowUpdate`.
    fn window_meta_changed(prev: &WindowMeta, next: &WindowMeta) -> bool {
        prev.w != next.w
            || prev.h != next.h
            || (prev.scale - next.scale).abs() > 1e-3
            || prev.title != next.title
            || prev.rel_x != next.rel_x
            || prev.rel_y != next.rel_y
    }

    fn crop_rgba_to_window_geometry(
        rgba: Vec<u8>,
        buf_w: u16,
        buf_h: u16,
        scale_x: f32,
        scale_y: f32,
        geometry: Option<(i32, i32, i32, i32)>,
    ) -> (u16, u16, Vec<u8>, (i32, i32)) {
        let Some((gx, gy, gw, gh)) = geometry else {
            return (buf_w, buf_h, rgba, (0, 0));
        };
        if gw <= 0 || gh <= 0 || buf_w == 0 || buf_h == 0 {
            return (buf_w, buf_h, rgba, (0, 0));
        }
        let sx = if scale_x.is_finite() && scale_x > 0.0 {
            scale_x
        } else {
            1.0
        };
        let sy = if scale_y.is_finite() && scale_y > 0.0 {
            scale_y
        } else {
            1.0
        };
        let bw = buf_w as f32;
        let bh = buf_h as f32;
        let x0 = ((gx as f32) * sx).round().clamp(0.0, bw) as usize;
        let y0 = ((gy as f32) * sy).round().clamp(0.0, bh) as usize;
        let x1 = (((gx.saturating_add(gw)) as f32) * sx)
            .round()
            .clamp(x0 as f32, bw) as usize;
        let y1 = (((gy.saturating_add(gh)) as f32) * sy)
            .round()
            .clamp(y0 as f32, bh) as usize;
        let cw = x1 - x0;
        let ch = y1 - y0;
        if cw == 0 || ch == 0 || (x0 == 0 && y0 == 0 && cw == buf_w as usize && ch == buf_h as usize)
        {
            return (buf_w, buf_h, rgba, (0, 0));
        }
        let src_stride = (buf_w as usize) * 4;
        let dst_stride = cw * 4;
        if rgba.len() < src_stride * (buf_h as usize) {
            return (buf_w, buf_h, rgba, (0, 0));
        }
        let mut out = vec![0u8; dst_stride * ch];
        for row in 0..ch {
            let src_off = (y0 + row) * src_stride + x0 * 4;
            let dst_off = row * dst_stride;
            out[dst_off..dst_off + dst_stride].copy_from_slice(&rgba[src_off..src_off + dst_stride]);
        }
        let origin_x = ((x0 as f32) / sx).round() as i32;
        let origin_y = ((y0 as f32) / sy).round() as i32;
        (cw as u16, ch as u16, out, (origin_x, origin_y))
    }

    /// Trim outer transparent / soft drop-shadow borders (`alpha < 128`) from an ARGB
    /// surface (popup or frameless translucent toplevel dialog) that did not exclude its
    /// shadow via `xdg_surface.set_window_geometry`. Prevents opaque H.264 atlas frames
    /// from rendering transparent shadow margins as thick solid-black borders.
    fn crop_rgba_alpha_shadow_margin(
        rgba: Vec<u8>,
        buf_w: u16,
        buf_h: u16,
        scale_x: f32,
        scale_y: f32,
    ) -> (u16, u16, Vec<u8>, (i32, i32)) {
        const ALPHA_THRESHOLD: u8 = 128;
        let bw = buf_w as usize;
        let bh = buf_h as usize;
        if bw == 0 || bh == 0 || rgba.len() < bw * bh * 4 {
            return (buf_w, buf_h, rgba, (0, 0));
        }
        // Fast path for normal opaque windows: if two opposite corners are opaque,
        // the tight bounding box is guaranteed to be the full buffer.
        let top_left_opaque = rgba[3] >= ALPHA_THRESHOLD;
        let bottom_right_opaque = rgba[((bh - 1) * bw + (bw - 1)) * 4 + 3] >= ALPHA_THRESHOLD;
        if top_left_opaque && bottom_right_opaque {
            return (buf_w, buf_h, rgba, (0, 0));
        }
        let top_right_opaque = rgba[(bw - 1) * 4 + 3] >= ALPHA_THRESHOLD;
        let bottom_left_opaque = rgba[((bh - 1) * bw) * 4 + 3] >= ALPHA_THRESHOLD;
        if top_right_opaque && bottom_left_opaque {
            return (buf_w, buf_h, rgba, (0, 0));
        }
        // Second fast path: check the 4 outer edges before scanning the interior.
        let top_edge_opaque = (0..bw).any(|x| rgba[x * 4 + 3] >= ALPHA_THRESHOLD);
        let bottom_row_off = (bh - 1) * bw * 4;
        let bottom_edge_opaque =
            (0..bw).any(|x| rgba[bottom_row_off + x * 4 + 3] >= ALPHA_THRESHOLD);
        let left_edge_opaque = (0..bh).any(|y| rgba[y * bw * 4 + 3] >= ALPHA_THRESHOLD);
        let right_edge_opaque =
            (0..bh).any(|y| rgba[(y * bw + (bw - 1)) * 4 + 3] >= ALPHA_THRESHOLD);
        if top_edge_opaque && bottom_edge_opaque && left_edge_opaque && right_edge_opaque {
            return (buf_w, buf_h, rgba, (0, 0));
        }
        let mut min_x = bw;
        let mut min_y = bh;
        let mut max_x = 0usize;
        let mut max_y = 0usize;
        let mut found = false;
        for y in 0..bh {
            let row_off = y * bw * 4;
            for x in 0..bw {
                if rgba[row_off + x * 4 + 3] >= ALPHA_THRESHOLD {
                    if !found {
                        min_x = x;
                        max_x = x;
                        min_y = y;
                        max_y = y;
                        found = true;
                    } else {
                        if x < min_x {
                            min_x = x;
                        }
                        if x > max_x {
                            max_x = x;
                        }
                        if y < min_y {
                            min_y = y;
                        }
                        if y > max_y {
                            max_y = y;
                        }
                    }
                }
            }
        }
        if !found || (min_x == 0 && min_y == 0 && max_x + 1 == bw && max_y + 1 == bh) {
            return (buf_w, buf_h, rgba, (0, 0));
        }
        let cw = max_x - min_x + 1;
        let ch = max_y - min_y + 1;
        let src_stride = bw * 4;
        let dst_stride = cw * 4;
        let mut out = vec![0u8; dst_stride * ch];
        for row in 0..ch {
            let src_off = (min_y + row) * src_stride + min_x * 4;
            let dst_off = row * dst_stride;
            out[dst_off..dst_off + dst_stride].copy_from_slice(&rgba[src_off..src_off + dst_stride]);
        }
        let sx = if scale_x.is_finite() && scale_x > 0.0 {
            scale_x
        } else {
            1.0
        };
        let sy = if scale_y.is_finite() && scale_y > 0.0 {
            scale_y
        } else {
            1.0
        };
        let origin_x = ((min_x as f32) / sx).round() as i32;
        let origin_y = ((min_y as f32) / sy).round() as i32;
        (cw as u16, ch as u16, out, (origin_x, origin_y))
    }

    struct CompositorState {
        start_time: Instant,
        next_win_id: u32,
        next_serial: u32,
        next_transfer_id: u32,
        shared: Arc<Mutex<SharedState>>,
        surfaces: HashMap<ObjectId, SurfaceState>,
        buffers: HashMap<ObjectId, BufferData>,
        dmabuf: DmabufContext,
        dmabuf_params: HashMap<ObjectId, DmabufParamsState>,
        xdg_surfaces: HashMap<ObjectId, XdgSurfaceState>,
        win_to_xdg: HashMap<u32, ObjectId>,
        toplevel_to_xdg: HashMap<ObjectId, ObjectId>,
        dec_to_xdg: HashMap<ObjectId, ObjectId>,
        popup_to_xdg: HashMap<ObjectId, ObjectId>,
        xwayland_client_id: Option<ClientId>,
        xwayland_windows: HashMap<u32, XWaylandWindowState>,
        win_to_xid: HashMap<u32, u32>,
        /// `surface_protocol_id -> xid` pairs received before `wl_compositor.create_surface`.
        pending_xwl_pairs: HashMap<u32, u32>,
        xwl_cmd_tx: Option<mpsc::Sender<XWaylandCmd>>,
        positioners: HashMap<ObjectId, PositionerData>,
        outputs: Vec<WlOutput>,
        output_scale: i32,
        output_scale_f32: f32,
        fractional_scales: Vec<WpFractionalScaleV1>,
        viewports: HashMap<ObjectId, ObjectId>,
        pointers: Vec<WlPointer>,
        keyboards: Vec<WlKeyboard>,
        text_inputs: HashMap<ObjectId, TextInputState>,
        data_devices: HashMap<ObjectId, WlDataDevice>,
        data_sources: HashMap<ObjectId, DataSourceState>,
        data_offers: HashMap<ObjectId, DataOfferState>,
        bulk_rx: BulkAssembler,
        focused_win: Option<u32>,
        pointer_win: Option<u32>,
        last_pointer_pos: (f64, f64),
        modifiers: ModifierTracker,
        icon_cache: HashMap<String, Option<(u16, u16, Vec<u8>)>>,
    }

    impl CompositorState {
        fn new(shared: Arc<Mutex<SharedState>>) -> Self {
            Self {
                start_time: Instant::now(),
                next_win_id: 1,
                next_serial: 1,
                next_transfer_id: 1,
                shared,
                surfaces: HashMap::new(),
                buffers: HashMap::new(),
                dmabuf: DmabufContext::new(),
                dmabuf_params: HashMap::new(),
                xdg_surfaces: HashMap::new(),
                win_to_xdg: HashMap::new(),
                toplevel_to_xdg: HashMap::new(),
                dec_to_xdg: HashMap::new(),
                popup_to_xdg: HashMap::new(),
                xwayland_client_id: None,
                xwayland_windows: HashMap::new(),
                win_to_xid: HashMap::new(),
                pending_xwl_pairs: HashMap::new(),
                xwl_cmd_tx: None,
                positioners: HashMap::new(),
                outputs: Vec::new(),
                output_scale: 1,
                output_scale_f32: 1.0,
                fractional_scales: Vec::new(),
                viewports: HashMap::new(),
                pointers: Vec::new(),
                keyboards: Vec::new(),
                text_inputs: HashMap::new(),
                data_devices: HashMap::new(),
                data_sources: HashMap::new(),
                data_offers: HashMap::new(),
                bulk_rx: BulkAssembler::default(),
                focused_win: None,
                pointer_win: None,
                last_pointer_pos: (0.0, 0.0),
                modifiers: ModifierTracker::default(),
                icon_cache: HashMap::new(),
            }
        }

        fn resolve_cached_app_icon(&mut self, app_id: &str) -> Option<(u16, u16, Vec<u8>)> {
            let key = app_id.trim();
            if key.is_empty() {
                return None;
            }
            if let Some(cached) = self.icon_cache.get(key) {
                return cached.clone();
            }
            let resolved = crate::apps::resolve_app_icon_rgba(key);
            self.icon_cache.insert(key.to_string(), resolved.clone());
            resolved
        }

        fn update_output_scale(&mut self, scale: f32) {
            if !scale.is_finite() || scale < 0.5 {
                return;
            }
            let clamped = scale.clamp(0.5, 4.0);
            let want_v120 = fractional_scale_to_v120(clamped);
            let prev_v120 = fractional_scale_to_v120(self.output_scale_f32);
            let want_int = if clamped <= 1.05 {
                1
            } else {
                clamped.ceil().clamp(1.0, 4.0) as i32
            };
            let int_changed = want_int != self.output_scale;
            let frac_changed = want_v120 != prev_v120;
            if !int_changed && !frac_changed {
                return;
            }
            self.output_scale_f32 = clamped;
            if int_changed {
                self.output_scale = want_int;
                self.outputs.retain(|o| o.is_alive());
                for output in &self.outputs {
                    output.mode(
                        wl_output::Mode::Current | wl_output::Mode::Preferred,
                        1920 * want_int,
                        1080 * want_int,
                        60_000,
                    );
                    if output.version() >= 2 {
                        output.scale(want_int);
                        output.done();
                    }
                }
                for surf in self.surfaces.values() {
                    if surf.resource.is_alive() && surf.resource.version() >= 6 {
                        surf.resource.preferred_buffer_scale(want_int);
                    }
                }
            }
            if frac_changed {
                self.fractional_scales.retain(|fs| fs.is_alive());
                for fs in &self.fractional_scales {
                    fs.preferred_scale(want_v120);
                }
            }
            tracing::info!(
                "wayland virtual output scale updated: int={want_int}x fractional={want_v120}/120 (client={clamped:.2})"
            );
        }

        fn window_geometry_origin(&self, win_id: u32) -> (i32, i32) {
            self.win_to_xdg
                .get(&win_id)
                .and_then(|xid| self.xdg_surfaces.get(xid))
                .map(|xs| xs.effective_geom_origin)
                .unwrap_or((0, 0))
        }

        fn reconfigure_xdg_toplevel(&mut self, xdg_id: &ObjectId) {
            let serial = self.next_serial();
            if let Some(xs) = self.xdg_surfaces.get_mut(xdg_id) {
                let wid = xs.win_id;
                let activated = self.focused_win == Some(wid);
                if let XdgRole::Toplevel {
                    resource,
                    initial_configured,
                    last_w,
                    last_h,
                    maximized,
                    fullscreen,
                    ..
                } = &mut xs.role
                {
                    if *initial_configured {
                        let states = build_toplevel_states(activated, *maximized, *fullscreen);
                        let (cw, ch) = if *last_w > 0 && *last_h > 0 {
                            (*last_w as i32, *last_h as i32)
                        } else {
                            (0, 0)
                        };
                        resource.configure(cw, ch, states);
                        xs.resource.configure(serial);
                    }
                }
            }
        }

        fn configure_toplevel_decoration(
            &mut self,
            dec: &ZxdgToplevelDecorationV1,
            xdg_id: Option<&ObjectId>,
            requested: Option<DecorationMode>,
        ) {
            let mode = match requested {
                Some(DecorationMode::ClientSide) => DecorationMode::ClientSide,
                _ => DecorationMode::ServerSide,
            };
            if let Some(xid) = xdg_id {
                if let Some(xs) = self.xdg_surfaces.get_mut(xid) {
                    if let XdgRole::Toplevel {
                        decoration_mode, ..
                    } = &mut xs.role
                    {
                        *decoration_mode = Some(mode);
                    }
                }
            }
            dec.configure(mode);
            if let Some(xid) = xdg_id {
                self.reconfigure_xdg_toplevel(xid);
            }
        }

        fn configure_toplevel_by_win_id(&mut self, win_id: u32) {
            if let Some(xdg_id) = self.win_to_xdg.get(&win_id).cloned() {
                self.reconfigure_xdg_toplevel(&xdg_id);
            }
        }

        fn push_outbound(&self, ev: S2C) {
            if let Ok(mut shared) = self.shared.lock() {
                shared.push_outbound_event(ev);
            }
        }

        fn set_shared_clipboard(&self, payload: Option<Arc<ClipboardPayload>>) {
            if let Ok(mut shared) = self.shared.lock() {
                shared.set_clipboard_immediate(payload);
            }
        }

        fn current_shared_clipboard(&self) -> Option<Arc<ClipboardPayload>> {
            self.shared
                .lock()
                .ok()
                .and_then(|shared| shared.clipboard.clone())
        }

        fn next_transfer_id(&mut self) -> u32 {
            let id = self.next_transfer_id;
            self.next_transfer_id = self.next_transfer_id.wrapping_add(1).max(1);
            id
        }

        fn now_ms(&self) -> u32 {
            self.start_time.elapsed().as_millis() as u32
        }

        fn decode_buffer_rgba(&self, buf: &WlBuffer) -> Option<(u16, u16, Vec<u8>)> {
            match self.buffers.get(&buf.id())? {
                BufferData::Shm(bd) => {
                    let w = bd.width.min(u16::MAX as u32) as u16;
                    let h = bd.height.min(u16::MAX as u32) as u16;
                    copy_shm_buffer_to_rgba(bd).map(|rgba| (w, h, rgba))
                }
                BufferData::Dmabuf { data: bd, .. } => {
                    let w = bd.width.min(u16::MAX as u32) as u16;
                    let h = bd.height.min(u16::MAX as u32) as u16;
                    self.dmabuf.read_to_rgba(bd).map(|rgba| (w, h, rgba))
                }
            }
        }

        fn send_dmabuf_feedback(&self, fb: &ZwpLinuxDmabufFeedbackV1) {
            let Some(dev) = self.dmabuf.drm_device else {
                fb.done();
                return;
            };
            let dev_bytes = dev.to_ne_bytes().to_vec();
            fb.main_device(dev_bytes.clone());
            match build_format_table_memfd(&self.dmabuf.advertised_pairs) {
                Ok((fd, table_size)) => {
                    fb.format_table(fd.as_fd(), table_size);
                    fb.tranche_target_device(dev_bytes);
                    fb.tranche_formats(encode_tranche_indices(self.dmabuf.advertised_pairs.len()));
                    fb.tranche_flags(TrancheFlags::empty());
                    fb.tranche_done();
                }
                Err(e) => {
                    tracing::warn!("wayland dmabuf format_table memfd failed: {e}");
                }
            }
            fb.done();
        }

        fn finalize_dmabuf_params(
            &mut self,
            pid: &ObjectId,
            resource: &ZwpLinuxBufferParamsV1,
            width: i32,
            height: i32,
            format: u32,
            flags: WEnum<DmabufFlags>,
        ) -> Result<DmabufBufferData, DmabufParamsFailure> {
            let Some(entry) = self.dmabuf_params.get_mut(pid) else {
                return Err(DmabufParamsFailure::SoftFail("dmabuf params state missing"));
            };
            if entry.used {
                resource.post_error(
                    DmabufParamsError::AlreadyUsed,
                    "zwp_linux_buffer_params_v1 already used",
                );
                return Err(DmabufParamsFailure::ProtocolError);
            }
            entry.used = true;
            let mut planes = std::mem::take(&mut entry.planes);

            if width <= 0
                || height <= 0
                || (width as u32) > MAX_DMABUF_DIM
                || (height as u32) > MAX_DMABUF_DIM
            {
                resource.post_error(
                    DmabufParamsError::InvalidDimensions,
                    "invalid dmabuf width or height",
                );
                return Err(DmabufParamsFailure::ProtocolError);
            }
            if planes.is_empty() {
                resource.post_error(
                    DmabufParamsError::Incomplete,
                    "no dmabuf planes added",
                );
                return Err(DmabufParamsFailure::ProtocolError);
            }
            planes.sort_by_key(|p| p.plane_idx);
            for (expected, p) in planes.iter().enumerate() {
                if p.plane_idx as usize != expected {
                    resource.post_error(
                        DmabufParamsError::Incomplete,
                        "non-contiguous dmabuf plane indices",
                    );
                    return Err(DmabufParamsFailure::ProtocolError);
                }
            }
            let first_mod = planes[0].modifier;
            if planes.iter().any(|p| p.modifier != first_mod) {
                resource.post_error(
                    DmabufParamsError::InvalidFormat,
                    "dmabuf planes have inconsistent modifiers",
                );
                return Err(DmabufParamsFailure::ProtocolError);
            }
            let flag_bits = match flags {
                WEnum::Value(f) => f.bits(),
                WEnum::Unknown(bits) => bits,
            };
            // Reject interlaced (0x2) and bottom-first (0x4); accept Y_INVERT (0x1).
            if flag_bits & 0x6 != 0 {
                return Err(DmabufParamsFailure::SoftFail(
                    "interlaced dmabuf flags are not supported",
                ));
            }
            if !is_supported_drm_format(format) {
                return Err(DmabufParamsFailure::SoftFail("unsupported DRM fourcc format"));
            }
            let min_stride = (width as u32).saturating_mul(4);
            if planes[0].stride < min_stride {
                return Err(DmabufParamsFailure::SoftFail("dmabuf plane 0 stride too small"));
            }
            Ok(DmabufBufferData {
                width: width as u32,
                height: height as u32,
                format,
                y_invert: (flag_bits & 0x1) != 0,
                planes,
            })
        }

        fn next_serial(&mut self) -> u32 {
            let s = self.next_serial;
            self.next_serial = self.next_serial.wrapping_add(1).max(1);
            s
        }

        fn alloc_win_id(&mut self) -> u32 {
            let id = self.next_win_id;
            self.next_win_id = self.next_win_id.wrapping_add(1).max(1);
            id
        }

        fn prune_dead_seat_resources(&mut self) {
            self.pointers.retain(|p| p.is_alive());
            self.keyboards.retain(|k| k.is_alive());
            self.outputs.retain(|o| o.is_alive());
            self.text_inputs.retain(|_, ti| ti.resource.is_alive());
            self.data_devices.retain(|_, dd| dd.is_alive());
        }

        fn prune_dead_resources(&mut self) {
            self.prune_dead_seat_resources();
            let mut dead_wins: Vec<u32> = self
                .xdg_surfaces
                .values()
                .filter(|xs| !xs.resource.is_alive())
                .map(|xs| xs.win_id)
                .collect();
            self.xdg_surfaces.retain(|_, xs| xs.resource.is_alive());
            self.surfaces.retain(|_, s| s.resource.is_alive());
            self.buffers.retain(|_, b| b.is_alive());
            self.data_sources.retain(|_, ds| ds.resource.is_alive());
            self.data_offers.retain(|_, o| o.resource.is_alive());
            self.win_to_xdg.retain(|_, xid| self.xdg_surfaces.contains_key(xid));
            self.toplevel_to_xdg.retain(|_, xid| self.xdg_surfaces.contains_key(xid));
            self.popup_to_xdg.retain(|_, xid| self.xdg_surfaces.contains_key(xid));
            // Prune XWayland windows whose backing wl_surface is dead (e.g. Xwayland crashed).
            let dead_xids: Vec<u32> = self
                .xwayland_windows
                .iter()
                .filter(|(_, xw)| {
                    xw.surface_id
                        .as_ref()
                        .map(|sid| !self.surfaces.contains_key(sid))
                        .unwrap_or(false)
                })
                .map(|(&xid, _)| xid)
                .collect();
            for xid in dead_xids {
                if let Some(xw) = self.xwayland_windows.remove(&xid) {
                    self.win_to_xid.remove(&xw.win_id);
                    self.pending_xwl_pairs.retain(|_, v| *v != xid);
                    dead_wins.push(xw.win_id);
                }
            }
            for wid in dead_wins {
                self.remove_window(wid);
            }
        }

        fn remove_window(&mut self, win_id: u32) {
            if let Ok(mut shared) = self.shared.lock() {
                shared.icons.remove(&win_id);
                shared.pending_window_states.remove(&win_id);
                if shared.windows.remove(&win_id).is_some() {
                    tracing::info!("wayland window unmapped: win={win_id}");
                }
            }
            if self.focused_win == Some(win_id) {
                self.focused_win = None;
            }
            if self.pointer_win == Some(win_id) {
                self.pointer_win = None;
            }
        }

        fn commit_surface(&mut self, surf_id: &ObjectId, dh: &DisplayHandle) {
            let now = self.now_ms();
            let Some(surf) = self.surfaces.get_mut(surf_id) else {
                return;
            };
            let attached = surf.pending_buffer.take();
            let has_damage = surf.pending_damage;
            surf.pending_damage = false;
            if let Some(ref pending) = attached {
                surf.current_buffer = pending.clone();
            }
            let current_buffer = surf.current_buffer.clone();
            let callbacks: Vec<WlCallback> = surf.frame_callbacks.drain(..).collect();
            let scale = surf.buffer_scale.max(1) as f32;
            let win_id = surf.win_id;

            for cb in callbacks {
                cb.done(now);
            }

            let Some(win_id) = win_id else {
                // XWayland may attach and commit a buffer before its WM ClientMessage
                // `WL_SURFACE_ID` arrives. Cache the frame and release the buffer now so
                // Xwayland never stalls waiting for wl_buffer.release.
                let is_xwl = self
                    .surfaces
                    .get(surf_id)
                    .and_then(|s| s.resource.client())
                    .map(|c| Some(c.id()) == self.xwayland_client_id)
                    .unwrap_or(false);
                if is_xwl {
                    match attached {
                        Some(Some(buf)) => {
                            let decoded = self
                                .decode_buffer_rgba(&buf)
                                .map(|(w, h, rgba)| (w, h, Arc::new(rgba)));
                            buf.release();
                            if let Some(surf) = self.surfaces.get_mut(surf_id) {
                                surf.pending_unpaired_frame = decoded;
                            }
                        }
                        Some(None) => {
                            if let Some(surf) = self.surfaces.get_mut(surf_id) {
                                surf.pending_unpaired_frame = None;
                            }
                        }
                        None if has_damage => {
                            if let Some(buf) = current_buffer {
                                let decoded = self
                                    .decode_buffer_rgba(&buf)
                                    .map(|(w, h, rgba)| (w, h, Arc::new(rgba)));
                                if let Some(surf) = self.surfaces.get_mut(surf_id) {
                                    surf.pending_unpaired_frame = decoded;
                                }
                            }
                        }
                        None => {}
                    }
                }
                return;
            };
            if let Some(&xid) = self.win_to_xid.get(&win_id) {
                self.commit_xwayland_surface(
                    xid,
                    win_id,
                    attached,
                    has_damage,
                    current_buffer,
                    scale,
                    dh,
                );
                return;
            }
            let Some(xdg_id) = self.win_to_xdg.get(&win_id).cloned() else {
                return;
            };

            // Latch double-buffered wp_viewport.set_destination on commit.
            let mut layout_prop_changed = false;
            let active_viewport_dst = if let Some(surf) = self.surfaces.get_mut(surf_id) {
                if let Some(pending) = surf.pending_viewport_dst.take() {
                    if surf.viewport_dst != pending {
                        layout_prop_changed = true;
                    }
                    surf.viewport_dst = pending;
                }
                surf.viewport_dst
            } else {
                None
            };

            // Latch double-buffered xdg_surface.set_window_geometry on commit.
            let active_geometry = if let Some(xs) = self.xdg_surfaces.get_mut(&xdg_id) {
                if let Some(pg) = xs.pending_geometry.take() {
                    if xs.geometry != Some(pg) {
                        layout_prop_changed = true;
                    }
                    xs.geometry = Some(pg);
                }
                xs.geometry
            } else {
                None
            };

            // Send initial configure on the first commit before a buffer is attached.
            let need_initial_configure = match self.xdg_surfaces.get(&xdg_id) {
                Some(xs) => match &xs.role {
                    XdgRole::Toplevel {
                        initial_configured, ..
                    } => !*initial_configured,
                    XdgRole::Popup {
                        initial_configured, ..
                    } => !*initial_configured,
                    XdgRole::None => false,
                },
                None => false,
            };
            if need_initial_configure {
                let serial = self.next_serial();
                if let Some(xs) = self.xdg_surfaces.get_mut(&xdg_id) {
                    match &mut xs.role {
                        XdgRole::Toplevel {
                            resource,
                            initial_configured,
                            maximized,
                            fullscreen,
                            ..
                        } => {
                            *initial_configured = true;
                            let activated =
                                self.focused_win.is_none() || self.focused_win == Some(xs.win_id);
                            let states = build_toplevel_states(activated, *maximized, *fullscreen);
                            resource.configure(0, 0, states);
                            xs.resource.configure(serial);
                        }
                        XdgRole::Popup {
                            resource,
                            rel_x,
                            rel_y,
                            initial_configured,
                            last_w,
                            last_h,
                            ..
                        } => {
                            *initial_configured = true;
                            resource.configure(
                                *rel_x,
                                *rel_y,
                                (*last_w).max(1) as i32,
                                (*last_h).max(1) as i32,
                            );
                            xs.resource.configure(serial);
                        }
                        XdgRole::None => {}
                    }
                }
            }

            let (buf, should_release) = match attached {
                // In-place partial update: client rewrote the already-released current buffer
                // and committed with wl_surface.damage / damage_buffer (or updated viewport/geometry).
                None => {
                    if !(has_damage || layout_prop_changed) {
                        return;
                    }
                    let Some(cur) = current_buffer else {
                        return;
                    };
                    (cur, false)
                }
                // Client explicitly attached a null buffer -> unmapped.
                // Per xdg-shell spec, an unmapped xdg_surface must receive a fresh
                // initial configure on its next commit before attaching a new buffer
                // (e.g. close-to-tray apps like WeChat/Qt re-showing the same window).
                // Guard with `!need_initial_configure` so an explicit `attach(None)` on
                // an initial/remap commit does not undo the configure just emitted above.
                Some(None) => {
                    if !need_initial_configure {
                        if let Some(xs) = self.xdg_surfaces.get_mut(&xdg_id) {
                            match &mut xs.role {
                                XdgRole::Toplevel {
                                    initial_configured, ..
                                }
                                | XdgRole::Popup {
                                    initial_configured, ..
                                } => {
                                    *initial_configured = false;
                                }
                                XdgRole::None => {}
                            }
                        }
                    }
                    self.remove_window(win_id);
                    return;
                }
                Some(Some(buf)) => (buf, true),
            };

            let decoded = self.decode_buffer_rgba(&buf);
            // Release newly attached buffers immediately because we copied the pixels into our snapshot.
            if should_release {
                buf.release();
            }
            let Some((raw_w, raw_h, raw_rgba)) = decoded else {
                return;
            };
            if raw_w == 0 || raw_h == 0 {
                self.remove_window(win_id);
                return;
            }
            let (scale_x, scale_y, effective_scale) = match active_viewport_dst {
                Some((dw, dh)) if dw > 0 && dh > 0 => {
                    let sx = (raw_w as f32) / (dw as f32);
                    let sy = (raw_h as f32) / (dh as f32);
                    (sx, sy, sx)
                }
                _ => {
                    let s = if scale.is_finite() && scale > 0.0 {
                        scale
                    } else {
                        1.0
                    };
                    (s, s, s)
                }
            };
            let is_popup = self
                .xdg_surfaces
                .get(&xdg_id)
                .is_some_and(|xs| matches!(xs.role, XdgRole::Popup { .. }));
            let (geom_w, geom_h, rgba, geom_origin) = crop_rgba_to_window_geometry(
                raw_rgba,
                raw_w,
                raw_h,
                scale_x,
                scale_y,
                active_geometry,
            );
            let (w, h, rgba, alpha_origin) =
                crop_rgba_alpha_shadow_margin(rgba, geom_w, geom_h, scale_x, scale_y);
            let popup_alpha_origin = if is_popup { alpha_origin } else { (0, 0) };
            let geom_origin = (
                geom_origin.0.saturating_add(alpha_origin.0),
                geom_origin.1.saturating_add(alpha_origin.1),
            );
            if let Some(xs) = self.xdg_surfaces.get_mut(&xdg_id) {
                xs.effective_geom_origin = geom_origin;
            }

            let meta = {
                let Some(xs) = self.xdg_surfaces.get_mut(&xdg_id) else {
                    return;
                };
                match &mut xs.role {
                    XdgRole::Toplevel {
                        title,
                        app_id,
                        last_w,
                        last_h,
                        decoration_mode,
                        ..
                    } => {
                        *last_w = ((geom_w as f32) / scale_x)
                            .round()
                            .clamp(1.0, u16::MAX as f32) as u16;
                        *last_h = ((geom_h as f32) / scale_y)
                            .round()
                            .clamp(1.0, u16::MAX as f32) as u16;
                        let decorated = toplevel_is_decorated(*decoration_mode);
                        WindowMeta {
                            win_id,
                            kind: WindowKind::Toplevel,
                            parent_id: None,
                            rel_x: 0,
                            rel_y: 0,
                            w,
                            h,
                            scale: effective_scale,
                            title: if title.is_empty() {
                                if app_id.is_empty() {
                                    format!("Wayland Window {win_id}")
                                } else {
                                    app_id.clone()
                                }
                            } else {
                                title.clone()
                            },
                            app_id: if app_id.is_empty() {
                                "wayland".into()
                            } else {
                                app_id.clone()
                            },
                            accept_focus: true,
                            input_region: None,
                            decorated,
                        }
                    }
                    XdgRole::Popup {
                        parent_win_id,
                        rel_x,
                        rel_y,
                        last_w,
                        last_h,
                        ..
                    } => {
                        *last_w = w;
                        *last_h = h;
                        WindowMeta {
                            win_id,
                            kind: WindowKind::Popup,
                            parent_id: *parent_win_id,
                            rel_x: rel_x.saturating_add(popup_alpha_origin.0),
                            rel_y: rel_y.saturating_add(popup_alpha_origin.1),
                            w,
                            h,
                            scale: effective_scale,
                            title: String::new(),
                            app_id: "wayland-popup".into(),
                            accept_focus: false,
                            input_region: None,
                            decorated: false,
                        }
                    }
                    XdgRole::None => return,
                }
            };

            let rgba = Arc::new(rgba);
            let mut is_new_toplevel = false;
            if let Ok(mut shared) = self.shared.lock() {
                if let Some(existing) = shared.windows.get_mut(&win_id) {
                    let meta_changed = window_meta_changed(&existing.meta, &meta);
                    existing.meta = meta;
                    existing.rgba = rgba;
                    existing.frame_seq = existing.frame_seq.wrapping_add(1);
                    if meta_changed {
                        existing.meta_seq = existing.meta_seq.wrapping_add(1);
                    }
                } else {
                    is_new_toplevel = meta.kind == WindowKind::Toplevel;
                    tracing::info!(
                        "wayland window mapped: win={win_id} kind={:?} {}x{} title={:?} app_id={:?}",
                        meta.kind,
                        meta.w,
                        meta.h,
                        meta.title,
                        meta.app_id
                    );
                    shared.windows.insert(
                        win_id,
                        WindowSnapshot {
                            meta,
                            rgba,
                            frame_seq: 1,
                            meta_seq: 1,
                        },
                    );
                }
            }

            if is_new_toplevel && self.focused_win.is_none() {
                self.set_keyboard_focus(Some(win_id), dh);
            }
        }

        fn surface_for_win(&self, win_id: u32) -> Option<WlSurface> {
            if let Some(xdg_id) = self.win_to_xdg.get(&win_id) {
                let xs = self.xdg_surfaces.get(xdg_id)?;
                return self.surfaces.get(&xs.surface_id).map(|s| s.resource.clone());
            }
            let xid = self.win_to_xid.get(&win_id)?;
            let sid = self.xwayland_windows.get(xid)?.surface_id.as_ref()?;
            self.surfaces.get(sid).map(|s| s.resource.clone())
        }

        fn commit_xwayland_surface(
            &mut self,
            xid: u32,
            win_id: u32,
            attached: Option<Option<WlBuffer>>,
            has_damage: bool,
            current_buffer: Option<WlBuffer>,
            scale: f32,
            dh: &DisplayHandle,
        ) {
            let (buf, should_release) = match attached {
                None => {
                    if !has_damage {
                        return;
                    }
                    let Some(cur) = current_buffer else {
                        return;
                    };
                    (cur, false)
                }
                Some(None) => {
                    self.remove_window(win_id);
                    return;
                }
                Some(Some(buf)) => (buf, true),
            };
            let decoded = self
                .decode_buffer_rgba(&buf)
                .map(|(w, h, rgba)| (w, h, Arc::new(rgba)));
            if should_release {
                buf.release();
            }
            let Some((w, h, rgba)) = decoded else {
                return;
            };
            if w == 0 || h == 0 {
                self.remove_window(win_id);
                return;
            }
            self.publish_xwayland_frame(xid, w, h, scale, rgba, dh);
        }

        fn build_xwayland_meta(&self, xid: u32, w: u16, h: u16, scale: f32) -> Option<WindowMeta> {
            let xw = self.xwayland_windows.get(&xid)?;
            let (parent_id, rel_x, rel_y) = if xw.is_popup {
                if let Some(pxid) = xw.parent_xid {
                    if let Some(parent) = self.xwayland_windows.get(&pxid) {
                        (Some(parent.win_id), xw.x - parent.x, xw.y - parent.y)
                    } else {
                        (None, xw.x, xw.y)
                    }
                } else {
                    (None, xw.x, xw.y)
                }
            } else {
                (None, 0, 0)
            };
            let title = if !xw.title.is_empty() {
                xw.title.clone()
            } else if !xw.app_id.is_empty() {
                xw.app_id.clone()
            } else {
                format!("X11 Window 0x{xid:x}")
            };
            let app_id = if !xw.app_id.is_empty() {
                xw.app_id.clone()
            } else {
                "xwayland".into()
            };
            Some(WindowMeta {
                win_id: xw.win_id,
                kind: if xw.is_popup {
                    WindowKind::Popup
                } else {
                    WindowKind::Toplevel
                },
                parent_id,
                rel_x,
                rel_y,
                w,
                h,
                scale,
                title,
                app_id,
                accept_focus: !xw.override_redirect,
                input_region: None,
                decorated: !xw.override_redirect && !xw.is_popup,
            })
        }

        fn window_accepts_focus(&self, win_id: u32) -> bool {
            if let Some(&xid) = self.win_to_xid.get(&win_id) {
                return self
                    .xwayland_windows
                    .get(&xid)
                    .map(|xw| !xw.override_redirect)
                    .unwrap_or(false);
            }
            if let Some(xdg_id) = self.win_to_xdg.get(&win_id) {
                return self
                    .xdg_surfaces
                    .get(xdg_id)
                    .map(|xs| matches!(xs.role, XdgRole::Toplevel { .. }))
                    .unwrap_or(false);
            }
            false
        }

        fn window_meta_changed(a: &WindowMeta, b: &WindowMeta) -> bool {
            a.kind != b.kind
                || a.parent_id != b.parent_id
                || a.rel_x != b.rel_x
                || a.rel_y != b.rel_y
                || a.w != b.w
                || a.h != b.h
                || a.scale.to_bits() != b.scale.to_bits()
                || a.title != b.title
                || a.app_id != b.app_id
                || a.accept_focus != b.accept_focus
        }

        fn publish_xwayland_frame(
            &mut self,
            xid: u32,
            w: u16,
            h: u16,
            scale: f32,
            rgba: Arc<Vec<u8>>,
            dh: &DisplayHandle,
        ) {
            if let Some(xw) = self.xwayland_windows.get_mut(&xid) {
                xw.w = w;
                xw.h = h;
            }
            let Some(meta) = self.build_xwayland_meta(xid, w, h, scale) else {
                return;
            };
            let win_id = meta.win_id;
            let mut is_new_toplevel = false;
            if let Ok(mut shared) = self.shared.lock() {
                if let Some(existing) = shared.windows.get_mut(&win_id) {
                    let meta_changed = Self::window_meta_changed(&existing.meta, &meta);
                    existing.meta = meta;
                    existing.rgba = rgba;
                    existing.frame_seq = existing.frame_seq.wrapping_add(1);
                    if meta_changed {
                        existing.meta_seq = existing.meta_seq.wrapping_add(1);
                    }
                } else {
                    is_new_toplevel = meta.kind == WindowKind::Toplevel && meta.accept_focus;
                    tracing::info!(
                        "xwayland window mapped: win={win_id} xid=0x{xid:x} kind={:?} {}x{} title={:?} app_id={:?}",
                        meta.kind,
                        meta.w,
                        meta.h,
                        meta.title,
                        meta.app_id
                    );
                    shared.windows.insert(
                        win_id,
                        WindowSnapshot {
                            meta,
                            rgba,
                            frame_seq: 1,
                            meta_seq: 1,
                        },
                    );
                }
            }
            if is_new_toplevel && self.focused_win.is_none() {
                self.set_keyboard_focus(Some(win_id), dh);
            }
        }

        fn pair_xwayland_surface(&mut self, xid: u32, sid: ObjectId, dh: &DisplayHandle) {
            let mut old_sid = None;
            let win_id = if let Some(xw) = self.xwayland_windows.get_mut(&xid) {
                old_sid = xw.surface_id.replace(sid.clone());
                xw.win_id
            } else {
                let wid = self.alloc_win_id();
                self.win_to_xid.insert(wid, xid);
                self.xwayland_windows.insert(
                    xid,
                    XWaylandWindowState {
                        win_id: wid,
                        surface_id: Some(sid.clone()),
                        override_redirect: false,
                        is_popup: false,
                        parent_xid: None,
                        x: 0,
                        y: 0,
                        w: 1,
                        h: 1,
                        title: String::new(),
                        app_id: String::new(),
                    },
                );
                wid
            };
            if let Some(prev) = old_sid {
                if prev != sid {
                    if let Some(prev_surf) = self.surfaces.get_mut(&prev) {
                        if prev_surf.win_id == Some(win_id) {
                            prev_surf.win_id = None;
                        }
                    }
                }
            }
            let mut cached = None;
            let mut scale = 1.0f32;
            if let Some(surf) = self.surfaces.get_mut(&sid) {
                surf.win_id = Some(win_id);
                scale = surf.buffer_scale.max(1) as f32;
                cached = surf.pending_unpaired_frame.take();
            }
            if let Some((w, h, rgba)) = cached {
                if w > 0 && h > 0 {
                    self.publish_xwayland_frame(xid, w, h, scale, rgba, dh);
                }
            }
        }

        fn handle_xwayland_event(&mut self, ev: XWaylandEvent, dh: &DisplayHandle) {
            match ev {
                XWaylandEvent::WindowMapped {
                    xid,
                    override_redirect,
                    parent_xid,
                    x,
                    y,
                    w,
                    h,
                    title,
                    app_id,
                    is_popup,
                } => {
                    let app_id_for_icon = app_id.clone();
                    let win_id = if let Some(existing) = self.xwayland_windows.get_mut(&xid) {
                        existing.override_redirect = override_redirect;
                        existing.is_popup = is_popup;
                        existing.parent_xid = parent_xid;
                        existing.x = x;
                        existing.y = y;
                        existing.w = w;
                        existing.h = h;
                        existing.title = title;
                        existing.app_id = app_id;
                        let win_id = existing.win_id;
                        let snap_dims = self.shared.lock().ok().and_then(|shared| {
                            shared
                                .windows
                                .get(&win_id)
                                .map(|s| (s.meta.w, s.meta.h, s.meta.scale))
                        });
                        if let Some((sw, sh, scale)) = snap_dims {
                            if let Some(meta) = self.build_xwayland_meta(xid, sw, sh, scale) {
                                if let Ok(mut shared) = self.shared.lock() {
                                    if let Some(snap) = shared.windows.get_mut(&win_id) {
                                        if Self::window_meta_changed(&snap.meta, &meta) {
                                            snap.meta = meta;
                                            snap.meta_seq = snap.meta_seq.wrapping_add(1);
                                        }
                                    }
                                }
                            }
                        }
                        win_id
                    } else {
                        let win_id = self.alloc_win_id();
                        self.win_to_xid.insert(win_id, xid);
                        self.xwayland_windows.insert(
                            xid,
                            XWaylandWindowState {
                                win_id,
                                surface_id: None,
                                override_redirect,
                                is_popup,
                                parent_xid,
                                x,
                                y,
                                w,
                                h,
                                title,
                                app_id,
                            },
                        );
                        win_id
                    };
                    if !is_popup && !app_id_for_icon.is_empty() {
                        let has_icon = self
                            .shared
                            .lock()
                            .map(|g| g.icons.contains_key(&win_id))
                            .unwrap_or(false);
                        if !has_icon {
                            if let Some((iw, ih, rgba)) =
                                self.resolve_cached_app_icon(&app_id_for_icon)
                            {
                                if let Ok(mut shared) = self.shared.lock() {
                                    if !shared.icons.contains_key(&win_id) {
                                        shared.set_window_icon(win_id, iw, ih, rgba);
                                    }
                                }
                            }
                        }
                    }
                }
                XWaylandEvent::PairSurface {
                    xid,
                    surface_protocol_id,
                } => {
                    let Some(xwl_cid) = self.xwayland_client_id.clone() else {
                        return;
                    };
                    let matched_sid = self
                        .surfaces
                        .iter()
                        .find(|(_, s)| {
                            s.resource.id().protocol_id() == surface_protocol_id
                                && s.resource.client().map(|c| c.id()) == Some(xwl_cid.clone())
                        })
                        .map(|(sid, _)| sid.clone());
                    let Some(sid) = matched_sid else {
                        // `WL_SURFACE_ID` arrived before `wl_compositor.create_surface` was
                        // dispatched on the Wayland socket; defer pairing until CreateSurface.
                        self.pending_xwl_pairs.retain(|_, v| *v != xid);
                        self.pending_xwl_pairs.insert(surface_protocol_id, xid);
                        return;
                    };
                    self.pending_xwl_pairs.retain(|_, v| *v != xid);
                    self.pair_xwayland_surface(xid, sid, dh);
                }
                XWaylandEvent::WindowGeometry { xid, x, y, w, h } => {
                    let Some(xw) = self.xwayland_windows.get_mut(&xid) else {
                        return;
                    };
                    xw.x = x;
                    xw.y = y;
                    xw.w = w;
                    xw.h = h;
                    let win_id = xw.win_id;
                    if let Some(meta) = self.build_xwayland_meta(xid, w, h, 1.0) {
                        if let Ok(mut shared) = self.shared.lock() {
                            if let Some(snap) = shared.windows.get_mut(&win_id) {
                                if snap.meta.rel_x != meta.rel_x || snap.meta.rel_y != meta.rel_y {
                                    snap.meta.rel_x = meta.rel_x;
                                    snap.meta.rel_y = meta.rel_y;
                                    snap.meta_seq = snap.meta_seq.wrapping_add(1);
                                }
                            }
                        }
                    }
                }
                XWaylandEvent::WindowTitle { xid, title } => {
                    let Some(xw) = self.xwayland_windows.get_mut(&xid) else {
                        return;
                    };
                    xw.title = title;
                    let win_id = xw.win_id;
                    let new_title = if !xw.title.is_empty() {
                        xw.title.clone()
                    } else if !xw.app_id.is_empty() {
                        xw.app_id.clone()
                    } else {
                        format!("X11 Window 0x{xid:x}")
                    };
                    if let Ok(mut shared) = self.shared.lock() {
                        if let Some(snap) = shared.windows.get_mut(&win_id) {
                            if snap.meta.title != new_title {
                                snap.meta.title = new_title;
                                snap.meta_seq = snap.meta_seq.wrapping_add(1);
                            }
                        }
                    }
                }
                XWaylandEvent::WindowIcon { xid, w, h, rgba } => {
                    let Some(xw) = self.xwayland_windows.get(&xid) else {
                        return;
                    };
                    let win_id = xw.win_id;
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.set_window_icon(win_id, w, h, rgba);
                    }
                }
                XWaylandEvent::WindowState { xid, action } => {
                    let Some(xw) = self.xwayland_windows.get(&xid) else {
                        return;
                    };
                    let win_id = xw.win_id;
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.push_window_state(win_id, action);
                    }
                }
                XWaylandEvent::WindowUnmapped { xid } => {
                    self.pending_xwl_pairs.retain(|_, v| *v != xid);
                    if let Some(xw) = self.xwayland_windows.remove(&xid) {
                        self.win_to_xid.remove(&xw.win_id);
                        if let Some(sid) = xw.surface_id {
                            if let Some(surf) = self.surfaces.get_mut(&sid) {
                                surf.win_id = None;
                                surf.pending_unpaired_frame = None;
                            }
                        }
                        self.remove_window(xw.win_id);
                    }
                }
                XWaylandEvent::Connected(_) => {
                    // Handled in the compositor loop before handle_xwayland_event.
                }
                XWaylandEvent::Disconnected => {
                    self.xwayland_client_id = None;
                    self.pending_xwl_pairs.clear();
                    let all_xwl: Vec<XWaylandWindowState> =
                        self.xwayland_windows.drain().map(|(_, xw)| xw).collect();
                    self.win_to_xid.clear();
                    for xw in all_xwl {
                        if let Some(sid) = xw.surface_id {
                            if let Some(surf) = self.surfaces.get_mut(&sid) {
                                surf.win_id = None;
                                surf.pending_unpaired_frame = None;
                            }
                        }
                        self.remove_window(xw.win_id);
                    }
                }
            }
        }

        fn send_selection_to_client(&mut self, client: &Client, dh: &DisplayHandle) {
            let Some(clip) = self.current_shared_clipboard() else {
                return;
            };
            self.data_devices.retain(|_, dd| dd.is_alive());
            let target_devices: Vec<WlDataDevice> = self
                .data_devices
                .values()
                .filter(|dd| dd.client().as_ref() == Some(client))
                .cloned()
                .collect();
            for dd in target_devices {
                match client.create_resource::<WlDataOffer, (), CompositorState>(
                    dh,
                    dd.version(),
                    (),
                ) {
                    Ok(offer) => {
                        dd.data_offer(&offer);
                        for (mime, _) in &clip.entries {
                            offer.offer(mime.clone());
                        }
                        self.data_offers.insert(
                            offer.id(),
                            DataOfferState {
                                resource: offer.clone(),
                                payload: clip.clone(),
                            },
                        );
                        dd.selection(Some(&offer));
                    }
                    Err(e) => {
                        tracing::warn!("wayland create WlDataOffer failed: {e}");
                    }
                }
            }
        }

        fn send_selection_to_focused(&mut self, dh: &DisplayHandle) {
            let Some(win_id) = self.focused_win else {
                return;
            };
            let Some(surf) = self.surface_for_win(win_id) else {
                return;
            };
            if let Some(client) = surf.client() {
                self.send_selection_to_client(&client, dh);
            }
        }

        fn set_keyboard_focus(&mut self, target: Option<u32>, dh: &DisplayHandle) {
            if let Some(new_id) = target {
                if !self.window_accepts_focus(new_id) {
                    return;
                }
            }
            if self.focused_win == target {
                return;
            }
            self.prune_dead_seat_resources();
            let old = self.focused_win.take();
            if let Some(old_id) = old {
                if let Some(old_surf) = self.surface_for_win(old_id) {
                    let serial = self.next_serial();
                    for kb in &self.keyboards {
                        if kb.client() == old_surf.client() {
                            kb.leave(serial, &old_surf);
                        }
                    }
                    let old_sid = old_surf.id();
                    for ti in self.text_inputs.values_mut() {
                        if ti.entered_surface.as_ref() == Some(&old_sid) {
                            ti.resource.leave(&old_surf);
                            ti.entered_surface = None;
                            ti.enabled = false;
                            ti.pending_enabled = None;
                        }
                    }
                }
            }
            if let Some(new_id) = target {
                if let Some(new_surf) = self.surface_for_win(new_id) {
                    let serial = self.next_serial();
                    for kb in &self.keyboards {
                        if kb.client() == new_surf.client() {
                            kb.enter(serial, &new_surf, Vec::new());
                            kb.modifiers(
                                serial,
                                self.modifiers.depressed(),
                                0,
                                self.modifiers.locked(),
                                0,
                            );
                        }
                    }
                    let new_sid = new_surf.id();
                    for ti in self.text_inputs.values_mut() {
                        if ti.resource.client() == new_surf.client() {
                            ti.resource.enter(&new_surf);
                            ti.entered_surface = Some(new_sid.clone());
                        }
                    }
                    self.focused_win = Some(new_id);
                    if let Some(&xid) = self.win_to_xid.get(&new_id) {
                        let accepts = self
                            .xwayland_windows
                            .get(&xid)
                            .map(|xw| !xw.override_redirect)
                            .unwrap_or(false);
                        if accepts {
                            if let Some(ref tx) = self.xwl_cmd_tx {
                                let _ = tx.send(XWaylandCmd::Focus { xid });
                            }
                        }
                    }
                    if let Some(client) = new_surf.client() {
                        self.send_selection_to_client(&client, dh);
                    }
                }
            }
            if let Some(old_id) = old {
                self.configure_toplevel_by_win_id(old_id);
            }
            if let Some(new_id) = self.focused_win {
                self.configure_toplevel_by_win_id(new_id);
            }
        }

        fn leave_pointer_focus(&mut self) {
            self.prune_dead_seat_resources();
            if let Some(old_id) = self.pointer_win.take() {
                if let Some(old_surf) = self.surface_for_win(old_id) {
                    let serial = self.next_serial();
                    for p in &self.pointers {
                        if p.client() == old_surf.client() {
                            p.leave(serial, &old_surf);
                            if p.version() >= 5 {
                                p.frame();
                            }
                        }
                    }
                }
            }
        }

        fn ensure_pointer_enter(&mut self, win_id: u32, x: f64, y: f64) {
            self.prune_dead_seat_resources();
            if self.pointer_win == Some(win_id) {
                return;
            }
            self.leave_pointer_focus();
            if let Some(new_surf) = self.surface_for_win(win_id) {
                let serial = self.next_serial();
                for p in &self.pointers {
                    if p.client() == new_surf.client() {
                        p.enter(serial, &new_surf, x, y);
                        if p.version() >= 5 {
                            p.frame();
                        }
                    }
                }
                self.pointer_win = Some(win_id);
                self.push_outbound(S2C::CursorShape {
                    win_id,
                    shape: CursorShape::Default,
                });
            }
        }

        fn handle_c2s(&mut self, msg: C2S, dh: &DisplayHandle) {
            match msg {
                C2S::PointerMove { win_id, x, y } => {
                    let (gx, gy) = self.window_geometry_origin(win_id);
                    let (fx, fy) = (x as f64 + gx as f64, y as f64 + gy as f64);
                    self.last_pointer_pos = (fx, fy);
                    self.ensure_pointer_enter(win_id, fx, fy);
                    let time = self.now_ms();
                    if let Some(surf) = self.surface_for_win(win_id) {
                        for p in &self.pointers {
                            if p.client() == surf.client() {
                                p.motion(time, fx, fy);
                                if p.version() >= 5 {
                                    p.frame();
                                }
                            }
                        }
                    }
                }
                C2S::PointerButton {
                    win_id,
                    button,
                    pressed,
                } => {
                    let linux_btn = match button {
                        1 => 0x110u32, // BTN_LEFT
                        2 => 0x111u32, // BTN_RIGHT
                        3 => 0x112u32, // BTN_MIDDLE
                        other => other,
                    };
                    let (fx, fy) = self.last_pointer_pos;
                    self.ensure_pointer_enter(win_id, fx, fy);
                    if pressed && self.window_accepts_focus(win_id) {
                        self.set_keyboard_focus(Some(win_id), dh);
                    }
                    let serial = self.next_serial();
                    let time = self.now_ms();
                    let state = if pressed {
                        ButtonState::Pressed
                    } else {
                        ButtonState::Released
                    };
                    if let Some(surf) = self.surface_for_win(win_id) {
                        for p in &self.pointers {
                            if p.client() == surf.client() {
                                p.button(serial, time, linux_btn, state);
                                if p.version() >= 5 {
                                    p.frame();
                                }
                            }
                        }
                    }
                }
                C2S::PointerScroll { win_id, dx, dy } => {
                    let (fx, fy) = self.last_pointer_pos;
                    self.ensure_pointer_enter(win_id, fx, fy);
                    let time = self.now_ms();
                    // Wayland VerticalScroll positive = down; Seam dy > 0 = wheel up.
                    let wy = -(dy as f64);
                    let wx = dx as f64;
                    let v120_y = scroll_delta_to_v120(wy);
                    let v120_x = scroll_delta_to_v120(wx);
                    if v120_y.is_none() && v120_x.is_none() {
                        return;
                    }
                    if let Some(surf) = self.surface_for_win(win_id) {
                        for p in &self.pointers {
                            if p.client() == surf.client() {
                                let ver = p.version();
                                if ver >= 5 {
                                    p.axis_source(AxisSource::Wheel);
                                }
                                if let Some(v) = v120_y {
                                    if ver >= 8 {
                                        p.axis_value120(Axis::VerticalScroll, v);
                                    } else if ver >= 5 {
                                        let steps = wy.round() as i32;
                                        if steps != 0 {
                                            p.axis_discrete(Axis::VerticalScroll, steps);
                                        }
                                    }
                                    p.axis(time, Axis::VerticalScroll, wy * 15.0);
                                }
                                if let Some(v) = v120_x {
                                    if ver >= 8 {
                                        p.axis_value120(Axis::HorizontalScroll, v);
                                    } else if ver >= 5 {
                                        let steps = wx.round() as i32;
                                        if steps != 0 {
                                            p.axis_discrete(Axis::HorizontalScroll, steps);
                                        }
                                    }
                                    p.axis(time, Axis::HorizontalScroll, wx * 15.0);
                                }
                                if ver >= 5 {
                                    p.frame();
                                }
                            }
                        }
                    }
                }
                C2S::KeyEvent {
                    keycode,
                    pressed,
                    modifiers,
                } => {
                    if keycode == 0 {
                        return;
                    }
                    // Always track modifier presses/releases even when no window is focused
                    // (e.g. releasing Ctrl after Ctrl+D closes the last terminal).
                    let mod_changed = self.modifiers.update(keycode, pressed, modifiers);
                    let Some(focus_win) = self.focused_win else {
                        return;
                    };
                    let Some(surf) = self.surface_for_win(focus_win) else {
                        return;
                    };
                    let serial = self.next_serial();
                    let time = self.now_ms();
                    let state = if pressed {
                        KeyState::Pressed
                    } else {
                        KeyState::Released
                    };
                    let mserial = if mod_changed {
                        Some(self.next_serial())
                    } else {
                        None
                    };
                    let mods_depressed = self.modifiers.depressed();
                    let mods_locked = self.modifiers.locked();
                    for kb in &self.keyboards {
                        if kb.client() == surf.client() {
                            kb.key(serial, time, keycode, state);
                            if let Some(ms) = mserial {
                                kb.modifiers(ms, mods_depressed, 0, mods_locked, 0);
                            }
                        }
                    }
                }
                C2S::WindowFocus { win_id, focused } => {
                    if focused {
                        self.set_keyboard_focus(Some(win_id), dh);
                    } else if self.focused_win == Some(win_id) {
                        self.set_keyboard_focus(None, dh);
                    }
                }
                C2S::WindowResize {
                    win_id,
                    w,
                    h,
                    scale,
                } => {
                    self.update_output_scale(scale);
                    if let Some(&xid) = self.win_to_xid.get(&win_id) {
                        if let Some(ref tx) = self.xwl_cmd_tx {
                            let _ = tx.send(XWaylandCmd::Resize {
                                xid,
                                w: w.max(1),
                                h: h.max(1),
                            });
                        }
                        return;
                    }
                    let Some(xdg_id) = self.win_to_xdg.get(&win_id).cloned() else {
                        return;
                    };
                    let serial = self.next_serial();
                    if let Some(xs) = self.xdg_surfaces.get_mut(&xdg_id) {
                        if let XdgRole::Toplevel {
                            resource,
                            last_w,
                            last_h,
                            maximized,
                            fullscreen,
                            ..
                        } = &mut xs.role
                        {
                            *last_w = w.max(1);
                            *last_h = h.max(1);
                            let activated = self.focused_win == Some(win_id);
                            let states = build_toplevel_states(activated, *maximized, *fullscreen);
                            resource.configure(*last_w as i32, *last_h as i32, states);
                            xs.resource.configure(serial);
                        }
                    }
                }
                C2S::WindowClose { win_id } => {
                    if let Some(&xid) = self.win_to_xid.get(&win_id) {
                        if let Some(ref tx) = self.xwl_cmd_tx {
                            let _ = tx.send(XWaylandCmd::Close { xid });
                        }
                        return;
                    }
                    let Some(xdg_id) = self.win_to_xdg.get(&win_id).cloned() else {
                        return;
                    };
                    if let Some(xs) = self.xdg_surfaces.get(&xdg_id) {
                        match &xs.role {
                            XdgRole::Toplevel { resource, .. } => resource.close(),
                            XdgRole::Popup { resource, .. } => resource.popup_done(),
                            XdgRole::None => {}
                        }
                    }
                }
                C2S::WindowForceClose { win_id } => {
                    if let Some(&xid) = self.win_to_xid.get(&win_id) {
                        if let Some(ref tx) = self.xwl_cmd_tx {
                            let _ = tx.send(XWaylandCmd::ForceClose { xid });
                        }
                        return;
                    }
                    if !self.win_to_xdg.contains_key(&win_id) {
                        return;
                    }
                    if let Some(surf) = self.surface_for_win(win_id) {
                        if let Some(client) = surf.client() {
                            if let Ok(creds) = client.get_credentials(dh) {
                                let self_pid = std::process::id() as libc::pid_t;
                                if creds.pid > 1 && creds.pid != self_pid {
                                    tracing::info!(
                                        "Wayland C2S::WindowForceClose win={win_id} -> SIGTERM pid={}",
                                        creds.pid
                                    );
                                    unsafe {
                                        libc::kill(creds.pid, libc::SIGTERM);
                                    }
                                }
                            }
                        }
                    }
                }
                C2S::WindowStateSync {
                    win_id,
                    maximized,
                    fullscreen,
                } => {
                    if let Some(&xid) = self.win_to_xid.get(&win_id) {
                        if let Some(ref tx) = self.xwl_cmd_tx {
                            let _ = tx.send(XWaylandCmd::StateSync {
                                xid,
                                maximized,
                                fullscreen,
                            });
                        }
                        return;
                    }
                    let Some(xdg_id) = self.win_to_xdg.get(&win_id).cloned() else {
                        return;
                    };
                    let serial = self.next_serial();
                    if let Some(xs) = self.xdg_surfaces.get_mut(&xdg_id) {
                        if let XdgRole::Toplevel {
                            resource,
                            last_w,
                            last_h,
                            maximized: cur_max,
                            fullscreen: cur_fs,
                            ..
                        } = &mut xs.role
                        {
                            *cur_max = maximized;
                            *cur_fs = fullscreen;
                            let activated = self.focused_win == Some(win_id);
                            let states = build_toplevel_states(activated, *cur_max, *cur_fs);
                            let (cw, ch) = if *last_w > 0 && *last_h > 0 {
                                (*last_w as i32, *last_h as i32)
                            } else {
                                (0, 0)
                            };
                            resource.configure(cw, ch, states);
                            xs.resource.configure(serial);
                        }
                    }
                }
                C2S::ImePreedit {
                    win_id,
                    text,
                    cursor,
                } => {
                    let target_win = if win_id != 0 {
                        Some(win_id)
                    } else {
                        self.focused_win
                    };
                    let Some(wid) = target_win else {
                        return;
                    };
                    let Some(surf) = self.surface_for_win(wid) else {
                        return;
                    };
                    let (cbegin, cend) = if text.is_empty() {
                        (-1i32, -1i32)
                    } else if let Some((a, b)) = cursor {
                        let len = text.len() as i32;
                        ((a as i32).clamp(0, len), (b as i32).clamp(0, len))
                    } else {
                        let len = text.len() as i32;
                        (len, len)
                    };
                    let preedit = if text.is_empty() { None } else { Some(text) };
                    for ti in self.text_inputs.values() {
                        if ti.enabled && ti.resource.client() == surf.client() {
                            ti.resource.preedit_string(preedit.clone(), cbegin, cend);
                            ti.resource.done(ti.serial);
                        }
                    }
                }
                C2S::ImeCommit { win_id, text } => {
                    let target_win = if win_id != 0 {
                        Some(win_id)
                    } else {
                        self.focused_win
                    };
                    let Some(wid) = target_win else {
                        return;
                    };
                    let Some(surf) = self.surface_for_win(wid) else {
                        return;
                    };
                    let mut delivered = false;
                    for ti in self.text_inputs.values() {
                        if ti.enabled && ti.resource.client() == surf.client() {
                            ti.resource.commit_string(Some(text.clone()));
                            ti.resource.done(ti.serial);
                            delivered = true;
                        }
                    }
                    if !delivered {
                        tracing::debug!(
                            "C2S::ImeCommit ({} bytes) for win={wid}: no enabled zwp_text_input_v3 (registered={})",
                            text.len(),
                            self.text_inputs.len()
                        );
                    }
                }
                C2S::ClipboardUpdate { text } => {
                    self.set_shared_clipboard(Some(Arc::new(ClipboardPayload::from_text(text))));
                    self.send_selection_to_focused(dh);
                }
                C2S::BulkChunk {
                    transfer_id,
                    kind,
                    win_id,
                    name,
                    total_len,
                    offset,
                    data,
                } => {
                    if let Some(done) =
                        self.bulk_rx
                            .push(transfer_id, kind, win_id, name, total_len, offset, &data)
                    {
                        match done.kind {
                            BulkKind::ClipboardImagePng => {
                                tracing::info!(
                                    "wayland clipboard image received from client ({} bytes)",
                                    done.bytes.len()
                                );
                                self.set_shared_clipboard(Some(Arc::new(
                                    ClipboardPayload::from_png(done.bytes),
                                )));
                                self.send_selection_to_focused(dh);
                            }
                            BulkKind::FileDrop => {
                                let safe = sanitize_drop_filename(&done.name);
                                let dir = std::path::PathBuf::from(format!(
                                    "/tmp/seam-drops/{transfer_id}"
                                ));
                                let path = dir.join(&safe);
                                match std::fs::create_dir_all(&dir)
                                    .and_then(|_| std::fs::write(&path, &done.bytes))
                                {
                                    Ok(()) => {
                                        let uri = percent_encode_file_uri(&path);
                                        tracing::info!(
                                            "wayland file drop saved: {} ({} bytes) -> {}",
                                            path.display(),
                                            done.bytes.len(),
                                            uri
                                        );
                                        if done.win_id != 0 {
                                            self.set_keyboard_focus(Some(done.win_id), dh);
                                        }
                                        self.set_shared_clipboard(Some(Arc::new(
                                            ClipboardPayload::from_file_uri(uri),
                                        )));
                                        self.send_selection_to_focused(dh);
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            "wayland file drop write {} failed: {e}",
                                            path.display()
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Converts an XRGB8888 / ARGB8888 (little-endian BGRA) SHM buffer into tightly packed RGBA8888.
    fn copy_shm_buffer_to_rgba(buf: &ShmBufferData) -> Option<Vec<u8>> {
        let w = buf.width as usize;
        let h = buf.height as usize;
        if w == 0 || h == 0 || buf.stride < w.checked_mul(4)? {
            return None;
        }
        let required = buf
            .offset
            .checked_add(buf.stride.checked_mul(h)?)?;
        let pool = buf.pool.inner.as_ref()?.lock().ok()?;
        let src = pool.as_slice();
        if required > src.len() {
            return None;
        }
        let opaque = buf.format == ShmFormat::Xrgb8888;
        let mut out = vec![0u8; w * h * 4];
        for y in 0..h {
            let row = &src[buf.offset + y * buf.stride..buf.offset + y * buf.stride + w * 4];
            let dst = &mut out[y * w * 4..(y + 1) * w * 4];
            for (s, d) in row.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                d[0] = s[2]; // R
                d[1] = s[1]; // G
                d[2] = s[0]; // B
                d[3] = if opaque { 255 } else { s[3] }; // A
            }
        }
        Some(out)
    }

    /// Minimal standard US evdev XKB keymap sent to Wayland clients on `wl_seat::get_keyboard`.
    const MINIMAL_EVDEV_XKB_KEYMAP: &str = r#"xkb_keymap {
xkb_keycodes "(unnamed)" {
    minimum = 8;
    maximum = 255;
    <ESC>  = 9;   <AE01> = 10;  <AE02> = 11;  <AE03> = 12;  <AE04> = 13;
    <AE05> = 14;  <AE06> = 15;  <AE07> = 16;  <AE08> = 17;  <AE09> = 18;
    <AE10> = 19;  <AE11> = 20;  <AE12> = 21;  <BKSP> = 22;  <TAB>  = 23;
    <AD01> = 24;  <AD02> = 25;  <AD03> = 26;  <AD04> = 27;  <AD05> = 28;
    <AD06> = 29;  <AD07> = 30;  <AD08> = 31;  <AD09> = 32;  <AD10> = 33;
    <AD11> = 34;  <AD12> = 35;  <RTRN> = 36;  <LCTL> = 37;
    <AC01> = 38;  <AC02> = 39;  <AC03> = 40;  <AC04> = 41;  <AC05> = 42;
    <AC06> = 43;  <AC07> = 44;  <AC08> = 45;  <AC09> = 46;  <AC10> = 47;
    <AC11> = 48;  <TLDE> = 49;  <LFSH> = 50;  <BKSL> = 51;
    <AB01> = 52;  <AB02> = 53;  <AB03> = 54;  <AB04> = 55;  <AB05> = 56;
    <AB06> = 57;  <AB07> = 58;  <AB08> = 59;  <AB09> = 60;  <AB10> = 61;
    <RTSH> = 62;  <KPMU> = 63;  <LALT> = 64;  <SPCE> = 65;  <CAPS> = 66;
    <FK01> = 67;  <FK02> = 68;  <FK03> = 69;  <FK04> = 70;  <FK05> = 71;
    <FK06> = 72;  <FK07> = 73;  <FK08> = 74;  <FK09> = 75;  <FK10> = 76;
    <NMLK> = 77;  <SCLK> = 78;  <KP7>  = 79;  <KP8>  = 80;  <KP9>  = 81;
    <KPSU> = 82;  <KP4>  = 83;  <KP5>  = 84;  <KP6>  = 85;  <KPAD> = 86;
    <KP1>  = 87;  <KP2>  = 88;  <KP3>  = 89;  <KP0>  = 90;  <KPDL> = 91;
    <FK11> = 95;  <FK12> = 96;  <KPEN> = 104; <RCTL> = 105; <KPDV> = 106;
    <PRSC> = 107; <RALT> = 108; <HOME> = 110; <UP>   = 111; <PGUP> = 112;
    <LEFT> = 113; <RGHT> = 114; <END>  = 115; <DOWN> = 116; <PGDN> = 117;
    <INS>  = 118; <DELE> = 119; <PAUS> = 127; <LWIN> = 133; <RWIN> = 134;
    <COMP> = 135;
    indicator 1 = "Caps Lock";
    indicator 2 = "Num Lock";
    indicator 3 = "Scroll Lock";
};
xkb_types "(unnamed)" {
    virtual_modifiers NumLock,Alt,LevelThree,Super;
    type "ONE_LEVEL" { modifiers= none; level_name[Level1]= "Any"; };
    type "TWO_LEVEL" { modifiers= Shift; map[Shift]= Level2; level_name[Level1]= "Base"; level_name[Level2]= "Shift"; };
    type "ALPHABETIC" { modifiers= Shift+Lock; map[Shift]= Level2; map[Lock]= Level2; level_name[Level1]= "Base"; level_name[Level2]= "Caps"; };
    type "KEYPAD" { modifiers= Shift+NumLock; map[Shift]= Level2; map[NumLock]= Level2; level_name[Level1]= "Base"; level_name[Level2]= "Number"; };
};
xkb_compatibility "(unnamed)" {
    virtual_modifiers NumLock,Alt,LevelThree,Super;
    interpret.useModMapMods= AnyLevel;
    interpret Shift_L+AnyOf(all)   { action= SetMods(modifiers=Shift); };
    interpret Shift_R+AnyOf(all)   { action= SetMods(modifiers=Shift); };
    interpret Control_L+AnyOf(all) { action= SetMods(modifiers=Control); };
    interpret Control_R+AnyOf(all) { action= SetMods(modifiers=Control); };
    interpret Alt_L+AnyOf(all)     { action= SetMods(modifiers=Mod1); };
    interpret Alt_R+AnyOf(all)     { action= SetMods(modifiers=Mod1); };
    interpret Super_L+AnyOf(all)   { action= SetMods(modifiers=Mod4); };
    interpret Super_R+AnyOf(all)   { action= SetMods(modifiers=Mod4); };
    interpret Caps_Lock+AnyOf(all) { action= LockMods(modifiers=Lock); };
    interpret Num_Lock+AnyOf(all)  { virtualModifier= NumLock; action= LockMods(modifiers=NumLock); };
    interpret Any+AnyOf(all)       { action= SetMods(modifiers=modMapMods); };
    indicator "Caps Lock" {
        !allowExplicit;
        whichModState= locked;
        modifiers= Lock;
    };
    indicator "Num Lock" {
        !allowExplicit;
        whichModState= locked;
        modifiers= NumLock;
    };
    indicator "Scroll Lock" {
        whichModState= locked;
        modifiers= Mod3;
    };
};
xkb_symbols "(unnamed)" {
    name[group1]="English (US)";
    key <ESC>  { [ Escape ] };
    key <AE01> { [ 1, exclam ] };       key <AE02> { [ 2, at ] };
    key <AE03> { [ 3, numbersign ] };   key <AE04> { [ 4, dollar ] };
    key <AE05> { [ 5, percent ] };      key <AE06> { [ 6, asciicircum ] };
    key <AE07> { [ 7, ampersand ] };    key <AE08> { [ 8, asterisk ] };
    key <AE09> { [ 9, parenleft ] };    key <AE10> { [ 0, parenright ] };
    key <AE11> { [ minus, underscore ] }; key <AE12> { [ equal, plus ] };
    key <BKSP> { [ BackSpace ] };       key <TAB>  { [ Tab, ISO_Left_Tab ] };
    key <AD01> { [ q, Q ] }; key <AD02> { [ w, W ] }; key <AD03> { [ e, E ] };
    key <AD04> { [ r, R ] }; key <AD05> { [ t, T ] }; key <AD06> { [ y, Y ] };
    key <AD07> { [ u, U ] }; key <AD08> { [ i, I ] }; key <AD09> { [ o, O ] };
    key <AD10> { [ p, P ] }; key <AD11> { [ bracketleft, braceleft ] };
    key <AD12> { [ bracketright, braceright ] }; key <RTRN> { [ Return ] };
    key <AC01> { [ a, A ] }; key <AC02> { [ s, S ] }; key <AC03> { [ d, D ] };
    key <AC04> { [ f, F ] }; key <AC05> { [ g, G ] }; key <AC06> { [ h, H ] };
    key <AC07> { [ j, J ] }; key <AC08> { [ k, K ] }; key <AC09> { [ l, L ] };
    key <AC10> { [ semicolon, colon ] }; key <AC11> { [ apostrophe, quotedbl ] };
    key <TLDE> { [ grave, asciitilde ] }; key <BKSL> { [ backslash, bar ] };
    key <AB01> { [ z, Z ] }; key <AB02> { [ x, X ] }; key <AB03> { [ c, C ] };
    key <AB04> { [ v, V ] }; key <AB05> { [ b, B ] }; key <AB06> { [ n, N ] };
    key <AB07> { [ m, M ] }; key <AB08> { [ comma, less ] };
    key <AB09> { [ period, greater ] }; key <AB10> { [ slash, question ] };
    key <SPCE> { [ space ] };
    key <LFSH> { [ Shift_L ] };   key <RTSH> { [ Shift_R ] };
    key <LCTL> { [ Control_L ] }; key <RCTL> { [ Control_R ] };
    key <LALT> { [ Alt_L ] };     key <RALT> { [ Alt_R ] };
    key <LWIN> { [ Super_L ] };   key <RWIN> { [ Super_R ] };
    key <COMP> { [ Menu ] };      key <CAPS> { [ Caps_Lock ] };
    key <NMLK> { [ Num_Lock ] };  key <SCLK> { [ Scroll_Lock ] };
    key <FK01> { [ F1 ] };  key <FK02> { [ F2 ] };  key <FK03> { [ F3 ] };
    key <FK04> { [ F4 ] };  key <FK05> { [ F5 ] };  key <FK06> { [ F6 ] };
    key <FK07> { [ F7 ] };  key <FK08> { [ F8 ] };  key <FK09> { [ F9 ] };
    key <FK10> { [ F10 ] }; key <FK11> { [ F11 ] }; key <FK12> { [ F12 ] };
    key <PRSC> { [ Print ] };     key <PAUS> { [ Pause ] };
    key <INS>  { [ Insert ] };    key <DELE> { [ Delete ] };
    key <HOME> { [ Home ] };      key <END>  { [ End ] };
    key <PGUP> { [ Prior ] };     key <PGDN> { [ Next ] };
    key <UP>   { [ Up ] };        key <DOWN> { [ Down ] };
    key <LEFT> { [ Left ] };      key <RGHT> { [ Right ] };
    key <KPDV> { [ KP_Divide ] }; key <KPMU> { [ KP_Multiply ] };
    key <KPSU> { [ KP_Subtract ] }; key <KPAD> { [ KP_Add ] };
    key <KPEN> { [ KP_Enter ] };
    key <KP0>  { type="KEYPAD", [ KP_Insert, KP_0 ] };
    key <KP1>  { type="KEYPAD", [ KP_End, KP_1 ] };
    key <KP2>  { type="KEYPAD", [ KP_Down, KP_2 ] };
    key <KP3>  { type="KEYPAD", [ KP_Next, KP_3 ] };
    key <KP4>  { type="KEYPAD", [ KP_Left, KP_4 ] };
    key <KP5>  { type="KEYPAD", [ KP_Begin, KP_5 ] };
    key <KP6>  { type="KEYPAD", [ KP_Right, KP_6 ] };
    key <KP7>  { type="KEYPAD", [ KP_Home, KP_7 ] };
    key <KP8>  { type="KEYPAD", [ KP_Up, KP_8 ] };
    key <KP9>  { type="KEYPAD", [ KP_Prior, KP_9 ] };
    key <KPDL> { type="KEYPAD", [ KP_Delete, KP_Decimal ] };
    modifier_map Shift   { <LFSH>, <RTSH> };
    modifier_map Lock    { <CAPS> };
    modifier_map Control { <LCTL>, <RCTL> };
    modifier_map Mod1    { <LALT>, <RALT> };
    modifier_map Mod2    { <NMLK> };
    modifier_map Mod4    { <LWIN>, <RWIN> };
};
};
"#;

    fn send_keymap(kb: &WlKeyboard) {
        let bytes = MINIMAL_EVDEV_XKB_KEYMAP.as_bytes();
        // Use an anonymous memfd so no predictable path is created in /tmp.
        let raw_fd = unsafe { libc::memfd_create(c"seam-keymap".as_ptr(), libc::MFD_CLOEXEC) };
        if raw_fd < 0 {
            tracing::warn!(
                "memfd_create for keymap failed: {}",
                std::io::Error::last_os_error()
            );
            return;
        }
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let mut file = std::fs::File::from(owned);
        if file.write_all(bytes).is_ok() && file.write_all(&[0]).is_ok() {
            let fd: BorrowedFd<'_> = file.as_fd();
            kb.keymap(KeymapFormat::XkbV1, fd, (bytes.len() + 1) as u32);
        }
    }

    // ---- Wayland GlobalDispatch & Dispatch implementations ----

    impl GlobalDispatch<WlCompositor, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<WlCompositor>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<WlCompositor, ()> for CompositorState {
        fn request(
            state: &mut Self,
            client: &Client,
            _resource: &WlCompositor,
            request: wl_compositor::Request,
            _data: &(),
            dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                wl_compositor::Request::CreateSurface { id } => {
                    let surf = data_init.init(id, ());
                    let sid = surf.id();
                    state.outputs.retain(|o| o.is_alive());
                    for output in &state.outputs {
                        if output.client().as_ref().map(|c| c.id()) == Some(client.id()) {
                            surf.enter(output);
                        }
                    }
                    if surf.version() >= 6 {
                        surf.preferred_buffer_scale(state.output_scale.max(1));
                    }
                    state.surfaces.insert(
                        sid.clone(),
                        SurfaceState {
                            resource: surf,
                            pending_buffer: None,
                            current_buffer: None,
                            pending_damage: false,
                            pending_unpaired_frame: None,
                            frame_callbacks: Vec::new(),
                            buffer_scale: 1,
                            pending_viewport_dst: None,
                            viewport_dst: None,
                            win_id: None,
                        },
                    );
                    if Some(client.id()) == state.xwayland_client_id {
                        if let Some(xid) = state.pending_xwl_pairs.remove(&sid.protocol_id()) {
                            state.pair_xwayland_surface(xid, sid, dhandle);
                        }
                    }
                }
                wl_compositor::Request::CreateRegion { id } => {
                    data_init.init(id, ());
                }
                _ => {}
            }
        }
    }

    impl Dispatch<WlRegion, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlRegion,
            _request: wl_region::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl GlobalDispatch<WlSubcompositor, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<WlSubcompositor>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<WlSubcompositor, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlSubcompositor,
            request: wl_subcompositor::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            if let wl_subcompositor::Request::GetSubsurface { id, .. } = request {
                data_init.init(id, ());
            }
        }
    }

    impl Dispatch<WlSubsurface, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlSubsurface,
            _request: wl_subsurface::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl GlobalDispatch<WlDataDeviceManager, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<WlDataDeviceManager>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<WlDataDeviceManager, ()> for CompositorState {
        fn request(
            state: &mut Self,
            client: &Client,
            _resource: &WlDataDeviceManager,
            request: wl_data_device_manager::Request,
            _data: &(),
            dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                wl_data_device_manager::Request::CreateDataSource { id } => {
                    let src = data_init.init(id, ());
                    state.data_sources.insert(
                        src.id(),
                        DataSourceState {
                            resource: src,
                            mime_types: Vec::new(),
                        },
                    );
                }
                wl_data_device_manager::Request::GetDataDevice { id, .. } => {
                    let dd = data_init.init(id, ());
                    state.data_devices.insert(dd.id(), dd);
                    // If this client already owns the focused window and we hold a clipboard
                    // payload, immediately offer it so paste works right after startup.
                    let is_focused_client = state
                        .focused_win
                        .and_then(|wid| state.surface_for_win(wid))
                        .and_then(|s| s.client())
                        .as_ref()
                        == Some(client);
                    if is_focused_client {
                        state.send_selection_to_client(client, dhandle);
                    }
                }
                _ => {}
            }
        }
    }

    impl Dispatch<WlDataDevice, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &WlDataDevice,
            request: wl_data_device::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                wl_data_device::Request::SetSelection { source, .. } => {
                    let Some(src) = source else {
                        state.set_shared_clipboard(None);
                        return;
                    };
                    let mimes = state
                        .data_sources
                        .get(&src.id())
                        .map(|ds| ds.mime_types.clone())
                        .unwrap_or_default();
                    let Some((kind, mime)) = choose_selection_mime(&mimes) else {
                        return;
                    };
                    let mut fds = [0i32; 2];
                    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
                        tracing::warn!("wayland clipboard pipe2 failed");
                        return;
                    }
                    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
                    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
                    src.send(mime.clone(), write_fd.as_fd());
                    drop(write_fd);

                    let expected_gen = state
                        .shared
                        .lock()
                        .map(|mut g| g.bump_clipboard_gen())
                        .unwrap_or(0);
                    let shared = state.shared.clone();
                    let transfer_id = state.next_transfer_id();
                    let is_png = kind == "image/png";
                    let _ = thread::Builder::new()
                        .name("seam-wl-clip-rx".into())
                        .spawn(move || {
                            let mut buf = Vec::new();
                            let raw_fd = read_fd.as_raw_fd();
                            let mut file = std::fs::File::from(read_fd);
                            let mut tmp = [0u8; 8192];
                            let deadline = Instant::now() + Duration::from_secs(3);
                            let mut oversized = false;
                            loop {
                                let rem = deadline.saturating_duration_since(Instant::now());
                                if rem.is_zero() {
                                    break;
                                }
                                let mut pfd = libc::pollfd {
                                    fd: raw_fd,
                                    events: libc::POLLIN,
                                    revents: 0,
                                };
                                let rc = unsafe {
                                    libc::poll(&mut pfd, 1, rem.as_millis().min(3000) as i32)
                                };
                                if rc <= 0 {
                                    break;
                                }
                                match file.read(&mut tmp) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        if buf.len().saturating_add(n) > MAX_BULK_BYTES {
                                            oversized = true;
                                            break;
                                        }
                                        buf.extend_from_slice(&tmp[..n]);
                                    }
                                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                            if oversized {
                                tracing::warn!(
                                    "wayland clipboard payload exceeded MAX_BULK_BYTES ({MAX_BULK_BYTES}); dropping"
                                );
                                return;
                            }
                            if buf.is_empty() {
                                return;
                            }
                            if is_png {
                                tracing::info!(
                                    "wayland clipboard image copied from app ({} bytes)",
                                    buf.len()
                                );
                                let chunks = split_bulk_s2c(
                                    transfer_id,
                                    BulkKind::ClipboardImagePng,
                                    "clipboard.png",
                                    &buf,
                                );
                                let payload = Arc::new(ClipboardPayload::from_png(buf));
                                if let Ok(mut guard) = shared.lock() {
                                    if guard.commit_clipboard_if_current(expected_gen, payload) {
                                        guard.set_outbound_bulk(chunks);
                                    }
                                }
                            } else {
                                let text = String::from_utf8_lossy(&buf).into_owned();
                                tracing::info!(
                                    "wayland clipboard text copied from app ({} chars)",
                                    text.chars().count()
                                );
                                let payload = Arc::new(ClipboardPayload::from_text(text.clone()));
                                if let Ok(mut guard) = shared.lock() {
                                    if guard.commit_clipboard_if_current(expected_gen, payload) {
                                        guard.push_outbound_event(S2C::ClipboardUpdate { text });
                                    }
                                }
                            }
                        });
                }
                wl_data_device::Request::Release => {
                    state.data_devices.remove(&resource.id());
                }
                _ => {}
            }
        }

        fn destroyed(
            state: &mut Self,
            _client: ClientId,
            resource: &WlDataDevice,
            _data: &(),
        ) {
            state.data_devices.remove(&resource.id());
        }
    }

    impl Dispatch<WlDataSource, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &WlDataSource,
            request: wl_data_source::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                wl_data_source::Request::Offer { mime_type } => {
                    if let Some(ds) = state.data_sources.get_mut(&resource.id()) {
                        if !ds.mime_types.contains(&mime_type) {
                            ds.mime_types.push(mime_type);
                        }
                    }
                }
                wl_data_source::Request::Destroy => {
                    state.data_sources.remove(&resource.id());
                }
                _ => {}
            }
        }

        fn destroyed(
            state: &mut Self,
            _client: ClientId,
            resource: &WlDataSource,
            _data: &(),
        ) {
            state.data_sources.remove(&resource.id());
        }
    }

    impl Dispatch<WlDataOffer, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &WlDataOffer,
            request: wl_data_offer::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                wl_data_offer::Request::Receive { mime_type, fd } => {
                    let payload = state
                        .data_offers
                        .get(&resource.id())
                        .map(|o| o.payload.clone());
                    let Some(payload) = payload else {
                        drop(fd);
                        return;
                    };
                    if payload.data_for_mime(&mime_type).is_none() {
                        drop(fd);
                        return;
                    }
                    let _ = thread::Builder::new()
                        .name("seam-wl-clip-tx".into())
                        .spawn(move || {
                            let mut file = std::fs::File::from(fd);
                            if let Some(bytes) = payload.data_for_mime(&mime_type) {
                                let _ = file.write_all(bytes);
                            }
                        });
                }
                wl_data_offer::Request::Destroy => {
                    state.data_offers.remove(&resource.id());
                }
                _ => {}
            }
        }

        fn destroyed(
            state: &mut Self,
            _client: ClientId,
            resource: &WlDataOffer,
            _data: &(),
        ) {
            state.data_offers.remove(&resource.id());
        }
    }

    impl GlobalDispatch<ZwpTextInputManagerV3, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<ZwpTextInputManagerV3>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<ZwpTextInputManagerV3, ()> for CompositorState {
        fn request(
            state: &mut Self,
            client: &Client,
            _resource: &ZwpTextInputManagerV3,
            request: zwp_text_input_manager_v3::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            if let zwp_text_input_manager_v3::Request::GetTextInput { id, .. } = request {
                let ti = data_init.init(id, ());
                tracing::info!(
                    "wayland client registered zwp_text_input_v3 (focused_win={:?})",
                    state.focused_win
                );
                let mut entered_surface = None;
                if let Some(wid) = state.focused_win {
                    if let Some(surf) = state.surface_for_win(wid) {
                        if surf.client().as_ref() == Some(client) {
                            ti.enter(&surf);
                            entered_surface = Some(surf.id());
                        }
                    }
                }
                state.text_inputs.insert(
                    ti.id(),
                    TextInputState {
                        resource: ti,
                        entered_surface,
                        enabled: false,
                        pending_enabled: None,
                        cursor_rect: Rect {
                            x: 0,
                            y: 0,
                            w: 1,
                            h: 16,
                        },
                        pending_cursor_rect: None,
                        serial: 0,
                    },
                );
            }
        }
    }

    impl Dispatch<ZwpTextInputV3, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &ZwpTextInputV3,
            request: zwp_text_input_v3::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            let tid = resource.id();
            match request {
                zwp_text_input_v3::Request::Enable => {
                    if let Some(ti) = state.text_inputs.get_mut(&tid) {
                        ti.pending_enabled = Some(true);
                    }
                }
                zwp_text_input_v3::Request::Disable => {
                    if let Some(ti) = state.text_inputs.get_mut(&tid) {
                        ti.pending_enabled = Some(false);
                    }
                }
                zwp_text_input_v3::Request::SetCursorRectangle {
                    x,
                    y,
                    width,
                    height,
                } => {
                    if let Some(ti) = state.text_inputs.get_mut(&tid) {
                        ti.pending_cursor_rect = Some(Rect {
                            x,
                            y,
                            w: width.clamp(0, u16::MAX as i32) as u16,
                            h: height.clamp(0, u16::MAX as i32) as u16,
                        });
                    }
                }
                zwp_text_input_v3::Request::Commit => {
                    let focused_win = state.focused_win.unwrap_or(0);
                    let focused_surf_id = state
                        .focused_win
                        .and_then(|wid| state.surface_for_win(wid))
                        .map(|s| s.id());
                    let emit = if let Some(ti) = state.text_inputs.get_mut(&tid) {
                        ti.serial = ti.serial.wrapping_add(1);
                        if ti.entered_surface.is_none() || ti.entered_surface != focused_surf_id {
                            ti.pending_enabled = None;
                            ti.pending_cursor_rect = None;
                            None
                        } else {
                            let mut changed = false;
                            if let Some(en) = ti.pending_enabled.take() {
                                if ti.enabled != en {
                                    ti.enabled = en;
                                    changed = true;
                                }
                            }
                            if let Some(rect) = ti.pending_cursor_rect.take() {
                                if ti.cursor_rect != rect {
                                    ti.cursor_rect = rect;
                                    changed = true;
                                }
                            }
                            if changed && focused_win != 0 {
                                Some(S2C::ImeState {
                                    win_id: focused_win,
                                    enabled: ti.enabled,
                                    cursor_rect: ti.cursor_rect,
                                })
                            } else {
                                None
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(ev) = emit {
                        state.push_outbound(ev);
                    }
                }
                zwp_text_input_v3::Request::Destroy => {
                    state.text_inputs.remove(&tid);
                }
                _ => {}
            }
        }

        fn destroyed(
            state: &mut Self,
            _client: ClientId,
            resource: &ZwpTextInputV3,
            _data: &(),
        ) {
            state.text_inputs.remove(&resource.id());
        }
    }

    impl Dispatch<WlCallback, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlCallback,
            _request: wl_callback::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl Dispatch<WlSurface, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &WlSurface,
            request: wl_surface::Request,
            _data: &(),
            dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            let sid = resource.id();
            match request {
                wl_surface::Request::Attach { buffer, .. } => {
                    if let Some(s) = state.surfaces.get_mut(&sid) {
                        s.pending_buffer = Some(buffer);
                    }
                }
                wl_surface::Request::Damage { .. } | wl_surface::Request::DamageBuffer { .. } => {
                    if let Some(s) = state.surfaces.get_mut(&sid) {
                        s.pending_damage = true;
                    }
                }
                wl_surface::Request::Frame { callback } => {
                    let cb = data_init.init(callback, ());
                    if let Some(s) = state.surfaces.get_mut(&sid) {
                        s.frame_callbacks.push(cb);
                    }
                }
                wl_surface::Request::SetBufferScale { scale } => {
                    if let Some(s) = state.surfaces.get_mut(&sid) {
                        s.buffer_scale = scale.max(1);
                    }
                }
                wl_surface::Request::Commit => {
                    state.commit_surface(&sid, dhandle);
                }
                wl_surface::Request::Destroy => {
                    if let Some(s) = state.surfaces.remove(&sid) {
                        if let Some(wid) = s.win_id {
                            if let Some(&xid) = state.win_to_xid.get(&wid) {
                                if let Some(xw) = state.xwayland_windows.get_mut(&xid) {
                                    if xw.surface_id.as_ref() == Some(&sid) {
                                        xw.surface_id = None;
                                    }
                                }
                            }
                            state.remove_window(wid);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    impl GlobalDispatch<WlShm, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<WlShm>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            let shm = data_init.init(resource, ());
            shm.format(ShmFormat::Argb8888);
            shm.format(ShmFormat::Xrgb8888);
        }
    }

    impl Dispatch<WlShm, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            resource: &WlShm,
            request: wl_shm::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            if let wl_shm::Request::CreatePool { id, fd, size } = request {
                if size <= 0 {
                    resource.post_error(wl_shm::Error::InvalidStride, "shm pool size must be positive");
                    data_init.init(id, ShmPoolData { inner: None });
                    return;
                }
                match ShmPoolInner::new(fd, size as usize) {
                    Ok(inner) => {
                        data_init.init(
                            id,
                            ShmPoolData {
                                inner: Some(Arc::new(Mutex::new(inner))),
                            },
                        );
                    }
                    Err(e) => {
                        tracing::warn!("wl_shm::create_pool failed: {e}");
                        resource.post_error(wl_shm::Error::InvalidFd, e);
                        data_init.init(id, ShmPoolData { inner: None });
                    }
                }
            }
        }
    }

    impl Dispatch<WlShmPool, ShmPoolData> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &WlShmPool,
            request: wl_shm_pool::Request,
            data: &ShmPoolData,
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                wl_shm_pool::Request::CreateBuffer {
                    id,
                    offset,
                    width,
                    height,
                    stride,
                    format,
                } => {
                    let buf = data_init.init(id, ());
                    let fmt = match format {
                        WEnum::Value(f @ (ShmFormat::Argb8888 | ShmFormat::Xrgb8888)) => f,
                        _ => {
                            resource.post_error(
                                wl_shm::Error::InvalidFormat,
                                "only ARGB8888 and XRGB8888 are supported",
                            );
                            return;
                        }
                    };
                    if offset >= 0 && width > 0 && height > 0 && stride > 0 {
                        state.buffers.insert(
                            buf.id(),
                            BufferData::Shm(ShmBufferData {
                                resource: buf,
                                pool: data.clone(),
                                offset: offset as usize,
                                width: width as u32,
                                height: height as u32,
                                stride: stride as usize,
                                format: fmt,
                            }),
                        );
                    } else {
                        resource.post_error(
                            wl_shm::Error::InvalidStride,
                            "invalid buffer dimensions or offset",
                        );
                    }
                }
                wl_shm_pool::Request::Resize { size } => {
                    if size > 0 {
                        if let Some(pool) = data.inner.as_ref() {
                            if let Ok(mut inner) = pool.lock() {
                                if let Err(e) = inner.resize(size as usize) {
                                    tracing::warn!("{e}");
                                }
                            }
                        }
                    }
                }
                wl_shm_pool::Request::Destroy => {}
                _ => {}
            }
        }
    }

    impl Dispatch<WlBuffer, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &WlBuffer,
            request: wl_buffer::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            if let wl_buffer::Request::Destroy = request {
                state.buffers.remove(&resource.id());
            }
        }

        fn destroyed(
            state: &mut Self,
            _client: ClientId,
            resource: &WlBuffer,
            _data: &(),
        ) {
            state.buffers.remove(&resource.id());
        }
    }

    impl GlobalDispatch<ZwpLinuxDmabufV1, ()> for CompositorState {
        fn bind(
            state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<ZwpLinuxDmabufV1>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            let dmabuf = data_init.init(resource, ());
            // Per linux-dmabuf-v1 spec, v1-v3 clients receive format/modifier events on bind;
            // v4+ clients query formats via get_default_feedback / get_surface_feedback.
            if dmabuf.version() < 4 {
                for &fmt in &SUPPORTED_DRM_FORMATS {
                    dmabuf.format(fmt);
                }
                if dmabuf.version() >= 3 {
                    for &(fmt, modifier) in &state.dmabuf.advertised_pairs {
                        dmabuf.modifier(
                            fmt,
                            (modifier >> 32) as u32,
                            (modifier & 0xffff_ffff) as u32,
                        );
                    }
                }
            }
        }
    }

    impl Dispatch<ZwpLinuxDmabufV1, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            _resource: &ZwpLinuxDmabufV1,
            request: zwp_linux_dmabuf_v1::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                zwp_linux_dmabuf_v1::Request::CreateParams { params_id } => {
                    let params = data_init.init(params_id, ());
                    state.dmabuf_params.insert(
                        params.id(),
                        DmabufParamsState {
                            planes: Vec::new(),
                            used: false,
                        },
                    );
                }
                zwp_linux_dmabuf_v1::Request::GetDefaultFeedback { id } => {
                    let fb = data_init.init(id, ());
                    state.send_dmabuf_feedback(&fb);
                }
                zwp_linux_dmabuf_v1::Request::GetSurfaceFeedback { id, .. } => {
                    let fb = data_init.init(id, ());
                    state.send_dmabuf_feedback(&fb);
                }
                zwp_linux_dmabuf_v1::Request::Destroy => {}
                _ => {}
            }
        }
    }

    impl Dispatch<ZwpLinuxBufferParamsV1, ()> for CompositorState {
        fn request(
            state: &mut Self,
            client: &Client,
            resource: &ZwpLinuxBufferParamsV1,
            request: zwp_linux_buffer_params_v1::Request,
            _data: &(),
            dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            let pid = resource.id();
            match request {
                zwp_linux_buffer_params_v1::Request::Add {
                    fd,
                    plane_idx,
                    offset,
                    stride,
                    modifier_hi,
                    modifier_lo,
                } => {
                    let Some(entry) = state.dmabuf_params.get_mut(&pid) else {
                        return;
                    };
                    if entry.used {
                        resource.post_error(
                            DmabufParamsError::AlreadyUsed,
                            "zwp_linux_buffer_params_v1 already used",
                        );
                        return;
                    }
                    if (plane_idx as usize) >= MAX_DMABUF_PLANES {
                        resource.post_error(
                            DmabufParamsError::PlaneIdx,
                            "dmabuf plane_idx out of bounds",
                        );
                        return;
                    }
                    if entry.planes.iter().any(|p| p.plane_idx == plane_idx) {
                        resource.post_error(
                            DmabufParamsError::PlaneSet,
                            "dmabuf plane_idx already set",
                        );
                        return;
                    }
                    let modifier = ((modifier_hi as u64) << 32) | (modifier_lo as u64);
                    entry.planes.push(DmabufPlane {
                        fd,
                        plane_idx,
                        offset,
                        stride,
                        modifier,
                    });
                }
                zwp_linux_buffer_params_v1::Request::Create {
                    width,
                    height,
                    format,
                    flags,
                } => {
                    match state.finalize_dmabuf_params(&pid, resource, width, height, format, flags)
                    {
                        Ok(dmabuf_buf) => {
                            match client.create_resource::<WlBuffer, (), CompositorState>(
                                dhandle,
                                1,
                                (),
                            ) {
                                Ok(buf) => {
                                    state.buffers.insert(
                                        buf.id(),
                                        BufferData::Dmabuf {
                                            resource: buf.clone(),
                                            data: Arc::new(dmabuf_buf),
                                        },
                                    );
                                    resource.created(&buf);
                                }
                                Err(e) => {
                                    tracing::warn!("dmabuf create wl_buffer failed: {e}");
                                    resource.failed();
                                }
                            }
                        }
                        Err(DmabufParamsFailure::SoftFail(_)) => {
                            resource.failed();
                        }
                        Err(DmabufParamsFailure::ProtocolError) => {}
                    }
                }
                zwp_linux_buffer_params_v1::Request::CreateImmed {
                    buffer_id,
                    width,
                    height,
                    format,
                    flags,
                } => {
                    let buf = data_init.init(buffer_id, ());
                    match state.finalize_dmabuf_params(&pid, resource, width, height, format, flags)
                    {
                        Ok(dmabuf_buf) => {
                            state.buffers.insert(
                                buf.id(),
                                BufferData::Dmabuf {
                                    resource: buf,
                                    data: Arc::new(dmabuf_buf),
                                },
                            );
                        }
                        Err(DmabufParamsFailure::SoftFail(msg)) => {
                            resource.post_error(DmabufParamsError::InvalidWlBuffer, msg);
                        }
                        Err(DmabufParamsFailure::ProtocolError) => {}
                    }
                }
                zwp_linux_buffer_params_v1::Request::Destroy => {
                    state.dmabuf_params.remove(&pid);
                }
                _ => {}
            }
        }

        fn destroyed(
            state: &mut Self,
            _client: ClientId,
            resource: &ZwpLinuxBufferParamsV1,
            _data: &(),
        ) {
            state.dmabuf_params.remove(&resource.id());
        }
    }

    impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &ZwpLinuxDmabufFeedbackV1,
            _request: zwp_linux_dmabuf_feedback_v1::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl GlobalDispatch<WlOutput, ()> for CompositorState {
        fn bind(
            state: &mut Self,
            _handle: &DisplayHandle,
            client: &Client,
            resource: New<WlOutput>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            let output = data_init.init(resource, ());
            let scale = state.output_scale.max(1);
            output.geometry(
                0,
                0,
                508,
                286,
                Subpixel::Unknown,
                "seam".into(),
                "seam-virtual".into(),
                Transform::Normal,
            );
            output.mode(
                wl_output::Mode::Current | wl_output::Mode::Preferred,
                1920 * scale,
                1080 * scale,
                60_000,
            );
            if output.version() >= 2 {
                output.scale(scale);
                output.done();
            }
            for surf in state.surfaces.values() {
                if surf.resource.is_alive()
                    && surf.resource.client().as_ref().map(|c| c.id()) == Some(client.id())
                {
                    surf.resource.enter(&output);
                }
            }
            state.outputs.push(output);
        }
    }

    impl Dispatch<WlOutput, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlOutput,
            _request: wl_output::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl GlobalDispatch<WlSeat, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<WlSeat>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            let seat = data_init.init(resource, ());
            seat.capabilities(Capability::Pointer | Capability::Keyboard);
            if seat.version() >= 2 {
                seat.name("seam-seat".into());
            }
        }
    }

    impl Dispatch<WlSeat, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            _resource: &WlSeat,
            request: wl_seat::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                wl_seat::Request::GetPointer { id } => {
                    let p = data_init.init(id, ());
                    state.pointers.push(p);
                }
                wl_seat::Request::GetKeyboard { id } => {
                    let kb = data_init.init(id, ());
                    send_keymap(&kb);
                    if kb.version() >= 4 {
                        kb.repeat_info(25, 400);
                    }
                    state.keyboards.push(kb);
                }
                _ => {}
            }
        }
    }

    impl Dispatch<WlPointer, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlPointer,
            _request: wl_pointer::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl Dispatch<WlKeyboard, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WlKeyboard,
            _request: wl_keyboard::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl GlobalDispatch<XdgWmBase, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<XdgWmBase>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<XdgWmBase, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            _resource: &XdgWmBase,
            request: xdg_wm_base::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                xdg_wm_base::Request::CreatePositioner { id } => {
                    let pos = data_init.init(id, ());
                    state.positioners.insert(pos.id(), PositionerData::default());
                }
                xdg_wm_base::Request::GetXdgSurface { id, surface } => {
                    let xs = data_init.init(id, ());
                    let win_id = state.alloc_win_id();
                    let sid = surface.id();
                    if let Some(s) = state.surfaces.get_mut(&sid) {
                        s.win_id = Some(win_id);
                    }
                    let xid = xs.id();
                    state.xdg_surfaces.insert(
                        xid.clone(),
                        XdgSurfaceState {
                            win_id,
                            surface_id: sid,
                            resource: xs,
                            role: XdgRole::None,
                            pending_geometry: None,
                            geometry: None,
                            effective_geom_origin: (0, 0),
                        },
                    );
                    state.win_to_xdg.insert(win_id, xid);
                }
                _ => {}
            }
        }
    }

    impl Dispatch<XdgPositioner, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &XdgPositioner,
            request: xdg_positioner::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            let pid = resource.id();
            match request {
                xdg_positioner::Request::SetSize { width, height } => {
                    if let Some(p) = state.positioners.get_mut(&pid) {
                        p.width = width;
                        p.height = height;
                    }
                }
                xdg_positioner::Request::SetAnchorRect {
                    x,
                    y,
                    width,
                    height,
                } => {
                    if let Some(p) = state.positioners.get_mut(&pid) {
                        p.anchor_rect = (x, y, width, height);
                    }
                }
                xdg_positioner::Request::SetAnchor { anchor } => {
                    if let Some(p) = state.positioners.get_mut(&pid) {
                        if let WEnum::Value(a) = anchor {
                            p.anchor = Some(a);
                        }
                    }
                }
                xdg_positioner::Request::SetGravity { gravity } => {
                    if let Some(p) = state.positioners.get_mut(&pid) {
                        if let WEnum::Value(g) = gravity {
                            p.gravity = Some(g);
                        }
                    }
                }
                xdg_positioner::Request::SetOffset { x, y } => {
                    if let Some(p) = state.positioners.get_mut(&pid) {
                        p.offset = (x, y);
                    }
                }
                xdg_positioner::Request::Destroy => {
                    state.positioners.remove(&pid);
                }
                _ => {}
            }
        }

        fn destroyed(
            state: &mut Self,
            _client: ClientId,
            resource: &XdgPositioner,
            _data: &(),
        ) {
            state.positioners.remove(&resource.id());
        }
    }

    impl Dispatch<XdgSurface, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &XdgSurface,
            request: xdg_surface::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            let xid = resource.id();
            match request {
                xdg_surface::Request::GetToplevel { id } => {
                    let tl = data_init.init(id, ());
                    let tid = tl.id();
                    if let Some(xs) = state.xdg_surfaces.get_mut(&xid) {
                        xs.role = XdgRole::Toplevel {
                            resource: tl,
                            title: String::new(),
                            app_id: String::new(),
                            initial_configured: false,
                            last_w: 0,
                            last_h: 0,
                            maximized: false,
                            fullscreen: false,
                            decoration_mode: None,
                        };
                        state.toplevel_to_xdg.insert(tid, xid);
                    }
                }
                xdg_surface::Request::GetPopup {
                    id,
                    parent,
                    positioner,
                } => {
                    let popup = data_init.init(id, ());
                    let pop_id = popup.id();
                    let parent_win_id = parent
                        .as_ref()
                        .and_then(|p| state.xdg_surfaces.get(&p.id()))
                        .map(|p| p.win_id);
                    let (rx, ry, pw, ph) = state
                        .positioners
                        .get(&positioner.id())
                        .map(PositionerData::compute_geometry)
                        .unwrap_or((0, 0, 200, 150));
                    if let Some(xs) = state.xdg_surfaces.get_mut(&xid) {
                        xs.role = XdgRole::Popup {
                            resource: popup,
                            parent_win_id,
                            rel_x: rx,
                            rel_y: ry,
                            initial_configured: false,
                            last_w: pw.max(1).min(u16::MAX as i32) as u16,
                            last_h: ph.max(1).min(u16::MAX as i32) as u16,
                        };
                        state.popup_to_xdg.insert(pop_id, xid);
                    }
                }
                xdg_surface::Request::SetWindowGeometry {
                    x,
                    y,
                    width,
                    height,
                } => {
                    if let Some(xs) = state.xdg_surfaces.get_mut(&xid) {
                        if width > 0 && height > 0 {
                            xs.pending_geometry = Some((x, y, width, height));
                        }
                    }
                }
                xdg_surface::Request::Destroy => {
                    if let Some(xs) = state.xdg_surfaces.remove(&xid) {
                        state.win_to_xdg.remove(&xs.win_id);
                        state.dec_to_xdg.retain(|_, v| v != &xid);
                        state.remove_window(xs.win_id);
                    }
                }
                _ => {}
            }
        }
    }

    impl Dispatch<XdgToplevel, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &XdgToplevel,
            request: xdg_toplevel::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            let tid = resource.id();
            let Some(xid) = state.toplevel_to_xdg.get(&tid).cloned() else {
                return;
            };
            match request {
                xdg_toplevel::Request::SetTitle { title } => {
                    let mut win_id = None;
                    if let Some(xs) = state.xdg_surfaces.get_mut(&xid) {
                        win_id = Some(xs.win_id);
                        if let XdgRole::Toplevel { title: t, .. } = &mut xs.role {
                            *t = title.clone();
                        }
                    }
                    if let Some(wid) = win_id {
                        if let Ok(mut shared) = state.shared.lock() {
                            if let Some(snap) = shared.windows.get_mut(&wid) {
                                if snap.meta.title != title {
                                    snap.meta.title = title;
                                    snap.meta_seq = snap.meta_seq.wrapping_add(1);
                                }
                            }
                        }
                    }
                }
                xdg_toplevel::Request::SetAppId { app_id } => {
                    let wid = if let Some(xs) = state.xdg_surfaces.get_mut(&xid) {
                        if let XdgRole::Toplevel { app_id: a, .. } = &mut xs.role {
                            *a = app_id.clone();
                        }
                        Some(xs.win_id)
                    } else {
                        None
                    };
                    if let Some(wid) = wid {
                        if let Some((iw, ih, rgba)) = state.resolve_cached_app_icon(&app_id) {
                            if let Ok(mut shared) = state.shared.lock() {
                                shared.set_window_icon(wid, iw, ih, rgba);
                            }
                        }
                    }
                }
                xdg_toplevel::Request::SetMinimized => {
                    if let Some(wid) = state.xdg_surfaces.get(&xid).map(|xs| xs.win_id) {
                        if let Ok(mut shared) = state.shared.lock() {
                            shared.push_window_state(wid, WindowStateAction::SetMinimized(true));
                        }
                    }
                }
                xdg_toplevel::Request::SetMaximized => {
                    let wid = state.xdg_surfaces.get_mut(&xid).map(|xs| {
                        if let XdgRole::Toplevel { maximized, .. } = &mut xs.role {
                            *maximized = true;
                        }
                        xs.win_id
                    });
                    if let Some(wid) = wid {
                        state.reconfigure_xdg_toplevel(&xid);
                        if let Ok(mut shared) = state.shared.lock() {
                            shared.push_window_state(
                                wid,
                                WindowStateAction::SetMaximized(Some(true)),
                            );
                        }
                    }
                }
                xdg_toplevel::Request::UnsetMaximized => {
                    let wid = state.xdg_surfaces.get_mut(&xid).map(|xs| {
                        if let XdgRole::Toplevel { maximized, .. } = &mut xs.role {
                            *maximized = false;
                        }
                        xs.win_id
                    });
                    if let Some(wid) = wid {
                        state.reconfigure_xdg_toplevel(&xid);
                        if let Ok(mut shared) = state.shared.lock() {
                            shared.push_window_state(
                                wid,
                                WindowStateAction::SetMaximized(Some(false)),
                            );
                        }
                    }
                }
                xdg_toplevel::Request::SetFullscreen { .. } => {
                    let wid = state.xdg_surfaces.get_mut(&xid).map(|xs| {
                        if let XdgRole::Toplevel { fullscreen, .. } = &mut xs.role {
                            *fullscreen = true;
                        }
                        xs.win_id
                    });
                    if let Some(wid) = wid {
                        state.reconfigure_xdg_toplevel(&xid);
                        if let Ok(mut shared) = state.shared.lock() {
                            shared.push_window_state(
                                wid,
                                WindowStateAction::SetFullscreen(Some(true)),
                            );
                        }
                    }
                }
                xdg_toplevel::Request::UnsetFullscreen => {
                    let wid = state.xdg_surfaces.get_mut(&xid).map(|xs| {
                        if let XdgRole::Toplevel { fullscreen, .. } = &mut xs.role {
                            *fullscreen = false;
                        }
                        xs.win_id
                    });
                    if let Some(wid) = wid {
                        state.reconfigure_xdg_toplevel(&xid);
                        if let Ok(mut shared) = state.shared.lock() {
                            shared.push_window_state(
                                wid,
                                WindowStateAction::SetFullscreen(Some(false)),
                            );
                        }
                    }
                }
                xdg_toplevel::Request::Move { .. } => {
                    if let Some(wid) = state.xdg_surfaces.get(&xid).map(|xs| xs.win_id) {
                        if state.pointer_win == Some(wid) {
                            state.leave_pointer_focus();
                        }
                        state.push_outbound(S2C::WindowStartMove { win_id: wid });
                    }
                }
                xdg_toplevel::Request::Resize { edges, .. } => {
                    if let (Some(wid), WEnum::Value(edge)) = (
                        state.xdg_surfaces.get(&xid).map(|xs| xs.win_id),
                        edges,
                    ) {
                        if let Some(direction) = xdg_resize_edge_to_ewmh(edge) {
                            if state.pointer_win == Some(wid) {
                                state.leave_pointer_focus();
                            }
                            state.push_outbound(S2C::WindowStartResize {
                                win_id: wid,
                                direction,
                            });
                        }
                    }
                }
                xdg_toplevel::Request::Destroy => {
                    state.toplevel_to_xdg.remove(&tid);
                    if let Some(xs) = state.xdg_surfaces.get_mut(&xid) {
                        let wid = xs.win_id;
                        xs.role = XdgRole::None;
                        state.remove_window(wid);
                    }
                }
                _ => {}
            }
        }
    }

    impl Dispatch<XdgPopup, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &XdgPopup,
            request: xdg_popup::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            if let xdg_popup::Request::Destroy = request {
                let pid = resource.id();
                if let Some(xid) = state.popup_to_xdg.remove(&pid) {
                    if let Some(xs) = state.xdg_surfaces.get_mut(&xid) {
                        let wid = xs.win_id;
                        xs.role = XdgRole::None;
                        state.remove_window(wid);
                    }
                }
            }
        }
    }

    impl GlobalDispatch<ZxdgDecorationManagerV1, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<ZxdgDecorationManagerV1>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<ZxdgDecorationManagerV1, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            _resource: &ZxdgDecorationManagerV1,
            request: zxdg_decoration_manager_v1::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            if let zxdg_decoration_manager_v1::Request::GetToplevelDecoration { id, toplevel } =
                request
            {
                let dec = data_init.init(id, ());
                let xdg_id = state.toplevel_to_xdg.get(&toplevel.id()).cloned();
                if let Some(ref xid) = xdg_id {
                    state.dec_to_xdg.insert(dec.id(), xid.clone());
                }
                state.configure_toplevel_decoration(&dec, xdg_id.as_ref(), None);
            }
        }
    }

    impl Dispatch<ZxdgToplevelDecorationV1, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &ZxdgToplevelDecorationV1,
            request: zxdg_toplevel_decoration_v1::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                zxdg_toplevel_decoration_v1::Request::SetMode { mode } => {
                    let xdg_id = state.dec_to_xdg.get(&resource.id()).cloned();
                    let requested = match mode {
                        WEnum::Value(m) => Some(m),
                        _ => None,
                    };
                    state.configure_toplevel_decoration(resource, xdg_id.as_ref(), requested);
                }
                zxdg_toplevel_decoration_v1::Request::UnsetMode => {
                    let xdg_id = state.dec_to_xdg.get(&resource.id()).cloned();
                    state.configure_toplevel_decoration(resource, xdg_id.as_ref(), None);
                }
                zxdg_toplevel_decoration_v1::Request::Destroy => {
                    if let Some(xid) = state.dec_to_xdg.remove(&resource.id()) {
                        if let Some(xs) = state.xdg_surfaces.get_mut(&xid) {
                            if let XdgRole::Toplevel {
                                decoration_mode, ..
                            } = &mut xs.role
                            {
                                *decoration_mode = None;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        fn destroyed(
            state: &mut Self,
            _client: ClientId,
            resource: &ZxdgToplevelDecorationV1,
            _data: &(),
        ) {
            if let Some(xid) = state.dec_to_xdg.remove(&resource.id()) {
                if let Some(xs) = state.xdg_surfaces.get_mut(&xid) {
                    if let XdgRole::Toplevel {
                        decoration_mode, ..
                    } = &mut xs.role
                    {
                        *decoration_mode = None;
                    }
                }
            }
        }
    }

    impl GlobalDispatch<WpViewporter, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<WpViewporter>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<WpViewporter, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            _resource: &WpViewporter,
            request: wp_viewporter::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            if let wp_viewporter::Request::GetViewport { id, surface } = request {
                let vp = data_init.init(id, ());
                state.viewports.insert(vp.id(), surface.id());
            }
        }
    }

    impl Dispatch<WpViewport, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &WpViewport,
            request: wp_viewport::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                wp_viewport::Request::SetDestination { width, height } => {
                    if let Some(sid) = state.viewports.get(&resource.id()).cloned() {
                        if let Some(surf) = state.surfaces.get_mut(&sid) {
                            if width == -1 && height == -1 {
                                surf.pending_viewport_dst = Some(None);
                            } else if width > 0 && height > 0 {
                                surf.pending_viewport_dst = Some(Some((width, height)));
                            }
                        }
                    }
                }
                wp_viewport::Request::Destroy => {
                    if let Some(sid) = state.viewports.remove(&resource.id()) {
                        if let Some(surf) = state.surfaces.get_mut(&sid) {
                            surf.pending_viewport_dst = Some(None);
                        }
                    }
                }
                _ => {}
            }
        }

        fn destroyed(
            state: &mut Self,
            _client: ClientId,
            resource: &WpViewport,
            _data: &(),
        ) {
            state.viewports.remove(&resource.id());
        }
    }

    impl GlobalDispatch<WpFractionalScaleManagerV1, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<WpFractionalScaleManagerV1>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<WpFractionalScaleManagerV1, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            _resource: &WpFractionalScaleManagerV1,
            request: wp_fractional_scale_manager_v1::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            if let wp_fractional_scale_manager_v1::Request::GetFractionalScale { id, .. } = request
            {
                let fs = data_init.init(id, ());
                fs.preferred_scale(fractional_scale_to_v120(state.output_scale_f32));
                state.fractional_scales.retain(|o| o.is_alive());
                state.fractional_scales.push(fs);
            }
        }
    }

    impl Dispatch<WpFractionalScaleV1, ()> for CompositorState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &WpFractionalScaleV1,
            request: wp_fractional_scale_v1::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            if let wp_fractional_scale_v1::Request::Destroy = request {
                state.fractional_scales.retain(|fs| fs.id() != resource.id());
            }
        }

        fn destroyed(
            state: &mut Self,
            _client: ClientId,
            resource: &WpFractionalScaleV1,
            _data: &(),
        ) {
            state.fractional_scales.retain(|fs| fs.id() != resource.id());
        }
    }

    impl GlobalDispatch<WpCursorShapeManagerV1, ()> for CompositorState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<WpCursorShapeManagerV1>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<WpCursorShapeManagerV1, ()> for CompositorState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _resource: &WpCursorShapeManagerV1,
            request: wp_cursor_shape_manager_v1::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                wp_cursor_shape_manager_v1::Request::GetPointer {
                    cursor_shape_device,
                    ..
                }
                | wp_cursor_shape_manager_v1::Request::GetTabletToolV2 {
                    cursor_shape_device,
                    ..
                } => {
                    data_init.init(cursor_shape_device, ());
                }
                _ => {}
            }
        }
    }

    impl Dispatch<WpCursorShapeDeviceV1, ()> for CompositorState {
        fn request(
            state: &mut Self,
            client: &Client,
            _resource: &WpCursorShapeDeviceV1,
            request: wp_cursor_shape_device_v1::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            if let wp_cursor_shape_device_v1::Request::SetShape { shape, .. } = request {
                let Some(win_id) = state.pointer_win else {
                    return;
                };
                let belongs = state
                    .surface_for_win(win_id)
                    .and_then(|s| s.client())
                    .map(|c| c.id() == client.id())
                    .unwrap_or(false);
                if belongs {
                    if let WEnum::Value(s) = shape {
                        state.push_outbound(S2C::CursorShape {
                            win_id,
                            shape: wp_cursor_shape_to_proto(s),
                        });
                    }
                }
            }
        }
    }

    fn ensure_xdg_runtime_dir() -> std::io::Result<String> {
        if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
            if !dir.is_empty() {
                let _ = std::fs::create_dir_all(&dir);
                return Ok(dir);
            }
        }
        let fallback = format!("/tmp/seam-xdg-runtime-{}", unsafe { libc::getuid() });
        std::fs::create_dir_all(&fallback)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o700));
        }
        // SAFETY: called during single-threaded startup before spawning compositor.
        unsafe {
            std::env::set_var("XDG_RUNTIME_DIR", &fallback);
        }
        Ok(fallback)
    }

    /// Starts the persistent rootless Wayland compositor on `$XDG_RUNTIME_DIR/<socket>`.
    pub fn spawn_wayland_compositor(
        socket: Option<String>,
        xwayland: bool,
        stop: Arc<AtomicBool>,
    ) -> std::io::Result<(WaylandCompositorHandle, JoinHandle<()>)> {
        let runtime_dir = ensure_xdg_runtime_dir()?;
        let listener = match socket {
            Some(name) if !name.is_empty() => ListeningSocket::bind(&name).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    format!("bind Wayland socket {name:?}: {e}"),
                )
            })?,
            _ => ListeningSocket::bind_auto("seam", 0..32).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::Other,
                    format!("bind auto Wayland socket: {e}"),
                )
            })?,
        };
        let socket_name = listener
            .socket_name()
            .and_then(|s| s.to_str().map(String::from))
            .unwrap_or_else(|| "seam-0".into());

        let shared = Arc::new(Mutex::new(SharedState::default()));
        let (input_tx, input_rx) = mpsc::channel::<C2S>();

        let xwl_bridge = if xwayland {
            Some(spawn_xwayland_bridge(socket_name.clone(), stop.clone())?)
        } else {
            None
        };
        let xwayland_display = xwl_bridge
            .as_ref()
            .map(|b| b.display_name.clone())
            .unwrap_or_else(|| Arc::new(Mutex::new(None)));

        tracing::info!(
            "seam-wayland rootless compositor listening on WAYLAND_DISPLAY={socket_name} xwayland={xwayland} (XDG_RUNTIME_DIR={runtime_dir})"
        );

        let shared_w = shared.clone();
        let sock_log = socket_name.clone();
        let join = thread::Builder::new()
            .name("seam-wayland".into())
            .spawn(move || {
                let mut display: Display<CompositorState> = match Display::new() {
                    Ok(d) => d,
                    Err(e) => {
                        tracing::error!("Wayland Display::new failed: {e}");
                        return;
                    }
                };
                let client_disconnected = Arc::new(AtomicBool::new(false));
                let mut state = CompositorState::new(shared_w);

                let mut dh = display.handle();
                dh.create_global::<CompositorState, WlCompositor, _>(6, ());
                dh.create_global::<CompositorState, WlSubcompositor, _>(1, ());
                dh.create_global::<CompositorState, WlShm, _>(1, ());
                if let Some(dmabuf_version) = state.dmabuf.advertised_version() {
                    dh.create_global::<CompositorState, ZwpLinuxDmabufV1, _>(dmabuf_version, ());
                }
                dh.create_global::<CompositorState, WlOutput, _>(3, ());
                dh.create_global::<CompositorState, WlSeat, _>(8, ());
                dh.create_global::<CompositorState, WlDataDeviceManager, _>(3, ());
                dh.create_global::<CompositorState, ZwpTextInputManagerV3, _>(1, ());
                dh.create_global::<CompositorState, XdgWmBase, _>(3, ());
                dh.create_global::<CompositorState, ZxdgDecorationManagerV1, _>(1, ());
                dh.create_global::<CompositorState, WpViewporter, _>(1, ());
                dh.create_global::<CompositorState, WpFractionalScaleManagerV1, _>(1, ());
                dh.create_global::<CompositorState, WpCursorShapeManagerV1, _>(1, ());

                // Wire XWayland WM command channel now; the Xwayland Wayland client
                // itself is inserted lazily on `XWaylandEvent::Connected` when an
                // X11 client first connects to DISPLAY.
                if let Some(ref bridge) = xwl_bridge {
                    state.xwl_cmd_tx = Some(bridge.cmd_tx.clone());
                }

                while !stop.load(Ordering::SeqCst) {
                    // Accept any waiting Wayland clients (non-blocking).
                    while let Ok(Some(stream)) = listener.accept() {
                        let data = Arc::new(SeamClientData {
                            disconnected: client_disconnected.clone(),
                        });
                        if let Err(e) = dh.insert_client(stream, data) {
                            tracing::warn!("insert Wayland client failed: {e}");
                        }
                    }
                    // Dispatch client requests first so wl_compositor.create_surface is
                    // processed before XWayland WM PairSurface events on the same tick.
                    if let Err(e) = display.dispatch_clients(&mut state) {
                        tracing::warn!("Wayland dispatch_clients error: {e}");
                    }
                    // Drain XWayland WM events (lazy activation, window map/pair/geometry/title/unmap).
                    if let Some(ref bridge) = xwl_bridge {
                        while let Ok(ev) = bridge.event_rx.try_recv() {
                            match ev {
                                XWaylandEvent::Connected(stream) => {
                                    let data = Arc::new(SeamClientData {
                                        disconnected: client_disconnected.clone(),
                                    });
                                    match dh.insert_client(stream, data) {
                                        Ok(client) => {
                                            state.xwayland_client_id = Some(client.id());
                                        }
                                        Err(e) => {
                                            tracing::error!("insert Xwayland client failed: {e}");
                                        }
                                    }
                                }
                                other => state.handle_xwayland_event(other, &dh),
                            }
                        }
                    }
                    // Drain C2S input from active WebRTC session.
                    while let Ok(msg) = input_rx.try_recv() {
                        state.handle_c2s(msg, &dh);
                    }
                    if client_disconnected.swap(false, Ordering::AcqRel) {
                        state.prune_dead_resources();
                    }
                    let _ = display.flush_clients();
                    thread::sleep(Duration::from_millis(4));
                }
                drop(xwl_bridge);
                tracing::info!("seam-wayland compositor stopped ({sock_log})");
            })?;

        Ok((
            WaylandCompositorHandle {
                socket_name,
                xwayland_display,
                shared,
                input_tx,
            },
            join,
        ))
    }

    #[derive(Clone)]
    struct TrayItem {
        title: String,
        tooltip: String,
        icon_w: u16,
        icon_h: u16,
        icon_rgba: Vec<u8>,
    }

    /// Per-WebRTC-session `WindowSource` adapter backed by the persistent `WaylandCompositorHandle`.
    pub struct WaylandWindowSource {
        handle: WaylandCompositorHandle,
        atlas: SlackShelfAtlas,
        rgba: Vec<u8>,
        tracked: HashMap<u32, (u64, u64)>, // win_id -> (frame_seq, meta_seq)
        tracked_icons: HashMap<u32, u64>,  // win_id -> icon_seq
        hidden_windows: HashSet<u32>,
        force_blit: HashSet<u32>,
        notify_sock: Option<std::net::UdpSocket>,
        tray_sock: Option<std::net::UdpSocket>,
        tray_bridge_addr: String,
        tray_items: HashMap<String, TrayItem>,
        tray_menus: HashMap<String, Vec<wlcast_proto::TrayMenuItem>>,
        initial_events: Vec<S2C>,
        dirty: bool,
    }

    impl WaylandWindowSource {
        pub fn attach(
            handle: WaylandCompositorHandle,
            atlas_w: u16,
            atlas_h: u16,
        ) -> Result<Self, String> {
            let notify_addr = std::env::var("SEAM_NOTIFY_BIND_ADDR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "127.0.0.1:58189".to_string());
            let notify_sock = std::net::UdpSocket::bind(&notify_addr)
                .and_then(|s| {
                    s.set_nonblocking(true)?;
                    Ok(s)
                })
                .ok();
            let tray_bridge_addr = std::env::var("SEAM_TRAY_BRIDGE_ADDR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "127.0.0.1:58191".to_string());
            let tray_sock = std::net::UdpSocket::bind("127.0.0.1:0")
                .and_then(|s| {
                    s.set_nonblocking(true)?;
                    let _ = s.send_to(b"sync", &tray_bridge_addr);
                    Ok(s)
                })
                .ok();

            let mut src = Self {
                handle,
                atlas: SlackShelfAtlas::new(atlas_w, atlas_h, Duration::from_secs(5)),
                rgba: vec![0u8; atlas_w as usize * atlas_h as usize * 4],
                tracked: HashMap::new(),
                tracked_icons: HashMap::new(),
                hidden_windows: HashSet::new(),
                force_blit: HashSet::new(),
                notify_sock,
                tray_sock,
                tray_bridge_addr,
                tray_items: HashMap::new(),
                tray_menus: HashMap::new(),
                initial_events: Vec::new(),
                dirty: true,
            };
            let (evs, _) = src.sync_from_compositor();
            src.initial_events = evs;
            Ok(src)
        }

        fn poll_bridge_sockets(&mut self, events: &mut Vec<S2C>) {
            if let Some(ref sock) = self.notify_sock {
                let mut buf = [0u8; 4096];
                while let Ok((n, _)) = sock.recv_from(&mut buf) {
                    if let Ok(text) = std::str::from_utf8(&buf[..n]) {
                        let mut parts = text.splitn(3, '\t');
                        let app_name = parts.next().unwrap_or("").to_string();
                        let summary = parts.next().unwrap_or("").to_string();
                        let body = parts.next().unwrap_or("").to_string();
                        if !summary.is_empty() || !body.is_empty() {
                            events.push(S2C::DesktopNotification {
                                app_name,
                                summary,
                                body,
                            });
                        }
                    }
                }
            }
            if let Some(ref sock) = self.tray_sock {
                let mut buf = [0u8; 32768];
                while let Ok((n, _)) = sock.recv_from(&mut buf) {
                    if let Some(ev) = crate::x11_source::parse_tray_datagram(&buf[..n]) {
                        match &ev {
                            S2C::TrayUpdate {
                                id,
                                title,
                                tooltip,
                                icon_w,
                                icon_h,
                                icon_rgba,
                            } => {
                                self.tray_items.insert(
                                    id.clone(),
                                    TrayItem {
                                        title: title.clone(),
                                        tooltip: tooltip.clone(),
                                        icon_w: *icon_w,
                                        icon_h: *icon_h,
                                        icon_rgba: icon_rgba.clone(),
                                    },
                                );
                            }
                            S2C::TrayRemove { id } => {
                                self.tray_items.remove(id);
                                self.tray_menus.remove(id);
                            }
                            S2C::TrayMenuUpdate { id, items } => {
                                self.tray_menus.insert(id.clone(), items.clone());
                            }
                            _ => {}
                        }
                        events.push(ev);
                    }
                }
            }
        }

        fn blit_to_atlas(&mut self, slot: wlcast_proto::AtlasSlot, src_rgba: &[u8]) {
            let (aw, ah) = self.atlas.dimensions();
            let aw = aw as usize;
            let ah = ah as usize;
            let sx = slot.x as usize;
            let sy = slot.y as usize;
            let sw = slot.w as usize;
            let sh = slot.h as usize;
            if sw == 0 || sh == 0 || src_rgba.len() < sw * sh * 4 {
                return;
            }
            let copy_w = sw.min(aw.saturating_sub(sx));
            let copy_h = sh.min(ah.saturating_sub(sy));
            for y in 0..copy_h {
                let s_off = y * sw * 4;
                let d_off = ((sy + y) * aw + sx) * 4;
                self.rgba[d_off..d_off + copy_w * 4]
                    .copy_from_slice(&src_rgba[s_off..s_off + copy_w * 4]);
            }
        }

        fn sync_from_compositor(&mut self) -> (Vec<S2C>, AtlasSnapshot) {
            let now = Instant::now();
            let (snapshots, icons, pending_states, outbound): (
                Vec<WindowSnapshot>,
                HashMap<u32, WindowIconSnapshot>,
                HashMap<u32, Vec<wlcast_proto::WindowStateAction>>,
                Vec<S2C>,
            ) = self
                .handle
                .shared
                .lock()
                .map(|mut g| {
                    let snaps: Vec<WindowSnapshot> = g.windows.values().cloned().collect();
                    let icons = g.icons.clone();
                    let mut states = HashMap::new();
                    for snap in &snaps {
                        let wid = snap.meta.win_id;
                        if let Some(actions) = g.pending_window_states.remove(&wid) {
                            states.insert(wid, actions);
                        }
                    }
                    let evs = g.drain_outbound();
                    (snaps, icons, states, evs)
                })
                .unwrap_or_default();

            let mut events = Vec::new();
            let mut seen = HashSet::with_capacity(snapshots.len());
            let mut layout_changed = false;
            let mut updated_pixels: Vec<u32> = Vec::new();

            for snap in &snapshots {
                let wid = snap.meta.win_id;
                seen.insert(wid);
                let is_hidden = self.hidden_windows.contains(&wid)
                    || snap
                        .meta
                        .parent_id
                        .is_some_and(|pid| self.hidden_windows.contains(&pid));
                let forced = !is_hidden && self.force_blit.remove(&wid);
                match self.tracked.get(&wid).copied() {
                    None => {
                        match self.atlas.upsert_window(wid, snap.meta.w, snap.meta.h, now) {
                            Ok(_epoch_bumped) => {
                                self.tracked.insert(wid, (snap.frame_seq, snap.meta_seq));
                                events.push(S2C::WindowCreate(snap.meta.clone()));
                                if !is_hidden {
                                    updated_pixels.push(wid);
                                    self.dirty = true;
                                }
                                layout_changed = true;
                            }
                            Err(e) => {
                                tracing::warn!("wayland atlas upsert win={wid} failed: {e}");
                            }
                        }
                    }
                    Some((last_fseq, last_mseq)) => {
                        if forced || snap.frame_seq != last_fseq || snap.meta_seq != last_mseq {
                            match self.atlas.upsert_window(wid, snap.meta.w, snap.meta.h, now) {
                                Ok(epoch_bumped) => {
                                    if epoch_bumped {
                                        layout_changed = true;
                                    }
                                    if !is_hidden {
                                        updated_pixels.push(wid);
                                        self.dirty = true;
                                    }
                                    if snap.meta_seq != last_mseq {
                                        events.push(S2C::WindowUpdate(WindowMetaPatch {
                                            win_id: wid,
                                            rel_x: Some(snap.meta.rel_x),
                                            rel_y: Some(snap.meta.rel_y),
                                            w: Some(snap.meta.w),
                                            h: Some(snap.meta.h),
                                            scale: Some(snap.meta.scale),
                                            title: Some(snap.meta.title.clone()),
                                        }));
                                    }
                                    self.tracked.insert(wid, (snap.frame_seq, snap.meta_seq));
                                }
                                Err(e) => {
                                    tracing::warn!("wayland atlas update win={wid} failed: {e}");
                                }
                            }
                        }
                    }
                }
                if self.tracked.contains_key(&wid) {
                    if let Some(icon) = icons.get(&wid) {
                        if self.tracked_icons.get(&wid).copied() != Some(icon.seq) {
                            self.tracked_icons.insert(wid, icon.seq);
                            events.push(S2C::WindowIcon {
                                win_id: wid,
                                width: icon.w,
                                height: icon.h,
                                rgba: icon.rgba.as_ref().clone(),
                            });
                        }
                    }
                    if let Some(actions) = pending_states.get(&wid) {
                        for action in actions {
                            events.push(S2C::WindowState {
                                win_id: wid,
                                action: action.clone(),
                            });
                        }
                    }
                }
            }

            let removed: Vec<u32> = self
                .tracked
                .keys()
                .copied()
                .filter(|wid| !seen.contains(wid))
                .collect();
            for wid in removed {
                self.tracked.remove(&wid);
                self.tracked_icons.remove(&wid);
                self.hidden_windows.remove(&wid);
                self.force_blit.remove(&wid);
                self.atlas.hide_window(wid, now);
                events.push(S2C::WindowDestroy { win_id: wid });
                layout_changed = true;
                self.dirty = true;
            }

            let atlas_snap = self.atlas.snapshot();
            // If layout changed (e.g. repack), re-blit all windows so the atlas matches the new slots.
            if layout_changed {
                self.rgba.fill(0);
                for slot in &atlas_snap.slots {
                    if let Some(ws) = snapshots.iter().find(|s| s.meta.win_id == slot.win_id) {
                        self.blit_to_atlas(*slot, &ws.rgba);
                    }
                }
                let (aw, ah) = self.atlas.dimensions();
                events.push(S2C::AtlasLayout {
                    epoch: atlas_snap.epoch,
                    atlas_w: aw,
                    atlas_h: ah,
                    slots: atlas_snap.slots.clone(),
                });
            } else if !updated_pixels.is_empty() {
                for wid in updated_pixels {
                    if let (Some(slot), Some(ws)) = (
                        atlas_snap.slots.iter().find(|s| s.win_id == wid),
                        snapshots.iter().find(|s| s.meta.win_id == wid),
                    ) {
                        self.blit_to_atlas(*slot, &ws.rgba);
                    }
                }
            }
            events.extend(outbound);
            self.poll_bridge_sockets(&mut events);
            (events, atlas_snap)
        }
    }

    impl WindowSource for WaylandWindowSource {
        fn initial_messages(&self) -> Vec<S2C> {
            let mut out = self.initial_events.clone();
            let mut seen_tray: HashSet<String> = HashSet::new();
            for ev in &out {
                if let S2C::TrayUpdate { id, .. } = ev {
                    seen_tray.insert(id.clone());
                }
            }
            for (id, item) in &self.tray_items {
                if !seen_tray.contains(id) {
                    out.push(S2C::TrayUpdate {
                        id: id.clone(),
                        title: item.title.clone(),
                        tooltip: item.tooltip.clone(),
                        icon_w: item.icon_w,
                        icon_h: item.icon_h,
                        icon_rgba: item.icon_rgba.clone(),
                    });
                }
                if let Some(items) = self.tray_menus.get(id) {
                    out.push(S2C::TrayMenuUpdate {
                        id: id.clone(),
                        items: items.clone(),
                    });
                }
            }
            out
        }

        fn step_frame(&mut self) -> (Vec<S2C>, AtlasSnapshot) {
            self.sync_from_compositor()
        }

        fn atlas_rgba(&self) -> &[u8] {
            &self.rgba
        }

        fn atlas_dims(&self) -> (usize, usize) {
            let (w, h) = self.atlas.dimensions();
            (w as usize, h as usize)
        }

        fn handle_input(&mut self, msg: C2S) -> Vec<S2C> {
            match msg {
                C2S::WindowSetVisible { win_id, visible } => {
                    if visible {
                        if self.hidden_windows.remove(&win_id) {
                            self.force_blit.insert(win_id);
                            self.dirty = true;
                        }
                    } else {
                        self.hidden_windows.insert(win_id);
                        self.force_blit.remove(&win_id);
                    }
                    return Vec::new();
                }
                C2S::TrayActivate { id, x, y } => {
                    if let Some(ref sock) = self.tray_sock {
                        let payload = format!("activate\t{id}\t{x}\t{y}");
                        let _ = sock.send_to(payload.as_bytes(), &self.tray_bridge_addr);
                    }
                    return Vec::new();
                }
                C2S::TrayMenuClick { id, item_id } => {
                    if let Some(ref sock) = self.tray_sock {
                        let payload = format!("menu_click\t{id}\t{item_id}");
                        let _ = sock.send_to(payload.as_bytes(), &self.tray_bridge_addr);
                    }
                    return Vec::new();
                }
                other => {
                    let _ = self.handle.input_tx.send(other);
                    Vec::new()
                }
            }
        }

        fn take_dirty(&mut self) -> bool {
            let d = self.dirty;
            self.dirty = false;
            d
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn crop_rgba_to_window_geometry_strips_csd_shadow_margins_at_1x_1_5x_and_2x() {
            // 6x4 buffer with distinct (x, y) pixel tags.
            let mut rgba = Vec::with_capacity(6 * 4 * 4);
            for y in 0..4u8 {
                for x in 0..6u8 {
                    rgba.extend_from_slice(&[x, y, 0xAA, 0xFF]);
                }
            }
            // At 1x, crop (1, 1, 4, 2) -> pixels x=1..5, y=1..3.
            let (cw, ch, out, origin) =
                crop_rgba_to_window_geometry(rgba.clone(), 6, 4, 1.0, 1.0, Some((1, 1, 4, 2)));
            assert_eq!((cw, ch, origin), (4, 2, (1, 1)));
            assert_eq!(out.len(), 4 * 2 * 4);
            assert_eq!(&out[0..4], &[1, 1, 0xAA, 0xFF]);
            assert_eq!(&out[12..16], &[4, 1, 0xAA, 0xFF]);
            assert_eq!(&out[16..20], &[1, 2, 0xAA, 0xFF]);

            // At 1.5x fractional scale, logical (2, 0, 2, 2) -> physical (3, 0, 3, 3), origin (2, 0).
            let (cw15, ch15, out15, origin15) =
                crop_rgba_to_window_geometry(rgba.clone(), 6, 4, 1.5, 1.5, Some((2, 0, 2, 2)));
            assert_eq!((cw15, ch15, origin15), (3, 3, (2, 0)));
            assert_eq!(&out15[0..4], &[3, 0, 0xAA, 0xFF]);

            // At 2x, logical (1, 1, 2, 1) -> physical (2, 2, 4, 2), logical origin (1, 1).
            let (cw2, ch2, out2, origin2) =
                crop_rgba_to_window_geometry(rgba.clone(), 6, 4, 2.0, 2.0, Some((1, 1, 2, 1)));
            assert_eq!((cw2, ch2, origin2), (4, 2, (1, 1)));
            assert_eq!(&out2[0..4], &[2, 2, 0xAA, 0xFF]);
            assert_eq!(&out2[28..32], &[5, 3, 0xAA, 0xFF]);

            // Clamping negative / oversized geometry never panics.
            let (cw3, ch3, _out3, origin3) =
                crop_rgba_to_window_geometry(rgba.clone(), 6, 4, 1.0, 1.0, Some((-5, -2, 20, 20)));
            assert_eq!((cw3, ch3, origin3), (6, 4, (0, 0)));

            // None geometry is a zero-copy pass-through.
            let (cw4, ch4, out4, origin4) =
                crop_rgba_to_window_geometry(rgba, 6, 4, 1.0, 1.0, None);
            assert_eq!((cw4, ch4, origin4, out4.len()), (6, 4, (0, 0), 6 * 4 * 4));
        }

        #[test]
        fn crop_rgba_alpha_shadow_margin_strips_transparent_popup_border() {
            // 8x6 buffer with a 4x2 opaque menu body at x=[2..6), y=[2..4) surrounded by
            // transparent (a=0) and soft drop-shadow (a=40) margins.
            let mut rgba = vec![0u8; 8 * 6 * 4];
            for y in 1..5 {
                for x in 1..7 {
                    let off = (y * 8 + x) * 4;
                    rgba[off..off + 4].copy_from_slice(&[0, 0, 0, 40]);
                }
            }
            for y in 2..4 {
                for x in 2..6 {
                    let off = (y * 8 + x) * 4;
                    rgba[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
            let (cw, ch, out, origin) =
                crop_rgba_alpha_shadow_margin(rgba, 8, 6, 2.0, 2.0);
            assert_eq!((cw, ch, origin), (4, 2, (1, 1)));
            assert_eq!(out.len(), 4 * 2 * 4);
            assert_eq!(&out[0..4], &[255, 255, 255, 255]);

            // Fully opaque buffer is a zero-copy pass-through.
            let opaque = vec![255u8; 4 * 3 * 4];
            let (ow, oh, oout, oorigin) =
                crop_rgba_alpha_shadow_margin(opaque, 4, 3, 1.0, 1.0);
            assert_eq!((ow, oh, oorigin, oout.len()), (4, 3, (0, 0), 4 * 3 * 4));

            // Rounded-corner window (4 corners transparent, all 4 edges touch opaque body)
            // keeps the full buffer via the edge fast path.
            let mut rounded = vec![255u8; 4 * 4 * 4];
            for (cx, cy) in [(0, 0), (3, 0), (0, 3), (3, 3)] {
                rounded[(cy * 4 + cx) * 4 + 3] = 0;
            }
            let (rw, rh, rout, rorigin) =
                crop_rgba_alpha_shadow_margin(rounded, 4, 4, 1.0, 1.0);
            assert_eq!((rw, rh, rorigin, rout.len()), (4, 4, (0, 0), 4 * 4 * 4));
        }

        #[test]
        fn fractional_scale_and_resize_edge_and_cursor_helpers() {
            assert_eq!(fractional_scale_to_v120(1.0), 120);
            assert_eq!(fractional_scale_to_v120(1.25), 150);
            assert_eq!(fractional_scale_to_v120(1.5), 180);
            assert_eq!(fractional_scale_to_v120(1.75), 210);
            assert_eq!(fractional_scale_to_v120(2.0), 240);
            assert_eq!(fractional_scale_to_v120(f32::NAN), 120);

            assert_eq!(xdg_resize_edge_to_ewmh(ResizeEdge::TopLeft), Some(0));
            assert_eq!(xdg_resize_edge_to_ewmh(ResizeEdge::Right), Some(3));
            assert_eq!(xdg_resize_edge_to_ewmh(ResizeEdge::BottomRight), Some(4));
            assert_eq!(xdg_resize_edge_to_ewmh(ResizeEdge::Left), Some(7));
            assert_eq!(xdg_resize_edge_to_ewmh(ResizeEdge::None), None);

            assert_eq!(wp_cursor_shape_to_proto(WpCursorShape::Pointer), CursorShape::Pointer);
            assert_eq!(wp_cursor_shape_to_proto(WpCursorShape::Text), CursorShape::Text);
            assert_eq!(wp_cursor_shape_to_proto(WpCursorShape::EwResize), CursorShape::EwResize);

            let base = WindowMeta {
                win_id: 1,
                kind: WindowKind::Toplevel,
                parent_id: None,
                rel_x: 0,
                rel_y: 0,
                w: 1200,
                h: 900,
                scale: 1.0,
                title: "demo".into(),
                app_id: "demo".into(),
                accept_focus: true,
                input_region: None,
                decorated: false,
            };
            assert!(!window_meta_changed(&base, &base));
            let mut scaled = base.clone();
            scaled.scale = 1.5;
            assert!(window_meta_changed(&base, &scaled));

            assert!(build_toplevel_states(false, false, false).is_empty());
            assert_eq!(
                build_toplevel_states(true, false, false),
                (ToplevelState::Activated as u32).to_ne_bytes()
            );
            assert_eq!(build_toplevel_states(true, true, true).len(), 12);
            assert_eq!(build_toplevel_states(false, true, false).len(), 4);

            assert_eq!(scroll_delta_to_v120(0.0), None);
            assert_eq!(scroll_delta_to_v120(f64::NAN), None);
            assert_eq!(scroll_delta_to_v120(f64::INFINITY), None);
            assert_eq!(scroll_delta_to_v120(f64::NEG_INFINITY), None);
            assert_eq!(scroll_delta_to_v120(1e-5), None);
            assert_eq!(scroll_delta_to_v120(1.0), Some(120));
            assert_eq!(scroll_delta_to_v120(-0.25), Some(-30));
            assert_eq!(scroll_delta_to_v120(0.001), Some(1));
            assert_eq!(scroll_delta_to_v120(-0.001), Some(-1));

            assert!(!toplevel_is_decorated(None));
            assert!(!toplevel_is_decorated(Some(DecorationMode::ClientSide)));
            assert!(toplevel_is_decorated(Some(DecorationMode::ServerSide)));
        }

        #[test]
        fn xdg_positioner_computes_popup_geometry() {
            let pos = PositionerData {
                width: 180,
                height: 240,
                anchor_rect: (100, 50, 40, 20),
                anchor: Some(Anchor::BottomLeft),
                gravity: Some(Gravity::BottomRight),
                offset: (4, 2),
            };
            assert_eq!(pos.compute_geometry(), (104, 72, 180, 240));
        }

        #[test]
        fn modifier_tracker_derives_xkb_masks_from_evdev_keycodes() {
            let mut m = ModifierTracker::default();
            assert_eq!((m.depressed(), m.locked()), (0, 0));

            // Left Shift + Right Shift simultaneously: releasing only Left Shift keeps Shift active.
            assert!(m.update(42, true, 0));
            assert_eq!(m.depressed(), 1 << 0);
            assert!(!m.update(54, true, 0));
            assert_eq!(m.depressed(), 1 << 0);
            assert!(!m.update(42, false, 0));
            assert_eq!(m.depressed(), 1 << 0);
            assert!(m.update(54, false, 0));
            assert_eq!(m.depressed(), 0);

            // Ctrl + Alt + Super
            assert!(m.update(29, true, 0));
            assert!(m.update(56, true, 0));
            assert!(m.update(125, true, 0));
            assert_eq!(m.depressed(), (1 << 2) | (1 << 3) | (1 << 6));
            assert!(m.update(29, false, 0));
            assert!(m.update(56, false, 0));
            assert!(m.update(125, false, 0));
            assert_eq!(m.depressed(), 0);

            // CapsLock toggles on press only (release does not untoggle).
            assert!(m.update(58, true, 0));
            assert_eq!(m.locked(), 1 << 1);
            assert!(!m.update(58, false, 0));
            assert_eq!(m.locked(), 1 << 1);
            assert!(m.update(58, true, 0));
            assert_eq!(m.locked(), 0);
        }

        #[test]
        fn selection_mime_and_clipboard_payload_work() {
            let mimes = vec![
                "text/plain".to_string(),
                "text/plain;charset=utf-8".to_string(),
            ];
            assert_eq!(
                choose_selection_mime(&mimes),
                Some(("text", "text/plain;charset=utf-8".into()))
            );
            let mimes_img = vec!["text/plain".to_string(), "image/png".to_string()];
            assert_eq!(
                choose_selection_mime(&mimes_img),
                Some(("image/png", "image/png".into()))
            );

            let text_payload = ClipboardPayload::from_text("你好 seam".into());
            assert_eq!(
                text_payload.data_for_mime("text/plain;charset=utf-8"),
                Some("你好 seam".as_bytes())
            );
            assert_eq!(text_payload.data_for_mime("image/png"), None);

            let png_payload = ClipboardPayload::from_png(vec![0x89, b'P', b'N', b'G']);
            assert_eq!(
                png_payload.data_for_mime("image/png"),
                Some(&[0x89, b'P', b'N', b'G'][..])
            );
        }

        #[test]
        fn file_drop_sanitize_and_percent_encode_uri() {
            assert_eq!(sanitize_drop_filename("../../etc/passwd"), "passwd");
            assert_eq!(sanitize_drop_filename("报告 2026#1.pdf"), "报告 2026#1.pdf");
            assert_eq!(sanitize_drop_filename(".."), "dropped-file");
            assert_eq!(
                percent_encode_file_uri(std::path::Path::new("/tmp/seam-drops/1/a b#1.txt")),
                "file:///tmp/seam-drops/1/a%20b%231.txt"
            );
        }

        #[test]
        fn shared_state_preserves_large_bulk_clipboard_and_guards_stale_generations() {
            let mut shared = SharedState::default();
            // > 8 MiB PNG (10 MiB = 640 chunks > MAX_OUTBOUND_EVENTS=512) must not be truncated.
            let big_png = vec![0xABu8; 10 * 1024 * 1024];
            let chunks = split_bulk_s2c(7, BulkKind::ClipboardImagePng, "clipboard.png", &big_png);
            let expected_chunks = chunks.len();
            assert!(expected_chunks > MAX_OUTBOUND_EVENTS);

            let gen1 = shared.bump_clipboard_gen();
            let gen2 = shared.bump_clipboard_gen();
            // Stale worker finishing with gen1 must not overwrite gen2.
            assert!(!shared.commit_clipboard_if_current(
                gen1,
                Arc::new(ClipboardPayload::from_text("stale".into()))
            ));
            assert!(shared.clipboard.is_none());

            // Current worker with gen2 succeeds and stores all 640 chunks intact.
            assert!(shared.commit_clipboard_if_current(
                gen2,
                Arc::new(ClipboardPayload::from_png(big_png))
            ));
            shared.set_outbound_bulk(chunks.clone());
            let drained = shared.drain_outbound();
            assert_eq!(drained.len(), expected_chunks);
            assert!(shared.clipboard.is_some());

            // A newer text clipboard update before drain must clear any pending bulk PNG chunks.
            shared.set_outbound_bulk(chunks);
            shared.set_clipboard_immediate(Some(Arc::new(ClipboardPayload::from_text(
                "newer".into(),
            ))));
            assert!(shared.drain_outbound().is_empty());
        }

        #[test]
        fn xwayland_meta_computes_popup_relative_coords_and_focus_policy() {
            let shared = Arc::new(Mutex::new(SharedState::default()));
            let mut state = CompositorState::new(shared);
            state.xwayland_windows.insert(
                0x100,
                XWaylandWindowState {
                    win_id: 1,
                    surface_id: None,
                    override_redirect: false,
                    is_popup: false,
                    parent_xid: None,
                    x: 100,
                    y: 200,
                    w: 800,
                    h: 600,
                    title: "WeChat".into(),
                    app_id: "wechat".into(),
                },
            );
            state.xwayland_windows.insert(
                0x200,
                XWaylandWindowState {
                    win_id: 2,
                    surface_id: None,
                    override_redirect: true,
                    is_popup: true,
                    parent_xid: Some(0x100),
                    x: 140,
                    y: 250,
                    w: 180,
                    h: 220,
                    title: String::new(),
                    app_id: "wechat".into(),
                },
            );

            let top = state.build_xwayland_meta(0x100, 800, 600, 1.0).unwrap();
            assert_eq!(top.kind, WindowKind::Toplevel);
            assert!(top.accept_focus);
            assert_eq!(top.title, "WeChat");

            let pop = state.build_xwayland_meta(0x200, 180, 220, 1.0).unwrap();
            assert_eq!(pop.kind, WindowKind::Popup);
            assert_eq!(pop.parent_id, Some(1));
            assert_eq!((pop.rel_x, pop.rel_y), (40, 50));
            assert!(!pop.accept_focus);

            // Focus policy: toplevel accepts focus; override-redirect popup does not.
            state.win_to_xid.insert(1, 0x100);
            state.win_to_xid.insert(2, 0x200);
            assert!(state.window_accepts_focus(1));
            assert!(!state.window_accepts_focus(2));
        }

        #[test]
        fn xwayland_late_window_mapped_refreshes_snapshot_and_disconnect_clears_all() {
            let mut display: Display<CompositorState> = Display::new().unwrap();
            let dh = display.handle();
            let shared = Arc::new(Mutex::new(SharedState::default()));
            let mut state = CompositorState::new(shared.clone());

            // Simulate PairSurface arriving before WindowMapped (placeholder metadata published).
            state.win_to_xid.insert(1, 0x300);
            state.xwayland_windows.insert(
                0x300,
                XWaylandWindowState {
                    win_id: 1,
                    surface_id: None,
                    override_redirect: false,
                    is_popup: false,
                    parent_xid: None,
                    x: 0,
                    y: 0,
                    w: 1,
                    h: 1,
                    title: String::new(),
                    app_id: String::new(),
                },
            );
            let frame = Arc::new(vec![0u8; 4 * 10 * 10]);
            state.publish_xwayland_frame(0x300, 10, 10, 1.0, frame, &dh);
            {
                let g = shared.lock().unwrap();
                let snap = g.windows.get(&1).unwrap();
                assert_eq!(snap.meta.kind, WindowKind::Toplevel);
                assert_eq!(snap.meta_seq, 1);
            }

            // Now real WindowMapped arrives as an override-redirect popup.
            state.handle_xwayland_event(
                XWaylandEvent::WindowMapped {
                    xid: 0x300,
                    override_redirect: true,
                    parent_xid: None,
                    x: 50,
                    y: 60,
                    w: 10,
                    h: 10,
                    title: "Menu".into(),
                    app_id: "wechat".into(),
                    is_popup: true,
                },
                &dh,
            );
            {
                let g = shared.lock().unwrap();
                let snap = g.windows.get(&1).unwrap();
                assert_eq!(snap.meta.kind, WindowKind::Popup);
                assert_eq!(snap.meta.title, "Menu");
                assert_eq!(snap.meta.app_id, "wechat");
                assert!(!snap.meta.accept_focus);
                assert_eq!(snap.meta_seq, 2);
            }

            // Queue a deferred pair and simulate Xwayland crash/disconnect.
            state.pending_xwl_pairs.insert(99, 0x400);
            state.handle_xwayland_event(XWaylandEvent::Disconnected, &dh);
            assert!(state.xwayland_windows.is_empty());
            assert!(state.win_to_xid.is_empty());
            assert!(state.pending_xwl_pairs.is_empty());
            assert!(shared.lock().unwrap().windows.is_empty());
            let _ = &mut display;
        }
    }
}

pub use imp::{spawn_wayland_compositor, WaylandCompositorHandle, WaylandWindowSource};
