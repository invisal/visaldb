import { useEffect, useRef } from "react";
import {
  advance,
  driveTime,
  type FlushStatus,
  hopTime,
  isIdle,
  redGap,
  type Scene,
  settle,
  tossTime,
  workerPlace,
} from "./flush-scene";

/*
 * The flush story as a tiny side-scroller. Drawn on a small canvas and scaled
 * up, so everything lands on the same pixel grid. Light is day, dark is night.
 */
const ground = 58;

const day = {
  farHill: "#eff3f8",
  nearHill: "#e4eaf2",
  cloud: "#e6ecf4",
  light: "#f6cf6b",
  line: "#5d6878",
  road: "#c3ccd8",
  dash: "#f4f7fa",
  soil: "#eaeff5",
  speck: "#d5dde7",
  leaf: "#a9bccb",
  leafDark: "#8fa5b7",
  trunk: "#8b8480",
  metal: "#dbe2eb",
  metalLight: "#f7f9fc",
  metalDark: "#a9b5c4",
  hollow: "#7d8a9b",
  box: "#2b7de0",
  boxLight: "#7db4f5",
  boxDark: "#1a5cb0",
  red: "#dd5148",
  redLight: "#f59d93",
  redDark: "#ab352f",
  hat: "#f0b13c",
  skin: "#d9a07c",
  shirt: "#5b6b80",
  legs: "#364152",
  ink: "#28313e",
};
const night: typeof day = {
  farHill: "#1e242d",
  nearHill: "#242b36",
  cloud: "#262e39",
  light: "#dfe6ef",
  line: "#8a96a6",
  road: "#353e4b",
  dash: "#667384",
  soil: "#14181f",
  speck: "#232a34",
  leaf: "#34434f",
  leafDark: "#2a3742",
  trunk: "#4a4644",
  metal: "#4a5564",
  metalLight: "#667384",
  metalDark: "#343d4a",
  hollow: "#12161c",
  box: "#4b9cf5",
  boxLight: "#a3cffc",
  boxDark: "#2c70c0",
  red: "#ea655b",
  redLight: "#fbb0a7",
  redDark: "#b4423b",
  hat: "#f0b13c",
  skin: "#c98f6c",
  shirt: "#8292a8",
  legs: "#5a687b",
  ink: "#0f1319",
};
type Color = keyof typeof day;

const letters: Record<string, Color> = {
  y: "hat",
  s: "skin",
  v: "shirt",
  p: "legs",
  k: "ink",
};
const body = [
  "..yyyy..",
  ".yyyyyyy",
  "..ssss..",
  "..sssk..",
  "..ssss..",
  ".vvvvvv.",
  ".vvvvvv.",
  ".vvvvvv.",
  "..vvvv..",
];
const standing = ["..p..p..", "..p..p..", "..kk.kk."];
const strides = [
  [".pp..pp.", ".p....p.", ".kk...kk"],
  ["..pppp..", "...pp...", "...kkk.."],
];

const mix = (a: number, b: number, amount: number) => a + (b - a) * amount;
const clamp = (value: number) => Math.min(1, Math.max(0, value));
const ease = (value: number) => value * value * (3 - 2 * value);

/** Where the middle of each place is, for a canvas this wide. */
function places(width: number) {
  const span = Math.min(width, 400);
  const left = Math.floor((width - span) / 2);
  const stash = left + 123;
  return { database: left + 26, stash, storage: left + span - 28 };
}

function draw(
  context: CanvasRenderingContext2D,
  width: number,
  now: number,
  dark: boolean,
  still: boolean,
  idle: boolean,
  scene: Scene,
) {
  const colors = dark ? night : day;
  const rect = (x: number, y: number, w: number, h: number, color: Color) => {
    context.fillStyle = colors[color];
    context.fillRect(Math.round(x), Math.round(y), w, h);
  };
  const height = context.canvas.height;
  const time = still ? 0 : (now / 1000) % 100_000;
  const at = places(width);
  context.clearRect(0, 0, width, height);

  // Sky
  if (dark) {
    for (let i = 0; i < width / 14; i++) {
      const twinkle = still || Math.sin(time * 1.5 + i * 2.4) > -0.8;
      if (twinkle) rect((i * 67) % width, 3 + ((i * 23) % 30), 1, 1, i % 3 ? "leaf" : "light");
    }
  }
  const lightX = Math.round(width * 0.62);
  const disc = [
    [3, 0, 1],
    [1, 1, 2],
    [0, 3, 5],
    [1, 8, 2],
    [3, 10, 1],
  ];
  for (const [inset, y, h] of disc) rect(lightX + inset, 7 + y, 11 - inset * 2, h, "light");
  if (dark) {
    // A second disc cuts the moon into a crescent.
    for (const [inset, y, h] of disc)
      context.clearRect(lightX + 4 + inset, 5 + y, 11 - inset * 2, h);
  }
  for (let i = 0; i < 4; i++) {
    const x = ((i * 113 + 20 + time * (0.8 + i * 0.2)) % (width + 40)) - 30;
    const y = 8 + ((i * 11) % 19);
    rect(x + 5, y - 3, 9, 3, "cloud");
    rect(x, y, 24, 4, "cloud");
  }

  // Hills and trees
  for (let x = 0; x < width; x++) {
    const far = Math.round(13 + 6 * Math.sin(x / 31) + 3 * Math.sin(x / 13));
    const near = Math.round(6 + 4 * Math.sin(x / 23 + 2) + 2 * Math.sin(x / 9));
    rect(x, ground - far, 1, far, "farHill");
    rect(x, ground - near, 1, near, "nearHill");
  }
  const road = at.storage - at.stash;
  for (const [i, share] of [0.36, 0.45, 0.68].entries()) {
    const x = at.stash + road * share;
    const tall = i === 1 ? 4 : 0;
    rect(x + 4, ground - 5, 2, 5, "trunk");
    rect(x + 1, ground - 12 - tall, 8, 8 + tall, "leaf");
    rect(x, ground - 10, 10, 4, "leaf");
    rect(x + 6, ground - 11 - tall, 3, 7 + tall, "leafDark");
  }

  // Road
  rect(0, ground, width, 1, "line");
  rect(0, ground + 1, width, 4, "road");
  for (let x = 2; x < width; x += 14) rect(x, ground + 2, 6, 1, "dash");
  rect(0, ground + 5, width, height, "soil");
  for (let i = 0; i < width / 5; i++) {
    // Looks random, but stays the same in every frame.
    const scatter = Math.abs(Math.sin(i * 12.9898) * 43758.5453) % 1;
    rect(i * 5 + scatter * 3, ground + 7 + ((scatter * 977) % 18), 2, 1, "speck");
  }

  const box = (x: number, y: number, red = false) => {
    rect(x, y, 8, 8, red ? "redDark" : "boxDark");
    rect(x, y, 7, 7, red ? "red" : "box");
    rect(x, y, 8, 1, red ? "redLight" : "boxLight");
    rect(x + 3, y, 2, 3, red ? "redLight" : "boxLight");
  };
  type Spot = readonly [x: number, y: number];
  const throwBox = (from: Spot, to: Spot, amount: number, peak: number, red = false) => {
    const top = Math.min(from[1], to[1]) - peak;
    const y =
      amount < 0.5
        ? mix(from[1], top, 1 - (1 - amount * 2) ** 2)
        : mix(top, to[1], (amount * 2 - 1) ** 2);
    box(mix(from[0], to[0], amount), y, red);
  };
  // Rows fill from the ground up, and from the far side first.
  const slot = (nth: number, x: number, floor: number): Spot => [
    x + 8 * (2 - (nth % 3)),
    floor - 8 * (Math.floor(nth / 3) + 1),
  ];

  // Storage, behind the boxes that drop into it
  const rim = ground - 27;
  rect(at.storage - 19, rim, 38, 4, "line");
  rect(at.storage - 17, rim + 1, 34, 3, "hollow");

  // Truck
  const parked = at.stash + 19;
  const delivering = at.storage - 64;
  const { truck, worker } = scene;
  const trip = now - truck.since;
  const away =
    truck.mode === "out"
      ? ease(clamp(trip / driveTime))
      : truck.mode === "home"
        ? 1 - ease(clamp(trip / driveTime))
        : truck.mode === "unloading" || truck.mode === "picking"
          ? 1
          : 0;
  const truckX = Math.round(mix(parked, delivering, away));
  const driving = away > 0.005 && away < 0.995;
  const returning = truck.mode === "home" || truck.mode === "dropping";
  const bump = driving && Math.floor(time * 7) % 3 === 0 ? 1 : 0;
  const floor = ground - 7 - bump;
  const part = (x: number, y: number, w: number, h: number, color: Color) =>
    rect(returning ? truckX + 42 - x - w : truckX + x, y - bump, w, h, color);
  part(0, ground - 7, 29, 3, "line");
  part(1, ground - 6, 27, 1, "metalDark");
  part(28, ground - 20, 10, 17, "line");
  part(38, ground - 13, 4, 10, "line");
  part(29, ground - 19, 8, 15, "metal");
  part(29, ground - 19, 8, 1, "metalLight");
  part(37, ground - 12, 4, 8, "metal");
  part(33, ground - 16, 4, 5, "hollow");
  part(40, ground - 8, 2, 2, "hat");
  for (const x of [4, 31]) {
    const wheelX = returning ? truckX + 42 - x - 7 : truckX + x;
    rect(wheelX + 1, ground - 6, 5, 7, "ink");
    rect(wheelX, ground - 5, 7, 5, "ink");
    const turned = driving && Math.floor(time * 8) % 2 === 0;
    rect(wheelX + 2, ground - 4, 3, 3, "metalDark");
    rect(wheelX + (turned ? 2 : 4), ground - (turned ? 4 : 2), 1, 1, "metalLight");
  }
  if (driving) {
    const puff = Math.floor(time * 6) % 3;
    const behind = returning ? truckX + 44 + puff * 3 : truckX - 4 - puff * 3;
    rect(behind, ground - 3 - puff, 3 - puff, 3 - puff, "metalDark");
  }

  // Cargo: blue goes into storage from the top, then red comes out
  const inside: Spot = [at.storage - 4, rim + 6];
  if (truck.mode === "out" || truck.mode === "unloading") {
    for (let i = 0; i < truck.blue; i++) {
      const spot = slot(i, truckX + 2, floor);
      const wait = (truck.blue - 1 - i) * 250;
      const amount = truck.mode === "out" ? 0 : clamp((trip - wait) / hopTime);
      if (amount < 1) throwBox(spot, inside, amount, 12);
    }
  }
  if (truck.mode === "picking" || truck.mode === "home") {
    for (let i = 0; i < truck.red; i++) {
      const spot = slot(i, truckX + (returning ? 16 : 2), floor);
      const amount = truck.mode === "home" ? 1 : clamp((trip - i * redGap) / hopTime);
      if (amount > 0) throwBox(inside, spot, amount, 12, true);
    }
  }

  // The front of the storage bucket
  for (let y = 0; y < 23; y++) {
    const inset = Math.floor(y / 6);
    rect(at.storage - 18 + inset, rim + 4 + y, 36 - inset * 2, 1, "line");
    if (y === 22) continue;
    rect(at.storage - 17 + inset, rim + 4 + y, 34 - inset * 2, 1, "metal");
    rect(at.storage - 17 + inset, rim + 4 + y, 3, 1, "metalLight");
    rect(at.storage + 11 - inset, rim + 4 + y, 6, 1, "metalDark");
  }
  rect(at.storage - 19, rim + 3, 38, 3, "line");
  rect(at.storage - 18, rim + 4, 36, 1, "metalLight");

  // Stash
  rect(at.stash - 15, ground - 3, 30, 1, "line");
  for (const x of [-14, -2, 10]) rect(at.stash + x, ground - 2, 4, 2, "trunk");
  rect(at.stash - 42, ground - 3, 26, 1, "line");
  for (const x of [-41, -31, -20]) rect(at.stash + x, ground - 2, 3, 2, "trunk");
  const hands: Spot = [at.stash - 48, ground - 11];
  scene.stash.forEach((landing, i) => {
    const spot = slot(i, at.stash - 12, ground - 3);
    if (now >= landing) box(...spot);
    else throwBox(hands, spot, clamp(1 - (landing - now) / tossTime), 22);
  });
  if (truck.mode === "loading") {
    for (let i = 0; i < truck.blue; i++) {
      const leaving = clamp((trip - (truck.blue - 1 - i) * 50) / 400);
      const from = slot(i, at.stash - 12, ground - 3);
      const to = slot(truck.blue - 1 - i, parked + 2, ground - 7);
      throwBox(from, to, leaving, 8);
    }
  }

  // Fetched boxes, over the stash and onto their own small pallet
  scene.pile.forEach((landing, i) => {
    const spot = slot(i, at.stash - 41, ground - 3);
    const amount = clamp(1 - (landing - now) / hopTime);
    const from = slot(Math.max(0, truck.red - 1 - i), parked + 16, ground - 7);
    // High enough to clear a full stash.
    throwBox(from, spot, amount, Math.min(from[1], spot[1]) - 16, true);
  });

  // Worker
  const working = now - worker.since;
  const { mode } = worker;
  const sitting = mode === "sit";
  const walking = mode === "go" || mode === "return" || mode === "stroll";
  // While waiting, they look around now and then.
  const glancing = !still && mode === "wait" && working % 5000 > 3800;
  const facingLeft = mode === "return" || mode === "store" || sitting || glancing;
  const stride = Math.floor(time * 8) % 2;
  const workerX = sitting
    ? at.stash - 41
    : Math.round(mix(at.database + 17, at.stash - 55, workerPlace(scene, now)));
  const jump = mode === "jump" ? Math.round(4 * Math.sin(clamp(working / 400) * Math.PI)) : 0;
  const lift = walking && stride ? 1 : 0;
  const legs = sitting ? [] : walking ? strides[stride] : standing;
  [...body, ...legs].forEach((row, y) => {
    [...row].forEach((letter, x) => {
      if (letter !== ".")
        rect(
          workerX + (facingLeft ? 7 - x : x),
          ground - 12 + y - jump - (y < body.length ? lift : 0),
          1,
          1,
          letters[letter],
        );
    });
  });
  if (sitting) {
    // Legs over the edge of the pallet, one of them swinging.
    const swing = !still && working % 2400 > 1200 ? 1 : 0;
    rect(workerX - 1, ground - 4, 4, 1, "legs");
    rect(workerX - 1, ground - 3, 2, 2, "legs");
    rect(workerX - 2 - swing, ground - 1 - swing, 2, 1, "ink");
  }
  // Red comes home in a stack
  const reach = workerX + (facingLeft ? -7 : 7);
  for (let i = 0; i < worker.blue + worker.red; i++) {
    const spot: Spot = [reach, ground - 11 - i * 8 - lift];
    if (mode === "store")
      throwBox(spot, [at.database + 4, spot[1]], clamp(working / tossTime), 0, true);
    else box(...spot, worker.red > 0);
  }
  if (worker.blue || worker.red)
    rect(workerX + (facingLeft ? -1 : 6), ground - 5 - lift, 3, 1, "skin");

  // Databases: a rack of three, in front of the boxes put into it
  for (let i = 0; i < 3; i++) {
    const y = ground - 11 * (i + 1);
    rect(at.database - 15, y, 30, 11, "line");
    rect(at.database - 14, y + 1, 28, 9, "metal");
    rect(at.database - 14, y + 1, 28, 1, "metalLight");
    rect(at.database - 14, y + 9, 28, 1, "metalDark");
    const busy = !still && !idle && Math.floor(time * 5 + i * 1.7) % 4 === 0;
    rect(at.database - 11, y + 4, 3, 3, busy ? "boxLight" : "box");
    for (let n = 0; n < 4; n++) rect(at.database + 1 + n * 3, y + 4, 1, 3, "metalDark");
  }
}

const kilobytes = (bytes: number) =>
  bytes < 1024 * 1024 ? `${Math.round(bytes / 1024)} KB` : `${(bytes / 1024 / 1024).toFixed(1)} MB`;

export function PixelBanner({ status }: { status: FlushStatus }) {
  const frame = useRef<HTMLDivElement>(null);
  const canvas = useRef<HTMLCanvasElement>(null);
  const latest = useRef(status);
  useEffect(() => {
    latest.current = status;
  }, [status]);

  useEffect(() => {
    const container = frame.current!;
    const context = canvas.current!.getContext("2d")!;
    const root = document.documentElement;
    const reduced = matchMedia("(prefers-reduced-motion: reduce)");
    let scene = settle(latest.current, Date.now());
    let width = 0;
    let last = "";
    let request = 0;

    const paint = () => {
      request = requestAnimationFrame(paint);
      // Twenty frames a second looks right for pixels, and is less work.
      const tick = Math.floor(performance.now() / 50);
      const dark = root.classList.contains("dark");
      const state = `${tick} ${dark} ${width}`;
      if (state === last || !width) return;
      last = state;
      const time = Date.now();
      const status = latest.current;
      const still = reduced.matches;
      scene = still ? settle(status, time) : advance(scene, status, time);
      draw(context, width, time, dark, still, isIdle(status, time), scene);
    };
    const observer = new ResizeObserver(() => {
      // Smaller pixels in a narrow space, with more rows to fit the labels.
      const scale = container.clientWidth < 780 ? 2 : 3;
      width = Math.ceil(container.clientWidth / scale);
      const height = scale === 2 ? 88 : 84;
      canvas.current!.width = width;
      canvas.current!.height = height;
      canvas.current!.style.width = `${width * scale}px`;
      canvas.current!.style.height = `${height * scale}px`;
      container.style.setProperty("--labels", `${65 * scale}px`);
      for (const [name, x] of Object.entries(places(width)))
        container.style.setProperty(`--${name}`, `${x * scale}px`);
      last = "";
    });
    observer.observe(container);
    paint();
    return () => {
      observer.disconnect();
      cancelAnimationFrame(request);
    };
  }, []);

  const label = "absolute top-(--labels) -translate-x-1/2 text-center whitespace-nowrap";
  return (
    <div ref={frame} className="relative overflow-hidden border-b border-line">
      <canvas
        ref={canvas}
        role="img"
        aria-label="A worker carries written data in blue boxes from the databases to the local log, and a truck takes it to storage. Red boxes of fetched data come back the same way."
        className="block max-w-none [image-rendering:pixelated]"
      />
      <span className={`${label} left-(--database) font-medium`}>Databases</span>
      <span className={`${label} left-(--stash) font-medium`}>
        Local log
        <span className="block font-normal text-text-muted tabular-nums">
          {kilobytes(status.stashBytes)}
        </span>
      </span>
      <span className={`${label} left-(--storage) font-medium`}>Storage</span>
    </div>
  );
}
