# The Agents Worker

A Cloudflare Worker is the app's public origin. It serves the built page (`../app/dist`), holds
each browser's Spiral session and every Spiral credential, and forwards the API to the backend
(`ORIGIN_URL`, the Cloud Run service in [deploy/gcp](../deploy/gcp/README.md)) with the token each
request may use. The page never holds a token.

## Routes

The session routes are the ones `@spiraldb/appkit`'s `SpiralApp` expects:

| Route | What it does |
| --- | --- |
| `POST /oauth/cookie/login` | Form fields `returnTo` and `prompt` (`select_account` or `consent`). Checks `Origin`, then starts the authorization code flow with PKCE. |
| `GET /oauth/cookie/callback` | Redeems the code, reads the user, their Organization and its profile, and seals the session. |
| `POST /oauth/cookie/logout` | Checks `Origin`, revokes the refresh token, clears the cookie. |
| `GET /session` | Always 200 with appkit's `SessionResponse`: `anonymous`, `expired` or `signed-in` with the installation's state and the Projects (own first, then the sample data). 503 only when Spiral cannot be reached. |
| `/api/*` | Forwarded to the backend with `Authorization: Bearer` (below). Changes need the page's own `Origin`. |
| `POST /v1/*` | Agents' OTLP exports, forwarded as they are, without cookies. |

Everything else is the page, with `index.html` for any address the page routes.

**Sign-in** is standard OAuth with `openid-client`: the authorization code flow with PKCE as the
Application's confidential client, authenticating with `private_key_jwt` and the Application's
key (`APP_PRIVATE_JWK`). The tokens, the user and the Organization are sealed (`jose`, `dir` +
`A256GCM` under `SESSION_SECRET`) into an HttpOnly, `SameSite=Lax`, `__Host-` cookie, split into
chunks when large. A sign-in lasts up to seven days. The Worker refreshes the access token while
serving any request within a minute of its expiry and writes the renewed cookie on that response;
Spiral keeps the replaced refresh token valid for 60 seconds, so two tabs refreshing at once both
succeed. A refused refresh, or one that returns another account, ends the session (`expired`).

**Which token a request carries.**

- `/api/projects/{project}/...` for a Project in `DEMO_PROJECTS`: reads only (`GET`, `HEAD`), for
  anyone, with the installation's token narrowed to that one Project and read scopes. The Worker
  gets it as the Application (`client_credentials`), then as the installation (`jwt-bearer`, with
  `client_id` the installation), then exchanges it (RFC 8693) with an `authorization_details`
  restriction of type `spiral:access` (ADR 087). The demo's replayer controls carry the user's
  token instead, since only the app's administrators may use them.
- `/api/projects/{project}/...` for any other Project: the signed-in user's token, else 404, so a
  visitor cannot tell a private Project from a missing one.
- `GET /api/sessions/{id}`: finds the Project holding a session, trying the one the page names in
  `?project=` first, then the caller's own Projects, then the sample data, and answers with the
  first that has it and its `project`. Nothing found is 404.
- `/api/viewer`, `/api/new-projects*`: the signed-in user's token, else 401.

Tokens the Worker gets for itself are kept per isolate until a minute before they expire.

Invocation logs are off (`wrangler.jsonc`): they record each request's URL, and the callback's
carries the authorization code.

## Configuration

`wrangler.jsonc` holds the public settings; replace its placeholders, or pass them with `--var`
as the deploy workflow does:

| Variable | Value |
| --- | --- |
| `SPIRAL_AUTH_URL`, `SPIRAL_API_URL` | The issuer and the API, also the tokens' audience |
| `SPIRAL_SCANDAL_AUDIENCE` | ScanDAL's audience when it differs from the API's |
| `SPIRAL_CLIENT_ID` | The Application's id |
| `SPIRAL_INSTALLATION_ID` | The app's own installation, which reads the sample data |
| `DEMO_PROJECTS` | JSON `[{"id": ..., "name": ...}]`: the Projects anyone may read |
| `ORIGIN_URL` | The backend's URL |
| `HOST_REDIRECTS` | JSON `{"former.host": "https://current.origin"}`: hostnames whose every request, exports included, redirects (308) to the same path on the current origin. Optional. |

Secrets, set once per Worker with `wrangler secret put`:

| Secret | Value |
| --- | --- |
| `APP_PRIVATE_JWK` | The Application's private JWK (`data/app-key.json`) |
| `SESSION_SECRET` | 32 random bytes, standard base64: `openssl rand -base64 32` |

The Application must list `<origin>/oauth/cookie/callback` among its redirect URIs, which
`backend/register_app.py` registers.

## Develop and test

`backend/register_app.py` writes `.dev.vars` for a local stack. Then:

```bash
npm install
npm run dev        # wrangler dev on http://127.0.0.1:8787
npm test           # vitest, with a mock issuer, platform and backend
npm run typecheck
```

The app's Vite server (port 3100) forwards the Worker's routes to it, so sign-in returns to the
Worker's callback through the page's own origin.

## Deploy

The deploy workflow's `worker` job builds the page and runs `wrangler deploy` after the backend's
release. It runs once these exist (an operator sets them up; nothing here creates them):

- a Cloudflare account, its id as the repository variable `CLOUDFLARE_ACCOUNT_ID`, and a
  `cloudflare` environment with an API token allowed to deploy Workers (`CLOUDFLARE_API_TOKEN`)
  and the variables `SPIRAL_CLIENT_ID`, `SPIRAL_INSTALLATION_ID`, `DEMO_PROJECTS` and
  `ORIGIN_URL`;
- the Worker's two secrets;
- a route or custom domain for `agents.spiral.build`.

**Cutting over from the nginx service.** Register the new callback, deploy the Worker on a
temporary hostname and check sign-in and the sample data there, apply `deploy/gcp/service.yaml`
(the backend alone) to the Cloud Run service, then move `agents.spiral.build` to the Worker.
