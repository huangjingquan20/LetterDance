use super::*;
pub(super) fn entry_bounds(elem: &IUIAutomationElement) -> Option<ScreenRect> {
    // SAFETY: 仅读取当前焦点控件的类型和物理坐标。
    if unsafe { elem.CurrentControlType() }.ok()? != UIA_EditControlTypeId
        || !unsafe { elem.CurrentHasKeyboardFocus() }.ok()?.as_bool()
        || unsafe { elem.CurrentIsOffscreen() }.ok()?.as_bool()
    {
        return None;
    }
    let r = unsafe { elem.CurrentBoundingRectangle() }.ok()?;
    if r.right - r.left < 40 || !(16..=160).contains(&(r.bottom - r.top)) {
        return None;
    }
    Some(ScreenRect {
        left: r.left,
        top: r.top,
        right: r.right.min(r.left + 192),
        bottom: r.bottom,
    })
}

pub(super) fn entry_frame(
    hwnd: HWND,
    elem: &IUIAutomationElement,
    previous: Option<&(ScreenRect, RawBgraImage)>,
) -> Option<(ScreenRect, RawBgraImage, Option<CaretRect>)> {
    use crate::capture::{inspect_empty_entry, EntryFrame};
    let rect = entry_bounds(elem)?;
    // 光标前没有文字不代表整个文档为空。
    let empty = unsafe { elem.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
        .and_then(|pat| unsafe { pat.DocumentRange() })
        .map(|range| is_insertion_point(&range))
        .or_else(|_| {
            unsafe { elem.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
                .and_then(|p| unsafe { p.CurrentValue() })
                .map(|v| v.is_empty())
        });
    if empty != Ok(true) {
        return None;
    }
    if !visible_point(hwnd, rect.left + 2, rect.top.midpoint(rect.bottom)) {
        return None;
    }
    let img = capture_screen_bgra(rect)?;
    let frame = match previous {
        Some((r, before)) if *r == rect => {
            crate::capture::inspect_entry_changes(&img, Some(before))
        }
        _ => inspect_empty_entry(&img),
    };
    let caret = match frame {
        EntryFrame::Other | EntryFrame::Blank => None,
        EntryFrame::Caret(bar) => Some(CaretRect {
            x: (rect.left + bar.left) as f32,
            y: (rect.top + bar.top) as f32,
            line_height: (bar.bottom - bar.top) as f32,
        }),
    };
    if debug_log::is_enabled() {
        debug_log::log_event("CARET", &format!("entry={caret:?}"));
    }
    Some((rect, img, caret))
}
