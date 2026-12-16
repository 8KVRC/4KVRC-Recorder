# プロキシ音声 (CoreAudio AAC) の取りこぼし対策

## 背景

プロキシの音声は、CoreAudio AAC が使える PC では次のように作っている。

1. 4K 録画と同じ ffmpeg が、音声トラックごとの PCM (f32le・48 kHz・2ch) を名前付きパイプに書く
2. このソフトがパイプを読み、CoreAudio AAC (VBR 最高品質) の ADTS 一時ファイルにする
3. 録画後、映像だけの一時ファイルと AAC を `-c copy` でまとめ、先頭の遅延 (priming) と末尾の埋め草を
   .mov の編集リストで除いて、4K 録画とサンプル単位で同じ長さにする

以前は、録画中に CoreAudio の符号化が 1 回でも失敗すると、そのプロキシは全トラックが FFmpeg の AAC
(`-q:a 0 -aac_coder twoloop`) での作り直しになり、CoreAudio の音質が失われていた。

## 失敗の原因 (調査結果)

| 原因 | 以前の結果 |
|---|---|
| 一時ファイルの書き込みが一時的に止まる (ウイルス対策・HDD の待ちなど) | パイプの読み取りも止まり、約 4 秒で ffmpeg 全体 (= 4K 録画) が止まる |
| 一時ファイルの書き込み失敗 (容量不足など) / CoreAudio のエラー / パニック | FFmpeg の AAC で全トラック作り直し |
| パイプの読み取りエラーで符号化が終わる | 読み捨てが止まり、パイプが閉じて ffmpeg 全体が止まるおそれ |
| パイプから 0 バイトの読み取り (`Ok(0)`) が途中で返る | 入力の終わりと見なされ、音声が短いまま「成功」になるおそれ |

録画の途中で CoreAudio の変換器を作り直す方法は採らなかった。作り直すたびに新しい遅延 (2112 サンプル) と
前の変換器の埋め草が入り、つなぎ目で 44〜65 ms ずれる。サンプル単位で合わせるには、直近の PCM を保持して
パケット単位で継ぎ合わせる処理が必要で、容量不足のような「毎回失敗する」原因には効かない。

## 対策

### 1. パイプの読み取りと符号化を別のスレッドにする

- 読み取りスレッドは ffmpeg がパイプを閉じる (`ERROR_BROKEN_PIPE`) まで必ず読み続ける
- 読んだデータは 64 KiB ずつにまとめてから待ち行列 (64 KiB x 400 ≒ 25 MB ≒ 約 68 秒分) に入れ、符号化スレッドが
  取り出す。ffmpeg は実時間では 1 回に 8 KiB (1024 サンプル) ずつ書くので、読んだ単位のまま入れると待ち行列は
  約 8.5 秒分しか持たない (レビューで見つかり、修正した)
- 待ち行列があふれた・符号化が先に終わった場合は、以降のデータを捨てて「取りこぼし」と記録する
  (パイプは閉じないので、4K 録画は止まらない)
- 0 バイトの読み取りは終わりと見なさない。終わりは `ERROR_BROKEN_PIPE` / `ERROR_PIPE_NOT_CONNECTED` だけ
- 接続や読み取りのエラーは、閉じずに少し待って (最大 100 ms 間隔) 再試行し続ける。あきらめるのは ffmpeg が
  終わった後 (`finish` / `abandon` が `stop` を立てた後) だけ
- スレッドを起動できなかったときも、パイプを閉じ、接続待ちのスレッドを解放する

### 2. 失敗したトラックだけを、録画後に 4K 録画の PCM から CoreAudio AAC で作り直す

4K 録画 (main.mov) には、プロキシに送ったものと同じ PCM が入っている。

- 録画中の結果がエラー・取りこぼしあり・サンプル数が 4K 録画 (`stts` の合計) と違う、のどれかなら作り直す
- `ffmpeg -ignore_editlist 1 -i main.mov -map 0:a:N -c:a pcm_f32le -ar 48000 -ac 2 -f f32le pipe:1` の
  出力を、録画中と同じ `coreaudio::encode_stream` に通す。複数のトラックは並行して処理する
- 作り直した AAC のサンプル数が 4K 録画と一致したときだけ使う。録画中に成功したトラックはそのまま使い、
  作り直したトラックと混ぜてまとめてよい (遅延の補正と長さの切り詰めはトラックごと)
- それもできなかったときだけ、従来どおり FFmpeg の AAC で作る。このとき音声トラックは 1 本ずつ別の入力として
  開く (1 つの入力で両方を読むと 4K の映像データまで読むため、約 11 倍のデータを読む)

処理の順番: 録画中の CoreAudio → 4K 録画からの CoreAudio での作り直し → FFmpeg の AAC

### 3. 結果の記録

`ProxySession::finish` は `ProxyReport { tracks: Vec<TrackAudio>, note }` を返す。

| `TrackAudio` | 意味 |
|---|---|
| `FfmpegAacLive` | CoreAudio が無い PC。録画中に FFmpeg の AAC で直接 |
| `CoreAudioLive` | 録画中に CoreAudio AAC で |
| `CoreAudioRecovered` | 録画後に 4K 録画の PCM から CoreAudio AAC で作り直した |
| `FfmpegAacFallback` | CoreAudio で作れなかったので FFmpeg の AAC で作った |

ログには `Proxy saved: ... (audio: [CoreAudioLive, CoreAudioRecovered])` のように出る。
作り直したときは `Proxy audio recovery:` に理由も出る。

## 測定 (i9-14900K・RTX 5090・Intel UHD 770)

調査用に、10 分の 4K60 HEVC (435 Mbps・32.9 GB) と PCM 2 トラックの main.mov で測った。

| 処理 | 時間 (音声 10 分) |
|---|---|
| main.mov から音声 1 トラックだけ取り出す (映像は読まない) | 0.14 s |
| 取り出しながら CoreAudio AAC にする | 3.3〜4.3 s (141〜181 倍速) |
| 2 トラックを並行して作り直す | 約 4 s |
| 従来の FFmpeg AAC (2 トラック) | 7.7 s |

- 作り直しにかかる時間は録画時間の約 1/150 (1 時間で約 24 秒、キャッシュに載っている場合)。従来の
  FFmpeg AAC より速い
- 作り直した AAC のサンプル数は 4K 録画と一致し、編集リスト・`tkhd`・`mvhd` も 4K 録画と同じ長さになった
- CoreAudio の VBR は同じ PCM でも毎回わずかに違うバイト列になる (数バイト)。テストではハッシュではなく
  サンプル数と編集リストで比べる
- マイクをまとめた 1 トラックの場合、4K 録画は s16 なので、作り直した音声は録画中のもの (f32) と最大
  16 bit の 1 LSB 違う。プロキシとしては聞き分けられない

## テスト

テストのときだけ、わざと失敗を起こせる (`proxy::test_hooks`)。

| テスト | 起こす失敗 | 確かめること |
|---|---|---|
| `hardware_pipeline_with_coreaudio_proxy` | なし | `[CoreAudioLive, CoreAudioLive]` |
| `hardware_pipeline_with_coreaudio_proxy_recovers` | マイクのトラックの書き込みを 50 パケット後に失敗させる | `[CoreAudioLive, CoreAudioRecovered]` |
| `hardware_pipeline_with_coreaudio_proxy_falls_back_to_ffmpeg_aac` | VRChat のトラックを失敗させ、作り直しも失敗させる | `[FfmpegAacFallback, FfmpegAacFallback]` |
| `hardware_pipeline_with_ffmpeg_aac_proxy` | なし (CoreAudio を使わない) | `[FfmpegAacLive, FfmpegAacLive]` |
| `coreaudio::tests::read_error_is_reported` | 読み取りが途中で失敗 | 成功扱いにせずエラーを返す |
| `proxy::tests::stalled_encoder_neither_blocks_writer_nor_drops_audio` | 一時ファイルの最初の書き込みを 3 秒止め、その間に実時間の ffmpeg と同じく 8 KiB ずつ 20 秒分を書く | 書き手は待たされず (1 回の書き込みは最長 58 µs)、サンプル数も 20 秒分ちょうど |

`stalled_encoder_...` は、待ち行列に読んだ単位のまま入れる (修正前の) 作りに戻すと「取りこぼしました」で失敗する
ことを確かめてある。

どのハードウェアテストも、従来どおり「フレーム数が 4K 録画と同じ」「プロキシの音声の編集リスト・`tkhd` が
4K 録画の PCM のサンプル数と同じ」「`mvhd` が全トラックの最大」を確かめている。

```powershell
cargo test hardware_pipeline_with -- --ignored --nocapture --test-threads=1
```

テスト用の失敗の設定はプロセス全体で共有するので、ハードウェアテストは `--test-threads=1` で動かす。
全テスト (`cargo test -- --include-ignored --test-threads=1`、Spout の送信テスト用プロセスを除く) は 80 件すべて成功。

## 残っている制限

- CoreAudio の `input_proc` (C から呼ばれる関数) の中でパニックすると、プロセスごと異常終了する
  (Rust のパニックは C の境界を越えられない)。現在の `input_proc` と、そこから呼ぶ入力の読み取り (`QueueReader`・ffmpeg の標準出力) はパニックしない作りになっている
- 4K 録画の音声トラック自体が壊れている場合は、作り直しも FFmpeg の AAC も失敗し、プロキシは作られない
- プロキシの仕上げは録画スレッドで同期して行う。別スレッドにすると、次の録画の一時ファイル掃除
  (`sweep_stale_temps`) が書き込み中のファイルを消してしまう (Rust はファイルを `FILE_SHARE_DELETE` で開くため、
  削除が成功し、以降の書き込みが失われる)
