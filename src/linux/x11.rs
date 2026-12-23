//! X11 辅助：按键时间戳与全局快捷键、屏幕截取、窗口几何与全屏检测。

use std::sync::atomic::Ordering;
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
    let depth = pixel_format(&conn, screen)?;
    let root = &conn.setup().roots[screen];
    Ok(format!(
        "{}x{}，色深 {depth}",
        root.width_in_pixels, root.height_in_pixels
    ))
}

/// 诊断页的 X 环境检查行。
pub(super) fn environment() -> Vec<(&'static str, Option<bool>, String)> {
    let Ok((conn, screen)) = x11rb::connect(None) else {
        return Vec::new();
    };
    let extension = |name: &str| {
        conn.query_extension(name.as_bytes())
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.present)
    };
    let present = |ok: bool, missing: &str| {
        if ok {
            "可用".to_string()
        } else {
            missing.into()
        }
    };
    let compositor = compositor_running(&conn, screen).unwrap_or(false);
    let xinput = conn
        .xinput_xi_query_version(2, 2)
        .ok()
        .is_some_and(|c| c.reply().is_ok());
    let composite = extension("Composite");
    let xfixes = extension("XFIXES");
    let dpi = conn
        .get_property(
            false,
            conn.setup().roots[screen].root,
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            0,
            1 << 16,
        )
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| {
            String::from_utf8_lossy(&r.value)
                .lines()
                .find_map(|l| l.strip_prefix("Xft.dpi:").map(|v| v.trim().to_string()))
        });
    vec![
        (
            "合成器 (Compositor)",
            None,
            if compositor {
                "运行中（32 位透明浮层）".into()
            } else {
                "未运行（Shape 裁剪模式，可随时启停）".into()
            },
        ),
        (
            "XInput2",
            Some(xinput),
            present(xinput, "缺失：无法捕获按键"),
        ),
        (
            "XComposite",
            None,
            present(composite, "缺失：画面差分定位可能受遮挡影响"),
        ),
        ("XFixes", None, present(xfixes, "缺失（本程序不依赖）")),
        (
            "DPI / 缩放",
            None,
            format!(
                "Xft.dpi={} GDK_SCALE={}",
                dpi.as_deref().unwrap_or("未设置"),
                std::env::var("GDK_SCALE").unwrap_or_else(|_| "未设置".into()),
            ),
        ),
    ]
}

/// 内部一律使用 32bpp 小端 BGRX；16 位 RGB565 屏幕在收发时转换。
fn pixel_format(conn: &RustConnection, screen: usize) -> Result<u8, String> {
    let setup = conn.setup();
    let root = &setup.roots[screen];
    let depth = root.root_depth;
    let bpp = |want: u8| {
        setup
            .pixmap_formats
            .iter()
            .any(|f| f.depth == depth && f.bits_per_pixel == want)
    };
    let rgb565 = || {
        root.allowed_depths
            .iter()
            .flat_map(|d| d.visuals.iter())
            .any(|v| {
                v.visual_id == root.root_visual
                    && (v.red_mask, v.green_mask, v.blue_mask) == (0xf800, 0x07e0, 0x001f)
            })
    };
    let supported = match depth {
        24 | 32 => bpp(32),
        16 => bpp(16) && rgb565(),
        _ => false,
    };
    if supported && setup.image_byte_order == ImageOrder::LSB_FIRST {
        Ok(depth)
    } else {
        Err(format!(
            "不支持的像素格式（色深 {depth}），需要 24 位真彩色或 16 位 RGB565"
        ))
    }
}

/// ZPixmap 每行按 32 位对齐后的字节数。
pub(super) fn rgb565_stride(width: usize) -> usize {
    (width * 2).div_ceil(4) * 4
}

/// 把服务器返回的像素转成 BGRX；长度不足时返回 `None`。
pub(super) fn to_bgrx(depth: u8, mut data: Vec<u8>, w: i32, h: i32) -> Option<Vec<u8>> {
    let (w, h) = (usize::try_from(w).ok()?, usize::try_from(h).ok()?);
    if depth != 16 {
        if data.len() < w * h * 4 {
            return None;
        }
        data.truncate(w * h * 4);
        return Some(data);
    }
    let stride = rgb565_stride(w);
    if w == 0 || data.len() < stride * h {
        return None;
    }
    let mut out = Vec::with_capacity(w * h * 4);
    for row in data.chunks_exact(stride).take(h) {
        for p in row[..w * 2].chunks_exact(2) {
            let v = u16::from_le_bytes([p[0], p[1]]);
            let (r, g, b) = ((v >> 11) as u8, ((v >> 5) & 0x3f) as u8, (v & 0x1f) as u8);
            out.extend_from_slice(&[
                (b << 3) | (b >> 2),
                (g << 2) | (g >> 4),
                (r << 3) | (r >> 2),
                0,
            ]);
        }
    }
    Some(out)
}

/// BGRA 帧打包为 RGB565（含行对齐填充）。
pub(super) fn to_rgb565(out: &mut Vec<u8>, bgra: &[u8], w: usize) {
    out.clear();
    let pad = rgb565_stride(w) - w * 2;
    for row in bgra.chunks_exact(w * 4) {
        for p in row.chunks_exact(4) {
            let v =
                (u16::from(p[2] >> 3) << 11) | (u16::from(p[1] >> 2) << 5) | u16::from(p[0] >> 3);
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend(std::iter::repeat_n(0, pad));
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

/// 带 `k` 的物理键；任意键盘分组里都没有时退回 evdev 的 K 键位。
fn hotkey_code(conn: &RustConnection) -> Result<Option<u8>, BoxError> {
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let map = conn.get_keyboard_mapping(min, max - min + 1)?.reply()?;
    let per = usize::from(map.keysyms_per_keycode).max(1);
    let found = (0..per).find_map(|column| {
        map.keysyms
            .chunks(per)
            .position(|syms| syms.get(column) == Some(&KEYSYM_K))
    });
    Ok(found
        .and_then(|i| u8::try_from(usize::from(min) + i).ok())
        .or(Some(45).filter(|&c| c >= min && c <= max)))
}

/// NumLock / ScrollLock 实际绑定的修饰位（随键盘配置不同）。
fn lock_masks(conn: &RustConnection) -> Result<Vec<u16>, BoxError> {
    const LOCK_SYMS: [u32; 2] = [0xff7f, 0xff14];
    let codes = keycodes(conn, &LOCK_SYMS)?;
    let map = conn.get_modifier_mapping()?.reply()?;
    let per = usize::from(map.keycodes_per_modifier()).max(1);
    let mut masks = vec![u16::from(ModMask::LOCK)];
    for (bit, keys) in map.keycodes.chunks(per).enumerate() {
        // Mod2..Mod3 之外的位（Alt/Super/AltGr）不能当作锁定键忽略。
        if (3..8).contains(&bit) && bit != 6 && keys.iter().any(|k| *k != 0 && codes.contains(k)) {
            masks.push(1 << bit);
        }
    }
    Ok(masks)
}

/// （重新）注册 Ctrl+Alt+Shift+K，返回 K 的键码。
fn grab_hotkey(conn: &RustConnection, root: u32) -> Result<Option<u8>, BoxError> {
    let hotkey = hotkey_code(conn)?;
    conn.ungrab_key(0u8, root, ModMask::ANY)?;
    if let Some(code) = hotkey {
        let base = ModMask::CONTROL | ModMask::M1 | ModMask::SHIFT;
        // NumLock / CapsLock / ScrollLock 打开时也要能触发；带 Super 的组合不抓取。
        let locks = lock_masks(conn)?;
        for subset in 0..(1u32 << locks.len().min(4)) {
            let extra = locks
                .iter()
                .enumerate()
                .filter(|(i, _)| subset & (1 << i) != 0)
                .fold(0u16, |mask, (_, m)| mask | m);
            let extra = ModMask::from(extra);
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
    // 焦点窗口变化：视觉兜底提前记下“按键前”画面。
    let net_active_window = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")?
        .reply()?
        .atom;
    conn.change_window_attributes(
        root,
        &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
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
                            // BackSpace / Delete：立刻撤下遮罩，并作废排队中的插入。
                            let erase = matches!(sym, 0xff08 | 0xffff);
                            if erase {
                                shared.generation.fetch_add(1, Ordering::SeqCst);
                                let _ = shared.tx.send(Msg::CancelAll);
                            }
                            if let Some(&Some(kind)) = table.get(ev.detail as usize) {
                                super::stats::bump(&shared.stats.physical_keys);
                                let kind = if ctrl || command.any(now) {
                                    KeyKind::Edit
                                } else if sym == 0xff08 {
                                    KeyKind::Erase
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
                    Ok(Event::PropertyNotify(ev)) if ev.atom == net_active_window => {
                        let _ = keys.try_send(Key {
                            at: Instant::now(),
                            kind: KeyKind::Focus,
                        });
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
        .spawn(move || {
            let mut latch = Latch::default();
            let mut queued = None;
            loop {
                let event = match queued.take() {
                    Some(event) => Ok(event),
                    None => conn.wait_for_event(),
                };
                match event {
                    Ok(Event::KeyPress(ev)) if Some(ev.detail) == hotkey => {
                        if latch.press() {
                            let _ = shared.tx.send(Msg::Toggle);
                        }
                    }
                    Ok(Event::KeyRelease(ev)) if Some(ev.detail) == hotkey => {
                        // 自动连发是“同一时间戳的松开 + 按下”；往返一次保证按下事件已读到。
                        let _ = conn.get_input_focus().map(|c| c.reply());
                        queued = conn.poll_for_event().ok().flatten();
                        let repeat = matches!(&queued, Some(Event::KeyPress(next))
                            if next.detail == ev.detail && next.time == ev.time);
                        if !repeat {
                            latch.release();
                        }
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
            }
        })?;
    Ok(())
}

/// 长按只翻转一次：松开之前忽略后续按下。
#[derive(Default)]
struct Latch(bool);

impl Latch {
    fn press(&mut self) -> bool {
        !std::mem::replace(&mut self.0, true)
    }

    fn release(&mut self) {
        self.0 = false;
    }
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
    /// 缺少 XComposite 时直接读屏幕内容。
    composite: bool,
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
        let composite = conn
            .composite_query_version(0, 4)
            .is_ok_and(|cookie| cookie.reply().is_ok());
        Ok(Self {
            redirected: std::cell::Cell::new(x11rb::NONE),
            net_wm_pid,
            conn,
            root,
            net_active_window,
            net_wm_state,
            net_wm_state_fullscreen,
            composite,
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
        Some(RawBgraImage {
            width: w,
            height: h,
            data: to_bgrx(reply.depth, reply.data, w, h)?,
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
        if self.composite && self.redirected.get() != window.id {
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
        Some(RawBgraImage {
            width: w,
            height: h,
            data: to_bgrx(reply.depth, reply.data, w, h)?,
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
    fn rgb565_round_trips_with_scanline_padding() {
        // 3 像素宽：每行 6 字节数据 + 2 字节填充。
        let bgra = [
            0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255, //
            255, 255, 255, 255, 0, 0, 0, 255, 0x84, 0x82, 0x84, 255,
        ];
        let mut packed = Vec::new();
        to_rgb565(&mut packed, &bgra, 3);
        assert_eq!(packed.len(), 16);
        assert_eq!(&packed[..2], &[0x00, 0xf8]);
        let back = to_bgrx(16, packed, 3, 2).unwrap();
        for (a, b) in back.chunks_exact(4).zip(bgra.chunks_exact(4)) {
            assert_eq!(&a[..3], &b[..3]);
        }
        assert!(to_bgrx(16, vec![0; 6], 3, 1).is_none());
        assert!(to_bgrx(24, vec![0; 3], 1, 1).is_none());
    }

    #[test]
    fn hotkey_latch_toggles_once_per_physical_press() {
        let mut latch = Latch::default();
        assert!(latch.press());
        assert!(!latch.press() && !latch.press());
        latch.release();
        assert!(latch.press());
    }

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
