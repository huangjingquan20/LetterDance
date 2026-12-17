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
- **Smooth English & Chinese Input Experience**: Animations require a verified insertion point. Inline composition can animate as you type. For a separate candidate window, animation waits for text to appear in the editor. Password fields are skipped.
- **Customizable Feel via System Tray**: Lives quietly in the Windows system tray, letting you adjust animation duration, float distance, horizontal jitter, and rotation jitter in real time, or pause/resume anytime.
- **Privacy-First & Zero Idle Overhead**: Runs 100% locally with no network access and no keystroke logging, protects password fields automatically, and stays at ~0% CPU when you are not typing.

### System Requirements

- **OS**: Windows 10 (64-bit, Version **1703** / Build 15063+; **2004** / Build 19041+ recommended) or Windows 11 (64-bit)
- **Graphics**: Any GPU or built-in Windows display output (no discrete GPU required)
- **Zero External Dependencies**: All releases are statically compiled (`+crt-static`). **End users do NOT need to install VC++ Redistributable, Rust, Visual Studio, or any runtime environment** — just install and type!

### Usage

1. Go to [GitHub Releases](../../releases) and download any of the three formats:
   - **`LetterDance-v*-windows-x64-Setup.exe` (Recommended)**: Standard Windows installer (no admin required). Creates shortcuts, finishes cleanly, and automatically launches a ready-to-type **Playground & Settings** window so you can see animations immediately.
   - **`LetterDance-v*-windows-x64.exe`**: Standalone single-file executable (zero dependencies, double-click to run).
   - **`LetterDance-v*-windows-x64.zip`**: Portable green archive containing `letter_dance.exe` and a self-contained `config.toml` (extract and double-click to run, no terminal or installation needed).
2. **Instant Experience & System Tray**:
   - **Manual Launch / Shortcut / Re-opening**: Always opens the **Settings & Typing Playground** window immediately with your cursor ready to test typing; closing the window keeps LetterDance running quietly in the system tray (while **Launch at Startup** automatically starts minimized in the tray via `--autostart`).
   - **Left-click / Double-click tray icon**: Open **Settings & Typing Playground** to preview typing or tweak duration, rise distance, horizontal jitter, and rotation jitter (`Tab` / `Esc` supported).
   - **Middle-click tray icon**: Quickly pause or resume typing animations.
   - **Right-click tray icon**: Toggle animation, open **Settings & Typing Playground (`参数设置与试打体验…`)**, open **Status & Diagnostics (`运行状态与故障诊断…`)**, switch Performance Tier, open `config.toml`, toggle Launch at Startup, or exit.
   - **Global Hotkey**: Press `Ctrl + Alt + Shift + K` anytime to pause or resume.
3. **Configuration**: Stored at `%APPDATA%\LetterDance\config.toml` by default (or place a `config.toml` next to `letter_dance.exe` for portable mode).

### Built-In 5-Stage Diagnostics (Optional Troubleshooting)

No environment setup is required to use LetterDance. If animations do not appear inside a specific third-party app on your PC, right-click the tray icon -> **运行状态与故障诊断…** (`Status & Diagnostics`):
- Shows real, verified pipeline counters: physical keys hooked -> locator events (vs. fullscreen/blacklist/no-caret blocks) -> animation batches -> Direct2D frames rendered.
- One-click toggles for **remote desktop / screen-recording visibility** (`ToDesk` / `Sunlogin` / `RDP`), **fullscreen false-positive bypass**, and **Windows SmartScreen unblock**.

### Troubleshooting (Special Cases)

- **Remote Desktop / ToDesk / Sunlogin**: By default, `WDA_EXCLUDEFROMCAPTURE` hides the overlay from remote streams while showing it on the PC's physical screen. Click **允许远程/录屏画面显示动效** in the diagnostics panel (or set `allow_screen_capture = true` in `config.toml`) to make it visible remotely too.
- **Security software blocking keyboard hook**: Add `letter_dance.exe` to the trust/whitelist in Windows Security, 360, Huorong, or Defender if the diagnostic panel reports `0` physical keys while typing.
- **Elevated / Admin windows**: If typing inside an "As Administrator" terminal/editor does nothing due to Windows UIPI, click **以管理员身份重启** inside the diagnostics panel.

### Build from Source (Developers Only — Regular Users Skip This Section)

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
cargo build --release --target x86_64-pc-windows-msvc

# Or build verified Windows x64 Setup.exe + Portable ZIP + Standalone EXE into dist/
powershell -ExecutionPolicy Bypass -File scripts/build-release.ps1
```

The compiled executable will be at `target\x86_64-pc-windows-msvc\release\letter_dance.exe`, and packaged release artifacts will be in `dist\`.

### License

Licensed under the [MIT License](LICENSE).

---

## 简体中文

### LetterDance 是什么？

**LetterDance** 是一款轻量级、纯本地运行的 Windows 系统托盘小工具，能够为系统内几乎所有软件（浏览器、聊天软件、代码编辑器、办公文档等）带来细腻丝滑的打字上浮与微抖动效。

### 有什么作用？

- **全系统原生文字上浮质感**：实时贴合目标软件自身的字体、字号、颜色与主题背景，让打字过程更具呼吸感与反馈感，不遮挡、不串行、无重影。
- **兼顾英文与中文输入法体验**：确认插入点后才播放动画。支持行内组词时逐字上浮。独立候选窗中的文字不触发动画，选词上屏后再定位新文字。密码框始终静默。
- **托盘常驻与即时手感微调**：常驻 Windows 系统托盘，支持随时开关动效，并可实时微调动画时长、上浮距离、水平微抖幅度与旋转角度，找到最顺手的打字节奏。
- **纯本地隐私安全与极低占用**：完全离线运行，不联网、不记录任何输入内容，自动保护密码输入框，未打字时近乎 0% CPU 占用。

### 运行环境要求

- **操作系统**：Windows 10（64 位，**1703 / Build 15063** 及以上；推荐 **2004 / Build 19041+**）或 Windows 11（64 位）
- **显卡需求**：系统内置图形输出或任意核显即可流畅运行，无需独立显卡
- **零外部依赖**：安装包与发布程序均已静态内置全部运行库（`+crt-static`），**普通用户无需安装 VC++ 运行库、Rust 或 Visual Studio 等任何环境，安装后即可直接使用！**

### 使用方法

1. 前往 [GitHub Releases](../../releases) 下载任一版本：
   - **`LetterDance-v*-windows-x64-Setup.exe`（推荐，安装即用）**：标准 Windows 安装程序（免管理员权限，支持创建桌面快捷方式与开机自启、支持 Windows 应用列表标准卸载），安装完成后会自动打开**「参数设置与试打体验」**窗口，无需配置环境直接打字就能看到效果！
   - **`LetterDance-v*-windows-x64.exe`**：免安装绿色单文件版（同样零依赖，双击即用）。
   - **`LetterDance-v*-windows-x64.zip`**：免安装绿色便携压缩包（内含 `letter_dance.exe` 与默认 `config.toml`，解压后直接双击运行，无需终端或安装）。
2. **上手体验与托盘操作**：
   - **任何手动双击或快捷方式打开**：都会立即弹出**参数设置与试打体验**窗口，光标直接落在试打框内，敲几个字即可确认生效；关闭窗口后程序常驻桌面右下角系统托盘（通过「开机自动启动」随系统登录时会直接静默进入托盘）。
   - **左键单击 / 双击托盘图标**：打开参数设置与试打体验窗，实时调节动画时长、上浮距离、水平微抖幅度与旋转角度（支持 `Tab` 切换焦点、`Esc` 关闭）。
   - **中键单击托盘图标**：快速暂停或恢复动效。
   - **右键托盘图标**：开关动效、打开**参数设置与试打体验…**、打开**运行状态与故障诊断…**、切换性能档位、打开 `config.toml`、设置开机自启或退出程序。
   - **全局快捷键**：随时按 `Ctrl + Alt + Shift + K` 一键暂停或恢复动效。
3. **配置文件**：默认保存于 `%APPDATA%\LetterDance\config.toml`（若在 `letter_dance.exe` 同级目录放置 `config.toml`，将自动启用便携模式）。

### 运行状态与 5 阶段真实诊断（可选排查）

正常安装后即可直接使用，不需要安装任何运行库或脚本。若仅在个别第三方软件里没看到动效，可右键托盘图标 -> **运行状态与故障诊断…**：
- 实时统计并核实 **物理按键捕获 -> 定位拦截判断 -> 光标坐标提取 -> 动画批次触发 -> Direct2D 桌面渲染** 5 阶段真实计数，不再“报喜不报忧”。
- 支持一键开启**远程协助/录屏可见**（适配 ToDesk / 向日葵 / RDP 远程画面）、**解除全屏误判**与**解除下载安全锁定**。

（正常用户只需直接双击 `letter_dance.exe` 并使用内置图形化诊断窗口，无需任何命令行脚本。）

### 常见问题说明

- **使用 ToDesk / 向日葵 / 远程桌面帮朋友查看没看到动效**：程序默认开启 `WDA_EXCLUDEFROMCAPTURE` 防截屏隔离，因此远程端画面里会隐身而本机实体屏幕可见；在**运行状态与故障诊断…**中点击**允许远程/录屏画面显示动效**（或在 `config.toml` 设置 `allow_screen_capture = true`）即可让远程端同步看到。
- **部分游戏或高权限管理员窗口没动画**：如仅在以管理员身份运行的终端/编辑器里无动效，请在诊断窗点击**以管理员身份重启**；如被 360 / 火绒 / 电脑管家拦截全局键盘钩子，请将 `letter_dance.exe` 加入安全软件信任区。

### 从源码编译（仅限开发者二次开发，普通用户无需查看或安装下列工具）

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
cargo build --release --target x86_64-pc-windows-msvc

# 或一键构建并校验 Windows x64 安装包 (Setup.exe) + 便携版 ZIP 到 dist\
powershell -ExecutionPolicy Bypass -File scripts/build-release.ps1
```

编译完成后，可执行文件位于 `target\x86_64-pc-windows-msvc\release\letter_dance.exe`，正式安装包与便携版位于 `dist\` 目录。

### 开源协议

本项目基于 [MIT 协议](LICENSE) 开源。
