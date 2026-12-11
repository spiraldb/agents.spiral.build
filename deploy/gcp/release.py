"""Stage and promote the app's images on an already configured Cloud Run service.

    release.py preflight   # print deploy=true|false for GITHUB_OUTPUT
    release.py release     # stage a tagged candidate with no traffic, probe it, then promote it

Runtime settings (environment, secrets, Cloud SQL, scaling) belong to the operator: a release
reads the serving configuration and changes only the two images and the release label. It never
moves the service to a commit that is not a descendant of the serving one. If the public origin
fails after promotion, it moves all traffic back to the previous revision.

The app's service runs a `web` and a `backend` container; the replayer's service runs a
`backend` alone, which answers only its readiness. A release swaps the images of the containers
the service has, and probes what that service serves.

Configuration comes from the environment: GCP_PROJECT, GCP_REGION, GCP_CLOUD_RUN_SERVICE,
AGENT_TRACES_PUBLIC_ORIGIN, RELEASE_SHA, and for `release` WEB_IMAGE and BACKEND_IMAGE as
digest-pinned references. RELEASE_PATHS, if set, holds the git pathspecs of what the service
runs, separated by whitespace: `preflight` then skips a commit that changes none of them.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

RELEASE_LABEL = "agent-traces-release-sha"
DIGEST = re.compile(r"^[a-z0-9.-]+-docker\.pkg\.dev/\S+@sha256:[0-9a-f]{64}$")
SHA = re.compile(r"^[0-9a-f]{40}$")


class ReleaseError(Exception):
    pass


def env(name: str) -> str:
    value = os.environ.get(name, "")
    if not value:
        raise ReleaseError(f"set {name}")
    return value


def gcloud(*args: str) -> str:
    command = ["gcloud", *args, f"--project={env('GCP_PROJECT')}", f"--region={env('GCP_REGION')}", "--quiet"]
    result = subprocess.run(command, capture_output=True, text=True, timeout=900)
    if result.returncode != 0:
        raise ReleaseError(f"gcloud {args[0]} {args[1]} failed: {result.stderr.strip()[-500:]}")
    return result.stdout


def describe() -> dict:
    return json.loads(gcloud("run", "services", "describe", env("GCP_CLOUD_RUN_SERVICE"), "--format=json"))


def serving_revision(service: dict) -> str:
    """The one revision serving all traffic; a release starts only from that state."""
    full = [t for t in service.get("status", {}).get("traffic", []) if t.get("percent") == 100]
    if len(full) != 1 or not full[0].get("revisionName"):
        raise ReleaseError("no single revision serves all traffic; settle the service by hand first")
    return full[0]["revisionName"]


def scaled_to_zero(service: dict) -> bool:
    """Whether the service runs no instances by choice, as a stopped replayer does: manual scaling
    with none. Cloud Run then shuts down whatever instance serves a revision moved to."""
    annotations = service["metadata"].get("annotations", {})
    return (
        annotations.get("run.googleapis.com/scalingMode") == "manual"
        and annotations.get("run.googleapis.com/manualInstanceCount") == "0"
    )


def revision_sha(revision: str) -> str:
    described = json.loads(gcloud("run", "revisions", "describe", revision, "--format=json"))
    return described["metadata"].get("labels", {}).get(RELEASE_LABEL, "")


def probe(url: str, attempts: int = 30) -> None:
    """Wait until `url` answers 200."""
    for _ in range(attempts):
        try:
            with urllib.request.urlopen(url, timeout=10) as response:
                if response.status == 200:
                    return
        except (urllib.error.URLError, TimeoutError):
            pass
        time.sleep(5)
    raise ReleaseError(f"{url} did not answer 200")


def is_ancestor(older: str, newer: str) -> bool:
    return subprocess.run(["git", "merge-base", "--is-ancestor", older, newer], capture_output=True).returncode == 0


def changes_any(older: str, newer: str, paths: list[str]) -> bool:
    """Whether a file the pathspecs `paths` match differs between two commits."""
    result = subprocess.run(["git", "diff", "--quiet", older, newer, "--", *paths], capture_output=True, text=True)
    if result.returncode not in (0, 1):
        raise ReleaseError(f"git diff {older} {newer} failed: {result.stderr.strip()[-500:]}")
    return result.returncode == 1


def preflight() -> None:
    sha = env("RELEASE_SHA")
    serving_sha = revision_sha(serving_revision(describe()))
    if serving_sha == sha:
        print("deploy=false")
        return
    is_labelled = bool(SHA.match(serving_sha))
    if is_labelled and not is_ancestor(serving_sha, sha):
        raise ReleaseError(f"{sha} does not descend from the serving {serving_sha}; refusing to move backwards")
    paths = os.environ.get("RELEASE_PATHS", "").split()
    if paths and is_labelled and not changes_any(serving_sha, sha, paths):
        print(f"{sha} changes nothing the service runs since the serving {serving_sha}", file=sys.stderr)
        print("deploy=false")
        return
    print("deploy=true")


def candidate_spec(service: dict, previous: str, name: str, tag: str) -> dict:
    """The serving configuration with the new images and release label, as a tagged revision
    named `name` with no traffic beside `previous`."""
    sha = env("RELEASE_SHA")
    images = {name: env(f"{name.upper()}_IMAGE") for name in container_names(service)}
    for image in images.values():
        if not DIGEST.match(image):
            raise ReleaseError(f"not a digest-pinned Artifact Registry image: {image}")
    spec = {key: service[key] for key in ("apiVersion", "kind", "spec")}
    spec["metadata"] = {
        key: service["metadata"][key]
        for key in ("name", "namespace", "labels", "annotations")
        if key in service["metadata"]
    }
    template = spec["spec"]["template"]
    template.setdefault("metadata", {})["name"] = name
    template["metadata"].setdefault("labels", {})[RELEASE_LABEL] = sha
    containers = template["spec"]["containers"]
    for container in containers:
        if container.get("name") in images:
            container["image"] = images[container["name"]]
    spec["spec"]["traffic"] = [
        {"revisionName": previous, "percent": 100},
        {"revisionName": name, "percent": 0, "tag": tag},
    ]
    return spec


def container_names(service: dict) -> list[str]:
    """The app's containers the service runs: `web` and `backend`, or `backend` alone."""
    names = sorted(
        c.get("name") for c in service["spec"]["template"]["spec"]["containers"] if c.get("name") in ("web", "backend")
    )
    if names not in (["backend", "web"], ["backend"]):
        raise ReleaseError("the service needs containers named web and backend, or backend alone")
    return names


def release() -> None:
    service_name, sha, origin = env("GCP_CLOUD_RUN_SERVICE"), env("RELEASE_SHA"), env("AGENT_TRACES_PUBLIC_ORIGIN")
    service = describe()
    previous = serving_revision(service)
    name = f"{service_name}-{sha[:12]}-{int(time.time()) % 100000}"
    tag = f"candidate-{sha[:12]}"
    with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as handle:
        json.dump(candidate_spec(service, previous, name, tag), handle)
    gcloud("run", "services", "replace", handle.name)
    tagged = describe()
    url = next(t["url"] for t in tagged["status"]["traffic"] if t.get("tag") == tag)
    print(f"staged {name} at {url}", file=sys.stderr)
    serves_app = "web" in container_names(service)
    probe(f"{url}/api/readiness")
    if serves_app:
        probe(f"{url}/")
    gcloud("run", "services", "update-traffic", service_name, f"--to-revisions={name}=100")
    if scaled_to_zero(service):
        print(f"{service_name} runs no instances by its scaling; nothing to probe", file=sys.stderr)
    else:
        try:
            probe(f"{origin if serves_app else tagged['status']['url']}/api/readiness", attempts=12)
        except ReleaseError:
            gcloud("run", "services", "update-traffic", service_name, f"--to-revisions={previous}=100")
            raise
    # An untagged revision without traffic scales to zero and gives up the replay lease.
    gcloud("run", "services", "update-traffic", service_name, f"--remove-tags={tag}")
    print(f"promoted {name} ({sha})", file=sys.stderr)


def main() -> int:
    command = sys.argv[1] if len(sys.argv) > 1 else "release"
    try:
        {"preflight": preflight, "release": release}[command]()
    except (ReleaseError, KeyError) as error:
        print(f"::error::{error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
