/**
 * Text cut in the middle when it does not fit, such as `/home/me/…/data`: the end of a path or
 * an address says the most. Kumo's Text only cuts at the end. The start shrinks with an
 * ellipsis, and the end always shows; the whole text is in the title.
 */
export function MiddleTruncate({ text, className = "" }: { text: string; className?: string }) {
  const split = text.length - tailLength(text);
  return (
    <span className={`flex min-w-0 ${className}`} title={text}>
      <span className="truncate">{text.slice(0, split)}</span>
      <span className="shrink-0 whitespace-pre">{text.slice(split)}</span>
    </span>
  );
}

/** The last part of a path, with its slash, or the last few characters when it is long. */
function tailLength(text: string): number {
  const slash = text.lastIndexOf("/", text.length - 2);
  const last = slash < 0 ? text.length : text.length - slash;
  return Math.min(last, 24, Math.floor(text.length / 2));
}
