use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use wlcast_ffi::{
    FfiAudioOutputMode, FfiConnectConfig, FfiDecodedFrame, FfiDisplayInfo, FfiLayoutSnapshot,
    FfiSessionEffect, FfiVideoOutputMode, WlcastClient, WlcastEventHandler,
};
use wlcast_server::{spawn_server, ServerConfig};

#[derive(Default)]
struct CaptureState {
    connected: bool,
    window_created: bool,
    layout_changed: bool,
    encoded_frames: usize,
    matched_layout_on_video: bool,
    last_annexb_len: usize,
}

struct TestHandler {
    inner: Arc<(Mutex<CaptureState>, Condvar)>,
}

impl WlcastEventHandler for TestHandler {
    fn on_connected(&self) {
        let (lock, cv) = &*self.inner;
        lock.lock().unwrap().connected = true;
        cv.notify_all();
    }

    fn on_disconnected(&self) {}

    fn on_effect(&self, effect: FfiSessionEffect) {
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap();
        match effect {
            FfiSessionEffect::WindowCreated { .. } => st.window_created = true,
            FfiSessionEffect::LayoutChanged { .. } => st.layout_changed = true,
            _ => {}
        }
        cv.notify_all();
    }

    fn on_encoded_video(
        &self,
        _epoch: Option<u32>,
        layout: Option<FfiLayoutSnapshot>,
        annexb: Vec<u8>,
    ) {
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap();
        st.encoded_frames += 1;
        st.last_annexb_len = annexb.len();
        if let Some(l) = layout {
            if !l.slots.is_empty() {
                st.matched_layout_on_video = true;
            }
        }
        cv.notify_all();
    }

    fn on_decoded_frame(
        &self,
        _epoch: Option<u32>,
        _layout: Option<FfiLayoutSnapshot>,
        _frame: FfiDecodedFrame,
    ) {
    }

    fn on_audio_pcmu(&self, _pcmu: Vec<u8>) {}
}

#[test]
fn ffi_client_streams_encoded_annexb_and_tracks_session_state() {
    let server = spawn_server(ServerConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        advertise_ip: None,
        atlas_w: 1024,
        atlas_h: 768,
        fps: 20,
        ..ServerConfig::default()
    })
    .expect("spawn_server");

    let shared = Arc::new((Mutex::new(CaptureState::default()), Condvar::new()));
    let handler = Box::new(TestHandler {
        inner: shared.clone(),
    });

    let cfg = FfiConnectConfig {
        server_addr: server.addr.to_string(),
        local_ip: Some("127.0.0.1".to_string()),
        auth_token: None,
        tls: None,
        video_output: FfiVideoOutputMode::EncodedAnnexB,
        audio_output: FfiAudioOutputMode::Disabled,
    };

    let client = WlcastClient::connect(cfg, handler).expect("connect WlcastClient");

    let (lock, cv) = &*shared;
    let deadline = Instant::now() + Duration::from_secs(10);

    // Wait for Connected, then send ClientHello.
    {
        let mut st = lock.lock().unwrap();
        while !st.connected {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for on_connected");
            st = cv.wait_timeout(st, rem).unwrap().0;
        }
    }

    client.send_client_hello(
        vec![FfiDisplayInfo {
            w: 1920,
            h: 1080,
            scale: 1.0,
        }],
        None,
    );
    client.request_keyframe();

    // Wait for WindowCreated + LayoutChanged + at least one EncodedVideo with matched layout.
    {
        let mut st = lock.lock().unwrap();
        while !(st.window_created
            && st.layout_changed
            && st.encoded_frames > 0
            && st.matched_layout_on_video)
        {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for FFI effects/video: connected={} win={} layout={} frames={} matched={}",
                st.connected,
                st.window_created,
                st.layout_changed,
                st.encoded_frames,
                st.matched_layout_on_video
            );
            st = cv.wait_timeout(st, rem).unwrap().0;
        }
        assert!(st.last_annexb_len > 0);
    }

    assert!(!client.windows().is_empty());
    assert!(client.active_layout().is_some());

    client.disconnect();
    server.stop();
}
