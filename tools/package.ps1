# Builds the release exe, the portable zip and the installer for each architecture.
# Usage: powershell -File tools/package.ps1 -OutDir F:\TrashCache\sqv\release
# The version is the one in Cargo.toml, so that a file name never disagrees with the exe inside it.
param(
    [Parameter(Mandatory)][string]$OutDir,
    [ValidateSet('x64', 'arm64')][string[]]$Arch = @('x64', 'arm64'),
    [string]$Iscc = $(if ($env:ISCC) { $env:ISCC } else { 'ISCC.exe' })
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$Version = (Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^version = "(\d\d\.\d\d\.\d\d)"').Matches[0].Groups[1].Value
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root 'target' }
# Full path: ISCC resolves a relative OutDir against the script's folder, not this one.
$OutDir = (New-Item -ItemType Directory -Force $OutDir).FullName
foreach ($a in $Arch) {
    $triple = @{ x64 = 'x86_64-pc-windows-msvc'; arm64 = 'aarch64-pc-windows-msvc' }[$a]
    cargo build --release --locked -p sqv-app --target $triple --manifest-path (Join-Path $root 'Cargo.toml')
    if ($LASTEXITCODE) { throw "build failed for $a" }
    $built = Join-Path $target "$triple\release"
    $exe = Join-Path $built 'entity-sql-viewer.exe'
    # Cargo's newer layout keeps binaries under the profile folder; fail early if it is elsewhere.
    if (-not (Test-Path $exe)) { throw "no exe at $exe" }
    Compress-Archive -Force -Path $exe, (Join-Path $root 'LICENSE') -DestinationPath (Join-Path $OutDir "EntitySQLViewer-$Version-$a-portable.zip")
    & $Iscc /Qp "/DArch=$a" "/DAppVersion=$Version" "/DSourceDir=$built" "/DOutDir=$OutDir" (Join-Path $root 'installer\EntitySQLViewer.iss')
    if ($LASTEXITCODE) { throw "installer failed for $a" }
}
Get-ChildItem $OutDir -File | Get-FileHash -Algorithm SHA256 | ForEach-Object { "$($_.Hash.ToLower())  $(Split-Path $_.Path -Leaf)" } |
    Where-Object { $_ -notmatch 'SHA256SUMS' } | Set-Content (Join-Path $OutDir 'SHA256SUMS.txt')
Get-ChildItem $OutDir | Format-Table Name, Length
