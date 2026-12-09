# Uninstalls FLDR Search Service with Administrator privileges
$ErrorActionPreference = "Stop"

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$serviceExe = Join-Path $scriptDir "..\target\release\fldr-search-service.exe"

if (-not (Test-Path $serviceExe)) {
    $serviceExe = Join-Path $scriptDir "..\target\debug\fldr-search-service.exe"
}

$fullPath = (Get-Item $serviceExe).FullName
$escapedPath = $fullPath.Replace("'", "''")
Write-Host "Uninstalling FLDR Search Service..." -ForegroundColor Cyan
Start-Process powershell -Verb RunAs -Wait -ArgumentList "-NoProfile -ExecutionPolicy Bypass -Command `"& '$escapedPath' --uninstall; Start-Sleep -Seconds 2`""

Write-Host "Done." -ForegroundColor Green
sc.exe query AtlasSearchService
