# v0.1.0 Windows 本机验收记录

2026-12-29，Windows x64，Rust/Cargo 1.101.0（现有本机 GNU 工具链），Python 3.13、Node.js v24.14.1。此记录针对本仓库，**ETF1 和 Icarus 尚未接入**。

## 可交付结果

- 本地发行入口：`dist/ahao-system-monitor.exe`
- 大小：545,792 字节；SHA-256：`97875A2E4CAB79A8F8F24D413031DA7A6C1A62FC0C7ACCF6C7088D12DDADF20D`
- 首次测试和最终发布均从锁定依赖的隔离缓存离线构建。普通/延迟 PE 依赖需由后续发行复核；本机已验证普通导入为 Windows 系统 DLL，无 Rust、Python、Node 运行时依赖和额外第三方 DLL。
- Rust 单元与 Windows 实测：11/11（包括 PID/TID 代际、空/缺失目录、真实目录联接、协议错误、首次 CPU 暖机）。
- Python SDK：5/5；Node SDK：8/8；展示内核：9/9；前端 TypeScript strict 编译通过。SDK 额外覆盖已登记目录消失、子进程崩溃后显式更正配置的恢复路径。
- 同一正式 EXE 在 Python 和 Node 宿主实际运行，采集各自 PID、真实软件线程及两帧 CPU；前端实际解包两帧日志并生成趋势数据，均关闭子进程。

## 小规模真实指标对照

通过 `scripts/smoke_metrics.py` 监控测试脚本自己的进程，使用 ETF1 的既有 psutil 7.2.2 版本作为 RSS/USS 参考；没有修改或接管 ETF1。该次实测仅覆盖本机小范围采样，不能外推到任意进程数量/大目录。

| 指标 | Sidecar | 对照 |
|---|---:|---:|
| 受控 CPU 单核占比 | 27.88% | Python 进程时间差 27.90% |
| RSS（字节） | 18,997,248 | psutil 19,013,632 |
| USS（字节） | 9,166,848 | psutil 9,240,576 |
| 目录逻辑文件大小 | 8,192 B | 8,192 B |
| 采集器自身 RSS | 4,411,392 B | psutil 测量 |
| 2 秒周期自身 CPU | 3.03% 单核 | 3 次短时采样 |
| 采样往返时间 | 62.63–69.04 ms | 5 次采样 |

测试进程 RSS/USS 是动态测量，存在采样时差；不要求字节完全相同。性能与数值结论需要在各宿主的实际负载下再次验收。未验证 Linux/macOS、24 小时驻留资源稳定性、大规模进程/线程或目录高负载，以及实际业务面板的浏览器表现。

## 复现验收

```powershell
cargo test --locked
cargo build --release --locked
python -B -m unittest discover -s clients/tests -p test_client.py -v
node --test clients/tests/client.test.mjs
node --test frontend/index.test.mjs
python -B clients/tests/live_examples.py dist/ahao-system-monitor.exe
node frontend/live-example.mjs dist/ahao-system-monitor.exe
python -B scripts/smoke_metrics.py dist/ahao-system-monitor.exe
```

也可使用 `scripts/build-windows.ps1` 生成 `dist`；该脚本在构建前执行 Rust 测试。smoke 脚本在有 psutil 时额外对照内存和自身开销；无 psutil 时仍可运行基础协议、CPU、目录与退出检查。
