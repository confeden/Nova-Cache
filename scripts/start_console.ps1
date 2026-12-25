$root = Split-Path -Parent $PSScriptRoot
$exe = Join-Path $root "target\release\nova-cache-service.exe"
if (-not (Test-Path $exe)) {
    $exe = Join-Path $root "target\debug\nova-cache-service.exe"
}
if (-not (Test-Path $exe)) {
    Write-Host "Service exe not found: $exe"
    exit 1
}
Start-Process -FilePath $exe -ArgumentList "--console" -WorkingDirectory $root -Verb RunAs -Wait
