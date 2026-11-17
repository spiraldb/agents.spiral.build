import type { Table as ArrowTable } from "apache-arrow";

/** Milliseconds since the epoch from an Arrow timestamp value of any unit. */
export function toMillis(value: unknown): number | undefined {
  if (value === null || value === undefined) return undefined;
  if (value instanceof Date) return value.getTime();
  const n = typeof value === "bigint" ? Number(value) : Number(value);
  if (!Number.isFinite(n)) return undefined;
  // ms ≈ 1.7e12, µs ≈ 1.7e15, ns ≈ 1.7e18 for dates in this decade.
  if (Math.abs(n) > 1e17) return n / 1e6;
  if (Math.abs(n) > 1e14) return n / 1e3;
  return n;
}

export function toNumber(value: unknown): number {
  if (value === null || value === undefined) return 0;
  return typeof value === "bigint" ? Number(value) : Number(value);
}

export function toBigInt(value: unknown): bigint {
  if (typeof value === "bigint") return value;
  return BigInt(Math.trunc(Number(value ?? 0)));
}

/** A column reader: `get(i)` for row `i`, or `undefined` when the column is absent. */
export function column(table: ArrowTable, name: string): (i: number) => unknown {
  const vector = table.getChild(name);
  return (i) => vector?.get(i) ?? undefined;
}

export function text(value: unknown): string | undefined {
  return typeof value === "string" && value.length > 0 ? value : undefined;
}
