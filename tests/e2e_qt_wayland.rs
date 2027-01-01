#![cfg(target_os = "linux")]

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use wlcast_core::webrtc::{ClientConnection, ClientEvent};
use wlcast_proto::{TrayMenuItem, WindowKind, WindowMeta, C2S, S2C};
use wlcast_server::{spawn_server, CaptureMode, ServerConfig};

static CRYPTO_INIT: Once = Once::new();

fn init_crypto() {
    CRYPTO_INIT.call_once(|| {
        str0m::crypto::from_feature_flags().install_process_default();
    });
}

fn make_temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("seam-{prefix}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod temp dir");
    dir
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);
impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

struct HarnessState {
    windows: HashMap<u32, WindowMeta>,
    destroyed: HashSet<u32>,
    atlas_wins: HashSet<u32>,
    ime_enabled: HashMap<u32, bool>,
    tray_id: Option<String>,
    tray_menu: Vec<TrayMenuItem>,
}

impl HarnessState {
    fn new() -> Self {
        Self {
            windows: HashMap::new(),
            destroyed: HashSet::new(),
            atlas_wins: HashSet::new(),
            ime_enabled: HashMap::new(),
            tray_id: None,
            tray_menu: Vec::new(),
        }
    }

    fn ingest(&mut self, ev: ClientEvent) {
        if let ClientEvent::Control(msg) = ev {
            match msg {
                S2C::WindowCreate(meta) => {
                    self.destroyed.remove(&meta.win_id);
                    self.windows.insert(meta.win_id, meta);
                }
                S2C::WindowUpdate(patch) => {
                    if let Some(m) = self.windows.get_mut(&patch.win_id) {
                        if let Some(w) = patch.w {
                            m.w = w;
                        }
                        if let Some(h) = patch.h {
                            m.h = h;
                        }
                        if let Some(title) = patch.title {
                            m.title = title;
                        }
                    }
                }
                S2C::WindowDestroy { win_id } => {
                    self.windows.remove(&win_id);
                    self.destroyed.insert(win_id);
                }
                S2C::AtlasLayout { slots, .. } => {
                    self.atlas_wins = slots.into_iter().map(|s| s.win_id).collect();
                }
                S2C::TrayUpdate { id, .. } => {
                    self.tray_id = Some(id);
                }
                S2C::TrayMenuUpdate { items, .. } => {
                    self.tray_menu = items;
                }
                S2C::ImeState {
                    win_id, enabled, ..
                } => {
                    self.ime_enabled.insert(win_id, enabled);
                }
                _ => {}
            }
        }
    }

    fn drain_until<F>(&mut self, client: &ClientConnection, timeout: Duration, mut pred: F) -> bool
    where
        F: FnMut(&Self) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            while let Ok(ev) = client.events.try_recv() {
                self.ingest(ev);
            }
            if pred(self) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let wait = (deadline - now).min(Duration::from_millis(25));
            if let Ok(ev) = client.events.recv_timeout(wait) {
                self.ingest(ev);
            }
        }
    }
}

fn read_events_log(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn wait_for_log_contains(
    state: &mut HarnessState,
    client: &ClientConnection,
    path: &Path,
    needle: &str,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        while let Ok(ev) = client.events.try_recv() {
            state.ingest(ev);
        }
        if read_events_log(path).contains(needle) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let wait = (deadline - now).min(Duration::from_millis(25));
        if let Ok(ev) = client.events.recv_timeout(wait) {
            state.ingest(ev);
        }
    }
}

fn click_window(client: &ClientConnection, win_id: u32, x: f32, y: f32) {
    client.send_reliable(C2S::PointerMove { win_id, x, y });
    std::thread::sleep(Duration::from_millis(20));
    client.send_reliable(C2S::PointerButton {
        win_id,
        button: 1,
        pressed: true,
    });
    std::thread::sleep(Duration::from_millis(30));
    client.send_reliable(C2S::PointerButton {
        win_id,
        button: 1,
        pressed: false,
    });
}

fn qt6_wayland_available() -> bool {
    Command::new("python3")
        .args(["-c", "import PyQt6.QtWidgets, dbus, gi.repository.GLib"])
        .status()
        .is_ok_and(|s| s.success())
}

/// Full end-to-end regression suite running a real PyQt6 + qt6-wayland application
/// against `wlcast-server` (Wayland compositor + WebRTC + real `seam-tray-bridge.py` + D-Bus):
/// 1. Main `QMainWindow` mapping + SNI tray + `dbusmenu` sync.
/// 2. Hamburger `QMenu` popup -> clicking "设置" -> Settings `QDialog` toplevel opens & closes.
/// 3. Emoji `Qt::Popup` -> switching to "自定义表情" tab keeps popup open -> sticker click succeeds.
/// 4. Outside click dismisses `Qt::Popup`.
/// 5. Real `wl_keyboard` (`C2S::KeyEvent`) typing into `QLineEdit`.
/// 6. Close-to-tray (`closeEvent` -> `hide()` -> `attach(None)` unmap) -> SNI `TrayActivate` remaps main window.
/// 7. Tray right-click `dbusmenu` (`C2S::TrayMenuClick`) opens Settings dialog.
#[test]
fn e2e_qt6_wayland_wechat_full_workflow() {
    if !qt6_wayland_available() {
        panic!("PyQt6 / dbus / PyGObject not installed (install python3-pyqt6 qt6-wayland python3-dbus python3-gi)");
    }

    init_crypto();
    let tmp = TempDirGuard(make_temp_dir("qt6-e2e"));
    let events_log = tmp.0.join("events.jsonl");
    let socket_name = format!("seam-qt6-e2e-{}", std::process::id());

    // 1. Start an isolated ephemeral D-Bus session daemon.
    let mut dbus_child = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn dbus-daemon");
    let dbus_stdout = dbus_child.stdout.take().expect("dbus-daemon stdout");
    let mut dbus_reader = BufReader::new(dbus_stdout);
    let mut dbus_addr = String::new();
    dbus_reader
        .read_line(&mut dbus_addr)
        .expect("read dbus-daemon address");
    let dbus_addr = dbus_addr.trim().to_string();
    assert!(!dbus_addr.is_empty(), "empty DBUS_SESSION_BUS_ADDRESS");
    let _dbus_guard = ChildGuard::new(dbus_child);

    // 2. Reserve an ephemeral UDP port for seam-tray-bridge.py.
    let tray_listen_addr = {
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").expect("probe tray port");
        probe.local_addr().unwrap().to_string()
    };
    let notify_bind_addr = {
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").expect("probe notify port");
        probe.local_addr().unwrap().to_string()
    };

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let tray_bridge_script = manifest_dir.join("scripts/seam-tray-bridge.py");
    let qt_harness_script = manifest_dir.join("tests/fixtures/qt_wechat_harness.py");

    let mut tray_bridge = Command::new("python3")
        .arg(&tray_bridge_script)
        .env("DBUS_SESSION_BUS_ADDRESS", &dbus_addr)
        .env("SEAM_TRAY_LISTEN_ADDR", &tray_listen_addr)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn seam-tray-bridge.py");
    let tray_stderr = tray_bridge.stderr.take().expect("seam-tray-bridge stderr");
    let mut tray_reader = BufReader::new(tray_stderr);
    let mut tray_ready = false;
    loop {
        let mut line = String::new();
        let n = tray_reader
            .read_line(&mut line)
            .expect("read seam-tray-bridge stderr");
        if n == 0 {
            break;
        }
        eprint!("{line}");
        if line.contains("seam-tray-bridge listening") {
            tray_ready = true;
            break;
        }
    }
    assert!(
        tray_ready,
        "seam-tray-bridge.py exited before reporting listening readiness"
    );
    std::thread::spawn(move || {
        let mut line = String::new();
        while tray_reader.read_line(&mut line).unwrap_or(0) > 0 {
            eprint!("{line}");
            line.clear();
        }
    });
    let _tray_guard = ChildGuard::new(tray_bridge);

    // 3. Spawn real wlcast-server in Wayland compositor mode.
    let prev_xdg = std::env::var_os("XDG_RUNTIME_DIR");
    let prev_tray = std::env::var_os("SEAM_TRAY_BRIDGE_ADDR");
    let prev_notify = std::env::var_os("SEAM_NOTIFY_BIND_ADDR");
    unsafe {
        std::env::set_var("XDG_RUNTIME_DIR", &tmp.0);
        std::env::set_var("SEAM_TRAY_BRIDGE_ADDR", &tray_listen_addr);
        std::env::set_var("SEAM_NOTIFY_BIND_ADDR", &notify_bind_addr);
    }

    let server = spawn_server(ServerConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        mode: CaptureMode::Wayland {
            socket: Some(socket_name.clone()),
            xwayland: false,
        },
        atlas_w: 1920,
        atlas_h: 1080,
        fps: 30,
        ..ServerConfig::default()
    })
    .expect("spawn wlcast-server in Wayland mode");

    let socket_name = server
        .wayland_socket
        .clone()
        .expect("server should expose wayland_socket");
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR set by server");

    let client = ClientConnection::connect(server.addr, "127.0.0.1".parse().unwrap(), None)
        .expect("connect WebRTC client");

    let mut state = HarnessState::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut is_connected = false;
    while Instant::now() < deadline {
        if let Ok(ev) = client.events.recv_timeout(Duration::from_millis(50)) {
            if matches!(ev, ClientEvent::Connected) {
                is_connected = true;
            }
            state.ingest(ev);
        }
        if is_connected {
            break;
        }
    }
    assert!(is_connected, "WebRTC client failed to connect");

    // 4. Launch real PyQt6 + qt6-wayland WeChat harness.
    // Note: QT_IM_MODULE must be unset on Qt 6.4 so QWaylandIntegration selects its
    // built-in QWaylandInputContext (zwp_text_input_v3).
    let qt_child = Command::new("python3")
        .arg(&qt_harness_script)
        .arg(&events_log)
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env("WAYLAND_DISPLAY", &socket_name)
        .env("QT_QPA_PLATFORM", "wayland")
        .env_remove("QT_IM_MODULE")
        .env("QT_WAYLAND_DISABLE_WINDOWDECORATION", "1")
        .env("DBUS_SESSION_BUS_ADDRESS", &dbus_addr)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn qt_wechat_harness.py");
    let _qt_guard = ChildGuard::new(qt_child);

    // Phase 1: Main QMainWindow + SNI tray + dbusmenu appear.
    assert!(
        state.drain_until(&client, Duration::from_secs(15), |s| {
            let has_main = s
                .windows
                .values()
                .any(|w| w.kind == WindowKind::Toplevel && w.title == "Qt WeChat Harness");
            let has_tray = s.tray_id.is_some();
            let has_menu = s.tray_menu.iter().any(|m| m.label.contains("打开设置"));
            has_main && has_tray && has_menu
        }),
        "Phase 1 failed: main window / tray / dbusmenu did not appear. windows={:?}, tray={:?}, menu={:?}, log={}",
        state.windows,
        state.tray_id,
        state.tray_menu,
        read_events_log(&events_log)
    );

    let main_win = state
        .windows
        .values()
        .find(|w| w.kind == WindowKind::Toplevel && w.title == "Qt WeChat Harness")
        .unwrap()
        .win_id;
    let tray_id = state.tray_id.clone().unwrap();

    // Wait briefly for dc-ctrl/dc-input channels to settle and focus main window.
    client.send_reliable(C2S::WindowFocus {
        win_id: main_win,
        focused: true,
    });
    std::thread::sleep(Duration::from_millis(150));

    // Phase 2: Hamburger QMenu -> Click "设置" -> Settings QDialog opens & closes.
    click_window(&client, main_win, 80.0, 30.0);
    assert!(
        state.drain_until(&client, Duration::from_secs(8), |s| {
            s.windows
                .values()
                .any(|w| w.kind == WindowKind::Popup && w.parent_id == Some(main_win))
        }),
        "Phase 2 failed: hamburger QMenu popup did not map. log={}",
        read_events_log(&events_log)
    );
    let menu_popup = state
        .windows
        .values()
        .find(|w| w.kind == WindowKind::Popup && w.parent_id == Some(main_win))
        .unwrap()
        .clone();

    // Click "设置" (second of two items -> lower half of QMenu).
    click_window(
        &client,
        menu_popup.win_id,
        (menu_popup.w as f32) * 0.5,
        (menu_popup.h as f32) * 0.75,
    );
    assert!(
        state.drain_until(&client, Duration::from_secs(8), |s| {
            s.windows
                .values()
                .any(|w| w.kind == WindowKind::Toplevel && w.title == "微信设置")
        }),
        "Phase 2 failed: Settings QDialog ('微信设置') did not open after clicking QMenu item. windows={:?}, log={}",
        state.windows,
        read_events_log(&events_log)
    );
    let settings_win = state
        .windows
        .values()
        .find(|w| w.kind == WindowKind::Toplevel && w.title == "微信设置")
        .unwrap()
        .win_id;

    // Close Settings dialog cleanly.
    client.send_reliable(C2S::WindowClose {
        win_id: settings_win,
    });
    assert!(
        state.drain_until(&client, Duration::from_secs(6), |s| {
            !s.windows.contains_key(&settings_win)
        }),
        "Phase 2 failed: Settings dialog did not unmap after WindowClose"
    );

    // Re-focus main window.
    client.send_reliable(C2S::WindowFocus {
        win_id: main_win,
        focused: true,
    });
    std::thread::sleep(Duration::from_millis(100));

    // Phase 3: Emoji Qt::Popup -> Switch to "自定义表情" tab -> popup MUST stay alive -> click sticker.
    click_window(&client, main_win, 220.0, 30.0);
    assert!(
        state.drain_until(&client, Duration::from_secs(8), |s| {
            s.windows
                .values()
                .any(|w| w.kind == WindowKind::Popup && w.parent_id == Some(main_win))
        }),
        "Phase 3 failed: EmojiPopup did not map. log={}",
        read_events_log(&events_log)
    );
    let emoji_win = state
        .windows
        .values()
        .find(|w| w.kind == WindowKind::Popup && w.parent_id == Some(main_win))
        .unwrap()
        .win_id;

    // Click "自定义表情" tab at (240, 24) inside EmojiPopup.
    click_window(&client, emoji_win, 240.0, 24.0);
    assert!(
        wait_for_log_contains(
            &mut state,
            &client,
            &events_log,
            "\"tab\": \"custom\"",
            Duration::from_secs(6)
        ),
        "Phase 3 failed: switching to custom emoji tab was not received by Qt. log={}",
        read_events_log(&events_log)
    );
    // Verify popup stays alive for 300ms after tab switch (does not prematurely disappear).
    let stay_until = Instant::now() + Duration::from_millis(300);
    while Instant::now() < stay_until {
        while let Ok(ev) = client.events.try_recv() {
            state.ingest(ev);
        }
        assert!(
            state.windows.contains_key(&emoji_win),
            "Phase 3 failed: EmojiPopup prematurely disappeared after switching to custom tab!"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // Click sticker inside custom tab at (160, 140).
    click_window(&client, emoji_win, 160.0, 140.0);
    assert!(
        wait_for_log_contains(
            &mut state,
            &client,
            &events_log,
            "\"event\": \"sticker_selected\"",
            Duration::from_secs(6)
        ),
        "Phase 3 failed: sticker click inside custom tab did not fire. log={}",
        read_events_log(&events_log)
    );
    assert!(
        state.drain_until(&client, Duration::from_secs(5), |s| {
            !s.windows.contains_key(&emoji_win)
        }),
        "Phase 3 failed: EmojiPopup did not close after sticker selection"
    );

    // Phase 4: Re-open EmojiPopup and click outside on main window -> popup dismisses.
    click_window(&client, main_win, 220.0, 30.0);
    assert!(
        state.drain_until(&client, Duration::from_secs(6), |s| {
            s.windows
                .values()
                .any(|w| w.kind == WindowKind::Popup && w.parent_id == Some(main_win))
        }),
        "Phase 4 failed: EmojiPopup did not re-open"
    );
    let emoji_win_2 = state
        .windows
        .values()
        .find(|w| w.kind == WindowKind::Popup && w.parent_id == Some(main_win))
        .unwrap()
        .win_id;
    click_window(&client, main_win, 500.0, 300.0);
    assert!(
        state.drain_until(&client, Duration::from_secs(6), |s| {
            !s.windows.contains_key(&emoji_win_2)
        }),
        "Phase 4 failed: EmojiPopup did not dismiss on outside click"
    );

    // Phase 5: Real wl_keyboard typing (C2S::KeyEvent) into Qt6 QLineEdit.
    // (zwp_text_input_v3 Chinese IME is covered by e2e_wayland.rs; Ubuntu 24.04 ships Qt 6.4
    // which predates Qt 6.6's QWaylandTextInputv3.)
    click_window(&client, main_win, 100.0, 102.0);
    std::thread::sleep(Duration::from_millis(80));
    for keycode in [35u32, 23u32] {
        // Linux evdev KEY_H (35), KEY_I (23) -> "hi"
        client.send_reliable(C2S::KeyEvent {
            keycode,
            pressed: true,
            modifiers: 0,
        });
        std::thread::sleep(Duration::from_millis(20));
        client.send_reliable(C2S::KeyEvent {
            keycode,
            pressed: false,
            modifiers: 0,
        });
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        wait_for_log_contains(
            &mut state,
            &client,
            &events_log,
            "\"text\": \"hi\"",
            Duration::from_secs(6)
        ),
        "Phase 5 failed: QLineEdit did not receive wl_keyboard KeyEvent input. log={}",
        read_events_log(&events_log)
    );

    // Phase 6: Close-to-tray (WindowClose -> Qt hide() -> attach(None) unmap) -> SNI TrayActivate -> remap.
    client.send_reliable(C2S::WindowClose { win_id: main_win });
    assert!(
        wait_for_log_contains(
            &mut state,
            &client,
            &events_log,
            "\"event\": \"closed_to_tray\"",
            Duration::from_secs(6)
        ),
        "Phase 6 failed: Qt closeEvent did not log closed_to_tray. log={}",
        read_events_log(&events_log)
    );
    assert!(
        state.drain_until(&client, Duration::from_secs(6), |s| {
            !s.windows.contains_key(&main_win)
        }),
        "Phase 6 failed: main window did not unmap after close-to-tray hide()"
    );

    // Click systray icon -> D-Bus SNI Activate -> Qt show() -> bufferless remap + configure -> new Toplevel.
    client.send_reliable(C2S::TrayActivate {
        id: tray_id.clone(),
        x: 0,
        y: 0,
    });
    assert!(
        wait_for_log_contains(
            &mut state,
            &client,
            &events_log,
            "\"event\": \"tray_restored\"",
            Duration::from_secs(6)
        ),
        "Phase 6 failed: SNI TrayActivate did not reach Qt. log={}",
        read_events_log(&events_log)
    );
    assert!(
        state.drain_until(&client, Duration::from_secs(8), |s| {
            s.windows.values().any(|w| {
                w.kind == WindowKind::Toplevel
                    && w.title == "Qt WeChat Harness"
                    && s.atlas_wins.contains(&w.win_id)
            })
        }),
        "Phase 6 failed: main window did not remap into Atlas after tray restore! windows={:?}, atlas={:?}, log={}",
        state.windows,
        state.atlas_wins,
        read_events_log(&events_log)
    );

    // Phase 7: Tray right-click dbusmenu ("打开设置", item_id=101) opens Settings dialog.
    client.send_reliable(C2S::TrayMenuClick {
        id: tray_id,
        item_id: 101,
    });
    assert!(
        state.drain_until(&client, Duration::from_secs(8), |s| {
            s.windows
                .values()
                .any(|w| w.kind == WindowKind::Toplevel && w.title == "微信设置")
        }),
        "Phase 7 failed: TrayMenuClick(101) did not open Settings dialog. windows={:?}, log={}",
        state.windows,
        read_events_log(&events_log)
    );

    // Restore environment variables.
    unsafe {
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_RUNTIME_DIR", v),
            None => std::env::remove_var("XDG_RUNTIME_DIR"),
        }
        match prev_tray {
            Some(v) => std::env::set_var("SEAM_TRAY_BRIDGE_ADDR", v),
            None => std::env::remove_var("SEAM_TRAY_BRIDGE_ADDR"),
        }
        match prev_notify {
            Some(v) => std::env::set_var("SEAM_NOTIFY_BIND_ADDR", v),
            None => std::env::remove_var("SEAM_NOTIFY_BIND_ADDR"),
        }
    }
}
