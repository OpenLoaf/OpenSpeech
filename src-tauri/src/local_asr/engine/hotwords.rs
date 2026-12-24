// 本地 transducer 的热词编码：把词典词表翻成 sherpa 的热词串，并生成它要的 bpe.vocab。
//
// 为什么要自己先过滤：sherpa 编码热词时只要有**一个**词落到 <unk>，就放弃整张表
// （日志 `No hotwords will be used`），表现是「词典突然全不生效」且没有报错。X-ASR 的
// 词表里没有数字，`context7`、`ESP32` 这类词必然触发，所以编不了的词必须在这里剔掉。

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

/// 用户词典的权重下限（前端 WEIGHT_USER_TERM = 4）；领域词 / 热门词低于它。
const USER_TERM_WEIGHT: u8 = 4;
/// 每个 token 的加分。用户自己加的词偏得重一些；系统建议的词数量多、多数与当前句
/// 无关，偏重了会把正常的话往热词上拽。
const USER_TERM_SCORE: f32 = 2.0;
const SUGGESTED_SCORE: f32 = 1.0;

/// 模型词表里能直接拼出来的字符。
pub struct HotwordEncoder {
    /// 词首汉字：词表里以「▁字」形式存在。
    cjk: HashSet<char>,
    /// 半角字符：单字符 token 存在即可拼出任意组合。
    ascii: HashSet<char>,
}

impl HotwordEncoder {
    pub fn from_tokens(tokens: &str) -> Self {
        let mut cjk = HashSet::new();
        let mut ascii = HashSet::new();
        for piece in pieces(tokens) {
            let mut chars = piece.chars();
            match (chars.next(), chars.next(), chars.next()) {
                (Some('▁'), Some(c), None) if is_han(c) => {
                    cjk.insert(c);
                }
                (Some(c), None, None) if c.is_ascii_graphic() => {
                    ascii.insert(c);
                }
                _ => {}
            }
        }
        Self { cjk, ascii }
    }

    /// 编成 sherpa 每流热词串：一行一个词，汉字逐字用空格隔开，行尾 ` :分数`。
    /// 返回 (热词串, 被剔除的词数)；没有可用词时串为空。
    pub fn encode(&self, words: &BTreeMap<String, u8>) -> (String, usize) {
        let mut lines = Vec::with_capacity(words.len());
        let mut skipped = 0;
        for (word, weight) in words {
            match self.encode_word(word) {
                Some(units) => {
                    let score = if *weight >= USER_TERM_WEIGHT {
                        USER_TERM_SCORE
                    } else {
                        SUGGESTED_SCORE
                    };
                    lines.push(format!("{units} :{score:.1}"));
                }
                None => skipped += 1,
            }
        }
        (lines.join("\n"), skipped)
    }

    fn encode_word(&self, word: &str) -> Option<String> {
        let mut out = String::with_capacity(word.len() * 2);
        for c in word.chars() {
            if is_han(c) {
                if !self.cjk.contains(&c) {
                    return None;
                }
                out.push(' ');
                out.push(c);
                out.push(' ');
            } else if c.is_whitespace() || c == '/' {
                // sherpa 把 `/` 当词条分隔符，留着会把一个词拆成两条。
                out.push(' ');
            } else if self.ascii.contains(&c) {
                out.push(c);
            } else {
                return None;
            }
        }
        let units: Vec<&str> = out.split_whitespace().collect();
        // 以 `:` `#` `@` 开头的单元会被当成分数 / 阈值 / 原词指令解析。
        if units.is_empty() || units.iter().any(|u| u.starts_with([':', '#', '@'])) {
            return None;
        }
        Some(units.join(" "))
    }
}

/// tokens.txt 每行 `<piece> <id>`；piece 本身不含空格。
fn pieces(tokens: &str) -> impl Iterator<Item = &str> {
    tokens
        .lines()
        .filter_map(|l| l.trim_end().rsplit_once(' ').map(|(p, _)| p))
}

fn is_han(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF)
}

/// 由 tokens.txt 生成 sherpa 需要的 bpe.vocab（`piece<TAB>score`）。BPE 模型的分数只表示
/// 合并先后，等于负的 id；归档里只有二进制 bpe.model，没有现成的 vocab。
pub fn bpe_vocab_from_tokens(tokens: &str) -> String {
    pieces(tokens)
        .enumerate()
        .map(|(i, p)| format!("{p}\t-{i}\n"))
        .collect()
}

/// 确保 `path` 处有与词表一致的 bpe.vocab。先写临时文件再改名，避免半截文件被加载。
pub fn ensure_bpe_vocab(path: &Path, tokens: &str) -> std::io::Result<()> {
    let want = bpe_vocab_from_tokens(tokens);
    if std::fs::read_to_string(path).is_ok_and(|have| have == want) {
        return Ok(());
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, want)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKENS: &str = "<blk> 0\n▁, 1\n▁负 2\n▁荷 3\nC 4\nL 5\nI 6\nt 7\nx 8\n▁th 9\n";

    fn words(list: &[(&str, u8)]) -> BTreeMap<String, u8> {
        list.iter().map(|(w, s)| (w.to_string(), *s)).collect()
    }

    // 汉字必须逐字隔开（词表里是「▁字」），英文保持连写交给 BPE 切。
    #[test]
    fn encodes_han_per_char_and_keeps_latin_runs() {
        let e = HotwordEncoder::from_tokens(TOKENS);
        let (s, skipped) = e.encode(&words(&[("负荷", 4), ("CLI", 2), ("CLI负荷", 4)]));
        assert_eq!(s, "CLI :1.0\nCLI 负 荷 :2.0\n负 荷 :2.0");
        assert_eq!(skipped, 0);
    }

    // 回归点：一个编不了的词会让 sherpa 丢掉整张表，所以只剔它自己、保留其余。
    #[test]
    fn drops_only_unencodable_words() {
        let e = HotwordEncoder::from_tokens(TOKENS);
        let (s, skipped) = e.encode(&words(&[("CLI7", 4), ("负载", 4), ("负荷", 4)]));
        assert_eq!(s, "负 荷 :2.0");
        assert_eq!(skipped, 2);
    }

    // `/` 是词条分隔符、`:` 开头是分数语法，原样放进去会被误解析。
    #[test]
    fn neutralizes_sherpa_syntax_characters() {
        let e = HotwordEncoder::from_tokens("t 0\nx 1\n: 2\n/ 3\n");
        let (s, skipped) = e.encode(&words(&[("t/x", 4), (":t", 4), (" ", 4)]));
        assert_eq!(s, "t x :2.0");
        assert_eq!(skipped, 2);
    }

    #[test]
    fn vocab_scores_follow_token_order() {
        assert!(bpe_vocab_from_tokens(TOKENS).starts_with("<blk>\t-0\n▁,\t-1\n▁负\t-2\n"));
    }
}
