//! 跨平台的渲染指令类型（Windows 定位线程与 Linux AT-SPI 线程共用）。

use std::sync::Arc;

use crate::capture::{CapturedGlyph, ScreenRect};

/// 单个待上浮字符生成载荷。
#[derive(Debug, Clone)]
pub struct SpawnGlyphEvent {
    pub screen_rect: ScreenRect,
    pub dpi_scale: f32,
    pub bg_color: (u8, u8, u8),
    pub use_bg_mask: bool,
    pub captured_glyph: Option<Arc<CapturedGlyph>>,
    pub fallback_char: Option<char>,
    pub fallback_fg_color: (f32, f32, f32),
    pub delay_ms: u32,
}

/// 定位线程发送给主线程动画/渲染器的指令。
#[cfg(windows)]
#[derive(Debug, Clone)]
pub enum OverlayCommand {
    SpawnBatch {
        events: Vec<SpawnGlyphEvent>,
        is_ime_commit: bool,
    },
    CancelAll,
}
