@echo off
rem Build voice-input with embedded icon (Windows)
setlocal
cd /d "%~dp0"
cargo build --release || exit /b 1
python tools\embed_icon.py "target\release\voice_input.exe" "assets\mic.ico" || exit /b 1
echo.
echo build ok: target\release\voice_input.exe
