# Exercise the real publisher with two prebuilt fixtures. No Cargo or Pester required.
$ErrorActionPreference = 'Stop'
$root = Join-Path ([IO.Path]::GetTempPath()) ([IO.Path]::GetRandomFileName())
try {
    $scripts = New-Item -ItemType Directory -Path "$root/scripts" -Force
    Copy-Item "$PSScriptRoot/../scripts/build-zips.ps1" $scripts.FullName
    $dist = New-Item -ItemType Directory -Path "$root/dist"
    Set-Content "$root/index.json" 'previous catalog' -NoNewline
    Set-Content "$dist/first-1.0.zip" 'previous zip' -NoNewline
    Set-Content "$dist/stale.zip" 'stale version'
    Set-Content "$dist/notes.txt" 'not a plugin'

    foreach ($id in 'first', 'second') {
        New-Item -ItemType Directory -Path "$root/$id/target/release" -Force | Out-Null
        @{ id = $id; version = '1.0'; entry = @{ cmd = "$id.exe" } } |
            ConvertTo-Json | Set-Content "$root/$id/plugin.json"
    }
    Set-Content "$root/first/target/release/first.exe" 'first build'

    # The first plugin packs successfully, but the second build is incomplete.
    try {
        & "$scripts/build-zips.ps1"
        throw 'expected a missing binary error'
    } catch {
        if ($_.Exception.Message -notlike 'second: built binary not found*') { throw }
    }
    if ((Get-Content "$root/index.json" -Raw) -ne 'previous catalog' -or
        (Get-Content "$dist/first-1.0.zip" -Raw) -ne 'previous zip' -or
        !(Test-Path "$dist/stale.zip")) { throw 'failed build modified published files' }

    # Exercise a binary larger than the copy buffer and verify that the
    # publisher preserves both its bytes and the original ZIP timestamps.
    $payload = [byte[]]::new(1MB + 73)
    [Random]::new(184).NextBytes($payload)
    $builtBinary = "$root/second/target/release/second.exe"
    [IO.File]::WriteAllBytes($builtBinary, $payload)
    $timestamp = [DateTime]::new(2024, 2, 12, 10, 8, 2)
    [IO.File]::SetLastWriteTime($builtBinary, $timestamp)
    & "$scripts/build-zips.ps1"
    $index = Get-Content "$root/index.json" -Raw | ConvertFrom-Json
    if (($index.plugins.id -join ',') -ne 'first,second') { throw 'incomplete catalog' }
    if ((Test-Path "$dist/stale.zip") -or !(Test-Path "$dist/notes.txt")) {
        throw 'only obsolete archives should be removed'
    }
    foreach ($plugin in $index.plugins) {
        $id = $plugin.id
        $zip = [IO.Compression.ZipFile]::OpenRead("$dist/$id-1.0.zip")
        try {
            if (($zip.Entries.FullName -join ',') -cne "plugin.json,$id.exe") {
                throw "$id archive must contain only the manifest and executable at root"
            }
            foreach ($entry in $zip.Entries) {
                $executable = $entry.Name -ceq "$id.exe"
                $source = if ($executable) { "$root/$id/target/release/$id.exe" } else { "$root/$id/plugin.json" }
                $stream = $entry.Open()
                try {
                    $actual = (Get-FileHash -InputStream $stream).Hash
                } finally { $stream.Dispose() }
                if ($actual -ne (Get-FileHash -LiteralPath $source).Hash) {
                    throw "$id/$($entry.Name) does not match the source file"
                }
                if ($id -eq 'second' -and $executable -and $entry.LastWriteTime.DateTime -ne $timestamp) {
                    throw 'archive did not preserve the executable timestamp'
                }
            }
        } finally { $zip.Dispose() }
    }
    Write-Host 'build-zips tests passed'
} finally {
    if (Test-Path $root) { Remove-Item -LiteralPath $root -Recurse -Force }
}
