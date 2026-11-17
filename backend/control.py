"""`/api/replayer`: the replayer's settings and status, and changes to them.

Anyone signed in may read them. Changing them takes the user's own authority over the live table:
the user must be able to read `observations_live` and hold `table:write` on its Project, as the
platform's permission check reports for that same user. The replayer itself writes as the
installation; this check decides only who may steer it.
"""

from __future__ import annotations

import time

import spiral
from fastapi import APIRouter, HTTPException, Request
from pydantic import BaseModel, Field
from spiral.services.authorization.wire import AuthorizationPermissionBatchRequest

from auth import Auth, Caller
from config import Config
from db import Store
from settings import BRANCH, LIVE

PERMISSION = "table:write"
# How long a permission decision serves the same user's later status reads.
DECISION_SECONDS = 30


class Change(BaseModel):
    running: bool | None = None
    sessionsPerMinute: float | None = Field(default=None, gt=0, le=600)  # noqa: N815 - wire name
    realtimeMinutes: float | None = Field(default=None, ge=0, le=1440)  # noqa: N815 - wire name


def router(config: Config, auth: Auth, store: Store) -> APIRouter:
    routes = APIRouter()
    decisions: dict[str, tuple[float, bool]] = {}

    def can_change(caller: Caller, *, fresh: bool = False) -> bool:
        cached = decisions.get(caller.token)
        if cached and not fresh and cached[0] > time.time():
            return cached[1]
        client = caller.client(config)
        try:
            # Reading the table first: a hidden table stops here, before any Project probe.
            client.project(config.project).branch(BRANCH).table(LIVE)
            batch = client.authorization.check_permissions(
                AuthorizationPermissionBatchRequest(permission=PERMISSION, resource_ids=[config.project])
            )
            allowed = bool(batch.decisions) and batch.decisions[0].allowed
        except spiral.SpiralError:
            allowed = False
        decisions.clear() if len(decisions) > 1000 else None
        decisions[caller.token] = (time.time() + DECISION_SECONDS, allowed)
        return allowed

    def describe(caller: Caller) -> dict:
        settings = store.settings(config.project)
        status = store.status(config.project)
        last, holder = status["last_batch"], status["holder"]
        return {
            "running": settings.running,
            "sessionsPerMinute": settings.sessions_per_minute,
            "realtimeMinutes": settings.realtime_minutes,
            "revision": settings.revision,
            "active": bool(holder and holder["active"]),
            "lastBatch": last
            and {
                "batchSeq": last["batch_seq"],
                "rows": last["rows"],
                "ingestedAt": int(last["ingested_at"].timestamp() * 1000),
            },
            "rowsPerMinute": int(status["rows_last_minute"]),
            "canChange": can_change(caller),
        }

    @routes.get("/api/replayer")
    def get_replayer(request: Request) -> dict:
        return describe(auth.caller(request))

    @routes.put("/api/replayer")
    def put_replayer(request: Request, change: Change) -> dict:
        if not auth.same_origin(request):
            raise HTTPException(403, "change the replayer from the app")
        caller = auth.caller(request)
        if not can_change(caller, fresh=True):
            raise HTTPException(404, f"{LIVE} is not writable for you")
        store.update_settings(
            config.project,
            caller.user,
            running=change.running,
            sessions_per_minute=change.sessionsPerMinute,
            realtime_minutes=change.realtimeMinutes,
        )
        return describe(caller)

    return routes
