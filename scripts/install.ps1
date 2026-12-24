# Install a verified, versioned MIR SDK without Git or a native compiler.
[CmdletBinding()]
param(
    [string]$Version = 'v0.8.8',
    [string]$Prefix = (Join-Path $env:LOCALAPPDATA 'MIR'),
    [string]$AssetsDir = '',
    [switch]$NoToolchain
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
if ($Version -notmatch '^v[0-9]+\.[0-9]+\.[0-9]+$') { throw 'Invalid release version' }
if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64' -or $env:PROCESSOR_ARCHITEW6432) {
    throw 'Run this installer using 64-bit PowerShell on Windows x64.'
}
if ($AssetsDir) { $AssetsDir = (Resolve-Path -LiteralPath $AssetsDir).Path }
$Prefix = (New-Item -ItemType Directory -Force -Path $Prefix).FullName
$target = Join-Path $Prefix $Version
$lock = Join-Path $Prefix ".install-$Version.lock"
New-Item -ItemType Directory -Path $lock | Out-Null
$stage = $null
$oldCargo = $env:CARGO_HOME
$oldRustup = $env:RUSTUP_HOME
$base = "https://github.com/G1rmmr/mir-core/releases/download/$Version"
function Fetch([string]$Name, [string]$Destination) {
    if ($AssetsDir) { Copy-Item -LiteralPath (Join-Path $AssetsDir $Name) -Destination $Destination }
    else {
        & curl.exe --proto '=https' --tlsv1.2 --fail --silent --show-error --location --retry 2 "$base/$Name" -o $Destination
        if ($LASTEXITCODE -ne 0) { throw "Download failed: $Name" }
    }
}
function Expected([string]$Name) {
    $pattern = '^([a-fA-F0-9]{64})\s+' + [regex]::Escape($Name) + '$'
    $lines = @(Get-Content -LiteralPath (Join-Path $stage 'SHA256SUMS') | Where-Object { $_ -match $pattern })
    if ($lines.Count -ne 1) { throw "Missing or invalid checksum: $Name" }
    return ($lines[0] -split '\s+')[0].ToLowerInvariant()
}
function Verify([string]$Name, [string]$Path) {
    $want = Expected $Name
    $got = (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant()
    if ($got -ne $want) { throw "Checksum mismatch: $Name" }
}
function HasChecksum([string]$Name) {
    try { $null = Expected $Name; return $true } catch { return $false }
}
function Publish-Install([string]$Source, [string]$Destination) {
    # Windows can briefly keep a verified executable open. Retry only the
    # same-volume rename, never copy into or replace an existing installation.
    $delay = 100
    for ($attempt = 0; ; $attempt++) {
        try {
            [IO.Directory]::Move($Source, $Destination)
            return
        } catch {
            $code = $_.Exception.GetBaseException().HResult -band 0xffff
            # ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
            if ($code -notin 5, 32, 33 -or $attempt -ge 7 -or
                !(Test-Path -LiteralPath $Source -PathType Container) -or
                (Test-Path -LiteralPath $Destination)) { throw }
            Write-Verbose "SDK directory rename blocked (Windows error $code). Retrying in $delay ms."
            Start-Sleep -Milliseconds $delay
            $delay = [Math]::Min(2000, $delay * 2)
        }
    }
}
function Check-Install([string]$Dir) {
    foreach ($name in $files.Keys) { Verify $name (Join-Path $Dir $files[$name]) }
    $actual = & (Join-Path $Dir 'bin\mir.exe') --version
    if ($LASTEXITCODE -ne 0 -or $actual -ne "mir $($Version.Substring(1))") { throw 'CLI version mismatch' }
    & (Join-Path $Dir 'bin\mir-player.exe') --help | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Native player cannot start; check the Windows runtime libraries.' }
    if (!$NoToolchain) {
        $compiler = Join-Path $Dir 'rustup\toolchains\1.100.1-x86_64-pc-windows-gnu\bin\rustc.exe'
        if (!(Test-Path -LiteralPath $compiler -PathType Leaf)) { throw 'Existing installation has no bundled compiler; choose a new prefix for a full install.' }
        $actual = & $compiler --version
        if ($LASTEXITCODE -ne 0 -or $actual -notmatch '^rustc 1\.100\.1 ') { throw 'Bundled compiler mismatch' }
        $libdir = & $compiler --print target-libdir --target wasm32-unknown-unknown
        if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath $libdir -PathType Container)) { throw 'Bundled WASM standard library is missing' }
    }
}
try {
    $stage = Join-Path $Prefix ('.install-' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $stage | Out-Null
    Fetch 'SHA256SUMS' (Join-Path $stage 'SHA256SUMS')
    $files = [ordered]@{
        'mir-windows-x64.exe' = 'bin\mir.exe'
        'mir-player-windows-x64.exe' = 'bin\mir-player.exe'
        'LICENSE-MIT' = 'LICENSE-MIT'
        'LICENSE-APACHE' = 'LICENSE-APACHE'
        'THIRD-PARTY-NOTICES.txt' = 'THIRD-PARTY-NOTICES.txt'
    }
    $hasJs = HasChecksum 'mir_web_runtime.js'
    $hasWasm = HasChecksum 'mir_web_runtime_bg.wasm'
    if ($hasJs -ne $hasWasm) { throw 'Incomplete web player manifest' }
    if ($hasJs) {
        $files['mir_web_runtime.js'] = 'web\mir_web_runtime.js'
        $files['mir_web_runtime_bg.wasm'] = 'web\mir_web_runtime_bg.wasm'
    }
    if (Test-Path -LiteralPath $target) {
        $existing = Get-Item -LiteralPath $target -Force
        if (!$existing.PSIsContainer -or ($existing.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw 'Installation destination is not a regular directory' }
        Check-Install $target
        Write-Output "Already installed: $target"
    } else {
        New-Item -ItemType Directory -Path (Join-Path $stage 'bin'), (Join-Path $stage 'web') | Out-Null
        foreach ($name in $files.Keys) {
            $destination = Join-Path $stage $files[$name]
            Fetch $name $destination
            Verify $name $destination
        }
        if (!$NoToolchain) {
            # The GNU host compiler targets WASM without requiring MSVC/Windows SDK.
            $url = 'https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-gnu/rustup-init.exe'
            $installer = Join-Path $stage 'rustup-init.exe'
            $checksum = "$installer.sha256"
            foreach ($pair in @(@($url,$installer),@("$url.sha256",$checksum))) {
                & curl.exe --proto '=https' --tlsv1.2 --fail --silent --show-error --location $pair[0] -o $pair[1]
                if ($LASTEXITCODE -ne 0) { throw 'Rustup download failed' }
            }
            $want = ((Get-Content -LiteralPath $checksum -Raw).Trim() -split '\s+')[0]
            if ($want -notmatch '^[a-fA-F0-9]{64}$' -or (Get-FileHash -LiteralPath $installer -Algorithm SHA256).Hash -ne $want) { throw 'Rustup checksum mismatch' }
            $env:CARGO_HOME = Join-Path $stage 'cargo'
            $env:RUSTUP_HOME = Join-Path $stage 'rustup'
            & $installer -y --no-modify-path --profile minimal --default-host x86_64-pc-windows-gnu --default-toolchain 1.100.1
            if ($LASTEXITCODE -ne 0) { throw 'Rustup installation failed' }
            $rustup = Join-Path $env:CARGO_HOME 'bin\rustup.exe'
            & $rustup set auto-self-update disable
            if ($LASTEXITCODE -ne 0) { throw 'Rustup configuration failed' }
            & $rustup target add wasm32-unknown-unknown --toolchain 1.100.1
            if ($LASTEXITCODE -ne 0) { throw 'WASM target installation failed' }
            Remove-Item -LiteralPath $installer,$checksum
        }
        Check-Install $stage
        Publish-Install $stage $target
        $stage = $null
        Write-Output "Installed: $target"
    }
    Write-Output ('Run: & "' + (Join-Path $target 'bin\mir.exe') + '" --version')
    Write-Output ('$env:Path = "' + (Join-Path $target 'bin') + ';" + $env:Path')
} finally {
    $env:CARGO_HOME = $oldCargo
    $env:RUSTUP_HOME = $oldRustup
    if ($stage -and (Test-Path -LiteralPath $stage)) { Remove-Item -LiteralPath $stage -Recurse -Force }
    Remove-Item -LiteralPath $lock
}
