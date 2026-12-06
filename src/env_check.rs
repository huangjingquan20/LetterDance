//! Windows 运行环境自检、5 阶段流水线实测诊断与一键修复模块。
//!
//! 职责：
//! - 验证 Windows 内置系统图形/无障碍/IME 组件（`d2d1.dll`、`dwrite.dll`、`UIAutomationCore.dll`、
//!   `oleacc.dll`、`imm32.dll`、`shcore.dll`），确认发布包已完成 `+crt-static` 零外部依赖封装。
//! - 展示从 **物理按键捕获 -> 定位线程接收/拦截 -> 光标定位 -> 粒子批次生成 -> Direct2D 桌面渲染**
//!   的 5 阶段真实计数与最近一次失败原因，杜绝“有按键却零特效”时的虚假正常汇报。
//! - 对可自动修复项提供一键操作按钮，并在旁侧提供清晰的普通用户可理解排查步骤。

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use windows::core::{s, w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    BOOL, COLORREF, FreeLibrary, HANDLE, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, GetMonitorInfoW, GetSysColor, GetSysColorBrush, InvalidateRect, MonitorFromPoint,
    SetBkColor, SetBkMode, CLIP_DEFAULT_PRECIS, COLOR_WINDOW, DEFAULT_CHARSET, DEFAULT_PITCH,
    DEFAULT_QUALITY, FF_SWISS, FW_NORMAL, HBRUSH, HDC, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    OPAQUE, OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{
    RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, REG_SZ,
    REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
    QueryFullProcessImageNameW, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_BAR_CLASSES, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows::Win32::UI::Shell::{
    SHAppBarMessage, ShellExecuteW, ABM_GETSTATE, ABS_AUTOHIDE, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CreateWindowExW, DefWindowProcW, DestroyWindow, EnumWindows, GetCursorPos,
    GetDlgCtrlID, GetSystemMetrics, GetWindowThreadProcessId, IsWindow, IsWindowVisible,
    PostMessageW, RegisterClassExW, SendMessageW, SetForegroundWindow, SetWindowPos,
    SetWindowTextW, ShowWindow, BS_PUSHBUTTON, ES_AUTOVSCROLL, ES_MULTILINE, ES_READONLY, HMENU,
    LBN_SELCHANGE, LBS_NOINTEGRALHEIGHT, LBS_NOTIFY, LB_ADDSTRING, LB_GETCURSEL, LB_RESETCONTENT,
    LB_SETCURSEL, SM_CMONITORS, SM_REMOTESESSION, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SWP_SHOWWINDOW, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL, WINDOW_STYLE, WM_CLOSE,
    WM_COMMAND, WM_CTLCOLORSTATIC, WM_DPICHANGED, WM_NCDESTROY, WM_SETFONT, WNDCLASSEXW, WS_BORDER,
    WS_CAPTION, WS_CHILD, WS_EX_WINDOWEDGE, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
    WS_VSCROLL,
};

use crate::caret_locator::{
    is_com_ready, is_locator_init_finished, is_uia_ready, pipeline_diagnostics_snapshot,
    PipelineSnapshot,
};
use crate::config::{Config, PerformanceTier};
use crate::input_hook::{injected_key_event_count, physical_key_event_count};
use crate::overlay::{last_present_error_code, present_error_count, rendered_frame_count};
use crate::tray::{CMD_EXIT, CMD_OPEN_PLAYGROUND, CMD_SYNC_UI_STATE};
use crate::win_raii::{
    current_module_instance, load_app_icon, ComGuard, OwnedFont, OwnedHandle, OwnedRegKey,
    ScreenDcGuard,
};

const ENV_CHECK_CLASS_NAME: PCWSTR = w!("LetterDanceEnvCheckClass");
const VC_REDIST_URL: &str = "https://aka.ms/vs/17/release/vc_redist.x64.exe";
const IDCANCEL_ID: usize = 2;
const SS_LEFT_STYLE: u32 = 0x0000;

const IDC_ENV_HEADLINE: usize = 4001;
const IDC_ENV_LIST: usize = 4002;
const IDC_ENV_DETAIL: usize = 4003;
const IDC_ENV_STATUS_MSG: usize = 4004;
const IDC_ENV_BTN_ACTION: usize = 4010;
const IDC_ENV_BTN_EXPORT: usize = 4011;
const IDC_ENV_BTN_REFRESH: usize = 4012;
const IDC_ENV_BTN_CLOSE: usize = 4013;

/// 单项环境检查状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    Warn,
    Error,
}

impl CheckStatus {
    pub fn tag(self) -> &'static str {
        match self {
            CheckStatus::Ok => "[正常]",
            CheckStatus::Warn => "[注意]",
            CheckStatus::Error => "[缺失]",
        }
    }
}

/// 可由软件一键触发的安装/修复/引导动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixAction {
    InstallVcRedist,
    UnblockExe,
    EnableEffects,
    ApplyVisiblePreset,
    DisableFullscreenAutoPause,
    EnableMouseFallback,
    ToggleScreenCaptureVisibility,
    RelaunchAsAdmin,
    OpenWindowsUpdate,
    OpenWindowsSecurity,
    OpenSettings,
}

impl FixAction {
    pub fn label(self) -> &'static str {
        match self {
            FixAction::InstallVcRedist => "一键安装 VC++ 运行库",
            FixAction::UnblockExe => "一键解除下载安全锁定",
            FixAction::EnableEffects => "一键启用打字动效",
            FixAction::ApplyVisiblePreset => "恢复清晰可见默认参数",
            FixAction::DisableFullscreenAutoPause => "一键关闭全屏误判静默",
            FixAction::EnableMouseFallback => "一键开启特殊软件鼠标兜底",
            FixAction::ToggleScreenCaptureVisibility => "允许远程/录屏画面显示动效",
            FixAction::RelaunchAsAdmin => "以管理员身份重启",
            FixAction::OpenWindowsUpdate => "打开 Windows 更新",
            FixAction::OpenWindowsSecurity => "打开 Windows 安全中心",
            FixAction::OpenSettings => "打开试打体验窗立即测试",
        }
    }
}

/// 采集自当前运行环境的只读事实快照（供纯函数分类与生成建议）。
#[derive(Debug, Clone)]
pub struct EnvSnapshot {
    pub os_major: u32,
    pub os_minor: u32,
    pub os_build: u32,
    pub os_display_version: String,
    pub os_ubr: Option<u32>,
    pub is_arm64_host: bool,
    pub missing_system_dlls: Vec<String>,
    pub crt_static_linked: bool,
    pub vc_redist_installed: bool,
    pub vc_redist_version: Option<String>,
    pub vcruntime140_loadable: bool,
    pub config_enabled: bool,
    pub duration_ms: u32,
    pub float_distance: f32,
    pub opacity: f32,
    pub auto_disable_fullscreen: bool,
    pub allow_screen_capture: bool,
    pub fallback_to_mouse: bool,
    pub performance_tier_name: String,
    pub physical_key_count: u64,
    pub injected_key_count: u64,
    pub pipeline: PipelineSnapshot,
    pub frames_rendered: u64,
    pub present_errors: u64,
    pub last_present_error: u32,
    pub com_ready: bool,
    pub uia_ready: bool,
    pub capture_excluded: bool,
    pub screen_dc_ok: bool,
    pub is_remote_session: bool,
    pub session_name: String,
    pub remote_control_tools: Vec<String>,
    pub has_zone_identifier: bool,
    pub is_elevated: bool,
    pub monitor_count: i32,
    pub taskbar_autohide: bool,
    pub smart_app_control_state: Option<u32>,
    pub exe_path: String,
    pub config_path: String,
}

/// 单项诊断结果与修复指引。
#[derive(Debug, Clone)]
pub struct CheckItem {
    pub id: &'static str,
    pub name: &'static str,
    pub status: CheckStatus,
    pub summary: String,
    pub detail: String,
    pub action: Option<FixAction>,
    pub manual_steps: String,
}

/// 完整环境诊断报告。
#[derive(Debug, Clone)]
pub struct EnvReport {
    pub items: Vec<CheckItem>,
}

impl EnvReport {
    pub fn error_count(&self) -> usize {
        self.items
            .iter()
            .filter(|item| item.status == CheckStatus::Error)
            .count()
    }

    pub fn warn_count(&self) -> usize {
        self.items
            .iter()
            .filter(|item| item.status == CheckStatus::Warn)
            .count()
    }

    pub fn headline(&self) -> String {
        let total = self.items.len();
        let errors = self.error_count();
        let warns = self.warn_count();
        if errors == 0 && warns == 0 {
            format!("检测完成：全部 {total} 项运行条件正常（点击左侧条目可查看细节与排查技巧）")
        } else {
            format!(
                "检测完成：{total} 项中 {errors} 项缺失/异常、{warns} 项需注意（选中对应条目可一键修复）"
            )
        }
    }

    pub fn recommended_selection(&self) -> usize {
        if let Some(idx) = self
            .items
            .iter()
            .position(|item| item.status == CheckStatus::Error)
        {
            return idx;
        }
        if let Some(idx) = self
            .items
            .iter()
            .position(|item| item.status == CheckStatus::Warn)
        {
            return idx;
        }
        0
    }
}

/// 根据环境快照执行确定性诊断评估（不触发任何系统弹窗或网络请求）。
pub fn evaluate_environment(snap: &EnvSnapshot) -> EnvReport {
    let items = vec![
        eval_os_version(snap),
        eval_vc_redist(snap),
        eval_config_state(snap),
        eval_keyboard_hook(snap),
        eval_graphics_uia(snap),
        eval_file_motw(snap),
        eval_remote_and_fullscreen(snap),
        eval_security_and_uipi(snap),
    ];
    EnvReport { items }
}

fn format_os_string(snap: &EnvSnapshot) -> String {
    let base = match snap.os_ubr {
        Some(ubr) => format!("{}.{}.{}.{}", snap.os_major, snap.os_minor, snap.os_build, ubr),
        None => format!("{}.{}.{}", snap.os_major, snap.os_minor, snap.os_build),
    };
    let mut parts = vec![base];
    if !snap.os_display_version.trim().is_empty() {
        parts.push(format!("({})", snap.os_display_version.trim()));
    }
    if snap.is_arm64_host {
        parts.push("[ARM64 主机 x64 兼容层]".to_string());
    }
    parts.join(" ")
}

fn eval_os_version(snap: &EnvSnapshot) -> CheckItem {
    let ver_desc = format_os_string(snap);
    if !snap.missing_system_dlls.is_empty() {
        let missing = snap.missing_system_dlls.join(", ");
        return CheckItem {
            id: "os_version",
            name: "Windows 系统与内置系统组件",
            status: CheckStatus::Error,
            summary: format!("系统内置组件加载失败: {missing}"),
            detail: format!(
                "当前系统：{ver_desc}。\n以下 Windows 原生组件无法加载：{missing}。\n这些均属 Windows 10/11 随系统自带组件，若被精简版系统删除或损坏会导致透明浮层或光标定位失败。"
            ),
            action: None,
            manual_steps: "请以管理员身份打开终端（cmd 或 PowerShell）执行以下两条系统修复命令后重启电脑：\n1. DISM /Online /Cleanup-Image /RestoreHealth\n2. sfc /scannow".to_string(),
        };
    }

    if snap.os_major > 10 || (snap.os_major == 10 && snap.os_build >= 19041) {
        let arm_tip = if snap.is_arm64_host {
            "\n补充：检测到当前为 Windows ARM64 设备，x64 程序通过系统模拟层运行；如同时运行了未兼容的第三方软件，可能影响部分窗口的光标探测。"
        } else {
            ""
        };
        CheckItem {
            id: "os_version",
            name: "Windows 系统与内置系统组件",
            status: CheckStatus::Ok,
            summary: format!("系统版本与内置组件完好 ({ver_desc})"),
            detail: format!(
                "当前系统：{ver_desc}。\nWindows 随系统自带的 6 项核心组件（d2d1.dll、dwrite.dll、UIAutomationCore.dll、oleacc.dll、imm32.dll、shcore.dll）全部加载正常。\n无需独立显卡，集成显卡或系统默认显示输出均可正常运行。{arm_tip}"
            ),
            action: None,
            manual_steps: "系统版本与图形/无障碍组件全部就绪，无需额外配置。".to_string(),
        }
    } else if snap.os_major == 10 && snap.os_build >= 15063 {
        CheckItem {
            id: "os_version",
            name: "Windows 系统与内置系统组件",
            status: CheckStatus::Warn,
            summary: format!("版本偏早，防截屏隔离功能受限 ({ver_desc})"),
            detail: format!(
                "当前系统：{ver_desc}，6 项系统内置 DLL 完整。\n虽然满足 Win10 1703 (Build 15063) 最低启动门槛，但 WDA_EXCLUDEFROMCAPTURE 窗口防截屏属性仅从 Windows 10 2004 (Build 19041) 起受支持；在当前旧版本系统下该保护接口会失效，但抓屏已尽量避开自捕。"
            ),
            action: Some(FixAction::OpenWindowsUpdate),
            manual_steps: "1. 点击下方「打开 Windows 更新」检查并升级至 Windows 10 20H2/22H2 或 Windows 11。\n2. 暂不升级亦可正常使用基础打字动效。".to_string(),
        }
    } else {
        CheckItem {
            id: "os_version",
            name: "Windows 系统与内置系统组件",
            status: CheckStatus::Error,
            summary: format!("系统版本过旧 ({ver_desc})，低于 Win10 1703"),
            detail: format!(
                "当前系统：{ver_desc}。\nLetterDance 依赖 Windows 10 1703 (Build 15063+) 的高分屏接口与 Win10 1607+ 的无状态取字接口，过旧版本无法保证正常运行。"
            ),
            action: Some(FixAction::OpenWindowsUpdate),
            manual_steps: "请前往 Windows 设置 → 更新和安全 → Windows 更新，升级至 Windows 10 2004 (Build 19041) 及以上版本或 Windows 11 (x64)。".to_string(),
        }
    }
}

fn eval_vc_redist(snap: &EnvSnapshot) -> CheckItem {
    if snap.crt_static_linked {
        let host_vc = if snap.vc_redist_installed || snap.vcruntime140_loadable {
            snap.vc_redist_version
                .clone()
                .map(|v| format!("系统亦已自带 VC++ 运行库 ({v})"))
                .unwrap_or_else(|| "系统亦存在 vcruntime140.dll".to_string())
        } else {
            "系统未预装 VC++ 运行库，但完全不影响本程序使用".to_string()
        };
        return CheckItem {
            id: "vc_redist",
            name: "零外部依赖与内置运行库",
            status: CheckStatus::Ok,
            summary: "零外部依赖，安装即用（已静态内置全部运行库）".to_string(),
            detail: format!(
                "主程序在编译期已启用 +crt-static 静态内置 C/C++ 运行库，导入表中不存在 VCRUNTIME140.dll 外部依赖。\n普通用户安装 Setup.exe 或直接双击即可运行，完全不需要额外安装 VC++ 运行库、Rust 或 Visual Studio 等任何开发工具。\n当前主机备注：{host_vc}。"
            ),
            action: None,
            manual_steps: "无需安装任何运行库或开发环境。".to_string(),
        };
    }

    let ver_str = snap
        .vc_redist_version
        .clone()
        .unwrap_or_else(|| "已检测到系统 vcruntime140.dll".to_string());
    if snap.vc_redist_installed || snap.vcruntime140_loadable {
        CheckItem {
            id: "vc_redist",
            name: "零外部依赖与内置运行库",
            status: CheckStatus::Ok,
            summary: format!("动态构建运行库已就绪 ({ver_str})"),
            detail: format!("当前运行的是动态链接 CRT 构建，系统已具备 VC++ x64 运行库：{ver_str}。"),
            action: None,
            manual_steps: "运行库已就绪；建议分发给其他电脑时使用官方标准安装包 Setup.exe 或静态单文件版本。".to_string(),
        }
    } else {
        CheckItem {
            id: "vc_redist",
            name: "零外部依赖与内置运行库",
            status: CheckStatus::Error,
            summary: "当前动态构建缺少 VC++ 2015–2022 (x64) 运行库".to_string(),
            detail: "检测到当前程序为动态链接 CRT 构建且系统未安装 VCRUNTIME140.dll (x64)。".to_string(),
            action: Some(FixAction::InstallVcRedist),
            manual_steps: format!(
                "1. 点击下方「一键安装 VC++ 运行库」立即安装，或前往官网下载：\n   {VC_REDIST_URL}\n2. 推荐直接下载最新版标准安装包 Setup.exe（已静态内置运行库，免装任何组件）。"
            ),
        }
    }
}

fn eval_config_state(snap: &EnvSnapshot) -> CheckItem {
    let config_info = format!(
        "配置文件：{}\n当前参数：enabled={}, 时长={}ms, 上浮={:.1}px, 不透明度={:.2}, 光标盲打兜底={}, 远程可见={}, 档位={}",
        snap.config_path,
        snap.config_enabled,
        snap.duration_ms,
        snap.float_distance,
        snap.opacity,
        snap.fallback_to_mouse,
        snap.allow_screen_capture,
        snap.performance_tier_name
    );

    if !snap.config_enabled {
        CheckItem {
            id: "config_state",
            name: "动效开关与可见度参数",
            status: CheckStatus::Error,
            summary: "打字动效当前已暂停 (enabled = false)".to_string(),
            detail: format!(
                "{config_info}\n\n动效总开关处于关闭状态（可能误按了托盘中键或全局快捷键 Ctrl+Alt+Shift+K，或历史配置残留），因此打字不会产生任何动画。"
            ),
            action: Some(FixAction::EnableEffects),
            manual_steps: "1. 点击下方「一键启用打字动效」立即恢复。\n2. 也可在右下角托盘菜单勾选「启用打字动效」，或按一次 Ctrl + Alt + Shift + K。".to_string(),
        }
    } else if snap.float_distance < 2.0 || snap.opacity < 0.2 {
        CheckItem {
            id: "config_state",
            name: "动效开关与可见度参数",
            status: CheckStatus::Warn,
            summary: format!(
                "上浮距离 ({:.1}px) 或不透明度 ({:.2}) 过低，肉眼难以察觉",
                snap.float_distance, snap.opacity
            ),
            detail: format!(
                "{config_info}\n\n当前上浮距离或不透明度接近 0，视觉上看起来就像“完全没有特效”。"
            ),
            action: Some(FixAction::ApplyVisiblePreset),
            manual_steps: "点击下方「恢复清晰可见默认参数」立即恢复到 360ms / 14.0px 的清晰顺滑手感，或点击托盘图标自由调节滑块。".to_string(),
        }
    } else {
        CheckItem {
            id: "config_state",
            name: "动效开关与可见度参数",
            status: CheckStatus::Ok,
            summary: format!(
                "已启用 ({}ms / {:.1}px，参数清晰可见)",
                snap.duration_ms, snap.float_distance
            ),
            detail: format!(
                "{config_info}\n\n当前动效开关与上浮幅度均处于肉眼清晰可见范围。"
            ),
            action: Some(FixAction::OpenSettings),
            manual_steps: "可点击下方「打开试打体验窗立即测试」直接打字试用，或左键托盘图标实时拖动滑块。".to_string(),
        }
    }
}

fn eval_keyboard_hook(snap: &EnvSnapshot) -> CheckItem {
    let p = &snap.pipeline;
    let last_proc = p
        .last_target_process
        .as_deref()
        .unwrap_or("尚无（尚未在输入框打字）");
    let pipeline_trace = format!(
        "【5 阶段实测流水线计数（不记录任何输入内容）】\n\
         ① 全局键盘钩子捕获：物理按键 {} 次 | 软件注入按键 {} 次\n\
         ② 定位线程接收按键：{} 次（全屏拦截 {}、黑名单拦截 {}、密码框跳过 {}、无标准光标 {}）\n\
         ③ 成功触发动效批次：{} 批\n\
         ④ Direct2D 桌面渲染：{} 帧（提交失败 {} 次 / 错误码 0x{:08X}）\n\
         ⑤ 最近一次目标状态：进程 [{}] -> {}",
        snap.physical_key_count,
        snap.injected_key_count,
        p.events_received,
        p.blocked_fullscreen,
        p.blocked_blacklist,
        p.blocked_password,
        p.locate_no_caret,
        p.batches_emitted,
        snap.frames_rendered,
        snap.present_errors,
        snap.last_present_error,
        last_proc,
        p.last_outcome_reason
    );

    if snap.present_errors > 0 {
        CheckItem {
            id: "keyboard_hook",
            name: "按键捕获与动效实测流水线",
            status: CheckStatus::Error,
            summary: format!(
                "透明浮层桌面提交失败 ({} 次，错误码 0x{:08X})",
                snap.present_errors, snap.last_present_error
            ),
            detail: format!(
                "{pipeline_trace}\n\n已捕获按键并生成动画，但 UpdateLayeredWindow / Direct2D 提交帧到桌面时返回系统错误，导致屏幕看不见动画。"
            ),
            action: Some(FixAction::OpenSettings),
            manual_steps: "1. 检查是否正在被第三方注入/OSD 软件（如游戏加加、微星小飞机 RTSS、录屏悬浮窗）干扰透明分层窗口。\n2. 尝试更新或重启显卡驱动后再次在试打体验窗验证。".to_string(),
        }
    } else if snap.physical_key_count > 0 && p.batches_emitted == 0 {
        if !snap.config_enabled {
            CheckItem {
                id: "keyboard_hook",
                name: "按键捕获与动效实测流水线",
                status: CheckStatus::Error,
                summary: format!(
                    "已捕获 {} 次物理按键，但因总开关关闭而触发 0 批",
                    snap.physical_key_count
                ),
                detail: pipeline_trace,
                action: Some(FixAction::EnableEffects),
                manual_steps: "点击下方「一键启用打字动效」后，再点「打开试打体验窗立即测试」。".to_string(),
            }
        } else if p.blocked_fullscreen > 0 {
            CheckItem {
                id: "keyboard_hook",
                name: "按键捕获与动效实测流水线",
                status: CheckStatus::Warn,
                summary: format!(
                    "收到 {} 次按键但均被全屏自动静默拦截 (触发 0 批)",
                    snap.physical_key_count
                ),
                detail: format!(
                    "{pipeline_trace}\n\n目标软件的窗口边界覆盖了整块屏幕（常见于无边框最大化窗口或副屏/自动隐藏任务栏），触发了“全屏游戏自动暂停”。"
                ),
                action: Some(FixAction::DisableFullscreenAutoPause),
                manual_steps: "1. 点击下方「一键关闭全屏误判静默」。\n2. 随后切回目标软件或打开试打体验窗敲字测试。".to_string(),
            }
        } else if p.locate_no_caret > 0 && !snap.fallback_to_mouse {
            CheckItem {
                id: "keyboard_hook",
                name: "按键捕获与动效实测流水线",
                status: CheckStatus::Warn,
                summary: format!(
                    "收到按键但目标软件 [{}] 未提供标准光标坐标 (触发 0 批)",
                    last_proc
                ),
                detail: format!(
                    "{pipeline_trace}\n\n键盘信号已成功收到，但该目标软件未实现 Windows 标准文本光标/无障碍接口（如部分 Canvas 自绘网页或游戏/特殊客户端），程序无法得知文字落在屏幕哪个位置。"
                ),
                action: Some(FixAction::EnableMouseFallback),
                manual_steps: "1. 先打开自带记事本或「试打体验窗」验证基础动效是否正常。\n2. 若确需在这类特殊软件中使用，可点击下方「一键开启特殊软件鼠标兜底」，随后把鼠标放在输入框旁打字即可随鼠标位置触发动效。".to_string(),
            }
        } else if p.blocked_blacklist > 0 {
            CheckItem {
                id: "keyboard_hook",
                name: "按键捕获与动效实测流水线",
                status: CheckStatus::Warn,
                summary: format!("收到按键但目标软件 [{}] 处于隐私/游戏黑名单 (触发 0 批)", last_proc),
                detail: format!(
                    "{pipeline_trace}\n\n为保护密码管理器或防止游戏反作弊误报，内置黑名单已对该进程自动静默。"
                ),
                action: Some(FixAction::OpenSettings),
                manual_steps: "点击下方「打开试打体验窗立即测试」在安全窗口内验证；如需放行特定软件可编辑 config.toml 中的 blacklist_processes。".to_string(),
            }
        } else if p.blocked_password > 0 {
            CheckItem {
                id: "keyboard_hook",
                name: "按键捕获与动效实测流水线",
                status: CheckStatus::Warn,
                summary: "仅在密码框检测到输入，已按隐私策略跳过 (触发 0 批)".to_string(),
                detail: pipeline_trace,
                action: Some(FixAction::OpenSettings),
                manual_steps: "请在非密码的普通输入框或内置试打体验窗中打字验证。".to_string(),
            }
        } else if p.events_received == 0 {
            CheckItem {
                id: "keyboard_hook",
                name: "按键捕获与动效实测流水线",
                status: CheckStatus::Warn,
                summary: format!(
                    "钩子已捕获 {} 次物理按键，尚未在文本输入框内试打",
                    snap.physical_key_count
                ),
                detail: format!(
                    "{pipeline_trace}\n\n全局键盘钩子已收到物理按键（如快捷键、Esc、切换窗口或调整滑块），但尚未观测到向普通文本框提交可见字符。"
                ),
                action: Some(FixAction::OpenSettings),
                manual_steps: "请直接点击下方「打开试打体验窗立即测试」，在试打框中输入任意字母或汉字，再点「重新检测」核实实测计数。".to_string(),
            }
        } else {
            let (action, hint) = if !snap.is_elevated {
                (
                    Some(FixAction::RelaunchAsAdmin),
                    "1. 若您正在管理员权限窗口（如管理员终端、系统工具）内打字，受 Windows UIPI 隔离限制无法读取焦点窗口；可点击下方「以管理员身份重启」。\n2. 或者先点击菜单打开「试打体验窗」直接打几个英文字母测试！",
                )
            } else {
                (
                    Some(FixAction::OpenSettings),
                    "请点击下方「打开试打体验窗立即测试」，在试打框内输入任意字母，再切回本窗口点击「重新检测」观察计数变化。",
                )
            };
            CheckItem {
                id: "keyboard_hook",
                name: "按键捕获与动效实测流水线",
                status: CheckStatus::Warn,
                summary: format!(
                    "已收到 {} 次物理按键，但尚未触发真实动效 (0 批)",
                    snap.physical_key_count
                ),
                detail: format!(
                    "{pipeline_trace}\n\n当前焦点窗口可能尚未进入常规可编辑文本区或正在使用自定义快捷键。"
                ),
                action,
                manual_steps: hint.to_string(),
            }
        }
    } else if p.batches_emitted > 0 && snap.frames_rendered == 0 {
        CheckItem {
            id: "keyboard_hook",
            name: "按键捕获与动效实测流水线",
            status: CheckStatus::Error,
            summary: format!("已生成 {} 批动画，但屏幕实绘渲染 0 帧", p.batches_emitted),
            detail: format!(
                "{pipeline_trace}\n\n定位线程已发出了动画粒子，但主循环未完成任何帧提交（可能处于暂停、句柄无效或帧绘制受阻）。"
            ),
            action: Some(FixAction::ApplyVisiblePreset),
            manual_steps: "请点击下方「恢复清晰可见默认参数」，并在试打体验窗打字后刷新查看。".to_string(),
        }
    } else if p.batches_emitted > 0 && snap.frames_rendered > 0 {
        CheckItem {
            id: "keyboard_hook",
            name: "按键捕获与动效实测流水线",
            status: CheckStatus::Ok,
            summary: format!(
                "全链路已实测生效（物理按键 {} -> 触发 {} 批 -> 渲染 {} 帧）",
                snap.physical_key_count, p.batches_emitted, snap.frames_rendered
            ),
            detail: pipeline_trace,
            action: Some(FixAction::OpenSettings),
            manual_steps: "全链路已实测通过！如果此时实体屏幕上仍觉得不够显眼，请检查「远程协助/录屏可见性与全屏静默」是否通过远程画面在看，或打开试打窗把滑块调大。".to_string(),
        }
    } else if snap.injected_key_count > 0 {
        CheckItem {
            id: "keyboard_hook",
            name: "按键捕获与动效实测流水线",
            status: CheckStatus::Warn,
            summary: format!(
                "仅收到 {} 次软件注入按键，未收到实体键盘信号",
                snap.injected_key_count
            ),
            detail: format!(
                "{pipeline_trace}\n\n钩子已安装，但仅检测到带 LLKHF_INJECTED 标志的模拟输入（例如远程桌面、自动化脚本或虚拟键盘）。"
            ),
            action: Some(FixAction::OpenSettings),
            manual_steps: "请由电脑前的使用者用实体键盘打开试打体验窗或记事本输入几个字母，再点「重新检测」。".to_string(),
        }
    } else {
        CheckItem {
            id: "keyboard_hook",
            name: "按键捕获与动效实测流水线",
            status: CheckStatus::Warn,
            summary: "钩子已启动，尚未实测敲字（点击下方按钮立即试打验证）".to_string(),
            detail: format!(
                "{pipeline_trace}\n\n程序自启动至今尚未记录到外部输入框的物理按键（刚打开程序时属正常现象；如确定刚才已在记事本打字而此处依然全 0，多半被杀毒软件拦截了全局钩子）。"
            ),
            action: Some(FixAction::OpenSettings),
            manual_steps: "1. 直接点击下方「打开试打体验窗立即测试」，在里面的输入框打几个字，然后再点本窗口「重新检测」。\n2. 若明确敲字后实体按键仍严格为 0：请将 letter_dance.exe 加入 360 / 火绒 / 电脑管家 / Defender 信任白名单并重试。".to_string(),
        }
    }
}

fn eval_graphics_uia(snap: &EnvSnapshot) -> CheckItem {
    let excl_desc = if snap.allow_screen_capture {
        "已按设置放行远程/录屏画面 (WDA_NONE)".to_string()
    } else if snap.capture_excluded {
        "已启用防自捕隔离 (WDA_EXCLUDEFROMCAPTURE)".to_string()
    } else {
        "未启用防截屏隔离".to_string()
    };
    let status_line = format!(
        "屏幕采集(GetDC): {} | COM(MTA): {} | UIA无障碍引擎: {} | 浮层可见模式: {} | 本次已渲染帧数: {}",
        if snap.screen_dc_ok { "正常" } else { "失败" },
        if snap.com_ready { "正常" } else { "失败" },
        if snap.uia_ready { "正常" } else { "不可用" },
        excl_desc,
        snap.frames_rendered
    );

    if snap.screen_dc_ok && snap.com_ready && snap.uia_ready && (snap.capture_excluded || snap.allow_screen_capture) {
        CheckItem {
            id: "graphics_uia",
            name: "Direct2D 渲染与无障碍光标定位",
            status: CheckStatus::Ok,
            summary: "屏幕采集、UIA 光标引擎与 Direct2D 全部就绪".to_string(),
            detail: format!("{status_line}\n\n透明分层渲染与字体原样提取通道全部正常，无需独立显卡。"),
            action: None,
            manual_steps: "特殊软件提示：\n1. 若遇到不提供光标坐标的游戏/Canvas 网页/老控制台，可在 config.toml 设置 fallback_to_mouse = true。\n2. 搜狗/微信/QQ 第三方悬浮选词框会在确认汉字上屏瞬间在输入框同步上浮；微软拼音支持全程逐字上浮。".to_string(),
        }
    } else if !snap.screen_dc_ok {
        CheckItem {
            id: "graphics_uia",
            name: "Direct2D 渲染与无障碍光标定位",
            status: CheckStatus::Error,
            summary: "无法获取桌面屏幕设备上下文 (GetDC 失败)".to_string(),
            detail: format!(
                "{status_line}\n\n当前桌面会话可能处于锁屏/切换用户桌面、后台无界面会话或显卡驱动异常状态，导致无法抓取字形与合成画面。"
            ),
            action: None,
            manual_steps: "1. 确认是在正常登录的本地图形桌面下启动，而非后台服务会话。\n2. 更新或重启显卡驱动后重试。".to_string(),
        }
    } else {
        let action = if !snap.allow_screen_capture && !snap.capture_excluded {
            Some(FixAction::OpenWindowsUpdate)
        } else {
            None
        };
        CheckItem {
            id: "graphics_uia",
            name: "Direct2D 渲染与无障碍光标定位",
            status: CheckStatus::Warn,
            summary: "部分光标定位或防截屏组件未完全就绪".to_string(),
            detail: format!(
                "{status_line}\n\n若 UIA 无障碍引擎不可用，程序会降级到传统 Win32 光标探测，部分现代浏览器/编辑器可能无法准确找到打字位置。"
            ),
            action,
            manual_steps: "1. 若 UIA 无障碍引擎显示“不可用”：请在管理员终端运行 sfc /scannow 修复受损 Windows 系统组件。\n2. 也可在特定无光标软件中开启“特殊软件鼠标兜底”。".to_string(),
        }
    }
}

fn eval_file_motw(snap: &EnvSnapshot) -> CheckItem {
    if snap.has_zone_identifier {
        CheckItem {
            id: "file_motw",
            name: "下载安全标记 (Zone.Identifier)",
            status: CheckStatus::Warn,
            summary: "可执行文件带有互联网下载锁定标记，可能被 SmartScreen 拦截".to_string(),
            detail: format!(
                "在文件 {} 上检测到 NTFS Zone.Identifier 标记（浏览器/聊天工具下载并解压后默认都会附带该标记），部分电脑上会导致启动拦截或限制权限。",
                snap.exe_path
            ),
            action: Some(FixAction::UnblockExe),
            manual_steps: "1. 点击下方「一键解除下载安全锁定」自动清除标记。\n2. 若提示权限不足无法清除，请先退出本程序，右键 letter_dance.exe → 属性 → 在“常规”底部勾选「解除锁定(K)」→ 确定；或对解压目录执行：\n   powershell -Command \"Get-ChildItem . -Recurse | Unblock-File\"".to_string(),
        }
    } else {
        CheckItem {
            id: "file_motw",
            name: "下载安全标记 (Zone.Identifier)",
            status: CheckStatus::Ok,
            summary: "未检测到下载安全锁定标记".to_string(),
            detail: format!("文件 {} 无 Zone.Identifier 下载锁定标记。", snap.exe_path),
            action: None,
            manual_steps: "如果之后重新从网上覆盖下载了新版 exe 压缩包，请记得先右键解压并按需执行解除锁定。".to_string(),
        }
    }
}

fn eval_remote_and_fullscreen(snap: &EnvSnapshot) -> CheckItem {
    let has_remote_tool = !snap.remote_control_tools.is_empty();
    let remote_tools_desc = if has_remote_tool {
        snap.remote_control_tools.join(", ")
    } else {
        "无".to_string()
    };

    if (snap.is_remote_session || has_remote_tool) && !snap.allow_screen_capture {
        let reason = if snap.is_remote_session {
            format!("检测到远程桌面会话 ({})", snap.session_name)
        } else {
            format!("检测到远程协助/录屏软件运行 ({remote_tools_desc})")
        };
        CheckItem {
            id: "remote_and_fullscreen",
            name: "远程协助/录屏可见性与全屏静默",
            status: CheckStatus::Warn,
            summary: format!("{reason}，当前防截屏模式会隐藏远程端画面"),
            detail: format!(
                "当前会话：{} | 运行中的远程工具：{} | 远程/录屏画面可见：{}\n\n由于默认开启了 WDA_EXCLUDEFROMCAPTURE 防录屏遮挡隔离，通过 ToDesk、向日葵、RDP 远程桌面或屏幕共享观察朋友电脑时，控制端画面里看不到浮层动画（尽管朋友实体屏幕上其实有显示）！",
                snap.session_name, remote_tools_desc, snap.allow_screen_capture
            ),
            action: Some(FixAction::ToggleScreenCaptureVisibility),
            manual_steps: "1. 点击下方「允许远程/录屏画面显示动效」，远程端也可立即看到飘字效果（已同步防自捕策略）。\n2. 或者请朋友直接看物理电脑屏幕用本机键盘在试打窗测试。".to_string(),
        }
    } else if snap.is_remote_session {
        CheckItem {
            id: "remote_and_fullscreen",
            name: "远程协助/录屏可见性与全屏静默",
            status: CheckStatus::Warn,
            summary: format!("处于远程会话 ({})，已放行远程画面显示但远程按键可能被过滤", snap.session_name),
            detail: format!(
                "当前处于 Windows 远程会话 ({})，已开启 allow_screen_capture = true 允许远程端看到浮层，但远程控制端发来的虚拟按键默认带注入标记，建议用被控机实体键盘试打。",
                snap.session_name
            ),
            action: None,
            manual_steps: "请让设备前的使用者用本机实体键盘打字，远端即可同步看到上浮效果。".to_string(),
        }
    } else if snap.auto_disable_fullscreen && (snap.monitor_count > 1 || snap.taskbar_autohide) {
        CheckItem {
            id: "remote_and_fullscreen",
            name: "远程协助/录屏可见性与全屏静默",
            status: CheckStatus::Warn,
            summary: format!(
                "已开启全屏自动暂停（显示器 {} 块，任务栏自动隐藏={}）",
                snap.monitor_count,
                if snap.taskbar_autohide { "是" } else { "否" }
            ),
            detail: "在多显示器（尤其副屏无任务栏）或开启“自动隐藏任务栏”的电脑上，最大化普通记事本/浏览器窗口有时可能接近全屏边界；开启全屏自动静默时（auto_disable_fullscreen = true）可能会误以为处于全屏游戏而暂停动效。".to_string(),
            action: Some(FixAction::DisableFullscreenAutoPause),
            manual_steps: "1. 点击下方「一键关闭全屏误判静默」关闭全屏自动暂停后立即在最大化窗口打字测试。\n2. 如确认并非此问题且只需在全屏游戏时跳过，后续可在 config.toml 将 auto_disable_fullscreen 改回 true。".to_string(),
        }
    } else {
        CheckItem {
            id: "remote_and_fullscreen",
            name: "远程协助/录屏可见性与全屏静默",
            status: CheckStatus::Ok,
            summary: if has_remote_tool && snap.allow_screen_capture {
                format!("已兼容远程协助 ({remote_tools_desc})，远程与本地均可见")
            } else {
                format!("本地桌面会话 ({})，全屏检测条件正常", snap.session_name)
            },
            detail: format!(
                "当前会话：{} | 运行中的远程工具：{} | 显示器：{} 块 | 任务栏自动隐藏：{} | 全屏静默：{} | 远程/录屏画面可见：{}",
                snap.session_name,
                remote_tools_desc,
                snap.monitor_count,
                if snap.taskbar_autohide { "是" } else { "否" },
                if snap.auto_disable_fullscreen { "开启" } else { "关闭" },
                if snap.allow_screen_capture { "已开启" } else { "默认隔离" }
            ),
            action: None,
            manual_steps: "若后续需要用 ToDesk / 向日葵 / OBS 录制本程序动效，可在 config.toml 中设置 allow_screen_capture = true 并重新加载配置。".to_string(),
        }
    }
}

fn eval_security_and_uipi(snap: &EnvSnapshot) -> CheckItem {
    let sac_desc = match snap.smart_app_control_state {
        Some(1) => "强制拦截模式 (Enforce)",
        Some(2) => "评估模式 (Evaluation)",
        Some(0) => "已关闭 (Off)",
        _ => "未启用或不支持 (Win10/未知)",
    };

    if snap.smart_app_control_state == Some(1) {
        CheckItem {
            id: "security_and_uipi",
            name: "安全拦截、管理员权限与排查指引",
            status: CheckStatus::Warn,
            summary: "Windows 智能应用控制处于强制模式（无法自动关闭）".to_string(),
            detail: format!(
                "智能应用控制状态：{sac_desc}；当前权限：{}。\n在新装部分 Windows 11 系统上，若未购买商业签名，智能应用控制可能会拦截或限制部分窗口权限。",
                if snap.is_elevated { "管理员权限" } else { "标准用户权限" }
            ),
            action: Some(FixAction::OpenWindowsSecurity),
            manual_steps: "系统安全策略无法由普通软件一键更改：\n1. 请确认未从互联网下载标记锁定（可查看左侧「下载安全标记」条目解除锁定）。\n2. 点击下方「打开 Windows 安全中心 → 应用和浏览器控制 → 智能应用控制」查看当前策略状态。\n   （注意：微软设计为手动关闭智能应用控制后除非重置系统否则无法再开启，请自行权衡。）".to_string(),
        }
    } else if !snap.is_elevated {
        CheckItem {
            id: "security_and_uipi",
            name: "安全拦截、管理员权限与排查指引",
            status: CheckStatus::Ok,
            summary: format!("标准用户权限运行（智能应用控制：{sac_desc}）"),
            detail: format!(
                "当前以标准用户权限运行。\n1. 在普通软件（记事本、微信、浏览器、VS Code 普通模式）中无需管理员权限。\n2. 仅当您在「以管理员身份运行」的高权限窗口（如管理员 PowerShell、任务管理器、提权版编辑器）里打字时，受 Windows UIPI 安全隔离限制可能无法感知按键或读取光标。\n3. 如需在高权限软件中使用，请直接点击下方「以管理员身份重启」自动安全移交。"
            ),
            action: Some(FixAction::RelaunchAsAdmin),
            manual_steps: "若启动后仍未在某特定软件看到特效，请对照核对：\n1. 先打开「试打体验窗」确认基础动效正常。\n2. 将本程序加入 360安全卫士 / 火绒安全 / 电脑管家 信任白名单，避免全局键盘钩子被内核层静默拦截。\n3. 勿在开始菜单、锁屏等系统受保护层测试。".to_string(),
        }
    } else {
        CheckItem {
            id: "security_and_uipi",
            name: "安全拦截、管理员权限与排查指引",
            status: CheckStatus::Ok,
            summary: format!("已以管理员身份运行（智能应用控制：{sac_desc}）"),
            detail: format!(
                "当前进程已持有管理员令牌（已穿透 UIPI 权限隔离），智能应用控制状态：{sac_desc}。\n提示：既已处于管理员权限，若仍在某款软件里“完全看不到特效”，问题通常来自以下之一：\n1) 按键计数为 0：被第三方安全软件或网游反作弊驱动在内核层拦截了 WH_KEYBOARD_LL；\n2) 目标软件未暴露标准文本光标（如自绘 Canvas 网页/部分 IDE），请打开「按键捕获与动效实测流水线」核实实测计数；\n3) 通过远程桌面控制观看时，默认防截屏特性会使控制端看不见动画（见上方远程项一键开启）。"
            ),
            action: Some(FixAction::OpenWindowsSecurity),
            manual_steps: "1. 请先点击左侧「按键捕获与动效实测流水线」查看真实的 5 阶段计数与拦截原因。\n2. 若被第三方杀毒拦截，请将 letter_dance.exe 加入信任白名单，并暂时退出带驱动的网游反作弊程序后重试。".to_string(),
        }
    }
}

/// 格式化单条诊断项目的可读详情文本（严格使用 CRLF `\r\n` 适配 Win32 多行 EDIT 控件）。
pub fn format_item_detail(item: &CheckItem) -> String {
    let action_hint = match item.action {
        Some(act) => format!("可直接点击下方「{}」按钮处理。", act.label()),
        None => "此项无需自动操作（或无法由程序自动安装，请按下方手动步骤排查）。".to_string(),
    };
    let text = format!(
        "【检测项目】{}\n【当前状态】{} {}\n\n【情况说明】\n{}\n\n【自动修复】\n{}\n\n【如何处理 / 手动操作步骤】\n{}",
        item.name,
        item.status.tag(),
        item.summary,
        item.detail,
        action_hint,
        item.manual_steps
    );
    normalize_crlf(&text)
}

/// 生成可导出的完整纯文本诊断报告（不包含任何用户按键内容）。
pub fn format_full_report(report: &EnvReport, snap: &EnvSnapshot) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "================ LetterDance Windows 环境诊断报告 ================\n"
    ));
    out.push_str(&format!("{} \n", report.headline()));
    out.push_str(&format!("程序路径：{}\n", snap.exe_path));
    out.push_str(&format!("配置路径：{}\n", snap.config_path));
    out.push_str(&format!("系统版本：{}\n", format_os_string(snap)));
    out.push_str(&format!(
        "运行库策略：{}\n",
        if snap.crt_static_linked {
            "静态链接 (+crt-static)"
        } else {
            "动态链接 (依赖 VCRUNTIME140.dll)"
        }
    ));
    out.push_str(&format!(
        "运行参数：enabled={}, duration_ms={}, float_distance={:.1}, opacity={:.2}, auto_disable_fullscreen={}, allow_screen_capture={}, fallback_to_mouse={}, tier={}\n",
        snap.config_enabled,
        snap.duration_ms,
        snap.float_distance,
        snap.opacity,
        snap.auto_disable_fullscreen,
        snap.allow_screen_capture,
        snap.fallback_to_mouse,
        snap.performance_tier_name
    ));
    out.push_str(&format!(
        "5阶段流水线：物理按键={}, 注入按键={}, 定位收键={}, 触发批次={}, 渲染帧数={}, 渲染错误=0x{:08X} ({}次)\n",
        snap.physical_key_count,
        snap.injected_key_count,
        snap.pipeline.events_received,
        snap.pipeline.batches_emitted,
        snap.frames_rendered,
        snap.last_present_error,
        snap.present_errors
    ));
    out.push_str(&format!(
        "系统组件：COM={}, UIA={}, GetDC={}, 缺失DLL=[{}], 防截屏隔离={}, 远程工具=[{}]\n\n",
        snap.com_ready,
        snap.uia_ready,
        snap.screen_dc_ok,
        snap.missing_system_dlls.join(", "),
        snap.capture_excluded,
        snap.remote_control_tools.join(", ")
    ));

    for (idx, item) in report.items.iter().enumerate() {
        out.push_str(&format!(
            "--- [{}] ({}) {} {} ---\n摘要：{}\n{}\n操作指引：\n{}\n\n",
            idx + 1,
            item.id,
            item.status.tag(),
            item.name,
            item.summary,
            item.detail,
            item.manual_steps
        ));
    }

    normalize_crlf(&out)
}

fn normalize_crlf(input: &str) -> String {
    input.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// 采集当前运行机器上的实时环境信息。
pub fn collect_live_snapshot(
    config: &Arc<RwLock<Config>>,
    config_path: &Path,
    capture_excluded: bool,
) -> EnvSnapshot {
    let (os_major, os_minor, os_build) = query_rtl_os_version();
    let os_display_version = read_hklm_string(
        w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
        w!("DisplayVersion"),
    )
    .or_else(|| {
        read_hklm_string(
            w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
            w!("ReleaseId"),
        )
    })
    .unwrap_or_default();
    let os_ubr = read_hklm_dword(
        w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
        w!("UBR"),
    );

    let is_arm64_host = detect_arm64_host();
    let missing_system_dlls = probe_required_system_dlls();
    let crt_static_linked = cfg!(target_feature = "crt-static");
    let (vc_redist_installed, vc_redist_version) = query_vc_redist_x64();
    let vcruntime140_loadable = probe_dll_loadable(w!("vcruntime140.dll"));

    let cfg = config
        .read()
        .map(|g| g.clone())
        .unwrap_or_else(|_| Config::default());
    let performance_tier_name = match cfg.performance_tier {
        PerformanceTier::High => "High (120 FPS)".to_string(),
        PerformanceTier::Balanced => "Balanced (60 FPS)".to_string(),
        PerformanceTier::Eco => "Eco (30 FPS)".to_string(),
    };

    let exe_buf = std::env::current_exe().ok();
    let exe_path = exe_buf
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "letter_dance.exe".to_string());
    let has_zone_identifier = exe_buf
        .as_ref()
        .map(|p| zone_identifier_path(p).exists())
        .unwrap_or(false);

    // SAFETY: `GetSystemMetrics(SM_REMOTESESSION)` 与 `SM_CMONITORS` 为只读系统查询。
    let is_remote_session = unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0
        || std::env::var("SESSIONNAME")
            .map(|s| s.starts_with("RDP-") || s.starts_with("ICA-"))
            .unwrap_or(false);
    let session_name = std::env::var("SESSIONNAME").unwrap_or_else(|_| {
        if is_remote_session {
            "Remote".to_string()
        } else {
            "Console".to_string()
        }
    });
    let remote_control_tools = detect_remote_control_tools();
    let monitor_count = unsafe { GetSystemMetrics(SM_CMONITORS) }.max(1);
    let taskbar_autohide = detect_taskbar_autohide();
    let is_elevated = query_process_elevation();
    let smart_app_control_state = read_hklm_dword(
        w!(r"SYSTEM\CurrentControlSet\Control\CI\Policy"),
        w!("VerifiedAndReputablePolicyState"),
    );

    let screen_dc_ok = ScreenDcGuard::acquire().is_ok();
    let (com_ready, uia_ready) = if is_locator_init_finished() {
        (is_com_ready(), is_uia_ready())
    } else {
        probe_com_and_uia_fallback()
    };

    EnvSnapshot {
        os_major,
        os_minor,
        os_build,
        os_display_version,
        os_ubr,
        is_arm64_host,
        missing_system_dlls,
        crt_static_linked,
        vc_redist_installed,
        vc_redist_version,
        vcruntime140_loadable,
        config_enabled: cfg.enabled,
        duration_ms: cfg.duration_ms,
        float_distance: cfg.float_distance,
        opacity: cfg.opacity,
        auto_disable_fullscreen: cfg.auto_disable_fullscreen,
        allow_screen_capture: cfg.allow_screen_capture,
        fallback_to_mouse: cfg.fallback_to_mouse,
        performance_tier_name,
        physical_key_count: physical_key_event_count(),
        injected_key_count: injected_key_event_count(),
        pipeline: pipeline_diagnostics_snapshot(),
        frames_rendered: rendered_frame_count(),
        present_errors: present_error_count(),
        last_present_error: last_present_error_code(),
        com_ready,
        uia_ready,
        capture_excluded,
        screen_dc_ok,
        is_remote_session,
        session_name,
        remote_control_tools,
        has_zone_identifier,
        is_elevated,
        monitor_count,
        taskbar_autohide,
        smart_app_control_state,
        exe_path,
        config_path: config_path.display().to_string(),
    }
}

fn probe_required_system_dlls() -> Vec<String> {
    let required: [(&str, PCWSTR); 6] = [
        ("d2d1.dll", w!("d2d1.dll")),
        ("dwrite.dll", w!("dwrite.dll")),
        ("UIAutomationCore.dll", w!("UIAutomationCore.dll")),
        ("oleacc.dll", w!("oleacc.dll")),
        ("imm32.dll", w!("imm32.dll")),
        ("shcore.dll", w!("shcore.dll")),
    ];
    let mut missing = Vec::new();
    for (name, wide) in required {
        if !probe_dll_loadable(wide) {
            missing.push(name.to_string());
        }
    }
    missing
}

unsafe extern "system" fn enum_remote_tools_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: 仅查看可见顶层窗口所属进程的可执行文件名，不操作窗口状态或记录窗口标题。
    if !unsafe { IsWindowVisible(hwnd).as_bool() } {
        return BOOL(1);
    }
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return BOOL(1);
    }
    if let Ok(handle) = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        let owned = OwnedHandle(handle);
        if owned.is_valid() {
            let mut buf = [0u16; 260];
            let mut size = buf.len() as u32;
            if unsafe {
                QueryFullProcessImageNameW(
                    owned.0,
                    PROCESS_NAME_FORMAT(0),
                    PWSTR(buf.as_mut_ptr()),
                    &mut size,
                )
            }
            .is_ok()
            {
                let full = String::from_utf16_lossy(&buf[..size as usize]);
                let base = full.rsplit('\\').next().unwrap_or(&full).to_ascii_lowercase();
                let friendly = match base.as_str() {
                    "todesk.exe" => Some("ToDesk"),
                    "sunloginclient.exe" | "sunlogin.exe" | "oray.exe" => Some("向日葵远程"),
                    "teamviewer.exe" => Some("TeamViewer"),
                    "anydesk.exe" => Some("AnyDesk"),
                    "rustdesk.exe" => Some("RustDesk"),
                    "parsec.exe" => Some("Parsec"),
                    _ => None,
                };
                if let Some(label) = friendly {
                    let set = unsafe { &mut *(lparam.0 as *mut BTreeSet<String>) };
                    set.insert(label.to_string());
                }
            }
        }
    }
    BOOL(1)
}

fn detect_remote_control_tools() -> Vec<String> {
    let mut found = BTreeSet::<String>::new();
    let ptr = &mut found as *mut BTreeSet<String> as isize;
    // SAFETY: `found` 在枚举完成前全程存活于当前栈帧。
    unsafe {
        let _ = EnumWindows(Some(enum_remote_tools_proc), LPARAM(ptr));
    }
    found.into_iter().collect()
}

#[repr(C)]
struct RtlOsVersionInfoW {
    dw_os_version_info_size: u32,
    dw_major_version: u32,
    dw_minor_version: u32,
    dw_build_number: u32,
    dw_platform_id: u32,
    sz_csd_version: [u16; 128],
}

impl Default for RtlOsVersionInfoW {
    fn default() -> Self {
        Self {
            dw_os_version_info_size: std::mem::size_of::<Self>() as u32,
            dw_major_version: 0,
            dw_minor_version: 0,
            dw_build_number: 0,
            dw_platform_id: 0,
            sz_csd_version: [0; 128],
        }
    }
}

fn query_rtl_os_version() -> (u32, u32, u32) {
    // SAFETY: 动态解析 `ntdll.dll!RtlGetVersion`，不受兼容性清单限制，返回真实 Windows 内核版本与 Build。
    unsafe {
        if let Ok(ntdll) = GetModuleHandleW(w!("ntdll.dll")) {
            if let Some(proc_addr) = GetProcAddress(ntdll, s!("RtlGetVersion")) {
                let rtl_get_version: unsafe extern "system" fn(*mut RtlOsVersionInfoW) -> i32 =
                    std::mem::transmute(proc_addr);
                let mut info = RtlOsVersionInfoW::default();
                if rtl_get_version(&mut info) == 0 {
                    return (
                        info.dw_major_version,
                        info.dw_minor_version,
                        info.dw_build_number,
                    );
                }
            }
        }
    }
    (0, 0, 0)
}

fn detect_arm64_host() -> bool {
    const IMAGE_FILE_MACHINE_ARM64: u16 = 0xAA64;
    // SAFETY: 动态解析 `kernel32.dll!IsWow64Process2`（Win10 1511+），检查底层宿主机 CPU 架构是否为 ARM64。
    unsafe {
        if let Ok(k32) = GetModuleHandleW(w!("kernel32.dll")) {
            if let Some(proc_addr) = GetProcAddress(k32, s!("IsWow64Process2")) {
                let is_wow64_2: unsafe extern "system" fn(HANDLE, *mut u16, *mut u16) -> i32 =
                    std::mem::transmute(proc_addr);
                let mut process_machine: u16 = 0;
                let mut native_machine: u16 = 0;
                if is_wow64_2(
                    GetCurrentProcess(),
                    &mut process_machine,
                    &mut native_machine,
                ) != 0
                {
                    return native_machine == IMAGE_FILE_MACHINE_ARM64;
                }
            }
        }
    }
    false
}

struct OwnedLibrary(HMODULE);

impl Drop for OwnedLibrary {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            // SAFETY: 仅卸载本结构体通过 `LoadLibraryW` 加载成功的模块句柄。
            unsafe {
                let _ = FreeLibrary(self.0);
            }
        }
    }
}

fn probe_dll_loadable(name: PCWSTR) -> bool {
    // SAFETY: 尝试加载指定系统 DLL 并通过 `OwnedLibrary` 立即配对释放。
    match unsafe { LoadLibraryW(name) } {
        Ok(hmod) if !hmod.is_invalid() && !hmod.0.is_null() => {
            let _guard = OwnedLibrary(hmod);
            true
        }
        _ => false,
    }
}

fn open_hklm_readonly(subkey: PCWSTR) -> Option<OwnedRegKey> {
    let mut hkey = HKEY::default();
    // SAFETY: 只读打开 `HKLM` 子键，由 `OwnedRegKey` RAII 关闭。
    let err = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey, 0, KEY_READ, &mut hkey) };
    if err.is_ok() {
        Some(OwnedRegKey(hkey))
    } else {
        None
    }
}

fn read_hklm_dword(subkey: PCWSTR, value_name: PCWSTR) -> Option<u32> {
    let key = open_hklm_readonly(subkey)?;
    let mut val_type = REG_VALUE_TYPE::default();
    let mut val: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: 传入精确 `u32` 缓冲和大小查询 `REG_DWORD`。
    let err = unsafe {
        RegQueryValueExW(
            key.0,
            value_name,
            None,
            Some(&mut val_type),
            Some(&mut val as *mut u32 as *mut u8),
            Some(&mut size),
        )
    };
    if err.is_ok() && val_type == REG_DWORD && size == 4 {
        Some(val)
    } else {
        None
    }
}

fn read_hklm_string(subkey: PCWSTR, value_name: PCWSTR) -> Option<String> {
    let key = open_hklm_readonly(subkey)?;
    let mut val_type = REG_VALUE_TYPE::default();
    let mut size: u32 = 0;
    // SAFETY: 第一次调用查询字符串所需的字节大小。
    let err1 = unsafe {
        RegQueryValueExW(
            key.0,
            value_name,
            None,
            Some(&mut val_type),
            None,
            Some(&mut size),
        )
    };
    if err1.is_err() || val_type != REG_SZ || size < 2 || size > 4096 {
        return None;
    }

    let word_len = (size as usize).div_ceil(2);
    let mut buf = vec![0u16; word_len];
    let mut actual_size = (word_len * 2) as u32;
    // SAFETY: `buf` 字节容量足以容纳 `size` 字节；查询后按实际读取字长截断 NUL 终止符。
    let err2 = unsafe {
        RegQueryValueExW(
            key.0,
            value_name,
            None,
            Some(&mut val_type),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut actual_size),
        )
    };
    if err2.is_err() || val_type != REG_SZ {
        return None;
    }
    let valid_words = ((actual_size as usize) / 2).min(buf.len());
    let end = buf[..valid_words]
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(valid_words);
    Some(String::from_utf16_lossy(&buf[..end]))
}

fn query_vc_redist_x64() -> (bool, Option<String>) {
    let subkey = w!(r"SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64");
    let installed = read_hklm_dword(subkey, w!("Installed")) == Some(1);
    if !installed {
        return (false, None);
    }
    let major = read_hklm_dword(subkey, w!("Major"));
    let minor = read_hklm_dword(subkey, w!("Minor"));
    let bld = read_hklm_dword(subkey, w!("Bld"));
    let version = match (major, minor, bld) {
        (Some(ma), Some(mi), Some(b)) => Some(format!("v{ma}.{mi}.{b}")),
        _ => read_hklm_string(subkey, w!("Version")),
    };
    (true, version)
}

fn query_process_elevation() -> bool {
    let mut raw_token = HANDLE::default();
    // SAFETY: 只读查询当前进程访问令牌，并交由 `OwnedHandle` 保证 `CloseHandle`。
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) }.is_err() {
        return false;
    }
    let token = OwnedHandle(raw_token);
    let mut elevation = TOKEN_ELEVATION::default();
    let mut ret_len: u32 = 0;
    // SAFETY: `elevation` 与 `size_of::<TOKEN_ELEVATION>()` 完全匹配。
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
    }
    .is_ok();
    ok && elevation.TokenIsElevated != 0
}

fn detect_taskbar_autohide() -> bool {
    let mut abd = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        ..Default::default()
    };
    // SAFETY: 只读查询任务栏状态标志位 (`ABS_AUTOHIDE`)。
    let state = unsafe { SHAppBarMessage(ABM_GETSTATE, &mut abd) };
    (state & (ABS_AUTOHIDE as usize)) != 0
}

fn zone_identifier_path(exe: &Path) -> PathBuf {
    let mut os = exe.as_os_str().to_os_string();
    os.push(":Zone.Identifier");
    PathBuf::from(os)
}

fn probe_com_and_uia_fallback() -> (bool, bool) {
    let Ok(_guard) = ComGuard::init(COINIT_APARTMENTTHREADED) else {
        return (false, false);
    };
    // SAFETY: 当前线程已由 `ComGuard` 保证 COM 初始化，只读探测 `CUIAutomation` 是否可创建。
    let uia_ok =
        unsafe { CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
            .is_ok();
    (true, uia_ok)
}

/// 构造传给 `cmd.exe` 的 `winget` 安装参数，保留完整 `winget.exe` 路径引号并显式指定 `--source winget`。
pub(crate) fn build_winget_install_cmd_args(winget_path: &Path) -> String {
    format!(
        "/k \"\"{}\" install --id Microsoft.VCRedist.2015+.x64 --source winget --exact --accept-source-agreements --accept-package-agreements\"",
        winget_path.display()
    )
}

/// 在可执行文件同级或仓库上级 `scripts\` 目录中查找 `check-env.ps1`。
pub fn find_bundled_check_script(exe_path: &Path) -> Option<PathBuf> {
    let exe_dir = exe_path.parent()?;
    let direct = exe_dir.join("check-env.ps1");
    if direct.is_file() {
        return Some(direct);
    }
    let mut cur = Some(exe_dir);
    for _ in 0..4 {
        if let Some(dir) = cur {
            let candidate = dir.join("scripts").join("check-env.ps1");
            if candidate.is_file() {
                return Some(candidate);
            }
            cur = dir.parent();
        }
    }
    None
}

fn find_winget_exe() -> Option<PathBuf> {
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let candidate = PathBuf::from(local_app)
            .join("Microsoft")
            .join("WindowsApps")
            .join("winget.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("winget.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn shell_execute_ok(verb: PCWSTR, file: &str, args: Option<&str>) -> bool {
    let file_h = HSTRING::from(file);
    let args_h = args.map(HSTRING::from);
    let args_param = args_h
        .as_ref()
        .map(|h| PCWSTR(h.as_ptr()))
        .unwrap_or_else(PCWSTR::null);
    // SAFETY: 仅对用户主动点击的一键操作按钮调用 `ShellExecuteW`，返回值 > 32 代表启动成功。
    let res = unsafe {
        ShellExecuteW(
            None,
            verb,
            &file_h,
            args_param,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    (res.0 as isize) > 32
}

struct FixOutcome {
    message: String,
    should_refresh: bool,
}

fn apply_in_memory_and_persist_config_fix(
    action: FixAction,
    config: &Arc<RwLock<Config>>,
    config_path: &Path,
    enabled_flag: &Arc<AtomicBool>,
) -> Option<Result<&'static str, String>> {
    match action {
        FixAction::EnableEffects => {
            let save_res = if let Ok(mut guard) = config.write() {
                guard.enabled = true;
                guard.save_to(config_path).map_err(|e| e.to_string())
            } else {
                return Some(Err("配置锁异常".to_string()));
            };
            // 无论磁盘是否只读，必须同步打开 `enabled_flag` 以确保钩子立即恢复采集按键。
            enabled_flag.store(true, Ordering::Release);
            Some(
                save_res
                    .map(|()| "已开启打字动效并写入配置，现在可直接在记事本敲字测试！")
                    .map_err(|e| format!("已在本次运行中启用动效（写入配置文件失败: {e}）")),
            )
        }
        FixAction::ApplyVisiblePreset => {
            let save_res = if let Ok(mut guard) = config.write() {
                guard.enabled = true;
                guard.duration_ms = 360;
                guard.float_distance = 14.0;
                guard.opacity = 1.0;
                guard.save_to(config_path).map_err(|e| e.to_string())
            } else {
                return Some(Err("配置锁异常".to_string()));
            };
            enabled_flag.store(true, Ordering::Release);
            Some(
                save_res
                    .map(|()| "已应用清晰可见参数 (360ms / 14.0px) 并保存生效！")
                    .map_err(|e| format!("已在内存中应用 360ms / 14.0px（写入配置失败: {e}）")),
            )
        }
        FixAction::DisableFullscreenAutoPause => {
            let save_res = if let Ok(mut guard) = config.write() {
                guard.auto_disable_fullscreen = false;
                guard.save_to(config_path).map_err(|e| e.to_string())
            } else {
                return Some(Err("配置锁异常".to_string()));
            };
            Some(
                save_res
                    .map(|()| "已关闭全屏自动静默，请切回目标窗口或打开试打体验窗打字验证。")
                    .map_err(|e| format!("已在内存中关闭全屏静默（写入配置失败: {e}）")),
            )
        }
        FixAction::EnableMouseFallback => {
            let save_res = if let Ok(mut guard) = config.write() {
                guard.fallback_to_mouse = true;
                guard.save_to(config_path).map_err(|e| e.to_string())
            } else {
                return Some(Err("配置锁异常".to_string()));
            };
            Some(
                save_res
                    .map(|()| "已开启特殊软件鼠标位置兜底！将鼠标停在输入框附近打字即可触发动效。")
                    .map_err(|e| format!("已在内存中开启鼠标兜底（写入配置失败: {e}）")),
            )
        }
        FixAction::ToggleScreenCaptureVisibility => {
            let save_res = if let Ok(mut guard) = config.write() {
                guard.allow_screen_capture = true;
                guard.save_to(config_path).map_err(|e| e.to_string())
            } else {
                return Some(Err("配置锁异常".to_string()));
            };
            Some(
                save_res
                    .map(|()| "已允许远程协助与录屏画面显示动效（WDA_NONE 已切换生效）！")
                    .map_err(|e| format!("已在内存中允许远程显示（写入配置失败: {e}）")),
            )
        }
        _ => None,
    }
}

fn post_sync_ui_state(control_hwnd: HWND) {
    if !control_hwnd.0.is_null() {
        // SAFETY: 异步通知主循环按最新内存 `Config` 刷新托盘图标、设置窗与自检窗（不重新读旧磁盘覆盖内存修复）。
        unsafe {
            let _ = PostMessageW(
                control_hwnd,
                WM_COMMAND,
                WPARAM(CMD_SYNC_UI_STATE as usize),
                LPARAM(0),
            );
        }
    }
}

fn execute_fix_action(
    action: FixAction,
    config: &Arc<RwLock<Config>>,
    config_path: &Path,
    enabled_flag: &Arc<AtomicBool>,
    control_hwnd: HWND,
) -> FixOutcome {
    if let Some(res) =
        apply_in_memory_and_persist_config_fix(action, config, config_path, enabled_flag)
    {
        post_sync_ui_state(control_hwnd);
        let msg = match res {
            Ok(s) => s.to_string(),
            Err(s) => s,
        };
        return FixOutcome {
            message: msg,
            should_refresh: true,
        };
    }

    match action {
        FixAction::InstallVcRedist => {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(script) = find_bundled_check_script(&exe) {
                    let args = format!(
                        "-NoProfile -ExecutionPolicy Bypass -File \"{}\" -Install",
                        script.display()
                    );
                    if shell_execute_ok(w!("open"), "powershell.exe", Some(&args)) {
                        return FixOutcome {
                            message: "已启动 PowerShell 检查与安装脚本，请按窗口提示完成后点「重新检测」。".to_string(),
                            should_refresh: false,
                        };
                    }
                }
            }
            if let Some(winget_path) = find_winget_exe() {
                let cmd_args = build_winget_install_cmd_args(&winget_path);
                if shell_execute_ok(w!("open"), "cmd.exe", Some(&cmd_args)) {
                    return FixOutcome {
                        message: "已打开 winget 安装终端，安装完成后请点击「重新检测」。".to_string(),
                        should_refresh: false,
                    };
                }
            }
            if shell_execute_ok(w!("open"), VC_REDIST_URL, None) {
                return FixOutcome {
                    message: "已在默认浏览器打开微软官方 VC++ 运行库下载链接，安装后点「重新检测」。".to_string(),
                    should_refresh: false,
                };
            }
            FixOutcome {
                message: format!("无法自动调起安装器，请手动下载：{VC_REDIST_URL}"),
                should_refresh: false,
            }
        }
        FixAction::UnblockExe => {
            let Ok(exe) = std::env::current_exe() else {
                return FixOutcome {
                    message: "无法获取当前可执行文件路径。".to_string(),
                    should_refresh: false,
                };
            };
            let ads = zone_identifier_path(&exe);
            if !ads.exists() {
                return FixOutcome {
                    message: "未检测到锁定标记，当前已是未锁定状态。".to_string(),
                    should_refresh: true,
                };
            }
            match std::fs::remove_file(&ads) {
                Ok(()) => FixOutcome {
                    message: "已成功移除下载安全锁定标记 (Zone.Identifier)！".to_string(),
                    should_refresh: true,
                },
                Err(e) => FixOutcome {
                    message: format!("自动清除失败 ({e})，请右键 exe 属性勾选“解除锁定”。"),
                    should_refresh: false,
                },
            }
        }
        FixAction::EnableEffects
        | FixAction::ApplyVisiblePreset
        | FixAction::DisableFullscreenAutoPause
        | FixAction::EnableMouseFallback
        | FixAction::ToggleScreenCaptureVisibility => unreachable!(),
        FixAction::RelaunchAsAdmin => {
            let Ok(exe) = std::env::current_exe() else {
                return FixOutcome {
                    message: "无法获取当前可执行文件路径。".to_string(),
                    should_refresh: false,
                };
            };
            // SAFETY: 获取当前 PID 传给提权新实例 `--wait-pid` 并附带 `--open-diag`，确保提权后直接看到最新诊断结果。
            let pid = unsafe { GetCurrentProcessId() };
            let args = format!("--wait-pid {pid} --open-diag");
            let exe_str = exe.display().to_string();
            if shell_execute_ok(w!("runas"), &exe_str, Some(&args)) {
                // SAFETY: 提权新进程已拉起，异步请求当前实例退出释放互斥锁。
                unsafe {
                    let _ = PostMessageW(
                        control_hwnd,
                        WM_COMMAND,
                        WPARAM(CMD_EXIT as usize),
                        LPARAM(0),
                    );
                }
                FixOutcome {
                    message: "正在关闭当前普通实例并切换到管理员权限实例…".to_string(),
                    should_refresh: false,
                }
            } else {
                FixOutcome {
                    message: "未能以管理员身份启动（可能取消了 UAC 授权或被策略限制），当前实例继续运行。".to_string(),
                    should_refresh: false,
                }
            }
        }
        FixAction::OpenWindowsUpdate => {
            if shell_execute_ok(w!("open"), "ms-settings:windowsupdate", None) {
                FixOutcome {
                    message: "已打开“Windows 更新”设置页。".to_string(),
                    should_refresh: false,
                }
            } else {
                FixOutcome {
                    message: "无法自动打开设置页，请手动按 Win+I → Windows 更新。".to_string(),
                    should_refresh: false,
                }
            }
        }
        FixAction::OpenWindowsSecurity => {
            if shell_execute_ok(w!("open"), "windowsdefender://appbrowser", None)
                || shell_execute_ok(w!("open"), "ms-settings:windowsdefender", None)
            {
                FixOutcome {
                    message: "已打开“Windows 安全中心”。".to_string(),
                    should_refresh: false,
                }
            } else {
                FixOutcome {
                    message: "无法自动打开，请从开始菜单打开「Windows 安全中心」。".to_string(),
                    should_refresh: false,
                }
            }
        }
        FixAction::OpenSettings => {
            // SAFETY: 异步投递 `CMD_OPEN_PLAYGROUND` 交由主控窗口打开试打体验窗并将光标直接置于试打框。
            unsafe {
                let _ = PostMessageW(
                    control_hwnd,
                    WM_COMMAND,
                    WPARAM(CMD_OPEN_PLAYGROUND as usize),
                    LPARAM(0),
                );
            }
            FixOutcome {
                message: "已打开试打体验窗，可直接打字并观察动效，随后点「重新检测」。".to_string(),
                should_refresh: false,
            }
        }
    }
}

struct EnvCheckWindowState {
    hwnd: HWND,
    _font: OwnedFont,
    headline: HWND,
    list: HWND,
    detail_edit: HWND,
    status_label: HWND,
    btn_action: HWND,
    btn_export: HWND,
    btn_refresh: HWND,
    btn_close: HWND,
    config: Arc<RwLock<Config>>,
    config_path: PathBuf,
    enabled_flag: Arc<AtomicBool>,
    control_hwnd: HWND,
    capture_excluded: bool,
    last_snap: EnvSnapshot,
    last_report: EnvReport,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct EnvCheckLayout {
    pub client_w: i32,
    pub client_h: i32,
    pub font_px: i32,
    pub headline: (i32, i32, i32, i32),
    pub list: (i32, i32, i32, i32),
    pub detail: (i32, i32, i32, i32),
    pub status: (i32, i32, i32, i32),
    pub btn_action: (i32, i32, i32, i32),
    pub btn_export: (i32, i32, i32, i32),
    pub btn_refresh: (i32, i32, i32, i32),
    pub btn_close: (i32, i32, i32, i32),
}

pub(crate) fn compute_env_check_layout(dpi: u32) -> EnvCheckLayout {
    let s = dpi.max(96) as f32 / 96.0;
    let px = |logical: i32| -> i32 { (logical as f32 * s).round() as i32 };
    let btn_y = px(446);
    let btn_h = px(34);
    EnvCheckLayout {
        client_w: px(660),
        client_h: px(500),
        font_px: px(14),
        headline: (px(16), px(12), px(628), px(24)),
        list: (px(16), px(42), px(236), px(362)),
        detail: (px(264), px(42), px(380), px(362)),
        status: (px(16), px(412), px(628), px(24)),
        btn_action: (px(16), btn_y, px(228), btn_h),
        btn_export: (px(342), btn_y, px(96), btn_h),
        btn_refresh: (px(448), btn_y, px(96), btn_h),
        btn_close: (px(554), btn_y, px(90), btn_h),
    }
}

fn create_ui_font(font_px: i32) -> OwnedFont {
    // SAFETY: 创建自适应 DPI 字体，生命周期由 `OwnedFont` 管理。
    let hfont = unsafe {
        CreateFontW(
            -font_px.max(10),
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
    OwnedFont(hfont)
}

thread_local! {
    static ENV_CHECK_STATE: RefCell<Option<EnvCheckWindowState>> = const { RefCell::new(None) };
    static ENV_CONTROLS_INIT: RefCell<bool> = const { RefCell::new(false) };
}

/// 环境自检窗口生命周期管理器（由主线程 `AppContext` 持有）。
pub struct EnvCheckWindowManager;

impl EnvCheckWindowManager {
    pub fn new() -> Self {
        Self
    }

    pub fn update_config_path(&self, path: PathBuf) {
        ENV_CHECK_STATE.with(|slot| {
            if let Some(ref mut st) = *slot.borrow_mut() {
                st.config_path = path;
            }
        });
    }

    pub fn sync_capture_excluded(&self, excluded: bool) {
        ENV_CHECK_STATE.with(|slot| {
            if let Some(ref mut st) = *slot.borrow_mut() {
                st.capture_excluded = excluded;
            }
        });
    }

    /// 外部通过热键、托盘菜单切换动效或重新加载配置时，若自检窗已打开则即时刷新检测状态。
    pub fn sync_from_config(&self) {
        refresh_global_env_check_window(true, None);
    }

    pub fn active_hwnd(&self) -> Option<HWND> {
        let existing = ENV_CHECK_STATE.with(|slot| slot.borrow().as_ref().map(|s| s.hwnd));
        existing.filter(|&hwnd| {
            // SAFETY: 检查本线程持有的环境自检窗口句柄是否仍有效。
            unsafe { IsWindow(hwnd).as_bool() }
        })
    }

    pub fn close(&self) {
        let hwnd_opt = ENV_CHECK_STATE.with(|slot| slot.borrow().as_ref().map(|s| s.hwnd));
        if let Some(hwnd) = hwnd_opt {
            // SAFETY: 若窗口有效则销毁，触发 `WM_NCDESTROY` 自动回收字体与状态。
            unsafe {
                if IsWindow(hwnd).as_bool() {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
    }
}

impl Drop for EnvCheckWindowManager {
    fn drop(&mut self) {
        self.close();
    }
}

/// 打开或置前「环境自检与修复」窗口，并立即刷新一次实时检测状态。
/// 注意：调用方必须确保此时未持有 `AppContext` 的 `RefCell` 借用。
pub fn open_or_focus_env_check(
    config: Arc<RwLock<Config>>,
    config_path: PathBuf,
    enabled_flag: Arc<AtomicBool>,
    control_hwnd: HWND,
    capture_excluded: bool,
) {
    let existing = ENV_CHECK_STATE
        .with(|slot| slot.borrow().as_ref().map(|s| s.hwnd))
        .filter(|&hwnd| {
            // SAFETY: 检查窗口句柄是否仍有效。
            unsafe { IsWindow(hwnd).as_bool() }
        });

    if let Some(hwnd) = existing {
        ENV_CHECK_STATE.with(|slot| {
            if let Some(ref mut st) = *slot.borrow_mut() {
                st.config = Arc::clone(&config);
                st.config_path = config_path;
                st.enabled_flag = enabled_flag;
                st.control_hwnd = control_hwnd;
                st.capture_excluded = capture_excluded;
            }
        });
        refresh_global_env_check_window(false, None);
        // SAFETY: 恢复并置前已有诊断窗口（保持非置顶，确保打开试打体验窗或字母浮层时不被遮挡）。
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
        }
        return;
    }

    ensure_common_controls_initialized();
    if let Ok(mut state) = create_env_check_window(
        config,
        config_path,
        enabled_flag,
        control_hwnd,
        capture_excluded,
    ) {
        let hwnd = state.hwnd;
        let list_hwnd = state.list;
        refresh_window_diagnostics(&mut state, None);
        ENV_CHECK_STATE.with(|slot| {
            *slot.borrow_mut() = Some(state);
        });
        // SAFETY: 显示诊断窗口并将键盘焦点放到左侧检测列表，保持非置顶以便切换到试打体验窗或记事本。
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
            let _ = SetFocus(list_hwnd);
        }
    }
}

fn ensure_common_controls_initialized() {
    ENV_CONTROLS_INIT.with(|flag| {
        if *flag.borrow() {
            return;
        }
        let icex = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_BAR_CLASSES | ICC_STANDARD_CLASSES,
        };
        // SAFETY: 初始化系统标准控件类。
        unsafe {
            let _ = InitCommonControlsEx(&icex);
        }
        *flag.borrow_mut() = true;
    });
}

fn create_env_check_window(
    config: Arc<RwLock<Config>>,
    config_path: PathBuf,
    enabled_flag: Arc<AtomicBool>,
    control_hwnd: HWND,
    capture_excluded: bool,
) -> windows::core::Result<EnvCheckWindowState> {
    let hinstance = current_module_instance();

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(env_check_wnd_proc),
        hInstance: hinstance,
        hIcon: load_app_icon(hinstance, false),
        hIconSm: load_app_icon(hinstance, true),
        hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as *mut _),
        lpszClassName: ENV_CHECK_CLASS_NAME,
        ..Default::default()
    };
    // SAFETY: 注册本进程环境自检窗口类。
    unsafe {
        let _ = RegisterClassExW(&wc);
    }

    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU;
    let ex_style = WS_EX_WINDOWEDGE;
    let (center_x, center_y) = get_active_monitor_center();

    // SAFETY: 创建原生诊断小窗，随后根据 Per-Monitor DPI 精调客户区尺寸。
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            ENV_CHECK_CLASS_NAME,
            w!("LetterDance 运行状态与故障诊断"),
            style,
            center_x - 330,
            center_y - 250,
            660,
            500,
            None,
            None,
            hinstance,
            None,
        )?
    };

    // SAFETY: 查询目标显示器精确 DPI 进行等比布局。
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let lay = compute_env_check_layout(dpi);

    let mut win_rect = RECT {
        left: 0,
        top: 0,
        right: lay.client_w,
        bottom: lay.client_h,
    };
    // SAFETY: 按窗口所在显示器 DPI 计算包含边框与标题栏的实际像素尺寸。
    unsafe {
        let _ = AdjustWindowRectExForDpi(&mut win_rect, style, false, ex_style, dpi);
        let outer_w = win_rect.right - win_rect.left;
        let outer_h = win_rect.bottom - win_rect.top;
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

    let font = create_ui_font(lay.font_px);

    let headline = create_static(
        hwnd,
        font.hfont(),
        lay.headline.0,
        lay.headline.1,
        lay.headline.2,
        lay.headline.3,
        IDC_ENV_HEADLINE,
        "正在检测运行环境…",
    )?;

    // SAFETY: 创建左侧检测条目 LISTBOX 子控件。
    let list = unsafe {
        CreateWindowExW(
            Default::default(),
            w!("LISTBOX"),
            w!(""),
            WS_CHILD
                | WS_VISIBLE
                | WS_TABSTOP
                | WS_BORDER
                | WS_VSCROLL
                | WINDOW_STYLE((LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32),
            lay.list.0,
            lay.list.1,
            lay.list.2,
            lay.list.3,
            hwnd,
            HMENU(IDC_ENV_LIST as *mut _),
            hinstance,
            None,
        )?
    };
    apply_font(list, font.hfont());

    // SAFETY: 创建右侧多行只读详情 EDIT 子控件。
    let detail_edit = unsafe {
        CreateWindowExW(
            Default::default(),
            w!("EDIT"),
            w!(""),
            WS_CHILD
                | WS_VISIBLE
                | WS_TABSTOP
                | WS_BORDER
                | WS_VSCROLL
                | WINDOW_STYLE((ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32),
            lay.detail.0,
            lay.detail.1,
            lay.detail.2,
            lay.detail.3,
            hwnd,
            HMENU(IDC_ENV_DETAIL as *mut _),
            hinstance,
            None,
        )?
    };
    apply_font(detail_edit, font.hfont());

    let status_label = create_static(
        hwnd,
        font.hfont(),
        lay.status.0,
        lay.status.1,
        lay.status.2,
        lay.status.3,
        IDC_ENV_STATUS_MSG,
        "提示：选中左侧任意条目，下方将启用对应的一键处理按钮或显示手动指引。",
    )?;

    let btn_action = create_button(
        hwnd,
        font.hfont(),
        lay.btn_action.0,
        lay.btn_action.1,
        lay.btn_action.2,
        lay.btn_action.3,
        IDC_ENV_BTN_ACTION,
        "无需操作",
    )?;
    let btn_export = create_button(
        hwnd,
        font.hfont(),
        lay.btn_export.0,
        lay.btn_export.1,
        lay.btn_export.2,
        lay.btn_export.3,
        IDC_ENV_BTN_EXPORT,
        "导出报告",
    )?;
    let btn_refresh = create_button(
        hwnd,
        font.hfont(),
        lay.btn_refresh.0,
        lay.btn_refresh.1,
        lay.btn_refresh.2,
        lay.btn_refresh.3,
        IDC_ENV_BTN_REFRESH,
        "重新检测",
    )?;
    let btn_close = create_button(
        hwnd,
        font.hfont(),
        lay.btn_close.0,
        lay.btn_close.1,
        lay.btn_close.2,
        lay.btn_close.3,
        IDC_ENV_BTN_CLOSE,
        "关闭",
    )?;

    let snap = collect_live_snapshot(&config, &config_path, capture_excluded);
    let report = evaluate_environment(&snap);

    Ok(EnvCheckWindowState {
        hwnd,
        _font: font,
        headline,
        list,
        detail_edit,
        status_label,
        btn_action,
        btn_export,
        btn_refresh,
        btn_close,
        config,
        config_path,
        enabled_flag,
        control_hwnd,
        capture_excluded,
        last_snap: snap,
        last_report: report,
    })
}

fn create_static(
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
    // SAFETY: 创建静态文本子控件，父窗口销毁时自动销毁。
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            w!("STATIC"),
            &h_text,
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(SS_LEFT_STYLE),
            x,
            y,
            w,
            h,
            parent,
            HMENU(id as *mut _),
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
    // SAFETY: 创建标准推送按钮子控件。
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            &h_text,
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            x,
            y,
            w,
            h,
            parent,
            HMENU(id as *mut _),
            hinstance,
            None,
        )?
    };
    apply_font(hwnd, hfont);
    Ok(hwnd)
}

fn apply_font(hwnd: HWND, hfont: windows::Win32::Graphics::Gdi::HFONT) {
    // SAFETY: 向子控件应用由 `EnvCheckWindowState::_font` 持有的有效字体句柄。
    unsafe {
        let _ = SendMessageW(hwnd, WM_SETFONT, WPARAM(hfont.0 as usize), LPARAM(1));
    }
}

fn set_ctrl_text(hwnd: HWND, text: &str) {
    let h_text = HSTRING::from(text);
    // SAFETY: 更新已有子控件文本内容。
    unsafe {
        let _ = SetWindowTextW(hwnd, &h_text);
    }
}

fn get_active_monitor_center() -> (i32, i32) {
    let mut pt = POINT::default();
    // SAFETY: 读取当前鼠标位置确定所在显示器。
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let hmon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: 获取显示器工作区居中弹出窗口。
    if unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
        let rc = mi.rcWork;
        ((rc.left + rc.right) / 2, (rc.top + rc.bottom) / 2)
    } else {
        (640, 400)
    }
}

#[derive(Clone, Copy)]
struct EnvCheckWidgets {
    headline: HWND,
    list: HWND,
    detail_edit: HWND,
    status_label: HWND,
    btn_action: HWND,
}

impl EnvCheckWindowState {
    fn widgets(&self) -> EnvCheckWidgets {
        EnvCheckWidgets {
            headline: self.headline,
            list: self.list,
            detail_edit: self.detail_edit,
            status_label: self.status_label,
            btn_action: self.btn_action,
        }
    }
}

fn read_listbox_selection(list_hwnd: HWND, item_count: usize) -> usize {
    // SAFETY: 读取 `LISTBOX` 当前选中项索引。
    let idx = unsafe { SendMessageW(list_hwnd, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0 };
    if idx >= 0 && (idx as usize) < item_count {
        idx as usize
    } else {
        0
    }
}

fn apply_report_to_widgets(w: EnvCheckWidgets, report: &EnvReport, sel: usize) {
    set_ctrl_text(w.headline, &report.headline());

    // SAFETY: 清空并重新填充检测项 ListBox（调用期间不持有任何 `RefCell` 借用）。
    unsafe {
        let _ = SendMessageW(w.list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
        for item in &report.items {
            let label = HSTRING::from(format!("{} {}", item.status.tag(), item.name));
            let _ = SendMessageW(
                w.list,
                LB_ADDSTRING,
                WPARAM(0),
                LPARAM(label.as_ptr() as isize),
            );
        }
        let _ = SendMessageW(w.list, LB_SETCURSEL, WPARAM(sel), LPARAM(0));
    }

    if let Some(item) = report.items.get(sel) {
        apply_item_detail_to_widgets(w.detail_edit, w.btn_action, item);
    }
}

fn apply_item_detail_to_widgets(detail_edit: HWND, btn_action: HWND, item: &CheckItem) {
    set_ctrl_text(detail_edit, &format_item_detail(item));

    match item.action {
        Some(act) => {
            set_ctrl_text(btn_action, act.label());
            // SAFETY: 启用一键处理按钮。
            unsafe {
                let _ = EnableWindow(btn_action, true);
            }
        }
        None => {
            set_ctrl_text(btn_action, "此项无需自动修复");
            // SAFETY: 当前项目无自动操作按钮时禁用按钮，引导看右侧手动排查步骤。
            unsafe {
                let _ = EnableWindow(btn_action, false);
            }
        }
    }
}

/// 在初始化阶段（尚未放入 `ENV_CHECK_STATE` 前）同步填充控件。
fn refresh_window_diagnostics(st: &mut EnvCheckWindowState, preferred_index: Option<usize>) {
    let snap = collect_live_snapshot(&st.config, &st.config_path, st.capture_excluded);
    let report = evaluate_environment(&snap);
    let sel = preferred_index
        .filter(|&i| i < report.items.len())
        .unwrap_or_else(|| report.recommended_selection());
    let widgets = st.widgets();
    st.last_snap = snap;
    st.last_report = report.clone();
    apply_report_to_widgets(widgets, &report, sel);
}

/// 在窗口存活期间安全刷新检测状态：所有 Win32 控件消息均在释放 `ENV_CHECK_STATE` 借用之后发送，
/// 彻底杜绝 `SetWindowTextW` 同步触发 `WM_CTLCOLORSTATIC` 等回调引起的 `RefCell` 重入崩溃。
fn refresh_global_env_check_window(preserve_selection: bool, status_override: Option<&str>) {
    let params = ENV_CHECK_STATE.with(|slot| {
        let guard = slot.borrow();
        let st = guard.as_ref()?;
        // SAFETY: 确认窗口仍然有效。
        if !unsafe { IsWindow(st.hwnd).as_bool() } {
            return None;
        }
        Some((
            Arc::clone(&st.config),
            st.config_path.clone(),
            st.capture_excluded,
            st.widgets(),
            st.last_report.items.len(),
        ))
    });

    let Some((cfg, cfg_path, cap_excluded, widgets, prev_count)) = params else {
        return;
    };

    let prev_sel = preserve_selection.then(|| read_listbox_selection(widgets.list, prev_count));
    let snap = collect_live_snapshot(&cfg, &cfg_path, cap_excluded);
    let report = evaluate_environment(&snap);
    let sel = prev_sel
        .filter(|&i| {
            i < report.items.len()
                && (report.error_count() == 0 || report.items[i].status == CheckStatus::Error)
        })
        .unwrap_or_else(|| report.recommended_selection());

    ENV_CHECK_STATE.with(|slot| {
        if let Some(ref mut st) = *slot.borrow_mut() {
            st.last_snap = snap;
            st.last_report = report.clone();
        }
    });

    apply_report_to_widgets(widgets, &report, sel);
    if let Some(msg) = status_override {
        set_ctrl_text(widgets.status_label, msg);
    }
}

unsafe extern "system" fn env_check_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_DPICHANGED => {
            let new_dpi = ((wparam.0 >> 16) & 0xFFFF) as u32;
            if lparam.0 != 0 {
                // SAFETY: `WM_DPICHANGED` 的 `lparam` 指向系统计算好的建议新窗口边界 `RECT`。
                let rect = unsafe { &*(lparam.0 as *const RECT) };
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        rect.left,
                        rect.top,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            let lay = compute_env_check_layout(new_dpi);
            let new_font = create_ui_font(lay.font_px);
            let new_hfont = new_font.hfont();
            // 先取出子控件句柄并立即释放借用，完成布局与字体切换后再安全替换 `st._font`。
            let ctrls_opt = ENV_CHECK_STATE.with(|slot| {
                let guard = slot.borrow();
                let st = guard.as_ref()?;
                Some([
                    (st.headline, lay.headline),
                    (st.list, lay.list),
                    (st.detail_edit, lay.detail),
                    (st.status_label, lay.status),
                    (st.btn_action, lay.btn_action),
                    (st.btn_export, lay.btn_export),
                    (st.btn_refresh, lay.btn_refresh),
                    (st.btn_close, lay.btn_close),
                ])
            });
            if let Some(ctrls) = ctrls_opt {
                for (ctrl, (x, y, w, h)) in ctrls {
                    // SAFETY: 无借用状态下调整子控件尺寸并切换为新字体。
                    unsafe {
                        let _ = SetWindowPos(
                            ctrl,
                            None,
                            x,
                            y,
                            w,
                            h,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                    apply_font(ctrl, new_hfont);
                }
                ENV_CHECK_STATE.with(|slot| {
                    if let Some(ref mut st) = *slot.borrow_mut() {
                        st._font = new_font;
                    }
                });
            }
            // SAFETY: 标记整窗客户区重绘，消除跨 DPI 拖动残影。
            unsafe {
                let _ = InvalidateRect(hwnd, None, true);
            }
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC => {
            let hdc = HDC(wparam.0 as *mut _);
            let ctrl = HWND(lparam.0 as *mut _);
            // SAFETY: 通过 `GetDlgCtrlID` 无锁判断是否为多行只读详情框，绝不借用 `ENV_CHECK_STATE`。
            let is_edit = unsafe { GetDlgCtrlID(ctrl) } == IDC_ENV_DETAIL as i32;
            // SAFETY: 只读 EDIT 控件滚动时必须用 OPAQUE + 实色背景避免文字拖影，STATIC 标签使用 TRANSPARENT。
            unsafe {
                if is_edit {
                    let _ = SetBkMode(hdc, OPAQUE);
                    let _ = SetBkColor(hdc, COLORREF(GetSysColor(COLOR_WINDOW)));
                } else {
                    let _ = SetBkMode(hdc, TRANSPARENT);
                }
                windows::Win32::Graphics::Gdi::SetTextColor(hdc, COLORREF(0x001E293B));
                let brush = GetSysColorBrush(COLOR_WINDOW);
                LRESULT(brush.0 as isize)
            }
        }
        WM_COMMAND => {
            let cmd_id = wparam.0 & 0xFFFF;
            let notify_code = ((wparam.0 >> 16) & 0xFFFF) as u32;

            if cmd_id == IDC_ENV_LIST && notify_code == LBN_SELCHANGE {
                let sel_info = ENV_CHECK_STATE.with(|slot| {
                    let guard = slot.borrow();
                    let st = guard.as_ref()?;
                    Some((
                        st.list,
                        st.detail_edit,
                        st.btn_action,
                        st.last_report.items.clone(),
                    ))
                });
                if let Some((list_hwnd, detail_edit, btn_action, items)) = sel_info {
                    let idx = read_listbox_selection(list_hwnd, items.len());
                    if let Some(item) = items.get(idx) {
                        apply_item_detail_to_widgets(detail_edit, btn_action, item);
                    }
                }
                return LRESULT(0);
            }

            if cmd_id == IDC_ENV_BTN_REFRESH {
                refresh_global_env_check_window(
                    true,
                    Some("已刷新当前系统与输入信号检测结果。"),
                );
                return LRESULT(0);
            }

            if cmd_id == IDC_ENV_BTN_EXPORT {
                let info = ENV_CHECK_STATE.with(|slot| {
                    let guard = slot.borrow();
                    let st = guard.as_ref()?;
                    Some((
                        st.status_label,
                        format_full_report(&st.last_report, &st.last_snap),
                    ))
                });
                if let Some((status_label, report_text)) = info {
                    let out_path = std::env::temp_dir().join("LetterDance_EnvReport.txt");
                    let msg = match std::fs::write(&out_path, format!("\u{FEFF}{report_text}")) {
                        Ok(()) => {
                            let arg = format!("\"{}\"", out_path.display());
                            let _ = shell_execute_ok(w!("open"), "notepad.exe", Some(&arg));
                            format!("已导出诊断报告：{}", out_path.display())
                        }
                        Err(e) => format!("导出报告失败: {e}"),
                    };
                    set_ctrl_text(status_label, &msg);
                }
                return LRESULT(0);
            }

            if cmd_id == IDC_ENV_BTN_ACTION {
                let extracted = ENV_CHECK_STATE.with(|slot| {
                    let guard = slot.borrow();
                    let st = guard.as_ref()?;
                    Some((
                        st.widgets(),
                        st.last_report.items.clone(),
                        Arc::clone(&st.config),
                        st.config_path.clone(),
                        Arc::clone(&st.enabled_flag),
                        st.control_hwnd,
                    ))
                });
                if let Some((widgets, items, cfg, cfg_path, flag, ctrl_hwnd)) = extracted {
                    let idx = read_listbox_selection(widgets.list, items.len());
                    if let Some(act) = items.get(idx).and_then(|i| i.action) {
                        let outcome = execute_fix_action(act, &cfg, &cfg_path, &flag, ctrl_hwnd);
                        if outcome.should_refresh {
                            refresh_global_env_check_window(true, Some(&outcome.message));
                        } else {
                            set_ctrl_text(widgets.status_label, &outcome.message);
                        }
                    }
                }
                return LRESULT(0);
            }

            if cmd_id == IDC_ENV_BTN_CLOSE || cmd_id == IDCANCEL_ID {
                // SAFETY: 点击关闭按钮或按 Esc (`IDCANCEL`) 销毁环境自检窗口。
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return LRESULT(0);
            }

            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            // SAFETY: 关闭自检窗口（不退出后台托盘常驻进程）。
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            ENV_CHECK_STATE.with(|slot| {
                *slot.borrow_mut() = None;
            });
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn healthy_snapshot() -> EnvSnapshot {
        EnvSnapshot {
            os_major: 10,
            os_minor: 0,
            os_build: 22631,
            os_display_version: "23H2".to_string(),
            os_ubr: Some(4317),
            is_arm64_host: false,
            missing_system_dlls: Vec::new(),
            crt_static_linked: true,
            vc_redist_installed: true,
            vc_redist_version: Some("v14.40.33810".to_string()),
            vcruntime140_loadable: true,
            config_enabled: true,
            duration_ms: 340,
            float_distance: 13.0,
            opacity: 1.0,
            auto_disable_fullscreen: true,
            allow_screen_capture: false,
            fallback_to_mouse: false,
            performance_tier_name: "Balanced (60 FPS)".to_string(),
            physical_key_count: 12,
            injected_key_count: 0,
            pipeline: PipelineSnapshot {
                events_received: 12,
                blocked_fullscreen: 0,
                blocked_blacklist: 0,
                blocked_password: 0,
                locate_no_caret: 0,
                batches_emitted: 6,
                last_target_process: Some("notepad.exe".to_string()),
                last_outcome_reason: "已成功触发打字动效",
            },
            frames_rendered: 48,
            present_errors: 0,
            last_present_error: 0,
            com_ready: true,
            uia_ready: true,
            capture_excluded: true,
            screen_dc_ok: true,
            is_remote_session: false,
            session_name: "Console".to_string(),
            remote_control_tools: Vec::new(),
            has_zone_identifier: false,
            is_elevated: false,
            monitor_count: 1,
            taskbar_autohide: false,
            smart_app_control_state: Some(0),
            exe_path: r"C:\Apps\LetterDance\letter_dance.exe".to_string(),
            config_path: r"C:\Users\Test\AppData\Roaming\LetterDance\config.toml".to_string(),
        }
    }

    #[test]
    fn evaluate_healthy_environment_reports_all_ok() {
        let snap = healthy_snapshot();
        let report = evaluate_environment(&snap);
        assert_eq!(report.items.len(), 8);
        assert_eq!(report.error_count(), 0);
        assert_eq!(report.warn_count(), 0);
        assert_eq!(report.recommended_selection(), 0);
    }

    #[test]
    fn evaluate_detects_missing_dynamic_vc_redist_and_paused_config() {
        let mut snap = healthy_snapshot();
        snap.crt_static_linked = false;
        snap.vc_redist_installed = false;
        snap.vcruntime140_loadable = false;
        snap.config_enabled = false;

        let report = evaluate_environment(&snap);
        assert!(report.error_count() >= 2);

        let vc = report.items.iter().find(|i| i.id == "vc_redist").unwrap();
        assert_eq!(vc.status, CheckStatus::Error);
        assert_eq!(vc.action, Some(FixAction::InstallVcRedist));
        assert!(vc.manual_steps.contains("vc_redist.x64.exe"));

        let cfg = report.items.iter().find(|i| i.id == "config_state").unwrap();
        assert_eq!(cfg.status, CheckStatus::Error);
        assert_eq!(cfg.action, Some(FixAction::EnableEffects));
        assert_eq!(report.recommended_selection(), 1);
    }

    #[test]
    fn evaluate_static_crt_without_vcredist_is_zero_dependency_ok() {
        let mut snap = healthy_snapshot();
        snap.crt_static_linked = true;
        snap.vc_redist_installed = false;
        snap.vcruntime140_loadable = false;

        let report = evaluate_environment(&snap);
        let vc = report.items.iter().find(|i| i.id == "vc_redist").unwrap();
        assert_eq!(vc.status, CheckStatus::Ok);
        assert!(vc.action.is_none());
        assert!(vc.summary.contains("零外部依赖"));
    }

    #[test]
    fn evaluate_pipeline_flags_keys_with_zero_batches_or_remote_tools_honestly() {
        // 场景 A：有物理按键但全部无标准光标（0 触发）-> 必须诚实告警并提供小鼠标兜底按钮
        let mut snap = healthy_snapshot();
        snap.physical_key_count = 15;
        snap.pipeline = PipelineSnapshot {
            events_received: 15,
            blocked_fullscreen: 0,
            blocked_blacklist: 0,
            blocked_password: 0,
            locate_no_caret: 15,
            batches_emitted: 0,
            last_target_process: Some("custom_canvas.exe".to_string()),
            last_outcome_reason: "目标软件未提供标准光标坐标",
        };
        snap.frames_rendered = 0;

        let report = evaluate_environment(&snap);
        let pipe = report.items.iter().find(|i| i.id == "keyboard_hook").unwrap();
        assert_eq!(pipe.status, CheckStatus::Warn);
        assert_eq!(pipe.action, Some(FixAction::EnableMouseFallback));

        // 场景 A-2：仅按了 Esc / Shift / 设置控件按键导致 physical_key_count > 0 但 events_received == 0
        // 绝不应误导用户点“以管理员身份重启”，而应直接引导去试打体验窗测试。
        let mut hotkey_only_snap = healthy_snapshot();
        hotkey_only_snap.is_elevated = false;
        hotkey_only_snap.physical_key_count = 4;
        hotkey_only_snap.pipeline = PipelineSnapshot {
            events_received: 0,
            blocked_fullscreen: 0,
            blocked_blacklist: 0,
            blocked_password: 0,
            locate_no_caret: 0,
            batches_emitted: 0,
            last_target_process: None,
            last_outcome_reason: "等待输入",
        };
        hotkey_only_snap.frames_rendered = 0;
        let report_hotkey = evaluate_environment(&hotkey_only_snap);
        let hk_item = report_hotkey
            .items
            .iter()
            .find(|i| i.id == "keyboard_hook")
            .unwrap();
        assert_eq!(hk_item.status, CheckStatus::Warn);
        assert_eq!(hk_item.action, Some(FixAction::OpenSettings));

        // 场景 B：检测到 ToDesk 远程协助运行且尚未开启 allow_screen_capture -> 提供一键放行按钮
        let mut remote_snap = healthy_snapshot();
        remote_snap.remote_control_tools = vec!["ToDesk".to_string()];
        remote_snap.allow_screen_capture = false;
        let report2 = evaluate_environment(&remote_snap);
        let rem = report2
            .items
            .iter()
            .find(|i| i.id == "remote_and_fullscreen")
            .unwrap();
        assert_eq!(rem.status, CheckStatus::Warn);
        assert_eq!(rem.action, Some(FixAction::ToggleScreenCaptureVisibility));

        // 开启后即恢复 OK
        remote_snap.allow_screen_capture = true;
        remote_snap.capture_excluded = false;
        let report3 = evaluate_environment(&remote_snap);
        let rem3 = report3
            .items
            .iter()
            .find(|i| i.id == "remote_and_fullscreen")
            .unwrap();
        assert_eq!(rem3.status, CheckStatus::Ok);
    }

    #[test]
    fn evaluate_handles_remote_session_motw_and_smart_app_control() {
        let mut snap = healthy_snapshot();
        snap.is_remote_session = true;
        snap.session_name = "RDP-Tcp#0".to_string();
        snap.physical_key_count = 0;
        snap.injected_key_count = 5;
        snap.pipeline.events_received = 0;
        snap.pipeline.batches_emitted = 0;
        snap.frames_rendered = 0;
        snap.has_zone_identifier = true;
        snap.smart_app_control_state = Some(1);

        let report = evaluate_environment(&snap);
        assert_eq!(report.error_count(), 0);
        assert!(report.warn_count() >= 4);

        let motw = report.items.iter().find(|i| i.id == "file_motw").unwrap();
        assert_eq!(motw.status, CheckStatus::Warn);
        assert_eq!(motw.action, Some(FixAction::UnblockExe));

        let hook = report.items.iter().find(|i| i.id == "keyboard_hook").unwrap();
        assert_eq!(hook.status, CheckStatus::Warn);
        assert_eq!(hook.action, Some(FixAction::OpenSettings));

        let remote = report
            .items
            .iter()
            .find(|i| i.id == "remote_and_fullscreen")
            .unwrap();
        assert_eq!(remote.status, CheckStatus::Warn);
        assert_eq!(remote.action, Some(FixAction::ToggleScreenCaptureVisibility));

        let sec = report
            .items
            .iter()
            .find(|i| i.id == "security_and_uipi")
            .unwrap();
        assert_eq!(sec.status, CheckStatus::Warn);
        assert_eq!(sec.action, Some(FixAction::OpenWindowsSecurity));
        assert!(!sec.manual_steps.contains("cargo build"));
    }

    #[test]
    fn evaluate_flags_old_win10_and_low_visibility_parameters() {
        let mut snap = healthy_snapshot();
        snap.os_build = 17763; // LTSC 2019 (1809)
        snap.os_display_version = "1809".to_string();
        snap.capture_excluded = false;
        snap.duration_ms = 220;
        snap.float_distance = 1.0;
        snap.monitor_count = 2;

        let report = evaluate_environment(&snap);
        let os = report.items.iter().find(|i| i.id == "os_version").unwrap();
        assert_eq!(os.status, CheckStatus::Warn);
        assert_eq!(os.action, Some(FixAction::OpenWindowsUpdate));

        let cfg = report.items.iter().find(|i| i.id == "config_state").unwrap();
        assert_eq!(cfg.status, CheckStatus::Warn);
        assert_eq!(cfg.action, Some(FixAction::ApplyVisiblePreset));

        let fs = report
            .items
            .iter()
            .find(|i| i.id == "remote_and_fullscreen")
            .unwrap();
        assert_eq!(fs.status, CheckStatus::Warn);
        assert_eq!(fs.action, Some(FixAction::DisableFullscreenAutoPause));
    }

    #[test]
    fn format_detail_and_report_use_crlf_for_win32_edit_controls() {
        let snap = healthy_snapshot();
        let report = evaluate_environment(&snap);
        let detail = format_item_detail(&report.items[0]);
        assert!(detail.contains("\r\n"));
        assert!(!detail.replace("\r\n", "").contains('\n'));

        let full = format_full_report(&report, &snap);
        assert!(full.contains("\r\n"));
        assert!(!full.replace("\r\n", "").contains('\n'));
        assert!(full.contains("LetterDance Windows 环境诊断报告"));
    }

    #[test]
    fn find_bundled_check_script_discovers_sibling_or_repo_script() {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("letter_dance_script_lookup_{uniq}"));
        let release_dir = root.join("release");
        let scripts_dir = root.join("scripts");
        std::fs::create_dir_all(&release_dir).unwrap();
        std::fs::create_dir_all(&scripts_dir).unwrap();

        let fake_exe = release_dir.join("letter_dance.exe");
        let parent_script = scripts_dir.join("check-env.ps1");
        std::fs::write(&parent_script, "# test\n").unwrap();
        assert_eq!(
            find_bundled_check_script(&fake_exe).as_deref(),
            Some(parent_script.as_path())
        );

        let sibling_script = release_dir.join("check-env.ps1");
        std::fs::write(&sibling_script, "# sibling\n").unwrap();
        assert_eq!(
            find_bundled_check_script(&fake_exe).as_deref(),
            Some(sibling_script.as_path())
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn live_snapshot_collects_real_windows_info_cleanly() {
        let cfg = Arc::new(RwLock::new(Config::default()));
        let snap = collect_live_snapshot(&cfg, Path::new("config.toml"), true);
        assert!(snap.os_major >= 10, "expected Win10/11, got {}", snap.os_major);
        assert!(snap.os_build >= 10240, "unexpected build {}", snap.os_build);
        assert!(snap.crt_static_linked, "expected +crt-static build");
        assert!(snap.com_ready, "fallback COM probe must succeed");
        assert!(snap.uia_ready, "fallback UIA probe must succeed");
        let report = evaluate_environment(&snap);
        assert_eq!(report.items.len(), 8);
    }

    #[test]
    fn enable_effects_sets_runtime_flag_even_when_config_file_unwritable() {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        // 制造一个“父路径是普通文件而非目录”的不可写路径，稳定复现磁盘写入失败
        let blocker_file = std::env::temp_dir().join(format!("ld_unwritable_parent_{uniq}.tmp"));
        std::fs::write(&blocker_file, b"file-not-dir").unwrap();
        let bad_cfg_path = blocker_file.join("config.toml");

        let cfg = Arc::new(RwLock::new(Config {
            enabled: false,
            duration_ms: 220,
            float_distance: 1.0,
            ..Config::default()
        }));
        let enabled_flag = Arc::new(AtomicBool::new(false));

        let res = apply_in_memory_and_persist_config_fix(
            FixAction::EnableEffects,
            &cfg,
            &bad_cfg_path,
            &enabled_flag,
        )
        .unwrap();
        assert!(res.is_err(), "expected disk save failure");
        assert!(cfg.read().unwrap().enabled, "in-memory config must be enabled");
        assert!(
            enabled_flag.load(Ordering::Acquire),
            "enabled_flag must be updated even when disk save fails"
        );

        enabled_flag.store(false, Ordering::Release);
        let res2 = apply_in_memory_and_persist_config_fix(
            FixAction::ApplyVisiblePreset,
            &cfg,
            &bad_cfg_path,
            &enabled_flag,
        )
        .unwrap();
        assert!(res2.is_err());
        assert!(enabled_flag.load(Ordering::Acquire));
        assert_eq!(cfg.read().unwrap().duration_ms, 360);
        assert!((cfg.read().unwrap().float_distance - 14.0).abs() < 1e-4);

        let _ = std::fs::remove_file(&blocker_file);
    }

    #[test]
    fn winget_cmd_args_quotes_exe_with_spaces_and_uses_winget_source() {
        let path = Path::new(r"C:\Users\My Friend\AppData\Local\Microsoft\WindowsApps\winget.exe");
        let args = build_winget_install_cmd_args(path);
        assert!(args.starts_with("/k \"\"C:\\Users\\My Friend\\"));
        assert!(args.ends_with('"'));
        assert!(args.contains("--source winget"));
        assert!(args.contains("Microsoft.VCRedist.2015+.x64"));
    }

    #[test]
    fn env_check_layout_scales_cleanly_without_overlap_across_dpis() {
        for dpi in [96u32, 120, 144, 192] {
            let l = compute_env_check_layout(dpi);
            assert!(l.list.0 + l.list.2 < l.detail.0);
            assert!(l.detail.0 + l.detail.2 < l.client_w);
            assert!(l.btn_action.0 + l.btn_action.2 < l.btn_export.0);
            assert!(l.btn_export.0 + l.btn_export.2 < l.btn_refresh.0);
            assert!(l.btn_refresh.0 + l.btn_refresh.2 < l.btn_close.0);
            assert!(l.btn_close.0 + l.btn_close.2 < l.client_w);
            assert!(l.btn_close.1 + l.btn_close.3 < l.client_h);
        }
    }

    #[test]
    fn visible_env_check_window_refresh_and_dpi_change_do_not_reenter_or_panic() {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_cfg_path = std::env::temp_dir().join(format!("ld_env_ui_test_{uniq}.toml"));
        let cfg = Arc::new(RwLock::new(Config::default()));
        let flag = Arc::new(AtomicBool::new(true));
        let mgr = EnvCheckWindowManager::new();

        open_or_focus_env_check(
            Arc::clone(&cfg),
            tmp_cfg_path.clone(),
            Arc::clone(&flag),
            HWND::default(),
            true,
        );
        let hwnd = mgr.active_hwnd().expect("env check window must be created");

        // 1. 可见状态下点击「重新检测」与外部切换配置同步（此前会因 SetWindowTextW -> WM_CTLCOLORSTATIC 重入 RefCell 崩溃）
        unsafe {
            let _ = SendMessageW(hwnd, WM_COMMAND, WPARAM(IDC_ENV_BTN_REFRESH), LPARAM(0));
        }
        cfg.write().unwrap().enabled = false;
        mgr.sync_from_config();

        // 2. 当出现阻断级异常（动效被暂停）时应自动定位到异常项，切换列表并触发「一键启用打字动效」按钮不重入
        let list_hwnd = ENV_CHECK_STATE
            .with(|slot| slot.borrow().as_ref().map(|st| st.list))
            .expect("listbox must exist");
        assert_eq!(
            read_listbox_selection(list_hwnd, 8),
            2,
            "出现配置阻断异常时应自动聚焦第 3 项 config_state"
        );
        unsafe {
            let list_sel = ((LBN_SELCHANGE as usize) << 16) | IDC_ENV_LIST;
            let _ = SendMessageW(list_hwnd, LB_SETCURSEL, WPARAM(0), LPARAM(0));
            let _ = SendMessageW(hwnd, WM_COMMAND, WPARAM(list_sel), LPARAM(0));
            let _ = SendMessageW(list_hwnd, LB_SETCURSEL, WPARAM(2), LPARAM(0));
            let _ = SendMessageW(hwnd, WM_COMMAND, WPARAM(list_sel), LPARAM(0));
            let _ = SendMessageW(hwnd, WM_COMMAND, WPARAM(IDC_ENV_BTN_ACTION), LPARAM(0));
        }
        assert!(cfg.read().unwrap().enabled, "一键启用按钮应已开启配置");
        assert!(flag.load(Ordering::Acquire));

        // 3. 模拟跨显示器 DPI 变化（144 DPI）与二次置前调用
        let suggested = RECT {
            left: 80,
            top: 80,
            right: 1070,
            bottom: 830,
        };
        unsafe {
            let dpi_wparam = WPARAM((144usize << 16) | 144usize);
            let _ = SendMessageW(
                hwnd,
                WM_DPICHANGED,
                dpi_wparam,
                LPARAM(&suggested as *const RECT as isize),
            );
        }
        open_or_focus_env_check(cfg, tmp_cfg_path.clone(), flag, HWND::default(), true);

        mgr.close();
        assert!(mgr.active_hwnd().is_none());
        let _ = std::fs::remove_file(&tmp_cfg_path);
    }
}
