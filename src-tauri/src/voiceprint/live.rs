// 会议进行中的认人线程：接收一句句语音，提取声纹，把结论交回会议线程。
//
// 与会议主链路完全隔离：起不来、算不过来、中途崩溃都只是「认不出人」，录音和字幕
// 不受影响。队列有上限，满了就丢这一句——声纹是统计量，少一句没关系，不能反压录音。

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Runtime};

use super::host::{Embedder, HostClient, Range};
use super::learn::voices_from_recording;
use super::tracker::{Tracker, Update};
use super::{VoiceprintError, model, store};

const QUEUE: usize = 32;
/// 一个人听到这么多秒后结论已经稳定，不再继续计算。
const ENOUGH_SECONDS: f32 = 120.0;
const SAMPLE_RATE: usize = 16_000;

struct Job {
    speaker_id: i32,
    epoch: u32,
    pcm: Vec<i16>,
}

/// 继续录制时，旧录音里已有的说话人及其语音位置。
pub struct Seed {
    pub audio: PathBuf,
    pub speakers: Vec<(i32, Vec<Range>)>,
}

pub struct LiveTracker {
    jobs: SyncSender<Job>,
    updates: Receiver<Update>,
}

impl LiveTracker {
    /// 起认人线程；模型加载在线程里做，不耽误会议开始。
    pub fn start<R: Runtime>(app: AppHandle<R>, seed: Option<Seed>) -> Option<Self> {
        let (jobs, job_rx) = mpsc::sync_channel(QUEUE);
        let (update_tx, updates) = mpsc::channel();
        std::thread::Builder::new()
            .name("openspeech-voiceprint".into())
            .spawn(move || {
                if let Err(e) = run(&app, seed, &job_rx, &update_tx) {
                    log::warn!("[voiceprint] live identification stopped: {e}");
                }
            })
            .map_err(|e| log::warn!("[voiceprint] spawn live thread: {e}"))
            .ok()?;
        Some(Self { jobs, updates })
    }

    pub fn observe(&self, speaker_id: i32, epoch: u32, pcm: Vec<i16>) {
        let _ = self.jobs.try_send(Job {
            speaker_id,
            epoch,
            pcm,
        });
    }

    pub fn poll(&self) -> Option<Update> {
        self.updates.try_recv().ok()
    }

    /// 会议结束：等排队的句子算完，最多等 `timeout`。
    pub fn finish(self, timeout: Duration) -> Vec<Update> {
        let Self { jobs, updates } = self;
        drop(jobs);
        let deadline = Instant::now() + timeout;
        let mut out = Vec::new();
        loop {
            match updates.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(u) => out.push(u),
                Err(RecvTimeoutError::Disconnected) => return out,
                Err(RecvTimeoutError::Timeout) => {
                    log::warn!("[voiceprint] live identification did not finish in time");
                    return out;
                }
            }
        }
    }
}

fn run<R: Runtime>(
    app: &AppHandle<R>,
    seed: Option<Seed>,
    jobs: &Receiver<Job>,
    updates: &mpsc::Sender<Update>,
) -> Result<(), VoiceprintError> {
    let library = tauri::async_runtime::block_on(async {
        store::library(&store::pool(app).await?, None).await
    })?;
    log::info!(
        "[voiceprint] live start, {} people known",
        library.people.len()
    );
    let mut client = HostClient::spawn(&model::installed_path(app)?)?;
    let mut tracker = Tracker::new(library);
    if let Some(seed) = seed {
        for (id, voice) in voices_from_recording(&mut client, &seed.audio, &seed.speakers)? {
            tracker.seed(id, voice);
        }
    }
    while let Ok(job) = jobs.recv() {
        if tracker.seconds(job.speaker_id) >= ENOUGH_SECONDS {
            continue;
        }
        let seconds = job.pcm.len() as f32 / SAMPLE_RATE as f32;
        let Some(embedding) = client.embed_pcm(&job.pcm)? else {
            continue;
        };
        for update in tracker.observe(job.speaker_id, job.epoch, &embedding, seconds) {
            let _ = updates.send(update);
        }
    }
    Ok(())
}
