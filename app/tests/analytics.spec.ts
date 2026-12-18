import { expect, test } from "@playwright/test";

import { pagePath } from "../src/analytics.ts";

test("page names omit session identifiers and skip redirects", () => {
  expect(pagePath("/")).toBe("/");
  expect(pagePath("/usage")).toBe("/usage");
  expect(pagePath("/sessions/id%2Fprivate")).toBe("/sessions/detail");
  expect(pagePath("/conversations/id")).toBeUndefined();
  expect(pagePath("/projects/private/usage")).toBeUndefined();
  expect(pagePath("/oauth/cookie/callback")).toBeUndefined();
});
