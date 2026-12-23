//! 纯内存的“按键前 / 按键后”画面差分：找出新画出来的字，并剥离各种形状的光标。
//!
//! 光标形态（竖线、实心块、空心块、下划线）统一按“变化区域最右端的规则几何形状”识别；
//! 中间插入时改为查找最左侧新出现的整高竖条/色块。闪烁只改变光标本身，剥离后没有墨迹，自然忽略。

use crate::capture::{RawBgraImage, ScreenRect};
use crate::config::MAX_IME_COMMIT_GLYPHS;

/// 通道差超过该值视为像素变化 / 前景墨迹。
const THRESH: u8 = 28;
/// 单行文字（含 HiDPI 大字号）的高度上限；更高的变化区域是滚屏、弹窗或整页重绘。
const MAX_LINE: i32 = 72;
/// 一次按键最多允许的变化像素，超过即视为大面积重绘。
const MAX_CHANGED: usize = 30_000;
const MAX_CLUSTERS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorShape {
    Bar,
    Block,
    Hollow,
    Underline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub shape: CursorShape,
    pub rect: ScreenRect,
}

#[derive(Debug, Clone)]
pub struct Found {
    /// 图像内坐标，从左到右。
    pub glyphs: Vec<ScreenRect>,
    pub cursor: Option<Cursor>,
    pub bg: (u8, u8, u8),
    /// 带下划线的输入法预编辑（内联拼音）。
    pub preedit: bool,
    /// 按方块字切分出的整词上屏（同步上浮、可达 8 字）；逐键连打不算。
    pub commit: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Request {
    /// 尚未配对画面的打字按键数（快速连打时一次差分可能包含多个字）。
    pub keys: usize,
    /// 这批按键含空格或数字：可能是输入法整词上屏。
    pub may_commit: bool,
    /// 本窗口上次识别到的光标（图像内坐标）。
    pub hint: Option<Cursor>,
    /// 是否为带下划线的预编辑文字出动画（`ime_show_pinyin`）。
    pub preedit: bool,
}

#[derive(Debug)]
pub enum Outcome {
    Found(Found),
    /// 没有新字：无变化、光标闪烁/移动，或还没画出来。
    Nothing,
    /// 大面积重绘：应丢弃并以新画面为基线。
    Redraw,
}

fn rgb(img: &RawBgraImage, x: i32, y: i32) -> [u8; 3] {
    let i = (y as usize * img.width as usize + x as usize) * 4;
    [img.data[i], img.data[i + 1], img.data[i + 2]]
}

fn differs(a: [u8; 3], b: [u8; 3]) -> bool {
    a.iter().zip(b).any(|(&x, y)| x.abs_diff(y) > THRESH)
}

fn valid(img: &RawBgraImage) -> bool {
    img.width > 0 && img.height > 0 && img.data.len() >= (img.width * img.height * 4) as usize
}

type Band = (i32, i32, Vec<(i32, i32)>);

/// 变化像素按行带、再按水平间距聚成若干块。
fn clusters(before: &RawBgraImage, after: &RawBgraImage) -> Option<Vec<ScreenRect>> {
    let w = after.width;
    let stride = w as usize * 4;
    let mut total = 0usize;
    // (顶, 底, 各行的变化区间)
    let mut bands: Vec<Band> = Vec::new();
    for y in 0..after.height {
        let range = y as usize * stride..(y as usize + 1) * stride;
        if before.data[range.clone()] == after.data[range] {
            continue;
        }
        let mut spans: Vec<(i32, i32)> = Vec::new();
        for x in 0..w {
            if !differs(rgb(before, x, y), rgb(after, x, y)) {
                continue;
            }
            total += 1;
            match spans.last_mut() {
                Some(s) if x - s.1 <= 2 => s.1 = x + 1,
                _ => spans.push((x, x + 1)),
            }
        }
        if total > MAX_CHANGED {
            return None;
        }
        if spans.is_empty() {
            continue;
        }
        match bands.last_mut() {
            Some(b) if y - b.1 <= 2 => {
                b.1 = y + 1;
                b.2.extend(spans);
            }
            _ => bands.push((y, y + 1, spans)),
        }
    }
    let mut out = Vec::new();
    for (top, bottom, mut spans) in bands {
        if bottom - top > MAX_LINE {
            return None;
        }
        spans.sort_unstable();
        let gap = (bottom - top).clamp(12, 40);
        let mut cur = spans[0];
        for &s in &spans[1..] {
            if s.0 - cur.1 <= gap {
                cur.1 = cur.1.max(s.1);
            } else {
                out.push(ScreenRect {
                    left: cur.0,
                    top,
                    right: cur.1,
                    bottom,
                });
                cur = s;
            }
        }
        out.push(ScreenRect {
            left: cur.0,
            top,
            right: cur.1,
            bottom,
        });
        if out.len() > MAX_CLUSTERS {
            return None;
        }
    }
    Some(out)
}

/// 变化块所在行左右一段里出现最多的颜色（不看上下，避开输入框边框与焦点环）。
fn background(img: &RawBgraImage, r: ScreenRect) -> (u8, u8, u8) {
    let mut counts: Vec<([u8; 3], u32)> = Vec::new();
    let reach = (2 * (r.bottom - r.top)).max(24);
    for y in r.top.max(0)..r.bottom.min(img.height) {
        for x in (r.left - reach).max(0)..(r.right + reach).min(img.width) {
            let p = rgb(img, x, y);
            if let Some(i) = counts.iter().position(|c| !differs(c.0, p)) {
                counts[i].1 += 1;
            } else if counts.len() < 64 {
                counts.push((p, 1));
            }
        }
    }
    let p = counts.iter().max_by_key(|c| c.1).map_or([0; 3], |c| c.0);
    (p[2], p[1], p[0])
}

/// 一列墨迹：最高、最低与最长连续段。
#[derive(Clone, Copy, Default)]
struct Column {
    top: i32,
    bottom: i32,
    count: i32,
    run: i32,
    run_top: i32,
}

fn columns(img: &RawBgraImage, r: ScreenRect, bg: (u8, u8, u8)) -> Vec<Column> {
    let bg = [bg.2, bg.1, bg.0];
    (r.left..r.right)
        .map(|x| {
            let mut c = Column::default();
            let mut run = 0;
            for y in r.top..r.bottom {
                if differs(rgb(img, x, y), bg) {
                    if c.count == 0 {
                        c.top = y;
                    }
                    c.count += 1;
                    c.bottom = y + 1;
                    run += 1;
                    if run > c.run {
                        c.run = run;
                        c.run_top = y + 1 - run;
                    }
                } else {
                    run = 0;
                }
            }
            c
        })
        .collect()
}

/// 该列是否只含位于底部的细横线。
fn thin_bottom(c: &Column, r: ScreenRect) -> bool {
    c.count > 0 && c.bottom - c.top <= 4 && c.bottom >= r.bottom - 1
}

/// 识别结束于 `cols[..end]` 末尾的光标形状，返回 `(起始列, 光标)`。
fn cursor_ending_at(
    cols: &[Column],
    end: usize,
    r: ScreenRect,
    hint: Option<Cursor>,
) -> Option<(usize, Cursor)> {
    let h = r.bottom - r.top;
    let last = cols[..end].last()?;
    let make = |start: usize, shape, top, bottom| {
        (
            start,
            Cursor {
                shape,
                rect: ScreenRect {
                    left: r.left + start as i32,
                    top,
                    right: r.left + end as i32,
                    bottom,
                },
            },
        )
    };
    // 下划线：一串只有底部细线的列。
    if thin_bottom(last, r) {
        let mut start = end - 1;
        while start > 0 && thin_bottom(&cols[start - 1], r) && cols[start - 1].top == last.top {
            start -= 1;
        }
        // 下划线光标比字形位置更低；若左侧有墨迹则必须低于其主体。
        let wide = end - start >= 4;
        return wide.then(|| make(start, CursorShape::Underline, last.top, last.bottom));
    }
    let tall = |c: &Column| {
        let need = match hint {
            Some(k) if k.shape != CursorShape::Underline => k.rect.height() - 1,
            _ => (h * 9 / 10).max(10),
        };
        c.run >= need.max(8)
    };
    if !tall(last) {
        return None;
    }
    let (top, bottom) = (last.run_top, last.run_top + last.run);
    // 实心块：连续多列整高填满。
    let same = |c: &Column| {
        tall(c) && (c.run_top - top).abs() <= 1 && (c.run_top + c.run - bottom).abs() <= 1
    };
    let mut start = end - 1;
    while start > 0 && same(&cols[start - 1]) {
        start -= 1;
    }
    let width = end - start;
    if width >= 4 {
        return (width as i32 <= h * 2).then(|| make(start, CursorShape::Block, top, bottom));
    }
    // 空心块：右边框 + 若干只有上下两条边的列 + 左边框。
    let edge_only = |c: &Column| {
        c.count >= 2 && c.count <= 4 && (c.top - top).abs() <= 1 && (c.bottom - bottom).abs() <= 1
    };
    let mut mid = start;
    while mid > 0 && edge_only(&cols[mid - 1]) {
        mid -= 1;
    }
    if start - mid >= 3 && mid > 0 && same(&cols[mid - 1]) {
        return Some(make(mid - 1, CursorShape::Hollow, top, bottom));
    }
    Some(make(start, CursorShape::Bar, top, bottom))
}

/// 实心圆点（密码掩码）。
fn looks_like_bullet(
    img: &RawBgraImage,
    g: ScreenRect,
    bg: (u8, u8, u8),
    line: ScreenRect,
) -> bool {
    let (w, h) = (g.right - g.left, g.bottom - g.top);
    if !(5..=20).contains(&w) || !(5..=20).contains(&h) || (w - h).abs() > 2 {
        return false;
    }
    let cols = columns(img, g, bg);
    let ink: i32 = cols.iter().map(|c| c.count).sum();
    // 圆的填充率约 0.79；方块接近 1，字母远低于 0.65。
    let round = ink * 100 >= w * h * 62 && ink * 100 <= w * h * 92;
    let solid_columns = cols.iter().all(|c| c.run == c.count);
    let centred = {
        let mid = (g.top + g.bottom) / 2;
        let lh = line.bottom - line.top;
        mid > line.top + lh / 5 && mid < line.bottom - lh / 5
    };
    // 圆点的每一行也只有一段连续墨迹（排除 w、m 等字母）。
    let paper = [bg.2, bg.1, bg.0];
    let solid_rows = (g.top..g.bottom).all(|y| {
        let ink = |x| differs(rgb(img, x, y), paper);
        (g.left..g.right)
            .filter(|&x| ink(x) && (x == g.left || !ink(x - 1)))
            .count()
            <= 1
    });
    round && solid_columns && solid_rows && centred
}

/// 星号（Tk 密码框 `show="*"` 的掩码）：小、位于行的上半部（底部明显高于基线）、
/// 中间有一根从上到下的竖笔，并且上下都有向两侧伸出的斜笔，左右近似对称。
fn looks_like_asterisk(
    img: &RawBgraImage,
    g: ScreenRect,
    bg: (u8, u8, u8),
    line: ScreenRect,
) -> bool {
    let (w, h) = (g.right - g.left, g.bottom - g.top);
    if !(5..=14).contains(&w) || !(5..=12).contains(&h) {
        return false;
    }
    let lh = line.bottom - line.top;
    if lh < 10 || g.bottom > line.bottom - lh / 4 {
        return false;
    }
    let paper = [bg.2, bg.1, bg.0];
    let ink = |x: i32, y: i32| differs(rgb(img, x, y), paper);
    let rows: Vec<Vec<bool>> = (g.top..g.bottom)
        .map(|y| (g.left..g.right).map(|x| ink(x, y)).collect())
        .collect();
    let h = h as usize;
    let w = w as usize;
    // 竖笔：某一列在几乎每一行都有墨迹。
    let stem = (0..w).find(|&x| rows.iter().filter(|r| r[x]).count() * 10 >= h * 9);
    let Some(stem) = stem else { return false };
    if stem < w / 4 || stem > w * 3 / 4 {
        return false;
    }
    let side = |row: &Vec<bool>| {
        (
            row[..stem].iter().any(|&b| b),
            row[stem + 1..].iter().any(|&b| b),
        )
    };
    let upper = rows[..h / 2]
        .iter()
        .any(|r| matches!(side(r), (true, true)));
    let lower = rows[h / 2..]
        .iter()
        .any(|r| matches!(side(r), (true, true)));
    // 顶部与底部只有竖笔（或接近），不是贯穿的横笔。
    let narrow = |row: &Vec<bool>| row.iter().filter(|&&b| b).count() * 2 <= w;
    upper && lower && narrow(&rows[0]) && narrow(&rows[h - 1])
}

/// 块光标移开后露出原来被反色的旧字（vim 普通模式 hjkl 等）：
/// 按键前的像素恰好是按键后像素在“背景色 <-> 光标色”之间的镜像（含抗锯齿过渡色）。
fn uncovered_by_block(
    before: &RawBgraImage,
    after: &RawBgraImage,
    g: ScreenRect,
    bg: (u8, u8, u8),
) -> bool {
    let bg = [bg.2, bg.1, bg.0];
    let mut block = [0i32; 3];
    let mut blank = 0;
    for y in g.top..g.bottom {
        for x in g.left..g.right {
            if !differs(rgb(after, x, y), bg) {
                let p = rgb(before, x, y);
                (0..3).for_each(|c| block[c] += i32::from(p[c]));
                blank += 1;
            }
        }
    }
    if blank == 0 {
        return false;
    }
    block = block.map(|v| v / blank);
    if (0..3).all(|c| (block[c] - i32::from(bg[c])).abs() < 60) {
        return false;
    }
    let (mut error, mut n) = (0i64, 0i64);
    for y in g.top..g.bottom {
        for x in g.left..g.right {
            let (a, b) = (rgb(after, x, y), rgb(before, x, y));
            for c in 0..3 {
                let mirrored = (block[c] + i32::from(bg[c]) - i32::from(a[c])).clamp(0, 255);
                error += i64::from((mirrored - i32::from(b[c])).abs());
                n += 1;
            }
        }
    }
    error < 30 * n
}

/// 在一个变化块里提取新字。
fn analyse(
    before: &RawBgraImage,
    after: &RawBgraImage,
    r: ScreenRect,
    req: &Request,
    preedit: bool,
) -> Option<Found> {
    let h = r.bottom - r.top;
    let bg = background(after, r);
    let cols = columns(after, r, bg);
    let keys = req.keys.max(1);
    // 单个字允许的最大变化宽度：字 + 新旧光标格。
    let line_h = h.max(req.hint.map_or(14, |c| c.rect.height())).max(14);
    let max_w = if req.may_commit {
        line_h * (MAX_IME_COMMIT_GLYPHS as i32 + 2)
    } else {
        line_h * (2 + keys as i32)
    };
    let last_ink = cols.iter().rposition(|c| c.count > 0)?;
    let mut end = last_ink + 1;
    let mut cursor = None;
    let need = req
        .hint
        .map_or((h * 9 / 10).max(10), |c| c.rect.height() - 1);
    let trailing = cursor_ending_at(&cols, end, r, req.hint);
    // 行中插入：后面的旧字整体右移，光标落在变化区域内部（跳过旧光标列的整高形状，
    // 且明显高于右侧的文字）。
    let inside = (3.min(cols.len())..cols.len()).find(|&i| {
        cols[i].run >= need
            && cols[i + 1..]
                .iter()
                .filter(|c| c.count > 0)
                .take(12)
                .filter(|c| c.run + 2 <= cols[i].run)
                .count()
                >= 3
    });
    if r.right - r.left > max_w || (trailing.is_none() && inside.is_some()) {
        let at =
            inside.or_else(|| (3.min(cols.len())..cols.len()).find(|&i| cols[i].run >= need))?;
        let mut stop = at + 1;
        while stop < cols.len() && cols[stop].run >= need {
            stop += 1;
        }
        let (start, c) = cursor_ending_at(&cols, stop, r, req.hint)?;
        if start as i32 > max_w {
            return None;
        }
        end = start;
        cursor = Some(c);
    } else if let Some((start, c)) = trailing {
        end = start;
        cursor = Some(c);
    }

    // 剩余墨迹按空列分段。
    let mut segments: Vec<ScreenRect> = Vec::new();
    let mut open = false;
    for (i, c) in cols[..end].iter().enumerate() {
        if c.count == 0 {
            open = false;
            continue;
        }
        let x = r.left + i as i32;
        match segments.last_mut() {
            Some(s) if open => {
                s.right = x + 1;
                s.top = s.top.min(c.top);
                s.bottom = s.bottom.max(c.bottom);
            }
            _ => segments.push(ScreenRect {
                left: x,
                top: c.top,
                right: x + 1,
                bottom: c.bottom,
            }),
        }
        open = true;
    }
    // 只保留真正发生变化的段（块内未变化的旧字不参与）。
    segments.retain(|s| {
        let mut changed = 0;
        for y in r.top..r.bottom {
            for x in s.left..s.right {
                changed += i32::from(differs(rgb(before, x, y), rgb(after, x, y)));
            }
        }
        changed >= 3
    });
    let line = cursor.map_or(r, |c| {
        if c.shape == CursorShape::Underline {
            r
        } else {
            c.rect
        }
    });
    if segments
        .iter()
        .any(|&g| looks_like_bullet(after, g, bg, line) || looks_like_asterisk(after, g, bg, line))
    {
        return None;
    }
    // 预编辑会原地改写（拼音 -> 候选汉字），下划线本身就是“正在输入”的证据。
    let underlined = preedit
        || segments
            .iter()
            .copied()
            .reduce(join)
            .is_some_and(|u| underline_below(after, u, bg).is_some());
    if !underlined {
        segments.retain(|&s| !uncovered_by_block(before, after, s, bg));
    }
    // 没有光标形状时，原处必须基本空白（或是实心块光标）：否则是标尺、状态栏在改数字。
    // 很矮的“竖条”多半是数字 1 / 字母 l，不能当作光标证据。
    if !underlined
        && cursor.is_none_or(|c| c.shape == CursorShape::Bar && c.rect.bottom - c.rect.top < 13)
    {
        segments.retain(|&s| {
            let ink: i32 = columns(before, s, bg).iter().map(|c| c.count).sum();
            let area = (s.right - s.left) * (s.bottom - s.top);
            ink * 100 <= area * 12 || ink * 100 >= area * 75
        });
    }
    let union = segments.iter().copied().reduce(join)?;
    let (uw, uh) = (union.right - union.left, union.bottom - union.top);
    if uw > max_w || uh > MAX_LINE {
        return None;
    }
    // 整段下方有贯通细线：输入法预编辑（内联拼音）。去掉下划线后只取文字本身。
    if let Some(line_top) = (!preedit)
        .then(|| underline_below(after, union, bg))
        .flatten()
    {
        if !req.preedit {
            return None;
        }
        let text = ScreenRect {
            bottom: r.bottom.min(line_top),
            ..r
        };
        let mut found = analyse(before, after, text, req, true)?;
        found.preedit = true;
        return Some(found);
    }

    // CJK 近似方形。只有方块字数多于按键数才认为是整词上屏（否则是带空格的快速连打）。
    let square = (uw as f32 / uh.max(line_h * 3 / 4) as f32).round() as i32;
    let commit = req.may_commit && uw * 2 >= uh * 3 && uh >= 9 && square as usize > keys;
    let glyphs = if commit {
        let n = square.min(MAX_IME_COMMIT_GLYPHS as i32);
        (0..n)
            .map(|i| ScreenRect {
                left: union.left + uw * i / n,
                right: union.left + uw * (i + 1) / n,
                ..union
            })
            .collect()
    } else {
        // 连打：按最大间隙保留最多 keys 段，其余合并（引号、百分号等由多段组成）。
        while segments.len() > keys {
            let i =
                (1..segments.len()).min_by_key(|&i| segments[i].left - segments[i - 1].right)?;
            let merged = join(segments[i - 1], segments[i]);
            segments[i - 1] = merged;
            segments.remove(i);
        }
        segments
    };
    Some(Found {
        glyphs,
        cursor,
        bg,
        preedit: false,
        commit,
    })
}

/// 紧贴 `g` 下缘（或在其内最下几行）且止于文字右端的细线：返回细线所在行。
/// 一直向右延伸的是输入框边框、表格线，不算。
fn underline_below(img: &RawBgraImage, g: ScreenRect, bg: (u8, u8, u8)) -> Option<i32> {
    let (w, h) = (g.right - g.left, g.bottom - g.top);
    if w < 1 || h < 7 {
        return None;
    }
    let paper = [bg.2, bg.1, bg.0];
    let inked = |from: i32, to: i32, y: i32| {
        (from.max(0)..to.min(img.width))
            .filter(|&x| differs(rgb(img, x, y), paper))
            .count() as i32
    };
    // 窄字母（i、l）自身太细，借左侧已有的预编辑下划线一起判断。
    let (left, w) = if w < 8 && inked(g.left - 6, g.left, g.bottom - 1) == 6 {
        (g.left - 6, w + 6)
    } else {
        (g.left, w)
    };
    if w < 3 {
        return None;
    }
    let first = (g.bottom - 3).max(g.top + 6);
    let line = (first..(g.bottom + 4).min(img.height))
        .find(|&y| inked(left, g.right, y) * 100 >= w * 95)?;
    // 字脚与下划线之间至少有一行大部分留白（下伸字母会穿过一部分）。
    let gap = (line - 3..line).any(|y| inked(left, g.right, y) * 100 <= w * 45);
    (gap && inked(g.right + 3, g.right + 9, line) <= 1).then_some(line)
}

fn join(a: ScreenRect, b: ScreenRect) -> ScreenRect {
    ScreenRect {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

/// 比较两帧同一区域，返回新打出来的字。
///
/// 拼写检查的红色波浪线会随按键整词出现或消失，使变化区域远大于一个字；
/// 直接比较找不到时，忽略红色像素的增删再比一次。
pub fn find_typed(before: &RawBgraImage, after: &RawBgraImage, req: Request) -> Outcome {
    match find_exact(before, after, req) {
        Outcome::Found(found) => Outcome::Found(found),
        first => match without_red_marks(before, after) {
            Some((b, a)) => match find_exact(&b, &a, req) {
                Outcome::Found(found) => Outcome::Found(found),
                _ => first,
            },
            None => first,
        },
    }
}

/// 把“一帧是红色、另一帧不是”的像素抹平；没有这样的像素时返回 `None`。
fn without_red_marks(
    before: &RawBgraImage,
    after: &RawBgraImage,
) -> Option<(RawBgraImage, RawBgraImage)> {
    if !valid(before) || !valid(after) || before.data.len() != after.data.len() {
        return None;
    }
    // BGRA。
    let red = |p: &[u8]| i32::from(p[2]) - i32::from(p[0].max(p[1])) > 20;
    let copy = |i: &RawBgraImage| RawBgraImage {
        width: i.width,
        height: i.height,
        data: i.data.clone(),
    };
    let (mut b, mut a) = (copy(before), copy(after));
    let mut touched = false;
    for (p, q) in b.data.chunks_exact_mut(4).zip(a.data.chunks_exact_mut(4)) {
        match (red(p), red(q)) {
            (true, false) => p.copy_from_slice(q),
            (false, true) => q.copy_from_slice(p),
            _ => continue,
        }
        touched = true;
    }
    touched.then_some((b, a))
}

fn find_exact(before: &RawBgraImage, after: &RawBgraImage, req: Request) -> Outcome {
    if !valid(before)
        || !valid(after)
        || before.width != after.width
        || before.height != after.height
    {
        return Outcome::Redraw;
    }
    let Some(list) = clusters(before, after) else {
        return Outcome::Redraw;
    };
    // 优先：靠近上次光标 > 带光标形状 > 靠上（标尺、状态栏通常在底部）。
    let best = list
        .into_iter()
        .filter_map(|r| analyse(before, after, r, &req, false))
        .min_by_key(|f| {
            let g = f.glyphs[0];
            let near = req.hint.map_or(1, |c| {
                let close = (g.top + g.bottom - c.rect.top - c.rect.bottom).abs() / 2
                    <= c.rect.height().max(12)
                    && (g.left - c.rect.left).abs() <= 4 * c.rect.height().max(12);
                i32::from(!close)
            });
            (near, f.cursor.is_none(), g.top)
        });
    best.map_or(Outcome::Nothing, Outcome::Found)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    const W: i32 = 240;
    const H: i32 = 80;

    #[derive(Clone, Copy)]
    struct Theme {
        bg: [u8; 3],
        fg: [u8; 3],
    }
    const DARK: Theme = Theme {
        bg: [20, 20, 20],
        fg: [220, 220, 220],
    };
    const LIGHT: Theme = Theme {
        bg: [255, 255, 255],
        fg: [0, 0, 0],
    };
    const COLOUR: Theme = Theme {
        bg: [54, 43, 0],
        fg: [0, 153, 133],
    };

    fn blank(t: Theme) -> RawBgraImage {
        let px = [t.bg[0], t.bg[1], t.bg[2], 255];
        RawBgraImage {
            width: W,
            height: H,
            data: px.repeat((W * H) as usize),
        }
    }

    fn fill(img: &mut RawBgraImage, t: [u8; 3], x: i32, y: i32, w: i32, h: i32) {
        for yy in y..y + h {
            for xx in x..x + w {
                let i = ((yy * img.width + xx) * 4) as usize;
                img.data[i..i + 3].copy_from_slice(&t);
            }
        }
    }

    /// 8x16 字格里的 “n” 形字母，格子左上角 (x, 20)。
    fn letter(img: &mut RawBgraImage, t: Theme, x: i32) {
        fill(img, t.fg, x + 1, 24, 2, 9);
        fill(img, t.fg, x + 3, 24, 3, 2);
        fill(img, t.fg, x + 5, 25, 2, 8);
    }

    fn cjk(img: &mut RawBgraImage, t: Theme, x: i32) {
        fill(img, t.fg, x + 1, 21, 14, 2);
        fill(img, t.fg, x + 7, 21, 2, 14);
        fill(img, t.fg, x + 2, 28, 12, 2);
        fill(img, t.fg, x + 1, 33, 14, 2);
    }

    fn cursor(img: &mut RawBgraImage, t: Theme, shape: CursorShape, x: i32) {
        match shape {
            CursorShape::Bar => fill(img, t.fg, x, 20, 1, 16),
            CursorShape::Block => fill(img, t.fg, x, 20, 8, 16),
            CursorShape::Underline => fill(img, t.fg, x, 34, 8, 2),
            CursorShape::Hollow => {
                fill(img, t.fg, x, 20, 8, 1);
                fill(img, t.fg, x, 35, 8, 1);
                fill(img, t.fg, x, 20, 1, 16);
                fill(img, t.fg, x + 7, 20, 1, 16);
            }
        }
    }

    fn typed(t: Theme, shape: CursorShape) -> (RawBgraImage, RawBgraImage) {
        let (mut a, mut b) = (blank(t), blank(t));
        letter(&mut a, t, 40);
        letter(&mut b, t, 40);
        cursor(&mut a, t, shape, 48);
        letter(&mut b, t, 48);
        cursor(&mut b, t, shape, 56);
        (a, b)
    }

    fn req() -> Request {
        Request {
            keys: 1,
            ..Request::default()
        }
    }

    fn found(o: Outcome) -> Found {
        match o {
            Outcome::Found(f) => f,
            other => panic!("expected glyphs, got {other:?}"),
        }
    }

    #[test]
    fn every_cursor_shape_is_stripped_on_every_theme() {
        for t in [DARK, LIGHT, COLOUR] {
            for shape in [
                CursorShape::Bar,
                CursorShape::Block,
                CursorShape::Hollow,
                CursorShape::Underline,
            ] {
                let (a, b) = typed(t, shape);
                let f = found(find_typed(&a, &b, req()));
                assert_eq!(f.glyphs.len(), 1, "{shape:?}");
                let g = f.glyphs[0];
                assert_eq!(
                    (g.left, g.right, g.top, g.bottom),
                    (49, 55, 24, 33),
                    "{shape:?}"
                );
                assert_eq!(f.cursor.map(|c| c.shape), Some(shape));
            }
        }
    }

    #[test]
    fn blinking_and_moving_cursors_never_become_glyphs() {
        for shape in [
            CursorShape::Bar,
            CursorShape::Block,
            CursorShape::Hollow,
            CursorShape::Underline,
        ] {
            let off = blank(DARK);
            let mut on = blank(DARK);
            cursor(&mut on, DARK, shape, 48);
            let mut moved = blank(DARK);
            cursor(&mut moved, DARK, shape, 56);
            for (a, b) in [(&off, &on), (&on, &off), (&on, &moved), (&on, &on)] {
                assert!(
                    matches!(find_typed(a, b, req()), Outcome::Nothing),
                    "{shape:?}"
                );
            }
        }
    }

    #[test]
    fn glyph_appears_while_cursor_is_blinked_off() {
        let mut a = blank(LIGHT);
        let mut b = blank(LIGHT);
        cursor(&mut a, LIGHT, CursorShape::Bar, 48);
        letter(&mut b, LIGHT, 48);
        let f = found(find_typed(&a, &b, req()));
        assert_eq!(f.glyphs[0].left, 49);
    }

    #[test]
    fn multi_char_cjk_commit_is_split_into_characters() {
        let (mut a, mut b) = (blank(LIGHT), blank(LIGHT));
        cursor(&mut a, LIGHT, CursorShape::Bar, 40);
        for i in 0..4 {
            cjk(&mut b, LIGHT, 40 + i * 16);
        }
        cursor(&mut b, LIGHT, CursorShape::Bar, 105);
        let f = found(find_typed(
            &a,
            &b,
            Request {
                keys: 1,
                may_commit: true,
                hint: None,
                preedit: false,
            },
        ));
        assert_eq!(f.glyphs.len(), 4);
        assert!(f.commit, "a whole CJK word committed");
        assert!(f
            .glyphs
            .iter()
            .all(|g| (12..=17).contains(&(g.right - g.left))));
    }

    #[test]
    fn fast_typing_keeps_each_letter() {
        let (mut a, mut b) = (blank(DARK), blank(DARK));
        cursor(&mut a, DARK, CursorShape::Block, 40);
        for i in 0..3 {
            letter(&mut b, DARK, 40 + i * 8);
        }
        cursor(&mut b, DARK, CursorShape::Block, 64);
        let f = found(find_typed(&a, &b, Request { keys: 3, ..req() }));
        assert_eq!(f.glyphs.len(), 3);
    }

    #[test]
    fn mid_line_insert_takes_only_the_new_character() {
        let (mut a, mut b) = (blank(LIGHT), blank(LIGHT));
        cursor(&mut a, LIGHT, CursorShape::Bar, 40);
        cursor(&mut b, LIGHT, CursorShape::Bar, 48);
        letter(&mut b, LIGHT, 40);
        for i in 0..14 {
            letter(&mut a, LIGHT, 41 + i * 8);
            letter(&mut b, LIGHT, 49 + i * 8);
        }
        let f = found(find_typed(&a, &b, req()));
        assert_eq!(f.glyphs.len(), 1);
        assert_eq!(f.glyphs[0].left, 41);
    }

    #[test]
    fn large_redraws_and_scrolls_are_rejected() {
        let a = blank(DARK);
        let mut scrolled = blank(DARK);
        for row in 0..4 {
            for i in 0..28 {
                fill(&mut scrolled, DARK.fg, i * 8 + 1, row * 20 + 2, 6, 18);
            }
        }
        assert!(matches!(find_typed(&a, &scrolled, req()), Outcome::Redraw));
        let mut banner = blank(DARK);
        fill(&mut banner, [0, 0, 200], 0, 10, W, 40);
        assert!(!matches!(find_typed(&a, &banner, req()), Outcome::Found(_)));
        let small = RawBgraImage {
            width: 4,
            height: 4,
            data: vec![0; 64],
        };
        assert!(matches!(find_typed(&a, &small, req()), Outcome::Redraw));
    }

    #[test]
    fn ruler_updates_lose_to_the_cluster_with_the_cursor() {
        let (mut a, mut b) = typed(DARK, CursorShape::Block);
        fill(&mut a, DARK.fg, 200, 60, 2, 9);
        fill(&mut b, DARK.fg, 204, 60, 4, 9);
        let f = found(find_typed(&a, &b, req()));
        assert_eq!(f.glyphs[0].left, 49);
    }

    #[test]
    fn password_bullets_are_never_animated() {
        let (mut a, mut b) = (blank(LIGHT), blank(LIGHT));
        cursor(&mut a, LIGHT, CursorShape::Bar, 40);
        cursor(&mut b, LIGHT, CursorShape::Bar, 50);
        for (dy, w, x) in [
            (0, 3, 2),
            (1, 5, 1),
            (2, 7, 0),
            (3, 7, 0),
            (4, 7, 0),
            (5, 5, 1),
            (6, 3, 2),
        ] {
            fill(&mut b, LIGHT.fg, 41 + x, 25 + dy, w, 1);
        }
        assert!(matches!(find_typed(&a, &b, req()), Outcome::Nothing));
    }

    #[test]
    fn bordered_field_keeps_background_and_rejects_merged_bullets() {
        let (mut a, mut b) = (blank(LIGHT), blank(LIGHT));
        for img in [&mut a, &mut b] {
            fill(img, LIGHT.fg, 0, 17, W, 2);
            fill(img, LIGHT.fg, 0, 37, W, 2);
        }
        for n in 0..3 {
            for (dy, w, x) in [(0, 3, 1), (1, 5, 0), (2, 5, 0), (3, 5, 0), (4, 3, 1)] {
                fill(&mut b, LIGHT.fg, 41 + n * 6 + x, 26 + dy, w, 1);
            }
        }
        cursor(&mut b, LIGHT, CursorShape::Bar, 59);
        assert!(matches!(find_typed(&a, &b, req()), Outcome::Nothing));
    }

    #[test]
    fn block_cursor_moving_over_text_is_not_typing() {
        for t in [DARK, LIGHT] {
            let inverted = Theme { bg: t.fg, fg: t.bg };
            let (mut a, mut b) = (blank(t), blank(t));
            cursor(&mut a, t, CursorShape::Block, 40);
            letter(&mut a, inverted, 40);
            letter(&mut a, t, 48);
            letter(&mut b, t, 40);
            cursor(&mut b, t, CursorShape::Block, 48);
            letter(&mut b, inverted, 48);
            assert!(matches!(find_typed(&a, &b, req()), Outcome::Nothing));
        }
    }

    #[test]
    fn fast_latin_typing_with_space_is_not_split_like_cjk() {
        let (mut a, mut b) = (blank(DARK), blank(DARK));
        cursor(&mut a, DARK, CursorShape::Block, 40);
        for i in [0, 1, 2, 4, 5] {
            letter(&mut b, DARK, 40 + i * 8);
        }
        cursor(&mut b, DARK, CursorShape::Block, 88);
        let f = found(find_typed(
            &a,
            &b,
            Request {
                keys: 6,
                may_commit: true,
                hint: None,
                preedit: false,
            },
        ));
        assert_eq!(f.glyphs.len(), 5);
    }

    #[test]
    fn ruler_digits_alone_are_not_typing_and_w_is_not_a_bullet() {
        let (mut a, mut b) = (blank(LIGHT), blank(LIGHT));
        letter(&mut a, LIGHT, 200);
        letter(&mut b, LIGHT, 200);
        fill(&mut b, LIGHT.fg, 201, 28, 6, 2);
        fill(&mut a, LIGHT.fg, 209, 24, 2, 9);
        fill(&mut b, LIGHT.fg, 209, 24, 6, 2);
        fill(&mut b, LIGHT.fg, 209, 31, 6, 2);
        assert!(matches!(find_typed(&a, &b, req()), Outcome::Nothing));
        let (mut a, mut b) = (blank(LIGHT), blank(LIGHT));
        cursor(&mut a, LIGHT, CursorShape::Block, 40);
        for x in [41, 45, 49] {
            fill(&mut b, LIGHT.fg, x, 24, 2, 9);
        }
        fill(&mut b, LIGHT.fg, 43, 31, 6, 2);
        cursor(&mut b, LIGHT, CursorShape::Block, 52);
        assert_eq!(found(find_typed(&a, &b, req())).glyphs.len(), 1);
    }

    #[test]
    fn underlined_preedit_waits_for_commit() {
        let (a, mut b) = (blank(LIGHT), blank(LIGHT));
        for i in 0..2 {
            letter(&mut b, LIGHT, 40 + i * 8);
        }
        fill(&mut b, LIGHT.fg, 41, 35, 14, 1);
        assert!(matches!(
            find_typed(&a, &b, Request { keys: 2, ..req() }),
            Outcome::Nothing
        ));
    }

    #[test]
    fn underlined_preedit_animates_text_only_when_enabled() {
        let (a, mut b) = (blank(LIGHT), blank(LIGHT));
        for i in 0..2 {
            letter(&mut b, LIGHT, 40 + i * 8);
        }
        fill(&mut b, LIGHT.fg, 41, 35, 14, 1);
        let req = Request {
            keys: 2,
            preedit: true,
            ..req()
        };
        let f = found(find_typed(&a, &b, req));
        assert!(f.preedit);
        assert!(f.glyphs.iter().all(|g| g.bottom <= 35), "{:?}", f.glyphs);
    }

    #[test]
    fn narrow_preedit_letter_uses_the_line_under_its_neighbours() {
        let (mut a, mut b) = (blank(LIGHT), blank(LIGHT));
        for img in [&mut a, &mut b] {
            letter(img, LIGHT, 40);
            fill(img, LIGHT.fg, 40, 35, 8, 1);
        }
        fill(&mut b, LIGHT.fg, 49, 24, 2, 9);
        fill(&mut b, LIGHT.fg, 48, 35, 4, 1);
        let f = found(find_typed(
            &a,
            &b,
            Request {
                preedit: true,
                ..req()
            },
        ));
        assert!(f.preedit);
    }

    #[test]
    fn vanishing_spellcheck_squiggle_does_not_hide_the_typed_letter() {
        let (mut a, mut b) = (blank(LIGHT), blank(LIGHT));
        for i in 0..12 {
            letter(&mut a, LIGHT, 40 + i * 8);
            letter(&mut b, LIGHT, 40 + i * 8);
        }
        // BGRA 红色波浪线只在按键前存在。
        for x in 40..136 {
            fill(&mut a, [0, 0, 230], x, 34 + (x / 2) % 2, 1, 1);
            // 抗锯齿的浅粉色边缘。
            fill(&mut a, [225, 225, 255], x, 36 + (x / 2) % 2, 1, 1);
        }
        cursor(&mut a, LIGHT, CursorShape::Bar, 136);
        letter(&mut b, LIGHT, 136);
        cursor(&mut b, LIGHT, CursorShape::Bar, 144);
        let f = found(find_typed(&a, &b, req()));
        assert_eq!(f.glyphs.len(), 1);
        assert!(f.glyphs[0].left >= 135, "{:?}", f.glyphs);
    }
}
