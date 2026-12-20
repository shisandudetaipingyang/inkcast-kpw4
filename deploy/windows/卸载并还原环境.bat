@echo off
setlocal
if not exist "%~dp0InkCast-Windows.exe" goto fallback
start "" /wait "%~dp0InkCast-Windows.exe" --uninstall
exit /b %errorlevel%
:fallback
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0runtime\uninstall.ps1"
exit /b %errorlevel%
