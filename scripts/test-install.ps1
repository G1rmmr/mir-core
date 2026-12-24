param([switch]$Full, [string]$Bin = 'target/debug')
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Set-Location (Join-Path $PSScriptRoot '..')
$root = (Get-Location).Path
$version = 'v' + ((& (Join-Path $Bin 'mir.exe') --version) -split ' ')[1]
if ($LASTEXITCODE -ne 0) { throw 'Cannot read CLI version' }
$work = Join-Path ([IO.Path]::GetTempPath()) ('mir-installer-test-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory $work | Out-Null
function Invoke-Checked([string]$Exe, [string[]]$Arguments) {
    & $Exe @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Exe failed: $LASTEXITCODE" }
}
try {
    $assets = (New-Item -ItemType Directory (Join-Path $work 'assets')).FullName
    Copy-Item (Join-Path $Bin 'mir.exe') (Join-Path $assets 'mir-windows-x64.exe')
    Copy-Item (Join-Path $Bin 'mir-player.exe') (Join-Path $assets 'mir-player-windows-x64.exe')
    Copy-Item LICENSE-MIT,LICENSE-APACHE,crates/mir-project/src/export/THIRD-PARTY-NOTICES.txt $assets
    Get-ChildItem -LiteralPath $assets -File | ForEach-Object {
        (Get-FileHash -Algorithm SHA256 -LiteralPath $_.FullName).Hash.ToLowerInvariant() + '  ' + $_.Name
    } | Set-Content -Encoding Ascii (Join-Path $assets 'SHA256SUMS')
    $prefix = Join-Path $work 'prefix'
    $options = @{Version=$version; Prefix=$prefix; AssetsDir=$assets; NoToolchain=(!$Full)}
    & {
        # Load the same publish function used by the first real installation.
        . ./scripts/install.ps1 @options
        $source = (New-Item -ItemType Directory (Join-Path $work 'locked-stage')).FullName
        $destination = Join-Path $work 'published'
        $file = Join-Path $source 'probe'
        $handle = [IO.File]::Open($file, 'Create', 'Write', 'None')
        try {
            # Release the exclusive handle at the first backoff, without racing a timer.
            function Start-Sleep([int]$Milliseconds) { $handle.Dispose() }
            Publish-Install $source $destination
            if (!(Test-Path -LiteralPath (Join-Path $destination 'probe'))) { throw 'Locked stage was not published' }
        } finally {
            $handle.Dispose()
        }
        New-Item -ItemType Directory -Path $source | Out-Null
        $rejectedMove = $false
        try { Publish-Install $source $destination } catch { $rejectedMove = $true }
        if (!$rejectedMove -or !(Test-Path -LiteralPath $source) -or
            !(Test-Path -LiteralPath (Join-Path $destination 'probe'))) { throw 'Existing installation was modified' }
    }
    & ./scripts/install.ps1 @options
    $mir = Join-Path $prefix "$version\bin\mir.exe"
    $game = Join-Path $work 'game'
    $package = Join-Path $work 'game.json'
    Invoke-Checked $mir @('new',$game,'--template','empty')
    Invoke-Checked $mir @('build',$game,'-o',$package)
    Invoke-Checked $mir @('run',$package,'--headless','--ticks','120')
    Invoke-Checked $mir @('export',$game,'--target','windows','-o',(Join-Path $work 'export'))
    if ($Full) {
        Remove-Item env:MIR_SCRIPT_RUSTC -ErrorAction SilentlyContinue
        $scripted = Join-Path $work 'scripts'
        Copy-Item examples/twin-orbit $scripted -Recurse
        $package = Join-Path $work 'scripted.json'
        Invoke-Checked $mir @('build',$scripted,'-o',$package)
        Invoke-Checked $mir @('run',$package,'--headless','--ticks','120')
    }
    Add-Content -LiteralPath (Join-Path $assets 'mir-windows-x64.exe') -Value corruption
    $rejected = Join-Path $work 'rejected'
    $failed = $false
    try { & ./scripts/install.ps1 -Version $version -Prefix $rejected -AssetsDir $assets -NoToolchain } catch { $failed = $true }
    if (!$failed -or (Test-Path (Join-Path $rejected $version))) { throw 'Corrupt asset was accepted' }
    Write-Output 'Installer smoke passed'
} finally {
    Set-Location $root
    Remove-Item -LiteralPath $work -Recurse -Force
}
