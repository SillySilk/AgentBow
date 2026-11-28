@echo off
REM Bow launcher: builds the picking page + backend, then opens the page.
REM (George starts Bow by itself when it needs the image tools; this is for
REM reviewing image sets by hand.) Bow uses the shared engine from Engine Manager.
REM Stop any running instance first so the binary can be relinked (no "Access denied").
taskkill /F /T /IM bow-desktop.exe >nul 2>&1
REM ~1s pause that works under a non-interactive shell (timeout needs a real console).
ping -n 2 127.0.0.1 >nul
pushd "%~dp0desktop\webapp"
call npm run build || goto :err
popd
pushd "%~dp0desktop\src-tauri"
cargo build || goto :err
REM Copy built web assets next to the exe so release runs find them.
if not exist "target\debug\web" mkdir "target\debug\web"
xcopy /E /I /Y "..\webapp\dist\*" "target\debug\web\" >nul || goto :err
start "" "target\debug\bow-desktop.exe"
popd
exit /b 0
:err
echo Build failed.
pause
popd
exit /b 1
