/** Switches between a few views of the same thing. The tabs of the design system are for open
 * documents, so they are not this. */
export function Segmented<T extends string>({
  label,
  options,
  value,
  onChange,
  className = "",
}: {
  /** For screen readers. */
  label: string;
  options: readonly { value: T; label: string }[];
  value: T;
  onChange: (value: T) => void;
  className?: string;
}) {
  return (
    // biome-ignore lint/a11y/useSemanticElements: a <fieldset> is for forms
    <div
      role="group"
      aria-label={label}
      className={`flex shrink-0 gap-0.5 rounded-md bg-text/7 p-0.5 ${className}`}
    >
      {options.map((option) => (
        <button
          key={option.value}
          type="button"
          aria-pressed={option.value === value}
          onClick={() => onChange(option.value)}
          className="h-6 flex-1 whitespace-nowrap rounded-sm px-2.5 font-medium text-text-muted text-xs hover:text-text focus-visible:outline-2 focus-visible:outline-accent aria-pressed:bg-control aria-pressed:text-text aria-pressed:shadow-raised-soft pointer-coarse:h-9"
        >
          {option.label}
        </button>
      ))}
    </div>
  );
}
