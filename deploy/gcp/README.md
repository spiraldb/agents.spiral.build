# Deploy Agents to Cloud Run

One Cloud Run service runs two containers: `web` (nginx, port 8080, the ingress) serves the built
app and forwards `/api/`, `/oauth/` and `/v1/` to `backend` (port 8081), a sidecar that signs
users in, serves the app's reads, takes agents' OpenTelemetry exports and stores state in Cloud
SQL for PostgreSQL. A second service, `<service>-replayer`, runs the same backend image as the
replayer alone. Spiral owns sign-in, the Application, its installation and the Tables.

Every step below is for an operator.

## What to create first

1. **Spiral.** Decide the live project (a project with a Worker pool; Spiral-managed pools run
   fold Tasks since 2026-11-17; production's is `agent-traces-recovery-545686`) and load the
   replay source into it with `copy_source.py` and `build_pool.py` ([README](../../README.md)).
   Then, signed in as an owner of the project's Organization:

   ```bash
   uv run backend/register_app.py --project <LIVE_PROJECT> \
     --name "Agent Traces" --origin https://agents.spiral.build \
     --scandal-url https://scandal.spiraldb.dev
   cargo build --release
   auth="$(mktemp -d)/auth.json"
   SPIRAL_AUTH_FILE="$auth" uv run spiral login --org <ORGANIZATION>
   env -i HOME="$HOME" PATH="$PATH" AGENT_TRACES_SETUP_TOKEN="$(jq -r .tokens.access_token "$auth")" \
     bash -c 'set -a; source data/backend.env; exec target/release/agent-traces setup'
   rm -r "${auth%/*}"
   ```

   This registers the callback `https://agents.spiral.build/oauth/cookie/callback`, the scopes,
   and the public half of a new Application key, and approves the installation. Run it in a
   checkout without a local stack's `data/`: it writes `data/backend.env` and reuses an existing
   `data/app-key.json`. Keep the key only long enough to store it in Secret Manager.

   `setup` creates `events`, its fold and maintenance Automations and its rollups; rerun it to
   add what an older setup lacks. Spiral runs an
   Automation as the user or workload that created it, so `setup` acts with a user's access token
   rather than as the installation. The token must be one `auth.spiraldb.com` issued, which the
   current SDK's `spiral login` obtains: `setup` reads tables through ScanDAL, whose credential
   exchange there rejects the WorkOS token that a login saved by an older SDK holds. A separate
   `SPIRAL_AUTH_FILE` leaves your saved login alone.
2. **GCP project resources** in one project and region:
   - an Artifact Registry Docker repository;
   - a Cloud SQL for PostgreSQL instance and a user, with the Cloud SQL Admin API on, and a
     database that user owns. From PostgreSQL 15 on, only a database's owner may create tables in
     `public`, as the migrations do, so create it signed in as that user (`CREATE DATABASE`, for
     example through the Cloud SQL Auth Proxy);
   - a runtime service account with Cloud SQL Client and Secret Manager Secret Accessor on the
     three secrets below;
   - Secret Manager secrets `agent-traces-app-jwk` (the private JWK from `data/app-key.json`),
     `agent-traces-cookie-key` (64 random bytes, standard base64: `openssl rand -base64 64 | tr -d '\n'`)
     and `agent-traces-database-url`
     (`host=/cloudsql/PROJECT:REGION:INSTANCE dbname=... user=... password=...`).
3. **Database schema.** Apply `backend/migrations/` once, before the first revision: run the
   backend once with `AGENT_TRACES_DATABASE_MIGRATIONS=apply` against the database (for example
   from a machine with the Cloud SQL Auth Proxy). Revisions then start with `verify`, so a
   release whose migrations differ fails before it takes traffic. Schema changes are a separate
   operator step.
4. **The first revisions.** Build and push the images (`deploy/container/build-images.sh` and
   `deploy/gcp/publish-image.sh`), fill in `deploy/gcp/service.yaml` and
   `deploy/gcp/replayer.yaml` with their digests and the values above, and create the app's
   service and the replayer's:

   ```bash
   gcloud run services replace deploy/gcp/service.yaml --project=<PROJECT> --region=<REGION>
   gcloud run services replace deploy/gcp/replayer.yaml --project=<PROJECT> --region=<REGION>
   ```

   Make both public (`allUsers` as Cloud Run Invoker): the app enforces Spiral sign-in and
   authorization, and the replayer's service answers only `/api/readiness`, which a release
   probes. The replayer's template disables CPU throttling and keeps one instance: it works
   between requests. Check `/api/readiness`, sign in, and start the replayer from the demo's
   Overview.

   **Keep the app's service at one instance, or turn on session affinity.** The backend signs in
   as the Application's public client. Spiral revokes a public client's whole sign-in when a
   refresh token it already rotated comes back. Within one instance, parallel requests share one
   renewal; two instances renewing the same session at once sign the person out. Set
   `run.googleapis.com/maxScale: "1"` in `service.yaml`, or
   `gcloud run services update <SERVICE> --session-affinity`, until the Worker (#28), whose
   authenticated client gets the issuer's 60 s reuse grace, holds the session.
5. **DNS.** Map `agents.spiral.build` to the service (a Cloud Run domain mapping or a load
   balancer) and wait for its certificate. The origin must equal `AGENT_TRACES_PUBLIC_ORIGIN` and
   the Application's registered callback exactly. The app's former hostname,
   `agent-traces.spiral.build`, keeps its domain mapping; `web` redirects it to the origin.

## Demo search

The Sessions page searches only the demo. If the selected range has no indexed turns, the app searches top-level prompts in `events`.
If Vertex AI fails, the app can still search words in indexed turns.

The dedicated replayer starts the indexer by default. The indexer waits for `traces` and a nonempty `pool_traces`.
The app and the replayer use Vertex AI in `spiral-agent-traces` and `us-east4` by default.
The variables `AGENT_TRACES_VERTEX_PROJECT` and `AGENT_TRACES_VERTEX_REGION` override these defaults.

### Prepare semantic search

1. Check that the runtime accounts and the operator can use `gemini-embedding-001` in the target project.
2. Set `AGENT_TRACES_INDEXER=off` on the replayer before the first pool import.
3. Run `target/release/agent-traces setup` with the operator environment from step 1 of the initial setup.
4. For a local import, set `AGENT_TRACES_VERTEX_TOKEN` to a short-lived Google Cloud access token.
5. Run `target/release/agent-traces embed-pool` with the same operator environment.
6. Set `AGENT_TRACES_INDEXER=on` on the replayer after the import.
7. Check the replayer logs for the number of indexed turns.
8. In the demo, search for a known prompt in Sessions.
9. After a pool change, repeat the import before the next replayer restart.

## Enable releases from GitHub

Create a `gcp` environment in the repository, restricted to `main`, with these variables:

| Variable | Value |
| --- | --- |
| `GCP_PROJECT`, `GCP_REGION`, `GCP_CLOUD_RUN_SERVICE` | The service's coordinates |
| `GCP_ARTIFACT_REGISTRY` | `REGION-docker.pkg.dev/PROJECT/REPOSITORY` |
| `GCP_WORKLOAD_IDENTITY_PROVIDER` | `projects/NUMBER/locations/global/workloadIdentityPools/POOL/providers/PROVIDER` |
| `GCP_DEPLOY_SERVICE_ACCOUNT` | The deploy service account's email |
| `AGENT_TRACES_PUBLIC_ORIGIN` | `https://agents.spiral.build` |

Federate GitHub's OIDC issuer `https://token.actions.githubusercontent.com`, mapping
`google.subject=assertion.sub` and `attribute.repository_id=assertion.repository_id`, with a
provider condition that admits only this repository's deploy workflow on `main`:

```cel
assertion.repository == 'spiraldb/agents.spiral.build' &&
assertion.ref == 'refs/heads/main' &&
assertion.event_name in ['workflow_run', 'workflow_dispatch'] &&
assertion.workflow_ref == 'spiraldb/agents.spiral.build/.github/workflows/deploy.yml@refs/heads/main' &&
assertion.environment == 'gcp'
```

Pin the repository by ID rather than name once it is known (`assertion.repository_id`). The ID
survives a rename, but `workflow_ref` and the deploy job's `github.repository` guard carry the
name: renaming the repository skips deploys until both name the new one. Grant the deploy service
account Artifact Registry Writer on the repository, Cloud Run Developer on the
service and Service Account User on the runtime account, and grant the federated principal set
Workload Identity User on the deploy account.

## How a release works

`.github/workflows/deploy.yml` starts when CI passes on a push to `main`, or by hand. It pins
`main`'s newest commit with a passing CI push run, by ancestry, and `release.py preflight` skips
the release when the service already serves that commit or refuses a commit that does not
descend from it. It builds both images, smoke-tests the pair, pushes them, and pins the digests
the push reported. `release.py release` then reads the serving configuration, changes only the
two images and the release label, and stages a revision with a `candidate-<sha>` tag and no
traffic. It probes the candidate's `/api/readiness` and `/`, moves all traffic to it, probes the
public origin, and moves traffic back to the previous revision if that fails. Finally it removes
the tag, so the old revision scales to zero.

It then releases `<GCP_CLOUD_RUN_SERVICE>-replayer` the same way, after its own preflight, with the
backend image alone,
probing its `/api/readiness`. Once its old revision scales to zero and gives up the PostgreSQL
lease, the new revision's replayer, which waited for it, takes over and pauses the replay: start
it again from Admin. So the replayer's preflight also skips a commit that changes
nothing the replayer runs since the commit its service serves: the backend image's inputs, without
the modules only the app's routes and operator commands use (`RELEASE_PATHS` in the workflow). A
manual run with `replayer` checked releases it regardless. Without that service, the app's service runs the replayer, as before the split.
