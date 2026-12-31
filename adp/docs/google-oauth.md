# 配置 Google Drive 授权

需要本人管理的 Google Cloud 项目和同一项目下的桌面客户端。浏览器登录只说明浏览器有会话。ADP 通过系统浏览器向每个账号分别请求授权，应用不会读取浏览器密码、Cookie 或其他软件的令牌。

## 控制台

1. 选择自己的项目，打开 [Google Drive API](https://console.cloud.google.com/apis/library/drive.googleapis.com) 并启用。
2. 在 [Google Auth Platform](https://console.cloud.google.com/auth/overview) 完成应用品牌、支持和联系邮箱。个人账号使用 External。阅读并自行决定是否同意政策。测试状态下在 Audience 的 Test users 添加所有参与测试的账号。
3. 在 Data Access 核对 `openid`、`email` 和 `https://www.googleapis.com/auth/drive`。完整 [Drive 范围](https://developers.google.com/workspace/drive/api/guides/api-specific-auth) 用于访问已有文件并将 Windows 上的修改同步回原件。旧范围 `drive.readonly` 与 `drive.file` 保留兼容读取和受限写入。原账号需逐一确认新授权。完整范围属于受限权限，公开推广前核对 Google 的验证要求。
4. 在 Clients 创建 **Desktop app** 类型的 OAuth 客户端。下载 JSON 到仅本人可访问的本机位置，文件中应有 `installed`。保留一份安全备份，不将 JSON 放在 G 盘、仓库、共享日志或聊天中。

## 登录

请先阅读[应用说明](https://doubi250.github.io/Arke/)和[隐私政策](https://doubi250.github.io/Arke/privacy.html)。授权后，获准使用盘符的程序也能影响原件。关闭 Drive Pool 后 Windows 服务仍可同步。升级沿用原项目、客户端和池 ID，核对每个账号的 `full_scope`。

启动开始菜单的 **Drive Pool**，在“设置 → 云盘”管理账号，先导入桌面客户端 JSON，再依次添加 Google 账号。第一位是主账号。希望手动指定别名时可用普通 PowerShell。

```powershell
Set-Location "$env:LOCALAPPDATA\Programs\ArkeDrivePool"
.\adp.exe client import 'D:\private\client_secret.json'
.\adp.exe mount
.\adp.exe account add --alias A --primary
.\adp.exe account add --alias B
.\adp.exe account list
.\adp.exe doctor
```

若目标账号在另一个浏览器，给 `account add` 加 `--no-browser`，在同一台电脑的该浏览器中打开一次性地址。等待命令完成再添加下一个成员。每次核对账号、应用名和权限。同意后将查找或新建该账号的托管根并开始索引。初次加载的结果会逐渐增加。

## 令牌和故障

客户端使用 [桌面授权码流程](https://developers.google.com/identity/protocols/oauth2/native-app)，监听本机 `127.0.0.1` 的临时端口，使用 S256 PKCE、随机 state、离线访问和 OIDC UserInfo 的 `sub`。回调等待最多 10 分钟。升级时由本人进程通过一次性加密通道移交材料。刷新令牌、客户端资料和上传会话由服务身份用 DPAPI 保护。便携模式由当前用户保护。不要用同名配置替换已绑定的另一个身份。

- 拒绝访问时检查测试用户、所选项目、客户端类型及请求范围，勿在公共工单粘贴重定向 URL。
- External 测试项目使用这些 Drive 权限时，刷新令牌通常 7 天后失效，见 [Google 令牌失效规则](https://developers.google.com/identity/protocols/oauth2#expiration)。生产状态下仍可能因撤销等原因失效。请通过原账号键重新授权。公开分发或更改发布状态前另行核对 Google 对应用和数据使用的要求。
- 切换项目可能使应用私有属性或授权范围无法访问。复原原 OAuth 项目、原别名、池 UUID 与根 ID 后再重建。
- 要移除云端访问权限，先备份并检查未传操作，再在 [Google 账号连接](https://myaccount.google.com/connections) 中撤销授权。卸载程序和云端撤销授权是两个独立操作。

## 两个实号的验收

等账号均可用，且各有至少 12 MiB 可分配空间。从程序目录运行 `pwsh -NoProfile -File .\Test-GoogleDrivePool.ps1 -First A -Second B`。该脚本新建独立目录，在每个账号上传一个 8 MiB 加 257 字节的随机文件，分别验证归属、释放缓存、搜索、重新下载及 SHA-256。默认保留样本，便于去网页交叉检查。加 `-Cleanup` 才会在验证后把新建且标识匹配的样本移入回收站。真实账号验收不要加 `-AllowLab`。
