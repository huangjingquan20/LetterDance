//! X11 辅助：按键时间戳与全局快捷键、屏幕截取、窗口几何与全屏检测。

use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, GrabMode, ImageFormat, ImageOrder, Mapping, ModMask,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use super::{BoxError, Msg, Shared};
use crate::capture::{RawBgraImage, ScreenRect};

const KEYSYM_K: u32 = 0x006b;
const KEYSYM_CONTROL: [u32; 2] = [0xffe3, 0xffe4];

pub(super) fn probe() -> Result<String, String> {
    let (conn, screen) = x11rb::connect(None).map_err(|e| format!("无法连接 X 服务器: {e}"))?;
    conn.xinput_xi_query_version(2, 2)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| format!("缺少 XInput2: {e}"))?;
    pixel_format(&conn, screen)?;
    let compositor = compositor_running(&conn, screen).map_err(|e| e.to_string())?;
    Ok(format!(
        "XInput2 可用，合成器{}",
        if compositor {
            "运行中"
        } else {
            "未运行（使用 Shape 裁剪，可随时启停）"
        }
    ))
}

/// 截图与浮层都按 32bpp 小端 BGRX 处理。
fn pixel_format(conn: &RustConnection, screen: usize) -> Result<(), String> {
    let setup = conn.setup();
    let depth = setup.roots[screen].root_depth;
    let bpp32 = setup
        .pixmap_formats
        .iter()
        .any(|f| f.depth == depth && f.bits_per_pixel == 32);
    if (depth == 24 || depth == 32) && bpp32 && setup.image_byte_order == ImageOrder::LSB_FIRST {
        Ok(())
    } else {
        Err(format!(
            "不支持的像素格式（色深 {depth}），需要 24 位真彩色"
        ))
    }
}

fn compositor_running(conn: &RustConnection, screen: usize) -> Result<bool, BoxError> {
    let atom = conn
        .intern_atom(false, format!("_NET_WM_CM_S{screen}").as_bytes())?
        .reply()?
        .atom;
    Ok(conn.get_selection_owner(atom)?.reply()?.owner != x11rb::NONE)
}

/// 当前键盘映射里第一列 keysym 命中 `wanted` 的键码。
fn keycodes(conn: &RustConnection, wanted: &[u32]) -> Result<Vec<u8>, BoxError> {
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let map = conn.get_keyboard_mapping(min, max - min + 1)?.reply()?;
    let per = usize::from(map.keysyms_per_keycode).max(1);
    Ok(map
        .keysyms
        .chunks(per)
        .enumerate()
        .filter(|(_, syms)| syms.first().is_some_and(|s| wanted.contains(s)))
        .filter_map(|(i, _)| u8::try_from(usize::from(min) + i).ok())
        .collect())
}

fn control_codes(conn: &RustConnection) -> Result<Vec<u8>, BoxError> {
    keycodes(conn, &KEYSYM_CONTROL)
}

/// （重新）注册 Ctrl+Alt+Shift+K，返回 K 的键码。
fn grab_hotkey(conn: &RustConnection, root: u32) -> Result<Option<u8>, BoxError> {
    let hotkey = keycodes(conn, &[KEYSYM_K])?.first().copied();
    conn.ungrab_key(0u8, root, ModMask::ANY)?;
    if let Some(code) = hotkey {
        let base = ModMask::CONTROL | ModMask::M1 | ModMask::SHIFT;
        // NumLock / CapsLock 打开时也要能触发。
        for extra in [
            ModMask::from(0u16),
            ModMask::LOCK,
            ModMask::M2,
            ModMask::LOCK | ModMask::M2,
        ] {
            let grabbed = conn
                .grab_key(
                    false,
                    root,
                    base | extra,
                    code,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )?
                .check();
            if let Err(err) = grabbed {
                super::warn(format_args!(
                    "快捷键 Ctrl+Alt+Shift+K 注册失败（可能被占用）: {err}"
                ));
                break;
            }
        }
    }
    conn.flush()?;
    Ok(hotkey)
}

/// 按住的 Ctrl 超过这个时间视为漏掉了松开事件（切换 VT 等），避免动画永久失效。
const CTRL_EXPIRY: Duration = Duration::from_secs(10);

#[derive(Default)]
struct HeldControls(Vec<(u32, Instant)>);

impl HeldControls {
    fn press(&mut self, code: u32, now: Instant) {
        self.release(code);
        self.0.push((code, now));
    }

    fn release(&mut self, code: u32) {
        self.0.retain(|&(c, _)| c != code);
    }

    fn any(&mut self, now: Instant) -> bool {
        self.0
            .retain(|&(_, at)| now.duration_since(at) < CTRL_EXPIRY);
        !self.0.is_empty()
    }
}

/// 启动两个线程：原始按键监听（只记录时间戳以及此刻是否按着 Ctrl）与全局快捷键。
///
/// 两者必须用不同的 X 连接：Xorg 在快捷键抓取生效期间不会向持有抓取的客户端投递
/// 原始事件，同一连接会漏掉 Ctrl 的松开。
pub(super) fn spawn_input_thread(shared: Shared) -> Result<(), BoxError> {
    spawn_hotkey_thread(shared.clone())?;

    let (conn, screen) = x11rb::connect(None)?;
    pixel_format(&conn, screen)?;
    let root = conn.setup().roots[screen].root;
    conn.xinput_xi_query_version(2, 2)?.reply()?;
    conn.xinput_xi_select_events(
        root,
        &[xinput::EventMask {
            deviceid: xinput::Device::ALL_MASTER.into(),
            mask: vec![xinput::XIEventMask::RAW_KEY_PRESS | xinput::XIEventMask::RAW_KEY_RELEASE],
        }],
    )?
    .check()?;
    let mut controls = control_codes(&conn)?;

    std::thread::Builder::new()
        .name("x11-input".into())
        .spawn(move || {
            let mut held = HeldControls::default();
            loop {
                match conn.wait_for_event() {
                    Ok(Event::XinputRawKeyPress(ev)) => {
                        if controls.iter().any(|&c| u32::from(c) == ev.detail) {
                            held.press(ev.detail, Instant::now());
                        } else {
                            shared.mark_key(held.any(Instant::now()));
                        }
                    }
                    Ok(Event::XinputRawKeyRelease(ev)) => held.release(ev.detail),
                    Ok(Event::MappingNotify(ev)) if ev.request != Mapping::POINTER => {
                        if let Ok(next) = control_codes(&conn) {
                            controls = next;
                        }
                    }
                    Ok(_) => {}
                    Err(err) => {
                        super::warn(format_args!("X11 连接中断: {err}"));
                        let _ = shared.tx.send(Msg::Quit);
                        break;
                    }
                }
            }
        })?;
    Ok(())
}

fn spawn_hotkey_thread(shared: Shared) -> Result<(), BoxError> {
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let mut hotkey = grab_hotkey(&conn, root)?;
    std::thread::Builder::new()
        .name("x11-hotkey".into())
        .spawn(move || loop {
            match conn.wait_for_event() {
                Ok(Event::KeyPress(ev)) if Some(ev.detail) == hotkey => {
                    let _ = shared.tx.send(Msg::Toggle);
                }
                Ok(Event::MappingNotify(ev)) if ev.request != Mapping::POINTER => {
                    match grab_hotkey(&conn, root) {
                        Ok(next) => hotkey = next,
                        Err(err) => super::warn(format_args!("重新注册快捷键失败: {err}")),
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        })?;
    Ok(())
}

pub(super) struct Screen {
    conn: RustConnection,
    root: u32,
    net_active_window: u32,
    net_wm_state: u32,
    net_wm_state_fullscreen: u32,
}

impl Screen {
    pub fn new() -> Result<Self, BoxError> {
        let (conn, screen) = x11rb::connect(None)?;
        let root = conn.setup().roots[screen].root;
        let atom = |name: &str| -> Result<u32, BoxError> {
            Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
        };
        let net_active_window = atom("_NET_ACTIVE_WINDOW")?;
        let net_wm_state = atom("_NET_WM_STATE")?;
        let net_wm_state_fullscreen = atom("_NET_WM_STATE_FULLSCREEN")?;
        Ok(Self {
            conn,
            root,
            net_active_window,
            net_wm_state,
            net_wm_state_fullscreen,
        })
    }

    /// 当前屏幕尺寸（每次查询，跟随分辨率/显示器变化）。
    pub fn size(&self) -> Option<(i32, i32)> {
        while self.conn.poll_for_event().ok()?.is_some() {}
        let g = self.conn.get_geometry(self.root).ok()?.reply().ok()?;
        Some((i32::from(g.width), i32::from(g.height)))
    }

    /// 截取根窗口区域；调用方需保证区域在屏幕内。
    pub fn capture(&self, rect: ScreenRect) -> Option<RawBgraImage> {
        let (w, h) = (
            rect.right.checked_sub(rect.left)?,
            rect.bottom.checked_sub(rect.top)?,
        );
        if !(1..=1024).contains(&w) || !(1..=1024).contains(&h) {
            return None;
        }
        let reply = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                self.root,
                i16::try_from(rect.left).ok()?,
                i16::try_from(rect.top).ok()?,
                w as u16,
                h as u16,
                !0,
            )
            .ok()?
            .reply()
            .ok()?;
        (reply.data.len() == (w * h * 4) as usize).then_some(RawBgraImage {
            width: w,
            height: h,
            data: reply.data,
        })
    }

    fn active_window(&self) -> Option<u32> {
        self.conn
            .get_property(
                false,
                self.root,
                self.net_active_window,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
            .filter(|&w| w != x11rb::NONE)
    }

    /// 活动窗口客户区在屏幕上的 `(x, y, 宽, 高)`。
    pub fn active_window_rect(&self) -> Option<(i32, i32, i32, i32)> {
        let window = self.active_window()?;
        let size = self.conn.get_geometry(window).ok()?.reply().ok()?;
        let origin = self
            .conn
            .translate_coordinates(window, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        Some((
            i32::from(origin.dst_x),
            i32::from(origin.dst_y),
            i32::from(size.width),
            i32::from(size.height),
        ))
    }

    pub fn active_window_is_fullscreen(&self) -> bool {
        self.fullscreen_query().unwrap_or(false)
    }

    fn fullscreen_query(&self) -> Option<bool> {
        let states = self
            .conn
            .get_property(
                false,
                self.active_window()?,
                self.net_wm_state,
                AtomEnum::ATOM,
                0,
                32,
            )
            .ok()?
            .reply()
            .ok()?;
        let found = states.value32()?.any(|a| a == self.net_wm_state_fullscreen);
        Some(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_control_is_tracked_per_key_and_expires() {
        let t = Instant::now();
        let mut held = HeldControls::default();
        held.press(37, t);
        held.press(105, t);
        held.release(37);
        assert!(held.any(t));
        held.release(105);
        assert!(!held.any(t));
        held.press(37, t);
        assert!(
            !held.any(t + CTRL_EXPIRY),
            "a lost release must not disable animations forever"
        );
    }
}
