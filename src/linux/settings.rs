//! Linux 配置读写：坏文件给出警告而不是静默忽略，保存后自动生效。

use std::fs;
use std::path::Path;
use std::time::SystemTime;

use crate::config::Config;

const MAX_BYTES: u64 = 64 * 1024;

/// 读取配置。文件不存在时写出默认值；内容无效时返回错误说明（调用方决定回退到什么）。
pub fn load(path: &Path) -> Result<Config, String> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let cfg = Config::default();
            if let Err(err) = cfg.save_to(path) {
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
    if cfg.migrate_if_needed() {
        let _ = cfg.save_to(path);
    }
    cfg.sanitize();
    Ok(cfg)
}

/// 用于判断文件是否被改过。
pub fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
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
}
