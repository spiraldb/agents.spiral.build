"""The Agent Traces backend: browser sign-in, the app's reads, replayer control, and the replayer.

    uv run backend/server.py

It serves on `AGENT_TRACES_BIND` (127.0.0.1:8081 by default) behind the web container, which
forwards `/api/` and `/oauth/` to it. Configuration is in `config.py` and the README.
"""

from __future__ import annotations

import os
from contextlib import asynccontextmanager

import psycopg
import uvicorn
from fastapi import FastAPI, HTTPException

import control
import reads
from auth import Auth
from config import Config
from db import Store, migrate
from role import ReplayerRole
from settings import log


def create_app(config: Config) -> FastAPI:
    migrate(config.database_url, config.migrations)
    store = Store(config.database_url)
    auth = Auth(config)
    role = None
    if config.run_replayer:
        # The Application signs in from the environment, as a workload does; user requests always
        # pass their own token, so this credential serves only the replayer.
        os.environ["SPIRAL_CLIENT_ID"] = config.client_id
        os.environ["SPIRAL_PRIVATE_KEY"] = config.app_key or ""
        role = ReplayerRole(config, store)

    @asynccontextmanager
    async def lifespan(_: FastAPI):
        if role:
            role.start()
        yield
        if role:
            log("stopping the replayer after its current batch")
            role.stop()
        store.close()

    app = FastAPI(lifespan=lifespan, docs_url=None, redoc_url=None, openapi_url=None)
    app.include_router(auth.router())
    app.include_router(reads.router(config, auth))
    app.include_router(control.router(config, auth, store))

    @app.get("/api/readiness")
    def readiness() -> dict:
        try:
            migrate(config.database_url, "verify")
        except (psycopg.Error, Exception) as error:  # noqa: BLE001 - readiness reports, it does not raise
            raise HTTPException(503, "the database is not ready") from error
        return {"ready": True}

    @app.middleware("http")
    async def no_store(request, call_next):
        response = await call_next(request)
        response.headers["cache-control"] = "private, no-store"
        response.headers["referrer-policy"] = "no-referrer"
        return response

    return app


def main() -> None:
    config = Config.from_env()
    host, port = config.bind.rsplit(":", 1)
    # One process: the replayer role must not run twice in one instance.
    uvicorn.run(create_app(config), host=host, port=int(port), proxy_headers=True, workers=1)


if __name__ == "__main__":
    main()
