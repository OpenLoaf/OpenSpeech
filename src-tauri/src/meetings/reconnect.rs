// 会议断网续录：vendor session 掉线后，会议本身不结束。
//
// 掉线期间麦克风照常采集、照常写进本地 OGG（录音不缺段），后台按指数退避反复握手，
// 直到重新拿到 Ready 或用户结束会议。只有「重试也没用」的失败（登录失效、余额不足、
// 凭据缺失）才判死整场会议。
//
// 这里只放与 tauri 无关的编排：写盘和通知前端都通过回调注入，单测可以用假 provider
// 直接跑完整条重连路径。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use crate::asr::meeting::{
    MeetingAsrProvider, MeetingEvent, MeetingProviderError, MeetingSession, MeetingSessionConfig,
};

/// 握手等 Ready 的上限；超时按可重试的网络失败处理。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
/// 掉线期间主循环的节拍：排空麦克风帧、查握手结果、看用户有没有结束会议。
const OFFLINE_TICK: Duration = Duration::from_millis(50);

/// 重连退避：第 n 次失败后等 `base * 2^(n-1)`，封顶 `cap`。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ReconnectPolicy {
    pub base: Duration,
    pub cap: Duration,
}

impl ReconnectPolicy {
    pub(crate) const DEFAULT: ReconnectPolicy = ReconnectPolicy {
        base: Duration::from_millis(500),
        cap: Duration::from_secs(15),
    };

    /// `failures` 是已经失败的次数（≥1）。
    pub(crate) fn backoff(&self, failures: u32) -> Duration {
        let shift = failures.saturating_sub(1).min(20);
        let ms = (self.base.as_millis() as u64).saturating_mul(1u64 << shift);
        Duration::from_millis(ms.min(self.cap.as_millis() as u64))
    }
}

/// 一次握手失败的性质。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ConnectFailure {
    /// 网络 / 上游暂时不可用：退避后再试。
    Retry(String),
    /// 重试也没用（登录失效、余额不足、凭据缺失）：结束会议。`code` 直接作为前端错误码。
    Fatal { code: String, message: String },
}

/// 握手前的准备动作（SaaS 用它在掉线很久之后先续期 access token）。
pub(crate) type Preflight = Arc<dyn Fn() -> Result<(), ConnectFailure> + Send + Sync>;

/// 重连过程中通知前端的阶段。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum OfflineNotice {
    /// 第 `attempt` 次握手失败（或刚掉线），正在等退避。
    Backoff { attempt: u32, reason: String },
    /// 正在进行第 `attempt` 次握手。
    Connecting { attempt: u32 },
    /// 已重新连上。只在之前发过 Backoff / Connecting 时才发。
    Recovered { attempt: u32 },
}

pub(crate) enum OfflineOutcome {
    /// 新 session 已 Ready；期间的麦克风帧都已交给 `write_audio`。
    Online(Box<dyn MeetingSession>),
    /// 用户结束了会议（音频通道已断开）。
    Stopped,
    /// 不可重试的失败。
    Fatal { code: String, message: String },
}

/// 一次掉线 / 恢复的入参。
pub(crate) struct OfflineRequest<'a> {
    pub provider: &'a Arc<dyn MeetingAsrProvider>,
    pub config: &'a MeetingSessionConfig,
    pub preflight: Option<&'a Preflight>,
    pub audio_rx: &'a Receiver<Vec<u8>>,
    pub paused: &'a AtomicBool,
    pub policy: ReconnectPolicy,
    /// 第一次握手前等多久：掉线重连等一个退避，暂停后恢复立即连。
    pub first_delay: Duration,
    /// 掉线原因。`Some` = 网络掉线，立刻提示前端；`None` = 暂停后恢复，第一次握手
    /// 成功就不打扰用户，失败了才开始提示。
    pub dropped_reason: Option<String>,
}

/// 掉线期间的主循环：录音照常写盘，后台握手直到连上、用户结束会议或遇到不可重试的错误。
///
/// 握手放在独立线程里做——`tungstenite::connect` 没有超时，Wi-Fi 连着但没外网时
/// 可能卡几十秒；放在本线程会让 OGG 停写，用户点结束也要干等。
pub(crate) fn stay_offline_until_reconnected(
    req: OfflineRequest<'_>,
    write_audio: &mut dyn FnMut(&[u8]),
    notify: &mut dyn FnMut(OfflineNotice),
) -> OfflineOutcome {
    let mut announced = false;
    let mut attempt: u32 = 0;
    let mut next_try_at = Instant::now() + req.first_delay;
    let mut pending: Option<Receiver<Result<Box<dyn MeetingSession>, ConnectFailure>>> = None;

    if let Some(reason) = &req.dropped_reason {
        notify(OfflineNotice::Backoff {
            attempt: 1,
            reason: reason.clone(),
        });
        announced = true;
    }

    loop {
        // 1) 麦克风帧照常落盘；通道断开 = 用户点了结束。
        loop {
            match req.audio_rx.try_recv() {
                Ok(pcm) => write_audio(&pcm),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return OfflineOutcome::Stopped,
            }
        }

        // 2) 看在途握手的结果。
        if let Some(rx) = &pending {
            let result = match rx.try_recv() {
                Ok(r) => Some(r),
                Err(TryRecvError::Empty) => None,
                // 握手线程没起来或 panic：当成一次可重试失败。
                Err(TryRecvError::Disconnected) => {
                    Some(Err(ConnectFailure::Retry("reconnect worker exited".into())))
                }
            };
            match result {
                None => {}
                Some(Ok(session)) => {
                    // 握手期间新到的帧也落盘，调用方随后按 OGG 实际时长锚定新 session 的时间轴。
                    while let Ok(pcm) = req.audio_rx.try_recv() {
                        write_audio(&pcm);
                    }
                    if announced {
                        notify(OfflineNotice::Recovered { attempt });
                    }
                    log::info!("[meetings] reconnected after {attempt} attempt(s)");
                    return OfflineOutcome::Online(session);
                }
                Some(Err(ConnectFailure::Fatal { code, message })) => {
                    log::warn!("[meetings] reconnect fatal: {code}: {message}");
                    return OfflineOutcome::Fatal { code, message };
                }
                Some(Err(ConnectFailure::Retry(reason))) => {
                    pending = None;
                    let backoff = req.policy.backoff(attempt);
                    log::warn!(
                        "[meetings] reconnect attempt {attempt} failed: {reason}; next in {backoff:?}"
                    );
                    next_try_at = Instant::now() + backoff;
                    notify(OfflineNotice::Backoff {
                        attempt: attempt + 1,
                        reason,
                    });
                    announced = true;
                }
            }
        } else if !req.paused.load(Ordering::Relaxed) && Instant::now() >= next_try_at {
            // 暂停中不发起新握手：用户恢复后再连，避免空连接被服务端按 idle 踢掉。
            attempt += 1;
            if announced {
                notify(OfflineNotice::Connecting { attempt });
            }
            pending = Some(spawn_connect(
                req.provider.clone(),
                req.config.clone(),
                req.preflight.cloned(),
            ));
        }

        thread::sleep(OFFLINE_TICK);
    }
}

fn spawn_connect(
    provider: Arc<dyn MeetingAsrProvider>,
    config: MeetingSessionConfig,
    preflight: Option<Preflight>,
) -> Receiver<Result<Box<dyn MeetingSession>, ConnectFailure>> {
    let (tx, rx) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("openspeech-meetings-reconnect".into())
        .spawn(move || {
            if let Some(preflight) = preflight
                && let Err(e) = preflight()
            {
                let _ = tx.send(Err(e));
                return;
            }
            // 会议若已结束，接收端已 drop，send 失败后 session 随之 drop（关 WS）。
            let _ = tx.send(open_session_await_ready(provider.as_ref(), &config));
        });
    if let Err(e) = spawned {
        log::warn!("[meetings] spawn reconnect worker failed: {e}");
    }
    rx
}

/// provider.open() + 等首个 Ready（最多 `HANDSHAKE_TIMEOUT`），并给失败定性。
pub(crate) fn open_session_await_ready(
    provider: &dyn MeetingAsrProvider,
    config: &MeetingSessionConfig,
) -> Result<Box<dyn MeetingSession>, ConnectFailure> {
    let mut session = provider.open(config.clone()).map_err(classify_open_error)?;
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    while Instant::now() < deadline {
        match session.next_event(Duration::from_millis(200)) {
            MeetingEvent::Ready { .. } => return Ok(session),
            MeetingEvent::Error { code, message } => {
                return Err(classify_handshake_error(code, message));
            }
            MeetingEvent::NetworkExit(m) => {
                return Err(ConnectFailure::Retry(format!(
                    "handshake network exit: {m}"
                )));
            }
            _ => continue,
        }
    }
    Err(ConnectFailure::Retry("handshake timeout".into()))
}

fn classify_open_error(e: MeetingProviderError) -> ConnectFailure {
    match e {
        MeetingProviderError::Network(m) => ConnectFailure::Retry(m),
        MeetingProviderError::Unauthenticated(m) => ConnectFailure::Fatal {
            code: "not_authenticated".into(),
            message: m,
        },
        other => ConnectFailure::Fatal {
            code: "meeting_provider_not_configured".into(),
            message: other.to_string(),
        },
    }
}

/// 握手阶段的协议错误：鉴权 / 余额类重试无用，其余（上游抖动等）继续重试。
fn classify_handshake_error(code: String, message: String) -> ConnectFailure {
    let fatal = code.starts_with("unauthenticated")
        || code.starts_with("insufficient_funds")
        || code == "not_authenticated";
    if fatal {
        ConnectFailure::Fatal { code, message }
    } else {
        ConnectFailure::Retry(format!("{code}: {message}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asr::meeting::MeetingProviderCapabilities;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::mpsc::Sender;

    /// 每次 open() 依次弹出一个预设结果。
    #[derive(Clone)]
    enum Script {
        OpenFails(&'static str),
        HandshakeError(&'static str),
        Ready,
    }

    struct FakeProvider {
        script: Mutex<VecDeque<Script>>,
        opens: Mutex<u32>,
    }

    impl FakeProvider {
        fn new(script: Vec<Script>) -> Arc<Self> {
            Arc::new(Self {
                script: Mutex::new(script.into()),
                opens: Mutex::new(0),
            })
        }
        fn opens(&self) -> u32 {
            *self.opens.lock().unwrap()
        }
    }

    impl MeetingAsrProvider for FakeProvider {
        fn id(&self) -> &'static str {
            "fake"
        }
        fn capabilities(&self) -> MeetingProviderCapabilities {
            MeetingProviderCapabilities {
                speaker_diarization: true,
                supported_languages: &["zh"],
                max_idle_silence_ms: 60_000,
                recommended_chunk_ms: 200,
                sample_rate: 16_000,
            }
        }
        fn open(
            &self,
            _config: MeetingSessionConfig,
        ) -> Result<Box<dyn MeetingSession>, MeetingProviderError> {
            *self.opens.lock().unwrap() += 1;
            let step = self
                .script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Script::Ready);
            match step {
                Script::OpenFails(m) => Err(MeetingProviderError::Network(m.into())),
                Script::HandshakeError(code) => Ok(Box::new(FakeSession {
                    first: Some(MeetingEvent::Error {
                        code: code.into(),
                        message: "rejected".into(),
                    }),
                })),
                Script::Ready => Ok(Box::new(FakeSession {
                    first: Some(MeetingEvent::Ready { session_id: None }),
                })),
            }
        }
    }

    struct FakeSession {
        first: Option<MeetingEvent>,
    }

    impl MeetingSession for FakeSession {
        fn send_audio(&mut self, _pcm16: Vec<u8>) -> Result<(), String> {
            Ok(())
        }
        fn finish(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn next_event(&mut self, _dur: Duration) -> MeetingEvent {
            self.first.take().unwrap_or(MeetingEvent::Idle)
        }
    }

    const FAST: ReconnectPolicy = ReconnectPolicy {
        base: Duration::from_millis(1),
        cap: Duration::from_millis(2),
    };

    fn config() -> MeetingSessionConfig {
        MeetingSessionConfig {
            language: "zh".into(),
            sample_rate: 16_000,
            enable_diarization: true,
        }
    }

    struct Run {
        outcome: OfflineOutcome,
        written: Vec<Vec<u8>>,
        notices: Vec<OfflineNotice>,
    }

    fn run(
        provider: Arc<FakeProvider>,
        audio_rx: &Receiver<Vec<u8>>,
        paused: &AtomicBool,
        dropped_reason: Option<&str>,
        preflight: Option<&Preflight>,
    ) -> Run {
        let provider: Arc<dyn MeetingAsrProvider> = provider;
        let cfg = config();
        let mut written = Vec::new();
        let mut notices = Vec::new();
        let outcome = stay_offline_until_reconnected(
            OfflineRequest {
                provider: &provider,
                config: &cfg,
                preflight,
                audio_rx,
                paused,
                policy: FAST,
                first_delay: Duration::ZERO,
                dropped_reason: dropped_reason.map(str::to_string),
            },
            &mut |pcm| written.push(pcm.to_vec()),
            &mut |n| notices.push(n),
        );
        Run {
            outcome,
            written,
            notices,
        }
    }

    fn channel_with(frames: &[&[u8]]) -> (Sender<Vec<u8>>, Receiver<Vec<u8>>) {
        let (tx, rx) = mpsc::channel();
        for f in frames {
            tx.send(f.to_vec()).unwrap();
        }
        (tx, rx)
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let p = ReconnectPolicy::DEFAULT;
        assert_eq!(p.backoff(1), Duration::from_millis(500));
        assert_eq!(p.backoff(2), Duration::from_secs(1));
        assert_eq!(p.backoff(4), Duration::from_secs(4));
        assert_eq!(p.backoff(6), Duration::from_secs(15));
        assert_eq!(p.backoff(1000), Duration::from_secs(15));
    }

    // 旧实现第一次握手失败就判死整场会议；断网通常持续不止一次握手，必须一直重试。
    #[test]
    fn keeps_retrying_past_many_failures_until_ready() {
        let mut script = vec![Script::OpenFails("dns"); 8];
        script.push(Script::HandshakeError("upstream_error"));
        script.push(Script::Ready);
        let provider = FakeProvider::new(script);
        let (_tx, rx) = channel_with(&[]);
        let paused = AtomicBool::new(false);

        let r = run(provider.clone(), &rx, &paused, Some("socket closed"), None);

        assert!(matches!(r.outcome, OfflineOutcome::Online(_)));
        assert_eq!(provider.opens(), 10);
        assert_eq!(
            r.notices.first(),
            Some(&OfflineNotice::Backoff {
                attempt: 1,
                reason: "socket closed".into()
            })
        );
        assert_eq!(
            r.notices.last(),
            Some(&OfflineNotice::Recovered { attempt: 10 })
        );
    }

    // 掉线期间麦克风帧必须落盘：旧实现把这段直接丢掉，录音文件会缺一截。
    #[test]
    fn audio_during_outage_is_written_to_disk() {
        let provider = FakeProvider::new(vec![Script::OpenFails("down"), Script::Ready]);
        let (_tx, rx) = channel_with(&[b"aa", b"bb", b"cc"]);
        let paused = AtomicBool::new(false);

        let r = run(provider, &rx, &paused, Some("drop"), None);

        assert!(matches!(r.outcome, OfflineOutcome::Online(_)));
        assert_eq!(
            r.written,
            vec![b"aa".to_vec(), b"bb".to_vec(), b"cc".to_vec()]
        );
    }

    // 断网中点结束：正常收尾（保存会议），而不是报错。
    #[test]
    fn stop_during_outage_ends_normally() {
        let provider = FakeProvider::new(vec![Script::OpenFails("down"); 1000]);
        let (tx, rx) = channel_with(&[b"tail"]);
        drop(tx);
        let paused = AtomicBool::new(false);

        let r = run(provider, &rx, &paused, Some("drop"), None);

        assert!(matches!(r.outcome, OfflineOutcome::Stopped));
        assert_eq!(r.written, vec![b"tail".to_vec()]);
    }

    // 余额不足 / 登录失效重试无用，必须结束会议让用户处理。
    #[test]
    fn auth_or_credit_rejection_is_fatal() {
        let provider = FakeProvider::new(vec![Script::HandshakeError("insufficient_funds_saas")]);
        let (_tx, rx) = channel_with(&[]);
        let paused = AtomicBool::new(false);

        let r = run(provider, &rx, &paused, Some("drop"), None);

        match r.outcome {
            OfflineOutcome::Fatal { code, .. } => assert_eq!(code, "insufficient_funds_saas"),
            _ => panic!("expected fatal"),
        }
    }

    #[test]
    fn preflight_fatal_stops_before_opening() {
        let provider = FakeProvider::new(vec![]);
        let (_tx, rx) = channel_with(&[]);
        let paused = AtomicBool::new(false);
        let preflight: Preflight = Arc::new(|| {
            Err(ConnectFailure::Fatal {
                code: "not_authenticated".into(),
                message: "refresh rejected".into(),
            })
        });

        let r = run(
            provider.clone(),
            &rx,
            &paused,
            Some("drop"),
            Some(&preflight),
        );

        assert!(matches!(r.outcome, OfflineOutcome::Fatal { .. }));
        assert_eq!(provider.opens(), 0);
    }

    // 暂停后恢复第一次就连上：不该弹「网络异常」提示。
    #[test]
    fn resume_that_connects_first_try_is_silent() {
        let provider = FakeProvider::new(vec![Script::Ready]);
        let (_tx, rx) = channel_with(&[]);
        let paused = AtomicBool::new(false);

        let r = run(provider, &rx, &paused, None, None);

        assert!(matches!(r.outcome, OfflineOutcome::Online(_)));
        assert!(r.notices.is_empty(), "notices: {:?}", r.notices);
    }

    #[test]
    fn resume_that_fails_first_try_starts_announcing() {
        let provider = FakeProvider::new(vec![Script::OpenFails("down"), Script::Ready]);
        let (_tx, rx) = channel_with(&[]);
        let paused = AtomicBool::new(false);

        let r = run(provider, &rx, &paused, None, None);

        assert!(matches!(r.outcome, OfflineOutcome::Online(_)));
        assert_eq!(
            r.notices,
            vec![
                OfflineNotice::Backoff {
                    attempt: 2,
                    reason: "down".into()
                },
                OfflineNotice::Connecting { attempt: 2 },
                OfflineNotice::Recovered { attempt: 2 },
            ]
        );
    }

    // 暂停中不发起握手；用户点结束照样能退出。
    #[test]
    fn paused_holds_attempts() {
        let provider = FakeProvider::new(vec![]);
        let (tx, rx) = channel_with(&[]);
        let paused = AtomicBool::new(true);
        let stopper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            drop(tx);
        });

        let r = run(provider.clone(), &rx, &paused, Some("drop"), None);
        stopper.join().unwrap();

        assert!(matches!(r.outcome, OfflineOutcome::Stopped));
        assert_eq!(provider.opens(), 0);
    }
}
