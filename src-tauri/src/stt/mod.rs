// OpenLoaf SaaS realtime ASR 会话编排（V4 通道：`OL-TL-RT-005` / Qwen-Audio-3.1-ASR-Flash-Streaming）。
//
// 2026-09 从 RT-002（Qwen3-ASR-Flash-Realtime）换代：3.1 有真正的即时热词参数，实测
// 同音专名与英文缩写明显更准（docs/proposals/qwen-audio-3.1-asr.md §九）。下文里仍提到
// RT-002 的 `turn_detection` / manual 模式说明是历史背景，RT-005 上游恒按 VAD 切句。
//
// 职责：
// 1. `stt_start`  —— 前端在 recording 态进入时调用；从 openloaf state 拿已登录
//    SaaSClient，调 `client.tools_v4().realtime_asr_llm_ol_tl_rt_002(...)` 打开 WebSocket
//    （SDK 内部自动发 start 帧，把 params 序列化进去）。服务端固定按 16kHz mono pcm16
//    解码，sample rate / channel / encoding 都不需要客户端告知；payload 由 audio
//    callback 重采样到 16k 后送进来。
//    入参 `mode`：
//       "manual" ⇒ vadMode = None（**默认 / 推荐**）。整段录音视为一句话；松手时
//                  send `finish` 才出唯一一个 Final。"按下到松开 = 一次完整对话"。
//                  push-to-talk 听写场景文档明确推荐：模型有完整上下文 → 更准；
//                  不会被 VAD 误切（用户停顿 >500ms 不会丢前文）。
//       "auto"   ⇒ vadMode = ServerVad。服务端按停顿自动切句，多次 Final，客户端
//                  按 sentenceId 累积拼接。仅适合会议字幕 / 直播 / 同传等需要按句
//                  独立 transcript 的无人值守场景。
//    依据：~/.agents/skills/openloaf-saas-sdk/tools/OL-TL-RT-002-realtime-asr-llm.md
//    入参 `vocabulary`：RT-005 即时热词（词 → 权重 1–5 / 50），前端 `buildAsrVocabulary()`
//    拼、Rust 侧 `asr::vocabulary::sanitize` 再兜底。实测热词只在 **Final** 生效，
//    partial 阶段仍可能是同音错字（「金正」→ Final「晶振」），属上游行为。
//    入参 `context`：最近几条听写正文，作为 user 轮次进上游 `payload.input.context`
//    （每条 ≤400 字、最多 5 条）。REALTIME 模式不走 refine（前端 isAiRefineActive 在
//    该模式恒 false），所以这两个是这条链路上仅有的识别偏置入口。BYOK（腾讯 / 阿里）
//    没有等价字段，打 warn 后丢弃。
// 2. `stt_finalize` —— 前端在 hotkey 释放、录音 stop 之后调用。让 worker 调
//    session.finish()，阻塞等最多 FINALIZE_WAIT_MS 拿 Final 事件里的最终文字。
// 3. `stt_cancel` —— Esc / 误触时调用。让 worker 立即退出，不等 Final。
//
// 整句会话（UTTERANCE + SaaS，`OL-TL-RT-007`，2026-12 起）：
// 整句模式以前录完才上传，松手后要等「上传 + 整段识别」。现在录音期间就把音频推给
// RT-007，松手只剩尾句。它只是**加速手段**，录音文件才是底线，所以与 REALTIME 不同：
// - 全程静默：握手失败 / 中途断线 / 余额不足都不弹提示、不动登录态，由随后的文件转写
//   （OL-TL-010）给出结果或真正的错误。
// - 麦克风一停，audio 层就直接调 `finish_utterance` 发 Finish，不等落盘与前端往返。
// - `take_utterance` 只在服务端干净收尾（`client_finish` 且没有悬空 partial）时才采用
//   结果，否则一律报 Incomplete 让调用方回退，绝不拿半截文字充数。
// - 用听写 session_id 认领，历史重试不会误取正在进行的会话。
//
// 线程模型（关键）：
// `RealtimeAsrSession` 内部用 `std::sync::mpsc::Receiver`（!Sync），**不可以 Arc 跨线程
// 共享**——SDK 文档里"send_/recv_ 可在不同线程并发"的说法仅在 mpsc 单消费者
// 约定下成立（实际上 SDK 的背后 worker 线程是唯一消费者）。因此这里采用"session 单
// 所有者"模式：
// - 专用 `openspeech-stt` 线程独占 `RealtimeAsrSession`。
// - 所有外部输入（PCM 帧 / finish / stop）走 `mpsc::Sender<Control>` → worker 在
//   主循环里 try_recv 排空后再 `next_event_timeout(30ms)` 拉服务端事件。
// - audio 回调调 `try_send_audio_pcm16(...)` 丢字节到控制通道——try_lock 失败 /
//   worker 已退出则静默丢帧，不阻塞 audio callback。
//
// 累积策略（防"打断后前面消失"）：
// - Auto 模式服务端 VAD 会切多段 Final。用 BTreeMap<sentence_id, text> 按 id 排序累积，
//   避免乱序导致句序错乱；partial 时拼"已 Final 全部 + 当前句 partial"给 UI。
// - Manual 模式只会拿到一个 sentence_id 的 Final，逻辑上同样兼容。
//
// 生命周期：stt_finalize / stt_cancel / 会话意外断开 → worker 收 Stop 或
// 通道断开 → break 返回 → RealtimeAsrSession 随局部变量 drop → SDK 的 Drop
// 自动发 Close 帧 + join 内部 worker + 关 tungstenite socket。
//
// 坑位：
// - idle 60s 服务端主动关：持续发帧即可续活，hold-to-speak 天然满足。
// - 余额不足：先 `credits{warning:"low_balance"}` 再 `closed{reason:"insufficient_credits"}`。
// - 401：realtime 自身的 WebSocket 握手不接 401 重试；改成 stt_start 进 blocking 前
//   先调 OpenLoafState::ensure_access_token_fresh —— JWT exp ≤ 30s 才主动用
//   refresh_token 续期，握手时一定拿到的是新鲜 access_token。续期失败 → 走
//   handle_session_expired 等价 REST 的 refresh-fail 清场路径。

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use openloaf_saas::v4_tools::{
    RealtimeAsrLlmOlTlRt002Lang, RealtimeAsrOlTlRt005ContextMessage, RealtimeAsrOlTlRt005Lang,
    RealtimeAsrOlTlRt005Params, RealtimeAsrOlTlRt007Params,
};
use serde::Serialize;
use serde_json::json;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, Runtime};

use crate::asr::aliyun::realtime_session::{
    AliyunRealtimeSession, ConnectParams as AliyunConnectParams,
};
use crate::asr::backends::aliyun::AliyunRealtimeBackend;
use crate::asr::backends::local::LocalRealtimeBackend;
use crate::asr::backends::saas::SaasRealtimeBackend;
use crate::asr::backends::tencent::TencentRealtimeBackend;
use crate::asr::byok::{
    DictationBackend, DictationModality, ERR_BYOK_NOT_IMPLEMENTED, ProviderRef, dispatch,
    provider_kind_str,
};
use crate::asr::realtime_backend::{RealtimeAsrBackend, RealtimeBackendEvent};
use crate::asr::tencent::realtime_session::{ConnectParams, TencentRealtimeSession};
use crate::openloaf::{RefreshOutcome, SharedOpenLoaf, handle_session_expired};

/// 业务路径稳定错误码：前端按这个串路由（弹登录框 / cancel 录音），不要改文案。
const ERR_UNAUTHORIZED: &str = "unauthorized";
const ERR_NOT_AUTHENTICATED: &str = "not authenticated";
/// SaaS 不可达（网络断开 / 服务器宕机 / 5xx）。**保留登录态**，不弹登录框。
const ERR_NETWORK_UNAVAILABLE: &str = "network_unavailable";

fn is_unauthorized(msg: &str) -> bool {
    msg.contains("401") || msg.contains("Unauthorized") || msg.contains("unauthorized")
}

const EVENT_PARTIAL: &str = "openspeech://asr-partial";
const EVENT_FINAL: &str = "openspeech://asr-final";
const EVENT_ERROR: &str = "openspeech://asr-error";
const EVENT_CLOSED: &str = "openspeech://asr-closed";
const EVENT_CREDITS: &str = "openspeech://asr-credits";
// 服务端 WS 握手成功后会发 Ready，携带本次会话的 sessionId。前端把它当作
// 后续 refine 调用 task_id 透传，关联 ASR/Realtime 与口语优化两侧日志。
const EVENT_READY: &str = "openspeech://stt-ready";
// dispatch 完成后立即广播本次会话最终落到了哪条通道。前端写 history 时直接
// 拿 providerKind，不再凭 dictation 设置反推。
const EVENT_PROVIDER_RESOLVED: &str = "openspeech://stt-provider-resolved";
// 自定义 provider 没配齐时悄悄回退到 SaaS，前端弹一次性 toast 解释原因。
const EVENT_DICTATION_FALLBACK: &str = "openspeech://dictation-fallback";

/// send_finish 后等 Final 的最长时间。服务端典型 < 500ms，3s 能兜住抖动；
/// 超时走空串，前端自行决定是否把 history 标 failed。
const FINALIZE_WAIT_MS: u64 = 3000;
/// 本地模型的收尾上限：尾句解码在本机，不存在网络丢包；低配机器解码可能落后于实时，
/// 3s 截断会丢尾句。有 EndOfStream 提前返回兜着，正常情况远用不到这么久。
const LOCAL_FINALIZE_WAIT_MS: u64 = 30_000;

/// 整句会话从 Finish 发出到服务端收尾的等待上限，超过就回退文件转写。
/// 太长会把「流卡住」变成用户多等，太短会白白放弃快出来的结果、再付一次文件转写。
const UTTERANCE_WAIT: Duration = Duration::from_millis(2500);
/// 服务端在「收到 Finish 且上游定稿完毕」时给的关闭原因；其它原因都意味着尾句可能没到。
const CLOSE_CLIENT_FINISH: &str = "client_finish";

/// RT-005 `context` 上游限制：每个角色最多 5 条，每轮 ≤400 字（SaaS 按官方文档收口）。
const REALTIME_CONTEXT_MAX_TURNS: usize = 5;
const REALTIME_CONTEXT_MAX_TURN_CHARS: usize = 400;
/// worker 每轮 next_event_timeout 的超时。太短空转多，太长 stop 响应迟。
const EVENT_POLL_MS: u64 = 30;
/// 容忍连续 decode error 次数：超过则认定协议崩坏退出。
/// 服务端偶发某字段为 null（典型 60s 心跳的 credits 事件 `consumed_seconds` /
/// `remaining_credits` 是 f64 无 Option，端上偶发 null 解码失败）属于单条坏消息，
/// SDK 那条消息已被 ws.read 消费，下次循环读下一条即可恢复；持续解码失败才视为
/// 真协议崩坏。
const MAX_CONSECUTIVE_DECODE_ERRORS: u32 = 5;

/// worker 主循环里消费的控制消息。音频数据、finish、停止都走这一个通道，
/// 保证顺序与 session 独占性——worker 先排空通道再 next_event。
enum Control {
    Audio(Vec<u8>),
    Finish,
    Stop,
}

/// worker 写、finalize / take_utterance 读的识别进度。
#[derive(Clone, Default)]
struct Progress {
    /// sentence_id → 该句最终文字。BTreeMap 保证按 sentenceId 顺序拼接，
    /// 即便 Final 事件乱序到达也不会影响最终拼接顺序。
    final_segments: Arc<Mutex<BTreeMap<i64, String>>>,
    /// 已收到的 Final 段总数；finalize 用它判断"段是否还在增长"做尾部等待。
    final_count: Arc<AtomicI64>,
    /// 最新一句只有 partial、还没等到 Final。
    tail_open: Arc<AtomicBool>,
    /// 服务端 Closed 帧给的本次会话累计 credits（SaaS 路径才有；BYOK / 未到 Closed = None）。
    /// worker 收到 Closed 时写入；finalize 在 worker join 之后读出来一并返回。
    total_credits: Arc<Mutex<Option<f64>>>,
    /// worker 因服务端/引擎收尾（EndOfStream / Closed / Error）退出：此时所有 Final 已入
    /// final_segments，finalize 可立即返回，不必等尾包窗口。
    stream_ended: Arc<AtomicBool>,
    /// 服务端 Closed 帧的 reason。
    close_reason: Arc<Mutex<Option<String>>>,
}

impl Progress {
    fn text(&self) -> String {
        self.final_segments
            .lock()
            .map(|g| merge_segments(&g))
            .unwrap_or_default()
    }

    /// 没等到 Closed（超时 / 断线 / BYOK）时为 0。
    fn credits(&self) -> f64 {
        self.total_credits
            .lock()
            .ok()
            .and_then(|g| *g)
            .unwrap_or(0.0)
    }
}

/// 整句会话的附加状态。
struct Utterance {
    session_id: String,
    /// 麦克风停止、Finish 已发出的时刻。
    finish_at: Option<Instant>,
}

struct SessionState {
    ctrl_tx: mpsc::Sender<Control>,
    worker: Option<JoinHandle<()>>,
    stop_signal: Arc<AtomicBool>,
    progress: Progress,
    finalize_wait_ms: u64,
    /// Some = 整句会话，只能由 take_utterance 认领。
    utterance: Option<Utterance>,
}

fn slot() -> &'static Mutex<Option<SessionState>> {
    static S: OnceLock<Mutex<Option<SessionState>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(None))
}

/// 预录缓冲上限：16kHz mono pcm16 约 30s。正常只需兜住 stt_start 迟到的几秒；
/// 会话一直没建起来（断网等）时缓冲会涨到上限，超出的直接丢。
const PREROLL_MAX_BYTES: usize = 16_000 * 2 * 30;

#[derive(Default)]
struct Preroll {
    chunks: VecDeque<Vec<u8>>,
    bytes: usize,
    /// 已经丢过帧：补发出去的音频中间有缺口。
    overflowed: bool,
}

/// 听写采集已开、实时会话还没进 slot 期间的 PCM 暂存。
///
/// 为什么需要：cpal 在 hotkey 按下当帧就由 Rust 打开，但 stt_start 由主窗 webview
/// 收到 dictation/started 后才调；主窗隐藏时被 WKWebView 节流，这一来回实测 1–5s。
/// 这段音频以前直接丢，用户表现是「只见波形不出字，开头几个字丢了」。
/// None = 未启用（非听写采集期间，帧照旧直接丢）。
fn preroll() -> &'static Mutex<Option<Preroll>> {
    static P: OnceLock<Mutex<Option<Preroll>>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(None))
}

/// 听写采集打开前调：清空并启用预录缓冲。
pub(crate) fn preroll_arm() {
    if let Ok(mut p) = preroll().lock() {
        *p = Some(Preroll::default());
    }
}

/// 听写采集结束（落盘 / 丢弃）时调：关闭并清空预录缓冲。
pub(crate) fn preroll_disarm() {
    if let Ok(mut p) = preroll().lock() {
        *p = None;
    }
}

/// 缓冲未启用或已满时丢帧。
fn preroll_push(bytes: Vec<u8>) {
    let Ok(mut p) = preroll().lock() else {
        return;
    };
    let Some(p) = p.as_mut() else {
        return;
    };
    if p.bytes + bytes.len() > PREROLL_MAX_BYTES {
        p.overflowed = true;
        return;
    }
    p.bytes += bytes.len();
    p.chunks.push_back(bytes);
}

fn preroll_overflowed() -> bool {
    preroll()
        .lock()
        .is_ok_and(|p| p.as_ref().is_some_and(|p| p.overflowed))
}

/// 把预录缓冲按顺序补发给会话。缓冲保持启用（只清空）：之后若 slot try_lock 失败，
/// 帧还能暂存，下一帧再补发，不打乱顺序。
fn preroll_flush(tx: &mpsc::Sender<Control>) {
    let Ok(mut p) = preroll().lock() else {
        return;
    };
    let Some(p) = p.as_mut() else {
        return;
    };
    if p.chunks.is_empty() {
        return;
    }
    let n = p.chunks.len();
    let bytes = std::mem::take(&mut p.bytes);
    for chunk in p.chunks.drain(..) {
        let _ = tx.send(Control::Audio(chunk));
    }
    log::info!(
        "[stt] preroll flushed {n} chunks ({} ms) into session",
        bytes / (2 * 16)
    );
}

/// 供 audio 回调调：若有激活 session 就把 PCM16 LE bytes 入队（先补发预录缓冲）。
/// 无 session 或 try_lock 失败（stt_start/finalize 正在改 slot）时进预录缓冲；
/// 缓冲未启用则丢帧。不阻塞 audio callback。
pub fn try_send_audio_pcm16(bytes: Vec<u8>) {
    let Ok(guard) = slot().try_lock() else {
        preroll_push(bytes);
        return;
    };
    match guard.as_ref() {
        Some(s) => {
            preroll_flush(&s.ctrl_tx);
            let _ = s.ctrl_tx.send(Control::Audio(bytes));
        }
        None => preroll_push(bytes),
    }
}

#[derive(Debug, Clone, Serialize)]
struct ErrorPayload {
    code: String,
    message: String,
}

pub fn close_if_active() {
    let state = slot().lock().ok().and_then(|mut g| g.take());
    if let Some(mut state) = state {
        state.stop_signal.store(true, Ordering::Relaxed);
        let _ = state.ctrl_tx.send(Control::Stop);
        if let Some(h) = state.worker.take() {
            let _ = h.join();
        }
    }
}

fn parse_language(lang: Option<&str>) -> RealtimeAsrLlmOlTlRt002Lang {
    match lang.map(|s| s.trim().to_ascii_lowercase()) {
        Some(ref s) if s == "auto" || s.is_empty() => RealtimeAsrLlmOlTlRt002Lang::Auto,
        Some(ref s) if s == "zh" || s == "zh-cn" || s == "zh-tw" => RealtimeAsrLlmOlTlRt002Lang::Zh,
        Some(ref s) if s == "en" || s.starts_with("en-") => RealtimeAsrLlmOlTlRt002Lang::En,
        Some(ref s) if s == "ja" => RealtimeAsrLlmOlTlRt002Lang::Ja,
        Some(ref s) if s == "ko" => RealtimeAsrLlmOlTlRt002Lang::Ko,
        Some(ref s) if s == "yue" => RealtimeAsrLlmOlTlRt002Lang::Yue,
        _ => RealtimeAsrLlmOlTlRt002Lang::Auto,
    }
}

// 0.3.13 起 RT-002 改成 OpenAI Realtime 嵌套结构：language 走
// `input_audio_transcription`，VAD 走 `turn_detection`。manual 模式不再有
// 独立的 `VadMode::None` 枚举值；本端通过 `turn_detection: None` + 主动发
// finish 帧来达到"按下到松开 = 一句话"的效果。
fn parse_use_server_vad(mode: Option<&str>) -> bool {
    matches!(
        mode.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("auto") | Some("server_vad") | Some("server-vad")
    )
}

/// async + spawn_blocking：stt_start 内部 `close_if_active()` 会 join 上一轮
/// worker，最坏可等一整个 next_event_timeout（30ms）+ SDK Drop 发 Close 帧 +
/// 关 socket 的几十 ms。同步 command 会占用 Tauri 命令线程池的一个 worker。
#[tauri::command]
pub async fn stt_start<R: Runtime>(
    app: AppHandle<R>,
    lang: Option<String>,
    mode: Option<String>,
    provider: Option<ProviderRef>,
    vocabulary: Option<BTreeMap<String, u8>>,
    context: Option<Vec<String>>,
    // 有值 = 为这个听写会话开整句会话（见文件头），失败静默、由调用方回退文件转写。
    utterance_session_id: Option<String>,
) -> Result<(), String> {
    let quiet = utterance_session_id.is_some();
    log::info!(
        "[stt] stt_start request utterance={quiet} lang={:?} mode={:?} provider_mode={:?} vocabulary_words={:?} context_turns={:?}",
        lang,
        mode,
        provider.as_ref().map(|p| format!("{:?}", p.mode)),
        vocabulary.as_ref().map(BTreeMap::len),
        context.as_ref().map(Vec::len)
    );

    // BYOK 路由：custom 模式先在前置 dispatch，避开 SaaS 鉴权流程
    // （PR-4 / PR-6 实现 Custom 路径前直接返回 not_implemented）。
    let saas_default = || ProviderRef {
        mode: crate::asr::byok::ProviderMode::Saas,
        active_custom_provider_id: None,
        custom_provider_vendor: None,
        tencent_app_id: None,
        tencent_region: None,
        tencent_cos_bucket: None,
        custom_provider_name: None,
        local_model_id: None,
    };
    let provider_ref = provider.unwrap_or_else(saas_default);
    let backend = match dispatch(&provider_ref, DictationModality::Realtime) {
        Ok(b) => b,
        // 整句会话只服务 SaaS；自定义供应商没配齐的提示由文件转写那一路给。
        Err(e) if quiet => return Err(e.code().to_string()),
        Err(e) if e.should_fallback_to_saas() => {
            log::warn!(
                "[stt] backend dispatch fallback to SaaS: {e} (custom provider not configured)"
            );
            let _ = app.emit(
                EVENT_DICTATION_FALLBACK,
                serde_json::json!({ "reason": "provider_not_configured" }),
            );
            dispatch(&saas_default(), DictationModality::Realtime).map_err(|e2| {
                log::warn!("[stt] saas fallback dispatch failed: {e2}");
                e2.code().to_string()
            })?
        }
        Err(e) => {
            log::warn!("[stt] backend dispatch failed: {e}");
            return Err(e.code().to_string());
        }
    };
    let resolved_kind = provider_kind_str(&backend);
    log::info!("[stt] dispatch → provider_kind={resolved_kind} mode={mode:?}");
    if quiet {
        if !matches!(&backend, DictationBackend::SaasRealtime) {
            return Err(ERR_BYOK_NOT_IMPLEMENTED.to_string());
        }
    } else {
        // 整句会话最终走流还是走文件要到收尾才知道，由转写结果里的 provider_kind 说明。
        let _ = app.emit(EVENT_PROVIDER_RESOLVED, resolved_kind);
    }

    // SaaS realtime 走 OpenLoaf JWT 续期路径；BYOK realtime 自带凭证，没有 401 概念。
    let needs_saas_token = matches!(&backend, DictationBackend::SaasRealtime);

    match &backend {
        DictationBackend::SaasRealtime
        | DictationBackend::TencentRealtime { .. }
        | DictationBackend::AliyunRealtime { .. }
        | DictationBackend::LocalRealtime { .. } => {}
        // dispatch(Realtime) 不会返回 *File，但保险起见兜一手。
        other => {
            log::error!("[stt] dispatch returned unexpected backend for realtime: {other:?}");
            return Err(ERR_BYOK_NOT_IMPLEMENTED.to_string());
        }
    }

    // SaaS realtime 不走 call_authed，握手 401 服务端就会直接断。这里先按 JWT exp
    // 做新鲜度检查，临近过期（≤30s）就立刻用 refresh_token 续期；续期失败等价
    // REST 链路里 refresh-fail 的清场（handle_session_expired），让前端弹登录框。
    // BYOK 路径自带 SecretId/SecretKey，跳过这步。
    if needs_saas_token {
        let ol = app.state::<SharedOpenLoaf>();
        match ol.ensure_access_token_fresh().await {
            RefreshOutcome::Refreshed => {}
            RefreshOutcome::AuthLost => {
                log::warn!("[stt] stt_start aborted: refresh rejected by server (auth-lost)");
                if !quiet {
                    handle_session_expired(&app, &ol);
                }
                return Err(ERR_NOT_AUTHENTICATED.to_string());
            }
            RefreshOutcome::Network => {
                log::warn!("[stt] stt_start aborted: refresh hit network/5xx; keeping session");
                return Err(ERR_NETWORK_UNAVAILABLE.to_string());
            }
        }
    }

    tauri::async_runtime::spawn_blocking(move || {
        stt_start_impl(
            app,
            lang,
            mode,
            backend,
            vocabulary,
            context,
            utterance_session_id,
        )
    })
    .await
    .map_err(|e| format!("stt_start join: {e}"))?
    .map_err(|e| {
        log::warn!("[stt] start failed: {e}");
        e
    })
}

/// BYOK 实时通道（腾讯 / 阿里直连）没有等价的热词 / 上下文字段，静默丢会让"词典明明配了
/// 却不生效"变成无声失败，所以这里显式打一条 warn。
fn warn_bias_ignored(
    vocabulary: &Option<BTreeMap<String, u8>>,
    context: &Option<Vec<String>>,
    vendor: &str,
) {
    let words = vocabulary.as_ref().map_or(0, BTreeMap::len);
    let turns = context.as_ref().map_or(0, Vec::len);
    if words > 0 || turns > 0 {
        log::warn!(
            "[stt] {vendor} realtime ignores vocabulary/context (words={words} turns={turns})"
        );
    }
}

/// 历史正文 → RT-005 的 user 轮次。超 400 字的条目**整条丢弃**不截断（截半句的上下文
/// 会误导上游补全），最多保留最近 5 条。
fn build_rt005_context(
    context: Option<Vec<String>>,
) -> Option<Vec<RealtimeAsrOlTlRt005ContextMessage>> {
    let turns: Vec<String> = context?
        .into_iter()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty() && t.chars().count() <= REALTIME_CONTEXT_MAX_TURN_CHARS)
        .collect();
    // 前端按时间正序给（旧 → 新），超额时保留最新的几条。
    let skip = turns.len().saturating_sub(REALTIME_CONTEXT_MAX_TURNS);
    let msgs: Vec<_> = turns
        .into_iter()
        .skip(skip)
        .map(RealtimeAsrOlTlRt005ContextMessage::user)
        .collect();
    if msgs.is_empty() { None } else { Some(msgs) }
}

/// 内部统一用 RT-002 的语种枚举（腾讯 / 阿里 BYOK 也在用），这里映射成 RT-005 的
/// language_hints；auto 不传，让上游自己判定。
fn rt005_language_hints(
    lang: RealtimeAsrLlmOlTlRt002Lang,
) -> Option<Vec<RealtimeAsrOlTlRt005Lang>> {
    let hint = match lang {
        RealtimeAsrLlmOlTlRt002Lang::Zh => RealtimeAsrOlTlRt005Lang::Zh,
        RealtimeAsrLlmOlTlRt002Lang::En => RealtimeAsrOlTlRt005Lang::En,
        RealtimeAsrLlmOlTlRt002Lang::Ja => RealtimeAsrOlTlRt005Lang::Ja,
        RealtimeAsrLlmOlTlRt002Lang::Ko => RealtimeAsrOlTlRt005Lang::Ko,
        RealtimeAsrLlmOlTlRt002Lang::Yue => RealtimeAsrOlTlRt005Lang::Yue,
        _ => return None,
    };
    Some(vec![hint])
}

/// 整句会话（RT-007）的连接参数。`disfluency_removal_enabled` 不开：口水词交给后面的
/// AI 整理，关掉整理的用户要的就是原话。
fn rt007_params(
    lang: RealtimeAsrLlmOlTlRt002Lang,
    vocabulary: Option<BTreeMap<String, u8>>,
    context: Option<Vec<String>>,
) -> RealtimeAsrOlTlRt007Params {
    let hint = match aliyun_lang_code(lang) {
        "auto" => None,
        code => Some(vec![code.to_string()]),
    };
    RealtimeAsrOlTlRt007Params {
        language_hints: hint,
        vocabulary: crate::asr::vocabulary::sanitize(vocabulary),
        context: build_rt005_context(context),
        // 上游默认只给定稿；悬浮条要边说边显示文字，必须显式打开。
        intermediate_result_enabled: Some(true),
        ..Default::default()
    }
}

fn stt_start_impl<R: Runtime>(
    app: AppHandle<R>,
    lang: Option<String>,
    mode: Option<String>,
    backend: DictationBackend,
    vocabulary: Option<BTreeMap<String, u8>>,
    context: Option<Vec<String>>,
    utterance_session_id: Option<String>,
) -> Result<(), String> {
    let quiet = utterance_session_id.is_some();
    // 兜底校验"stream 是否在跑"。新版 audio_level_start 已同步等到 stream_info
    // 写入才返回，理论上这里第一次读就有值；保留短自旋是为了覆盖：
    //   - 老版本前端绕过 await 直接调 stt_start
    //   - 切换设备瞬间（旧 stream 已 drop，新 stream 还差几 ms 写入）
    // 总等待上限 200ms，对用户无感知。SaaS / 腾讯实时 ASR 都按 16kHz mono pcm16 接。
    let stream_ready = (0..10).any(|i| {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        crate::audio::current_stream_info().is_some()
    });
    if !stream_ready {
        log::warn!("[stt] stt_start aborted: audio stream not running (start mic first)");
        return Err("audio stream not running; start mic first".to_string());
    }

    // 保险：旧 session 没清干净（上一次 finalize 崩了等）先兜底关。
    close_if_active();

    let language = parse_language(lang.as_deref());
    let use_server_vad = parse_use_server_vad(mode.as_deref());
    let finalize_wait_ms = match &backend {
        DictationBackend::LocalRealtime { .. } => LOCAL_FINALIZE_WAIT_MS,
        _ => FINALIZE_WAIT_MS,
    };

    let backend_box: Box<dyn RealtimeAsrBackend> = match backend {
        DictationBackend::SaasRealtime => {
            let ol = app.state::<SharedOpenLoaf>();
            let client = ol.authenticated_client().ok_or_else(|| {
                log::warn!(
                    "[stt] stt_start aborted: authenticated_client() = None (not logged in)"
                );
                if !quiet {
                    handle_session_expired(&app, &ol);
                }
                ERR_NOT_AUTHENTICATED.to_string()
            })?;

            // RT-005 / RT-007 上游恒按 VAD 切句，没有 RT-002 那种关 VAD 的开关；manual 请求
            // 只记日志，多段 Final 由 worker 按 sentence_id 累积，行为与 auto 一致。
            if !use_server_vad {
                log::info!("[stt] manual mode requested; SaaS realtime always segments by VAD");
            }
            let tools = client.tools_v4();
            let connect_started = Instant::now();
            let (variant, connected) = if quiet {
                let params = rt007_params(language, vocabulary, context);
                ("OL-TL-RT-007", tools.realtime_asr_ol_tl_rt_007(&params))
            } else {
                let params = RealtimeAsrOlTlRt005Params {
                    language_hints: rt005_language_hints(language),
                    vocabulary: crate::asr::vocabulary::sanitize(vocabulary),
                    context: build_rt005_context(context),
                    ..Default::default()
                };
                ("OL-TL-RT-005", tools.realtime_asr_ol_tl_rt_005(&params))
            };
            let sess = connected.map_err(|e| {
                let raw = e.to_string();
                if quiet {
                    log::warn!("[stt] utterance stream connect failed: {raw}");
                    return format!("realtime connect: {e}");
                }
                // realtime 不走 call_authed，401 由 WebSocket 握手返回，需要这里兜
                // 一次清场 + 广播，等价于 REST 的自动 refresh-fail 路径。
                if is_unauthorized(&raw) {
                    log::warn!("[stt] realtime connect 401, treating as session expired: {raw}");
                    handle_session_expired(&app, &ol);
                    ERR_UNAUTHORIZED.to_string()
                } else {
                    log::error!("[stt] realtime connect failed: {raw}");
                    format!("realtime connect: {e}")
                }
            })?;
            log::info!(
                "[stt] session started (variant={variant} lang={language:?} server_vad={use_server_vad} connect_ms={})",
                connect_started.elapsed().as_millis()
            );
            Box::new(SaasRealtimeBackend::new(sess))
        }
        DictationBackend::TencentRealtime {
            app_id,
            region,
            secret_id,
            secret_key,
            name,
        } => {
            warn_bias_ignored(&vocabulary, &context, "tencent");
            // 腾讯实时引擎按"language hint"挑：用户选的语言优先走对应模型；auto 路径
            // 落 `16k_zh`（腾讯文档枚举里最保守的合法值）——日语/韩语等非中英用户应
            // 在前端选具体 language。
            let engine_model_type = engine_for_tencent(language);
            log::debug!(
                "[stt] tencent realtime params name={name} app_id={app_id} region={region} engine={engine_model_type} sample_rate=16000 lang={language:?}"
            );
            let sess = TencentRealtimeSession::connect(ConnectParams {
                app_id: &app_id,
                secret_id: &secret_id,
                secret_key: &secret_key,
                _region: &region,
                sample_rate: 16000,
                engine_model_type,
            })
            .map_err(|e| {
                log::error!("[stt] tencent realtime connect failed: {e}");
                format!("realtime connect: {e}")
            })?;
            log::info!(
                "[stt] session started (vendor=tencent name={} engine={} app_id={})",
                name,
                engine_model_type,
                app_id
            );
            Box::new(TencentRealtimeBackend::new(sess))
        }
        DictationBackend::AliyunRealtime { api_key, name } => {
            warn_bias_ignored(&vocabulary, &context, "aliyun");
            let lang_str = aliyun_lang_code(language);
            log::debug!(
                "[stt] aliyun realtime params name={name} language={lang_str} sample_rate=16000 server_vad={use_server_vad}"
            );
            let sess = AliyunRealtimeSession::connect(AliyunConnectParams {
                api_key: &api_key,
                language: lang_str,
                sample_rate: 16000,
                use_server_vad,
            })
            .map_err(|e| {
                let raw = e.to_string();
                if is_unauthorized(&raw) {
                    log::warn!("[stt] aliyun realtime 401: {raw}");
                    "unauthenticated_byok".to_string()
                } else {
                    log::error!("[stt] aliyun realtime connect failed: {raw}");
                    format!("realtime connect: {e}")
                }
            })?;
            log::info!(
                "[stt] session started (vendor=aliyun name={} lang={} server_vad={})",
                name,
                lang_str,
                use_server_vad
            );
            Box::new(AliyunRealtimeBackend::new(sess))
        }
        DictationBackend::LocalRealtime { model_id } => {
            // 本地引擎吃热词；对话上下文没有对应输入，不传。
            let vocabulary = crate::asr::vocabulary::sanitize(vocabulary).unwrap_or_default();
            // 未安装同步快速失败；拉起推理子进程 + 加载（命中常驻即时，冷启动约 1.5s）放进会话 worker，
            // 会话先进 slot 收音频，见 asr/backends/local.rs 顶部说明。
            crate::local_asr::engine::check_installed(&app, &model_id).map_err(|e| {
                log::warn!("[stt] local engine unavailable: {e}");
                e.code().to_string()
            })?;
            log::info!("[stt] session started (vendor=local model={model_id} lang={language:?})");
            let load_app = app.clone();
            Box::new(LocalRealtimeBackend::new(Box::new(move || {
                crate::local_asr::host::HostSession::open(&load_app, &model_id, vocabulary)
                    .map(|s| Box::new(s) as Box<dyn crate::local_asr::host::StreamSession>)
            }))?)
        }
        // dispatch 已经把 *File 拒掉，但保留分支保 trait 兜底。
        other => {
            log::error!("[stt] unexpected backend in start_impl: {other:?}");
            return Err(ERR_BYOK_NOT_IMPLEMENTED.to_string());
        }
    };

    let (ctrl_tx, ctrl_rx) = mpsc::channel::<Control>();
    let stop_signal = Arc::new(AtomicBool::new(false));
    let progress = Progress::default();

    let stop_worker = stop_signal.clone();
    let progress_worker = progress.clone();
    let app_worker = app.clone();

    let worker = thread::Builder::new()
        .name("openspeech-stt".into())
        .spawn(move || {
            run_worker(
                app_worker,
                backend_box,
                ctrl_rx,
                stop_worker,
                progress_worker,
                quiet,
            )
        })
        .map_err(|e| format!("spawn stt worker: {e}"))?;

    let mut guard = slot().lock().map_err(|e| e.to_string())?;
    // 整句会话连上时录音可能已经结束、甚至换了下一次：此时预录音频已清空，装进去既没有
    // 完整音频，还会顶掉别人的会话。早退即 drop ctrl_tx，worker 自行收尾。
    if let Some(id) = &utterance_session_id
        && (!crate::audio::owns_dictation_capture(id) || preroll_overflowed())
    {
        return Err("utterance stream came up too late".to_string());
    }
    // 持 slot 锁补发：此间音频回调 try_lock 失败只会往缓冲尾部追加，顺序不乱。
    // 不等下一帧再补，是为了短按松手时 finalize 抢在下一帧前也不漏开头。
    preroll_flush(&ctrl_tx);
    *guard = Some(SessionState {
        ctrl_tx,
        worker: Some(worker),
        stop_signal,
        progress,
        finalize_wait_ms,
        utterance: utterance_session_id.map(|session_id| Utterance {
            session_id,
            finish_at: None,
        }),
    });
    Ok(())
}

/// 把 SDK lang 枚举映射到 DashScope `language` 字段（auto / zh / en / ja / ko / yue）。
fn aliyun_lang_code(lang: RealtimeAsrLlmOlTlRt002Lang) -> &'static str {
    match lang {
        RealtimeAsrLlmOlTlRt002Lang::Zh => "zh",
        RealtimeAsrLlmOlTlRt002Lang::En => "en",
        RealtimeAsrLlmOlTlRt002Lang::Ja => "ja",
        RealtimeAsrLlmOlTlRt002Lang::Ko => "ko",
        RealtimeAsrLlmOlTlRt002Lang::Yue => "yue",
        _ => "auto",
    }
}

/// 把 SDK lang 枚举映射到腾讯 `engine_model_type`。BYOK 不走 SaaS 大模型，
/// 用腾讯文档列出的标准引擎名；中文走 `16k_zh`，多语言走 `16k_multi_lang`。
fn engine_for_tencent(lang: RealtimeAsrLlmOlTlRt002Lang) -> &'static str {
    match lang {
        RealtimeAsrLlmOlTlRt002Lang::Zh => "16k_zh",
        RealtimeAsrLlmOlTlRt002Lang::En => "16k_en",
        RealtimeAsrLlmOlTlRt002Lang::Ja => "16k_ja",
        RealtimeAsrLlmOlTlRt002Lang::Ko => "16k_ko",
        RealtimeAsrLlmOlTlRt002Lang::Yue => "16k_yue",
        // Auto + 兜底：腾讯 engine_model_type 不支持 16k_zh_en，落最保守的 16k_zh，
        // 避免握手 InvalidParameterValue。
        _ => "16k_zh",
    }
}

/// `quiet`：整句会话。识别文字照常推给界面，但失败 / 关闭不通知前端——前端会据此中止
/// 录音，而整句会话断了只需要回退文件转写。
fn run_worker<R: Runtime>(
    app: AppHandle<R>,
    mut sess: Box<dyn RealtimeAsrBackend>,
    ctrl_rx: mpsc::Receiver<Control>,
    stop: Arc<AtomicBool>,
    progress: Progress,
    quiet: bool,
) {
    // 退出原因：用于决定是否要给前端发 worker_dead 信号。
    // - Stop:        Control::Stop / stop_signal / 通道断开 —— 是上层主动收尾，
    //                finalize/cancel 流程会自己驱动 UI；不发额外信号。
    // - ServerEnd:   handle_event 返回 true（收到 Closed/Error）—— 已经在
    //                handle_event 里 emit 过 EVENT_CLOSED/ERROR，不再重复。
    // - WorkerDead:  非 Stop 路径下 worker 自己决定退出（连续 decode 错误 / 网络断）——
    //                需要主动 emit 兜底事件，让前端立即停录音 + 切 error，避免出现
    //                "音频还在录但 STT 已死，松手 finalize 才发现 segs=0"。
    enum ExitReason {
        Stop,
        ServerEnd,
        WorkerDead(&'static str),
    }

    let mut consecutive_decode_errs: u32 = 0;
    let mut finished = false;
    let exit_reason: ExitReason = 'outer: loop {
        if stop.load(Ordering::Relaxed) {
            break 'outer ExitReason::Stop;
        }

        // 1) 排空控制通道（非阻塞）：音频帧直接转发、finish/stop 改 session 状态 / 退出。
        let ctrl_exit = loop {
            match ctrl_rx.try_recv() {
                // 麦克风可能还被会议 / 试音占着，Finish 之后的帧不属于这段话。
                Ok(Control::Audio(_)) if finished => {}
                Ok(Control::Audio(bytes)) => {
                    if let Err(e) = sess.send_audio(bytes) {
                        log::debug!("[stt] send_audio: {e}");
                        // SDK 断线后收事件只会一直返回空，发送失败才是可靠信号。整句会话
                        // 有文件转写兜底，早点认定断线，松手时就不用白等到超时。
                        if quiet {
                            break Some(ExitReason::WorkerDead("send failed"));
                        }
                    }
                }
                Ok(Control::Finish) => {
                    finished = true;
                    if let Err(e) = sess.finish() {
                        log::warn!("[stt] finish: {e}");
                    }
                }
                Ok(Control::Stop) => break Some(ExitReason::Stop),
                Err(mpsc::TryRecvError::Empty) => break None,
                Err(mpsc::TryRecvError::Disconnected) => break Some(ExitReason::Stop),
            }
        };
        if let Some(r) = ctrl_exit {
            break 'outer r;
        }

        // 2) 拉服务端事件（短超时让控制通道 / stop_signal 及时响应）。
        let ev = sess.next_event_timeout(Duration::from_millis(EVENT_POLL_MS));
        match ev {
            RealtimeBackendEvent::Idle => {}
            RealtimeBackendEvent::DecodeRecoverable(msg) => {
                consecutive_decode_errs += 1;
                log::warn!(
                    "[stt] decode error (skipping, {consecutive_decode_errs}/{MAX_CONSECUTIVE_DECODE_ERRORS}): {msg}"
                );
                if consecutive_decode_errs >= MAX_CONSECUTIVE_DECODE_ERRORS {
                    break 'outer ExitReason::WorkerDead("decode_errors");
                }
            }
            RealtimeBackendEvent::NetworkExit(msg) => {
                log::info!("[stt] worker exit on network: {msg}");
                break 'outer ExitReason::WorkerDead("network");
            }
            other => {
                consecutive_decode_errs = 0;
                if handle_event(&app, other, &progress, quiet) {
                    break 'outer ExitReason::ServerEnd;
                }
            }
        }
    };

    // sess 随局部变量 drop → RealtimeAsrSession::drop 发 Close 帧 + 关 socket。
    log::info!("[stt] worker loop ended");
    if matches!(exit_reason, ExitReason::ServerEnd) {
        progress.stream_ended.store(true, Ordering::Release);
    }

    if let ExitReason::WorkerDead(reason) = exit_reason
        && !quiet
    {
        // 前端 asr-closed 的 reason="worker_dead" 分支会立刻 stopMic + 切 error。
        // detail 字段透传给可观察性，前端不依赖它做路由。
        let _ = app.emit(
            EVENT_CLOSED,
            json!({
                "reason": "worker_dead",
                "detail": reason,
                "totalCredits": serde_json::Value::Null,
            }),
        );
    }
}

fn merge_segments(map: &BTreeMap<i64, String>) -> String {
    let mut out = String::new();
    for v in map.values() {
        out.push_str(v);
    }
    crate::text_normalize::normalize_asr_punctuation(&out)
}

fn handle_event<R: Runtime>(
    app: &AppHandle<R>,
    ev: RealtimeBackendEvent,
    progress: &Progress,
    quiet: bool,
) -> bool {
    match ev {
        RealtimeBackendEvent::Ready { session_id } => {
            log::info!(
                "[stt] realtime Ready (WS handshake complete, server ready to ingest audio) session_id={session_id:?}"
            );
            if !quiet {
                let _ = app.emit(
                    EVENT_READY,
                    json!({ "sessionId": session_id.unwrap_or_default() }),
                );
            }
        }
        RealtimeBackendEvent::Partial { sentence_id, text } => {
            // partial 只反映「当前 sentence_id 这一句」从开口到现在的累积，前面已 Final
            // 的句子不会再回放。给 UI 一个连贯的 liveTranscript：把所有 Final 段（按
            // sentenceId 顺序）+ 当前 partial 拼起来；当前 partial 必须排除已经 Final
            // 的同 sentence_id（极少数乱序场景下保护不回退）。
            let combined = if let Ok(g) = progress.final_segments.lock() {
                if !text.is_empty() && !g.contains_key(&sentence_id) {
                    progress.tail_open.store(true, Ordering::Relaxed);
                }
                if g.is_empty() && !worth_showing(&text) {
                    return false;
                }
                let mut s = String::new();
                for (&sid, v) in g.iter() {
                    if sid == sentence_id {
                        continue;
                    }
                    s.push_str(v);
                }
                if !text.is_empty() {
                    s.push_str(&text);
                }
                s
            } else {
                text
            };
            let _ = app.emit(
                EVENT_PARTIAL,
                crate::text_normalize::normalize_asr_punctuation(&combined),
            );
        }
        RealtimeBackendEvent::Final { sentence_id, text } => {
            // 累积，不覆盖：按 sentenceId 索引存，避免同 id 的重复 Final 把内容写两次，
            // 同时保证乱序到达也能按 id 顺序拼接。
            progress.tail_open.store(false, Ordering::Relaxed);
            let combined = if let Ok(mut g) = progress.final_segments.lock() {
                let inserted = !g.contains_key(&sentence_id);
                g.insert(sentence_id, text);
                if inserted {
                    progress.final_count.fetch_add(1, Ordering::Relaxed);
                }
                merge_segments(&g)
            } else {
                String::new()
            };
            let _ = app.emit(EVENT_FINAL, combined);
        }
        RealtimeBackendEvent::EndOfStream => {
            log::info!("[stt] server signaled end-of-stream (final=1)");
            let _ = app.emit(
                EVENT_CLOSED,
                json!({ "reason": "normal", "totalCredits": serde_json::Value::Null }),
            );
            return true;
        }
        RealtimeBackendEvent::Credits { remaining_credits } => {
            // None = 服务端把 Infinity 序列化成 null（典型 internal/无限账号）。
            // 前端 EVENT_CREDITS 收到 null 视为"未知/无限"，不参与余额展示与告警。
            log::info!("[stt] credits update: remaining={remaining_credits:?}");
            let _ = app.emit(EVENT_CREDITS, remaining_credits);
        }
        RealtimeBackendEvent::Closed {
            reason,
            total_credits: credits_in,
        } => {
            log::warn!(
                "[stt] server closed session: reason={reason:?} total_credits={credits_in:?}"
            );
            if let Some(c) = credits_in
                && let Ok(mut g) = progress.total_credits.lock()
            {
                *g = Some(c);
            }
            if !quiet {
                let _ = app.emit(
                    EVENT_CLOSED,
                    json!({ "reason": reason, "totalCredits": credits_in }),
                );
            }
            if let Ok(mut g) = progress.close_reason.lock() {
                *g = Some(reason);
            }
            return true;
        }
        RealtimeBackendEvent::Error { code, message } => {
            log::error!("[stt] server error: code={code} message={message}");
            if !quiet {
                let _ = app.emit(EVENT_ERROR, ErrorPayload { code, message });
            }
            return true;
        }
        // Idle / DecodeRecoverable / NetworkExit 已经在 run_worker 主循环里被截
        // 掉，handle_event 不会拿到它们；但 trait 的 enum 可能扩展，留 fallback。
        RealtimeBackendEvent::Idle
        | RealtimeBackendEvent::DecodeRecoverable(_)
        | RealtimeBackendEvent::NetworkExit(_) => {}
    }
    false
}

/// stt_finalize 返回值：拼接后的 final transcript + 本次会话消耗的 OpenLoaf SaaS credits。
/// `credits_consumed`：SaaS Realtime 走 Closed 帧的 total_credits；BYOK / 没等到 Closed 时为 0。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SttFinalizeResult {
    pub text: String,
    pub credits_consumed: f64,
}

/// 录音正常结束时调。发 finish 提示服务端"音频已送完"，等服务端把
/// 累积的所有 Final 段（VAD 分段）发完后，按 sentenceId 顺序拼成一整段返回。
///
/// 返回 text + credits_consumed。空 text 表示一段 Final 都没拿到（超时 / 全程静音）。
///
/// async + spawn_blocking：实现里有最长 FINALIZE_WAIT_MS 的轮询 + worker
/// join，同步 command 会把 IPC 命令线程池堵死，重按快捷键时感觉整个 app 卡。
#[tauri::command]
pub async fn stt_finalize() -> Result<SttFinalizeResult, String> {
    tauri::async_runtime::spawn_blocking(stt_finalize_impl)
        .await
        .map_err(|e| format!("stt_finalize join: {e}"))?
}

fn stt_finalize_impl() -> Result<SttFinalizeResult, String> {
    let state = slot().lock().map_err(|e| e.to_string())?.take();
    let Some(mut state) = state else {
        return Err("no active stt session".into());
    };

    // PCM 帧由 cpal 回调线程经 ctrl_tx 推进；finalize 由 IPC 线程发 Finish。
    // 两个生产者抢同一个 channel，没有屏障保证"尾部 audio 已全部入 channel"。
    // 若 Finish 抢在最后一批 PCM 之前到达 worker，服务端会收到截断的音频后立刻
    // 被告知"无更多数据"，从而没产出 Final、credits=0 直接 Closed（已观察到）。
    // 简易兜底：发 Finish 前留一个短窗口让 audio callback 把残余帧 push 完。
    thread::sleep(Duration::from_millis(120));

    // 让 worker 在下一轮排空通道时代发 finish。
    let _ = state.ctrl_tx.send(Control::Finish);

    // 服务端 VAD 会把长录音切成多段 Final。这里要等到「本轮所有段都到齐」再返回，
    // 否则会丢 finish 之后才到的 tail Final。Manual 模式只有一段 Final，逻辑同样兜得住。
    //
    // 策略：以 finalize 调用瞬间为 t=0：
    //   1. 至少等 MIN_TAIL_WAIT_MS（给 tail Final 一个时间窗，实测 ~500ms 后到）
    //   2. 之后若在 LAST_FINAL_QUIET_MS 内没有新段到达，认为已稳定，返回
    //   3. 整体最长 FINALIZE_WAIT_MS，超时直接拼现有段返回
    const MIN_TAIL_WAIT_MS: u128 = 800;
    const LAST_FINAL_QUIET_MS: u128 = 500;
    let start = Instant::now();
    let mut last_seg_count = state.progress.final_count.load(Ordering::Relaxed);
    let mut last_change_ms: u128 = 0;
    let combined = loop {
        let count = state.progress.final_count.load(Ordering::Relaxed);
        let elapsed_ms = start.elapsed().as_millis();
        if count != last_seg_count {
            last_seg_count = count;
            last_change_ms = elapsed_ms;
        }
        let stable_for = elapsed_ms.saturating_sub(last_change_ms);
        let waited_enough = elapsed_ms >= MIN_TAIL_WAIT_MS;
        // 流已收尾（本地引擎 EndOfStream / 云端 Closed）：Final 已全部落表，直接返回。
        if state.progress.stream_ended.load(Ordering::Acquire) {
            break state.progress.text();
        }
        if waited_enough && last_seg_count > 0 && stable_for >= LAST_FINAL_QUIET_MS {
            break state.progress.text();
        }
        if elapsed_ms > state.finalize_wait_ms as u128 {
            log::warn!(
                "[stt] finalize timeout after {}ms (segs={})",
                elapsed_ms,
                last_seg_count
            );
            break state.progress.text();
        }
        thread::sleep(Duration::from_millis(20));
    };

    state.stop_signal.store(true, Ordering::Relaxed);
    let _ = state.ctrl_tx.send(Control::Stop);
    if let Some(h) = state.worker.take() {
        let _ = h.join();
    }

    // worker join 后 total_credits 不会再被写，安全读取。SaaS 路径会在 Closed
    // 帧里写入；BYOK / 没等到 Closed（超时分支）保持 None，对外返回 0。
    Ok(SttFinalizeResult {
        text: combined,
        credits_consumed: state.progress.credits(),
    })
}

/// 整句会话的收尾结果。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum UtteranceOutcome {
    Complete {
        text: String,
        credits: f64,
    },
    /// 不能采用，调用方走文件转写。credits 是流已经扣掉的部分（已知时）。
    Incomplete {
        reason: String,
        credits: f64,
    },
}

/// 麦克风停止后立刻调（audio 层，采集线程已 join）：补发残余帧并发 Finish。
/// 不等落盘与前端往返，让服务端尽早开始定稿。非本会话 / 没有整句会话时无操作。
pub(crate) fn finish_utterance(session_id: &str) {
    let Ok(mut guard) = slot().lock() else {
        return;
    };
    let Some(state) = guard.as_mut() else {
        return;
    };
    let Some(utterance) = state
        .utterance
        .as_mut()
        .filter(|u| u.session_id == session_id)
    else {
        return;
    };
    preroll_flush(&state.ctrl_tx);
    let _ = state.ctrl_tx.send(Control::Finish);
    utterance.finish_at = Some(Instant::now());
}

/// 开场的 partial 值不值得显示。麦克风会录到我们自己的开始提示音，识别服务把它听成
/// 「嗯」或某个单字，用户还没开口悬浮条就蹦出一个字；后面的字一来上游自己会改对，定稿
/// 不受影响。所以只有一个字、或全是语气词时先不显示，真说了「嗯」也会随定稿出现。
fn worth_showing(text: &str) -> bool {
    const FILLERS: &str = "嗯呃额啊哦噢喔唔哎诶欸呀哈";
    let words: Vec<char> = text.chars().filter(|c| c.is_alphanumeric()).collect();
    words.len() > 1 && !words.iter().all(|c| FILLERS.contains(*c))
}

/// 流结果作废、改走文件转写时调：清掉界面上的实时文字。悬浮条有实时文字就不显示
/// 「识别中」，不清的话回退那几秒看起来像卡死。
pub(crate) fn clear_live_text<R: Runtime>(app: &AppHandle<R>) {
    let _ = app.emit(EVENT_PARTIAL, "");
}

/// 认领本次听写的整句会话并等它收尾。None = 没有（没开 / 没连上 / 不是这次录音的）。
/// 阻塞最多 UTTERANCE_WAIT，调用方须在后台线程。
pub(crate) fn take_utterance(session_id: &str) -> Option<UtteranceOutcome> {
    let state = {
        let mut guard = slot().lock().ok()?;
        if guard.as_ref()?.utterance.as_ref()?.session_id != session_id {
            return None;
        }
        guard.take()?
    };
    Some(collect_utterance(state))
}

fn collect_utterance(state: SessionState) -> UtteranceOutcome {
    let deadline = state
        .utterance
        .as_ref()
        .and_then(|u| u.finish_at)
        .map(|t| t + UTTERANCE_WAIT);
    let failure = loop {
        // 先看线程再看标志：反过来的话，两次读之间正常收尾会被误判成断线。
        let worker_gone = state.worker.as_ref().is_some_and(JoinHandle::is_finished);
        if state.progress.stream_ended.load(Ordering::Acquire) {
            break None;
        }
        if worker_gone {
            break Some("connection lost");
        }
        match deadline {
            Some(d) if Instant::now() < d => thread::sleep(Duration::from_millis(5)),
            Some(_) => break Some("timeout"),
            None => break Some("finish never sent"),
        }
    };
    // 不 join：worker 收尾要发 Close 帧、关 socket，没必要让用户等这几十毫秒。
    state.stop_signal.store(true, Ordering::Relaxed);
    let _ = state.ctrl_tx.send(Control::Stop);
    utterance_verdict(&state.progress, failure)
}

fn utterance_verdict(progress: &Progress, failure: Option<&str>) -> UtteranceOutcome {
    let credits = progress.credits();
    let text = progress.text();
    let close_reason = progress.close_reason.lock().ok().and_then(|g| g.clone());
    let reason = if let Some(f) = failure {
        f.to_string()
    } else if close_reason.as_deref() != Some(CLOSE_CLIENT_FINISH) {
        format!(
            "closed by server: {}",
            close_reason.as_deref().unwrap_or("error")
        )
    } else if progress.tail_open.load(Ordering::Relaxed) {
        "tail sentence never finalized".to_string()
    } else if text.trim().is_empty() {
        // 走到这里的录音都过了本地人声检测，空结果多半是流出了问题。
        "empty transcript".to_string()
    } else {
        return UtteranceOutcome::Complete { text, credits };
    };
    UtteranceOutcome::Incomplete { reason, credits }
}

/// 用户 Esc / 误触 / 前端异常时调。立即关 session，不等 Final，不返回文本。
///
/// async + spawn_blocking：close_if_active 里 join worker 可能等数十 ms。
#[tauri::command]
pub async fn stt_cancel() {
    let _ = tauri::async_runtime::spawn_blocking(close_if_active).await;
}

#[cfg(test)]
mod tests {
    //! 回归点 1：长录音 60s 后 worker 突然死亡 + 录音继续白录到松手才发现 segs=0。
    //! 根因：服务端心跳期发的某帧（典型为 credits）某 f64 字段为 null，SDK
    //! `serde_json::from_str::<RealtimeEvent>` 解码失败 → `SaaSError::Decode`。
    //! 旧 worker 把 `Err(_)` 一概当致命错误 `break 'outer`，整个 STT 会话当场死。
    //! 但 SDK 那条坏消息已被 `ws.read` 消费，下次循环可读到下一条 → decode 错误
    //! 应作为单条可恢复错误，仅在连续多次失败时才视为协议崩坏退出。
    //!
    //! 回归点 2：PR-4 抽 trait 后，run_worker 主循环改吃 RealtimeBackendEvent。
    //! 测试沿着 trait 路径覆盖：DecodeRecoverable 不退出 / NetworkExit 即时退出 /
    //! good event 重置 streak / Idle 不影响 streak。

    use super::*;
    use openloaf_saas::v4_tools::RealtimeEvent;

    // 上游每角色最多 5 条：超额时保留最新的（前端按旧 → 新给）。
    #[test]
    fn rt005_context_keeps_latest_five_turns() {
        let turns = (1..=7).map(|i| format!("turn{i}")).collect();
        let msgs = build_rt005_context(Some(turns)).unwrap();
        let texts: Vec<_> = msgs.iter().map(|m| m.content[0].text.as_str()).collect();
        assert_eq!(texts, ["turn3", "turn4", "turn5", "turn6", "turn7"]);
    }

    // 超 400 字的条目整条丢弃，不截成半句；全被丢光就不传 context。
    #[test]
    fn rt005_context_drops_overlong_and_blank_turns() {
        let long = "长".repeat(REALTIME_CONTEXT_MAX_TURN_CHARS + 1);
        let msgs = build_rt005_context(Some(vec![long, "  ".into(), "ok".into()])).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content[0].text, "ok");
        assert!(build_rt005_context(Some(vec!["  ".into()])).is_none());
        assert!(build_rt005_context(None).is_none());
    }

    // auto 不传语种提示，交给上游判定；具体语种一一映射。
    #[test]
    fn rt005_language_hints_maps_and_skips_auto() {
        assert!(rt005_language_hints(RealtimeAsrLlmOlTlRt002Lang::Auto).is_none());
        assert_eq!(
            rt005_language_hints(RealtimeAsrLlmOlTlRt002Lang::Zh),
            Some(vec![RealtimeAsrOlTlRt005Lang::Zh])
        );
    }

    /// SDK 0.3.7 修复：服务端 internal 账号每分钟计费心跳里 `remainingCredits=Infinity`
    /// 被 JS `JSON.stringify` 写成 null。0.3.7 把 Credits 三个 f64 改成 Option<f64>，
    /// 该 payload 现在解码为 `Credits { ..None.. }`，不再 decode error。SDK 回退会
    /// 让此测失败，等同于把"60s 后 worker 暴毙"的 bug 重新引回来。
    #[test]
    fn credits_with_null_f64_field_is_decoded_to_none() {
        let payload = r#"{"type":"credits","consumedSeconds":null,"consumedCredits":0.0,"remainingCredits":1.5}"#;
        let ev = serde_json::from_str::<RealtimeEvent>(payload)
            .expect("SDK ≥ 0.3.7 必须把 null f64 视为 None；若失败说明 SDK 回退或被降级");
        match ev {
            RealtimeEvent::Credits {
                consumed_seconds,
                consumed_credits,
                remaining_credits,
                ..
            } => {
                assert!(consumed_seconds.is_none());
                assert_eq!(consumed_credits, Some(0.0));
                assert_eq!(remaining_credits, Some(1.5));
            }
            other => panic!("expected Credits, got {other:?}"),
        }
    }

    /// 容错预算：连续 MAX_CONSECUTIVE_DECODE_ERRORS 次坏消息时退出，
    /// 期间任何一条好消息都应把计数清零。这里手动跑 run_worker 的同款决策步进逻辑。
    #[test]
    fn consecutive_decode_error_budget() {
        let mut consecutive: u32 = 0;
        let bump = |c: &mut u32| {
            *c += 1;
            *c >= MAX_CONSECUTIVE_DECODE_ERRORS
        };
        for i in 1..MAX_CONSECUTIVE_DECODE_ERRORS {
            assert!(!bump(&mut consecutive), "must not exit at iter {i}");
        }
        assert!(
            bump(&mut consecutive),
            "must exit once budget reached at iter {MAX_CONSECUTIVE_DECODE_ERRORS}"
        );
    }

    /// 模拟 run_worker 主循环对 RealtimeBackendEvent 的决策语义。
    fn step_streak(streak: &mut u32, ev: &RealtimeBackendEvent) -> Option<&'static str> {
        match ev {
            RealtimeBackendEvent::DecodeRecoverable(_) => {
                *streak += 1;
                if *streak >= MAX_CONSECUTIVE_DECODE_ERRORS {
                    Some("decode_errors")
                } else {
                    None
                }
            }
            RealtimeBackendEvent::NetworkExit(_) => Some("network"),
            // Idle 不参与 streak（既不重置也不增长）；good event 才重置。
            RealtimeBackendEvent::Idle => None,
            _ => {
                *streak = 0;
                None
            }
        }
    }

    #[test]
    fn decode_recoverable_does_not_exit_immediately() {
        let mut s = 0;
        let r = step_streak(
            &mut s,
            &RealtimeBackendEvent::DecodeRecoverable("null f64".into()),
        );
        assert!(r.is_none(), "single decode error must not kill worker");
        assert_eq!(s, 1);
    }

    #[test]
    fn network_exit_kills_immediately() {
        let mut s = 0;
        let r = step_streak(
            &mut s,
            &RealtimeBackendEvent::NetworkExit("connection reset".into()),
        );
        assert_eq!(r, Some("network"));
    }

    #[test]
    fn good_event_resets_decode_error_streak() {
        let seq = [
            RealtimeBackendEvent::DecodeRecoverable("a".into()),
            RealtimeBackendEvent::DecodeRecoverable("b".into()),
            RealtimeBackendEvent::Partial {
                sentence_id: 1,
                text: "ok".into(),
            },
            RealtimeBackendEvent::DecodeRecoverable("c".into()),
        ];
        let mut s = 0;
        let mut killed = None;
        for ev in &seq {
            if let Some(k) = step_streak(&mut s, ev) {
                killed = Some(k);
                break;
            }
        }
        assert!(killed.is_none(), "good event must reset streak");
        assert_eq!(s, 1, "after reset, only the trailing decode error counted");
    }

    #[test]
    fn idle_does_not_affect_streak() {
        let mut s = 2;
        for _ in 0..10 {
            let r = step_streak(&mut s, &RealtimeBackendEvent::Idle);
            assert!(r.is_none());
        }
        assert_eq!(s, 2);
    }

    #[test]
    fn n_consecutive_decode_errors_exits() {
        let mut s = 0;
        let mut killed = None;
        for _ in 0..MAX_CONSECUTIVE_DECODE_ERRORS {
            if let Some(k) =
                step_streak(&mut s, &RealtimeBackendEvent::DecodeRecoverable("x".into()))
            {
                killed = Some(k);
                break;
            }
        }
        assert_eq!(killed, Some("decode_errors"));
    }

    fn progress_with(text: &str, close_reason: Option<&str>) -> Progress {
        let p = Progress::default();
        if !text.is_empty() {
            p.final_segments.lock().unwrap().insert(1, text.into());
        }
        *p.close_reason.lock().unwrap() = close_reason.map(String::from);
        *p.total_credits.lock().unwrap() = Some(0.7);
        p
    }

    fn utterance_state(
        progress: Progress,
        finish_at: Option<Instant>,
        worker: Option<JoinHandle<()>>,
    ) -> SessionState {
        SessionState {
            ctrl_tx: mpsc::channel().0,
            worker,
            stop_signal: Arc::default(),
            progress,
            finalize_wait_ms: FINALIZE_WAIT_MS,
            utterance: Some(Utterance {
                session_id: "s1".into(),
                finish_at,
            }),
        }
    }

    fn incomplete_reason(outcome: UtteranceOutcome) -> String {
        match outcome {
            UtteranceOutcome::Incomplete { reason, .. } => reason,
            other => panic!("expected Incomplete, got {other:?}"),
        }
    }

    // 回归点：开始提示音会被识别成「嗯」/ 单字，没开口就蹦出来；正常开头不能被一起拦掉。
    #[test]
    fn opening_noise_is_not_shown() {
        for noise in ["", "嗯", "嗯。", "嗯，啊", "拜"] {
            assert!(!worth_showing(noise), "{noise:?} should stay hidden");
        }
        for speech in ["你来", "嗯我看看", "OK", "12"] {
            assert!(worth_showing(speech), "{speech:?} should be shown");
        }
    }

    // 只有服务端干净收尾才采用流结果。
    #[test]
    fn utterance_accepts_only_clean_finish() {
        let out = utterance_verdict(&progress_with("你好", Some(CLOSE_CLIENT_FINISH)), None);
        assert_eq!(
            out,
            UtteranceOutcome::Complete {
                text: "你好".into(),
                credits: 0.7
            }
        );
    }

    // 回归点：任何拿不准的收尾都要回退文件转写，不能把半截文字当结果；已扣积分要带出去。
    #[test]
    fn utterance_rejects_partial_results() {
        // 中途被服务端关（余额不足 / 超时长）：已有的 Final 只是前半段。
        let out = utterance_verdict(&progress_with("前半", Some("insufficient_credits")), None);
        assert_eq!(
            out,
            UtteranceOutcome::Incomplete {
                reason: "closed by server: insufficient_credits".into(),
                credits: 0.7
            }
        );
        // Error 帧收尾：没有 close_reason。
        incomplete_reason(utterance_verdict(&progress_with("前半", None), None));
        // 尾句只有 partial、没等到 Final。
        let p = progress_with("前半", Some(CLOSE_CLIENT_FINISH));
        p.tail_open.store(true, Ordering::Relaxed);
        incomplete_reason(utterance_verdict(&p, None));
        // 有人声的录音却一个字没有。
        let p = progress_with("", Some(CLOSE_CLIENT_FINISH));
        assert_eq!(
            incomplete_reason(utterance_verdict(&p, None)),
            "empty transcript"
        );
    }

    // 超时 / 断线 / 没发过 Finish 都要立刻放手，不能让用户干等。
    #[test]
    fn utterance_gives_up_on_timeout_and_dead_worker() {
        let expired = Instant::now().checked_sub(UTTERANCE_WAIT);
        let s = utterance_state(progress_with("前半", None), expired, None);
        assert_eq!(incomplete_reason(collect_utterance(s)), "timeout");

        let dead = thread::spawn(|| {});
        while !dead.is_finished() {
            thread::sleep(Duration::from_millis(1));
        }
        let started = Instant::now();
        let s = utterance_state(
            progress_with("前半", None),
            Some(Instant::now()),
            Some(dead),
        );
        assert_eq!(incomplete_reason(collect_utterance(s)), "connection lost");
        assert!(started.elapsed() < UTTERANCE_WAIT / 2);

        let s = utterance_state(progress_with("前半", None), None, None);
        assert_eq!(incomplete_reason(collect_utterance(s)), "finish never sent");
    }

    // 收尾标志在等待期间才到：要等到它，而不是看一眼就放弃。
    #[test]
    fn utterance_waits_for_stream_end() {
        let p = progress_with("你好", Some(CLOSE_CLIENT_FINISH));
        let ended = p.stream_ended.clone();
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            ended.store(true, Ordering::Release);
        });
        let out = collect_utterance(utterance_state(p, Some(Instant::now()), Some(worker)));
        assert!(matches!(out, UtteranceOutcome::Complete { .. }));
    }

    /// 假 SaaS 服务端：校验握手路径与 start 帧，收到音频回 partial；`finish` 后按真实顺序
    /// 发 final → closed。`drop_after_audio` = 收到第一帧音频就断开。返回 (base_url, 句柄)，
    /// 句柄 join 得到收到的音频字节数。
    fn fake_saas(drop_after_audio: bool) -> (String, JoinHandle<usize>) {
        use tungstenite::Message;
        use tungstenite::handshake::server::{Request, Response};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            #[allow(clippy::result_large_err)]
            let check_path = |req: &Request, resp: Response| {
                assert_eq!(req.uri().path(), "/api/ai/v4/tools/OL-TL-RT-007/stream");
                Ok(resp)
            };
            let mut ws = tungstenite::accept_hdr(tcp, check_path).unwrap();
            let mut audio_bytes = 0;
            while let Ok(msg) = ws.read() {
                let replies: Vec<serde_json::Value> = match msg {
                    Message::Text(t) => {
                        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                        if v["type"] == "start" {
                            assert_eq!(v["params"]["vocabulary"]["晶振"], 4);
                            assert_eq!(v["params"]["intermediate_result_enabled"], true);
                            vec![json!({"type":"ready","sessionId":"x","startedAt":0})]
                        } else {
                            assert_eq!(v["type"], "finish");
                            vec![
                                json!({"type":"final","sentenceId":1,"text":"换一颗晶振。"}),
                                json!({"type":"closed","reason":"client_finish","totalCredits":0.7}),
                            ]
                        }
                    }
                    Message::Binary(b) => {
                        audio_bytes += b.len();
                        if drop_after_audio {
                            return audio_bytes;
                        }
                        vec![json!({"type":"partial","sentenceId":1,"text":"换一颗金正"})]
                    }
                    _ => vec![],
                };
                for r in replies {
                    ws.send(Message::Text(r.to_string())).unwrap();
                }
            }
            audio_bytes
        });
        (base_url, server)
    }

    /// 真 SDK + 真 worker 连上假服务端，返回可直接 collect 的会话、错误 / 关闭事件计数，
    /// 以及推给界面的实时文字。
    #[allow(clippy::type_complexity)]
    fn open_against(base_url: String) -> (SessionState, Arc<AtomicI64>, Arc<Mutex<Vec<String>>>) {
        use tauri::Listener;

        let client = openloaf_saas::SaaSClient::new(openloaf_saas::SaaSClientConfig {
            base_url,
            access_token: Some("test".into()),
            ..Default::default()
        });
        let vocabulary = Some(BTreeMap::from([("晶振".to_string(), 4)]));
        let params = rt007_params(RealtimeAsrLlmOlTlRt002Lang::Zh, vocabulary, None);
        let sess = client
            .tools_v4()
            .realtime_asr_ol_tl_rt_007(&params)
            .unwrap();

        let app = tauri::test::mock_app();
        let alarms = Arc::new(AtomicI64::new(0));
        let shown = Arc::new(Mutex::new(Vec::new()));
        for ev in [EVENT_PARTIAL, EVENT_FINAL] {
            let shown = shown.clone();
            app.listen_any(ev, move |e| {
                let text: String = serde_json::from_str(e.payload()).unwrap();
                shown.lock().unwrap().push(text);
            });
        }
        for ev in [EVENT_ERROR, EVENT_CLOSED, EVENT_READY] {
            let alarms = alarms.clone();
            app.listen_any(ev, move |_| {
                alarms.fetch_add(1, Ordering::Relaxed);
            });
        }
        let handle = app.handle().clone();
        let (ctrl_tx, ctrl_rx) = mpsc::channel();
        let progress = Progress::default();
        let stop_signal = Arc::new(AtomicBool::new(false));
        let worker = {
            let (stop, progress) = (stop_signal.clone(), progress.clone());
            thread::spawn(move || {
                let backend = Box::new(SaasRealtimeBackend::new(sess));
                run_worker(handle, backend, ctrl_rx, stop, progress, true);
            })
        };
        let state = SessionState {
            ctrl_tx,
            worker: Some(worker),
            stop_signal,
            progress,
            finalize_wait_ms: FINALIZE_WAIT_MS,
            utterance: Some(Utterance {
                session_id: "s1".into(),
                finish_at: None,
            }),
        };
        (state, alarms, shown)
    }

    // 全链路：握手 → 推流 → Finish → final / closed → 采用结果；Finish 之后的帧不能再发出去。
    #[test]
    fn utterance_stream_end_to_end() {
        let (base_url, server) = fake_saas(false);
        let (mut state, alarms, shown) = open_against(base_url);
        for _ in 0..5 {
            state.ctrl_tx.send(Control::Audio(vec![0; 3200])).unwrap();
        }
        state.ctrl_tx.send(Control::Finish).unwrap();
        state.ctrl_tx.send(Control::Audio(vec![0; 3200])).unwrap();
        state.utterance.as_mut().unwrap().finish_at = Some(Instant::now());
        assert_eq!(
            collect_utterance(state),
            UtteranceOutcome::Complete {
                text: "换一颗晶振。".into(),
                credits: 0.7
            }
        );
        assert_eq!(server.join().unwrap(), 5 * 3200);
        // 悬浮条靠这两个事件边说边显示：先是半句，最后换成定稿。
        let shown = shown.lock().unwrap();
        assert_eq!(shown.first().map(String::as_str), Some("换一颗金正"));
        assert_eq!(shown.last().map(String::as_str), Some("换一颗晶振。"));
        assert_eq!(alarms.load(Ordering::Relaxed), 0);
    }

    // 录音中途断线：不惊动前端（否则会中止录音），松手后立刻回退而不是等满超时。
    #[test]
    fn utterance_stream_lost_midway_falls_back_quietly() {
        let (base_url, server) = fake_saas(true);
        let (mut state, alarms, _) = open_against(base_url);
        for _ in 0..30 {
            let _ = state.ctrl_tx.send(Control::Audio(vec![0; 3200]));
            thread::sleep(Duration::from_millis(10));
        }
        server.join().unwrap();
        let released = Instant::now();
        let _ = state.ctrl_tx.send(Control::Finish);
        state.utterance.as_mut().unwrap().finish_at = Some(released);
        assert_eq!(
            incomplete_reason(collect_utterance(state)),
            "connection lost"
        );
        assert!(released.elapsed() < UTTERANCE_WAIT / 2);
        assert_eq!(alarms.load(Ordering::Relaxed), 0);
    }

    // 语种只给一个提示；auto 不传，让上游自己判定中英混说。
    #[test]
    fn rt007_params_map_language_and_leave_disfluency_off() {
        let p = rt007_params(RealtimeAsrLlmOlTlRt002Lang::Zh, None, None);
        assert_eq!(p.language_hints, Some(vec!["zh".to_string()]));
        assert!(p.disfluency_removal_enabled.is_none());
        let p = rt007_params(RealtimeAsrLlmOlTlRt002Lang::Auto, None, None);
        assert!(p.language_hints.is_none());
    }

    fn drain_audio(rx: &mpsc::Receiver<Control>) -> Vec<Vec<u8>> {
        rx.try_iter()
            .filter_map(|c| match c {
                Control::Audio(b) => Some(b),
                _ => None,
            })
            .collect()
    }

    // 预录缓冲是全局单例：几种场景放在一个测试里串行跑，避免并行测试互相踩。
    // 回归点：stt_start 迟到期间的开头音频必须按原顺序补给会话，而不是丢掉。
    #[test]
    fn preroll_buffers_until_session_then_flushes_in_order() {
        // 未启用：无会话时帧直接丢（非听写采集期间的旧行为）。
        preroll_disarm();
        try_send_audio_pcm16(vec![9]);
        let (tx, rx) = mpsc::channel();
        preroll_flush(&tx);
        assert!(drain_audio(&rx).is_empty());

        // 启用后无会话：帧进缓冲，补发保持顺序，补发后缓冲清空。
        preroll_arm();
        try_send_audio_pcm16(vec![1]);
        try_send_audio_pcm16(vec![2]);
        preroll_push(vec![3]);
        preroll_flush(&tx);
        assert_eq!(drain_audio(&rx), vec![vec![1], vec![2], vec![3]]);
        preroll_flush(&tx);
        assert!(drain_audio(&rx).is_empty());

        // 上限：超出部分丢弃，保住开头。
        preroll_arm();
        preroll_push(vec![0; PREROLL_MAX_BYTES]);
        preroll_push(vec![7]);
        preroll_flush(&tx);
        let got = drain_audio(&rx);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].len(), PREROLL_MAX_BYTES);
        // 丢过帧要留痕：整句会话据此放弃，否则会拿中间缺一截的音频当完整结果。
        assert!(preroll_overflowed());
        preroll_arm();
        assert!(!preroll_overflowed());

        // 关闭后缓冲清空，残留不会串进下一次会话。
        preroll_push(vec![5]);
        preroll_disarm();
        preroll_arm();
        preroll_flush(&tx);
        assert!(drain_audio(&rx).is_empty());
        preroll_disarm();
    }
}
