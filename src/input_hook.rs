//! 全局低级键盘钩子模块（`WH_KEYBOARD_LL`）。
//!
//! 严格遵循非阻塞原则：
//! - 运行在独立的专用消息循环线程中，绝不执行任何 I/O、UIA 查询、抓屏或 Direct2D 渲染。
//! - 绝不在内存中持久化、打印或上报任何用户敲击的字符。
//! - 检测到退格、删除、导航键或组合快捷键时立即推送 `KeyPayload::Cancel`，瞬间撤回遮罩防残留。

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use crossbeam_channel::Sender;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, GetKeyboardLayout, MapVirtualKeyExW, ToUnicodeEx, HKL,
    MAPVK_VK_TO_VSC, VIRTUAL_KEY, VK_APPS, VK_BACK, VK_CAPITAL, VK_CONTROL, VK_DELETE, VK_DOWN,
    VK_END, VK_ESCAPE, VK_F1, VK_F24, VK_HOME, VK_INSERT, VK_LCONTROL, VK_LEFT, VK_LMENU,
    VK_LSHIFT, VK_LWIN, VK_MENU, VK_NEXT, VK_NUMLOCK, VK_PACKET, VK_PAUSE, VK_PRIOR, VK_RCONTROL,
    VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SCROLL, VK_SHIFT, VK_SNAPSHOT,
    VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetForegroundWindow, GetGUIThreadInfo, GetMessageW, GetWindowThreadProcessId,
    PostThreadMessageW, SetWindowsHookExW, GUITHREADINFO, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
    WH_KEYBOARD_LL, WM_KEYDOWN, WM_QUIT, WM_SYSKEYDOWN,
};

use crate::win_raii::OwnedHook;

/// 从键盘事件快速提取出的载荷。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyPayload {
    /// 可打印字符（包含英文字母、数字、标点，以及通过 `VK_PACKET` 上屏的汉字）。
    Char(char),
    /// 空格或回车键（用于捕获中文 IME 选词上屏与回车提交）。
    SpaceOrCommit,
    /// 退格、删除、方向/导航键、Esc、Tab 或组合快捷键：立即撤除活跃遮罩并更新基线。
    Cancel,
    /// 前台焦点窗口切换信号（用于在首键到来前预热文本与光标基线，防止首次切窗吞首字）。
    FocusChanged,
    /// 内部优雅退出信号，用于立即唤醒并终止后台定位线程。
    Shutdown,
}

/// 推入后台通道的瞬时按键事件。
#[derive(Debug, Clone, Copy)]
pub struct KeyInputEvent {
    pub payload: KeyPayload,
    pub fg_hwnd: isize,
    pub fg_tid: u32,
    pub is_vk_packet: bool,
    pub is_injected: bool,
    pub timestamp: Instant,
}

struct HookSharedState {
    tx: Sender<KeyInputEvent>,
    enabled: Arc<AtomicBool>,
}

static HOOK_STATE: OnceLock<HookSharedState> = OnceLock::new();
static HOOK_PHYSICAL_KEY_COUNT: AtomicU64 = AtomicU64::new(0);
static HOOK_INJECTED_KEY_COUNT: AtomicU64 = AtomicU64::new(0);
static HOOK_TRANSLATE_MISS_COUNT: AtomicU64 = AtomicU64::new(0);

/// 返回本次运行期间低级键盘钩子捕获到的物理按键按下次数（不记录任何键码或字符）。
pub fn physical_key_event_count() -> u64 {
    HOOK_PHYSICAL_KEY_COUNT.load(Ordering::Relaxed)
}

/// 返回本次运行期间捕获到的软件注入按键次数（例如远程桌面或虚拟键盘事件）。
pub fn injected_key_event_count() -> u64 {
    HOOK_INJECTED_KEY_COUNT.load(Ordering::Relaxed)
}

/// 返回低级键盘钩子中 `ToUnicodeEx` 未提取到可见字符的次数（用于调试诊断，不记录键码）。
pub fn translate_miss_count() -> u64 {
    HOOK_TRANSLATE_MISS_COUNT.load(Ordering::Relaxed)
}

/// 输入监听线程句柄，负责在退出时发送 `WM_QUIT` 并等待钩子卸载完成。
pub struct InputHookHandle {
    thread_id: Arc<AtomicU32>,
    join_handle: Option<JoinHandle<()>>,
}

impl InputHookHandle {
    /// 启动专用钩子线程并安装全局 `WH_KEYBOARD_LL`。
    pub fn start(tx: Sender<KeyInputEvent>, enabled: Arc<AtomicBool>) -> Result<Self, String> {
        let _ = HOOK_STATE.set(HookSharedState {
            tx,
            enabled: Arc::clone(&enabled),
        });

        let thread_id = Arc::new(AtomicU32::new(0));
        let tid_clone = Arc::clone(&thread_id);
        let (ready_tx, ready_rx) = crossbeam_channel::bounded::<Result<(), String>>(1);

        let join_handle = thread::Builder::new()
            .name("letterdance-input-hook".to_string())
            .spawn(move || {
                // SAFETY: `GetCurrentThreadId` 无前置条件，返回当前 OS 线程 ID。
                let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
                tid_clone.store(tid, Ordering::Release);

                // SAFETY: 全局低级键盘钩子 `WH_KEYBOARD_LL` 允许 `hmod` 传 `None`、`dwThreadId` 传 `0`；
                // 当前线程紧接着进入 `GetMessageW` 消息循环，`OwnedHook` 在循环退出后于同一线程卸载。
                let hook = unsafe {
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), None, 0)
                };

                let _owned_hook = match hook {
                    Ok(h) => {
                        let _ = ready_tx.send(Ok(()));
                        OwnedHook(h)
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("安装全局键盘钩子失败: {e}")));
                        return;
                    }
                };

                let mut msg = MSG::default();
                // SAFETY: 标准线程消息循环，收到 `WM_QUIT` 时返回 `0` 并安全退出，随即触发 `_owned_hook` Drop。
                while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {}
            })
            .map_err(|e| format!("无法创建键盘钩子线程: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                thread_id,
                join_handle: Some(join_handle),
            }),
            Ok(Err(err)) => {
                let _ = join_handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = join_handle.join();
                Err("键盘钩子线程初始化意外中断".to_string())
            }
        }
    }

    /// 向钩子线程投递 `WM_QUIT` 并等待 `UnhookWindowsHookEx` 完成。
    pub fn stop(&mut self) {
        let tid = self.thread_id.load(Ordering::Acquire);
        if tid != 0 {
            // SAFETY: 向已记录的输入钩子线程发送 `WM_QUIT`，唤醒其 `GetMessageW` 循环。
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for InputHookHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookKeyRoute {
    Ignore,
    Cancel,
    VkPacket(u16),
    SpaceOrCommit,
    TranslateVk,
}

#[inline]
fn classify_hook_key_route(vk: u32, scan_code: u32, has_shortcut_mod: bool) -> HookKeyRoute {
    if is_pure_modifier_or_function_key(vk) {
        return HookKeyRoute::Ignore;
    }
    if has_shortcut_mod || is_cancel_navigation_key(vk) {
        return HookKeyRoute::Cancel;
    }
    if vk == VK_PACKET.0 as u32 {
        return HookKeyRoute::VkPacket(scan_code as u16);
    }
    if vk == VK_SPACE.0 as u32 || vk == VK_RETURN.0 as u32 {
        return HookKeyRoute::SpaceOrCommit;
    }
    HookKeyRoute::TranslateVk
}

/// 低级键盘钩子回调：绝对不允许阻塞或执行任何耗时系统调用。
unsafe extern "system" fn low_level_keyboard_proc(
    n_code: i32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    // SAFETY: 遵循 Win32 钩子规范，当 `n_code < 0` 时必须直接透传给下一个钩子。
    if n_code < 0 {
        return unsafe { CallNextHookEx(None, n_code, w_param, l_param) };
    }

    let msg_id = w_param.0 as u32;
    if msg_id != WM_KEYDOWN && msg_id != WM_SYSKEYDOWN {
        return unsafe { CallNextHookEx(None, n_code, w_param, l_param) };
    }

    let Some(state) = HOOK_STATE.get() else {
        return unsafe { CallNextHookEx(None, n_code, w_param, l_param) };
    };

    // SAFETY: 当 `n_code >= 0` (`HC_ACTION`) 时，`l_param` 指向系统保证有效的 `KBDLLHOOKSTRUCT`。
    let kb = unsafe { &*(l_param.0 as *const KBDLLHOOKSTRUCT) };
    let is_injected = (kb.flags.0 & LLKHF_INJECTED.0) != 0;
    if is_injected {
        HOOK_INJECTED_KEY_COUNT.fetch_add(1, Ordering::Relaxed);
    } else {
        HOOK_PHYSICAL_KEY_COUNT.fetch_add(1, Ordering::Relaxed);
    }

    if !state.enabled.load(Ordering::Relaxed) {
        return unsafe { CallNextHookEx(None, n_code, w_param, l_param) };
    }

    let vk = kb.vkCode;
    let route = classify_hook_key_route(vk, kb.scanCode, is_shortcut_modifier_down());
    if route == HookKeyRoute::Ignore {
        return unsafe { CallNextHookEx(None, n_code, w_param, l_param) };
    }

    // SAFETY: `GetForegroundWindow` 与 `GetWindowThreadProcessId` 为轻量只读查询，无阻塞。
    let fg_hwnd = unsafe { GetForegroundWindow() };
    if fg_hwnd.0.is_null() {
        return unsafe { CallNextHookEx(None, n_code, w_param, l_param) };
    }
    let mut _pid: u32 = 0;
    // SAFETY: 读取前台窗口所属线程 ID 及其键盘布局。
    let fg_tid = unsafe { GetWindowThreadProcessId(fg_hwnd, Some(&mut _pid)) };

    match route {
        HookKeyRoute::Ignore => {}
        HookKeyRoute::Cancel => {
            let _ = state.tx.try_send(KeyInputEvent {
                payload: KeyPayload::Cancel,
                fg_hwnd: fg_hwnd.0 as isize,
                fg_tid,
                is_vk_packet: false,
                is_injected,
                timestamp: Instant::now(),
            });
        }
        HookKeyRoute::VkPacket(code_unit) => {
            if let Some(ch) = char::from_u32(code_unit as u32) {
                if !ch.is_control() && !ch.is_whitespace() {
                    let _ = state.tx.try_send(KeyInputEvent {
                        payload: KeyPayload::Char(ch),
                        fg_hwnd: fg_hwnd.0 as isize,
                        fg_tid,
                        is_vk_packet: true,
                        is_injected,
                        timestamp: Instant::now(),
                    });
                }
            }
        }
        HookKeyRoute::SpaceOrCommit => {
            // 同时允许物理与注入空格/回车键（适配远程桌面与虚拟键盘）。
            let _ = state.tx.try_send(KeyInputEvent {
                payload: KeyPayload::SpaceOrCommit,
                fg_hwnd: fg_hwnd.0 as isize,
                fg_tid,
                is_vk_packet: false,
                is_injected,
                timestamp: Instant::now(),
            });
        }
        HookKeyRoute::TranslateVk => {
            // 在不更改系统键盘状态的前提下，结合前台/焦点线程键盘布局提取可见字符；
            // 不再丢弃非 VK_PACKET 注入键，兼容 ToDesk/向日葵/RDP/屏幕键盘/改键工具。
            if let Some(ch) = translate_vk_to_char(vk, kb.scanCode, fg_tid) {
                let _ = state.tx.try_send(KeyInputEvent {
                    payload: KeyPayload::Char(ch),
                    fg_hwnd: fg_hwnd.0 as isize,
                    fg_tid,
                    is_vk_packet: false,
                    is_injected,
                    timestamp: Instant::now(),
                });
            } else {
                HOOK_TRANSLATE_MISS_COUNT.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    // SAFETY: 完成轻量处理后立即交还系统钩子链，确保零按键卡顿。
    unsafe { CallNextHookEx(None, n_code, w_param, l_param) }
}

#[inline]
fn is_key_down(vk: VIRTUAL_KEY) -> bool {
    // SAFETY: `GetAsyncKeyState` 查询当前物理按键实时高位 `0x8000`，瞬时无阻塞。
    (unsafe { GetAsyncKeyState(vk.0 as i32) } as u16 & 0x8000) != 0
}

#[inline]
fn is_shortcut_modifier_down() -> bool {
    is_key_down(VK_CONTROL)
        || is_key_down(VK_LCONTROL)
        || is_key_down(VK_RCONTROL)
        || is_key_down(VK_MENU)
        || is_key_down(VK_LMENU)
        || is_key_down(VK_RMENU)
        || is_key_down(VK_LWIN)
        || is_key_down(VK_RWIN)
}

#[inline]
fn is_pure_modifier_or_function_key(vk: u32) -> bool {
    let v = VIRTUAL_KEY(vk as u16);
    if matches!(
        v,
        VK_SHIFT
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_CONTROL
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_MENU
            | VK_LMENU
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
            | VK_CAPITAL
            | VK_NUMLOCK
            | VK_SCROLL
            | VK_APPS
            | VK_SNAPSHOT
            | VK_PAUSE
    ) {
        return true;
    }

    if vk >= VK_F1.0 as u32 && vk <= VK_F24.0 as u32 {
        return true;
    }

    (0xA6..=0xB7).contains(&vk)
}

#[inline]
fn is_cancel_navigation_key(vk: u32) -> bool {
    let v = VIRTUAL_KEY(vk as u16);
    matches!(
        v,
        VK_BACK
            | VK_DELETE
            | VK_INSERT
            | VK_ESCAPE
            | VK_TAB
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_LEFT
            | VK_RIGHT
            | VK_UP
            | VK_DOWN
    )
}

fn resolve_foreground_hkl(fg_tid: u32) -> HKL {
    // SAFETY: 查询前台线程当前活动键盘布局句柄 `HKL`。
    let mut hkl = unsafe { GetKeyboardLayout(fg_tid) };
    if hkl.0.is_null() && fg_tid != 0 {
        let mut gi = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: 对 UWP/宿主窗口，尝试获取真实焦点子控件线程的键盘布局。
        if unsafe { GetGUIThreadInfo(fg_tid, &mut gi) }.is_ok() && !gi.hwndFocus.0.is_null() {
            // SAFETY: 查询焦点控件所属线程 ID。
            let focus_tid = unsafe { GetWindowThreadProcessId(gi.hwndFocus, None) };
            if focus_tid != 0 {
                // SAFETY: 读取焦点控件线程键盘布局。
                hkl = unsafe { GetKeyboardLayout(focus_tid) };
            }
        }
    }
    if hkl.0.is_null() {
        // SAFETY: 最终回退当前钩子线程键盘布局（如独立注入会话）。
        hkl = unsafe { GetKeyboardLayout(0) };
    }
    hkl
}

#[inline]
fn translate_vk_to_char(vk: u32, scan_code: u32, fg_tid: u32) -> Option<char> {
    let mut key_state = [0u8; 256];
    if is_key_down(VK_SHIFT) || is_key_down(VK_LSHIFT) || is_key_down(VK_RSHIFT) {
        key_state[VK_SHIFT.0 as usize] = 0x80;
    }
    // SAFETY: `GetKeyState(VK_CAPITAL)` 低位 `0x0001` 表示 CapsLock 锁定状态。
    let caps_state = unsafe { GetKeyState(VK_CAPITAL.0 as i32) } as u16;
    if (caps_state & 0x0001) != 0 {
        key_state[VK_CAPITAL.0 as usize] = 0x01;
    }

    let hkl = resolve_foreground_hkl(fg_tid);
    let resolved_scan = if scan_code == 0 {
        // SAFETY: 为 `scan_code == 0` 的软件注入/无障碍键盘补全标准扫描码，纯只读映射。
        unsafe { MapVirtualKeyExW(vk, MAPVK_VK_TO_VSC, hkl) }
    } else {
        scan_code
    };
    let mut utf16_buf = [0u16; 8];

    // SAFETY: `wFlags = 0x4`（Windows 10 1607+ 支持）表示不修改任何内部键盘/死键状态；
    // `key_state` 与 `utf16_buf` 均为长度充足的栈数组。
    let count = unsafe { ToUnicodeEx(vk, resolved_scan, &key_state, &mut utf16_buf, 0x4, hkl) };
    if count <= 0 {
        return None;
    }

    let len = (count as usize).min(utf16_buf.len());
    let decoded = char::decode_utf16(utf16_buf[..len].iter().copied())
        .next()?
        .ok()?;
    if decoded.is_control() || decoded.is_whitespace() {
        return None;
    }
    Some(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_classifier_accepts_regular_keys_without_dropping_injected() {
        assert_eq!(
            classify_hook_key_route('A' as u32, 0x1E, false),
            HookKeyRoute::TranslateVk
        );
        assert_eq!(
            classify_hook_key_route(VK_SPACE.0 as u32, 0x39, false),
            HookKeyRoute::SpaceOrCommit
        );
        assert_eq!(
            classify_hook_key_route(VK_RETURN.0 as u32, 0x1C, false),
            HookKeyRoute::SpaceOrCommit
        );
        assert_eq!(
            classify_hook_key_route(VK_PACKET.0 as u32, 0x4F60, false),
            HookKeyRoute::VkPacket(0x4F60)
        );
        assert_eq!(
            classify_hook_key_route('A' as u32, 0x1E, true),
            HookKeyRoute::Cancel
        );
        assert_eq!(
            classify_hook_key_route(VK_BACK.0 as u32, 0x0E, false),
            HookKeyRoute::Cancel
        );
        assert_eq!(
            classify_hook_key_route(VK_LSHIFT.0 as u32, 0x2A, false),
            HookKeyRoute::Ignore
        );
        assert_eq!(
            classify_hook_key_route(VK_NUMLOCK.0 as u32, 0x45, false),
            HookKeyRoute::Ignore
        );
    }

    #[test]
    fn translate_vk_resolves_scan_code_zero_ascii_letter() {
        let ch = translate_vk_to_char('A' as u32, 0, 0);
        assert!(matches!(ch, Some('a') | Some('A')), "got {ch:?}");
    }
}
