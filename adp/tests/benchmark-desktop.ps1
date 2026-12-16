#requires -Version 7.4
# Run in an interactive desktop session. Only an isolated two-member lab is used.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Bin,
    [Parameter(Mandatory)][string]$OutputFolder,
    [ValidatePattern('^[P-Z]$')][string]$Drive='W',
    [string]$CacheBase='D:\Cache',
    [switch]$Thumbnails,
    [switch]$RefreshBudget
)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$bin=(Resolve-Path -LiteralPath $Bin).Path
$adp=Join-Path $bin 'adp.exe'
$arke=Join-Path $bin 'arke.exe'
$volume=$Drive+':\'
if ($env:ADP_HOME -or $env:ARKE_DRIVE_PREVIEW -or (Test-Path -LiteralPath $volume)) {throw 'Use an ordinary session and free drive letter'}
$cacheBase=[IO.Path]::GetFullPath($CacheBase)
$root=Join-Path $cacheBase ('adp-desktop-'+[guid]::NewGuid().ToString('N'))
$out=[IO.Path]::GetFullPath($OutputFolder)
$null=New-Item -ItemType Directory -Path $root,$out
$env:ADP_HOME=Join-Path $root 'lab'
function Invoke-BenchmarkPool {
    $json=& $adp --json @args
    if ($LASTEXITCODE) {throw 'Drive benchmark API failed'}
    $json | ConvertFrom-Json -NoEnumerate
}
function Measure-DesktopListing([string]$Folder,[string]$Kind,[int]$Count,[string]$Mode) {
    $log=Join-Path $out "$Kind-$Count-$Mode.log"
    & $arke --no-resident --bench $Mode --bench-out $log $Folder 2>>"$out\render.log" | Out-Null
    if ($LASTEXITCODE -or !(Test-Path -LiteralPath $log)){throw "Arke did not report $Kind $Mode"}
    $lines=Get-Content -LiteralPath $log
    if ("entries: $Count" -notin $lines) {throw "Unexpected entry count in $log"}
    if ($Mode -eq 'relist' -and !($lines -match '^refresh_ms: n=30 ')){throw 'Incomplete relist test'}
    if ($Kind -like 'images-*' -and !($lines -match '^first_thumbnail_ms: \d+')) {throw "No visible image thumbnail in $log"}
    $lines | Where-Object { $_ -match '^(entries|refresh_ms|first_listing_ms|first_thumbnail_ms|list_total_ms|scroll_frames|scroll_frames_over_33ms):' }
}
try {
    $null=Invoke-BenchmarkPool init --drive $Drive --lab 2
    $s=Invoke-BenchmarkPool mount
    if (!$s.demo -or !$s.mounted -or $s.volume -ne $volume){throw 'Expected dedicated test volume'}
    $null=Invoke-BenchmarkPool pool offline
    $fixture=Invoke-BenchmarkPool call lab.fixture
    if ($fixture.entries -ne 10100){throw 'wrong dataset'}
    $info=& $arke --drive-pool | ConvertFrom-Json
    if ($info.drive -ne $Drive -or $info.places.Count -ne 1) {throw 'Desktop application did not discover this volume'}
    $prior=Invoke-BenchmarkPool call metrics.snapshot
    foreach ($n in 100,10000) {
        $physical=Join-Path $root "bench-$n"
        $pool=Join-Path $volume "bench-$n"
        $null=[IO.Directory]::CreateDirectory($physical)
        $bytes=[byte[]]::new(0)
        for ($i=0;$i -lt $n;$i++){[IO.File]::WriteAllBytes(("$physical\file-{0:D5}.txt" -f $i),$bytes)}
        if ($RefreshBudget -and $n -eq 10000) {
            . "$PSScriptRoot/scan-load.ps1"
            foreach ($phase in 'quiet','concurrent') {
                $load=if($phase -eq 'concurrent'){Start-ReportLoad $adp $out $s.pool}
                try {
                    $samples=@{disk=@();pool=@()}
                    foreach($round in 1..4){
                        $order=if ($round%2){'disk','pool'}else{'pool','disk'}
                        foreach ($side in $order) {
                            $path=if($side -eq 'disk'){$physical}else{$pool}
                            $key="$phase-$round-$side"
                            Measure-DesktopListing $path $key $n 'relist'
                            $line=Get-Content -LiteralPath "$out/$key-$n-relist.log" | Where-Object { $_ -like 'refresh_samples: *' }
                            $samples[$side]+=($line.Substring(17)|ConvertFrom-Json)
                        }
                    }
                    if($samples.disk.Count -ne 120 -or $samples.pool.Count -ne 120){throw 'Incomplete raw refresh samples'}
                    $local=($samples.disk|Sort-Object)[113]
                    $cloud=($samples.pool|Sort-Object)[113]
                    [ordered]@{phase=$phase;n=120;local_ms=$local;pool_ms=$cloud;extra_ms=$cloud-$local;pass=($cloud-$local -le 20);samples=$samples} |
                        ConvertTo-Json -Depth 6 | Set-Content "$out/$phase-refresh.json" -Encoding utf8NoBOM
                } finally {if($load){Stop-ReportLoad $load $out}}
            }
        }
        foreach ($mode in 'relist','scroll','scroll-grid') {
            Write-Host "Physical disk, $n entries, $mode"
            Measure-DesktopListing $physical 'disk' $n $mode
            Write-Host "Virtual disk, $n entries, $mode"
            Measure-DesktopListing $pool 'pool' $n $mode
        }
    }
    if ($Thumbnails) {
        # Keep the staged images local. This measures visible grid tiles without any provider traffic.
        $bytes=[IO.File]::ReadAllBytes((Resolve-Path -LiteralPath "$PSScriptRoot\..\..\crates\app\assets\brand\arke-96.png").Path)
        $count=640
        $physical=Join-Path $root 'images'
        $pool=Join-Path $volume 'images'
        foreach ($dir in $physical,$pool) {
            $null=[IO.Directory]::CreateDirectory($dir)
            for ($i=0;$i -lt $count;$i++){[IO.File]::WriteAllBytes(("$dir\picture-{0:D4}.png" -f $i),$bytes)}
        }
        Write-Host "Physical disk, $count images, scroll-grid"
        Measure-DesktopListing $physical 'images-disk' $count 'scroll-grid'
        Write-Host "Virtual disk, $count staged images, scroll-grid"
        Measure-DesktopListing $pool 'images-pool' $count 'scroll-grid'
    }
    $after=Invoke-BenchmarkPool call metrics.snapshot
    if ($after.download.calls -ne $prior.download.calls){throw 'Listing should not download originals'}
    [ordered]@{at=[datetimeoffset]::Now;entries=$fixture.entries;images=if($Thumbnails){$count}else{0};exe=(Get-FileHash $arke).Hash;daemon=(Get-FileHash "$bin\adpd.exe").Hash;meters=$after} |
        ConvertTo-Json -Depth 6 | Set-Content -LiteralPath "$out\run.json" -Encoding UTF8
    if ($RefreshBudget) {
        foreach($phase in 'quiet','concurrent'){
            $report=Get-Content -LiteralPath "$out/$phase-refresh.json" -Raw|ConvertFrom-Json
            if (!$report.pass) {throw "$phase 10k refresh P95 delta $($report.extra_ms) ms exceeded 20 ms"}
        }
    }
} finally {
    if ($s.demo -and $s.volume -eq $volume){
        $null=Invoke-BenchmarkPool unmount
        $null=Invoke-BenchmarkPool call pool.stop
    }
    $env:ADP_HOME=$null
    $timer=[Diagnostics.Stopwatch]::StartNew()
    while ((Test-Path $volume) -and $timer.Elapsed.TotalSeconds -lt 20){Start-Sleep -Milliseconds 150}
    $actual=(Resolve-Path -LiteralPath $root).Path
    if($actual -ceq $root -and (Split-Path -Parent $actual) -eq $cacheBase -and (Split-Path -Leaf $actual) -cmatch '^adp-desktop-[0-9a-f]{32}$' -and !(Test-Path $volume) -and !(Get-ChildItem -LiteralPath $actual -Force -Recurse -Attributes ReparsePoint)){
        for($tries=0;$tries -lt 30;$tries++){
            try {Remove-Item -LiteralPath $actual -Recurse -Force; break} catch [IO.IOException] {if($tries -eq 29){throw}; Start-Sleep -Milliseconds 300}
        }
    }
}
