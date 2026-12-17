use super::*;
pub(super) fn try_msaa_objid_caret(
    fg_hwnd: HWND,
    gui_info: Option<&GUITHREADINFO>,
) -> Option<CaretRect> {
    let candidates = [gui_info.map(|g| g.hwndFocus).unwrap_or(fg_hwnd)];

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
        let loc_res =
            unsafe { acc.accLocation(&mut left, &mut top, &mut width, &mut height, &var_self) };
        if loc_res.is_ok()
            && (0..=8).contains(&width)
            && (4..=240).contains(&height)
            && !(left == 0 && top == 0)
        {
            return Some(CaretRect {
                x: left as f32,
                y: top as f32,
                line_height: height as f32,
            });
        }
    }
    None
}
