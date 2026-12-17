use super::*;
pub(super) fn win32_screen_caret(gi: &GUITHREADINFO) -> Option<(CaretRect, bool)> {
    let hwnd_caret = gi.hwndCaret;
    if hwnd_caret.0.is_null() {
        return None;
    }
    let rc = gi.rcCaret;
    let height = (rc.bottom - rc.top) as f32;
    if height <= 1.0 || height > 240.0 {
        return None;
    }
    let mut pt = POINT::default();
    // SAFETY: 将控件客户区光标坐标转换为物理屏幕坐标。
    if !unsafe { ClientToScreen(hwnd_caret, &mut pt) }.as_bool() {
        return None;
    }
    // rcCaret 使用目标窗口的逻辑单位，客户区原点已由本进程转换到物理屏幕坐标。
    // SAFETY: 仅读取光标所属窗口及其所在显示器的 DPI，查询失败时保持原单位。
    let window_dpi = unsafe { GetDpiForWindow(hwnd_caret) };
    let monitor = unsafe { MonitorFromWindow(hwnd_caret, MONITOR_DEFAULTTONEAREST) };
    let (mut dpi_x, mut dpi_y) = (0, 0);
    let scale = if window_dpi > 0
        && unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok()
        && dpi_x > 0
    {
        dpi_x as f32 / window_dpi as f32
    } else {
        1.0
    };
    let caret = CaretRect {
        x: pt.x as f32 + (rc.left as f32 * scale).round(),
        y: pt.y as f32 + (rc.top as f32 * scale).round(),
        line_height: (height * scale).round(),
    };
    if caret.x == 0.0 && caret.y == 0.0 {
        return None;
    }
    Some((caret, scale != 1.0))
}
