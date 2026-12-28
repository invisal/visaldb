import { useEffect, useState } from "react";
import type { FlushStatus } from "./flush-scene";
import { PixelBanner } from "./pixel-banner";

/** Seconds between each kind of event of a made-up server, which is busy forever. */
const every = { write: 7, fetch: 1.5, flush: 45 };

/** The scene of the flush, for the landing page. In the admin pages it follows the real server. */
export function FlushDemo() {
  const [status, setStatus] = useState<FlushStatus>(() => ({
    stashBytes: 238 * 1024,
    lastFlush: Date.now(),
    fetches: 0,
    lastActive: Date.now(),
  }));

  useEffect(() => {
    const timers = [
      setInterval(
        () =>
          setStatus((status) => ({
            ...status,
            stashBytes: status.stashBytes + (45 + Math.round(Math.random() * 20)) * 1024,
            lastActive: Date.now(),
          })),
        every.write * 1000,
      ),
      setInterval(
        () =>
          setStatus((status) => ({
            ...status,
            fetches: status.fetches + 1,
            lastActive: Date.now(),
          })),
        every.fetch * 1000,
      ),
      setInterval(
        () => setStatus((status) => ({ ...status, stashBytes: 0, lastFlush: Date.now() })),
        every.flush * 1000,
      ),
    ];
    return () => timers.forEach(clearInterval);
  }, []);

  return <PixelBanner status={status} />;
}
