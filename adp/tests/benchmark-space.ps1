#requires -Version 7.4
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Bin,
    [Parameter(Mandatory)][string]$CacheBase,
    [Parameter(Mandatory)][string]$RemoteBase,
    [Parameter(Mandatory)][string]$OutputFolder,
    [ValidatePattern('^[P-Z]$')][string]$Drive='W',
    [ValidateSet(1,10,30)][int]$GiB=1,
    [switch]$Baseline
)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$volume=$Drive+':\'
if ($env:ADP_HOME -or (Test-Path -LiteralPath $volume)) {throw 'An unused test letter and clean environment are required'}
$cli=(Resolve-Path -LiteralPath "$Bin/adp.exe").Path
$cacheRoot=(Resolve-Path -LiteralPath $CacheBase).Path
$remoteRoot=(Resolve-Path -LiteralPath $RemoteBase).Path
if ([IO.Path]::GetPathRoot($cacheRoot) -eq [IO.Path]::GetPathRoot($remoteRoot)){throw 'Use separate volumes'}
$bytes=[long]$GiB*1GB
foreach($root in $cacheRoot,$remoteRoot){
    $free=[IO.DriveInfo]::new([IO.Path]::GetPathRoot($root)).AvailableFreeSpace
    if($free -lt $bytes*3+2GB){throw "Insufficient test space under $root"}
}
Add-Type -Path "$PSScriptRoot/AllocationMeter.cs"
$out=(New-Item -ItemType Directory -Path $OutputFolder).FullName
$id="adp-space-"+[guid]::NewGuid().ToString('N')
$client=(New-Item -ItemType Directory -Path (Join-Path $cacheRoot $id)).FullName
$test=(New-Item -ItemType Directory -Path (Join-Path $remoteRoot $id)).FullName
$env:ADP_HOME=Join-Path $test 'lab'
function Invoke-SpaceLab {
    $response=& $cli --json @args
    $response|ConvertFrom-Json -NoEnumerate
}
function Stop-SpaceLab {
    $runtime=Get-Content -LiteralPath "$env:ADP_HOME/runtime.json" -Raw|ConvertFrom-Json
    if(!$runtime.demo -or $runtime.pool -ne $s.pool -or $runtime.service){throw 'Unexpected daemon'}
    $daemon=Get-Process -Id $runtime.pid
    $null=Invoke-SpaceLab unmount
    $null=Invoke-SpaceLab call pool.stop
    if(!$daemon.WaitForExit(30000)){throw 'Daemon has not released the lab'}
    $timer=[Diagnostics.Stopwatch]::StartNew()
    while((Test-Path -LiteralPath $volume) -or (Test-Path -LiteralPath "$env:ADP_HOME/runtime.json")){
        if ($timer.Elapsed.TotalSeconds -gt 30){throw 'Test pool has not stopped'}
        Start-Sleep -Milliseconds 120
    }
}
function Test-SpaceReadback {
    $begin=[Diagnostics.Stopwatch]::StartNew()
    $digest=(Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash
    if($digest -cne $hash){throw 'Readback digest mismatch'}
    [AllocationMeter]::CheckRanges($file,$bytes)
    $traffic=Invoke-SpaceLab call metrics.snapshot
    if ($traffic.download.bytes -ne 0){throw 'Cache miss during offline read'}
    [pscustomobject]@{sha256=$digest;ranges=128;downloadBytes=$traffic.download.bytes;elapsed=$begin.Elapsed.TotalSeconds}
}
try {
    $null=Invoke-SpaceLab init --lab 2 --drive $Drive
    $s=Invoke-SpaceLab mount
    if(!$s.demo -or !$s.mounted -or $s.volume -ne $volume){throw 'Unexpected pool'}
    $poolId=$s.pool
    $moved=Invoke-SpaceLab cache move $client
    if($moved.cache -ne (Join-Path $client $s.pool)){throw 'Wrong cache volume'}
    $null=Invoke-SpaceLab pool offline
    $file=Join-Path $volume "bench-$GiB.bin"
    $meter=[AllocationMeter]::new($client,$env:ADP_HOME,"$out/allocation.csv")
    try {
        $begin=[Diagnostics.Stopwatch]::StartNew()
        $hash=$meter.Write($file,$bytes)
        $writeSec=$begin.Elapsed.TotalSeconds
        $meter.Phase='sync'
        $null=Invoke-SpaceLab pool online
        do {
            $st=Invoke-SpaceLab info $file
            if($st.state -in 'failed','retry','blocked','conflict' -or $begin.Elapsed.TotalSeconds -gt 1800){throw "Upload failed $($st.state) $($st.message)"}
            if($st.state -eq 'clean'){break}
            Start-Sleep -Milliseconds 150
        } while($true)
        $confirmSec=$begin.Elapsed.TotalSeconds
        $meter.Phase='verified'
        $meter.Capture()
        $stats=Invoke-SpaceLab cache stats
        $timing=Invoke-SpaceLab call metrics.snapshot
        if($st.cached -ne $bytes -or $stats.dirty -or $stats.staging -or $stats.clean -ne $bytes){throw 'Cache accounting mismatch'}
        $null=Invoke-SpaceLab pool offline
        $meter.Phase='offline-read'
        $first=Test-SpaceReadback
        $meter.Capture()
    } finally {$meter.Dispose()}
    Stop-SpaceLab
    $s=Invoke-SpaceLab mount
    if(!$s.demo -or !$s.mounted -or $s.volume -ne $volume -or $s.pool -ne $poolId){throw 'Unexpected restart'}
    $null=Invoke-SpaceLab pool offline
    $again=Test-SpaceReadback
    $ratio=$meter.Peak/$bytes
    $pass=$ratio -le 1.10 -and $timing.takeover.bytes -eq $bytes -and $timing.snapshot_copy.bytes -eq 0 -and $timing.cache_write.bytes -eq 0
    $record=[pscustomobject]@{
        bytes=$bytes;peakAllocated=$meter.Peak;ratio=$ratio;samples=$meter.Count
        writeSec=$writeSec;confirmSec=$confirmSec;metrics=$timing;cache=$stats
        readback=$first;restart=$again;pass=$pass;baseline=[bool]$Baseline
        daemon=(Get-FileHash -LiteralPath "$Bin/adpd.exe").Hash
    }
    $record|ConvertTo-Json -Depth 8|Set-Content -LiteralPath "$out/summary.json"
    $record|Select-Object bytes,peakAllocated,ratio,samples,writeSec,confirmSec,pass|Format-List
    if(!$pass -and !$Baseline){throw 'Closed upload space/duplication budget exceeded'}
} finally {
    if($s.demo -and $s.volume -eq $volume -and (Test-Path "$env:ADP_HOME/runtime.json")){Stop-SpaceLab}
    if(Test-Path -LiteralPath "$env:ADP_HOME/daemon.log"){
        Copy-Item -LiteralPath "$env:ADP_HOME/daemon.log" -Destination "$out/daemon.log"
    }
    $env:ADP_HOME=$null
    foreach($entry in @(@($client,$cacheRoot),@($test,$remoteRoot))){
        $actual=(Resolve-Path -LiteralPath $entry[0]).Path
        if ($actual -ceq (Join-Path $entry[1] $id) -and $id -cmatch '^adp-space-[a-f0-9]{32}$' -and
            !(Test-Path $volume) -and !(Get-ChildItem -LiteralPath $actual -Force -Recurse -Attributes ReparsePoint)){
            Remove-Item -LiteralPath $actual -Recurse -Force
        }
    }
}
