#requires -Version 7.4
# A fresh portable lab on the same local volume as the NTFS control.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Bin,
    [ValidatePattern('^[P-Z]$')][string]$Drive='X',
    [ValidateRange(16,1024)][int]$MiB=128,
    [ValidateRange(32,8192)][int]$Operations=512,
    [ValidateRange(10,1000)][int]$Files=100,
    [string]$CacheBase='D:\Cache'
)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$bin=(Resolve-Path -LiteralPath $Bin).Path
$cli=Join-Path $bin 'adp.exe'
$cacheBase=[IO.Path]::TrimEndingDirectorySeparator((Resolve-Path -LiteralPath $CacheBase).Path)
$root=Join-Path $cacheBase ('adp-work-'+[guid]::NewGuid().ToString('N'))
$volume=$Drive+':\'
if ($env:ADP_HOME -or (Test-Path -LiteralPath $volume)) {throw 'Requires a free test letter and an ordinary session'}
function Invoke-WorkloadPool {
    $body=& $cli --json @args
    $body | ConvertFrom-Json -NoEnumerate
}
function Wait-WorkloadSync {
    $watch=[Diagnostics.Stopwatch]::StartNew()
    do {
        $state=Invoke-WorkloadPool status
        if ($state.conflicts -or $watch.Elapsed.TotalSeconds -gt 180) {throw 'Simulated upload did not finish'}
        if (!$state.pending) {return}
        Start-Sleep -Milliseconds 100
    } while ($true)
}
function Get-WorkloadStats([double[]]$Samples) {
    $v=@($Samples|Sort-Object)
    [ordered]@{
        n=$v.Count
        first_ms=$Samples[0]
        p50_ms=$v[[math]::Ceiling(.50*$v.Count)-1]
        p95_ms=$v[[math]::Ceiling(.95*$v.Count)-1]
        max_ms=$v[-1]
        total_ms=($v|Measure-Object -Sum).Sum
    }
}
function Measure-WorkloadRandom([string]$Path,[bool]$Write) {
    $data=[byte[]]::new(4096)
    $access=if($Write){'ReadWrite'}else{'Read'}
    $f=[IO.FileStream]::new($Path,'Open',$access,'Read',1,[IO.FileOptions]::RandomAccess)
    $timer=[Diagnostics.Stopwatch]::new()
    try {
        $samples=foreach ($offset in $offsets) {
            $timer.Restart()
            $f.Position=$offset
            if ($Write) {$f.Write($change)} else {$f.ReadExactly($data)}
            $timer.Elapsed.TotalMilliseconds
        }
        $timer.Restart()
        if ($Write) {$f.Flush($true)}
        $flush=$timer.Elapsed.TotalMilliseconds
    } finally {$f.Dispose()}
    $stats=Get-WorkloadStats $samples
    if ($Write) {$stats.flush_ms=$flush}
    $stats
}
function Measure-WorkloadSmall([string]$Dir) {
    $watch=[Diagnostics.Stopwatch]::new()
    $null=[IO.Directory]::CreateDirectory($Dir)
    $create=foreach ($i in 1..$Files) {
        $p=Join-Path $Dir "$i.tmp"
        $watch.Restart()
        [IO.File]::WriteAllBytes($p,$change)
        $watch.Elapsed.TotalMilliseconds
    }
    $rename=foreach ($i in 1..$Files) {
        $p=Join-Path $Dir "$i.tmp"
        $q=Join-Path $Dir "$i.bin"
        $watch.Restart()
        [IO.File]::Move($p,$q)
        $watch.Elapsed.TotalMilliseconds
    }
    $verify=foreach ($i in 1..$Files) {
        $p=Join-Path $Dir "$i.bin"
        $watch.Restart()
        $data=[IO.File]::ReadAllBytes($p)
        $watch.Elapsed.TotalMilliseconds
        if (![Linq.Enumerable]::SequenceEqual[byte]($data,$change)) {throw 'Wrong small file content'}
    }
    [ordered]@{create=Get-WorkloadStats $create;rename=Get-WorkloadStats $rename;read=Get-WorkloadStats $verify}
}
function Measure-WorkloadList([string]$Dir) {
    $watch=[Diagnostics.Stopwatch]::new()
    $times=foreach ($i in 1..31) {
        $watch.Restart()
        $count=[IO.Directory]::GetFiles($Dir).Length
        $watch.Elapsed.TotalMilliseconds
        if ($count -ne $Files) {throw 'Wrong directory size'}
    }
    Get-WorkloadStats $times
}
try {
    $null=New-Item -ItemType Directory -Path $root
    $env:ADP_HOME=Join-Path $root 'lab'
    $null=Invoke-WorkloadPool init --drive $Drive --cache (Join-Path $root 'cache') --lab 2
    $s=Invoke-WorkloadPool mount
    if (!$s.demo -or !$s.mounted -or $s.volume -ne $volume) {throw 'Wrong lab volume'}
    $stamp=Get-Content -LiteralPath "$env:ADP_HOME\runtime.json" -Raw|ConvertFrom-Json
    $daemon=Get-Process -Id $stamp.pid
    $cpu=$daemon.CPU
    $rng=[Random]::new(47123)
    $offsets=foreach($i in 1..$Operations){$rng.Next($MiB*256)*4096L}
    $change=[byte[]]::new(4096)
    $rng.NextBytes($change)
    $raw=Join-Path $root 'large.bin'
    $mounted=Join-Path $volume 'large.bin'
    $f=[IO.File]::Create($raw)
    try {
        $chunk=[byte[]]::new(1MB)
        for ($i=0;$i -lt $MiB;$i++) {$rng.NextBytes($chunk); $f.Write($chunk)}
        $f.Flush($true)
    } finally {$f.Dispose()}
    [IO.File]::Copy($raw,$mounted)
    Wait-WorkloadSync
    $null=Invoke-WorkloadPool pin $mounted
    if ((Invoke-WorkloadPool info $mounted).cached -ne $MiB*1MB) {throw 'Pin verification failed'}
    $disk=[ordered]@{}
    $pool=[ordered]@{}
    $disk.read4k=Measure-WorkloadRandom $raw $false
    $pool.read4k=Measure-WorkloadRandom $mounted $false
    $null=Invoke-WorkloadPool release $mounted
    if ((Invoke-WorkloadPool info $mounted).cached -ne 0) {throw 'Wanted an uncached file for partial overwrite'}
    $before=Invoke-WorkloadPool call metrics.snapshot
    $disk.write4k=Measure-WorkloadRandom $raw $true
    $pool.write4k=Measure-WorkloadRandom $mounted $true
    $edit=Invoke-WorkloadPool call metrics.snapshot
    Wait-WorkloadSync
    $after=Invoke-WorkloadPool call metrics.snapshot
    $null=Invoke-WorkloadPool release $mounted
    $hash=(Get-FileHash -LiteralPath $raw).Hash
    if ((Get-FileHash -LiteralPath $mounted).Hash -ne $hash) {throw 'Partial write round trip changed data'}
    $diskDir=Join-Path $root 'batch'
    $poolDir=Join-Path $volume 'batch'
    $disk.small=Measure-WorkloadSmall $diskDir
    $disk.list=Measure-WorkloadList $diskDir
    $null=Invoke-WorkloadPool pool offline
    $pool.small=Measure-WorkloadSmall $poolDir
    $pool.list=Measure-WorkloadList $poolDir
    $queued=(Invoke-WorkloadPool status).pending
    $null=Invoke-WorkloadPool pool online
    $watch=[Diagnostics.Stopwatch]::StartNew()
    do {
        $sending=(Invoke-WorkloadPool status).pending
        if ($watch.Elapsed.TotalSeconds -gt 30) {throw 'Uploads did not start'}
    } while ($sending -eq $queued)
    if ($sending) {$pool.list_sending=Measure-WorkloadList $poolDir}
    $left=(Invoke-WorkloadPool status).pending
    Wait-WorkloadSync
    $stats=Invoke-WorkloadPool call cache.stats
    $health=Invoke-WorkloadPool doctor
    if ($health.integrity -ne 'ok' -or $health.missing_writes.Count) {throw 'Index check failed'}
    $daemon.Refresh()
    [ordered]@{
        daemon=(Get-FileHash -LiteralPath "$bin\adpd.exe").Hash;simulated=$true;MiB=$MiB;sha256=$hash
        operations=$Operations;files=$Files;disk=$disk;pool=$pool;queued=$queued;before_list=$sending;remaining=$left
        modified_bytes=($offsets|Sort-Object -Unique).Count*4096
        fetched_for_edit=$edit.download.bytes-$before.download.bytes
        downloads_for_edit=$edit.download.calls-$before.download.calls
        uploaded_after_edit=$after.remote_upload.bytes-$before.remote_upload.bytes
        peak_rss=$daemon.PeakWorkingSet64;cpu_seconds=$daemon.CPU-$cpu;cache_after=$stats.total
        meters=Invoke-WorkloadPool call metrics.snapshot
    } | ConvertTo-Json -Depth 7
} finally {
    if ($s.demo -and $s.volume -eq $volume) {
        $null=Invoke-WorkloadPool unmount
        $null=Invoke-WorkloadPool call pool.stop
    }
    $env:ADP_HOME=$null
    $timer=[Diagnostics.Stopwatch]::StartNew()
    while ((Test-Path -LiteralPath $volume) -and $timer.Elapsed.TotalSeconds -lt 20){Start-Sleep -Milliseconds 150}
    $actual=(Resolve-Path -LiteralPath $root).Path
    if ($actual -ceq $root -and (Split-Path -Parent $actual) -eq $cacheBase -and (Split-Path -Leaf $actual) -cmatch '^adp-work-[0-9a-f]{32}$' -and !(Test-Path -LiteralPath $volume) -and !(Get-ChildItem -LiteralPath $actual -Force -Recurse -Attributes ReparsePoint)){
        for ($tries=0;$tries -lt 30;$tries++) {
            try {Remove-Item -LiteralPath $actual -Recurse -Force;break} catch [IO.IOException] {if($tries -eq 29){throw}; Start-Sleep -Milliseconds 300}
        }
    }
}
