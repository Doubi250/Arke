#requires -Version 7.4
# Requires a validation profile. All mutations are restricted to an isolated,
# per-installation, service-registered folder. Native Drive IDs stay local.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Bin,
    [Parameter(Mandatory)][ValidatePattern('^[D-Z]$')][string]$Drive,
    [ValidateSet('all','functional','inspection','content','benchmark','cleanup')][string]$Phase='all',
    [ValidateRange(1,1024)][int]$MiB=32,
    [ValidateRange(1,15)][int]$Trials=1,
    [ValidateRange(0,35)][int]$Offset=0,
    [string]$Member='A',
    [string]$Scratch=[IO.Path]::GetTempPath(),
    [string]$Report
)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$cli=Join-Path (Resolve-Path -LiteralPath $Bin).Path 'adp.exe'
$volume=$Drive+':\'
function Invoke-AcceptRpc([string]$Method,[hashtable]$Body=@{}) {
    $result=& $cli --json call $Method ($Body|ConvertTo-Json -Compress -Depth 8)
    if ($LASTEXITCODE) {throw "RPC $Method failed"}
    $result | ConvertFrom-Json -NoEnumerate
}
function Assert-Accept([bool]$Ok,[string]$Reason) {
    if (!$Ok) {throw "FAIL $Reason"}
}
function Read-AcceptInfo([string]$Path) {Invoke-AcceptRpc file.status @{path=$Path}}
function Read-AcceptOrigin([string]$Path) {Invoke-AcceptRpc accept.receipt @{path=$Path}}
function Wait-AcceptInfo([string]$Id,[string]$State='clean') {
    $deadline=[datetime]::UtcNow.AddMinutes(30)
    do {
        $n=Invoke-AcceptRpc file.status @{id=$Id}
        if ($n.state -eq $State) {return $n}
        if ($n.state -in 'conflict','blocked','retry','removed','replaced') {throw "Unexpected transfer state $($n.state). Inspect the private transfer log."}
        if ([datetime]::UtcNow -gt $deadline) {throw "Timed out waiting for $State ($($n.state))"}
        Start-Sleep -Milliseconds 150
    } while ($true)
}
function Complete-AcceptWrite([string]$Path) {
    $n=Read-AcceptInfo $Path
    if ($n.state -ne 'clean') {
        $null=Invoke-AcceptRpc file.sync @{id=$n.id}
        $n=Wait-AcceptInfo $n.id
    }
    return $n
}
function Get-AcceptHash([string]$Path) {(Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash}
function Wait-AcceptIndex([scriptblock]$Visible,[string]$Operation) {
    # A successful direct API write may precede its entry in changes.list.
    # Wait outside the measured transfers. Never repeat a rename or an upload.
    $elapsed=[Diagnostics.Stopwatch]::StartNew()
    $PSNativeCommandUseErrorActionPreference=$false
    while (!(& $Visible)) {
        Assert-Accept ($elapsed.Elapsed.TotalSeconds -lt 120) "Drive change not visible after $Operation"
        Start-Sleep -Milliseconds 900
        if (& $Visible) {break}
        $poll=& $cli --json call pool.refresh '{}' 2>&1
        if ($LASTEXITCODE) {
            $reason=($poll -join [Environment]::NewLine).Trim()
            if ($reason -cnotmatch '^Error: [A-Za-z0-9_-]+: sync already active(, [A-Za-z0-9_-]+: sync already active)*$') {throw $reason}
        }
    }
    if ($elapsed.Elapsed.TotalSeconds -ge 0.9) {
        Write-Host ("Observed {0} after {1:F1}s" -f $Operation,$elapsed.Elapsed.TotalSeconds)
    }
}
function Initialize-AcceptSeed {
    # The server checks its fused root after registering both sets. If the
    # change feed has not caught up, recheck the existing ten receipts once.
    $PSNativeCommandUseErrorActionPreference=$false
    $result=& $cli --json call accept.seed '{}' 2>&1
    if (!$LASTEXITCODE) {return ($result|ConvertFrom-Json)}
    $reason=($result -join [Environment]::NewLine).Trim()
    if ($reason -notin 'Error: entity not found','Error: wrong fused root') {throw $reason}
    $journal=Join-Path $env:ADP_HOME (('validation-'+(Split-Path -Leaf $root).Substring(10))+'\receipts.json')
    $registered=Get-Content -LiteralPath $journal -Raw|ConvertFrom-Json
    if ($registered.Count -ne 10 -or ($registered|Where-Object {!$_.version})) {throw $reason}
    Wait-AcceptIndex { [IO.File]::Exists("$root\Merged\同名 (2).txt") -and [IO.File]::Exists("$root\Web\member-$Member.txt") } 'seed'
    Invoke-AcceptRpc accept.seed
}
function Test-AcceptLanes([string]$Second) {
    $policy=(Invoke-AcceptRpc pool.status).transfer_policy
    Assert-Accept (!$policy.paused) 'start with a running validation queue'
    $folder="$root\Merged"
    $cold="$root\Web\member-$Member.txt"
    $reply=Invoke-AcceptRpc transfer.control @{pool=$status.pool;revision=$policy.revision;paused=$true}
    try {
        $reply=Invoke-AcceptRpc settings.apply @{pool=$status.pool;revision=$reply.policy.revision;transfer=@{up_bps=65536;down_bps=65536}}
        Assert-Accept ($reply.policy.paused -and $reply.policy.down_bps -eq 65536 -and $reply.policy.up_bps -eq 65536) 'both background limits active'
        $info=Read-AcceptInfo $cold
        Assert-Accept ($info.cached -eq 0) 'cold validation fixture'
        $start=Invoke-AcceptRpc transfer.summary
        Assert-Accept ([IO.File]::ReadAllText($cold) -ceq "Drive fixture $Member") 'cold foreground read'
        $read=Invoke-AcceptRpc transfer.summary
        Assert-Accept ([IO.File]::ReadAllText($cold) -ceq "Drive fixture $Member") 'hot foreground read'
        $hit=Invoke-AcceptRpc transfer.summary
        Assert-Accept ($read.foreground.down_bytes-$start.foreground.down_bytes -eq $info.size -and $hit.foreground.down_bytes -eq $read.foreground.down_bytes) 'only the cold foreground bytes counted'
        $null=Invoke-AcceptRpc file.release @{path=$folder}
        $batch=Invoke-AcceptRpc pin.enqueue @{pool=$status.pool;operation=[guid]::NewGuid().ToString('N');paths=@($folder)}
        Assert-Accept ($batch.accepted -eq 2) 'both members queued in one offline batch'
        $deadline=[datetime]::UtcNow.AddMinutes(2)
        do {
            $progress=Read-AcceptInfo $folder
            if ($progress.offline_ready) {break}
            Assert-Accept ([datetime]::UtcNow -lt $deadline) 'offline batch completion during pause'
            Start-Sleep -Milliseconds 150
        } while ($true)
        $finish=Invoke-AcceptRpc transfer.summary
        Assert-Accept ($progress.offline_files -eq 2 -and $finish.manual.down_bytes -gt $start.manual.down_bytes -and $finish.background.down_bytes -eq $start.background.down_bytes) 'manual bytes bypass background pause'
        $null=Invoke-AcceptRpc file.pin @{path=$folder;enabled=$false}
        [IO.File]::WriteAllText($Second,'overwrite through the numbered Windows path')
        $saved=Read-AcceptInfo $Second
        $pending=Invoke-AcceptRpc pool.status
        Assert-Accept ($pending.mounted -and $pending.online -and $pending.transfer_policy.paused -and $pending.pending -eq 1 -and $saved.state -ne 'clean' -and
            [IO.File]::ReadAllText($Second) -ceq 'overwrite through the numbered Windows path') 'local close queued exactly once during pause'
    } finally {
        try {
            $reply=Invoke-AcceptRpc settings.apply @{pool=$status.pool;revision=$reply.policy.revision;transfer=@{up_bps=$policy.up_bps;down_bps=$policy.down_bps}}
        } finally {
            $null=Invoke-AcceptRpc transfer.control @{pool=$status.pool;revision=$reply.policy.revision;paused=$false}
        }
    }
    $null=Wait-AcceptInfo $saved.id
    Write-Host 'PASS foreground cold read, cache hit, whole-folder manual download, queued local save and background resume'
}
. "$PSScriptRoot/inspect-samples.ps1"
function Test-AcceptFusion {
    $seed=Initialize-AcceptSeed
    Assert-Accept ($seed.root -ceq $root -and $seed.members -eq 2 -and ($seed.registered -eq 10 -or ($seed.registered -eq 12 -and $status.capabilities.shortcut_create_v1 -eq 1))) 'native My Drive fixtures'
    $first="$root\Merged\同名.txt"
    $second="$root\Merged\同名 (2).txt"
    Wait-AcceptIndex { [IO.File]::Exists($first) -and [IO.File]::Exists($second) -and [IO.File]::Exists("$root\Web\member-$Member.txt") } 'both sources'
    if($status.capabilities.directory_usage_v1 -eq 1 -and ($seed.registered -eq 10 -or $Phase -eq 'inspection')) {
        Test-AcceptInspection
    }
    if($Phase -eq 'inspection'){return}
    $a=Read-AcceptInfo $first
    $b=Read-AcceptInfo $second
    Assert-Accept ($a.account -ne $b.account -and $a.remote -ne $b.remote -and !$a.readonly -and !$b.readonly) 'distinct writable accounts'
    foreach ($n in $a,$b) {
        Assert-Accept ([IO.File]::ReadAllText($n.path) -ceq ('Drive fixture '+$n.account)) 'direct fixture content'
    }
    $before=(Read-AcceptOrigin $second).origins[0]
    Test-AcceptLanes $second
    $edited=Complete-AcceptWrite $second
    $after=(Read-AcceptOrigin $second).origins[0]
    Assert-Accept ($after.id -ceq $before.id -and $after.alias -ceq $b.account -and $after.parent -ceq $before.parent -and
        $after.name -ceq '同名.txt' -and $after.hash -eq (Get-AcceptHash $second) -and $after.hash -ne $before.hash -and $edited.remote -ceq $b.remote) 'edit preserved Drive ID, parent, name, bytes and owner'
    Write-Host 'PASS native Drive fusion and numbered original write-back'
    if ($status.capabilities.revision_save_v1 -eq 1){Test-AcceptVersions $second $after.hash}
    $members=(Read-AcceptOrigin "$root\Web").origins
    $null=Invoke-AcceptRpc accept.webRename @{alias=$Member}
    Wait-AcceptIndex { [IO.File]::Exists("$root\Web-renamed\member-$Member.txt") } 'single-account rename'
    $split=(Read-AcceptOrigin "$root\Web-renamed").origins
    $stay=(Read-AcceptOrigin "$root\Web").origins
    Assert-Accept ($split.Count -eq 1 -and $split[0].alias -ceq $Member -and $stay.Count -eq 1 -and $stay[0].alias -cne $Member -and
        $stay[0].name -ceq 'Web' -and [IO.File]::Exists("$root\Web-renamed\member-$Member.txt") -and ![IO.File]::Exists("$root\Web\member-$Member.txt")) 'independent external rename'
    $null=Invoke-AcceptRpc accept.webRename @{alias=$Member;undo=$true}
    Wait-AcceptIndex { [IO.File]::Exists("$root\Web\member-$Member.txt") -and ![IO.Directory]::Exists("$root\Web-renamed") } 'single-account restore'
    $back=(Read-AcceptOrigin "$root\Web").origins
    Assert-Accept ($back.Count -eq 2 -and !($members.id | Where-Object {$_ -cnotin $back.id}) -and ![IO.Directory]::Exists("$root\Web-renamed")) 'external refusion'
    Write-Host 'PASS single-account API rename, split and re-merge'
    $prior=(Read-AcceptOrigin "$root\Merged").origins
    [IO.Directory]::Move("$root\Merged","$root\Renamed")
    $null=Complete-AcceptWrite "$root\Renamed"
    $renamed=(Read-AcceptOrigin "$root\Renamed").origins
    Assert-Accept ($renamed.Count -eq 2 -and !($renamed | Where-Object {$_.name -cne 'Renamed' -or $_.id -cnotin $prior.id})) 'fused rename'
    [IO.Directory]::Move("$root\Renamed","$root\Web\Renamed")
    $null=Complete-AcceptWrite "$root\Web\Renamed"
    $moved=(Read-AcceptOrigin "$root\Web\Renamed").origins
    Assert-Accept ($moved.Count -eq 2) 'fused move'
    foreach ($r in $moved) {
        $dest=$members | Where-Object alias -CEQ $r.alias
        Assert-Accept ($r.parent -ceq $dest.id -and $r.id -cin $prior.id) 'move to correct physical parent'
    }
    Write-Host 'PASS both cloud folders renamed and moved in place'
    $path="$root\Web\Renamed\同名 (2).txt"
    $n=Read-AcceptInfo $path
    Assert-Accept ($n.remote -ceq $b.remote) 'numbered entry stable through move'
    [IO.File]::Delete($path)
    $null=Invoke-AcceptRpc file.sync @{id=$n.id}
    $null=Wait-AcceptInfo $n.id 'trashed'
    $removed=(Invoke-AcceptRpc accept.receipt @{id=$n.id}).origins
    Assert-Accept ($removed.Count -eq 1 -and $removed[0].trashed -and $removed[0].id -ceq $b.remote) 'cloud trash receipt'
    $null=Invoke-AcceptRpc trash.restore @{id=$n.id}
    $null=Complete-AcceptWrite $path
    $restored=(Read-AcceptOrigin $path).origins[0]
    Assert-Accept (!$restored.trashed -and $restored.id -ceq $b.remote -and (Get-AcceptHash $path) -eq $after.hash) 'same object restore'
    Write-Host 'PASS native trash and restore of the edited version'
}
function Copy-AcceptBytes([string]$Source,[string]$Target) {
    $buf=[byte[]]::new(1MB)
    $count=0L
    $epoch=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
    $watch=[Diagnostics.Stopwatch]::StartNew()
    # Strings in the sixth position bind to the Boolean useAsync overload.
    # Use the same sequential access hint as the desktop copy control.
    $hint=[IO.FileOptions]::SequentialScan
    $inputFile=[IO.FileStream]::new($Source,'Open','Read','Read',1,$hint)
    try {
        $outputFile=[IO.FileStream]::new($Target,'CreateNew','Write','None',1,$hint)
        try {
            while (($n=$inputFile.Read($buf)) -gt 0) {
                if (!$count) {$first=$watch.Elapsed.TotalMilliseconds}
                $outputFile.Write($buf,0,$n)
                $count+=$n
            }
            $outputFile.Flush($true)
        } finally {$outputFile.Dispose()}
    } finally {$inputFile.Dispose()}
    $watch.Stop()
    Assert-Accept ($count -eq $MiB*1MB) 'copy length'
    return @{epoch=$epoch;seconds=$watch.Elapsed.TotalSeconds;first_ms=$first}
}
function Get-AcceptMedia($Before,$After,$Epoch=$null) {
    if (!$After.media) {return}
    $data=[ordered]@{}
    foreach($key in 'opens','bytes','retries','stalls','first_byte_us','waiting_us','headers_ms','connections','connect_us','permit_us','resumed_bytes','downstream_us','upload_body'){
        $data[$key]=$After.media.$key-$Before.media.$key
    }
    if ($null -ne $After.media.identity_checks) {
        foreach ($key in 'identity_checks','identity_stalls','identity_us','identity_connections') {
            $data[$key]=$After.media.$key-$Before.media.$key
        }
    }
    if ($data.opens -gt 0) {
        $data.last_gap_us=$After.media.last_gap_us
        $data.cache_ms=($After.cache_fill.ns-$Before.cache_fill.ns)/1e6
        $data.extra_bytes=[math]::Max(0L,([long]$data.bytes-[long]$payload.bytes))
    }
    if ($null -ne $Epoch -and $data.upload_body) {
        $data.upload_first_ms=$After.media.upload_first_ms-$Epoch
        $data.extra_upload=[math]::Max(0L,([long]$data.upload_body-[long]$payload.bytes))
    }
    return $data
}
function Measure-AcceptUpload([int]$Index) {
    $path="$root\via-$Member-$Index.bin"
    $start=Invoke-AcceptRpc metrics.snapshot
    $write=Copy-AcceptBytes $payload.source $path
    $node=Read-AcceptInfo $path
    $committed=Wait-AcceptInfo $node.id
    $end=Invoke-AcceptRpc metrics.snapshot
    $receipt=(Read-AcceptOrigin $path).origins
    Assert-Accept ($receipt.Count -eq 1 -and $receipt[0].alias -ceq $Member -and !$receipt[0].trashed -and
        $receipt[0].size -eq $payload.bytes -and $receipt[0].hash -eq $payload.sha256 -and $committed.remote -ceq $receipt[0].id) 'background upload receipt'
    # The persisted sync timestamp is taken after provider confirmation and
    # checksum verification. Exclude polling overhead and a redundant GET.
    $seconds=($committed.synced-$write.epoch)/1000.0
    Assert-Accept ($seconds -gt 0) 'monotonic receipt time'
    return @{seconds=$seconds;stage_s=$write.seconds;first_ms=$write.first_ms;media=(Get-AcceptMedia $start $end $write.epoch);remote_s=($end.remote_upload.ns-$start.remote_upload.ns)/1e9;hash_s=($end.upload_digest.ns-$start.upload_digest.ns)/1e9}
}
function Measure-AcceptDownload([string]$Path) {
    $fresh=Read-AcceptInfo $Path
    Assert-Accept ($fresh.cached -eq 0 -and $fresh.account -ceq $Member -and $fresh.size -eq $payload.bytes) 'cold unpinned source'
    $scratchFile=Join-Path $Scratch ('adp-download-'+[guid]::NewGuid().ToString('N')+'.bin')
    $start=Invoke-AcceptRpc metrics.snapshot
    try {
        $read=Copy-AcceptBytes $Path $scratchFile
        $end=Invoke-AcceptRpc metrics.snapshot
        $bytes=$end.download.bytes-$start.download.bytes
        Assert-Accept ((Get-AcceptHash $scratchFile) -eq $payload.sha256 -and $bytes -ge $payload.bytes) 'mounted cold download hash and network bytes'
        $streams=$end.sequence.calls-$start.sequence.calls
        $ranges=$end.range_fetch.calls-$start.range_fetch.calls
        return @{seconds=$read.seconds;first_ms=$read.first_ms;download_bytes=$bytes;requests=$streams+$ranges
            streams=$streams;ranges=$ranges;blocks=$end.download.calls-$start.download.calls;media=(Get-AcceptMedia $start $end)}
    } finally {
        if ([IO.File]::Exists($scratchFile)) {Remove-Item -LiteralPath $scratchFile}
    }
}
function Measure-AcceptTransfers {
    $targetVolume=[IO.Path]::GetPathRoot((Resolve-Path -LiteralPath $Scratch).Path)
    Assert-Accept ($targetVolume -ne $volume -and $targetVolume -eq [IO.Path]::GetPathRoot($status.settings.cache)) 'choose a local scratch folder on the cache volume'
    $null=Invoke-AcceptRpc directory.bind @{alias=$Member;path=$root}
    $payload=Invoke-AcceptRpc accept.source @{mib=$MiB}
    Assert-Accept ((Get-AcceptHash $payload.source) -eq $payload.sha256) 'source hash'
    $runtime=Get-Content -LiteralPath "$env:ADP_HOME\runtime.json" -Raw | ConvertFrom-Json
    $daemon=(Get-Process -Id $runtime.pid).Path
    Assert-Accept ($runtime.pool -ceq $status.pool -and $runtime.mounted -and $daemon) 'test daemon identity'
    $daemonHash=(Get-FileHash -LiteralPath $daemon).Hash
    $cliHash=(Get-FileHash -LiteralPath $cli).Hash
    Assert-Accept ($daemonHash -eq (Get-FileHash -LiteralPath "$Bin\adpd.exe").Hash) 'installed service differs from candidate'
    $runs=@()
    for ($i=$Offset; $i -lt $Trials+$Offset; $i++) {
        $q=@{alias=$Member;index=$i}
        if ($i%2) {$upload=Measure-AcceptUpload $i}
        $beforeUp=Invoke-AcceptRpc metrics.snapshot
        $direct=Invoke-AcceptRpc accept.upload $q
        $directUp=Get-AcceptMedia $beforeUp (Invoke-AcceptRpc metrics.snapshot) $direct.epoch
        Assert-Accept ($direct.sha256 -eq $payload.sha256 -and $direct.bytes -eq $payload.bytes) 'direct upload hash'
        Wait-AcceptIndex { [IO.File]::Exists($direct.path) } 'direct sample'
        if (!($i%2)) {$upload=Measure-AcceptUpload $i}
        if (!($i%2)) {$download=Measure-AcceptDownload $direct.path}
        $beforeDown=Invoke-AcceptRpc metrics.snapshot
        $straight=Invoke-AcceptRpc accept.download $q
        $directDown=Get-AcceptMedia $beforeDown (Invoke-AcceptRpc metrics.snapshot)
        Assert-Accept ($straight.sha256 -eq $payload.sha256 -and $straight.bytes -eq $payload.bytes) 'direct download hash'
        if ($i%2) {$download=Measure-AcceptDownload $direct.path}
        $pair=[ordered]@{
            round=$i;member=$Member;simulated=$status.demo;MiB=$MiB;sha256=$payload.sha256;binary=$cliHash;daemon=$daemonHash
            direct_upload=$directUp;direct_download=$directDown
            upload=$upload;direct_up_s=$direct.seconds;T4=100*$direct.seconds/$upload.seconds
            download=$download;direct_down_s=$straight.seconds;T3=100*$straight.seconds/$download.seconds
        }
        $runs+=$pair
        Write-Host ('PASS hashes (round {0}, {1} MiB). T3 {2:F2}%, T4 {3:F2}%' -f $i,$MiB,$pair.T3,$pair.T4)
        if ($Report) {ConvertTo-Json -InputObject $runs -Depth 8 | Set-Content -LiteralPath $Report -Encoding utf8NoBOM}
    }
}
function Clear-AcceptSamples {
    # Restrict removal to registered provider IDs, preflight every node,
    # and never use recursive Windows deletion or permanent Drive deletion.
    $registry=Join-Path $env:ADP_HOME (('validation-'+(Split-Path -Leaf $root).Substring(10))+'\receipts.json')
    $registered=Get-Content -LiteralPath $registry -Raw | ConvertFrom-Json
    if ([IO.Directory]::Exists($root)) {
        Clear-AcceptLinks $registered
        $known=@()
        $items=@(Get-ChildItem -LiteralPath $root -Recurse -Force)+@(Get-Item -LiteralPath $root)
        foreach ($entry in $items) {
            $path=$entry.FullName
            $n=Read-AcceptInfo $path
            $record=Read-AcceptOrigin $path
            Assert-Accept ($record.state -eq 'clean' -and $record.origins.Count -gt 0) 'pending or unbound item under sample root'
            foreach ($origin in $record.origins) {
                $match=@($registered | Where-Object {$_.id -ceq $origin.id -and $_.account -ceq $origin.alias})
                Assert-Accept ($match.Count -eq 1 -and !$origin.trashed) 'unregistered entry, stopping cleanup'
            }
            $known+=[pscustomobject]@{path=$path;id=$n.id;dir=$n.dir;version=$n.version}
        }
        foreach ($item in ($known | Sort-Object {$_.path.Length} -Descending)) {
            $live=Read-AcceptInfo $item.path
            Assert-Accept ($live.id -ceq $item.id -and $live.state -eq 'clean' -and ($item.dir -or $live.version -ceq $item.version)) 'sample identity or version changed'
            if ($item.dir) {[IO.Directory]::Delete($item.path,$false)} else {[IO.File]::Delete($item.path)}
            $null=Invoke-AcceptRpc file.sync @{id=$item.id}
            $null=Wait-AcceptInfo $item.id 'trashed'
        }
    }
    $done=Invoke-AcceptRpc accept.complete
    $health=Invoke-AcceptRpc doctor
    Assert-Accept ($done.ok -and $done.checked -eq $registered.Count -and $health.integrity -eq 'ok' -and !$health.missing_writes.Count -and !(Invoke-AcceptRpc pool.status).pending) 'final cloud trash and integrity'
    Write-Host "PASS $($done.checked) registered objects in provider trash, queue empty, index intact"
}
$status=Invoke-AcceptRpc pool.status
$root=$status.validation_root
Assert-Accept ($status.volume -eq $volume -and $status.mounted -and $status.online -and $status.accounts.Count -eq 2 -and
    $root -cmatch ('^'+$Drive+':\\ADP-check-[a-f0-9-]{36}$') -and !$status.pending -and !$status.conflicts -and
    $Member -cin $status.accounts.alias -and !($status.accounts|Where-Object {!$_.full_scope -or $_.health -ne 'ready'})) 'mounted and healthy two-member validation pool required'
Assert-Accept ($status.settings.write_mode -eq 'local') 'use local-first mode for this control'
if ($status.demo) {
    $blocked=$false
    try {[IO.File]::WriteAllText($root+'-outside.txt','write fence probe')}
    catch [System.UnauthorizedAccessException] {$blocked=$true}
    Assert-Accept $blocked 'sibling write fence'
}
if ($Phase -in 'functional','inspection','all') {Test-AcceptFusion}
if ($Phase -eq 'content') {Test-AcceptContent}
if ($Phase -in 'benchmark','all') {Measure-AcceptTransfers}
if ($Phase -in 'cleanup','all') {Clear-AcceptSamples}
