//! Win32 / GDI / COM / SAFEARRAY 资源 RAII 守卫集合。
//!
//! 所有直接持有系统句柄、COM 初始化状态、GDI 位图/DC 或 UIA SAFEARRAY 的资源
//! 均通过本模块的封装结构体管理生命周期，确保在作用域结束或发生早退时由 `Drop`
//! 按正确顺序释放，避免任何句柄泄漏、GDI 泄漏或 COM 内存泄漏。

use std::ffi::c_void;
use std::ptr;

use windows::core::Result;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HINSTANCE, HWND, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HFONT, HGDIOBJ,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT, SAFEARRAY};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElemsize,
    SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayUnaccessData,
};
use windows::Win32::System::Registry::{RegCloseKey, HKEY};
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, DestroyMenu, DestroyWindow, IsWindow, UnhookWindowsHookEx, HHOOK, HICON, HMENU,
};

/// COM 套间初始化 RAII 守卫。
///
/// 仅当 `CoInitializeEx` 返回 `S_OK` 或 `S_FALSE` 时才在 `Drop` 中调用 `CoUninitialize`；
/// 若当前线程已以不同套间模式初始化（`RPC_E_CHANGED_MODE`），绝不错误配对释放。
pub struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    /// 以指定套间模型初始化当前线程的 COM 环境。
    pub fn init(coinit: COINIT) -> Result<Self> {
        // SAFETY: `pvReserved` 按文档规定传 `None`，`coinit` 为合法的 `COINIT` 枚举值。
        let hr = unsafe { CoInitializeEx(None, coinit) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // 当前线程已由宿主或运行库以另一种套间初始化，COM 环境可用，但不能由本守卫释放。
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(windows::core::Error::from(hr))
        }
    }

    /// 初始化为多线程套间（MTA），适用于 UI Automation 客户端后台线程。
    pub fn init_mta() -> Result<Self> {
        use windows::Win32::System::Com::COINIT_MULTITHREADED;
        Self::init(COINIT_MULTITHREADED)
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: 与同一线程上成功返回 `S_OK`/`S_FALSE` 的 `CoInitializeEx` 严格配对。
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// 内核句柄 RAII 守卫（如 `CreateMutexW`、`OpenProcess` 返回的 `HANDLE`）。
pub struct OwnedHandle(pub HANDLE);

impl OwnedHandle {
    pub fn is_valid(&self) -> bool {
        !self.0.is_invalid() && !self.0.0.is_null()
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if self.is_valid() {
            // SAFETY: 句柄经检查非空且非 `INVALID_HANDLE_VALUE`，由本结构体独占所有权。
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// 全局钩子句柄 RAII 守卫（`SetWindowsHookExW`）。
pub struct OwnedHook(pub HHOOK);

impl Drop for OwnedHook {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: 钩子在安装线程的消息循环结束后于同一线程卸载。
            unsafe {
                let _ = UnhookWindowsHookEx(self.0);
            }
        }
    }
}

/// 窗口句柄 RAII 守卫（`CreateWindowExW`）。
pub struct OwnedWindow(pub HWND);

impl OwnedWindow {
    pub fn hwnd(&self) -> HWND {
        self.0
    }
}

impl Drop for OwnedWindow {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            // SAFETY: 仅在目标仍为有效窗口句柄时调用 `DestroyWindow`，且必须在创建线程执行。
            unsafe {
                if IsWindow(self.0).as_bool() {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
    }
}

/// 图标句柄 RAII 守卫（`CreateIconIndirect`）。
pub struct OwnedIcon(pub HICON);

impl OwnedIcon {
    pub fn hicon(&self) -> HICON {
        self.0
    }
}

impl Drop for OwnedIcon {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `self.0` 为本结构体独占的动态创建图标句柄，需通过 `DestroyIcon` 释放。
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }
}

/// 临时 GDI 位图句柄 RAII 守卫（确保中间创建的 `HBITMAP` 不泄漏）。
pub struct OwnedBitmap(pub HBITMAP);

impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: 位图未选入任何 DC，可安全通过 `DeleteObject` 销毁。
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0 .0));
            }
        }
    }
}

/// GDI 字体句柄 RAII 守卫（确保设置小窗等创建字体在销毁后自动释放）。
pub struct OwnedFont(pub HFONT);

impl OwnedFont {
    pub fn hfont(&self) -> HFONT {
        self.0
    }
}

impl Drop for OwnedFont {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `self.0` 为本结构体独占的动态创建字体句柄，需在关联控件销毁后 `DeleteObject`。
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0 .0));
            }
        }
    }
}

/// 弹出菜单句柄 RAII 守卫（`CreatePopupMenu`）。
///
/// 根据 Win32 规范，销毁父菜单时会自动销毁所有已通过 `AppendMenuW(MF_POPUP)` 挂载的子菜单，
/// 因此仅顶层弹出菜单及尚未挂载前的子菜单需要持有 `OwnedMenu`。
pub struct OwnedMenu(pub HMENU);

impl OwnedMenu {
    /// 移交菜单所有权（例如将其作为子菜单挂载到父菜单后调用）。
    pub fn into_raw(mut self) -> HMENU {
        let raw = self.0;
        self.0 = HMENU::default();
        raw
    }
}

impl Drop for OwnedMenu {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: 菜单句柄有效且未被挂载至其他父菜单释放。
            unsafe {
                let _ = DestroyMenu(self.0);
            }
        }
    }
}

/// 注册表键句柄 RAII 守卫（`RegOpenKeyExW`）。
pub struct OwnedRegKey(pub HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `self.0` 为已成功打开的 `HKEY`，由本守卫负责关闭。
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

/// 全局热键注册 RAII 守卫（`RegisterHotKey`）。
pub struct HotKeyGuard {
    hwnd: HWND,
    id: i32,
}

impl HotKeyGuard {
    pub fn register(hwnd: HWND, id: i32, modifiers: HOT_KEY_MODIFIERS, vk: u32) -> Result<Self> {
        // SAFETY: `hwnd` 为有效隐藏控制窗口句柄，热键 ID 在该窗口内唯一。
        unsafe {
            RegisterHotKey(hwnd, id, modifiers, vk)?;
        }
        Ok(Self { hwnd, id })
    }
}

impl Drop for HotKeyGuard {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            // SAFETY: `hwnd` 仍处于有效窗口生命周期内时注销先前注册的热键。
            unsafe {
                if IsWindow(self.hwnd).as_bool() {
                    let _ = UnregisterHotKey(self.hwnd, self.id);
                }
            }
        }
    }
}

/// 屏幕设备上下文 RAII 守卫（`GetDC(None)` -> `ReleaseDC(None, hdc)`），用于安全抓屏。
pub struct ScreenDcGuard(HDC);

impl ScreenDcGuard {
    pub fn acquire() -> Result<Self> {
        // SAFETY: 传 `None` 获取整个虚拟桌面屏幕 DC，必须由 `Drop` 配对调用 `ReleaseDC`。
        let hdc = unsafe { GetDC(None) };
        if hdc.is_invalid() || hdc.0.is_null() {
            return Err(windows::core::Error::from_win32());
        }
        Ok(Self(hdc))
    }

    pub fn hdc(&self) -> HDC {
        self.0
    }
}

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: 与 `GetDC(None)` 严格配对释放屏幕 DC。
            unsafe {
                let _ = ReleaseDC(None, self.0);
            }
        }
    }
}

/// 离屏 32bpp 预乘 Alpha `DIBSection` 表面，专供 Direct2D `ID2D1DCRenderTarget`
/// 结合 `UpdateLayeredWindow` 实现抗锯齿透明分层窗口渲染，也可作为抓屏目标缓冲。
pub struct LayeredSurface {
    hdc_mem: HDC,
    hbitmap: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
}

impl LayeredSurface {
    /// 创建指定像素尺寸的顶向下 32bpp BGRA 预乘 Alpha 位图与内存 DC。
    pub fn new(width: i32, height: i32) -> Result<Self> {
        let width = width.max(1);
        let height = height.max(1);

        // SAFETY: 传 `HDC::default()` 创建与屏幕颜色格式兼容的内存 DC，失败则返回零句柄。
        let hdc_mem = unsafe { CreateCompatibleDC(HDC::default()) };
        if hdc_mem.is_invalid() || hdc_mem.0.is_null() {
            return Err(windows::core::Error::from_win32());
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // 负高度表示 Top-Down DIB，原点位于左上角，与 Direct2D 坐标系一致。
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut c_void = ptr::null_mut();
        // SAFETY: `bmi` 为合法初始化的 32bpp `BITMAPINFO`，`bits` 接收 GDI 管理的像素缓冲区指针。
        let hbitmap = match unsafe {
            CreateDIBSection(hdc_mem, &bmi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0)
        } {
            Ok(bmp) if !bmp.is_invalid() && !bmp.0.is_null() => bmp,
            Ok(_) => {
                // SAFETY: `CreateDIBSection` 未返回有效位图，立即释放已创建的 `hdc_mem`。
                unsafe {
                    let _ = DeleteDC(hdc_mem);
                }
                return Err(windows::core::Error::from_win32());
            }
            Err(err) => {
                // SAFETY: 创建失败时清理已创建的内存 DC，防止 GDI 泄漏。
                unsafe {
                    let _ = DeleteDC(hdc_mem);
                }
                return Err(err);
            }
        };

        // SAFETY: `hdc_mem` 与 `hbitmap` 均已验证有效，记录原对象用于析构恢复。
        let old_obj = unsafe { SelectObject(hdc_mem, HGDIOBJ(hbitmap.0)) };

        Ok(Self {
            hdc_mem,
            hbitmap,
            old_obj,
            bits: bits as *mut u8,
            width,
            height,
        })
    }

    pub fn hdc(&self) -> HDC {
        self.hdc_mem
    }

    pub fn width(&self) -> i32 {
        self.width
    }

    pub fn height(&self) -> i32 {
        self.height
    }

    /// 返回顶向下 BGRA 像素缓冲的只读视图（每像素 4 字节，共 `width * height * 4` 字节）。
    pub fn as_bytes(&self) -> &[u8] {
        if self.bits.is_null() || self.width <= 0 || self.height <= 0 {
            return &[];
        }
        let len = (self.width as usize) * (self.height as usize) * 4;
        // SAFETY: `self.bits` 由 `CreateDIBSection` 分配，在 `self.hbitmap` 存活期内有效且精确包含 `len` 字节。
        unsafe { std::slice::from_raw_parts(self.bits, len) }
    }
}

impl Drop for LayeredSurface {
    fn drop(&mut self) {
        // SAFETY: 必须严格按「恢复旧 GDI 对象 -> 删除位图 -> 删除内存 DC」顺序释放，
        // 若直接删除仍被 DC 选中的位图会导致 GDI 对象句柄泄漏或删除失败。
        unsafe {
            if !self.hdc_mem.is_invalid() && !self.hdc_mem.0.is_null() {
                if !self.old_obj.is_invalid() && !self.old_obj.0.is_null() {
                    let _ = SelectObject(self.hdc_mem, self.old_obj);
                }
                if !self.hbitmap.is_invalid() && !self.hbitmap.0.is_null() {
                    let _ = DeleteObject(HGDIOBJ(self.hbitmap.0));
                }
                let _ = DeleteDC(self.hdc_mem);
            }
        }
    }
}

/// UI Automation `SAFEARRAY` 裸指针 RAII 守卫，确保自动调用 `SafeArrayDestroy`。
pub struct OwnedSafeArray(*mut SAFEARRAY);

impl OwnedSafeArray {
    /// 接管 COM 返回的 `*mut SAFEARRAY` 所有权（允许为空指针，将安全忽略）。
    pub fn from_raw(ptr: *mut SAFEARRAY) -> Self {
        Self(ptr)
    }

    /// 读取 1D `VT_R8` (`f64`) 数组中的全部矩形边界数据 `[left, top, width, height, ...]`。
    pub fn read_f64_vec(&self) -> Result<Vec<f64>> {
        if self.0.is_null() {
            return Ok(Vec::new());
        }

        // SAFETY: `self.0` 非空；先检查维数和元素字节宽度，防止非 1D 或非 `f64` SAFEARRAY 触发越界读。
        let dim = unsafe { SafeArrayGetDim(self.0) };
        let elem_size = unsafe { SafeArrayGetElemsize(self.0) } as usize;
        if dim != 1 || elem_size != std::mem::size_of::<f64>() {
            return Ok(Vec::new());
        }

        // SAFETY: `self.0` 已验证为一维 `f64` 数组。
        let lbound = unsafe { SafeArrayGetLBound(self.0, 1)? };
        // SAFETY: 同上，查询第一维上界。
        let ubound = unsafe { SafeArrayGetUBound(self.0, 1)? };
        if ubound < lbound {
            return Ok(Vec::new());
        }

        let count_i64 = (ubound as i64) - (lbound as i64) + 1;
        if count_i64 <= 0 || count_i64 > 65_536 {
            return Ok(Vec::new());
        }
        let count = count_i64 as usize;

        let _lock = SafeArrayLockGuard::lock(self.0)?;
        let data_ptr = _lock.data_ptr as *const f64;
        if data_ptr.is_null() {
            return Ok(Vec::new());
        }

        // SAFETY: `_lock` 已通过 `SafeArrayAccessData` 锁定底层数据缓冲区，
        // 元素类型为 `f64` 且数量由 `lbound..=ubound` 严格限定。
        let slice = unsafe { std::slice::from_raw_parts(data_ptr, count) };
        Ok(slice.to_vec())
    }
}

impl Drop for OwnedSafeArray {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 释放 UIA COM 方法分配的 `SAFEARRAY` 内存，避免跨进程/本进程堆泄漏。
            unsafe {
                let _ = SafeArrayDestroy(self.0);
            }
            self.0 = ptr::null_mut();
        }
    }
}

struct SafeArrayLockGuard {
    sa: *mut SAFEARRAY,
    data_ptr: *mut c_void,
}

impl SafeArrayLockGuard {
    fn lock(sa: *mut SAFEARRAY) -> Result<Self> {
        let mut data_ptr: *mut c_void = ptr::null_mut();
        // SAFETY: `sa` 非空，锁定后必须由 `Drop` 配对调用 `SafeArrayUnaccessData`。
        unsafe {
            SafeArrayAccessData(sa, &mut data_ptr)?;
        }
        Ok(Self { sa, data_ptr })
    }
}

impl Drop for SafeArrayLockGuard {
    fn drop(&mut self) {
        if !self.sa.is_null() {
            // SAFETY: 释放由 `SafeArrayAccessData` 加上的访问锁。
            unsafe {
                let _ = SafeArrayUnaccessData(self.sa);
            }
        }
    }
}

/// 获取当前可执行文件模块实例句柄。
pub fn current_module_instance() -> HINSTANCE {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    // SAFETY: 传 `None` 获取当前进程主模块句柄，属于只读查询。
    let hmodule = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
    HINSTANCE(hmodule.0)
}

/// 构造 Win32 `MAKEINTRESOURCEW(id)` 整数资源序数指针（精确保持低 16 位序数值，
/// 避免误用 `ptr::dangling::<u16>()` 导致地址变成 `align_of::<u16>() == 2`）。
#[inline]
const fn make_int_resource_w(id: u16) -> windows::core::PCWSTR {
    windows::core::PCWSTR(ptr::without_provenance(id as usize))
}

/// 从可执行文件内嵌资源 (ID=1) 加载共享应用图标供 `WNDCLASSEXW` 使用；
/// 使用 `LR_SHARED` 标志，无需也不应手动调用 `DestroyIcon`。
pub fn load_app_icon(hinstance: HINSTANCE, small: bool) -> HICON {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, LoadImageW, IMAGE_ICON, LR_SHARED, SM_CXICON, SM_CXSMICON, SM_CYICON,
        SM_CYSMICON,
    };
    let (cx, cy) = if small {
        // SAFETY: `GetSystemMetrics` 为无副作用只读系统尺寸查询。
        unsafe { (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON)) }
    } else {
        // SAFETY: `GetSystemMetrics` 为无副作用只读系统尺寸查询。
        unsafe { (GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CYICON)) }
    };
    // SAFETY: `make_int_resource_w(1)` 对应 `MAKEINTRESOURCEW(1)`，`LR_SHARED` 返回系统托管共享句柄。
    match unsafe {
        LoadImageW(
            hinstance,
            make_int_resource_w(1),
            IMAGE_ICON,
            cx,
            cy,
            LR_SHARED,
        )
    } {
        Ok(h) => HICON(h.0),
        Err(_) => HICON::default(),
    }
}

// ===================== 缺陷复现测试（在原始代码 9bceaaa 上失败，修复后通过） =====================
#[cfg(test)]
mod bug_proofs {
    use super::*;
    use windows::Win32::System::Com::SAFEARRAYBOUND;

    #[link(name = "oleaut32")]
    extern "system" {
        fn SafeArrayCreate(
            vt: u16,
            cdims: u32,
            rgsabound: *const SAFEARRAYBOUND,
        ) -> *mut SAFEARRAY;
        fn SafeArrayCreateVector(vt: u16, llbound: i32, celements: u32) -> *mut SAFEARRAY;
        fn SafeArrayPutElement(
            psa: *mut SAFEARRAY,
            rgindices: *const i32,
            pv: *const c_void,
        ) -> i32;
    }

    const VT_I4_U16: u16 = 3;
    const VT_R8_U16: u16 = 5;

    /// BUG-20：`OwnedSafeArray::read_f64_vec` 未校验维数和单元素字节大小，
    /// 遇到 2D 数组或 `VT_I4` 整数数组时会将其强转为 `*const f64` 越界读取垃圾坐标。
    #[test]
    fn bug20_safearray_rejects_non_f64_and_multidim_arrays() {
        // 1. 2D VT_R8 数组（dim == 2）：绝不能按 1D 读取
        let bounds = [
            SAFEARRAYBOUND { cElements: 2, lLbound: 0 },
            SAFEARRAYBOUND { cElements: 2, lLbound: 0 },
        ];
        let sa_2d = OwnedSafeArray::from_raw(unsafe {
            SafeArrayCreate(VT_R8_U16, 2, bounds.as_ptr())
        });
        assert_eq!(sa_2d.read_f64_vec().unwrap(), Vec::<f64>::new());

        // 2. 1D VT_I4 数组（1 个 4 字节整数）：旧代码会按 8 字节 f64 越界读出 1 个元素
        let sa_i4 = OwnedSafeArray::from_raw(unsafe { SafeArrayCreateVector(VT_I4_U16, 0, 1) });
        assert_eq!(sa_i4.read_f64_vec().unwrap(), Vec::<f64>::new());

        // 3. 合法 1D VT_R8 数组 [10.0, 20.0, 30.0, 40.0] 必须完整正确读回
        let sa_f64 = OwnedSafeArray::from_raw(unsafe { SafeArrayCreateVector(VT_R8_U16, 0, 4) });
        for (i, val) in [10.0f64, 20.0, 30.0, 40.0].iter().enumerate() {
            let idx = i as i32;
            let hr = unsafe {
                SafeArrayPutElement(sa_f64.0, &idx, val as *const f64 as *const c_void)
            };
            assert_eq!(hr, 0);
        }
        assert_eq!(sa_f64.read_f64_vec().unwrap(), vec![10.0, 20.0, 30.0, 40.0]);
    }

    #[test]
    fn load_app_icon_handles_missing_resource_gracefully() {
        assert_eq!(make_int_resource_w(1).0 as usize, 1);
        assert_eq!(make_int_resource_w(14).0 as usize, 14);
        let hinst = current_module_instance();
        let _big = load_app_icon(hinst, false);
        let _small = load_app_icon(hinst, true);
    }
}
