//! 运行时 `dlopen` GTK3 的最小绑定：构建不需要 `-dev` 包，系统没有 GTK 时可优雅回退。

use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};

pub(super) type Widget = *mut c_void;
pub(super) type Callback = unsafe extern "C" fn(Widget, *mut c_void);
pub(super) type Tick = unsafe extern "C" fn(*mut c_void) -> c_int;

extern "C" {
    fn dlopen(file: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
}

const RTLD_NOW: c_int = 2;
const RTLD_GLOBAL: c_int = 0x100;

/// `GtkTextIter` 是调用方分配的不透明结构（64 位下 80 字节）；留足余量。
#[repr(C, align(8))]
pub(super) struct TextIter([u64; 16]);

impl TextIter {
    pub fn zeroed() -> Self {
        Self([0; 16])
    }
}

macro_rules! bindings {
    ($($name:ident($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        pub(super) struct Gtk {
            $(pub $name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
        }

        impl Gtk {
            /// 加载 GTK3 及其依赖中的全部符号。
            pub fn load() -> Result<Self, String> {
                // SAFETY: 库名与模式有效；句柄在进程存活期间一直保留。
                let lib = unsafe { dlopen(c"libgtk-3.so.0".as_ptr(), RTLD_NOW | RTLD_GLOBAL) };
                if lib.is_null() {
                    return Err("未安装 GTK3（libgtk-3.so.0）".into());
                }
                Ok(Self {
                    $($name: {
                        let symbol = concat!(stringify!($name), "\0");
                        // SAFETY: symbol 以 NUL 结尾；dlsym 会连同 GLib/GObject 依赖一起查找。
                        let ptr = unsafe { dlsym(lib, symbol.as_ptr().cast()) };
                        if ptr.is_null() {
                            return Err(format!("GTK 缺少符号 {}", stringify!($name)));
                        }
                        // SAFETY: 签名与 GTK3 / GLib 头文件声明一致。
                        unsafe {
                            std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(ptr)
                        }
                    },)*
                })
            }
        }
    };
}

bindings! {
    gtk_init_check(*mut c_int, *mut *mut *mut c_char) -> c_int;
    gtk_main();
    gtk_main_quit();
    gtk_window_new(c_int) -> Widget;
    gtk_window_set_title(Widget, *const c_char);
    gtk_window_set_default_size(Widget, c_int, c_int);
    gtk_window_set_position(Widget, c_int);
    gtk_window_set_icon_name(Widget, *const c_char);
    gtk_window_present(Widget);
    gtk_entry_new() -> Widget;
    gtk_entry_set_placeholder_text(Widget, *const c_char);
    gtk_widget_grab_focus(Widget);
    gtk_label_set_selectable(Widget, c_int);
    gtk_box_new(c_int, c_int) -> Widget;
    gtk_box_pack_start(Widget, Widget, c_int, c_int, c_uint);
    gtk_box_pack_end(Widget, Widget, c_int, c_int, c_uint);
    gtk_grid_new() -> Widget;
    gtk_grid_attach(Widget, Widget, c_int, c_int, c_int, c_int);
    gtk_grid_set_row_spacing(Widget, c_uint);
    gtk_grid_set_column_spacing(Widget, c_uint);
    gtk_notebook_new() -> Widget;
    gtk_notebook_append_page(Widget, Widget, Widget) -> c_int;
    gtk_notebook_set_current_page(Widget, c_int);
    gtk_label_new(*const c_char) -> Widget;
    gtk_label_set_text(Widget, *const c_char);
    gtk_label_set_xalign(Widget, f32);
    gtk_label_set_line_wrap(Widget, c_int);
    gtk_check_button_new_with_label(*const c_char) -> Widget;
    gtk_toggle_button_get_active(Widget) -> c_int;
    gtk_toggle_button_set_active(Widget, c_int);
    gtk_button_new_with_label(*const c_char) -> Widget;
    gtk_scale_new_with_range(c_int, f64, f64, f64) -> Widget;
    gtk_scale_set_digits(Widget, c_int);
    gtk_scale_set_value_pos(Widget, c_int);
    gtk_range_get_value(Widget) -> f64;
    gtk_range_set_value(Widget, f64);
    gtk_combo_box_text_new() -> Widget;
    gtk_combo_box_text_append_text(Widget, *const c_char);
    gtk_combo_box_get_active(Widget) -> c_int;
    gtk_combo_box_set_active(Widget, c_int);
    gtk_text_view_new() -> Widget;
    gtk_text_view_set_editable(Widget, c_int);
    gtk_text_view_set_monospace(Widget, c_int);
    gtk_text_view_set_wrap_mode(Widget, c_int);
    gtk_text_view_set_left_margin(Widget, c_int);
    gtk_text_view_set_top_margin(Widget, c_int);
    gtk_text_view_get_buffer(Widget) -> Widget;
    gtk_text_buffer_set_text(Widget, *const c_char, c_int);
    gtk_text_buffer_get_bounds(Widget, *mut TextIter, *mut TextIter);
    gtk_text_buffer_get_text(Widget, *const TextIter, *const TextIter, c_int) -> *mut c_char;
    gtk_scrolled_window_new(Widget, Widget) -> Widget;
    gtk_scrolled_window_set_shadow_type(Widget, c_int);
    gtk_container_add(Widget, Widget);
    gtk_container_set_border_width(Widget, c_uint);
    gtk_widget_show_all(Widget);
    gtk_widget_set_hexpand(Widget, c_int);
    gtk_widget_set_sensitive(Widget, c_int);
    gtk_widget_set_tooltip_text(Widget, *const c_char);
    gtk_widget_get_style_context(Widget) -> Widget;
    gtk_style_context_add_class(Widget, *const c_char);
    g_signal_connect_data(Widget, *const c_char, Callback, *mut c_void, *const c_void, c_int) -> u64;
    g_timeout_add(c_uint, Tick, *mut c_void) -> c_uint;
    g_free(*mut c_void);
}

pub(super) fn c(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap_or_default()
}

/// 读取并释放 GTK 分配的字符串。
///
/// # Safety
/// `ptr` 必须为空或是由 GLib 分配、以 NUL 结尾且尚未释放的字符串。
pub(super) unsafe fn take_string(gtk: &Gtk, ptr: *mut c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let text = CStr::from_ptr(ptr).to_string_lossy().into_owned();
    (gtk.g_free)(ptr.cast());
    text
}
