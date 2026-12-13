#requires -Version 7.4
# Run in an interactive desktop session. Only an isolated two-member lab is used.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Bin,
    [Parameter(Mandatory)][string]$OutputFolder,
    [ValidatePattern('^[P-Z]$')][string]$Drive='W',
    [string]$CacheBase='D:\Cache',
    [switch]$Thumbnails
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
