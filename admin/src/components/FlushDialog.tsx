import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Dialog, Field, Input, Slider, toast } from "@visaldb/design";
import { useState } from "react";
import { ApiError, changeSetting, getServer, messageOf } from "../api";
import { SettingNote } from "./CacheDialog";
import { formatDuration } from "./ServerPanel";

/** Where the slider stops, in seconds. The field takes any other. */
const STEPS = [1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 900, 1800, 3600];

const UNITS: [string, number][] = [
  ["d", 86_400],
  ["h", 3_600],
  ["m", 60],
  ["s", 1],
];

/** Changes how often the log of a database is written out. The server has it at once, for every
 * database, and keeps it in its settings file. */
export function FlushDialog({
  seconds,
  isS3,
  onClosed,
}: {
  /** What it is now. */
  seconds: number;
  isS3: boolean;
  onClosed: () => void;
}) {
  const [open, setOpen] = useState(true);
  const [text, setText] = useState(() => intervalText(seconds));
  const [step, setStep] = useState(() => nearest(seconds));
  const queryClient = useQueryClient();
  const server = useQuery({ queryKey: ["server"], queryFn: getServer, staleTime: Infinity });

  const save = async (data: FormData): Promise<string | Record<string, string> | undefined> => {
    // As the config has it: `30 S` is `30s` there.
    const interval = String(data.get("interval") ?? "")
      .replace(/\s/g, "")
      .toLowerCase();
    try {
      await changeSetting("flush_interval", interval);
    } catch (error) {
      if (error instanceof ApiError && error.status === 400) {
        return { interval: error.message };
      }
      return messageOf(error);
    }
    // The answer about the server is kept, as nothing else in it changes.
    await queryClient.invalidateQueries({ queryKey: ["server"] });
    toast(`The flush interval is ${formatDuration(secondsOf(interval) ?? 0)} now.`);
  };

  return (
    <Dialog.Root open={open} onOpenChange={setOpen} onClosed={onClosed} onAction={save}>
      <Dialog.Content>
        <Dialog.Title>Change the flush interval</Dialog.Title>
        <Dialog.Body>
          <Slider
            aria-label="About how long"
            min={0}
            max={STEPS.length - 1}
            step={1}
            value={step}
            formatValue={(step) => formatDuration(STEPS[step] ?? 0)}
            onValueChange={(step) => {
              setStep(step);
              setText(intervalText(STEPS[step] ?? seconds));
            }}
          />
          <Field.Root name="interval">
            <Field.Label>Interval</Field.Label>
            <Input
              value={text}
              pattern="\s*[0-9]+\s*[SsMmHhDd]\s*"
              autoComplete="off"
              required
              onChange={({ target }) => {
                setText(target.value);
                const seconds = secondsOf(target.value);
                if (seconds !== null) {
                  setStep(nearest(seconds));
                }
              }}
            />
            <Field.Description>
              Such as 10s or 5m. A commit is safe once it is in the log on this computer, whatever
              the interval is. After this long, the log goes {isS3 ? "to S3" : "into a segment"},
              and only then can a database go back to that time.
              {isS3 && " What is not in S3 yet is lost if this disk is."} It changes at once, for
              every database.
            </Field.Description>
          </Field.Root>
          {server.data && (
            <SettingNote
              server={server.data}
              setting="flush_interval"
              format={formatDuration}
              onReset={async () => {
                await queryClient.invalidateQueries({ queryKey: ["server"] });
                toast("The flush interval is as the config says again.");
                setOpen(false);
              }}
            />
          )}
        </Dialog.Body>
        <Dialog.Footer>
          <Dialog.Close>Cancel</Dialog.Close>
          <Dialog.Submit variant="primary">Change interval</Dialog.Submit>
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog.Root>
  );
}

/** The stop that is closest, as the slider shows it. */
function nearest(seconds: number): number {
  const distances = STEPS.map((step) => Math.abs(Math.log(step / Math.max(seconds, 1))));
  return distances.indexOf(Math.min(...distances));
}

/** What the field says, in seconds. `null` if the server would not take it. */
function secondsOf(text: string): number | null {
  const [, number = "", unit = ""] = /^\s*([0-9]+)\s*([smhd])\s*$/i.exec(text) ?? [];
  const size = UNITS.find(([name]) => name === unit.toLowerCase())?.[1] ?? 0;
  return Number(number) * size || null;
}

/** As the config says an interval: a whole number and a unit, such as `10s`. */
function intervalText(seconds: number): string {
  const whole = Math.max(1, Math.round(seconds));
  const [name, size] = UNITS.find(([, size]) => whole % size === 0) ?? ["s", 1];
  return `${whole / size}${name}`;
}
