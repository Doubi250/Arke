# 命令行与脚本

以下示例使用普通 PowerShell 7。`adp.exe` 和 `adpd.exe` 保持在同一安装目录。命令默认输出带缩进的 JSON，`--json` 输出紧凑 JSON。失败返回非零退出码，错误写入标准错误流。`--help` 可用于任一子命令。

```powershell
Set-Location "$env:LOCALAPPDATA\Programs\ArkeDrivePool"
.\adp.exe mount
.\adp.exe --json status
.\adp.exe doctor
.\adp.exe account list
.\adp.exe pool usage
.\adp.exe list /
.\adp.exe search 'cloud: ext:pdf' --limit 30
.\adp.exe info 'G:\资料\样本.pdf'
```

## 按任务查找

| 任务 | 参数示例，省略 `.\adp.exe` |
|---|---|
| 初始化新配置，仅首次，安装程序已执行 | `init --drive G --cache D:\Cache\ArkeDrivePool` |
| 录入桌面应用，登录本人账号 | `client import 'D:\private\client.json'`、`account add --alias A --primary` |
| 管理成员 | `account readonly B`、`account drain B`、`account pause B`、`account resume B` |
| 设置目录偏好 | `pool bind 'G:\目录' --account B` |
| 本机文件导入到新路径 | `import 'D:\资料\a.bin' 'G:\目录\a.bin'` |
| 独立视图开启时复制一份到统一盘 | `copy 'G:\@Accounts\A\a.bin' 'G:\目录\a.bin'` |
| 另存到本机新文件 | `download 'G:\目录\a.bin' --to 'D:\导出\a.bin'` |
| 原生文档导出 | `export 'G:\@Accounts\A\资料.url' --format pdf --to 'D:\导出\资料.pdf'` |
| 查询、下载历史版本 | `revisions 'G:\目录\a.bin'`、`revision 'G:\目录\a.bin' REV --to 'D:\导出\旧版.bin'` |
| 离线操作 | `pin 'G:\目录'`、`pool offline`、`pool online`、`release 'G:\目录'` |
| 同步与立即尝试提交单项 | `sync`、`sync 'G:\目录\a.bin'` |
| 检查与重试 | `transfer list`、`transfer retry --failed` |
| 迁移并保留源 | `migrate 'G:\目录\a.bin' --account A` |
| 处理冲突、恢复 | `resolve 'G:\目录\a.bin'`、`trash list`、`trash restore ID` |
| 创建、比较和恢复工程 | [项目快照](snapshot.md) |
| 备份索引、重建和导出清单 | [恢复指南](recovery.md) |
| 撤卷、停便携后台或初始无盘符启动 | `unmount`、`call pool.stop`、`mount --headless` |

目录必须已存在。`mount G:` 校验当前配置的盘符。`unmount` 保留后台。系统服务由 Windows 管理，可用 `Start-Service ArkeDrivePool` 和 `Stop-Service ArkeDrivePool`。登录、增量轮询和排队上传是独立过程，命令结束不保证上传完成。

## 读写设置

```powershell
.\adp.exe --json call settings.get
.\adp.exe --json call settings.preview '{"patch":{"placement":"balanced","show_accounts":true}}'
.\adp.exe --json call account.removePlan '{"alias":"B"}'
.\adp.exe cache stats
.\adp.exe --json call metrics.snapshot
```

以上为只读检查。修改请使用 Drive Pool 的云盘设置。脚本批量修改时先读取当前 `pool` 和 `revision`，原样带回 `settings.apply`，并传入与预览一致的 `patch`。

## 自动化读取

```powershell
$adp = "$env:LOCALAPPDATA\Programs\ArkeDrivePool\adp.exe"
$status = & $adp --json status | ConvertFrom-Json
if ($LASTEXITCODE) { throw 'ADP status failed' }
$status.accounts | Select-Object alias,status,available,reserved
if ($status.pending -or $status.conflicts) {
    & $adp --json transfer list | ConvertFrom-Json |
        Select-Object path,state,message
}
& $adp --json call search.query '{"query":"pool: ext:zip","limit":10}'
```

通过 `call` 使用 [协议方法](ipc-api.md)。程序消费 `id`、`logical_id`、`account`、`state` 和 `version` 时请区分句柄所用的本机节点和云端文件 ID。脚本记录路径、邮箱和远端 ID 前先考虑隐私。若只需要搜索，不要将文件正文或令牌发送给外部服务。
