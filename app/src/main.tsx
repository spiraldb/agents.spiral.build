import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { BrowserRouter } from "react-router-dom";
// Appkit's stylesheet first: it fixes the cascade layer order for both.
import "@spiraldb/appkit/styles.css";
import "@spiraldb/react/styles.css";

import { App } from "./App.tsx";
import "./styles.css";

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <BrowserRouter>
      <App />
    </BrowserRouter>
  </StrictMode>,
);
