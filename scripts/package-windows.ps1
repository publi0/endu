# Builds the release executable and packages target\app\Endu-<version>-windows-x64.zip.
# Run on Windows from the repository root, with the Rust toolchain and the
# Windows SDK (fxc.exe compiles GPUI's shaders for release builds).
#
#   powershell -ExecutionPolicy Bypass -File scripts\package-windows.ps1

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$manifest = Get-Content -Raw Cargo.toml
if ($manifest -notmatch '(?m)^version\s*=\s*"(\d+\.\d+\.\d+)"') {
    throw 'Cargo.toml has no X.Y.Z package version'
}
$version = $Matches[1]

if (-not (Get-Command fxc.exe -ErrorAction SilentlyContinue)) {
    $sdk = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\fxc.exe" -ErrorAction SilentlyContinue |
        Sort-Object FullName -Descending | Select-Object -First 1
    if (-not $sdk) { throw 'fxc.exe not found: install the Windows SDK' }
    $env:PATH = "$($sdk.DirectoryName);$env:PATH"
}

cargo build --release --locked --bin voice-control
if ($LASTEXITCODE -ne 0) { throw "cargo build failed ($LASTEXITCODE)" }

$staging = Join-Path $root 'target\app\windows'
Remove-Item -Recurse -Force $staging -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $staging | Out-Null
Copy-Item target\release\voice-control.exe (Join-Path $staging 'Endu.exe')
Copy-Item scripts\install-windows.ps1 $staging

$info = (Get-Item (Join-Path $staging 'Endu.exe')).VersionInfo
$installed = '{0}.{1}.{2}' -f $info.ProductMajorPart, $info.ProductMinorPart, $info.ProductBuildPart
if ($installed -ne $version) {
    throw "Endu.exe reports version '$installed', expected $version"
}

$archive = Join-Path $root "target\app\Endu-$version-windows-x64.zip"
Remove-Item -Force $archive -ErrorAction SilentlyContinue
Compress-Archive -Path (Join-Path $staging '*') -DestinationPath $archive
$hash = (Get-FileHash -Algorithm SHA256 $archive).Hash.ToLowerInvariant()
Write-Output "$archive"
Write-Output "sha256 $hash"
