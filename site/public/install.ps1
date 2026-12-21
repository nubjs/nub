#!/usr/bin/env pwsh
# Nub installer for Windows (PowerShell)
# Usage: irm https://raw.githubusercontent.com/nubjs/nub/main/install.ps1 | iex
#
# Customization (env vars):
#   NUB_INSTALL_DIR      install location, absolute path (default: %USERPROFILE%\.nub)
#   NUB_NO_MODIFY_PATH   truthy (1/yes/true/on) to skip editing the User PATH

$ErrorActionPreference = "Stop"

# --- Platform detection ---
$Arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
switch ($Arch) {
    "X64"   { $Target = "win32-x64" }
    "Arm64" { $Target = "win32-arm64" }
    default { Write-Error "Unsupported architecture: $Arch"; exit 1 }
}

# --- Downloads ---

# Save $Url to $OutFile. A connection that sends nothing for this long is dead: it
# is dropped and tried again, twice. The limit is on silence and never on total
# time, so a slow download that keeps moving runs to the end.
#
# Invoke-WebRequest can't do this everywhere. Left alone, a server that never
# answers holds it forever, and so does a download that stalls partway on pwsh
# (five minutes on Windows PowerShell 5.1). Its -TimeoutSec stops counting once the
# headers arrive, the parameter that doesn't is new in pwsh 7.4, and its retry
# count covers HTTP errors only. A caller with a fallback (the setup-node action)
# never reached it.
$StallSeconds = 60

function Get-WebRequestDefault([string] $Name) {
    foreach ($key in $PSDefaultParameterValues.Keys) {
        if ("Invoke-WebRequest:$Name" -like $key) { return $PSDefaultParameterValues[$key] }
    }
}

function Save-NubDownload {
    param([string] $Url, [string] $OutFile, [hashtable] $Headers = @{})

    for ($attempt = 1; ; $attempt++) {
        $request = [System.Net.WebRequest]::Create($Url)
        $request.UserAgent = "nub-installer"  # GitHub's API refuses a request with none
        # A company network may set its proxy only as a default for Invoke-WebRequest.
        $proxy = Get-WebRequestDefault "Proxy"
        if ($proxy) {
            $request.Proxy = New-Object System.Net.WebProxy $proxy
            $credential = Get-WebRequestDefault "ProxyCredential"
            if ($credential) { $request.Proxy.Credentials = $credential.GetNetworkCredential() }
            elseif (Get-WebRequestDefault "ProxyUseDefaultCredentials") { $request.Proxy.UseDefaultCredentials = $true }
        }
        foreach ($name in $Headers.Keys) { $request.Headers[$name] = $Headers[$name] }
        $file = $null
        try {
            $response = $request.GetResponseAsync()
            $file = [System.IO.File]::Create($OutFile)
            $copy = $null
            $received = 0
            $lastData = [DateTime]::UtcNow
            # Poll, so Ctrl+C still works: PowerShell can't interrupt a .NET call.
            while (-not ($copy -and $copy.IsCompleted)) {
                if (-not $copy -and $response.IsCompleted) {
                    $copy = $response.GetAwaiter().GetResult().GetResponseStream().CopyToAsync($file)
                    $lastData = [DateTime]::UtcNow
                }
                if ($file.Position -ne $received) {
                    $received = $file.Position
                    $lastData = [DateTime]::UtcNow
                }
                if (([DateTime]::UtcNow - $lastData).TotalSeconds -ge $StallSeconds) {
                    throw "no data for $StallSeconds seconds"
                }
                Start-Sleep -Milliseconds 50
            }
            $null = $copy.GetAwaiter().GetResult()
            return
        } catch {
            $cause = $_.Exception.GetBaseException()
            $status = 0
            if ($cause -is [System.Net.WebException] -and $cause.Response) { $status = [int] $cause.Response.StatusCode }
            $refused = $status -ge 400 -and $status -lt 500 -and $status -notin 408, 429
            $reason = $cause.Message.TrimEnd(".")
            if ($refused -or $attempt -ge 3) {
                throw "Failed to download $Url - $reason. Try installing via npm: npm install -g @nubjs/nub"
            }
            Write-Host "Download failed - $reason. Retrying..."
            Start-Sleep -Seconds $attempt
        } finally {
            # 5.1 allows two connections per host, so an attempt that kept its own
            # would block the third.
            $request.Abort()
            if ($file) { $file.Dispose() }
        }
    }
}

# --- Version ---
$Version = if ($args.Count -gt 0) { $args[0] } else { "latest" }
if ($Version -eq "latest") {
    # Authenticate the GitHub API call when a token is available: CI runners share
    # an IP and hit the 60/hr unauthenticated rate limit (403). Real users without
    # GITHUB_TOKEN use the anonymous path unchanged.
    $apiHeaders = @{}
    if ($env:GITHUB_TOKEN) { $apiHeaders["Authorization"] = "token $env:GITHUB_TOKEN" }
    $TmpLatest = Join-Path $env:TEMP "nub-latest-$PID.json"
    try {
        Save-NubDownload "https://api.github.com/repos/nubjs/nub/releases/latest" $TmpLatest $apiHeaders
        $Release = [System.IO.File]::ReadAllText($TmpLatest) | ConvertFrom-Json
    } finally {
        if (Test-Path $TmpLatest) { Remove-Item -Force $TmpLatest }
    }
    $Version = $Release.tag_name -replace "^v", ""
}
$ReleaseTag = "v$Version"
$DisplayVersion = "v$Version"

Write-Host "Installing nub $DisplayVersion for $Target..." -ForegroundColor Cyan

# --- Install ---
# The install location is overridable via NUB_INSTALL_DIR (default %USERPROFILE%\.nub).
# Both the resolved dir and the default are normalized to full paths so the
# "is this the default location?" test below is an exact comparison.
$DefaultInstallDir = [System.IO.Path]::GetFullPath("$env:USERPROFILE\.nub")
$InstallDir = if ($env:NUB_INSTALL_DIR) { $env:NUB_INSTALL_DIR } else { $DefaultInstallDir }
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$InstallDir = (Resolve-Path -LiteralPath $InstallDir).Path
$BinDir = "$InstallDir\bin"
$Exe = "$BinDir\nub.exe"

# Download the per-platform archive and extract it into the install dir. nub is a
# single self-contained binary that embeds its runtime (preload + vendored
# node_modules + native addon) and JIT-extracts it to the user cache on first run.
# The archive ships bin\ plus a vestigial empty runtime\ (kept only to satisfy the
# sidecar-era `nub upgrade`; the binary ignores it — see release.yml).
$ArchiveName = "nub-$Target.zip"
$Url = "https://github.com/nubjs/nub/releases/download/$ReleaseTag/$ArchiveName"
$ChecksumUrl = "$Url.sha256"
Write-Host "Downloading from $Url..."

$TmpZip = Join-Path $env:TEMP "nub-$Target-$PID.zip"
$TmpChecksum = Join-Path $env:TEMP "nub-$Target-$PID.zip.sha256"
# Expand-Archive redraws its progress bar for every entry, which dominates its
# running time in PowerShell.
$prevProgressPreference = $ProgressPreference
try {
    $ProgressPreference = 'SilentlyContinue'
    Save-NubDownload $Url $TmpZip
    Save-NubDownload $ChecksumUrl $TmpChecksum

    # The sidecar detects corrupt, truncated, stale-cache, or mismatched assets. It
    # is not an independent authenticity check because both files share an origin.
    $ChecksumBytes = [System.IO.File]::ReadAllBytes($TmpChecksum)
    $ChecksumText = [System.Text.Encoding]::ASCII.GetString($ChecksumBytes)
    $ChecksumPattern = "\A(?<Digest>[0-9A-Fa-f]{64})  $([regex]::Escape($ArchiveName))`n\z"
    if ($ChecksumText -cnotmatch $ChecksumPattern) {
        throw "Malformed checksum from: $ChecksumUrl"
    }
    $ExpectedSha256 = $Matches["Digest"]
    $ActualSha256 = (Get-FileHash -LiteralPath $TmpZip -Algorithm SHA256).Hash
    if (-not [string]::Equals($ActualSha256, $ExpectedSha256, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "Checksum mismatch for $Url (expected $ExpectedSha256, got $ActualSha256). Refusing to install a corrupt or mismatched archive."
    }

    # Replace any prior nub artifacts for a clean upgrade. In the default ~\.nub —
    # which nub owns outright — drop the whole bin\ and a stale runtime\ from a
    # pre-single-binary install. A user-supplied NUB_INSTALL_DIR may hold unrelated
    # files, so there remove only the executables we wrote. Then extract bin\.
    if ($InstallDir -ieq $DefaultInstallDir) {
        if (Test-Path $BinDir) { Remove-Item -Recurse -Force $BinDir }
        if (Test-Path "$InstallDir\runtime") { Remove-Item -Recurse -Force "$InstallDir\runtime" }
    } else {
        Remove-Item -Force -ErrorAction SilentlyContinue -LiteralPath "$BinDir\nub.exe", "$BinDir\nubx.exe", "$BinDir\nubr.exe"
    }
    Expand-Archive -Path $TmpZip -DestinationPath $InstallDir -Force
} catch {
    Write-Error "Failed to download/verify/extract nub: $_"
    exit 1
} finally {
    $ProgressPreference = $prevProgressPreference
    if (Test-Path $TmpZip) { Remove-Item -Force $TmpZip }
    if (Test-Path $TmpChecksum) { Remove-Item -Force $TmpChecksum }
}

if (-not (Test-Path $Exe)) {
    Write-Error "Archive did not contain bin\nub.exe"
    exit 1
}

# `nubx` and `nubr` are the same binary as `nub`, dispatched on argv[0] (cli.rs
# reads args_os()[0].file_stem(): "nubx" -> exec, "nubr" -> the unified runner).
# The release zip carries each alias as a small stub (crates/nub-alias) that runs
# the sibling nub.exe with the verb, so normally there is nothing to create. An
# archive from before the stubs shipped has only bin\nub.exe; for that one, COPY
# the binary under each name — a symlink needs admin/Developer Mode, and a copy
# reliably yields argv[0] "nubx.exe".
foreach ($alias in @("nubx", "nubr")) {
    if (-not (Test-Path "$BinDir\$alias.exe")) {
        Copy-Item -Path $Exe -Destination "$BinDir\$alias.exe" -Force
    }
}

# `nub pm shim` HARDLINKS %USERPROFILE%\.nub\shims\{npm,npx,…}.exe at the nub
# binary, so the re-extract above left every one of them pinned to the previous
# version's inode. That fails silently — `npm --version` keeps reporting the old
# nub, with no error and no warning — which is worse than any loud breakage.
# `nub upgrade` re-links after its swap and so does the npm postinstall; this
# installer did not, so the irm channel was the one upgrade path that stranded them.
#
# Mirrors refreshShims in npm/nub/postinstall.js: refresh-only (never CREATE a shim
# the user did not opt into via `nub pm shim`), best-effort, and yields to a live
# `nub pm shim` rather than interleaving with it. Independent of NUB_INSTALL_DIR.
#
# Windows resolution, matching resolve_shim_dir() in crates/nub-core/src/pm/shim.rs:
#   1. $env:XDG_DATA_HOME\nub\shims  — an explicitly-set XDG variable wins HERE TOO,
#      the same way pnpm's getDataDir and corepack read theirs above their platform
#      branch, and the same way nub's own cache_dir does
#   2. $env:LOCALAPPDATA\nub\shims   — the Windows default
#
# `%USERPROFILE%\.nub\shims` is the PRE-MOVE location, refreshed only so an install
# that predates the move keeps working until the user's next `nub pm shim` migrates
# it. Missing a live dir is SILENT staleness, so the transitional entry stays until
# the move is old news.
function Update-NubPmShims {
    param([string] $NubExe)

    $roots = @()
    if ($env:XDG_DATA_HOME) { $roots += "$env:XDG_DATA_HOME\nub\shims" }
    if ($env:LOCALAPPDATA)  { $roots += "$env:LOCALAPPDATA\nub\shims" }
    $roots += "$env:USERPROFILE\.nub\shims"

    foreach ($dir in $roots) { Update-NubPmShimsIn -NubExe $NubExe -ShimDir $dir }
}

function Update-NubPmShimsIn {
    param([string] $NubExe, [string] $ShimDir)

    $shimDir = $ShimDir
    # Sibling lockfile, matching ShimLock::acquire's <parent>\<name>.lock — which
    # for a dir path is exactly "<dir>.lock". It must sit beside THIS dir or the
    # protocol stops serializing against a concurrent `nub pm shim`.
    $lock = "$ShimDir.lock"
    if (-not (Test-Path -LiteralPath $shimDir -PathType Container)) { return }

    # shim.rs's lock protocol: create exclusively, steal one whose holder died
    # (mtime older than 30s), and skip entirely while a live `nub pm shim` holds it.
    $handle = $null
    try {
        $handle = [System.IO.File]::Open($lock, 'CreateNew', 'Write')
    } catch {
        $stale = $true  # an unreadable mtime counts as stale, as in postinstall.js
        try {
            $stale = ((Get-Date) - (Get-Item -LiteralPath $lock).LastWriteTime).TotalSeconds -gt 30
        } catch {}
        if (-not $stale) { return }
        try {
            Remove-Item -Force -LiteralPath $lock
            $handle = [System.IO.File]::Open($lock, 'CreateNew', 'Write')
        } catch { return }
    }

    $refreshed = 0
    try {
        foreach ($name in @('npm', 'npx', 'pnpm', 'pnpx', 'yarn', 'yarnpkg')) {
            $target = "$shimDir\$name.exe"
            if (-not (Test-Path -LiteralPath $target)) { continue }
            try {
                # A hardlink costs no disk; a shim dir on another volume cannot be
                # linked, so fall back to a copy. `-Value` rather than `-Target`:
                # Windows PowerShell 5.1 has no -Target on New-Item.
                Remove-Item -Force -LiteralPath $target
                try {
                    New-Item -ItemType HardLink -Path $target -Value $NubExe -Force | Out-Null
                } catch {
                    Copy-Item -LiteralPath $NubExe -Destination $target -Force
                }
                $refreshed++
            } catch {
                # A running shim holds its own file open — degraded, not broken.
            }
        }
    } finally {
        if ($handle) { $handle.Close() }
        Remove-Item -Force -ErrorAction SilentlyContinue -LiteralPath $lock
    }

    if ($refreshed -gt 0) {
        Write-Host "Refreshed $refreshed nub shim(s) in $shimDir"
    }
}
Update-NubPmShims -NubExe $Exe

# Install receipt: marks this dir as a nub self-managed install so `nub upgrade`
# recognizes it as in-place-upgradeable even when NUB_INSTALL_DIR relocated it out
# of the default ~\.nub (cli.rs detect_channel checks for this file).
$Receipt = @'
# This file marks a nub self-managed install so `nub upgrade` can update it in
# place. Created by the nub installer; safe to delete (deleting it disables
# in-place self-update for a non-default install location).
'@
Set-Content -LiteralPath "$InstallDir\.nub-receipt" -Value $Receipt

Write-Host "Installed nub (with nubx and nubr) to $Exe" -ForegroundColor Green

# --- PATH setup ---
# Honor NUB_NO_MODIFY_PATH: skip the User PATH edit and just print the dir to add
# (rustup/uv convention).
$NoModifyPath = "$env:NUB_NO_MODIFY_PATH".ToLowerInvariant()
if ($NoModifyPath -in @("1", "yes", "true", "on")) {
    Write-Host "Add the nub bin path to your PATH:"
    Write-Host "  $BinDir" -ForegroundColor White
    exit 0
} elseif ($NoModifyPath -notin @("", "0", "no", "false", "off")) {
    Write-Error "Invalid NUB_NO_MODIFY_PATH: $env:NUB_NO_MODIFY_PATH (expected 1/yes/true/on or 0/no/false/off)"
    exit 1
}

# Reads the User PATH, or writes it when -Value is given. This exists for the
# installer tests: they set __NUB_INSTALL_TEST_USER_PATH_FILE to a scratch file,
# read and written in place of the registry, so a test run never edits the real
# User PATH. It is not a user setting.
function NubUserPath {
    param([string] $Value)
    $file = $env:__NUB_INSTALL_TEST_USER_PATH_FILE
    $write = $PSBoundParameters.ContainsKey('Value')
    if ($file) {
        if ($write) { [System.IO.File]::WriteAllText($file, $Value); return }
        if (Test-Path -LiteralPath $file) { return ([System.IO.File]::ReadAllText($file)).TrimEnd([char[]]"`r`n") }
        return ""
    }
    if ($write) { [Environment]::SetEnvironmentVariable("Path", $Value, "User"); return }
    return [Environment]::GetEnvironmentVariable("Path", "User")
}

$UserPath = NubUserPath
# Compare against the exact segments rather than a substring match: a custom
# NUB_INSTALL_DIR could be a substring of an unrelated existing entry.
if (($UserPath -split ';') -notcontains $BinDir) {
    NubUserPath -Value "$BinDir;$UserPath"
    $env:Path = "$BinDir;$env:Path"
    Write-Host "Added $BinDir to PATH" -ForegroundColor Green
} else {
    Write-Host "Already in PATH" -ForegroundColor Green
}

Write-Host ""
Write-Host "To get started, open a new terminal and run:" -ForegroundColor Cyan
Write-Host "  nub --version" -ForegroundColor White
