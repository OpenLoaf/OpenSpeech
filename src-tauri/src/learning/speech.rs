// 朗读：OpenLoaf 语音合成（OL-TL-012，Qwen-Audio-3.1-TTS-Flash），合成结果缓存在本机。
//
// 只有 SaaS 通道，自定义 AI 供应商的用户也要登录 OpenLoaf 才能朗读。

use std::path::{Path, PathBuf};
use std::time::Duration;

use openloaf_saas::v4_tools::{
    TtsInstructOlTl012Format, TtsInstructOlTl012Input, TtsInstructOlTl012Params,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager, Runtime, ipc::Response};

use super::{ERR_NETWORK_UNAVAILABLE, ERR_NOT_AUTHENTICATED, ERR_UNAUTHORIZED};
use crate::openloaf::{RefreshOutcome, SharedOpenLoaf, handle_session_expired};

/// 上游单次上限 10 000 字；听写译文远到不了，超出按错误处理而不是悄悄只读一半。
const MAX_TEXT_CHARS: usize = 10_000;
const SYNTH_TIMEOUT: Duration = Duration::from_secs(60);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// 单词几 KB、句子几十 KB，100 MB 够放几千段；超出时从最久没播的删起。
const CACHE_MAX_BYTES: u64 = 100 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpeechKind {
    Word,
    Sentence,
}

/// 给出具体的人设，读出来才像真人；只写「自然、清楚」这类形容词会读得很平。
/// 改指令会让缓存 key 变化，等于全部重新合成。
fn instruction_for(lang: &str, kind: SpeechKind) -> &'static str {
    match (kind, lang) {
        (SpeechKind::Word, "en") => {
            "Pronounce this single English word in a clear standard British accent (Received Pronunciation), like a British dictionary recording. Neutral tone, slightly slow, say nothing else."
        }
        (SpeechKind::Sentence, "en") => {
            "Read this in a natural standard British accent (Received Pronunciation), like a BBC Learning English presenter: clear, warm and at a moderate pace."
        }
        (SpeechKind::Word, _) => {
            "Pronounce this single word clearly, like a native speaker recording a dictionary. Neutral tone, slightly slow, say nothing else."
        }
        (SpeechKind::Sentence, _) => {
            "Read this like a native-speaking radio presenter on a language-learning programme: natural, warm, clear and at a moderate pace."
        }
    }
}

/// 每种学习语言一个母语音色。英文用英式，与查词返回的英式音标一致。
fn voice_for(lang: &str) -> &'static str {
    match lang {
        "ja" => "qwen-audio-3.1-tts-flash-nagi_ja",
        "ko" => "qwen-audio-3.1-tts-flash-haneul_ko",
        "fr" => "qwen-audio-3.1-tts-flash-aube_fr",
        "de" => "qwen-audio-3.1-tts-flash-lerche_de",
        "es" => "qwen-audio-3.1-tts-flash-albor_es",
        "zh" | "zh-TW" => "longanhuan_v3.1",
        _ => "Eric_v3.1",
    }
}

fn cache_file_name(voice: &str, instruction: &str, text: &str) -> String {
    let mut hasher = Sha256::new();
    for part in [voice, instruction, text] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    format!("{}.mp3", hex::encode(hasher.finalize()))
}

fn cache_dir<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf, String> {
    let base = app
        .path()
        .app_cache_dir()
        .map_err(|e| format!("app_cache_dir: {e}"))?;
    Ok(base.join("speech"))
}

/// 返回 mp3 字节。本机有缓存时不联网、不扣积分。
#[tauri::command]
pub async fn learning_speak<R: Runtime>(
    app: AppHandle<R>,
    text: String,
    lang: String,
    kind: SpeechKind,
) -> Result<Response, String> {
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err("empty_text".to_string());
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err("text_too_long".to_string());
    }
    let voice = voice_for(&lang);
    let instruction = instruction_for(&lang, kind);
    let dir = cache_dir(&app)?;
    let path = dir.join(cache_file_name(voice, instruction, &text));
    if let Ok(bytes) = tokio::fs::read(&path).await {
        touch(&path);
        return Ok(Response::new(bytes));
    }

    let started = std::time::Instant::now();
    let url = synthesize(&app, &text, voice, instruction).await?;
    let bytes = download(&url).await?;
    log::info!(
        "[learning] speech ok kind={kind:?} lang={lang} chars={} bytes={} ms={}",
        text.chars().count(),
        bytes.len(),
        started.elapsed().as_millis(),
    );
    // 缓存写失败不影响这次播放，下次再合成一次而已。
    if let Err(e) = store(&dir, &path, &bytes) {
        log::warn!("[learning] speech cache write failed: {e}");
    }
    Ok(Response::new(bytes))
}

async fn synthesize<R: Runtime>(
    app: &AppHandle<R>,
    text: &str,
    voice: &str,
    instruction: &str,
) -> Result<String, String> {
    let ol: SharedOpenLoaf = app.state::<SharedOpenLoaf>().inner().clone();
    let mut outcome = ol.ensure_access_token_fresh().await;
    let mut retried = false;
    loop {
        match outcome {
            RefreshOutcome::Refreshed => {}
            RefreshOutcome::Network => return Err(ERR_NETWORK_UNAVAILABLE.to_string()),
            RefreshOutcome::AuthLost => {
                handle_session_expired(app, &ol);
                return Err(ERR_UNAUTHORIZED.to_string());
            }
        }
        let client = ol
            .authenticated_client()
            .ok_or_else(|| ERR_NOT_AUTHENTICATED.to_string())?;
        let input = TtsInstructOlTl012Input::new(text);
        let params = TtsInstructOlTl012Params {
            voice: Some(voice.to_string()),
            instruction: Some(instruction.to_string()),
            format: Some(TtsInstructOlTl012Format::Mp3),
            ..Default::default()
        };
        // SDK 是同步的且没有读超时，超时后线程会留到 socket 断开，但界面能先退出加载态。
        let task = tokio::task::spawn_blocking(move || {
            client.tools_v4().tts_instruct_ol_tl_012(&input, &params)
        });
        let result = tokio::time::timeout(SYNTH_TIMEOUT, task)
            .await
            .map_err(|_| "learning_speech_timeout".to_string())?
            .map_err(|e| format!("learning_speech_join: {e}"))?;
        match result {
            Ok(r) => {
                log::info!("[learning] speech credits={}", r.credits_consumed);
                return Ok(r.data.audio_url);
            }
            Err(openloaf_saas::SaaSError::Http { status: 401, .. }) => {
                outcome = if retried {
                    RefreshOutcome::AuthLost
                } else {
                    ol.ensure_fresh_token().await
                };
                retried = true;
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

async fn download(url: &str) -> Result<Vec<u8>, String> {
    if !url.starts_with("https://") {
        return Err("learning_speech_bad_url".to_string());
    }
    // 错误信息里的 URL 带签名，不能进日志或界面。
    let resp = crate::http::client()
        .get(url)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| format!("learning_speech_download: {}", e.without_url()))?;
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("learning_speech_download: {}", e.without_url()))?;
    if bytes.is_empty() {
        return Err("learning_speech_download: empty audio".to_string());
    }
    Ok(bytes.to_vec())
}

/// 命中缓存时更新修改时间，清理按「最久没播」而不是「最早合成」。
fn touch(path: &Path) {
    if let Ok(f) = std::fs::File::options().append(true).open(path) {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
}

fn store(dir: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    // 先写临时文件再改名：中途退出不会留下半截音频，以后一直播坏的。
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    prune(dir, CACHE_MAX_BYTES)
}

fn prune(dir: &Path, max_bytes: u64) -> std::io::Result<()> {
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            meta.is_file()
                .then(|| Some((meta.modified().ok()?, meta.len(), entry.path())))?
        })
        .collect();
    let mut total: u64 = files.iter().map(|(_, len, _)| len).sum();
    if total <= max_bytes {
        return Ok(());
    }
    files.sort_by_key(|(modified, ..)| *modified);
    for (_, len, path) in files {
        if total <= max_bytes {
            break;
        }
        std::fs::remove_file(&path)?;
        total -= len;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 同一个词以「单词」和「句子」两种方式朗读，语气不同，不能共用缓存。
    #[test]
    fn cache_name_depends_on_voice_instruction_and_text() {
        let word = instruction_for("en", SpeechKind::Word);
        let sentence = instruction_for("en", SpeechKind::Sentence);
        let base = cache_file_name("Eric_v3.1", word, "meeting");
        assert_eq!(base, cache_file_name("Eric_v3.1", word, "meeting"));
        for other in [
            cache_file_name("Emily_v3.1", word, "meeting"),
            cache_file_name("Eric_v3.1", sentence, "meeting"),
            cache_file_name("Eric_v3.1", word, "meet"),
        ] {
            assert_ne!(base, other);
        }
        assert!(base.ends_with(".mp3"));
    }

    #[test]
    fn prune_removes_least_recently_played_first() {
        let dir = std::env::temp_dir().join(format!("ol-speech-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let now = std::time::SystemTime::now();
        for (name, age) in [("old", 300), ("mid", 200), ("new", 100)] {
            let path = dir.join(name);
            std::fs::write(&path, [0u8; 10]).unwrap();
            std::fs::File::options()
                .append(true)
                .open(&path)
                .unwrap()
                .set_modified(now - Duration::from_secs(age))
                .unwrap();
        }
        // 最早合成的刚刚又播过一次，应该留下。
        touch(&dir.join("old"));

        prune(&dir, 20).unwrap();

        assert!(dir.join("old").exists());
        assert!(!dir.join("mid").exists());
        assert!(dir.join("new").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
