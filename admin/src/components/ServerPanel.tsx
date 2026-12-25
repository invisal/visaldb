import { ChevronDown16Regular, Cloud16Regular, HardDrive16Regular } from "@fluentui/react-icons";
import { useQuery } from "@tanstack/react-query";
import { type ReactNode, useId, useState } from "react";
import { type CacheUsage, getServer, getUsage, type ServerInfo } from "../api";
import { formatBytes } from "../catalog";
import { Loading } from "./Loading";
import { MiddleTruncate } from "./MiddleTruncate";

/** What the config of the server says: where the databases are, and how they are kept. It has
 * no frame of its own: the page puts it beside the list, with a line between. On a narrow
 * screen it is above the list instead, closed to one line until it is opened. */
// The config does not change while the server runs.
const useServer = () => useQuery({ queryKey: ["server"], queryFn: getServer, staleTime: Infinity });

export function ServerPanel() {
  const server = useServer();
  const [open, setOpen] = useState(false);
  const panel = useId();

  return (
    <div>
      <button
        type="button"
        className="flex w-full items-center gap-2 px-6 py-3 text-left focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-accent xl:hidden"
        aria-expanded={open}
        aria-controls={panel}
        onClick={() => setOpen(!open)}
      >
        <span className="font-medium">Server</span>
        {server.data && (
          <span className="min-w-0 truncate text-text-muted">{summary(server.data)}</span>
        )}
        <ChevronDown16Regular
          className={`ml-auto shrink-0 text-text-muted transition-transform ${open ? "rotate-180" : ""}`}
        />
      </button>
      <div
        id={panel}
        className={`${open ? "border-line border-t" : "hidden"} xl:block xl:border-t-0`}
      >
        <Body server={server} />
      </div>
    </div>
  );
}

/** What the closed panel says, such as `Files · 1 hour of history`. */
function summary(server: ServerInfo): string {
  const kind = server.storage.kind === "s3" ? "S3" : "Files";
  return `${kind} · ${formatDuration(server.retention_seconds)} of history`;
}

function Body({ server }: { server: ReturnType<typeof useServer> }) {
  return (
    <>
      {server.isPending ? (
        <Loading className="px-6 py-4" />
      ) : server.isError ? (
        <div className="p-4">
          <p className="text-danger-text">{server.error.message}</p>
        </div>
      ) : (
        <Details server={server.data} />
      )}
    </>
  );
}

function Details({ server }: { server: ServerInfo }) {
  const { storage } = server;
  return (
    <div className="flex flex-col divide-y divide-line">
      <Section title="Storage">
        {storage.kind === "s3" ? (
          <>
            <Row label="Kind">
              <span className="inline-flex items-baseline gap-1.5 [&>svg]:self-center">
                <Cloud16Regular /> S3
              </span>
            </Row>
            <Row label="Bucket" mono>
              {storage.bucket}
            </Row>
            {storage.prefix && (
              <Row label="Prefix" mono>
                {storage.prefix}
              </Row>
            )}
            {storage.endpoint && (
              <Row label="Endpoint" mono>
                <MiddleTruncate text={storage.endpoint} />
              </Row>
            )}
            {storage.region && (
              <Row label="Region" mono>
                {storage.region}
              </Row>
            )}
            <Row label="Local path" mono>
              <MiddleTruncate text={storage.local_path} />
            </Row>
          </>
        ) : (
          <>
            <Row label="Kind">
              <span className="inline-flex items-baseline gap-1.5 [&>svg]:self-center">
                <HardDrive16Regular /> Files
              </span>
            </Row>
            <Row label="Path" mono>
              <MiddleTruncate text={storage.path} />
            </Row>
          </>
        )}
      </Section>
      <UsageSection />
      <Section title="History">
        <Row label="Retention">{formatDuration(server.retention_seconds)}</Row>
        <Row label="Flush interval">{formatDuration(storage.flush.interval_seconds)}</Row>
        <Row label="Flush size">{formatBytes(storage.flush.size_bytes)}</Row>
      </Section>
      <Section title="Connections">
        <Row label="PostgreSQL" mono>
          {server.listen}
        </Row>
        <Row label="TLS">{server.tls ? "On" : "Off"}</Row>
        <Row label="Login">{server.users ? "Required" : "None"}</Row>
        <Row label="Version" mono>
          {server.version}
        </Row>
      </Section>
    </div>
  );
}

/** Below this, the disk is shown as a problem: when it is full, no commit works. */
const LEAST_FREE = 0.1;

function UsageSection() {
  const usage = useQuery({ queryKey: ["usage"], queryFn: getUsage, refetchInterval: 5000 });
  if (!usage.data) {
    return usage.isError ? (
      <Section title="Usage">
        <p className="text-danger-text">{usage.error.message}</p>
      </Section>
    ) : null;
  }
  const { memory_cache, disk_cache, disk } = usage.data;
  return (
    <Section title="Usage">
      <CacheRow label="Memory cache" usage={memory_cache} />
      {disk_cache && <CacheRow label="Disk cache" usage={disk_cache} />}
      {disk && (
        <Row label="Free disk space">
          <span className={disk.free < disk.total * LEAST_FREE ? "text-danger-text" : ""}>
            {formatBytes(disk.free)} of {formatBytes(disk.total)}
          </span>
        </Row>
      )}
    </Section>
  );
}

function CacheRow({ label, usage }: { label: string; usage: CacheUsage }) {
  const reads = usage.hits + usage.misses;
  return (
    <Row label={label}>
      <span className="flex flex-col tabular-nums">
        <span>
          {formatBytes(usage.bytes)} of {formatBytes(usage.capacity)}
        </span>
        {reads > 0 && (
          <span className="text-text-muted">
            {/* Rounded down, so that 100% means every one. */}
            {Math.floor((usage.hits / reads) * 1000) / 10}% of reads found
          </span>
        )}
      </span>
    </Row>
  );
}

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="px-6 py-4">
      <div className="mb-2 font-medium">{title}</div>
      <dl className="flex flex-col gap-1.5">{children}</dl>
    </section>
  );
}

function Row({ label, mono, children }: { label: string; mono?: boolean; children: ReactNode }) {
  return (
    <div className="flex items-baseline justify-between gap-4">
      <dt className="shrink-0 text-text-muted">{label}</dt>
      <dd className={`flex min-w-0 justify-end text-right ${mono ? "font-mono" : ""}`}>
        {children}
      </dd>
    </div>
  );
}

/** Such as `7 days`, `10 seconds` or `500 ms`, as the config would say it. */
export function formatDuration(seconds: number): string {
  if (seconds < 1) {
    return `${Math.round(seconds * 1000)} ms`;
  }
  const units: [number, string][] = [
    [86_400, "day"],
    [3_600, "hour"],
    [60, "minute"],
    [1, "second"],
  ];
  for (const [size, name] of units) {
    if (seconds >= size && seconds % size === 0) {
      const count = seconds / size;
      return `${count} ${name}${count === 1 ? "" : "s"}`;
    }
  }
  return `${seconds} seconds`;
}
