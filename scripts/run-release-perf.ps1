[CmdletBinding()]
param(
    # Use the definitive release profile (Thin LTO + one codegen unit).
    # Omit for the faster iterative release-perf profile.
    [switch]$Exact,
    [switch]$Lean,
    [switch]$BuildOnly,
    [double]$ThresholdMs = 4.0,
    [switch]$NoEvents,
    [switch]$NoGpuiFrames,
    [switch]$NoFileLog,
    [switch]$SkipSidebar,
    [switch]$SkipOverlays,
    [switch]$SkipInspector,
    [string]$LogPath,
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$CargoArgs
)

$ErrorActionPreference = "Stop"
if (Test-Path variable:PSNativeCommandUseErrorActionPreference) {
    $PSNativeCommandUseErrorActionPreference = $false
}

$root = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
Set-Location $root

# Keep this diagnostic path on the supported stable LLVM toolchain. Cargo still
# parallelizes crate builds normally; release-perf's 16 codegen units let LLVM
# work on the large fldr-ui crate in parallel without nightly Rust flags.
Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue

$env:FLDR_PERF = "1"
$env:FLDR_PERF_EVENTS = if ($NoEvents) { "0" } else { "1" }
$env:FLDR_PERF_MS = $ThresholdMs.ToString(
    [System.Globalization.CultureInfo]::InvariantCulture
)
if ($NoGpuiFrames) {
    Remove-Item Env:GPUI_FRAME_LOG -ErrorAction SilentlyContinue
} else {
    # GPUI's fork emits one [gpui-frame] line per Window::draw, including
    # render/layout/prepaint/paint CPU timings. GPU submission/presentation is
    # separate; these numbers capture CPU work outside FLDR spans.
    $env:GPUI_FRAME_LOG = "0"
}
if (-not $env:RUST_LOG) {
    $env:RUST_LOG = "info"
}
if ($SkipSidebar) {
    $env:FLDR_PERF_SKIP_SIDEBAR = "1"
} else {
    $env:FLDR_PERF_SKIP_SIDEBAR = "0"
}
if ($SkipOverlays) {
    $env:FLDR_PERF_SKIP_OVERLAYS = "1"
} else {
    $env:FLDR_PERF_SKIP_OVERLAYS = "0"
}
if ($SkipInspector) {
    $env:FLDR_PERF_SKIP_INSPECTOR = "1"
} else {
    $env:FLDR_PERF_SKIP_INSPECTOR = "0"
}

$profile = if ($Exact) { "release" } else { "release-perf" }
$searchExe = Join-Path $root "target\$profile\fldr-search-service.exe"

function Close-WorkspaceFLDR {
    $fldrExe = [System.IO.Path]::GetFullPath((Join-Path $root "target\$profile\FLDR.exe"))
    foreach ($process in Get-Process -Name FLDR -ErrorAction SilentlyContinue) {
        if (-not $process.Path -or -not $process.Path.Equals($fldrExe, [System.StringComparison]::OrdinalIgnoreCase)) {
            continue
        }
        $process.Refresh()
        if ($process.MainWindowHandle -eq [IntPtr]::Zero) {
            Write-Host "Stopping background FLDR before rebuild: $fldrExe (PID $($process.Id))"
            Stop-Process -Id $process.Id -Force -ErrorAction Stop
            if (-not $process.WaitForExit(5000)) {
                throw "Background FLDR at $fldrExe is still exiting; retry the build."
            }
            continue
        }
        Write-Host "Closing FLDR before rebuild: $fldrExe (PID $($process.Id))"
        # Let the normal close handler save the workspace. Never force-close
        # an interactive instance or touch an app from another checkout.
        if (-not $process.CloseMainWindow() -or -not $process.WaitForExit(5000)) {
            throw "Close FLDR at $fldrExe before rebuilding; its executable is still in use."
        }
    }
}

function Stop-WorkspaceSearchConsole {
    param([string]$OnlyExecutable)

    $targetRoot = [System.IO.Path]::GetFullPath((Join-Path $root "target")) + [System.IO.Path]::DirectorySeparatorChar
    foreach ($process in Get-CimInstance Win32_Process -Filter "Name = 'fldr-search-service.exe'") {
        # Only replace development console processes from this checkout.
        # Installed services and other checkouts have their own lifecycle.
        if (-not $process.ExecutablePath -or $process.CommandLine -notmatch '(?:^|\s)--console(?:\s|$)') {
            continue
        }
        $executable = [System.IO.Path]::GetFullPath($process.ExecutablePath)
        if (-not $executable.StartsWith($targetRoot, [System.StringComparison]::OrdinalIgnoreCase)) {
            continue
        }
        if ($OnlyExecutable -and -not $executable.Equals($OnlyExecutable, [System.StringComparison]::OrdinalIgnoreCase)) {
            continue
        }
        Write-Host "Stopping workspace search console: $executable (PID $($process.ProcessId))"
        Stop-Process -Id $process.ProcessId -Force -ErrorAction Stop
    }
}

function Stop-WorkspaceBuildProcesses {
    $targetRoot = [System.IO.Path]::GetFullPath((Join-Path $root "target"))
    $workspaceRoot = [System.IO.Path]::GetFullPath($root)
    foreach ($name in @('cargo', 'rustc', 'rust-lld')) {
        foreach ($proc in Get-CimInstance Win32_Process -Filter "Name = '$name.exe'" -ErrorAction SilentlyContinue) {
            $cmd = $proc.CommandLine
            if ($cmd -and ($cmd.Contains($workspaceRoot) -or $cmd.Contains($targetRoot))) {
                Write-Host "Stopping orphaned build process: $($proc.Name) (PID $($proc.ProcessId))"
                try {
                    Start-Process -FilePath "taskkill.exe" -ArgumentList "/F", "/T", "/PID", "$($proc.ProcessId)" -WindowStyle Hidden -Wait -ErrorAction SilentlyContinue
                } catch {
                    Stop-Process -Id $proc.ProcessId -Force -ErrorAction SilentlyContinue
                }
            }
        }
    }
}

# Windows locks running executables: release workspace processes before rebuild.
Close-WorkspaceFLDR
Stop-WorkspaceSearchConsole -OnlyExecutable $searchExe
Stop-WorkspaceBuildProcesses

Write-Host "Search:    cargo +1.97.1 build --locked --profile $profile -p fldr-search-service"
& cargo +1.97.1 build --locked --profile $profile -p fldr-search-service
if ($LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
}
if (-not $Lean) {
    Write-Host "Cloud:     cargo +1.97.1 build --locked --profile $profile -p fldr-cloud-extension"
    & cargo +1.97.1 build --locked --profile $profile -p fldr-cloud-extension
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

# Separate cargo build flags from executable arguments passed after '--'.
$cargoFlags = @()
$appArgs = @()
$afterDashDash = $false
foreach ($arg in $CargoArgs) {
    if ($arg -eq '--') {
        $afterDashDash = $true
        continue
    }
    if ($afterDashDash) {
        $appArgs += $arg
    } else {
        $cargoFlags += $arg
    }
}

$buildCommand = @("+1.97.1", "build", "--locked", "--profile", $profile)
if ($Lean) {
    $buildCommand += "--no-default-features"
}
$buildCommand += @("--features", "perf-log")
if ($cargoFlags) {
    $buildCommand += $cargoFlags
}

Write-Host "Compiler:  stable LLVM 1.97.1"
Write-Host "Linker:    rust-lld.exe"
Write-Host "Profile:   $profile"
Write-Host "Perf logs: enabled (events=$(-not $NoEvents), threshold_ms=$env:FLDR_PERF_MS)"
Write-Host "GPUI frames: $(-not $NoGpuiFrames)"
Write-Host "Isolation: sidebar=$SkipSidebar overlays=$SkipOverlays inspector=$SkipInspector"
Write-Host "FLDR:     cargo $($buildCommand -join ' ')"

# Build the main FLDR binary with live console output so the user sees progress.
& cargo @buildCommand
if ($LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
}

$fldrExe = [System.IO.Path]::GetFullPath((Join-Path $root "target\$profile\FLDR.exe"))
if ($BuildOnly) {
    Write-Host "Built:     $fldrExe"
    exit 0
}

Stop-WorkspaceSearchConsole
$searchProcess = Start-Process -FilePath $searchExe -ArgumentList '--console' -WindowStyle Hidden -PassThru
Write-Host "Search:    $searchExe (PID $($searchProcess.Id))"

$cargoExit = 0
try {
    if ($NoFileLog) {
        $previousErrorAction = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        try {
            Write-Host "Running:   $fldrExe $(if ($appArgs) { $appArgs -join ' ' })"
            & $fldrExe @appArgs
            $cargoExit = $LASTEXITCODE
        } finally {
            $ErrorActionPreference = $previousErrorAction
        }
    } else {
        $logRoot = Join-Path $root "perf-logs"
        New-Item -ItemType Directory -Force -Path $logRoot | Out-Null
        if ([string]::IsNullOrWhiteSpace($LogPath)) {
            $stamp = Get-Date -Format "yyyyMMdd-HHmmss"
            $resolvedLogPath = Join-Path $logRoot "release-perf-$stamp.log"
        } elseif ([System.IO.Path]::IsPathRooted($LogPath)) {
            $resolvedLogPath = $LogPath
        } else {
            $resolvedLogPath = Join-Path $root $LogPath
        }
        $resolvedLogPath = [System.IO.Path]::GetFullPath($resolvedLogPath)
        $logParent = Split-Path -Parent $resolvedLogPath
        New-Item -ItemType Directory -Force -Path $logParent | Out-Null
        $utf8NoBom = New-Object System.Text.UTF8Encoding $false
        . (Join-Path $PSScriptRoot "perf-capture.ps1")
        $captureId = [guid]::NewGuid().ToString("N")
        $stdoutPath = "$resolvedLogPath.$captureId.stdout.tmp"
        $stderrPath = "$resolvedLogPath.$captureId.stderr.tmp"
        $gpuiFrameLog = if ($env:GPUI_FRAME_LOG) { $env:GPUI_FRAME_LOG } else { "unset" }
        $skipSidebarValue = if ($env:FLDR_PERF_SKIP_SIDEBAR) { $env:FLDR_PERF_SKIP_SIDEBAR } else { "0" }
        $skipOverlaysValue = if ($env:FLDR_PERF_SKIP_OVERLAYS) { $env:FLDR_PERF_SKIP_OVERLAYS } else { "0" }
        $skipInspectorValue = if ($env:FLDR_PERF_SKIP_INSPECTOR) { $env:FLDR_PERF_SKIP_INSPECTOR } else { "0" }
        $header = @(
            "# FLDR release-perf"
            "# FLDR_PERF=$env:FLDR_PERF FLDR_PERF_EVENTS=$env:FLDR_PERF_EVENTS FLDR_PERF_MS=$env:FLDR_PERF_MS"
            "# GPUI_FRAME_LOG=$gpuiFrameLog RUST_LOG=$env:RUST_LOG"
            "# FLDR_PERF_SKIP_SIDEBAR=$skipSidebarValue FLDR_PERF_SKIP_OVERLAYS=$skipOverlaysValue FLDR_PERF_SKIP_INSPECTOR=$skipInspectorValue"
            "# FLDR_CONFIG_DIR=$env:FLDR_CONFIG_DIR FLDR_PERF_AUTOMATE_SPLITS=$env:FLDR_PERF_AUTOMATE_SPLITS FLDR_PERF_SPLIT_COUNT=$env:FLDR_PERF_SPLIT_COUNT FLDR_PERF_SPLIT_INTERVAL_MS=$env:FLDR_PERF_SPLIT_INTERVAL_MS"
            ""
        ) -join "`n"
        [System.IO.File]::WriteAllText($resolvedLogPath, $header, $utf8NoBom)

        Write-Host "FLDR:     $fldrExe $(if ($appArgs) { $appArgs -join ' ' })"
        Write-Host "Capturing: $resolvedLogPath"
        Write-Host "Tip:       Close FLDR window or press Ctrl+C in this terminal to finish capture cleanly."

        $captureMerged = $false
        try {
            $cargoExit = Invoke-PerfCapture -FilePath $fldrExe `
                -Arguments $appArgs `
                -WorkingDirectory $root `
                -StdoutPath $stdoutPath `
                -StderrPath $stderrPath
            foreach ($part in @($stdoutPath, $stderrPath)) {
                if (Test-Path -LiteralPath $part) {
                    $partText = [System.IO.File]::ReadAllText($part, $utf8NoBom)
                    [System.IO.File]::AppendAllText($resolvedLogPath, $partText, $utf8NoBom)
                    if ($partText) {
                        Write-Output $partText.TrimEnd()
                    }
                }
            }
            $captureMerged = $true
        } finally {
            if ($captureMerged) {
                Remove-Item -LiteralPath $stdoutPath, $stderrPath -Force -ErrorAction SilentlyContinue
            } else {
                Write-Warning "Capture retained for recovery: $stdoutPath, $stderrPath"
            }
        }
        Write-Host "Log:       $resolvedLogPath"
    }
} finally {
    if ($searchProcess -and -not $searchProcess.HasExited) {
        Write-Host "Stopping search console: PID $($searchProcess.Id)"
        Stop-Process -Id $searchProcess.Id -Force -ErrorAction SilentlyContinue
    }
    Stop-WorkspaceBuildProcesses
}
exit $cargoExit
