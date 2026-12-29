# 协议 v1：本地 stdin / stdout

每个 UTF-8 JSON 对象独占一行，换行结尾；没有 HTTP 端口、订阅推送或后台主动输出。stdout 只含响应，stderr 与协议分开。按请求逐行读取响应；客户端通过 `id` 配对，调用方应自行保证未结束请求的 ID 唯一。不要发 pretty-printed 多行 JSON。单行请求最多 65,536 个 UTF-8 内容字节（LF 或 CRLF 行尾不计）；响应行至多 8,388,608 字节（含 LF；这是单帧传输预算，不是 Sidecar 进程内存上限）。完整 JSON 后直接 EOF 仍兼容，但宿主应发送标准换行；`id` 为 1–128 个 UTF-8 字节。关闭 stdin 也会结束进程。

## 四种操作

以下是独立的示例行；接入时把 `1234` 换成宿主的真实 PID，项目目录换为机器上已有的本地目录。

```jsonl
{"v":1,"id":"1","op":"hello"}
{"v":1,"id":"2","op":"configure","groups":[{"name":"worker","pids":[1234],"include_descendants":true}],"directories":[{"name":"任务日志","path":"E:\\Code\\Icarus\\runtime\\logs"}]}
{"v":1,"id":"3","op":"sample","include_threads":true,"include_disk":false}
{"v":1,"id":"4","op":"shutdown"}
```

| 操作 | 返回的 `data` 和边界 |
|---|---|
| `hello` | `name,version,protocol_version,platform,capabilities`。程序版本与协议版本不是一回事；旧宿主应忽略不认识的**响应**字段。 |
| `configure` | 全量替换，非增量合并；省略的组/目录列表视为空。返回生效的 `groups,directories` 数量。配置无效则保留旧配置；成功时重新绑定当前根 PID 身份；主机及连续采样的相同进程/线程身份保留有效差分基线，新身份仍需预热。 |
| `sample` | `include_threads`、`include_disk` 都是布尔值，默认 false；未请求的线程/目录列表为空，不代表系统无此类数据。主机及已注册进程照常采集。 |
| `shutdown` | 回应 `{"shutdown":true}` 后退出。 |

成功外层为 `{"v":1,"id":"4","ok":true,"data":{"shutdown":true}}`；错误示例：

```json
{"v":1,"id":"2","ok":false,"error":{"code":"invalid_config","message":"invalid directory name or path; supply an absolute local project directory"}}
```

不可解码的输入、超长行或非法 ID 可返回 `id:null`；下一行仍独立处理。错误代码还包括 `invalid_json`、`invalid_request`、`line_too_long`、`unknown_op`、`unsupported_version`、`response_too_large`（极端情况下不能在响应预算内保留基础快照）。操作及配置只接受协议明确列出的请求字段。**收到 ok:true 是请求成功，不代表所有指标都可用。** 检查每层的 `issues`、字段的 `null` 和目录的 `partial`。

## 范围与身份

- 最多 32 个进程组、总计 128 个根 PID 条目、16 个目录。组名及目录名分别唯一，非空、不含控制字符，各不超过 128 个 UTF-8 字节。每组至少一个非零 PID，组内不能重复。
- 根 PID 的身份在配置时绑定到 Windows 进程创建时刻。若当时进程不存在或读取失败，不能稍后自动认领一个相同数字的 PID；宿主应登记正确且存活的 PID，必要时重新配置。组可重叠，多组共享进程时不要重复加总。默认仅包含根进程；显式开启 `include_descendants` 才沿活跃且可验证的父子关系扩展，不是整机所有进程或线程的清单。
- `created_100ns` 为 Windows FILETIME 的十进制**字符串**（自 1601-01-01 UTC 起的 100 纳秒数）或 `null`，不能当 JS number 或 Unix 毫秒解析。用 PID + 创建时间识别进程；用所属进程、TID 与线程创建时间识别线程。
- 目录只接受已存在、可验证的本地绝对项目目录；不接受卷根、UNC、映射网络盘、重解析点路径。宿主仍须维护白名单，不应把低权限浏览器提交的路径透传给采集器。

## 快照字段

`sample.data` 顶层有 `timestamp_ms`（采样开始时的 Unix 毫秒）、`logical_cores`（逻辑处理器数）、`host`、`processes`、`directories`、`issues`。字节值是 B，不是 MiB；百分比是 0–100 刻度上的数，不是 0–1 比例。

| 对象 | 字段 | 解释 |
|---|---|---|
| host | cpu_percent | 全机非空闲 CPU 比例；首帧无差分时为 null。超过 64 个逻辑 CPU 的机器上，v1 不将处理器组数据误报为全机值，返回 null 并说明原因。 |
| host | memory_total_bytes / memory_available_bytes | 总物理内存 / 当前可用物理内存。不要当成某个任务的已用内存。 |
| process | pid / ppid / name / groups / created_100ns | PID、快照中的父 PID、进程名、所属组、创建时刻；不可访问时部分值可能为 null。 |
| process、thread | cpu_time_ms | 从创建到当前的内核态 + 用户态 CPU 累计毫秒，**不是**墙钟运行时长。 |
| process、thread | cpu_single_percent / cpu_machine_percent | 前者按一个逻辑核为 100%，多线程进程可超过 100%；后者用前者除以逻辑处理器数。不可把两种单位混成一条曲线。 |
| process | rss_bytes | Windows 工作集，包括与其他进程共享的驻留页；不适合直接相加后作为整机使用量。 |
| process | uss_bytes | 从工作集统计私有页和只被当前进程持有的可共享页，按页大小折算独占驻留字节；权限或查询预算受限时为 null。 |
| process | private_commit_bytes | 私有提交字节，可含当前未驻留的内存；**不是** USS，不能在 USS 为空时无标记替代。 |
| process.threads[] | tid / name / created_100ns，加上述 CPU 字段 | 所在进程的操作系统线程，不是逻辑 CPU 核或应用协程。只有 OS 线程确有描述才有 name；也可为 null。 |
| directory | name / path / bytes / files | 常规文件项逻辑长度总和及项数。不是磁盘分配空间：稀疏文件可能高估，硬链接未去重。不会读取文件正文。 |
| directory | partial / issues | 根在采样前消失或不可读时 bytes/files 为 null；可读空目录为 0。中途受限时 partial=true，数字仅为已遍历下界。 |
| directory | volume_total_bytes / volume_available_bytes | 所在卷按调用用户可见的容量/可用量，不是该目录大小。不可把同卷多个目录的容量相加。 |

主机、进程、线程、目录和整个快照均可包含 `issues: string[]`；保留诊断文字；除以下明确约定外，不要把自由诊断文本当永久枚举。顶层 `process_scope_partial` / `thread_scope_partial` 表示对应范围不完整。超过响应字节预算时优先保留主机、进程和目录指标、裁减线程明细，顶层同时标记 `thread_scope_partial`、`threads:response_budget`，被裁减的进程标记 `threads:response_budget`。不要把部分合计显示成完整结果。系统指标是顺序采样，非原子快照。CPU 首帧及身份变化时需预热；重新配置不重置仍连续采样的相同身份及主机基线；线程关闭后再启用，也需两次**连续启用线程**的样本。不可用值保留 `null`；图表上画缺口而不是 0。

## 成本与平台

这里只承诺 Windows 实现；线程描述 API 按运行时可用性查询，不存在时线程名为 null，不影响启动或其他指标。Windows 10 1607 的可选 API 兼容路径不是旧系统真机验收；实际已验收平台见版本验收记录。正常路径无需管理员权限；受保护进程无法读取时必须接受部分结果，而不是为监控提权。

进程/线程有上限及协作式工作预算（进程范围 256，线程候选 4096，约 3 秒软预算）。配置根路径从卷根起最多 64 个正常目录组件（超限返回 `invalid_config`，不是扫描截断）；每个目录独立递归上限 64 层（扫描根为第 1 层）、20,000 项、250 毫秒软预算；跳过符号链接、目录联接等重解析点。软预算不是对阻塞系统调用的硬实时保证；大量文件可能每次都得到下界，并不会自动断点补全。处于包含关系的目录可重复统计同一文件，不应直接求和。
