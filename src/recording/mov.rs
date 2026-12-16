//! .mov (ISO BMFF) の箱を少しだけ読み書きする。
//!
//! - 音声トラックの `elst` (編集リスト) の長さを書き換えて、AAC の末尾の埋め草を再生しないようにする
//!   (multi-camera-video-edit の `trim_mp4_audio` を、トラックごとの長さに広げたもの)
//! - 音声トラックの本当のサンプル数 (`stts` の合計) を読む (確認用)

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// 子の箱の一覧: (種類, 中身の始まり, 中身の終わり)
fn children(b: &[u8], from: usize, to: usize) -> Vec<([u8; 4], usize, usize)> {
    let mut v = Vec::new();
    let mut p = from;
    while p + 8 <= to {
        let size = u32::from_be_bytes(b[p..p + 4].try_into().unwrap()) as usize;
        let (size, head) = if size == 1 && p + 16 <= to {
            (u64::from_be_bytes(b[p + 8..p + 16].try_into().unwrap()) as usize, 16)
        } else {
            (size, 8)
        };
        if size < head || p + size > to {
            break;
        }
        v.push((b[p + 4..p + 8].try_into().unwrap(), p + head, p + size));
        p += size;
    }
    v
}

fn find<'a>(list: &'a [([u8; 4], usize, usize)], kind: &[u8; 4]) -> impl Iterator<Item = &'a ([u8; 4], usize, usize)> {
    list.iter().filter(move |k| &k.0 == kind)
}

/// 一番上の `moov` を探して (中身の位置, 中身)。
fn read_moov(f: &mut File) -> std::io::Result<Option<(u64, Vec<u8>)>> {
    let len = f.metadata()?.len();
    let mut pos = 0u64;
    loop {
        if pos + 8 > len {
            return Ok(None);
        }
        f.seek(SeekFrom::Start(pos))?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8])?;
        let mut size = u32::from_be_bytes(h[..4].try_into().unwrap()) as u64;
        let mut head = 8;
        if size == 1 {
            f.read_exact(&mut h[8..16])?;
            size = u64::from_be_bytes(h[8..16].try_into().unwrap());
            head = 16;
        } else if size == 0 {
            size = len - pos;
        }
        if &h[4..8] == b"moov" {
            let mut moov = vec![0u8; (size - head) as usize];
            f.seek(SeekFrom::Start(pos + head))?;
            f.read_exact(&mut moov)?;
            return Ok(Some((pos + head, moov)));
        }
        if size < 8 {
            return Ok(None);
        }
        pos += size;
    }
}

/// 書き終えた .mov か (`moov` がある)。途中で止まった通常の .mov には無い。
pub fn has_movie_header(path: &Path) -> bool {
    File::open(path).ok().is_some_and(|mut f| matches!(read_moov(&mut f), Ok(Some(_))))
}

fn movie_timescale(moov: &[u8]) -> Option<u32> {
    let (_, s, _) = *find(&children(moov, 0, moov.len()), b"mvhd").next()?;
    // mvhd: version(1) flags(3) + (v0: ctime 4, mtime 4 / v1: 8, 8) + timescale(4)
    let at = if moov[s] == 1 { s + 20 } else { s + 12 };
    Some(u32::from_be_bytes(moov.get(at..at + 4)?.try_into().ok()?))
}

fn is_audio(moov: &[u8], trak: (usize, usize)) -> bool {
    find(&children(moov, trak.0, trak.1), b"mdia")
        .flat_map(|k| children(moov, k.1, k.2))
        .any(|k| &k.0 == b"hdlr" && moov.get(k.1 + 8..k.1 + 12) == Some(b"soun"))
}

/// 音声トラックごとの本当のサンプル数 (`stts` の合計、トラックの並び順)。
pub fn audio_sample_counts(path: &Path) -> std::io::Result<Vec<u64>> {
    let mut f = File::open(path)?;
    let Some((_, moov)) = read_moov(&mut f)? else { return Ok(Vec::new()) };
    let mut counts = Vec::new();
    for (_, s, e) in find(&children(&moov, 0, moov.len()), b"trak").copied().collect::<Vec<_>>() {
        if !is_audio(&moov, (s, e)) {
            continue;
        }
        let mut total = 0u64;
        for mdia in find(&children(&moov, s, e), b"mdia") {
            for minf in find(&children(&moov, mdia.1, mdia.2), b"minf") {
                for stbl in find(&children(&moov, minf.1, minf.2), b"stbl") {
                    for stts in find(&children(&moov, stbl.1, stbl.2), b"stts") {
                        let p = stts.1;
                        let n = u32::from_be_bytes(moov[p + 4..p + 8].try_into().unwrap()) as usize;
                        for i in 0..n {
                            let q = p + 8 + i * 8;
                            if q + 8 > stts.2 {
                                break;
                            }
                            let count = u32::from_be_bytes(moov[q..q + 4].try_into().unwrap()) as u64;
                            let delta = u32::from_be_bytes(moov[q + 4..q + 8].try_into().unwrap()) as u64;
                            total += count * delta;
                        }
                    }
                }
            }
        }
        counts.push(total);
    }
    Ok(counts)
}

/// `tkhd` の長さの位置 (中身の先頭から) と、64 ビットか。
fn tkhd_duration_at(moov: &[u8], tkhd_start: usize) -> (usize, bool) {
    if moov[tkhd_start] == 1 { (tkhd_start + 28, true) } else { (tkhd_start + 20, false) }
}

/// `mvhd` の長さの位置と、64 ビットか。
fn mvhd_duration_at(moov: &[u8], mvhd_start: usize) -> (usize, bool) {
    if moov[mvhd_start] == 1 { (mvhd_start + 24, true) } else { (mvhd_start + 16, false) }
}

fn read_duration(moov: &[u8], at: usize, wide: bool) -> u64 {
    if wide {
        u64::from_be_bytes(moov[at..at + 8].try_into().unwrap())
    } else {
        u32::from_be_bytes(moov[at..at + 4].try_into().unwrap()) as u64
    }
}

fn duration_bytes(duration: u64, wide: bool) -> Vec<u8> {
    if wide { duration.to_be_bytes().to_vec() } else { (duration.min(u32::MAX as u64) as u32).to_be_bytes().to_vec() }
}

/// 音声トラックの再生区間 (`elst` の最後の有効な区間) の長さを、トラックの並び順に `samples` (48 kHz のサンプル数) にする。
/// AAC の末尾の 1024 サンプル未満の埋め草を再生しないようにする。トラックの長さ (`tkhd`) と
/// ムービー全体の長さ (`mvhd`、全トラックの最長) も合わせる。書き換えたトラックの数を返す。
pub fn trim_audio_tracks(path: &Path, samples: &[u64], sample_rate: u32) -> std::io::Result<usize> {
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
    let Some((moov_at, moov)) = read_moov(&mut f)? else { return Ok(0) };
    let timescale = movie_timescale(&moov).unwrap_or(1000) as u128;
    let mut patched = 0;
    let mut audio_index = 0;
    let top = children(&moov, 0, moov.len());
    let mut longest = 0u64;
    for (_, s, e) in find(&top, b"trak").copied().collect::<Vec<_>>() {
        let tkhd = find(&children(&moov, s, e), b"tkhd").next().map(|k| tkhd_duration_at(&moov, k.1));
        if !is_audio(&moov, (s, e)) {
            if let Some((at, wide)) = tkhd {
                longest = longest.max(read_duration(&moov, at, wide));
            }
            continue;
        }
        let Some(&count) = samples.get(audio_index) else { break };
        audio_index += 1;
        let duration = (count as u128 * timescale / sample_rate as u128) as u64;
        let kids = children(&moov, s, e);
        for (_, es, ee) in find(&kids, b"edts").flat_map(|k| children(&moov, k.1, k.2)).filter(|k| &k.0 == b"elst") {
            // elst: version(1) flags(3) count(4) [segment_duration, media_time, rate]...
            let version = moov[es];
            let entries = u32::from_be_bytes(moov[es + 4..es + 8].try_into().unwrap()) as usize;
            let entry = if version == 1 { 20 } else { 12 };
            let mut target = None;
            for i in 0..entries {
                let p = es + 8 + i * entry;
                if p + entry > ee {
                    break;
                }
                let media_time = if version == 1 {
                    i64::from_be_bytes(moov[p + 8..p + 16].try_into().unwrap())
                } else {
                    i32::from_be_bytes(moov[p + 4..p + 8].try_into().unwrap()) as i64
                };
                if media_time >= 0 {
                    target = Some(p);
                }
            }
            if let Some(p) = target {
                let bytes = if version == 1 {
                    duration.to_be_bytes().to_vec()
                } else {
                    (duration.min(u32::MAX as u64) as u32).to_be_bytes().to_vec()
                };
                f.seek(SeekFrom::Start(moov_at + p as u64))?;
                f.write_all(&bytes)?;
                patched += 1;
            }
        }
        if let Some((at, wide)) = tkhd {
            f.seek(SeekFrom::Start(moov_at + at as u64))?;
            f.write_all(&duration_bytes(duration, wide))?;
            longest = longest.max(duration);
        }
    }
    if patched > 0
        && let Some((_, s, _)) = find(&top, b"mvhd").next()
    {
        let (at, wide) = mvhd_duration_at(&moov, *s);
        f.seek(SeekFrom::Start(moov_at + at as u64))?;
        f.write_all(&duration_bytes(longest, wide))?;
    }
    Ok(patched)
}

/// (ムービーの長さ, トラックごとの (音声か, 長さ)) (確認用、ムービーのタイムスケール単位)。
#[cfg(test)]
pub fn durations(path: &Path) -> std::io::Result<(u64, Vec<(bool, u64)>)> {
    let mut f = File::open(path)?;
    let Some((_, moov)) = read_moov(&mut f)? else { return Ok((0, Vec::new())) };
    let top = children(&moov, 0, moov.len());
    let movie = find(&top, b"mvhd").next().map(|k| {
        let (at, wide) = mvhd_duration_at(&moov, k.1);
        read_duration(&moov, at, wide)
    });
    let mut tracks = Vec::new();
    for (_, s, e) in find(&top, b"trak").copied().collect::<Vec<_>>() {
        if let Some(k) = find(&children(&moov, s, e), b"tkhd").next() {
            let (at, wide) = tkhd_duration_at(&moov, k.1);
            tracks.push((is_audio(&moov, (s, e)), read_duration(&moov, at, wide)));
        }
    }
    Ok((movie.unwrap_or(0), tracks))
}

/// 音声トラックごとの (編集リストの有効な区間の長さ, ムービーのタイムスケール) (確認用)。
#[cfg(test)]
pub fn audio_edit_durations(path: &Path) -> std::io::Result<Vec<(u64, u32)>> {
    let mut f = File::open(path)?;
    let Some((_, moov)) = read_moov(&mut f)? else { return Ok(Vec::new()) };
    let timescale = movie_timescale(&moov).unwrap_or(1000);
    let mut out = Vec::new();
    for (_, s, e) in find(&children(&moov, 0, moov.len()), b"trak").copied().collect::<Vec<_>>() {
        if !is_audio(&moov, (s, e)) {
            continue;
        }
        let kids = children(&moov, s, e);
        let mut duration = None;
        for (_, es, _) in find(&kids, b"edts").flat_map(|k| children(&moov, k.1, k.2)).filter(|k| &k.0 == b"elst") {
            let version = moov[es];
            let entries = u32::from_be_bytes(moov[es + 4..es + 8].try_into().unwrap()) as usize;
            let entry = if version == 1 { 20 } else { 12 };
            for i in 0..entries {
                let p = es + 8 + i * entry;
                let (segment, media_time) = if version == 1 {
                    (
                        u64::from_be_bytes(moov[p..p + 8].try_into().unwrap()),
                        i64::from_be_bytes(moov[p + 8..p + 16].try_into().unwrap()),
                    )
                } else {
                    (
                        u32::from_be_bytes(moov[p..p + 4].try_into().unwrap()) as u64,
                        i32::from_be_bytes(moov[p + 4..p + 8].try_into().unwrap()) as i64,
                    )
                };
                if media_time >= 0 {
                    duration = Some(segment);
                }
            }
        }
        out.push((duration.unwrap_or(0), timescale));
    }
    Ok(out)
}
