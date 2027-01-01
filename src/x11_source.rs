use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Read, Write};
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wlcast_atlas::{AtlasSnapshot, SlackShelfAtlas};
use wlcast_proto::{
    fnv1a64, split_bulk_s2c, AtlasSlot, BulkAssembler, BulkKind, C2S, S2C, WindowKind, WindowMeta,
    WindowMetaPatch, WindowStateAction,
};
use x11rb::connection::Connection;
use x11rb::protocol::composite::{self, Redirect};
use x11rb::protocol::damage::{self, ReportLevel};
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConfigureWindowAux,
    ConnectionExt, EventMask, ImageFormat, InputFocus, MapState, Pixmap, StackMode, Window,
    WindowClass,
};
use x11rb::protocol::xtest;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::source::WindowSource;

#[derive(Debug, Clone, Copy)]
struct Atoms {
    net_wm_name: Atom,
    net_wm_icon: Atom,
    net_wm_pid: Atom,
    net_active_window: Atom,
    utf8_string: Atom,
    wm_state: Atom,
    wm_protocols: Atom,
    wm_delete_window: Atom,
    net_wm_window_type: Atom,
    type_dock: Atom,
    type_desktop: Atom,
    type_menu: Atom,
    type_dropdown_menu: Atom,
    type_popup_menu: Atom,
    type_tooltip: Atom,
    xembed_info: Atom,
    motif_wm_hints: Atom,
    net_wm_moveresize: Atom,
    wm_change_state: Atom,
    net_wm_state: Atom,
    net_wm_state_maximized_horz: Atom,
    net_wm_state_maximized_vert: Atom,
    net_wm_state_fullscreen: Atom,
    net_wm_state_hidden: Atom,
    net_wm_state_above: Atom,
    net_wm_state_below: Atom,
    net_wm_state_demands_attention: Atom,
}

impl Atoms {
    fn intern(conn: &RustConnection) -> Result<Self, String> {
        let intern = |name: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, name)
                .map_err(|e| format!("intern_atom send failed: {e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("intern_atom reply failed: {e}"))
        };
        Ok(Self {
            net_wm_name: intern(b"_NET_WM_NAME")?,
            net_wm_icon: intern(b"_NET_WM_ICON")?,
            net_wm_pid: intern(b"_NET_WM_PID")?,
            net_active_window: intern(b"_NET_ACTIVE_WINDOW")?,
            utf8_string: intern(b"UTF8_STRING")?,
            wm_state: intern(b"WM_STATE")?,
            wm_protocols: intern(b"WM_PROTOCOLS")?,
            wm_delete_window: intern(b"WM_DELETE_WINDOW")?,
            net_wm_window_type: intern(b"_NET_WM_WINDOW_TYPE")?,
            type_dock: intern(b"_NET_WM_WINDOW_TYPE_DOCK")?,
            type_desktop: intern(b"_NET_WM_WINDOW_TYPE_DESKTOP")?,
            type_menu: intern(b"_NET_WM_WINDOW_TYPE_MENU")?,
            type_dropdown_menu: intern(b"_NET_WM_WINDOW_TYPE_DROPDOWN_MENU")?,
            type_popup_menu: intern(b"_NET_WM_WINDOW_TYPE_POPUP_MENU")?,
            type_tooltip: intern(b"_NET_WM_WINDOW_TYPE_TOOLTIP")?,
            xembed_info: intern(b"_XEMBED_INFO")?,
            motif_wm_hints: intern(b"_MOTIF_WM_HINTS")?,
            net_wm_moveresize: intern(b"_NET_WM_MOVERESIZE")?,
            wm_change_state: intern(b"WM_CHANGE_STATE")?,
            net_wm_state: intern(b"_NET_WM_STATE")?,
            net_wm_state_maximized_horz: intern(b"_NET_WM_STATE_MAXIMIZED_HORZ")?,
            net_wm_state_maximized_vert: intern(b"_NET_WM_STATE_MAXIMIZED_VERT")?,
            net_wm_state_fullscreen: intern(b"_NET_WM_STATE_FULLSCREEN")?,
            net_wm_state_hidden: intern(b"_NET_WM_STATE_HIDDEN")?,
            net_wm_state_above: intern(b"_NET_WM_STATE_ABOVE")?,
            net_wm_state_below: intern(b"_NET_WM_STATE_BELOW")?,
            net_wm_state_demands_attention: intern(b"_NET_WM_STATE_DEMANDS_ATTENTION")?,
        })
    }
}

struct TrackedWindow {
    meta: WindowMeta,
    /// The actual application window (may differ from the tracked root-child
    /// `win_id` when a reparenting WM like Openbox wraps it in a frame window).
    client_win: Window,
    override_redirect: bool,
    root_x: i16,
    root_y: i16,
    damage: Option<damage::Damage>,
    pixmap: Option<(Pixmap, u16, u16)>,
    icon: Option<(u16, u16, Vec<u8>)>,
    has_desktop_icon: bool,
    /// Tracked EWMH stacking level (-1 = below, 0 = normal, 1 = above) to avoid races on TOGGLE.
    window_level: i8,
    dirty: bool,
    last_capture: Instant,
}

#[derive(Clone)]
struct TrayItem {
    id: String,
    title: String,
    tooltip: String,
    icon_w: u16,
    icon_h: u16,
    icon_rgba: Vec<u8>,
}

/// Real Linux rootless multi-window source backed by X11 Composite + XDamage + XTest.
/// Works seamlessly with Xvfb, Xwayland, or Xorg inside unprivileged containers.
pub struct X11CompositeSource {
    conn: RustConnection,
    display_name: String,
    root: Window,
    screen_w: u16,
    screen_h: u16,
    scale: f32,
    atoms: Atoms,
    atlas: SlackShelfAtlas,
    atlas_rgba: Vec<u8>,
    windows: HashMap<u32, TrackedWindow>,
    /// Maps reparented child `client_win` -> tracked root-child frame `win_id`.
    client_to_frame: HashMap<u32, u32>,
    damage_to_win: HashMap<damage::Damage, u32>,
    last_pointer: HashMap<u32, (f32, f32)>,
    client_resize_until: HashMap<u32, Instant>,
    client_focus_until: HashMap<u32, Instant>,
    client_state_sync_until: HashMap<u32, Instant>,
    focused_window: Option<u32>,
    hidden_windows: HashSet<u32>,
    clip_rx: Receiver<ClipboardEvent>,
    clip_set_tx: Sender<ClipboardCmd>,
    ime_restore_gen: Arc<AtomicU64>,
    ime_saved_clip: Arc<Mutex<Option<String>>>,
    notify_sock: Option<UdpSocket>,
    tray_sock: Option<UdpSocket>,
    tray_items: HashMap<String, TrayItem>,
    tray_menus: HashMap<String, Vec<wlcast_proto::TrayMenuItem>>,
    xembed_tray_wins: HashMap<String, Window>,
    desktop_icon_cache: HashMap<String, Option<(u16, u16, Vec<u8>)>>,
    last_xembed_scan: Instant,
    bulk_rx: BulkAssembler,
    next_transfer_id: u32,
    last_epoch: u32,
    frame_dirty: bool,
}

enum ClipboardEvent {
    Text(String),
    ImagePng(Vec<u8>),
}

enum ClipboardCmd {
    SetText(String),
    SuppressText(String),
    SetImagePng(Vec<u8>),
    SetUriList(String),
    ResetDedup,
}

impl X11CompositeSource {
    pub fn connect(
        display: Option<&str>,
        atlas_w: u16,
        atlas_h: u16,
        scale: f32,
    ) -> Result<Self, String> {
        let scale = if scale.is_finite() {
            scale.clamp(0.25, 4.0)
        } else {
            1.0
        };
        let (conn, screen_num) = RustConnection::connect(display)
            .map_err(|e| format!("X11 connect({display:?}) failed: {e}"))?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let screen_w = screen.width_in_pixels;
        let screen_h = screen.height_in_pixels;

        // Verify required X11 extensions.
        let comp_ver = composite::query_version(&conn, 0, 4)
            .map_err(|e| format!("composite query_version failed: {e}"))?
            .reply()
            .map_err(|e| format!("composite reply failed: {e}"))?;
        let dmg_ver = damage::query_version(&conn, 1, 1)
            .map_err(|e| format!("damage query_version failed: {e}"))?
            .reply()
            .map_err(|e| format!("damage reply failed: {e}"))?;
        let xtest_ver = xtest::get_version(&conn, 2, 2)
            .map_err(|e| format!("xtest get_version failed: {e}"))?
            .reply()
            .map_err(|e| format!("xtest reply failed: {e}"))?;

        let disp = display.unwrap_or("$DISPLAY");
        tracing::info!(
            "X11 connected (display={disp}, root=0x{root:x}, {}x{}): Composite {}.{}, Damage {}.{}, XTest {}.{}",
            screen.width_in_pixels,
            screen.height_in_pixels,
            comp_ver.major_version,
            comp_ver.minor_version,
            dmg_ver.major_version,
            dmg_ver.minor_version,
            xtest_ver.major_version,
            xtest_ver.minor_version,
        );

        // Redirect all child windows (normal toplevels + override-redirect popups/menus) to offscreen pixmaps.
        // Use Redirect::AUTOMATIC (not MANUAL) so Xorg continues compositing windows onto root:
        // restarting seam-server never initializes backing pixmaps from a blank root background,
        // and coexisting screen-capture tools (e.g. Selkies / x11vnc) continue to see real frames.
        composite::redirect_subwindows(&conn, root, Redirect::AUTOMATIC)
            .map_err(|e| format!("composite redirect_subwindows failed: {e}"))?;

        // Subscribe to window lifecycle events on root.
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::SUBSTRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE),
        )
        .map_err(|e| format!("root change_window_attributes failed: {e}"))?;

        let atoms = Atoms::intern(&conn)?;
        let _ = conn.flush();

        let atlas = SlackShelfAtlas::new(atlas_w, atlas_h, Duration::from_secs(5));
        let atlas_rgba = vec![24u8; atlas_w as usize * atlas_h as usize * 4];
        let display_name = display
            .map(String::from)
            .or_else(|| std::env::var("DISPLAY").ok())
            .unwrap_or_else(|| ":0".to_string());
        let (clip_rx, clip_set_tx) = spawn_x11_clipboard_worker(display_name.clone());
        let notify_sock = UdpSocket::bind("127.0.0.1:58189")
            .and_then(|s| {
                s.set_nonblocking(true)?;
                Ok(s)
            })
            .ok();
        let tray_sock = UdpSocket::bind("127.0.0.1:0")
            .and_then(|s| {
                s.set_nonblocking(true)?;
                Ok(s)
            })
            .ok();
        if let Some(ref s) = tray_sock {
            if let Ok(local) = s.local_addr() {
                tracing::info!("SNI tray subscriber bound on {local}");
            }
            let _ = s.send_to(b"sync", "127.0.0.1:58191");
        }

        let mut src = Self {
            conn,
            display_name,
            root,
            screen_w,
            screen_h,
            scale,
            atoms,
            atlas,
            atlas_rgba,
            windows: HashMap::new(),
            client_to_frame: HashMap::new(),
            damage_to_win: HashMap::new(),
            last_pointer: HashMap::new(),
            client_resize_until: HashMap::new(),
            client_focus_until: HashMap::new(),
            client_state_sync_until: HashMap::new(),
            focused_window: None,
            hidden_windows: HashSet::new(),
            clip_rx,
            clip_set_tx,
            ime_restore_gen: Arc::new(AtomicU64::new(0)),
            ime_saved_clip: Arc::new(Mutex::new(None)),
            notify_sock,
            tray_sock,
            tray_items: HashMap::new(),
            tray_menus: HashMap::new(),
            xembed_tray_wins: HashMap::new(),
            desktop_icon_cache: HashMap::new(),
            last_xembed_scan: Instant::now() - Duration::from_secs(10),
            bulk_rx: BulkAssembler::default(),
            next_transfer_id: 1,
            last_epoch: 0,
            frame_dirty: true,
        };

        src.scan_existing_windows();
        let mut init_tray_events = Vec::new();
        src.scan_xembed_tray(&mut init_tray_events);
        Ok(src)
    }

    fn scan_existing_windows(&mut self) {
        let Ok(cookie) = self.conn.query_tree(self.root) else {
            return;
        };
        let Ok(tree) = cookie.reply() else {
            return;
        };
        let now = Instant::now();
        let mut dummy_events = Vec::new();
        for xwin in tree.children {
            self.try_track_window(xwin, now, &mut dummy_events);
        }
        let _ = self.conn.flush();
    }

    fn try_track_window(&mut self, xwin: Window, now: Instant, events: &mut Vec<S2C>) -> bool {
        if self.windows.contains_key(&xwin) {
            return false;
        }
        let Ok(attr_cookie) = self.conn.get_window_attributes(xwin) else {
            return false;
        };
        let Ok(geom_cookie) = self.conn.get_geometry(xwin) else {
            return false;
        };
        let (Ok(attr), Ok(geom)) = (attr_cookie.reply(), geom_cookie.reply()) else {
            return false;
        };

        if attr.class == WindowClass::INPUT_ONLY || attr.map_state != MapState::VIEWABLE {
            return false;
        }
        if geom.width <= 1 || geom.height <= 1 {
            return false;
        }

        let (aw, ah) = self.atlas.dimensions();
        let w = geom.width.min(aw);
        let h = geom.height.min(ah);

        // Unwrap reparenting WM frames (e.g. Openbox) to inspect the real client window.
        let client_win = if attr.override_redirect {
            xwin
        } else {
            self.find_client_window(xwin, 0)
        };

        // Skip desktop backgrounds and dock/panel bars (e.g. tint2).
        if self.is_ignored_window_type(xwin)
            || (client_win != xwin && self.is_ignored_window_type(client_win))
        {
            return false;
        }

        let title = {
            let t = self.read_window_title(client_win);
            if t.is_empty() && client_win != xwin {
                self.read_window_title(xwin)
            } else {
                t
            }
        };
        let app_id = {
            let c = self.read_wm_class(client_win);
            if c.is_empty() && client_win != xwin {
                self.read_wm_class(xwin)
            } else {
                c
            }
        };
        let mut parent_id = self
            .read_transient_for(client_win)
            .or_else(|| (client_win != xwin).then(|| self.read_transient_for(xwin)).flatten());
        let kind = self.detect_window_kind(client_win, attr.override_redirect, parent_id);
        if parent_id.is_none()
            && matches!(kind, WindowKind::Popup | WindowKind::Menu | WindowKind::Tooltip)
        {
            parent_id = self.infer_popup_parent(geom.x, geom.y);
        }

        // Subscribe to property & structure events on this window (and reparented client).
        let _ = self.conn.change_window_attributes(
            xwin,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY),
        );
        if client_win != xwin {
            let _ = self.conn.change_window_attributes(
                client_win,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            );
            self.client_to_frame.insert(client_win, xwin);
        }

        // Create XDamage tracker for this window.
        let dmg_id = self.conn.generate_id().ok();
        let damage = dmg_id.and_then(|id| {
            damage::create(&self.conn, id, xwin, ReportLevel::NON_EMPTY)
                .ok()
                .map(|_| {
                    self.damage_to_win.insert(id, xwin);
                    id
                })
        });

        let (raw_rel_x, raw_rel_y) = if let Some(pid) = parent_id {
            if let Some(parent) = self.windows.get(&pid) {
                (
                    geom.x as i32 - parent.root_x as i32,
                    geom.y as i32 - parent.root_y as i32,
                )
            } else {
                ((geom.x as i32).max(40), (geom.y as i32).max(40))
            }
        } else {
            ((geom.x as i32).max(40), (geom.y as i32).max(40))
        };
        let (rel_x, rel_y) = (
            scale_x11_offset(raw_rel_x, self.scale),
            scale_x11_offset(raw_rel_y, self.scale),
        );

        let decorated = if attr.override_redirect {
            false
        } else {
            self.read_window_decorated(client_win)
        };
        let meta = WindowMeta {
            win_id: xwin,
            kind,
            parent_id,
            rel_x,
            rel_y,
            w,
            h,
            scale: self.scale,
            title: if title.is_empty() {
                if app_id.is_empty() {
                    format!("X11 Window 0x{xwin:x}")
                } else {
                    app_id.clone()
                }
            } else {
                title
            },
            app_id,
            accept_focus: !attr.override_redirect,
            input_region: None,
            decorated,
        };

        let layout_changed = match self.atlas.upsert_window(xwin, w, h, now) {
            Ok(changed) => changed,
            Err(e) => {
                tracing::warn!("atlas upsert xwin=0x{xwin:x} ({w}x{h}) failed: {e}");
                false
            }
        };

        tracing::info!(
            "X11 window tracked: id=0x{xwin:x} kind={:?} parent={:?} title={:?} geom=({},{},{}x{}) rel=({},{}) override_redirect={}",
            meta.kind,
            meta.parent_id,
            meta.title,
            geom.x,
            geom.y,
            w,
            h,
            rel_x,
            rel_y,
            attr.override_redirect
        );

        let (icon, has_desktop_icon) = if !attr.override_redirect {
            if let Some(dicon) = self.lookup_desktop_icon_cached(&meta.app_id) {
                (Some(dicon), true)
            } else {
                let xicon = self
                    .read_window_icon(client_win)
                    .or_else(|| (client_win != xwin).then(|| self.read_window_icon(xwin)).flatten());
                (xicon, false)
            }
        } else {
            (None, false)
        };

        let (initial_actions, window_level) = if !attr.override_redirect {
            self.initial_window_state_actions(client_win)
        } else {
            (Vec::new(), 0)
        };

        events.push(S2C::WindowCreate(meta.clone()));
        if let Some((iw, ih, ref rgba)) = icon {
            events.push(S2C::WindowIcon {
                win_id: xwin,
                width: iw,
                height: ih,
                rgba: rgba.clone(),
            });
        }
        for action in initial_actions {
            events.push(S2C::WindowState {
                win_id: xwin,
                action,
            });
        }
        if !attr.override_redirect {
            // A newly mapped toplevel/dialog may be stacked above the previously focused window
            // by the X11 server or WM; invalidate cached focus so the next click raises if needed.
            self.focused_window = None;
        }
        self.windows.insert(
            xwin,
            TrackedWindow {
                meta,
                client_win,
                override_redirect: attr.override_redirect,
                root_x: geom.x,
                root_y: geom.y,
                damage,
                pixmap: None,
                icon,
                has_desktop_icon,
                window_level,
                dirty: true,
                last_capture: now - Duration::from_secs(1),
            },
        );
        layout_changed
    }

    fn read_net_wm_states(&self, xwin: Window) -> Vec<Atom> {
        self.conn
            .get_property(false, xwin, self.atoms.net_wm_state, AtomEnum::ATOM, 0, 32)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_default()
    }

    fn initial_window_state_actions(&self, client_win: Window) -> (Vec<WindowStateAction>, i8) {
        let states = self.read_net_wm_states(client_win);
        let mut actions = Vec::new();
        let is_fs = states.contains(&self.atoms.net_wm_state_fullscreen);
        let is_max = states.contains(&self.atoms.net_wm_state_maximized_horz)
            || states.contains(&self.atoms.net_wm_state_maximized_vert);
        let level = if states.contains(&self.atoms.net_wm_state_above) {
            1
        } else if states.contains(&self.atoms.net_wm_state_below) {
            -1
        } else {
            0
        };
        if level != 0 {
            actions.push(WindowStateAction::SetLevel(level));
        }
        if is_fs {
            actions.push(WindowStateAction::SetFullscreen(Some(true)));
        } else if is_max {
            actions.push(WindowStateAction::SetMaximized(Some(true)));
        }
        (actions, level)
    }

    fn has_wm_state(&self, xwin: Window) -> bool {
        self.conn
            .get_property(false, xwin, self.atoms.wm_state, AtomEnum::ANY, 0, 2)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.value_len > 0)
    }

    fn find_client_window(&self, xwin: Window, depth: u8) -> Window {
        if self.has_wm_state(xwin) || depth >= 4 {
            return xwin;
        }
        let Ok(cookie) = self.conn.query_tree(xwin) else {
            return xwin;
        };
        let Ok(tree) = cookie.reply() else {
            return xwin;
        };
        for &child in &tree.children {
            if self.has_wm_state(child) {
                return child;
            }
        }
        for &child in &tree.children {
            let found = self.find_client_window(child, depth + 1);
            if found != child && self.has_wm_state(found) {
                return found;
            }
        }
        xwin
    }

    fn is_ignored_window_type(&self, xwin: Window) -> bool {
        let Ok(cookie) = self.conn.get_property(
            false,
            xwin,
            self.atoms.net_wm_window_type,
            AtomEnum::ATOM,
            0,
            8,
        ) else {
            return false;
        };
        let Ok(reply) = cookie.reply() else {
            return false;
        };
        let Some(mut atoms) = reply.value32() else {
            return false;
        };
        atoms.any(|a| a == self.atoms.type_dock || a == self.atoms.type_desktop)
    }

    fn infer_popup_parent(&self, px: i16, py: i16) -> Option<u32> {
        if let Some(fid) = self.focused_window {
            if let Some(tw) = self.windows.get(&fid) {
                if !tw.override_redirect {
                    return Some(fid);
                }
            }
        }
        // Fallback: pick the non-override-redirect window closest to (px, py).
        self.windows
            .iter()
            .filter(|(_, tw)| !tw.override_redirect)
            .min_by_key(|(_, tw)| {
                let cx = tw.root_x as i32 + tw.meta.w as i32 / 2;
                let cy = tw.root_y as i32 + tw.meta.h as i32 / 2;
                let dx = px as i32 - cx;
                let dy = py as i32 - cy;
                dx * dx + dy * dy
            })
            .map(|(&id, _)| id)
    }

    fn untrack_window(&mut self, xwin: Window, now: Instant, events: &mut Vec<S2C>) -> bool {
        let Some(tw) = self.windows.remove(&xwin) else {
            return false;
        };
        if tw.client_win != xwin {
            self.client_to_frame.remove(&tw.client_win);
        }
        if self.focused_window == Some(xwin) {
            self.focused_window = None;
        }
        if let Some(dmg) = tw.damage {
            self.damage_to_win.remove(&dmg);
            let _ = damage::destroy(&self.conn, dmg);
        }
        if let Some((pix, _, _)) = tw.pixmap {
            let _ = self.conn.free_pixmap(pix);
        }
        self.last_pointer.remove(&xwin);
        self.client_resize_until.remove(&xwin);
        self.client_focus_until.remove(&xwin);
        self.client_state_sync_until.remove(&xwin);
        self.hidden_windows.remove(&xwin);
        tracing::info!("X11 window removed: id=0x{xwin:x} title={:?}", tw.meta.title);
        events.push(S2C::WindowDestroy { win_id: xwin });
        self.atlas.hide_window(xwin, now)
    }

    fn read_window_title(&self, xwin: Window) -> String {
        if let Some(s) = self.read_string_prop(xwin, self.atoms.net_wm_name, self.atoms.utf8_string)
        {
            if !s.is_empty() {
                return s;
            }
        }
        self.read_string_prop(xwin, AtomEnum::WM_NAME.into(), AtomEnum::STRING.into())
            .unwrap_or_default()
    }

    fn read_wm_class(&self, xwin: Window) -> String {
        let Ok(cookie) = self
            .conn
            .get_property(false, xwin, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
        else {
            return String::new();
        };
        let Ok(reply) = cookie.reply() else {
            return String::new();
        };
        reply
            .value
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .last()
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .unwrap_or_default()
    }

    fn read_transient_for(&self, xwin: Window) -> Option<u32> {
        let reply = self
            .conn
            .get_property(
                false,
                xwin,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()?
            .reply()
            .ok()?;
        let parent = reply.value32()?.next()?;
        if parent == 0 {
            return None;
        }
        let frame = self.client_to_frame.get(&parent).copied().unwrap_or(parent);
        if self.windows.contains_key(&frame) {
            Some(frame)
        } else {
            None
        }
    }

    fn detect_window_kind(
        &self,
        xwin: Window,
        override_redirect: bool,
        parent_id: Option<u32>,
    ) -> WindowKind {
        if let Ok(cookie) = self.conn.get_property(
            false,
            xwin,
            self.atoms.net_wm_window_type,
            AtomEnum::ATOM,
            0,
            8,
        ) {
            if let Ok(reply) = cookie.reply() {
                if let Some(mut atoms) = reply.value32() {
                    if let Some(first) = atoms.next() {
                        if first == self.atoms.type_tooltip {
                            return WindowKind::Tooltip;
                        }
                        if first == self.atoms.type_menu
                            || first == self.atoms.type_dropdown_menu
                            || first == self.atoms.type_popup_menu
                        {
                            return WindowKind::Menu;
                        }
                    }
                }
            }
        }
        if override_redirect {
            WindowKind::Popup
        } else if parent_id.is_some() {
            WindowKind::Toplevel
        } else {
            WindowKind::Toplevel
        }
    }

    fn read_window_decorated(&self, win: Window) -> bool {
        let Ok(cookie) = self.conn.get_property(
            false,
            win,
            self.atoms.motif_wm_hints,
            AtomEnum::ANY,
            0,
            5,
        ) else {
            return true;
        };
        let Ok(reply) = cookie.reply() else {
            return true;
        };
        if reply.format != 32 {
            return true;
        }
        let Some(words) = reply.value32() else {
            return true;
        };
        let vals: Vec<u32> = words.take(5).collect();
        parse_motif_wm_hints_decorated(&vals)
    }

    fn read_string_prop(&self, xwin: Window, prop: Atom, ty: Atom) -> Option<String> {
        let reply = self
            .conn
            .get_property(false, xwin, prop, ty, 0, 1024)
            .ok()?
            .reply()
            .ok()?;
        if reply.value.is_empty() {
            return None;
        }
        Some(String::from_utf8_lossy(&reply.value).into_owned())
    }

    fn read_window_pid(&self, xwin: Window) -> Option<u32> {
        let reply = self
            .conn
            .get_property(false, xwin, self.atoms.net_wm_pid, AtomEnum::CARDINAL, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        reply.value32()?.next().filter(|&pid| pid > 0)
    }

    fn read_window_icon(&self, xwin: Window) -> Option<(u16, u16, Vec<u8>)> {
        // Cap read at 2 MiB (524288 u32 words) so 512x512 + multi-size icon pyramids fit without OOM.
        let reply = self
            .conn
            .get_property(
                false,
                xwin,
                self.atoms.net_wm_icon,
                AtomEnum::CARDINAL,
                0,
                524_288,
            )
            .ok()?
            .reply()
            .ok()?;
        if reply.format != 32 || reply.value.is_empty() {
            return None;
        }
        let words: Vec<u32> = reply.value32()?.collect();
        parse_net_wm_icon(&words)
    }

    fn read_wm_size_limits(&self, xwin: Window) -> WmSizeLimits {
        let Ok(cookie) = self.conn.get_property(
            false,
            xwin,
            AtomEnum::WM_NORMAL_HINTS,
            AtomEnum::WM_SIZE_HINTS,
            0,
            18,
        ) else {
            return WmSizeLimits::default();
        };
        let Ok(reply) = cookie.reply() else {
            return WmSizeLimits::default();
        };
        if reply.format != 32 {
            return WmSizeLimits::default();
        }
        let Some(iter) = reply.value32() else {
            return WmSizeLimits::default();
        };
        let words: Vec<u32> = iter.collect();
        parse_wm_normal_hints(&words)
    }

    fn has_xembed_info(&self, xwin: Window) -> bool {
        let Ok(cookie) = self.conn.get_property(
            false,
            xwin,
            self.atoms.xembed_info,
            AtomEnum::ANY,
            0,
            2,
        ) else {
            return false;
        };
        matches!(cookie.reply(), Ok(r) if r.format == 32 && r.value_len >= 2)
    }

    fn collect_xembed_windows(&self, parent: Window, depth: u8, out: &mut Vec<Window>) {
        if depth > 8 || out.len() >= 16 {
            return;
        }
        let Ok(cookie) = self.conn.query_tree(parent) else {
            return;
        };
        let Ok(tree) = cookie.reply() else {
            return;
        };
        for child in tree.children {
            // Tracked application windows (toplevels, dialogs, tooltips) are never XEmbed tray
            // icons even when toolkits such as Qt 6 set `_XEMBED_INFO` on normal windows.
            if self.windows.contains_key(&child) {
                continue;
            }
            if self.has_xembed_info(child) {
                if let (Ok(attr_cookie), Ok(geom_cookie)) = (
                    self.conn.get_window_attributes(child),
                    self.conn.get_geometry(child),
                ) {
                    if let (Ok(attr), Ok(geom)) = (attr_cookie.reply(), geom_cookie.reply()) {
                        if attr.class != WindowClass::INPUT_ONLY
                            && !attr.override_redirect
                            && attr.map_state == MapState::VIEWABLE
                            && is_xembed_tray_dimensions(geom.width, geom.height)
                        {
                            out.push(child);
                            continue;
                        }
                    }
                }
            }
            self.collect_xembed_windows(child, depth + 1, out);
        }
    }

    fn lookup_desktop_icon_cached(&mut self, wm_class: &str) -> Option<(u16, u16, Vec<u8>)> {
        if wm_class.is_empty() {
            return None;
        }
        if let Some(cached) = self.desktop_icon_cache.get(wm_class) {
            return cached.clone();
        }
        let icon = lookup_desktop_icon(wm_class);
        self.desktop_icon_cache
            .insert(wm_class.to_string(), icon.clone());
        icon
    }

    fn capture_tray_window_rgba(&self, xwin: Window) -> Option<(u16, u16, Vec<u8>)> {
        let geom = self.conn.get_geometry(xwin).ok()?.reply().ok()?;
        let w = geom.width.min(64);
        let h = geom.height.min(64);
        if w == 0 || h == 0 {
            return None;
        }
        let img = self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, xwin, 0, 0, w, h, u32::MAX)
            .ok()?
            .reply()
            .ok()?;
        let expected = w as usize * h as usize * 4;
        if img.data.len() < expected {
            return None;
        }
        let has_alpha = img.depth == 32;
        let mut rgba = Vec::with_capacity(expected);
        let mut has_visible = false;
        for chunk in img.data[..expected].chunks_exact(4) {
            let b = chunk[0];
            let g = chunk[1];
            let r = chunk[2];
            let a = if has_alpha { chunk[3] } else { 255 };
            if a > 0 {
                has_visible = true;
            }
            // X11 depth-32 tray windows store premultiplied BGRA; unpremultiply for straight RGBA.
            let (r, g, b) = if has_alpha && a > 0 && a < 255 {
                let a16 = a as u16;
                (
                    ((r as u16 * 255) / a16).min(255) as u8,
                    ((g as u16 * 255) / a16).min(255) as u8,
                    ((b as u16 * 255) / a16).min(255) as u8,
                )
            } else {
                (r, g, b)
            };
            rgba.extend_from_slice(&[r, g, b, a]);
        }
        if !has_visible {
            return None;
        }
        Some((w, h, rgba))
    }

    fn scan_xembed_tray(&mut self, events: &mut Vec<S2C>) {
        // If an external SNI tray bridge is supplying tray icons, let SNI own the tray to avoid duplicates.
        let has_sni = self.tray_items.keys().any(|k| !k.starts_with("xembed:"));
        if has_sni {
            let stale: Vec<String> = self.xembed_tray_wins.keys().cloned().collect();
            for id in stale {
                self.xembed_tray_wins.remove(&id);
                self.tray_items.remove(&id);
                events.push(S2C::TrayRemove { id });
            }
            return;
        }

        let mut found_wins = Vec::new();
        self.collect_xembed_windows(self.root, 0, &mut found_wins);

        let mut active_ids = std::collections::HashSet::with_capacity(found_wins.len());
        for tray_win in found_wins {
            let id = format!("xembed:0x{tray_win:x}");
            active_ids.insert(id.clone());

            let tray_pid = self.read_window_pid(tray_win);
            let matching_info = tray_pid.and_then(|pid| {
                self.windows
                    .values()
                    .find(|tw| !tw.override_redirect && self.read_window_pid(tw.client_win) == Some(pid))
                    .map(|tw| (tw.meta.title.clone(), tw.icon.clone()))
            });
            let tray_wm_class = self.read_wm_class(tray_win);

            // Prefer the live rendered pixels of the XEmbed tray window itself (captures app-drawn
            // tray icons and unread badges), falling back to _NET_WM_ICON or freedesktop app icons.
            let icon = self
                .capture_tray_window_rgba(tray_win)
                .or_else(|| self.read_window_icon(tray_win))
                .or_else(|| matching_info.as_ref().and_then(|(_, ic)| ic.clone()))
                .or_else(|| self.lookup_desktop_icon_cached(&tray_wm_class));
            let Some((icon_w, icon_h, icon_rgba)) = icon else {
                continue;
            };

            let title = matching_info
                .map(|(t, _)| t)
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| {
                    let t = self.read_window_title(tray_win);
                    if !t.is_empty() {
                        t
                    } else if !tray_wm_class.is_empty() {
                        tray_wm_class
                    } else {
                        "Tray".to_string()
                    }
                });
            let tooltip = title.clone();

            self.xembed_tray_wins.insert(id.clone(), tray_win);
            let changed = match self.tray_items.get(&id) {
                Some(prev) => {
                    prev.title != title
                        || prev.tooltip != tooltip
                        || prev.icon_w != icon_w
                        || prev.icon_h != icon_h
                        || prev.icon_rgba != icon_rgba
                }
                None => true,
            };
            if changed {
                tracing::info!(
                    "XEmbed tray icon discovered/updated: id={id} title={title:?} ({icon_w}x{icon_h})"
                );
                self.tray_items.insert(
                    id.clone(),
                    TrayItem {
                        id: id.clone(),
                        title: title.clone(),
                        tooltip: tooltip.clone(),
                        icon_w,
                        icon_h,
                        icon_rgba: icon_rgba.clone(),
                    },
                );
                events.push(S2C::TrayUpdate {
                    id,
                    title,
                    tooltip,
                    icon_w,
                    icon_h,
                    icon_rgba,
                });
            }
        }

        let removed: Vec<String> = self
            .xembed_tray_wins
            .keys()
            .filter(|id| !active_ids.contains(*id))
            .cloned()
            .collect();
        for id in removed {
            self.xembed_tray_wins.remove(&id);
            self.tray_items.remove(&id);
            events.push(S2C::TrayRemove { id });
        }
    }

    fn ensure_pixmap(&mut self, xwin: Window, w: u16, h: u16) -> Option<Pixmap> {
        let tw = self.windows.get_mut(&xwin)?;
        if let Some((pix, pw, ph)) = tw.pixmap {
            if pw == w && ph == h {
                return Some(pix);
            }
            let _ = self.conn.free_pixmap(pix);
            tw.pixmap = None;
        }
        let pix = self.conn.generate_id().ok()?;
        if composite::name_window_pixmap(&self.conn, xwin, pix).is_err() {
            return None;
        }
        tw.pixmap = Some((pix, w, h));
        Some(pix)
    }

    fn capture_window_into_atlas(&mut self, slot: &AtlasSlot, now: Instant) {
        let xwin = slot.win_id;
        let Some(tw) = self.windows.get(&xwin) else {
            return;
        };
        if self.hidden_windows.contains(&xwin)
            || tw
                .meta
                .parent_id
                .is_some_and(|pid| self.hidden_windows.contains(&pid))
        {
            return;
        }
        // Capture if dirty or periodically (every 500ms) as a safety net for apps that don't emit damage.
        let stale = now.saturating_duration_since(tw.last_capture) >= Duration::from_millis(500);
        if !tw.dirty && !stale {
            return;
        }

        let Some(pix) = self.ensure_pixmap(xwin, slot.w, slot.h) else {
            return;
        };
        let Ok(cookie) = self.conn.get_image(
            ImageFormat::Z_PIXMAP,
            pix,
            0,
            0,
            slot.w,
            slot.h,
            u32::MAX,
        ) else {
            return;
        };
        let Ok(img) = cookie.reply() else {
            // Pixmap may have been invalidated by a concurrent resize/unmap; drop cached handle.
            if let Some(tw) = self.windows.get_mut(&xwin) {
                if let Some((old, _, _)) = tw.pixmap.take() {
                    let _ = self.conn.free_pixmap(old);
                }
            }
            return;
        };

        let (aw, _ah) = self.atlas.dimensions();
        let aw = aw as usize;
        let sx = slot.x as usize;
        let sy = slot.y as usize;
        let sw = slot.w as usize;
        let sh = slot.h as usize;

        let data = &img.data;
        let expected_32 = sw * sh * 4;
        let expected_24 = sw * sh * 3;

        let mut changed = false;
        if data.len() >= expected_32 {
            // Standard X11 24/32-bit ZPixmap: BGRX (depth 24) or premultiplied BGRA (depth 32).
            // Composite 32-bit ARGB alpha over a neutral light surface so WeChat/Qt rounded
            // menus and drop shadows don't show solid black borders.
            let has_alpha = img.depth == 32;
            const BG: u16 = 246;
            for y in 0..sh {
                let src_row = y * sw * 4;
                let dst_row = ((sy + y) * aw + sx) * 4;
                for x in 0..sw {
                    let s = src_row + x * 4;
                    let d = dst_row + x * 4;
                    let b = data[s];
                    let g = data[s + 1];
                    let r = data[s + 2];
                    let (nr, ng, nb) = if has_alpha {
                        let a = data[s + 3];
                        if a < 255 {
                            let inv = (255 - a) as u16;
                            (
                                r.saturating_add(((BG * inv) / 255) as u8),
                                g.saturating_add(((BG * inv) / 255) as u8),
                                b.saturating_add(((BG * inv) / 255) as u8),
                            )
                        } else {
                            (r, g, b)
                        }
                    } else {
                        (r, g, b)
                    };
                    if self.atlas_rgba[d] != nr
                        || self.atlas_rgba[d + 1] != ng
                        || self.atlas_rgba[d + 2] != nb
                    {
                        self.atlas_rgba[d] = nr;
                        self.atlas_rgba[d + 1] = ng;
                        self.atlas_rgba[d + 2] = nb;
                        self.atlas_rgba[d + 3] = 255;
                        changed = true;
                    }
                }
            }
        } else if data.len() >= expected_24 {
            for y in 0..sh {
                let src_row = y * sw * 3;
                let dst_row = ((sy + y) * aw + sx) * 4;
                for x in 0..sw {
                    let s = src_row + x * 3;
                    let d = dst_row + x * 4;
                    let (nr, ng, nb) = (data[s + 2], data[s + 1], data[s]);
                    if self.atlas_rgba[d] != nr
                        || self.atlas_rgba[d + 1] != ng
                        || self.atlas_rgba[d + 2] != nb
                    {
                        self.atlas_rgba[d] = nr;
                        self.atlas_rgba[d + 1] = ng;
                        self.atlas_rgba[d + 2] = nb;
                        self.atlas_rgba[d + 3] = 255;
                        changed = true;
                    }
                }
            }
        }

        if changed {
            self.frame_dirty = true;
        }
        if let Some(tw) = self.windows.get_mut(&xwin) {
            tw.dirty = false;
            tw.last_capture = now;
        }
    }

    fn raise_and_focus(&mut self, xwin: Window) {
        let focus_target = if let Some(tw) = self.windows.get(&xwin) {
            if tw.override_redirect {
                return;
            }
            tw.client_win
        } else {
            xwin
        };
        self.focused_window = Some(xwin);
        let _ = self.conn.configure_window(
            xwin,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        );
        let _ = self
            .conn
            .set_input_focus(InputFocus::PARENT, focus_target, x11rb::CURRENT_TIME);
        self.client_focus_until
            .insert(xwin, Instant::now() + Duration::from_millis(300));
        let active_ev = ClientMessageEvent::new(
            32,
            focus_target,
            self.atoms.net_active_window,
            [2, x11rb::CURRENT_TIME, 0, 0, 0],
        );
        let _ = self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            active_ev,
        );
    }

    fn warp_pointer_to_window(&self, xwin: Window, x: f32, y: f32) {
        if let Some(tw) = self.windows.get(&xwin) {
            let rx = (tw.root_x as i32 + (x * self.scale).round() as i32)
                .clamp(0, i16::MAX as i32) as i16;
            let ry = (tw.root_y as i32 + (y * self.scale).round() as i32)
                .clamp(0, i16::MAX as i32) as i16;
            let _ = xtest::fake_input(
                &self.conn,
                xproto::MOTION_NOTIFY_EVENT,
                0,
                x11rb::CURRENT_TIME,
                self.root,
                rx,
                ry,
                0,
            );
        }
    }

    fn send_wm_delete(&self, xwin: Window) {
        let target = self
            .windows
            .get(&xwin)
            .map(|tw| tw.client_win)
            .unwrap_or_else(|| self.find_client_window(xwin, 0));

        let mut supports_delete = false;
        if let Ok(cookie) = self.conn.get_property(
            false,
            target,
            self.atoms.wm_protocols,
            AtomEnum::ATOM,
            0,
            32,
        ) {
            if let Ok(reply) = cookie.reply() {
                if let Some(mut atoms) = reply.value32() {
                    if atoms.any(|a| a == self.atoms.wm_delete_window) {
                        supports_delete = true;
                    }
                }
            }
        }

        if supports_delete {
            let ev = ClientMessageEvent::new(
                32,
                target,
                self.atoms.wm_protocols,
                [self.atoms.wm_delete_window, x11rb::CURRENT_TIME, 0, 0, 0],
            );
            let _ = self
                .conn
                .send_event(false, target, EventMask::NO_EVENT, ev);
        } else if target != xwin {
            // Never kill_client on a reparenting WM frame (that kills the WM itself!).
            // Destroy only the inner client window instead.
            let _ = self.conn.destroy_window(target);
        } else {
            let _ = self.conn.destroy_window(xwin);
        }
    }
}

impl WindowSource for X11CompositeSource {
    fn initial_messages(&self) -> Vec<S2C> {
        let mut msgs = Vec::new();
        let mut ids: Vec<u32> = self.windows.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            if let Some(tw) = self.windows.get(&id) {
                msgs.push(S2C::WindowCreate(tw.meta.clone()));
                if let Some((iw, ih, ref rgba)) = tw.icon {
                    msgs.push(S2C::WindowIcon {
                        win_id: id,
                        width: iw,
                        height: ih,
                        rgba: rgba.clone(),
                    });
                }
                if !tw.override_redirect {
                    let (actions, _) = self.initial_window_state_actions(tw.client_win);
                    for action in actions {
                        msgs.push(S2C::WindowState { win_id: id, action });
                    }
                }
            }
        }
        let snap = self.atlas.snapshot();
        msgs.push(S2C::AtlasLayout {
            epoch: snap.epoch,
            atlas_w: snap.atlas_w,
            atlas_h: snap.atlas_h,
            slots: snap.slots,
        });
        for item in self.tray_items.values() {
            msgs.push(S2C::TrayUpdate {
                id: item.id.clone(),
                title: item.title.clone(),
                tooltip: item.tooltip.clone(),
                icon_w: item.icon_w,
                icon_h: item.icon_h,
                icon_rgba: item.icon_rgba.clone(),
            });
            if let Some(items) = self.tray_menus.get(&item.id) {
                msgs.push(S2C::TrayMenuUpdate {
                    id: item.id.clone(),
                    items: items.clone(),
                });
            }
        }
        if let Some(ref s) = self.tray_sock {
            let _ = s.send_to(b"sync", "127.0.0.1:58191");
        }
        msgs
    }

    fn step_frame(&mut self) -> (Vec<S2C>, AtlasSnapshot) {
        let now = Instant::now();
        let mut events = Vec::new();
        let mut layout_changed = false;

        // Drain all pending X11 events without blocking.
        while let Ok(Some(ev)) = self.conn.poll_for_event() {
            match ev {
                Event::MapNotify(e) => {
                    if self.try_track_window(e.window, now, &mut events) {
                        layout_changed = true;
                    }
                }
                Event::UnmapNotify(e) => {
                    if self.untrack_window(e.window, now, &mut events) {
                        layout_changed = true;
                    }
                }
                Event::DestroyNotify(e) => {
                    if self.untrack_window(e.window, now, &mut events) {
                        layout_changed = true;
                    }
                }
                Event::ConfigureNotify(e) => {
                    let (aw, ah) = self.atlas.dimensions();
                    let w = e.width.min(aw).max(1);
                    let h = e.height.min(ah).max(1);
                    if let Some(tw) = self.windows.get_mut(&e.window) {
                        tw.root_x = e.x;
                        tw.root_y = e.y;
                        let size_changed = tw.meta.w != w || tw.meta.h != h;
                        if size_changed {
                            tw.meta.w = w;
                            tw.meta.h = h;
                            tw.dirty = true;
                            if let Some((old, _, _)) = tw.pixmap.take() {
                                let _ = self.conn.free_pixmap(old);
                            }
                            match self.atlas.upsert_window(e.window, w, h, now) {
                                Ok(true) => layout_changed = true,
                                Ok(false) => {}
                                Err(err) => {
                                    tracing::warn!(
                                        "atlas upsert on resize xwin=0x{:x} ({}x{}) failed: {err}",
                                        e.window,
                                        w,
                                        h
                                    );
                                }
                            }
                            let from_client = self
                                .client_resize_until
                                .get(&e.window)
                                .is_some_and(|&until| now < until);
                            if !from_client {
                                events.push(S2C::WindowUpdate(WindowMetaPatch {
                                    win_id: e.window,
                                    rel_x: None,
                                    rel_y: None,
                                    w: Some(w),
                                    h: Some(h),
                                    scale: None,
                                    title: None,
                                }));
                            }
                        }
                    }
                }
                Event::PropertyNotify(e) => {
                    if e.window == self.root && e.atom == self.atoms.net_active_window {
                        let active = self
                            .conn
                            .get_property(
                                false,
                                self.root,
                                self.atoms.net_active_window,
                                AtomEnum::WINDOW,
                                0,
                                1,
                            )
                            .ok()
                            .and_then(|c| c.reply().ok())
                            .and_then(|r| r.value32().and_then(|mut it| it.next()))
                            .filter(|&w| w != 0);
                        self.focused_window = active.and_then(|active_win| {
                            let frame_win = self
                                .client_to_frame
                                .get(&active_win)
                                .copied()
                                .unwrap_or(active_win);
                            self.windows.contains_key(&frame_win).then_some(frame_win)
                        });
                    } else if e.atom == self.atoms.net_wm_name
                        || e.atom == AtomEnum::WM_NAME.into()
                    {
                        let frame_win = self
                            .client_to_frame
                            .get(&e.window)
                            .copied()
                            .unwrap_or(e.window);
                        if let Some(client_win) =
                            self.windows.get(&frame_win).map(|tw| tw.client_win)
                        {
                            let title = self.read_window_title(client_win);
                            if let Some(tw) = self.windows.get_mut(&frame_win) {
                                if !title.is_empty() && tw.meta.title != title {
                                    tw.meta.title = title.clone();
                                    events.push(S2C::WindowUpdate(WindowMetaPatch {
                                        win_id: frame_win,
                                        rel_x: None,
                                        rel_y: None,
                                        w: None,
                                        h: None,
                                        scale: None,
                                        title: Some(title),
                                    }));
                                }
                            }
                        }
                    } else if e.atom == self.atoms.net_wm_icon {
                        let frame_win = self
                            .client_to_frame
                            .get(&e.window)
                            .copied()
                            .unwrap_or(e.window);
                        if let Some((client_win, is_or, has_desktop_icon)) = self
                            .windows
                            .get(&frame_win)
                            .map(|tw| (tw.client_win, tw.override_redirect, tw.has_desktop_icon))
                        {
                            if !is_or && !has_desktop_icon {
                                if let Some((iw, ih, rgba)) = self.read_window_icon(client_win) {
                                    if let Some(tw) = self.windows.get_mut(&frame_win) {
                                        let changed = tw.icon.as_ref().map_or(
                                            true,
                                            |(ow, oh, ob)| *ow != iw || *oh != ih || *ob != rgba,
                                        );
                                        if changed {
                                            tw.icon = Some((iw, ih, rgba.clone()));
                                            events.push(S2C::WindowIcon {
                                                win_id: frame_win,
                                                width: iw,
                                                height: ih,
                                                rgba,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Event::ClientMessage(ev) => {
                    let frame_win = self
                        .client_to_frame
                        .get(&ev.window)
                        .copied()
                        .unwrap_or(ev.window);
                    if !self.windows.contains_key(&frame_win) {
                        continue;
                    }
                    if ev.type_ == self.atoms.net_wm_moveresize {
                        let data = ev.data.as_data32();
                        let direction = data[2];
                        if direction == 8 {
                            let _ = xtest::fake_input(
                                &self.conn,
                                xproto::BUTTON_RELEASE_EVENT,
                                1,
                                0,
                                self.root,
                                0,
                                0,
                                0,
                            );
                            let _ = self.conn.flush();
                            events.push(S2C::WindowStartMove { win_id: frame_win });
                        } else if direction <= 7 {
                            let _ = xtest::fake_input(
                                &self.conn,
                                xproto::BUTTON_RELEASE_EVENT,
                                1,
                                0,
                                self.root,
                                0,
                                0,
                                0,
                            );
                            let _ = self.conn.flush();
                            events.push(S2C::WindowStartResize {
                                win_id: frame_win,
                                direction: direction as u8,
                            });
                        }
                    } else if ev.type_ == self.atoms.wm_change_state {
                        let state = ev.data.as_data32()[0];
                        if state == 3 {
                            // ICCCM IconicState -> minimize native client window.
                            events.push(S2C::WindowState {
                                win_id: frame_win,
                                action: WindowStateAction::SetMinimized(true),
                            });
                        } else if state == 1 {
                            events.push(S2C::WindowState {
                                win_id: frame_win,
                                action: WindowStateAction::SetMinimized(false),
                            });
                        }
                    } else if ev.type_ == self.atoms.net_active_window {
                        let source_indication = ev.data.as_data32()[0];
                        let from_our_client = source_indication == 2
                            && self
                                .client_focus_until
                                .get(&frame_win)
                                .is_some_and(|&until| now < until);
                        if !from_our_client {
                            events.push(S2C::WindowState {
                                win_id: frame_win,
                                action: WindowStateAction::Activate,
                            });
                        }
                    } else if ev.type_ == self.atoms.net_wm_state {
                        let data = ev.data.as_data32();
                        let source_indication = data[3];
                        let from_our_sync = source_indication == 2
                            && self
                                .client_state_sync_until
                                .get(&frame_win)
                                .is_some_and(|&until| now < until);
                        if from_our_sync {
                            continue;
                        }
                        let action = data[0];
                        let p1 = data[1];
                        let p2 = data[2];
                        let is_max = |a: Atom| {
                            a == self.atoms.net_wm_state_maximized_horz
                                || a == self.atoms.net_wm_state_maximized_vert
                        };
                        let has_max = is_max(p1) || is_max(p2);
                        let has_fs = p1 == self.atoms.net_wm_state_fullscreen
                            || p2 == self.atoms.net_wm_state_fullscreen;
                        let has_hidden = p1 == self.atoms.net_wm_state_hidden
                            || p2 == self.atoms.net_wm_state_hidden;
                        let has_above = p1 == self.atoms.net_wm_state_above
                            || p2 == self.atoms.net_wm_state_above;
                        let has_below = p1 == self.atoms.net_wm_state_below
                            || p2 == self.atoms.net_wm_state_below;
                        let has_attention = p1 == self.atoms.net_wm_state_demands_attention
                            || p2 == self.atoms.net_wm_state_demands_attention;

                        if has_max {
                            let maximized = match action {
                                0 => {
                                    // If only one of HORZ/VERT was removed, check whether the
                                    // other remains active on _NET_WM_STATE before unmaximizing.
                                    let removing_both = is_max(p1) && is_max(p2) && p1 != p2;
                                    let other_max_remains = if removing_both {
                                        false
                                    } else {
                                        self.read_net_wm_states(ev.window)
                                            .into_iter()
                                            .any(|a| a != p1 && a != p2 && is_max(a))
                                    };
                                    if other_max_remains {
                                        None
                                    } else {
                                        Some(Some(false))
                                    }
                                }
                                1 => Some(Some(true)),
                                2 => Some(None),
                                _ => None,
                            };
                            if let Some(maximized) = maximized {
                                events.push(S2C::WindowState {
                                    win_id: frame_win,
                                    action: WindowStateAction::SetMaximized(maximized),
                                });
                            }
                        }
                        if has_fs {
                            let fullscreen = match action {
                                0 => Some(Some(false)),
                                1 => Some(Some(true)),
                                2 => Some(None),
                                _ => None,
                            };
                            if let Some(fullscreen) = fullscreen {
                                events.push(S2C::WindowState {
                                    win_id: frame_win,
                                    action: WindowStateAction::SetFullscreen(fullscreen),
                                });
                            }
                        }
                        if has_hidden {
                            if action == 1 {
                                events.push(S2C::WindowState {
                                    win_id: frame_win,
                                    action: WindowStateAction::SetMinimized(true),
                                });
                            } else if action == 0 {
                                events.push(S2C::WindowState {
                                    win_id: frame_win,
                                    action: WindowStateAction::SetMinimized(false),
                                });
                            }
                        }
                        if has_above || has_below {
                            if let Some(tw) = self.windows.get_mut(&frame_win) {
                                let mut new_level = tw.window_level;
                                for prop in [p1, p2] {
                                    if prop == self.atoms.net_wm_state_above {
                                        new_level = match action {
                                            0 => if new_level == 1 { 0 } else { new_level },
                                            1 => 1,
                                            2 => if new_level == 1 { 0 } else { 1 },
                                            _ => new_level,
                                        };
                                    } else if prop == self.atoms.net_wm_state_below {
                                        new_level = match action {
                                            0 => if new_level == -1 { 0 } else { new_level },
                                            1 => -1,
                                            2 => if new_level == -1 { 0 } else { -1 },
                                            _ => new_level,
                                        };
                                    }
                                }
                                if new_level != tw.window_level {
                                    tw.window_level = new_level;
                                    events.push(S2C::WindowState {
                                        win_id: frame_win,
                                        action: WindowStateAction::SetLevel(new_level),
                                    });
                                }
                            }
                        }
                        if has_attention && action == 1 {
                            events.push(S2C::WindowState {
                                win_id: frame_win,
                                action: WindowStateAction::RequestAttention(false),
                            });
                        }
                    }
                }
                Event::DamageNotify(e) => {
                    let _ = damage::subtract(&self.conn, e.damage, 0u32, 0u32);
                    if let Some(&win_id) = self.damage_to_win.get(&e.damage) {
                        if let Some(tw) = self.windows.get_mut(&win_id) {
                            tw.dirty = true;
                        }
                    }
                }
                _ => {}
            }
        }

        let snap = self.atlas.snapshot();
        if layout_changed || snap.epoch != self.last_epoch {
            self.last_epoch = snap.epoch;
            self.frame_dirty = true;
            // Clear atlas on layout change and force repaint of all visible windows into their slots.
            self.atlas_rgba.fill(24);
            for tw in self.windows.values_mut() {
                tw.dirty = true;
            }
            if layout_changed {
                events.push(S2C::AtlasLayout {
                    epoch: snap.epoch,
                    atlas_w: snap.atlas_w,
                    atlas_h: snap.atlas_h,
                    slots: snap.slots.clone(),
                });
            }
        }

        for slot in &snap.slots {
            self.capture_window_into_atlas(slot, now);
        }
        while let Ok(ev) = self.clip_rx.try_recv() {
            match ev {
                ClipboardEvent::Text(text) => events.push(S2C::ClipboardUpdate { text }),
                ClipboardEvent::ImagePng(bytes) => {
                    let tid = self.next_transfer_id;
                    self.next_transfer_id = self.next_transfer_id.wrapping_add(1).max(1);
                    let chunks = split_bulk_s2c(
                        tid,
                        BulkKind::ClipboardImagePng,
                        "clipboard.png",
                        &bytes,
                    );
                    tracing::info!(
                        "sending X11 PNG clipboard to client: {} bytes ({} chunks)",
                        bytes.len(),
                        chunks.len()
                    );
                    events.extend(chunks);
                }
            }
        }
        if let Some(ref sock) = self.notify_sock {
            let mut nbuf = [0u8; 4096];
            while let Ok(n) = sock.recv(&mut nbuf) {
                if let Ok(line) = std::str::from_utf8(&nbuf[..n]) {
                    let mut parts = line.splitn(3, '\t');
                    let app_name = parts.next().unwrap_or("").trim().to_string();
                    let summary = parts.next().unwrap_or("").trim().to_string();
                    let body = parts.next().unwrap_or("").trim().to_string();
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
            let mut tbuf = vec![0u8; 65536];
            while let Ok(n) = sock.recv(&mut tbuf) {
                if let Some(ev) = parse_tray_datagram(&tbuf[..n]) {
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
                                    id: id.clone(),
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
        if now.saturating_duration_since(self.last_xembed_scan) >= Duration::from_secs(2) {
            self.last_xembed_scan = now;
            self.scan_xembed_tray(&mut events);
        }
        let _ = self.conn.flush();

        (events, snap)
    }

    fn atlas_rgba(&self) -> &[u8] {
        &self.atlas_rgba
    }

    fn take_dirty(&mut self) -> bool {
        let d = self.frame_dirty;
        self.frame_dirty = false;
        d
    }

    fn atlas_dims(&self) -> (usize, usize) {
        let (w, h) = self.atlas.dimensions();
        (w as usize, h as usize)
    }

    fn handle_input(&mut self, msg: C2S) -> Vec<S2C> {
        match msg {
            C2S::PointerMove { win_id, x, y } => {
                self.last_pointer.insert(win_id, (x, y));
                self.warp_pointer_to_window(win_id, x, y);
            }
            C2S::PointerButton {
                win_id,
                button,
                pressed,
            } => {
                // Seam button convention: 1=left, 2=right, 3=middle -> X11: 1=left, 2=middle, 3=right.
                let x11_btn = match button {
                    1 => 1u8,
                    2 => 3u8,
                    3 => 2u8,
                    other => other as u8,
                };
                if x11_btn == 0 {
                    return Vec::new();
                }
                if pressed && self.focused_window != Some(win_id) {
                    self.raise_and_focus(win_id);
                }
                if let Some(&(x, y)) = self.last_pointer.get(&win_id) {
                    self.warp_pointer_to_window(win_id, x, y);
                }
                let ty = if pressed {
                    xproto::BUTTON_PRESS_EVENT
                } else {
                    xproto::BUTTON_RELEASE_EVENT
                };
                let _ = xtest::fake_input(
                    &self.conn,
                    ty,
                    x11_btn,
                    x11rb::CURRENT_TIME,
                    self.root,
                    0,
                    0,
                    0,
                );
            }
            C2S::PointerScroll { win_id, dx, dy } => {
                if let Some(&(x, y)) = self.last_pointer.get(&win_id) {
                    self.warp_pointer_to_window(win_id, x, y);
                }
                let emit_btn = |btn: u8| {
                    let _ = xtest::fake_input(
                        &self.conn,
                        xproto::BUTTON_PRESS_EVENT,
                        btn,
                        x11rb::CURRENT_TIME,
                        self.root,
                        0,
                        0,
                        0,
                    );
                    let _ = xtest::fake_input(
                        &self.conn,
                        xproto::BUTTON_RELEASE_EVENT,
                        btn,
                        x11rb::CURRENT_TIME,
                        self.root,
                        0,
                        0,
                        0,
                    );
                };
                if dy > 0.1 {
                    emit_btn(4);
                } else if dy < -0.1 {
                    emit_btn(5);
                }
                if dx < -0.1 {
                    emit_btn(6);
                } else if dx > 0.1 {
                    emit_btn(7);
                }
            }
            C2S::KeyEvent {
                keycode, pressed, ..
            } => {
                // Linux evdev keycode -> X11 keycode (+8 offset on standard Xorg/Xvfb evdev keymap).
                let x11_code = keycode.saturating_add(8);
                if keycode > 0 && x11_code <= 255 {
                    let ty = if pressed {
                        xproto::KEY_PRESS_EVENT
                    } else {
                        xproto::KEY_RELEASE_EVENT
                    };
                    let _ = xtest::fake_input(
                        &self.conn,
                        ty,
                        x11_code as u8,
                        x11rb::CURRENT_TIME,
                        self.root,
                        0,
                        0,
                        0,
                    );
                }
            }
            C2S::WindowFocus { win_id, focused } => {
                if focused {
                    self.raise_and_focus(win_id);
                } else if self.focused_window == Some(win_id) {
                    self.focused_window = None;
                }
            }
            C2S::WindowResize { win_id, w: req_w, h: req_h, .. } => {
                let (aw, ah) = self.atlas.dimensions();
                let max_w = aw.min(self.screen_w).max(64);
                let max_h = ah.min(self.screen_h).max(48);
                let scaled_w = (req_w as f32 * self.scale).round().clamp(1.0, u16::MAX as f32) as u16;
                let scaled_h = (req_h as f32 * self.scale).round().clamp(1.0, u16::MAX as f32) as u16;
                let client_win = self
                    .windows
                    .get(&win_id)
                    .map(|tw| tw.client_win)
                    .unwrap_or(win_id);
                let limits = self.read_wm_size_limits(client_win);
                let (clamped_w, clamped_h) =
                    clamp_resize_to_hints(scaled_w, scaled_h, max_w, max_h, limits);
                let w = clamped_w as u32;
                let h = clamped_h as u32;
                tracing::info!(
                    "C2S::WindowResize win=0x{:x} req={}x{} -> clamp={}x{} (limits={:?})",
                    win_id,
                    req_w,
                    req_h,
                    w,
                    h,
                    limits
                );
                let cur_dims = self.windows.get(&win_id).map(|tw| (tw.meta.w, tw.meta.h));
                if cur_dims == Some((clamped_w, clamped_h)) {
                    if clamped_w != scaled_w || clamped_h != scaled_h {
                        return vec![S2C::WindowUpdate(WindowMetaPatch {
                            win_id,
                            rel_x: None,
                            rel_y: None,
                            w: Some(clamped_w),
                            h: Some(clamped_h),
                            scale: None,
                            title: None,
                        })];
                    }
                    return Vec::new();
                }
                if clamped_w == scaled_w && clamped_h == scaled_h {
                    self.client_resize_until
                        .insert(win_id, Instant::now() + Duration::from_millis(600));
                } else {
                    self.client_resize_until.remove(&win_id);
                }
                let mut aux = ConfigureWindowAux::new().width(w).height(h);
                if let Some(tw) = self.windows.get(&win_id) {
                    if !tw.override_redirect {
                        let max_x = (self.screen_w as i32 - w as i32).max(0);
                        let max_y = (self.screen_h as i32 - h as i32).max(0);
                        let nx = (tw.root_x as i32).clamp(0, max_x);
                        let ny = (tw.root_y as i32).clamp(0, max_y);
                        if nx != tw.root_x as i32 || ny != tw.root_y as i32 {
                            aux = aux.x(nx).y(ny);
                        }
                    }
                }
                let _ = self.conn.configure_window(win_id, &aux);
                let _ = self.conn.flush();
            }
            C2S::WindowClose { win_id } => {
                self.send_wm_delete(win_id);
            }
            C2S::WindowForceClose { win_id } => {
                let client_win = self
                    .windows
                    .get(&win_id)
                    .map(|tw| tw.client_win)
                    .unwrap_or(win_id);
                let mut signaled = false;
                #[cfg(target_os = "linux")]
                if let Some(pid) = self.read_window_pid(client_win) {
                    if pid > 1 && pid <= i32::MAX as u32 && pid != std::process::id() {
                        tracing::info!(
                            "C2S::WindowForceClose win=0x{win_id:x} -> SIGTERM pid={pid}"
                        );
                        unsafe {
                            if libc::kill(pid as libc::pid_t, libc::SIGTERM) == 0 {
                                signaled = true;
                            }
                        }
                    }
                }
                if !signaled {
                    tracing::info!(
                        "C2S::WindowForceClose win=0x{win_id:x} -> X11 kill_client(0x{client_win:x})"
                    );
                    let _ = self.conn.kill_client(client_win);
                    let _ = self.conn.flush();
                }
            }
            C2S::WindowSetVisible { win_id, visible } => {
                if visible {
                    if self.hidden_windows.remove(&win_id) {
                        if let Some(tw) = self.windows.get_mut(&win_id) {
                            tw.dirty = true;
                        }
                        self.frame_dirty = true;
                    }
                } else {
                    self.hidden_windows.insert(win_id);
                }
            }
            C2S::WindowStateSync {
                win_id,
                maximized,
                fullscreen,
            } => {
                let Some(client_win) = self.windows.get(&win_id).map(|tw| tw.client_win) else {
                    return Vec::new();
                };
                let states = self.read_net_wm_states(client_win);
                let cur_max = states.contains(&self.atoms.net_wm_state_maximized_horz)
                    || states.contains(&self.atoms.net_wm_state_maximized_vert);
                let cur_fs = states.contains(&self.atoms.net_wm_state_fullscreen);
                if cur_max != maximized || cur_fs != fullscreen {
                    self.client_state_sync_until
                        .insert(win_id, Instant::now() + Duration::from_millis(300));
                    if cur_max != maximized {
                        let ev = ClientMessageEvent::new(
                            32,
                            client_win,
                            self.atoms.net_wm_state,
                            [
                                if maximized { 1 } else { 0 },
                                self.atoms.net_wm_state_maximized_horz,
                                self.atoms.net_wm_state_maximized_vert,
                                2,
                                0,
                            ],
                        );
                        let _ = self.conn.send_event(
                            false,
                            self.root,
                            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                            ev,
                        );
                    }
                    if cur_fs != fullscreen {
                        let ev = ClientMessageEvent::new(
                            32,
                            client_win,
                            self.atoms.net_wm_state,
                            [
                                if fullscreen { 1 } else { 0 },
                                self.atoms.net_wm_state_fullscreen,
                                0,
                                2,
                                0,
                            ],
                        );
                        let _ = self.conn.send_event(
                            false,
                            self.root,
                            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                            ev,
                        );
                    }
                    let _ = self.conn.flush();
                }
            }
            C2S::ImeCommit { win_id, text } => {
                if !text.is_empty() {
                    tracing::info!("C2S::ImeCommit win=0x{:x} len={} bytes", win_id, text.len());
                    self.raise_and_focus(win_id);
                    let _ = self.conn.flush();

                    // Snapshot existing clipboard text once per typing burst so IME paste
                    // doesn't clobber what the user had copied.
                    let restore_gen = self.ime_restore_gen.fetch_add(1, Ordering::SeqCst) + 1;
                    {
                        let mut saved = self.ime_saved_clip.lock().unwrap();
                        if saved.is_none() {
                            if let Ok(out) = Command::new("xclip")
                                .env("DISPLAY", &self.display_name)
                                .env("LC_ALL", "C.UTF-8")
                                .args(["-selection", "clipboard", "-out"])
                                .stdin(Stdio::null())
                                .stderr(Stdio::null())
                                .output()
                            {
                                if out.status.success()
                                    && !out.stdout.is_empty()
                                    && out.stdout.len() <= 256 * 1024
                                {
                                    if let Ok(prev) = String::from_utf8(out.stdout) {
                                        if prev != text {
                                            *saved = Some(prev);
                                        }
                                    }
                                }
                            }
                        }
                    }

                    let _ = self.clip_set_tx.send(ClipboardCmd::SuppressText(text.clone()));
                    let mut pasted = false;
                    if let Ok(mut child) = Command::new("xclip")
                        .env("DISPLAY", &self.display_name)
                        .env("LC_ALL", "C.UTF-8")
                        .args(["-selection", "clipboard", "-in"])
                        .stdin(Stdio::piped())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                    {
                        if let Some(mut stdin) = child.stdin.take() {
                            let _ = std::io::Write::write_all(&mut stdin, text.as_bytes());
                        }
                        if child.wait().map(|s| s.success()).unwrap_or(false) {
                            // Standard evdev/Xorg keycodes: Control_L = 37 (29+8), v = 55 (47+8).
                            for (ty, kc) in [
                                (xproto::KEY_PRESS_EVENT, 37u8),
                                (xproto::KEY_PRESS_EVENT, 55u8),
                                (xproto::KEY_RELEASE_EVENT, 55u8),
                                (xproto::KEY_RELEASE_EVENT, 37u8),
                            ] {
                                let _ = xtest::fake_input(
                                    &self.conn,
                                    ty,
                                    kc,
                                    x11rb::CURRENT_TIME,
                                    self.root,
                                    0,
                                    0,
                                    0,
                                );
                            }
                            let _ = self.conn.flush();
                            pasted = true;
                        }
                    }
                    if pasted {
                        let gen_ref = self.ime_restore_gen.clone();
                        let saved_ref = self.ime_saved_clip.clone();
                        let clip_tx = self.clip_set_tx.clone();
                        let disp = self.display_name.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(180));
                            if gen_ref.load(Ordering::SeqCst) != restore_gen {
                                return;
                            }
                            let prev = saved_ref.lock().unwrap().take();
                            if let Some(prev_text) = prev {
                                let _ = clip_tx.send(ClipboardCmd::SuppressText(prev_text.clone()));
                                if let Ok(mut child) = Command::new("xclip")
                                    .env("DISPLAY", &disp)
                                    .env("LC_ALL", "C.UTF-8")
                                    .args(["-selection", "clipboard", "-in"])
                                    .stdin(Stdio::piped())
                                    .stdout(Stdio::null())
                                    .stderr(Stdio::null())
                                    .spawn()
                                {
                                    if let Some(mut stdin) = child.stdin.take() {
                                        let _ = std::io::Write::write_all(
                                            &mut stdin,
                                            prev_text.as_bytes(),
                                        );
                                    }
                                    let _ = child.wait();
                                }
                            }
                        });
                    } else {
                        let disp = self.display_name.clone();
                        let _ = Command::new("xdotool")
                            .env("DISPLAY", disp)
                            .env("LC_ALL", "C.UTF-8")
                            .args(["type", "--clearmodifiers", "--delay", "2", "--", &text])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .spawn();
                    }
                }
            }
            C2S::TrayActivate { id, x, y } => {
                tracing::info!("C2S::TrayActivate id={id} ({x},{y})");
                if let Some(&tray_win) = self.xembed_tray_wins.get(&id) {
                    if let (Ok(geom_c), Ok(tr_c)) = (
                        self.conn.get_geometry(tray_win),
                        self.conn.translate_coordinates(tray_win, self.root, 0, 0),
                    ) {
                        if let (Ok(geom), Ok(tr)) = (geom_c.reply(), tr_c.reply()) {
                            let cx = tr.dst_x.saturating_add((geom.width / 2) as i16).max(0);
                            let cy = tr.dst_y.saturating_add((geom.height / 2) as i16).max(0);
                            let _ = xtest::fake_input(
                                &self.conn,
                                x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
                                0,
                                x11rb::CURRENT_TIME,
                                self.root,
                                cx,
                                cy,
                                0,
                            );
                            let _ = xtest::fake_input(
                                &self.conn,
                                x11rb::protocol::xproto::BUTTON_PRESS_EVENT,
                                1,
                                x11rb::CURRENT_TIME,
                                self.root,
                                0,
                                0,
                                0,
                            );
                            let _ = xtest::fake_input(
                                &self.conn,
                                x11rb::protocol::xproto::BUTTON_RELEASE_EVENT,
                                1,
                                x11rb::CURRENT_TIME,
                                self.root,
                                0,
                                0,
                                0,
                            );
                        }
                    }
                } else {
                    if let Some(ref sock) = self.tray_sock {
                        let msg = format!("activate\t{id}\t{x}\t{y}");
                        let _ = sock.send_to(msg.as_bytes(), "127.0.0.1:58191");
                    }
                    if let Some((&win_id, _)) = self
                        .windows
                        .iter()
                        .find(|(_, tw)| !tw.override_redirect && tw.meta.kind == WindowKind::Toplevel)
                    {
                        self.raise_and_focus(win_id);
                    }
                }
            }
            C2S::TrayMenuClick { id, item_id } => {
                tracing::info!("C2S::TrayMenuClick id={id} item_id={item_id}");
                if let Some(ref sock) = self.tray_sock {
                    let msg = format!("menu_click\t{id}\t{item_id}");
                    let _ = sock.send_to(msg.as_bytes(), "127.0.0.1:58191");
                }
            }
            C2S::ClipboardUpdate { text } => {
                let _ = self.clip_set_tx.send(ClipboardCmd::SetText(text));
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
                if let Some(done) = self.bulk_rx.push(
                    transfer_id,
                    kind,
                    win_id,
                    name,
                    total_len,
                    offset,
                    &data,
                ) {
                    match done.kind {
                        BulkKind::ClipboardImagePng => {
                            tracing::info!(
                                "received client PNG clipboard: {} bytes",
                                done.bytes.len()
                            );
                            let _ = self.clip_set_tx.send(ClipboardCmd::SetImagePng(done.bytes));
                        }
                        BulkKind::FileDrop => {
                            let drop_dir = std::path::PathBuf::from(format!(
                                "/tmp/seam-drops/{transfer_id}"
                            ));
                            let _ = std::fs::create_dir_all(&drop_dir);
                            let safe_name: String = std::path::Path::new(&done.name)
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("dropped-file")
                                .chars()
                                .map(|c| {
                                    if c.is_ascii_control() || c == '/' || c == '\\' {
                                        '_'
                                    } else {
                                        c
                                    }
                                })
                                .collect();
                            let dest = drop_dir.join(&safe_name);
                            if let Err(e) = std::fs::write(&dest, &done.bytes) {
                                tracing::warn!("failed writing dropped file {dest:?}: {e}");
                            } else {
                                tracing::info!(
                                    "saved dropped file ({} bytes) to {} (target win=0x{:x})",
                                    done.bytes.len(),
                                    dest.display(),
                                    done.win_id
                                );
                                if done.win_id != 0 {
                                    self.raise_and_focus(done.win_id);
                                    let _ = self.conn.flush();
                                }
                                // Percent-encode per RFC 3986/8089 so spaces & CJK filenames work
                                // in Qt/GTK apps (Telegram, WeChat), then trigger Ctrl+V so the
                                // target app immediately opens its send-file dialog.
                                let uri = format!("{}\r\n", percent_encode_file_uri(&dest));
                                let pasted = if let Ok(mut child) = Command::new("xclip")
                                    .env("DISPLAY", &self.display_name)
                                    .env("LC_ALL", "C.UTF-8")
                                    .args(["-i", "-selection", "clipboard", "-t", "text/uri-list"])
                                    .stdin(Stdio::piped())
                                    .stdout(Stdio::null())
                                    .stderr(Stdio::null())
                                    .spawn()
                                {
                                    if let Some(mut stdin) = child.stdin.take() {
                                        let _ = std::io::Write::write_all(&mut stdin, uri.as_bytes());
                                    }
                                    child.wait().map(|s| s.success()).unwrap_or(false)
                                } else {
                                    false
                                };
                                if pasted {
                                    let _ = self.clip_set_tx.send(ClipboardCmd::ResetDedup);
                                    for (ty, kc) in [
                                        (xproto::KEY_PRESS_EVENT, 37u8),
                                        (xproto::KEY_PRESS_EVENT, 55u8),
                                        (xproto::KEY_RELEASE_EVENT, 55u8),
                                        (xproto::KEY_RELEASE_EVENT, 37u8),
                                    ] {
                                        let _ = xtest::fake_input(
                                            &self.conn,
                                            ty,
                                            kc,
                                            x11rb::CURRENT_TIME,
                                            self.root,
                                            0,
                                            0,
                                            0,
                                        );
                                    }
                                } else {
                                    let _ = self.clip_set_tx.send(ClipboardCmd::SetUriList(uri));
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        let _ = self.conn.flush();
        Vec::new()
    }
}

/// Parse compact binary UDP datagrams from `seam-tray-bridge.py`:
/// - Type 1 (upsert): [1][id_len:u16be][title_len:u16be][tooltip_len:u16be][w:u16be][h:u16be][id][title][tooltip][rgba]
/// - Type 2 (remove): [2][id_len:u16be][id]
pub(crate) fn parse_tray_datagram(buf: &[u8]) -> Option<S2C> {
    let tag = *buf.first()?;
    match tag {
        1 => {
            if buf.len() < 11 {
                return None;
            }
            let id_len = u16::from_be_bytes([buf[1], buf[2]]) as usize;
            let title_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
            let tooltip_len = u16::from_be_bytes([buf[5], buf[6]]) as usize;
            let icon_w = u16::from_be_bytes([buf[7], buf[8]]);
            let icon_h = u16::from_be_bytes([buf[9], buf[10]]);
            let mut off = 11usize;
            let id = std::str::from_utf8(buf.get(off..off + id_len)?).ok()?.to_string();
            off += id_len;
            let title = std::str::from_utf8(buf.get(off..off + title_len)?).ok()?.to_string();
            off += title_len;
            let tooltip = std::str::from_utf8(buf.get(off..off + tooltip_len)?).ok()?.to_string();
            off += tooltip_len;
            let expected_rgba = icon_w as usize * icon_h as usize * 4;
            let icon_rgba = buf.get(off..off + expected_rgba)?.to_vec();
            Some(S2C::TrayUpdate {
                id,
                title,
                tooltip,
                icon_w,
                icon_h,
                icon_rgba,
            })
        }
        2 => {
            if buf.len() < 3 {
                return None;
            }
            let id_len = u16::from_be_bytes([buf[1], buf[2]]) as usize;
            let id = std::str::from_utf8(buf.get(3..3 + id_len)?).ok()?.to_string();
            Some(S2C::TrayRemove { id })
        }
        3 => {
            if buf.len() < 3 {
                return None;
            }
            let id_len = u16::from_be_bytes([buf[1], buf[2]]) as usize;
            let mut off = 3usize;
            let id = std::str::from_utf8(buf.get(off..off + id_len)?).ok()?.to_string();
            off += id_len;
            let mut budget = 256usize;
            let items = parse_tray_menu_items(buf, &mut off, 0, &mut budget)?;
            Some(S2C::TrayMenuUpdate { id, items })
        }
        _ => None,
    }
}

fn parse_tray_menu_items(
    buf: &[u8],
    off: &mut usize,
    depth: usize,
    budget: &mut usize,
) -> Option<Vec<wlcast_proto::TrayMenuItem>> {
    if depth > 8 {
        return None;
    }
    let count_bytes = buf.get(*off..*off + 2)?;
    let count = u16::from_be_bytes([count_bytes[0], count_bytes[1]]) as usize;
    *off += 2;
    let mut items = Vec::with_capacity(count.min(*budget));
    for _ in 0..count {
        if *budget == 0 {
            return None;
        }
        *budget -= 1;
        let hdr = buf.get(*off..*off + 7)?;
        let item_id = i32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let flags = hdr[4];
        let label_len = u16::from_be_bytes([hdr[5], hdr[6]]) as usize;
        *off += 7;
        let label = std::str::from_utf8(buf.get(*off..*off + label_len)?)
            .ok()?
            .to_string();
        *off += label_len;
        let children = parse_tray_menu_items(buf, off, depth + 1, budget)?;
        let enabled = (flags & 1) != 0;
        let is_separator = (flags & 2) != 0;
        let checked = if (flags & 4) != 0 {
            Some((flags & 8) != 0)
        } else {
            None
        };
        items.push(wlcast_proto::TrayMenuItem {
            id: item_id,
            label,
            enabled,
            is_separator,
            checked,
            children,
        });
    }
    Some(items)
}

/// Background worker that watches X11 `CLIPBOARD` (both UTF-8 text and `image/png`) via `xclip`
/// and applies incoming client clipboard updates without blocking the 30fps compositor loop.
fn spawn_x11_clipboard_worker(display: String) -> (Receiver<ClipboardEvent>, Sender<ClipboardCmd>) {
    let (out_tx, out_rx) = mpsc::channel::<ClipboardEvent>();
    let (in_tx, in_rx) = mpsc::channel::<ClipboardCmd>();

    let _ = std::thread::Builder::new()
        .name("seam-x11-clipboard".into())
        .spawn(move || {
            let mut last_text = String::new();
            let mut last_img_hash: u64 = 0;
            let mut last_poll = Instant::now();
            loop {
                // Apply any inbound clipboard writes from client first.
                while let Ok(cmd) = in_rx.try_recv() {
                    match cmd {
                        ClipboardCmd::SuppressText(txt) => {
                            last_text = txt;
                        }
                        ClipboardCmd::ResetDedup => {
                            last_text.clear();
                            last_img_hash = 0;
                        }
                        ClipboardCmd::SetText(txt) => {
                            if txt != last_text {
                                last_text = txt.clone();
                                last_img_hash = 0;
                                if let Ok(mut child) = Command::new("xclip")
                                    .env("DISPLAY", &display)
                                    .args(["-i", "-selection", "clipboard"])
                                    .stdin(Stdio::piped())
                                    .stdout(Stdio::null())
                                    .stderr(Stdio::null())
                                    .spawn()
                                {
                                    if let Some(mut stdin) = child.stdin.take() {
                                        let _ = stdin.write_all(txt.as_bytes());
                                    }
                                    let _ = child.wait();
                                }
                            }
                        }
                        ClipboardCmd::SetImagePng(png_bytes) => {
                            let h = fnv1a64(&png_bytes);
                            if h != last_img_hash {
                                last_img_hash = h;
                                last_text.clear();
                                if let Ok(mut child) = Command::new("xclip")
                                    .env("DISPLAY", &display)
                                    .args(["-i", "-selection", "clipboard", "-t", "image/png"])
                                    .stdin(Stdio::piped())
                                    .stdout(Stdio::null())
                                    .stderr(Stdio::null())
                                    .spawn()
                                {
                                    if let Some(mut stdin) = child.stdin.take() {
                                        let _ = stdin.write_all(&png_bytes);
                                    }
                                    let _ = child.wait();
                                }
                            }
                        }
                        ClipboardCmd::SetUriList(uri_list) => {
                            last_text.clear();
                            last_img_hash = 0;
                            if let Ok(mut child) = Command::new("xclip")
                                .env("DISPLAY", &display)
                                .args(["-i", "-selection", "clipboard", "-t", "text/uri-list"])
                                .stdin(Stdio::piped())
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .spawn()
                            {
                                if let Some(mut stdin) = child.stdin.take() {
                                    let _ = stdin.write_all(uri_list.as_bytes());
                                }
                                let _ = child.wait();
                            }
                        }
                    }
                }

                // Poll X11 CLIPBOARD TARGETS every 450ms to distinguish image/png vs UTF-8 text.
                if last_poll.elapsed() >= Duration::from_millis(450) {
                    last_poll = Instant::now();
                    let targets = Command::new("xclip")
                        .env("DISPLAY", &display)
                        .args(["-o", "-selection", "clipboard", "-t", "TARGETS"])
                        .stdin(Stdio::null())
                        .stderr(Stdio::null())
                        .output()
                        .ok()
                        .filter(|o| o.status.success())
                        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                        .unwrap_or_default();

                    let has_png = targets.lines().any(|l| l.trim() == "image/png");
                    let has_text = targets.lines().any(|l| {
                        let t = l.trim();
                        t == "UTF8_STRING" || t == "text/plain;charset=utf-8" || t == "STRING"
                    });

                    if has_png {
                        if let Ok(out) = Command::new("xclip")
                            .env("DISPLAY", &display)
                            .args(["-o", "-selection", "clipboard", "-t", "image/png"])
                            .stdin(Stdio::null())
                            .stderr(Stdio::null())
                            .output()
                        {
                            if out.status.success() && !out.stdout.is_empty() {
                                let h = fnv1a64(&out.stdout);
                                if h != last_img_hash {
                                    last_img_hash = h;
                                    last_text.clear();
                                    if out_tx.send(ClipboardEvent::ImagePng(out.stdout)).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    } else if has_text {
                        if let Ok(out) = Command::new("xclip")
                            .env("DISPLAY", &display)
                            .args(["-o", "-selection", "clipboard"])
                            .stdin(Stdio::null())
                            .stderr(Stdio::null())
                            .output()
                        {
                            if out.status.success() {
                                if let Ok(txt) = String::from_utf8(out.stdout) {
                                    if !txt.is_empty() && txt != last_text {
                                        last_text = txt.clone();
                                        last_img_hash = 0;
                                        if out_tx.send(ClipboardEvent::Text(txt)).is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                std::thread::sleep(Duration::from_millis(80));
            }
        });

    (out_rx, in_tx)
}

/// Encode a Unix file path as an RFC 3986 / RFC 8089 `file://` URI suitable for X11
/// `text/uri-list` clipboards (percent-encoding spaces, `#`, `%`, and non-ASCII UTF-8 bytes).
fn percent_encode_file_uri(path: &std::path::Path) -> String {
    use std::fmt::Write as _;

    let mut out = String::from("file://");
    for &b in path.as_os_str().as_encoded_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Parse an EWMH `_NET_WM_ICON` CARDINAL array (`[w, h, ARGB...]...`) into `(width, height, RGBA)`.
/// Prefers the largest icon within `64x64` (keeps control-channel messages well under the 64 KiB
/// SCTP limit); if all candidates exceed `64x64`, downscales the smallest candidate `<= 512x512`.
pub(crate) fn parse_net_wm_icon(words: &[u32]) -> Option<(u16, u16, Vec<u8>)> {
    const MAX_OUT: usize = 64;
    const MAX_IN: usize = 512;

    let mut best_small: Option<(usize, usize, &[u32])> = None;
    let mut best_large: Option<(usize, usize, &[u32])> = None;

    let mut i = 0usize;
    while i + 2 <= words.len() {
        let w = words[i] as usize;
        let h = words[i + 1] as usize;
        let Some(pixels) = w.checked_mul(h) else {
            break;
        };
        let Some(end) = i.checked_add(2).and_then(|s| s.checked_add(pixels)) else {
            break;
        };
        if end > words.len() {
            break;
        }
        if w > 0 && h > 0 && w <= MAX_IN && h <= MAX_IN {
            let slice = &words[i + 2..end];
            if w <= MAX_OUT && h <= MAX_OUT {
                let better = match best_small {
                    None => true,
                    Some((bw, bh, _)) => w * h > bw * bh,
                };
                if better {
                    best_small = Some((w, h, slice));
                }
            } else {
                let better = match best_large {
                    None => true,
                    Some((bw, bh, _)) => w * h < bw * bh,
                };
                if better {
                    best_large = Some((w, h, slice));
                }
            }
        }
        i = end;
    }

    if let Some((w, h, slice)) = best_small {
        let mut rgba = Vec::with_capacity(w * h * 4);
        for &argb in slice {
            rgba.push(((argb >> 16) & 0xFF) as u8);
            rgba.push(((argb >> 8) & 0xFF) as u8);
            rgba.push((argb & 0xFF) as u8);
            rgba.push(((argb >> 24) & 0xFF) as u8);
        }
        return Some((w as u16, h as u16, rgba));
    }

    let (sw, sh, slice) = best_large?;
    let (dw, dh) = if sw >= sh {
        let dh = ((sh * MAX_OUT) / sw).max(1);
        (MAX_OUT, dh)
    } else {
        let dw = ((sw * MAX_OUT) / sh).max(1);
        (dw, MAX_OUT)
    };
    let mut rgba = Vec::with_capacity(dw * dh * 4);
    for dy in 0..dh {
        let sy = (dy * sh) / dh;
        for dx in 0..dw {
            let sx = (dx * sw) / dw;
            let argb = slice[sy * sw + sx];
            rgba.push(((argb >> 16) & 0xFF) as u8);
            rgba.push(((argb >> 8) & 0xFF) as u8);
            rgba.push((argb & 0xFF) as u8);
            rgba.push(((argb >> 24) & 0xFF) as u8);
        }
    }
    Some((dw as u16, dh as u16, rgba))
}

fn downscale_rgba(sw: usize, sh: usize, src: &[u8], max_out: usize) -> Option<(u16, u16, Vec<u8>)> {
    if sw == 0 || sh == 0 || src.len() != sw.checked_mul(sh)?.checked_mul(4)? {
        return None;
    }
    if sw <= max_out && sh <= max_out {
        return Some((sw as u16, sh as u16, src.to_vec()));
    }
    let (dw, dh) = if sw >= sh {
        (max_out, ((sh * max_out) / sw).max(1))
    } else {
        (((sw * max_out) / sh).max(1), max_out)
    };
    let mut out = Vec::with_capacity(dw * dh * 4);
    for dy in 0..dh {
        let sy = (dy * sh) / dh;
        for dx in 0..dw {
            let sx = (dx * sw) / dw;
            let off = (sy * sw + sx) * 4;
            out.extend_from_slice(&src[off..off + 4]);
        }
    }
    Some((dw as u16, dh as u16, out))
}

fn decode_png_icon<R: Read>(reader: R) -> Option<(u16, u16, Vec<u8>)> {
    let mut decoder = png::Decoder::new(reader);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut png_reader = decoder.read_info().ok()?;
    let buf_size = png_reader.output_buffer_size();
    if buf_size == 0 || buf_size > 16 * 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; buf_size];
    let out = png_reader.next_frame(&mut buf).ok()?;
    let w = out.width as usize;
    let h = out.height as usize;
    if w == 0 || h == 0 || w > 2048 || h > 2048 {
        return None;
    }
    let bytes = &buf[..out.buffer_size()];
    let rgba = match out.color_type {
        png::ColorType::Rgba => {
            if bytes.len() != w * h * 4 {
                return None;
            }
            bytes.to_vec()
        }
        png::ColorType::Rgb => {
            if bytes.len() != w * h * 3 {
                return None;
            }
            let mut dst = Vec::with_capacity(w * h * 4);
            for px in bytes.chunks_exact(3) {
                dst.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            dst
        }
        png::ColorType::GrayscaleAlpha => {
            if bytes.len() != w * h * 2 {
                return None;
            }
            let mut dst = Vec::with_capacity(w * h * 4);
            for px in bytes.chunks_exact(2) {
                dst.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            dst
        }
        png::ColorType::Grayscale => {
            if bytes.len() != w * h {
                return None;
            }
            let mut dst = Vec::with_capacity(w * h * 4);
            for &v in bytes {
                dst.extend_from_slice(&[v, v, v, 255]);
            }
            dst
        }
        _ => return None,
    };
    downscale_rgba(w, h, &rgba, 64)
}

fn load_png_icon_file(path: &Path) -> Option<(u16, u16, Vec<u8>)> {
    let file = std::fs::File::open(path).ok()?;
    decode_png_icon(BufReader::new(file))
}

fn is_safe_icon_token(s: &str) -> bool {
    !s.is_empty()
        && !s.contains('/')
        && !s.contains('\\')
        && !s.contains('\0')
        && !s.contains("..")
}

fn find_freedesktop_png_icon(name: &str) -> Option<(u16, u16, Vec<u8>)> {
    if !is_safe_icon_token(name) {
        return None;
    }
    const SIZES: &[&str] = &["64x64", "48x48", "32x32", "128x128", "256x256", "512x512"];
    let mut bases = vec![PathBuf::from("/usr/share/icons/hicolor")];
    if let Ok(home) = std::env::var("HOME") {
        bases.push(PathBuf::from(home).join(".local/share/icons/hicolor"));
    }
    for base in &bases {
        for size in SIZES {
            let p = base.join(size).join("apps").join(format!("{name}.png"));
            if p.is_file() {
                if let Some(ic) = load_png_icon_file(&p) {
                    return Some(ic);
                }
            }
        }
    }
    let pixmap = PathBuf::from("/usr/share/pixmaps").join(format!("{name}.png"));
    if pixmap.is_file() {
        return load_png_icon_file(&pixmap);
    }
    None
}

fn parse_desktop_icon_entry(contents: &str) -> Option<String> {
    let mut in_entry = false;
    for raw in contents.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if in_entry {
            if let Some(val) = line.strip_prefix("Icon=") {
                let val = val.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

/// Resolve an application's freedesktop PNG icon from its `WM_CLASS` (checking hicolor/pixmaps
/// and `.desktop` entries). Avoids WM-injected generic fallback `_NET_WM_ICON` bitmaps (such as
/// Openbox's default 48x48 blue-and-white window icon when an app does not set `_NET_WM_ICON`).
fn lookup_desktop_icon(wm_class: &str) -> Option<(u16, u16, Vec<u8>)> {
    if !is_safe_icon_token(wm_class) {
        return None;
    }
    let mut names = vec![wm_class.to_string()];
    let lower = wm_class.to_ascii_lowercase();
    if lower != wm_class {
        names.push(lower);
    }
    for name in &names {
        if let Some(ic) = find_freedesktop_png_icon(name) {
            return Some(ic);
        }
    }
    let mut app_dirs = vec![PathBuf::from("/usr/share/applications")];
    if let Ok(home) = std::env::var("HOME") {
        app_dirs.push(PathBuf::from(home).join(".local/share/applications"));
    }
    for dir in &app_dirs {
        for name in &names {
            let desktop = dir.join(format!("{name}.desktop"));
            let Ok(contents) = std::fs::read_to_string(&desktop) else {
                continue;
            };
            let Some(icon_val) = parse_desktop_icon_entry(&contents) else {
                continue;
            };
            let p = Path::new(&icon_val);
            if p.is_absolute() {
                if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("png")) && p.is_file() {
                    if let Some(ic) = load_png_icon_file(p) {
                        return Some(ic);
                    }
                }
            } else if let Some(ic) = find_freedesktop_png_icon(&icon_val) {
                return Some(ic);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{
        clamp_resize_to_hints, downscale_rgba, is_xembed_tray_dimensions,
        parse_desktop_icon_entry, parse_motif_wm_hints_decorated, parse_net_wm_icon,
        parse_wm_normal_hints, percent_encode_file_uri, scale_x11_offset, WmSizeLimits,
    };
    use std::path::Path;

    #[test]
    fn percent_encode_file_uri_handles_spaces_cjk_and_reserved() {
        assert_eq!(
            percent_encode_file_uri(Path::new("/tmp/seam-drops/1/hello.txt")),
            "file:///tmp/seam-drops/1/hello.txt"
        );
        assert_eq!(
            percent_encode_file_uri(Path::new("/tmp/seam-drops/2/微信 截图#1%.png")),
            "file:///tmp/seam-drops/2/%E5%BE%AE%E4%BF%A1%20%E6%88%AA%E5%9B%BE%231%25.png"
        );
    }

    #[test]
    fn parse_net_wm_icon_prefers_largest_within_64_and_converts_argb_to_rgba() {
        // Two icons: 1x1 blue, then 2x2 red with alpha 0x80.
        let words = vec![
            1, 1, 0xFF00_00FF,
            2, 2, 0x80FF_0000, 0x80FF_0000, 0x80FF_0000, 0x80FF_0000,
        ];
        let (w, h, rgba) = parse_net_wm_icon(&words).expect("icon");
        assert_eq!((w, h), (2, 2));
        assert_eq!(rgba.len(), 16);
        assert_eq!(&rgba[0..4], &[0xFF, 0x00, 0x00, 0x80]);
    }

    #[test]
    fn parse_net_wm_icon_downscales_oversized_and_rejects_truncated() {
        let mut big = vec![128, 64];
        big.resize(2 + 128 * 64, 0xFF11_2233);
        let (w, h, rgba) = parse_net_wm_icon(&big).expect("downscaled");
        assert_eq!((w, h), (64, 32));
        assert_eq!(rgba.len(), 64 * 32 * 4);
        assert_eq!(&rgba[0..4], &[0x11, 0x22, 0x33, 0xFF]);

        // Truncated payload must return None without panicking.
        assert!(parse_net_wm_icon(&[48, 48, 0xFFFF_FFFF]).is_none());
        assert!(parse_net_wm_icon(&[u32::MAX, u32::MAX]).is_none());
    }

    #[test]
    fn downscale_rgba_caps_at_64_and_preserves_aspect() {
        let src = vec![0xAAu8; 128 * 64 * 4];
        let (w, h, out) = downscale_rgba(128, 64, &src, 64).expect("scaled");
        assert_eq!((w, h), (64, 32));
        assert_eq!(out.len(), 64 * 32 * 4);
        assert!(downscale_rgba(0, 64, &[], 64).is_none());
    }

    #[test]
    fn parse_desktop_icon_entry_reads_desktop_entry_section_only() {
        let sample = "[Desktop Action New]\nIcon=wrong\n\n[Desktop Entry]\nName=wechat\nIcon=/usr/share/icons/hicolor/512x512/apps/wechat.png\n";
        assert_eq!(
            parse_desktop_icon_entry(sample).as_deref(),
            Some("/usr/share/icons/hicolor/512x512/apps/wechat.png")
        );
    }

    #[test]
    fn scale_x11_offset_converts_physical_pixels_to_logical_when_scaled() {
        assert_eq!(scale_x11_offset(600, 1.0), 600);
        assert_eq!(scale_x11_offset(600, 1.5), 400);
        assert_eq!(scale_x11_offset(-450, 1.5), -300);
        assert_eq!(scale_x11_offset(300, 0.5), 600);
        assert_eq!(scale_x11_offset(120, f32::NAN), 120);
    }

    #[test]
    fn parse_motif_wm_hints_decorated_detects_csd_windows() {
        // WeChat 4.x: flags=0x2 (MWM_HINTS_DECORATIONS), decorations=0 -> borderless CSD
        assert!(!parse_motif_wm_hints_decorated(&[0x2, 0x1, 0x0, 0x0, 0x0]));
        // Decorations enabled or flag absent -> normal decorated window
        assert!(parse_motif_wm_hints_decorated(&[0x2, 0x1, 0x1, 0x0, 0x0]));
        assert!(parse_motif_wm_hints_decorated(&[0x1, 0x1, 0x0, 0x0, 0x0]));
        assert!(parse_motif_wm_hints_decorated(&[]));
    }
    #[test]
    fn is_xembed_tray_dimensions_filters_non_tray_windows() {
        assert!(is_xembed_tray_dimensions(24, 24));
        assert!(is_xembed_tray_dimensions(64, 64));
        assert!(!is_xembed_tray_dimensions(1, 1));
        assert!(!is_xembed_tray_dimensions(75, 36));
        assert!(!is_xembed_tray_dimensions(1376, 1000));
    }

    #[test]
    fn wm_normal_hints_clamps_fixed_and_min_size_windows() {
        // Fixed-size WeChat login dialog: PMinSize | PMaxSize = 438x594
        let words = [0x30, 0, 0, 0, 0, 438, 594, 438, 594];
        let limits = parse_wm_normal_hints(&words);
        assert_eq!(
            limits,
            WmSizeLimits {
                min_w: Some(438),
                min_h: Some(594),
                max_w: Some(438),
                max_h: Some(594),
            }
        );
        // Transient minimize resize (161x48) must snap back to 438x594
        assert_eq!(
            clamp_resize_to_hints(161, 48, 3840, 2160, limits),
            (438, 594)
        );
        // Oversized request also stays at 438x594
        assert_eq!(
            clamp_resize_to_hints(1920, 1080, 3840, 2160, limits),
            (438, 594)
        );
        // Resizable window without hints uses fallback 64x48..max bounds
        assert_eq!(
            clamp_resize_to_hints(20, 10, 3840, 2160, WmSizeLimits::default()),
            (64, 48)
        );
        // Malformed hints where max < min never panic and honor min
        let bad = WmSizeLimits {
            min_w: Some(500),
            min_h: Some(400),
            max_w: Some(300),
            max_h: Some(200),
        };
        assert_eq!(clamp_resize_to_hints(100, 100, 3840, 2160, bad), (500, 400));
    }

    #[test]
    fn parse_tray_datagram_decodes_type3_menu_and_rejects_truncated() {
        let mut pkt = Vec::new();
        let id = b"org.kde.StatusNotifierItem-40-2/StatusNotifierItem";
        pkt.push(3u8);
        pkt.extend_from_slice(&(id.len() as u16).to_be_bytes());
        pkt.extend_from_slice(id);
        // 2 top-level items: "显示" (enabled, checked=Some(true), 0 children) and separator
        pkt.extend_from_slice(&2u16.to_be_bytes());
        let lbl = "显示".as_bytes();
        pkt.extend_from_slice(&10i32.to_be_bytes());
        pkt.push(1 | 4 | 8); // enabled + has_checked + checked
        pkt.extend_from_slice(&(lbl.len() as u16).to_be_bytes());
        pkt.extend_from_slice(lbl);
        pkt.extend_from_slice(&0u16.to_be_bytes());
        // separator
        pkt.extend_from_slice(&11i32.to_be_bytes());
        pkt.push(1 | 2); // enabled + is_separator
        pkt.extend_from_slice(&0u16.to_be_bytes());
        pkt.extend_from_slice(&0u16.to_be_bytes());

        let parsed = super::parse_tray_datagram(&pkt).expect("type 3 menu");
        assert_eq!(
            parsed,
            wlcast_proto::S2C::TrayMenuUpdate {
                id: String::from_utf8(id.to_vec()).unwrap(),
                items: vec![
                    wlcast_proto::TrayMenuItem {
                        id: 10,
                        label: "显示".into(),
                        enabled: true,
                        is_separator: false,
                        checked: Some(true),
                        children: vec![],
                    },
                    wlcast_proto::TrayMenuItem {
                        id: 11,
                        label: String::new(),
                        enabled: true,
                        is_separator: true,
                        checked: None,
                        children: vec![],
                    },
                ],
            }
        );

        // Truncated packet must return None safely.
        assert!(super::parse_tray_datagram(&pkt[..pkt.len() - 3]).is_none());
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct WmSizeLimits {
    min_w: Option<u16>,
    min_h: Option<u16>,
    max_w: Option<u16>,
    max_h: Option<u16>,
}

/// Parse ICCCM `WM_NORMAL_HINTS` (`WM_SIZE_HINTS` 32-bit array) for `PMinSize` / `PMaxSize`.
fn parse_wm_normal_hints(words: &[u32]) -> WmSizeLimits {
    const P_MIN_SIZE: u32 = 1 << 4;
    const P_MAX_SIZE: u32 = 1 << 5;
    let Some(&flags) = words.first() else {
        return WmSizeLimits::default();
    };
    let mut limits = WmSizeLimits::default();
    if (flags & P_MIN_SIZE) != 0 && words.len() >= 7 {
        let mw = words[5] as i32;
        let mh = words[6] as i32;
        if mw > 0 {
            limits.min_w = Some(mw.min(u16::MAX as i32) as u16);
        }
        if mh > 0 {
            limits.min_h = Some(mh.min(u16::MAX as i32) as u16);
        }
    }
    if (flags & P_MAX_SIZE) != 0 && words.len() >= 9 {
        let mw = words[7] as i32;
        let mh = words[8] as i32;
        if mw > 0 {
            limits.max_w = Some(mw.min(u16::MAX as i32) as u16);
        }
        if mh > 0 {
            limits.max_h = Some(mh.min(u16::MAX as i32) as u16);
        }
    }
    limits
}

/// Clamp a client resize request to both atlas/screen bounds and the window's `WM_NORMAL_HINTS`.
fn clamp_resize_to_hints(
    req_w: u16,
    req_h: u16,
    max_bound_w: u16,
    max_bound_h: u16,
    limits: WmSizeLimits,
) -> (u16, u16) {
    let min_w = limits.min_w.unwrap_or(64).clamp(1, max_bound_w);
    let min_h = limits.min_h.unwrap_or(48).clamp(1, max_bound_h);
    let max_w = limits
        .max_w
        .map(|m| m.min(max_bound_w))
        .unwrap_or(max_bound_w)
        .max(min_w);
    let max_h = limits
        .max_h
        .map(|m| m.min(max_bound_h))
        .unwrap_or(max_bound_h)
        .max(min_h);
    (req_w.clamp(min_w, max_w), req_h.clamp(min_h, max_h))
}

/// Real XEmbed system tray icons are small (typically 16..64px); filter out 1x1 helpers
/// and full application windows that happen to carry `_XEMBED_INFO` (e.g. Qt 6 toplevels).
#[inline]
fn is_xembed_tray_dimensions(w: u16, h: u16) -> bool {
    (8..=64).contains(&w) && (8..=64).contains(&h)
}

/// Parse `_MOTIF_WM_HINTS` (5 x u32: flags, functions, decorations, input_mode, status).
/// Returns `false` when `MWM_HINTS_DECORATIONS` (0x2) is set and `decorations == 0`.
fn parse_motif_wm_hints_decorated(words: &[u32]) -> bool {
    if words.len() >= 3 && (words[0] & 0x2) != 0 && words[2] == 0 {
        return false;
    }
    true
}

#[inline]
fn scale_x11_offset(px: i32, scale: f32) -> i32 {
    if scale.is_finite() && scale > 0.0 {
        (px as f32 / scale).round() as i32
    } else {
        px
    }
}
