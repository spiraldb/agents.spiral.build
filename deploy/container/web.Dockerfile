# syntax=docker/dockerfile:1
# The built app behind nginx, which forwards /api/ and /oauth/ to the backend.
FROM node:24.14.1-bookworm-slim@sha256:b506e7321f176aae77317f99d67a24b272c1f09f1d10f1761f2773447d8da26c AS build
WORKDIR /build
COPY app/package.json app/package-lock.json ./
RUN npm ci
COPY app ./
RUN npm run build

FROM nginxinc/nginx-unprivileged:stable-alpine@sha256:f5116ed4606f3eb015dd4a8e28cb9b351476dc0ad4bc6e9f93b19cec130cdf03 AS runtime
COPY deploy/container/default.conf.template /etc/nginx/templates/default.conf.template
COPY --from=build /build/dist /usr/share/nginx/html
ARG RELEASE_SHA=unknown
LABEL org.opencontainers.image.revision=$RELEASE_SHA
ENV AGENT_TRACES_BACKEND_ORIGIN=http://127.0.0.1:8081
USER 101:101
EXPOSE 8080
# nginx drains active connections on SIGQUIT.
STOPSIGNAL SIGQUIT
