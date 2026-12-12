# 本机协议 v1

优先用 `adp --json` 或仓库的 `arke-adp-client`。需要直接集成时，客户端从 `ADP_HOME` 或 `%LOCALAPPDATA%\ArkeDrivePool` 中的 `runtime.json` 重新发现当前会话。字段有 `v`、`pipe`、`pid`、`mounted`、`demo` 和 `volume`。只连接当前用户的 `\\.\pipe\arke-adp-<UUID>`。服务拒绝远程客户端。版本不匹配须升级相应程序。

## 请求与响应

一个连接一次请求。以 4 字节小端无符号整数表示后续 UTF-8 JSON 的字节数。单帧上限 16 MiB。请求带 `v=1` 和字符串 `id`。返回相同版本和 ID，含 `result` 或 `error`。以下是帧体示例。

```json
{"v":1,"id":"search-1","method":"search.query","params":{"query":"account:A ext:pdf","limit":20}}
```

```json
{"v":1,"id":"search-1","result":[]}
```

断开连接可取消可中断的搜索或长轮询。写请求遇到连接中断先查当前状态再决定是否重试。请求 ID 用来关联响应，服务不承诺它是写入幂等键。不要把 OAuth 令牌通过此接口传入。

## 方法表

`path` 指池内路径，选择单个节点也可用 `id`。与本机交换文件的 `source` 和 `to` 须为绝对路径。`directory.bind` 和 `file.migrate` 使用 `alias`，CLI 的 `--account` 会转换成该字段。

| 方法 | 参数或结果 |
|---|---|
| `pool.status`、`pool.usage`、`doctor` | 盘符、容量及健康信息 |
| `pool.online`、`pool.refresh`、`pool.rebuild`、`pool.stop` | `online` 布尔值，刷新或重建可选 `alias`，停止需关闭文件 |
| `account.list`、`account.pause`、`account.resume`、`account.readonly`、`account.drain` | 列表或 `alias`。`account.check` 和 `account.add` 由登录 CLI 编排 |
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

## 事件同步

首次调用 `events.wait` 传 `{"timeout_ms":0}`，记录返回的 `epoch` 和 `cursor`，加载当前状态。以后把 `cursor` 作为 `since` 与 `epoch` 一起传回。默认等待 15000 毫秒，最多 30000 毫秒。每个事件含 `seq`、`kind`、`data`。内存最多保留 1024 个事件，每批最多 128 项。进程重启或序号丢失时 `reset=true`，重新拉取当前状态。事件用于触发刷新，不能代替持久写入日志。
