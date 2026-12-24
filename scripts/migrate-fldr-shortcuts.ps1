[CmdletBinding(SupportsShouldProcess)]
param(
    [Parameter(Mandatory = $true)][string]$Executable,
    [string[]]$ShortcutDirectory = @(
        [Environment]::GetFolderPath('DesktopDirectory'),
        [Environment]::GetFolderPath('StartMenu')
    ),
    [switch]$Apply
)
$ErrorActionPreference = 'Stop'
$exe = (Get-Item -LiteralPath $Executable).FullName
if ([IO.Path]::GetFileName($exe) -ine 'FLDR.exe') { throw 'Expected FLDR.exe.' }
$parent = Split-Path -Parent $exe
$oldTargets = @((Join-Path $parent 'FileOP.exe'), (Join-Path $parent 'atlas.exe'))
if (-not ('FldrShortcutIdentity' -as [type])) { Add-Type -Path (Join-Path $PSScriptRoot 'fldr-shortcut-identity.cs') }
$shell = New-Object -ComObject WScript.Shell
try {
    foreach ($directory in $ShortcutDirectory) {
        if (-not $directory -or -not (Test-Path -LiteralPath $directory)) { continue }
        foreach ($file in Get-ChildItem -LiteralPath $directory -Filter '*.lnk' -Recurse -File) {
            if ($file.Name -match 'conflicted copy' -or ($file.Attributes -band [IO.FileAttributes]::ReparsePoint)) { continue }
            $link = $shell.CreateShortcut($file.FullName)
            if ($oldTargets -inotcontains $link.TargetPath) { continue }
            $name = $file.BaseName -replace '^(FileOP|Atlas)(?=$|[ -])', 'FLDR'
            $destination = Join-Path $file.DirectoryName ($name + '.lnk')
            $backup = $file.FullName + '.fldr-rename.bak'
            if ($destination -ine $file.FullName -and (Test-Path -LiteralPath $destination)) {
                throw "Preserved existing destination; migration stopped: $destination"
            }
            if (Test-Path -LiteralPath $backup) { throw "Preserved previous backup: $backup" }
            [pscustomobject]@{ Shortcut = $file.FullName; NewShortcut = $destination; Target = $exe; Backup = $backup; ApplyRequested = [bool]$Apply }
            if (-not $Apply -or -not $PSCmdlet.ShouldProcess($file.FullName, 'Back up and retarget this same-directory application shortcut to FLDR')) { continue }
            [IO.File]::Copy($file.FullName, $backup, $false)
            $created = $false
            try {
                if ($destination -ine $file.FullName) {
                    [IO.File]::Copy($file.FullName, $destination, $false)
                    $created = $true
                }
                $updated = $shell.CreateShortcut($destination)
                $updated.TargetPath = $exe
                $oldIcon = ($updated.IconLocation -split ',')[0].Trim('"')
                if (-not $oldIcon -or $oldTargets -icontains $oldIcon -or (@('fileop.ico', 'atlas.ico', 'fileop_icon.png') -icontains [IO.Path]::GetFileName($oldIcon))) {
                    $updated.IconLocation = "$exe,0"
                }
                if ($updated.Description -match '^(FileOP|Atlas)$') { $updated.Description = 'FLDR' }
                $updated.Save()
                [FldrShortcutIdentity]::Set($destination)
                if ($destination -ine $file.FullName) { Remove-Item -LiteralPath $file.FullName }
            } catch {
                Copy-Item -LiteralPath $backup -Destination $file.FullName -Force
                if ($created -and (Test-Path -LiteralPath $destination)) { Remove-Item -LiteralPath $destination }
                throw
            }
        }
    }
} finally {
    [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($shell)
}
