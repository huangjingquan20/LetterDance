//! 固定相位的帧节拍器：下一帧总在“起点 + k × 间隔”的网格上，渲染耗时与按键插帧都不会累积漂移。

use std::time::{Duration, Instant};

use crate::config::PerformanceTier;

/// 精确到微秒的帧间隔（整毫秒的 8/16/33 会变成 125/62.5/30.3 FPS）。
pub(super) fn frame_interval(tier: PerformanceTier) -> Duration {
    Duration::from_micros(match tier {
        PerformanceTier::High => 8_333,
        PerformanceTier::Balanced => 16_667,
        PerformanceTier::Eco => 33_333,
    })
}

#[derive(Default)]
pub(super) struct Pacer {
    due: Option<Instant>,
}

impl Pacer {
    /// 下一帧的到期时间；`None` 表示空闲。
    pub fn due(&self) -> Option<Instant> {
        self.due
    }

    pub fn stop(&mut self) {
        self.due = None;
    }

    /// 在 `now` 渲染了一帧之后推进节拍。错过的节拍直接跳过（不补帧）；
    /// 按键触发的插帧发生在节拍之前时不改变相位。
    pub fn rendered(&mut self, now: Instant, interval: Duration) {
        let step = interval.as_nanos().max(1);
        self.due = Some(match self.due {
            None => now + interval,
            Some(due) if due <= now => {
                let missed = now.duration_since(due).as_nanos() / step;
                due + interval * (missed as u32 + 1)
            }
            // 插帧离下一拍太近时跳过那一拍，避免连续两帧几乎重叠。
            Some(due) if due - now < interval / 4 => due + interval,
            // 档位切到更高帧率时不必等完旧的长间隔。
            Some(due) if due - now > interval * 2 => now + interval,
            Some(due) => due,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_wakeups_never_drift_from_the_grid() {
        let interval = frame_interval(PerformanceTier::High);
        let t0 = Instant::now();
        let mut pacer = Pacer::default();
        pacer.rendered(t0, interval);
        for k in 1..1000u32 {
            // 每帧都晚醒 0~3ms。
            let late = Duration::from_micros(u64::from(k % 4) * 1000);
            pacer.rendered(t0 + interval * k + late, interval);
            assert_eq!(pacer.due(), Some(t0 + interval * (k + 1)));
        }
    }

    #[test]
    fn stalls_skip_frames_and_keystroke_frames_keep_phase() {
        let interval = Duration::from_millis(16);
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut pacer = Pacer::default();
        pacer.rendered(t0, interval);
        // 卡顿 3 帧半后回到同一网格。
        pacer.rendered(t0 + ms(72), interval);
        assert_eq!(pacer.due(), Some(t0 + ms(80)));
        // 中途按键插帧不改变相位。
        pacer.rendered(t0 + ms(70), interval);
        assert_eq!(pacer.due(), Some(t0 + ms(80)));
        // 紧贴下一拍的插帧吞掉那一拍。
        pacer.rendered(t0 + ms(78), interval);
        assert_eq!(pacer.due(), Some(t0 + ms(96)));
        pacer.stop();
        assert_eq!(pacer.due(), None);
    }

    #[test]
    fn tiers_hit_their_nominal_rates() {
        for (tier, fps) in [
            (PerformanceTier::High, 120.0),
            (PerformanceTier::Balanced, 60.0),
            (PerformanceTier::Eco, 30.0),
        ] {
            assert!((1.0 / frame_interval(tier).as_secs_f64() - fps).abs() < 0.01);
        }
    }
}
