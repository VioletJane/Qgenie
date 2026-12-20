@echo off
cd /d "%~dp0"
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0tools\build-debug.ps1"
if errorlevel 1 (
  pause
  exit /b 1
)
start "" "%~dp0Qgenie-debug.exe"
