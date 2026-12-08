<#
.SYNOPSIS
    Install handfree on Windows.

.DESCRIPTION
    Downloads the release archive for this machine's architecture, checks its SHA-256, and installs
    handfree.exe under %LOCALAPPDATA%\handfree\bin, adding that directory to the user PATH. No
    administrator rights are needed and nothing outside your profile is touched.

.EXAMPLE
    irm https://raw.githubusercontent.com/OWNER/handfree/main/scripts/install.ps1 | iex

.EXAMPLE
    .\install.ps1 -Version v0.1.0 -Prefix D:\tools\handfree
#>
param(
    [string] $Repo    = $(if ($env:HANDFREE_REPO)    { $env:HANDFREE_REPO }    else { 'zcg/handfree' }),
    [string] $Version = $env:HANDFREE_VERSION,
    [string] $Prefix  = $(if ($env:HANDFREE_PREFIX)  { $env:HANDFREE_PREFIX }  else { Join-Path $env:LOCALAPPDATA 'handfree' }),
    [switch] $NoPath
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Say($text) { Write-Host $text }

$arch = switch ($env:PROCESSOR_ARCHITECTURE) {
    'AMD64' { 'x64' }
    'ARM64' { 'arm64' }
    'x86'   { throw '32-bit Windows is not supported; the release archives are x64 and arm64.' }
    default { throw "unknown architecture: $env:PROCESSOR_ARCHITECTURE" }
}
$name = "windows-$arch"

if ($Version) {
    $version = $Version.TrimStart('v')
    $base    = "https://github.com/$Repo/releases/download/v$version"
    $asset   = "handfree-$version-$name.zip"
} else {
    $base  = "https://github.com/$Repo/releases/latest/download"
    $asset = "handfree-$name.zip"
}

Say "handfree for $name"

$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("handfree-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    $zip = Join-Path $tmp $asset
    Say "  downloading $base/$asset"
    Invoke-WebRequest -Uri "$base/$asset" -OutFile $zip -UseBasicParsing
    $sums = Join-Path $tmp 'SHA256SUMS'
    Invoke-WebRequest -Uri "$base/SHA256SUMS" -OutFile $sums -UseBasicParsing

    $want = (Get-Content $sums | ForEach-Object {
        $parts = $_ -split '\s+', 2
        if ($parts.Count -eq 2 -and $parts[1].Trim() -eq $asset) { $parts[0] }
    }) | Select-Object -First 1
    if (-not $want) { throw "$asset is not listed in SHA256SUMS" }

    $got = (Get-FileHash -Algorithm SHA256 -Path $zip).Hash.ToLowerInvariant()
    if ($got -ne $want.ToLowerInvariant()) { throw "checksum mismatch: expected $want, got $got" }

    $bin = Join-Path $Prefix 'bin'
    New-Item -ItemType Directory -Force -Path $bin | Out-Null
    Expand-Archive -Path $zip -DestinationPath $tmp -Force
    $exe = Join-Path $tmp 'handfree.exe'
    if (-not (Test-Path $exe)) { throw 'the archive held no handfree.exe' }
    Copy-Item $exe (Join-Path $bin 'handfree.exe') -Force
    Say "  installed $(Join-Path $bin 'handfree.exe')"

    if (-not $NoPath) {
        $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
        if (-not $userPath) { $userPath = '' }
        $entries = $userPath -split ';' | Where-Object { $_ }
        if ($entries -notcontains $bin) {
            $newPath = (@($entries) + $bin | Where-Object { $_ }) -join ';'
            [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
            Say "  added $bin to your PATH (user)"
            Say "  open a new terminal to pick it up"
        } else {
            Say "  $bin is already on your PATH"
        }
        if (-not (($env:Path -split ';') -contains $bin)) {
            $env:Path = "$env:Path;$bin"
        }
    }

    Say ""
    Say "Next:  handfree --help        start a session:  handfree"
    Say "Sign in with an API key:       handfree login deepseek"
    Say "or with a ChatGPT plan:        handfree login"
} finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
