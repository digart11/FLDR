[CmdletBinding()]
param(
    # Stable is the supported production compiler. Nightly is an opt-in LLVM
    # experiment and uses a separate target directory.
    [switch]$Nightly,
    [switch]$Lean,
    [switch]$Run,
    [string]$TargetDirectory = (Join-Path ([IO.Path]::GetTempPath()) 'FLDR-build'),
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$CargoArgs
)

$ErrorActionPreference = "Stop"
if (Test-Path variable:PSNativeCommandUseErrorActionPreference) {
    $PSNativeCommandUseErrorActionPreference = $false
}

$root = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
Set-Location $root

if ($Nightly) {
    $env:CARGO_TARGET_DIR = Join-Path $TargetDirectory "toolchains\nightly-llvm-release"
    $env:RUSTFLAGS = "-Zthreads=8"
    $cargoPrefix = @("+nightly")
    $compiler = "nightly LLVM"
    $binaryPath = Join-Path $env:CARGO_TARGET_DIR "release\FLDR.exe"
}
else {
    $env:CARGO_TARGET_DIR = $TargetDirectory
    Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue
    $cargoPrefix = @("+1.97.1")
    $compiler = "stable LLVM"
    $binaryPath = Join-Path $env:CARGO_TARGET_DIR "release\FLDR.exe"
}

$command = @("build", "--offline", "--locked", "--release", "-j", "4")
if (-not $Lean) {
    # Keep the provider protocol in sync with the host from this same checkout.
    $command += @("-p", "fldr", "-p", "fldr-cloud-extension")
}
if ($Lean) {
    $command += "--no-default-features"
}
if ($CargoArgs) {
    $command += $CargoArgs
}

Write-Host "Compiler: $compiler"
Write-Host "Linker:   rust-lld.exe (from .cargo/config.toml)"
Write-Host "Target:   $(if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root 'target' })"
Write-Host "Command:  cargo $($cargoPrefix + $command -join ' ')"

& cargo @cargoPrefix @command
if ($LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
}

if ($Run) {
    if (-not (Test-Path -LiteralPath $binaryPath)) {
        throw "Release binary was not found: $binaryPath"
    }
    Write-Host "Running:  $binaryPath"
    & $binaryPath
    exit $LASTEXITCODE
}

Write-Host "Built:    $binaryPath"
exit 0
