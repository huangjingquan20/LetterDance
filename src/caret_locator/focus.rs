use super::*;
use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, WindowFromPoint, GA_ROOT};

fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 96];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid
}

fn dwm_cloaked(hwnd: HWND) -> u32 {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    let mut cloaked = 0u32;
    let ok = unsafe {
        DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), 4).is_ok()
    };
    if ok { cloaked } else { 0 }
}

#[derive(Debug, Clone, Copy)]
struct OcclusionProps<'a> {
    pid: u32,
    fg_pid: u32,
    self_pid: u32,
    cloaked: u32,
    ex_style: u32,
    lwa: Option<(u8, u32)>,
    proc_lower: Option<&'a str>,
    class_name: &'a str,
    title_empty: bool,
}

fn is_ignorable_occlusion_props(p: OcclusionProps<'_>) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        LWA_ALPHA, LWA_COLORKEY, WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TRANSPARENT,
    };
    if p.cloaked != 0 {
        return true;
    }
    if p.pid == p.self_pid && (p.ex_style & WS_EX_TRANSPARENT.0) != 0 {
        return true;
    }
    if (p.ex_style & WS_EX_LAYERED.0) != 0 {
        if (p.ex_style & WS_EX_TRANSPARENT.0) != 0 {
            return true;
        }
        // Windows 11 TextInputHost 动态子窗 0x105C4 返回 lwa=True, alpha=0, flags=0x0；
        // 同时兼容标准 LWA_ALPHA 且 alpha==0，但避免误放行仅设置 LWA_COLORKEY 的不透明窗口。
        if let Some((alpha, flags)) = p.lwa {
            let color_key_only = (flags & LWA_COLORKEY.0) != 0 && (flags & LWA_ALPHA.0) == 0;
            if alpha == 0 && !color_key_only {
                return true;
            }
        }
    }
    if matches!(
        p.proc_lower,
        Some("textinputhost.exe" | "chsime.exe" | "tabtip.exe")
    ) {
        return true;
    }
    if matches!(
        p.class_name,
        "MSCTFIME Composition"
            | "MSCTFIME UI"
            | "IME"
            | "ApplicationFrameInputSinkWindow"
            | "ApplicationFrameTitleBarWindow"
            | "ThumbnailDeviceHelperWnd"
            | "EdgeUiInputTopWndClass"
    ) {
        return true;
    }
    if p.class_name == "ApplicationFrameWindow"
        && (p.ex_style & WS_EX_NOREDIRECTIONBITMAP.0) != 0
        && p.title_empty
        && p.pid != p.fg_pid
    {
        return true;
    }
    false
}

fn is_ignorable_occlusion_hwnd(hwnd: HWND, fg_root: HWND) -> bool {
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetLayeredWindowAttributes, GetWindowTextLengthW, GWL_EXSTYLE, LAYERED_WINDOW_ATTRIBUTES_FLAGS,
        WS_EX_LAYERED,
    };
    let pid = window_pid(hwnd);
    let fg_pid = window_pid(fg_root);
    let self_pid = unsafe { GetCurrentProcessId() };
    let cloaked = dwm_cloaked(hwnd);
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    let lwa = if (ex_style & WS_EX_LAYERED.0) != 0 {
        let mut cr_key = COLORREF(0);
        let mut alpha = 0u8;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        unsafe {
            GetLayeredWindowAttributes(hwnd, Some(&mut cr_key), Some(&mut alpha), Some(&mut flags))
                .ok()
                .map(|_| (alpha, flags.0))
        }
    } else {
        None
    };
    let proc_lower = query_process_name_lower(pid);
    let class_name = window_class_name(hwnd);
    let title_empty = unsafe { GetWindowTextLengthW(hwnd) } == 0;
    is_ignorable_occlusion_props(OcclusionProps {
        pid,
        fg_pid,
        self_pid,
        cloaked,
        ex_style,
        lwa,
        proc_lower: proc_lower.as_deref(),
        class_name: &class_name,
        title_empty,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PointVisibility {
    Visible,
    Occluded(HWND),
    Invalid,
}

fn walk_z_order_to_root(start: HWND, root: HWND, x: i32, y: i32, include_start: bool) -> Option<PointVisibility> {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindow, IsWindowVisible, GW_HWNDNEXT};
    let mut layer = start;
    if !include_start {
        layer = unsafe { GetWindow(layer, GW_HWNDNEXT) }.ok()?;
    }
    for _ in 0..4096 {
        if layer.0.is_null() {
            return None;
        }
        if layer == root {
            return Some(PointVisibility::Visible);
        }
        let mut r = RECT::default();
        if unsafe { IsWindowVisible(layer) }.as_bool()
            && unsafe { GetWindowRect(layer, &mut r) }.is_ok()
            && (r.left..r.right).contains(&x)
            && (r.top..r.bottom).contains(&y)
            && !is_ignorable_occlusion_hwnd(layer, root)
        {
            return Some(PointVisibility::Occluded(layer));
        }
        let Ok(next) = (unsafe { GetWindow(layer, GW_HWNDNEXT) }) else {
            return None;
        };
        layer = next;
    }
    None
}

// 系统输入面板可覆盖整屏，子窗口与根窗口甚至属于不同进程。
// 只略过确认的透明/输入法/壳层，仍严格检查其与前台之间的真实业务遮挡窗口。
pub(super) fn check_point_visibility(hwnd: HWND, x: i32, y: i32) -> PointVisibility {
    use windows::Win32::UI::WindowsAndMessaging::GetTopWindow;
    // SAFETY: 只读查询窗口层次，句柄失效或层次异常时拒绝绘制。
    unsafe {
        let hit = WindowFromPoint(POINT { x, y });
        let root = GetAncestor(hwnd, GA_ROOT);
        if root.0.is_null() || hit.0.is_null() {
            return PointVisibility::Invalid;
        }
        let layer = GetAncestor(hit, GA_ROOT);
        if layer == root {
            return PointVisibility::Visible;
        }
        if GetForegroundWindow() != hwnd {
            return PointVisibility::Invalid;
        }
        if !is_ignorable_occlusion_hwnd(hit, root) && !is_ignorable_occlusion_hwnd(layer, root) {
            return PointVisibility::Occluded(hit);
        }
        let mut editor = RECT::default();
        if GetWindowRect(root, &mut editor).is_err()
            || !(editor.left..editor.right).contains(&x)
            || !(editor.top..editor.bottom).contains(&y)
        {
            return PointVisibility::Invalid;
        }
        if let Some(res) = walk_z_order_to_root(layer, root, x, y, false) {
            return res;
        }
        // 若命中层位于独立 Z-band 导致 GW_HWNDNEXT 未走到 root，回退自顶向下扫描全部顶层窗口。
        if let Ok(top) = GetTopWindow(None) {
            if let Some(res) = walk_z_order_to_root(top, root, x, y, true) {
                return res;
            }
        }
        PointVisibility::Occluded(hit)
    }
}

pub(super) fn log_occlusion_if_enabled(blocker: HWND) {
    if !debug_log::is_enabled() || blocker.0.is_null() {
        return;
    }
    let pid = window_pid(blocker);
    let proc = query_process_name_lower(pid).unwrap_or_else(|| "unknown".to_string());
    let cls = window_class_name(blocker);
    let root = unsafe { GetAncestor(blocker, GA_ROOT) };
    let cloaked = dwm_cloaked(blocker);
    debug_log::log_event(
        "FILTER",
        &format!(
            "reason=occluded_by proc={proc} cls={cls} hwnd=0x{:x} root=0x{:x} cloaked={cloaked}",
            blocker.0 as isize, root.0 as isize
        ),
    );
}

pub(super) fn visible_point(hwnd: HWND, x: i32, y: i32) -> bool {
    check_point_visibility(hwnd, x, y) == PointVisibility::Visible
}

/// Qt 有时只返回顶层 Pane。让窗口初始化无障碍提供程序，
/// 并且仅接受具有键盘焦点的真实 Edit，不按聊天窗口尺寸猜测编辑区。
pub(super) fn focused_editor(
    uia: Option<&IUIAutomation>,
    hwnd: HWND,
) -> Option<IUIAutomationElement> {
    use windows::Win32::UI::Accessibility::{
        TreeScope_Descendants, UIA_ControlTypePropertyId, UIA_HasKeyboardFocusPropertyId,
    };
    let u = uia?;
    let current = unsafe { u.GetFocusedElement() }.ok();
    let mut buf = [0; 96];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if !buf[..n as usize].starts_with(&[b'Q' as u16, b't' as u16])
        || current.as_ref().is_some_and(|e| unsafe {
            e.CurrentControlType().ok() == Some(UIA_EditControlTypeId)
                || e.CurrentIsPassword().is_ok_and(|p| p.as_bool())
        })
        || query_process_name_lower(window_pid(hwnd)).as_deref() != Some("weixin.exe")
    {
        return current;
    }
    // 仍然逐次查询系统焦点。对不暴露编辑节点的自绘 Qt 窗口缓存 1s 负结果，避免高频深层遍历拖慢队列。
    thread_local! {
        static LAST_MISS: std::cell::Cell<Option<(isize, Instant)>> = const { std::cell::Cell::new(None) };
    }
    let id = hwnd.0 as isize;
    if LAST_MISS
        .get()
        .is_some_and(|(last, when)| last == id && when.elapsed() < Duration::from_millis(1000))
    {
        return current;
    }
    // SAFETY: 仅在当前前台微信窗口内按焦点和控件类型查找，不枚举消息内容。
    let recovered = (|| unsafe {
        let root = u.ElementFromHandle(hwnd).ok()?;
        let focus = u
            .CreatePropertyCondition(UIA_HasKeyboardFocusPropertyId, &VARIANT::from(true))
            .ok()?;
        let edit = u
            .CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &VARIANT::from(UIA_EditControlTypeId.0),
            )
            .ok()?;
        let both = u.CreateAndCondition(&focus, &edit).ok()?;
        let e = root.FindFirst(TreeScope_Descendants, &both).ok()?;
        (GetForegroundWindow() == hwnd
            && e.CurrentHasKeyboardFocus().ok()?.as_bool()
            && e.CurrentProcessId().ok()? as u32 == window_pid(hwnd))
        .then_some(e)
    })();
    if recovered.is_none() {
        LAST_MISS.set(Some((id, Instant::now())));
    }
    if debug_log::is_enabled() {
        debug_log::log_event("FOCUS", &format!("qt_edit_found={}", recovered.is_some()));
    }
    recovered.or(current)
}

pub(super) struct FocusOwner {
    pub(super) hwnd: HWND,
    tid: u32,
    focus: HWND,
    pub(super) element: Option<IUIAutomationElement>,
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
        let element = focused_editor(uia, hwnd);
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

    pub(super) fn has_composition(&self) -> bool {
        self.element.as_ref().is_some_and(|e| {
            unsafe { e.CurrentIsPassword() }.is_ok_and(|v| !v.as_bool())
                && active_composition(e).is_some()
        })
    }

    pub(super) fn contains_batch(&self, command: &OverlayCommand) -> bool {
        match command {
            OverlayCommand::CancelAll => true,
            OverlayCommand::SpawnBatch { events, .. } => {
                !events.is_empty()
                    && events.iter().all(|e| {
                        let r = e.screen_rect;
                        let x = r.left.midpoint(r.right);
                        let y = r.top.midpoint(r.bottom);
                        glyph_in_editor(r, self.bounds) && visible_point(self.hwnd, x, y)
                    })
            }
        }
    }

    pub(super) fn matches_snapshot(&self, uia: Option<&IUIAutomation>, now: &Self) -> bool {
        if self.hwnd != now.hwnd || self.focus != now.focus || self.bounds != now.bounds {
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

    pub(super) fn current(&self, uia: Option<&IUIAutomation>) -> bool {
        let Some(now) = Self::read(uia, self.hwnd, self.tid) else {
            return false;
        };
        self.matches_snapshot(uia, &now)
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
    use windows::Win32::UI::WindowsAndMessaging::{
        LWA_ALPHA, LWA_COLORKEY, WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TRANSPARENT,
    };

    #[test]
    fn occlusion_props_skip_textinputhost_and_ime_but_keep_real_windows() {
        let base = OcclusionProps {
            pid: 25456,
            fg_pid: 1000,
            self_pid: 9999,
            cloaked: 0,
            ex_style: 0,
            lwa: None,
            proc_lower: Some("notepad.exe"),
            class_name: "Notepad",
            title_empty: false,
        };
        // 真实第三方不透明窗口绝不能跳过
        assert!(!is_ignorable_occlusion_props(base));

        // 报告实锤 0x105C4: TextInputHost CoreWindow, cloak=0, flags=0, alpha=0
        assert!(is_ignorable_occlusion_props(OcclusionProps {
            ex_style: 0x08280008,
            lwa: Some((0, 0)),
            proc_lower: Some("textinputhost.exe"),
            class_name: "Windows.UI.Core.CoreWindow",
            ..base
        }));
        // 即使拿不到进程名，0x105C4 的 lwa=(alpha=0, flags=0) 也必须被识别为透明
        assert!(is_ignorable_occlusion_props(OcclusionProps {
            ex_style: 0x08280008,
            lwa: Some((0, 0)),
            proc_lower: None,
            class_name: "Unknown",
            ..base
        }));
        // 仅 LWA_COLORKEY 而未设 LWA_ALPHA 的不透明窗口不能误判为透明
        assert!(!is_ignorable_occlusion_props(OcclusionProps {
            ex_style: WS_EX_LAYERED.0,
            lwa: Some((0, LWA_COLORKEY.0)),
            ..base
        }));
        // LWA_ALPHA 且 alpha=0 跳过
        assert!(is_ignorable_occlusion_props(OcclusionProps {
            ex_style: WS_EX_LAYERED.0,
            lwa: Some((0, LWA_ALPHA.0)),
            ..base
        }));
        // 报告实锤 0x205D2: explorer ApplicationFrameWindow 空壳, cloak=0, WS_EX_NOREDIRECTIONBITMAP
        assert!(is_ignorable_occlusion_props(OcclusionProps {
            pid: 12656,
            ex_style: 0x08200008,
            proc_lower: Some("explorer.exe"),
            class_name: "ApplicationFrameWindow",
            title_empty: true,
            ..base
        }));
        // 有标题的真实 UWP 应用窗口（如计算器）不能跳过
        assert!(!is_ignorable_occlusion_props(OcclusionProps {
            pid: 10980,
            ex_style: WS_EX_NOREDIRECTIONBITMAP.0,
            proc_lower: Some("applicationframehost.exe"),
            class_name: "ApplicationFrameWindow",
            title_empty: false,
            ..base
        }));
        // ChsIME / MSCTFIME 即使无进程名也按类名跳过
        assert!(is_ignorable_occlusion_props(OcclusionProps {
            proc_lower: None,
            class_name: "MSCTFIME Composition",
            ..base
        }));
        // 点击穿透的 WS_EX_LAYERED | WS_EX_TRANSPARENT 浮层跳过
        assert!(is_ignorable_occlusion_props(OcclusionProps {
            ex_style: WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0,
            ..base
        }));
        // DWM cloaked 窗口跳过
        assert!(is_ignorable_occlusion_props(OcclusionProps {
            cloaked: 2,
            ..base
        }));
    }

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
