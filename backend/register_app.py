"""Register the Agents Application, give it a signing key, and install it for the project.

Run it against the stack the backend will use, signed in as an owner of the project's
Organization, who approves the installation. It is safe to rerun: it finds the Application by
name and brings its callback, scopes and key up to date.

- Users sign in through the backend at `<origin>/oauth/cookie/callback` on the Application's public
  client registration. Spiral uses the scopes from sign-in to propose the installation grant.
- The replayer signs in as the Application with a private key and acts as the installation. The
  key lives in `data/app-key.json` (git ignores `data/`); its public half is registered here. In
  production, store the private key in Secret Manager instead.

It writes `data/backend.env` with the backend's settings for this stack, including a new
cookie-sealing key on first run. The defaults are the hosted endpoints; the README gives a local
stack's.
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import secrets
from pathlib import Path

import spiral
from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric import ec
from spiral.services.apps.wire import (
    AppsApplicationConfiguration,
    AppsInstallationGrant,
    AppsInstallationProjects,
    AppsInstallationRequest,
    AppsInstallationReview,
    AppsListApplicationsRequest,
)

from settings import add_project_arguments, client, log

# Users read; the installation, which the replayer acts as, also ingests, and finds and runs fold Tasks.
# It publishes the tables it creates in tenant Projects (Catalog publish needs `catalog:write`).
SCOPES = [
    "projects:read",
    "catalog:read",
    "catalog:write",
    "tables:read",
    "tables:write",
    "compute:read",
    "compute:run",
]
DATA = Path(__file__).resolve().parent.parent / "data"
KEY = DATA / "app-key.json"
ENV = DATA / "backend.env"


def _b64(value: int) -> str:
    return base64.urlsafe_b64encode(value.to_bytes(32, "big")).rstrip(b"=").decode()


def application_key() -> dict:
    """The Application's private JWK, created on first use."""
    if KEY.exists():
        return json.loads(KEY.read_text())
    private = ec.generate_private_key(ec.SECP256R1())
    numbers = private.private_numbers()
    public = {"crv": "P-256", "kty": "EC", "x": _b64(numbers.public_numbers.x), "y": _b64(numbers.public_numbers.y)}
    digest = hashes.Hash(hashes.SHA256())
    digest.update(json.dumps(public, separators=(",", ":"), sort_keys=True).encode())
    kid = base64.urlsafe_b64encode(digest.finalize()).rstrip(b"=").decode()
    jwk = {**public, "d": _b64(numbers.private_value), "kid": kid, "alg": "ES256", "use": "sig"}
    DATA.mkdir(exist_ok=True)
    KEY.write_text(json.dumps(jwk))
    os.chmod(KEY, 0o600)
    log(f"created the Application key {kid} in {KEY}")
    return jwk


def public_jwk(jwk: dict) -> dict:
    return {name: jwk[name] for name in ("kty", "crv", "x", "y", "kid", "alg", "use")}


def ensure_application(spiral_client: spiral.Client, project: str, name: str, origin: str, key: dict) -> str:
    listed = spiral_client.apps.list_applications_items(project, AppsListApplicationsRequest())
    existing = next((a for a in listed if a.configuration.name == name), None)
    previous = (existing.configuration.jwks or {}).get("keys", []) if existing else []
    configuration = AppsApplicationConfiguration(
        name=name,
        enabled=True,
        scopes=SCOPES,
        # `/oauth/callback` is the backend's callback before appkit's routes; keeping it registered
        # lets this run before or after the deploy that moves sign-in to `/oauth/cookie/callback`.
        redirect_uris=[f"{origin}/oauth/cookie/callback", f"{origin}/oauth/callback"],
        allowed_cors_origins=[origin],
        jwks={"keys": [*(k for k in previous if k.get("kid") != key["kid"]), public_jwk(key)]},
    )
    if existing is None:
        application = spiral_client.apps.create_application(project, configuration)
        log(f"registered the Application {application.id}")
        return application.id
    spiral_client.apps.put_application(existing.id, configuration)
    log(f"updated the Application {existing.id}")
    return existing.id


def install(spiral_client: spiral.Client, project: str, application: str) -> str:
    projects = AppsInstallationProjects(all=False, project_ids=[project])
    installation = spiral_client.apps.request_installation(
        AppsInstallationRequest(application_id=application, projects=projects, scopes=SCOPES)
    )
    approved = installation.approved
    if installation.status == "requested":
        # A request for exactly this grant needs only the owner's approval; a review that restates
        # it conflicts.
        installation = spiral_client.apps.approve_installation(installation.id)
    elif installation.status != "active" or approved is None or set(approved.scopes) != set(SCOPES):
        installation = spiral_client.apps.review_installation(
            installation.id,
            AppsInstallationReview(approve=True, requested=AppsInstallationGrant(projects=projects, scopes=SCOPES)),
        )
    log(f"installation {installation.id}: {installation.status}")
    return installation.id


def write_env(values: dict[str, str]) -> None:
    previous = {}
    if ENV.exists():
        for line in ENV.read_text().splitlines():
            if "=" in line and not line.startswith("#"):
                name, _, value = line.partition("=")
                previous[name] = value
    # Keep the sealing key across runs, so existing browser sessions stay valid.
    values["AGENT_TRACES_BROWSER_COOKIE_KEY"] = (
        previous.get("AGENT_TRACES_BROWSER_COOKIE_KEY") or base64.b64encode(secrets.token_bytes(64)).decode()
    )
    ENV.write_text("".join(f"{name}={value}\n" for name, value in values.items()))
    os.chmod(ENV, 0o600)
    log(f"wrote {ENV}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    add_project_arguments(parser)
    parser.add_argument("--name", default="Agent Traces (dev)")
    parser.add_argument("--origin", default="http://127.0.0.1:3100", help="where the app is served, without a path")
    parser.add_argument("--api-url", default="https://api.spiraldb.dev", help="the API, also the users' token audience")
    parser.add_argument("--auth-url", default="https://auth.spiraldb.com", help="the OAuth issuer")
    parser.add_argument("--scandal-url", help="the ScanDAL server for users' reads and operator commands")
    parser.add_argument("--scandal-audience", help="the audience that ScanDAL server accepts, if not --scandal-url")
    parser.add_argument(
        "--spfs-url", default="https://spfs.spiraldb.dev", help="the SPFS endpoint of the replayer's embedded ScanDAL"
    )
    parser.add_argument("--database-url", default="postgresql://agent_traces:agent_traces@127.0.0.1:5433/agent_traces")
    args = parser.parse_args()

    spiral_client = client()
    key = application_key()
    application = ensure_application(spiral_client, args.project, args.name, args.origin, key)
    installation = install(spiral_client, args.project, application)
    values = {
        "AGENT_TRACES_PUBLIC_ORIGIN": args.origin,
        "AGENT_TRACES_APP_CLIENT_ID": application,
        "AGENT_TRACES_INSTALLATION_ID": installation,
        "AGENT_TRACES_APP_JWK_FILE": str(KEY),
        "AGENT_TRACES_PROJECT": args.project,
        "AGENT_TRACES_PLATFORM_API_URL": args.api_url,
        "AGENT_TRACES_PLATFORM_AUTH_URL": args.auth_url,
        "AGENT_TRACES_SPFS_URL": args.spfs_url,
        "AGENT_TRACES_DATABASE_URL": args.database_url,
        "AGENT_TRACES_DATABASE_MIGRATIONS": "apply",
    }
    for name, value in (
        ("AGENT_TRACES_SCANDAL_URL", args.scandal_url),
        ("AGENT_TRACES_SCANDAL_AUDIENCE", args.scandal_audience),
    ):
        if value:
            values[name] = value
    write_env(values)


if __name__ == "__main__":
    main()
