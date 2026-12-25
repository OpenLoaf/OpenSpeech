//! 会议的流式落盘：audio (OGG/Vorbis) + transcript (jsonl append-only)。
//!
//! 与 dictation 的「内存累积 + stop 一次性编码」不同——会议长达 1-2 小时，
//! 全内存 PCM 会吃几百 MB 内存且进程被杀即丢。流式让强退也能保住前面的数据：
//! BufWriter 内 page 没 flush 也只丢最后几 KB，OGG 是 page-based 容器，
//! ffmpeg 能读前面完整 page 的数据。

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::num::{NonZeroU8, NonZeroU32};
use std::path::PathBuf;

use serde::Serialize;
use vorbis_rs::{VorbisBitrateManagementStrategy, VorbisEncoder, VorbisEncoderBuilder};

use super::transcript::{Anchor, SpeakerMerge};
use crate::meetings::SegmentPayload;

// audio fanout 已 downmix + resample 到 16k mono，writer 不再做转换。
const MEETING_SAMPLE_RATE: u32 = 16_000;
const MEETING_CHANNELS: u16 = 1;
// libvorbis 推荐每 block ~1024 frame；过小 setup 开销大，过大占内存。
const ENCODE_BLOCK_FRAMES: usize = 1024;
// 0.4 ≈ 96 kbps mono，人声完全够；100 分钟约 48 MB。
const OGG_QUALITY: f32 = 0.4;

/// 16k 单声道 OGG Vorbis 编码器：攒够一块再编，长短不一的输入随便喂。
pub(super) struct OggEncoder<W: Write> {
    encoder: VorbisEncoder<W>,
    pending: Vec<f32>,
}

impl<W: Write> OggEncoder<W> {
    pub(super) fn new(sink: W) -> Result<Self, String> {
        let sr = NonZeroU32::new(MEETING_SAMPLE_RATE).unwrap();
        let ch = NonZeroU8::new(MEETING_CHANNELS as u8).unwrap();
        let encoder = VorbisEncoderBuilder::new(sr, ch, sink)
            .map_err(|e| format!("VorbisEncoderBuilder::new: {e}"))?
            .bitrate_management_strategy(VorbisBitrateManagementStrategy::QualityVbr {
                target_quality: OGG_QUALITY,
            })
            .build()
            .map_err(|e| format!("VorbisEncoderBuilder::build: {e}"))?;
        Ok(Self {
            encoder,
            pending: Vec::with_capacity(ENCODE_BLOCK_FRAMES * 2),
        })
    }

    pub(super) fn push(&mut self, samples: &[f32]) -> Result<(), String> {
        self.pending.extend_from_slice(samples);
        while self.pending.len() >= ENCODE_BLOCK_FRAMES {
            self.encoder
                .encode_audio_block([&self.pending[..ENCODE_BLOCK_FRAMES]])
                .map_err(|e| format!("encode_audio_block: {e}"))?;
            self.pending.drain(..ENCODE_BLOCK_FRAMES);
        }
        Ok(())
    }

    /// 编完残块并写入流结束标记，交还 sink。
    pub(super) fn finish(mut self) -> Result<W, String> {
        if !self.pending.is_empty() {
            self.encoder
                .encode_audio_block([&self.pending])
                .map_err(|e| format!("encode_audio_block final: {e}"))?;
        }
        self.encoder
            .finish()
            .map_err(|e| format!("VorbisEncoder::finish: {e}"))
    }
}

pub struct MeetingAudioWriter {
    encoder: OggEncoder<BufWriter<File>>,
    abs_path: PathBuf,
    total_samples: u64,
}

// VorbisEncoder 内部持 `*mut vorbis_info` 这种 raw pointer 所以默认 !Send。
// 实际只在 worker 线程独占——meeting_start 创建后 move 给 worker，停止时随 worker
// 一起 drop，全程零跨线程共享。手动声明 Send 让 worker spawn 编译通过。
unsafe impl Send for MeetingAudioWriter {}

impl MeetingAudioWriter {
    pub fn create(abs_path: PathBuf) -> Result<Self, String> {
        let file =
            File::create(&abs_path).map_err(|e| format!("create {}: {e}", abs_path.display()))?;
        let encoder = OggEncoder::new(BufWriter::new(file))?;
        log::info!("[meetings] audio writer opened: {}", abs_path.display());
        Ok(Self {
            encoder,
            abs_path,
            total_samples: 0,
        })
    }

    /// 把 fanout 来的 16k mono PCM16 LE bytes 编码追加到 OGG。
    pub fn push_pcm16(&mut self, pcm16: &[u8]) -> Result<(), String> {
        let samples: Vec<f32> = pcm16
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / i16::MAX as f32)
            .collect();
        self.total_samples += samples.len() as u64;
        self.encoder.push(&samples)
    }

    /// 把残块 flush 出去并写 EOS page。
    pub fn finalize(self) -> Result<(), String> {
        let mut file = self.encoder.finish()?;
        file.flush().map_err(|e| format!("flush audio: {e}"))?;
        log::info!(
            "[meetings] audio finalized: {} ({} samples ≈ {}ms)",
            self.abs_path.display(),
            self.total_samples,
            self.total_samples * 1000 / MEETING_SAMPLE_RATE as u64,
        );
        Ok(())
    }

    /// 已写入 OGG 的音频毫秒数（按 16k 采样换算）。worker 用它做 resume/reconnect
    /// 的 time_offset 锚点——OGG 实际时长才是字幕时间戳要对齐的真相，vendor end_ms
    /// 不含尾部静音会越攒越早。
    pub fn written_ms(&self) -> u64 {
        self.total_samples * 1000 / MEETING_SAMPLE_RATE as u64
    }
}

#[derive(Serialize)]
struct TranscriptLine<'a> {
    #[serde(rename = "sentenceId")]
    sentence_id: i64,
    #[serde(rename = "speakerId")]
    speaker_id: i32,
    text: &'a str,
    #[serde(rename = "startMs")]
    start_ms: u64,
    #[serde(rename = "endMs")]
    end_ms: u64,
}

pub struct MeetingTranscriptAppender {
    file: BufWriter<File>,
    abs_path: PathBuf,
    /// 已写入的 final 段数，仅用于 finalize 日志。
    written: u32,
}

impl MeetingTranscriptAppender {
    /// `append` = 继续录制，接在原逐字稿后面；否则同 id 的旧文件清空重写。
    pub fn open(abs_path: PathBuf, append: bool) -> Result<Self, String> {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .append(append)
            .truncate(!append)
            .open(&abs_path)
            .map_err(|e| format!("open {}: {e}", abs_path.display()))?;
        log::info!(
            "[meetings] transcript writer opened: {} append={append}",
            abs_path.display()
        );
        let mut writer = Self {
            file: BufWriter::new(file),
            abs_path,
            written: 0,
        };
        if append {
            // 上次若在写到一半时断电，末行没有换行符；先补一个，免得和新的一行粘在一起。
            // 正常情况下多出的空行读取时会跳过。
            writer.write_line("")?;
        }
        Ok(writer)
    }

    fn write_line(&mut self, line: &str) -> Result<(), String> {
        writeln!(self.file, "{line}").map_err(|e| format!("write: {e}"))?;
        self.file.flush().map_err(|e| format!("flush: {e}"))
    }

    fn write_json(&mut self, value: &impl Serialize) -> Result<(), String> {
        let json = serde_json::to_string(value).map_err(|e| format!("serialize: {e}"))?;
        self.write_line(&json)
    }

    pub(super) fn append_anchor(&mut self, anchor: Anchor) -> Result<(), String> {
        self.write_json(&serde_json::json!({ "anchor": anchor }))
    }

    pub(super) fn append_speaker_merge(&mut self, merge: SpeakerMerge) -> Result<(), String> {
        self.write_json(&serde_json::json!({ "speakerMerge": merge }))
    }

    /// 每段 final 写一行 + flush——会议中途强退也保住已识别段。
    pub fn append_final(&mut self, seg: &SegmentPayload) -> Result<(), String> {
        let line = TranscriptLine {
            sentence_id: seg.sentence_id,
            speaker_id: seg.speaker_id,
            text: &seg.text,
            start_ms: seg.start_ms,
            end_ms: seg.end_ms,
        };
        self.write_json(&line)?;
        self.written += 1;
        Ok(())
    }

    pub fn finalize(mut self) -> Result<(), String> {
        self.file.flush().map_err(|e| format!("flush final: {e}"))?;
        log::info!(
            "[meetings] transcript finalized: {} ({} segments)",
            self.abs_path.display(),
            self.written,
        );
        Ok(())
    }
}
