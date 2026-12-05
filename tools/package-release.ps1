# Builds, names and packages a MacDock release.
#   .\tools\package-release.ps1 -Build
# Produces dist\macdock.exe (the updater's fixed name), dist\macdock-<version>.exe, their checksums,
# and MacDock-<version>-<date>.zip. The executable's FileVersion is read back and must match Cargo.toml.
param(
    [string]$Version,
    [switch]$Build
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
Set-Location $root

if (-not $Version) {
    $m = Select-String -Path Cargo.toml -Pattern '^version = "(.+)"'
    if (-not $m) { throw 'Cargo.toml has no package version' }
    $Version = $m.Matches[0].Groups[1].Value
}

if ($Build) {
    cargo +stable-x86_64-pc-windows-gnu build --release --locked
    if ($LASTEXITCODE -ne 0) { throw "GNU cargo build failed ($LASTEXITCODE)" }
}

$exe = Join-Path $root 'target\release\macdock.exe'
if (-not (Test-Path $exe)) { throw "missing $exe; run with -Build or build the GNU release first" }
$fileVersion = (Get-Item $exe).VersionInfo.FileVersion
if (-not $fileVersion -or -not $fileVersion.StartsWith($Version)) {
    throw "target\release\macdock.exe reports FileVersion '$fileVersion', expected $Version"
}

function Write-Checksum([string]$Path, [string]$Name) {
    $hash = (Get-FileHash $Path -Algorithm SHA256).Hash.ToLower()
    [IO.File]::WriteAllText("$Path.sha256", "$hash  $Name`n")
    return $hash
}

$dist = Join-Path $root 'dist'
New-Item -ItemType Directory -Force $dist | Out-Null
$fixed = Join-Path $dist 'macdock.exe'
$versionedName = "macdock-$Version.exe"
$versioned = Join-Path $dist $versionedName
Copy-Item -LiteralPath $exe -Destination $fixed -Force
Copy-Item -LiteralPath $exe -Destination $versioned -Force
$fixedHash = Write-Checksum $fixed 'macdock.exe'
$versionedHash = Write-Checksum $versioned $versionedName

$stage = Join-Path $root "target\package\MacDock-$Version"
if (Test-Path $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
New-Item -ItemType Directory -Force $stage | Out-Null
Copy-Item -LiteralPath README.md,LICENSE,CHANGELOG.md -Destination $stage
Copy-Item -LiteralPath $fixed,(Join-Path $dist 'macdock.exe.sha256'),$versioned,(Join-Path $dist "$versionedName.sha256") -Destination $stage

$date = Get-Date -Format 'yyyy-MM-dd'
$zip = Join-Path $root "MacDock-$Version-$date.zip"
if (Test-Path $zip) { Remove-Item -LiteralPath $zip -Force }
Compress-Archive -Path $stage -DestinationPath $zip -CompressionLevel Optimal
$zipHash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
[IO.File]::WriteAllText("$zip.sha256", "$zipHash  $(Split-Path $zip -Leaf)`n")

"Version:   $Version ($fileVersion)"
"Fixed:     $fixed  $fixedHash"
"Versioned: $versioned  $versionedHash"
"Zip:       $zip  $zipHash"

