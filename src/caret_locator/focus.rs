use super::*;
use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, WindowFromPoint, GA_ROOT};

/// 焦点窗口即使被置顶窗口遮挡，仍可能给出有效坐标。
pub(super) fn visible_point(hwnd: HWND, x: i32, y: i32) -> bool {
    // SAFETY: 仅读取物理坐标处的窗口和根窗口，兼容焦点落在子窗口的情况。
    unsafe {
        let hit = WindowFromPoint(POINT { x, y });
        let root = GetAncestor(hwnd, GA_ROOT);
        !root.0.is_null() && !hit.0.is_null() && GetAncestor(hit, GA_ROOT) == root
    }
}

/// 输入面板的透明边缘也会命中 WindowFromPoint。只接受已经由编辑器
/// 定位的预编辑行，且该行紧邻的像素仍须命中原窗口。绝不采用面板坐标。
pub(super) fn visible_preedit(hwnd: HWND, x: i32, y: i32, height: i32) -> bool {
    if visible_point(hwnd, x, y) {
        return true;
    }
    let mut pid = 0;
    // SAFETY: 仅查询命中窗口所属进程。
    unsafe {
        GetWindowThreadProcessId(WindowFromPoint(POINT { x, y }), Some(&mut pid));
    }
    let pad = (height / 2 + 5).clamp(6, 40);
    query_process_name_lower(pid).as_deref() == Some("textinputhost.exe")
        && (visible_point(hwnd, x, y - pad) || visible_point(hwnd, x, y + pad))
}

pub(super) struct FocusOwner {
    pub(super) hwnd: HWND,
    tid: u32,
    focus: HWND,
    element: Option<IUIAutomationElement>,
    bounds: ScreenRect,
}

pub(super) fn element_bounds(elem: &IUIAutomationElement) -> Option<ScreenRect> {
    // SAFETY: UIA 只读查询在定位线程的 MTA 中执行。
    if unsafe { elem.CurrentIsOffscreen() }.is_ok_and(|v| v.as_bool()) {
        return None;
    }
    let r = unsafe { elem.CurrentBoundingRectangle() }.ok()?;
    (r.right > r.left && r.bottom > r.top).then_some(ScreenRect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    })
}

impl FocusOwner {
    pub(super) fn read(uia: Option<&IUIAutomation>, hwnd: HWND, tid: u32) -> Option<Self> {
        // SAFETY: 不更改焦点，仅读取当前前台窗口及其焦点。
        if unsafe { GetForegroundWindow() } != hwnd {
            return None;
        }
        let info = gui_thread_info(tid)?;
        if info.hwndFocus.0.is_null() {
            return None;
        }
        let element = uia.and_then(|u| unsafe { u.GetFocusedElement() }.ok());
        let bounds = element
            .as_ref()
            .and_then(element_bounds)
            .or_else(|| native_bounds(&info))?;
        Some(Self {
            hwnd,
            tid,
            focus: info.hwndFocus,
            element,
            bounds,
        })
    }

    pub(super) fn contains_batch(&self, command: &OverlayCommand, preedit: bool) -> bool {
        match command {
            OverlayCommand::CancelAll => true,
            OverlayCommand::SpawnBatch { events, .. } => {
                !events.is_empty()
                    && events.iter().all(|e| {
                        let r = e.screen_rect;
                        let x = r.left.midpoint(r.right);
                        let y = r.top.midpoint(r.bottom);
                        glyph_in_editor(r, self.bounds)
                            && if preedit {
                                visible_preedit(self.hwnd, x, y, r.height())
                            } else {
                                visible_point(self.hwnd, x, y)
                            }
                    })
            }
        }
    }

    pub(super) fn current(&self, uia: Option<&IUIAutomation>) -> bool {
        let Some(now) = Self::read(uia, self.hwnd, self.tid) else {
            return false;
        };
        if self.focus != now.focus || self.bounds != now.bounds {
            return false;
        }
        match (uia, &self.element, &now.element) {
            (_, None, None) => true,
            (Some(u), Some(a), Some(b)) => {
                unsafe { u.CompareElements(a, b) }.is_ok_and(|v| v.as_bool())
            }
            _ => false,
        }
    }
}
pub(super) fn caret_in_editor(c: CaretRect, bounds: ScreenRect) -> bool {
    c.x >= bounds.left as f32 - 2.0
        && c.x <= bounds.right as f32 + 2.0
        && c.y < bounds.bottom as f32
        && c.y + c.line_height > bounds.top as f32
}

pub(super) fn native_bounds(info: &GUITHREADINFO) -> Option<ScreenRect> {
    if info.hwndFocus.0.is_null() {
        return None;
    }
    let mut rect = Default::default();
    unsafe { GetWindowRect(info.hwndFocus, &mut rect) }.ok()?;
    Some(ScreenRect {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    })
}

fn glyph_in_editor(r: ScreenRect, b: ScreenRect) -> bool {
    // 允许字形上下留白越界，但字形中心必须落在焦点区域内。
    r.left < r.right
        && r.top < r.bottom
        && (b.left..b.right).contains(&r.left.midpoint(r.right))
        && (b.top..b.bottom).contains(&r.top.midpoint(r.bottom))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accept_glyphs_inside_focused_editor() {
        let b = ScreenRect {
            left: -600,
            right: -200,
            top: 20,
            bottom: 60,
        };
        let glyph = ScreenRect {
            left: -598,
            right: -580,
            top: 18,
            bottom: 62,
        };
        assert!(glyph_in_editor(glyph, b));
        assert!(!glyph_in_editor(
            ScreenRect {
                top: 61,
                bottom: 90,
                ..glyph
            },
            b
        ));
        assert!(!glyph_in_editor(
            ScreenRect {
                left: -150,
                right: -130,
                ..glyph
            },
            b
        ));
        assert!(!glyph_in_editor(
            ScreenRect {
                left: -580,
                ..glyph
            },
            b
        ));
    }
}
