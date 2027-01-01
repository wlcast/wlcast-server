//! Built-in frameless rootless X11 Window Manager (`seam-wm`).
//!
//! Runs for the lifetime of `seam-server` whenever `--mode x11` is active and no
//! external WM (such as Openbox) already owns `SUBSTRUCTURE_REDIRECT` on the root
//! window. Provides the minimal ICCCM + EWMH contract that modern X11 toolkits
//! (Qt 6 / WeChat 4.0, GTK, Electron) require—`_NET_SUPPORTING_WM_CHECK`,
//! `_NET_SUPPORTED`, `WM_S<n>`, `WM_STATE`, `MapRequest`, `ConfigureRequest`,
//! `_NET_ACTIVE_WINDOW`, `_NET_CLOSE_WINDOW`, `_NET_MOVERESIZE_WINDOW`, and
//! `_NET_CLIENT_LIST`—without drawing any window frames, titlebars, or panels.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, Colormap, ColormapAlloc,
    ConfigWindow, ConfigureRequestEvent, ConfigureWindowAux, ConnectionExt, CreateWindowAux,
    EventMask, InputFocus, MapState, PropMode, Screen, SetMode, StackMode, VisualClass, Visualid,
    Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const SYSTEM_TRAY_REQUEST_DOCK: u32 = 0;
const SYSTEM_TRAY_ORIENTATION_HORZ: u32 = 0;
const XEMBED_EMBEDDED_NOTIFY: u32 = 0;
const XEMBED_VERSION: u32 = 0;
const TRAY_ICON_SIZE: u16 = 32;
const TRAY_MAX_SLOTS: usize = 16;

const NET_WM_STATE_REMOVE: u32 = 0;
const NET_WM_STATE_ADD: u32 = 1;
const NET_WM_STATE_TOGGLE: u32 = 2;

#[derive(Debug, Clone, Copy)]
struct WmAtoms {
    net_wm_name: Atom,
    net_active_window: Atom,
    net_supporting_wm_check: Atom,
    net_supported: Atom,
    net_client_list: Atom,
    net_client_list_stacking: Atom,
    net_close_window: Atom,
    net_moveresize_window: Atom,
    net_wm_moveresize: Atom,
    net_wm_state: Atom,
    net_wm_state_maximized_horz: Atom,
    net_wm_state_maximized_vert: Atom,
    net_wm_state_fullscreen: Atom,
    net_wm_state_hidden: Atom,
    net_wm_state_above: Atom,
    net_wm_state_below: Atom,
    net_wm_state_demands_attention: Atom,
    net_wm_state_skip_taskbar: Atom,
    net_wm_state_skip_pager: Atom,
    net_wm_allowed_actions: Atom,
    net_wm_action_move: Atom,
    net_wm_action_resize: Atom,
    net_wm_action_minimize: Atom,
    net_wm_action_maximize_horz: Atom,
    net_wm_action_maximize_vert: Atom,
    net_wm_action_fullscreen: Atom,
    net_wm_action_above: Atom,
    net_wm_action_below: Atom,
    net_wm_action_close: Atom,
    net_request_frame_extents: Atom,
    net_frame_extents: Atom,
    net_wm_window_type: Atom,
    type_normal: Atom,
    type_dialog: Atom,
    type_dock: Atom,
    type_desktop: Atom,
    type_menu: Atom,
    type_dropdown_menu: Atom,
    type_popup_menu: Atom,
    type_tooltip: Atom,
    utf8_string: Atom,
    wm_state: Atom,
    wm_protocols: Atom,
    wm_delete_window: Atom,
    wm_take_focus: Atom,
    wm_sn: Atom,
    net_system_tray_sn: Atom,
    net_system_tray_opcode: Atom,
    net_system_tray_orientation: Atom,
    net_system_tray_visual: Atom,
    manager: Atom,
    xembed: Atom,
}

impl WmAtoms {
    fn intern(conn: &RustConnection, screen_num: usize) -> Result<Self, String> {
        let intern = |name: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, name)
                .map_err(|e| format!("intern_atom send failed: {e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("intern_atom reply failed: {e}"))
        };
        let wm_sn_name = format!("WM_S{screen_num}");
        let tray_sn_name = format!("_NET_SYSTEM_TRAY_S{screen_num}");
        Ok(Self {
            net_wm_name: intern(b"_NET_WM_NAME")?,
            net_active_window: intern(b"_NET_ACTIVE_WINDOW")?,
            net_supporting_wm_check: intern(b"_NET_SUPPORTING_WM_CHECK")?,
            net_supported: intern(b"_NET_SUPPORTED")?,
            net_client_list: intern(b"_NET_CLIENT_LIST")?,
            net_client_list_stacking: intern(b"_NET_CLIENT_LIST_STACKING")?,
            net_close_window: intern(b"_NET_CLOSE_WINDOW")?,
            net_moveresize_window: intern(b"_NET_MOVERESIZE_WINDOW")?,
            net_wm_moveresize: intern(b"_NET_WM_MOVERESIZE")?,
            net_wm_state: intern(b"_NET_WM_STATE")?,
            net_wm_state_maximized_horz: intern(b"_NET_WM_STATE_MAXIMIZED_HORZ")?,
            net_wm_state_maximized_vert: intern(b"_NET_WM_STATE_MAXIMIZED_VERT")?,
            net_wm_state_fullscreen: intern(b"_NET_WM_STATE_FULLSCREEN")?,
            net_wm_state_hidden: intern(b"_NET_WM_STATE_HIDDEN")?,
            net_wm_state_above: intern(b"_NET_WM_STATE_ABOVE")?,
            net_wm_state_below: intern(b"_NET_WM_STATE_BELOW")?,
            net_wm_state_demands_attention: intern(b"_NET_WM_STATE_DEMANDS_ATTENTION")?,
            net_wm_state_skip_taskbar: intern(b"_NET_WM_STATE_SKIP_TASKBAR")?,
            net_wm_state_skip_pager: intern(b"_NET_WM_STATE_SKIP_PAGER")?,
            net_wm_allowed_actions: intern(b"_NET_WM_ALLOWED_ACTIONS")?,
            net_wm_action_move: intern(b"_NET_WM_ACTION_MOVE")?,
            net_wm_action_resize: intern(b"_NET_WM_ACTION_RESIZE")?,
            net_wm_action_minimize: intern(b"_NET_WM_ACTION_MINIMIZE")?,
            net_wm_action_maximize_horz: intern(b"_NET_WM_ACTION_MAXIMIZE_HORZ")?,
            net_wm_action_maximize_vert: intern(b"_NET_WM_ACTION_MAXIMIZE_VERT")?,
            net_wm_action_fullscreen: intern(b"_NET_WM_ACTION_FULLSCREEN")?,
            net_wm_action_above: intern(b"_NET_WM_ACTION_ABOVE")?,
            net_wm_action_below: intern(b"_NET_WM_ACTION_BELOW")?,
            net_wm_action_close: intern(b"_NET_WM_ACTION_CLOSE")?,
            net_request_frame_extents: intern(b"_NET_REQUEST_FRAME_EXTENTS")?,
            net_frame_extents: intern(b"_NET_FRAME_EXTENTS")?,
            net_wm_window_type: intern(b"_NET_WM_WINDOW_TYPE")?,
            type_normal: intern(b"_NET_WM_WINDOW_TYPE_NORMAL")?,
            type_dialog: intern(b"_NET_WM_WINDOW_TYPE_DIALOG")?,
            type_dock: intern(b"_NET_WM_WINDOW_TYPE_DOCK")?,
            type_desktop: intern(b"_NET_WM_WINDOW_TYPE_DESKTOP")?,
            type_menu: intern(b"_NET_WM_WINDOW_TYPE_MENU")?,
            type_dropdown_menu: intern(b"_NET_WM_WINDOW_TYPE_DROPDOWN_MENU")?,
            type_popup_menu: intern(b"_NET_WM_WINDOW_TYPE_POPUP_MENU")?,
            type_tooltip: intern(b"_NET_WM_WINDOW_TYPE_TOOLTIP")?,
            utf8_string: intern(b"UTF8_STRING")?,
            wm_state: intern(b"WM_STATE")?,
            wm_protocols: intern(b"WM_PROTOCOLS")?,
            wm_delete_window: intern(b"WM_DELETE_WINDOW")?,
            wm_take_focus: intern(b"WM_TAKE_FOCUS")?,
            wm_sn: intern(wm_sn_name.as_bytes())?,
            net_system_tray_sn: intern(tray_sn_name.as_bytes())?,
            net_system_tray_opcode: intern(b"_NET_SYSTEM_TRAY_OPCODE")?,
            net_system_tray_orientation: intern(b"_NET_SYSTEM_TRAY_ORIENTATION")?,
            net_system_tray_visual: intern(b"_NET_SYSTEM_TRAY_VISUAL")?,
            manager: intern(b"MANAGER")?,
            xembed: intern(b"_XEMBED")?,
        })
    }
}

struct RootlessWm {
    conn: RustConnection,
    root: Window,
    check_win: Window,
    tray_win: Window,
    tray_colormap: Colormap,
    tray_icons: Vec<Window>,
    atoms: WmAtoms,
    managed: HashSet<Window>,
    active: Option<Window>,
}

impl RootlessWm {
    fn try_start(display: Option<&str>) -> Result<Option<Self>, String> {
        let (conn, screen_num) = RustConnection::connect(display)
            .map_err(|e| format!("X11 WM connect({display:?}) failed: {e}"))?;
        let root = conn.setup().roots[screen_num].root;
        let atoms = WmAtoms::intern(&conn, screen_num)?;

        // Attempt to acquire SUBSTRUCTURE_REDIRECT on root. If another WM (e.g. openbox)
        // is already running, X11 returns BadAccess and we gracefully stay out of its way.
        let acquire = conn
            .change_window_attributes(
                root,
                &ChangeWindowAttributesAux::new().event_mask(
                    EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ),
            )
            .map_err(|e| format!("WM change_window_attributes send failed: {e}"))?
            .check();
        if acquire.is_err() {
            tracing::info!("external X11 WM already active; built-in seam-wm standing down");
            return Ok(None);
        }

        let check_win = conn
            .generate_id()
            .map_err(|e| format!("WM generate_id failed: {e}"))?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            check_win,
            root,
            -100,
            -100,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().override_redirect(1),
        )
        .map_err(|e| format!("WM create check_win failed: {e}"))?;

        let _ = conn.change_property32(
            PropMode::REPLACE,
            check_win,
            atoms.net_supporting_wm_check,
            AtomEnum::WINDOW,
            &[check_win],
        );
        let _ = conn.change_property8(
            PropMode::REPLACE,
            check_win,
            atoms.net_wm_name,
            atoms.utf8_string,
            b"seam-wm",
        );
        let _ = conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms.net_supporting_wm_check,
            AtomEnum::WINDOW,
            &[check_win],
        );
        let supported = [
            atoms.net_supporting_wm_check,
            atoms.net_supported,
            atoms.net_client_list,
            atoms.net_client_list_stacking,
            atoms.net_active_window,
            atoms.net_wm_name,
            atoms.net_wm_window_type,
            atoms.type_normal,
            atoms.type_dialog,
            atoms.type_dock,
            atoms.type_desktop,
            atoms.type_menu,
            atoms.type_dropdown_menu,
            atoms.type_popup_menu,
            atoms.type_tooltip,
            atoms.net_wm_state,
            atoms.net_wm_state_maximized_horz,
            atoms.net_wm_state_maximized_vert,
            atoms.net_wm_state_fullscreen,
            atoms.net_wm_state_hidden,
            atoms.net_wm_state_above,
            atoms.net_wm_state_below,
            atoms.net_wm_state_demands_attention,
            atoms.net_wm_state_skip_taskbar,
            atoms.net_wm_state_skip_pager,
            atoms.net_wm_allowed_actions,
            atoms.net_wm_action_move,
            atoms.net_wm_action_resize,
            atoms.net_wm_action_minimize,
            atoms.net_wm_action_maximize_horz,
            atoms.net_wm_action_maximize_vert,
            atoms.net_wm_action_fullscreen,
            atoms.net_wm_action_above,
            atoms.net_wm_action_below,
            atoms.net_wm_action_close,
            atoms.net_request_frame_extents,
            atoms.net_frame_extents,
            atoms.net_close_window,
            atoms.net_moveresize_window,
            atoms.net_wm_moveresize,
        ];
        let _ = conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms.net_supported,
            AtomEnum::ATOM,
            &supported,
        );
        let _ = conn.set_selection_owner(check_win, atoms.wm_sn, x11rb::CURRENT_TIME);
        let _ = conn.flush();

        let disp = display.unwrap_or("$DISPLAY");
        tracing::info!(
            "built-in frameless rootless X11 WM (seam-wm) active on display={disp} root=0x{root:x} check=0x{check_win:x}"
        );

        let mut wm = Self {
            conn,
            root,
            check_win,
            tray_win: 0,
            tray_colormap: 0,
            tray_icons: Vec::new(),
            atoms,
            managed: HashSet::new(),
            active: None,
        };
        wm.init_system_tray(screen_num);
        wm.adopt_existing();
        Ok(Some(wm))
    }

    fn init_system_tray(&mut self, screen_num: usize) {
        let existing_owner = self
            .conn
            .get_selection_owner(self.atoms.net_system_tray_sn)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.owner)
            .unwrap_or(0);
        if existing_owner != 0 {
            tracing::info!(
                "external XEmbed system tray already active (owner=0x{existing_owner:x}); seam-wm tray standing down"
            );
            return;
        }

        let screen = &self.conn.setup().roots[screen_num];
        let (tray_x, tray_y, tray_w, tray_h) =
            compute_tray_dock_geometry(screen.width_in_pixels, screen.height_in_pixels);
        let argb_visual = find_argb32_visual(screen);

        let Ok(tray_win) = self.conn.generate_id() else {
            return;
        };

        let mut colormap = 0;
        let created = if let Some(vis) = argb_visual {
            if let Ok(cm) = self.conn.generate_id() {
                if self
                    .conn
                    .create_colormap(ColormapAlloc::NONE, cm, self.root, vis)
                    .is_ok()
                {
                    colormap = cm;
                    self.conn
                        .create_window(
                            32,
                            tray_win,
                            self.root,
                            tray_x,
                            tray_y,
                            tray_w,
                            tray_h,
                            0,
                            WindowClass::INPUT_OUTPUT,
                            vis,
                            &CreateWindowAux::new()
                                .background_pixel(0)
                                .border_pixel(0)
                                .colormap(cm)
                                .override_redirect(1)
                                .event_mask(
                                    EventMask::SUBSTRUCTURE_NOTIFY
                                        | EventMask::SUBSTRUCTURE_REDIRECT,
                                ),
                        )
                        .ok()
                        .and_then(|c| c.check().ok())
                        .is_some()
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };

        if !created {
            if colormap != 0 {
                let _ = self.conn.free_colormap(colormap);
                colormap = 0;
            }
            let fallback_ok = self
                .conn
                .create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    tray_win,
                    self.root,
                    tray_x,
                    tray_y,
                    tray_w,
                    tray_h,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    0,
                    &CreateWindowAux::new()
                        .background_pixel(0)
                        .border_pixel(0)
                        .override_redirect(1)
                        .event_mask(
                            EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
                        ),
                )
                .ok()
                .and_then(|c| c.check().ok())
                .is_some();
            if !fallback_ok {
                tracing::warn!("seam-wm failed to create XEmbed system tray window");
                return;
            }
        }

        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            tray_win,
            self.atoms.net_wm_window_type,
            AtomEnum::ATOM,
            &[self.atoms.type_dock],
        );
        let _ = self.conn.change_property8(
            PropMode::REPLACE,
            tray_win,
            self.atoms.net_wm_name,
            self.atoms.utf8_string,
            b"seam-tray",
        );
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            tray_win,
            self.atoms.net_system_tray_orientation,
            AtomEnum::CARDINAL,
            &[SYSTEM_TRAY_ORIENTATION_HORZ],
        );
        if let Some(vis) = argb_visual.filter(|_| colormap != 0) {
            let _ = self.conn.change_property32(
                PropMode::REPLACE,
                tray_win,
                self.atoms.net_system_tray_visual,
                AtomEnum::VISUALID,
                &[vis],
            );
        }
        let _ = self.conn.map_window(tray_win);
        let _ = self.conn.set_selection_owner(
            tray_win,
            self.atoms.net_system_tray_sn,
            x11rb::CURRENT_TIME,
        );
        let acquired = self
            .conn
            .get_selection_owner(self.atoms.net_system_tray_sn)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.owner == tray_win);
        if !acquired {
            let _ = self.conn.destroy_window(tray_win);
            if colormap != 0 {
                let _ = self.conn.free_colormap(colormap);
            }
            return;
        }

        let manager_ev = ClientMessageEvent::new(
            32,
            self.root,
            self.atoms.manager,
            [
                x11rb::CURRENT_TIME,
                self.atoms.net_system_tray_sn,
                tray_win,
                0,
                0,
            ],
        );
        let _ = self
            .conn
            .send_event(false, self.root, EventMask::STRUCTURE_NOTIFY, manager_ev);
        let _ = self.conn.flush();

        self.tray_win = tray_win;
        self.tray_colormap = colormap;
        tracing::info!(
            "seam-wm XEmbed system tray active: _NET_SYSTEM_TRAY_S{screen_num} win=0x{tray_win:x} argb32={}",
            colormap != 0
        );
    }

    fn adopt_existing(&mut self) {
        let Ok(cookie) = self.conn.query_tree(self.root) else {
            return;
        };
        let Ok(tree) = cookie.reply() else {
            return;
        };
        let mut last_top = None;
        for xwin in tree.children {
            if xwin == self.check_win || xwin == self.tray_win {
                continue;
            }
            let Ok(attr_cookie) = self.conn.get_window_attributes(xwin) else {
                continue;
            };
            let Ok(attr) = attr_cookie.reply() else {
                continue;
            };
            if attr.override_redirect || attr.map_state != MapState::VIEWABLE {
                continue;
            }
            self.set_wm_state(xwin, 1);
            self.managed.insert(xwin);
            if !self.is_dock_or_desktop(xwin) {
                self.publish_allowed_actions(xwin);
                self.publish_frame_extents(xwin);
                last_top = Some(xwin);
            }
        }
        self.publish_client_list();
        if let Some(top) = last_top {
            self.activate_window(top);
        } else {
            self.publish_active_window(0);
        }
        let _ = self.conn.flush();
    }

    fn run(mut self, stop: Arc<AtomicBool>) {
        while !stop.load(Ordering::SeqCst) {
            let mut handled = false;
            loop {
                match self.conn.poll_for_event() {
                    Ok(Some(ev)) => {
                        handled = true;
                        self.handle_event(ev);
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!("seam-wm X11 event loop ended: {e}");
                        return;
                    }
                }
            }
            if handled {
                let _ = self.conn.flush();
            } else {
                thread::sleep(Duration::from_millis(8));
            }
        }
    }

    fn handle_event(&mut self, ev: Event) {
        match ev {
            Event::MapRequest(e) => {
                if e.window == self.check_win || e.window == self.tray_win {
                    return;
                }
                if self.tray_icons.contains(&e.window) {
                    let _ = self.conn.map_window(e.window);
                    return;
                }
                let _ = self
                    .conn
                    .configure_window(e.window, &ConfigureWindowAux::new().border_width(0));
                self.set_wm_state(e.window, 1);
                let _ = self.conn.map_window(e.window);
                self.managed.insert(e.window);
                self.publish_client_list();
                if !self.is_dock_or_desktop(e.window) {
                    self.publish_allowed_actions(e.window);
                    self.publish_frame_extents(e.window);
                    self.activate_window(e.window);
                }
                tracing::debug!("seam-wm mapped window 0x{:x}", e.window);
            }
            Event::ConfigureRequest(e) => {
                if let Some(slot) = self.tray_icons.iter().position(|&w| w == e.window) {
                    let x = tray_slot_x(slot);
                    let _ = self.conn.configure_window(
                        e.window,
                        &ConfigureWindowAux::new()
                            .x(x as i32)
                            .y(0)
                            .width(TRAY_ICON_SIZE as u32)
                            .height(TRAY_ICON_SIZE as u32)
                            .border_width(0),
                    );
                    return;
                }
                let aux = build_configure_aux_from_request(&e);
                let _ = self.conn.configure_window(e.window, &aux);
            }
            Event::ClientMessage(e) => {
                self.handle_client_message(e);
            }
            Event::UnmapNotify(e) => {
                if self.managed.remove(&e.window) {
                    self.set_wm_state(e.window, 0);
                    self.publish_client_list();
                    if self.active == Some(e.window) {
                        self.focus_fallback();
                    }
                }
            }
            Event::DestroyNotify(e) => {
                self.remove_tray_icon(e.window);
                if self.managed.remove(&e.window) {
                    self.publish_client_list();
                    if self.active == Some(e.window) {
                        self.focus_fallback();
                    }
                }
            }
            Event::ReparentNotify(e) => {
                if e.parent != self.tray_win {
                    self.remove_tray_icon(e.window);
                }
            }
            _ => {}
        }
    }

    fn handle_client_message(&mut self, ev: ClientMessageEvent) {
        if ev.type_ == self.atoms.net_system_tray_opcode {
            let data = ev.data.as_data32();
            if data[1] == SYSTEM_TRAY_REQUEST_DOCK {
                self.dock_tray_icon(data[2]);
            }
        } else if ev.type_ == self.atoms.net_active_window {
            if self.managed.contains(&ev.window) {
                self.activate_window(ev.window);
            }
        } else if ev.type_ == self.atoms.net_close_window {
            if ev.window != 0 && ev.window != self.root {
                self.send_wm_delete(ev.window);
            }
        } else if ev.type_ == self.atoms.net_moveresize_window {
            if ev.window != 0 && ev.window != self.root {
                let data = ev.data.as_data32();
                let flags = data[0];
                let mut aux = ConfigureWindowAux::new();
                if (flags & (1 << 8)) != 0 {
                    aux = aux.x(data[1] as i32);
                }
                if (flags & (1 << 9)) != 0 {
                    aux = aux.y(data[2] as i32);
                }
                if (flags & (1 << 10)) != 0 {
                    aux = aux.width(data[3].max(1));
                }
                if (flags & (1 << 11)) != 0 {
                    aux = aux.height(data[4].max(1));
                }
                let _ = self.conn.configure_window(ev.window, &aux);
            }
        } else if ev.type_ == self.atoms.net_wm_state {
            if ev.window != 0 && ev.window != self.root {
                let data = ev.data.as_data32();
                self.handle_net_wm_state(ev.window, data[0], data[1], data[2]);
            }
        } else if ev.type_ == self.atoms.net_request_frame_extents {
            if ev.window != 0 && ev.window != self.root {
                self.publish_frame_extents(ev.window);
            }
        }
    }

    fn publish_allowed_actions(&self, xwin: Window) {
        let actions = [
            self.atoms.net_wm_action_move,
            self.atoms.net_wm_action_resize,
            self.atoms.net_wm_action_minimize,
            self.atoms.net_wm_action_maximize_horz,
            self.atoms.net_wm_action_maximize_vert,
            self.atoms.net_wm_action_fullscreen,
            self.atoms.net_wm_action_above,
            self.atoms.net_wm_action_below,
            self.atoms.net_wm_action_close,
        ];
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            xwin,
            self.atoms.net_wm_allowed_actions,
            AtomEnum::ATOM,
            &actions,
        );
    }

    fn publish_frame_extents(&self, xwin: Window) {
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            xwin,
            self.atoms.net_frame_extents,
            AtomEnum::CARDINAL,
            &[0, 0, 0, 0],
        );
    }

    fn handle_net_wm_state(&self, xwin: Window, action: u32, prop1: Atom, prop2: Atom) {
        // Intentionally omit _NET_WM_STATE_HIDDEN: in Seam rootless mode, keeping the X11 window
        // mapped while minimizing the local OS window prevents UnmapNotify from tearing down the
        // local window and keeps it paint-ready on restore.
        let supported = [
            self.atoms.net_wm_state_maximized_horz,
            self.atoms.net_wm_state_maximized_vert,
            self.atoms.net_wm_state_fullscreen,
            self.atoms.net_wm_state_above,
            self.atoms.net_wm_state_below,
            self.atoms.net_wm_state_demands_attention,
            self.atoms.net_wm_state_skip_taskbar,
            self.atoms.net_wm_state_skip_pager,
        ];
        let mut states: Vec<Atom> = self
            .conn
            .get_property(false, xwin, self.atoms.net_wm_state, AtomEnum::ATOM, 0, 32)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_default();
        if apply_net_wm_state_action(
            &mut states,
            action,
            prop1,
            prop2,
            &supported,
            (self.atoms.net_wm_state_above, self.atoms.net_wm_state_below),
        ) {
            let _ = self.conn.change_property32(
                PropMode::REPLACE,
                xwin,
                self.atoms.net_wm_state,
                AtomEnum::ATOM,
                &states,
            );
        }
    }

    fn activate_window(&mut self, xwin: Window) {
        self.active = Some(xwin);
        self.handle_net_wm_state(
            xwin,
            NET_WM_STATE_REMOVE,
            self.atoms.net_wm_state_demands_attention,
            0,
        );
        let _ = self.conn.configure_window(
            xwin,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        );
        let _ = self
            .conn
            .set_input_focus(InputFocus::PARENT, xwin, x11rb::CURRENT_TIME);
        self.send_wm_protocol(xwin, self.atoms.wm_take_focus);
        self.publish_active_window(xwin);
    }

    fn focus_fallback(&mut self) {
        if let Some(&next) = self
            .managed
            .iter()
            .find(|&&w| !self.is_dock_or_desktop(w))
        {
            self.activate_window(next);
        } else {
            self.active = None;
            self.publish_active_window(0);
        }
    }

    fn set_wm_state(&self, xwin: Window, state: u32) {
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            xwin,
            self.atoms.wm_state,
            self.atoms.wm_state,
            &[state, 0],
        );
    }

    fn publish_active_window(&self, xwin: Window) {
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.root,
            self.atoms.net_active_window,
            AtomEnum::WINDOW,
            &[xwin],
        );
    }

    fn publish_client_list(&self) {
        let mut ids: Vec<u32> = self.managed.iter().copied().collect();
        ids.sort_unstable();
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.root,
            self.atoms.net_client_list,
            AtomEnum::WINDOW,
            &ids,
        );
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.root,
            self.atoms.net_client_list_stacking,
            AtomEnum::WINDOW,
            &ids,
        );
    }

    fn is_dock_or_desktop(&self, xwin: Window) -> bool {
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
        reply.value32().is_some_and(|mut atoms| {
            atoms.any(|a| a == self.atoms.type_dock || a == self.atoms.type_desktop)
        })
    }

    fn send_wm_protocol(&self, xwin: Window, proto: Atom) -> bool {
        let Ok(cookie) = self.conn.get_property(
            false,
            xwin,
            self.atoms.wm_protocols,
            AtomEnum::ATOM,
            0,
            32,
        ) else {
            return false;
        };
        let Ok(reply) = cookie.reply() else {
            return false;
        };
        let supported = reply
            .value32()
            .is_some_and(|mut atoms| atoms.any(|a| a == proto));
        if supported {
            let ev = ClientMessageEvent::new(
                32,
                xwin,
                self.atoms.wm_protocols,
                [proto, x11rb::CURRENT_TIME, 0, 0, 0],
            );
            let _ = self
                .conn
                .send_event(false, xwin, EventMask::NO_EVENT, ev);
        }
        supported
    }

    fn dock_tray_icon(&mut self, icon_win: Window) {
        if self.tray_win == 0
            || icon_win == 0
            || icon_win == self.tray_win
            || icon_win == self.check_win
            || icon_win == self.root
        {
            return;
        }
        let slot = if let Some(idx) = self.tray_icons.iter().position(|&w| w == icon_win) {
            idx
        } else {
            if self.tray_icons.len() >= TRAY_MAX_SLOTS {
                tracing::warn!(
                    "seam-wm tray dock full ({TRAY_MAX_SLOTS} icons); ignoring 0x{icon_win:x}"
                );
                return;
            }
            self.tray_icons.push(icon_win);
            self.tray_icons.len() - 1
        };
        if self.managed.remove(&icon_win) {
            self.publish_client_list();
        }
        let x = tray_slot_x(slot);
        let _ = self.conn.change_save_set(SetMode::INSERT, icon_win);
        let _ = self.conn.reparent_window(icon_win, self.tray_win, x, 0);
        let _ = self.conn.configure_window(
            icon_win,
            &ConfigureWindowAux::new()
                .x(x as i32)
                .y(0)
                .width(TRAY_ICON_SIZE as u32)
                .height(TRAY_ICON_SIZE as u32)
                .border_width(0),
        );
        let _ = self.conn.map_window(icon_win);
        let embed_ev = ClientMessageEvent::new(
            32,
            icon_win,
            self.atoms.xembed,
            [
                x11rb::CURRENT_TIME,
                XEMBED_EMBEDDED_NOTIFY,
                0,
                self.tray_win,
                XEMBED_VERSION,
            ],
        );
        let _ = self
            .conn
            .send_event(false, icon_win, EventMask::NO_EVENT, embed_ev);
        tracing::info!("seam-wm docked XEmbed tray icon 0x{icon_win:x} at slot {slot}");
    }

    fn remove_tray_icon(&mut self, icon_win: Window) {
        let Some(pos) = self.tray_icons.iter().position(|&w| w == icon_win) else {
            return;
        };
        self.tray_icons.remove(pos);
        let _ = self.conn.change_save_set(SetMode::DELETE, icon_win);
        for (slot, &w) in self.tray_icons.iter().enumerate() {
            let x = tray_slot_x(slot);
            let _ = self
                .conn
                .configure_window(w, &ConfigureWindowAux::new().x(x as i32).y(0));
        }
    }

    fn send_wm_delete(&self, xwin: Window) {
        if !self.send_wm_protocol(xwin, self.atoms.wm_delete_window) {
            let _ = self.conn.destroy_window(xwin);
        }
    }
}

impl Drop for RootlessWm {
    fn drop(&mut self) {
        for atom in [
            self.atoms.net_supporting_wm_check,
            self.atoms.net_supported,
            self.atoms.net_active_window,
            self.atoms.net_client_list,
            self.atoms.net_client_list_stacking,
        ] {
            let _ = self.conn.delete_property(self.root, atom);
        }
        if self.tray_win != 0 {
            for &w in &self.tray_icons {
                let _ = self.conn.unmap_window(w);
                let _ = self.conn.reparent_window(w, self.root, 0, 0);
                let _ = self.conn.change_save_set(SetMode::DELETE, w);
            }
            let _ = self.conn.destroy_window(self.tray_win);
        }
        if self.tray_colormap != 0 {
            let _ = self.conn.free_colormap(self.tray_colormap);
        }
        let _ = self.conn.destroy_window(self.check_win);
        let _ = self.conn.flush();
    }
}

fn find_argb32_visual(screen: &Screen) -> Option<Visualid> {
    screen
        .allowed_depths
        .iter()
        .find(|d| d.depth == 32)
        .and_then(|d| {
            d.visuals
                .iter()
                .find(|v| v.class == VisualClass::TRUE_COLOR)
                .map(|v| v.visual_id)
        })
}

fn compute_tray_dock_geometry(screen_w: u16, screen_h: u16) -> (i16, i16, u16, u16) {
    let tray_w = (TRAY_ICON_SIZE * TRAY_MAX_SLOTS as u16).min(screen_w.max(TRAY_ICON_SIZE));
    let tray_h = TRAY_ICON_SIZE;
    let x = screen_w.saturating_sub(tray_w) as i16;
    let y = screen_h.saturating_sub(tray_h) as i16;
    (x, y, tray_w, tray_h)
}

fn tray_slot_x(slot: usize) -> i16 {
    (slot as i16).saturating_mul(TRAY_ICON_SIZE as i16)
}

fn apply_net_wm_state_action(
    states: &mut Vec<Atom>,
    action: u32,
    prop1: Atom,
    prop2: Atom,
    supported: &[Atom],
    above_below: (Atom, Atom),
) -> bool {
    let (above, below) = above_below;
    let mut changed = false;
    for prop in [prop1, prop2] {
        if prop == 0 || !supported.contains(&prop) {
            continue;
        }
        let present = states.contains(&prop);
        let added = match action {
            NET_WM_STATE_REMOVE => {
                if present {
                    states.retain(|&a| a != prop);
                    changed = true;
                }
                false
            }
            NET_WM_STATE_ADD => {
                if !present {
                    states.push(prop);
                    changed = true;
                }
                true
            }
            NET_WM_STATE_TOGGLE => {
                if present {
                    states.retain(|&a| a != prop);
                    changed = true;
                    false
                } else {
                    states.push(prop);
                    changed = true;
                    true
                }
            }
            _ => false,
        };
        if added {
            // _NET_WM_STATE_ABOVE and _NET_WM_STATE_BELOW are mutually exclusive per EWMH.
            let opposite = if prop == above && below != 0 {
                Some(below)
            } else if prop == below && above != 0 {
                Some(above)
            } else {
                None
            };
            if let Some(opp) = opposite {
                if states.contains(&opp) {
                    states.retain(|&a| a != opp);
                    changed = true;
                }
            }
        }
    }
    changed
}

fn build_configure_aux_from_request(ev: &ConfigureRequestEvent) -> ConfigureWindowAux {
    build_configure_aux(
        ev.value_mask,
        ev.x,
        ev.y,
        ev.width,
        ev.height,
        ev.sibling,
        ev.stack_mode,
    )
}

fn build_configure_aux(
    mask: ConfigWindow,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    sibling: Window,
    stack_mode: StackMode,
) -> ConfigureWindowAux {
    let mut aux = ConfigureWindowAux::new();
    if mask.contains(ConfigWindow::X) {
        aux = aux.x(x as i32);
    }
    if mask.contains(ConfigWindow::Y) {
        aux = aux.y(y as i32);
    }
    if mask.contains(ConfigWindow::WIDTH) {
        aux = aux.width(width.max(1) as u32);
    }
    if mask.contains(ConfigWindow::HEIGHT) {
        aux = aux.height(height.max(1) as u32);
    }
    if mask.contains(ConfigWindow::BORDER_WIDTH) {
        // Keep all windows strictly frameless.
        aux = aux.border_width(0);
    }
    if mask.contains(ConfigWindow::SIBLING) {
        aux = aux.sibling(sibling);
    }
    if mask.contains(ConfigWindow::STACK_MODE) {
        aux = aux.stack_mode(stack_mode);
    }
    aux
}

/// Spawns the built-in frameless rootless X11 WM background thread when no external
/// WM is running on `display`. Returns `None` if another WM is active or X11 is unavailable.
pub fn spawn_rootless_wm(
    display: Option<String>,
    stop: Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    match RootlessWm::try_start(display.as_deref()) {
        Ok(Some(wm)) => thread::Builder::new()
            .name("seam-x11-wm".into())
            .spawn(move || wm.run(stop))
            .ok(),
        Ok(None) => None,
        Err(e) => {
            tracing::warn!("failed to start built-in seam-wm: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        apply_net_wm_state_action, build_configure_aux, compute_tray_dock_geometry, tray_slot_x,
        NET_WM_STATE_ADD, NET_WM_STATE_REMOVE, NET_WM_STATE_TOGGLE,
    };
    use x11rb::protocol::xproto::{ConfigWindow, StackMode};

    #[test]
    fn configure_request_mask_maps_fields_and_strips_border() {
        let mask = ConfigWindow::X
            | ConfigWindow::WIDTH
            | ConfigWindow::HEIGHT
            | ConfigWindow::BORDER_WIDTH
            | ConfigWindow::STACK_MODE;
        let aux = build_configure_aux(mask, 40, 80, 0, 600, 0x99, StackMode::ABOVE);
        assert_eq!(aux.x, Some(40));
        assert_eq!(aux.y, None);
        assert_eq!(aux.width, Some(1));
        assert_eq!(aux.height, Some(600));
        assert_eq!(aux.border_width, Some(0));
        assert_eq!(aux.sibling, None);
        assert_eq!(aux.stack_mode, Some(StackMode::ABOVE));
    }

    #[test]
    fn tray_dock_geometry_and_slots_stay_within_screen() {
        assert_eq!(compute_tray_dock_geometry(3840, 2160), (3328, 2128, 512, 32));
        assert_eq!(compute_tray_dock_geometry(320, 240), (0, 208, 320, 32));
        assert_eq!(tray_slot_x(0), 0);
        assert_eq!(tray_slot_x(3), 96);
    }

    #[test]
    fn net_wm_state_action_adds_toggles_removes_and_keeps_above_below_exclusive() {
        let supported = [10, 11, 12, 13, 14];
        let above_below = (13, 14);
        let mut states = Vec::new();
        assert!(apply_net_wm_state_action(
            &mut states,
            NET_WM_STATE_ADD,
            10,
            11,
            &supported,
            above_below,
        ));
        assert_eq!(states, vec![10, 11]);
        // Unsupported or zero atoms are ignored.
        assert!(!apply_net_wm_state_action(
            &mut states,
            NET_WM_STATE_ADD,
            99,
            0,
            &supported,
            above_below,
        ));
        // Toggle removes both maximized atoms.
        assert!(apply_net_wm_state_action(
            &mut states,
            NET_WM_STATE_TOGGLE,
            10,
            11,
            &supported,
            above_below,
        ));
        assert!(states.is_empty());
        // Toggle adds them back, then REMOVE clears one.
        assert!(apply_net_wm_state_action(
            &mut states,
            NET_WM_STATE_TOGGLE,
            10,
            11,
            &supported,
            above_below,
        ));
        assert!(apply_net_wm_state_action(
            &mut states,
            NET_WM_STATE_REMOVE,
            10,
            0,
            &supported,
            above_below,
        ));
        assert_eq!(states, vec![11]);
        // ABOVE and BELOW are mutually exclusive.
        assert!(apply_net_wm_state_action(
            &mut states,
            NET_WM_STATE_ADD,
            13,
            0,
            &supported,
            above_below,
        ));
        assert_eq!(states, vec![11, 13]);
        assert!(apply_net_wm_state_action(
            &mut states,
            NET_WM_STATE_ADD,
            14,
            0,
            &supported,
            above_below,
        ));
        assert_eq!(states, vec![11, 14]);
    }
}
