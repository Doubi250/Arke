#requires -Version 7.4
# Developer-only. Build arke with --features drive-preview and both ADP binaries.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$OutputFolder,
    [string]$Bin,
    [ValidatePattern('^[P-Z]$')][string]$Drive='W',
    [ValidateSet('light','dark','system')][string]$Theme='dark',
    [ValidateRange(75,200)][int]$Scale=100,
    [string]$Language='zh_cn'
)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$volume=$Drive+':\'
if ($env:ADP_HOME -or $env:ARKE_DRIVE_PREVIEW -or (Test-Path -LiteralPath $volume)) {throw 'Use a free letter and a clean session'}
$out=[IO.Path]::GetFullPath($OutputFolder)
$root=Join-Path $out ('preview-'+[guid]::NewGuid().ToString('N'))
$null=New-Item -ItemType Directory -Path $out,"$out\center",$root,"$root\data"
$adp="$root\adp.exe"
$project=(Resolve-Path -LiteralPath "$PSScriptRoot\..\..").Path
$env:ADP_HOME=Join-Path $root 'lab'
$env:ARKE_DRIVE_PREVIEW=$out
function Invoke-LabCall {
    $value=& $adp --json @args
    $value|ConvertFrom-Json -NoEnumerate
}
try {
    if ($Bin) {
        Copy-Item -LiteralPath "$Bin\adp.exe","$Bin\adpd.exe","$Bin\arke.exe" -Destination $root
    } else {
        Copy-Item -LiteralPath "$project\adp\target\debug\adp.exe","$project\adp\target\debug\adpd.exe","$project\target\debug\arke.exe" -Destination $root
    }
    $null=New-Item "$root\portable" -ItemType File
    @{theme=$Theme;ui_scale=$Scale;language=$Language}|ConvertTo-Json|Set-Content "$out\preview-settings.json" -Encoding utf8NoBOM
    Get-FileHash "$root\adp.exe","$root\adpd.exe","$root\arke.exe" | ForEach-Object { $_.Hash.ToLowerInvariant() + '  ' + (Split-Path -Leaf $_.Path) } | Set-Content "$out\SHA256FILES" -Encoding ascii
    $null=Invoke-LabCall init --drive $Drive --lab 2
    $s=Invoke-LabCall mount
    if (!$s.demo -or !$s.mounted -or $s.volume -ne $volume){throw 'Unexpected pool'}
    $null=Invoke-LabCall call account.rename '{"alias":"A","display_alias":"工作"}'
    $null=Invoke-LabCall call account.rename '{"alias":"B","display_alias":"个人"}'
    $folder=Join-Path $volume '云端资料'
    $null=[IO.Directory]::CreateDirectory($folder)
    $null=Invoke-LabCall call transfer.control (@{pool=$s.pool;revision=$s.transfer_policy.revision;paused=$true}|ConvertTo-Json -Compress)
    $items=foreach($i in 1..20){
        $file="季度报告-$i.txt"
        [IO.File]::WriteAllText((Join-Path $folder $file),("Sample data"*$i))
        "/云端资料/$file"
    }
    $attached=Invoke-LabCall call transfer.attach (@{pool=$s.pool;operation='preview-batch';paths=$items[0..11]}|ConvertTo-Json -Compress)
    if ($attached.accepted -ne 12){throw 'Missing grouped tasks'}
    & "$root\arke.exe" --bench startup --bench-out "$out\bench.log" --no-resident $folder 2>> "$out\render.log" | Out-Null
    if ($LASTEXITCODE -or @(Get-ChildItem -LiteralPath "$out\center" -Filter '*.png').Count -lt 9){throw 'Incomplete preview. Check render.log'}
    Write-Host "Captured native pages in $out"
} finally {
    if ($s.demo -and $s.volume -eq $volume) {
        $null=Invoke-LabCall unmount
        $null=Invoke-LabCall call pool.stop
    }
    $env:ARKE_DRIVE_PREVIEW=$null
    $env:ADP_HOME=$null
    $timer=[Diagnostics.Stopwatch]::StartNew()
    while ((Test-Path $volume) -and $timer.Elapsed.TotalSeconds -lt 20){Start-Sleep -Milliseconds 150}
    $actual=(Resolve-Path -LiteralPath $root).Path
    if ($actual -ceq $root -and (Split-Path -Parent $actual) -ceq $out -and (Split-Path -Leaf $actual) -cmatch '^preview-[a-f0-9]{32}$' -and !(Test-Path $volume) -and !(Get-ChildItem -LiteralPath $actual -Force -Recurse -Attributes ReparsePoint)) {
        for ($tries=0;$tries -lt 30;$tries++){
            try {Remove-Item -LiteralPath $actual -Recurse -Force; break} catch [IO.IOException] {if($tries -eq 29){throw}; Start-Sleep -Milliseconds 300}
        }
    }
}
