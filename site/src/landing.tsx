import { Checkmark20Regular, ChevronRight16Regular } from "@fluentui/react-icons";
import {
  Card,
  DocNav,
  DocNavItem,
  SiteBrand,
  SiteFooter,
  SiteFooterGroup,
  SiteHeader,
  SiteLayout,
  SiteMain,
  SiteSection,
  ThemeSwitcher,
} from "@visaldb/design";
import type { CSSProperties } from "react";
import { Link } from "react-router";
import { FlushDemo } from "./flush-demo";
import { places, repository } from "./pages";

/* The landing page. */

/** Button is a button and these go somewhere, so they are links that look like one. */
const action =
  "inline-flex h-10 items-center rounded-md px-4 font-medium whitespace-nowrap focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus active:translate-y-px active:shadow-none";
const primary = `${action} bg-primary text-on-primary shadow-raised hover:bg-primary-hover`;
const secondary = `${action} bg-control inset-ring inset-ring-control-line shadow-raised-soft hover:bg-control-hover`;

/** Each plays once, and not at all for those who asked for less motion. The keyframes are in main.css. */
const tick = "animate-[tick_250ms_ease-out_both] motion-reduce:animate-none";
const strike = "after:animate-[strike_300ms_ease-out_both] motion-reduce:after:animate-none";
const answer = "animate-[answer_350ms_ease-out_both] motion-reduce:animate-none";

const heading = "text-3xl font-semibold tracking-tight text-balance";
const lead = "text-lg text-text-muted text-pretty";

/**
 * What running a database yourself usually asks of you, and what it asks here. Each
 * is a line of the list in the hero, and a section of the page that the line goes to.
 */
const points = [
  {
    id: "backups",
    chore: "Backups",
    instead: "What is in S3 is the backup",
    title: "Runs on S3 storage",
    text: "Your data is stored in S3, and the local disk serves as a cache. A write is acknowledged once it is durable on the local disk, and is uploaded to S3 at the next flush. What is in S3 is your backup, so there is *no backup job to run*.\n\nA flush happens every 10 seconds, or sooner once 16 MB of writes are waiting. Both are yours to set. S3 providers charge for each write request, so you choose between losing less and spending less.\n\nA crash loses nothing. Only a lost disk loses the writes since the last flush.",
    note: "Lossless writes are possible, at the cost of speed. Fast and lossless takes more than one node.\n\nFor now, visaldb focuses on a single node, which keeps it simple and inexpensive. More nodes may come later.",
  },
  {
    id: "disk-space",
    chore: "Disk space",
    instead: "Databases can outgrow the disk",
    title: "Outgrow your disk",
    text: "A database is usually limited by the disk of its server. Yet not all data deserves a place on it: much of it is old, abandoned or rarely read.\n\nWith all your data in S3, the disk keeps only what is in use, and the rest is read from S3 when it is needed. Your database is limited by your bucket, *not by your disk*.\n\nIt also *costs less*. S3 is usually cheaper per gigabyte than a server disk, and every page is compressed before it is uploaded.",
  },
  {
    id: "bad-migration",
    chore: "A bad migration",
    instead: "Go back to any point in time",
    title: "Point-in-time recovery",
    text: "In the age of AI, an agent can drop your database in the blink of an eye.\n\nPoint-in-time recovery is *built in*. Create a branch of any moment in an instant and look first, then restore in one step. Be fearless.\n\nYou set how far back you can go: as far as your wallet allows.",
  },
  {
    id: "control-panel",
    chore: "Admin tools",
    instead: "A control panel is built in",
    title: "Built-in control panel",
    text: "The server comes with its own control panel, so there is *nothing else to install*. Open it in your browser to browse and edit your tables, run SQL, and manage your databases, branches and users.\n\nIt also shows who is connected and what the server is doing.",
  },
];
const [backups, diskSpace, badMigration, controlPanel] = points;

/** The title of a point and what there is to say about it. */
function Point({ title, text }: (typeof points)[number]) {
  return (
    <div className="flex max-w-2xl flex-col gap-4">
      <h2 className={heading}>{title}</h2>
      {/* An empty line starts a new paragraph. */}
      {text.split("\n\n").map((paragraph) => (
        <p key={paragraph} className={lead}>
          {/* A word between stars is the one to remember, and is underlined. */}
          {paragraph.split("*").map((part, i) =>
            i % 2 ? (
              <mark
                key={i}
                className="bg-transparent font-medium text-text underline decoration-amber-400 decoration-2 underline-offset-4"
              >
                {part}
              </mark>
            ) : (
              part
            ),
          )}
        </p>
      ))}
    </div>
  );
}

/** What a point does not do, on a note stuck beside it: gray paper, a little askew, under a piece of tape. */
function StickyNote({ text }: { text: string }) {
  return (
    <aside className="relative mx-auto max-w-xs rotate-2 bg-selected px-6 text-text-muted pt-8 pb-6 text-pretty shadow-[0_1px_1px_rgb(0_0_0/0.12),0_10px_18px_-8px_rgb(0_0_0/0.35)] before:absolute before:-top-2.5 before:left-1/2 before:h-5 before:w-20 before:-translate-x-1/2 before:-rotate-3 before:bg-text/10 motion-safe:transition-transform motion-safe:hover:rotate-0">
      <span className="mb-1 block font-semibold text-text">Note</span>
      {text.split("\n\n").map((paragraph) => (
        <p key={paragraph} className="not-last:mb-3">
          {paragraph}
        </p>
      ))}
    </aside>
  );
}

const split = "grid items-center gap-x-12 gap-y-10 lg:grid-cols-2";

const people = [
  ["1", "Alice", "30"],
  ["2", "Bopha", "27"],
  ["3", "Chen", "41"],
];

/** Lights of the server, each with when it starts to blink. The keyframes are in main.css. */
const lights = [
  ["bg-emerald-500", "0ms", "400ms"],
  ["bg-emerald-500", "700ms", "150ms"],
  ["bg-amber-500", "300ms", "900ms"],
];

/**
 * A big storage and a small server, with the data going from the one to the other.
 */
function StorageAndServer() {
  const column = "flex flex-col items-center gap-3";
  const drawing = "flex h-40 w-full items-center";
  return (
    <Card className="flex items-center gap-3 p-6 text-sm">
      <div className={`${column} w-[46%]`}>
        <div className={drawing}>
          <div className="flex size-full flex-col items-center justify-center rounded-md border border-line-strong bg-control font-mono shadow-raised-soft">
            <div className="flex size-full flex-col items-center justify-center rounded-[5px] bg-blue-500/20">
              <span className="font-medium">S3</span>
              <span className="text-text-muted">All your data</span>
            </div>
          </div>
        </div>
      </div>
      <div className={`${column} min-w-0 flex-1`}>
        <div className={drawing}>
          <svg aria-hidden className="h-0.5 w-full overflow-visible" preserveAspectRatio="none">
            <line
              x1="0"
              x2="100%"
              y1="1"
              y2="1"
              stroke="var(--line-strong)"
              strokeWidth="2"
              strokeDasharray="6 6"
              className="animate-[flow_600ms_linear_infinite] motion-reduce:animate-none"
            />
          </svg>
        </div>
      </div>
      <div className={`${column} w-28 shrink-0`}>
        <div className={drawing}>
          <div className="flex w-full flex-col gap-1.5 rounded-md border border-line-strong bg-control p-2 shadow-raised-soft">
            {lights.map(([color, first, second], i) => (
              <div key={i} className="flex h-5 items-center gap-1.5 rounded-xs bg-text/6 px-1.5">
                {[first, second].map((delay) => (
                  <span
                    key={delay}
                    style={{ animationDelay: delay }}
                    className={`size-1.5 rounded-full ${color} animate-[blink_1.4s_steps(1)_infinite] motion-reduce:animate-none`}
                  />
                ))}
                <span className="ml-auto h-px w-8 bg-line-strong" />
              </div>
            ))}
          </div>
        </div>
      </div>
    </Card>
  );
}

/** The changes of a database as dots on a line, oldest first, and a branch that leaves it at one of them. */
function Timeline() {
  const changes = [70, 160, 250, 340, 430, 520];
  return (
    <svg aria-hidden viewBox="0 0 600 80" className="w-full max-w-3xl overflow-visible" fill="none">
      <defs>
        {/* The oldest end fades out, as it is not kept for ever. */}
        <linearGradient
          id="timeline-fade"
          gradientUnits="userSpaceOnUse"
          x1="0"
          x2="120"
          y1="0"
          y2="0"
        >
          <stop offset="0" stopColor="var(--line-strong)" stopOpacity="0" />
          <stop offset="1" stopColor="var(--line-strong)" />
        </linearGradient>
      </defs>
      <path d="M0,62 L600,62" stroke="url(#timeline-fade)" strokeWidth="2" />
      <path
        d="M250,62 C300,62 290,18 340,18 L560,18"
        className="animate-[flow_800ms_linear_infinite] stroke-emerald-500 motion-reduce:animate-none"
        strokeWidth="2"
        strokeDasharray="6 6"
      />
      {changes.map((x) => (
        <circle
          key={x}
          cx={x}
          cy="62"
          r="5"
          fill="var(--content)"
          stroke="var(--line-strong)"
          strokeWidth="2"
        />
      ))}
      <circle
        cx="250"
        cy="62"
        r="6"
        className="fill-emerald-500 stroke-emerald-500"
        strokeWidth="2"
      />
      {[400, 490].map((x) => (
        <circle
          key={x}
          cx={x}
          cy="18"
          r="5"
          fill="var(--content)"
          className="stroke-emerald-500"
          strokeWidth="2"
        />
      ))}
    </svg>
  );
}

export function Landing() {
  return (
    <SiteLayout className="landing">
      <title>Visal: the low-maintenance database</title>
      <SiteHeader>
        <SiteBrand>
          <Link to="/">Visal</Link>
        </SiteBrand>
        <DocNav>
          {places.map((place) => (
            <DocNavItem key={place.to} render={<Link to={place.to} />}>
              {place.label}
            </DocNavItem>
          ))}
          <DocNavItem href={repository} target="_blank" rel="noopener">
            GitHub
          </DocNavItem>
        </DocNav>
        <ThemeSwitcher className="ml-auto" />
      </SiteHeader>
      <SiteMain>
        <SiteSection className="grid items-center gap-x-16 gap-y-10 lg:grid-cols-[6fr_5fr]">
          <div className="flex flex-col items-start gap-6">
            <h1 className="text-5xl font-semibold tracking-tight text-balance max-md:text-4xl">
              {/* Not broken at its hyphen. */}
              The <span className="whitespace-nowrap">low-maintenance</span> database
            </h1>
            <p className={lead}>
              visaldb comes as a single bundle. Point it at your S3 bucket, and it takes care of
              itself. Then make as many PostgreSQL-inspired databases as you like.
            </p>
            <p className="text-lg font-medium text-pretty">
              Let’s make self-hosting a database fun again. Be fearless.
            </p>
            <div className="flex flex-wrap gap-3">
              <Link to="/docs/guide/getting-started" className={primary}>
                Host it yourself
              </Link>
              <Link to="/internal" className={secondary}>
                Read how it works
              </Link>
            </div>
          </div>
          <Card className="text-sm">
            <h2 className="border-b border-line px-5 py-3 font-medium">Your maintenance list</h2>
            <ul className="divide-y divide-line">
              {points.map(({ id, chore, instead }, i) => (
                <li key={id} style={{ "--at": `${500 + i * 450}ms` } as CSSProperties}>
                  {/* Ticked off one after the other: the check, the line through, then the answer. A link of
                      the router: after a plain link to a part of the page, it brings the scroll back. */}
                  <Link
                    to={`#${id}`}
                    className="group flex items-center gap-3 px-5 py-3 hover:bg-text/4 focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-focus"
                  >
                    <Checkmark20Regular
                      aria-hidden
                      className={`shrink-0 text-text-muted [animation-delay:var(--at)] ${tick}`}
                    />
                    <span className="w-28 shrink-0 text-text-muted">
                      <span
                        className={`relative after:absolute after:inset-x-0 after:top-1/2 after:h-px after:origin-left after:bg-current after:[animation-delay:calc(var(--at)+100ms)] ${strike}`}
                      >
                        {chore}
                      </span>
                    </span>
                    <span className={`flex-1 [animation-delay:calc(var(--at)+250ms)] ${answer}`}>
                      {instead}
                    </span>
                    <ChevronRight16Regular
                      aria-hidden
                      className="shrink-0 text-text-muted group-hover:text-text"
                    />
                  </Link>
                </li>
              ))}
            </ul>
          </Card>
        </SiteSection>

        {/* As wide as the window, and where the link to the point goes, so the scene is seen with the words. */}
        <div id={backups.id} className="-mb-px scroll-mt-14 border-t border-line text-sm">
          <FlushDemo />
        </div>
        <SiteSection
          tone="muted"
          className="grid items-center gap-x-12 gap-y-10 lg:grid-cols-[3fr_2fr]"
        >
          <Point {...backups} />
          <StickyNote text={backups.note!} />
        </SiteSection>

        <SiteSection id={diskSpace.id} className={split}>
          <figure className="flex min-w-0 flex-col gap-3 text-sm max-lg:order-last">
            <StorageAndServer />
            <figcaption className="text-center text-text-muted">
              The storage holds everything. Your server keeps only what is in use.
            </figcaption>
          </figure>
          <Point {...diskSpace} />
        </SiteSection>

        {/* On the same white as the section before it, with a line between the two. */}
        <SiteSection id={badMigration.id} className="pt-0 max-md:pt-0">
          <div className="flex flex-col items-center gap-12 border-t border-line pt-20 text-center max-md:pt-14">
            <Point {...badMigration} />
            <Timeline />
          </div>
        </SiteSection>

        <SiteSection id={controlPanel.id} tone="muted" className={split}>
          <Point {...controlPanel} />
          {/* A sketch of it, not the real thing. */}
          <Card aria-hidden className="min-w-0 text-sm">
            <div className="flex items-center gap-2 border-b border-line bg-sidebar px-4 py-2.5">
              <span className="font-medium">shop</span>
              <span className="text-text-muted">/ people</span>
              <span className="ml-auto text-text-muted">3 rows</span>
            </div>
            <div className="grid grid-cols-[auto_1fr_auto] font-mono">
              {[["id", "name", "age"], ...people].map((row, i) => (
                <div
                  key={i}
                  className={`col-span-3 grid grid-cols-subgrid border-line not-first:border-t ${
                    i === 0 ? "font-sans text-text-muted" : ""
                  }`}
                >
                  {row.map((cell, n) => (
                    <span key={n} className="border-line px-4 py-2 not-first:border-l">
                      {cell}
                    </span>
                  ))}
                </div>
              ))}
            </div>
          </Card>
        </SiteSection>

        <SiteSection className="flex flex-col items-center gap-6 text-center">
          <h2 className={heading}>One server, one bucket, and your weekend back</h2>
          <p className={`${lead} max-w-xl`}>
            Set it up once. After that, the most it should ask of you is a newer version now and
            then.
          </p>
          <div className="flex flex-wrap justify-center gap-3">
            <Link to="/docs/guide/getting-started" className={primary}>
              Host it yourself
            </Link>
            <a href={repository} target="_blank" rel="noopener" className={secondary}>
              See the source
            </a>
          </div>
        </SiteSection>
      </SiteMain>
      <SiteFooter>
        <div className="col-span-2 flex flex-col gap-2 md:col-span-1">
          <span className="text-base font-semibold">Visal</span>
          <span className="text-text-muted">A simple database for fearless self-hosting.</span>
          <span className="mt-auto pt-6 text-text-muted">© 2026 Visal</span>
        </div>
        <SiteFooterGroup label="Docs">
          <Link to="/docs/guide/getting-started">Getting started</Link>
          <Link to="/docs/sql">SQL</Link>
          <Link to="/docs/guide/timeseries">Time series</Link>
        </SiteFooterGroup>
        <SiteFooterGroup label="How it works">
          <Link to="/internal">Build visaldb from scratch</Link>
          <Link to="/internal/key-value-store">Key-value store</Link>
        </SiteFooterGroup>
        <SiteFooterGroup label="Project">
          <a href={repository} target="_blank" rel="noopener">
            GitHub
          </a>
          <a href={`${repository}/issues`} target="_blank" rel="noopener">
            Issues
          </a>
        </SiteFooterGroup>
      </SiteFooter>
    </SiteLayout>
  );
}
