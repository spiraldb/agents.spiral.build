import raw from "../agent-traces-app.json";

/** Written by `replayer/register_app.py`: the Application and the endpoints the app talks to. */
export interface AppConfig {
  clientId: string;
  projectId: string;
  /** Where the app is served; sign-in redirects only here. */
  origin: string;
  /** The API as the browser reaches it, which is also its token audience. */
  apiUrl: string;
  authUrl: string;
  /** The ScanDAL server the app reads tables through. */
  scandalUrl: string;
  /** The audience ScanDAL accepts tokens for; a local ScanDAL server keeps the hosted one. */
  scandalAudience: string;
  scopes: string[];
}

export const config: AppConfig = raw;

export const TABLES = {
  observations: "observations_live",
  activity: "session_activity_live",
  progress: "replay_progress",
} as const;
