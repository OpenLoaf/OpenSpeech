// 会议说话人声纹：认出参会的人，自动写上名字。
//
//   model.rs    模型规格（下载 / 安装复用 local_asr 的机制）
//   host.rs     推理子进程与协议
//   matcher.rs  相似度与认人规则（纯计算）
//   tracker.rs  会议中的说话人跟踪：跨连接合并编号、对上人名（纯逻辑）
//   live.rs     会议进行中的认人线程
//   learn.rs    从会议录音学习 / 给旧会议认人
//   store.rs    声纹库（SQLite）
//
// 声纹属于生物特征：默认关闭，用户开启后才下载模型、才计算；只存本机，任何情况下都
// 不上传，日志里不写人名。规则见 docs/voiceprint.md。

#[cfg(test)]
mod eval;
mod host;
mod learn;
pub mod live;
mod matcher;
mod model;
mod store;
mod tracker;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Runtime};

pub use host::HOST_ARG;
pub use learn::pick_ranges;
pub use tracker::{Identity, Update};

use crate::local_asr::download;

pub const EVENT_LEARN_PROGRESS: &str = "openspeech://voiceprint/learn";

#[derive(Debug)]
pub struct VoiceprintError {
    /// 稳定错误码，前端按它取 i18n 文案。
    pub code: &'static str,
    detail: String,
}

impl VoiceprintError {
    fn new(code: &'static str, detail: impl std::fmt::Display) -> Self {
        Self {
            code,
            detail: detail.to_string(),
        }
    }
}

impl std::fmt::Display for VoiceprintError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

/// 命令边界统一出口：细节进日志，前端只拿稳定 code。
fn report(context: &str, e: VoiceprintError) -> String {
    log::warn!("[voiceprint] {context}: {e}");
    e.code.to_string()
}

/// 子进程入口，见 `host.rs`。
pub fn run_host() -> i32 {
    host::run(std::env::args().nth(2))
}

pub fn is_installed<R: Runtime>(app: &AppHandle<R>) -> bool {
    model::is_installed(app)
}

/// 学习 / 认人一次只跑一场：同时拉起几个推理进程只会互相抢 CPU。
fn work_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    &LOCK
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceprintStatus {
    model_id: &'static str,
    download_bytes: u64,
    installed: bool,
    downloading: bool,
}

#[tauri::command]
pub fn voiceprint_status<R: Runtime>(app: AppHandle<R>) -> VoiceprintStatus {
    let spec = &model::MODEL;
    VoiceprintStatus {
        model_id: spec.id,
        download_bytes: spec.archive.bytes,
        installed: model::is_installed(&app),
        downloading: download::is_downloading(spec.id),
    }
}

/// 下载模型；进度走 `local_asr::download::EVENT_DOWNLOAD_PROGRESS`，错误码同本地识别模型。
#[tauri::command]
pub async fn voiceprint_download<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    download::download_and_install(app, &model::MODEL)
        .await
        .map_err(String::from)
}

#[tauri::command]
pub fn voiceprint_cancel_download() {
    download::cancel(model::MODEL.id);
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonInfo {
    id: String,
    name: String,
    aliases: Vec<String>,
    /// 来自多少场会议。
    meetings: usize,
    /// 声音很像、可能是同一个人的另一条记录。
    similar_to: Option<String>,
}

#[tauri::command]
pub async fn voiceprint_people<R: Runtime>(app: AppHandle<R>) -> Result<Vec<PersonInfo>, String> {
    people(&app).await.map_err(|e| report("list people", e))
}

async fn people<R: Runtime>(app: &AppHandle<R>) -> Result<Vec<PersonInfo>, VoiceprintError> {
    let pool = store::pool(app).await?;
    let library = store::library(&pool, None).await?;
    let samples = store::samples(&pool).await?;
    let mut out: Vec<PersonInfo> = store::people(&pool)
        .await?
        .into_iter()
        .map(|p| {
            let meetings: std::collections::HashSet<&str> = samples
                .iter()
                .filter(|s| s.person_id == p.id)
                .map(|s| s.meeting_id.as_str())
                .collect();
            let similar_to = library.people.iter().find(|x| x.id == p.id).and_then(|me| {
                library
                    .people
                    .iter()
                    .filter(|other| other.id != me.id && me.looks_like(other))
                    .max_by(|a, b| {
                        let score = |o| me.similarity(o).unwrap_or(f32::MIN);
                        score(a).total_cmp(&score(b))
                    })
                    .map(|other| other.id.clone())
            });
            PersonInfo {
                meetings: meetings.len(),
                similar_to,
                id: p.id,
                name: p.name,
                aliases: p.aliases,
            }
        })
        .collect();
    out.sort_by_key(|p| std::cmp::Reverse(p.meetings));
    Ok(out)
}

/// 改名。新名字已有人用时，两条记录合并成一个人。
#[tauri::command]
pub async fn voiceprint_rename_person<R: Runtime>(
    app: AppHandle<R>,
    id: String,
    name: String,
) -> Result<(), String> {
    async { store::rename_person(&store::pool(&app).await?, &id, &name).await }
        .await
        .map_err(|e| report("rename person", e))
}

#[tauri::command]
pub async fn voiceprint_merge_people<R: Runtime>(
    app: AppHandle<R>,
    from: String,
    into: String,
) -> Result<(), String> {
    async { store::merge_people(&store::pool(&app).await?, &from, &into).await }
        .await
        .map_err(|e| report("merge people", e))
}

/// 删除一个人的全部声纹；不传 `id` = 清空声纹库。会议里已写上的名字不受影响。
#[tauri::command]
pub async fn voiceprint_delete_people<R: Runtime>(
    app: AppHandle<R>,
    id: Option<String>,
) -> Result<(), String> {
    async { store::delete_people(&store::pool(&app).await?, id.as_deref()).await }
        .await
        .map_err(|e| report("delete people", e))
}

/// 学习一场会议里用户标过的名字。`speaker_ids`：只处理刚改动的编号，省略 = 全部。
#[tauri::command]
pub async fn voiceprint_learn_meeting<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
    speaker_ids: Option<Vec<i32>>,
) -> Result<usize, String> {
    async {
        let _working = work_lock().lock().await;
        let pool = store::pool(&app).await?;
        let mut host = learn::LazyHost::default();
        match store::meetings(&pool, Some(&meeting_id)).await?.first() {
            Some(meeting) => {
                learn::learn_meeting(&app, &pool, &mut host, meeting, speaker_ids.as_deref()).await
            }
            None => Ok(0),
        }
    }
    .await
    .map_err(|e| report("learn meeting", e))
}

#[derive(Clone, Serialize)]
struct LearnProgress {
    done: usize,
    total: usize,
}

/// 用所有标过名字的历史会议建立声纹库，进度走 `EVENT_LEARN_PROGRESS`。返回学到的份数。
/// 单场失败（录音已删等）跳过。
#[tauri::command]
pub async fn voiceprint_learn_history<R: Runtime>(app: AppHandle<R>) -> Result<usize, String> {
    async {
        let _working = work_lock().lock().await;
        let pool = store::pool(&app).await?;
        let meetings = store::meetings(&pool, None).await?;
        let mut host = learn::LazyHost::default();
        let mut learned = 0;
        let mut last_error = None;
        for (index, meeting) in meetings.iter().enumerate() {
            let progress = LearnProgress {
                done: index,
                total: meetings.len(),
            };
            let _ = app.emit(EVENT_LEARN_PROGRESS, progress);
            match learn::learn_meeting(&app, &pool, &mut host, meeting, None).await {
                Ok(n) => learned += n,
                Err(e) => {
                    log::warn!("[voiceprint] skip meeting {}: {e}", meeting.id);
                    last_error = Some(e);
                }
            }
        }
        match last_error {
            // 引擎起不来时每一场都会失败，要告诉用户，而不是显示「学到 0 人」。
            Some(e) if learned == 0 && e.code == "voiceprint_engine_failed" => Err(e),
            _ => Ok(learned),
        }
    }
    .await
    .map_err(|e| report("learn history", e))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentifiedSpeaker {
    pub speaker_id: i32,
    pub person_id: String,
    pub name: String,
}

/// 给一场已保存的会议认人。
#[tauri::command]
pub async fn voiceprint_identify_meeting<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
) -> Result<Vec<IdentifiedSpeaker>, String> {
    async {
        let _working = work_lock().lock().await;
        let pool = store::pool(&app).await?;
        let mut host = learn::LazyHost::default();
        let Some(meeting) = store::meetings(&pool, Some(&meeting_id)).await?.pop() else {
            return Ok(Vec::new());
        };
        let found = learn::identify_meeting(&app, &pool, &mut host, &meeting).await?;
        Ok(found
            .into_iter()
            .map(|(speaker_id, person)| IdentifiedSpeaker {
                speaker_id,
                person_id: person.person_id,
                name: person.name,
            })
            .collect())
    }
    .await
    .map_err(|e| report("identify meeting", e))
}
