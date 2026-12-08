@echo off
setlocal
cd /d "%~dp0app"
cargo build --release %*
if errorlevel 1 exit /b %errorlevel%
echo.
echo Release build complete: %~dp0app\target\release\thundercraft.exe
endlocal
