import { Arrow, Box, Frame } from "./step-calls";

/* For the guide: the two ways to find the matching users of a ticket. */

const ways = {
  lookup: {
    label:
      "Tickets are pushed to the join, which pushes rows to the result. For each ticket, the join looks up its user in the table users",
    ask: "Find(author)",
    rows: "a row",
  },
  hash: {
    label:
      "First, all users are pushed into a hash table. Then tickets are pushed to the join, which finds the user of each one in the hash table, and pushes rows to the result",
    ask: "rows[author]",
    rows: "2. a row",
  },
};

/** Down from the join to where it finds the matches, and back. */
function Ask({ text }: { text: string }) {
  return (
    <div className="relative flex h-12 justify-center">
      <svg aria-hidden viewBox="0 0 8 48" className="h-12 w-2 fill-none stroke-text-muted">
        <path d="M4 4V43" />
        <path d="M0.5 39L4 43.5L7.5 39" />
      </svg>
      {/* Beside the line, and not in the way of the columns. */}
      <span className="absolute top-3.5 left-1/2 ml-3 bg-content px-1 font-mono leading-5 whitespace-nowrap">
        {text}
      </span>
    </div>
  );
}

/**
 * A row goes from left to right through the join. Under the join is where it finds the matches:
 * the other table, or a hash table that another source fills first.
 */
export function JoinFlow({ way }: { way: keyof typeof ways }) {
  const { label, ask, rows } = ways[way];
  return (
    <Frame label={label}>
      <div className="mx-auto grid w-max grid-cols-[repeat(5,auto)] items-center gap-x-2">
        <Box name="tickets" kind="Source" />
        <Arrow text={rows} to="right" words />
        <Box name="Join" kind="Operator" />
        <Arrow text="matches" to="right" words />
        <Box name="Result" kind="Sink" />
        <div className="col-start-3">
          <Ask text={ask} />
        </div>
        {way === "hash" && (
          <>
            <div className="col-start-1">
              <Box name="users" kind="Source" />
            </div>
            <Arrow text="1. all rows" to="right" words />
          </>
        )}
        <div className="col-start-3">
          {way === "hash" ? (
            <Box name="Hash table" kind="Sink" />
          ) : (
            <Box name="users" kind="Table" />
          )}
        </div>
      </div>
    </Frame>
  );
}
