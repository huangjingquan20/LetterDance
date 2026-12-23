//! 原生 GTK3 设置与诊断窗口（`letter_dance --settings` / `--diagnostics`）。
//!
//! 作为独立进程运行：常驻进程不加载 GTK；保存配置后由常驻进程的 inotify 监视立即热重载。

use std::cell::{Cell, RefCell};
use std::ffi::{c_int, c_void};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::ptr::null_mut;
use std::time::SystemTime;

use crossbeam_channel::{Receiver, TryRecvError};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, CreateWindowAux, PropMode, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::gtk::{c, take_string, Callback, Gtk, TextIter, Widget};
use super::settings::{self, PRESETS};
use super::{runtime, stats, tray, BoxError};
use crate::config::{Config, PerformanceTier};

const HORIZONTAL: c_int = 0;
const VERTICAL: c_int = 1;
const TIERS: [(PerformanceTier, &str); 3] = [
    (PerformanceTier::High, "High · 120 FPS（最丝滑）"),
    (PerformanceTier::Balanced, "Balanced · 60 FPS（均衡）"),
    (PerformanceTier::Eco, "Eco · 30 FPS（省电）"),
];

/// 滑块：名称、范围、步进、小数位。范围与 `Config::sanitize` 一致。
const SLIDERS: [(&str, f64, f64, f64, c_int); 6] = [
    ("动画时长 Duration (ms)", 100.0, 600.0, 10.0, 0),
    ("上浮距离 Float Distance (px)", 0.0, 24.0, 0.5, 1),
    ("抖动幅度 Jitter (px)", 0.0, 10.0, 0.5, 1),
    ("抖动旋转 Rotation (deg)", 0.0, 15.0, 0.5, 1),
    ("错峰延迟 Stagger (ms)", 0.0, 80.0, 1.0, 0),
    ("不透明度 Opacity", 0.1, 1.0, 0.05, 2),
];

fn slider_values(cfg: &Config) -> [f64; 6] {
    [
        f64::from(cfg.duration_ms),
        f64::from(cfg.float_distance),
        f64::from(cfg.jitter_amplitude),
        f64::from(cfg.jitter_rotation_deg),
        f64::from(cfg.stagger_ms),
        f64::from(cfg.opacity),
    ]
}

fn set_slider_values(cfg: &mut Config, v: [f64; 6]) {
    // GTK 滑块返回的浮点值带尾数，按显示精度取整后再落盘。
    let round = |x: f64, per_unit: f64| ((x * per_unit).round() / per_unit) as f32;
    cfg.duration_ms = v[0].round() as u32;
    cfg.float_distance = round(v[1], 10.0);
    cfg.jitter_amplitude = round(v[2], 10.0);
    cfg.jitter_rotation_deg = round(v[3], 10.0);
    cfg.stagger_ms = v[4].round() as u32;
    cfg.opacity = round(v[5], 100.0);
}

struct Ui {
    gtk: Gtk,
    path: PathBuf,
    x: RustConnection,
    instance_atom: u32,
    holder: u32,
    raise_atom: u32,
    window: Widget,
    enabled: Widget,
    mask: Widget,
    autostart: Widget,
    tier: Widget,
    sliders: [Widget; 6],
    blacklist: Widget,
    status: Widget,
    running: Widget,
    start: Widget,
    report: Widget,
    notebook: Widget,
    playground: Widget,
    pipeline: Widget,
    pipeline_shown: RefCell<String>,
    was_running: Cell<Option<bool>>,
    /// 打开窗口（或上次保存）时磁盘上的开关值。
    enabled_seen: Cell<bool>,
    stamp: Cell<Option<(SystemTime, u64)>>,
    pending: RefCell<Option<Receiver<String>>>,
}

impl Ui {
    fn set_text(&self, label: Widget, text: &str) {
        // SAFETY: label 是存活的 GtkLabel，字符串在调用期间有效。
        unsafe { (self.gtk.gtk_label_set_text)(label, c(text).as_ptr()) }
    }

    fn checked(&self, w: Widget) -> bool {
        // SAFETY: w 是存活的 GtkCheckButton。
        unsafe { (self.gtk.gtk_toggle_button_get_active)(w) != 0 }
    }

    fn set_checked(&self, w: Widget, on: bool) {
        // SAFETY: 同上。
        unsafe { (self.gtk.gtk_toggle_button_set_active)(w, c_int::from(on)) }
    }

    fn set_text_view(&self, view: Widget, text: &str) {
        let text = c(text);
        // SAFETY: view 是存活的 GtkTextView；长度 -1 表示以 NUL 结尾。
        unsafe {
            let buffer = (self.gtk.gtk_text_view_get_buffer)(view);
            (self.gtk.gtk_text_buffer_set_text)(buffer, text.as_ptr(), -1);
        }
    }

    fn text_of(&self, view: Widget) -> String {
        let (mut start, mut end) = (TextIter::zeroed(), TextIter::zeroed());
        // SAFETY: view 存活；两个迭代器由 get_bounds 初始化后立即使用。
        unsafe {
            let buffer = (self.gtk.gtk_text_view_get_buffer)(view);
            (self.gtk.gtk_text_buffer_get_bounds)(buffer, &mut start, &mut end);
            let ptr = (self.gtk.gtk_text_buffer_get_text)(buffer, &start, &end, 0);
            take_string(&self.gtk, ptr)
        }
    }

    /// 把配置填进控件（不含开机自启）。
    fn show(&self, cfg: &Config) {
        self.set_checked(self.enabled, cfg.enabled);
        self.set_checked(self.mask, cfg.enable_bg_mask);
        let tier = TIERS.iter().position(|t| t.0 == cfg.performance_tier);
        // SAFETY: 控件存活。
        unsafe {
            (self.gtk.gtk_combo_box_set_active)(self.tier, tier.unwrap_or(1) as c_int);
            for (w, v) in self.sliders.iter().zip(slider_values(cfg)) {
                (self.gtk.gtk_range_set_value)(*w, v);
            }
        }
        self.set_text_view(self.blacklist, &cfg.blacklist_processes.join("\n"));
    }

    /// 读取控件。
    fn form(&self) -> Config {
        let mut cfg = Config {
            enabled: self.checked(self.enabled),
            enable_bg_mask: self.checked(self.mask),
            blacklist_processes: settings::parse_blacklist(&self.text_of(self.blacklist)),
            ..Config::default()
        };
        // SAFETY: 控件存活。
        unsafe {
            let tier = (self.gtk.gtk_combo_box_get_active)(self.tier);
            if let Some(t) = TIERS.get(tier.max(0) as usize) {
                cfg.performance_tier = t.0;
            }
            set_slider_values(
                &mut cfg,
                self.sliders.map(|w| (self.gtk.gtk_range_get_value)(w)),
            );
        }
        cfg
    }

    fn save(&self) {
        let autostart = tray::set_autostart(self.checked(self.autostart));
        // 配置最后写：常驻进程收到通知时自启状态已是最新，托盘勾选随之刷新。
        match settings::apply(&self.path, &self.form(), self.enabled_seen.get()) {
            Ok(saved) => {
                self.enabled_seen.set(saved.enabled);
                self.show(&saved);
                let mut message = if self.daemon_running() {
                    "✔ 已保存，运行中的 LetterDance 已立即生效".to_string()
                } else {
                    "✔ 已保存（LetterDance 未运行，下次启动生效）".to_string()
                };
                if let Err(err) = autostart {
                    message = format!("配置已保存，但开机自启设置失败: {err}");
                }
                self.set_text(self.status, &message);
                self.run_diagnostics();
            }
            Err(err) => self.set_text(self.status, &format!("✘ {err}")),
        }
    }

    fn daemon_running(&self) -> bool {
        self.x
            .get_selection_owner(self.instance_atom)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.owner != x11rb::NONE)
    }

    /// 切到指定页；回到设置页时让光标落在试打框。
    fn show_page(&self, diagnostics: bool) {
        // SAFETY: 控件存活。
        unsafe {
            (self.gtk.gtk_notebook_set_current_page)(self.notebook, c_int::from(diagnostics));
            if !diagnostics {
                (self.gtk.gtk_widget_grab_focus)(self.playground);
            }
        }
    }

    /// 常驻进程的实时流水线计数。
    fn pipeline_text(&self) -> String {
        match runtime::request("stats") {
            Some(raw) => stats::describe(&raw),
            None => "LetterDance 未运行或暂时无法连接，没有流水线计数。".to_string(),
        }
    }

    fn export_report(&self) {
        let body = format!(
            "LetterDance {} 诊断报告（不含任何输入内容）\n\n{}\n{}",
            env!("CARGO_PKG_VERSION"),
            self.pipeline_text(),
            super::render_report(&super::diagnose_report()),
        );
        let dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .or_else(runtime::runtime_dir);
        let written = dir
            .ok_or_else(|| "找不到可写目录".to_string())
            .and_then(|dir| {
                let path = dir.join("letterdance-diagnostics.txt");
                std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&path)
                    .and_then(|mut f| f.write_all(body.as_bytes()))
                    .map(|()| path)
                    .map_err(|e| e.to_string())
            });
        match written {
            Ok(path) => self.set_text(self.status, &format!("已导出诊断报告: {}", path.display())),
            Err(err) => self.set_text(self.status, &format!("导出失败: {err}")),
        }
    }

    fn run_diagnostics(&self) {
        if self.pending.borrow().is_some() {
            return;
        }
        self.set_text_view(self.report, "正在检查 …");
        let (tx, rx) = crossbeam_channel::bounded(1);
        *self.pending.borrow_mut() = Some(rx);
        // D-Bus 探测可能耗时，不能卡住界面线程。
        std::thread::spawn(move || {
            let _ = tx.send(super::render_report(&super::diagnose_report()));
        });
    }

    /// 窗口打开期间按快捷键/托盘切换时，跟随更新用户没动过的开关。
    fn follow_switch(&self) {
        let now = settings::stamp(&self.path);
        if now == self.stamp.replace(now) {
            return;
        }
        let Ok(cfg) = settings::load(&self.path) else {
            return;
        };
        let seen = self.enabled_seen.replace(cfg.enabled);
        if self.checked(self.enabled) == seen {
            self.set_checked(self.enabled, cfg.enabled);
        }
    }

    fn tick(&self) {
        self.follow_switch();
        let done = match self.pending.borrow().as_ref().map(Receiver::try_recv) {
            Some(Ok(report)) => Some(report),
            Some(Err(TryRecvError::Disconnected)) => Some("诊断线程异常退出".to_string()),
            _ => None,
        };
        if let Some(report) = done {
            *self.pending.borrow_mut() = None;
            self.set_text_view(self.report, &report);
        }
        let running = self.daemon_running();
        if self.was_running.replace(Some(running)) != Some(running) {
            self.set_text(
                self.running,
                if running {
                    "● LetterDance 运行中"
                } else {
                    "○ LetterDance 未运行"
                },
            );
        }
        // SAFETY: 控件存活。
        unsafe { (self.gtk.gtk_widget_set_sensitive)(self.start, c_int::from(!running)) }
        // 只在内容变化时更新：标签改字会向无障碍总线发事件。
        let text = self.pipeline_text();
        if *self.pipeline_shown.borrow() != text {
            self.set_text(self.pipeline, &text);
            *self.pipeline_shown.borrow_mut() = text;
        }
        // 另一个窗口请求：把本窗口带到前台（1 = 设置页，2 = 诊断页）。
        let raise = self
            .x
            .get_property(true, self.holder, self.raise_atom, AtomEnum::CARDINAL, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut v| v.next()));
        if let Some(page) = raise {
            // SAFETY: 窗口存活。
            unsafe { (self.gtk.gtk_window_present)(self.window) }
            self.show_page(page == 2);
        }
        while let Ok(Some(_)) = self.x.poll_for_event() {}
    }
}

macro_rules! handler {
    ($name:ident, |$ui:ident| $body:expr) => {
        unsafe extern "C" fn $name(_: Widget, data: *mut c_void) {
            // SAFETY: data 是进程存活期间一直有效的 `Ui`，回调只在 GTK 主线程执行。
            let $ui = unsafe { &*data.cast::<Ui>() };
            $body;
        }
    };
}

handler!(on_save, |ui| ui.save());
handler!(on_diagnose, |ui| ui.run_diagnostics());
handler!(on_show_diagnostics, |ui| ui.show_page(true));
handler!(on_export, |ui| ui.export_report());
handler!(on_reset_stats, |ui| {
    let done = runtime::request("reset-stats").is_some();
    ui.set_text(
        ui.status,
        if done {
            "已清零流水线计数"
        } else {
            "LetterDance 未运行"
        },
    );
});
handler!(on_reset, |ui| {
    ui.show(&Config::default());
    ui.set_text(ui.status, "已填入默认值，点“应用 / 保存”生效");
});
handler!(
    on_start,
    |ui| if let Err(err) = tray::spawn_self(&["--autostart"]) {
        ui.set_text(ui.status, &format!("启动失败: {err}"));
    }
);

fn preset(ui: &Ui, index: usize) {
    let mut cfg = ui.form();
    PRESETS[index].apply_to(&mut cfg);
    ui.show(&cfg);
    ui.set_text(
        ui.status,
        &format!("已选择预设“{}”，点“应用 / 保存”生效", PRESETS[index].label),
    );
}
handler!(on_preset0, |ui| preset(ui, 0));
handler!(on_preset1, |ui| preset(ui, 1));
handler!(on_preset2, |ui| preset(ui, 2));

unsafe extern "C" fn on_close(_: Widget, data: *mut c_void) {
    // SAFETY: 同 `handler!`。
    unsafe { ((*data.cast::<Ui>()).gtk.gtk_main_quit)() }
}

unsafe extern "C" fn on_tick(data: *mut c_void) -> c_int {
    // SAFETY: 同 `handler!`。
    unsafe { &*data.cast::<Ui>() }.tick();
    1
}

/// 设置窗口单实例：已打开时请求前置并返回 `None`。
fn claim(
    x: &RustConnection,
    screen: usize,
    diagnostics: bool,
) -> Result<Option<(u32, u32)>, BoxError> {
    let atom = |name: String| -> Result<u32, BoxError> {
        Ok(x.intern_atom(false, name.as_bytes())?.reply()?.atom)
    };
    let lock = atom(format!("_LETTERDANCE_SETTINGS_S{screen}"))?;
    let raise = atom("_LETTERDANCE_RAISE".into())?;
    let owner = x.get_selection_owner(lock)?.reply()?.owner;
    if owner != x11rb::NONE {
        let page = 1 + u32::from(diagnostics);
        x.change_property32(PropMode::REPLACE, owner, raise, AtomEnum::CARDINAL, &[page])?;
        x.get_input_focus()?.reply()?;
        return Ok(None);
    }
    let holder = x.generate_id()?;
    let root = x.setup().roots[screen].root;
    x.create_window(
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
    x.set_selection_owner(holder, lock, x11rb::CURRENT_TIME)?;
    x.flush()?;
    Ok(Some((holder, raise)))
}

/// 打开窗口直到用户关闭。`Err` 表示无法显示图形界面。
pub(super) fn run(diagnostics: bool) -> Result<(), BoxError> {
    let gtk = Gtk::load()?;
    // SAFETY: 允许传空的 argc/argv。
    if unsafe { (gtk.gtk_init_check)(null_mut(), null_mut()) } == 0 {
        return Err("无法打开图形显示（检查 DISPLAY）".into());
    }
    let (x, screen) = x11rb::connect(None)?;
    let Some((holder, raise_atom)) = claim(&x, screen, diagnostics)? else {
        return Ok(());
    };
    let instance_atom = x
        .intern_atom(false, super::overlay::instance_atom_name(screen).as_bytes())?
        .reply()?
        .atom;
    let path = Config::config_path();
    let (cfg, load_error) = match settings::load(&path) {
        Ok(cfg) => (cfg, None),
        Err(err) => (Config::default(), Some(err)),
    };

    // SAFETY: 以下全部是在已初始化的 GTK 主线程上创建并组装控件；
    // 所有字符串参数在调用期间有效（GTK 会自行复制）。
    let ui = unsafe {
        let label = |text: &str| {
            let w = (gtk.gtk_label_new)(c(text).as_ptr());
            (gtk.gtk_label_set_xalign)(w, 0.0);
            w
        };
        let check = |text: &str| (gtk.gtk_check_button_new_with_label)(c(text).as_ptr());
        let button = |text: &str| (gtk.gtk_button_new_with_label)(c(text).as_ptr());
        let hbox = |spacing| (gtk.gtk_box_new)(HORIZONTAL, spacing);
        let pack = |parent, child, grow: bool| {
            (gtk.gtk_box_pack_start)(parent, child, c_int::from(grow), c_int::from(grow), 0)
        };
        let page = || {
            let w = (gtk.gtk_box_new)(VERTICAL, 10);
            (gtk.gtk_container_set_border_width)(w, 14);
            w
        };
        let scrolled = |child| {
            let w = (gtk.gtk_scrolled_window_new)(null_mut(), null_mut());
            (gtk.gtk_scrolled_window_set_shadow_type)(w, 1);
            (gtk.gtk_container_add)(w, child);
            w
        };
        let text_view = |mono: bool| {
            let w = (gtk.gtk_text_view_new)();
            (gtk.gtk_text_view_set_left_margin)(w, 6);
            (gtk.gtk_text_view_set_top_margin)(w, 4);
            (gtk.gtk_text_view_set_wrap_mode)(w, 3);
            (gtk.gtk_text_view_set_monospace)(w, c_int::from(mono));
            w
        };

        let window = (gtk.gtk_window_new)(0);
        // 普通（非置顶）窗口：不能遮挡置顶的字母浮层。
        (gtk.gtk_window_set_title)(window, c("LetterDance 参数设置与打字试打体验").as_ptr());
        (gtk.gtk_window_set_default_size)(window, 640, 680);
        (gtk.gtk_window_set_position)(window, 1);
        (gtk.gtk_window_set_icon_name)(window, c"input-keyboard".as_ptr());

        let root = (gtk.gtk_box_new)(VERTICAL, 0);
        (gtk.gtk_container_add)(window, root);
        let notebook = (gtk.gtk_notebook_new)();
        pack(root, notebook, true);

        // 设置页
        let general = page();
        pack(
            general,
            label("已就绪！在下方试打框或任意软件里打字即可预览；关闭窗口后常驻托盘。"),
            false,
        );
        let playground = (gtk.gtk_entry_new)();
        (gtk.gtk_entry_set_placeholder_text)(
            playground,
            c("点此打字试一试（支持中英文）…").as_ptr(),
        );
        pack(general, playground, false);
        let show_diag = button("运行状态与故障诊断…");
        pack(general, show_diag, false);
        let toggles = hbox(18);
        let enabled = check("启用动效");
        let mask = check("背景遮罩（消除重影）");
        let autostart = check("开机自启");
        for w in [enabled, mask, autostart] {
            pack(toggles, w, false);
        }
        for (w, tip) in [
            (enabled, "总开关，等同快捷键 Ctrl+Alt+Shift+K"),
            (mask, "动画期间用背景色盖住原字"),
            (autostart, "写入 ~/.config/autostart/letterdance.desktop"),
        ] {
            (gtk.gtk_widget_set_tooltip_text)(w, c(tip).as_ptr());
        }
        pack(general, toggles, false);

        let presets = hbox(8);
        let preset_buttons = PRESETS.map(|p| button(p.label));
        for w in preset_buttons {
            pack(presets, w, true);
        }
        pack(general, presets, false);

        let grid = (gtk.gtk_grid_new)();
        (gtk.gtk_grid_set_row_spacing)(grid, 6);
        (gtk.gtk_grid_set_column_spacing)(grid, 12);
        (gtk.gtk_grid_attach)(grid, label("性能档位 Performance"), 0, 0, 1, 1);
        let tier = (gtk.gtk_combo_box_text_new)();
        for (_, name) in TIERS {
            (gtk.gtk_combo_box_text_append_text)(tier, c(name).as_ptr());
        }
        (gtk.gtk_widget_set_hexpand)(tier, 1);
        (gtk.gtk_grid_attach)(grid, tier, 1, 0, 1, 1);
        let mut row = 0;
        let sliders = SLIDERS.map(|(name, min, max, step, digits)| {
            row += 1;
            let w = (gtk.gtk_scale_new_with_range)(HORIZONTAL, min, max, step);
            (gtk.gtk_scale_set_digits)(w, digits);
            (gtk.gtk_scale_set_value_pos)(w, 1);
            (gtk.gtk_widget_set_hexpand)(w, 1);
            (gtk.gtk_grid_attach)(grid, label(name), 0, row, 1, 1);
            (gtk.gtk_grid_attach)(grid, w, 1, row, 1, 1);
            w
        });
        pack(general, grid, false);

        pack(
            general,
            label("进程黑名单（逗号或换行分隔，这些程序里不播放动画）"),
            false,
        );
        let blacklist = text_view(false);
        let blacklist_scroll = scrolled(blacklist);
        pack(general, blacklist_scroll, true);
        (gtk.gtk_notebook_append_page)(notebook, scrolled(general), label("设置与试打"));

        // 诊断页
        let diag = page();
        let top = hbox(10);
        let running = label("");
        let start = button("启动 LetterDance");
        let run = button("运行诊断 / Run Diagnostics");
        pack(top, running, true);
        pack(top, start, false);
        pack(top, run, false);
        pack(diag, top, false);
        let pipeline = label("");
        (gtk.gtk_label_set_line_wrap)(pipeline, 1);
        (gtk.gtk_label_set_selectable)(pipeline, 1);
        pack(diag, pipeline, false);
        let tools = hbox(8);
        let reset_stats = button("清零计数");
        let export = button("导出诊断报告");
        pack(tools, reset_stats, false);
        pack(tools, export, false);
        pack(diag, tools, false);
        let report = text_view(true);
        (gtk.gtk_text_view_set_editable)(report, 0);
        pack(diag, scrolled(report), true);
        (gtk.gtk_notebook_append_page)(notebook, diag, label("运行状态与故障诊断"));

        // 底部操作栏
        let bottom = (gtk.gtk_box_new)(VERTICAL, 6);
        (gtk.gtk_container_set_border_width)(bottom, 10);
        let status = label(&match &load_error {
            Some(err) => format!("⚠ 当前配置{err}；保存将覆盖（原文件备份为 config.toml.bak）"),
            None => format!("配置文件: {}", path.display()),
        });
        (gtk.gtk_label_set_line_wrap)(status, 1);
        pack(bottom, status, false);
        let actions = hbox(8);
        let reset = button("恢复默认 / Reset");
        let apply = button("应用 / 保存 (Apply)");
        let close = button("关闭");
        (gtk.gtk_style_context_add_class)(
            (gtk.gtk_widget_get_style_context)(apply),
            c"suggested-action".as_ptr(),
        );
        pack(actions, reset, false);
        (gtk.gtk_box_pack_end)(actions, apply, 0, 0, 0);
        (gtk.gtk_box_pack_end)(actions, close, 0, 0, 0);
        pack(bottom, actions, false);
        pack(root, bottom, false);

        let connect = |gtk: &Gtk, w: Widget, signal: &std::ffi::CStr, f: Callback, data| {
            (gtk.g_signal_connect_data)(w, signal.as_ptr(), f, data, std::ptr::null(), 0);
        };
        let stamp = settings::stamp(&path);
        let ui: &'static Ui = Box::leak(Box::new(Ui {
            path,
            x,
            instance_atom,
            holder,
            raise_atom,
            window,
            enabled,
            mask,
            autostart,
            tier,
            sliders,
            blacklist,
            status,
            running,
            start,
            report,
            notebook,
            playground,
            pipeline,
            pipeline_shown: RefCell::default(),
            was_running: Cell::new(None),
            enabled_seen: Cell::new(cfg.enabled),
            stamp: Cell::new(stamp),
            pending: RefCell::new(None),
            gtk,
        }));
        let data = std::ptr::from_ref(ui).cast_mut().cast::<c_void>();
        let gtk = &ui.gtk;
        connect(gtk, window, c"destroy", on_close, data);
        connect(gtk, close, c"clicked", on_close, data);
        connect(gtk, apply, c"clicked", on_save, data);
        connect(gtk, reset, c"clicked", on_reset, data);
        connect(gtk, run, c"clicked", on_diagnose, data);
        connect(gtk, show_diag, c"clicked", on_show_diagnostics, data);
        connect(gtk, export, c"clicked", on_export, data);
        connect(gtk, reset_stats, c"clicked", on_reset_stats, data);
        connect(gtk, start, c"clicked", on_start, data);
        let handlers: [Callback; 3] = [on_preset0, on_preset1, on_preset2];
        for (w, f) in preset_buttons.into_iter().zip(handlers) {
            connect(gtk, w, c"clicked", f, data);
        }

        ui.show(&cfg);
        ui.set_checked(ui.autostart, tray::autostart_enabled());
        (gtk.gtk_widget_show_all)(window);
        ui.show_page(diagnostics);
        (gtk.g_timeout_add)(300, on_tick, data);
        ui
    };
    ui.tick();
    ui.run_diagnostics();
    // SAFETY: GTK 已初始化，主循环在本线程运行。
    unsafe { (ui.gtk.gtk_main)() }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sliders_round_trip_every_preset_within_their_ranges() {
        for preset in PRESETS {
            let mut cfg = Config::default();
            preset.apply_to(&mut cfg);
            let values = slider_values(&cfg);
            for (v, (name, min, max, ..)) in values.iter().zip(SLIDERS) {
                assert!((min..=max).contains(v), "{name}: {v}");
            }
            let mut back = Config::default();
            set_slider_values(&mut back, values);
            assert_eq!(slider_values(&back), values);
        }
    }

    #[test]
    fn slider_ranges_match_config_limits() {
        for pick in [1, 2] {
            let mut cfg = Config::default();
            set_slider_values(
                &mut cfg,
                SLIDERS.map(|s| [s.0.len() as f64, s.1, s.2][pick]),
            );
            let before = slider_values(&cfg);
            cfg.sanitize();
            assert_eq!(slider_values(&cfg), before);
        }
    }
}
