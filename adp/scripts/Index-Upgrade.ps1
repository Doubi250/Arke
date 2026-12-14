# Used only for a stopped service or a disposable test profile. All paths
# are derived by the installer, never supplied by the management pipe.
function Get-AdpIndexFormat([string]$Tool,[string]$State) {
    $index=Join-Path $State 'metadata\pool.db'
    $info=& $Tool --json index-info --file $index | ConvertFrom-Json
    if ($LASTEXITCODE -or $info.compatible -ne $true -or $info.schema -gt $info.maximum) {
        throw 'The selected service cannot open this index. Keep the installed binaries and data together.'
    }
    return $info
}

function Save-AdpClosedIndex([string]$State,[string]$Saved) {
    $meta=Join-Path $State 'metadata'
    $closed=New-Item -ItemType Directory -Path (Join-Path $Saved 'closed')
    $nonce=[guid]::NewGuid().ToString('N')
    $checks=[ordered]@{}
    foreach ($file in 'pool.db','pool.db-wal','pool.db-journal') {
        $src=Join-Path $meta $file
        if ($file -ne 'pool.db' -and !(Test-Path -LiteralPath $src)) {continue}
        Copy-Item -LiteralPath $src -Destination $closed.FullName
        $checks[$file]=(Get-FileHash -LiteralPath $src).Hash
    }
    $point=[pscustomobject]@{nonce=$nonce;files=$checks}
    $point | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $Saved 'point.json') -Encoding utf8NoBOM
    $pending=Join-Path $meta 'upgrade.pending'
    if (Test-Path -LiteralPath $pending) {throw 'An interrupted upgrade needs inspection first'}
    $nonce | Set-Content -LiteralPath $pending -Encoding ascii
    return $point
}

function Restore-AdpClosedIndex([string]$State,[string]$Saved,$Point) {
    $meta=Join-Path $State 'metadata'
    $pending=Join-Path $meta 'upgrade.pending'
    if (!(Test-Path -LiteralPath $pending -PathType Leaf) -or
        (Get-Content -LiteralPath $pending -Raw).Trim() -cne $Point.nonce) {
        throw "Recovery or writes may have started. The matching candidate and its data were retained. Inspect $Saved before restarting."
    }
    $closed=Join-Path $Saved 'closed'
    foreach ($file in $Point.files.Keys) {
        if ((Get-FileHash -LiteralPath (Join-Path $closed $file)).Hash -cne $Point.files[$file]) {
            throw "Damaged pre-upgrade snapshot. State preserved for inspection in $Saved"
        }
    }
    $attempt=New-Item -ItemType Directory -Path (Join-Path $Saved 'attempt')
    foreach ($file in 'pool.db','pool.db-wal','pool.db-shm','pool.db-journal') {
        $path=Join-Path $meta $file
        if (Test-Path -LiteralPath $path) {Move-Item -LiteralPath $path -Destination $attempt.FullName}
    }
    foreach ($file in $Point.files.Keys) {
        Copy-Item -LiteralPath (Join-Path $closed $file) -Destination $meta
    }
    Move-Item -LiteralPath $pending -Destination $attempt.FullName
}
