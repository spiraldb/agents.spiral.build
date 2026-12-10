import { Card } from "@spiraldb/react/controls";
import { Fragment } from "react";

import type { FilesTouched as Touched } from "../data/sessionViews.ts";
import { compact } from "../format.ts";

/** The files the session's tools read, searched and edited, by directory, the most edited first. */
export function FilesTouched({ files }: { files: Touched }) {
  const plural = (n: number) => `${compact(n)} ${n === 1 ? "file" : "files"}`;
  const title = files.edited
    ? `Edited ${plural(files.edited)} of the ${plural(files.opened)} its tools opened`
    : files.opened
      ? `Read ${plural(files.opened)}, edited none`
      : "Searched, but read or edited no file";
  return (
    <Card className="at-view at-files-touched" title={title} description={files.root ? <span className="at-mono">{files.root}</span> : undefined}>
      <div className="at-files-scroll">
        <table className="at-table">
          <thead>
            <tr>
              <th>File</th>
              <th className="is-num">Reads</th>
              {files.hasSearches && <th className="is-num">Searches</th>}
              <th className="is-num">Edits</th>
            </tr>
          </thead>
          <tbody>
            {files.directories.map((d) => (
              <Fragment key={d.directory}>
                {d.directory && (
                  <tr className="at-files-dir">
                    <td colSpan={files.hasSearches ? 4 : 3}>{d.directory}/</td>
                  </tr>
                )}
                {d.files.map((f) => (
                  <tr key={f.path}>
                    <td className={`at-mono${d.directory ? " is-nested" : ""}`} title={f.path}>{f.name}</td>
                    <td className="is-num">{f.reads ? compact(f.reads) : <span className="at-empty">—</span>}</td>
                    {files.hasSearches && <td className="is-num">{f.searches ? compact(f.searches) : <span className="at-empty">—</span>}</td>}
                    <td className="is-num">{f.edits ? compact(f.edits) : <span className="at-empty">—</span>}</td>
                  </tr>
                ))}
              </Fragment>
            ))}
          </tbody>
        </table>
      </div>
    </Card>
  );
}
