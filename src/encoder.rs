use std::collections::VecDeque;
use std::io::{BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, RateControlMode,
    UsageType,
};
use openh264::formats::YUVBuffer;
use openh264::OpenH264API;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderKind {
    Auto,
    Nvenc,
    OpenH264,
}

impl Default for EncoderKind {
    fn default() -> Self {
        Self::Auto
    }
}

pub struct EncodedFrame {
    pub epoch: u32,
    pub annex_b: Vec<u8>,
}

pub trait VideoEncoder: Send {
    fn name(&self) -> &'static str;
    fn encode_rgba(
        &mut self,
        rgba: &[u8],
        w: usize,
        h: usize,
        epoch: u32,
    ) -> Result<Vec<EncodedFrame>, String>;
    fn force_keyframe(&mut self);
}

pub fn create_encoder(
    kind: EncoderKind,
    w: usize,
    h: usize,
    fps: u32,
    bitrate_bps: u32,
) -> Result<Box<dyn VideoEncoder>, String> {
    match kind {
        EncoderKind::Nvenc => {
            #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
            match crate::nvenc_native::NvencNativeEncoder::new(w, h, fps, bitrate_bps) {
                Ok(enc) => {
                    tracing::info!("video encoder: nvenc-native (direct CUDA/NVENC hardware)");
                    return Ok(Box::new(enc));
                }
                Err(reason) => {
                    tracing::info!(
                        "nvenc-native unavailable ({reason}); falling back to ffmpeg h264_nvenc"
                    );
                }
            }
            Ok(Box::new(NvencEncoder::new(w, h, fps, bitrate_bps)?))
        }
        EncoderKind::OpenH264 => Ok(Box::new(OpenH264Encoder::new(w, h, fps, bitrate_bps)?)),
        EncoderKind::Auto => {
            #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
            match crate::nvenc_native::NvencNativeEncoder::new(w, h, fps, bitrate_bps) {
                Ok(enc) => {
                    tracing::info!("video encoder: nvenc-native (direct CUDA/NVENC hardware)");
                    return Ok(Box::new(enc));
                }
                Err(reason) => {
                    tracing::info!("nvenc-native unavailable ({reason}); trying ffmpeg h264_nvenc");
                }
            }
            match NvencEncoder::probe_and_new(w, h, fps, bitrate_bps) {
                Ok(enc) => {
                    tracing::info!("video encoder: h264_nvenc (ffmpeg GPU hardware)");
                    Ok(Box::new(enc))
                }
                Err(reason) => {
                    tracing::info!("NVENC unavailable ({reason}); falling back to OpenH264 (CPU)");
                    Ok(Box::new(OpenH264Encoder::new(w, h, fps, bitrate_bps)?))
                }
            }
        }
    }
}

pub struct OpenH264Encoder {
    encoder: Encoder,
    yuv: YUVBuffer,
    w: usize,
    h: usize,
}

impl OpenH264Encoder {
    pub fn new(w: usize, h: usize, fps: u32, bitrate_bps: u32) -> Result<Self, String> {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 4) as u16)
            .unwrap_or(2);
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            .usage_type(UsageType::ScreenContentRealTime)
            .complexity(Complexity::Medium)
            .intra_frame_period(IntraFramePeriod::from_num_frames(fps.max(1) * 3))
            .num_threads(threads)
            .skip_frames(false);

        let encoder = Encoder::with_api_config(OpenH264API::from_source(), config)
            .map_err(|e| format!("openh264 encoder init failed: {e}"))?;
        let yuv = YUVBuffer::new(w, h);
        Ok(Self { encoder, yuv, w, h })
    }
}

impl VideoEncoder for OpenH264Encoder {
    fn name(&self) -> &'static str {
        "openh264"
    }

    fn encode_rgba(
        &mut self,
        rgba: &[u8],
        w: usize,
        h: usize,
        epoch: u32,
    ) -> Result<Vec<EncodedFrame>, String> {
        if w != self.w || h != self.h {
            self.w = w;
            self.h = h;
            self.yuv = YUVBuffer::new(w, h);
        }
        let src = openh264::formats::RgbaSliceU8::new(rgba, (w, h));
        self.yuv.read_rgb(src);
        let bitstream = self
            .encoder
            .encode(&self.yuv)
            .map_err(|e| format!("openh264 encode failed: {e}"))?;
        let bytes = bitstream.to_vec();
        if bytes.is_empty() {
            Ok(Vec::new())
        } else {
            Ok(vec![EncodedFrame {
                epoch,
                annex_b: bytes,
            }])
        }
    }

    fn force_keyframe(&mut self) {
        self.encoder.force_intra_frame();
    }
}

/// Hardware H.264 encoder backed by `ffmpeg` `h264_nvenc` over FLV-framed pipes.
/// FLV tag framing gives exact per-AU boundaries with zero-copy AVCC->Annex-B
/// conversion and deterministic 1-to-1 epoch tracking.
pub struct NvencEncoder {
    w: usize,
    h: usize,
    fps: u32,
    bitrate_bps: u32,
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<Vec<u8>>,
    pending_epochs: VecDeque<u32>,
    frames_sent: u64,
    last_restart: Instant,
}

impl NvencEncoder {
    pub fn probe_and_new(w: usize, h: usize, fps: u32, bitrate_bps: u32) -> Result<Self, String> {
        // Quick 1-frame GPU probe to guarantee CUDA + libnvidia-encode work before committing.
        let status = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=256x256:r=30",
                "-frames:v",
                "1",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p1",
                "-tune",
                "ull",
                "-f",
                "null",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("ffmpeg not found: {e}"))?;

        if !status.status.success() {
            let err = String::from_utf8_lossy(&status.stderr);
            return Err(format!("h264_nvenc probe failed: {}", err.trim()));
        }

        Self::new(w, h, fps, bitrate_bps)
    }

    pub fn new(w: usize, h: usize, fps: u32, bitrate_bps: u32) -> Result<Self, String> {
        let (child, stdin, rx) = spawn_nvenc_ffmpeg(w, h, fps, bitrate_bps)?;
        Ok(Self {
            w,
            h,
            fps,
            bitrate_bps,
            child,
            stdin,
            rx,
            pending_epochs: VecDeque::new(),
            frames_sent: 0,
            last_restart: Instant::now(),
        })
    }

    fn restart(&mut self, w: usize, h: usize) -> Result<(), String> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let (child, stdin, rx) = spawn_nvenc_ffmpeg(w, h, self.fps, self.bitrate_bps)?;
        self.w = w;
        self.h = h;
        self.child = child;
        self.stdin = stdin;
        self.rx = rx;
        self.pending_epochs.clear();
        self.frames_sent = 0;
        self.last_restart = Instant::now();
        Ok(())
    }
}

impl Drop for NvencEncoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl VideoEncoder for NvencEncoder {
    fn name(&self) -> &'static str {
        "h264_nvenc"
    }

    fn encode_rgba(
        &mut self,
        rgba: &[u8],
        w: usize,
        h: usize,
        epoch: u32,
    ) -> Result<Vec<EncodedFrame>, String> {
        if w != self.w || h != self.h {
            self.restart(w, h)?;
        }

        if let Err(e) = self.stdin.write_all(rgba).and_then(|_| self.stdin.flush()) {
            tracing::warn!("nvenc stdin write failed ({e}), restarting ffmpeg");
            self.restart(w, h)?;
            self.stdin
                .write_all(rgba)
                .and_then(|_| self.stdin.flush())
                .map_err(|e| format!("nvenc stdin write failed after restart: {e}"))?;
        }

        self.pending_epochs.push_back(epoch);
        self.frames_sent += 1;

        let mut out = Vec::new();
        // Wait briefly for ffmpeg/NVENC to finish the submitted frame on this
        // dedicated worker thread so dirty-only scheduling doesn't leave the
        // final frame of a UI burst sitting in `self.rx` until the 2s keepalive.
        // Allow extra time on the first frame after cold start / PLI restart
        // while ffmpeg initializes CUDA/NVENC (~150-350ms).
        let wait = if self.frames_sent == 1 {
            Duration::from_millis(500)
        } else {
            Duration::from_millis(50)
        };
        if let Ok(annex_b) = self.rx.recv_timeout(wait) {
            let ep = self.pending_epochs.pop_front().unwrap_or(epoch);
            out.push(EncodedFrame { epoch: ep, annex_b });
        }
        while let Ok(annex_b) = self.rx.try_recv() {
            let ep = self.pending_epochs.pop_front().unwrap_or(epoch);
            out.push(EncodedFrame { epoch: ep, annex_b });
        }
        // Keep queue bounded in case ffmpeg drops a frame.
        while self.pending_epochs.len() > 8 {
            self.pending_epochs.pop_front();
        }
        Ok(out)
    }

    fn force_keyframe(&mut self) {
        // Now that encoding runs on the dedicated `seam-encoder` worker thread
        // (off the UDP/STUN/RTCP loop), a rate-limited ffmpeg restart safely
        // produces a fresh IDR+SPS+PPS on PLI even during idle dirty-only periods
        // (where a 60-90 frame GOP would otherwise take 2-3 minutes at 0.5 fps).
        const PLI_RESTART_COOLDOWN: Duration = Duration::from_secs(4);
        if self.last_restart.elapsed() >= PLI_RESTART_COOLDOWN {
            tracing::info!("nvenc: PLI keyframe requested, restarting ffmpeg for immediate IDR");
            if let Err(e) = self.restart(self.w, self.h) {
                tracing::warn!("nvenc PLI restart failed: {e}");
            }
        }
    }
}

fn spawn_nvenc_ffmpeg(
    w: usize,
    h: usize,
    fps: u32,
    bitrate_bps: u32,
) -> Result<(Child, ChildStdin, Receiver<Vec<u8>>), String> {
    let size = format!("{w}x{h}");
    let fps_s = fps.max(1).to_string();
    let gop = (fps.max(1) * 3).max(60).to_string();
    let br = bitrate_bps.to_string();
    let bufsize = (bitrate_bps / 5).clamp(150_000, 220_000).to_string();

    let mut child = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-fflags",
            "nobuffer",
            "-flags",
            "low_delay",
            "-probesize",
            "32",
            "-analyzeduration",
            "0",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-s",
            &size,
            "-r",
            &fps_s,
            "-i",
            "pipe:0",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "h264_nvenc",
            "-profile:v",
            "baseline",
            "-preset",
            "p1",
            "-tune",
            "ull",
            "-zerolatency",
            "1",
            "-rc-lookahead",
            "0",
            "-delay",
            "0",
            "-bf",
            "0",
            "-rc",
            "vbr",
            "-g",
            &gop,
            "-b:v",
            &br,
            "-maxrate",
            &br,
            "-bufsize",
            &bufsize,
            "-muxdelay",
            "0",
            "-muxpreload",
            "0",
            "-fflags",
            "nobuffer+flush_packets",
            "-flush_packets",
            "1",
            "-f",
            "flv",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn ffmpeg h264_nvenc: {e}"))?;

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "ffmpeg stdin unavailable".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ffmpeg stdout unavailable".to_string())?;

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::Builder::new()
        .name("seam-nvenc-flv-reader".into())
        .spawn(move || {
            flv_reader_loop(BufReader::new(stdout), tx);
        })
        .map_err(|e| format!("failed to spawn nvenc reader thread: {e}"))?;

    Ok((child, stdin, rx))
}

fn flv_reader_loop<R: Read>(mut reader: R, tx: mpsc::Sender<Vec<u8>>) {
    // 9-byte FLV header + 4-byte PreviousTagSize0
    let mut hdr = [0u8; 13];
    if reader.read_exact(&mut hdr).is_err() || &hdr[0..3] != b"FLV" {
        return;
    }

    let mut sps_pps_annex_b: Vec<u8> = Vec::new();
    let mut nalu_len_size: usize = 4;
    let mut tag_hdr = [0u8; 11];
    let mut prev_size = [0u8; 4];

    loop {
        if reader.read_exact(&mut tag_hdr).is_err() {
            break;
        }
        let tag_type = tag_hdr[0];
        let data_size =
            ((tag_hdr[1] as usize) << 16) | ((tag_hdr[2] as usize) << 8) | (tag_hdr[3] as usize);
        let mut payload = vec![0u8; data_size];
        if reader.read_exact(&mut payload).is_err() {
            break;
        }
        if reader.read_exact(&mut prev_size).is_err() {
            break;
        }

        // Video tag (9), AVC codec (7)
        if tag_type != 9 || payload.len() < 5 || (payload[0] & 0x0F) != 7 {
            continue;
        }
        let frame_type = payload[0] >> 4;
        let avc_packet_type = payload[1];
        let body = &payload[5..];

        if avc_packet_type == 0 {
            if let Some((len_sz, sps_pps)) = parse_avcc_config(body) {
                nalu_len_size = len_sz;
                sps_pps_annex_b = sps_pps;
            }
        } else if avc_packet_type == 1 {
            let is_keyframe = frame_type == 1;
            let annex_b = avcc_to_annex_b(
                body,
                nalu_len_size,
                if is_keyframe { &sps_pps_annex_b } else { &[] },
            );
            if !annex_b.is_empty() && tx.send(annex_b).is_err() {
                break;
            }
        }
    }
}

/// Parses an ISO/IEC 14496-15 AVCDecoderConfigurationRecord into
/// `(nalu_length_size, annex_b_sps_pps_bytes)`.
pub fn parse_avcc_config(rec: &[u8]) -> Option<(usize, Vec<u8>)> {
    if rec.len() < 7 {
        return None;
    }
    let nalu_len_size = ((rec[4] & 0x03) as usize) + 1;
    let num_sps = (rec[5] & 0x1F) as usize;
    let mut off = 6usize;
    let mut out = Vec::new();

    for _ in 0..num_sps {
        if off + 2 > rec.len() {
            return None;
        }
        let len = u16::from_be_bytes([rec[off], rec[off + 1]]) as usize;
        off += 2;
        if off + len > rec.len() {
            return None;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&rec[off..off + len]);
        off += len;
    }

    if off >= rec.len() {
        return Some((nalu_len_size, out));
    }
    let num_pps = rec[off] as usize;
    off += 1;
    for _ in 0..num_pps {
        if off + 2 > rec.len() {
            return None;
        }
        let len = u16::from_be_bytes([rec[off], rec[off + 1]]) as usize;
        off += 2;
        if off + len > rec.len() {
            return None;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&rec[off..off + len]);
        off += len;
    }

    Some((nalu_len_size, out))
}

/// Converts length-prefixed AVCC NALUs into Annex-B (`00 00 00 01`), prepending
/// `sps_pps_prefix` when non-empty and the AU does not already contain an SPS.
pub fn avcc_to_annex_b(body: &[u8], nalu_len_size: usize, sps_pps_prefix: &[u8]) -> Vec<u8> {
    if nalu_len_size == 0 || nalu_len_size > 4 {
        return Vec::new();
    }
    let mut has_sps = false;
    let mut nalus: Vec<&[u8]> = Vec::new();
    let mut off = 0usize;
    while off + nalu_len_size <= body.len() {
        let mut len = 0usize;
        for b in &body[off..off + nalu_len_size] {
            len = (len << 8) | (*b as usize);
        }
        off += nalu_len_size;
        if len == 0 || off + len > body.len() {
            break;
        }
        let nalu = &body[off..off + len];
        if (nalu[0] & 0x1F) == 7 {
            has_sps = true;
        }
        nalus.push(nalu);
        off += len;
    }

    let mut out = Vec::with_capacity(body.len() + sps_pps_prefix.len() + nalus.len() * 4);
    if !sps_pps_prefix.is_empty() && !has_sps {
        out.extend_from_slice(sps_pps_prefix);
    }
    for nalu in nalus {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nalu);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avcc_config_and_nalu_conversion() {
        // Minimal AVCDecoderConfigurationRecord: 1 SPS (3 bytes), 1 PPS (2 bytes), len_size=4
        let cfg = [
            1, 0x42, 0x00, 0x1E, 0xFF, 0xE1, 0x00, 0x03, 0x67, 0x42, 0x00, 0x01, 0x00, 0x02, 0x68,
            0xCE,
        ];
        let (len_sz, sps_pps) = parse_avcc_config(&cfg).unwrap();
        assert_eq!(len_sz, 4);
        assert_eq!(
            sps_pps,
            vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0, 0, 0, 1, 0x68, 0xCE]
        );

        // Single IDR NALU (type 5)
        let avcc = [0, 0, 0, 3, 0x65, 0x88, 0x84];
        let annex = avcc_to_annex_b(&avcc, len_sz, &sps_pps);
        assert_eq!(
            annex,
            vec![
                0, 0, 0, 1, 0x67, 0x42, 0x00, 0, 0, 0, 1, 0x68, 0xCE, 0, 0, 0, 1, 0x65, 0x88, 0x84
            ]
        );
    }
}
