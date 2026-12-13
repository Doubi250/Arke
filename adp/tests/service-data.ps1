#requires -Version 7.4
[CmdletBinding()]param([Parameter(Mandatory)][string]$Bin)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$cli=Join-Path $Bin adp.exe
function Invoke-ServiceAdp {
    $response= & $cli --json @args
    if ($LASTEXITCODE) {throw 'ADP command failed'}
    $response|ConvertFrom-Json -NoEnumerate
}
$pool=Invoke-ServiceAdp status
if (!$pool.demo -or !$pool.service -or !$pool.mounted) {throw 'Expected a service lab'}
$root=Join-Path ([IO.Path]::GetTempPath()) ('adp-data-'+[guid]::NewGuid().ToString('N'))
$null=New-Item -ItemType Directory -Path "$root\test-project"
$sample=Join-Path $root 'test-project\报告.txt'
$output=Join-Path $root 'output.txt'
$file=Join-Path $pool.volume ('sample-'+[guid]::NewGuid()+'.txt')
function Wait-AdpUploads {
    $limit=[datetime]::UtcNow.AddSeconds(60)
    while ((Invoke-ServiceAdp status).pending) {
        if ([datetime]::UtcNow -ge $limit) {Invoke-ServiceAdp transfer list|ConvertTo-Json -Depth 4|Write-Host;throw 'Upload timed out'}
        Start-Sleep -Milliseconds 150
    }
}
try {
    [IO.File]::WriteAllText($sample,'ADP Windows service sample')
    $null=Invoke-ServiceAdp import $sample $file
    Wait-AdpUploads
    $null=Invoke-ServiceAdp download $file --to $output
    if ((Get-FileHash -LiteralPath $output).Hash -ne (Get-FileHash -LiteralPath $sample).Hash) {throw 'Service import/export mismatch'}
    $snapshot=Invoke-ServiceAdp snapshot create "$root\test-project"
    Wait-AdpUploads
    $null=Invoke-ServiceAdp snapshot restore $snapshot.id --to "$root\restored"
    if ((Get-FileHash -LiteralPath "$root\restored\报告.txt").Hash -ne (Get-FileHash -LiteralPath $sample).Hash) {throw 'Snapshot mismatch'}
    $null=Invoke-ServiceAdp pool export --to "$root\pool.json"
    $null=Invoke-ServiceAdp pool reconcile --from "$root\pool.json"
    if ((Get-ChildItem -LiteralPath "$env:ADP_HOME\bridge" -Force).Count) {throw 'Transfer residue'}
    Write-Host 'PASS isolated local paths, service upload, downloaded content, project snapshot and topology'
    $null=Invoke-ServiceAdp call settings.apply '{"patch":{"write_mode":"cloud"}}'
    $out=[IO.File]::Open($file,'Create','Write')
    try { $out.Write([Text.Encoding]::UTF8.GetBytes('cloud ack'));$out.Flush($true) } finally { $out.Dispose() }
    Wait-AdpUploads
    $null=Invoke-ServiceAdp pin $file
    $stats=Invoke-ServiceAdp cache clean
    if ($stats.pinned -lt 9) {throw 'Pin lost'}
    $null=Invoke-ServiceAdp cache move "$env:ADP_HOME\move-test"
    if ([IO.File]::ReadAllText($file) -cne 'cloud ack') {throw 'Cache move changed data'}
    Write-Host 'PASS explicit cloud flush, protected pin and service cache move'
} finally {
    $actual=(Resolve-Path -LiteralPath $root).Path
    if ($actual -eq $root -and [IO.Path]::GetDirectoryName($root) -eq [IO.Path]::GetTempPath().TrimEnd('\') -and [IO.Path]::GetFileName($root) -match '^adp-data-[0-9a-f]{32}$') {
        Remove-Item -LiteralPath $root -Recurse -Force
    }
}
