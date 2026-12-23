//! Linux 配置读写：坏文件给出警告而不是静默忽略，保存后自动生效。

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::SystemTime;

use crate::config::{Config, PerformanceTier};

const MAX_BYTES: u64 = 64 * 1024;

/// 读取配置。文件不存在时写出默认值；内容无效时返回错误说明（调用方决定回退到什么）。
pub fn load(path: &Path) -> Result<Config, String> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let cfg = Config::default();
            if let Err(err) = save(path, &cfg) {
                return Err(format!("无法写入默认配置: {err}"));
            }
            return Ok(cfg);
        }
        Err(err) => return Err(format!("无法读取: {err}")),
    };
    // 防御 FIFO / 设备文件 / 超大文件导致的卡死。
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return Err("不是普通文件或超过 64 KiB".into());
    }
    let text = fs::read_to_string(path).map_err(|e| format!("无法读取: {e}"))?;
    let mut cfg: Config = toml::from_str(text.trim_start_matches('\u{FEFF}'))
        .map_err(|e| format!("格式错误: {e}"))?;
    if migrate(&mut cfg) {
        let _ = save(path, &cfg);
    }
    cfg.sanitize();
    Ok(cfg)
}

/// 旧版配置平滑迁移：只升级仍是旧默认值（220ms / 7px）的动画参数，其余一律保留。
/// Linux 版从 v6 起发布，没写 `config_version` 的手写配置也不能被整套覆盖。
fn migrate(cfg: &mut Config) -> bool {
    let current = Config::default().config_version;
    if cfg.config_version >= current {
        return false;
    }
    if cfg.duration_ms == 220 && (cfg.float_distance - 7.0).abs() < 0.01 {
        cfg.duration_ms = Config::default().duration_ms;
        cfg.float_distance = Config::default().float_distance;
    }
    cfg.config_version = current;
    true
}

/// 用于判断文件是否被改过。
pub fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// 原子写入（临时文件 + 改名），避免运行中的进程读到半个文件；符号链接写到真实文件。
fn write_atomic(
    path: &Path,
    write: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(dir) = real.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = real.with_extension(format!("toml.tmp{}", std::process::id()));
    // 配置里有黑名单等个人信息：仅本人可读写。
    let done = write(&tmp)
        .and_then(|()| fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)))
        .and_then(|()| fs::rename(&tmp, &real));
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done
}

pub fn save(path: &Path, cfg: &Config) -> std::io::Result<()> {
    write_atomic(path, |tmp| cfg.save_to(tmp))
}

/// 只改一个顶层键所在的行，保留用户的注释与排版。
fn with_value(text: &str, key: &str, value: &str) -> String {
    let line = format!("{key} = {value}");
    let (bom, body) = match text.strip_prefix('\u{FEFF}') {
        Some(rest) => ("\u{FEFF}", rest),
        None => ("", text),
    };
    let mut found = false;
    let mut out: String = body
        .split_inclusive('\n')
        .map(|l| {
            let is_key = !found
                && l.trim_start()
                    .strip_prefix(key)
                    .is_some_and(|rest| rest.trim_start().starts_with('='));
            if !is_key {
                return l.to_string();
            }
            found = true;
            let end = &l[l.trim_end_matches(['\r', '\n']).len()..];
            format!("{line}{end}")
        })
        .collect();
    if !found {
        out = format!("{line}\n{out}");
    }
    format!("{bom}{out}")
}

/// 快捷键/托盘切换后写回开关状态，让设置窗口与下次启动看到的一致。无效文件保持原样。
pub fn persist_enabled(path: &Path, enabled: bool) -> Result<(), String> {
    if load(path)?.enabled == enabled {
        return Ok(());
    }
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let next = with_value(&text, "enabled", &enabled.to_string());
    write_atomic(path, |tmp| fs::write(tmp, next)).map_err(|e| e.to_string())
}

/// 托盘切换性能档位。无效文件保持原样。
pub fn persist_tier(path: &Path, tier: PerformanceTier) -> Result<(), String> {
    if load(path)?.performance_tier == tier {
        return Ok(());
    }
    let name = match tier {
        PerformanceTier::High => "\"high\"",
        PerformanceTier::Balanced => "\"balanced\"",
        PerformanceTier::Eco => "\"eco\"",
    };
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let next = with_value(&text, "performance_tier", name);
    write_atomic(path, |tmp| fs::write(tmp, next)).map_err(|e| e.to_string())
}

/// 手感预设只覆盖运动参数与帧率档位。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Preset {
    pub label: &'static str,
    pub tier: PerformanceTier,
    pub duration_ms: u32,
    pub float_distance: f32,
    pub jitter_amplitude: f32,
    pub jitter_rotation_deg: f32,
    pub stagger_ms: u32,
}

pub const PRESETS: [Preset; 3] = [
    Preset {
        label: "丝滑默认 (Silky Default)",
        tier: PerformanceTier::High,
        duration_ms: 340,
        float_distance: 13.0,
        jitter_amplitude: 0.0,
        jitter_rotation_deg: 0.0,
        stagger_ms: 26,
    },
    Preset {
        label: "轻快极速 (Snappy)",
        tier: PerformanceTier::High,
        duration_ms: 180,
        float_distance: 8.0,
        jitter_amplitude: 0.0,
        jitter_rotation_deg: 0.0,
        stagger_ms: 12,
    },
    Preset {
        label: "灵动微抖 (Playful Jitter)",
        tier: PerformanceTier::High,
        duration_ms: 400,
        float_distance: 14.0,
        jitter_amplitude: 2.5,
        jitter_rotation_deg: 7.0,
        stagger_ms: 34,
    },
];

impl Preset {
    pub fn apply_to(&self, cfg: &mut Config) {
        cfg.performance_tier = self.tier;
        cfg.duration_ms = self.duration_ms;
        cfg.float_distance = self.float_distance;
        cfg.jitter_amplitude = self.jitter_amplitude;
        cfg.jitter_rotation_deg = self.jitter_rotation_deg;
        cfg.stagger_ms = self.stagger_ms;
    }
}

/// 黑名单编辑框：逗号（含中文逗号/顿号）、分号或换行分隔，忽略大小写去重。
pub fn parse_blacklist(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in text.split([',', '，', '、', ';', '；', '\n', '\r']) {
        let item = item.trim();
        if !item.is_empty() && !out.iter().any(|o| o.to_lowercase() == item.to_lowercase()) {
            out.push(item.to_string());
        }
    }
    out
}

/// 把设置窗口的结果合并进磁盘上的最新配置：窗口里没有的字段原样保留；
/// 开关若用户没动过（等于打开窗口时的值），保留期间快捷键/托盘改出的状态。
/// 磁盘文件无效时先备份为 `config.toml.bak` 再覆盖。
pub fn apply(path: &Path, form: &Config, enabled_when_opened: bool) -> Result<Config, String> {
    let mut cfg = load(path).unwrap_or_else(|_| {
        let _ = fs::copy(path, path.with_extension("toml.bak"));
        Config::default()
    });
    if form.enabled != enabled_when_opened {
        cfg.enabled = form.enabled;
    }
    cfg.performance_tier = form.performance_tier;
    cfg.duration_ms = form.duration_ms;
    cfg.float_distance = form.float_distance;
    cfg.jitter_amplitude = form.jitter_amplitude;
    cfg.jitter_rotation_deg = form.jitter_rotation_deg;
    cfg.stagger_ms = form.stagger_ms;
    cfg.enable_bg_mask = form.enable_bg_mask;
    cfg.opacity = form.opacity;
    cfg.blacklist_processes = form.blacklist_processes.clone();
    cfg.sanitize();
    save(path, &cfg).map_err(|e| format!("保存失败: {e}"))?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ld-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("config.toml")
    }

    #[test]
    fn missing_file_is_created_with_defaults() {
        let path = temp("missing");
        let cfg = load(&path).unwrap();
        assert!(path.is_file() && cfg.enabled);
        assert!(stamp(&path).is_some());
    }

    #[test]
    fn corrupt_and_wrongly_typed_files_report_errors_without_overwriting() {
        for (i, body) in [
            "{{{ not toml",
            "duration_ms = \"fast\"",
            "duration_ms = -5",
            "\u{0}\u{1}",
        ]
        .iter()
        .enumerate()
        {
            let path = temp(&format!("bad{i}"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, body).unwrap();
            assert!(load(&path).is_err(), "{body:?}");
            assert_eq!(&fs::read_to_string(&path).unwrap(), body);
        }
    }

    #[test]
    fn out_of_range_values_bom_and_partial_files_are_accepted() {
        let path = temp("range");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "\u{FEFF}config_version = 6\nopacity = nan\nduration_ms = 999999\nfloat_distance = inf\n").unwrap();
        let cfg = load(&path).unwrap();
        assert_eq!(cfg.duration_ms, 600);
        assert!(cfg.opacity.is_finite() && cfg.float_distance.is_finite());
        assert!(!cfg.blacklist_processes.is_empty());
    }

    #[test]
    fn directories_and_oversized_files_are_rejected() {
        let path = temp("dir");
        fs::create_dir_all(&path).unwrap();
        assert!(load(&path).is_err());
        let big = temp("big");
        fs::create_dir_all(big.parent().unwrap()).unwrap();
        fs::write(&big, vec![b'#'; 70_000]).unwrap();
        assert!(load(&big).is_err());
    }

    #[test]
    fn presets_survive_sanitize_and_round_trip() {
        for (i, preset) in PRESETS.iter().enumerate() {
            let path = temp(&format!("preset{i}"));
            let mut form = Config::default();
            preset.apply_to(&mut form);
            let saved = apply(&path, &form, true).unwrap();
            let back = load(&path).unwrap();
            for cfg in [saved, back] {
                let mut expect = form.clone();
                preset.apply_to(&mut expect);
                assert_eq!(cfg.duration_ms, preset.duration_ms);
                assert_eq!(cfg.float_distance, preset.float_distance);
                assert_eq!(cfg.jitter_amplitude, preset.jitter_amplitude);
                assert_eq!(cfg.jitter_rotation_deg, preset.jitter_rotation_deg);
                assert_eq!(cfg.stagger_ms, preset.stagger_ms);
                assert_eq!(cfg.performance_tier, preset.tier);
            }
        }
    }

    #[test]
    fn apply_keeps_hidden_fields_and_runtime_pause() {
        let path = temp("apply");
        let mut disk = Config {
            primary_color: "#112233".into(),
            ..Config::default()
        };
        disk.enabled = false; // 窗口打开后按了快捷键
        save(&path, &disk).unwrap();
        let form = Config {
            opacity: 0.5,
            blacklist_processes: parse_blacklist("a, B\n b，c、、\n"),
            ..Config::default()
        };
        let out = apply(&path, &form, true).unwrap();
        assert!(!out.enabled);
        assert_eq!(out.primary_color, "#112233");
        assert_eq!(out.opacity, 0.5);
        assert_eq!(out.blacklist_processes, ["a", "B", "c"]);
        assert!(apply(&path, &form, false).unwrap().enabled);
    }

    #[test]
    fn migration_upgrades_only_untouched_old_defaults() {
        let path = temp("migrate");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for head in ["config_version = 5\n", "config_version = 3\n", ""] {
            fs::write(
                &path,
                format!("{head}duration_ms = 220\nfloat_distance = 7.0\n"),
            )
            .unwrap();
            let cfg = load(&path).unwrap();
            assert_eq!(
                (cfg.config_version, cfg.duration_ms, cfg.float_distance),
                (6, 340, 13.0)
            );
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        for (duration, float) in [(250, 7.0), (220, 9.5), (180, 4.0)] {
            let body = format!(
                "duration_ms = {duration}\nfloat_distance = {float:.1}\nopacity = 0.5\nstagger_ms = 40\n"
            );
            fs::write(&path, body).unwrap();
            let cfg = load(&path).unwrap();
            assert_eq!((cfg.duration_ms, cfg.float_distance), (duration, float));
            assert_eq!((cfg.opacity, cfg.stagger_ms), (0.5, 40));
        }
    }

    #[test]
    fn defaults_match_the_windows_release() {
        let c = Config::default();
        assert_eq!(
            (c.config_version, c.duration_ms, c.stagger_ms),
            (6, 340, 26)
        );
        assert_eq!(
            (c.float_distance, c.jitter_amplitude, c.jitter_rotation_deg),
            (13.0, 0.0, 0.0)
        );
        assert_eq!(c.performance_tier, PerformanceTier::Balanced);
        assert!(c.enable_bg_mask && c.ime_show_pinyin && c.auto_disable_fullscreen);
        assert_eq!(c.opacity, 1.0);
    }

    #[test]
    fn apply_backs_up_a_broken_file() {
        let path = temp("broken-apply");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "][ precious").unwrap();
        apply(&path, &Config::default(), true).unwrap();
        assert_eq!(
            fs::read_to_string(path.with_extension("toml.bak")).unwrap(),
            "][ precious"
        );
        assert!(load(&path).is_ok());
    }

    #[test]
    fn persisting_the_switch_keeps_comments_and_skips_broken_files() {
        assert_eq!(
            with_value("# c\r\nenabled=true\r\nx = 1", "enabled", "false"),
            "# c\r\nenabled = false\r\nx = 1"
        );
        assert_eq!(
            with_value("\u{FEFF}x = 1\n", "enabled", "false"),
            "\u{FEFF}enabled = false\nx = 1\n"
        );
        let path = temp("switch");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "# mine\nconfig_version = 6\nduration_ms = 123\n").unwrap();
        persist_enabled(&path, false).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# mine") && !load(&path).unwrap().enabled);
        fs::write(&path, "][").unwrap();
        assert!(persist_enabled(&path, true).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "][");
    }
}
