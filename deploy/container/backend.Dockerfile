# syntax=docker/dockerfile:1
# The Python backend: sign-in, the app's reads, replayer control and the replayer role.
FROM ghcr.io/astral-sh/uv:0.9.17@sha256:5cb6b54d2bc3fe2eb9a8483db958a0b9eebf9edff68adedb369df8e7b98711a2 AS uv

FROM python:3.12.12-slim-bookworm@sha256:593bd06efe90efa80dc4eee3948be7c0fde4134606dd40d8dd8dbcade98e669c AS runtime
COPY --from=uv /uv /usr/local/bin/uv
WORKDIR /app
ENV UV_COMPILE_BYTECODE=1 UV_LINK_MODE=copy UV_PYTHON_DOWNLOADS=never
COPY pyproject.toml uv.lock .python-version ./
RUN uv sync --frozen --no-dev --no-install-project
COPY backend backend
ARG RELEASE_SHA=unknown
LABEL org.opencontainers.image.revision=$RELEASE_SHA
USER 65532:65532
ENV PATH=/app/.venv/bin:$PATH AGENT_TRACES_BIND=0.0.0.0:8081
EXPOSE 8081
STOPSIGNAL SIGTERM
CMD ["python", "backend/server.py"]
