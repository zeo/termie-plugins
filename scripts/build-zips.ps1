# build every plugin in this repo, pack dist/<id>-<version>.zip (the entry binary
# plus its plugin.json), and regenerate index.json — the catalog termie's in-app
# store fetches. run from anywhere:  pwsh scripts/build-zips.ps1
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$dist = Join-Path $root 'dist'
$rawBase = 'https://raw.githubusercontent.com/zeo/termie-plugins/main/dist'

# Compress-Archive uses update mode and flushes every 4 KiB, even for brand-new
# archives. Stream each of the two known files directly into a fresh ZIP.
function New-PluginArchive {
    param([string] $Path, [string[]] $Files)
    $archive = [IO.Compression.ZipFile]::Open($Path, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($file in $Files) {
            $inputFile = [IO.File]::OpenRead($file)
            try {
                $entry = $archive.CreateEntry([IO.Path]::GetFileName($file), [IO.Compression.CompressionLevel]::Optimal)
                $timestamp = [IO.File]::GetLastWriteTime($file)
                if ($timestamp.Year -lt 1980) {
                    Write-Warning "'$file' has LastWriteTime earlier than 1980. Storing 1980-01-01 in the ZIP entry."
                    $timestamp = [DateTime]::new(1980, 1, 1)
                }
                $entry.LastWriteTime = $timestamp
                $outputEntry = $entry.Open()
                try { $inputFile.CopyTo($outputEntry) } finally { $outputEntry.Dispose() }
            } finally { $inputFile.Dispose() }
        }
    } finally { $archive.Dispose() }
}

# Keep the last good release intact until every plugin has built and packed.
$stage = Join-Path ([IO.Path]::GetTempPath()) ([IO.Path]::GetRandomFileName())
New-Item -ItemType Directory -Path $stage | Out-Null
try {
    $entries = @()
    # any directory holding a plugin.json is a plugin
    $plugins = Get-ChildItem $root -Directory |
        Where-Object { Test-Path (Join-Path $_.FullName 'plugin.json') } |
        Sort-Object Name
    foreach ($p in $plugins) {
        $manifest = Join-Path $p.FullName 'plugin.json'
        $m = Get-Content -LiteralPath $manifest -Raw | ConvertFrom-Json
        Write-Host "==> $($m.id) $($m.version)" -ForegroundColor Cyan

        # build (rust plugins ship a Cargo.toml; add other toolchains here as needed)
        if (Test-Path (Join-Path $p.FullName 'Cargo.toml')) {
            Push-Location $p.FullName
            try { & cargo build --release } finally { Pop-Location }
            if ($LASTEXITCODE -ne 0) { throw "$($m.id): cargo build failed" }
        }
        $exe = Join-Path $p.FullName "target\release\$($m.entry.cmd)"
        if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { throw "$($m.id): built binary not found at $exe" }

        # passing the two files directly keeps both at the zip root
        $zip = "$($m.id)-$($m.version).zip"
        New-PluginArchive -Path (Join-Path $stage $zip) -Files $manifest, $exe

        $entries += [ordered]@{
            id          = $m.id
            name        = $m.name
            version     = $m.version
            description = $m.description
            url         = "$rawBase/$zip"
            permissions = @($m.permissions)
        }
    }

    $index = [ordered]@{ plugins = @($entries) }
    $catalog = Join-Path $stage 'index.json'
    ($index | ConvertTo-Json -Depth 6) | Set-Content -LiteralPath $catalog -Encoding utf8

    # Install new zips before updating their catalog, then drop obsolete versions.
    New-Item -ItemType Directory -Force $dist | Out-Null
    $archives = @(Get-ChildItem -LiteralPath $stage -File -Filter '*.zip')
    $archives | Copy-Item -Destination $dist -Force
    Copy-Item -LiteralPath $catalog -Destination $root -Force
    Get-ChildItem -LiteralPath $dist -File -Filter '*.zip' |
        Where-Object { $_.Name -notin $archives.Name } |
        Remove-Item -Force
    Write-Host "==> wrote index.json ($($entries.Count) plugins) + dist/*.zip" -ForegroundColor Green
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force
}
