// 会议里的说话人编号，以及给声纹识别留的近期音频。

use std::collections::VecDeque;

use super::transcript::SpeakerMerges;

/// 云端说话人编号 → 会议内编号。
///
/// 云端编号只在一次连接内有效，换连接（断网重连 / 暂停后继续 / 继续录制）后从 0 按
/// 发言顺序重排。直接透传会让两个人共用一个编号，用户标好的名字悄悄贴到别人头上，
/// 所以每次连接占用一段新编号；是不是同一个人交给声纹判断后再合并。
#[derive(Debug, Default)]
pub(super) struct SpeakerIds {
    base: i32,
    next: i32,
    epoch: u32,
    merges: SpeakerMerges,
}

impl SpeakerIds {
    /// `first`：第一个可用编号（继续录制时排在旧编号之后）；`epoch` 0 留给旧录音。
    pub(super) fn new(first: i32) -> Self {
        Self {
            base: first,
            next: first,
            epoch: 1,
            merges: SpeakerMerges::default(),
        }
    }

    pub(super) fn assign(&mut self, vendor_id: i32) -> i32 {
        if vendor_id < 0 {
            return -1;
        }
        let id = self.base.saturating_add(vendor_id);
        self.next = self.next.max(id.saturating_add(1));
        self.merges.resolve(id)
    }

    pub(super) fn start_new_session(&mut self) {
        self.base = self.next;
        self.epoch += 1;
    }

    pub(super) fn merge(&mut self, from: i32, to: i32) {
        self.merges.insert(from, to);
    }

    pub(super) fn epoch(&self) -> u32 {
        self.epoch
    }
}

const SAMPLES_PER_MS: u64 = 16;
/// 一句话的最终结果最晚在说完后几秒到达，单句也很少超过一分钟。
const KEEP_MS: u64 = 90_000;

/// 最近一段写进录音的 PCM，按录音时间轴取用。
#[derive(Default)]
pub(super) struct RecentAudio {
    samples: VecDeque<i16>,
    /// `samples` 末尾在录音时间轴上的位置（采样数）。
    end: u64,
}

impl RecentAudio {
    /// `start_ms`：第一帧在录音时间轴上的位置。
    pub(super) fn new(start_ms: u64) -> Self {
        Self {
            samples: VecDeque::new(),
            end: start_ms * SAMPLES_PER_MS,
        }
    }

    pub(super) fn push(&mut self, pcm16: &[u8]) {
        self.samples.extend(
            pcm16
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]])),
        );
        self.end += (pcm16.len() / 2) as u64;
        let keep = (KEEP_MS * SAMPLES_PER_MS) as usize;
        if self.samples.len() > keep {
            self.samples.drain(..self.samples.len() - keep);
        }
    }

    /// 取 `[start_ms, end_ms)`；已滚出缓冲或还没写到的部分截掉。
    pub(super) fn slice(&self, start_ms: u64, end_ms: u64) -> Vec<i16> {
        let begin = self.end - self.samples.len() as u64;
        let from = (start_ms * SAMPLES_PER_MS).clamp(begin, self.end) - begin;
        let to = (end_ms * SAMPLES_PER_MS).clamp(begin, self.end) - begin;
        if to <= from {
            return Vec::new();
        }
        self.samples
            .range(from as usize..to as usize)
            .copied()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 重连后云端又从 0 开始编号：不能和之前的 0 号混成一个人。
    #[test]
    fn sessions_never_share_speaker_ids() {
        let mut ids = SpeakerIds::new(0);
        assert_eq!((ids.assign(0), ids.assign(2), ids.assign(-1)), (0, 2, -1));
        ids.start_new_session();
        assert_eq!((ids.assign(0), ids.assign(1)), (3, 4));
        // 声纹认出 3 号就是 2 号，后面的句子直接用 2。
        ids.merge(3, 2);
        assert_eq!((ids.assign(0), ids.assign(1)), (2, 4));
        ids.start_new_session();
        assert_eq!(ids.assign(0), 5);
        assert_eq!(ids.epoch(), 3);
    }

    // 整次连接没人说话时不浪费编号。
    #[test]
    fn silent_sessions_do_not_consume_ids() {
        let mut ids = SpeakerIds::new(4);
        ids.start_new_session();
        ids.start_new_session();
        assert_eq!(ids.assign(0), 4);
    }

    fn pcm(range: std::ops::Range<i32>) -> Vec<u8> {
        range.flat_map(|v| (v as i16).to_le_bytes()).collect()
    }

    #[test]
    fn slices_by_recording_time() {
        let mut audio = RecentAudio::new(1000);
        audio.push(&pcm(0..160));
        assert_eq!(audio.slice(1002, 1003), (32..48).collect::<Vec<i16>>());
        // 两端越界只截取有的部分。
        assert_eq!(audio.slice(0, 1001).len(), 16);
        assert_eq!(audio.slice(1009, 5000).len(), 16);
        assert!(audio.slice(5000, 6000).is_empty());
    }

    #[test]
    fn keeps_a_bounded_window() {
        let mut audio = RecentAudio::new(0);
        for _ in 0..100 {
            audio.push(&vec![0u8; 32_000]);
        }
        assert_eq!(
            audio.slice(0, 100_000).len() as u64,
            KEEP_MS * SAMPLES_PER_MS
        );
    }
}
