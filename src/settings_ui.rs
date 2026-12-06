//! 极简精炼纯 Win32 原生参数设置小窗模块。
//!
//! 特点：
//! - 左键单击系统托盘图标或点击右键菜单「参数设置…」按需创建；关闭即彻底销毁窗口与字体句柄。
//! - 仅保留 4 项核心滑块（动画时长、上浮距离、水平抖动幅度、旋转抖动角度）
//!   以及「恢复默认」「关闭」按钮，拖动即时生效、松手自动落盘。

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, GetMonitorInfoW, GetSysColorBrush, MonitorFromPoint, SetBkMode,
    CLIP_DEFAULT_PRECIS, COLOR_WINDOW, DEFAULT_CHARSET, DEFAULT_PITCH, DEFAULT_QUALITY, FF_SWISS,
    FW_NORMAL, HBRUSH, HDC, MONITORINFO, MONITOR_DEFAULTTONEAREST, OUT_DEFAULT_PRECIS,
    TRANSPARENT,
};
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_BAR_CLASSES, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
    TBM_SETPAGESIZE, TBM_SETPOS, TBM_SETRANGE, TBM_SETTICFREQ, TBS_AUTOTICKS, TB_ENDTRACK,
    TB_THUMBPOSITION, TRACKBAR_CLASSW,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, IsWindow,
    PostMessageW, RegisterClassExW, SendMessageW, SetForegroundWindow, SetWindowPos,
    SetWindowTextW, ShowWindow, BS_PUSHBUTTON, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SW_RESTORE, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND,
    WM_CTLCOLORSTATIC, WM_HSCROLL, WM_NCDESTROY, WM_SETFONT, WM_USER, WNDCLASSEXW, WS_CAPTION,
    WS_CHILD, WS_EX_CLIENTEDGE, WS_EX_WINDOWEDGE, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP,
    WS_VISIBLE,
};

use crate::caret_locator::set_playground_edit_hwnd;
use crate::config::Config;
use crate::tray::{CMD_OPEN_ENV_CHECK, CMD_SYNC_UI_STATE};
use crate::win_raii::{current_module_instance, load_app_icon, OwnedFont};

const SETTINGS_CLASS_NAME: PCWSTR = w!("LetterDanceSettingsClass");
const TBM_GETPOS_MSG: u32 = WM_USER;
const EM_SETCUEBANNER_MSG: u32 = 0x1501;
const ES_AUTOHSCROLL_STYLE: u32 = 0x0080;
const IDCANCEL_ID: usize = 2;
const SS_LEFT_STYLE: u32 = 0x0000;
const SS_RIGHT_STYLE: u32 = 0x0002;

const IDC_DURATION_SLIDER: usize = 3010;
const IDC_DURATION_VAL: usize = 3011;
const IDC_FLOAT_SLIDER: usize = 3020;
const IDC_FLOAT_VAL: usize = 3021;
const IDC_JITTER_SLIDER: usize = 3030;
const IDC_JITTER_VAL: usize = 3031;
const IDC_ROT_SLIDER: usize = 3040;
const IDC_ROT_VAL: usize = 3041;
const IDC_BTN_RESET: usize = 3050;
const IDC_BTN_CLOSE: usize = 3051;
const IDC_BTN_DIAG: usize = 3052;
const IDC_PLAYGROUND_EDIT: usize = 3060;

struct SettingsWindowState {
    hwnd: HWND,
    _font: OwnedFont,
    config: Arc<RwLock<Config>>,
    config_path: PathBuf,
    control_hwnd: HWND,
    playground_edit: HWND,
    slider_duration: HWND,
    val_duration: HWND,
    slider_float: HWND,
    val_float: HWND,
    slider_jitter: HWND,
    val_jitter: HWND,
    slider_rot: HWND,
    val_rot: HWND,
}

thread_local! {
    static SETTINGS_STATE: RefCell<Option<SettingsWindowState>> = const { RefCell::new(None) };
    static CONTROLS_INIT: RefCell<bool> = const { RefCell::new(false) };
}

/// 打开设置与试打体验窗口；若已打开则恢复置前（保持非置顶，绝不遮挡顶部 `WS_EX_TOPMOST` 动效浮层）。
pub fn open_or_focus_settings(
    config: Arc<RwLock<Config>>,
    config_path: PathBuf,
    control_hwnd: HWND,
    focus_playground: bool,
) {
    let existing = SETTINGS_STATE
        .with(|slot| {
            slot.borrow()
                .as_ref()
                .map(|s| (s.hwnd, s.playground_edit, s.slider_duration))
        })
        .filter(|(hwnd, _, _)| {
            // SAFETY: 检查当前线程创建的设置窗口句柄是否仍有效。
            unsafe { IsWindow(*hwnd).as_bool() }
        });
    if let Some((hwnd, playground_edit, slider_duration)) = existing {
        let target_focus = if focus_playground {
            playground_edit
        } else {
            slider_duration
        };
        // SAFETY: 恢复并置前窗口，刻意保留 `SWP_NOZORDER` 且不设 `TOPMOST`，确保字母上浮层永远浮于本窗上方。
        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_SHOWWINDOW,
            );
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(target_focus);
        }
        return;
    }

    ensure_common_controls_initialized();
    if let Ok(state) = create_settings_window(Arc::clone(&config), config_path, control_hwnd) {
        let hwnd = state.hwnd;
        let target_focus = if focus_playground {
            state.playground_edit
        } else {
            state.slider_duration
        };
        let cfg_snapshot = config.read().ok().map(|g| g.clone());
        SETTINGS_STATE.with(|slot| {
            if let Some(ref cfg) = cfg_snapshot {
                sync_controls_to_config(&state, cfg);
            }
            *slot.borrow_mut() = Some(state);
        });
        // SAFETY: 显示设置窗口并设焦点至试打体验框或首个滑块；窗口非 `TOPMOST`，保证字母浮层清晰可见。
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_SHOWWINDOW,
            );
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(target_focus);
        }
    }
}

/// 设置小窗生命周期管理器（由主线程 `AppContext` 持有）。
pub struct SettingsWindowManager {
    config: Arc<RwLock<Config>>,
    config_path: PathBuf,
}

impl SettingsWindowManager {
    pub fn new(config: Arc<RwLock<Config>>, config_path: PathBuf) -> Self {
        Self { config, config_path }
    }

    pub fn update_config_path(&mut self, path: PathBuf) {
        self.config_path = path;
        SETTINGS_STATE.with(|slot| {
            if let Some(ref mut st) = *slot.borrow_mut() {
                st.config_path = self.config_path.clone();
            }
        });
    }

    /// 返回当前打开且有效的设置窗口句柄（供主消息循环调用 `IsDialogMessageW` 处理键盘导航）。
    pub fn active_hwnd(&self) -> Option<HWND> {
        let existing = SETTINGS_STATE.with(|slot| slot.borrow().as_ref().map(|s| s.hwnd));
        existing.filter(|&hwnd| {
            // SAFETY: 检查当前线程创建的设置窗口句柄是否仍有效。
            unsafe { IsWindow(hwnd).as_bool() }
        })
    }

    /// 外部通过托盘菜单重载配置时，同步刷新设置窗内滑块显示。
    pub fn sync_from_config(&self) {
        let cfg = match self.config.read() {
            Ok(g) => g.clone(),
            Err(_) => return,
        };
        SETTINGS_STATE.with(|slot| {
            if let Some(ref st) = *slot.borrow() {
                sync_controls_to_config(st, &cfg);
            }
        });
    }

    /// 退出主程序时确保销毁设置小窗。
    pub fn close(&self) {
        let hwnd_opt = SETTINGS_STATE.with(|slot| slot.borrow().as_ref().map(|s| s.hwnd));
        if let Some(hwnd) = hwnd_opt {
            // SAFETY: 若窗口有效则销毁，触发 `WM_NCDESTROY` 自动清理 `SETTINGS_STATE` 与 `_font`。
            unsafe {
                if IsWindow(hwnd).as_bool() {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
    }
}

impl Drop for SettingsWindowManager {
    fn drop(&mut self) {
        self.close();
    }
}

fn ensure_common_controls_initialized() {
    CONTROLS_INIT.with(|flag| {
        if *flag.borrow() {
            return;
        }
        let icex = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_BAR_CLASSES | ICC_STANDARD_CLASSES,
        };
        // SAFETY: 初始化系统 `msctls_trackbar32` 与标准控件类。
        unsafe {
            let _ = InitCommonControlsEx(&icex);
        }
        *flag.borrow_mut() = true;
    });
}

fn create_settings_window(
    config: Arc<RwLock<Config>>,
    config_path: PathBuf,
    control_hwnd: HWND,
) -> windows::core::Result<SettingsWindowState> {
    let hinstance = current_module_instance();

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(settings_wnd_proc),
        hInstance: hinstance,
        hIcon: load_app_icon(hinstance, false),
        hIconSm: load_app_icon(hinstance, true),
        hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as *mut _),
        lpszClassName: SETTINGS_CLASS_NAME,
        ..Default::default()
    };
    // SAFETY: 注册本进程设置对话框窗口类。
    unsafe {
        let _ = RegisterClassExW(&wc);
    }

    // 刻意不设置 `WS_EX_TOPMOST`，确保 `LetterDanceOverlayClass` 置顶动画浮层不被设置窗自身遮挡。
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU;
    let ex_style = WS_EX_WINDOWEDGE;

    let (center_x, center_y) = get_active_monitor_center();
    // SAFETY: 创建原生设置与试打体验窗口。
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            SETTINGS_CLASS_NAME,
            w!("LetterDance 参数设置与打字试打体验"),
            style,
            center_x - 210,
            center_y - 165,
            420,
            340,
            None,
            None,
            hinstance,
            None,
        )?
    };

    // SAFETY: 查询新窗口所在显示器的 Per-Monitor DPI。
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let s = dpi as f32 / 96.0;
    let px = |logical: i32| -> i32 { (logical as f32 * s).round() as i32 };

    let client_w = px(420);
    let client_h = px(324);
    let (outer_w, outer_h) = compute_settings_outer_size(client_w, client_h, style, ex_style, dpi);
    // SAFETY: 居中并调整到精确 DPI 缩放尺寸（保持非置顶 Z 序，不遮挡字母浮层）。
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            center_x - outer_w / 2,
            center_y - outer_h / 2,
            outer_w,
            outer_h,
            SWP_NOZORDER,
        );
    }

    // SAFETY: 创建自适应 DPI 的清晰 `Segoe UI` 字体，由 `OwnedFont` 托管。
    let hfont = unsafe {
        CreateFontW(
            -px(14),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            DEFAULT_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            w!("Segoe UI"),
        )
    };
    let font = OwnedFont(hfont);

    let margin = px(18);
    // 0. 顶部就绪引导提示 + 内置实时试打体验框（保留充足双行高度避免高分屏换行裁切）
    let _ = create_static_with_id(
        hwnd,
        font.hfont(),
        margin,
        px(14),
        client_w - margin * 2,
        px(42),
        0,
        "已就绪！无需安装任何运行库，在下方体验框或任意软件打字即可预览，关闭后常驻托盘。",
        false,
    )?;

    let label_x = margin;
    let label_w = px(108);
    let ctrl_x = px(130);
    let slider_w = px(198);
    let val_x = px(334);
    let val_w = px(68);

    create_label(
        hwnd,
        font.hfont(),
        label_x,
        px(68),
        label_w,
        px(28),
        "试打体验框",
    );

    let playground_edit = unsafe {
        CreateWindowExW(
            WS_EX_CLIENTEDGE,
            w!("EDIT"),
            w!(""),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL_STYLE),
            ctrl_x,
            px(64),
            client_w - margin - ctrl_x,
            px(28),
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::HMENU(IDC_PLAYGROUND_EDIT as *mut _),
            hinstance,
            None,
        )?
    };
    apply_font(playground_edit, font.hfont());
    let cue_text = HSTRING::from("点此打字试一试（支持中英文）...");
    // SAFETY: 发送 `EM_SETCUEBANNER` (`wParam=0`，获焦即自动清空，绝不干扰字体抓屏)。
    unsafe {
        let _ = SendMessageW(
            playground_edit,
            EM_SETCUEBANNER_MSG,
            WPARAM(0),
            LPARAM(cue_text.as_ptr() as isize),
        );
    }
    set_playground_edit_hwnd(playground_edit.0 as isize);

    let row_h = px(40);
    let mut y = px(110);

    // 1. 动画时长 (100 ~ 600 ms, 步进 10 ms -> 10..=60)
    let (slider_duration, val_duration) = create_slider_row(
        hwnd,
        font.hfont(),
        "动画时长",
        y,
        px(4),
        label_x,
        label_w,
        ctrl_x,
        slider_w,
        val_x,
        val_w,
        px(28),
        IDC_DURATION_SLIDER,
        IDC_DURATION_VAL,
        10,
        60,
        5,
    )?;
    y += row_h;

    // 2. 上浮距离 (0.0 ~ 24.0 px, 步进 0.5 px -> 0..=48)
    let (slider_float, val_float) = create_slider_row(
        hwnd,
        font.hfont(),
        "上浮距离",
        y,
        px(4),
        label_x,
        label_w,
        ctrl_x,
        slider_w,
        val_x,
        val_w,
        px(28),
        IDC_FLOAT_SLIDER,
        IDC_FLOAT_VAL,
        0,
        48,
        4,
    )?;
    y += row_h;

    // 3. 水平抖动幅度 (0.0 ~ 10.0 px, 步进 0.5 px -> 0..=20)
    let (slider_jitter, val_jitter) = create_slider_row(
        hwnd,
        font.hfont(),
        "水平抖动幅度",
        y,
        px(4),
        label_x,
        label_w,
        ctrl_x,
        slider_w,
        val_x,
        val_w,
        px(28),
        IDC_JITTER_SLIDER,
        IDC_JITTER_VAL,
        0,
        20,
        2,
    )?;
    y += row_h;

    // 4. 旋转抖动角度 (0.0 ~ 15.0 °, 步进 0.5 ° -> 0..=30)
    let (slider_rot, val_rot) = create_slider_row(
        hwnd,
        font.hfont(),
        "旋转抖动角度",
        y,
        px(4),
        label_x,
        label_w,
        ctrl_x,
        slider_w,
        val_x,
        val_w,
        px(28),
        IDC_ROT_SLIDER,
        IDC_ROT_VAL,
        0,
        30,
        5,
    )?;
    y += row_h + px(6);

    // 5. 底部按钮行：「恢复默认」「运行诊断…」「关闭」
    let btn_h = px(30);
    create_button(
        hwnd,
        font.hfont(),
        margin,
        y,
        px(92),
        btn_h,
        IDC_BTN_RESET,
        "恢复默认",
    )?;
    create_button(
        hwnd,
        font.hfont(),
        px(122),
        y,
        px(110),
        btn_h,
        IDC_BTN_DIAG,
        "运行诊断…",
    )?;
    create_button(
        hwnd,
        font.hfont(),
        client_w - margin - px(84),
        y,
        px(84),
        btn_h,
        IDC_BTN_CLOSE,
        "关闭",
    )?;

    Ok(SettingsWindowState {
        hwnd,
        _font: font,
        config,
        config_path,
        control_hwnd,
        playground_edit,
        slider_duration,
        val_duration,
        slider_float,
        val_float,
        slider_jitter,
        val_jitter,
        slider_rot,
        val_rot,
    })
}

#[allow(clippy::too_many_arguments)]
fn create_slider_row(
    parent: HWND,
    hfont: windows::Win32::Graphics::Gdi::HFONT,
    title: &str,
    y: i32,
    label_y_offset: i32,
    label_x: i32,
    label_w: i32,
    ctrl_x: i32,
    slider_w: i32,
    val_x: i32,
    val_w: i32,
    h: i32,
    slider_id: usize,
    val_id: usize,
    min: i32,
    max: i32,
    tic_freq: i32,
) -> windows::core::Result<(HWND, HWND)> {
    let hinstance = current_module_instance();
    create_label(parent, hfont, label_x, y + label_y_offset, label_w, h, title);

    // SAFETY: 创建原生 Trackbar 滑块控件，父窗口销毁时自动销毁子控件。
    let slider = unsafe {
        CreateWindowExW(
            Default::default(),
            TRACKBAR_CLASSW,
            w!(""),
            WS_CHILD
                | WS_VISIBLE
                | WS_TABSTOP
                | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(TBS_AUTOTICKS),
            ctrl_x,
            y,
            slider_w,
            h,
            parent,
            windows::Win32::UI::WindowsAndMessaging::HMENU(slider_id as *mut _),
            hinstance,
            None,
        )?
    };
    // SAFETY: 设置滑块范围与步进刻度。
    unsafe {
        let range = (((max & 0xFFFF) << 16) | (min & 0xFFFF)) as isize;
        let _ = SendMessageW(slider, TBM_SETRANGE, WPARAM(1), LPARAM(range));
        let _ = SendMessageW(slider, TBM_SETTICFREQ, WPARAM(tic_freq as usize), LPARAM(0));
        let _ = SendMessageW(slider, TBM_SETPAGESIZE, WPARAM(0), LPARAM(2));
    }

    let val_label = create_static_with_id(
        parent,
        hfont,
        val_x,
        y + label_y_offset,
        val_w,
        h,
        val_id,
        "",
        true,
    )?;
    Ok((slider, val_label))
}

fn create_label(
    parent: HWND,
    hfont: windows::Win32::Graphics::Gdi::HFONT,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    text: &str,
) {
    let _ = create_static_with_id(parent, hfont, x, y, w, h, 0, text, false);
}

fn create_static_with_id(
    parent: HWND,
    hfont: windows::Win32::Graphics::Gdi::HFONT,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: usize,
    text: &str,
    align_right: bool,
) -> windows::core::Result<HWND> {
    let hinstance = current_module_instance();
    let align_flag = if align_right { SS_RIGHT_STYLE } else { SS_LEFT_STYLE };
    let h_text = HSTRING::from(text);
    // SAFETY: 创建静态文本控件。
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            w!("STATIC"),
            &h_text,
            WS_CHILD | WS_VISIBLE | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(align_flag),
            x,
            y,
            w,
            h,
            parent,
            windows::Win32::UI::WindowsAndMessaging::HMENU(id as *mut _),
            hinstance,
            None,
        )?
    };
    apply_font(hwnd, hfont);
    Ok(hwnd)
}

fn create_button(
    parent: HWND,
    hfont: windows::Win32::Graphics::Gdi::HFONT,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: usize,
    text: &str,
) -> windows::core::Result<HWND> {
    let hinstance = current_module_instance();
    let h_text = HSTRING::from(text);
    // SAFETY: 创建标准按钮子控件。
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            &h_text,
            WS_CHILD
                | WS_VISIBLE
                | WS_TABSTOP
                | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_PUSHBUTTON as u32),
            x,
            y,
            w,
            h,
            parent,
            windows::Win32::UI::WindowsAndMessaging::HMENU(id as *mut _),
            hinstance,
            None,
        )?
    };
    apply_font(hwnd, hfont);
    Ok(hwnd)
}

fn apply_font(hwnd: HWND, hfont: windows::Win32::Graphics::Gdi::HFONT) {
    // SAFETY: 向子控件应用由 `SettingsWindowState::_font` 持有的有效字体句柄。
    unsafe {
        let _ = SendMessageW(hwnd, WM_SETFONT, WPARAM(hfont.0 as usize), LPARAM(1));
    }
}

fn sync_controls_to_config(st: &SettingsWindowState, cfg: &Config) {
    let dur_pos = ((cfg.duration_ms.clamp(100, 600) + 5) / 10) as isize;
    let float_pos = (cfg.float_distance.clamp(0.0, 24.0) * 2.0).round() as isize;
    let jitter_pos = (cfg.jitter_amplitude.clamp(0.0, 10.0) * 2.0).round() as isize;
    let rot_pos = (cfg.jitter_rotation_deg.clamp(0.0, 15.0) * 2.0).round() as isize;

    // SAFETY: 更新各 Trackbar 位置。
    unsafe {
        let _ = SendMessageW(st.slider_duration, TBM_SETPOS, WPARAM(1), LPARAM(dur_pos));
        let _ = SendMessageW(st.slider_float, TBM_SETPOS, WPARAM(1), LPARAM(float_pos));
        let _ = SendMessageW(st.slider_jitter, TBM_SETPOS, WPARAM(1), LPARAM(jitter_pos));
        let _ = SendMessageW(st.slider_rot, TBM_SETPOS, WPARAM(1), LPARAM(rot_pos));
    }

    set_label_text(st.val_duration, &format!("{} ms", dur_pos * 10));
    set_label_text(st.val_float, &format!("{:.1} px", float_pos as f32 * 0.5));
    set_label_text(st.val_jitter, &format!("{:.1} px", jitter_pos as f32 * 0.5));
    set_label_text(st.val_rot, &format!("{:.1} °", rot_pos as f32 * 0.5));
}

fn set_label_text(hwnd: HWND, text: &str) {
    let h_text = HSTRING::from(text);
    // SAFETY: 设置静态标签文字。
    unsafe {
        let _ = SetWindowTextW(hwnd, &h_text);
    }
}

fn read_slider_pos(hwnd: HWND) -> i32 {
    // SAFETY: 读取 Trackbar 当前整数刻度值（`TBM_GETPOS == WM_USER`）。
    unsafe { SendMessageW(hwnd, TBM_GETPOS_MSG, WPARAM(0), LPARAM(0)).0 as i32 }
}

fn get_active_monitor_center() -> (i32, i32) {
    let mut pt = POINT::default();
    // SAFETY: 读取当前鼠标坐标以确定活跃显示器工作区。
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    // SAFETY: 查询鼠标所在显示器。
    let hmon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: 读取显示器工作区。
    if unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
        let rc = mi.rcWork;
        ((rc.left + rc.right) / 2, (rc.top + rc.bottom) / 2)
    } else {
        (640, 400)
    }
}

fn compute_settings_outer_size(
    client_w: i32,
    client_h: i32,
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
    dpi: u32,
) -> (i32, i32) {
    let mut win_rect = RECT {
        left: 0,
        top: 0,
        right: client_w,
        bottom: client_h,
    };
    // SAFETY: 按窗口所在显示器 DPI 计算包含标题栏的实际外框像素尺寸，避免高分屏裁切底部按钮。
    unsafe {
        let _ = AdjustWindowRectExForDpi(&mut win_rect, style, false, ex_style, dpi);
    }
    (win_rect.right - win_rect.left, win_rect.bottom - win_rect.top)
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CTLCOLORSTATIC => {
            let hdc = HDC(wparam.0 as *mut _);
            // SAFETY: 让静态标签透明绘制并借用系统窗口白色背景刷，消除传统对话框灰底。
            unsafe {
                let _ = SetBkMode(hdc, TRANSPARENT);
                windows::Win32::Graphics::Gdi::SetTextColor(hdc, COLORREF(0x001E293B));
                let brush = GetSysColorBrush(COLOR_WINDOW);
                LRESULT(brush.0 as isize)
            }
        }
        WM_HSCROLL => {
            let scroll_code = (wparam.0 & 0xFFFF) as u32;
            let ctrl = HWND(lparam.0 as *mut _);
            let should_save = scroll_code == TB_ENDTRACK || scroll_code == TB_THUMBPOSITION;

            let ctrl_to_sync = SETTINGS_STATE.with(|slot| {
                let guard = slot.borrow();
                let st = guard.as_ref()?;
                let mut cfg_guard = st.config.write().ok()?;

                if ctrl == st.slider_duration {
                    let pos = read_slider_pos(st.slider_duration).clamp(10, 60);
                    let ms = (pos as u32) * 10;
                    cfg_guard.duration_ms = ms;
                    set_label_text(st.val_duration, &format!("{ms} ms"));
                } else if ctrl == st.slider_float {
                    let pos = read_slider_pos(st.slider_float).clamp(0, 48);
                    let val = pos as f32 * 0.5;
                    cfg_guard.float_distance = val;
                    set_label_text(st.val_float, &format!("{val:.1} px"));
                } else if ctrl == st.slider_jitter {
                    let pos = read_slider_pos(st.slider_jitter).clamp(0, 20);
                    let val = pos as f32 * 0.5;
                    cfg_guard.jitter_amplitude = val;
                    set_label_text(st.val_jitter, &format!("{val:.1} px"));
                } else if ctrl == st.slider_rot {
                    let pos = read_slider_pos(st.slider_rot).clamp(0, 30);
                    let val = pos as f32 * 0.5;
                    cfg_guard.jitter_rotation_deg = val;
                    set_label_text(st.val_rot, &format!("{val:.1} °"));
                }

                if should_save {
                    let _ = cfg_guard.save_to(&st.config_path);
                    Some(st.control_hwnd)
                } else {
                    None
                }
            });
            if let Some(ctrl_hwnd) = ctrl_to_sync {
                if !ctrl_hwnd.0.is_null() {
                    // SAFETY: 已释放 `SETTINGS_STATE` 借用，异步通知同步诊断窗参数摘要。
                    unsafe {
                        let _ = PostMessageW(
                            ctrl_hwnd,
                            WM_COMMAND,
                            WPARAM(CMD_SYNC_UI_STATE as usize),
                            LPARAM(0),
                        );
                    }
                }
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd_id = wparam.0 & 0xFFFF;

            if cmd_id == IDC_BTN_RESET {
                let ctrl_to_sync = SETTINGS_STATE.with(|slot| {
                    let guard = slot.borrow();
                    let st = guard.as_ref()?;
                    let def = Config::default();
                    let res = if let Ok(mut cfg) = st.config.write() {
                        cfg.duration_ms = def.duration_ms;
                        cfg.float_distance = def.float_distance;
                        cfg.jitter_amplitude = def.jitter_amplitude;
                        cfg.jitter_rotation_deg = def.jitter_rotation_deg;
                        let _ = cfg.save_to(&st.config_path);
                        sync_controls_to_config(st, &cfg);
                        Some(st.control_hwnd)
                    } else {
                        None
                    };
                    res
                });
                if let Some(ctrl_hwnd) = ctrl_to_sync {
                    if !ctrl_hwnd.0.is_null() {
                        // SAFETY: 已释放 `SETTINGS_STATE` 借用，异步通知同步诊断窗。
                        unsafe {
                            let _ = PostMessageW(
                                ctrl_hwnd,
                                WM_COMMAND,
                                WPARAM(CMD_SYNC_UI_STATE as usize),
                                LPARAM(0),
                            );
                        }
                    }
                }
                return LRESULT(0);
            }

            if cmd_id == IDC_BTN_DIAG {
                let ctrl_hwnd = SETTINGS_STATE.with(|slot| {
                    slot.borrow().as_ref().map(|st| st.control_hwnd)
                });
                if let Some(ctrl) = ctrl_hwnd {
                    if !ctrl.0.is_null() {
                        // SAFETY: 先释放 `SETTINGS_STATE` 借用后再向控制窗投递打开诊断面板指令。
                        unsafe {
                            let _ = PostMessageW(
                                ctrl,
                                WM_COMMAND,
                                WPARAM(CMD_OPEN_ENV_CHECK as usize),
                                LPARAM(0),
                            );
                        }
                    }
                }
                return LRESULT(0);
            }

            if cmd_id == IDC_BTN_CLOSE || cmd_id == IDCANCEL_ID {
                // SAFETY: 点击关闭按钮或按下 Esc (`IDCANCEL`) 销毁设置小窗。
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return LRESULT(0);
            }

            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            // SAFETY: 关闭按钮直接销毁设置小窗（不退出后台托盘程序）。
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            set_playground_edit_hwnd(0);
            SETTINGS_STATE.with(|slot| {
                *slot.borrow_mut() = None;
            });
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ===================== 缺陷复现测试（在原始代码 9bceaaa 上失败，修复后通过） =====================
#[cfg(test)]
mod bug_proofs {
    use super::*;

    /// BUG-17：系统非 100% DPI 或多屏混用 DPI 时，用 `AdjustWindowRectEx` 会按系统 DPI 而非目标显示器 DPI
    /// 计算标题栏和边框高度，导致设置窗在 4K 200% 副屏少算 ~15px 裁切底部按钮或在 100% 屏多留白。
    #[test]
    fn bug17_settings_outer_size_matches_per_monitor_dpi() {
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU;
        let ex_style = WS_EX_WINDOWEDGE;
        for dpi in [96u32, 144, 192] {
            let s = dpi as f32 / 96.0;
            let cw = (420.0 * s).round() as i32;
            let ch = (324.0 * s).round() as i32;
            let mut expected = RECT { left: 0, top: 0, right: cw, bottom: ch };
            unsafe {
                AdjustWindowRectExForDpi(&mut expected, style, false, ex_style, dpi).unwrap();
            }
            assert_eq!(
                compute_settings_outer_size(cw, ch, style, ex_style, dpi),
                (expected.right - expected.left, expected.bottom - expected.top),
                "dpi={dpi}"
            );
        }
    }

    #[test]
    fn settings_playground_window_opens_syncs_and_clears_hwnd_on_close() {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cfg_path = std::env::temp_dir().join(format!("ld_settings_test_{uniq}.toml"));
        let cfg = Arc::new(RwLock::new(Config::default()));
        let mgr = SettingsWindowManager::new(Arc::clone(&cfg), cfg_path.clone());

        open_or_focus_settings(Arc::clone(&cfg), cfg_path.clone(), HWND::default(), true);
        let hwnd = mgr.active_hwnd().expect("settings window must open");
        let pg_hwnd = SETTINGS_STATE
            .with(|slot| slot.borrow().as_ref().map(|s| s.playground_edit))
            .expect("playground edit must exist");
        assert!(!pg_hwnd.0.is_null());

        mgr.sync_from_config();
        // 二次置前应复用同一窗口且不报错
        open_or_focus_settings(Arc::clone(&cfg), cfg_path.clone(), HWND::default(), false);
        assert_eq!(mgr.active_hwnd(), Some(hwnd));

        mgr.close();
        assert!(mgr.active_hwnd().is_none());
        let _ = std::fs::remove_file(&cfg_path);
    }
}
