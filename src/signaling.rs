use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig as RustlsServerConfig, ServerConnection, StreamOwned};
use str0m::bwe::Bitrate;
use str0m::change::SdpOffer;
use str0m::{Candidate, RtcConfig};

use crate::session::run_session;
use crate::url_router::UrlForwardHub;
use crate::wayland_source::WaylandCompositorHandle;
use crate::{ServerConfig, TlsServerConfig};

pub fn build_tls_config(
    tls: &TlsServerConfig,
    listen_addr: SocketAddr,
    advertise_ip: Option<IpAddr>,
) -> io::Result<Arc<RustlsServerConfig>> {
    let (certs, key): (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) = match tls {
        TlsServerConfig::PemFiles {
            cert_path,
            key_path,
        } => {
            let mut cert_reader = BufReader::new(File::open(cert_path).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("open TLS cert {}: {e}", cert_path.display()),
                )
            })?);
            let certs = rustls_pemfile::certs(&mut cert_reader)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("parse TLS cert: {e}")))?;
            if certs.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("no certificates found in {}", cert_path.display()),
                ));
            }
            let mut key_reader = BufReader::new(File::open(key_path).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("open TLS key {}: {e}", key_path.display()),
                )
            })?);
            let key = rustls_pemfile::private_key(&mut key_reader)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("parse TLS key: {e}")))?
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("no private key found in {}", key_path.display()),
                    )
                })?;
            tracing::info!(
                "loaded TLS certificate ({} cert(s)) from {}",
                certs.len(),
                cert_path.display()
            );
            (certs, key)
        }
        TlsServerConfig::SelfSigned { sans } => {
            let mut all_sans = vec!["localhost".to_string(), "127.0.0.1".to_string()];
            if !listen_addr.ip().is_unspecified() {
                let s = listen_addr.ip().to_string();
                if !all_sans.contains(&s) {
                    all_sans.push(s);
                }
            }
            if let Some(adv) = advertise_ip {
                let s = adv.to_string();
                if !all_sans.contains(&s) {
                    all_sans.push(s);
                }
            }
            for s in sans {
                if !s.is_empty() && !all_sans.contains(s) {
                    all_sans.push(s.clone());
                }
            }
            let certified = rcgen::generate_simple_self_signed(all_sans.clone()).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::Other,
                    format!("generate self-signed TLS cert: {e}"),
                )
            })?;
            let cert_der = certified.cert.der().clone();
            let key_der = PrivateKeyDer::try_from(certified.signing_key.serialize_der())
                .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("serialize TLS key: {e}")))?;
            tracing::info!("generated ephemeral self-signed TLS cert for SANs={all_sans:?}");
            (vec![cert_der], key_der)
        }
    };

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let server_cfg = RustlsServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("TLS protocol config: {e}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("TLS server config: {e}")))?;
    Ok(Arc::new(server_cfg))
}

pub fn serve_loop(
    listener: TcpListener,
    config: ServerConfig,
    tls: Option<Arc<RustlsServerConfig>>,
    wayland: Option<WaylandCompositorHandle>,
    url_hub: Arc<UrlForwardHub>,
    stop: Arc<AtomicBool>,
) {
    for stream in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        match stream {
            Ok(s) => {
                let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
                let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
                let peer_addr = s.peer_addr().ok();
                let local_addr = s.local_addr().ok();
                let cfg = config.clone();
                let tls_cfg = tls.clone();
                let wl = wayland.clone();
                let hub = url_hub.clone();
                std::thread::spawn(move || {
                    let res = match tls_cfg {
                        Some(arc) => match ServerConnection::new(arc) {
                            Ok(conn) => {
                                let mut tls_stream = StreamOwned::new(conn, s);
                                let res = handle_http(
                                    &mut tls_stream,
                                    peer_addr,
                                    local_addr,
                                    cfg,
                                    wl,
                                    hub,
                                );
                                tls_stream.conn.send_close_notify();
                                let _ = tls_stream.flush();
                                res
                            }
                            Err(e) => Err(format!("TLS connection init failed: {e}")),
                        },
                        None => {
                            let mut plain = s;
                            handle_http(&mut plain, peer_addr, local_addr, cfg, wl, hub)
                        }
                    };
                    if let Err(e) = res {
                        tracing::warn!("signaling request error: {e}");
                    }
                });
            }
            Err(e) => {
                tracing::warn!("accept error: {e}");
            }
        }
    }
}

fn handle_http<S: Read + Write>(
    stream: &mut S,
    peer_addr: Option<SocketAddr>,
    local_addr: Option<SocketAddr>,
    config: ServerConfig,
    wayland: Option<WaylandCompositorHandle>,
    url_hub: Arc<UrlForwardHub>,
) -> Result<(), String> {
    let raw_offer_sdp = {
        let mut reader = BufReader::new(&mut *stream);
        let mut req_line = String::new();
        reader.read_line(&mut req_line).map_err(|e| e.to_string())?;
        if !req_line.starts_with("POST /offer") {
            drop(reader);
            let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            return Ok(());
        }

        let mut content_len = 0usize;
        let mut auth_header: Option<String> = None;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).map_err(|e| e.to_string())?;
            if line == "\r\n" || line == "\n" || line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse().unwrap_or(0);
                } else if k.eq_ignore_ascii_case("authorization") {
                    auth_header = Some(v.trim().to_string());
                }
            }
        }

        if let Some(expected) = config.auth_token.as_deref() {
            let provided = auth_header
                .as_deref()
                .and_then(|h| h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer ")));
            if !provided.is_some_and(|tok| ct_eq(tok.as_bytes(), expected.as_bytes())) {
                tracing::warn!("rejected unauthorized /offer from {peer_addr:?}");
                drop(reader);
                let resp = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                return Ok(());
            }
        }

        if content_len == 0 || content_len > 256 * 1024 {
            drop(reader);
            let resp = "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            return Ok(());
        }

        let mut body = vec![0u8; content_len];
        reader.read_exact(&mut body).map_err(|e| e.to_string())?;
        String::from_utf8(body).map_err(|e| e.to_string())?
    };

    let peer_ip = peer_addr.map(|a| a.ip());
    let offer_sdp = strip_colliding_local_candidates(&raw_offer_sdp, peer_ip);
    let offer = SdpOffer::from_sdp_string(&offer_sdp).map_err(|e| format!("bad offer: {e}"))?;

    let local_if_ip = local_addr
        .map(|a| a.ip())
        .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
    let bind_ip = match config.advertise_ip {
        Some(ip) if UdpSocket::bind((ip, 0)).is_ok() => ip,
        _ => local_if_ip,
    };
    let socket = bind_udp_socket(bind_ip, config.udp_port_range)?;
    let local_addr = socket.local_addr().map_err(|e| e.to_string())?;

    let initial_bps = (config.bitrate_bps as u64).max(500_000);
    let mut rtc = RtcConfig::new()
        .enable_bwe(Some(Bitrate::bps(initial_bps)))
        .set_mtu(1150..=1200)
        .build(Instant::now());
    rtc.bwe()
        .set_bitrate(Bitrate::ZERO, Bitrate::bps(initial_bps));
    let host_cand = Candidate::host(local_addr, "udp").map_err(|e| e.to_string())?;
    rtc.add_local_candidate(host_cand);
    if let Some(adv_ip) = config.advertise_ip {
        if adv_ip != local_addr.ip() {
            let pub_addr = std::net::SocketAddr::new(adv_ip, local_addr.port());
            let srflx =
                Candidate::server_reflexive(pub_addr, local_addr, "udp").map_err(|e| e.to_string())?;
            rtc.add_local_candidate(srflx);
            tracing::info!(
                "new WebRTC session bound on UDP {local_addr} (advertising srflx {pub_addr})"
            );
        } else {
            tracing::info!("new WebRTC session bound on UDP {local_addr}");
        }
    } else {
        tracing::info!("new WebRTC session bound on UDP {local_addr}");
    }

    let answer = rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|e| format!("accept_offer failed: {e}"))?;
    let answer_sdp = answer.to_sdp_string();

    std::thread::Builder::new()
        .name("seam-session".into())
        .spawn(move || run_session(rtc, socket, config, wayland, url_hub))
        .map_err(|e| e.to_string())?;

    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        answer_sdp.len()
    );
    stream.write_all(header.as_bytes()).map_err(|e| e.to_string())?;
    stream.write_all(answer_sdp.as_bytes()).map_err(|e| e.to_string())?;
    let _ = stream.flush();
    Ok(())
}

/// Drops any remote ICE candidate whose IP collides with a local non-loopback
/// interface on this server (e.g. a client TUN IP like 172.19.0.1 colliding
/// with a Docker bridge on the server), so str0m immediately uses the client's
/// peer-reflexive NAT/VPN address instead of looping DTLS into local loopback.
fn strip_colliding_local_candidates(sdp: &str, peer_ip: Option<std::net::IpAddr>) -> String {
    let mut out = String::with_capacity(sdp.len());
    for line in sdp.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if let Some(rest) = trimmed.strip_prefix("a=candidate:") {
            let mut parts = rest.split_whitespace();
            // a=candidate:<foundation> <component> <protocol> <priority> <ip> <port> ...
            if let Some(ip_str) = parts.nth(4) {
                if let Ok(ip) = ip_str.parse::<std::net::IpAddr>() {
                    let is_same_as_peer = peer_ip == Some(ip);
                    if !ip.is_loopback() && !is_same_as_peer && UdpSocket::bind((ip, 0)).is_ok() {
                        tracing::info!(
                            "stripping colliding remote ICE candidate {ip} (matches local interface, peer={peer_ip:?})"
                        );
                        continue;
                    }
                }
            }
        }
        out.push_str(line);
    }
    out
}

fn bind_udp_socket(
    bind_ip: std::net::IpAddr,
    port_range: Option<(u16, u16)>,
) -> Result<UdpSocket, String> {
    match port_range {
        Some((start, end)) => {
            let mut last_err = None;
            for port in start..=end {
                match UdpSocket::bind((bind_ip, port)) {
                    Ok(sock) => return Ok(sock),
                    Err(e) => last_err = Some(e),
                }
            }
            Err(format!(
                "no free UDP port on {bind_ip} in range {start}-{end}: {:?}",
                last_err
            ))
        }
        None => UdpSocket::bind((bind_ip, 0)).map_err(|e| e.to_string()),
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
