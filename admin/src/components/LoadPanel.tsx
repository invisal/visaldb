import { Ram16Regular, TableLightning16Regular, TopSpeed16Regular } from "@fluentui/react-icons";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  Button,
  DotChart,
  DotChartKey,
  type StackedDotPoint,
  Tab,
  TabList,
  TabPanel,
  Tabs,
} from "@visaldb/design";
import { type ReactNode, useState } from "react";
import { type CacheUsage, getLoad, getServer, getUsage, type Load, type LoadMinute } from "../api";
import { formatBytes } from "../catalog";
import { CacheDialog } from "./CacheDialog";
import { Notice } from "./Notice";
import { Segmented } from "./Segmented";

const MINUTE = 60_000;
const DAY = 24 * 60;

const RANGES = [
  { value: "60", label: "1 hour" },
  { value: String(DAY), label: "24 hours" },
] as const;

const SERIES = ["VisalDB", "Other programs"] as const;

const clock = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
const formatTime = (time: number) => clock.format(time);
const formatPercent = (value: number) =>
  `${value > 0 && value < 10 ? value.toFixed(1) : Math.round(value)}%`;

/** The last day once, and then only the minutes that are new. */
function useLoad() {
  const queryClient = useQueryClient();
  return useQuery({
    queryKey: ["load"],
    queryFn: async () => {
      const before = queryClient.getQueryData<Load | null>(["load"])?.minutes ?? [];
      // The last one can have changed.
      const since = before.at(-1)?.[0] ?? 0;
      const load = await getLoad(since);
      const kept = before.filter(([time]) => time < since);
      return load && { ...load, minutes: [...kept, ...load.minutes].slice(-DAY) };
    },
    refetchInterval: 5000,
  });
}

/** Every minute of the range, as the chart places points by their order. Those before the server
 * started, or while the computer slept, are empty. */
function fill(minutes: LoadMinute[], count: number) {
  const known = new Map(minutes.map((minute) => [minute[0], minute]));
  const end = minutes.at(-1)?.[0] ?? Math.floor(Date.now() / MINUTE) * MINUTE;
  return Array.from({ length: count }, (_, i): LoadMinute => {
    const time = end - (count - 1 - i) * MINUTE;
    return known.get(time) ?? [time, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
  });
}

/** The memory, the CPU and what the queries did over time. Nothing where the server cannot
 * measure them. */
export function LoadPanel() {
  const load = useLoad();
  const [range, setRange] = useState<(typeof RANGES)[number]["value"]>("60");
  if (!load.data) {
    return null;
  }
  const minutes = fill(load.data.minutes, Number(range));
  return (
    <div className="overflow-hidden rounded-lg border border-line-strong shadow-xs">
      <Tabs defaultValue="memory" className="flex-none">
        <TabList
          aria-label="Load"
          trailing={
            <Segmented
              label="Range"
              options={RANGES}
              value={range}
              onChange={setRange}
              className="ml-auto"
            />
          }
        >
          <Tab value="memory" icon={<Ram16Regular />} label="Memory" />
          <Tab value="cpu" icon={<TopSpeed16Regular />} label="CPU" />
          <Tab value="activity" icon={<TableLightning16Regular />} label="Activity" />
        </TabList>
        <TabPanel value="memory">
          <Memory load={load.data} minutes={minutes} />
        </TabPanel>
        <TabPanel value="cpu">
          <Cpu load={load.data} minutes={minutes} />
        </TabPanel>
        <TabPanel value="activity">
          <Activity load={load.data} minutes={minutes} />
        </TabPanel>
      </Tabs>
    </div>
  );
}

type Props = { load: Load; minutes: LoadMinute[] };

function Cpu({ load, minutes }: Props) {
  const points = minutes.map(
    ([time, own, other]): StackedDotPoint => ({ time, values: [own, other] }),
  );
  const peak = Math.max(...minutes.map(([, own, other]) => own + other));
  return (
    <>
      <Chart>
        <DotChart
          label="CPU used, in percent of all cores"
          series={SERIES}
          points={points}
          max={100}
          formatValue={formatPercent}
          formatTime={formatTime}
          className="h-full"
        />
      </Chart>
      <Facts
        facts={[
          ["VisalDB", formatPercent(load.cpu.own)],
          ["Other", formatPercent(load.cpu.other)],
          ["Peak", formatPercent(peak)],
        ]}
      >
        <DotChartKey series={SERIES} />
      </Facts>
    </>
  );
}

function Memory({ load, minutes }: Props) {
  const [resizing, setResizing] = useState(false);
  // The same key as the panel of the server, which asks for it too.
  const cache = useQuery({ queryKey: ["usage"], queryFn: getUsage }).data?.memory_cache;
  const points = minutes.map(
    ([time, , , own, other]): StackedDotPoint => ({ time, values: [own, other] }),
  );
  const peak = Math.max(...points.map(({ values }) => values[0] + values[1]));
  return (
    <>
      <Chart>
        <DotChart
          label="Memory used, of all that the computer has"
          series={SERIES}
          points={points}
          max={load.memory.total}
          formatValue={formatBytes}
          formatTime={formatTime}
          className="h-full"
        />
      </Chart>
      <Facts
        facts={[
          ["VisalDB", formatBytes(load.memory.own)],
          ["Other", formatBytes(load.memory.other)],
          ["Peak", formatBytes(peak)],
        ]}
      >
        <DotChartKey series={SERIES} />
      </Facts>
      {cache && isTooSmall(cache, load.minutes) && (
        <div className="px-4 pb-3">
          <Notice
            kind="warning"
            title="The cache is full, and many reads do not find their data in it"
          >
            If this computer has memory to spare, a larger memory cache, now{" "}
            {formatBytes(cache.capacity)}, may make queries faster.
            <div className="mt-1.5">
              <Button size="sm" onClick={() => setResizing(true)}>
                Change size
              </Button>
            </div>
          </Notice>
        </div>
      )}
      {cache && resizing && (
        <CacheDialog cache="memory" capacity={cache.capacity} onClosed={() => setResizing(false)} />
      )}
    </>
  );
}

/** In the last hour, so that filling it after a start does not count for long. */
function isTooSmall(cache: CacheUsage, minutes: LoadMinute[]) {
  const hour = fill(minutes, 60);
  const sum = (of: (minute: LoadMinute) => number) =>
    hour.reduce((total, minute) => total + of(minute), 0);
  const misses = sum((minute) => minute[6]);
  const reads = sum((minute) => minute[5]) + misses;
  return cache.bytes > cache.capacity * 0.95 && reads > 10_000 && misses > reads * 0.1;
}

const ROWS = ["Rows read", "Rows written"] as const;

const compact = new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 });
const formatCount = (value: number) => compact.format(value);

/** 100, 200, 500, 1000 and so on. */
function niceCount(value: number) {
  let max = 100;
  while (max < value) {
    max *= String(max).startsWith("2") ? 2.5 : 2;
  }
  return max;
}

function Activity({ load, minutes }: Props) {
  // The same key as the panel of the server, which asks for it too.
  const server = useQuery({ queryKey: ["server"], queryFn: getServer, staleTime: Infinity });
  const points = minutes.map(
    (minute): StackedDotPoint => ({ time: minute[0], values: [minute[8], minute[9]] }),
  );
  // The one before, as this minute is not over.
  const last = fill(load.minutes, 2)[0];
  const [, , , , , , , queries = 0, read = 0, written = 0, diskMisses = 0] = last ?? [];
  const perQuery = queries > 0 ? Math.round(read / queries) : 0;
  return (
    <>
      <Chart>
        <DotChart
          label="Rows read and written in each minute"
          series={ROWS}
          points={points}
          max={niceCount(Math.max(...points.map(({ values }) => values[0] + values[1])))}
          formatValue={formatCount}
          formatTime={formatTime}
          className="h-full"
        />
      </Chart>
      <Facts
        facts={[
          ["Last minute", plural(queries, "query", "queries")],
          ["Read", plural(read, "row", "rows")],
          ["Written", plural(written, "row", "rows")],
          ["Read per query", plural(perQuery, "row", "rows")],
          ...(server.data?.storage.kind === "s3"
            ? [["Not in the disk cache", plural(diskMisses, "read", "reads")] as [string, string]]
            : []),
        ]}
      >
        <DotChartKey series={ROWS} />
      </Facts>
    </>
  );
}

const plural = (count: number, one: string, many: string) =>
  `${formatCount(count)} ${count === 1 ? one : many}`;

function Chart({ children }: { children: ReactNode }) {
  return <div className="h-44 px-4 pt-4 pb-2">{children}</div>;
}

/** The numbers below a chart. What does not fit goes to the next line. */
function Facts({ facts, children }: { facts: [string, string][]; children: ReactNode }) {
  return (
    <div className="flex flex-wrap items-center gap-x-6 gap-y-1 border-line border-t px-4 py-2">
      <dl className="flex flex-wrap gap-x-6 gap-y-1">
        {facts.map(([name, value]) => (
          <div key={name} className="flex gap-1.5">
            <dt className="text-text-muted">{name}</dt>
            <dd className="font-medium tabular-nums">{value}</dd>
          </div>
        ))}
      </dl>
      <div className="ml-auto">{children}</div>
    </div>
  );
}
