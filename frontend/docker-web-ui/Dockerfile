# syntax=docker/dockerfile:1

FROM node:22-alpine@sha256:1314fb30ec37592d5845e5a160d522c0e680972aa534549940b8d73bde88481a AS builder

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

USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/usr/bin/nginx", "-e", "stderr", "-g", "daemon off;"]
CMD []
