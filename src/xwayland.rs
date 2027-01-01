//! Lazy on-demand rootless XWayland bridge for Wayland mode (Linux only).
//!
//! Pre-binds `/tmp/.X11-unix/X<n>` (both filesystem and Linux abstract Unix
//! sockets) and `/tmp/.X<n>-lock` at server startup without spawning `Xwayland`.
//! When the first X11 client connects, spawns `Xwayland :<n> -rootless
//! -listenfd <unix> -listenfd <abstract>` connected directly to Seam's
//! in-process Wayland compositor via `WAYLAND_SOCKET`, runs a minimal `x11rb`
//! X11 Window Manager over `-wm <fd>` (with `CompositeRedirectSubwindows`),
//! and pairs each X11 window (`WL_SURFACE_ID`) with its `wl_surface` so legacy
//! X11 apps (e.g. WeChat, xterm, Electron/X11) share the exact same Wayland
//! Atlas + WebRTC pipeline as native Wayland apps.

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    pub enum XWaylandEvent {}
    pub enum XWaylandCmd {}
    pub struct XWaylandBridge;

    pub fn spawn_xwayland_bridge(
        _wayland_socket_name: String,
        _stop: Arc<AtomicBool>,
    ) -> std::io::Result<XWaylandBridge> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "XWayland bridge is only supported on Linux",
        ))
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::collections::HashMap;
    use std::ffi::CString;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use wlcast_proto::WindowStateAction;
    use x11rb::connection::Connection;
    use x11rb::protocol::composite::{self, Redirect};
    use x11rb::protocol::xproto::{
        Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageData, ClientMessageEvent,
        ConfigureWindowAux, ConnectionExt as XprotoExt, EventMask, InputFocus, PropMode,
        StackMode, Window, WindowClass,
    };
    use x11rb::protocol::Event;
    use x11rb::rust_connection::{DefaultStream, RustConnection};

    use crate::x11_source::parse_net_wm_icon;

    /// Events sent from the XWayland X11 WM thread to the Wayland compositor thread.
    #[derive(Debug)]
    pub enum XWaylandEvent {
        /// A lazily-spawned `Xwayland` instance needs its Wayland client socket
        /// registered with `DisplayHandle` (strictly ordered with `Disconnected`).
        Connected(UnixStream),
        WindowMapped {
            xid: u32,
            override_redirect: bool,
            parent_xid: Option<u32>,
            x: i32,
            y: i32,
            w: u16,
            h: u16,
            title: String,
            app_id: String,
            is_popup: bool,
        },
        PairSurface {
            xid: u32,
            surface_protocol_id: u32,
        },
        WindowGeometry {
            xid: u32,
            x: i32,
            y: i32,
            w: u16,
            h: u16,
        },
        WindowTitle {
            xid: u32,
            title: String,
        },
        WindowIcon {
            xid: u32,
            w: u16,
            h: u16,
            rgba: Vec<u8>,
        },
        WindowState {
            xid: u32,
            action: WindowStateAction,
        },
        WindowUnmapped {
            xid: u32,
        },
        /// Xwayland process exited or its `-wm` connection closed; clear all XWayland windows.
        Disconnected,
    }

    /// Commands sent from the Wayland compositor thread to the XWayland X11 WM thread.
    #[derive(Debug, Clone)]
    pub enum XWaylandCmd {
        Resize { xid: u32, w: u16, h: u16 },
        Focus { xid: u32 },
        StateSync { xid: u32, maximized: bool, fullscreen: bool },
        Close { xid: u32 },
        ForceClose { xid: u32 },
    }

    pub struct XWaylandBridge {
        pub event_rx: mpsc::Receiver<XWaylandEvent>,
        pub cmd_tx: mpsc::Sender<XWaylandCmd>,
        pub display_name: Arc<Mutex<Option<String>>>,
        local_stop: Arc<AtomicBool>,
        wm_join: Option<JoinHandle<()>>,
    }

    impl Drop for XWaylandBridge {
        fn drop(&mut self) {
            self.local_stop.store(true, Ordering::SeqCst);
            if let Some(j) = self.wm_join.take() {
                let _ = j.join();
            }
        }
    }

    /// Owns the pre-bound X11 listening sockets and `/tmp/.X<n>-lock` for lazy
    /// `Xwayland -listenfd` activation. Automatically unlinks both on Drop.
    struct X11ListenSockets {
        display_name: String,
        lock_path: PathBuf,
        sock_path: PathBuf,
        unix_fd: OwnedFd,
        abstract_fd: OwnedFd,
    }

    impl Drop for X11ListenSockets {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.sock_path);
            let _ = std::fs::remove_file(&self.lock_path);
        }
    }

    fn try_create_x11_lock(lock_path: &std::path::Path) -> std::io::Result<bool> {
        let cpath = CString::new(lock_path.as_os_str().as_encoded_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid lock path")
        })?;
        for attempt in 0..2 {
            let fd = unsafe {
                libc::open(
                    cpath.as_ptr(),
                    libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_CLOEXEC,
                    0o444,
                )
            };
            if fd >= 0 {
                let owned = unsafe { OwnedFd::from_raw_fd(fd) };
                let mut file = std::fs::File::from(owned);
                let line = format!("{:10}\n", std::process::id());
                if let Err(e) = file.write_all(line.as_bytes()) {
                    let _ = std::fs::remove_file(lock_path);
                    return Err(e);
                }
                return Ok(true);
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EEXIST) {
                return Err(err);
            }
            if attempt == 0 {
                // Recover stale lock left behind by a dead process.
                if let Ok(content) = std::fs::read_to_string(lock_path) {
                    if let Ok(pid) = content.trim().parse::<libc::pid_t>() {
                        if pid > 0 {
                            let alive = unsafe { libc::kill(pid, 0) };
                            if alive == -1
                                && std::io::Error::last_os_error().raw_os_error()
                                    == Some(libc::ESRCH)
                            {
                                if std::fs::remove_file(lock_path).is_ok() {
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
            return Ok(false);
        }
        Ok(false)
    }

    fn bind_unix_listen_socket(path: &str, abstract_ns: bool) -> std::io::Result<OwnedFd> {
        let raw = unsafe {
            libc::socket(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                0,
            )
        };
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };

        let bytes = path.as_bytes();
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let max_len = addr.sun_path.len();
        let addr_len = if abstract_ns {
            if 1 + bytes.len() > max_len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "abstract socket path too long",
                ));
            }
            addr.sun_path[0] = 0;
            for (i, &b) in bytes.iter().enumerate() {
                addr.sun_path[1 + i] = b as libc::c_char;
            }
            std::mem::offset_of!(libc::sockaddr_un, sun_path) + 1 + bytes.len()
        } else {
            if bytes.len() + 1 > max_len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "unix socket path too long",
                ));
            }
            for (i, &b) in bytes.iter().enumerate() {
                addr.sun_path[i] = b as libc::c_char;
            }
            addr.sun_path[bytes.len()] = 0;
            std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1
        };

        let rc = unsafe {
            libc::bind(
                fd.as_raw_fd(),
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                addr_len as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let rc = unsafe { libc::listen(fd.as_raw_fd(), 128) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(fd)
    }

    fn bind_x11_listen_sockets() -> std::io::Result<X11ListenSockets> {
        let x11_dir = PathBuf::from("/tmp/.X11-unix");
        if !x11_dir.exists() {
            let _ = std::fs::create_dir_all(&x11_dir);
            unsafe {
                let c = CString::new("/tmp/.X11-unix").unwrap();
                libc::chmod(c.as_ptr(), 0o1777);
            }
        }

        let mut last_err = std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "no free X11 display number in 0..100",
        );
        for display_num in 0..100u32 {
            let lock_path = PathBuf::from(format!("/tmp/.X{display_num}-lock"));
            match try_create_x11_lock(&lock_path) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    last_err = e;
                    continue;
                }
            }

            let sock_str = format!("/tmp/.X11-unix/X{display_num}");
            let sock_path = PathBuf::from(&sock_str);
            // We hold the lock file for `display_num`, so any leftover socket file is stale.
            let _ = std::fs::remove_file(&sock_path);

            let unix_fd = match bind_unix_listen_socket(&sock_str, false) {
                Ok(fd) => fd,
                Err(e) => {
                    let _ = std::fs::remove_file(&lock_path);
                    last_err = e;
                    continue;
                }
            };
            let abstract_fd = match bind_unix_listen_socket(&sock_str, true) {
                Ok(fd) => fd,
                Err(e) => {
                    drop(unix_fd);
                    let _ = std::fs::remove_file(&sock_path);
                    let _ = std::fs::remove_file(&lock_path);
                    last_err = e;
                    continue;
                }
            };

            return Ok(X11ListenSockets {
                display_name: format!(":{display_num}"),
                lock_path,
                sock_path,
                unix_fd,
                abstract_fd,
            });
        }
        Err(last_err)
    }

    fn socketpair_cloexec() -> std::io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0i32; 2];
        let rc = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }

    fn pipe_cloexec() -> std::io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }

    fn parse_display_fd_output(raw: &[u8]) -> Option<String> {
        let s = std::str::from_utf8(raw).ok()?.trim();
        if s.is_empty() || !s.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        Some(format!(":{s}"))
    }

    fn read_display_fd(
        read_fd: OwnedFd,
        timeout: Duration,
        stop: &AtomicBool,
        local_stop: &AtomicBool,
    ) -> std::io::Result<String> {
        let raw_fd = read_fd.as_raw_fd();
        let mut file = std::fs::File::from(read_fd);
        let mut buf = Vec::with_capacity(16);
        let mut tmp = [0u8; 32];
        let deadline = Instant::now() + timeout;
        while !stop.load(Ordering::SeqCst) && !local_stop.load(Ordering::SeqCst) {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "timed out waiting for Xwayland -displayfd",
                ));
            }
            let mut pfd = libc::pollfd {
                fd: raw_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, rem.as_millis().min(200) as i32) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if rc == 0 {
                continue;
            }
            match file.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.contains(&b'\n') {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        parse_display_fd_output(&buf).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "unexpected Xwayland -displayfd output: {:?}",
                    String::from_utf8_lossy(&buf)
                ),
            )
        })
    }

    struct WmAtoms {
        wl_surface_id: Atom,
        wm_s0: Atom,
        wm_protocols: Atom,
        wm_delete_window: Atom,
        wm_change_state: Atom,
        net_wm_name: Atom,
        utf8_string: Atom,
        net_wm_icon: Atom,
        net_wm_window_type: Atom,
        net_wm_window_type_popup_menu: Atom,
        net_wm_window_type_dropdown_menu: Atom,
        net_wm_window_type_tooltip: Atom,
        net_wm_window_type_menu: Atom,
        net_wm_window_type_combo: Atom,
        net_supporting_wm_check: Atom,
        net_supported: Atom,
        net_active_window: Atom,
        net_wm_pid: Atom,
        net_wm_state: Atom,
        net_wm_state_maximized_vert: Atom,
        net_wm_state_maximized_horz: Atom,
        net_wm_state_fullscreen: Atom,
        net_wm_state_hidden: Atom,
        net_wm_state_above: Atom,
        net_wm_state_below: Atom,
        net_wm_state_demands_attention: Atom,
    }

    impl WmAtoms {
        fn intern(conn: &RustConnection) -> Result<Self, String> {
            let get = |name: &[u8]| -> Result<Atom, String> {
                conn.intern_atom(false, name)
                    .map_err(|e| format!("intern_atom send: {e}"))?
                    .reply()
                    .map_err(|e| format!("intern_atom reply: {e}"))
                    .map(|r| r.atom)
            };
            Ok(Self {
                wl_surface_id: get(b"WL_SURFACE_ID")?,
                wm_s0: get(b"WM_S0")?,
                wm_protocols: get(b"WM_PROTOCOLS")?,
                wm_delete_window: get(b"WM_DELETE_WINDOW")?,
                wm_change_state: get(b"WM_CHANGE_STATE")?,
                net_wm_name: get(b"_NET_WM_NAME")?,
                utf8_string: get(b"UTF8_STRING")?,
                net_wm_icon: get(b"_NET_WM_ICON")?,
                net_wm_window_type: get(b"_NET_WM_WINDOW_TYPE")?,
                net_wm_window_type_popup_menu: get(b"_NET_WM_WINDOW_TYPE_POPUP_MENU")?,
                net_wm_window_type_dropdown_menu: get(b"_NET_WM_WINDOW_TYPE_DROPDOWN_MENU")?,
                net_wm_window_type_tooltip: get(b"_NET_WM_WINDOW_TYPE_TOOLTIP")?,
                net_wm_window_type_menu: get(b"_NET_WM_WINDOW_TYPE_MENU")?,
                net_wm_window_type_combo: get(b"_NET_WM_WINDOW_TYPE_COMBO")?,
                net_supporting_wm_check: get(b"_NET_SUPPORTING_WM_CHECK")?,
                net_supported: get(b"_NET_SUPPORTED")?,
                net_active_window: get(b"_NET_ACTIVE_WINDOW")?,
                net_wm_pid: get(b"_NET_WM_PID")?,
                net_wm_state: get(b"_NET_WM_STATE")?,
                net_wm_state_maximized_vert: get(b"_NET_WM_STATE_MAXIMIZED_VERT")?,
                net_wm_state_maximized_horz: get(b"_NET_WM_STATE_MAXIMIZED_HORZ")?,
                net_wm_state_fullscreen: get(b"_NET_WM_STATE_FULLSCREEN")?,
                net_wm_state_hidden: get(b"_NET_WM_STATE_HIDDEN")?,
                net_wm_state_above: get(b"_NET_WM_STATE_ABOVE")?,
                net_wm_state_below: get(b"_NET_WM_STATE_BELOW")?,
                net_wm_state_demands_attention: get(b"_NET_WM_STATE_DEMANDS_ATTENTION")?,
            })
        }

        fn is_popup_type(&self, ty: Atom) -> bool {
            ty == self.net_wm_window_type_popup_menu
                || ty == self.net_wm_window_type_dropdown_menu
                || ty == self.net_wm_window_type_tooltip
                || ty == self.net_wm_window_type_menu
                || ty == self.net_wm_window_type_combo
        }
    }

    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    struct TrackedNetState {
        maximized: bool,
        fullscreen: bool,
        hidden: bool,
        level: i8,
        demands_attention: bool,
        urgent: bool,
    }

    fn read_window_icon(conn: &RustConnection, atoms: &WmAtoms, win: Window) -> Option<(u16, u16, Vec<u8>)> {
        let reply = conn
            .get_property(false, win, atoms.net_wm_icon, AtomEnum::CARDINAL, 0, 524_288)
            .ok()?
            .reply()
            .ok()?;
        if reply.format != 32 || reply.value.is_empty() {
            return None;
        }
        let words: Vec<u32> = reply.value32()?.collect();
        parse_net_wm_icon(&words)
    }

    fn read_net_wm_state_atoms(conn: &RustConnection, atoms: &WmAtoms, win: Window) -> Vec<Atom> {
        conn.get_property(false, win, atoms.net_wm_state, AtomEnum::ATOM, 0, 32)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| {
                if r.format == 32 {
                    r.value32().map(|it| it.collect())
                } else {
                    None
                }
            })
            .unwrap_or_default()
    }

    fn write_net_wm_state_atoms(conn: &RustConnection, atoms: &WmAtoms, win: Window, list: &[Atom]) {
        let bytes: Vec<u8> = list.iter().flat_map(|a| a.to_ne_bytes()).collect();
        let _ = conn.change_property(
            PropMode::REPLACE,
            win,
            atoms.net_wm_state,
            AtomEnum::ATOM,
            32,
            list.len() as u32,
            &bytes,
        );
    }

    fn summarize_net_wm_state(list: &[Atom], atoms: &WmAtoms, urgent: bool) -> TrackedNetState {
        let has = |a: Atom| list.contains(&a);
        let maximized = has(atoms.net_wm_state_maximized_horz) && has(atoms.net_wm_state_maximized_vert);
        let fullscreen = has(atoms.net_wm_state_fullscreen);
        let hidden = has(atoms.net_wm_state_hidden);
        let level = if has(atoms.net_wm_state_above) {
            1
        } else if has(atoms.net_wm_state_below) {
            -1
        } else {
            0
        };
        let demands_attention = has(atoms.net_wm_state_demands_attention);
        TrackedNetState {
            maximized,
            fullscreen,
            hidden,
            level,
            demands_attention,
            urgent,
        }
    }

    fn diff_net_state(prev: TrackedNetState, next: TrackedNetState) -> Vec<WindowStateAction> {
        let mut actions = Vec::new();
        if prev.level != next.level {
            actions.push(WindowStateAction::SetLevel(next.level));
        }
        if prev.fullscreen != next.fullscreen {
            actions.push(WindowStateAction::SetFullscreen(Some(next.fullscreen)));
        }
        if prev.maximized != next.maximized {
            actions.push(WindowStateAction::SetMaximized(Some(next.maximized)));
        }
        if prev.hidden != next.hidden {
            actions.push(WindowStateAction::SetMinimized(next.hidden));
        }
        if (!prev.demands_attention && next.demands_attention) || (!prev.urgent && next.urgent) {
            actions.push(WindowStateAction::RequestAttention(false));
        }
        actions
    }

    /// Applies an EWMH `_NET_WM_STATE` ClientMessage (`action`: 0=remove, 1=add, 2=toggle) to `list`.
    fn apply_ewmh_state_change(list: &mut Vec<Atom>, action: u32, atom: Atom) {
        if atom == 0 {
            return;
        }
        let present = list.contains(&atom);
        let want = match action {
            0 => false,
            1 => true,
            2 => !present,
            _ => return,
        };
        if want && !present {
            list.push(atom);
        } else if !want && present {
            list.retain(|&a| a != atom);
        }
    }

    fn apply_client_state_sync(
        list: &mut Vec<Atom>,
        atoms: &WmAtoms,
        maximized: bool,
        fullscreen: bool,
    ) {
        apply_ewmh_state_change(
            list,
            if maximized { 1 } else { 0 },
            atoms.net_wm_state_maximized_horz,
        );
        apply_ewmh_state_change(
            list,
            if maximized { 1 } else { 0 },
            atoms.net_wm_state_maximized_vert,
        );
        apply_ewmh_state_change(
            list,
            if fullscreen { 1 } else { 0 },
            atoms.net_wm_state_fullscreen,
        );
    }

    fn read_wm_hints_urgent(conn: &RustConnection, win: Window) -> bool {
        let Some(reply) = conn
            .get_property(false, win, AtomEnum::WM_HINTS, AtomEnum::WM_HINTS, 0, 9)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return false;
        };
        if reply.format != 32 {
            return false;
        }
        let Some(flags) = reply.value32().and_then(|mut it| it.next()) else {
            return false;
        };
        (flags & (1 << 8)) != 0 // ICCCM XUrgencyHint
    }

    fn read_window_title(conn: &RustConnection, atoms: &WmAtoms, win: Window) -> String {
        if let Ok(cookie) = conn.get_property(false, win, atoms.net_wm_name, atoms.utf8_string, 0, 1024) {
            if let Ok(reply) = cookie.reply() {
                if !reply.value.is_empty() {
                    return String::from_utf8_lossy(&reply.value).into_owned();
                }
            }
        }
        if let Ok(cookie) = conn.get_property(false, win, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 1024) {
            if let Ok(reply) = cookie.reply() {
                if !reply.value.is_empty() {
                    return String::from_utf8_lossy(&reply.value).into_owned();
                }
            }
        }
        String::new()
    }

    fn read_window_app_id(conn: &RustConnection, win: Window) -> String {
        if let Ok(cookie) = conn.get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256) {
            if let Ok(reply) = cookie.reply() {
                let parts: Vec<&[u8]> = reply
                    .value
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .collect();
                if let Some(last) = parts.last() {
                    return String::from_utf8_lossy(last).into_owned();
                }
            }
        }
        String::new()
    }

    fn read_transient_for(conn: &RustConnection, win: Window) -> Option<u32> {
        let reply = conn
            .get_property(false, win, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let mut iter = reply.value32()?;
        let p = iter.next()?;
        if p != 0 { Some(p) } else { None }
    }

    fn read_is_popup_type(conn: &RustConnection, atoms: &WmAtoms, win: Window) -> bool {
        let Some(reply) = conn
            .get_property(false, win, atoms.net_wm_window_type, AtomEnum::ATOM, 0, 8)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return false;
        };
        reply
            .value32()
            .map(|mut it| it.any(|a| atoms.is_popup_type(a)))
            .unwrap_or(false)
    }

    fn force_close_xwayland_window(conn: &RustConnection, atoms: &WmAtoms, win: Window) {
        let pid = conn
            .get_property(false, win, atoms.net_wm_pid, AtomEnum::CARDINAL, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()));
        if let Some(pid) = pid {
            if pid > 1 && pid <= i32::MAX as u32 && pid != std::process::id() {
                tracing::info!("XWayland ForceClose xid=0x{win:x} -> SIGTERM pid={pid}");
                unsafe {
                    if libc::kill(pid as libc::pid_t, libc::SIGTERM) == 0 {
                        return;
                    }
                }
            }
        }
        tracing::info!("XWayland ForceClose xid=0x{win:x} -> X11 kill_client");
        let _ = conn.kill_client(win);
        let _ = conn.flush();
    }

    fn send_wm_delete_or_kill(conn: &RustConnection, atoms: &WmAtoms, win: Window) {
        let supports_delete = conn
            .get_property(false, win, atoms.wm_protocols, AtomEnum::ATOM, 0, 32)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|mut it| it.any(|a| a == atoms.wm_delete_window)))
            .unwrap_or(false);
        if supports_delete {
            let ev = ClientMessageEvent {
                response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
                format: 32,
                sequence: 0,
                window: win,
                type_: atoms.wm_protocols,
                data: ClientMessageData::from([atoms.wm_delete_window, 0, 0, 0, 0]),
            };
            let _ = conn.send_event(false, win, EventMask::NO_EVENT, ev);
        } else {
            let _ = conn.kill_client(win);
        }
        let _ = conn.flush();
    }

    /// Returns `true` if `Xwayland` completed startup and the WM acquired
    /// `WM_S0` (so `Xwayland` took over accepting from `-listenfd`), or `false`
    /// if startup/WM initialization failed before `WM_S0` was acquired.
    fn run_xwayland_wm_session(
        mut child: Child,
        disp_r: OwnedFd,
        wm_comp: OwnedFd,
        wayland_socket_name: &str,
        event_tx: &mpsc::Sender<XWaylandEvent>,
        cmd_rx: &mpsc::Receiver<XWaylandCmd>,
        stop: &AtomicBool,
        local_stop: &AtomicBool,
    ) -> bool {
        let display_name = match read_display_fd(disp_r, Duration::from_secs(15), stop, local_stop)
        {
            Ok(d) => d,
            Err(e) => {
                tracing::error!("Xwayland startup failed: {e}");
                let _ = event_tx.send(XWaylandEvent::Disconnected);
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        };
        tracing::info!(
            "seam-xwayland active on DISPLAY={display_name} (rootless, bridged to WAYLAND_DISPLAY={wayland_socket_name})"
        );

        let wm_stream = UnixStream::from(wm_comp);
        let _ = wm_stream.set_nonblocking(false);
        let (stream, _) = match DefaultStream::from_unix_stream(wm_stream) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("Xwayland -wm DefaultStream wrap failed: {e}");
                let _ = event_tx.send(XWaylandEvent::Disconnected);
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        };
        let conn =
            match RustConnection::connect_to_stream_with_auth_info(stream, 0, Vec::new(), Vec::new())
            {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!("Xwayland -wm X11 connection failed: {e}");
                    let _ = event_tx.send(XWaylandEvent::Disconnected);
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
            };

        let root = conn.setup().roots[0].root;
        let atoms = match WmAtoms::intern(&conn) {
            Ok(a) => a,
            Err(e) => {
                tracing::error!("Xwayland WM intern atoms failed: {e}");
                let _ = event_tx.send(XWaylandEvent::Disconnected);
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        };

        // Redirect all subwindows for offscreen compositing (required by Xwayland -rootless).
        if let Err(e) = composite::redirect_subwindows(&conn, root, Redirect::MANUAL) {
            tracing::warn!("Xwayland CompositeRedirectSubwindows failed: {e}");
        }
        let _ = conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(
                EventMask::SUBSTRUCTURE_REDIRECT
                    | EventMask::SUBSTRUCTURE_NOTIFY
                    | EventMask::PROPERTY_CHANGE,
            ),
        );

        // Publish EWMH _NET_SUPPORTING_WM_CHECK so GTK/Qt/Electron apps detect a compliant WM.
        if let Ok(wm_win) = conn.generate_id() {
            let _ = conn.create_window(
                0,
                wm_win,
                root,
                -100,
                -100,
                1,
                1,
                0,
                WindowClass::INPUT_ONLY,
                0,
                &Default::default(),
            );
            let wm_bytes = wm_win.to_ne_bytes();
            let _ = conn.change_property(
                PropMode::REPLACE,
                root,
                atoms.net_supporting_wm_check,
                AtomEnum::WINDOW,
                32,
                1,
                &wm_bytes,
            );
            let _ = conn.change_property(
                PropMode::REPLACE,
                wm_win,
                atoms.net_supporting_wm_check,
                AtomEnum::WINDOW,
                32,
                1,
                &wm_bytes,
            );
            let _ = conn.change_property(
                PropMode::REPLACE,
                wm_win,
                atoms.net_wm_name,
                atoms.utf8_string,
                8,
                "seam-xwayland-wm".len() as u32,
                b"seam-xwayland-wm",
            );
            // Acquire the ICCCM WM_S0 selection. When Xwayland is launched with
            // both `-wm` and `-listenfd`, it defers accepting clients on the
            // `-listenfd` sockets until the WM takes ownership of `WM_S0`.
            let _ = conn.set_selection_owner(wm_win, atoms.wm_s0, x11rb::CURRENT_TIME);
            let supported: [u32; 13] = [
                atoms.net_supporting_wm_check,
                atoms.net_wm_name,
                atoms.net_wm_icon,
                atoms.net_active_window,
                atoms.net_wm_window_type,
                atoms.net_wm_state,
                atoms.net_wm_state_maximized_vert,
                atoms.net_wm_state_maximized_horz,
                atoms.net_wm_state_fullscreen,
                atoms.net_wm_state_hidden,
                atoms.net_wm_state_above,
                atoms.net_wm_state_below,
                atoms.net_wm_state_demands_attention,
            ];
            let sup_bytes: Vec<u8> = supported.iter().flat_map(|a| a.to_ne_bytes()).collect();
            let _ = conn.change_property(
                PropMode::REPLACE,
                root,
                atoms.net_supported,
                AtomEnum::ATOM,
                32,
                supported.len() as u32,
                &sup_bytes,
            );
        }
        let _ = conn.flush();

        let mut override_redirects: HashMap<u32, bool> = HashMap::new();
        let mut tracked_states: HashMap<u32, TrackedNetState> = HashMap::new();

        while !stop.load(Ordering::SeqCst) && !local_stop.load(Ordering::SeqCst) {
            if let Ok(Some(status)) = child.try_wait() {
                tracing::warn!("Xwayland exited ({status})");
                break;
            }

            // Handle commands from Wayland compositor thread.
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    XWaylandCmd::Resize { xid, w, h } => {
                        let _ = conn.configure_window(
                            xid,
                            &ConfigureWindowAux::new()
                                .width(w.max(1) as u32)
                                .height(h.max(1) as u32),
                        );
                        let _ = conn.flush();
                    }
                    XWaylandCmd::Focus { xid } => {
                        let _ = conn.set_input_focus(
                            InputFocus::POINTER_ROOT,
                            xid,
                            x11rb::CURRENT_TIME,
                        );
                        let _ = conn.configure_window(
                            xid,
                            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                        );
                        let xid_bytes = xid.to_ne_bytes();
                        let _ = conn.change_property(
                            PropMode::REPLACE,
                            root,
                            atoms.net_active_window,
                            AtomEnum::WINDOW,
                            32,
                            1,
                            &xid_bytes,
                        );
                        let _ = conn.flush();
                    }
                    XWaylandCmd::StateSync {
                        xid,
                        maximized,
                        fullscreen,
                    } => {
                        let mut list = read_net_wm_state_atoms(&conn, &atoms, xid);
                        apply_client_state_sync(&mut list, &atoms, maximized, fullscreen);
                        write_net_wm_state_atoms(&conn, &atoms, xid, &list);
                        let _ = conn.flush();
                        let prev_urgent = tracked_states.get(&xid).map(|s| s.urgent).unwrap_or(false);
                        let next = summarize_net_wm_state(&list, &atoms, prev_urgent);
                        tracked_states.insert(xid, next);
                    }
                    XWaylandCmd::Close { xid } => {
                        send_wm_delete_or_kill(&conn, &atoms, xid);
                    }
                    XWaylandCmd::ForceClose { xid } => {
                        force_close_xwayland_window(&conn, &atoms, xid);
                    }
                }
            }

            // Drain all pending X11 events without blocking.
            loop {
                match conn.poll_for_event() {
                    Ok(Some(ev)) => match ev {
                        Event::CreateNotify(e) => {
                            override_redirects.insert(e.window, e.override_redirect);
                        }
                        Event::MapRequest(e) => {
                            let _ = conn.change_window_attributes(
                                e.window,
                                &ChangeWindowAttributesAux::new()
                                    .event_mask(EventMask::PROPERTY_CHANGE),
                            );
                            let _ = conn.map_window(e.window);
                            let _ = conn.flush();
                        }
                        Event::ConfigureRequest(e) => {
                            let mut aux = ConfigureWindowAux::new().border_width(0);
                            if (u16::from(e.value_mask) & 0x01) != 0 {
                                aux = aux.x(e.x as i32);
                            }
                            if (u16::from(e.value_mask) & 0x02) != 0 {
                                aux = aux.y(e.y as i32);
                            }
                            if (u16::from(e.value_mask) & 0x04) != 0 {
                                aux = aux.width(e.width.max(1) as u32);
                            }
                            if (u16::from(e.value_mask) & 0x08) != 0 {
                                aux = aux.height(e.height.max(1) as u32);
                            }
                            let _ = conn.configure_window(e.window, &aux);
                            let _ = conn.flush();
                        }
                        Event::MapNotify(e) => {
                            let _ = conn.change_window_attributes(
                                e.window,
                                &ChangeWindowAttributesAux::new()
                                    .event_mask(EventMask::PROPERTY_CHANGE),
                            );
                            let or = e.override_redirect
                                || override_redirects.get(&e.window).copied().unwrap_or(false);
                            let geom = conn
                                .get_geometry(e.window)
                                .ok()
                                .and_then(|c| c.reply().ok());
                            let (x, y, w, h) = geom
                                .map(|g| (g.x as i32, g.y as i32, g.width.max(1), g.height.max(1)))
                                .unwrap_or((0, 0, 1, 1));
                            let title = read_window_title(&conn, &atoms, e.window);
                            let app_id = read_window_app_id(&conn, e.window);
                            let parent_xid = read_transient_for(&conn, e.window);
                            let is_popup = or || read_is_popup_type(&conn, &atoms, e.window);
                            let _ = event_tx.send(XWaylandEvent::WindowMapped {
                                xid: e.window,
                                override_redirect: or,
                                parent_xid,
                                x,
                                y,
                                w,
                                h,
                                title,
                                app_id,
                                is_popup,
                            });
                            if let Some((iw, ih, rgba)) = read_window_icon(&conn, &atoms, e.window) {
                                let _ = event_tx.send(XWaylandEvent::WindowIcon {
                                    xid: e.window,
                                    w: iw,
                                    h: ih,
                                    rgba,
                                });
                            }
                            let state_atoms = read_net_wm_state_atoms(&conn, &atoms, e.window);
                            let urgent = read_wm_hints_urgent(&conn, e.window);
                            let initial_state = summarize_net_wm_state(&state_atoms, &atoms, urgent);
                            for action in diff_net_state(TrackedNetState::default(), initial_state) {
                                let _ = event_tx.send(XWaylandEvent::WindowState {
                                    xid: e.window,
                                    action,
                                });
                            }
                            tracked_states.insert(e.window, initial_state);
                        }
                        Event::ClientMessage(e) => {
                            if e.type_ == atoms.wl_surface_id && e.format == 32 {
                                let surface_protocol_id = e.data.as_data32()[0];
                                if surface_protocol_id != 0 {
                                    let _ = event_tx.send(XWaylandEvent::PairSurface {
                                        xid: e.window,
                                        surface_protocol_id,
                                    });
                                }
                            } else if e.type_ == atoms.net_wm_state && e.format == 32 {
                                let data = e.data.as_data32();
                                let action = data[0];
                                let atom1 = data[1];
                                let atom2 = data[2];
                                let mut list = read_net_wm_state_atoms(&conn, &atoms, e.window);
                                apply_ewmh_state_change(&mut list, action, atom1);
                                apply_ewmh_state_change(&mut list, action, atom2);
                                write_net_wm_state_atoms(&conn, &atoms, e.window, &list);
                                let _ = conn.flush();
                                let prev = tracked_states.get(&e.window).copied().unwrap_or_default();
                                let next = summarize_net_wm_state(&list, &atoms, prev.urgent);
                                tracked_states.insert(e.window, next);
                                for act in diff_net_state(prev, next) {
                                    let _ = event_tx.send(XWaylandEvent::WindowState {
                                        xid: e.window,
                                        action: act,
                                    });
                                }
                            } else if e.type_ == atoms.wm_change_state && e.format == 32 {
                                let state_val = e.data.as_data32()[0];
                                if state_val == 3 || state_val == 1 {
                                    let minimize = state_val == 3;
                                    let mut list = read_net_wm_state_atoms(&conn, &atoms, e.window);
                                    apply_ewmh_state_change(
                                        &mut list,
                                        if minimize { 1 } else { 0 },
                                        atoms.net_wm_state_hidden,
                                    );
                                    write_net_wm_state_atoms(&conn, &atoms, e.window, &list);
                                    let _ = conn.flush();
                                    let prev_urgent = tracked_states
                                        .get(&e.window)
                                        .map(|s| s.urgent)
                                        .unwrap_or(false);
                                    tracked_states.insert(
                                        e.window,
                                        summarize_net_wm_state(&list, &atoms, prev_urgent),
                                    );
                                    let _ = event_tx.send(XWaylandEvent::WindowState {
                                        xid: e.window,
                                        action: WindowStateAction::SetMinimized(minimize),
                                    });
                                }
                            } else if e.type_ == atoms.net_active_window && e.format == 32 {
                                let _ = conn.configure_window(
                                    e.window,
                                    &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                                );
                                let xid_bytes = e.window.to_ne_bytes();
                                let _ = conn.change_property(
                                    PropMode::REPLACE,
                                    root,
                                    atoms.net_active_window,
                                    AtomEnum::WINDOW,
                                    32,
                                    1,
                                    &xid_bytes,
                                );
                                let _ = conn.flush();
                                let _ = event_tx.send(XWaylandEvent::WindowState {
                                    xid: e.window,
                                    action: WindowStateAction::Activate,
                                });
                            }
                        }
                        Event::ConfigureNotify(e) => {
                            let _ = event_tx.send(XWaylandEvent::WindowGeometry {
                                xid: e.window,
                                x: e.x as i32,
                                y: e.y as i32,
                                w: e.width.max(1),
                                h: e.height.max(1),
                            });
                        }
                        Event::PropertyNotify(e) => {
                            if e.atom == atoms.net_wm_name || e.atom == Atom::from(AtomEnum::WM_NAME)
                            {
                                let title = read_window_title(&conn, &atoms, e.window);
                                let _ = event_tx.send(XWaylandEvent::WindowTitle {
                                    xid: e.window,
                                    title,
                                });
                            } else if e.atom == atoms.net_wm_icon {
                                if let Some((iw, ih, rgba)) =
                                    read_window_icon(&conn, &atoms, e.window)
                                {
                                    let _ = event_tx.send(XWaylandEvent::WindowIcon {
                                        xid: e.window,
                                        w: iw,
                                        h: ih,
                                        rgba,
                                    });
                                }
                            } else if e.atom == atoms.net_wm_state {
                                let prev = tracked_states.get(&e.window).copied().unwrap_or_default();
                                let list = read_net_wm_state_atoms(&conn, &atoms, e.window);
                                let next = summarize_net_wm_state(&list, &atoms, prev.urgent);
                                tracked_states.insert(e.window, next);
                                for act in diff_net_state(prev, next) {
                                    let _ = event_tx.send(XWaylandEvent::WindowState {
                                        xid: e.window,
                                        action: act,
                                    });
                                }
                            } else if e.atom == Atom::from(AtomEnum::WM_HINTS) {
                                let prev = tracked_states.get(&e.window).copied().unwrap_or_default();
                                let urgent = read_wm_hints_urgent(&conn, e.window);
                                let mut next = prev;
                                next.urgent = urgent;
                                tracked_states.insert(e.window, next);
                                for act in diff_net_state(prev, next) {
                                    let _ = event_tx.send(XWaylandEvent::WindowState {
                                        xid: e.window,
                                        action: act,
                                    });
                                }
                            }
                        }
                        Event::UnmapNotify(e) => {
                            tracked_states.remove(&e.window);
                            let _ = event_tx.send(XWaylandEvent::WindowUnmapped { xid: e.window });
                        }
                        Event::DestroyNotify(e) => {
                            override_redirects.remove(&e.window);
                            tracked_states.remove(&e.window);
                            let _ = event_tx.send(XWaylandEvent::WindowUnmapped { xid: e.window });
                        }
                        _ => {}
                    },
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!("Xwayland WM connection error: {e}");
                        let _ = event_tx.send(XWaylandEvent::Disconnected);
                        let _ = child.kill();
                        let _ = child.wait();
                        return true;
                    }
                }
            }

            thread::sleep(Duration::from_millis(8));
        }

        let _ = event_tx.send(XWaylandEvent::Disconnected);
        let _ = child.kill();
        let _ = child.wait();
        tracing::info!("seam-xwayland stopped ({display_name})");
        true
    }

    /// Drains and closes any pending connections queued on the pre-bound X11
    /// listening sockets when no `Xwayland` child is running (e.g. after a
    /// spawn or pre-readiness startup failure), so stuck clients receive an
    /// immediate EOF and `poll()` returns to idle instead of spinning.
    fn drain_pending_connections(sockets: &X11ListenSockets) {
        for fd in [sockets.unix_fd.as_raw_fd(), sockets.abstract_fd.as_raw_fd()] {
            let orig_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if orig_flags < 0 {
                continue;
            }
            if orig_flags & libc::O_NONBLOCK == 0 {
                let _ = unsafe { libc::fcntl(fd, libc::F_SETFL, orig_flags | libc::O_NONBLOCK) };
            }
            loop {
                let accepted = unsafe {
                    libc::accept4(
                        fd,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                    )
                };
                if accepted >= 0 {
                    unsafe { libc::close(accepted) };
                } else {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
            }
            if orig_flags & libc::O_NONBLOCK == 0 {
                let _ = unsafe { libc::fcntl(fd, libc::F_SETFL, orig_flags) };
            }
        }
    }

    fn spawn_xwayland_process(
        sockets: &X11ListenSockets,
    ) -> std::io::Result<(Child, OwnedFd, OwnedFd, OwnedFd)> {
        let (wl_comp, wl_child) = socketpair_cloexec()?;
        let (wm_comp, wm_child) = socketpair_cloexec()?;
        let (disp_r, disp_w) = pipe_cloexec()?;

        let unix_raw = sockets.unix_fd.as_raw_fd();
        let abs_raw = sockets.abstract_fd.as_raw_fd();
        let wl_child_raw = wl_child.as_raw_fd();
        let wm_child_raw = wm_child.as_raw_fd();
        let disp_w_raw = disp_w.as_raw_fd();

        let mut cmd = Command::new("Xwayland");
        cmd.args([
            &sockets.display_name,
            "-rootless",
            "-noreset",
            "-terminate",
            "-listenfd",
            &unix_raw.to_string(),
            "-listenfd",
            &abs_raw.to_string(),
            "-displayfd",
            &disp_w_raw.to_string(),
            "-wm",
            &wm_child_raw.to_string(),
        ])
        .env("WAYLAND_SOCKET", wl_child_raw.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());

        // SAFETY: only async-signal-safe `fcntl` calls to clear FD_CLOEXEC on
        // the five fds intentionally inherited by Xwayland.
        unsafe {
            cmd.pre_exec(move || {
                for fd in [unix_raw, abs_raw, wl_child_raw, wm_child_raw, disp_w_raw] {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }

        let child = cmd.spawn().map_err(|e| {
            std::io::Error::new(
                e.kind(),
                format!("failed to spawn Xwayland (is xwayland installed?): {e}"),
            )
        })?;
        // Close child-side ends in parent immediately; listen sockets stay open
        // in parent so we can re-arm if Xwayland later exits.
        drop(wl_child);
        drop(wm_child);
        drop(disp_w);

        Ok((child, wl_comp, wm_comp, disp_r))
    }

    fn run_lazy_xwayland_loop(
        sockets: X11ListenSockets,
        wayland_socket_name: String,
        display_slot: Arc<Mutex<Option<String>>>,
        event_tx: mpsc::Sender<XWaylandEvent>,
        cmd_rx: mpsc::Receiver<XWaylandCmd>,
        stop: Arc<AtomicBool>,
        local_stop: Arc<AtomicBool>,
    ) {
        struct DisplaySlotGuard(Arc<Mutex<Option<String>>>);
        impl Drop for DisplaySlotGuard {
            fn drop(&mut self) {
                if let Ok(mut g) = self.0.lock() {
                    *g = None;
                }
            }
        }
        let _display_guard = DisplaySlotGuard(display_slot);

        tracing::info!(
            "seam-xwayland armed (lazy) on DISPLAY={} (bridged to WAYLAND_DISPLAY={wayland_socket_name})",
            sockets.display_name
        );

        let unix_raw = sockets.unix_fd.as_raw_fd();
        let abs_raw = sockets.abstract_fd.as_raw_fd();

        while !stop.load(Ordering::SeqCst) && !local_stop.load(Ordering::SeqCst) {
            // Drain stale WM commands while Xwayland is dormant.
            while cmd_rx.try_recv().is_ok() {}

            let mut pfds = [
                libc::pollfd {
                    fd: unix_raw,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: abs_raw,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 50) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                tracing::warn!("Xwayland lazy poll error: {err}");
                thread::sleep(Duration::from_millis(100));
                continue;
            }
            if rc == 0 {
                continue;
            }
            if (pfds[0].revents | pfds[1].revents) & libc::POLLIN == 0 {
                continue;
            }

            tracing::info!(
                "X11 client connected to DISPLAY={}; lazily spawning Xwayland",
                sockets.display_name
            );
            let started = Instant::now();
            match spawn_xwayland_process(&sockets) {
                Ok((child, wl_comp, wm_comp, disp_r)) => {
                    if event_tx
                        .send(XWaylandEvent::Connected(UnixStream::from(wl_comp)))
                        .is_err()
                    {
                        let mut child = child;
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    let became_ready = run_xwayland_wm_session(
                        child,
                        disp_r,
                        wm_comp,
                        &wayland_socket_name,
                        &event_tx,
                        &cmd_rx,
                        &stop,
                        &local_stop,
                    );
                    if !became_ready {
                        drain_pending_connections(&sockets);
                    }
                    if !stop.load(Ordering::SeqCst)
                        && !local_stop.load(Ordering::SeqCst)
                        && started.elapsed() < Duration::from_secs(1)
                    {
                        thread::sleep(Duration::from_millis(250));
                    }
                }
                Err(e) => {
                    tracing::error!("lazy Xwayland spawn failed: {e}");
                    drain_pending_connections(&sockets);
                    if e.kind() == std::io::ErrorKind::NotFound {
                        break;
                    }
                    thread::sleep(Duration::from_millis(500));
                }
            }
        }
    }

    /// Arms lazy on-demand `Xwayland -rootless` activation by pre-binding
    /// `/tmp/.X11-unix/X<n>` (filesystem + abstract) and spawning the background
    /// activator / X11 WM thread.
    ///
    /// No `Xwayland` process is launched until an X11 client actually connects
    /// to the allocated `DISPLAY=:<n>`. When activated, an
    /// `XWaylandEvent::Connected(UnixStream)` event is emitted on `event_rx`
    /// (strictly ordered with `WindowMapped` / `Disconnected`) so the Wayland
    /// compositor loop inserts the client into `DisplayHandle`.
    pub fn spawn_xwayland_bridge(
        wayland_socket_name: String,
        stop: Arc<AtomicBool>,
    ) -> std::io::Result<XWaylandBridge> {
        let sockets = bind_x11_listen_sockets()?;
        let display_name = Arc::new(Mutex::new(Some(sockets.display_name.clone())));
        let display_slot = display_name.clone();
        let (event_tx, event_rx) = mpsc::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let local_stop = Arc::new(AtomicBool::new(false));
        let local_stop_w = local_stop.clone();

        let wm_join = thread::Builder::new()
            .name("seam-xwayland-wm".into())
            .spawn(move || {
                run_lazy_xwayland_loop(
                    sockets,
                    wayland_socket_name,
                    display_slot,
                    event_tx,
                    cmd_rx,
                    stop,
                    local_stop_w,
                );
            })?;

        Ok(XWaylandBridge {
            event_rx,
            cmd_tx,
            display_name,
            local_stop,
            wm_join: Some(wm_join),
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parse_display_fd_output_validates_digits() {
            assert_eq!(parse_display_fd_output(b"0\n"), Some(":0".into()));
            assert_eq!(parse_display_fd_output(b"12\r\n"), Some(":12".into()));
            assert_eq!(parse_display_fd_output(b""), None);
            assert_eq!(parse_display_fd_output(b":0\n"), None);
            assert_eq!(parse_display_fd_output(b"abc\n"), None);
        }

        #[test]
        fn bind_x11_listen_sockets_allocates_distinct_displays_and_cleans_up() {
            let s1 = bind_x11_listen_sockets().expect("bind first lazy X11 socket");
            assert!(s1.display_name.starts_with(':'));
            assert!(s1.lock_path.exists());
            assert!(s1.sock_path.exists());

            let s2 = bind_x11_listen_sockets().expect("bind second lazy X11 socket");
            assert_ne!(s1.display_name, s2.display_name);
            assert!(s2.lock_path.exists());
            assert!(s2.sock_path.exists());

            // Connecting an X11 client must wake poll(POLLIN) on unix_fd without
            // needing accept() yet.
            let mut client =
                UnixStream::connect(&s1.sock_path).expect("connect to pre-bound X11 socket");
            let mut pfd = libc::pollfd {
                fd: s1.unix_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
            assert_eq!(rc, 1);
            assert_ne!(pfd.revents & libc::POLLIN, 0);

            // Draining pending connections on startup failure must clear POLLIN
            // and deliver EOF to the queued client.
            drain_pending_connections(&s1);
            pfd.revents = 0;
            let rc = unsafe { libc::poll(&mut pfd, 1, 10) };
            assert_eq!(rc, 0);
            let mut buf = [0u8; 8];
            assert_eq!(std::io::Read::read(&mut client, &mut buf).unwrap(), 0);

            let lock1 = s1.lock_path.clone();
            let sock1 = s1.sock_path.clone();
            drop(s1);
            drop(s2);
            assert!(!lock1.exists());
            assert!(!sock1.exists());
        }

        fn dummy_atoms() -> WmAtoms {
            WmAtoms {
                wl_surface_id: 1,
                wm_s0: 27,
                net_wm_name: 2,
                utf8_string: 3,
                wm_protocols: 4,
                wm_delete_window: 5,
                net_wm_pid: 6,
                net_wm_window_type: 7,
                net_wm_window_type_menu: 8,
                net_wm_window_type_popup_menu: 9,
                net_wm_window_type_dropdown_menu: 10,
                net_wm_window_type_tooltip: 11,
                net_wm_window_type_combo: 12,
                net_supporting_wm_check: 14,
                net_supported: 15,
                net_active_window: 16,
                net_wm_icon: 17,
                wm_change_state: 18,
                net_wm_state: 19,
                net_wm_state_maximized_vert: 20,
                net_wm_state_maximized_horz: 21,
                net_wm_state_fullscreen: 22,
                net_wm_state_hidden: 23,
                net_wm_state_above: 24,
                net_wm_state_below: 25,
                net_wm_state_demands_attention: 26,
            }
        }

        #[test]
        fn ewmh_state_change_add_remove_toggle() {
            let mut list = vec![];
            apply_ewmh_state_change(&mut list, 1, 22);
            apply_ewmh_state_change(&mut list, 1, 22); // idempotent add
            assert_eq!(list, vec![22]);
            apply_ewmh_state_change(&mut list, 2, 22); // toggle off
            assert!(list.is_empty());
            apply_ewmh_state_change(&mut list, 2, 22); // toggle on
            assert_eq!(list, vec![22]);
            apply_ewmh_state_change(&mut list, 0, 22); // remove
            assert!(list.is_empty());
            apply_ewmh_state_change(&mut list, 1, 0); // zero atom ignored
            assert!(list.is_empty());
        }

        #[test]
        fn client_state_sync_preserves_other_atoms() {
            let atoms = dummy_atoms();
            let mut list = vec![atoms.net_wm_state_above, atoms.net_wm_state_fullscreen];
            apply_client_state_sync(&mut list, &atoms, true, false);
            assert!(list.contains(&atoms.net_wm_state_above));
            assert!(list.contains(&atoms.net_wm_state_maximized_vert));
            assert!(list.contains(&atoms.net_wm_state_maximized_horz));
            assert!(!list.contains(&atoms.net_wm_state_fullscreen));

            apply_client_state_sync(&mut list, &atoms, false, true);
            assert!(list.contains(&atoms.net_wm_state_above));
            assert!(!list.contains(&atoms.net_wm_state_maximized_vert));
            assert!(!list.contains(&atoms.net_wm_state_maximized_horz));
            assert!(list.contains(&atoms.net_wm_state_fullscreen));
        }

        #[test]
        fn diff_net_state_emits_only_changed_actions() {
            let prev = TrackedNetState::default();
            let next = TrackedNetState {
                maximized: true,
                fullscreen: true,
                hidden: false,
                level: 1,
                demands_attention: false,
                urgent: true,
            };
            let actions = diff_net_state(prev, next);
            assert!(actions.contains(&WindowStateAction::SetMaximized(Some(true))));
            assert!(actions.contains(&WindowStateAction::SetFullscreen(Some(true))));
            assert!(actions.contains(&WindowStateAction::SetLevel(1)));
            assert!(actions.contains(&WindowStateAction::RequestAttention(false)));
            assert_eq!(actions.len(), 4);
            assert!(diff_net_state(next, next).is_empty());
        }
    }
}

pub use imp::{spawn_xwayland_bridge, XWaylandBridge, XWaylandCmd, XWaylandEvent};
