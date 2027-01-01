use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use wlcast_server::{
    spawn_server, CaptureMode, EncoderKind, IrohRelayConfig, IrohServerConfig, ServerConfig,
    TlsServerConfig,
};

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    str0m::crypto::from_feature_flags().install_process_default();

    let mut config = ServerConfig::default();
    if let Ok(tok) = std::env::var("WLCAST_TOKEN").or_else(|_| std::env::var("SEAM_TOKEN")) {
        if !tok.is_empty() {
            config.auth_token = Some(tok);
        }
    }
    if let Ok(domains) = std::env::var("WLCAST_REMOTE_URL_DOMAINS")
        .or_else(|_| std::env::var("SEAM_REMOTE_URL_DOMAINS"))
    {
        for d in domains.split(',') {
            let d = d.trim();
            if !d.is_empty() {
                config.url_routing.remote_domains.push(d.to_string());
            }
        }
    }
    let mut open_url_arg: Option<String> = None;
    let mut mode_str = String::from(default_mode_str(cfg!(target_os = "linux")));
    let mut display: Option<String> = None;
    let mut wayland_socket: Option<String> = None;
    let mut xwayland_opt: Option<bool> = None;
    let mut atlas_override = false;
    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut tls_self_signed = false;
    let mut tls_sans: Vec<String> = Vec::new();
    let mut enable_iroh = false;
    let mut iroh_only = false;
    let mut iroh_relays: Vec<String> = Vec::new();
    let mut iroh_key_path: Option<PathBuf> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--listen" => {
                if let Some(v) = args.next() {
                    config.listen_addr = v.parse::<SocketAddr>().expect("invalid --listen addr");
                }
            }
            "--advertise-ip" => {
                if let Some(v) = args.next() {
                    config.advertise_ip = Some(v.parse::<IpAddr>().expect("invalid --advertise-ip"));
                }
            }
            "--udp-port-range" => {
                if let Some(v) = args.next() {
                    let (s, e) = if let Some((a, b)) = v.split_once('-') {
                        (
                            a.parse::<u16>().expect("invalid --udp-port-range start"),
                            b.parse::<u16>().expect("invalid --udp-port-range end"),
                        )
                    } else {
                        let p = v.parse::<u16>().expect("invalid --udp-port-range port");
                        (p, p)
                    };
                    assert!(s > 0 && s <= e, "invalid --udp-port-range {s}-{e}");
                    config.udp_port_range = Some((s, e));
                }
            }
            "--mode" => {
                if let Some(v) = args.next() {
                    mode_str = v;
                }
            }
            "--display" => {
                if let Some(v) = args.next() {
                    display = Some(v);
                }
            }
            "--wayland-socket" => {
                if let Some(v) = args.next() {
                    if !v.is_empty() {
                        wayland_socket = Some(v);
                    }
                }
            }
            "--xwayland" => xwayland_opt = Some(true),
            "--no-xwayland" => xwayland_opt = Some(false),
            "--atlas" => {
                if let Some(v) = args.next() {
                    if let Some((w, h)) = v.split_once('x') {
                        config.atlas_w = w.parse::<u16>().expect("invalid --atlas width");
                        config.atlas_h = h.parse::<u16>().expect("invalid --atlas height");
                        atlas_override = true;
                    } else {
                        panic!("--atlas expects WxH (e.g. 1920x1080)");
                    }
                }
            }
            "--fps" => {
                if let Some(v) = args.next() {
                    config.fps = v.parse::<u32>().expect("invalid --fps");
                }
            }
            "--bitrate" => {
                if let Some(v) = args.next() {
                    config.bitrate_bps = v.parse::<u32>().expect("invalid --bitrate");
                }
            }
            "--scale" => {
                if let Some(v) = args.next() {
                    let s = v.parse::<f32>().expect("invalid --scale");
                    assert!(
                        s.is_finite() && (0.25..=4.0).contains(&s),
                        "invalid --scale {s} (expected 0.25..=4.0)"
                    );
                    config.x11_scale = s;
                }
            }
            "--token" => {
                if let Some(v) = args.next() {
                    if !v.is_empty() {
                        config.auth_token = Some(v);
                    }
                }
            }
            "--encoder" => {
                if let Some(v) = args.next() {
                    config.encoder = match v.as_str() {
                        "auto" => EncoderKind::Auto,
                        "nvenc" => EncoderKind::Nvenc,
                        "openh264" => EncoderKind::OpenH264,
                        other => panic!("unknown --encoder {other:?} (expected auto|nvenc|openh264)"),
                    };
                }
            }
            "--tls-cert" => {
                if let Some(v) = args.next() {
                    tls_cert = Some(PathBuf::from(v));
                }
            }
            "--tls-key" => {
                if let Some(v) = args.next() {
                    tls_key = Some(PathBuf::from(v));
                }
            }
            "--tls-self-signed" => tls_self_signed = true,
            "--tls-san" => {
                if let Some(v) = args.next() {
                    if !v.is_empty() {
                        tls_sans.push(v);
                    }
                }
            }
            "--iroh" => enable_iroh = true,
            "--iroh-only" => {
                enable_iroh = true;
                iroh_only = true;
            }
            "--iroh-relay" => {
                if let Some(v) = args.next() {
                    for part in v.split(',') {
                        let p = part.trim();
                        if !p.is_empty() {
                            iroh_relays.push(p.to_string());
                        }
                    }
                    enable_iroh = true;
                }
            }
            "--iroh-key" => {
                if let Some(v) = args.next() {
                    if !v.is_empty() {
                        iroh_key_path = Some(PathBuf::from(v));
                        enable_iroh = true;
                    }
                }
            }
            "--remote-url-domain" => {
                if let Some(v) = args.next() {
                    for part in v.split(',') {
                        let p = part.trim();
                        if !p.is_empty() {
                            config.url_routing.remote_domains.push(p.to_string());
                        }
                    }
                }
            }
            "--remote-browser" => {
                if let Some(v) = args.next() {
                    if !v.is_empty() {
                        config.url_routing.remote_browser = Some(v);
                    }
                }
            }
            "--open-url-socket" => {
                if let Some(v) = args.next() {
                    if !v.is_empty() {
                        config.url_routing.socket_path = Some(PathBuf::from(v));
                    }
                }
            }
            "--open-url" => {
                match args.next() {
                    Some(v) if !v.is_empty() => open_url_arg = Some(v),
                    _ => {
                        eprintln!("usage: seam-server --open-url <http(s)://...>");
                        std::process::exit(2);
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(url) = open_url_arg {
        if let Err(e) = wlcast_server::url_router::cli_open_url(
            &url,
            config.url_routing.socket_path.as_deref(),
            config.url_routing.remote_browser.as_deref(),
        ) {
            eprintln!("seam-server --open-url error: {e}");
            std::process::exit(1);
        }
        return;
    }

    config.tls = match (tls_cert, tls_key, tls_self_signed) {
        (Some(cert_path), Some(key_path), _) => Some(TlsServerConfig::PemFiles {
            cert_path,
            key_path,
        }),
        (Some(_), None, _) | (None, Some(_), _) => {
            panic!("--tls-cert and --tls-key must be provided together");
        }
        (None, None, true) => Some(TlsServerConfig::SelfSigned { sans: tls_sans }),
        (None, None, false) => None,
    };

    let xwayland_available =
        mode_str == "wayland" && xwayland_opt.is_none() && is_xwayland_in_path();
    config.mode = resolve_capture_mode(
        &mode_str,
        display,
        wayland_socket,
        xwayland_opt,
        xwayland_available,
    );
    if !atlas_override && !matches!(config.mode, CaptureMode::Demo) {
        config.atlas_w = 1920;
        config.atlas_h = 1080;
    }

    if enable_iroh {
        let relay = if iroh_relays.len() == 1 && iroh_relays[0].eq_ignore_ascii_case("disabled") {
            IrohRelayConfig::Disabled
        } else if !iroh_relays.is_empty() {
            IrohRelayConfig::Custom(iroh_relays)
        } else {
            IrohRelayConfig::Default
        };
        config.iroh = Some(IrohServerConfig {
            auth_token: config.auth_token.clone(),
            relay,
            key_path: iroh_key_path,
        });
    }
    if iroh_only {
        config.enable_webrtc = false;
    }

    tracing::info!(
        "starting seam-server mode={:?} atlas={}x{} fps={} bitrate={} auth={} webrtc={} iroh={}",
        config.mode,
        config.atlas_w,
        config.atlas_h,
        config.fps,
        config.bitrate_bps,
        if config.auth_token.is_some() { "bearer" } else { "none" },
        config.enable_webrtc,
        config.iroh.is_some(),
    );

    let scheme = if config.tls.is_some() { "https" } else { "http" };
    let webrtc_enabled = config.enable_webrtc;
    let handle = spawn_server(config).expect("failed to start seam-server");
    if webrtc_enabled {
        tracing::info!(
            "seam-server signaling listening on {scheme}://{}/offer",
            handle.addr
        );
    }
    if let (Some(eid), Some(ticket)) = (
        handle.iroh_endpoint_id.as_deref(),
        handle.iroh_ticket.as_deref(),
    ) {
        tracing::info!("seam-server iroh endpoint id: {eid}");
        tracing::info!("seam-server iroh ticket: {ticket}");
    }

    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

fn default_mode_str(is_linux: bool) -> &'static str {
    if is_linux {
        "wayland"
    } else {
        "demo"
    }
}

fn resolve_capture_mode(
    mode_str: &str,
    display: Option<String>,
    wayland_socket: Option<String>,
    xwayland_opt: Option<bool>,
    xwayland_available: bool,
) -> CaptureMode {
    match mode_str {
        "x11" => CaptureMode::X11 { display },
        "wayland" => CaptureMode::Wayland {
            socket: wayland_socket,
            xwayland: xwayland_opt.unwrap_or(xwayland_available),
        },
        "demo" => CaptureMode::Demo,
        other => panic!("unknown --mode {other:?} (expected 'wayland', 'x11', or 'demo')"),
    }
}

fn is_xwayland_in_path() -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    is_executable_in_dirs("Xwayland", std::env::split_paths(&path_var))
}

fn is_executable_in_dirs<I, P>(program: &str, dirs: I) -> bool
where
    I: IntoIterator<Item = P>,
    P: AsRef<std::path::Path>,
{
    for dir in dirs {
        let candidate = dir.as_ref().join(program);
        if let Ok(meta) = std::fs::metadata(&candidate) {
            if !meta.is_file() {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o111 != 0 {
                    return true;
                }
            }
            #[cfg(not(unix))]
            {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_mode_prefers_wayland_on_linux_and_demo_elsewhere() {
        assert_eq!(default_mode_str(true), "wayland");
        assert_eq!(default_mode_str(false), "demo");
    }

    #[test]
    fn resolve_capture_mode_auto_detects_xwayland_and_respects_overrides() {
        assert!(matches!(
            resolve_capture_mode("wayland", None, Some("seam-0".into()), None, true),
            CaptureMode::Wayland {
                socket: Some(ref s),
                xwayland: true,
            } if s == "seam-0"
        ));
        assert!(matches!(
            resolve_capture_mode("wayland", None, None, None, false),
            CaptureMode::Wayland {
                socket: None,
                xwayland: false,
            }
        ));
        assert!(matches!(
            resolve_capture_mode("wayland", None, None, Some(false), true),
            CaptureMode::Wayland {
                socket: None,
                xwayland: false,
            }
        ));
        assert!(matches!(
            resolve_capture_mode("wayland", None, None, Some(true), false),
            CaptureMode::Wayland {
                socket: None,
                xwayland: true,
            }
        ));
        assert!(matches!(
            resolve_capture_mode("x11", Some(":77".into()), None, None, true),
            CaptureMode::X11 {
                display: Some(ref d),
            } if d == ":77"
        ));
        assert!(matches!(
            resolve_capture_mode("demo", None, None, None, true),
            CaptureMode::Demo
        ));
    }

    #[test]
    fn executable_lookup_finds_only_executable_files() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "seam-xwl-detect-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let bin = dir.join("Xwayland");
        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(!is_executable_in_dirs("Xwayland", [&dir]));
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(is_executable_in_dirs("Xwayland", [&dir]));
        assert!(!is_executable_in_dirs("Xwayland", [dir.join("missing")]));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
