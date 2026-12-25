// 声纹模型：3D-Speaker CAM++（中英通用，16k，192 维），一个 onnx 文件。
//
// 换模型 = 换 `id`：声纹样本按模型 id 存，不同模型的向量不能互比。旧样本自动失效，
// 需要从历史会议重新建立；`matcher.rs` 里的阈值也必须重测。

use std::path::PathBuf;

use tauri::{AppHandle, Runtime};

use super::VoiceprintError;
use crate::local_asr::catalog::{ArchiveFormat, ArchiveSpec, EngineSpec, ModelSpec};
use crate::local_asr::install;

const FILE: &str = "3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx";

pub static MODEL: ModelSpec = ModelSpec {
    id: "campplus-zh-en-16k",
    display_name: "3D-Speaker CAM++",
    author: "3D-Speaker",
    license: "Apache-2.0",
    homepage: "https://github.com/modelscope/3D-Speaker",
    languages: &["zh", "en"],
    disk_bytes: 28_281_165,
    memory_mb: 150,
    streaming: false,
    punctuation: false,
    archive: ArchiveSpec {
        urls: &[
            "https://openspeech-cdn.hexems.com/models/speaker/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx",
            "https://openspeech-r2.hexems.com/models/speaker/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx",
            // 上游 release tag 就是这么拼的（recongition），不是笔误。
            "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx",
        ],
        sha256: "53cab20ba8f2eb2f6e2d89ecc18e88ef3222169b61b4419cbc13666744a4574b",
        bytes: 28_281_165,
        format: ArchiveFormat::SingleFile,
        strip_prefix: "",
    },
    files: &[FILE],
    engine: EngineSpec::SpeakerEmbedding,
};

pub fn is_installed<R: Runtime>(app: &AppHandle<R>) -> bool {
    install::is_installed(app, &MODEL)
}

/// 已安装的模型文件路径。
pub fn installed_path<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf, VoiceprintError> {
    let dir = install::model_dir(app, &MODEL)
        .map_err(|e| VoiceprintError::new("voiceprint_not_installed", e))?;
    if !install::is_installed_at(&dir, &MODEL) {
        return Err(VoiceprintError::new(
            "voiceprint_not_installed",
            "model not installed",
        ));
    }
    Ok(dir.join(FILE))
}
