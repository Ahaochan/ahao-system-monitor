# ahao-system-monitor

为本机应用与控制面板提供指标的 **跨平台 Sidecar**。Windows、Linux、macOS 由 Rust 原生采集实现承担平台差异；Python、Node.js 等宿主通过统一协议接入，保留各自页面风格。

```text
浏览器 → 宿主自己的后端 → Python / Node 客户端 ⇄ 标准输入输出 ⇄ 采集器可执行文件
```

这不是需要单独部署的监控站：不监听端口、不创建数据库、不安装系统服务。单个宿主后端复用一个子进程，不要每打开一个页面或每采一次样就重启它。两个不同宿主则可以独立启动、配置和升级。此仓库不自动修改或接管任何宿主项目。

## 接入入口

| 目录 | 职责 |
|---|---|
| [sdk/](sdk/README.md) | 按宿主语言选择客户端；需要页面展示时可独立使用 [view](sdk/view/README.md) |
| `src/` | Rust 采集器实现；接入已有可执行文件时不需要复制此目录 |
| `scripts/`、`docs/` | 本地构建与验收工具；协议、接入和验收文档 |

仓库布局 v0.1.1 将原 `clients/` 更名为 `sdk/`，原 `frontend/` 移为 `sdk/view/`。按仓库路径引用的宿主应更新导入或拷贝路径；已经部署且没有切换版本的宿主无需调整。v0.1.1 当时只调整布局，EXE、stdio v1 协议、Python/Node API 和展示包导出不变。自 v0.1.2 起 Rust 与展示包版本统一，协议仍为 v1。

## 五分钟验证

已发布版本不要求 Rust、Cargo 或 TypeScript；只需对应语言运行环境及与系统、架构匹配的发布可执行文件。仓库根目录：

```powershell
$exe = (Resolve-Path '.\dist\ahao-system-monitor.exe').Path  # Windows
```

```bash
exe="$PWD/dist/ahao-system-monitor"  # Linux / macOS
```

从源码构建发布时，准备 Rust/Cargo、平台原生链接工具链、Python 3.11+、Node.js v24 及 PATH 上可调用的 TypeScript 编译器（验证版本 5.7.3）；不自动下载工具链或安装包。

```powershell
.\scripts\build-windows.ps1
```

```bash
python3 -B scripts/build-unix.py  # Linux / macOS
```

脚本先执行 Rust 测试及锁定依赖的 release 构建，以 Cargo 真实输出的原生可执行文件作为候选；再执行两种 SDK 和展示 SDK 测试，独立重编 TypeScript 并逐字节核对随库交付的 JS 与声明，通过候选可执行文件的真实 SDK 接入和受控指标验证后，才原子替换对应平台的 `dist/ahao-system-monitor[.exe]` 并给出 SHA-256。验收失败保留现有版本。Windows 旧文件若已被占用则不强制替换；Linux/macOS 已运行的旧实例不因替换而结束。仅做开发检查可单独运行 `cargo test --locked`，不能将其当作发布验收。

离线构建须已有 Cargo 缓存（Windows：`-Offline`；Unix：`--offline`）。Windows 的非 PATH 工具链使用 `-RustBin`、`-CargoHome`、`-DllTool`，可用 `-PythonExe` 指定 Python。Unix 使用当前 Python 解释器、PATH 与标准 Cargo 环境（如 `CARGO_HOME`）。可选 Windows `-Soak` 或 Unix `--soak` 在替换发行文件前持续采样（600 秒、2 秒间隔）；快速构建不运行长测。独立长测入口：

```powershell
python -B scripts/soak_metrics.py $exe --duration 600 --interval 2
```

```bash
python3 -B scripts/soak_metrics.py "$exe" --duration 600 --interval 2
```

持续采样只访问测试进程及其临时目录。可选使用既有 psutil 测量 RSS、Windows 句柄数或 Unix 文件描述符数、CPU 和延迟趋势；未安装 psutil 可以验证功能和时序，但不能声称资源增长检查通过。短测也不代表长期稳定。

选用与宿主相同的语言跑通一个真实子进程（Python 3.11+；Node 示例使用 Node 24 环境）。客户端只用标准库；故障、超时与重启语义见[客户端文档](sdk/README.md)：

| 宿主 | 可运行示例（仓库根目录） | 接入代码 |
|---|---|---|
| Python | `python sdk/python/example.py "$exe"` | [Python 客户端](sdk/python/monitor_client.py) |
| Node.js | `node sdk/node/example.mjs "$exe"` | [Node.js 客户端](sdk/node/monitor-client.mjs) |

示例注册自己的进程并取两次样，以便 CPU 有差分基线。CPU 首次为 `null` 是正常结果，并非 0%。已拿到发布包的宿主只需可执行文件和对应客户端，不需要安装 Rust。

## 你实际能复用什么？

| 需要的东西 | 在哪里 |
|---|---|
| 主机 CPU、物理内存；指定进程组及线程 CPU；目录用量和卷容量 | 采集器；见[协议及数据口径](docs/protocol.md) |
| 启动、握手、请求配对、超时、回收子进程和故障恢复 | 上表的 Python / Node 客户端；见[接入清单](docs/integration.md) |
| 排序、过滤、线程视图、趋势数据和缺口处理 | [无界面前端工具](sdk/view/README.md)，不绑定图表库或 CSS |
| 配色、页面布局、访问权限、采样频率和历史保存 | 留在各宿主；见[设计边界](docs/architecture.md) |

**不要把采集器暴露给浏览器。** PID、目录和路径由可信后端决定；前端通过宿主自己的接口读取允许展示的结果。采集器故障只影响监控页，不能让定时任务、交易数据或宿主启动失败。首次集成、升级或交给代码助手施工，请从 [AGENTS.md](AGENTS.md) 开始。

## 平台与验收状态

v0.3.0 升级至协议 v2（`protocol_version: 2`），将目录扫描拆分为独立低优先级后台线程（Windows 宽目录支持最多 4 路有界并行遍历，安全上限 1,000,000 项 / 30 秒），新增 `scan_disk` 非阻塞触发与 `status`（`scanning`/`ready`/`partial`/`error`）状态字段，`sample` 不再因目录遍历阻塞实时指标采样。

v0.2.0 增加 Linux/macOS 原生适配器；权限或平台无法提供的指标返回 null/范围不完整诊断。macOS 当前仅支持采集器自身的实际 OS 线程（`hello.capabilities` 中的 `threads_self`），不读取其他宿主进程的线程或要求控制 task port 权限；其他进程的 CPU/RSS 等进程级数据仍按能力采集。macOS x86_64、arm64 的 Rust 测试代码交叉检查通过，未在原生 macOS 环境实际运行；Linux 进程/线程采样要求 Linux 4.1+ 且 procfs 与采集器/宿主 PID 命名空间一致；无法验证时不采集进程/线程，主机指标仍可按可用性采集。完整平台测试边界与数据见 [v0.2.0 验收记录](docs/acceptance-v0.2.0.md)。仓库内 [.github/workflows/ci.yml](.github/workflows/ci.yml) 声明 Windows、Linux、macOS ARM64 和 macOS Intel 四种原生 runner 的构建、测试与实际接入门槛；存在该配置不等于已运行 CI 或已完成发布。

历史记录：[v0.1.2 Windows 验收](docs/acceptance-v0.1.2.md)、[v0.1.1 目录布局验收](docs/acceptance-v0.1.1.md)和 [v0.1.0 指标对照](docs/acceptance-v0.1.0.md)。验收记录均不代表已接入业务项目。
