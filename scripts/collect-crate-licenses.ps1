# 4KVRC Recorder.exe にリンクした Rust クレートのライセンス全文を 1 つのファイルにまとめる。
# MIT・BSD などは、配布物に許諾文と著作権表示を入れる必要があるため。
# 同じ文 (Apache License 2.0 の本文など) は 2 回目から「上と同じ」として省く。
param(
    [Parameter(Mandatory)][string]$Output
)

$ErrorActionPreference = 'Stop'
# cargo の出力は UTF-8 (説明文に英語以外の文字を含むクレートがある)
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$projectRoot = Split-Path -Parent $PSScriptRoot
$target = 'x86_64-pc-windows-msvc'

Push-Location $projectRoot
try {
    $metadata = cargo metadata --format-version 1 --locked --filter-platform $target | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed.' }
    $tree = cargo tree --locked -e normal --target $target --prefix none --format '{p}'
    if ($LASTEXITCODE -ne 0) { throw 'cargo tree failed.' }
}
finally {
    Pop-Location
}

$packages = @{}
foreach ($package in $metadata.packages) { $packages["$($package.name) $($package.version)"] = $package }

# 実際にリンクしたクレート (Windows 向け・通常の依存だけ)
$linked = $tree |
    ForEach-Object { ($_ -replace ' \(\*\)', '').Trim() } |
    Where-Object { $_ -and $_ -notmatch '^vrc4k-recorder ' } |
    ForEach-Object { $parts = $_ -split ' '; "$($parts[0]) $($parts[1].TrimStart('v'))" } |
    Sort-Object -Unique

$mitTemplate = @'
MIT License

Copyright (c) {0}

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
'@

$licenseFile = '^(licen[cs]e|copying|copyright|notice|unlicense)'
$seen = @{}
$summary = New-Object System.Collections.Generic.List[string]
$body = New-Object System.Text.StringBuilder

foreach ($key in $linked) {
    $package = $packages[$key]
    if (-not $package) { throw "No metadata for $key" }
    $license = if ($package.license) { $package.license } else { "see $($package.license_file)" }
    $summary.Add("$key`t$license`t$($package.repository)")

    [void]$body.AppendLine('=' * 78)
    [void]$body.AppendLine("$key  ($license)")
    if ($package.repository) { [void]$body.AppendLine($package.repository) }
    [void]$body.AppendLine('=' * 78)

    $directory = Split-Path -Parent $package.manifest_path
    $files = Get-ChildItem -LiteralPath $directory -File | Where-Object { $_.Name -match $licenseFile } | Sort-Object Name
    if (-not $files) {
        if ($license -match '(^|[ /(])Apache-2\.0([ /)]|$)' -and $license -notmatch ' AND ') {
            [void]$body.AppendLine('The crate package has no license file. Used under the Apache License 2.0;')
            [void]$body.AppendLine('see 4KVRC-Recorder-LICENSE.txt for its full text.')
        }
        elseif ($license -eq 'MIT') {
            $holders = if ($package.authors) { $package.authors -join ', ' } else { "the $($package.name) authors" }
            [void]$body.AppendLine('The crate package has no license file. Its MIT license, with the authors from')
            [void]$body.AppendLine('its Cargo.toml as copyright holders:')
            [void]$body.AppendLine()
            [void]$body.AppendLine(($mitTemplate -f $holders))
        }
        else {
            throw "$key has no license file and an unhandled license: $license"
        }
        [void]$body.AppendLine()
        continue
    }
    foreach ($file in $files) {
        $text = (Get-Content -LiteralPath $file.FullName -Raw -Encoding utf8).Trim()
        $normalized = ($text -replace '\s+', ' ')
        [void]$body.AppendLine("--- $($file.Name) ---")
        if ($seen.ContainsKey($normalized)) {
            [void]$body.AppendLine("(Same text as $($seen[$normalized]) above.)")
        }
        else {
            $seen[$normalized] = "$key $($file.Name)"
            [void]$body.AppendLine($text)
        }
        [void]$body.AppendLine()
    }
}

$header = @(
    'Rust crates linked into 4KVRC Recorder.exe, and their license texts.',
    '',
    'name version<TAB>license<TAB>repository',
    ''
) + $summary + @('', '')
($header -join "`r`n") + ($body.ToString() -replace "(?<!`r)`n", "`r`n") |
    Set-Content -LiteralPath $Output -Encoding utf8 -NoNewline
Write-Host "Wrote licenses of $($linked.Count) crates: $Output"
