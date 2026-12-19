//! Full-lifecycle asynchronous session recorder (`--debug` / Web Panel toggle).
//!
//! Captures the complete synchronized multimodal session without blocking live WebRTC,
//! audio capture, or Win32 command execution threads:
//! - `manifest.json`: Session config, geometry, timestamps, and final summary stats
//! - `events.jsonl`: Chronological trace of lifecycle, signaling (redacted), raw DataChannel S2C/C2S JSON, executed commands, audio sync, and RTT stats
//! - `video.h264`: Exact Annex-B H.264 bitstream pushed to WebRTC (zero re-encoding overhead)
//! - `video_frames.jsonl`: Per-frame timestamp & byte-offset index aligned to `events.jsonl`
//! - `audio.wav`: 48 kHz mono 16-bit PCM WAV synchronized to the session timeline

use crate::core::logx;
use crate::input::now_ntp_ms;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const AUDIO_SAMPLE_RATE: u32 = 48_000;
const AUDIO_CHANNELS: u16 = 1;
const AUDIO_BITS_PER_SAMPLE: u16 = 16;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionMeta {
    pub prompt: String,
    pub model: String,
    pub reasoning: String,
    pub fps: u32,
    pub frame_width: i32,
    pub frame_height: i32,
    pub screen_origin_x: i32,
    pub screen_origin_y: i32,
    pub screen_width: i32,
    pub screen_height: i32,
    pub window_title: Option<String>,
    pub enable_mic: bool,
    pub account_label: Option<String>,
    pub session_id: Option<String>,
}

enum RecMsg {
    Event {
        t_ms: u64,
        ntp_ms: i64,
        video_frame_idx: u64,
        kind: &'static str,
        data: Value,
    },
    VideoAu {
        frame_idx: u64,
        t_ms: u64,
        ntp_ms: i64,
        hdr: Vec<u8>,
        body: Vec<u8>,
        width: i32,
        height: i32,
        is_idr: bool,
        pli_replay: bool,
    },
    AudioPcm {
        t_ms: u64,
        ntp_ms: i64,
        samples: Vec<i16>,
        muted: bool,
        rms: f32,
    },
    SetMeta {
        session_id: Option<String>,
        account_label: Option<String>,
    },
    Finalize(Value),
}

pub struct SessionRecorder {
    dir: PathBuf,
    started_instant: Instant,
    video_frame_counter: AtomicU64,
    tx: Mutex<Option<mpsc::Sender<RecMsg>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl SessionRecorder {
    pub fn start(base_dir: &Path, meta: SessionMeta) -> Result<Arc<Self>, String> {
        let started_unix_ms = now_unix_ms();
        let started_ntp_ms = now_ntp_ms();
        let stamp = format_utc_stamp(started_unix_ms / 1000);
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let dir = base_dir.join(format!("session_{}_{}", stamp, short_id));
        fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed creating debug session dir {}: {}", dir.display(), e))?;

        let events_file = File::create(dir.join("events.jsonl"))
            .map_err(|e| format!("Failed creating events.jsonl: {}", e))?;
        let video_file = File::create(dir.join("video.h264"))
            .map_err(|e| format!("Failed creating video.h264: {}", e))?;
        let vidx_file = File::create(dir.join("video_frames.jsonl"))
            .map_err(|e| format!("Failed creating video_frames.jsonl: {}", e))?;
        let mut wav_file = File::create(dir.join("audio.wav"))
            .map_err(|e| format!("Failed creating audio.wav: {}", e))?;
        write_wav_header(&mut wav_file, 0)
            .map_err(|e| format!("Failed writing audio.wav header: {}", e))?;

        let manifest_path = dir.join("manifest.json");
        let _ = write_manifest(
            &manifest_path,
            &meta,
            started_unix_ms,
            started_ntp_ms,
            None,
            0,
            0,
            0,
            0,
            None,
        );

        let (tx, rx) = mpsc::channel::<RecMsg>();
        let dir_w = dir.clone();
        let worker = thread::spawn(move || {
            run_writer(
                dir_w,
                meta,
                started_unix_ms,
                started_ntp_ms,
                events_file,
                video_file,
                vidx_file,
                wav_file,
                rx,
            );
        });

        logx::info(
            "REC",
            &format!("Debug session recording active -> {}", dir.display()),
        );

        Ok(Arc::new(Self {
            dir,
            started_instant: Instant::now(),
            video_frame_counter: AtomicU64::new(0),
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(Some(worker)),
        }))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn current_video_frame_idx(&self) -> u64 {
        self.video_frame_counter.load(Ordering::Relaxed)
    }

    fn elapsed_ms(&self) -> u64 {
        self.started_instant.elapsed().as_millis() as u64
    }

    fn send(&self, msg: RecMsg) {
        if let Ok(guard) = self.tx.lock() {
            if let Some(ref tx) = *guard {
                let _ = tx.send(msg);
            }
        }
    }

    pub fn update_meta(&self, session_id: Option<String>, account_label: Option<String>) {
        self.send(RecMsg::SetMeta {
            session_id,
            account_label,
        });
    }

    pub fn record_event(&self, kind: &'static str, data: Value) {
        self.send(RecMsg::Event {
            t_ms: self.elapsed_ms(),
            ntp_ms: now_ntp_ms(),
            video_frame_idx: self.current_video_frame_idx(),
            kind,
            data,
        });
    }

    pub fn record_video_au(
        &self,
        hdr: &[u8],
        body: &[u8],
        width: i32,
        height: i32,
        is_idr: bool,
        pli_replay: bool,
    ) {
        let frame_idx = self.video_frame_counter.fetch_add(1, Ordering::Relaxed) + 1;
        self.send(RecMsg::VideoAu {
            frame_idx,
            t_ms: self.elapsed_ms(),
            ntp_ms: now_ntp_ms(),
            hdr: hdr.to_vec(),
            body: body.to_vec(),
            width,
            height,
            is_idr,
            pli_replay,
        });
    }

    pub fn record_audio_pcm(&self, samples: &[i16], muted: bool, rms: f32) {
        let buf = if muted {
            vec![0i16; samples.len()]
        } else {
            samples.to_vec()
        };
        self.send(RecMsg::AudioPcm {
            t_ms: self.elapsed_ms(),
            ntp_ms: now_ntp_ms(),
            samples: buf,
            muted,
            rms,
        });
    }

    pub fn finalize(&self, summary: Value) {
        self.send(RecMsg::Finalize(summary));
        if let Ok(mut g) = self.tx.lock() {
            g.take();
        }
        if let Ok(mut w) = self.worker.lock() {
            if let Some(handle) = w.take() {
                let _ = handle.join();
            }
        }
        logx::info(
            "REC",
            &format!(
                "Debug session recording finalized -> {}",
                self.dir.display()
            ),
        );
    }
}

impl Drop for SessionRecorder {
    fn drop(&mut self) {
        if let Ok(mut g) = self.tx.lock() {
            g.take();
        }
        if let Ok(mut w) = self.worker.lock() {
            if let Some(handle) = w.take() {
                let _ = handle.join();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_writer(
    dir: PathBuf,
    mut meta: SessionMeta,
    started_unix_ms: u64,
    started_ntp_ms: i64,
    events_file: File,
    video_file: File,
    vidx_file: File,
    mut wav_file: File,
    rx: mpsc::Receiver<RecMsg>,
) {
    let mut events_w = BufWriter::with_capacity(64 * 1024, events_file);
    let mut video_w = BufWriter::with_capacity(256 * 1024, video_file);
    let mut vidx_w = BufWriter::with_capacity(32 * 1024, vidx_file);

    let mut seq: u64 = 0;
    let mut video_bytes: u64 = 0;
    let mut video_frames: u64 = 0;
    let mut audio_samples: u64 = 0;
    let mut audio_chunks: u64 = 0;
    let mut audio_rms_peak: f32 = 0.0;
    let mut last_muted: Option<bool> = None;
    let mut final_summary: Option<Value> = None;
    let mut pcm_bytes_scratch = Vec::with_capacity(2048);

    while let Ok(msg) = rx.recv() {
        match msg {
            RecMsg::Event {
                t_ms,
                ntp_ms,
                video_frame_idx,
                kind,
                data,
            } => {
                seq += 1;
                let line = json!({
                    "seq": seq,
                    "t_ms": t_ms,
                    "ntp_ms": ntp_ms,
                    "video_frame_idx": video_frame_idx,
                    "kind": kind,
                    "data": data,
                });
                let _ = serde_json::to_writer(&mut events_w, &line);
                let _ = events_w.write_all(b"\n");
            }
            RecMsg::VideoAu {
                frame_idx,
                t_ms,
                ntp_ms,
                hdr,
                body,
                width,
                height,
                is_idr,
                pli_replay,
            } => {
                // Annex-B Access Unit Delimiter (AUD) cleanly separates frames for ffmpeg / PyAV decoding
                const AUD_NAL: [u8; 6] = [0, 0, 0, 1, 0x09, 0x10];
                let byte_offset = video_bytes;
                let _ = video_w.write_all(&AUD_NAL);
                if !hdr.is_empty() {
                    let _ = video_w.write_all(&hdr);
                }
                let _ = video_w.write_all(&body);
                let byte_len = (AUD_NAL.len() + hdr.len() + body.len()) as u64;
                video_bytes += byte_len;
                video_frames += 1;

                let rec = json!({
                    "frame_idx": frame_idx,
                    "t_ms": t_ms,
                    "ntp_ms": ntp_ms,
                    "byte_offset": byte_offset,
                    "byte_len": byte_len,
                    "width": width,
                    "height": height,
                    "is_idr": is_idr,
                    "pli_replay": pli_replay,
                });
                let _ = serde_json::to_writer(&mut vidx_w, &rec);
                let _ = vidx_w.write_all(b"\n");
            }
            RecMsg::AudioPcm {
                t_ms,
                ntp_ms,
                samples,
                muted,
                rms,
            } => {
                pcm_bytes_scratch.clear();
                pcm_bytes_scratch.reserve(samples.len() * 2);
                for s in &samples {
                    pcm_bytes_scratch.extend_from_slice(&s.to_le_bytes());
                }
                let _ = wav_file.write_all(&pcm_bytes_scratch);
                let sample_offset = audio_samples;
                audio_samples += samples.len() as u64;
                audio_chunks += 1;
                if rms > audio_rms_peak {
                    audio_rms_peak = rms;
                }

                let state_changed = last_muted != Some(muted);
                if state_changed || audio_chunks == 1 || audio_chunks.is_multiple_of(50) {
                    last_muted = Some(muted);
                    seq += 1;
                    let line = json!({
                        "seq": seq,
                        "t_ms": t_ms,
                        "ntp_ms": ntp_ms,
                        "video_frame_idx": video_frames,
                        "kind": "audio.sync",
                        "data": {
                            "sample_offset": sample_offset,
                            "total_samples": audio_samples,
                            "sample_rate": AUDIO_SAMPLE_RATE,
                            "muted": muted,
                            "rms_peak": (audio_rms_peak * 1000.0).round() / 1000.0,
                        },
                    });
                    audio_rms_peak = 0.0;
                    let _ = serde_json::to_writer(&mut events_w, &line);
                    let _ = events_w.write_all(b"\n");
                }

                // Periodically patch WAV header every ~5 seconds (250 x 20ms) for crash resilience
                if audio_chunks.is_multiple_of(250) {
                    let _ = patch_wav_header(&mut wav_file, audio_samples * 2);
                    let _ = events_w.flush();
                    let _ = video_w.flush();
                    let _ = vidx_w.flush();
                }
            }
            RecMsg::SetMeta {
                session_id,
                account_label,
            } => {
                if session_id.is_some() {
                    meta.session_id = session_id;
                }
                if account_label.is_some() {
                    meta.account_label = account_label;
                }
                let _ = write_manifest(
                    &dir.join("manifest.json"),
                    &meta,
                    started_unix_ms,
                    started_ntp_ms,
                    None,
                    video_frames,
                    video_bytes,
                    audio_samples,
                    seq,
                    None,
                );
            }
            RecMsg::Finalize(summary) => {
                final_summary = Some(summary);
                break;
            }
        }
    }

    let _ = events_w.flush();
    let _ = video_w.flush();
    let _ = vidx_w.flush();
    let _ = patch_wav_header(&mut wav_file, audio_samples * 2);
    let _ = wav_file.flush();

    let ended_unix_ms = now_unix_ms();
    let _ = write_manifest(
        &dir.join("manifest.json"),
        &meta,
        started_unix_ms,
        started_ntp_ms,
        Some(ended_unix_ms),
        video_frames,
        video_bytes,
        audio_samples,
        seq,
        final_summary,
    );
}

fn write_wav_header(file: &mut File, data_bytes: u64) -> std::io::Result<()> {
    let clamped_data = data_bytes.min(u32::MAX as u64 - 36) as u32;
    let riff_size = clamped_data.saturating_add(36);
    let byte_rate =
        AUDIO_SAMPLE_RATE * (AUDIO_CHANNELS as u32) * ((AUDIO_BITS_PER_SAMPLE / 8) as u32);
    let block_align = AUDIO_CHANNELS * (AUDIO_BITS_PER_SAMPLE / 8);

    let mut hdr = [0u8; 44];
    hdr[0..4].copy_from_slice(b"RIFF");
    hdr[4..8].copy_from_slice(&riff_size.to_le_bytes());
    hdr[8..12].copy_from_slice(b"WAVE");
    hdr[12..16].copy_from_slice(b"fmt ");
    hdr[16..20].copy_from_slice(&16u32.to_le_bytes());
    hdr[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    hdr[22..24].copy_from_slice(&AUDIO_CHANNELS.to_le_bytes());
    hdr[24..28].copy_from_slice(&AUDIO_SAMPLE_RATE.to_le_bytes());
    hdr[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    hdr[32..34].copy_from_slice(&block_align.to_le_bytes());
    hdr[34..36].copy_from_slice(&AUDIO_BITS_PER_SAMPLE.to_le_bytes());
    hdr[36..40].copy_from_slice(b"data");
    hdr[40..44].copy_from_slice(&clamped_data.to_le_bytes());
    file.write_all(&hdr)
}

fn patch_wav_header(file: &mut File, data_bytes: u64) -> std::io::Result<()> {
    let end_pos = file.stream_position()?;
    file.seek(SeekFrom::Start(0))?;
    write_wav_header(file, data_bytes)?;
    file.seek(SeekFrom::Start(end_pos))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_manifest(
    path: &Path,
    meta: &SessionMeta,
    started_unix_ms: u64,
    started_ntp_ms: i64,
    ended_unix_ms: Option<u64>,
    video_frames: u64,
    video_bytes: u64,
    audio_samples: u64,
    event_count: u64,
    summary: Option<Value>,
) -> std::io::Result<()> {
    let doc = json!({
        "schema_version": 1,
        "format": "opendive-debug-session",
        "started_unix_ms": started_unix_ms,
        "started_ntp_ms": started_ntp_ms,
        "ended_unix_ms": ended_unix_ms,
        "meta": meta,
        "files": {
            "events": "events.jsonl",
            "video": "video.h264",
            "video_frames": "video_frames.jsonl",
            "audio": "audio.wav",
        },
        "media": {
            "video_codec": "h264_annexb",
            "video_frames": video_frames,
            "video_bytes": video_bytes,
            "audio_format": "wav_pcm_s16le",
            "audio_sample_rate": AUDIO_SAMPLE_RATE,
            "audio_channels": AUDIO_CHANNELS,
            "audio_samples": audio_samples,
            "audio_duration_s": (audio_samples as f64 / AUDIO_SAMPLE_RATE as f64 * 1000.0).round() / 1000.0,
        },
        "event_count": event_count,
        "summary": summary,
    });
    let s = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_string());
    fs::write(path, s)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Convert Unix epoch seconds to `YYYYMMDD_HHMMSS` UTC (zero-dependency Howard Hinnant civil algorithm).
fn format_utc_stamp(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let sod = unix_secs % 86_400;
    let h = sod / 3600;
    let m = (sod % 3600) / 60;
    let s = sod % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if mo <= 2 { y + 1 } else { y };
    format!("{:04}{:02}{:02}_{:02}{:02}{:02}", yr, mo, d, h, m, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_utc_stamp_epoch_and_known_date() {
        assert_eq!(format_utc_stamp(0), "19700101_000000");
        assert_eq!(format_utc_stamp(1_700_000_000), "20231114_221320");
    }

    #[test]
    fn test_debug_recorder_full_lifecycle_bundle() {
        let base =
            std::env::temp_dir().join(format!("opendive_rec_test_{}", Uuid::new_v4().simple()));
        let meta = SessionMeta {
            prompt: "test task".to_string(),
            model: "sd-fast".to_string(),
            reasoning: "low".to_string(),
            fps: 8,
            frame_width: 1280,
            frame_height: 720,
            screen_origin_x: 0,
            screen_origin_y: 0,
            screen_width: 1920,
            screen_height: 1080,
            window_title: None,
            enable_mic: true,
            account_label: Some("test-acct".to_string()),
            session_id: None,
        };
        let rec = SessionRecorder::start(&base, meta).expect("start recorder");
        let dir = rec.dir().to_path_buf();

        rec.update_meta(Some("rtc_test_123".to_string()), None);
        rec.record_video_au(
            &[0, 0, 0, 1, 0x67, 1],
            &[0, 0, 0, 1, 0x65, 2],
            1280,
            720,
            true,
            false,
        );
        rec.record_video_au(&[], &[0, 0, 0, 1, 0x41, 3], 1280, 720, false, false);
        rec.record_audio_pcm(&vec![100i16; 960], false, 0.12);
        rec.record_audio_pcm(&vec![200i16; 960], true, 0.0);
        rec.record_event(
            "cmd.exec",
            json!({ "command_id": "cmd_1", "status": "succeeded" }),
        );
        rec.finalize(json!({ "finished": true, "commands_executed": 1 }));

        // Verify manifest.json
        let manifest: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["meta"]["session_id"], "rtc_test_123");
        assert_eq!(manifest["media"]["video_frames"], 2);
        assert_eq!(manifest["media"]["audio_samples"], 1920);
        assert_eq!(manifest["summary"]["commands_executed"], 1);

        // Verify video.h264 & video_frames.jsonl
        let h264 = fs::read(dir.join("video.h264")).unwrap();
        assert_eq!(h264.len(), (6 + 6 + 6) + (6 + 6));
        let vidx_lines: Vec<String> = fs::read_to_string(dir.join("video_frames.jsonl"))
            .unwrap()
            .lines()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(vidx_lines.len(), 2);
        let f1: Value = serde_json::from_str(&vidx_lines[0]).unwrap();
        assert_eq!(f1["frame_idx"], 1);
        assert_eq!(f1["is_idr"], true);
        assert_eq!(f1["byte_offset"], 0);

        // Verify audio.wav header & PCM length (44 + 1920*2 = 3884 bytes)
        let wav = fs::read(dir.join("audio.wav")).unwrap();
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 44 + 1920 * 2);
        let data_sz = u32::from_le_bytes(wav[40..44].try_into().unwrap());
        assert_eq!(data_sz, 1920 * 2);
        // Second chunk was muted -> must be zero-filled silence
        assert!(wav[44 + 1920..].iter().all(|&b| b == 0));

        // Verify events.jsonl
        let events_txt = fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert!(events_txt.contains("\"kind\":\"cmd.exec\""));
        assert!(events_txt.contains("\"kind\":\"audio.sync\""));

        let _ = fs::remove_dir_all(&base);
    }
}
