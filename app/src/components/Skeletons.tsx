import { Card, Skeleton } from "@spiraldb/react/controls";
import type { ReactNode } from "react";

/**
 * Placeholders in the shape of the content a read is still fetching, each about the size of what
 * replaces it, so the page around them renders at once and does not move when the data arrives.
 */

/** The Usage page's total tiles. */
export function TilesSkeleton({ count = 5 }: { count?: number }) {
  return (
    <div className="at-metrics" aria-busy="true" aria-label="Reading totals">
      {Array.from({ length: count }, (_, i) => (
        <div key={i} className="sp-metric at-tile-skeleton">
          <Skeleton width="55%" />
          <Skeleton width="40%" className="at-skeleton-figure" />
        </div>
      ))}
    </div>
  );
}

/** Heights of the placeholder bars, as shares of the plot: a quiet, uneven skyline. */
const BARS = [32, 48, 40, 62, 55, 70, 46, 38, 58, 74, 66, 52, 44, 60, 72, 50, 36, 54, 68, 58, 42, 64, 76, 56];

/** A `ChartCard`: its title and header when they are known, bars over a faint axis, and a key. */
export function ChartSkeleton({ title, actions, className }: { title?: string; actions?: ReactNode; className?: string }) {
  return (
    <Card className={["at-chart", className].filter(Boolean).join(" ")} title={title ?? <Skeleton width="120px" />} actions={actions} aria-busy="true">
      <div className="at-chart-plot at-chart-skeleton" aria-hidden="true">
        {BARS.map((height, i) => (
          <Skeleton key={i} style={{ height: `${height}%` }} />
        ))}
      </div>
      <div className="at-legend-skeleton" aria-hidden="true">
        <Skeleton width="96px" />
        <Skeleton width="72px" />
        <Skeleton width="84px" />
      </div>
    </Card>
  );
}

/** A table column as a skeleton row draws it. */
export interface SkeletonColumn {
  /** The header, drawn as is. */
  label: ReactNode;
  isNum?: boolean;
  /** The bar's width in the cell, such as `70%`. */
  width?: string;
}

/** Rows of bars under a table's real header, one bar per column. */
export function SkeletonRows({ columns, rows }: { columns: readonly SkeletonColumn[]; rows: number }) {
  return Array.from({ length: rows }, (_, row) => (
    <tr key={row} className="at-skeleton-row" aria-hidden="true">
      {columns.map((column, i) => (
        <td key={i} className={column.isNum ? "is-num" : undefined}>
          <Skeleton width={column.width ?? (column.isNum ? "48px" : "70%")} />
        </td>
      ))}
    </tr>
  ));
}

/** A whole table whose rows are still being read: its header, then `rows` rows of bars. */
export function TableSkeleton({ columns, rows = 8, className }: { columns: readonly SkeletonColumn[]; rows?: number; className?: string }) {
  return (
    <div className="at-table-scroll" aria-busy="true">
      <table className={["at-table", className].filter(Boolean).join(" ")}>
        <thead>
          <tr>
            {columns.map((column, i) => (
              <th key={i} className={column.isNum ? "is-num" : undefined}>{column.label}</th>
            ))}
          </tr>
        </thead>
        <tbody>
          <SkeletonRows columns={columns} rows={rows} />
        </tbody>
      </table>
    </div>
  );
}

/** A boxed list of records, each a title line and, with `lines={2}`, a line under it. */
export function ListSkeleton({ rows = 3, lines = 2 }: { rows?: number; lines?: 1 | 2 }) {
  return (
    <ul className="at-list at-list-skeleton" aria-busy="true">
      {Array.from({ length: rows }, (_, i) => (
        <li key={i} aria-hidden="true">
          <Skeleton width={`${50 + ((i * 17) % 30)}%`} />
          {lines === 2 && <Skeleton width={`${30 + ((i * 11) % 25)}%`} />}
        </li>
      ))}
    </ul>
  );
}
