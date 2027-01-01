use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use wlcast_proto::{
    build_epoch_sei_nalu, decode_c2s, encode_s2c, C2S, ChromaFormat, DC_BULK, DC_CTRL, DC_INPUT,
    DC_POINTER, S2C, VideoCodec,
};
use wlcast_transport::{ServerTransport, ServerTransportEvent};
use str0m::channel::ChannelId;
use str0m::media::{MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, Rtc};

use crate::apps::{launch_desktop_app, scan_desktop_apps, DesktopApp};
use crate::audio::{spawn_pulse_pcmu_capture, spawn_pulse_pcmu_mic_sink};
use crate::encoder::{create_encoder, EncodedFrame};
use crate::scene::DemoScene;
use crate::source::WindowSource;
use crate::url_router::{open_url_in_remote_browser, UrlForwardHub};
use crate::wayland_source::{WaylandCompositorHandle, WaylandWindowSource};
use crate::x11_source::X11CompositeSource;
use crate::{session_env_overrides, CaptureMode, ServerConfig};

struct SessionUrlGuard {
    hub: Arc<UrlForwardHub>,
    session_id: u64,
}

impl Drop for SessionUrlGuard {
    fn drop(&mut self) {
        self.hub.unregister_session(self.session_id);
    }
}

struct EncodeJob {
    rgba: Vec<u8>,
    width: usize,
    height: usize,
    epoch: u32,
    force_keyframe: bool,
}

struct AsyncEncoder {
    slot: Arc<(Mutex<Option<EncodeJob>>, Condvar)>,
    stop: Arc<AtomicBool>,
    rx: mpsc::Receiver<Vec<EncodedFrame>>,
    _worker: std::thread::JoinHandle<()>,
}

impl AsyncEncoder {
    fn spawn(mut encoder: Box<dyn crate::encoder::VideoEncoder>) -> Result<Self, String> {
        let slot: Arc<(Mutex<Option<EncodeJob>>, Condvar)> =
            Arc::new((Mutex::new(None), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<Vec<EncodedFrame>>();

        let slot_w = slot.clone();
        let stop_w = stop.clone();
        let worker = std::thread::Builder::new()
            .name("seam-encoder".into())
            .spawn(move || {
                loop {
                    let job = {
                        let (lock, cvar) = &*slot_w;
                        let mut guard = lock.lock().unwrap();
                        while guard.is_none() && !stop_w.load(Ordering::Relaxed) {
                            guard = cvar.wait(guard).unwrap();
                        }
                        if stop_w.load(Ordering::Relaxed) {
                            return;
                        }
                        guard.take()
                    };
                    if let Some(job) = job {
                        if job.force_keyframe {
                            encoder.force_keyframe();
                        }
                        match encoder.encode_rgba(&job.rgba, job.width, job.height, job.epoch) {
                            Ok(frames) if !frames.is_empty() => {
                                if tx.send(frames).is_err() {
                                    return;
                                }
                            }
                            Ok(_) => {}
                            Err(e) => tracing::warn!("encode error: {e}"),
                        }
                    }
                }
            })
            .map_err(|e| format!("spawn seam-encoder thread failed: {e}"))?;

        Ok(Self {
            slot,
            stop,
            rx,
            _worker: worker,
        })
    }

    fn submit(&self, rgba: &[u8], width: usize, height: usize, epoch: u32, force_keyframe: bool) {
        let (lock, cvar) = &*self.slot;
        let mut guard = lock.lock().unwrap();
        let keep_kf = force_keyframe || guard.as_ref().is_some_and(|j| j.force_keyframe);
        let mut buf = guard.take().map(|j| j.rgba).unwrap_or_default();
        buf.clear();
        buf.extend_from_slice(rgba);
        *guard = Some(EncodeJob {
            rgba: buf,
            width,
            height,
            epoch,
            force_keyframe: keep_kf,
        });
        cvar.notify_one();
    }
}

impl Drop for AsyncEncoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let (lock, cvar) = &*self.slot;
        let _guard = lock.lock().unwrap();
        cvar.notify_one();
    }
}

/// [`ServerTransport`] implementation backed by `str0m` WebRTC + UDP socket.
pub struct WebRtcServerTransport {
    rtc: Rtc,
    socket: UdpSocket,
    local_addr: SocketAddr,
    buf: Vec<u8>,
    video_mid: Option<Mid>,
    audio_mid: Option<Mid>,
    ctrl_ch: Option<ChannelId>,
    input_ch: Option<ChannelId>,
    pointer_ch: Option<ChannelId>,
    bulk_ch: Option<ChannelId>,
    session_start: Instant,
    audio_pts: u64,
}

impl WebRtcServerTransport {
    pub fn new(rtc: Rtc, socket: UdpSocket) -> Self {
        let local_addr = socket.local_addr().unwrap();
        Self {
            rtc,
            socket,
            local_addr,
            buf: vec![0u8; 65536],
            video_mid: None,
            audio_mid: None,
            ctrl_ch: None,
            input_ch: None,
            pointer_ch: None,
            bulk_ch: None,
            session_start: Instant::now(),
            audio_pts: 0,
        }
    }

    fn drain_rtc(&mut self, events: &mut Vec<ServerTransportEvent>) -> Result<Instant, ()> {
        loop {
            match self.rtc.poll_output() {
                Ok(Output::Timeout(t)) => return Ok(t),
                Ok(Output::Transmit(tx)) => {
                    let _ = self.socket.send_to(&tx.contents, tx.destination);
                }
                Ok(Output::Event(ev)) => match ev {
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        tracing::info!("peer disconnected");
                        events.push(ServerTransportEvent::Disconnected);
                        return Err(());
                    }
                    Event::MediaAdded(m) if m.kind == MediaKind::Video => {
                        tracing::info!("video media added: {:?}", m.mid);
                        self.video_mid = Some(m.mid);
                    }
                    Event::MediaAdded(m) if m.kind == MediaKind::Audio => {
                        tracing::info!("audio media added: {:?}", m.mid);
                        self.audio_mid = Some(m.mid);
                    }
                    Event::MediaData(data) if Some(data.mid) == self.audio_mid => {
                        if !data.data.is_empty() {
                            events.push(ServerTransportEvent::MicPcmu(data.data.to_vec()));
                        }
                    }
                    Event::KeyframeRequest(_) => {
                        events.push(ServerTransportEvent::RequestKeyframe);
                    }
                    Event::EgressBitrateEstimate(bwe) => {
                        events.push(ServerTransportEvent::BitrateEstimate(format!("{bwe:?}")));
                    }
                    Event::ChannelOpen(cid, label) => {
                        tracing::info!("datachannel open: {label} ({cid:?})");
                        match label.as_str() {
                            DC_CTRL => self.ctrl_ch = Some(cid),
                            DC_INPUT => self.input_ch = Some(cid),
                            DC_POINTER => self.pointer_ch = Some(cid),
                            DC_BULK => self.bulk_ch = Some(cid),
                            _ => {}
                        }
                    }
                    Event::ChannelData(cd) => {
                        if Some(cd.id) == self.input_ch
                            || Some(cd.id) == self.pointer_ch
                            || Some(cd.id) == self.ctrl_ch
                            || Some(cd.id) == self.bulk_ch
                        {
                            if let Ok(msg) = decode_c2s(&cd.data) {
                                events.push(ServerTransportEvent::Control(msg));
                            }
                        }
                    }
                    _ => {}
                },
                Err(e) => {
                    tracing::error!("rtc poll_output error: {e}");
                    events.push(ServerTransportEvent::Disconnected);
                    return Err(());
                }
            }
        }
    }
}

impl ServerTransport for WebRtcServerTransport {
    fn is_control_ready(&self) -> bool {
        self.ctrl_ch.is_some()
    }

    fn is_video_ready(&self) -> bool {
        self.video_mid.is_some()
    }

    fn is_audio_ready(&self) -> bool {
        self.audio_mid.is_some()
    }

    fn send_control(&mut self, msg: &S2C, bulk: bool) {
        let target = if bulk {
            self.bulk_ch.or(self.ctrl_ch)
        } else {
            self.ctrl_ch
        };
        if let Some(cid) = target {
            if let Ok(bytes) = encode_s2c(msg) {
                if let Some(mut ch) = self.rtc.channel(cid) {
                    let _ = ch.write(true, &bytes);
                }
            }
        }
    }

    fn send_video_au(&mut self, annexb_with_sei: Vec<u8>) -> Result<(), String> {
        let Some(mid) = self.video_mid else {
            return Err("video mid not ready".to_string());
        };
        let emit_now = Instant::now();
        if let Some(writer) = self.rtc.writer(mid) {
            let pt = writer
                .payload_params()
                .find(|p| p.spec().codec == str0m::format::Codec::H264)
                .map(|p| p.pt());
            if let Some(pt) = pt {
                let pts_90k = (emit_now
                    .saturating_duration_since(self.session_start)
                    .as_secs_f64()
                    * 90_000.0) as u64;
                let time = MediaTime::new(pts_90k, str0m::media::Frequency::NINETY_KHZ);
                writer
                    .write(pt, emit_now, time, annexb_with_sei)
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    fn send_audio_pcmu(&mut self, pcmu: Vec<u8>) {
        let Some(mid) = self.audio_mid else {
            return;
        };
        let now = Instant::now();
        if let Some(writer) = self.rtc.writer(mid) {
            let pt = writer
                .payload_params()
                .find(|p| p.spec().codec == str0m::format::Codec::PCMU)
                .map(|p| p.pt());
            if let Some(pt) = pt {
                let time = MediaTime::new(self.audio_pts, str0m::media::Frequency::EIGHT_KHZ);
                self.audio_pts = self.audio_pts.saturating_add(pcmu.len() as u64);
                let _ = writer.write(pt, now, time, pcmu);
            }
        }
    }

    fn poll_events(&mut self, max_wait: Duration) -> Vec<ServerTransportEvent> {
        let mut events = Vec::new();

        // 1. Drain any queued inbound UDP packets non-blockingly first.
        // Drain str0m/dimpl after each inbound packet because dimpl's DTLS RX
        // queue has a small fixed capacity (30 records); batching 64 packets
        // before draining overflows the queue and tears down the session.
        let _ = self.socket.set_nonblocking(true);
        for _ in 0..64 {
            match self.socket.recv_from(&mut self.buf) {
                Ok((n, source)) => {
                    if let Ok(contents) = (&self.buf[..n]).try_into() {
                        let input = Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source,
                                destination: self.local_addr,
                                contents,
                            },
                        );
                        if let Err(e) = self.rtc.handle_input(input) {
                            let _ = self.socket.set_nonblocking(false);
                            tracing::error!("rtc receive error: {e}");
                            events.push(ServerTransportEvent::Disconnected);
                            return events;
                        }
                        if self.drain_rtc(&mut events).is_err() {
                            let _ = self.socket.set_nonblocking(false);
                            return events;
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    let _ = self.socket.set_nonblocking(false);
                    tracing::error!("udp recv error: {e}");
                    events.push(ServerTransportEvent::Disconnected);
                    return events;
                }
            }
        }
        let _ = self.socket.set_nonblocking(false);

        let Ok(rtc_timeout) = self.drain_rtc(&mut events) else {
            return events;
        };
        if !events.is_empty() {
            return events;
        }

        let rtc_wait = rtc_timeout.saturating_duration_since(Instant::now());
        let wait = rtc_wait.min(max_wait);
        if wait.is_zero() {
            if let Err(e) = self.rtc.handle_input(Input::Timeout(Instant::now())) {
                tracing::error!("rtc timeout error: {e}");
                events.push(ServerTransportEvent::Disconnected);
                return events;
            }
            let _ = self.drain_rtc(&mut events);
            return events;
        }

        let _ = self
            .socket
            .set_read_timeout(Some(wait.min(Duration::from_millis(8))));
        match self.socket.recv_from(&mut self.buf) {
            Ok((n, source)) => {
                if let Ok(contents) = (&self.buf[..n]).try_into() {
                    let input = Input::Receive(
                        Instant::now(),
                        Receive {
                            proto: Protocol::Udp,
                            source,
                            destination: self.local_addr,
                            contents,
                        },
                    );
                    if let Err(e) = self.rtc.handle_input(input) {
                        tracing::error!("rtc receive error: {e}");
                        events.push(ServerTransportEvent::Disconnected);
                        return events;
                    }
                    let _ = self.drain_rtc(&mut events);
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                if let Err(e) = self.rtc.handle_input(Input::Timeout(Instant::now())) {
                    tracing::error!("rtc timeout error: {e}");
                    events.push(ServerTransportEvent::Disconnected);
                    return events;
                }
                let _ = self.drain_rtc(&mut events);
            }
            Err(e) => {
                tracing::error!("udp recv error: {e}");
                events.push(ServerTransportEvent::Disconnected);
            }
        }
        events
    }
}

pub fn run_session(
    rtc: Rtc,
    socket: UdpSocket,
    config: ServerConfig,
    wayland: Option<WaylandCompositorHandle>,
    url_hub: Arc<UrlForwardHub>,
) {
    run_session_with_transport(
        WebRtcServerTransport::new(rtc, socket),
        config,
        wayland,
        url_hub,
    );
}

/// Transport-agnostic server session loop shared by WebRTC (`str0m`) and `iroh` QUIC backends.
pub fn run_session_with_transport<T: ServerTransport>(
    mut transport: T,
    config: ServerConfig,
    wayland: Option<WaylandCompositorHandle>,
    url_hub: Arc<UrlForwardHub>,
) {
    let (url_session_id, url_rx) = url_hub.register_session();
    let _url_guard = SessionUrlGuard {
        hub: url_hub.clone(),
        session_id: url_session_id,
    };
    let env_overrides = session_env_overrides(
        &config.mode,
        url_hub.socket_path(),
        wayland.as_ref().and_then(|h| h.socket_name()),
    );
    let mut cached_apps: Vec<DesktopApp> = if matches!(config.mode, CaptureMode::Demo) {
        Vec::new()
    } else {
        scan_desktop_apps()
    };
    let encoder = match create_encoder(
        config.encoder,
        config.atlas_w as usize,
        config.atlas_h as usize,
        config.fps,
        config.bitrate_bps,
    ) {
        Ok(e) => {
            tracing::info!("session encoder active: {} (async dirty-only)", e.name());
            e
        }
        Err(err) => {
            tracing::error!("encoder init failed: {err}");
            return;
        }
    };
    let async_enc = match AsyncEncoder::spawn(encoder) {
        Ok(a) => a,
        Err(err) => {
            tracing::error!("{err}");
            return;
        }
    };

    let mut source: Box<dyn WindowSource> = match &config.mode {
        CaptureMode::Demo => Box::new(DemoScene::new(config.atlas_w, config.atlas_h)),
        CaptureMode::X11 { display } => {
            match X11CompositeSource::connect(
                display.as_deref(),
                config.atlas_w,
                config.atlas_h,
                config.x11_scale,
            ) {
                Ok(src) => Box::new(src),
                Err(err) => {
                    tracing::error!("X11 capture backend init failed: {err}");
                    return;
                }
            }
        }
        CaptureMode::Wayland { .. } => {
            let Some(handle) = wayland else {
                tracing::error!("Wayland capture backend missing compositor handle");
                return;
            };
            match WaylandWindowSource::attach(handle, config.atlas_w, config.atlas_h) {
                Ok(src) => Box::new(src),
                Err(err) => {
                    tracing::error!("Wayland capture backend init failed: {err}");
                    return;
                }
            }
        }
    };
    let audio_rx = spawn_pulse_pcmu_capture();
    let mic_tx = spawn_pulse_pcmu_mic_sink();
    let mut mic_frames_rx: u64 = 0;
    let mut sent_initial = false;

    let frame_interval = Duration::from_secs_f64(1.0 / config.fps.max(1) as f64);
    let keepalive_interval = Duration::from_secs(2);
    let mut next_frame_at = Instant::now() + frame_interval;
    let mut last_encode_submit = Instant::now() - keepalive_interval;
    let mut last_encoded_epoch: u32 = u32::MAX;
    let mut pending_keyframe = false;
    let mut last_stats_at = Instant::now();
    let mut stat_frames: u64 = 0;
    let mut stat_skipped: u64 = 0;
    let mut stat_write_err: u64 = 0;
    let mut stat_pli_rx: u64 = 0;
    let mut stat_max_au: usize = 0;
    let mut last_bwe: Option<String> = None;

    loop {
        if !sent_initial && transport.is_control_ready() {
            transport.send_control(
                &S2C::ServerHello {
                    session_id: 1,
                    video_codec: VideoCodec::H264,
                    chroma: ChromaFormat::Yuv420,
                    supports_audio: audio_rx.is_some(),
                },
                false,
            );
            for m in source.initial_messages() {
                transport.send_control(&m, false);
            }
            if !cached_apps.is_empty() {
                transport.send_control(
                    &S2C::AppList {
                        apps: cached_apps.iter().map(|a| a.entry.clone()).collect(),
                    },
                    false,
                );
            }
            pending_keyframe = true;
            sent_initial = true;
        }

        let now = Instant::now();

        if transport.is_audio_ready() {
            if let Some(rx) = audio_rx.as_ref() {
                while let Ok(pkt) = rx.try_recv() {
                    transport.send_audio_pcmu(pkt);
                }
            }
        }

        if transport.is_video_ready() {
            while let Ok(frames) = async_enc.rx.try_recv() {
                for frame in frames {
                    if frame.annex_b.is_empty() {
                        continue;
                    }
                    let sei = build_epoch_sei_nalu(frame.epoch);
                    let mut au = Vec::with_capacity(sei.len() + frame.annex_b.len());
                    au.extend_from_slice(&sei);
                    au.extend_from_slice(&frame.annex_b);
                    let au_len = au.len();
                    stat_max_au = stat_max_au.max(au_len);
                    if let Err(e) = transport.send_video_au(au) {
                        stat_write_err += 1;
                        tracing::debug!("video write skipped: {e}");
                    } else {
                        stat_frames += 1;
                    }
                }
            }
        }

        if transport.is_control_ready() {
            while let Ok(url) = url_rx.try_recv() {
                transport.send_control(&S2C::OpenUrl { url }, false);
            }
        }

        if sent_initial && (pending_keyframe || now >= next_frame_at) {
            let (events, snap) = source.step_frame();
            for ev in events {
                let is_bulk = matches!(&ev, S2C::ClipboardUpdate { .. } | S2C::BulkChunk { .. });
                transport.send_control(&ev, is_bulk);
            }
            if transport.is_video_ready() {
                let dirty = source.take_dirty();
                let epoch_changed = snap.epoch != last_encoded_epoch;
                let keepalive =
                    now.saturating_duration_since(last_encode_submit) >= keepalive_interval;
                if pending_keyframe || dirty || epoch_changed || keepalive {
                    let (aw, ah) = source.atlas_dims();
                    async_enc.submit(source.atlas_rgba(), aw, ah, snap.epoch, pending_keyframe);
                    pending_keyframe = false;
                    last_encoded_epoch = snap.epoch;
                    last_encode_submit = now;
                } else {
                    stat_skipped += 1;
                }
            }
            next_frame_at = Instant::now() + frame_interval;
            if now.saturating_duration_since(last_stats_at) >= Duration::from_secs(5) {
                tracing::info!(
                    "video stats (5s): frames={} skipped={} max_au={}B write_err={} pli_rx={} bwe={:?}",
                    stat_frames,
                    stat_skipped,
                    stat_max_au,
                    stat_write_err,
                    stat_pli_rx,
                    last_bwe
                );
                stat_frames = 0;
                stat_skipped = 0;
                stat_write_err = 0;
                stat_pli_rx = 0;
                stat_max_au = 0;
                last_stats_at = now;
            }
        }

        let max_wait = if sent_initial {
            next_frame_at
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(8))
        } else {
            Duration::from_millis(8)
        };
        for ev in transport.poll_events(max_wait) {
            match ev {
                ServerTransportEvent::Disconnected => return,
                ServerTransportEvent::RequestKeyframe => {
                    stat_pli_rx += 1;
                    pending_keyframe = true;
                }
                ServerTransportEvent::BitrateEstimate(bwe) => {
                    last_bwe = Some(bwe);
                }
                ServerTransportEvent::MicPcmu(data) => {
                    if !data.is_empty() {
                        mic_frames_rx += 1;
                        if mic_frames_rx == 1 || mic_frames_rx % 250 == 0 {
                            tracing::info!(
                                "mic PCMU frames received: {} (last={}B, sink={})",
                                mic_frames_rx,
                                data.len(),
                                mic_tx.is_some()
                            );
                        }
                        if let Some(ref tx) = mic_tx {
                            let _ = tx.try_send(data);
                        }
                    }
                }
                ServerTransportEvent::Control(msg) => match msg {
                    C2S::Ping { seq } => {
                        transport.send_control(&S2C::Pong { seq }, false);
                    }
                    C2S::RequestAppList => {
                        if !matches!(config.mode, CaptureMode::Demo) {
                            cached_apps = scan_desktop_apps();
                        }
                        transport.send_control(
                            &S2C::AppList {
                                apps: cached_apps.iter().map(|a| a.entry.clone()).collect(),
                            },
                            false,
                        );
                    }
                    C2S::LaunchApp { id } => {
                        if let Some(app) = cached_apps.iter().find(|a| a.entry.id == id) {
                            let env_refs: Vec<(&str, String)> = env_overrides
                                .iter()
                                .map(|(k, v)| (k.as_str(), v.clone()))
                                .collect();
                            match launch_desktop_app(app, &env_refs) {
                                Ok(()) => tracing::info!(
                                    "launched remote desktop app '{}' ({})",
                                    app.entry.name,
                                    app.entry.id
                                ),
                                Err(e) => tracing::warn!("{e}"),
                            }
                        } else {
                            tracing::warn!(
                                "ignoring C2S::LaunchApp for unknown desktop id '{id}'"
                            );
                        }
                    }
                    C2S::SetUrlForwarding { enabled } => {
                        tracing::info!("client set local URL forwarding enabled={enabled}");
                        url_hub.set_client_enabled(enabled);
                    }
                    C2S::OpenUrlRemote { url } => {
                        let env_refs: Vec<(&str, String)> = env_overrides
                            .iter()
                            .map(|(k, v)| (k.as_str(), v.clone()))
                            .collect();
                        if let Err(e) = open_url_in_remote_browser(
                            &url,
                            url_hub.config().remote_browser.as_deref(),
                            &env_refs,
                        ) {
                            tracing::warn!("{e}");
                        }
                    }
                    other => {
                        let evs = source.handle_input(other);
                        for e in evs {
                            let is_bulk =
                                matches!(&e, S2C::ClipboardUpdate { .. } | S2C::BulkChunk { .. });
                            transport.send_control(&e, is_bulk);
                        }
                    }
                },
            }
        }
    }
}
