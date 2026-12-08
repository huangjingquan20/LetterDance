//! 隐私安全的本地阶段诊断日志模块（仅在传入 `--debug-log` 时启用）。
//!
//! 设计原则：
//! 1. 默认完全关闭，仅检查 `AtomicBool`，零内存分配、零磁盘 I/O。
//! 2. **严格隐私红线**：绝不记录任何按键字符、`vkCode`、`scanCode` 文本映射、剪贴板、输入框文字或窗口标题。
//!    仅记录阶段耗时（相对启动毫秒数）、阶段名、脱敏小写进程名、抽象事件类别、拦截/定位原因、矩形坐标与错误码。

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

static DEBUG_ENABLED: AtomicBool = AtomicBool::new(false);
static LOGGER: OnceLock<Mutex<LoggerSink>> = OnceLock::new();

pub(crate) struct LoggerSink {
    file: File,
    started_at: Instant,
    path: PathBuf,
}

impl LoggerSink {
    fn open(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        Ok(Self {
            file,
            started_at: Instant::now(),
            path: path.to_path_buf(),
        })
    }

    fn write_line(&mut self, stage: &str, detail: &str) {
        let ms = self.started_at.elapsed().as_millis();
        let line = format!("[+{ms:>7}ms] [{stage}] {detail}\r\n");
        let _ = self.file.write_all(line.as_bytes());
        let _ = self.file.flush();
    }
}

/// 返回默认调试日志路径：`%TEMP%\LetterDance_debug.log`。
pub fn default_debug_log_path() -> PathBuf {
    std::env::temp_dir().join("LetterDance_debug.log")
}

/// 解析命令行参数中的 `--debug-log` / `--debug-log=<path>` / `--debug-log <path>`。
pub fn parse_debug_log_arg<I, S>(args: I) -> Option<PathBuf>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.as_ref();
        if s == "--debug-log" {
            if let Some(next) = iter.next() {
                let t = next.as_ref().trim();
                if !t.is_empty() && !t.starts_with('-') {
                    return Some(PathBuf::from(t));
                }
            }
            return Some(default_debug_log_path());
        }
        if let Some(rest) = s.strip_prefix("--debug-log=") {
            let t = rest.trim();
            if !t.is_empty() {
                return Some(PathBuf::from(t));
            }
            return Some(default_debug_log_path());
        }
    }
    None
}

/// 根据启动命令行参数初始化本地调试日志（若未传 `--debug-log` 则保持完全关闭）。
pub fn init_from_args() -> Option<PathBuf> {
    let path = parse_debug_log_arg(std::env::args())?;
    let sink = LoggerSink::open(&path).ok()?;
    let saved_path = sink.path.clone();
    if LOGGER.set(Mutex::new(sink)).is_ok() {
        DEBUG_ENABLED.store(true, Ordering::Release);
        log_event(
            "INIT",
            &format!(
                "LetterDance v{} debug log enabled (privacy-safe: no keystrokes or text logged)",
                env!("CARGO_PKG_VERSION")
            ),
        );
        Some(saved_path)
    } else {
        None
    }
}

#[inline]
pub fn is_enabled() -> bool {
    DEBUG_ENABLED.load(Ordering::Relaxed)
}

#[inline]
pub fn log_event(stage: &str, detail: &str) {
    if !is_enabled() {
        return;
    }
    if let Some(lock) = LOGGER.get() {
        if let Ok(mut guard) = lock.lock() {
            guard.write_line(stage, detail);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_debug_log_arg_handles_default_and_custom_paths() {
        assert_eq!(parse_debug_log_arg(["letter_dance.exe"]), None);
        assert_eq!(
            parse_debug_log_arg(["letter_dance.exe", "--minimized"]),
            None
        );
        assert_eq!(
            parse_debug_log_arg(["letter_dance.exe", "--debug-log"]),
            Some(default_debug_log_path())
        );
        assert_eq!(
            parse_debug_log_arg(["letter_dance.exe", "--debug-log", "--minimized"]),
            Some(default_debug_log_path())
        );
        assert_eq!(
            parse_debug_log_arg(["letter_dance.exe", "--debug-log", r"C:\Temp\my.log"]),
            Some(PathBuf::from(r"C:\Temp\my.log"))
        );
        assert_eq!(
            parse_debug_log_arg(["letter_dance.exe", r"--debug-log=C:\Temp\custom.log"]),
            Some(PathBuf::from(r"C:\Temp\custom.log"))
        );
        assert_eq!(
            parse_debug_log_arg(["letter_dance.exe", "--debug-log=  "]),
            Some(default_debug_log_path())
        );
    }

    #[test]
    fn logger_sink_writes_stage_without_touching_when_disabled() {
        assert!(!is_enabled(), "单元测试默认不应开启全局调试日志");
        log_event("TEST", "should be no-op");

        let path = std::env::temp_dir().join(format!(
            "letterdance_debug_log_unit_{}.log",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        {
            let mut sink = LoggerSink::open(&path).expect("open temp debug log");
            sink.write_line("HOOK", "event=Char inj=0");
            sink.write_line("SPAWN", "proc=notepad.exe count=1 rect=(10,20,24,40)");
        }
        let content = fs::read_to_string(&path).expect("read temp debug log");
        let _ = fs::remove_file(&path);
        assert!(content.contains("[HOOK] event=Char inj=0"));
        assert!(content.contains("[SPAWN] proc=notepad.exe count=1 rect=(10,20,24,40)"));
    }
}
