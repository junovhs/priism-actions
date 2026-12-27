@echo off
if not exist src-tauri\src\main.rs exit /b 1
powershell.exe -NoProfile -NonInteractive -Command "if ((Get-Content -Raw package.json | ConvertFrom-Json).name -ne 'priism-actions') {exit 1}"
if errorlevel 1 exit /b 1
echo Windows checked the package and runner source.
