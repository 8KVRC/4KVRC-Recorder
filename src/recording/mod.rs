pub mod audio;
pub mod cancel;
pub mod coordinator;
pub mod coreaudio;
pub mod dll_trust;
pub mod encode_plan;
pub mod ffmpeg;
pub mod gpu;
pub mod job;
pub mod mov;
pub mod naming;
pub mod pacing;
pub mod pipeline;
pub mod process;
pub mod proxy;
pub mod spout;
pub mod tearing;

#[cfg(test)]
mod integration_tests;

/// 映像を渡している ffmpeg が先に終わったときの文。
pub fn encoder_exited_message() -> String {
    crate::i18n::tr!(
        ja: "映像エンコーダーが予期せず終了しました。",
        zh_hans: "视频编码器意外退出。",
        zh_hant: "影像編碼器意外結束。",
        ko: "영상 인코더가 예기치 않게 종료되었습니다.",
        en: "The video encoder exited unexpectedly.",
    )
}

/// ffmpeg を起動できなかったときの文。
pub fn ffmpeg_start_failed(detail: impl std::fmt::Display) -> String {
    crate::i18n::with_detail(
        crate::i18n::tr!(
            ja: "FFmpegを起動できませんでした。",
            zh_hans: "无法启动 FFmpeg。",
            zh_hant: "無法啟動 FFmpeg。",
            ko: "FFmpeg를 시작할 수 없습니다.",
            en: "Could not start FFmpeg.",
        ),
        detail,
    )
}
