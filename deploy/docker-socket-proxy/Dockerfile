# syntax=docker/dockerfile:1

FROM cgr.dev/chainguard/wolfi-base:latest@sha256:08fde33c72c0d405d41a7176291e445d12572ce9adc8fe494aa0be6e92f826a5

RUN apk add --no-cache nginx curl \
    && addgroup -S -g 10001 dockerproxy \
    && mkdir -p /run/docker-api \
    && chown 0:10001 /run/docker-api \
    && chmod 0710 /run/docker-api

COPY deploy/docker-socket-proxy/nginx.conf /etc/nginx/nginx.conf
COPY deploy/docker-socket-proxy/entrypoint.sh /usr/local/bin/docker-socket-proxy-entrypoint
COPY LICENSE /usr/share/licenses/docker-web/LICENSE
RUN chmod 0755 /usr/local/bin/docker-socket-proxy-entrypoint

USER 0:10001
ENTRYPOINT ["/usr/local/bin/docker-socket-proxy-entrypoint"]
CMD []
