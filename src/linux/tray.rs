//! StatusNotifierItem 托盘（纯 D-Bus，无需 GTK / AppIndicator 开发库）。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{CheckmarkItem, StandardItem};

use super::{Msg, Shared};

pub(super) struct AppTray {
    shared: Shared,
}

pub(super) fn probe() -> Result<String, String> {
    let conn = zbus::blocking::Connection::session().map_err(|e| format!("无会话总线: {e}"))?;
    let dbus = zbus::blocking::fdo::DBusProxy::new(&conn).map_err(|e| e.to_string())?;
    let name = "org.kde.StatusNotifierWatcher"
        .try_into()
        .map_err(|_| "bad name".to_string())?;
    match dbus.name_has_owner(name) {
        Ok(true) => Ok("StatusNotifier 托盘宿主可用".into()),
        _ => Err("没有 StatusNotifier 托盘宿主（GNOME 需安装 AppIndicator 扩展）".into()),
    }
}

pub(super) fn spawn(shared: Shared) -> Result<Handle<AppTray>, ksni::Error> {
    // 即使此刻还没有托盘宿主（开机自启早于面板），宿主出现后也会自动注册。
    AppTray { shared }.assume_sni_available(true).spawn()
}

fn autostart_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("autostart").join("letterdance.desktop"))
}

/// 按 Desktop Entry 规范给 `Exec` 参数加引号并转义。
fn exec_quote(path: &str) -> String {
    let mut out = String::from("\"");
    for c in path.chars() {
        match c {
            // 引号内需要反斜杠转义，而字符串值本身又要把反斜杠写成两个。
            '"' | '`' | '$' => {
                out.push_str(r"\\");
                out.push(c);
            }
            '\\' => out.push_str(r"\\\\"),
            '%' => out.push_str("%%"),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

fn autostart_entry(exe: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=LetterDance\nExec={} --autostart\nTerminal=false\n",
        exec_quote(exe)
    )
}

pub(super) fn set_autostart(enable: bool) -> std::io::Result<()> {
    let Some(path) = autostart_path() else {
        return Ok(());
    };
    if !enable {
        return fs::remove_file(path).or_else(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(e)
            }
        });
    }
    let exe = std::env::current_exe()?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, autostart_entry(&exe.to_string_lossy()))
}

pub(super) fn autostart_enabled() -> bool {
    autostart_path().is_some_and(|p| p.exists())
}

/// 再启动一个本程序（设置窗口等），后台回收子进程避免僵尸。
pub(super) fn spawn_self(args: &[&str]) -> std::io::Result<()> {
    // 升级覆盖安装后 `current_exe` 会带 " (deleted)"，此时仍可经 /proc/self/exe 启动。
    let exe = std::env::current_exe()
        .ok()
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("/proc/self/exe"));
    let mut child = std::process::Command::new(exe).args(args).spawn()?;
    std::thread::Builder::new()
        .name("reap".into())
        .spawn(move || {
            let _ = child.wait();
        })?;
    Ok(())
}

/// 用系统默认编辑器打开配置；在后台线程回收子进程，避免僵尸进程和阻塞托盘。
pub(super) fn open_config(path: PathBuf) {
    let spawned = std::thread::Builder::new()
        .name("xdg-open".into())
        .spawn(move || {
            if !path.exists() {
                let _ = crate::config::Config::default().save_to(&path);
            }
            match std::process::Command::new("xdg-open").arg(&path).status() {
                Ok(status) if status.success() => {}
                Ok(status) => super::warn(format_args!(
                    "xdg-open 失败（{status}），请手动编辑 {}",
                    path.display()
                )),
                Err(err) => super::warn(format_args!(
                    "无法运行 xdg-open: {err}，请手动编辑 {}",
                    path.display()
                )),
            }
        });
    if let Err(err) = spawned {
        super::warn(format_args!("无法打开配置文件: {err}"));
    }
}

/// 32x32 ARGB32（网络字节序）图标：启用时蓝底白箭头，暂停时灰底暂停符。
fn icon(active: bool) -> ksni::Icon {
    let (bg, fg): ([u8; 4], [u8; 4]) = if active {
        ([255, 59, 130, 246], [255, 255, 255, 255])
    } else {
        ([255, 128, 132, 140], [255, 214, 216, 220])
    };
    let mut data = Vec::with_capacity(32 * 32 * 4);
    for y in 0i32..32 {
        for x in 0i32..32 {
            let mark = if active {
                ((6..15).contains(&y) && (x - 16).abs() <= y - 6)
                    || ((15..26).contains(&y) && (13..20).contains(&x))
            } else {
                (8..24).contains(&y) && ((10..14).contains(&x) || (18..22).contains(&x))
            };
            // 圆角：角落像素透明。
            let (dx, dy) = ((6 - x).max(x - 25).max(0), (6 - y).max(y - 25).max(0));
            data.extend_from_slice(&if dx * dx + dy * dy > 40 {
                [0; 4]
            } else if mark {
                fg
            } else {
                bg
            });
        }
    }
    ksni::Icon {
        width: 32,
        height: 32,
        data,
    }
}

fn status_text(active: bool) -> &'static str {
    if active {
        "动效已启用 · Ctrl+Alt+Shift+K 暂停"
    } else {
        "动效已暂停 · Ctrl+Alt+Shift+K 恢复"
    }
}

fn open_window(t: &mut AppTray, flag: &str) {
    if let Err(err) = spawn_self(&[flag]) {
        super::warn(format_args!(
            "无法打开窗口: {err}，请编辑 {}",
            t.shared.config_path.display()
        ));
    }
}

impl ksni::Tray for AppTray {
    fn id(&self) -> String {
        "letterdance".into()
    }

    fn title(&self) -> String {
        if self.shared.enabled.load(Ordering::Relaxed) {
            "LetterDance".into()
        } else {
            "LetterDance（已暂停）".into()
        }
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "LetterDance".into(),
            description: status_text(self.shared.enabled.load(Ordering::Relaxed)).into(),
            ..Default::default()
        }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![icon(self.shared.enabled.load(Ordering::Relaxed))]
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.shared.tx.send(Msg::Toggle);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        let item = |label: &str, action: fn(&mut Self)| -> ksni::MenuItem<Self> {
            StandardItem {
                label: label.into(),
                activate: Box::new(action),
                ..Default::default()
            }
            .into()
        };
        vec![
            CheckmarkItem {
                label: "启用动效 (Ctrl+Alt+Shift+K)".into(),
                checked: self.shared.enabled.load(Ordering::Relaxed),
                activate: Box::new(|t: &mut Self| {
                    let _ = t.shared.tx.send(Msg::Toggle);
                }),
                ..Default::default()
            }
            .into(),
            item("设置 / Settings…", |t| open_window(t, "--settings")),
            item("环境诊断 / Diagnostics…", |t| {
                open_window(t, "--diagnostics")
            }),
            ksni::MenuItem::Separator,
            item("打开配置文件", |t| {
                open_config(t.shared.config_path.clone())
            }),
            item("重新加载配置", |t| {
                let _ = t.shared.tx.send(Msg::Reload);
            }),
            CheckmarkItem {
                label: "开机自启".into(),
                checked: autostart_enabled(),
                activate: Box::new(|_: &mut Self| {
                    if let Err(err) = set_autostart(!autostart_enabled()) {
                        eprintln!("设置开机自启失败: {err}");
                    }
                }),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            item("退出", |t| {
                let _ = t.shared.tx.send(Msg::Quit);
            }),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ksni::Tray as _;

    #[test]
    fn paused_icon_and_tooltip_follow_the_switch() {
        let path = std::env::temp_dir().join(format!("ld-tray-{}/config.toml", std::process::id()));
        let tray = AppTray {
            shared: Shared::new(path, crossbeam_channel::unbounded().0, false),
        };
        let look = |t: &AppTray| (t.icon_pixmap()[0].data.clone(), t.tool_tip().description);
        let active = look(&tray);
        tray.shared.enabled.store(false, Ordering::Relaxed);
        let paused = look(&tray);
        assert!(active.0 != paused.0 && active.1 != paused.1);
        // 暂停图标是灰色（无蓝色像素）。
        assert!(paused.0.chunks_exact(4).all(|p| p[1].abs_diff(p[3]) < 16));
        assert_eq!(paused.0.len(), 32 * 32 * 4);
    }

    #[test]
    fn autostart_exec_is_quoted_per_desktop_entry_spec() {
        assert_eq!(
            exec_quote("/usr/bin/letter_dance"),
            "\"/usr/bin/letter_dance\""
        );
        assert_eq!(exec_quote("/a b/100%/x"), "\"/a b/100%%/x\"");
        assert_eq!(exec_quote("/$x"), r#""/\\$x""#);
        assert!(autostart_entry("/x").contains("Exec=\"/x\" --autostart\n"));
    }

    #[test]
    fn tray_icon_is_32x32_argb() {
        assert_eq!(icon(true).data.len(), 32 * 32 * 4);
    }
}
