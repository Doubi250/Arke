#requires -Version 7.4
# Pair order is desktop then daemon. Every combination gets a fresh profile.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Bin,[Parameter(Mandatory)][string]$LegacyBin,
      [Parameter(Mandatory)][string]$OutputFolder,[ValidatePattern('^[P-Z]$')][string]$Drive='W',
      [ValidateSet('old-old','new-old','old-new','new-new')][string[]]$Pairs=@('old-old','new-old','old-new','new-new'))
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$volume=$Drive+':\'
if ($env:ADP_HOME -or (Test-Path -LiteralPath $volume)) {throw 'Use an available lab letter'}
$out=(New-Item -Path $OutputFolder -ItemType Directory).FullName
$packages=@{new=(Resolve-Path -LiteralPath $Bin).Path;old=(Resolve-Path -LiteralPath $LegacyBin).Path}
$results=@()
foreach ($key in $Pairs) {
    $desktop,$server=$key.Split('-')
    $run=(New-Item -Path (Join-Path $out $key) -ItemType Directory).FullName
    $mix=(New-Item -Path (Join-Path $run 'portable-test') -ItemType Directory).FullName
    $null=New-Item -Path "$mix\portable" -ItemType File
    $hashes=[ordered]@{}
    foreach ($exe in 'arke.exe','adp.exe','adpd.exe') {
        $source=if ($exe -eq 'arke.exe') {$packages[$desktop]} else {$packages[$server]}
        Copy-Item -LiteralPath "$source\$exe" -Destination $mix
        $hashes[$exe]=(Get-FileHash -LiteralPath "$mix\$exe").Hash.ToLowerInvariant()
        if ("$($hashes[$exe])  $exe" -cnotin (Get-Content -LiteralPath "$source\SHA256FILES")) {throw "Unexpected $exe"}
    }
    try {
        Write-Host "Running $key"
        & pwsh -NoProfile -File "$PSScriptRoot/mount.ps1" -Bin $mix -Drive $Drive *> "$run/mount.log"
        if (!(Select-String -LiteralPath "$run/mount.log" -SimpleMatch 'PASS Arke provider discovery')) {throw 'No desktop probes'}
        $opts=@()
        if ($key -eq 'new-new') {$opts=@('-TransferIO')}
        & pwsh -NoProfile -File "$PSScriptRoot/benchmark-center.ps1" -Bin $mix -Drive $Drive -OutputFolder "$run/center" @opts *> "$run/center.log"
        $runtime=Get-Content -LiteralPath "$run/center/runtime-check.json" -Raw|ConvertFrom-Json
        if ($runtime.accounts -ne 2 -or (($runtime.capabilities.bindings_v1 -eq 1) -ne ($server -eq 'new'))) {throw 'Wrong capabilities'}
        $metrics=Get-Content -LiteralPath "$run/center/summary.json" -Raw|ConvertFrom-Json
        if ($metrics.Count -lt 4 -or ($metrics | Where-Object {!$_.pass})){throw 'Window test failed'}
        $results+=[pscustomobject]@{pair=$key;passed=$true;hashes=$hashes;runtime=$runtime;center=$metrics}
        $results|ConvertTo-Json -Depth 7 -AsArray|Set-Content -LiteralPath "$out\summary.json" -Encoding utf8NoBOM
        Write-Host "PASS $key"
    } finally {
        # Only remove the copies we created. Preserve reports from a failed run.
        if (!(Test-Path -LiteralPath $volume)) {
            foreach ($exe in $hashes.Keys) {
                $file=Join-Path $mix $exe
                if ((Get-FileHash -LiteralPath $file).Hash -eq $hashes[$exe]){Remove-Item -LiteralPath $file}
            }
        }
    }
}
