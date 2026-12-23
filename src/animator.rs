//! 纯数学驱动的单一原生上浮动画对象池模块（无 Win32 依赖，支持完整单元测试）。
//!
//! 严格复刻 `GlobalInputKinetic.vue` 动效语义：
//! - 精确求解 CSS `cubic-bezier(0.22, 1.0, 0.36, 1.0)`，`220ms`，`translateY(+7px -> 0px)`、`opacity: 0 -> 1`。
//! - 忠实实现 `animation-fill-mode: both`：在 `26ms` 错峰等待期内提前启用背景遮罩防闪烁。
//! - **严格限制同时最多渲染 3 个字符（当前新字 + 前 2 个字符）**，防止多字残留遮罩错位。
//! - 若用户在设置小窗调大水平/旋转微抖幅度，则在上升阶段叠加平滑阻尼微震并在结尾精准归零咬合原字。

use std::collections::VecDeque;
use std::f32::consts::TAU;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::capture::{CapturedGlyph, ScreenRect};
use crate::events::SpawnGlyphEvent;
use crate::config::{Config, MAX_CONCURRENT_GLYPHS, MAX_IME_COMMIT_GLYPHS};

/// 单帧求解后的粒子渲染快照。
#[derive(Debug, Clone)]
pub struct ParticleSnapshot {
    pub id: u64,
    pub screen_rect: ScreenRect,
    pub mask_active: bool,
    pub bg_color: (u8, u8, u8),
    pub captured_glyph: Option<Arc<CapturedGlyph>>,
    pub fallback_char: Option<char>,
    pub fallback_fg_color: (f32, f32, f32),
    pub dx: f32,
    pub dy: f32,
    pub rotation_deg: f32,
    pub alpha: f32,
}

#[derive(Debug, Clone)]
struct Particle {
    id: u64,
    screen_rect: ScreenRect,
    dpi_scale: f32,
    bg_color: (u8, u8, u8),
    use_bg_mask: bool,
    captured_glyph: Option<Arc<CapturedGlyph>>,
    fallback_char: Option<char>,
    fallback_fg_color: (f32, f32, f32),
    created_at: Instant,
    delay_s: f32,
    duration_s: f32,
    rise_px: f32,
    jitter_amp: f32,
    jitter_rot_deg: f32,
    base_alpha: f32,
    dir_sign: f32,
    opaque_landing: bool,
}

impl Particle {
    fn is_expired(&self, now: Instant) -> bool {
        now.duration_since(self.created_at).as_secs_f32() >= (self.delay_s + self.duration_s)
    }

    fn snapshot(&self, now: Instant) -> Option<ParticleSnapshot> {
        let elapsed = now.duration_since(self.created_at).as_secs_f32();
        let total = self.delay_s + self.duration_s;
        if elapsed < 0.0 || elapsed >= total {
            return None;
        }

        let scale_dpi = self.dpi_scale.max(0.75);
        let rise = self.rise_px * scale_dpi;

        // 1. 处于 `animation-delay` 错峰等待期：提前开启遮罩 (`animation-fill-mode: both`)，字符尚透明
        if elapsed < self.delay_s {
            return Some(ParticleSnapshot {
                id: self.id,
                screen_rect: self.screen_rect,
                mask_active: self.use_bg_mask,
                bg_color: self.bg_color,
                captured_glyph: self.captured_glyph.clone(),
                fallback_char: self.fallback_char,
                fallback_fg_color: self.fallback_fg_color,
                dx: 0.0,
                dy: rise,
                rotation_deg: 0.0,
                alpha: 0.0,
            });
        }

        let u = ((elapsed - self.delay_s) / self.duration_s).clamp(0.0, 1.0);
        let ease = cubic_bezier_kinetic(u);
        let jitter_px = self.jitter_amp * scale_dpi;

        let mut dy = rise * (1.0 - ease);
        // 不透明度 < 1 时，落位阶段平滑升到完全不透明，浮层撤下瞬间才不会“跳亮”。
        let landing = if self.opaque_landing {
            smoothstep(0.45, 0.85, u)
        } else {
            0.0
        };
        let peak = self.base_alpha + (1.0 - self.base_alpha) * landing;
        let alpha = (ease * peak).clamp(0.0, 1.0);

        let (mut dx, mut rot) = if jitter_px <= 0.01 && self.jitter_rot_deg <= 0.01 {
            (0.0, 0.0)
        } else {
            let tail_fade = (1.0 - smoothstep(0.68, 1.0, u)).clamp(0.0, 1.0);
            let decay = (-7.0 * u).exp() * tail_fade;
            let dx = self.dir_sign * jitter_px * decay * (u * 3.0 * TAU).sin();
            let rot = self.dir_sign * self.jitter_rot_deg * decay * (u * 2.5 * TAU).cos();
            (dx, rot)
        };

        // 末尾亚像素吸附归零，确保 1:1 咬合原生字符边缘零重影
        if dx.abs() < 0.08 || u > 0.96 {
            dx = 0.0;
        }
        // 双线性合成能画亚像素位移，过大的吸附阈值反而会在末尾跳一下。
        let snap = if self.opaque_landing { 0.02 } else { 0.2 };
        if dy.abs() < snap || u > 0.96 {
            dy = 0.0;
        }
        if rot.abs() < 0.05 || u > 0.96 {
            rot = 0.0;
        }

        Some(ParticleSnapshot {
            id: self.id,
            screen_rect: self.screen_rect,
            mask_active: self.use_bg_mask,
            bg_color: self.bg_color,
            captured_glyph: self.captured_glyph.clone(),
            fallback_char: self.fallback_char,
            fallback_fg_color: self.fallback_fg_color,
            dx,
            dy,
            rotation_deg: rot,
            alpha,
        })
    }
}

const RECENT_RECT_COOLDOWN: Duration = Duration::from_secs(30);
const RECENT_RECT_CAP: usize = 128;

/// 动画物理引擎与活跃粒子池（硬上限 `MAX_CONCURRENT_GLYPHS = 3`，即当前与前 2 个字符）。
pub struct Animator {
    particles: Vec<Particle>,
    recent_rects: VecDeque<(ScreenRect, Instant)>,
    next_id: u64,
    /// 是否按屏幕位置拒绝近期重复字符（Windows 靠画面差分定位时需要）。
    position_history: bool,
    /// 落位时是否过渡到完全不透明（浮层按亚像素合成时使用）。
    opaque_landing: bool,
}

impl Animator {
    pub fn new() -> Self {
        Self {
            particles: Vec::with_capacity(MAX_CONCURRENT_GLYPHS),
            recent_rects: VecDeque::with_capacity(RECENT_RECT_CAP),
            next_id: 1,
            position_history: true,
            opaque_landing: false,
        }
    }

    /// 关闭后，同一位置的新字符会替换旧粒子而不是被忽略（事件来源可靠时使用）。
    #[cfg_attr(windows, allow(dead_code))]
    pub fn set_position_history(&mut self, on: bool) {
        self.position_history = on;
    }

    #[cfg_attr(windows, allow(dead_code))]
    pub fn set_opaque_landing(&mut self, on: bool) {
        self.opaque_landing = on;
    }

    pub fn is_empty(&self) -> bool {
        self.particles.is_empty()
    }

    #[cfg(test)]
    pub fn active_count(&self) -> usize {
        self.particles.len()
    }

    /// 立即清空所有粒子与近期防重记录（用于退格/删除/导航键/快捷键打断，允许删字后原位重打）。
    pub fn cancel_all(&mut self) {
        self.particles.clear();
        self.recent_rects.clear();
    }

    /// 批量注入新字符粒子：
    /// - 常规逐字输入 (`is_ime_commit == false`)：池硬上限为 `MAX_CONCURRENT_GLYPHS` (3)，并拒绝覆盖 30s 内同位置已打完的旧字；
    /// - 拼音转中文整词提交 (`is_ime_commit == true`)：先清除同排起点之后残留的拼音粒子与冷却记录，
    ///   再按 `MAX_IME_COMMIT_GLYPHS` (8) 上限令所有新上屏中文字符以 `delay_s = 0` 且统一方向同步一起浮一次。
    pub fn spawn_batch(
        &mut self,
        batch: Vec<SpawnGlyphEvent>,
        is_ime_commit: bool,
        cfg: &Config,
        now: Instant,
    ) {
        if batch.is_empty() {
            return;
        }
        self.prune_expired(now);
        while let Some(&(_, ts)) = self.recent_rects.front() {
            if now.duration_since(ts) > RECENT_RECT_COOLDOWN {
                self.recent_rects.pop_front();
            } else {
                break;
            }
        }

        let max_cap = if is_ime_commit {
            MAX_IME_COMMIT_GLYPHS
        } else {
            MAX_CONCURRENT_GLYPHS
        };
        let keep_start = batch.len().saturating_sub(max_cap);
        let kept = &batch[keep_start..];
        let base_delay_ms = kept.first().map(|e| e.delay_ms).unwrap_or(0);
        let batch_dir_sign = if self.next_id % 2 == 0 { 1.0 } else { -1.0 };

        let first = &kept[0];
        if let Some(last) = self.particles.last() {
            let dx = (last.screen_rect.left - first.screen_rect.left).abs();
            let dy = (last.screen_rect.top - first.screen_rect.top).abs();
            if dx > 1400 || dy > 1000 {
                self.particles.clear();
                self.recent_rects.clear();
            }
        }

        if is_ime_commit {
            let commit_min_left = kept.iter().map(|e| e.screen_rect.left).min().unwrap_or(0);
            let commit_top = first.screen_rect.top;
            // 按实际字高（适配 150%/200% HiDPI）推导同行 Y 容差：既清理同行不同基线高度的拼音，又不误清上一行旧字。
            let row_tol = ((first.screen_rect.height() as f32 * 0.85).round() as i32).max(16);
            // 按水平中心判定：仅清除起点右侧同行的残留拼音粒子与冷却记录，防止旧拼音残影悬空或冷却拦截新中文；
            // 紧贴新词左侧的已输入旧字（例如 '好' 占 86..100，中心 93 < 100）仍完整保留 30s 冷却保护。
            self.particles.retain(|p| {
                let center_x = (p.screen_rect.left + p.screen_rect.right) / 2;
                (p.screen_rect.top - commit_top).abs() > row_tol || center_x < commit_min_left
            });
            self.recent_rects.retain(|&(r, _)| {
                let center_x = (r.left + r.right) / 2;
                (r.top - commit_top).abs() > row_tol || center_x < commit_min_left
            });
        }

        for (idx, ev) in kept.iter().enumerate() {
            // 禁止重入重启已经在播或 30s 内打完的同一字符矩形，彻底杜绝打完的字再次被渲染
            if self.position_history {
                let overlaps_active = self
                    .particles
                    .iter()
                    .any(|p| rects_substantially_overlap(p.screen_rect, ev.screen_rect));
                let overlaps_recent = self
                    .recent_rects
                    .iter()
                    .any(|&(r, _)| rects_substantially_overlap(r, ev.screen_rect));
                if overlaps_active || overlaps_recent {
                    continue;
                }
            } else {
                // 只有完全同一格才算替换；相邻窄字符（il|.）不能互相吞掉。
                self.particles.retain(|p| p.screen_rect != ev.screen_rect);
            }

            while self.particles.len() >= max_cap {
                self.particles.remove(0);
            }

            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1).max(1);
            let dir_sign = if is_ime_commit {
                batch_dir_sign
            } else if id % 2 == 0 {
                1.0
            } else {
                -1.0
            };
            let rel_delay_ms = if is_ime_commit {
                0
            } else {
                ev.delay_ms
                    .saturating_sub(base_delay_ms)
                    .min((idx as u32) * cfg.stagger_ms)
            };

            self.particles.push(Particle {
                id,
                screen_rect: ev.screen_rect,
                dpi_scale: ev.dpi_scale.max(0.75),
                bg_color: ev.bg_color,
                use_bg_mask: ev.use_bg_mask && cfg.enable_bg_mask,
                captured_glyph: ev.captured_glyph.clone(),
                fallback_char: ev.fallback_char,
                fallback_fg_color: ev.fallback_fg_color,
                created_at: now,
                delay_s: (rel_delay_ms as f32 / 1000.0).clamp(0.0, 0.3),
                duration_s: (cfg.duration_ms as f32 / 1000.0).clamp(0.10, 0.6),
                rise_px: cfg.float_distance,
                jitter_amp: cfg.jitter_amplitude,
                jitter_rot_deg: cfg.jitter_rotation_deg,
                base_alpha: cfg.opacity,
                dir_sign,
                opaque_landing: self.opaque_landing,
            });

            if self.recent_rects.len() >= RECENT_RECT_CAP {
                self.recent_rects.pop_front();
            }
            self.recent_rects.push_back((ev.screen_rect, now));
        }
    }

    pub fn prune_expired(&mut self, now: Instant) {
        self.particles.retain(|p| !p.is_expired(now));
    }

    pub fn snapshots(&self, now: Instant) -> Vec<ParticleSnapshot> {
        self.particles
            .iter()
            .filter_map(|p| p.snapshot(now))
            .collect()
    }

    /// 计算覆盖当前最多 3 个活跃字符及遮罩区的紧致屏幕物理包围盒（支持负坐标）。
    pub fn compute_bounding_box(&self, snapshots: &[ParticleSnapshot]) -> Option<ScreenRect> {
        if snapshots.is_empty() {
            return None;
        }

        let mut min_x = i32::MAX;
        let mut min_y = i32::MAX;
        let mut max_x = i32::MIN;
        let mut max_y = i32::MIN;

        for s in snapshots {
            let jitter_pad = s.dx.abs().ceil() as i32 + if s.rotation_deg.abs() > 0.1 { 6 } else { 0 };
            let pad_x = 8 + jitter_pad;
            let pad_y_top = 6 + if s.rotation_deg.abs() > 0.1 { 4 } else { 0 };
            let pad_y_bottom = (s.dy.ceil() as i32).max(0) + 6;

            min_x = min_x.min(s.screen_rect.left - pad_x);
            min_y = min_y.min(s.screen_rect.top - pad_y_top);
            max_x = max_x.max(s.screen_rect.right + pad_x);
            max_y = max_y.max(s.screen_rect.bottom + pad_y_bottom);
        }

        Some(ScreenRect {
            left: min_x,
            top: min_y,
            right: max_x,
            bottom: max_y,
        })
    }
}

/// 精确求解 CSS `cubic-bezier(0.22, 1.0, 0.36, 1.0)`。
#[inline]
pub fn cubic_bezier_kinetic(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }

    const X1: f32 = 0.22;
    const Y1: f32 = 1.0;
    const X2: f32 = 0.36;
    const Y2: f32 = 1.0;

    let mut t = x;
    for _ in 0..5 {
        let inv = 1.0 - t;
        let bx = 3.0 * inv * inv * t * X1 + 3.0 * inv * t * t * X2 + t * t * t;
        let err = bx - x;
        if err.abs() < 1e-5 {
            break;
        }
        let dbx = 3.0 * inv * inv * X1
            + 6.0 * inv * t * (X2 - X1)
            + 3.0 * t * t * (1.0 - X2);
        if dbx.abs() < 1e-5 {
            break;
        }
        t = (t - err / dbx).clamp(0.0, 1.0);
    }

    let inv = 1.0 - t;
    (3.0 * inv * inv * t * Y1 + 3.0 * inv * t * t * Y2 + t * t * t).clamp(0.0, 1.0)
}

#[inline]
fn rects_substantially_overlap(a: ScreenRect, b: ScreenRect) -> bool {
    if (a.top - b.top).abs() > 6 {
        return false;
    }
    if (a.left - b.left).abs() <= 3 {
        return true;
    }
    let overlap_w = (a.right.min(b.right) - a.left.max(b.left)).max(0);
    let min_w = a.width().min(b.width()).max(1);
    (overlap_w as f32) >= (min_w as f32) * 0.45
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn make_glyph_event(left: i32, top: i32, delay_ms: u32, ch: char) -> SpawnGlyphEvent {
        SpawnGlyphEvent {
            screen_rect: ScreenRect {
                left,
                top,
                right: left + 14,
                bottom: top + 20,
            },
            dpi_scale: 1.0,
            bg_color: (255, 255, 255),
            use_bg_mask: true,
            captured_glyph: None,
            fallback_char: Some(ch),
            fallback_fg_color: (0.1, 0.1, 0.1),
            delay_ms,
        }
    }

    #[test]
    fn cubic_bezier_matches_endpoints_and_ease_out() {
        assert_eq!(cubic_bezier_kinetic(0.0), 0.0);
        assert_eq!(cubic_bezier_kinetic(1.0), 1.0);
        let mid = cubic_bezier_kinetic(0.5);
        assert!(mid > 0.85 && mid < 1.0);
    }

    #[test]
    fn pool_limits_to_current_and_prev_two_glyphs() {
        let mut animator = Animator::new();
        let cfg = Config::default();
        let now = Instant::now();

        // 1. 单批常规输入传入 6 个字符，只保留最后 3 个（'d', 'e', 'f'），且首字延迟重新归零
        let batch: Vec<_> = ['a', 'b', 'c', 'd', 'e', 'f']
            .iter()
            .enumerate()
            .map(|(i, &ch)| make_glyph_event(100 + (i as i32) * 16, 200, (i as u32) * 26, ch))
            .collect();
        animator.spawn_batch(batch, false, &cfg, now);
        assert_eq!(animator.active_count(), 3);

        let snaps = animator.snapshots(now + Duration::from_millis(10));
        let rendered: Vec<char> = snaps.iter().filter_map(|s| s.fallback_char).collect();
        assert_eq!(rendered, vec!['d', 'e', 'f']);
        // 截断后的第一个 ('d') 立即起飞不白等
        assert!(snaps[0].alpha > 0.0);
        // 截断后的第二个 ('e') 在 10ms 时仍处于 26ms 错峰等待期，遮罩已激活且不透明
        assert!(snaps[1].mask_active);
        assert_eq!(snaps[1].alpha, 0.0);

        // 2. 连续单字连打 10 次，池内始终只保留最后 3 个
        for i in 0..10 {
            let ch = (b'0' + i as u8) as char;
            animator.spawn_batch(vec![make_glyph_event(300 + i * 16, 200, 0, ch)], false, &cfg, now);
        }
        assert_eq!(animator.active_count(), 3);
        let final_chars: Vec<char> = animator
            .snapshots(now + Duration::from_millis(10))
            .iter()
            .filter_map(|s| s.fallback_char)
            .collect();
        assert_eq!(final_chars, vec!['7', '8', '9']);
    }

    #[test]
    fn custom_jitter_settles_cleanly_to_zero() {
        let mut animator = Animator::new();
        let mut cfg = Config::default();
        cfg.duration_ms = 220;
        cfg.jitter_amplitude = 5.0;
        cfg.jitter_rotation_deg = 8.0;
        let t0 = Instant::now();

        animator.spawn_batch(vec![make_glyph_event(200, 300, 0, 'K')], false, &cfg, t0);
        let mid = animator.snapshots(t0 + Duration::from_millis(25));
        assert_eq!(mid.len(), 1);
        assert!(mid[0].dx.abs() > 0.1 || mid[0].rotation_deg.abs() > 0.1);

        let end = animator.snapshots(t0 + Duration::from_millis(215));
        assert_eq!(end.len(), 1);
        assert_eq!(end[0].dx, 0.0);
        assert_eq!(end[0].dy, 0.0);
        assert_eq!(end[0].rotation_deg, 0.0);
    }

    #[test]
    fn negative_multi_monitor_bounding_box_and_cancel() {
        let mut animator = Animator::new();
        let cfg = Config::default();
        let now = Instant::now();
        animator.spawn_batch(vec![make_glyph_event(-1200, -320, 0, 'Z')], false, &cfg, now);

        let snaps = animator.snapshots(now + Duration::from_millis(20));
        let bbox = animator.compute_bounding_box(&snaps).unwrap();
        assert!(bbox.left < -1200);
        assert!(bbox.top < -320);

        animator.cancel_all();
        assert!(animator.is_empty());
    }

    #[test]
    fn duplicate_or_overlapping_rect_never_retriggers_previous_letter() {
        let mut animator = Animator::new();
        let mut cfg = Config::default();
        cfg.duration_ms = 220;
        let t0 = Instant::now();

        // 输入第一个字母 'h' at x=100
        animator.spawn_batch(vec![make_glyph_event(100, 200, 0, 'h')], false, &cfg, t0);
        assert_eq!(animator.active_count(), 1);

        // 100ms 后输入 'e' 时，即便误传了包含 'h'(x=101 重叠) 和 'e'(x=116) 的批次，
        // 正在播的 'h' 也绝不会被重新重启，仅追加 'e'
        let t1 = t0 + Duration::from_millis(100);
        animator.spawn_batch(
            vec![make_glyph_event(101, 200, 0, 'h'), make_glyph_event(116, 200, 26, 'e')],
            false,
            &cfg,
            t1,
        );
        let snaps = animator.snapshots(t1 + Duration::from_millis(5));
        assert_eq!(snaps.len(), 2);
        // 'h' 已运行 105ms，绝没有被重置到 5ms
        assert!(snaps[0].alpha > 0.8 && snaps[0].dy < 1.5);

        // 300ms 时 'h' 已结束，但 'e'（100+26+220=346ms）仍在播；此时在 30s 冷却期内重传 'h' 绝不会重播，池内仍只有 'e'
        let t2 = t0 + Duration::from_millis(300);
        animator.spawn_batch(vec![make_glyph_event(100, 200, 0, 'h')], false, &cfg, t2);
        assert_eq!(animator.active_count(), 1);

        // 400ms、1000ms 与 10s 后全部结束，重传 'h' 依然在 30s 冷却期内，池保持为空（打完的字绝不再渲染）
        let t3 = t0 + Duration::from_millis(400);
        animator.spawn_batch(vec![make_glyph_event(100, 200, 0, 'h')], false, &cfg, t3);
        assert!(animator.is_empty());

        let t4 = t0 + Duration::from_secs(10);
        animator.spawn_batch(vec![make_glyph_event(100, 200, 0, 'h')], false, &cfg, t4);
        assert!(animator.is_empty());

        // 但若用户按退格调用 cancel_all()，则可在原位立刻重新触发新字
        animator.cancel_all();
        animator.spawn_batch(vec![make_glyph_event(100, 200, 0, 'x')], false, &cfg, t3);
        assert_eq!(animator.active_count(), 1);
    }

    #[test]
    fn ime_commit_clears_pinyin_and_animates_all_chinese_chars() {
        let mut animator = Animator::new();
        let mut cfg = Config::default();
        cfg.duration_ms = 220;
        cfg.jitter_amplitude = 2.0;
        let t0 = Instant::now();

        // 左侧先有一个紧邻新词边界的已输入旧字 '好' at x=86..100 (right == 100 == commit_min_left)
        animator.spawn_batch(vec![make_glyph_event(86, 200, 0, '好')], false, &cfg, t0);

        // 逐字输入拼音 n, i, h, a, o at x=100, 110, 120, 130, 140
        for (i, ch) in ['n', 'i', 'h', 'a', 'o'].iter().enumerate() {
            animator.spawn_batch(
                vec![make_glyph_event(100 + (i as i32) * 10, 200, 0, *ch)],
                false,
                &cfg,
                t0 + Duration::from_millis(20 + (i as u64) * 15),
            );
        }

        // 120ms 后拼音转为 4 个汉字上屏：'心','理','咨','询' at x=100, 118, 136, 154
        let t_commit = t0 + Duration::from_millis(120);
        let commit_batch: Vec<_> = ['心', '理', '咨', '询']
            .iter()
            .enumerate()
            .map(|(i, &ch)| make_glyph_event(100 + (i as i32) * 18, 200, (i as u32) * 26, ch))
            .collect();
        animator.spawn_batch(commit_batch, true, &cfg, t_commit);

        // 所有残留拼音已被清空，4 个汉字全部进入动画池且 delay_s == 0.0 同步一起上浮
        assert_eq!(animator.active_count(), 4);
        assert!(animator.particles.iter().all(|p| p.delay_s == 0.0));
        let snaps = animator.snapshots(t_commit + Duration::from_millis(20));
        let rendered: Vec<char> = snaps.iter().filter_map(|s| s.fallback_char).collect();
        assert_eq!(rendered, vec!['心', '理', '咨', '询']);
        let first_dy = snaps[0].dy;
        let first_dx = snaps[0].dx;
        let first_alpha = snaps[0].alpha;
        assert!(snaps.iter().all(|s| {
            (s.dy - first_dy).abs() < 1e-4
                && (s.dx - first_dx).abs() < 1e-4
                && (s.alpha - first_alpha).abs() < 1e-4
                && s.alpha > 0.0
        }));

        // 左侧紧邻旧字 '好' (x=86..100) 仍处于 30s 冷却保护期，绝不会因本次上屏而解除防重
        animator.spawn_batch(
            vec![make_glyph_event(86, 200, 0, '好')],
            false,
            &cfg,
            t_commit + Duration::from_millis(300),
        );
        assert_eq!(
            animator
                .snapshots(t_commit + Duration::from_millis(305))
                .iter()
                .filter_map(|s| s.fallback_char)
                .collect::<Vec<_>>(),
            Vec::<char>::new()
        );

        // 一次提交 8 字长词（MAX_IME_COMMIT_GLYPHS = 8）时，所有 8 字 `delay_s == 0.0` 同步一起浮一次并在 225ms 后全部落定清空
        let t_long = t0 + Duration::from_secs(2);
        let long_batch: Vec<_> = ['今', '天', '天', '气', '真', '的', '很', '好']
            .iter()
            .enumerate()
            .map(|(i, &ch)| make_glyph_event(200 + (i as i32) * 18, 200, (i as u32) * 26, ch))
            .collect();
        animator.spawn_batch(long_batch, true, &cfg, t_long);
        assert_eq!(animator.active_count(), 8);
        assert!(animator.particles.iter().all(|p| p.delay_s == 0.0));
        assert!(animator
            .snapshots(t_long + Duration::from_millis(225))
            .is_empty());
    }
}

// ===================== 缺陷复现测试（在原始代码 9bceaaa 上失败，修复后通过） =====================
#[cfg(test)]
mod bug_proofs {
    use super::*;
    use std::time::Duration;

    /// BUG-03（用户可见后果）：配置写 `opacity = nan` 后，背景遮罩照常盖住原字，
    /// 但上浮字形的 alpha 恒为 NaN，overlay 只在 alpha > 0.005 时绘制 → 刚打的字在动画期间直接消失。
    #[test]
    fn bug03_nan_opacity_config_still_renders_rising_glyph() {
        let mut cfg: Config = toml::from_str("config_version = 5\nopacity = nan").unwrap();
        cfg.sanitize();
        let mut animator = Animator::new();
        let t0 = Instant::now();
        let ev = SpawnGlyphEvent {
            screen_rect: ScreenRect { left: 100, top: 200, right: 114, bottom: 220 },
            dpi_scale: 1.0,
            bg_color: (255, 255, 255),
            use_bg_mask: true,
            captured_glyph: None,
            fallback_char: Some('a'),
            fallback_fg_color: (0.1, 0.1, 0.1),
            delay_ms: 0,
        };
        animator.spawn_batch(vec![ev], false, &cfg, t0);
        let snaps = animator.snapshots(t0 + Duration::from_millis(150));
        assert_eq!(snaps.len(), 1);
        assert!(snaps[0].mask_active, "遮罩会盖住原字");
        assert!(snaps[0].alpha > 0.005, "上浮字形必须可见，实际 alpha = {}", snaps[0].alpha);
    }

    /// BUG-21：高 DPI（如 200% 缩放，字高 ~40px）下同行英文字母拼音和汉字上缘差值可超过固定 16px，
    /// 硬编码 `16` 会漏清同行的残留拼音粒子，造成旧拼音和汉字重叠闪烁；而上一行旧字（差 > 0.85*h）不能被误清。
    #[test]
    fn bug21_hidpi_ime_commit_clears_orphan_pinyin_on_same_line() {
        let mut animator = Animator::new();
        let cfg = Config::default();
        let t0 = Instant::now();

        let prev_line = SpawnGlyphEvent {
            screen_rect: ScreenRect { left: 100, top: 120, right: 136, bottom: 160 },
            dpi_scale: 2.0,
            bg_color: (255, 255, 255),
            use_bg_mask: true,
            captured_glyph: None,
            fallback_char: Some('上'),
            fallback_fg_color: (0.1, 0.1, 0.1),
            delay_ms: 0,
        };
        let pinyin_n = SpawnGlyphEvent {
            screen_rect: ScreenRect { left: 100, top: 200, right: 118, bottom: 240 },
            dpi_scale: 2.0,
            bg_color: (255, 255, 255),
            use_bg_mask: true,
            captured_glyph: None,
            fallback_char: Some('n'),
            fallback_fg_color: (0.1, 0.1, 0.1),
            delay_ms: 0,
        };
        animator.spawn_batch(vec![prev_line], false, &cfg, t0);
        animator.spawn_batch(vec![pinyin_n], false, &cfg, t0 + Duration::from_millis(10));

        let zh_commit = SpawnGlyphEvent {
            screen_rect: ScreenRect { left: 100, top: 180, right: 136, bottom: 220 },
            dpi_scale: 2.0,
            bg_color: (255, 255, 255),
            use_bg_mask: true,
            captured_glyph: None,
            fallback_char: Some('你'),
            fallback_fg_color: (0.1, 0.1, 0.1),
            delay_ms: 0,
        };
        animator.spawn_batch(vec![zh_commit], true, &cfg, t0 + Duration::from_millis(20));

        let active: Vec<char> = animator
            .snapshots(t0 + Duration::from_millis(40))
            .iter()
            .filter_map(|s| s.fallback_char)
            .collect();
        assert_eq!(active, vec!['上', '你'], "残留拼音 'n' 必须被清除且上一行 '上' 保留");
    }
}

#[cfg(test)]
mod event_source_tests {
    use super::*;

    fn event(left: i32, width: i32) -> SpawnGlyphEvent {
        SpawnGlyphEvent {
            screen_rect: ScreenRect { left, top: 20, right: left + width, bottom: 36 },
            dpi_scale: 1.0,
            bg_color: (255, 255, 255),
            use_bg_mask: true,
            captured_glyph: None,
            fallback_char: Some('i'),
            fallback_fg_color: (0.0, 0.0, 0.0),
            delay_ms: 0,
        }
    }

    fn animator() -> Animator {
        let mut a = Animator::new();
        a.set_position_history(false);
        a
    }

    #[test]
    fn landing_has_no_position_or_opacity_pop() {
        for tier_ms in [8u64, 16, 33] {
            let mut animator = Animator::new();
            animator.set_opaque_landing(true);
            let cfg = Config {
                opacity: 0.4,
                duration_ms: 180,
                ..Config::default()
            };
            let start = Instant::now();
            animator.spawn_batch(vec![event(100, 10)], false, &cfg, start);
            let mut previous = cfg.float_distance;
            let mut last = None;
            for ms in (0..180).step_by(tier_ms as usize) {
                let s = animator.snapshots(start + Duration::from_millis(ms)).remove(0);
                assert!(s.dy <= previous, "monotonic");
                previous = s.dy;
                last = Some(s);
            }
            let last = last.unwrap();
            assert!(last.dy < 0.1 && last.alpha > 0.97, "{tier_ms}: {} {}", last.dy, last.alpha);
        }
    }

    #[test]
    fn retyping_at_the_same_spot_animates_again() {
        let (mut a, cfg, t) = (animator(), Config::default(), Instant::now());
        a.spawn_batch(vec![event(8, 9)], false, &cfg, t);
        a.spawn_batch(vec![event(8, 9)], false, &cfg, t + Duration::from_secs(1));
        assert_eq!(a.active_count(), 1);
        a.spawn_batch(vec![event(8, 9)], false, &cfg, t + Duration::from_secs(1));
        assert_eq!(a.active_count(), 1, "same cell replaces instead of stacking");
    }

    #[test]
    fn adjacent_narrow_glyphs_are_not_merged() {
        let (mut a, cfg, t) = (animator(), Config::default(), Instant::now());
        for left in [8, 11, 14] {
            a.spawn_batch(vec![event(left, 3)], false, &cfg, t);
        }
        assert_eq!(a.active_count(), 3);
    }

    #[test]
    fn rapid_bursts_stay_bounded() {
        let (mut a, cfg, t) = (animator(), Config::default(), Instant::now());
        for i in 0..5000 {
            a.spawn_batch(vec![event(i % 700 * 9, 9)], false, &cfg, t);
            assert!(a.active_count() <= MAX_CONCURRENT_GLYPHS);
        }
        a.spawn_batch((0..100).map(|i| event(i * 20, 18)).collect(), true, &cfg, t);
        assert!(a.active_count() <= MAX_IME_COMMIT_GLYPHS);
        a.spawn_batch(vec![event(-4000, 9)], false, &cfg, t);
        assert_eq!(a.active_count(), 1);
    }
}
