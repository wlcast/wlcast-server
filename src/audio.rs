use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;

/// Captures PulseAudio/PipeWire monitor audio as 8 kHz mono G.711 μ-law (PCMU)
/// 20 ms frames (160 bytes each), ready to write directly to a str0m WebRTC `MediaKind::Audio` track.
/// Prefers lightweight native `parec` and falls back to `ffmpeg` if `parec` is unavailable.
pub fn spawn_pulse_pcmu_capture() -> Option<Receiver<Vec<u8>>> {
    let source = std::env::var("SEAM_AUDIO_SOURCE").ok()?;
    let source = source.trim().to_string();
    if source.is_empty() {
        return None;
    }

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let _ = thread::Builder::new()
        .name("seam-audio-cap".into())
        .spawn(move || {
            tracing::info!("starting PulseAudio PCMU capture from source '{source}'");
            let parec_attempt = Command::new("parec")
                .args([
                    "--format=ulaw",
                    "--rate=8000",
                    "--channels=1",
                    "--raw",
                    "--latency-msec=20",
                    "--device",
                    &source,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn();

            let mut child = match parec_attempt {
                Ok(c) => {
                    tracing::info!("audio capture backend: parec (native ulaw 8kHz mono)");
                    c
                }
                Err(parec_err) => {
                    tracing::debug!("parec unavailable ({parec_err}), falling back to ffmpeg");
                    match Command::new("ffmpeg")
                        .args([
                            "-hide_banner",
                            "-loglevel",
                            "error",
                            "-f",
                            "pulse",
                            "-i",
                            &source,
                            "-ac",
                            "1",
                            "-ar",
                            "8000",
                            "-c:a",
                            "pcm_mulaw",
                            "-f",
                            "mulaw",
                            "pipe:1",
                        ])
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .spawn()
                    {
                        Ok(c) => {
                            tracing::info!("audio capture backend: ffmpeg (pulse -> ulaw)");
                            c
                        }
                        Err(e) => {
                            tracing::warn!(
                                "failed to spawn audio capture (parec: {parec_err}; ffmpeg: {e})"
                            );
                            return;
                        }
                    }
                }
            };

            let Some(mut stdout) = child.stdout.take() else {
                let _ = child.kill();
                return;
            };

            let mut frame = [0u8; 160]; // 20ms @ 8000Hz mono PCMU
            loop {
                match stdout.read_exact(&mut frame) {
                    Ok(()) => {
                        if tx.send(frame.to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::info!("audio capture stream ended: {e}");
                        break;
                    }
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        });

    Some(rx)
}

/// Receives 8 kHz mono G.711 μ-law (PCMU) microphone frames from the client and
/// feeds them into either:
/// - `SEAM_MIC_PIPE`: a FIFO path backed by PulseAudio `module-pipe-source`
///   (e.g. `pactl load-module module-pipe-source source_name=seam_mic file=/tmp/seam-mic.fifo format=ulaw rate=8000 channels=1`), or
/// - `SEAM_MIC_SINK`: a PulseAudio virtual sink name played into via `pacat`
///   (`pacat --playback --format=ulaw --rate=8000 --channels=1 --raw --latency-msec=20 --device <sink>`).
///
/// Uses a bounded channel so a slow/disconnected audio consumer drops old frames
/// instead of blocking the WebRTC session loop.
pub fn spawn_pulse_pcmu_mic_sink() -> Option<SyncSender<Vec<u8>>> {
    let pipe_path = std::env::var("SEAM_MIC_PIPE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let sink_name = std::env::var("SEAM_MIC_SINK")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if pipe_path.is_none() && sink_name.is_none() {
        return None;
    }

    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(16);
    let _ = thread::Builder::new()
        .name("seam-mic-sink".into())
        .spawn(move || {
            if let Some(path) = pipe_path {
                tracing::info!("opening PulseAudio mic FIFO sink at '{path}' (8kHz mono ulaw)");
                match OpenOptions::new().write(true).open(&path) {
                    Ok(mut file) => {
                        while let Ok(frame) = rx.recv() {
                            if let Err(e) = file.write_all(&frame) {
                                tracing::warn!("mic FIFO write ended: {e}");
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("failed to open SEAM_MIC_PIPE '{path}': {e}");
                    }
                }
                return;
            }

            if let Some(sink) = sink_name {
                tracing::info!("starting PulseAudio mic sink via pacat -> '{sink}' (8kHz mono ulaw)");
                let mut child = match Command::new("pacat")
                    .args([
                        "--playback",
                        "--format=ulaw",
                        "--rate=8000",
                        "--channels=1",
                        "--raw",
                        "--latency-msec=20",
                        "--device",
                        &sink,
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::warn!("failed to spawn pacat for SEAM_MIC_SINK '{sink}': {e}");
                        return;
                    }
                };
                let Some(mut stdin) = child.stdin.take() else {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                };
                while let Ok(frame) = rx.recv() {
                    if let Err(e) = stdin.write_all(&frame) {
                        tracing::warn!("pacat mic sink write ended: {e}");
                        break;
                    }
                }
                drop(stdin);
                let _ = child.kill();
                let _ = child.wait();
            }
        });

    Some(tx)
}
