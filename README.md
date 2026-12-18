# かんたん VRChat 4K録画ソフト v2 (Rust + GPUI)

v1 (C# / WinForms) を Rust + [GPUI](https://gpui.rs) に移植し、次の機能を足したもの。
右クリックメニューの並びは v1 と同じ。

- **プロキシの同時作成** (常に作る): `<録画の保存先>\Proxies\<録画のファイル名>_Proxy.mov` (Premiere Pro と同じ形)
  - 640x360 (縦は 360x640)、バイキュービック縮小、HEVC CQP30 (NVIDIA: p7 / AMD: quality / Intel: veryslow)
  - 4K 録画と同じ ffmpeg で同時に書き出すので、フレーム数・長さが一致する (音声も編集リストでサンプル単位まで一致)
  - 音声: CoreAudio AAC (VBR 最高品質) が使える PC ではそれを、無ければ FFmpeg AAC (`-c:a aac -q:a 0 -aac_coder twoloop`)
  - 録画中の CoreAudio AAC が失敗したトラックは、録画後に 4K 録画の音声から CoreAudio AAC で作り直す ([docs/COREAUDIO_RECOVERY.md](docs/COREAUDIO_RECOVERY.md))
  - `CoreAudioToolbox.dll` は次の順に探す
    1. レジストリに登録された場所
    2. Program Files の決まった場所 (`Program Files\iTunes` と `Program Files\Common Files\Apple\Apple Application Support`)
    3. このソフトの隣の `QTfiles64`
  - 悪意のある DLL を読まないための対策
    - 1 と 2 は管理者しか書き込めない場所なので、そのまま読む
    - 3 は誰でも書き込める場所なので、フォルダの中の DLL が 1 つ残らず Apple か Microsoft の正しい署名のときだけ使う。
      署名の無い DLL や、ほかの署名者の DLL (iTunes のフォルダにある Gracenote の DLL など) が 1 つでも混ざっていれば、そのフォルダは使わない。
      確かめた DLL は、差し替えられないよう開いたままにする。リンク (再解析ポイント) も使わない
    - 一緒に読まれる DLL は、その DLL のフォルダと Windows のシステムのフォルダからだけ読む
- **GPU の割り当て**: 4K 録画は VRChat と同じ GPU、プロキシは内蔵 GPU やもう 1 枚の GPU があればそちら
- **Intel QSV** に対応 (4K は CQP14・軽さ優先、プロキシは CQP30・高圧縮)
- **CPU の配置**: このソフトと ffmpeg を、VRChat の邪魔にならない CPU に置く
- 初回起動時に GPU の設定を登録したら、メッセージを出さずにそのまま起動し直す
- 4K とプロキシは同じ色の行列で YUV にし、その情報 (mov の colr と HEVC の VUI) を書き込む
  (NVIDIA は BGRA を必ず BT.601 で変換するので BT.601、AMD・Intel は BT.709)
- 録画中に Windows のサインアウト・シャットダウン・再起動が始まったら、保存し終えるまで待ってもらう
- 試しエンコードは通ったのに本番で ffmpeg が失敗したときは、5 秒待って割り当てを決め直す。
  プロキシ込みで失敗したときは、10 分間は 4K だけで録画する (プロキシのせいで 4K 録画まで止めないため)
- **表示の言語**: 日本語・簡体中国語・繁体中国語・韓国語・英語。OS の表示言語に合わせ、それ以外の言語では英語で表示する
  - 対象はメニュー・通知・メッセージ・案内ウィンドウ・エラーの文。ログにだけ書く文は切り替えない
  - 環境変数 `VRC4K_LANG` (`ja`・`zh-Hans`・`zh-Hant`・`ko`・`en`) で言語を指定できる (動作確認用)
  - この README などの文書は日本語のみ (必要に応じて機械翻訳で読んでもらう想定)

## 構成

| 場所 | 内容 |
| --- | --- |
| `src/main.rs` | 多重起動防止、CPU の配置、GPU 優先設定と起動し直し |
| `src/cpu.rs` | CPU の構成を調べて置き場所を決める (vrchat_live の `cpu.rs` をもとに録画向けに変更) |
| `src/ui/` | GPUI アプリ本体 (トレイ操作・録画状態の通知)、4KVRC 案内ウィンドウ、合言葉入力欄 |
| `src/tray.rs` | 通知領域アイコン (Win32、専用スレッド)。右クリックメニュー・バルーン通知 |
| `src/recording/coordinator.rs` | Spout の監視 → 録画 → 保存 (プロキシの仕上げを含む) |
| `src/recording/encode_plan.rs`, `gpu.rs` | GPU の一覧、4K とプロキシのエンコーダーの割り当て、試しエンコード |
| `src/recording/ffmpeg.rs` | ffmpeg のコマンドライン (4K + プロキシ) |
| `src/recording/proxy.rs`, `coreaudio.rs`, `mov.rs` | プロキシの音声 (CoreAudio AAC)・仕上げ・編集リストの調整 |
| `src/recording/dll_trust.rs` | `QTfiles64` の DLL の署名の確認 |
| `src/recording/job.rs` | ffmpeg の CPU 割り当て (ジョブ オブジェクト)・優先度・EcoQoS の解除 |
| `src/settings.rs` | `settings.json` (v1 と互換、そのまま引き継ぐ) |
| `tools/` | 同梱する `ffmpeg.exe` と `SpoutLibrary.dll` |

設定とログは v1 と同じ `%LOCALAPPDATA%\4KVRC Recorder` に保存する。

開発・動作確認用の環境変数:
- `VRC4K_DATA_DIR`: 設定とログの保存先を変える (本番の設定を汚さずに試すとき)
- `VRC4K_CPU=off`: CPU の配置をしない (OS に任せる)

## GPU の割り当ての制約

ffmpeg は 1 回のコマンドの中で、エンコーダーごとに GPU を名指しできない (登録した機器を種類ごとに自動で渡す)。
そのため、4K とプロキシを別の GPU に分けられるのは次の場合だけ。それ以外はプロキシも 4K と同じ GPU で作る。

- メーカーが違う (NVIDIA + Intel 内蔵、NVIDIA + AMD 内蔵、AMD + Intel 内蔵 など)
- NVIDIA どうし (`-gpu` で番号を指定できる)

AMD どうし (Radeon + Ryzen の内蔵 GPU)、Intel どうし (Arc + Intel 内蔵) は分けない。

Spout の GPU (= VRChat の GPU) が表に無い型番でも、そのメーカーの標準の設定 (NVIDIA: p3 / AMD: speed) で試す。
それでも 4K を作れない (HEVC のエンコーダーが無い型番など) ときだけ、ほかの GPU で 4K を作る。

4K を作る GPU は、Spout が実際に使っている D3D11 デバイスの GPU を LUID (GPU ごとの識別子) で特定する。
同じ型番の GPU が 2 枚 (RTX 4090 ×2 など) あっても取り違えない。NVENC の番号 (`-gpu`) も
CUDA の LUID から割り出すので、DXGI と CUDA で並び順が違っても合う。
決めた割り当ては起動時に短い試しエンコードで確かめ、失敗したら次の候補にする
(古い Intel 内蔵 GPU がモニター未接続で使えない場合など)。

## CPU の配置

4K60fps のフレーム (約 2GB/秒) をメモリーで何度も写すため、1 コアあたりの転送の速さが要る。
i9-14900K での測定 (4K + プロキシ、1 フレームの書き込み時間、60fps には 16.7ms 未満が必要):

| 置き場所 | 書き込み時間 |
| --- | --- |
| 制限なし | 5.2ms |
| P コアの HT の仮想スレッドだけ | 4.9ms |
| E コア全部 + P コアの HT の仮想スレッド (採用) | 5.0ms |
| E コア全部 | 14.9ms |
| E コアの 4 個組 1 つ (vrchat_live の方針) | 19.0ms |

方針: ソケット/NUMA → L3 → コアの種類 (Intel: P/E/LP E、AMD: CCD/CCX・3D V-Cache・Zen c) → HT/SMT の順に、
VRChat が使うまとまりから離れたまとまりを選ぶ。Intel のハイブリッドは E コア + P コアの仮想スレッド
(P コアの物理スレッドは VRChat に空ける)。足りない構成 (LP E コアだけ、HT を切った Alder/Raptor Lake の E コアだけ、
論理 CPU 6 個未満) は OS に任せる。

起動した時点で Process Lasso などにより CPU の割り当てが既に決められていれば、何もしない。
起動した後に割り当てのルールを当てた場合は、ffmpeg にはこのソフトの割り当て (ジョブ オブジェクト) が優先される。
自分で CPU を割り当てたいときは `VRC4K_CPU=off` で、このソフトの配置を止められる。

## ビルド

```powershell
scripts\prepare-dependencies.ps1 -FfmpegPath <ffmpeg.exe のパス>   # 初回のみ
cargo build --release
scripts\publish.ps1   # artifacts\publish\win-x64 に配布用一式 (4KVRC Recorder.exe ほか)
```

CRT は静的リンク (`.cargo/config.toml`) なので、VC++ ランタイムのインストールは不要。

アイコンは `resources/4KVRC_Logo.ico` (ロゴ) を使う。ロゴはライセンスの対象外なので、改変版を配布するときは
ロゴを消すか、`VRC4K_PLACEHOLDER_ICON=1` を付けてビルドする。どちらの場合も代わりのアイコン
(`resources/placeholder.ico`) でビルドされる。

```powershell
$env:VRC4K_PLACEHOLDER_ICON = '1'; cargo build --release
```

## テスト

```powershell
cargo test                      # 単体テスト
cargo test -- --include-ignored # GPU・音声デバイス・Spout・CoreAudio を使う結合テストも実行
```

`realtime_throughput` (無視されるテスト) は実時間で 10 秒書き込んで間に合うかを測る。
`VRC4K_TEST_AFFINITY=0xFFFFAAAA` のように CPU のマスクを付けて、置き場所ごとの比較に使う。

## コードは AI 製です

かんたん VRChat 4K録画ソフト v2 のコードと文書は、AI (Anthropic の Claude Code を使用) が書きました。
LemonKaju が手で書いたコードはありません。LemonKaju は目標を決め、判断をしました。

元になった仕様書「4KVRC仕様設定の録画ソフト(仮称)」は LemonKaju が書きました。
最初の Electron 版と、v2 の元になった C# 版 (v1) は、この仕様書を元に、LemonKaju の依頼で FLA_fluffy さんの Claude が作りました。
同梱の FFmpeg と Spout、依存している Rust のクレートは、それぞれの作者によるものです。

## ライセンス

- ソースコードは [Apache License 2.0](LICENSE) で、改変・再配布・商用利用を含めて自由に使える
- **ロゴ (`resources/4KVRC_Logo.ico` と、そこから実行ファイルに入るアイコン) は対象外** で、権利を留保する。
  改変版を配布するときは、代わりのアイコン (`resources/placeholder.ico`、Apache License 2.0) か自分のアイコンを使う
- 「かんたん VRChat 4K録画ソフト」という名称の権利は主張しない (VRChat は VRChat Inc. の商標)
- 詳しくは [NOTICE](NOTICE) を参照

## 同梱物のライセンスについてのメモ

- 同梱の ffmpeg (gyan.dev essentials) は GPL v3 で配布されているため、再配布にはソースの入手先の提示などが必要
- 実行ファイルに入る Rust クレートのライセンス全文と著作権表示は、`scripts/publish.ps1` が `licenses\Rust-crates.txt` にまとめる
  (`scripts/collect-crate-licenses.ps1`)。配布用のビルドでは、実行ファイルに入るソースのパスからビルドした PC のユーザー名を消す
- CoreAudio AAC は利用者の PC にある `CoreAudioToolbox.dll` (音楽管理ソフトのデスクトップ版が入れるもの) を
  上の順に探して読むだけで、DLL は同梱しない。ffmpeg には Apple のコードをリンクしない
  (このソフトが PCM を受け取って符号化し、ffmpeg は `-c copy` でまとめるだけ)
