#requires -Version 7.4
[CmdletBinding(SupportsShouldProcess)]
param([int]$WaitPid=0)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$target = Join-Path $env:LOCALAPPDATA 'Programs\ArkeDrivePool'
if ($WaitPid) {
    $parent=Get-Process -Id $WaitPid -ErrorAction SilentlyContinue
    if ($parent) {
        if ($parent.Path -ne "$target\arke.exe") {throw 'This is not the installed Arke cloud edition'}
        $parent.WaitForExit(60000) | Out-Null
    }
}
$service=Test-Path -LiteralPath "$target\service.link"
if ($service -and !$WhatIfPreference -and !([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    $elevated=Start-Process -FilePath (Get-Command pwsh.exe).Source -ArgumentList "-NoProfile -WindowStyle Hidden -File ""$PSCommandPath""" -Verb RunAs -WindowStyle Hidden -Wait -PassThru
    if ($elevated.ExitCode) {throw 'Could not remove the Windows service. Check pending files and close open handles.'}
    return
}
if ($env:ADP_HOME -or !(Test-Path -LiteralPath "$target\commit.txt")) {throw 'No standard user installation found'}
if (!$PSCmdlet.ShouldProcess($target,'Remove Arke Drive Pool programs and shortcuts, keep profile, cache and portable settings')) {return}
if (Get-Process arke -ErrorAction SilentlyContinue | Where-Object Path -eq "$target\arke.exe") {throw 'Close Arke Drive Pool first'}
if ($service) {
    $state=Join-Path $env:ProgramData 'ArkeDrivePool'
    $record=Get-Content -LiteralPath "$state\service.json" -Raw|ConvertFrom-Json
    if ($record.pool -ne (Get-Content -LiteralPath "$target\service.link" -Raw).Trim()) {throw 'Service identity changed'}
    & "$target\Remove-Service.ps1"
    Get-Process adp -ErrorAction SilentlyContinue | Where-Object Path -eq "$target\adp.exe" | Wait-Process -Timeout 20
    $env:ADP_HOME=$state
    try {$null=& "$target\adp.exe" shell --restore} finally {$env:ADP_HOME=$null}
    Remove-Item -LiteralPath "$target\service.link"
} elseif (Test-Path -LiteralPath "$env:LOCALAPPDATA\ArkeDrivePool\runtime.json") {
    $env:ADP_HOME=Join-Path $env:LOCALAPPDATA 'ArkeDrivePool'
    try {
        $null=& "$target\adp.exe" call pool.stop
        $null=& "$target\adp.exe" shell --restore
    } finally {$env:ADP_HOME=$null}
    Get-Process adp -ErrorAction SilentlyContinue | Where-Object Path -eq "$target\adp.exe" | Wait-Process -Timeout 20
    Get-Process adpd -ErrorAction SilentlyContinue | Where-Object Path -eq "$target\adpd.exe" | Wait-Process -Timeout 90
}
foreach ($key in 'Startup','Programs') {
    $path = Join-Path ([Environment]::GetFolderPath($key)) 'Arke Drive Pool.lnk'
    if (Test-Path -LiteralPath $path) {
        $link = (New-Object -ComObject WScript.Shell).CreateShortcut($path)
        if ($link.WorkingDirectory -eq $target) {Remove-Item -LiteralPath $path}
    }
}
$list = Get-Content -LiteralPath "$target\SHA256FILES" | Where-Object {$_ -cmatch '^[0-9a-f]{64}  docs/[a-z0-9-]+\.md$'}
foreach ($entry in $list) {
    $file=Join-Path $target $entry.Substring(66)
    if ((Test-Path -LiteralPath $file -PathType Leaf) -and (Get-FileHash -LiteralPath $file).Hash -eq $entry.Substring(0,64)) {Remove-Item -LiteralPath $file}
}
foreach ($name in 'adp.exe','adpd.exe','arke.exe','portable','README.md','LICENSE','NOTICE','THIRD_PARTY_LICENSES.md','THIRD_PARTY_NOTICES.md','WinFsp-License.txt','ADP-LICENSES.txt','Install.ps1','Install-Service.ps1','Index-Upgrade.ps1','Remove-Service.ps1','Open.ps1','Test-GoogleDrivePool.ps1','SHA256FILES','Uninstall.ps1') {
    $path=Join-Path $target $name
    if (Test-Path -LiteralPath $path -PathType Leaf) {Remove-Item -LiteralPath $path}
}
Write-Host 'Profile, local edits, portable settings, commit.txt, WinFsp and all remote data were preserved.'
