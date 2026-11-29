# Installs or updates Endu for the current user, from a packaged zip or from
# the folder this script sits in (the unpacked zip). No administrator rights.
#
#   powershell -ExecutionPolicy Bypass -File install-windows.ps1 [-Archive Endu-X.Y.Z-windows-x64.zip]
#
# A running Endu keeps working: Windows lets a running executable be renamed,
# not replaced, so the old one moves to Endu.exe.old and the new one takes
# its name. Endu then offers "Restart to update" and removes the old file
# when it restarts.

param([string]$Archive)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$target = Join-Path $env:LOCALAPPDATA 'Programs\Endu'
$executable = Join-Path $target 'Endu.exe'
$replaced = "$executable.old"

$source = $PSScriptRoot
$temporary = $null
if ($Archive) {
    $temporary = Join-Path ([IO.Path]::GetTempPath()) ("endu-install-" + [guid]::NewGuid())
    Expand-Archive -LiteralPath $Archive -DestinationPath $temporary
    $source = $temporary
}
try {
    $new = Join-Path $source 'Endu.exe'
    if (-not (Test-Path -LiteralPath $new)) { throw "No Endu.exe in $source" }
    $info = (Get-Item -LiteralPath $new).VersionInfo
    $version = '{0}.{1}.{2}' -f $info.ProductMajorPart, $info.ProductMinorPart, $info.ProductBuildPart

    New-Item -ItemType Directory -Force $target | Out-Null
    # A replaced executable from an earlier update, once nothing runs it.
    Remove-Item -LiteralPath $replaced -Force -ErrorAction SilentlyContinue
    $running = $false
    if (Test-Path -LiteralPath $executable) {
        $running = [bool](Get-Process -Name Endu -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -eq $executable })
        if (Test-Path -LiteralPath $replaced) {
            throw "$replaced is still in use; quit Endu and run the installer again"
        }
        Move-Item -LiteralPath $executable -Destination $replaced
    }
    try {
        Copy-Item -LiteralPath $new -Destination $executable
    } catch {
        if (Test-Path -LiteralPath $replaced) {
            Move-Item -LiteralPath $replaced -Destination $executable -Force
        }
        throw
    }
    if (-not $running) {
        Remove-Item -LiteralPath $replaced -Force -ErrorAction SilentlyContinue
    }

    $menu = Join-Path ([Environment]::GetFolderPath('Programs')) 'Endu.lnk'
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($menu)
    $shortcut.TargetPath = $executable
    $shortcut.WorkingDirectory = $target
    $shortcut.Description = 'Endu dictation'
    $shortcut.Save()

    if ($running) {
        Write-Output "Endu $version installed. Use Restart to Update in Endu to switch."
    } else {
        Write-Output "Endu $version installed in $target."
        Start-Process -FilePath $executable
    }
} finally {
    if ($temporary) { Remove-Item -Recurse -Force $temporary -ErrorAction SilentlyContinue }
}
