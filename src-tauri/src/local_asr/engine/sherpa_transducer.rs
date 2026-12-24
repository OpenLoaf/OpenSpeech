// sherpa-onnx 流式 transducer（zipformer 系，如 X-ASR）。
//
// 端点检测用 sherpa 内置三规则（与 sherpa 官方示例同值）：
//   rule1 无任何输出时尾部静音 2.4s、rule2 有输出后尾部静音 1.2s、rule3 单句 20s
// 命中后当前句定稿（Final）并 reset，后续语音算下一句——对应 RealtimeBackendEvent
// 的 sentence_id 递增语义。
//
// 热词走每流参数（create_stream_with_hotwords），只有 modified_beam_search 支持；
// reset 会把热词状态拨回起点，切句后继续有效。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use sherpa_onnx::{OnlineRecognizer, OnlineRecognizerConfig, OnlineStream};

use super::hotwords::{self, HotwordEncoder};
use super::{LocalAsrEngine, LocalAsrStream, SAMPLE_RATE, StreamUpdate, tidy_text};
use crate::local_asr::error::LocalAsrError;

/// beam 宽度：sherpa 默认值，4 路已够热词把被压住的候选救回来。
const MAX_ACTIVE_PATHS: i32 = 4;

pub struct SherpaTransducerEngine {
    model_id: &'static str,
    recognizer: OnlineRecognizer,
    /// None = 热词不可用（词表读不出 / vocab 写不下），退回普通识别。
    hotwords: Option<HotwordEncoder>,
    tail_padding_ms: u32,
}

impl SherpaTransducerEngine {
    pub fn load(
        model_id: &'static str,
        encoder: &Path,
        decoder: &Path,
        joiner: &Path,
        tokens: &Path,
        tail_padding_ms: u32,
        num_threads: i32,
    ) -> Result<Self, LocalAsrError> {
        let path = |p: &Path| Some(p.to_string_lossy().into_owned());
        let mut config = OnlineRecognizerConfig::default();
        config.model_config.transducer.encoder = path(encoder);
        config.model_config.transducer.decoder = path(decoder);
        config.model_config.transducer.joiner = path(joiner);
        config.model_config.tokens = path(tokens);
        config.model_config.num_threads = num_threads;
        let hotwords = match prepare_hotwords(tokens) {
            Ok((encoder, vocab)) => {
                config.decoding_method = Some("modified_beam_search".into());
                config.max_active_paths = MAX_ACTIVE_PATHS;
                config.model_config.modeling_unit = Some("bpe".into());
                config.model_config.bpe_vocab = path(&vocab);
                Some(encoder)
            }
            Err(e) => {
                eprintln!("hotwords disabled for {model_id}: {e}");
                config.decoding_method = Some("greedy_search".into());
                None
            }
        };
        config.enable_endpoint = true;
        config.rule1_min_trailing_silence = 2.4;
        config.rule2_min_trailing_silence = 1.2;
        config.rule3_min_utterance_length = 20.0;

        let recognizer = OnlineRecognizer::create(&config).ok_or_else(|| {
            LocalAsrError::Load(format!(
                "sherpa OnlineRecognizer::create failed for {model_id}"
            ))
        })?;
        Ok(Self {
            model_id,
            recognizer,
            hotwords,
            tail_padding_ms,
        })
    }

    fn create_stream(&self, vocabulary: &BTreeMap<String, u8>) -> OnlineStream {
        if let Some(encoder) = &self.hotwords
            && !vocabulary.is_empty()
        {
            let (list, skipped) = encoder.encode(vocabulary);
            if skipped > 0 {
                eprintln!(
                    "hotwords: skipped {skipped}/{} unencodable words",
                    vocabulary.len()
                );
            }
            if !list.is_empty() {
                return self.recognizer.create_stream_with_hotwords(&list);
            }
        }
        self.recognizer.create_stream()
    }
}

/// 读词表建编码器，并在模型目录里备好 sherpa 要的 bpe.vocab。
fn prepare_hotwords(tokens: &Path) -> std::io::Result<(HotwordEncoder, std::path::PathBuf)> {
    let text = std::fs::read_to_string(tokens)?;
    let vocab = tokens.with_file_name("bpe.vocab");
    hotwords::ensure_bpe_vocab(&vocab, &text)?;
    Ok((HotwordEncoder::from_tokens(&text), vocab))
}

impl LocalAsrEngine for SherpaTransducerEngine {
    fn model_id(&self) -> &str {
        self.model_id
    }

    fn open_stream(self: Arc<Self>, vocabulary: &BTreeMap<String, u8>) -> Box<dyn LocalAsrStream> {
        let stream = self.create_stream(vocabulary);
        Box::new(SherpaTransducerStream {
            engine: self,
            stream,
            last_partial: String::new(),
            finished: false,
        })
    }
}

struct SherpaTransducerStream {
    // 持有 Arc 保证 recognizer 活得比 stream 长（stream 的 C 句柄依赖 recognizer）。
    engine: Arc<SherpaTransducerEngine>,
    stream: OnlineStream,
    last_partial: String,
    finished: bool,
}

impl SherpaTransducerStream {
    fn current_text(&self) -> String {
        self.engine
            .recognizer
            .get_result(&self.stream)
            .map(|r| tidy_text(&r.text))
            .unwrap_or_default()
    }
}

impl LocalAsrStream for SherpaTransducerStream {
    fn accept(&mut self, samples: &[f32]) {
        if self.finished || samples.is_empty() {
            return;
        }
        self.stream.accept_waveform(SAMPLE_RATE as i32, samples);
    }

    fn finish(&mut self) {
        if self.finished {
            return;
        }
        let pad = vec![0.0f32; (SAMPLE_RATE * self.engine.tail_padding_ms / 1000) as usize];
        self.stream.accept_waveform(SAMPLE_RATE as i32, &pad);
        self.stream.input_finished();
        self.finished = true;
    }

    fn drain(&mut self, out: &mut Vec<StreamUpdate>) {
        let rec = &self.engine.recognizer;
        while rec.is_ready(&self.stream) {
            rec.decode(&self.stream);
        }

        let text = self.current_text();
        if rec.is_endpoint(&self.stream) {
            if !text.is_empty() {
                out.push(StreamUpdate::Final(text));
            }
            rec.reset(&self.stream);
            self.last_partial.clear();
            return;
        }

        if self.finished {
            // 输入已结束且解码排空：剩余文本就是最后一句，直接定稿。
            if !text.is_empty() {
                out.push(StreamUpdate::Final(text));
            }
            rec.reset(&self.stream);
            self.last_partial.clear();
            return;
        }

        if text != self.last_partial {
            self.last_partial = text.clone();
            out.push(StreamUpdate::Partial(text));
        }
    }
}
