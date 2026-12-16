param(
    [string]$FfmpegPath
)

$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
$toolsRoot = Join-Path $projectRoot 'tools'
$downloadRoot = Join-Path ([System.IO.Path]::GetTempPath()) ('4kvrc-spout-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $toolsRoot | Out-Null
New-Item -ItemType Directory -Force -Path $downloadRoot | Out-Null

try {
    $release = Invoke-RestMethod -Uri 'https://api.github.com/repos/leadedge/Spout2/releases/tags/2.007.017'
    $asset = $release.assets | Where-Object { $_.name -like 'Spout-SDK-binaries_2-007-017*.zip' } | Select-Object -First 1
    if (-not $asset) { throw 'Spout 2.007.017 SDK binaries were not found.' }
    $zipPath = Join-Path $downloadRoot $asset.name
    Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $zipPath
    Expand-Archive -LiteralPath $zipPath -DestinationPath $downloadRoot
    $dll = Get-ChildItem -LiteralPath $downloadRoot -Filter 'SpoutLibrary.dll' -Recurse |
        Where-Object { $_.FullName -match '(x64|Win64|Release)' -and $_.FullName -notmatch 'Debug' } |
        Select-Object -First 1
    if (-not $dll) {
        $dll = Get-ChildItem -LiteralPath $downloadRoot -Filter 'SpoutLibrary.dll' -Recurse | Select-Object -First 1
    }
    if (-not $dll) { throw 'SpoutLibrary.dll was not found in the extracted SDK.' }
    Copy-Item -LiteralPath $dll.FullName -Destination (Join-Path $toolsRoot 'SpoutLibrary.dll') -Force
    Invoke-WebRequest -Uri 'https://raw.githubusercontent.com/leadedge/Spout2/master/LICENSE' `
        -OutFile (Join-Path $toolsRoot 'Spout-LICENSE.txt')

    if ($FfmpegPath) {
        if (-not (Test-Path -LiteralPath $FfmpegPath -PathType Leaf)) { throw "FFmpeg was not found: $FfmpegPath" }
        Copy-Item -LiteralPath $FfmpegPath -Destination (Join-Path $toolsRoot 'ffmpeg.exe') -Force
    }
}
finally {
    if (Test-Path -LiteralPath $downloadRoot) { Remove-Item -LiteralPath $downloadRoot -Recurse -Force }
}

Write-Host 'Spout SDK is ready.'
if (-not (Test-Path -LiteralPath (Join-Path $toolsRoot 'ffmpeg.exe'))) {
    Write-Warning 'ffmpeg.exe is not installed. Pass its path with -FfmpegPath.'
}
