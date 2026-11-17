"""Register the Agent Traces web app as an Application, install it for the project, and write the
configuration the app reads, `app/agent-traces-app.json`.

Run it against the stack the app will read from, signed in as an owner of the project's
Organization, who approves the installation. It reuses an Application of the same name that
already allows `--origin`, so it is safe to rerun. The defaults are the hosted endpoints; the
README gives the values for a local stack.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path

import spiral
from spiral.services.apps.wire import (
    AppsApplicationConfiguration,
    AppsInstallationGrant,
    AppsInstallationProjects,
    AppsInstallationRequest,
    AppsInstallationReview,
    AppsListApplicationsRequest,
)

from settings import add_project_arguments, client, log

SCOPES = ["projects:read", "catalog:read", "tables:read"]
CONFIG = Path(__file__).resolve().parent.parent / "app" / "agent-traces-app.json"


def application_id(spiral_client: spiral.Client, project: str, name: str, origin: str) -> str:
    redirect = f"{origin}/"
    for application in spiral_client.apps.list_applications_items(project, AppsListApplicationsRequest()):
        if application.configuration.name != name:
            continue
        if redirect not in (application.configuration.redirect_uris or []):
            raise SystemExit(
                f"the Application '{name}' ({application.id}) does not allow {origin}; pass another --name"
            )
        log(f"reusing the Application {application.id}")
        return application.id
    application = spiral_client.apps.create_application(
        project,
        AppsApplicationConfiguration(
            name=name,
            enabled=True,
            scopes=SCOPES,
            redirect_uris=[redirect],
            allowed_cors_origins=[origin],
        ),
    )
    log(f"registered the Application {application.id}")
    return application.id


def install(spiral_client: spiral.Client, project: str, application: str) -> None:
    projects = AppsInstallationProjects(all=False, project_ids=[project])
    installation = spiral_client.apps.request_installation(
        AppsInstallationRequest(application_id=application, projects=projects, scopes=SCOPES)
    )
    if installation.status != "active":
        installation = spiral_client.apps.review_installation(
            installation.id,
            AppsInstallationReview(approve=True, requested=AppsInstallationGrant(projects=projects, scopes=SCOPES)),
        )
    log(f"installation {installation.id}: {installation.status}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    add_project_arguments(parser)
    parser.add_argument("--name", default="Agent Traces (dev)")
    parser.add_argument("--origin", default="http://127.0.0.1:3100", help="where the app is served, without a path")
    parser.add_argument(
        "--api-url", default="https://api.spiraldb.dev", help="the API as the browser reaches it, and its audience"
    )
    parser.add_argument("--auth-url", default="https://auth.spiraldb.com")
    parser.add_argument(
        "--scandal-url", default="https://scandal.spiraldb.dev", help="the ScanDAL server the app reads through"
    )
    parser.add_argument("--scandal-audience", help="the audience ScanDAL accepts, if not --scandal-url")
    args = parser.parse_args()

    spiral_client = client()
    application = application_id(spiral_client, args.project, args.name, args.origin)
    install(spiral_client, args.project, application)
    config = {
        "clientId": application,
        "projectId": args.project,
        "origin": args.origin,
        "apiUrl": args.api_url,
        "authUrl": args.auth_url,
        "scandalUrl": args.scandal_url,
        "scandalAudience": args.scandal_audience or args.scandal_url,
        "scopes": SCOPES,
    }
    CONFIG.write_text(json.dumps(config, indent=2) + "\n")
    log(f"wrote {CONFIG}")


if __name__ == "__main__":
    main()
