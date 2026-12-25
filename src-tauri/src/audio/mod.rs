// 麦克风电平监控 + 录音 PCM 采集
//
// 职责范围：
// 1. 采集麦克风 peak 电平，~20Hz emit 到前端供 overlay 波形 + 设置页电平表消费。
// 2. 录音会话（task #13 的第一步）：同一个 stream callback 内，在激活 session
//    时把 PCM 归一化为 f32 [-1, 1] 累积到 Zeroizing<Vec<f32>>；
//    听写会话结束时编码为 OGG Vorbis 落到
//    app_data_dir/recordings/<yyyy-MM-dd>/<id>.ogg（按本地日期分子目录，方便
//    用户翻历史录音）。
//    STT 和文本注入尚未接入；stop 返回 { audio_path, duration_ms, sample_rate,
//    channels } 供前端写 history 记录。
//    历史落盘的 .wav 文件继续支持读取 / 导出 / 重转写——只是不再新写。
//
// 线程模型：cpal::Stream 是 !Send，生命周期必须和 audio callback 在同一线程。
// 因此我们把整个"打开设备 + build_input_stream + play + tick emit"都塞进一个
// 专用 std::thread。主线程通过 mpsc::Sender 发 stop 信号，专用线程收到后 drop
// stream 退出。peak 用 AtomicU32（f32 的 bits）在 audio callback 与 emit tick
// 之间共享 — audio callback 不能 block，atomics 是唯一合理的同步手段。
//
// 录音 session 与 stream 解耦：session 只是"callback 是否 push PCM 的开关"。
// start_recording 前必须保证 stream 正在跑（即 ref_count > 0，由前端 startMic
// 保证）；stop_recording 把 session 取走后 stream 可以继续跑或停，OGG 编码由
// take 出来的 samples 独立完成。
//
// 关于 callback 内持锁：push 样本用 try_lock，失败就丢一帧（几 ms 音频）——
// 正常情况下只有 stop_recording 会在 callback 之外 lock 一次，竞争极低；丢的
// 这一帧对 STT 识别率影响忽略不计，远比阻塞 audio callback 可接受。
//
// 引用计数：start/stop 可能同时被多处调用（录音流程 + 设置页实时电平）。用
// ref_count 保证：只要还有一处需要电平，stream 就保持运行；切换设备时强制
// restart（保持 ref_count）。

use std::{
    fs::File,
    io::BufWriter,
    num::{NonZeroU8, NonZeroU32},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Runtime, ipc::Response};
use vorbis_rs::{VorbisBitrateManagementStrategy, VorbisEncoderBuilder};
use zeroize::Zeroizing;

use crate::db;
use crate::meetings::StreamResampler;

// cpal 0.17 把 DeviceTrait::name() 标记为 deprecated，推荐改用 description().name()。
// 默认实现等价（self.description().map(|d| d.name().to_string())），所以替换后
// 设备匹配 key（settings.inputDevice 持久化值）保持不变。
fn device_label<D: DeviceTrait>(d: &D) -> Option<String> {
    d.description().ok().map(|desc| desc.name().to_string())
}

const AUDIO_LEVEL_EVENT: &str = "openspeech://audio-level";
// cpal 运行时发出致命错误（设备拔出 / 被独占 / OS 抢占）时广播到前端：
// 录音 store 监听后会 cancel 当前会话 + stopMic，避免 ref_count 残留。
const AUDIO_STREAM_ERROR_EVENT: &str = "openspeech://audio-stream-error";
// audio::start 起步阶段就失败（device 拿不到 / config 不支持 / build_input_stream / play
// / ready 超时）—— 调用者已经能从 Result 拿到 raw string，但前端用户感知不到原因，
// 这里再 emit 一份**结构化**的失败原因，让 UI 弹「麦克风占用 / 缺权限 / 设备拔出」之类
// 的明确 toast，引导用户查右上角控制中心。
const MIC_START_FAILED_EVENT: &str = "openspeech://mic-start-failed";
// 静音兜底：start 成功 + ref_count>0 但 N 秒内从未检测到任何 voice activity → 给 overlay
// 加一条「似乎没拾到声音」hint。不掐流程——可能用户故意静默 / 设备真没声音，由用户决定。
const MIC_SILENCE_EVENT: &str = "openspeech://mic-silence";
// 静音兜底触发阈值：3.0s 内从未检测到 voice activity 就 emit 一次。
// 取 3s 而非更短：避免 PTT 刚按下、cpal HAL 冷启动 +ASR 第一个 chunk 之间空窗误报。
const MIC_SILENCE_THRESHOLD_MS: u64 = 3000;

/// 结构化的「麦克风启动失败」原因，给前端按 reason 选择 i18n 文案 + 引导动作。
#[derive(Clone, Serialize)]
struct MicStartFailedPayload {
    /// "no-input-device" | "permission-denied" | "device-busy" | "device-config-unsupported"
    /// | "device-removed" | "device-unavailable" | "starting-slow" | "generic"
    reason: &'static str,
    /// 原始 error 字符串（含 cpal 内部分类 / HAL 错误码），给开发者排查 / 日志用，
    /// 不直接展示给终端用户。
    detail: String,
}

/// 把 audio::start 失败的 raw error 字符串映射到一个稳定的 reason 枚举值。
/// 主要看 cpal::BuildStreamError / StreamError 的 Display 输出 + macOS CoreAudio HAL
/// 错误描述里的关键词，无关键词命中归 generic。
fn classify_mic_start_error(raw: &str) -> &'static str {
    let s = raw.to_ascii_lowercase();
    if s.contains("no input device") {
        return "no-input-device";
    }
    if s.contains("permission") || s.contains("denied") || s.contains("not authorized") {
        return "permission-denied";
    }
    // macOS HAL 上「设备被独占」「busy」「in use」「exclusive」都归一类。
    if s.contains("busy") || s.contains("in use") || s.contains("exclusive") {
        return "device-busy";
    }
    // CPAL/CoreAudio 会把多种底层错误压成 DeviceNotAvailable，不能据此断言设备真的拔出。
    // 明确的断开文案才分类为 removed；其余不可用情况给中性提示（可能独占、驱动故障等）。
    if s.contains("device removed") || s.contains("device disconnected") {
        return "device-removed";
    }
    if s.contains("devicenotavailable")
        || s.contains("device not available")
        || s.contains("device is no longer available")
        || s.contains("device associated with the stream is no longer available")
    {
        return "device-unavailable";
    }
    if s.contains("stream config") || s.contains("unsupported") {
        return "device-config-unsupported";
    }
    // 等 ready 超时：多为 CoreAudio 冷启动（睡眠唤醒 / 长时间闲置后首次开麦）慢，
    // 不能断言被其他应用独占或缺权限，提示用户直接重试即可。
    if s.contains("not ready within") {
        return "starting-slow";
    }
    "generic"
}

#[cfg(test)]
mod mic_error_tests {
    use super::classify_mic_start_error;

    #[test]
    fn classifies_cpal_device_errors_before_config_context() {
        let error = format!(
            "default_input_config: {}",
            cpal::DefaultStreamConfigError::DeviceNotAvailable
        );
        assert_eq!(classify_mic_start_error(&error), "device-unavailable");
        assert_eq!(
            classify_mic_start_error(&cpal::PlayStreamError::DeviceNotAvailable.to_string()),
            "device-unavailable"
        );
    }

    #[test]
    fn does_not_infer_exclusive_use_from_a_timeout() {
        assert_eq!(
            classify_mic_start_error("audio stream not ready within 3000ms"),
            "starting-slow"
        );
        assert_eq!(
            classify_mic_start_error("Device or resource busy"),
            "device-busy"
        );
        assert_eq!(
            classify_mic_start_error("device already in use"),
            "device-busy"
        );
        assert_eq!(
            classify_mic_start_error("Permission denied"),
            "permission-denied"
        );
        assert_eq!(
            classify_mic_start_error("input device disconnected"),
            "device-removed"
        );
    }
}
const TICK_MS: u64 = 50; // 20Hz emit — 配合前端 28 根柱子，整个波形窗口 ≈ 1.4s
const PEAK_GAIN: f32 = 2.8; // 普通对话音量（-25 dBFS 左右）就推到波形 60%+
// 噪声门：低于该幅值的窗口直接送 0，避免空调 / 键盘底噪把波形顶起来。
// 0.015 ≈ -36 dBFS，安静室内底噪刚好被压住，正常说话（哪怕轻声）能干净越过。
const NOISE_GATE: f32 = 0.015;

// 波形显示带通滤波：300Hz HP + 3400Hz LP（电话语音频段），用于压住车噪 / 风噪 /
// 键盘脆响，让用户在嘈杂环境里仍能从波形看出自己说话的节奏。仅作用于电平显示，
// 录音文件 + 喂给 STT 的 PCM 都走原始全频段，不影响识别质量。
const VOICE_HP_HZ: f32 = 300.0;
const VOICE_LP_HZ: f32 = 3400.0;
const VOICE_FILTER_Q: f32 = 0.707;

// 波形显示 VAD（webrtc-vad / fvad）：在带通滤波之上再加"是不是有人说话"判断，
// 关掉电视 / 音乐 / 远处 babble 这类与人声同频段、滤波器无能为力的伪人声。
// 仅影响 peak emit；录音 + STT 不经过这一层。
const VAD_SAMPLE_RATE: u32 = 16_000;
// 30ms 帧 @16k = 480 sample；webrtc-vad 接受 10/20/30ms，30ms 在准确率与延迟间最稳。
const VAD_FRAME_SAMPLES: usize = (VAD_SAMPLE_RATE as usize) * 30 / 1000;
// 检测到 voice 后保留多久不归零——避免"词与词之间的几十 ms 静默"把波形跌到 0。
const VAD_VOICE_HANG_MS: u64 = 200;
// 落盘前的首尾静音裁剪 padding。
// 尾部 2s：句尾衰减 / 闭口辅音的 RMS 常掉到能量门以下被误判为静音，
// 加上用户在结束按键前可能还在收尾——宁可多留也不能吞字。
const TRIM_HEAD_PAD_MS: u32 = 300;
const TRIM_TAIL_PAD_MS: u32 = 2000;
// 整段最大 30ms 帧 RMS 低于该阈值才视作"纯静默"。≈ -50 dBFS，只挡误触 / 麦克风未插好；
// 真实人声哪怕轻声也在 -25 dBFS 以上，门压得很低保证短句不被假阴性误杀。
const EMPTY_MAX_RMS: f32 = 0.003;
// 计算 voice 边界用的能量门：≈ -40 dBFS，过滤 webrtc-vad 在低能噪声上的假阳，
// 让 first/last_voice 不被环境底噪拉宽，导致 trim padding 失效。
const VAD_FRAME_MIN_RMS: f32 = 0.01;
// 累计 voiced 帧时长低于该阈值时整段当 Empty 丢弃，用于过滤叹气 / 喷麦 / 键盘音
// 这类瞬时噪声，避免 ASR 在噪声上幻觉文字（如把短促叹气识成"硬塞"）。
// 阈值原为 300ms，但线上日志显示单个短词（尤其英文单词、语速快的中文双字词）
// 真实 voiced 帧时长经常也只有 150~270ms，跟噪声区间重叠，导致"说一个词"这种
// 高频场景被整体误杀成 Empty、连 ASR 都没调用。压到 120ms：仍能挡住 0ms 附近的
// 纯误触 / 静默，但不再误杀正常短词。
const MIN_VOICED_MS: u32 = 120;
// OGG Vorbis 输出：采样率 / 声道跟随采集配置，不做 resample / 下混——这两步
// 留给 STT 集成阶段（大多数 STT 服务上传前自己会做）。
// 质量取 0.4（≈ 96 kbps mono），人声完全够用且文件 ~1/10 WAV 大小。
const OGG_VORBIS_QUALITY: f32 = 0.4;
// 每次喂给 Vorbis 编码器的 frame 数（per-channel 样本）。libvorbis 文档建议
// "1024 是合理的选择"——块过小 setup 开销大，过大占内存（>2^18 时显著退化）。
const OGG_ENCODE_BLOCK_FRAMES: usize = 1024;

// 录音会话：归一化为 f32 [-1, 1] 的交错样本（多声道时 LRLRLR... 排列）。
// Zeroizing<Vec<f32>> 保证 drop 时自动清零内存，符合 docs/voice-input-flow.md
// 的"内存音频必须 zeroize"条款。
struct RecordingSession {
    id: String,
    /// 本地日期 yyyy-MM-dd，由前端 start 时传入；落盘路径形如
    /// `recordings/<date>/<id>.ogg`，方便用户按日期翻文件夹。
    date: String,
    started_at: Instant,
    sample_rate: u32,
    channels: u16,
    samples: Zeroizing<Vec<f32>>,
}

fn recording_slot() -> &'static Mutex<Option<RecordingSession>> {
    static SLOT: OnceLock<Mutex<Option<RecordingSession>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// 当前 stream 的 (sample_rate, channels)——audio 线程打开 stream 后写入，
/// stream 关闭前清空。start_recording 读它来决定 session 的 OGG 参数。
fn stream_info() -> &'static Mutex<Option<(u32, u16)>> {
    static INFO: OnceLock<Mutex<Option<(u32, u16)>>> = OnceLock::new();
    INFO.get_or_init(|| Mutex::new(None))
}

/// 对外暴露的只读 snapshot：stt 模块启动 realtime ASR 时需要把 sample_rate /
/// channels 塞进 send_start 的 config，避免前端再多一次 invoke 往返。未开流
/// 时返回 None——调用方据此拒绝请求。
pub fn current_stream_info() -> Option<(u32, u16)> {
    stream_info().lock().ok().and_then(|g| *g)
}

// ── dictation 采集 ─────────────────────────────────────────────────────────
// 所有权完全归 `dictation` 会话状态机：open / save / discard 成对，均由 Rust 调用，
// 前端不再参与引用计数。`Some(id)` = 该会话持有听写采集那唯一的 +1 cpal ref。
// 锁跨 start()/stop() 是有意的：open 未完成时到来的 discard 会等 open 结束再释放，
// 不会漏放 ref。
fn dictation_capture() -> &'static Mutex<Option<String>> {
    static CAP: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    CAP.get_or_init(|| Mutex::new(None))
}

// 生成与前端 `src/lib/ids.ts::newId` 完全同格式的本地时间 id:
// `YYYYMMDDHHMMSSmmm-xxxx`(17 位本地时间到毫秒 + 4 位 base36 随机)。字典序==时间序，
// 同时用作听写会话 id、录音文件名与历史记录 id。
pub(crate) fn new_recording_id() -> String {
    let now = chrono::Local::now();
    format!("{}-{}", now.format("%Y%m%d%H%M%S%3f"), rand_base36_4())
}

// 从录音 id 取本地日期 `YYYY-MM-DD`，决定落盘子目录 recordings/<date>/。
fn date_from_recording_id(id: &str) -> Option<String> {
    let d = id.get(0..8)?;
    if !d.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(format!("{}-{}-{}", &d[0..4], &d[4..6], &d[6..8]))
}

// 4 位 base36 随机后缀(charset [0-9a-z]),熵取自 uuid v4——对齐前端随机段。
fn rand_base36_4() -> String {
    let bytes = *uuid::Uuid::new_v4().as_bytes();
    let mut n = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) % 36u32.pow(4);
    let mut out = [b'0'; 4];
    for slot in out.iter_mut().rev() {
        let d = (n % 36) as u8;
        *slot = if d < 10 { b'0' + d } else { b'a' + (d - 10) };
        n /= 36;
    }
    // out 恒为 ASCII [0-9a-z],from_utf8 不会失败。
    String::from_utf8(out.to_vec()).unwrap_or_else(|_| "0000".to_string())
}

// 与 tray::read_input_device_from_store 同源:从 settings.json 读用户选的输入设备名，
// 空/缺失 ⇒ None(= 系统默认设备)。
fn read_input_device_for_dictation<R: Runtime>(app: &AppHandle<R>) -> Option<String> {
    use tauri_plugin_store::StoreExt;
    let s = app.store("settings.json").ok()?;
    let root = s.get("root")?;
    let dev = root
        .get("general")?
        .get("inputDevice")?
        .as_str()?
        .to_string();
    (!dev.is_empty()).then_some(dev)
}

/// 为听写会话打开采集：取一次 cpal ref 并开始累积样本。阻塞（cpal 冷启动可达 ~100ms），
/// 调用方放后台线程。
pub(crate) fn open_dictation_capture<R: Runtime>(
    app: &AppHandle<R>,
    session_id: &str,
) -> Result<(), String> {
    let date = date_from_recording_id(session_id)
        .ok_or_else(|| format!("invalid recording id: {session_id}"))?;
    let mut cap = dictation_capture()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(prev) = cap.take() {
        // 状态机保证同一时刻只有一个会话；这里只是防御残留，放掉旧 ref 再开新的。
        log::warn!("[audio] dictation capture {prev} still open → release before {session_id}");
        let _ = recording_slot().lock().map(|mut slot| slot.take());
        stop();
    }
    // 先于开流启用：第一批 PCM 就进缓冲，等 stt_start 装好会话再补发。
    crate::stt::preroll_arm();
    let device = read_input_device_for_dictation(app);
    if let Err(e) = start(app.clone(), device) {
        // +1 ref 失败直接返回，无 ref 泄漏
        crate::stt::preroll_disarm();
        return Err(e);
    }
    if let Err(e) = recording_start(session_id.to_string(), date) {
        stop(); // 回滚刚取的 +1 ref
        crate::stt::preroll_disarm();
        return Err(e);
    }
    *cap = Some(session_id.to_string());
    log::info!("[audio] dictation capture opened (id={session_id})");
    Ok(())
}

/// 听写采集此刻是否仍属于该会话。用 try_lock：调用方持有 stt 的 slot 锁，而收尾路径持
/// 采集锁再去拿 slot，阻塞等会互锁；拿不到说明采集正在开 / 关，按「不属于」处理。
pub(crate) fn owns_dictation_capture(session_id: &str) -> bool {
    dictation_capture()
        .try_lock()
        .is_ok_and(|cap| cap.as_deref() == Some(session_id))
}

/// 结束听写采集并落盘。会话不持有采集（已被释放 / 从未打开成功）时返回 None。
/// 先 stop() 再取样本：stop 会 join 采集线程，保证最后一批 PCM 已写入 session。
pub(crate) fn save_dictation_capture<R: Runtime>(
    app: &AppHandle<R>,
    session_id: &str,
) -> Option<Result<RecordingResult, String>> {
    {
        let mut cap = dictation_capture()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cap.as_deref() != Some(session_id) {
            return None;
        }
        *cap = None;
        stop();
        crate::stt::finish_utterance(session_id);
        crate::stt::preroll_disarm();
    }
    Some(recording_stop_impl(app))
}

/// 结束听写采集并丢弃样本（Zeroizing 清零）。会话不持有采集时返回 false。
pub(crate) fn discard_dictation_capture(session_id: &str) -> bool {
    let mut cap = dictation_capture()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if cap.as_deref() != Some(session_id) {
        return false;
    }
    *cap = None;
    let _ = recording_slot().lock().map(|mut slot| slot.take());
    stop();
    crate::stt::preroll_disarm();
    log::info!("[audio] dictation capture discarded (id={session_id})");
    true
}

/// callback 内调用：若当前有激活 session 则追加归一化 f32 样本；try_lock
/// 失败就丢这一帧（对 STT 质量影响可忽略，远比阻塞 audio callback 可接受）。
fn push_samples(data: &[f32]) {
    let Ok(mut guard) = recording_slot().try_lock() else {
        return;
    };
    if let Some(s) = guard.as_mut() {
        s.samples.extend_from_slice(data);
    }
}

// 预处理、下混和 VAD 都以完整的交错帧为单位。内置麦克风可能报告 3 声道，
// 直接按 1024 个样本切块会拆开帧，让后续块把不同时间点的采样混在一起。
fn input_chunk_samples(channels: u16) -> usize {
    const TARGET_SAMPLES: usize = 1024;
    let channels = usize::from(channels.max(1));
    (TARGET_SAMPLES / channels).max(1) * channels
}

#[cfg(test)]
#[test]
fn keeps_three_channel_frames_aligned_during_preprocessing() {
    let channels = 3;
    let mut chunked: Vec<f32> = (0..900).flat_map(|_| [0.1, 0.2, -0.3]).collect();
    let mut unchunked = chunked.clone();
    Preprocessor::new(48_000.0, channels).process_in_place(&mut unchunked);

    let mut preprocessor = Preprocessor::new(48_000.0, channels);
    for chunk in chunked.chunks_mut(input_chunk_samples(channels)) {
        assert_eq!(chunk.len() % usize::from(channels), 0);
        preprocessor.process_in_place(chunk);
    }

    assert_eq!(chunked, unchunked);
}

/// callback 内调用：mono 下混 → 重采样到 16kHz → PCM16 LE bytes，丢给
/// `stt::try_send_audio_pcm16`。stt 内部走 mpsc 进 worker 线程，跟 audio
/// callback 解耦（SDK 的 `RealtimeSession` 自身不 Sync，不能跨线程共享）。
///
/// 多声道按算术平均下混。`resampler` 必须跟着输入流走、跨 chunk 复用：以前每个 chunk
/// 单独插值并向下取整，48k 立体声每块丢 0.67 个采样，会议录音因此固定短 0.4%
/// （33 分钟差 8 秒），时间轴越录越偏。无激活 session 时 `try_send_audio_pcm16`
/// 内部 try_lock 短路返回，零开销。
fn push_to_stt_pcm16(data: &[f32], channels: u16, resampler: &mut StreamResampler) {
    let ch = channels.max(1) as usize;
    let frames = data.len() / ch;
    if frames == 0 {
        return;
    }

    // 1) mono downmix
    let mono: Vec<f32> = if ch == 1 {
        data[..frames].to_vec()
    } else {
        data.chunks_exact(ch)
            .map(|frame| frame.iter().sum::<f32>() / ch as f32)
            .collect()
    };

    // 2) 重采样到 16k
    let mut resampled = Vec::with_capacity(frames + 1);
    resampler.process(&mono, &mut resampled);
    if resampled.is_empty() {
        return;
    }

    // 3) f32 → i16 LE bytes
    let mut bytes = Vec::with_capacity(resampled.len() * 2);
    for s in resampled {
        let v = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    // fanout：dictation 主路径 + 会议路径同时消费 PCM。两边都用 try_lock 短路，
    // 没有激活会话时是几乎零开销的指针检查；会议未启动时根本不会克隆。
    if crate::meetings::has_active() {
        crate::meetings::try_send_audio_pcm16(bytes.clone());
    }
    crate::stt::try_send_audio_pcm16(bytes);
}

// RBJ Cookbook biquad，Direct Form II Transposed。系数构造时已除 a0，process 内
// 仅 5 mul + 4 add，每 callback 几百样本对 audio 线程毫无压力。
#[derive(Clone, Copy)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn highpass(sample_rate: f32, fc: f32, q: f32) -> Self {
        let omega = 2.0 * std::f32::consts::PI * fc / sample_rate;
        let (sin_o, cos_o) = (omega.sin(), omega.cos());
        let alpha = sin_o / (2.0 * q);
        let a0 = 1.0 + alpha;
        let one_plus_cos = 1.0 + cos_o;
        Self {
            b0: one_plus_cos * 0.5 / a0,
            b1: -one_plus_cos / a0,
            b2: one_plus_cos * 0.5 / a0,
            a1: -2.0 * cos_o / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn lowpass(sample_rate: f32, fc: f32, q: f32) -> Self {
        let omega = 2.0 * std::f32::consts::PI * fc / sample_rate;
        let (sin_o, cos_o) = (omega.sin(), omega.cos());
        let alpha = sin_o / (2.0 * q);
        let a0 = 1.0 + alpha;
        let one_minus_cos = 1.0 - cos_o;
        Self {
            b0: one_minus_cos * 0.5 / a0,
            b1: one_minus_cos / a0,
            b2: one_minus_cos * 0.5 / a0,
            a1: -2.0 * cos_o / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

// 一阶 IIR DC blocker：y[n] = x[n] - x[n-1] + R*y[n-1]。R=0.995 在 48k 下截止 ≈38Hz、
// 收敛 ≈7ms。专治麦克风/驱动级 DC 偏移（实测车载场景 -0.65 这种致命值），让后续
// HPF 不被直流冲击产生几十毫秒拖尾，limiter 也不会被偏移伪峰误触发。
#[derive(Clone, Copy)]
struct DcBlocker {
    x_prev: f32,
    y_prev: f32,
}

impl DcBlocker {
    fn new() -> Self {
        Self {
            x_prev: 0.0,
            y_prev: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let y = x - self.x_prev + 0.995 * self.y_prev;
        self.x_prev = x;
        self.y_prev = y;
        y
    }
}

// 阈值外软压，阈值内透明（不动良性信号水平）。
#[inline]
fn soft_clip(x: f32) -> f32 {
    const T: f32 = 0.97;
    if x > T {
        T + (1.0 - T) * ((x - T) / (1.0 - T)).tanh()
    } else if x < -T {
        -T - (1.0 - T) * ((-x - T) / (1.0 - T)).tanh()
    } else {
        x
    }
}

const PREPROC_HPF_HZ: f32 = 80.0;
const PREPROC_HPF_Q: f32 = 0.707;

// 录音/STT 通路的物理损伤修复链：DC blocker → 80Hz HPF → 软限幅。
// 服务端 Qwen3-ASR-Flash 自带车噪鲁棒性训练，**禁止**在此叠加任何神经降噪
// （RNNoise / DeepFilterNet 等）——前置降噪改变频谱分布会反伤识别率。
struct Preprocessor {
    chans: Vec<(DcBlocker, Biquad)>,
}

impl Preprocessor {
    fn new(sample_rate: f32, channels: u16) -> Self {
        let n = channels.max(1) as usize;
        let fc = PREPROC_HPF_HZ.min(sample_rate * 0.125);
        let mut chans = Vec::with_capacity(n);
        for _ in 0..n {
            chans.push((
                DcBlocker::new(),
                Biquad::highpass(sample_rate, fc, PREPROC_HPF_Q),
            ));
        }
        Self { chans }
    }

    fn process_in_place(&mut self, data: &mut [f32]) {
        let n = self.chans.len();
        if n == 0 || data.is_empty() {
            return;
        }
        for (i, s) in data.iter_mut().enumerate() {
            let (dc, hpf) = &mut self.chans[i % n];
            *s = soft_clip(hpf.process(dc.process(*s)));
        }
    }
}

#[derive(Clone, Copy)]
struct VoiceBandFilter {
    hp: Biquad,
    lp: Biquad,
}

impl VoiceBandFilter {
    fn new(sample_rate: f32) -> Self {
        // Nyquist 限制：超过 sr/2 的截止会让系数发散；极端 8kHz 设备时把 LP 压到 sr*0.45
        let lp_fc = VOICE_LP_HZ.min(sample_rate * 0.45);
        let hp_fc = VOICE_HP_HZ.min(lp_fc * 0.5);
        Self {
            hp: Biquad::highpass(sample_rate, hp_fc, VOICE_FILTER_Q),
            lp: Biquad::lowpass(sample_rate, lp_fc, VOICE_FILTER_Q),
        }
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        self.lp.process(self.hp.process(x))
    }
}

// 仅取第一通道喂滤波器（多声道下混再滤波只为更准确的 peak 不值得，立体声麦左右
// 都有人声）。filter 状态跨 callback 累积，调用方持有 mut 引用。
fn voice_band_peak(data: &[f32], channels: u16, filter: &mut VoiceBandFilter) -> f32 {
    let step = channels.max(1) as usize;
    let mut p = 0f32;
    let mut i = 0;
    while i < data.len() {
        let y = filter.process(data[i]).abs();
        if y > p {
            p = y;
        }
        i += step;
    }
    p
}

// 包住 fvad 实例 + 16k mono i16 累积 buffer。callback 内独占使用，跨线程移交
// 仅发生一次（spawn → audio thread），故标 Send 安全。
struct VadGate {
    vad: webrtc_vad::Vad,
    buf: Vec<i16>,
}

unsafe impl Send for VadGate {}

impl VadGate {
    fn new() -> Self {
        Self {
            // Aggressive (mode 2)：嘈杂环境下减少误报；不用 VeryAggressive 否则
            // 轻声 / 普通对话起始 50-100ms 容易被吞。
            vad: webrtc_vad::Vad::new_with_rate_and_mode(
                webrtc_vad::SampleRate::Rate16kHz,
                webrtc_vad::VadMode::Aggressive,
            ),
            buf: Vec::with_capacity(VAD_FRAME_SAMPLES * 2),
        }
    }

    /// 把原始 callback 数据转成 16k mono i16 累积，每凑够 30ms 帧喂一次 fvad；
    /// 检测到 voice 时把当前 elapsed_ms 写入 atomic，emit tick 据此 hang。
    fn feed(
        &mut self,
        data: &[f32],
        channels: u16,
        src_rate: u32,
        stream_start: Instant,
        voice_marker: &AtomicU64,
    ) {
        let ch = channels.max(1) as usize;
        let frames = data.len() / ch;
        if frames == 0 {
            return;
        }

        let mono: Vec<f32> = if ch == 1 {
            data[..frames].to_vec()
        } else {
            let mut out = Vec::with_capacity(frames);
            for f in 0..frames {
                let start = f * ch;
                let mut sum = 0.0f32;
                for c in 0..ch {
                    sum += data[start + c];
                }
                out.push(sum / ch as f32);
            }
            out
        };

        let pcm: Vec<f32> = if src_rate == VAD_SAMPLE_RATE {
            mono
        } else {
            let ratio = src_rate as f64 / VAD_SAMPLE_RATE as f64;
            let dst_len = (mono.len() as f64 / ratio).floor() as usize;
            if dst_len == 0 {
                return;
            }
            let last = mono.len() - 1;
            let mut out = Vec::with_capacity(dst_len);
            for i in 0..dst_len {
                let src_idx = i as f64 * ratio;
                let lo = src_idx.floor() as usize;
                let hi = (lo + 1).min(last);
                let frac = src_idx - lo as f64;
                out.push((mono[lo] as f64 * (1.0 - frac) + mono[hi] as f64 * frac) as f32);
            }
            out
        };

        for s in pcm {
            self.buf.push((s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16);
        }

        while self.buf.len() >= VAD_FRAME_SAMPLES {
            let frame: Vec<i16> = self.buf.drain(..VAD_FRAME_SAMPLES).collect();
            if let Ok(true) = self.vad.is_voice_segment(&frame) {
                let elapsed_ms = stream_start.elapsed().as_millis() as u64;
                voice_marker.store(elapsed_ms, Ordering::Relaxed);
            }
        }
    }
}

/// 离线裁剪结果：要么整段没有 voice，要么给出原 interleaved 缓冲的有效区间 + 真正语音 ms。
enum TrimDecision {
    Empty,
    Bounds {
        start_sample: usize,
        end_sample: usize,
        head_trimmed_ms: u32,
        tail_trimmed_ms: u32,
    },
}

/// 落盘前找首尾 voice 边界并附非对称 padding；返回相对原 interleaved 缓冲的样本索引区间。
///
/// 设计要点：
/// - "是否上传"用纯能量判定（EMPTY_MAX_RMS）：只挡纯静默，避免 webrtc-vad 假阴性把短句误杀。
/// - "裁多少"用 webrtc-vad（Quality 模式 + RMS 兜底）：找到首尾就裁，找不到就整段保留。
/// - 只裁首尾，**绝不动中间**——句间停顿对 ASR 是合法分段线索。
/// - 非对称 padding：头 TRIM_HEAD_PAD_MS / 尾 TRIM_TAIL_PAD_MS，尾部更宽以兜住衰减尾音。
fn analyze_recording_trim(interleaved: &[f32], sample_rate: u32, channels: u16) -> TrimDecision {
    let ch = channels.max(1) as usize;
    let total_frames = interleaved.len() / ch;
    if total_frames == 0 {
        return TrimDecision::Empty;
    }

    let mono_src: Vec<f32> = if ch == 1 {
        interleaved[..total_frames].to_vec()
    } else {
        let mut out = Vec::with_capacity(total_frames);
        for f in 0..total_frames {
            let base = f * ch;
            let mut sum = 0.0f32;
            for c in 0..ch {
                sum += interleaved[base + c];
            }
            out.push(sum / ch as f32);
        }
        out
    };

    // webrtc-vad 只接受 8/16/32/48kHz；统一 16k 与现有 VadGate 对齐。
    let mono_16k: Vec<f32> = if sample_rate == VAD_SAMPLE_RATE {
        mono_src
    } else {
        let ratio = sample_rate as f64 / VAD_SAMPLE_RATE as f64;
        let dst_len = (mono_src.len() as f64 / ratio).floor() as usize;
        if dst_len == 0 {
            return TrimDecision::Empty;
        }
        let last = mono_src.len() - 1;
        let mut out = Vec::with_capacity(dst_len);
        for i in 0..dst_len {
            let src_idx = i as f64 * ratio;
            let lo = src_idx.floor() as usize;
            let hi = (lo + 1).min(last);
            let frac = src_idx - lo as f64;
            out.push((mono_src[lo] as f64 * (1.0 - frac) + mono_src[hi] as f64 * frac) as f32);
        }
        out
    };

    let pcm_i16: Vec<i16> = mono_16k
        .iter()
        .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
        .collect();

    let frame_count = pcm_i16.len() / VAD_FRAME_SAMPLES;
    if frame_count == 0 {
        return TrimDecision::Empty;
    }

    // 第一遍：每帧 RMS + 整段最大 RMS。Empty 判定只看 max——只要任何 30ms 窗口
    // 越过 EMPTY_MAX_RMS 就视为"有内容"，由 ASR 自己判断能否识别。
    let mut frame_rms: Vec<f32> = Vec::with_capacity(frame_count);
    let mut max_rms: f32 = 0.0;
    for i in 0..frame_count {
        let start = i * VAD_FRAME_SAMPLES;
        let mono_frame = &mono_16k[start..start + VAD_FRAME_SAMPLES];
        let mut sumsq = 0.0f64;
        for s in mono_frame {
            sumsq += (*s as f64) * (*s as f64);
        }
        let rms = (sumsq / mono_frame.len() as f64).sqrt() as f32;
        if rms > max_rms {
            max_rms = rms;
        }
        frame_rms.push(rms);
    }

    if max_rms < EMPTY_MAX_RMS {
        return TrimDecision::Empty;
    }

    // 第二遍：webrtc-vad Quality 模式找首尾 voice 边界，用于裁剪。Quality 比 Aggressive
    // 宽松，更不容易在轻声开口/句尾衰减处漏判，配合 RMS 兜底过滤底噪假阳。
    let mut vad = webrtc_vad::Vad::new_with_rate_and_mode(
        webrtc_vad::SampleRate::Rate16kHz,
        webrtc_vad::VadMode::Quality,
    );
    let mut first_voice: Option<usize> = None;
    let mut last_voice: Option<usize> = None;
    let mut voiced_frame_count: u32 = 0;
    for i in 0..frame_count {
        let start = i * VAD_FRAME_SAMPLES;
        let frame = &pcm_i16[start..start + VAD_FRAME_SAMPLES];
        let is_voice = matches!(vad.is_voice_segment(frame), Ok(true));
        if !is_voice {
            continue;
        }
        if frame_rms[i] < VAD_FRAME_MIN_RMS {
            continue;
        }
        if first_voice.is_none() {
            first_voice = Some(i);
        }
        last_voice = Some(i);
        voiced_frame_count += 1;
    }

    // 累计 voiced 时长 < MIN_VOICED_MS 视为无效内容（叹气 / 喷麦 / 键盘音）。
    // 不能只看 first/last 的 span：用户在 PTT 时段中可能只有零星几帧噪声越过门，
    // 看 voiced_frame_count 才是真正"被 VAD 认可的人声样本数"。
    let voiced_ms = voiced_frame_count * 30;
    if voiced_ms < MIN_VOICED_MS {
        log::info!(
            "[audio] trim: voiced span too short ({}ms < {}ms) → Empty",
            voiced_ms,
            MIN_VOICED_MS
        );
        return TrimDecision::Empty;
    }

    let total_ms = (total_frames as u64 * 1000) / sample_rate.max(1) as u64;

    // 找到 voice 边界 → 按 padding 裁；没找到（短促 / 轻声短句）→ 整段保留交给 ASR。
    let (start_ms, end_ms) = match (first_voice, last_voice) {
        (Some(first), Some(last)) => {
            let voice_start_ms = (first as u64) * 30;
            let voice_end_ms = ((last + 1) as u64) * 30;
            let s = voice_start_ms.saturating_sub(TRIM_HEAD_PAD_MS as u64);
            let e = (voice_end_ms + TRIM_TAIL_PAD_MS as u64).min(total_ms);
            (s, e)
        }
        _ => (0u64, total_ms),
    };

    let start_frame = ((start_ms as u128) * sample_rate as u128 / 1000) as usize;
    let end_frame = (((end_ms as u128) * sample_rate as u128 / 1000) as usize).min(total_frames);

    if end_frame <= start_frame {
        return TrimDecision::Empty;
    }

    let head_trimmed_ms = start_ms as u32;
    let tail_trimmed_ms = total_ms.saturating_sub(end_ms) as u32;

    TrimDecision::Bounds {
        start_sample: start_frame * ch,
        end_sample: end_frame * ch,
        head_trimmed_ms,
        tail_trimmed_ms,
    }
}

struct MonitorState {
    ref_count: usize,
    meeting_ref_count: usize,
    stop_tx: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    current_device: Option<String>,
}

impl MonitorState {
    const fn new() -> Self {
        Self {
            ref_count: 0,
            meeting_ref_count: 0,
            stop_tx: None,
            thread: None,
            current_device: None,
        }
    }
}

fn monitor() -> &'static Mutex<MonitorState> {
    static MONITOR: OnceLock<Mutex<MonitorState>> = OnceLock::new();
    MONITOR.get_or_init(|| Mutex::new(MonitorState::new()))
}

#[derive(Debug, Clone, Serialize)]
pub struct InputDeviceInfo {
    pub name: String,
    pub is_default: bool,
}

// 输入设备列表 cache：cpal::Host::input_devices() 在 macOS 上要走 CoreAudio HAL，
// 蓝牙耳机休眠/重连、虚拟声卡（OBS / BlackHole / Loopback）、`coreaudiod` 短时
// 阻塞都会让它卡 3-10s。这个调用历来被挂在前端 preflight 的关键路径上，是
// 2026-05-11 用户日志里"启用/转录失败"race 的根因（详见
// src/stores/recording.preflight-race.test.ts）。
//
// 策略：启动期间 warmup 一次 → cache。后续调用读 cache 微秒返回；TTL 过期时
// 返回旧数据 + 后台 refresh，永不阻塞前端。
struct DeviceCacheEntry {
    devices: Vec<InputDeviceInfo>,
    refreshed_at: Instant,
}

static DEVICE_CACHE: OnceLock<Mutex<Option<DeviceCacheEntry>>> = OnceLock::new();
static DEVICE_REFRESH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
const DEVICE_CACHE_TTL: Duration = Duration::from_secs(5);

fn device_cache() -> &'static Mutex<Option<DeviceCacheEntry>> {
    DEVICE_CACHE.get_or_init(|| Mutex::new(None))
}

fn enumerate_input_devices_uncached() -> Vec<InputDeviceInfo> {
    let host = cpal::default_host();
    let default_name = host.default_input_device().and_then(|d| device_label(&d));
    let mut out = Vec::new();
    if let Ok(devices) = host.input_devices() {
        for d in devices {
            if let Some(name) = device_label(&d) {
                let is_default = default_name.as_deref() == Some(name.as_str());
                out.push(InputDeviceInfo { name, is_default });
            }
        }
    }
    out
}

fn spawn_device_refresh_if_idle() {
    if DEVICE_REFRESH_IN_FLIGHT
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    thread::Builder::new()
        .name("openspeech-device-refresh".into())
        .spawn(|| {
            let devices = enumerate_input_devices_uncached();
            if let Ok(mut g) = device_cache().lock() {
                *g = Some(DeviceCacheEntry {
                    devices,
                    refreshed_at: Instant::now(),
                });
            }
            DEVICE_REFRESH_IN_FLIGHT.store(false, Ordering::SeqCst);
        })
        .ok();
}

/// 应用启动期间调用一次，blocking 把 cache 填好；之后前端 preflight 永远命中。
pub fn warmup_input_device_cache() {
    let devices = enumerate_input_devices_uncached();
    if let Ok(mut g) = device_cache().lock() {
        *g = Some(DeviceCacheEntry {
            devices,
            refreshed_at: Instant::now(),
        });
    }
}

#[tauri::command]
pub fn audio_list_input_devices() -> Vec<InputDeviceInfo> {
    let cache = device_cache();
    // 快速路径：cache 在 TTL 内直接返回。
    {
        let guard = cache.lock().unwrap();
        if let Some(entry) = guard.as_ref() {
            if entry.refreshed_at.elapsed() < DEVICE_CACHE_TTL {
                return entry.devices.clone();
            }
            // 过期：返回旧数据 + 后台 refresh（调用方不等）。
            let stale = entry.devices.clone();
            drop(guard);
            spawn_device_refresh_if_idle();
            return stale;
        }
    }
    // 冷启动且没 warmup（理论上 setup hook 已经 warmup，这里是兜底）。
    let devices = enumerate_input_devices_uncached();
    if let Ok(mut g) = cache.lock() {
        *g = Some(DeviceCacheEntry {
            devices: devices.clone(),
            refreshed_at: Instant::now(),
        });
    }
    devices
}

/// audio 线程把 stream 起来 / 起失败的结果回报给 `start()`，让命令真正同步。
/// 历史上 spawn 完就返回，调用方 300ms 后调 stt_start 经常撞上 stream_info 还没
/// 写入（macOS 冷启动 cpal init ≈ 1s），命中 "audio stream not running"。
type ReadyTx = mpsc::SyncSender<Result<(), String>>;

fn spawn_monitor_thread<R: Runtime>(
    app: AppHandle<R>,
    device_name: Option<String>,
    ready_tx: ReadyTx,
) -> (mpsc::Sender<()>, JoinHandle<()>) {
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let peak_bits = Arc::new(AtomicU32::new(0));
    let peak_cb = peak_bits.clone();
    let peak_tick = peak_bits.clone();
    // VAD 决策的最近 voice 时间戳（自 stream_start 起的毫秒数）；0 表示从未检测到。
    let voice_marker = Arc::new(AtomicU64::new(0));
    let voice_marker_tick = voice_marker.clone();
    // cpal 运行时致命错误位：err_fn（CoreAudio HAL 线程）置位，audio tick 线程
    // 每 TICK_MS 检查一次并退出循环。本身不减 ref_count——前端收到
    // AUDIO_STREAM_ERROR_EVENT 后调 audio_level_stop，由那条路径平衡 ref_count。
    let stream_fatal = Arc::new(AtomicBool::new(false));
    let stream_fatal_cb = stream_fatal.clone();
    let stream_fatal_tick = stream_fatal.clone();
    // VAD callback 与 emit tick 共享同一时间参考。在 spawn 闭包入口取一次。
    let stream_start = Instant::now();
    // 静音兜底：本次 stream 生命周期内是否已 emit 过一次 silence 提示——只 emit 一次，
    // 用户应已收到 toast，再重复 emit 是噪音。本地标志，不跨 stream 共享。
    let mut silence_emitted = false;

    let th = thread::Builder::new()
        .name("openspeech-audio".into())
        .spawn(move || {
            let host = cpal::default_host();
            let device = match device_name.as_deref() {
                Some(wanted) => host
                    .input_devices()
                    .ok()
                    .and_then(|it| {
                        it.into_iter()
                            .find(|d| device_label(d).as_deref() == Some(wanted))
                    })
                    .or_else(|| host.default_input_device()),
                None => host.default_input_device(),
            };
            let Some(device) = device else {
                log::error!("[audio] no input device available (host has no default input)");
                let _ = ready_tx.send(Err("no input device available".into()));
                return;
            };
            log::info!(
                "[audio] selected device={:?} (requested={:?})",
                device_label(&device),
                device_name
            );

            let supported = match device.default_input_config() {
                Ok(c) => c,
                Err(e) => {
                    log::error!(
                        "[audio] default_input_config failed for device {:?}: {e}",
                        device_label(&device)
                    );
                    let _ = ready_tx.send(Err(format!("default_input_config: {e}")));
                    return;
                }
            };
            let sample_format = supported.sample_format();
            let stream_config: cpal::StreamConfig = supported.into();
            // channels / sample_rate 需要进 audio callback 做 PCM16 下混 + 重采样
            // 到 16k；u16 / u32 都是 Copy，move 闭包按值捕获即可。
            let cb_channels = stream_config.channels;
            let cb_sample_rate = stream_config.sample_rate;
            let chunk_samples = input_chunk_samples(cb_channels);

            // cpal 运行时致命错误（设备拔出 / 被独占 / OS 抢占）：原本只 log，
            // 导致 stream 实际死了但 audio thread 仍空转、ref_count 不减、前端不知情。
            // 现在置 stream_fatal 让 tick 循环退出，并 emit 给前端做收尾（cancel
            // 录音 + stopMic 平衡 ref_count）。err_fn 在 cpal 内部线程跑，必须 Send。
            //
            // factory 形式：build_input_stream 按 sample_format 三选一，每个 arm
            // 都会 move 一份 closure，所以这里每次 call 都生成一个新的（move closure
            // 默认不实现 Clone）。实际只一条 arm 会跑，但编译器要求所有 arm 都能拿到。
            let make_err_fn = || {
                let app_err = app.clone();
                let fatal = stream_fatal_cb.clone();
                move |e: cpal::StreamError| {
                    log::error!("[audio] cpal stream error: {e}");
                    fatal.store(true, Ordering::Relaxed);
                    let detail = e.to_string();
                    let reason = classify_mic_start_error(&detail);
                    let _ = app_err.emit(AUDIO_STREAM_ERROR_EVENT, MicStartFailedPayload {
                        reason,
                        detail,
                    });
                    // 听写录音中设备断开：会话状态机丢弃采集并转 Failed。
                    crate::dictation::on_audio_stream_error(reason);
                }
            };

            let stream_result = match sample_format {
                cpal::SampleFormat::F32 => {
                    let mut filter = VoiceBandFilter::new(cb_sample_rate as f32);
                    let mut vad_gate = VadGate::new();
                    let mut preproc = Preprocessor::new(cb_sample_rate as f32, cb_channels);
                    let mut resampler = StreamResampler::new(cb_sample_rate);
                    let voice_marker_cb = voice_marker.clone();
                    let mut buf = vec![0.0; chunk_samples];
                    device.build_input_stream(
                        &stream_config,
                        move |data: &[f32], _: &cpal::InputCallbackInfo| {
                            // UI peak 取原始电平：用户看到的是麦克风真实输入水平
                            let p = voice_band_peak(data, cb_channels, &mut filter);
                            peak_cb.store(p.to_bits(), Ordering::Relaxed);
                            for chunk in data.chunks(chunk_samples) {
                                buf[..chunk.len()].copy_from_slice(chunk);
                                let slice = &mut buf[..chunk.len()];
                                preproc.process_in_place(slice);
                                push_samples(slice);
                                push_to_stt_pcm16(slice, cb_channels, &mut resampler);
                                vad_gate.feed(
                                    slice,
                                    cb_channels,
                                    cb_sample_rate,
                                    stream_start,
                                    &voice_marker_cb,
                                );
                            }
                        },
                        make_err_fn(),
                        None,
                    )
                }
                cpal::SampleFormat::I16 => {
                    let mut filter = VoiceBandFilter::new(cb_sample_rate as f32);
                    let mut vad_gate = VadGate::new();
                    let mut preproc = Preprocessor::new(cb_sample_rate as f32, cb_channels);
                    let mut resampler = StreamResampler::new(cb_sample_rate);
                    let voice_marker_cb = voice_marker.clone();
                    let mut buf = vec![0.0; chunk_samples];
                    device.build_input_stream(
                        &stream_config,
                        move |data: &[i16], _: &cpal::InputCallbackInfo| {
                            let scale = 1.0 / i16::MAX as f32;
                            let mut p = 0f32;
                            for chunk in data.chunks(chunk_samples) {
                                for (i, s) in chunk.iter().enumerate() {
                                    buf[i] = *s as f32 * scale;
                                }
                                let slice = &mut buf[..chunk.len()];
                                let chunk_peak = voice_band_peak(slice, cb_channels, &mut filter);
                                if chunk_peak > p {
                                    p = chunk_peak;
                                }
                                preproc.process_in_place(slice);
                                push_samples(slice);
                                push_to_stt_pcm16(slice, cb_channels, &mut resampler);
                                vad_gate.feed(
                                    slice,
                                    cb_channels,
                                    cb_sample_rate,
                                    stream_start,
                                    &voice_marker_cb,
                                );
                            }
                            peak_cb.store(p.to_bits(), Ordering::Relaxed);
                        },
                        make_err_fn(),
                        None,
                    )
                }
                cpal::SampleFormat::U16 => {
                    let mut filter = VoiceBandFilter::new(cb_sample_rate as f32);
                    let mut vad_gate = VadGate::new();
                    let mut preproc = Preprocessor::new(cb_sample_rate as f32, cb_channels);
                    let mut resampler = StreamResampler::new(cb_sample_rate);
                    let voice_marker_cb = voice_marker.clone();
                    let mut buf = vec![0.0; chunk_samples];
                    device.build_input_stream(
                        &stream_config,
                        move |data: &[u16], _: &cpal::InputCallbackInfo| {
                            let mut p = 0f32;
                            for chunk in data.chunks(chunk_samples) {
                                for (i, s) in chunk.iter().enumerate() {
                                    buf[i] = (*s as f32 - 32768.0) / 32768.0;
                                }
                                let slice = &mut buf[..chunk.len()];
                                let chunk_peak = voice_band_peak(slice, cb_channels, &mut filter);
                                if chunk_peak > p {
                                    p = chunk_peak;
                                }
                                preproc.process_in_place(slice);
                                push_samples(slice);
                                push_to_stt_pcm16(slice, cb_channels, &mut resampler);
                                vad_gate.feed(
                                    slice,
                                    cb_channels,
                                    cb_sample_rate,
                                    stream_start,
                                    &voice_marker_cb,
                                );
                            }
                            peak_cb.store(p.to_bits(), Ordering::Relaxed);
                        },
                        make_err_fn(),
                        None,
                    )
                }
                other => {
                    log::error!("[audio] unsupported sample format: {other:?}");
                    let _ = ready_tx.send(Err(format!("unsupported sample format: {other:?}")));
                    return;
                }
            };

            let stream = match stream_result {
                Ok(s) => s,
                Err(e) => {
                    log::error!(
                        "[audio] build_input_stream failed for device {:?} sr={}Hz ch={}: {e}",
                        device_label(&device),
                        stream_config.sample_rate,
                        stream_config.channels
                    );
                    let _ = ready_tx.send(Err(format!("build_input_stream: {e}")));
                    return;
                }
            };
            if let Err(e) = stream.play() {
                log::error!("[audio] stream.play failed: {e}");
                let _ = ready_tx.send(Err(format!("stream.play: {e}")));
                return;
            }
            log::info!(
                "[audio] stream started (device={:?}, sr={}Hz, ch={}, fmt={:?})",
                device_label(&device),
                stream_config.sample_rate,
                stream_config.channels,
                sample_format
            );
            // stream_info 必须在 ready_tx 通知之前写入——start() 同步返回后调用方
            // （stt_start_impl）会立刻读 current_stream_info()，这里要保证 happens-before。
            {
                let mut g = stream_info().lock().expect("stream_info poisoned");
                *g = Some((stream_config.sample_rate, stream_config.channels));
            }
            let _ = ready_tx.send(Ok(()));

            loop {
                // stream_fatal：cpal err_fn 在 CoreAudio HAL 线程置位（设备拔出 /
                // 抢占等）。每个 tick 检查一次，true 则退出本线程让 stream 被 drop。
                // 不在这里减 ref_count——前端收到 AUDIO_STREAM_ERROR_EVENT 后调
                // audio_level_stop，由那条路径平衡 ref_count，避免前后端状态分裂。
                if stream_fatal_tick.load(Ordering::Relaxed) {
                    log::warn!("[audio] stream_fatal set → audio thread exiting");
                    break;
                }
                match stop_rx.recv_timeout(Duration::from_millis(TICK_MS)) {
                    Ok(_) => {
                        log::info!("[audio] stop_rx received → audio thread exiting (normal stop)");
                        break;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        log::warn!("[audio] stop_tx dropped (Disconnected) → audio thread exiting");
                        break;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let bits = peak_tick.swap(0, Ordering::Relaxed);
                        let raw_peak = f32::from_bits(bits);
                        // VAD gate：距离最近一次 voice 检测超过 hang 窗口就强制 0；
                        // last_voice_ms == 0 表示从未检测到（stream 刚起 / 全程静音）。
                        let now_ms = stream_start.elapsed().as_millis() as u64;
                        let last_voice_ms = voice_marker_tick.load(Ordering::Relaxed);
                        let voice_active = last_voice_ms > 0
                            && now_ms.saturating_sub(last_voice_ms) <= VAD_VOICE_HANG_MS;
                        let raw = if voice_active { raw_peak } else { 0.0 };
                        // gate 之后把 [GATE, 1] 重新铺到 [0, 1]，避免门刚开时电平骤跳。
                        let gated = if raw < NOISE_GATE {
                            0.0
                        } else {
                            (raw - NOISE_GATE) / (1.0 - NOISE_GATE)
                        };
                        let peak = (gated * PEAK_GAIN).clamp(0.0, 1.0);
                        let _ = app.emit(AUDIO_LEVEL_EVENT, peak);
                        // 静音兜底：stream 起来 >= 阈值时间且 VAD 从未触发过 → emit 一次
                        // hint。让前端在 overlay 加「似乎没拾到声音」提示。一旦 emit 过就
                        // 不再 emit；用户后来开始说话也不撤回——提示是「可能性」不是「正在」。
                        if !silence_emitted
                            && now_ms >= MIC_SILENCE_THRESHOLD_MS
                            && last_voice_ms == 0
                        {
                            silence_emitted = true;
                            log::warn!(
                                "[audio] silence threshold exceeded ({}ms, no VAD activity) → emit silence hint",
                                now_ms
                            );
                            let _ = app.emit(MIC_SILENCE_EVENT, now_ms);
                        }
                    }
                }
            }

            // macOS 15 (Sequoia) 起 CoreAudio HAL 对 stop 信号更敏感：光靠 cpal Drop
            // 隐式 AudioOutputUnitStop + Dispose，状态栏麦克风指示偶发不熄灭。显式
            // pause() 走一遍 stop 路径，再 drop 让 Dispose 收尾，indicator 才稳定熄。
            if let Err(e) = stream.pause() {
                log::warn!("[audio] stream.pause before drop failed: {e}");
            }
            drop(stream);
            {
                let mut g = stream_info().lock().expect("stream_info poisoned");
                *g = None;
            }
            log::info!("[audio] stream stopped");
        })
        .expect("spawn audio thread");

    (stop_tx, th)
}

/// 同步等 audio 线程把 cpal stream 起来。超时即视为失败，调用方拿到 Err 不会再贸然走
/// stt_start。macOS 平时冷启动 ~1s，但睡眠唤醒 / 长时间闲置后 CoreAudio HAL 首次开麦
/// （同时提示音输出 sink 也在重建）线上实测 ~2s，原 1.5s 上限会把随后就绪的 stream
/// 白白关掉，所以放宽到 3s。
const STREAM_READY_TIMEOUT: Duration = Duration::from_millis(3000);

/// 串行化所有「打开输入流」的路径，理由见 `start_input`。
static START_LOCK: Mutex<()> = Mutex::new(());

#[track_caller]
pub fn start<R: Runtime>(app: AppHandle<R>, device_name: Option<String>) -> Result<(), String> {
    start_input(app, device_name, false)
}

#[track_caller]
fn start_input<R: Runtime>(
    app: AppHandle<R>,
    device_name: Option<String>,
    for_meeting: bool,
) -> Result<(), String> {
    let caller = std::panic::Location::caller();
    log::info!(
        "[audio] start() called from {}:{} device={:?}",
        caller.file(),
        caller.line(),
        device_name
    );

    // 整个 start 串行化：两个并发调用（如设置页电平表连发两次 audio_level_start）会都
    // 看到「无线程」各自 spawn，后写者覆盖 stop_tx → 先起的线程因 Disconnected 退出并把
    // 全局 stream_info 清成 None；存活线程仍让快速路径判 alive，之后每次开录都报
    // "audio stream not running" 直到重启。串行后第二个调用必然落到快速路径。
    // stop / force_stop 不取这把锁，start 内部调 force_stop 不会死锁。
    let _serial = START_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // 僵尸自愈：thread 已 finished 但 ref_count > 0，是上轮 audio 线程因 cpal error /
    // panic 提前退出后状态没回滚的残留——直接 force_stop 清零，避免下面快速路径漏掉
    // 已死线程导致 stream_info=None 后续报 "audio stream not running"。
    {
        let guard = monitor().lock().expect("monitor mutex poisoned");
        let zombie = guard.ref_count > 0 && guard.thread.as_ref().is_none_or(|th| th.is_finished());
        drop(guard);
        if zombie {
            force_stop();
        }
    }

    // 快速路径：已在运行且设备相同 → 只增引用计数（stream_info 已就绪，无需等待）
    // 必须同时检查线程是否还活着——audio 线程可能因 cpal stream error / panic 已退出，
    // 退出时清了 stream_info 但 MonitorState 的 thread/current_device 还残留，
    // 不检查就会命中快速路径返回 Ok，后续 recording_start 读到 stream_info=None
    // 报 "audio stream not running"。
    {
        let mut guard = monitor().lock().expect("monitor mutex poisoned");
        let alive = guard.thread.as_ref().is_some_and(|th| !th.is_finished());
        if alive && guard.current_device == device_name {
            guard.ref_count += 1;
            guard.meeting_ref_count += usize::from(for_meeting);
            log::info!(
                "[audio] start: fast path (same device alive), ref_count -> {}",
                guard.ref_count
            );
            return Ok(());
        }
    }

    // 设备切换时把既有客户端的引用转移到新流。会议与普通客户端各自持有引用，
    // 因此首次加入共享流的客户端仍需取得一份引用。
    let was_respawn;
    {
        let mut guard = monitor().lock().expect("monitor mutex poisoned");
        let old_tx = guard.stop_tx.take();
        let old_th = guard.thread.take();
        was_respawn = old_th.is_some();
        drop(guard);
        if let Some(tx) = old_tx {
            let _ = tx.send(());
        }
        if let Some(th) = old_th {
            let _ = th.join();
        }
    }

    // spawn_monitor_thread 按值 move 走 app；这里克隆一份留给「起失败 emit toast」
    // 使用。AppHandle 内部是 Arc，clone 几乎免费。
    let app_for_emit = app.clone();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
    let (stop_tx, th) = spawn_monitor_thread(app, device_name.clone(), ready_tx);

    let ready = match ready_rx.recv_timeout(STREAM_READY_TIMEOUT) {
        Ok(r) => r,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
            "audio stream not ready within {}ms",
            STREAM_READY_TIMEOUT.as_millis()
        )),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err("audio thread disconnected before ready".into())
        }
    };

    if let Err(ref e) = ready {
        log::warn!("[audio] start failed: {e}");
        // 起失败：让 audio 线程退出（spawn 时即便走了 ready_tx 失败 return，线程已经
        // 自然结束；这里 join 兜底，避免句柄泄漏）。ref_count 不递增。
        let _ = stop_tx.send(());
        let _ = th.join();
        // 同时 emit 结构化失败原因给前端 toast，让用户看到「占用 / 没权限 / 拔了」
        // 之类明确文案，而不是只看到 PTT 哑火。Result 仍照常返回，调用方语义不变。
        let _ = app_for_emit.emit(
            MIC_START_FAILED_EVENT,
            MicStartFailedPayload {
                reason: classify_mic_start_error(e),
                detail: e.clone(),
            },
        );
        return ready;
    }

    let mut guard = monitor().lock().expect("monitor mutex poisoned");
    if !was_respawn || for_meeting || guard.ref_count == guard.meeting_ref_count {
        guard.ref_count += 1;
    }
    guard.meeting_ref_count += usize::from(for_meeting);
    guard.current_device = device_name;
    guard.stop_tx = Some(stop_tx);
    guard.thread = Some(th);
    log::info!(
        "[audio] start: respawn={} ref_count={} (caller-owned stream {})",
        was_respawn,
        guard.ref_count,
        if was_respawn {
            "moved to new device"
        } else {
            "newly opened"
        }
    );
    Ok(())
}

/// 会议进行中麦克风断流（设备被拔 / 被系统抢占 / HAL 卡死不回调）后重开输入流。
///
/// 引用计数保持不变：流是会议已经持有的那一份，只是换一条新的。原设备已不在时
/// `spawn_monitor_thread` 会落到系统默认输入。与 `start_input` 不同，失败不弹提示——
/// 调用方会定时重试，由会议界面统一显示「麦克风中断」。
pub(crate) fn restart_meeting_input<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    let _serial = START_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (old_tx, old_th, device) = {
        let mut guard = monitor().lock().expect("monitor mutex poisoned");
        (
            guard.stop_tx.take(),
            guard.thread.take(),
            guard.current_device.clone(),
        )
    };
    if let Some(tx) = old_tx {
        let _ = tx.send(());
    }
    if let Some(th) = old_th {
        let _ = th.join();
    }

    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
    let (stop_tx, th) = spawn_monitor_thread(app, device, ready_tx);
    let ready = ready_rx
        .recv_timeout(STREAM_READY_TIMEOUT)
        .unwrap_or_else(|e| Err(format!("audio stream not ready: {e}")));

    // 判断与登记放在同一次持锁里：会议的暂停 / 结束都是先改会议状态、再释放麦克风引用。
    // 这里若看到「仍在录」，随后的释放一定能停掉新流；若看到已停，新流没人会来关，
    // 必须就地关掉，否则状态栏麦克风指示一直亮。
    let mut guard = monitor().lock().expect("monitor mutex poisoned");
    if ready.is_ok() && crate::meetings::is_capturing() {
        if guard.meeting_ref_count == 0 {
            guard.meeting_ref_count = 1;
            guard.ref_count += 1;
        }
        guard.stop_tx = Some(stop_tx);
        guard.thread = Some(th);
        return Ok(());
    }
    drop(guard);
    let _ = stop_tx.send(());
    let _ = th.join();
    ready.and(Err("meeting no longer capturing".into()))
}

pub fn stop() {
    stop_input(false);
}

fn stop_input(for_meeting: bool) {
    let (tx, th, prev_ref, new_ref) = {
        let mut guard = monitor().lock().expect("monitor mutex poisoned");
        let prev = guard.ref_count;
        if for_meeting && guard.meeting_ref_count > 0 {
            guard.meeting_ref_count -= 1;
            guard.ref_count -= 1;
        } else if !for_meeting && guard.ref_count > guard.meeting_ref_count {
            guard.ref_count -= 1;
        }
        let new_ref = guard.ref_count;
        if guard.ref_count == 0 {
            guard.current_device = None;
            (guard.stop_tx.take(), guard.thread.take(), prev, new_ref)
        } else {
            (None, None, prev, new_ref)
        }
    };
    log::info!(
        "[audio] stop() called: ref_count {} -> {}, will_signal_thread={}",
        prev_ref,
        new_ref,
        tx.is_some()
    );
    if let Some(tx) = tx {
        let _ = tx.send(());
    }
    if let Some(th) = th {
        let _ = th.join();
    }
}

/// 应急清场：无视 ref_count 直接把 monitor 状态归零、停 audio 线程、drop cpal Stream。
/// macOS 状态栏的橙色 mic 指示灯只在 cpal Stream 还活着时点亮——前端 webview 重启 /
/// 状态机错乱导致 stop() 无法把计数器减到 0 时，正常路径无法关闭 stream，indicator 卡死。
/// 调用方：app boot（前端 / setup）、ExitRequested 退出回调、audio::start 检测到僵尸时。
pub fn force_stop() {
    reset_input(false);
}

pub(crate) fn reset_input_on_window_hide() {
    reset_input(true);
}

fn reset_input(keep_meeting: bool) {
    let mut capture = dictation_capture()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (tx, th, prev_ref) = {
        let mut guard = monitor().lock().expect("monitor mutex poisoned");
        if keep_meeting && guard.meeting_ref_count > 0 {
            return;
        }
        let prev = guard.ref_count;
        guard.ref_count = 0;
        guard.meeting_ref_count = 0;
        guard.current_device = None;
        (guard.stop_tx.take(), guard.thread.take(), prev)
    };
    if capture.take().is_some() {
        let _ = recording_slot().lock().map(|mut slot| slot.take());
        log::info!("[audio] dictation capture flag cleared");
    }
    drop(capture);
    log::warn!(
        "[audio] force_stop() called: prev_ref={}, will_signal_thread={}",
        prev_ref,
        tx.is_some()
    );
    if tx.is_some() || th.is_some() || prev_ref > 0 {
        log::warn!(
            "[audio] force_stop: clearing stale monitor (prev_ref={})",
            prev_ref
        );
    }
    if let Some(tx) = tx {
        let _ = tx.send(());
    }
    if let Some(th) = th {
        let _ = th.join();
    }
}

// audio_level_start / audio_level_stop：内部可能 join 旧 audio 线程 + 打开新
// cpal stream（macOS 上 device.build_input_stream 首次可达 100+ms）。同步
// command 会阻塞 Tauri 命令线程池，和 stt_* 挤一起时肉眼可见卡顿——全部挪到
// spawn_blocking 池里。
#[tauri::command]
pub async fn audio_level_start<R: Runtime>(
    app: AppHandle<R>,
    device_name: Option<String>,
    for_meeting: Option<bool>,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        start_input(app, device_name, for_meeting.unwrap_or(false))
    })
    .await
    .map_err(|e| format!("audio_level_start join: {e}"))?
}

#[tauri::command]
pub async fn audio_level_stop(for_meeting: Option<bool>) {
    log::info!("[audio] audio_level_stop command received from frontend");
    let _ = tauri::async_runtime::spawn_blocking(move || stop_input(for_meeting.unwrap_or(false)))
        .await;
}

#[derive(Debug, Clone, Serialize)]
pub struct RecordingResult {
    /// 相对 app_data_dir 的路径（如 "recordings/<yyyy-MM-dd>/<id>.ogg"），直接写进 history.audio_path。
    /// voiced=false 时为空字符串（未落盘，前端据此跳过 ASR）。
    pub audio_path: String,
    /// 裁剪后的有效时长（首尾静音已去除）。voiced=false 时为 0。
    pub duration_ms: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: usize,
    /// 整段是否检测到人声。false = 用户激活了录音但未实际说话，前端跳过 ASR。
    pub voiced: bool,
    /// 原始未裁剪时长（含首尾静音），用于日志 / 调试观察。
    pub raw_duration_ms: u64,
    /// 已被裁掉的开头 / 结尾静音 ms，用于日志观察上传节省了多少。
    pub trimmed_head_ms: u32,
    pub trimmed_tail_ms: u32,
}

/// 开始累积录音样本。调用方必须已经通过 `start()` 把 stream 拉起来。
/// id 同时是历史记录 id 与文件名（`recordings/<date>/<id>.ogg`）。
fn recording_start(id: String, date: String) -> Result<(), String> {
    if !is_valid_date_segment(&date) {
        return Err(format!("invalid date format (need yyyy-MM-dd): {date}"));
    }

    let (sample_rate, channels) = stream_info()
        .lock()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "audio stream not running".to_string())?;

    let mut slot = recording_slot().lock().map_err(|e| e.to_string())?;
    // 旧 session 未 stop 就又 start——丢弃旧 samples（Zeroizing 会清零）
    *slot = Some(RecordingSession {
        id,
        date,
        started_at: Instant::now(),
        sample_rate,
        channels,
        samples: Zeroizing::new(Vec::new()),
    });
    Ok(())
}

/// 取出录音 session，离线 VAD 裁掉首尾静音后编码 OGG Vorbis 落盘。
fn recording_stop_impl<R: Runtime>(app: &AppHandle<R>) -> Result<RecordingResult, String> {
    let session = {
        let mut slot = recording_slot().lock().map_err(|e| e.to_string())?;
        slot.take()
    };
    let Some(session) = session else {
        return Err("no active recording session".to_string());
    };

    let raw_duration_ms = session.started_at.elapsed().as_millis() as u64;
    let raw_samples_len = session.samples.len();

    // 落盘前跑离线 VAD 找首尾 voice 边界——整段无 voice 直接跳过编码，节省云端 ASR 成本与
    // 用户激活但全程未说话时的"半小时静音"上传问题。
    let decision = analyze_recording_trim(&session.samples, session.sample_rate, session.channels);

    if matches!(decision, TrimDecision::Empty) {
        log::info!(
            "[audio] recording empty (no voice detected) raw={}ms samples={} {}Hz x{}",
            raw_duration_ms,
            raw_samples_len,
            session.sample_rate,
            session.channels,
        );
        return Ok(RecordingResult {
            audio_path: String::new(),
            duration_ms: 0,
            sample_rate: session.sample_rate,
            channels: session.channels,
            samples: 0,
            voiced: false,
            raw_duration_ms,
            trimmed_head_ms: 0,
            trimmed_tail_ms: 0,
        });
    }

    let TrimDecision::Bounds {
        start_sample,
        end_sample,
        head_trimmed_ms,
        tail_trimmed_ms,
    } = decision
    else {
        unreachable!("Empty branch handled above");
    };

    // 安全切片：start_sample / end_sample 已按 channels 对齐。
    let trimmed = &session.samples[start_sample..end_sample];
    let trimmed_frames = trimmed.len() / session.channels.max(1) as usize;
    let trimmed_duration_ms = (trimmed_frames as u64 * 1000) / session.sample_rate.max(1) as u64;

    // 按日期分子目录落盘：recordings/<yyyy-MM-dd>/<id>.ogg；目录不存在时 mkdir_p。
    let day_dir = db::ensure_recordings_dir(app)?.join(&session.date);
    std::fs::create_dir_all(&day_dir).map_err(|e| format!("mkdir {}: {e}", day_dir.display()))?;
    let rel_path = format!("recordings/{}/{}.ogg", session.date, session.id);
    let abs_path = day_dir.join(format!("{}.ogg", session.id));

    encode_ogg_vorbis(&abs_path, trimmed, session.sample_rate, session.channels)?;

    log::info!(
        "[audio] recording saved: {} (raw={}ms trimmed={}ms head=-{}ms tail=-{}ms, {} samples, {}Hz x{})",
        abs_path.display(),
        raw_duration_ms,
        trimmed_duration_ms,
        head_trimmed_ms,
        tail_trimmed_ms,
        trimmed.len(),
        session.sample_rate,
        session.channels
    );

    Ok(RecordingResult {
        audio_path: rel_path,
        duration_ms: trimmed_duration_ms,
        sample_rate: session.sample_rate,
        channels: session.channels,
        samples: trimmed.len(),
        voiced: true,
        raw_duration_ms,
        trimmed_head_ms: head_trimmed_ms,
        trimmed_tail_ms: tail_trimmed_ms,
    })
}

/// 把交错 f32 PCM 编码成 OGG Vorbis 写到 path。
///
/// vorbis_rs 的 `encode_audio_block` 要求 planar 输入（每声道一段连续 [f32]），
/// 并且 libvorbis 文档建议块大小 ~1024 frame——这里按 OGG_ENCODE_BLOCK_FRAMES
/// 切片、复用 deinterleaved buffer 避免每块重新分配。
fn encode_ogg_vorbis(
    path: &std::path::Path,
    interleaved: &[f32],
    sample_rate: u32,
    channels: u16,
) -> Result<(), String> {
    let sr = NonZeroU32::new(sample_rate)
        .ok_or_else(|| format!("invalid sample_rate: {sample_rate}"))?;
    let ch = NonZeroU8::new(channels.min(u8::MAX as u16) as u8)
        .ok_or_else(|| format!("invalid channels: {channels}"))?;
    let ch_usize = channels as usize;

    let file = File::create(path).map_err(|e| format!("create {}: {e}", path.display()))?;
    let sink = BufWriter::new(file);

    let mut encoder = VorbisEncoderBuilder::new(sr, ch, sink)
        .map_err(|e| format!("VorbisEncoderBuilder::new: {e}"))?
        .bitrate_management_strategy(VorbisBitrateManagementStrategy::QualityVbr {
            target_quality: OGG_VORBIS_QUALITY,
        })
        .build()
        .map_err(|e| format!("VorbisEncoderBuilder::build: {e}"))?;

    let total_frames = interleaved.len() / ch_usize;
    if total_frames > 0 {
        let mut planar: Vec<Vec<f32>> = (0..ch_usize)
            .map(|_| Vec::with_capacity(OGG_ENCODE_BLOCK_FRAMES))
            .collect();

        let mut frame = 0usize;
        while frame < total_frames {
            let block_frames = (total_frames - frame).min(OGG_ENCODE_BLOCK_FRAMES);
            for buf in planar.iter_mut() {
                buf.clear();
            }
            for f in 0..block_frames {
                let base = (frame + f) * ch_usize;
                for c in 0..ch_usize {
                    planar[c].push(interleaved[base + c].clamp(-1.0, 1.0));
                }
            }
            encoder
                .encode_audio_block(&planar)
                .map_err(|e| format!("encode_audio_block: {e}"))?;
            frame += block_frames;
        }
    }

    encoder
        .finish()
        .map_err(|e| format!("VorbisEncoder::finish: {e}"))?;
    Ok(())
}

/// 检查 `yyyy-MM-dd` 形式：固定 10 位、`-` 在 4/7 位、其余全是数字。
/// 不验语义（13 月、32 日也算合法）——只防 `..` / 路径分隔符之类的注入。
pub(crate) fn is_valid_date_segment(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().all(|c| c.is_ascii_digit())
        && b[5..7].iter().all(|c| c.is_ascii_digit())
        && b[8..10].iter().all(|c| c.is_ascii_digit())
}

/// 校验 history.audio_path 并返回相对 recordings_dir 的子路径。
///
/// 支持两种形态（都拒绝绝对路径 / `..` / 反斜杠 / 多级目录嵌套，防任意文件读取）：
/// - 新版：`recordings/<yyyy-MM-dd>/<id>.ogg`
/// - 旧版（迁移前已落盘）：`recordings/<id>.ogg` 或 `recordings/<id>.wav`
pub(crate) fn validated_recording_subpath(audio_path: &str) -> Result<std::path::PathBuf, String> {
    let Some(rest) = audio_path.strip_prefix("recordings/") else {
        return Err("audio_path must start with recordings/".to_string());
    };
    if rest.is_empty() || rest.contains('\\') || rest.contains("..") {
        return Err("invalid audio_path".to_string());
    }
    let segs: Vec<&str> = rest.split('/').collect();
    let (date, filename) = match segs.as_slice() {
        [filename] => (None, *filename),
        [date, filename] => (Some(*date), *filename),
        _ => return Err("invalid audio_path".to_string()),
    };
    if let Some(d) = date {
        if !is_valid_date_segment(d) {
            return Err("invalid date segment in audio_path".to_string());
        }
    }
    if filename.is_empty() {
        return Err("invalid filename in audio_path".to_string());
    }
    let lower = filename.to_ascii_lowercase();
    if !(lower.ends_with(".ogg") || lower.ends_with(".wav")) {
        return Err("audio_path must end with .ogg or .wav".to_string());
    }
    let mut p = std::path::PathBuf::new();
    if let Some(d) = date {
        p.push(d);
    }
    p.push(filename);
    Ok(p)
}

/// 读取一条历史记录对应的录音字节，供前端 `<audio>` 元素播放。
///
/// 入参 `audio_path` 必须形如 `"recordings/<yyyy-MM-dd>/<id>.ogg"`（新录音）
/// 或 `"recordings/<id>.{ogg,wav}"`（迁移前已落盘的老录音）——这是 DB 里
/// `history.audio_path` 的存储约定；其他形式（绝对路径 / 含 `..` / 多级目录
/// 嵌套 / 非音频后缀）一律拒绝，防止被构造成任意文件读取漏洞。
///
/// 返回 `tauri::ipc::Response`，让 Tauri 以原始二进制通道回传——前端收到的是
/// `ArrayBuffer`，而不是 `Vec<u8>` 默认序列化的 JSON number 数组（那会让几 MB
/// 的录音膨胀到几十 MB 的 IPC payload）。
#[tauri::command]
pub fn audio_recording_load<R: Runtime>(
    app: AppHandle<R>,
    audio_path: String,
) -> Result<Response, String> {
    let sub = validated_recording_subpath(&audio_path)?;
    let abs = db::recordings_dir(&app)?.join(sub);
    let bytes = std::fs::read(&abs).map_err(|e| format!("read {}: {e}", abs.display()))?;
    Ok(Response::new(bytes))
}

/// 把 history 中某条录音另存到用户在系统对话框里选的位置。
/// `audio_path` 沿用 `audio_recording_load` 的相对路径约定，`dest_path` 来自
/// 前端 `plugin-dialog::save()` 的绝对路径——交给 std::fs::copy 由 OS 自行
/// 处理覆盖 / 权限。
#[tauri::command]
pub fn audio_recording_export<R: Runtime>(
    app: AppHandle<R>,
    audio_path: String,
    dest_path: String,
) -> Result<(), String> {
    let sub = validated_recording_subpath(&audio_path)?;
    let src = db::recordings_dir(&app)?.join(sub);
    std::fs::copy(&src, &dest_path)
        .map_err(|e| format!("copy {} -> {}: {e}", src.display(), dest_path))?;
    Ok(())
}

/// 把相对的 history.audio_path 解析成磁盘绝对路径，供复制路径和定位录音使用。
/// 校验同 audio_recording_load，不读取录音文件。
#[tauri::command]
pub fn audio_recording_resolve<R: Runtime>(
    app: AppHandle<R>,
    audio_path: String,
) -> Result<String, String> {
    let sub = validated_recording_subpath(&audio_path)?;
    let abs = db::recordings_dir(&app)?.join(sub);
    Ok(abs.to_string_lossy().into_owned())
}

/// 删除 history 中某条录音对应的 WAV/OGG 文件。
/// `audio_path` 沿用相对路径约定。文件不存在视为成功（idempotent）；前端
/// retention sweep / 清空历史 / 单条删除时调用，DB 行的删除由调用方自己执行。
#[tauri::command]
pub fn audio_recording_delete<R: Runtime>(
    app: AppHandle<R>,
    audio_path: String,
) -> Result<(), String> {
    let sub = validated_recording_subpath(&audio_path)?;
    let abs = db::recordings_dir(&app)?.join(sub);
    match std::fs::remove_file(&abs) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("delete {}: {e}", abs.display())),
    }
}
