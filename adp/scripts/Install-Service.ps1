#requires -Version 7.4
#requires -RunAsAdministrator
[CmdletBinding()]
param(
    [switch]$Lab,
    [ValidatePattern('^[D-Z]$')][string]$Drive='G',
    [string]$Cache,
    [string]$Proxy,
    [string]$From,
    [switch]$Update
)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$name=if ($Lab) {'ArkeDrivePoolLab'} else {'ArkeDrivePool'}
$state=Join-Path $env:ProgramData $name
$bin=Join-Path $env:ProgramFiles $name
$owner=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$prior=$env:ADP_HOME
if (!$Update -and ((Get-Service -Name $name -ErrorAction SilentlyContinue) -or (Test-Path -LiteralPath $state) -or (Test-Path -LiteralPath $bin))) {throw "An installation or backup already exists for $name. Use the upgrade procedure."}
if (!$Update -and (Test-Path -LiteralPath ($Drive+':\'))) {throw "Drive $Drive in use"}
if ($Proxy -and $Proxy -notmatch '^https?://(127\.0\.0\.1|localhost):[0-9]{1,5}/?$') {throw 'Expected a local HTTP proxy without credentials'}
$null=Get-Service -Name WinFsp.Launcher
foreach ($exe in 'adp.exe','adpd.exe') {
    $hash=(Get-FileHash -LiteralPath "$PSScriptRoot\$exe").Hash
    if (!(Get-Content -LiteralPath "$PSScriptRoot\SHA256FILES" | Where-Object {$_ -eq "$hash  $exe"})) {throw "Unverified $exe"}
}
if ($From) {
    $From=(Resolve-Path -LiteralPath $From).Path
    if (!(Test-Path -LiteralPath "$From\config.toml" -PathType Leaf)) {throw 'Select the stopped desktop profile'}
}
$payload='adp.exe','adpd.exe','SHA256FILES','commit.txt'
function Stop-AdpForUpgrade {
    $running = & "$bin\adp.exe" --json status | ConvertFrom-Json
    $doctor = & "$bin\adp.exe" --json doctor | ConvertFrom-Json
    if ($running.pool -ne $record.pool -or $running.pending -or $running.conflicts -or $doctor.integrity -ne 'ok' -or $doctor.missing_writes.Count) {throw 'Resolve unsent data, conflicts and index errors first'}
    $null=& "$bin\adp.exe" unmount
    $null=& "$bin\adp.exe" backup-index
    Stop-Service -Name $name
    return $running
}
function Set-AdpProxy {
    if ($Proxy) {
        $key='HKLM:\SYSTEM\CurrentControlSet\Services\'+$name
        $null=New-ItemProperty -LiteralPath $key -Name Environment -PropertyType MultiString -Value @("HTTPS_PROXY=$Proxy",'NO_PROXY=127.0.0.1,localhost') -Force
    }
}
if ($Update) {
    if ($From) {throw 'Cannot import an old profile over a running installation'}
    $record=Get-Content -LiteralPath "$state\service.json" -Raw | ConvertFrom-Json
    $existing=Get-CimInstance Win32_Service -Filter "Name='$name'"
    if ($record.name -cne $name -or $record.owner -ne $owner -or $record.lab -ne [bool]$Lab -or
        $existing.StartName -ne "NT SERVICE\$name" -or $existing.PathName -ne ('"'+$bin+'\adpd.exe" --service '+$name)) {throw 'Not this user Arke service'}
    $env:ADP_HOME=$state
    try {
        $saved=Join-Path $state ('versions\'+[DateTime]::UtcNow.ToString('yyyyMMddHHmmssffff'))
        $null=New-Item -Path $saved -ItemType Directory
        foreach ($exe in $payload) {Copy-Item -LiteralPath "$bin\$exe" -Destination $saved}
        Copy-Item -LiteralPath "$state\config.toml" -Destination $saved
        $running=Stop-AdpForUpgrade
        try {
            Copy-Item -LiteralPath "$state\metadata\pre-rebuild.db" -Destination $saved
            foreach ($exe in $payload) {Copy-Item -LiteralPath "$PSScriptRoot\$exe" -Destination $bin -Force}
            Set-AdpProxy
            Start-Service -Name $name
            $updated=& "$bin\adp.exe" --json status | ConvertFrom-Json
            if ($updated.pool -ne $record.pool) {throw 'Pool changed'}
            if ($running.mounted -and !$updated.mounted) {$null=& "$bin\adp.exe" mount}
        } catch {
            Stop-Service -Name $name
            foreach ($exe in $payload) {Copy-Item -LiteralPath "$saved\$exe" -Destination $bin -Force}
            Start-Service -Name $name
            throw
        }
    } finally {$env:ADP_HOME=$prior}
    return
}
function Set-AdpStorageAcl([string]$Root) {
    & icacls.exe $Root /inheritance:r /grant:r ("*"+$owner+':(OI)(CI)RX') ("*"+$sid+':(OI)(CI)F') '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' | Out-Null
}
try {
    $env:ADP_HOME=$state
    $null=New-Item -ItemType Directory -Path $bin
    foreach ($exe in $payload) {
        Copy-Item -LiteralPath "$PSScriptRoot\$exe" -Destination $bin
    }
    if ($From) {
        $initArgs=@('prepare-service','--from',$From,'--drive',$Drive)
        if ($Lab) {$initArgs+='--lab'}
    } else {
        $initArgs=@('init','--drive',$Drive)
        if ($Lab) {$initArgs+=@('--lab',2)}
    }
    if ($Cache) {$initArgs+=@('--cache',$Cache)}
    $initialized= & "$bin\adp.exe" --json @initArgs | ConvertFrom-Json
    $command='"'+$bin+'\adpd.exe" --service '+$name
    & sc.exe create $name binPath= $command start= demand depend= WinFsp.Launcher obj= "NT SERVICE\$name" DisplayName= "Arke Google Drive ($name)" | Out-Null
    & sc.exe sidtype $name unrestricted | Out-Null
    $sid=([Security.Principal.NTAccount]"NT SERVICE\$name").Translate([Security.Principal.SecurityIdentifier]).Value
    Set-AdpProxy
    @{owner=$owner;service_sid=$sid;name=$name;lab=[bool]$Lab;pool=$initialized.pool} | ConvertTo-Json | Set-Content -LiteralPath "$state\service.json" -Encoding utf8NoBOM
    Set-AdpStorageAcl $state
    Set-AdpStorageAcl $initialized.cache
    $null=New-Item -ItemType Directory -Path "$state\bridge"
    & icacls.exe "$state\bridge" /grant ("*"+$owner+':(WD)') ("*"+$owner+':(OI)(IO)M') | Out-Null
    Start-Service -Name $name
    if ($From -and !$Lab) {
        $null=& "$bin\adp.exe" --json client transfer --from $From
        $null=& "$bin\adp.exe" --json mount
    }
    $result=& "$bin\adp.exe" --json status | ConvertFrom-Json
    if ($From -and $result.accounts.Count -ne $initialized.accounts) {throw 'Missing account after upgrade'}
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
