//! 无无障碍接口的程序（xterm、Tk、画布、未开无障碍的浏览器、GTK4 等）的视觉兜底。
//!
//! 仅由真实的打字按键触发；对焦点窗口做“按键前 / 后”差分（见 `visual_diff`）。
//! 窗口被 Composite 自动重定向，因此读到的是程序自己的像素，不含本程序浮层和遮挡窗口。
//! AT-SPI 能处理的程序由 [`Claims`] 让位，绝不重复动画。

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError};

use super::visual_diff::{find_typed, Cursor, Found, Outcome, Request};
use super::x11::{self, Window};
use super::{geometry, stats, BoxError, Msg, Shared};
use crate::capture::{RawBgraImage, ScreenRect};
use crate::events::SpawnGlyphEvent;

/// 打字相关按键；不含任何键值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    Char,
    /// 空格 / 数字：也可能是输入法上屏。
    Commit,
    /// BackSpace：退回到上一个字出现之前的画面。
    Erase,
    /// 回车、方向键、组合键等：丢弃基线。
    Edit,
    /// 焦点窗口变化（不是按键）。
    Focus,
}

#[derive(Debug, Clone, Copy)]
pub struct Key {
    pub at: Instant,
    pub kind: KeyKind,
}

/// 等待绘制的重试时间点（相对最后一次按键）。
const TICKS_MS: [u64; 6] = [14, 28, 45, 70, 105, 160];
/// 输出前至少等这么久，让 AT-SPI 事件有机会认领。
const CLAIM_WAIT: Duration = Duration::from_millis(75);
/// 从未上报过文字的程序（xterm、Tk 等）只短暂等待，避免原字停留太久再“跳起”；
/// 万一 AT-SPI 晚到，它会因 [`Claims::already_drawn`] 让位。
const FIRST_WAIT: Duration = Duration::from_millis(35);
/// 事件距按键这么近即认为由 AT-SPI 处理。
const CLAIM_SLACK: Duration = Duration::from_millis(120);
/// 按键时间戳与无障碍事件时间戳来自不同线程，允许的乱序。
const EVENT_SKEW: Duration = Duration::from_millis(8);
/// 最近发过事件的程序直接跳过，省掉截图。
const STICKY: Duration = Duration::from_secs(2);
const COMPOSING: Duration = Duration::from_secs(5);
const VISUAL_ONLY_TTL: Duration = Duration::from_secs(120);
/// 基线超过这个年龄就重新截取。
const BASELINE_TTL: Duration = Duration::from_millis(1500);
/// 焦点变化 / 编辑键之后多久重截基线；打字停顿之后多久。
const SETTLE_FOCUS: Duration = Duration::from_millis(250);
const SETTLE_IDLE: Duration = Duration::from_millis(450);
const MAX_PIXELS: i64 = 2600 * 1700;
/// 已知光标位置后只截取它所在的横带。
const BAND: i32 = 96;
const PID_CACHE: usize = 64;

#[derive(Default, Clone, Copy)]
struct AppClaim {
    last_event: Option<Instant>,
    visual_only: Option<Instant>,
    emitted: Option<Instant>,
    secure: bool,
    /// 这个进程曾经通过无障碍上报过键入文字。
    speaks: bool,
    /// 最近一次画出预编辑文字：组词超过 [`STICKY`] 时仍只找预编辑。
    preedit: Option<Instant>,
}

#[derive(Default)]
struct Board {
    apps: HashMap<u32, AppClaim>,
    /// AT-SPI 最近一次真正画出焦点控件里的字（不区分进程：沙箱应用的
    /// D-Bus 进程号与窗口 `_NET_WM_PID` 不一致）。
    drawn: Option<Instant>,
    /// 视觉兜底最近一次出动画。
    visual: Option<Instant>,
    /// 焦点事件发现密码框时的 X 焦点窗口。
    secure_window: Option<u32>,
}

/// AT-SPI 线程与视觉兜底之间的协调。
#[derive(Clone, Default)]
pub struct Claims(Arc<Mutex<Board>>);

impl Claims {
    fn board<R>(&self, f: impl FnOnce(&mut Board) -> R) -> R {
        f(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn with<R>(&self, pid: u32, f: impl FnOnce(&mut AppClaim) -> R) -> R {
        self.board(|b| {
            if b.apps.len() >= PID_CACHE && !b.apps.contains_key(&pid) {
                b.apps.clear();
            }
            f(b.apps.entry(pid).or_default())
        })
    }

    /// AT-SPI 已经为焦点控件画出了字。
    pub fn composing(&self, pid: u32, now: Instant) -> bool {
        self.with(pid, |c| {
            c.visual_only.is_none()
                && c.speaks
                && c.preedit
                    .is_some_and(|t| now.saturating_duration_since(t) < COMPOSING)
        })
    }

    pub fn saw_preedit(&self, pid: u32, at: Instant) {
        self.with(pid, |c| c.preedit = Some(at));
    }

    pub fn drawn(&self, at: Instant) {
        self.board(|b| b.drawn = Some(at));
    }

    /// 这批按键（首键 `first`）是否已经由 AT-SPI 处理。
    pub fn handled_since(&self, pid: Option<u32>, first: Instant) -> bool {
        let after = |t: Option<Instant>| t.is_some_and(|t| t + EVENT_SKEW >= first);
        let drawn = self.board(|b| after(b.drawn));
        drawn || pid.is_some_and(|p| self.with(p, |c| after(c.last_event)))
    }

    pub fn set_secure_window(&self, window: u32, secure: bool) {
        self.board(|b| {
            if secure {
                b.secure_window = Some(window);
            } else if b.secure_window == Some(window) {
                b.secure_window = None;
            }
        });
    }

    pub fn is_secure(&self, pid: Option<u32>, window: u32) -> bool {
        self.board(|b| b.secure_window == Some(window))
            || pid.is_some_and(|p| self.with(p, |c| c.secure))
    }

    /// 收到该进程的文字变化事件。
    pub fn event(&self, pid: u32, at: Instant) {
        self.with(pid, |c| {
            c.last_event = Some(at);
            c.speaks = true;
        });
    }

    /// 无障碍能为它定位提交的文字（不含 GTK4 这类只报事件不给坐标的程序）。
    pub fn speaks(&self, pid: u32) -> bool {
        self.with(pid, |c| c.speaks && c.visual_only.is_none())
    }

    /// 无障碍接口给不出字符坐标（GTK4 等）：改由视觉兜底处理。
    pub fn need_visual(&self, pid: u32, at: Instant) {
        self.with(pid, |c| c.visual_only = Some(at));
    }

    pub fn has_geometry(&self, pid: u32) {
        self.with(pid, |c| c.visual_only = None);
    }

    pub fn set_secure(&self, pid: u32, secure: bool) {
        self.with(pid, |c| c.secure = secure);
    }

    /// 视觉兜底是否应让位。
    pub fn blocks(&self, pid: u32, first_key: Instant, now: Instant) -> bool {
        self.with(pid, |c| {
            if c.secure {
                return true;
            }
            if c.visual_only
                .is_some_and(|t| now.saturating_duration_since(t) < VISUAL_ONLY_TTL)
            {
                return false;
            }
            c.last_event.is_some_and(|t| {
                t + CLAIM_SLACK >= first_key || now.saturating_duration_since(t) < STICKY
            })
        })
    }

    pub fn emitted(&self, pid: Option<u32>, at: Instant) {
        self.board(|b| b.visual = Some(at));
        if let Some(pid) = pid {
            self.with(pid, |c| c.emitted = Some(at));
        }
    }

    /// 迟到的 AT-SPI 事件：兜底刚为它画过则不再重复。
    pub fn already_drawn(&self, pid: Option<u32>, received: Instant) -> bool {
        let near = |t: Option<Instant>| t.is_some_and(|t| t + CLAIM_SLACK >= received);
        match pid {
            Some(pid) if self.with(pid, |c| c.visual_only.is_some()) => false,
            Some(pid) if self.with(pid, |c| near(c.emitted)) => true,
            // 窗口进程号与无障碍进程号不一致时只能按时间判断。
            _ => self.board(|b| near(b.visual)),
        }
    }
}

struct Baseline {
    window: Window,
    area: ScreenRect,
    image: RawBgraImage,
    at: Instant,
}

struct Pending {
    /// 记录按键开始时的代次，绘制时不能借用退格后的新代次。
    generation: u64,
    first: Instant,
    last: Instant,
    keys: usize,
    commit: bool,
    tick: usize,
    /// AT-SPI 程序：只找它不会上报的内联预编辑文字。
    preedit_only: bool,
}

fn still_current(window: Window, generation: u64, focus: Option<Window>, current: u64) -> bool {
    generation == current && focus == Some(window)
}

struct Engine {
    shared: Shared,
    claims: Claims,
    screen: x11::Screen,
    baseline: Option<Baseline>,
    /// 当前窗口里识别到的光标（屏幕坐标）。
    caret: Option<(u32, Cursor)>,
    pending: Option<Pending>,
    /// 上一个单键字符出现之前的画面，供“退格后立刻重打”使用。
    undo: Option<Baseline>,
    /// 停顿时截好的画面：程序比本进程先画出新字时，现截的基线里已经有它。
    stale: Option<Baseline>,
    /// 计划中的一次性基线刷新（空闲时不轮询）。
    settle: Option<Instant>,
}

fn offset(r: ScreenRect, dx: i32, dy: i32) -> ScreenRect {
    ScreenRect {
        left: r.left + dx,
        top: r.top + dy,
        right: r.right + dx,
        bottom: r.bottom + dy,
    }
}

/// 全屏时仍可能是在写字的程序（其余全屏窗口按游戏/视频处理）。
pub(super) fn is_editor_app(names: &[String]) -> bool {
    const EDITORS: [&str; 24] = [
        "code",
        "code-oss",
        "codium",
        "gedit",
        "gnome-text-editor",
        "mousepad",
        "kate",
        "kwrite",
        "xed",
        "pluma",
        "sublime_text",
        "emacs",
        "gvim",
        "typora",
        "obsidian",
        "xterm",
        "gnome-terminal",
        "gnome-terminal-server",
        "xfce4-terminal",
        "konsole",
        "kitty",
        "alacritty",
        "soffice",
        "soffice.bin",
    ];
    names.iter().any(|n| {
        EDITORS.contains(&n.as_str()) || n.starts_with("libreoffice") || n.starts_with("jetbrains-")
    })
}

/// 截取区域：已知光标时取其上下一条横带，否则整个窗口（限制大小）。
fn capture_area(window: ScreenRect, caret: Option<ScreenRect>) -> Option<ScreenRect> {
    let mut a = window;
    if let Some(c) = caret {
        if c.top >= a.top && c.bottom <= a.bottom {
            a.top = (c.top - BAND).max(a.top);
            a.bottom = (c.bottom + BAND).min(a.bottom);
        }
    }
    let (w, h) = (i64::from(a.right - a.left), i64::from(a.bottom - a.top));
    (w >= 16 && h >= 8 && w * h <= MAX_PIXELS).then_some(a)
}

impl Engine {
    /// 当前焦点窗口；暂停或自身时返回 `None`。
    fn target(&mut self) -> Option<Window> {
        self.shared.reload_if_changed();
        if !self.shared.enabled.load(Ordering::Relaxed) {
            return None;
        }
        let window = self.screen.focused_window()?;
        if window.pid == Some(std::process::id()) {
            return None;
        }
        Some(window)
    }

    /// 黑名单与全屏拦截；只在新一轮按键开始时计数。
    fn blocked(&self, window: &Window) -> bool {
        let cfg = self.shared.config();
        let names = self.screen.window_names(window);
        let stats = &self.shared.stats;
        let (counter, reason) = if super::atspi::blacklisted(&cfg, &names).is_some() {
            (&stats.blocked_blacklist, "前台软件位于黑名单")
        } else if cfg.auto_disable_fullscreen
            && self.screen.active_window_is_fullscreen()
            && !is_editor_app(&names)
        {
            (&stats.blocked_fullscreen, "被全屏自动静默拦截")
        } else {
            return false;
        };
        stats::bump(&stats.received);
        stats::bump(counter);
        stats.note(names.last().map(String::as_str), reason);
        true
    }

    fn grab(&mut self, window: Window, area: ScreenRect) -> Option<Baseline> {
        let image = self.screen.capture_window(&window, area)?;
        Some(Baseline {
            window,
            area,
            image,
            at: Instant::now(),
        })
    }

    fn caret_in(&self, window: &Window) -> Option<Cursor> {
        self.caret
            .filter(|&(id, _)| id == window.id)
            .map(|(_, c)| c)
    }

    fn reset(&mut self, at: Instant) {
        self.settle = Some(at + SETTLE_FOCUS);
        self.stale = None;
        self.pending = None;
        self.baseline = None;
        self.caret = None;
        self.undo = None;
    }

    fn key(&mut self, key: Key) {
        match key.kind {
            KeyKind::Focus | KeyKind::Edit => {
                self.reset(key.at);
                return;
            }
            KeyKind::Erase => {
                // 紧接着重打时程序可能还没重绘完，现截的基线会含着刚删掉的字。
                self.settle = Some(key.at + SETTLE_IDLE);
                self.stale = None;
                self.pending = None;
                self.caret = None;
                self.baseline = self
                    .undo
                    .take()
                    .filter(|b| key.at.saturating_duration_since(b.at) < BASELINE_TTL)
                    .map(|b| Baseline { at: key.at, ..b });
                return;
            }
            KeyKind::Char | KeyKind::Commit => {}
        }
        let commit = key.kind == KeyKind::Commit;
        let generation = self.shared.generation.load(Ordering::SeqCst);
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.generation != generation)
        {
            self.reset(key.at);
        }
        if let Some(p) = &mut self.pending {
            // 空格 / 数字在 AT-SPI 程序里会提交文字，由它处理。
            if p.preedit_only && commit {
                self.pending = None;
                self.baseline = None;
                return;
            }
            p.last = key.at;
            p.keys += 1;
            p.commit |= commit;
            p.tick = 0;
            return;
        }
        let Some(window) = self.target() else {
            self.baseline = None;
            return;
        };
        if self.claims.is_secure(window.pid, window.id) {
            self.baseline = None;
            return;
        }
        // 最近一直由 AT-SPI 处理的程序：它不上报内联预编辑，需要显示拼音时仍要看画面。
        let claimed = window
            .pid
            .is_some_and(|p| self.claims.blocks(p, key.at, Instant::now()));
        let preedit_only =
            claimed || (!commit && window.pid.is_some_and(|p| self.claims.composing(p, key.at)));
        // 关闭拼音显示时，无障碍程序一律不看画面：无论空闲多久都不会画出预编辑。
        let show_pinyin = self.shared.config().ime_show_pinyin;
        if (claimed && (commit || !show_pinyin))
            || (!show_pinyin && window.pid.is_some_and(|p| self.claims.speaks(p)))
        {
            self.baseline = None;
            return;
        }
        if self.blocked(&window) {
            self.baseline = None;
            return;
        }
        let fresh = self.baseline.as_ref().is_some_and(|b| {
            b.window == window && key.at.saturating_duration_since(b.at) < BASELINE_TTL
        });
        self.settle = None;
        self.stale = None;
        if !fresh {
            let caret = self.caret_in(&window).map(|c| c.rect);
            let old = self.baseline.take();
            self.baseline = capture_area(window.rect, caret).and_then(|a| self.grab(window, a));
            self.stale = old.filter(|o| {
                self.baseline
                    .as_ref()
                    .is_some_and(|b| b.window == o.window && b.area == o.area)
            });
        }
        if self.baseline.is_some() {
            self.pending = Some(Pending {
                generation,
                first: key.at,
                last: key.at,
                keys: 1,
                commit,
                tick: 0,
                preedit_only,
            });
        }
    }

    fn due(&self) -> Option<Instant> {
        self.pending
            .as_ref()
            .map(|p| p.last + Duration::from_millis(TICKS_MS[p.tick]))
            .or(self.settle)
    }

    /// 停顿后记下当前画面，作为下一次按键的“按键前”。
    fn refresh(&mut self) {
        self.settle = None;
        let Some(window) = self.target() else {
            return;
        };
        let show_pinyin = self.shared.config().ime_show_pinyin;
        if self.claims.is_secure(window.pid, window.id)
            || (!show_pinyin && window.pid.is_some_and(|p| self.claims.speaks(p)))
            || super::atspi::blacklisted(&self.shared.config(), &self.screen.window_names(&window))
                .is_some()
        {
            self.baseline = None;
            return;
        }
        let caret = self.caret_in(&window).map(|c| c.rect);
        self.baseline = capture_area(window.rect, caret).and_then(|a| self.grab(window, a));
    }

    /// 现截基线里没有差别时，改与停顿时的画面比较；只认紧挨光标的单次键入。
    fn find_since_idle(&self, after: &RawBgraImage, req: Request) -> Option<Found> {
        let stale = self.stale.as_ref()?;
        let Outcome::Found(found) = find_typed(&stale.image, after, req) else {
            return None;
        };
        let near_hint = req.hint.is_some_and(|c| {
            let g = found.glyphs[0];
            (g.top + g.bottom - c.rect.top - c.rect.bottom).abs() <= c.rect.height().max(12) * 2
        });
        (found.glyphs.len() <= req.keys.max(1) && (found.cursor.is_some() || near_hint))
            .then_some(found)
    }

    /// 没找到新字：稍后重试；放弃时把最新画面留作下一次按键的“按键前”基线。
    fn give_up_or_retry(&mut self, latest: Baseline) {
        if let Some(p) = &mut self.pending {
            p.tick += 1;
            if p.tick >= TICKS_MS.len() {
                let first = p.first;
                let claimed = p.preedit_only
                    || latest
                        .window
                        .pid
                        .is_some_and(|pid| self.claims.blocks(pid, first, Instant::now()));
                if !claimed {
                    stats::bump(&self.shared.stats.received);
                    stats::bump(&self.shared.stats.no_caret);
                    let names = self.screen.window_names(&latest.window);
                    self.shared.stats.note(
                        names.last().map(String::as_str),
                        "画面差分未找到光标处的新字",
                    );
                }
                self.pending = None;
                // 下次新建基线时重新截整窗。
                self.caret = None;
                self.baseline = Some(latest);
                self.stale = None;
                self.settle = Some(Instant::now() + SETTLE_IDLE);
            }
        }
    }

    fn tick(&mut self) {
        if self.pending.is_none() {
            self.refresh();
            return;
        }
        let Some((first, commit, keys, preedit_only, generation)) = self
            .pending
            .as_ref()
            .map(|p| (p.first, p.commit, p.keys, p.preedit_only, p.generation))
        else {
            return;
        };
        let Some(base) = &self.baseline else {
            self.pending = None;
            return;
        };
        let (window, area) = (base.window, base.area);
        // 焦点切换或被认领：放弃。
        if !self.current_target(window, generation) {
            self.reset(Instant::now());
            return;
        }
        let Some(after) = self.grab(window, area) else {
            self.pending = None;
            self.baseline = None;
            return;
        };
        let hint = self.caret_in(&window).map(|c| Cursor {
            rect: offset(c.rect, -area.left, -area.top),
            ..c
        });
        let req = Request {
            keys,
            may_commit: commit,
            hint,
            preedit: self.shared.config().ime_show_pinyin,
        };
        let Some(base) = &self.baseline else { return };
        let mut outcome = find_typed(&base.image, &after.image, req);
        let later = self.pending.as_ref().is_some_and(|p| p.tick >= 1);
        if matches!(outcome, Outcome::Nothing) && later {
            if let Some(found) = self.find_since_idle(&after.image, req) {
                self.baseline = self.stale.take();
                outcome = Outcome::Found(found);
            }
        }
        match outcome {
            Outcome::Redraw => {
                self.undo = None;
                self.shared.log(format_args!("visual: skip large redraw"));
                self.pending = None;
                self.caret = None;
                self.baseline = Some(after);
                self.settle = Some(Instant::now() + SETTLE_IDLE);
            }
            Outcome::Nothing => self.give_up_or_retry(after),
            Outcome::Found(found) => {
                // AT-SPI 程序里提交的文字归 AT-SPI；这里只补预编辑。
                if preedit_only && !found.preedit {
                    self.pending = None;
                    self.caret = None;
                    self.baseline = Some(after);
                    return;
                }
                // 等定位线程给出结论（如 GTK4 拿不到坐标）后再决定是否让位。
                let wait = if window.pid.is_some_and(|p| self.claims.speaks(p)) {
                    CLAIM_WAIT
                } else {
                    FIRST_WAIT
                };
                std::thread::sleep(wait.saturating_sub(first.elapsed()));
                let yields = self.claims.is_secure(window.pid, window.id)
                    || if found.preedit {
                        self.claims.handled_since(window.pid, first)
                    } else {
                        self.claims.handled_since(None, first)
                            || window
                                .pid
                                .is_some_and(|p| self.claims.blocks(p, first, Instant::now()))
                    };
                if yields {
                    self.pending = None;
                    self.baseline = None;
                    return;
                }
                // 等待 AT-SPI 时可能发生退格、切窗、移动窗口或暂停。
                if !self.current_target(window, generation) || self.blocked(&window) {
                    self.reset(Instant::now());
                    return;
                }
                self.emit(&after, &found, generation);
                stats::bump(&self.shared.stats.received);
                stats::bump(&self.shared.stats.caret_visual);
                let names = self.screen.window_names(&window);
                self.shared.stats.note(
                    names.last().map(String::as_str),
                    "已成功触发打字动效（画面差分）",
                );
                if let Some(c) = found.cursor {
                    let rect = offset(c.rect, area.left, area.top);
                    self.caret = Some((window.id, Cursor { rect, ..c }));
                }
                self.pending = None;
                let before = self.baseline.replace(after);
                self.undo = before.filter(|_| keys == 1);
                self.stale = None;
                self.settle = Some(Instant::now() + SETTLE_IDLE);
            }
        }
    }

    fn current_target(&mut self, window: Window, generation: u64) -> bool {
        still_current(
            window,
            generation,
            self.target(),
            self.shared.generation.load(Ordering::SeqCst),
        ) && !self.claims.is_secure(window.pid, window.id)
    }

    fn emit(&self, frame: &Baseline, found: &Found, generation: u64) {
        let cfg = self.shared.config();
        let events: Vec<SpawnGlyphEvent> = found
            .glyphs
            .iter()
            .filter_map(|&g| {
                let glyph = geometry::unmix_glyph(&frame.image, g, found.bg)?;
                let fg = glyph
                    .bgra_premul
                    .chunks_exact(4)
                    .max_by_key(|p| p[3])
                    .map_or((0.0, 0.0, 0.0), |p| {
                        let a = f32::from(p[3].max(1));
                        let under = [found.bg.2, found.bg.1, found.bg.0];
                        let c = |i: usize| {
                            (f32::from(p[i]) + f32::from(under[i]) * (1.0 - a / 255.0)) / 255.0
                        };
                        (c(2), c(1), c(0))
                    });
                Some(SpawnGlyphEvent {
                    screen_rect: offset(g, frame.area.left, frame.area.top),
                    dpi_scale: 1.0,
                    bg_color: found.bg,
                    use_bg_mask: cfg.enable_bg_mask,
                    captured_glyph: Some(Arc::new(glyph)),
                    fallback_char: None,
                    fallback_fg_color: fg,
                    delay_ms: 0,
                })
            })
            .collect();
        if events.is_empty() {
            return;
        }
        self.claims.emitted(frame.window.pid, Instant::now());
        if let Some(pid) = frame.window.pid.filter(|_| found.preedit) {
            self.claims.saw_preedit(pid, Instant::now());
        }
        self.shared.log(format_args!(
            "spawn source=visual preedit={} glyphs={} cursor={:?} first_rect=({},{},{},{})",
            found.preedit,
            events.len(),
            found.cursor.map(|c| c.shape),
            events[0].screen_rect.left,
            events[0].screen_rect.top,
            events[0].screen_rect.width(),
            events[0].screen_rect.height(),
        ));
        let _ = self.shared.tx.send(Msg::Spawn {
            // 快速连打时一次差分含多个字，仍按逐字输入限 3 个。
            is_ime_commit: found.commit && !found.preedit,
            events,
            generation,
        });
    }
}

pub(super) fn spawn(shared: Shared, claims: Claims, keys: Receiver<Key>) -> Result<(), BoxError> {
    let screen = x11::Screen::new()?;
    std::thread::Builder::new()
        .name("visual-fallback".into())
        .spawn(move || {
            let mut engine = Engine {
                shared,
                claims,
                screen,
                baseline: None,
                caret: None,
                pending: None,
                undo: None,
                stale: None,
                // 启动时已聚焦的输入框：首键就要有“按键前”画面。
                settle: Some(Instant::now() + SETTLE_FOCUS),
            };
            loop {
                // 空闲时完全阻塞。
                let next = match engine.due() {
                    None => keys.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    Some(due) => keys.recv_timeout(due.saturating_duration_since(Instant::now())),
                };
                match next {
                    Ok(key) => engine.key(key),
                    Err(RecvTimeoutError::Timeout) => engine.tick(),
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_frame_expires_on_delete_focus_change_or_window_reuse() {
        let win = Window {
            id: 4,
            pid: Some(2),
            rect: ScreenRect {
                left: 0,
                top: 0,
                right: 100,
                bottom: 80,
            },
        };
        assert!(still_current(win, 7, Some(win), 7));
        assert!(!still_current(win, 7, Some(win), 8));
        assert!(!still_current(win, 7, None, 7));
        for other in [
            Window { id: 5, ..win },
            Window {
                pid: Some(3),
                ..win
            },
            Window {
                rect: offset(win.rect, 1, 0),
                ..win
            },
        ] {
            assert!(!still_current(win, 7, Some(other), 7));
        }
    }

    #[test]
    fn atspi_events_suppress_the_fallback() {
        let c = Claims::default();
        let t = Instant::now();
        assert!(!c.blocks(1, t, t), "unknown app is handled visually");
        c.event(1, t);
        assert!(c.blocks(1, t, t + Duration::from_millis(80)));
        assert!(
            c.blocks(1, t + Duration::from_secs(1), t + Duration::from_secs(1)),
            "sticky"
        );
        assert!(!c.blocks(1, t + Duration::from_secs(5), t + Duration::from_secs(5)));
        assert!(!c.blocks(2, t, t), "other processes unaffected");
    }

    #[test]
    fn gtk4_without_geometry_falls_back_but_password_stays_blocked() {
        let c = Claims::default();
        let t = Instant::now();
        c.event(7, t);
        c.need_visual(7, t);
        assert!(!c.blocks(7, t, t));
        c.set_secure(7, true);
        assert!(c.blocks(7, t, t));
        c.set_secure(7, false);
        c.has_geometry(7);
        assert!(c.blocks(7, t, t));
    }

    #[test]
    fn late_atspi_event_is_not_drawn_twice() {
        let c = Claims::default();
        let t = Instant::now();
        c.emitted(Some(3), t);
        assert!(c.already_drawn(Some(3), t + Duration::from_millis(50)));
        assert!(!c.already_drawn(Some(3), t + Duration::from_millis(500)));
        c.need_visual(3, t);
        assert!(!c.already_drawn(Some(3), t));
    }

    #[test]
    fn capture_area_is_a_band_around_the_caret_and_bounded() {
        let win = ScreenRect {
            left: 10,
            top: 10,
            right: 1010,
            bottom: 810,
        };
        let caret = ScreenRect {
            left: 50,
            top: 400,
            right: 51,
            bottom: 416,
        };
        let band = capture_area(win, Some(caret)).unwrap();
        assert_eq!(
            (band.left, band.right, band.top, band.bottom),
            (10, 1010, 304, 512)
        );
        assert_eq!(capture_area(win, None), Some(win));
        let huge = ScreenRect {
            left: 0,
            top: 0,
            right: 8000,
            bottom: 4000,
        };
        assert!(capture_area(huge, None).is_none());
    }

    #[test]
    fn atspi_draw_and_password_window_apply_across_mismatched_pids() {
        let c = Claims::default();
        let t = Instant::now();
        assert!(!c.handled_since(Some(9), t));
        c.drawn(t + Duration::from_millis(20));
        assert!(c.handled_since(Some(9), t), "sandboxed app: other pid");
        assert!(!c.handled_since(Some(9), t + Duration::from_secs(1)));
        c.emitted(Some(9), t);
        assert!(c.already_drawn(Some(4), t + Duration::from_millis(30)));
        c.set_secure_window(0x42, true);
        assert!(c.is_secure(Some(9), 0x42));
        assert!(!c.is_secure(Some(9), 0x43));
        c.set_secure_window(0x42, false);
        assert!(!c.is_secure(Some(9), 0x42));
    }
}
