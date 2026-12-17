//! プロキシ (640x360 / 縦は 360x640) の作成。
//!
//! 映像は 4K 録画と同じ ffmpeg で同時に書き出す (`ffmpeg.rs`)。音声は 2 通り:
//! - CoreAudio AAC が使える PC: ffmpeg が音声トラックごとの PCM をパイプに書き、ここで VBR 最高品質の AAC にする。
//!   録画が終わったら、映像だけの一時ファイルと AAC をまとめて仕上げる (ffmpeg の `-c copy`)。
//! - 使えない PC: ffmpeg の AAC (`-c:a aac -q:a 0 -aac_coder twoloop`) で、プロキシに直接入れる。
//!
//! どちらも、AAC の先頭の遅延と末尾の埋め草を .mov の編集リストで除き、音声の長さを 4K 録画とサンプル単位でそろえる。
//! 書いている途中のファイルは一時的な名前にしておき、仕上がってから `_Proxy.mov` に名前を変える
//! (途中で止まった再生できないファイルが、編集ソフトから正式なプロキシに見えないように)。
//!
//! ## CoreAudio AAC の取りこぼし対策 (docs/COREAUDIO_RECOVERY.md)
//! - パイプの読み取りと符号化を別のスレッドにする (間に約 65 秒分の待ち行列)。一時ファイルの書き込みが一時的に
//!   止まっても ffmpeg (= 4K 録画) を止めない
//! - 符号化が失敗しても、ffmpeg が書き終えるまでパイプは読み続けて捨てる (閉じると ffmpeg 全体が止まる)
//! - 録画中の符号化に失敗したトラック、または長さが 4K 録画と合わないトラックだけを、録画後に 4K 録画の
//!   PCM から CoreAudio AAC で作り直す。それもできなければ FFmpeg の AAC で作る

use std::fs::File;
use std::io::{BufWriter, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_INBOUND, ReadFile,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::core::PCWSTR;

use crate::i18n::{tr, with_detail};
use crate::recording::coreaudio::{self, Encoded};
use crate::recording::ffmpeg::{FfmpegRunner, ProxyAudioOutput, ProxyOutput};
use crate::recording::mov;
use crate::win::wide;

/// 一時ファイルの名前に付ける印 (`<名前>_Proxy.<種類>.tmp.<拡張子>`)
const TEMP_MARK: &str = ".tmp.";
/// 待ち行列に入れる単位 (ffmpeg は 1 回に 8 KiB ほどずつ書くので、この大きさにためてから入れる)
const CHUNK_BYTES: usize = 64 * 1024;
/// 読み取りと符号化の間の待ち行列 (64 KiB x 400 = 約 25 MB = 48 kHz・2ch・f32 で約 68 秒)
const QUEUE_CHUNKS: usize = 400;

/// プロキシの音声トラックを何で作ったか。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackAudio {
    /// 録画中に FFmpeg の AAC で直接 (CoreAudio が無い PC)
    FfmpegAacLive,
    /// 録画中に CoreAudio AAC で
    CoreAudioLive,
    /// 録画中の CoreAudio AAC が失敗したので、録画後に 4K 録画の PCM から CoreAudio AAC で作り直した
    CoreAudioRecovered,
    /// CoreAudio AAC で作れなかったので、4K 録画の PCM から FFmpeg の AAC で作った
    FfmpegAacFallback,
}

/// プロキシの仕上げの結果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyReport {
    /// 音声トラックごとの作り方 (トラックの並び順)
    pub tracks: Vec<TrackAudio>,
    /// 録画中の CoreAudio AAC が失敗したときの理由 (ログ用)
    pub note: Option<String>,
}

/// 録画 1 回分のプロキシ。
pub struct ProxySession {
    final_path: PathBuf,
    /// ffmpeg がプロキシを書く一時ファイル (CoreAudio のときは映像だけ)
    live_temp: PathBuf,
    coreaudio: bool,
    tracks: Vec<AudioTrackEncoder>,
    track_count: usize,
}

impl ProxySession {
    /// プロキシを作る準備をする。`track_count` は音声トラックの数 (マイクを別トラックにするときは 2)。
    pub fn prepare(final_path: PathBuf, track_count: usize, use_coreaudio: bool) -> Result<(Self, ProxyOutput), String> {
        sweep_stale_temps(&final_path);
        let live_temp = final_path.with_extension(if use_coreaudio { "video.tmp.mov" } else { "live.tmp.mov" });
        let mut tracks = Vec::new();
        if use_coreaudio {
            for index in 0..track_count {
                let aac_path = final_path.with_extension(format!("a{index}.tmp.aac"));
                match AudioTrackEncoder::start(index, aac_path) {
                    Ok(track) => tracks.push(track),
                    Err(error) => {
                        for track in tracks {
                            track.abandon();
                        }
                        return Err(error);
                    }
                }
            }
        }
        let audio = if use_coreaudio {
            ProxyAudioOutput::Pipes(tracks.iter().map(|t| t.pipe_path.clone()).collect())
        } else {
            ProxyAudioOutput::FfmpegAac
        };
        let output = ProxyOutput { path: live_temp.to_string_lossy().into_owned(), audio };
        let session = Self { final_path, live_temp, coreaudio: use_coreaudio, tracks, track_count };
        Ok((session, output))
    }

    pub fn final_path(&self) -> &Path {
        &self.final_path
    }

    /// ffmpeg が正常に終わった後に呼ぶ。プロキシを仕上げて正式な名前にする。
    pub fn finish(self, ffmpeg: &FfmpegRunner, main_path: &Path) -> Result<ProxyReport, String> {
        let Self { final_path, live_temp, coreaudio, tracks, track_count } = self;
        let separate_tracks = track_count == 2;
        if !coreaudio {
            // ffmpeg の AAC はプロキシに直接入っていて、編集リストもサンプル単位で正しい
            let result = if live_temp.is_file() {
                replace(&live_temp, &final_path)
                    .map(|()| ProxyReport { tracks: vec![TrackAudio::FfmpegAacLive; track_count], note: None })
            } else {
                Err(tr!(
                    ja: "プロキシが作られませんでした。",
                    zh_hans: "未能创建代理文件。",
                    zh_hant: "未能建立代理檔案。",
                    ko: "프록시가 만들어지지 않았습니다.",
                    en: "The proxy was not created.",
                ))
            };
            let _ = std::fs::remove_file(&live_temp);
            return result;
        }

        // 1. 録画中の符号化の結果。4K 録画の PCM と長さがぴったり合うトラックだけを使う
        let live: Vec<(PathBuf, Result<Encoded, String>)> =
            tracks.into_iter().map(|t| (t.aac_path.clone(), t.finish())).collect();
        let expected = mov::audio_sample_counts(main_path).ok().filter(|counts| counts.len() == track_count);
        let mut temps: Vec<PathBuf> = live.iter().map(|(path, _)| path.clone()).collect();
        let mut chosen: Vec<Option<(PathBuf, Encoded, TrackAudio)>> = Vec::new();
        let mut live_errors = Vec::new();
        for (index, (path, result)) in live.into_iter().enumerate() {
            let checked = result.and_then(|encoded| match &expected {
                Some(counts) if encoded.frames != counts[index] => {
                    let (frames, expected) = (encoded.frames, counts[index]);
                    Err(tr!(
                        ja: "長さが4K録画と合いません(CoreAudio {frames} / 4K {expected} サンプル)。",
                        zh_hans: "长度与 4K 录制不一致（CoreAudio {frames} / 4K {expected} 个采样）。",
                        zh_hant: "長度與 4K 錄影不一致（CoreAudio {frames} / 4K {expected} 個取樣）。",
                        ko: "길이가 4K 녹화와 맞지 않습니다(CoreAudio {frames} / 4K {expected} 샘플).",
                        en: "The length does not match the 4K recording (CoreAudio {frames} / 4K {expected} samples).",
                    ))
                }
                None if encoded.frames == 0 => Err(tr!(
                    ja: "CoreAudio AACに音声が届きませんでした。",
                    zh_hans: "CoreAudio AAC 没有收到音频。",
                    zh_hant: "CoreAudio AAC 沒有收到音訊。",
                    ko: "CoreAudio AAC에 오디오가 전달되지 않았습니다.",
                    en: "No audio reached CoreAudio AAC.",
                )),
                _ => Ok(encoded),
            });
            match checked {
                Ok(encoded) => chosen.push(Some((path, encoded, TrackAudio::CoreAudioLive))),
                Err(error) => {
                    live_errors.push(tr!(
                        ja: "トラック{index}: {error}",
                        zh_hans: "音轨 {index}：{error}",
                        zh_hant: "音軌 {index}：{error}",
                        ko: "트랙 {index}: {error}",
                        en: "Track {index}: {error}",
                    ));
                    chosen.push(None);
                }
            }
        }

        // 2. 失敗したトラックだけ、4K 録画の PCM から CoreAudio AAC で作り直す (トラックごとに並行して)
        let mut note = None;
        if !live_errors.is_empty() {
            note = Some(with_detail(
                tr!(
                    ja: "録画中のCoreAudio AACの符号化に失敗したため、録画後に4K録画の音声から作り直しました。",
                    zh_hans: "录制期间 CoreAudio AAC 编码失败，因此录制后已从 4K 录制的音频重新制作。",
                    zh_hant: "錄影期間 CoreAudio AAC 編碼失敗，因此錄影後已從 4K 錄影的音訊重新製作。",
                    ko: "녹화 중 CoreAudio AAC 인코딩에 실패하여, 녹화 후 4K 녹화의 오디오로 다시 만들었습니다.",
                    en: "CoreAudio AAC encoding failed during recording, so the audio was remade from the 4K recording afterwards.",
                ),
                live_errors.join(" / "),
            ));
            if let Some(counts) = &expected {
                let recovered: Vec<(usize, PathBuf, Result<Encoded, String>)> = std::thread::scope(|scope| {
                    let handles: Vec<_> = chosen
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| c.is_none())
                        .map(|(index, _)| {
                            let aac = final_path.with_extension(format!("a{index}.re.tmp.aac"));
                            let expected = counts[index];
                            scope.spawn(move || {
                                let result = recover_track(ffmpeg, main_path, index, expected, &aac);
                                (index, aac, result)
                            })
                        })
                        .collect();
                    handles.into_iter().filter_map(|h| h.join().ok()).collect()
                });
                for (index, aac, result) in recovered {
                    temps.push(aac.clone());
                    match result {
                        Ok(encoded) => chosen[index] = Some((aac, encoded, TrackAudio::CoreAudioRecovered)),
                        Err(error) => live_errors.push(tr!(
                            ja: "トラック{index}の作り直し: {error}",
                            zh_hans: "重新制作音轨 {index}：{error}",
                            zh_hant: "重新製作音軌 {index}：{error}",
                            ko: "트랙 {index} 다시 만들기: {error}",
                            en: "Remaking track {index}: {error}",
                        )),
                    }
                }
            }
        }

        // 3. CoreAudio AAC でそろえばまとめる。だめなら FFmpeg の AAC で作る
        let mux_temp = final_path.with_extension("mux.tmp.mov");
        let complete: Option<Vec<(PathBuf, Encoded, TrackAudio)>> = chosen.into_iter().collect();
        let coreaudio_result = match complete {
            Some(parts) => {
                let paths: Vec<PathBuf> = parts.iter().map(|p| p.0.clone()).collect();
                let encoded: Vec<Encoded> = parts.iter().map(|p| p.1).collect();
                mux_coreaudio(ffmpeg, &live_temp, &paths, &encoded, &mux_temp, separate_tracks)
                    .map(|()| parts.iter().map(|p| p.2).collect::<Vec<_>>())
            }
            None => Err(live_errors.join(" / ")),
        };
        let result = match coreaudio_result {
            Ok(sources) => Ok(ProxyReport { tracks: sources, note }),
            Err(error) => match mux_ffmpeg_aac(ffmpeg, &live_temp, main_path, track_count, &mux_temp, separate_tracks) {
                Ok(()) => Ok(ProxyReport {
                    tracks: vec![TrackAudio::FfmpegAacFallback; track_count],
                    note: Some(with_detail(tr!(
                        ja: "CoreAudio AACで作れなかったため、FFmpegのAACで作りました。",
                        zh_hans: "无法用 CoreAudio AAC 制作，因此改用 FFmpeg 的 AAC 制作。",
                        zh_hant: "無法用 CoreAudio AAC 製作，因此改用 FFmpeg 的 AAC 製作。",
                        ko: "CoreAudio AAC로 만들 수 없어서 FFmpeg의 AAC로 만들었습니다.",
                        en: "CoreAudio AAC could not be used, so FFmpeg's AAC was used instead.",
                    ), error)),
                }),
                Err(fallback_error) => Err(format!("{error} / {fallback_error}")),
            },
        };
        let result = result.and_then(|report| replace(&mux_temp, &final_path).map(|()| report));
        let _ = std::fs::remove_file(&mux_temp);
        let _ = std::fs::remove_file(&live_temp);
        for path in temps {
            let _ = std::fs::remove_file(path);
        }
        result
    }

    /// ffmpeg が失敗したときなどに、待っているスレッドと一時ファイルを片付ける (プロキシは作らない)。
    pub fn abandon(self) {
        for track in self.tracks {
            track.abandon();
        }
        let _ = std::fs::remove_file(&self.live_temp);
    }
}

/// 一時ファイルを正式な名前にする (既にあれば置き換える)。
fn replace(temp: &Path, final_path: &Path) -> Result<(), String> {
    std::fs::rename(temp, final_path).map_err(|e| with_detail(tr!(
        ja: "プロキシを保存できませんでした。",
        zh_hans: "无法保存代理文件。",
        zh_hant: "無法儲存代理檔案。",
        ko: "프록시를 저장할 수 없습니다.",
        en: "Could not save the proxy.",
    ), e))
}

/// 前回このソフトが途中で終わったときに残った、同じフォルダーの一時ファイルを片付ける。
/// ffmpeg の AAC で書いていたプロキシ (`.live.tmp.mov`) は、このソフトが落ちても ffmpeg が最後まで書いて
/// 完成していることがあるので、完成していれば正式な名前にして残す。それ以外 (仕上げ前の部品) は消す。
/// 使用中 (まだ ffmpeg が書いている) のファイルは名前の変更も削除も失敗するので、そのまま残る。
fn sweep_stale_temps(final_path: &Path) {
    let Some(folder) = final_path.parent() else { return };
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if !name.contains("_Proxy.") || !name.contains(TEMP_MARK) || !path.is_file() {
            continue;
        }
        if let Some(stem) = name.strip_suffix(".live.tmp.mov") {
            let recovered = folder.join(format!("{stem}.mov"));
            if !recovered.exists() && mov::has_movie_header(&path) && std::fs::rename(&path, &recovered).is_ok() {
                continue;
            }
        }
        let _ = std::fs::remove_file(&path);
    }
}

fn track_metadata(args: &mut Vec<String>, separate_tracks: bool) {
    if separate_tracks {
        args.extend(
            [
                "-metadata:s:a:0", "title=VRChat", "-metadata:s:a:1", "title=Microphone",
                "-disposition:a:0", "default", "-disposition:a:1", "0",
            ]
            .map(String::from),
        );
    }
}

/// 映像 (一時ファイル) + CoreAudio の AAC (ADTS) → プロキシ。先頭の遅延は `-itsoffset` で、末尾の埋め草は編集リストで除く。
fn mux_coreaudio(
    ffmpeg: &FfmpegRunner,
    video: &Path,
    aac: &[PathBuf],
    encoded: &[Encoded],
    output: &Path,
    separate_tracks: bool,
) -> Result<(), String> {
    let mut args: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"].map(String::from).to_vec();
    args.push(video.to_string_lossy().into_owned());
    for (path, info) in aac.iter().zip(encoded) {
        let offset = info.priming as f64 / coreaudio::SAMPLE_RATE as f64;
        args.extend(["-itsoffset".into(), format!("-{offset:.9}"), "-f".into(), "aac".into(), "-i".into()]);
        args.push(path.to_string_lossy().into_owned());
    }
    args.extend(["-map", "0:v:0"].map(String::from));
    for index in 0..aac.len() {
        args.extend(["-map".into(), format!("{}:a:0", index + 1)]);
    }
    args.extend(["-c", "copy", "-tag:v", "hvc1", "-movie_timescale", "48000", "-f", "mov"].map(String::from));
    track_metadata(&mut args, separate_tracks);
    args.push(output.to_string_lossy().into_owned());
    ffmpeg.run(&args, Duration::from_secs(600)).map_err(|e| with_detail(tr!(
        ja: "プロキシをまとめられませんでした。",
        zh_hans: "无法合并代理文件。",
        zh_hant: "無法合併代理檔案。",
        ko: "프록시를 합칠 수 없습니다.",
        en: "Could not put the proxy together.",
    ), e))?;
    let samples: Vec<u64> = encoded.iter().map(|e| e.frames).collect();
    mov::trim_audio_tracks(output, &samples, coreaudio::SAMPLE_RATE)
        .map_err(|e| with_detail(tr!(
            ja: "プロキシの音声の長さを合わせられませんでした。",
            zh_hans: "无法对齐代理文件的音频长度。",
            zh_hant: "無法對齊代理檔案的音訊長度。",
            ko: "프록시 오디오 길이를 맞출 수 없습니다.",
            en: "Could not match the proxy audio length.",
        ), e))?;
    Ok(())
}

/// 映像 (一時ファイル) + 4K 録画の音声 (PCM) を ffmpeg の AAC にしてプロキシを作る (CoreAudio で作れなかったとき)。
/// 音声トラックは 1 本ずつ別の入力として開く (まとめて開くと 4K の映像まで読むため、とても遅くなる)。
fn mux_ffmpeg_aac(
    ffmpeg: &FfmpegRunner,
    video: &Path,
    main: &Path,
    track_count: usize,
    output: &Path,
    separate_tracks: bool,
) -> Result<(), String> {
    let mut args: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"].map(String::from).to_vec();
    args.push(video.to_string_lossy().into_owned());
    for _ in 0..track_count {
        args.push("-i".into());
        args.push(main.to_string_lossy().into_owned());
    }
    args.extend(["-map", "0:v:0"].map(String::from));
    for index in 0..track_count {
        args.extend(["-map".into(), format!("{}:a:{index}", index + 1)]);
    }
    args.extend(["-c:v", "copy", "-tag:v", "hvc1"].map(String::from));
    args.extend(["-c:a", "aac", "-q:a", "0", "-aac_coder", "twoloop", "-ar", "48000", "-ac", "2"].map(String::from));
    args.extend(["-movie_timescale", "48000", "-f", "mov"].map(String::from));
    track_metadata(&mut args, separate_tracks);
    args.push(output.to_string_lossy().into_owned());
    ffmpeg.run(&args, Duration::from_secs(3600)).map_err(|e| with_detail(tr!(
        ja: "プロキシの音声を作れませんでした。",
        zh_hans: "无法制作代理文件的音频。",
        zh_hant: "無法製作代理檔案的音訊。",
        ko: "프록시 오디오를 만들 수 없습니다.",
        en: "Could not make the proxy audio.",
    ), e))
}

/// 4K 録画の音声トラック `index` の PCM を取り出して、CoreAudio AAC (ADTS) で作り直す。
/// 4K 録画と同じサンプル数になったときだけ成功。
fn recover_track(ffmpeg: &FfmpegRunner, main: &Path, index: usize, expected: u64, aac: &Path) -> Result<Encoded, String> {
    #[cfg(test)]
    if test_hooks::RECOVERY_FAILS.load(Ordering::SeqCst) {
        return Err("(テスト) 作り直しに失敗".into());
    }
    let mut args: Vec<String> =
        ["-hide_banner", "-nostdin", "-loglevel", "error", "-ignore_editlist", "1", "-i"].map(String::from).to_vec();
    args.push(main.to_string_lossy().into_owned());
    args.extend(["-map".into(), format!("0:a:{index}")]);
    args.extend(["-c:a", "pcm_f32le", "-ar", "48000", "-ac", "2", "-f", "f32le", "pipe:1"].map(String::from));
    let file = File::create(aac).map_err(|e| with_detail(tr!(
        ja: "一時ファイルを作れませんでした。",
        zh_hans: "无法创建临时文件。",
        zh_hant: "無法建立暫存檔案。",
        ko: "임시 파일을 만들 수 없습니다.",
        en: "Could not create a temporary file.",
    ), e))?;
    let (mut child, mut stdout, stderr) = ffmpeg.spawn_reading(&args)?;
    let encoder = match std::thread::Builder::new()
        .name(format!("4KVRC Proxy CoreAudio AAC recovery {index}"))
        .spawn(move || {
            let mut writer = BufWriter::with_capacity(256 * 1024, file);
            coreaudio::encode_stream(&mut stdout, &mut writer)
        }) {
        Ok(encoder) => encoder,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error.to_string());
        }
    };
    // 実測で 100 倍速以上。長い録画でも十分に間に合う期限にする
    let deadline = Instant::now() + Duration::from_secs(300.max(expected / coreaudio::SAMPLE_RATE as u64 / 10));
    while !encoder.is_finished() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(tr!(
                ja: "作り直しがタイムアウトしました。",
                zh_hans: "重新制作超时。",
                zh_hant: "重新製作逾時。",
                ko: "다시 만들기 시간이 초과되었습니다.",
                en: "Remaking the audio timed out.",
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let encoded = encoder.join().unwrap_or_else(|_| Err(tr!(
        ja: "CoreAudio AACの符号化が異常終了しました。",
        zh_hans: "CoreAudio AAC 编码异常结束。",
        zh_hant: "CoreAudio AAC 編碼異常結束。",
        ko: "CoreAudio AAC 인코딩이 비정상 종료되었습니다.",
        en: "CoreAudio AAC encoding crashed.",
    )));
    let status = child.wait().map_err(|e| e.to_string())?;
    let log = stderr.join().unwrap_or_default();
    let encoded = encoded?;
    if !status.success() {
        return Err(with_detail(tr!(
            ja: "4K録画の音声を読めませんでした。",
            zh_hans: "无法读取 4K 录制的音频。",
            zh_hant: "無法讀取 4K 錄影的音訊。",
            ko: "4K 녹화의 오디오를 읽을 수 없습니다.",
            en: "Could not read the 4K recording's audio.",
        ), log.trim()));
    }
    if encoded.frames != expected {
        let frames = encoded.frames;
        return Err(tr!(
            ja: "長さが4K録画と合いません(CoreAudio {frames} / 4K {expected} サンプル)。",
            zh_hans: "长度与 4K 录制不一致（CoreAudio {frames} / 4K {expected} 个采样）。",
            zh_hant: "長度與 4K 錄影不一致（CoreAudio {frames} / 4K {expected} 個取樣）。",
            ko: "길이가 4K 녹화와 맞지 않습니다(CoreAudio {frames} / 4K {expected} 샘플).",
            en: "The length does not match the 4K recording (CoreAudio {frames} / 4K {expected} samples).",
        ));
    }
    Ok(encoded)
}

// ------------------------------------------------------------------ 音声トラック 1 本の受け取りと符号化

struct SendableHandle(HANDLE);
unsafe impl Send for SendableHandle {}

/// スレッドの終わりで (パニックしても) パイプを閉じる。
struct PipeGuard(SendableHandle);

impl Drop for PipeGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0.0);
        }
    }
}

/// 録画中に 1 本の音声トラックを受け取り、CoreAudio AAC にする。
/// - 読み取りスレッド: パイプを最後まで読み続け、待ち行列に入れる (入らなければ捨てて「取りこぼし」にする)
/// - 符号化スレッド: 待ち行列から読んで CoreAudio AAC にする
struct AudioTrackEncoder {
    pipe_name: Vec<u16>,
    pipe_path: String,
    aac_path: PathBuf,
    reader: Option<JoinHandle<()>>,
    encoder: Option<JoinHandle<Result<Encoded, String>>>,
    /// 符号化に渡せなかったデータがあった (待ち行列があふれた・符号化が先に終わった)
    dropped: Arc<AtomicBool>,
    /// ffmpeg が終わった後に立てる。パイプのエラーが続くときだけ、読み取りスレッドはこれを見て終わる
    stop: Arc<AtomicBool>,
}

impl AudioTrackEncoder {
    fn start(index: usize, aac_path: PathBuf) -> Result<Self, String> {
        let pipe_path =
            format!(r"\\.\pipe\4kvrc-proxy-audio{index}-{}-{}", std::process::id(), crate::win::unique_token());
        let pipe_name = wide(&pipe_path);
        let pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(pipe_name.as_ptr()),
                PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                0,
                1024 * 1024,
                0,
                None,
            )
        };
        if pipe == INVALID_HANDLE_VALUE || pipe.is_invalid() {
            return Err(with_detail(tr!(
                ja: "プロキシの音声パイプを作成できませんでした。",
                zh_hans: "无法创建代理文件的音频管道。",
                zh_hant: "無法建立代理檔案的音訊管道。",
                ko: "프록시 오디오 파이프를 만들 수 없습니다.",
                en: "Could not create the proxy audio pipe.",
            ), windows::core::Error::from_thread()));
        }
        let file = match File::create(&aac_path) {
            Ok(file) => file,
            Err(error) => {
                unsafe {
                    let _ = CloseHandle(pipe);
                }
                return Err(with_detail(tr!(
                    ja: "プロキシの音声の一時ファイルを作れませんでした。",
                    zh_hans: "无法创建代理音频的临时文件。",
                    zh_hant: "無法建立代理音訊的暫存檔案。",
                    ko: "프록시 오디오 임시 파일을 만들 수 없습니다.",
                    en: "Could not create a temporary file for the proxy audio.",
                ), error));
            }
        };
        let (sender, receiver) = sync_channel::<Vec<u8>>(QUEUE_CHUNKS);
        let dropped = Arc::new(AtomicBool::new(false));

        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let stall_marker = aac_path.to_string_lossy().contains(test_hooks::STALL_MARKER);
        // スレッドを起動できなかったときも、パイプが閉じるように先に包む
        let pipe = PipeGuard(SendableHandle(pipe));
        let (reader_dropped, reader_stop) = (dropped.clone(), stop.clone());
        let reader = std::thread::Builder::new()
            .name(format!("4KVRC Proxy audio pipe {index}"))
            .spawn(move || read_pipe(pipe, sender, &reader_dropped, &reader_stop))
            .map_err(|e| e.to_string())?;

        let encoder = match std::thread::Builder::new()
            .name(format!("4KVRC Proxy CoreAudio AAC {index}"))
            .spawn(move || {
                let mut input = QueueReader { receiver, chunk: Vec::new(), position: 0 };
                let writer = BufWriter::with_capacity(256 * 1024, file);
                #[cfg(test)]
                let mut writer = test_hooks::wrap_writer(index, &stall_marker, writer);
                #[cfg(not(test))]
                let mut writer = writer;
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| coreaudio::encode_stream(&mut input, &mut writer)))
                    .unwrap_or_else(|_| Err(tr!(
                        ja: "CoreAudio AACの符号化が異常終了しました。",
                        zh_hans: "CoreAudio AAC 编码异常结束。",
                        zh_hant: "CoreAudio AAC 編碼異常結束。",
                        ko: "CoreAudio AAC 인코딩이 비정상 종료되었습니다.",
                        en: "CoreAudio AAC encoding crashed.",
                    )))
                // ここで受け取り口 (receiver) が閉じる。読み取りスレッドはそれ以降のデータを捨てて「取りこぼし」にする
            }) {
            Ok(encoder) => encoder,
            Err(error) => {
                // 接続を待っている読み取りスレッドを終わらせる
                stop.store(true, Ordering::SeqCst);
                unblock_pipe(&pipe_name);
                return Err(error.to_string());
            }
        };
        Ok(Self { pipe_name, pipe_path, aac_path, reader: Some(reader), encoder: Some(encoder), dropped, stop })
    }

    /// ffmpeg が終わった後に、残りの符号化を待って結果を受け取る。
    fn finish(mut self) -> Result<Encoded, String> {
        // ffmpeg が一度も接続しなかった場合は、こちらから接続して待機を解く
        // (接続済みならパイプは使用中なので、この接続は失敗して何も起きない)
        self.unblock();
        self.stop.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(120);
        let wait = |finished: &dyn Fn() -> bool| {
            while !finished() {
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            true
        };
        let reader = self.reader.take().expect("reader");
        let encoder = self.encoder.take().expect("encoder");
        if !wait(&|| reader.is_finished() && encoder.is_finished()) {
            return Err(tr!(
                ja: "プロキシの音声の符号化がタイムアウトしました。",
                zh_hans: "代理音频编码超时。",
                zh_hant: "代理音訊編碼逾時。",
                ko: "프록시 오디오 인코딩 시간이 초과되었습니다.",
                en: "Encoding the proxy audio timed out.",
            ));
        }
        let _ = reader.join();
        let encoded = encoder.join().unwrap_or_else(|_| Err(tr!(
            ja: "プロキシの音声の符号化が異常終了しました。",
            zh_hans: "代理音频编码异常结束。",
            zh_hant: "代理音訊編碼異常結束。",
            ko: "프록시 오디오 인코딩이 비정상 종료되었습니다.",
            en: "Encoding the proxy audio crashed.",
        )))?;
        if self.dropped.load(Ordering::SeqCst) {
            return Err(tr!(
                ja: "CoreAudio AACの符号化が追いつかず、音声を取りこぼしました。",
                zh_hans: "CoreAudio AAC 编码跟不上，丢失了部分音频。",
                zh_hant: "CoreAudio AAC 編碼跟不上，遺失了部分音訊。",
                ko: "CoreAudio AAC 인코딩이 따라가지 못해 오디오 일부가 누락되었습니다.",
                en: "CoreAudio AAC encoding could not keep up and dropped audio.",
            ));
        }
        Ok(encoded)
    }

    fn abandon(mut self) {
        self.unblock();
        self.stop.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        let reader = self.reader.take();
        let encoder = self.encoder.take();
        while Instant::now() < deadline
            && !(reader.as_ref().is_none_or(|h| h.is_finished()) && encoder.as_ref().is_none_or(|h| h.is_finished()))
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        if let Some(reader) = reader.filter(|h| h.is_finished()) {
            let _ = reader.join();
        }
        if let Some(encoder) = encoder.filter(|h| h.is_finished()) {
            let _ = encoder.join();
        }
        let _ = std::fs::remove_file(&self.aac_path);
    }

    fn unblock(&self) {
        unblock_pipe(&self.pipe_name);
    }
}

/// 接続を待っているパイプに、こちらから接続してすぐ閉じる (待機を解く)。
fn unblock_pipe(pipe_name: &[u16]) {
    unsafe {
        if let Ok(handle) = CreateFileW(
            PCWSTR(pipe_name.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            Default::default(),
            None,
        ) {
            let _ = CloseHandle(handle);
        }
    }
}

/// パイプを ffmpeg が閉じるまで読み続ける。符号化に渡せなかったデータは捨てて `dropped` にする。
/// (途中で読むのをやめたり閉じたりすると、ffmpeg 全体 = 4K 録画まで止まってしまう。
/// エラーが続いても閉じずに再試行し、ffmpeg が終わった後 (`stop`) にだけあきらめる)
fn read_pipe(pipe: PipeGuard, sender: SyncSender<Vec<u8>>, dropped: &AtomicBool, stop: &AtomicBool) {
    let handle = pipe.0.0;
    let mut backoff = Duration::from_millis(1);
    loop {
        match unsafe { ConnectNamedPipe(handle, None) } {
            Ok(()) => break,
            Err(error)
                if error.code() == ERROR_PIPE_CONNECTED.to_hresult() || error.code() == ERROR_NO_DATA.to_hresult() =>
            {
                break;
            }
            Err(_) if stop.load(Ordering::SeqCst) => return,
            Err(_) => {
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_millis(100));
            }
        }
    }
    let mut buffer = vec![0u8; CHUNK_BYTES];
    let mut pending: Vec<u8> = Vec::with_capacity(CHUNK_BYTES * 2);
    let mut sender = Some(sender);
    let mut backoff = Duration::from_millis(1);
    loop {
        let mut read = 0u32;
        match unsafe { ReadFile(handle, Some(&mut buffer), Some(&mut read), None) } {
            Ok(()) if read == 0 => {
                // 0 バイトの読み取りは終わりではない (終わりは ERROR_BROKEN_PIPE)
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(()) => {
                backoff = Duration::from_millis(1);
                let Some(queue) = &sender else { continue };
                pending.extend_from_slice(&buffer[..read as usize]);
                if pending.len() < CHUNK_BYTES {
                    continue;
                }
                match queue.try_send(std::mem::replace(&mut pending, Vec::with_capacity(CHUNK_BYTES * 2))) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                        // 符号化が止まっている・先に終わった: ここから先は捨て、録画後に作り直す
                        dropped.store(true, Ordering::SeqCst);
                        sender = None;
                    }
                }
            }
            Err(error)
                if error.code() == ERROR_BROKEN_PIPE.to_hresult()
                    || error.code() == ERROR_PIPE_NOT_CONNECTED.to_hresult() =>
            {
                break;
            }
            Err(_) if stop.load(Ordering::SeqCst) => {
                dropped.store(true, Ordering::SeqCst);
                break;
            }
            Err(_) => {
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_millis(100));
            }
        }
    }
    // 残りを渡す (ffmpeg はもう閉じているので、待ってもかまわない)
    if let Some(queue) = sender
        && !pending.is_empty()
        && queue.send(pending).is_err()
    {
        dropped.store(true, Ordering::SeqCst);
    }
    // ここで送り口 (sender) が閉じ、符号化スレッドは入力の終わりを受け取る
}

/// 待ち行列を `Read` として読む。
struct QueueReader {
    receiver: Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    position: usize,
}

impl Read for QueueReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.position >= self.chunk.len() {
            match self.receiver.recv() {
                Ok(chunk) => {
                    self.chunk = chunk;
                    self.position = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let count = buf.len().min(self.chunk.len() - self.position);
        buf[..count].copy_from_slice(&self.chunk[self.position..self.position + count]);
        self.position += count;
        Ok(count)
    }
}

/// テスト用: CoreAudio AAC の失敗をわざと起こす。
#[cfg(test)]
pub mod test_hooks {
    use std::io::Write;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    /// (トラック, パケット数): そのトラックの一時ファイルへの書き込みを、指定のパケット数の後で失敗させる
    pub static FAIL_AFTER: Mutex<Option<(usize, u64)>> = Mutex::new(None);
    /// 録画後の作り直しを失敗させる
    pub static RECOVERY_FAILS: AtomicBool = AtomicBool::new(false);
    /// 一時ファイルの名前にこれが入っていたら、最初の書き込みを 3 秒止める (書き込みの一時停止の再現)
    pub const STALL_MARKER: &str = "stall-test";

    pub fn wrap_writer<W: Write + Send + 'static>(index: usize, stall: &bool, inner: W) -> Box<dyn Write + Send> {
        if *stall {
            return Box::new(StallWriter { inner, stalled: false });
        }
        match *FAIL_AFTER.lock().unwrap() {
            Some((track, packets)) if track == index => Box::new(FaultWriter { inner, remaining: packets }),
            _ => Box::new(inner),
        }
    }

    struct StallWriter<W> {
        inner: W,
        stalled: bool,
    }

    impl<W: Write> Write for StallWriter<W> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if !self.stalled {
                self.stalled = true;
                std::thread::sleep(std::time::Duration::from_secs(3));
            }
            self.inner.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }

    struct FaultWriter<W> {
        inner: W,
        remaining: u64,
    }

    impl<W: Write> Write for FaultWriter<W> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.remaining == 0 {
                return Err(std::io::Error::other("(テスト) 書き込みに失敗"));
            }
            self.remaining -= 1;
            self.inner.write_all(buf)?;
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// 一時ファイルの書き込みが止まっても、パイプの書き手 (ffmpeg) を待たせず、音声も取りこぼさない。
    /// 実時間の ffmpeg と同じく 8 KiB ずつ、読み取りが追いつく間隔で 20 秒分を書く
    /// (待ち行列の数え方が「読み取り 1 回 = 1 件」だと、符号化が止まっている 3 秒の間にここであふれる)
    #[test]
    fn stalled_encoder_neither_blocks_writer_nor_drops_audio() {
        if !coreaudio::available() {
            eprintln!("skip: CoreAudio AAC がありません");
            return;
        }
        let folder = std::env::temp_dir().join(format!("4kvrc-proxy-test-{}", crate::win::unique_token()));
        std::fs::create_dir_all(&folder).unwrap();
        let aac = folder.join(format!("{}.a0.tmp.aac", test_hooks::STALL_MARKER));
        let track = AudioTrackEncoder::start(0, aac).unwrap();
        let mut client = std::fs::OpenOptions::new().write(true).open(&track.pipe_path).unwrap();

        let frames = 48_000u64 * 20;
        let mut pcm = Vec::with_capacity(frames as usize * 8);
        for i in 0..frames {
            let sample = (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.25;
            pcm.extend_from_slice(&sample.to_le_bytes());
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        let started = Instant::now();
        let mut slowest = Duration::ZERO;
        for chunk in pcm.chunks(8192) {
            let write_started = Instant::now();
            client.write_all(chunk).unwrap();
            slowest = slowest.max(write_started.elapsed());
            std::thread::sleep(Duration::from_millis(1));
        }
        let write_time = started.elapsed();
        drop(client);

        let encoded = track.finish().unwrap();
        let _ = std::fs::remove_dir_all(&folder);
        eprintln!("wrote 20 s in {write_time:?}, slowest write {slowest:?}");
        assert!(write_time < Duration::from_secs(3), "the encoder stall reached the writer: {write_time:?}");
        assert!(slowest < Duration::from_millis(200), "writer was blocked for {slowest:?}");
        assert_eq!(encoded.frames, frames);
    }
}
