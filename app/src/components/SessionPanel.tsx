import { useEffect, useRef } from "react";
import { Link } from "react-router-dom";

import { SessionView } from "../pages/SessionPage.tsx";

/**
 * A session beside the Live page, so the ribbon and the events keep playing while you read it.
 * Escape or the close button dismisses it; the link opens the session's own page.
 */
export function SessionPanel({ id, onClose }: { id: string; onClose: () => void }) {
  const panel = useRef<HTMLElement>(null);
  useEffect(() => {
    panel.current?.focus();
    const close = (e: KeyboardEvent) => e.key === "Escape" && onClose();
    window.addEventListener("keydown", close);
    return () => window.removeEventListener("keydown", close);
  }, [id, onClose]);
  return (
    <aside ref={panel} className="at-panel-drawer" aria-label="Session" tabIndex={-1}>
      <div className="at-panel-bar">
        <Link to={`/sessions/${encodeURIComponent(id)}`} className="at-source-link">Open the session's page</Link>
        <button type="button" className="btn btn-ghost btn-app btn-sm" onClick={onClose}>
          <span className="text-box-cap">Close</span>
        </button>
      </div>
      <div className="at-panel-body">
        <SessionView key={id} id={id} isPanel />
      </div>
    </aside>
  );
}
