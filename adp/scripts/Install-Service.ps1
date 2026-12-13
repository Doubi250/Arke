#requires -Version 7.4
#requires -RunAsAdministrator
[CmdletBinding()]
param(
    [switch]$Lab,
    [ValidatePattern('^[D-Z]$')][string]$Drive='G',
    [string]$Cache,
    [string]$Proxy
)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$name=if ($Lab) {'ArkeDrivePoolLab'} else {'ArkeDrivePool'}
$state=Join-Path $env:ProgramData $name
$bin=Join-Path $env:ProgramFiles $name
$owner=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$prior=$env:ADP_HOME
if ((Get-Service -Name $name -ErrorAction SilentlyContinue) -or (Test-Path -LiteralPath $state) -or (Test-Path -LiteralPath $bin)) {throw "An installation or backup already exists for $name. Use the upgrade procedure."}
if (Test-Path -LiteralPath ($Drive+':\')) {throw "Drive $Drive in use"}
if ($Proxy -and $Proxy -notmatch '^https?://(127\.0\.0\.1|localhost):[0-9]{1,5}/?$') {throw 'Expected a local HTTP proxy without credentials'}
$null=Get-Service -Name WinFsp.Launcher
foreach ($exe in 'adp.exe','adpd.exe') {
    $hash=(Get-FileHash -LiteralPath "$PSScriptRoot\$exe").Hash
    if (!(Get-Content -LiteralPath "$PSScriptRoot\SHA256FILES" | Where-Object {$_ -eq "$hash  $exe"})) {throw "Unverified $exe"}
}
function Set-AdpStorageAcl([string]$Root) {
    & icacls.exe $Root /inheritance:r /grant:r ("*"+$owner+':(OI)(CI)RX') ("*"+$sid+':(OI)(CI)F') '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' | Out-Null
}
try {
    $env:ADP_HOME=$state
    $null=New-Item -ItemType Directory -Path $bin
    foreach ($exe in 'adp.exe','adpd.exe','SHA256FILES','commit.txt') {
        Copy-Item -LiteralPath "$PSScriptRoot\$exe" -Destination $bin
    }
    $initArgs=@('init','--drive',$Drive)
    if ($Lab) {$initArgs+=@('--lab',2)}
    if ($Cache) {$initArgs+=@('--cache',$Cache)}
    $initialized= & "$bin\adp.exe" --json @initArgs | ConvertFrom-Json
    $command='"'+$bin+'\adpd.exe" --service '+$name
    & sc.exe create $name binPath= $command start= demand depend= WinFsp.Launcher obj= "NT SERVICE\$name" DisplayName= "Arke Google Drive ($name)" | Out-Null
    & sc.exe sidtype $name unrestricted | Out-Null
    $sid=([Security.Principal.NTAccount]"NT SERVICE\$name").Translate([Security.Principal.SecurityIdentifier]).Value
    if ($Proxy) {
        $key='HKLM:\SYSTEM\CurrentControlSet\Services\'+$name
        $null=New-ItemProperty -LiteralPath $key -Name Environment -PropertyType MultiString -Value @("HTTPS_PROXY=$Proxy",'NO_PROXY=127.0.0.1,localhost')
    }
    @{owner=$owner;service_sid=$sid;name=$name;lab=[bool]$Lab;pool=$initialized.pool} | ConvertTo-Json | Set-Content -LiteralPath "$state\service.json" -Encoding utf8NoBOM
    Set-AdpStorageAcl $state
    Set-AdpStorageAcl $initialized.cache
    $null=New-Item -ItemType Directory -Path "$state\bridge"
    & icacls.exe "$state\bridge" /grant ("*"+$owner+':(WD)') ("*"+$owner+':(OI)(IO)M') | Out-Null
    Start-Service -Name $name
    $result=& "$bin\adp.exe" --json status | ConvertFrom-Json
    if (!$result.mounted -or !$result.service -or $result.pool -ne $initialized.pool) {throw "Service did not mount this pool. $($result.mount_error)"}
    & sc.exe config $name start= auto | Out-Null
    & sc.exe failure $name reset= 86400 actions= restart/15000/restart/60000/restart/180000 | Out-Null
    Write-Host "Service $name mounted $($result.volume) under a dedicated virtual account."
} catch {
    if (Test-Path -LiteralPath "$state\service-error.log") {Get-Content -LiteralPath "$state\service-error.log" -Tail 4 | Write-Warning}
    if (Get-Service -Name $name -ErrorAction SilentlyContinue) {
        Stop-Service -Name $name -ErrorAction Continue
        & sc.exe config $name start= demand | Out-Null
    }
    throw
} finally {$env:ADP_HOME=$prior}
