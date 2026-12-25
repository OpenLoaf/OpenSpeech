// 一场会议的产出：录音、逐字稿、说话人。会议 worker 线程独占。
//
// 录音时间轴是唯一基准：字幕时间戳、声纹取样都按「写进录音的第几毫秒」算。它和真实
// 时间并不同步——暂停、电脑睡眠、继续录制都会跳开——所以逐字稿里另外记锚点，供界面
// 换算每句话是几点说的。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use tauri::{AppHandle, Emitter, Runtime};

use super::ogg_join;
use super::speakers::{RecentAudio, SpeakerIds};
use super::transcript::{self, Anchor, SpeakerMerge};
use super::writers::{MeetingAudioWriter, MeetingTranscriptAppender};
use super::{
    EVENT_FINAL, EVENT_PARTIAL, EVENT_SPEAKER_IDENTIFIED, EVENT_SPEAKER_MERGED, SegmentPayload,
    SpeakerIdentifiedPayload, SpeakerMergedPayload,
};
use crate::asr::meeting::MeetingSegment;
use crate::voiceprint::live::{LiveTracker, Seed};
use crate::voiceprint::{IdentifiedSpeaker, Identity, Update, pick_ranges};

/// 真实时间与录音时间轴的偏差超过这么多就补一个锚点。
const ANCHOR_DRIFT_MS: i64 = 3000;
/// 短于这么久的句子（「嗯」「好的」）不送去算声纹。
const MIN_VOICE_MS: u64 = 1500;
/// 单句最多送这么长。
const MAX_VOICE_MS: u64 = 15_000;
/// 会议结束时最多等声纹线程这么久。
const TRACKER_TIMEOUT: Duration = Duration::from_secs(5);

/// 录音与逐字稿的绝对路径。
#[derive(Clone)]
pub(super) struct RecordingFiles {
    pub audio: PathBuf,
    pub transcript: PathBuf,
}

pub(super) struct Recorder<R: Runtime> {
    app: AppHandle<R>,
    meeting_id: String,
    files: RecordingFiles,
    audio: MeetingAudioWriter,
    transcript: MeetingTranscriptAppender,
    /// 继续录制时旧录音的时长；新会议为 0。
    base_ms: u64,
    first_sentence_id: i64,
    anchor: Anchor,
    speakers: SpeakerIds,
    recent: RecentAudio,
    tracker: Option<LiveTracker>,
    identified: BTreeMap<i32, Identity>,
}

fn wall_now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl<R: Runtime> Recorder<R> {
    pub(super) fn create(
        app: AppHandle<R>,
        meeting_id: String,
        files: RecordingFiles,
        identify_speakers: bool,
    ) -> Result<Self, String> {
        let audio = MeetingAudioWriter::create(files.audio.clone())?;
        let mut transcript = MeetingTranscriptAppender::open(files.transcript.clone(), false)?;
        let anchor = Anchor {
            audio_ms: 0,
            wall_ms: wall_now_ms(),
        };
        transcript.append_anchor(anchor)?;
        Ok(Self {
            tracker: identify_speakers
                .then(|| LiveTracker::start(app.clone(), None))
                .flatten(),
            app,
            meeting_id,
            files,
            audio,
            transcript,
            base_ms: 0,
            first_sentence_id: 0,
            anchor,
            speakers: SpeakerIds::new(0),
            recent: RecentAudio::default(),
            identified: BTreeMap::new(),
        })
    }

    /// 接着已有的会议录：句子编号、说话人编号、时间轴都排在旧内容之后。
    /// `started_at_ms`：原会议开始的真实时间，旧版逐字稿没有锚点时用它补。
    pub(super) fn continue_from(
        app: AppHandle<R>,
        meeting_id: String,
        files: RecordingFiles,
        started_at_ms: i64,
        identify_speakers: bool,
    ) -> Result<Self, String> {
        // 上次续录若中途崩溃，先把它留下的那段并进来。
        ogg_join::absorb_continuation(&files.audio)?;
        let base_ms = ogg_join::duration_ms(&files.audio)?;
        let previous = transcript::read(&files.transcript)?;

        let audio = MeetingAudioWriter::create(ogg_join::continuation_path(&files.audio))?;
        let mut transcript = MeetingTranscriptAppender::open(files.transcript.clone(), true)?;
        if previous.anchors.is_empty() {
            transcript.append_anchor(Anchor {
                audio_ms: 0,
                wall_ms: started_at_ms,
            })?;
        }
        let anchor = Anchor {
            audio_ms: base_ms,
            wall_ms: wall_now_ms(),
        };
        transcript.append_anchor(anchor)?;

        let tracker = identify_speakers
            .then(|| {
                let mut ids: Vec<i32> = previous.segments.iter().map(|s| s.speaker_id).collect();
                ids.sort_unstable();
                ids.dedup();
                let seed = Seed {
                    audio: files.audio.clone(),
                    speakers: ids
                        .into_iter()
                        .filter(|id| *id >= 0)
                        .map(|id| (id, pick_ranges(&previous.segments, id)))
                        .collect(),
                };
                LiveTracker::start(app.clone(), Some(seed))
            })
            .flatten();
        Ok(Self {
            app,
            meeting_id,
            files,
            audio,
            transcript,
            base_ms,
            first_sentence_id: previous.max_sentence_id + 1,
            anchor,
            speakers: SpeakerIds::new(previous.max_speaker_id + 1),
            recent: RecentAudio::new(base_ms),
            tracker,
            identified: BTreeMap::new(),
        })
    }

    pub(super) fn first_sentence_id(&self) -> i64 {
        self.first_sentence_id
    }

    /// 录音时间轴上的当前位置（含继续录制前的部分）。
    pub(super) fn position_ms(&self) -> u64 {
        self.base_ms + self.audio.written_ms()
    }

    pub(super) fn write_audio(&mut self, pcm: &[u8]) {
        self.anchor_wall_clock(wall_now_ms());
        if let Err(e) = self.audio.push_pcm16(pcm) {
            log::warn!("[meetings] audio writer push failed: {e}");
        }
        if self.tracker.is_some() {
            self.recent.push(pcm);
        }
    }

    fn anchor_wall_clock(&mut self, now_ms: i64) {
        let position = self.position_ms();
        let expected = self.anchor.wall_ms + (position - self.anchor.audio_ms) as i64;
        if (now_ms - expected).abs() <= ANCHOR_DRIFT_MS {
            return;
        }
        self.anchor = Anchor {
            audio_ms: position,
            wall_ms: now_ms,
        };
        if let Err(e) = self.transcript.append_anchor(self.anchor) {
            log::warn!("[meetings] append time anchor failed: {e}");
        }
    }

    /// 换了一次云端连接：说话人编号从头来过。
    pub(super) fn start_new_session(&mut self) {
        self.speakers.start_new_session();
    }

    pub(super) fn partial(&mut self, segment: MeetingSegment) {
        let payload = self.payload(segment);
        let _ = self.app.emit(EVENT_PARTIAL, payload);
    }

    pub(super) fn finalized(&mut self, segment: MeetingSegment) {
        let payload = self.payload(segment);
        // 先落盘后 emit：哪怕 emit 期间 webview crash，磁盘上字幕已落定。
        if let Err(e) = self.transcript.append_final(&payload) {
            log::warn!("[meetings] transcript append failed: {e}");
        }
        if let Some(tracker) = &self.tracker
            && payload.speaker_id >= 0
            && payload.end_ms >= payload.start_ms + MIN_VOICE_MS
        {
            let end_ms = payload.end_ms.min(payload.start_ms + MAX_VOICE_MS);
            let pcm = self.recent.slice(payload.start_ms, end_ms);
            tracker.observe(payload.speaker_id, self.speakers.epoch(), pcm);
        }
        let _ = self.app.emit(EVENT_FINAL, payload);
    }

    fn payload(&mut self, segment: MeetingSegment) -> SegmentPayload {
        SegmentPayload {
            meeting_id: self.meeting_id.clone(),
            sentence_id: segment.sentence_id,
            speaker_id: self.speakers.assign(segment.speaker_id),
            text: segment.text,
            start_ms: segment.start_ms,
            end_ms: segment.end_ms,
        }
    }

    /// 取走声纹线程目前得出的结论。
    pub(super) fn poll_speakers(&mut self) {
        while let Some(update) = self.tracker.as_ref().and_then(LiveTracker::poll) {
            self.apply(update);
        }
    }

    fn apply(&mut self, update: Update) {
        match update {
            Update::Merged { from, to } => {
                log::info!("[meetings] speaker {from} is the same person as {to}");
                self.speakers.merge(from, to);
                self.identified.remove(&from);
                if let Err(e) = self
                    .transcript
                    .append_speaker_merge(SpeakerMerge { from, to })
                {
                    log::warn!("[meetings] append speaker merge failed: {e}");
                }
                let _ = self.app.emit(
                    EVENT_SPEAKER_MERGED,
                    SpeakerMergedPayload {
                        meeting_id: self.meeting_id.clone(),
                        from,
                        to,
                    },
                );
            }
            Update::Identified { speaker_id, person } => {
                log::info!(
                    "[meetings] speaker {speaker_id} identified={}",
                    person.is_some()
                );
                let _ = self.app.emit(
                    EVENT_SPEAKER_IDENTIFIED,
                    SpeakerIdentifiedPayload {
                        meeting_id: self.meeting_id.clone(),
                        speaker_id,
                        name: person.as_ref().map(|p| p.name.clone()),
                    },
                );
                match person {
                    Some(p) => self.identified.insert(speaker_id, p),
                    None => self.identified.remove(&speaker_id),
                };
            }
        }
    }

    /// 收尾落盘，返回自动认出来的人。录音与逐字稿互不拖累：一个失败另一个照常保存，
    /// OGG 缺了结尾标记仍可播放前面的内容。
    pub(super) fn finish(mut self) -> Vec<IdentifiedSpeaker> {
        if let Some(tracker) = self.tracker.take() {
            for update in tracker.finish(TRACKER_TIMEOUT) {
                self.apply(update);
            }
        }
        let audio = self
            .audio
            .finalize()
            // 失败时续录文件原样留着，下次启动或再次续录时重试。
            .and_then(|()| ogg_join::absorb_continuation(&self.files.audio));
        if let Err(e) = audio {
            log::warn!("[meetings] audio finalize failed: {e}");
        }
        if let Err(e) = self.transcript.finalize() {
            log::warn!("[meetings] transcript finalize failed: {e}");
        }
        self.identified
            .into_iter()
            .map(|(speaker_id, person)| IdentifiedSpeaker {
                speaker_id,
                person_id: person.person_id,
                name: person.name,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(dir: &std::path::Path) -> RecordingFiles {
        RecordingFiles {
            audio: dir.join("m.ogg"),
            transcript: dir.join("m.jsonl"),
        }
    }

    fn segment(sentence_id: i64, speaker_id: i32, start_ms: u64) -> MeetingSegment {
        MeetingSegment {
            sentence_id,
            speaker_id,
            text: format!("s{sentence_id}"),
            start_ms,
            end_ms: start_ms + 1000,
        }
    }

    fn speak<R: Runtime>(recorder: &mut Recorder<R>, seconds: usize) {
        for _ in 0..seconds {
            recorder.write_audio(&vec![0u8; 32_000]);
        }
    }

    // 继续录制的核心约定：录音变成一个文件，新句子的编号、说话人、时间都接在后面，
    // 旧内容原样保留。
    #[test]
    fn continues_a_finished_recording() {
        let app = tauri::test::mock_app();
        let dir = tempfile::tempdir().unwrap();
        let files = files(dir.path());

        let mut first =
            Recorder::create(app.handle().clone(), "m".into(), files.clone(), false).unwrap();
        speak(&mut first, 5);
        first.finalized(segment(0, 0, 0));
        first.finalized(segment(1, 1, 2000));
        first.finish();

        let mut second =
            Recorder::continue_from(app.handle().clone(), "m".into(), files.clone(), 0, false)
                .unwrap();
        assert_eq!(second.position_ms(), 5000);
        assert_eq!(second.first_sentence_id(), 2);
        speak(&mut second, 3);
        // 云端在新连接里又从 0 号开始，不能混成旧的 0 号。
        second.finalized(segment(2, 0, 5000));
        assert_eq!(second.position_ms(), 8000);
        second.finish();

        assert_eq!(ogg_join::duration_ms(&files.audio).unwrap(), 8000);
        let t = transcript::read(&files.transcript).unwrap();
        let got: Vec<(i64, i32, u64)> = t
            .segments
            .iter()
            .map(|s| (s.sentence_id, s.speaker_id, s.start_ms))
            .collect();
        assert_eq!(got, vec![(0, 0, 0), (1, 1, 2000), (2, 2, 5000)]);
        assert_eq!(t.anchors.first().unwrap().audio_ms, 0);
        assert!(t.anchors.iter().any(|a| a.audio_ms == 5000));
        // 只剩录音和逐字稿两个文件。
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    // 旧版会议的逐字稿没有锚点，续录时要补上原来的开始时间，否则旧句子的钟点全错。
    #[test]
    fn backfills_the_start_time_of_old_transcripts() {
        let app = tauri::test::mock_app();
        let dir = tempfile::tempdir().unwrap();
        let files = files(dir.path());
        let mut first =
            Recorder::create(app.handle().clone(), "m".into(), files.clone(), false).unwrap();
        speak(&mut first, 2);
        first.finish();
        std::fs::write(
            &files.transcript,
            r#"{"sentenceId":7,"speakerId":2,"text":"x","startMs":0,"endMs":1000}"#,
        )
        .unwrap();

        let recorder = Recorder::continue_from(
            app.handle().clone(),
            "m".into(),
            files.clone(),
            1_700_000_000_000,
            false,
        )
        .unwrap();
        assert_eq!(recorder.first_sentence_id(), 8);
        recorder.finish();
        let t = transcript::read(&files.transcript).unwrap();
        assert_eq!(t.segments.len(), 1, "last line without newline survives");
        assert_eq!(
            t.anchors[0],
            Anchor {
                audio_ms: 0,
                wall_ms: 1_700_000_000_000
            }
        );
    }

    // 暂停 / 睡眠之后录音时间轴落后于真实时间，要补锚点；正常录音时不能刷屏。
    #[test]
    fn anchors_only_when_the_clock_jumps() {
        let app = tauri::test::mock_app();
        let dir = tempfile::tempdir().unwrap();
        let files = files(dir.path());
        let mut r =
            Recorder::create(app.handle().clone(), "m".into(), files.clone(), false).unwrap();
        let start = r.anchor.wall_ms;
        r.audio.push_pcm16(&vec![0u8; 320_000]).unwrap();
        r.anchor_wall_clock(start + 11_000);
        assert_eq!(r.anchor.audio_ms, 0);
        r.anchor_wall_clock(start + 610_000);
        r.anchor_wall_clock(start + 610_500);
        r.finish();
        let anchors = transcript::read(&files.transcript).unwrap().anchors;
        assert_eq!(anchors.len(), 2);
        assert_eq!(anchors[1].audio_ms, 10_000);
        assert_eq!(anchors[1].wall_ms, start + 610_000);
    }
}
