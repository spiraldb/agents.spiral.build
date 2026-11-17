"""Browser sign-in through the backend, so the browser never holds a Spiral token.

The backend runs the authorization code flow with PKCE on the Application's public client
registration. After the callback it checks that the user's token works for this Application's
active installation in the user's Organization, then seals the session, the access token and the
refresh grant in separate host-only HttpOnly cookies. One sign-in lasts up to seven days.

Each API request opens the access cookie and calls Spiral with that same delegated credential, so
every read and permission check runs as the user intersected with the installation. When the
access token expires, the browser asks `/api/browser/session` to redeem the refresh grant.
Cookie-authenticated changes must come from the app's own origin.
"""

from __future__ import annotations

import base64
import hashlib
import json
import secrets
import time
import uuid
from dataclasses import dataclass
from urllib.parse import urlencode

import httpx
import spiral
from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.ciphers.aead import AESGCM
from cryptography.hazmat.primitives.kdf.hkdf import HKDF
from fastapi import APIRouter, Form, HTTPException, Request, Response
from fastapi.responses import HTMLResponse, RedirectResponse

from config import Config
from settings import log

WEEK = 7 * 24 * 3600
LOGIN, SESSION, ACCESS, GRANT = "at_login", "at_session", "at_access", "at_grant"
# `tables:write` lets the permission check report whether the user can write the live table, which
# decides who may steer the replayer; the backend uses the token only to read and check.
USER_SCOPES = "openid profile email projects:read catalog:read tables:read tables:write"
# Renew an access token this long before it expires.
ACCESS_MARGIN = 30


def _b64(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def _unb64(text: str) -> bytes:
    return base64.urlsafe_b64decode(text + "=" * (-len(text) % 4))


class Sealer:
    """Encrypts and authenticates cookie values; each cookie's name is bound into its seal."""

    def __init__(self, key: bytes) -> None:
        derived = HKDF(algorithm=hashes.SHA256(), length=32, salt=None, info=b"agent-traces cookies").derive(key)
        self.aead = AESGCM(derived)

    def seal(self, name: str, value: dict, expires: int) -> str:
        nonce = secrets.token_bytes(12)
        body = json.dumps({**value, "exp": expires}).encode()
        return _b64(nonce + self.aead.encrypt(nonce, body, name.encode()))

    def open(self, name: str, sealed: str | None) -> dict | None:
        if not sealed:
            return None
        try:
            raw = _unb64(sealed)
            value = json.loads(self.aead.decrypt(raw[:12], raw[12:], name.encode()))
        except Exception:  # noqa: BLE001 - any unreadable cookie is no cookie
            return None
        return value if value.get("exp", 0) > time.time() else None


@dataclass(frozen=True)
class Caller:
    """A signed-in user and their delegated access token, for one request."""

    user: str
    organization: str
    token: str

    def client(self, config: Config) -> spiral.Client:
        """A Spiral client with this user's credential, and nothing else."""
        return spiral.Client(
            api_url=config.api_url,
            token=self.token,
            auth_url=config.auth_url,
            scandal_url=config.scandal_url,
            spfs_url=config.spfs_url,
        )


class Auth:
    def __init__(self, config: Config) -> None:
        self.config = config
        self.sealer = Sealer(config.cookie_key)
        self.callback = f"{config.origin}/oauth/callback"
        self.http = httpx.Client(timeout=15, follow_redirects=False)
        self._metadata: dict | None = None

    def metadata(self) -> dict:
        if self._metadata is None:
            base = self.config.auth_url.rstrip("/")
            response = self.http.get(f"{base}/.well-known/oauth-authorization-server")
            response.raise_for_status()
            metadata = response.json()
            if metadata.get("issuer") != self.config.auth_url:
                raise RuntimeError("the auth server's issuer differs from AGENT_TRACES_PLATFORM_AUTH_URL")
            self._metadata = metadata
        return self._metadata

    def _resources(self) -> list[tuple[str, str]]:
        resources = [self.config.resource]
        if self.config.scandal_audience and self.config.scandal_audience not in resources:
            resources.append(self.config.scandal_audience)
        return [("resource", resource) for resource in resources]

    def _cookie(self, response: Response, name: str, value: str, max_age: int, *, lax: bool = False) -> None:
        response.set_cookie(
            name,
            value,
            max_age=max(0, max_age),
            path="/",
            secure=self.config.secure_cookies,
            httponly=True,
            samesite="lax" if lax else "strict",
        )

    def _clear(self, response: Response, *names: str) -> None:
        for name in names:
            response.delete_cookie(name, path="/", secure=self.config.secure_cookies, httponly=True)

    def same_origin(self, request: Request) -> bool:
        return request.headers.get("origin") == self.config.origin

    def _tokens(self, form: dict) -> dict:
        response = self.http.post(
            self.metadata()["token_endpoint"],
            data={**form, "client_id": self.config.client_id, "resource": [r for _, r in self._resources()]},
        )
        if response.status_code != 200:
            raise HTTPException(401, "Spiral did not issue a token")
        issued = response.json()
        if str(issued.get("token_type", "")).lower() != "bearer" or not issued.get("access_token"):
            raise HTTPException(401, "Spiral issued an unexpected token")
        return issued

    def _verify(self, token: str) -> tuple[str, str]:
        """The user and Organization a token signs in, once it has this Application's active
        installation in that Organization."""
        client = spiral.Client(api_url=self.config.api_url, token=token, auth_url=self.config.auth_url)
        try:
            installation = client.apps.get_user_installation().installation
        except spiral.SpiralError as error:
            raise HTTPException(401, "the token was not accepted") from error
        if (
            installation is None
            or installation.application_id != self.config.client_id
            or installation.status != "active"
        ):
            raise HTTPException(403, "Agent Traces is not installed for your Organization")
        userinfo = self.http.get(self.metadata()["userinfo_endpoint"], headers={"authorization": f"Bearer {token}"})
        if userinfo.status_code != 200 or not userinfo.json().get("sub"):
            raise HTTPException(401, "the token names no user")
        return str(userinfo.json()["sub"]), installation.organization_id

    def _signed_in(self, response: Response, issued: dict, session: dict) -> dict:
        """Seal a token response into the session's cookies; return the session's description."""
        now = int(time.time())
        access_expiry = min(now + int(issued.get("expires_in", 300)), session["exp"])
        self._cookie(response, SESSION, self.sealer.seal(SESSION, session, session["exp"]), session["exp"] - now)
        self._cookie(
            response,
            ACCESS,
            self.sealer.seal(ACCESS, {"token": issued["access_token"], "marker": session["marker"]}, access_expiry),
            access_expiry - now,
        )
        if issued.get("refresh_token"):
            grant = {"token": issued["refresh_token"], "marker": session["marker"]}
            self._cookie(response, GRANT, self.sealer.seal(GRANT, grant, session["exp"]), session["exp"] - now)
        return {
            "user": session["user"],
            "organization": session["organization"],
            "project": self.config.project,
            "accessExpiry": access_expiry,
            "sessionExpiry": session["exp"],
        }

    def caller(self, request: Request) -> Caller:
        """The signed-in user of a request, with a current access token, or 401."""
        session = self.sealer.open(SESSION, request.cookies.get(SESSION))
        access = self.sealer.open(ACCESS, request.cookies.get(ACCESS))
        if not session or not access or access.get("marker") != session["marker"]:
            raise HTTPException(401, "sign in with Spiral")
        if access["exp"] - ACCESS_MARGIN < time.time():
            raise HTTPException(401, "renew the session")
        return Caller(session["user"], session["organization"], access["token"])

    def router(self) -> APIRouter:
        router = APIRouter()

        @router.post("/oauth/cookie/login")
        def login(request: Request, return_to: str = Form("/"), prompt: str = Form("")) -> Response:
            if not self.same_origin(request):
                raise HTTPException(403, "sign in from the app")
            state, verifier = secrets.token_urlsafe(24), secrets.token_urlsafe(48)
            challenge = _b64(hashlib.sha256(verifier.encode()).digest())
            target = return_to if return_to.startswith("/") and not return_to.startswith("//") else "/"
            params = [
                ("response_type", "code"),
                ("client_id", self.config.client_id),
                ("redirect_uri", self.callback),
                ("scope", USER_SCOPES),
                ("state", state),
                ("code_challenge", challenge),
                ("code_challenge_method", "S256"),
                *self._resources(),
            ]
            if prompt == "consent":
                params.append(("prompt", "consent"))
            response = RedirectResponse(f"{self.metadata()['authorization_endpoint']}?{urlencode(params)}", 303)
            pending = {"state": state, "verifier": verifier, "return_to": target}
            self._cookie(response, LOGIN, self.sealer.seal(LOGIN, pending, int(time.time()) + 600), 600, lax=True)
            return response

        @router.get("/oauth/callback")
        def callback(request: Request, code: str = "", state: str = "", iss: str = "", error: str = "") -> Response:
            pending = self.sealer.open(LOGIN, request.cookies.get(LOGIN))
            failed = HTMLResponse(
                "<p>Spiral sign-in could not be completed.</p><a href='/'>Back to Agent Traces</a>", 400
            )
            if not pending or error or state != pending["state"] or not code:
                self._clear(failed, LOGIN)
                return failed
            if iss and iss != self.metadata()["issuer"]:
                self._clear(failed, LOGIN)
                return failed
            try:
                issued = self._tokens(
                    {
                        "grant_type": "authorization_code",
                        "code": code,
                        "redirect_uri": self.callback,
                        "code_verifier": pending["verifier"],
                    }
                )
                user, organization = self._verify(issued["access_token"])
            except HTTPException as exception:
                log(f"sign-in failed: {exception.detail}")
                failed.status_code = exception.status_code
                self._clear(failed, LOGIN)
                return failed
            response = RedirectResponse(pending["return_to"], 303)
            session = {
                "marker": uuid.uuid4().hex,
                "user": user,
                "organization": organization,
                "exp": int(time.time()) + (WEEK if issued.get("refresh_token") else int(issued.get("expires_in", 300))),
            }
            self._signed_in(response, issued, session)
            self._clear(response, LOGIN)
            return response

        @router.get("/api/browser/session")
        def session(request: Request, response: Response) -> dict:
            """The session, renewing its access token from the refresh grant when it is due."""
            session = self.sealer.open(SESSION, request.cookies.get(SESSION))
            if not session:
                raise HTTPException(401, "sign in with Spiral")
            access = self.sealer.open(ACCESS, request.cookies.get(ACCESS))
            if access and access.get("marker") == session["marker"] and access["exp"] - ACCESS_MARGIN > time.time():
                return {
                    "user": session["user"],
                    "organization": session["organization"],
                    "project": self.config.project,
                    "accessExpiry": access["exp"],
                    "sessionExpiry": session["exp"],
                }
            grant = self.sealer.open(GRANT, request.cookies.get(GRANT))
            if not grant or grant.get("marker") != session["marker"]:
                raise HTTPException(401, "sign in with Spiral")
            issued = self._tokens({"grant_type": "refresh_token", "refresh_token": grant["token"]})
            if (session["user"], session["organization"]) != self._verify(issued["access_token"]):
                raise HTTPException(401, "the account changed; sign in again")
            issued.setdefault("refresh_token", grant["token"])
            return self._signed_in(response, issued, session)

        @router.delete("/api/browser/session", status_code=204)
        def logout(request: Request) -> Response:
            if not self.same_origin(request):
                raise HTTPException(403, "sign out from the app")
            grant = self.sealer.open(GRANT, request.cookies.get(GRANT))
            response = Response(status_code=204)
            if grant and self.metadata().get("revocation_endpoint"):
                try:
                    self.http.post(
                        self.metadata()["revocation_endpoint"],
                        data={
                            "token": grant["token"],
                            "token_type_hint": "refresh_token",
                            "client_id": self.config.client_id,
                        },
                    )
                except httpx.HTTPError:
                    pass  # The cookies still go; the grant expires with its lifetime.
            self._clear(response, SESSION, ACCESS, GRANT)
            return response

        return router
