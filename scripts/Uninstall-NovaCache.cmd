@echo off
setlocal
cd /d "%~dp0"

net session >nul 2>&1
if %errorlevel% neq 0 (
    echo Requesting administrator privileges to uninstall Nova Cache driver and restore boot mode...
    powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
    exit /b %errorlevel%
)

set "SVC=%~dp0nova-cache-service.exe"
if not exist "%SVC%" set "SVC=%~dp0..\target\release\nova-cache-service.exe"
if not exist "%SVC%" (
    echo ERROR: nova-cache-service.exe not found.
    pause
    exit /b 1
)

echo Stopping Nova Cache GUI/service and removing driver...
taskkill /F /IM nova-cache-gui.exe >nul 2>&1
taskkill /F /IM nova-cache-service.exe >nul 2>&1
timeout /t 1 /nobreak >nul

"%SVC%" --uninstall
set "RC=%errorlevel%"
if %RC% neq 0 (
    echo Uninstall returned error code %RC%.
    pause
    exit /b %RC%
)

echo.
echo Nova Cache driver removed. If Test Mode was managed by Nova Cache, it has been turned off
echo and will deactivate on the next reboot.
pause
