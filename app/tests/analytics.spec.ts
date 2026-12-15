import { expect, test } from "@playwright/test";

import { pagePath } from "../src/analytics.ts";

test("page names omit project and session identifiers and skip redirects", () => {
  expect(pagePath("/")).toBe("/");
  expect(pagePath("/projects/private/usage")).toBe("/usage");
  expect(pagePath("/projects/private/sessions/id%2Fprivate")).toBe("/sessions/detail");
  expect(pagePath("/projects/private/conversations/id")).toBeUndefined();
  expect(pagePath("/projects/private/unknown")).toBeUndefined();
  expect(pagePath("/oauth/callback")).toBeUndefined();
});
