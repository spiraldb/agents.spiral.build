import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { BrowserRouter } from "react-router-dom";
// Appkit's stylesheet first: it fixes the cascade layer order for both.
import "@spiraldb/appkit/styles.css";
import "@spiraldb/react/styles.css";
import { AppTheme } from "@spiraldb/appkit";

import { App } from "./App.tsx";
import { session } from "./spiral/session.ts";
import { THEME_STORAGE_KEY } from "./theme.ts";
import "./styles.css";

void session.restore();

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <AppTheme storageKey={THEME_STORAGE_KEY}>
      <BrowserRouter>
        <App />
      </BrowserRouter>
    </AppTheme>
  </StrictMode>,
);
