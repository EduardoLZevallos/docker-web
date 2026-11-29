# Docker Web

A read-only Docker network topology viewer for a single Linux host. The
backend queries the local Docker daemon through a private, deny-by-default
Unix-socket proxy. The production viewer is a static Vite build served by
nginx on loopback, with `/api/*` proxied to the Rust backend on the same origin.

## Production quickstart

Prerequisites:

- Linux with Docker Engine 28 or newer and Docker Compose v2. Docker 28+ is
  required for the expected loopback-only published-port behavior.
- Access to the rootful Docker socket at `/var/run/docker.sock`, normally by
  running Docker as root or as a user in the `docker` group.
- Outbound access to the image registries and package repositories on the
  first build. Installing from a release bundle only requires GHCR access.
- Port `8080` free on `127.0.0.1`. Port `5173` is reserved for the development
  and demo Vite server and is not used by this deployment.
- `backend/Cargo.lock` present in the checkout. The backend image builds with
  `cargo build --locked` and will reject a missing or stale lockfile.

Start the stack:

```sh
docker compose up --build
```

Or run it detached:

```sh
docker compose up --build -d
docker compose ps
```

Open <http://127.0.0.1:8080> and verify the loopback health endpoint:

```sh
curl -fsS http://127.0.0.1:8080/api/health
```

A healthy response includes `"status":"healthy"` and `"docker":true`. The
compose healthchecks also cover the socket proxy, backend, and web container.

Stop the stack and remove its compose-owned network and private socket volume:

```sh
docker compose down -v --remove-orphans
```

The default Compose project is `docker-web`. To test the deployment without
reading your host inventory, run the isolated [production smoke](#production-smoke).

## Services

| Service | Purpose | Exposure |
| --- | --- | --- |
| `docker-socket-proxy` | Private allowlisted Docker API proxy over a Unix socket | No ports; reads the host socket read-only |
| `backend` | Rust API using `/run/docker-api/docker.sock` | No host ports; internal port `3000` |
| `web` | Static Vite build plus same-origin `/api/*` proxy | `127.0.0.1:8080` only |

The real host Docker socket is mounted only into `docker-socket-proxy`, and
read-only. The backend mounts only the shared named volume
`docker-api-socket` read-only. The web container mounts neither the host socket
nor the private socket volume. There is no Docker TCP listener.

The proxy has no network interface other than loopback and runs as UID/GID
`0:10001` with all capabilities dropped. Its private socket is mode `0660` in a
`root:10001` directory of mode `0710`. The backend runs as UID/GID `10001`, and
web nginx runs as a non-root user; both also drop all capabilities.

## Docker API policy

The proxy is deny-by-default and accepts only `GET` requests for the client
operations the backend uses. The client is configured for API version `1.44`.
The proxy accepts the following versioned and unversioned paths, and forwards
each to its fixed API `1.44` upstream path:

- `GET /_ping` or `GET /v1.44/_ping`
- `GET /containers/json` or `GET /v1.44/containers/json` (query arguments are
  preserved; the backend sends `all=true`)
- `GET /networks` or `GET /v1.44/networks`

Every other path is forbidden, and every non-`GET` method is rejected. There
are no container create/start/stop/delete routes, no image, exec, volume, or
system routes, and no Docker TCP endpoint.

## Configuration

The compose stack mounts [`deploy/config/config.yaml`](deploy/config/config.yaml)
into the backend at `/app/config/config.yaml`. The production defaults use the
private socket, bind the backend only inside the compose network, poll every 30
seconds, and disable demo mode.

After editing the config, recreate the backend:

```sh
docker compose up -d --force-recreate backend
```

Use `DOCKER_HOST_SOCKET_PATH` to point the proxy at a non-default host socket
path, for example:

```sh
DOCKER_HOST_SOCKET_PATH=/run/user/1000/docker.sock docker compose up --build
```

The supported deployment is a standard rootful Docker daemon. A nonstandard
socket must be accessible to the proxy's configured UID/GID; rootless Docker
is not covered by release tests. Recreate the proxy if the daemon replaces the
socket inode. A read-only bind mount does not enforce a read-only Docker API;
the proxy's allowlist is what restricts requests from the backend.

## Verification

Inspect the resolved compose model and check the loopback bind:

```sh
docker compose config
curl -fsS http://127.0.0.1:8080/api/config
curl -fsS http://127.0.0.1:8080/api/topology
```

The only published listener should be loopback:

```sh
ss -ltnp | grep ':8080'
```

Test the proxy boundary through its private Unix socket without mutating Docker:

```sh
docker compose exec -T docker-socket-proxy curl -sS --unix-socket /run/docker-api/docker.sock \
  -o /dev/null -w '%{http_code}\n' http://localhost/v1.44/_ping
docker compose exec -T docker-socket-proxy curl -sS --unix-socket /run/docker-api/docker.sock \
  -o /dev/null -w '%{http_code}\n' http://localhost/v1.44/images/json
```

The first request should return `200`; the out-of-scope read should return
`403`.

## Production smoke

Run the isolated DinD acceptance smoke from the repository root. It requires an
available outer Docker daemon and Docker Engine 28+; the test starts a private
DinD daemon for all application resources and cleans up its owned resources.

```sh
bash backend/tests/run_production_smoke.sh build
```

The release workflow uses the same smoke in `prebuilt` mode: it loads the
candidate image archives into the private daemon and verifies their image IDs
before startup. No production service is started on the outer daemon.

## E2E coverage in CI

The `CI required` check includes two independent source-line coverage gates:

| Suite | Measured baseline | CI minimum |
| --- | ---: | ---: |
| Rust API against isolated Docker | 311/371 (83.83%) | 83% |
| Chromium UI against the real API and isolated Docker | 3,328/3,534 (94.17%) | 94.17% |

Unit tests, mocked-browser tests, and the production smoke do not contribute
to either percentage. The CI job summaries show the measurements and attach
JSON reports. The thresholds in [CI](.github/workflows/ci.yml) cause the check
to fail if new code drops either percentage below its minimum. See the
[backend](backend/tests/e2e_assets/README.md) and
[frontend](frontend/docker-web-ui/README.md) instructions to reproduce them.

## Known single-host limitations

- One local Docker daemon per deployment. Remote Docker hosts, multiple
  contexts, Swarm managers, and Docker TCP endpoints are not supported.
- No built-in authentication, authorization, TLS, or multi-user isolation. Keep
  the published listener on loopback. For remote operator access, use an SSH
  tunnel (`ssh -L 8080:127.0.0.1:8080 host`) or place an HTTPS reverse proxy
  with authentication and access controls in front of it; terminate TLS and
  restrict who can reach it. Do not expose the unauthenticated listener directly
  to a network.
- The viewer reads the whole local Docker daemon inventory: all containers,
  networks, addresses, and published-port metadata visible to that daemon, not
  a filtered per-user or per-project subset.
- Discovery is polling only; there is no Docker event stream or historical
  timeline.
- The proxy is an allowlist for the current read-only API needs, not a general
  Docker socket proxy. New backend Docker API calls require an explicit proxy
  and documentation change.
- Builds need `backend/Cargo.lock` and registry access. Runtime does not need
  outbound network access beyond the local Docker socket path.

## Development

- Backend E2E and demo fixture: [`backend/tests/e2e_assets/README.md`](backend/tests/e2e_assets/README.md)
- Frontend development and browser E2E: [`frontend/docker-web-ui/README.md`](frontend/docker-web-ui/README.md)

The development and demo paths use Vite on port `5173` and are separate from
the production compose stack.

## Release bundle

Download `docker-web-vX.Y.Z.tar.gz` and `SHA256SUMS` from the same
[GitHub release](https://github.com/EduardoLZevallos/docker-web/releases). Verify
the archive according to [SECURITY.md](SECURITY.md) before extracting it into
an empty directory, then run:

```sh
sha256sum --check --ignore-missing SHA256SUMS
tar -xzf docker-web-vX.Y.Z.tar.gz
docker compose pull
docker compose up -d --no-build --wait
```

The bundle contains `compose.yaml`, `deploy/config/config.yaml`, and `LICENSE`. Release
images are published for `linux/amd64` and `linux/arm64`. The Compose release
images are `ghcr.io/eduardolzevallos/docker-web/backend`,
`ghcr.io/eduardolzevallos/docker-web/web`, and
`ghcr.io/eduardolzevallos/docker-web/docker-socket-proxy`. Verify the release
archive and image digests against the associated GitHub release and attestations
before deployment. For upgrades, keep local configuration changes separately
and use the Compose file from the new verified release.

## License

Docker Web is licensed under the [MIT License](LICENSE).
