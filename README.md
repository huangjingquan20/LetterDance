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

### Usage

1. Download the latest `LetterDance-v*-windows-x64.zip` from [GitHub Releases](../../releases), extract it, and double-click `letter_dance.exe`.
2. LetterDance starts minimized in the **Windows System Tray**:
   - **Left-click / Double-click tray icon**: Open the live **Settings** popup to tweak duration, rise distance, horizontal jitter, and rotation jitter (supports `Tab` navigation and `Esc` to close).
   - **Middle-click tray icon**: Quickly pause or resume typing animations.
   - **Right-click tray icon**: Toggle animation, open Settings, open `config.toml`, toggle Launch at Startup, or exit.
   - **Global Hotkey**: Press `Ctrl + Alt + Shift + K` anytime to pause or resume.
3. **Configuration**: Stored at `%APPDATA%\LetterDance\config.toml` by default (or place a `config.toml` next to `letter_dance.exe` for portable mode).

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

### 使用方法

1. 前往 [GitHub Releases](../../releases) 下载最新的 `LetterDance-v*-windows-x64.zip`，解压后双击运行 `letter_dance.exe`。
2. 启动后程序将常驻在 **Windows 系统托盘** 中：
   - **左键单击 / 双击托盘图标**：打开实时**参数设置**浮窗，可即时拖动滑块调节动画时长、上浮距离、水平微抖幅度与旋转角度（支持 `Tab` 切换焦点、`Esc` 关闭）。
   - **中键单击托盘图标**：快速暂停或恢复动效。
   - **右键托盘图标**：打开完整菜单，可开关动效、打开参数设置、打开 `config.toml` 配置文件、设置开机自启或退出程序。
   - **全局快捷键**：随时按 `Ctrl + Alt + Shift + K` 一键暂停或恢复动效。
3. **配置文件**：默认保存于 `%APPDATA%\LetterDance\config.toml`（若在 `letter_dance.exe` 同级目录放置 `config.toml`，将自动启用便携模式）。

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
