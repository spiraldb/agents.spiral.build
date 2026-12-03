import { Button, Drawer } from "@spiraldb/react/controls";
import { Link } from "react-router-dom";

import { SessionView } from "../pages/SessionPage.tsx";

/**
 * A session in a drawer over the Live page, so the ribbon and the events keep playing while you
 * read it; the link opens the session's own page.
 */
export function SessionPanel({ id, onClose }: { id: string | undefined; onClose: () => void }) {
  return (
    <Drawer.Root side="end" open={id !== undefined} onOpenChange={(open) => !open && onClose()}>
      <Drawer.Content title="Session" className="at-session-drawer">
        {id !== undefined && (
          <>
            <div className="at-panel-bar">
              <Link to={`/sessions/${encodeURIComponent(id)}`} className="at-source-link">Open the session's page</Link>
              <Button variant="ghost" size="sm" onClick={onClose}>Close</Button>
            </div>
            <div className="at-panel-body">
              <SessionView key={id} id={id} isPanel />
            </div>
          </>
        )}
      </Drawer.Content>
    </Drawer.Root>
  );
}
