<h1><img src="docs/assets/docker-web-logo.svg" alt="" width="46" height="46" align="middle"> Docker Web</h1>

[![E2E line coverage](https://raw.githubusercontent.com/EduardoLZevallos/docker-web/coverage-badge/e2e-coverage.svg)](https://github.com/EduardoLZevallos/docker-web/actions/workflows/release.yml?query=branch%3Amain)

A read-only viewer for one Docker host. See networks, attached containers, IP
addresses, and published ports.

![Docker Web topology overview showing containers connected to their Docker networks](docs/assets/topology-overview.png)

*Three demo networks with a container shared by frontend and backend.*

![Selected container details showing network attachment addresses and loopback and wildcard published port bindings](docs/assets/container-details.png)

*The shared container’s network addresses and its loopback and wildcard port bindings.*

![Topology filtered to containers with published host ports](docs/assets/published-ports-filter.png)

*The published-ports filter narrows the graph to the shared container and its two networks.*

## Run

Requires Linux, rootful Docker Engine 28+, Docker Compose v2, and access to the
Docker socket.

Start the stack from a checkout.

```sh
docker compose up --build -d --wait
```

Open <http://127.0.0.1:8080>. Authentication is off by default for this
loopback-only deployment. To enable password sign-in, set either
`DOCKER_WEB_PASSWORD_FILE` or `DOCKER_WEB_PASSWORD_HASH` in the backend
environment. Keep password files outside the repository and mount them
read-only; see the [password and embed deployment guide](docs/homepage-embed.md#password-authentication).
Use HTTPS and secure cookies when exposing the UI beyond loopback.

The Docker socket proxy allowlist, request limits, and environment settings are
documented in the [Topology API guide](docs/topology-api.md#docker-socket-proxy).

Run `docker compose down` to stop the stack. Edit
[`deploy/config/config.yaml`](deploy/config/config.yaml) to change the backend
settings, then run `docker compose up -d --force-recreate backend`.
For named Engines, LAN metadata, and authenticated read-only remote access, see
the [multiple Docker hosts guide](docs/multi-host.md).

## Install from a release

Download a [GitHub release](https://github.com/EduardoLZevallos/docker-web/releases)
bundle and follow the [verification instructions](SECURITY.md#releases-and-verification).
Extract the verified bundle into an empty directory and start it there.

```sh
docker compose pull
docker compose up -d --no-build --wait
```

## Images from main

Every successful merge to `main` publishes the three scanned images to GHCR.
The moving `:main` tags point to the latest successful main commit. Each
commit also has immutable `:sha-<full-commit-sha>` tags for all three images.
Versioned release tags remain available for deployments pinned to a release.

```sh
docker pull ghcr.io/eduardolzevallos/docker-web/web:main
```

[Contributing](CONTRIBUTING.md) · [Topology API](docs/topology-api.md) · [MIT License](LICENSE)

## Embed in Homepage

See [the Homepage embed guide](docs/homepage-embed.md) for exact-origin framing,
an authenticated HTTPS reverse proxy example, and an isolated browser demo.
