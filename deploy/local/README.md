# Local PostgreSQL

The backend keeps the replayer's settings and resume state in PostgreSQL. Beside a local Spiral
stack, run one in Docker on `127.0.0.1:5433`:

```bash
docker compose -f deploy/local/compose.yaml up -d
```

`backend/register_app.py` writes `AGENT_TRACES_DATABASE_URL` for it into `data/backend.env`, with
`AGENT_TRACES_DATABASE_MIGRATIONS=apply`, so the backend creates its tables on start. To start
over, remove the volume:

```bash
docker compose -f deploy/local/compose.yaml down -v
```

Two backends may share it: start a second one with `AGENT_TRACES_BIND=127.0.0.1:8082`. It serves
requests while its replayer waits for the first one's lease, and takes over when the first stops.
