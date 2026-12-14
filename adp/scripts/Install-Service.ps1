#requires -Version 7.4
#requires -RunAsAdministrator
[CmdletBinding()]
param(
    [switch]$Lab,
    [ValidatePattern('^[D-Z]$')][string]$Drive='G',
    [string]$Cache,
    [string]$Proxy,
    [string]$From,
    [switch]$Update,
    [switch]$Validation,
    [switch]$Prepared,
    [switch]$Activate,
    [switch]$BootProbe
)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$name=if ($Lab) {'ArkeDrivePoolLab'} else {'ArkeDrivePool'}
$state=Join-Path $env:ProgramData $name
$bin=Join-Path $env:ProgramFiles $name
$owner=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$prior=$env:ADP_HOME
if ($Prepared -and (!$From -or $Update -or $Lab)) {throw 'Staged grants require migration from a desktop Google profile'}
if ($Validation -and !$Update -and !$Lab -and !$From) {throw 'Validation requires an installed service, new lab or stopped desktop profile'}
if ($Validation -and $Update -and ($Activate -or $Proxy -or !$PSBoundParameters.ContainsKey('Drive'))) {throw 'Specify a dedicated -Drive with -Update -Validation, without -Activate or proxy changes'}
if ($Activate -and !$Update) {throw 'Use -Update -Activate on a verified candidate'}
if ($BootProbe -and (!$Lab -or $Validation -or $From -or $Update)) {throw 'Boot probe requires a fresh dedicated lab installation'}
$marker=Join-Path $state 'validation.id'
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
    if ($Prepared) {
        $ready=& "$PSScriptRoot\adp.exe" --json client check-prepared --from $From | ConvertFrom-Json
        if (!$ready.ready) {throw 'Prepare all desktop grants before upgrading'}
    }
}
$payload='adp.exe','adpd.exe','SHA256FILES','commit.txt'
function Stop-AdpForUpgrade {
    $running = & "$bin\adp.exe" --json status | ConvertFrom-Json
    $doctor = & "$bin\adp.exe" --json doctor | ConvertFrom-Json
    if ($running.pool -ne $record.pool -or $running.pending -or $running.conflicts -or $doctor.integrity -ne 'ok' -or $doctor.missing_writes.Count) {throw 'Resolve unsent data, conflicts and index errors first'}
    if ($running.capabilities.transfer_center -eq 1) {
        $tasks=& "$bin\adp.exe" --json call transfer.summary '{}' | ConvertFrom-Json
        if ($tasks.pins) {throw 'Finish manual offline downloads before changing service versions'}
    }
    if ($Validation) {
        if ((Test-Path -LiteralPath $marker) -or (Test-Path -LiteralPath ($Drive+':\')) -or $running.settings.letter -eq $Drive) {throw 'Use an unused validation letter and finish the existing trial first'}
        if (!$running.mounted -or !$running.online -or $running.transfer_policy.paused -or $running.settings.write_mode -ne 'local' -or
            $running.accounts.Count -ne 2 -or ($running.accounts | Where-Object {!$_.full_scope -or $_.health -ne 'ready'})) {throw 'Validation requires two healthy, fully authorized accounts, an online local-first mount and running sync'}
    }
    $null=& "$bin\adp.exe" unmount
    try {
        $closed=& "$bin\adp.exe" --json status | ConvertFrom-Json
        if ($closed.mounted -or $closed.pending -or $closed.conflicts) {throw 'A write arrived during unmount. Retry after it finishes.'}
        $null=& "$bin\adp.exe" backup-index
        Stop-Service -Name $name
    } catch {
        if ($running.mounted -and (Get-Service -Name $name).Status -eq 'Running') {$null=& "$bin\adp.exe" mount}
        throw
    }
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
    . "$PSScriptRoot\Index-Upgrade.ps1"
    $record=Get-Content -LiteralPath "$state\service.json" -Raw | ConvertFrom-Json
    $existing=Get-CimInstance Win32_Service -Filter "Name='$name'"
    if ($record.name -cne $name -or $record.owner -ne $owner -or $record.lab -ne [bool]$Lab -or
        $existing.StartName -ne "NT SERVICE\$name" -or $existing.PathName -ne ('"'+$bin+'\adpd.exe" --service '+$name)) {throw 'Not this user Arke service'}
    $env:ADP_HOME=$state
    try {
        $format=Get-AdpIndexFormat "$PSScriptRoot\adp.exe" $state
        if (Test-Path -LiteralPath "$state\metadata\upgrade.pending") {throw 'Inspect the interrupted upgrade before retrying'}
        $point=$null
        $saved=Join-Path $state ('versions\'+[DateTime]::UtcNow.ToString('yyyyMMddHHmmssffff'))
        $null=New-Item -Path $saved -ItemType Directory
        foreach ($exe in $payload) {Copy-Item -LiteralPath "$bin\$exe" -Destination $saved}
        Copy-Item -LiteralPath "$state\config.toml" -Destination $saved
        if ($Activate) {
            $trial=[guid]::Parse((Get-Content -Raw -LiteralPath $marker).Trim()).ToString()
            foreach ($exe in 'adp.exe','adpd.exe') {
                if ((Get-FileHash -LiteralPath "$bin\$exe").Hash -ne (Get-FileHash -LiteralPath "$PSScriptRoot\$exe").Hash) {throw 'Activate the tested binaries only'}
            }
            $receipts=& "$bin\adp.exe" --json call accept.complete '{}' | ConvertFrom-Json
            if (!$receipts.ok) {throw 'Run the acceptance suite and verify sample cleanup first'}
        }
        $running=Stop-AdpForUpgrade
        try {
            Copy-Item -LiteralPath "$state\metadata\pre-rebuild.db" -Destination $saved
            if ($format.schema -lt $format.maximum) {
                $point=Save-AdpClosedIndex $state $saved
            }
            foreach ($exe in $payload) {Copy-Item -LiteralPath "$PSScriptRoot\$exe" -Destination $bin -Force}
            Set-AdpProxy
            if ($Validation) {
                $trial=[guid]::NewGuid().ToString()
                $trialDir=New-Item -ItemType Directory -Path "$state\validation-$trial"
                $Drive.ToUpperInvariant() | Set-Content -LiteralPath "$trialDir\drive.txt" -Encoding utf8NoBOM
                $trial | Set-Content -LiteralPath $marker -Encoding utf8NoBOM
            }
            if ($Activate) {Move-Item -LiteralPath $marker -Destination "$saved\validation.id"}
            Start-Service -Name $name
            $updated=& "$bin\adp.exe" --json status | ConvertFrom-Json
            if ($point -and (Test-Path -LiteralPath "$state\metadata\upgrade.pending")) {throw 'Upgrade checkpoint was not consumed'}
            if ($updated.pool -ne $record.pool) {throw 'Pool changed'}
            if ($Validation -and (!$updated.mounted -or $updated.volume -ne ($Drive+':\') -or $updated.validation_root -ne ($Drive+':\ADP-check-'+$trial))) {throw 'Missing validation fence or wrong test volume'}
            if ($Activate -and $updated.validation_root) {throw 'Test volume still active'}
            if ($running.mounted -and !$updated.mounted) {$null=& "$bin\adp.exe" mount}
            if (!$running.mounted -and $updated.mounted) {$null=& "$bin\adp.exe" unmount}
        } catch {
            Stop-Service -Name $name
            if ($point) {Restore-AdpClosedIndex $state $saved $point}
            if ($Validation -and $trial -and (Test-Path -LiteralPath $marker) -and (Get-Content -LiteralPath $marker -Raw).Trim() -ceq $trial) {
                Move-Item -LiteralPath $marker -Destination "$saved\failed-validation.id"
            }
            if ($Activate -and (Test-Path -LiteralPath "$saved\validation.id")) {Move-Item -LiteralPath "$saved\validation.id" -Destination $marker}
            foreach ($exe in $payload) {Copy-Item -LiteralPath "$saved\$exe" -Destination $bin -Force}
            Start-Service -Name $name
            throw
        }
        if ($Activate) {
            foreach ($item in 'sample.txt','payload.bin') {
                $sample=Join-Path $state "validation-$trial\$item"
                if (Test-Path -LiteralPath $sample -PathType Leaf) {Remove-Item -LiteralPath $sample}
            }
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
    if ($Validation) {
        if ($initialized.outstanding) {throw 'Validation requires a clean queue in the old profile. Restore the old configuration first.'}
        [guid]::NewGuid().ToString() | Set-Content -LiteralPath $marker -Encoding utf8NoBOM
    }
    $command='"'+$bin+'\adpd.exe" --service '+$name
    & sc.exe create $name binPath= $command start= demand depend= WinFsp.Launcher obj= "NT SERVICE\$name" DisplayName= "Arke Google Drive ($name)" | Out-Null
    & sc.exe sidtype $name unrestricted | Out-Null
    $sid=([Security.Principal.NTAccount]"NT SERVICE\$name").Translate([Security.Principal.SecurityIdentifier]).Value
    Set-AdpProxy
    @{owner=$owner;service_sid=$sid;name=$name;lab=[bool]$Lab;pool=$initialized.pool} | ConvertTo-Json | Set-Content -LiteralPath "$state\service.json" -Encoding utf8NoBOM
    if ($BootProbe) {[guid]::NewGuid().ToString() | Set-Content -LiteralPath "$state\boot-probe.id" -Encoding utf8NoBOM}
    Set-AdpStorageAcl $state
    Set-AdpStorageAcl $initialized.cache
    # Initializing a lab opens the engine and creates this directory first.
    $bridge=[IO.Directory]::CreateDirectory("$state\bridge")
    if (($bridge.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        (Get-ChildItem -LiteralPath $bridge.FullName -Force)) {throw 'Expected an empty local bridge directory'}
    & icacls.exe $bridge.FullName /grant ("*"+$owner+':(WD)') ("*"+$owner+':(OI)(IO)M') | Out-Null
    Start-Service -Name $name
    if ($From -and !$Lab) {
        $clientArgs=@('client','transfer','--from',$From)
        if ($Prepared) {$clientArgs+='--prepared'}
        $null=& "$bin\adp.exe" --json @clientArgs
        $null=& "$bin\adp.exe" --json mount
    }
    $result=& "$bin\adp.exe" --json status | ConvertFrom-Json
    if ($Validation -and !$result.validation_root) {throw 'Missing write fence'}
    if ($From -and $result.accounts.Count -ne $initialized.accounts) {throw 'Missing account after upgrade'}
    if (!$result.mounted -or !$result.service -or $result.pool -ne $initialized.pool) {throw "Service did not mount this pool. $($result.mount_error)"}
    & sc.exe config $name start= auto | Out-Null
    & sc.exe failureflag $name 1 | Out-Null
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
