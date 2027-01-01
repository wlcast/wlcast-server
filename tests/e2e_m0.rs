use std::collections::HashMap;
use std::time::{Duration, Instant};

use wlcast_core::webrtc::{ClientConnection, ClientEvent};
use wlcast_proto::{AtlasSlot, C2S, S2C};
use wlcast_server::{spawn_server, ServerConfig};

/// End-to-end M0 integration test:
/// Real signaling (HTTP POST /offer) -> Real UDP ICE/DTLS/SRTP -> OpenH264 encode/decode ->
/// SEI layout_epoch frame-sync verification -> Window color isolation check -> C2S input & Ping/Pong.
#[test]
fn m0_webrtc_atlas_epoch_and_input_roundtrip() {
    str0m::crypto::from_feature_flags().install_process_default();

    let server = spawn_server(ServerConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        advertise_ip: None,
        atlas_w: 1024,
        atlas_h: 768,
        fps: 20,
        ..ServerConfig::default()
    })
    .expect("spawn_server");

    let conn = ClientConnection::connect(server.addr, "127.0.0.1".parse().unwrap(), None)
        .expect("client connect");

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut got_hello = false;
    let mut created_windows: Vec<u32> = Vec::new();
    let mut layouts: HashMap<u32, Vec<AtlasSlot>> = HashMap::new();
    let mut decoded_frames = 0u32;
    let mut epoch_matched_frames = 0u32;
    let mut initial_epoch: Option<u32> = None;
    let mut saw_resized_epoch = false;
    let mut got_pong = false;
    let mut sent_input = false;
    let mut verified_colors = false;

    while Instant::now() < deadline {
        match conn.events.recv_timeout(Duration::from_millis(200)) {
            Ok(ClientEvent::Control(msg)) => match msg {
                S2C::ServerHello { .. } => got_hello = true,
                S2C::WindowCreate(meta) => {
                    if !created_windows.contains(&meta.win_id) {
                        created_windows.push(meta.win_id);
                    }
                }
                S2C::AtlasLayout { epoch, slots, .. } => {
                    if initial_epoch.is_none() {
                        initial_epoch = Some(epoch);
                    }
                    layouts.insert(epoch, slots);
                    if !sent_input {
                        conn.send(C2S::PointerMove {
                            win_id: 1,
                            x: 100.0,
                            y: 100.0,
                        });
                        conn.send(C2S::PointerButton {
                            win_id: 1,
                            button: 1,
                            pressed: true,
                        });
                        conn.send(C2S::WindowResize {
                            win_id: 2,
                            w: 410,
                            h: 290,
                            scale: 1.0,
                        });
                        conn.send(C2S::Ping { seq: 777 });
                        sent_input = true;
                    }
                }
                S2C::Pong { seq } if seq == 777 => {
                    got_pong = true;
                }
                _ => {}
            },
            Ok(ClientEvent::VideoFrame { epoch, frame }) => {
                decoded_frames += 1;
                if let Some(ep) = epoch {
                    if let Some(slots) = layouts.get(&ep) {
                        epoch_matched_frames += 1;
                        if initial_epoch.is_some_and(|init| ep > init) {
                            saw_resized_epoch = true;
                        }
                        if let (Some(s1), Some(s2)) = (
                            slots.iter().find(|s| s.win_id == 1),
                            slots.iter().find(|s| s.win_id == 2),
                        ) {
                            let (r1, _g1, b1) = frame.sample_rect_avg_rgb(s1);
                            let (r2, g2, _b2) = frame.sample_rect_avg_rgb(s2);
                            // Window 1 is deep-blue palette (b > r); Window 2 is forest-green palette (g > r).
                            if b1 > r1 && g2 > r2 {
                                verified_colors = true;
                            }
                        }
                    }
                }
                if got_hello
                    && created_windows.len() >= 2
                    && epoch_matched_frames >= 5
                    && saw_resized_epoch
                    && verified_colors
                    && got_pong
                {
                    break;
                }
            }
            Ok(ClientEvent::Connected) => {}
            Ok(ClientEvent::EncodedVideo { .. }) | Ok(ClientEvent::AudioPcmu(_)) => {}
            Ok(ClientEvent::Disconnected) => panic!("unexpected disconnect"),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(e) => panic!("channel error: {e}"),
        }
    }

    conn.shutdown();
    server.stop();

    assert!(got_hello, "did not receive ServerHello");
    assert!(
        created_windows.contains(&1) && created_windows.contains(&2),
        "expected windows 1 and 2, got {created_windows:?}"
    );
    assert!(
        decoded_frames >= 5,
        "expected >=5 decoded H.264 frames, got {decoded_frames}"
    );
    assert!(
        epoch_matched_frames >= 5,
        "expected >=5 SEI epoch-matched frames, got {epoch_matched_frames}"
    );
    assert!(
        saw_resized_epoch,
        "expected video stream SEI epoch to advance after WindowResize"
    );
    assert!(
        verified_colors,
        "window 1/2 atlas crop color isolation check failed"
    );
    assert!(got_pong, "did not receive Pong for Ping(777)");
}

#[test]
fn m3_bearer_token_auth_rejects_invalid_and_accepts_valid() {
    str0m::crypto::from_feature_flags().install_process_default();

    let cfg = ServerConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        advertise_ip: Some("127.0.0.1".parse().unwrap()),
        fps: 15,
        auth_token: Some("seam-secret-test-token".into()),
        ..Default::default()
    };
    let server = spawn_server(cfg).expect("start auth server");
    let local_ip = "127.0.0.1".parse().unwrap();

    let err_none = ClientConnection::connect(server.addr, local_ip, None)
        .err()
        .expect("expected missing token to be rejected");
    assert!(err_none.contains("401"), "expected 401, got: {err_none}");

    let err_wrong = ClientConnection::connect(server.addr, local_ip, Some("wrong-token"))
        .err()
        .expect("expected wrong token to be rejected");
    assert!(err_wrong.contains("401"), "expected 401, got: {err_wrong}");

    let conn = ClientConnection::connect(server.addr, local_ip, Some("seam-secret-test-token"))
        .expect("expected valid token to succeed");
    conn.shutdown();
    server.stop();
}

#[test]
fn m4_tls_self_signed_signaling_and_auth() {
    use wlcast_core::webrtc::{ConnectOptions, TlsClientConfig};
    use wlcast_server::TlsServerConfig;

    str0m::crypto::from_feature_flags().install_process_default();

    let cfg = ServerConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        advertise_ip: Some("127.0.0.1".parse().unwrap()),
        fps: 15,
        auth_token: Some("seam-tls-secret".into()),
        tls: Some(TlsServerConfig::SelfSigned { sans: Vec::new() }),
        ..Default::default()
    };
    let server = spawn_server(cfg).expect("start TLS signaling server");
    let local_ip = "127.0.0.1".parse().unwrap();

    // 1. Default strict verification must reject the self-signed certificate.
    let strict_opts = ConnectOptions {
        auth_token: Some("seam-tls-secret".into()),
        tls: Some(TlsClientConfig {
            server_name: "127.0.0.1".into(),
            ca_cert_path: None,
            insecure_skip_verify: false,
        }),
        ..Default::default()
    };
    assert!(
        ClientConnection::connect_with_options(server.addr, local_ip, &strict_opts).is_err(),
        "strict TLS verification should reject self-signed cert"
    );

    // 2. Wrong Bearer token over HTTPS must still return 401.
    let wrong_tok_opts = ConnectOptions {
        auth_token: Some("wrong-token".into()),
        tls: Some(TlsClientConfig {
            server_name: "127.0.0.1".into(),
            ca_cert_path: None,
            insecure_skip_verify: true,
        }),
        ..Default::default()
    };
    let err = ClientConnection::connect_with_options(server.addr, local_ip, &wrong_tok_opts)
        .err()
        .expect("wrong token over TLS should fail");
    assert!(err.contains("401"), "expected 401 over TLS, got: {err}");

    // 3. Valid token + insecure self-signed TLS should complete WebRTC handshake and deliver AtlasLayout.
    let ok_opts = ConnectOptions {
        auth_token: Some("seam-tls-secret".into()),
        tls: Some(TlsClientConfig {
            server_name: "127.0.0.1".into(),
            ca_cert_path: None,
            insecure_skip_verify: true,
        }),
        ..Default::default()
    };
    let conn = ClientConnection::connect_with_options(server.addr, local_ip, &ok_opts)
        .expect("TLS signaling with valid token should succeed");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got_layout = false;
    while Instant::now() < deadline {
        if let Ok(ClientEvent::Control(S2C::AtlasLayout { slots, .. })) =
            conn.events.recv_timeout(Duration::from_millis(200))
        {
            if !slots.is_empty() {
                got_layout = true;
                break;
            }
        }
    }
    conn.shutdown();
    server.stop();
    assert!(got_layout, "did not receive AtlasLayout over TLS-signaled WebRTC session");
}

#[test]
fn core_encoded_annexb_passthrough_and_session_state() {
    use wlcast_core::{AudioOutputMode, ConnectOptions, SessionState, VideoOutputMode};

    str0m::crypto::from_feature_flags().install_process_default();

    let server = spawn_server(ServerConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        atlas_w: 640,
        atlas_h: 480,
        fps: 15,
        ..ServerConfig::default()
    })
    .expect("spawn_server");

    let opts = ConnectOptions {
        video_output: VideoOutputMode::EncodedAnnexB,
        audio_output: AudioOutputMode::RawPcmu,
        ..ConnectOptions::default()
    };
    let conn = ClientConnection::connect_with_options(
        server.addr,
        "127.0.0.1".parse().unwrap(),
        &opts,
    )
    .expect("connect in EncodedAnnexB mode");

    let mut session = SessionState::new();
    let mut encoded_frames = 0usize;
    let mut matched_layout = false;
    let deadline = Instant::now() + Duration::from_secs(10);

    while Instant::now() < deadline {
        match conn.events.recv_timeout(Duration::from_millis(200)) {
            Ok(ClientEvent::Control(msg)) => {
                session.apply_control(msg);
            }
            Ok(ClientEvent::EncodedVideo { epoch, annexb }) => {
                assert!(
                    !annexb.is_empty(),
                    "EncodedAnnexB must forward non-empty H.264 Access Units"
                );
                encoded_frames += 1;
                if let Some(layout) = session.select_layout_for_epoch(epoch) {
                    if !layout.slots.is_empty() {
                        matched_layout = true;
                    }
                }
                if encoded_frames >= 3 && matched_layout && !session.windows.is_empty() {
                    break;
                }
            }
            Ok(ClientEvent::VideoFrame { .. }) => {
                panic!("unexpected decoded VideoFrame in EncodedAnnexB mode");
            }
            Ok(ClientEvent::Disconnected) => panic!("unexpected disconnect"),
            _ => {}
        }
    }

    conn.shutdown();
    server.stop();
    assert!(encoded_frames >= 3, "expected >=3 raw Annex-B frames, got {encoded_frames}");
    assert!(matched_layout, "expected SessionState to match layout epoch");
    assert!(!session.windows.is_empty(), "expected SessionState to track remote windows");
}
