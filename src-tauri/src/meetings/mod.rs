// 会议会话编排器（vendor-neutral）。
//
// 职责：
//   1) 持有当前会议会话状态（None / Active / Paused）
//   2) 调 vendor 实现的 `MeetingAsrProvider::open()` 拿 session
//   3) 把外部喂进来的 PCM16 帧转发给 session
//   4) 在 worker 线程里轮询 session.next_event，把每条事件转成前端 emit
//   5) 暴露 invoke：start / pause / resume / stop / feed_pcm
//
// 与 dictation (`stt::*`) 故意完全分离：
//   - dictation 是短录音 + 一次只能一条；meetings 是长录音、可暂停 / 续接
//   - 事件结构不同（带 speaker_id + 时间戳）
//   - 录音文件、history 行的 type、segments 表都不一样
//
// 后续接 cpal：在 audio/mod.rs 的 push_to_stt_pcm16 旁边再加一行 fanout 到这里
// （`crate::meetings::try_send_audio_pcm16`），保持 dictation 主路径不被打扰。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Runtime};

use crate::asr::byok::{
    DictationBackend, DictationModality, ProviderRef, dispatch as dispatch_dictation_backend,
};
use crate::asr::meeting::saas::SaasMeetingProvider;
use crate::asr::meeting::tencent_speaker::TencentSpeakerProvider;
use crate::asr::meeting::{
    MeetingAsrProvider, MeetingEvent, MeetingSegment, MeetingSession, MeetingSessionConfig,
};
use crate::audio::is_valid_date_segment;
use crate::db;
use crate::meetings::mic_watch::MicWatch;
use crate::meetings::reconnect::{
    ConnectFailure, OfflineNotice, OfflineOutcome, OfflineRequest, Preflight, ReconnectPolicy,
    stay_offline_until_reconnected,
};
use crate::meetings::recorder::{Recorder, RecordingFiles};
use crate::openloaf::{RefreshOutcome, SharedOpenLoaf, handle_session_expired};
use crate::voiceprint::{self, IdentifiedSpeaker};

mod mic_watch;
mod ogg_join;
mod reconnect;
mod recorder;
mod speakers;
pub mod summary_clipboard;
mod system_audio;
pub(crate) mod transcript;
mod writers;

pub(crate) use system_audio::StreamResampler;

/// 前端订阅的事件名。
pub const EVENT_READY: &str = "meetings://ready";
pub const EVENT_PARTIAL: &str = "meetings://segment-partial";
pub const EVENT_FINAL: &str = "meetings://segment-final";
pub const EVENT_ERROR: &str = "meetings://error";
pub const EVENT_END: &str = "meetings://ended";
pub const EVENT_STATUS: &str = "meetings://status";
pub const EVENT_RECONNECTING: &str = "meetings://reconnecting";
pub const EVENT_MIC: &str = "meetings://mic";
pub const EVENT_SPEAKER_MERGED: &str = "meetings://speaker-merged";
pub const EVENT_SPEAKER_IDENTIFIED: &str = "meetings://speaker-identified";

/// 断网后不设重连次数上限：会议继续本地录音，重连一直试到用户结束会议。
/// 前端收到的 `max_attempts` 固定为这个值（0 = 无上限）。
const RECONNECT_UNLIMITED: u32 = 0;

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum MeetingStatus {
    Idle,
    Active,
    Paused,
    Stopped,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReadyPayload {
    pub meeting_id: String,
    pub session_id: Option<String>,
    pub provider: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SegmentPayload {
    pub meeting_id: String,
    pub sentence_id: i64,
    pub speaker_id: i32,
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ErrorPayload {
    pub meeting_id: String,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusPayload {
    pub meeting_id: String,
    pub status: MeetingStatus,
    /// 会话已运行时长（自 start 起，不含 pause 区间）。
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconnectPhase {
    /// vendor session 刚退出，worker 在等 backoff。
    Backoff,
    /// 正在尝试新一次握手。
    Connecting,
    /// 重连成功、新 session 已 Ready；UI 据此撤掉提示。
    Recovered,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReconnectPayload {
    pub meeting_id: String,
    pub phase: ReconnectPhase,
    /// 第几次重连（首次 NetworkExit 后第一次重连为 1）。
    pub attempt: u32,
    /// 固定为 0：不设上限。老前端按 `attempt/max` 展示时会显示 `/0`。
    pub max_attempts: u32,
    /// 上次错误的可读消息——给 UI 选择性展示。
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MicPayload {
    pub meeting_id: String,
    /// true = 收不到麦克风声音，正在重开设备；false = 已恢复。
    pub lost: bool,
}

/// 两个说话人编号其实是同一个人，已有和后续的句子都改用 `to`。
#[derive(Debug, Clone, Serialize)]
pub struct SpeakerMergedPayload {
    pub meeting_id: String,
    pub from: i32,
    pub to: i32,
}

/// 按声纹认出了说话人；`name` 为 None = 撤回之前的结论。
#[derive(Debug, Clone, Serialize)]
pub struct SpeakerIdentifiedPayload {
    pub meeting_id: String,
    pub speaker_id: i32,
    pub name: Option<String>,
}

/// 全局活动会议状态。一次只允许一场会议——MVP 不做多会议并行。
///
/// session 的所有权交给 worker 线程独占（详见 `event_pump`）：上一版让 worker
/// 持全局锁等 next_event，audio fanout 的 try_lock 在 200ms 窗口内全部失败，
/// 真实场景下连一帧 PCM 都送不到，握手成功 15s 后必触发腾讯 4008。
struct ActiveMeeting {
    meeting_id: String,
    /// 落 history.provider_kind 用（"saas" / "tencent" ...）。
    provider_id: String,
    audio_tx: Sender<Vec<u8>>,
    paused: Arc<AtomicBool>,
    worker: Option<JoinHandle<Vec<IdentifiedSpeaker>>>,
    started_at: Instant,
    /// 累计运行毫秒（包含历史 pause 区间之间的活动时间）。
    elapsed_baseline_ms: u64,
    /// `recordings/<date>/<id>.ogg`——meeting_start 创建 writer 时就定好，
    /// meeting_stop 直接返回给前端写 history.audio_path，无需等 worker 回报。
    audio_rel_path: String,
    transcript_rel_path: String,
    /// 用户是否要录系统声音（StartArgs 决定，整场不变）；resume 时据此重开采集。
    want_system_audio: bool,
    /// 系统声音采集；None = 未开启 / 暂停中 / 平台不支持 / 失败，此时只录麦克风。
    /// drop 即停止采集。暂停时同样停掉——与「暂停 = 真停麦克风」一致，否则 macOS
    /// 状态栏的录音指示一直亮，用户会以为暂停了还在录。
    system_audio: Option<system_audio::SystemAudio>,
    mic_watch: MicWatch,
}

fn active_slot() -> &'static Mutex<Option<ActiveMeeting>> {
    static SLOT: OnceLock<Mutex<Option<ActiveMeeting>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

// ---------- Provider 选择 ----------
//
// 凭证完全复用"听写通道"配置——前端把 ProviderRef 透传过来，dispatch() 解出
// `DictationBackend::*` 后按下表挑出对应的 `MeetingAsrProvider` 实现：
//
//   SaasRealtime          → SaasMeetingProvider  （SaaS 端 OL-TL-RT-003）
//   TencentRealtime{...}  → TencentSpeakerProvider（用户自带腾讯 16k_zh_en_speaker）
//
// 后续接入阿里 / Google 等 vendor 时，照这个表加一行——provider 子模块、
// dispatch、build_provider 三处 plug 进去即可，不动外层编排逻辑。
//
// SaaS 分支需要拿登录态的 `SaaSClient`，所以这里要 AppHandle 取 SharedOpenLoaf。
// 未登录 / 不支持的组合（Aliyun 自带）一律明确报错，不做隐式 fallback。

const ERR_MEETING_PROVIDER_UNSUPPORTED: &str = "meeting_provider_unsupported";
const ERR_MEETING_PROVIDER_NOT_CONFIGURED: &str = "meeting_provider_not_configured";
const ERR_NOT_AUTHENTICATED: &str = "not_authenticated";

// 直接返回 `<i18n_code>: <msg>` 字符串而不过 MeetingProviderError——
// 后者 Display 会再加一层 "unsupported:" / "unauthenticated:" 前缀，导致前端
// 按 `^[a-z_]+:` 解析时把分类名当成了 code，i18n 无法命中。
fn build_provider<R: Runtime>(
    app: &AppHandle<R>,
    provider: &ProviderRef,
) -> Result<Arc<dyn MeetingAsrProvider>, String> {
    let backend = dispatch_dictation_backend(provider, DictationModality::Realtime)
        .map_err(|e| format!("{ERR_MEETING_PROVIDER_NOT_CONFIGURED}: {e}"))?;
    match backend {
        DictationBackend::SaasRealtime => {
            let ol = app.state::<SharedOpenLoaf>();
            let client = ol.authenticated_client().ok_or_else(|| {
                // 与 stt / transcribe / ai_refine 对齐：SaaS 直连失败统一走全局清场，
                // 前端 auth store 监听 auth-lost 后切未登录 + 弹登录框。
                handle_session_expired(app, &ol);
                // 带 `<code>: <msg>` 让前端 stores/meetings.ts 的正则命中 code，
                // i18n errors:meetings.not_authenticated{,_hint} 才能渲染。
                format!("{ERR_NOT_AUTHENTICATED}: SaaS not authenticated")
            })?;
            Ok(Arc::new(SaasMeetingProvider::new(client)))
        }
        DictationBackend::TencentRealtime {
            app_id,
            secret_id,
            secret_key,
            ..
        } => Ok(Arc::new(TencentSpeakerProvider::new(
            app_id, secret_id, secret_key,
        ))),
        other => Err(format!(
            "{ERR_MEETING_PROVIDER_UNSUPPORTED}: {}",
            crate::asr::byok::provider_kind_str(&other)
        )),
    }
}

/// 当前是否有活动会议（含暂停态）——audio fanout 用来短路克隆。
pub fn has_active() -> bool {
    active_slot()
        .try_lock()
        .map(|g| g.is_some())
        .unwrap_or(false)
}

/// 是否有正在录音（非暂停）的会议——hotkey 用来决定是否拦截听写/翻译/Ask 快捷键。
/// 暂停态放行：用户暂停会议后可临时用听写，不被 maybe_block_for_meeting 拦下。
///
/// 用阻塞 lock 而非 try_lock：hotkey 是低频路径（一次按键一次），而 try_send_audio_pcm16
/// 每 ~10ms 持锁一瞬，PTT 按下刚好撞上就会 try_lock 失败 → unwrap_or(false) 把「锁正忙」
/// 误判成「没有会议」→ 放行听写、不发拦截提示。持锁方都是微秒级临界区，阻塞等锁无感、
/// 不死锁；拿到真实状态才能保证拦截可靠。
pub fn is_capturing() -> bool {
    active_slot()
        .lock()
        .map(|g| {
            g.as_ref()
                .is_some_and(|a| !a.paused.load(Ordering::Relaxed))
        })
        .unwrap_or(false)
}

// ---------- Invoke 命令 ----------

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartArgs {
    pub meeting_id: String,
    /// 语种代码（"zh" / "en" / "yue" / ...）。
    pub language: String,
    /// 直接复用听写通道的 ProviderRef（mode + 自定义 provider id + tencentAppId 等）。
    pub provider: ProviderRef,
    /// 本地日期 yyyy-MM-dd——audio/transcript 文件落到 recordings/<date>/<id>.{ogg,jsonl}。
    /// 由前端按本地时区生成，避免 Rust 端拿到 UTC 跟用户「翻文件夹」的语义偏一天。
    pub date: String,
    /// 是否同时录系统声音（本机开会时对方的声音）。缺省 = true：老前端不传也能录到对方。
    #[serde(default)]
    pub capture_system_audio: Option<bool>,
    /// 是否按声纹认人（用户开关）；模型没装时忽略。
    #[serde(default)]
    pub identify_speakers: bool,
    /// 接着一场已结束的会议录，`meeting_id` 就是那一场。
    #[serde(default)]
    pub continue_from: Option<ContinueArgs>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContinueArgs {
    pub audio_path: String,
    pub transcript_path: String,
    /// 已录的会议时长，计时从这里接着走。
    pub duration_ms: u64,
    /// 原会议开始的真实时间。
    pub started_at_ms: i64,
}

const ERR_RECORDING_MISSING: &str = "recording_missing";

/// 一场会议的文件：给前端 / 数据库的相对路径 + 磁盘绝对路径。
struct MeetingPaths {
    audio_rel: String,
    transcript_rel: String,
    files: RecordingFiles,
}

fn meeting_paths<R: Runtime>(app: &AppHandle<R>, args: &StartArgs) -> Result<MeetingPaths, String> {
    validated_meeting_id(&args.meeting_id)?;
    if let Some(previous) = &args.continue_from {
        let files = RecordingFiles {
            audio: recording_file(app, &previous.audio_path)?,
            transcript: transcript_file(app, &previous.transcript_path)?,
        };
        if !files.audio.is_file() || !files.transcript.is_file() {
            return Err(format!("{ERR_RECORDING_MISSING}: recording files are gone"));
        }
        return Ok(MeetingPaths {
            audio_rel: previous.audio_path.clone(),
            transcript_rel: previous.transcript_path.clone(),
            files,
        });
    }
    if !is_valid_date_segment(&args.date) {
        return Err(format!(
            "invalid date format (need yyyy-MM-dd): {}",
            args.date
        ));
    }
    let day_dir = db::ensure_recordings_dir(app)?.join(&args.date);
    std::fs::create_dir_all(&day_dir).map_err(|e| format!("mkdir {}: {e}", day_dir.display()))?;
    let (id, date) = (&args.meeting_id, &args.date);
    Ok(MeetingPaths {
        audio_rel: format!("recordings/{date}/{id}.ogg"),
        transcript_rel: format!("recordings/{date}/{id}.jsonl"),
        files: RecordingFiles {
            audio: day_dir.join(format!("{id}.ogg")),
            transcript: day_dir.join(format!("{id}.jsonl")),
        },
    })
}

/// meeting_start 的返回值：前端拿到 paths 后立刻 INSERT 一条 status='in_progress'
/// 的 history 行，会议中途崩溃也能在重启后找到入口。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingStartResult {
    pub audio_path: String,
    pub transcript_path: String,
}

#[tauri::command]
pub async fn meeting_start<R: Runtime>(
    app: AppHandle<R>,
    args: StartArgs,
) -> Result<MeetingStartResult, String> {
    // 只对 SaaS 直连做 token 协作；BYOK / Tencent 自带凭据不走 OpenLoaf。
    // dispatch 失败留给 meeting_start_impl 自己报 ERR_MEETING_PROVIDER_NOT_CONFIGURED。
    let needs_saas_auth = matches!(
        dispatch_dictation_backend(&args.provider, DictationModality::Realtime),
        Ok(DictationBackend::SaasRealtime)
    );

    let ol: SharedOpenLoaf = app.state::<SharedOpenLoaf>().inner().clone();

    // B：握手前先确保 access_token 没过期。睡眠唤醒后第一次开会必踩这条——
    // SDK 后台 refresh 定时器睡眠期间停跑，醒来 token 已过期，直接握手必 401。
    if needs_saas_auth {
        match ol.ensure_access_token_fresh().await {
            RefreshOutcome::Refreshed => {}
            RefreshOutcome::AuthLost => {
                log::warn!("[meetings] saas preflight rejected by server; signaling auth-lost");
                handle_session_expired(&app, &ol);
                return Err(format!("{ERR_NOT_AUTHENTICATED}: SaaS preflight rejected"));
            }
            RefreshOutcome::Network => {
                log::warn!(
                    "[meetings] saas preflight network/5xx; keeping session, returning network error"
                );
                return Err("network: saas preflight network/5xx".into());
            }
        }
    }

    let first = {
        let app = app.clone();
        let args = args.clone();
        tauri::async_runtime::spawn_blocking(move || meeting_start_impl(app, args))
            .await
            .map_err(|e| format!("meeting_start join: {e}"))?
    };

    match first {
        Ok(r) => Ok(r),
        Err(e) if needs_saas_auth && looks_unauthorized(&e) => {
            // C：握手 401 → 续期一次再重试一次；续期失败 / 重试还 401 才清场。
            // 第一次失败时 writer/worker/slot 都还没创建（meeting_start_impl 在
            // build_provider + provider.open 之前只清了 stale slot，那步幂等），
            // 直接整段重跑即可。
            log::warn!("[meetings] saas start hit 401; attempting refresh + retry. raw={e}");
            match ol.ensure_fresh_token().await {
                RefreshOutcome::Refreshed => {}
                RefreshOutcome::AuthLost => {
                    log::warn!("[meetings] refresh rejected; signaling auth-lost");
                    handle_session_expired(&app, &ol);
                    return Err(format!("{ERR_NOT_AUTHENTICATED}: refresh rejected"));
                }
                RefreshOutcome::Network => {
                    log::warn!(
                        "[meetings] refresh network/5xx; keeping session, returning network error"
                    );
                    return Err("network: refresh network/5xx".into());
                }
            }
            let retry = {
                let app = app.clone();
                tauri::async_runtime::spawn_blocking(move || meeting_start_impl(app, args))
                    .await
                    .map_err(|e| format!("meeting_start join: {e}"))?
            };
            match retry {
                Ok(r) => {
                    log::info!("[meetings] saas start retry after refresh succeeded");
                    Ok(r)
                }
                Err(e2) if looks_unauthorized(&e2) => {
                    log::warn!(
                        "[meetings] saas start retry still 401 after refresh; clearing session. raw={e2}"
                    );
                    handle_session_expired(&app, &ol);
                    Err(format!("{ERR_NOT_AUTHENTICATED}: retry still 401"))
                }
                Err(e2) => Err(e2),
            }
        }
        Err(e) => Err(e),
    }
}

/// 匹配从 `meeting_start_impl` 冒出来的 401 字符串。
///
/// SaaS provider 的 `[open] connect failed` 走 `MeetingProviderError::Unauthenticated`
/// → Display = `"unauthenticated: network error: HTTP error: 401 Unauthorized"`。
/// 故意**不**匹配 `not_authenticated`——那是 `build_provider` 在拿不到 client 时
/// 已经 handle_session_expired 过的清场路径，不该再重试。
fn looks_unauthorized(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    l.contains("401") || l.contains("unauthorized") || l.contains("unauthenticated")
}

fn meeting_start_impl<R: Runtime>(
    app: AppHandle<R>,
    args: StartArgs,
) -> Result<MeetingStartResult, String> {
    log::info!(
        "[meetings] meeting_start id={} lang={} provider_mode={:?}",
        args.meeting_id,
        args.language,
        args.provider.mode,
    );
    // 自愈：dev HMR / 错误路径 / 弹窗关闭都可能让前端 store 回到 idle，但后端
    // active_slot 还留着上一场——上一版直接报 "another meeting is already active"
    // 死路一条，用户必须重启 app。这里把 stale slot 直接 take 掉：drop 后旧的
    // audio_tx 关闭，旧 worker 在 try_recv 看到 Disconnected → finish session 自退。
    // 不 join 旧 worker（它最长要 15s 兜底超时），让它在后台 detached 收尾。
    {
        let mut slot = active_slot().lock().map_err(|e| e.to_string())?;
        if let Some(stale) = slot.take() {
            log::warn!(
                "[meetings] dropping stale active meeting {} before starting a new one",
                stale.meeting_id
            );
        }
    }

    // 握手前就确认文件路径可用：握手一成功云端就开始计费。
    let paths = meeting_paths(&app, &args)?;
    let provider = build_provider(&app, &args.provider).map_err(|e| {
        log::warn!("[meetings] build_provider failed: {e}");
        e
    })?;
    let provider_id = provider.id().to_string();
    log::info!("[meetings] provider_id={provider_id}");
    let session_config = MeetingSessionConfig {
        language: args.language.clone(),
        sample_rate: 16_000,
        enable_diarization: true,
    };
    let mut session = provider
        .open(session_config.clone())
        .map_err(|e| e.to_string())?;

    // 等握手 Ready 事件（最多 8 秒），握手失败直接返回错误，不开 worker。
    let mut got_ready = false;
    let mut session_id: Option<String> = None;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        match session.next_event(Duration::from_millis(200)) {
            MeetingEvent::Ready { session_id: sid } => {
                session_id = sid;
                got_ready = true;
                break;
            }
            MeetingEvent::Error { code, message } => {
                return Err(format!("{code}: {message}"));
            }
            MeetingEvent::NetworkExit(m) => return Err(format!("network: {m}")),
            MeetingEvent::Idle => continue,
            other => log::debug!("[meetings] pre-ready event: {other:?}"),
        }
    }
    if !got_ready {
        log::warn!("[meetings] handshake timeout: no Ready within 8s");
        return Err("handshake timeout: no Ready within 8s".into());
    }
    log::info!(
        "[meetings] handshake ok session_id={:?} provider={provider_id}",
        session_id,
    );

    let _ = app.emit(
        EVENT_READY,
        ReadyPayload {
            meeting_id: args.meeting_id.clone(),
            session_id,
            provider: provider_id.clone(),
        },
    );

    // 握手成功后才开文件，避免握手失败留下空文件（继续录制则是避免动到原来的文件）。
    let identify_speakers = args.identify_speakers && voiceprint::is_installed(&app);
    let recorder = match &args.continue_from {
        None => Recorder::create(
            app.clone(),
            args.meeting_id.clone(),
            paths.files,
            identify_speakers,
        ),
        Some(previous) => Recorder::continue_from(
            app.clone(),
            args.meeting_id.clone(),
            paths.files,
            previous.started_at_ms,
            identify_speakers,
        ),
    }?;

    let paused = Arc::new(AtomicBool::new(false));
    let (audio_tx, audio_rx) = mpsc::channel::<Vec<u8>>();

    let elapsed_baseline_ms = args.continue_from.as_ref().map_or(0, |c| c.duration_ms);
    let app_for_worker = app.clone();
    let meeting_id_for_worker = args.meeting_id.clone();
    let paused_for_worker = paused.clone();
    let provider_for_worker = provider.clone();
    let preflight = (provider_id == crate::asr::meeting::saas::PROVIDER_ID)
        .then(|| saas_reconnect_preflight(&app));
    let handle = thread::Builder::new()
        .name("openspeech-meetings".into())
        .spawn(move || {
            event_pump(
                app_for_worker,
                meeting_id_for_worker,
                session,
                audio_rx,
                paused_for_worker,
                provider_for_worker,
                session_config,
                preflight,
                recorder,
            )
        })
        .map_err(|e| format!("spawn meetings worker: {e}"))?;

    // 握手成功、worker 已起才开系统声音：失败只降级为只录麦克风，不影响会议开始。
    let want_system_audio = args.capture_system_audio.unwrap_or(true);
    let system_audio = if want_system_audio {
        system_audio::start()
    } else {
        None
    };

    {
        let mut slot = active_slot().lock().map_err(|e| e.to_string())?;
        *slot = Some(ActiveMeeting {
            meeting_id: args.meeting_id.clone(),
            provider_id,
            audio_tx,
            paused,
            worker: Some(handle),
            started_at: Instant::now(),
            elapsed_baseline_ms,
            audio_rel_path: paths.audio_rel.clone(),
            transcript_rel_path: paths.transcript_rel.clone(),
            want_system_audio,
            system_audio,
            mic_watch: MicWatch::new(Instant::now()),
        });
    }
    spawn_mic_watchdog(app.clone(), args.meeting_id.clone());

    let _ = app.emit(
        EVENT_STATUS,
        StatusPayload {
            meeting_id: args.meeting_id,
            status: MeetingStatus::Active,
            elapsed_ms: elapsed_baseline_ms,
        },
    );

    Ok(MeetingStartResult {
        audio_path: paths.audio_rel,
        transcript_path: paths.transcript_rel,
    })
}

/// audio callback / 测试代码喂 PCM16 LE 帧的入口。无激活会议时无 op。
/// 暂停态时丢帧（不是错误，前端 pause 后 cpal 仍在跑），避免污染识别。
/// 锁内只 clone Sender 句柄 + 读 atomic，零阻塞：worker 不再共享这把锁。
pub fn try_send_audio_pcm16(pcm16: Vec<u8>) {
    let Ok(mut slot) = active_slot().try_lock() else {
        return;
    };
    let Some(a) = slot.as_mut() else { return };
    if a.paused.load(Ordering::Relaxed) {
        return;
    }
    a.mic_watch.on_frame(Instant::now());
    // 累计帧/字节，每 ~1 秒 (96 帧 ≈ 1024ms 取整) 打一行，让肉眼能看到流量节奏。
    // 静音帧也照样灌（cpal callback 不区分），所以即使没说话这里也会持续累计。
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    static FRAMES: AtomicUsize = AtomicUsize::new(0);
    static BYTES: AtomicU64 = AtomicU64::new(0);
    let n = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
    BYTES.fetch_add(pcm16.len() as u64, Ordering::Relaxed);
    if n == 1 {
        log::info!(
            "[meetings] first PCM16 frame fanout to meeting session ({}B)",
            pcm16.len()
        );
    } else if n % 96 == 0 {
        log::info!(
            "[meetings] audio progress frames={n} bytes={}",
            BYTES.load(Ordering::Relaxed)
        );
    }
    a.forward_audio(pcm16);
}

impl ActiveMeeting {
    /// 麦克风帧是主时钟：在这里把同等时长的系统声音叠上去，ASR 与 OGG 拿到同一份混音。
    fn forward_audio(&self, mut pcm16: Vec<u8>) {
        if self.system_audio.is_some() {
            system_audio::mix_into_pcm16(&mut pcm16);
        }
        let _ = self.audio_tx.send(pcm16);
    }
}

/// 看护一场会议的麦克风，规则见 `mic_watch.rs`。会议结束（slot 清空 / 换成别的会议）
/// 后自行退出；不持有 `audio_tx`，否则 worker 永远等不到通道断开。
fn spawn_mic_watchdog<R: Runtime>(app: AppHandle<R>, meeting_id: String) {
    let spawned = thread::Builder::new()
        .name("openspeech-meetings-mic".into())
        .spawn(move || {
            let restarting = Arc::new(AtomicBool::new(false));
            loop {
                thread::sleep(mic_watch::TICK);
                let actions = {
                    let mut slot = active_slot().lock().unwrap_or_else(|e| e.into_inner());
                    let Some(a) = slot.as_mut().filter(|a| a.meeting_id == meeting_id) else {
                        return;
                    };
                    if a.paused.load(Ordering::Relaxed) {
                        continue;
                    }
                    let actions = a.mic_watch.tick(Instant::now());
                    if let Some(gap) = actions.pad {
                        a.forward_audio(mic_watch::silence(gap));
                    }
                    actions
                };
                if let Some(lost) = actions.lost_changed {
                    log::warn!("[meetings] microphone lost={lost}");
                    let _ = app.emit(
                        EVENT_MIC,
                        MicPayload {
                            meeting_id: meeting_id.clone(),
                            lost,
                        },
                    );
                }
                if actions.restart && !restarting.swap(true, Ordering::AcqRel) {
                    restart_mic_in_background(app.clone(), restarting.clone());
                }
            }
        });
    if let Err(e) = spawned {
        log::warn!("[meetings] spawn mic watchdog failed: {e}");
    }
}

/// 开流最多要等 3 秒（蓝牙耳机更久），放在独立线程，不耽误看门狗继续补静音。
fn restart_mic_in_background<R: Runtime>(app: AppHandle<R>, restarting: Arc<AtomicBool>) {
    let done = restarting.clone();
    let spawned = thread::Builder::new()
        .name("openspeech-meetings-mic-restart".into())
        .spawn(move || {
            match crate::audio::restart_meeting_input(app) {
                Ok(()) => log::info!("[meetings] microphone stream reopened"),
                Err(e) => log::warn!("[meetings] reopen microphone failed: {e}"),
            }
            done.store(false, Ordering::Release);
        });
    if let Err(e) = spawned {
        log::warn!("[meetings] spawn mic restart failed: {e}");
        restarting.store(false, Ordering::Release);
    }
}

#[tauri::command]
pub fn meeting_pause<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    let mut slot = active_slot().lock().map_err(|e| e.to_string())?;
    let a = slot.as_mut().ok_or("no active meeting")?;
    let mut stopped_system_audio = None;
    if !a.paused.load(Ordering::Relaxed) {
        a.paused.store(true, Ordering::Relaxed);
        stopped_system_audio = a.system_audio.take();
        // 累计已运行的时间作为 baseline，下一次 resume 重新计时。
        a.elapsed_baseline_ms += a.started_at.elapsed().as_millis() as u64;
    }
    let payload = StatusPayload {
        meeting_id: a.meeting_id.clone(),
        status: MeetingStatus::Paused,
        elapsed_ms: a.elapsed_baseline_ms,
    };
    drop(slot);
    // 锁外停采集：AudioDeviceStop / 线程 join 有几毫秒，别让麦克风 fanout 的 try_lock 落空。
    drop(stopped_system_audio);
    let _ = app.emit(EVENT_STATUS, payload);
    Ok(())
}

#[tauri::command]
pub fn meeting_resume<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    let mut slot = active_slot().lock().map_err(|e| e.to_string())?;
    let a = slot.as_mut().ok_or("no active meeting")?;
    let mut restart_system_audio = false;
    if a.paused.load(Ordering::Relaxed) {
        a.mic_watch.reset(Instant::now());
        a.paused.store(false, Ordering::Relaxed);
        a.started_at = Instant::now();
        restart_system_audio = a.want_system_audio && a.system_audio.is_none();
    }
    let meeting_id = a.meeting_id.clone();
    let payload = StatusPayload {
        meeting_id: meeting_id.clone(),
        status: MeetingStatus::Active,
        elapsed_ms: a.elapsed_baseline_ms,
    };
    drop(slot);
    if restart_system_audio {
        // 锁外开采集（建 tap / 开流要几十毫秒）；开好后确认会议还是这一场、且没被
        // 再次暂停才装回去，否则直接 drop 掉。
        let sys = system_audio::start();
        let mut slot = active_slot().lock().map_err(|e| e.to_string())?;
        if let Some(a) = slot.as_mut()
            && a.meeting_id == meeting_id
            && !a.paused.load(Ordering::Relaxed)
            && a.system_audio.is_none()
        {
            a.system_audio = sys;
        }
    }
    let _ = app.emit(EVENT_STATUS, payload);
    Ok(())
}

/// meeting_stop 的返回值：duration + audio/transcript 相对路径。
/// 前端拿 audio_path 直接 UPDATE history.audio_path，replace 原来 stopRecordingAndSave 的角色。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingStopResult {
    pub duration_ms: u64,
    pub audio_path: String,
    pub transcript_path: String,
    /// Rust 侧是否已经把 history 主行落库。前端见 true 就跳过自己那次 insert，
    /// 只补 speaker_names / 译文这些增量字段。
    pub history_inserted: bool,
    /// 按声纹自动认出的说话人。
    pub identified_speakers: Vec<IdentifiedSpeaker>,
}

/// `persist` = 这场会议要不要由 Rust 直接落 history 主行。
///
/// - `Some(true)`：正常结束且用户开着历史保留 → Rust 在 finalize 后立刻落库。
///   这一步是为了不再依赖「前端拿到返回值之后还能正常跑完」——IPC 抖动、JS 异常、
///   webview 被杀都发生在这一步之后，而那正是 0.2.51 之前整场会议凭空消失的原因。
/// - `Some(false)` / `None`：cancel 路径，或不认识这个参数的旧版前端 → 只 finalize
///   文件，落库仍归前端。默认 false 而不是 true：老前端 cancel 时同样不传参，
///   默认 true 会给「用户主动取消的会议」误插一行。
#[tauri::command]
pub async fn meeting_stop<R: Runtime>(
    app: AppHandle<R>,
    persist: Option<bool>,
) -> Result<MeetingStopResult, String> {
    let app_blocking = app.clone();
    let outcome = tauri::async_runtime::spawn_blocking(move || meeting_stop_impl(app_blocking))
        .await
        .map_err(|e| format!("meeting_stop join: {e}"))??;
    let StopOutcome {
        mut result,
        meeting_id,
        provider_kind,
    } = outcome;

    if persist.unwrap_or(false) {
        match persist_meeting_history(&app, &result, &meeting_id, &provider_kind).await {
            Ok(inserted) => result.history_inserted = inserted,
            // 落库失败不能反过来把 stop 判死：音频与逐字稿都已完好落盘，后面还有
            // 前端自己的 insert、以及下次启动的孤儿扫描两道兜底。
            Err(e) => log::warn!("[meetings] persist history on stop failed: {e}"),
        }
    }
    Ok(result)
}

/// meeting_stop_impl 的返回：给前端的结果 + 落库要用、但没必要外传的字段。
struct StopOutcome {
    result: MeetingStopResult,
    meeting_id: String,
    provider_kind: String,
}

fn meeting_stop_impl<R: Runtime>(app: AppHandle<R>) -> Result<StopOutcome, String> {
    let (worker_handle, meeting_id, total_ms, audio_path, transcript_path, provider_kind) = {
        let mut slot = active_slot().lock().map_err(|e| e.to_string())?;
        let mut a = slot.take().ok_or("no active meeting")?;
        let total_ms = a.elapsed_baseline_ms
            + if a.paused.load(Ordering::Relaxed) {
                0
            } else {
                a.started_at.elapsed().as_millis() as u64
            };
        // drop a → drop audio_tx → worker 在 try_recv 拿到 Disconnected 后调 session.finish()
        // → worker 退出前 finalize writers（flush OGG EOS page、jsonl flush）
        (
            a.worker.take(),
            a.meeting_id,
            total_ms,
            a.audio_rel_path,
            a.transcript_rel_path,
            a.provider_id,
        )
    };

    // worker 会在拿到 EndOfStream / NetworkExit 后自然退出；这里 join 兜底
    let identified_speakers = worker_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    let _ = app.emit(
        EVENT_STATUS,
        StatusPayload {
            meeting_id: meeting_id.clone(),
            status: MeetingStatus::Stopped,
            elapsed_ms: total_ms,
        },
    );
    let _ = app.emit(EVENT_END, meeting_id.clone());
    Ok(StopOutcome {
        result: MeetingStopResult {
            duration_ms: total_ms,
            audio_path,
            transcript_path,
            history_inserted: false,
            identified_speakers,
        },
        meeting_id,
        provider_kind,
    })
}

// ---------- stop 兜底落库 ----------
//
// 历史上 history 行只由前端在拿到 meeting_stop 返回值之后插入。那一步排在 IPC
// 之后，前端任何一次异常（invoke reject、JS 抛错、webview 被杀）都会让整场会议
// 只剩下磁盘上的 ogg + jsonl，历史列表里查无此人——只能等下次启动的孤儿扫描。
// 这里把落库挪到 finalize 之后、返回之前：跨过 IPC 边界时，行已经在库里了。

/// 从已 finalize 的 jsonl 拼回主历史 text——与前端 `buildPlainTranscript` 同语义：
/// 只取正文行、trim、丢掉空串、按行 join。
///
/// 译文行形如 `{"sentenceId":N,"translation":"..."}`（stop 之后前端才 append），
/// 没有 text 字段，在这里被跳过。
fn plain_transcript_from_jsonl(abs: &std::path::Path) -> Result<String, String> {
    let raw = std::fs::read_to_string(abs).map_err(|e| format!("read {}: {e}", abs.display()))?;
    let mut out: Vec<String> = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // 单行坏 JSON 不该毁掉整场会议——跳过继续读下一行。
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let Some(text) = v.get("text").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let text = text.trim();
        if !text.is_empty() {
            out.push(text.to_owned());
        }
    }
    Ok(out.join("\n"))
}

/// 落一行 `type='meeting'` 的 history。返回是否真的插入了——一句话都没识别出来的
/// 空会议不建记录，与前端 `hasContent` 口径一致。
///
/// 复用 tauri-plugin-sql 的连接池而不是自己再开一个：同一个 SQLite 文件被两个
/// pool 并发写会撞 `database is locked`，且迁移到第几版只有插件那份连接说得准。
/// 插件的 pool 要等前端 `Database.load()` 之后才在 map 里，会议能开起来就说明
/// 前端早就 load 过了；真没有就报错交给上层降级。
///
/// 行已存在 = 继续录制：只更新内容相关的列，标题、说话人名字、收藏、会议时间都保留。
async fn persist_meeting_history<R: Runtime>(
    app: &AppHandle<R>,
    result: &MeetingStopResult,
    meeting_id: &str,
    provider_kind: &str,
) -> Result<bool, String> {
    let sub = validated_transcript_subpath(&result.transcript_path)?;
    let abs = db::recordings_dir(app)?.join(sub);
    let text = plain_transcript_from_jsonl(&abs)?;
    if text.is_empty() {
        log::info!("[meetings] history insert skipped: empty transcript ({meeting_id})");
        return Ok(false);
    }

    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| format!("clock before epoch: {e}"))?
        .as_millis() as i64;

    let instances = app.state::<tauri_plugin_sql::DbInstances>();
    let map = instances.0.read().await;
    let pool = map
        .get(db::DB_URL)
        .ok_or_else(|| format!("db not loaded: {}", db::DB_URL))?;
    // 只开了 sqlite feature 时 DbPool 只有一个变体，这个 let-else 是不可反驳的；
    // 保留分支是为了将来插件多开一种 driver 时不用回头改这里。
    #[allow(irrefutable_let_patterns)]
    let tauri_plugin_sql::DbPool::Sqlite(pool) = pool else {
        return Err("unexpected non-sqlite pool".into());
    };

    sqlx::query(
        r#"
INSERT INTO history (
    id, type, text, status, duration_ms, created_at,
    audio_path, transcript_path, provider_kind, meeting_id
) VALUES (?1, 'meeting', ?2, 'success', ?3, ?4, ?5, ?6, ?7, ?8)
ON CONFLICT(id) DO UPDATE SET
    text = excluded.text,
    duration_ms = excluded.duration_ms,
    audio_path = excluded.audio_path,
    transcript_path = excluded.transcript_path
"#,
    )
    .bind(meeting_id)
    .bind(&text)
    .bind(result.duration_ms as i64)
    .bind(created_at)
    .bind(&result.audio_path)
    .bind(&result.transcript_path)
    .bind(provider_kind)
    .bind(meeting_id)
    .execute(pool)
    .await
    .map_err(|e| format!("save meeting history: {e}"))?;
    log::info!(
        "[meetings] history saved from rust ({meeting_id}, {} chars)",
        text.chars().count()
    );
    Ok(true)
}

/// SaaS 重连前先确保 access token 没过期：断网时 SDK 的后台续期跑不成，
/// 网络恢复时 token 很可能已经过期，直接握手必 401。
fn saas_reconnect_preflight<R: Runtime>(app: &AppHandle<R>) -> Preflight {
    let app = app.clone();
    let ol: SharedOpenLoaf = app.state::<SharedOpenLoaf>().inner().clone();
    Arc::new(move || {
        match tauri::async_runtime::block_on(ol.ensure_access_token_fresh()) {
            RefreshOutcome::Refreshed => Ok(()),
            // 网还没通：这次不握手，等下一轮退避。
            RefreshOutcome::Network => {
                Err(ConnectFailure::Retry("token refresh: network/5xx".into()))
            }
            RefreshOutcome::AuthLost => {
                handle_session_expired(&app, &ol);
                Err(ConnectFailure::Fatal {
                    code: ERR_NOT_AUTHENTICATED.into(),
                    message: "SaaS session expired during meeting reconnect".into(),
                })
            }
        }
    })
}

// ---------- Worker：把 vendor 事件转成前端 emit ----------
//
// 单线程独占 session：从 audio_rx 排空所有待发音频帧，再短超时拉一个事件 emit。
// 不持全局锁——audio fanout 的 try_lock 现在永远拿得到。
//
// NetworkExit 时会议不结束，进入掉线续录（见 `reconnect.rs`）：
//   1) drop 当前 session，结转 sentence_id_offset
//   2) 麦克风帧照常写 OGG，后台按指数退避反复握手，不设次数上限
//   3) 连上后按 OGG 实际写入时长锚定 time_offset，新 session 的字幕从这里续接
//
// vendor 协议层 Error（鉴权 / 余额 / 引擎未授权）一律不重连，它们重试也没用。
//
// 返回按声纹自动认出的说话人。
#[allow(clippy::too_many_arguments)]
fn event_pump<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
    mut session: Box<dyn MeetingSession>,
    audio_rx: Receiver<Vec<u8>>,
    paused: Arc<AtomicBool>,
    provider: Arc<dyn MeetingAsrProvider>,
    config: MeetingSessionConfig,
    preflight: Option<Preflight>,
    mut recorder: Recorder<R>,
) -> Vec<IdentifiedSpeaker> {
    let mut offsets = SessionOffsets {
        sentence_id: recorder.first_sentence_id(),
        time_ms: recorder.position_ms(),
        max_sentence_id: -1,
    };
    let end = |recorder: Recorder<R>| {
        let identified = recorder.finish();
        let _ = app.emit(EVENT_END, meeting_id.clone());
        identified
    };
    let fail = |recorder: Recorder<R>, code, message| {
        let identified = recorder.finish();
        emit_error(&app, &meeting_id, code, message);
        identified
    };

    loop {
        let exit = run_session(
            &mut session,
            &audio_rx,
            &paused,
            &mut offsets,
            &mut recorder,
        );

        // 掉线 / 暂停都要换 session：先 drop 旧的（关 WS），再决定怎么重连。
        let dropped_reason = match exit {
            SessionExit::EndOfStream => return end(recorder),
            SessionExit::Error { code, message } => return fail(recorder, code, message),
            SessionExit::NetworkExit(reason) => {
                log::warn!("[meetings] session dropped, keep recording offline: {reason}");
                Some(reason)
            }
            SessionExit::Paused => None,
        };
        drop(session);

        if dropped_reason.is_none() {
            // 用户暂停：等 resume（paused→false）或 stop（audio_tx 断开）。
            // 暂停时 fanout 已经丢帧，这里只用 try_recv 探测断开。
            let resumed = loop {
                if !paused.load(Ordering::Relaxed) {
                    break true;
                }
                if let Err(TryRecvError::Disconnected) = audio_rx.try_recv() {
                    break false;
                }
                recorder.poll_speakers();
                thread::sleep(Duration::from_millis(100));
            };
            if !resumed {
                return end(recorder);
            }
        }

        let is_network_drop = dropped_reason.is_some();
        let outcome = stay_offline_until_reconnected(
            OfflineRequest {
                provider: &provider,
                config: &config,
                preflight: preflight.as_ref(),
                audio_rx: &audio_rx,
                paused: &paused,
                policy: ReconnectPolicy::DEFAULT,
                // 掉线后先退避一下再连；暂停恢复立即连。
                first_delay: if is_network_drop {
                    ReconnectPolicy::DEFAULT.backoff(1)
                } else {
                    Duration::ZERO
                },
                dropped_reason,
            },
            &mut |pcm| recorder.write_audio(pcm),
            &mut |notice| emit_reconnect_notice(&app, &meeting_id, notice),
        );
        match outcome {
            OfflineOutcome::Online(new_session) => {
                session = new_session;
                recorder.start_new_session();
                // 锚到 OGG 实际写入时长（含掉线 / 握手期间写盘的音频）：新 session 的
                // 字幕 start_ms 从这里续接，与 OGG 中新音频的位置精确对齐。
                offsets.start_new_session(recorder.position_ms());
            }
            // 断网中结束会议：正常收尾，已录音频与已识别字幕照常保存。
            OfflineOutcome::Stopped => return end(recorder),
            OfflineOutcome::Fatal { code, message } => return fail(recorder, code, message),
        }
    }
}

/// 云端每次连接都从第 0 句、第 0 毫秒重新计数，换算成整场会议的编号和时间。
struct SessionOffsets {
    sentence_id: i64,
    time_ms: u64,
    /// 本次连接见过的最大句子编号；-1 = 还没有。
    max_sentence_id: i64,
}

impl SessionOffsets {
    fn start_new_session(&mut self, position_ms: u64) {
        self.sentence_id += self.max_sentence_id + 1;
        self.max_sentence_id = -1;
        self.time_ms = position_ms;
    }

    fn apply(&mut self, mut segment: MeetingSegment) -> MeetingSegment {
        self.max_sentence_id = self.max_sentence_id.max(segment.sentence_id);
        segment.sentence_id += self.sentence_id;
        segment.start_ms = segment.start_ms.saturating_add(self.time_ms);
        segment.end_ms = segment.end_ms.saturating_add(self.time_ms);
        segment
    }
}

fn emit_error<R: Runtime>(app: &AppHandle<R>, meeting_id: &str, code: String, message: String) {
    let _ = app.emit(
        EVENT_ERROR,
        ErrorPayload {
            meeting_id: meeting_id.to_string(),
            code,
            message,
        },
    );
}

fn emit_reconnect_notice<R: Runtime>(app: &AppHandle<R>, meeting_id: &str, notice: OfflineNotice) {
    let (phase, attempt, reason) = match notice {
        OfflineNotice::Backoff { attempt, reason } => (ReconnectPhase::Backoff, attempt, reason),
        OfflineNotice::Connecting { attempt } => {
            (ReconnectPhase::Connecting, attempt, String::new())
        }
        OfflineNotice::Recovered { attempt } => (ReconnectPhase::Recovered, attempt, String::new()),
    };
    let _ = app.emit(
        EVENT_RECONNECTING,
        ReconnectPayload {
            meeting_id: meeting_id.to_string(),
            phase,
            attempt,
            max_attempts: RECONNECT_UNLIMITED,
            reason,
        },
    );
}

enum SessionExit {
    EndOfStream,
    Error {
        code: String,
        message: String,
    },
    NetworkExit(String),
    /// 用户暂停：worker 主动放弃当前 session（关 WS，避免服务端 idle 超时 4008），
    /// 但不结束会议；event_pump 等 resume 后用 offset 重建续接。
    Paused,
}

fn run_session<R: Runtime>(
    session: &mut Box<dyn MeetingSession>,
    audio_rx: &Receiver<Vec<u8>>,
    paused: &AtomicBool,
    offsets: &mut SessionOffsets,
    recorder: &mut Recorder<R>,
) -> SessionExit {
    let mut finished = false;
    let mut finish_deadline: Option<Instant> = None;
    loop {
        // 用户暂停：主动退出让 event_pump 关闭 session 并在 resume 时重建——否则服务端
        // idle 15s 后会发 4008（"客户端超过15秒未发送音频"）把整场会议判死。
        if !finished && paused.load(Ordering::Relaxed) {
            return SessionExit::Paused;
        }
        // 1) 排空 audio queue 灌进 session，同时把 PCM 编码追加到本地 OGG。
        //    暂停时前端已 stopAudioLevel 停掉 cpal 采集，正常无帧到达；下方 send_audio
        //    的 paused gate 是防御：共享 stream 被其他 holder 占着没真停时，丢帧不识别。
        loop {
            match audio_rx.try_recv() {
                Ok(pcm) => {
                    recorder.write_audio(&pcm);
                    if !paused.load(Ordering::Relaxed) {
                        if let Err(e) = session.send_audio(pcm) {
                            log::warn!("[meetings] send_audio failed: {e}");
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if !finished {
                        let _ = session.finish();
                        finished = true;
                        finish_deadline = Some(Instant::now() + Duration::from_secs(15));
                    }
                    break;
                }
            }
        }

        // 2) 短超时拉一个事件——保证频繁回到第 1 步排音频。
        let ev = session.next_event(Duration::from_millis(50));
        recorder.poll_speakers();
        match ev {
            MeetingEvent::SegmentPartial(s) => recorder.partial(offsets.apply(s)),
            MeetingEvent::SegmentFinal(s) => recorder.finalized(offsets.apply(s)),
            MeetingEvent::Error { code, message } => {
                return SessionExit::Error { code, message };
            }
            MeetingEvent::NetworkExit(m) => return SessionExit::NetworkExit(m),
            MeetingEvent::EndOfStream => return SessionExit::EndOfStream,
            MeetingEvent::Ready { .. } => {} // 二次 Ready 极少见，忽略
            MeetingEvent::DecodeRecoverable(m) => {
                log::warn!("[meetings] decode recoverable: {m}");
            }
            MeetingEvent::Idle => {}
        }

        // 3) 已 finish 但服务端不发 EndOfStream（极少见）—— 兜底超时退出。
        if let Some(d) = finish_deadline {
            if Instant::now() > d {
                log::warn!("[meetings] finish timeout, exiting worker");
                return SessionExit::EndOfStream;
            }
        }
    }
}

// ---------- 孤儿扫描 ----------
//
// 会议中途进程被杀（webview OOM、用户强退、系统断电）时：
//   - audio writer 已经在 worker 内 push_pcm16 写盘，BufWriter 内最多丢几 KB
//   - transcript appender 每段 final 都 flush，已识别段全部落地
//   - **但** history 行因为前端没机会调 insertMeetingHistory，没插入
//
// 启动时枚举 recordings/<date>/*.jsonl，前端拿这个 list 对照 history 表，
// 缺失的就读 jsonl 拼回一条 status='recovered' 的 history 行。
//
// 只返回路径不读内容——读 jsonl 走前端已有 meeting_transcript_load 通道，
// 避免在 Rust 端再写一遍同样的解析逻辑。

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OrphanCandidate {
    /// 从文件名解出的 meeting_id（去掉 .jsonl 后缀）。
    pub meeting_id: String,
    /// 形如 "recordings/2026-05-19/<id>.jsonl"，前端可直接传给 meeting_transcript_load。
    pub transcript_path: String,
    /// 形如 "recordings/2026-05-19/<id>.ogg"——可能不存在（writer 创建失败 / 旧版数据）。
    pub audio_path: Option<String>,
    /// 文件 mtime 毫秒，给前端排序/展示用。
    pub mtime_ms: Option<i64>,
}

#[tauri::command]
pub fn meeting_scan_orphans<R: Runtime>(
    app: AppHandle<R>,
    dates: Vec<String>,
) -> Result<Vec<OrphanCandidate>, String> {
    let base = db::recordings_dir(&app)?;
    let mut out = Vec::new();
    for date in dates {
        if !is_valid_date_segment(&date) {
            continue;
        }
        let day_dir = base.join(&date);
        let Ok(entries) = std::fs::read_dir(&day_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".jsonl") else {
                continue;
            };
            // meeting_id 校验：start 时同样的规则——防止有人手动塞奇怪文件名进来
            if stem.is_empty() || stem.contains("..") {
                continue;
            }
            let transcript_path = format!("recordings/{date}/{stem}.jsonl");
            let ogg_abs = day_dir.join(format!("{stem}.ogg"));
            let audio_path = if ogg_abs.exists() {
                Some(format!("recordings/{date}/{stem}.ogg"))
            } else {
                None
            };
            let mtime_ms = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64);
            out.push(OrphanCandidate {
                meeting_id: stem.to_string(),
                transcript_path,
                audio_path,
                mtime_ms,
            });
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveredContinuation {
    pub meeting_id: String,
    pub transcript_path: String,
    /// 合并后的录音时长。
    pub duration_ms: u64,
}

/// 「继续录制」途中崩溃 / 强退留下的半段录音并回原录音。前端启动时调一次，再据返回值
/// 更新 history 行。扫全部日期目录：被继续的可能是很久以前的会议。
#[tauri::command]
pub async fn meeting_recover_continuations<R: Runtime>(
    app: AppHandle<R>,
) -> Result<Vec<RecoveredContinuation>, String> {
    let base = db::recordings_dir(&app)?;
    // webview 重载也会走到这里，正在续录的那场不能动。
    let active = active_slot()
        .lock()
        .map_err(|e| e.to_string())?
        .as_ref()
        .map(|a| a.meeting_id.clone());
    tauri::async_runtime::spawn_blocking(move || recover_continuations(&base, active.as_deref()))
        .await
        .map_err(|e| format!("recover continuations join: {e}"))
}

fn recover_continuations(
    base: &std::path::Path,
    active: Option<&str>,
) -> Vec<RecoveredContinuation> {
    let Ok(days) = std::fs::read_dir(base) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for day in days.flatten() {
        let Some(date) = day.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_valid_date_segment(&date) {
            continue;
        }
        for audio in ogg_join::interrupted_in(&day.path()) {
            let Some(id) = audio.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if active == Some(id) {
                continue;
            }
            match ogg_join::absorb_continuation(&audio).and_then(|_| ogg_join::duration_ms(&audio))
            {
                Ok(duration_ms) => out.push(RecoveredContinuation {
                    meeting_id: id.to_owned(),
                    transcript_path: format!("recordings/{date}/{id}.jsonl"),
                    duration_ms,
                }),
                Err(e) => log::warn!("[meetings] recover continuation {id} failed: {e}"),
            }
        }
    }
    out
}

// ---------- 时间轴文件（jsonl）IO ----------
//
// 会议时间轴跟音频文件并列放：`recordings/<yyyy-MM-dd>/<id>.jsonl`，每行一个
// JSON segment。append-only + 整段读 + 不修改的访问模式不该走 SQLite 关系表。
// 复用 audio 那套相对路径白名单（防任意文件读写）。

fn validated_transcript_subpath(p: &str) -> Result<PathBuf, String> {
    let Some(rest) = p.strip_prefix("recordings/") else {
        return Err("transcript_path must start with recordings/".into());
    };
    if rest.is_empty() || rest.contains('\\') || rest.contains("..") {
        return Err("invalid transcript_path".into());
    }
    let segs: Vec<&str> = rest.split('/').collect();
    let (date, filename) = match segs.as_slice() {
        [filename] => (None, *filename),
        [date, filename] => (Some(*date), *filename),
        _ => return Err("invalid transcript_path".into()),
    };
    if let Some(d) = date {
        if !is_valid_date_segment(d) {
            return Err("invalid date segment in transcript_path".into());
        }
    }
    if !filename.to_ascii_lowercase().ends_with(".jsonl") {
        return Err("transcript_path must end with .jsonl".into());
    }
    let mut out = PathBuf::new();
    if let Some(d) = date {
        out.push(d);
    }
    out.push(filename);
    Ok(out)
}

/// `history.transcript_path` → 磁盘上的绝对路径。
pub(crate) fn transcript_file<R: Runtime>(
    app: &AppHandle<R>,
    transcript_path: &str,
) -> Result<PathBuf, String> {
    Ok(db::recordings_dir(app)?.join(validated_transcript_subpath(transcript_path)?))
}

/// `history.audio_path` → 磁盘上的绝对路径。
pub(crate) fn recording_file<R: Runtime>(
    app: &AppHandle<R>,
    audio_path: &str,
) -> Result<PathBuf, String> {
    let sub = crate::audio::validated_recording_subpath(audio_path)?;
    Ok(db::recordings_dir(app)?.join(sub))
}

fn validated_meeting_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.contains('/')
        || id.contains('\\')
        || id.contains('\0')
        || id.contains("..")
    {
        return Err("invalid meeting_id".into());
    }
    Ok(())
}

/// 写一场会议的时间轴 jsonl，返回 history.transcript_path 用的相对路径。
/// payload 由前端拼好（每行一个 JSON）；Rust 不解析内容，只校验 id / 写文件。
#[tauri::command]
pub fn meeting_transcript_write<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
    date: String,
    payload: String,
) -> Result<String, String> {
    validated_meeting_id(&meeting_id)?;
    if !is_valid_date_segment(&date) {
        return Err("invalid date".into());
    }
    let day_dir = db::ensure_recordings_dir(&app)?.join(&date);
    std::fs::create_dir_all(&day_dir).map_err(|e| format!("mkdir {}: {e}", day_dir.display()))?;
    let abs = day_dir.join(format!("{meeting_id}.jsonl"));
    std::fs::write(&abs, payload).map_err(|e| format!("write {}: {e}", abs.display()))?;
    Ok(format!("recordings/{date}/{meeting_id}.jsonl"))
}

/// 读 jsonl 原文（前端自己 split + JSON.parse）。
#[tauri::command]
pub fn meeting_transcript_load<R: Runtime>(
    app: AppHandle<R>,
    transcript_path: String,
) -> Result<String, String> {
    let sub = validated_transcript_subpath(&transcript_path)?;
    let abs = db::recordings_dir(&app)?.join(sub);
    std::fs::read_to_string(&abs).map_err(|e| format!("read {}: {e}", abs.display()))
}

/// 删除 jsonl 文件（idempotent，不存在视为成功）。
#[tauri::command]
pub fn meeting_transcript_delete<R: Runtime>(
    app: AppHandle<R>,
    transcript_path: String,
) -> Result<(), String> {
    let sub = validated_transcript_subpath(&transcript_path)?;
    let abs = db::recordings_dir(&app)?.join(sub);
    match std::fs::remove_file(&abs) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("delete {}: {e}", abs.display())),
    }
}

/// 双语翻译的译文行 append 入参（前端逐段翻完，会议 stop 后批量落库）。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranslationAppendItem {
    sentence_id: i64,
    translation: String,
}

#[derive(serde::Serialize)]
struct TranslationLine<'a> {
    #[serde(rename = "sentenceId")]
    sentence_id: i64,
    translation: &'a str,
}

/// 把译文以 append 模式补写进已 finalize 的会议 jsonl（每行 `{sentenceId, translation}`）。
/// 不 truncate、不碰原文行；读取时按 sentenceId 合并。文件不存在直接报错（不该发生）。
#[tauri::command]
pub fn meeting_translation_append<R: Runtime>(
    app: AppHandle<R>,
    transcript_path: String,
    items: Vec<TranslationAppendItem>,
) -> Result<(), String> {
    if items.is_empty() {
        return Ok(());
    }
    let sub = validated_transcript_subpath(&transcript_path)?;
    let abs = db::recordings_dir(&app)?.join(sub);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&abs)
        .map_err(|e| format!("open append {}: {e}", abs.display()))?;
    use std::io::Write as _;
    let mut buf = String::new();
    for it in &items {
        let line = TranslationLine {
            sentence_id: it.sentence_id,
            translation: &it.translation,
        };
        let json = serde_json::to_string(&line).map_err(|e| format!("serialize: {e}"))?;
        buf.push_str(&json);
        buf.push('\n');
    }
    file.write_all(buf.as_bytes())
        .map_err(|e| format!("append {}: {e}", abs.display()))?;
    file.flush().map_err(|e| format!("flush: {e}"))?;
    Ok(())
}

// dest_path 由前端 plugin-dialog::save() 给出（系统 Save 对话框选的绝对路径）；
// content 已是拼好的 Markdown，Rust 不解析格式只负责落盘。
#[tauri::command]
pub fn meeting_export_markdown(content: String, dest_path: String) -> Result<(), String> {
    if dest_path.is_empty() {
        return Err("dest_path is empty".into());
    }
    std::fs::write(&dest_path, content).map_err(|e| format!("write {dest_path}: {e}"))
}

// AI 纪要落盘到 jsonl 旁边的 `<id>.summary.md`——结构跟 transcript 一致：跟音频
// 同目录、跟 history 表关联（不进 SQLite，避免单行体积膨胀）。删除会议时由
// frontend 协同清理（jsonl 配套删除）。
fn validated_summary_subpath(p: &str) -> Result<PathBuf, String> {
    let Some(rest) = p.strip_prefix("recordings/") else {
        return Err("summary_path must start with recordings/".into());
    };
    if rest.is_empty() || rest.contains('\\') || rest.contains("..") {
        return Err("invalid summary_path".into());
    }
    let segs: Vec<&str> = rest.split('/').collect();
    let (date, filename) = match segs.as_slice() {
        [filename] => (None, *filename),
        [date, filename] => (Some(*date), *filename),
        _ => return Err("invalid summary_path".into()),
    };
    if let Some(d) = date {
        if !is_valid_date_segment(d) {
            return Err("invalid date segment in summary_path".into());
        }
    }
    let lower = filename.to_ascii_lowercase();
    if !lower.ends_with(".summary.md") {
        return Err("summary_path must end with .summary.md".into());
    }
    let mut out = PathBuf::new();
    if let Some(d) = date {
        out.push(d);
    }
    out.push(filename);
    Ok(out)
}

#[tauri::command]
pub fn meeting_summary_write<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
    date: String,
    content: String,
) -> Result<String, String> {
    validated_meeting_id(&meeting_id)?;
    if !is_valid_date_segment(&date) {
        return Err("invalid date".into());
    }
    let day_dir = db::ensure_recordings_dir(&app)?.join(&date);
    std::fs::create_dir_all(&day_dir).map_err(|e| format!("mkdir {}: {e}", day_dir.display()))?;
    let abs = day_dir.join(format!("{meeting_id}.summary.md"));
    std::fs::write(&abs, content).map_err(|e| format!("write {}: {e}", abs.display()))?;
    Ok(format!("recordings/{date}/{meeting_id}.summary.md"))
}

#[tauri::command]
pub fn meeting_summary_load<R: Runtime>(
    app: AppHandle<R>,
    summary_path: String,
) -> Result<String, String> {
    let sub = validated_summary_subpath(&summary_path)?;
    let abs = db::recordings_dir(&app)?.join(sub);
    match std::fs::read_to_string(&abs) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("read {}: {e}", abs.display())),
    }
}

#[tauri::command]
pub fn meeting_summary_delete<R: Runtime>(
    app: AppHandle<R>,
    summary_path: String,
) -> Result<(), String> {
    let sub = validated_summary_subpath(&summary_path)?;
    let abs = db::recordings_dir(&app)?.join(sub);
    match std::fs::remove_file(&abs) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("delete {}: {e}", abs.display())),
    }
}
