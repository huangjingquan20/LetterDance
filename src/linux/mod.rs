//! Linux (X11) 后端。
//!
//! - 文字与光标位置：AT-SPI2 无障碍接口的 `text-changed:insert` 事件（输入法整词上屏天然支持）。
//! - 按键门控：XInput2 原始按键，只记录时间与是否按着 Ctrl，不记录键值。
//! - 字形：XGetImage 截取目标程序实际绘制的像素。
//! - 浮层：override-redirect 透明窗口（无合成器时改用 Shape 裁剪）。

mod atspi;
mod geometry;
mod gtk;
mod overlay;
mod pacer;
mod runtime;
mod settings;
mod stats;
mod tray;
mod ui;
mod visual_diff;
mod visual_fallback;
mod watch;
mod x11;

pub(crate) use runtime::config_base;

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{unbounded, RecvTimeoutError, Sender};

use crate::animator::Animator;
use crate::config::{Config, PerformanceTier};
use crate::events::SpawnGlyphEvent;

pub(crate) enum Msg {
    CancelAll,
    Spawn {
        events: Vec<SpawnGlyphEvent>,
        is_ime_commit: bool,
        generation: u64,
    },
    Toggle,
    Reload,
    /// 打开或唤起设置 / 诊断窗口。
    ShowWindow {
        diagnostics: bool,
    },
    SetTier(PerformanceTier),
    /// 配置已更新，刷新托盘勾选状态。
    ConfigChanged,
    Quit,
}

#[derive(Clone)]
pub(crate) struct Shared {
    config: Arc<RwLock<Arc<Config>>>,
    config_stamp: Arc<Mutex<Option<(SystemTime, u64)>>>,
    pub config_path: PathBuf,
    pub enabled: Arc<AtomicBool>,
    /// 最近一次按键：`(相对 start 的毫秒数 + 1) << 1 | 是否按着 Ctrl`；0 表示从未按键。
    last_key: Arc<AtomicU64>,
    /// 最近一次按键是回车（终端里回车后的命令输出不是用户键入的字）。
    last_key_return: Arc<AtomicBool>,
    /// 删除事件代次，用来丢弃删除之前排队的插入。
    pub generation: Arc<AtomicU64>,
    pub start: Instant,
    pub tx: Sender<Msg>,
    pub stats: Arc<stats::Stats>,
    pub debug: bool,
}

impl Shared {
    fn new(config_path: PathBuf, tx: Sender<Msg>, debug: bool) -> Self {
        let stamp_before = settings::stamp(&config_path);
        let config = settings::load(&config_path).unwrap_or_else(|err| {
            warn(format_args!(
                "配置 {} {err}；本次使用默认设置",
                config_path.display()
            ));
            Config::default()
        });
        Self {
            enabled: Arc::new(AtomicBool::new(config.enabled)),
            config: Arc::new(RwLock::new(Arc::new(config))),
            config_stamp: Arc::new(Mutex::new(
                stamp_before.or_else(|| settings::stamp(&config_path)),
            )),
            config_path,
            last_key: Arc::new(AtomicU64::new(0)),
            last_key_return: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            start: Instant::now(),
            tx,
            stats: Arc::default(),
            debug,
        }
    }

    pub fn config(&self) -> Arc<Config> {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 重新读取配置；文件无效时保留当前设置。
    pub fn reload(&self) {
        let stamp = settings::stamp(&self.config_path);
        *self.config_stamp.lock().unwrap_or_else(|e| e.into_inner()) = stamp;
        match settings::load(&self.config_path) {
            Ok(next) => {
                // 只有文件里的 enabled 真的改了才覆盖运行时开关（保留快捷键暂停状态）。
                if next.enabled != self.config().enabled {
                    self.enabled.store(next.enabled, Ordering::Relaxed);
                }
                *self.config.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(next);
                self.log(format_args!("config reloaded"));
                let _ = self.tx.send(Msg::ConfigChanged);
            }
            Err(err) => warn(format_args!(
                "配置 {} {err}；保留当前设置",
                self.config_path.display()
            )),
        }
    }

    /// 文件修改后自动生效（只在有输入时检查，空闲时零开销）。
    pub fn reload_if_changed(&self) {
        let now = settings::stamp(&self.config_path);
        let changed =
            now.is_some() && *self.config_stamp.lock().unwrap_or_else(|e| e.into_inner()) != now;
        if changed {
            self.reload();
        }
    }

    /// 快捷键 / 托盘切换开关，并写回配置让设置窗口与重启后保持一致。
    pub fn toggle(&self) -> bool {
        let on = !self.enabled.load(Ordering::Relaxed);
        self.enabled.store(on, Ordering::Relaxed);
        match settings::persist_enabled(&self.config_path, on) {
            Ok(()) => {
                let mut current = self.config.write().unwrap_or_else(|e| e.into_inner());
                let mut next = Config::clone(&current);
                next.enabled = on;
                *current = Arc::new(next);
            }
            Err(err) => self.log(format_args!("switch not saved: {err}")),
        }
        on
    }

    pub fn mark_return(&self, is_return: bool) {
        self.last_key_return.store(is_return, Ordering::Relaxed);
    }

    pub fn last_key_was_return(&self) -> bool {
        self.last_key_return.load(Ordering::Relaxed)
    }

    pub fn mark_key(&self, ctrl: bool) {
        let ms = self.start.elapsed().as_millis() as u64 + 1;
        self.last_key
            .store(ms << 1 | u64::from(ctrl), Ordering::Relaxed);
    }

    pub fn key_within(&self, window: Duration) -> bool {
        let last = self.last_key.load(Ordering::Relaxed) >> 1;
        let now = self.start.elapsed().as_millis() as u64 + 1;
        last != 0 && now.saturating_sub(last) <= window.as_millis() as u64
    }

    pub fn last_key_was_shortcut(&self) -> bool {
        self.last_key.load(Ordering::Relaxed) & 1 == 1
    }

    pub fn log(&self, line: std::fmt::Arguments<'_>) {
        if self.debug {
            // 忽略写失败：stderr 管道关闭时不能让进程崩溃。
            let _ = writeln!(
                std::io::stderr(),
                "[letterdance {:>8}ms] {line}",
                self.start.elapsed().as_millis()
            );
        }
    }
}

pub(crate) fn warn(line: std::fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stderr(), "LetterDance: {line}");
}

const HELP: &str = "LetterDance (Linux / X11)
用法: letter_dance [--settings|--diagnostics|--autostart|--quit] [--debug] [--diagnose] [--version] [--help]
  （无参数）   启动或唤起，并打开“参数设置与打字试打体验”窗口
  --autostart 静默启动到托盘
  --settings  启动或唤起，打开设置窗口
  --diagnostics 启动或唤起，打开运行状态与故障诊断页
  --quit      退出当前显示器会话的常驻进程
  --debug     向 stderr 输出运行日志（不含任何输入内容）
  --diagnose  检查 X11 / 合成器 / 无障碍总线 / 托盘 / 配置 后退出
快捷键: Ctrl+Alt+Shift+K 暂停/恢复";

const WAYLAND_HINT: &str =
    "检测到 Wayland 会话，本版本仅支持 X11（XWayland 里也无法全局截图和读取按键）。\
请注销后在登录界面选择 “Xorg / X11” 会话再运行。";

/// Wayland 会话里残留的 `GDK_BACKEND=wayland` 会让设置窗口起不来：本程序只走 X11。
fn force_x11_backend() {
    let set = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    let needs_override = set("GDK_BACKEND").is_some_and(|v| v != "x11");
    if set("DISPLAY").is_some() && needs_override {
        // 仅在 `main` 开头、任何线程启动之前调用。
        std::env::set_var("GDK_BACKEND", "x11");
    }
}

pub fn run() -> i32 {
    force_x11_backend();
    let mut debug = std::env::var_os("LETTERDANCE_DEBUG").is_some();
    let mut quit = false;
    let mut diagnose = false;
    let mut autostart = false;
    let mut diagnostics = false;
    let mut ui_only = false;
    for arg in std::env::args_os().skip(1) {
        match arg.to_str() {
            Some("--quit") => quit = true,
            Some("--debug") => debug = true,
            Some("--diagnose") => diagnose = true,
            Some("--autostart") => autostart = true,
            Some("--settings") => diagnostics = false,
            Some("--diagnostics") => diagnostics = true,
            // 内部参数：由常驻进程启动的窗口进程。
            Some("--ui") => ui_only = true,
            Some("--version") => {
                println!("letter_dance {}", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            Some("--help" | "-h") => {
                println!("{HELP}");
                return 0;
            }
            _ => {
                eprintln!("未知参数: {}\n{HELP}", arg.to_string_lossy());
                return 2;
            }
        }
    }
    if quit {
        if runtime::request("quit").as_deref() == Some("ok") {
            return 0;
        }
        warn(format_args!("无法联系当前 X11 会话的 LetterDance 进程"));
        return 1;
    }
    if diagnose {
        return run_diagnose();
    }
    if ui_only {
        return run_window(diagnostics);
    }
    match run_app(debug, (!autostart).then_some(diagnostics)) {
        Ok(()) => 0,
        Err(err) => {
            warn(format_args!("启动或运行失败: {err}"));
            1
        }
    }
}

fn is_wayland(wayland_display: Option<&str>, session_type: Option<&str>) -> bool {
    if session_type.is_some_and(|v| v.eq_ignore_ascii_case("x11")) {
        return false;
    }
    wayland_display.is_some_and(|v| !v.is_empty())
        || session_type.is_some_and(|v| v.eq_ignore_ascii_case("wayland"))
}

fn wayland_session() -> bool {
    let var = |n| std::env::var(n).ok();
    is_wayland(
        var("WAYLAND_DISPLAY").as_deref(),
        var("XDG_SESSION_TYPE").as_deref(),
    )
}

fn run_window(diagnostics: bool) -> i32 {
    match ui::run(diagnostics) {
        Ok(()) => 0,
        Err(err) => {
            let path = Config::config_path();
            warn(format_args!(
                "无法打开设置窗口: {err}；改为打开配置文件 {}",
                path.display()
            ));
            tray::open_config(path);
            // 等后台 xdg-open 结束，否则进程退出会丢掉它。
            std::thread::sleep(Duration::from_secs(2));
            1
        }
    }
}

/// (结果, 项目, 说明)；`None` 表示仅供参考、不影响退出码。
type Check = (Option<bool>, &'static str, String);

fn diagnose_report() -> Vec<Check> {
    let check = |name, result: Result<String, String>| match result {
        Ok(detail) => (Some(true), name, detail),
        Err(detail) => (Some(false), name, detail),
    };
    let mut out = Vec::new();
    if wayland_session() {
        out.push(check("会话", Err(WAYLAND_HINT.into())));
    }
    out.push(check("X11", x11::probe()));
    out.push((
        None,
        "Wayland",
        if wayland_session() {
            "当前是 Wayland 会话"
        } else {
            "未使用（X11 会话）"
        }
        .into(),
    ));
    for (name, ok, detail) in x11::environment() {
        out.push((ok, name, detail));
    }
    out.push(check("AT-SPI2", atspi::probe()));
    out.push(match tray::probe() {
        Ok(detail) => (Some(true), "系统托盘 (SNI)", detail),
        Err(detail) => (
            None,
            "系统托盘 (SNI)",
            format!("{detail}，可用 --quit 退出"),
        ),
    });
    out.push((None, "输入法 (IME)", input_method()));
    let path = Config::config_path();
    out.push(check(
        "配置",
        settings::load(&path)
            .map(|_| path.display().to_string())
            .map_err(|e| format!("{} {e}", path.display())),
    ));
    out.push((
        None,
        "运行状态",
        match overlay::instance_running() {
            Ok(true) => "LetterDance 正在运行",
            Ok(false) => "LetterDance 未运行",
            Err(_) => "无法查询",
        }
        .into(),
    ));
    out.push((
        None,
        "开机自启",
        if tray::autostart_enabled() {
            "已开启"
        } else {
            "未开启"
        }
        .into(),
    ));
    out
}

/// 只看环境变量与正在运行的输入法进程。
fn input_method() -> String {
    let var = |name| std::env::var(name).unwrap_or_default();
    let running: Vec<&str> = ["fcitx5", "fcitx", "ibus-daemon"]
        .into_iter()
        .filter(|want| {
            std::fs::read_dir("/proc").is_ok_and(|entries| {
                entries.flatten().any(|e| {
                    std::fs::read_to_string(e.path().join("comm"))
                        .is_ok_and(|comm| comm.trim() == *want)
                })
            })
        })
        .collect();
    format!(
        "运行中: {}；GTK_IM_MODULE={} QT_IM_MODULE={} XMODIFIERS={}",
        if running.is_empty() {
            "无".to_string()
        } else {
            running.join(", ")
        },
        var("GTK_IM_MODULE"),
        var("QT_IM_MODULE"),
        var("XMODIFIERS"),
    )
}

fn render_report(checks: &[Check]) -> String {
    checks
        .iter()
        .map(|(ok, name, detail)| {
            let tag = match ok {
                Some(true) => "[ OK ]",
                Some(false) => "[FAIL]",
                None => "[INFO]",
            };
            format!("{tag} {name}: {detail}\n")
        })
        .collect()
}

fn run_diagnose() -> i32 {
    let checks = diagnose_report();
    print!("{}", render_report(&checks));
    i32::from(checks.iter().any(|c| c.0 == Some(false)))
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

fn spawn_signal_thread(tx: Sender<Msg>) -> Result<(), BoxError> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGHUP, SIGINT, SIGTERM])?;
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            for signal in signals.forever() {
                let _ = tx.send(if signal == SIGHUP {
                    Msg::Reload
                } else {
                    Msg::Quit
                });
            }
        })?;
    Ok(())
}

type Tray = Arc<Mutex<Option<ksni::blocking::Handle<tray::AppTray>>>>;

/// 没有托盘宿主或会话总线时仍可用快捷键与配置文件控制；注册放后台，不拖慢启动。
fn spawn_tray(shared: Shared) -> Tray {
    let slot = Tray::default();
    let out = slot.clone();
    let spawned = std::thread::Builder::new()
        .name("tray-start".into())
        .spawn(move || match tray::spawn(shared) {
            Ok(handle) => *out.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle),
            Err(err) => warn(format_args!("托盘图标不可用: {err}")),
        });
    if let Err(err) = spawned {
        warn(format_args!("托盘图标不可用: {err}"));
    }
    slot
}

fn show_window(diagnostics: bool) {
    let flag = if diagnostics {
        "--diagnostics"
    } else {
        "--settings"
    };
    if let Err(err) = tray::spawn_self(&["--ui", flag]) {
        warn(format_args!("无法打开窗口: {err}"));
    }
}

/// 已有常驻进程：请它打开窗口；对方还在启动时稍等，实在联系不上就自己开。
fn wake_running(diagnostics: bool) {
    let command = if diagnostics {
        "show-diagnostics"
    } else {
        "show-settings"
    };
    for _ in 0..20 {
        if runtime::request(command).is_some_and(|r| r == "ok") {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    run_window(diagnostics);
}

fn serve_ipc(instance: &runtime::Instance, shared: &Shared) -> std::io::Result<()> {
    let (tx, stats) = (shared.tx.clone(), shared.stats.clone());
    instance.serve(move |command| {
        match command {
            "show-settings" => {
                let _ = tx.send(Msg::ShowWindow { diagnostics: false });
            }
            "show-diagnostics" => {
                let _ = tx.send(Msg::ShowWindow { diagnostics: true });
            }
            "quit" => {
                let _ = tx.send(Msg::Quit);
            }
            "stats" => return stats.render(),
            "reset-stats" => stats.reset(),
            _ => return "unknown".into(),
        }
        "ok".into()
    })
}

/// `open`：启动后要显示的窗口页（`None` 为静默自启）。
fn run_app(debug: bool, open: Option<bool>) -> Result<(), BoxError> {
    if wayland_session() {
        return Err(WAYLAND_HINT.into());
    }
    let mut overlay = overlay::Overlay::new()?;
    let dir = runtime::runtime_dir().ok_or("找不到可用的私有运行目录")?;
    let instance = runtime::Instance::claim(dir)?;
    let instance = match instance {
        Some(instance) if overlay.claim_single_instance()? => instance,
        _ => {
            match open {
                Some(diagnostics) => wake_running(diagnostics),
                None => eprintln!("LetterDance 已在运行。"),
            }
            return Ok(());
        }
    };

    let (tx, rx) = unbounded::<Msg>();
    // 尽早接管信号：之后任何时刻退出都会清理锁与套接字。
    spawn_signal_thread(tx.clone())?;
    let shared = Shared::new(Config::config_path(), tx.clone(), debug);
    // 设置窗口/编辑器保存后立即生效；监视失败时仍有“下次输入时重载”兜底。
    if let Err(err) = watch::spawn(&shared.config_path, tx) {
        warn(format_args!("无法监视配置文件: {err}"));
    }
    if let Err(err) = serve_ipc(&instance, &shared) {
        warn(format_args!("无法监听本地套接字: {err}"));
    }
    let claims = visual_fallback::Claims::default();
    let (key_tx, key_rx) = crossbeam_channel::bounded(64);
    x11::spawn_input_thread(shared.clone(), key_tx)?;
    atspi::spawn(shared.clone(), claims.clone())?;
    visual_fallback::spawn(shared.clone(), claims, key_rx)?;
    let tray = spawn_tray(shared.clone());
    let refresh_tray = || {
        if let Some(t) = tray.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            t.update(|_| {});
        }
    };
    shared.log(format_args!(
        "ready, config={}",
        shared.config_path.display()
    ));
    if let Some(diagnostics) = open {
        show_window(diagnostics);
    }

    let mut animator = Animator::new();
    // AT-SPI 事件就是真实插入，不需要 Windows 版按屏幕位置做的 30 秒防重。
    animator.set_position_history(false);
    animator.set_opaque_landing(true);
    let mut pacer = pacer::Pacer::default();
    let mut scale = 1.0f32;
    'main: loop {
        // 空闲时完全阻塞；动画中按固定节拍醒来。
        let first = match pacer.due() {
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(due) => rx.recv_timeout(due.saturating_duration_since(Instant::now())),
        };
        let mut spawned = false;
        let mut pending = match first {
            Ok(msg) => Some(msg),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        while let Some(msg) = pending {
            match msg {
                Msg::Spawn {
                    events,
                    is_ime_commit,
                    generation,
                } => {
                    if shared.enabled.load(Ordering::Relaxed)
                        && generation == shared.generation.load(Ordering::SeqCst)
                    {
                        scale = events.first().map_or(1.0, |e| e.dpi_scale);
                        stats::bump(&shared.stats.particle_batches);
                        shared
                            .stats
                            .glyphs_spawned
                            .fetch_add(events.len() as u64, Ordering::Relaxed);
                        animator.spawn_batch(
                            events,
                            is_ime_commit,
                            &shared.config(),
                            Instant::now(),
                        );
                        spawned = true;
                    }
                }
                Msg::CancelAll => animator.cancel_all(),
                Msg::Toggle => {
                    let on = shared.toggle();
                    if !on {
                        animator.cancel_all();
                    }
                    refresh_tray();
                    shared.log(format_args!("enabled={on}"));
                }
                Msg::Reload => shared.reload(),
                Msg::ShowWindow { diagnostics } => show_window(diagnostics),
                Msg::SetTier(tier) => {
                    if let Err(err) = settings::persist_tier(&shared.config_path, tier) {
                        warn(format_args!("无法保存性能档位: {err}"));
                    }
                    shared.reload();
                    refresh_tray();
                }
                Msg::ConfigChanged => {
                    if !shared.enabled.load(Ordering::Relaxed) {
                        animator.cancel_all();
                    }
                    refresh_tray();
                }
                Msg::Quit => break 'main,
            }
            pending = rx.try_recv().ok();
        }

        let now = Instant::now();
        animator.prune_expired(now);
        if animator.is_empty() {
            overlay.hide()?;
            pacer.stop();
            continue;
        }
        if !spawned && pacer.due().is_some_and(|due| now < due) {
            continue;
        }
        let cfg = shared.config();
        pacer.rendered(now, pacer::frame_interval(cfg.performance_tier));
        let snapshots = animator.snapshots(now);
        if let Some(bounds) = geometry::overlay_bounds(&snapshots, &cfg, scale) {
            let began = shared.debug.then(Instant::now);
            let uploaded = overlay.render(&snapshots, bounds)?;
            if uploaded {
                stats::bump(&shared.stats.overlay_frames);
            }
            if let Some(began) = began {
                overlay.sync()?;
                shared.log(format_args!("ft_us={}", began.elapsed().as_micros()));
                shared.log(format_args!(
                    "frame particles={} uploaded={uploaded} bbox=({},{},{},{})",
                    snapshots.len(),
                    bounds.left,
                    bounds.top,
                    bounds.right,
                    bounds.bottom
                ));
            }
        }
    }
    overlay.hide()?;
    if let Some(t) = tray.lock().unwrap_or_else(|e| e.into_inner()).take() {
        t.shutdown().wait();
    }
    shared.log(format_args!("bye"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(name: &str) -> Shared {
        let path = std::env::temp_dir().join(format!(
            "ld-shared-{}-{name}/config.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        Shared::new(path, unbounded().0, false)
    }

    #[test]
    fn key_gate_and_shortcut_flag() {
        let s = shared("key");
        assert!(!s.key_within(Duration::from_secs(1)));
        s.mark_key(false);
        assert!(s.key_within(Duration::from_secs(1)) && !s.last_key_was_shortcut());
        s.mark_key(true);
        assert!(s.last_key_was_shortcut());
        std::thread::sleep(Duration::from_millis(15));
        assert!(!s.key_within(Duration::from_millis(5)));
    }

    #[test]
    fn edited_config_applies_and_broken_edit_keeps_previous() {
        let s = shared("reload");
        s.enabled.store(false, Ordering::Relaxed);
        std::fs::write(&s.config_path, "config_version = 6\nduration_ms = 150\n").unwrap();
        s.reload_if_changed();
        assert_eq!(s.config().duration_ms, 150);
        assert!(
            !s.enabled.load(Ordering::Relaxed),
            "hotkey pause survives unrelated edits"
        );
        std::fs::write(&s.config_path, "duration_ms = = =").unwrap();
        s.reload_if_changed();
        assert_eq!(s.config().duration_ms, 150);
    }

    #[test]
    fn corrupt_config_at_startup_falls_back_to_defaults() {
        let path = std::env::temp_dir().join(format!("ld-corrupt-{}.toml", std::process::id()));
        std::fs::write(&path, "][").unwrap();
        let s = Shared::new(path.clone(), unbounded().0, false);
        assert_eq!(s.config().duration_ms, Config::default().duration_ms);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn wayland_detection() {
        assert!(is_wayland(Some("wayland-0"), None));
        assert!(is_wayland(None, Some("Wayland")));
        assert!(!is_wayland(Some("wayland-0"), Some("x11")));
        assert!(!is_wayland(Some(""), Some("x11")));
        assert!(!is_wayland(None, None));
    }
}
