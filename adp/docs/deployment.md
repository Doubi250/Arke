# 部署、升级与自动合并

## 独立便携安装

1. 安装 WinFsp 2.2 与 PowerShell 7.4+。从 [Doubi250/Arke Releases](https://github.com/Doubi250/Arke/releases) 的同一个版本下载 Windows x64 ZIP、`SHA256SUMS` 和 `commit.txt`。当前是未签名的预发布包。
2. 在下载目录打开 PowerShell。以下命令要求目录中使用同一版的校验文件。确认来源和哈希后才执行脚本。

```powershell
$line = (Get-Content -Raw -LiteralPath .\SHA256SUMS).Trim()
if ($line -cnotmatch '^([a-f0-9]{64})  (arke-drive-pool-[a-z0-9.-]+-windows-x64\.zip)$') {throw 'Unexpected package name'}
$zip = $Matches[2]
if ((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash -ne $Matches[1]) {throw 'Checksum mismatch'}
Expand-Archive -LiteralPath $zip -DestinationPath .\ADP
Set-Location (Join-Path .\ADP ([IO.Path]::GetFileNameWithoutExtension($zip)))
# 在本人管理员终端安装服务，个人会话模式可去掉 -Service
pwsh -NoProfile -File .\Install.ps1 -Service
```

3. 桌面程序位于 `%LOCALAPPDATA%\Programs\ArkeDrivePool`，原有 Scoop 和普通版设置独立保留。服务二进制位于 `%ProgramFiles%\ArkeDrivePool`，状态目录是 `%ProgramData%\ArkeDrivePool`。服务依赖 WinFsp.Launcher。Windows 登录后用户会话只启动卷标及图标助手。服务可独立挂载和传输，默认仅文件所有者、服务与系统访问。其他 Windows 身份须在云盘设置获得单独文件授权。
4. 便携模式使用 `%LOCALAPPDATA%\ArkeDrivePool`，`-Login` 可在用户登录后挂载。首次可传 `-Drive X` 或 `-Cache D:\PrivateCache`。只在需要时向服务安装器传入本机代理，例如 `-Proxy http://127.0.0.1:7890`。仅登录后可用的代理会影响登录前的云端同步，挂载和本地缓存读取可离线工作。
5. 打开开始菜单中的 **Drive Pool**，在设置中按[授权说明](google-oauth.md)添加账号。未授权时没有可用云端容量。配置、缓存、恢复资料、测试回执与错误日志均属私人数据。

## 非便携安装和设置迁移

使用已配置的个人 Scoop 源时，在开始菜单中打开 **Drive Pool**。检查 `scoop prefix arke`，其中的 `arke.exe` 应是快捷方式的直接目标。该目录不应含有 `portable`、`portable.txt` 或 `data`。安装脚本中的 `Install.ps1` 用于另装便携版，Scoop 用户无需执行。

1. 关闭 Drive Pool 的文件操作和窗口，运行 `arke --quit`。复制 `%APPDATA%\Arke`、`%LOCALAPPDATA%\Arke`、原安装清单和快捷方式，保留单独的便携数据。如已启用系统服务，检查 `adp.exe --json status` 和 `adp.exe --json doctor`，等上传和冲突处理结束后再升级。
2. 用 `scoop search '^arke$'` 和 `scoop info local/arke` 核对来源及版本。已通过该源安装时运行 `scoop update arke`。检查原设置、历史记录、文件夹处理程序和搜索。索引使用原来的本地数据目录，云端凭据独立保存在服务配置中。
3. 首次安装后台时从 Scoop 的当前程序目录按需运行 `Install-Service.ps1`。已安装时由清单检查服务升级，可能短暂重新挂载。不要重复初始化同一组账号。卷标和图标助手由登录项单独启动，关闭桌面窗口不会停止系统服务。
4. 普通桌面设置需恢复时，退出 Drive Pool，先另存当前状态，再用备份还原对应的 Roaming 文件。不要把过期的服务数据库覆盖到已有写入的云盘上。云盘恢复另见[恢复指南](recovery.md)。

### 仅在本机使用自定义名称和图标

Windows 非便携版可以从 `%LOCALAPPDATA%Arkedrive-pool-appearance` 读取本机外观。将单行显示名保存为 UTF-8 编码的 `name.txt`。要更换图标，请放入 Windows 使用的 `app.ico`、侧栏使用的 `app-32.png` 和关于页使用的 `app-96.png`。完全退出后重新启动即可生效。要恢复默认外观，把这个目录移到别处再重启。

外观文件留在本机，升级时无需修改程序文件。Windows 程序属性、软件包、服务标识和命令名称保持原值。开始菜单快捷方式可单独设置名称和图标。

## 从便携版迁入系统服务

1. 先在旧版目录运行 `.\adp.exe --json status` 和 `.\adp.exe --json doctor`。查看 `transfer list`，处理待传、冲突或缺失文件。备份索引、拓扑、原程序、启动快捷方式和缓存。选择未占用的盘符，确认本机可容纳缓存副本。旧版程序的测试目录宜使用本机短路径。
2. 关闭这份便携 Drive Pool 和打开的文件。先执行旧程序的 `.\adp.exe unmount`。若为协议 v2 便携实例，再运行 `.\adp.exe call pool.stop`。确认该目录的 adpd 已退出。另一个 Scoop 安装不参与升级。
3. 在已核对的新版 ZIP 解压目录，使用本人管理员终端运行 `.\Install.ps1 -Service`。安装器取得旧会话锁、备份 SQLite、核对工作文件、保留原有缓存并建立独立服务副本。旧配置改名为 `config.pre-service.toml`。只在密钥交接完成后才允许联网。保留旧的 profile 和缓存，不得同时恢复旧后台。
4. 核对 `status` 的 `pool`、`volume`、`accounts` 和 `pending`，检查 `doctor`。两账号升级权限后先只读比较目录投影，随后验证新样本。若目标盘符或 Google 身份不符，先停止写入。
5. 已安装系统服务再次升级时，先关闭这份 Drive Pool 和占用文件，保留系统服务运行。新包 `.\Install.ps1 -Service` 检查身份、队列、索引、程序哈希，按需更新。单独维护服务可用 `.\Install-Service.ps1 -Update`。桌面程序版本备份在本人数据目录的 `versions`，服务及索引备份在服务状态目录的 `versions`。

### 在原盘仍可用时预先授权

如果希望在停盘前完成确认，在新包解压目录运行下面的命令。把 A、B 替换为旧配置里的真实账号键。客户端只读旧配置和账号表，使用桌面 OAuth 的 PKCE 流程。一旦选错账号或权限不足，当前步骤会失败。新的刷新凭据在单独的 Windows DPAPI 记录中保存。原账号仍由旧后台运行。

```powershell
$old=Join-Path $env:LOCALAPPDATA 'ArkeDrivePool'
.\adp.exe client prepare --from $old --alias A
.\adp.exe client prepare --from $old --alias B
.\adp.exe --json client check-prepared --from $old
```

看到全部账号就绪后再停旧后台。若决定取消，用 `client check-prepared --from $old --discard` 清除待移交的本地授权。此命令不撤销 Google 端的许可。给 `prepare` 加 `--no-browser` 可自行在另一浏览器打开本次链接。不要把一次性地址、会话日志或私人配置放进公开仓库。

在管理员终端执行 `.\Install-Service.ps1 -From $old -Drive G -Prepared` 时，安装器会先复核身份和范围，接着迁移。服务确认接收后，安装器清除临时凭据。然后运行 `.\Install.ps1 -Service` 安装桌面程序。采用下面的受限验收流程时请选用测试盘符并追加 `-Validation`。未加 `-Prepared` 会沿用原范围，后续可逐账号重新授权。

## 验收安装和回退

格式 3 之间的升级和回退、云盘面板操作及数据范围见[云盘文件、空间与下载恢复](drive-inspection.md)。

已有系统服务可在维护时段从解压并校验的候选包运行 `Install-Service.ps1 -Update -Validation -Drive W`。原盘会暂时撤下。要求空闲测试盘符、两个完整授权的就绪账号、在线、本地优先、后台运行、无文件占用及未传任务。脚本先备份索引、原程序与配置。临时盘符仅在验收会话生效，写入限定在随机验收根，暂停对额外 Windows 用户的授权。

完成[同包验收](testing.md#同包实号验收)后，从同一包执行 `Install-Service.ps1 -Update -Activate`。激活校验两个程序的哈希和清理回执，恢复原盘符与访问配置。中断时先检查服务、回执和待写状态，勿手工删掉验收标记。

维护者可先在同机用空闲盘符和旧版停写副本做受限验收。使用 `Install-Service.ps1 -Validation -From <旧目录> -Drive W`。服务生成随机根，限制盘符写入范围。按[测试手册](testing.md)验证后，必须核对样本已进入回收站、队列已清空，再在设置切回目标盘符，用原包 `Install-Service.ps1 -Update -Activate` 启用正常写入。随后从原包 `Install.ps1 -Service` 安装对应桌面程序。新建的独立服务不能直接覆盖已存在的服务目录。

- 尚未产生新业务写入时，先确认服务没有待处理操作。使用 `Remove-Service.ps1`（已完整安装桌面时用 `Uninstall.ps1`）保留服务资料，确保新后台与自启动均停止。将原用户目录中保留的 `config.pre-service.toml` 恢复为 `config.toml`，配套原缓存、原数据库和旧版程序启动。需要时用原身份重新授权并重新索引。
- 已产生写入时，先按[恢复指南](recovery.md)保全服务状态、增量、冲突和用户数据，核对已上传与未上传的差异。旧程序不能使用新格式的数据库。不可将旧库直接覆盖新库或通过批量删除云端文件回退。
- 安装中途失败时保留停写副本和服务诊断文件。检查 `handoff.pending`、`service-error.log`、服务和目标盘符。先使现有后台可检查，避免强行清除资料。卸载前核对未传和占用，保留用户数据及 WinFsp。Google 云端授权另行管理。

## GitHub Actions

**[一键补同步上游](https://github.com/Doubi250/Arke/actions/workflows/adp-catchup.yml)** 适用于定时队列延迟或上次任务失败的情况。在 Actions 页面点 **Run workflow**，保留 `adp/stable` 并确认。无需输入标签、修订号或提交。它和定时任务共用版本选择、并发控制、测试与发包流程。若正在构建，补触发会排队。已有完整版本时，只有检查任务执行。若正式版和 RC 同时待处理，一次处理一个，优先正式版。

[ADP verified merge and release](https://github.com/Doubi250/Arke/actions/workflows/adp.yml) 在默认分支 `adp/stable` 上运行。每小时的第 13 和第 43 分钟查询上游已发布的正式版和 RC。发现新版本时，先锁定标签对应的完整提交，再生成合并候选。若两个通道同时有新版本，先处理正式版，下一轮处理更新的 RC。草稿、夜间构建和不符合版本格式的标签不参与。已具备完整包时只做检查。

正式版进入 `adp/stable`，候选版进入对应的 `adp/preview/X.Y.Z`，例如 `adp/preview/0.13.0`。同一版本的后续 RC 继承前次预览合并。正式版本从稳定分支和上游正式标签构建。上游的 Actions 文件不会替换本仓的工作流。遇到代码冲突、测试失败、来源提交变化或基线变化时停止晋级。

| 模式 | 行为 |
|---|---|
| `sync` | 定时任务使用此模式。验证通过后快进目标分支，发布同一 ZIP 为 `adp-ci-vX.Y.Z-0` 或 `adp-ci-vX.Y.Z-rc.N-0`。仅声明自动验证范围 |
| `verify` | 生成和验证候选，保留产物，分支不变 |
| `merge` | 将验证过的提交快进到目标分支，跳过发包 |
| `release` | 需要 `adp-release` 的同包实机审核，使用正整数修订号，例如 `adp-v0.13.0-1`。原子推送分支和标签 |

手动运行时，`source` 可选 `latest`、`stable`、已发布的精确上游标签或本仓的 `adp/integration`。后者仅供人工选择，不能自动发包。`expected` 可指定完整提交 SHA。以下命令只验证最新版本。

```bash
gh workflow run adp.yml -R Doubi250/Arke --ref adp/stable -f source=latest -f mode=verify
gh run list -R Doubi250/Arke --workflow adp.yml --limit 5
```

[GitHub 定时触发](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows#schedule)可能排队。公开仓库连续 60 天没有活动时，GitHub 可能停用定时工作流。可在 Actions 中重新启用，再手动使用 `sync` 检查更新。个人 Scoop 源另行检查 Releases，只接受匹配的 x64 ZIP、`SHA256SUMS`、`commit.txt` 和 `RELEASE.md` 都上传完成的版本。安装版号末段是包修订号，例如 `0.13.0-rc.2.0`。正式版 `0.13.0.0` 的顺序高于同系列的 RC。

准备任务先测试真实分叉合并、冲突中止、已包含来源、SHA 和标签不匹配及候选修改验证流程等分支。随后生成精确合并提交和 git bundle。Windows 两个任务从同一 bundle 检出并校验 SHA，分别做测试与打包。独立 Windows 服务任务从同一 ZIP 检查启停、权限、模拟验收、老版本升级和回退。Linux 写入任务依赖上述检查全部成功，检查基线、提交祖先关系、ZIP、包内文件清单和哈希。只有经过验证的候选才会晋级。此流程限制工作流自己的写入，仓库管理员仍需避免直接推送稳定分支。

实机审核版从开始即使用 `mode=release` 和最终标签。受保护环境 `adp-release` 挂起晋级。取回本次运行的 ZIP、提交与摘要，完成实机验证后保留脱敏报告。审核备注严格使用 `adp-evidence-v1 <运行ID> <合并SHA> <ZIP的SHA256> <报告的SHA256>`，各摘要均为小写十六进制。流程从 GitHub [审核记录](https://docs.github.com/en/rest/actions/workflow-runs#get-the-review-history-for-a-workflow-run)核对批准状态、环境、此次运行、受测提交和包，公开报告摘要。授权、邮箱、账号标识、真实路径或内部回执均不要放入审核备注。自动通道不向实机审核通道提交验收记录。

发生冲突时保留原分支。维护者需在独立分支上解决冲突，复核后再引用对应提交。涉及 `.github/workflows` 或 `.github/adp` 的变化须单独审核，候选不能直接修改验证流程。发布 API 若在标签推送后失败，先比较稳定分支、标签、产物 `commit.txt` 和校验和，用相同受测产物补建 Release。不可移动已公开的标签。自动通道若在分支快进后发包失败，应先核对标签和草稿。没有占用的标签可直接重试原版本。

## 分发

Arke 与本分支保留 AGPL-3.0 许可证和 NOTICE。包中附 Drive Pool 的第三方声明、ADP 依赖声明、WinFsp 许可和原作者说明。WinFsp 独立安装。每个版本的源码对应发布标签及 `commit.txt`。发布包不携带个人 OAuth 客户端或账号信息，便携版不使用上游自动更新。

WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos · https://github.com/winfsp/winfsp
