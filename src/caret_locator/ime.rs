use super::*;
use windows::Win32::UI::Accessibility::{IUIAutomationTextEditPattern, UIA_TextEditPatternId};

/// 仅用编辑控件公开的活动组词范围判断预编辑状态。候选窗的位置不能证明插入点。
pub(super) fn active_composition(elem: &IUIAutomationElement) -> Option<ScreenRect> {
    // SAFETY: 调用前已排除密码框，只读取本次组合的几何范围。
    if !unsafe { elem.CurrentHasKeyboardFocus() }.ok()?.as_bool() {
        return None;
    }
    let pattern =
        unsafe { elem.GetCurrentPatternAs::<IUIAutomationTextEditPattern>(UIA_TextEditPatternId) }
            .ok()?;
    let range = unsafe { pattern.GetActiveComposition() }.ok()?;
    let r = query_text_range_screen_rect(&range, true)?;
    let b = element_bounds(elem)?;
    (r.left < b.right && r.right > b.left && r.top < b.bottom && r.bottom > b.top).then_some(r)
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

pub(super) fn query_window_message(hwnd: HWND, message: u32, wparam: WPARAM) -> Option<usize> {
    let mut result: usize = 0;
    // 密码查询必须成功才允许采样。WinForms 正处理输入法消息时可能跨越多个帧。
    let timeout = if message == windows::Win32::UI::Controls::EM_GETPASSWORDCHAR { 60 } else { 15 };
    // SAFETY: 只发送无指针的查询消息，限制等待时间以免阻塞定位线程。
    let sent = unsafe {
        SendMessageTimeoutW(
            hwnd,
            message,
            wparam,
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            timeout,
            Some(&mut result),
        )
    };
    if sent.0 != 0 {
        Some(result)
    } else {
        None
    }
}

pub(super) fn detect_ime_mode(
    fg_hwnd: HWND,
    fg_tid: u32,
    gui_info: Option<&GUITHREADINFO>,
) -> ImeMode {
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

    let open_status = query_window_message(ime_hwnd, WM_IME_CONTROL, IMC_GETOPENSTATUS_WPARAM);
    let conv_mode = query_window_message(ime_hwnd, WM_IME_CONTROL, IMC_GETCONVERSIONMODE_WPARAM);
    classify_ime_mode(primary_lang, open_status, conv_mode)
}
