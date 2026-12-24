//! OL-TL-RT-007（整句听写「边说边传」）批量评测：按真实语速推流，量「松手 → 服务端收尾」
//! 的耗时，并输出识别文字与积分。和 asr_ab_runner（OL-TL-010 文件转写）对比即可判断
//! 换通道后快了多少、准确率有没有掉。
//!
//! 用法：--pcm16-file <path> [--pcm16-file <path> ...]   16k mono PCM16 LE 裸流
//! 可选：
//!   --vocab-file <path>   即时热词，每行 `词` 或 `词<TAB>权重`（默认权重 4）
//!   --lang <zh|en|...>    语种提示，默认不传（上游自动判定）
//!   --disfluency          打开口水词过滤（产品里目前不开）
//!
//! 每个文件输出一行 JSON：connect_ms / first_partial_ms（从开始说话算）/ partials /
//! finish_to_final_ms / finish_to_closed_ms / close_reason / tail_open / credits / text。
//! 产品以 closed 为准；tail_open=true 表示收尾时还有没定稿的半句，产品会判为不完整并回退。
//! token 取 `~/.openspeech/dev_session.json`（过期先跑 refresh_dev_session），不打印明文。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use openloaf_saas::v4_tools::{RealtimeAsrOlTlRt007Params, RealtimeEvent};
use openloaf_saas::{SaaSClient, SaaSClientConfig};
use serde::Deserialize;
use serde_json::json;

/// 100ms @ 16kHz mono PCM16。
const CHUNK_BYTES: usize = 3200;
const CHUNK: Duration = Duration::from_millis(100);
const CLOSE_DEADLINE: Duration = Duration::from_secs(15);

#[derive(Deserialize)]
struct DevSession {
    access_token: String,
    base_url: String,
}

#[derive(Default)]
struct Outcome {
    segments: BTreeMap<i64, String>,
    last_final_at: Option<Instant>,
    closed_at: Option<Instant>,
    close_reason: Option<String>,
    credits: Option<f64>,
    error: Option<String>,
    first_partial_at: Option<Instant>,
    partials: usize,
    tail_open: bool,
}

impl Outcome {
    fn absorb(&mut self, ev: RealtimeEvent) {
        match ev {
            RealtimeEvent::Partial {
                sentence_id, text, ..
            } if !text.is_empty() => {
                self.first_partial_at.get_or_insert_with(Instant::now);
                self.partials += 1;
                self.tail_open |= !self.segments.contains_key(&sentence_id);
            }
            RealtimeEvent::Final {
                sentence_id, text, ..
            } => {
                self.segments.insert(sentence_id, text);
                self.tail_open = false;
                self.last_final_at = Some(Instant::now());
            }
            RealtimeEvent::Closed {
                reason,
                total_credits,
                ..
            } => {
                self.closed_at = Some(Instant::now());
                self.close_reason = Some(reason);
                self.credits = total_credits;
            }
            RealtimeEvent::Error { code, message } => {
                self.error = Some(format!("{code}: {message}"));
            }
            _ => {}
        }
    }
}

fn load_vocab(path: &Path) -> std::io::Result<BTreeMap<String, u8>> {
    Ok(fs::read_to_string(path)?
        .lines()
        .filter_map(|l| {
            let (word, weight) = l.split_once('\t').unwrap_or((l, "4"));
            let word = word.trim();
            (!word.is_empty()).then(|| (word.to_string(), weight.trim().parse().unwrap_or(4)))
        })
        .collect())
}

fn run_one(
    client: &SaaSClient,
    params: &RealtimeAsrOlTlRt007Params,
    path: &Path,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let pcm = fs::read(path)?;
    let t0 = Instant::now();
    let session = client.tools_v4().realtime_asr_ol_tl_rt_007(params)?;
    let connect_ms = t0.elapsed().as_millis() as u64;

    let mut out = Outcome::default();
    // 按绝对时刻排帧：sleep 的误差不累积，长录音的节奏才和真人说话一致。
    let start = Instant::now();
    for (i, chunk) in pcm.chunks(CHUNK_BYTES).enumerate() {
        let due = start + CHUNK * i as u32;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        session.send_audio(chunk.to_vec())?;
        while let Ok(Some(ev)) = session.try_next_event() {
            out.absorb(ev);
        }
    }

    let released = Instant::now();
    session.finish()?;
    while out.closed_at.is_none() && released.elapsed() < CLOSE_DEADLINE {
        match session.next_event_timeout(Duration::from_millis(20)) {
            Ok(Some(ev)) => out.absorb(ev),
            Ok(None) => {}
            Err(e) => {
                out.error.get_or_insert_with(|| e.to_string());
                break;
            }
        }
    }
    let since_release =
        |t: Option<Instant>| t.map(|t| t.saturating_duration_since(released).as_millis() as u64);
    Ok(json!({
        "file": path.file_name().and_then(|n| n.to_str()),
        "audio_ms": pcm.len() as u64 / 32,
        "connect_ms": connect_ms,
        "first_partial_ms": out.first_partial_at.map(|t| t.duration_since(start).as_millis() as u64),
        "partials": out.partials,
        "tail_open": out.tail_open,
        "finish_to_final_ms": since_release(out.last_final_at),
        "finish_to_closed_ms": since_release(out.closed_at),
        "close_reason": out.close_reason,
        "credits": out.credits,
        "error": out.error,
        "text": out.segments.into_values().collect::<String>(),
    }))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut files: Vec<PathBuf> = Vec::new();
    // 与产品一致：边说边要文字。
    let mut params = RealtimeAsrOlTlRt007Params {
        intermediate_result_enabled: Some(true),
        ..Default::default()
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--pcm16-file" => files.push(it.next().ok_or("--pcm16-file needs a path")?.into()),
            "--vocab-file" => {
                let path = it.next().ok_or("--vocab-file needs a path")?;
                params.vocabulary = Some(load_vocab(Path::new(&path))?);
            }
            "--lang" => params.language_hints = it.next().map(|l| vec![l]),
            "--disfluency" => params.disfluency_removal_enabled = Some(true),
            other => return Err(format!("unknown arg {other}").into()),
        }
    }
    if files.is_empty() {
        return Err("missing --pcm16-file <path>".into());
    }

    let home = std::env::var("HOME")?;
    let sess: DevSession = serde_json::from_slice(&fs::read(
        PathBuf::from(home).join(".openspeech/dev_session.json"),
    )?)?;
    let client = SaaSClient::new(SaaSClientConfig {
        base_url: sess.base_url,
        access_token: Some(sess.access_token),
        ..Default::default()
    });
    for path in &files {
        match run_one(&client, &params, path) {
            Ok(line) => println!("{line}"),
            Err(e) => println!(
                "{}",
                json!({ "file": path.file_name().and_then(|n| n.to_str()), "error": e.to_string() })
            ),
        }
    }
    Ok(())
}
