# 面板展示内核

这是无框架、无主题、无运行时依赖的 ES 模块。ETF1/Vue、Icarus 或其他面板均可导入同一个 `lib/index.mjs`（附 TypeScript 声明）。宿主用自己的按钮、表格、图表和主题；不要复制另一套页面。库不读系统、不启动进程、不定时轮询，也不删除文件。

## 最小接入

由宿主**后端**启动 sidecar 并读其 stdout，将受限的采样数据通过项目已有接口交给前端。以下假设 `envelope` 是该接口返回的 v1 sample 成功或错误回执，`history` 是宿主保留的规范化快照数组。不是虚构的 HTTP 接口，也不需另开监听端口。

```js
import { decodeSample, processRows, threadSummary, trendSeries, directoryRows, directorySize } from './lib/index.mjs';

const current = decodeSample(envelope); // 已解包 data 的系统改用 normalizeSample(data)
const tasks = processRows(current, { group: 'scheduler', sort: 'uss' });
const threads = threadSummary(current, {
  group: 'scheduler', mergeSameName: true, hideIdle: true, search: '', cpuBasis: 'single'
});
// threads.rows / threads.totalCount / threads.hiddenIdleCount，行中保留真实的成员 tids
const points = trendSeries(history, { range: '24h', value: s => s.host.cpu_percent });
const directories = directoryRows(current).map(d => ({ label: d.name, size: directorySize(d) }));
```

- CPU：`single` 以一个逻辑核为 100%；进程可超过 100%。`machine` 以整机为 100%。筛选线程时按所在进程、进程名、线程名或任一成员 TID 搜索；有名线程按**同一进程**的同名或常见数字后缀（如 `Worker_1`/`Worker_2`）合并。无名线程逐条保留。空闲判定：单核占用低于 0.1%，并且整机占用缺失或低于 0.05%；未知的单核占用不当作空闲。
- 内存：RSS、USS 与 private commit 是不同指标。跨进程相加的 RSS 可能重复计算共享页；求和只针对所见进程，不能把被拒绝/未采集进程当作 0。见 `sample.issues`、`process.issues`。没有成员或任一成员该值缺失，`groupUsage` 对应总值为 null。
- 磁盘：目录大小与磁盘卷占用不可混用。部分扫描以“≥”显示已知字节下界，不可访问时显示“—”；这里仅展示，不提供删除、压缩或清理操作。
- 历史：`chartSeries` 输出保留原始点的序列，需指定最大允许间隔。优先用 `trendSeries`：最近 1 小时/24 小时/7 天分别按 15/180/1200 秒分桶，每项度量取峰值、时间取最后一个实际样本；缺数用 null，间隔超过 2.5 个桶宽断线。图表端关闭 connectNulls/spanGaps。最新时间默认是最后一个样本；若要显示“截至现在”，显式传 `endMs:Date.now()`。不补零、不外推；跨不同采样 run 比单个进程时按 `pid + created_100ns` 区分生命周期。TID 单独不能作为长期进程/线程身份。
- CPU 首拍、未授权/未采集指标显示“—”。请求依据需要设置 `include_threads`、`include_disk`。空数组仅表示本次未返回记录；宿主应保留请求参数区分未采集与确实为空。查看线程/磁盘详情时再取；离开页面停止订阅。业务日志清理策略、配色、交互、持久化和鉴权由宿主各自管理。
- 将 `lib/index.mjs` 作为本地静态资产随前端一起发布或交给现有构建器；无需 CDN。不要把大把线程或完整历史每帧重新排序；只在采样、筛选/视图变化时计算。

## 开发和验收

在 `sdk/view/` 目录中：现有 TypeScript 编译器运行 `tsc -p tsconfig.json`，之后 `node --test index.test.mjs`；提供已构建 `lib/`，仅使用或运行验收不需装包。测试覆盖 warm-up、权限缺失、空闲阈值、同名池与 TID、独立分组、明确缺口、峰值聚合及部分目录统计。