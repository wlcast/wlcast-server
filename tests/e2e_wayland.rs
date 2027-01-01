#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use wlcast_core::webrtc::{ClientConnection, ClientEvent};
use wlcast_proto::{AtlasSlot, WindowStateAction, C2S, S2C};
use wlcast_server::url_router::{cli_open_url, UrlRoutingConfig};
use wlcast_server::{spawn_server, CaptureMode, ServerConfig};

use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, QueueHandle};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

static CRYPTO_INIT: Once = Once::new();
static TEST_LOCK: Mutex<()> = Mutex::new(());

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
    let dir = std::env::temp_dir().join(format!(
        "seam-{prefix}-{}-{nanos}",
        std::process::id()
    ));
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
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self.0.as_mut() {
            Some(c) => c.try_wait(),
            None => Ok(None),
        }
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

fn wait_for_file_contains(path: &Path, needle: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(content) = fs::read_to_string(path) {
            if content.contains(needle) {
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Synthetic native Wayland client (`xdg_toplevel` + `wl_shm` Xrgb8888 solid buffer).
struct WlTestState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    configured: bool,
    saw_maximized: Arc<AtomicBool>,
    saw_close: Arc<AtomicBool>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for WlTestState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind::<wl_compositor::WlCompositor, _, _>(
                        name,
                        version.min(4),
                        qh,
                        (),
                    ));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind::<wl_shm::WlShm, _, _>(
                        name,
                        version.min(1),
                        qh,
                        (),
                    ));
                }
                "xdg_wm_base" => {
                    state.wm_base = Some(registry.bind::<xdg_wm_base::XdgWmBase, _, _>(
                        name,
                        version.min(3),
                        qh,
                        (),
                    ));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for WlTestState {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for WlTestState {
    fn event(
        state: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            state.configured = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for WlTestState {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { states, .. } => {
                let max_val = xdg_toplevel::State::Maximized as u32;
                if states
                    .chunks_exact(4)
                    .any(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]) == max_val)
                {
                    state.saw_maximized.store(true, Ordering::SeqCst);
                }
            }
            xdg_toplevel::Event::Close => {
                state.saw_close.store(true, Ordering::SeqCst);
            }
            _ => {}
        }
    }
}

delegate_noop!(WlTestState: ignore wl_compositor::WlCompositor);
delegate_noop!(WlTestState: ignore wl_surface::WlSurface);
delegate_noop!(WlTestState: ignore wl_shm::WlShm);
delegate_noop!(WlTestState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(WlTestState: ignore wl_buffer::WlBuffer);

fn create_solid_shm_buffer<S>(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<S>,
    tmp_dir: &Path,
    seq: u32,
    w: i32,
    h: i32,
    rgb: (u8, u8, u8),
) -> (wl_shm_pool::WlShmPool, wl_buffer::WlBuffer)
where
    S: wayland_client::Dispatch<wl_shm_pool::WlShmPool, ()>
        + wayland_client::Dispatch<wl_buffer::WlBuffer, ()>
        + 'static,
{
    let stride = w * 4;
    let byte_len = (stride * h) as usize;
    let path = tmp_dir.join(format!("shm-{seq}.bin"));
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .expect("create shm backing file");
    let _ = fs::remove_file(&path);

    let pixel = [rgb.2, rgb.1, rgb.0, 0xff]; // Xrgb8888 little-endian: B, G, R, X
    let mut data = Vec::with_capacity(byte_len);
    for _ in 0..(w * h) {
        data.extend_from_slice(&pixel);
    }
    file.write_all(&data).expect("write shm pixels");
    file.flush().expect("flush shm file");

    let pool = shm.create_pool(file.as_fd(), byte_len as i32, qh, ());
    let buffer = pool.create_buffer(0, w, h, stride, wl_shm::Format::Xrgb8888, qh, ());
    (pool, buffer)
}

/// Create an `Argb8888` buffer (`w x h`) with a `margin`-px fully transparent outer
/// border (`alpha = 0`) surrounding an opaque solid RGB center (`alpha = 255`).
fn create_argb_shadow_shm_buffer<S>(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<S>,
    tmp_dir: &Path,
    seq: u32,
    w: i32,
    h: i32,
    margin: i32,
    rgb: (u8, u8, u8),
) -> (wl_shm_pool::WlShmPool, wl_buffer::WlBuffer)
where
    S: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ()> + 'static,
{
    let stride = w * 4;
    let byte_len = (stride * h) as usize;
    let path = tmp_dir.join(format!("shm-argb-{seq}.bin"));
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .expect("create argb shm backing file");
    let _ = fs::remove_file(&path);

    let opaque = [rgb.2, rgb.1, rgb.0, 0xff]; // Argb8888 little-endian: B, G, R, A
    let mut data = vec![0u8; byte_len];
    for y in margin..(h - margin) {
        let row_off = (y * stride) as usize;
        for x in margin..(w - margin) {
            let off = row_off + (x * 4) as usize;
            data[off..off + 4].copy_from_slice(&opaque);
        }
    }
    file.write_all(&data).expect("write argb shm pixels");
    file.flush().expect("flush argb shm file");

    let pool = shm.create_pool(file.as_fd(), byte_len as i32, qh, ());
    let buffer = pool.create_buffer(0, w, h, stride, wl_shm::Format::Argb8888, qh, ());
    (pool, buffer)
}

/// 1. Session Manager, `.desktop` App Launcher, URL Routing & Reconnect Race E2E (Wayland server).
#[test]
fn e2e_session_manager_launcher_url_routing_and_reconnect() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    init_crypto();

    let tmp = TempDirGuard(make_temp_dir("e2e-session"));
    let apps_dir = tmp.0.join("applications");
    fs::create_dir_all(&apps_dir).unwrap();

    let launch_marker = tmp.0.join("launched.txt");
    let browser_log = tmp.0.join("remote-browser.log");
    let fake_browser = tmp.0.join("fake-browser.sh");
    fs::write(
        &fake_browser,
        format!(
            "#!/bin/sh\necho \"$1\" >> \"{}\"\n",
            browser_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_browser, fs::Permissions::from_mode(0o755)).unwrap();

    let desktop_file = apps_dir.join("seam-e2e-app.desktop");
    fs::write(
        &desktop_file,
        format!(
            "[Desktop Entry]\nType=Application\nName=Seam E2E Test App\nGenericName=E2E Launcher\nCategories=Utility;\nExec=/bin/sh -c 'echo \"launched WAYLAND_DISPLAY=$WAYLAND_DISPLAY\" > \"{}\"'\n",
            launch_marker.display()
        ),
    )
    .unwrap();

    let prev_xdg_data_dirs = std::env::var_os("XDG_DATA_DIRS");
    // SAFETY: serialized by TEST_LOCK before spawning server threads.
    unsafe {
        std::env::set_var("XDG_DATA_DIRS", &tmp.0);
    }

    let url_sock = tmp.0.join("open-url.sock");
    let server = spawn_server(ServerConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        mode: CaptureMode::Wayland {
            socket: None,
            xwayland: false,
        },
        atlas_w: 640,
        atlas_h: 480,
        fps: 15,
        url_routing: UrlRoutingConfig {
            remote_domains: vec!["*.corp.local".into()],
            remote_browser: Some(fake_browser.to_string_lossy().into_owned()),
            socket_path: Some(url_sock.clone()),
        },
        ..ServerConfig::default()
    })
    .expect("spawn_server wayland");

    let conn1 = ClientConnection::connect(server.addr, "127.0.0.1".parse().unwrap(), None)
        .expect("connect client 1");

    // Wait for ClientEvent::Connected and S2C::AppList containing our test .desktop entry.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut connected1 = false;
    let mut saw_app = false;
    while Instant::now() < deadline && !(connected1 && saw_app) {
        match conn1.events.recv_timeout(Duration::from_millis(100)) {
            Ok(ClientEvent::Connected) => connected1 = true,
            Ok(ClientEvent::Control(S2C::AppList { apps })) => {
                if apps.iter().any(|a| a.id == "seam-e2e-app.desktop") {
                    saw_app = true;
                }
            }
            Ok(ClientEvent::Disconnected) => panic!("client 1 unexpectedly disconnected"),
            _ => {}
        }
    }
    assert!(connected1, "client 1 did not emit ClientEvent::Connected");
    assert!(saw_app, "S2C::AppList did not advertise seam-e2e-app.desktop");

    // Launch remote .desktop app via C2S::LaunchApp and confirm it executed with the auto-allocated WAYLAND_DISPLAY.
    let expected_wayland = server
        .wayland_socket
        .clone()
        .expect("server should expose auto-allocated wayland_socket");
    conn1.send(C2S::LaunchApp {
        id: "seam-e2e-app.desktop".into(),
    });
    assert!(
        wait_for_file_contains(
            &launch_marker,
            &format!("launched WAYLAND_DISPLAY={expected_wayland}"),
            Duration::from_secs(5),
        ),
        "C2S::LaunchApp did not execute seam-e2e-app.desktop with WAYLAND_DISPLAY={expected_wayland}"
    );

    // 1) Public URL -> forwarded to Client 1 via S2C::OpenUrl.
    cli_open_url(
        "https://github.com/stkevintan/seam",
        Some(&url_sock),
        Some(fake_browser.to_str().unwrap()),
    )
    .expect("cli_open_url public");

    let mut got_public_url = false;
    let url_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < url_deadline {
        if let Ok(ClientEvent::Control(S2C::OpenUrl { url })) =
            conn1.events.recv_timeout(Duration::from_millis(100))
        {
            if url == "https://github.com/stkevintan/seam" {
                got_public_url = true;
                break;
            }
        }
    }
    assert!(got_public_url, "Client 1 did not receive forwarded S2C::OpenUrl");

    // 2) Loopback & remote-domain URLs -> kept remote (sent to fake_browser).
    cli_open_url(
        "http://127.0.0.1:8080/callback",
        Some(&url_sock),
        Some(fake_browser.to_str().unwrap()),
    )
    .expect("cli_open_url loopback");
    cli_open_url(
        "https://git.corp.local/pr/26",
        Some(&url_sock),
        Some(fake_browser.to_str().unwrap()),
    )
    .expect("cli_open_url remote domain");

    assert!(
        wait_for_file_contains(
            &browser_log,
            "http://127.0.0.1:8080/callback",
            Duration::from_secs(5)
        ),
        "loopback URL was not routed to remote browser"
    );
    assert!(
        wait_for_file_contains(
            &browser_log,
            "https://git.corp.local/pr/26",
            Duration::from_secs(5)
        ),
        "remote_domains URL was not routed to remote browser"
    );

    // 3) Client toggles SetUrlForwarding(false) -> public URL falls back to remote browser.
    conn1.send(C2S::SetUrlForwarding { enabled: false });
    std::thread::sleep(Duration::from_millis(250));
    cli_open_url(
        "https://example.org/disabled-toggle",
        Some(&url_sock),
        Some(fake_browser.to_str().unwrap()),
    )
    .expect("cli_open_url after disable");
    assert!(
        wait_for_file_contains(
            &browser_log,
            "https://example.org/disabled-toggle",
            Duration::from_secs(5)
        ),
        "public URL was not routed remotely when SetUrlForwarding(false)"
    );

    // 4) Reconnect race: Client 2 connects BEFORE Client 1 disconnects.
    //    Client 1's teardown must not clear Client 2's registration, and Client 2's
    //    client_enabled must reset to true.
    let conn2 = ClientConnection::connect(server.addr, "127.0.0.1".parse().unwrap(), None)
        .expect("connect client 2");
    let c2_deadline = Instant::now() + Duration::from_secs(10);
    let mut connected2 = false;
    while Instant::now() < c2_deadline {
        if let Ok(ClientEvent::Connected) = conn2.events.recv_timeout(Duration::from_millis(100)) {
            connected2 = true;
            break;
        }
    }
    assert!(connected2, "client 2 did not connect");

    conn1.shutdown();
    std::thread::sleep(Duration::from_millis(300));

    cli_open_url(
        "https://example.org/after-reconnect",
        Some(&url_sock),
        Some(fake_browser.to_str().unwrap()),
    )
    .expect("cli_open_url after reconnect");

    let mut got_reconnect_url = false;
    let r_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < r_deadline {
        if let Ok(ClientEvent::Control(S2C::OpenUrl { url })) =
            conn2.events.recv_timeout(Duration::from_millis(100))
        {
            if url == "https://example.org/after-reconnect" {
                got_reconnect_url = true;
                break;
            }
        }
    }
    assert!(
        got_reconnect_url,
        "Client 2 did not receive S2C::OpenUrl after Client 1 disconnected"
    );

    conn2.shutdown();
    server.stop();

    unsafe {
        match prev_xdg_data_dirs {
            Some(v) => std::env::set_var("XDG_DATA_DIRS", v),
            None => std::env::remove_var("XDG_DATA_DIRS"),
        }
    }
}

/// 2. Native Wayland E2E: `xdg_toplevel` + `wl_shm` pixels -> H.264 decoded RGB ->
///    `WindowStateSync` (Maximized) -> `WindowSetVisible` pause/resume -> `WindowClose`.
#[test]
fn e2e_wayland_native_window_pixels_state_visibility_and_close() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    init_crypto();

    let tmp = TempDirGuard(make_temp_dir("e2e-wl"));
    let apps_dir = tmp.0.join("applications");
    fs::create_dir_all(&apps_dir).unwrap();
    let icon_path = tmp.0.join("seam-e2e-icon.png");
    const BLUE_1X1_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x50,
        0x4a, 0x7b, 0xf7, 0x1f, 0x00, 0x04, 0x9a, 0x02, 0x76, 0xa6, 0x9e, 0xf4, 0x43, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    fs::write(&icon_path, BLUE_1X1_PNG).unwrap();
    fs::write(
        apps_dir.join("seam.e2e.wl.desktop"),
        format!(
            "[Desktop Entry]\nType=Application\nName=Seam Wayland E2E\nIcon={}\nExec=/bin/true\n",
            icon_path.display()
        ),
    )
    .unwrap();

    // Ephemeral UDP sockets for SNI tray bridge & desktop notifications.
    let tray_bridge_sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind mock tray bridge");
    tray_bridge_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let tray_bridge_addr = tray_bridge_sock.local_addr().unwrap();

    let notify_addr = {
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").expect("probe notify port");
        probe.local_addr().unwrap()
    };

    let prev_xdg_data_dirs = std::env::var_os("XDG_DATA_DIRS");
    let prev_tray_addr = std::env::var_os("SEAM_TRAY_BRIDGE_ADDR");
    let prev_notify_addr = std::env::var_os("SEAM_NOTIFY_BIND_ADDR");
    // SAFETY: serialized by TEST_LOCK before spawning server threads.
    unsafe {
        std::env::set_var("XDG_DATA_DIRS", &tmp.0);
        std::env::set_var("SEAM_TRAY_BRIDGE_ADDR", tray_bridge_addr.to_string());
        std::env::set_var("SEAM_NOTIFY_BIND_ADDR", notify_addr.to_string());
    }

    let server = spawn_server(ServerConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        mode: CaptureMode::Wayland {
            socket: None,
            xwayland: false,
        },
        atlas_w: 1024,
        atlas_h: 768,
        fps: 20,
        ..ServerConfig::default()
    })
    .expect("spawn_server wayland");

    let socket_name = server
        .wayland_socket
        .clone()
        .expect("server should expose wayland_socket");
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR set by server");
    let socket_path = PathBuf::from(&runtime_dir).join(&socket_name);

    let saw_maximized = Arc::new(AtomicBool::new(false));
    let saw_close = Arc::new(AtomicBool::new(false));
    let wl_stop = Arc::new(AtomicBool::new(false));
    let (color_tx, color_rx) = mpsc::channel::<(u8, u8, u8)>();

    let wl_tmp = tmp.0.clone();
    let saw_max_c = saw_maximized.clone();
    let saw_close_c = saw_close.clone();
    let wl_stop_c = wl_stop.clone();

    let wl_thread = std::thread::Builder::new()
        .name("e2e-wl-client".into())
        .spawn(move || {
            let stream = UnixStream::connect(&socket_path).expect("connect wayland socket");
            let conn = Connection::from_socket(stream).expect("wayland Connection::from_socket");
            let display = conn.display();
            let mut event_queue = conn.new_event_queue();
            let qh = event_queue.handle();
            let _registry = display.get_registry(&qh, ());

            let mut state = WlTestState {
                compositor: None,
                shm: None,
                wm_base: None,
                configured: false,
                saw_maximized: saw_max_c,
                saw_close: saw_close_c,
            };

            event_queue.roundtrip(&mut state).expect("registry roundtrip");
            let compositor = state.compositor.clone().expect("wl_compositor global");
            let shm = state.shm.clone().expect("wl_shm global");
            let wm_base = state.wm_base.clone().expect("xdg_wm_base global");

            let surface = compositor.create_surface(&qh, ());
            let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
            let toplevel = xdg_surface.get_toplevel(&qh, ());
            toplevel.set_title("Seam Wayland E2E".into());
            toplevel.set_app_id("seam.e2e.wl".into());
            surface.commit();

            let cfg_deadline = Instant::now() + Duration::from_secs(5);
            while !state.configured && Instant::now() < cfg_deadline {
                event_queue.roundtrip(&mut state).expect("configure roundtrip");
            }
            assert!(state.configured, "xdg_surface never received configure");

            // Attach initial bright-red solid buffer (320x240).
            let mut seq = 0u32;
            let mut _held_pool_buf = create_solid_shm_buffer(
                &shm,
                &qh,
                &wl_tmp,
                seq,
                320,
                240,
                (235, 30, 30),
            );
            surface.attach(Some(&_held_pool_buf.1), 0, 0);
            surface.damage_buffer(0, 0, 320, 240);
            surface.commit();
            let _ = conn.flush();

            while !wl_stop_c.load(Ordering::SeqCst) && !state.saw_close.load(Ordering::SeqCst) {
                if let Ok(rgb) = color_rx.try_recv() {
                    seq += 1;
                    _held_pool_buf = create_solid_shm_buffer(&shm, &qh, &wl_tmp, seq, 320, 240, rgb);
                    surface.attach(Some(&_held_pool_buf.1), 0, 0);
                    surface.damage_buffer(0, 0, 320, 240);
                    surface.commit();
                    let _ = conn.flush();
                }

                let _ = event_queue.dispatch_pending(&mut state);
                let _ = conn.flush();
                if let Some(guard) = conn.prepare_read() {
                    let mut pfd = libc::pollfd {
                        fd: guard.connection_fd().as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let rc = unsafe { libc::poll(&mut pfd, 1, 25) };
                    if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
                        let _ = guard.read();
                    }
                }
                let _ = event_queue.dispatch_pending(&mut state);
            }

            toplevel.destroy();
            xdg_surface.destroy();
            surface.destroy();
            let _ = conn.flush();
        })
        .expect("spawn wl client thread");

    let client = ClientConnection::connect(server.addr, "127.0.0.1".parse().unwrap(), None)
        .expect("client connect");

    let mut layouts: HashMap<u32, Vec<AtlasSlot>> = HashMap::new();
    let mut target_win_id: Option<u32> = None;
    let mut verified_red = false;
    let mut verified_icon = false;

    // Phase 1: Wait for WindowCreate + native .desktop WindowIcon + decoded bright-red H.264 pixels.
    let p1_deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < p1_deadline && !(target_win_id.is_some() && verified_red && verified_icon)
    {
        match client.events.recv_timeout(Duration::from_millis(150)) {
            Ok(ClientEvent::Control(S2C::WindowCreate(meta))) => {
                if meta.title == "Seam Wayland E2E" && meta.app_id == "seam.e2e.wl" {
                    target_win_id = Some(meta.win_id);
                }
            }
            Ok(ClientEvent::Control(S2C::WindowIcon {
                win_id,
                width,
                height,
                rgba,
            })) => {
                if target_win_id.is_none_or(|tid| tid == win_id)
                    && width == 1
                    && height == 1
                    && rgba == vec![0x22, 0x66, 0xee, 0xff]
                {
                    verified_icon = true;
                }
            }
            Ok(ClientEvent::Control(S2C::AtlasLayout { epoch, slots, .. })) => {
                layouts.insert(epoch, slots);
            }
            Ok(ClientEvent::VideoFrame { epoch: Some(ep), frame }) => {
                if let (Some(wid), Some(slots)) = (target_win_id, layouts.get(&ep)) {
                    if let Some(slot) = slots.iter().find(|s| s.win_id == wid) {
                        let (r, g, b) = frame.sample_rect_avg_rgb(slot);
                        if r > g + 80 && r > b + 80 {
                            verified_red = true;
                        }
                    }
                }
            }
            Ok(ClientEvent::Disconnected) => panic!("client disconnected in phase 1"),
            _ => {}
        }
    }
    let win_id = target_win_id.expect("did not receive WindowCreate for Seam Wayland E2E");
    assert!(verified_red, "decoded H.264 pixels for Wayland window were not red");
    assert!(
        verified_icon,
        "client did not receive S2C::WindowIcon resolved from native Wayland .desktop Icon="
    );

    // Phase 1b: SNI tray bridge (sync -> TrayUpdate -> TrayClick -> TrayRemove) + DesktopNotification.
    {
        let mut sync_buf = [0u8; 64];
        let (n, server_tray_peer) = tray_bridge_sock
            .recv_from(&mut sync_buf)
            .expect("mock tray bridge should receive initial 'sync' from WaylandWindowSource");
        assert_eq!(&sync_buf[..n], b"sync");

        let id = b"sni-demo";
        let title = b"Demo Tray";
        let tooltip = b"Demo Tooltip";
        let mut upsert = Vec::new();
        upsert.push(1u8);
        upsert.extend_from_slice(&(id.len() as u16).to_be_bytes());
        upsert.extend_from_slice(&(title.len() as u16).to_be_bytes());
        upsert.extend_from_slice(&(tooltip.len() as u16).to_be_bytes());
        upsert.extend_from_slice(&1u16.to_be_bytes());
        upsert.extend_from_slice(&1u16.to_be_bytes());
        upsert.extend_from_slice(id);
        upsert.extend_from_slice(title);
        upsert.extend_from_slice(tooltip);
        upsert.extend_from_slice(&[0x11, 0x22, 0x33, 0xff]);
        tray_bridge_sock
            .send_to(&upsert, server_tray_peer)
            .expect("send tray upsert");

        let notif_sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        notif_sender
            .send_to(b"WeChat\tHi\tWorld", notify_addr)
            .expect("send desktop notification");

        let mut got_tray_update = false;
        let mut got_notif = false;
        let bridge_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < bridge_deadline && !(got_tray_update && got_notif) {
            match client.events.recv_timeout(Duration::from_millis(100)) {
                Ok(ClientEvent::Control(S2C::TrayUpdate {
                    id,
                    title,
                    tooltip,
                    icon_w,
                    icon_h,
                    icon_rgba,
                })) => {
                    if id == "sni-demo"
                        && title == "Demo Tray"
                        && tooltip == "Demo Tooltip"
                        && icon_w == 1
                        && icon_h == 1
                        && icon_rgba == vec![0x11, 0x22, 0x33, 0xff]
                    {
                        got_tray_update = true;
                    }
                }
                Ok(ClientEvent::Control(S2C::DesktopNotification {
                    app_name,
                    summary,
                    body,
                })) => {
                    if app_name == "WeChat" && summary == "Hi" && body == "World" {
                        got_notif = true;
                    }
                }
                _ => {}
            }
        }
        assert!(got_tray_update, "client did not receive S2C::TrayUpdate");
        assert!(got_notif, "client did not receive S2C::DesktopNotification");

        // Send TrayActivate and verify mock tray bridge receives `activate\tsni-demo\t12\t34`.
        client.send(C2S::TrayActivate {
            id: "sni-demo".into(),
            x: 12,
            y: 34,
        });
        let mut click_buf = [0u8; 128];
        let (cn, _) = tray_bridge_sock
            .recv_from(&mut click_buf)
            .expect("mock tray bridge should receive TrayClick activate");
        assert_eq!(&click_buf[..cn], b"activate\tsni-demo\t12\t34");

        // Send TrayRemove and verify client receives S2C::TrayRemove.
        let mut remove = Vec::new();
        remove.push(2u8);
        remove.extend_from_slice(&(id.len() as u16).to_be_bytes());
        remove.extend_from_slice(id);
        tray_bridge_sock
            .send_to(&remove, server_tray_peer)
            .expect("send tray remove");

        let mut got_tray_remove = false;
        let rm_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < rm_deadline && !got_tray_remove {
            if let Ok(ClientEvent::Control(S2C::TrayRemove { id })) =
                client.events.recv_timeout(Duration::from_millis(100))
            {
                if id == "sni-demo" {
                    got_tray_remove = true;
                }
            }
        }
        assert!(got_tray_remove, "client did not receive S2C::TrayRemove");
    }

    // Phase 2: Bidirectional WindowStateSync -> Wayland client receives xdg_toplevel Maximized.
    client.send(C2S::WindowStateSync {
        win_id,
        maximized: true,
        fullscreen: false,
    });
    let max_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < max_deadline && !saw_maximized.load(Ordering::SeqCst) {
        let _ = client.events.recv_timeout(Duration::from_millis(50));
    }
    assert!(
        saw_maximized.load(Ordering::SeqCst),
        "Wayland client did not receive xdg_toplevel Maximized state after WindowStateSync"
    );

    // Phase 3: WindowSetVisible(false) pauses capture; swap buffer to blue -> frames stay red.
    client.send(C2S::WindowSetVisible {
        win_id,
        visible: false,
    });
    std::thread::sleep(Duration::from_millis(250));
    color_tx.send((30, 40, 235)).expect("send blue color");

    let pause_deadline = Instant::now() + Duration::from_millis(900);
    while Instant::now() < pause_deadline {
        match client.events.recv_timeout(Duration::from_millis(100)) {
            Ok(ClientEvent::Control(S2C::AtlasLayout { epoch, slots, .. })) => {
                layouts.insert(epoch, slots);
            }
            Ok(ClientEvent::VideoFrame { epoch: Some(ep), frame }) => {
                if let Some(slots) = layouts.get(&ep) {
                    if let Some(slot) = slots.iter().find(|s| s.win_id == win_id) {
                        let (r, _g, b) = frame.sample_rect_avg_rgb(slot);
                        assert!(
                            b <= r + 40,
                            "hidden window leaked updated blue pixels while paused: r={r} b={b}"
                        );
                    }
                }
            }
            _ => {}
        }
    }

    // Phase 4: WindowSetVisible(true) resumes capture -> decoded pixels flip to bright blue.
    client.send(C2S::WindowSetVisible {
        win_id,
        visible: true,
    });
    let mut verified_blue = false;
    let blue_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < blue_deadline && !verified_blue {
        match client.events.recv_timeout(Duration::from_millis(150)) {
            Ok(ClientEvent::Control(S2C::AtlasLayout { epoch, slots, .. })) => {
                layouts.insert(epoch, slots);
            }
            Ok(ClientEvent::VideoFrame { epoch: Some(ep), frame }) => {
                if let Some(slots) = layouts.get(&ep) {
                    if let Some(slot) = slots.iter().find(|s| s.win_id == win_id) {
                        let (r, g, b) = frame.sample_rect_avg_rgb(slot);
                        if b > r + 80 && b > g + 80 {
                            verified_blue = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    assert!(
        verified_blue,
        "unhidden Wayland window did not resume streaming updated blue pixels"
    );

    // Phase 5: WindowClose -> Wayland client receives xdg_toplevel::Close & WindowDestroy arrives.
    client.send(C2S::WindowClose { win_id });
    let mut got_destroy = false;
    let close_deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < close_deadline && !(got_destroy && saw_close.load(Ordering::SeqCst)) {
        if let Ok(ClientEvent::Control(S2C::WindowDestroy { win_id: wid })) =
            client.events.recv_timeout(Duration::from_millis(100))
        {
            if wid == win_id {
                got_destroy = true;
            }
        }
    }
    assert!(
        saw_close.load(Ordering::SeqCst),
        "Wayland client did not receive xdg_toplevel::Close"
    );
    assert!(got_destroy, "client did not receive S2C::WindowDestroy");

    wl_stop.store(true, Ordering::SeqCst);
    let _ = wl_thread.join();
    client.shutdown();
    server.stop();

    unsafe {
        match prev_xdg_data_dirs {
            Some(v) => std::env::set_var("XDG_DATA_DIRS", v),
            None => std::env::remove_var("XDG_DATA_DIRS"),
        }
        match prev_tray_addr {
            Some(v) => std::env::set_var("SEAM_TRAY_BRIDGE_ADDR", v),
            None => std::env::remove_var("SEAM_TRAY_BRIDGE_ADDR"),
        }
        match prev_notify_addr {
            Some(v) => std::env::set_var("SEAM_NOTIFY_BIND_ADDR", v),
            None => std::env::remove_var("SEAM_NOTIFY_BIND_ADDR"),
        }
    }
}

/// 3. XWayland E2E: real `Xwayland -rootless` + two separate X11 client processes ->
///    pixel verification -> `C2S::WindowForceClose` kills ONLY the target child PID
///    while keeping `Xwayland` and the other X11 client alive.
#[test]
fn e2e_xwayland_window_pixels_and_force_close_preserves_xwayland() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    init_crypto();

    let server = spawn_server(ServerConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        mode: CaptureMode::Wayland {
            socket: None,
            xwayland: true,
        },
        atlas_w: 1024,
        atlas_h: 768,
        fps: 20,
        ..ServerConfig::default()
    })
    .expect("spawn_server wayland+xwayland");

    let xwl_deadline = Instant::now() + Duration::from_secs(15);
    let display = loop {
        if let Some(d) = server.xwayland_display() {
            break d;
        }
        assert!(
            Instant::now() < xwl_deadline,
            "Xwayland did not report a DISPLAY within 15s (is `xwayland` installed?)"
        );
        std::thread::sleep(Duration::from_millis(50));
    };

    // Regression check: real Qt6/GTK/Electron clients (such as WeChat 4.x) query
    // XkbGetIndicatorMap on startup. If the compositor's XKB keymap omits indicator
    // declarations, Xwayland leaves xkbInfo->desc->indicators == NULL and segfaults
    // inside ProcXkbGetIndicatorMap.
    {
        use x11rb::protocol::xkb::{self, ConnectionExt as _};
        let (xkb_conn, _) = x11rb::rust_connection::RustConnection::connect(Some(&display))
            .expect("connect to Xwayland for XKB indicator check");
        let ext = xkb_conn
            .xkb_use_extension(1, 0)
            .expect("send XkbUseExtension")
            .reply()
            .expect("XkbUseExtension reply");
        assert!(ext.supported, "Xwayland must support XKB extension");
        let ind = xkb_conn
            .xkb_get_indicator_map(u16::from(xkb::ID::USE_CORE_KBD), 0xFFFF_FFFF)
            .expect("send XkbGetIndicatorMap")
            .reply()
            .expect("XkbGetIndicatorMap must succeed without crashing Xwayland");
        assert!(
            ind.which != 0 && !ind.maps.is_empty(),
            "Xwayland XKB keymap must define standard indicators (got which={}, maps={})",
            ind.which,
            ind.maps.len()
        );
    }

    let tmp_dir = make_temp_dir("xwl-state");
    let state_marker = tmp_dir.join("xwl_state_marker.txt");

    let exe = std::env::current_exe().expect("current_exe");
    let spawn_x11_child = |title: &str,
                           color_hex: &str,
                           icon_argb: Option<&str>,
                           marker: Option<&Path>|
     -> ChildGuard {
        let mut cmd = Command::new(&exe);
        cmd.args([
            "--ignored",
            "--exact",
            "xwayland_child_window_helper",
            "--nocapture",
        ])
        .env("DISPLAY", &display)
        .env("SEAM_E2E_TITLE", title)
        .env("SEAM_E2E_COLOR", color_hex);
        if let Some(argb) = icon_argb {
            cmd.env("SEAM_E2E_ICON_ARGB", argb);
        }
        if let Some(m) = marker {
            cmd.env("SEAM_E2E_STATE_MARKER", m);
        }
        let child = cmd.spawn().expect("spawn xwayland child helper");
        ChildGuard::new(child)
    };

    let mut child_keep =
        spawn_x11_child("XWL-Keep", "20E020", Some("FFFF00FF"), Some(&state_marker));
    let mut child_kill = spawn_x11_child("XWL-Kill", "E02020", None, None);

    let client = ClientConnection::connect(server.addr, "127.0.0.1".parse().unwrap(), None)
        .expect("client connect");

    let mut layouts: HashMap<u32, Vec<AtlasSlot>> = HashMap::new();
    let mut keep_win_id: Option<u32> = None;
    let mut kill_win_id: Option<u32> = None;
    let mut verified_keep_green = false;
    let mut verified_kill_red = false;
    let mut icons: HashMap<u32, (u16, u16, Vec<u8>)> = HashMap::new();

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline
        && !(verified_keep_green
            && verified_kill_red
            && keep_win_id.is_some_and(|wid| icons.contains_key(&wid)))
    {
        match client.events.recv_timeout(Duration::from_millis(150)) {
            Ok(ClientEvent::Control(S2C::WindowCreate(meta))) => {
                if meta.title == "XWL-Keep" {
                    keep_win_id = Some(meta.win_id);
                } else if meta.title == "XWL-Kill" {
                    kill_win_id = Some(meta.win_id);
                }
            }
            Ok(ClientEvent::Control(S2C::WindowUpdate(patch))) => {
                if patch.title.as_deref() == Some("XWL-Keep") {
                    keep_win_id = Some(patch.win_id);
                } else if patch.title.as_deref() == Some("XWL-Kill") {
                    kill_win_id = Some(patch.win_id);
                }
            }
            Ok(ClientEvent::Control(S2C::WindowIcon {
                win_id,
                width,
                height,
                rgba,
            })) => {
                icons.insert(win_id, (width, height, rgba));
            }
            Ok(ClientEvent::Control(S2C::AtlasLayout { epoch, slots, .. })) => {
                layouts.insert(epoch, slots);
            }
            Ok(ClientEvent::VideoFrame { epoch: Some(ep), frame }) => {
                if let Some(slots) = layouts.get(&ep) {
                    if let Some(wid) = keep_win_id {
                        if let Some(s) = slots.iter().find(|s| s.win_id == wid) {
                            let (r, g, b) = frame.sample_rect_avg_rgb(s);
                            if g > r + 60 && g > b + 60 {
                                verified_keep_green = true;
                            }
                        }
                    }
                    if let Some(wid) = kill_win_id {
                        if let Some(s) = slots.iter().find(|s| s.win_id == wid) {
                            let (r, g, b) = frame.sample_rect_avg_rgb(s);
                            if r > g + 60 && r > b + 60 {
                                verified_kill_red = true;
                            }
                        }
                    }
                }
            }
            Ok(ClientEvent::Disconnected) => panic!("client disconnected"),
            _ => {}
        }
    }

    let keep_id = keep_win_id.expect("XWL-Keep window was not mapped via XWayland");
    let kill_id = kill_win_id.expect("XWL-Kill window was not mapped via XWayland");
    assert!(verified_keep_green, "XWL-Keep decoded pixels were not green");
    assert!(verified_kill_red, "XWL-Kill decoded pixels were not red");

    // Verify _NET_WM_ICON was decoded and forwarded as S2C::WindowIcon.
    let (iw, ih, irgba) = icons
        .get(&keep_id)
        .expect("S2C::WindowIcon was not received for XWL-Keep");
    assert_eq!((*iw, *ih), (16, 16), "unexpected icon dimensions");
    assert_eq!(irgba.len(), 16 * 16 * 4);
    assert_eq!(&irgba[0..4], &[0xFF, 0x00, 0xFF, 0xFF], "unexpected icon RGBA pixel");

    // Bidirectional EWMH state sync:
    // 1. Client -> Server -> XWayland _NET_WM_STATE (Maximized)
    // 2. X11 app observes _NET_WM_STATE, writes marker, and sends _NET_WM_STATE(ADD FULLSCREEN)
    //    + _NET_ACTIVE_WINDOW ClientMessages back to WM -> Client receives S2C::WindowState.
    client.send(C2S::WindowStateSync {
        win_id: keep_id,
        maximized: true,
        fullscreen: false,
    });
    let mut saw_fullscreen_ev = false;
    let mut saw_activate_ev = false;
    let state_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < state_deadline
        && !(saw_fullscreen_ev && saw_activate_ev && state_marker.exists())
    {
        if let Ok(ClientEvent::Control(S2C::WindowState { win_id, action })) =
            client.events.recv_timeout(Duration::from_millis(100))
        {
            if win_id == keep_id {
                match action {
                    WindowStateAction::SetFullscreen(Some(true)) => saw_fullscreen_ev = true,
                    WindowStateAction::Activate => saw_activate_ev = true,
                    _ => {}
                }
            }
        }
    }
    let marker_text = fs::read_to_string(&state_marker).unwrap_or_default();
    assert_eq!(
        marker_text.trim(),
        "maximized",
        "XWayland child did not observe _NET_WM_STATE maximized from C2S::WindowStateSync"
    );
    assert!(
        saw_fullscreen_ev,
        "client did not receive S2C::WindowState(SetFullscreen(Some(true))) from XWayland app"
    );
    assert!(
        saw_activate_ev,
        "client did not receive S2C::WindowState(Activate) from XWayland app"
    );

    // Force-close XWL-Kill: must kill ONLY child_kill, NOT Xwayland and NOT child_keep.
    client.send(C2S::WindowForceClose { win_id: kill_id });

    let mut kill_destroyed = false;
    let mut keep_destroyed = false;
    let mut kill_child_exited = false;
    let fc_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < fc_deadline && !(kill_destroyed && kill_child_exited) {
        if let Ok(Some(_)) = child_kill.try_wait() {
            kill_child_exited = true;
        }
        if let Ok(ClientEvent::Control(S2C::WindowDestroy { win_id })) =
            client.events.recv_timeout(Duration::from_millis(100))
        {
            if win_id == kill_id {
                kill_destroyed = true;
            } else if win_id == keep_id {
                keep_destroyed = true;
            }
        }
    }

    assert!(kill_child_exited, "child_kill process was not terminated by WindowForceClose");
    assert!(kill_destroyed, "S2C::WindowDestroy not received for XWL-Kill");
    assert!(
        !keep_destroyed,
        "XWL-Keep was unexpectedly destroyed (Xwayland may have been killed!)"
    );
    assert!(
        child_keep.try_wait().expect("try_wait child_keep").is_none(),
        "child_keep process unexpectedly exited after WindowForceClose on sibling"
    );
    assert!(
        server.xwayland_display().is_some(),
        "Xwayland disconnected after WindowForceClose on a single X11 app"
    );

    drop(child_kill);
    drop(child_keep);
    client.shutdown();
    server.stop();
    let _ = fs::remove_dir_all(&tmp_dir);
}

/// Ignored helper spawned as a child process by `e2e_xwayland_window_pixels_and_force_close_preserves_xwayland`.
#[test]
#[ignore]
fn xwayland_child_window_helper() {
    use x11rb::connection::Connection as X11Connection;
    use x11rb::protocol::xproto::{
        AtomEnum, ClientMessageData, ClientMessageEvent, ConnectionExt, CreateGCAux,
        CreateWindowAux, EventMask, PropMode, Rectangle, WindowClass,
    };
    use x11rb::protocol::Event as X11Event;
    use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

    let display = std::env::var("DISPLAY").expect("DISPLAY must be set for child helper");
    let title = std::env::var("SEAM_E2E_TITLE").unwrap_or_else(|_| "XWL-Helper".into());
    let color_hex = std::env::var("SEAM_E2E_COLOR").unwrap_or_else(|_| "20E020".into());
    let pixel = u32::from_str_radix(&color_hex, 16).unwrap_or(0x0020_E020);
    let icon_argb = std::env::var("SEAM_E2E_ICON_ARGB")
        .ok()
        .and_then(|s| u32::from_str_radix(&s, 16).ok());
    let state_marker = std::env::var("SEAM_E2E_STATE_MARKER").ok().map(PathBuf::from);

    let (conn, screen_num) =
        x11rb::connect(Some(&display)).expect("x11rb connect to Xwayland DISPLAY");
    let screen = &conn.setup().roots[screen_num];

    let win = conn.generate_id().expect("gen window id");
    let gc = conn.generate_id().expect("gen gc id");
    let w = 240u16;
    let h = 180u16;

    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        win,
        screen.root,
        0,
        0,
        w,
        h,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(pixel)
            .event_mask(
                EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE,
            ),
    )
    .expect("create_window");

    conn.create_gc(gc, win, &CreateGCAux::new().foreground(pixel))
        .expect("create_gc");

    let intern = |name: &[u8]| -> u32 {
        conn.intern_atom(false, name).unwrap().reply().unwrap().atom
    };
    let utf8_string = intern(b"UTF8_STRING");
    let net_wm_name = intern(b"_NET_WM_NAME");
    let net_wm_pid = intern(b"_NET_WM_PID");
    let net_wm_icon = intern(b"_NET_WM_ICON");
    let net_wm_state = intern(b"_NET_WM_STATE");
    let net_wm_state_max_v = intern(b"_NET_WM_STATE_MAXIMIZED_VERT");
    let net_wm_state_max_h = intern(b"_NET_WM_STATE_MAXIMIZED_HORZ");
    let net_wm_state_fs = intern(b"_NET_WM_STATE_FULLSCREEN");
    let net_active_window = intern(b"_NET_ACTIVE_WINDOW");

    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    );
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        net_wm_name,
        utf8_string,
        title.as_bytes(),
    );
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        net_wm_pid,
        AtomEnum::CARDINAL,
        &[std::process::id()],
    );
    if let Some(argb) = icon_argb {
        let mut icon_data = Vec::with_capacity(2 + 16 * 16);
        icon_data.push(16u32);
        icon_data.push(16u32);
        icon_data.resize(2 + 16 * 16, argb);
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            net_wm_icon,
            AtomEnum::CARDINAL,
            &icon_data,
        );
    }

    conn.map_window(win).expect("map_window");
    let rect = Rectangle {
        x: 0,
        y: 0,
        width: w,
        height: h,
    };
    let _ = conn.poly_fill_rectangle(win, gc, &[rect]);
    conn.flush().expect("flush");

    let mut sent_app_state = false;
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        match conn.poll_for_event() {
            Ok(Some(ev)) => {
                if let X11Event::PropertyNotify(pe) = ev {
                    if !sent_app_state && pe.window == win && pe.atom == net_wm_state {
                        if let Ok(cookie) =
                            conn.get_property(false, win, net_wm_state, AtomEnum::ATOM, 0, 32)
                        {
                            if let Ok(reply) = cookie.reply() {
                                let atoms: Vec<u32> = reply
                                    .value32()
                                    .map(|it| it.collect())
                                    .unwrap_or_default();
                                if atoms.contains(&net_wm_state_max_v)
                                    && atoms.contains(&net_wm_state_max_h)
                                {
                                    sent_app_state = true;
                                    if let Some(ref marker) = state_marker {
                                        let _ = fs::write(marker, "maximized\n");
                                    }
                                    let fs_msg = ClientMessageEvent {
                                        response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
                                        format: 32,
                                        sequence: 0,
                                        window: win,
                                        type_: net_wm_state,
                                        data: ClientMessageData::from([1u32, net_wm_state_fs, 0, 1, 0]),
                                    };
                                    let act_msg = ClientMessageEvent {
                                        response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
                                        format: 32,
                                        sequence: 0,
                                        window: win,
                                        type_: net_active_window,
                                        data: ClientMessageData::from([1u32, 0, 0, 0, 0]),
                                    };
                                    let mask = EventMask::SUBSTRUCTURE_NOTIFY
                                        | EventMask::SUBSTRUCTURE_REDIRECT;
                                    let _ = conn.send_event(false, screen.root, mask, fs_msg);
                                    let _ = conn.send_event(false, screen.root, mask, act_msg);
                                    let _ = conn.flush();
                                }
                            }
                        }
                    }
                }
                let _ = conn.poly_fill_rectangle(win, gc, &[rect]);
                let _ = conn.flush();
            }
            Ok(None) => {
                let _ = conn.poly_fill_rectangle(win, gc, &[rect]);
                let _ = conn.flush();
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => break,
        }
    }
}

/// 4. Real `scripts/seam-tray-bridge.py` on an ephemeral `dbus-run-session`:
///    Verifies `org.kde.StatusNotifierWatcher` exposes the three `<property>`
///    declarations in `Introspect()` XML (required by Qt 5.15 `QDBusTrayIcon`)
///    and relays a real SNI item registration over UDP.
#[test]
fn e2e_tray_bridge_dbus_introspect_and_sni_properties() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("scripts")
        .join("seam-tray-bridge.py");
    assert!(
        script_path.is_file(),
        "missing {}",
        script_path.display()
    );

    let py_check = r#"
import os, socket, subprocess, sys, time
import dbus, dbus.service, dbus.mainloop.glib
from gi.repository import GLib

dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)

script = sys.argv[1]
srv = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
srv.bind(("127.0.0.1", 0))
srv.settimeout(5.0)
srv_port = srv.getsockname()[1]

lst_probe = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
lst_probe.bind(("127.0.0.1", 0))
lst_port = lst_probe.getsockname()[1]
lst_probe.close()

env = os.environ.copy()
env["SEAM_TRAY_SERVER_ADDR"] = f"127.0.0.1:{srv_port}"
env["SEAM_TRAY_LISTEN_ADDR"] = f"127.0.0.1:{lst_port}"

class DummyDbusMenu(dbus.service.Object):
    def __init__(self, bus):
        super().__init__(bus, "/MenuBar")
        self.clicked = []

    @dbus.service.method("com.canonical.dbusmenu", in_signature="iias", out_signature="u(ia{sv}av)")
    def GetLayout(self, _parent_id, _depth, _props):
        child = dbus.Struct(
            (
                dbus.Int32(42),
                dbus.Dictionary(
                    {
                        "label": dbus.String("退出微信"),
                        "enabled": dbus.Boolean(True),
                        "visible": dbus.Boolean(True),
                    },
                    signature="sv",
                ),
                dbus.Array([], signature="v"),
            ),
            signature=None,
        )
        root = dbus.Struct(
            (
                dbus.Int32(0),
                dbus.Dictionary({}, signature="sv"),
                dbus.Array([child], signature="v"),
            ),
            signature=None,
        )
        return (dbus.UInt32(1), root)

    @dbus.service.method("com.canonical.dbusmenu", in_signature="isvu", out_signature="")
    def Event(self, item_id, event_id, _data, _timestamp):
        self.clicked.append((int(item_id), str(event_id)))

class DummySniItem(dbus.service.Object):
    def __init__(self, bus):
        super().__init__(bus, "/StatusNotifierItem")

    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="s", out_signature="a{sv}")
    def GetAll(self, _iface):
        return {
            "Id": dbus.String("e2e-wechat"),
            "Title": dbus.String("WeChat E2E"),
            "Menu": dbus.ObjectPath("/MenuBar"),
            "IconPixmap": dbus.Array([(1, 1, dbus.ByteArray(b"\xff\x07\xc1\x60"))], signature="(iiay)"),
        }

bridge = subprocess.Popen([sys.executable, script], env=env)
try:
    bus = dbus.SessionBus()
    _item = DummySniItem(bus)
    _menu = DummyDbusMenu(bus)
    watcher = None
    for _ in range(50):
        try:
            watcher = bus.get_object("org.kde.StatusNotifierWatcher", "/StatusNotifierWatcher")
            break
        except dbus.DBusException:
            time.sleep(0.1)
    assert watcher is not None, "StatusNotifierWatcher did not appear on D-Bus"

    introspect = dbus.Interface(watcher, "org.freedesktop.DBus.Introspectable")
    xml = str(introspect.Introspect())
    for expected in (
        'name="IsStatusNotifierHostRegistered" type="b" access="read"',
        'name="RegisteredStatusNotifierItems" type="as" access="read"',
        'name="ProtocolVersion" type="i" access="read"',
    ):
        assert expected in xml, f"Missing {expected} in Introspect() XML:\n{xml}"

    props = dbus.Interface(watcher, "org.freedesktop.DBus.Properties")
    assert bool(props.Get("org.kde.StatusNotifierWatcher", "IsStatusNotifierHostRegistered")) is True

    # Call RegisterStatusNotifierItem asynchronously while pumping GLib.MainLoop so
    # DummySniItem.GetAll and DummyDbusMenu.GetLayout can answer without deadlocking.
    loop = GLib.MainLoop()
    reg_err = []
    def on_ok():
        loop.quit()
    def on_err(e):
        reg_err.append(e)
        loop.quit()
    GLib.timeout_add_seconds(5, lambda: (reg_err.append(TimeoutError("register timeout")), loop.quit(), False)[-1])
    iface = dbus.Interface(watcher, "org.kde.StatusNotifierWatcher")
    iface.RegisterStatusNotifierItem("/StatusNotifierItem", reply_handler=on_ok, error_handler=on_err)
    loop.run()
    assert not reg_err, f"RegisterStatusNotifierItem failed: {reg_err}"

    items = list(props.Get("org.kde.StatusNotifierWatcher", "RegisteredStatusNotifierItems"))
    assert len(items) == 1, f"Expected 1 registered SNI item, got {items}"
    reg_key = str(items[0])

    # Expect both type=1 TrayUpdate ("WeChat E2E") and type=3 TrayMenuUpdate ("退出微信").
    got_upsert = False
    got_menu = False
    for _ in range(4):
        if got_upsert and got_menu:
            break
        pkt, _ = srv.recvfrom(65535)
        if len(pkt) > 10 and pkt[0] == 1 and b"WeChat E2E" in pkt:
            got_upsert = True
        elif len(pkt) > 5 and pkt[0] == 3 and "退出微信".encode("utf-8") in pkt:
            got_menu = True
    assert got_upsert, "Did not receive type=1 TrayUpdate UDP packet"
    assert got_menu, "Did not receive type=3 TrayMenuUpdate UDP packet with dbusmenu label"

    # Send menu_click over UDP and verify DummyDbusMenu.Event(42, "clicked") fires.
    ctrl = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    ctrl.sendto(f"menu_click\t{reg_key}\t42".encode("utf-8"), ("127.0.0.1", lst_port))
    ctrl.close()
    click_loop = GLib.MainLoop()
    def check_clicked():
        if _menu.clicked:
            click_loop.quit()
            return False
        return True
    GLib.timeout_add(50, check_clicked)
    GLib.timeout_add_seconds(5, lambda: (click_loop.quit(), False)[-1])
    click_loop.run()
    assert (42, "clicked") in _menu.clicked, f"Expected dbusmenu Event(42, 'clicked'), got {_menu.clicked}"
finally:
    bridge.terminate()
    try:
        bridge.wait(timeout=3)
    except subprocess.TimeoutExpired:
        bridge.kill()
        bridge.wait()
    srv.close()
"#;

    let output = Command::new("dbus-run-session")
        .args(["--", "python3", "-c", py_check, script_path.to_str().unwrap()])
        .output()
        .expect("spawn dbus-run-session (install dbus, python3-dbus, python3-gi)");

    assert!(
        output.status.success(),
        "seam-tray-bridge.py D-Bus Introspect/SNI E2E failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// 5. 4K (3840x2160) Multi-Window HiDPI + ARGB8888 Shadow-Cropping + OpenH264 Decode E2E:
///    Opens 4 concurrent native Wayland windows at WeChat 4.x 2x HiDPI dimensions
///    (`1760x1280`, `1120x880`, `1446x1126`, and `932x932` with 20px transparent shadow
///    margins -> cropped to `892x892`), verifying 2D MaxRects packs all 4 simultaneously
///    inside `3840x2160` with zero overlap and real OpenH264 decodes every slot's pixels.
#[test]
fn e2e_wayland_multi_window_4k_maxrects_and_shadow_crop() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    init_crypto();

    let tmp = TempDirGuard(make_temp_dir("e2e-wl-4k"));

    let server = spawn_server(ServerConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        mode: CaptureMode::Wayland {
            socket: None,
            xwayland: false,
        },
        atlas_w: 3840,
        atlas_h: 2160,
        fps: 10,
        ..ServerConfig::default()
    })
    .expect("spawn_server 4k wayland");

    let socket_name = server
        .wayland_socket
        .clone()
        .expect("server should expose wayland_socket");
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR set by server");
    let socket_path = PathBuf::from(&runtime_dir).join(&socket_name);

    let wl_stop = Arc::new(AtomicBool::new(false));
    let wl_stop_c = wl_stop.clone();
    let wl_tmp = tmp.0.clone();

    struct WlMultiState {
        compositor: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        wm_base: Option<xdg_wm_base::XdgWmBase>,
        configured_count: usize,
    }
    impl Dispatch<wl_registry::WlRegistry, ()> for WlMultiState {
        fn event(
            state: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                match interface.as_str() {
                    "wl_compositor" => {
                        state.compositor =
                            Some(registry.bind(name, version.min(4), qh, ()));
                    }
                    "wl_shm" => {
                        state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                    }
                    "xdg_wm_base" => {
                        state.wm_base = Some(registry.bind(name, version.min(3), qh, ()));
                    }
                    _ => {}
                }
            }
        }
    }
    impl Dispatch<xdg_wm_base::XdgWmBase, ()> for WlMultiState {
        fn event(
            _: &mut Self,
            wm_base: &xdg_wm_base::XdgWmBase,
            event: xdg_wm_base::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_wm_base::Event::Ping { serial } = event {
                wm_base.pong(serial);
            }
        }
    }
    impl Dispatch<xdg_surface::XdgSurface, ()> for WlMultiState {
        fn event(
            state: &mut Self,
            xdg_surface: &xdg_surface::XdgSurface,
            event: xdg_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_surface::Event::Configure { serial } = event {
                xdg_surface.ack_configure(serial);
                state.configured_count += 1;
            }
        }
    }
    delegate_noop!(WlMultiState: ignore wl_compositor::WlCompositor);
    delegate_noop!(WlMultiState: ignore wl_surface::WlSurface);
    delegate_noop!(WlMultiState: ignore wl_shm::WlShm);
    delegate_noop!(WlMultiState: ignore wl_shm_pool::WlShmPool);
    delegate_noop!(WlMultiState: ignore wl_buffer::WlBuffer);
    delegate_noop!(WlMultiState: ignore xdg_toplevel::XdgToplevel);

    let wl_thread = std::thread::Builder::new()
        .name("e2e-wl-4k-client".into())
        .spawn(move || {
            let stream = UnixStream::connect(&socket_path).expect("connect wayland socket");
            let conn = Connection::from_socket(stream).expect("wayland Connection::from_socket");
            let display = conn.display();
            let mut event_queue = conn.new_event_queue();
            let qh = event_queue.handle();
            let _registry = display.get_registry(&qh, ());

            let mut state = WlMultiState {
                compositor: None,
                shm: None,
                wm_base: None,
                configured_count: 0,
            };
            event_queue.roundtrip(&mut state).expect("registry roundtrip");
            let compositor = state.compositor.clone().expect("wl_compositor");
            let shm = state.shm.clone().expect("wl_shm");
            let wm_base = state.wm_base.clone().expect("xdg_wm_base");

            let specs: &[(&str, i32, i32, i32, (u8, u8, u8))] = &[
                ("WinMain", 1760, 1280, 0, (235, 30, 30)),
                ("WinSub", 1120, 880, 0, (30, 225, 30)),
                ("WinDialog", 1446, 1126, 0, (30, 40, 235)),
                ("WinShadowPopup", 932, 932, 20, (235, 225, 25)),
            ];

            let mut windows = Vec::with_capacity(specs.len());
            for &(title, _, _, _, _) in specs {
                let surface = compositor.create_surface(&qh, ());
                let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
                let toplevel = xdg_surface.get_toplevel(&qh, ());
                toplevel.set_title(title.into());
                surface.commit();
                windows.push((surface, xdg_surface, toplevel));
            }

            let cfg_deadline = Instant::now() + Duration::from_secs(5);
            while state.configured_count < specs.len() && Instant::now() < cfg_deadline {
                event_queue.roundtrip(&mut state).expect("configure roundtrip");
            }
            assert!(
                state.configured_count >= specs.len(),
                "expected {} xdg_surface configures, got {}",
                specs.len(),
                state.configured_count
            );

            let mut held_buffers = Vec::with_capacity(specs.len());
            for (idx, &(_, w, h, margin, rgb)) in specs.iter().enumerate() {
                let buf = create_argb_shadow_shm_buffer(
                    &shm,
                    &qh,
                    &wl_tmp,
                    idx as u32,
                    w,
                    h,
                    margin,
                    rgb,
                );
                let surface = &windows[idx].0;
                surface.attach(Some(&buf.1), 0, 0);
                surface.damage_buffer(0, 0, w, h);
                surface.commit();
                held_buffers.push(buf);
            }
            let _ = conn.flush();

            while !wl_stop_c.load(Ordering::SeqCst) {
                let _ = event_queue.dispatch_pending(&mut state);
                let _ = conn.flush();
                std::thread::sleep(Duration::from_millis(30));
            }

            for (surface, xdg_surface, toplevel) in windows {
                toplevel.destroy();
                xdg_surface.destroy();
                surface.destroy();
            }
            drop(held_buffers);
            let _ = conn.flush();
        })
        .expect("spawn 4k wl client");

    let client = ClientConnection::connect(server.addr, "127.0.0.1".parse().unwrap(), None)
        .expect("client connect");

    let mut titles_to_id: HashMap<String, u32> = HashMap::new();
    let mut layouts: HashMap<u32, Vec<AtlasSlot>> = HashMap::new();
    let mut verified_all = false;
    let mut verified_shadow_crop = false;

    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline && !verified_all {
        match client.events.recv_timeout(Duration::from_millis(150)) {
            Ok(ClientEvent::Control(S2C::WindowCreate(meta))) => {
                titles_to_id.insert(meta.title, meta.win_id);
            }
            Ok(ClientEvent::Control(S2C::WindowUpdate(patch))) => {
                if let Some(t) = patch.title {
                    titles_to_id.insert(t, patch.win_id);
                }
            }
            Ok(ClientEvent::Control(S2C::AtlasLayout { epoch, slots, .. })) => {
                layouts.insert(epoch, slots);
            }
            Ok(ClientEvent::VideoFrame {
                epoch: Some(ep),
                frame,
            }) => {
                let (Some(&id_main), Some(&id_sub), Some(&id_dlg), Some(&id_pop)) = (
                    titles_to_id.get("WinMain"),
                    titles_to_id.get("WinSub"),
                    titles_to_id.get("WinDialog"),
                    titles_to_id.get("WinShadowPopup"),
                ) else {
                    continue;
                };
                let Some(slots) = layouts.get(&ep) else {
                    continue;
                };
                let (Some(s_main), Some(s_sub), Some(s_dlg), Some(s_pop)) = (
                    slots.iter().find(|s| s.win_id == id_main),
                    slots.iter().find(|s| s.win_id == id_sub),
                    slots.iter().find(|s| s.win_id == id_dlg),
                    slots.iter().find(|s| s.win_id == id_pop),
                ) else {
                    continue;
                };

                // All 4 slots must fit within 3840x2160 without overlapping.
                let four = [s_main, s_sub, s_dlg, s_pop];
                for (i, a) in four.iter().enumerate() {
                    assert!(
                        (a.x as u32) + (a.w as u32) <= 3840
                            && (a.y as u32) + (a.h as u32) <= 2160,
                        "slot {:?} exceeds 3840x2160 atlas",
                        a
                    );
                    for b in four.iter().skip(i + 1) {
                        let overlaps = (a.x as u32) < (b.x as u32 + b.w as u32)
                            && (a.x as u32 + a.w as u32) > (b.x as u32)
                            && (a.y as u32) < (b.y as u32 + b.h as u32)
                            && (a.y as u32 + a.h as u32) > (b.y as u32);
                        assert!(!overlaps, "slots {:?} and {:?} overlap", a, b);
                    }
                }

                // WinShadowPopup (932x932 with 20px transparent border) must crop to 892x892.
                if s_pop.w == 892 && s_pop.h == 892 {
                    verified_shadow_crop = true;
                }

                let (r1, g1, b1) = frame.sample_rect_avg_rgb(s_main);
                let (r2, g2, b2) = frame.sample_rect_avg_rgb(s_sub);
                let (r3, g3, b3) = frame.sample_rect_avg_rgb(s_dlg);
                let (r4, g4, b4) = frame.sample_rect_avg_rgb(s_pop);
                let main_red = r1 > g1 + 80 && r1 > b1 + 80;
                let sub_green = g2 > r2 + 80 && g2 > b2 + 80;
                let dlg_blue = b3 > r3 + 80 && b3 > g3 + 80;
                let pop_yellow = r4 > b4 + 80 && g4 > b4 + 80;

                if main_red && sub_green && dlg_blue && pop_yellow && verified_shadow_crop {
                    verified_all = true;
                }
            }
            Ok(ClientEvent::Disconnected) => panic!("client disconnected during 4K multi-window E2E"),
            _ => {}
        }
    }

    assert!(
        verified_shadow_crop,
        "WinShadowPopup (932x932 with 20px transparent margin) was not cropped to 892x892"
    );
    assert!(
        verified_all,
        "4K multi-window MaxRects + OpenH264 E2E did not receive all 4 decoded windows simultaneously (titles={:?})",
        titles_to_id.keys().collect::<Vec<_>>()
    );

    wl_stop.store(true, Ordering::SeqCst);
    let _ = wl_thread.join();
    client.shutdown();
    server.stop();
}

/// 6. Wayland `zwp_text_input_v3` Chinese IME + Shadow-Cropped Click Offset + Burst Input E2E:
///    - Opens an ARGB8888 `xdg_toplevel` (`340x240` with 20px transparent border -> cropped `300x200`).
///    - Sends `C2S::PointerMove(50, 60)` + click -> asserts `wl_pointer` receives `(70.0, 80.0)`
///      (proving shadow-crop origin offset is added back to pointer coordinates).
///    - Sends `C2S::ImeCommit("你好世界")` -> asserts `zwp_text_input_v3` receives `"你好世界"`.
///    - Sends a tight burst of 120 `C2S::PointerMove` + final click -> asserts WebRTC DTLS RX
///      stays connected (no queue-30 overflow disconnect) and the final click arrives.
#[test]
fn e2e_wayland_ime_v3_burst_input_and_shadow_click_offset() {
    use wayland_client::protocol::{wl_pointer, wl_seat};
    use wayland_protocols::wp::text_input::zv3::client::{
        zwp_text_input_manager_v3, zwp_text_input_v3,
    };

    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    init_crypto();

    let tmp = TempDirGuard(make_temp_dir("e2e-wl-ime-burst"));

    let server = spawn_server(ServerConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        mode: CaptureMode::Wayland {
            socket: None,
            xwayland: false,
        },
        atlas_w: 1280,
        atlas_h: 800,
        fps: 15,
        ..ServerConfig::default()
    })
    .expect("spawn_server wayland ime+burst");

    let socket_name = server
        .wayland_socket
        .clone()
        .expect("server should expose wayland_socket");
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR set by server");
    let socket_path = PathBuf::from(&runtime_dir).join(&socket_name);

    let wl_stop = Arc::new(AtomicBool::new(false));
    let wl_stop_c = wl_stop.clone();
    let wl_tmp = tmp.0.clone();

    let motions = Arc::new(Mutex::new(Vec::<(f64, f64)>::new()));
    let buttons = Arc::new(Mutex::new(Vec::<(u32, u32)>::new()));
    let committed_ime = Arc::new(Mutex::new(Vec::<String>::new()));

    let motions_c = motions.clone();
    let buttons_c = buttons.clone();
    let committed_ime_c = committed_ime.clone();

    struct WlInputState {
        compositor: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        wm_base: Option<xdg_wm_base::XdgWmBase>,
        seat: Option<wl_seat::WlSeat>,
        text_input_mgr: Option<zwp_text_input_manager_v3::ZwpTextInputManagerV3>,
        configured: bool,
        pending_commit: Option<String>,
        motions: Arc<Mutex<Vec<(f64, f64)>>>,
        buttons: Arc<Mutex<Vec<(u32, u32)>>>,
        committed_ime: Arc<Mutex<Vec<String>>>,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for WlInputState {
        fn event(
            state: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                match interface.as_str() {
                    "wl_compositor" => {
                        state.compositor =
                            Some(registry.bind(name, version.min(4), qh, ()));
                    }
                    "wl_shm" => {
                        state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                    }
                    "xdg_wm_base" => {
                        state.wm_base = Some(registry.bind(name, version.min(3), qh, ()));
                    }
                    "wl_seat" => {
                        state.seat = Some(registry.bind(name, version.min(5), qh, ()));
                    }
                    "zwp_text_input_manager_v3" => {
                        state.text_input_mgr =
                            Some(registry.bind(name, version.min(1), qh, ()));
                    }
                    _ => {}
                }
            }
        }
    }
    impl Dispatch<xdg_wm_base::XdgWmBase, ()> for WlInputState {
        fn event(
            _: &mut Self,
            wm_base: &xdg_wm_base::XdgWmBase,
            event: xdg_wm_base::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_wm_base::Event::Ping { serial } = event {
                wm_base.pong(serial);
            }
        }
    }
    impl Dispatch<xdg_surface::XdgSurface, ()> for WlInputState {
        fn event(
            state: &mut Self,
            xdg_surface: &xdg_surface::XdgSurface,
            event: xdg_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_surface::Event::Configure { serial } = event {
                xdg_surface.ack_configure(serial);
                state.configured = true;
            }
        }
    }
    impl Dispatch<wl_pointer::WlPointer, ()> for WlInputState {
        fn event(
            state: &mut Self,
            _: &wl_pointer::WlPointer,
            event: wl_pointer::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                wl_pointer::Event::Enter {
                    surface_x,
                    surface_y,
                    ..
                }
                | wl_pointer::Event::Motion {
                    surface_x,
                    surface_y,
                    ..
                } => {
                    state.motions.lock().unwrap().push((surface_x, surface_y));
                }
                wl_pointer::Event::Button {
                    button,
                    state: btn_state,
                    ..
                } => {
                    let st = match btn_state {
                        wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed) => 1,
                        _ => 0,
                    };
                    state.buttons.lock().unwrap().push((button, st));
                }
                _ => {}
            }
        }
    }
    impl Dispatch<zwp_text_input_v3::ZwpTextInputV3, ()> for WlInputState {
        fn event(
            state: &mut Self,
            _: &zwp_text_input_v3::ZwpTextInputV3,
            event: zwp_text_input_v3::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwp_text_input_v3::Event::CommitString { text } => {
                    state.pending_commit = text;
                }
                zwp_text_input_v3::Event::Done { .. } => {
                    if let Some(txt) = state.pending_commit.take() {
                        state.committed_ime.lock().unwrap().push(txt);
                    }
                }
                _ => {}
            }
        }
    }
    delegate_noop!(WlInputState: ignore wl_compositor::WlCompositor);
    delegate_noop!(WlInputState: ignore wl_surface::WlSurface);
    delegate_noop!(WlInputState: ignore wl_shm::WlShm);
    delegate_noop!(WlInputState: ignore wl_shm_pool::WlShmPool);
    delegate_noop!(WlInputState: ignore wl_buffer::WlBuffer);
    delegate_noop!(WlInputState: ignore xdg_toplevel::XdgToplevel);
    delegate_noop!(WlInputState: ignore wl_seat::WlSeat);
    delegate_noop!(WlInputState: ignore zwp_text_input_manager_v3::ZwpTextInputManagerV3);

    let wl_thread = std::thread::Builder::new()
        .name("e2e-wl-ime-burst-client".into())
        .spawn(move || {
            let stream = UnixStream::connect(&socket_path).expect("connect wayland socket");
            let conn = Connection::from_socket(stream).expect("wayland Connection::from_socket");
            let display = conn.display();
            let mut event_queue = conn.new_event_queue();
            let qh = event_queue.handle();
            let _registry = display.get_registry(&qh, ());

            let mut state = WlInputState {
                compositor: None,
                shm: None,
                wm_base: None,
                seat: None,
                text_input_mgr: None,
                configured: false,
                pending_commit: None,
                motions: motions_c,
                buttons: buttons_c,
                committed_ime: committed_ime_c,
            };
            event_queue.roundtrip(&mut state).expect("registry roundtrip");
            let compositor = state.compositor.clone().expect("wl_compositor");
            let shm = state.shm.clone().expect("wl_shm");
            let wm_base = state.wm_base.clone().expect("xdg_wm_base");
            let seat = state.seat.clone().expect("wl_seat");
            let ti_mgr = state
                .text_input_mgr
                .clone()
                .expect("zwp_text_input_manager_v3 global must be advertised");

            let _pointer = seat.get_pointer(&qh, ());
            let text_input = ti_mgr.get_text_input(&seat, &qh, ());

            let surface = compositor.create_surface(&qh, ());
            let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
            let toplevel = xdg_surface.get_toplevel(&qh, ());
            toplevel.set_title("Seam IME Shadow Burst".into());
            surface.commit();

            let cfg_deadline = Instant::now() + Duration::from_secs(5);
            while !state.configured && Instant::now() < cfg_deadline {
                event_queue.roundtrip(&mut state).expect("configure roundtrip");
            }
            assert!(state.configured, "xdg_surface never configured");

            // 340x240 ARGB8888 with 20px transparent outer shadow -> cropped to 300x200 at origin (20, 20).
            let _held_buf = create_argb_shadow_shm_buffer(
                &shm,
                &qh,
                &wl_tmp,
                0,
                340,
                240,
                20,
                (40, 180, 230),
            );
            surface.attach(Some(&_held_buf.1), 0, 0);
            surface.damage_buffer(0, 0, 340, 240);
            surface.commit();

            text_input.enable();
            text_input.commit();
            let _ = conn.flush();

            while !wl_stop_c.load(Ordering::SeqCst) {
                let _ = event_queue.dispatch_pending(&mut state);
                let _ = conn.flush();
                if let Some(guard) = conn.prepare_read() {
                    let mut pfd = libc::pollfd {
                        fd: guard.connection_fd().as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let rc = unsafe { libc::poll(&mut pfd, 1, 20) };
                    if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
                        let _ = guard.read();
                    }
                }
                let _ = event_queue.dispatch_pending(&mut state);
            }

            text_input.destroy();
            toplevel.destroy();
            xdg_surface.destroy();
            surface.destroy();
            let _ = conn.flush();
        })
        .expect("spawn ime+burst wl client");

    let client = ClientConnection::connect(server.addr, "127.0.0.1".parse().unwrap(), None)
        .expect("client connect");

    let mut target_win_id: Option<u32> = None;
    let mut cropped_ready = false;
    let ready_deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < ready_deadline && !(target_win_id.is_some() && cropped_ready) {
        match client.events.recv_timeout(Duration::from_millis(100)) {
            Ok(ClientEvent::Control(S2C::WindowCreate(meta))) => {
                if meta.title == "Seam IME Shadow Burst" {
                    target_win_id = Some(meta.win_id);
                }
            }
            Ok(ClientEvent::Control(S2C::AtlasLayout { slots, .. })) => {
                if let Some(wid) = target_win_id {
                    if slots.iter().any(|s| s.win_id == wid && s.w == 300 && s.h == 200) {
                        cropped_ready = true;
                    }
                }
            }
            Ok(ClientEvent::Disconnected) => panic!("client disconnected before ready"),
            _ => {}
        }
    }
    let win_id = target_win_id.expect("did not receive WindowCreate");
    assert!(cropped_ready, "shadow-cropped 300x200 AtlasSlot did not arrive");

    // 1) Shadow-crop pointer offset: sending (50, 60) must land at (70, 80) on the Wayland surface.
    // Retry periodically while WebRTC dc-input finishes opening after dc-control.
    let click_deadline = Instant::now() + Duration::from_secs(10);
    let mut last_send = Instant::now() - Duration::from_secs(1);
    while Instant::now() < click_deadline {
        let got_motion = motions
            .lock()
            .unwrap()
            .iter()
            .any(|&(mx, my)| (mx - 70.0).abs() < 1.5 && (my - 80.0).abs() < 1.5);
        let got_btn = buttons.lock().unwrap().iter().any(|&(b, s)| b == 0x110 && s == 1);
        if got_motion && got_btn {
            break;
        }
        if last_send.elapsed() >= Duration::from_millis(150) {
            last_send = Instant::now();
            client.send_reliable(C2S::PointerMove {
                win_id,
                x: 50.0,
                y: 60.0,
            });
            client.send_reliable(C2S::PointerButton {
                win_id,
                button: 0x110, // BTN_LEFT
                pressed: true,
            });
            client.send_reliable(C2S::PointerButton {
                win_id,
                button: 0x110,
                pressed: false,
            });
        }
        match client.events.recv_timeout(Duration::from_millis(50)) {
            Ok(ClientEvent::Disconnected) => panic!("client disconnected during click test"),
            _ => {}
        }
    }
    assert!(
        motions
            .lock()
            .unwrap()
            .iter()
            .any(|&(mx, my)| (mx - 70.0).abs() < 1.5 && (my - 80.0).abs() < 1.5),
        "Wayland pointer did not receive shadow-offset coordinates (70, 80); got {:?}",
        *motions.lock().unwrap()
    );
    assert!(
        buttons.lock().unwrap().iter().any(|&(b, s)| b == 0x110 && s == 1),
        "Wayland pointer did not receive BTN_LEFT press"
    );

    // 2) Chinese IME commit over zwp_text_input_v3.
    client.send(C2S::ImeCommit {
        win_id,
        text: "你好世界".into(),
    });
    let ime_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < ime_deadline {
        if committed_ime.lock().unwrap().iter().any(|s| s == "你好世界") {
            break;
        }
        let _ = client.events.recv_timeout(Duration::from_millis(50));
    }
    assert!(
        committed_ime.lock().unwrap().iter().any(|s| s == "你好世界"),
        "zwp_text_input_v3 did not receive Chinese commit_string '你好世界'; got {:?}",
        *committed_ime.lock().unwrap()
    );

    // 3) Burst 120 rapid PointerMove packets + final right-click (BTN_RIGHT = 0x111):
    //    Verifies DTLS RX queue does not overflow/disconnect under >30-packet UDP bursts.
    for i in 0..120u32 {
        client.send(C2S::PointerMove {
            win_id,
            x: 10.0 + (i as f32),
            y: 90.0,
        });
    }
    client.send(C2S::PointerButton {
        win_id,
        button: 0x111, // BTN_RIGHT
        pressed: true,
    });
    client.send(C2S::PointerButton {
        win_id,
        button: 0x111,
        pressed: false,
    });

    let burst_deadline = Instant::now() + Duration::from_secs(5);
    let mut disconnected = false;
    while Instant::now() < burst_deadline {
        if buttons.lock().unwrap().iter().any(|&(b, s)| b == 0x111 && s == 1) {
            break;
        }
        if let Ok(ClientEvent::Disconnected) = client.events.recv_timeout(Duration::from_millis(50))
        {
            disconnected = true;
            break;
        }
    }
    assert!(
        !disconnected,
        "WebRTC session disconnected during 120-packet input burst (DTLS RX overflow?)"
    );
    assert!(
        buttons.lock().unwrap().iter().any(|&(b, s)| b == 0x111 && s == 1),
        "final BTN_RIGHT click after 120-packet burst was lost"
    );

    wl_stop.store(true, Ordering::SeqCst);
    let _ = wl_thread.join();
    client.shutdown();
    server.stop();
}

/// Real Wayland E2E regression test for close-to-tray + systray restore:
/// 1) Client sends `C2S::WindowClose` -> app receives `xdg_toplevel.close` and
///    unmaps its surface with `wl_surface.attach(None)` (keeping the same `xdg_surface`).
/// 2) Server emits `S2C::WindowDestroy` and resets `initial_configured`.
/// 3) App restores the same `xdg_surface` (as Qt/WeChat does on SNI `Activate(0, 0)`)
///    by performing a spec-compliant bufferless `surface.commit()` and waiting for a
///    fresh `xdg_surface.configure` before re-attaching a buffer.
/// 4) Server sends the fresh configure, maps the buffer, and emits a new
///    `S2C::WindowCreate` + `S2C::AtlasLayout` to the client.
#[test]
fn e2e_wayland_close_to_tray_unmap_and_remap_configure() {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use wayland_client::protocol::{wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface};
    use wayland_client::{delegate_noop, Connection, Dispatch, QueueHandle};
    use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    init_crypto();

    let tmp = TempDirGuard(make_temp_dir("e2e-close-to-tray-remap"));
    let server = spawn_server(ServerConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        mode: CaptureMode::Wayland {
            socket: None,
            xwayland: false,
        },
        atlas_w: 1024,
        atlas_h: 768,
        fps: 15,
        ..ServerConfig::default()
    })
    .expect("spawn_server close-to-tray remap");

    let socket_name = server
        .wayland_socket
        .clone()
        .expect("server should expose wayland_socket");
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR set by server");
    let socket_path = PathBuf::from(&runtime_dir).join(&socket_name);

    let wl_stop = Arc::new(AtomicBool::new(false));
    let wl_stop_c = wl_stop.clone();
    let trigger_remap = Arc::new(AtomicBool::new(false));
    let trigger_remap_c = trigger_remap.clone();
    let got_close = Arc::new(AtomicBool::new(false));
    let got_close_c = got_close.clone();
    let remap_configured = Arc::new(AtomicBool::new(false));
    let remap_configured_c = remap_configured.clone();
    let wl_tmp = tmp.0.clone();

    struct TrayRemapState {
        compositor: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        wm_base: Option<xdg_wm_base::XdgWmBase>,
        configure_count: u32,
        got_close: Arc<AtomicBool>,
    }
    impl Dispatch<wl_registry::WlRegistry, ()> for TrayRemapState {
        fn event(
            state: &mut Self,
            reg: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                match interface.as_str() {
                    "wl_compositor" => {
                        state.compositor = Some(reg.bind(name, version.min(4), qh, ()));
                    }
                    "wl_shm" => {
                        state.shm = Some(reg.bind(name, version.min(1), qh, ()));
                    }
                    "xdg_wm_base" => {
                        state.wm_base = Some(reg.bind(name, version.min(2), qh, ()));
                    }
                    _ => {}
                }
            }
        }
    }
    impl Dispatch<xdg_wm_base::XdgWmBase, ()> for TrayRemapState {
        fn event(
            _: &mut Self,
            wm: &xdg_wm_base::XdgWmBase,
            event: xdg_wm_base::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_wm_base::Event::Ping { serial } = event {
                wm.pong(serial);
            }
        }
    }
    impl Dispatch<xdg_surface::XdgSurface, ()> for TrayRemapState {
        fn event(
            state: &mut Self,
            xs: &xdg_surface::XdgSurface,
            event: xdg_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_surface::Event::Configure { serial } = event {
                xs.ack_configure(serial);
                state.configure_count += 1;
            }
        }
    }
    impl Dispatch<xdg_toplevel::XdgToplevel, ()> for TrayRemapState {
        fn event(
            state: &mut Self,
            _: &xdg_toplevel::XdgToplevel,
            event: xdg_toplevel::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_toplevel::Event::Close = event {
                state.got_close.store(true, Ordering::SeqCst);
            }
        }
    }
    delegate_noop!(TrayRemapState: ignore wl_compositor::WlCompositor);
    delegate_noop!(TrayRemapState: ignore wl_surface::WlSurface);
    delegate_noop!(TrayRemapState: ignore wl_shm::WlShm);
    delegate_noop!(TrayRemapState: ignore wl_shm_pool::WlShmPool);
    delegate_noop!(TrayRemapState: ignore wl_buffer::WlBuffer);

    let wl_thread = std::thread::Builder::new()
        .name("e2e-wl-close-remap".into())
        .spawn(move || {
            let stream = UnixStream::connect(&socket_path).expect("connect wayland socket");
            let conn = Connection::from_socket(stream).expect("wayland Connection::from_socket");
            let display = conn.display();
            let mut event_queue = conn.new_event_queue();
            let qh = event_queue.handle();
            let _registry = display.get_registry(&qh, ());

            let mut state = TrayRemapState {
                compositor: None,
                shm: None,
                wm_base: None,
                configure_count: 0,
                got_close: got_close_c,
            };
            event_queue.roundtrip(&mut state).expect("registry roundtrip");
            let compositor = state.compositor.clone().expect("wl_compositor");
            let shm = state.shm.clone().expect("wl_shm");
            let wm_base = state.wm_base.clone().expect("xdg_wm_base");

            let surface = compositor.create_surface(&qh, ());
            let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
            let toplevel = xdg_surface.get_toplevel(&qh, ());
            toplevel.set_title("WeChat Tray Restore".into());
            surface.commit();

            let cfg_deadline = Instant::now() + Duration::from_secs(5);
            while state.configure_count == 0 && Instant::now() < cfg_deadline {
                event_queue.roundtrip(&mut state).expect("initial configure");
            }
            assert!(state.configure_count >= 1, "initial xdg_surface.configure never arrived");

            let _buf1 = create_solid_shm_buffer(&shm, &qh, &wl_tmp, 1, 280, 200, (30, 180, 90));
            surface.attach(Some(&_buf1.1), 0, 0);
            surface.damage_buffer(0, 0, 280, 200);
            surface.commit();
            let _ = conn.flush();

            let mut unmapped = false;
            let mut remapped = false;
            let mut _buf2 = None;

            while !wl_stop_c.load(Ordering::SeqCst) {
                let _ = event_queue.dispatch_pending(&mut state);

                if !unmapped && state.got_close.load(Ordering::SeqCst) {
                    // Close-to-tray: unmap by attaching null buffer while keeping xdg_surface/xdg_toplevel.
                    surface.attach(None, 0, 0);
                    surface.commit();
                    let _ = conn.flush();
                    unmapped = true;
                }

                if unmapped && !remapped && trigger_remap_c.load(Ordering::SeqCst) {
                    // Systray restore: perform spec-compliant bufferless commit and wait for fresh configure.
                    let before_cfg = state.configure_count;
                    surface.commit();
                    let _ = conn.flush();
                    let remap_cfg_deadline = Instant::now() + Duration::from_secs(5);
                    while state.configure_count == before_cfg && Instant::now() < remap_cfg_deadline {
                        let _ = event_queue.roundtrip(&mut state);
                    }
                    if state.configure_count > before_cfg {
                        remap_configured_c.store(true, Ordering::SeqCst);
                        let b2 = create_solid_shm_buffer(&shm, &qh, &wl_tmp, 2, 280, 200, (80, 120, 240));
                        surface.attach(Some(&b2.1), 0, 0);
                        surface.damage_buffer(0, 0, 280, 200);
                        surface.commit();
                        let _ = conn.flush();
                        _buf2 = Some(b2);
                    }
                    remapped = true;
                }

                let _ = conn.flush();
                if let Some(guard) = conn.prepare_read() {
                    let mut pfd = libc::pollfd {
                        fd: guard.connection_fd().as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let rc = unsafe { libc::poll(&mut pfd, 1, 20) };
                    if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
                        let _ = guard.read();
                    }
                }
                let _ = event_queue.dispatch_pending(&mut state);
            }

            toplevel.destroy();
            xdg_surface.destroy();
            surface.destroy();
            let _ = conn.flush();
        })
        .expect("spawn close-to-tray wl client");

    let client = ClientConnection::connect(server.addr, "127.0.0.1".parse().unwrap(), None)
        .expect("client connect");

    // 1) Wait for initial WindowCreate.
    let mut initial_win_id = None;
    let d1 = Instant::now() + Duration::from_secs(10);
    while Instant::now() < d1 && initial_win_id.is_none() {
        if let Ok(ClientEvent::Control(S2C::WindowCreate(meta))) =
            client.events.recv_timeout(Duration::from_millis(100))
        {
            if meta.title == "WeChat Tray Restore" {
                initial_win_id = Some(meta.win_id);
            }
        }
    }
    let win_id = initial_win_id.expect("initial WindowCreate did not arrive");

    // 2) Send C2S::WindowClose and wait for S2C::WindowDestroy after null-buffer unmap.
    let mut destroyed = false;
    let d2 = Instant::now() + Duration::from_secs(10);
    let mut last_close_send = Instant::now() - Duration::from_secs(1);
    while Instant::now() < d2 && !destroyed {
        if !got_close.load(Ordering::SeqCst)
            && last_close_send.elapsed() >= Duration::from_millis(150)
        {
            last_close_send = Instant::now();
            client.send_reliable(C2S::WindowClose { win_id });
        }
        if let Ok(ClientEvent::Control(S2C::WindowDestroy { win_id: wid })) =
            client.events.recv_timeout(Duration::from_millis(50))
        {
            if wid == win_id {
                destroyed = true;
            }
        }
    }
    assert!(got_close.load(Ordering::SeqCst), "xdg_toplevel.close was not delivered");
    assert!(destroyed, "S2C::WindowDestroy did not arrive after null-buffer unmap");

    // 3) Trigger systray restore on the same xdg_surface and verify fresh configure + WindowCreate.
    trigger_remap.store(true, Ordering::SeqCst);
    let mut recreated = false;
    let mut remap_slot = false;
    let d3 = Instant::now() + Duration::from_secs(10);
    while Instant::now() < d3 && !(recreated && remap_slot) {
        match client.events.recv_timeout(Duration::from_millis(100)) {
            Ok(ClientEvent::Control(S2C::WindowCreate(meta))) => {
                if meta.win_id == win_id && meta.title == "WeChat Tray Restore" {
                    recreated = true;
                }
            }
            Ok(ClientEvent::Control(S2C::AtlasLayout { slots, .. })) => {
                if recreated && slots.iter().any(|s| s.win_id == win_id && s.w == 280 && s.h == 200) {
                    remap_slot = true;
                }
            }
            Ok(ClientEvent::Disconnected) => panic!("client disconnected during tray restore"),
            _ => {}
        }
    }
    assert!(
        remap_configured.load(Ordering::SeqCst),
        "compositor did not send fresh xdg_surface.configure after null-buffer unmap + remap commit"
    );
    assert!(recreated, "S2C::WindowCreate did not arrive after systray remap");
    assert!(remap_slot, "AtlasLayout slot did not arrive after systray remap");

    wl_stop.store(true, Ordering::SeqCst);
    let _ = wl_thread.join();
    client.shutdown();
    server.stop();
}
