#requires -Version 7.4
[CmdletBinding()]
param(
    [ValidatePattern('^[D-Z]$')][string]$Drive = 'G',
    [string]$Cache,
    [switch]$Login,
    [switch]$NoShortcut,
    [switch]$NoMount
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
if ($env:ADP_HOME) {throw 'Install in a normal user session without a test ADP_HOME'}
if (!(Test-Path -LiteralPath "${env:ProgramFiles(x86)}\WinFsp\bin\winfsp-x64.dll")) {
    throw 'Install WinFsp 2.2 first with winget install -e --id WinFsp.WinFsp'
}
$target = Join-Path $env:LOCALAPPDATA 'Programs\ArkeDrivePool'
$state = Join-Path $env:LOCALAPPDATA 'ArkeDrivePool'
$first = !(Test-Path -LiteralPath "$state\config.toml")
if ($first -and [IO.Directory]::Exists($Drive + ':\')) {throw "Drive $Drive is in use. Pass -Drive X to select a free letter."}
$files = 'adp.exe','adpd.exe','arke.exe','commit.txt','portable','README.md','LICENSE','NOTICE','THIRD_PARTY_LICENSES.md','THIRD_PARTY_NOTICES.md','WinFsp-License.txt','ADP-LICENSES.txt','Open.ps1','Uninstall.ps1'
foreach ($file in $files) {
    if (!(Test-Path -LiteralPath "$PSScriptRoot\$file" -PathType Leaf)) {throw "Incomplete package: $file"}
}
if ($PSScriptRoot -ne $target) {
    if (Test-Path -LiteralPath $target) {
        if (!(Test-Path -LiteralPath "$target\commit.txt")) {throw "Unrecognized install folder $target"}
        $busy = Get-Process arke,adp,adpd -ErrorAction SilentlyContinue | Where-Object { $_.Path -and (Split-Path $_.Path) -eq $target }
        if ($busy) {throw "Exit the portable Arke app and run $target\adp.exe unmount before updating"}
    }
    $null = New-Item -ItemType Directory -Force -Path $target
    foreach ($file in $files) {Copy-Item -LiteralPath "$PSScriptRoot\$file" -Destination $target -Force}
}
$adp = Join-Path $target adp.exe
if ($first) {
    $options = @('init','--drive',$Drive)
    if ($Cache) {$options += @('--cache',$Cache)}
    & $adp @options
}
if (!$NoShortcut) {
    $shell = New-Object -ComObject WScript.Shell
    $start = Join-Path ([Environment]::GetFolderPath('Programs')) 'Arke Drive Pool.lnk'
    $lnk = $shell.CreateShortcut($start)
    $lnk.TargetPath = (Get-Command pwsh.exe).Source
    $lnk.Arguments = "-NoProfile -WindowStyle Hidden -File ""$target\Open.ps1"""
    $lnk.IconLocation = "$target\arke.exe,0"
    $lnk.WorkingDirectory = $target
    $lnk.Description = 'Mount Arke Drive Pool and start portable Arke'
    $lnk.Save()
    if ($Login) {
        $lnk = $shell.CreateShortcut((Join-Path ([Environment]::GetFolderPath('Startup')) 'Arke Drive Pool.lnk'))
        $lnk.TargetPath = $adp
        $lnk.Arguments = 'mount'
        $lnk.WindowStyle = 7
        $lnk.WorkingDirectory = $target
        $lnk.Save()
    }
}
if (!$NoMount) {& $adp mount}
Write-Host "Installed $target. See README.md for Google setup."
Write-Host 'WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos · https://github.com/winfsp/winfsp'
