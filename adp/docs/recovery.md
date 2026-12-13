# 故障恢复手册

## 先保住未传数据

遇到写入失败、数据库异常或丢失授权，先停止继续修改。检查 `adp doctor`、`adp status`、`adp transfer list`，保存输出到私有位置。若服务可用，先把关键文件下载到另一块本机磁盘。关闭应用和所有打开句柄，执行 `adp unmount`，服务模式再由管理员执行 `Stop-Service ArkeDrivePool`，新版便携模式执行 `adp call pool.stop`，等待对应后台退出，再备份整个配置目录和实际缓存目录。不能把正在运行的 SQLite 主文件单独当备份。

| 内容 | 作用 |
|---|---|
| 活动目录的 `config.toml` | 池 UUID、盘符、缓存路径和阈值 |
| `metadata\pool.db` 及同目录 WAL 等文件 | 逻辑树、队列、版本、预订、任务、快照、回收站历史 |
| `metadata\pre-rebuild.db` | 最近一次在线索引备份，经 SQLite quick_check 校验 |
| `members.dpapi` 及凭据文件 | 当前服务或便携用户的成员、根映射、迁移保留源和认证材料 |
| 配置指向的整个缓存目录 | 本机工作内容、暂存、导入材料、冲突恢复和已缓存块 |
| `daemon.log` | 后台诊断。对外提供前去除路径、别名、ID、邮箱等信息 |

服务使用 `%ProgramData%\ArkeDrivePool`。便携用户目录为 `%LOCALAPPDATA%\ArkeDrivePool`。从旧版迁移后，用户目录中的 `config.pre-service.toml` 和原缓存是停写时的副本。服务启动失败时先恢复同一块缓存盘并检查 `service-error.log`。不要把空目录作为丢失的原缓存使用。

## 平时留存两种副本

```powershell
Set-Location "$env:LOCALAPPDATA\Programs\ArkeDrivePool"
.\adp.exe backup-index
.\adp.exe pool export --to 'D:\备份\pool-2026-12-13.json'
.\adp.exe doctor
```

`backup-index` 会更新同名的私有备份，之后把它另存到可靠位置。可移植的 `pool export` 导出池、成员指纹、根 ID、目录绑定、偏好和已同步快照摘要。清单包含个人路径，不含登录材料、文件正文、待传日志或完整迁移历史。选用尚不存在的目标文件。二者均无法代替云端数据的独立备份。

## 选择恢复路径

1. **服务异常退出**。服务模式先执行 `Start-Service ArkeDrivePool`，再按需 `adp mount`。便携模式使用原配置执行 `adp mount`。后台检查写入区并恢复可继续的任务。确认 `doctor.integrity` 为 `ok`、`missing_writes` 为空，核对队列及重要文件。缺失的工作文件会进入冲突处理，切勿带着缺口清空缓存。
2. **索引可打开且怀疑结果过期**。先 `adp sync`，仍有缺项再 `adp rebuild-index`。在线重建先备份现有索引，再对活动成员做全量列举和增量追赶。暂停和授权失效的成员需分别处理。等待初次索引结束，避免和同账号同步并发。
3. **数据库已丢失或无法打开**。停机，完整保全现状。优先在副本上恢复同一时点的有效索引和缓存。不要把旧 WAL 混进另一份数据库。无待传内容、同机凭据和 `members.dpapi` 完好且已保全损坏库时，可在原配置、空索引下启动并执行 `rebuild-index`。检测到孤立写入区时程序会拒绝从空库重建，请先找回匹配的数据库。
4. **重装系统或新电脑**。确保旧设备已停写。使用同一 OAuth 项目及客户端，在新配置用 `adp init --pool <原UUID> --drive G`，再导入客户端、添加相同账号和别名，等待索引完成。DPAPI 凭据不能直接跨用户使用。新机不能从云端找回仅存在旧机的本地写入、迁移保留源标记或完整回收站历史。遇到同名来源先比对两侧 ID 和摘要，勿盲删。
5. **核对清单**。先 `adp pool reconcile --from 'D:\备份\pool-2026-12-13.json'`。对照实际文件数、目录、跳过项和快照数，检查账号身份与根。确认后加 `--apply` 恢复匹配的本地目录偏好和通过摘要核对的快照记录。该动作不会删除或改写云端对象。

完成后对代表性文件释放缓存并重读校验。保留恢复前的副本直到本地内容、云端结果和待传队列均已核对。
