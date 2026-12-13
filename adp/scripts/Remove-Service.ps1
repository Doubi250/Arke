#requires -Version 7.4
#requires -RunAsAdministrator
[CmdletBinding()]
param([switch]$Lab)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$name=if ($Lab) {'ArkeDrivePoolLab'} else {'ArkeDrivePool'}
$state=Join-Path $env:ProgramData $name
$bin=Join-Path $env:ProgramFiles $name
$prior=$env:ADP_HOME
$record=Get-Content -Raw -LiteralPath "$state\service.json" | ConvertFrom-Json
if ($record.name -cne $name -or $record.lab -ne [bool]$Lab -or $record.owner -ne [Security.Principal.WindowsIdentity]::GetCurrent().User.Value) {throw 'Unexpected service profile or owner'}
$service=Get-CimInstance Win32_Service -Filter "Name='$name'"
if ($service -and ($service.StartName -ne "NT SERVICE\$name" -or $service.PathName -ne ('"'+$bin+'\adpd.exe" --service '+$name))) {throw 'Not an ADP service'}
foreach ($path in $bin,$state) {
    $dir=Get-Item -LiteralPath $path
    if ($dir.FullName -ne $path -or $dir.Attributes -band [IO.FileAttributes]::ReparsePoint) {throw 'Invalid service root'}
}
try {
    $env:ADP_HOME=$state
    if (!$Lab -and (!$service -or $service.State -ne 'Running')) {throw 'Start the service to check recoverability before uninstall'}
    if ($service -and $service.State -eq 'Running' -and !$Lab) {
        $status=& "$bin\adp.exe" --json status | ConvertFrom-Json
        if ($status.pending -or $status.conflicts -or $status.pool -ne $record.pool) {throw 'Resolve pending files and conflicts before uninstalling.'}
        $health=& "$bin\adp.exe" --json doctor | ConvertFrom-Json
        if ($health.integrity -ne 'ok' -or $health.missing_writes.Count -or (Test-Path -LiteralPath "$state\handoff.pending")) {throw 'Check the index and local edits before uninstall'}
        $null=& "$bin\adp.exe" unmount
        $null=& "$bin\adp.exe" backup-index
        $safe=Join-Path $env:LOCALAPPDATA 'ArkeDrivePool'
        $null=New-Item -ItemType Directory -Force -Path $safe
        $export=Join-Path $safe ('restore-'+[DateTime]::UtcNow.ToString('yyyyMMddHHmmssffff')+'.json')
        $null=& "$bin\adp.exe" pool export --to $export
        if (!(Test-Path -LiteralPath $export -PathType Leaf)) {throw 'Failed to export recovery map'}
        Write-Host "Recovery map saved in $export"
    }
    if ($service) {
        Stop-Service -Name $name
        & sc.exe delete $name | Out-Null
    }
    if ($Lab -and $state -eq (Join-Path $env:ProgramData 'ArkeDrivePoolLab')) {
        Remove-Item -LiteralPath $state -Recurse -Force
    } else {
        Move-Item -LiteralPath "$state\service.json" -Destination "$state\service-retired.json"
        Write-Host "Preserved pool data in $state"
    }
    foreach ($file in 'adp.exe','adpd.exe','commit.txt','SHA256FILES') {
        Remove-Item -LiteralPath "$bin\$file" -Force
    }
    if (!(Get-ChildItem -Force -LiteralPath $bin)) {Remove-Item -LiteralPath $bin}
} finally {$env:ADP_HOME=$prior}
