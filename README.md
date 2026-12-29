# ahao-system-monitor

为本机控制面板提供指标的 **Windows Sidecar**。ETF1 的 Python 后端和 Icarus 的 Node.js 后端可以各自启动同一款采集器，不必各写一遍 Windows 采样逻辑；各自保留原来的页面风格。

```text
浏览器 → 宿主自己的后端 → Python / Node 客户端 ⇄ 标准输入输出 ⇄ 采集器 EXE
```

这不是需要单独部署的监控站：不监听端口、不创建数据库、不安装系统服务。单个宿主后端复用一个子进程，不要每打开一个页面或每采一次样就重启它。两个不同宿主则可以独立启动、配置和升级。此仓库不自动修改或接管 ETF1、Icarus。

## 五分钟验证

在 **Windows** 的仓库根目录构建（需要 Rust、Cargo 和已配置的 Windows 链接工具链）：

```powershell
cargo test --locked
cargo build --release --locked
$exe = (Resolve-Path '.\target\release\ahao-system-monitor.exe').Path
```

也可直接运行仓库自带的 `scripts/build-windows.ps1`：它先测试，再构建 release，将本地可分发 EXE 放在 `dist/ahao-system-monitor.exe` 并输出 SHA-256。可选 `-Offline` 要求 Cargo 缓存已备齐；不会自动安装工具链。

选用与宿主相同的语言跑通一个真实子进程（Python 3.11+；Node 示例按 Icarus 的 Node 24 环境使用）。客户端只用标准库；故障、超时与重启语义见[客户端文档](clients/README.md)：

| 宿主 | 可运行示例（仓库根目录） | 接入代码 |
|---|---|---|
| Python | `python clients/python/example.py "$exe"` | [Python 客户端](clients/python/monitor_client.py) |
| Node.js | `node clients/node/example.mjs "$exe"` | [Node.js 客户端](clients/node/monitor-client.mjs) |

示例注册自己的进程并取两次样，以便 CPU 有差分基线。CPU 首次为 `null` 是正常结果，并非 0%。已拿到发布包的宿主只需 EXE 和对应客户端，不需要安装 Rust。

## 你实际能复用什么？

| 需要的东西 | 在哪里 |
|---|---|
| 主机 CPU、物理内存；指定进程组及线程 CPU；目录用量和卷容量 | 采集器；见[协议及数据口径](docs/protocol.md) |
| 启动、握手、请求配对、超时、回收子进程和故障恢复 | 上表的 Python / Node 客户端；见[接入清单](docs/integration.md) |
| 排序、过滤、线程视图、趋势数据和缺口处理 | [无界面前端工具](frontend/README.md)，不绑定图表库或 CSS |
| 配色、页面布局、访问权限、采样频率和历史保存 | 留在各宿主；见[设计边界](docs/architecture.md) |

**不要把采集器暴露给浏览器。** PID、目录和路径由可信后端决定；前端通过宿主自己的接口读取允许展示的结果。采集器故障只影响监控页，不能让定时任务、交易数据或宿主启动失败。首次集成、升级或交给代码助手施工，请从 [AGENTS.md](AGENTS.md) 开始。

## 本机验收

查看 [v0.1.0 Windows 验收记录](docs/acceptance-v0.1.0.md)；该记录不代表已接入任一业务项目。
