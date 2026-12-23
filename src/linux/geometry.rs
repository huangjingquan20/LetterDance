//! 与 X11 / D-Bus 无关的纯函数：裁剪、缩放判定、字形提取、浮层包围盒。

use crate::animator::ParticleSnapshot;
use crate::capture::{CapturedGlyph, RawBgraImage, ScreenRect};
use crate::config::{Config, MAX_IME_COMMIT_GLYPHS};

/// 单次插入超过该字符数视为粘贴或程序写入（长句上屏只动画末尾 8 字）。
pub const MAX_INSERT_CHARS: usize = 32;
/// 超出此范围的坐标一律视为无障碍接口返回的垃圾数据。
const MAX_COORD: i32 = 100_000;
const MAX_CELL: i32 = 320;

/// 返回需要动画的 `(字符偏移, 字符)`：跳过空白/控制/不可见组合字符，只保留末尾 8 个。
pub fn visible_chars(offset: i32, text: &str) -> Vec<(i32, char)> {
    let mut out: Vec<(i32, char)> = text
        .chars()
        .take(MAX_INSERT_CHARS)
        .enumerate()
        .filter(|&(_, c)| !c.is_whitespace() && !c.is_control() && !is_invisible(c))
        .filter_map(|(i, c)| offset.checked_add(i as i32).map(|o| (o, c)))
        .collect();
    out.drain(..out.len().saturating_sub(MAX_IME_COMMIT_GLYPHS));
    out
}

/// 零宽连接符、变体选择符、肤色修饰符等没有独立字形。
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{200B}'..='\u{200F}' | '\u{2060}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{1F3FB}'..='\u{1F3FF}' | '\u{E0000}'..='\u{E01EF}')
}

/// 掩码字符（密码圆点）。
pub fn looks_masked(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| matches!(c, '●' | '•' | '∙' | '⬤'))
}

/// 校验无障碍接口给出的字符矩形，拒绝空、超大或会导致溢出的值。
pub fn char_rect(x: i32, y: i32, w: i32, h: i32) -> Option<ScreenRect> {
    let sane = |v: i32| (-MAX_COORD..=MAX_COORD).contains(&v);
    (sane(x) && sane(y) && (1..=MAX_CELL).contains(&w) && (1..=MAX_CELL).contains(&h)).then(|| {
        ScreenRect {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        }
    })
}

/// 外扩 `pad` 后裁剪到屏幕内，返回 `(抓取区域, 字符格在抓取区域内的相对矩形)`。
pub fn clip_grab(
    cell: ScreenRect,
    pad: i32,
    screen_w: i32,
    screen_h: i32,
) -> Option<(ScreenRect, ScreenRect)> {
    let visible = ScreenRect {
        left: cell.left.max(0),
        top: cell.top.max(0),
        right: cell.right.min(screen_w),
        bottom: cell.bottom.min(screen_h),
    };
    if visible.left >= visible.right || visible.top >= visible.bottom {
        return None;
    }
    let grab = ScreenRect {
        left: (visible.left - pad).max(0),
        top: (visible.top - pad).max(0),
        right: (visible.right + pad).min(screen_w),
        bottom: (visible.bottom + pad).min(screen_h),
    };
    let inner = ScreenRect {
        left: visible.left - grab.left,
        top: visible.top - grab.top,
        right: visible.right - grab.left,
        bottom: visible.bottom - grab.top,
    };
    Some((grab, inner))
}

/// GTK3 在 `GDK_SCALE=2` 下上报逻辑坐标：用顶层窗口的 X11 尺寸与无障碍尺寸之比推断整数缩放。
pub fn integer_scale(x_size: (i32, i32), a11y_size: (i32, i32)) -> i32 {
    if a11y_size.0 <= 0 || a11y_size.1 <= 0 {
        return 1;
    }
    let rw = x_size.0 as f32 / a11y_size.0 as f32;
    let rh = x_size.1 as f32 / a11y_size.1 as f32;
    for s in [2, 3, 4] {
        let s_f = s as f32;
        if (rw - s_f).abs() < 0.04 * s_f && (rh - s_f).abs() < 0.15 * s_f {
            return s;
        }
    }
    1
}

/// 缩放程序的无障碍坐标是否已经是物理像素。
///
/// `screen` / `window` 是同一字符分别按屏幕坐标和窗口坐标取得的 `(x, y)`，
/// `origin` 是 X11 客户区原点。屏幕坐标与窗口坐标之差就是该程序所用坐标系里的窗口原点：
/// GTK3 在 `GDK_SCALE=2` 下两者都是逻辑坐标，差值约为物理原点 / 倍数；
/// Chrome 的 `--force-device-scale-factor=2` 只把顶层窗口报成逻辑尺寸，
/// 字符坐标却已是物理像素，差值等于物理原点本身。
/// 返回 `None` 表示无法区分（例如窗口位于原点附近，两种解释几乎重合）。
pub fn coords_are_physical(
    scale: i32,
    origin: (i32, i32),
    screen: (i32, i32),
    window: (i32, i32),
) -> Option<bool> {
    if scale <= 1 {
        return Some(true);
    }
    let delta = (screen.0 - window.0, screen.1 - window.1);
    let dist = |a: (i32, i32), b: (f32, f32)| {
        ((a.0 as f32 - b.0).powi(2) + (a.1 as f32 - b.1).powi(2)).sqrt()
    };
    let physical = (origin.0 as f32, origin.1 as f32);
    let logical = (physical.0 / scale as f32, physical.1 / scale as f32);
    let span = dist(origin, logical);
    if span < 12.0 {
        return None;
    }
    let (dp, dl) = (dist(delta, physical), dist(delta, logical));
    if dp < dl && dp <= span * 0.35 {
        Some(true)
    } else if dl < dp && dl <= span * 0.35 {
        Some(false)
    } else {
        None
    }
}

/// 字符格内部背景像素是否占到 45% 以上（可以安全地用纯色盖住原字）。
pub fn background_dominates(img: &RawBgraImage, cell: ScreenRect, bg: (u8, u8, u8)) -> bool {
    let (mut near, mut total) = (0u32, 0u32);
    for y in cell.top.max(0)..cell.bottom.min(img.height) {
        for x in cell.left.max(0)..cell.right.min(img.width) {
            let Some(p) = pixel(img, x, y) else { continue };
            total += 1;
            if p[0].abs_diff(bg.2) <= 8 && p[1].abs_diff(bg.1) <= 8 && p[2].abs_diff(bg.0) <= 8 {
                near += 1;
            }
        }
    }
    total > 0 && near * 100 >= total * 45
}

fn pixel(img: &RawBgraImage, x: i32, y: i32) -> Option<&[u8]> {
    let i = (y as usize * img.width as usize + x as usize) * 4;
    img.data.get(i..i + 3)
}

/// “颜色转透明度”：生成的预乘纹理叠在 `bg` 上可逐像素还原原画面，
/// 因此彩色 emoji、语法高亮与亚像素抗锯齿在动画期间不会丢色。
pub fn unmix_glyph(
    img: &RawBgraImage,
    rect: ScreenRect,
    bg: (u8, u8, u8),
) -> Option<CapturedGlyph> {
    if rect.left < 0
        || rect.top < 0
        || rect.right > img.width
        || rect.bottom > img.height
        || rect.left >= rect.right
        || rect.top >= rect.bottom
    {
        return None;
    }
    let (w, h) = (
        (rect.right - rect.left) as u32,
        (rect.bottom - rect.top) as u32,
    );
    let bg = [bg.2, bg.1, bg.0];
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in rect.top..rect.bottom {
        for x in rect.left..rect.right {
            let p = pixel(img, x, y)?;
            let mut a = 0.0f32;
            for c in 0..3 {
                let (v, b) = (f32::from(p[c]), f32::from(bg[c]));
                let need = if v > b {
                    (v - b) / (255.0 - b)
                } else if v < b {
                    (b - v) / b
                } else {
                    0.0
                };
                a = a.max(need);
            }
            if a < 0.03 {
                out.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            let alpha = (a * 255.0).round().min(255.0);
            for c in 0..3 {
                let v = f32::from(p[c]) - f32::from(bg[c]) * (1.0 - a);
                out.push(v.round().clamp(0.0, alpha) as u8);
            }
            out.push(alpha as u8);
        }
    }
    Some(CapturedGlyph {
        width: w,
        height: h,
        bgra_premul: out,
    })
}

/// 整个动画周期内保持不变的浮层区域（按最大上浮距离与抖动幅度外扩），
/// 避免每一帧都移动/缩放 X 窗口。
pub fn overlay_bounds(
    snapshots: &[ParticleSnapshot],
    cfg: &Config,
    scale: f32,
) -> Option<ScreenRect> {
    let rise = (cfg.float_distance * scale).ceil() as i32;
    let jitter = (cfg.jitter_amplitude * scale).ceil() as i32;
    snapshots
        .iter()
        .map(|s| {
            let r = s.screen_rect;
            let rot = if cfg.jitter_rotation_deg > 0.1 {
                r.width().max(r.height()) / 2
            } else {
                0
            };
            ScreenRect {
                left: r.left - 2 - jitter - rot,
                top: r.top - 2 - rot,
                right: r.right + 2 + jitter + rot,
                bottom: r.bottom + rise + 2 + rot,
            }
        })
        .reduce(|a, b| ScreenRect {
            left: a.left.min(b.left),
            top: a.top.min(b.top),
            right: a.right.max(b.right),
            bottom: a.bottom.max(b.bottom),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(l: i32, t: i32, r: i32, b: i32) -> ScreenRect {
        ScreenRect {
            left: l,
            top: t,
            right: r,
            bottom: b,
        }
    }

    #[test]
    fn visible_chars_keep_char_offsets_for_cjk_and_emoji() {
        assert_eq!(
            visible_chars(3, "a 中\n😀"),
            vec![(3, 'a'), (5, '中'), (7, '😀')]
        );
        assert_eq!(
            visible_chars(0, "👍\u{1F3FD}\u{200D}\u{FE0F}"),
            vec![(0, '👍')]
        );
        assert!(visible_chars(0, " \t\r\n").is_empty());
    }

    #[test]
    fn visible_chars_keeps_last_eight_and_survives_offset_overflow() {
        let v = visible_chars(0, "一二三四五六七八九十");
        assert_eq!(v.len(), 8);
        assert_eq!(v[0], (2, '三'));
        assert_eq!(visible_chars(i32::MAX, "ab"), vec![(i32::MAX, 'a')]);
    }

    #[test]
    fn masked_text_is_detected() {
        assert!(looks_masked("•••"));
        assert!(looks_masked("●"));
        assert!(!looks_masked("a•"));
        assert!(!looks_masked(""));
    }

    #[test]
    fn hostile_extents_are_rejected() {
        for bad in [
            (0, 0, 0, 5),
            (0, 0, 5, -1),
            (i32::MAX, 0, 5, 5),
            (0, i32::MIN, 5, 5),
            (0, 0, 9000, 5),
        ] {
            assert!(char_rect(bad.0, bad.1, bad.2, bad.3).is_none(), "{bad:?}");
        }
        assert_eq!(char_rect(-4, 2, 8, 16), Some(rect(-4, 2, 4, 18)));
    }

    #[test]
    fn grab_is_clipped_at_screen_edges() {
        let (grab, inner) = clip_grab(rect(-4, 1, 6, 17), 3, 100, 100).unwrap();
        assert_eq!(grab, rect(0, 0, 9, 20));
        assert_eq!(inner, rect(0, 1, 6, 17));
        let (grab, _) = clip_grab(rect(95, 90, 105, 106), 3, 100, 100).unwrap();
        assert_eq!(grab, rect(92, 87, 100, 100));
        assert!(clip_grab(rect(200, 0, 210, 10), 3, 100, 100).is_none());
        assert!(clip_grab(rect(-20, 0, -10, 10), 3, 100, 100).is_none());
    }

    #[test]
    fn chrome_2x_reports_physical_character_coordinates() {
        // 窗口在 (60, 60)：字符屏幕坐标 (98, 98)，窗口坐标 (38, 38)，差值 = 物理原点。
        assert_eq!(
            coords_are_physical(2, (60, 60), (98, 98), (38, 38)),
            Some(true)
        );
        // 窗口贴近左上角：差值仍是物理原点。
        assert_eq!(
            coords_are_physical(2, (0, 28), (38, 66), (38, 38)),
            Some(true)
        );
    }

    #[test]
    fn gtk3_2x_reports_logical_character_coordinates() {
        // 客户区原点 (65, 89)：屏幕 (41, 133) − 窗口 (9, 89) = (32, 44) ≈ 原点 / 2。
        assert_eq!(
            coords_are_physical(2, (65, 89), (41, 133), (9, 89)),
            Some(false)
        );
    }

    #[test]
    fn origin_near_zero_is_ambiguous_and_1x_is_physical() {
        assert_eq!(coords_are_physical(2, (2, 3), (10, 10), (8, 8)), None);
        assert_eq!(
            coords_are_physical(1, (60, 60), (98, 98), (38, 38)),
            Some(true)
        );
    }

    #[test]
    fn hidpi_scale_is_inferred_only_for_clean_integer_ratios() {
        assert_eq!(integer_scale((1280, 749), (640, 387)), 2);
        assert_eq!(integer_scale((900, 600), (300, 200)), 3);
        assert_eq!(integer_scale((700, 400), (700, 400)), 1);
        assert_eq!(integer_scale((1280, 800), (640, 100)), 1);
        assert_eq!(integer_scale((1000, 500), (640, 320)), 1);
        assert_eq!(integer_scale((10, 10), (0, 0)), 1);
    }

    #[test]
    fn unmixed_glyph_reconstructs_coloured_pixels_on_any_background() {
        for bg in [(255, 255, 255), (0, 0, 0), (30, 90, 200)] {
            let colours: [[u8; 4]; 4] = [
                [0, 200, 255, 0],
                [255, 255, 255, 0],
                [0, 0, 0, 0],
                [bg.2, bg.1, bg.0, 0],
            ];
            let img = RawBgraImage {
                width: 4,
                height: 1,
                data: colours.concat(),
            };
            let g = unmix_glyph(&img, rect(0, 0, 4, 1), bg).unwrap();
            for (i, px) in g.bgra_premul.chunks_exact(4).enumerate() {
                for (c, b) in [bg.2, bg.1, bg.0].into_iter().enumerate() {
                    let out = f32::from(px[c]) + f32::from(b) * (1.0 - f32::from(px[3]) / 255.0);
                    assert!(
                        (out - f32::from(colours[i][c])).abs() <= 2.0,
                        "bg={bg:?} px={i} c={c} out={out}"
                    );
                }
            }
            assert_eq!(g.bgra_premul[15], 0, "background must be transparent");
        }
    }

    #[test]
    fn unmix_and_dominance_reject_out_of_bounds() {
        let img = RawBgraImage {
            width: 2,
            height: 2,
            data: vec![255; 16],
        };
        assert!(unmix_glyph(&img, rect(0, 0, 3, 2), (0, 0, 0)).is_none());
        assert!(unmix_glyph(&img, rect(1, 1, 1, 2), (0, 0, 0)).is_none());
        assert!(background_dominates(
            &img,
            rect(-5, -5, 50, 50),
            (255, 255, 255)
        ));
        assert!(!background_dominates(
            &img,
            rect(5, 5, 6, 6),
            (255, 255, 255)
        ));
        let short = RawBgraImage {
            width: 4,
            height: 4,
            data: vec![0; 4],
        };
        assert!(!background_dominates(&short, rect(1, 1, 3, 3), (0, 0, 0)));
    }

    #[test]
    fn overlay_bounds_do_not_move_while_glyphs_rise() {
        let cfg = Config::default();
        let mut s = crate::linux::overlay::tests::snapshot(0.5, 13.0);
        let a = overlay_bounds(std::slice::from_ref(&s), &cfg, 1.0).unwrap();
        s.dy = 0.0;
        assert_eq!(overlay_bounds(&[s], &cfg, 1.0), Some(a));
        assert_eq!(a, rect(8, 8, 14, 27));
        assert!(overlay_bounds(&[], &cfg, 1.0).is_none());
    }
}
