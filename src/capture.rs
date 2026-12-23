//! 屏幕原生字形提取与背景遮罩采集模块。
//!
//! 实现原理：
//! 1. 使用 `BitBlt(..., SRCCOPY)`（严禁传 `CAPTUREBLT`，天然跳过自身 `WS_EX_LAYERED` 浮层）
//!    在字符落盘瞬间截取极小屏幕区域，绝不干扰自身或其他透明层。
//! 2. 统计字符外缘 3px 边框的主背景色及一致度（支持浅色/深色/VS Code 主题）。
//! 3. 自动剥离紧贴左右边缘的 1~2px 竖直光标条，保护原生闪烁光标不被一起上浮或覆盖。
//! 4. 将字符区域按背景→前景方向投影计算抗锯齿覆盖率，输出预乘 BGRA 纹理 `CapturedGlyph`，
//!    实现 100% 原字体、原字号、原字重、原语法配色及密码圆点的原生无痕上浮效果。

use std::collections::HashMap;
use std::sync::Arc;

#[cfg(windows)]
use windows::Win32::Graphics::Gdi::{BitBlt, SRCCOPY};

#[cfg(windows)]
use crate::win_raii::{LayeredSurface, ScreenDcGuard};

/// 屏幕物理像素包围盒（完整支持多显示器负坐标）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ScreenRect {
    pub fn width(self) -> i32 {
        (self.right - self.left).max(1)
    }

    pub fn height(self) -> i32 {
        (self.bottom - self.top).max(1)
    }
}

/// 从目标软件屏幕像素提取出的预乘 BGRA 抗锯齿原字纹理。
#[derive(Debug, Clone)]
pub struct CapturedGlyph {
    pub width: u32,
    pub height: u32,
    /// Top-down 预乘 BGRA 字节序列（`width * height * 4` 字节）。
    pub bgra_premul: Vec<u8>,
}

/// 单个待上浮字符单元的屏幕几何与像素提取结果。
#[derive(Debug, Clone)]
pub struct CapturedCell {
    pub screen_rect: ScreenRect,
    pub bg_color: (u8, u8, u8),
    pub fg_color: (u8, u8, u8),
    pub use_bg_mask: bool,
    pub glyph: Option<Arc<CapturedGlyph>>,
}

/// 内存中的原始抓屏 BGRA 缓冲（纯 Rust 结构，便于单元测试）。
#[derive(Debug, Clone)]
pub struct RawBgraImage {
    pub width: i32,
    pub height: i32,
    pub data: Vec<u8>,
}

impl RawBgraImage {
    #[inline]
    fn is_valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && (self.width as usize)
                .checked_mul(self.height as usize)
                .and_then(|n| n.checked_mul(4))
                .is_some_and(|need| self.data.len() >= need)
    }

    #[inline]
    fn get_rgb(&self, x: i32, y: i32) -> (u8, u8, u8) {
        let idx = ((y * self.width + x) * 4) as usize;
        (self.data[idx + 2], self.data[idx + 1], self.data[idx])
    }
}

/// 仅用于已确认空白的聊天框。空帧可以用于差分，只有单一实心竖条才提供坐标。
pub(crate) enum EntryFrame {
    Blank,
    Caret(ScreenRect),
    Other,
}

pub(crate) fn inspect_empty_entry(img: &RawBgraImage) -> EntryFrame {
    inspect_entry_changes(img, None)
}

/// 静态占位符在两帧中抵消，变化区域必须是单一连续的光标竖线。
pub(crate) fn inspect_entry_changes(img: &RawBgraImage, before: Option<&RawBgraImage>) -> EntryFrame {
    if before.is_some_and(|b| !b.is_valid() || b.width != img.width || b.height != img.height)
        || !img.is_valid() || img.width < 12 || img.height < 12 {
        return EntryFrame::Other;
    }
    let bg = img.get_rgb(img.width - 1, 0);
    let (mut left, mut top, mut right, mut bottom) = (img.width, img.height, 0, 0);
    let mut count = 0;
    for y in 0..img.height {
        for x in 0..img.width {
            if color_distance(img.get_rgb(x, y), before.map_or(bg, |b| b.get_rgb(x, y))) < 24.0 {
                continue;
            }
            left = left.min(x);
            top = top.min(y);
            right = right.max(x + 1);
            bottom = bottom.max(y + 1);
            count += 1;
            if right - left > 4 {
                return EntryFrame::Other;
            }
        }
    }
    if count == 0 {
        return EntryFrame::Blank;
    }
    let height = bottom - top;
    if height < 10 || height * 2 < img.height || left > height
        || count != height * (right - left)
    {
        return EntryFrame::Other;
    }
    EntryFrame::Caret(ScreenRect { left, top, right, bottom })
}

#[cfg(windows)]
/// 从物理屏幕截取指定矩形区域（`SRCCOPY` 不带 `CAPTUREBLT`，自动忽略自身 `WS_EX_LAYERED` 浮层）。
pub fn capture_screen_bgra(rect: ScreenRect) -> Option<RawBgraImage> {
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;
    if w <= 0 || h <= 0 || w > 1920 || h > 512 {
        return None;
    }

    let screen_dc = ScreenDcGuard::acquire().ok()?;
    let surface = LayeredSurface::new(w, h).ok()?;

    // SAFETY: `screen_dc.hdc()` 为全桌面 DC，`surface.hdc()` 为尺寸匹配的 32bpp DIBSection DC；
    // 刻意只传 `SRCCOPY` 而非 `SRCCOPY | CAPTUREBLT`，确保不会把本程序透明浮层的旧帧抓入其中。
    let ok = unsafe {
        BitBlt(
            surface.hdc(),
            0,
            0,
            w,
            h,
            screen_dc.hdc(),
            rect.left,
            rect.top,
            SRCCOPY,
        )
    }
    .is_ok();

    if !ok {
        return None;
    }

    Some(RawBgraImage {
        width: w,
        height: h,
        data: surface.as_bytes().to_vec(),
    })
}

#[cfg(windows)]
/// 抓取单个字符精确矩形及其外缘背景，剥离可能紧邻的光标竖线后提取原生字形纹理。
pub fn capture_single_char_cell(char_rect: ScreenRect, enable_bg_mask: bool) -> Option<CapturedCell> {
    let pad = 3i32;
    let grab_rect = ScreenRect {
        left: char_rect.left - pad,
        top: char_rect.top - pad,
        right: char_rect.right + pad,
        bottom: char_rect.bottom + pad,
    };
    let img = capture_screen_bgra(grab_rect)?;
    let inner_rel = ScreenRect {
        left: pad,
        top: pad,
        right: pad + (char_rect.right - char_rect.left),
        bottom: pad + (char_rect.bottom - char_rect.top),
    };
    // 策略 A 已由 UIA `GetText(4) == ch` 确认当前格子就是单个真实字符（含 `l`/`j`/`i`/`|`），
    // 因此禁用孤立全高竖线过滤，避免窄字母在高分屏紧致边界下被误判为光标而丢弃。
    extract_cell_inner(&img, grab_rect, inner_rel, enable_bg_mask, false)
}

#[cfg(windows)]
/// 抓取一段横跨多个新字符的条带区域（如密码框原生圆点或微信/经典编辑框连续上屏），
/// 按列墨迹投影与字宽估计自动切分为多个独立字符单元（最多保留最后 `max_chars` 个）。
pub fn capture_and_segment_strip(
    strip_rect: ScreenRect,
    line_height: f32,
    max_chars: usize,
    merge_cjk_gaps: bool,
    enable_bg_mask: bool,
) -> Vec<CapturedCell> {
    let pad = 3i32;
    let grab_rect = ScreenRect {
        left: strip_rect.left - pad,
        top: strip_rect.top - pad,
        right: strip_rect.right + pad,
        bottom: strip_rect.bottom + pad,
    };
    let Some(img) = capture_screen_bgra(grab_rect) else {
        return Vec::new();
    };
    let inner_rel = ScreenRect {
        left: pad,
        top: pad,
        right: pad + (strip_rect.right - strip_rect.left),
        bottom: pad + (strip_rect.bottom - strip_rect.top),
    };
    segment_strip_from_buffer(
        &img,
        grab_rect,
        inner_rel,
        line_height,
        max_chars,
        merge_cjk_gaps,
        enable_bg_mask,
    )
}

/// 纯内存算法：从已抓取缓冲中提取单个字符单元格（含背景一致度判定、光标条剥离与预乘纹理生成）。
pub fn extract_cell_from_buffer(
    img: &RawBgraImage,
    grab_origin: ScreenRect,
    inner_rel: ScreenRect,
    enable_bg_mask: bool,
) -> Option<CapturedCell> {
    extract_cell_inner(img, grab_origin, inner_rel, enable_bg_mask, true)
}

fn extract_cell_inner(
    img: &RawBgraImage,
    grab_origin: ScreenRect,
    inner_rel: ScreenRect,
    enable_bg_mask: bool,
    reject_standalone_caret: bool,
) -> Option<CapturedCell> {
    if inner_rel.left < 0
        || inner_rel.top < 0
        || inner_rel.right > img.width
        || inner_rel.bottom > img.height
        || inner_rel.right <= inner_rel.left
        || inner_rel.bottom <= inner_rel.top
    {
        return None;
    }

    let (bg_color, uniformity) = sample_border_background(img, inner_rel);
    let mut trimmed = strip_edge_caret_bars(img, inner_rel, bg_color);
    if trimmed.right <= trimmed.left || trimmed.bottom <= trimmed.top {
        return None;
    }

    // 过滤纯孤立光标条（1~2px 贯通全高连续竖线而无字母本体，包含左/右带有 1~2px 空白衬边的情况）；
    // 使用最长连续竖直段占比 >= 0.90，绝不误伤带顶部圆点间隙的 `j`/`i` 或带上下行衬边的 `l`。
    if reject_standalone_caret {
        let th = trimmed.bottom - trimmed.top;
        if th >= 12 {
            let mut ink_cols = 0i32;
            let mut high_run_caret_cols = 0i32;
            for x in trimmed.left..trimmed.right {
                let ratio = column_ink_ratio(img, x, trimmed.top, trimmed.bottom, bg_color);
                if ratio > 0.0 {
                    ink_cols += 1;
                    let run_ratio =
                        longest_vertical_run_ratio(img, x, trimmed.top, trimmed.bottom, bg_color);
                    if run_ratio >= 0.90 {
                        high_run_caret_cols += 1;
                    }
                }
            }
            if ink_cols > 0 && ink_cols <= 2 && high_run_caret_cols == ink_cols {
                return None;
            }
        }
    }

    // 紧缩有效像素到非空白行/列并保留 1px 边距，防止误吞相邻字符边缘
    let (fg_color, max_diff) = estimate_foreground_color(img, trimmed, bg_color);
    if max_diff < 18.0 {
        return None;
    }

    // 检查是否内部只有极少有效墨迹像素（例如纯空格或背景杂点）
    let active_pixels = count_ink_pixels(img, trimmed, bg_color, 18.0);
    if active_pixels == 0 {
        return None;
    }

    // 将相对坐标还原回真实屏幕矩形
    trimmed.left = trimmed.left.clamp(0, img.width - 1);
    trimmed.right = trimmed.right.clamp(trimmed.left + 1, img.width);
    trimmed.top = trimmed.top.clamp(0, img.height - 1);
    trimmed.bottom = trimmed.bottom.clamp(trimmed.top + 1, img.height);

    let screen_rect = ScreenRect {
        left: grab_origin.left + trimmed.left,
        top: grab_origin.top + trimmed.top,
        right: grab_origin.left + trimmed.right,
        bottom: grab_origin.top + trimmed.bottom,
    };

    let glyph = build_premultiplied_glyph(img, trimmed, bg_color, fg_color);
    let use_bg_mask = enable_bg_mask && uniformity >= 0.72;

    Some(CapturedCell {
        screen_rect,
        bg_color,
        fg_color,
        use_bg_mask,
        glyph: Some(Arc::new(glyph)),
    })
}

/// 纯内存算法：从条带缓冲中检测多个字符区间并依次调用 `extract_cell_from_buffer` 提取。
///
/// 当 `merge_cjk_gaps == false`（英文/ASCII 单字模式）时，不做跨空白列合并，
/// 防止窄英文字母（如 `i`/`l`/`.`）误与左侧前一个字母粘连在一起上浮。
pub fn segment_strip_from_buffer(
    img: &RawBgraImage,
    grab_origin: ScreenRect,
    inner_rel: ScreenRect,
    line_height: f32,
    max_chars: usize,
    merge_cjk_gaps: bool,
    enable_bg_mask: bool,
) -> Vec<CapturedCell> {
    if !img.is_valid()
        || inner_rel.left < 0
        || inner_rel.top < 0
        || inner_rel.right > img.width
        || inner_rel.bottom > img.height
        || inner_rel.right <= inner_rel.left
        || inner_rel.bottom <= inner_rel.top
        || max_chars == 0
    {
        return Vec::new();
    }

    let (bg_color, _) = sample_border_background(img, inner_rel);
    let mut trimmed = strip_edge_caret_bars(img, inner_rel, bg_color);
    // 高行框可能含有字体回退带来的空行距。仅裁剪已确认的背景行，不切掉真实笔画。
    if trimmed.height() as f32 > line_height * 1.25 {
        let blank = |y| (trimmed.left..trimmed.right).all(|x|
            color_distance(img.get_rgb(x, y), bg_color) < 20.0);
        let target = line_height.ceil() as i32 + 4;
        while trimmed.height() > target {
            let top = blank(trimmed.top);
            let bottom = blank(trimmed.bottom - 1);
            if !top && !bottom { break; }
            if top { trimmed.top += 1; }
            if bottom && trimmed.height() > target { trimmed.bottom -= 1; }
        }
    }
    let w = trimmed.right - trimmed.left;
    let h = trimmed.bottom - trimmed.top;
    if w <= 0 || h <= 2 {
        return Vec::new();
    }

    // 多个拉丁字母共用一条下划线或边框时，忽略贯穿采样区的边缘行。
    // 仅改变分列依据，仍按原高度提取字形，保留点号、上伸部和下伸部。
    let edge = if !merge_cjk_gaps && max_chars > 1 { h / 10 } else { 0 };
    let rows: Vec<_> = (trimmed.top..trimmed.bottom)
        .filter(|&y| {
            (y >= trimmed.top + edge && y < trimmed.bottom - edge)
                || (trimmed.left..trimmed.right)
                    .any(|x| color_distance(img.get_rgb(x, y), bg_color) < 20.0)
        })
        .collect();
    let mut col_ink = vec![0i32; w as usize];
    for dx in 0..w {
        let x = trimmed.left + dx;
        let mut cnt = 0;
        for &y in &rows {
            let rgb = img.get_rgb(x, y);
            if color_distance(rgb, bg_color) >= 20.0 {
                cnt += 1;
            }
        }
        col_ink[dx as usize] = cnt;
    }

    // 1. 按空白列分割出水平连通片段
    let mut spans: Vec<(i32, i32)> = Vec::new();
    let mut cur_start: Option<i32> = None;
    for (idx, &cnt) in col_ink.iter().enumerate() {
        let x = trimmed.left + idx as i32;
        if cnt > 0 {
            if cur_start.is_none() {
                cur_start = Some(x);
            }
        } else if let Some(s) = cur_start.take() {
            spans.push((s, x));
        }
    }
    if let Some(s) = cur_start {
        spans.push((s, trimmed.right));
    }

    // 2. 合并极窄碎片（仅在中文整词/多字模式 merge_cjk_gaps == true 时合并偏旁缝隙；
    //    英文单字模式下严禁跨空白列合并，避免将相邻两个英文字母粘连）
    let mut merged: Vec<(i32, i32)> = Vec::new();
    if merge_cjk_gaps {
        let max_gap = ((line_height * 0.14).round() as i32).clamp(1, 3);
        for (s, e) in spans {
            if let Some(last) = merged.last_mut() {
                let gap = s - last.1;
                let combined_w = e - last.0;
                if gap <= max_gap && (combined_w as f32) <= line_height * 1.18 {
                    last.1 = e;
                    continue;
                }
            }
            merged.push((s, e));
        }
    } else {
        merged = spans;
        // 仅在确有两次按键且只找到一块宽墨迹时，按中间最淡的相邻两列切开。
        // 抗锯齿会填满字间空列，不能直接把一个连通块等同于一个字母。
        if max_chars == 2 && merged.len() == 1 {
            let (left, right) = merged[0];
            let width = right - left;
            if width >= 8 && width as f32 >= line_height * 0.65 {
                let margin = (width + 2) / 3;
                let weight = |x: i32| -> i32 {
                    rows.iter().map(|&y| color_distance(img.get_rgb(x, y), bg_color) as i32).sum()
                };
                let cut = (left + margin..=right - margin)
                    .min_by_key(|&x| (weight(x - 1) + weight(x), (2 * x - left - right).abs()));
                if let Some(x) = cut {
                    merged[0].1 = x;
                    merged.push((x, right));
                }
            }
        }
    }

    // 3. 若单个连续块过宽（例如中文全角字符无空隙紧排），按典型字宽切分
    let est_cjk_w = (line_height * 0.92).max(10.0);
    let mut final_boxes: Vec<ScreenRect> = Vec::new();
    for (s, e) in merged {
        let span_w = e - s;
        if span_w < 1 {
            continue;
        }
        if merge_cjk_gaps && (span_w as f32) > est_cjk_w * 1.38 && max_chars > 1 {
            let parts = ((span_w as f32 / est_cjk_w).round() as i32).clamp(2, max_chars as i32);
            for p in 0..parts {
                let x0 = s + (span_w * p) / parts;
                let x1 = s + (span_w * (p + 1)) / parts;
                if x1 > x0 {
                    final_boxes.push(ScreenRect {
                        left: x0,
                        top: trimmed.top,
                        right: x1,
                        bottom: trimmed.bottom,
                    });
                }
            }
        } else {
            final_boxes.push(ScreenRect {
                left: s,
                top: trimmed.top,
                right: e,
                bottom: trimmed.bottom,
            });
        }
    }

    if final_boxes.len() > max_chars {
        let drop_n = final_boxes.len() - max_chars;
        final_boxes.drain(0..drop_n);
    }

    let mut cells = Vec::with_capacity(final_boxes.len());
    for rel_box in final_boxes {
        if let Some(cell) = extract_cell_from_buffer(img, grab_origin, rel_box, enable_bg_mask) {
            cells.push(cell);
        }
    }
    cells
}

/// 冻结光标/隐藏光标场景下的行内预编辑（如微信 Qt 6 微软拼音组词）前后帧像素 Diff 算法：
/// 仅比较 `search_left_rel..inner_rel.right` 区间内新增的前景墨迹变化，
/// 自动跳过底部 1~2px 微软拼音虚线/连续下划线与孤立闪烁光标条，精准切出本次新增的单个拼音字母。
pub fn diff_preedit_strip_from_buffers(
    before: &RawBgraImage,
    after: &RawBgraImage,
    grab_origin: ScreenRect,
    inner_rel: ScreenRect,
    search_left_rel: i32,
    line_height: f32,
    enable_bg_mask: bool,
) -> Option<CapturedCell> {
    if before.width != after.width
        || before.height != after.height
        || inner_rel.left < 0
        || inner_rel.top < 0
        || inner_rel.right > after.width
        || inner_rel.bottom > after.height
        || inner_rel.right <= inner_rel.left
        || inner_rel.bottom <= inner_rel.top
    {
        return None;
    }

    let (bg_color, _) = sample_border_background(after, inner_rel);
    let scan_left = search_left_rel.clamp(inner_rel.left, inner_rel.right - 1);
    let scan_w = inner_rel.right - scan_left;
    if scan_w <= 0 {
        return None;
    }

    // 避开底部 1~2px 微软拼音连续/虚线下划线，防止相邻拼音字母被下划线粘连，同时完整覆盖字符本体与降部
    let scan_y_top = inner_rel.top;
    let scan_y_bot = (inner_rel.bottom - 2).max(scan_y_top + 1);

    let mut col_changed = vec![0i32; scan_w as usize];
    for dx in 0..scan_w {
        let x = scan_left + dx;
        let mut cnt = 0i32;
        for y in scan_y_top..scan_y_bot {
            let after_rgb = after.get_rgb(x, y);
            let before_rgb = before.get_rgb(x, y);
            if color_distance(after_rgb, before_rgb) >= 22.0
                && color_distance(after_rgb, bg_color) >= 20.0
            {
                cnt += 1;
            }
        }
        col_changed[dx as usize] = cnt;
    }

    let mut raw_spans: Vec<(i32, i32)> = Vec::new();
    let mut cur_start: Option<i32> = None;
    for (idx, &cnt) in col_changed.iter().enumerate() {
        let x = scan_left + idx as i32;
        if cnt > 0 {
            if cur_start.is_none() {
                cur_start = Some(x);
            }
        } else if let Some(s) = cur_start.take() {
            raw_spans.push((s, x));
        }
    }
    if let Some(s) = cur_start {
        raw_spans.push((s, inner_rel.right));
    }

    // 过滤最多 3px 宽（HiDPI 光标）的全高闪烁光标竖条；小写 'l' 因上下行衬边占比明显更低不会被误杀
    let spans: Vec<(i32, i32)> = raw_spans
        .into_iter()
        .filter(|&(s, e)| {
            if (e - s) <= 3 && (inner_rel.bottom - inner_rel.top) >= 10 {
                let all_caret_cols = (s..e).all(|x| {
                    longest_vertical_run_ratio(after, x, inner_rel.top, inner_rel.bottom, bg_color)
                        >= 0.80
                });
                !all_caret_cols
            } else {
                true
            }
        })
        .collect();

    // 候选窗与邻近控件的重绘有时只在远处增加一个小色块。
    // 先按完整条带识别连通区，随后限定可达范围，避免截断大片变化并误认作尾字。
    let max_reach = (line_height * 2.2).ceil().max(18.0) as i32;
    if spans.first()?.0 - scan_left > max_reach { return None; }
    let count = spans.windows(2)
        .position(|pair| pair[1].0 - pair[0].1 > max_reach)
        .map_or(spans.len(), |i| i + 1);
    let spans = &spans[..count];
    let first_span = *spans.first()?;
    let last_span = *spans.last()?;

    let total_changed_w = last_span.1 - first_span.0;
    let max_single_w = (line_height * 1.45).ceil().max(12.0) as i32;
    let max_tail_append_w = (line_height * 2.2).ceil().max(18.0) as i32;

    let (sel_left, sel_right) = if total_changed_w <= max_tail_append_w {
        // 常规行尾拼音追加（含系统自动插入分词撇号 `ni -> ni'h`）：取最后一个有效片段并钳制过宽连打片段
        let (mut s, e) = last_span;
        if e - s > max_single_w {
            let keep_w = ((line_height * 0.75).round() as i32).max(4);
            s = (e - keep_w).max(s);
        }
        (s, e)
    } else {
        // 行中插入导致右侧原有文字整体右移：仅在首个片段紧邻光标起点的单字宽范围内提取新字
        let (s, e) = first_span;
        if s <= scan_left + 4 && (e - s) <= max_single_w {
            (s, e)
        } else {
            return None;
        }
    };

    let span_box = ScreenRect {
        left: sel_left,
        top: inner_rel.top,
        right: sel_right,
        bottom: inner_rel.bottom,
    };
    extract_cell_inner(after, grab_origin, span_box, enable_bg_mask, true)
}

/// 仅在已知光标附近提取字形，不从字形反推插入点。
pub fn diff_preedit_2d_entry_from_buffers(
    before: &RawBgraImage,
    after: &RawBgraImage,
    grab_origin: ScreenRect,
    inner_rel: ScreenRect,
    est_line_height_hint: f32,
    allow_single_glyph_race_fallback: bool,
    enable_bg_mask: bool,
) -> Option<CapturedCell> {
    if before.width != after.width
        || before.height != after.height
        || inner_rel.left < 0
        || inner_rel.top < 0
        || inner_rel.right > after.width
        || inner_rel.bottom > after.height
        || inner_rel.right <= inner_rel.left
        || inner_rel.bottom <= inner_rel.top
    {
        return None;
    }

    let (bg_color, _) = sample_border_background(after, inner_rel);
    let est_hint = est_line_height_hint.clamp(14.0, 48.0);
    let w = inner_rel.right - inner_rel.left;
    if w <= 0 {
        return None;
    }

    let collect_non_caret_spans = |diff_mode: bool| -> Vec<(i32, i32, i32, i32)> {
        let mut col_cnt = vec![0i32; w as usize];
        let mut col_min_y = vec![i32::MAX; w as usize];
        let mut col_max_y = vec![i32::MIN; w as usize];

        for dx in 0..w {
            let x = inner_rel.left + dx;
            let mut cnt = 0i32;
            let mut my0 = i32::MAX;
            let mut my1 = i32::MIN;
            for y in inner_rel.top..inner_rel.bottom {
                let after_rgb = after.get_rgb(x, y);
                let is_hit = if diff_mode {
                    let before_rgb = before.get_rgb(x, y);
                    color_distance(after_rgb, before_rgb) >= 22.0
                        && color_distance(after_rgb, bg_color) >= 20.0
                } else {
                    color_distance(after_rgb, bg_color) >= 20.0
                };
                if is_hit {
                    cnt += 1;
                    my0 = my0.min(y);
                    my1 = my1.max(y);
                }
            }
            col_cnt[dx as usize] = cnt;
            col_min_y[dx as usize] = my0;
            col_max_y[dx as usize] = my1;
        }

        let mut spans: Vec<(i32, i32, i32, i32)> = Vec::new();
        let mut cur: Option<(i32, i32, i32)> = None;
        for dx in 0..w {
            let x = inner_rel.left + dx;
            if col_cnt[dx as usize] > 0 {
                let my0 = col_min_y[dx as usize];
                let my1 = col_max_y[dx as usize];
                match cur {
                    None => cur = Some((x, my0, my1)),
                    Some((s, y0, y1)) => cur = Some((s, y0.min(my0), y1.max(my1))),
                }
            } else if let Some((s, y0, y1)) = cur.take() {
                spans.push((s, x, y0, y1));
            }
        }
        if let Some((s, y0, y1)) = cur {
            spans.push((s, inner_rel.right, y0, y1));
        }

        // 剔除孤立闪烁光标竖条（最多 3px 宽且竖直连续墨迹贯穿接近完整行高）
        spans
            .into_iter()
            .filter(|&(s, e, y0, y1)| {
                let span_h = y1 - y0 + 1;
                if (e - s) <= 3 && span_h >= 12 && (span_h as f32) >= est_hint * 0.82 {
                    let all_caret = (s..e).all(|x| {
                        longest_vertical_run_ratio(after, x, y0, y1 + 1, bg_color) >= 0.88
                    });
                    !all_caret
                } else {
                    true
                }
            })
            .collect()
    };

    let build_match = |sel_left: i32, sel_right: i32, y0: i32, y1: i32| -> Option<CapturedCell> {
        let glyph_h = (y1 - y0 + 1).max(6) as f32;
        let est_lh = est_hint.max(glyph_h * 1.35).clamp(16.0, 44.0);
        let line_top_rel = (y0 - (est_lh * 0.32).round() as i32).max(inner_rel.top);
        let line_bot_rel = (line_top_rel + est_lh.round() as i32)
            .max(y1 + 3)
            .min(inner_rel.bottom);
        let span_box = ScreenRect {
            left: sel_left,
            top: line_top_rel,
            right: sel_right,
            bottom: line_bot_rel,
        };
        extract_cell_inner(after, grab_origin, span_box, enable_bg_mask, true)
    };

    // 1. 主路径：2D 前后帧差异提取
    let diff_spans = collect_non_caret_spans(true);
    if !diff_spans.is_empty() {
        let first = diff_spans[0];
        let last = *diff_spans.last().unwrap();
        let total_w = last.1 - first.0;
        let max_total_w = (est_hint * 2.4).ceil().max(24.0) as i32;
        if total_w <= max_total_w {
            let max_single_w = (est_hint * 1.45).ceil().max(12.0) as i32;
            let (mut s, e, y0, y1) = last;
            if e - s > max_single_w {
                let keep_w = ((est_hint * 0.75).round() as i32).max(4);
                s = (e - keep_w).max(s);
            }
            return build_match(s, e, y0, y1);
        }
        return None;
    }

    // 2. 首键竞态兜底：仅当入口区全部非光标前景紧凑在单字宽内且靠近左侧起点时放行，绝不误抓多字占位符
    if allow_single_glyph_race_fallback {
        let fg_spans = collect_non_caret_spans(false);
        if !fg_spans.is_empty() {
            let min_x = fg_spans.iter().map(|s| s.0).min().unwrap_or(0);
            let max_x = fg_spans.iter().map(|s| s.1).max().unwrap_or(0);
            let min_y = fg_spans.iter().map(|s| s.2).min().unwrap_or(0);
            let max_y = fg_spans.iter().map(|s| s.3).max().unwrap_or(0);
            let total_w = max_x - min_x;
            let total_h = max_y - min_y + 1;
            let max_single_w = (est_hint * 1.45).ceil().max(12.0) as i32;
            let max_single_h = (est_hint * 1.35).ceil().max(16.0) as i32;
            let max_left_margin = (est_hint * 3.0).ceil().max(32.0) as i32;
            if total_w >= 1
                && total_w <= max_single_w
                && total_h >= 4
                && total_h <= max_single_h
                && (min_x - inner_rel.left) <= max_left_margin
            {
                return build_match(min_x, max_x, min_y, max_y);
            }
        }
    }

    None
}

fn sample_border_background(img: &RawBgraImage, inner: ScreenRect) -> ((u8, u8, u8), f32) {
    let mut samples: Vec<(u8, u8, u8)> = Vec::new();
    let x0 = (inner.left - 3).max(0);
    let y0 = (inner.top - 3).max(0);
    let x1 = (inner.right + 3).min(img.width);
    let y1 = (inner.bottom + 3).min(img.height);

    for y in y0..y1 {
        for x in x0..x1 {
            let in_inner =
                x >= inner.left && x < inner.right && y >= inner.top && y < inner.bottom;
            if !in_inner {
                samples.push(img.get_rgb(x, y));
            }
        }
    }

    // 若外缘不可采样（极边界），退而采样内框最外圈像素
    if samples.is_empty() {
        for y in inner.top..inner.bottom {
            for x in inner.left..inner.right {
                if x == inner.left
                    || x + 1 == inner.right
                    || y == inner.top
                    || y + 1 == inner.bottom
                {
                    samples.push(img.get_rgb(x, y));
                }
            }
        }
    }

    if samples.is_empty() {
        return ((255, 255, 255), 0.0);
    }

    // 按步长 4 量化统计主背景颜色桶，抵抗轻微亚像素或暗色噪点
    let mut buckets: HashMap<(u8, u8, u8), usize> = HashMap::new();
    for &(r, g, b) in &samples {
        let key = (r / 4, g / 4, b / 4);
        *buckets.entry(key).or_insert(0) += 1;
    }

    let (&best_key, _) = buckets
        .iter()
        .max_by_key(|(_, &cnt)| cnt)
        .expect("samples non-empty");

    let target = (
        best_key.0 * 4 + 2,
        best_key.1 * 4 + 2,
        best_key.2 * 4 + 2,
    );

    let mut sum_r = 0u64;
    let mut sum_g = 0u64;
    let mut sum_b = 0u64;
    let mut near_cnt = 0usize;

    for &(r, g, b) in &samples {
        if color_distance((r, g, b), target) <= 14.0 {
            sum_r += r as u64;
            sum_g += g as u64;
            sum_b += b as u64;
            near_cnt += 1;
        }
    }

    if near_cnt == 0 {
        return (target, 0.0);
    }

    let bg = (
        (sum_r / near_cnt as u64) as u8,
        (sum_g / near_cnt as u64) as u8,
        (sum_b / near_cnt as u64) as u8,
    );
    let uniformity = near_cnt as f32 / samples.len() as f32;
    (bg, uniformity)
}

#[inline]
fn column_ink_ratio(
    img: &RawBgraImage,
    x: i32,
    top: i32,
    bottom: i32,
    bg: (u8, u8, u8),
) -> f32 {
    let h = bottom - top;
    if h <= 0 || x < 0 || x >= img.width {
        return 0.0;
    }
    let mut ink = 0i32;
    for y in top..bottom {
        if color_distance(img.get_rgb(x, y), bg) >= 24.0 {
            ink += 1;
        }
    }
    ink as f32 / h as f32
}

#[inline]
fn longest_vertical_run_ratio(
    img: &RawBgraImage,
    x: i32,
    top: i32,
    bottom: i32,
    bg: (u8, u8, u8),
) -> f32 {
    let h = bottom - top;
    if h <= 0 || x < 0 || x >= img.width {
        return 0.0;
    }
    let mut cur_run = 0i32;
    let mut max_run = 0i32;
    for y in top..bottom {
        if color_distance(img.get_rgb(x, y), bg) >= 24.0 {
            cur_run += 1;
            if cur_run > max_run {
                max_run = cur_run;
            }
        } else {
            cur_run = 0;
        }
    }
    max_run as f32 / h as f32
}

#[inline]
fn has_body_ink_in_x_range(
    img: &RawBgraImage,
    x_start: i32,
    x_end: i32,
    top: i32,
    bottom: i32,
    bg: (u8, u8, u8),
) -> bool {
    let x0 = x_start.max(0);
    let x1 = x_end.min(img.width);
    let h = bottom - top;
    if x1 <= x0 || h <= 0 {
        return false;
    }
    // 仅检测中部字身带 [top + h/4 .. bottom - h/4]，彻底避开 `j` 底部弯钩与微软拼音底部虚线下划线
    let y0 = top + h / 4;
    let y1 = (bottom - h / 4).max(y0 + 1);
    for x in x0..x1 {
        for y in y0..y1 {
            if color_distance(img.get_rgb(x, y), bg) >= 20.0 {
                return true;
            }
        }
    }
    false
}

/// 剥离紧贴或留有 1~2px 空白的左右 1~3px HiDPI 竖直光标条：
/// 要求候选列满足高连续竖直墨迹占比 (`>= 0.72`)，且其另一侧中部字身带存在真实字母本体（绝不误伤 `j`/`l`/`i`）。
fn strip_edge_caret_bars(img: &RawBgraImage, mut rect: ScreenRect, bg: (u8, u8, u8)) -> ScreenRect {
    let h = rect.bottom - rect.top;
    if h <= 4 || rect.right - rect.left <= 3 {
        return rect;
    }

    // 1. 右侧向内最多探测 4 列（允许先跳过 0..=2 列右侧空白衬边，再剥离 1..=3 列连续光标竖线）
    let mut scan = rect.right - 1;
    let mut right_gaps = 0i32;
    while scan > rect.left + 1 && (rect.right - 1 - scan) < 4 {
        let ratio = column_ink_ratio(img, scan, rect.top, rect.bottom, bg);
        if ratio == 0.0 {
            if right_gaps < 2 {
                right_gaps += 1;
                scan -= 1;
                continue;
            }
            break;
        }
        break;
    }

    let bar_right_excl = scan + 1;
    let mut bar_cols = 0i32;
    while bar_cols < 3 && scan > rect.left {
        let run_ratio = longest_vertical_run_ratio(img, scan, rect.top, rect.bottom, bg);
        if run_ratio >= 0.72 {
            bar_cols += 1;
            scan -= 1;
        } else {
            break;
        }
    }
    if bar_cols > 0 {
        let bar_left = bar_right_excl - bar_cols;
        let max_bar_run = (bar_left..bar_right_excl)
            .map(|x| longest_vertical_run_ratio(img, x, rect.top, rect.bottom, bg))
            .fold(0.0f32, f32::max);
        let left_neighbor_low = bar_left > rect.left
            && column_ink_ratio(img, bar_left - 1, rect.top, rect.bottom, bg) < 0.22;
        if (max_bar_run >= 0.80 || left_neighbor_low)
            && has_body_ink_in_x_range(img, rect.left, bar_left, rect.top, rect.bottom, bg)
        {
            rect.right = bar_left;
        }
    }

    // 2. 左侧向内最多探测 3 列（同理跳过 0..=1 列左侧空白后剥离 1..=2 列光标条）
    if rect.right - rect.left > 3 {
        let mut lscan = rect.left;
        let mut left_gaps = 0i32;
        while lscan + 1 < rect.right && (lscan - rect.left) < 3 {
            let ratio = column_ink_ratio(img, lscan, rect.top, rect.bottom, bg);
            if ratio == 0.0 {
                if left_gaps < 1 {
                    left_gaps += 1;
                    lscan += 1;
                    continue;
                }
                break;
            }
            break;
        }

        let bar_left = lscan;
        let mut lbar_cols = 0i32;
        while lbar_cols < 2 && lscan + 1 < rect.right {
            let run_ratio = longest_vertical_run_ratio(img, lscan, rect.top, rect.bottom, bg);
            if run_ratio >= 0.72 {
                lbar_cols += 1;
                lscan += 1;
            } else {
                break;
            }
        }
        if lbar_cols > 0 {
            let bar_right = bar_left + lbar_cols;
            let max_bar_run = (bar_left..bar_right)
                .map(|x| longest_vertical_run_ratio(img, x, rect.top, rect.bottom, bg))
                .fold(0.0f32, f32::max);
            let right_neighbor_low = bar_right < rect.right
                && column_ink_ratio(img, bar_right, rect.top, rect.bottom, bg) < 0.22;
            if (max_bar_run >= 0.80 || right_neighbor_low)
                && has_body_ink_in_x_range(img, bar_right, rect.right, rect.top, rect.bottom, bg)
            {
                rect.left = bar_right;
            }
        }
    }

    rect
}

fn estimate_foreground_color(
    img: &RawBgraImage,
    rect: ScreenRect,
    bg: (u8, u8, u8),
) -> ((u8, u8, u8), f32) {
    let mut candidates: Vec<(f32, (u8, u8, u8))> = Vec::new();
    for y in rect.top..rect.bottom {
        for x in rect.left..rect.right {
            let rgb = img.get_rgb(x, y);
            let d = color_distance(rgb, bg);
            if d >= 18.0 {
                candidates.push((d, rgb));
            }
        }
    }

    if candidates.is_empty() {
        return (bg, 0.0);
    }

    candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
    let max_diff = candidates[0].0;
    let take_n = (candidates.len() / 6).max(1).min(candidates.len());

    let mut sr = 0.0f32;
    let mut sg = 0.0f32;
    let mut sb = 0.0f32;
    for &(_, (r, g, b)) in &candidates[..take_n] {
        sr += r as f32;
        sg += g as f32;
        sb += b as f32;
    }

    let n = take_n as f32;
    (
        (
            (sr / n).round().clamp(0.0, 255.0) as u8,
            (sg / n).round().clamp(0.0, 255.0) as u8,
            (sb / n).round().clamp(0.0, 255.0) as u8,
        ),
        max_diff,
    )
}

fn count_ink_pixels(img: &RawBgraImage, rect: ScreenRect, bg: (u8, u8, u8), thresh: f32) -> usize {
    let mut cnt = 0usize;
    for y in rect.top..rect.bottom {
        for x in rect.left..rect.right {
            if color_distance(img.get_rgb(x, y), bg) >= thresh {
                cnt += 1;
            }
        }
    }
    cnt
}

fn build_premultiplied_glyph(
    img: &RawBgraImage,
    rect: ScreenRect,
    bg: (u8, u8, u8),
    fg: (u8, u8, u8),
) -> CapturedGlyph {
    let w = (rect.right - rect.left).max(1) as u32;
    let h = (rect.bottom - rect.top).max(1) as u32;
    let mut bgra_premul = vec![0u8; (w * h * 4) as usize];

    let br = bg.0 as f32;
    let bg_g = bg.1 as f32;
    let bb = bg.2 as f32;

    let vr = fg.0 as f32 - br;
    let vg = fg.1 as f32 - bg_g;
    let vb = fg.2 as f32 - bb;
    let denom = (vr * vr + vg * vg + vb * vb).max(1.0);

    for dy in 0..h {
        let y = rect.top + dy as i32;
        for dx in 0..w {
            let x = rect.left + dx as i32;
            let (pr, pg, pb) = img.get_rgb(x, y);
            let dr = pr as f32 - br;
            let dg = pg as f32 - bg_g;
            let db = pb as f32 - bb;

            let dist = (dr * dr + dg * dg + db * db).sqrt();
            if dist < 10.0 {
                continue;
            }

            // 沿 bg->fg 方向投影计算主要透明度；若存在彩边/Emoji 色相偏离则反向推算原色并提高不透明度
            let proj = ((dr * vr + dg * vg + db * vb) / denom).clamp(0.0, 1.0);
            let perp = ((dr - proj * vr).powi(2)
                + (dg - proj * vg).powi(2)
                + (db - proj * vb).powi(2))
            .sqrt();

            let alpha = if perp > 26.0 {
                (dist / 90.0).clamp(0.35, 1.0)
            } else {
                // 稍微提升亚像素抗锯齿对比度，确保浮入结束与底层像素无缝重合
                (proj * 1.04).clamp(0.0, 1.0)
            };

            if alpha <= 0.01 {
                continue;
            }

            // 还原去背景混色后的真实前景色并转为预乘 BGRA
            let out_r = if perp > 26.0 {
                pr as f32
            } else {
                ((pr as f32 - br * (1.0 - alpha)) / alpha).clamp(0.0, 255.0)
            };
            let out_g = if perp > 26.0 {
                pg as f32
            } else {
                ((pg as f32 - bg_g * (1.0 - alpha)) / alpha).clamp(0.0, 255.0)
            };
            let out_b = if perp > 26.0 {
                pb as f32
            } else {
                ((pb as f32 - bb * (1.0 - alpha)) / alpha).clamp(0.0, 255.0)
            };

            let idx = ((dy * w + dx) * 4) as usize;
            bgra_premul[idx] = (out_b * alpha).round().clamp(0.0, 255.0) as u8;
            bgra_premul[idx + 1] = (out_g * alpha).round().clamp(0.0, 255.0) as u8;
            bgra_premul[idx + 2] = (out_r * alpha).round().clamp(0.0, 255.0) as u8;
            bgra_premul[idx + 3] = (alpha * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    CapturedGlyph {
        width: w,
        height: h,
        bgra_premul,
    }
}

#[inline]
fn color_distance(a: (u8, u8, u8), b: (u8, u8, u8)) -> f32 {
    let dr = a.0 as f32 - b.0 as f32;
    let dg = a.1 as f32 - b.1 as f32;
    let db = a.2 as f32 - b.2 as f32;
    (dr * dr + dg * dg + db * db).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_solid_img(w: i32, h: i32, bg: (u8, u8, u8)) -> RawBgraImage {
        let mut data = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                data[idx] = bg.2;
                data[idx + 1] = bg.1;
                data[idx + 2] = bg.0;
                data[idx + 3] = 255;
            }
        }
        RawBgraImage {
            width: w,
            height: h,
            data,
        }
    }

    fn set_px(img: &mut RawBgraImage, x: i32, y: i32, rgb: (u8, u8, u8)) {
        let idx = ((y * img.width + x) * 4) as usize;
        img.data[idx] = rgb.2;
        img.data[idx + 1] = rgb.1;
        img.data[idx + 2] = rgb.0;
        img.data[idx + 3] = 255;
    }

    #[test]
    fn extracts_dark_and_light_theme_glyphs_and_strips_caret() {
        // 浅色背景 + 黑字 + 右边缘 1px 竖直光标条
        let mut light = make_solid_img(16, 20, (255, 255, 255));
        for y in 5..15 {
            for x in 5..10 {
                set_px(&mut light, x, y, (20, 20, 20));
            }
        }
        // 右侧第 12 列画 1px 全高光标条
        for y in 3..17 {
            set_px(&mut light, 12, y, (0, 0, 0));
        }

        let grab = ScreenRect {
            left: 100,
            top: 200,
            right: 116,
            bottom: 220,
        };
        let inner = ScreenRect {
            left: 3,
            top: 3,
            right: 13,
            bottom: 17,
        };
        let cell = extract_cell_from_buffer(&light, grab, inner, true).unwrap();
        assert!(cell.use_bg_mask);
        assert_eq!(cell.bg_color, (255, 255, 255));
        // 右侧光标列应已被剥离
        assert_eq!(cell.screen_rect.right, 100 + 12);
        let glyph = cell.glyph.unwrap();
        assert_eq!(glyph.width, 9);

        // 深色主题（VS Code）+ 语法高亮亮蓝字
        let mut dark = make_solid_img(16, 20, (30, 30, 30));
        for y in 6..14 {
            for x in 6..10 {
                set_px(&mut dark, x, y, (86, 156, 214));
            }
        }
        let dark_cell = extract_cell_from_buffer(&dark, grab, inner, true).unwrap();
        assert!(dark_cell.use_bg_mask);
        assert_eq!(dark_cell.bg_color, (30, 30, 30));
        assert!(dark_cell.fg_color.2 > 180);
    }

    #[test]
    fn rich_edit_commit_uses_measured_preedit_height_without_clipping_ink() {
        let mut img = make_solid_img(70, 63, (255, 255, 255));
        for y in 16..48 {
            for x in 5..65 {
                set_px(&mut img, x, y, (30, 30, 30));
            }
        }
        let grab = ScreenRect { left: 0, top: 0, right: 70, bottom: 63 };
        let inner = ScreenRect { left: 3, top: 3, right: 67, bottom: 60 };
        let cells = segment_strip_from_buffer(&img, grab, inner, 36.0, 12, true, true);
        assert_eq!(cells.len(), 2);
        for cell in cells {
            assert!(cell.screen_rect.height() <= 40);
            assert!(cell.screen_rect.top <= 16 && cell.screen_rect.bottom >= 48);
        }

        // RichEdit 在英文 Space 后行高突增至 41px 时，非 CJK 单字同样只裁掉空白行，绝不裁笔画
        let mut eng = make_solid_img(24, 51, (255, 255, 255));
        for y in 8..31 {
            for x in 6..16 {
                set_px(&mut eng, x, y, (20, 20, 20));
            }
        }
        let g2 = ScreenRect { left: 0, top: 0, right: 24, bottom: 51 };
        let i2 = ScreenRect { left: 3, top: 3, right: 21, bottom: 48 };
        let eng_cells = segment_strip_from_buffer(&eng, g2, i2, 27.0, 1, false, true);
        assert_eq!(eng_cells.len(), 1);
        assert!(eng_cells[0].screen_rect.height() <= 31);
        assert!(eng_cells[0].screen_rect.top <= 8 && eng_cells[0].screen_rect.bottom >= 31);
    }

    #[test]
    fn segments_multi_char_strip() {
        let mut img = make_solid_img(44, 24, (255, 255, 255));
        // 第一个字符 [5..11]
        for y in 6..18 {
            for x in 5..11 {
                set_px(&mut img, x, y, (30, 30, 30));
            }
        }
        // 第二个字符 [16..22]
        for y in 6..18 {
            for x in 16..22 {
                set_px(&mut img, x, y, (30, 30, 30));
            }
        }
        // 第三个字符 [27..33]
        for y in 6..18 {
            for x in 27..33 {
                set_px(&mut img, x, y, (30, 30, 30));
            }
        }
        let grab = ScreenRect {
            left: 0,
            top: 0,
            right: 44,
            bottom: 24,
        };
        let inner = ScreenRect {
            left: 3,
            top: 3,
            right: 41,
            bottom: 21,
        };
        let cells = segment_strip_from_buffer(&img, grab, inner, 18.0, 14, true, true);
        assert_eq!(cells.len(), 3);
    }

    #[test]
    fn batched_latin_letters_separate_despite_edge_line() {
        let mut img = make_solid_img(38, 46, (255, 255, 255));
        for x in 3..35 {
            set_px(&mut img, x, 42, (64, 64, 64));
            if !(20..22).contains(&x) {
                for y in 11..33 {
                    set_px(&mut img, x, y, (20, 20, 20));
                }
            }
        }
        let grab = ScreenRect { left: 175, top: 288, right: 213, bottom: 334 };
        let inner = ScreenRect { left: 3, top: 3, right: 35, bottom: 43 };
        let cells = segment_strip_from_buffer(&img, grab, inner, 36.0, 2, false, true);
        assert_eq!(cells.len(), 2);
        assert_eq!(cells[0].screen_rect.right, 195);
        assert_eq!(cells[1].screen_rect.left, 197);
        for x in 20..22 {
            set_px(&mut img, x, 18, (190, 190, 190));
        }
        let cells = segment_strip_from_buffer(&img, grab, inner, 36.0, 2, false, true);
        assert_eq!(cells.len(), 2);
        assert_eq!(cells[0].screen_rect.right, 196);
        assert_eq!(cells[1].screen_rect.left, 196);
    }

    #[test]
    fn single_narrow_latin_char_does_not_swallow_previous_letter() {
        // 模拟 "hi"：左边 'h' 在 [4..10]，右边窄字母 'i' 在 [12..14]
        let mut img = make_solid_img(20, 22, (255, 255, 255));
        for y in 5..17 {
            for x in 4..10 {
                set_px(&mut img, x, y, (20, 20, 20));
            }
            for x in 12..14 {
                set_px(&mut img, x, y, (20, 20, 20));
            }
        }
        let grab = ScreenRect {
            left: 100,
            top: 200,
            right: 120,
            bottom: 222,
        };
        let inner = ScreenRect {
            left: 3,
            top: 3,
            right: 17,
            bottom: 19,
        };
        // 英文单字模式 (max_chars = 1, merge_cjk_gaps = false) 只能切出右侧的 'i'，绝不吞入 'h'
        let cells = segment_strip_from_buffer(&img, grab, inner, 18.0, 1, false, true);
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].screen_rect.left, 100 + 12);
        assert_eq!(cells[0].screen_rect.right, 100 + 14);
    }

    #[test]
    fn strips_hidpi_caret_with_gap_while_preserving_narrow_latin_i() {
        // 1. 拼音字母 'n' [4..10] + 1px 空白 [10..11] + 2px HiDPI 抗锯齿光标 [11..13] (覆盖率 ~70%) + 1px 右衬边 [13..14]
        let mut img_n = make_solid_img(18, 22, (255, 255, 255));
        for y in 7..17 {
            for x in 4..10 {
                set_px(&mut img_n, x, y, (25, 25, 25));
            }
        }
        for y in 4..18 {
            set_px(&mut img_n, 11, y, (10, 10, 10));
            set_px(&mut img_n, 12, y, (60, 60, 60));
        }
        let grab_n = ScreenRect {
            left: 100,
            top: 200,
            right: 118,
            bottom: 222,
        };
        let inner_n = ScreenRect {
            left: 3,
            top: 3,
            right: 15,
            bottom: 19,
        };
        let cell_n = extract_cell_from_buffer(&img_n, grab_n, inner_n, true).unwrap();
        assert!(cell_n.screen_rect.right <= 100 + 11);
        assert!(cell_n.screen_rect.left <= 100 + 4);

        // 2. 窄字母 'i' [5..7] + 2px 空白 + 2px 光标 [9..11]：只剥离光标，绝不误删窄字母 'i'
        let mut img_i = make_solid_img(16, 22, (255, 255, 255));
        for y in 6..16 {
            set_px(&mut img_i, 5, y, (20, 20, 20));
            set_px(&mut img_i, 6, y, (20, 20, 20));
        }
        for y in 3..19 {
            set_px(&mut img_i, 9, y, (0, 0, 0));
            set_px(&mut img_i, 10, y, (40, 40, 40));
        }
        let grab_i = ScreenRect {
            left: 200,
            top: 200,
            right: 216,
            bottom: 222,
        };
        let inner_i = ScreenRect {
            left: 3,
            top: 3,
            right: 13,
            bottom: 19,
        };
        let cell_i = extract_cell_from_buffer(&img_i, grab_i, inner_i, true).unwrap();
        assert_eq!(cell_i.screen_rect.left, 200 + 3);
        assert_eq!(cell_i.screen_rect.right, 200 + 9);
        assert!(cell_i.screen_rect.right <= 200 + 9);

        // 3. 仅有 1~2px 孤立全高光标竖线而无任何字母本体时直接返回 None
        let mut img_only_caret = make_solid_img(10, 22, (255, 255, 255));
        for y in 2..20 {
            set_px(&mut img_only_caret, 5, y, (0, 0, 0));
        }
        let grab_c = ScreenRect {
            left: 0,
            top: 0,
            right: 10,
            bottom: 22,
        };
        let inner_c = ScreenRect {
            left: 4,
            top: 2,
            right: 6,
            bottom: 20,
        };
        assert!(extract_cell_from_buffer(&img_only_caret, grab_c, inner_c, true).is_none());
    }

    #[test]
    fn preserves_narrow_latin_j_and_l_with_underline_and_descender() {
        // 1. 小写 'j'：左侧 [3..5] 底部有 2px 左弯钩，右侧 [5..7] 有顶部圆点 + 间隙 + 主竖干
        //    绝对不能把主竖干误判成光标剥离！
        let mut img_j = make_solid_img(14, 24, (255, 255, 255));
        // 顶部圆点
        for y in 4..6 {
            set_px(&mut img_j, 5, y, (20, 20, 20));
            set_px(&mut img_j, 6, y, (20, 20, 20));
        }
        // 主竖干 (中间留 2px 间隙 y=6..8)
        for y in 8..19 {
            set_px(&mut img_j, 5, y, (20, 20, 20));
            set_px(&mut img_j, 6, y, (20, 20, 20));
        }
        // 左下弯钩
        for y in 18..20 {
            set_px(&mut img_j, 3, y, (20, 20, 20));
            set_px(&mut img_j, 4, y, (20, 20, 20));
        }
        let grab_j = ScreenRect {
            left: 100,
            top: 200,
            right: 114,
            bottom: 224,
        };
        let inner_j = ScreenRect {
            left: 3,
            top: 3,
            right: 8,
            bottom: 21,
        };
        let cell_j = extract_cell_inner(&img_j, grab_j, inner_j, true, false).unwrap();
        assert_eq!(cell_j.screen_rect.right, 100 + 8);
        assert!(extract_cell_from_buffer(&img_j, grab_j, inner_j, true).is_some());

        // 2. 带微软拼音底部虚线下划线的小写 'l'：竖干 [5..7]，底部左侧 [3..5] 有虚线点 y=19
        //    必须完整保留 'l' 竖干，不得因为底部有虚线点而把 'l' 当成光标条剥离或丢弃
        let mut img_l = make_solid_img(14, 24, (255, 255, 255));
        for y in 5..18 {
            set_px(&mut img_l, 5, y, (20, 20, 20));
            set_px(&mut img_l, 6, y, (20, 20, 20));
        }
        set_px(&mut img_l, 3, 19, (90, 90, 90));
        set_px(&mut img_l, 4, 19, (90, 90, 90));
        let grab_l = ScreenRect {
            left: 200,
            top: 200,
            right: 214,
            bottom: 224,
        };
        let inner_l = ScreenRect {
            left: 3,
            top: 3,
            right: 8,
            bottom: 21,
        };
        let cell_l_uia = extract_cell_inner(&img_l, grab_l, inner_l, true, false).unwrap();
        assert_eq!(cell_l_uia.screen_rect.right, 200 + 8);
        let cell_l_strip = extract_cell_from_buffer(&img_l, grab_l, inner_l, true).unwrap();
        assert_eq!(cell_l_strip.screen_rect.right, 200 + 8);

        // 3. 小写 'l' [4..6] + 2px 空白 + 2px HiDPI 光标 [8..10]：精准剥离光标 [8..10]，完整保留 'l'
        let mut img_l_caret = make_solid_img(14, 24, (255, 255, 255));
        for y in 6..18 {
            set_px(&mut img_l_caret, 4, y, (20, 20, 20));
            set_px(&mut img_l_caret, 5, y, (20, 20, 20));
        }
        for y in 3..21 {
            set_px(&mut img_l_caret, 8, y, (0, 0, 0));
            set_px(&mut img_l_caret, 9, y, (30, 30, 30));
        }
        let inner_lc = ScreenRect {
            left: 3,
            top: 3,
            right: 11,
            bottom: 21,
        };
        let cell_lc = extract_cell_from_buffer(&img_l_caret, grab_l, inner_lc, true).unwrap();
        assert!(cell_lc.screen_rect.right <= 200 + 8);
        assert!(cell_lc.screen_rect.right >= 200 + 6);
    }

    #[test]
    fn preedit_ignores_distant_repaint_and_keeps_narrow_i() {
        let before = make_solid_img(620, 50, (255,255,255));
        let mut after = before.clone();
        for y in 9..36 {
            for x in 510..545 {
                set_px(&mut after, x, y, (20,20,20));
            }
        }
        let grab = ScreenRect { left: 370, top: 498, right: 990, bottom: 548 };
        let inner = ScreenRect { left: 3, top: 3, right: 617, bottom: 47 };
        let diff = |img: &RawBgraImage| diff_preedit_strip_from_buffers(&before, img, grab, inner, 21, 41.0, true);
        assert!(diff(&after).is_none());
        for y in (9..13).chain(17..38) {
            for x in 26..30 {
                set_px(&mut after, x, y, (20,20,20));
            }
        }
        assert_eq!(diff(&after).unwrap().screen_rect.left, 396);
    }

    #[test]
    fn diff_preedit_strip_handles_frozen_caret_pinyin_caret_narrow_and_midline() {
        let grab = ScreenRect {
            left: 100,
            top: 200,
            right: 220,
            bottom: 224,
        };
        let inner = ScreenRect {
            left: 3,
            top: 2,
            right: 117,
            bottom: 22,
        };

        // 1. 冻结光标行内连续打拼音 n -> ni -> ni'h（带底部连续下划线 y=20）
        // 已有旧汉字在 x=5..16，冻结光标原点从 x=20 开始
        let mut frame0 = make_solid_img(120, 24, (255, 255, 255));
        for y in 6..18 {
            for x in 5..16 {
                set_px(&mut frame0, x, y, (20, 20, 20));
            }
        }
        // 光标在 x=20 闪亮，也不影响后续识别
        for y in 2..22 {
            set_px(&mut frame0, 20, y, (0, 0, 0));
        }

        // frame1: 输入 'n' at x=21..27 + 底部下划线 y=20..22
        let mut frame1 = frame0.clone();
        // 清除旧光标模拟光标消失或被字母替代
        for y in 2..22 {
            set_px(&mut frame1, 20, y, (255, 255, 255));
        }
        for y in 8..18 {
            for x in 21..27 {
                set_px(&mut frame1, x, y, (25, 25, 25));
            }
        }
        for x in 21..28 {
            set_px(&mut frame1, x, 20, (80, 80, 80));
        }
        let cell_n = diff_preedit_strip_from_buffers(
            &frame0,
            &frame1,
            grab,
            inner,
            20,
            18.0,
            true,
        )
        .unwrap();
        assert_eq!(cell_n.screen_rect.left, 100 + 21);
        assert_eq!(cell_n.screen_rect.right, 100 + 27);

        // frame2: 输入 'i' at x=29..31（search_left 推进到 cell_n.right - grab.left - 1 = 26）
        let mut frame2 = frame1.clone();
        for y in 6..18 {
            for x in 29..31 {
                set_px(&mut frame2, x, y, (25, 25, 25));
            }
        }
        for x in 27..32 {
            set_px(&mut frame2, x, 20, (80, 80, 80));
        }
        let cell_i = diff_preedit_strip_from_buffers(
            &frame1,
            &frame2,
            grab,
            inner,
            26,
            18.0,
            true,
        )
        .unwrap();
        assert_eq!(cell_i.screen_rect.left, 100 + 29);
        assert_eq!(cell_i.screen_rect.right, 100 + 31);

        // frame3: 系统自动插撇号 `'` at x=32..33 并追加 'h' at x=35..41（加尾部紧贴 1px 光标 x=42）
        let mut frame3 = frame2.clone();
        for y in 5..9 {
            set_px(&mut frame3, 32, y, (25, 25, 25));
        }
        for y in 6..18 {
            for x in 35..41 {
                set_px(&mut frame3, x, y, (25, 25, 25));
            }
        }
        for y in 2..22 {
            set_px(&mut frame3, 42, y, (0, 0, 0));
        }
        for x in 31..43 {
            set_px(&mut frame3, x, 20, (80, 80, 80));
        }
        let cell_h = diff_preedit_strip_from_buffers(
            &frame2,
            &frame3,
            grab,
            inner,
            30,
            18.0,
            true,
        )
        .unwrap();
        // 必须跳过撇号且剥离 x=42 的全高光标，只切出 'h'
        assert_eq!(cell_h.screen_rect.left, 100 + 35);
        assert!(cell_h.screen_rect.right <= 100 + 42);
        assert!(cell_h.screen_rect.right >= 100 + 41);

        // 2. 纯闪烁光标闪亮或闪灭均返回 None
        let mut blink_on = frame0.clone();
        for y in 2..22 {
            set_px(&mut blink_on, 50, y, (0, 0, 0));
        }
        assert!(
            diff_preedit_strip_from_buffers(&frame0, &blink_on, grab, inner, 45, 18.0, true)
                .is_none()
        );
        assert!(
            diff_preedit_strip_from_buffers(&blink_on, &frame0, grab, inner, 45, 18.0, true)
                .is_none()
        );

        // 3. 冻结光标模式下提取窄字母 'j' 与带下划线 'l'
        let frame_jl0 = make_solid_img(120, 24, (255, 255, 255));
        let mut frame_j = frame_jl0.clone();
        for y in 5..7 {
            set_px(&mut frame_j, 24, y, (20, 20, 20));
            set_px(&mut frame_j, 25, y, (20, 20, 20));
        }
        for y in 9..19 {
            set_px(&mut frame_j, 24, y, (20, 20, 20));
            set_px(&mut frame_j, 25, y, (20, 20, 20));
        }
        for y in 18..20 {
            set_px(&mut frame_j, 22, y, (20, 20, 20));
            set_px(&mut frame_j, 23, y, (20, 20, 20));
        }
        let cell_j = diff_preedit_strip_from_buffers(
            &frame_jl0,
            &frame_j,
            grab,
            inner,
            20,
            18.0,
            true,
        )
        .unwrap();
        assert_eq!(cell_j.screen_rect.left, 100 + 22);
        assert_eq!(cell_j.screen_rect.right, 100 + 26);

        let mut frame_l = frame_jl0.clone();
        for y in 5..18 {
            set_px(&mut frame_l, 24, y, (20, 20, 20));
            set_px(&mut frame_l, 25, y, (20, 20, 20));
        }
        for x in 20..28 {
            set_px(&mut frame_l, x, 20, (80, 80, 80));
        }
        let cell_l = diff_preedit_strip_from_buffers(
            &frame_jl0,
            &frame_l,
            grab,
            inner,
            20,
            18.0,
            true,
        )
        .unwrap();
        assert_eq!(cell_l.screen_rect.left, 100 + 24);
        assert_eq!(cell_l.screen_rect.right, 100 + 26);

        // 4. 行中插入导致右侧原有文字整体右移：accurately pick first span near search_left
        let mut mid_before = make_solid_img(120, 24, (255, 255, 255));
        for k in 0..4 {
            let x0 = 30 + k * 16;
            for y in 6..18 {
                for x in x0..(x0 + 12) {
                    set_px(&mut mid_before, x, y, (20, 20, 20));
                }
            }
        }
        let mut mid_after = make_solid_img(120, 24, (255, 255, 255));
        // 在 x=21..27 插入新拼音 'a'，右侧 4 个汉字向右平移 10px 到 40..104
        for y in 8..18 {
            for x in 21..27 {
                set_px(&mut mid_after, x, y, (20, 20, 20));
            }
        }
        for k in 0..4 {
            let x0 = 40 + k * 16;
            for y in 6..18 {
                for x in x0..(x0 + 12) {
                    set_px(&mut mid_after, x, y, (20, 20, 20));
                }
            }
        }
        let cell_mid = diff_preedit_strip_from_buffers(
            &mid_before,
            &mid_after,
            grab,
            inner,
            20,
            18.0,
            true,
        )
        .unwrap();
        assert_eq!(cell_mid.screen_rect.left, 100 + 21);
        assert_eq!(cell_mid.screen_rect.right, 100 + 27);
    }

    #[test]
    fn diff_preedit_2d_entry_finds_first_pinyin_in_empty_box_and_ignores_placeholder() {
        let grab = ScreenRect {
            left: 400,
            top: 700,
            right: 580,
            bottom: 770,
        };
        let inner = ScreenRect {
            left: 3,
            top: 3,
            right: 177,
            bottom: 67,
        };

        // 1. 空对话框首次输入拼音 'n' at x=14..21, y=20..30 + 右侧闪烁光标 x=23, y=14..34
        let blank = make_solid_img(180, 70, (255, 255, 255));
        let mut with_n = blank.clone();
        for y in 20..30 {
            for x in 14..21 {
                set_px(&mut with_n, x, y, (25, 25, 25));
            }
        }
        for y in 14..34 {
            set_px(&mut with_n, 23, y, (0, 0, 0));
        }
        let m_n = diff_preedit_2d_entry_from_buffers(
            &blank, &with_n, grab, inner, 20.0, false, true,
        )
        .unwrap();
        assert_eq!(m_n.screen_rect.left, 400 + 14);
        assert_eq!(m_n.screen_rect.right, 400 + 21);
        assert!(m_n.screen_rect.height() >= 18);

        // 2. 空对话框首次输入窄字母 'l' at x=14..16, y=18..30（高度 12 < 20*0.82，不得被误判为光标）
        let mut with_l = blank.clone();
        for y in 18..30 {
            set_px(&mut with_l, 14, y, (25, 25, 25));
            set_px(&mut with_l, 15, y, (25, 25, 25));
        }
        let m_l = diff_preedit_2d_entry_from_buffers(
            &blank, &with_l, grab, inner, 20.0, false, true,
        )
        .unwrap();
        assert_eq!(m_l.screen_rect.left, 400 + 14);
        assert_eq!(m_l.screen_rect.right, 400 + 16);

        // 3. 原空框有浅灰多字占位符 "输入消息" at x=14..90，输入 'n' 后占位符消失、仅出现 'n'
        let mut with_placeholder = blank.clone();
        for k in 0..4 {
            let x0 = 14 + k * 18;
            for y in 18..32 {
                for x in x0..(x0 + 14) {
                    set_px(&mut with_placeholder, x, y, (170, 170, 170));
                }
            }
        }
        let m_ph = diff_preedit_2d_entry_from_buffers(
            &with_placeholder,
            &with_n,
            grab,
            inner,
            20.0,
            false,
            true,
        )
        .unwrap();
        assert_eq!(m_ph.screen_rect.left, 400 + 14);
        assert_eq!(m_ph.screen_rect.right, 400 + 21);

        // 4. 纯闪烁光标闪亮或闪灭均返回 None
        let mut only_caret = blank.clone();
        for y in 14..34 {
            set_px(&mut only_caret, 14, y, (0, 0, 0));
        }
        assert!(diff_preedit_2d_entry_from_buffers(
            &blank, &only_caret, grab, inner, 20.0, true, true
        )
        .is_none());
        assert!(diff_preedit_2d_entry_from_buffers(
            &only_caret, &blank, grab, inner, 20.0, true, true
        )
        .is_none());

        // 5. 首键竞态兜底：before == after 且仅有单字母 'n' 时成功提取；但若有多字占位符则严格返回 None
        let m_race = diff_preedit_2d_entry_from_buffers(
            &with_n, &with_n, grab, inner, 20.0, true, true,
        )
        .unwrap();
        assert_eq!(m_race.screen_rect.left, 400 + 14);
        assert_eq!(m_race.screen_rect.right, 400 + 21);
        assert!(diff_preedit_2d_entry_from_buffers(
            &with_placeholder,
            &with_placeholder,
            grab,
            inner,
            20.0,
            true,
            true,
        )
        .is_none());
    }
}

// ===================== 缺陷复现测试（在原始代码 9bceaaa 上失败，修复后通过） =====================
#[cfg(test)]
mod bug_proofs {
    use super::*;

    fn solid(w: i32, h: i32) -> RawBgraImage {
        RawBgraImage {
            width: w,
            height: h,
            data: vec![255u8; (w * h * 4) as usize],
        }
    }

    fn fill(img: &mut RawBgraImage, xs: std::ops::Range<i32>, ys: std::ops::Range<i32>, v: u8) {
        for y in ys {
            for x in xs.clone() {
                let i = ((y * img.width + x) * 4) as usize;
                img.data[i] = v;
                img.data[i + 1] = v;
                img.data[i + 2] = v;
            }
        }
    }

    #[test]
    fn only_blinking_bar_survives_static_placeholder() {
        let mut off = solid(192, 42);
        fill(&mut off, 5..145, 10..29, 125);
        let mut on = off.clone();
        fill(&mut on, 1..4, 5..33, 0);
        assert!(matches!(inspect_empty_entry(&on), EntryFrame::Other));
        for (a, b) in [(&off, &on), (&on, &off)] {
            let EntryFrame::Caret(bar) = inspect_entry_changes(a, Some(b)) else { panic!() };
            assert_eq!((bar.left, bar.top, bar.right, bar.bottom), (1, 5, 4, 33));
        }
        assert!(matches!(inspect_entry_changes(&off, Some(&off)), EntryFrame::Blank));
        fill(&mut on, 10..20, 6..14, 0);
        assert!(matches!(inspect_entry_changes(&on, Some(&off)), EntryFrame::Other));
    }

    #[test]
    fn chat_entry_distinguishes_blink_from_glyphs() {
        let mut img = solid(145, 42);
        assert!(matches!(inspect_empty_entry(&img), EntryFrame::Blank));
        fill(&mut img, 1..4, 5..33, 0);
        let EntryFrame::Caret(r) = inspect_empty_entry(&img) else { panic!() };
        assert_eq!((r.left, r.top, r.right, r.bottom), (1, 5, 4, 33));
        fill(&mut img, 1..4, 9..12, 255);
        assert!(matches!(inspect_empty_entry(&img), EntryFrame::Other));
        fill(&mut img, 6..14, 16..28, 0);
        assert!(matches!(inspect_empty_entry(&img), EntryFrame::Other));
    }

    /// BUG-04：HiDPI（150%~300%）下光标宽 3px，微信拼音行带 Diff 把光标闪亮当成新拼音字母上浮。
    #[test]
    fn bug04_preedit_line_ignores_three_pixel_caret_blink() {
        let blank = solid(80, 32);
        let mut blink = blank.clone();
        fill(&mut blink, 14..17, 5..25, 0);
        let grab = ScreenRect { left: 0, top: 0, right: 80, bottom: 32 };
        let line = ScreenRect { left: 4, top: 5, right: 76, bottom: 25 };
        let cell = diff_preedit_strip_from_buffers(&blank, &blink, grab, line, 4, 20.0, true);
        assert!(
            cell.is_none(),
            "3px 光标闪亮被当成字母: {:?}",
            cell.map(|c| c.screen_rect)
        );
    }

    /// BUG-05：微信空对话框首个拼音字母右侧紧跟 3px 光标时，被抓出来上浮的是光标而不是字母。
    #[test]
    fn bug05_empty_box_first_letter_not_replaced_by_three_pixel_caret() {
        let blank = solid(80, 42);
        let mut frame = blank.clone();
        fill(&mut frame, 10..13, 14..26, 30); // 字母（矮）
        fill(&mut frame, 16..19, 8..28, 0); // 3px 全高光标
        let grab = ScreenRect { left: 0, top: 0, right: 80, bottom: 42 };
        let inner = ScreenRect { left: 3, top: 3, right: 77, bottom: 39 };
        let m = diff_preedit_2d_entry_from_buffers(&blank, &frame, grab, inner, 20.0, true, true);
        assert_eq!(
            m.map(|m| (m.screen_rect.left, m.screen_rect.right)),
            Some((10, 13))
        );
    }

    /// BUG-23：`segment_strip_from_buffer` 缺少 `inner_rel` 越界与缓冲字节长度校验，
    /// 当上层传入越界区域或截断缓冲时直接索引 `img.get_rgb` panic 导致整个后台定位线程崩溃。
    #[test]
    fn bug23_segment_strip_oob_or_truncated_buffer_must_not_panic() {
        let valid = solid(20, 24);
        let grab = ScreenRect { left: 0, top: 0, right: 20, bottom: 24 };
        let oob = ScreenRect { left: 3, top: 3, right: 25, bottom: 21 };
        assert!(segment_strip_from_buffer(&valid, grab, oob, 18.0, 4, true, true).is_empty());

        let truncated = RawBgraImage { width: 20, height: 24, data: vec![255; 16] };
        let inner = ScreenRect { left: 3, top: 3, right: 17, bottom: 21 };
        assert!(segment_strip_from_buffer(&truncated, grab, inner, 18.0, 4, true, true).is_empty());
    }
}
