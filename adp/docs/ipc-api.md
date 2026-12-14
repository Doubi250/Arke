# 本机协议 v2

优先用 `adp --json` 或仓库的 `arke-adp-client`。需要直接集成时，客户端从 显式 `ADP_HOME`、已注册服务的 `%ProgramData%\ArkeDrivePool` 或 `%LOCALAPPDATA%\ArkeDrivePool` 中的 `runtime.json` 重新发现当前会话。字段有 `v`、`pipe`、`pid`、`mounted`、`demo`、`service`、`pool`、`revision` 和 `volume`。只连接当前用户的 `\\.\pipe\arke-adp-<UUID>`。服务拒绝远程客户端。版本不匹配须升级相应程序。

## 请求与响应

一个连接一次请求。以 4 字节小端无符号整数表示后续 UTF-8 JSON 的字节数。单帧上限 16 MiB。请求带 `v=2` 和字符串 `id`。返回相同版本和 ID，含 `result` 或 `error`。以下是帧体示例。

```json
{"v":2,"id":"search-1","method":"search.query","params":{"query":"account:A ext:pdf","limit":20}}
```

```json
{"v":2,"id":"search-1","result":[]}
```

断开连接可取消可中断的搜索或长轮询。写请求遇到连接中断先查当前状态再决定是否重试。请求 ID 用来关联响应，服务不承诺它是写入幂等键。账号和令牌交接由 CLI 与加密通道处理。服务下本机文件交换由 CLI 在调用用户身份下完成，调用端优先使用 `adp --json call`。`accept.*` 仅在独立验收配置启用。

## 方法表

`path` 指池内路径，选择单个节点也可用 `id`。与本机交换文件的 `source` 和 `to` 须为绝对路径。`directory.bind` 和 `file.migrate` 使用 `alias`，CLI 的 `--account` 会转换成该字段。

| 方法 | 参数或结果 |
|---|---|
| `pool.status`、`pool.usage`、`doctor` | 盘符、容量及健康信息 |
| `pool.online`、`pool.refresh`、`pool.rebuild`、`pool.stop` | `online` 布尔值，刷新或重建可选 `alias`，最后一项仅停止便携进程，需关闭文件 |
| `account.list`、`account.pause`、`account.resume`、`account.readonly`、`account.drain` | 列表或 `alias`。`account.check` 和 `account.add` 由登录 CLI 编排 |
| `mount.start`、`mount.stop`、`mount.remount` | 撤卷保持后台运行，重挂检查句柄 |
| `settings.get`、`settings.preview`、`settings.apply` | 使用 `pool`、`revision` 和 `patch`，预览返回 `remount` 和打开数 |
| `account.rename`、`account.setPrimary`、`account.reserve` | `alias` 为内部键，别名用 `display_alias`，预留用 `unit=auto/gib/percent` 与 `value` |
| `account.removePlan`、`account.remove` | `alias`、预览 `id`、`mode=detach/copy`，需要接任时传 `successor` |
| `directory.entries` | `path`、可选 `after`，按 `next` 翻页，每页最多 4096 项，供文件标签与状态使用 |
| `cache.stats`、`cache.clean`、`cache.relocate` | 统计、清理或指定本机目标父目录 `path` 和配置 `revision` |
| `metrics.snapshot` | 进程内分项累计计数、字节与耗时，使用前后差值 |
| `directory.list`、`directory.states`、`directory.bind` | `path`，绑定另带 `alias` |
| `file.status` | 单个对象或 `paths` 数组，最多 5000 项 |
| `file.pin`、`file.release`、`file.sync` | 单个对象，固定带 `enabled` |
| `file.head`、`file.thumbnail` | 有界的字节数组或本机缩略图路径 |
| `file.import`、`file.copy`、`file.download` | 本机 `source` 到池 `path`，池 `path` 到池 `to`，或池 `path` 到本机 `to` |
| `file.migrate` | `path`、`alias`、可选 `trash_source` |
| `file.export`、`file.revisions`、`file.revision` | 导出带 `format` 和 `to`，版本下载带 `revision` 和 `to` |
| `search.query` | `query`、可选 `root`、`hidden` 和 `limit`，限制 1–5000 |
| `transfer.list`、`transfer.retry`、`conflict.resolve` | 列表或选中的任务，批量重试用 `failed=true` |
| `trash.list`、`trash.restore` | 列表或逻辑 `id` |
| `snapshot.create`、`snapshot.list`、`snapshot.restore`、`snapshot.export` | `source` 和可选 `include`，或 `id` 和 `to` |
| `snapshot.diff`、`snapshot.compare` | 两个快照 ID 用 `left/right`，两个本机快照 ZIP 用 `source/to` |
| `index.backup`、`pool.export`、`pool.reconcile` | 私有备份、`to`、`from` 和可选 `apply` |
| `events.wait` | 事件流的长轮询 |

列表接口有条数或帧长限制。大型目录的完整枚举优先通过 Win32 目录 API 完成。

## 传输管理扩展

仍用 v2。先读 `pool.status.capabilities.transfer_center`，值为 1 时使用下列能力。默认策略为运行、不限速。授权管理仍经所有者管道完成。

| 方法 | 请求和结果 |
|---|---|
| `transfer.summary` | 返回池、策略、联网状态、待传、离线下载、补齐、异常和未读数。按 `foreground`、`manual`、`background` 分别返回文件数、累计文件内容字节和 B/s |
| `transfer.control` | 传 `pool`、传输策略的 `revision` 和目标 `paused` 布尔值。相同目标可重放。不同目标遇到旧版本需重新读取策略 |
| `settings.preview`、`settings.apply` | 使用 `pool`、传输策略的 `revision` 和 `transfer` 对象。可只传 `up_bps` 或 `down_bps`，只接受非负整数。与常规挂载配置 `patch` 分开发送。返回 `policy` 和 `remount=false` |
| `transfer.page` | `view=grouped/flat`，可同时传 `query`、`status`、`account`、`kind`、`direction`、`batch`。按筛选后的稳定键分页。分组行含 `total`、`matched`、`completed`、`failed` 和 `conflicts` |
| `activity.page` | 按文件标识汇总前台活动，含本机缓存命中。以 `offset` 或游标读取更多 |
| `transfer.issues`、`transfer.seen` | 翻页获取事件，用户查看详情后提交 `pool` 和 `issues` 标识数组。相同故障持续重试不产生新的未读提示 |
| `pin.enqueue` | `pool`、唯一 `operation`、非空 `paths`，目录递归去重。返回批次和接受、跳过数量 |
| `transfer.begin`、`transfer.attach`、`transfer.finish` | 复制前传 `pool`、`operation`、`root` 和进程 `pid`。分片确认用新 `operation`、原 `batch`、目的 `paths`。只接收匹配本次创建或打开记录的目标。结束后关闭登记 |
| `transfer.retryItems` | `pool`、新 `operation`，指定 `batch` 或逐个传 `items` 中的 `id`、`kind`、`generation`、`batch`。不会重试其他版本、冲突或成功项 |
| `transfer.result` | 用 `pool` 和 `operation` 读取近期入队或重试回执。仅保留最近 256 条，未知时返回空值，请核对当前队列 |

分页默认 100 项，最高 200 项，另受帧长限制。将 `next` 原样作为下页 `cursor`。列表成员或查询变化会设置 `reset`。传入首个可见项的 `key` 作为 `anchor`，可尽量回到原位置。字节进度变化不影响游标。旧版 `transfer.list` 保持原约定。

## 事件同步

首次调用 `events.wait` 传 `{"timeout_ms":0}`，记录返回的 `epoch` 和 `cursor`，加载当前状态。以后把 `cursor` 作为 `since` 与 `epoch` 一起传回。默认等待 15000 毫秒，最多 30000 毫秒。每个事件含 `seq`、`kind`、`data`。内存最多保留 1024 个事件，每批最多 128 项。进程重启或序号丢失时 `reset=true`，重新拉取当前状态。事件用于触发刷新，不能代替持久写入日志。

## 新增可选能力

`pool.status.capabilities.transfer_events=1` 时，先读取游标再加载页面。用 `events.wait` 返回的游标继续追赶，满 128 条时立即取下一页。发生重置或重连时重新发现能力并取快照。隐藏传输面板后停止该订阅。旧服务沿用定时刷新。任务标识与内容代次共同确定进度归属，不能用旧代事件完成新代任务。

`bindings_v1=1` 表示可用应用绑定。直接映射另检查 `directory_mapping_v1`，加密版本另检查 `version_sync_v1`。受限验收模式禁用绑定。未启用新能力时旧 IPC v2 方法继续可用。以下方法以池所有者会话下的 `adp --json call <method> -` 为入口，从标准输入读取 JSON。恢复口令不得放入参数、日志或命令历史。

| 操作 | 契约 |
|---|---|
| `binding.list`、`binding.status`、`binding.location` | 当前用户的绑定列表、单项状态、Hana-CN 官方定位结果。模拟池不访问真实定位器 |
| `binding.preview`、`binding.apply` | 传入 `local`、`cloud`、`mode`（sync、mapping、hana）。应用预览令牌前复查本地根及云端状态，hana 另需 `kit` 与 `passphrase` |
| `binding.control`、`binding.rebind` | 按绑定 ID 和版本控制。删除、冲突及变更成员须对应该次预览。解绑保留内容 |
| `binding.versions`、`binding.restorePreview`、`binding.restore` | 查询已知版本。用 `id`、`version`、`target` 预览，将预览返回值交给还原操作。目标须为未使用的新目录 |
| `binding.recover`、`binding.backup` | 用 `cloud`、`kit`、`passphrase` 导入独立恢复包，或创建不含私钥的用户侧备份 |

本地路径、口令、用户日志和解密操作只在用户进程处理。卷服务按所有者身份验证绑定根及代次，文件传送复用受控交付。另见[应用目录同步](application-sync.md)。
