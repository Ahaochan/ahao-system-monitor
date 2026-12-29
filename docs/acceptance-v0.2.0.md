# v0.2.0 跨平台验收记录

2026-12-29。协议保持 v1，Rust 与展示 SDK 均为 0.2.0。使用独立的 Windows、Linux、macOS 采集实现；样本的可用性以平台和 issues 为准。所有文档与示例均使用中性的宿主/项目名称，历史版本验收仅中性化文字、不改变实测证据。

| 平台 | 验收方式及结果 |
|---|---|
| Windows x86_64 | 原生 release 构建，Rust 24 + Python 10 + Node 13 + 展示 15 = 62 项全部通过；实际可执行文件双 SDK 及展示接入、指标对照、60 秒持续采样通过。 |
| Linux x86_64 | Linux 6.18、ext4、glibc 2.41 云端原生运行，Rust 28 + Python 10 + Node 13 + 展示 15 = 66 项全部通过；实际可执行文件双 SDK 及展示接入、指标对照、60 秒持续采样通过。 |
| macOS Apple Silicon / Intel | Rust 1.101.0 的 aarch64-apple-darwin 和 x86_64-apple-darwin 均通过 `cargo check --locked --offline --tests`。Apple 公开 API/ABI 源码独立复核，无原生 Mac 运行、链接或性能验收，不发布 Mac 二进制。 |

两平台均使用同一锁定 Rust 依赖，TypeScript 5.7.3 重编与随库 JS、声明文件逐字节一致。Linux 最终 namespace 修复覆盖固定 procfs FD、self PID/NStgid 验证及拒绝错误 namespace；主机指标独立。Mac 仅可观测采集器自身的真实线程，不宣称外部宿主线程采集；USS、private commit、不可得线程创建时间返回 null。其余详见 [协议](protocol.md)。

## 受控指标对照

| 指标 | Windows | Linux |
|---|---:|---:|
| 进程 CPU 单核百分比（采集 / 参考） | 25.26% / 25.43% | 29.89% / 30.22% |
| RSS（采集 / 参考 B） | 18,866,176 / 18,878,464 | 12,292,096 / 12,308,480 |
| USS（采集 / 参考 B） | 9,039,872 / 9,093,120 | 8,687,616 / 8,704,000 |
| 临时目录逻辑 bytes | 8,192 | 8,192 |
| 真实宿主线程 ID | 匹配 | 匹配 |

## 持续采样

受控固定负载，每 2 秒采集一次线程和磁盘，psutil 7.2.2；两端均 31 帧、零漏采、正常退出、无警告。该短测不证明 24 小时无泄漏或任意真实负载稳定。

| 指标 | Windows | Linux |
|---|---:|---:|
| 持续时间 | 60.12s | 60.00s |
| 采样往返中位/P95 | 102.98 / 143.75 ms | 2.18 / 6.84 ms |
| Sidecar RSS 峰值 | 4,624,384 B | 1,499,136 B |
| 早/晚中位 RSS 差 | 69,632 B | 8,192 B |
| 句柄/文件描述符 | 42 恒定 | 4 恒定 |
| CPU 平均（单核） | 4.35% | 0.067% |

## 已验收制品

| 制品 | 大小 | SHA-256 |
|---|---:|---|
| Windows x86_64 EXE | 571,904 B | 09868C656AF01C145CEF30CEFBFF60D27C18F522CD9919FBD184C1C099CB046D |
| Linux x86_64 ELF | 619,720 B | D498D272618BDFB83FE87DB6140ECC76F97D964F191603FFC4E6A87068E6B5D8 |
| Linux x86_64 tar.gz | 302,193 B | 502EBD595AE7D0E139FDE3C877BE0E1701681B6E32057BA223FB681F2E2343A9 |

Linux ELF 为动态链接的 GNU/Linux x86_64 制品，最高引用的 glibc 符号版本为 GLIBC_2.34；需满足运行时依赖。其他架构或较旧发行版需原生构建和单独验收。Windows 本地制品为 dist/ahao-system-monitor.exe；Linux 压缩包包含保持执行权限的 ELF，源码构建入口见 README。

## 后续验收

已增加 Windows、Linux、macOS ARM64、macOS Intel 四种原生 runner 的 CI 配置；本次未推送或触发云端 CI。Mac 需对应原生 runner 验证真实本机进程采集、Sidecar 自身 TID、外部线程不可用诊断、磁盘及 SDK，未通过前不标记 Mac 实机验证成功。任何宿主项目的接入与实际负载仍需单独测试。
