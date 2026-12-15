# Pass the arke-app --lib test executable built from this tree. A separate
# PowerShell process owns the handle. Only the temporary lab and test path are touched.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Bin,[Parameter(Mandatory)][string]$Probe,[string]$Drive='W')
$ErrorActionPreference='Stop'
$adp=(Resolve-Path -LiteralPath (Join-Path $Bin 'adp.exe')).Path
$Probe=(Resolve-Path -LiteralPath $Probe).Path
if ($Drive -notmatch '^[D-Z]$') {throw 'Invalid drive'}
$volume=$Drive+':\'
if (Test-Path -LiteralPath $volume) {throw 'Lab letter already in use'}
$original=@{}
foreach ($name in 'ADP_HOME','ADP_HOLDER_PATH','ADP_HOLDER_PID','ADP_HOLDER_CASE','ADP_HOLDER_EXPECTED'){
    $original[$name]=[Environment]::GetEnvironmentVariable($name)
}
$root=[IO.Directory]::CreateTempSubdirectory('adp-holder-').FullName
$env:ADP_HOME=Join-Path $root 'pool'
$env:ADP_HOLDER_PID=[string]$PID
$failed=[Collections.Generic.List[string]]::new()
$cwd=[Environment]::CurrentDirectory
function Invoke-HolderProbe([string]$Case,[string]$Path,[bool]$Held){
    $env:ADP_HOLDER_PATH=$Path
    $env:ADP_HOLDER_CASE=$Case
    $env:ADP_HOLDER_EXPECTED=if($Held){'1'}else{'0'}
    $result=& $Probe 'adp::panel::holders::tests::probe_selected_path' --exact --ignored --nocapture
    $result | Write-Output
    if ($LASTEXITCODE -ne 0 -or !($result -match 'test result: ok. 1 passed')) {$failed.Add($Case)}
}
function Test-HolderDirectory([string]$Kind,[string]$Base){
    $dir=[IO.Directory]::CreateDirectory((Join-Path $Base '检查占用')).FullName
    $file=Join-Path $dir 'held.txt'
    [IO.File]::WriteAllText($file,'fixture')
    $stream=[IO.File]::Open($file,'Open','Read','None')
    try {
        Invoke-HolderProbe "$Kind-file" $file $true
        Invoke-HolderProbe "$Kind-folder-contents" $dir $true
    } finally {$stream.Dispose()}
    Invoke-HolderProbe "$Kind-released" $file $false
    try {
        [Environment]::CurrentDirectory=$dir
        Invoke-HolderProbe "$Kind-folder" $dir $true
    } finally {[Environment]::CurrentDirectory=$cwd}
    Invoke-HolderProbe "$Kind-folder-released" $dir $false
    if ($Kind -eq 'local') {
        foreach ($i in 1..401) {[IO.File]::WriteAllText((Join-Path $dir "large-$i.txt"),'')}
        foreach ($i in 1..101) {$null=[IO.Directory]::CreateDirectory((Join-Path $dir "folder-$i"))}
        try {
            [Environment]::CurrentDirectory=$dir
            Invoke-HolderProbe 'local-bounded' $dir $true
        } finally {[Environment]::CurrentDirectory=$cwd}
        Invoke-HolderProbe 'local-missing' (Join-Path $dir 'absent.txt') $false
    }
}
function Invoke-HolderLab {
    $v=& $adp --json @args
    if ($LASTEXITCODE) {throw "Lab failed $args"}
    return $v|ConvertFrom-Json
}
$mounted=$false
try {
    Test-HolderDirectory 'local' $root
    $null=Invoke-HolderLab init --lab 2 --drive $Drive
    $status=Invoke-HolderLab mount
    if (!$status.demo -or $status.volume -ne $volume) {throw 'Expected an isolated lab'}
    $mounted=$true
    Test-HolderDirectory 'WinFsp' $volume
    if ($failed.Count) {throw "Failed $($failed -join ', ')"}
} finally {
    try {
        if ($mounted) {
            $null=Invoke-HolderLab unmount
            $null=Invoke-HolderLab call pool.stop
            $lockFile=Join-Path $env:ADP_HOME 'session.lock'
            $end=[DateTime]::UtcNow.AddSeconds(20)
            do {
                try {$f=[IO.File]::Open($lockFile,'Open','ReadWrite','None');$f.Dispose();break}
                catch [IO.IOException] {if([DateTime]::UtcNow -gt $end){throw};Start-Sleep -Milliseconds 200}
            } while ($true)
        }
        $resolved=(Resolve-Path -LiteralPath $root).Path
        if ([IO.Path]::GetDirectoryName($resolved) -eq [IO.Path]::GetTempPath().TrimEnd('\') -and [IO.Path]::GetFileName($resolved).StartsWith('adp-holder-')) {
            Remove-Item -LiteralPath $resolved -Recurse -Force
        }
    } finally {
        foreach ($name in $original.Keys){[Environment]::SetEnvironmentVariable($name,$original[$name])}
    }
}
