# 冲突、重试和回收站

## 先判断保存到哪一层

| 状态 | 含义与处理 |
|---|---|
| `dirty`、`uploading` | 本机写入或传输中。保留缓存，关闭写句柄后等待 |
| `mkdir`、`rename`、`import`、`migrate` | 已排队的目录、路径或内容操作。导入来源须保持原样 |
| `retry` | 临时失败，后台按退避重试。留意账号状态 |
| `blocked` | 检查权限、源文件和容量，处理原因后再试 |
| `conflict` | 云端变更或校验不一致。停止改写，分别检查两侧 |
| `delete`、`trashed`、`restore` | 正在删除、已移入回收站、正在恢复 |
| `clean` | 对该节点没有待传操作。普通托管文件还应有远端 ID 和版本 |

```powershell
.\adp.exe --json transfer list
.\adp.exe search 'conflict:'
.\adp.exe info 'G:\资料\报告.docx'
.\adp.exe download 'G:\资料\报告.docx' --to 'D:\备份\报告-本机.docx'
.\adp.exe resolve 'G:\资料\报告.docx'
.\adp.exe transfer list
```

保存到本机要选尚不存在的文件。`resolve` 遇到本地写入时先复制、刷盘，再将本地版本发布为带 `local-时间` 后缀的独立文件。原路径按云端最新对象和名称恢复，已删除的云端项不会被自动复活。查看返回的 `retained_local_copy`。比较两份内容并自行合并，检查新副本上传结果。只有元数据冲突、原导入源变动或无本地写入时可能没有本地副本。

版本检查在请求前后进行。Google Drive 不是本地事务文件系统，无法锁定手机、网页和其他客户端的并发编辑。高价值文件请在同一时段只用一个写入入口，并保留历史。

## 网络中断或授权失效

保留原配置和未传文件。断点上传记录远端 ID 和受保护的会话地址，重试先确认服务器进度或已完成的对象。账号状态为 `auth` 时用原别名再次登录。`limited` 等待退避，`full` 检查账号真实余额。修复原因后执行 `adp transfer retry --failed`，再核对队列。失败的跨账号迁移先看两个账号，避免把保留源当成可删除的重复项。

## 恢复误删

```powershell
.\adp.exe trash list
.\adp.exe trash restore <节点ID>
.\adp.exe transfer list
```

从输出复制节点 `id`，先恢复父目录。原路径被占用时先移开冲突项。离线删除尚未提交时，恢复可撤销队列中的删除。已提交的删除需要原账号仍有权限且云端保留该对象。网页永久清空后的文件无法通过此命令恢复。若本机回收站记录丢失，到对应 Google Drive 网页查找。
