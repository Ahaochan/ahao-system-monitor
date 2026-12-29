# v0.1.2 Windows 本机验收记录

2026-12-29，Windows x64，协议保持 v1。复核范围：本仓库，未修改或接入 ETF1、Icarus。

## 修复与复核

- 存活状态使用可等待句柄而非退出码；线程描述 API 动态解析，不可用时降级为 null。保留重新配置期间相同身份与主机 CPU 基线。
- 合法长路径容量、配置路径与扫描深度预算明确区分。
- 响应限制 8 MiB（含 LF），按字节预算保留非线程指标，线程裁减明确标记；请求 65,536 内容字节，LF/CRLF 不计。
- SDK 拒绝拼错的配置字段，关闭取消仍可靠回收进程，重放关联 ID 以新传输为作用域；Node 拒绝未知采样选项。
- UI 数据 SDK 支持指标独立采样周期与采集标记，压缩连续缺口，部分目录下界不向上舍入，范围不完整不显示精确组总量。
- 完整发布门槛：Rust、Python、Node、展示 SDK、TS 生成文件字节比对、实际 EXE 接入、指标对照；可选持续采样。PATH 多解释器选择与 Windows Python venv 启动器 PID 验收误报已修复。失败保留旧 dist。

## 验收结果

| 检查 | 实测 |
|---|---|
| Rust / Python / Node / 展示数据层 | 23 / 10 / 13 / 15，共 61 项通过 |
| 锁定依赖离线构建，TypeScript 生成文件 | 成功，JS 及声明 SHA-256 一致 |
| 实际 EXE 双端 + 展示层 | Python 6 线程、Node 13 线程，真实自身 PID 两帧一致；展示联验通过 |
| 均匀受控 CPU 负载对照 | 29.26% vs Python 进程时间 29.28%（单核） |
| RSS / USS vs psutil 7.2.2 | 19,030,016 / 9,203,712 B vs 19,046,400 / 9,216,000 B |
| 目录 fixture | 8,192 B |
| PE 和协议 | 无 GetThreadDescription 静态导入；hello 0.1.2 / protocol 1，shutdown 正常 |
| 发布 EXE | 559,104 B，SHA-256 `D73BCE3ED80DA08F4F2FE2BC0B91FAD7A0D798A91F4E7B690C4C96E10D993988` |

## 10 分钟持续采样

固定本机受控负载监控一个测试进程和临时目录，每 2 秒请求一次线程及磁盘；600.08 秒、301 帧、0 漏采、无功能失败。稳定性判定为 within_observed_budgets，psutil 7.2.2。

| 指标 | 观察结果 |
|---|---|
| 采样往返 | 中位 67.89 ms，P95 82.60 ms，最大 130.90 ms |
| Sidecar RSS | 中位 4,608,000 B；峰值 4,689,920 B；预热后早/晚 30 帧中位差 61,440 B（60 KiB） |
| Sidecar 句柄 | 所有 301 帧均为 42 |
| Sidecar CPU | 平均单核 3.23%；早/晚窗口中位均约 3.13% |
| 正常退出 | 验收子进程退出，无候选进程遗留 |

本次固定负载未见异常增长，不代表证明任意负载或24小时无泄漏；旧 Windows 10 1607 未实机验收（动态 API 路径与 PE 已核对），macOS/Linux 未支持，真实业务宿主需单独验收。

## 复验

在已配置 Rust/链接工具链、Python 3.11+、Node 和 TypeScript 的 Windows 仓库根运行：

```powershell
.\scripts\build-windows.ps1 -Offline -Soak -SoakSeconds 600 -SoakIntervalSeconds 2
```

若工具不在 PATH，追加 `-RustBin`、`-CargoHome`、`-DllTool`、`-PythonExe`；有 psutil 才能对照资源指标。不自动安装依赖。此前 v0.1.0、v0.1.1 记录是相应历史版本。
