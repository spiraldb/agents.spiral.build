import { Page, Section } from "@spiraldb/appkit";
import { Switch } from "@spiraldb/react/controls";

import { LoadGenerator } from "../components/LoadGenerator.tsx";
import { setAllowRollups, useAllowRollups } from "../data/rollups.ts";

/** What the app's administrators, members of the Organization that publishes it, control. */
export function AdminPage() {
  return (
    <Page layout="document" title="Admin">
      <Section
        title="Rollups"
        description="Usage and Sessions read ranges longer than an hour from rollups of the events. Turn them off to add up the events instead, in this tab only, and compare."
      >
        <Switch
          label="Read rollups"
          checked={useAllowRollups()}
          onCheckedChange={setAllowRollups}
        />
      </Section>
      <LoadGenerator />
    </Page>
  );
}
