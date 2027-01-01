pub mod apps;
pub mod audio;
pub mod dmabuf;
pub mod encoder;
pub mod nvenc_native;
pub mod scene;
pub mod session;
pub mod signaling;
pub mod source;
pub mod url_router;
pub mod wayland_source;
pub mod x11_source;
pub mod x11_wm;
pub mod xwayland;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub use encoder::EncoderKind;
pub use url_router::UrlRoutingConfig;
pub use wlcast_transport::{IrohRelayConfig, IrohServerConfig};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlsServerConfig {
    /// Load certificate chain and private key from PEM files (`--tls-cert` / `--tls-key`).
    PemFiles {
        cert_path: PathBuf,
        key_path: PathBuf,
    },
    /// Generate an ephemeral self-signed certificate on startup (`--tls-self-signed`).
    SelfSigned {
        /// Additional SAN hostnames/IPs to include alongside `localhost` / listen / advertise IPs.
        sans: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureMode {
    Demo,
    X11 {
        display: Option<String>,
    },
    Wayland {
        socket: Option<String>,
        xwayland: bool,
    },
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub listen_addr: SocketAddr,
    /// Explicit ICE candidate IP to advertise; `None` auto-detects from the signaling socket's local IP.
    pub advertise_ip: Option<std::net::IpAddr>,
    /// Optional inclusive UDP port range for WebRTC media sockets (e.g. `58181..=58190` behind cloud NSGs).
    pub udp_port_range: Option<(u16, u16)>,
    /// Optional shared Bearer token required on `POST /offer` (`Authorization: Bearer <token>`).
    pub auth_token: Option<String>,
    /// Optional TLS configuration for `https://<listen>/offer` signaling.
    pub tls: Option<TlsServerConfig>,
    pub mode: CaptureMode,
    pub encoder: EncoderKind,
    pub atlas_w: u16,
    pub atlas_h: u16,
    pub fps: u32,
    pub bitrate_bps: u32,
    /// Fixed DPI scale factor reported for X11 windows (default `1.0`; e.g. `1.5` when apps run
    /// under `QT_SCALE_FACTOR=1.5` / `GDK_SCALE=2`).
    pub x11_scale: f32,
    /// Remote-to-local URL routing configuration (loopback & special domains stay remote).
    pub url_routing: UrlRoutingConfig,
    /// Enable the HTTP/HTTPS WebRTC (`str0m`) signaling listener (default `true`).
    pub enable_webrtc: bool,
    /// Optional `iroh` QUIC P2P/Relay transport configuration (can run alongside WebRTC or standalone).
    pub iroh: Option<IrohServerConfig>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: "0.0.0.0:9000".parse().unwrap(),
            advertise_ip: None,
            udp_port_range: None,
            auth_token: None,
            tls: None,
            mode: CaptureMode::Demo,
            encoder: EncoderKind::Auto,
            atlas_w: 1280,
            atlas_h: 720,
            fps: 30,
            bitrate_bps: 3_500_000,
            x11_scale: 1.0,
            url_routing: UrlRoutingConfig::default(),
            enable_webrtc: true,
            iroh: None,
        }
    }
}

pub struct ServerHandle {
    pub addr: SocketAddr,
    pub iroh_ticket: Option<String>,
    pub iroh_endpoint_id: Option<String>,
    pub wayland_socket: Option<String>,
    wayland_handle: Option<wayland_source::WaylandCompositorHandle>,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
    iroh_handle: Option<wlcast_transport::IrohServerHandle>,
    wm_join: Option<std::thread::JoinHandle<()>>,
    url_join: Option<std::thread::JoinHandle<()>>,
}

impl ServerHandle {
    pub fn xwayland_display(&self) -> Option<String> {
        self.wayland_handle
            .as_ref()
            .and_then(|h| h.xwayland_display())
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(iroh) = self.iroh_handle.take() {
            iroh.stop();
        }
        // Poke the WebRTC signaling listener so accept() unblocks immediately.
        if self.join.is_some() {
            let _ = std::net::TcpStream::connect(self.addr);
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        if let Some(j) = self.wm_join.take() {
            let _ = j.join();
        }
        if let Some(j) = self.url_join.take() {
            let _ = j.join();
        }
    }
}

pub(crate) fn session_env_overrides(
    mode: &CaptureMode,
    socket_path: &std::path::Path,
    wayland_socket: Option<&str>,
) -> Vec<(String, String)> {
    let mut env = vec![(
        "SEAM_OPEN_URL_SOCKET".to_string(),
        socket_path.to_string_lossy().to_string(),
    )];
    match mode {
        CaptureMode::X11 { display: Some(d) } => {
            env.push(("DISPLAY".to_string(), d.clone()));
        }
        CaptureMode::Wayland { socket, .. } => {
            let resolved = wayland_socket
                .filter(|s| !s.is_empty())
                .or_else(|| socket.as_deref().filter(|s| !s.is_empty()));
            if let Some(s) = resolved {
                env.push(("WAYLAND_DISPLAY".to_string(), s.to_string()));
            }
        }
        _ => {}
    }
    env
}

pub fn spawn_server(config: ServerConfig) -> std::io::Result<ServerHandle> {
    if !config.enable_webrtc && config.iroh.is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "at least one transport (WebRTC or iroh) must be enabled",
        ));
    }
    let (listener, addr, tls_cfg) = if config.enable_webrtc {
        let listener = std::net::TcpListener::bind(config.listen_addr)?;
        let addr = listener.local_addr()?;
        let tls_cfg = match &config.tls {
            Some(t) => Some(signaling::build_tls_config(t, addr, config.advertise_ip)?),
            None => None,
        };
        (Some(listener), addr, tls_cfg)
    } else {
        (None, "0.0.0.0:0".parse().unwrap(), None)
    };
    let stop = Arc::new(AtomicBool::new(false));
    let mut wayland_handle = None;
    let wm_join = match &config.mode {
        CaptureMode::X11 { display } => x11_wm::spawn_rootless_wm(display.clone(), stop.clone()),
        CaptureMode::Wayland { socket, xwayland } => {
            let (handle, join) =
                wayland_source::spawn_wayland_compositor(socket.clone(), *xwayland, stop.clone())?;
            wayland_handle = Some(handle);
            Some(join)
        }
        CaptureMode::Demo => None,
    };
    let wayland_socket = wayland_handle
        .as_ref()
        .and_then(|h| h.socket_name().map(String::from));
    let url_hub = url_router::UrlForwardHub::new(config.url_routing.clone());
    let env_overrides = session_env_overrides(
        &config.mode,
        url_hub.socket_path(),
        wayland_socket.as_deref(),
    );
    let url_join = if matches!(config.mode, CaptureMode::Demo) {
        None
    } else {
        url_router::spawn_url_forward_listener(url_hub.clone(), env_overrides, stop.clone())
    };
    let wayland_handle_out = wayland_handle.clone();

    let (iroh_handle, iroh_ticket, iroh_endpoint_id) = if let Some(mut iroh_cfg) = config.iroh.clone()
    {
        if iroh_cfg.auth_token.is_none() {
            iroh_cfg.auth_token = config.auth_token.clone();
        }
        let cfg_for_iroh = config.clone();
        let wayland_for_iroh = wayland_handle.clone();
        let url_hub_for_iroh = url_hub.clone();
        let handle =
            wlcast_transport::spawn_iroh_server(iroh_cfg, stop.clone(), move |transport| {
                session::run_session_with_transport(
                    transport,
                    cfg_for_iroh.clone(),
                    wayland_for_iroh.clone(),
                    url_hub_for_iroh.clone(),
                );
            })
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        let ticket = handle.ticket.clone();
        let eid = handle.endpoint_id.to_string();
        (Some(handle), Some(ticket), Some(eid))
    } else {
        (None, None, None)
    };

    let join = if let Some(listener) = listener {
        let stop_clone = stop.clone();
        Some(
            std::thread::Builder::new()
                .name("seam-signaling".into())
                .spawn(move || {
                    signaling::serve_loop(
                        listener,
                        config,
                        tls_cfg,
                        wayland_handle,
                        url_hub,
                        stop_clone,
                    );
                })?,
        )
    } else {
        None
    };

    Ok(ServerHandle {
        addr,
        iroh_ticket,
        iroh_endpoint_id,
        wayland_socket,
        wayland_handle: wayland_handle_out,
        stop,
        join,
        iroh_handle,
        wm_join,
        url_join,
    })
}
