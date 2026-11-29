# syntax=docker/dockerfile:1

FROM node:26-alpine@sha256:6bd9ab43c0ec0190ca7b2d193906cb8b7edf6e7f4afa43ddeccd6452710bffb5 AS builder

WORKDIR /app
ENV PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1
ENV PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS=1

COPY frontend/docker-web-ui/package.json frontend/docker-web-ui/package-lock.json ./
RUN npm ci --no-audit --no-fund

COPY frontend/docker-web-ui/index.html frontend/docker-web-ui/tsconfig.json frontend/docker-web-ui/vite.config.ts ./
COPY frontend/docker-web-ui/public ./public
COPY frontend/docker-web-ui/src ./src
RUN npm run build

FROM cgr.dev/chainguard/wolfi-base:latest@sha256:f451ed0bb366a673c00f8c785c525714aee443096c7e2376b7b98aa0b74c88d7

RUN apk add --no-cache nginx wget

COPY deploy/web/nginx.conf /etc/nginx/nginx.conf
COPY --from=builder /app/dist /usr/share/nginx/html
COPY LICENSE /usr/share/licenses/docker-web/LICENSE

USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/usr/bin/nginx", "-e", "stderr", "-g", "daemon off;"]
CMD []
