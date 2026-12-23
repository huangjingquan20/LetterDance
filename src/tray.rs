//! 纯 Win32 系统托盘图标（内存程序化生成）、右键菜单、全局快捷键与外部配置打开模块。

use std::ffi::c_void;
use std::path::Path;
use std::ptr;

use windows::core::{w, HSTRING, PCWSTR, Result};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, POINT, TRUE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateCompatibleDC, CreateDIBSection, DeleteDC, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HDC,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
};
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, GetCursorPos, PostMessageW,
    RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenu, ICONINFO, MF_CHECKED,
    MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, SW_SHOWNORMAL, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_NULL,
};

use crate::config::{Config, PerformanceTier};
use crate::win_raii::{HotKeyGuard, OwnedBitmap, OwnedIcon, OwnedMenu};

/// 托盘回调自定义窗口消息 ID。
pub const WM_APP_TRAY: u32 = WM_APP + 1;
/// 后台定位线程唤醒主渲染循环的自定义消息 ID。
pub const WM_APP_WAKE: u32 = WM_APP + 2;
/// 重复启动新实例时通知已运行实例唤起主体验窗的消息 ID。
pub const WM_APP_ACTIVATE_UI: u32 = WM_APP + 3;
/// 安装/升级/卸载程序向已运行实例（含管理员权限实例）发送的优雅退出请求消息 ID。
pub const WM_APP_REQUEST_EXIT: u32 = WM_APP + 4;
/// 配合 `WM_APP_REQUEST_EXIT` 校验的魔数 (`"LDEX"`)，避免无关广播消息误触发退出。
pub const EXIT_REQUEST_MAGIC: usize = 0x4C44_4558;

const TRAY_ICON_UID: u32 = 1001;
pub const HOTKEY_TOGGLE_ID: i32 = 1;

// 托盘菜单命令 ID
pub const CMD_TOGGLE_ENABLED: u16 = 2001;
pub const CMD_OPEN_SETTINGS: u16 = 2002;
pub const CMD_OPEN_ENV_CHECK: u16 = 2003;
pub const CMD_OPEN_PLAYGROUND: u16 = 2004;
pub const CMD_TIER_HIGH: u16 = 2020;
pub const CMD_TIER_BALANCED: u16 = 2021;
pub const CMD_TIER_ECO: u16 = 2022;
pub const CMD_OPEN_CONFIG: u16 = 2030;
pub const CMD_RELOAD_CONFIG: u16 = 2031;
pub const CMD_SYNC_UI_STATE: u16 = 2032;
pub const CMD_TOGGLE_AUTOSTART: u16 = 2040;
pub const CMD_TOGGLE_CAPTURE: u16 = 2041;
pub const CMD_EXIT: u16 = 2099;

/// 系统托盘与全局快捷键管理器。
pub struct TrayManager {
    hwnd: HWND,
    icon_enabled: OwnedIcon,
    icon_paused: OwnedIcon,
    taskbar_created_msg: u32,
    added: bool,
    _hotkey: Option<HotKeyGuard>,
}

impl TrayManager {
    pub fn new(hwnd: HWND, initial_enabled: bool) -> Result<Self> {
        let icon_enabled = create_tray_icon(true)?;
        let icon_paused = create_tray_icon(false)?;

        // 注册 Explorer 重启广播消息，以便任务栏重建后自动恢复托盘图标。
        // SAFETY: `RegisterWindowMessageW` 传入静态宽字符串常量。
        let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };

        // 注册全局开关键 `Ctrl + Alt + Shift + K`（`MOD_NOREPEAT` 防止长按连发抖动）。
        let hotkey = HotKeyGuard::register(
            hwnd,
            HOTKEY_TOGGLE_ID,
            MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
            b'K' as u32,
        )
        .ok();

        let mut mgr = Self {
            hwnd,
            icon_enabled,
            icon_paused,
            taskbar_created_msg,
            added: false,
            _hotkey: hotkey,
        };
        mgr.add_or_restore(initial_enabled);
        Ok(mgr)
    }

    pub fn taskbar_created_msg(&self) -> u32 {
        self.taskbar_created_msg
    }

    /// 添加托盘图标（或响应 `TaskbarCreated` 广播重建）。
    pub fn add_or_restore(&mut self, enabled: bool) {
        let nid = self.build_nid(enabled);
        // SAFETY: `nid.cbSize` 为精确结构体字节大小，`hwnd` 有效且图标句柄生命周期由 `self` 保证。
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool();
        self.added = ok;
    }

    /// 切换启用/暂停状态后刷新托盘图标与悬停提示文本。
    pub fn update_state(&mut self, enabled: bool) {
        if !self.added {
            self.add_or_restore(enabled);
            return;
        }
        let nid = self.build_nid(enabled);
        // SAFETY: 同上，更新已有托盘图标与 Tip。
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    /// 使用 `TPM_RETURNCMD` 在鼠标位置同步弹出 Win32 原生右键菜单并返回所选命令 ID（取消返回 0），
    /// 无需在持锁状态下回调 `WM_COMMAND`。
    pub fn show_tray_context_menu(hwnd: HWND, cfg: &Config, autostart: bool) -> Result<u16> {
        // SAFETY: `CreatePopupMenu` 创建菜单并交由 `OwnedMenu` 保证销毁。
        let menu = OwnedMenu(unsafe { CreatePopupMenu()? });
        // SAFETY: 性能档位子菜单在挂载至父菜单后由父菜单统一接管销毁。
        let tier_sub = OwnedMenu(unsafe { CreatePopupMenu()? });

        let toggle_flags = MF_STRING | if cfg.enabled { MF_CHECKED } else { MF_UNCHECKED };
        append_item(
            menu.0,
            toggle_flags,
            CMD_TOGGLE_ENABLED as usize,
            w!("启用打字动效  (Ctrl+Alt+Shift+K)"),
        )?;
        append_item(
            menu.0,
            MF_STRING,
            CMD_OPEN_SETTINGS as usize,
            w!("参数设置与试打体验…"),
        )?;
        append_item(
            menu.0,
            MF_STRING,
            CMD_OPEN_ENV_CHECK as usize,
            w!("运行状态与故障诊断…"),
        )?;

        append_item(
            menu.0,
            MF_STRING | if cfg.allow_screen_capture { MF_CHECKED } else { MF_UNCHECKED },
            CMD_TOGGLE_CAPTURE as usize,
            if cfg.allow_screen_capture {
                w!("录屏与共享可见动效（已开启）")
            } else {
                w!("录屏与共享可见动效（已关闭）")
            },
        )?;
        append_separator(menu.0)?;

        // 子菜单：性能档位
        let tiers = [
            (
                PerformanceTier::High,
                CMD_TIER_HIGH,
                w!("高刷流畅 (120 FPS)"),
            ),
            (
                PerformanceTier::Balanced,
                CMD_TIER_BALANCED,
                w!("均衡推荐 (60 FPS)"),
            ),
            (
                PerformanceTier::Eco,
                CMD_TIER_ECO,
                w!("极致省电 (30 FPS)"),
            ),
        ];
        for (tier, id, label) in tiers {
            let flag = MF_STRING
                | if cfg.performance_tier == tier {
                    MF_CHECKED
                } else {
                    MF_UNCHECKED
                };
            append_item(tier_sub.0, flag, id as usize, label)?;
        }
        let tier_sub_raw = tier_sub.into_raw();
        append_popup(menu.0, tier_sub_raw, w!("性能档位"))?;

        append_separator(menu.0)?;
        append_item(
            menu.0,
            MF_STRING,
            CMD_OPEN_CONFIG as usize,
            w!("打开配置文件 (config.toml)"),
        )?;
        append_item(
            menu.0,
            MF_STRING,
            CMD_RELOAD_CONFIG as usize,
            w!("重新加载配置"),
        )?;

        let autostart_flags = MF_STRING | if autostart { MF_CHECKED } else { MF_UNCHECKED };
        append_item(
            menu.0,
            autostart_flags,
            CMD_TOGGLE_AUTOSTART as usize,
            w!("开机自动启动"),
        )?;

        append_separator(menu.0)?;
        append_item(menu.0, MF_STRING, CMD_EXIT as usize, w!("退出 LetterDance"))?;

        let mut pt = POINT::default();
        // SAFETY: 读取当前鼠标物理坐标作为弹出菜单锚点。
        let selected_cmd = unsafe {
            let _ = GetCursorPos(&mut pt);
            // Win32 规范：弹出托盘菜单前需先将隐藏窗口设为前台，否则点击菜单外区域无法自动收起。
            let _ = SetForegroundWindow(hwnd);
            let ret = TrackPopupMenu(
                menu.0,
                TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                pt.x,
                pt.y,
                0,
                hwnd,
                None,
            );
            // Win32 规范：紧随 `TrackPopupMenu` 后投递 `WM_NULL`，防止二次右键响应迟滞。
            let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
            if ret.0 > 0 {
                ret.0 as u16
            } else {
                0
            }
        };

        Ok(selected_cmd)
    }

    fn build_nid(&self, enabled: bool) -> NOTIFYICONDATAW {
        let tip = if enabled {
            "LetterDance - 左键设置 / 中键暂停 / 右键菜单 (Ctrl+Alt+Shift+K)"
        } else {
            "LetterDance - 已暂停 (左键设置 / 中键恢复)"
        };

        // 先填充局部 UTF-16 数组再整体赋值给 `nid.szTip`，避免 packed struct 字段引用对齐错误 (E0793)。
        let mut tip_buf = [0u16; 128];
        for (idx, code) in tip.encode_utf16().take(127).enumerate() {
            tip_buf[idx] = code;
        }

        let mut nid = NOTIFYICONDATAW::default();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = self.hwnd;
        nid.uID = TRAY_ICON_UID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_APP_TRAY;
        nid.hIcon = if enabled {
            self.icon_enabled.hicon()
        } else {
            self.icon_paused.hicon()
        };
        nid.szTip = tip_buf;
        nid
    }
}

impl Drop for TrayManager {
    fn drop(&mut self) {
        if self.added {
            let mut nid = NOTIFYICONDATAW::default();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = TRAY_ICON_UID;
            // SAFETY: 退出时注销托盘图标，防止任务栏留下幽灵图标。
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            self.added = false;
        }
    }
}

/// 打开配置文件前若尚未落盘，应保存当前内存配置，避免覆盖用户刚调整的参数。
fn ensure_config_file_exists(path: &Path, current_cfg: &Config) {
    if !path.exists() {
        let _ = current_cfg.save_to(path);
    }
}

/// 使用系统默认编辑器打开 `config.toml`；若 Windows 未关联 `.toml` 扩展名则自动回退到记事本打开。
pub fn open_config_file(path: &Path, current_cfg: &Config) {
    ensure_config_file_exists(path, current_cfg);
    let path_h = HSTRING::from(path.as_os_str());
    // SAFETY: 优先用系统关联打开 `config.toml`；按 Win32 `ShellExecuteW` 规范返回值 <= 32 表示失败（如无关联 31）。
    let res = unsafe { ShellExecuteW(None, w!("open"), &path_h, None, None, SW_SHOWNORMAL) };
    if (res.0 as isize) <= 32 {
        let quoted_arg = HSTRING::from(format!("\"{}\"", path.display()));
        // SAFETY: 未关联 `.toml` 时回退调用系统记事本直接编辑该配置文件。
        unsafe {
            let _ = ShellExecuteW(
                None,
                w!("open"),
                w!("notepad.exe"),
                &quoted_arg,
                None,
                SW_SHOWNORMAL,
            );
        }
    }
}

fn append_item(
    menu: windows::Win32::UI::WindowsAndMessaging::HMENU,
    flags: windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS,
    id: usize,
    text: PCWSTR,
) -> Result<()> {
    // SAFETY: `menu` 有效，`text` 为以 NUL 结尾的宽字符串常量。
    unsafe { AppendMenuW(menu, flags, id, text) }
}

fn append_separator(menu: windows::Win32::UI::WindowsAndMessaging::HMENU) -> Result<()> {
    // SAFETY: 向有效菜单插入分隔线。
    unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, None) }
}

fn append_popup(
    parent: windows::Win32::UI::WindowsAndMessaging::HMENU,
    child: windows::Win32::UI::WindowsAndMessaging::HMENU,
    text: PCWSTR,
) -> Result<()> {
    // SAFETY: `child` 已由 `into_raw()` 移交所有权给 `parent`，挂载后销毁 `parent` 时会自动释放 `child`。
    unsafe { AppendMenuW(parent, MF_POPUP, child.0 as usize, text) }
}

/// 在内存中绘制 32×32 ARGB 托盘图标（无需外部 `.ico` 文件，保持单文件轻量）。
fn create_tray_icon(enabled: bool) -> Result<OwnedIcon> {
    const SIZE: i32 = 32;
    let mut pixels = vec![0u32; (SIZE * SIZE) as usize];

    let (bg_r, bg_g, bg_b) = if enabled {
        (59.0f32, 130.0f32, 246.0f32)
    } else {
        (100.0f32, 116.0f32, 139.0f32)
    };

    for y in 0..SIZE {
        for x in 0..SIZE {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;

            // 圆角方形底板（中心 16, 16，半宽 13.5，圆角半径 6.5）
            let d_box = sd_rounded_box(fx - 16.0, fy - 16.0, 13.5, 13.5, 6.5);
            let bg_alpha = (0.5 - d_box).clamp(0.0, 1.0);

            if bg_alpha <= 0.001 {
                continue;
            }

            // 内部律动字母“L”主干 + 右上角浮光圆点
            let in_vbar = fx >= 10.2 && fx <= 13.8 && fy >= 8.5 && fy <= 22.8;
            let in_hbar = fx >= 10.2 && fx <= 21.5 && fy >= 19.3 && fy <= 22.8;
            let dot_dist = ((fx - 20.8).powi(2) + (fy - 10.8).powi(2)).sqrt();
            let fg_alpha = if in_vbar || in_hbar {
                1.0
            } else {
                (2.9 - dot_dist).clamp(0.0, 1.0)
            };

            let r = (bg_r * (1.0 - fg_alpha) + 255.0 * fg_alpha).round() as u32;
            let g = (bg_g * (1.0 - fg_alpha) + 255.0 * fg_alpha).round() as u32;
            let b = (bg_b * (1.0 - fg_alpha) + 255.0 * fg_alpha).round() as u32;
            let a = (bg_alpha * 255.0).round() as u32;

            pixels[(y * SIZE + x) as usize] = (a << 24) | (r << 16) | (g << 8) | b;
        }
    }

    // 创建 32bpp DIBSection 写入颜色位图
    // SAFETY: 临时屏幕兼容内存 DC，在本函数内创建与销毁。
    let hdc_screen = unsafe { CreateCompatibleDC(HDC::default()) };
    if hdc_screen.is_invalid() || hdc_screen.0.is_null() {
        return Err(windows::core::Error::from_win32());
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIZE,
            biHeight: -SIZE,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits: *mut c_void = ptr::null_mut();
    // SAFETY: 创建 32x32 32bpp ARGB 位图，`bits` 接收系统分配缓冲指针。
    let color_bmp_res = unsafe {
        CreateDIBSection(
            hdc_screen,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            HANDLE::default(),
            0,
        )
    };
    // SAFETY: 释放仅用于创建 DIBSection 的临时 DC。
    unsafe {
        let _ = DeleteDC(hdc_screen);
    }

    let color_bmp = OwnedBitmap(color_bmp_res?);
    if !bits.is_null() {
        // SAFETY: `bits` 指向 `32 * 32` 个 `u32` BGRA 像素缓冲区，长度与 `pixels` 完全匹配。
        unsafe {
            ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u32, pixels.len());
        }
    }

    // 创建全零 1bpp 掩码位图（ARGB Alpha 通道已完整控制透明度）
    let mask_bytes = [0u8; 4 * 32];
    // SAFETY: 创建 32x32 1bpp 单色掩码位图，交由 `OwnedBitmap` 自动销毁。
    let mask_bmp = OwnedBitmap(unsafe {
        CreateBitmap(SIZE, SIZE, 1, 1, Some(mask_bytes.as_ptr() as *const c_void))
    });

    let icon_info = ICONINFO {
        fIcon: TRUE,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp.0,
        hbmColor: color_bmp.0,
    };

    // SAFETY: `CreateIconIndirect` 会深拷贝位图，返回独立 `HICON` 由 `OwnedIcon` 接管，
    // 函数返回时 `color_bmp` 和 `mask_bmp` 经 `OwnedBitmap::drop` 自动 `DeleteObject`，零 GDI 泄漏。
    let hicon = unsafe { CreateIconIndirect(&icon_info)? };
    Ok(OwnedIcon(hicon))
}

#[inline]
fn sd_rounded_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - bx + r;
    let qy = py.abs() - by + r;
    let out = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    out + inside - r
}

// ===================== 缺陷复现测试（在原始代码 9bceaaa 上失败，修复后通过） =====================
#[cfg(test)]
mod bug_proofs {
    use super::*;

    /// BUG-22：`config.toml` 被删除或尚未生成时点击「打开配置文件」，不应写出默认配置丢弃当前已调好的内存参数。
    #[test]
    fn bug22_open_config_preserves_active_settings_when_file_missing() {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("letter_dance_bug22_{uniq}.toml"));
        let _ = std::fs::remove_file(&path);

        let active = Config {
            duration_ms: 420,
            float_distance: 13.5,
            ..Config::default()
        };
        ensure_config_file_exists(&path, &active);

        let content = std::fs::read_to_string(&path).expect("应已写出配置文件");
        let _ = std::fs::remove_file(&path);
        let parsed: Config = toml::from_str(&content).unwrap();
        assert_eq!(parsed.duration_ms, 420, "不应丢失当前内存中的 duration_ms");
        assert!((parsed.float_distance - 13.5).abs() < 1e-4);
    }
}
