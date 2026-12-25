// 会议逐字稿（jsonl）的读取。写入在 `writers.rs`，译文行在 `mod.rs`。
//
// 一行一个 JSON，append-only，共四种行：
//   {"sentenceId","speakerId","text","startMs","endMs"}  一句话
//   {"sentenceId","translation"}                         某句的译文
//   {"speakerMerge":{"from","to"}}                       编号 from 与 to 是同一个人
//   {"anchor":{"audioMs","wallMs"}}                      录音第 audioMs 毫秒对应的真实时间
//
// 前端 `lib/meetings-history.ts` 有一份同语义的解析，改格式要两边一起改。

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Segment {
    pub sentence_id: i64,
    #[serde(default = "unknown_speaker")]
    pub speaker_id: i32,
    pub text: String,
    #[serde(default)]
    pub start_ms: u64,
    #[serde(default)]
    pub end_ms: u64,
}

fn unknown_speaker() -> i32 {
    -1
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct SpeakerMerge {
    pub from: i32,
    pub to: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Anchor {
    pub audio_ms: u64,
    pub wall_ms: i64,
}

#[derive(Debug, Default)]
pub(crate) struct Transcript {
    /// 说话人编号已按合并记录换算。
    pub segments: Vec<Segment>,
    pub anchors: Vec<Anchor>,
    /// 出现过的最大说话人编号（含已合并掉的）；没有则为 -1。
    pub max_speaker_id: i32,
    pub max_sentence_id: i64,
}

/// 编号合并表：`from` 可能又被并走，要一路追到底。
#[derive(Debug, Default, Clone)]
pub(crate) struct SpeakerMerges(HashMap<i32, i32>);

impl SpeakerMerges {
    pub(crate) fn insert(&mut self, from: i32, to: i32) {
        if self.resolve(to) != from {
            self.0.insert(from, to);
        }
    }

    pub(crate) fn resolve(&self, speaker_id: i32) -> i32 {
        let mut id = speaker_id;
        while let Some(next) = self.0.get(&id) {
            id = *next;
        }
        id
    }
}

pub(crate) fn read(path: &Path) -> Result<Transcript, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    Ok(parse(&raw))
}

fn parse(raw: &str) -> Transcript {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Marker {
        speaker_merge: Option<SpeakerMerge>,
        anchor: Option<Anchor>,
    }

    let mut out = Transcript {
        max_speaker_id: -1,
        max_sentence_id: -1,
        ..Transcript::default()
    };
    let mut merges = SpeakerMerges::default();
    // 坏行 / 不认识的行跳过，不毁掉整场会议。
    for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Ok(segment) = serde_json::from_str::<Segment>(line) {
            out.max_speaker_id = out.max_speaker_id.max(segment.speaker_id);
            out.max_sentence_id = out.max_sentence_id.max(segment.sentence_id);
            out.segments.push(segment);
        } else if let Ok(marker) = serde_json::from_str::<Marker>(line) {
            if let Some(m) = marker.speaker_merge {
                out.max_speaker_id = out.max_speaker_id.max(m.from);
                merges.insert(m.from, m.to);
            }
            out.anchors.extend(marker.anchor);
        }
    }
    for segment in &mut out.segments {
        segment.speaker_id = merges.resolve(segment.speaker_id);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // 合并记录写在句子之后，但对之前的句子也生效；链式合并要追到最终编号。
    #[test]
    fn applies_speaker_merges_to_the_whole_transcript() {
        let t = parse(
            r#"{"anchor":{"audioMs":0,"wallMs":1000}}
{"sentenceId":0,"speakerId":0,"text":"a","startMs":0,"endMs":1000}
{"sentenceId":1,"speakerId":3,"text":"b","startMs":1000,"endMs":2000}
{"speakerMerge":{"from":3,"to":2}}
{"speakerMerge":{"from":2,"to":0}}
{"sentenceId":0,"translation":"x"}
broken
{"sentenceId":2,"text":"c"}
"#,
        );
        let speakers: Vec<i32> = t.segments.iter().map(|s| s.speaker_id).collect();
        assert_eq!(speakers, vec![0, 0, -1]);
        // 被并走的编号也算用过，继续录制时不能再分配。
        assert_eq!(t.max_speaker_id, 3);
        assert_eq!(t.max_sentence_id, 2);
        assert_eq!(
            t.anchors,
            vec![Anchor {
                audio_ms: 0,
                wall_ms: 1000
            }]
        );
    }

    // 循环合并（数据损坏）不能让解析卡死。
    #[test]
    fn ignores_merges_that_would_form_a_cycle() {
        let mut m = SpeakerMerges::default();
        m.insert(1, 2);
        m.insert(2, 1);
        assert_eq!(m.resolve(1), 2);
        assert_eq!(m.resolve(2), 2);
    }
}
