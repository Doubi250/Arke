#requires -Version 7.4
# Upgrade, roll back and upgrade again on one disposable schema-3 profile.
# Never replace an index after a candidate write.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Bin,[Parameter(Mandatory)][string]$LegacyBin,
      [Parameter(Mandatory)][string]$OutputFolder,[ValidatePattern('^[D-Z]$')][string]$Drive='W')
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
. "$PSScriptRoot\..\scripts\Index-Upgrade.ps1"
$volume=$Drive+':\'
if ($env:ADP_HOME -or (Test-Path -LiteralPath $volume)) {throw 'Choose an unused lab letter'}
$out=(New-Item -ItemType Directory -Path $OutputFolder).FullName
$old=(Resolve-Path -LiteralPath "$LegacyBin/adp.exe").Path
$new=(Resolve-Path -LiteralPath "$Bin/adp.exe").Path
$state=Join-Path $out 'lab'
$env:ADP_HOME=$state
$before=$env:LOCALAPPDATA
$env:LOCALAPPDATA=Join-Path $out 'user'
$active=$null
$dir=[IO.Path]::Combine($volume,'Bound')
$sample=[IO.Path]::Combine($dir,'cached.bin')
$queued=[IO.Path]::Combine($dir,'paused.bin')
$fresh=[IO.Path]::Combine($dir,'new.bin')
$link=[IO.Path]::Combine($dir,'NewLink.url')
function Invoke-UpgradeLab {
    $result=& $cli --json @args
    $result | ConvertFrom-Json -NoEnumerate
}
function Start-UpgradeLab {
    $s=Invoke-UpgradeLab mount
    if (!$s.demo -or $s.service -or !$s.mounted -or $s.pool -ne $pool -or $s.volume -ne $volume) {throw 'Unexpected test daemon'}
    $r=Get-Content -LiteralPath "$state\runtime.json" -Raw|ConvertFrom-Json
    $script:active=Get-Process -Id $r.pid
    if ($script:active.Path -ne (Join-Path (Split-Path $cli) 'adpd.exe')) {throw 'Unexpected backend path'}
    if ($r.v -ne 2 -or $r.pool -cne $pool -or !$r.demo -or $r.pipe -cnotmatch '^\\\\\.\\pipe\\(arke-adp-[a-f0-9-]{36})$'){throw 'Wrong lab IPC endpoint'}
    $client=[IO.Pipes.NamedPipeClientStream]::new('.',$Matches[1],[IO.Pipes.PipeDirection]::InOut)
    try {
        $client.Connect(3000)
        $security=[IO.Pipes.PipesAclExtensions]::GetAccessControl($client)
        $rules=$security.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])
        $owner=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
        $allow=@($rules|Where-Object AccessControlType -EQ 'Allow'|ForEach-Object {$_.IdentityReference.Value})
        if ($owner -notin $allow -or 'S-1-5-18' -notin $allow -or ($allow | Where-Object {$_ -notin $owner,'S-1-5-18'})) {throw 'Unexpected principal on management pipe'}
    } finally {$client.Dispose()}
}
function Stop-UpgradeLab {
    $null=Invoke-UpgradeLab unmount
    $null=Invoke-UpgradeLab call pool.stop
    if (!$script:active.WaitForExit(45000)) {throw 'Test daemon still running'}
    $script:active=$null
}
function Invoke-LabRpc([string]$Method,[hashtable]$Body=@{}) {
    Invoke-UpgradeLab call $Method ($Body|ConvertTo-Json -Depth 6 -Compress)
}
function Wait-LabCondition([scriptblock]$Check,[string]$Name) {
    $limit=[datetime]::UtcNow.AddSeconds(60)
    while (!(& $Check)) {
        if ([datetime]::UtcNow -ge $limit) {throw "Condition did not complete: $Name"}
        Start-Sleep -Milliseconds 120
    }
}
function Set-LabPause([bool]$Paused) {
    $s=Invoke-UpgradeLab status
    $null=Invoke-LabRpc transfer.control @{pool=$pool;revision=$s.transfer_policy.revision;paused=$Paused}
}
function Confirm-LabCache {
    $node=Invoke-LabRpc file.status @{path=$sample}
    if (!$node.pinned -or !$node.offline_ready -or $node.size -ne $node.cached -or
        $node.version -cne $base.version -or $node.id -cne $base.id -or $node.remote -cne $base.remote -or
        $node.account -cne 'B') {throw 'Cache identity or coverage changed'}
    $calls=(Invoke-LabRpc metrics.snapshot).download.calls
    if ((Get-FileHash -LiteralPath $sample).Hash -ne $hash -or
        (Invoke-LabRpc metrics.snapshot).download.calls -ne $calls) {throw 'Previous bytes changed or downloaded again'}
}
function Confirm-LabWrites {
    Wait-LabCondition {!(Invoke-UpgradeLab status).pending} 'all writes confirmed'
    $health=Invoke-UpgradeLab doctor
    if ($health.integrity -ne 'ok' -or $health.missing_writes.Count -or (Invoke-UpgradeLab status).conflicts) {throw 'Index or queue mismatch'}
    if ((Invoke-LabRpc file.status @{path=$dir}).account -cne 'B') {throw 'Folder binding changed'}
    foreach ($path in $queued,$fresh) {
        $n=Invoke-LabRpc file.status @{path=$path}
        if ($n.account -cne 'B' -or $n.state -ne 'clean' -or !$n.remote -or
            (Get-FileHash -LiteralPath $path).Hash -ne $writes[$path]) {throw 'Lost confirmed data or folder binding'}
    }
}
function Confirm-LabReopen([string]$Phase) {
    if ((Get-AdpIndexFormat $cli $state).schema -ne 3) {throw "Unexpected index format during $Phase"}
    Start-UpgradeLab
    Confirm-LabCache
    Confirm-LabWrites
    if ($linkHash -and ((Get-FileHash -LiteralPath $link).Hash -ne $linkHash -or
        !(Invoke-LabRpc file.status @{path=$link}).readonly)) {throw "Lost projection during $Phase"}
    Stop-UpgradeLab
}
try {
    $cli=$old
    $pool=(Invoke-UpgradeLab init --lab 2 --drive $Drive).pool
    Start-UpgradeLab
    $null=New-Item -Path $dir -ItemType Directory
    Wait-LabCondition {!(Invoke-UpgradeLab status).pending} 'folder'
    $null=Invoke-LabRpc directory.bind @{path=$dir;alias='B'}
    [IO.File]::WriteAllText($sample,'cached on the previously published build')
    Wait-LabCondition {!(Invoke-UpgradeLab status).pending} 'old version'
    $null=Invoke-LabRpc file.pin @{path=$sample;enabled=$true}
    Wait-LabCondition {(Invoke-LabRpc file.status @{path=$sample}).offline_ready} 'offline copy'
    $base=Invoke-LabRpc file.status @{path=$sample}
    $hash=(Get-FileHash -LiteralPath $sample).Hash
    Confirm-LabCache
    Set-LabPause $true
    [IO.File]::WriteAllText($queued,'queued under the previous service')
    $writes=@{}
    $writes[$queued]=(Get-FileHash -LiteralPath $queued).Hash
    if ((Invoke-UpgradeLab status).pending -ne 1) {throw 'Missing queued write'}
    Stop-UpgradeLab
    $format=Get-AdpIndexFormat $new $state
    if ($format.schema -ne 3) {throw 'Expected a schema-3 baseline'}
    $cli=$new
    Start-UpgradeLab
    $s=Invoke-UpgradeLab status
    if (!$s.transfer_policy.paused -or $s.pending -ne 1 -or
        (Get-FileHash -LiteralPath $queued).Hash -ne $writes[$queued]) {throw 'Lost paused write during upgrade'}
    Confirm-LabCache
    Set-LabPause $false
    [IO.File]::WriteAllText($fresh,'committed under the new service')
    $writes[$fresh]=(Get-FileHash -LiteralPath $fresh).Hash
    Confirm-LabWrites
    $linkHash=$null
    if ($s.capabilities.shortcut_create_v1 -eq 1) {
        $n=Invoke-LabRpc file.status @{path=$fresh}
        $request=@{path=$fresh;pool=$pool;remote=$n.remote;id=$n.id;account='B';folder=$dir;name='NewLink';operation=[guid]::NewGuid().ToString('N')}
        $preview=Invoke-LabRpc shortcut.preview $request
        if ($preview.state -cne 'preview') {throw "Unexpected preview: $($preview.state)"}
        $request.signature=$preview.signature
        $request.check_only=$false
        if ((Invoke-LabRpc shortcut.create $request).state -cne 'confirmed') {throw 'Missing shortcut result'}
        Wait-LabCondition {[IO.File]::Exists($link)} 'shortcut projection'
        $linkHash=(Get-FileHash -LiteralPath $link).Hash
    }
    Stop-UpgradeLab
    $cli=$old
    Confirm-LabReopen 'rollback'
    $cli=$new
    Confirm-LabReopen 'second upgrade'
    [ordered]@{schema=3;protocol=2;pipe='owner + SYSTEM';legacy=(Get-FileHash $old).Hash;candidate=(Get-FileHash $new).Hash;
        previous=$hash;bytes=$base.cached;cacheMisses=0;queue=$writes[$queued];candidateWrite=$writes[$fresh];
        projection=$linkHash;conflicts=0;account=$base.account;candidateReopened=$true} | ConvertTo-Json | Set-Content -LiteralPath "$out/rollback.json" -Encoding utf8NoBOM
    Write-Host 'PASS schema 3 upgrade, rollback and second upgrade with cache hits, queued and new writes, folder binding and shortcut checks'
} finally {
    try {if ($active -and !$active.HasExited) {Stop-UpgradeLab}}
    finally {$env:ADP_HOME=$null;$env:LOCALAPPDATA=$before}
}
