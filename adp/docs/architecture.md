# 架构与边界

Drive Pool（ADP）服务于一位 Windows 用户、同一台写入电脑和最多四个独立的个人 Google 账号。目标是用一个 Windows 盘符保存整文件。一份文件由一个账号负责，目录可以跨账号。聚合容量不提供冗余。保留另一份独立备份。

```text
Drive Pool / Explorer / Office ── Win32 ── WinFsp ───┐
Drive Pool 面板及搜索 ── arke-adp-client ── 本机管道 ─┼── adpd.exe ── SQLite + 文件缓存
adp.exe CLI ──────────────────────── 本机管道 ─┘        └── Drive v3 / 测试后端
```

## 代码与发布边界

| 路径 | 职责 |
|---|---|
| `adp/src/bin/adpd.rs`、`volume.rs` | 每个配置一个后台进程，提供盘符、定时同步和队列 |
| `adp/src/bin/adp.rs`、`api.rs`、`ipc.rs`、`events.rs` | 命令行、参数、分发、状态和事件 |
| `model.rs`、`db.rs`、`index.rs`、`search.rs` | 逻辑树、落库、账号内同步、跨账号检索 |
| `engine.rs`、`cache.rs`、`transfer.rs`、`limits.rs` | 文件句柄、读写、缓存、并发、重试与回收站 |
| `auth.rs`、`security.rs`、`provider.rs`、`google.rs` | 桌面 OAuth、凭据保护、Drive 接口和本地模拟 |
| `recovery.rs`、`snapshot.rs` | 索引副本、拓扑清单、工程归档和恢复 |
| `crates/adp-client`、`crates/app/src/adp` | 共享管道客户端与 GPUI 窗口，普通文件操作仍走 Drive Pool |
| `.github/adp` | fork 的候选合并、验证、打包和晋级检查 |

仓库保留两个 Rust workspace。根目录跟随上游 Arke，`adp` 另有清单和锁文件，二者使用同一个本机协议。发布时一次构建并校验三份可执行文件。WinFsp 由系统单独安装。无需官方同步客户端或额外的代理服务器。

系统服务运行在 `NT SERVICE\ArkeDrivePool`，通过 WinFsp 提供全局盘符。`settings.rs` 处理设置版本、挂载与回滚，`service.rs` 接收 SCM 控制，`security.rs` 管理 ACL。交互进程负责 OAuth、用户路径和 Shell 图标，凭据使用 `vault.rs` 的一次性加密通道交接。`fusion.rs` 根据账号和文件 ID 融合目录，`mutation.rs` 按来源记录改名、移动、回收与恢复，`accounts.rs` 管理移除进度。

## 一次写入如何完成

1. 文件系统创建节点，目录路径按 Windows 比较规则约束。数据写入缓存的 `dirty` 区，队列状态与节点存在同一个 SQLite 库。默认刷盘落本机。云端同步模式的单文件显式刷盘还会等待当前版本的确认。
2. 最后一个打开句柄释放，等待文件稳定。上传线程领取节点和写入代次，确定最终空间费用并保留额度。新对象预分配 Drive ID，上传期间使用独立的本机暂存版本。
3. 对照账号、目录、Drive 版本、上传结果、长度和摘要。事务提交远端绑定并释放预订。若上传期间已有新写入，保留更新的代次待处理。
4. 每个账号有独立的增量游标。先取得起始游标再全量分页，随后追赶变更。单次分页失败不会据部分列表推断其余文件已被删除。授权或限流只影响对应成员。
5. 查询状态用 `adp info` 和 `adp transfer list`。未明确请求刷盘的应用完成保存时仍可能有待传写入，云端完成看 `state=clean` 和对应的 `remote`、`version`。

## 数据边界

SQLite 启用 WAL 和 FULL 同步。`nodes` 是用户看到的逻辑树，`objects` 以账号与远端 ID 记录来源，`bindings` 关联物理来源，`names` 保留稳定展示名称，`mutations` 持久化多来源的进度，`retained` 记录迁移保留源。`uploads`、`tickets`、`ops` 记录预订、导入或迁移说明及重试历史。`blocks` 记录按版本的缓存。搜索更新使用变更序号，容量面板使用增量计数。

常规文件名搜索和枚举读取元数据。内容预览、缩略图、离线固定、下载、远端全文搜索会访问网络。授权凭据使用 Windows DPAPI。缓存的文件和目录名、SQLite、日志和拓扑清单仍属于个人数据。常见故障见 [恢复指南](recovery.md)。
