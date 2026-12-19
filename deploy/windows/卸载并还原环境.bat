@echo off
chcp 65001 >nul
cd /d "%~dp0"
set "INKCAST_UNINSTALL=%~dp0runtime\uninstall.ps1"
powershell -NoProfile -Command "Start-Process powershell -Verb RunAs -ArgumentList @('-NoProfile','-ExecutionPolicy','Bypass','-File',$env:INKCAST_UNINSTALL)"
