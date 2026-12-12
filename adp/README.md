# Arke Drive Pool · Windows x64

将本人管理的 2–4 个个人 Google Drive 账号挂在一个 Windows 盘符下，支持其他应用直接读写。预发布版，先用有备份的测试文件完成下方验收。

**从这里开始**　[Releases](https://github.com/Doubi250/Arke/releases) · [安装、升级与自动合并](docs/deployment.md) · [Actions](https://github.com/Doubi250/Arke/actions/workflows/adp.yml) · [Google 授权](docs/google-oauth.md) · [恢复手册](docs/recovery.md)

安装后从开始菜单打开 **Arke Drive Pool**。盘内右键“管理统一云盘”进入“账号”，先导入桌面客户端 JSON，再逐个添加账号。原有 Arke 和 Scoop 配置独立保留。

## 安装与授权

1. 在 Windows 11 x64 安装 [PowerShell 7.4+](https://github.com/PowerShell/PowerShell/releases) 和 [WinFsp 2.2](https://github.com/winfsp/winfsp/releases/tag/v2.2)。也可用 `winget install -e --id WinFsp.WinFsp`。运行个人用户会话，不要从管理员终端挂载。
2. 从 [fork 发布页](https://github.com/Doubi250/Arke/releases) 下载 Windows x64 ZIP 和 SHA256SUMS，执行 `Get-FileHash .\*.zip` 核对后解压。在解压目录运行 `pwsh -File .\Install.ps1`。默认 G 盘，首次安装可加 `-Drive X` 或 `-Cache D:\Cache\ArkeDrivePool`。如需登录 Windows 时挂载，可显式加 `-Login`。未授权时盘内只有空的只读入口。
3. 在同一个 [Google Cloud 项目](https://console.cloud.google.com/apis/library/drive.googleapis.com) 启用 Google Drive API，配置 Google Auth Platform 的应用名称、受众和权限。个人测试项目选择 External，添加本人控制的两个测试用户。创建 **桌面应用** 客户端，下载 JSON 到私有目录。请阅读并自行确认 Google 的相关条款。
4. 打开普通 PowerShell，执行以下命令。输入自己的 JSON 路径。每次在系统浏览器里选择不同的 Google 账号，A 为主账号。首轮索引可能耗时。可加 `--no-browser` 以手动打开本机一次性授权地址。

```powershell
Set-Location "$env:LOCALAPPDATA\Programs\ArkeDrivePool"
.\adp.exe client import 'D:\private\client_secret.json'
.\adp.exe mount
.\adp.exe account add --alias A --primary
.\adp.exe account add --alias B
.\adp.exe account list
.\adp.exe doctor
.\Open.ps1
```

OAuth 使用桌面回环、PKCE、openid、email、drive.readonly 和 drive.file。前者允许列出并读取已有 Drive 文件，写入限制在应用授权的托管区。Google 测试状态的刷新令牌通常在 7 天后过期，重新对同一账号执行原 `account add`。使用同一个 OAuth 客户端。授权材料以当前 Windows 用户的 DPAPI 加密存放。不要将原始 JSON、profile、日志或授权链接提交到 Git。

## 读写规则

- `G:\` 下的普通文件属于托管区，每个账号使用自己的 ArkeDrivePool 根目录。`G:\@Accounts\A` 等展示原盘内容，只读。新增文件按目录亲和性、主账号和剩余可用量选择单个账号。已有文件沿用原账号。账号预留 2% 空间，最少 256 MiB、最多 20 GiB，扣除待写预订。`pool usage` 的 largest 表示当前最大整文件可用空间。配额来自各账号 API，独立额度才可相加。
- 默认缓存位于 `D:\Cache\ArkeDrivePool` 下的独立子目录。没有 D 盘时在用户数据目录。为本地盘保留 40 GiB，按需缓存 80 GiB，缩略图 2 GiB，固定及未上传数据另计。不要手动清理未完成写入。配置和索引在 `%LOCALAPPDATA%\ArkeDrivePool`。程序和便携设置在 `%LOCALAPPDATA%\Programs\ArkeDrivePool`。
- 保存成功表示本地写入成功。用 `transfer list` 或 `status` 确认上传。远端版本冲突保留本地副本，检查后执行 `resolve`。迁移默认保留源，显式 `--trash-source` 才会在确认目标后把来源移入回收站。云盘聚合没有冗余。只允许一台电脑挂载写入同一池。
- 不在盘内运行数据库、虚拟机、编译或活跃 Git 工作区。项目用本机 Git 做快照，恢复到新目录。快照可能包含历史、未跟踪文件和机密，先检查内容。不要依赖 Git LFS 对象或子模块自动备份。

## 日常使用

从开始菜单打开 **Arke Drive Pool**。以下命令在程序目录运行。`--json` 输出结构化结果，`--help` 查看命令和参数。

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

## 实号验收与回退

在安装目录执行 `pwsh -NoProfile -File .\Test-GoogleDrivePool.ps1 -First A -Second B`。脚本在新建目录分别上传随机样本，清除缓存并重新下载核对 SHA-256。默认保留样本。可选 `-Cleanup` 仅在验证后把本轮样本移入回收站。CI 通过隔离后端检查该脚本，真实 Google 账号需要本人授权。

确认两个别名和各自容量。用有备份的小文件写入新目录，看到队列归零后打开网页核对。用目录绑定让另一个新文件落到 B，核对 `info` 的账号、ID 和文件哈希。验证离线固定、保存后重启、只读原盘拒写和回收站恢复。勿用唯一副本。CI 以模拟账号进行读写，不需要 Google 密钥。

更新前先关闭便携 Arke、确认队列清空并 `adp unmount`。保留 profile、缓存和原 ZIP。新版执行安装脚本，已有配置沿用。卸载用 `.\Uninstall.ps1`，保留上述数据及 WinFsp。撤销云端授权请在 Google 账号管理中操作。磁盘空间不足先释放已上传文件，授权失效先为原别名重新授权。诊断命令 `doctor`，日志在用户数据目录中的 daemon.log。

## 使用与开发文档

- [总体架构](docs/architecture.md) · [账号池](docs/account-pool.md) · [整文件分配](docs/allocation-policy.md) · [Windows 盘符](docs/filesystem.md)
- [缓存与离线](docs/cache-and-offline.md) · [冲突与回收站](docs/conflict-resolution.md) · [OAuth](docs/google-oauth.md) · [Arke 功能入口](docs/arke-integration.md)
- [IPC v1](docs/ipc-api.md) · [命令行](docs/cli.md) · [项目快照](docs/snapshot.md)
- [测试与基准](docs/testing.md) · [恢复](docs/recovery.md) · [部署与自动合并](docs/deployment.md)

[源码及合并流程](https://github.com/Doubi250/Arke) · 基于 [Koimsurai/Arke](https://github.com/Koimsurai/Arke) · AGPL-3.0

WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos · https://github.com/winfsp/winfsp
