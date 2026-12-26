//! 通过 AT-SPI2 监听“可编辑控件插入了哪些字符、它们画在屏幕哪里”。
//!
//! 读取线程只做过滤和搬运；定位线程按“事件到达时刻”安排截图，
//! 因此连续快速输入时等待时间不会累积。

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use zbus::blocking::{connection, Connection, MessageIterator, Proxy};
use zbus::message::Type;
use zbus::zvariant::{self, DynamicType, OwnedObjectPath, OwnedValue, Value};
use zbus::MatchRule;

use super::visual_fallback::{is_editor_app, Claims};
use super::{geometry, stats, x11, BoxError, Msg, Shared};
use crate::capture::{extract_cell_from_buffer, ScreenRect};
use crate::config::Config;
use crate::events::SpawnGlyphEvent;

const IF_ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const IF_COMPONENT: &str = "org.a11y.atspi.Component";
const IF_TEXT: &str = "org.a11y.atspi.Text";
const IF_EVENT: &str = "org.a11y.atspi.Event.Object";
const ROLE_PASSWORD_TEXT: u32 = 40;
const ROLE_TERMINAL: u32 = 60;
const ROLE_APPLICATION: u32 = 75;
const STATE_FOCUSED: u32 = 12;
const STATE_EDITABLE: u32 = 7;
const COORD_SCREEN: u32 = 0;
const COORD_WINDOW: u32 = 1;
/// 按键与文字落盘之间允许的最大间隔（覆盖输入法候选上屏的处理时间）。
const KEY_GATE: Duration = Duration::from_millis(700);
/// 首次截图前给目标程序的绘制时间：行尾追加 / 行中插入（旧字仍在原位，需多等一帧）。
const PAINT_APPEND: Duration = Duration::from_millis(18);
const PAINT_INSERT: Duration = Duration::from_millis(35);
const PAINT_RETRY: Duration = Duration::from_millis(8);
const PAINT_DEADLINE: Duration = Duration::from_millis(100);
/// 排队超过这个时间的事件已经没有动画意义。
const STALE: Duration = Duration::from_millis(250);
/// 目标程序卡死时，单次 D-Bus 调用最多等多久。
const CALL_TIMEOUT: Duration = Duration::from_millis(300);
const QUEUE: usize = 32;
const APP_CACHE: usize = 32;
const PAD: i32 = 3;

fn a11y_connection(enable: bool) -> zbus::Result<Connection> {
    let session = Connection::session()?;
    let bus = Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus")?;
    let address: String = bus.call("GetAddress", &())?;
    if enable {
        // 通知 Chromium / Qt / GTK 等程序开启无障碍支持。
        let status = Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Status")?;
        let _ = status.set_property("IsEnabled", true);
    }
    connection::Builder::address(address.as_str())?
        .method_timeout(CALL_TIMEOUT)
        .build()
}

pub(super) fn probe() -> Result<String, String> {
    a11y_connection(false)
        .map(|_| "无障碍总线可用".to_string())
        .map_err(|e| format!("无法连接无障碍总线（请安装 at-spi2-core 并在桌面会话内运行）: {e}"))
}

struct TextInsert {
    pid: Option<u32>,
    sender: String,
    path: OwnedObjectPath,
    offset: i32,
    text: String,
    received: Instant,
    generation: u64,
}

fn sender_pid(conn: &Connection, sender: &str) -> Option<u32> {
    conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetConnectionUnixProcessID",
        &(sender,),
    )
    .ok()?
    .body()
    .deserialize()
    .ok()
}

/// 事件是否来自当前拥有键盘焦点的控件。查不到状态时按是处理。
fn widget_is_focused(conn: &Connection, sender: &str, path: &str) -> bool {
    let states: Option<Vec<u32>> = conn
        .call_method(Some(sender), path, Some(IF_ACCESSIBLE), "GetState", &())
        .ok()
        .and_then(|m| m.body().deserialize().ok());
    states.is_none_or(|bits| bits.first().is_some_and(|b| b & (1 << STATE_FOCUSED) != 0))
}

/// 焦点事件：记录该进程当前焦点是否是密码框，视觉兜底据此让位。
fn watch_focus(conn: Connection, claims: Claims) -> Result<(), BoxError> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(IF_EVENT)?
        .member("StateChanged")?
        .arg(0, "focused")?
        .build();
    let signals = MessageIterator::for_match_rule(rule, &conn, Some(256))?;
    let screen = x11::Screen::new()?;
    std::thread::Builder::new()
        .name("atspi-focus".into())
        .spawn(move || {
            for message in signals {
                let Ok(message) = message else { break };
                let header = message.header();
                let (Some(sender), Some(path)) = (header.sender(), header.path()) else {
                    continue;
                };
                let body = message.body();
                let Ok(fields) = body.deserialize::<zvariant::Structure<'_>>() else {
                    continue;
                };
                let [_, Value::I32(1), ..] = fields.fields() else {
                    continue;
                };
                let role: Option<u32> = conn
                    .call_method(
                        Some(sender.as_str()),
                        path.as_str(),
                        Some(IF_ACCESSIBLE),
                        "GetRole",
                        &(),
                    )
                    .ok()
                    .and_then(|m| m.body().deserialize().ok());
                let Some(role) = role else { continue };
                let secure = role == ROLE_PASSWORD_TEXT;
                if let Some(window) = screen.focused_window() {
                    claims.set_secure_window(window.id, secure);
                }
                if let Some(pid) = sender_pid(&conn, sender.as_str()) {
                    claims.set_secure(pid, secure);
                }
            }
        })?;
    Ok(())
}

/// 在后台连接无障碍总线，不阻塞启动；总线晚就绪或重启时自动重连。
pub(super) fn spawn(shared: Shared, claims: Claims) -> Result<(), BoxError> {
    std::thread::Builder::new()
        .name("atspi-supervisor".into())
        .spawn(move || {
            let mut failures = 0u32;
            loop {
                let session = a11y_connection(true)
                    .map_err(BoxError::from)
                    .and_then(|conn| listen(conn, shared.clone(), claims.clone()));
                match session {
                    Ok(()) => {
                        super::warn(format_args!("无障碍总线连接已断开，稍后重连"));
                        failures = 0;
                    }
                    Err(err) if failures == 0 => super::warn(format_args!(
                        "无法连接无障碍总线（请安装 at-spi2-core），暂用画面差分定位: {err}"
                    )),
                    Err(_) => {}
                }
                failures = failures.saturating_add(1);
                // 开机自启时总线可能稍晚就绪：先快后慢。
                std::thread::sleep(Duration::from_millis(if failures <= 10 {
                    500
                } else {
                    10_000
                }));
            }
        })?;
    Ok(())
}

/// 处理一次无障碍总线会话，直到连接断开。
fn listen(conn: Connection, shared: Shared, claims: Claims) -> Result<(), BoxError> {
    let screen = x11::Screen::new()?;
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(IF_EVENT)?
        .member("TextChanged")?
        .build();
    let signals = MessageIterator::for_match_rule(rule, &conn, Some(1024))?;
    let registry = Proxy::new(
        &conn,
        "org.a11y.atspi.Registry",
        "/org/a11y/atspi/registry",
        "org.a11y.atspi.Registry",
    )?;
    registry.call::<_, _, ()>("RegisterEvent", &("object:text-changed",))?;
    registry.call::<_, _, ()>("RegisterEvent", &("object:state-changed:focused",))?;
    watch_focus(conn.clone(), claims.clone())?;

    let (tx, rx) = crossbeam_channel::bounded::<TextInsert>(QUEUE);
    let reader = shared.clone();
    let reader_claims = claims.clone();
    let reader_conn = conn.clone();

    std::thread::Builder::new()
        .name("atspi-locate".into())
        .spawn(move || {
            let mut locator = Locator {
                conn,
                screen,
                shared,
                claims,
                apps: HashMap::new(),
            };
            for insert in rx {
                if let Err(reason) = locator.handle(&insert) {
                    locator.shared.log(format_args!("skip: {reason}"));
                }
            }
        })?;

    {
        let mut pids: HashMap<String, Option<u32>> = HashMap::new();
        for message in signals {
            let Ok(message) = message else { break };
            let header = message.header();
            let (Some(sender), Some(path)) = (header.sender(), header.path()) else {
                continue;
            };
            let body = message.body();
            // 标准签名为 siiva{sv}；部分实现末尾是 (so)，按动态结构解析两者。
            let Ok(fields) = body.deserialize::<zvariant::Structure<'_>>() else {
                continue;
            };
            let [Value::Str(kind), Value::I32(offset), Value::I32(_), value, ..] = fields.fields()
            else {
                continue;
            };
            if pids.len() >= APP_CACHE && !pids.contains_key(sender.as_str()) {
                pids.clear();
            }
            let pid = *pids
                .entry(sender.to_string())
                .or_insert_with(|| sender_pid(&reader_conn, sender.as_str()));
            // 程序输出（非按键触发）不认领，避免后台刷新屏蔽视觉兜底。
            // 只有焦点控件的文字才算“由无障碍处理”：状态栏、计数标签等随按键刷新
            // 不能屏蔽画面差分。
            let focused = reader.key_within(KEY_GATE)
                && widget_is_focused(&reader_conn, sender.as_str(), path.as_str());
            if let Some(pid) = pid.filter(|_| focused) {
                reader_claims.event(pid, Instant::now());
            }
            if kind.as_str().starts_with("delete") {
                // 只有焦点控件里的删除才是用户退格：输入法候选窗（ibus-ui 的 label 等）
                // 在组词和上屏时也会发 delete，不能因此取消刚上屏文字的动画。
                if focused {
                    // 代次递增：删除之前排队、尚未定位完的插入一律作废。
                    reader.generation.fetch_add(1, Ordering::SeqCst);
                    let _ = reader.tx.send(Msg::CancelAll);
                }
                continue;
            }
            if !kind.as_str().starts_with("insert") {
                continue;
            }
            let text = match value {
                Value::Str(s) => s.as_str(),
                Value::Value(inner) => match inner.as_ref() {
                    Value::Str(s) => s.as_str(),
                    _ => continue,
                },
                _ => continue,
            };
            // 在事件到达时就判定按键门控，排队时间不计入。
            if !reader.key_within(KEY_GATE) {
                reader.log(format_args!("skip: no recent physical key"));
                continue;
            }
            if reader.last_key_was_shortcut() {
                reader.log(format_args!(
                    "skip: inserted by a Ctrl shortcut (paste/undo)"
                ));
                continue;
            }
            let count = text
                .trim_end_matches('\n')
                .chars()
                .take(geometry::MAX_INSERT_CHARS + 1)
                .count();
            if count == 0 || count > geometry::MAX_INSERT_CHARS || *offset < 0 {
                reader.log(format_args!("skip: bulk insert ignored"));
                continue;
            }
            reader.log(format_args!("rx "));
            stats::bump(&reader.stats.received);
            let insert = TextInsert {
                pid,
                sender: sender.to_string(),
                path: path.to_owned().into(),
                offset: *offset,
                text: text.to_owned(),
                received: Instant::now(),
                generation: reader.generation.load(Ordering::SeqCst),
            };
            if tx.try_send(insert).is_err() {
                reader.log(format_args!("skip: queue full"));
            }
        }
    }
    Ok(())
}

struct AppInfo {
    /// 小写的应用名 / 进程名 / 可执行文件名。
    names: Vec<String>,
    scale: Option<i32>,
}

struct Locator {
    conn: Connection,
    screen: x11::Screen,
    shared: Shared,
    claims: Claims,
    apps: HashMap<String, AppInfo>,
}

impl Locator {
    fn call<B, R>(
        &self,
        dest: &str,
        path: &str,
        iface: &str,
        method: &str,
        body: &B,
    ) -> Result<R, String>
    where
        B: serde::ser::Serialize + DynamicType,
        R: DeserializeOwned + zvariant::Type,
    {
        self.conn
            .call_method(Some(dest), path, Some(iface), method, body)
            .and_then(|m| m.body().deserialize::<R>())
            .map_err(|e| format!("{method}: {e}"))
    }

    fn property(
        &self,
        dest: &str,
        path: &str,
        iface: &str,
        name: &str,
    ) -> Result<OwnedValue, String> {
        self.call(
            dest,
            path,
            "org.freedesktop.DBus.Properties",
            "Get",
            &(iface, name),
        )
    }

    fn app(&mut self, sender: &str, path: &str) -> &AppInfo {
        if !self.apps.contains_key(sender) {
            if self.apps.len() >= APP_CACHE {
                self.apps.clear();
            }
            let names = self.app_names(sender, path);
            // Gecko（Firefox / Thunderbird）在 HiDPI 下上报的已是物理像素，不能再乘倍数。
            let scale = self.is_gecko(sender, path).then_some(1);
            self.apps
                .insert(sender.to_owned(), AppInfo { names, scale });
        }
        &self.apps[sender]
    }

    fn is_gecko(&self, sender: &str, path: &str) -> bool {
        let app: Result<(String, OwnedObjectPath), _> =
            self.call(sender, path, IF_ACCESSIBLE, "GetApplication", &());
        app.ok()
            .and_then(|(dest, app_path)| {
                self.property(
                    &dest,
                    app_path.as_str(),
                    "org.a11y.atspi.Application",
                    "ToolkitName",
                )
                .ok()
            })
            .and_then(|name| String::try_from(name).ok())
            .is_some_and(|name| name.eq_ignore_ascii_case("gecko"))
    }

    fn app_names(&self, sender: &str, path: &str) -> Vec<String> {
        let mut names = Vec::new();
        let app: Result<(String, OwnedObjectPath), _> =
            self.call(sender, path, IF_ACCESSIBLE, "GetApplication", &());
        if let Ok((dest, app_path)) = app {
            if let Ok(name) = self.property(&dest, app_path.as_str(), IF_ACCESSIBLE, "Name") {
                names.extend(String::try_from(name).ok());
            }
        }
        let pid: Result<u32, _> = self.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetConnectionUnixProcessID",
            &(sender,),
        );
        if let Ok(pid) = pid {
            names.extend(std::fs::read_to_string(format!("/proc/{pid}/comm")).ok());
            if let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) {
                names.extend(exe.file_name().map(|n| n.to_string_lossy().into_owned()));
            }
        }
        for n in &mut names {
            *n = n.trim().to_lowercase();
        }
        names.retain(|n| !n.is_empty());
        names.dedup();
        names
    }

    /// 顶层窗口（父节点是 application 的那一层）的无障碍尺寸，与 X11 尺寸比较得出缩放倍数。
    fn measure_scale(&self, sender: &str, path: &str) -> Option<i32> {
        let mut current = path.to_owned();
        for _ in 0..32 {
            let parent = Value::from(
                self.property(sender, &current, IF_ACCESSIBLE, "Parent")
                    .ok()?,
            );
            let Value::Structure(s) = parent else {
                return None;
            };
            let [Value::Str(dest), Value::ObjectPath(next)] = s.fields() else {
                return None;
            };
            let role: u32 = self
                .call(dest.as_str(), next.as_str(), IF_ACCESSIBLE, "GetRole", &())
                .ok()?;
            if role == ROLE_APPLICATION {
                let (extents,): ((i32, i32, i32, i32),) = self
                    .call(
                        sender,
                        &current,
                        IF_COMPONENT,
                        "GetExtents",
                        &(COORD_SCREEN,),
                    )
                    .ok()?;
                let (_, _, w, h) = self.screen.active_window_rect()?;
                return Some(geometry::integer_scale((w, h), (extents.2, extents.3)));
            }
            current = next.as_str().to_owned();
        }
        None
    }

    fn handle(&mut self, insert: &TextInsert) -> Result<(), String> {
        self.shared.reload_if_changed();
        let cfg = self.shared.config();
        if !self.shared.enabled.load(Ordering::Relaxed) {
            return Err("disabled".into());
        }
        if insert.received.elapsed() > STALE {
            return Err("stale event".into());
        }
        let chars = geometry::visible_chars(insert.offset, &insert.text);
        if chars.is_empty() {
            return Err("nothing visible to animate".into());
        }
        let (dest, path) = (insert.sender.as_str(), insert.path.as_str());
        let role: u32 = self.call(dest, path, IF_ACCESSIBLE, "GetRole", &())?;
        // 终端里按回车执行命令，随后出现的输出虽然紧跟按键，但不是键入的字。
        if role == ROLE_TERMINAL && self.shared.last_key_was_return() {
            return Err("terminal output after Return".into());
        }
        // 先确认焦点：旁侧只读区域的刷新不能改写焦点控件的密码状态。
        // 密码框必须在任何 Text 接口调用之前返回。
        let states: Vec<u32> = self.call(dest, path, IF_ACCESSIBLE, "GetState", &())?;
        let bits = states.first().copied().unwrap_or(0);
        if bits & (1 << STATE_FOCUSED) == 0 {
            return Err(format!("widget not focused (role {role})"));
        }
        let secure = is_secure(role, &insert.text);
        if let Some(pid) = insert.pid {
            self.claims.set_secure(pid, secure);
        }
        let names = self.app(dest, path).names.clone();
        let target = names.last().map(String::as_str);
        let stats = self.shared.stats.clone();
        if secure {
            stats::bump(&stats.blocked_password);
            stats.note(target, "密码框隐私保护跳过");
            return Err("password field".into());
        }
        if self.claims.already_drawn(insert.pid, insert.received) {
            return Err("already animated visually".into());
        }
        if let Some(app) = blacklisted(&cfg, &names) {
            stats::bump(&stats.blocked_blacklist);
            stats.note(target, "前台软件位于黑名单");
            return Err(format!("blacklisted app {app}"));
        }
        // 全屏的编辑器 / 终端 / 文档窗口不是游戏。
        let writing =
            bits & (1 << STATE_EDITABLE) != 0 || role == ROLE_TERMINAL || is_editor_app(&names);
        if cfg.auto_disable_fullscreen && !writing && self.screen.active_window_is_fullscreen() {
            stats::bump(&stats.blocked_fullscreen);
            stats.note(target, "被全屏自动静默拦截");
            return Err("fullscreen window".into());
        }
        // 键入的文字末尾紧挨光标；离光标很远的插入是程序输出（终端回显、聊天消息等）。
        let count = insert.text.chars().count() as i32;
        // VTE 在空屏上的首个字符会连同补齐整屏的换行一起上报，计算光标位置时去掉。
        let typed = insert.text.trim_end_matches('\n').chars().count() as i32;
        let end = insert.offset.saturating_add(typed);
        if let Ok(caret) = self
            .property(dest, path, IF_TEXT, "CaretOffset")
            .and_then(|v| i32::try_from(v).map_err(|e| e.to_string()))
        {
            if caret >= 0 && !(end..=end.saturating_add(8)).contains(&caret) {
                return Err("insert is not at the caret".into());
            }
        }
        let total = self
            .property(dest, path, IF_TEXT, "CharacterCount")
            .ok()
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(end);

        let scale = match self.apps.get(dest).and_then(|a| a.scale) {
            Some(s) => s,
            None => {
                let measured = self.measure_scale(dest, path);
                if let Some(app) = self.apps.get_mut(dest) {
                    app.scale = measured;
                }
                measured.unwrap_or(1)
            }
        };

        let first_try = if total > end {
            PAINT_INSERT
        } else {
            PAINT_APPEND
        };
        std::thread::sleep(first_try.saturating_sub(insert.received.elapsed()));

        let screen_size = self.screen.size().ok_or("screen size unavailable")?;
        let mut events = Vec::with_capacity(chars.len());
        let mut pending = chars;
        loop {
            let mut missed = Vec::new();
            for &(offset, ch) in &pending {
                let located = self.locate(insert, &cfg, offset, scale, screen_size);
                if let (Err(err), Some(pid)) = (&located, insert.pid) {
                    // GTK4：GetCharacterExtents 返回 NotSupported。
                    if err.starts_with("GetCharacterExtents") {
                        self.claims.need_visual(pid, Instant::now());
                    }
                }
                if located.is_err() {
                    stats::bump(&stats.no_caret);
                    stats.note(target, "目标软件未提供标准光标坐标");
                }
                match located? {
                    Some(event) => events.push(event),
                    None => missed.push((offset, ch)),
                }
            }
            if missed.is_empty() || insert.received.elapsed() >= PAINT_DEADLINE {
                break;
            }
            pending = missed;
            std::thread::sleep(PAINT_RETRY);
        }
        if events.is_empty() {
            stats::bump(&stats.no_caret);
            stats.note(target, "目标软件未提供标准光标坐标");
            // 有些控件返回空矩形而不是报错，同样交给视觉兜底。
            if let Some(pid) = insert.pid {
                self.claims.need_visual(pid, Instant::now());
            }
            return Err("nothing visible to animate".into());
        }
        if let Some(pid) = insert.pid {
            self.claims.has_geometry(pid);
        }
        self.claims.drawn(insert.received);
        events.sort_by_key(|e| (e.screen_rect.top, e.screen_rect.left));
        stats::bump(&stats.caret_atspi);
        stats.note(target, "已成功触发打字动效（AT-SPI）");
        self.shared.log(format_args!(
            "spawn role={role} inserted={count} scale={scale} masked={} glyphs={} first_rect=({},{})",
            events.iter().filter(|e| e.use_bg_mask).count(),
            events.len(),
            events[0].screen_rect.left,
            events[0].screen_rect.top
        ));
        let _ = self.shared.tx.send(Msg::Spawn {
            events,
            // 中文上屏（哪怕只有一个字）要清掉同一行还在飘的拼音。
            is_ime_commit: typed > 1 || insert.text.chars().any(is_cjk),
            generation: insert.generation,
        });
        Ok(())
    }

    /// 定位并截取一个字符；`Ok(None)` 表示还没画出来或不可见。
    fn locate(
        &self,
        insert: &TextInsert,
        cfg: &Config,
        offset: i32,
        scale: i32,
        screen_size: (i32, i32),
    ) -> Result<Option<SpawnGlyphEvent>, String> {
        let coord = if scale > 1 {
            COORD_WINDOW
        } else {
            COORD_SCREEN
        };
        let (x, y, w, h): (i32, i32, i32, i32) = self.call(
            &insert.sender,
            insert.path.as_str(),
            IF_TEXT,
            "GetCharacterExtents",
            &(offset, coord),
        )?;
        let Some(mut rect) = geometry::char_rect(x, y, w, h) else {
            return Ok(None);
        };
        if scale > 1 {
            let Some((ox, oy, _, _)) = self.screen.active_window_rect() else {
                return Ok(None);
            };
            // 顶层窗口报逻辑尺寸不代表字符坐标也是逻辑坐标（Chrome 2x 报物理像素）。
            let physical = self
                .call::<_, (i32, i32, i32, i32)>(
                    &insert.sender,
                    insert.path.as_str(),
                    IF_TEXT,
                    "GetCharacterExtents",
                    &(offset, COORD_SCREEN),
                )
                .ok()
                .and_then(|(sx, sy, sw, sh)| {
                    let decision = geometry::coords_are_physical(scale, (ox, oy), (sx, sy), (x, y));
                    Some((decision, geometry::char_rect(sx, sy, sw, sh)?))
                });
            rect = match physical {
                // 已是物理屏幕坐标：直接使用。
                Some((Some(true), screen_rect)) => screen_rect,
                // GTK3 HiDPI：窗口内逻辑坐标 × 倍数 + X11 客户区原点。
                _ => ScreenRect {
                    left: ox.saturating_add(rect.left.saturating_mul(scale)),
                    top: oy.saturating_add(rect.top.saturating_mul(scale)),
                    right: ox.saturating_add(rect.right.saturating_mul(scale)),
                    bottom: oy.saturating_add(rect.bottom.saturating_mul(scale)),
                },
            };
        }
        let Some((grab, inner)) = geometry::clip_grab(rect, PAD, screen_size.0, screen_size.1)
        else {
            return Ok(None);
        };
        let Some(img) = self.screen.capture(grab) else {
            return Ok(None);
        };
        let Some(cell) = extract_cell_from_buffer(&img, grab, inner, cfg.enable_bg_mask) else {
            return Ok(None);
        };
        // 共用算法按“外缘 3px”判断能否遮罩；GTK 的紧凑排版里外缘常含光标或相邻字符，
        // 会误判为复杂背景。这里改看字符格内部背景是否占多数。
        let use_bg_mask =
            cfg.enable_bg_mask && geometry::background_dominates(&img, inner, cell.bg_color);
        let local = ScreenRect {
            left: cell.screen_rect.left - grab.left,
            top: cell.screen_rect.top - grab.top,
            right: cell.screen_rect.right - grab.left,
            bottom: cell.screen_rect.bottom - grab.top,
        };
        let glyph = if use_bg_mask {
            geometry::unmix_glyph(&img, local, cell.bg_color)
                .map(Arc::new)
                .or(cell.glyph)
        } else {
            cell.glyph
        };
        let fg = cell.fg_color;
        Ok(Some(SpawnGlyphEvent {
            screen_rect: cell.screen_rect,
            dpi_scale: scale as f32,
            bg_color: cell.bg_color,
            use_bg_mask,
            captured_glyph: glyph,
            fallback_char: None,
            fallback_fg_color: (
                f32::from(fg.0) / 255.0,
                f32::from(fg.1) / 255.0,
                f32::from(fg.2) / 255.0,
            ),
            delay_ms: 0,
        }))
    }
}

fn is_cjk(c: char) -> bool {
    matches!(c, '\u{3000}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{ff00}'..='\u{ffef}' | '\u{20000}'..='\u{3ffff}')
}

/// 密码角色或回显全是掩码符号。
fn is_secure(role: u32, text: &str) -> bool {
    role == ROLE_PASSWORD_TEXT || geometry::looks_masked(text)
}

/// 黑名单条目可写 `keepassxc` 或 Windows 风格的 `keepassxc.exe`，不区分大小写。
pub(super) fn blacklisted<'a>(cfg: &Config, names: &'a [String]) -> Option<&'a str> {
    names
        .iter()
        .find(|n| cfg.is_process_blacklisted(n) || cfg.is_process_blacklisted(&format!("{n}.exe")))
        .map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_fields_are_secure_and_text_content_is_never_requested() {
        assert!(is_secure(ROLE_PASSWORD_TEXT, "a"));
        assert!(is_secure(0, "●●"));
        assert!(!is_secure(0, "a"));
        // 整个后端从不调用 Text.GetText，密码框在任何 Text 调用之前返回。
        let source = include_str!("atspi.rs");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        let call = ["\"Get", "Text\""].concat();
        assert!(!code.contains(&call));
        let handle = &code[code.find("fn handle(").unwrap()..];
        assert!(
            handle.find("return Err(\"password field\"").unwrap() < handle.find("IF_TEXT").unwrap()
        );
    }

    #[test]
    fn blacklist_matches_any_identity_with_or_without_exe_suffix() {
        let cfg = Config {
            blacklist_processes: vec![
                "Mousepad".into(),
                " keepassxc.exe ".into(),
                "google chrome".into(),
            ],
            ..Config::default()
        };
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(blacklisted(&cfg, &names(&["mousepad"])), Some("mousepad"));
        assert_eq!(
            blacklisted(&cfg, &names(&["x", "keepassxc"])),
            Some("keepassxc")
        );
        assert_eq!(
            blacklisted(&cfg, &names(&["google chrome", "chrome"])),
            Some("google chrome")
        );
        assert_eq!(
            blacklisted(&cfg, &names(&["xfce4-terminal", "mousepad2"])),
            None
        );
        assert_eq!(blacklisted(&cfg, &[]), None);
    }
}
