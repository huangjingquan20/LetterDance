//! 配置持久化、运行时参数与开机自启管理模块。
//!
//! 绝不联网、绝不上传任何用户数据；配置仅保存在本地 `config.toml`。

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
#[cfg(windows)]
use windows::core::{w, PCWSTR};
#[cfg(windows)]
use windows::Win32::System::Registry::{
    RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY_CURRENT_USER,
    KEY_READ, KEY_WRITE, REG_SZ,
};

#[cfg(windows)]
use crate::win_raii::OwnedRegKey;

#[cfg(windows)]
const RUN_SUBKEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
#[cfg(windows)]
const RUN_VALUE_NAME: PCWSTR = w!("LetterDance");
const CURRENT_CONFIG_VERSION: u32 = 6;

/// 常规英文/拼音逐字输入时严格限制同时渲染的最多字符数：当前新字 + 前 2 个字符 = 共 3 个。
pub const MAX_CONCURRENT_GLYPHS: usize = 3;

/// 中文输入法将拼音一次性转为多字中文词句时，整词同步一起上浮允许的最大字符数。
pub const MAX_IME_COMMIT_GLYPHS: usize = 8;

/// 渲染性能档位（控制动画刷新帧率）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerformanceTier {
    /// 高刷新率：目标 120 FPS。
    High,
    /// 均衡模式：目标 60 FPS。
    Balanced,
    /// 省电模式：目标 30 FPS。
    Eco,
}

impl PerformanceTier {
    pub fn frame_interval_ms(self) -> u32 {
        match self {
            PerformanceTier::High => 8,
            PerformanceTier::Balanced => 16,
            PerformanceTier::Eco => 33,
        }
    }
}

fn default_legacy_version() -> u32 {
    1
}

/// 全局配置结构（对应 `config.toml`，`serde(default)` 自动兼容忽略旧版多出的 `style` 等字段）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// 配置版本号；低于 `4` 的旧版配置加载时自动迁移至单一原生上浮默认参数。
    #[serde(default = "default_legacy_version")]
    pub config_version: u32,
    /// 是否启用全局打字动效。
    pub enabled: bool,
    /// 性能档位。
    pub performance_tier: PerformanceTier,
    /// 单字符动画持续时间（毫秒，默认 `220`，对应 `0.22s`）。
    pub duration_ms: u32,
    /// 上浮初始偏移距离（像素，默认 `7.0`，对应 `translate3d(0, 7px, 0)`）。
    pub float_distance: f32,
    /// 水平微抖初始振幅（像素，默认 `0.0` 纯净上浮，可调 `0.0 ~ 10.0`）。
    pub jitter_amplitude: f32,
    /// 旋转微抖最大角度（度，默认 `0.0` 纯净上浮，可调 `0.0 ~ 15.0`）。
    pub jitter_rotation_deg: f32,
    /// 一次整词上屏或连续插入多字时的错峰步进延迟（毫秒，默认 `26`）。
    pub stagger_ms: u32,
    /// 是否启用底层原字背景遮罩（彻底消除重影，默认 `true`）。
    pub enable_bg_mask: bool,
    /// 是否允许远程桌面/录屏软件捕获浮层（默认 `false` 保持防自捕双保险；开启后切换为 `WDA_NONE` 使 ToDesk/向日葵/OBS 可见）。
    pub allow_screen_capture: bool,
    /// 兜底 DirectWrite 渲染字体族名称（仅无法提取屏幕原生像素时使用）。
    pub font_family: String,
    /// 兜底字符基础字号。
    pub font_size: f32,
    /// 兜底文字主色调十六进制（`#RRGGBB`）。
    pub primary_color: String,
    /// 总体最大不透明度（`0.1 ~ 1.0`，默认 `1.0` 保证与原字 1:1 衔接）。
    pub opacity: f32,
    /// 中文输入法组词阶段是否也触发拼音字母动效（默认 `true`，与英文输入动效一致）。
    pub ime_show_pinyin: bool,
    /// 检测到全屏窗口（如全屏游戏/视频）时是否自动暂停特效。
    pub auto_disable_fullscreen: bool,
    /// 黑名单进程文件名（小写/大小写不敏感，如 `1password.exe`、`cs2.exe`）。
    pub blacklist_processes: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            config_version: CURRENT_CONFIG_VERSION,
            enabled: true,
            performance_tier: PerformanceTier::Balanced,
            duration_ms: 340,
            float_distance: 13.0,
            jitter_amplitude: 0.0,
            jitter_rotation_deg: 0.0,
            stagger_ms: 26,
            enable_bg_mask: true,
            allow_screen_capture: false,
            font_family: "Segoe UI".to_string(),
            font_size: 18.0,
            primary_color: "#3B82F6".to_string(),
            opacity: 1.0,
            ime_show_pinyin: true,
            auto_disable_fullscreen: true,
            blacklist_processes: vec![
                "1password.exe".to_string(),
                "bitwarden.exe".to_string(),
                "keepass.exe".to_string(),
                "keepassxc.exe".to_string(),
                "cs2.exe".to_string(),
                "valorant-win64-shipping.exe".to_string(),
                "genshinimpact.exe".to_string(),
                "yuanshen.exe".to_string(),
                "league of legends.exe".to_string(),
            ],
        }
    }
}

impl Config {
    /// 获取配置文件路径：
    /// 若 exe 同级目录已存在 `config.toml` 则使用便携路径，否则使用 `%APPDATA%\LetterDance\config.toml`。
    pub fn config_path() -> PathBuf {
        if let Ok(exe_path) = std::env::current_exe() {
            if let Some(dir) = exe_path.parent() {
                let portable = dir.join("config.toml");
                if portable.exists() {
                    return portable;
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            // 无效 / 不可写的 XDG_CONFIG_HOME 回退到私有目录。
            if let Some(base) = crate::linux::config_base() {
                return base.join("letterdance").join("config.toml");
            }
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let base = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
            if let Some(base) = base {
                return base.join("letterdance").join("config.toml");
            }
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("LetterDance").join("config.toml");
        }
        PathBuf::from("config.toml")
    }

    /// 加载配置文件；若不存在则写出默认配置并标记 `is_first_run = true`。
    pub fn load_or_create_with_status() -> (Self, PathBuf, bool) {
        let path = Self::config_path();
        let is_first_run = !path.exists();
        if !is_first_run {
            match fs::read_to_string(&path) {
                Ok(text) => match toml::from_str::<Config>(text.trim_start_matches('\u{FEFF}')) {
                    Ok(mut cfg) => {
                        let migrated = cfg.migrate_if_needed();
                        cfg.sanitize();
                        if migrated {
                            let _ = cfg.save_to(&path);
                        }
                        return (cfg, path, false);
                    }
                    Err(_) => {
                        let mut cfg = Config::default();
                        cfg.sanitize();
                        return (cfg, path, false);
                    }
                },
                Err(_) => return (Config::default(), path, false),
            }
        }

        let mut cfg = Config::default();
        cfg.sanitize();
        let _ = cfg.save_to(&path);
        (cfg, path, true)
    }

    /// 加载配置文件；若不存在则写出默认配置；若版本低于当前版本则自动迁移。
    #[allow(dead_code)]
    pub fn load_or_create() -> (Self, PathBuf) {
        let (cfg, path, _) = Self::load_or_create_with_status();
        (cfg, path)
    }

    /// 若加载自旧版 (`config_version < 6`)，按版本增量迁移配置并保留已有用户自定义滑块参数。
    pub fn migrate_if_needed(&mut self) -> bool {
        if self.config_version >= CURRENT_CONFIG_VERSION {
            return false;
        }
        if self.config_version < 4 {
            self.duration_ms = 340;
            self.float_distance = 13.0;
            self.jitter_amplitude = 0.0;
            self.jitter_rotation_deg = 0.0;
            self.stagger_ms = 26;
            self.enable_bg_mask = true;
            self.opacity = 1.0;
        }
        if self.config_version < 5 {
            self.ime_show_pinyin = true;
        }
        if self.config_version < 6 {
            // 仅当用户仍沿用 v4/v5 未调整的旧版轻微默认值 (220ms / 7.0px) 时升级为清晰可见默认参数；
            // 已手工微调过任意滑块的参数完整保留。
            if self.duration_ms == 220 && (self.float_distance - 7.0).abs() < 0.01 {
                self.duration_ms = 340;
                self.float_distance = 13.0;
            }
        }
        self.config_version = CURRENT_CONFIG_VERSION;
        true
    }

    /// 夹紧关键数值范围，确保外部手动编辑不会造成异常。
    pub fn sanitize(&mut self) {
        // `f32::NAN.clamp(..)` 仍返回 NaN，`inf`/`-inf` 会变为上下界极值，必须仅对有限值夹紧。
        fn bounded(value: f32, min: f32, max: f32, fallback: f32) -> f32 {
            if value.is_finite() {
                value.clamp(min, max)
            } else {
                fallback
            }
        }
        let defaults = Config::default();
        self.duration_ms = self.duration_ms.clamp(100, 600);
        self.float_distance = bounded(self.float_distance, 0.0, 24.0, defaults.float_distance);
        self.jitter_amplitude = bounded(self.jitter_amplitude, 0.0, 10.0, defaults.jitter_amplitude);
        self.jitter_rotation_deg =
            bounded(self.jitter_rotation_deg, 0.0, 15.0, defaults.jitter_rotation_deg);
        self.stagger_ms = self.stagger_ms.clamp(0, 80);
        self.font_size = bounded(self.font_size, 10.0, 48.0, defaults.font_size);
        self.opacity = bounded(self.opacity, 0.1, 1.0, defaults.opacity);
        if self.font_family.trim().is_empty() {
            self.font_family = "Segoe UI".to_string();
        }
    }

    /// 将当前配置写回 `config.toml`。
    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let body = toml::to_string_pretty(self)
            .map_err(std::io::Error::other)?;
        let header = "# LetterDance 配置文件（纯本地运行，修改后可通过托盘菜单「重新加载配置」立即生效）\n\
                      # performance_tier 可选: \"high\" | \"balanced\" | \"eco\"\n\
                      # 未检测到有效光标时不播放动画。\n\n";
        fs::write(path, format!("{header}{body}"))
    }

    /// 解析 `#RRGGBB` 主色调为归一化 `(r, g, b)`；格式非法时优雅回退 `#3B82F6`。
    pub fn parse_primary_color(&self) -> (f32, f32, f32) {
        parse_hex_rgb(&self.primary_color)
            .unwrap_or((59.0 / 255.0, 130.0 / 255.0, 246.0 / 255.0))
    }

    /// 检查给定进程文件名（不区分大小写）是否位于黑名单中。
    pub fn is_process_blacklisted(&self, exe_name_lower: &str) -> bool {
        self.blacklist_processes
            .iter()
            .any(|item| item.trim().eq_ignore_ascii_case(exe_name_lower))
    }
}

/// 解析 `#RRGGBB` 或 `RRGGBB` 为 sRGB 归一化浮点颜色。
pub fn parse_hex_rgb(raw: &str) -> Option<(f32, f32, f32)> {
    let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    // 必须先确认全部为 ASCII 十六进制：否则多字节字符会让下方字节切片 panic，`+` 号也会被 `from_str_radix` 接受。
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some((r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0))
}

#[cfg(windows)]
/// 查询当前用户的开机自启注册表项是否已启用。
pub fn is_autostart_enabled() -> bool {
    let mut hkey = Default::default();
    // SAFETY: 打开 `HKCU\...\Run` 只读键，`OwnedRegKey` 保证离开作用域后 `RegCloseKey`。
    let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, 0, KEY_READ, &mut hkey) };
    if status.is_err() {
        return false;
    }
    let key = OwnedRegKey(hkey);
    let mut data_size: u32 = 0;
    // SAFETY: 传入空缓冲区查询值是否存在，仅读写栈上 `data_size`。
    let query =
        unsafe { RegQueryValueExW(key.0, RUN_VALUE_NAME, None, None, None, Some(&mut data_size)) };
    query.is_ok() && data_size > 0
}

#[cfg(windows)]
/// 设置或取消当前用户的 Windows 开机自启注册表项。
pub fn set_autostart(enable: bool) -> windows::core::Result<()> {
    let mut hkey = Default::default();
    // SAFETY: 打开 `HKCU\...\Run` 写权限键，成功返回后由 `OwnedRegKey` 管理释放。
    unsafe {
        RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, 0, KEY_WRITE, &mut hkey).ok()?;
    }
    let key = OwnedRegKey(hkey);

    if enable {
        let exe = std::env::current_exe().map_err(|_| windows::core::Error::from_win32())?;
        let quoted = format!("\"{}\" --autostart", exe.display());
        let mut wide: Vec<u16> = quoted.encode_utf16().collect();
        wide.push(0);
        // SAFETY: `wide` 为以 NUL 结尾的 UTF-16 切片，按字节切片传入 `RegSetValueExW`。
        let bytes =
            unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
        // SAFETY: `key.0` 为有效可写注册表键，`bytes` 长度为 UTF-16 字符串含终止符字节数。
        unsafe {
            RegSetValueExW(key.0, RUN_VALUE_NAME, 0, REG_SZ, Some(bytes)).ok()?;
        }
    } else {
        // SAFETY: `key.0` 有效；若值本不存在则忽略。
        let _ = unsafe { RegDeleteValueW(key.0, RUN_VALUE_NAME) };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_settings_cannot_enable_mouse_or_password_animations() {
        let config: Config = toml::from_str(r#"fallback_to_mouse = true
password_mask_mode = "bullet"
duration_ms = 260"#).unwrap();
        assert_eq!(config.duration_ms, 260);
        let saved = toml::to_string(&config).unwrap();
        assert!(!saved.contains("fallback_to_mouse"));
        assert!(!saved.contains("password_mask_mode"));
    }

    #[test]
    fn default_config_roundtrip_and_v3_migration() {
        let default_cfg = Config::default();
        assert_eq!(default_cfg.duration_ms, 340);
        assert_eq!(default_cfg.float_distance, 13.0);
        assert_eq!(default_cfg.jitter_amplitude, 0.0);
        assert_eq!(default_cfg.jitter_rotation_deg, 0.0);
        assert_eq!(default_cfg.stagger_ms, 26);
        assert!(default_cfg.ime_show_pinyin);
        assert!(!default_cfg.allow_screen_capture);

        let serialized = toml::to_string_pretty(&default_cfg).unwrap();
        let decoded: Config = toml::from_str(&serialized).unwrap();
        assert_eq!(decoded.config_version, 6);
        assert!(decoded.ime_show_pinyin);
        assert!(!decoded.allow_screen_capture);

        // 兼容包含旧 `style` 等已移除字段的 v3 配置，并自动迁移至 v6 清晰可见默认值
        let legacy_v3 = r##"
config_version = 3
enabled = true
style = "elastic_bounce"
duration_ms = 280
jitter_amplitude = 2.5
primary_color = "#FF6B6B"
"##;
        let mut legacy_cfg: Config = toml::from_str(legacy_v3).unwrap();
        assert_eq!(legacy_cfg.config_version, 3);
        assert!(legacy_cfg.migrate_if_needed());
        assert_eq!(legacy_cfg.config_version, 6);
        assert_eq!(legacy_cfg.duration_ms, 340);
        assert_eq!(legacy_cfg.float_distance, 13.0);
        assert_eq!(legacy_cfg.jitter_amplitude, 0.0);
        assert_eq!(legacy_cfg.primary_color, "#FF6B6B");
        assert!(legacy_cfg.ime_show_pinyin);

        // v4 -> v6 迁移应保留用户自定义滑块参数，仅自动开启拼音动效并升级版本号
        let legacy_v4 = r##"
config_version = 4
enabled = true
duration_ms = 320
jitter_amplitude = 3.0
ime_show_pinyin = false
"##;
        let mut v4_cfg: Config = toml::from_str(legacy_v4).unwrap();
        assert!(v4_cfg.migrate_if_needed());
        assert_eq!(v4_cfg.config_version, 6);
        assert_eq!(v4_cfg.duration_ms, 320);
        assert_eq!(v4_cfg.jitter_amplitude, 3.0);
        assert!(v4_cfg.ime_show_pinyin);

        // v5 未修改旧默认值 (220ms / 7.0px) 迁移至 v6 清晰可见默认参数 (340ms / 13.0px)
        let untouched_v5 = r##"
config_version = 5
enabled = true
duration_ms = 220
float_distance = 7.0
"##;
        let mut v5_default_cfg: Config = toml::from_str(untouched_v5).unwrap();
        assert!(v5_default_cfg.migrate_if_needed());
        assert_eq!(v5_default_cfg.config_version, 6);
        assert_eq!(v5_default_cfg.duration_ms, 340);
        assert_eq!(v5_default_cfg.float_distance, 13.0);

        // v5 用户自定义滑块参数必须完整保留
        let custom_v5 = r##"
config_version = 5
enabled = true
duration_ms = 520
float_distance = 21.5
"##;
        let mut v5_custom_cfg: Config = toml::from_str(custom_v5).unwrap();
        assert!(v5_custom_cfg.migrate_if_needed());
        assert_eq!(v5_custom_cfg.config_version, 6);
        assert_eq!(v5_custom_cfg.duration_ms, 520);
        assert!((v5_custom_cfg.float_distance - 21.5).abs() < 1e-4);
    }

    #[test]
    fn hex_color_and_blacklist_work() {
        let (r, g, b) = parse_hex_rgb("#FF8000").unwrap();
        assert!((r - 1.0).abs() < 1e-4);
        assert!((g - 128.0 / 255.0).abs() < 1e-4);
        assert!(b.abs() < 1e-4);
        assert!(parse_hex_rgb("not-a-color").is_none());

        let cfg = Config::default();
        assert!(cfg.is_process_blacklisted("1Password.exe"));
        assert!(!cfg.is_process_blacklisted("notepad.exe"));

        // 兼容 Windows 记事本保存的 UTF-8 BOM 配置文件
        let bom_toml = "\u{FEFF}config_version = 5\nduration_ms = 360\n";
        let parsed: Config = toml::from_str(bom_toml.trim_start_matches('\u{FEFF}')).unwrap();
        assert_eq!(parsed.duration_ms, 360);
    }
}

// ===================== 缺陷复现测试（在原始代码 9bceaaa 上失败，修复后通过） =====================
#[cfg(test)]
mod bug_proofs {
    use super::*;

    /// BUG-01：颜色值里有多字节字符且恰好凑满 6 字节时，`&hex[0..2]` 跨字符边界直接 panic。
    #[test]
    fn bug01_multibyte_color_must_not_panic() {
        assert!(parse_hex_rgb("#a你bb").is_none());
        let cfg = Config {
            primary_color: "#a你bb".into(),
            ..Config::default()
        };
        assert_eq!(cfg.parse_primary_color(), Config::default().parse_primary_color());
    }

    /// BUG-02：带 `+` 号的非法颜色被 `from_str_radix` 当成合法十六进制。
    #[test]
    fn bug02_plus_sign_color_is_rejected() {
        assert!(parse_hex_rgb("+1ff00").is_none());
        assert!(parse_hex_rgb("#+10000").is_none());
    }

    /// BUG-03：配置写 `nan` 后 `sanitize` 仍保留 NaN（`NaN.clamp()` 还是 NaN）。
    #[test]
    fn bug03_nan_values_fall_back_to_defaults() {
        let mut cfg: Config = toml::from_str(
            "config_version = 5\nopacity = nan\nfloat_distance = nan\nfont_size = nan\njitter_amplitude = nan\njitter_rotation_deg = nan",
        )
        .unwrap();
        cfg.sanitize();
        let d = Config::default();
        assert_eq!(
            [cfg.opacity, cfg.float_distance, cfg.font_size, cfg.jitter_amplitude, cfg.jitter_rotation_deg],
            [d.opacity, d.float_distance, d.font_size, d.jitter_amplitude, d.jitter_rotation_deg]
        );
    }

    /// BUG-25：配置写 `inf`/`-inf` 时仅检查 `is_nan` 会放行无穷大去夹紧成满额 10px 剧烈抖动或 0 上浮。
    #[test]
    fn bug25_inf_settings_fall_back_to_defaults() {
        let mut cfg: Config = toml::from_str(
            "config_version = 5\njitter_amplitude = inf\njitter_rotation_deg = inf\nfloat_distance = -inf\nfont_size = inf\nopacity = -inf",
        )
        .unwrap();
        cfg.sanitize();
        let d = Config::default();
        assert_eq!(
            [cfg.opacity, cfg.float_distance, cfg.font_size, cfg.jitter_amplitude, cfg.jitter_rotation_deg],
            [d.opacity, d.float_distance, d.font_size, d.jitter_amplitude, d.jitter_rotation_deg]
        );

        let mut finite: Config = toml::from_str("config_version = 5\nfloat_distance = 99.0").unwrap();
        finite.sanitize();
        assert_eq!(finite.float_distance, 24.0);
    }
}
