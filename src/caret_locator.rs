//! 高精度光标定位、UIA 文本 Diff、屏幕原生字形提取与隐私保护后台线程模块。
//!
//! 职责：
//! 1. 独立 MTA COM 线程中运行，绝对不阻塞前端输入钩子。
//! 2. 收到 `Cancel`（退格/删除/方向键/快捷键）立即推送 `OverlayCommand::CancelAll` 并更新文本基线。
//! 3. 收到可见输入或空格/回车后，合并短时连击并等待 12~26ms 让目标应用完成字形绘制：
//!    - **策略 A（UIA 文本 Diff）**：对非密码框读取光标前最多 40 字符并做滑动窗口 Diff，
//!      逐字定位精确矩形并提取原生屏幕字形与背景色，支持中文整词上屏 `26ms` 错峰。
//!    - **策略 B（光标位移区间 + 垂直投影切分）**：用于密码框（绝不调 `GetText()`，直接捕获软件自身密文圆点）
//!      以及无完整 UIA TextPattern 的应用（如微信/QQ/传统 Edit）。
//!    - **兜底**：若抓屏不可用但明确知道单字符与光标位置，则回退为干净 DirectWrite 上浮。

use std::ffi::c_void;
use std::sync::{Arc, RwLock};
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
    TextUnit_Character, UIA_ComboBoxControlTypeId, UIA_EditControlTypeId, UIA_TextPattern2Id,
    UIA_TextPatternId, UIA_ValuePatternId,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayout;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetCursorPos, GetGUIThreadInfo, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, IsZoomed, PostMessageW, SendMessageTimeoutW, CHILDID_SELF,
    GUITHREADINFO, GWL_STYLE, OBJID_CARET, SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_IME_CONTROL,
    WS_CAPTION, WS_THICKFRAME,
};

use crate::capture::{
    capture_and_segment_strip, capture_single_char_cell, CapturedGlyph, ScreenRect,
};
use crate::config::{
    Config, PasswordMaskMode, MAX_CONCURRENT_GLYPHS, MAX_IME_COMMIT_GLYPHS,
};
use crate::input_hook::{KeyInputEvent, KeyPayload};
use crate::win_raii::{ComGuard, OwnedHandle, OwnedSafeArray};

const ES_PASSWORD_STYLE: i32 = 0x0020;
const IMC_GETCONVERSIONMODE_WPARAM: WPARAM = WPARAM(0x0001);
const IMC_GETOPENSTATUS_WPARAM: WPARAM = WPARAM(0x0005);
const IME_CMODE_NATIVE_BIT: usize = 0x0001;
const STALE_KEY_EVENT_MS: u64 = 90;
const TAIL_WINDOW_CHARS: usize = 40;
const MAX_BULK_INSERT_CHARS: usize = 12;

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

struct ProcessCheckCache {
    hwnd: isize,
    checked_at: Instant,
    blocked: bool,
}

struct FocusSession {
    hwnd: isize,
    prev_tail: Vec<char>,
    has_uia_text: bool,
    prev_caret: Option<CaretRect>,
    composition_anchor_caret: Option<CaretRect>,
    updated_at: Instant,
}

/// 光标定位后台线程句柄。
pub struct CaretLocatorHandle {
    join_handle: Option<JoinHandle<()>>,
}

impl CaretLocatorHandle {
    /// 启动独立 MTA COM 光标定位线程。
    pub fn start(
        key_rx: Receiver<KeyInputEvent>,
        cmd_tx: Sender<OverlayCommand>,
        config: Arc<RwLock<Config>>,
        wake_hwnd_raw: isize,
        wake_msg: u32,
    ) -> Result<Self, String> {
        let join_handle = thread::Builder::new()
            .name("letterdance-caret-locator".to_string())
            .spawn(move || {
                locator_thread_loop(key_rx, cmd_tx, config, wake_hwnd_raw, wake_msg);
            })
            .map_err(|e| format!("无法创建光标定位线程: {e}"))?;

        Ok(Self {
            join_handle: Some(join_handle),
        })
    }

    pub fn stop(&mut self) {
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
) {
    // UIA 客户端必须运行在 MTA（多线程套间）中。
    let _com_guard = match ComGuard::init_mta() {
        Ok(g) => g,
        Err(_) => return,
    };

    // SAFETY: 当前线程已初始化 MTA COM，`CUIAutomation` 为标准 UIA 工厂单例。
    let uia: Option<IUIAutomation> =
        unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok();

    // SAFETY: `GetCurrentProcessId` 无前置条件。
    let self_pid = unsafe { GetCurrentProcessId() };
    let mut proc_cache: Option<ProcessCheckCache> = None;
    let mut session: Option<FocusSession> = None;

    while let Ok(first_ev) = key_rx.recv() {
        if first_ev.timestamp.elapsed() > Duration::from_millis(STALE_KEY_EVENT_MS) {
            continue;
        }

        let cfg = match config.read() {
            Ok(guard) => guard.clone(),
            Err(_) => continue,
        };
        if !cfg.enabled {
            session = None;
            continue;
        }

        let fg_hwnd = HWND(first_ev.fg_hwnd as *mut _);
        if fg_hwnd.0.is_null() {
            continue;
        }

        if is_window_blocked(fg_hwnd, self_pid, &cfg, &mut proc_cache) {
            session = None;
            continue;
        }

        // 收到 Cancel（退格、删除、导航键、快捷键）：立即撤销所有活跃遮罩并重置基线
        if first_ev.payload == KeyPayload::Cancel {
            send_cmd(&cmd_tx, OverlayCommand::CancelAll, wake_hwnd_raw, wake_msg);
            thread::sleep(Duration::from_millis(14));
            refresh_session_baseline(uia.as_ref(), fg_hwnd, first_ev.fg_tid, &mut session);
            continue;
        }

        // 若是首次聚焦该窗口或会话已陈旧，趁目标应用还未重绘完毕前尽早记录初始基线
        let need_seed = match session.as_ref() {
            Some(s) => s.hwnd != first_ev.fg_hwnd || s.updated_at.elapsed() > Duration::from_secs(30),
            None => true,
        };
        if need_seed {
            refresh_session_baseline(uia.as_ref(), fg_hwnd, first_ev.fg_tid, &mut session);
        }

        // 合并极短时间窗口内的连击并给目标应用 ~12ms 完成字形光栅化落盘
        let mut last_ev = first_ev;
        let mut fallback_chars: Vec<char> = Vec::new();
        if let KeyPayload::Char(ch) = first_ev.payload {
            fallback_chars.push(ch);
        }

        let mut cancelled = false;
        let deadline = Instant::now() + Duration::from_millis(12);
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            match key_rx.recv_timeout(rem) {
                Ok(next_ev) => {
                    if next_ev.fg_hwnd != first_ev.fg_hwnd {
                        last_ev = next_ev;
                        break;
                    }
                    if next_ev.payload == KeyPayload::Cancel {
                        cancelled = true;
                        break;
                    }
                    if let KeyPayload::Char(ch) = next_ev.payload {
                        if fallback_chars.len() >= MAX_CONCURRENT_GLYPHS {
                            fallback_chars.remove(0);
                        }
                        fallback_chars.push(ch);
                    }
                    last_ev = next_ev;
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }

        if cancelled {
            send_cmd(&cmd_tx, OverlayCommand::CancelAll, wake_hwnd_raw, wake_msg);
            thread::sleep(Duration::from_millis(14));
            refresh_session_baseline(uia.as_ref(), fg_hwnd, last_ev.fg_tid, &mut session);
            continue;
        }

        // 最多探测 4 轮（第 0 轮 12ms；若微软拼音 TSF 或 Chromium 异步渲染尚未就绪，再等 16ms、22ms、28ms）
        let mut emitted = false;
        let mut done_noop = false;
        let extra_waits_ms = [0u64, 16, 22, 28];
        for (attempt, &wait_ms) in extra_waits_ms.iter().enumerate() {
            if wait_ms > 0 {
                thread::sleep(Duration::from_millis(wait_ms));
            }
            let is_final_attempt = attempt + 1 == extra_waits_ms.len();
            match try_build_overlay_command(
                uia.as_ref(),
                fg_hwnd,
                last_ev,
                &fallback_chars,
                &cfg,
                &mut session,
                is_final_attempt,
            ) {
                ProbeOutcome::Emit(cmd) => {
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
                ProbeOutcome::Retry => {}
            }
        }

        // 若为 Space/Enter 且未检测到文字变化或有意跳过（例如只是按回车换行），刷新基线
        if !emitted && !done_noop && last_ev.payload == KeyPayload::SpaceOrCommit {
            refresh_session_baseline(uia.as_ref(), fg_hwnd, last_ev.fg_tid, &mut session);
        }
    }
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

fn refresh_session_baseline(
    uia: Option<&IUIAutomation>,
    fg_hwnd: HWND,
    fg_tid: u32,
    session: &mut Option<FocusSession>,
) {
    let focused_elem = uia
        .as_ref()
        .and_then(|u| unsafe { u.GetFocusedElement() }.ok());
    let mut gui_info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `cbSize` 已正确赋值，`fg_tid` 为前景窗口线程 ID。
    let has_gui = unsafe { GetGUIThreadInfo(fg_tid, &mut gui_info) }.is_ok();
    let is_pwd = check_is_password_field(focused_elem.as_ref(), fg_hwnd, has_gui.then_some(&gui_info));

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

    let prev_caret = locate_caret_rect(
        uia,
        focused_elem.as_ref(),
        fg_hwnd,
        has_gui.then_some(&gui_info),
    );

    *session = Some(FocusSession {
        hwnd: fg_hwnd.0 as isize,
        prev_tail,
        has_uia_text,
        prev_caret,
        composition_anchor_caret: None,
        updated_at: Instant::now(),
    });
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
pub(crate) fn is_rect_before_barrier(rect: ScreenRect, barrier: CaretRect) -> bool {
    if rect.bottom <= (barrier.y + barrier.line_height * 0.35).round() as i32 {
        return true;
    }
    let same_line = (rect.top as f32 - barrier.y).abs() <= barrier.line_height * 0.75;
    same_line && rect.right <= barrier.x.floor() as i32 + 2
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

pub(crate) fn should_allow_strategy_c(
    is_final_attempt: bool,
    is_char_payload: bool,
    uia_text_unchanged: bool,
    prev_caret: Option<CaretRect>,
    curr_caret: Option<CaretRect>,
    fallback_to_mouse: bool,
) -> bool {
    if !is_final_attempt || !is_char_payload || uia_text_unchanged {
        return false;
    }

    match (prev_caret, curr_caret) {
        // 已有同窗口前置光标且本次换行（或同行未前进）时，绝不触发策略 C 兜底
        (Some(_), Some(_)) => false,
        (None, Some(_)) => true,
        (_, None) => fallback_to_mouse,
    }
}

fn try_build_overlay_command(
    uia: Option<&IUIAutomation>,
    fg_hwnd: HWND,
    ev: KeyInputEvent,
    fallback_chars: &[char],
    cfg: &Config,
    session: &mut Option<FocusSession>,
    is_final_attempt: bool,
) -> ProbeOutcome {
    let focused_elem = uia
        .as_ref()
        .and_then(|u| unsafe { u.GetFocusedElement() }.ok());

    let mut gui_info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: 读取前景线程 GUI 光标信息。
    let has_gui = unsafe { GetGUIThreadInfo(ev.fg_tid, &mut gui_info) }.is_ok();

    // 1. 隐私保护：双重密码框检测（UIA `IsPassword` + Win32 `ES_PASSWORD`）
    let is_password =
        check_is_password_field(focused_elem.as_ref(), fg_hwnd, has_gui.then_some(&gui_info));
    if is_password && cfg.password_mask_mode != PasswordMaskMode::Bullet {
        return ProbeOutcome::DoneNoOp;
    }

    let curr_caret = locate_caret_rect(
        uia,
        focused_elem.as_ref(),
        fg_hwnd,
        has_gui.then_some(&gui_info),
    );
    let session_same_hwnd = session.as_ref().filter(|s| s.hwnd == fg_hwnd.0 as isize);
    let prev_caret_opt = session_same_hwnd.and_then(|s| s.prev_caret);
    let existing_anchor = session_same_hwnd.and_then(|s| s.composition_anchor_caret);

    // 换行静默守卫：无论是按回车换行、自动折行还是输入框增高上推，
    // 立即撤除旧行粒子并更新文本/光标基线，绝不在换行瞬间触发抖动。
    if let (Some(prev_c), Some(curr_c)) = (prev_caret_opt, curr_caret) {
        if is_line_changed(prev_c, curr_c) {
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
                composition_anchor_caret: None,
                updated_at: Instant::now(),
            });
            return ProbeOutcome::CancelAndDone;
        }
    }

    let caret_advanced = match (prev_caret_opt, curr_caret) {
        (Some(p), Some(c)) => {
            (c.x - p.x) >= 1.8 && (c.y - p.y).abs() <= c.line_height * 0.7
        }
        _ => false,
    };

    // 计算本次输入的真实新字符预算：
    // 普通英文单键最多只新增 1 个字符，绝不允许把前面已输入的字母混入本批次；
    // 只有空格/回车/中文选词数字上屏或 VK_PACKET 等才允许最多提取 3 字错峰。
    let ime_mode = if is_password {
        ImeMode::None
    } else {
        detect_ime_mode(fg_hwnd, ev.fg_tid, has_gui.then_some(&gui_info))
    };
    let single_key_budget = fallback_chars.len().clamp(1, MAX_CONCURRENT_GLYPHS);
    let is_digit_commit =
        ime_mode == ImeMode::CjkNative && fallback_chars.iter().any(|c| c.is_ascii_digit());
    let is_multi_commit =
        ev.payload == KeyPayload::SpaceOrCommit || ev.is_vk_packet || is_digit_commit;
    let max_new_chars = if is_multi_commit {
        MAX_CONCURRENT_GLYPHS
    } else {
        single_key_budget
    };

    // 2. 策略 A：非密码框且支持 UIA 文本范围 Diff（覆盖 Win11 记事本、VS Code、Edge/Chrome、Word 等）
    let mut uia_text_unchanged_pending = false;
    if !is_password {
        if let Some(elem) = focused_elem.as_ref() {
            if let Some((caret_range_opt, curr_tail)) =
                read_uia_caret_and_tail(uia, elem, TAIL_WINDOW_CHARS)
            {
                let prev_tail = session_same_hwnd
                    .filter(|s| s.has_uia_text)
                    .map(|s| s.prev_tail.as_slice())
                    .unwrap_or(&[]);

                let inserted_indices =
                    diff_tail_chars(prev_tail, &curr_tail, MAX_BULK_INSERT_CHARS + 1);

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
                            composition_anchor_caret: None,
                            updated_at: Instant::now(),
                        });
                        return ProbeOutcome::CancelAndDone;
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
                            composition_anchor_caret: None,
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
                            composition_anchor_caret: next_anchor,
                            updated_at: Instant::now(),
                        });
                        return ProbeOutcome::DoneNoOp;
                    }

                    if let Some(ref caret_range) = caret_range_opt {
                        let has_non_ascii = non_ws.iter().any(|(_, ch)| !ch.is_ascii());
                        let is_ime_commit = has_non_ascii
                            && (is_multi_commit
                                || existing_anchor.is_some()
                                || curr_tail.len() <= prev_tail.len()
                                || non_ws.len() > 1);
                        let raw_barrier = if is_ime_commit {
                            existing_anchor.or(prev_caret_opt)
                        } else {
                            prev_caret_opt
                        };
                        let active_barrier = match (curr_caret, raw_barrier) {
                            (Some(c), Some(b)) if is_caret_strictly_before(c, b) => None,
                            _ => raw_barrier,
                        };
                        let (batch, had_blocked_stale_rects, spanned_multiple_lines) =
                            build_uia_diff_batch(
                                caret_range,
                                &curr_tail,
                                &non_ws,
                                active_barrier,
                                curr_caret,
                                cfg,
                            );
                        if spanned_multiple_lines {
                            *session = Some(FocusSession {
                                hwnd: fg_hwnd.0 as isize,
                                prev_tail: curr_tail,
                                has_uia_text: true,
                                prev_caret: curr_caret,
                                composition_anchor_caret: None,
                                updated_at: Instant::now(),
                            });
                            return ProbeOutcome::CancelAndDone;
                        }
                        if !batch.is_empty() {
                            let effective_caret = reconcile_post_emit_caret(
                                curr_caret,
                                batch.last().map(|e| e.screen_rect),
                            );
                            *session = Some(FocusSession {
                                hwnd: fg_hwnd.0 as isize,
                                prev_tail: curr_tail,
                                has_uia_text: true,
                                prev_caret: effective_caret,
                                composition_anchor_caret: if is_ime_commit { None } else { next_anchor },
                                updated_at: Instant::now(),
                            });
                            return ProbeOutcome::Emit(OverlayCommand::SpawnBatch {
                                events: batch,
                                is_ime_commit,
                            });
                        }
                        if had_blocked_stale_rects && !is_final_attempt {
                            // 仅因 UIA 坐标尚停留在旧位置而被屏障拦截，保持 prev_tail 不变继续重试
                            return ProbeOutcome::Retry;
                        }
                    }
                    // 若有文本 Diff 变化但 UIA TextRange 矩形未给出，同步新文本基线后继续穿透至策略 B 抓屏
                    *session = Some(FocusSession {
                        hwnd: fg_hwnd.0 as isize,
                        prev_tail: curr_tail,
                        has_uia_text: true,
                        prev_caret: prev_caret_opt,
                        composition_anchor_caret: if is_inline_pinyin_key {
                            existing_anchor.or(prev_caret_opt)
                        } else {
                            existing_anchor
                        },
                        updated_at: Instant::now(),
                    });
                } else {
                    uia_text_unchanged_pending = true;
                }
            }
        }
    }

    // UIA 明确已读取文本但未产生任何新插入：
    // 若光标也未右移，非最后一轮继续等待异步渲染，最后一轮直接结束不再穿透到策略 C 抓旧字！
    if uia_text_unchanged_pending && !caret_advanced {
        return if is_final_attempt {
            ProbeOutcome::DoneNoOp
        } else {
            ProbeOutcome::Retry
        };
    }

    let is_cjk_pinyin_typing = ime_mode == ImeMode::CjkNative
        && !ev.is_vk_packet
        && ev.payload != KeyPayload::SpaceOrCommit
        && !fallback_chars.is_empty()
        && fallback_chars.iter().all(|c| is_pinyin_char(*c));
    let is_anchor_commit = existing_anchor.is_some()
        && ime_mode == ImeMode::CjkNative
        && (is_multi_commit
            || (!ev.is_vk_packet && fallback_chars.iter().any(|c| !is_pinyin_char(*c))));

    // 3. 策略 B 前光标位移不变量守卫（非 UIA 或密码框场景）：
    // 若同一行内光标未右移（例如 TSF 延迟或处于悬浮候选框组词中），检查是否为行内拼音缩窄/等宽上屏；否则绝不回溯抓取左侧旧字符。
    let mut inline_commit_anchor: Option<CaretRect> = None;
    if let (Some(prev_c), Some(curr_c)) = (prev_caret_opt, curr_caret) {
        let same_line = (curr_c.y - prev_c.y).abs() <= curr_c.line_height * 0.7;
        if same_line && curr_c.x <= prev_c.x + 1.5 {
            if is_anchor_commit || is_multi_commit {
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
                    update_session_caret(session, fg_hwnd, Some(curr_c), None);
                }
                return ProbeOutcome::DoneNoOp;
            }
        }
    }

    // 4. 策略 B：密码框（不读取明文！）或 Chromium MSAA / 无完整 UIA TextRange 应用
    //    依据光标水平位移区间 [anchor_x .. curr_x - 1] 直接从桌面截取已渲染字符/密文圆点并垂直投影切分
    if let Some(curr_c) = curr_caret {
        // 若存在行内组词锚点且本次发生拼音转中文上屏（含变宽上屏如 zg -> 中国），优先从组词起点全量提取汉字
        let wide_anchor = if is_anchor_commit {
            existing_anchor.filter(|anchor| {
                (curr_c.y - anchor.y).abs() <= curr_c.line_height * 0.7
                    && (curr_c.x - anchor.x) >= 2.5
            })
        } else {
            None
        };
        if let Some(anchor_c) = inline_commit_anchor.or(wide_anchor).or(prev_caret_opt) {
            let dx = curr_c.x - anchor_c.x;
            let same_line = (curr_c.y - anchor_c.y).abs() <= curr_c.line_height * 0.7;
            if same_line && dx > 360.0 {
                // 一次性位移过宽（例如大段粘贴），仅同步新光标位置并撤除活跃动画
                update_session_caret(session, fg_hwnd, Some(curr_c), None);
                return ProbeOutcome::CancelAndDone;
            }
            if same_line && dx >= 1.8 && dx <= 360.0 {
                if ev.payload == KeyPayload::SpaceOrCommit
                    && matches!(ime_mode, ImeMode::None | ImeMode::CjkEnglish)
                    && !ev.is_vk_packet
                {
                    update_session_caret(session, fg_hwnd, Some(curr_c), None);
                    return ProbeOutcome::DoneNoOp;
                }

                if is_cjk_pinyin_typing && !cfg.ime_show_pinyin {
                    update_session_caret(
                        session,
                        fg_hwnd,
                        Some(curr_c),
                        existing_anchor.or(Some(anchor_c)),
                    );
                    return ProbeOutcome::DoneNoOp;
                }

                let strip_right = curr_c.x.floor() as i32;
                let mut strip_left = (anchor_c.x.floor() as i32).min(strip_right - 1);
                let is_commit_mode = !is_cjk_pinyin_typing
                    && (is_anchor_commit
                        || (is_multi_commit
                            && ime_mode != ImeMode::None
                            && ime_mode != ImeMode::CjkEnglish));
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
                let cells = capture_and_segment_strip(
                    strip_rect,
                    curr_c.line_height,
                    effective_budget,
                    merge_gaps,
                    cfg.enable_bg_mask,
                );
                let min_valid_right = anchor_c.x.floor() as i32 + 1;
                let cells: Vec<_> = cells
                    .into_iter()
                    .filter(|c| c.screen_rect.right > min_valid_right)
                    .filter(|c| {
                        ev.payload != KeyPayload::SpaceOrCommit || c.screen_rect.width() >= 4
                    })
                    .collect();

                // 无论条带内是否有墨迹（如敲空格），始终推进 `prev_caret` 并清空组词锚点
                let next_anchor = if is_cjk_pinyin_typing {
                    existing_anchor.or(prev_caret_opt).or(Some(anchor_c))
                } else {
                    None
                };
                update_session_caret(session, fg_hwnd, Some(curr_c), next_anchor);
                if !cells.is_empty() {
                    let dpi = query_dpi_scale_at_point(curr_c.x as i32, curr_c.y as i32);
                    let batch = cells
                        .into_iter()
                        .enumerate()
                        .map(|(i, cell)| {
                            let fallback_ch = if is_password {
                                Some('•')
                            } else if is_commit_mode {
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
                                delay_ms: (i as u32) * cfg.stagger_ms,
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

    // 5. 策略 C：严格受几何不变量门控的冷启动首字/换行兜底（绝不重抓同行未前进光标左侧旧字）
    let is_char_payload = matches!(ev.payload, KeyPayload::Char(_)) || is_password;
    if !should_allow_strategy_c(
        is_final_attempt,
        is_char_payload,
        uia_text_unchanged_pending,
        prev_caret_opt,
        curr_caret,
        cfg.fallback_to_mouse,
    ) {
        return if is_final_attempt {
            ProbeOutcome::DoneNoOp
        } else {
            ProbeOutcome::Retry
        };
    }

    let fallback_pos = curr_caret.or_else(|| {
        focused_elem
            .as_ref()
            .and_then(try_uia_single_line_box_fallback)
            .or_else(|| {
                if cfg.fallback_to_mouse {
                    let mut pt = POINT::default();
                    // SAFETY: 读取全局鼠标位置。
                    if unsafe { GetCursorPos(&mut pt) }.is_ok() {
                        Some(CaretRect {
                            x: pt.x as f32,
                            y: pt.y as f32,
                            line_height: cfg.font_size.max(16.0),
                        })
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
    });

    if let Some(pos) = fallback_pos {
        let ch = if is_password {
            Some('•')
        } else {
            fallback_chars.last().copied()
        };
        if let Some(ch) = ch {
            if ime_mode == ImeMode::CjkNative
                && !ev.is_vk_packet
                && ev.payload != KeyPayload::SpaceOrCommit
                && is_pinyin_char(ch)
                && !cfg.ime_show_pinyin
            {
                update_session_caret(
                    session,
                    fg_hwnd,
                    curr_caret,
                    existing_anchor.or(prev_caret_opt),
                );
                return ProbeOutcome::DoneNoOp;
            }

            update_session_caret(session, fg_hwnd, curr_caret, None);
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
                if let Some(cell) = cells.into_iter().last() {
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

            return ProbeOutcome::Emit(OverlayCommand::SpawnBatch {
                events: vec![SpawnGlyphEvent {
                    screen_rect: guess_rect,
                    dpi_scale: dpi,
                    bg_color: (0, 0, 0),
                    use_bg_mask: false,
                    captured_glyph: None,
                    fallback_char: Some(ch),
                    fallback_fg_color: cfg.parse_primary_color(),
                    delay_ms: 0,
                }],
                is_ime_commit: false,
            });
        }
    }

    ProbeOutcome::DoneNoOp
}

fn update_session_caret(
    session: &mut Option<FocusSession>,
    fg_hwnd: HWND,
    caret: Option<CaretRect>,
    composition_anchor_caret: Option<CaretRect>,
) {
    if let Some(s) = session.as_mut() {
        if s.hwnd == fg_hwnd.0 as isize {
            s.prev_caret = caret;
            s.composition_anchor_caret = composition_anchor_caret;
            s.updated_at = Instant::now();
            return;
        }
    }
    *session = Some(FocusSession {
        hwnd: fg_hwnd.0 as isize,
        prev_tail: Vec::new(),
        has_uia_text: false,
        prev_caret: caret,
        composition_anchor_caret,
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
        for &step in &[max_chars as i32, 16, 4] {
            // SAFETY: 克隆零长度范围并将其起点向前回退 `step` 字符。
            if let Ok(cloned) = unsafe { caret_range.Clone() } {
                // SAFETY: 移动起点向前回退。
                let moved = unsafe {
                    cloned.MoveEndpointByUnit(
                        TextPatternRangeEndpoint_Start,
                        TextUnit_Character,
                        -step,
                    )
                }
                .unwrap_or(0);
                if moved != 0 {
                    // SAFETY: 读取最多 `max_chars * 2` UTF-16 长度的文本；返回 `BSTR` 离开作用域自动释放。
                    if let Ok(bstr) = unsafe { cloned.GetText((max_chars * 2) as i32) } {
                        let text = bstr.to_string();
                        if !text.is_empty() {
                            return Some((Some(caret_range), text.chars().collect()));
                        }
                    }
                }
            }
        }
        // `caret_range` 存在但文本尚为空（刚清空或新打开空输入框）：直接返回空切片，绝不混用 ValuePattern
        return Some((Some(caret_range), Vec::new()));
    }

    // 针对仅支持 ValuePattern 而不暴露 TextPattern2 的单行 Web/Omnibox 输入框
    read_uia_value_tail(elem, max_chars).map(|chars| (None, chars))
}

fn read_uia_value_tail(elem: &IUIAutomationElement, max_chars: usize) -> Option<Vec<char>> {
    // SAFETY: 在 MTA 线程只读查询 `ValuePattern`，绝不用于密码框（调用前已排除密码框）。
    let vp = unsafe { elem.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }.ok()?;
    // SAFETY: 读取 `CurrentValue` 字符串，`BSTR` 自动释放。
    let bstr = unsafe { vp.CurrentValue() }.ok()?;
    let text = bstr.to_string();
    let total = text.chars().count();
    let skip = total.saturating_sub(max_chars);
    Some(text.chars().skip(skip).collect())
}

fn obtain_uia_caret_range(
    uia: Option<&IUIAutomation>,
    elem: &IUIAutomationElement,
) -> Option<IUIAutomationTextRange> {
    if let Some(r) = obtain_uia_caret_range_on_elem(elem) {
        return Some(r);
    }

    // Chromium 网页富文本中 `GetFocusedElement` 有时落到内层子文本节点，向上查 1 层父元素兼容。
    if let Some(u) = uia {
        // SAFETY: 获取全局 `ControlViewWalker` 只读向上遍历父节点。
        if let Ok(walker) = unsafe { u.ControlViewWalker() } {
            if let Ok(parent) = unsafe { walker.GetParentElement(elem) } {
                return obtain_uia_caret_range_on_elem(&parent);
            }
        }
    }
    None
}

fn collapse_range_to_start_if_non_empty(range: &IUIAutomationTextRange) {
    // SAFETY: 仅只读查询 `GetText(1)`；若存在非空选区（如自动补全高亮或 IME 选区），克隆范围并将 End 折叠到 Start。
    if let Ok(bstr) = unsafe { range.GetText(1) } {
        if !bstr.is_empty() {
            if let Ok(cloned) = unsafe { range.Clone() } {
                let _ = unsafe {
                    range.MoveEndpointByRange(
                        TextPatternRangeEndpoint_End,
                        &cloned,
                        TextPatternRangeEndpoint_Start,
                    )
                };
            }
        }
    }
}

fn obtain_uia_caret_range_on_elem(elem: &IUIAutomationElement) -> Option<IUIAutomationTextRange> {
    // SAFETY: 优先 `TextPattern2::GetCaretRange`。
    if let Ok(tp2) = unsafe { elem.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id) }
    {
        let mut is_active = BOOL::default();
        // SAFETY: `is_active` 为有效栈指针。
        if let Ok(range) = unsafe { tp2.GetCaretRange(&mut is_active) } {
            collapse_range_to_start_if_non_empty(&range);
            return Some(range);
        }
    }

    // SAFETY: 次选 `TextPattern::GetSelection`。
    if let Ok(tp) = unsafe { elem.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
    {
        if let Ok(arr) = unsafe { tp.GetSelection() } {
            let len = unsafe { arr.Length() }.unwrap_or(0);
            if len > 0 {
                if let Ok(range) = unsafe { arr.GetElement(0) } {
                    collapse_range_to_start_if_non_empty(&range);
                    return Some(range);
                }
            }
        }
    }
    None
}

/// 利用 `caret_range` 向前回溯逐个获取新增字符的屏幕边界矩形并提取原生像素纹理，
/// 同时返回是否因命中二维几何屏障而拦截了滞后旧字符矩形，以及本次新增字符是否跨越多行。
fn build_uia_diff_batch(
    caret_range: &IUIAutomationTextRange,
    curr_tail: &[char],
    non_ws_inserted: &[(usize, char)],
    barrier_caret: Option<CaretRect>,
    curr_caret: Option<CaretRect>,
    cfg: &Config,
) -> (Vec<SpawnGlyphEvent>, bool, bool) {
    let tail_len = curr_tail.len();
    let mut results = Vec::with_capacity(non_ws_inserted.len());
    let mut had_blocked_stale_rects = false;

    // 先按距离末尾从近到远顺序测量，避免重复从起点线性扫描
    let mut ordered = non_ws_inserted.to_vec();
    ordered.sort_by(|a, b| b.0.cmp(&a.0));

    // SAFETY: 克隆两份边界游标，分别追踪字符右端点与左端点，一次从右到左扫描完所有新增字符。
    let Ok(cursor) = (unsafe { caret_range.Clone() }) else {
        return (results, false, false);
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
            let jump = (delta - 1) as i32;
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
                if let Some(mut rect) = query_text_range_screen_rect(&cursor) {
                    let dpi = query_dpi_scale_at_point(rect.left, rect.top);
                    // 最靠近闪烁光标的字符：右边界直接止步于光标左边缘 `c.x.floor()`，绝不额外多扣 2px 切掉窄字母 `j`/`l`
                    if steps_back == 1 {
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
                        }
                        if !clamped_by_caret && rect.width() > 6 {
                            rect.right -= 1;
                        }
                    }
                    if rect.right <= rect.left {
                        had_blocked_stale_rects = true;
                    } else if barrier_caret
                        .map(|barrier| is_rect_before_barrier(rect, barrier))
                        .unwrap_or(false)
                    {
                        had_blocked_stale_rects = true;
                    } else {
                        measured.push((idx, ch, rect, dpi));
                    }
                }
            }
            // SAFETY: 将 End 收拢到当前 Start，准备继续往左扫描。
            let _ = unsafe {
                cursor.MoveEndpointByUnit(TextPatternRangeEndpoint_End, TextUnit_Character, -1)
            };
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
            return (Vec::new(), false, true);
        }
    }

    // 恢复从左到右顺序分配 `delay_ms = i * cfg.stagger_ms`
    measured.sort_by_key(|item| item.0);
    for (i, (_, ch, rect, dpi)) in measured.into_iter().enumerate() {
        let delay_ms = (i as u32) * cfg.stagger_ms;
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

    (results, had_blocked_stale_rects, false)
}

fn query_text_range_screen_rect(range: &IUIAutomationTextRange) -> Option<ScreenRect> {
    // SAFETY: `GetBoundingRectangles` 分配的 `SAFEARRAY` 立即托管给 `OwnedSafeArray`。
    let raw_sa = unsafe { range.GetBoundingRectangles() }.ok()?;
    let sa = OwnedSafeArray::from_raw(raw_sa);
    let coords = sa.read_f64_vec().ok()?;
    if coords.len() < 4 {
        return None;
    }

    let mut last_valid: Option<ScreenRect> = None;
    for chunk in coords.chunks_exact(4) {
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
            || width > height * 2.2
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

/// 滑动窗口版字符级 Diff（支持普通追加、中间插入、中文拼音替换、满 40 字窗口左移/右移双向对齐、
/// 步长变化对齐，以及跨段落/占位符不相交文本防重放保护）。
///
/// 返回 `curr` 中所有属于本次新增部分的字符索引列表（按升序排列，最多截取最后 `max_stagger` 个）。
pub fn diff_tail_chars(prev: &[char], curr: &[char], max_stagger: usize) -> Vec<usize> {
    if curr.is_empty() || max_stagger == 0 || prev == curr {
        return Vec::new();
    }

    if prev.is_empty() {
        let start = curr.len().saturating_sub(1);
        return (start..curr.len()).collect();
    }

    // 候选方案 1：标准前后缀精确 Diff
    let mut prefix = 0;
    while prefix < prev.len() && prefix < curr.len() && prev[prefix] == curr[prefix] {
        prefix += 1;
    }
    let mut prev_end = prev.len();
    let mut curr_end = curr.len();
    while prev_end > prefix && curr_end > prefix && prev[prev_end - 1] == curr[curr_end - 1] {
        prev_end -= 1;
        curr_end -= 1;
    }
    let candidate_std: Option<Vec<usize>> = if curr_end > prefix {
        Some((prefix..curr_end).collect())
    } else {
        None
    };

    // 候选方案 2：双向滑动窗口平移对齐（覆盖窗口左移 p_pos > 0，以及拼音缩窄为汉字引起的窗口右移 c_pos > 0）
    let mut best_shift: Option<(usize, Vec<usize>)> = None;

    // 2a. 窗口左移（prev[p_pos..] 与 curr[0..] 的公共前缀）
    for p_pos in 1..prev.len() {
        let max_k = (prev.len() - p_pos).min(curr.len());
        if max_k < 2 {
            break;
        }
        let mut k = 0;
        while k < max_k && prev[p_pos + k] == curr[k] {
            k += 1;
        }
        if k >= 2 && k < curr.len() {
            let cand = (k..curr.len()).collect::<Vec<_>>();
            let replace = match &best_shift {
                None => true,
                Some((bk, bc)) => k > *bk || (k == *bk && cand.len() < bc.len()),
            };
            if replace {
                best_shift = Some((k, cand));
            }
        }
    }

    // 2b. 窗口右移（prev[0..] 与 curr[c_pos..] 的公共前缀，如满 40 字时 wo'men -> 我们 多露出左侧旧字）
    for c_pos in 1..curr.len() {
        let max_k = prev.len().min(curr.len() - c_pos);
        if max_k < 2 {
            break;
        }
        let mut k = 0;
        while k < max_k && prev[k] == curr[c_pos + k] {
            k += 1;
        }
        if k >= 2 && c_pos + k < curr.len() {
            let cand = ((c_pos + k)..curr.len()).collect::<Vec<_>>();
            let replace = match &best_shift {
                None => true,
                Some((bk, bc)) => k > *bk || (k == *bk && cand.len() < bc.len()),
            };
            if replace {
                best_shift = Some((k, cand));
            }
        }
    }

    let mut indices = match (candidate_std, best_shift) {
        (Some(std_idx), Some((shift_k, shift_idx))) => {
            if shift_k > prefix || (shift_k == prefix && shift_idx.len() < std_idx.len()) {
                shift_idx
            } else if prefix == 0 {
                let prev_all_pinyin_or_ws =
                    prev.iter().all(|c| is_pinyin_char(*c) || c.is_whitespace());
                if prev_all_pinyin_or_ws {
                    std_idx
                } else {
                    shift_idx
                }
            } else {
                std_idx
            }
        }
        (None, Some((_, shift_idx))) => shift_idx,
        (Some(std_idx), None) => {
            if prefix == 0 {
                let prev_all_pinyin_or_ws =
                    prev.iter().all(|c| is_pinyin_char(*c) || c.is_whitespace());
                if prev_all_pinyin_or_ws {
                    std_idx
                } else {
                    // 跨段落/占位符切换导致前后完全不相交，绝不重放整段旧汉字，最多取末尾 1 字
                    let start = curr.len().saturating_sub(1);
                    (start..curr.len()).collect()
                }
            } else {
                std_idx
            }
        }
        (None, None) => return Vec::new(),
    };

    if indices.len() > max_stagger {
        let drop_n = indices.len() - max_stagger;
        indices.drain(0..drop_n);
    }
    indices
}

fn locate_caret_rect(
    uia: Option<&IUIAutomation>,
    focused_elem: Option<&IUIAutomationElement>,
    fg_hwnd: HWND,
    gui_info: Option<&GUITHREADINFO>,
) -> Option<CaretRect> {
    // 1. 优先 MSAA `OBJID_CARET`（Edge / Chrome / Electron 网页输入框与 Omnibox 极速精确命中）
    if let Some(rect) = try_msaa_objid_caret(fg_hwnd, gui_info) {
        return Some(rect);
    }
    // 2. 次选 UIA TextPattern2::GetCaretRange / TextPattern::GetSelection
    if let Some(elem) = focused_elem {
        if let Some(rect) = try_uia_caret_only(uia, elem) {
            return Some(rect);
        }
    }
    // 3. Win32 原生 GetGUIThreadInfo
    if let Some(gi) = gui_info {
        if let Some(rect) = try_win32_gui_caret(gi) {
            return Some(rect);
        }
    }
    None
}

fn try_msaa_objid_caret(fg_hwnd: HWND, gui_info: Option<&GUITHREADINFO>) -> Option<CaretRect> {
    let mut candidates = [HWND::default(), fg_hwnd];
    if let Some(gi) = gui_info {
        candidates[0] = gi.hwndFocus;
    }

    for hwnd in candidates {
        if hwnd.0.is_null() {
            continue;
        }
        let mut raw_ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: `AccessibleObjectFromWindow(..., OBJID_CARET, &IAccessible::IID, ...)`
        // 在成功时返回一个已增加引用计数的 `IAccessible` COM 接口指针，立即使用 `from_raw` 托管释放。
        let hr = unsafe {
            AccessibleObjectFromWindow(hwnd, OBJID_CARET.0 as u32, &IAccessible::IID, &mut raw_ptr)
        };
        if hr.is_err() || raw_ptr.is_null() {
            continue;
        }
        // SAFETY: `raw_ptr` 非空且由 `AccessibleObjectFromWindow` 严格按 `IAccessible::IID` 返回。
        let acc = unsafe { IAccessible::from_raw(raw_ptr) };

        let mut left = 0i32;
        let mut top = 0i32;
        let mut width = 0i32;
        let mut height = 0i32;
        let var_self = VARIANT::from(CHILDID_SELF as i32);
        // SAFETY: 调用 `IAccessible::accLocation` 查询屏幕物理像素光标矩形。
        let loc_res = unsafe {
            acc.accLocation(&mut left, &mut top, &mut width, &mut height, &var_self)
        };
        if loc_res.is_ok() && (4..=240).contains(&height) && !(left == 0 && top == 0) {
            return Some(CaretRect {
                x: left as f32,
                y: top as f32,
                line_height: height as f32,
            });
        }
    }
    None
}

fn try_uia_caret_only(uia: Option<&IUIAutomation>, elem: &IUIAutomationElement) -> Option<CaretRect> {
    let range = obtain_uia_caret_range(uia, elem)?;
    if let Some(rect) = query_caret_point_from_range(&range, false) {
        return Some(rect);
    }
    // SAFETY: 光标位于行尾时克隆 range 并将起点回退 1 字符取右边缘。
    if let Ok(cloned) = unsafe { range.Clone() } {
        if unsafe {
            cloned.MoveEndpointByUnit(TextPatternRangeEndpoint_Start, TextUnit_Character, -1)
        }
        .unwrap_or(0)
            != 0
        {
            if let Some(rect) = query_caret_point_from_range(&cloned, true) {
                return Some(rect);
            }
        }
    }
    None
}

fn query_caret_point_from_range(
    range: &IUIAutomationTextRange,
    use_right_edge: bool,
) -> Option<CaretRect> {
    // SAFETY: `GetBoundingRectangles` 返回的 `SAFEARRAY` 交由 `OwnedSafeArray` 托管释放。
    let raw_sa = unsafe { range.GetBoundingRectangles() }.ok()?;
    let sa = OwnedSafeArray::from_raw(raw_sa);
    let coords = sa.read_f64_vec().ok()?;
    if coords.len() < 4 {
        return None;
    }
    let mut last_valid: Option<CaretRect> = None;
    for chunk in coords.chunks_exact(4) {
        let left = chunk[0] as f32;
        let top = chunk[1] as f32;
        let width = chunk[2] as f32;
        let height = chunk[3] as f32;
        if !left.is_finite()
            || !top.is_finite()
            || !width.is_finite()
            || !height.is_finite()
            || height <= 1.0
            || height > 240.0
        {
            continue;
        }
        if left.abs() < 0.5 && top.abs() < 0.5 && width.abs() < 0.5 {
            continue;
        }
        last_valid = Some(CaretRect {
            x: if use_right_edge {
                left + width.max(0.0)
            } else {
                left
            },
            y: top,
            line_height: height,
        });
    }
    last_valid
}

fn try_win32_gui_caret(gi: &GUITHREADINFO) -> Option<CaretRect> {
    let hwnd_caret = gi.hwndCaret;
    if hwnd_caret.0.is_null() {
        return None;
    }
    let rc = gi.rcCaret;
    let height = (rc.bottom - rc.top) as f32;
    if height <= 1.0 || height > 240.0 {
        return None;
    }
    let mut pt = POINT {
        x: rc.left,
        y: rc.top,
    };
    // SAFETY: 将控件客户区光标坐标转换为物理屏幕坐标。
    if !unsafe { ClientToScreen(hwnd_caret, &mut pt) }.as_bool() {
        return None;
    }
    if pt.x == 0 && pt.y == 0 {
        return None;
    }
    Some(CaretRect {
        x: pt.x as f32,
        y: pt.y as f32,
        line_height: height,
    })
}

fn try_uia_single_line_box_fallback(elem: &IUIAutomationElement) -> Option<CaretRect> {
    // SAFETY: 读取控件类型，仅对明确的单行编辑框做兜底。
    let ctrl_type = unsafe { elem.CurrentControlType() }.ok()?;
    if ctrl_type != UIA_EditControlTypeId && ctrl_type != UIA_ComboBoxControlTypeId {
        return None;
    }
    // SAFETY: 读取边界矩形。
    let rect = unsafe { elem.CurrentBoundingRectangle() }.ok()?;
    let h = (rect.bottom - rect.top) as f32;
    let w = (rect.right - rect.left) as f32;
    if (14.0..=64.0).contains(&h) && w >= 24.0 {
        return Some(CaretRect {
            x: rect.left as f32 + (w * 0.18).min(48.0),
            y: rect.top as f32 + (h - 20.0).max(0.0) * 0.5,
            line_height: h.min(28.0),
        });
    }
    None
}

fn is_window_blocked(
    fg_hwnd: HWND,
    self_pid: u32,
    cfg: &Config,
    cache: &mut Option<ProcessCheckCache>,
) -> bool {
    let hwnd_key = fg_hwnd.0 as isize;
    if let Some(c) = cache.as_ref() {
        if c.hwnd == hwnd_key && c.checked_at.elapsed() < Duration::from_millis(400) {
            return c.blocked;
        }
    }

    let mut pid: u32 = 0;
    // SAFETY: 查询窗口所属 PID。
    unsafe {
        GetWindowThreadProcessId(fg_hwnd, Some(&mut pid));
    }

    let mut blocked = pid == 0 || pid == self_pid;
    if !blocked {
        if let Some(exe) = query_process_name_lower(pid) {
            if cfg.is_process_blacklisted(&exe) {
                blocked = true;
            }
        }
    }
    if !blocked && cfg.auto_disable_fullscreen && is_window_fullscreen(fg_hwnd) {
        blocked = true;
    }

    *cache = Some(ProcessCheckCache {
        hwnd: hwnd_key,
        checked_at: Instant::now(),
        blocked,
    });
    blocked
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

    // 带有标准标题栏（`WS_CAPTION`）或处于常规最大化状态的带可调边框桌面应用
    // （如最大化 Edge / Chrome / VS Code）绝不能被误杀为全屏游戏。
    // SAFETY: 读取窗口样式与最大化标志属于无副作用的只读查询。
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    if (style & WS_CAPTION.0) != 0 {
        return false;
    }
    // SAFETY: 检查常规最大化状态。
    if unsafe { IsZoomed(hwnd) }.as_bool() && (style & WS_THICKFRAME.0) != 0 {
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
        if !hwnd.0.is_null() {
            // SAFETY: 读取窗口样式检查 `ES_PASSWORD`。
            let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) };
            if (style & ES_PASSWORD_STYLE) != 0 {
                return true;
            }
        }
    }
    false
}

pub(crate) fn classify_ime_mode(
    primary_lang: usize,
    open_status: Option<usize>,
    conv_mode: Option<usize>,
) -> ImeMode {
    if !matches!(primary_lang, 0x04 | 0x11 | 0x12) {
        return ImeMode::None;
    }

    if let Some(open) = open_status {
        if open != 0 {
            if let Some(conv) = conv_mode {
                return if (conv & IME_CMODE_NATIVE_BIT) != 0 {
                    ImeMode::CjkNative
                } else {
                    ImeMode::CjkEnglish
                };
            }
            return ImeMode::CjkNative;
        }
    }

    if let Some(conv) = conv_mode {
        if (conv & IME_CMODE_NATIVE_BIT) != 0 {
            return ImeMode::CjkNative;
        }
    }

    ImeMode::CjkUnknown
}

fn send_ime_control_query(ime_hwnd: HWND, wparam: WPARAM) -> Option<usize> {
    let mut result: usize = 0;
    // SAFETY: 带 15ms 超时发送 `WM_IME_CONTROL`，防止卡顿窗口阻塞定位线程。
    let sent = unsafe {
        SendMessageTimeoutW(
            ime_hwnd,
            WM_IME_CONTROL,
            wparam,
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            15,
            Some(&mut result),
        )
    };
    if sent.0 != 0 {
        Some(result)
    } else {
        None
    }
}

fn detect_ime_mode(fg_hwnd: HWND, fg_tid: u32, gui_info: Option<&GUITHREADINFO>) -> ImeMode {
    // SAFETY: 读取前景线程当前活动键盘布局句柄 `HKL`，无阻塞无副作用。
    let hkl = unsafe { GetKeyboardLayout(fg_tid) };
    let primary_lang = (hkl.0 as usize) & 0x03FF;
    if !matches!(primary_lang, 0x04 | 0x11 | 0x12) {
        return ImeMode::None;
    }

    let mut target_hwnds = [HWND::default(), fg_hwnd];
    if let Some(gi) = gui_info {
        target_hwnds[0] = gi.hwndFocus;
    }

    let mut ime_hwnd = HWND::default();
    let mut prev_checked = HWND::default();
    for hwnd in target_hwnds {
        if hwnd.0.is_null() || hwnd == prev_checked {
            continue;
        }
        prev_checked = hwnd;
        // SAFETY: 查询窗口关联的默认 IME 窗口句柄。
        let candidate = unsafe { ImmGetDefaultIMEWnd(hwnd) };
        if !candidate.0.is_null() {
            ime_hwnd = candidate;
            break;
        }
    }

    if ime_hwnd.0.is_null() {
        return ImeMode::CjkUnknown;
    }

    let open_status = send_ime_control_query(ime_hwnd, IMC_GETOPENSTATUS_WPARAM);
    let conv_mode = send_ime_control_query(ime_hwnd, IMC_GETCONVERSIONMODE_WPARAM);
    classify_ime_mode(primary_lang, open_status, conv_mode)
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

        assert!(!should_allow_strategy_c(true, true, false, Some(p), Some(same_x), false));
        assert!(!should_allow_strategy_c(true, true, false, Some(p), Some(moved_left), false));
        assert!(!should_allow_strategy_c(false, true, false, Some(p), Some(next_line), false));
        assert!(!should_allow_strategy_c(true, true, true, Some(p), Some(next_line), false));
        // 换行绝不再触发策略 C 兜底
        assert!(!should_allow_strategy_c(true, true, false, Some(p), Some(next_line), false));
        assert!(should_allow_strategy_c(true, true, false, None, Some(same_x), false));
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
}
