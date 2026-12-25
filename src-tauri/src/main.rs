// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // 推理子进程（本地语音识别 / 声纹）：同一个二进制带开关启动，不初始化 Tauri。
    match std::env::args().nth(1).as_deref() {
        Some(openspeech_lib::LOCAL_ASR_HOST_ARG) => {
            std::process::exit(openspeech_lib::run_local_asr_host())
        }
        Some(openspeech_lib::VOICEPRINT_HOST_ARG) => {
            std::process::exit(openspeech_lib::run_voiceprint_host())
        }
        _ => openspeech_lib::run(),
    }
}
