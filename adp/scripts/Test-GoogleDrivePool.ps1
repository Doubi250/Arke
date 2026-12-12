#requires -Version 7.4
<#
.SYNOPSIS
  Verify two authenticated accounts with new, generated test data in an isolated directory.
.DESCRIPTION
  Requires a running, online pool. Does not read or modify existing user files.
  By default the two test files remain available for inspection. -Cleanup moves
  only the new objects to the Drive trash after a successful round trip.
#>
[CmdletBinding()]
param(
    [string]$Bin = $PSScriptRoot,
    [string]$First,
    [string]$Second,
    [switch]$Cleanup,
    [switch]$AllowLab
)
$ErrorActionPreference = 'Stop'
$cli = (Resolve-Path -LiteralPath (Join-Path $Bin 'adp.exe')).Path
function Invoke-DrivePool {
    $result = & $cli --json @args
    if ($LASTEXITCODE) {throw "ADP failed to run $($args[0])"}
    return ($result | ConvertFrom-Json -NoEnumerate)
}
function Wait-DriveCommit([string]$Path) {
    $deadline = [datetime]::UtcNow.AddMinutes(5)
    do {
        $entry = Invoke-DrivePool info $Path
        if ($entry.state -eq 'clean' -and $entry.remote) {return $entry}
        if ($entry.state -in 'blocked','conflict') {throw "$Path $($entry.state) $($entry.message)"}
        Start-Sleep -Milliseconds 600
    } while ([datetime]::UtcNow -lt $deadline)
    throw "Timed out while committing $Path"
}
function Get-TestDigest([byte[]]$Data) {
    return [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($Data))
}
$summary = Invoke-DrivePool status
if (!$summary.online -or $summary.volume -notmatch '^[D-Z]:\\$') {throw 'Mount an online pool first'}
if ($summary.demo -and !$AllowLab) {throw 'This test expects actual Google accounts. Use -AllowLab only for lab validation.'}
$ready = @($summary.accounts | ForEach-Object {$_} | Where-Object { $_.status -in 'ready','low' -and $_.available -gt 12MB })
if (!$First) {$First = $ready[0].alias}
if (!$Second) {$Second = ($ready | Where-Object alias -ne $First | Select-Object -First 1).alias}
if (!$First -or !$Second -or $First -eq $Second -or $First -notin $ready.alias -or $Second -notin $ready.alias) {
    throw 'Two different writable accounts with at least 12 MiB each are required'
}
$label = 'ADP-check-' + [guid]::NewGuid()
$root = [IO.Path]::Combine($summary.volume,$label)
if ([IO.Directory]::Exists($root)) {throw 'Test folder already exists'}
Write-Host "Test folder $root"
$null = [IO.Directory]::CreateDirectory($root)
$top = Wait-DriveCommit $root
$folders = @()
$reports = @()
foreach ($alias in $First, $Second) {
    $folder = [IO.Path]::Combine($root,$alias)
    $null = [IO.Directory]::CreateDirectory($folder)
    $directory = Wait-DriveCommit $folder
    $folders += $directory
    $null = Invoke-DrivePool pool bind $folder --account $alias
    $path = [IO.Path]::Combine($folder,"中文-$alias.bin")
    $bytes = [byte[]]::new(8MB + 257)
    [Security.Cryptography.RandomNumberGenerator]::Fill($bytes)
    $expected = Get-TestDigest $bytes
    $stream = [IO.File]::Open($path, 'CreateNew', 'Write', 'None')
    try {
        $stream.Write($bytes)
        $stream.Flush($true)
    } finally {$stream.Dispose()}
    $file = Wait-DriveCommit $path
    if ($file.account -ne $alias -or $file.size -ne $bytes.Length) {throw "Incorrect placement or length for $path"}
    $null = Invoke-DrivePool release $path
    if ((Invoke-DrivePool info $path).cached -ne 0) {throw "Cache not cleared for $path"}
    $hits = Invoke-DrivePool search "account:$alias ext:bin 中文-$alias"
    if ($file.id -notin $hits.id -or (Invoke-DrivePool info $path).cached -ne 0) {throw "Wrong metadata-only result for $path"}
    $remote = Get-TestDigest ([IO.File]::ReadAllBytes($path))
    if ($expected -cne $remote) {throw "SHA-256 mismatch for $path"}
    $reports += [pscustomobject]@{alias=$alias;path=$path;id=$file.id;remote=$file.remote;sha256=$remote}
    Write-Host "PASS $alias  $remote"
}
if ($reports[0].remote -eq $reports[1].remote) {throw 'Duplicate remote file identity'}
if ($Cleanup) {
    $prefix = [IO.Path]::GetFullPath($root) + '\'
    foreach ($item in $reports) {
        $path = [IO.Path]::GetFullPath($item.path)
        if (!$path.StartsWith($prefix,[StringComparison]::OrdinalIgnoreCase)) {throw 'Unexpected cleanup path'}
        $current = Invoke-DrivePool info $path
        if ($current.id -ne $item.id -or $current.remote -ne $item.remote -or $current.state -ne 'clean' -or
            (Get-TestDigest ([IO.File]::ReadAllBytes($path))) -cne $item.sha256) {throw "Test object changed. Retained $path"}
        [IO.File]::Delete($path)
    }
    foreach ($item in $folders + @($top)) {
        $path = [IO.Path]::GetFullPath($item.path)
        if ($path -ne $root -and !$path.StartsWith($prefix,[StringComparison]::OrdinalIgnoreCase)) {throw 'Unexpected folder'}
        if ((Invoke-DrivePool info $path).id -ne $item.id) {throw "Test directory changed. Retained $path"}
        [IO.Directory]::Delete($path,$false)
    }
    $pending = @($reports.id) + @($folders.id) + @($top.id)
    $deadline = [datetime]::UtcNow.AddMinutes(5)
    do {
        $trash = Invoke-DrivePool trash list
        $done = @($trash | ForEach-Object {$_} | Where-Object state -eq 'trashed')
        $pending = @($pending | Where-Object {$_ -notin $done.id})
        if (!$pending.Count) {break}
        Start-Sleep -Milliseconds 750
    } while ([datetime]::UtcNow -lt $deadline)
    if ($pending.Count) {throw "Verify pending trash operations with adp transfer list for $root"}
}
[pscustomobject]@{
    backend = if ($summary.demo) {'lab'} else {'Google Drive'}
    root=$root
    files=$reports
    moved_to_trash=[bool]$Cleanup
}
