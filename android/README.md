# 字母跳动 Android 版

**字母跳动 Android 版** 将桌面端的原生打字上浮与微抖动效带到 Android 系统（API 26–35）：基于纯本地无障碍服务与超轻透明叠加层，在系统主流聊天、评论、AI 对话与搜索输入框中提供细腻跟手的字符上浮动画与严格隐私保护体验。

---

## 核心特性

- **1:1 桌面端动力学还原**：采用与桌面端一致的 `cubic-bezier(0.22, 1.0, 0.36, 1.0)` 五步牛顿迭代缓动曲线与阻尼微抖公式；默认动画时长 `220 ms`、上浮距离 `7.0 dp`、错峰延迟 `26 ms`。
- **纯净浅色 UI 与固定纯白兜底色调**：应用设置界面全程保持纯净浅色（`#FFFFFF`）视觉风格（不受系统深色模式反转影响）；API 30+ 支持局部屏幕取色防重影遮罩，在渐变或受保护页面统一回退为固定纯白（`#FFFFFF`）背景色调搭配深墨色（`#111827`）字符，专为微信、QQ、AI 对话等主流白色聊天输入框优化。
- **多应用 4 级渐进式光标定位引擎**：
  - **Tier 1（`native_extra_data`）**：通过 `EXTRA_DATA_TEXT_CHARACTER_LOCATION_KEY` 提取逐字屏幕坐标，自动识别并平移 OEM / WebView 局部坐标，支持部分命中时的相邻字符插值；对明确不支持逐字坐标的自绘框架（如 Flutter / Lynx / DeepSeek）自动跳过重试延迟，0 ms 直通下一级。
  - **Tier 2 / Tier 3（`static_layout_fallback`）**：基于真实 `StaticLayout` 排版（含纯 Kotlin 兜底排版器）与视口滚动锚定、智能单/多行垂直居中及选区下标兜底，精准适配微信、抖音评论区、DeepSeek（Flutter）、QQ、小红书、豆包、Kimi、WebView（含 XWeb/TBS）及 Jetpack Compose 输入框。
  - **全屏弹窗旁路（`FullscreenDetector`）**：在全屏视频或游戏上方呼出软键盘与半屏评论弹窗时，自动旁路全屏静默拦截，保证抖音等应用评论输入正常触发动效。
  - **Tier 4（`ime_anchor_fallback`）**：当无法解析可编辑节点（非密码框）但检测到软键盘顶部位置时，在键盘上方安全输入带内锚定展示，避免静默丢字。
- **字符与词组节制渲染**：常规逐字输入最多同时渲染 `3` 个活跃字符；中文输入法整词上屏最多同步上浮 `8` 个汉字，大段粘贴（`> 12` 字符）或换行/删除自动收敛清屏，高并发连打与并发事件队列下不漏字。
- **极致隐私安全**：
  - **绝不声明 `android.permission.INTERNET` 权限**，100% 纯本地离线运行、零网络请求、绝不记录或输出任何明文按键。
  - **密码框完全禁用动效**：检测到任何系统、原生或 WebView 密码输入框时，彻底禁用全部打字动效（不触发密文圆点 `●` 上浮动画，亦不使用输入法兜底锚点），绝不读取、记录或渲染任何密码内容；导入旧版配置也会自动归一化为禁用模式，并默认内置常见密码管理器与大型游戏包名黑名单。
- **开箱即用与快捷控制**：支持应用内实时打字动效试验场、4 套动效预设风格、刷新率性能档位（`120 / 60 / 30 FPS`）、快速设置磁贴（Quick Settings Tile）、常驻低打扰控制通知及本地 JSON 配置导出/导入。

---

## 使用说明

1. **安装应用**：安装 `dist/字母跳动-v0.1.1-android.apk`（`minSdk = 26`，目标 `Android 15 / API 35`，包名 `com.letterdance.android`）。
2. **开启无障碍服务**：
   - 打开 **字母跳动**，点击顶部卡片的「前往开启无障碍服务」，在系统「无障碍」设置中找到 **字母跳动** 并开启。
   - **应用内试验场**：未开启无障碍服务时，可直接在主界面「实时打字动效试验场」本地预览动效；开启全局无障碍服务后，试验场自动让位给系统级叠加层，避免双层重影。
3. **日常快捷控制**：
   - **快速设置磁贴 / 通知栏**：下拉通知栏或使用 Quick Settings 磁贴，可随时一键暂停/恢复或打开设置。
   - **预设风格与滑块**：支持「纯净上浮」「灵动微抖」「弹跳欢快」「柔和呼吸」预设，并可微调动画时长、上浮距离、水平/旋转抖动、错峰延迟、兜底字号、不透明度与性能档位（120 / 60 / 30 FPS）。
   - **应用黑名单与全屏保护**：在「管理应用黑名单」中按包名或已安装应用列表屏蔽特定 App；开启「全屏自动暂停」可在全屏游戏与视频播放时自动静默。
   - **配置备份**：通过「导出配置 JSON」与「导入配置 JSON」在本地备份或迁移个人调优参数。

---

## 从源码构建与测试

**环境要求**
- JDK 17（如 Eclipse Adoptium Temurin 17）
- Android SDK `platforms;android-35` 与 `build-tools;35.0.0`
- Gradle `8.11.1` Wrapper（仓库内置 `android/gradlew` / `android/gradlew.bat`）

**常用命令（在 `android/` 目录执行）**

```powershell
# 运行 JVM 单元测试（38 项单元测试）
.\gradlew.bat testDebugUnitTest

# 运行 Android Lint 检查
.\gradlew.bat lintDebug

# 构建签名 Release APK（开启 R8 混淆与资源压缩；若无 keystore.properties 则回退 debug 签名）
.\gradlew.bat assembleRelease

# 在已连接的设备 / 模拟器上运行 Instrumented 设备端测试（12 项跨应用兼容与叠加层测试）
.\gradlew.bat connectedDebugAndroidTest
```

构建产物位于 `android/app/build/outputs/apk/release/app-release.apk`，发布归档包位于 `dist/字母跳动-v0.1.1-android.apk`。
