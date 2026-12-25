// 声纹比对：一段段说话声累加成「一个说话人」，再和已知的人比相似度。纯计算，可单测。
//
// 阈值来自本机 23 场真实会议、49 个已标名说话人的回放（`voiceprint::eval` 可复跑）：
// 同一人跨会议的相似度中位数约 0.63，不同人 p99 约 0.53。换模型必须重测全部常量。

/// 与某人的相似度达到这个值才算认出来。宁可认不出也不认错。
pub const MATCH_THRESHOLD: f32 = 0.5;
/// 第一名至少要领先第二名这么多，否则视为分不清。
pub const MATCH_MARGIN: f32 = 0.05;
/// 两份声纹像到这个程度就当成同一个人：用来提示合并、也用来在同一场会议里合并编号。
pub const SAME_PERSON_THRESHOLD: f32 = 0.6;
/// 说话累计到这么多秒才开始认人；更短的声音特征不稳定。
pub const MIN_MATCH_SECONDS: f32 = 15.0;
/// 一个人有多份样本时取最像的几份求平均：同一人在不同麦克风下差异很大，和全部样本
/// 平均会被拉低，只看最像的一份又容易误认。
const TOP_SAMPLES: usize = 3;
/// 单句最多用这么多秒，也是单句权重的上限。
pub const MAX_SEGMENT_SECONDS: f32 = 15.0;

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn normalized(v: &[f32]) -> Option<Vec<f32>> {
    let norm = dot(v, v).sqrt();
    (norm.is_finite() && norm > 1e-6).then(|| v.iter().map(|x| x / norm).collect())
}

/// 一个说话人到目前为止的声音特征：各句声纹按时长加权求和。
#[derive(Debug, Clone, Default)]
pub struct Voice {
    sum: Vec<f32>,
    seconds: f32,
}

impl Voice {
    #[cfg(test)]
    pub fn from_parts(vector: &[f32], seconds: f32) -> Self {
        let mut voice = Self::default();
        if let Some(v) = normalized(vector) {
            voice.sum = v.iter().map(|x| x * seconds).collect();
            voice.seconds = seconds;
        }
        voice
    }

    pub fn add(&mut self, embedding: &[f32], seconds: f32) {
        let Some(v) = normalized(embedding) else {
            return;
        };
        self.absorb(&Self {
            sum: v
                .iter()
                .map(|x| x * seconds.min(MAX_SEGMENT_SECONDS))
                .collect(),
            seconds: seconds.min(MAX_SEGMENT_SECONDS),
        });
    }

    pub fn absorb(&mut self, other: &Voice) {
        if self.sum.is_empty() {
            self.sum = other.sum.clone();
        } else {
            for (a, b) in self.sum.iter_mut().zip(&other.sum) {
                *a += b;
            }
        }
        self.seconds += other.seconds;
    }

    pub fn seconds(&self) -> f32 {
        self.seconds
    }

    /// 归一化后的声纹；还没有任何有效语音时为 None。
    pub fn vector(&self) -> Option<Vec<f32>> {
        normalized(&self.sum)
    }

    pub fn similarity(&self, other: &Voice) -> Option<f32> {
        Some(dot(&self.vector()?, &other.vector()?))
    }
}

#[derive(Debug, Clone)]
pub struct Person {
    pub id: String,
    pub name: String,
    pub samples: Vec<Vec<f32>>,
}

impl Person {
    fn score(&self, vector: &[f32]) -> Option<f32> {
        let mut scores: Vec<f32> = self.samples.iter().map(|s| dot(s, vector)).collect();
        scores.sort_by(|a, b| b.total_cmp(a));
        scores.truncate(TOP_SAMPLES);
        (!scores.is_empty()).then(|| scores.iter().sum::<f32>() / scores.len() as f32)
    }

    /// 两个人的声音有多像，用来提示「可能是同一个人」。
    pub fn similarity(&self, other: &Person) -> Option<f32> {
        let mut scores: Vec<f32> = self
            .samples
            .iter()
            .filter_map(|sample| other.score(sample))
            .collect();
        scores.sort_by(|a, b| b.total_cmp(a));
        scores.truncate(TOP_SAMPLES);
        (!scores.is_empty()).then(|| scores.iter().sum::<f32>() / scores.len() as f32)
    }

    pub fn looks_like(&self, other: &Person) -> bool {
        self.similarity(other)
            .is_some_and(|s| s >= SAME_PERSON_THRESHOLD)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Library {
    pub people: Vec<Person>,
}

impl Library {
    /// 所有人按相似度从高到低。
    pub fn ranked(&self, voice: &Voice) -> Vec<(&Person, f32)> {
        let Some(vector) = voice.vector() else {
            return Vec::new();
        };
        let mut ranked: Vec<(&Person, f32)> = self
            .people
            .iter()
            .filter_map(|p| Some((p, p.score(&vector)?)))
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        ranked
    }

    /// 认人。声音不够长、不够像、或分不清是哪一个时返回 None。
    pub fn identify(&self, voice: &Voice) -> Option<(&Person, f32)> {
        if voice.seconds() < MIN_MATCH_SECONDS {
            return None;
        }
        let ranked = self.ranked(voice);
        let best = *ranked.first()?;
        // 同一个人常以几种写法各存一份（「张总」「张敏」），它们互相像不算「分不清」，
        // 否则用户没手动合并之前，这个人永远认不出来。
        let rival = ranked[1..].iter().find(|(p, _)| !best.0.looks_like(p));
        let clear = rival.is_none_or(|r| best.1 - r.1 >= MATCH_MARGIN);
        (best.1 >= MATCH_THRESHOLD && clear).then_some(best)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// 与 x 轴夹角余弦为 `cos` 的二维单位向量。
    pub(crate) fn at(cos: f32) -> Vec<f32> {
        vec![cos, (1.0 - cos * cos).sqrt()]
    }

    fn person(id: &str, samples: Vec<Vec<f32>>) -> Person {
        Person {
            id: id.into(),
            name: id.to_uppercase(),
            samples,
        }
    }

    fn spoken(vector: &[f32], seconds: f32) -> Voice {
        Voice::from_parts(vector, seconds)
    }

    #[test]
    fn identifies_the_closest_person() {
        let lib = Library {
            people: vec![
                person("a", vec![vec![1.0, 0.0]]),
                person("b", vec![vec![0.0, 1.0]]),
            ],
        };
        let (p, score) = lib.identify(&spoken(&at(0.95), 20.0)).unwrap();
        assert_eq!(p.id, "a");
        assert!((score - 0.95).abs() < 1e-3);
    }

    // 认错比认不出更糟：声音太短、不够像、两个人差不多像，都必须回答「不知道」。
    #[test]
    fn stays_unknown_when_unsure() {
        let one = Library {
            people: vec![person("a", vec![vec![1.0, 0.0]])],
        };
        assert!(one.identify(&spoken(&at(0.95), 14.0)).is_none());
        assert!(one.identify(&spoken(&at(0.45), 60.0)).is_none());

        let twins = Library {
            people: vec![
                person("a", vec![vec![0.70, 0.71]]),
                person("b", vec![vec![0.72, -0.69]]),
            ],
        };
        assert!(twins.identify(&spoken(&[1.0, 0.0], 60.0)).is_none());
        assert!(
            Library::default()
                .identify(&spoken(&at(1.0), 60.0))
                .is_none()
        );
    }

    // 「张总」「张敏」是同一个人的两种写法：合并之前也得认得出来。
    #[test]
    fn duplicate_entries_of_one_person_do_not_block_each_other() {
        let lib = Library {
            people: vec![person("a", vec![at(0.90)]), person("b", vec![at(0.92)])],
        };
        let (p, _) = lib.identify(&spoken(&[1.0, 0.0], 60.0)).unwrap();
        assert_eq!(p.id, "b");
    }

    // 同一人换了麦克风时，旧样本里总有几份不像；不能因此拉低最终得分。
    #[test]
    fn scores_against_the_most_similar_samples() {
        let lib = Library {
            people: vec![person(
                "a",
                vec![at(0.9), at(0.9), at(0.9), at(0.1), at(0.1), at(0.1)],
            )],
        };
        let (_, score) = lib.identify(&spoken(&[1.0, 0.0], 20.0)).unwrap();
        assert!((score - 0.9).abs() < 1e-3);
    }

    // 长句比短句更可信；但单句再长也不能一句定音。
    #[test]
    fn weights_segments_by_capped_duration() {
        let mut v = Voice::default();
        v.add(&[1.0, 0.0], 300.0);
        assert_eq!(v.seconds(), MAX_SEGMENT_SECONDS);
        v.add(&[0.0, 1.0], 15.0);
        let vector = v.vector().unwrap();
        assert!((vector[0] - vector[1]).abs() < 1e-3);
    }

    #[test]
    fn silence_does_not_corrupt_a_voice() {
        let mut v = Voice::default();
        v.add(&[0.0, 0.0], 5.0);
        assert!(v.vector().is_none());
        v.add(&[1.0, 0.0], 5.0);
        v.add(&[f32::NAN, 0.0], 5.0);
        assert_eq!(v.vector().unwrap(), vec![1.0, 0.0]);
        assert_eq!(v.seconds(), 5.0);
    }
}
