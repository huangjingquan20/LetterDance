//! 高精度光标定位、UIA 文本 Diff、屏幕原生字形提取与隐私保护后台线程模块。
//!
//! 职责：
//! 1. 独立 MTA COM 线程中运行，绝对不阻塞前端输入钩子。
//! 2. 收到 `Cancel`（退格/删除/方向键/快捷键）立即推送 `OverlayCommand::CancelAll` 并更新文本基线。
//! 3. 收到可见输入或空格/回车后，合并短时连击并短暂等待目标应用完成字形绘制：
//!    - **策略 A（UIA 文本 Diff）**：对非密码框读取光标前最多 40 字符并做滑动窗口 Diff，
//!      逐字定位精确矩形并提取原生屏幕字形与背景色，支持中文整词上屏 `26ms` 错峰。
//!    - **策略 B**：验证光标位移，再切分输入行内的新增字形。
//!    - **兜底**：若抓屏不可用但明确知道单字符与光标位置，则回退为干净 DirectWrite 上浮。

mod commit;
use commit::*;
mod focus;
mod ime;
mod msaa;
mod uia;
mod visual;
mod win32;
use focus::*;
use ime::*;
use msaa::*;
use uia::*;
use visual::*;
use win32::*;

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use windows::core::{Interface, PWSTR, VARIANT};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{
    AccessibleObjectFromWindow, CUIAutomation, IAccessible, IUIAutomation, IUIAutomationElement,
    IUIAutomationTextPattern, IUIAutomationTextPattern2, IUIAutomationTextRange,
    IUIAutomationValuePattern, TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start,
    TextUnit_Character,
    UIA_EditControlTypeId,
    UIA_TextPattern2Id, UIA_TextPatternId, UIA_ValuePatternId,

};
use windows::Win32::UI::Controls::EM_GETSEL;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayout;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, IsZoomed, PostMessageW, SendMessageTimeoutW, CHILDID_SELF,
    GUITHREADINFO, GWL_STYLE, OBJID_CARET, SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_IME_CONTROL,
    WM_GETTEXTLENGTH, WS_CAPTION,
};

use crate::capture::{
    capture_and_segment_strip, capture_screen_bgra, capture_single_char_cell,
    diff_preedit_2d_entry_from_buffers, diff_preedit_strip_from_buffers, CapturedGlyph,
    RawBgraImage, ScreenRect,
};
use crate::config::{
    Config, MAX_CONCURRENT_GLYPHS, MAX_IME_COMMIT_GLYPHS,
};
use crate::debug_log;
use crate::input_hook::{translate_miss_count, KeyInputEvent, KeyPayload};
use crate::win_raii::{ComGuard, OwnedHandle, OwnedSafeArray};

const ES_PASSWORD_STYLE: i32 = 0x0020;
const IMC_GETCONVERSIONMODE_WPARAM: WPARAM = WPARAM(0x0001);
const IMC_GETOPENSTATUS_WPARAM: WPARAM = WPARAM(0x0005);
const IME_CMODE_NATIVE_BIT: usize = 0x0001;
const STALE_KEY_EVENT_MS: u64 = 350;
const TAIL_WINDOW_CHARS: usize = 40;
const MAX_BULK_INSERT_CHARS: usize = 12;

static LOCATOR_COM_READY: AtomicBool = AtomicBool::new(false);
static LOCATOR_UIA_READY: AtomicBool = AtomicBool::new(false);
static LOCATOR_INIT_FINISHED: AtomicBool = AtomicBool::new(false);

static LOCATOR_EVENTS_RECEIVED: AtomicU64 = AtomicU64::new(0);
static LOCATOR_BLOCKED_FULLSCREEN: AtomicU64 = AtomicU64::new(0);
static LOCATOR_BLOCKED_BLACKLIST: AtomicU64 = AtomicU64::new(0);
static LOCATOR_BLOCKED_PASSWORD: AtomicU64 = AtomicU64::new(0);
static LOCATOR_NO_CARET_COUNT: AtomicU64 = AtomicU64::new(0);
static LOCATOR_BATCHES_EMITTED: AtomicU64 = AtomicU64::new(0);
static PLAYGROUND_EDIT_HWND: AtomicIsize = AtomicIsize::new(0);
static LAST_ACTIVITY: Mutex<(Option<String>, &'static str)> = Mutex::new((None, "等待输入"));

/// 后台定位与拦截流水线实测诊断快照（仅统计计数与静态描述，绝不记录输入文本）。
#[derive(Debug, Clone, Default)]
pub struct PipelineSnapshot {
    pub events_received: u64,
    pub blocked_fullscreen: u64,
    pub blocked_blacklist: u64,
    pub blocked_password: u64,
    pub locate_no_caret: u64,
    pub batches_emitted: u64,
    pub last_target_process: Option<String>,
    pub last_outcome_reason: &'static str,
}

/// 定位后台线程是否已完成初始化探测。
pub fn is_locator_init_finished() -> bool {
    LOCATOR_INIT_FINISHED.load(Ordering::Acquire)
}

/// 定位后台线程的 MTA COM 是否初始化成功。
pub fn is_com_ready() -> bool {
    LOCATOR_COM_READY.load(Ordering::Acquire)
}

/// 定位后台线程的 UI Automation (`CUIAutomation`) 实例是否创建成功。
pub fn is_uia_ready() -> bool {
    LOCATOR_UIA_READY.load(Ordering::Acquire)
}

/// 注册或清除「设置与试打体验窗」内测试输入框的控件句柄；当焦点位于该句柄时豁免自进程屏蔽。
pub fn set_playground_edit_hwnd(hwnd_raw: isize) {
    PLAYGROUND_EDIT_HWND.store(hwnd_raw, Ordering::Release);
}

/// 返回后台定位流水线各阶段真实计数与最近一次活动状态。
pub fn pipeline_diagnostics_snapshot() -> PipelineSnapshot {
    let (last_target_process, last_outcome_reason) = LAST_ACTIVITY
        .lock()
        .map(|g| g.clone())
        .unwrap_or((None, "诊断状态读取繁忙"));
    PipelineSnapshot {
        events_received: LOCATOR_EVENTS_RECEIVED.load(Ordering::Relaxed),
        blocked_fullscreen: LOCATOR_BLOCKED_FULLSCREEN.load(Ordering::Relaxed),
        blocked_blacklist: LOCATOR_BLOCKED_BLACKLIST.load(Ordering::Relaxed),
        blocked_password: LOCATOR_BLOCKED_PASSWORD.load(Ordering::Relaxed),
        locate_no_caret: LOCATOR_NO_CARET_COUNT.load(Ordering::Relaxed),
        batches_emitted: LOCATOR_BATCHES_EMITTED.load(Ordering::Relaxed),
        last_target_process,
        last_outcome_reason,
    }
}

#[inline]
fn record_activity(proc_name: Option<String>, reason: &'static str) {
    if let Ok(mut guard) = LAST_ACTIVITY.lock() {
        *guard = (proc_name, reason);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImeMode {
    None,
    CjkEnglish,
    CjkNative,
    CjkUnknown,
}

enum ProbeOutcome {
    Emit(OverlayCommand),
    Retry,
    DoneNoOp,
    CancelAndDone,
}

/// 单个待上浮字符生成载荷。
#[derive(Debug, Clone)]
pub struct SpawnGlyphEvent {
    pub screen_rect: ScreenRect,
    pub dpi_scale: f32,
    pub bg_color: (u8, u8, u8),
    pub use_bg_mask: bool,
    pub captured_glyph: Option<Arc<CapturedGlyph>>,
    pub fallback_char: Option<char>,
    pub fallback_fg_color: (f32, f32, f32),
    pub delay_ms: u32,
}

/// 定位线程发送给主线程动画/渲染器的指令。
#[derive(Debug, Clone)]
pub enum OverlayCommand {
    SpawnBatch {
        events: Vec<SpawnGlyphEvent>,
        is_ime_commit: bool,
    },
    CancelAll,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CaretRect {
    x: f32,
    y: f32,
    line_height: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Blacklist,
    Fullscreen,
}

#[derive(Debug, Clone)]
enum WindowBlockStatus {
    Allowed { target_proc: Option<String> },
    SelfIgnored,
    BlockedBlacklist { target_proc: Option<String> },
    BlockedFullscreen { target_proc: Option<String> },
}

struct ProcessCheckCache {
    hwnd: isize,
    checked_at: Instant,
    block_kind: Option<BlockKind>,
    exe_name: Option<String>,
}

struct FocusSession {
    hwnd: isize,
    prev_tail: Vec<char>,
    has_uia_text: bool,
    prev_caret: Option<CaretRect>,
    prev_gui_caret: Option<CaretRect>,
    composition_anchor_caret: Option<CaretRect>,
    preedit_visual_right: Option<i32>,
    last_preedit_strip: Option<(ScreenRect, RawBgraImage)>,

    updated_at: Instant,
}

/// 光标定位后台线程句柄。
pub struct CaretLocatorHandle {
    shutdown: Arc<AtomicBool>,
    wake_tx: Sender<KeyInputEvent>,
    join_handle: Option<JoinHandle<()>>,
}

impl CaretLocatorHandle {
    /// 启动独立 MTA COM 光标定位线程。
    pub fn start(
        key_tx: Sender<KeyInputEvent>,
        key_rx: Receiver<KeyInputEvent>,
        cmd_tx: Sender<OverlayCommand>,
        config: Arc<RwLock<Config>>,
        wake_hwnd_raw: isize,
        wake_msg: u32,
    ) -> Result<Self, String> {
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_clone = Arc::clone(&shutdown);
        LOCATOR_INIT_FINISHED.store(false, Ordering::Release);
        let join_handle = thread::Builder::new()
            .name("letterdance-caret-locator".to_string())
            .spawn(move || {
                locator_thread_loop(
                    key_rx,
                    cmd_tx,
                    config,
                    wake_hwnd_raw,
                    wake_msg,
                    shutdown_clone,
                );
            })
            .map_err(|e| format!("无法创建光标定位线程: {e}"))?;

        Ok(Self {
            shutdown,
            wake_tx: key_tx,
            join_handle: Some(join_handle),
        })
    }

    pub fn stop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.wake_tx.try_send(KeyInputEvent {
            payload: KeyPayload::Shutdown,
            fg_hwnd: 0,
            fg_tid: 0,
            is_vk_packet: false,
            is_injected: false,
            timestamp: Instant::now(),
        });
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CaretLocatorHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn locator_thread_loop(
    key_rx: Receiver<KeyInputEvent>,
    cmd_tx: Sender<OverlayCommand>,
    config: Arc<RwLock<Config>>,
    wake_hwnd_raw: isize,
    wake_msg: u32,
    shutdown: Arc<AtomicBool>,
) {
    // UIA 客户端必须运行在 MTA（多线程套间）中。
    let _com_guard = match ComGuard::init_mta() {
        Ok(g) => {
            LOCATOR_COM_READY.store(true, Ordering::Release);
            g
        }
        Err(_) => {
            LOCATOR_COM_READY.store(false, Ordering::Release);
            LOCATOR_UIA_READY.store(false, Ordering::Release);
            LOCATOR_INIT_FINISHED.store(true, Ordering::Release);
            return;
        }
    };

    // SAFETY: 当前线程已初始化 MTA COM，`CUIAutomation` 为标准 UIA 工厂单例。
    let uia: Option<IUIAutomation> =
        unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok();
    LOCATOR_UIA_READY.store(uia.is_some(), Ordering::Release);
    LOCATOR_INIT_FINISHED.store(true, Ordering::Release);

    // SAFETY: `GetCurrentProcessId` 无前置条件。
    let self_pid = unsafe { GetCurrentProcessId() };
    let mut proc_cache: Option<ProcessCheckCache> = None;
    let mut session: Option<FocusSession> = None;
    let mut pending: Option<KeyInputEvent> = None;
    let mut owner: Option<FocusOwner> = None;
    let mut prev_translate_miss = translate_miss_count();

    while let Some(first_ev) = pending.take().or_else(|| key_rx.recv().ok()) {
        if shutdown.load(Ordering::Acquire) || first_ev.payload == KeyPayload::Shutdown {
            break;
        }
        if debug_log::is_enabled() {
            let cur_miss = translate_miss_count();
            if cur_miss > prev_translate_miss {
                debug_log::log_event(
                    "HOOK",
                    &format!("vk_translate_miss=+{} total={}", cur_miss - prev_translate_miss, cur_miss),
                );
                prev_translate_miss = cur_miss;
            }
        }
        if is_stale_key_event(&first_ev) {
            if debug_log::is_enabled() {
                debug_log::log_event(
                    "LOCATE",
                    &format!(
                        "drop_stale payload={} age_ms={}",
                        payload_tag(first_ev.payload),
                        first_ev.timestamp.elapsed().as_millis()
                    ),
                );
            }
            continue;
        }

        let cfg = match config.read() {
            Ok(guard) => guard.clone(),
            Err(_) => continue,
        };
        if !cfg.enabled {
            session = None;
            if first_ev.payload != KeyPayload::FocusChanged {
                debug_log::log_event("FILTER", "skipped config.enabled=false");
            }
            continue;
        }

        let fg_hwnd = HWND(first_ev.fg_hwnd as *mut _);
        if fg_hwnd.0.is_null() {
            continue;
        }

        // 撤销不生成字形，不能依赖前台窗口或定位接口仍可用。
        if first_ev.payload == KeyPayload::Cancel {
            send_cmd(&cmd_tx, OverlayCommand::CancelAll, wake_hwnd_raw, wake_msg);
            session = None;
        }
        if unsafe { GetForegroundWindow() } != fg_hwnd {
            session = None;
            owner = None;
            continue;
        }
        // 标准 Edit 可直接查询光标和密码状态，避免逐键跨进程往返 UIA。
        let native_edit = gui_thread_info(first_ev.fg_tid)
            .is_some_and(|g| native_edit_class(g.hwndFocus));
        let uia = if native_edit { None } else { uia.clone() };
        let block_status = inspect_window_block(
            fg_hwnd,
            first_ev.fg_tid,
            self_pid,
            &cfg,
            &mut proc_cache,
        );

        // 全屏状态按窗口缓存，编辑焦点则可能在同一窗口内随时变化。
        let block_status = match block_status {
            WindowBlockStatus::BlockedFullscreen { target_proc }
                if has_focused_editor(first_ev.fg_tid, uia.as_ref()) =>
            {
                WindowBlockStatus::Allowed { target_proc }
            }
            status => status,
        };

        if first_ev.payload == KeyPayload::FocusChanged {
            // FocusChanged 采用 latest-wins 合并：快速切窗时跳过已过期的中间焦点事件。
            let mut latest_focus_ev = first_ev;
            while let Ok(next) = key_rx.try_recv() {
                if next.payload == KeyPayload::FocusChanged {
                    latest_focus_ev = next;
                } else {
                    pending = Some(next);
                    break;
                }
            }
            if latest_focus_ev.fg_hwnd != first_ev.fg_hwnd {
                if pending.is_none() {
                    pending = Some(latest_focus_ev);
                }
                continue;
            }
            if pending.is_some() {
                continue;
            }
            match block_status {
                WindowBlockStatus::Allowed { target_proc } => {
                    {
                        // 等待 UIA 焦点同步。收到新事件就立即处理，不阻塞按键。
                        session = None;
                        if let Ok(next) = key_rx.recv_timeout(Duration::from_millis(35)) {
                            pending = Some(next);
                            continue;
                        }
                        owner = FocusOwner::read(uia.as_ref(), fg_hwnd, first_ev.fg_tid);
                        if owner.is_none() { continue; }
                        let _ = refresh_session_baseline(
                            uia.as_ref(),
                            fg_hwnd,
                            first_ev.fg_tid,
                            &mut session,
                        );
                        // 光标闪灭时短暂等待真实竖线。空白截图本身不能作为坐标。
                        for _ in 0..6 {
                            if !session.as_ref().is_some_and(|s| s.prev_caret.is_none() && s.prev_tail.is_empty() && s.has_uia_text) {
                                break;
                            }
                            if let Ok(next) = key_rx.recv_timeout(Duration::from_millis(95)) {
                                pending = Some(next);
                                break;
                            }
                            if !owner.as_ref().is_some_and(|o| o.current(uia.as_ref())) {
                                session = None;
                            }
                            owner = FocusOwner::read(uia.as_ref(), fg_hwnd, first_ev.fg_tid);
                            if owner.is_none() { session = None; break; }
                            refresh_session_baseline(uia.as_ref(), fg_hwnd, first_ev.fg_tid, &mut session);
                        }
                        if debug_log::is_enabled() {
                            debug_log::log_event(
                                "FOCUS",
                                &format!(
                                    "pre_seed proc={} hwnd=0x{:x}",
                                    target_proc.as_deref().unwrap_or("unknown"),
                                    first_ev.fg_hwnd
                                ),
                            );
                        }
                    }
                }
                WindowBlockStatus::SelfIgnored => {
                    session = None;
                }
                WindowBlockStatus::BlockedBlacklist { .. }
                | WindowBlockStatus::BlockedFullscreen { .. } => {
                    session = None;
                }
            }
            continue;
        }

        let target_proc = match block_status {
            WindowBlockStatus::SelfIgnored => {
                if first_ev.payload != KeyPayload::Cancel && debug_log::is_enabled() {
                    debug_log::log_event(
                        "FILTER",
                        &format!(
                            "self_ignored hwnd=0x{:x} inj={}",
                            first_ev.fg_hwnd,
                            u8::from(first_ev.is_injected)
                        ),
                    );
                }
                session = None;
                continue;
            }
            WindowBlockStatus::BlockedBlacklist { target_proc } => {
                if first_ev.payload != KeyPayload::Cancel {
                    LOCATOR_EVENTS_RECEIVED.fetch_add(1, Ordering::Relaxed);
                    LOCATOR_BLOCKED_BLACKLIST.fetch_add(1, Ordering::Relaxed);
                    record_activity(target_proc.clone(), "前台软件位于黑名单");
                    if debug_log::is_enabled() {
                        debug_log::log_event(
                            "FILTER",
                            &format!(
                                "blocked=blacklist proc={} inj={}",
                                target_proc.as_deref().unwrap_or("unknown"),
                                u8::from(first_ev.is_injected)
                            ),
                        );
                    }
                }
                session = None;
                continue;
            }
            WindowBlockStatus::BlockedFullscreen { target_proc } => {
                if first_ev.payload != KeyPayload::Cancel {
                    LOCATOR_EVENTS_RECEIVED.fetch_add(1, Ordering::Relaxed);
                    LOCATOR_BLOCKED_FULLSCREEN.fetch_add(1, Ordering::Relaxed);
                    record_activity(target_proc.clone(), "被全屏自动静默拦截");
                    if debug_log::is_enabled() {
                        debug_log::log_event(
                            "FILTER",
                            &format!(
                                "blocked=fullscreen proc={} inj={}",
                                target_proc.as_deref().unwrap_or("unknown"),
                                u8::from(first_ev.is_injected)
                            ),
                        );
                    }
                }
                session = None;
                continue;
            }
            WindowBlockStatus::Allowed { target_proc } => {
                if first_ev.payload != KeyPayload::Cancel {
                    LOCATOR_EVENTS_RECEIVED.fetch_add(1, Ordering::Relaxed);
                }
                if debug_log::is_enabled() {
                    debug_log::log_event(
                        "HOOK",
                        &format!(
                            "recv kind={} pkt={} inj={} proc={}",
                            payload_tag(first_ev.payload),
                            u8::from(first_ev.is_vk_packet),
                            u8::from(first_ev.is_injected),
                            target_proc.as_deref().unwrap_or("unknown")
                        ),
                    );
                }
                target_proc
            }
        };

        let now_owner = FocusOwner::read(uia.as_ref(), fg_hwnd, first_ev.fg_tid);
        let same_owner = match (&owner, &now_owner) {
            (Some(prev), Some(now)) => prev.matches_snapshot(uia.as_ref(), now),
            _ => false,
        };
        if !same_owner {
            session = None;
        }
        owner = now_owner;
        let Some(active_owner) = owner.as_ref() else { continue };
        // 收到 Cancel（退格、删除、导航键、快捷键）：立即撤销所有活跃遮罩并在可中断短等后重置基线
        if first_ev.payload == KeyPayload::Cancel {
            if !wait_and_refresh_after_cancel(
                uia.as_ref(),
                fg_hwnd,
                first_ev.fg_tid,
                &key_rx,
                &mut pending,
                &shutdown,
                &mut session,
            ) {
                return;
            }
            continue;
        }

        // 程序清空输入框不会发送退格键。光标回退时同步重建文本基线和动画去重区域。
        let need_seed = match session.as_ref() {
            Some(s) => {
                s.hwnd != first_ev.fg_hwnd
                    || s.updated_at.elapsed() > Duration::from_secs(30)
                    || caret_rewound_before_typing(s, &first_ev)
            }
            None => true,
        };
        let mut seeded_elem: Option<IUIAutomationElement> = None;
        if need_seed {
            send_cmd(&cmd_tx, OverlayCommand::CancelAll, wake_hwnd_raw, wake_msg);
            seeded_elem =
                refresh_session_baseline(uia.as_ref(), fg_hwnd, first_ev.fg_tid, &mut session);
        }

        // 只有已验证的插入点才能作为预编辑采样起点。
        let lang = unsafe { GetKeyboardLayout(first_ev.fg_tid) }.0 as usize & 0x3ff;
        let pre_key_strip = if cfg.ime_show_pinyin
            && !first_ev.is_vk_packet
            && matches!(first_ev.payload, KeyPayload::Char(ch) if is_pinyin_char(ch))
            && (matches!(lang, 0x04 | 0x11 | 0x12) || active_owner.has_composition())
        {
            capture_preedit_baseline_for_session(
                uia.as_ref(),
                fg_hwnd,
                first_ev.fg_tid,
                seeded_elem.as_ref().or(active_owner.element.as_ref()),
                need_seed,
                &mut session,
            )
        } else {
            None
        };

        // 合并极短时间窗口内同一窗口的连击并给目标应用约 8ms 完成字形光栅化落盘；
        // 切窗或 Space/Enter 之后紧跟的新字符留给下一轮独立处理。
        let (mut last_ev, mut fallback_chars) =
            match collect_key_batch_with_log(first_ev, &key_rx, &shutdown, target_proc.as_deref()) {
                KeyBatch::Probe(last, chars) => (last, chars),
                KeyBatch::ProbeAndDefer(last, chars, next) => {
                    pending = Some(next);
                    (last, chars)
                }
                KeyBatch::Cancel => {
                    send_cmd(&cmd_tx, OverlayCommand::CancelAll, wake_hwnd_raw, wake_msg);
                    if !wait_and_refresh_after_cancel(
                        uia.as_ref(),
                        fg_hwnd,
                        first_ev.fg_tid,
                        &key_rx,
                        &mut pending,
                        &shutdown,
                        &mut session,
                    ) {
                        return;
                    }
                    continue;
                }
                KeyBatch::SwitchWindow(next) => {
                    pending = Some(next);
                    continue;
                }
                KeyBatch::Shutdown => return,
            };

        if debug_log::is_enabled() && fallback_chars.len() > 1 {
            debug_log::log_event("BATCH", &format!("keys={}", fallback_chars.len()));
        }
        // 新键入队或重试阶段耗时超过 70ms（总耗时上限 160ms）后不再追加等待；
        // 避免冷启动首键因前置 UIA 焦点探测超过 70ms 而丧失至少一次重绘重试机会。
        let mut emitted = false;
        let mut done_noop = false;
        let probe_started = Instant::now();
        let extra_waits_ms = [0u64, 8, 12, 16];
        for (attempt, &wait_ms) in extra_waits_ms.iter().enumerate() {
            if shutdown.load(Ordering::Acquire) {
                return;
            }
            if wait_ms > 0
                && key_rx.is_empty()
                && probe_started.elapsed() < Duration::from_millis(70)
                && last_ev.timestamp.elapsed() < Duration::from_millis(160)
            {
                thread::sleep(Duration::from_millis(wait_ms));
            }
            if shutdown.load(Ordering::Acquire) {
                return;
            }
            let is_final_attempt = !should_continue_probe_retry(
                attempt,
                extra_waits_ms.len(),
                key_rx.is_empty(),
                probe_started.elapsed(),
                last_ev.timestamp.elapsed(),
            );
            match try_build_overlay_command(
                uia.as_ref(),
                fg_hwnd,
                &mut last_ev,
                &mut fallback_chars,
                &key_rx,
                &mut pending,
                &cfg,
                &mut session,
                pre_key_strip.as_ref(),
                attempt,
                is_final_attempt,
                need_seed,
                target_proc.as_deref(),
            ) {
                ProbeOutcome::Emit(cmd) => {
                    let focus_ok = active_owner.current(uia.as_ref());
                    if !focus_ok || !active_owner.contains_batch(&cmd) {
                        if debug_log::is_enabled() {
                            debug_log::log_event("NOOP", if focus_ok { "reason=outside_editor" } else { "reason=focus_changed" });
                        }
                        session = None;
                        break;
                    }
                    LOCATOR_BATCHES_EMITTED.fetch_add(1, Ordering::Relaxed);
                    record_activity(target_proc.clone(), "已成功触发打字动效");
                    if debug_log::is_enabled() {
                        if let OverlayCommand::SpawnBatch {
                            ref events,
                            is_ime_commit,
                        } = cmd
                        {
                            let first_rect = events.first().map(|e| {
                                format!(
                                    "({},{},{},{})",
                                    e.screen_rect.left,
                                    e.screen_rect.top,
                                    e.screen_rect.right,
                                    e.screen_rect.bottom
                                )
                            });
                            let has_glyph = events
                                .iter()
                                .any(|e| e.captured_glyph.is_some());
                            debug_log::log_event(
                                "SPAWN",
                                &format!(
                                    "proc={} attempt={} count={} ime_commit={} captured_glyph={} first_rect={}",
                                    target_proc.as_deref().unwrap_or("unknown"),
                                    attempt,
                                    events.len(),
                                    u8::from(is_ime_commit),
                                    u8::from(has_glyph),
                                    first_rect.as_deref().unwrap_or("none")
                                ),
                            );
                        }
                    }
                    send_cmd(&cmd_tx, cmd, wake_hwnd_raw, wake_msg);
                    emitted = true;
                    break;
                }
                ProbeOutcome::DoneNoOp => {
                    done_noop = true;
                    break;
                }
                ProbeOutcome::CancelAndDone => {
                    send_cmd(&cmd_tx, OverlayCommand::CancelAll, wake_hwnd_raw, wake_msg);
                    done_noop = true;
                    break;
                }
                ProbeOutcome::Retry if is_final_attempt => break,
                ProbeOutcome::Retry => {}
            }
        }

        // 若为 Space/Enter 且未检测到文字变化或有意跳过（例如只是按回车换行），刷新基线
        if !emitted && !done_noop && last_ev.payload == KeyPayload::SpaceOrCommit {
            refresh_session_baseline(uia.as_ref(), fg_hwnd, last_ev.fg_tid, &mut session);
        }
    }
}

#[inline]
fn payload_tag(payload: KeyPayload) -> &'static str {
    match payload {
        KeyPayload::Char(_) => "Char",
        KeyPayload::SpaceOrCommit => "SpaceOrCommit",
        KeyPayload::Cancel => "Cancel",
        KeyPayload::FocusChanged => "FocusChanged",
        KeyPayload::Shutdown => "Shutdown",
    }
}

/// 过期按键直接丢弃以免动画滞后；但 `Cancel` 绝不能丢，否则已删除字符的上浮残影不会被撤销。
fn is_stale_key_event(ev: &KeyInputEvent) -> bool {
    !matches!(ev.payload, KeyPayload::Cancel | KeyPayload::Shutdown | KeyPayload::FocusChanged)
        && ev.timestamp.elapsed() > Duration::from_millis(STALE_KEY_EVENT_MS)
}

#[inline]
fn should_continue_probe_retry(
    attempt: usize,
    total_attempts: usize,
    queue_empty: bool,
    probe_elapsed: Duration,
    event_elapsed: Duration,
) -> bool {
    attempt + 1 < total_attempts
        && queue_empty
        && probe_elapsed < Duration::from_millis(70)
        && event_elapsed < Duration::from_millis(160)
}

#[derive(Debug)]
enum KeyBatch {
    /// 同一窗口的一批按键：最后一个事件 + 兜底字符。
    Probe(KeyInputEvent, Vec<char>),
    /// Space/Enter 后紧跟新字符或切窗事件：先处理当前批次，新事件留到下一轮。
    ProbeAndDefer(KeyInputEvent, Vec<char>, KeyInputEvent),
    Cancel,
    /// 前台已切到另一窗口：丢弃旧窗口探测，新窗口首键重新走过滤和基线初始化。
    SwitchWindow(KeyInputEvent),
    Shutdown,
}

#[cfg(test)]
fn collect_key_batch(
    first_ev: KeyInputEvent,
    key_rx: &Receiver<KeyInputEvent>,
    shutdown: &AtomicBool,
) -> KeyBatch {
    collect_key_batch_with_log(first_ev, key_rx, shutdown, None)
}

fn log_absorbed_hook(ev: &KeyInputEvent, target_proc: Option<&str>) {
    if ev.payload != KeyPayload::Cancel {
        LOCATOR_EVENTS_RECEIVED.fetch_add(1, Ordering::Relaxed);
    }
    if debug_log::is_enabled() {
        debug_log::log_event(
            "HOOK",
            &format!(
                "recv kind={} pkt={} inj={} proc={}",
                payload_tag(ev.payload),
                u8::from(ev.is_vk_packet),
                u8::from(ev.is_injected),
                target_proc.unwrap_or("unknown")
            ),
        );
    }
}

fn absorb_queued_same_window_chars(
    fg_hwnd_raw: isize,
    key_rx: &Receiver<KeyInputEvent>,
    pending: &mut Option<KeyInputEvent>,
    last_ev: &mut KeyInputEvent,
    fallback_chars: &mut Vec<char>,
    max_total: usize,
    target_proc: Option<&str>,
) {
    if pending.is_some() || !matches!(last_ev.payload, KeyPayload::Char(_)) {
        return;
    }
    let cap = max_total.clamp(1, MAX_CONCURRENT_GLYPHS);
    while fallback_chars.len() < cap {
        let Ok(next_ev) = key_rx.try_recv() else {
            break;
        };
        if next_ev.fg_hwnd == fg_hwnd_raw && matches!(next_ev.payload, KeyPayload::Char(_)) {
            if let KeyPayload::Char(ch) = next_ev.payload {
                log_absorbed_hook(&next_ev, target_proc);
                fallback_chars.push(ch);
                *last_ev = next_ev;
            }
        } else {
            *pending = Some(next_ev);
            break;
        }
    }
}

fn collect_key_batch_with_log(
    first_ev: KeyInputEvent,
    key_rx: &Receiver<KeyInputEvent>,
    shutdown: &AtomicBool,
    target_proc: Option<&str>,
) -> KeyBatch {
    let mut last_ev = first_ev;
    let mut fallback_chars: Vec<char> = Vec::new();
    if let KeyPayload::Char(ch) = first_ev.payload {
        fallback_chars.push(ch);
    }

    // 以首键发生时间计算 8ms 落盘窗口：若首键已在队列排队超过 8ms，则立即非阻塞合并已入队按键，不再额外休眠。
    let deadline = first_ev.timestamp + Duration::from_millis(8);
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        let recv_res = if rem.is_zero() {
            match key_rx.try_recv() {
                Ok(ev) => Ok(ev),
                Err(crossbeam_channel::TryRecvError::Empty) => Err(RecvTimeoutError::Timeout),
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    Err(RecvTimeoutError::Disconnected)
                }
            }
        } else {
            key_rx.recv_timeout(rem)
        };
        match recv_res {
            Ok(next_ev) => {
                if next_ev.payload == KeyPayload::Shutdown || shutdown.load(Ordering::Acquire) {
                    return KeyBatch::Shutdown;
                }
                if next_ev.payload == KeyPayload::FocusChanged {
                    if next_ev.fg_hwnd == first_ev.fg_hwnd {
                        continue;
                    }
                    return KeyBatch::ProbeAndDefer(last_ev, fallback_chars, next_ev);
                }
                if next_ev.fg_hwnd != first_ev.fg_hwnd {
                    return KeyBatch::SwitchWindow(next_ev);
                }
                if next_ev.payload == KeyPayload::Cancel {
                    return KeyBatch::Cancel;
                }
                if last_ev.payload == KeyPayload::SpaceOrCommit
                    && matches!(next_ev.payload, KeyPayload::Char(_))
                {
                    return KeyBatch::ProbeAndDefer(last_ev, fallback_chars, next_ev);
                }
                if let KeyPayload::Char(ch) = next_ev.payload {
                    if fallback_chars.len() >= MAX_CONCURRENT_GLYPHS {
                        // 不再丢弃批次头字符；超出并发上限的新键留给下一批紧接处理。
                        return KeyBatch::ProbeAndDefer(last_ev, fallback_chars, next_ev);
                    }
                    if target_proc.is_some() {
                        log_absorbed_hook(&next_ev, target_proc);
                    }
                    fallback_chars.push(ch);
                } else if target_proc.is_some() {
                    log_absorbed_hook(&next_ev, target_proc);
                }
                last_ev = next_ev;
            }
            Err(RecvTimeoutError::Timeout) => break,
            Err(RecvTimeoutError::Disconnected) => return KeyBatch::Shutdown,
        }
    }

    KeyBatch::Probe(last_ev, fallback_chars)
}

fn send_cmd(cmd_tx: &Sender<OverlayCommand>, cmd: OverlayCommand, wake_hwnd_raw: isize, wake_msg: u32) {
    if cmd_tx.try_send(cmd).is_ok() {
        let wake_hwnd = HWND(wake_hwnd_raw as *mut _);
        if !wake_hwnd.0.is_null() {
            // SAFETY: 异步唤醒主消息/渲染循环立即消费命令。
            unsafe {
                let _ = PostMessageW(wake_hwnd, wake_msg, WPARAM(0), LPARAM(0));
            }
        }
    }
}

fn gui_thread_info(tid: u32) -> Option<GUITHREADINFO> {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: 仅查询事件所属线程的焦点与光标。
    unsafe { GetGUIThreadInfo(tid, &mut info) }.ok()?;
    Some(info)
}

fn caret_rewound_before_typing(session: &FocusSession, event: &KeyInputEvent) -> bool {
    // 选词上屏时拼音会自然缩短，必须保留组词锚点。
    if session.composition_anchor_caret.is_some() || !matches!(event.payload, KeyPayload::Char(_)) {
        return false;
    }
    let Some(prev) = session.prev_gui_caret else {
        return false;
    };
    gui_thread_info(event.fg_tid)
        .as_ref()
        .and_then(win32_screen_caret)
        .is_some_and(|(now, _)| is_caret_strictly_before(now, prev))
}

fn has_focused_editor(tid: u32, uia: Option<&IUIAutomation>) -> bool {
    if let Some(info) = gui_thread_info(tid) {
        if !info.hwndFocus.0.is_null()
            && (is_win32_edit_class(info.hwndFocus)
                || (info.hwndCaret == info.hwndFocus && info.rcCaret.bottom > info.rcCaret.top))
        {
            return true;
        }
    }
    // SAFETY: 在定位线程查询无原生光标的浏览器、Qt 等控件，仅检查类型。
    uia.and_then(|automation| unsafe { automation.GetFocusedElement() }.ok())
        .and_then(|elem| unsafe { elem.CurrentControlType() }.ok())
        == Some(UIA_EditControlTypeId)
}

fn refresh_session_baseline(
    uia: Option<&IUIAutomation>,
    fg_hwnd: HWND,
    fg_tid: u32,
    session: &mut Option<FocusSession>,
) -> Option<IUIAutomationElement> {
    let focused_elem = focused_editor(uia, fg_hwnd);
    let gui_info = gui_thread_info(fg_tid);
    let is_pwd = check_is_password_field(focused_elem.as_ref(), fg_hwnd, gui_info.as_ref());

    let (prev_tail, has_uia_text) = if !is_pwd {
        if let Some(elem) = focused_elem.as_ref() {
            if let Some((_, tail)) = read_uia_caret_and_tail(uia, elem, TAIL_WINDOW_CHARS) {
                (tail, true)
            } else {
                (Vec::new(), false)
            }
        } else {
            (Vec::new(), false)
        }
    } else {
        (Vec::new(), false)
    };

    if is_pwd { *session = None; return None; }
    let (mut prev_caret, prev_gui_caret) = locate_caret_rect(
        uia,
        focused_elem.as_ref(),
        fg_hwnd,
        gui_info.as_ref(),
    );

    let mut empty_frame = None;
    if !is_pwd && has_uia_text && prev_tail.is_empty() && prev_caret.is_none() {
        if let Some((rect, img, caret)) = focused_elem.as_ref().and_then(|elem| {
            let previous = session.as_ref().filter(|s| s.hwnd == fg_hwnd.0 as isize
                && s.prev_caret.is_none() && s.composition_anchor_caret.is_none()
                && s.updated_at.elapsed() < Duration::from_millis(700))
                .and_then(|s| s.last_preedit_strip.as_ref());
            entry_frame(fg_hwnd, elem, previous)
        }) {
            prev_caret = caret;
            empty_frame = Some((rect, img));
        }
    }
    *session = Some(FocusSession {
        hwnd: fg_hwnd.0 as isize,
        prev_tail,
        has_uia_text,
        prev_caret,
        prev_gui_caret,
        composition_anchor_caret: None,
        preedit_visual_right: None,
        last_preedit_strip: empty_frame,
        updated_at: Instant::now(),
    });
    if debug_log::is_enabled() {
        let tail_len = session.as_ref().map(|s| s.prev_tail.len()).unwrap_or(0);
        debug_log::log_event(
            "SEED",
            &format!(
                "hwnd=0x{:x} has_uia_text={} tail_len={} has_caret={}",
                fg_hwnd.0 as isize,
                has_uia_text,
                tail_len,
                prev_caret.is_some()
            ),
        );
    }
    focused_elem
}

/// 收到 `Cancel`（如 Backspace/Delete）后等待目标应用（含 Chromium/ProseMirror 异步 UIA 树）
/// 最多 38ms 完成文本基线更新；若期间有新键到达则立即唤醒不阻塞输入，若连续收到 `Cancel` 则合并刷新。
/// 返回 `false` 表示收到退出信号。
fn wait_and_refresh_after_cancel(
    uia: Option<&IUIAutomation>,
    fg_hwnd: HWND,
    fg_tid: u32,
    key_rx: &Receiver<KeyInputEvent>,
    pending: &mut Option<KeyInputEvent>,
    shutdown: &AtomicBool,
    session: &mut Option<FocusSession>,
) -> bool {
    if shutdown.load(Ordering::Acquire) {
        return false;
    }
    match key_rx.recv_timeout(Duration::from_millis(38)) {
        Ok(next) => {
            if next.payload == KeyPayload::Shutdown || shutdown.load(Ordering::Acquire) {
                return false;
            }
            *pending = Some(next);
            if next.payload == KeyPayload::Cancel {
                return true;
            }
        }
        Err(RecvTimeoutError::Timeout) => {}
        Err(RecvTimeoutError::Disconnected) => return false,
    }
    if shutdown.load(Ordering::Acquire) {
        return false;
    }
    refresh_session_baseline(uia, fg_hwnd, fg_tid, session);
    true
}

/// 当 `observed_insertions` 因新文本恰好是旧基线的严格前缀而返回空时，
/// 区分真正的无变化与“输入框清空重输 / 退格后 UIA 文本滞后重输 / 鼠标点回词中插入”：
/// - 若光标已发生明确位移（回退或前移），且 `curr_tail` 与本次键入字符吻合，
///   返回应触发动画的新增字符索引及是否应清除旧光标屏障（光标回退时为 `true`）。
fn detect_rewound_prefix_insertion(
    prev_tail: &[char],
    curr_tail: &[char],
    fallback_chars: &[char],
    curr_caret: Option<CaretRect>,
    prev_caret_opt: Option<CaretRect>,
    caret_advanced: bool,
    is_char_key: bool,
) -> Option<(Vec<usize>, bool)> {
    if !is_char_key
        || curr_tail.is_empty()
        || curr_tail.len() >= prev_tail.len()
        || fallback_chars.is_empty()
    {
        return None;
    }
    let caret_rewound = match (curr_caret, prev_caret_opt) {
        (Some(c), Some(p)) => is_caret_strictly_before(c, p),
        _ => false,
    };
    if !caret_rewound && !caret_advanced {
        return None;
    }
    let eq_char = |a: char, b: char| a == b || a.eq_ignore_ascii_case(&b);
    let fb_len = fallback_chars.len();

    // 1. 优先后缀匹配：覆盖清空重输、退格后 UIA 滞后重输及鼠标点回长文本词中插入，
    //    仅标记末尾刚键入的 `fb_len` 个字符，绝不重放光标左侧原有旧字。
    if curr_tail.len() >= fb_len {
        let start = curr_tail.len() - fb_len;
        if curr_tail[start..]
            .iter()
            .zip(fallback_chars.iter())
            .all(|(&c, &t)| eq_char(c, t))
        {
            return Some(((start..curr_tail.len()).collect(), caret_rewound));
        }
    }

    // 2. 清空或滞后退格后极速连击（如 30ms 输入 "ab"）：UIA 已落盘 "ab" 但 `fallback_chars` 仅含首键，
    //    在并发上限内且前缀一致时放行整段并交由后续吸收排队按键。
    if curr_tail.len() <= MAX_CONCURRENT_GLYPHS
        && curr_tail.len() > fb_len
        && curr_tail
            .iter()
            .zip(fallback_chars.iter())
            .all(|(&c, &t)| eq_char(c, t))
    {
        return Some(((0..curr_tail.len()).collect(), caret_rewound));
    }

    // 3. 批次多键但清空后仅保留尾部短文本且末字匹配
    if curr_tail.len() <= MAX_CONCURRENT_GLYPHS
        && curr_tail.len() < fb_len
        && curr_tail
            .last()
            .zip(fallback_chars.last())
            .is_some_and(|(&c, &t)| eq_char(c, t))
    {
        return Some(((0..curr_tail.len()).collect(), caret_rewound));
    }

    None
}

#[inline]
pub(crate) fn is_pinyin_char(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '\''
}

pub(crate) fn filter_trailing_inserted(
    curr_tail: &[char],
    non_ws: Vec<(usize, char)>,
    has_caret_range: bool,
    is_multi_commit: bool,
    single_key_budget: usize,
    single_ascii_alpha_key: bool,
) -> Vec<(usize, char)> {
    if non_ws.is_empty() {
        return Vec::new();
    }

    let force_ascii_tail = single_ascii_alpha_key
        && non_ws.last().map(|(_, c)| c.is_ascii()).unwrap_or(false);
    let has_non_ascii = !force_ascii_tail && non_ws.iter().any(|(_, ch)| !ch.is_ascii());
    if has_non_ascii {
        let mut filtered = non_ws;
        if filtered.len() > MAX_IME_COMMIT_GLYPHS {
            let drop_n = filtered.len() - MAX_IME_COMMIT_GLYPHS;
            filtered.drain(0..drop_n);
        }
        return filtered;
    }

    let budget = if is_multi_commit {
        MAX_CONCURRENT_GLYPHS
    } else {
        single_key_budget.clamp(1, MAX_CONCURRENT_GLYPHS)
    };

    let mut filtered = if has_caret_range {
        let min_tail_idx = curr_tail.len().saturating_sub(budget);
        non_ws
            .into_iter()
            .filter(|&(idx, ch)| idx >= min_tail_idx && (!force_ascii_tail || ch.is_ascii()))
            .collect::<Vec<_>>()
    } else if force_ascii_tail {
        non_ws
            .into_iter()
            .filter(|&(_, ch)| ch.is_ascii())
            .collect::<Vec<_>>()
    } else {
        non_ws
    };

    if filtered.len() > budget {
        let drop_n = filtered.len() - budget;
        filtered.drain(0..drop_n);
    }
    filtered
}

/// 判断当前光标是否明确回退到历史屏障之前（例如鼠标点回前面某行/左侧插入），若是则解除旧屏障。
pub(crate) fn is_caret_strictly_before(curr: CaretRect, barrier: CaretRect) -> bool {
    if curr.y + curr.line_height * 0.45 < barrier.y {
        return true;
    }
    let same_line = (curr.y - barrier.y).abs() <= barrier.line_height * 0.75;
    same_line && curr.x < barrier.x - 2.0
}

/// 判断待测字形屏幕矩形是否位于历史屏障之前（上方行，或同行左侧已输入过的旧字）。
/// 注意：同行判据不再给 `barrier.x` 额外加 `+2px` 容差，避免紧贴起点宽度仅 2~3px 的窄字母 (`i`/`l`/`j`) 被误拦。
pub(crate) fn is_rect_before_barrier(rect: ScreenRect, barrier: CaretRect) -> bool {
    if rect.bottom <= (barrier.y + barrier.line_height * 0.35).round() as i32 {
        return true;
    }
    let same_line = (rect.top as f32 - barrier.y).abs() <= barrier.line_height * 0.75;
    let barrier_x = barrier.x.floor() as i32;
    let center_x = (rect.left + rect.right) / 2;
    same_line && (rect.right <= barrier_x || center_x < barrier_x)
}

/// 计算策略 A 的二维旧字拦截屏障：
/// 当用户按 `Shift` 切换中英文使行内拼音分词撇号（`ni'hao -> nihao`）被移除时，
/// 整行右侧坐标会向左收缩数像素，此时新输入的英文字母可能恰好落在旧 `prev_caret_opt` 左侧边缘，
/// 必须解除过期旧光标屏障，避免首几个英文字母被误判为旧字拦截并阻塞重试。
pub(crate) fn compute_active_uia_barrier(
    is_whole_empty_commit: bool,
    is_ime_commit: bool,
    prev_tail: &[char],
    curr_tail: &[char],
    curr_caret: Option<CaretRect>,
    existing_anchor: Option<CaretRect>,
    prev_caret_opt: Option<CaretRect>,
) -> Option<CaretRect> {
    if is_whole_empty_commit {
        return None;
    }
    if !is_ime_commit {
        let prev_apos = prev_tail.iter().filter(|&&c| c == '\'').count();
        let curr_apos = curr_tail.iter().filter(|&&c| c == '\'').count();
        if prev_apos > curr_apos {
            return None;
        }
        // 全选/替换旧文本（例如 Edge 地址栏选中整串 URL 后直接键入首字母）时，
        // 旧 `prev_caret_opt` 位于旧选区位置，绝不能拦截左侧新输入的替换字符。
        if prev_tail.len() > curr_tail.len()
            && curr_tail.len() <= 3
            && !curr_tail.is_empty()
            && prev_tail.first() != curr_tail.first()
        {
            return None;
        }
    }
    let raw_barrier = if is_ime_commit {
        // 已确认拼音尾串被整词替换时，前一光标是拼音的末端，不能当作汉字起点。
        let stem_len = prev_tail.iter().rposition(|&ch| !is_pinyin_char(ch)).map_or(0, |i| i + 1);
        let replaced_pinyin = prev_tail.len() > stem_len
            && curr_tail.starts_with(&prev_tail[..stem_len])
            && curr_tail.get(stem_len).is_some_and(|ch| !ch.is_ascii());
        if replaced_pinyin { existing_anchor } else { existing_anchor.or(prev_caret_opt) }
    } else {
        prev_caret_opt
    };
    match (curr_caret, raw_barrier) {
        (Some(c), Some(b)) if is_caret_strictly_before(c, b) => None,
        _ => raw_barrier,
    }
}

/// 对账策略 A 发射后的光标位置，防止 Chromium MSAA `curr_caret` 滞后 1 帧导致下个词锚点倒退进已写汉字。
pub(crate) fn reconcile_post_emit_caret(
    curr_caret: Option<CaretRect>,
    last_rect: Option<ScreenRect>,
) -> Option<CaretRect> {
    let Some(r) = last_rect else {
        return curr_caret;
    };
    let glyph_end = CaretRect {
        x: r.right as f32,
        y: r.top as f32,
        line_height: r.height().max(12) as f32,
    };
    match curr_caret {
        Some(c)
            if (c.y - glyph_end.y).abs() <= glyph_end.line_height * 0.75
                && c.x >= glyph_end.x - 2.0 =>
        {
            Some(c)
        }
        _ => Some(glyph_end),
    }
}

/// 判断光标是否发生换行（包括向下回车/自动折行，以及多行输入框增高向上推升）。
#[inline]
pub(crate) fn is_line_changed(prev: CaretRect, curr: CaretRect) -> bool {
    (curr.y - prev.y).abs() > prev.line_height.max(curr.line_height) * 0.42
}

fn should_allow_strategy_c(
    final_attempt: bool, is_char: bool, unchanged: bool,
    prev: Option<CaretRect>, current: Option<CaretRect>,
) -> bool {
    final_attempt && is_char && !unchanged && prev.is_none() && current.is_some()
}

/// 判断是否应当尝试「冻结光标行内预编辑像素 Diff」（策略 B-Preedit）：
/// - 在存在 UIA CaretRange 的编辑器（如 Antigravity / DeepSeek）中，第 0 轮 (`attempt == 0`) 优先等待策略 A，绝不抢占；
/// - 在无 UIA CaretRange（如微信 Qt 6）或第 1 轮起光标仍未右移的拼音输入场景下，启用前后帧像素 Diff 捕捉拼音字母。
#[inline]
pub(crate) fn should_try_preedit_pixel_diff(
    ime_show_pinyin: bool,
    is_password: bool,
    is_cjk_pinyin_typing: bool,
    caret_advanced: bool,
    has_pre_key_strip: bool,
    has_uia_caret_range: bool,
    attempt: usize,
) -> bool {
    ime_show_pinyin
        && !is_password
        && is_cjk_pinyin_typing
        && !caret_advanced
        && has_pre_key_strip
        && (!has_uia_caret_range || attempt >= 1)
}

#[inline]
fn retry_native_preedit(
    before: &RawBgraImage,
    after: &RawBgraImage,
    grab: ScreenRect,
    mut entry: ScreenRect,
    anchor: CaretRect,
    previous_right: Option<i32>,
    enable_bg_mask: bool,
) -> Option<crate::capture::CapturedCell> {
    // 去掉行带上下边缘，只保留末尾四个行高宽度的区域。
    entry.left = previous_right
        .map(|x| (x - grab.left - 1).max(entry.left))
        .unwrap_or(entry.left + 1);
    entry.top += 5;
    entry.bottom -= 5;
    entry.right = entry.right.min(entry.left + (anchor.line_height * 4.0) as i32);
    if entry.left >= entry.right || entry.top >= entry.bottom {
        return None;
    }
    if previous_right.is_some() {
        return diff_preedit_strip_from_buffers(
            before, after, grab, entry, entry.left, anchor.line_height, enable_bg_mask,
        );
    }

    // 首次截屏可能已包含首字母，使用同帧触发空框单字检测。
    diff_preedit_2d_entry_from_buffers(
        after, after, grab, entry, anchor.line_height, true, enable_bg_mask,
    )
    .filter(|cell| (cell.screen_rect.left as f32 - anchor.x).abs() <= 6.0)
}

fn native_edit_at_end(hwnd: HWND) -> bool {
    if hwnd.0.is_null() || !is_win32_edit_class(hwnd) {
        return false;
    }
    let Some(len) = query_window_message(hwnd, WM_GETTEXTLENGTH, WPARAM(0)) else {
        return false;
    };
    // EM_GETSEL 将选区两端打包到 16 位字段，过长时返回 -1。
    len < u16::MAX as usize
        && query_window_message(hwnd, EM_GETSEL, WPARAM(0)) == Some((len << 16) | len)
}

#[inline]
fn compute_preedit_strip_rects(anchor_c: CaretRect) -> (ScreenRect, ScreenRect) {
    let inner_left_abs = (anchor_c.x.floor() as i32) - 1;
    let inner_top_abs = (anchor_c.y - 2.0).floor() as i32;
    // 拼音串宽度随 DPI（行高）放大：固定 300px 在 150%/200% 缩放下装不下 20 多个拼音字母。
    let strip_w = ((anchor_c.line_height * 15.0).round() as i32).clamp(300, 1800);
    let inner_right_abs = inner_left_abs + strip_w;
    let inner_bottom_abs = (anchor_c.y + anchor_c.line_height + 2.0).ceil() as i32;
    let pad = 3i32;
    let grab_rect = ScreenRect {
        left: inner_left_abs - pad,
        top: inner_top_abs - pad,
        right: inner_right_abs + pad,
        bottom: inner_bottom_abs + pad,
    };
    let inner_rel = ScreenRect {
        left: pad,
        top: pad,
        right: pad + (inner_right_abs - inner_left_abs),
        bottom: pad + (inner_bottom_abs - inner_top_abs),
    };
    (grab_rect, inner_rel)
}

enum PreeditBaseline {
    /// 已知精确光标基线时的 1D 行内预编辑条带（宽 300px，高 line_height + 4px）。
    LineStrip {
        anchor: CaretRect,
        grab_rect: ScreenRect,
        inner_rel: ScreenRect,
        before_img: RawBgraImage,
    },
}
fn capture_preedit_baseline_for_session(
    uia: Option<&IUIAutomation>,
    fg_hwnd: HWND,
    fg_tid: u32,
    seeded_elem: Option<&IUIAutomationElement>,
    just_seeded: bool,
    session: &mut Option<FocusSession>,
) -> Option<PreeditBaseline> {
    let fg_raw = fg_hwnd.0 as isize;
    let mut gui_info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: 读取前景线程 GUI 光标信息，并检查当前 IME 是否已通过 Shift 切换为英文模式。
    let has_gui = unsafe { GetGUIThreadInfo(fg_tid, &mut gui_info) }.is_ok();
    let s = session.as_mut().filter(|s| s.hwnd == fg_raw)?;
    let live = if seeded_elem.is_none() {
        focused_editor(uia, fg_hwnd)
    } else { None };
    let elem_ref = seeded_elem.or(live.as_ref());
    if unsafe { GetForegroundWindow() } != fg_hwnd
        || check_is_password_field(elem_ref, fg_hwnd, has_gui.then_some(&gui_info))
    { return None; }

    let mode = detect_ime_mode(fg_hwnd, fg_tid, has_gui.then_some(&gui_info));
    if !matches!(mode, ImeMode::CjkNative | ImeMode::CjkUnknown)
        && elem_ref.and_then(active_composition).is_none()
    {
        s.composition_anchor_caret = None;
        s.preedit_visual_right = None;
        s.last_preedit_strip = None;
        return None;
    }
    // 1. 若已经在拼写当前词（第 2~N 个拼音字母），直接复用 1D 行带与上一帧缓存，零竞态
    if s.updated_at.elapsed() > Duration::from_secs(2) {
        s.composition_anchor_caret = None;
        s.preedit_visual_right = None;
        s.last_preedit_strip = None;
    }
    if let Some(anchor_c) = s.composition_anchor_caret {
        if !visible_point(fg_hwnd, anchor_c.x as i32, (anchor_c.y + anchor_c.line_height / 2.0) as i32) {
            return None;
        }
        let (grab_rect, inner_rel) = compute_preedit_strip_rects(anchor_c);
        let before_img = if let Some((cached_rect, ref cached_img)) = s.last_preedit_strip {
            if cached_rect == grab_rect {
                cached_img.clone()
            } else {
                capture_screen_bgra(grab_rect)?
            }
        } else {
            capture_screen_bgra(grab_rect)?
        };
        return Some(PreeditBaseline::LineStrip {
            anchor: anchor_c,
            grab_rect,
            inner_rel,
            before_img,
        });
    }



    if let Some((rect, img)) = &s.last_preedit_strip {
        if Some(*rect) == elem_ref.and_then(entry_bounds)
            && s.updated_at.elapsed() < Duration::from_secs(2)
        {
            let measured = s.prev_caret.or_else(|| {
                entry_frame(fg_hwnd, elem_ref?, s.last_preedit_strip.as_ref())?.2
            });
            if let Some(anchor) = measured {
                if !visible_point(fg_hwnd, anchor.x as i32, (anchor.y + anchor.line_height / 2.0) as i32) {
                    return None;
                }
                let inner_rel = ScreenRect {
                    left: 0, right: img.width,
                    top: (anchor.y as i32 - rect.top - 2).max(0),
                    bottom: (anchor.y as i32 - rect.top + anchor.line_height as i32 + 2).min(img.height),
                };
                return Some(PreeditBaseline::LineStrip {
                    anchor, grab_rect: *rect, inner_rel, before_img: img.clone(),
                });
            }
        }
    }

    let live_caret = if just_seeded {
        s.prev_caret
    } else {
        locate_caret_rect(uia, elem_ref, fg_hwnd, has_gui.then_some(&gui_info))
            .0
    };

    if live_caret.is_none() && s.has_uia_text && s.prev_tail.is_empty() {
        if let Some((rect, img, Some(anchor))) = elem_ref.and_then(|e| entry_frame(fg_hwnd, e, None)) {
            return Some(PreeditBaseline::LineStrip {
                anchor, grab_rect: rect,
                inner_rel: ScreenRect { left: 0, right: img.width,
                    top: (anchor.y as i32 - rect.top - 2).max(0),
                    bottom: (anchor.y as i32 - rect.top + anchor.line_height as i32 + 2).min(img.height) },
                before_img: img,
            });
        }
    }
    if let Some(anchor_c) = live_caret {
        let (grab_rect, inner_rel) = compute_preedit_strip_rects(anchor_c);
        let before_img = capture_screen_bgra(grab_rect)?;
        return Some(PreeditBaseline::LineStrip {
            anchor: anchor_c,
            grab_rect,
            inner_rel,
            before_img,
        });
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn try_build_overlay_command(
    uia: Option<&IUIAutomation>,
    fg_hwnd: HWND,
    ev: &mut KeyInputEvent,
    fallback_chars: &mut Vec<char>,
    key_rx: &Receiver<KeyInputEvent>,
    pending: &mut Option<KeyInputEvent>,
    cfg: &Config,
    session: &mut Option<FocusSession>,
    pre_key_strip: Option<&PreeditBaseline>,
    attempt: usize,
    is_final_attempt: bool,
    seeded_on_this_key: bool,
    target_proc: Option<&str>,
) -> ProbeOutcome {
    let focused_elem = focused_editor(uia, fg_hwnd);

    let mut gui_info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: 读取前景线程 GUI 光标信息。
    let has_gui = unsafe { GetGUIThreadInfo(ev.fg_tid, &mut gui_info) }.is_ok();

    // 1. 隐私保护：双重密码框检测（UIA `IsPassword` + Win32 `ES_PASSWORD`）
    let is_password =
        check_is_password_field(focused_elem.as_ref(), fg_hwnd, has_gui.then_some(&gui_info));
    if is_password {
        LOCATOR_BLOCKED_PASSWORD.fetch_add(1, Ordering::Relaxed);
        record_activity(target_proc.map(str::to_string), "密码框隐私保护跳过");
        if debug_log::is_enabled() {
            debug_log::log_event(
                "FILTER",
                &format!("blocked=password proc={}", target_proc.unwrap_or("unknown")),
            );
        }
        return ProbeOutcome::DoneNoOp;
    }

    if unsafe { GetForegroundWindow() } != fg_hwnd { return ProbeOutcome::CancelAndDone; }
    let composition = focused_elem.as_ref().and_then(active_composition);
    let (primary_caret, mut curr_gui_caret) = locate_caret_rect(
        uia,
        focused_elem.as_ref(),
        fg_hwnd,
        has_gui.then_some(&gui_info),
    );
    if attempt == 0 && debug_log::is_enabled() {
        debug_log::log_event("CARET", &format!("primary={primary_caret:?} gui={curr_gui_caret:?} composing={}", composition.is_some()));
    }
    let session_same_hwnd = session.as_ref().filter(|s| s.hwnd == fg_hwnd.0 as isize);
    let prev_caret_opt = session_same_hwnd.and_then(|s| s.prev_caret);
    let prev_gui_caret_opt = session_same_hwnd.and_then(|s| s.prev_gui_caret);
    let existing_anchor = session_same_hwnd.and_then(|s| s.composition_anchor_caret);
    let existing_preedit_right = session_same_hwnd.and_then(|s| s.preedit_visual_right);

    // 预编辑仅可复用同一控件内实测的插入点。普通提交必须重新获取光标。
    let anchored_preedit = pre_key_strip.is_some() && !ev.is_vk_packet
        && matches!(ev.payload, KeyPayload::Char(ch) if is_pinyin_char(ch));
    if primary_caret.is_none() && !anchored_preedit {
        let missing_provider = session_same_hwnd.is_some_and(|s| !s.has_uia_text && s.prev_caret.is_none())
            && composition.is_none() && gui_info.hwndCaret.0.is_null();
        if !is_final_attempt && !missing_provider { return ProbeOutcome::Retry; }
        LOCATOR_NO_CARET_COUNT.fetch_add(1, Ordering::Relaxed);
        record_activity(target_proc.map(str::to_string), "未确认活动光标");
        if debug_log::is_enabled() {
            debug_log::log_event("NOOP", &format!("reason=no_active_caret proc={}", target_proc.unwrap_or("unknown")));
        }
        // 保留同一焦点的已提交文本基线，供悬浮组词结束后做整词差分。
        if let Some(s) = session.as_mut() {
            s.prev_caret = None;
            s.prev_gui_caret = None;
            // 同一编辑器暂时丢失光标时保留已经验证过的组词起点。
            s.preedit_visual_right = None;
            s.last_preedit_strip = None;
        }
        return ProbeOutcome::DoneNoOp;
    }
    let primary_advanced = match (prev_caret_opt, primary_caret) {
        (Some(p), Some(c)) => (c.x - p.x) >= 1.8 && (c.y - p.y).abs() <= c.line_height * 0.7,
        _ => false,
    };
    let gui_advanced = match (prev_gui_caret_opt, curr_gui_caret) {
        (Some(p), Some(c)) => (c.x - p.x) >= 1.8 && (c.y - p.y).abs() <= c.line_height * 0.7,
        _ => false,
    };
    let used_gui_fallback = !primary_advanced && gui_advanced;
    let mut curr_caret = if used_gui_fallback {
        curr_gui_caret
    } else {
        primary_caret
    };
    let mut effective_prev_caret = if used_gui_fallback {
        prev_gui_caret_opt.or(prev_caret_opt)
    } else {
        prev_caret_opt
    };

    // 换行/切输入框守卫：
    // - 按回车等非可见字符键导致换行时，保持静默撤除旧行粒子并更新基线；
    // - 当用户敲入可见字符并发生换行或同一窗口内点入另一输入框时，仅清除旧行/旧框的屏障与文本基线，
    //   继续向下执行策略 A/B/C 为当前新字符正常生成上浮动效，绝不吞字！
    let mut line_switched_for_char = false;
    let mut box_switched_for_char = false;
    if let (Some(prev_c), Some(curr_c)) = (effective_prev_caret, curr_caret) {
        if is_line_changed(prev_c, curr_c) {
            if !matches!(ev.payload, KeyPayload::Char(_)) {
                let (new_tail, new_has_uia) = if !is_password {
                    focused_elem
                        .as_ref()
                        .and_then(|elem| read_uia_caret_and_tail(uia, elem, TAIL_WINDOW_CHARS))
                        .map(|(_, t)| (t, true))
                        .unwrap_or_else(|| {
                            (
                                session_same_hwnd
                                    .map(|s| s.prev_tail.clone())
                                    .unwrap_or_default(),
                                session_same_hwnd.map(|s| s.has_uia_text).unwrap_or(false),
                            )
                        })
                } else {
                    (Vec::new(), false)
                };
                *session = Some(FocusSession {
                    hwnd: fg_hwnd.0 as isize,
                    prev_tail: new_tail,
                    has_uia_text: new_has_uia,
                    prev_caret: Some(curr_c),
                    prev_gui_caret: curr_gui_caret,
                    composition_anchor_caret: None,
                    preedit_visual_right: None,
                    last_preedit_strip: None,
                    updated_at: Instant::now(),
                });
                return ProbeOutcome::CancelAndDone;
            }
            line_switched_for_char = true;
            let max_lh = prev_c.line_height.max(curr_c.line_height).max(16.0);
            if (curr_c.y - prev_c.y).abs() > max_lh * 1.8 {
                box_switched_for_char = true;
            }
            if debug_log::is_enabled() && attempt == 0 {
                debug_log::log_event(
                    "LOCATE",
                    &format!(
                        "line_or_box_switch proc={} box_switch={} prev_y={:.0} curr_y={:.0}",
                        target_proc.unwrap_or("unknown"),
                        u8::from(box_switched_for_char),
                        prev_c.y,
                        curr_c.y
                    ),
                );
            }
        }
    }
    if line_switched_for_char {
        effective_prev_caret = None;
    }
    let prev_caret_opt = if line_switched_for_char {
        None
    } else {
        prev_caret_opt
    };

    let mut caret_advanced = match (effective_prev_caret, curr_caret) {
        (Some(p), Some(c)) => {
            (c.x - p.x) >= 1.8 && (c.y - p.y).abs() <= c.line_height * 0.7
        }
        _ => false,
    };

    // 计算本次输入的真实新字符预算：
    // 普通英文单键最多只新增 1 个字符，绝不允许把前面已输入的字母混入本批次；
    // 只有空格/回车/中文选词数字上屏或 VK_PACKET 等才允许最多提取 3 字/整词。
    let ime_mode = if composition.is_some() {
        ImeMode::CjkNative
    } else {
        detect_ime_mode(fg_hwnd, ev.fg_tid, has_gui.then_some(&gui_info))
    };
    let is_cjk_possible = matches!(ime_mode, ImeMode::CjkNative | ImeMode::CjkUnknown);
    // 若用户已按 Shift 切到英文输入模式或切换到了新行/新输入框，清理旧锚点，绝不跨模式/跨框残留。
    let existing_anchor = existing_anchor
        .filter(|_| is_cjk_possible && !line_switched_for_char)
        .or_else(|| {
            // 预编辑范围的左边界是输入法报告的起点；不可用拼音末端裁掉提交的第一个字。
            if line_switched_for_char || !matches!(ev.payload, KeyPayload::Char(ch) if is_pinyin_char(ch)) { return None; }
            let r = composition?;
            let c = curr_caret?;
            (r.width() > 2 && (r.right as f32 - c.x).abs() <= 3.0
                && (r.bottom as f32 - c.y - c.line_height).abs() <= 3.0)
                .then_some(CaretRect {x: r.left as f32, ..c})
        });
    let mut single_key_budget = fallback_chars.len().clamp(1, MAX_CONCURRENT_GLYPHS);
    let is_digit_commit = (ime_mode == ImeMode::CjkNative
        || (ime_mode == ImeMode::CjkUnknown && existing_anchor.is_some()))
        && fallback_chars.iter().any(|c| c.is_ascii_digit());
    let is_multi_commit =
        ev.payload == KeyPayload::SpaceOrCommit || ev.is_vk_packet || is_digit_commit;
    let mut max_new_chars = if is_multi_commit {
        MAX_CONCURRENT_GLYPHS
    } else {
        single_key_budget
    };

    // 2. 策略 A：非密码框且支持 UIA 文本范围 Diff（覆盖 Win11 记事本、VS Code、Edge/Chrome、Word 等）
    let mut uia_text_unchanged_pending = false;
    let mut has_uia_caret_range = false;
    let mut uia_detected_cjk_commit = false;
    let mut committed_hanzi = None;
    let mut cold_seed_race_recovered = false;
    if primary_caret.is_some() {
        if let Some(elem) = focused_elem.as_ref() {
            if let Some((caret_range_opt, curr_tail)) =
                read_uia_caret_and_tail(uia, elem, TAIL_WINDOW_CHARS)
            {
                has_uia_caret_range = caret_range_opt.is_some();
                let prev_had_uia_text = if box_switched_for_char {
                    false
                } else {
                    session_same_hwnd.map(|s| s.has_uia_text).unwrap_or(false)
                };
                let prev_tail = if box_switched_for_char {
                    &[]
                } else {
                    session_same_hwnd
                        .filter(|s| s.has_uia_text)
                        .map(|s| s.prev_tail.as_slice())
                        .unwrap_or(&[])
                };
                let prev_known_empty = prev_had_uia_text && prev_tail.is_empty();
                let allow_disjoint_commit = is_multi_commit
                    && curr_tail.len() <= MAX_IME_COMMIT_GLYPHS
                    && curr_tail
                        .last()
                        .map(|c| !c.is_ascii() && !c.is_whitespace())
                        .unwrap_or(false)
                    && (prev_caret_opt.is_none() || caret_advanced || existing_anchor.is_some());

                let mut inserted_indices = observed_insertions(
                    prev_tail,
                    &curr_tail,
                    prev_known_empty,
                    allow_disjoint_commit,
                    is_multi_commit,
                    existing_anchor.is_some(),
                    single_key_budget,
                );
                if inserted_indices.is_empty() {
                    if let Some((recovered_indices, clear_prev_caret)) =
                        detect_rewound_prefix_insertion(
                            prev_tail,
                            &curr_tail,
                            fallback_chars,
                            curr_caret,
                            prev_caret_opt,
                            caret_advanced,
                            matches!(ev.payload, KeyPayload::Char(_)),
                        )
                    {
                        inserted_indices = recovered_indices;
                        if clear_prev_caret {
                            effective_prev_caret = None;
                        }
                    }
                }

                if !inserted_indices.is_empty() {
                    let has_newline_insert = inserted_indices
                        .iter()
                        .any(|&idx| matches!(curr_tail[idx], '\n' | '\r'));
                    let raw_non_ws: Vec<(usize, char)> = inserted_indices
                        .iter()
                        .copied()
                        .filter_map(|idx| {
                            let ch = curr_tail[idx];
                            if ch.is_whitespace() || ch.is_control() {
                                None
                            } else {
                                Some((idx, ch))
                            }
                        })
                        .collect();

                    // 一次性涌入过多文字（超过 MAX_BULK_INSERT_CHARS，如大段粘贴/自动补全），静默同步基线并撤除残余动画
                    if raw_non_ws.len() > MAX_BULK_INSERT_CHARS {
                        *session = Some(FocusSession {
                            hwnd: fg_hwnd.0 as isize,
                            prev_tail: curr_tail,
                            has_uia_text: true,
                            prev_caret: curr_caret,
                            prev_gui_caret: curr_gui_caret,
                            composition_anchor_caret: None,
                            preedit_visual_right: None,
                            last_preedit_strip: None,
                            updated_at: Instant::now(),
                        });
                        return ProbeOutcome::CancelAndDone;
                    }

                    // 高速连击期间，若定位过程中队列已收到同窗后续按键且目标控件已一并落盘，
                    // 立即吸收同窗排队按键同步扩大本批预算，避免前键丢字、后键误报 uia_text_unchanged。
                    let raw_non_ws_len = raw_non_ws.len();
                    if !is_multi_commit && raw_non_ws_len > single_key_budget {
                        let prev_fb_len = fallback_chars.len();
                        absorb_queued_same_window_chars(
                            fg_hwnd.0 as isize,
                            key_rx,
                            pending,
                            ev,
                            fallback_chars,
                            raw_non_ws_len,
                            target_proc,
                        );
                        single_key_budget = fallback_chars.len().clamp(1, MAX_CONCURRENT_GLYPHS);
                        max_new_chars = single_key_budget;
                        if fallback_chars.len() > prev_fb_len {
                            let refreshed_has_gui =
                                unsafe { GetGUIThreadInfo(ev.fg_tid, &mut gui_info) }.is_ok();
                            let (refreshed_primary, refreshed_gui) = locate_caret_rect(
                                uia,
                                focused_elem.as_ref(),
                                fg_hwnd,
                                refreshed_has_gui.then_some(&gui_info),
                            );
                            let refreshed_caret = if used_gui_fallback {
                                refreshed_gui.or(refreshed_primary)
                            } else {
                                refreshed_primary
                            };
                            if let Some(rc) = refreshed_caret {
                                curr_caret = Some(rc);
                                curr_gui_caret = refreshed_gui.or(curr_gui_caret);
                                caret_advanced = match effective_prev_caret {
                                    Some(p) => {
                                        (rc.x - p.x) >= 1.8
                                            && (rc.y - p.y).abs() <= rc.line_height * 0.7
                                    }
                                    None => false,
                                };
                            }
                        }
                    }

                    let single_ascii_alpha_key = !is_multi_commit
                        && !fallback_chars.is_empty()
                        && fallback_chars.iter().all(|c| c.is_ascii_alphabetic());

                    let non_ws = filter_trailing_inserted(
                        &curr_tail,
                        raw_non_ws,
                        caret_range_opt.is_some(),
                        is_multi_commit,
                        single_key_budget,
                        single_ascii_alpha_key,
                    );

                    if non_ws.is_empty() {
                        *session = Some(FocusSession {
                            hwnd: fg_hwnd.0 as isize,
                            prev_tail: curr_tail,
                            has_uia_text: true,
                            prev_caret: curr_caret,
                            prev_gui_caret: curr_gui_caret,
                            composition_anchor_caret: None,
                            preedit_visual_right: None,
                            last_preedit_strip: None,
                            updated_at: Instant::now(),
                        });
                        return if has_newline_insert {
                            ProbeOutcome::CancelAndDone
                        } else {
                            ProbeOutcome::DoneNoOp
                        };
                    }

                    let non_ws_all_pinyin = non_ws.iter().all(|(_, ch)| is_pinyin_char(*ch));
                    let has_pinyin_apostrophe = non_ws.iter().any(|(_, ch)| *ch == '\'')
                        && !fallback_chars.is_empty()
                        && fallback_chars.iter().all(|c| c.is_ascii_alphabetic());
                    let is_inline_pinyin_key = !ev.is_vk_packet
                        && ev.payload != KeyPayload::SpaceOrCommit
                        && (ime_mode == ImeMode::CjkNative && non_ws_all_pinyin
                            || (ime_mode == ImeMode::CjkUnknown
                                && non_ws_all_pinyin
                                && has_pinyin_apostrophe));
                    let next_anchor = if is_inline_pinyin_key {
                        existing_anchor.or(prev_caret_opt)
                    } else {
                        None
                    };

                    if is_inline_pinyin_key && !cfg.ime_show_pinyin {
                        *session = Some(FocusSession {
                            hwnd: fg_hwnd.0 as isize,
                            prev_tail: curr_tail,
                            has_uia_text: true,
                            prev_caret: curr_caret,
                            prev_gui_caret: curr_gui_caret,
                            composition_anchor_caret: next_anchor,
                            preedit_visual_right: None,
                            last_preedit_strip: None,
                            updated_at: Instant::now(),
                        });
                        return ProbeOutcome::DoneNoOp;
                    }

                    let has_non_ascii = non_ws.iter().any(|(_, ch)| !ch.is_ascii());
                    let is_ime_commit = has_non_ascii
                        && (is_multi_commit
                            || existing_anchor.is_some()
                            || curr_tail.len() <= prev_tail.len()
                            || non_ws.len() > 1);
                    if is_ime_commit {
                        uia_detected_cjk_commit = true;
                        if !has_newline_insert && non_ws.len() == raw_non_ws_len {
                            committed_hanzi = contiguous_hanzi_count(&non_ws);
                        }
                    }

                    if let Some(ref caret_range) = caret_range_opt {
                        let is_whole_empty_commit = is_ime_commit
                            && (known_empty_for_diff(
                                prev_known_empty,
                                is_multi_commit,
                                existing_anchor.is_some(),
                                curr_tail.len(),
                                single_key_budget,
                            ) || allow_disjoint_commit)
                            && non_ws.first().map(|&(idx, _)| idx == 0).unwrap_or(false)
                            && curr_tail.len() <= MAX_IME_COMMIT_GLYPHS;
                        let active_barrier = compute_active_uia_barrier(
                            is_whole_empty_commit,
                            is_ime_commit,
                            prev_tail,
                            &curr_tail,
                            curr_caret,
                            existing_anchor,
                            prev_caret_opt,
                        );
                        let single_char_caret_advanced = raw_non_ws_len == 1
                            && non_ws.len() == 1
                            && !is_ime_commit
                            && caret_advanced;
                        let (batch, had_blocked_stale_rects, spanned_multiple_lines, rejected_stale_uia_rect) =
                            build_uia_diff_batch(
                                caret_range,
                                &curr_tail,
                                &non_ws,
                                active_barrier,
                                curr_caret,
                                is_ime_commit,
                                single_char_caret_advanced,
                                cfg,
                            );
                        if spanned_multiple_lines {
                            *session = Some(FocusSession {
                                hwnd: fg_hwnd.0 as isize,
                                prev_tail: curr_tail,
                                has_uia_text: true,
                                prev_caret: curr_caret,
                                prev_gui_caret: curr_gui_caret,
                                composition_anchor_caret: None,
                                preedit_visual_right: None,
                                last_preedit_strip: None,
                                updated_at: Instant::now(),
                            });
                            return ProbeOutcome::CancelAndDone;
                        }
                        let can_fallback_strategy_b_strip = is_ime_commit
                            && !had_blocked_stale_rects
                            && batch.len() < non_ws.len()
                            && non_ws.len() > 1
                            && matches!(
                                (curr_caret, existing_anchor.or(effective_prev_caret)),
                                (Some(c), Some(a))
                                    if (c.y - a.y).abs() <= c.line_height * 0.7
                                        && (c.x - a.x)
                                            >= c.line_height * (non_ws.len() as f32 * 0.55)
                            );
                        if !batch.is_empty() && !can_fallback_strategy_b_strip
                            && !(is_ime_commit && batch.len() != non_ws.len() && !is_final_attempt) {
                            let effective_caret = reconcile_post_emit_caret(
                                curr_caret,
                                batch.last().map(|e| e.screen_rect),
                            );
                            *session = Some(FocusSession {
                                hwnd: fg_hwnd.0 as isize,
                                prev_tail: curr_tail,
                                has_uia_text: true,
                                prev_caret: effective_caret,
                                prev_gui_caret: curr_gui_caret,
                                composition_anchor_caret: if is_ime_commit { None } else { next_anchor },
                                preedit_visual_right: None,
                                last_preedit_strip: None,
                                updated_at: Instant::now(),
                            });
                            return ProbeOutcome::Emit(OverlayCommand::SpawnBatch {
                                events: batch,
                                is_ime_commit,
                            });
                        }
                        if (had_blocked_stale_rects
                            || (is_ime_commit
                                && batch.len() != non_ws.len()
                                && !rejected_stale_uia_rect))
                            && !is_final_attempt
                        {
                            // 仅因 UIA 坐标尚停留在旧位置而被屏障拦截，保持 prev_tail 不变继续重试
                            return ProbeOutcome::Retry;
                        }
                    }
                    // 若有文本 Diff 变化但 UIA TextRange 矩形未给出，仅在最后一轮或光标已推进准备走策略 B 时才提交新基线；
                    // 否则保留旧 `prev_tail`，避免非最后一轮 `Retry` 时下一轮误判为 `uia_text_unchanged_pending`。
                    let can_commit_tail = is_final_attempt
                        || (curr_caret.is_some() && caret_advanced)
                        || is_inline_pinyin_key;
                    if can_commit_tail {
                        *session = Some(FocusSession {
                            hwnd: fg_hwnd.0 as isize,
                            prev_tail: curr_tail,
                            has_uia_text: true,
                            prev_caret: prev_caret_opt,
                            prev_gui_caret: curr_gui_caret,
                            composition_anchor_caret: if is_inline_pinyin_key {
                                existing_anchor.or(prev_caret_opt)
                            } else {
                                existing_anchor
                            },
                            preedit_visual_right: None,
                            last_preedit_strip: None,
                            updated_at: Instant::now(),
                        });
                    } else {
                        return ProbeOutcome::Retry;
                    }
                } else if curr_tail.len() < prev_tail.len()
                    && ev.payload == KeyPayload::SpaceOrCommit
                {
                    // 例如按回车发送消息后输入框被清空：同步空基线并解除 30s 冷却锁，确保下条消息立即生效
                    *session = Some(FocusSession {
                        hwnd: fg_hwnd.0 as isize,
                        prev_tail: curr_tail,
                        has_uia_text: true,
                        prev_caret: curr_caret,
                        prev_gui_caret: curr_gui_caret,
                        composition_anchor_caret: None,
                        preedit_visual_right: None,
                        last_preedit_strip: None,
                        updated_at: Instant::now(),
                    });
                    return ProbeOutcome::CancelAndDone;
                } else if curr_tail.len() < prev_tail.len() && is_final_attempt {
                    // 外部脚本清空或退格后 UIA 文本延迟缩窄：先同步较短 `prev_tail` 避免后续键误报 uia_text_unchanged，
                    // 但不提前返回 DoneNoOp，放行给策略 B-Preedit（首拼音像素差分）和策略 B（光标右移）兜底。
                    if let Some(s) = session.as_mut().filter(|s| s.hwnd == fg_hwnd.0 as isize) {
                        s.prev_tail = curr_tail;
                        s.has_uia_text = true;
                        s.updated_at = Instant::now();
                    }
                    uia_text_unchanged_pending = true;
                } else if seeded_on_this_key
                    && is_final_attempt
                    && !caret_advanced
                    && matches!(ev.payload, KeyPayload::Char(ch) if curr_tail.last().is_some_and(|t| *t == ch || t.eq_ignore_ascii_case(&ch)))
                {
                    // 首键触发 `need_seed` 时目标应用在读取 `prev_tail` 之前就已完成首字落盘，
                    // 导致 `curr_tail == prev_tail` 且结尾恰为刚键入的字符：放行策略 C 补救该首字。
                    cold_seed_race_recovered = true;
                    effective_prev_caret = None;
                } else {
                    uia_text_unchanged_pending = true;
                }
            }
        }
    }
    if cold_seed_race_recovered && debug_log::is_enabled() {
        debug_log::log_event(
            "LOCATE",
            &format!(
                "cold_seed_race_recovered proc={}",
                target_proc.unwrap_or("unknown")
            ),
        );
    }
    let effective_prev_caret = effective_prev_caret;

    let is_cjk_pinyin_typing = is_cjk_possible
        && !ev.is_vk_packet
        && ev.payload != KeyPayload::SpaceOrCommit
        && !fallback_chars.is_empty()
        && fallback_chars.iter().all(|c| is_pinyin_char(*c));
    let is_anchor_commit = existing_anchor.is_some()
        && is_cjk_possible
        && (is_multi_commit
            || uia_detected_cjk_commit
            || (!ev.is_vk_packet && fallback_chars.iter().any(|c| !is_pinyin_char(*c))));

    // 2.5 策略 B-Preedit（冻结光标/隐藏光标/空框冷启动行内预编辑像素 Diff）：
    // 只能在已验证的预编辑行寻找变化，不能扫描候选窗推断插入点。
    if should_try_preedit_pixel_diff(
        cfg.ime_show_pinyin,
        is_password,
        is_cjk_pinyin_typing,
        caret_advanced,
        pre_key_strip.is_some(),
        has_uia_caret_range,
        attempt,
    ) {
        match pre_key_strip {
            Some(PreeditBaseline::LineStrip {
                anchor: anchor_c,
                grab_rect,
                inner_rel,
                before_img,
            }) => {
                let caret_near_anchor = curr_caret
                    .map(|cc| {
                        (cc.y - anchor_c.y).abs() <= anchor_c.line_height * 0.7
                            && (cc.x - anchor_c.x).abs() <= 4.0
                    })
                    .unwrap_or(true);
                if caret_near_anchor && composition.is_none_or(|r| {
                    anchor_c.y < r.bottom as f32 && anchor_c.y + anchor_c.line_height > r.top as f32
                }) {
                    if let Some(after_img) = capture_screen_bgra(*grab_rect) {
                        let search_left_rel = existing_preedit_right
                            .map(|r| (r - grab_rect.left - 1).max(inner_rel.left))
                            .unwrap_or(inner_rel.left);
                        // 保留整行背景样本，切断行带会将输入面板整块刷新的边缘当成新字。
                        // 只接收紧邻上一字的变化，远处噪点交给去边缘的重试路径。
                        let valid_preedit = |cell: &crate::capture::CapturedCell| {
                            let gap = cell.screen_rect.left - grab_rect.left - search_left_rel;
                            gap <= (anchor_c.line_height * fallback_chars.len() as f32).ceil() as i32
                                && valid_preedit_width(fallback_chars, cell.screen_rect, *anchor_c)
                        };
                        let mut cell = diff_preedit_strip_from_buffers(
                            before_img,
                            &after_img,
                            *grab_rect,
                            *inner_rel,
                            search_left_rel,
                            anchor_c.line_height,
                            cfg.enable_bg_mask,
                        ).filter(valid_preedit);
                        // 候选窗刷新会改变整条截图边缘。重试时只比较拼音末端附近的行内像素。
                        if cell.is_none()
                            && (attempt >= 1 || is_final_attempt || existing_preedit_right.is_some())
                            && ime_mode == ImeMode::CjkNative
                            && fallback_chars.len() == 1
                            && (uia_text_unchanged_pending || focused_elem.is_none())
                            && has_gui
                            // 已测到拼音末端时只比较两帧的新增墨迹，无须跨进程查询选区。
                            // 首字会尝试单帧识别，仍须确认光标位于文本末尾。
                            && (existing_preedit_right.is_some() || native_edit_at_end(gui_info.hwndFocus))
                        {
                            cell = retry_native_preedit(
                                before_img,
                                &after_img,
                                *grab_rect,
                                *inner_rel,
                                *anchor_c,
                                existing_preedit_right,
                                cfg.enable_bg_mask,
                            ).filter(valid_preedit);
                        }
                        if let Some(cell) = cell {
                            if cell.screen_rect.right > anchor_c.x.floor() as i32 {
                                let dpi = query_dpi_scale_at_point(
                                    cell.screen_rect.left,
                                    cell.screen_rect.top,
                                );
                                let same_hwnd_now =
                                    session.as_ref().filter(|s| s.hwnd == fg_hwnd.0 as isize);
                                let preserved_tail = same_hwnd_now
                                    .map(|s| s.prev_tail.clone())
                                    .unwrap_or_default();
                                let preserved_has_uia =
                                    same_hwnd_now.map(|s| s.has_uia_text).unwrap_or(false);
                                let new_anchor = existing_anchor.or(Some(*anchor_c));
                                let cell_rect = cell.screen_rect;
                                *session = Some(FocusSession {
                                    hwnd: fg_hwnd.0 as isize,
                                    prev_tail: preserved_tail,
                                    has_uia_text: preserved_has_uia,
                                    prev_caret: curr_caret.or(Some(*anchor_c)),
                                    prev_gui_caret: curr_gui_caret,
                                    composition_anchor_caret: new_anchor,
                                    preedit_visual_right: Some(cell_rect.right),
                                    last_preedit_strip: {
                                        let (next, _) = compute_preedit_strip_rects(*anchor_c);
                                        if next == *grab_rect {
                                            Some((*grab_rect, after_img))
                                        } else {
                                            capture_screen_bgra(next).map(|img| (next, img))
                                        }
                                    },
                                    updated_at: Instant::now(),
                                });
                                return ProbeOutcome::Emit(OverlayCommand::SpawnBatch {
                                    events: vec![SpawnGlyphEvent {
                                        screen_rect: cell_rect,
                                        dpi_scale: dpi,
                                        bg_color: cell.bg_color,
                                        use_bg_mask: cell.use_bg_mask,
                                        captured_glyph: cell.glyph,
                                        fallback_char: fallback_chars.last().copied(),
                                        fallback_fg_color: rgb_u8_to_f32(cell.fg_color),
                                        delay_ms: 0,
                                    }],
                                    is_ime_commit: false,
                                });
                            }
                        }
                    }
                    if !is_final_attempt {
                        return ProbeOutcome::Retry;
                    }
                }
            }

            None => {}
        }
    }

    // UIA 明确已读取文本但未产生任何新插入：
    // 若光标也未右移，非最后一轮继续等待异步渲染，最后一轮直接结束不再穿透到策略 C 抓旧字！
    if uia_text_unchanged_pending && !caret_advanced {
        if is_final_attempt {
            if debug_log::is_enabled() {
                debug_log::log_event(
                    "NOOP",
                    &format!(
                        "reason=uia_text_unchanged proc={} has_caret={}",
                        target_proc.unwrap_or("unknown"),
                        curr_caret.is_some()
                    ),
                );
            }
            return ProbeOutcome::DoneNoOp;
        }
        return ProbeOutcome::Retry;
    }

    // 3. 策略 B 前光标位移不变量守卫（非 UIA 场景）：
    // 若同一行内光标未右移（例如 TSF 延迟或处于悬浮候选框组词中），检查是否为行内拼音缩窄/等宽上屏；否则绝不回溯抓取左侧旧字符。
    let mut inline_commit_anchor: Option<CaretRect> = None;
    if let (Some(prev_c), Some(curr_c)) = (effective_prev_caret, curr_caret) {
        let same_line = (curr_c.y - prev_c.y).abs() <= curr_c.line_height * 0.7;
        if same_line && curr_c.x <= prev_c.x + 1.5 {
            if (is_anchor_commit || is_multi_commit)
                && should_accept_inline_commit_anchor(prev_c.x, curr_c.x, is_final_attempt)
            {
                if let Some(anchor) = existing_anchor {
                    let anchor_same_line =
                        (curr_c.y - anchor.y).abs() <= curr_c.line_height * 0.7;
                    if anchor_same_line && (curr_c.x - anchor.x) >= 2.5 {
                        inline_commit_anchor = Some(anchor);
                    }
                }
            }
            if inline_commit_anchor.is_none() {
                if !is_final_attempt {
                    return ProbeOutcome::Retry;
                }
                if curr_c.x < prev_c.x - 1.5 {
                    update_session_caret(session, fg_hwnd, Some(curr_c), curr_gui_caret, None);
                    return ProbeOutcome::CancelAndDone;
                }
                if debug_log::is_enabled() {
                    debug_log::log_event(
                        "NOOP",
                        &format!(
                            "reason=caret_not_advanced proc={} prev_x={:.1} curr_x={:.1}",
                            target_proc.unwrap_or("unknown"),
                            prev_c.x,
                            curr_c.x
                        ),
                    );
                }
                return ProbeOutcome::DoneNoOp;
            }
        }
    }

    // 4. 策略 B：使用已验证的光标位移定位新增文字。
    //    依据光标水平位移区间 [anchor_x .. curr_x] 直接从桌面截取已渲染字符并垂直投影切分
    if let Some(curr_c) = curr_caret {
        if matches!(ime_mode, ImeMode::CjkUnknown | ImeMode::CjkNative)
            && ev.payload == KeyPayload::SpaceOrCommit
            && !uia_detected_cjk_commit
        {
            if let Some(prev_c) = effective_prev_caret {
                let same_prev_line = (curr_c.y - prev_c.y).abs() <= curr_c.line_height * 0.7;
                if same_prev_line && curr_c.x > prev_c.x + 1.5 {
                    // 排除旧字边缘、光标和编辑框上下边线，避免普通空格重播整段拼音。
                    let gap_left = prev_c.x.floor() as i32 + 1;
                    let gap_right = curr_c.x.floor() as i32 - 1;
                    let gap_has_ink = gap_right > gap_left + 1
                        && !capture_and_segment_strip(
                            ScreenRect {
                                left: gap_left,
                                top: (curr_c.y + curr_c.line_height * 0.15).floor() as i32,
                                right: gap_right,
                                bottom: (curr_c.y + curr_c.line_height * 0.85).ceil() as i32,
                            },
                            curr_c.line_height,
                            1,
                            true,
                            false,
                        )
                        .is_empty();
                    if !gap_has_ink {
                        update_session_caret(session, fg_hwnd, Some(curr_c), curr_gui_caret, None);
                        return ProbeOutcome::DoneNoOp;
                    }
                }
            }
        }

        // 若存在行内组词锚点且本次发生拼音转中文上屏（含变宽上屏如 zg -> 中国），优先从组词起点全量提取汉字
        let wide_anchor = if is_anchor_commit {
            existing_anchor.filter(|anchor| {
                (curr_c.y - anchor.y).abs() <= curr_c.line_height * 0.7
                    && (curr_c.x - anchor.x) >= 2.5
            })
        } else {
            None
        };
        if let Some(anchor_c) = inline_commit_anchor.or(wide_anchor).or(effective_prev_caret) {
            let dx = curr_c.x - anchor_c.x;
            let same_line = (curr_c.y - anchor_c.y).abs() <= curr_c.line_height * 0.7;
            if same_line && dx > 360.0 {
                // 一次性位移过宽（例如大段粘贴），仅同步新光标位置并撤除活跃动画
                update_session_caret(session, fg_hwnd, Some(curr_c), curr_gui_caret, None);
                return ProbeOutcome::CancelAndDone;
            }
            if same_line && (1.8..=360.0).contains(&dx) {
                if ev.payload == KeyPayload::SpaceOrCommit
                    && matches!(ime_mode, ImeMode::None | ImeMode::CjkEnglish)
                    && !ev.is_vk_packet
                {
                    update_session_caret(session, fg_hwnd, Some(curr_c), curr_gui_caret, None);
                    return ProbeOutcome::DoneNoOp;
                }

                if is_cjk_pinyin_typing && !cfg.ime_show_pinyin {
                    update_session_caret(
                        session,
                        fg_hwnd,
                        Some(curr_c),
                        curr_gui_caret,
                        existing_anchor.or(Some(anchor_c)),
                    );
                    return ProbeOutcome::DoneNoOp;
                }

                let strip_right = curr_c.x.floor() as i32;
                let mut strip_left = (anchor_c.x.floor() as i32).min(strip_right - 1);
                let is_wide_cjk_jump_commit =
                    is_cjk_possible && !is_cjk_pinyin_typing && dx > curr_c.line_height * 1.45;
                let is_commit_mode = uia_detected_cjk_commit
                    || is_wide_cjk_jump_commit
                    || (!is_cjk_pinyin_typing
                        && (is_anchor_commit
                            || (is_multi_commit
                                && ime_mode != ImeMode::None
                                && ime_mode != ImeMode::CjkEnglish)));
                let effective_budget = if is_commit_mode {
                    MAX_IME_COMMIT_GLYPHS
                } else if is_multi_commit {
                    max_new_chars
                } else {
                    single_key_budget
                };

                // 若本次仅预算 1 个字符且位移异常偏宽，钳制左侧避免吞入前面的旧字母
                if effective_budget == 1 && dx > curr_c.line_height * 1.45 {
                    strip_left = ((curr_c.x - curr_c.line_height * 1.25).floor() as i32)
                        .max(strip_left)
                        .min(strip_right - 2);
                }

                let strip_rect = ScreenRect {
                    left: strip_left,
                    top: (curr_c.y - 2.0).floor() as i32,
                    right: strip_right,
                    bottom: (curr_c.y + curr_c.line_height + 2.0).ceil() as i32,
                };
                let merge_gaps = is_commit_mode && ime_mode != ImeMode::CjkEnglish;
                // RichEdit 切换中西文字体可能在提交瞬间增大行框。按前序真实行高估算字宽，
                // 保留完整采样区，交给像素检查去掉多余留白。
                let prior_height = effective_prev_caret.map_or(anchor_c.line_height, |p| p.line_height);
                let glyph_height = if curr_c.line_height > prior_height * 1.25 {
                    prior_height
                } else {
                    curr_c.line_height
                };
                let glyph_height = commit_segmentation_height(glyph_height, dx, committed_hanzi);
                let cells = capture_and_segment_strip(
                    strip_rect,
                    glyph_height,
                    effective_budget,
                    merge_gaps,
                    cfg.enable_bg_mask,
                );
                let min_valid_right = anchor_c.x.floor() as i32 + 1;
                let single_expected_ch = if effective_budget == 1
                    && !is_commit_mode
                    && matches!(ev.payload, KeyPayload::Char(_))
                {
                    fallback_chars
                        .last()
                        .copied()
                        .filter(|ch| !ch.is_whitespace() && !ch.is_control())
                } else {
                    None
                };
                let cells: Vec<_> = cells
                    .into_iter()
                    .filter(|c| c.screen_rect.right > min_valid_right)
                    .filter(|c| {
                        ev.payload != KeyPayload::SpaceOrCommit || c.screen_rect.width() >= 4
                    })
                    .filter(|c| {
                        !single_expected_ch
                            .is_some_and(|ch| implausible_width(ch, c.screen_rect, curr_c))
                    })
                    .collect();

                // 光标已先右移但新字形尚未完成光栅化（或仅残留 1~2px 旧竖线被过滤）时，
                // 非最后一轮先等待一帧重绘，不提前推进 `prev_caret` 吞掉该字符。
                if cells.is_empty() && single_expected_ch.is_some() && !is_final_attempt {
                    return ProbeOutcome::Retry;
                }

                // 无论条带内是否有墨迹（如敲空格），始终推进 `prev_caret` 并清空组词锚点
                let next_anchor = if is_cjk_pinyin_typing {
                    existing_anchor.or(effective_prev_caret).or(Some(anchor_c))
                } else {
                    None
                };
                update_session_caret(session, fg_hwnd, Some(curr_c), curr_gui_caret, next_anchor);
                if !cells.is_empty() {
                    let dpi = query_dpi_scale_at_point(curr_c.x as i32, curr_c.y as i32);
                    let batch = cells
                        .into_iter()
                        .enumerate()
                        .map(|(i, cell)| {
                            let fallback_ch = if is_commit_mode {
                                None
                            } else {
                                fallback_chars.get(i).copied()
                            };
                            SpawnGlyphEvent {
                                screen_rect: cell.screen_rect,
                                dpi_scale: dpi,
                                bg_color: cell.bg_color,
                                use_bg_mask: cell.use_bg_mask,
                                captured_glyph: cell.glyph,
                                fallback_char: fallback_ch,
                                fallback_fg_color: rgb_u8_to_f32(cell.fg_color),
                                delay_ms: if is_commit_mode {
                                    0
                                } else {
                                    (i as u32) * cfg.stagger_ms
                                },
                            }
                        })
                        .collect();
                    return ProbeOutcome::Emit(OverlayCommand::SpawnBatch {
                        events: batch,
                        is_ime_commit: is_commit_mode,
                    });
                }
                return ProbeOutcome::DoneNoOp;
            }
        }
    }

    // 只有当前光标真实存在且缺少前帧时才允许单字补采。
    let is_cold_empty_ime_commit = prev_caret_opt.is_none()
        && curr_caret.is_some()
        && is_multi_commit
        && is_cjk_possible
        && !is_password;
    let is_char_payload =
        matches!(ev.payload, KeyPayload::Char(_)) || is_cold_empty_ime_commit;

    if !should_allow_strategy_c(
        is_final_attempt,
        is_char_payload,
        uia_text_unchanged_pending,
        effective_prev_caret,
        curr_caret,

    ) {
        if is_final_attempt && curr_caret.is_none() && !uia_text_unchanged_pending && is_char_payload {
            LOCATOR_NO_CARET_COUNT.fetch_add(1, Ordering::Relaxed);
            record_activity(target_proc.map(str::to_string), "目标软件未提供标准光标坐标");
            if debug_log::is_enabled() {
                debug_log::log_event(
                    "NOOP",
                    &format!(
                        "reason=no_caret_no_fallback proc={}",
                        target_proc.unwrap_or("unknown")
                    ),
                );
            }
        }
        return if is_final_attempt {
            ProbeOutcome::DoneNoOp
        } else {
            ProbeOutcome::Retry
        };
    }

    if let Some(pos) = curr_caret {
        if is_cold_empty_ime_commit {
            if let Some(c) = curr_caret {
                let max_w = c.line_height * (MAX_IME_COMMIT_GLYPHS as f32 + 0.5);
                let mut strip_left = (c.x - max_w).floor() as i32;
                if let Some(elem) = focused_elem.as_ref() {
                    // SAFETY: 在 MTA 线程只读查询控件屏幕边界矩形，估算冷启动空框起始左边界。
                    if let Ok(elem_rect) = unsafe { elem.CurrentBoundingRectangle() } {
                        let span = c.x - elem_rect.left as f32;
                        if (4.0..=360.0).contains(&span) {
                            strip_left = elem_rect.left.max(strip_left);
                        }
                    }
                }
                let strip_right = c.x.floor() as i32;
                if strip_right > strip_left + 1 {
                    let strip_rect = ScreenRect {
                        left: strip_left,
                        top: (c.y - 2.0).floor() as i32,
                        right: strip_right,
                        bottom: (c.y + c.line_height + 2.0).ceil() as i32,
                    };
                    let cells = capture_and_segment_strip(
                        strip_rect,
                        c.line_height,
                        MAX_IME_COMMIT_GLYPHS,
                        true,
                        cfg.enable_bg_mask,
                    );
                    update_session_caret(session, fg_hwnd, curr_caret, curr_gui_caret, None);
                    if !cells.is_empty() {
                        let dpi = query_dpi_scale_at_point(c.x as i32, c.y as i32);
                        let batch = cells
                            .into_iter()
                            .map(|cell| SpawnGlyphEvent {
                                screen_rect: cell.screen_rect,
                                dpi_scale: dpi,
                                bg_color: cell.bg_color,
                                use_bg_mask: cell.use_bg_mask,
                                captured_glyph: cell.glyph,
                                fallback_char: None,
                                fallback_fg_color: rgb_u8_to_f32(cell.fg_color),
                                delay_ms: 0,
                            })
                            .collect();
                        return ProbeOutcome::Emit(OverlayCommand::SpawnBatch {
                            events: batch,
                            is_ime_commit: true,
                        });
                    }
                    return ProbeOutcome::DoneNoOp;
                }
            }
        }

        let ch = fallback_chars.last().copied();
        if let Some(ch) = ch {
            if is_cjk_possible
                && !ev.is_vk_packet
                && ev.payload != KeyPayload::SpaceOrCommit
                && is_pinyin_char(ch)
                && !cfg.ime_show_pinyin
            {
                update_session_caret(
                    session,
                    fg_hwnd,
                    curr_caret,
                    curr_gui_caret,
                    existing_anchor.or(prev_caret_opt),
                );
                return ProbeOutcome::DoneNoOp;
            }

            update_session_caret(session, fg_hwnd, curr_caret, curr_gui_caret, None);
            let dpi = query_dpi_scale_at_point(pos.x as i32, pos.y as i32);
            let est_w = if ch.is_ascii() {
                (pos.line_height * 0.56).round().max(9.0) as i32
            } else {
                (pos.line_height * 0.96).round().max(12.0) as i32
            };
            let guess_right = pos.x.floor() as i32;
            let guess_rect = ScreenRect {
                left: guess_right - est_w,
                top: (pos.y - 1.0).floor() as i32,
                right: guess_right,
                bottom: (pos.y + pos.line_height + 1.0).ceil() as i32,
            };

            if curr_caret.is_some() {
                // 使用单字精准切分而非整块提取，确保遇到窄字母 (i/l/.) 时绝不吞入前一个字母
                let cells = capture_and_segment_strip(
                    guess_rect,
                    pos.line_height,
                    1,
                    !ch.is_ascii(),
                    cfg.enable_bg_mask,
                );
                if let Some(cell) = cells.into_iter().last().filter(|cell| !implausible_width(ch, cell.screen_rect, pos)) {
                    return ProbeOutcome::Emit(OverlayCommand::SpawnBatch {
                        events: vec![SpawnGlyphEvent {
                            screen_rect: cell.screen_rect,
                            dpi_scale: dpi,
                            bg_color: cell.bg_color,
                            use_bg_mask: cell.use_bg_mask,
                            captured_glyph: cell.glyph,
                            fallback_char: Some(ch),
                            fallback_fg_color: rgb_u8_to_f32(cell.fg_color),
                            delay_ms: 0,
                        }],
                        is_ime_commit: false,
                    });
                }
            }

        }
    }

    if is_final_attempt && curr_caret.is_none() && !uia_text_unchanged_pending {
        LOCATOR_NO_CARET_COUNT.fetch_add(1, Ordering::Relaxed);
        record_activity(target_proc.map(str::to_string), "目标软件未提供标准光标坐标");
        if debug_log::is_enabled() {
            debug_log::log_event(
                "NOOP",
                &format!(
                    "reason=no_caret_final proc={}",
                    target_proc.unwrap_or("unknown")
                ),
            );
        }
    }
    ProbeOutcome::DoneNoOp
}


fn update_session_caret(
    session: &mut Option<FocusSession>,
    fg_hwnd: HWND,
    caret: Option<CaretRect>,
    gui_caret: Option<CaretRect>,
    composition_anchor_caret: Option<CaretRect>,
) {
    if let Some(s) = session.as_mut() {
        if s.hwnd == fg_hwnd.0 as isize {
            s.prev_caret = caret;
            s.prev_gui_caret = gui_caret;
            s.composition_anchor_caret = composition_anchor_caret;
            s.preedit_visual_right = None;
            s.last_preedit_strip = None;
            s.updated_at = Instant::now();
            return;
        }
    }
    *session = Some(FocusSession {
        hwnd: fg_hwnd.0 as isize,
        prev_tail: Vec::new(),
        has_uia_text: false,
        prev_caret: caret,
        prev_gui_caret: gui_caret,
        composition_anchor_caret,
        preedit_visual_right: None,
        last_preedit_strip: None,
        updated_at: Instant::now(),
    });
}

/// 读取当前光标前最多 `max_chars` 个字符，返回 `(可选的零长度光标 range, 字符切片)`。
fn read_uia_caret_and_tail(
    uia: Option<&IUIAutomation>,
    elem: &IUIAutomationElement,
    max_chars: usize,
) -> Option<(Option<IUIAutomationTextRange>, Vec<char>)> {
    if let Some(caret_range) = obtain_uia_caret_range(uia, elem) {
        let resolved = resolve_tail_from_steps(&[max_chars as i32, 16, 4], |step| {
            // SAFETY: 克隆零长度范围并将其起点向前回退 `step` 字符。
            let Ok(cloned) = (unsafe { caret_range.Clone() }) else {
                return TailStepProbe::Failed;
            };
            // SAFETY: 移动起点向前回退；区分 COM 错误、确实在文档开头 (`moved == 0`) 与已移动。
            let Ok(moved) = (unsafe {
                cloned.MoveEndpointByUnit(
                    TextPatternRangeEndpoint_Start,
                    TextUnit_Character,
                    -step,
                )
            }) else {
                return TailStepProbe::Failed;
            };
            if moved == 0 {
                return TailStepProbe::AtStart;
            }
            // SAFETY: 读取最多 `max_chars * 2` UTF-16 长度的文本；返回 `BSTR` 离开作用域自动释放。
            if let Ok(bstr) = unsafe { cloned.GetText((max_chars * 2) as i32) } {
                let text = bstr.to_string();
                if !text.is_empty() {
                    return TailStepProbe::Text(text.chars().collect());
                }
            }
            TailStepProbe::MovedNoText
        });
        // 仅当确认位于空输入框开头 (`AtStart` 且从未移动到前文) 时建立空基线；
        // COM 临时失败或 `GetText` 失败返回 None，避免将非空输入框误当成空框。
        return resolved.map(|chars| (Some(caret_range), chars));
    }

    // 针对仅支持 ValuePattern 而不暴露 TextPattern2 的单行 Web/Omnibox 输入框
    read_uia_value_tail(elem, max_chars).map(|chars| (None, chars))
}

#[derive(Debug, PartialEq, Eq)]
enum TailStepProbe {
    AtStart,
    Text(Vec<char>),
    MovedNoText,
    Failed,
}

fn resolve_tail_from_steps<F>(steps: &[i32], mut probe: F) -> Option<Vec<char>>
where
    F: FnMut(i32) -> TailStepProbe,
{
    let mut at_start = false;
    let mut moved_before_caret = false;
    for &step in steps {
        match probe(step) {
            TailStepProbe::Text(chars) => return Some(chars),
            TailStepProbe::AtStart => at_start = true,
            TailStepProbe::MovedNoText => moved_before_caret = true,
            TailStepProbe::Failed => {}
        }
    }
    (at_start && !moved_before_caret).then_some(Vec::new())
}

fn read_uia_value_tail(elem: &IUIAutomationElement, max_chars: usize) -> Option<Vec<char>> {
    // SAFETY: 在 MTA 线程只读查询 `ValuePattern`，绝不用于密码框（调用前已排除密码框）。
    let vp = unsafe { elem.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }.ok()?;
    // SAFETY: 读取 `CurrentValue` 字符串，`BSTR` 自动释放。
    let bstr = unsafe { vp.CurrentValue() }.ok()?;
    let text = bstr.to_string();
    // 地址栏会在首键后选中自动补全的后缀。只有选区与值的尾部完全一致时，
    // 才从基线移除后缀；不能把整条建议当成本次输入。
    let selected = (|| unsafe {
        let tp = elem.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId).ok()?;
        let ranges = tp.GetSelection().ok()?;
        if ranges.Length().ok()? != 1 { return None; }
        let range = ranges.GetElement(0).ok()?;
        if is_insertion_point(&range) { return None; }
        let end = tp.DocumentRange().ok()?;
        if range.CompareEndpoints(TextPatternRangeEndpoint_End, &end, TextPatternRangeEndpoint_End).ok()? != 0 {
            return None;
        }
        Some(range.GetText(256).ok()?.to_string())
    })();
    let text = selected.as_deref().and_then(|suffix| text.strip_suffix(suffix)).unwrap_or(&text);
    let total = text.chars().count();
    let skip = total.saturating_sub(max_chars);
    Some(text.chars().skip(skip).collect())
}

// 仅拒绝在正常字号下不可能只有光标宽度的字符（含汉字、数字和宽拉丁字母），保留 i、j、l 和窄标点。
fn valid_preedit_width(chars: &[char], rect: ScreenRect, caret: CaretRect) -> bool {
    !matches!(chars, [ch] if implausible_width(*ch, rect, caret))
}

fn implausible_width(ch: char, rect: ScreenRect, caret: CaretRect) -> bool {
    if caret.line_height < 20.0 || rect.width() > 2 {
        return false;
    }
    !ch.is_ascii()
        || ch.is_ascii_digit()
        || matches!(ch.to_ascii_lowercase(), 'a'..='h' | 'k' | 'm'..='z')
}

// 非 UIA 编辑器（如 WinForms RichTextBox）按空格提交拼音时，若光标已左移缩窄说明上屏已落盘，
// 可立即使用组词起点；若光标仍停在原拼音末尾，首轮需先等待重绘完成，仅在最终轮才按等宽提交放行。
fn should_accept_inline_commit_anchor(prev_x: f32, curr_x: f32, is_final_attempt: bool) -> bool {
    curr_x < prev_x - 1.5 || is_final_attempt
}

fn contiguous_hanzi_count(inserted: &[(usize, char)]) -> Option<usize> {
    ((2..=MAX_IME_COMMIT_GLYPHS).contains(&inserted.len())
        && inserted.iter().all(|&(_, ch)| matches!(ch, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'))
        && inserted.windows(2).all(|pair| pair[1].0 == pair[0].0 + 1))
    .then_some(inserted.len())
}

// 编辑器自定义行距可能远大于全角字宽。只在 UIA 确认连续汉字、且同一行的
// 实测位移与字数相符时缩小切分尺度。保留原采样框，避免截去上下笔画。
fn commit_segmentation_height(height: f32, dx: f32, count: Option<usize>) -> f32 {
    let Some(n @ 2..) = count else { return height };
    let advance = dx / n as f32;
    if (height * 0.55..height * 0.8).contains(&advance) {
        advance
    } else {
        height
    }
}

fn stale_insertion_rect(rect: ScreenRect, caret: CaretRect) -> bool {
    rect.width() <= 2 && (caret.x - rect.right as f32).abs() > 3.0
}

// Chromium Views 地址栏在 150% DPI 下偶尔返回整体右偏的单字符 UIA 边界框：
// 1) 光标穿过字符框内部且未裁剪前右边界显著超出真实光标；
// 2) 单字且光标已前移时，整个字符框仍落在光标右侧（如地址栏窄字母 i/l 右偏）；
// 3) 按光标裁剪后宽字符仅剩 3~6px 残片（按受限于真实字高的参考行高计算，避免高 line-height 误拒）。
// 注意：高速连击或 Chromium MSAA 光标滞后 1 帧时，新字符可能整体位于旧光标右侧且未被光标切开，
// 此时 UIA 字符框是准确的新字，绝不能误拒回退至滞后光标导致丢字！
fn shifted_uia_char_rect(
    ch: char,
    raw_rect: ScreenRect,
    clamped_rect: ScreenRect,
    caret: CaretRect,
    clamped_by_caret: bool,
    single_char_caret_advanced: bool,
) -> bool {
    let same_line = (raw_rect.top as f32 - caret.y).abs() <= caret.line_height.max(12.0) * 0.75;
    if !same_line {
        return false;
    }
    let caret_bisects_rect = clamped_by_caret
        || (raw_rect.left as f32 + 1.0 < caret.x && raw_rect.right as f32 > caret.x + 2.5);
    if caret_bisects_rect && raw_rect.right as f32 > caret.x + 2.5 {
        return true;
    }
    if single_char_caret_advanced
        && raw_rect.right as f32 > caret.x + 2.5
        && raw_rect.left as f32 >= caret.x - 2.0
    {
        return true;
    }
    let ref_h = caret
        .line_height
        .min((raw_rect.height().max(1) as f32) * 1.3);
    if ref_h < 20.0 {
        return false;
    }
    let is_wide_char = !ch.is_ascii()
        || ch.is_ascii_digit()
        || matches!(
            ch.to_ascii_lowercase(),
            'a'..='e' | 'g' | 'h' | 'k' | 'm'..='q' | 's' | 'u'..='z'
        );
    let min_plausible_w = (ref_h * 0.21).floor().max(2.0) as i32;
    is_wide_char && clamped_rect.width() <= min_plausible_w
}

// RichEdit 首行的 UIA 范围可能包括上内边距。仅在底边对齐且高度明显异常时裁剪。
fn trim_line_padding(mut rect: ScreenRect, caret: CaretRect) -> ScreenRect {
    if rect.height() as f32 > caret.line_height * 1.4
        && (rect.bottom as f32 - caret.y - caret.line_height).abs() <= 2.0
    {
        rect.top = caret.y.floor() as i32;
    }
    rect
}

/// 利用 `caret_range` 向前回溯逐个获取新增字符的屏幕边界矩形并提取原生像素纹理，
/// 同时返回是否因命中二维几何屏障而拦截了滞后旧字符矩形，以及本次新增字符是否跨越多行。
#[allow(clippy::too_many_arguments)]
fn build_uia_diff_batch(
    caret_range: &IUIAutomationTextRange,
    curr_tail: &[char],
    non_ws_inserted: &[(usize, char)],
    barrier_caret: Option<CaretRect>,
    curr_caret: Option<CaretRect>,
    is_ime_commit: bool,
    single_char_caret_advanced: bool,
    cfg: &Config,
) -> (Vec<SpawnGlyphEvent>, bool, bool, bool) {
    let tail_len = curr_tail.len();
    let mut results = Vec::with_capacity(non_ws_inserted.len());
    let mut had_blocked_stale_rects = false;

    // 先按距离末尾从近到远顺序测量，避免重复从起点线性扫描
    let mut ordered = non_ws_inserted.to_vec();
    ordered.sort_by_key(|a| std::cmp::Reverse(a.0));

    // SAFETY: 克隆两份边界游标，分别追踪字符右端点与左端点，一次从右到左扫描完所有新增字符。
    let Ok(cursor) = (unsafe { caret_range.Clone() }) else {
        return (results, false, false, false);
    };

    let mut current_offset_from_end = 0usize;
    let mut measured: Vec<(usize, char, ScreenRect, f32)> = Vec::with_capacity(ordered.len());

    for (idx, ch) in ordered {
        let steps_back = tail_len.saturating_sub(idx);
        let delta = steps_back as i32 - current_offset_from_end as i32;
        if delta < 0 {
            continue;
        }
        // 将右端停在上一个字符之前，再向左走 `delta` 个字符定位当前字符左端
        if delta > 1 {
            // 先把 End 和 Start 都移到前 `delta - 1` 处
            let jump = delta - 1;
            // SAFETY: 移动端点定位到目标字符右侧。
            let _ = unsafe {
                cursor.MoveEndpointByUnit(TextPatternRangeEndpoint_Start, TextUnit_Character, -jump)
            };
            // SAFETY: 同步折叠 End 到 Start 位置。
            let _ = unsafe {
                cursor.MoveEndpointByUnit(TextPatternRangeEndpoint_End, TextUnit_Character, -jump)
            };
        }

        // 将 Start 向左再挪 1 字符包裹住当前目标字符 `[idx .. idx + 1]`
        // SAFETY: 扩展 1 字符范围用于读取单个字符精确矩形。
        let moved = unsafe {
            cursor.MoveEndpointByUnit(TextPatternRangeEndpoint_Start, TextUnit_Character, -1)
        }
        .unwrap_or(0);

        if moved != 0 {
            // 校验 1 字符范围文本确实匹配目标字符 `ch`，避免因 TSF/CRLF 计数偏移错抓邻字
            // SAFETY: 读取长度不超过 4 UTF-16 单元的当前单字符切片，`BSTR` 自动释放。
            let char_matches = unsafe { cursor.GetText(4) }
                .ok()
                .and_then(|b| b.to_string().chars().next())
                .map(|actual| actual == ch)
                .unwrap_or(false);
            if char_matches {
                if let Some(mut rect) = query_text_range_screen_rect(&cursor, false) {
                    if let Some(c) = curr_caret {
                        rect = trim_line_padding(rect, c);
                        if steps_back == 1 && (stale_insertion_rect(rect, c) || implausible_width(ch, rect, c)) {
                            // Chromium 偶尔把行首插入点作为字符框。交给真实光标位移路径。
                            return (Vec::new(), false, false, true);
                        }
                    }
                    let dpi = query_dpi_scale_at_point(rect.left, rect.top);
                    // 最靠近闪烁光标的字符：右边界直接止步于光标左边缘 `c.x.floor()`，绝不额外多扣 2px 切掉窄字母 `j`/`l`
                    if steps_back == 1 {
                        let raw_rect = rect;
                        let mut clamped_by_caret = false;
                        if let Some(c) = curr_caret {
                            let same_line =
                                (rect.top as f32 - c.y).abs() <= c.line_height.max(12.0) * 0.75;
                            if same_line
                                && c.x >= rect.left as f32 + 2.0
                                && c.x <= rect.right as f32 + 2.0
                            {
                                rect.right = rect.right.min(c.x.floor() as i32);
                                clamped_by_caret = true;
                            }
                            if shifted_uia_char_rect(
                                ch,
                                raw_rect,
                                rect,
                                c,
                                clamped_by_caret,
                                single_char_caret_advanced,
                            ) {
                                return (Vec::new(), false, false, true);
                            }
                        }
                        if !clamped_by_caret && rect.width() > 6 {
                            rect.right -= 1;
                        }
                    }
                    if rect.right <= rect.left
                        || barrier_caret
                            .is_some_and(|barrier| is_rect_before_barrier(rect, barrier))
                    {
                        had_blocked_stale_rects = true;
                    } else {
                        measured.push((idx, ch, rect, dpi));
                    }
                }
            }
            // 将 End 精确收拢到当前 Start，兼容各类 UIA 提供者继续往左扫描。
            // SAFETY: 只修改用于逐字测量的副本，不改变编辑器选区。
            if unsafe { cursor.MoveEndpointByRange(TextPatternRangeEndpoint_End, &cursor, TextPatternRangeEndpoint_Start) }.is_err() {
                break;
            }
        }

        current_offset_from_end = steps_back;
    }

    // 检查是否跨越多行（自动折行或回车整段提交）：绝不跨行拉出大遮罩或抖动上一行
    if measured.len() > 1 {
        let min_top = measured.iter().map(|m| m.2.top).min().unwrap_or(0);
        let max_top = measured.iter().map(|m| m.2.top).max().unwrap_or(0);
        let avg_h = measured.iter().map(|m| m.2.height() as f32).sum::<f32>()
            / measured.len() as f32;
        if (max_top - min_top) as f32 > avg_h.max(12.0) * 0.45 {
            return (Vec::new(), false, true, false);
        }
    }

    // 恢复从左到右顺序：中文整词提交所有字 delay_ms = 0 同步一起浮一次；常规连续输入保持 stagger_ms
    measured.sort_by_key(|item| item.0);
    for (i, (_, ch, rect, dpi)) in measured.into_iter().enumerate() {
        let delay_ms = if is_ime_commit {
            0
        } else {
            (i as u32) * cfg.stagger_ms
        };
        if let Some(cell) = capture_single_char_cell(rect, cfg.enable_bg_mask) {
            results.push(SpawnGlyphEvent {
                screen_rect: cell.screen_rect,
                dpi_scale: dpi,
                bg_color: cell.bg_color,
                use_bg_mask: cell.use_bg_mask,
                captured_glyph: cell.glyph,
                fallback_char: Some(ch),
                fallback_fg_color: rgb_u8_to_f32(cell.fg_color),
                delay_ms,
            });
        } else {
            // 若抓屏遇到不可读或特殊透明窗，降级为干净的 DirectWrite 字符上浮（无遮罩防黑块）
            results.push(SpawnGlyphEvent {
                screen_rect: rect,
                dpi_scale: dpi,
                bg_color: (0, 0, 0),
                use_bg_mask: false,
                captured_glyph: None,
                fallback_char: Some(ch),
                fallback_fg_color: cfg.parse_primary_color(),
                delay_ms,
            });
        }
    }

    (results, had_blocked_stale_rects, false, false)
}

fn query_text_range_screen_rect(range: &IUIAutomationTextRange, composition: bool) -> Option<ScreenRect> {
    // SAFETY: `GetBoundingRectangles` 分配的 `SAFEARRAY` 立即托管给 `OwnedSafeArray`。
    let raw_sa = unsafe { range.GetBoundingRectangles() }.ok()?;
    let sa = OwnedSafeArray::from_raw(raw_sa);
    let coords = sa.read_f64_vec().ok()?;
    if coords.len() < 4 {
        return None;
    }

    let mut last_valid: Option<ScreenRect> = None;
    for chunk in coords.as_chunks::<4>().0 {
        let left = chunk[0];
        let top = chunk[1];
        let width = chunk[2];
        let height = chunk[3];
        if !left.is_finite()
            || !top.is_finite()
            || !width.is_finite()
            || !height.is_finite()
            || width <= 0.5
            || height <= 2.0
            || height > 240.0
            || (!composition && width > height * 2.2)
        {
            continue;
        }
        if left.abs() < 0.5 && top.abs() < 0.5 {
            continue;
        }
        last_valid = Some(ScreenRect {
            left: left.round() as i32,
            top: top.floor() as i32,
            right: (left + width).ceil() as i32,
            bottom: (top + height).ceil() as i32,
        });
    }
    last_valid
}

fn locate_caret_rect(
    uia: Option<&IUIAutomation>,
    focused_elem: Option<&IUIAutomationElement>,
    fg_hwnd: HWND,
    gui_info: Option<&GUITHREADINFO>,
) -> (Option<CaretRect>, Option<CaretRect>) {
    let bounds = focused_elem.and_then(element_bounds)
        .or_else(|| gui_info.and_then(native_bounds));
    let Some(bounds) = bounds else { return (None, None) };
    let mut logged_occlusion = false;
    let mut valid = |c: &CaretRect| {
        if !caret_in_editor(*c, bounds) {
            return false;
        }
        match check_point_visibility(fg_hwnd, c.x as i32, (c.y + c.line_height / 2.0) as i32) {
            PointVisibility::Visible => true,
            PointVisibility::Occluded(blocker) => {
                if !logged_occlusion {
                    log_occlusion_if_enabled(blocker);
                    logged_occlusion = true;
                }
                false
            }
            PointVisibility::Invalid => false,
        }
    };
    let native = gui_info
        .filter(|g| g.hwndCaret == g.hwndFocus)
        .and_then(win32_screen_caret)
        .filter(|(c, _)| valid(c));
    // 焦点控件自身拥有有效的 Win32 原生光标时直接返回，省去跨进程 MSAA 往返并消除 primary!=gui 漂移。
    if let Some((caret, _)) = native {
        return (Some(caret), Some(caret));
    }
    let gui_caret = None;
    // 1. 优先 MSAA `OBJID_CARET`（Edge / Chrome / Electron 网页输入框与 Omnibox 极速精确命中）
    if let Some(rect) = try_msaa_objid_caret(fg_hwnd, gui_info).filter(|c| valid(c)) {
        return (Some(rect), gui_caret);
    }
    // 2. 次选 UIA TextPattern2::GetCaretRange / TextPattern::GetSelection
    if let Some(elem) = focused_elem {
        if let Some(rect) = try_uia_caret_only(uia, elem).filter(|c| valid(c)) {
            return (Some(rect), gui_caret);
        }
    }
    (gui_caret, gui_caret)
}

fn is_playground_focused(fg_tid: u32) -> bool {
    let playground_raw = PLAYGROUND_EDIT_HWND.load(Ordering::Acquire);
    if playground_raw == 0 {
        return false;
    }
    let mut gi = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: 读取当前/前台线程 GUI 焦点控件句柄，用于判断是否正在使用内置试打体验框。
    if unsafe { GetGUIThreadInfo(fg_tid, &mut gi) }.is_ok() {
        gi.hwndFocus.0 as isize == playground_raw
    } else {
        false
    }
}

fn inspect_window_block(
    fg_hwnd: HWND,
    fg_tid: u32,
    self_pid: u32,
    cfg: &Config,
    cache: &mut Option<ProcessCheckCache>,
) -> WindowBlockStatus {
    let mut pid: u32 = 0;
    // SAFETY: 查询窗口所属 PID；若为自进程窗口则绕过缓存即时核对试打体验框焦点，
    // 防止在设置滑块与试打框之间切换时误判。
    unsafe {
        GetWindowThreadProcessId(fg_hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return WindowBlockStatus::SelfIgnored;
    }
    if pid == self_pid {
        if is_playground_focused(fg_tid) {
            return WindowBlockStatus::Allowed {
                target_proc: Some("letter_dance.exe (内置试打框)".to_string()),
            };
        }
        return WindowBlockStatus::SelfIgnored;
    }

    let hwnd_key = fg_hwnd.0 as isize;
    if let Some(c) = cache.as_ref() {
        if c.hwnd == hwnd_key && c.checked_at.elapsed() < Duration::from_millis(400) {
            return match c.block_kind {
                None => WindowBlockStatus::Allowed {
                    target_proc: c.exe_name.clone(),
                },
                Some(BlockKind::Blacklist) => WindowBlockStatus::BlockedBlacklist {
                    target_proc: c.exe_name.clone(),
                },
                Some(BlockKind::Fullscreen) => WindowBlockStatus::BlockedFullscreen {
                    target_proc: c.exe_name.clone(),
                },
            };
        }
    }

    let exe_name = query_process_name_lower(pid);
    let block_kind = if exe_name
        .as_deref()
        .is_some_and(|exe| cfg.is_process_blacklisted(exe))
    {
        Some(BlockKind::Blacklist)
    } else if cfg.auto_disable_fullscreen && is_window_fullscreen(fg_hwnd) {
        Some(BlockKind::Fullscreen)
    } else {
        None
    };

    *cache = Some(ProcessCheckCache {
        hwnd: hwnd_key,
        checked_at: Instant::now(),
        block_kind,
        exe_name: exe_name.clone(),
    });

    match block_kind {
        None => WindowBlockStatus::Allowed {
            target_proc: exe_name,
        },
        Some(BlockKind::Blacklist) => WindowBlockStatus::BlockedBlacklist {
            target_proc: exe_name,
        },
        Some(BlockKind::Fullscreen) => WindowBlockStatus::BlockedFullscreen {
            target_proc: exe_name,
        },
    }
}

fn query_process_name_lower(pid: u32) -> Option<String> {
    // SAFETY: 以最低查询权限打开进程句柄并立即交由 `OwnedHandle` 托管关闭。
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let owned = OwnedHandle(handle);
    if !owned.is_valid() {
        return None;
    }

    let mut buf = [0u16; 512];
    let mut size = buf.len() as u32;
    // SAFETY: `owned.0` 有效，`buf` 长度足够容纳完整进程路径。
    unsafe {
        QueryFullProcessImageNameW(
            owned.0,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
        .ok()?;
    }

    let full_path = String::from_utf16_lossy(&buf[..size as usize]);
    let exe = full_path.rsplit('\\').next().unwrap_or(&full_path);
    Some(exe.to_ascii_lowercase())
}

fn is_window_fullscreen(hwnd: HWND) -> bool {
    let mut cls_buf = [0u16; 64];
    // SAFETY: 排除桌面与任务栏窗口类。
    let cls_len = unsafe { GetClassNameW(hwnd, &mut cls_buf) };
    if cls_len > 0 {
        let cls = String::from_utf16_lossy(&cls_buf[..cls_len as usize]);
        if matches!(cls.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd") {
            return false;
        }
    }

    // 带有完整标准标题栏（`WS_CAPTION == WS_BORDER | WS_DLGFRAME`）或通过系统最大化 (`IsZoomed`)
    // 放大到工作区的桌面应用（含 Edge / Chrome / VS Code / 无边框最大化应用）绝不误判为全屏游戏。
    // SAFETY: 读取窗口样式与最大化标志属于无副作用的只读查询。
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    if (style & WS_CAPTION.0) == WS_CAPTION.0 {
        return false;
    }
    // SAFETY: 检查常规最大化状态。
    if unsafe { IsZoomed(hwnd) }.as_bool() {
        return false;
    }

    let mut win_rect = RECT::default();
    // SAFETY: 读取窗口屏幕坐标矩形。
    if unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_err() {
        return false;
    }
    // SAFETY: 获取窗口所在显示器。
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `cbSize` 已初始化。
    if !unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
        return false;
    }
    let mon = mi.rcMonitor;
    win_rect.left <= mon.left
        && win_rect.top <= mon.top
        && win_rect.right >= mon.right
        && win_rect.bottom >= mon.bottom
}

fn native_edit_class(hwnd: HWND) -> bool {
    let mut buf = [0; 96];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    let class = String::from_utf16_lossy(&buf[..n as usize]).to_ascii_lowercase();
    class == "edit" || class.starts_with("windowsforms10.edit.")
        || class.starts_with("windowsforms10.richedit")
}

fn is_win32_edit_class(hwnd: HWND) -> bool {
    let mut cls_buf = [0u16; 64];
    // SAFETY: 查询控件窗口类名以确认 `0x0020` 样式位是否为 `ES_PASSWORD`。
    let len = unsafe { GetClassNameW(hwnd, &mut cls_buf) };
    if len <= 0 {
        return false;
    }
    let lower = String::from_utf16_lossy(&cls_buf[..len as usize]).to_ascii_lowercase();
    lower == "edit" || lower.contains("richedit") || lower.contains(".edit.") || lower == "tedit"
}

fn check_is_password_field(
    focused_elem: Option<&IUIAutomationElement>,
    fg_hwnd: HWND,
    gui_info: Option<&GUITHREADINFO>,
) -> bool {
    if let Some(elem) = focused_elem {
        // SAFETY: 在 MTA 线程只读查询 `CurrentIsPassword`。
        if let Ok(is_pwd) = unsafe { elem.CurrentIsPassword() } {
            if is_pwd.as_bool() {
                return true;
            }
        }
    }

    let mut check_hwnds = [fg_hwnd, HWND::default()];
    if let Some(gi) = gui_info {
        check_hwnds[1] = gi.hwndFocus;
    }
    for hwnd in check_hwnds {
        if !hwnd.0.is_null() && is_win32_edit_class(hwnd) {
            // SAFETY: 已确认属于 Edit/RichEdit 类后再检查 `ES_PASSWORD` (`0x0020`)，避免与 `CBS_OWNERDRAWVARIABLE` 等撞位。
            let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) };
            if (style & ES_PASSWORD_STYLE) != 0 {
                return true;
            }
            if native_edit_class(hwnd) {
                let password_char = || query_window_message(
                    hwnd, windows::Win32::UI::Controls::EM_GETPASSWORDCHAR, WPARAM(0),
                );
                // 控件正在处理 IME 时可能超时，重查后仍无法确认则继续保护。
                if password_char().or_else(password_char) != Some(0) {
                    return true;
                }
            }
        }
    }
    false
}

fn query_dpi_scale_at_point(x: i32, y: i32) -> f32 {
    // SAFETY: 查询物理坐标所在显示器句柄。
    let hmon = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    let mut dpi_x: u32 = 96;
    let mut dpi_y: u32 = 96;
    // SAFETY: 查询对应显示器的 Per-Monitor 有效 DPI。
    if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok()
        && dpi_x >= 72
    {
        return (dpi_x as f32 / 96.0).clamp(0.75, 4.0);
    }
    1.0
}

#[inline]
fn rgb_u8_to_f32(c: (u8, u8, u8)) -> (f32, f32, f32) {
    (c.0 as f32 / 255.0, c.1 as f32 / 255.0, c.2 as f32 / 255.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tall_editor_line_preserves_both_committed_hanzi() {
        // 报告中的行高和光标范围，字形为 Windows Microsoft YaHei 17px “你好”的二值投影。
        let rows = [
            b"........##..##.........##.................",
            b".......###.###.........##...##########....",
            b".......##..##..........##.........###.....",
            b".......##..#################.....###......",
            b"......##..##.......##.##..##....###.......",
            b"......##.###..##..##..##..##....##........",
            b".....###.##...##..##..##..##....##........",
            b".....###......##......##.#############....",
            b"....####...##.##.##...##.##.....##........",
            b"....####..###.##.###..##.##.....##........",
            b"......##..##..##..##...####.....##........",
            b"......##.###..##..###...###.....##........",
            b"......##.##...##...##..#####....##........",
            b"......##......##......###.##....##........",
            b"......##......##.....###........##........",
            b"......##...#####.....##......####.........",
        ];
        let mut img = RawBgraImage { width: 47, height: 41, data: vec![30; 47 * 41 * 4] };
        for (y, row) in rows.iter().enumerate() {
            for (x, &pixel) in row.iter().enumerate() {
                if pixel == b'#' {
                    let i = ((y + 12) * 47 + x + 2) * 4;
                    img.data[i..i + 4].fill(255);
                }
            }
        }
        let grab = ScreenRect { left: 288, top: 375, right: 335, bottom: 416 };
        let inner = ScreenRect { left: 3, top: 3, right: 44, bottom: 38 };
        let count = contiguous_hanzi_count(&[(0, '你'), (1, '好')]);
        let height = commit_segmentation_height(31.0, 332.0 - 291.0, count);
        let cells = crate::capture::segment_strip_from_buffer(
            &img, grab, inner, height, MAX_IME_COMMIT_GLYPHS, true, true,
        );
        assert_eq!(cells.len(), 2);
        assert!(cells[0].screen_rect.right <= cells[1].screen_rect.left);
    }

    #[test]
    fn uncertain_or_mixed_commit_keeps_original_scale() {
        assert_eq!(contiguous_hanzi_count(&[(0, '好')]), None);
        assert_eq!(contiguous_hanzi_count(&[(0, '你'), (2, '好')]), None);
        assert_eq!(contiguous_hanzi_count(&[(0, '你'), (1, 'a')]), None);
        assert_eq!(commit_segmentation_height(31.0, 41.0, None), 31.0);
        assert_eq!(commit_segmentation_height(31.0, 12.0, Some(2)), 31.0);
        assert_eq!(commit_segmentation_height(31.0, 60.0, Some(2)), 31.0);
    }

    #[test]
    fn external_clear_and_retype_same_prefix_is_not_swallowed() {
        let prev: Vec<char> = "abcdefg".chars().collect();
        let prev_c = CaretRect { x: 286.0, y: 215.0, line_height: 32.0 };
        let curr_c = CaretRect { x: 196.0, y: 215.0, line_height: 32.0 };
        let start_c = CaretRect { x: 180.0, y: 215.0, line_height: 32.0 };

        // 1. 网页点击发送/脚本清空后重打相同首字母 'a'（光标回退）
        assert_eq!(
            detect_rewound_prefix_insertion(
                &prev,
                &['a'],
                &['a'],
                Some(curr_c),
                Some(prev_c),
                false,
                true,
            ),
            Some((vec![0], true))
        );

        // 2. ChatGPT/ProseMirror 退格后 UIA 文本滞留 "abcdefg" 但光标已回到 180 -> 196（光标前移）
        assert_eq!(
            detect_rewound_prefix_insertion(
                &prev,
                &['a'],
                &['a'],
                Some(curr_c),
                Some(start_c),
                true,
                true,
            ),
            Some((vec![0], false))
        );

        // 3. 高速连击期间前两键已同时落盘 ("ab") 而 fallback 仅含首键 ['a'] 也必须识别
        assert_eq!(
            detect_rewound_prefix_insertion(
                &prev,
                &['a', 'b'],
                &['a'],
                Some(curr_c),
                Some(prev_c),
                false,
                true,
            ),
            Some((vec![0, 1], true))
        );

        // 4. 鼠标点回已有长文本词中（如 "hello world" 点在 "hell" 后）敲 'o' -> 仅动画末尾新 'o'，绝不重放旧字
        let long_prev: Vec<char> = "hello world".chars().collect();
        let mid_curr: Vec<char> = "hello".chars().collect();
        assert_eq!(
            detect_rewound_prefix_insertion(
                &long_prev,
                &mid_curr,
                &['o'],
                Some(curr_c),
                Some(prev_c),
                false,
                true,
            ),
            Some((vec![4], true))
        );
        // 鼠标点回 "cacdefg" 的 "ca" 后敲 'c' -> 仅动画索引 2，绝不重放 "ca"
        let cac_prev: Vec<char> = "cacdefg".chars().collect();
        let cac_curr: Vec<char> = "cac".chars().collect();
        assert_eq!(
            detect_rewound_prefix_insertion(
                &cac_prev,
                &cac_curr,
                &['c'],
                Some(curr_c),
                Some(prev_c),
                false,
                true,
            ),
            Some((vec![2], true))
        );

        // 5. 光标未移动时绝不误触发（防普通编辑区误重放）
        assert_eq!(
            detect_rewound_prefix_insertion(
                &prev,
                &['a'],
                &['a'],
                Some(prev_c),
                Some(prev_c),
                false,
                true,
            ),
            None
        );
        // 6. 非 Char 按键（如 Cancel / SpaceOrCommit）绝不触发
        assert_eq!(
            detect_rewound_prefix_insertion(
                &prev,
                &['a'],
                &['a'],
                Some(curr_c),
                Some(prev_c),
                false,
                false,
            ),
            None
        );
        // 7. 键入字符与当前文本不吻合时绝不误触发
        let long_curr: Vec<char> = "abcd".chars().collect();
        assert_eq!(
            detect_rewound_prefix_insertion(
                &prev,
                &long_curr,
                &['a'],
                Some(curr_c),
                Some(prev_c),
                false,
                true,
            ),
            None
        );
    }

    #[test]
    fn preedit_rejects_truncated_o_but_keeps_narrow_i() {
        let caret = CaretRect { x: 151.0, y: 198.0, line_height: 36.0 };
        let strip = ScreenRect { left: 215, right: 217, top: 196, bottom: 236 };
        assert!(!valid_preedit_width(&['o'], strip, caret));
        assert!(valid_preedit_width(&['i'], strip, caret));
        assert!(valid_preedit_width(&['o'], ScreenRect { right: 233, ..strip }, caret));
    }

    #[test]
    fn reported_first_line_padding_and_chromium_ranges() {
        let c = CaretRect { x: 655.0, y: 372.0, line_height: 29.0 };
        let r = ScreenRect { left: 640, right: 655, top: 349, bottom: 401 };
        assert_eq!(trim_line_padding(r, c).height(), 29);
        assert_eq!(trim_line_padding(r, CaretRect {y: 400.0, ..c}), r);
        let addr = ScreenRect { left: 383, right: 385, top: 302, bottom: 326 };
        assert!(stale_insertion_rect(addr, CaretRect { x: 395.0, ..c }));
        assert!(!stale_insertion_rect(addr, CaretRect { x: 385.0, ..c }));
        assert!(implausible_width('a', addr, c));
        assert!(implausible_width('s', addr, c));
        assert!(implausible_width('z', addr, c));
        assert!(implausible_width('5', addr, c));
        assert!(implausible_width('你', addr, c));
        assert!(!implausible_width('i', addr, c));
        assert!(!implausible_width('l', addr, c));
        assert!(!implausible_width('.', addr, c));

        // Win11 150% DPI Edge 地址栏右偏 UIA 残片（如 b=6px, c=3px, 窄字母 i 右偏）应被拒绝并回退至策略 B
        let addr_caret = CaretRect { x: 224.0, y: 75.0, line_height: 30.0 };
        let shifted_raw = ScreenRect { left: 221, right: 230, top: 78, bottom: 102 };
        let shifted_clamped = ScreenRect { left: 221, right: 224, top: 78, bottom: 102 };
        assert!(shifted_uia_char_rect('c', shifted_raw, shifted_clamped, addr_caret, true, true));
        assert!(shifted_uia_char_rect('c', shifted_clamped, shifted_clamped, addr_caret, true, true));
        assert!(shifted_uia_char_rect(
            'b',
            ScreenRect { left: 209, right: 215, top: 78, bottom: 102 },
            ScreenRect { left: 209, right: 215, top: 78, bottom: 102 },
            CaretRect { x: 215.0, y: 75.0, line_height: 30.0 },
            true,
            true,
        ));
        // 地址栏单字且光标已前移时，右偏到光标外侧的窄字母 'i' 同样回退策略 B
        assert!(shifted_uia_char_rect(
            'i',
            ScreenRect { left: 208, right: 212, top: 78, bottom: 102 },
            ScreenRect { left: 208, right: 212, top: 78, bottom: 102 },
            CaretRect { x: 207.0, y: 75.0, line_height: 30.0 },
            false,
            true,
        ));
        // 30ms 高速连击（多字批次或 MSAA 光标滞后 1 帧）：新字整体位于旧光标右侧，绝不能误拒导致丢字
        assert!(!shifted_uia_char_rect(
            'f',
            ScreenRect { left: 159, right: 168, top: 237, bottom: 275 },
            ScreenRect { left: 159, right: 168, top: 237, bottom: 275 },
            CaretRect { x: 159.0, y: 237.0, line_height: 38.0 },
            false,
            false,
        ));
        // 中文整词提交时 MSAA 光标滞后 1 帧：'好' 位于旧光标右侧，绝不能误拒
        assert!(!shifted_uia_char_rect(
            '好',
            ScreenRect { left: 105, right: 138, top: 237, bottom: 275 },
            ScreenRect { left: 105, right: 138, top: 237, bottom: 275 },
            CaretRect { x: 105.0, y: 237.0, line_height: 38.0 },
            false,
            false,
        ));
        // 网页高 CSS line-height（如 60px 行高内 22px 字体）：正常 11px 宽字符不应被误拒
        assert!(!shifted_uia_char_rect(
            'c',
            ScreenRect { left: 100, right: 111, top: 120, bottom: 142 },
            ScreenRect { left: 100, right: 111, top: 120, bottom: 142 },
            CaretRect { x: 111.0, y: 100.0, line_height: 60.0 },
            true,
            true,
        ));
        // 正常对齐的宽字母、窄字母与记事本字框不应被误拒
        assert!(!shifted_uia_char_rect(
            'c',
            ScreenRect { left: 215, right: 224, top: 78, bottom: 102 },
            ScreenRect { left: 215, right: 224, top: 78, bottom: 102 },
            addr_caret,
            true,
            true,
        ));
        assert!(!shifted_uia_char_rect(
            'i',
            ScreenRect { left: 218, right: 224, top: 78, bottom: 102 },
            ScreenRect { left: 218, right: 224, top: 78, bottom: 102 },
            addr_caret,
            true,
            true,
        ));
        assert!(!shifted_uia_char_rect(
            'f',
            ScreenRect { left: 159, right: 168, top: 237, bottom: 275 },
            ScreenRect { left: 159, right: 168, top: 237, bottom: 275 },
            CaretRect { x: 168.0, y: 237.0, line_height: 38.0 },
            true,
            true,
        ));
    }

    #[test]
    fn inline_commit_anchor_waits_for_stale_caret_before_final_attempt() {
        // RichTextBox 提交瞬间光标仍停在拼音末端 242.0：非最终轮应等待，最终轮才允许等宽提交
        assert!(!should_accept_inline_commit_anchor(242.0, 242.0, false));
        assert!(!should_accept_inline_commit_anchor(242.0, 241.0, false));
        assert!(should_accept_inline_commit_anchor(242.0, 242.0, true));
        // 光标已缩窄左移到汉字末端 210.0：首轮即确认提交落盘
        assert!(should_accept_inline_commit_anchor(242.0, 210.0, false));
    }

    #[test]
    fn probe_retry_budget_allows_cold_first_key_retry_without_blocking_queued_keys() {
        // 冷启动前置 UIA 耗时 90ms，但重试循环刚启动且队列为空：仍允许等待一帧重绘
        assert!(should_continue_probe_retry(
            0,
            4,
            true,
            Duration::from_millis(5),
            Duration::from_millis(90),
        ));
        // 队列已有下一键时立即结束，不阻塞高速输入
        assert!(!should_continue_probe_retry(
            0,
            4,
            false,
            Duration::from_millis(5),
            Duration::from_millis(20),
        ));
        // 重试阶段超过 70ms 或总耗时超过 160ms 或达到最后一次重试时停止
        assert!(!should_continue_probe_retry(
            1,
            4,
            true,
            Duration::from_millis(70),
            Duration::from_millis(90),
        ));
        assert!(!should_continue_probe_retry(
            0,
            4,
            true,
            Duration::from_millis(5),
            Duration::from_millis(160),
        ));
        assert!(!should_continue_probe_retry(
            3,
            4,
            true,
            Duration::from_millis(10),
            Duration::from_millis(30),
        ));
    }

    #[test]
    fn commit_never_uses_pinyin_end_as_hanzi_start() {
        let prior = CaretRect {x: 303.0, y: 537.0, line_height: 30.0};
        let current = CaretRect {x: 329.0, ..prior};
        let prev: Vec<_> = "文本ni'hao".chars().collect();
        let now: Vec<_> = "文本你好".chars().collect();
        assert_eq!(diff_tail_chars(&prev, &now, 12), vec![2,3]);
        assert!(compute_active_uia_barrier(false,true,&prev,&now,Some(current),None,Some(prior)).is_none());
        // 单字母拼音上屏（如 w -> 我）同样不能把拼音末尾当汉字起点屏障
        let prev1: Vec<_> = "文本w".chars().collect();
        let now1: Vec<_> = "文本我".chars().collect();
        assert!(compute_active_uia_barrier(false,true,&prev1,&now1,Some(current),None,Some(prior)).is_none());
    }

    #[test]
    fn fast_typing_batch_defers_overflow_and_absorbs_queued_chars_safely() {
        let make_ev = |hwnd: isize, payload: KeyPayload| KeyInputEvent {
            payload,
            fg_hwnd: hwnd,
            fg_tid: 1,
            is_vk_packet: false,
            is_injected: false,
            timestamp: Instant::now() - Duration::from_millis(12),
        };
        let shutdown = AtomicBool::new(false);
        let (tx, rx) = crossbeam_channel::unbounded();
        tx.send(make_ev(1, KeyPayload::Char('b'))).unwrap();
        tx.send(make_ev(1, KeyPayload::Char('c'))).unwrap();
        tx.send(make_ev(1, KeyPayload::Char('d'))).unwrap();
        // 首键 'a' 已经排队超过 8ms，立即非阻塞合并 'b'、'c'，第 4 键 'd' 延迟到下一批而非丢弃 'a'
        match collect_key_batch(make_ev(1, KeyPayload::Char('a')), &rx, &shutdown) {
            KeyBatch::ProbeAndDefer(last, chars, next) => {
                assert_eq!(chars, vec!['a', 'b', 'c']);
                assert_eq!(last.payload, KeyPayload::Char('c'));
                assert_eq!(next.payload, KeyPayload::Char('d'));
            }
            other => panic!("高速连击超上限未延后第 4 键: {other:?}"),
        }

        // 测试 absorb_queued_same_window_chars：只吸收同窗 Char，遇 Cancel 立即停下并存入 pending
        let (tx2, rx2) = crossbeam_channel::unbounded();
        tx2.send(make_ev(1, KeyPayload::Char('b'))).unwrap();
        tx2.send(make_ev(1, KeyPayload::Cancel)).unwrap();
        let mut last = make_ev(1, KeyPayload::Char('a'));
        let mut chars = vec!['a'];
        let mut pending = None;
        absorb_queued_same_window_chars(1, &rx2, &mut pending, &mut last, &mut chars, 3, None);
        assert_eq!(chars, vec!['a', 'b']);
        assert_eq!(last.payload, KeyPayload::Char('b'));
        assert_eq!(pending.map(|e| e.payload), Some(KeyPayload::Cancel));
    }

    #[test]
    fn rich_edit_rejects_stale_caret_outside_document() {
        let bounds = ScreenRect { left: -900, top: 150, right: -120, bottom: 600 };
        let c = CaretRect { x: -800.0, y: 140.0, line_height: 28.0 };
        assert!(caret_in_editor(c, bounds));
        assert!(!caret_in_editor(CaretRect { x: 20.0, ..c }, bounds));
        assert!(!caret_in_editor(CaretRect { y: 120.0, ..c }, bounds));
        assert!(!caret_in_editor(CaretRect { y: 600.0, ..c }, bounds));
    }

    #[test]
    fn diff_tail_handles_append_ime_and_sliding_window() {
        // 1. 普通追加
        let prev: Vec<char> = "hel".chars().collect();
        let curr: Vec<char> = "hell".chars().collect();
        assert_eq!(diff_tail_chars(&prev, &curr, 14), vec![3]);

        // 2. 中文拼音替换为汉字整词
        let prev2: Vec<char> = "我在xinli".chars().collect();
        let curr2: Vec<char> = "我在心理咨询".chars().collect();
        let idx2 = diff_tail_chars(&prev2, &curr2, 14);
        let added2: String = idx2.iter().map(|&i| curr2[i]).collect();
        assert_eq!(added2, "心理咨询");

        // 3. 满 40 字窗口左移追加两字
        let base: Vec<char> = "0123456789abcdefghij0123456789abcdefghij".chars().collect();
        assert_eq!(base.len(), 40);
        let shifted: Vec<char> = "23456789abcdefghij0123456789abcdefghij你好".chars().collect();
        let idx3 = diff_tail_chars(&base, &shifted, 14);
        let added3: String = idx3.iter().map(|&i| shifted[i]).collect();
        assert_eq!(added3, "你好");

        // 4. 纯删除返回空
        let p4: Vec<char> = "hello".chars().collect();
        let c4: Vec<char> = "hell".chars().collect();
        assert!(diff_tail_chars(&p4, &c4, 14).is_empty());

        // 5. 满 40 字窗口左移且首字母重复（如全是 'a' 或开头 '  '）时只返回最后新增 1 字
        let rep_prev: Vec<char> = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".chars().collect();
        let rep_curr: Vec<char> = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaab".chars().collect();
        assert_eq!(diff_tail_chars(&rep_prev, &rep_curr, 3), vec![39]);

        // 6. 步长从 40 降级到 16 时，滑窗后半段对齐，只识别最后 1 个新增字
        let long_prev: Vec<char> = "the quick brown fox jumps over lazy dogs".chars().collect();
        let short_curr: Vec<char> = "over lazy dogs!".chars().collect();
        assert_eq!(diff_tail_chars(&long_prev, &short_curr, 3), vec![14]);
    }

    #[test]
    fn ime_mode_distinguishes_english_and_chinese_pinyin() {
        assert_eq!(classify_ime_mode(0x09, Some(1), Some(1)), ImeMode::None);
        assert_eq!(classify_ime_mode(0x04, Some(1), Some(1)), ImeMode::CjkNative);
        assert_eq!(classify_ime_mode(0x04, Some(1), Some(0)), ImeMode::CjkEnglish);
        assert_eq!(classify_ime_mode(0x04, Some(0), Some(0)), ImeMode::CjkUnknown);
        assert_eq!(classify_ime_mode(0x04, Some(0), Some(1)), ImeMode::CjkNative);
    }

    #[test]
    fn trailing_filter_blocks_pinyin_resegmentation_and_enter_strip() {
        // 1. 行内重分词：xian'gan -> xiang'an，新增的 'g' 与 'an 位于组词中间而非末尾单字，应被严格过滤
        let prev1: Vec<char> = "测试xian'gan".chars().collect();
        let curr1: Vec<char> = "测试xiang'an".chars().collect();
        let idx1 = diff_tail_chars(&prev1, &curr1, MAX_CONCURRENT_GLYPHS);
        let non_ws1: Vec<(usize, char)> = idx1.into_iter().map(|i| (i, curr1[i])).collect();
        let kept1 = filter_trailing_inserted(&curr1, non_ws1, true, false, 1, true);
        assert!(kept1.is_empty());

        // 2. 回车把带撇号拼音变成英文单词：he'llo'world -> helloworld，左侧新增下标 4 处于末尾 3 字符之外，应被过滤掉
        let prev2: Vec<char> = "测试he'llo'world".chars().collect();
        let curr2: Vec<char> = "测试helloworld".chars().collect();
        let idx2 = diff_tail_chars(&prev2, &curr2, MAX_CONCURRENT_GLYPHS);
        let non_ws2: Vec<(usize, char)> = idx2.into_iter().map(|i| (i, curr2[i])).collect();
        let kept2 = filter_trailing_inserted(&curr2, non_ws2, true, true, 1, false);
        assert!(kept2.is_empty());

        // 3. 中文整词上屏（支持 4~6 字全量错峰上浮）：xin'li'zi'xun -> 心理咨询
        let prev3: Vec<char> = "测试xin'li'zi'xun".chars().collect();
        let curr3: Vec<char> = "测试心理咨询".chars().collect();
        let idx3 = diff_tail_chars(&prev3, &curr3, MAX_IME_COMMIT_GLYPHS);
        let non_ws3: Vec<(usize, char)> = idx3.into_iter().map(|i| (i, curr3[i])).collect();
        let kept3 = filter_trailing_inserted(&curr3, non_ws3, true, true, 1, false);
        let out3: String = kept3.into_iter().map(|(_, c)| c).collect();
        assert_eq!(out3, "心理咨询");

        // 4. 输入拼音自动插入分词撇号（ni -> ni'h）时，仅上浮新字母 'h'，绝不触发旧字母或撇号
        let prev4: Vec<char> = "测试ni".chars().collect();
        let curr4: Vec<char> = "测试ni'h".chars().collect();
        let idx4 = diff_tail_chars(&prev4, &curr4, MAX_IME_COMMIT_GLYPHS);
        let non_ws4: Vec<(usize, char)> = idx4.into_iter().map(|i| (i, curr4[i])).collect();
        let kept4 = filter_trailing_inserted(&curr4, non_ws4, true, false, 1, true);
        assert_eq!(kept4, vec![(5, 'h')]);

        // 5. 普通英文追加：hel -> hell，只保留末尾新字母 'l'
        let prev5: Vec<char> = "hel".chars().collect();
        let curr5: Vec<char> = "hell".chars().collect();
        let idx5 = diff_tail_chars(&prev5, &curr5, MAX_IME_COMMIT_GLYPHS);
        let non_ws5: Vec<(usize, char)> = idx5.into_iter().map(|i| (i, curr5[i])).collect();
        let kept5 = filter_trailing_inserted(&curr5, non_ws5, true, false, 1, true);
        assert_eq!(kept5, vec![(3, 'l')]);

        // 6. 单字母按键时即便 diff 误带入旧中文，也强制只放行末尾新 ASCII 字母，绝不让旧中文乱动
        let mixed_curr: Vec<char> = "前面已经写好的中文n".chars().collect();
        let mixed_raw: Vec<(usize, char)> = mixed_curr.iter().copied().enumerate().collect();
        let kept6 = filter_trailing_inserted(&mixed_curr, mixed_raw, true, false, 1, true);
        assert_eq!(kept6, vec![(9, 'n')]);
    }

    #[test]
    fn diff_tail_handles_40char_right_shift_and_disjoint_paragraphs() {
        // 1. 满 40 字窗口右移：wo'men (6 字) 缩为 我们 (2 字)，curr_tail 向左多露出 4 个旧字
        let prev_40: Vec<char> = "这是一段已经写好而且字数较多的中文句子现在已经写输入到了三十五个字了wo'men"
            .chars()
            .collect();
        assert_eq!(prev_40.len(), 40);
        let curr_40: Vec<char> = "多露出了这是一段已经写好而且字数较多的中文句子现在已经写输入到了三十五个字了我们"
            .chars()
            .collect();
        let idx1 = diff_tail_chars(&prev_40, &curr_40, MAX_IME_COMMIT_GLYPHS);
        let added1: String = idx1.iter().map(|&i| curr_40[i]).collect();
        assert_eq!(added1, "我们");

        // 2. 步长突然变大（短窗口 -> 长窗口右移，如 -4 -> -40）
        let short_prev: Vec<char> = "天框wo".chars().collect();
        let long_curr: Vec<char> = "在DeepSeek的聊天框我们".chars().collect();
        let idx2 = diff_tail_chars(&short_prev, &long_curr, MAX_IME_COMMIT_GLYPHS);
        let added2: String = idx2.iter().map(|&i| long_curr[i]).collect();
        assert_eq!(added2, "我们");

        // 3. 步长突然变小（长窗口 -> 短窗口左移）
        let long_prev: Vec<char> = "在deepseek的聊天框wo'men".chars().collect();
        let short_curr: Vec<char> = "pseek的聊天框我们".chars().collect();
        let idx3 = diff_tail_chars(&long_prev, &short_curr, MAX_IME_COMMIT_GLYPHS);
        let added3: String = idx3.iter().map(|&i| short_curr[i]).collect();
        assert_eq!(added3, "我们");

        // 4. 占位符或跨段落完全不相交切换：绝不能返回整段旧中文
        let disjoint_prev: Vec<char> = "给 DeepSeek 发送消息".chars().collect();
        let disjoint_curr: Vec<char> = "前面已经写好的中文n".chars().collect();
        let idx4 = diff_tail_chars(&disjoint_prev, &disjoint_curr, MAX_IME_COMMIT_GLYPHS);
        let added4: String = idx4.iter().map(|&i| disjoint_curr[i]).collect();
        assert_eq!(added4, "n");

        // 5. 空框起手打纯拼音替换为中文仍完整返回全部新汉字
        let empty_pinyin: Vec<char> = "ni'hao".chars().collect();
        let committed: Vec<char> = "你好".chars().collect();
        let idx5 = diff_tail_chars(&empty_pinyin, &committed, MAX_IME_COMMIT_GLYPHS);
        let added5: String = idx5.iter().map(|&i| committed[i]).collect();
        assert_eq!(added5, "你好");
    }

    #[test]
    fn caret_barrier_blocks_already_written_chinese_and_reconciles_lagging_caret() {
        let barrier = CaretRect {
            x: 240.0,
            y: 300.0,
            line_height: 20.0,
        };
        let prev_line_glyph = ScreenRect {
            left: 100,
            top: 274,
            right: 118,
            bottom: 294,
        };
        let left_same_line_glyph = ScreenRect {
            left: 200,
            top: 300,
            right: 238,
            bottom: 320,
        };
        let new_glyph = ScreenRect {
            left: 240,
            top: 300,
            right: 258,
            bottom: 320,
        };
        let next_line_glyph = ScreenRect {
            left: 90,
            top: 326,
            right: 108,
            bottom: 346,
        };

        assert!(is_rect_before_barrier(prev_line_glyph, barrier));
        assert!(is_rect_before_barrier(left_same_line_glyph, barrier));
        assert!(!is_rect_before_barrier(new_glyph, barrier));
        assert!(!is_rect_before_barrier(next_line_glyph, barrier));

        // 用户鼠标点击回到前文某位置时应识别并解除旧屏障
        let clicked_earlier_line = CaretRect {
            x: 120.0,
            y: 270.0,
            line_height: 20.0,
        };
        let clicked_left = CaretRect {
            x: 180.0,
            y: 300.0,
            line_height: 20.0,
        };
        assert!(is_caret_strictly_before(clicked_earlier_line, barrier));
        assert!(is_caret_strictly_before(clicked_left, barrier));
        assert!(!is_caret_strictly_before(barrier, barrier));

        // 若 Chromium MSAA 光标滞后停在 210（仍在刚上屏新字 right=258 左侧），对账后必须前推到 258
        let lagging = CaretRect {
            x: 210.0,
            y: 300.0,
            line_height: 20.0,
        };
        let reconciled = reconcile_post_emit_caret(Some(lagging), Some(new_glyph)).unwrap();
        assert_eq!(reconciled.x, 258.0);
    }

    #[test]
    fn strategy_c_never_runs_when_caret_unmoved_on_same_line() {
        let p = CaretRect {
            x: 200.0,
            y: 120.0,
            line_height: 20.0,
        };
        let same_x = CaretRect {
            x: 200.0,
            y: 120.0,
            line_height: 20.0,
        };
        let moved_left = CaretRect {
            x: 170.0,
            y: 120.0,
            line_height: 20.0,
        };
        let next_line = CaretRect {
            x: 80.0,
            y: 144.0,
            line_height: 20.0,
        };

        assert!(!should_allow_strategy_c(true, true, false, Some(p), Some(same_x)));
        assert!(!should_allow_strategy_c(true, true, false, Some(p), Some(moved_left)));
        assert!(!should_allow_strategy_c(false, true, false, Some(p), Some(next_line)));
        assert!(!should_allow_strategy_c(true, true, true, Some(p), Some(next_line)));
        // 换行绝不再触发策略 C 兜底
        assert!(!should_allow_strategy_c(true, true, false, Some(p), Some(next_line)));
        assert!(should_allow_strategy_c(true, true, false, None, Some(same_x)));
        assert!(!should_allow_strategy_c(true, true, false, Some(p), None));
        assert!(!should_allow_strategy_c(true, true, false, None, None));
    }

    #[test]
    fn empty_box_selection_filter() {
        // Edge 空输入框整框选区与全选 URL 栏必须被过滤，1px 真光标与单字范围放行
        assert!(!is_valid_caret_sample(104.0, 375.0, 780.0, 70.0, false));
        assert!(!is_valid_caret_sample(224.0, 93.0, 242.0, 24.0, false));
        assert!(is_valid_caret_sample(164.0, 390.0, 1.0, 39.0, false));
        assert!(is_valid_caret_sample(164.0, 390.0, 26.0, 28.0, true));

        // 替换选区（如选中 URL 栏后输入首字母）必须解除旧光标屏障
        let prev: Vec<char> = "https://example.com".chars().collect();
        let curr: Vec<char> = "e".chars().collect();
        let old_caret = CaretRect {
            x: 224.0,
            y: 93.0,
            line_height: 24.0,
        };
        assert!(
            compute_active_uia_barrier(
                false,
                false,
                &prev,
                &curr,
                Some(CaretRect {
                    x: 224.0,
                    y: 93.0,
                    line_height: 24.0
                }),
                None,
                Some(old_caret),
            )
            .is_none(),
            "选区替换输入首字时不应沿用旧选区屏障"
        );


    }

    #[test]
    fn line_change_helper_detects_wrap_and_upward_expansion() {
        let p = CaretRect {
            x: 320.0,
            y: 400.0,
            line_height: 20.0,
        };
        let wrapped_down = CaretRect {
            x: 80.0,
            y: 422.0,
            line_height: 20.0,
        };
        let pushed_up = CaretRect {
            x: 320.0,
            y: 378.0,
            line_height: 20.0,
        };
        let jitter_same_line = CaretRect {
            x: 334.0,
            y: 402.0,
            line_height: 20.0,
        };

        assert!(is_line_changed(p, wrapped_down));
        assert!(is_line_changed(p, pushed_up));
        assert!(!is_line_changed(p, jitter_same_line));
    }

    #[test]
    fn narrow_glyph_at_barrier_and_preedit_pixel_diff_gating() {
        let barrier = CaretRect {
            x: 240.0,
            y: 300.0,
            line_height: 20.0,
        };
        // 紧贴 barrier.x 起始、宽度仅 2px 的窄字母 (`i`/`l`) 绝不能被误拦
        let narrow_at_barrier = ScreenRect {
            left: 240,
            top: 300,
            right: 242,
            bottom: 320,
        };
        assert!(!is_rect_before_barrier(narrow_at_barrier, barrier));

        // 严格位于 barrier 左侧的旧汉字（即便右边缘正好抵到 240）仍被拦截
        let prev_cjk_touching = ScreenRect {
            left: 222,
            top: 300,
            right: 240,
            bottom: 320,
        };
        assert!(is_rect_before_barrier(prev_cjk_touching, barrier));

        // 策略 B-Preedit 门控：
        // - Chromium (has_uia_caret_range = true) 第 0 轮让给策略 A，绝不抢占
        assert!(!should_try_preedit_pixel_diff(
            true, false, true, false, true, true, 0
        ));
        // - 第 1 轮 UIA 仍滞后且光标未动时可接管兜底
        assert!(should_try_preedit_pixel_diff(
            true, false, true, false, true, true, 1
        ));
        // - 微信等无 UIA CaretRange (has_uia_caret_range = false) 第 0 轮起即可执行像素 Diff
        assert!(should_try_preedit_pixel_diff(
            true, false, true, false, true, false, 0
        ));
        // - 光标已经右移、非拼音键、密码框或关闭拼音动效时绝不触发
        assert!(!should_try_preedit_pixel_diff(
            true, false, true, true, true, false, 0
        ));
        assert!(!should_try_preedit_pixel_diff(
            false, false, true, false, true, false, 0
        ));
        assert!(!should_try_preedit_pixel_diff(
            true, true, true, false, true, false, 0
        ));
        assert!(!should_try_preedit_pixel_diff(
            true, false, false, false, true, false, 0
        ));
    }

    #[test]
    fn empty_box_multi_char_commit_animates_all_chars_not_just_last() {
        let nihao: Vec<char> = "你好".chars().collect();
        let xlzx: Vec<char> = "心理咨询".chars().collect();
        let placeholder: Vec<char> = "输入消息".chars().collect();

        // 1. 已知空框一次提交多个汉字：必须完整返回所有索引，绝不能丢掉左侧汉字只剩末字
        assert_eq!(
            diff_tail_chars_with_baseline(&[], &nihao, true, false, MAX_BULK_INSERT_CHARS + 1),
            vec![0, 1]
        );
        assert_eq!(
            diff_tail_chars_with_baseline(&[], &xlzx, true, false, MAX_BULK_INSERT_CHARS + 1),
            vec![0, 1, 2, 3]
        );

        // 2. 空框冷启动整词提交（未先 seed 到空文本基线，但确认是中文整词提交）：完整返回 [0, 1, 2, 3]
        assert_eq!(
            diff_tail_chars_with_baseline(&[], &xlzx, false, true, MAX_BULK_INSERT_CHARS + 1),
            vec![0, 1, 2, 3]
        );

        // 3. 空框带占位符 / 微信同一主窗口切换聊天后首词提交：完整返回 [0, 1, 2, 3]
        assert_eq!(
            diff_tail_chars_with_baseline(
                &placeholder,
                &xlzx,
                false,
                true,
                MAX_BULK_INSERT_CHARS + 1
            ),
            vec![0, 1, 2, 3]
        );

        // 4. 防回抖保护仍生效：非空旧文档单字冷启动、以及占位符误切仍只取末尾 1 字
        assert_eq!(
            diff_tail_chars_with_baseline(&[], &xlzx, false, false, MAX_BULK_INSERT_CHARS + 1),
            vec![3]
        );
        let ds_prev: Vec<char> = "给 DeepSeek 发送消息".chars().collect();
        let ds_curr: Vec<char> = "前面已经写好的中文n".chars().collect();
        assert_eq!(
            diff_tail_chars_with_baseline(
                &ds_prev,
                &ds_curr,
                false,
                false,
                MAX_BULK_INSERT_CHARS + 1
            ),
            vec![ds_curr.len() - 1]
        );
    }
}

// ===================== 缺陷复现测试（在原始代码 9bceaaa 上失败，修复后通过） =====================
#[cfg(test)]
mod bug_proofs {
    use super::*;

    fn chars(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    fn key(hwnd: isize, payload: KeyPayload) -> KeyInputEvent {
        KeyInputEvent {
            payload,
            fg_hwnd: hwnd,
            fg_tid: hwnd as u32,
            is_vk_packet: false,
            is_injected: false,
            timestamp: Instant::now(),
        }
    }

    /// BUG-07：文本里有重复片段时，单纯删字（无新增）被滑窗对齐误判成「新增了旧字」，旧字重新上浮。
    #[test]
    fn bug07_pure_deletion_in_repeated_text_inserts_nothing() {
        for (before, after) in [
            ("好好好好好好好", "好好好好好"),
            ("你好你好啊", "你好你好"),
            ("a你好你好", "你好你好"),
        ] {
            let got = diff_tail_chars(&chars(before), &chars(after), MAX_BULK_INSERT_CHARS + 1);
            assert!(got.is_empty(), "{before} -> {after} 误判新增下标 {got:?}");
        }
    }

    /// BUG-08：微软拼音组词时按回车直接上屏字母，输入法只是去掉分词撇号（ha'ha'ha -> hahaha），
    /// 这些字母早已逐个上浮过，却被当成新输入再上浮一次。
    #[test]
    fn bug08_enter_committing_raw_pinyin_does_not_reanimate_letters() {
        for (before, after) in [("ha'ha'ha", "hahaha"), ("ni'ni", "nini")] {
            let curr = chars(after);
            let idx = diff_tail_chars(&chars(before), &curr, MAX_BULK_INSERT_CHARS + 1);
            let inserted: Vec<(usize, char)> = idx.into_iter().map(|i| (i, curr[i])).collect();
            // 回车 = SpaceOrCommit = 多字提交
            let kept = filter_trailing_inserted(&curr, inserted, true, true, 1, false);
            assert!(kept.is_empty(), "{before} -> {after} 重复上浮 {kept:?}");
        }
    }

    /// BUG-09：快速打字后马上退格，定位线程忙于上一次探测导致退格事件排队超过 90ms，
    /// 退格的 Cancel 被当成过期事件丢弃 → 已删除字符的上浮残影不会被撤销、文本基线也不刷新。
    #[test]
    fn bug09_stale_backspace_cancel_is_not_dropped() {
        let mut focus = key(1, KeyPayload::FocusChanged);
        focus.timestamp = Instant::now() - Duration::from_millis(642);
        assert!(!is_stale_key_event(&focus));
        assert!(is_stale_key_event(&KeyInputEvent{payload:KeyPayload::Char('a'),..focus}));
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetDesktopWindow};

        // 任意一个属于其他进程、非黑名单的真实窗口（任务栏）
        let target = unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }
            .ok()
            .filter(|h| !h.0.is_null())
            .unwrap_or_else(|| unsafe { GetDesktopWindow() });

        let (key_tx, key_rx) = crossbeam_channel::bounded(16);
        let (cmd_tx, cmd_rx) = crossbeam_channel::bounded(16);
        let cfg = Config {
            auto_disable_fullscreen: false,
            ..Config::default()
        };
        let mut handle = CaretLocatorHandle::start(
            key_tx.clone(),
            key_rx,
            cmd_tx,
            Arc::new(RwLock::new(cfg)),
            0,
            0,
        )
        .unwrap();

        let queued_at = Instant::now()
            .checked_sub(Duration::from_millis(150))
            .unwrap();
        key_tx
            .send(KeyInputEvent {
                payload: KeyPayload::Cancel,
                fg_hwnd: target.0 as isize,
                fg_tid: 0,
                is_vk_packet: false,
                is_injected: false,
                timestamp: queued_at,
            })
            .unwrap();
        let got = cmd_rx.recv_timeout(Duration::from_millis(1500));
        handle.stop();
        assert!(
            matches!(got, Ok(OverlayCommand::CancelAll)),
            "排队 150ms 的退格没有撤销动画: {got:?}"
        );
    }

    /// BUG-10：12ms 合并窗口内前台切到另一个窗口，新窗口的按键被并进旧窗口的探测批次：
    /// 探测用旧窗口句柄配新窗口线程 ID，且新窗口首键跳过了黑名单/全屏检查与基线初始化。
    #[test]
    fn bug10_key_from_new_window_is_not_merged_into_old_window_batch() {
        let shutdown = AtomicBool::new(false);
        let (tx, rx) = crossbeam_channel::unbounded();
        tx.send(key(2, KeyPayload::Char('n'))).unwrap();
        match collect_key_batch(key(1, KeyPayload::Char('a')), &rx, &shutdown) {
            KeyBatch::SwitchWindow(next) => assert_eq!(next.fg_hwnd, 2),
            other => panic!("新窗口按键被并入旧窗口批次: {other:?}"),
        }
    }

    /// BUG-11：拼音选词按空格后 12ms 内紧接着打下一个字母，批次的最后事件被字母覆盖，
    /// Space 上屏丢失 → 刚上屏的中文整词不再按整词同步上浮。
    #[test]
    fn bug11_space_commit_is_not_overwritten_by_next_letter() {
        let shutdown = AtomicBool::new(false);
        let (tx, rx) = crossbeam_channel::unbounded();
        tx.send(key(1, KeyPayload::SpaceOrCommit)).unwrap();
        tx.send(key(1, KeyPayload::Char('w'))).unwrap();
        match collect_key_batch(key(1, KeyPayload::Char('o')), &rx, &shutdown) {
            KeyBatch::ProbeAndDefer(last, _, next) => {
                assert_eq!(last.payload, KeyPayload::SpaceOrCommit);
                assert_eq!(next.payload, KeyPayload::Char('w'));
            }
            other => panic!("Space 上屏被后续字母覆盖: {other:?}"),
        }
    }

    /// BUG-12：带空格的大段插入（如回车接受代码补全/模板）先被截断到 13 个下标再过滤空白，
    /// 可见字数永远到不了 12 的批量阈值 → 本该静默同步的批量插入被当成普通输入上浮。
    #[test]
    fn bug12_bulk_insert_with_spaces_reaches_bulk_threshold() {
        let prev = chars("前");
        let curr: Vec<char> = prev
            .iter()
            .copied()
            .chain(vec!["字"; 13].join(" ").chars())
            .collect();
        let idx = observed_insertions(&prev, &curr, false, false, true, false, 1);
        let visible = idx.iter().filter(|&&i| !curr[i].is_whitespace()).count();
        assert!(
            visible > MAX_BULK_INSERT_CHARS,
            "13 个可见新字只统计到 {visible} 个"
        );
    }

    /// BUG-13：同一窗口里从空输入框切到已有中文的输入框（微信切聊天、网页切输入框）后敲一个数字，
    /// 「上次为空」的旧基线让框里已有的中文被当成整词新提交全部重新上浮。
    #[test]
    fn bug13_single_key_in_switched_box_does_not_replay_existing_text() {
        let curr = chars("你好世界1");
        let idx = observed_insertions(&[], &curr, true, false, false, false, 1);
        let inserted: Vec<(usize, char)> = idx.into_iter().map(|i| (i, curr[i])).collect();
        let kept = filter_trailing_inserted(&curr, inserted, true, false, 1, false);
        assert_eq!(kept, vec![(4, '1')]);
    }

    /// BUG-14：微信行内拼音像素 Diff 的截图条带固定 300px 宽。200% 缩放下拼音字母约 14px，
    /// 打到第 22 个字母左右就超出条带，之后的拼音字母全部不再上浮。
    #[test]
    fn bug14_long_pinyin_at_200_percent_dpi_stays_inside_preedit_strip() {
        let anchor = CaretRect {
            x: 500.0,
            y: 300.0,
            line_height: 40.0,
        };
        let (grab, inner) = compute_preedit_strip_rects(anchor);
        let letters = "zhonghuarenmingongheguo".len() as i32; // 23 个字母
        let needed_right = 500 + letters * 14;
        let strip_right = grab.left + inner.right;
        assert!(
            strip_right >= needed_right,
            "条带右边界 {strip_right} 盖不住第 {letters} 个拼音字母（需要 {needed_right}）"
        );
        // 1:1 缩放下行高 20px 时保持原来的 300px，不额外扩大抓屏面积
        let (g1, i1) = compute_preedit_strip_rects(CaretRect {
            x: 500.0,
            y: 300.0,
            line_height: 20.0,
        });
        assert_eq!(i1.right - i1.left, 300);
        assert_eq!(g1.left + i1.left, 499);
    }

    /// BUG-15：`WS_CAPTION = WS_BORDER | WS_DLGFRAME`，`is_window_fullscreen` 用 `(style & WS_CAPTION) != 0`
    /// 会把仅带 `WS_BORDER` 的无边框全屏游戏误判为有标题栏的非全屏窗口，导致无法自动禁用。
    #[test]
    fn bug15_borderless_fullscreen_with_ws_border_is_detected() {
        use windows::core::w;
        use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, RegisterClassExW, WNDCLASSEXW, WS_BORDER,
            WS_OVERLAPPEDWINDOW, WS_POPUP,
        };
        use crate::win_raii::{current_module_instance, OwnedWindow};

        unsafe extern "system" fn test_wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        let hinst = current_module_instance();
        let cls_name = w!("LetterDanceBug15FsTestClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(test_wnd_proc),
            hInstance: hinst,
            lpszClassName: cls_name,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        let hmon = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        assert!(unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool());
        let mon = mi.rcMonitor;
        let mw = mon.right - mon.left;
        let mh = mon.bottom - mon.top;

        let borderless_game = OwnedWindow(
            unsafe {
                CreateWindowExW(
                    Default::default(),
                    cls_name,
                    w!(""),
                    WS_POPUP | WS_BORDER,
                    mon.left,
                    mon.top,
                    mw,
                    mh,
                    None,
                    None,
                    hinst,
                    None,
                )
            }
            .unwrap(),
        );
        assert!(
            is_window_fullscreen(borderless_game.hwnd()),
            "仅带 WS_BORDER 的无边框全屏窗口应识别为全屏"
        );

        let captioned_app = OwnedWindow(
            unsafe {
                CreateWindowExW(
                    Default::default(),
                    cls_name,
                    w!(""),
                    WS_OVERLAPPEDWINDOW,
                    mon.left,
                    mon.top,
                    mw,
                    mh,
                    None,
                    None,
                    hinst,
                    None,
                )
            }
            .unwrap(),
        );
        assert!(
            !is_window_fullscreen(captioned_app.hwnd()),
            "带完整标题栏 WS_CAPTION 的桌面窗口不应被误判为全屏游戏"
        );
    }

    /// BUG-16：Win32 样式位 `0x0020` 按控件类复用（Edit 上是 ES_PASSWORD，ComboBox 上是 CBS_OWNERDRAWVARIABLE）。
    /// 不区分控件类名直接检查 `style & 0x0020 != 0` 会把自绘下拉框等正常控件误判为密码框，直接吞掉或异常遮罩。
    #[test]
    fn bug16_non_edit_control_with_style_0x20_is_not_password_field() {
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, WINDOW_STYLE, WS_POPUP};
        use crate::win_raii::{current_module_instance, OwnedWindow};

        let hinst = current_module_instance();
        let combo = OwnedWindow(
            unsafe {
                CreateWindowExW(
                    Default::default(),
                    w!("ComboBox"),
                    w!(""),
                    WS_POPUP | WINDOW_STYLE(0x0002 | 0x0020), // CBS_DROPDOWN | CBS_OWNERDRAWVARIABLE
                    0,
                    0,
                    120,
                    30,
                    None,
                    None,
                    hinst,
                    None,
                )
            }
            .unwrap(),
        );
        assert!(
            !check_is_password_field(None, combo.hwnd(), None),
            "ComboBox (0x0020 = CBS_OWNERDRAWVARIABLE) 不应被误判为密码框"
        );

        let pwd_edit = OwnedWindow(
            unsafe {
                CreateWindowExW(
                    Default::default(),
                    w!("Edit"),
                    w!(""),
                    WS_POPUP | WINDOW_STYLE(0x0020), // ES_PASSWORD
                    0,
                    0,
                    120,
                    30,
                    None,
                    None,
                    hinst,
                    None,
                )
            }
            .unwrap(),
        );
        assert!(check_is_password_field(None, pwd_edit.hwnd(), None));

        let normal_edit = OwnedWindow(
            unsafe {
                CreateWindowExW(
                    Default::default(),
                    w!("Edit"),
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    120,
                    30,
                    None,
                    None,
                    hinst,
                    None,
                )
            }
            .unwrap(),
        );
        assert!(!check_is_password_field(None, normal_edit.hwnd(), None));
    }

    /// BUG-19：UIA `MoveEndpointByUnit` 或 `GetText` 临时失败时不应伪造空基线 `Some([])`，
    /// 否则下次打字或选词会把原有文本框里的整段内容当作首次提交。
    #[test]
    fn bug19_uia_transient_failure_must_not_fabricate_empty_baseline() {
        let steps = [40, 16, 4];
        assert_eq!(
            resolve_tail_from_steps(&steps, |_| TailStepProbe::Failed),
            None,
            "COM 全步长失败时绝不能建立空基线"
        );
        assert_eq!(
            resolve_tail_from_steps(&steps, |_| TailStepProbe::MovedNoText),
            None,
            "明确回退了字符但 GetText 失败时绝不能建立空基线"
        );
        assert_eq!(
            resolve_tail_from_steps(&steps, |_| TailStepProbe::AtStart),
            Some(Vec::new()),
            "确认光标在文档起始处时应建立空基线"
        );
        assert_eq!(
            resolve_tail_from_steps(&steps, |s| {
                if s == 40 {
                    TailStepProbe::Failed
                } else {
                    TailStepProbe::Text(vec!['你', '好'])
                }
            }),
            Some(vec!['你', '好'])
        );
    }

    /// BUG-26：微软拼音输入法组词中途按 `Shift` 切为英文时，输入法静默去掉分词撇号（`ni'hao -> nihao`）且不触发字符按键；
    /// 随后敲入的首个英文字母（如窄字母 `i` 使 `curr = "nihaoi"`，右边缘落在原 `ni'hao` 光标 `x=200` 处）
    /// 若未识别撇号收缩，不仅 Diff 会把已上浮过的 `"hao"` 混入，还会被旧 `prev_caret=200` 屏障误拦重试 4 轮丢字。
    #[test]
    fn bug26_shift_ime_switch_strips_apostrophes_without_blocking_first_english_letters() {
        let prev: Vec<char> = "ni'hao".chars().collect();
        let curr: Vec<char> = "nihaoi".chars().collect();
        let inserted = diff_tail_chars(&prev, &curr, 3);
        assert_eq!(inserted, vec![5], "Shift 去撇号后敲入 i 只应识别最后一个新字符 i");

        let prev_caret = CaretRect {
            x: 200.0,
            y: 100.0,
            line_height: 20.0,
        };
        // 去掉 4px 撇号再加 4px 窄字母 i 后，新光标仍恰好在 200.0（不满足 `curr.x < barrier.x - 2.0`）
        let curr_caret = CaretRect {
            x: 200.0,
            y: 100.0,
            line_height: 20.0,
        };
        let barrier = compute_active_uia_barrier(
            false,
            false,
            &prev,
            &curr,
            Some(curr_caret),
            Some(CaretRect {
                x: 150.0,
                y: 100.0,
                line_height: 20.0,
            }),
            Some(prev_caret),
        );
        assert!(
            barrier.is_none(),
            "检测到分词撇号被 Shift 剥离使行内左缩时，必须解除旧光标屏障以免误杀首个英文字母"
        );
    }

    #[test]
    fn playground_hwnd_registration_and_pipeline_snapshot_roundtrip() {
        set_playground_edit_hwnd(0x1234);
        assert_eq!(PLAYGROUND_EDIT_HWND.load(Ordering::Acquire), 0x1234);
        set_playground_edit_hwnd(0);
        assert_eq!(PLAYGROUND_EDIT_HWND.load(Ordering::Acquire), 0);

        record_activity(Some("notepad.exe".to_string()), "测试流水线状态");
        let snap = pipeline_diagnostics_snapshot();
        assert_eq!(snap.last_target_process.as_deref(), Some("notepad.exe"));
        assert_eq!(snap.last_outcome_reason, "测试流水线状态");
    }
}
