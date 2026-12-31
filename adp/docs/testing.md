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
| Drive Pool 的 GPUI、工作区和平台测试 | 普通文件管理、全局搜索、云盘管理面板、侧栏和本地卷行为 |

本地 Office 验证需安装并激活 Word 与 Excel。使用独立卷和临时数据，脚本会结束专属测试后台实例以模拟崩溃，不关闭现有用户服务。`-Bin` 指向本次解压的三份程序所在的同一目录。

```powershell
pwsh -NoProfile -File adp/tests/mount.ps1 -Bin 'D:\解压后的目录' -Drive V -Office
Push-Location adp
cargo test --locked --release --lib million_names -- --ignored --test-threads=1 --nocapture
Pop-Location
```

## 服务和账号融合

在一次性 Windows 设备使用同一候选 ZIP。系统服务演练需本人管理员权限、空闲 V 盘及 WinFsp。`.github/adp/service.ps1` 先核对 ZIP 和提交，使用固定摘要的 v1 发行包演练迁移。不要使用生产配置执行模拟断电和权限撤销。

| 脚本 | 核对内容 |
|---|---|
| `adp/tests/service-data.ps1` | 使用当前用户路径导入、导出、工程快照、刷盘、缓存固定和迁移 |
| `adp/tests/access.ps1` | 限制令牌的未授权、只读、读写、撤销。检查盘符、UNC、管理管道、数据库、凭据及缓存 |
| `adp/tests/service-upgrade.ps1` | 旧版锁、固定数据、待传文件、新服务更新及旧版本恢复 |
| `adp/tests/acceptance.ps1` | 专用验收配置。原盘同名文件、来源 ID、双账号目录移动、单账号 API 改名和恢复、回收、摘要、冷读和上传 |
| `adp/tests/boot.ps1` | 首次交互登录后核对启动、首次登录事件、服务 PID、卷身份和会话 0 样本。使用 `-Lab -BootProbe` 在专用测试服务上预先启用，须实际重启。`boot.ps1 -Live` 仅验证真实服务的挂载时间及卷身份 |

## 旧授权下的可选开发对照

`validation::desktop::desktop_transfer_control` 默认跳过，仅供本机账户所有者有意运行。它需要正在使用的便携版旧授权、空闲 W 盘和独立缓存空间。它不另建托管根，不枚举个人目录，不替代发行验收。它会在指定账号创建随机二进制样本并消耗网络流量与回收站空间。

`ADP_TEST_LIVE=desktop-control` 显式启用，`ADP_TEST_MEMBER` 指定原键，`ADP_TEST_MIB` 为 8 到 1024，`ADP_TEST_COLD_REPEATS` 最多追加六组重挂后的冷读对照。仅使用上述环境变量的进程运行 `cargo test --locked --release --lib desktop_transfer_control -- --ignored --nocapture --test-threads=1`。完成后核对三项回收回执。若中断时只有目录和直连文件的完整回执，可在同账号、同样本长度下用 `ADP_TEST_RESUME` 指定本机回执名中的 UUID 继续。恢复轮不用于上传比值。其他中断保留回执，核对云端 ID 后再处理。

## 同包实号验收

功能阶段在同名样本上临时暂停后台、热改两方向限速，核对按需下载与缓存命中计数、整目录手动固定、关闭文件后的待传和恢复后云端回执。结束时还原原策略。请预留服务维护时间。

先按[部署说明](deployment.md)用 `-Validation` 安装，确认旧配置已停写，验收盘符没有占用。只有两个独立、完整授权并就绪的账号均可用时方可执行。先核对身份、容量、索引与待处理队列。下面的命令只针对本机专用目录，样本最终会占用云端回收站空间。请按网络与存储预算确定大小。不要提交 `receipts.json` 或实际路径。

```powershell
$bin='D:\已核对的解压目录'
$env:ADP_HOME=Join-Path $env:ProgramData 'ArkeDrivePool'
$opt=@{Bin=$bin;Drive='W';Scratch='D:\已存在的本机测试目录'}
& ./adp/tests/acceptance.ps1 @opt -Phase functional
& ./adp/tests/acceptance.ps1 @opt -Phase benchmark -MiB 32 -Trials 1
& ./adp/tests/acceptance.ps1 @opt -Phase benchmark -Offset 1 -MiB 256 -Trials 5 -Report .\private-rounds.json
& ./adp/tests/acceptance.ps1 @opt -Phase cleanup
Remove-Item Env:ADP_HOME
```

`Scratch` 与缓存应位于同一物理卷。功能脚本通过独立 API 调用模拟网页改名，仍需用网页交叉核对实际云端视图。出现中断时先查待传与回执。使用未用过的 `Offset` 继续新的配对，保留已完成轮次。清理核对注册 ID，发现未登记条目时停止。请勿直接递归删除测试根或清空云端回收站。

Google 直接写入成功后，变更列表可能稍后才包含新对象。验收脚本最多等待 120 秒，在后台轮询已占用账号时读回路径再决定是否刷新。创建阶段仅在十个对象均已有云端回执后复查合并根。改名、移动、上传不会因等待索引而重复发起。若功能验收已成功写回原件，不能再把它作为从未编辑的样本重新初始化。

顺序复制显式指定 `[IO.FileOptions]::SequentialScan`。PowerShell 把第六个构造参数写成字符串时可能选中布尔型的 `useAsync` 重载。报告中的 `download.streams` 和 `download.ranges` 分别统计持续下载与分段请求。对照时记录实际走过的路径，将未指定顺序提示的结果分开报告。等待测试文件进入索引所用的时间单独打印，读取计时从打开文件开始，包括首次下载和目标文件刷盘。

## 性能口径

- `adp/tests/benchmark-center.ps1 -Bin $bin -OutputFolder <新目录>` 在隔离盘生成 882 项和 1 万项待传。使用同包桌面和服务、真实 GPUI 窗口、每项预热后 30 次。从操作开始计至数据就绪后的帧边界。外部写入延迟包含本机保存时间。P95 门槛分别为概览 300 ms、设置 100 ms、筛选 200 ms、进度反馈 1000 ms。结果附二进制哈希和每次的原始记录。
- `cargo test --manifest-path adp/Cargo.toml --release --locked --lib loopback_ -- --ignored --nocapture --test-threads=1` 对比两账号及四账号的 64 KiB/s 和 5 MB/s 双向流量。计时 60 秒，目标为设置值的 90%–105%，客户端与对端计量偏差 ≤ 5%。前台与手动两类另测 30 组限速并暂停和不限速的配对，吞吐中位数目标 ≥ 90%。
- `cargo test --manifest-path adp/Cargo.toml --release --locked --lib queue_10000_benchmark -- --ignored --nocapture` 单测服务端查询耗时。开发阶段可另用 `cargo build -p arke-app --features drive-preview --bin arke` 和 `adp/tests/preview-center.ps1 -OutputFolder <新目录> -Theme dark -Scale 200` 检查主题和缩放。

- `adp/tests/benchmark-io.ps1 -Bin $bin -Drive W -MiB 1024 -Trials 7` 使用单独的本机模拟后端，比较同一物理卷的热读 T1 和含刷盘本地写入 T2。`-HotOnly` 单测热读，`-Online` 观察后台并发影响。
- `adp/tests/benchmark-desktop.ps1 -Bin $bin -OutputFolder <新目录> -Thumbnails` 在桌面测文件列表与网格。记录打开目录的时间、30 次刷新 P50 和 P95、滚动长帧及与物理盘的差值。万项目录额外延迟目标 100 ms。百万项索引另测。
- `-Thumbnails` 用仓库内的 PNG 资源在本地目录及离线模拟盘上各写入 640 份，随后滚动网格。`first_thumbnail_ms` 从程序计时起点算到可见单元格首次取得已解码图片。预取、普通文件图标和目录图标不计入。没有可见缩略图或出现下载时测试失败。这项衡量本地可读图片，云端预览的网络耗时另行记录。
- 复测图片首次打开时，每轮用新的模拟池、目录和 640 个本地样本。单独记录首次滚动和重新打开，不用第二次命中的缩略图缓存代替首次结果。对比 `metrics.snapshot` 的 `read.calls`、`read.ns` 和 `download.calls`，并核实「最近使用」在查询和正常关闭时可见，批量写入失败后整批可重试。
- T3 以同账号直接 API 下载和冷盘读取比较，双方计至落盘。T4 对比完整上传至确认长度及 SHA-256 的耗时。通过首次读之前的缓存计数、请求量、实际字节、源与目标哈希排除错误样本。保留正常暂存和排队时间。至少 5 轮交替次序，取配对吞吐比值中位数，目标逐项 95%。本地模拟后端的 T3、T4 仅校对计时和完整性。
- 结果需绑定运行 ID、合并提交与 ZIP 摘要。预发布说明单列未达项目和真实外部环境差异。服务重启不能替代冷启动。

## 复算四项传输结果

`benchmark-workloads.ps1` 另测 4 KiB 随机读写、跨块局部改写、批量文件创建和改名、同步期间列目录与整文件回读。先确认缓存卷、磁盘空间及可用测试盘符。为保留退回能力，局部修改冷文件时会读取原始内容，上传仍按整文件计。请分别记录首写和后续写入的延迟。

```powershell
& ./adp/tests/benchmark-workloads.ps1 -Bin $bin -Drive X > .\workloads.json
& ./adp/tests/benchmark-io.ps1 -Bin $bin -Drive X -MiB 1024 -Trials 9 -HotOnly > .\hot.json
& ./adp/tests/benchmark-io.ps1 -Bin $bin -Drive X -MiB 1024 -Trials 7 > .\write.json
& ./adp/tests/benchmark-io.ps1 -Bin $bin -Drive X -MiB 1024 -Trials 7 -Online > .\online.json
python ./adp/tests/report-performance.py --package $zip --hot hot.json --write write.json --cloud private-rounds.json > performance.json
```

`$zip` 指向与 `SHA256SUMS`、`commit.txt` 同目录的原始 ZIP。汇总程序只接受对应客户端和后台程序的原始记录。T1、T2 不含预热轮。T3、T4 要求至少五组同档位实号数据，按轮次交替顺序。未达标时输出原始比值与中位数并返回非零。若数据跨越门槛，应保留原始轮次并增加配对样本。公开时仅提交脱敏摘要，单独保留 ZIP、原始测量与验收时的哈希。

追加同规格样本时，可按采集顺序重复传入 `--write` 或 `--cloud`，每次携带一个完整原始 JSON 文件。写入测量沿用同一缓存卷及参数，在每次独立运行中移除一次预热，再汇总所有有效配对。报告中的 `T2.batches` 保留各组结果。云端轮号必须连续。每份记录单独计算摘要，重复文件、不同二进制和混合规格会被拒绝。

```powershell
python ./adp/tests/report-performance.py --package $zip --hot hot.json --write write.json --write write-more.json --cloud rounds.json --cloud rounds-more.json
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

## 应用目录、空间和新旧组合

以下测试仅用独立模拟池。以 `$Bin` 和 `$Old` 表示已核验的新包和升级前的格式 2 包目录，`$Out` 为本轮新报告目录，`$Cache` 和 `$Remote` 为可写本地 NTFS 目录。使用空闲 W 盘，依次运行。旧、新表示桌面在前、后台在后。空间测试会实际生成大文件，模拟远端的存放空间须另计。

```powershell
./adp/tests/compatibility.ps1 -Bin $Bin -LegacyBin $Old -OutputFolder "$Out/matrix"
./adp/tests/application-sync.ps1 -Bin $Bin -LegacyBin $Old -OutputFolder "$Out/apps"
./adp/tests/upgrade-index.ps1 -Bin $Bin -LegacyBin $Old -OutputFolder "$Out/upgrade"
foreach ($size in 1,10,30) {
    ./adp/tests/benchmark-space.ps1 -Bin $Bin -CacheBase $Cache -RemoteBase $Remote -GiB $size -OutputFolder "$Out/space-$size"
}
$env:ADP_TEST_DRIVE='W'
cargo test --manifest-path adp/Cargo.toml --locked --release --lib -- --ignored --test-threads=1 --nocapture mapping_pin_remount hana_scale_benchmark mixed_directory_and_queue_benchmark slow_in_flight_64mib_chunk
```

检查退出码、测试执行数和每组结果。窗口测量使用可交互会话，`benchmark-center.ps1 -TransferIO` 额外记录进度到界面帧的时间。每项预热后取 30 次，万项筛选 P95 ≤50 ms，进度 P95 ≤150 ms。目录刷新两侧 P95 差值 ≤20 ms。常规关闭后不再编辑时，1、10、30 GiB 文件对应的本地分配空间峰值分别不超过原文件的 1.10 倍，重读与重启后不得新增云端下载。进程中止恢复与虚拟机断电、模拟账号与实号、同一身份新日志与独立 Windows 身份恢复分别记录。不要用真实应用目录或生产盘运行故障注入。

## 格式 3 之间的复核

[云盘文件与空间检查](drive-inspection.md)沿用现有协议，以下示例用当前版本和上一版格式 3 包，按顺序独占空闲的 W 盘。

```powershell
$legacy=@{bindings_v1=1;revision_save_v1=0;quota_detail_v1=0;duplicate_report_v1=0;local_holders_v1=0;directory_usage_v1=0;content_search_v1=0;shortcut_resolve_v1=0;shortcut_create_v1=0}
$current=$legacy.Clone()
foreach($k in $legacy.Keys){$current[$k]=1}
$matrix=@{old=$legacy;new=$current}|ConvertTo-Json -Compress
./adp/tests/compatibility.ps1 -Bin $Bin -LegacyBin $Old -CapabilityMatrix $matrix -OutputFolder "$Out/combos"
./adp/tests/rollback-current.ps1 -Bin $Bin -LegacyBin $Old -OutputFolder "$Out/back"
./adp/tests/benchmark-desktop.ps1 -Bin $Bin -OutputFolder "$Out/list" -RefreshBudget
./adp/tests/benchmark-center.ps1 -Bin $Bin -OutputFolder "$Out/panel" -TransferIO -ConcurrentScan
./adp/tests/holders.ps1 -Bin $Bin -Probe $AppTest
```

- `$AppTest` 是该提交下 `cargo test -p arke-app --lib --locked --no-run` 生成的测试程序。占用测试在 NTFS 与隔离卷用已知外部进程打开文件、文件夹和工作目录，释放后复查。格式 3 往返会验证旧固定缓存和暂停队列，保留新写入并用旧程序重开同一数据库。请勿传入实际用户状态目录。
- `-RefreshBudget` 在空载及并发查重两种状态下各交替测四轮，保存两侧各 120 个原始刷新时间。查重负载另记完成次数和运行时长，任何一次工作任务异常都会使测试失败。`-TransferIO` 会验证窗口的筛选和上传、下载反馈门槛。
- 受限实号会话可先执行 `-Phase inspection`，再在 Google 网页核对本人创建的两个链接和原件。等待云端检索可见后以 `-Phase content` 复查。依次执行一次 `functional`、所需 `benchmark` 和一次 `cleanup`。也可在一次性模拟服务使用 `all`。实际 ID 和本机路径只留在受保护的本地验收目录，公开报告仅包含汇总值和散列。
- `metrics.snapshot.media` 是 Google 数据面进程级累计计数，计时按相邻采样作差。配对测试期间保持其他媒体任务空闲。逐次记录首段到达、连接等待、网络读等待、调用方间隔、重连与重传、缓存写入及完成耗时。失败轮和单侧样本另列。吞吐按同尺寸、同账号配对报告中位比，并用总字节除以总时长计算累计比。
- 长时间和资源测试单独运行，常规 CI 会跳过标为 ignored 的测试。查阅 `cargo test --manifest-path adp/Cargo.toml --lib -- --list --ignored`，只运行目标测试。切勿在实际用户电脑批量执行所有忽略项。

```powershell
cargo test --release --locked --manifest-path adp/Cargo.toml --lib -- --ignored --test-threads=1 --nocapture real_stalled_download healthy_long_read read_benchmark hot_revisit_trace
```
