import { useQuery } from "@tanstack/react-query";
import { Button } from "@visaldb/design";
import { type ReactNode, useState } from "react";
import { type Cache, type CacheUsage, getServer, getUsage } from "../api";
import { formatBytes } from "../catalog";
import { CacheDialog } from "./CacheDialog";
import { FlushDialog } from "./FlushDialog";
import { formatDuration } from "./ServerPanel";

/** What can be tuned: how large the caches are, and how often the log is written out. Nothing
 * until the server has said both. */
export function SettingsPanel() {
  // The same keys as the panel of the server, which asks for them too.
  const server = useQuery({ queryKey: ["server"], queryFn: getServer, staleTime: Infinity });
  const usage = useQuery({ queryKey: ["usage"], queryFn: getUsage, refetchInterval: 5000 });
  const [resizing, setResizing] = useState<Cache | "flush" | null>(null);
  if (!server.data || !usage.data) {
    return null;
  }
  const { flush } = server.data.storage;
  const { memory_cache, disk_cache, disk } = usage.data;
  return (
    <div className="overflow-hidden rounded-lg border border-line-strong shadow-xs">
      <div className="border-line border-b px-4 py-2 font-medium">Settings</div>
      <dl className="flex flex-col divide-line max-sm:divide-y sm:flex-row sm:divide-x">
        <CacheSetting
          label="Memory cache"
          usage={memory_cache}
          onChange={() => setResizing("memory")}
        />
        {disk_cache && (
          <CacheSetting
            label="Disk cache"
            usage={disk_cache}
            onChange={() => setResizing("disk")}
          />
        )}
        <Setting
          label="Flush interval"
          value={formatDuration(flush.interval_seconds)}
          note={`Or once ${formatBytes(flush.size_bytes)} wait`}
        >
          <Button
            size="sm"
            aria-label="Change the flush interval"
            onClick={() => setResizing("flush")}
          >
            Change
          </Button>
        </Setting>
      </dl>
      {resizing === "memory" && (
        <CacheDialog
          cache="memory"
          capacity={memory_cache.capacity}
          onClosed={() => setResizing(null)}
        />
      )}
      {resizing === "disk" && disk_cache && (
        <CacheDialog
          cache="disk"
          capacity={disk_cache.capacity}
          // What the server allows: the local log is on the same disk.
          most={disk ? disk.free + disk_cache.bytes : undefined}
          onClosed={() => setResizing(null)}
        />
      )}
      {resizing === "flush" && (
        <FlushDialog
          seconds={flush.interval_seconds}
          isS3={server.data.storage.kind === "s3"}
          onClosed={() => setResizing(null)}
        />
      )}
    </div>
  );
}

function CacheSetting({
  label,
  usage,
  onChange,
}: {
  label: string;
  usage: CacheUsage;
  onChange: () => void;
}) {
  const reads = usage.hits + usage.misses;
  // Rounded down, so that 100% means every one.
  const found = reads > 0 ? `${Math.floor((usage.hits / reads) * 1000) / 10}% of reads found` : "";
  return (
    <Setting
      label={label}
      value={formatBytes(usage.capacity)}
      note={[`${formatBytes(usage.bytes)} used`, found].filter(Boolean).join(" · ")}
    >
      <Button
        size="sm"
        aria-label={`Change the size of the ${label.toLowerCase()}`}
        onClick={onChange}
      >
        Change
      </Button>
    </Setting>
  );
}

function Setting({
  label,
  value,
  note,
  children,
}: {
  label: string;
  value: string;
  note: string;
  children: ReactNode;
}) {
  return (
    <div className="flex min-w-0 flex-1 flex-col gap-0.5 px-4 py-3">
      <dt className="text-text-muted">{label}</dt>
      <dd className="flex flex-1 flex-col gap-0.5">
        <span className="font-medium text-lg tabular-nums">{value}</span>
        <span className="text-text-muted tabular-nums">{note}</span>
        <span className="mt-auto flex min-h-8 items-end pt-2">{children}</span>
      </dd>
    </div>
  );
}
