//! skydive-rs: High-performance Rust replacement client for OpenAI Skydive on Windows.
//!
//! Architecture:
//! - `core/`     : Codex auth (`~/.codex/auth.json`), logging, WinINet/env proxy detection, async session orchestrator
//! - `net/`      : `rustls` HTTP/2 signaling with fast IPv4/proxy failover + safe `SkydiveRTC.dll` WebRTC wrapper
//! - `media/`    : Desktop/PrintWindow H.264 video capture pipeline + 48 kHz mono PCM16 FIFO microphone streamer
//! - `input/`    : Streaming `computer.commands` accumulator + Win32 `SendInput`/`PostMessageW` executor
//! - `platform/` : Minimal zero-bloat Win32 FFI bindings
//! - `ui/`       : Always-on-top SDF anti-aliased floating pill UI with native Win32 `EDIT` IME

mod core;
mod input;
mod media;
mod net;
mod platform;
mod ui;

use core::logx;
use core::session::{self, SessionConfig, UiEvent};
use platform::win32;
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::Arc;
use tokio::sync::mpsc;

#[derive(Default)]
struct CliArgs {
    headless: bool,
    prompt: String,
    model: Option<String>,
    reasoning: Option<String>,
    fps: Option<u32>,
    window_title: Option<String>,
    proof_file: Option<String>,
    save_frame: Option<String>,
    timeout_secs: Option<u64>,
    no_mic: bool,
    log_path: Option<String>,
    smoke_ui_ms: Option<u64>,
    ui_screenshot: Option<String>,
    preview_error: Option<String>,
    help: bool,
}

fn parse_args() -> CliArgs {
    let mut a = CliArgs::default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => a.help = true,
            "--headless" => a.headless = true,
            "--no-mic" => a.no_mic = true,
            "--prompt" => {
                if let Some(v) = args.get(i + 1) {
                    a.prompt = v.clone();
                    i += 1;
                }
            }
            "--model" => {
                if let Some(v) = args.get(i + 1) {
                    a.model = Some(v.clone());
                    i += 1;
                }
            }
            "--reasoning" => {
                if let Some(v) = args.get(i + 1) {
                    a.reasoning = Some(v.clone());
                    i += 1;
                }
            }
            "--fps" => {
                if let Some(v) = args.get(i + 1) {
                    a.fps = v.parse::<u32>().ok();
                    i += 1;
                }
            }
            "--window-title" => {
                if let Some(v) = args.get(i + 1) {
                    a.window_title = Some(v.clone());
                    i += 1;
                }
            }
            "--proof-file" => {
                if let Some(v) = args.get(i + 1) {
                    a.proof_file = Some(v.clone());
                    i += 1;
                }
            }
            "--save-frame" => {
                if let Some(v) = args.get(i + 1) {
                    a.save_frame = Some(v.clone());
                    i += 1;
                }
            }
            "--timeout" => {
                if let Some(v) = args.get(i + 1) {
                    a.timeout_secs = v.parse::<u64>().ok();
                    i += 1;
                }
            }
            "--log" => {
                if let Some(v) = args.get(i + 1) {
                    a.log_path = Some(v.clone());
                    i += 1;
                }
            }
            "--smoke-ui" => {
                if let Some(v) = args.get(i + 1) {
                    a.smoke_ui_ms = v.parse::<u64>().ok();
                    i += 1;
                }
            }
            "--ui-screenshot" => {
                if let Some(v) = args.get(i + 1) {
                    a.ui_screenshot = Some(v.clone());
                    i += 1;
                }
            }
            "--preview-error" => {
                if let Some(v) = args.get(i + 1) {
                    a.preview_error = Some(v.clone());
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    a
}

fn print_help() {
    println!(
        "skydive-rs — Fast Rust replacement client for OpenAI Skydive (Codex auth)\n\
         \n\
         USAGE:\n\
           skydive-rs.exe [OPTIONS]\n\
         \n\
         OPTIONS:\n\
           --headless                 Run without floating UI and print JSON summary\n\
           --prompt <TEXT>            Initial prompt/task instruction\n\
           --model <MODEL>            Model name (default: sd-fast)\n\
           --reasoning <LEVEL>        low | medium | high (default: low)\n\
           --fps <N>                  Video stream frame rate (default: 8)\n\
           --window-title <TITLE>     Target a specific Win32 window (PrintWindow mode)\n\
           --proof-file <PATH>        Stop after JSON file contains verified=true\n\
           --save-frame <PATH.png>    Save final captured frame PNG\n\
           --timeout <SECS>           Max session duration in headless mode\n\
           --no-mic                   Disable microphone audio streaming\n\
           --log <PATH>               Custom log file path\n\
           --smoke-ui <MS>            Open floating pill UI and auto-close after MS\n\
           --ui-screenshot <PATH.png> Save rendered UI pill screenshot\n\
           --preview-error <TEXT>     Show error status pill preview in UI mode\n\
           -h, --help                 Show this help message"
    );
}

fn main() {
    let args = parse_args();
    if args.help {
        print_help();
        return;
    }

    logx::init(args.log_path.as_deref());
    let model = args.model.clone().unwrap_or_else(|| "sd-fast".to_string());
    let reasoning = args.reasoning.clone().unwrap_or_else(|| "low".to_string());
    let fps = args.fps.unwrap_or(8).clamp(1, 30);

    if args.headless {
        let code = run_headless(args, model, reasoning, fps);
        std::process::exit(code);
    }

    let exit_code = ui::run_floating_ui(ui::UiOptions {
        model,
        reasoning,
        fps,
        enable_mic: !args.no_mic,
        initial_prompt: args.prompt,
        window_title: args.window_title,
        smoke_ui_ms: args.smoke_ui_ms,
        ui_screenshot: args.ui_screenshot,
        preview_error: args.preview_error,
    });
    std::process::exit(exit_code);
}

fn run_headless(args: CliArgs, model: String, reasoning: String, fps: u32) -> i32 {
    win32::enable_dpi_awareness();
    let cfg = SessionConfig {
        prompt: args.prompt,
        model,
        reasoning,
        fps,
        width: 1280,
        height: 720,
        window_title: args.window_title,
        proof_file: args.proof_file,
        save_frame: args.save_frame,
        timeout_secs: args.timeout_secs.or(Some(60)),
        enable_mic: !args.no_mic,
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Failed starting Tokio runtime: {}", e);
            return 1;
        }
    };

    let stop_flag = Arc::new(AtomicBool::new(false));
    let mic_enabled = Arc::new(AtomicBool::new(cfg.enable_mic));
    let mic_level = Arc::new(AtomicU32::new(0.0f32.to_bits()));
    let (_steer_tx, steer_rx) = mpsc::unbounded_channel();
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();

    let logger = std::thread::spawn(move || {
        while let Some(ev) = ui_rx.blocking_recv() {
            match ev {
                UiEvent::Connecting(s) => logx::info("STATE", &format!("Connecting: {}", s)),
                UiEvent::Live { session_id, status } => {
                    logx::info("STATE", &format!("Live id={} ({})", session_id, status))
                }
                UiEvent::ActionUpdate(a) => logx::info("ACTION", &a),
                UiEvent::AiMessage(m) => logx::info("AI", &m),
                UiEvent::Stats {
                    rtt_ms,
                    frames_sent,
                    bytes_sent,
                } => logx::info(
                    "STATS",
                    &format!(
                        "frames_sent={} bytes={} rtt={:.1}ms",
                        frames_sent, bytes_sent, rtt_ms
                    ),
                ),
                UiEvent::Finished(s) => logx::info("STATE", &format!("Finished: {}", s)),
                UiEvent::Error(e) => logx::error("STATE", &format!("Error: {}", e)),
            }
        }
    });

    let summary = rt.block_on(session::run_session(
        cfg,
        stop_flag,
        mic_enabled,
        mic_level,
        steer_rx,
        ui_tx,
    ));
    let _ = logger.join();

    let json_summary = serde_json::json!({
        "session_id": summary.session_id,
        "elapsed_s": (summary.elapsed_s * 100.0).round() / 100.0,
        "frames_pushed": summary.frames_pushed,
        "keyframes_pushed": summary.keyframes_pushed,
        "pli_requests": summary.pli_requests,
        "rtc_frames_sent": summary.rtc_stats.frames_sent,
        "rtc_bytes_sent": summary.rtc_stats.bytes_sent,
        "rtc_rtt_ms": (summary.rtc_stats.rtt_ms * 10.0).round() / 10.0,
        "commands_executed": summary.commands_executed,
        "finished": summary.finished,
        "error": summary.error,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&json_summary).unwrap_or_default()
    );

    if summary.error.is_some() {
        1
    } else {
        0
    }
}
