#requires -Version 7.4
# Verify a closed v2 -> v3 migration against the previously distributed CLI.
# Use a new lab profile throughout. The old daemon never sees a v3 index.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Bin,[Parameter(Mandatory)][string]$LegacyBin,
      [Parameter(Mandatory)][string]$OutputFolder,[ValidatePattern('^[D-Z]$')][string]$Drive='W')
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
. "$PSScriptRoot\..\scripts\Index-Upgrade.ps1"
$volume=$Drive+':\'
if ($env:ADP_HOME -or (Test-Path -LiteralPath $volume)) {throw 'Choose an unused lab letter'}
$out=(New-Item -ItemType Directory -Path $OutputFolder).FullName
$old=(Resolve-Path -LiteralPath "$LegacyBin/adp.exe").Path
$new=(Resolve-Path -LiteralPath "$Bin/adp.exe").Path
$state=Join-Path $out 'lab'
$env:ADP_HOME=$state
$before=$env:LOCALAPPDATA
$env:LOCALAPPDATA=Join-Path $out 'user'
$active=$null
$sample=[IO.Path]::Combine($volume,'replay.bin')
function Invoke-UpgradeLab {
    $result=& $cli --json @args
    $result | ConvertFrom-Json -NoEnumerate
}
function Start-UpgradeLab {
    $s=Invoke-UpgradeLab mount
    if (!$s.demo -or $s.service -or !$s.mounted -or $s.pool -ne $pool -or $s.volume -ne $volume) {throw 'Unexpected test daemon'}
    $r=Get-Content -LiteralPath "$state\runtime.json" -Raw|ConvertFrom-Json
    $script:active=Get-Process -Id $r.pid
    if ($script:active.Path -ne (Join-Path (Split-Path $cli) 'adpd.exe')) {throw 'Unexpected backend path'}
}
function Stop-UpgradeLab {
    $null=Invoke-UpgradeLab unmount
    $null=Invoke-UpgradeLab call pool.stop
    if (!$script:active.WaitForExit(45000)) {throw 'Test daemon still running'}
    $script:active=$null
}
function Confirm-UpgradeContent([string]$Expected) {
    $end=[datetime]::UtcNow.AddSeconds(45)
    while ((Invoke-UpgradeLab status).pending) {
        if ([datetime]::UtcNow -gt $end) {throw 'Lab uploads did not finish'}
        Start-Sleep -Milliseconds 150
    }
    $health=Invoke-UpgradeLab doctor
    if ($health.integrity -ne 'ok' -or $health.missing_writes.Count -or [IO.File]::ReadAllText($sample) -cne $Expected) {throw 'Test data changed'}
    (Get-FileHash -LiteralPath $sample).Hash
}
try {
    $cli=$old
    $pool=(Invoke-UpgradeLab init --lab 2 --drive $Drive).pool
    Start-UpgradeLab
    [IO.File]::WriteAllText($sample,'verified previous generation')
    $a=Confirm-UpgradeContent 'verified previous generation'
    Stop-UpgradeLab
    $legacy=Get-AdpIndexFormat $new $state
    if ($legacy.schema -ne 2 -or $legacy.maximum -ne 3) {throw 'Use the last v2 release and a v3 candidate'}
    $snapshot=New-Item -ItemType Directory -Path "$out\preflight"
    $point=Save-AdpClosedIndex $state $snapshot.FullName
    # Simulate an incomplete replacement before the engine admits recovery.
    [IO.File]::WriteAllBytes("$state\metadata\pool.db",[byte[]](1,3,5,7))
    Restore-AdpClosedIndex $state $snapshot.FullName $point
    if ((Get-FileHash -LiteralPath "$state\metadata\pool.db").Hash -ne $point.files['pool.db'] -or
        (Get-Item -LiteralPath "$snapshot\attempt\pool.db").Length -ne 4) {throw 'Rollback snapshot mismatch'}
    Start-UpgradeLab
    if ((Confirm-UpgradeContent 'verified previous generation') -ne $a) {throw 'Old content missing after rollback'}
    Stop-UpgradeLab
    $snapshot=New-Item -ItemType Directory -Path "$out\active"
    $point=Save-AdpClosedIndex $state $snapshot.FullName
    $cli=$new
    Start-UpgradeLab
    if ((Confirm-UpgradeContent 'verified previous generation') -ne $a) {throw 'Old content missing after upgrade'}
    [IO.File]::WriteAllText($sample,'new confirmed generation')
    $b=Confirm-UpgradeContent 'new confirmed generation'
    Stop-UpgradeLab
    $current=Get-AdpIndexFormat $new $state
    if ($current.schema -ne 3 -or $b -eq $a) {throw 'Format or content did not advance'}
    $rejected=$false
    try {Restore-AdpClosedIndex $state $snapshot.FullName $point}
    catch {
        if ($_.Exception.Message -notlike 'Recovery or writes may have started*') {throw}
        $rejected=$true
    }
    if (!$rejected -or (Test-Path -LiteralPath "$snapshot\attempt")) {throw 'Unsafe rollback was allowed'}
    1..2 | ForEach-Object {
        Start-UpgradeLab
        if ((Confirm-UpgradeContent 'new confirmed generation') -ne $b) {throw 'Lost new write'}
        Stop-UpgradeLab
    }
    $count=@(Get-ChildItem -LiteralPath "$state\metadata" -Filter 'before-v3-*.db').Count
    if ($count -ne 1) {throw 'Migration replayed'}
    $report=[ordered]@{passed=$true;legacy=$legacy.schema;current=$current.schema;before=$a;after=$b;
        restarts=2;preflightRollback=$true;afterWriteRefused=$rejected;upgrades=$count;
        oldCli=(Get-FileHash -LiteralPath $old).Hash;newCli=(Get-FileHash -LiteralPath $new).Hash}
    $report|ConvertTo-Json|Set-Content -LiteralPath "$out\summary.json" -Encoding utf8NoBOM
    $report|ConvertTo-Json
} finally {
    try {if ($active -and !$active.HasExited){Stop-UpgradeLab}}
    finally {$env:ADP_HOME=$null;$env:LOCALAPPDATA=$before}
}
