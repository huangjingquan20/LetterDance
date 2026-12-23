//! X11 辅助：按键时间戳与全局快捷键、屏幕截取、窗口几何与全屏检测。

use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use x11rb::connection::Connection;
use x11rb::protocol::composite::{self, ConnectionExt as _};
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, GrabMode, ImageFormat,
    ImageOrder, Mapping, ModMask,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use super::visual_fallback::{Key, KeyKind};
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

/// Alt / Super：按住时的按键是快捷键，不是打字。
const KEYSYM_COMMAND: [u32; 4] = [0xffe9, 0xffea, 0xffeb, 0xffec];

/// 按 keysym 归类；只区分用途，不保留键值。`None` 为修饰键等无关按键。
/// 某个键码的基础 keysym（不含 Shift 层）。
fn keysym_of(conn: &RustConnection, code: u8) -> u32 {
    conn.get_keyboard_mapping(code, 1)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|m| m.keysyms.first().copied())
        .unwrap_or(0)
}

fn key_kind(sym: u32) -> Option<KeyKind> {
    match sym {
        0x20 | 0x30..=0x39 | 0xffb0..=0xffb9 => Some(KeyKind::Commit),
        0x21..=0x7e | 0xa0..=0xff | 0x100..=0x20ff | 0x0100_0000..=0x0110_ffff => {
            Some(KeyKind::Char)
        }
        // 小键盘运算符。
        0xffaa..=0xffaf => Some(KeyKind::Char),
        // BackSpace Tab Return Escape、导航键、小键盘回车、Delete。
        0xff08 | 0xff09 | 0xff0d | 0xff1b | 0xff50..=0xff58 | 0xff8d | 0xffff => {
            Some(KeyKind::Edit)
        }
        _ => None,
    }
}

/// 键码 -> 类别。
fn key_table(conn: &RustConnection) -> Result<[Option<KeyKind>; 256], BoxError> {
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let map = conn.get_keyboard_mapping(min, max - min + 1)?.reply()?;
    let per = usize::from(map.keysyms_per_keycode).max(1);
    let mut table = [None; 256];
    for (i, syms) in map.keysyms.chunks(per).enumerate() {
        if let Some(slot) = table.get_mut(usize::from(min) + i) {
            *slot = syms.first().and_then(|&s| key_kind(s));
        }
    }
    Ok(table)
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
pub(super) fn spawn_input_thread(shared: Shared, keys: Sender<Key>) -> Result<(), BoxError> {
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
    let mut commands = keycodes(&conn, &KEYSYM_COMMAND)?;
    let mut table = key_table(&conn)?;

    std::thread::Builder::new()
        .name("x11-input".into())
        .spawn(move || {
            let mut held = HeldControls::default();
            let mut command = HeldControls::default();
            loop {
                match conn.wait_for_event() {
                    Ok(Event::XinputRawKeyPress(ev)) => {
                        if controls.iter().any(|&c| u32::from(c) == ev.detail) {
                            held.press(ev.detail, Instant::now());
                        } else if commands.iter().any(|&c| u32::from(c) == ev.detail) {
                            command.press(ev.detail, Instant::now());
                            shared.mark_key(held.any(Instant::now()));
                            shared.mark_return(false);
                        } else {
                            let now = Instant::now();
                            let ctrl = held.any(now);
                            shared.mark_key(ctrl);
                            let sym = keysym_of(&conn, ev.detail as u8);
                            shared.mark_return(matches!(sym, 0xff0d | 0xff8d));
                            if let Some(&Some(kind)) = table.get(ev.detail as usize) {
                                let kind = if ctrl || command.any(now) {
                                    KeyKind::Edit
                                } else {
                                    kind
                                };
                                let _ = keys.try_send(Key { at: now, kind });
                            }
                        }
                    }
                    Ok(Event::XinputRawKeyRelease(ev)) => {
                        held.release(ev.detail);
                        command.release(ev.detail);
                    }
                    Ok(Event::MappingNotify(ev)) if ev.request != Mapping::POINTER => {
                        if let Ok(next) = control_codes(&conn) {
                            controls = next;
                        }
                        if let Ok(next) = keycodes(&conn, &KEYSYM_COMMAND) {
                            commands = next;
                        }
                        if let Ok(next) = key_table(&conn) {
                            table = next;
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

/// 焦点顶层窗口（客户区）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Window {
    pub id: u32,
    pub rect: ScreenRect,
    pub pid: Option<u32>,
}

pub(super) struct Screen {
    /// 当前被本连接自动重定向的窗口。
    redirected: std::cell::Cell<u32>,
    net_wm_pid: u32,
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
        let net_wm_pid = atom("_NET_WM_PID")?;
        // Composite 缺失时仍可工作（截图可能含遮挡窗口）。
        if let Ok(cookie) = conn.composite_query_version(0, 4) {
            let _ = cookie.reply();
        }
        Ok(Self {
            redirected: std::cell::Cell::new(x11rb::NONE),
            net_wm_pid,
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

    /// 活动窗口；没有窗口管理器时取输入焦点所在的顶层窗口。
    pub fn focused_window(&self) -> Option<Window> {
        let id = match self.active_window() {
            Some(id) => id,
            None => self.input_focus_toplevel()?,
        };
        let size = self.conn.get_geometry(id).ok()?.reply().ok()?;
        let origin = self
            .conn
            .translate_coordinates(id, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        let (x, y) = (i32::from(origin.dst_x), i32::from(origin.dst_y));
        Some(Window {
            id,
            rect: ScreenRect {
                left: x,
                top: y,
                right: x + i32::from(size.width),
                bottom: y + i32::from(size.height),
            },
            pid: self
                .conn
                .get_property(false, id, self.net_wm_pid, AtomEnum::CARDINAL, 0, 1)
                .ok()?
                .reply()
                .ok()?
                .value32()
                .and_then(|mut v| v.next()),
        })
    }

    fn input_focus_toplevel(&self) -> Option<u32> {
        let mut id = self.conn.get_input_focus().ok()?.reply().ok()?.focus;
        // 0 = None，1 = PointerRoot。
        for _ in 0..32 {
            if id <= 1 || id == self.root {
                return None;
            }
            let tree = self.conn.query_tree(id).ok()?.reply().ok()?;
            if tree.parent == self.root {
                return Some(id);
            }
            id = tree.parent;
        }
        None
    }

    /// 小写的 WM_CLASS / 进程名 / 可执行文件名，用于黑名单。
    pub fn window_names(&self, window: &Window) -> Vec<String> {
        let mut names = Vec::new();
        if let Some(reply) = self
            .conn
            .get_property(
                false,
                window.id,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                0,
                64,
            )
            .ok()
            .and_then(|c| c.reply().ok())
        {
            names.extend(
                reply
                    .value
                    .split(|&b| b == 0)
                    .map(|s| String::from_utf8_lossy(s).into_owned()),
            );
        }
        if let Some(pid) = window.pid {
            names.extend(std::fs::read_to_string(format!("/proc/{pid}/comm")).ok());
            if let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) {
                names.extend(exe.file_name().map(|n| n.to_string_lossy().into_owned()));
            }
        }
        for n in &mut names {
            *n = n.trim().to_lowercase();
        }
        names.retain(|n| !n.is_empty());
        names
    }

    /// 读取窗口自身内容（屏幕坐标 `area` 须在窗口内）；超出屏幕的部分会裁掉后补零。
    pub fn capture_window(&self, window: &Window, area: ScreenRect) -> Option<RawBgraImage> {
        // X 资源号会被新客户端复用：靠 DestroyNotify 让缓存失效。
        while let Ok(Some(event)) = self.conn.poll_for_event() {
            if matches!(event, Event::DestroyNotify(ev) if ev.window == self.redirected.get()) {
                self.redirected.set(x11rb::NONE);
            }
        }
        if self.redirected.get() != window.id {
            if let Ok(c) = self.conn.change_window_attributes(
                window.id,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
            ) {
                c.ignore_error();
            }
            let old = self.redirected.replace(window.id);
            if old != x11rb::NONE {
                if let Ok(c) = self
                    .conn
                    .composite_unredirect_window(old, composite::Redirect::AUTOMATIC)
                {
                    c.ignore_error();
                }
            }
            if let Ok(c) = self
                .conn
                .composite_redirect_window(window.id, composite::Redirect::AUTOMATIC)
            {
                c.ignore_error();
            }
        }
        let (w, h) = (area.right - area.left, area.bottom - area.top);
        let reply = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                window.id,
                i16::try_from(area.left - window.rect.left).ok()?,
                i16::try_from(area.top - window.rect.top).ok()?,
                u16::try_from(w).ok()?,
                u16::try_from(h).ok()?,
                !0,
            )
            .ok()?
            .reply()
            .ok()?;
        (reply.data.len() >= (w * h * 4) as usize).then_some(RawBgraImage {
            width: w,
            height: h,
            data: reply.data,
        })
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
