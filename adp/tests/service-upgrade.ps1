# Exercise an actual v1 binary, including a queued offline edit and rollback.
#requires -Version 7.4
#requires -RunAsAdministrator
[CmdletBinding()]
param([Parameter(Mandatory)][string]$LegacyBin,[Parameter(Mandatory)][string]$Bin,
      [ValidatePattern('^[D-Z]$')][string]$Drive='V')
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$bin=(Resolve-Path -LiteralPath $Bin).Path
$legacy=Join-Path (Resolve-Path -LiteralPath $LegacyBin).Path 'adp.exe'
$volume=$Drive+':\'
$state=Join-Path $env:ProgramData 'ArkeDrivePoolLab'
$original=$env:ADP_HOME
if ((Test-Path -LiteralPath $volume) -or (Test-Path -LiteralPath $state) -or (Get-Service -Name ArkeDrivePoolLab -ErrorAction SilentlyContinue)) {throw 'Use an unused test volume without a lab service'}
$fixture=Join-Path ([IO.Path]::GetTempPath()) ('adp-v1-fixture-'+[guid]::NewGuid().ToString('N'))
$cli=Join-Path $bin 'adp.exe'
function Invoke-TestPool {
    $data=& $script:exe --json @args
    if ($LASTEXITCODE) {throw 'Test CLI failed'}
    $data | ConvertFrom-Json -NoEnumerate
}
function Wait-TestVolume([scriptblock]$Check) {
    $end=[datetime]::UtcNow.AddSeconds(45)
    while(!(& $Check)) {
        if ([datetime]::UtcNow -ge $end) {throw 'Upgrade test timed out'}
        Start-Sleep -Milliseconds 150
    }
}
function Stop-LegacyFixture {
    # v1 can release session.lock before SQLite finishes closing the WAL.
    # Wait for the actual process and prove exclusive access to both files.
    $runtime=Get-Content -LiteralPath "$fixture\runtime.json" -Raw | ConvertFrom-Json
    $daemon=Get-Process -Id $runtime.pid
    if (!$runtime.demo -or $runtime.volume -ne $volume) {throw 'Unexpected fixture runtime'}
    $null=Invoke-TestPool unmount
    if (!$daemon.WaitForExit(45000)) {throw 'Legacy daemon is still exiting'}
    Wait-TestVolume {
        if ((Test-Path -LiteralPath "$fixture\runtime.json") -or [IO.Directory]::Exists($volume)) {return $false}
        try {
            foreach ($file in 'session.lock','metadata\pool.db') {
                $s=[IO.File]::Open("$fixture\$file",'Open','Read','None')
                $s.Dispose()
            }
            $true
        } catch [IO.IOException] {
            if (($_.Exception.HResult -band 0xffff) -notin 32,33) {throw}
            $false
        }
    }
}
$complete=$false
try {
    $env:ADP_HOME=$fixture
    $script:exe=$legacy
    $null=Invoke-TestPool init --drive $Drive --lab 2
    $before=(Get-FileHash -LiteralPath "$fixture\config.toml").Hash
    $old=Invoke-TestPool mount
    if (!$old.demo -or $old.volume -ne $volume -or ![IO.Directory]::Exists($volume)) {throw 'Expected simulated pool'}
    $sample=Join-Path $volume 'round-trip.txt'
    $queued=Join-Path $volume 'pending.txt'
    [IO.File]::WriteAllText($sample,'v1 content')
    Wait-TestVolume {(Invoke-TestPool status).pending -eq 0}
    $id=(Invoke-TestPool info $sample).id
    $null=Invoke-TestPool pin $sample
    $null=Invoke-TestPool pool offline
    [IO.File]::WriteAllText($queued,'queued before upgrade')
    if (!(Invoke-TestPool status).pending) {throw 'Expected a pending edit'}
    $env:ADP_HOME=$state
    $refused=$false
    try { $null=& $cli --json prepare-service --lab --from $fixture --drive $Drive 2>$null } catch { $refused=$true }
    if (!$refused -or (Test-Path -LiteralPath $state)) {throw 'Live migration must fail before copying'}
    $env:ADP_HOME=$fixture
    Stop-LegacyFixture
    $source=(Get-FileHash -LiteralPath "$fixture\metadata\pool.db").Hash
    $env:ADP_HOME=$state
    $script:exe=$cli
    & "$bin\Install-Service.ps1" -Lab -Drive $Drive -From $fixture
    $s=Invoke-TestPool status
    $manifest=Get-Content -LiteralPath "$state\upgrade.json" -Raw|ConvertFrom-Json
    if ($s.pool -ne $old.pool -or $s.accounts.Count -ne 2 -or !$s.service -or $manifest.schema -gt 1 -or $manifest.writes -ne 1) {throw 'Identity, version or queue was lost'}
    Wait-TestVolume {(Invoke-TestPool status).pending -eq 0}
    if ((Invoke-TestPool info $sample).id -cne $id -or !(Invoke-TestPool info $sample).pinned -or [IO.File]::ReadAllText($queued) -cne 'queued before upgrade') {throw 'Migration changed a file'}
    if ((Test-Path -LiteralPath "$fixture\config.toml") -or (Get-FileHash -LiteralPath "$fixture\metadata\pool.db").Hash -ne $source) {throw 'Old profile not parked intact'}
    & "$bin\Install-Service.ps1" -Lab -Update
    $d=Invoke-TestPool doctor
    if ($d.integrity -ne 'ok' -or $d.missing_writes.Count -or [IO.File]::ReadAllText($sample) -cne 'v1 content') {throw 'Service update lost mount or storage'}
    $savedHash=(Get-FileHash -LiteralPath "$state\config.toml").Hash
    $letter=@('W','X','Y','Z' | Where-Object {$_ -ne $Drive -and !(Test-Path -LiteralPath ($_+':\'))})[0]
    if (!$letter) {throw 'No free test volume for an installed-service trial'}
    # Simulate an installation originally provisioned with -Lab -BootProbe.
    [guid]::NewGuid().ToString() | Set-Content -LiteralPath "$state\boot-probe.id" -Encoding utf8NoBOM
    & "$bin\Install-Service.ps1" -Lab -Update -Validation -Drive $letter
    $trial=Invoke-TestPool status
    $boot=Get-Content -LiteralPath "$state\last-start.json" -Raw | ConvertFrom-Json
    if (!$boot.verified_volume -or $boot.lab_read_write) {throw 'Root startup probe must wait for activation'}
    if (!$trial.validation_root -or $trial.pool -ne $old.pool -or $trial.volume -ne ($letter+':\') -or (Test-Path -LiteralPath $volume)) {throw 'Test mount mismatch'}
    & "$PSScriptRoot\acceptance.ps1" -Bin $bin -Drive $letter -Phase functional
    & "$PSScriptRoot\acceptance.ps1" -Bin $bin -Drive $letter -Phase cleanup
    & "$bin\Install-Service.ps1" -Lab -Update -Activate
    $boot=Get-Content -LiteralPath "$state\last-start.json" -Raw | ConvertFrom-Json
    if (!$boot.verified_volume -or !$boot.lab_read_write) {throw 'Lab startup probe did not resume'}
    Wait-TestVolume {(Invoke-TestPool status).pending -eq 0}
    $s=Invoke-TestPool status
    if ($s.validation_root -or $s.volume -ne $volume -or $s.pool -ne $old.pool -or (Get-FileHash -LiteralPath "$state\config.toml").Hash -ne $savedHash -or [IO.File]::ReadAllText($queued) -cne 'queued before upgrade') {throw 'Trial changed the permanent mount or previous data'}
    Write-Host 'PASS installed-service acceptance uses a temporary drive and restores the original configuration'
    & "$bin\Remove-Service.ps1" -Lab
    $env:ADP_HOME=$fixture
    $script:exe=$legacy
    Move-Item -LiteralPath "$fixture\config.pre-service.toml" -Destination "$fixture\config.toml"
    if ((Get-FileHash -LiteralPath "$fixture\config.toml").Hash -ne $before) {throw 'Original config changed'}
    $r=Invoke-TestPool mount
    if ($r.pool -ne $old.pool -or [IO.File]::ReadAllText($sample) -cne 'v1 content' -or [IO.File]::ReadAllText($queued) -cne 'queued before upgrade') {throw 'Legacy restore failed'}
    Stop-LegacyFixture
    Write-Host 'PASS v1 lock, verified clone, pending and pinned files, v2 service update, v1 rollback'
    $complete=$true
} finally {
    $env:ADP_HOME=$original
    if ($complete) {
        $dir=Get-Item -LiteralPath $fixture
        if ($dir.Parent.FullName -ne [IO.Path]::GetTempPath().TrimEnd('\') -or $dir.Name -notmatch '^adp-v1-fixture-[0-9a-f]{32}$' -or $dir.Attributes -band [IO.FileAttributes]::ReparsePoint) {throw 'Invalid test directory'}
        Remove-Item -LiteralPath $dir.FullName -Recurse -Force
    } else {
        Write-Warning "Retained fixture for recovery: $fixture"
    }
}
