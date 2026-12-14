# Real WinFsp + real user service with isolated, local Google-shaped accounts.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Bin, [string]$Drive = 'W', [switch]$Office)
$ErrorActionPreference = 'Stop'
$adp = (Resolve-Path (Join-Path $Bin 'adp.exe')).Path
$originalHome = $env:ADP_HOME
$root = [IO.Path]::GetFullPath((Join-Path ([IO.Path]::GetTempPath()) ('adp-mount-' + [guid]::NewGuid())))
$env:ADP_HOME = $root
if ($Drive -notmatch '^[D-Z]$') {throw 'Invalid test volume'}
$volume = $Drive + ':\'
if ([IO.Directory]::Exists($volume)) {throw "Drive $Drive in use"}
function Invoke-Pool {
    $result = & $adp --json @args
    if ($LASTEXITCODE -ne 0) {throw "ADP failed: $($args -join ' ')"}
    return ($result | ConvertFrom-Json -NoEnumerate)
}
function Wait-PoolCondition([scriptblock]$Check, [string]$Description) {
    $deadline = [datetime]::UtcNow.AddSeconds(50)
    while (-not (& $Check)) {
        if ([datetime]::UtcNow -gt $deadline) {
            Invoke-Pool transfer list | ConvertTo-Json -Depth 4 | Write-Host
            throw "Timed out waiting for $Description"
        }
        Start-Sleep -Milliseconds 200
    }
}
function Assert-Pool([bool]$Value,[string]$Message) {
    if (-not $Value) {throw $Message}
}
function Stop-PoolTest {
    $null = Invoke-Pool unmount
    Assert-Pool (!(Invoke-Pool status).mounted) 'unmount stopped the daemon'
    $null = Invoke-Pool call pool.stop
    Wait-PoolCondition { -not [IO.Directory]::Exists($volume) } 'unmount'
    Wait-PoolCondition {
        try {$s = [IO.File]::Open((Join-Path $env:ADP_HOME 'session.lock'),'Open','ReadWrite','None'); $s.Dispose(); $true}
        catch [IO.IOException] {$false}
    } 'process shutdown'
}
function Wait-PoolClean {
    Wait-PoolCondition { (Invoke-Pool status).pending -eq 0 } 'cloud queue'
}
function Test-TransferCenter([string]$Dir, [string]$Cold) {
    $s=Invoke-Pool status
    Assert-Pool ($s.demo -and $s.capabilities.transfer_center -eq 1) 'Expected isolated transfer lab'
    $pause=@{pool=$s.pool;revision=$s.transfer_policy.revision;paused=$true}
    $reply=Invoke-Pool call transfer.control ($pause | ConvertTo-Json -Compress)
    $limits=@{pool=$s.pool;revision=$reply.policy.revision;transfer=@{up_bps=65536;down_bps=65536}}
    $null=Invoke-Pool call settings.apply ($limits | ConvertTo-Json -Compress)
    $copy=@{pool=$s.pool;pid=$PID;operation='copy-120';root=$Dir}
    $null=Invoke-Pool call transfer.begin ($copy | ConvertTo-Json -Compress)
    $outside=Join-Path $Dir 'unrelated.txt'
    $other=Start-Job -ScriptBlock {param($p) [IO.File]::WriteAllText($p,'other writer')} -ArgumentList $outside
    try {
        $paths=foreach ($i in 1..120) {
            $path=Join-Path $Dir "part ($i).txt"
            [IO.File]::WriteAllText($path,"part $i")
            $path
        }
        $null=Receive-Job -Job $other -Wait -ErrorAction Stop
    } finally {Remove-Job -Job $other -Force}
    $attach=@{pool=$s.pool;operation='attach-1';batch=$copy.operation;paths=($paths+@($outside,$Cold))}
    $reply=Invoke-Pool call transfer.attach ($attach | ConvertTo-Json -Compress)
    Assert-Pool ($reply.accepted -eq 120 -and $reply.skipped -eq 2) "Other writer or previous file joined copy: $($reply|ConvertTo-Json -Compress)"
    $null=Invoke-Pool call transfer.finish ($copy | ConvertTo-Json -Compress)
    $grouped=Invoke-Pool call transfer.page '{"view":"grouped"}'
    Assert-Pool ($grouped.total -eq 2 -and ($grouped.items | Where-Object group).total -eq 120) 'Wrong group membership'
    $flat=Invoke-Pool call transfer.page '{"view":"flat"}'
    Assert-Pool ($flat.total -eq 121 -and $flat.items.Count -eq 100) 'Incomplete transfer list'
    $null=Invoke-Pool release $Cold
    $request=@{pool=$s.pool;operation='offline-while-paused';paths=@($Cold)}
    $null=Invoke-Pool call pin.enqueue ($request | ConvertTo-Json -Compress)
    Wait-PoolCondition {(Invoke-Pool info $Cold).cached -eq (Get-Item -LiteralPath $Cold).Length} 'manual pin bypassing 64 KiB/s'
    Assert-Pool ((Invoke-Pool status).pending -eq 121 -and [IO.File]::ReadAllText($outside) -ceq 'other writer') 'Background pause affected local writes'
    Stop-PoolTest
    $s=Invoke-Pool mount
    Assert-Pool ($s.transfer_policy.paused -and $s.transfer_policy.up_bps -eq 65536 -and $s.pending -eq 121) 'Policy or pending writes lost on restart'
    $limits.revision=$s.transfer_policy.revision
    $limits.transfer=@{up_bps=0;down_bps=0}
    $reply=Invoke-Pool call settings.apply ($limits | ConvertTo-Json -Compress)
    $pause.revision=$reply.policy.revision
    $pause.paused=$false
    $null=Invoke-Pool call transfer.control ($pause | ConvertTo-Json -Compress)
    Wait-PoolClean
    Assert-Pool ([IO.File]::ReadAllText($paths[-1]) -ceq 'part 120') 'Restart lost a file'
    Write-Host 'PASS 120 real WinFsp destinations, separate external writer, full-speed pin, hot limits, persistent pause and replay'
}
function Test-Office([string]$Dir) {
    $word = New-Object -ComObject Word.Application
    $word.Visible=$false
    $word.DisplayAlerts=0
    $doc=$null
    try {
        $doc=$word.Documents.Add()
        $doc.Content.Text = 'First version'
        $file=[IO.Path]::Combine($Dir,'Word 验收.docx')
        $doc.SaveAs2($file,16)
        $doc.Content.Text = 'ADP round trip 中文'
        $doc.Save()
        $doc.Close(0)
        $doc=$null
        Wait-PoolClean
        $doc = $word.Documents.Open($file,$false,$true)
        Assert-Pool ($doc.Content.Text.Contains('ADP round trip 中文')) 'Word round trip failed'
        Write-Host 'PASS Word save, edit, reopen'
    } finally {
        if ($doc) {$doc.Close(0)}
        $word.Quit()
        $null=[Runtime.InteropServices.Marshal]::FinalReleaseComObject($word)
    }
    $excel=New-Object -ComObject Excel.Application
    $excel.Visible=$false
    $excel.DisplayAlerts=$false
    $book=$null
    try {
        $book=$excel.Workbooks.Add()
        $book.Worksheets.Item(1).Range('A1').Value2 = 'First version'
        $file=[IO.Path]::Combine($Dir,'Excel 验收.xlsx')
        $book.SaveAs($file,51)
        $book.Worksheets.Item(1).Range('A1').Value2 = 'ADP spreadsheet'
        $book.Save()
        $book.Close($false)
        $book=$null
        Wait-PoolClean
        $book=$excel.Workbooks.Open($file,0,$true)
        Assert-Pool ($book.Worksheets.Item(1).Range('A1').Value2 -eq 'ADP spreadsheet') 'Excel round trip failed'
        Write-Host 'PASS Excel save, edit, reopen'
    } finally {
        if ($book) {$book.Close($false)}
        $excel.Quit()
        $null=[Runtime.InteropServices.Marshal]::FinalReleaseComObject($excel)
    }
}
$success=$false
try {
    $null=Invoke-Pool init --lab 2 --drive $Drive
    $summary=Invoke-Pool mount
    Assert-Pool ($summary.demo -and $summary.accounts.Count -eq 2) 'expected two local accounts'
    Write-Host 'Mounted local test volume'
    $testScript=Join-Path $PSScriptRoot '../scripts/Test-GoogleDrivePool.ps1'
    $report= & $testScript -Bin $Bin -AllowLab -Cleanup
    Assert-Pool ($report.files.Count -eq 2 -and $report.backend -eq 'lab' -and $report.moved_to_trash) 'Account acceptance script failed'
    $dir=[IO.Path]::Combine($volume,'测试 ADP')
    $null=[IO.Directory]::CreateDirectory($dir)
    $file=[IO.Path]::Combine($dir,'文档.txt')
    [IO.File]::WriteAllText($file,'first')
    Wait-PoolClean
    Write-Host 'Initial write uploaded'
    $old=Invoke-Pool info $file
    Assert-Pool ($old.account -eq 'A' -and $old.remote) 'first write must use primary'
    $exclusive=[IO.File]::Open($file,'Open','ReadWrite','None')
    try {
        $denied=$false
        try {$another=[IO.File]::OpenRead($file); $another.Dispose()}
        catch [IO.IOException] {$denied=$true}
        Assert-Pool $denied 'exclusive open must reject a second reader'
    } finally {$exclusive.Dispose()}
    $reader=[IO.File]::Open($file,'Open','Read','ReadWrite')
    try {
        Assert-Pool ([IO.File]::ReadAllText($file) -ceq 'first') 'multiple readers did not share'
    } finally {$reader.Dispose()}
    $temp=[IO.Path]::Combine($dir,'~tmp.tmp')
    [IO.File]::WriteAllText($temp,'second')
    [IO.File]::Move($temp,$file,$true)
    Wait-PoolClean
    $updated=Invoke-Pool info $file
    Assert-Pool ($updated.remote -eq $old.remote -and $updated.logical_id -eq $old.logical_id) 'replace changed logical or remote ID'
    $null=Invoke-Pool release $file
    Assert-Pool ((Invoke-Pool info $file).cached -eq 0) 'release did not evict data'
    $null=Invoke-Pool pin $file
    Write-Host 'Verified replacement and pinning'
    $null=Invoke-Pool pool offline
    Assert-Pool ([IO.File]::ReadAllText($file) -ceq 'second') 'offline read failed'
    [IO.File]::WriteAllText($file,'recovered')
    Assert-Pool ((Invoke-Pool status).pending -gt 0) 'offline write not queued'
    Stop-PoolTest
    $null=Invoke-Pool mount
    Wait-PoolClean
    Assert-Pool ([IO.File]::ReadAllText($file) -ceq 'recovered') 'offline changes did not survive restart'
    Write-Host 'Restarted and verified offline edits'
    $null=Invoke-Pool pool offline
    $crashFile=[IO.Path]::Combine($dir,'crash.txt')
    $stream=[IO.File]::Open($crashFile,'CreateNew','Write','None')
    try {
        $stream.Write([Text.Encoding]::UTF8.GetBytes('flushed before exit'))
        $stream.Flush($true)
    } finally {$stream.Dispose()}
    $session=Get-Content -Raw -LiteralPath "$root/runtime.json" | ConvertFrom-Json
    $targetProcess=Get-Process -Id $session.pid
    $expectedPath=(Resolve-Path -LiteralPath (Join-Path $Bin 'adpd.exe')).Path
    Assert-Pool ($session.demo -and $session.volume -eq $volume -and $targetProcess.Path -eq $expectedPath) 'isolated lab process mismatch'
    Stop-Process -InputObject $targetProcess -Force
    $null=$targetProcess.WaitForExit(15000)
    Wait-PoolCondition { -not [IO.Directory]::Exists($volume) } 'driver cleanup after abrupt shutdown'
    $null=Invoke-Pool mount
    Wait-PoolClean
    $null=Invoke-Pool release $crashFile
    Assert-Pool ([IO.File]::ReadAllText($crashFile) -ceq 'flushed before exit') 'crash lost a flushed change'
    Write-Host 'PASS abrupt service termination, durable replay and re-read'
    $null=Invoke-Pool call lab.quota '{"alias":"A","capacity":268435456}'
    $big=[IO.Path]::Combine($dir,'chunk-test.bin')
    $data=[byte[]]::new(9MB + 13)
    [Random]::new(42).NextBytes($data)
    [IO.File]::WriteAllBytes($big,$data)
    Wait-PoolClean
    Assert-Pool ((Invoke-Pool info $big).account -eq 'B') 'spillover failed'
    $null=Invoke-Pool release $big
    $hits=Invoke-Pool search 'account:B ext:bin'
    Assert-Pool ($hits.Count -eq 1 -and $hits[0].path -eq $big) 'wrong search result'
    $arke = Join-Path (Split-Path $adp) 'arke.exe'
    if (Test-Path -LiteralPath $arke) {
        $report = & $arke --drive-pool 'account:B ext:bin' | ConvertFrom-Json
        Assert-Pool ($LASTEXITCODE -eq 0 -and $report.drive -eq $Drive -and $report.places.Count -eq 1 -and $report.labels[0] -eq "Google Drive (${Drive}:)") 'Expected a single Google Drive by default'
        Assert-Pool ($report.hits[0].account -eq 'B') 'Missing search account label'
        Assert-Pool ($report.home_drives.Count -eq 1 -and $report.home_drives[0].path -eq "${Drive}:\" -and $report.home_drives[0].space[1] -gt 0) 'Home must show pool volume and capacity'
        $null=Invoke-Pool call settings.apply '{"patch":{"show_accounts":true}}'
        $separate = & $arke --drive-pool | ConvertFrom-Json
        Assert-Pool ($separate.places.Count -eq 3) 'Arke did not expose the account views on request'
        Assert-Pool ($separate.home_drives.Count -eq 1) 'Account shortcuts must not duplicate the drive on Home'
        $null=Invoke-Pool call settings.apply '{"patch":{"show_accounts":false}}'
        Assert-Pool ($report.hits.Count -eq 1 -and $report.hits[0].path -eq $big -and $report.hits[0].attributes -ne 0) 'Arke lost the provider hit or recalled its data'
        $chinese = Join-Path $dir '项目报告.txt'
        [IO.File]::WriteAllText($chinese,'online only')
        Wait-PoolClean
        $null = Invoke-Pool release $chinese
        foreach ($query in '项目报告','xmbg','xiangmubaogao','pool:xmbg ext:txt') {
            $found = & $arke --drive-pool $query | ConvertFrom-Json
            Assert-Pool ($chinese -in $found.hits.path) "Missing provider match for $query"
        }
        Assert-Pool ((Invoke-Pool info $chinese).cached -eq 0) 'Pinyin search recalled online content'
        [IO.File]::Delete($chinese)
        Wait-PoolClean
        Write-Host 'PASS Arke provider discovery, sidebar places and online-only search'
    }
    Assert-Pool ((Invoke-Pool info $big).cached -eq 0) 'name search downloaded content'
    $actual=[Convert]::ToHexString([Security.Cryptography.SHA256]::HashData([IO.File]::ReadAllBytes($big)))
    Assert-Pool ($actual -eq [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($data))) 'block boundary SHA mismatch'
    [IO.File]::Delete($big)
    Wait-PoolClean
    $trash=Invoke-Pool trash list
    $deleted=$trash | ForEach-Object {$_} | Where-Object path -eq $big
    Assert-Pool ($null -ne $deleted) 'trash entry missing'
    $null=Invoke-Pool trash restore $deleted.id
    Wait-PoolClean
    Assert-Pool ([IO.File]::Exists($big)) 'trash restore failed'
    Test-TransferCenter $dir $big
    if ($Office) {Test-Office $dir}
    Wait-PoolClean
    $latencies=@(foreach ($i in 1..25) {
        $clock=[Diagnostics.Stopwatch]::StartNew()
        $s=[IO.File]::OpenRead($file)
        try {$null=$s.ReadByte()} finally {$s.Dispose()}
        $clock.Elapsed.TotalMilliseconds
    })
    $p95=($latencies | Sort-Object)[23]
    Write-Host ("Cached open + read P95 over 25 operations: {0:N2} ms" -f $p95)
    if ($Office) {
        $pidTest=(Get-Content -Raw -LiteralPath "$root/runtime.json" | ConvertFrom-Json).pid
        $before=(Get-Process -Id $pidTest).TotalProcessorTime.TotalSeconds
        $clock=[Diagnostics.Stopwatch]::StartNew()
        Start-Sleep -Seconds 10
        $cpu=((Get-Process -Id $pidTest).TotalProcessorTime.TotalSeconds - $before)*100/$clock.Elapsed.TotalSeconds
        Write-Host ("Idle service CPU (10 s, one logical core = 100%): {0:N3}%" -f $cpu)
    }
    $health=Invoke-Pool doctor
    Assert-Pool ($health.integrity -eq 'ok' -and $health.missing_writes.Count -eq 0) 'integrity check failed'
    Stop-PoolTest

    # Exercise the shipped first-run path with the actual Google adapter. No
    # OAuth credentials or network requests are needed for an empty pool.
    $env:ADP_HOME = Join-Path $root 'first-run'
    $null=Invoke-Pool init --drive $Drive --cache (Join-Path $root 'empty-cache')
    $empty=Invoke-Pool mount
    Assert-Pool (!$empty.demo -and !$empty.accounts.Count -and $empty.capacity -eq 0) 'unexpected new profile'
    $children = @([IO.Directory]::GetFileSystemEntries($volume))
    Assert-Pool ($children.Count -eq 0) 'initial account view should be hidden'
    $null=Invoke-Pool call settings.apply '{"patch":{"show_accounts":true}}'
    Wait-PoolCondition { [IO.Directory]::GetFileSystemEntries($volume).Count -eq 1 } 'explicit account view'
    $null=Invoke-Pool call settings.apply '{"patch":{"show_accounts":false}}'
    if (Test-Path -LiteralPath $arke) {
        $firstRun = & $arke --drive-pool | ConvertFrom-Json
        Assert-Pool ($LASTEXITCODE -eq 0 -and $firstRun.drive -eq $Drive -and $firstRun.places.Count -eq 1) 'first-run provider not visible in Arke'
    }
    Stop-PoolTest
    Write-Host 'PASS empty real-provider profile, isolated from lab data'
    if (Test-Path -LiteralPath (Join-Path $Bin 'SHA256FILES')) {
        & "$PSScriptRoot/install.ps1" -Bin $Bin -Root (Join-Path $root 'install') -Drive $Drive
    }
    $success=$true
    Write-Host 'PASS WinFsp, IPC, 2 accounts, allocation, replace, offline restart, SHA-256 range reads, search, trash'
} finally {
    if (-not $success) {
        Write-Host "Test data at $root"
        if (Test-Path (Join-Path $root 'daemon.log')) {Get-Content (Join-Path $root 'daemon.log') -Tail 8}
        if (Test-Path (Join-Path $env:ADP_HOME 'runtime.json')) {& $adp call pool.stop}
    }
    $env:ADP_HOME=$originalHome
    if ($success -and [IO.Path]::GetDirectoryName($root) -eq [IO.Path]::GetTempPath().TrimEnd('\') -and [IO.Path]::GetFileName($root) -match '^adp-mount-[\da-f-]{36}$') {
        Remove-Item -LiteralPath $root -Recurse -Force
    }
}
