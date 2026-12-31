/* Not part of the design system. Copy this file to use it. It needs Tailwind and the theme. */

/** A few, so a color keeps its meaning across drawings. Tints, so the label reads in both themes. */
const colors = {
  blue: "bg-blue-500/25",
  green: "bg-emerald-500/25",
  amber: "bg-amber-500/30",
  purple: "bg-purple-500/25",
  red: "bg-red-500/25",
};

export type RowColor = keyof typeof colors;
export type RowField = {
  /** What the bytes are, such as "Type of name". */
  label: string;
  /** What they hold, as you want it read: "17", "Alice", "NULL". */
  value?: string;
  /** How many there are. */
  bytes?: number;
  /** Give the same one to fields that belong together, such as a type and its value. */
  color?: RowColor;
  /** Flat and gray, for fields that are there but not what is being explained. */
  subtle?: boolean;
};
export type RowGroup = {
  /** Named above its fields, such as "Header". */
  label?: string;
  fields: RowField[];
};

type RowEncodingProps = {
  /** From the first byte of the row. */
  groups: RowGroup[];
  className?: string;
};

/**
 * The bytes of one row, as a strip of named fields in groups. A field is as wide as
 * its text and not as its bytes, as a field of one byte needs a name too. The strip
 * wraps: first between groups, then inside a group that is too wide by itself.
 */
export function RowEncoding({ groups, className = "" }: RowEncodingProps) {
  return (
    // Framed like a Card.
    <ol
      className={`flex flex-wrap gap-x-3 gap-y-4 rounded-lg border border-line-strong bg-content p-3 shadow-xs ${className}`}
    >
      {groups.map((group, i) => (
        <li key={i} className="flex max-w-full min-w-0 flex-col gap-1">
          {group.label && (
            <>
              <span className="px-2 text-text-muted">{group.label}</span>
              {/* A bracket over the fields of the group. */}
              <span
                aria-hidden
                className="h-1.5 rounded-t-sm border-x border-t border-line-strong"
              />
            </>
          )}
          <ol className="flex flex-wrap gap-x-0.5 gap-y-2">
            {group.fields.map((field, n) => (
              <li key={n} className="flex flex-col gap-1 whitespace-nowrap">
                <span
                  className={`flex rounded-sm border font-mono ${
                    field.subtle
                      ? "border-line text-text-muted"
                      : // The surface of a Button: white on light, and lighter than the page on dark.
                        "border-line-strong bg-control shadow-raised-soft"
                  }`}
                >
                  <span
                    className={`flex h-7.5 flex-1 items-center rounded-[3px] px-2 ${
                      field.subtle ? "bg-text/5" : field.color ? colors[field.color] : ""
                    }`}
                  >
                    {field.label}
                  </span>
                </span>
                {(field.value !== undefined || field.bytes !== undefined) && (
                  <span className="flex gap-2 px-2 font-mono text-text-muted">
                    {field.value !== undefined && (
                      <span className={field.subtle ? "" : "text-text"}>{field.value}</span>
                    )}
                    {field.bytes !== undefined && <span>{field.bytes} B</span>}
                  </span>
                )}
              </li>
            ))}
          </ol>
        </li>
      ))}
    </ol>
  );
}
