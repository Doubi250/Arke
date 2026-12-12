# 验证矩阵与复现

本项目把引擎模拟、Google HTTP 契约、真实 Windows 挂载、上游回归和个人账号验证分开记录。自动任务无需个人 OAuth 信息。真实 Google 网页和 Drive API 验收必须单独完成。

## 开发环境

Windows x64、MSVC、仓库固定 Rust 工具链、Git、PowerShell 7.4+、WinFsp 2.2 开发组件、libclang、cargo-nextest。`LIBCLANG_PATH` 指向包含 libclang.dll 的目录。参照 `.github/workflows/adp.yml` 的依赖版本和校验值。以下命令从仓库根目录运行。请先确认测试使用的 W 盘空闲。

```powershell
pwsh -NoProfile -File .github/adp/verify.ps1 -Job tests
pwsh -NoProfile -File .github/adp/verify.ps1 -Job package
```

打包目录 `dist/adp` 需要为空，已有包先另存。打包对解压后的二进制做集成验收。普通测试包括两个 workspace 的格式与 Clippy、ADP 测试、单独启用的 WinFsp 卷测试和上游 nextest。涉及真实回收站的上游测试只在专用一次性 CI 虚机运行。完整流程见 [部署](deployment.md)。

## 集成测试

| 入口 | 用例 |
|---|---|
| `adp/src/lab_tests.rs` | 2–4 成员、目录偏好、容量溢出、账号隔离、同名及共享、远端权限变动、断线、回收站、冲突、低空间、分页变化、丢失成功响应、迁移和重建 |
| `adp/src/google/contract.rs` | 回环 HTTP 验证 OAuth 授权、身份、DPAPI、范围读、分块进度和会话过期，区分权限、限流及服务错误 |
| `adp/tests/mount.ps1` | 启动单独服务，用真实 WinFsp 卷验证替换、分段读取、重新挂载、离线写入、异常结束服务后的恢复、Arke 发现和无账号首次启动 |
| `adp/tests/install.ps1` | 对带有 SHA256FILES 的解压包逐项验证安装、版本切换、旧包恢复和卸载。临时版本标记用于模拟升级前的安装 |
| `adp/scripts/Test-GoogleDrivePool.ps1` | 对两个已登录的独立成员验证新样本上传、查找、清除缓存后的重读和 SHA-256 |
| Arke 的 GPUI、工作区和平台测试 | 普通文件管理、全局搜索、云盘管理面板、侧栏和本地卷行为 |

本地 Office 验证需安装并激活 Word 与 Excel。使用独立卷和临时数据，脚本会结束专属测试后台实例以模拟崩溃，不关闭现有用户服务。`-Bin` 指向本次解压的三份程序所在的同一目录。

```powershell
pwsh -NoProfile -File adp/tests/mount.ps1 -Bin 'D:\解压后的目录' -Drive V -Office
Push-Location adp
cargo test --locked --release --lib million_names -- --ignored --test-threads=1 --nocapture
Pop-Location
```

## 首版参考实测

Windows 11 x64、本地 SSD，合成元数据 100 万文件。单独执行 release 模式下的 `million_names`，25 次样本。冷启动构造名称索引并查询约 1.09 秒。下表是开发期间的参考结果，未计网络耗时。WinFsp 首条枚举测量的是文件系统返回，未计 GUI 排版与绘制。

| 指标 | 结果 |
|---|---:|
| 热名称搜索 P50 / P95 | 27.93 / 43.87 ms |
| 25 个不同万项目录的 SQLite 枚举 P95 | 19.61 ms |
| 同组 WinFsp 返回首条 P95 | 45.48 ms |
| 池状态汇总 P95 | 0.47 ms |
| 进程工作集 / 峰值 | 129 / 140 MiB |

同机使用 Rclone v1.75.2 的两个本地目录做 Union 对照，`search_policy=ff` 时重名文件只展示一个，`create_policy=mfs` 的样本新文件只写一处。测试用独立配置，正式版无需 Rclone。

首次实际使用还应核实账号真实额度和权限边界。先用 [双账号脚本](google-oauth.md) 和可恢复样本，再在网页修改一个已同步样本并计时，核对对应账号的变化与本机冲突提示。CI 结果无法确认真实上传速度、活跃时云端变更传播时间或整机掉电行为。
