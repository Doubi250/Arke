# 项目快照和交付包

适用于本机开发、云端归档、在新目录恢复。安装 Git for Windows 后，在项目根目录检查分支和历史、暂存与未暂存改动、未跟踪文件和依赖。创建操作会打包并排队上传。没有自动定时任务。

在服务模式下，CLI 在当前用户权限下读取、打包和恢复本机路径。为临时归档、缓存和本地输出都留出空间。

## 创建与检查

```powershell
Set-Location "$env:LOCALAPPDATA\Programs\ArkeDrivePool"
git -C 'D:\Workspace\App' status --short
$created = .\adp.exe --json snapshot create 'D:\Workspace\App' | ConvertFrom-Json
if ($LASTEXITCODE) { throw 'Snapshot failed' }
$created
.\adp.exe info $created.path
.\adp.exe snapshot list
```

快照位于 `G:\01-Projects\<项目名>\Snapshots\`。保存 `id`，检查 `dependencies` 和上传状态。Git 项目需要已有 HEAD。保存分支、标签和 HEAD 的 Git bundle，暂存区二进制差异及当前工作文件。工作文件集合来自已跟踪和未忽略的新增项。普通目录保存文件清单和正文。不要在打包过程中修改工程。

- 历史提交和暂存补丁可能包含敏感内容。默认跳过工作文件中的 `.env`、`.ssh`、`.aws`、部分凭据文件、构建目录等，不能清除 Git 历史里已经提交的机密。不要把整个用户主目录或 Agent 配置目录作为来源。
- 如确需附带被 Git 忽略的普通文件，使用可重复的 `--include '相对路径'`。路径必须在工程中，不能绕过默认敏感名排除。
- Git LFS 历史、子模块内容、符号链接、外部数据集与构建依赖需另行保存。检查返回的依赖提示。未推送的 LFS 对象和子模块修改应独立备份。

## 比较、恢复与交付

```powershell
.\adp.exe snapshot diff <旧ID> <新ID>
.\adp.exe snapshot compare 'D:\档案\旧.zip' 'D:\档案\新.zip'
.\adp.exe snapshot restore $created.id --to 'D:\Workspace\App-Restored'
git -C 'D:\Workspace\App-Restored' status --short
.\adp.exe snapshot export $created.id --to 'D:\交付\App.zip'
```

`diff` 读取两个已登记快照，`compare` 读取两个本地完整快照的清单，输出删除及新增或修改项。恢复要求新的本机目标目录和足够空间。程序按登记摘要验证归档，并检查路径和条目。恢复后核对分支、暂存区和工作文件，再单独补齐依赖。不从不可信来源恢复并执行代码。

`export` 生成当前工作文件 ZIP，移除 Git bundle、暂存补丁和恢复元数据。仍需人工检查工作文件中的敏感数据。移交前可用 `Get-FileHash` 记录交付包的 SHA-256。另存 `pool export` 清单，便于索引丢失后重新识别已验证的快照。
