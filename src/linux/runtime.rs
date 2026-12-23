//! 私有运行目录、配置根目录校验、单实例文件锁与 Unix 套接字 IPC。

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

extern "C" {
    fn geteuid() -> u32;
    fn flock(fd: i32, operation: i32) -> i32;
}

const LOCK_EX_NB: i32 = 2 | 4;
/// `sockaddr_un.sun_path` 上限为 108 字节，留出余量。
const MAX_SOCKET_PATH: usize = 100;

fn euid() -> u32 {
    // SAFETY: 无参数、总是成功。
    unsafe { geteuid() }
}

/// 确保 `dir` 是本用户的真实目录（非符号链接）且仅本人可访问。
fn private_dir(dir: &Path) -> bool {
    if fs::symlink_metadata(dir).is_err() && DirBuilder::new().mode(0o700).create(dir).is_err() {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    meta.is_dir()
        && meta.uid() == euid()
        && (meta.mode() & 0o077 == 0
            || fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).is_ok())
        && writable(dir)
}

fn writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".probe-{}", std::process::id()));
    let ok = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&probe)
        .is_ok();
    let _ = fs::remove_file(probe);
    ok
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

fn runtime_dir_from(xdg: Option<PathBuf>, tmp: &Path, home: Option<PathBuf>) -> Option<PathBuf> {
    let from_xdg = xdg.and_then(|base| {
        let meta = fs::symlink_metadata(&base).ok()?;
        let safe = meta.is_dir() && meta.uid() == euid() && meta.mode() & 0o022 == 0;
        let dir = base.join("letterdance");
        (safe && dir.as_os_str().len() < MAX_SOCKET_PATH - 24 && private_dir(&dir)).then_some(dir)
    });
    from_xdg.or_else(|| {
        let dir = tmp.join(format!("letterdance-{}", euid()));
        if private_dir(&dir) {
            return Some(dir);
        }
        // /tmp 里的同名目录被别人占用时退到家目录。
        let cache = home?.join(".cache");
        let _ = fs::create_dir_all(&cache);
        let dir = cache.join("letterdance-run");
        private_dir(&dir).then_some(dir)
    })
}

pub(crate) fn runtime_dir() -> Option<PathBuf> {
    runtime_dir_from(
        env_dir("XDG_RUNTIME_DIR"),
        Path::new("/tmp"),
        env_dir("HOME"),
    )
}

/// 配置根目录是否可用：已有可读配置，或能在 `letterdance/` 下创建文件。
/// 指向他人目录的符号链接视为不安全。
fn config_base_usable(base: &Path) -> bool {
    if fs::symlink_metadata(base).is_ok_and(|m| m.file_type().is_symlink())
        && !fs::metadata(base).is_ok_and(|m| m.is_dir() && m.uid() == euid())
    {
        return false;
    }
    let dir = base.join("letterdance");
    if File::open(dir.join("config.toml")).is_ok_and(|f| f.metadata().is_ok_and(|m| m.is_file())) {
        return true;
    }
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .is_ok()
        && writable(&dir)
}

fn config_base_from(
    xdg: Option<PathBuf>,
    home: Option<PathBuf>,
    fallback: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    xdg.into_iter()
        .chain(home.map(|h| h.join(".config")))
        .find(|base| config_base_usable(base))
        .or_else(fallback)
}

/// `config.toml` 与自启项所在的根目录。
pub(crate) fn config_base() -> Option<PathBuf> {
    config_base_from(env_dir("XDG_CONFIG_HOME"), env_dir("HOME"), runtime_dir)
}

fn display_tag() -> String {
    let display = std::env::var("DISPLAY").unwrap_or_default();
    // `:0` 与 `:0.0` 是同一个显示。
    let display = match display.rsplit_once(':') {
        Some((host, n)) => format!("{host}:{}", n.split('.').next().unwrap_or(n)),
        None => display,
    };
    display
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == ':')
        .take(16)
        .collect::<String>()
        .replace(':', "_")
}

fn lock_path(dir: &Path) -> PathBuf {
    dir.join(format!("instance{}.lock", display_tag()))
}

fn socket_path(dir: &Path) -> PathBuf {
    dir.join(format!("ipc{}.sock", display_tag()))
}

/// 常驻进程持有的锁与套接字；析构时一并删除。
pub(super) struct Instance {
    dir: PathBuf,
    _lock: File,
}

impl Instance {
    /// `None`：已有常驻进程持有锁。
    pub fn claim(dir: PathBuf) -> std::io::Result<Option<Self>> {
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(lock_path(&dir))?;
        // SAFETY: 描述符在调用期间有效。
        if unsafe { flock(lock.as_raw_fd(), LOCK_EX_NB) } != 0 {
            return Ok(None);
        }
        Ok(Some(Self { dir, _lock: lock }))
    }

    /// 监听 IPC；`handle` 收到一行命令并返回应答。
    pub fn serve(&self, handle: impl Fn(&str) -> String + Send + 'static) -> std::io::Result<()> {
        let path = socket_path(&self.dir);
        // 持有锁的情况下残留的套接字必然是过期的。
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        std::thread::Builder::new()
            .name("ipc".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let timeout = Some(Duration::from_millis(500));
                    let _ = stream.set_read_timeout(timeout);
                    let _ = stream.set_write_timeout(timeout);
                    let mut command = String::new();
                    if (&mut stream).take(128).read_to_string(&mut command).is_ok() {
                        let _ = stream.write_all(handle(command.trim()).as_bytes());
                    }
                }
            })?;
        Ok(())
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = fs::remove_file(socket_path(&self.dir));
        let _ = fs::remove_file(lock_path(&self.dir));
    }
}

fn request_at(path: &Path, command: &str) -> Option<String> {
    let mut stream = UnixStream::connect(path).ok()?;
    let timeout = Some(Duration::from_millis(500));
    stream.set_read_timeout(timeout).ok()?;
    stream.set_write_timeout(timeout).ok()?;
    stream.write_all(command.as_bytes()).ok()?;
    stream.shutdown(std::net::Shutdown::Write).ok()?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).ok()?;
    Some(reply)
}

/// 向常驻进程发送命令。
pub(super) fn request(command: &str) -> Option<String> {
    request_at(&socket_path(&runtime_dir()?), command)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ld-rt-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().mode() & 0o777
    }

    #[test]
    fn unsafe_runtime_dirs_fall_back_to_a_private_directory() {
        let tmp = scratch("rt");
        let good = tmp.join("xdg");
        DirBuilder::new().mode(0o700).create(&good).unwrap();
        let used = runtime_dir_from(Some(good.clone()), &tmp, None).unwrap();
        assert_eq!(used, good.join("letterdance"));
        assert_eq!(mode(&used), 0o700);

        let link = tmp.join("link");
        std::os::unix::fs::symlink(&good, &link).unwrap();
        let file = tmp.join("file");
        fs::write(&file, "").unwrap();
        for bad in [link, file, tmp.join("missing")] {
            let used = runtime_dir_from(Some(bad), &tmp, None).unwrap();
            assert_eq!(used, tmp.join(format!("letterdance-{}", euid())));
            assert_eq!(mode(&used), 0o700);
        }
    }

    #[test]
    fn invalid_config_home_falls_back() {
        let tmp = scratch("cfg");
        let file = tmp.join("file");
        fs::write(&file, "").unwrap();
        let home = tmp.join("home");
        fs::create_dir(&home).unwrap();
        let base = config_base_from(Some(file.clone()), Some(home.clone()), || None).unwrap();
        assert_eq!(base, home.join(".config"));
        assert_eq!(mode(&base.join("letterdance")), 0o700);
        let private = tmp.join("private");
        assert_eq!(
            config_base_from(Some(file.clone()), Some(file), || Some(private.clone())),
            Some(private)
        );
    }

    #[test]
    fn second_claim_is_refused_and_ipc_round_trips_then_cleans_up() {
        let dir = scratch("ipc");
        let first = Instance::claim(dir.clone()).unwrap().unwrap();
        assert!(Instance::claim(dir.clone()).unwrap().is_none());
        first.serve(|cmd| format!("got {cmd}")).unwrap();
        assert_eq!(mode(&socket_path(&dir)), 0o600);
        assert_eq!(mode(&lock_path(&dir)), 0o600);
        assert_eq!(
            request_at(&socket_path(&dir), "show-settings").as_deref(),
            Some("got show-settings")
        );
        drop(first);
        assert!(!socket_path(&dir).exists() && !lock_path(&dir).exists());
    }
}
