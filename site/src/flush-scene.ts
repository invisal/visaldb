/*
 * What the worker and the truck are doing. Blue boxes are writes on their way to
 * storage, and red ones are data fetched back for the databases. It follows the
 * real status: nothing moves unless something was written, flushed or fetched.
 */

/** What the backend reports. Times are in milliseconds since 1970. */
export type FlushStatus = {
  stashBytes: number;
  /** When the stash was last sent to storage. */
  lastFlush: number;
  /** A running count of fetches from storage. */
  fetches: number;
  /** The last write or fetch. */
  lastActive: number;
};

export const stashBoxes = 9;
const boxBytes = 57 * 1024;
const redBoxes = 9;
/** Databases usually read more than they write, so red is carried in stacks. */
const redStack = 3;
const idleAfter = 60_000;

export const tossTime = 350;
export const hopTime = 550;
/** Between one red box and the next, on and off the truck. */
export const redGap = 130;
export const driveTime = 4000;
const walkTime = 900;
const loadTime = 1200;

type Doing<Mode> = { mode: Mode; since: number };
export type Scene = {
  seen: number;
  lastFlush: number;
  fetches: number;
  flushing: boolean;
  /** Red boxes the truck should bring back. */
  requested: number;
  /** Blue boxes brought since the last flush. */
  delivered: number;
  /** When each box on the ground lands, for the stash and the fetched pile. */
  stash: number[];
  pile: number[];
  worker: Doing<"wait" | "go" | "toss" | "return" | "store" | "stroll" | "sit" | "jump"> & {
    blue: number;
    red: number;
  };
  truck: Doing<"parked" | "loading" | "out" | "unloading" | "picking" | "home" | "dropping"> & {
    blue: number;
    red: number;
  };
};

/** At least one box if there is anything at all. */
const boxesFor = (bytes: number) => Math.min(stashBoxes, Math.ceil(bytes / boxBytes));

export const isIdle = (status: FlushStatus, now: number) =>
  status.stashBytes === 0 && now - status.lastActive >= idleAfter;

/** How far the worker is from the databases (0) to the stash (1). */
export function workerPlace({ worker }: Scene, now: number) {
  const walked = Math.min(1, (now - worker.since) / walkTime);
  switch (worker.mode) {
    case "wait":
    case "store":
      return 0;
    case "go":
    case "stroll":
      return walked;
    case "return":
      return 1 - walked;
    default:
      return 1;
  }
}

/** Straight to the current state, as when the page has just opened. */
export function settle(status: FlushStatus, now: number): Scene {
  const boxes = boxesFor(status.stashBytes);
  return {
    seen: now,
    lastFlush: status.lastFlush,
    fetches: status.fetches,
    flushing: false,
    requested: 0,
    delivered: boxes,
    stash: Array(boxes).fill(0),
    pile: [],
    worker: { mode: isIdle(status, now) ? "sit" : "wait", since: now, blue: 0, red: 0 },
    truck: { mode: "parked", since: now, blue: 0, red: 0 },
  };
}

export function advance(scene: Scene, status: FlushStatus, now: number): Scene {
  // The tab was in the background, so there is nothing to catch up on.
  if (now - scene.seen > 5000 || now < scene.seen) return settle(status, now);

  const next = { ...scene, seen: now };
  const target = boxesFor(status.stashBytes);
  if (status.lastFlush !== scene.lastFlush) {
    next.lastFlush = status.lastFlush;
    next.flushing = true;
    next.delivered = 0;
  } else if (target < scene.delivered) {
    next.delivered = target;
    next.stash = scene.stash.slice(0, target);
  }
  if (status.fetches !== scene.fetches) {
    const more = Math.max(0, status.fetches - scene.fetches);
    next.fetches = status.fetches;
    next.requested = Math.min(redBoxes, scene.requested + more);
  }

  const { worker, truck } = next;
  const work = (mode: Scene["worker"]["mode"], blue = 0, red = 0) => {
    next.worker = { mode, since: now, blue, red };
  };
  const drive = (mode: Scene["truck"]["mode"], blue = truck.blue, red = truck.red) => {
    next.truck = { mode, since: now, blue, red };
  };
  const working = now - worker.since;
  const driving = now - truck.since;
  const landed = (boxes: number[]) => boxes.every((landing) => landing <= now);
  const wanted = !next.flushing && next.delivered < target && next.stash.length < stashBoxes;
  const fetched = next.pile.length > 0 && landed(next.pile);

  /** Never walk home empty-handed if there is something to bring. */
  const goHome = () => {
    const red = fetched ? Math.min(redStack, next.pile.length) : 0;
    next.pile = next.pile.slice(0, next.pile.length - red);
    work("return", 0, red);
  };

  switch (worker.mode) {
    case "wait":
      if (wanted) work("go", 1);
      else if (fetched) work("go");
      else if (
        isIdle(status, now) &&
        !next.stash.length &&
        !next.pile.length &&
        !next.requested &&
        truck.mode === "parked"
      )
        work("stroll");
      break;
    case "go":
      if (working < walkTime) break;
      if (worker.blue) {
        next.stash = [...next.stash, now + tossTime];
        if (!next.flushing) next.delivered++;
        work("toss");
      } else goHome();
      break;
    case "toss":
      if (working >= 200) goHome();
      break;
    case "return":
      if (working >= walkTime) work(worker.red ? "store" : "wait", 0, worker.red);
      break;
    case "store":
      if (working >= tossTime) work("wait");
      break;
    case "stroll":
      if (working >= walkTime) work("sit");
      break;
    case "sit":
      if (wanted || next.requested || truck.mode !== "parked") work("jump");
      break;
    case "jump":
      if (working >= 400) goHome();
      break;
  }

  const carrying = next.worker.mode === "go" && next.worker.blue > 0;
  switch (truck.mode) {
    case "parked":
      if (next.flushing) {
        // A box on its way still makes this load.
        if (carrying || !landed(next.stash)) break;
        next.flushing = false;
        if (next.stash.length) {
          drive("loading", next.stash.length, 0);
          next.stash = [];
          break;
        }
      }
      if (next.requested) drive("out", 0, 0);
      break;
    case "loading":
      if (driving >= loadTime) drive("out");
      break;
    case "out":
      if (driving >= driveTime) drive("unloading");
      break;
    case "unloading":
      if (truck.blue && driving < truck.blue * 250 + hopTime) break;
      drive(next.requested ? "picking" : "home", 0, next.requested);
      next.requested = 0;
      break;
    case "picking":
      if (driving >= truck.red * redGap + hopTime) drive("home");
      break;
    case "home":
      if (driving < driveTime) break;
      if (!truck.red) drive("parked");
      else if (!next.pile.length) {
        drive("dropping");
        next.pile = Array.from({ length: truck.red }, (_, i) => now + i * redGap + hopTime);
      }
      break;
    case "dropping":
      if (driving >= truck.red * redGap + hopTime) drive("parked", 0, 0);
      break;
  }
  return next;
}
