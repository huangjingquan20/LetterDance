//! 透明穿透置顶浮层窗口与 Direct2D + DirectWrite 双通道渲染模块。
//!
//! 极简双通道渲染（最多同时渲染当前 + 前 2 个字符）：
//! 1. **Pass 1（背景遮罩层）**：对启用 `mask_active` 的活跃粒子（含错峰等待期），
//!    在其原位 `screen_rect` 填充目标应用自身的背景色，彻底遮蔽底层静止原字。
//! 2. **Pass 2（原生字形上升层）**：将抓屏提取出的 `CapturedGlyph` 缓存为 `ID2D1Bitmap`，
//!    按 `cubic-bezier(0.22, 1, 0.36, 1)` 从 `+7px` 向上位移至 `0px`、`opacity: 0 -> 1`；
//!    若特殊窗口抓屏不可用，则无缝降级为干净的 DirectWrite 字符上浮。

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

use windows::core::{w, HSTRING, PCWSTR, Result};
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::{
    COLORREF, D2DERR_RECREATE_TARGET, E_INVALIDARG, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F,
    D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap, ID2D1DCRenderTarget, ID2D1Factory, ID2D1SolidColorBrush,
    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_PROPERTIES,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_TEXT_ALIGNMENT_CENTER,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, RegisterClassExW, SetWindowDisplayAffinity, SetWindowPos,
    ShowWindow, UpdateLayeredWindow, HTTRANSPARENT, HWND_TOPMOST, MA_NOACTIVATE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE,
    WDA_NONE, WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::animator::{Animator, ParticleSnapshot};
use crate::capture::{CapturedGlyph, ScreenRect};
use crate::debug_log;
use crate::win_raii::{current_module_instance, LayeredSurface, OwnedWindow};

const OVERLAY_CLASS_NAME: PCWSTR = w!("LetterDanceOverlayClass");
const MAX_TEXT_FORMAT_CACHE: usize = 32;

static OVERLAY_FRAMES_RENDERED: AtomicU64 = AtomicU64::new(0);
static OVERLAY_PRESENT_ERRORS: AtomicU64 = AtomicU64::new(0);
static OVERLAY_LAST_PRESENT_ERR: AtomicU32 = AtomicU32::new(0);

/// 返回本次运行期间成功提交到桌面分层窗口 (`UpdateLayeredWindow`) 的动画总帧数。
pub fn rendered_frame_count() -> u64 {
    OVERLAY_FRAMES_RENDERED.load(Ordering::Relaxed)
}

/// 返回本次运行期间浮层绘制或提交失败的总次数。
pub fn present_error_count() -> u64 {
    OVERLAY_PRESENT_ERRORS.load(Ordering::Relaxed)
}

/// 返回最近一次浮层提交失败的 HRESULT 错误码（`0` 表示无错误）。
pub fn last_present_error_code() -> u32 {
    OVERLAY_LAST_PRESENT_ERR.load(Ordering::Relaxed)
}

/// 透明穿透置顶浮层渲染器。
pub struct OverlayRenderer {
    window: OwnedWindow,
    d2d_factory: ID2D1Factory,
    dc_target: ID2D1DCRenderTarget,
    brush: ID2D1SolidColorBrush,
    dwrite_factory: IDWriteFactory,
    text_formats: HashMap<(String, u32), IDWriteTextFormat>,
    bitmap_cache: HashMap<u64, ID2D1Bitmap>,
    surface: Option<LayeredSurface>,
    visible: bool,
    display_affinity_ok: bool,
}

impl OverlayRenderer {
    /// 创建浮层隐藏窗口并初始化 Direct2D / DirectWrite 资源（默认启用防截屏隔离）。
    #[allow(dead_code)]
    pub fn new() -> Result<Self> {
        Self::new_with_capture_exclusion(true)
    }

    /// 创建浮层隐藏窗口，并按需启用或关闭 `WDA_EXCLUDEFROMCAPTURE` 防截屏隔离。
    pub fn new_with_capture_exclusion(exclude_from_capture: bool) -> Result<Self> {
        let hinstance = current_module_instance();

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(overlay_wnd_proc),
            hInstance: hinstance,
            lpszClassName: OVERLAY_CLASS_NAME,
            ..Default::default()
        };
        // SAFETY: 注册仅用于当前进程浮层的窗口类。
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        // SAFETY: 创建全扩展样式透明穿透置顶无焦点工具窗口；由 `OwnedWindow` RAII 销毁。
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW,
                OVERLAY_CLASS_NAME,
                w!("LetterDanceOverlay"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                hinstance,
                None,
            )?
        };
        let window = OwnedWindow(hwnd);

        // 从系统截屏管线排除浮层自身，与不传 CAPTUREBLT 的抓屏策略形成双保险；
        // 若用户允许远程协助/录屏可见 (`allow_screen_capture = true`)，则保留默认的 `WDA_NONE`。
        let display_affinity_ok = if exclude_from_capture {
            // SAFETY: `window.hwnd()` 为本进程拥有的顶层窗口。
            unsafe { SetWindowDisplayAffinity(window.hwnd(), WDA_EXCLUDEFROMCAPTURE) }.is_ok()
        } else {
            false
        };
        if debug_log::is_enabled() {
            debug_log::log_event(
                "OVERLAY",
                &format!(
                    "init hwnd=0x{:x} exclude_req={} wda_active={}",
                    window.hwnd().0 as isize,
                    exclude_from_capture,
                    display_affinity_ok
                ),
            );
        }

        // SAFETY: 创建单线程 Direct2D 工厂。
        let d2d_factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? };

        let (dc_target, brush) = create_dc_target_and_brush(&d2d_factory)?;

        // SAFETY: 创建共享 DirectWrite 工厂。
        let dwrite_factory: IDWriteFactory =
            unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };

        Ok(Self {
            window,
            d2d_factory,
            dc_target,
            brush,
            dwrite_factory,
            text_formats: HashMap::new(),
            bitmap_cache: HashMap::new(),
            surface: None,
            visible: false,
            display_affinity_ok,
        })
    }

    /// 浮层是否已成功启用 `WDA_EXCLUDEFROMCAPTURE`（需 Windows 10 2004+）。
    pub fn is_capture_excluded(&self) -> bool {
        self.display_affinity_ok
    }

    /// 运行时动态切换浮层防截屏属性（开启远程桌面/录屏可见时切换为 `WDA_NONE`）。
    pub fn set_capture_excluded(&mut self, excluded: bool) -> bool {
        let flag = if excluded {
            WDA_EXCLUDEFROMCAPTURE
        } else {
            WDA_NONE
        };
        // SAFETY: `self.window.hwnd()` 为本进程拥有的顶层分层浮层窗口。
        if unsafe { SetWindowDisplayAffinity(self.window.hwnd(), flag) }.is_ok() {
            self.display_affinity_ok = excluded;
            true
        } else {
            false
        }
    }

    /// 渲染当前帧所有活跃粒子；若已无活跃粒子则立即隐藏浮层窗口并清理位图缓存。
    pub fn render_frame(
        &mut self,
        animator: &Animator,
        font_family: &str,
        now: Instant,
    ) -> bool {
        let snapshots = animator.snapshots(now);
        let Some(bbox) = animator.compute_bounding_box(&snapshots) else {
            self.hide();
            return false;
        };

        let active_ids: HashSet<u64> = snapshots.iter().map(|s| s.id).collect();
        self.bitmap_cache.retain(|id, _| active_ids.contains(id));

        if self.ensure_surface(bbox).is_err() {
            return true;
        }

        if let Err(err) = run_draw_with_recovery(
            self,
            |r| r.draw_snapshots(bbox, &snapshots, font_family),
            |r| {
                r.bitmap_cache.clear();
                let (new_target, new_brush) = create_dc_target_and_brush(&r.d2d_factory)?;
                r.dc_target = new_target;
                r.brush = new_brush;
                Ok(())
            },
            |r| r.present_layered_window(bbox),
        ) {
            OVERLAY_PRESENT_ERRORS.fetch_add(1, Ordering::Relaxed);
            OVERLAY_LAST_PRESENT_ERR.store(err.code().0 as u32, Ordering::Relaxed);
            if debug_log::is_enabled() {
                debug_log::log_event(
                    "OVERLAY_ERR",
                    &format!("draw_failed hr=0x{:08x}", err.code().0 as u32),
                );
            }
        }
        true
    }

    /// 动画全结束或被打断时立即隐藏窗口并回收缓存资源。
    pub fn hide(&mut self) {
        if self.visible {
            // SAFETY: 隐藏无焦点浮层窗口，不触动前台焦点。
            unsafe {
                let _ = ShowWindow(self.window.hwnd(), SW_HIDE);
            }
            self.visible = false;
        }
        self.bitmap_cache.clear();
        if let Some(ref s) = self.surface {
            if s.width() > 640 || s.height() > 640 {
                self.surface = None;
            }
        }
    }

    pub fn clear_font_cache(&mut self) {
        self.text_formats.clear();
    }

    fn ensure_surface(&mut self, bbox: ScreenRect) -> Result<()> {
        let req_w = bbox.width();
        let req_h = bbox.height();
        let need_new = match self.surface.as_ref() {
            Some(s) => s.width() < req_w || s.height() < req_h,
            None => true,
        };
        if need_new {
            let bucket_w = ((req_w + 63) / 64 * 64).max(128);
            let bucket_h = ((req_h + 63) / 64 * 64).max(128);
            self.surface = Some(LayeredSurface::new(bucket_w, bucket_h)?);
        }
        Ok(())
    }

    fn draw_snapshots(
        &mut self,
        bbox: ScreenRect,
        snapshots: &[ParticleSnapshot],
        font_family: &str,
    ) -> Result<()> {
        for s in snapshots {
            if s.alpha > 0.005 {
                if let Some(ref glyph) = s.captured_glyph {
                    if !self.bitmap_cache.contains_key(&s.id) {
                        if let Ok(bmp) = upload_d2d_bitmap(&self.dc_target, glyph) {
                            self.bitmap_cache.insert(s.id, bmp);
                        }
                    }
                }
            }
        }

        let hdc = self
            .surface
            .as_ref()
            .expect("surface must exist after ensure_surface")
            .hdc();
        let w = bbox.width();
        let h = bbox.height();
        let bind_rect = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };

        // SAFETY: 绑定 `LayeredSurface` 内存 DC 并清屏为全透明。
        unsafe {
            self.dc_target.BindDC(hdc, &bind_rect)?;
            self.dc_target.BeginDraw();
            self.dc_target.SetTransform(&Matrix3x2::identity());
            self.dc_target.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
        }

        // === Pass 1：背景遮罩层（隐藏底层静止原字，含 26ms 错峰等待期） ===
        for s in snapshots {
            if !s.mask_active {
                continue;
            }
            let mask_rect = D2D_RECT_F {
                left: (s.screen_rect.left - bbox.left) as f32,
                top: (s.screen_rect.top - bbox.top) as f32,
                right: (s.screen_rect.right - bbox.left) as f32,
                bottom: (s.screen_rect.bottom - bbox.top) as f32,
            };
            // SAFETY: 使用不透明目标背景色精确覆盖底层静态原字区域，彻底杜绝重影。
            unsafe {
                self.brush.SetColor(&D2D1_COLOR_F {
                    r: s.bg_color.0 as f32 / 255.0,
                    g: s.bg_color.1 as f32 / 255.0,
                    b: s.bg_color.2 as f32 / 255.0,
                    a: 1.0,
                });
                self.dc_target.FillRectangle(&mask_rect, &self.brush);
            }
        }

        // === Pass 2：原生字形上浮层 ===
        for s in snapshots {
            if s.alpha <= 0.005 {
                continue;
            }

            let lx = (s.screen_rect.left - bbox.left) as f32 + s.dx;
            let ly = (s.screen_rect.top - bbox.top) as f32 + s.dy;
            let cell_w = s.screen_rect.width() as f32;
            let cell_h = s.screen_rect.height() as f32;

            if let Some(bmp) = self.bitmap_cache.get(&s.id) {
                if s.rotation_deg.abs() < 0.01 {
                    let dst_rect = D2D_RECT_F {
                        left: lx,
                        top: ly,
                        right: lx + cell_w,
                        bottom: ly + cell_h,
                    };
                    // SAFETY: `bmp` 属于当前 `dc_target`，纯平移 + 全局透明度保持 1:1 像素锐度。
                    unsafe {
                        self.dc_target.SetTransform(&Matrix3x2::identity());
                        self.dc_target.DrawBitmap(
                            bmp,
                            Some(&dst_rect),
                            s.alpha,
                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            None,
                        );
                    }
                } else {
                    let center = D2D_POINT_2F {
                        x: cell_w * 0.5,
                        y: cell_h * 0.5,
                    };
                    let transform = compose_rotation_transform(s.rotation_deg, lx, ly, center);
                    let dst_rect = D2D_RECT_F {
                        left: 0.0,
                        top: 0.0,
                        right: cell_w,
                        bottom: cell_h,
                    };
                    // SAFETY: 施加绕字符中心的轻微旋转矩阵后绘制位图。
                    unsafe {
                        self.dc_target.SetTransform(&transform);
                        self.dc_target.DrawBitmap(
                            bmp,
                            Some(&dst_rect),
                            s.alpha,
                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            None,
                        );
                    }
                }
            } else if let Some(ch) = s.fallback_char {
                let font_px = (cell_h * 0.86).clamp(12.0, 56.0);
                if let Ok(format) = self.get_or_create_text_format(font_family, font_px) {
                    let mut utf16 = [0u16; 2];
                    let glyph_slice = ch.encode_utf16(&mut utf16);
                    let pad = cell_w * 0.4;
                    let text_rect = D2D_RECT_F {
                        left: -pad,
                        top: -cell_h * 0.1,
                        right: cell_w + pad,
                        bottom: cell_h * 1.15,
                    };
                    let center = D2D_POINT_2F {
                        x: cell_w * 0.5,
                        y: cell_h * 0.5,
                    };
                    let transform = compose_rotation_transform(s.rotation_deg, lx, ly, center);
                    let (r, g, b) = s.fallback_fg_color;

                    // SAFETY: 仅在抓屏不可用时使用干净前景色渲染兜底字符。
                    unsafe {
                        self.dc_target.SetTransform(&transform);
                        self.brush.SetColor(&D2D1_COLOR_F {
                            r,
                            g,
                            b,
                            a: s.alpha,
                        });
                        self.dc_target.DrawText(
                            glyph_slice,
                            &format,
                            &text_rect,
                            &self.brush,
                            Default::default(),
                            Default::default(),
                        );
                    }
                }
            }
        }

        // SAFETY: 复位变换并提交 Direct2D 绘制命令到底层 DIBSection 像素缓冲区。
        unsafe {
            self.dc_target.SetTransform(&Matrix3x2::identity());
            self.dc_target.EndDraw(None, None)?;
        }
        Ok(())
    }

    fn present_layered_window(&mut self, bbox: ScreenRect) {
        let Some(surface) = self.surface.as_ref() else {
            return;
        };

        let pt_dst = POINT {
            x: bbox.left,
            y: bbox.top,
        };
        let size_dst = SIZE {
            cx: bbox.width(),
            cy: bbox.height(),
        };
        let pt_src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };

        // SAFETY: 提交预乘 Alpha 的离屏 DIBSection 至 DWM 分层窗口，并记录成功帧数或错误码。
        let update_res = unsafe {
            UpdateLayeredWindow(
                self.window.hwnd(),
                None,
                Some(&pt_dst),
                Some(&size_dst),
                surface.hdc(),
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
        };
        match update_res {
            Ok(()) => {
                let total = OVERLAY_FRAMES_RENDERED.fetch_add(1, Ordering::Relaxed) + 1;
                OVERLAY_LAST_PRESENT_ERR.store(0, Ordering::Relaxed);
                if !self.visible && debug_log::is_enabled() {
                    debug_log::log_event(
                        "RENDER",
                        &format!(
                            "show_burst total_frames={} bbox=({},{},{},{}) wda_excl={}",
                            total,
                            bbox.left,
                            bbox.top,
                            bbox.right,
                            bbox.bottom,
                            self.display_affinity_ok
                        ),
                    );
                }
            }
            Err(err) => {
                OVERLAY_PRESENT_ERRORS.fetch_add(1, Ordering::Relaxed);
                OVERLAY_LAST_PRESENT_ERR.store(err.code().0 as u32, Ordering::Relaxed);
                if debug_log::is_enabled() {
                    debug_log::log_event(
                        "OVERLAY_ERR",
                        &format!(
                            "UpdateLayeredWindow_failed hr=0x{:08x} bbox=({},{},{},{})",
                            err.code().0 as u32,
                            bbox.left,
                            bbox.top,
                            bbox.right,
                            bbox.bottom
                        ),
                    );
                }
            }
        }

        if !self.visible {
            // SAFETY: 无焦点置顶显示。
            unsafe {
                let _ = SetWindowPos(
                    self.window.hwnd(),
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            self.visible = true;
        }
    }

    fn get_or_create_text_format(
        &mut self,
        font_family: &str,
        font_px: f32,
    ) -> Result<IDWriteTextFormat> {
        let quantized_px = font_px.round().clamp(10.0, 72.0) as u32;
        let key = (font_family.to_string(), quantized_px);
        if let Some(fmt) = self.text_formats.get(&key) {
            return Ok(fmt.clone());
        }

        if self.text_formats.len() >= MAX_TEXT_FORMAT_CACHE {
            self.text_formats.clear();
        }

        let family_h = HSTRING::from(font_family);
        let locale_h = HSTRING::from("zh-CN");
        // SAFETY: 创建居中排版的 DirectWrite 字体格式。
        let fmt: IDWriteTextFormat = unsafe {
            let f = self.dwrite_factory.CreateTextFormat(
                &family_h,
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                quantized_px as f32,
                &locale_h,
            )?;
            let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            f
        };

        self.text_formats.insert(key, fmt.clone());
        Ok(fmt)
    }
}

fn run_draw_with_recovery<T>(
    ctx: &mut T,
    draw: impl Fn(&mut T) -> Result<()>,
    recreate: impl Fn(&mut T) -> Result<()>,
    present: impl Fn(&mut T),
) -> Result<()> {
    match draw(ctx) {
        Ok(()) => {
            present(ctx);
            Ok(())
        }
        Err(err) if err.code() == D2DERR_RECREATE_TARGET => {
            recreate(ctx)?;
            draw(ctx)?;
            present(ctx);
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn upload_d2d_bitmap(
    target: &ID2D1DCRenderTarget,
    glyph: &CapturedGlyph,
) -> Result<ID2D1Bitmap> {
    if glyph.width == 0 || glyph.height == 0 {
        return Err(windows::core::Error::from(E_INVALIDARG));
    }
    let expected_len = (glyph.width as usize)
        .checked_mul(glyph.height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| windows::core::Error::from(E_INVALIDARG))?;
    if glyph.bgra_premul.len() != expected_len {
        return Err(windows::core::Error::from(E_INVALIDARG));
    }

    let size = D2D_SIZE_U {
        width: glyph.width,
        height: glyph.height,
    };
    let props = D2D1_BITMAP_PROPERTIES {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
    };
    let pitch = glyph.width * 4;
    // SAFETY: `glyph.bgra_premul` 长度精确等于 `pitch * height`。
    unsafe {
        target.CreateBitmap(
            size,
            Some(glyph.bgra_premul.as_ptr() as *const c_void),
            pitch,
            &props,
        )
    }
}

fn create_dc_target_and_brush(
    factory: &ID2D1Factory,
) -> Result<(ID2D1DCRenderTarget, ID2D1SolidColorBrush)> {
    let props = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        usage: D2D1_RENDER_TARGET_USAGE_NONE,
        minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
    };

    // SAFETY: 创建与预乘 BGRA DIBSection 兼容的渲染目标并锁定灰度抗锯齿。
    let dc_target = unsafe { factory.CreateDCRenderTarget(&props)? };
    unsafe {
        dc_target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
    }

    let brush = unsafe {
        dc_target.CreateSolidColorBrush(
            &D2D1_COLOR_F {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 1.0,
            },
            None,
        )?
    };

    Ok((dc_target, brush))
}

#[inline]
fn compose_rotation_transform(
    rotation_deg: f32,
    tx: f32,
    ty: f32,
    center: D2D_POINT_2F,
) -> Matrix3x2 {
    let rad = rotation_deg.to_radians();
    let cos = rad.cos();
    let sin = rad.sin();

    let m31 = tx + center.x - (center.x * cos - center.y * sin);
    let m32 = ty + center.y - (center.x * sin + center.y * cos);

    Matrix3x2 {
        M11: cos,
        M12: sin,
        M21: -sin,
        M22: cos,
        M31: m31,
        M32: m32,
    }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ===================== 缺陷复现测试（在原始代码 9bceaaa 上失败，修复后通过） =====================
#[cfg(test)]
mod bug_proofs {
    use super::*;

    /// BUG-18：当 `draw_snapshots` 遇到 `D2DERR_RECREATE_TARGET` 重建渲染目标并重绘成功后，
    /// 原代码直接 `return true` 跳过了 `present_layered_window`，导致重绘帧没有刷新到屏幕上。
    #[test]
    fn bug18_recreate_target_recovery_must_present_redrawn_frame() {
        struct MockState {
            draws: usize,
            recreates: usize,
            presents: usize,
            second_draw_ok: bool,
        }

        let mut ok_case = MockState {
            draws: 0,
            recreates: 0,
            presents: 0,
            second_draw_ok: true,
        };
        run_draw_with_recovery(
            &mut ok_case,
            |s| {
                s.draws += 1;
                if s.draws == 1 {
                    Err(windows::core::Error::from(D2DERR_RECREATE_TARGET))
                } else if s.second_draw_ok {
                    Ok(())
                } else {
                    Err(windows::core::Error::from(E_INVALIDARG))
                }
            },
            |s| {
                s.recreates += 1;
                Ok(())
            },
            |s| s.presents += 1,
        )
        .unwrap();
        assert_eq!(ok_case.recreates, 1);
        assert_eq!(ok_case.draws, 2);
        assert_eq!(ok_case.presents, 1, "重建目标重绘成功后必须刷新分层窗口");

        let mut fail_case = MockState {
            draws: 0,
            recreates: 0,
            presents: 0,
            second_draw_ok: false,
        };
        let fail_res = run_draw_with_recovery(
            &mut fail_case,
            |s| {
                s.draws += 1;
                if s.draws == 1 {
                    Err(windows::core::Error::from(D2DERR_RECREATE_TARGET))
                } else {
                    Err(windows::core::Error::from(E_INVALIDARG))
                }
            },
            |s| {
                s.recreates += 1;
                Ok(())
            },
            |s| s.presents += 1,
        );
        assert!(fail_res.is_err());
        assert_eq!(fail_case.presents, 0, "重绘仍失败时不得呈现半成品帧");
    }

    /// BUG-24：`upload_d2d_bitmap` 缺乏尺寸与字节长度校验，对尺寸与缓冲不匹配的字形会越界读取。
    #[test]
    fn bug24_upload_d2d_bitmap_rejects_mismatched_buffer_len() {
        let renderer = OverlayRenderer::new().unwrap();
        // 预先分配 64 字节底层容量，确保即便未修复的代码也不会在此单测中直接进程崩溃
        let mut short_buf = Vec::with_capacity(64);
        short_buf.resize(8, 0u8);
        let invalid = CapturedGlyph {
            width: 2,
            height: 2,
            bgra_premul: short_buf,
        };
        assert!(
            upload_d2d_bitmap(&renderer.dc_target, &invalid).is_err(),
            "2x2 BGRA 仅 8 字节时必须拒绝上传"
        );

        let zero_dim = CapturedGlyph {
            width: 0,
            height: 2,
            bgra_premul: Vec::new(),
        };
        assert!(upload_d2d_bitmap(&renderer.dc_target, &zero_dim).is_err());

        let valid = CapturedGlyph {
            width: 2,
            height: 2,
            bgra_premul: vec![0u8; 16],
        };
        assert!(upload_d2d_bitmap(&renderer.dc_target, &valid).is_ok());
    }
}
