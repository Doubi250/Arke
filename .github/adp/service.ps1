# Trusted entry point from adp/stable. Never run this against a production pool.
#requires -Version 7.4
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Packages,[Parameter(Mandatory)][string]$Candidate,[string]$LegacyZip)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
if ($env:SHA -cnotmatch '^[0-9a-f]{40}$') { throw 'Expected full candidate SHA' }
$packagesRoot=(Resolve-Path -LiteralPath $Packages).Path
$zip=@(Get-ChildItem -LiteralPath $packagesRoot -File -Filter '*.zip')
if ($zip.Count -ne 1) {throw 'Expected exactly one Windows archive'}
$digest=(Get-FileHash -LiteralPath $zip[0].FullName -Algorithm SHA256).Hash.ToLowerInvariant()
if ((Get-Content -LiteralPath "$packagesRoot/SHA256SUMS" -Raw).Trim() -cne "$digest  $($zip[0].Name)") {throw 'Mismatched ZIP digest'}
$work=Join-Path ([IO.Path]::GetTempPath()) ("adp-verify-"+[guid]::NewGuid().ToString('N'))
[IO.Compression.ZipFile]::ExtractToDirectory($zip[0].FullName,$work)
$bin=Join-Path $work $zip[0].BaseName
if ((Get-Content -LiteralPath "$bin/commit.txt" -Raw).Trim() -cne $env:SHA) {throw 'Mismatched source revision'}
Write-Host "Candidate $env:SHA - SHA256 $digest"
if ($env:GITHUB_OUTPUT) {"digest=$digest" >> $env:GITHUB_OUTPUT}
if ($env:GITHUB_STEP_SUMMARY) {"Candidate $env:SHA ($($zip[0].Name)) · SHA256 $digest" >> $env:GITHUB_STEP_SUMMARY}
# Permit a verification-only control run for the exact pre-service package.
if ($env:MODE -eq 'verify' -and $env:SHA -ceq 'af217977285e46ee6ebc77c1c252d766afc1ef6a') {
    Write-Host 'v1 control package only. Not eligible for promotion.'
    return
}
if (!(Test-Path -LiteralPath "$bin/Install-Service.ps1") -or !(Test-Path -LiteralPath "$bin/Remove-Service.ps1")) {throw 'Service scripts missing'}
$serviceName='ArkeDrivePoolLab'
$homeDir=Join-Path $env:ProgramData $serviceName
if ((Test-Path -LiteralPath $homeDir) -or (Get-Service -Name $serviceName -ErrorAction SilentlyContinue) -or (Test-Path 'V:\')) {throw 'Requires a clean isolated runner and free V:'}
$prior=$env:ADP_HOME
function Invoke-CheckedAdp {
    $response= & "$bin/adp.exe" --json @args
    if($LASTEXITCODE) {throw 'ADP command failed'}
    $response | ConvertFrom-Json -NoEnumerate
}
function Wait-AdpDisk([System.IO.DriveType]$Type) {
    $limit=[datetime]::UtcNow.AddSeconds(50)
    while([datetime]::UtcNow -lt $limit) {
        $disk=[IO.DriveInfo]::new('V:\')
        if ($disk.IsReady -and $disk.DriveType -eq $Type) {return}
        Start-Sleep -Milliseconds 250
    }
    throw "Expected $Type drive in this session"
}
try {
    & "$bin/Install-Service.ps1" -Lab -Drive V -BootProbe
    $proof=Get-Content -Raw -LiteralPath "$homeDir/last-start.json" | ConvertFrom-Json
    if (!$proof.lab_read_write -or !$proof.verified_volume) {throw "Lab startup round trip failed"}
    $env:ADP_HOME=$homeDir
    Wait-AdpDisk Fixed
    $service=Get-CimInstance Win32_Service -Filter "Name='$serviceName'"
    if ($service.StartMode -ne 'Auto' -or $service.StartName -ne "NT SERVICE\$serviceName" -or $service.State -ne 'Running') {throw 'Wrong service identity, state or start mode'}
    $status=Invoke-CheckedAdp status
    if (!$status.mounted -or !$status.demo -or $status.volume -ne 'V:\' -or $status.accounts.Count -ne 2) {throw 'Not an isolated lab'}
    if ((Get-ChildItem -LiteralPath 'V:\' -Force).Name -contains '@Accounts') {throw 'Account root visible by default'}
    $file='V:\服务重启检查.txt'
    [IO.File]::WriteAllText($file,'roundtrip')
    $null=Invoke-CheckedAdp sync $file
    $null=Invoke-CheckedAdp unmount
    if ([IO.Directory]::Exists('V:\') -or (Get-Service -Name $serviceName).Status -ne 'Running') {throw 'Unmount must keep service alive'}
    $null=Invoke-CheckedAdp call settings.apply '{"patch":{"mount_type":"network"}}'
    $null=Invoke-CheckedAdp mount
    Wait-AdpDisk Network
    $null=Invoke-CheckedAdp call settings.apply '{"patch":{"mount_type":"disk"}}'
    Wait-AdpDisk Fixed
    Restart-Service -Name $serviceName
    Wait-AdpDisk Fixed
    if ([IO.File]::ReadAllText($file) -cne 'roundtrip') {throw 'Lost write after service restart'}
    $health=Invoke-CheckedAdp doctor
    if ($health.integrity -ne 'ok' -or $health.missing_writes.Count) {throw 'Integrity regression'}
    Write-Host 'PASS installed service, owner IPC, volume switching and durable restart'
} finally {
    $env:ADP_HOME=$prior
    if (Get-Service -Name $serviceName -ErrorAction SilentlyContinue) {& "$bin/Remove-Service.ps1" -Lab}
}
if ((Get-Service -Name $serviceName -ErrorAction SilentlyContinue) -or (Test-Path 'V:\')) {throw 'Service cleanup failed'}
# Test the same extracted binaries in each run. Test code comes from the
# verified merge bundle, on this disposable job with no write credentials.
$tests=Join-Path $Candidate 'adp/tests'
try {
    $env:ADP_HOME=$homeDir
    & "$bin/Install-Service.ps1" -Lab -Drive V -Validation
    Wait-AdpDisk Fixed
    & "$tests/acceptance.ps1" -Bin $bin -Drive V -MiB 10 -Trials 2 -Scratch $homeDir
    & "$bin/Install-Service.ps1" -Lab -Update -Activate
    if ((Invoke-CheckedAdp status).validation_root) {throw 'Activation failed'}
    & "$tests/service-data.ps1" -Bin $bin
    & "$tests/access.ps1" -Bin $bin
    $null=Invoke-CheckedAdp client lab-check
    Restart-Service -Name $serviceName
    Wait-AdpDisk Fixed
    if ((Invoke-CheckedAdp doctor).integrity -ne 'ok') {throw 'Failed after restart'}
} finally {
    $env:ADP_HOME=$prior
    if (Get-Service -Name $serviceName -ErrorAction SilentlyContinue) {& "$bin/Remove-Service.ps1" -Lab}
}
$oldName='arke-drive-pool-0.12.3-adp.2-windows-x64'
if (!$LegacyZip) {
    $LegacyZip=Join-Path $work "$oldName.zip"
    Invoke-WebRequest "https://github.com/Doubi250/Arke/releases/download/adp-v0.12.3-2/$oldName.zip" -OutFile $LegacyZip -MaximumRetryCount 2
}
if ((Get-FileHash -LiteralPath $LegacyZip).Hash -ne '4bde627e73956530e2a26fe8db50d7d80aab00312e3575a147ec9851ed03acb4') {throw 'Wrong legacy artifact'}
[IO.Compression.ZipFile]::ExtractToDirectory($LegacyZip,"$work/previous")
& "$tests/service-upgrade.ps1" -LegacyBin "$work/previous/$oldName" -Bin $bin
if ((Get-Service -Name $serviceName -ErrorAction SilentlyContinue) -or (Test-Path 'V:\')) {throw 'Rollback leaked service or drive'}
Write-Host 'PASS package, service, isolated sample fence, ACL matrix, v1 upgrade and rollback'
