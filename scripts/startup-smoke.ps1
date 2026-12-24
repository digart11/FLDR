param(
    [string]$Exe = 'target/release-perf/FLDR.exe',
    [string]$Output = 'artifacts/startup-smoke.json',
    [switch]$KeepRunning
)

$ErrorActionPreference = 'Stop'
$executable = (Resolve-Path -LiteralPath $Exe).Path
$started = [System.Diagnostics.Stopwatch]::StartNew()
# FLDR is the interactive application under test; launch it as the user does.
$fldrProcess = Start-Process -FilePath $executable -WindowStyle Normal -PassThru
$startupPassed = $false
try {
    do {
        Start-Sleep -Milliseconds 100
        $fldrProcess.Refresh()
        if ($fldrProcess.HasExited) {
            throw "FLDR exited during startup with code $($fldrProcess.ExitCode)"
        }
        $windowHandle = $fldrProcess.MainWindowHandle
    } while ($windowHandle -eq 0 -and $started.Elapsed.TotalSeconds -lt 20)
    if ($windowHandle -eq 0) {
        throw 'FLDR is running without a visible main window after 20 seconds'
    }
    $visibleAfterMs = $started.ElapsedMilliseconds
    # Cover the bounded startup callbacks and asynchronous directory loading.
    Start-Sleep -Seconds 3
    $fldrProcess.Refresh()
    if ($fldrProcess.HasExited -or $fldrProcess.MainWindowHandle -eq 0 -or !$fldrProcess.Responding) {
        throw 'FLDR lost its main window or stopped responding after startup'
    }
    $report = [ordered]@{
        executable = $executable
        pid = $fldrProcess.Id
        visible_after_ms = $visibleAfterMs
        main_window_handle = $fldrProcess.MainWindowHandle.ToInt64()
        title = $fldrProcess.MainWindowTitle
        responding = $fldrProcess.Responding
        checked_at = (Get-Date).ToString('o')
    } | ConvertTo-Json
    $report | Set-Content -LiteralPath $Output -Encoding utf8
    $startupPassed = $true
    $report
} finally {
    if ((!$KeepRunning -or !$startupPassed) -and !$fldrProcess.HasExited) {
        Stop-Process -Id $fldrProcess.Id
    }
}
