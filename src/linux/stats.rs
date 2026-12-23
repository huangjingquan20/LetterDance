//! 五阶段流水线计数。只记录次数、目标进程名与固定原因文字，绝不保存任何输入内容。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

macro_rules! counters {
    ($($name:ident),*) => {
        #[derive(Default)]
        pub(crate) struct Stats {
            $(pub $name: AtomicU64,)*
            /// (目标进程名, 固定原因)。
            last: Mutex<(String, &'static str)>,
        }

        impl Stats {
            /// `key=value` 行，供设置窗口经 IPC 读取。
            pub fn render(&self) -> String {
                let last = self.last.lock().unwrap_or_else(|e| e.into_inner());
                let mut out = String::new();
                $(out.push_str(&format!("{}={}\n", stringify!($name), self.$name.load(Ordering::Relaxed)));)*
                out.push_str(&format!("target={}\nreason={}\n", last.0, last.1));
                out
            }

            pub fn reset(&self) {
                $(self.$name.store(0, Ordering::Relaxed);)*
                *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
            }
        }
    };
}

counters!(
    physical_keys,
    received,
    blocked_fullscreen,
    blocked_blacklist,
    blocked_password,
    no_caret,
    caret_atspi,
    caret_visual,
    particle_batches,
    glyphs_spawned,
    overlay_frames
);

pub(crate) fn bump(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

impl Stats {
    pub fn note(&self, target: Option<&str>, reason: &'static str) {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(target) = target {
            last.0 = target
                .chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect();
        }
        last.1 = reason;
    }
}

/// 把 [`Stats::render`] 的结果排成界面上的五个阶段。
pub(super) fn describe(raw: &str) -> String {
    let get = |key: &str| {
        raw.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .unwrap_or("")
    };
    let or = |v: &str, empty: &str| if v.is_empty() { empty } else { v }.to_string();
    format!(
        "【5 阶段实时流水线计数（不记录任何输入内容）】\n\
         ① 物理按键捕获：{} 次\n\
         ② 定位线程接收：{} 次（拦截：全屏 {} / 黑名单 {} / 密码框 {} / 无光标 {}）\n\
         ③ 光标定位成功：AT-SPI {} 次 / 画面差分 {} 次\n\
         ④ 粒子批次生成：{} 批（{} 个字形）\n\
         ⑤ 浮层渲染帧数：{} 帧\n\
         最近目标进程：{}\n\
         最近状态原因：{}\n",
        get("physical_keys"),
        get("received"),
        get("blocked_fullscreen"),
        get("blocked_blacklist"),
        get("blocked_password"),
        get("no_caret"),
        get("caret_atspi"),
        get("caret_visual"),
        get("particle_batches"),
        get("glyphs_spawned"),
        get("overlay_frames"),
        or(get("target"), "尚无"),
        or(get("reason"), "尚无"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_render_describe_and_reset() {
        let s = Stats::default();
        bump(&s.physical_keys);
        bump(&s.blocked_password);
        s.note(Some("mousepad\nx"), "密码框隐私保护跳过");
        let text = describe(&s.render());
        assert!(text.contains("① 物理按键捕获：1 次"));
        assert!(text.contains("密码框 1"));
        assert!(text.contains("mousepadx") && text.contains("密码框隐私保护跳过"));
        s.reset();
        assert!(describe(&s.render()).contains("最近目标进程：尚无"));
    }
}
