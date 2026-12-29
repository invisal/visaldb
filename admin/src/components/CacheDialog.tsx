import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Dialog, Field, Input, Slider, toast } from "@visaldb/design";
import { useState } from "react";
import { ApiError, type Cache, changeSetting, getServer, type Load, messageOf } from "../api";
import { formatBytes } from "../catalog";

const MB = 2 ** 20;
const GB = 2 ** 30;

const NAMES: Record<Cache, string> = { memory: "memory cache", disk: "disk cache" };

/** The smallest that the slider goes to. The field takes less. */
const LEAST: Record<Cache, number> = { memory: 16 * MB, disk: 128 * MB };

/** Gives a cache of the server another size. It has it at once, and the server writes it into
 * its config. The slider is for about how much, and the field below it for exactly. */
export function CacheDialog({
  cache,
  capacity,
  most,
  onClosed,
}: {
  cache: Cache;
  /** What it has now, in bytes. */
  capacity: number;
  /** The largest that makes sense, in bytes. For the memory cache, what the computer has. */
  most?: number;
  onClosed: () => void;
}) {
  const [open, setOpen] = useState(true);
  const [size, setSize] = useState(() => sizeText(capacity));
  const queryClient = useQueryClient();
  // The same key as the panel of the server, which has asked already.
  const server = useQuery({ queryKey: ["server"], queryFn: getServer, staleTime: Infinity });
  // What the card of the load has, if the server can measure it.
  const memory = queryClient.getQueryData<Load | null>(["load"])?.memory.total;
  const limit = most ?? (cache === "memory" ? memory : undefined);
  const [steps] = useState(() => stepsTo(LEAST[cache], Math.max(limit ?? 8 * GB, capacity)));
  const [step, setStep] = useState(() => nearest(steps, capacity));

  const save = async (data: FormData): Promise<string | Record<string, string> | undefined> => {
    // As the config has it: `2 gb` is `2GB` there.
    const size = String(data.get("size") ?? "")
      .replace(/\s/g, "")
      .toUpperCase();
    try {
      await changeSetting(`${cache}_cache`, size);
    } catch (error) {
      // Beside the field if it is about the size. Else it is about the config, or the server.
      if (error instanceof ApiError && error.status === 400) {
        return { size: error.message };
      }
      return messageOf(error);
    }
    await queryClient.invalidateQueries({ queryKey: ["usage"] });
    toast(`The ${NAMES[cache]} is ${formatBytes(bytesOf(size) ?? 0)} now.`);
  };

  return (
    <Dialog.Root open={open} onOpenChange={setOpen} onClosed={onClosed} onAction={save}>
      <Dialog.Content>
        <Dialog.Title>Change the size of the {NAMES[cache]}</Dialog.Title>
        <Dialog.Body>
          <Slider
            aria-label="About how large"
            min={0}
            max={steps.length - 1}
            step={1}
            value={step}
            formatValue={(step) => formatBytes(steps[step] ?? 0)}
            onValueChange={(step) => {
              setStep(step);
              setSize(sizeText(steps[step] ?? capacity));
            }}
          />
          <Field.Root name="size">
            <Field.Label>Size</Field.Label>
            <Input
              value={size}
              pattern="\s*[0-9]+\s*[KkMmGgTt][Bb]\s*"
              autoComplete="off"
              required
              onChange={({ target }) => {
                setSize(target.value);
                const bytes = bytesOf(target.value);
                if (bytes !== null) {
                  setStep(nearest(steps, bytes));
                }
              }}
            />
            <Field.Description>
              Such as 512MB or 2GB.{" "}
              {limit !== undefined &&
                (cache === "memory"
                  ? `This computer has ${formatBytes(limit)} of memory. `
                  : `The disk has room for ${formatBytes(limit)}. `)}
              It changes at once, and nothing is disconnected. A smaller cache forgets what no
              longer fits, so reads are slower for a while.
            </Field.Description>
          </Field.Root>
          {server.data && <ConfigNote file={server.data.config_file} />}
        </Dialog.Body>
        <Dialog.Footer>
          <Dialog.Close>Cancel</Dialog.Close>
          <Dialog.Submit variant="primary">Change size</Dialog.Submit>
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog.Root>
  );
}

/** Says where a change is kept, below the fields of a dialog. */
export function ConfigNote({ file }: { file: string | null }) {
  return (
    <p className="text-text-muted">
      {file ? (
        <>
          The server writes this into its config,{" "}
          <span className="break-all font-mono text-[13px]">{file}</span>, so it is the same after a
          restart.
        </>
      ) : (
        "This server was started without a config file, so this is only until it stops."
      )}
    </p>
  );
}

/** Where the slider stops: 16 MB, 24 MB, 32 MB, 48 MB and so on, each about 1.5 times the one
 * before, so that small and large sizes are as easy to reach. */
function stepsTo(least: number, most: number): number[] {
  const steps: number[] = [];
  for (let size = 16 * MB; size <= most; size *= 2) {
    steps.push(size, size * 1.5);
  }
  const fitting = steps.filter((size) => size >= least && size <= most);
  return fitting.length > 0 ? fitting : [least];
}

/** The stop that is closest, as the slider shows it: 100 MB is closer to 96 MB than to 128 MB. */
function nearest(steps: number[], bytes: number): number {
  const distances = steps.map((step) => Math.abs(Math.log(step / Math.max(bytes, 1))));
  return distances.indexOf(Math.min(...distances));
}

/** What the field says, in bytes. `null` if the server would not take it. */
function bytesOf(text: string): number | null {
  const found = /^\s*([0-9]+)\s*([KMGT])B\s*$/i.exec(text);
  if (!found) {
    return null;
  }
  const [, number = "", unit = ""] = found;
  const bytes = Number(number) * 1024 ** ("KMGT".indexOf(unit.toUpperCase()) + 1);
  return bytes > 0 ? bytes : null;
}

/** As the config says a size: a whole number and a unit, such as `256MB`. */
export function sizeText(bytes: number): string {
  const units: [number, string][] = [
    [2 ** 40, "TB"],
    [GB, "GB"],
    [MB, "MB"],
  ];
  for (const [size, name] of units) {
    if (bytes >= size && bytes % size === 0) {
      return `${bytes / size}${name}`;
    }
  }
  return `${Math.max(1, Math.round(bytes / MB))}MB`;
}
