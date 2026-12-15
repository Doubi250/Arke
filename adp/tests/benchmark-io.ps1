#requires -Version 7.4
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Bin,[string]$Drive='W',[ValidateRange(1,9)][int]$Trials=5,[ValidateRange(16,2048)][int]$MiB=256,[switch]$Network,[switch]$HotOnly,[switch]$Sequential,[switch]$Pinned,[switch]$Online,[string]$CacheBase='D:\Cache')
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$cli=(Resolve-Path -LiteralPath (Join-Path $Bin 'adp.exe')).Path
if($HotOnly){$Pinned=$true}
$options=if($Sequential){[IO.FileOptions]::SequentialScan}else{[IO.FileOptions]::None}
$cacheBase=[IO.Path]::GetFullPath($cacheBase)
$root="$cacheBase\adp-local-benchmark-$([guid]::NewGuid().ToString('N'))"
$volume=$Drive+':\'
if($Drive -notmatch '^[P-Z]$' -or (Test-Path $volume) -or $env:ADP_HOME) {throw 'Requires an unused test letter and an ordinary session'}
$null=New-Item -Path $root -ItemType Directory
$env:ADP_HOME=Join-Path $root 'lab'
$chunk=[byte[]]::new(1MB)
[Security.Cryptography.RandomNumberGenerator]::Fill($chunk)
$sample=[byte[]]::new(1MB)
function Invoke-BenchAdp {
    $result=& $cli --json @args
    if ($LASTEXITCODE) { throw 'Failed to run ADP' }
    $result | ConvertFrom-Json -NoEnumerate
}
function Measure-DiskSample([string]$File,[int]$pass,[string]$kind) {
    $sw=[Diagnostics.Stopwatch]::StartNew()
    $writeTime=$beforeFlush=$writeFirst=$null
    if (!$HotOnly -or $pass -eq 0) {
        $f=[IO.FileStream]::new($File,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::Read,1,$options)
        try {
            for ($i=0;$i -lt $MiB;$i++) {[BitConverter]::GetBytes([int]$i).CopyTo($chunk,0); $f.Write($chunk,0,$chunk.Length);if(!$i){$writeFirst=$sw.Elapsed.TotalMilliseconds}}
            $beforeFlush=$sw.Elapsed.TotalSeconds
            $f.Flush($true)
        } finally {$f.Dispose()}
        $writeTime=$sw.Elapsed.TotalSeconds
        if ($kind -eq 'pool' -and $Pinned) {
            $null=Invoke-BenchAdp pool online
            $timer=[Diagnostics.Stopwatch]::StartNew()
            while ((Invoke-BenchAdp status).pending -gt 0) {
                if ($timer.Elapsed.TotalSeconds -gt 120){throw 'Wait for lab upload failed'}
                Start-Sleep -Milliseconds 200
            }
            $null=Invoke-BenchAdp pin $File
            $record=Invoke-BenchAdp info $File
            if ($record.state -ne 'clean' -or $record.cached -ne $MiB*1MB){throw 'Pin verification failed'}
            if (!$Online){$null=Invoke-BenchAdp pool offline}
        }
    }
    $downloadCount=if($kind -eq 'pool'){(Invoke-BenchAdp call metrics.snapshot).download.calls}
    $firstRead=0
    foreach ($phase in 1,2) {
        $sw.Restart()
        $f=[IO.FileStream]::new($File,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::Read,1,$options)
        try {for ($i=0;$i -lt $MiB;$i++) {$f.ReadExactly($sample,0,$sample.Length);if(!$i){$readFirst=$sw.Elapsed.TotalMilliseconds}}} finally {$f.Dispose()}
        $readTime=$sw.Elapsed.TotalSeconds
        if ($phase -eq 1) {$firstRead=$readTime}
    }
    $meters=if ($kind -eq 'pool') {Invoke-BenchAdp call metrics.snapshot}
    if ($meters -and $meters.download.calls -ne $downloadCount){throw 'Unexpected download during local read'}
    [pscustomobject]@{pass=$pass;type=$kind;size=$MiB;beforeFlush=$beforeFlush;flushSec=$writeTime-$beforeFlush;firstSec=$firstRead;firstMiBReadMs=$readFirst;firstMiBWriteMs=$writeFirst;readSec=$readTime;writeSec=$writeTime;meters=$meters;write=$(if ($writeTime){[math]::Round($MiB/$writeTime,2)});read=[math]::Round($MiB/$readTime,2);hash=(Get-FileHash -LiteralPath $File -Algorithm SHA256).Hash}
}
try {
    $null=Invoke-BenchAdp init --drive $Drive --lab 2
    $s=Invoke-BenchAdp mount
    if (!$s.demo -or $s.volume -ne $volume){throw 'wrong volume'}
    if($Network -and $s.PSObject.Properties['mounted']) {$null=Invoke-BenchAdp call settings.apply '{"patch":{"mount_type":"network"}}'}
    if (!$Online){$null=Invoke-BenchAdp pool offline}
    $samples=foreach ($i in 0..$Trials) {
        $slot=if($HotOnly){0}else{$i}
        $baseFile=Join-Path $root "raw-$slot.bin"
        $poolFile=Join-Path $volume "lab-$slot.bin"
        $prior=Invoke-BenchAdp call metrics.snapshot
        if ($i%2 -eq 0) {
            $pool=Measure-DiskSample $poolFile $i 'pool'
            $raw=Measure-DiskSample $baseFile $i 'disk'
        } else {
            $raw=Measure-DiskSample $baseFile $i 'disk'
            $pool=Measure-DiskSample $poolFile $i 'pool'
        }
        if ($pool.hash -ne $raw.hash) {throw "data mismatch $i"}
        $counters=[ordered]@{}
        foreach ($m in $pool.meters.PSObject.Properties.Name) {
            $counters[$m]=[pscustomobject]@{calls=($pool.meters.$m.calls-$prior.$m.calls);bytes=($pool.meters.$m.bytes-$prior.$m.bytes);ms=[math]::Round(($pool.meters.$m.ns-$prior.$m.ns)/1e6,3)}
        }
        if (!$Pinned -and $counters.download.calls -ne 0) {throw 'Unexpected download during local profiling'}
        [pscustomobject]@{timings=$counters;diskReadMs=$raw.firstMiBReadMs;poolReadMs=$pool.firstMiBReadMs;diskWriteMs=$raw.firstMiBWriteMs;poolWriteMs=$pool.firstMiBWriteMs;diskReadSec=$raw.readSec;poolReadSec=$pool.readSec;diskWriteSec=$raw.writeSec;poolWriteSec=$pool.writeSec;diskFlush=$raw.flushSec;poolFlush=$pool.flushSec;diskFirst=$raw.firstSec;poolFirst=$pool.firstSec;trial=$i;warmup=$i -eq 0;mib=$MiB;diskW=$raw.write;diskR=$raw.read;poolW=$pool.write;poolR=$pool.read;T1=[math]::Round($pool.read/$raw.read,4);T2=$(if ($raw.write){[math]::Round($pool.write/$raw.write,4)});sha256=$pool.hash}
    }
    [pscustomobject]@{at=[datetimeoffset]::Now;binary=(Get-FileHash -LiteralPath $cli).Hash;drive_type=[IO.DriveInfo]::new($volume).DriveType.ToString();mode=$(if($Pinned){'pinned blocks'}else{'staged files'});daemon=(Get-FileHash (Join-Path $Bin "adpd.exe")).Hash;hot_only=[bool]$HotOnly;file_options=$options.ToString();pinned=[bool]$Pinned;online=[bool]$Online;samples=$samples} | ConvertTo-Json -Depth 7
} finally {
    if($s -and $s.demo -and $s.volume -eq $volume){
        $null=Invoke-BenchAdp unmount
        if($s.PSObject.Properties['mounted']){$null=Invoke-BenchAdp call pool.stop}
    }
    $env:ADP_HOME=$null
    $timer=[Diagnostics.Stopwatch]::StartNew()
    while ((Test-Path $volume) -and $timer.Elapsed.TotalSeconds -lt 20) { Start-Sleep -Milliseconds 100 }
    $actual=(Resolve-Path -LiteralPath $root).Path
    if ($actual -ceq $root -and (Split-Path -Parent $actual) -eq $cacheBase -and (Split-Path -Leaf $actual) -cmatch '^adp-local-benchmark-[0-9a-f]{32}$' -and !(Test-Path $volume) -and !(Get-ChildItem -LiteralPath $actual -Force -Recurse -Attributes ReparsePoint)){
        for($tries=0;$tries -lt 30;$tries++){
            try { Remove-Item -LiteralPath $actual -Recurse -Force;break } catch [IO.IOException] {if($tries -eq 29){throw}; Start-Sleep -Milliseconds 300}
        }
    }
}
