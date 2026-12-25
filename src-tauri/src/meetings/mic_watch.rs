// 会议进行中的麦克风断流看门狗。
//
// 会议链路由麦克风 callback 驱动：麦克风一停，OGG、字幕时间轴、系统声音混音、上行
// 音频会一起停住，而会议计时照走。设备被拔 / 被系统抢占 / HAL 不再回调时用户毫无
// 察觉，结束后才发现录音少了一截。
//
// 断流期间做三件事：
//   1) 按墙钟补静音，走与麦克风帧相同的入口——系统声音照常混入、时间轴不错位、
//      服务端也不会因收不到音频而断开；
//   2) 通知前端显示「麦克风中断」；
//   3) 定时重开输入流，恢复后撤掉提示。
//
// 本文件的 `MicWatch` 只做判定，不碰设备，便于单测。

use std::time::{Duration, Instant};

/// 看门狗轮询间隔，同时是补静音的粒度。
pub(super) const TICK: Duration = Duration::from_millis(200);
/// 超过这么久没有麦克风帧才算断流：正常 callback 间隔是 10ms 级，换默认设备的瞬间
/// 可能停几百毫秒。
const STALL: Duration = Duration::from_millis(1000);
/// 断流这么久才提示用户并开始重开设备，短暂抖动不打扰。
const LOST: Duration = Duration::from_millis(3000);
/// 两次重开设备的最小间隔。
const RESTART_INTERVAL: Duration = Duration::from_millis(5000);
/// 两次 tick 相隔超过这么久，说明整个进程被挂起过（系统睡眠），这段时间不补静音。
const SUSPENDED: Duration = Duration::from_millis(5000);

#[derive(Debug, Default, PartialEq)]
pub(super) struct Actions {
    /// 需要补多长的静音。
    pub pad: Option<Duration>,
    /// `Some(true)` = 刚判定中断；`Some(false)` = 刚恢复。
    pub lost_changed: Option<bool>,
    pub restart: bool,
}

pub(super) struct MicWatch {
    last_frame: Instant,
    last_tick: Instant,
    /// 静音已经补到的时刻。None = 当前没在补。
    padded_until: Option<Instant>,
    last_restart: Option<Instant>,
    lost: bool,
}

impl MicWatch {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            last_frame: now,
            last_tick: now,
            padded_until: None,
            last_restart: None,
            lost: false,
        }
    }

    /// 收到一帧真实麦克风音频。
    pub(super) fn on_frame(&mut self, now: Instant) {
        self.last_frame = now;
        self.padded_until = None;
    }

    /// 会议恢复录音时调用：暂停期间本来就没有帧，不能算断流。
    pub(super) fn reset(&mut self, now: Instant) {
        self.on_frame(now);
        self.last_tick = now;
        self.last_restart = None;
    }

    /// 仅在「录音中」（非暂停）调用。
    pub(super) fn tick(&mut self, now: Instant) -> Actions {
        let since_tick = now.saturating_duration_since(self.last_tick);
        self.last_tick = now;
        if since_tick > SUSPENDED {
            // 睡眠唤醒：从现在重新计时，设备没回来的话 1s 后自然会再判成断流。
            self.on_frame(now);
            return Actions::default();
        }

        let gap = now.saturating_duration_since(self.last_frame);
        if gap < STALL {
            return Actions {
                lost_changed: std::mem::take(&mut self.lost).then_some(false),
                ..Actions::default()
            };
        }

        let from = self.padded_until.unwrap_or(self.last_frame);
        self.padded_until = Some(now);
        let mut actions = Actions {
            pad: Some(now.saturating_duration_since(from)),
            ..Actions::default()
        };
        if gap >= LOST {
            if !self.lost {
                self.lost = true;
                actions.lost_changed = Some(true);
            }
            let due = self
                .last_restart
                .is_none_or(|at| now.saturating_duration_since(at) >= RESTART_INTERVAL);
            if due {
                self.last_restart = Some(now);
                actions.restart = true;
            }
        }
        actions
    }
}

/// 一段 16k 单声道 PCM16 静音。
pub(super) fn silence(duration: Duration) -> Vec<u8> {
    let samples = duration.as_millis() as usize * 16;
    vec![0; samples * 2]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    /// 从 `start` 起每 TICK 走一步直到 `until`，返回 (补的静音总长, 各事件发生的时刻)。
    fn run(
        watch: &mut MicWatch,
        base: Instant,
        from: u64,
        until: u64,
    ) -> (u64, Vec<(u64, Actions)>) {
        let mut padded = 0;
        let mut events = Vec::new();
        let mut t = from;
        while t <= until {
            let a = watch.tick(base + ms(t));
            padded += a.pad.map_or(0, |d| d.as_millis() as u64);
            if a.lost_changed.is_some() || a.restart {
                events.push((t, a));
            }
            t += TICK.as_millis() as u64;
        }
        (padded, events)
    }

    // 帧正常到达时什么都不做：既不能补静音，也不能误报中断。
    #[test]
    fn stays_quiet_while_frames_arrive() {
        let base = Instant::now();
        let mut w = MicWatch::new(base);
        for t in (0..10_000).step_by(200) {
            w.on_frame(base + ms(t));
            assert_eq!(w.tick(base + ms(t + 5)), Actions::default());
        }
    }

    // 断流期间补的静音总长必须等于断流时长，否则录音和字幕时间轴会错位。
    #[test]
    fn pads_exactly_the_missing_duration() {
        let base = Instant::now();
        let mut w = MicWatch::new(base);
        let (padded, _) = run(&mut w, base, 200, 10_000);
        assert_eq!(padded, 10_000);
        assert_eq!(silence(ms(padded)).len(), 10_000 * 32);
    }

    // 不到 1 秒的抖动不补：这段音频可能只是晚到，补了反而多出一截。
    #[test]
    fn ignores_short_jitter() {
        let base = Instant::now();
        let mut w = MicWatch::new(base);
        let (padded, events) = run(&mut w, base, 200, 800);
        assert_eq!(padded, 0);
        assert!(events.is_empty());
    }

    // 3 秒后提示一次并立即重开设备，之后每 5 秒重试；提示不重复弹。
    #[test]
    fn notifies_once_and_retries_periodically() {
        let base = Instant::now();
        let mut w = MicWatch::new(base);
        let (_, events) = run(&mut w, base, 200, 14_000);
        let restarts: Vec<u64> = events
            .iter()
            .filter(|(_, a)| a.restart)
            .map(|(t, _)| *t)
            .collect();
        assert_eq!(restarts, vec![3_000, 8_000, 13_000]);
        let notices: Vec<(u64, bool)> = events
            .iter()
            .filter_map(|(t, a)| a.lost_changed.map(|l| (*t, l)))
            .collect();
        assert_eq!(notices, vec![(3_000, true)]);
    }

    // 帧回来后要撤掉提示，再次断流能重新提示。
    #[test]
    fn reports_recovery_and_can_be_lost_again() {
        let base = Instant::now();
        let mut w = MicWatch::new(base);
        run(&mut w, base, 200, 4_000);
        w.on_frame(base + ms(4_100));
        assert_eq!(w.tick(base + ms(4_200)).lost_changed, Some(false));
        assert_eq!(w.tick(base + ms(4_400)).lost_changed, None);
        let (_, events) = run(&mut w, base, 4_600, 8_000);
        assert!(events.iter().any(|(_, a)| a.lost_changed == Some(true)));
    }

    // 电脑睡眠时 Windows 的单调时钟照走，醒来不能一次性补几小时静音。
    #[test]
    fn does_not_pad_time_spent_suspended() {
        let base = Instant::now();
        let mut w = MicWatch::new(base);
        w.tick(base + ms(200));
        assert_eq!(w.tick(base + ms(3_600_000)), Actions::default());
        assert_eq!(w.tick(base + ms(3_600_200)), Actions::default());
    }

    // 暂停很久后恢复，暂停的时长不算断流。
    #[test]
    fn pause_does_not_count_as_a_stall() {
        let base = Instant::now();
        let mut w = MicWatch::new(base);
        w.reset(base + ms(60_000));
        assert_eq!(w.tick(base + ms(60_200)), Actions::default());
    }
}
