use super::*;
pub(super) fn obtain_uia_caret_range(
    uia: Option<&IUIAutomation>,
    elem: &IUIAutomationElement,
) -> Option<IUIAutomationTextRange> {
    if !unsafe { elem.CurrentHasKeyboardFocus() }.is_ok_and(|b| b.as_bool()) {
        return None;
    }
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

pub(super) fn is_insertion_point(range: &IUIAutomationTextRange) -> bool {
    // SAFETY: 比较同一文本范围的端点，不读取选中的文字。
    unsafe {
        range.CompareEndpoints(
            TextPatternRangeEndpoint_Start,
            range,
            TextPatternRangeEndpoint_End,
        )
    }
    .ok()
        == Some(0)
}
pub(super) fn obtain_uia_caret_range_on_elem(
    elem: &IUIAutomationElement,
) -> Option<IUIAutomationTextRange> {
    // SAFETY: 优先 `TextPattern2::GetCaretRange`。
    if let Ok(tp2) =
        unsafe { elem.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id) }
    {
        let mut is_active = BOOL::default();
        // SAFETY: `is_active` 为有效栈指针。
        if let Ok(range) = unsafe { tp2.GetCaretRange(&mut is_active) } {
            return (is_active.as_bool() && is_insertion_point(&range)).then_some(range);
        }
    }

    // SAFETY: 次选 `TextPattern::GetSelection`。
    if let Ok(tp) =
        unsafe { elem.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
    {
        if let Ok(arr) = unsafe { tp.GetSelection() } {
            let len = unsafe { arr.Length() }.unwrap_or(0);
            if len == 1 && unsafe { elem.CurrentHasKeyboardFocus() }.is_ok_and(|f| f.as_bool()) {
                if let Ok(range) = unsafe { arr.GetElement(0) } {
                    return is_insertion_point(&range).then_some(range);
                }
            }
        }
    }
    None
}

pub(super) fn try_uia_caret_only(
    uia: Option<&IUIAutomation>,
    elem: &IUIAutomationElement,
) -> Option<CaretRect> {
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

#[inline]
pub(crate) fn is_valid_caret_sample(
    left: f32,
    top: f32,
    width: f32,
    height: f32,
    use_right_edge: bool,
) -> bool {
    if !left.is_finite()
        || !top.is_finite()
        || !width.is_finite()
        || !height.is_finite()
        || height <= 1.0
        || height > 240.0
    {
        return false;
    }
    if left.abs() < 0.5 && top.abs() < 0.5 && width.abs() < 0.5 {
        return false;
    }
    // 过滤 Chromium 空输入框 (<input>/<textarea>) 或全选地址栏返回整框宽度的假光标，
    // 防止误充当 1px 光标从而污染行高与坐标基线。
    if width < 0.0 || (!use_right_edge && width > 8.0) {
        return false;
    }
    true
}

pub(super) fn query_caret_point_from_range(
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
        if !is_valid_caret_sample(left, top, width, height, use_right_edge) {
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
