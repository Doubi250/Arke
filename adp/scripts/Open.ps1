#requires -Version 7.4
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
try {
    $pool = & "$PSScriptRoot\adp.exe" --json mount | ConvertFrom-Json
    Start-Process -FilePath "$PSScriptRoot\arke.exe" -WorkingDirectory $PSScriptRoot -ArgumentList $pool.volume
} catch {
    (New-Object -ComObject WScript.Shell).Popup("Arke Drive Pool failed to start. $($_.Exception.Message) Check %LOCALAPPDATA%\ArkeDrivePool\daemon.log",0,'Arke Drive Pool',16)
    throw
}
