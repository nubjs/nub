# What Microsoft Defender does on this machine: `status`, turn it `on`, or `scan` the programs.
# The runner's image turns it off and excludes the drives.
param([ValidateSet('status', 'on', 'scan')][string]$What = 'status')
$ErrorActionPreference = 'Continue'

if ($env:GITHUB_ACTIONS -ne 'true') { throw 'this changes the settings of the machine, so it only runs in CI' }

function Show-Status {
    $status = Get-MpComputerStatus
    $preference = Get-MpPreference
    "Defender: mode $($status.AMRunningMode), service $($status.AMServiceEnabled), real time $($status.RealTimeProtectionEnabled), on access $($status.OnAccessProtectionEnabled), behavior $($status.BehaviorMonitorEnabled), downloads $($status.IoavProtectionEnabled), signatures $($status.AntivirusSignatureVersion)"
    "Defender: excluded [$($preference.ExclusionPath -join ', ')], cloud $($preference.MAPSReporting), first seen off $($preference.DisableBlockAtFirstSeen)"
}

# The standard test file, which every scanner stops. In two parts, so that this script isn't one.
# The scanner needs a while after it was turned on, so ask for up to $Seconds.
function Test-Scanner([int]$Seconds) {
    $file = Join-Path $env:LOCALAPPDATA 'Temp\probe\scanner-test.com'
    $text = 'X5O!P%@AP[4\PZX54(P^)7CC)7}$' + 'EICAR-STANDARD-ANTIVIRUS-TEST-FILE!$H+H*'
    $since = Get-Date
    do {
        try {
            [IO.File]::WriteAllText($file, $text)
            Start-Sleep 1
            [void][IO.File]::ReadAllText($file)
        } catch {
            return "Defender: the test file was stopped after $([int]((Get-Date) - $since).TotalSeconds) s, so it scans: $($_.Exception.InnerException.Message)"
        }
    } while (((Get-Date) - $since).TotalSeconds -lt $Seconds)
    "Defender: the test file could be read for $Seconds s"
}

if ($What -eq 'on') {
    foreach ($path in (Get-MpPreference).ExclusionPath) { Remove-MpPreference -ExclusionPath $path }
    $off = @{
        DisableRealtimeMonitoring = $false
        DisableBehaviorMonitoring = $false
        DisableIOAVProtection     = $false
        DisableScriptScanning     = $false
        DisableArchiveScanning    = $false
        DisableBlockAtFirstSeen   = $false
        MAPSReporting             = 2
    }
    foreach ($name in $off.Keys) {
        $one = @{ $name = $off[$name] }
        try { Set-MpPreference @one -ErrorAction Stop } catch { "Defender: $name stays, $_" }
    }
    for ($i = 0; $i -lt 60 -and -not (Get-MpComputerStatus).RealTimeProtectionEnabled; $i++) { Start-Sleep 1 }
    Show-Status
    Test-Scanner 180
    exit 0
}

Show-Status
if ($What -eq 'scan') {
    Test-Scanner 5
    $scanner = Get-ChildItem "$env:ProgramData\Microsoft\Windows Defender\Platform\*\MpCmdRun.exe" -ErrorAction SilentlyContinue |
        Select-Object -Last 1 -ExpandProperty FullName
    if (-not $scanner) { $scanner = "$env:ProgramFiles\Windows Defender\MpCmdRun.exe" }
    foreach ($name in 'cli-before.exe', 'cli-unpacks.exe', 'cli-one-file.exe') {
        $file = Join-Path $env:LOCALAPPDATA "Temp\probe\programs\$name"
        $times = 1..5 | ForEach-Object {
            $copy = Join-Path $env:LOCALAPPDATA "Temp\probe\scan-$_-$name"
            Copy-Item $file $copy
            (Measure-Command { & $scanner -Scan -ScanType 3 -File $copy -DisableRemediation | Out-Null }).TotalMilliseconds
            Remove-Item $copy
        }
        "scan of ${name}: $(($times | ForEach-Object { [math]::Round($_) }) -join ', ') ms"
    }
}
