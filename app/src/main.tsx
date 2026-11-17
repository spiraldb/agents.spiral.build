import { SpiralProvider } from "@spiraldb/react/spiral";
import { BrowserAuth } from "@spiraldb/sdk";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { BrowserRouter } from "react-router-dom";

import { App } from "./App.tsx";
import { config } from "./config.ts";
import "./styles.css";

const auth = new BrowserAuth({
  clientId: config.clientId,
  redirectUri: `${config.origin}/`,
  scopes: ["openid", "email", "profile", ...config.scopes],
  resources: [config.apiUrl, config.scandalAudience],
  authUrl: config.authUrl,
});

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <SpiralProvider auth={auth} apiUrl={config.apiUrl}>
      <BrowserRouter>
        <App />
      </BrowserRouter>
    </SpiralProvider>
  </StrictMode>,
);
