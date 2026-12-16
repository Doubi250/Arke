# Called from acceptance.ps1 after its validation fence and receipt checks.
function Test-AcceptInspection {
    $s=Invoke-AcceptRpc pool.status
    $start=Invoke-AcceptRpc metrics.snapshot
    foreach ($a in $s.accounts) {
        $q=$a.quota
        Assert-Accept ($q.consistent -and $q.checked -eq $a.checked -and
            $null -ne $q.drive -and $null -ne $q.trash -and $q.drive_live+$q.trash -eq $q.drive -and
            $q.drive+$q.other -eq $a.used) 'quota fields and identity'
    }
    $usage=Invoke-AcceptRpc directory.usage @{path=$root}
    $logical=($usage.accounts | Measure-Object bytes -Sum).Sum
    Assert-Accept ($usage.files -eq 4 -and $usage.folders -eq 2 -and $logical -eq $usage.size -and $usage.accounts.Count -eq 2) 'local folder accounting'
    $scan=Invoke-AcceptRpc duplicate.start @{root=$root}
    try {
        $wait=[Diagnostics.Stopwatch]::StartNew()
        do {
            Assert-Accept ($wait.Elapsed.TotalSeconds -lt 30) 'duplicate report timeout'
            $page=Invoke-AcceptRpc duplicate.page @{report=$scan.report}
            if ($page.state -eq 'running'){Start-Sleep -Milliseconds 100}
        } while($page.state -eq 'running')
        Assert-Accept ($page.state -ceq 'done' -and $page.groups -eq 2 -and $page.bytes*2 -eq $usage.size) 'two verified duplicate groups'
        foreach($group in $page.items) {
            $items=Invoke-AcceptRpc duplicate.page @{report=$scan.report;group=$group.index}
            Assert-Accept ($items.items.Count -eq 2) 'two separate Drive objects'
            foreach($item in $items.items) {
                $where=Invoke-AcceptRpc duplicate.locate @{report=$scan.report;group=$group.index;index=$item.index}
                Assert-Accept ($where.path -ceq $item.path -and $where.path.StartsWith("$root\")) 'location verified'
            }
        }
    } finally {
        $null=Invoke-AcceptRpc duplicate.cancel @{report=$scan.report}
    }
    $after=Invoke-AcceptRpc metrics.snapshot
    Assert-Accept ($after.download.calls -eq $start.download.calls -and $after.upload.calls -eq $start.upload.calls) 'read-only analysis did no body transfers'
    Write-Host 'PASS quota, directory size, duplicate report and verified locations without hydration'
    Test-AcceptContent
    if($s.capabilities.shortcut_create_v1 -eq 1) {
        foreach($account in $s.accounts) {Test-AcceptLink $account.alias}
        $checked=Invoke-AcceptRpc directory.usage @{path=$root}
        Assert-Accept ($checked.files -eq 4 -and $checked.shortcuts -eq 2 -and $checked.size -eq $logical) 'shortcut bytes excluded'
    }
}

function Test-AcceptContent {
    $indexed=0
    $body=0
    $before=Invoke-AcceptRpc metrics.snapshot
    foreach($account in $status.accounts) {
        $alias=$account.alias
        $path="$root\Web\member-$alias.txt"
        $hits=Invoke-AcceptRpc search.content @{account=$alias;term="member-$alias.txt";root="$root\Web";limit=40}
        Assert-Accept ($hits.accounts.Count -eq 1 -and $hits.accounts[0].account -ceq $alias -and
            $hits.accounts[0].state -eq 'done' -and !($hits.items | Where-Object {$_.account -cne $alias -or $_.path -cne $path})) 'account scope'
        if ($hits.items.Count) {$indexed++}
        $other=Invoke-AcceptRpc search.content @{account=$alias;term="member-$alias.txt";root="$root\Merged";limit=40}
        Assert-Accept (!$other.items.Count -and $other.accounts[0].state -eq 'done') 'disjoint folder'
        if (!$status.demo) {
            $words=Invoke-AcceptRpc search.content @{account=$alias;term="Drive fixture $alias";root="$root\Web";limit=40}
            Assert-Accept ($words.accounts[0].state -eq 'done' -and !($words.items | Where-Object {$_.path -cne $path})) 'literal full-text scope'
            if($words.items.Count){$body++}
        }
    }
    $all=Invoke-AcceptRpc search.content @{term='同名';account='';root="$root\Merged";limit=40}
    Assert-Accept ($all.accounts.Count -eq 2 -and !($all.accounts | Where-Object state -ne 'done') -and
        !($all.items | Where-Object {!$_.path.StartsWith("$root\Merged\同名")})) 'merged full-text scope'
    if($status.demo){Assert-Accept ($indexed -eq 2 -and $all.items.Count -eq 2) 'indexed lab search'}
    $end=Invoke-AcceptRpc metrics.snapshot
    Assert-Accept ($end.download.calls -eq $before.download.calls) 'search never hydrates files'
    Write-Host "PASS explicit account and folder filtering. Indexed hits by member $indexed/2, merged $($all.items.Count)/2, body $body/2 (lab has names only)"
}

function Test-AcceptLink([string]$Alias) {
    $path="$root\Web\member-$Alias.txt"
    $source=Read-AcceptInfo $path
    $before=Invoke-AcceptRpc accept.inspectSample @{path=$path}
    $label="Native-$Alias"
    $argsLink=@{path=$path;pool=$status.pool;remote=$source.remote;id=$source.id;account=$Alias;folder=$root;name=$label;operation=[guid]::NewGuid().ToString('N')}
    $preview=Invoke-AcceptRpc shortcut.preview $argsLink
    Assert-Accept ($preview.state -ceq 'preview' -and $preview.name -ceq $label -and $preview.original -ceq "member-$Alias.txt" -and $preview.folder -ceq $root) 'confirmed physical destination preview'
    $argsLink.signature=$preview.signature
    $argsLink.check_only=$preview.existing
    $result=Invoke-AcceptRpc shortcut.create $argsLink
    Assert-Accept ($result.state -ceq 'confirmed') "shortcut receipt $($result.state) $($result.receipt)"
    $argsLink.check_only=$true
    $again=Invoke-AcceptRpc shortcut.create $argsLink
    Assert-Accept ($again.state -ceq 'confirmed' -and $again.remote -ceq $result.remote) 'repeat uses the original Drive ID'
    $url="$root\$label.url"
    Wait-AcceptIndex { [IO.File]::Exists($url) } 'native shortcut'
    $link=Read-AcceptInfo $url
    $native=Invoke-AcceptRpc accept.inspectSample @{path=$url}
    $parent=(Read-AcceptOrigin $root).origins | Where-Object alias -CEQ $Alias
    $actual=Invoke-AcceptRpc shortcut.resolve @{pool=$status.pool;remote=$link.remote;path=$url;id=$link.id}
    $after=Invoke-AcceptRpc accept.inspectSample @{path=$path}
    Assert-Accept ($actual.state -ceq 'available' -and $actual.target -ceq $before.id -and $actual.path -ceq $path -and
        $native.mime -ceq 'application/vnd.google-apps.shortcut' -and $native.target -ceq $before.id -and
        $native.id -ceq $result.remote -and $native.name -ceq $label -and $native.parents.Count -eq 1 -and
        $native.parents[0] -ceq $parent.id -and $link.readonly -and $link.account -ceq $Alias -and
        [IO.File]::ReadAllText($url).StartsWith('[InternetShortcut]')) 'single-parent native link and read-only projection'
    Assert-Accept (($before|ConvertTo-Json -Compress) -ceq ($after|ConvertTo-Json -Compress) -and
        $before.permissions -and $before.hash -and (Read-AcceptInfo $path).cached -eq $source.cached) 'original metadata, ACL and cache unchanged'
    Write-Host "PASS member $Alias native shortcut receipt, target, ACL digest, .url, duplicate suppression"
}

function Test-AcceptVersions([string]$Path,[string]$ReceiptHash){
    $node=Read-AcceptInfo $Path
    $rows=Invoke-AcceptRpc file.revisions @{id=$node.id}
    $current=@($rows|Where-Object availability -ceq 'current')
    $kept=@($rows|Where-Object availability -ceq 'kept')
    Assert-Accept ($current.Count -eq 1 -and $current[0].canSave -and $current[0].object -ceq $node.remote -and
        !($rows | Where-Object {$_.canSave -and $_.availability -notin 'current','kept'})) 'version action eligibility'
    $scratchFile=Join-Path $Scratch ('adp-revision-'+[guid]::NewGuid().ToString('N')+'.txt')
    try {
        $copy=@{id=$node.id;object=$node.remote;to=$scratchFile;revision=$current[0].id}
        $null=Invoke-AcceptRpc file.download $copy
        Assert-Accept ((Get-AcceptHash $scratchFile) -eq $ReceiptHash) 'current revision verified copy'
        $PSNativeCommandUseErrorActionPreference=$false
        $null=& $cli --json call file.download ($copy|ConvertTo-Json -Compress) 2>&1
        Assert-Accept ($LASTEXITCODE -ne 0 -and (Get-AcceptHash $scratchFile) -eq $ReceiptHash) 'existing destination protected'
    } finally {
        if ([IO.File]::Exists($scratchFile)){Remove-Item -LiteralPath $scratchFile}
    }
    if ($kept.Count) {
        $sample=$kept[0]
        $prior=Join-Path $Scratch ('adp-historical-'+[guid]::NewGuid().ToString('N')+'.txt')
        try {
            $null=Invoke-AcceptRpc file.revision @{id=$node.id;object=$node.remote;to=$prior;revision=$sample.id}
            $algorithm=if($sample.sha256Checksum){'SHA256'}else{'MD5'}
            $digest=if($sample.sha256Checksum){$sample.sha256Checksum}else{$sample.md5Checksum}
            Assert-Accept ((Get-FileHash -LiteralPath $prior -Algorithm $algorithm).Hash -eq $digest -and
                (Get-Item -LiteralPath $prior).Length -eq $sample.size) 'retained historical receipt'
        } finally {
            if ([IO.File]::Exists($prior)){Remove-Item -LiteralPath $prior}
        }
    }
    Write-Host "PASS version list $($rows.Count), current copy and collision. Already retained historical versions $($kept.Count)"
}

function Clear-AcceptLinks($Registry) {
    $links=@($Registry|Where-Object digest -Like 'shortcut:*')
    if (!$links.Count) {return}
    $removed=Invoke-AcceptRpc accept.trashShortcuts
    Assert-Accept ($removed.checked -eq $links.Count) 'registered shortcut trash receipts'
    foreach ($r in $links) {
        $path=Join-Path $root ($r.name+'.url')
        Wait-AcceptIndex {![IO.File]::Exists($path)} 'trash shortcut'
        $orig=Invoke-AcceptRpc accept.inspectSample @{path="$root\Web\member-$($r.account).txt"}
        $registered=@($Registry|Where-Object id -CEQ $orig.id)
        Assert-Accept ($registered.Count -eq 1 -and $registered[0].digest -eq $orig.hash -and
            "shortcut:$($orig.id)" -ceq $r.digest) 'original survived shortcut removal'
    }
    Write-Host "PASS $($links.Count) registered links in trash, originals unchanged"
}
