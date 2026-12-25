# elevated_run.ps1 — runs a command elevated and captures output
$root = Split-Path -Parent $PSScriptRoot
$exe = Join-Path $root "target\release\nova-cache-service.exe"
if (-not (Test-Path $exe)) {
    $exe = Join-Path $root "target\debug\nova-cache-service.exe"
}
$logDir = Join-Path $root "temp"
if (-not (Test-Path $logDir)) { New-Item -ItemType Directory -Path $logDir -Force | Out-Null }
$log = Join-Path $logDir "service_console.log"
Start-Process -FilePath "cmd.exe" -ArgumentList "/c", "`"$exe`" --console > `"$log`" 2>&1" -WorkingDirectory $root -Verb RunAs -Wait
