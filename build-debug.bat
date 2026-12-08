@echo off
setlocal
cd /d "%~dp0app"
cargo build %*
if errorlevel 1 exit /b %errorlevel%
echo.
echo Debug build complete: %~dp0app\target\debug\thundercraft.exe
endlocal
