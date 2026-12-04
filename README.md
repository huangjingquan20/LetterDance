# LetterDance

[English](#english) | [简体中文](#简体中文)

<p align="center">
  <img src="assets/demo.gif" alt="LetterDance Demo" width="680" />
</p>

---

## English

### What is LetterDance?

**LetterDance** is a lightweight, local-only Windows system tray utility that adds smooth, subtle rise-in and micro-jitter typing animations across virtually any application on your desktop — including browsers, chat apps, code editors, and document tools.

### What does it do?

- **System-Wide Native Typing Animation**: Captures and animates each newly typed character using the target app's own font, size, color, and theme, blending seamlessly with zero visual clutter.
- **Smooth English & Chinese Input Experience**: Animates English letters and Pinyin keystrokes character-by-character as you type, and rises an entire Chinese phrase smoothly together when committed.
- **Customizable Feel via System Tray**: Lives quietly in the Windows system tray, letting you adjust animation duration, float distance, horizontal jitter, and rotation jitter in real time, or pause/resume anytime.
- **Privacy-First & Zero Idle Overhead**: Runs 100% locally with no network access and no keystroke logging, protects password fields automatically, and stays at ~0% CPU when you are not typing.

### System Requirements

- **OS**: Windows 10 (64-bit, Version **1703** / Build 15063+; **2004** / Build 19041+ recommended) or Windows 11 (64-bit)
- **Graphics**: Any GPU or software rendering via Direct2D (no discrete GPU required)
- **Runtime**: Release builds statically link the C++ runtime (`+crt-static`). For older releases (e.g. `v0.1.1`) or dynamic builds, install [Visual C++ Redistributable 2015–2022 (x64)](https://aka.ms/vs/17/release/vc_redist.x64.exe) or run the environment script below.

### Usage

1. Go to [GitHub Releases](../../releases) and download either:
   - **`LetterDance-v*-windows-x64.exe`**: Standalone single-file executable (statically linked, double-click to run directly); or
   - **`LetterDance-v*-windows-x64.zip`**: Full archive containing `letter_dance.exe` plus `check-env.ps1` / `check-env.bat` environment repair scripts.
2. LetterDance starts minimized in the **Windows System Tray**:
   - **Left-click / Double-click tray icon**: Open the live **Settings** popup to tweak duration, rise distance, horizontal jitter, and rotation jitter (supports `Tab` navigation and `Esc` to close).
   - **Middle-click tray icon**: Quickly pause or resume typing animations.
   - **Right-click tray icon**: Toggle animation, open **Settings**, open **Environment Diagnostics & Repair (`环境自检与修复…`)**, switch Performance Tier, open `config.toml`, toggle Launch at Startup, or exit.
   - **Global Hotkey**: Press `Ctrl + Alt + Shift + K` anytime to pause or resume.
3. **Configuration**: Stored at `%APPDATA%\LetterDance\config.toml` by default (or place a `config.toml` next to `letter_dance.exe` for portable mode).

### Environment Check & One-Click Install Script

If `letter_dance.exe` does not start or shows no typing animation on a new PC, use either method:

1. **In-App Diagnostics (when tray icon is running)**:
   Right-click the tray icon -> **环境自检与修复…** to inspect missing prerequisites (Windows build, VC++ x64 runtime, `Zone.Identifier` lock, `WH_KEYBOARD_LL` hook signal count, COM/UIA/Direct2D status, remote desktop/fullscreen detection, and Admin UIPI isolation). Click the action button to one-click install/fix supported items, or follow the step-by-step manual guide on the right.
2. **Standalone Script (works even if the app cannot start yet)**:
   - **From the extracted Release ZIP**: Double-click `check-env.bat`, or run in PowerShell:
     ```powershell
     # Interactive check & guided install/fix
     powershell -ExecutionPolicy Bypass -File .\check-env.ps1

     # Auto-install/fix missing prerequisites (VC++ x64, unblock file, re-enable config)
     powershell -ExecutionPolicy Bypass -File .\check-env.ps1 -Install

     # Read-only check without modifying anything
     powershell -ExecutionPolicy Bypass -File .\check-env.ps1 -CheckOnly
     ```
   - **From a cloned repository**:
     ```powershell
     powershell -ExecutionPolicy Bypass -File .\scripts\check-env.ps1
     ```
   - **One-line PowerShell download & run (before or after downloading a Release)**:
     ```powershell
     irm https://raw.githubusercontent.com/huangjingquan20/LetterDance/master/scripts/check-env.ps1 -OutFile "$env:TEMP\check-env.ps1"; powershell -ExecutionPolicy Bypass -File "$env:TEMP\check-env.ps1"
     ```

### Troubleshooting (Launched With No Animation?)

- **Exit old tray instance before "Run as Administrator"**: A single-instance mutex causes an elevated launch to exit silently if an older tray instance (often hidden under `^`) is already running. Use **环境自检与修复… -> 以管理员身份重启** or exit the old tray icon first.
- **Test locally rather than via remote desktop**: `WDA_EXCLUDEFROMCAPTURE` hides the animation overlay from RDP, ToDesk, Sunlogin (向日葵), and screen-sharing streams while still showing it on the PC's local monitor.
- **Security software blocking keyboard hook**: Add `letter_dance.exe` to the whitelist/trust zone in Windows Security, 360, Huorong, or Defender, and check hook key counts in **环境自检与修复…**.
- **Subtle factory defaults**: Default animation parameters (`220ms`, `7.0px`) are intentionally subtle; click **设为清晰可见参数 (360ms/14px)** in **环境自检与修复…** or drag the sliders in **Settings**.

### Build from Source

**Prerequisites**
- Windows 10 / Windows 11 (x64)
- [Rust](https://www.rust-lang.org/tools/install) (`x86_64-pc-windows-msvc` toolchain + Visual Studio C++ Build Tools)

**Commands**

```powershell
# Clone the repository
git clone https://github.com/huangjingquan20/LetterDance.git
cd LetterDance

# Run unit tests
cargo test

# Build release executable
cargo build --release
```

The compiled executable will be at `target\release\letter_dance.exe`.

### License

Licensed under the [MIT License](LICENSE).

---

## 简体中文

### LetterDance 是什么？

**LetterDance** 是一款轻量级、纯本地运行的 Windows 系统托盘小工具，能够为系统内几乎所有软件（浏览器、聊天软件、代码编辑器、办公文档等）带来细腻丝滑的打字上浮与微抖动效。

### 有什么作用？

- **全系统原生文字上浮质感**：实时贴合目标软件自身的字体、字号、颜色与主题背景，让打字过程更具呼吸感与反馈感，不遮挡、不串行、无重影。
- **兼顾英文与中文输入法体验**：英文与中文拼音输入阶段逐字轻浮，确认中文词句上屏时整词同步轻轻浮起一次，输入过程流畅自然。
- **托盘常驻与即时手感微调**：常驻 Windows 系统托盘，支持随时开关动效，并可实时微调动画时长、上浮距离、水平微抖幅度与旋转角度，找到最顺手的打字节奏。
- **纯本地隐私安全与极低占用**：完全离线运行，不联网、不记录任何输入内容，自动保护密码输入框，未打字时近乎 0% CPU 占用。

### 运行环境要求

- **操作系统**：Windows 10（64 位，**1703 / Build 15063** 及以上；推荐 **2004 / Build 19041+**）或 Windows 11（64 位）
- **显卡需求**：核显与 Direct2D 软件渲染均可流畅运行，无需独立显卡
- **运行库**：新版 Release 已静态内置 C++ 运行库（`+crt-static`）；若运行 `v0.1.1` 等早期版本，请安装 [Visual C++ 2015–2022 (x64) 运行库](https://aka.ms/vs/17/release/vc_redist.x64.exe) 或运行下方自检安装脚本

### 使用方法

1. 前往 [GitHub Releases](../../releases) 下载任一格式：
   - **`LetterDance-v*-windows-x64.exe`**：独立单文件版（已静态内置运行库，下载后直接双击即可运行）；
   - **`LetterDance-v*-windows-x64.zip`**：完整压缩包（内含 `letter_dance.exe` 以及 `check-env.ps1` / `check-env.bat` 环境检查与一键安装脚本）。
2. 启动后程序将常驻在 **Windows 系统托盘** 中：
   - **左键单击 / 双击托盘图标**：打开实时**参数设置**浮窗，可即时拖动滑块调节动画时长、上浮距离、水平微抖幅度与旋转角度（支持 `Tab` 切换焦点、`Esc` 关闭）。
   - **中键单击托盘图标**：快速暂停或恢复动效。
   - **右键托盘图标**：打开完整菜单，可开关动效、打开**参数设置…**、打开**环境自检与修复…**、切换性能档位、打开 `config.toml` 配置文件、设置开机自启或退出程序。
   - **全局快捷键**：随时按 `Ctrl + Alt + Shift + K` 一键暂停或恢复动效。
3. **配置文件**：默认保存于 `%APPDATA%\LetterDance\config.toml`（若在 `letter_dance.exe` 同级目录放置 `config.toml`，将自动启用便携模式）。

### 环境检查与一键安装脚本

当程序在新电脑上无法启动、或启动后打字没有任何动效时，可使用以下两种方式排查与安装依赖：

1. **软件内托盘右键自检（推荐）**：
   右键点击系统托盘图标 -> **环境自检与修复…**，即可逐项查看缺失的运行条件（Windows 版本/架构、VC++ x64 运行库、下载安全锁定、全局键盘钩子按键计数、COM/UIA/Direct2D 就绪状态、远程桌面/全屏静默及管理员权限隔离）。支持点击下方按钮**一键安装或修复**；对系统策略或第三方安全软件等无法自动处理的项目，右侧也会给出具体的手动操作步骤。
2. **独立检查与安装脚本（exe 完全打不开时也可运行）**：
   - **Release 压缩包解压目录内**：直接双击 `check-env.bat`，或在 PowerShell 中运行：
     ```powershell
     # 交互式环境检查与引导安装/修复
     powershell -ExecutionPolicy Bypass -File .\check-env.ps1

     # 自动安装缺少的 VC++ x64 运行库、解除安全锁定并恢复暂停配置
     powershell -ExecutionPolicy Bypass -File .\check-env.ps1 -Install

     # 仅只读检查环境，不做任何修改
     powershell -ExecutionPolicy Bypass -File .\check-env.ps1 -CheckOnly
     ```
   - **源码仓库目录内**：
     ```powershell
     powershell -ExecutionPolicy Bypass -File .\scripts\check-env.ps1
     ```
   - **在线一键下载并检查本机环境**（适合发给朋友直接运行）：
     ```powershell
     irm https://raw.githubusercontent.com/huangjingquan20/LetterDance/master/scripts/check-env.ps1 -OutFile "$env:TEMP\check-env.ps1"; powershell -ExecutionPolicy Bypass -File "$env:TEMP\check-env.ps1"
     ```

### 常见问题排查（启动了但没有动效？）

- **先退出旧实例再“以管理员身份运行”**：若右下角托盘（含 `^` 折叠区）里已经运行着普通版实例，直接右键 `.exe` 点“以管理员身份运行”会因单实例互斥锁而静默退出。请改用托盘右键 **环境自检与修复… -> 以管理员身份重启**，或先退出旧图标再启动。
- **在本地实体屏幕上测试，勿只看远程协助画面**：浮层启用了 `WDA_EXCLUDEFROMCAPTURE` 防重影/防截屏保护，通过 RDP 远程桌面、ToDesk、向日葵或屏幕共享看到的画面中浮层是隐形的，但被控电脑本机屏幕上正常可见。
- **排查安全软件/反作弊拦截**：部分电脑上的 360、火绒、电脑管家、Defender 或网游反作弊会拦截全局键盘钩子 `WH_KEYBOARD_LL`（即便管理员运行也可能被拦）。请在 **环境自检与修复…** 中先确认在记事本敲字后“物理按键信号”计数是否增长，若为 `0` 请将 `letter_dance.exe` 加入安全软件信任区。
- **出厂默认幅度较轻**：默认 `220ms / 7.0px` 非常轻微；可在 **环境自检与修复…** 中点击 **设为清晰可见参数 (360ms/14px)** 或左键托盘调大参数。

### 从源码编译

**环境要求**
- Windows 10 / Windows 11 (x64)
- [Rust](https://www.rust-lang.org/tools/install)（`x86_64-pc-windows-msvc` 工具链及 Visual Studio C++ 生成工具）

**编译步骤**

```powershell
# 克隆仓库
git clone https://github.com/huangjingquan20/LetterDance.git
cd LetterDance

# 运行单元测试
cargo test

# 编译 Release 版本
cargo build --release
```

编译完成后，可执行文件位于 `target\release\letter_dance.exe`。

### 开源协议

本项目基于 [MIT 协议](LICENSE) 开源。
