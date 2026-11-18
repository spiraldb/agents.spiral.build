# syntax=docker/dockerfile:1
# The Rust backend: sign-in, the app's reads, replayer control and the replayer role.
FROM rust:1.98.0-slim-bookworm@sha256:1469a27c125cb5a3aebfa4f4e4665d935b02fb72cc093b2c974b3d740e43f157 AS build
WORKDIR /build
# The image's toolchain is the one rust-toolchain.toml pins, so that file stays out: it would make
# rustup fetch clippy and rustfmt, which a release build does not use.
COPY Cargo.toml Cargo.lock ./
COPY backend/Cargo.toml backend/Cargo.toml
COPY backend/migrations backend/migrations
COPY backend/src backend/src
# The replayer's embedded ScanDAL links libspiral and the C++ runtime. build-images.sh prepares
# the archive with deploy/native-runtime.sh, whose Python is newer than this image's, and passes
# it as the `native` build context.
RUN apt-get update && apt-get install -y --no-install-recommends libstdc++-12-dev \
    && rm -rf /var/lib/apt/lists/*
COPY --from=native . /native
ENV SPIRAL_NATIVE_CACHE_DIR=/native
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    cargo build --release --locked && cp target/release/agent-traces /usr/local/bin/agent-traces

FROM debian:bookworm-slim@sha256:734a72b3d6142a71993b4bc580ca01d8ca687f77a2c422d96a961d3376b179bc AS runtime
# Spiral's endpoints are verified against the system roots.
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /usr/local/bin/agent-traces /usr/local/bin/agent-traces
ARG RELEASE_SHA=unknown
LABEL org.opencontainers.image.revision=$RELEASE_SHA
USER 65532:65532
ENV AGENT_TRACES_BIND=0.0.0.0:8081
EXPOSE 8081
# The backend stops its replayer after the current batch on SIGTERM.
STOPSIGNAL SIGTERM
ENTRYPOINT ["agent-traces"]
CMD ["serve"]
