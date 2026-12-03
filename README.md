# LetterDance

一款轻量级、纯本地运行的 Windows 系统托盘小工具（Rust + 原生 Win32 + Direct2D/DirectWrite + UI Automation / MSAA），1:1 复刻极简原生打字字形上浮质感。

## 核心特性

- **单一原生上浮质感（开箱即用）**：
  - 严格复刻 `220ms`、`cubic-bezier(0.22, 1, 0.36, 1)`、`translateY(+7px -> 0px)`、`opacity: 0 -> 1` 与中文整词 `26ms` 错峰浮入。
  - **严格限制最多渲染 3 个字符（当前新字 + 前 2 个字符）**：任何时刻仅对最新的 3 个字开启遮罩与上浮，避免长行或连打导致的残留与错位，性能极轻。
  - **轻量参数设置小窗**：左键单击系统托盘图标（或右键选择「参数设置…」），仅提供 **动画时长**、**上浮距离**、**水平抖动幅度**、**旋转抖动角度** 4 项滑块调节与「恢复默认」，拖动即刻生效。
  - **Edge / Chromium 深度兼容**：融合 MSAA `OBJID_CARET` + UIA `TextPattern2` / `ValuePattern` + 光标位移条带抓屏切分。
- **纯本地、零隐私记录**：不联网、不保存、不打印任何用户输入字符；密码框（UIA `IsPassword` + Win32 `ES_PASSWORD`）严禁读取文本。
- **0% 空闲 CPU 占用**：无存活粒子时自动隐藏浮层并阻塞于 `GetMessageW` 零轮询休眠。

## 编译与运行

```powershell
cargo test
cargo build --release
```

生成产物位于 `target\release\letter_dance.exe`。
