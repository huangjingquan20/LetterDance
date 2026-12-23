//! StatusNotifierItem 托盘（纯 D-Bus，无需 GTK / AppIndicator 开发库）。

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;

use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{CheckmarkItem, RadioGroup, RadioItem, StandardItem, SubMenu};

use super::{Msg, Shared};
use crate::config::PerformanceTier;

const TIERS: [(PerformanceTier, &str); 3] = [
    (PerformanceTier::High, "高刷流畅 (120 FPS)"),
    (PerformanceTier::Balanced, "均衡推荐 (60 FPS)"),
    (PerformanceTier::Eco, "极致省电 (30 FPS)"),
];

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
    Some(
        super::runtime::config_base()?
            .join("autostart")
            .join("letterdance.desktop"),
    )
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
    // GLib 在展开 %% 之前就检查首个参数是否存在，程序路径含 % 时会拒绝整个条目；
    // 让 env 做首个参数即可（含 = 的路径会被 env 当成赋值，不套）。
    if path.contains('%') && !path.contains('=') {
        out.insert_str(0, "env ");
    }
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
    fs::write(&path, autostart_entry(&exe.to_string_lossy()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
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

/// 终端编辑器需要套一个终端窗口。
fn in_terminal(editor: &str) -> bool {
    let name = Path::new(editor).file_name().and_then(|n| n.to_str());
    matches!(
        name,
        Some("vi" | "vim" | "nvim" | "nano" | "micro" | "emacs-nox" | "hx")
    )
}

/// `xdg-open` 之后依次尝试的编辑器命令。
fn editor_commands(visual: Option<String>, editor: Option<String>) -> Vec<Vec<String>> {
    let mut out = vec![vec!["xdg-open".to_string()]];
    for value in [visual, editor].into_iter().flatten() {
        let words: Vec<String> = value.split_whitespace().map(str::to_string).collect();
        let Some(first) = words.first() else { continue };
        if in_terminal(first) {
            for terminal in ["x-terminal-emulator", "xterm"] {
                let mut command = vec![terminal.to_string(), "-e".to_string()];
                command.extend(words.clone());
                out.push(command);
            }
        } else {
            out.push(words);
        }
    }
    for fallback in [
        "mousepad",
        "gedit",
        "gnome-text-editor",
        "kate",
        "xed",
        "pluma",
    ] {
        out.push(vec![fallback.to_string()]);
    }
    for terminal in ["x-terminal-emulator", "xterm"] {
        out.push(vec![terminal.into(), "-e".into(), "nano".into()]);
    }
    out
}

/// 依次运行候选命令直到一个成功；`status` 会等待并回收子进程。
fn run_first(commands: &[Vec<String>], path: &Path) -> bool {
    commands.iter().any(|command| {
        Command::new(&command[0])
            .args(&command[1..])
            .arg(path)
            .status()
            .is_ok_and(|status| status.success())
    })
}

/// 打开配置文件；在后台线程回收子进程，避免僵尸进程和阻塞托盘。
pub(super) fn open_config(path: PathBuf) {
    let spawned = std::thread::Builder::new()
        .name("xdg-open".into())
        .spawn(move || {
            if !path.exists() {
                let _ = crate::config::Config::default().save_to(&path);
            }
            let var = |name| std::env::var(name).ok();
            if !run_first(&editor_commands(var("VISUAL"), var("EDITOR")), &path) {
                super::warn(format_args!(
                    "没有可用的编辑器，请手动编辑 {}",
                    path.display()
                ));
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

fn send(t: &AppTray, msg: Msg) {
    let _ = t.shared.tx.send(msg);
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
        send(self, Msg::ShowWindow { diagnostics: false });
    }

    fn secondary_activate(&mut self, _x: i32, _y: i32) {
        send(self, Msg::Toggle);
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
            item("参数设置与打字试打体验", |t| {
                send(t, Msg::ShowWindow { diagnostics: false })
            }),
            item("运行状态与故障诊断…", |t| {
                send(t, Msg::ShowWindow { diagnostics: true })
            }),
            ksni::MenuItem::Separator,
            SubMenu {
                label: "性能档位".into(),
                submenu: vec![RadioGroup {
                    selected: TIERS
                        .iter()
                        .position(|t| t.0 == self.shared.config().performance_tier)
                        .unwrap_or(1),
                    select: Box::new(|t: &mut Self, index| {
                        if let Some(&(tier, _)) = TIERS.get(index) {
                            send(t, Msg::SetTier(tier));
                        }
                    }),
                    options: TIERS
                        .iter()
                        .map(|t| RadioItem {
                            label: t.1.into(),
                            ..Default::default()
                        })
                        .collect(),
                }
                .into()],
                ..Default::default()
            }
            .into(),
            item("打开配置文件 (config.toml)", |t| {
                open_config(t.shared.config_path.clone())
            }),
            item("重新加载配置", |t| send(t, Msg::Reload)),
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
        assert_eq!(exec_quote("/a b/100%/x"), "env \"/a b/100%%/x\"");
        assert_eq!(exec_quote("/$x"), r#""/\\$x""#);
        assert!(autostart_entry("/x").contains("Exec=\"/x\" --autostart\n"));
    }

    #[test]
    fn menu_offers_every_action_and_clicks_route_correctly() {
        let path = std::env::temp_dir().join(format!("ld-menu-{}/config.toml", std::process::id()));
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut tray = AppTray {
            shared: Shared::new(path, tx, false),
        };
        let labels: Vec<String> = tray
            .menu()
            .into_iter()
            .filter_map(|m| match m {
                ksni::MenuItem::Standard(i) => Some(i.label),
                ksni::MenuItem::Checkmark(i) => Some(i.label),
                ksni::MenuItem::SubMenu(i) => Some(i.label),
                _ => None,
            })
            .collect();
        assert_eq!(labels.len(), 8, "{labels:?}");
        tray.activate(0, 0);
        assert!(matches!(
            rx.try_recv(),
            Ok(Msg::ShowWindow { diagnostics: false })
        ));
        tray.secondary_activate(0, 0);
        assert!(matches!(rx.try_recv(), Ok(Msg::Toggle)));
    }

    #[test]
    fn config_opener_falls_back_past_failures_and_wraps_terminal_editors() {
        let commands = editor_commands(None, Some("vim -n".into()));
        assert_eq!(commands[0], ["xdg-open"]);
        assert_eq!(commands[1], ["x-terminal-emulator", "-e", "vim", "-n"]);
        let chain = |names: &[&str]| {
            names
                .iter()
                .map(|n| vec![n.to_string()])
                .collect::<Vec<_>>()
        };
        assert!(run_first(
            &chain(&["ld-no-such-editor", "false", "true"]),
            Path::new("x")
        ));
        assert!(!run_first(&chain(&["false"]), Path::new("x")));
    }

    #[test]
    fn tray_icon_is_32x32_argb() {
        assert_eq!(icon(true).data.len(), 32 * 32 * 4);
    }
}
