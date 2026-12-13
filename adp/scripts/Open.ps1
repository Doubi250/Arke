#requires -Version 7.4
[CmdletBinding()]
param([switch]$ShellOnly)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$adp=Join-Path $PSScriptRoot 'adp.exe'
$service=Test-Path -LiteralPath (Join-Path $env:ProgramData 'ArkeDrivePool\service.json')
function Start-AdpShell {
    Start-Process -FilePath $adp -WindowStyle Hidden -WorkingDirectory $PSScriptRoot -ArgumentList 'shell'
}
if ($service) {Start-AdpShell}
if ($ShellOnly) {
    if (!$service) {
        $null=& $adp --json mount
        Start-AdpShell
    }
    return
}
$options=@{FilePath=(Join-Path $PSScriptRoot 'arke.exe');WorkingDirectory=$PSScriptRoot}
try {
    if ($service) {
        $pool=& $adp --json status | ConvertFrom-Json
        if ($pool.mounted) {$options.ArgumentList=$pool.volume}
    } else {
        $pool=& $adp --json mount | ConvertFrom-Json
        Start-AdpShell
        $options.ArgumentList=$pool.volume
    }
} catch {
    Write-Warning "Check Settings > Cloud drive. $($_.Exception.Message)"
}
# The launcher opens the interactive file manager, including when the drive is stopped.
Start-Process @options
