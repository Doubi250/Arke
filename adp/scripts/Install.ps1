#requires -Version 7.4
[CmdletBinding()]
param(
    [ValidatePattern('^[D-Z]$')][string]$Drive = 'G',
    [string]$Cache,
    [switch]$Login,
    [switch]$Service,
    [string]$Proxy,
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
$globalState=Join-Path $env:ProgramData 'ArkeDrivePool'
$first = !(Test-Path -LiteralPath "$state\config.toml")
if (!$NoShortcut -and (Test-Path -LiteralPath "$globalState\service.json")) {$Service=$true}
if ($Service -and !([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {throw 'Run service installation from an elevated PowerShell'}
if (!$Service -and (Test-Path -LiteralPath "$state\config.pre-service.toml")) {throw 'Parked legacy profile. Use the service upgrade or rollback procedure.'}
if (!$Service -and $first -and [IO.Directory]::Exists($Drive + ':\')) {throw "Drive $Drive is in use. Pass -Drive X to select a free letter."}
$files = 'adp.exe','adpd.exe','arke.exe','commit.txt','portable','README.md','LICENSE','NOTICE','THIRD_PARTY_LICENSES.md','THIRD_PARTY_NOTICES.md','WinFsp-License.txt','ADP-LICENSES.txt','Install.ps1','Install-Service.ps1','Index-Upgrade.ps1','Remove-Service.ps1','Open.ps1','Uninstall.ps1','Test-GoogleDrivePool.ps1','SHA256FILES'
$checks = @{}
foreach ($line in Get-Content -LiteralPath "$PSScriptRoot\SHA256FILES") {
    if ($line -cnotmatch '^([0-9a-f]{64})  ([a-zA-Z0-9_./-]+)$') {throw 'Invalid checksum entry'}
    $name = $Matches[2]
    $digest = $Matches[1]
    if ($name.StartsWith('/') -or $name.Split('/') -contains '..') {throw "Invalid file path $name"}
    if ((Get-FileHash -LiteralPath "$PSScriptRoot\$name").Hash -ne $digest) {throw "Broken package file $name"}
    $checks.Add($name,$digest)
    if ($name -cmatch '^docs/[a-z0-9-]+\.md$') {$files += $name}
}
foreach ($file in $files) {
    if (!(Test-Path -LiteralPath "$PSScriptRoot\$file" -PathType Leaf) -or ($file -ne 'SHA256FILES' -and !$checks.ContainsKey($file))) {throw "Incomplete package: $file"}
}
if ($PSScriptRoot -ne $target) {
    if (Test-Path -LiteralPath $target) {
        if (!(Test-Path -LiteralPath "$target\commit.txt")) {throw "Unrecognized install folder $target"}
        $busy = Get-Process arke,adp,adpd -ErrorAction SilentlyContinue | Where-Object { $_.Path -and (Split-Path $_.Path) -eq $target }
        if ($busy | Where-Object ProcessName -in 'arke','adpd') {throw "Exit Drive Pool, unmount and stop its portable daemon (v2: adp.exe call pool.stop). Keep an installed Windows service running."}
        if ($busy) {
            $null=& "$PSScriptRoot\adp.exe" shell --restore
            foreach ($program in $busy) {
                if (!$program.WaitForExit(3000)) {throw 'Finish open command-line operations first'}
            }
        }
        $was = (Get-Content -Raw -LiteralPath "$target\commit.txt").Trim()
        if ($was -cnotmatch '^[0-9a-f]{40}$') {throw 'Invalid previous version marker'}
        if ($was -ne (Get-Content -Raw -LiteralPath "$PSScriptRoot\commit.txt").Trim()) {
            $previous = Join-Path $state ("versions\" + $was + '-' + [DateTime]::UtcNow.ToString('yyyyMMddHHmmss'))
            $null = New-Item -ItemType Directory -Path $previous
            foreach ($file in $files) {
                if (Test-Path -LiteralPath "$target\$file" -PathType Leaf) {
                    $null=New-Item -ItemType Directory -Force -Path (Split-Path "$previous\$file")
                    Copy-Item -LiteralPath "$target\$file" -Destination "$previous\$file"
                }
            }
            if (!$first) {Copy-Item -LiteralPath "$state\config.toml" -Destination $previous}
            Write-Host "Previous version saved in $previous"
        }
    }
    $null = New-Item -ItemType Directory -Force -Path $target
    $null = New-Item -ItemType Directory -Force -Path "$target\docs"
    foreach ($file in $files) {
        Copy-Item -LiteralPath "$PSScriptRoot\$file" -Destination "$target\$file" -Force
    }
}
$adp = Join-Path $target adp.exe
if ($Service) {
    $options = @{Drive=$Drive}
    if ($Cache) {$options.Cache=$Cache}
    if ($Proxy) {$options.Proxy=$Proxy}
    if (Test-Path -LiteralPath "$globalState\service.json") {
        $installed=Join-Path $env:ProgramFiles 'ArkeDrivePool'
        $options.Update=$true
        $update=$Proxy -or (Get-FileHash -LiteralPath "$installed\adpd.exe").Hash -ne $checks['adpd.exe'] -or (Get-FileHash -LiteralPath "$installed\adp.exe").Hash -ne $checks['adp.exe']
        if ($update) {& "$target\Install-Service.ps1" @options}
        $running=& $adp --json status | ConvertFrom-Json
        if (!$running.service -or $running.demo -or $running.owner -ne [Security.Principal.WindowsIdentity]::GetCurrent().User.Value) {throw 'Unexpected service identity'}
    } else {
        if (!$first) {$options.From=$state}
        & "$target\Install-Service.ps1" @options
    }
} elseif ($first) {
    $options = @('init','--drive',$Drive)
    if ($Cache) {$options += @('--cache',$Cache)}
    $env:ADP_HOME=$state
    try {& $adp @options} finally {$env:ADP_HOME=$null}
}
# Match the shortcuts shipped by this installer, including the old portable login command.
function Test-DrivePoolShortcut($Link, [string]$Folder) {
    if ($Link.WorkingDirectory -ne $target) {return $false}
    $launch = "-NoProfile -WindowStyle Hidden -File ""$target\Open.ps1"""
    if ($Folder -eq 'Startup') {
        if ($Link.TargetPath -eq "$target\adp.exe" -and $Link.Arguments -eq 'mount') {return $true}
        $launch += ' -ShellOnly'
    } elseif ($Link.TargetPath -eq "$target\arke.exe") {
        return !$Link.Arguments
    }
    return [IO.Path]::GetFileName($Link.TargetPath) -eq 'pwsh.exe' -and $Link.Arguments -eq $launch
}
if (!$NoShortcut) {
    $shell = New-Object -ComObject WScript.Shell
    foreach ($folder in 'Programs','Startup') {
        $startup = $folder -eq 'Startup'
        if ($startup -and !($Login -or $Service)) {continue}
        $root = [Environment]::GetFolderPath($folder)
        # Keep the existing login item name so upgrades cannot add a second launcher.
        $legacy = Join-Path $root 'Arke Drive Pool.lnk'
        $path = if ($startup) {$legacy} else {Join-Path $root 'Drive Pool.lnk'}
        $link = $shell.CreateShortcut($path)
        if ((Test-Path -LiteralPath $path) -and !(Test-DrivePoolShortcut $link $folder)) {
            Write-Warning "Leaving an unrelated shortcut unchanged: $path"
            continue
        }
        if ($Service -and !$startup) {
            # The service already owns the volume. Open the GUI without a terminal.
            $link.TargetPath = "$target\arke.exe"
            $link.Arguments = ''
        } else {
            $link.TargetPath = (Get-Command pwsh.exe).Source
            $link.Arguments = "-NoProfile -WindowStyle Hidden -File ""$target\Open.ps1"""
            if ($startup) {
                $link.Arguments += ' -ShellOnly'
                $link.WindowStyle = 7
            }
        }
        $link.IconLocation = "$target\arke.exe,0"
        $link.WorkingDirectory = $target
        $link.Description = if ($startup) {'Start Drive Pool at sign-in'} else {'Open Drive Pool'}
        $link.Save()
        if (!$startup -and (Test-Path -LiteralPath $legacy -PathType Leaf) -and
            (Test-DrivePoolShortcut ($shell.CreateShortcut($legacy)) $folder)) {
            Remove-Item -LiteralPath $legacy
        }
    }
}
if ($Service) {
    (Get-Content -LiteralPath "$globalState\service.json" -Raw|ConvertFrom-Json).pool | Set-Content -LiteralPath "$target\service.link" -Encoding utf8NoBOM
    & "$target\Open.ps1" -ShellOnly
}
if (!$NoMount -and !$Service) {
    & $adp mount
    if (!$NoShortcut) {Start-Process -FilePath $adp -WindowStyle Hidden -WorkingDirectory $target -ArgumentList 'shell'}
}
Write-Host "Installed $target. See README.md for Google setup."
Write-Host 'WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos · https://github.com/winfsp/winfsp'
