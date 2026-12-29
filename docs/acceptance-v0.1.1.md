# v0.1.1 目录布局验收

2026-12-29，Windows x64。此版本号用于仓库布局；Rust 采集器和展示包仍为 0.1.0，通信协议仍为 v1。只调整本仓库路径、示例与文档，不代表 ETF1 或 Icarus 已接入。上一版[验收记录](acceptance-v0.1.0.md)中的命令使用 v0.1.0 标签下的布局，复核本版请用下方命令。

在 Windows 项目根目录操作，复用现有 Rust 工具链及已有离线 Cargo 缓存：
```powershell
.\scripts\build-windows.ps1 -Offline
python -B -m unittest discover -s sdk/tests -p test_client.py -v
node --test sdk/tests/client.test.mjs
tsc -p sdk/view/tsconfig.json --outDir .build-cache/view-verify
node --test sdk/view/index.test.mjs
python -B sdk/tests/live_examples.py dist/ahao-system-monitor.exe
node sdk/view/live-example.mjs dist/ahao-system-monitor.exe
python -B scripts/smoke_metrics.py dist/ahao-system-monitor.exe
```

若工具链不在 PATH 或缓存不是默认位置，给构建脚本传 `-RustBin`、`-CargoHome`、`-DllTool`（按需）；安装或调用 SDK 不需要这些构建工具。TypeScript 重编产物应与 `sdk/view/lib/` 的两个交付文件逐一核对。

| 本机检查项 | 结果 |
|---|---|
| Rust、Python SDK、Node SDK、展示工具 | 11 + 5 + 8 + 9 = 33 全部通过 |
| 锁定依赖离线 release 构建 | 成功；EXE 545,792 字节，SHA-256 与 v0.1.0 一致：`97875A2E4CAB79A8F8F24D413031DA7A6C1A62FC0C7ACCF6C7088D12DDADF20D` |
| TypeScript 重编 | JS、声明文件均与随库交付的文件逐字节相同 |
| Python / Node 示例 → 实际 EXE | 均识别自己的 PID，取两帧及真实线程，分别返回 6 / 13 条线程 |
| 展示工具 → Node SDK → 实际 EXE | 取得本进程、线程、目录 2 个文件及趋势数据 |
| 受控采样对照 | 目录 8,192 字节；进程 CPU 单核 29.28%，同期进程时间对照 29.28% |

全量指标的原始小规模对照见 v0.1.0 记录。以上为本机短时回归，不覆盖长期负载、其他平台或真实业务页面。
