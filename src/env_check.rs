//! Windows 运行环境自检、缺失条件一键安装/修复与人工排查指引模块。
//!
//! 职责：
//! - 通过真实只读 Win32 / 注册表 / 模块探测收集系统版本、运行库、安全锁定、按键钩子信号、
//!   Direct2D/UIA 状态、远程会话与全屏配置等运行条件。
//! - 对可自动修复或安装的依赖（VC++ 运行库、Zone.Identifier 锁定、动效暂停/微弱参数、
//!   全屏误判、提权重启）提供一键操作按钮；对受系统安全策略或第三方环境限制无法自动
//!   处理的项目，在详情区给出清晰的逐步人工排查方法。

use std::cell::RefCell;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use windows::core::{s, w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    COLORREF, FreeLibrary, HANDLE, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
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
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, OpenProcessToken};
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
    BringWindowToTop, CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, GetDlgCtrlID,
    GetSystemMetrics, IsWindow, PostMessageW, RegisterClassExW, SendMessageW, SetForegroundWindow,
    SetWindowPos, SetWindowTextW, ShowWindow, BS_PUSHBUTTON, ES_AUTOVSCROLL, ES_MULTILINE,
    ES_READONLY, HMENU, HWND_TOPMOST, LBN_SELCHANGE, LBS_NOINTEGRALHEIGHT, LBS_NOTIFY,
    LB_ADDSTRING, LB_GETCURSEL, LB_RESETCONTENT, LB_SETCURSEL, SM_CMONITORS, SM_REMOTESESSION,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_RESTORE, SW_SHOW,
    SW_SHOWNORMAL, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CTLCOLORSTATIC, WM_DPICHANGED,
    WM_NCDESTROY, WM_SETFONT, WNDCLASSEXW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_TOPMOST,
    WS_EX_WINDOWEDGE, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

use crate::caret_locator::{is_com_ready, is_locator_init_finished, is_uia_ready};
use crate::config::{Config, PerformanceTier};
use crate::input_hook::{injected_key_event_count, physical_key_event_count};
use crate::tray::{CMD_EXIT, CMD_OPEN_SETTINGS, CMD_SYNC_UI_STATE};
use crate::win_raii::{
    current_module_instance, ComGuard, OwnedFont, OwnedHandle, OwnedRegKey, ScreenDcGuard,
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
            FixAction::ApplyVisiblePreset => "设为清晰可见参数 (360ms/14px)",
            FixAction::DisableFullscreenAutoPause => "一键关闭全屏误判静默",
            FixAction::RelaunchAsAdmin => "以管理员身份重启",
            FixAction::OpenWindowsUpdate => "打开 Windows 更新",
            FixAction::OpenWindowsSecurity => "打开 Windows 安全中心",
            FixAction::OpenSettings => "打开参数设置…",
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
    pub crt_static_linked: bool,
    pub vc_redist_installed: bool,
    pub vc_redist_version: Option<String>,
    pub vcruntime140_loadable: bool,
    pub config_enabled: bool,
    pub duration_ms: u32,
    pub float_distance: f32,
    pub opacity: f32,
    pub auto_disable_fullscreen: bool,
    pub performance_tier_name: String,
    pub physical_key_count: u64,
    pub injected_key_count: u64,
    pub com_ready: bool,
    pub uia_ready: bool,
    pub capture_excluded: bool,
    pub screen_dc_ok: bool,
    pub is_remote_session: bool,
    pub session_name: String,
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
    if snap.os_major > 10 || (snap.os_major == 10 && snap.os_build >= 19041) {
        let arm_tip = if snap.is_arm64_host {
            "\n补充：检测到当前为 Windows ARM64 设备，x64 程序通过系统模拟层运行；如同时运行了未兼容的第三方软件，可能影响部分窗口的光标探测。"
        } else {
            ""
        };
        CheckItem {
            id: "os_version",
            name: "Windows 系统版本与架构",
            status: CheckStatus::Ok,
            summary: format!("系统版本符合推荐要求 ({ver_desc})"),
            detail: format!(
                "当前系统：{ver_desc}。\n已满足 Per-Monitor V2 高分屏感知、ToUnicodeEx 无状态取字与 WDA_EXCLUDEFROMCAPTURE 防录屏遮挡接口所需的 Windows 10 2004 (Build 19041) 及以上版本要求。{arm_tip}"
            ),
            action: None,
            manual_steps: "系统版本已满足全部渲染与定位特性要求，无需升级系统；无需显卡独显，核显/软件渲染均可正常运行。".to_string(),
        }
    } else if snap.os_major == 10 && snap.os_build >= 15063 {
        CheckItem {
            id: "os_version",
            name: "Windows 系统版本与架构",
            status: CheckStatus::Warn,
            summary: format!("版本偏早，防截屏隔离功能受限 ({ver_desc})"),
            detail: format!(
                "当前系统：{ver_desc}。\n虽然满足 Win10 1703 (Build 15063) 最低启动门槛，但 WDA_EXCLUDEFROMCAPTURE 窗口防截屏属性仅从 Windows 10 2004 (Build 19041) 起受支持；在当前旧版本系统下该保护接口会失效，截屏/屏幕共享可能包含透明浮层（但程序已在抓屏前尽量规避自捕）。"
            ),
            action: Some(FixAction::OpenWindowsUpdate),
            manual_steps: "1. 点击下方「打开 Windows 更新」检查并升级至 Windows 10 20H2/22H2 或 Windows 11。\n2. 暂不升级亦可正常使用基础打字动效；若旧版系统下发现连续打字重影，请在桌面「设置 → 更新和安全 → Windows 更新」中升级系统。".to_string(),
        }
    } else {
        CheckItem {
            id: "os_version",
            name: "Windows 系统版本与架构",
            status: CheckStatus::Error,
            summary: format!("系统版本过旧 ({ver_desc})，低于 Win10 1703"),
            detail: format!(
                "当前系统：{ver_desc}。\nLetterDance 依赖 Windows 10 1703 (Build 15063+) 的 AdjustWindowRectExForDpi / PerMonitorV2 以及 Win10 1607+ 的 ToUnicodeEx 无状态取字接口，过旧版本会出现无法启动或高分屏坐标错位。"
            ),
            action: Some(FixAction::OpenWindowsUpdate),
            manual_steps: "请前往 Windows 设置 → 更新和安全 → Windows 更新，升级至 Windows 10 2004 (Build 19041) 及以上版本或 Windows 11 (x64)。".to_string(),
        }
    }
}

fn eval_vc_redist(snap: &EnvSnapshot) -> CheckItem {
    let ver_str = snap
        .vc_redist_version
        .clone()
        .unwrap_or_else(|| "已检测到系统 vcruntime140.dll".to_string());
    let static_note = if snap.crt_static_linked {
        "当前主程序已开启静态链接 C/C++ 运行库 (+crt-static)，即使系统未预装 VC++ 运行库也可独立启动。"
    } else {
        "当前主程序采用动态链接 CRT，启动时强依赖系统安装 VC++ 2015–2022 (x64) 运行库。"
    };

    if snap.vc_redist_installed || snap.vcruntime140_loadable {
        CheckItem {
            id: "vc_redist",
            name: "Visual C++ 运行库 (x64)",
            status: CheckStatus::Ok,
            summary: format!("运行库就绪 ({ver_str})"),
            detail: format!(
                "系统已具备 VC++ 2015–2022 (x64) 运行库：{ver_str}。\n{static_note}"
            ),
            action: None,
            manual_steps: format!(
                "当前运行库已就绪。若要在完全纯净的新电脑上分发或运行早期的动态链接版本，可运行仓库内 scripts/check-env.ps1 或下载微软官方安装包：\n{VC_REDIST_URL}"
            ),
        }
    } else if snap.crt_static_linked {
        CheckItem {
            id: "vc_redist",
            name: "Visual C++ 运行库 (x64)",
            status: CheckStatus::Warn,
            summary: "系统缺少 VC++ x64 运行库（本程序已静态内置，仍建议补装）".to_string(),
            detail: format!(
                "未在注册表或 System32 中检测到 VCRUNTIME140.dll (x64)。\n{static_note} 但若运行早期打包版本或部分系统组件/插件，仍建议补装微软官方 VC++ 运行库。"
            ),
            action: Some(FixAction::InstallVcRedist),
            manual_steps: format!(
                "1. 点击下方「一键安装 VC++ 运行库」自动调用配套脚本 / winget 或下载官方安装程序。\n2. 若无法自动安装，请打开管理员 PowerShell 执行：\n   winget install Microsoft.VCRedist.2015+.x64\n3. 或手工用浏览器下载并安装微软官方安装包：\n   {VC_REDIST_URL}"
            ),
        }
    } else {
        CheckItem {
            id: "vc_redist",
            name: "Visual C++ 运行库 (x64)",
            status: CheckStatus::Error,
            summary: "缺失 VC++ 2015–2022 (x64) 运行库，可能无法在其他机器启动".to_string(),
            detail: format!(
                "系统未检测到 VCRUNTIME140.dll (x64)。{static_note}"
            ),
            action: Some(FixAction::InstallVcRedist),
            manual_steps: format!(
                "1. 点击下方「一键安装 VC++ 运行库」立即安装。\n2. 若一键安装失败（如无网络或无 winget），请使用其他设备下载后拷贝安装：\n   {VC_REDIST_URL}\n3. 安装完成后无需重启电脑即可生效。"
            ),
        }
    }
}

fn eval_config_state(snap: &EnvSnapshot) -> CheckItem {
    let config_info = format!(
        "配置文件：{}\n当前参数：enabled={}, 时长={}ms, 上浮={:.1}px, 不透明度={:.2}, 性能档位={}",
        snap.config_path,
        snap.config_enabled,
        snap.duration_ms,
        snap.float_distance,
        snap.opacity,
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
            manual_steps: "1. 点击下方「设为清晰可见参数 (360ms/14px)」直接应用明显且顺滑的推荐手感。\n2. 或左键点击托盘图标打开「参数设置」拖动滑块微调；如透明度被手动改低，可在 config.toml 将 opacity 设为 1.0 后重载配置。".to_string(),
        }
    } else if snap.duration_ms <= 220 && snap.float_distance <= 7.0 {
        CheckItem {
            id: "config_state",
            name: "动效开关与可见度参数",
            status: CheckStatus::Ok,
            summary: format!(
                "已启用，当前为极简轻量默认参数 ({}ms / {:.1}px)",
                snap.duration_ms, snap.float_distance
            ),
            detail: format!(
                "{config_info}\n\n提示：新机器初次下载使用的默认参数 (220ms / 7.0px) 非常收敛克制（cubic-bezier 缓出曲线在约 80ms 后剩余位移不到 1px），在部分高刷屏幕或仅瞄一眼时容易误以为没有效果。"
            ),
            action: Some(FixAction::ApplyVisiblePreset),
            manual_steps: "如果您或朋友感觉默认动效太轻微：\n1. 直接点击下方「设为清晰可见参数 (360ms/14px)」立即增强动效幅度；\n2. 或随时左键点击系统托盘图标进入「参数设置」自定义调整。".to_string(),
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
            detail: config_info,
            action: Some(FixAction::OpenSettings),
            manual_steps: "可随时点击下方「打开参数设置…」或左键托盘图标微调手感。".to_string(),
        }
    }
}

fn eval_keyboard_hook(snap: &EnvSnapshot) -> CheckItem {
    if snap.physical_key_count > 0 {
        CheckItem {
            id: "keyboard_hook",
            name: "全局键盘钩子与按键信号",
            status: CheckStatus::Ok,
            summary: format!("已捕获 {} 次物理按键信号", snap.physical_key_count),
            detail: format!(
                "全局低级键盘钩子 (WH_KEYBOARD_LL) 工作正常。\n本次运行累计统计：实体物理按键 {} 次，软件合成注入按键 {} 次。\n注：程序仅统计触发次数，绝不记录、打印或上传任何具体按键内容。",
                snap.physical_key_count, snap.injected_key_count
            ),
            action: None,
            manual_steps: "全局输入钩子通信畅通。如果只在某特定软件内没有动画，请同时检查「运行权限与安全拦截」及「Direct2D 与无障碍定位」中的特殊应用说明。".to_string(),
        }
    } else if snap.injected_key_count > 0 {
        CheckItem {
            id: "keyboard_hook",
            name: "全局键盘钩子与按键信号",
            status: CheckStatus::Warn,
            summary: format!(
                "仅收到 {} 次软件注入按键，未收到实体键盘信号",
                snap.injected_key_count
            ),
            detail: format!(
                "钩子已安装，但仅检测到 {} 次带 LLKHF_INJECTED 标志的模拟输入（例如远程桌面、自动化脚本或屏幕虚拟键盘），实体按键计数仍为 0。\n为避免脚本连发触发误特效，普通合成按键默认会被安全过滤（IME 的 VK_PACKET 汉字提交除外）。",
                snap.injected_key_count
            ),
            action: None,
            manual_steps: "1. 如果您正在远程桌面/远程协助操作：请让设备使用者直接用本机实体键盘在记事本中输入。\n2. 如果本地有按键映射/宏软件在重写按键事件，请尝试暂停映射工具后再点「重新检测」。".to_string(),
        }
    } else {
        CheckItem {
            id: "keyboard_hook",
            name: "全局键盘钩子与按键信号",
            status: CheckStatus::Warn,
            summary: "钩子已启动，但尚无按键记录（请在记事本敲字验证）".to_string(),
            detail: "全局键盘钩子句柄已成功注册，但自程序启动至今物理按键计数器仍为 0（如果您刚刚启动且尚未在其他窗口打字，这是正常现象）。".to_string(),
            action: None,
            manual_steps: "1. 请打开 Windows 自带的「记事本 (notepad.exe)」，切到英文状态任意敲击几个字母，然后切回本窗口点击「重新检测」。\n2. 如果计数变成 > 0，说明钩子正常。\n3. 如果明确敲字后计数仍然严格为 0：通常是因为 360安全卫士 / 火绒安全 / 腾讯电脑管家 / 游戏反作弊驱动在内核层拦截了全局键盘钩子。请先将 letter_dance.exe 加入安全软件信任区，并关闭游戏/反作弊软件后重试。".to_string(),
        }
    }
}

fn eval_graphics_uia(snap: &EnvSnapshot) -> CheckItem {
    let status_line = format!(
        "屏幕采集(GetDC): {} | COM(MTA): {} | UIA无障碍引擎: {} | 防截屏隔离: {}",
        if snap.screen_dc_ok { "正常" } else { "失败" },
        if snap.com_ready { "正常" } else { "失败" },
        if snap.uia_ready { "正常" } else { "不可用" },
        if snap.capture_excluded {
            "已启用"
        } else {
            "未启用"
        }
    );

    if snap.screen_dc_ok && snap.com_ready && snap.uia_ready && snap.capture_excluded {
        CheckItem {
            id: "graphics_uia",
            name: "Direct2D 渲染与无障碍光标定位",
            status: CheckStatus::Ok,
            summary: "屏幕采集、UIA 光标引擎与浮层隔离全部就绪".to_string(),
            detail: format!("{status_line}\n\n透明分层渲染与字体原样提取通道全部正常，无需独立显卡。"),
            action: None,
            manual_steps: "特殊应用兼容说明（无法通过装环境改变的软件差异）：\n1. JetBrains 全家桶 / Canvas 自绘网页 / 老式控制台：若无标准文本光标接口，可在 config.toml 中设置 fallback_to_mouse = true 并重载配置，以使用鼠标附近位置触发兜底上浮。\n2. 搜狗 / 微信 / QQ 等第三方独立悬浮拼音框：选词窗口由输入法单独绘制，通常在汉字上屏瞬间在编辑区同步上浮，而非在候选悬浮窗内逐字浮动；Windows 10/11 自带微软拼音支持全程逐字上浮。".to_string(),
        }
    } else if !snap.screen_dc_ok {
        CheckItem {
            id: "graphics_uia",
            name: "Direct2D 渲染与无障碍光标定位",
            status: CheckStatus::Error,
            summary: "无法获取桌面屏幕设备上下文 (GetDC 失败)".to_string(),
            detail: format!(
                "{status_line}\n\n当前桌面会话可能处于锁屏/切换用户桌面、无界面服务会话或显卡驱动异常状态，导致无法抓取字形与合成画面。"
            ),
            action: None,
            manual_steps: "1. 确认是在正常登录的本地图形桌面下启动，而非后台服务或命令行远程会话。\n2. 更新或重启显卡驱动后重试。".to_string(),
        }
    } else {
        let action = if !snap.capture_excluded {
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
                "{status_line}\n\n若 UIA 无障碍引擎不可用，程序会降级到传统 Win32 光标探测，部分现代浏览器/编辑器可能无法准确找到打字位置；若防截屏隔离未启用，多半因为系统版本低于 Win10 2004。"
            ),
            action,
            manual_steps: "1. 若 UIA 无障碍引擎显示“不可用”：请确认未被精简版 Windows 删掉系统组件（UIAutomationCore.dll），可在管理员终端运行 sfc /scannow 修复系统文件。\n2. 若只因部分软件不提供光标位置，可在 config.toml 中尝试设置 fallback_to_mouse = true 后点托盘菜单「重新加载配置」。".to_string(),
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
    if snap.is_remote_session {
        CheckItem {
            id: "remote_and_fullscreen",
            name: "远程会话与全屏自动静默",
            status: CheckStatus::Warn,
            summary: format!("检测到远程会话 ({})，远程画面与远程按键不可见", snap.session_name),
            detail: format!(
                "当前处于 Windows 远程会话（{}）。\n1. LetterDance 浮层默认开启 WDA_EXCLUDEFROMCAPTURE 防录屏/防重影属性，Windows 会将其从所有远程桌面画面与屏幕采集流中剔除！\n2. 远程键盘输入可能带有合成标记，且无法还原本地物理直出效果。\n注意：ToDesk / 向日葵 / 腾讯会议等远程协助端虽然会话名可能是 Console，但画面中同样看不见该浮层！",
                snap.session_name
            ),
            action: None,
            manual_steps: "1. 请勿仅通过远程桌面或远程协助画面判断是否有特效——被控制电脑的实际物理显示器上其实正在播放特效，而控制端看不见！\n2. 请让本机用户直接坐到电脑前，用本机键盘在记事本中敲字确认实际视觉效果。".to_string(),
        }
    } else if snap.auto_disable_fullscreen && (snap.monitor_count > 1 || snap.taskbar_autohide) {
        CheckItem {
            id: "remote_and_fullscreen",
            name: "远程会话与全屏自动静默",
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
            name: "远程会话与全屏自动静默",
            status: CheckStatus::Ok,
            summary: format!(
                "本地桌面会话 ({})，全屏检测条件正常",
                snap.session_name
            ),
            detail: format!(
                "当前会话：{}，显示器数量：{}，自动隐藏任务栏：{}，全屏静默开关：{}。\n重要提示：如果您正用 ToDesk / 向日葵 / 微信腾讯会议远程看朋友电脑，朋友电脑屏幕本地看得到动效，但您这边的远程画面会因 Windows 防截屏隔离 (WDA_EXCLUDEFROMCAPTURE) 看不到！",
                snap.session_name,
                snap.monitor_count,
                if snap.taskbar_autohide { "是" } else { "否" },
                if snap.auto_disable_fullscreen { "开启" } else { "关闭" }
            ),
            action: None,
            manual_steps: "如帮朋友排查却自己在远程屏幕上看不见动效：请通过手机拍照/视频通话对准朋友电脑实体屏幕确认效果！".to_string(),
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
                "智能应用控制状态：{sac_desc}；当前权限：{}。\n开源个人分发包未购买商业 EV 代码签名，在启用了智能应用控制的新装 Win11 22H2+ 上可能会阻止执行或限制组件。",
                if snap.is_elevated { "管理员权限" } else { "标准用户权限" }
            ),
            action: Some(FixAction::OpenWindowsSecurity),
            manual_steps: "系统安全策略无法由普通软件一键更改，如需处理：\n1. 点击下方「打开 Windows 安全中心 → 应用和浏览器控制 → 智能应用控制」查看当前状态。\n   （注意：微软设计为关闭智能应用控制后除非重置/重装系统否则无法重新开启，请先评估风险！）\n2. 更安全的做法是在目标电脑安装 Rust 工具链后本地运行 cargo build --release 源码编译，本机产物通常不会触发下载信任拦截。".to_string(),
        }
    } else if !snap.is_elevated {
        CheckItem {
            id: "security_and_uipi",
            name: "安全拦截、管理员权限与排查指引",
            status: CheckStatus::Ok,
            summary: format!("标准用户权限运行（智能应用控制：{sac_desc}）"),
            detail: format!(
                "当前以标准用户权限运行。\n1. 在普通软件（记事本、微信、浏览器、VS Code 普通模式）中无需管理员权限。\n2. 仅当您在「以管理员身份运行」的高权限窗口（如管理员 PowerShell、任务管理器、提权版编辑器）里打字时，受 Windows UIPI 安全隔离限制可能无法感知按键或读取光标。\n3. 常见误区：若系统托盘 `^` 折叠区里已经有一个旧的普通版 LetterDance，直接再右键 .exe 点“以管理员身份运行”会被单实例互斥锁直接静默退出！必须点击下方按钮自动安全移交重启，或先右键旧图标「退出 LetterDance」后再提权打开。"
            ),
            action: Some(FixAction::RelaunchAsAdmin),
            manual_steps: "若启动（甚至管理员运行）后仍全无特效，请逐条核对以下无法一键修复的外部原因：\n1. 先确认右下角托盘只有一个图标在运行（不要在旧实例未退时直接右键以管理员重启）。\n2. 将本程序加入 360安全卫士 / 火绒安全 / 电脑管家 信任区，防止全局键盘钩子或屏幕读取被静默阻止。\n3. 勿在开始菜单、任务栏搜索框等系统置顶界面测试（系统 UI 层级高于普通置顶窗口，甚至管理员也无法覆盖其上）。\n4. 优先使用 Windows 记事本 + 微软拼音/纯英文 测试，确认是否只是搜狗/微信输入法悬浮窗或特定网页 Canvas 不兼容。".to_string(),
        }
    } else {
        CheckItem {
            id: "security_and_uipi",
            name: "安全拦截、管理员权限与排查指引",
            status: CheckStatus::Ok,
            summary: format!("已以管理员身份运行（智能应用控制：{sac_desc}）"),
            detail: format!(
                "当前进程已持有管理员令牌（已穿透 UIPI 权限隔离），智能应用控制状态：{sac_desc}。\n注意：如果以管理员启动后仍然完全看不到动效，90% 情况下并非权限问题，而是以下原因之一：\n1) 默认 220ms/7px 幅度太轻（请在左侧选中「动效开关与可见度参数」试用放大预设）；\n2) 通过远程协助查看而忽略了防截屏隔离；\n3) 被安全软件/反作弊驱动拦截了 WH_KEYBOARD_LL；\n4) 之前已有普通版实例先占用了互斥锁导致您的提权双击直接退出（既然您已打开本窗口，说明当前看到的确实已是管理员实例）。"
            ),
            action: Some(FixAction::OpenWindowsSecurity),
            manual_steps: "无法通过工具自动修复的外部排查清单：\n1. 打开您安装的杀毒/安全软件（360 / 火绒 / Defender 勒索防护等），将当前 letter_dance.exe 加入信任白名单，并暂时退出带有内核驱动的网游反作弊程序。\n2. 打开 Windows 原生「记事本」，确认在非全屏状态下打字；如仍无按键计数增长，说明是第三方输入法/内核拦截。\n3. 若只想让常用软件流畅运行且不必每次弹出 UAC 提示，平时以普通权限启动即可；仅在使用管理员编辑器时才提权。".to_string(),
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
        "运行参数：enabled={}, duration_ms={}, float_distance={:.1}, opacity={:.2}, auto_disable_fullscreen={}, tier={}\n",
        snap.config_enabled,
        snap.duration_ms,
        snap.float_distance,
        snap.opacity,
        snap.auto_disable_fullscreen,
        snap.performance_tier_name
    ));
    out.push_str(&format!(
        "线程与信号：COM={}, UIA={}, GetDC={}, 防截屏隔离={}, 实体按键={}, 注入按键={}\n\n",
        snap.com_ready,
        snap.uia_ready,
        snap.screen_dc_ok,
        snap.capture_excluded,
        snap.physical_key_count,
        snap.injected_key_count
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
        crt_static_linked,
        vc_redist_installed,
        vc_redist_version,
        vcruntime140_loadable,
        config_enabled: cfg.enabled,
        duration_ms: cfg.duration_ms,
        float_distance: cfg.float_distance,
        opacity: cfg.opacity,
        auto_disable_fullscreen: cfg.auto_disable_fullscreen,
        performance_tier_name,
        physical_key_count: physical_key_event_count(),
        injected_key_count: injected_key_event_count(),
        com_ready,
        uia_ready,
        capture_excluded,
        screen_dc_ok,
        is_remote_session,
        session_name,
        has_zone_identifier,
        is_elevated,
        monitor_count,
        taskbar_autohide,
        smart_app_control_state,
        exe_path,
        config_path: config_path.display().to_string(),
    }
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
                    .map(|()| "已关闭全屏自动静默，请切回目标窗口打字验证。")
                    .map_err(|e| format!("已在内存中关闭全屏静默（写入配置失败: {e}）")),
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
        | FixAction::DisableFullscreenAutoPause => unreachable!(),
        FixAction::RelaunchAsAdmin => {
            let Ok(exe) = std::env::current_exe() else {
                return FixOutcome {
                    message: "无法获取当前可执行文件路径。".to_string(),
                    should_refresh: false,
                };
            };
            // SAFETY: 获取当前 PID 传给提权新实例 `--wait-pid`，避免单实例互斥锁竞态退出。
            let pid = unsafe { GetCurrentProcessId() };
            let args = format!("--wait-pid {pid}");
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
            // SAFETY: 异步投递 `CMD_OPEN_SETTINGS` 交由主控窗口打开或置顶参数设置窗。
            unsafe {
                let _ = PostMessageW(
                    control_hwnd,
                    WM_COMMAND,
                    WPARAM(CMD_OPEN_SETTINGS as usize),
                    LPARAM(0),
                );
            }
            FixOutcome {
                message: "已打开参数设置小窗。".to_string(),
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
        // SAFETY: 恢复、置顶并置前已有自检窗口。
        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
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
        // SAFETY: 显示置顶窗口并将键盘焦点放到左侧检测列表，支持方向键/Tab/Esc 导航。
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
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
        hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as *mut _),
        lpszClassName: ENV_CHECK_CLASS_NAME,
        ..Default::default()
    };
    // SAFETY: 注册本进程环境自检窗口类。
    unsafe {
        let _ = RegisterClassExW(&wc);
    }

    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU;
    let ex_style = WS_EX_WINDOWEDGE | WS_EX_TOPMOST;
    let (center_x, center_y) = get_active_monitor_center();

    // SAFETY: 创建原生诊断小窗，随后根据 Per-Monitor DPI 精调客户区尺寸。
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            ENV_CHECK_CLASS_NAME,
            w!("LetterDance 环境自检与修复"),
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
            HWND_TOPMOST,
            center_x - outer_w / 2,
            center_y - outer_h / 2,
            outer_w,
            outer_h,
            Default::default(),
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
            crt_static_linked: true,
            vc_redist_installed: true,
            vc_redist_version: Some("v14.40.33810".to_string()),
            vcruntime140_loadable: true,
            config_enabled: true,
            duration_ms: 360,
            float_distance: 14.0,
            opacity: 1.0,
            auto_disable_fullscreen: true,
            performance_tier_name: "Balanced (60 FPS)".to_string(),
            physical_key_count: 12,
            injected_key_count: 0,
            com_ready: true,
            uia_ready: true,
            capture_excluded: true,
            screen_dc_ok: true,
            is_remote_session: false,
            session_name: "Console".to_string(),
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
        assert_eq!(report.error_count(), 2);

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
    fn evaluate_static_crt_without_vcredist_warns_instead_of_error() {
        let mut snap = healthy_snapshot();
        snap.crt_static_linked = true;
        snap.vc_redist_installed = false;
        snap.vcruntime140_loadable = false;

        let report = evaluate_environment(&snap);
        let vc = report.items.iter().find(|i| i.id == "vc_redist").unwrap();
        assert_eq!(vc.status, CheckStatus::Warn);
        assert_eq!(vc.action, Some(FixAction::InstallVcRedist));
    }

    #[test]
    fn evaluate_handles_remote_session_motw_and_smart_app_control() {
        let mut snap = healthy_snapshot();
        snap.is_remote_session = true;
        snap.session_name = "RDP-Tcp#0".to_string();
        snap.physical_key_count = 0;
        snap.injected_key_count = 5;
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
        assert!(hook.action.is_none());

        let remote = report
            .items
            .iter()
            .find(|i| i.id == "remote_and_fullscreen")
            .unwrap();
        assert_eq!(remote.status, CheckStatus::Warn);
        assert!(remote.detail.contains("WDA_EXCLUDEFROMCAPTURE"));

        let sec = report
            .items
            .iter()
            .find(|i| i.id == "security_and_uipi")
            .unwrap();
        assert_eq!(sec.status, CheckStatus::Warn);
        assert_eq!(sec.action, Some(FixAction::OpenWindowsSecurity));
    }

    #[test]
    fn evaluate_flags_old_win10_and_subtle_default_parameters() {
        let mut snap = healthy_snapshot();
        snap.os_build = 17763; // LTSC 2019 (1809)
        snap.os_display_version = "1809".to_string();
        snap.capture_excluded = false;
        snap.duration_ms = 220;
        snap.float_distance = 7.0;
        snap.monitor_count = 2;

        let report = evaluate_environment(&snap);
        let os = report.items.iter().find(|i| i.id == "os_version").unwrap();
        assert_eq!(os.status, CheckStatus::Warn);
        assert_eq!(os.action, Some(FixAction::OpenWindowsUpdate));

        let cfg = report.items.iter().find(|i| i.id == "config_state").unwrap();
        assert_eq!(cfg.status, CheckStatus::Ok);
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
