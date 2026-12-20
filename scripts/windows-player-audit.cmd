@echo off
setlocal EnableExtensions DisableDelayedExpansion
set "smoke="
if /i "%~1"=="--smoke" set "smoke=1"
pushd "%~dp0" || exit /b 1
set "player=.\mir-player.exe"
if defined smoke goto smoke

set "logdir=logs\audit-%RANDOM%-%RANDOM%"
mkdir "%logdir%" || goto log_error
rem Preserve the identity of the exact binary and inputs alongside both raw audits.
rem The strict exit code alone cannot authenticate a physical-machine result.
powershell.exe -NoLogo -NoProfile -NonInteractive -Command "$ErrorActionPreference = 'Stop'; 'Windows: ' + [System.Environment]::OSVersion.VersionString; 'Machine architecture: ' + $env:PROCESSOR_ARCHITECTURE; 'UTC: ' + [DateTime]::UtcNow.ToString('o'); Get-FileHash -Algorithm SHA256 -LiteralPath @($env:player, 'fixtures\persist-game.json', 'fixtures\persist-replay.json', 'fixtures\nightwatch-game.json', 'fixtures\nightwatch-replay.json') | ForEach-Object { $_.Hash + '  ' + $_.Path }" > "%logdir%\manifest.txt" 2>&1
if errorlevel 1 (
    type "%logdir%\manifest.txt"
    echo FAIL - Could not identify the exact audit binary and inputs.
    popd
    exit /b 1
)
set "failed=0"
call :audit persist 720
if errorlevel 1 set "failed=1"
call :audit nightwatch 282
if errorlevel 1 set "failed=1"

echo.
echo Logs saved to "%CD%\%logdir%".
if "%failed%"=="0" (echo All audits passed.) else (echo One or more audits failed. See the logs.)
pause
popd
exit /b %failed%

:audit
echo Running %~1 DX12 audit for %~2 ticks...
set "log=%logdir%\%~1.log"
"%player%" "fixtures\%~1-game.json" --graphics-api dx12 --verify-no-allocations --profile-inputs "fixtures\%~1-replay.json" --replay-ticks %~2 > "%log%" 2>&1
set "player_status=%errorlevel%"
set "failed_check=0"
if not "%player_status%"=="0" (
    >> "%log%" echo FAIL - Player exited with status %player_status%.
    set "failed_check=1"
)
call :log_matches "^Replayed %~2 simulation ticks$" || (
    >> "%log%" echo FAIL - The replay did not finish all %~2 ticks.
    set "failed_check=1"
)
findstr /i /c:"Microsoft Basic Render Driver" "%log%" > nul && (
    >> "%log%" echo FAIL - DX12 used the Microsoft software renderer.
    set "failed_check=1"
)
if /i "%~1"=="nightwatch" (
    call :log_matches "^MIR allocation audit audio_cues=[1-9][0-9]*$" || (
        >> "%log%" echo FAIL - No Nightwatch Harbour audio cues were submitted.
        set "failed_check=1"
    )
    call :log_matches "^MIR allocation audit mixed_pcm_frames=[1-9][0-9]*$" || (
        >> "%log%" echo FAIL - No PCM frames were mixed. Check the Windows playback device.
        set "failed_check=1"
    )
)
if "%failed_check%"=="0" >> "%log%" echo PASS - %~1 DX12 audit completed.
type "%log%"
exit /b %failed_check%

:log_matches
rem The redirected player output uses LF, which findstr /x can miss.
powershell.exe -NoLogo -NoProfile -NonInteractive -Command "$ErrorActionPreference = 'Stop'; if (-not (Select-String -LiteralPath $env:log -Pattern '%~1' -CaseSensitive -Quiet)) { exit 1 }"
exit /b %errorlevel%

:smoke
for %%G in (persist nightwatch) do (
    if not exist "fixtures\%%G-replay.json" (
        echo Missing replay data for %%G.
        popd
        exit /b 1
    )
    "%player%" "fixtures\%%G-game.json" --smoke
    if errorlevel 1 (
        popd
        exit /b 1
    )
)
popd
exit /b 0

:log_error
echo Could not create the log folder. Extract the ZIP to a writable location first.
pause
popd
exit /b 1
