// 用本机真实会议回放评估认人效果。换模型 / 改 matcher.rs、tracker.rs 的常量后必须重跑。
//
//   OPENSPEECH_VOICEPRINT_MODEL=<模型 .onnx> \
//   OPENSPEECH_VOICEPRINT_DB=<已迁移到最新版的 openspeech.db 副本> \
//   OPENSPEECH_VOICEPRINT_DATA=<应用数据目录，含 recordings/> \
//   OPENSPEECH_VOICEPRINT_ALIASES=<可选 JSON：{"写法":"统一后的人"}> \
//   cargo test --release --lib voiceprint::eval -- --ignored --nocapture
//
// 只读，结果只打印统计数字和编号，不写人名。

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use super::host::{Embedder, Engine};
use super::learn::{pick_ranges, voices_from_recording};
use super::matcher::{Library, Person, Voice};
use super::store;
use super::tracker::{Tracker, Update};
use crate::meetings::transcript::{self, Segment};

/// 每人每段最多喂这么多秒，与 live.rs 一致。
const ENOUGH_SECONDS: f32 = 120.0;

struct Clip {
    speaker_id: i32,
    start_ms: u64,
    seconds: f32,
    embedding: Vec<f32>,
}

fn env_path(name: &str) -> PathBuf {
    std::env::var(name)
        .unwrap_or_else(|_| panic!("{name} not set"))
        .into()
}

fn clips(engine: &mut Engine, audio: &std::path::Path, segments: &[Segment]) -> Vec<Clip> {
    let usable: Vec<&Segment> = segments
        .iter()
        .filter(|s| s.speaker_id >= 0 && s.end_ms >= s.start_ms + 1500)
        .collect();
    let ranges: Vec<_> = usable
        .iter()
        .map(|s| (s.start_ms, s.end_ms.min(s.start_ms + 15_000)))
        .collect();
    engine
        .embed_file(audio, &ranges)
        .unwrap()
        .into_iter()
        .zip(usable.iter().zip(&ranges))
        .filter_map(|(embedding, (segment, range))| {
            Some(Clip {
                speaker_id: segment.speaker_id,
                start_ms: range.0,
                seconds: (range.1 - range.0) as f32 / 1000.0,
                embedding: embedding?,
            })
        })
        .collect()
}

#[tokio::test]
#[ignore]
async fn replay_real_meetings() {
    let data = env_path("OPENSPEECH_VOICEPRINT_DATA");
    let aliases: HashMap<String, String> = std::env::var("OPENSPEECH_VOICEPRINT_ALIASES")
        .map(|p| serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap())
        .unwrap_or_default();
    let canonical = |name: &str| aliases.get(name).cloned().unwrap_or(name.to_string());
    let pool = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(env_path("OPENSPEECH_VOICEPRINT_DB"))
            .read_only(true),
    )
    .await
    .unwrap();
    let mut engine = Engine::load(&env_path("OPENSPEECH_VOICEPRINT_MODEL")).unwrap();

    // 按写法分开存（找「可能是同一个人」用）与按人合并存（认人用）。
    let mut by_spelling: BTreeMap<String, Vec<Vec<f32>>> = BTreeMap::new();
    let mut by_person: BTreeMap<String, Vec<Vec<f32>>> = BTreeMap::new();
    let mut first: BTreeMap<&str, usize> = BTreeMap::new();
    let mut last: BTreeMap<&str, usize> = BTreeMap::new();
    let mut merges: BTreeMap<&str, usize> = BTreeMap::new();
    let mut heard_before_naming = Vec::new();

    for (index, meeting) in store::meetings(&pool, None)
        .await
        .unwrap()
        .iter()
        .enumerate()
    {
        let (Some(audio), Some(jsonl)) = (&meeting.audio_path, &meeting.transcript_path) else {
            continue;
        };
        let (audio, jsonl) = (data.join(audio), data.join(jsonl));
        if !audio.exists() || !jsonl.exists() {
            continue;
        }
        let segments = transcript::read(&jsonl).unwrap().segments;
        let clips = clips(&mut engine, &audio, &segments);
        let truth = |id: i32| meeting.names.get(&id).map(|n| canonical(n));

        // 1) 会议中逐句认人：第一次报出的名字、会议结束时的名字各记一次。
        let library = Library {
            people: by_person
                .iter()
                .map(|(name, samples)| Person {
                    id: name.clone(),
                    name: name.clone(),
                    samples: samples.clone(),
                })
                .collect(),
        };
        let mut tracker = Tracker::new(library.clone());
        let mut voices: BTreeMap<i32, Voice> = BTreeMap::new();
        let mut announced: BTreeMap<i32, Vec<Option<String>>> = BTreeMap::new();
        for clip in &clips {
            if tracker.seconds(clip.speaker_id) >= ENOUGH_SECONDS {
                continue;
            }
            voices
                .entry(clip.speaker_id)
                .or_default()
                .add(&clip.embedding, clip.seconds);
            for update in tracker.observe(clip.speaker_id, 1, &clip.embedding, clip.seconds) {
                if let Update::Identified { speaker_id, person } = update {
                    if person.is_some() && !announced.contains_key(&speaker_id) {
                        heard_before_naming.push(tracker.seconds(speaker_id));
                    }
                    announced
                        .entry(speaker_id)
                        .or_default()
                        .push(person.map(|p| p.person_id));
                }
            }
        }
        for id in meeting.names.keys() {
            let truth = truth(*id).unwrap();
            let known = by_person.contains_key(&truth);
            let verdict = |got: Option<&String>| match (known, got) {
                (true, Some(name)) if *name == truth => "known: correct",
                (true, Some(_)) => "known: WRONG",
                (true, None) => "known: missed",
                (false, Some(_)) => "stranger: WRONG",
                (false, None) => "stranger: unknown (correct)",
            };
            let history = announced.get(id);
            let at_first = verdict(history.and_then(|h| h.iter().flatten().next()));
            let at_end = verdict(history.and_then(|h| h.last()?.as_ref()));
            *first.entry(at_first).or_default() += 1;
            *last.entry(at_end).or_default() += 1;
            if at_end.contains("WRONG") || at_end.contains("missed") {
                let scores: Vec<String> = voices
                    .get(id)
                    .map(|v| library.ranked(v))
                    .unwrap_or_default()
                    .iter()
                    .take(3)
                    .map(|(p, s)| format!("{}{s:.2}", if p.id == truth { "*" } else { "" }))
                    .collect();
                println!(
                    "meeting #{index} speaker {id}: {at_end}, heard {:.0}s, top scores {scores:?} (* = the right person)",
                    tracker.seconds(*id)
                );
            }
        }

        // 2) 模拟中途换连接：后半场编号全部换新，看能不能并回前半场的同一个人。
        let middle = clips.get(clips.len() / 2).map_or(0, |c| c.start_ms);
        let mut tracker = Tracker::new(Library::default());
        let mut merged = BTreeMap::new();
        for clip in &clips {
            let second = clip.start_ms >= middle;
            let id = clip.speaker_id + if second { 1000 } else { 0 };
            if tracker.seconds(id) >= ENOUGH_SECONDS {
                continue;
            }
            let epoch = 1 + u32::from(second);
            for update in tracker.observe(id, epoch, &clip.embedding, clip.seconds) {
                if let Update::Merged { from, to } = update {
                    merged.insert(from, to);
                }
            }
        }
        let heard = |id: i32, second: bool| -> f32 {
            clips
                .iter()
                .filter(|c| c.speaker_id == id && (c.start_ms >= middle) == second)
                .map(|c| c.seconds)
                .sum()
        };
        let mut ids: Vec<i32> = clips.iter().map(|c| c.speaker_id).collect();
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            let expected = heard(id, false) >= 8.0 && heard(id, true) >= 8.0;
            let verdict = match merged.get(&(id + 1000)) {
                Some(to) if *to == id => "merge: correct",
                // 云端把一个人拆成两个编号时，并到同名的另一个编号也对。
                Some(to) if truth(*to).is_some() && truth(*to) == truth(id) => "merge: correct",
                Some(to) => {
                    println!(
                        "meeting #{index}: speaker {id} (named: {}) merged into {to} (named: {})",
                        truth(id).is_some(),
                        truth(*to).is_some()
                    );
                    "merge: WRONG"
                }
                None if expected => "merge: missed",
                None => "merge: too little speech",
            };
            *merges.entry(verdict).or_default() += 1;
        }

        // 3) 会后学习，走产品同一套取样。
        let speakers: Vec<_> = meeting
            .names
            .keys()
            .map(|id| (*id, pick_ranges(&segments, *id)))
            .collect();
        for (id, voice) in voices_from_recording(&mut engine, &audio, &speakers).unwrap() {
            if voice.seconds() < 5.0 {
                continue;
            }
            let vector = voice.vector().unwrap();
            let name = meeting.names[&id].clone();
            by_person
                .entry(canonical(&name))
                .or_default()
                .push(vector.clone());
            by_spelling.entry(name).or_default().push(vector);
        }
    }

    println!("first announced: {first:#?}");
    println!("at the end:      {last:#?}");
    println!("reconnect:       {merges:#?}");
    heard_before_naming.sort_by(f32::total_cmp);
    println!("seconds heard before naming: {heard_before_naming:.0?}");

    // 4) 「可能是同一个人」的提示：同一人的不同写法应该提示，不同的人不该提示。
    let people: Vec<(String, Person)> = by_spelling
        .into_iter()
        .map(|(name, samples)| {
            let person = Person {
                id: name.clone(),
                name: name.clone(),
                samples,
            };
            (canonical(&name), person)
        })
        .collect();
    let mut hints: BTreeMap<&str, Vec<f32>> = BTreeMap::new();
    for (i, (owner_a, a)) in people.iter().enumerate() {
        for (owner_b, b) in &people[..i] {
            let key = match (owner_a == owner_b, a.looks_like(b)) {
                (true, true) => "same person: hinted",
                (true, false) => "same person: no hint",
                (false, true) => "different people: HINTED",
                (false, false) => "different people: no hint",
            };
            hints.entry(key).or_default().push(a.similarity(b).unwrap());
        }
    }
    for (key, mut scores) in hints {
        scores.sort_by(f32::total_cmp);
        println!(
            "{key}: {} pairs, max {:.2} min {:.2}",
            scores.len(),
            scores[scores.len() - 1],
            scores[0]
        );
    }
}
