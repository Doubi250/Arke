# Run from the repository root with PowerShell 7.4+, WinFsp SDK, Git and libclang.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('tests','package')][string]$Job,
    [switch]$Repackage
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$head = (git rev-parse HEAD).Trim()
if ($env:SHA -and ($head -cne $env:SHA)) {throw 'Unexpected source commit'}
if ($env:GITHUB_ACTIONS -and $Repackage) {throw 'CI packages must be built from source'}
if ($env:GITHUB_ACTIONS -and (git status --porcelain --untracked-files=no)) {throw 'Dirty checkout'}
$base = (Select-String -Path Cargo.toml -Pattern '^version = "([0-9.]+)"$' | Select-Object -First 1).Matches[0].Groups[1].Value
if ($env:VERSION) {
    if ($env:VERSION -cnotmatch '^\d+\.\d+\.\d+(?:-rc\.[1-9]\d*)?
$revision = if ($env:TAG) {($env:TAG -split '-')[-1]} else {'0'}
$env:ARKE_VERSION = "$base-adp.$revision"
$env:ARKE_COMMIT = $head.Substring(0,12)
$env:ARKE_RELEASES_REPO = ''
if ($Job -eq 'tests') {
    cargo fmt --all --check
    Push-Location adp
    try {
        cargo fmt --all --check
        cargo clippy --locked --all-targets -- -D warnings
        cargo test --locked
        cargo test --locked --lib windows_mount -- --ignored --test-threads=1
    } finally { Pop-Location }
    cargo clippy --locked --workspace --all-targets -- -D warnings
    cargo nextest run --locked --workspace --profile ci
    if ($env:GITHUB_ACTIONS) {
        Copy-Item target/nextest/ci/junit.xml target/nextest/ci/main.xml
        # Upstream's destructive recycle-bin tests run only on a disposable runner.
        cargo nextest run --locked --workspace --profile ci --run-ignored only --test-threads 1 -E "(test(/fast_recycle::tests::/) | test(/live_recycle::/)) & not test(/_timing$/)"
    }
    return
}
if (!$Repackage) {
    Push-Location adp
    try { cargo build --release --locked --bins } finally { Pop-Location }
    cargo build --release --locked -p arke-app --bin arke
}
$name = "arke-drive-pool-$env:ARKE_VERSION-windows-x64"
$out = (New-Item -ItemType Directory -Force -Path dist/adp).FullName
if (Get-ChildItem -LiteralPath $out -File) {throw 'Use an empty dist/adp for packaging'}
$dir = (New-Item -ItemType Directory -Path (Join-Path 'dist' ("stage-" + [guid]::NewGuid()))).FullName
$bin = (New-Item -ItemType Directory -Path "$dir/$name").FullName
Copy-Item target/release/arke.exe,adp/target/release/adp.exe,adp/target/release/adpd.exe,LICENSE,NOTICE,THIRD_PARTY_LICENSES.md,THIRD_PARTY_NOTICES.md -Destination $bin
Copy-Item adp/README.md,adp/scripts/*.ps1 -Destination $bin
if (Test-Path adp/docs) { Copy-Item -LiteralPath adp/docs -Destination "$bin/docs" -Recurse }
Copy-Item "${env:ProgramFiles(x86)}\WinFsp\License.txt" -Destination "$bin/WinFsp-License.txt"
New-Item -ItemType File -Path "$bin/portable" | Out-Null
[IO.File]::WriteAllText("$bin/commit.txt","$head`n")
Copy-Item "$bin/commit.txt" "$out/commit.txt"
$notices = "$bin/ADP-LICENSES.txt"
"WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos`nhttps://github.com/winfsp/winfsp" | Set-Content -Encoding utf8 $notices
$metadata = cargo metadata --locked --manifest-path adp/Cargo.toml --format-version 1 --filter-platform x86_64-pc-windows-msvc | ConvertFrom-Json -Depth 100
$licenseFile = [IO.StreamWriter]::new($notices,$true)
try {
    foreach ($pkg in ($metadata.packages | Sort-Object name,version)) {
        $licenseFile.WriteLine("`n=== $($pkg.name) $($pkg.version) · $($pkg.license) · $($pkg.repository) ===")
        foreach ($f in Get-ChildItem -LiteralPath (Split-Path $pkg.manifest_path) -File -Filter '*' | Where-Object Name -Match '^(COPYING|NOTICE|LICEN[SC]E|UNLICENSE)(\.|-|$)') {
            $licenseFile.WriteLine([IO.File]::ReadAllText($f.FullName))
        }
    }
} finally { $licenseFile.Dispose() }
$files = Get-ChildItem -File -Recurse -LiteralPath $bin | Sort-Object FullName | ForEach-Object {
    $relative = [IO.Path]::GetRelativePath($bin, $_.FullName).Replace('\','/')
    (Get-FileHash -Algorithm SHA256 -LiteralPath $_.FullName).Hash.ToLowerInvariant() + '  ' + $relative
}
[IO.File]::WriteAllLines("$bin/SHA256FILES", [string[]]$files)
[IO.Compression.ZipFile]::CreateFromDirectory($dir,"$out/$name.zip",[IO.Compression.CompressionLevel]::Optimal,$false)
# Exercise the distributed archive, including Unicode paths and a real user-mode mount.
$unpack = "$dir/验收"
[IO.Compression.ZipFile]::ExtractToDirectory("$out/$name.zip",$unpack)
$packed = "$unpack/$name"
if ((Get-Item "$packed/arke.exe").VersionInfo.ProductVersion -cne $env:ARKE_VERSION) {throw 'Unexpected Arke version resource'}
& ./adp/tests/mount.ps1 -Bin $packed
$hash = (Get-FileHash "$out/$name.zip" -Algorithm SHA256).Hash.ToLowerInvariant()
[IO.File]::WriteAllText("$out/SHA256SUMS","$hash  $name.zip`n")
$validation = if ($env:TAG -like 'adp-ci-*') {
    '这是自动构建的 CI 预发布包。已执行 Arke 回归、模拟多账号、真实 WinFsp 挂载及 Windows 服务升级和回退测试。此通道不含实号授权、开机时序与设备性能审核。'
} else {
    '自动验证覆盖 Arke 回归、ADP 的模拟账号和真实 WinFsp 盘符。个人 Google 授权、冷启动与实际性能在受控设备上另行验证，按同一提交和 ZIP 摘要审核。'
}
@"
Windows x64 · Based on Koimsurai/Arke v$base · AGPL-3.0 · [Source](https://github.com/Doubi250/Arke/tree/$head)

个人维护的预发布版，适合小范围试用。将 2–4 个独立 Google Drive 账号映射到同一个盘符。升级前请先备份本地待传内容和索引，逐个核对 Google 授权及文件权限。功能、服务安装方式和访问边界以随包文档为准。

默认在“设备和驱动器”显示 Google Drive (G:)。Arke 设置可管理账号、分配、缓存、访问权限和挂载。授予完整 Drive 权限后，修改及删除会影响原件，已同步文件移入账号的云端回收站。未获完整权限时原有文件的操作受限。

核对 SHA256SUMS，安装 PowerShell 7.4+ 和 WinFsp 2.2，解压并阅读 README.md。需要登录前挂载时，在管理员终端运行 ./Install.ps1 -Service。旧版用户须先停止旧挂载并按升级手册备份，逐个确认 Google 授权。便携数据与原版隔离，未启用上游自动更新。此包未进行 Authenticode 签名。

$validation 首次使用请先测试可恢复的副本。

WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos · https://github.com/winfsp/winfsp
"@ | Set-Content -Encoding utf8 "$out/RELEASE.md"
Write-Host "$hash  $name.zip") {throw 'Unexpected release version'}
    if ($base -cne $env:VERSION -and $env:VERSION -cnotmatch '-rc\.') {throw 'Unexpected source version'}
    $base=$env:VERSION
}
$revision = if ($env:TAG) {($env:TAG -split '-')[-1]} else {'0'}
$env:ARKE_VERSION = "$base-adp.$revision"
$env:ARKE_COMMIT = $head.Substring(0,12)
$env:ARKE_RELEASES_REPO = ''
if ($Job -eq 'tests') {
    cargo fmt --all --check
    Push-Location adp
    try {
        cargo fmt --all --check
        cargo clippy --locked --all-targets -- -D warnings
        cargo test --locked
        cargo test --locked --lib windows_mount -- --ignored --test-threads=1
    } finally { Pop-Location }
    cargo clippy --locked --workspace --all-targets -- -D warnings
    cargo nextest run --locked --workspace --profile ci
    if ($env:GITHUB_ACTIONS) {
        Copy-Item target/nextest/ci/junit.xml target/nextest/ci/main.xml
        # Upstream's destructive recycle-bin tests run only on a disposable runner.
        cargo nextest run --locked --workspace --profile ci --run-ignored only --test-threads 1 -E "(test(/fast_recycle::tests::/) | test(/live_recycle::/)) & not test(/_timing$/)"
    }
    return
}
if (!$Repackage) {
    Push-Location adp
    try { cargo build --release --locked --bins } finally { Pop-Location }
    cargo build --release --locked -p arke-app --bin arke
}
$name = "arke-drive-pool-$env:ARKE_VERSION-windows-x64"
$out = (New-Item -ItemType Directory -Force -Path dist/adp).FullName
if (Get-ChildItem -LiteralPath $out -File) {throw 'Use an empty dist/adp for packaging'}
$dir = (New-Item -ItemType Directory -Path (Join-Path 'dist' ("stage-" + [guid]::NewGuid()))).FullName
$bin = (New-Item -ItemType Directory -Path "$dir/$name").FullName
Copy-Item target/release/arke.exe,adp/target/release/adp.exe,adp/target/release/adpd.exe,LICENSE,NOTICE,THIRD_PARTY_LICENSES.md,THIRD_PARTY_NOTICES.md -Destination $bin
Copy-Item adp/README.md,adp/scripts/*.ps1 -Destination $bin
if (Test-Path adp/docs) { Copy-Item -LiteralPath adp/docs -Destination "$bin/docs" -Recurse }
Copy-Item "${env:ProgramFiles(x86)}\WinFsp\License.txt" -Destination "$bin/WinFsp-License.txt"
New-Item -ItemType File -Path "$bin/portable" | Out-Null
[IO.File]::WriteAllText("$bin/commit.txt","$head`n")
Copy-Item "$bin/commit.txt" "$out/commit.txt"
$notices = "$bin/ADP-LICENSES.txt"
"WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos`nhttps://github.com/winfsp/winfsp" | Set-Content -Encoding utf8 $notices
$metadata = cargo metadata --locked --manifest-path adp/Cargo.toml --format-version 1 --filter-platform x86_64-pc-windows-msvc | ConvertFrom-Json -Depth 100
$licenseFile = [IO.StreamWriter]::new($notices,$true)
try {
    foreach ($pkg in ($metadata.packages | Sort-Object name,version)) {
        $licenseFile.WriteLine("`n=== $($pkg.name) $($pkg.version) · $($pkg.license) · $($pkg.repository) ===")
        foreach ($f in Get-ChildItem -LiteralPath (Split-Path $pkg.manifest_path) -File -Filter '*' | Where-Object Name -Match '^(COPYING|NOTICE|LICEN[SC]E|UNLICENSE)(\.|-|$)') {
            $licenseFile.WriteLine([IO.File]::ReadAllText($f.FullName))
        }
    }
} finally { $licenseFile.Dispose() }
$files = Get-ChildItem -File -Recurse -LiteralPath $bin | Sort-Object FullName | ForEach-Object {
    $relative = [IO.Path]::GetRelativePath($bin, $_.FullName).Replace('\','/')
    (Get-FileHash -Algorithm SHA256 -LiteralPath $_.FullName).Hash.ToLowerInvariant() + '  ' + $relative
}
[IO.File]::WriteAllLines("$bin/SHA256FILES", [string[]]$files)
[IO.Compression.ZipFile]::CreateFromDirectory($dir,"$out/$name.zip",[IO.Compression.CompressionLevel]::Optimal,$false)
# Exercise the distributed archive, including Unicode paths and a real user-mode mount.
$unpack = "$dir/验收"
[IO.Compression.ZipFile]::ExtractToDirectory("$out/$name.zip",$unpack)
$packed = "$unpack/$name"
if ((Get-Item "$packed/arke.exe").VersionInfo.ProductVersion -notlike "$base*") {throw 'Unexpected Arke version resource'}
& ./adp/tests/mount.ps1 -Bin $packed
$hash = (Get-FileHash "$out/$name.zip" -Algorithm SHA256).Hash.ToLowerInvariant()
[IO.File]::WriteAllText("$out/SHA256SUMS","$hash  $name.zip`n")
@"
Windows x64 · Based on Koimsurai/Arke v$base · AGPL-3.0 · [Source](https://github.com/Doubi250/Arke/tree/$head)

个人维护的预发布版，适合小范围试用。将 2–4 个独立 Google Drive 账号映射到同一个盘符。升级前请先备份本地待传内容和索引，逐个核对 Google 授权及文件权限。功能、服务安装方式和访问边界以随包文档为准。

默认在“设备和驱动器”显示 Google Drive (G:)。Arke 设置可管理账号、分配、缓存、访问权限和挂载。授予完整 Drive 权限后，修改及删除会影响原件，已同步文件移入账号的云端回收站。未获完整权限时原有文件的操作受限。

核对 SHA256SUMS，安装 PowerShell 7.4+ 和 WinFsp 2.2，解压并阅读 README.md。需要登录前挂载时，在管理员终端运行 ./Install.ps1 -Service。旧版用户须先停止旧挂载并按升级手册备份，逐个确认 Google 授权。便携数据与原版隔离，未启用上游自动更新。此包未进行 Authenticode 签名。

自动验证覆盖 Arke 回归、ADP 的模拟账号和真实 WinFsp 盘符。个人 Google 授权、冷启动与实际性能在受控设备上另行验证，按同一提交和 ZIP 摘要审核。首次使用请先测试可恢复的副本。

WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos · https://github.com/winfsp/winfsp
"@ | Set-Content -Encoding utf8 "$out/RELEASE.md"
Write-Host "$hash  $name.zip"
