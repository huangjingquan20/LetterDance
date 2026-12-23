//! LetterDance 程序入口与主控调度循环。
//!
//! 核心职责：
//! 1. 进程最早期设置 `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`。
//! 2. 通过具名互斥锁确保单实例运行。
//! 3. 启动全局输入钩子线程、MTA 光标定位线程与隐藏控制窗口 / 托盘管理器。
//! 4. 双态主循环实现 **0% 空闲 CPU 占用**：
//!    - 空闲态（无存活粒子）：隐藏浮层并阻塞于 `GetMessageW` 零轮询休眠。
//!    - 活跃态（存在存活粒子）：按目标帧率驱动 Direct2D 动画并在结束瞬间立刻恢复休眠。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod animator;
mod capture;
mod caret_locator;
mod config;
mod debug_log;
mod env_check;
mod input_hook;
mod overlay;
mod settings_ui;
mod tray;
mod win_raii;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Shell::NIN_SELECT;
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW,
    DispatchMessageW, FindWindowW, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, IsChild,
    IsDialogMessageW, MessageBoxW, MsgWaitForMultipleObjects, PeekMessageW, PostMessageW,
    PostQuitMessage, RegisterClassExW, TranslateMessage, EVENT_SYSTEM_FOREGROUND, MB_ICONERROR,
    MB_OK, MSG, MSGFLT_ALLOW, PM_REMOVE, QS_ALLINPUT, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK,
    WM_LBUTTONUP, WM_MBUTTONUP, WM_RBUTTONUP, WNDCLASSEXW, WS_OVERLAPPED,
};

use animator::Animator;
use caret_locator::{CaretLocatorHandle, OverlayCommand};
use config::{is_autostart_enabled, set_autostart, Config, PerformanceTier};
use env_check::{open_or_focus_env_check, EnvCheckWindowManager};
use input_hook::{InputHookHandle, KeyInputEvent, KeyPayload};
use overlay::OverlayRenderer;
use settings_ui::{open_or_focus_settings, SettingsWindowManager};
use tray::{
    open_config_file, TrayManager, CMD_EXIT, CMD_OPEN_CONFIG, CMD_OPEN_ENV_CHECK,
    CMD_OPEN_PLAYGROUND, CMD_OPEN_SETTINGS, CMD_RELOAD_CONFIG, CMD_SYNC_UI_STATE,
    CMD_TIER_BALANCED, CMD_TIER_ECO, CMD_TIER_HIGH, CMD_TOGGLE_AUTOSTART, CMD_TOGGLE_ENABLED,
    EXIT_REQUEST_MAGIC, HOTKEY_TOGGLE_ID, WM_APP_ACTIVATE_UI, WM_APP_REQUEST_EXIT, WM_APP_TRAY,
    WM_APP_WAKE,
};
use win_raii::{current_module_instance, OwnedHandle, OwnedWindow};

const CONTROL_CLASS_NAME: PCWSTR = w!("LetterDanceControlClass");
/// Win32 Shell `NIN_KEYSELECT` (`NIN_SELECT | NINF_KEY = WM_USER + 1`)。
const NIN_KEYSELECT_MSG: u32 = NIN_SELECT + 1;
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static FOREGROUND_EVENT_TX: OnceLock<Sender<KeyInputEvent>> = OnceLock::new();

struct OwnedWinEventHook(HWINEVENTHOOK);

impl Drop for OwnedWinEventHook {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            // SAFETY: 仅销毁主线程注册且仍有效的前台窗口切换事件钩子。
            unsafe {
                let _ = UnhookWinEvent(self.0);
            }
        }
    }
}

unsafe extern "system" fn foreground_win_event_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    id_event_thread: u32,
    _dwms_event_time: u32,
) {
    notify_foreground(hwnd, id_event_thread);
}

fn notify_foreground(hwnd: HWND, id_event_thread: u32) {
    if hwnd.0.is_null() || id_event_thread == 0 {
        return;
    }
    if let Some(tx) = FOREGROUND_EVENT_TX.get() {
        let _ = tx.try_send(KeyInputEvent {
            payload: KeyPayload::FocusChanged,
            fg_hwnd: hwnd.0 as isize,
            fg_tid: id_event_thread,
            is_vk_packet: false,
            is_injected: false,
            timestamp: Instant::now(),
        });
    }
}

struct AppContext {
    config: Arc<RwLock<Config>>,
    config_path: PathBuf,
    enabled_flag: Arc<AtomicBool>,
    control_hwnd: HWND,
    capture_excluded: bool,
    tray: Option<TrayManager>,
    settings: SettingsWindowManager,
    env_check: EnvCheckWindowManager,
    overlay: OverlayRenderer,
    animator: Animator,
    should_quit: bool,
}

impl AppContext {
    fn toggle_enabled(&mut self) {
        let new_val = {
            let mut guard = self.config.write().expect("config lock poisoned");
            guard.enabled = !guard.enabled;
            let _ = guard.save_to(&self.config_path);
            guard.enabled
        };
        self.enabled_flag.store(new_val, Ordering::Release);
        if !new_val {
            self.animator = Animator::new();
            self.overlay.hide();
        }
        if let Some(ref mut tray) = self.tray {
            tray.update_state(new_val);
        }
        self.env_check.sync_from_config();
    }

    fn set_tier(&mut self, tier: PerformanceTier) {
        {
            let mut guard = self.config.write().expect("config lock poisoned");
            guard.performance_tier = tier;
            let _ = guard.save_to(&self.config_path);
        }
        self.env_check.sync_from_config();
    }

    fn sync_ui_from_memory(&mut self) {
        let (enabled, allow_capture) = {
            let guard = self.config.read().expect("config lock poisoned");
            (guard.enabled, guard.allow_screen_capture)
        };
        self.enabled_flag.store(enabled, Ordering::Release);
        let desired_excl = !allow_capture;
        if self.capture_excluded != desired_excl {
            let _ = self.overlay.set_capture_excluded(desired_excl);
            self.capture_excluded = self.overlay.is_capture_excluded();
        }
        self.settings.sync_from_config();
        self.env_check.sync_capture_excluded(self.capture_excluded);
        self.env_check.sync_from_config();
        if !enabled {
            self.animator = Animator::new();
            self.overlay.hide();
        }
        if let Some(ref mut tray) = self.tray {
            tray.update_state(enabled);
        }
    }

    fn reload_config(&mut self) {
        let (fresh, path, _) = Config::load_or_create_with_status();
        self.config_path = path.clone();
        self.settings.update_config_path(path.clone());
        self.env_check.update_config_path(path);
        let enabled = fresh.enabled;
        let desired_excl = !fresh.allow_screen_capture;
        {
            let mut guard = self.config.write().expect("config lock poisoned");
            *guard = fresh;
        }
        self.enabled_flag.store(enabled, Ordering::Release);
        if self.capture_excluded != desired_excl {
            let _ = self.overlay.set_capture_excluded(desired_excl);
            self.capture_excluded = self.overlay.is_capture_excluded();
        }
        self.overlay.clear_font_cache();
        self.settings.sync_from_config();
        self.env_check.sync_capture_excluded(self.capture_excluded);
        self.env_check.sync_from_config();
        if !enabled {
            self.animator = Animator::new();
            self.overlay.hide();
        }
        if let Some(ref mut tray) = self.tray {
            tray.update_state(enabled);
        }
    }
}

thread_local! {
    static APP_CTX: RefCell<Option<Rc<RefCell<AppContext>>>> = const { RefCell::new(None) };
}

fn has_minimized_arg<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter()
        .skip(1)
        .any(|a| matches!(a.as_ref(), "--autostart" | "--minimized"))
}

fn has_open_diag_arg<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter().skip(1).any(|a| a.as_ref() == "--open-diag")
}

#[allow(dead_code)]
fn has_welcome_arg<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter().skip(1).any(|a| a.as_ref() == "--welcome")
}

/// 当用户重复双击 `.exe` 或快捷方式时，唤醒已运行的后台实例弹出试打体验窗，避免看似“无反应”。
fn notify_existing_instance_to_show_ui() {
    // SAFETY: 按固定控制窗口类查找当前会话内已启动的 LetterDance 主控窗口。
    let Ok(existing) = (unsafe { FindWindowW(CONTROL_CLASS_NAME, None) }) else {
        return;
    };
    if existing.0.is_null() {
        return;
    }
    let mut pid: u32 = 0;
    // SAFETY: 查询已有实例 PID 并授予其置前焦点权限后发送自定义唤醒消息。
    unsafe {
        GetWindowThreadProcessId(existing, Some(&mut pid));
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        let _ = PostMessageW(existing, WM_APP_ACTIVATE_UI, WPARAM(0), LPARAM(0));
    }
}

fn parse_wait_pid_arg<I, S>(args: I) -> Option<u32>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.as_ref();
        if s == "--wait-pid" {
            return iter.next().and_then(|v| v.as_ref().trim().parse::<u32>().ok());
        }
        if let Some(rest) = s.strip_prefix("--wait-pid=") {
            return rest.trim().parse::<u32>().ok();
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MutexAttempt<T> {
    Acquired(T),
    Contended,
    Fatal,
}

fn retry_acquire_mutex<T, F>(
    wait_for_handoff: bool,
    timeout: Duration,
    poll_interval: Duration,
    mut try_once: F,
) -> Option<T>
where
    F: FnMut() -> MutexAttempt<T>,
{
    let deadline = if wait_for_handoff {
        Instant::now() + timeout
    } else {
        Instant::now()
    };

    loop {
        match try_once() {
            MutexAttempt::Acquired(val) => return Some(val),
            MutexAttempt::Contended => {
                if wait_for_handoff && Instant::now() < deadline {
                    std::thread::sleep(poll_interval);
                    continue;
                }
                return None;
            }
            MutexAttempt::Fatal => return None,
        }
    }
}

fn acquire_single_instance_mutex(wait_for_handoff: bool) -> Option<OwnedHandle> {
    retry_acquire_mutex(
        wait_for_handoff,
        Duration::from_secs(4),
        Duration::from_millis(50),
        || {
            // SAFETY: 创建本地会话作用域互斥锁，`OwnedHandle` 保证进程退出时释放。
            let mutex_handle = unsafe {
                CreateMutexW(None, false, w!("Local\\LetterDance_SingleInstance_V1"))
            };
            match mutex_handle {
                Ok(h) => {
                    // SAFETY: 紧随 `CreateMutexW` 查询 `GetLastError` 检查是否已存在实例。
                    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                        let _guard = OwnedHandle(h);
                        MutexAttempt::Contended
                    } else {
                        MutexAttempt::Acquired(OwnedHandle(h))
                    }
                }
                // 当高权限实例（管理员）尚在退出过程中持有互斥锁时，非提权/跨完整性级别打开会返回 `ERROR_ACCESS_DENIED`，
                // 属于正常的进程切换竞争，必须与 `ERROR_ALREADY_EXISTS` 一样继续等待释放。
                Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => MutexAttempt::Contended,
                Err(_) => MutexAttempt::Fatal,
            }
        },
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WriteDefaultConfigArg {
    Absent,
    Path(PathBuf),
    Invalid,
}

fn parse_write_default_config_arg<I, S>(args: I) -> WriteDefaultConfigArg
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.as_ref();
        if s == "--write-default-config" {
            let Some(next) = iter.next() else {
                return WriteDefaultConfigArg::Invalid;
            };
            let trimmed = next.as_ref().trim();
            if !trimmed.is_empty() {
                return WriteDefaultConfigArg::Path(PathBuf::from(trimmed));
            }
            return WriteDefaultConfigArg::Invalid;
        }
        if let Some(rest) = s.strip_prefix("--write-default-config=") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return WriteDefaultConfigArg::Path(PathBuf::from(trimmed));
            }
            return WriteDefaultConfigArg::Invalid;
        }
    }
    WriteDefaultConfigArg::Absent
}

fn is_valid_exit_request_wparam(wparam: WPARAM) -> bool {
    wparam.0 == EXIT_REQUEST_MAGIC
}

fn show_startup_error_dialog(detail: &str) {
    use windows::core::HSTRING;
    let title = HSTRING::from("LetterDance 启动失败");
    let body = HSTRING::from(format!(
        "LetterDance 初始化失败，无法启动打字动效：\n\n{detail}\n\n\
         排查建议：\n\
         1. 请确认系统为 Windows 10 (1703+) 或 Windows 11 64 位版本；\n\
         2. 若安装了 360 / 火绒 / 电脑管家等安全软件，请将 letter_dance.exe 加入信任白名单后重试。"
    ));
    // SAFETY: 仅在手动启动致命初始化失败时弹出标准模态错误提示框。
    unsafe {
        let _ = MessageBoxW(None, &body, &title, MB_OK | MB_ICONERROR);
    }
}

fn main() {
    // 0. 打包/构建辅助模式：导出与当前 `Config::default()` 完全一致的默认 `config.toml` 后立即退出，
    //    避免打包脚本手工维护重复配置模板导致漂移；若传入该开关但缺失有效路径则快速以非零码退出，
    //    绝不误启动 GUI 常驻主程序导致构建脚本挂起。
    match parse_write_default_config_arg(std::env::args()) {
        WriteDefaultConfigArg::Absent => {}
        WriteDefaultConfigArg::Path(out_path) => {
            if Config::default().save_to(&out_path).is_err() {
                std::process::exit(1);
            }
            return;
        }
        WriteDefaultConfigArg::Invalid => {
            std::process::exit(1);
        }
    }

    let _debug_log_path = debug_log::init_from_args();

    // 1. 最早阶段启用 Per-Monitor V2 DPI 感知，并在 Win10 1607 等旧系统上自动回退 V1。
    // SAFETY: 进程尚未创建任何窗口前调用 `SetProcessDpiAwarenessContext`。
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_err() {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
        }
    }

    // 2. 单实例互斥锁保护；若带 `--wait-pid`（提权重启移交），短暂等待旧实例退出释放锁；
    //    若为普通重复双击启动，则唤醒已运行的后台实例弹出试打体验窗后再退出。
    let wait_handoff = parse_wait_pid_arg(std::env::args()).is_some();
    let start_minimized = has_minimized_arg(std::env::args());
    let open_diag_requested = has_open_diag_arg(std::env::args());
    let Some(_single_instance) = acquire_single_instance_mutex(wait_handoff) else {
        if !wait_handoff {
            notify_existing_instance_to_show_ui();
        }
        return;
    };

    // 3. 加载或生成本地 `config.toml`（确保手动启动一律弹出交互体验窗，不受旧配置文件影响）。
    let (initial_cfg, config_path, _is_first_run) = Config::load_or_create_with_status();
    let initial_enabled = initial_cfg.enabled;
    let initial_exclude_capture = !initial_cfg.allow_screen_capture;
    if debug_log::is_enabled() {
        debug_log::log_event(
            "INIT",
            &format!(
                "config_loaded enabled={} dur_ms={} rise={} capture_excl={} fullscreen_pause={} cfg_path={}",
                initial_cfg.enabled,
                initial_cfg.duration_ms,
                initial_cfg.float_distance,
                initial_exclude_capture,
                initial_cfg.auto_disable_fullscreen,
                config_path.display()
            ),
        );
    }
    let enabled_flag = Arc::new(AtomicBool::new(initial_enabled));
    let shared_cfg = Arc::new(RwLock::new(initial_cfg));

    // 4. 创建隐藏控制窗口（使用普通 `WS_OVERLAPPED` 顶层隐藏窗口，以接收 `TaskbarCreated` 与全局热键）。
    let hinstance = current_module_instance();
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(control_wnd_proc),
        hInstance: hinstance,
        lpszClassName: CONTROL_CLASS_NAME,
        ..Default::default()
    };
    // SAFETY: 注册本进程隐藏控制窗口类。
    unsafe {
        let _ = RegisterClassExW(&wc);
    }

    // SAFETY: 创建不可见的控制消息窗口（不调用 `ShowWindow`），并放行跨完整性级别的唤醒与优雅退出消息。
    let control_hwnd = match unsafe {
        CreateWindowExW(
            Default::default(),
            CONTROL_CLASS_NAME,
            w!("LetterDanceControl"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        )
    } {
        Ok(h) => {
            let _ = unsafe {
                ChangeWindowMessageFilterEx(h, WM_APP_ACTIVATE_UI, MSGFLT_ALLOW, None)
            };
            let _ = unsafe {
                ChangeWindowMessageFilterEx(h, WM_APP_REQUEST_EXIT, MSGFLT_ALLOW, None)
            };
            OwnedWindow(h)
        }
        Err(err) => {
            if !start_minimized {
                show_startup_error_dialog(&format!("无法创建主控窗口：{err}"));
            }
            return;
        }
    };

    // 5. 初始化 Direct2D 透明浮层与 Win32 系统托盘。
    let overlay = match OverlayRenderer::new_with_capture_exclusion(initial_exclude_capture) {
        Ok(o) => o,
        Err(err) => {
            if !start_minimized {
                show_startup_error_dialog(&format!("初始化 Direct2D / 透明浮层失败：{err}"));
            }
            return;
        }
    };
    let capture_excluded = overlay.is_capture_excluded();
    let tray = TrayManager::new(control_hwnd.hwnd(), initial_enabled).ok();
    if let Some(ref t) = tray {
        TASKBAR_CREATED_MSG.store(t.taskbar_created_msg(), Ordering::Release);
    }

    let settings = SettingsWindowManager::new(Arc::clone(&shared_cfg), config_path.clone());
    let env_check = EnvCheckWindowManager::new();

    let ctx = Rc::new(RefCell::new(AppContext {
        config: Arc::clone(&shared_cfg),
        config_path,
        enabled_flag: Arc::clone(&enabled_flag),
        control_hwnd: control_hwnd.hwnd(),
        capture_excluded,
        tray,
        settings,
        env_check,
        overlay,
        animator: Animator::new(),
        should_quit: false,
    }));

    APP_CTX.with(|slot| {
        *slot.borrow_mut() = Some(Rc::clone(&ctx));
    });

    // 6. 建立两级有界解耦通道并启动后台定位线程与全局输入钩子线程。
    let (key_tx, key_rx) = crossbeam_channel::bounded(128);
    let (cmd_tx, cmd_rx) = crossbeam_channel::bounded::<OverlayCommand>(128);

    let mut locator_handle = match CaretLocatorHandle::start(
        key_tx.clone(),
        key_rx,
        cmd_tx,
        Arc::clone(&shared_cfg),
        control_hwnd.hwnd().0 as isize,
        WM_APP_WAKE,
    ) {
        Ok(h) => h,
        Err(err) => {
            APP_CTX.with(|slot| *slot.borrow_mut() = None);
            if !start_minimized {
                show_startup_error_dialog(&err);
            }
            return;
        }
    };

    let _ = FOREGROUND_EVENT_TX.set(key_tx.clone());
    // SAFETY: 主线程运行 `GetMessageW`/`PeekMessageW` 消息循环，注册低开销进程外前景切换监听以便提前预热基线。
    let _fg_event_hook = OwnedWinEventHook(unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(foreground_win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    });

    // 软件启动时已在前台的编辑框不会再触发前台切换事件。
    // SAFETY: 仅读取前台窗口及所属线程，失效句柄由 notify_foreground 忽略。
    unsafe {
        let hwnd = GetForegroundWindow();
        notify_foreground(hwnd, GetWindowThreadProcessId(hwnd, None));
    }
    let mut hook_handle = match InputHookHandle::start(key_tx, enabled_flag) {
        Ok(h) => h,
        Err(err) => {
            drop(locator_handle);
            APP_CTX.with(|slot| *slot.borrow_mut() = None);
            if !start_minimized {
                show_startup_error_dialog(&err);
            }
            return;
        }
    };

    // 6.5 根据启动方式决定初始界面：
    //     - 提权重启 (`--open-diag`) -> 自动打开故障诊断窗确认已进入管理员权限；
    //     - 开机自启 / 静默参数 (`--autostart` / `--minimized`) -> 静默驻留托盘；
    //     - 任何常规手动双击（无论是否首次运行）-> 立即打开试打体验窗，彻底告别“双击毫无反应”。
    if open_diag_requested {
        let (cfg, path, flag, ctrl_hwnd, cap_excluded) = {
            let state = ctx.borrow();
            (
                Arc::clone(&state.config),
                state.config_path.clone(),
                Arc::clone(&state.enabled_flag),
                state.control_hwnd,
                state.capture_excluded,
            )
        };
        open_or_focus_env_check(cfg, path, flag, ctrl_hwnd, cap_excluded);
    } else if !start_minimized {
        let (cfg, path, ctrl_hwnd) = {
            let state = ctx.borrow();
            (
                Arc::clone(&state.config),
                state.config_path.clone(),
                state.control_hwnd,
            )
        };
        open_or_focus_settings(cfg, path, ctrl_hwnd, true);
    }

    // 7. 运行双态（0% 空闲 CPU）主事件与动画循环。
    run_main_event_loop(&ctx, &cmd_rx);

    // 8. 按严格顺序优雅关闭：先摘除钩子与关闭输入通道 -> 退出定位线程 -> 关闭设置与自检窗 -> 清理托盘与窗口上下文。
    hook_handle.stop();
    locator_handle.stop();
    ctx.borrow().settings.close();
    ctx.borrow().env_check.close();
    APP_CTX.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

fn dispatch_dialog_message(ctx: &Rc<RefCell<AppContext>>, msg: &MSG) -> bool {
    let dialog_hwnds = {
        let state = ctx.borrow();
        [state.settings.active_hwnd(), state.env_check.active_hwnd()]
    };
    for dlg in dialog_hwnds.into_iter().flatten() {
        // SAFETY: 仅当消息目标属于该无模式对话框本身或其直接/嵌套子控件时才交由 `IsDialogMessageW` 处理，
        // 避免多个窗口同时打开时互相抢夺键盘焦点消息。
        let belongs_to_dlg =
            msg.hwnd == dlg || unsafe { IsChild(dlg, msg.hwnd).as_bool() };
        if belongs_to_dlg && unsafe { IsDialogMessageW(dlg, msg) }.as_bool() {
            return true;
        }
    }
    false
}

fn run_main_event_loop(ctx: &Rc<RefCell<AppContext>>, cmd_rx: &Receiver<OverlayCommand>) {
    let mut msg = MSG::default();

    loop {
        if ctx.borrow().should_quit {
            break;
        }

        // 先消费所有已就绪的粒子生成与撤销指令
        drain_overlay_commands(ctx, cmd_rx);

        let is_idle = ctx.borrow().animator.is_empty();

        if is_idle {
            // 空闲态：确保隐藏浮层窗口，随后阻塞于 `GetMessageW` 实现 0% 空闲 CPU 占用。
            ctx.borrow_mut().overlay.hide();

            // SAFETY: 阻塞等待下一个窗口/托盘/热键/`WM_APP_WAKE` 消息；收到 `WM_QUIT` 时返回 false。
            let has_msg = unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool();
            if !has_msg {
                break;
            }
            if !dispatch_dialog_message(ctx, &msg) {
                // SAFETY: 翻译与分发系统窗口消息至 `control_wnd_proc`。
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        } else {
            // 活跃态：非阻塞处理当前积压的 Win32 消息。
            // SAFETY: 非阻塞提取并移除队列消息。
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                if msg.message == windows::Win32::UI::WindowsAndMessaging::WM_QUIT {
                    ctx.borrow_mut().should_quit = true;
                    break;
                }
                if !dispatch_dialog_message(ctx, &msg) {
                    // SAFETY: 标准消息派发。
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
            if ctx.borrow().should_quit {
                break;
            }

            drain_overlay_commands(ctx, cmd_rx);

            let now = Instant::now();
            let (still_active, frame_wait_ms) = {
                let mut state_ref = ctx.borrow_mut();
                let state = &mut *state_ref;
                let (font_family, tier) = {
                    let cfg = state.config.read().expect("config lock poisoned");
                    (cfg.font_family.clone(), cfg.performance_tier)
                };
                state.animator.prune_expired(now);
                let active = state.overlay.render_frame(&state.animator, &font_family, now);
                (active, tier.frame_interval_ms())
            };

            if still_active {
                // 等待至下一帧间隔，若有新的输入唤醒消息或托盘操作立即唤醒，绝不空转 CPU。
                // SAFETY: 无内核对象数组时等待 `QS_ALLINPUT` 队列事件或精确超时。
                unsafe {
                    let _ = MsgWaitForMultipleObjects(None, false, frame_wait_ms, QS_ALLINPUT);
                }
            }
        }
    }
}

fn drain_overlay_commands(ctx: &Rc<RefCell<AppContext>>, cmd_rx: &Receiver<OverlayCommand>) {
    let now = Instant::now();
    let mut state = ctx.borrow_mut();
    let cfg_snapshot = state.config.read().expect("config lock poisoned").clone();
    while let Ok(cmd) = cmd_rx.try_recv() {
        match cmd {
            OverlayCommand::CancelAll => {
                state.animator.cancel_all();
                state.overlay.hide();
            }
            OverlayCommand::SpawnBatch {
                events,
                is_ime_commit,
            } => {
                if cfg_snapshot.enabled {
                    state
                        .animator
                        .spawn_batch(events, is_ime_commit, &cfg_snapshot, now);
                }
            }
        }
    }
}

fn dispatch_menu_command(rc: &Rc<RefCell<AppContext>>, cmd_id: u16) -> bool {
    match cmd_id {
        tray::CMD_TOGGLE_CAPTURE => {
            let mut app = rc.borrow_mut();
            {
                let mut cfg = app.config.write().expect("config lock poisoned");
                cfg.allow_screen_capture = !cfg.allow_screen_capture;
                let _ = cfg.save_to(&app.config_path);
            }
            app.sync_ui_from_memory();
        }
        CMD_TOGGLE_ENABLED => rc.borrow_mut().toggle_enabled(),
        CMD_OPEN_SETTINGS => {
            // 先释放 `AppContext` 借用后再创建/置前设置窗口，防止 `WM_ACTIVATE`/`WM_KILLFOCUS` 同步回流触发 `RefCell` 重入崩溃。
            let (cfg, path, ctrl_hwnd) = {
                let state = rc.borrow();
                (
                    Arc::clone(&state.config),
                    state.config_path.clone(),
                    state.control_hwnd,
                )
            };
            open_or_focus_settings(cfg, path, ctrl_hwnd, false);
        }
        CMD_OPEN_PLAYGROUND => {
            let (cfg, path, ctrl_hwnd) = {
                let state = rc.borrow();
                (
                    Arc::clone(&state.config),
                    state.config_path.clone(),
                    state.control_hwnd,
                )
            };
            open_or_focus_settings(cfg, path, ctrl_hwnd, true);
        }
        CMD_OPEN_ENV_CHECK => {
            // 同理先释放 `AppContext` 借用，避免自检窗口创建消息同步回流触发 `RefCell` 重入。
            let (cfg, path, flag, ctrl_hwnd, cap_excluded) = {
                let state = rc.borrow();
                (
                    Arc::clone(&state.config),
                    state.config_path.clone(),
                    Arc::clone(&state.enabled_flag),
                    state.control_hwnd,
                    state.capture_excluded,
                )
            };
            open_or_focus_env_check(cfg, path, flag, ctrl_hwnd, cap_excluded);
        }
        CMD_TIER_HIGH => rc.borrow_mut().set_tier(PerformanceTier::High),
        CMD_TIER_BALANCED => rc.borrow_mut().set_tier(PerformanceTier::Balanced),
        CMD_TIER_ECO => rc.borrow_mut().set_tier(PerformanceTier::Eco),
        CMD_OPEN_CONFIG => {
            let (path, cfg) = {
                let state = rc.borrow();
                let cfg = state.config.read().expect("config lock poisoned").clone();
                (state.config_path.clone(), cfg)
            };
            open_config_file(&path, &cfg);
        }
        CMD_RELOAD_CONFIG => rc.borrow_mut().reload_config(),
        CMD_SYNC_UI_STATE => rc.borrow_mut().sync_ui_from_memory(),
        CMD_TOGGLE_AUTOSTART => {
            let current = is_autostart_enabled();
            let _ = set_autostart(!current);
        }
        CMD_EXIT => {
            rc.borrow_mut().should_quit = true;
            // SAFETY: 请求退出当前线程消息循环。
            unsafe { PostQuitMessage(0) };
        }
        _ => return false,
    }
    true
}

unsafe extern "system" fn control_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let mut handled = false;

    APP_CTX.with(|slot| {
        let Some(rc) = slot.borrow().as_ref().cloned() else {
            return;
        };

        // 无锁检查 Explorer 重建任务栏广播，避免 `WM_ACTIVATE`/`WM_KILLFOCUS` 等消息借用 `RefCell`。
        let taskbar_msg = TASKBAR_CREATED_MSG.load(Ordering::Acquire);
        if taskbar_msg != 0 && msg == taskbar_msg {
            let mut state = rc.borrow_mut();
            let enabled = state.enabled_flag.load(Ordering::Acquire);
            if let Some(ref mut tray) = state.tray {
                tray.add_or_restore(enabled);
            }
            handled = true;
            return;
        }

        match msg {
            WM_APP_TRAY => {
                let mouse_msg = (lparam.0 as u32) & 0xFFFF;
                if mouse_msg == WM_LBUTTONUP
                    || mouse_msg == WM_LBUTTONDBLCLK
                    || mouse_msg == NIN_SELECT
                    || mouse_msg == NIN_KEYSELECT_MSG
                {
                    let (cfg, path, ctrl_hwnd) = {
                        let state = rc.borrow();
                        (
                            Arc::clone(&state.config),
                            state.config_path.clone(),
                            state.control_hwnd,
                        )
                    };
                    open_or_focus_settings(cfg, path, ctrl_hwnd, false);
                    handled = true;
                } else if mouse_msg == WM_MBUTTONUP {
                    rc.borrow_mut().toggle_enabled();
                    handled = true;
                } else if mouse_msg == WM_RBUTTONUP || mouse_msg == WM_CONTEXTMENU {
                    // 先复制所需状态并立刻释放 `RefCell` 借用，防止弹出菜单消息循环期间触发热键重入崩溃。
                    let (cfg, autostart) = {
                        let state = rc.borrow();
                        let cfg = state.config.read().expect("config lock poisoned").clone();
                        (cfg, is_autostart_enabled())
                    };
                    if let Ok(cmd_id) = TrayManager::show_tray_context_menu(hwnd, &cfg, autostart) {
                        if cmd_id != 0 {
                            let _ = dispatch_menu_command(&rc, cmd_id);
                        }
                    }
                    handled = true;
                }
            }
            WM_HOTKEY => {
                if wparam.0 as i32 == HOTKEY_TOGGLE_ID {
                    rc.borrow_mut().toggle_enabled();
                    handled = true;
                }
            }
            WM_COMMAND => {
                let cmd_id = (wparam.0 & 0xFFFF) as u16;
                handled = dispatch_menu_command(&rc, cmd_id);
            }
            WM_APP_ACTIVATE_UI => {
                let (cfg, path, ctrl_hwnd) = {
                    let state = rc.borrow();
                    (
                        Arc::clone(&state.config),
                        state.config_path.clone(),
                        state.control_hwnd,
                    )
                };
                open_or_focus_settings(cfg, path, ctrl_hwnd, true);
                handled = true;
            }
            WM_APP_REQUEST_EXIT => {
                if is_valid_exit_request_wparam(wparam) {
                    rc.borrow_mut().should_quit = true;
                    // SAFETY: 允许安装/卸载程序跨完整性级别请求当前实例优雅退出，避免升级或卸载残留。
                    unsafe { PostQuitMessage(0) };
                    handled = true;
                }
            }
            WM_APP_WAKE => {
                handled = true;
            }
            WM_DESTROY => {
                rc.borrow_mut().should_quit = true;
                // SAFETY: 窗口销毁时发出退出信号。
                unsafe { PostQuitMessage(0) };
                handled = true;
            }
            _ => {}
        }
    });

    if handled {
        LRESULT(0)
    } else {
        // SAFETY: 未拦截的窗口消息交由系统默认处理。
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_pid_arg_parser_extracts_valid_pid() {
        assert_eq!(parse_wait_pid_arg(["letter_dance.exe"]), None);
        assert_eq!(
            parse_wait_pid_arg(["letter_dance.exe", "--wait-pid", "12345"]),
            Some(12345)
        );
        assert_eq!(
            parse_wait_pid_arg(["letter_dance.exe", "--wait-pid=9876"]),
            Some(9876)
        );
        assert_eq!(
            parse_wait_pid_arg(["letter_dance.exe", "--wait-pid", "not-a-pid"]),
            None
        );
        assert!(!has_welcome_arg(["letter_dance.exe"]));
        assert!(has_welcome_arg(["letter_dance.exe", "--welcome"]));
        assert!(!has_minimized_arg(["letter_dance.exe"]));
        assert!(has_minimized_arg(["letter_dance.exe", "--autostart"]));
        assert!(has_minimized_arg(["letter_dance.exe", "--minimized"]));
        assert!(!has_open_diag_arg(["letter_dance.exe"]));
        assert!(has_open_diag_arg(["letter_dance.exe", "--wait-pid", "123", "--open-diag"]));
        assert_eq!(
            parse_write_default_config_arg(["letter_dance.exe"]),
            WriteDefaultConfigArg::Absent
        );
        assert_eq!(
            parse_write_default_config_arg([
                "letter_dance.exe",
                "--write-default-config",
                "out.toml"
            ]),
            WriteDefaultConfigArg::Path(PathBuf::from("out.toml"))
        );
        assert_eq!(
            parse_write_default_config_arg([
                "letter_dance.exe",
                "--write-default-config=C:\\tmp\\config.toml"
            ]),
            WriteDefaultConfigArg::Path(PathBuf::from(r"C:\tmp\config.toml"))
        );
        assert_eq!(
            parse_write_default_config_arg(["letter_dance.exe", "--write-default-config"]),
            WriteDefaultConfigArg::Invalid
        );
        assert_eq!(
            parse_write_default_config_arg(["letter_dance.exe", "--write-default-config="]),
            WriteDefaultConfigArg::Invalid
        );
        assert_eq!(
            parse_write_default_config_arg(["letter_dance.exe", "--write-default-config", "   "]),
            WriteDefaultConfigArg::Invalid
        );
        assert!(is_valid_exit_request_wparam(WPARAM(EXIT_REQUEST_MAGIC)));
        assert!(!is_valid_exit_request_wparam(WPARAM(0)));
        assert!(!is_valid_exit_request_wparam(WPARAM(CMD_EXIT as usize)));
    }

    #[test]
    fn mutex_retry_handles_access_denied_handoff_until_previous_instance_exits() {
        let mut calls = 0usize;
        let res_no_wait = retry_acquire_mutex(
            false,
            Duration::from_millis(200),
            Duration::from_millis(5),
            || {
                calls += 1;
                MutexAttempt::<u32>::Contended
            },
        );
        assert_eq!(res_no_wait, None);
        assert_eq!(calls, 1, "非移交模式遇到锁占用应立即退出");

        let mut handoff_calls = 0usize;
        let res_handoff = retry_acquire_mutex(
            true,
            Duration::from_millis(200),
            Duration::from_millis(5),
            || {
                handoff_calls += 1;
                if handoff_calls < 4 {
                    MutexAttempt::Contended
                } else {
                    MutexAttempt::Acquired(42u32)
                }
            },
        );
        assert_eq!(res_handoff, Some(42));
        assert_eq!(handoff_calls, 4);
    }
}
