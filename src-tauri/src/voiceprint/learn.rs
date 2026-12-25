// 从会议录音里提取说话人的声音：学习用户标过的名字，以及给旧会议认人。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;
use tauri::{AppHandle, Runtime};

use super::host::{Embedder, HostClient, Range};
use super::matcher::{MAX_SEGMENT_SECONDS, Voice};
use super::store::{self, MeetingRow, SampleRow};
use super::tracker::Identity;
use super::{VoiceprintError, model};
use crate::meetings::transcript::{self, Segment};

/// 每人最多取这么多秒来算声纹；再多对准确率没有帮助。
const BUDGET_SECONDS: f32 = 60.0;
/// 少于这么多秒的说话人不学：两三秒的碎片算出来的声纹不可靠。
const MIN_LEARN_SECONDS: f32 = 5.0;
/// 句子至少这么长才用；凑不够时间时放宽到 `SHORT_SEGMENT_MS`。
const GOOD_SEGMENT_MS: u64 = 2000;
const SHORT_SEGMENT_MS: u64 = 1000;

/// 挑出某个说话人最适合提取声纹的几段：优先长句，凑满 `BUDGET_SECONDS` 为止。
pub fn pick_ranges(segments: &[Segment], speaker_id: i32) -> Vec<Range> {
    let cap_ms = (MAX_SEGMENT_SECONDS * 1000.0) as u64;
    let of_at_least = |min_ms: u64| -> Vec<Range> {
        segments
            .iter()
            .filter(|s| s.speaker_id == speaker_id && s.end_ms >= s.start_ms + min_ms)
            .map(|s| (s.start_ms, s.end_ms.min(s.start_ms + cap_ms)))
            .collect()
    };
    let total = |ranges: &[Range]| ranges.iter().map(seconds_of).sum::<f32>();

    let mut ranges = of_at_least(GOOD_SEGMENT_MS);
    if total(&ranges) < MIN_LEARN_SECONDS {
        ranges = of_at_least(SHORT_SEGMENT_MS);
    }
    ranges.sort_by_key(|r| std::cmp::Reverse(r.1 - r.0));
    let mut picked = 0.0;
    ranges.retain(|r| {
        let take = picked < BUDGET_SECONDS;
        if take {
            picked += seconds_of(r);
        }
        take
    });
    ranges
}

fn seconds_of(range: &Range) -> f32 {
    (range.1 - range.0) as f32 / 1000.0
}

/// 从录音文件算出若干说话人的声音特征。阻塞。
pub fn voices_from_recording(
    embedder: &mut dyn Embedder,
    audio: &Path,
    speakers: &[(i32, Vec<Range>)],
) -> Result<BTreeMap<i32, Voice>, VoiceprintError> {
    let ranges: Vec<Range> = speakers.iter().flat_map(|(_, r)| r.clone()).collect();
    if ranges.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut embeddings = embedder.embed_file(audio, &ranges)?.into_iter();
    let mut voices: BTreeMap<i32, Voice> = BTreeMap::new();
    for (speaker_id, ranges) in speakers {
        let voice = voices.entry(*speaker_id).or_default();
        for (range, embedding) in ranges.iter().zip(&mut embeddings) {
            if let Some(e) = embedding {
                voice.add(&e, seconds_of(range));
            }
        }
    }
    Ok(voices)
}

/// 一场会议的录音与逐字稿。
struct Recording {
    audio: PathBuf,
    segments: Vec<Segment>,
}

fn open_recording<R: Runtime>(
    app: &AppHandle<R>,
    meeting: &MeetingRow,
) -> Result<Recording, VoiceprintError> {
    let missing = |what: &str| VoiceprintError::new("voiceprint_audio_unavailable", what);
    let audio = meeting.audio_path.as_deref().ok_or(missing("no audio"))?;
    let transcript = meeting
        .transcript_path
        .as_deref()
        .ok_or(missing("no transcript"))?;
    let audio = crate::meetings::recording_file(app, audio).map_err(|e| missing(&e))?;
    let transcript = crate::meetings::transcript_file(app, transcript).map_err(|e| missing(&e))?;
    let segments = transcript::read(&transcript)
        .map_err(|e| missing(&e))?
        .segments;
    Ok(Recording { audio, segments })
}

/// 推理子进程按需拉起、跨多场会议复用。
#[derive(Default)]
pub struct LazyHost(Option<HostClient>);

async fn voices_of<R: Runtime>(
    app: &AppHandle<R>,
    host: &mut LazyHost,
    recording: Recording,
    speaker_ids: &[i32],
) -> Result<BTreeMap<i32, Voice>, VoiceprintError> {
    let speakers: Vec<(i32, Vec<Range>)> = speaker_ids
        .iter()
        .map(|id| (*id, pick_ranges(&recording.segments, *id)))
        .collect();
    let model = model::installed_path(app)?;
    let client = host.0.take();
    let (client, voices) = tauri::async_runtime::spawn_blocking(move || {
        let mut client = match client {
            Some(c) => c,
            None => HostClient::spawn(&model)?,
        };
        let voices = voices_from_recording(&mut client, &recording.audio, &speakers)?;
        Ok::<_, VoiceprintError>((client, voices))
    })
    .await
    .map_err(|e| VoiceprintError::new("voiceprint_engine_failed", e))??;
    host.0 = Some(client);
    Ok(voices)
}

/// 让声纹库与一场会议里用户确认过的名字保持一致：新标的学进来，改名的换人，清掉的删除。
/// `only`：只处理这些编号（None = 全部）。返回新学到的份数。
pub async fn learn_meeting<R: Runtime>(
    app: &AppHandle<R>,
    pool: &SqlitePool,
    host: &mut LazyHost,
    meeting: &MeetingRow,
    only: Option<&[i32]>,
) -> Result<usize, VoiceprintError> {
    let wanted = |id: &i32| only.is_none_or(|ids| ids.contains(id));
    let mut confirmed = meeting.confirmed();
    confirmed.retain(|id, _| wanted(id));

    for sample in store::samples(pool).await? {
        if sample.meeting_id != meeting.id || !wanted(&sample.speaker_id) {
            continue;
        }
        match confirmed.remove(&sample.speaker_id) {
            Some(name) => {
                let person_id = store::person_for_name(pool, &name).await?;
                if person_id != sample.person_id {
                    store::reassign_sample(pool, &meeting.id, sample.speaker_id, &person_id)
                        .await?;
                }
            }
            None => store::delete_sample(pool, &meeting.id, sample.speaker_id).await?,
        }
    }

    let mut learned = 0;
    if !confirmed.is_empty() {
        let ids: Vec<i32> = confirmed.keys().copied().collect();
        let recording = open_recording(app, meeting)?;
        for (speaker_id, voice) in voices_of(app, host, recording, &ids).await? {
            let Some(embedding) = voice.vector() else {
                continue;
            };
            if voice.seconds() < MIN_LEARN_SECONDS {
                continue;
            }
            let person_id = store::person_for_name(pool, &confirmed[&speaker_id]).await?;
            store::put_sample(
                pool,
                &SampleRow {
                    meeting_id: meeting.id.clone(),
                    speaker_id,
                    person_id,
                    embedding,
                    seconds: voice.seconds(),
                    created_at: meeting.created_at,
                },
            )
            .await?;
            learned += 1;
        }
    }
    store::prune_people(pool).await?;
    Ok(learned)
}

/// 给一场已结束的会议认人：只看还没有名字、或名字本来就是自动认出来的说话人。
pub async fn identify_meeting<R: Runtime>(
    app: &AppHandle<R>,
    pool: &SqlitePool,
    host: &mut LazyHost,
    meeting: &MeetingRow,
) -> Result<BTreeMap<i32, Identity>, VoiceprintError> {
    let library = store::library(pool, Some(&meeting.id)).await?;
    let recording = open_recording(app, meeting)?;
    let confirmed = meeting.confirmed();
    let mut ids: Vec<i32> = recording
        .segments
        .iter()
        .map(|s| s.speaker_id)
        .filter(|id| *id >= 0 && !confirmed.contains_key(id))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() || library.people.is_empty() {
        return Ok(BTreeMap::new());
    }
    let voices = voices_of(app, host, recording, &ids).await?;
    Ok(voices
        .into_iter()
        .filter_map(|(id, voice)| {
            let (person, score) = library.identify(&voice)?;
            log::info!("[voiceprint] meeting speaker {id} identified, score {score:.2}");
            Some((
                id,
                Identity {
                    person_id: person.id.clone(),
                    name: person.name.clone(),
                },
            ))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(speaker_id: i32, start_ms: u64, end_ms: u64) -> Segment {
        Segment {
            sentence_id: 0,
            speaker_id,
            text: String::new(),
            start_ms,
            end_ms,
        }
    }

    // 优先长句、单句封顶、凑够就停，别人的话一句都不能混进来。
    #[test]
    fn picks_long_segments_of_the_speaker_within_budget() {
        let mut segments = vec![
            segment(0, 0, 1_500),
            segment(1, 2_000, 40_000),
            segment(0, 40_000, 80_000),
            segment(0, 80_000, 83_000),
        ];
        assert_eq!(
            pick_ranges(&segments, 0),
            vec![(40_000, 55_000), (80_000, 83_000)]
        );

        segments.extend((0..20).map(|i| segment(0, 100_000 + i * 20_000, 110_000 + i * 20_000)));
        let picked = pick_ranges(&segments, 0);
        let total: f32 = picked.iter().map(seconds_of).sum();
        assert!((60.0..75.0).contains(&total), "{total}");
    }

    // 只说过短句的人也给一次机会，但一秒以下的应答声不用。
    #[test]
    fn falls_back_to_short_segments() {
        let segments = vec![
            segment(0, 0, 1_500),
            segment(0, 2_000, 3_200),
            segment(0, 4_000, 4_500),
        ];
        assert_eq!(pick_ranges(&segments, 0).len(), 2);
        assert!(pick_ranges(&segments, 9).is_empty());
    }
}
