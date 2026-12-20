<#
.SYNOPSIS
    Install handfree on Windows.

.DESCRIPTION
    Picks the release archive for this machine's architecture, verifies it against the release's
    SHA256SUMS, and installs handfree.exe into a directory that is already on your PATH where it can —
    otherwise into %LOCALAPPDATA%\handfree\bin, which is then added to your user PATH. No administrator
    rights are needed and nothing outside your profile is written.

    Windows runs the x64 archive under emulation on Arm machines, so the architecture is read from the
    process as well as the OS: PROCESSOR_ARCHITEW6432 is set when a 32-bit host is running on a 64-bit OS.

.PARAMETER Prefix
    Install under here, binary in <prefix>\bin. Wins over the PATH search.

.PARAMETER Repo
    GitHub repository, default zcg/handfree.

.PARAMETER NoPath
    Leave the user PATH alone.

.PARAMETER DryRun
    Print the decision and stop before downloading.

.EXAMPLE
    irm https://raw.githubusercontent.com/zcg/handfree/main/scripts/install.ps1 | iex

.EXAMPLE
    .\install.ps1 -Prefix D:\tools\handfree
#>
param(
    [string] $Repo    = $(if ($env:HANDFREE_REPO)    { $env:HANDFREE_REPO }    else { 'zcg/handfree' }),
    [string] $Prefix  = $env:HANDFREE_PREFIX,
    [switch] $NoPath,
    [switch] $DryRun
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$ProgressPreference = 'SilentlyContinue'   # Invoke-WebRequest is an order of magnitude slower with the bar

function Say($text)  { Write-Host $text }
function Note($text) { Write-Host "  $text" }

# SHA-256 and zip extraction through the BCL: `Get-FileHash` and `Expand-Archive` live in modules that a custom
# PSModulePath can hide or load from the wrong PowerShell, which is a common way for this script to die.
function Get-Sha256Hex([string] $path) {
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $stream = [System.IO.File]::OpenRead($path)
    try { return ([BitConverter]::ToString($sha.ComputeHash($stream)) -replace '-', '').ToLowerInvariant() }
    finally { $stream.Dispose(); $sha.Dispose() }
}

function Expand-Zip([string] $zip, [string] $dest) {
    try { Add-Type -AssemblyName System.IO.Compression.FileSystem -ErrorAction Stop } catch { }
    [System.IO.Compression.ZipFile]::ExtractToDirectory($zip, $dest)
}

# ---- this machine ------------------------------------------------------------------------------------- #

$archRaw = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
switch ($archRaw) {
    'AMD64' { $arch = 'x64' }
    'ARM64' { $arch = 'arm64' }
    'x86'   { throw '32-bit Windows is not built; the releases are x64 and arm64.' }
    default { throw "unknown architecture: $archRaw" }
}
$name = "windows-$arch"

# ---- where it goes ------------------------------------------------------------------------------------ #

function Test-OnPath([string] $dir) {
    $needle = $dir.TrimEnd([char]92)
    $sources = @(
        $env:Path,
        [Environment]::GetEnvironmentVariable('Path', 'User'),
        [Environment]::GetEnvironmentVariable('Path', 'Machine')
    )
    foreach ($source in $sources) {
        if (-not $source) { continue }
        foreach ($entry in ($source -split ';')) {
            if ($entry -and ($entry.TrimEnd([char]92) -ieq $needle)) { return $true }
        }
    }
    return $false
}

function Test-Writable([string] $dir) {
    try {
        if (-not (Test-Path $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
        $probe = Join-Path $dir ('.handfree-probe-' + [guid]::NewGuid().ToString('N'))
        Set-Content -Path $probe -Value 'x' -ErrorAction Stop
        Remove-Item $probe -Force
        return $true
    } catch { return $false }
}

$bin = $null
if ($Prefix) {
    $bin = Join-Path $Prefix 'bin'
    if (-not (Test-Writable $bin)) { throw "$bin is not writable; pick another -Prefix" }
} else {
    # A directory already on PATH is the best home: nothing has to be edited afterwards.
    # Rust's own bin last: located through CARGO_HOME, which moves it off %USERPROFILE%\.cargo.
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
    $candidates = @(
        (Join-Path $env:USERPROFILE '.local\bin'),
        (Join-Path $env:USERPROFILE 'bin'),
        (Join-Path $cargoHome 'bin')
    )
    foreach ($candidate in $candidates) {
        if ((Test-Path $candidate) -and (Test-OnPath $candidate) -and (Test-Writable $candidate)) { $bin = $candidate; break }
    }
    if (-not $bin) { $bin = Join-Path $env:LOCALAPPDATA 'handfree\bin' }
}
if (-not (Test-Writable $bin)) { throw "cannot write to $bin" }
$onPath = Test-OnPath $bin

Say "handfree for $name"
Note "install directory: $bin$(if ($onPath) { ' (already on PATH)' })"

# `releases/latest/download` is a stable URL: the assets carry no version, so the newest release always resolves.
$base  = "https://github.com/$Repo/releases/latest/download"
$asset = "handfree-$name.zip"
Note "asset: $asset (latest release)"

if ($DryRun) {
    Say ''
    Say 'dry run: nothing downloaded, nothing installed'
    return
}

# ---- download and verify ------------------------------------------------------------------------------ #

$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ('handfree-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    $zip  = Join-Path $tmp $asset
    $sums = Join-Path $tmp 'SHA256SUMS'
    Say "  downloading $base/$asset"
    Invoke-WebRequest -Uri "$base/$asset" -OutFile $zip  -UseBasicParsing
    Invoke-WebRequest -Uri "$base/SHA256SUMS" -OutFile $sums -UseBasicParsing

    $want = Get-Content $sums | ForEach-Object {
        $parts = $_ -split '\s+', 2
        if ($parts.Count -eq 2 -and $parts[1].Trim() -eq $asset) { $parts[0] }
    } | Select-Object -First 1
    if (-not $want) { throw "$asset is not listed in SHA256SUMS" }

    $got = Get-Sha256Hex $zip
    if ($got -ne $want.ToLowerInvariant()) { throw "checksum mismatch for $asset`: expected $want, got $got" }
    Note 'sha256 verified'

    Expand-Zip -Zip $zip -Dest $tmp
    $exe = Join-Path $tmp 'handfree.exe'
    if (-not (Test-Path $exe)) { throw 'the archive held no handfree.exe' }
    # The desktop window ships in the same archive since 0.4.0; an older release only has the core binary.
    $gui = Join-Path $tmp 'handfree-gui.exe'

    # Copy beside the target and move it over, so a half-written file never replaces a good one. Windows will
    # not replace a binary that is running, so that case is named instead of surfacing as 'access denied'.
    function Install-Binary([string] $source, [string] $name, [string] $process) {
        $target = Join-Path $bin $name
        $stage  = Join-Path $bin ('.' + $name + '-new-' + [guid]::NewGuid().ToString('N'))
        Copy-Item $source $stage -Force
        try {
            if (Test-Path $target) { Remove-Item $target -Force -ErrorAction Stop }
            Move-Item $stage $target -Force -ErrorAction Stop
        } catch {
            Remove-Item $stage -Force -ErrorAction SilentlyContinue
            $pids = @(Get-Process $process -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
            $why  = if ($pids.Count -gt 0) { "$process is running (pid $($pids -join ', '))" } else { 'the file is in use' }
            throw "cannot replace $target - $why. Close it (a 'handfree web' server counts) and run this again."
        }
        Note "installed $target"
        return $target
    }

    $target = Install-Binary $exe 'handfree.exe' 'handfree'
    if (Test-Path $gui) {
        $guiTarget = Install-Binary $gui 'handfree-gui.exe' 'handfree-gui'
        Note "the desktop window is $guiTarget"
    }

    $probeVersion = & $target --version 2>$null
    if ($LASTEXITCODE -ne 0) { Note 'warning: the new binary did not report a version; it may not run here' }
    elseif ($probeVersion) { Note ($probeVersion -join ' ') }
} finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}

# ---- PATH --------------------------------------------------------------------------------------------- #

if (-not $onPath) {
    if ($NoPath) {
        Note "PATH left alone (-NoPath); add $bin yourself"
    } else {
        $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
        if (-not $userPath) { $userPath = '' }
        $entries = @($userPath -split ';' | Where-Object { $_ })
        $entries += $bin
        [Environment]::SetEnvironmentVariable('Path', ($entries -join ';'), 'User')
        $readBack = ([Environment]::GetEnvironmentVariable('Path', 'User') -split ';') | Where-Object { $_ -ieq $bin }
        if (-not $readBack) { throw "could not add $bin to the user PATH" }
        Note "added $bin to your user PATH"
        Say ''
        Say 'Open a new terminal to pick it up; this session can use it now.'
        $env:Path = "$env:Path;$bin"
    }
} else {
    Note "$bin was already on PATH — nothing to configure"
}

# An older handfree earlier in PATH would shadow this one.
$first = Get-Command handfree -ErrorAction SilentlyContinue | Select-Object -First 1
if ($first -and ($first.Source -ine (Join-Path $bin 'handfree.exe'))) {
    Say ''
    Note "note: '$($first.Source)' comes first on your PATH; remove it to use $(Join-Path $bin 'handfree.exe')"
}

Say ''
Say 'Next:  handfree --help          start a session:  handfree'
Say 'The desktop window:              handfree-gui'
Say 'Sign in with an API key:         handfree login deepseek'
Say 'or with a ChatGPT plan:          handfree login'
