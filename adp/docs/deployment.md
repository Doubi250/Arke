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
pwsh -NoProfile -File .\Install.ps1
```

3. 安装在当前用户的 `%LOCALAPPDATA%\Programs\ArkeDrivePool`，创建开始菜单快捷方式。数据位于 `%LOCALAPPDATA%\ArkeDrivePool` 和配置指向的缓存盘。已有 Scoop 安装保持原样。用普通用户会话挂载。首次可用 `-Drive X` 选择空闲盘，`-Cache D:\PrivateCache` 指定独立缓存根，`-Login` 才创建登录挂载快捷方式。`-NoShortcut` 和 `-NoMount` 适合隔离演练。
4. 打开开始菜单 **Arke Drive Pool**，依照 [授权说明](google-oauth.md) 添加账号。初始只有空的只读入口。授权前没有可用的云端容量。遇到执行策略或企业管控阻止脚本时，核实来源和组织要求，不要全局放宽策略。

## 更新和退回

关闭便携版 Arke，确认 `transfer list` 无未完成项目，备份 [索引和本机写入区](recovery.md)。运行 `adp unmount` 后等待后台退出。从新版本的原始解压目录运行安装程序。安装器核对包内 SHA256FILES，版本变化时将上个版本的程序与配置副本保存在 `%LOCALAPPDATA%\ArkeDrivePool\versions\<提交>-<UTC时间>`，沿用实际数据目录。

需要退回时同样先停止并备份。从保存的旧版目录或已校验的旧版 ZIP 再运行 `Install.ps1`。该操作只回退程序。若数据库格式已变化，须配套恢复同一时点的数据库与缓存，先独立保存后续产生的本机写入。卸载运行安装目录中的 `Uninstall.ps1`。用户设置、配置、缓存、WinFsp、授权和云端文件保留。

## GitHub Actions

[ADP verified merge and release](https://github.com/Doubi250/Arke/actions/workflows/adp.yml) 在 fork 的 `adp/stable` 上通过 Run workflow 启动。单次触发后自动完成，没有定时轮询。`source` 可选 `latest`、上游正式标签 `vX.Y.Z` 或本 fork 的 `adp/integration`。建议填写 `expected` 固定来源完整提交 SHA。

| mode | 成功后的动作 |
|---|---|
| `verify` | 生成候选合并，执行双 workspace 测试、构建、挂载和安装验证，保留产物，不推动分支 |
| `merge` | 全部通过且稳定分支未变化时自动快进到受测提交 |
| `release` | 额外要求与 Cargo 版本匹配的新标签 `adp-vX.Y.Z-N`，原子推送分支和标签，将本次受测包发布为预发布版 |

```bash
gh workflow run adp.yml -R Doubi250/Arke --ref adp/stable -f source=latest -f mode=verify
gh run list -R Doubi250/Arke --workflow adp.yml --limit 5
```

准备任务先测试真实分叉合并、冲突中止、已包含来源、SHA 和标签不匹配及候选修改验证流程等分支。随后生成精确合并提交和 git bundle。Windows 两个任务从同一 bundle 检出并校验 SHA，分别做测试与打包。Linux 写入任务依赖二者成功，检查基线、提交祖先关系、ZIP、包内文件清单和哈希。只有经过验证的候选才会晋级。此流程限制工作流自己的写入，仓库管理员仍需避免直接推送稳定分支。

发生冲突时基线保持不变。在 `adp/integration` 处理并提交，再指定该分支重新触发。涉及 `.github/workflows` 或 `.github/adp` 的变化须单独审核，候选不能直接修改验证流程。发布 API 若在标签推送后失败，先比较稳定分支、标签、产物 `commit.txt` 和校验和，用相同受测产物补建 Release。不可移动已公开的标签。

## 分发

Arke 与本分支保留 AGPL-3.0 许可证和 NOTICE。包中附 Arke 的第三方声明、ADP 依赖声明、WinFsp 许可和原作者说明。WinFsp 独立安装。每个版本的源码对应发布标签及 `commit.txt`。发布包不携带个人 OAuth 客户端或账号信息，便携版不使用上游自动更新。

WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos · https://github.com/winfsp/winfsp
