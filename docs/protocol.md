# 协议 v2：本地 stdin / stdout

每个 UTF-8 JSON 对象独占一行，换行结尾；没有 HTTP 端口、订阅推送或后台主动输出。stdout 只含响应，stderr 与协议分开。按请求逐行读取响应；客户端通过 `id` 配对，调用方应自行保证未结束请求的 ID 唯一。不要发 pretty-printed 多行 JSON。单行请求最多 65,536 个 UTF-8 内容字节（LF 或 CRLF 行尾不计）；响应行至多 8,388,608 字节（含 LF；这是单帧传输预算，不是 Sidecar 进程内存上限）。完整 JSON 后直接 EOF 仍兼容，但宿主应发送标准换行；`id` 为 1–128 个 UTF-8 字节。关闭 stdin 也会结束进程。

## 五种操作

以下是独立的示例行；接入时把 `1234` 换成宿主的真实 PID，项目目录换为机器上已有的本地目录（Windows 示例 C:\app-data\logs；Linux/macOS 可用 /home/user/app-data/logs 或 /Users/user/app-data/logs 等真实绝对路径）。

```jsonl
{"v":2,"id":"1","op":"hello"}
{"v":2,"id":"2","op":"configure","groups":[{"name":"worker","pids":[1234],"include_descendants":true}],"directories":[{"name":"任务日志","path":"C:\\app-data\\logs"}]}
{"v":2,"id":"3","op":"sample","include_threads":true,"include_disk":true}
{"v":2,"id":"4","op":"scan_disk","names":["任务日志"]}
{"v":2,"id":"5","op":"shutdown"}
```

| 操作 | 返回的 `data` 和边界 |
|---|---|
| `hello` | `name,version,protocol_version,platform,capabilities`（v2 含 `async_disk`）。程序版本与协议版本不是一回事；旧宿主应忽略不认识的**响应**字段。 |
| `configure` | 全量替换，非增量合并；省略的组/目录列表视为空。返回生效的 `groups,directories` 数量。配置无效则保留旧配置；成功时重新绑定当前根 PID 身份；主机及连续采样的相同进程/线程身份保留有效差分基线，新身份仍需预热。对 `(name, path)` 未变的目录保留已有后台磁盘快照；新增或路径变更的目录立即加入低优先级后台扫描队列（不阻塞 `configure` 返回）。 |
| `sample` | `include_threads`、`include_disk` 都是布尔值，默认 false；未请求的线程/目录列表为空，不代表系统无此类数据。主机及已注册进程照常采集。`include_disk:true` 仅读取后台磁盘扫描器的最新快照（O(1) 非阻塞），绝不阻塞实时 CPU/线程采样。 |
| `scan_disk` | 可选 `names: string[]`（最多 16 项），省略时重扫所有已配置目录；传入空数组 `[]` 仅读取当前目录快照不触发重扫。返回 `queued` 与当前 `directories` 快照（非阻塞）；重扫期间保留上次完整结果直至新扫描完成并原子替换。 |
| `shutdown` | 取消进行中的后台扫描、等待线程退出，回应 `{"shutdown":true}` 后退出。 |

成功外层为 `{"v":2,"id":"5","ok":true,"data":{"shutdown":true}}`；错误示例：

```json
{"v":2,"id":"2","ok":false,"error":{"code":"invalid_config","message":"invalid directory name or path; supply an absolute local project directory"}}
```

不可解码的输入、超长行或非法 ID 可返回 `id:null`；下一行仍独立处理。错误代码还包括 `invalid_json`、`invalid_request`、`line_too_long`、`unknown_op`、`unsupported_version`、`response_too_large`（极端情况下不能在响应预算内保留基础快照）。操作及配置只接受协议明确列出的请求字段。**收到 ok:true 是请求成功，不代表所有指标都可用。** 检查每层的 `issues`、字段的 `null` 和目录的 `partial`。

## 范围与身份

- 最多 32 个进程组、总计 128 个根 PID 条目、16 个目录。组名及目录名分别唯一，非空、不含控制字符，各不超过 128 个 UTF-8 字节。每组至少一个非零 PID，组内不能重复。
- 根 PID 的身份在配置时绑定到操作系统提供的进程创建时刻。若当时进程不存在或读取失败，不能稍后自动认领一个相同数字的 PID；宿主应登记正确且存活的 PID，必要时重新配置。组可重叠，多组共享进程时不要重复加总。默认仅包含根进程；显式开启 `include_descendants` 才沿活跃且可验证的父子关系扩展，不是整机所有进程或线程的清单。
- Linux 进程/线程采样要求 Linux 4.1+ 的 `/proc/self/status` 提供 `NStgid`，且 procfs 与采集器、宿主使用相同的 PID 数字命名空间。采集器验证自己的 PID、仅有一个匹配的 NStgid 并保持绑定同一个 procfs 目录描述符；无法验证或发现命名空间不一致时不解析根 PID，不会误认另一个命名空间的同号进程。相应范围不完整，报告 `process:procfs_pid_namespace_unverified` 或 `process:procfs_pid_namespace_mismatch`；主机指标仍可按可用性采集，目录按独立路径规则验证。容器中的宿主须与其子进程采集器共用经验证的 procfs/PID 命名空间。
- `created_100ns` 采用 FILETIME 纪元的十进制**字符串**（自 1601-01-01 UTC 起的 100 纳秒数）或 `null`，不能当 JS number 或 Unix 毫秒解析。用 PID + 创建时间识别进程；用所属进程、TID 与线程创建时间识别线程；创建时间不可观测时不能把 TID 当作长期身份，也不能凭空补出时间。Linux 创建时间根据内核启动时刻及 starttime ticks 换算；macOS 线程创建时间未提供。TID 若超过 JavaScript 安全整数范围，该条线程不输出并说明范围不完整。
- 目录只接受已存在、可验证的本地绝对项目目录；不接受根目录、网络路径、重解析点或符号链接路径；按平台验证本地文件系统及目录身份。宿主仍须维护白名单，不应把低权限浏览器提交的路径透传给采集器。

## 快照字段

`sample.data` 顶层有 `timestamp_ms`（采样开始时的 Unix 毫秒）、`logical_cores`（逻辑处理器数）、`host`、`processes`、`directories`、`issues`。字节值是 B，不是 MiB；百分比是 0–100 刻度上的数，不是 0–1 比例。

| 对象 | 字段 | 解释 |
|---|---|---|
| host | cpu_percent | 全机非空闲 CPU 比例；首帧无差分时为 null。Windows 多处理器组机器上不将部分计数误报为全机值，返回 null 并说明原因。 |
| host | memory_total_bytes / memory_available_bytes | 总物理内存 / 当前可用物理内存。不要当成某个任务的已用内存。 |
| process | pid / ppid / name / groups / created_100ns | PID、快照中的父 PID、进程名、所属组、创建时刻；不可访问时部分值可能为 null。 |
| process、thread | cpu_time_ms | 从创建到当前的内核态 + 用户态 CPU 累计毫秒，**不是**墙钟运行时长。 |
| process、thread | cpu_single_percent / cpu_machine_percent | 前者按一个逻辑核为 100%，多线程进程可超过 100%；后者用前者除以逻辑处理器数。不可把两种单位混成一条曲线。 |
| process | rss_bytes | 进程的实际驻留内存（Windows 工作集），包括与其他进程共享的驻留页；不适合直接相加后作为整机使用量。 |
| process | uss_bytes | 真实独占驻留字节；Windows 由工作集页统计，其他平台按系统可观测的等价指标实现。无等价指标、权限或查询预算受限时为 null。 |
| process | private_commit_bytes | 实际私有提交字节，可含当前未驻留的内存；没有等价系统指标时返回 null。**不是** USS，不能在 USS 为空时无标记替代。 |
| process.threads[] | tid / name / created_100ns，加上述 CPU 字段 | 所在进程的操作系统线程，不是逻辑 CPU 核或应用协程。只有 OS 线程确有描述才有 name；也可为 null。 |
| directory | name / path / status / scanning / scanned_at_ms | `status` 为 `"scanning"`（首次扫描中，bytes/files 为 null）、`"ready"`（完整精确结果）、`"partial"`（遇权限受限或安全上限，为已遍历下界）、`"error"`（根目录不可用/不可读）。`scanning:true` 表示后台有刷新正在执行（重扫期间仍返回上次完成的快照）。 |
| directory | bytes / files / partial / issues | 常规文件项逻辑长度总和及项数。不是磁盘分配空间：稀疏文件可能高估，硬链接未去重。不会读取文件正文。仅 `status=="partial"` 时 `partial=true`。 |
| directory | volume_total_bytes / volume_available_bytes | 所在卷按调用用户可见的容量/可用量，不是该目录大小。不可把同卷多个目录的容量相加。 |

主机、进程、线程、目录和整个快照均可包含 `issues: string[]`；保留诊断文字；除以下明确约定外，不要把自由诊断文本当永久枚举。顶层 `process_scope_partial` / `thread_scope_partial` 表示对应范围不完整。超过响应字节预算时优先保留主机、进程和目录指标、裁减线程明细，顶层同时标记 `thread_scope_partial`、`threads:response_budget`，被裁减的进程标记 `threads:response_budget`。不要把部分合计显示成完整结果。系统指标是顺序采样，非原子快照。CPU 首帧及身份变化时需预热；重新配置不重置仍连续采样的相同身份及主机基线；线程关闭后再启用，也需两次**连续启用线程**的样本。不可用值保留 `null`；图表上画缺口而不是 0。

## 成本与平台

Windows、Linux、macOS 使用各自原生采样适配器。线程名称和创建时间等能力按平台、API 和权限实际可用性返回，缺失值不伪造。当前参考能力如下：

| 平台 | 原生指标及边界 |
|---|---|
| Windows | 主机 CPU/物理内存、进程 CPU/RSS/USS/私有提交、线程 TID/CPU；可选线程名 API 缺失时返回 null。 |
| Linux | /proc/stat 与 /proc/meminfo（MemTotal/MemAvailable），进程/线程真实 PID/TID 和 CPU 时钟；USS 在 smaps_rollup 可读且采样预算允许时提供（RSS 超过 256 MiB 或虚拟地址超过 8 GiB 时跳过）；私有提交无直接等价，返回 null。容器仅反映可见 procfs，不宣称 cgroup 配额。 |
| macOS | 主机 CPU、物理内存（可用量以 free+inactive 页估算）、进程 CPU/RSS/身份；无等价私有提交和 USS 返回 null。仅可采集 Sidecar 自身真实线程 ID/CPU（`hello.capabilities` 为 `threads_self` 而非 `threads`；Windows/Linux 为 `threads`），不申请 task_for_pid 控制权限、不调用私有 API；请求其他 PID 的线程明细时返回范围不完整和明确原因。线程创建时间不可得。 |

Windows 10 1607 动态 API 路径、macOS 交叉编译均不等于对应系统实机验收；实际已验收平台见版本验收记录。正常路径无需管理员权限；受保护进程无法读取时必须接受部分结果，而不是为监控提权。

进程/线程有上限及协作式工作预算（进程范围 256，线程候选 4096，约 3 秒软预算）。配置根路径从卷根起最多 64 个正常目录组件（超限返回 `invalid_config`，不是扫描截断）；目录统计在独立低优先级后台线程中异步执行（Windows 宽目录支持最多 4 路有界并行遍历），每个目录独立递归上限 64 层（扫描根为第 1 层）、1,000,000 项、30 秒安全上限；跳过符号链接、目录联接等重解析点。Unix 使用 fd-relative nofollow 访问；Linux 通过挂载 ID 和本地文件系统 allowlist（包含 overlay VFS，不保证其底层 backing）排除直接远程/未知文件系统；macOS 使用本地挂载标志与已知本地 FS；不能配置根或挂载卷根，遍历不跨挂载/设备边界，记录 mount_boundary（属于有意排除）而非将排除项计算为零占用。容量通过 fstatvfs 查询，失败返回 null 与 volume_unavailable。处于包含关系的目录可重复统计同一文件，不应直接求和。
