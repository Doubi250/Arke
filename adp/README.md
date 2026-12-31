# Drive Pool

这是基于 [Arke](https://github.com/Koimsurai/Arke) 的独立修改版。由 Doubi250 维护，面向 Windows x64。

将本人管理的 2–4 个独立个人账号合成一个 Windows 盘符。默认显示 **Google Drive (G:)**，位于“设备和驱动器”。在开始菜单中打开 **Drive Pool**。在 **设置 → 云盘** 管理账号、分配、显示、缓存、挂载和 Windows 访问权限。

[预发布版](https://github.com/Doubi250/Arke/releases) · [部署与升级](docs/deployment.md) · [授权](docs/google-oauth.md) · [恢复](docs/recovery.md) · [自动验证](https://github.com/Doubi250/Arke/actions/workflows/adp.yml)

## Windows 11 x64 安装

已使用个人 Scoop 源的用户请按[非便携安装和设置迁移](docs/deployment.md#非便携安装和设置迁移)升级。以下步骤用于独立便携版。

1. 安装 [PowerShell 7.4+](https://github.com/PowerShell/PowerShell/releases) 和 [WinFsp 2.2](https://github.com/winfsp/winfsp/releases/tag/v2.2)。核对 ZIP 的 SHA-256 与同一版本的 SHA256SUMS，解压到本机普通目录。发行包尚未签名。
2. 需要登录前挂载时，以本人管理员身份打开 PowerShell 7，在解压目录运行 `.\Install.ps1 -Service`。其他 Windows 用户默认没有文件访问权限。仅需当前用户会话时，在普通终端运行 `.\Install.ps1`。首次安装可加 `-Drive X` 或 `-Cache D:\Cache\ArkeDrivePool`。已有用户请先按[部署手册](docs/deployment.md)停写与备份，避免两个后台同时写同一个池。
3. 按[授权说明](docs/google-oauth.md)准备本人项目的桌面 OAuth 客户端。在云盘设置导入 JSON，逐个添加 Google 账号。升级可用“重新授权”确认原身份。请核对应用名称、账号和权限。凭据、索引和缓存保存在本机。请勿提交授权材料、个人目录或诊断日志。
4. 等待账号就绪后用小样本验证上传、下载与回收。退出 Drive Pool 后后台仍可工作。手动卸载只撤下卷。可在设置关闭自动挂载，下次重启后仍能通过设置连接系统服务。

## 应用数据

在云盘设置中按目录添加本地双向同步、直接映射或 Hana-CN 加密版本。默认关闭。绑定只由池所有者管理。启用前请阅读[应用目录与恢复](docs/application-sync.md)，升级到索引格式 3 前请保留旧版程序、停服备份和匹配的缓存。

## 原件与副本

- 已有文件映射到统一盘，首次扫描不搬动原件。完整 `drive` 授权和文件权限都允许时，编辑会修改原账号的原文件。改名或移动合并目录会修改各账号的来源目录。只在网页或手机端移动某个账号的目录时，仅该来源随之变化。
- 同名目录合并，同名文件自动编号。第二份 `照片.jpg` 可显示为 `照片 (2).jpg`。Drive Pool 的账号标签独立于路径。默认隐藏 `@Accounts`，可在设置开启独立只读账号视图。星标、最近、离线、传输与冲突、回收站可分别控制。
- 删除会将已同步原件移入所属账号的 Google Drive 回收站。恢复依赖对应权限和云端保留情况。Google 原生文档以链接和导出方式提供。
- 新文件按主账号优先、剩余空间优先或均衡分配策略整份存到单个账号。各账号可单独预留。`pool usage` 的 `largest` 是最大整文件可用空间。仅叠加独立额度。聚合容量不提供冗余。
- 默认本地优先，保存后查看“传输与冲突”确认上传。切到云端同步后，显式单文件刷盘等待确认，未主动刷盘的程序关闭文件后继续异步上传。
- 云盘设置显示缓存位置、容量与可清理量。默认可淘汰缓存 80 GiB，缩略图 2 GiB，本地最低保留 40 GiB。固定、待传和恢复数据另计。数据库、虚拟机和活跃工程宜在本机运行，按需用[工程快照](docs/snapshot.md)归档。每个池只用一台电脑写入。

## 日常使用

以下命令在程序目录运行。Scoop 版用 `scoop prefix arke` 查看路径，独立安装版位于 `%LOCALAPPDATA%\Programs\ArkeDrivePool`。`--json` 输出结构化结果，`--help` 查看命令和参数。

```powershell
.\adp.exe pool usage
.\adp.exe search 'account:A ext:pdf'
.\adp.exe info 'G:\资料\样例.pdf'
.\adp.exe pin 'G:\资料\样例.pdf'
.\adp.exe release 'G:\资料\样例.pdf'
.\adp.exe pool bind 'G:\资料' --account B
.\adp.exe migrate 'G:\资料\样例.pdf' --account B
.\adp.exe transfer list
.\adp.exe transfer retry --failed
.\adp.exe trash list
.\adp.exe snapshot create 'D:\project'
.\adp.exe snapshot list
.\adp.exe unmount
```

可用 `account pause B`、`account readonly B`、`account drain B` 和 `account resume B` 控制账号。`pool offline` 暂停网络，`pool online` 恢复。搜索 `cloud:`、`pool:`、`account:`、`ext:`、`size:>5mb`、`starred:`、`gdoc:`、`pending:`、`conflict:` 使用本机索引。`gcontent:关键词` 会向 Google 提交检索请求。

## 验收与维护

请在安装目录执行 `.\Test-GoogleDrivePool.ps1 -First A -Second B -Cleanup`。脚本使用独立目录和随机样本，按归属和摘要核验，完成后仅将这组样本移入对应云端回收站。去掉 `-Cleanup` 可保留样本。

更新或卸载前检查 `adp.exe doctor` 和 `adp.exe transfer list`。备份服务的 `%ProgramData%\ArkeDrivePool` 或便携版的 `%LOCALAPPDATA%\ArkeDrivePool`、实际缓存和旧安装包。`Uninstall.ps1` 保留个人资料。可在 Google 账号中单独管理应用授权。

## 使用与开发文档

- [总体架构](docs/architecture.md) · [账号池](docs/account-pool.md) · [整文件分配](docs/allocation-policy.md) · [Windows 盘符](docs/filesystem.md)
- [缓存与离线](docs/cache-and-offline.md) · [冲突与回收站](docs/conflict-resolution.md) · [OAuth](docs/google-oauth.md) · [Drive Pool 功能入口](docs/arke-integration.md)
- [IPC v2](docs/ipc-api.md) · [命令行](docs/cli.md) · [项目快照](docs/snapshot.md)
- [测试与基准](docs/testing.md) · [恢复](docs/recovery.md) · [部署与自动合并](docs/deployment.md)

[源码及合并流程](https://github.com/Doubi250/Arke) · 基于 [Koimsurai/Arke](https://github.com/Koimsurai/Arke) · AGPL-3.0

WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos · https://github.com/winfsp/winfsp
