# 面板展示内核

这是无框架、无主题、无运行时依赖的 ES 模块。各种 Web 面板均可导入同一个 `lib/index.mjs`（附 TypeScript 声明）。宿主用自己的按钮、表格、图表和主题；不要复制另一套页面。库不读系统、不启动进程、不定时轮询，也不删除文件。

## 最小接入

由宿主**后端**启动 sidecar 并读其 stdout，将受限的采样数据通过项目已有接口交给前端。以下假设 `envelope` 是该接口返回的 v1 sample 成功或错误回执，`history` 是宿主保留的规范化快照数组。不是虚构的 HTTP 接口，也不需另开监听端口。

```js
import { decodeSample, processRows, threadSummary, trendSeries, directoryRows, directorySize } from './lib/index.mjs';

const current = decodeSample(envelope); // 已解包 data 的系统改用 normalizeSample(data)
const tasks = processRows(current, { group: 'scheduler', sort: 'uss' });
const threads = threadSummary(current, {
  group: 'scheduler', mergeSameName: true, hideIdle: true, search: '', cpuBasis: 'single',
  threadsCollected: true // 此例 current 来自 include_threads:true 请求
});
// threads.rows / threads.totalCount / threads.hiddenIdleCount / threads.scopeComplete，行中保留真实的成员 tids
const points = trendSeries(history, { range: '24h', sampleIntervalMs: 15000, value: s => s.host.cpu_percent });
const directories = directoryRows(current).map(d => ({ label: d.name, size: directorySize(d) }));
```

- CPU：`single` 以一个逻辑核为 100%；进程可超过 100%。`machine` 以整机为 100%。筛选线程时按所在进程、进程名、线程名或任一成员 TID 搜索；有名线程按**同一进程**的同名或常见数字后缀（如 `Worker_1`/`Worker_2`）合并。无名线程逐条保留。空闲判定：单核占用低于 0.1%，并且整机占用缺失或低于 0.05%；未知的单核占用不当作空闲。
- 内存：RSS、USS 与 private commit 是不同指标，跨进程相加的 RSS 可能重复计算共享页。不要将未采集进程当作 0。`groupUsage` 的 `scopeComplete` 表示已知成员范围完整，不表示每项指标均可用。范围不完整（如 `sample.issues` 的 `process_scope_partial`）或组没有已知成员时，`scopeComplete:false`，所有汇总值为 null；`processCount` 仍是本帧观察到的成员数。成员范围完整时，某一成员的指标缺失仅让对应的汇总值为 null。线程范围截断不影响完整的进程指标。
- 磁盘：目录大小与磁盘卷占用不可混用。部分扫描以“≥”显示已知字节下界，单位换算时向下取舍（不会高估下界）；不可访问时显示“—”。这里仅展示，不提供删除、压缩或清理操作。
- 历史：`chartSeries` 输出保留原始点的序列，需指定最大允许间隔。优先用 `trendSeries`：最近 1 小时/24 小时/7 天分别按 15/180/1200 秒分桶，每项度量取峰值、时间取最后一个实际样本；缺数用 null，连续 null 仅保留首尾以降低长时缺口的渲染成本。建议通过 `sampleIntervalMs` 指定实际采样周期，间隔超过该周期 2.5 倍断线；不传时沿用原来的 2.5 倍桶宽。图表端关闭 connectNulls/spanGaps。最新时间默认是最后一个样本；若要显示“截至现在”，显式传 `endMs:Date.now()`。不补零、不外推；跨不同采样 run 比单个进程时按 `pid + created_100ns` 区分生命周期。TID 单独不能作为长期进程/线程身份；若平台无法提供线程创建时刻，不进行跨快照线程生命周期匹配。
- CPU 首拍、未授权/未采集指标显示“—”。请求依据需要设置 `include_threads`、`include_disk`。空数组仅表示本次未返回记录；宿主应保留请求参数区分未采集与确实为空。`threadSummary` 的 `scopeComplete:false` 表示当前线程范围不完整或无法证明已采集；`totalCount`、`hiddenIdleCount` 是实际观察值，不是未采集成员的总数（前者不受搜索/合并影响）。宿主应明确传入 `threadsCollected`（本帧 `include_threads`），不能从空线程列表推断已经采集；`thread_scope_partial` 等问题仍将其标记为不完整。查看线程/磁盘详情时再取；离开页面停止订阅。业务日志清理策略、配色、交互、持久化和鉴权由宿主各自管理。
- 将 `lib/index.mjs` 作为本地静态资产随前端一起发布或交给现有构建器；无需 CDN。不要把大把线程或完整历史每帧重新排序；只在采样、筛选/视图变化时计算。

### 多频率采样

进程/CPU 每 15 秒，目录每 300 秒时，不能把中间仅采集进程的帧当作目录缺失。根据宿主保存的请求参数过滤**未请求**该指标的帧（也可在 `chartSeries` 或 `trendSeries` 中使用 `isCollected`）。例如 `historyEntries` 是按请求保存的 `{ sample, include_disk }` 数组，`history` 包含其中同一批 `sample` 对象：

```js
const diskCollectionFrames = new Set(historyEntries.filter(r => r.include_disk).map(r => r.sample));
const diskPoints = trendSeries(history, {
  range: '1h',
  sampleIntervalMs: 300000,
  isCollected: s => diskCollectionFrames.has(s),
  value: s => s.directories.find(d => d.name === '日志')?.bytes ?? null
});
```

如果请求了磁盘但采集失败，仍保留本次采样并让 `value` 返回 null，真实缺口才能正确断线。不要根据目录数组是否为空决定是否过滤，也不要将历史扫描值复制到本次没有请求磁盘的帧。纯展示函数不推断宿主请求参数，不改变快照数据。

## 开发和验收

在 `sdk/view/` 目录中：现有 TypeScript 编译器运行 `tsc -p tsconfig.json`，之后 `node --test index.test.mjs`；提供已构建 `lib/`，仅使用或运行验收不需装包。测试覆盖 warm-up、权限缺失、空闲阈值、同名池与 TID、独立分组、明确缺口、峰值聚合及部分目录统计。