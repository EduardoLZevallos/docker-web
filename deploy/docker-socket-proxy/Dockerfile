# syntax=docker/dockerfile:1

FROM cgr.dev/chainguard/wolfi-base:latest@sha256:bfabb3bc945076de490603cd5bd0592c5cc1ae32b5f98450816754a08bd0ab3b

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
