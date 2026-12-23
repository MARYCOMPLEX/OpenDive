# OpenDive

[![GitHub](https://img.shields.io/badge/GitHub-MARYCOMPLEX%2FOpenDive-181717.svg?logo=github)](https://github.com/MARYCOMPLEX/OpenDive)
[![Rust](https://img.shields.io/badge/Rust-2021-orange.svg)](https://www.rust-lang.org/)
[![Platform: Windows x64 only](https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64%20Only-0078D6.svg)](https://www.microsoft.com/windows)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)
[![Linux DO](https://img.shields.io/badge/Community-Linux%20DO-2563EB.svg)](https://linux.do/)

**English** | [简体中文](README.zh-CN.md)

**OpenDive** (binary: `opendive.exe`) is a high-performance **Windows desktop** alternative client written in pure Rust for the OpenAI Skydive real-time screen-vision and voice computer-use protocol. It ships with a built-in **CPA-compatible multi-account pool** (batch import, multi-workspace isolation per email, live 5h/7d quota monitoring, automatic OAuth token refresh, and `failover` / `round_robin` rotation) and a local Web management panel. It reuses your local **Codex account** (`~/.codex/auth.json`) or imports **CLIProxyAPI (CPA)** credentials, compiling down to a single ~**4 MB** executable.

> **Platform Support**  
> **OpenDive currently supports Windows (Windows 10 / 11 x64) only.** macOS and Linux clients are not supported yet, because desktop capture, mouse/keyboard injection, and always-on-top floating pill rendering rely directly on native Win32 APIs (GDI / `PrintWindow` / `WaveIn` / `SendInput` / `UpdateLayeredWindow`), and the WebRTC media layer depends on the Windows `SkydiveRTC.dll`. Core Rust modules (multi-account pool, signaling, `computer.commands` aggregator, and local Web panel) are kept platform-decoupled for future cross-platform backends.

> **Why OpenDive?**  
> The official Windows `Skydive.exe` has several known networking issues: it strips proxy environment variables on startup, its `FoundationNetworking` + Windows Schannel stack ignores system proxies and frequently fails TLS renegotiation under proxy/TUN setups, it has no retry logic and swallows errors behind a generic `Couldn't connect to Skydive` message, and it writes no local diagnostic logs. OpenDive rewrites the signaling layer and interactive client on top of `rustls` + `HTTP/2`, so Skydive runs reliably with low latency in any network environment where Codex works.

---

## Key Features

- **Built-in Local Web Management Panel (CPA-Compatible Multi-Account Pool · Quota Monitoring · Auto-Rotation)**
  - Pure Rust, zero-dependency embedded server listening on `http://127.0.0.1:17891` by default (falls back to an available loopback port if occupied). Launch it with one click from the floating pill or standalone via `--panel-only`.
  - Supports CPA (`CLIProxyAPI`) flat `codex-*.json` files, official Codex CLI `~/.codex/auth.json`, nested `agent_identity` structures, JSON arrays / NDJSON paste, multi-file drag-and-drop upload, and one-click local credential scanning.
  - Isolates multiple workspaces under the same email by `account_id`, queries live **5-hour / 7-day** Codex subscription quotas, handles automatic OAuth token refresh (with `refresh_token` rotation), and supports `failover` / `round_robin` / `pinned` routing modes.
- **Minimal Always-on-Top Floating Pill (Capture-Excluded)**
  - Pure Rust 2D SDF premultiplied-ARGB anti-aliased rendering (`UpdateLayeredWindow`) with no heavy WebView or Electron runtime.
  - Native borderless Win32 `EDIT` input box with full IME support (CJK & Latin), paste, Enter-to-start, and live mid-session text steering (`input.text.append`).
  - Click the **sliders settings icon** on the right side of the pill (or right-click the pill) to open the local management panel in your browser.
  - Automatically sets `WDA_EXCLUDEFROMCAPTURE` so the floating pill is excluded from the video stream and the model will not accidentally click it.
  - Displays real-time AI voice/text feedback (`ink` / `label` / `confirm`), connection RTT, and error details, with one-click `Retry` and double-click on the bottom status bar to open the local diagnostic log.
- **Reliable `rustls` HTTP/2 Signaling**
  - Automatically reads `HTTPS_PROXY` / `ALL_PROXY` / `HTTP_PROXY` and Windows WinINet system proxy registry settings, with panel overrides for a custom proxy or forced `direct` mode.
  - Binds direct connections to IPv4 to avoid Fake-IP TUN / IPv6 blackhole stalls; features 150 ms local proxy TCP probing, 3.5 s fast failover, and HTTP/1.1 fallback.
  - Preserves the full `Error::source()` chain with automatic `Bearer` token redaction.
- **Low-Latency Real-Time Audio & Video**
  - **Video**: Native Win32 GDI desktop capture (plus `PrintWindow` window capture for automated testing) → persistent `ffmpeg` zero-latency H.264 Baseline encoder → `SkydiveRTC.dll`, with full handling for RTCP PLI and `inspect` keyframe requests.
  - **Audio**: Win32 `WaveIn` 48 kHz mono 16-bit PCM capture with a strict `8 × 960`-sample (20 ms) FIFO ring buffer matching the `skydive_rtc_audio_v2` `int16` sample-count ABI, toggleable mic/mute, and real-time level pulse animation.
- **Complete `computer.commands` Execution Engine**
  - Streaming `begin` / `delta` / `ready` / `cancelled` command aggregator with closed-loop NTP millisecond timestamps (`computer.command.results`).
  - Supports the full command set: `move`, `click`, `double_click`, `right_click`, `middle_click`, `drag`, `scroll`, `text` (full UTF-16 Unicode including CJK), `press`, `hotkey`, `hold`, `release`, `sleep`, `wait`, `inspect`, `confirm`, `stop` / `hangup` / `task.finish`, and `ink` / `label`.

---

## Local Web Panel & Multi-Account Pool

OpenDive embeds a self-contained single-page Web management panel at `http://127.0.0.1:17891`. Open or launch it using any of the following methods:

- **From the Floating Pill**: Click the **sliders settings icon** on the right side of the pill, or **right-click** any blank area on the pill, to open the panel in your default browser.
- **From the Command Line**:
  - `opendive.exe --panel`: Starts the floating pill and automatically opens the panel in your browser.
  - `opendive.exe --panel-only`: Runs only the local Web panel (no floating pill). Combine with `--panel` to auto-open the browser.
  - `opendive.exe --panel-port <PORT>`: Sets a custom local port (default: `17891`; automatically falls back to a free loopback port if busy).

### 1. Import Sources & Credential Formats

On first launch, if the local account pool is empty, OpenDive silently checks `~/.codex/auth.json` and initializes the default account. Afterwards, you can batch-import credentials in any of the following formats from the panel:

| Format / Source | Structure & Details |
| --- | --- |
| **CLIProxyAPI (CPA) flat format** | `codex-*.json` with `type: "codex"` (also accepts `openai` / `chatgpt` / `skydive`) and top-level `access_token`, `refresh_token`, `account_id`, `email`, etc. |
| **Official Codex CLI nested format** | `~/.codex/auth.json` with `access_token`, `refresh_token`, `id_token`, and `account_id` nested under `tokens` |
| **CPA `agent_identity` nested format** | Nested structure containing `agent_identity` and `tokens` objects |
| **Batch collections** | JSON arrays (`[...]`), wrapper objects (`{"accounts": [...]}` / `{"items": [...]}`), and **NDJSON** (one JSON object per line) |
| **Multi-file drag & drop / picker** | Drag multiple `.json` files onto the upload zone, select multiple files, or paste directly into the text box |
| **One-click local scan** | Scans `~/.codex/auth.json` and `~/.cli-proxy-api/*.json`, or any custom directory/file path entered in the panel (automatically skips non-Codex providers such as `claude` / `gemini`) |

### 2. Multi-Workspace Isolation

- The pool deduplicates primarily by **`account_id`** (plus `chatgpt_account_id` / JWT claim account IDs): when a single email belongs to multiple Teams or Workspaces with distinct `account_id` values, they are stored as separate entries without overwriting each other.
- Only when either credential lacks an `account_id` does it fall back to matching by `email` (case-insensitive) or identical `access_token`.

### 3. Live 5h / 7d Quota Monitoring & Auto OAuth Refresh

- **Live Quota Query (`wham/usage`)**: Query a single account or all enabled accounts via `GET https://chatgpt.com/backend-api/wham/usage` to display **5-hour (Primary) and 7-day (Secondary) utilization bars, reset countdowns, plan tier, and limit status (`limit_reached` / `allowed`)**.
- **Automatic OAuth Token Refresh (with `refresh_token` Rotation)**: When auto-refresh is enabled and an account has a `refresh_token`, OpenDive exchanges it via `https://auth.openai.com/oauth/token` for a fresh `access_token`, persists the rotated `refresh_token` and `id_token`, and updates the JWT expiry timestamp:
  - **Proactive pre-session refresh**: Refreshes automatically when `access_token` is empty or expires within 30 seconds.
  - **Reactive HTTP 401 refresh**: Automatically refreshes and immediately retries once when signaling or quota queries return `HTTP 401`.

### 4. Routing & Rotation Modes

Hot-switch between the following three modes under **Session & Network Settings** in the Web panel (persisted to `%APPDATA%\OpenDive\settings.json` and applied to new sessions immediately):

| Mode | Routing & Failover Behavior |
| --- | --- |
| **`failover` (default)** | Prefers the designated default account, keeping remaining healthy enabled accounts as ordered backups. On **`HTTP 429`**, places the rate-limited account into a **15-minute cooldown** and fails over seamlessly to the next healthy account. On **`HTTP 401`**, attempts auto OAuth refresh and retry before failing over. |
| **`round_robin`** | Maintains a persistent cursor (`rr_cursor`) to cycle through all enabled, healthy (not cooled down, not limit-reached) accounts across sessions, while retaining 429 cooldown and 401 refresh/failover handling. |
| **`pinned`** | Strictly uses the selected default account (when present and enabled) without switching to other pool accounts (auto OAuth refresh still applies). |

> If every enabled account is currently cooled down or limit-reached, the scheduler falls back to the full list of enabled accounts so connectivity is never completely blocked.

### 5. Local Security & Persistence

- **Loopback-only binding**: Strictly binds to `127.0.0.1` — never listens on `0.0.0.0` or exposes external ports.
- **DNS rebinding & CSRF protection**: Enforces strict validation on HTTP `Host` (`127.0.0.1[:port]` / `localhost[:port]` only) and `Origin` headers; cross-origin or rebound requests receive `HTTP 403`. All responses include `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`, and `X-Frame-Options: DENY`.
- **No plaintext tokens in browser responses**: Web API responses (`PublicAccountView`) expose only a masked `token_preview` (first 6 chars + `…` + last 4 chars) and a `has_refresh_token` boolean — plaintext `access_token`, `refresh_token`, and `id_token` values are never sent to the browser or written to logs.
- **Local storage paths**: Pool data and settings live in `%APPDATA%\OpenDive\` (`accounts.json` and `settings.json`, overridable via `OPENDIVE_HOME`). Removing an account from the panel deletes only OpenDive's local pool entry and never modifies `~/.codex/auth.json` or original CPA files.

---

## Project Structure

```text
opendive/
├── Cargo.toml
├── LICENSE
├── README.md                  # English documentation (default)
├── README.zh-CN.md            # Simplified Chinese documentation
├── scripts/
│   └── e2e_workbench.py       # Native Win32 end-to-end verification workbench
└── src/
    ├── main.rs                # CLI parser and GUI / Headless / Panel-Only entry points
    ├── core/
    │   ├── accounts.rs        # CPA/Codex multi-account pool, JSON import, OAuth refresh, quota & routing
    │   ├── auth.rs            # ~/.codex/auth.json loader and JWT claims parser
    │   ├── logx.rs            # UTF-8 logger with automatic Bearer token redaction
    │   ├── proxy.rs           # Env var and Windows WinINet registry proxy detection
    │   ├── recorder.rs        # Full-lifecycle async Debug recorder (H.264 / WAV / JSONL)
    │   └── session.rs         # Async session orchestrator (WebRTC / A/V / input thread / 429 & 401 failover)
    ├── net/
    │   ├── rtc.rs             # Safe wrapper around official SkydiveRTC.dll (auto-locates Appx package)
    │   └── signaling.rs       # rustls HTTP/2 signaling client with fast failover
    ├── media/
    │   ├── audio.rs           # 48 kHz mono PCM16 FIFO live microphone streamer
    │   └── capture.rs         # Desktop/window capture + ffmpeg H.264 pipe + zero-dep PNG export
    ├── input/
    │   ├── protocol.rs        # Streaming computer.commands aggregator and NTP result builder
    │   ├── keymap.rs          # Windows virtual-key mapping and SendInput / child-window hit testing
    │   └── executor.rs        # Full desktop mouse/keyboard/scroll/text/annotation execution engine
    ├── platform/
    │   └── win32.rs           # Minimal Win32 FFI bindings
    ├── ui/
    │   ├── mod.rs             # Floating pill lifecycle, dragging, IME subclassing, panel trigger & event loop
    │   └── render.rs          # Pure Rust 2D SDF rasterizer and GDI luminance-mask text renderer
    └── web/
        ├── mod.rs             # Zero-dependency 127.0.0.1 HTTP/1.1 panel server (Host/Origin checks)
        └── panel.html         # Embedded SPA Web management panel (light/dark, CPA import, quota bars)
```

---

## Platform Support & Requirements

### Platform Support

- **Supported**: **Windows 10 / 11 (x64) only**.
- **Not yet supported**: **macOS and Linux clients**. Desktop capture, audio input, input injection, and transparent always-on-top rendering call Win32 APIs directly, and the WebRTC runtime relies on Windows `SkydiveRTC.dll`. The core Rust logic and Skydive protocol layer remain cleanly decoupled for future cross-platform media/input backends.

### Requirements

1. **OS**: Windows 10 / 11 (64-bit x64).
2. **Account Credentials** (either or both):
   - Logged into Codex CLI or Codex Desktop locally with `%USERPROFILE%\.codex\auth.json` (or custom path via `CODEX_HOME`);
   - Or import **CLIProxyAPI (CPA)** `codex-*.json` / Codex `auth.json` credentials directly in the built-in Web management panel.
3. **WebRTC Runtime**: OpenAI Codex Desktop installed (OpenDive auto-locates `SkydiveRTC.dll` via `Get-AppxPackage OpenAI.Codex`, or you can set `SKYDIVE_RTC_DIR` / place the DLLs next to `opendive.exe`).
4. **FFmpeg**: `ffmpeg.exe` available on `PATH`, placed next to `opendive.exe`, or specified via `FFMPEG_PATH`.

---

## Build & Test

Verified with the Rust `stable-x86_64-pc-windows-gnu` (MinGW-w64) toolchain (MSVC is also supported):

```powershell
# Formatting and static checks (zero warnings)
cargo fmt --check
cargo clippy --all-targets -- -D warnings

# Run unit tests
cargo test

# Build optimized single-file release binary (~4 MB)
cargo build --release
```

The release executable is written to `target\release\opendive.exe`.

---

## Usage

### 1. Floating Pill Mode (Default)

Double-click `target\release\opendive.exe`:

| Action | Description |
| --- | --- |
| Type a task and press **Enter** (or click the dark round button) | Start a live screen + voice session |
| Type and press **Enter** while a session is running | Send a live steering instruction (`input.text.append`) |
| Click the microphone button | Toggle mic / mute (with real-time volume pulse) |
| Click the sliders icon or right-click the pill | Open the built-in Web management panel (`http://127.0.0.1:17891` by default) |
| Press **Esc** | Clear the input box; stop the active session if empty |
| Drag any blank area of the pill | Reposition the always-on-top floating pill |
| Click `Retry` | Reconnect with the same task prompt |
| **Double-click the bottom status bar** | Open the full diagnostic log `opendive.log` in Notepad |
| Click `×` in the top-right corner | Stop the session and exit |

### 2. Panel-Only & Headless CLI Mode

```powershell
# Run only the local Web management panel and open it in the browser
.\target\release\opendive.exe --panel-only --panel --panel-port 17891

# Run a headless automated task
.\target\release\opendive.exe --headless --prompt "Open Notepad and type Hello" --timeout 30
```

Common flags:

```text
--panel                    Automatically open the built-in Web panel in the browser on startup
--panel-only               Run only the local Web management panel (no floating pill)
--panel-port <PORT>        Local port for the Web panel (default: 17891)
--headless                 Run without the floating pill and print a JSON summary on exit
--prompt <TEXT>            Initial task prompt
--model <MODEL>            Override model name (default from panel config: sd-fast)
--reasoning <LEVEL>        Reasoning effort: low | medium | high (default: low)
--fps <N>                  Video streaming FPS 1..30 (default: 8)
--window-title <TITLE>     Bind to a specific Win32 window (PrintWindow capture mode)
--proof-file <PATH>        Auto-stop once this JSON file reports verified=true
--save-frame <PATH.png>    Save the final captured frame on exit
--timeout <SECS>           Maximum runtime in seconds for headless or panel-only mode
--no-mic                   Disable microphone capture
--debug                    Enable full-lifecycle Debug recording (H.264, 48 kHz WAV & JSONL trace)
--debug-dir <DIR>          Custom output directory for Debug recordings (implies --debug)
--log <PATH>               Custom log file path
-h, --help                 Print CLI help
```

### 3. Debug Recording Mode

Enable full-lifecycle recording via `--debug` / `--debug-dir <DIR>`, or by toggling **Debug Recording** under **Session & Network Settings** in the Web panel. Recording writes asynchronously on a dedicated background thread with zero blocking on live streaming or input execution, creating a per-session directory `session_<YYYYMMDD_HHMMSS>_<id>/`:

| File | Description |
| --- | --- |
| `manifest.json` | Session metadata (model, FPS, video/screen geometry, timestamps, media stats, exit summary — **never contains tokens**) |
| `events.jsonl` | Timeline aligned by monotonic `t_ms`, NTP timestamps, and `video_frame_idx` (signaling summaries, raw `rtc.recv`/`rtc.send` JSON, cursor & results before/after every `cmd.exec`, `audio.sync`, periodic RTT stats) |
| `video.h264` | Exact Annex-B H.264 bitstream pushed to WebRTC (zero re-encoding, compact, identical to what the remote model sees) |
| `video_frames.jsonl` | Per-frame timestamp and byte-offset index (`frame_idx`, `t_ms`, `ntp_ms`, `byte_offset`, `is_idr`, `pli_replay`) |
| `audio.wav` | Standard 48 kHz mono 16-bit PCM WAV strictly aligned to the session timeline (zero-padded during silence, playable or ready for audio models) |

```powershell
# Enable Debug recording from the CLI
.\target\release\opendive.exe --debug --debug-dir D:\opendive_recordings

# Losslessly mux the recording into a playable MP4 with audio using FFmpeg
ffmpeg -r 8 -i video.h264 -i audio.wav -c:v copy -c:a aac -shortest session.mp4
```

### 4. End-to-End Verification Workbench

The repository includes a native Win32 interactive workbench at [scripts/e2e_workbench.py](scripts/e2e_workbench.py) to verify the full closed loop (*click generate → read dynamic text → type character by character → click submit & verify*):

```powershell
# Terminal 1: start the verification workbench
python scripts\e2e_workbench.py

# Terminal 2: run OpenDive to complete verification automatically
.\target\release\opendive.exe --headless --no-mic `
  --window-title "Skydive E2E Verification Workbench" `
  --proof-file scripts\skydive_e2e_proof.json `
  --timeout 55 `
  --prompt "Click [1] GENERATE CODE, read the generated SKY-XXXX code, type it into the white input box, click [2] SUBMIT, and stop once VERIFIED PASSED appears."
```

---

## Troubleshooting

- **`SkydiveRTC.dll` not found**: Make sure OpenAI Codex Desktop is installed, or set `SKYDIVE_RTC_DIR` to the directory containing `SkydiveRTC.dll`.
- **`ffmpeg.exe` not found**: Install FFmpeg (e.g., `winget install Gyan.FFmpeg`) and ensure it is on `PATH`, or set `FFMPEG_PATH`.
- **Authentication error (`HTTP 401`) or rate limit (`HTTP 429`)**: Open the local Web panel to click **Refresh Token**, enable auto-refresh, or import multiple Codex / CPA accounts with `failover` / `round_robin` enabled. If an account lacks a valid `refresh_token`, sign in again via Codex or re-export its CPA credentials.
- **Inspect detailed network and command logs**: Double-click the bottom status bar of the floating pill, expand the redacted diagnostic log section at the bottom of the Web panel, or open `opendive.log` next to `opendive.exe` (all `Bearer` tokens are redacted automatically).

---

## Acknowledgements

Inspired and supported by discussions on network troubleshooting, protocol analysis, and engineering sharing in the **[Linux DO community](https://linux.do/)**.

---

## Disclaimer & License

- OpenDive is an independent, community-developed experimental third-party client and is not affiliated with OpenAI. Use it only with accounts and devices you are authorized to access, and comply with OpenAI's Terms of Service.
- Released under the [MIT License](LICENSE).
