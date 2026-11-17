"""The backend's configuration, from `AGENT_TRACES_*` environment variables."""

from __future__ import annotations

import base64
import os
from dataclasses import dataclass
from pathlib import Path
from urllib.parse import urlsplit

from engine import parse_duration


class ConfigError(Exception):
    pass


def _origin(value: str) -> str:
    parts = urlsplit(value)
    if parts.scheme not in ("http", "https") or not parts.netloc or parts.path not in ("", "/"):
        raise ConfigError(f"not an origin: {value}")
    return f"{parts.scheme}://{parts.netloc}"


@dataclass(frozen=True)
class Config:
    origin: str
    """The exact browser origin; sign-in redirects only to `<origin>/oauth/callback`."""
    client_id: str
    """The Application's ID, which is also its public OAuth client ID."""
    api_url: str
    resource: str
    """The OAuth audience of user sessions: the API unless the stack grants another."""
    auth_url: str
    """The OAuth issuer, exactly as its metadata names it."""
    scandal_url: str | None
    scandal_audience: str | None
    spfs_url: str | None
    project: str
    source_project: str
    installation_id: str | None
    app_key: str | None
    """The Application's private JWK, which the replayer signs in with."""
    cookie_key: bytes
    database_url: str
    migrations: str
    bind: str
    run_replayer: bool
    interval: float
    backfill_ns: int
    max_batch_rows: int

    @property
    def secure_cookies(self) -> bool:
        return self.origin.startswith("https://")

    @classmethod
    def from_env(cls) -> Config:
        env = os.environ

        def required(name: str) -> str:
            value = env.get(name)
            if not value:
                raise ConfigError(f"set {name}")
            return value

        api_url = required("AGENT_TRACES_PLATFORM_API_URL").rstrip("/")
        key_file = env.get("AGENT_TRACES_APP_JWK_FILE")
        app_key = Path(key_file).read_text() if key_file else env.get("AGENT_TRACES_APP_JWK_JSON")
        cookie_key = base64.b64decode(required("AGENT_TRACES_BROWSER_COOKIE_KEY"), validate=True)
        if len(cookie_key) != 64:
            raise ConfigError("AGENT_TRACES_BROWSER_COOKIE_KEY must be 64 random bytes in standard base64")
        run_replayer = env.get("AGENT_TRACES_REPLAYER", "on") == "on"
        installation_id = env.get("AGENT_TRACES_INSTALLATION_ID")
        if run_replayer and not (installation_id and app_key):
            raise ConfigError(
                "the replayer needs AGENT_TRACES_INSTALLATION_ID and the Application key"
                " (AGENT_TRACES_APP_JWK_JSON or AGENT_TRACES_APP_JWK_FILE); set AGENT_TRACES_REPLAYER=off to serve only"
            )
        migrations = env.get("AGENT_TRACES_DATABASE_MIGRATIONS", "verify")
        if migrations not in ("apply", "verify"):
            raise ConfigError("AGENT_TRACES_DATABASE_MIGRATIONS is apply or verify")
        project = required("AGENT_TRACES_PROJECT")
        return cls(
            origin=_origin(required("AGENT_TRACES_PUBLIC_ORIGIN")),
            client_id=required("AGENT_TRACES_APP_CLIENT_ID"),
            api_url=api_url,
            resource=env.get("AGENT_TRACES_PLATFORM_RESOURCE_URL", api_url),
            auth_url=required("AGENT_TRACES_PLATFORM_AUTH_URL"),
            scandal_url=env.get("AGENT_TRACES_SCANDAL_URL"),
            scandal_audience=env.get("AGENT_TRACES_SCANDAL_AUDIENCE") or env.get("AGENT_TRACES_SCANDAL_URL"),
            spfs_url=env.get("AGENT_TRACES_SPFS_URL"),
            project=project,
            source_project=env.get("AGENT_TRACES_SOURCE_PROJECT", project),
            installation_id=installation_id,
            app_key=app_key,
            cookie_key=cookie_key,
            database_url=required("AGENT_TRACES_DATABASE_URL"),
            migrations=migrations,
            bind=env.get("AGENT_TRACES_BIND", "127.0.0.1:8081"),
            run_replayer=run_replayer,
            interval=float(env.get("AGENT_TRACES_INTERVAL_SECONDS", "10")),
            backfill_ns=parse_duration(env.get("AGENT_TRACES_BACKFILL", "15m")),
            max_batch_rows=int(env.get("AGENT_TRACES_MAX_BATCH_ROWS", "20000")),
        )
