#requires -Version 7.4
#requires -RunAsAdministrator
# Read-only. Collect after reboot and the first interactive sign-in.
[CmdletBinding()]
param([switch]$Live)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$name=if ($Live) {'ArkeDrivePool'} else {'ArkeDrivePoolLab'}
$root=Join-Path $env:ProgramData $name
$bin=Join-Path $env:ProgramFiles $name
$stamp=Get-Content -LiteralPath "$root\last-start.json" -Raw | ConvertFrom-Json
$svc=Get-CimInstance Win32_Service -Filter "Name='$name'"
if ($svc.StartMode -ne 'Auto' -or $svc.State -ne 'Running' -or $svc.ProcessId -ne $stamp.pid -or
    $svc.StartName -ne "NT SERVICE\$name" -or (Get-Process -Id $stamp.pid).SessionId -ne 0) {throw 'No matching service start'}
$system=Get-CimInstance Win32_OperatingSystem
$boot=[DateTimeOffset]$system.LastBootUpTime
$signIn=Get-WinEvent -FilterHashtable @{
    LogName='Microsoft-Windows-TerminalServices-LocalSessionManager/Operational'
    Id=21
    StartTime=$system.LastBootUpTime
} -Oldest -MaxEvents 1
$interactive=([DateTimeOffset]$signIn.TimeCreated).ToUnixTimeMilliseconds()
if (!$stamp.auto -or !$stamp.mounted -or !$stamp.verified_volume -or (!$Live -and !$stamp.lab_read_write)) {throw 'Missing boot mount or simulated I/O receipt'}
$prior=$env:ADP_HOME
try {
    $env:ADP_HOME=$root
    $s=& "$bin\adp.exe" --json status | ConvertFrom-Json
    if (!$s.mounted -or !$s.service -or $s.demo -eq [bool]$Live) {throw 'Profile does not match the selected service'}
    $vol=Get-CimInstance Win32_LogicalDisk -Filter ("DeviceID='"+$s.volume.Substring(0,2)+"'")
    if ($vol.FileSystem -ne 'ADP' -or $vol.VolumeSerialNumber -ne $s.pool.Substring(0,8)) {throw 'The user session sees another volume'}
    if (!$Live) {
        $data="$((Get-Content -LiteralPath "$root\boot-probe.id" -Raw).Trim()) $($stamp.ready_ms)"
        $matchesReadBack=@(Get-ChildItem -LiteralPath $s.volume -Filter 'boot-*.bin' | Where-Object {[IO.File]::ReadAllText($_.FullName) -ceq $data})
        if ($matchesReadBack.Count -ne 1) {throw 'Simulated startup sample not visible after login'}
    }
} finally {$env:ADP_HOME=$prior}
$preLogin=$stamp.start_ms -ge $boot.ToUnixTimeMilliseconds() -and $stamp.end_ms -lt $interactive
[pscustomobject]@{
    commit=(Get-Content -Raw -LiteralPath "$bin\commit.txt").Trim()
    sha256=(Get-FileHash -LiteralPath "$bin\adpd.exe").Hash
    simulated=$s.demo
    before_login=$preLogin
    mode=$stamp.mode
    ready_after_boot_ms=$stamp.ready_ms-$boot.ToUnixTimeMilliseconds()
    before_first_signin_ms=$interactive-$stamp.end_ms
    mount_latency_ms=$stamp.ready_ms-$stamp.start_ms
    sample_readback=$stamp.lab_read_write
}
if (!$preLogin) {throw 'The observed service was started after login or outside this boot. Do not use a service restart as a boot receipt.'}
