//! 用 inotify 监视配置文件：设置窗口或编辑器保存后立即热重载，空闲时零 CPU。

use std::ffi::{c_char, c_int, CString};
use std::fs::File;
use std::io::Read;
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crossbeam_channel::Sender;

use super::{BoxError, Msg};

extern "C" {
    fn inotify_init1(flags: c_int) -> c_int;
    fn inotify_add_watch(fd: c_int, path: *const c_char, mask: u32) -> c_int;
}

const IN_CLOEXEC: c_int = 0o2_000_000;
const IN_CLOSE_WRITE: u32 = 0x8;
const IN_MOVED_TO: u32 = 0x80;
/// `struct inotify_event` 固定头部长度。
const HEADER: usize = 16;

/// 缓冲区里是否有针对 `name` 的事件。
fn mentions(mut buf: &[u8], name: &[u8]) -> bool {
    while buf.len() >= HEADER {
        let len = u32::from_ne_bytes([buf[12], buf[13], buf[14], buf[15]]) as usize;
        let Some(raw) = buf.get(HEADER..HEADER + len) else {
            break;
        };
        if raw.split(|&b| b == 0).next() == Some(name) {
            return true;
        }
        buf = &buf[HEADER + len..];
    }
    false
}

/// 监视配置所在目录（原子改名保存会换 inode，不能只监视文件本身）。
pub(super) fn spawn(path: &Path, tx: Sender<Msg>) -> Result<(), BoxError> {
    // 符号链接的配置要监视真实文件所在目录。
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = path.parent().ok_or("配置路径没有父目录")?;
    let name = path.file_name().ok_or("配置路径没有文件名")?.to_owned();
    let dir = CString::new(dir.as_os_str().as_bytes())?;
    // SAFETY: 无指针参数。
    let fd = unsafe { inotify_init1(IN_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: fd 是刚创建、尚无其他所有者的描述符。
    let mut events = unsafe { File::from_raw_fd(fd) };
    // SAFETY: dir 是以 NUL 结尾的有效字符串。
    if unsafe { inotify_add_watch(fd, dir.as_ptr(), IN_CLOSE_WRITE | IN_MOVED_TO) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    std::thread::Builder::new()
        .name("config-watch".into())
        .spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = events.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if mentions(&buf[..n], name.as_bytes()) && tx.send(Msg::Reload).is_err() {
                    break;
                }
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn atomic_save_and_direct_write_both_notify() {
        let dir = std::env::temp_dir().join(format!("ld-watch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "a").unwrap();
        let (tx, rx) = crossbeam_channel::unbounded();
        spawn(&path, tx).unwrap();
        std::fs::write(dir.join("other"), "x").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        std::fs::write(&path, "b").unwrap();
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(Msg::Reload)
        ));
        std::fs::write(dir.join("tmp"), "c").unwrap();
        std::fs::rename(dir.join("tmp"), &path).unwrap();
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(Msg::Reload)
        ));
        let _ = std::fs::remove_dir_all(dir);
    }
}
