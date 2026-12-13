# 部署、升级与自动合并

## 个人安装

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
5. 打开开始菜单中的 **Arke Drive Pool**，在设置中按[授权说明](google-oauth.md)添加账号。未授权时没有可用云端容量。配置、缓存、恢复资料、测试回执与错误日志均属私人数据。

## 从便携版迁入系统服务

1. 先在旧版目录运行 `.\adp.exe --json status` 和 `.\adp.exe --json doctor`。查看 `transfer list`，处理待传、冲突或缺失文件。备份索引、拓扑、原程序、启动快捷方式和缓存。选择未占用的盘符，确认本机可容纳缓存副本。旧版程序的测试目录宜使用本机短路径。
2. 关闭这份便携 Arke 和打开的文件。先执行旧程序的 `.\adp.exe unmount`。若为协议 v2 便携实例，再运行 `.\adp.exe call pool.stop`。确认该目录的 adpd 已退出。另一个 Scoop 安装不参与升级。
3. 在已核对的新版 ZIP 解压目录，使用本人管理员终端运行 `.\Install.ps1 -Service`。安装器取得旧会话锁、备份 SQLite、核对工作文件、保留原有缓存并建立独立服务副本。旧配置改名为 `config.pre-service.toml`。只在密钥交接完成后才允许联网。保留旧的 profile 和缓存，不得同时恢复旧后台。
4. 核对 `status` 的 `pool`、`volume`、`accounts` 和 `pending`，检查 `doctor`。两账号升级权限后先只读比较目录投影，随后验证新样本。若目标盘符或 Google 身份不符，先停止写入。
5. 已安装系统服务再次升级时，先关闭这份 Arke 和占用文件，保留系统服务运行。新包 `.\Install.ps1 -Service` 检查身份、队列、索引、程序哈希，按需更新。单独维护服务可用 `.\Install-Service.ps1 -Update`。桌面程序版本备份在本人数据目录的 `versions`，服务及索引备份在服务状态目录的 `versions`。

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

维护者可先在同机用空闲盘符和旧版停写副本做受限验收。使用 `Install-Service.ps1 -Validation -From <旧目录> -Drive W`。服务生成随机根，限制盘符写入范围。按[测试手册](testing.md)验证后，必须核对样本已进入回收站、队列已清空，再在设置切回目标盘符，用原包 `Install-Service.ps1 -Update -Activate` 启用正常写入。随后从原包 `Install.ps1 -Service` 安装对应桌面程序。新建的独立服务不能直接覆盖已存在的服务目录。

- 尚未产生新业务写入时，先确认服务没有待处理操作。使用 `Remove-Service.ps1`（已完整安装桌面时用 `Uninstall.ps1`）保留服务资料，确保新后台与自启动均停止。将原用户目录中保留的 `config.pre-service.toml` 恢复为 `config.toml`，配套原缓存、原数据库和旧版程序启动。需要时用原身份重新授权并重新索引。
- 已产生写入时，先按[恢复指南](recovery.md)保全服务状态、增量、冲突和用户数据，核对已上传与未上传的差异。旧程序不能使用新格式的数据库。不可将旧库直接覆盖新库或通过批量删除云端文件回退。
- 安装中途失败时保留停写副本和服务诊断文件。检查 `handoff.pending`、`service-error.log`、服务和目标盘符。先使现有后台可检查，避免强行清除资料。卸载前核对未传和占用，保留用户数据及 WinFsp。Google 云端授权另行管理。

## GitHub Actions

[ADP verified merge and release](https://github.com/Doubi250/Arke/actions/workflows/adp.yml) 在 fork 的 `adp/stable` 上通过 Run workflow 启动。验证和合并在触发后自动执行，发布还需同包实机审核。`source` 可选 `latest`、上游正式标签 `vX.Y.Z` 或本 fork 的 `adp/integration`。建议填写 `expected` 固定来源完整提交 SHA。

| mode | 成功后的动作 |
|---|---|
| `verify` | 生成候选合并，执行双 workspace 测试、构建、挂载和安装验证，保留产物，不推动分支 |
| `merge` | 全部通过且稳定分支未变化时自动快进到受测提交 |
| `release` | 额外要求与 Cargo 版本匹配的新标签 `adp-vX.Y.Z-N`，原子推送分支和标签，将本次受测包发布为预发布版 |

```bash
gh workflow run adp.yml -R Doubi250/Arke --ref adp/stable -f source=latest -f mode=verify
gh run list -R Doubi250/Arke --workflow adp.yml --limit 5
```

准备任务先测试真实分叉合并、冲突中止、已包含来源、SHA 和标签不匹配及候选修改验证流程等分支。随后生成精确合并提交和 git bundle。Windows 两个任务从同一 bundle 检出并校验 SHA，分别做测试与打包。独立 Windows 服务任务从同一 ZIP 检查启停、权限、模拟验收、老版本升级和回退。Linux 写入任务依赖上述检查全部成功，检查基线、提交祖先关系、ZIP、包内文件清单和哈希。只有经过验证的候选才会晋级。此流程限制工作流自己的写入，仓库管理员仍需避免直接推送稳定分支。

发布从开始即使用 `mode=release` 和最终标签。受保护环境 `adp-release` 挂起晋级。取回本次运行的 ZIP、提交与摘要，完成实机验证后保留脱敏报告。审核备注严格使用 `adp-evidence-v1 <运行ID> <合并SHA> <ZIP的SHA256> <报告的SHA256>`，各摘要均为小写十六进制。流程从 GitHub [审核记录](https://docs.github.com/en/rest/actions/workflow-runs#get-the-review-history-for-a-workflow-run)核对批准状态、环境、此次运行、受测提交和包，公开报告摘要。授权、邮箱、账号标识、真实路径或内部回执均不要放入审核备注。合并模式保持全自动，发布仅晋级原包。

发生冲突时基线保持不变。在 `adp/integration` 处理并提交，再指定该分支重新触发。涉及 `.github/workflows` 或 `.github/adp` 的变化须单独审核，候选不能直接修改验证流程。发布 API 若在标签推送后失败，先比较稳定分支、标签、产物 `commit.txt` 和校验和，用相同受测产物补建 Release。不可移动已公开的标签。

## 分发

Arke 与本分支保留 AGPL-3.0 许可证和 NOTICE。包中附 Arke 的第三方声明、ADP 依赖声明、WinFsp 许可和原作者说明。WinFsp 独立安装。每个版本的源码对应发布标签及 `commit.txt`。发布包不携带个人 OAuth 客户端或账号信息，便携版不使用上游自动更新。

WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos · https://github.com/winfsp/winfsp
