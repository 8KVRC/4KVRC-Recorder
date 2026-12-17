param(
    [ValidateSet('win-x64')]
    [string]$Runtime = 'win-x64'
)

$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
$ffmpeg = Join-Path $projectRoot 'tools\ffmpeg.exe'
$spout = Join-Path $projectRoot 'tools\SpoutLibrary.dll'
if (-not (Test-Path -LiteralPath $ffmpeg)) { throw 'Place ffmpeg.exe in the tools directory first.' }
if (-not (Test-Path -LiteralPath $spout)) { throw 'Run scripts\prepare-dependencies.ps1 first.' }

Push-Location $projectRoot
try {
    # 実行ファイルに入るソースのパス (パニックの文など) から、ビルドした PC のユーザー名などを消す。
    # 環境変数で渡すと .cargo/config.toml の rustflags が使われなくなるので、CRT の静的リンクもここで指定する。
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
    $env:CARGO_ENCODED_RUSTFLAGS = @(
        '-C', 'target-feature=+crt-static',
        "--remap-path-prefix=$cargoHome=/cargo",
        "--remap-path-prefix=$projectRoot=/4kvrc-recorder"
    ) -join [char]0x1f
    try {
        cargo build --release --locked
        if ($LASTEXITCODE -ne 0) { throw 'cargo build failed.' }
    }
    finally {
        Remove-Item Env:CARGO_ENCODED_RUSTFLAGS
    }

    $output = Join-Path $projectRoot "artifacts\publish\$Runtime"
    if (Test-Path -LiteralPath $output) { Remove-Item -LiteralPath $output -Recurse -Force }
    New-Item -ItemType Directory -Force -Path (Join-Path $output 'tools') | Out-Null
    New-Item -ItemType Directory -Force -Path (Join-Path $output 'licenses') | Out-Null

    # v1 と同じ実行ファイル名にして、GPU 優先設定 (パスで登録される) と使い勝手を引き継ぐ。
    Copy-Item -LiteralPath (Join-Path $projectRoot 'target\release\4kvrc-recorder.exe') `
        -Destination (Join-Path $output '4KVRC Recorder.exe')
    Copy-Item -LiteralPath $ffmpeg -Destination (Join-Path $output 'tools')
    Copy-Item -LiteralPath $spout -Destination (Join-Path $output 'tools')
    Get-ChildItem -LiteralPath (Join-Path $projectRoot 'tools') -Filter '*-LICENSE.txt' |
        Copy-Item -Destination (Join-Path $output 'licenses')
    # このソフト自体のライセンス (Apache License 2.0) と、ロゴの扱いなどを書いた NOTICE
    Copy-Item -LiteralPath (Join-Path $projectRoot 'LICENSE') -Destination (Join-Path $output 'licenses\4KVRC-Recorder-LICENSE.txt')
    Copy-Item -LiteralPath (Join-Path $projectRoot 'NOTICE') -Destination (Join-Path $output 'licenses\4KVRC-Recorder-NOTICE.txt')

    # 実際にリンクした Rust クレート (Windows 向け・通常の依存だけ) の一覧とライセンス全文
    & (Join-Path $PSScriptRoot 'collect-crate-licenses.ps1') -Output (Join-Path $output 'licenses\Rust-crates.txt')

    Write-Host "Published files: $output"
}
finally {
    Pop-Location
}
