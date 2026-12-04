@echo off
setlocal
chcp 65001 >nul
set "PS_SCRIPT=%~dp0check-env.ps1"
if not exist "%PS_SCRIPT%" (
    echo [ERROR] check-env.ps1 not found next to check-env.bat
    pause
    exit /b 1
)
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%PS_SCRIPT%" %*
set "EXIT_CODE=%ERRORLEVEL%"
if "%~1"=="" pause
exit /b %EXIT_CODE%
