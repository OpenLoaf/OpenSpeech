// 声纹推理子进程：同一个二进制带 `--voiceprint-host <模型路径>` 启动，不初始化 Tauri。
//
// 与本地语音识别同样的理由单独起进程：onnxruntime 释放的内存在 macOS 上不还给系统，
// 退出进程才全额归还。会议录音文件也在子进程里解码，长会议解码出来的几百 MB PCM
// 不会留在主进程。
//
// 协议：stdin / stdout 各一行一个 JSON，一问一答；启动后子进程先主动回一行表示模型
// 已加载。stdin 关闭即退出。

use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use sherpa_onnx::{SpeakerEmbeddingExtractor, SpeakerEmbeddingExtractorConfig};

use super::VoiceprintError;
use crate::meetings::StreamResampler;

pub const HOST_ARG: &str = "--voiceprint-host";

const SAMPLE_RATE: u32 = 16_000;
const THREADS: i32 = 2;

/// 录音里的一段，单位毫秒。
pub type Range = (u64, u64);
/// 一段音频的声纹；太短或无效时为 None。
pub type Embedding = Option<Vec<f32>>;

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Request {
    /// 16k 单声道 PCM16 LE，base64。
    Pcm { data: String },
    /// 从录音文件里取若干段，按 `ranges` 的顺序返回。
    File { path: String, ranges: Vec<Range> },
}

#[derive(Serialize, Deserialize, Default)]
struct Reply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default)]
    embeddings: Vec<Embedding>,
}

/// 提取声纹的能力。生产走子进程（`HostClient`），测试直接在进程内跑（`Engine`）。
pub trait Embedder {
    fn embed_pcm(&mut self, pcm: &[i16]) -> Result<Embedding, VoiceprintError>;
    fn embed_file(
        &mut self,
        path: &Path,
        ranges: &[Range],
    ) -> Result<Vec<Embedding>, VoiceprintError>;
}

fn engine_error(detail: impl std::fmt::Display) -> VoiceprintError {
    VoiceprintError::new("voiceprint_engine_failed", detail)
}

fn audio_error(detail: impl std::fmt::Display) -> VoiceprintError {
    VoiceprintError::new("voiceprint_audio_unavailable", detail)
}

// ---------- 子进程侧 ----------

pub struct Engine {
    extractor: SpeakerEmbeddingExtractor,
}

impl Engine {
    pub fn load(model: &Path) -> Result<Self, VoiceprintError> {
        let config = SpeakerEmbeddingExtractorConfig {
            model: Some(model.to_string_lossy().into_owned()),
            num_threads: THREADS,
            ..Default::default()
        };
        SpeakerEmbeddingExtractor::create(&config)
            .map(|extractor| Self { extractor })
            .ok_or_else(|| engine_error("create speaker embedding extractor failed"))
    }

    fn embed(&self, samples: &[f32]) -> Embedding {
        let stream = self.extractor.create_stream()?;
        stream.accept_waveform(SAMPLE_RATE as i32, samples);
        stream.input_finished();
        if !self.extractor.is_ready(&stream) {
            return None;
        }
        self.extractor.compute(&stream)
    }
}

impl Embedder for Engine {
    fn embed_pcm(&mut self, pcm: &[i16]) -> Result<Embedding, VoiceprintError> {
        let samples: Vec<f32> = pcm.iter().map(|s| f32::from(*s) / 32768.0).collect();
        Ok(self.embed(&samples))
    }

    fn embed_file(
        &mut self,
        path: &Path,
        ranges: &[Range],
    ) -> Result<Vec<Embedding>, VoiceprintError> {
        let mut out: Vec<Embedding> = vec![None; ranges.len()];
        read_ranges(path, ranges, &mut |index, samples| {
            out[index] = self.embed(samples);
        })?;
        Ok(out)
    }
}

/// 顺序解码录音，凑齐一段交出一段，不把整场会议放进内存。
fn read_ranges(
    path: &Path,
    ranges: &[Range],
    on_range: &mut dyn FnMut(usize, &[f32]),
) -> Result<(), VoiceprintError> {
    let to_sample = |ms: u64| ms * u64::from(SAMPLE_RATE) / 1000;
    let mut waiting: Vec<(usize, u64, u64)> = ranges
        .iter()
        .enumerate()
        .map(|(i, (start, end))| (i, to_sample(*start), to_sample(*end)))
        .filter(|(_, start, end)| end > start)
        .collect();
    waiting.sort_by_key(|r| std::cmp::Reverse(r.1));
    let mut open: Vec<(usize, u64, u64, Vec<f32>)> = Vec::new();

    let file = File::open(path).map_err(audio_error)?;
    let mut decoder = vorbis_rs::VorbisDecoder::new(BufReader::new(file)).map_err(audio_error)?;
    let rate = decoder.sampling_frequency().get();
    let mut resampler = (rate != SAMPLE_RATE).then(|| StreamResampler::new(rate));
    let mut position = 0u64;
    while !(waiting.is_empty() && open.is_empty()) {
        // 异常退出的录音没有正常结尾，读到坏页就当读完，前面的照用。
        let Ok(Some(block)) = decoder.decode_audio_block() else {
            break;
        };
        let channels = block.samples();
        let Some(first) = channels.first() else {
            continue;
        };
        let mut mono: Vec<f32> = (0..first.len())
            .map(|i| channels.iter().map(|c| c[i]).sum::<f32>() / channels.len() as f32)
            .collect();
        if let Some(resampler) = &mut resampler {
            let mut resampled = Vec::new();
            resampler.process(&mono, &mut resampled);
            mono = resampled;
        }
        let block_end = position + mono.len() as u64;
        while let Some((index, start, end)) = waiting.pop_if(|r| r.1 < block_end) {
            open.push((
                index,
                start,
                end,
                Vec::with_capacity((end - start) as usize),
            ));
        }
        open.retain_mut(|(index, start, end, samples)| {
            let from = (*start).max(position) - position;
            let to = (*end).min(block_end) - position;
            samples.extend_from_slice(&mono[from as usize..to as usize]);
            let done = *end <= block_end;
            if done {
                on_range(*index, samples);
            }
            !done
        });
        position = block_end;
    }
    // 录音比字幕短：已读到的部分仍然可用。
    for (index, _, _, samples) in open {
        on_range(index, &samples);
    }
    Ok(())
}

/// 子进程入口。返回值是进程退出码。
pub fn run(model: Option<String>) -> i32 {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    let Some(mut engine) = model.and_then(|m| match Engine::load(Path::new(&m)) {
        Ok(e) => Some(e),
        Err(e) => {
            let _ = write_line(
                &mut stdout,
                &Reply {
                    error: Some(e.to_string()),
                    ..Reply::default()
                },
            );
            None
        }
    }) else {
        return 1;
    };
    match serve(&mut engine, stdin.lock(), &mut stdout) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("voiceprint host: {e}");
            1
        }
    }
}

fn serve(
    engine: &mut dyn Embedder,
    input: impl BufRead,
    output: &mut impl Write,
) -> io::Result<()> {
    write_line(output, &Reply::default())?;
    for line in input.lines() {
        let reply = match serde_json::from_str(&line?) {
            Ok(request) => handle(engine, request),
            Err(e) => Err(engine_error(e)),
        };
        write_line(
            output,
            &reply.unwrap_or_else(|e| Reply {
                error: Some(e.to_string()),
                ..Reply::default()
            }),
        )?;
    }
    Ok(())
}

fn handle(engine: &mut dyn Embedder, request: Request) -> Result<Reply, VoiceprintError> {
    let embeddings = match request {
        Request::Pcm { data } => {
            let bytes = BASE64.decode(data).map_err(engine_error)?;
            let pcm: Vec<i16> = bytes
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]))
                .collect();
            vec![engine.embed_pcm(&pcm)?]
        }
        Request::File { path, ranges } => engine.embed_file(Path::new(&path), &ranges)?,
    };
    Ok(Reply {
        error: None,
        embeddings,
    })
}

fn write_line(output: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *output, value)?;
    output.write_all(b"\n")?;
    output.flush()
}

// ---------- 主进程侧 ----------

/// 一个推理子进程。drop 即结束进程、归还内存。
pub struct HostClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl HostClient {
    /// 拉起子进程并等模型加载完（约 0.2 秒）。阻塞，不要在 UI / 音频线程里调。
    pub fn spawn(model: &Path) -> Result<Self, VoiceprintError> {
        let exe = std::env::current_exe().map_err(engine_error)?;
        let mut cmd = std::process::Command::new(exe);
        cmd.arg(HOST_ARG)
            .arg(model)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(engine_error)?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        let mut client = Self {
            child,
            stdin,
            stdout,
        };
        client.read_reply()?;
        log::info!("[voiceprint] host ready pid={}", client.child.id());
        Ok(client)
    }

    fn read_reply(&mut self) -> Result<Vec<Embedding>, VoiceprintError> {
        let mut line = String::new();
        if self.stdout.read_line(&mut line).map_err(engine_error)? == 0 {
            return Err(engine_error("host exited"));
        }
        let reply: Reply = serde_json::from_str(&line).map_err(engine_error)?;
        match reply.error {
            Some(e) => Err(engine_error(e)),
            None => Ok(reply.embeddings),
        }
    }

    fn call(&mut self, request: &Request) -> Result<Vec<Embedding>, VoiceprintError> {
        write_line(&mut self.stdin, request).map_err(engine_error)?;
        self.read_reply()
    }
}

impl Embedder for HostClient {
    fn embed_pcm(&mut self, pcm: &[i16]) -> Result<Embedding, VoiceprintError> {
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        let request = Request::Pcm {
            data: BASE64.encode(bytes),
        };
        Ok(self.call(&request)?.into_iter().next().flatten())
    }

    fn embed_file(
        &mut self,
        path: &Path,
        ranges: &[Range],
    ) -> Result<Vec<Embedding>, VoiceprintError> {
        self.call(&Request::File {
            path: path.to_string_lossy().into_owned(),
            ranges: ranges.to_vec(),
        })
    }
}

impl Drop for HostClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 假引擎：声纹就是 [采样数, 第一个采样]，用来核对取到的是哪一段。
    struct FakeEngine;

    impl Embedder for FakeEngine {
        fn embed_pcm(&mut self, pcm: &[i16]) -> Result<Embedding, VoiceprintError> {
            Ok((!pcm.is_empty()).then(|| vec![pcm.len() as f32, f32::from(pcm[0])]))
        }
        fn embed_file(
            &mut self,
            _path: &Path,
            _ranges: &[Range],
        ) -> Result<Vec<Embedding>, VoiceprintError> {
            Err(audio_error("missing"))
        }
    }

    fn request_line(request: &Request) -> String {
        let mut line = Vec::new();
        write_line(&mut line, request).unwrap();
        String::from_utf8(line).unwrap()
    }

    // 一问一答不能错位：出错的请求也必须占一行回复，后面的请求才对得上。
    #[test]
    fn serves_one_reply_per_request_even_on_errors() {
        let pcm: Vec<u8> = [7i16, 8, 9].iter().flat_map(|s| s.to_le_bytes()).collect();
        let input = [
            request_line(&Request::File {
                path: "x.ogg".into(),
                ranges: vec![(0, 1)],
            }),
            "not json\n".to_string(),
            request_line(&Request::Pcm {
                data: BASE64.encode(pcm),
            }),
        ]
        .concat();
        let mut output = Vec::new();
        serve(&mut FakeEngine, input.as_bytes(), &mut output).unwrap();

        let replies: Vec<Reply> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(replies.len(), 4, "ready line + one per request");
        assert!(replies[0].error.is_none());
        assert!(replies[1].error.is_some());
        assert!(replies[2].error.is_some());
        assert_eq!(replies[3].embeddings, vec![Some(vec![3.0, 7.0])]);
    }

    fn write_ramp(path: &Path, seconds: usize) {
        use std::num::{NonZeroU8, NonZeroU32};
        let mut encoder = vorbis_rs::VorbisEncoderBuilder::new(
            NonZeroU32::new(SAMPLE_RATE).unwrap(),
            NonZeroU8::new(1).unwrap(),
            File::create(path).unwrap(),
        )
        .unwrap()
        .build()
        .unwrap();
        // 第 n 秒的幅度是 n/10，据此判断取出来的是第几秒。
        for second in 0..seconds {
            let block: Vec<f32> = (0..SAMPLE_RATE)
                .map(|i| (i as f32 * 0.3).sin() * second as f32 / 10.0)
                .collect();
            encoder.encode_audio_block([block]).unwrap();
        }
        encoder.finish().unwrap();
    }

    // 乱序、重叠、超出文件末尾的区间都要取到对应位置的声音。
    #[test]
    fn reads_requested_ranges_from_a_recording() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ogg");
        write_ramp(&path, 5);

        let mut got: Vec<Option<(usize, f32)>> = vec![None; 4];
        let ranges = [(3000, 4000), (1000, 2000), (1200, 1400), (4500, 9000)];
        read_ranges(&path, &ranges, &mut |i, s| {
            let peak = s.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            got[i] = Some((s.len(), peak));
        })
        .unwrap();

        let expect = [(16_000, 0.3), (16_000, 0.1), (3_200, 0.1), (8_000, 0.4)];
        for (g, (len, peak)) in got.into_iter().zip(expect) {
            let (got_len, got_peak) = g.unwrap();
            assert_eq!(got_len, len);
            assert!((got_peak - peak).abs() < 0.05, "{got_peak} vs {peak}");
        }
    }

    #[test]
    fn missing_recording_is_reported() {
        let err = read_ranges(Path::new("/nonexistent.ogg"), &[(0, 1000)], &mut |_, _| {});
        assert_eq!(err.unwrap_err().code, "voiceprint_audio_unavailable");
    }
}
