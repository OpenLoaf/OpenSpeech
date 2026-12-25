// 会议进行中的说话人跟踪：把云端给的说话人编号对到「同一场会议里的同一个人」，再对到
// 声纹库里的人名。纯逻辑，可单测；音频和推理在 `live.rs`。
//
// 云端编号只在一次连接内有效：断网重连、暂停后继续、继续录制都会换连接，编号从 0
// 重排。会议侧给每次连接分配不重叠的编号（见 `meetings/speakers.rs`），这里再按声音
// 把后来的编号并回先前的同一个人。

use std::collections::BTreeMap;

use super::matcher::{Library, MATCH_MARGIN, SAME_PERSON_THRESHOLD, Voice};

/// 跨连接合并的最低说话时长。同一场会议里麦克风和环境不变，比跨会议认人需要的少。
const MIN_MERGE_SECONDS: f32 = 8.0;

#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    /// 编号 `from` 与 `to` 是同一个人，之后一律用 `to`。
    Merged { from: i32, to: i32 },
    /// 认出 / 改认 / 撤回（`person` 为 None）。
    Identified {
        speaker_id: i32,
        person: Option<Identity>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Identity {
    pub person_id: String,
    pub name: String,
}

struct Speaker {
    voice: Voice,
    /// 第几次连接里出现的。只在不同连接之间合并：同一次连接内云端已判定是不同的人。
    epoch: u32,
    person: Option<Identity>,
}

pub struct Tracker {
    library: Library,
    speakers: BTreeMap<i32, Speaker>,
    /// 已并走的编号 → 并到了谁。合并通知传到会议线程之前，旧编号的语音还会陆续送来。
    merged: BTreeMap<i32, i32>,
}

impl Tracker {
    pub fn new(library: Library) -> Self {
        Self {
            library,
            speakers: BTreeMap::new(),
            merged: BTreeMap::new(),
        }
    }

    /// 继续录制时先放入旧录音里已有的说话人，新连接的编号才能并回去。
    pub fn seed(&mut self, speaker_id: i32, voice: Voice) {
        self.speakers.insert(
            speaker_id,
            Speaker {
                voice,
                epoch: 0,
                person: None,
            },
        );
    }

    /// 已经积累了多少秒；调用方据此跳过不再需要的计算。
    pub fn seconds(&self, speaker_id: i32) -> f32 {
        self.speakers
            .get(&self.resolve(speaker_id))
            .map_or(0.0, |s| s.voice.seconds())
    }

    fn resolve(&self, speaker_id: i32) -> i32 {
        let mut id = speaker_id;
        while let Some(next) = self.merged.get(&id) {
            id = *next;
        }
        id
    }

    pub fn observe(
        &mut self,
        speaker_id: i32,
        epoch: u32,
        embedding: &[f32],
        seconds: f32,
    ) -> Vec<Update> {
        let speaker_id = self.resolve(speaker_id);
        self.speakers
            .entry(speaker_id)
            .or_insert_with(|| Speaker {
                voice: Voice::default(),
                epoch,
                person: None,
            })
            .voice
            .add(embedding, seconds);

        let mut updates = Vec::new();
        let mut current = speaker_id;
        if let Some(earlier) = self.same_voice_in_earlier_session(speaker_id)
            && let Some(merged) = self.speakers.remove(&speaker_id)
        {
            if let Some(target) = self.speakers.get_mut(&earlier) {
                target.voice.absorb(&merged.voice);
            }
            self.merged.insert(speaker_id, earlier);
            updates.push(Update::Merged {
                from: speaker_id,
                to: earlier,
            });
            current = earlier;
        }
        updates.extend(self.identify(current));
        updates
    }

    fn same_voice_in_earlier_session(&self, speaker_id: i32) -> Option<i32> {
        let speaker = self.speakers.get(&speaker_id)?;
        if speaker.voice.seconds() < MIN_MERGE_SECONDS {
            return None;
        }
        let mut ranked: Vec<(i32, f32)> = self
            .speakers
            .iter()
            .filter(|(_, s)| s.epoch < speaker.epoch && s.voice.seconds() >= MIN_MERGE_SECONDS)
            .filter_map(|(id, s)| Some((*id, speaker.voice.similarity(&s.voice)?)))
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        let (best, score) = *ranked.first()?;
        let best_voice = &self.speakers.get(&best)?.voice;
        // 云端偶尔把一个人拆成两个编号，它们互相像不算「分不清」。
        let rival = ranked[1..].iter().find(|(id, _)| {
            self.speakers
                .get(id)
                .and_then(|s| s.voice.similarity(best_voice))
                .is_none_or(|s| s < SAME_PERSON_THRESHOLD)
        });
        let clear = rival.is_none_or(|r| score - r.1 >= MATCH_MARGIN);
        (score >= SAME_PERSON_THRESHOLD && clear).then_some(best)
    }

    fn identify(&mut self, speaker_id: i32) -> Option<Update> {
        let speaker = self.speakers.get_mut(&speaker_id)?;
        let person = self.library.identify(&speaker.voice).map(|(p, score)| {
            log::debug!("[voiceprint] speaker {speaker_id} matched with score {score:.2}");
            Identity {
                person_id: p.id.clone(),
                name: p.name.clone(),
            }
        });
        if person == speaker.person {
            return None;
        }
        speaker.person.clone_from(&person);
        Some(Update::Identified { speaker_id, person })
    }
}

#[cfg(test)]
mod tests {
    use super::super::matcher::{Person, tests::at};
    use super::*;

    fn library() -> Library {
        Library {
            people: vec![Person {
                id: "p1".into(),
                name: "Alice".into(),
                samples: vec![vec![1.0, 0.0]],
            }],
        }
    }

    fn alice() -> Option<Identity> {
        Some(Identity {
            person_id: "p1".into(),
            name: "Alice".into(),
        })
    }

    // 说够 15 秒才报名字，且只报一次。
    #[test]
    fn names_a_known_speaker_once_enough_speech_is_heard() {
        let mut t = Tracker::new(library());
        assert!(t.observe(0, 0, &at(0.9), 8.0).is_empty());
        assert_eq!(
            t.observe(0, 0, &at(0.9), 8.0),
            vec![Update::Identified {
                speaker_id: 0,
                person: alice()
            }]
        );
        assert!(t.observe(0, 0, &at(0.9), 8.0).is_empty());
    }

    // 听得更多之后发现不像，要把名字撤回，而不是将错就错。
    #[test]
    fn withdraws_a_name_when_later_speech_disagrees() {
        let mut t = Tracker::new(library());
        t.observe(0, 0, &at(0.6), 15.0);
        let mut last = Vec::new();
        for _ in 0..4 {
            let updates = t.observe(0, 0, &at(0.0), 15.0);
            if !updates.is_empty() {
                last = updates;
            }
        }
        assert_eq!(
            last,
            vec![Update::Identified {
                speaker_id: 0,
                person: None
            }]
        );
    }

    // 重连后云端把编号重排：声音相同的并回原来的编号，声音不同的保持独立。
    #[test]
    fn merges_the_same_voice_across_sessions() {
        let mut t = Tracker::new(Library::default());
        t.observe(0, 0, &[1.0, 0.0], 15.0);
        t.observe(1, 0, &[0.0, 1.0], 15.0);
        assert!(t.observe(2, 1, &[0.05, 1.0], 4.0).is_empty(), "too short");
        assert_eq!(
            t.observe(2, 1, &[0.05, 1.0], 5.0),
            vec![Update::Merged { from: 2, to: 1 }]
        );
        assert!(t.observe(3, 1, &[-1.0, 0.0], 15.0).is_empty());
        // 合并通知送达之前，旧编号的语音仍算到合并后的人头上，不能再冒出一个新说话人。
        assert!(t.observe(2, 1, &[0.0, 1.0], 15.0).is_empty());
        assert_eq!(t.seconds(2), t.seconds(1));
    }

    // 同一次连接内云端已经判定是两个人，不能因为声音接近就合并。
    #[test]
    fn never_merges_speakers_of_the_same_session() {
        let mut t = Tracker::new(Library::default());
        t.observe(0, 0, &[1.0, 0.0], 15.0);
        assert!(t.observe(1, 0, &[1.0, 0.0], 15.0).is_empty());
    }

    // 继续录制：旧录音里的人作为种子，新连接里的同一个人并回去。
    #[test]
    fn merges_into_speakers_seeded_from_the_previous_recording() {
        let mut t = Tracker::new(library());
        t.seed(4, Voice::from_parts(&[1.0, 0.0], 30.0));
        assert_eq!(
            t.observe(7, 1, &at(0.98), 10.0),
            vec![
                Update::Merged { from: 7, to: 4 },
                Update::Identified {
                    speaker_id: 4,
                    person: alice()
                },
            ]
        );
    }
}
