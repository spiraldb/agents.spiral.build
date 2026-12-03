import type { ReactNode } from "react";

/**
 * Labelled values, such as a section's counts, in place of numbers written into a sentence.
 * Each child is a `Fact`.
 */
export function Facts({ className, children }: { className?: string; children: ReactNode }) {
  return <dl className={className ? `at-facts ${className}` : "at-facts"}>{children}</dl>;
}

/** One labelled value in `Facts`. */
export function Fact({ label, children }: { label: ReactNode; children: ReactNode }) {
  return (
    <div>
      <dt>{label}</dt>
      <dd>{children}</dd>
    </div>
  );
}
