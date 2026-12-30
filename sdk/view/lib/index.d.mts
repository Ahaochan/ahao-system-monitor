/** Presentation primitives for monitor protocol v2. No timers, transport, DOM or storage. */
export type Metric = number | null;
export interface HostSample {
    issues: string[];
    cpu_percent: Metric;
    memory_total_bytes: Metric;
    memory_available_bytes: Metric;
}
export interface ThreadSample {
    issues: string[];
    created_100ns: string | null;
    tid: number;
    name: string | null;
    cpu_single_percent: Metric;
    cpu_machine_percent: Metric;
    cpu_time_ms: Metric;
}
export interface ProcessSample {
    pid: number;
    ppid: number | null;
    cpu_time_ms: Metric;
    name: string | null;
    groups: string[];
    created_100ns: string | null;
    cpu_single_percent: Metric;
    cpu_machine_percent: Metric;
    rss_bytes: Metric;
    uss_bytes: Metric;
    private_commit_bytes: Metric;
    threads: ThreadSample[];
    issues: string[];
}
export type DirectoryStatus = 'scanning' | 'ready' | 'partial' | 'error';
export interface DirectorySample {
    name: string;
    path: string;
    status: DirectoryStatus;
    scanning: boolean;
    scanned_at_ms: Metric;
    bytes: Metric;
    files: Metric;
    partial: boolean;
    volume_total_bytes: Metric;
    volume_available_bytes: Metric;
    issues: string[];
}
export interface Sample {
    timestamp_ms: number;
    logical_cores: Metric;
    host: HostSample;
    processes: ProcessSample[];
    directories: DirectorySample[];
    issues: string[];
}
/** Accepts only a v2 sample success envelope, never silently turns a failure into an empty screen. */
export declare function decodeSample(wire: unknown): Sample;
export declare function normalizeSample(raw: unknown): Sample;
export type CpuBasis = 'single' | 'machine';
export interface RowFilter {
    group?: string;
    search?: string;
    cpuBasis?: CpuBasis;
}
export interface ProcessOptions extends RowFilter {
    sort?: 'cpu' | 'rss' | 'uss' | 'pid';
}
export declare function processRows(s: Sample, o?: ProcessOptions): ProcessSample[];
export interface ThreadOptions extends RowFilter {
    mergeSameName?: boolean;
    hideIdle?: boolean;
    idleThreshold?: number;
    idleMachineThreshold?: number;
    /** Request context from the host; an empty v1 thread array does not prove collection. */
    threadsCollected?: boolean;
}
export interface ThreadRow {
    key: string;
    pid: number;
    processName: string | null;
    name: string | null;
    tids: number[];
    members: ThreadSample[];
    cpuPercent: Metric;
    cpuSinglePercent: Metric;
    cpuMachinePercent: Metric;
    cpuTimeMs: Metric;
}
/** Same-name grouping never crosses processes. Unknown names are deliberately not grouped. */
export declare function threadSummary(s: Sample, o?: ThreadOptions): {
    rows: ThreadRow[];
    totalCount: number;
    hiddenIdleCount: number;
    scopeComplete: boolean;
};
export declare function threadRows(s: Sample, o?: ThreadOptions): ThreadRow[];
export declare function directoryRows(s: Sample): DirectorySample[];
export declare function formatPercent(value: Metric, digits?: number): string;
export declare function formatBytes(value: Metric): string;
export declare function directorySize(d: Pick<DirectorySample, 'bytes' | 'partial'>): string;
export declare function hostUsedMemory(s: Sample): Metric;
/** Scope completeness describes member coverage, not availability of every metric.
 * Counts are observed; partial scopes do not expose deceptively complete totals. */
export declare function groupUsage(s: Sample, group: string): {
    processCount: number;
    scopeComplete: boolean;
    cpuSinglePercent: Metric;
    cpuMachinePercent: Metric;
    summedRssBytes: Metric;
    summedUssBytes: Metric;
};
export declare const RANGE_MS: Readonly<{
    '1h': 3600000;
    '24h': 86400000;
    '7d': 604800000;
}>;
export interface SeriesOptions {
    range: keyof typeof RANGE_MS;
    maxGapMs: number;
    endMs?: number;
    value: (s: Sample) => Metric;
    /** Host-owned acquisition metadata: false means the metric was not requested in this frame.
     * Do not omit attempted-but-missing measurements: return null from value for those. */
    isCollected?: (s: Sample) => boolean;
}
export interface Point {
    x: number;
    y: Metric;
}
/** Unsorted samples accepted; last collected duplicate timestamp wins. Long gaps get a null break, never a fabricated value. */
export declare function chartSeries(samples: readonly Sample[], o: SeriesOptions): Point[];
export declare const STEP_MS: Readonly<{
    '1h': 15000;
    '24h': 180000;
    '7d': 1200000;
}>;
export interface TrendOptions extends Omit<SeriesOptions, 'maxGapMs'> {
    /** Actual expected measurement cadence, independent of chart bucket size.
     * Defaults to bucket size to preserve the original gap threshold. */
    sampleIntervalMs?: number;
}
/** Peak-preserving downsampling. Each contiguous, non-null bucket uses its latest actual timestamp.
 * Actual missing measurements and gaps remain line breaks; consecutive nulls collapse to their boundaries.
 * An explicitly supplied cadence defines gaps greater than 2.5 times that cadence, not the bucket size. */
export declare function trendSeries(samples: readonly Sample[], o: TrendOptions): Point[];
