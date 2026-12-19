# OpenDive

[![Rust](https://img.shields.io/badge/Rust-2021-orange.svg)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/Platform-Windows%20x64-0078D6.svg)](https://www.microsoft.com/windows)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)
[![Linux DO](https://img.shields.io/badge/Community-Linux%20DO-2563EB.svg)](https://linux.do/)

**OpenDive**（二进制名 `skydive-rs`）是一款用纯 Rust 编写的高性能 Windows 桌面替代客户端，面向 OpenAI Skydive 实时屏幕视觉与语音计算机操控（Computer-Use）协议，直接复用本地 **Codex 账号体系**（`~/.codex/auth.json`），编译后单文件体积约 **4 MB**。

> **为什么需要 OpenDive？**  
> 官方 Windows 版 `Skydive.exe` 存在若干已知网络层问题（启动时剥离代理环境变量、底层 `FoundationNetworking` + Windows Schannel 忽略系统代理并容易在代理/TUN 环境下触发 TLS 重协商失败、无重试且吞掉全部报错仅显示 `Couldn't connect to Skydive`、无本地诊断日志）。OpenDive 使用 `rustls` + `HTTP/2` 重写了信令层与全套交互客户端，让 Codex 可用的网络环境同样能够稳定、低延迟地连接并运行 Skydive。

---

## 核心特性

- **内置本地 Web 管理面板（CPA 风格多账号池）**
  - 启动浮窗时自动在 `http://127.0.0.1:17891` 启动纯 Rust 内嵌管理面板（零外部依赖、仅限本机回环访问、前端绝不回显明文 Token）。
  - **CPA 订阅无缝导入**：支持拖拽/多选上传 `codex-*.json` 与 `auth.json`、直接粘贴单个/数组/NDJSON，以及一键扫描本机 `~/.codex/auth.json`、`~/.cli-proxy-api/` 或自定义目录（自动过滤非 Codex 通道）。
  - **实时订阅额度查询**：调用 `chatgpt.com/backend-api/wham/usage` 直观展示每个账号的 **5 小时 / 7 天额度使用率进度条与重置倒计时**。
  - **自动 OAuth 续期与故障切换**：支持 `refresh_token` 轮换续期，以及 `failover`（默认优先，遇 429 限流冷却 15 分钟并自动切下一个账号）、`round_robin`（轮询）、`pinned`（锁定主账号）三种调度策略。
  - **热生效配置**：模型、推理强度、帧率、代理覆盖、默认开麦开关均可在面板中实时调整并持久化到 `%APPDATA%\OpenDive\`。
- **极简置顶胶囊浮窗（截屏隐身）**
  - 纯 Rust 2D SDF 预乘 ARGB 抗锯齿渲染（`UpdateLayeredWindow`），无重型 WebView/Electron 运行时开销。
  - 原生 Win32 无边框 `EDIT` 输入框，完整支持中英文输入法（IME）、粘贴、回车启动及运行中实时文字纠偏（`input.text.append`）。
  - 点击浮窗右侧**滑块设置图标**（或右键浮窗）一键在浏览器打开本地管理面板。
  - 自动开启 `WDA_EXCLUDEFROMCAPTURE`，浮窗自身不会出现在推流画面中，避免模型误点浮窗。
  - 实时显示 AI 语音/文字反馈（`ink` / `label` / `confirm`）、连接 RTT 延迟与错误原因，一键 `Retry`，双击底部状态栏直接打开本地诊断日志。
- **高可靠 `rustls` HTTP/2 信令**
  - 自动读取 `HTTPS_PROXY` / `ALL_PROXY` / `HTTP_PROXY` 及 Windows WinINet 系统代理注册表。
  - 直连强制 IPv4 绑定避免 Fake-IP TUN / IPv6 黑洞卡顿；支持本地代理 150 ms TCP 探测、3.5 s 快速故障切换与 HTTP/1.1 回退。
  - 完整输出 `Error::source()` 错误链（自动对 `Bearer` 令牌脱敏）。
- **低延迟实时音视频流**
  - **视频**：原生 Win32 GDI 桌面采集（及用于自动化测试的 `PrintWindow` 窗口采集）→ 常驻 `ffmpeg` H.264 Baseline 零延迟编码 → `SkydiveRTC.dll`，完整响应 RTCP PLI 与 `inspect` 关键帧请求。
  - **语音**：Win32 `WaveIn` 48 kHz 单声道 16-bit PCM 采集，严格采用 `8 × 960` 采样（20 ms）FIFO 环形队列，精确对齐 `skydive_rtc_audio_v2` 的 `int16` 采样计数 ABI，支持随时开麦/静音与实时音量脉冲动画。
- **完整 `computer.commands` 执行引擎**
  - 流式 `begin` / `delta` / `ready` / `cancelled` 指令聚合器与 NTP 毫秒时间戳闭环回传（`computer.command.results`）。
  - 支持 `move`、`click`、`double_click`、`right_click`、`middle_click`、`drag`、`scroll`、`text`（完整 UTF-16 Unicode 含中文）、`press`、`hotkey`、`hold`、`release`、`sleep`、`wait`、`inspect`、`confirm`、`stop` / `hangup` / `task.finish`、`ink` / `label` 等全套协议指令。

---

## 目录结构

```text
OpenDive/
├── Cargo.toml
├── LICENSE
├── README.md
├── scripts/
│   └── e2e_workbench.py       # 原生 Win32 端到端闭环验证工作台
└── src/
    ├── main.rs                # CLI 参数解析与 GUI / Headless 入口
    ├── core/
    │   ├── accounts.rs        # CPA/Codex 多账号池、JSON 导入、OAuth 续期、实时额度检测与故障切换
    │   ├── auth.rs            # ~/.codex/auth.json 加载与 JWT Claims 解析
    │   ├── logx.rs            # 自动脱敏（Bearer Redaction）的 UTF-8 日志器
    │   ├── proxy.rs           # 环境变量与 Windows WinINet 注册表代理探测
    │   └── session.rs         # 异步会话编排（WebRTC / 音视频 / 指令执行线程 / 429 自动切换）
    ├── net/
    │   ├── rtc.rs             # 官方 SkydiveRTC.dll 安全封装（自动定位 Appx 包）
    │   └── signaling.rs       # rustls HTTP/2 信令客户端与快速故障切换
    ├── media/
    │   ├── audio.rs           # 48 kHz 单声道 PCM16 FIFO 麦克风实时推流
    │   └── capture.rs         # 桌面/窗口采集 + ffmpeg H.264 管道 + 零依赖 PNG 导出
    ├── input/
    │   ├── protocol.rs        # computer.commands 流式聚合器与 NTP 结果构造
    │   ├── keymap.rs          # Windows 虚拟键映射与 SendInput / 子窗口命中
    │   └── executor.rs        # 完整桌面键鼠/滚动/文本/注释执行引擎
    ├── platform/
    │   └── win32.rs           # 零冗余 Win32 FFI 声明
    ├── ui/
    │   ├── mod.rs             # 置顶浮窗生命周期、拖拽、IME 子类化、面板入口与事件循环
    │   └── render.rs          # 纯 Rust 2D SDF 光栅化与 GDI 亮度蒙版文字渲染
    └── web/
        ├── mod.rs             # 零依赖 127.0.0.1 HTTP/1.1 管理后端（Host/Origin 防重绑定校验）
        └── panel.html         # 内嵌单页 Web 管理面板（亮暗自适应、CPA 导入、额度进度条）
```

---

## 运行环境要求

1. **操作系统**：Windows 10 / 11（x64）。
2. **Codex 账号凭证**：已登录 Codex CLI 或 Codex 桌面版，存在 `%USERPROFILE%\.codex\auth.json`（或通过 `CODEX_HOME` 环境变量指定目录）。
3. **WebRTC 运行时**：已安装 OpenAI Codex 桌面版（程序会自动通过 `Get-AppxPackage OpenAI.Codex` 定位 `SkydiveRTC.dll`，也可手动设置 `SKYDIVE_RTC_DIR` 或将相关 DLL 放在可执行文件同目录）。
4. **FFmpeg**：系统 `PATH` 中包含 `ffmpeg.exe`，或将其放在可执行文件同目录，或通过 `FFMPEG_PATH` 环境变量指定路径。

---

## 编译与测试

已在 Rust `stable-x86_64-pc-windows-gnu`（MinGW-w64）工具链下完成验证（同样支持 MSVC 工具链）：

```powershell
# 代码格式与静态检查（零警告）
cargo fmt --check
cargo clippy --all-targets -- -D warnings

# 运行单元测试
cargo test

# 编译优化后的单文件发布版（约 4 MB）
cargo build --release
```

编译产物位于 `target\release\skydive-rs.exe`。

---

## 使用说明

### 1. 浮窗交互模式（默认）

直接双击运行 `target\release\skydive-rs.exe`：

| 操作 | 功能 |
| --- | --- |
| 输入任务后按 **Enter** 或点击深色圆形按钮 | 启动实时屏幕 + 语音会话 |
| 会话运行中继续输入文字并按 **Enter** | 发送实时纠偏指令（`input.text.append`） |
| 点击麦克风按钮 | 随时切换开麦 / 静音（实时音量脉冲反馈） |
| 点击滑块图标或右键浮窗 | 在浏览器打开内置本地 Web 管理面板（`127.0.0.1:17891`） |
| 按 **Esc** | 清空输入框；输入框为空时停止当前会话 |
| 拖动胶囊空白区域 | 自由移动置顶浮窗位置 |
| 点击 `Retry` 按钮 | 使用原任务重试连接 |
| **双击底部状态栏** | 用记事本打开完整运行日志 `skydive-rs.log` |
| 点击右上角 `×` | 停止会话并退出程序 |

### 2. 无头命令行模式（自动化 / 脚本）

```powershell
.\target\release\skydive-rs.exe --headless --prompt "打开记事本并输入 Hello" --timeout 30
```

常用参数：

```text
--panel                    启动时自动在浏览器打开内置 Web 管理面板
--panel-only               仅运行本地 Web 管理面板（不启动浮窗）
--panel-port <PORT>        指定管理面板本机端口（默认: 17891）
--headless                 无浮窗模式运行并在结束时输出 JSON 统计摘要
--prompt <TEXT>            初始任务指令
--model <MODEL>            模型名称（默认: sd-fast）
--reasoning <LEVEL>        推理强度 low | medium | high（默认: low）
--fps <N>                  推流帧率（默认: 8）
--window-title <TITLE>     绑定指定 Win32 窗口（PrintWindow 模式）
--proof-file <PATH>        监测到 JSON 中 verified=true 时自动收尾
--save-frame <PATH.png>    保存结束时的最后一帧截图
--timeout <SECS>           无头模式最大运行时长（秒）
--no-mic                   禁用麦克风采集
--log <PATH>               自定义日志文件路径
```

### 3. 端到端闭环测试工作台

仓库自带原生 Win32 交互式验证工作台 [scripts/e2e_workbench.py](scripts/e2e_workbench.py)，可自动验证「点击生成随机码 → 识别屏幕动态文本 → 逐字符键入 → 点击提交校验」完整闭环：

```powershell
# 终端 1：启动验证工作台
python scripts\e2e_workbench.py

# 终端 2：运行 OpenDive 自动完成校验
.\target\release\skydive-rs.exe --headless --no-mic `
  --window-title "Skydive E2E Verification Workbench" `
  --proof-file scripts\skydive_e2e_proof.json `
  --timeout 55 `
  --prompt "Click [1] GENERATE CODE, read the generated SKY-XXXX code, type it into the white input box, click [2] SUBMIT, and stop once VERIFIED PASSED appears."
```

---

## 常见问题排查

- **提示找不到 `SkydiveRTC.dll`**：请确认已安装 OpenAI Codex 桌面版，或设置环境变量 `SKYDIVE_RTC_DIR` 指向包含 `SkydiveRTC.dll` 的目录。
- **提示找不到 `ffmpeg.exe`**：安装 FFmpeg（如 `winget install Gyan.FFmpeg`）并确保其在 `PATH` 中，或设置 `FFMPEG_PATH`。
- **提示认证失败（HTTP 401）**：重新登录本地 Codex 客户端刷新 `~/.codex/auth.json` 中的 `access_token`。
- **查看详细网络与指令日志**：直接双击浮窗底部状态栏，或查看可执行文件同目录的 `skydive-rs.log`（所有 `Bearer` 令牌已自动脱敏）。

---

## 社区致谢

本项目在网络排障思路、客户端协议分析与分享实践上获得了 **[Linux DO 社区](https://linux.do/)** 的启发与支持。诚挚认可并推荐真诚、友善、团结、专业的技术交流社区 —— **[Linux DO](https://linux.do/)**。

---

## 免责声明与许可

- 本项目为社区独立开发的第三方实验性客户端，与 OpenAI 无任何官方关联；请仅在本人合法授权的账号与设备上使用，并遵守 OpenAI 服务条款。
- 本项目基于 [MIT License](LICENSE) 开源。
