#requires -Version 7.4
# Exercise real report admission and release on a private bench pool.
function Start-ReportLoad([string]$Client,[string]$Output,[string]$Pool) {
    $ready=Join-Path $Output 'scans-started'
    $done=Join-Path $Output 'scans-stop'
    $job=Start-ThreadJob -ArgumentList $Client,$ready,$done,$Pool -ScriptBlock {
        param($Cli,$Ready,$Done,$Pool)
        $ErrorActionPreference='Stop'
        $PSNativeCommandUseErrorActionPreference=$true
        function Invoke-ReportRequest([string]$Name,[string]$Payload='{}'){
            $data=& $Cli --json call $Name $Payload
            $data|ConvertFrom-Json
        }
        $state=Invoke-ReportRequest pool.status
        if (!$state.demo -or !$state.mounted -or $state.pool -cne $Pool -or $state.capabilities.duplicate_report_v1 -ne 1){throw 'Unexpected report pool'}
        $timer=[Diagnostics.Stopwatch]::StartNew()
        $count=0
        $active=0
        while(!(Test-Path -LiteralPath $Done)){
            if ($timer.Elapsed.TotalMinutes -ge 12) {throw 'Report load timeout'}
            $scan=Invoke-ReportRequest duplicate.start
            $arg=@{report=$scan.report;limit=1}|ConvertTo-Json -Compress
            try{
                if(!$count){[IO.File]::WriteAllText($Ready,'running')}
                do {
                    $page=Invoke-ReportRequest duplicate.page $arg
                    if ($page.state -eq 'running'){Start-Sleep -Milliseconds 10}
                } while($page.state -eq 'running')
                if ($page.state -ne 'done'){throw 'Incomplete report'}
                $count++
                $active+=$page.elapsed_ms
            }finally{
                $null=Invoke-ReportRequest duplicate.cancel $arg
            }
        }
        [pscustomobject]@{reports=$count;scan_ms=$active;total_ms=$timer.ElapsedMilliseconds}
    }
    $deadline=[datetime]::UtcNow.AddSeconds(30)
    while(!(Test-Path -LiteralPath $ready)){
        if ($job.State -in 'Failed','Stopped','Completed' -or [datetime]::UtcNow -ge $deadline){
            try {Receive-Job $job -ErrorAction Stop;throw 'No live report'}finally{Remove-Job $job -Force}
        }
        Start-Sleep -Milliseconds 40
    }
    return $job
}
function Stop-ReportLoad($Job,[string]$Output){
    [IO.File]::WriteAllText((Join-Path $Output 'scans-stop'),'stop')
    try {
        $report=Receive-Job $Job -Wait -ErrorAction Stop
        if ($report.reports -lt 1){throw 'No concurrent reports'}
        $report|ConvertTo-Json|Set-Content "$Output\scans.json" -Encoding utf8NoBOM
    }finally{Remove-Job $Job -Force}
}
