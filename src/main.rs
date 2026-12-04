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
mod input_hook;
mod overlay;
mod settings_ui;
mod tray;
mod win_raii;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use crossbeam_channel::Receiver;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Shell::NIN_SELECT;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, IsDialogMessageW,
    MsgWaitForMultipleObjects, PeekMessageW, PostQuitMessage, RegisterClassExW, TranslateMessage,
    MSG, PM_REMOVE, QS_ALLINPUT, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_HOTKEY,
    WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_MBUTTONUP, WM_RBUTTONUP, WNDCLASSEXW, WS_OVERLAPPED,
};

use animator::Animator;
use caret_locator::{CaretLocatorHandle, OverlayCommand};
use config::{is_autostart_enabled, set_autostart, Config, PerformanceTier};
use input_hook::InputHookHandle;
use overlay::OverlayRenderer;
use settings_ui::{open_or_focus_settings, SettingsWindowManager};
use tray::{
    open_config_file, TrayManager, CMD_EXIT, CMD_OPEN_CONFIG, CMD_OPEN_SETTINGS,
    CMD_RELOAD_CONFIG, CMD_TIER_BALANCED, CMD_TIER_ECO, CMD_TIER_HIGH, CMD_TOGGLE_AUTOSTART,
    CMD_TOGGLE_ENABLED, HOTKEY_TOGGLE_ID, WM_APP_TRAY, WM_APP_WAKE,
};
use win_raii::{current_module_instance, OwnedHandle, OwnedWindow};

const CONTROL_CLASS_NAME: PCWSTR = w!("LetterDanceControlClass");
/// Win32 Shell `NIN_KEYSELECT` (`NIN_SELECT | NINF_KEY = WM_USER + 1`)。
const NIN_KEYSELECT_MSG: u32 = NIN_SELECT + 1;
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);

struct AppContext {
    config: Arc<RwLock<Config>>,
    config_path: PathBuf,
    enabled_flag: Arc<AtomicBool>,
    tray: Option<TrayManager>,
    settings: SettingsWindowManager,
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
    }

    fn set_tier(&mut self, tier: PerformanceTier) {
        let mut guard = self.config.write().expect("config lock poisoned");
        guard.performance_tier = tier;
        let _ = guard.save_to(&self.config_path);
    }

    fn reload_config(&mut self) {
        let (fresh, path) = Config::load_or_create();
        self.config_path = path.clone();
        self.settings.update_config_path(path);
        let enabled = fresh.enabled;
        {
            let mut guard = self.config.write().expect("config lock poisoned");
            *guard = fresh;
        }
        self.enabled_flag.store(enabled, Ordering::Release);
        self.overlay.clear_font_cache();
        self.settings.sync_from_config();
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

fn main() {
    // 1. 最早阶段启用 Per-Monitor V2 DPI 感知，确保所有屏坐标与显示器 DPI 获取准确无误。
    // SAFETY: 进程尚未创建任何窗口前调用 `SetProcessDpiAwarenessContext`。
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    // 2. 单实例互斥锁保护，防止重复启动多个托盘实例和钩子。
    // SAFETY: 创建本地会话作用域互斥锁，`OwnedHandle` 保证进程退出时释放。
    let mutex_handle = unsafe {
        CreateMutexW(None, false, w!("Local\\LetterDance_SingleInstance_V1"))
    };
    let _single_instance = match mutex_handle {
        Ok(h) => {
            // SAFETY: 紧随 `CreateMutexW` 查询 `GetLastError` 检查是否已存在实例。
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                let _guard = OwnedHandle(h);
                return;
            }
            OwnedHandle(h)
        }
        Err(_) => return,
    };

    // 3. 加载或生成本地 `config.toml`。
    let (initial_cfg, config_path) = Config::load_or_create();
    let initial_enabled = initial_cfg.enabled;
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

    // SAFETY: 创建不可见的控制消息窗口（不调用 `ShowWindow`），由 `OwnedWindow` RAII 释放。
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
        Ok(h) => OwnedWindow(h),
        Err(_) => return,
    };

    // 5. 初始化 Direct2D 透明浮层与 Win32 系统托盘。
    let overlay = match OverlayRenderer::new() {
        Ok(o) => o,
        Err(_) => return,
    };
    let tray = TrayManager::new(control_hwnd.hwnd(), initial_enabled).ok();
    if let Some(ref t) = tray {
        TASKBAR_CREATED_MSG.store(t.taskbar_created_msg(), Ordering::Release);
    }

    let settings = SettingsWindowManager::new(Arc::clone(&shared_cfg), config_path.clone());

    let ctx = Rc::new(RefCell::new(AppContext {
        config: Arc::clone(&shared_cfg),
        config_path,
        enabled_flag: Arc::clone(&enabled_flag),
        tray,
        settings,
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
        Err(_) => {
            APP_CTX.with(|slot| *slot.borrow_mut() = None);
            return;
        }
    };

    let mut hook_handle = match InputHookHandle::start(key_tx, enabled_flag) {
        Ok(h) => h,
        Err(_) => {
            drop(locator_handle);
            APP_CTX.with(|slot| *slot.borrow_mut() = None);
            return;
        }
    };

    // 7. 运行双态（0% 空闲 CPU）主事件与动画循环。
    run_main_event_loop(&ctx, &cmd_rx);

    // 8. 按严格顺序优雅关闭：先摘除钩子与关闭输入通道 -> 退出定位线程 -> 关闭设置窗 -> 清理托盘与窗口上下文。
    hook_handle.stop();
    locator_handle.stop();
    ctx.borrow().settings.close();
    APP_CTX.with(|slot| {
        *slot.borrow_mut() = None;
    });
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
            let dialog_hwnd = ctx.borrow().settings.active_hwnd();
            // SAFETY: 若设置小窗已打开，优先由 `IsDialogMessageW` 处理 Esc / Tab / Enter / 方向键等对话框按键。
            let handled_by_dialog = dialog_hwnd
                .map(|sh| unsafe { IsDialogMessageW(sh, &msg) }.as_bool())
                .unwrap_or(false);
            if !handled_by_dialog {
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
                let dialog_hwnd = ctx.borrow().settings.active_hwnd();
                // SAFETY: 同上，优先交由设置小窗消费键盘导航消息。
                let handled_by_dialog = dialog_hwnd
                    .map(|sh| unsafe { IsDialogMessageW(sh, &msg) }.as_bool())
                    .unwrap_or(false);
                if !handled_by_dialog {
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
        CMD_TOGGLE_ENABLED => rc.borrow_mut().toggle_enabled(),
        CMD_OPEN_SETTINGS => {
            // 先释放 `AppContext` 借用后再创建/置前设置窗口，防止 `WM_ACTIVATE`/`WM_KILLFOCUS` 同步回流触发 `RefCell` 重入崩溃。
            let (cfg, path) = {
                let state = rc.borrow();
                (Arc::clone(&state.config), state.config_path.clone())
            };
            open_or_focus_settings(cfg, path);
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
                    let (cfg, path) = {
                        let state = rc.borrow();
                        (Arc::clone(&state.config), state.config_path.clone())
                    };
                    open_or_focus_settings(cfg, path);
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
