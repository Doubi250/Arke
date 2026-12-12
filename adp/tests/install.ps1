# Exercise the packaged installer without writing to the real user profile or Start menu.
#requires -Version 7.4
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Bin,
    [Parameter(Mandatory)][string]$Root,
    [ValidatePattern('^[D-Z]$')][string]$Drive = 'W'
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$original = $env:LOCALAPPDATA
$originalHome = $env:ADP_HOME
$package = (Resolve-Path -LiteralPath $Bin).Path
$rootDir = (New-Item -ItemType Directory -Path $Root).FullName
$state = Join-Path $rootDir 'ArkeDrivePool'
$target = Join-Path $rootDir 'Programs\ArkeDrivePool'
$fixture = 'fe1b213fc7721698b488e54b0a9c69a65bab9e2d'
try {
    $env:ADP_HOME = $null
    $env:LOCALAPPDATA = $rootDir
    $options = @{NoShortcut=$true;NoMount=$true;Drive=$Drive;Cache=(Join-Path $rootDir 'cache')}
    $null = & "$package\Install.ps1" @options
    $configHash = (Get-FileHash -LiteralPath "$state\config.toml").Hash
    $commit = (Get-Content -Raw -LiteralPath "$package\commit.txt").Trim()
    if ((Get-Content -Raw -LiteralPath "$target\commit.txt").Trim() -cne $commit) {throw 'Installer changed the release identity'}
    foreach ($entry in Get-Content -LiteralPath "$package\SHA256FILES") {
        if ((Get-FileHash -LiteralPath (Join-Path $target $entry.Substring(66))).Hash -ne $entry.Substring(0,64)) {
            throw "Incorrectly installed file $($entry.Substring(66))"
        }
    }
    # Simulate a previous revision marker and its signed-off file list in this fixture only.
    [IO.File]::WriteAllText("$target\commit.txt", $fixture + [char]10)
    $hash = (Get-FileHash -LiteralPath "$target\commit.txt").Hash.ToLowerInvariant()
    $manifest = Get-Content -LiteralPath "$target\SHA256FILES" | ForEach-Object {
        if ($_.EndsWith('  commit.txt')) {$hash + '  commit.txt'} else {$_}
    }
    [IO.File]::WriteAllLines("$target\SHA256FILES", [string[]]$manifest)
    $null = & "$package\Install.ps1" @options
    $backup = Get-ChildItem -LiteralPath "$state\versions" -Directory -Filter "$fixture-*" | Select-Object -First 1
    if (!$backup -or (Get-FileHash -LiteralPath "$($backup.FullName)\config.toml").Hash -ne $configHash) {throw 'Upgrade failed to preserve the previous configuration'}
    if ((Get-Content -Raw -LiteralPath "$target\commit.txt").Trim() -cne $commit) {throw 'Upgrade failed'}
    $null = & "$($backup.FullName)\Install.ps1" @options
    if ((Get-Content -Raw -LiteralPath "$target\commit.txt").Trim() -cne $fixture) {throw 'Rollback failed'}
    & "$target\Uninstall.ps1" -Confirm:$false
    if ((Test-Path -LiteralPath "$target\adp.exe") -or (Get-FileHash -LiteralPath "$state\config.toml").Hash -ne $configHash) {throw 'Uninstall failed to preserve profile'}
    Write-Host 'PASS packaged install, upgrade, rollback and uninstall with preserved profile'
} finally {
    $env:ADP_HOME = $originalHome
    $env:LOCALAPPDATA = $original
}
