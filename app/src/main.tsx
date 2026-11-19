import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { BrowserRouter } from "react-router-dom";

import { App } from "./App.tsx";
import { session } from "./spiral/session.ts";
import "./styles.css";

// `?simulate=5000` plays that many sessions in the page itself, for working on the Live page
// without a backend; production builds leave it out.
const simulated = import.meta.env.DEV ? Number(new URLSearchParams(window.location.search).get("simulate")) : 0;
if (simulated > 0) {
  const { simulate } = await import("./dev/simulate.ts");
  simulate(simulated);
}

void session.restore();

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <BrowserRouter>
      <App />
    </BrowserRouter>
  </StrictMode>,
);
