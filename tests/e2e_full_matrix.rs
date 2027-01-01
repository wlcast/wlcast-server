#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, QueueHandle};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wlcast_core::webrtc::{ConnectOptions, TlsClientConfig};
use wlcast_core::{
    AudioOutputMode, ClientConnection, ClientEvent, DecoderKind, IrohRelayConfig, VideoOutputMode,
};
use wlcast_proto::{split_bulk_c2s, AtlasSlot, BulkKind, C2S, S2C};
use wlcast_server::{
    spawn_server, CaptureMode, IrohServerConfig, ServerConfig, TlsServerConfig,
};
use x11rb::connection::Connection as X11Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as XprotoExt, CreateGCAux, CreateWindowAux, EventMask, PropMode,
    Rectangle, WindowClass,
};
use x11rb::protocol::Event as X11Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as X11WrapperExt;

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
    let dir = std::env::temp_dir().join(format!("wlcast-{prefix}-{}-{nanos}", std::process::id()));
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

/// Spawns a real `Xvfb` on an ephemeral display (`:N`) and waits until X11 accepts connections.
fn spawn_xvfb() -> (String, ChildGuard) {
    let base = 120 + ((std::process::id() % 200) as u32);
    for offset in 0..80 {
        let disp_num = base + offset;
        let lock_path = format!("/tmp/.X{disp_num}-lock");
        let sock_path = format!("/tmp/.X11-unix/X{disp_num}");
        if Path::new(&lock_path).exists() || Path::new(&sock_path).exists() {
            continue;
        }
        let disp = format!(":{disp_num}");
        let child = match Command::new("Xvfb")
            .args([
                &disp,
                "-screen",
                "0",
                "1280x800x24",
                "-ac",
                "-nolisten",
                "tcp",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => panic!("failed to spawn Xvfb (install xvfb): {e}"),
        };
        let mut guard = ChildGuard::new(child);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = guard.0.as_mut().unwrap().try_wait() {
                break;
            }
            if RustConnection::connect(Some(&disp)).is_ok() {
                return (disp, guard);
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        drop(guard);
    }
    panic!("could not find a free Xvfb display");
}

// ---------------------------------------------------------------------------
// Minimal native Wayland test client supporting resize + color repaint + close
// ---------------------------------------------------------------------------

struct WlClientState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    configured: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for WlClientState {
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
                    state.compositor = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "xdg_wm_base" => {
                    state.wm_base = Some(registry.bind(name, version.min(2), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for WlClientState {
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

impl Dispatch<xdg_surface::XdgSurface, ()> for WlClientState {
    fn event(
        state: &mut Self,
        xdg_surf: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surf.ack_configure(serial);
            state.configured = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for WlClientState {
    fn event(
        _: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        _: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(WlClientState: ignore wl_compositor::WlCompositor);
delegate_noop!(WlClientState: ignore wl_surface::WlSurface);
delegate_noop!(WlClientState: ignore wl_shm::WlShm);
delegate_noop!(WlClientState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(WlClientState: ignore wl_buffer::WlBuffer);

fn create_solid_shm_buffer(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<WlClientState>,
    tmp_dir: &Path,
    seq: u32,
    w: i32,
    h: i32,
    rgb: (u8, u8, u8),
) -> (wl_shm_pool::WlShmPool, wl_buffer::WlBuffer) {
    let stride = w * 4;
    let byte_len = (stride * h) as usize;
    static SHM_FILE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let file_id = SHM_FILE_ID.fetch_add(1, Ordering::Relaxed);
    let path = tmp_dir.join(format!("shm-{file_id}-{seq}.bin"));
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .expect("create shm file");
    let _ = fs::remove_file(&path);
    let pixel = [rgb.2, rgb.1, rgb.0, 0xff]; // Xrgb8888 LE
    let mut data = Vec::with_capacity(byte_len);
    for _ in 0..(w * h) {
        data.extend_from_slice(&pixel);
    }
    file.write_all(&data).expect("write shm pixels");
    file.flush().expect("flush shm file");
    let pool = shm.create_pool(file.as_fd(), byte_len as i32, qh, ());
    let buf = pool.create_buffer(0, w, h, stride, wl_shm::Format::Xrgb8888, qh, ());
    (pool, buf)
}

enum WlCmd {
    Repaint { w: i32, h: i32, rgb: (u8, u8, u8) },
    Close,
}

fn spawn_wayland_test_window(
    socket_path: PathBuf,
    tmp_dir: PathBuf,
    title: String,
    app_id: String,
    init_w: i32,
    init_h: i32,
    init_rgb: (u8, u8, u8),
) -> (mpsc::Sender<WlCmd>, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel::<WlCmd>();
    let join = std::thread::Builder::new()
        .name(format!("wl-e2e-{title}"))
        .spawn(move || {
            let stream = UnixStream::connect(&socket_path).expect("connect wayland socket");
            let conn = Connection::from_socket(stream).expect("wayland Connection");
            let display = conn.display();
            let mut queue = conn.new_event_queue::<WlClientState>();
            let qh = queue.handle();
            let mut state = WlClientState {
                compositor: None,
                shm: None,
                wm_base: None,
                configured: false,
            };
            let _registry = display.get_registry(&qh, ());
            queue.roundtrip(&mut state).expect("registry roundtrip");

            let compositor = state.compositor.clone().expect("wl_compositor");
            let shm = state.shm.clone().expect("wl_shm");
            let wm_base = state.wm_base.clone().expect("xdg_wm_base");

            let surface = compositor.create_surface(&qh, ());
            let xdg_surf = wm_base.get_xdg_surface(&surface, &qh, ());
            let toplevel = xdg_surf.get_toplevel(&qh, ());
            toplevel.set_title(title);
            toplevel.set_app_id(app_id);
            surface.commit();

            let cfg_deadline = Instant::now() + Duration::from_secs(5);
            while !state.configured && Instant::now() < cfg_deadline {
                queue.roundtrip(&mut state).expect("configure roundtrip");
            }
            assert!(state.configured, "xdg_surface did not receive configure");

            let mut seq = 1u32;
            let (mut _pool, mut _buf) =
                create_solid_shm_buffer(&shm, &qh, &tmp_dir, seq, init_w, init_h, init_rgb);
            surface.attach(Some(&_buf), 0, 0);
            surface.damage_buffer(0, 0, init_w, init_h);
            surface.commit();
            let _ = conn.flush();

            loop {
                let _ = queue.dispatch_pending(&mut state);
                if let Some(guard) = conn.prepare_read() {
                    let _ = guard.read();
                    let _ = queue.dispatch_pending(&mut state);
                }
                match rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(WlCmd::Repaint { w, h, rgb }) => {
                        seq += 1;
                        let (new_pool, new_buf) =
                            create_solid_shm_buffer(&shm, &qh, &tmp_dir, seq, w, h, rgb);
                        surface.attach(Some(&new_buf), 0, 0);
                        surface.damage_buffer(0, 0, w, h);
                        surface.commit();
                        let _ = conn.flush();
                        _pool = new_pool;
                        _buf = new_buf;
                    }
                    Ok(WlCmd::Close) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
            toplevel.destroy();
            xdg_surf.destroy();
            surface.destroy();
            let _ = conn.flush();
        })
        .expect("spawn wayland test window thread");
    (tx, join)
}

fn slots_overlap(a: &AtlasSlot, b: &AtlasSlot) -> bool {
    let ax2 = a.x as u32 + a.w as u32;
    let ay2 = a.y as u32 + a.h as u32;
    let bx2 = b.x as u32 + b.w as u32;
    let by2 = b.y as u32 + b.h as u32;
    (a.x as u32) < bx2 && (b.x as u32) < ax2 && (a.y as u32) < by2 && (b.y as u32) < ay2
}

/// 1. Real X11 (`--x11` + `Xvfb`) E2E:
///    - Real X11 window with `_NET_WM_NAME`, `_NET_WM_ICON` (16x16 red), solid green canvas
///    - Verifies `WindowCreate`, `WindowIcon`, decoded H.264 green pixels
///    - Injects pointer click + keyboard press via `C2S` and proves the X11 app receives them via XTest
///    - Closes X11 window and verifies `WindowDestroy`
#[test]
fn e2e_x11_xvfb_window_pixels_icon_input_and_close() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    init_crypto();

    let (disp, _xvfb) = spawn_xvfb();

    let server = spawn_server(ServerConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        mode: CaptureMode::X11 {
            display: Some(disp.clone()),
        },
        atlas_w: 1024,
        atlas_h: 768,
        fps: 20,
        bitrate_bps: 2_000_000,
        ..ServerConfig::default()
    })
    .expect("spawn_server X11");

    // Spawn a real X11 client window inside Xvfb that paints solid green and records input events.
    let saw_button_press = Arc::new(AtomicBool::new(false));
    let saw_key_press = Arc::new(AtomicBool::new(false));
    let x11_stop = Arc::new(AtomicBool::new(false));

    let disp_c = disp.clone();
    let saw_btn_c = saw_button_press.clone();
    let saw_key_c = saw_key_press.clone();
    let x11_stop_c = x11_stop.clone();

    let x11_thread = std::thread::Builder::new()
        .name("x11-e2e-app".into())
        .spawn(move || {
            let (conn, screen_num) = RustConnection::connect(Some(&disp_c)).expect("X11 connect");
            let screen = &conn.setup().roots[screen_num];
            let win = conn.generate_id().expect("gen win id");
            let gc = conn.generate_id().expect("gen gc id");

            let win_w = 280u16;
            let win_h = 200u16;
            let green_pixel = 0x00_20_E0_40u32;

            conn.create_window(
                screen.root_depth,
                win,
                screen.root,
                40,
                40,
                win_w,
                win_h,
                0,
                WindowClass::INPUT_OUTPUT,
                screen.root_visual,
                &CreateWindowAux::new()
                    .background_pixel(green_pixel)
                    .event_mask(
                        EventMask::EXPOSURE
                            | EventMask::BUTTON_PRESS
                            | EventMask::BUTTON_RELEASE
                            | EventMask::KEY_PRESS
                            | EventMask::KEY_RELEASE
                            | EventMask::STRUCTURE_NOTIFY,
                    ),
            )
            .expect("create_window");

            conn.create_gc(gc, win, &CreateGCAux::new().foreground(green_pixel))
                .expect("create_gc");

            // Set _NET_WM_NAME and WM_NAME.
            let net_wm_name = conn
                .intern_atom(false, b"_NET_WM_NAME")
                .unwrap()
                .reply()
                .unwrap()
                .atom;
            let utf8_string = conn
                .intern_atom(false, b"UTF8_STRING")
                .unwrap()
                .reply()
                .unwrap()
                .atom;
            let title = b"X11 E2E Window";
            conn.change_property8(PropMode::REPLACE, win, net_wm_name, utf8_string, title)
                .unwrap();
            conn.change_property8(
                PropMode::REPLACE,
                win,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                title,
            )
            .unwrap();

            // Set 16x16 solid red _NET_WM_ICON (ARGB u32s: width, height, pixels...).
            let net_wm_icon = conn
                .intern_atom(false, b"_NET_WM_ICON")
                .unwrap()
                .reply()
                .unwrap()
                .atom;
            let mut icon_data = Vec::with_capacity(2 + 16 * 16);
            icon_data.push(16u32);
            icon_data.push(16u32);
            icon_data.resize(2 + 16 * 16, 0xFFFF_2020u32);
            conn.change_property32(
                PropMode::REPLACE,
                win,
                net_wm_icon,
                AtomEnum::CARDINAL,
                &icon_data,
            )
            .unwrap();

            conn.map_window(win).unwrap();
            let rect = [Rectangle {
                x: 0,
                y: 0,
                width: win_w,
                height: win_h,
            }];
            conn.poly_fill_rectangle(win, gc, &rect).unwrap();
            conn.flush().unwrap();

            let mut last_paint = Instant::now();
            while !x11_stop_c.load(Ordering::Relaxed) {
                while let Ok(Some(ev)) = conn.poll_for_event() {
                    match ev {
                        X11Event::Expose(_) => {
                            let _ = conn.poly_fill_rectangle(win, gc, &rect);
                            let _ = conn.flush();
                        }
                        X11Event::ButtonPress(_) => {
                            saw_btn_c.store(true, Ordering::SeqCst);
                        }
                        X11Event::KeyPress(_) => {
                            saw_key_c.store(true, Ordering::SeqCst);
                        }
                        _ => {}
                    }
                }
                if last_paint.elapsed() >= Duration::from_millis(250) {
                    let _ = conn.poly_fill_rectangle(win, gc, &rect);
                    let _ = conn.flush();
                    last_paint = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            let _ = conn.unmap_window(win);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
        })
        .expect("spawn x11 e2e app");

    let conn = ClientConnection::connect_with_options(
        server.addr,
        "127.0.0.1".parse().unwrap(),
        &ConnectOptions {
            decoder: DecoderKind::OpenH264,
            video_output: VideoOutputMode::Decoded,
            audio_output: AudioOutputMode::RawPcmu,
            ..ConnectOptions::default()
        },
    )
    .expect("connect WebRTC client to X11 server");

    let mut target_win_id: Option<u32> = None;
    let mut verified_icon = false;
    let mut verified_green = false;
    let mut layouts: HashMap<u32, Vec<AtlasSlot>> = HashMap::new();

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline && !(target_win_id.is_some() && verified_icon && verified_green)
    {
        match conn.events.recv_timeout(Duration::from_millis(100)) {
            Ok(ClientEvent::Control(S2C::WindowCreate(meta))) => {
                if meta.title == "X11 E2E Window" {
                    target_win_id = Some(meta.win_id);
                }
            }
            Ok(ClientEvent::Control(S2C::WindowUpdate(patch))) => {
                if patch.title.as_deref() == Some("X11 E2E Window") {
                    target_win_id = Some(patch.win_id);
                }
            }
            Ok(ClientEvent::Control(S2C::WindowIcon {
                win_id,
                width,
                height,
                rgba,
            })) => {
                if Some(win_id) == target_win_id && width == 16 && height == 16 && rgba.len() >= 4 {
                    // Check red icon RGBA pixel (255, 32, 32, 255).
                    if rgba[0] > 200 && rgba[1] < 80 && rgba[2] < 80 && rgba[3] > 200 {
                        verified_icon = true;
                    }
                }
            }
            Ok(ClientEvent::Control(S2C::AtlasLayout { epoch, slots, .. })) => {
                layouts.insert(epoch, slots);
            }
            Ok(ClientEvent::VideoFrame {
                epoch: Some(ep),
                frame,
            }) => {
                if let (Some(wid), Some(slots)) = (target_win_id, layouts.get(&ep)) {
                    if let Some(slot) = slots.iter().find(|s| s.win_id == wid) {
                        let (r, g, b) = frame.sample_rect_avg_rgb(slot);
                        if g > r + 70 && g > b + 70 {
                            verified_green = true;
                        }
                    }
                }
            }
            Ok(ClientEvent::Disconnected) => panic!("unexpected disconnect during X11 E2E"),
            _ => {}
        }
    }

    let win_id = target_win_id.expect("did not receive WindowCreate for X11 E2E Window");
    assert!(verified_green, "decoded H.264 pixels for X11 window were not green");
    assert!(
        verified_icon,
        "did not receive matching 16x16 red S2C::WindowIcon for X11 window"
    );

    // Inject pointer move + left click + key press and verify the X11 app receives them.
    // Give PointerMove (unreliable DC) and WindowFocus a brief beat to warp the X11 pointer
    // inside the window before clicking.
    conn.send(C2S::WindowFocus {
        win_id,
        focused: true,
    });
    conn.send(C2S::PointerMove {
        win_id,
        x: 100.0,
        y: 80.0,
    });
    std::thread::sleep(Duration::from_millis(150));

    let input_deadline = Instant::now() + Duration::from_secs(8);
    let mut last_send = Instant::now() - Duration::from_secs(1);
    while Instant::now() < input_deadline
        && !(saw_button_press.load(Ordering::SeqCst) && saw_key_press.load(Ordering::SeqCst))
    {
        if last_send.elapsed() >= Duration::from_millis(500) {
            conn.send(C2S::PointerMove {
                win_id,
                x: 100.0,
                y: 80.0,
            });
            conn.send(C2S::PointerButton {
                win_id,
                button: 1, // Seam convention: 1 = left mouse button
                pressed: true,
            });
            conn.send(C2S::PointerButton {
                win_id,
                button: 1,
                pressed: false,
            });
            // Send evdev KEY_A (30) press & release.
            conn.send(C2S::KeyEvent {
                keycode: 30,
                pressed: true,
                modifiers: 0,
            });
            conn.send(C2S::KeyEvent {
                keycode: 30,
                pressed: false,
                modifiers: 0,
            });
            last_send = Instant::now();
        }
        let _ = conn.events.recv_timeout(Duration::from_millis(50));
    }
    let got_btn = saw_button_press.load(Ordering::SeqCst);
    let got_key = saw_key_press.load(Ordering::SeqCst);
    assert!(
        got_btn,
        "X11 window did not receive injected ButtonPress (got_key={got_key})"
    );
    assert!(
        got_key,
        "X11 window did not receive injected KeyPress (got_btn={got_btn})"
    );

    // Close the X11 window and verify WindowDestroy arrives on the client.
    x11_stop.store(true, Ordering::SeqCst);
    let _ = x11_thread.join();

    let mut saw_destroy = false;
    let destroy_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < destroy_deadline && !saw_destroy {
        if let Ok(ClientEvent::Control(S2C::WindowDestroy { win_id: wid })) =
            conn.events.recv_timeout(Duration::from_millis(100))
        {
            if wid == win_id {
                saw_destroy = true;
            }
        }
    }
    assert!(
        saw_destroy,
        "client did not receive WindowDestroy after X11 window closed"
    );

    drop(conn);
    server.stop();
}

/// 2. Multi-Window Native Wayland over `iroh` QUIC E2E:
///    - Auth token reject/accept over iroh
///    - 2 simultaneous Wayland windows (Red & Blue) packed without overlap
///    - Decoded H.264 pixels verified for BOTH windows simultaneously
///    - Dynamic resize + repaint of Window A (Red -> Yellow, 320x200) updates AtlasLayout & pixels
///    - Closing Window A sends WindowDestroy while Window B continues streaming
///    - Disconnect + fresh reconnect over iroh ticket recovers Window B + Blue frames cleanly
#[test]
fn e2e_wayland_iroh_multi_window_resize_close_and_reconnect() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    init_crypto();

    let tmp = TempDirGuard(make_temp_dir("e2e-wl-iroh"));
    let token = "iroh-multi-win-secret".to_string();

    let server = spawn_server(ServerConfig {
        enable_webrtc: false,
        auth_token: Some(token.clone()),
        iroh: Some(IrohServerConfig {
            auth_token: None,
            relay: IrohRelayConfig::Disabled,
            key_path: None,
        }),
        mode: CaptureMode::Wayland {
            socket: None,
            xwayland: false,
        },
        atlas_w: 1024,
        atlas_h: 768,
        fps: 20,
        bitrate_bps: 2_500_000,
        ..ServerConfig::default()
    })
    .expect("spawn_server wayland+iroh");

    let ticket = server
        .iroh_ticket
        .clone()
        .expect("server must expose iroh_ticket");
    let socket_name = server
        .wayland_socket
        .clone()
        .expect("server must expose wayland_socket");
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
    let socket_path = PathBuf::from(&runtime_dir).join(&socket_name);

    // Wrong token must fail over iroh.
    let bad_opts = ConnectOptions {
        auth_token: Some("wrong-token".to_string()),
        decoder: DecoderKind::OpenH264,
        video_output: VideoOutputMode::Decoded,
        audio_output: AudioOutputMode::RawPcmu,
        ..ConnectOptions::default()
    };
    assert!(
        ClientConnection::connect_iroh(&ticket, &IrohRelayConfig::Disabled, &bad_opts).is_err(),
        "wrong iroh auth token must be rejected"
    );

    // Launch two simultaneous Wayland windows: Red (240x160) and Blue (220x160).
    let (tx_a, join_a) = spawn_wayland_test_window(
        socket_path.clone(),
        tmp.0.clone(),
        "Wayland Red".into(),
        "org.wlcast.red".into(),
        240,
        160,
        (230, 30, 30),
    );
    let (tx_b, join_b) = spawn_wayland_test_window(
        socket_path,
        tmp.0.clone(),
        "Wayland Blue".into(),
        "org.wlcast.blue".into(),
        220,
        160,
        (30, 60, 230),
    );

    let ok_opts = ConnectOptions {
        auth_token: Some(token),
        decoder: DecoderKind::OpenH264,
        video_output: VideoOutputMode::Decoded,
        audio_output: AudioOutputMode::RawPcmu,
        ..ConnectOptions::default()
    };
    let conn = ClientConnection::connect_iroh(&ticket, &IrohRelayConfig::Disabled, &ok_opts)
        .expect("connect_iroh valid token");

    let mut win_a: Option<u32> = None;
    let mut win_b: Option<u32> = None;
    let mut layouts: HashMap<u32, Vec<AtlasSlot>> = HashMap::new();
    let mut verified_both_colors = false;
    let mut last_epoch = 0u32;

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline && !verified_both_colors {
        match conn.events.recv_timeout(Duration::from_millis(100)) {
            Ok(ClientEvent::Control(S2C::WindowCreate(meta))) => {
                if meta.title == "Wayland Red" {
                    win_a = Some(meta.win_id);
                } else if meta.title == "Wayland Blue" {
                    win_b = Some(meta.win_id);
                }
            }
            Ok(ClientEvent::Control(S2C::WindowUpdate(patch))) => {
                if patch.title.as_deref() == Some("Wayland Red") {
                    win_a = Some(patch.win_id);
                } else if patch.title.as_deref() == Some("Wayland Blue") {
                    win_b = Some(patch.win_id);
                }
            }
            Ok(ClientEvent::Control(S2C::AtlasLayout { epoch, slots, .. })) => {
                last_epoch = last_epoch.max(epoch);
                layouts.insert(epoch, slots);
            }
            Ok(ClientEvent::VideoFrame {
                epoch: Some(ep),
                frame,
            }) => {
                if let (Some(id_a), Some(id_b), Some(slots)) = (win_a, win_b, layouts.get(&ep)) {
                    let slot_a = slots.iter().find(|s| s.win_id == id_a);
                    let slot_b = slots.iter().find(|s| s.win_id == id_b);
                    if let (Some(sa), Some(sb)) = (slot_a, slot_b) {
                        assert!(
                            !slots_overlap(sa, sb),
                            "multi-window atlas slots overlapped: {sa:?} vs {sb:?}"
                        );
                        let (ra, ga, ba) = frame.sample_rect_avg_rgb(sa);
                        let (rb, gb, bb) = frame.sample_rect_avg_rgb(sb);
                        let a_is_red = ra > ga + 80 && ra > ba + 80;
                        let b_is_blue = bb > rb + 80 && bb > gb + 80;
                        if a_is_red && b_is_blue {
                            verified_both_colors = true;
                        }
                    }
                }
            }
            Ok(ClientEvent::Disconnected) => panic!("unexpected iroh disconnect in phase 1"),
            _ => {}
        }
    }
    let id_a = win_a.expect("missing WindowCreate for Wayland Red");
    let id_b = win_b.expect("missing WindowCreate for Wayland Blue");
    assert!(
        verified_both_colors,
        "did not verify simultaneous Red & Blue decoded H.264 slots over iroh"
    );

    // Phase 2: Resize Window A to 320x200 and repaint solid Yellow (230, 220, 30).
    let epoch_before_resize = last_epoch;
    tx_a.send(WlCmd::Repaint {
        w: 320,
        h: 200,
        rgb: (230, 220, 30),
    })
    .expect("send repaint A");

    let mut verified_resized_yellow = false;
    let resize_deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < resize_deadline && !verified_resized_yellow {
        match conn.events.recv_timeout(Duration::from_millis(100)) {
            Ok(ClientEvent::Control(S2C::AtlasLayout { epoch, slots, .. })) => {
                last_epoch = last_epoch.max(epoch);
                layouts.insert(epoch, slots);
            }
            Ok(ClientEvent::VideoFrame {
                epoch: Some(ep),
                frame,
            }) if ep > epoch_before_resize => {
                if let Some(slots) = layouts.get(&ep) {
                    if let (Some(sa), Some(sb)) = (
                        slots.iter().find(|s| s.win_id == id_a),
                        slots.iter().find(|s| s.win_id == id_b),
                    ) {
                        if sa.w == 320 && sa.h == 200 {
                            let (ra, ga, ba) = frame.sample_rect_avg_rgb(sa);
                            let (rb, gb, bb) = frame.sample_rect_avg_rgb(sb);
                            let a_is_yellow = ra > ba + 80 && ga > ba + 80;
                            let b_is_blue = bb > rb + 80 && bb > gb + 80;
                            if a_is_yellow && b_is_blue {
                                verified_resized_yellow = true;
                            }
                        }
                    }
                }
            }
            Ok(ClientEvent::Disconnected) => panic!("unexpected iroh disconnect in phase 2"),
            _ => {}
        }
    }
    assert!(
        verified_resized_yellow,
        "Window A resize (320x200 Yellow) + Window B (Blue) did not verify over iroh"
    );

    // Phase 3: Close Window A and verify WindowDestroy for A while B remains alive.
    let _ = tx_a.send(WlCmd::Close);
    let _ = join_a.join();
    let mut saw_destroy_a = false;
    let close_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < close_deadline && !saw_destroy_a {
        if let Ok(ClientEvent::Control(S2C::WindowDestroy { win_id })) =
            conn.events.recv_timeout(Duration::from_millis(100))
        {
            if win_id == id_a {
                saw_destroy_a = true;
            }
        }
    }
    assert!(saw_destroy_a, "did not receive WindowDestroy for Window A");

    // Phase 4: Disconnect and reconnect fresh iroh client; Window B must recover cleanly.
    drop(conn);
    std::thread::sleep(Duration::from_millis(250));

    let conn2 = ClientConnection::connect_iroh(&ticket, &IrohRelayConfig::Disabled, &ok_opts)
        .expect("reconnect iroh client");
    let mut reconn_win_b: Option<u32> = None;
    let mut reconn_layouts: HashMap<u32, Vec<AtlasSlot>> = HashMap::new();
    let mut verified_reconn_blue = false;

    let reconn_deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < reconn_deadline && !verified_reconn_blue {
        match conn2.events.recv_timeout(Duration::from_millis(100)) {
            Ok(ClientEvent::Control(S2C::WindowCreate(meta))) => {
                if meta.title == "Wayland Blue" {
                    reconn_win_b = Some(meta.win_id);
                }
            }
            Ok(ClientEvent::Control(S2C::AtlasLayout { epoch, slots, .. })) => {
                reconn_layouts.insert(epoch, slots);
            }
            Ok(ClientEvent::VideoFrame {
                epoch: Some(ep),
                frame,
            }) => {
                if let (Some(wid), Some(slots)) = (reconn_win_b, reconn_layouts.get(&ep)) {
                    if let Some(sb) = slots.iter().find(|s| s.win_id == wid) {
                        let (rb, gb, bb) = frame.sample_rect_avg_rgb(sb);
                        if bb > rb + 80 && bb > gb + 80 {
                            verified_reconn_blue = true;
                        }
                    }
                }
            }
            Ok(ClientEvent::Disconnected) => panic!("unexpected disconnect on iroh reconnect"),
            _ => {}
        }
    }
    assert!(
        verified_reconn_blue,
        "reconnected iroh client did not recover surviving Window B Blue video stream"
    );

    drop(conn2);
    let _ = tx_b.send(WlCmd::Close);
    let _ = join_b.join();
    server.stop();
}

/// 3. Dual-Transport (TLS WebRTC + iroh QUIC simultaneously) + Multi-Chunk Bulk Transfer E2E.
///
/// Runs a real Wayland compositor server exposing both HTTPS+WebRTC (self-signed TLS + Bearer
/// token) and iroh QUIC simultaneously, connects two clients at once, verifies live H.264 video
/// + Pong on both transports, and verifies multi-chunk `BulkKind::FileDrop` payloads (40 KiB
/// each, 3 chunks) sent over BOTH WebRTC and iroh are reassembled byte-for-byte on the server.
#[test]
fn e2e_dual_transport_tls_webrtc_and_iroh_bulk_transfer() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    init_crypto();

    let tmp = TempDirGuard(make_temp_dir("e2e-dual-bulk"));
    let token = "dual-transport-token".to_string();
    let server = spawn_server(ServerConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        enable_webrtc: true,
        auth_token: Some(token.clone()),
        tls: Some(TlsServerConfig::SelfSigned {
            sans: vec!["127.0.0.1".to_string(), "localhost".to_string()],
        }),
        iroh: Some(IrohServerConfig {
            auth_token: None,
            relay: IrohRelayConfig::Disabled,
            key_path: None,
        }),
        mode: CaptureMode::Wayland {
            socket: None,
            xwayland: false,
        },
        atlas_w: 640,
        atlas_h: 360,
        fps: 15,
        bitrate_bps: 800_000,
        ..ServerConfig::default()
    })
    .expect("spawn dual-transport Wayland server");

    let ticket = server
        .iroh_ticket
        .clone()
        .expect("dual-transport server must expose iroh_ticket");
    let socket_name = server
        .wayland_socket
        .clone()
        .expect("dual-transport server must expose wayland_socket");
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
    let socket_path = PathBuf::from(&runtime_dir).join(&socket_name);

    let (cmd_tx, join_win) = spawn_wayland_test_window(
        socket_path,
        tmp.0.clone(),
        "Dual Transport Window".into(),
        "org.wlcast.dual".into(),
        240,
        160,
        (200, 120, 40),
    );

    // 1) Connect WebRTC + TLS + Bearer auth client.
    let webrtc_conn = ClientConnection::connect_with_options(
        server.addr,
        "127.0.0.1".parse().unwrap(),
        &ConnectOptions {
            auth_token: Some(token.clone()),
            tls: Some(TlsClientConfig {
                server_name: "localhost".to_string(),
                ca_cert_path: None,
                insecure_skip_verify: true,
            }),
            decoder: DecoderKind::OpenH264,
            video_output: VideoOutputMode::Decoded,
            audio_output: AudioOutputMode::RawPcmu,
            ..ConnectOptions::default()
        },
    )
    .expect("connect TLS WebRTC client");

    // 2) Simultaneously connect iroh QUIC client to the SAME server.
    let iroh_conn = ClientConnection::connect_iroh(
        &ticket,
        &IrohRelayConfig::Disabled,
        &ConnectOptions {
            auth_token: Some(token),
            decoder: DecoderKind::OpenH264,
            video_output: VideoOutputMode::Decoded,
            audio_output: AudioOutputMode::RawPcmu,
            ..ConnectOptions::default()
        },
    )
    .expect("connect iroh client concurrently");

    // Wait until BOTH transports have opened their control channel (proved by receiving an
    // initial WindowCreate / AtlasLayout control message) before sending Ping and multi-chunk
    // bulk transfers — WebRTC connect_with_options returns after SDP exchange while SCTP is
    // still completing its handshake.
    let mut webrtc_ready = false;
    let mut iroh_ready = false;
    let mut webrtc_ok = (false, false, false); // (pong, frame, bulk_on_disk)
    let mut iroh_ok = (false, false, false);
    let ready_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < ready_deadline && !(webrtc_ready && iroh_ready) {
        while let Ok(ev) = webrtc_conn.events.try_recv() {
            match ev {
                ClientEvent::Control(S2C::WindowCreate { .. } | S2C::AtlasLayout { .. }) => {
                    webrtc_ready = true;
                }
                ClientEvent::VideoFrame { frame, .. } => {
                    assert_eq!(frame.width, 640);
                    assert_eq!(frame.height, 360);
                    webrtc_ok.1 = true;
                }
                ClientEvent::Disconnected => panic!("webrtc client disconnected during handshake"),
                _ => {}
            }
        }
        while let Ok(ev) = iroh_conn.events.try_recv() {
            match ev {
                ClientEvent::Control(S2C::WindowCreate { .. } | S2C::AtlasLayout { .. }) => {
                    iroh_ready = true;
                }
                ClientEvent::VideoFrame { frame, .. } => {
                    assert_eq!(frame.width, 640);
                    assert_eq!(frame.height, 360);
                    iroh_ok.1 = true;
                }
                ClientEvent::Disconnected => panic!("iroh client disconnected during handshake"),
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        webrtc_ready && iroh_ready,
        "dual-transport control channels did not open (webrtc={webrtc_ready}, iroh={iroh_ready})"
    );

    // Unique transfer IDs so concurrent runs never collide in /tmp/seam-drops.
    let base_id = (std::process::id().wrapping_shl(12))
        ^ SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
    let webrtc_tid: u32 = base_id.wrapping_add(1);
    let iroh_tid: u32 = base_id.wrapping_add(2);

    struct DropDirGuard(PathBuf);
    impl Drop for DropDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let webrtc_drop_dir = DropDirGuard(PathBuf::from(format!("/tmp/seam-drops/{webrtc_tid}")));
    let iroh_drop_dir = DropDirGuard(PathBuf::from(format!("/tmp/seam-drops/{iroh_tid}")));
    let webrtc_drop_path = webrtc_drop_dir.0.join("webrtc-drop.bin");
    let iroh_drop_path = iroh_drop_dir.0.join("iroh-drop.bin");

    // 40 KiB deterministic payloads (3 × 16 KiB chunks: forces multi-chunk splitting &
    // reassembly while pacing sends so str0m's SCTP loop flushes each chunk to UDP).
    let webrtc_payload: Vec<u8> = (0..(40 * 1024))
        .map(|i| ((i * 31 + 7) & 0xff) as u8)
        .collect();
    let iroh_payload: Vec<u8> = (0..(40 * 1024))
        .map(|i| ((i * 17 + 131) & 0xff) as u8)
        .collect();

    webrtc_conn.send(C2S::Ping { seq: 101 });
    iroh_conn.send(C2S::Ping { seq: 202 });
    std::thread::sleep(Duration::from_millis(40));

    for chunk in split_bulk_c2s(
        webrtc_tid,
        BulkKind::FileDrop,
        0,
        "webrtc-drop.bin",
        &webrtc_payload,
    ) {
        webrtc_conn.send(chunk);
        std::thread::sleep(Duration::from_millis(30));
    }

    for chunk in split_bulk_c2s(
        iroh_tid,
        BulkKind::FileDrop,
        0,
        "iroh-drop.bin",
        &iroh_payload,
    ) {
        iroh_conn.send(chunk);
        std::thread::sleep(Duration::from_millis(10));
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline
        && !(webrtc_ok.0
            && webrtc_ok.1
            && webrtc_ok.2
            && iroh_ok.0
            && iroh_ok.1
            && iroh_ok.2)
    {
        while let Ok(ev) = webrtc_conn.events.try_recv() {
            match ev {
                ClientEvent::Control(S2C::Pong { seq: 101 }) => webrtc_ok.0 = true,
                ClientEvent::VideoFrame { frame, .. } => {
                    assert_eq!(frame.width, 640);
                    assert_eq!(frame.height, 360);
                    webrtc_ok.1 = true;
                }
                ClientEvent::Disconnected => panic!("webrtc client disconnected unexpectedly"),
                _ => {}
            }
        }
        while let Ok(ev) = iroh_conn.events.try_recv() {
            match ev {
                ClientEvent::Control(S2C::Pong { seq: 202 }) => iroh_ok.0 = true,
                ClientEvent::VideoFrame { frame, .. } => {
                    assert_eq!(frame.width, 640);
                    assert_eq!(frame.height, 360);
                    iroh_ok.1 = true;
                }
                ClientEvent::Disconnected => panic!("iroh client disconnected unexpectedly"),
                _ => {}
            }
        }
        if !webrtc_ok.2 && fs::read(&webrtc_drop_path).ok().as_deref() == Some(&webrtc_payload) {
            webrtc_ok.2 = true;
        }
        if !iroh_ok.2 && fs::read(&iroh_drop_path).ok().as_deref() == Some(&iroh_payload) {
            iroh_ok.2 = true;
        }
        std::thread::sleep(Duration::from_millis(30));
    }

    assert!(
        webrtc_ok.0 && webrtc_ok.1 && webrtc_ok.2,
        "WebRTC+TLS client failed dual-transport bulk check (pong, frame, bulk): {webrtc_ok:?}"
    );
    assert!(
        iroh_ok.0 && iroh_ok.1 && iroh_ok.2,
        "iroh QUIC client failed dual-transport bulk check (pong, frame, bulk): {iroh_ok:?}"
    );

    let _ = cmd_tx.send(WlCmd::Close);
    drop(webrtc_conn);
    drop(iroh_conn);
    let _ = join_win.join();
    server.stop();
}
