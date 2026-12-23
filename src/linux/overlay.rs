//! 点击穿透的置顶浮层与软件合成器。帧缓冲复用；合成器启停时自动切换模式。

use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    AtomEnum, ClipOrdering, ColormapAlloc, ConfigureWindowAux, ConnectionExt as _, CreateGCAux,
    CreateWindowAux, ImageFormat, PropMode, Rectangle, StackMode, VisualClass, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::{x11, BoxError};
use crate::animator::ParticleSnapshot;
use crate::capture::{CapturedGlyph, ScreenRect};

/// 浮层尺寸上限（防御异常坐标）。
const MAX_W: i32 = 4096;
const MAX_H: i32 = 2160;
/// 动画进行中复查合成器状态的间隔。
const COMPOSITOR_RECHECK: Duration = Duration::from_millis(100);

struct Surface {
    window: u32,
    gc: u32,
    colormap: u32,
    depth: u8,
    composited: bool,
}

pub(super) struct Overlay {
    conn: RustConnection,
    screen: usize,
    cm_atom: u32,
    surface: Surface,
    mapped: bool,
    geometry: Option<ScreenRect>,
    checked_at: Instant,
    frame: Vec<u8>,
    shown: Vec<u8>,
    runs: Vec<Rectangle>,
    packed: Vec<u8>,
    under: Vec<u8>,
}

impl Overlay {
    pub fn new() -> Result<Self, BoxError> {
        let (conn, screen) = x11rb::connect(None)
            .map_err(|e| format!("无法连接 X 服务器（需要 X11 图形会话，检查 DISPLAY）: {e}"))?;
        let cm_atom = conn
            .intern_atom(false, format!("_NET_WM_CM_S{screen}").as_bytes())?
            .reply()?
            .atom;
        let composited = conn.get_selection_owner(cm_atom)?.reply()?.owner != x11rb::NONE;
        let surface = create_surface(&conn, screen, composited)?;
        Ok(Self {
            conn,
            screen,
            cm_atom,
            surface,
            mapped: false,
            geometry: None,
            checked_at: Instant::now(),
            frame: Vec::new(),
            shown: Vec::new(),
            runs: Vec::new(),
            packed: Vec::new(),
            under: Vec::new(),
        })
    }

    /// 单实例锁：X selection 随进程连接一起消失，崩溃或 SIGKILL 后不会残留。
    pub fn claim_single_instance(&self) -> Result<bool, BoxError> {
        let name = instance_atom_name(self.screen);
        let atom = self.conn.intern_atom(false, name.as_bytes())?.reply()?.atom;
        // 独立的不可见窗口持有锁，浮层窗口重建时不受影响。
        let holder = self.conn.generate_id()?;
        let root = self.conn.setup().roots[self.screen].root;
        self.conn.create_window(
            0,
            holder,
            root,
            -1,
            -1,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new(),
        )?;
        self.conn.grab_server()?;
        let free = self.conn.get_selection_owner(atom)?.reply()?.owner == x11rb::NONE;
        if free {
            self.conn
                .set_selection_owner(holder, atom, x11rb::CURRENT_TIME)?;
        }
        self.conn.ungrab_server()?;
        self.conn.flush()?;
        Ok(free)
    }

    pub fn hide(&mut self) -> Result<(), BoxError> {
        if self.mapped {
            self.conn.unmap_window(self.surface.window)?;
            self.conn.flush()?;
            self.mapped = false;
            self.geometry = None;
            self.shown.clear();
            // 偶发的大帧（跨行整词）不长期占用内存。
            if self.frame.capacity() > 1 << 20 {
                self.frame = Vec::new();
                self.shown = Vec::new();
            }
        }
        self.drain_events()
    }

    fn drain_events(&self) -> Result<(), BoxError> {
        while self.conn.poll_for_event()?.is_some() {}
        Ok(())
    }

    fn sync_compositor(&mut self) -> Result<(), BoxError> {
        if self.mapped && self.checked_at.elapsed() < COMPOSITOR_RECHECK {
            return Ok(());
        }
        self.checked_at = Instant::now();
        let composited = self.conn.get_selection_owner(self.cm_atom)?.reply()?.owner != x11rb::NONE;
        if composited != self.surface.composited {
            let next = create_surface(&self.conn, self.screen, composited)?;
            let old = std::mem::replace(&mut self.surface, next);
            self.conn.free_gc(old.gc)?;
            self.conn.destroy_window(old.window)?;
            self.conn.free_colormap(old.colormap)?;
            self.mapped = false;
            self.geometry = None;
            self.shown.clear();
        }
        Ok(())
    }

    /// 返回 `true` 表示确实向 X 服务器上传了新画面。
    pub fn render(
        &mut self,
        snapshots: &[ParticleSnapshot],
        bounds: ScreenRect,
    ) -> Result<bool, BoxError> {
        self.drain_events()?;
        self.sync_compositor()?;
        let (w, h) = (bounds.width().min(MAX_W), bounds.height().min(MAX_H));
        compose_into(&mut self.frame, snapshots, bounds.left, bounds.top, w, h);
        if !self.surface.composited {
            underlay_into(&mut self.under, snapshots, bounds.left, bounds.top, w, h);
            flatten_onto(&mut self.frame, &self.under);
        }
        let moved = self.geometry != Some(bounds);
        if !moved && self.mapped && self.frame == self.shown {
            return Ok(false);
        }
        let window = self.surface.window;
        // 移动/缩放/首次映射与像素上传之间暂停其他客户端（含合成器），
        // 否则它可能合成出一帧空白或错位画面，表现为原字闪一下。
        let atomic = moved || !self.mapped;
        if atomic {
            self.conn.grab_server()?;
        }
        if moved {
            self.conn.configure_window(
                window,
                &ConfigureWindowAux::new()
                    .x(bounds.left)
                    .y(bounds.top)
                    .width(w as u32)
                    .height(h as u32)
                    .stack_mode(StackMode::ABOVE),
            )?;
            self.geometry = Some(bounds);
        }
        if !self.surface.composited {
            opaque_runs_into(&mut self.runs, &self.frame, w, h);
            self.conn.shape_rectangles(
                shape::SO::SET,
                shape::SK::BOUNDING,
                ClipOrdering::UNSORTED,
                window,
                0,
                0,
                &self.runs,
            )?;
        }
        if !self.mapped {
            self.conn.map_window(window)?;
            self.mapped = true;
        }
        let (data, stride) = if self.surface.depth == 16 {
            x11::to_rgb565(&mut self.packed, &self.frame, w as usize);
            (&self.packed, x11::rgb565_stride(w as usize))
        } else {
            (&self.frame, w as usize * 4)
        };
        // 分带上传，避免超过单个 X 请求上限。
        let limit = self
            .conn
            .maximum_request_bytes()
            .saturating_sub(64)
            .min(1 << 18);
        let rows = (limit / stride).max(1);
        for (i, band) in data.chunks(stride * rows).enumerate() {
            self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                window,
                self.surface.gc,
                w as u16,
                (band.len() / stride) as u16,
                0,
                (i * rows) as i16,
                0,
                self.surface.depth,
                band,
            )?;
        }
        if atomic {
            self.conn.ungrab_server()?;
        }
        self.conn.flush()?;
        self.shown.clone_from(&self.frame);
        Ok(true)
    }

    /// 与服务器往返一次（仅调试计时用）。
    pub fn sync(&self) -> Result<(), BoxError> {
        self.conn.get_input_focus()?.reply()?;
        Ok(())
    }
}

/// 是否有常驻进程持有单实例锁。
pub(super) fn instance_running() -> Result<bool, BoxError> {
    let (conn, screen) = x11rb::connect(None)?;
    let atom = conn
        .intern_atom(false, instance_atom_name(screen).as_bytes())?
        .reply()?
        .atom;
    let owner = conn.get_selection_owner(atom)?.reply()?.owner;
    Ok(owner != x11rb::NONE)
}

pub(super) fn instance_atom_name(screen: usize) -> String {
    format!("_LETTERDANCE_INSTANCE_S{screen}")
}

fn create_surface(
    conn: &RustConnection,
    screen: usize,
    compositor: bool,
) -> Result<Surface, BoxError> {
    let info = &conn.setup().roots[screen];
    let argb = info
        .allowed_depths
        .iter()
        .filter(|d| d.depth == 32)
        .flat_map(|d| d.visuals.iter())
        .find(|v| v.class == VisualClass::TRUE_COLOR)
        .map(|v| v.visual_id);
    let (depth, visual, composited) = match argb {
        Some(visual) if compositor => (32, visual, true),
        // 没有 ARGB visual 时即使有合成器也走 Shape 模式。
        _ => (
            info.root_depth,
            info.root_visual,
            compositor && argb.is_some(),
        ),
    };
    let colormap = conn.generate_id()?;
    conn.create_colormap(ColormapAlloc::NONE, colormap, info.root, visual)?
        .check()?;
    let window = conn.generate_id()?;
    conn.create_window(
        depth,
        window,
        info.root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        visual,
        &CreateWindowAux::new()
            .override_redirect(1)
            .background_pixmap(x11rb::NONE)
            .border_pixel(0)
            .colormap(colormap),
    )?
    .check()?;
    // 空输入区域：鼠标点击完全穿透。
    conn.shape_rectangles(
        shape::SO::SET,
        shape::SK::INPUT,
        ClipOrdering::UNSORTED,
        window,
        0,
        0,
        &[],
    )?;
    conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        b"LetterDance Overlay",
    )?;
    conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        b"letterdance\0LetterDance\0",
    )?;
    let kind = conn
        .intern_atom(false, b"_NET_WM_WINDOW_TYPE")?
        .reply()?
        .atom;
    let tooltip = conn
        .intern_atom(false, b"_NET_WM_WINDOW_TYPE_TOOLTIP")?
        .reply()?
        .atom;
    conn.change_property32(PropMode::REPLACE, window, kind, AtomEnum::ATOM, &[tooltip])?;
    let gc = conn.generate_id()?;
    conn.create_gc(gc, window, &CreateGCAux::new())?;
    conn.flush()?;
    Ok(Surface {
        window,
        gc,
        colormap,
        depth,
        composited,
    })
}

/// 生成预乘 BGRA 帧：先铺背景遮罩，再叠加平移/旋转后的原字形。
pub(super) fn compose_into(
    buf: &mut Vec<u8>,
    snapshots: &[ParticleSnapshot],
    origin_x: i32,
    origin_y: i32,
    w: i32,
    h: i32,
) {
    let (w, h) = (w.max(0), h.max(0));
    buf.clear();
    buf.resize(w as usize * h as usize * 4, 0);
    let local = |r: ScreenRect| {
        (
            r.left.saturating_sub(origin_x),
            r.top.saturating_sub(origin_y),
            r.right.saturating_sub(origin_x),
            r.bottom.saturating_sub(origin_y),
        )
    };
    for s in snapshots.iter().filter(|s| s.mask_active) {
        let (l, t, r, b) = local(s.screen_rect);
        let (x0, x1) = (l.clamp(0, w) as usize, r.clamp(0, w) as usize);
        let color = [s.bg_color.2, s.bg_color.1, s.bg_color.0, 255];
        for y in t.clamp(0, h)..b.clamp(0, h) {
            let row = y as usize * w as usize;
            for px in buf[(row + x0) * 4..(row + x1.max(x0)) * 4].chunks_exact_mut(4) {
                px.copy_from_slice(&color);
            }
        }
    }
    for s in snapshots {
        let Some(glyph) = &s.captured_glyph else {
            continue;
        };
        let (l, t, _, _) = local(s.screen_rect);
        draw_glyph(
            buf,
            w,
            h,
            glyph,
            l as f32 + s.dx,
            t as f32 + s.dy,
            s.rotation_deg,
            s.alpha,
        );
    }
}

/// 绕字形中心旋转，双线性采样预乘纹理（纹理外视为全透明，边缘自然抗锯齿）。
#[allow(clippy::too_many_arguments)]
fn draw_glyph(
    buf: &mut [u8],
    w: i32,
    h: i32,
    glyph: &CapturedGlyph,
    left: f32,
    top: f32,
    rotation_deg: f32,
    alpha: f32,
) {
    let (gw, gh) = (glyph.width as i32, glyph.height as i32);
    if gw <= 0 || gh <= 0 || alpha <= 0.0 || glyph.bgra_premul.len() < (gw * gh * 4) as usize {
        return;
    }
    let (half_w, half_h) = (gw as f32 / 2.0, gh as f32 / 2.0);
    let (cx, cy) = (left + half_w, top + half_h);
    let (sin, cos) = rotation_deg.to_radians().sin_cos();
    // 不用 `hypot`：`hypotf` 会把最低 glibc 抬到 2.35。
    let reach = (half_w * half_w + half_h * half_h).sqrt() + 1.0;
    let texel = |x: i32, y: i32| -> [f32; 4] {
        if x < 0 || y < 0 || x >= gw || y >= gh {
            return [0.0; 4];
        }
        let i = ((y * gw + x) * 4) as usize;
        let p = &glyph.bgra_premul[i..i + 4];
        [
            f32::from(p[0]),
            f32::from(p[1]),
            f32::from(p[2]),
            f32::from(p[3]),
        ]
    };
    for y in ((cy - reach).floor() as i32).max(0)..((cy + reach).ceil() as i32).min(h) {
        for x in ((cx - reach).floor() as i32).max(0)..((cx + reach).ceil() as i32).min(w) {
            let (px, py) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
            let u = px * cos + py * sin + half_w - 0.5;
            let v = -px * sin + py * cos + half_h - 0.5;
            let (u0, v0) = (u.floor(), v.floor());
            let (fu, fv) = (u - u0, v - v0);
            let (u0, v0) = (u0 as i32, v0 as i32);
            if u0 < -1 || v0 < -1 || u0 >= gw || v0 >= gh {
                continue;
            }
            let (a, b, c, d) = (
                texel(u0, v0),
                texel(u0 + 1, v0),
                texel(u0, v0 + 1),
                texel(u0 + 1, v0 + 1),
            );
            let mut src = [0.0f32; 4];
            for i in 0..4 {
                let upper = a[i] + (b[i] - a[i]) * fu;
                let lower = c[i] + (d[i] - c[i]) * fu;
                src[i] = (upper + (lower - upper) * fv) * alpha;
            }
            if src[3] < 0.5 {
                continue;
            }
            let keep = 1.0 - src[3] / 255.0;
            let i = (y as usize * w as usize + x as usize) * 4;
            for (dst, s) in buf[i..i + 4].iter_mut().zip(src) {
                *dst = (s + f32::from(*dst) * keep + 0.5).min(255.0) as u8;
            }
        }
    }
}

/// 浮层下方此刻屏幕上的内容：各字符列铺自己的背景色；未遮罩的原字仍在原位。
fn underlay_into(
    buf: &mut Vec<u8>,
    snapshots: &[ParticleSnapshot],
    origin_x: i32,
    origin_y: i32,
    w: i32,
    h: i32,
) {
    let (w, h) = (w.max(0), h.max(0));
    buf.clear();
    let Some(first) = snapshots.first() else {
        return;
    };
    let bgra = |c: (u8, u8, u8)| [c.2, c.1, c.0, 255];
    for _ in 0..w as usize * h as usize {
        buf.extend_from_slice(&bgra(first.bg_color));
    }
    for s in snapshots {
        let l = s.screen_rect.left.saturating_sub(origin_x).clamp(0, w) as usize;
        let r = s.screen_rect.right.saturating_sub(origin_x).clamp(0, w) as usize;
        for row in buf.chunks_exact_mut((w as usize * 4).max(1)) {
            for px in row[l * 4..r.max(l) * 4].chunks_exact_mut(4) {
                px.copy_from_slice(&bgra(s.bg_color));
            }
        }
    }
    for s in snapshots.iter().filter(|s| !s.mask_active) {
        if let Some(glyph) = &s.captured_glyph {
            let left = s.screen_rect.left.saturating_sub(origin_x) as f32;
            let top = s.screen_rect.top.saturating_sub(origin_y) as f32;
            draw_glyph(buf, w, h, glyph, left, top, 0.0, 1.0);
        }
    }
}

/// 无合成器时没有半透明：把半透明像素预先混到下方内容上，避免黑底和发黑的边缘。
/// alpha 保留，供 Shape 裁剪判断。
fn flatten_onto(pixels: &mut [u8], under: &[u8]) {
    for (px, below) in pixels.chunks_exact_mut(4).zip(under.chunks_exact(4)) {
        if px[3] == 0 || px[3] == 255 {
            continue;
        }
        let rest = 255 - u16::from(px[3]);
        for c in 0..3 {
            px[c] = px[c].saturating_add((u16::from(below[c]) * rest / 255) as u8);
        }
    }
}

fn opaque_runs_into(out: &mut Vec<Rectangle>, pixels: &[u8], w: i32, h: i32) {
    out.clear();
    if w <= 0 || h <= 0 {
        return;
    }
    for (y, row) in pixels
        .chunks_exact(w as usize * 4)
        .take(h as usize)
        .enumerate()
    {
        let mut start = None;
        for x in 0..=w as usize {
            // 已与下方内容混合过，极淡像素也可以安全显示。
            let solid = x < w as usize && row[x * 4 + 3] >= 2;
            match (solid, start) {
                (true, None) => start = Some(x),
                (false, Some(s)) => {
                    out.push(Rectangle {
                        x: s as i16,
                        y: y as i16,
                        width: (x - s) as u16,
                        height: 1,
                    });
                    start = None;
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::sync::Arc;

    pub fn snapshot(alpha: f32, dy: f32) -> ParticleSnapshot {
        ParticleSnapshot {
            id: 1,
            screen_rect: ScreenRect {
                left: 10,
                top: 10,
                right: 12,
                bottom: 12,
            },
            mask_active: true,
            bg_color: (10, 20, 30),
            captured_glyph: Some(Arc::new(CapturedGlyph {
                width: 2,
                height: 2,
                bgra_premul: vec![255; 16],
            })),
            fallback_char: None,
            fallback_fg_color: (0.0, 0.0, 0.0),
            dx: 0.0,
            dy,
            rotation_deg: 0.0,
            alpha,
        }
    }

    fn compose(s: &[ParticleSnapshot], x: i32, y: i32, w: i32, h: i32) -> Vec<u8> {
        let mut buf = vec![7; 3];
        compose_into(&mut buf, s, x, y, w, h);
        buf
    }

    #[test]
    fn mask_is_painted_in_bgra_and_hidden_glyph_leaves_it_untouched() {
        let buf = compose(&[snapshot(0.0, 0.0)], 10, 10, 2, 2);
        assert_eq!(&buf[..4], &[30, 20, 10, 255]);
        assert_eq!(buf.len(), 16);
    }

    #[test]
    fn glyph_at_rest_is_pixel_exact_and_offset_by_whole_dy() {
        let buf = compose(&[snapshot(1.0, 2.0)], 10, 10, 2, 6);
        assert_eq!(&buf[2 * 2 * 4..][..4], &[255, 255, 255, 255]);
        assert_eq!(&buf[5 * 2 * 4..][..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn half_pixel_motion_is_bilinear_and_stays_premultiplied() {
        let mut s = snapshot(1.0, 0.5);
        s.mask_active = false;
        let buf = compose(&[s], 10, 10, 2, 4);
        let top = &buf[..4];
        assert!((126..=129).contains(&top[3]), "alpha {}", top[3]);
        assert!(buf
            .chunks_exact(4)
            .all(|p| p[..3].iter().all(|&c| c <= p[3])));
    }

    #[test]
    fn vertical_rise_moves_the_ink_centroid_smoothly() {
        // 2px 宽、4px 高的字形从 13px 下方以 1/8px 步进上浮，墨迹重心必须同步连续移动。
        let centroid = |dy: f32| {
            let mut s = snapshot(1.0, dy);
            s.mask_active = false;
            let buf = compose(&[s], 10, 10, 4, 24);
            let (mut sum, mut weight) = (0.0f32, 0.0f32);
            for (i, p) in buf.chunks_exact(4).enumerate() {
                sum += (i / 4) as f32 * f32::from(p[3]);
                weight += f32::from(p[3]);
            }
            sum / weight
        };
        let landed = centroid(0.0);
        for step in 0..=104 {
            let dy = 13.0 - step as f32 / 8.0;
            assert!((centroid(dy) - landed - dy).abs() < 0.02, "dy={dy}");
        }
    }

    #[test]
    fn rotation_is_antialiased() {
        let mut s = snapshot(1.0, 0.0);
        s.mask_active = false;
        s.rotation_deg = 30.0;
        let buf = compose(&[s], 8, 8, 6, 6);
        assert!(buf.chunks_exact(4).any(|p| p[3] > 0 && p[3] < 255));
    }

    #[test]
    fn negative_origin_huge_offsets_and_empty_frames_do_not_panic() {
        let mut s = snapshot(1.0, 0.0);
        s.screen_rect = ScreenRect {
            left: i32::MAX - 2,
            top: i32::MIN,
            right: i32::MAX,
            bottom: i32::MIN + 2,
        };
        assert!(compose(&[s], -500, 500, 4, 4).iter().all(|&b| b == 0));
        assert!(compose(&[snapshot(1.0, 0.0)], 0, 0, -1, 5).is_empty());
        let mut short = snapshot(1.0, 0.0);
        short.captured_glyph = Some(Arc::new(CapturedGlyph {
            width: 8,
            height: 8,
            bgra_premul: vec![1; 4],
        }));
        compose(&[short], 10, 10, 8, 8);
    }

    #[test]
    fn shape_runs_cover_only_visible_pixels() {
        let buf = compose(&[snapshot(1.0, 2.0)], 10, 10, 4, 6);
        let mut runs = Vec::new();
        opaque_runs_into(&mut runs, &buf, 4, 6);
        assert_eq!(runs.len(), 4);
        assert!(runs.iter().all(|r| r.x == 0 && r.width == 2));
    }

    #[test]
    fn flattening_blends_partial_alpha_onto_background() {
        let mut px = vec![0, 0, 0, 128, 0, 0, 0, 0];
        flatten_onto(&mut px, &[50, 100, 200, 255, 50, 100, 200, 255]);
        assert_eq!(&px[..4], &[24, 49, 99, 128]);
        assert_eq!(&px[4..], &[0, 0, 0, 0]);
    }

    #[test]
    fn uncomposited_faint_unmasked_glyph_is_visible_and_never_black() {
        let mut s = snapshot(0.25, 1.0);
        s.mask_active = false;
        s.bg_color = (255, 255, 255);
        s.captured_glyph = Some(Arc::new(CapturedGlyph {
            width: 2,
            height: 2,
            bgra_premul: [0, 0, 0, 255].repeat(4),
        }));
        let s = [s];
        let mut frame = compose(&s, 10, 10, 2, 4);
        let mut under = Vec::new();
        underlay_into(&mut under, &s, 10, 10, 2, 4);
        flatten_onto(&mut frame, &under);
        let mut runs = Vec::new();
        opaque_runs_into(&mut runs, &frame, 2, 4);
        assert!(!runs.is_empty());
        // 原字（第 0、1 行）本身是黑墨，浮层与之一致。
        assert_eq!(&frame[..3], &[0, 0, 0]);
        // 原字下方露出的那一行是白底上的淡墨：低不透明度可见且不是黑块。
        let below = &frame[2 * 2 * 4..][..4];
        assert!(below[0] < 255 && below[0] > 150, "{below:?}");
    }
}
