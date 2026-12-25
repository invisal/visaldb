/** Only shows when loading takes longer than a moment, so that quick answers do not flicker. */
export function Loading({ className = "" }: { className?: string }) {
  return (
    <p role="status" className={`animate-late-fade-in text-text-muted ${className}`}>
      Loading…
    </p>
  );
}
