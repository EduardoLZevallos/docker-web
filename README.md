<h1><img src="docs/assets/docker-web-logo.svg" alt="" width="46" height="46" align="middle"> Docker Web</h1>

[![E2E line coverage](https://raw.githubusercontent.com/EduardoLZevallos/docker-web/coverage-badge/e2e-coverage.svg)](https://github.com/EduardoLZevallos/docker-web/actions/workflows/release.yml?query=branch%3Amain)

A read-only viewer for one Docker host. See networks, attached containers, IP
addresses, published ports, and recent or live container logs.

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

Container logs can contain credentials and other sensitive output.

The Docker socket proxy allowlist, request limits, and environment settings are
documented in the [Topology API guide](docs/topology-api.md#docker-socket-proxy).

### Planned Compose services

The backend can show Compose services that have no container by reading only
explicit, pre-resolved Compose files. Add sources to `deploy/config/config.yaml`
and mount each source into the backend container read-only at the configured
absolute path. For the base `compose.yaml`, add this under `services.backend.volumes`
in a Compose override file:

```yaml
services:
  backend:
    volumes:
      - type: bind
        source: ./compose-inputs/storefront.yaml
        target: /app/compose-inputs/storefront.yaml
        read_only: true
        bind:
          create_host_path: false
```

Then configure the mounted target path:

```yaml
compose_sources:
  - project: storefront
    path: /app/compose-inputs/storefront.yaml
    active_profiles: [debug]
    # Required only when more than one Docker Engine is configured:
    # host_id: production
```

`host_id` may be omitted for a single Engine (legacy Engine ID `local` or the
one configured named Engine). Multi-Engine setups must select a configured ID
for every source. Service reconciliation uses `(host_id, project, service)`.

The configured file is a single Compose YAML model. Compose interpolation,
anchors/aliases, `include`, YAML merges, and `extends` are unsupported; provide a pre-resolved
file. Files are capped at 1 MiB and 32 sources are accepted. Services with a
matching Docker Compose project and service label are represented only by their
actual containers, including stopped containers and replicas. Unmatched
services are shown separately with no invented network or runtime details.
Services without profiles are default services; profile services are inactive
unless one of their profiles appears in `active_profiles`. Use `"*"` to mark
every profile active. A source error is shown in the UI while Docker inventory
continues to display. In `/api/topology`, these appear as `planned_services`
with host ID, project, service, profile state, profiles, and source fields;
per-source and offline-Engine failures appear in `compose_diagnostics` with the
same host identity.

Project and text search filters include planned entries. Network and published
port filters exclude them because they have no network attachment or port.
The planned profile filter scopes planned entries to default, active-profile,
or inactive-profile services. The status bar counts the visible planned entries
in each of those three states, including inactive-profile services, separately
from containers. Selecting a
planned service keeps its logical project/service identity through refreshes
and filters; when instances appear, the lowest full container ID is the
representative in the graph and details. If the service disappears from a
healthy source and no instances remain, the selection clears with an explanation.
If its source is unavailable, the logical selection is retained and the source
diagnostic explains the gap.

Configured `depends_on` relationships are returned as project-scoped logical
records in `/api/topology` and drawn as directed Compose dependency edges.
Short and long syntax are supported, including the three Compose dependency
conditions. These edges describe configured startup ordering; they do not
indicate runtime health, traffic, or reachability. Under filters, each endpoint
uses the lowest-ID visible replica or its planned-service node when no replica
is visible. The source file and condition appear in service and container
details.

`DOCKER_WEB_COMPOSE_SOURCES` can also supply the same source list as a JSON
array of objects with `project`, `path`, optional `host_id`, and optional
`active_profiles` fields.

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
