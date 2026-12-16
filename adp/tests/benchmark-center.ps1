#requires -Version 7.4
# Independent desktop/backend versions for protocol checks. No production pool.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Bin,
    [Parameter(Mandatory)][string]$OutputFolder,
    [string]$DesktopBin=$Bin,
    [switch]$TransferIO,
    [switch]$ConcurrentScan,
    [string]$PeerClient,
    [ValidatePattern('^[P-Z]$')][string]$Drive='W'
)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$volume=$Drive+':\'
if ($env:ADP_HOME -or $env:ARKE_BENCH_CLOUD -or $env:ARKE_DRIVE_PREVIEW -or (Test-Path -LiteralPath $volume)) {throw 'Use a free letter and clean test session'}
$out=[IO.Path]::GetFullPath($OutputFolder)
$root=Join-Path $out ('bench-'+[guid]::NewGuid().ToString('N'))
$null=New-Item -ItemType Directory -Path $out,$root,"$root\data"
$adp="$root\adp.exe"
$env:ADP_HOME=Join-Path $root 'lab'
$env:ARKE_BENCH_CLOUD='1'
function Invoke-LabCall {
    $value=& $adp --json @args
    $value|ConvertFrom-Json -NoEnumerate
}
function Measure-CloudWindow([int]$Count) {
    $log="$out\queue-$Count.center.jsonl"
    $from=Invoke-LabCall status
    if (!$from.demo -or $from.pending -ne $Count -or !$from.transfer_policy.paused){throw "Expected $Count pending lab items, got $($from.pending)"}
    if ($Count -eq 882) {
        # Time from *before* each real WinFsp write until the desktop has
        # rendered that count. This includes local save and polling overhead.
        $job=Start-ThreadJob -ArgumentList $log,$folder,$adp,$TransferIO.IsPresent -ScriptBlock {
            param($Log,$Folder,$Adp,$TransferIO)
            $ErrorActionPreference='Stop'
            $t=[Diagnostics.Stopwatch]::StartNew()
            if($TransferIO){
                $PSNativeCommandUseErrorActionPreference=$true
                $sample=Join-Path $Folder 'progress.bin'
                $data=[byte[]]::new(65536)
                $arg=@{path=$sample}|ConvertTo-Json -Compress
                foreach($num in 0..30) {
                    foreach($direction in 'upload','download'){
                        do {
                            if($t.Elapsed.TotalSeconds -gt 100){throw "I/O timeout on $direction $num"}
                            Start-Sleep -Milliseconds 8
                            $last=if(Test-Path -LiteralPath $Log){Get-Content -LiteralPath $Log -Tail 1}
                        } until ($last -eq ('{"io":"'+$direction+'","sample":'+$num+'}'))
                        if($direction -eq 'upload'){
                            [Random]::new(350+$num).NextBytes($data)
                            [IO.File]::WriteAllBytes($sample,$data)
                            $status=& $Adp --json call file.sync $arg|ConvertFrom-Json
                            if($status.state -ne 'clean'){throw 'Upload did not commit'}
                        } else {
                            $null=& $Adp --json call file.release $arg
                            $retrieved=[IO.File]::ReadAllBytes($sample)
                            if(![Linq.Enumerable]::SequenceEqual[byte]($data,$retrieved)){throw 'Cold read mismatch'}
                        }
                    }
                }
            }
            foreach($i in 883..913) {
                do {
                    if($t.Elapsed.TotalSeconds -gt 120){throw "Feedback timeout on $i"}
                    Start-Sleep -Milliseconds 12
                    $last=if(Test-Path -LiteralPath $Log){Get-Content -LiteralPath $Log -Tail 1}
                } until ($last -eq ('{"expect":'+$i+'}'))
                $begin=[datetimeoffset]::UtcNow.ToUnixTimeMilliseconds()
                [IO.File]::WriteAllText((Join-Path $Folder ('part-{0:d5}.txt' -f $i)),"sample $i")
                $begin
            }
        }
    }
    try {
        & "$root\arke.exe" --bench startup --bench-out "$out\queue-$Count.log" --no-resident $folder 2>>"$out\render.log" | Out-Null
        if ($LASTEXITCODE -or !(Test-Path -LiteralPath $log)){throw "Missing $Count sample log"}
        $again=Get-Content -LiteralPath "$env:ADP_HOME\runtime.json" -Raw | ConvertFrom-Json
        if($again.pid -ne $runtime.pid -or $again.pool -cne $runtime.pool -or $daemon.HasExited){throw 'Desktop changed daemons'}
        if (@(Get-Process -Name adpd | Where-Object {$_.Path -eq $daemon.Path}).Count -ne 1){throw 'Unexpected additional lab daemon'}
        $events=@(Get-Content -LiteralPath $log|ConvertFrom-Json)
        if ($Count -eq 882) {
            if (($events|Where-Object name -EQ 'feedback').Count -ne 31){throw 'Missing rendered feedback samples'}
            $stamps=@(Receive-Job -Job $job -Wait -ErrorAction Stop)
            if ($stamps.Count -ne 31){throw 'Missing WinFsp timestamps'}
            $stamps|Set-Content "$out\feedback-ms.txt"
        }
        $events|Where-Object {$_.iteration -gt 0}|ForEach-Object {
            if ($_.name -eq 'feedback'){$_.ms=$_.seen-$stamps[$_.iteration]}
            $_
        }
    } finally {
        if ($job) {Remove-Job -Job $job -Force}
    }
}
try {
    Copy-Item -LiteralPath "$Bin\adp.exe","$Bin\adpd.exe","$DesktopBin\arke.exe" -Destination $root
    $null=New-Item "$root\portable" -ItemType File
    Get-FileHash "$root\adp.exe","$root\adpd.exe","$root\arke.exe" | ForEach-Object { $_.Hash.ToLowerInvariant() + '  ' + (Split-Path -Leaf $_.Path) } | Set-Content "$out\SHA256FILES" -Encoding ascii
    $null=Invoke-LabCall init --drive $Drive --lab 2
    $s=Invoke-LabCall mount
    if (!$s.demo -or !$s.mounted -or $s.volume -ne $volume){throw 'Unexpected pool'}
    $runtime=Get-Content -LiteralPath "$env:ADP_HOME\runtime.json" -Raw | ConvertFrom-Json
    $daemon=Get-Process -Id $runtime.pid
    if (!$runtime.demo -or $runtime.pool -cne $s.pool -or $daemon.Path -ne "$root\adpd.exe"){throw 'Unexpected lab runtime'}
    [pscustomobject]@{pid=$runtime.pid;process=$daemon.StartTime.ToUniversalTime().ToString('o')
       accounts=$s.accounts.Count;capabilities=$s.capabilities;pool=$s.pool;drive=$s.volume} |
       ConvertTo-Json |Set-Content -LiteralPath "$out\runtime-check.json" -Encoding utf8NoBOM
    if ($PeerClient) {
        $peer=& $PeerClient --json call pool.status '{}' | ConvertFrom-Json
        if (!$peer.demo -or $peer.pool -cne $s.pool -or $peer.volume -ne $volume -or
            $peer.accounts.Count -ne 2 -or $peer.capabilities.directory_usage_v1 -ne $s.capabilities.directory_usage_v1) {throw 'Earlier CLI could not identify the daemon'}
        Write-Host 'PASS alternate CLI reads live pool with two accounts'
    }
    $folder=Join-Path $volume 'bench'
    $null=[IO.Directory]::CreateDirectory($folder)
    $null=Invoke-LabCall call file.sync (@{path=$folder}|ConvertTo-Json -Compress)
    $null=Invoke-LabCall call transfer.control (@{pool=$s.pool;revision=$s.transfer_policy.revision;paused=$true}|ConvertTo-Json -Compress)
    if($TransferIO){
        if($s.capabilities.transfer_events -ne 1){throw 'Incompatible service'}
        $env:ARKE_BENCH_TRANSFER_IO='1'
    }
    $samples=foreach($count in 882,10000) {
        $first=if($count -eq 882){1}else{914}
        foreach($i in $first..$count) {
            [IO.File]::WriteAllText((Join-Path $folder ('part-{0:d5}.txt' -f $i)),"sample $i")
        }
        Write-Host "Measuring desktop with $count pending tasks"
        if($ConcurrentScan) {
            . "$PSScriptRoot/scan-load.ps1"
            $during=New-Item -ItemType Directory -Path "$out/load-$count"
            $load=Start-ReportLoad $adp $during.FullName $s.pool
            try{Measure-CloudWindow $count}finally{Stop-ReportLoad $load $during.FullName}
        } else {Measure-CloudWindow $count}
    }
    $limits=@{overview=300;settings=100;filter=200;feedback=1000}
    if($TransferIO){$limits.filter=50; $limits.upload=150; $limits.download=150}
    $stats=foreach ($name in $limits.Keys) {
        $ms=@($samples|Where-Object name -EQ $name|ForEach-Object {[double]$_.ms}|Sort-Object)
        if ($ms.Count -ne 30 -or $ms[0] -lt 0){throw "Incomplete $name measurement"}
        [pscustomobject]@{name=$name;n=30;p50=$ms[14];p95=$ms[28];max=$ms[29];limit=$limits[$name];pass=$ms[28] -le $limits[$name]}
    }
    $stats | Format-Table
    $stats | ConvertTo-Json | Set-Content "$out\summary.json" -Encoding utf8NoBOM
    $probe=Join-Path $volume 'desktop-closed.txt'
    [IO.File]::WriteAllText($probe,'background active')
    if ([IO.File]::ReadAllText($probe) -cne 'background active') {throw 'Daemon unavailable after closing Arke'}
    if ($stats|Where-Object {-not $_.pass}) {throw 'Cloud latency budget exceeded'}
} finally {
    if ($s.demo -and $s.volume -eq $volume) {
        $null=Invoke-LabCall unmount
        $null=Invoke-LabCall call pool.stop
    }
    if($TransferIO){$env:ARKE_BENCH_TRANSFER_IO=$null}
    $env:ARKE_BENCH_CLOUD=$null
    $env:ADP_HOME=$null
    $timer=[Diagnostics.Stopwatch]::StartNew()
    while ((Test-Path $volume) -and $timer.Elapsed.TotalSeconds -lt 20){Start-Sleep -Milliseconds 150}
    $actual=(Resolve-Path -LiteralPath $root).Path
    if ($actual -ceq $root -and (Split-Path -Parent $actual) -ceq $out -and (Split-Path -Leaf $actual) -cmatch '^bench-[a-f0-9]{32}$' -and !(Test-Path $volume) -and !(Get-ChildItem -LiteralPath $actual -Force -Recurse -Attributes ReparsePoint)) {
        for ($tries=0;$tries -lt 30;$tries++){
            try {Remove-Item -LiteralPath $actual -Recurse -Force; break} catch [IO.IOException] {if($tries -eq 29){throw}; Start-Sleep -Milliseconds 300}
        }
    }
}
