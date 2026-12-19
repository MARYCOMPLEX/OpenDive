//! Real-time Win32 WaveIn microphone capture (48 kHz mono PCM16, 20 ms = 960 i16 samples = 1920 bytes)
//! matching SkydiveRTC.dll's exact `skydive_rtc_audio_v2(handle, const int16_t*, size_t num_samples)` ABI.
//! Uses a strict FIFO ring cursor so audio buffers are never delivered out of chronological order.

use crate::core::logx;
use crate::core::recorder::SessionRecorder;
use crate::net::rtc::RtcPeer;
use crate::platform::win32;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u16 = 1;
const BITS_PER_SAMPLE: u16 = 16;
/// 20 ms at 48 kHz mono PCM16 = 960 i16 samples = 1920 bytes
const CHUNK_SAMPLES: usize = 960;
const CHUNK_BYTES: usize = CHUNK_SAMPLES * 2;
const NUM_BUFFERS: usize = 8;

pub struct MicStreamer {
    stop_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MicStreamer {
    pub fn start(
        rtc: Arc<RtcPeer>,
        mic_enabled: Arc<AtomicBool>,
        mic_level: Arc<AtomicU32>,
        recorder: Option<Arc<SessionRecorder>>,
    ) -> Self {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_c = stop_flag.clone();
        let handle = thread::spawn(move || {
            run_wave_in(rtc, mic_enabled, mic_level, stop_c, recorder);
        });
        Self {
            stop_flag,
            handle: Some(handle),
        }
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for MicStreamer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_wave_in(
    rtc: Arc<RtcPeer>,
    mic_enabled: Arc<AtomicBool>,
    mic_level: Arc<AtomicU32>,
    stop_flag: Arc<AtomicBool>,
    recorder: Option<Arc<SessionRecorder>>,
) {
    unsafe {
        let event = win32::CreateEventW(ptr::null_mut(), 0, 0, ptr::null());
        if event.is_null() {
            logx::warn("AUDIO", "CreateEventW failed; mic disabled");
            return;
        }

        let fmt = win32::WAVEFORMATEX {
            wFormatTag: win32::WAVE_FORMAT_PCM,
            nChannels: CHANNELS,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * (CHANNELS as u32) * ((BITS_PER_SAMPLE / 8) as u32),
            nBlockAlign: CHANNELS * (BITS_PER_SAMPLE / 8),
            wBitsPerSample: BITS_PER_SAMPLE,
            cbSize: 0,
        };

        let mut hwi: win32::HWAVEIN = ptr::null_mut();
        let res = win32::waveInOpen(
            &mut hwi,
            win32::WAVE_MAPPER,
            &fmt,
            event as usize,
            0,
            win32::CALLBACK_EVENT,
        );
        if res != win32::MMSYSERR_NOERROR || hwi.is_null() {
            logx::warn(
                "AUDIO",
                &format!(
                    "No microphone available or waveInOpen failed (err={}); continuing without mic",
                    res
                ),
            );
            win32::CloseHandle(event);
            return;
        }

        // Strongly-typed i16 buffers (960 samples = 1920 bytes = 20 ms each)
        let mut bufs: Vec<Vec<i16>> = (0..NUM_BUFFERS)
            .map(|_| vec![0i16; CHUNK_SAMPLES])
            .collect();
        let mut hdrs: Vec<win32::WAVEHDR> = (0..NUM_BUFFERS)
            .map(|i| win32::WAVEHDR {
                lpData: bufs[i].as_mut_ptr().cast::<u8>(),
                dwBufferLength: CHUNK_BYTES as u32,
                dwBytesRecorded: 0,
                dwUser: i,
                dwFlags: 0,
                dwLoops: 0,
                lpNext: ptr::null_mut(),
                reserved: 0,
            })
            .collect();

        let hdr_sz = std::mem::size_of::<win32::WAVEHDR>() as u32;
        for h in &mut hdrs {
            let _ = win32::waveInPrepareHeader(hwi, h, hdr_sz);
            let _ = win32::waveInAddBuffer(hwi, h, hdr_sz);
        }
        let _ = win32::waveInStart(hwi);
        logx::info(
            "AUDIO",
            "Microphone capture active (48kHz mono PCM16, 960 samples / 20ms FIFO ring)",
        );

        let mut smoothed = 0.0f32;
        let mut next_idx: usize = 0;
        let mut pushed_frames: u64 = 0;

        while !stop_flag.load(Ordering::Relaxed) {
            win32::WaitForSingleObject(event, 40);
            // Drain strictly in FIFO ring order so buffers never get reordered on wraparound!
            let mut drained = 0usize;
            while drained < NUM_BUFFERS && (hdrs[next_idx].dwFlags & win32::WHDR_DONE) != 0 {
                let recorded = hdrs[next_idx].dwBytesRecorded as usize;
                if recorded == CHUNK_BYTES && mic_enabled.load(Ordering::Relaxed) {
                    let samples = &bufs[next_idx][..CHUNK_SAMPLES];
                    let rms = compute_rms_norm(samples);
                    smoothed = smoothed * 0.65 + rms * 0.35;
                    mic_level.store(smoothed.to_bits(), Ordering::Relaxed);
                    if let Some(ref rec) = recorder {
                        rec.record_audio_pcm(samples, false, rms);
                    }
                    if rtc.audio_ready() && rtc.push_audio_pcm16_48k_mono(samples) {
                        pushed_frames += 1;
                        if pushed_frames == 1 {
                            logx::info(
                                "AUDIO",
                                "First 20ms audio frame (960 samples) delivered to WebRTC",
                            );
                        }
                    }
                } else {
                    if recorded == CHUNK_BYTES {
                        if let Some(ref rec) = recorder {
                            let samples = &bufs[next_idx][..CHUNK_SAMPLES];
                            rec.record_audio_pcm(samples, true, 0.0);
                        }
                    }
                    smoothed *= 0.8;
                    mic_level.store(smoothed.to_bits(), Ordering::Relaxed);
                }

                hdrs[next_idx].dwBytesRecorded = 0;
                hdrs[next_idx].dwFlags &= !win32::WHDR_DONE;
                if !stop_flag.load(Ordering::Relaxed) {
                    let _ = win32::waveInAddBuffer(hwi, &mut hdrs[next_idx], hdr_sz);
                }
                next_idx = (next_idx + 1) % NUM_BUFFERS;
                drained += 1;
            }
        }

        mic_level.store(0.0f32.to_bits(), Ordering::Relaxed);
        let _ = win32::waveInStop(hwi);
        let _ = win32::waveInReset(hwi);
        for h in &mut hdrs {
            let _ = win32::waveInUnprepareHeader(hwi, h, hdr_sz);
        }
        let _ = win32::waveInClose(hwi);
        win32::CloseHandle(event);
        logx::info(
            "AUDIO",
            &format!(
                "Microphone capture stopped (sent {} x 20ms frames)",
                pushed_frames
            ),
        );
    }
}

fn compute_rms_norm(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sum_sq = 0.0f64;
    for &s in samples {
        let f = s as f64 / 32768.0;
        sum_sq += f * f;
    }
    let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
    (rms * 4.5).clamp(0.0, 1.0)
}
