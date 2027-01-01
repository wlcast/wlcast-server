use std::time::{Duration, Instant};

use wlcast_core::{
    AudioOutputMode, ClientConnection, ClientEvent, ConnectOptions, DecoderKind, IrohRelayConfig,
    SessionState, VideoOutputMode,
};
use wlcast_proto::{C2S, S2C};
use wlcast_server::{spawn_server, CaptureMode, IrohServerConfig, ServerConfig};

#[test]
fn iroh_demo_end_to_end_control_video_and_auth() {
    let server = spawn_server(ServerConfig {
        enable_webrtc: false,
        auth_token: Some("iroh-e2e-secret".to_string()),
        iroh: Some(IrohServerConfig {
            auth_token: None, // inherits ServerConfig::auth_token
            relay: IrohRelayConfig::Disabled,
            key_path: None,
        }),
        mode: CaptureMode::Demo,
        atlas_w: 640,
        atlas_h: 360,
        fps: 15,
        bitrate_bps: 800_000,
        ..ServerConfig::default()
    })
    .expect("spawn iroh-only demo server");

    let ticket = server
        .iroh_ticket
        .clone()
        .expect("server must expose iroh_ticket");
    assert!(wlcast_core::is_iroh_target(&ticket));

    // Wrong token must be rejected during the iroh handshake.
    let bad_opts = ConnectOptions {
        auth_token: Some("wrong-secret".to_string()),
        decoder: DecoderKind::OpenH264,
        video_output: VideoOutputMode::Decoded,
        audio_output: AudioOutputMode::RawPcmu,
        ..ConnectOptions::default()
    };
    assert!(
        ClientConnection::connect_iroh(&ticket, &IrohRelayConfig::Disabled, &bad_opts).is_err(),
        "wrong auth_token should be rejected"
    );

    // Valid token connects, receives ServerHello, WindowCreated, AtlasLayout, Pong, and decoded H.264 frames.
    let ok_opts = ConnectOptions {
        auth_token: Some("iroh-e2e-secret".to_string()),
        decoder: DecoderKind::OpenH264,
        video_output: VideoOutputMode::Decoded,
        audio_output: AudioOutputMode::RawPcmu,
        ..ConnectOptions::default()
    };
    let conn = ClientConnection::connect_iroh(&ticket, &IrohRelayConfig::Disabled, &ok_opts)
        .expect("connect_iroh with valid token");

    let mut state = SessionState::new();
    let mut got_connected = false;
    let mut got_hello = false;
    let mut got_pong = false;
    let mut got_frame = false;
    let mut sent_ping = false;

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline && !(got_connected && got_hello && got_pong && got_frame) {
        match conn.events.recv_timeout(Duration::from_millis(100)) {
            Ok(ClientEvent::Connected) => {
                got_connected = true;
                if !sent_ping {
                    conn.send(C2S::Ping { seq: 77 });
                    sent_ping = true;
                }
            }
            Ok(ClientEvent::Control(msg)) => {
                match &msg {
                    S2C::ServerHello { .. } => got_hello = true,
                    S2C::Pong { seq: 77 } => got_pong = true,
                    _ => {}
                }
                state.apply_control(msg);
            }
            Ok(ClientEvent::VideoFrame { frame, .. }) => {
                assert_eq!(frame.width, 640);
                assert_eq!(frame.height, 360);
                assert!(frame.y.iter().any(|&b| b != 0));
                got_frame = true;
            }
            Ok(ClientEvent::Disconnected) => panic!("unexpected iroh disconnect"),
            Ok(_) => {}
            Err(_) => {}
        }
    }

    assert!(got_connected, "expected Connected event");
    assert!(got_hello, "expected ServerHello");
    assert!(got_pong, "expected Pong for seq 77");
    assert!(got_frame, "expected decoded H.264 VideoFrame over iroh");
    assert!(
        !state.windows.is_empty(),
        "expected demo windows in SessionState"
    );

    drop(conn);
    server.stop();
}
