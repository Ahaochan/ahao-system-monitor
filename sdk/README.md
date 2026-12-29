# SDK 接入入口

后端按语言二选一。浏览器如需线程合并、排序或趋势数据，可另外使用 [view/](view/README.md)，不必安装另一种宿主客户端。

这两份标准库客户端使用同一套 v1 协议。任选一份随宿主部署，使用宿主配置的绝对可执行文件路径（不要从浏览器请求中取这个路径）。采集器是子进程，不对外监听，不需要把 Python 引入 Node 服务或反过来。

| 宿主 | 可直接使用的文件 | 从仓库根目录运行示例 |
|---|---|---|
| Python 3.11+，asyncio | `sdk/python/monitor_client.py` | `python sdk/python/example.py "C:\工具\ahao-system-monitor.exe"` |
| Node.js，ES module（在 v24 验证） | `sdk/node/monitor-client.mjs` | `node sdk/node/example.mjs "C:\工具\ahao-system-monitor.exe"` |

示例调用 `hello → configure → sample → 等一秒 → sample → shutdown`，监控当前示例宿主的进程与线程；输出是真实 JSON，不更改业务、不开监听端口。CPU 需要两个有效采样形成差值，第一帧不保证有百分比。

**如何安排采样。** 每个宿主实例复用一个客户端；不要每次 HTTP 请求新建子进程。由宿主决定何时采样、保留多少历史，以及项目样式与访问权限。等上一轮采完再启动下一轮；多个页面应共享一份采样结果。Python 用 `async with` 或显式 `await client.close()`；Node 用 `try/finally`，服务关闭钩子中也应调用 `await client.close()`。不要以递归子进程组或全局进程名杀服务。

**错误要分开看。** 一条有效的失败响应会抛 `RemoteError`（有 `code`，例如配置不合法），不会终止当前通道。连接断开、响应版本/ID 不匹配、内容过大等是 `TransportError`：当前调用失败，不会悄悄重试、返回旧样本或补零。传输失败后，调用者后续请求会以退避间隔重新启动并重放**上次成功**的配置；不在后台无限重试。退避通常从 250 毫秒递增到最多 10 秒。两个适配器均限制单行响应为 8 MiB；按需缩小范围或不要请求线程。按组/路径覆盖配置，而不是往已有配置追加。忽略子进程 stderr，避免阻塞管道；需要采集 stderr 的宿主必须持续、有界地读。

**宿主进程边界。** 多 worker 的 Python/Node 服务请选择一个负责采样的 worker，勿把每个 HTTP 请求或每个 UI 页签做成独立采集器。准确的权限、不受信输入的隔离、历史持久化和应用级共享缓存由宿主负责。只向 configure 提供宿主本身认可的 PID 及本地目录，切勿把任意用户输入直接透传。

## 验证传输层（不要求已构建采集器）

```powershell
python -B -m unittest discover -s sdk/tests -p test_client.py -v
node --test sdk/tests/client.test.mjs
```

Node 测试会启动同目录的 Python **测试替身**；可用环境变量 `PYTHON` 指定解释器。Node 实际运行 SDK **不需要 Python**。错误 ID、输出超长、进程无响应、进程崩溃/配置恢复、无效配置不替换成功配置、正常 shutdown 均有覆盖。设备指标的准确性则应使用实际平台可执行文件验收，不能由上述替身测试证明。

构建完成后，在仓库根目录执行 `python -B sdk/tests/live_examples.py dist/ahao-system-monitor.exe`（Windows）或 `python3 -B sdk/tests/live_examples.py dist/ahao-system-monitor`（Linux/macOS）。验证两个真实宿主各自 PID、RSS 与第二帧 CPU，并严格区分观测线程与权限限制导致的 macOS 范围不完整。可执行文件须匹配宿主所在平台和架构。

恢复时，如果目录已迁移导致旧配置不可用，宿主可在退避结束后直接发送新的 configure 替换，不必先恢复旧配置。替换被拒绝时，仍保留最后成功的配置，并关闭尚未配置成功的新子进程；不会从空配置返回假成功的样本。

**配置与帧边界。** `configure` 是整体替换，不支持未知顶层字段；仅接受 `groups`、`directories`，传入空对象可显式清空。未知字段在本地拒绝，不会影响上次成功配置。请求以 UTF-8 编码后的 JSON 内容计，最多 65,536 字节（不计 LF/CRLF 分隔符，SDK 发送 LF）；响应整帧最多 8 MiB（包括 LF）。相关 ID 仅在本子进程内关联。Python 的 `close()` 被调用者取消后仍会继续回收所属子进程，重复等待 `close()` 可确认清理已完成。
