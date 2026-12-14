#requires -Version 7.4
# Two synthetic accounts and a private desktop journal. No GUI, profile,
# settings or credentials from the host are needed.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Bin,[Parameter(Mandatory)][string]$OutputFolder,
    [string]$LegacyBin,
    [ValidatePattern('^[A-Z]$')][string]$Drive='W')
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$volume=$Drive+':\'
if($env:ADP_HOME -or (Test-Path -LiteralPath $volume)){throw 'Select an unused lab letter'}
$cli=(Resolve-Path -LiteralPath "$Bin/adp.exe").Path
$oldData=$env:LOCALAPPDATA
$oldEncoding=$OutputEncoding
$OutputEncoding=[Text.UTF8Encoding]::new($false)
$out=(New-Item -Path $OutputFolder -ItemType Directory).FullName
$base=(Resolve-Path -LiteralPath ([IO.Path]::GetTempPath())).Path.TrimEnd('\')
$tag='adp-apps-'+[guid]::NewGuid().ToString('N')
$test=(New-Item -Path (Join-Path $base $tag) -ItemType Directory).FullName
$env:LOCALAPPDATA=Join-Path $test 'user'
$env:ADP_HOME=Join-Path $test 'lab'
function Invoke-PoolLab {
    $result=& $cli --json @args
    $result|ConvertFrom-Json -NoEnumerate
}
function Invoke-ApplicationLab([string]$Method,[hashtable]$Request) {
    $json=ConvertTo-Json -InputObject $Request -Compress -Depth 8
    $reply=$json | & $cli --json call "binding.$Method" '-'
    $reply|ConvertFrom-Json -NoEnumerate
}
function Wait-SyncLab([string]$Binding,[string]$Phase,[scriptblock]$Check) {
    $clock=[Diagnostics.Stopwatch]::StartNew()
    do {
        $result=Invoke-ApplicationLab 'status' @{id=$Binding}
        if ($result.phase -eq $Phase -and (& $Check)){return $result}
        if($result.phase -in 'blocked','deletions','conflict','waiting_key'){throw "Unexpected $($result.phase) $($result.detail.reason)"}
        Start-Sleep -Milliseconds 300
    }while($clock.Elapsed.TotalSeconds -lt 120)
    throw "Expected $Phase, saw $($result.phase)"
}
function Stop-ApplicationLab {
    $runtime=Get-Content -Raw -LiteralPath "$env:ADP_HOME/runtime.json"|ConvertFrom-Json
    if (!$runtime.demo -or $runtime.pool -ne $status.pool -or $runtime.service){throw 'Refusing to stop a different service'}
    $proc=Get-Process -Id $runtime.pid
    $null=Invoke-PoolLab unmount
    $null=Invoke-PoolLab call pool.stop
    if(!$proc.WaitForExit(30000)){throw 'Lab still running'}
}
try {
    $source=(New-Item -ItemType Directory -Path "$test/local").FullName
    $target=[IO.Path]::Combine($volume,"同步-42")
    $filename='一起测试.bin'
    $localFile=Join-Path $source $filename
    $cloudFile=[IO.Path]::Combine($target,$filename)
    [IO.File]::WriteAllText($localFile,'start')
    $null=Invoke-PoolLab init --lab 2 --drive $Drive
    $status=Invoke-PoolLab mount
    if(!$status.demo -or !$status.mounted -or $status.volume -ne $volume -or $status.capabilities.bindings_v1 -ne 1){throw 'Unexpected test profile'}
    $preview=Invoke-ApplicationLab preview @{local=$source;cloud=$target;mode='sync'}
    if ((Test-Path -LiteralPath $target) -or $preview.delete -or $preview.upload -ne 5){throw 'Preview wrote data'}
    $b=Invoke-ApplicationLab apply @{token=$preview.token}
    $null=Wait-SyncLab $b.id ready {(Test-Path -LiteralPath $cloudFile) -and [IO.File]::ReadAllText($cloudFile) -eq 'start'}
    $before=(Invoke-PoolLab info $cloudFile).version
    $policy=Invoke-PoolLab status
    $null=Invoke-PoolLab call transfer.control (@{pool=$status.pool;revision=$policy.transfer_policy.revision;paused=$true}|ConvertTo-Json -Compress)
    [IO.File]::WriteAllText($localFile,'changes during background pause')
    $paused=Wait-SyncLab $b.id background_paused { [IO.File]::ReadAllText($cloudFile) -eq 'start' }
    if($paused.paused -or (Invoke-PoolLab info $cloudFile).version -ne $before){throw 'Background pause changed the binding or content'}
    $policy=Invoke-PoolLab status
    $null=Invoke-PoolLab call transfer.control (@{pool=$status.pool;revision=$policy.transfer_policy.revision;paused=$false}|ConvertTo-Json -Compress)
    $null=Wait-SyncLab $b.id ready { [IO.File]::ReadAllText($cloudFile) -eq 'changes during background pause' }
    $timer=[Diagnostics.Stopwatch]::StartNew()
    for ($i=1;$i -le 100;$i++) {
        $saving=Join-Path $source "save.tmp"
        [IO.File]::WriteAllText($saving,"v$i")
        [IO.File]::Move($saving,$localFile,$true)
    }
    $null=Wait-SyncLab $b.id ready {[IO.File]::ReadAllText($cloudFile) -eq 'v100'}
    $settle=$timer.ElapsedMilliseconds
    if((Get-ChildItem -LiteralPath $target -Force).Count -ne 1){throw 'Temporary save loop'}
    [IO.File]::WriteAllText($cloudFile,'external')
    $null=Wait-SyncLab $b.id ready {[IO.File]::ReadAllText($localFile) -eq 'external'}
    Stop-ApplicationLab
    [IO.File]::WriteAllText($localFile,'saved locally while unmounted')
    $status=Invoke-PoolLab mount
    $null=Wait-SyncLab $b.id ready {[IO.File]::ReadAllText($cloudFile) -eq 'saved locally while unmounted'}
    $detached=Invoke-ApplicationLab control @{id=$b.id;revision=$b.revision;action='detach';op=[guid]::NewGuid().ToString()}
    if(!$detached.detached -or !(Test-Path -LiteralPath $localFile) -or !(Test-Path -LiteralPath $cloudFile)){throw 'Detach lost data'}
    $profile=(New-Item -ItemType Directory -Path "$test/clean-cn").FullName
    [IO.File]::WriteAllText("$profile/hidden.txt",'synthetic backup')
    $kit=Join-Path $test 'fixture.age'
    $pw=[guid]::NewGuid().ToString('N')
    $pv=Invoke-ApplicationLab preview @{mode='hana';local=$profile;cloud='/backup'}
    $version=Invoke-ApplicationLab apply @{token=$pv.token;kit=$kit;passphrase=$pw}
    $null=Wait-SyncLab $version.id ready {$true}
    $history=Invoke-ApplicationLab versions @{id=$version.id}
    if($history.items.Count -ne 1 -or !$history.items[0].ready){throw 'Missing verified version'}
    $compat=$null
    if($LegacyBin){
        $old=Join-Path $LegacyBin 'adp.exe'
        $previous=& $old --json status | ConvertFrom-Json
        if ($previous.pool -ne $status.pool -or !$previous.demo) {throw 'Unexpected compatibility endpoint'}
        $params=@{pool=$status.pool;revision=$previous.transfer_policy.revision;transfer=@{up_bps=1048576;down_bps=0}}|ConvertTo-Json -Compress
        $null=& $old --json call settings.apply $params
        if ((Invoke-PoolLab status).transfer_policy.up_bps -ne 1048576) {throw 'Legacy policy update failed'}
        $rejected=$false
        $file=[IO.Path]::Combine($volume,'backup','unencrypted.txt')
        try {[IO.File]::WriteAllText($file,'unsafe path')}
        catch [UnauthorizedAccessException] {$rejected=$true}
        catch [IO.IOException] {$rejected=$true}
        if(!$rejected -or [IO.File]::Exists($file)){throw 'Archive accepted a foreign write'}
        $again=Invoke-ApplicationLab versions @{id=$version.id}
        if ($again.items.Count -ne 1 -or !$again.items[0].ready -or $again.items[0].id -ne $history.items[0].id) {throw 'Legacy settings lost an archive'}
        $compat=[ordered]@{cli=(Get-FileHash -LiteralPath $old).Hash;limit=1048576;archive=$true;writeDenied=$rejected}
    }
    $restore=Join-Path $test 'restored'
    $plan=Invoke-ApplicationLab restorePreview @{id=$version.id;target=$restore;version=$history.items[0].id}
    $restored=Invoke-ApplicationLab restore @{token=$plan.token}
    if(!$restored.restored -or [IO.File]::ReadAllText("$restore/hidden.txt") -ne 'synthetic backup'){throw 'Restore mismatch'}
    $null=Invoke-PoolLab backup-index
    $final=Invoke-PoolLab status
    if ($final.conflicts -or $final.pending){throw 'Outstanding work after sync'}
    $record=[pscustomobject]@{
        profile='lab-2';worker='no GUI';saves=100;convergence_ms=$settle;restarts=1
        external=$true;restore=$true;clean=$true;cli=(Get-FileHash -LiteralPath $cli).Hash
        legacy=$compat;pause_resume=$true
        daemon=(Get-FileHash -LiteralPath "$Bin/adpd.exe").Hash
    }
    $record | ConvertTo-Json | Set-Content -LiteralPath "$out/summary.json"
    $record
} finally {
    if($status.demo -and $status.volume -eq $volume -and (Test-Path -LiteralPath "$env:ADP_HOME/runtime.json")){Stop-ApplicationLab}
    if(Test-Path -LiteralPath "$env:ADP_HOME/daemon.log"){Copy-Item -LiteralPath "$env:ADP_HOME/daemon.log" -Destination "$out/daemon.log"}
    $env:ADP_HOME=$null
    $env:LOCALAPPDATA=$oldData
    $OutputEncoding=$oldEncoding
    $actual=(Resolve-Path -LiteralPath $test).Path
    if($actual -ceq (Join-Path $base $tag) -and $tag -cmatch '^adp-apps-[a-f0-9]{32}$' -and
        !(Test-Path -LiteralPath $volume) -and !(Get-ChildItem -LiteralPath $actual -Force -Recurse -Attributes ReparsePoint)){
        Remove-Item -LiteralPath $actual -Recurse -Force
    }
}
