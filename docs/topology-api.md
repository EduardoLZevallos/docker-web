# Topology API

This contract is additive. Existing fields keep their names and meanings; new
nullable fields are always present and use JSON `null` when Docker does not
report a value. New nullable strings that Docker reports as empty or
whitespace-only are normalized to `null`. Legacy string fields are preserved
as-is, including legacy empty strings.

The application exposes these read-only endpoints.

- `GET /api/containers`
- `GET /api/containers/{id}/logs`
- `GET /api/containers/{id}/logs/stream`
- `GET /api/project-logs`
- `GET /api/networks`
- `GET /api/topology`
- `GET /api/topology/events` (authenticated when password protection is enabled)
- `GET /api/config`
- `GET /api/health`

The container object below is used by both `/api/containers` and
`/api/topology.containers`; the network object is used by both `/api/networks`
and `/api/topology.networks`.

## Docker data source and packaging boundary

Discovery uses list endpoints for container, network, and volume topology. A
bounded container inspect path supplies sanitized health state only.
The log endpoints additionally read Docker container logs on the selected engine.

| Backend method | Docker API path | Used for |
| --- | --- | --- |
| `DockerClient::list_containers()` | `GET /containers/json?all=true&size=false` | all containers, including inactive ones |
| Health enrichment | `GET /containers/{64-char-lowercase-hex-id}/json` | health check presence and runtime health/lifecycle status only |
| `DockerClient::list_networks()` | `GET /networks` | all networks and IPAM metadata |
| `DockerClient::list_volumes()` | `GET /volumes` | named volume metadata only |
| Docker event watcher | `GET /events?filters=...` | bounded invalidation hints only |
| `DockerClient::probe_logs()` | `GET /containers/{id}/logs?...&follow=false&tail=0` | log availability probe before a follow stream |
| `DockerClient::container_logs()` | `GET /containers/{id}/logs` | finite history and live follow streams |

The production topology path calls the all-state container, network, and volume
list endpoints concurrently, plus at most two health inspections per engine per
second. The allowlist rejects other inspect paths, query strings, and non-GET
methods. Health response parsing projects only `Config.Healthcheck.Test`,
`State.Status`, and `State.Health.Status`; the command itself is never returned
or logged. Packaging needs
read-only access to the Docker socket/API and the application HTTP port.

Container data comes from the list response:

- `State` -> `container.state`
- `Status` -> `container.status`
- `Ports[]` -> `container.ports[]`
- `NetworkSettings.Networks` -> `container.networks`
- `HostConfig.NetworkMode` -> optional `container.network_mode`
- `Id`, `Names`, `Image`, `Created` -> existing identity fields

Network data comes from the network list response:

- `Id`, `Name`, `Driver`, `Scope`, `Internal`, `Containers` -> existing fields
- `IPAM.Config[]` -> `network.ipam_configs[]`
- the first IPAM config's `Subnet` -> legacy `network.subnet`

`network.containers` may remain empty because the non-verbose list endpoint does
not populate network-side membership. Topology edges are derived from the
container-side attachments instead.

Events never supply inventory data; each event causes the UI to request an
authoritative snapshot.

## Event invalidation and refresh timing

The watcher accepts only container, network, and volume events. It forwards lifecycle
and attachment changes, container renames, network and volume removal, and
`health_status` changes. Health invalidations include only a bounded Docker
resource ID; actor attributes and other raw event payload are discarded. Events
use the configured engine ID, and resource IDs are host-scoped when multiple
engines are configured. A fixed 200 ms debounce window batches up to 32 distinct
invalidations, then requests a topology snapshot. Overflow emits an engine-wide
reconciliation invalidation. Each browser stream gets an immediate
reconciliation event and reconciles again after every stream reconnect. Docker
event streams use the configured Bollard connection and retry after stream
failures with exponential backoff capped at 30 seconds. Since Bollard exposes the
event body but not response headers, the client timeout bounds response-header
connection attempts; a quiet stream triggers reconciliation after a six-second
grace, and a failed established stream reconciles after reconnect. Browser EventSource uses native network retry and bounded retries for
terminal HTTP failures. The one-second authenticated heartbeat closes revoked or
expired sessions.

Periodic polling remains enabled using `discovery_interval` from `/api/config`
(default 30 seconds, configured in `config/config.yaml`) and manual refresh is
available. The 200 ms debounce, one-second auth check, and five-second
handshake deadline are nominal local bounds. Snapshot completion also depends
on Docker availability and the runtime-config/topology HTTP request deadlines;
the polling cadence is not a hard end-to-end freshness guarantee during an
outage.

## Docker socket proxy

The deployment proxy permits only `GET` requests to the versioned and
unversioned ping, container-list, network-list, stats, logs, and exact filtered event paths. Ping and network-list
requests accept no query parameters. Container-list requests accept no query or
exactly `all=true&size=false` or `all=false&size=false`. Unknown paths return
403, other methods return 405, and invalid query parameters return 400. A shared
inventory limiter covers the other permitted requests, including ping. Defaults are 10 requests
per second with a burst of 20. Set `DOCKER_PROXY_RATE_PER_SECOND` and
`DOCKER_PROXY_RATE_BURST` in the deployment environment or `.env` to positive
integers of at most four digits. Metrics use an independent limiter with defaults
of 2 requests per second and burst 1; configure it with
`DOCKER_PROXY_METRICS_RATE_PER_SECOND` and `DOCKER_PROXY_METRICS_RATE_BURST`.
Saturated requests receive 429. Docker
operation failures on backend inventory endpoints return HTTP 503 with the
generic `Docker connection failed` message. Detailed daemon errors remain in
server logs.

Container-log requests accept only full 64-character lowercase hexadecimal
container IDs. Their query must be exactly
`follow=(true|false)&stdout=true&stderr=true&since=0&until=0&timestamps=true&tail=0..1000`,
where `tail` is an integer from 0 to 1000. Container names, short IDs, uppercase
IDs, extra or reordered parameters, and `tail=all` do not match the allowlist and
are rejected.
Log reads share the inventory rate limiter. The log locations disable proxy
buffering and allow a 35-minute read timeout for follow streams.

## Container logs

## Compose project log history

`GET /api/project-logs?engine_id=nas&project=media&services=api,db&limit=200`
returns finite recent tails for real containers on exactly one configured
Engine. `engine_id` and `project` are required ASCII identifiers (1–128 bytes,
alphanumeric first, then alphanumeric, hyphen, or underscore). `services` is
optional and accepts 1–16 distinct service identifiers; periods are also
allowed after the first character. `limit` defaults to 200 and accepts
`1..=1000`. Unknown or repeated parameters and query strings over 4 KiB are
rejected. The UI constructs the query with `URLSearchParams`.

Docker membership is selected once using exact Compose project and service
labels from the selected Engine. Stopped containers are included; one-off
containers, unlabeled services, and planned entries are excluded. The endpoint
does not fall back to another Engine with the same project name. History merges
recent per-source tails by RFC3339 instant, scoped container ID, and local
sequence. Undated lines remain separate and are selected round-robin by source,
then shown in each source's local order. This is a merge of per-container
recent tails, not a global Docker event timeline.

History admits two requests process-wide and reads at most two sources at once.
Inventory is bounded to three seconds, each source to three seconds, and the
whole request to eight seconds. Per-source decoded data is capped at 512 KiB;
the response is capped using serialized JSON bytes at 2 MiB. At most `limit`
entries are returned, with up to 100 undated lines subject to the same total
entry and response limits. `sources` reports `ok`, `truncated`, `unavailable`,
`unsupported`, `timeout`, or `rate_limited`; `complete` is true only when every
selected source reached its tail or EOF without a source limitation or error.
An empty successful tail remains a successful response.

The project viewer supports service and stdout/stderr filters, case-insensitive
literal search over the loaded history, and manual history refresh. Browser
display is bounded to 1,000 lines and 2 MiB of text.

## Compose project log follow

`GET /api/project-logs/stream?engine_id=nas&project=media&services=api,db`
opens an NDJSON follow for the selected Engine and exact project membership.
It accepts the same identifier and service rules as project history; `limit` is
not accepted. The membership snapshot includes only running, paused, and
restarting real containers. A selection over four eligible sources returns
`422 project_source_limit`; a valid project with no eligible source returns
`422 no_follow_sources`.

Each response starts with a `start` event containing the selected Engine,
project, and eligible source IDs/names/services. Each source then reports
`following`, `closed`, `unavailable`, `unsupported`, `timeout`, or
`rate_limited` independently. A `line` carries its source ID, per-source
sequence, parsed timestamp, stream, text, truncation flag, and `late` flag.
Heartbeats arrive every 15 seconds; sessions end after 30 minutes. Up to two
project follow requests are active process-wide, and the existing shared
four-follower Docker budget applies atomically across project and
single-container followers. At most two probe/start attempts are staged at a
time. The browser keeps history and each follow session visibly separate,
limits its in-memory display to 1,000 rows and 2 MiB of text, and offers an
explicit restart because Docker logging may leave a gap across transitions or
reconnects.

`GET /api/containers/{id}/logs` returns a finite snapshot of recent log output.
`{id}` must be a full 64-character lowercase hexadecimal Docker container ID.
The optional `tail` query parameter defaults to `200` and accepts `1..=1000`.
The optional `engine_id` selects a configured Docker engine. Both log endpoints
use the first configured engine when it is omitted (`local` on a default setup).
The response is never cached.

```json
{
  "container_id": "f0d5c0e37a8f4c8d9b7a6e5d4c3b2a10987654321fedcba09876543210abcdef",
  "entries": [
    {
      "timestamp": "2026-11-27T12:34:56.789012345Z",
      "stream": "stdout",
      "line": "server ready",
      "truncated": false
    }
  ],
  "truncated": false,
  "fetched_at": "2026-11-27T12:34:57Z"
}
```

`entries` preserves Docker stream order. `timestamp` is the Docker-provided
RFC3339 timestamp or `null` when the chunk had none. `stream` is one of
`stdout`, `stderr`, `stdin`, or `console`. An entry-level `truncated` is true when
the line exceeded the 64 KiB backend line cap; the response-level `truncated` is
true when any entry was truncated.

`GET /api/containers/{id}/logs/stream` follows logs as NDJSON
(`application/x-ndjson`). It validates `{id}` the same way; `tail` accepts
`0..=1000` with a default of `200`. Each line is one event:

```json
{"type":"line","timestamp":"2026-11-27T12:34:56.789012345Z","stream":"stdout","line":"server ready","truncated":false}
{"type":"heartbeat","at":"2026-11-27T12:34:59Z"}
{"type":"end","reason":"stream_closed"}
{"type":"error","code":"stream_failed","message":"The container log stream failed"}
```

- `line` carries a parsed log entry.
- `heartbeat` is emitted every 15 seconds while no lines are available.
- `end` closes the stream with `stream_closed`, `duration_limit`, or
  `server_shutdown`.
- `error` closes the stream with `stream_failed` or `docker_unavailable`.

A follow session is capped at 30 minutes, and at most four follow streams may run
concurrently. The backend truncates any single rendered line at 64 KiB. The UI
retains at most 1000 lines and 256 KiB of streamed output.

Log endpoints return:

| Status | Code | Meaning |
| --- | --- | --- |
| 400 | `invalid_request` | container ID or `tail` is invalid |
| 404 | `container_not_found` | the engine or container was not found |
| 429 | `docker_rate_limited` | Docker is rate limiting log requests |
| 429 | `too_many_streams` | four follow streams are already active |
| 501 | `logs_unsupported` | the logging driver cannot be read |
| 503 | `docker_unavailable` | Docker is unreachable |

Container logs may contain credentials, tokens, or other sensitive output. The
log endpoints use the same password authentication as the rest of the API when enabled.

## Selected container metrics

The authenticated `GET /api/engines/{engine-id}/containers/{full-id}/metrics`
endpoint performs one bounded stats read for the selected full lowercase
container ID on that configured engine. With no named engines, the engine ID
is `local`; with named engines, the first configured engine is the default
target for generic engine operations. Metrics are available for the implicit
local engine and configured Unix socket engines. Other configured transports
return unavailable without changing topology. In a multi-engine topology, the
UI removes the `<engine-id>:` topology prefix before requesting the raw Docker ID.
It does not alter `/api/topology` or poll containers in the background. The
backend accepts no query string and returns `Cache-Control: no-store`. The
Docker socket proxy permits only the exact read-only
`GET /containers/{full-id}/stats?stream=false&one-shot=false` form (also with
the pinned `/v1.44` prefix). That Docker request has its own configurable rate
bucket; metrics work therefore does not consume the inventory bucket used by
topology and logs.

The response includes `engine_id`, `container_id`, `status`, `sampled_at`, and
`age_ms`. Status is `available`, `stopped`, `unavailable`, or `stale`. Stopped
Docker stats return a canonical ID and a zero sample time; this is reported as
`stopped`. `sampled_at` preserves Docker's timestamp for display, while
`age_ms` measures time since this service received the sample using a
monotonic clock. A future Docker timestamp therefore does not reject a fresh
sample. Replayed identical timestamps do not renew the cached sample's age.
If collection times out, the engine is rate limited, or Docker returns a
server error, the backend may return the most recent sample for the same
engine and container as `stale` for up to 30 seconds. Missing containers,
mismatched Docker IDs, and stopped containers clear that container's cached
values. Container lifecycle events and Docker event-stream reconnection
invalidate cached samples. Each engine has an at-most-one in-flight metrics
request and a bounded cache of at most 128 container entries. The API is
isolated from topology collection by a 2.5-second deadline.

Metric values are omitted when Docker does not report sufficient data:

- `cpu_percent` is `(total_usage_delta / system_cpu_usage_delta) * online_cpus * 100`.
  Both deltas must be nonnegative, the system delta must be positive, and the
  Docker `read`/`preread` timestamps must provide a valid interval. The online
  CPU count comes from Docker, falling back to the length of Docker's per-CPU
  usage vector. A sample without a valid prior delta does not produce a CPU
  estimate.
- `memory_used_bytes` and `memory_limit_bytes` use Docker's memory `usage` and
  `limit`. Used memory subtracts `total_inactive_file` (cgroup v1) or
  `inactive_file` (cgroup v2) only when that cache counter is below usage.
- `network_rx_bytes` and `network_tx_bytes` are byte counters summed across all
  reported interfaces. Missing or overflowing interface counters omit that
  direction. They are totals, not rates.

The Details panel requests metrics only while a running container is selected,
refreshing five seconds after each completed request. Selection changes, a
panel close, or a transition away from running aborts the in-flight request and
timer. A failed refresh can show the last sample as stale until it reaches 30
seconds of age, then the details show unavailable. A whole-topology outage or
selected-engine outage also clears the visible sample and pauses collection. A
metrics error does not clear or delay topology data. Engines that omit the CPU
or memory counters can still report network counters.

## Container object

```json
{
  "id": "f0d5c0e37a8f4c8d9b7a6e5d4c3b2a10987654321fedcba09876543210abcdef",
  "name": "demo-web-1",
  "image": "nginx:1.27-alpine",
  "compose_project": "demo",
  "compose_service": "web",
  "status": "Up 3 minutes",
  "state": "running",
  "health": "healthy",
  "network_mode": "bridge",
  "created": 1764200000,
  "ports": [
    {
      "private": 80,
      "public": 8080,
      "protocol": "tcp",
      "host_ip": "0.0.0.0"
    }
  ],
  "networks": {
    "demo-frontend": {
      "network_id": "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f809",
      "ipv4_address": "172.30.0.2",
      "ipv6_address": null,
      "ip_address": "172.30.0.2",
      "mac_address": "02:42:ac:1e:00:02"
    }
  }
}
```

`compose_project` and `compose_service` are additive nullable metadata derived
from Docker labels `com.docker.compose.project` and
`com.docker.compose.service`. Missing or blank labels are returned as `null`;
non-Compose containers remain in inventory with both fields set to `null`.

### `state`

`state` is the raw Docker container state string from the list endpoint, for
example `running`, `paused`, `restarting`, `created`, `exited`, `dead`, or
`removing`. It is not rewritten or lowercased by the backend. A missing or blank
Docker state becomes `null`.

`status` remains the existing human-readable Docker status string. Clients must
use `state` for machine decisions and must not infer state from `status`.

### `health`

`health` is a separate, sanitized Docker health-check state: `starting`,
`healthy`, `unhealthy`, `no_check` (no configured check), `none` (explicit
`Test: ["NONE"]`), `configured_missing` (check configured but runtime health
state omitted), `unknown` (inspection unavailable or outside the bounded
collection budget), or `stopped`. It never includes the health-check command,
environment, health output, or raw inspect errors. Stopped lifecycle state
overrides cached health. `/api/topology` includes `health_inventory_degraded`
when a running container's state is unknown. The backend inspects at most two
containers per engine per second, limits each inspect to 600 ms and 64 KiB, and
caches results for up to 120 seconds with five-second refresh eligibility.
Sanitized health and lifecycle events invalidate relevant cache entries.

| Docker `state` | Container node | Topology edges |
| --- | --- | --- |
| `running` | yes | yes, for each resolved network attachment |
| `paused` | yes | yes, for each resolved network attachment |
| `restarting` | yes | yes, for each resolved network attachment |
| `created` | yes | no |
| `exited` | yes | no |
| `dead` | yes | no |
| `removing` | yes | no |
| any other value, `null`, or blank | yes | no |

Inactive containers remain visible with their Docker-reported metadata but do
not claim current network participation through topology edges.

### `ports`

`ports` keeps one row per Docker-reported binding. Multiple bindings for the
same container port are preserved as multiple rows. Existing `private`,
`public`, and `protocol` fields are unchanged.

- `private`: container-side port number.
- `public`: host-side port number, or `null` when Docker reports no host
  binding.
- `protocol`: `tcp`, `udp`, or `sctp`.
- `host_ip`: host IP reported by Docker for this binding, or `null` when absent
  or blank.

Port snapshot UI semantics:

- For `running` and `paused` containers, a row with a non-null `public` host
  port is counted and shown as currently published. `host_ip` identifies the
  reported host binding address when present.
- For `restarting`, `created`, `exited`, `dead`, `removing`, unknown, or
  `null` state, port rows are Docker-reported snapshot metadata only. Do not
  label them as actively published, listening, reachable, or running; do not
  count them as active runtime exposure.

### `networks` attachments

`networks` is an object keyed by network name. Each value contains:

- `network_id`: full Docker network ID reported on the container attachment, or
  `null` when absent or blank.
- `ipv4_address`: Docker-reported IPv4 address, or `null` when absent or blank.
- `ipv6_address`: Docker-reported global IPv6 address, or `null` when absent or
  blank.
- `ip_address`: legacy address field, preserved from Docker's IPv4 attachment
  value. It may be an empty string when Docker reports one.
- `mac_address`: existing MAC address field, preserving Docker's value.

## Network object

```json
{
  "id": "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f809",
  "name": "demo-frontend",
  "driver": "bridge",
  "scope": "local",
  "subnet": "172.30.0.0/16",
  "ipam_configs": [
    {
      "subnet": "172.30.0.0/16",
      "gateway": "172.30.0.1"
    }
  ],
  "internal": false,
  "containers": []
}
```

`ipam_configs` is either `null` or an ordered array matching Docker's
`IPAM.Config` order. Each entry always contains `subnet` and `gateway`, using
`null` when Docker reports no value or only blank whitespace. An absent or empty
Docker config list becomes `null`.

`subnet` is the legacy field and remains the first IPAM config's subnet exactly
as previously exposed. `ipam_configs` is the complete structured view.

## Topology object

```json
{
  "containers": [
    {
      "id": "f0d5c0e37a8f4c8d9b7a6e5d4c3b2a10987654321fedcba09876543210abcdef",
      "name": "demo-web-1",
      "image": "nginx:1.27-alpine",
      "status": "Up 3 minutes",
      "state": "running",
      "created": 1764200000,
      "ports": [],
      "networks": {
        "demo-frontend": {
          "network_id": "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f809",
          "ipv4_address": "172.30.0.2",
          "ipv6_address": null,
          "ip_address": "172.30.0.2",
          "mac_address": "02:42:ac:1e:00:02"
        }
      }
    }
  ],
  "networks": [
    {
      "id": "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f809",
      "name": "demo-frontend",
      "driver": "bridge",
      "scope": "local",
      "subnet": "172.30.0.0/16",
      "ipam_configs": [
        {
          "subnet": "172.30.0.0/16",
          "gateway": "172.30.0.1"
        }
      ],
      "internal": false,
      "containers": []
    }
  ],
  "edges": [
    {
      "source": "f0d5c0e37a8f4c8d9b7a6e5d4c3b2a10987654321fedcba09876543210abcdef",
      "target": "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f809",
      "kind": "membership"
    }
  ],
  "compose_dependencies": [
    {
      "host_id": "beta",
      "project": "storefront",
      "source": "/app/compose-inputs/storefront.yaml",
      "source_service": "backend",
      "target_service": "database",
      "condition": "service_healthy"
    }
  ],
  "timestamp": "2026-11-27T12:34:56Z"
}
```

`timestamp` remains an RFC3339 string. Edges are unique and always reference
IDs present in the same response. Membership edges connect a container and
network; namespace configuration edges connect a child container to its parent.

### Edge ID resolution

For each edge-eligible container attachment:

1. If the attachment has a non-blank `network_id`, that full Docker network ID
   is preferred. The edge is emitted only if the same network ID is present in
   the response's network list.
2. If the attachment has no `network_id`, the network name is used as a fallback
   only when exactly one listed network has that name. The edge target is that
   network's full Docker ID.
3. A non-blank attachment ID that is absent from the current network list is
   treated as stale. It is not replaced by a same-name fallback, and no edge is
   emitted.
4. Ambiguous names, missing names, and stale IDs produce no edge rather than a
   dangling or guessed edge.

Container IDs, network IDs, and edge targets use the full Docker IDs reported by
the list endpoints. Short IDs are not synthesized.

### Configured shared network namespaces

`network_mode` comes from the Docker container list's `HostConfig.NetworkMode`.
It reports saved configuration and does not prove which live kernel namespace
a container currently uses. In the private Docker 26.1.4 harness, a running
child kept its original namespace after its parent was stopped and restarted
with the same ID. The parent's live namespace changed. List-only discovery
cannot detect that lifecycle change. A `namespace_share` edge therefore means
the child is configured to share the parent's namespace. It does not mean
their live namespaces currently match.

For an eligible container configured with `network_mode` `container:<id>`,
emit one directional `namespace_share` edge from child to the exact parent ID
when it is present in the same container snapshot and is not the child itself.
Docker may canonicalize a short ID supplied at creation to the parent's full
ID in `HostConfig.NetworkMode`. Use that reported full ID. Do not resolve
names, self references, or missing parents. For this configured mode, report
no independent child network membership or attachment metadata. Do not
attribute the parent's addresses or published ports to the child. A missing
parent omits the edge without creating a dangling reference.

Every edge has a `kind`: `membership` or `namespace_share`. Older clients may
receive payloads without `kind`; they should treat those edges as membership.
Network filters, network member counts, and attachment details use membership
edges only. Filtered graph results retain an edge only when both endpoint nodes
remain visible. The UI labels namespace edges as configured sharing to make
the limits of list-only data clear.

### Configured Compose dependencies

Each configured source produces logical service dependency records in
`compose_dependencies`. A record carries the Docker Engine `host_id`, Compose
project, source file, dependent `source_service`, prerequisite `target_service`, and optional
`condition` (`service_started`, `service_healthy`, or
`service_completed_successfully`). Records are scoped by `(host_id, project,
source_service, target_service)`. Older payloads may omit `host_id`; the UI
interprets that as the legacy local engine. Both short list syntax and long mapping
syntax are supported. Repeated short-form names are deduplicated. A dependency
marked `required: false` may reference a service absent from the source and is
omitted from the graph when no endpoint exists. An undefined required target
is reported in `compose_diagnostics` and produces no partial services or
dependencies. Only one Compose source may be configured per `(host_id,
project)`; duplicate sources for the same engine and project produce a
diagnostic.

These records do not add physical entries to the API `edges` array. The UI
projects one directed `compose_dependency` graph edge per logical pair on the
same host. It uses the lowest full-ID visible replica for each endpoint, or
the corresponding planned-service node when no visible replica exists. It
never resolves a dependency through a matching service on another host. If an
endpoint is absent from the visible topology, that pair has no rendered edge. This keeps configured
ordering distinct from Docker network membership, namespace configuration,
runtime health, and traffic. The UI shows conditions and source file in service
and container details.

## Backwards compatibility

Existing client fields remain available:

- container: `id`, `name`, `image`, `status`, `created`, `ports`, `networks`
- port: `private`, `public`, `protocol`
- attachment: `ip_address`, `mac_address`
- network: `id`, `name`, `driver`, `scope`, `subnet`, `internal`, `containers`

New fields are additive: `container.state`, optional `container.network_mode`, `port.host_ip`,
attachment `network_id`, `ipv4_address`, `ipv6_address`, and
`network.ipam_configs`, and edge `kind`. Consumers that ignore unknown fields
continue to work.


## Named volumes and mounts

`GET /api/topology` also returns `volumes`, `volume_inventory_degraded`, `health_inventory_degraded`, and typed `mount` edges. The backend uses the all-state container, network, and volume list endpoints. It additionally permits exact full lowercase hexadecimal container inspect GETs solely to select health configuration presence and runtime state; all other inspect data is discarded. A volume node is emitted only when the volume list confirms its ID. Docker positively marked anonymous volumes are omitted from the named-volume collection. Mount edges connect a container ID to a volume ID and include `destination` and nullable `read_only`; multiple mount destinations produce separate edges. Bind, tmpfs, and other mounts remain in `container.mounts` for details and never become volume nodes. Host source paths, volume mountpoints, labels, and driver options are omitted.

Container-list mount data is retained for stopped containers as saved configuration. The UI calls a mount current only when the Docker state is running or paused; restarting and other states are presented as configured because list-only data does not prove activity. Docker list responses may not include legacy tmpfs configuration on all Engine versions. Missing or warning-bearing volume inventory sets `volume_inventory_degraded`; the network and container inventory remains available and incomplete mount edges are omitted.

When filters are clear, unmounted named volumes remain visible. With filters active, attached volumes follow the visibility of their containers; unmounted volumes appear only for a text search matching the volume name, and are excluded by network, project, published-port, and profile filters. Mount edges are retained only when both typed endpoints are visible. They are independent of network membership edges. The inventory table remains scoped to containers and networks.

## Reverse-proxy routes

Reverse-proxy discovery is opt-in through `proxy_route_sources` (or the
`DOCKER_WEB_PROXY_ROUTE_SOURCES` JSON environment override). In the supplied
Compose deployment, edit `deploy/config/config.yaml`; `config/config.yaml` is
the standalone/local example. Each source is bound to the default Docker
engine. Traefik uses only allowlisted Docker labels needed for router/service
association and permits one Traefik label source per engine; configure a stable
`proxy_id` (required). `exposed_by_default` (default `true`) must match the Docker provider's
`providers.docker.exposedByDefault` setting. Configure Docker provider
constraints to include the same containers represented by its labels. This
source reads Docker labels only; file/Kubernetes providers and the Traefik
dashboard are not inspected. It assumes `providers.docker.useBindPortIP=false`,
since host-bound published addresses are not used as container target evidence.
Set `traefik.docker.network` when a proxy container joins several networks. TCP
routes require one backtick-quoted literal argument to `HostSNI()` and router
`tls=true`; HTTP routes require one backtick-quoted literal argument to
`Host()`. Multiple NPM domain names remain supported.

Nginx Proxy Manager uses an explicitly mounted, read-only JSON export and an
explicit Docker `network` name in its source setting. The NPM export is limited
to 1 MiB and has this version 1 shape:

For example, these entries can be placed in `deploy/config/config.yaml`:

```yaml
proxy_route_sources:
  - provider: traefik
    proxy_id: traefik-main
    exposed_by_default: false
  - provider: nginx_proxy_manager
    proxy_id: npm-main
    path: /run/docker-web/proxy-exports/npm-export.json
    network: frontend
proxy_route_visibility: []
```

For Compose, set the NPM source path to
`/run/docker-web/proxy-exports/npm-export.json` in
`deploy/config/config.yaml`, then add this read-only directory mount under the
backend service in a Compose override file:

```yaml
services:
  backend:
    volumes:
      - type: bind
        source: ./proxy-exports
        target: /run/docker-web/proxy-exports
        read_only: true
        bind:
          create_host_path: false
```

Create `proxy-exports/` and place `npm-export.json` inside it before starting
Compose. Mounting the directory allows the producer to atomically replace the
export file without the container continuing to read a pinned old inode. The
base deployment does not mount proxy exports or forward proxy-source
environment overrides.

```json
{"schema_version":1,"generated_at":"2026-12-11T12:00:00Z","proxy_hosts":[{"id":12,"enabled":true,"domain_names":["app.example.test"],"forward_scheme":"http","forward_host":"172.20.0.4","forward_port":8080}]}
```

Alternatively, NPM can be read directly from a directory of rendered proxy-host
files. Configure exactly one of `path` or `config_dir`; directory sources require
explicit `proxy_id` and `network`:

```yaml
proxy_route_sources:
  - provider: nginx_proxy_manager
    proxy_id: npm-main
    network: frontend
    config_dir: /run/docker-web/npm-proxy-host
```

Mount NPM's rendered `proxy_host` directory read-only. For example, add this to
a Compose override and point `config_dir` at the target:

```yaml
services:
  backend:
    volumes:
      - type: bind
        source: ./npm-proxy-host
        target: /run/docker-web/npm-proxy-host
        read_only: true
        bind:
          create_host_path: false
```

Directory discovery considers only canonical positive decimal `<id>.conf` files
and supports literal HTTP(S) upstreams using NPM's stock default `/` location.
Custom routing, variables, redirects, regex locations, and non-stock proxy rules
are skipped. Each scan is bounded to 4,000 directory entries, 2,000 candidates,
256 KiB per file, and 4 MiB total. Source status includes `files_seen` and
`files_skipped`, and `observed_at` is the completed scan time. A partial or
racing scan is unavailable; unsupported candidates produce incomplete coverage
when supported routes remain.

Rows may also include a simple path, which is not returned. Credentials,
queries, fragments, non-root URL paths, unknown schema fields, unsupported
versions, and oversized exports are rejected. Exports older than 15 minutes are
retained as stale; timestamps over five minutes in the future are rejected.
Source status is reported in `proxy_route_sources` as fresh, empty, stale,
unavailable, or invalid; a source failure does not fail or erase Docker
topology. File loading uses a bounded descriptor read and request budget.

Each `proxy_routes` row contains provider and proxy identity, route ID,
hostnames, a sanitized upstream scheme/host/port, source and freshness,
enabled state, and resolution (`resolved`, `external`, `unresolved`, or
`ambiguous`). `engine_id` remains the source Engine. `backend` is nullable and
contains the target Engine and topology container ID, plus either a full
network ID for `docker_network_address` evidence or published binding details
for `published_host_binding`. Existing same-Engine container fields remain
populated for attachment matches; cross-Engine published matches leave those
legacy source-Engine fields null. `proxy_route_sources` includes `proxy_id`
for provider source status. Matching source freshness uses Engine, provider,
and proxy ID together.

Matching requires an explicit Docker network, an exact Docker
interface IP, a running container and a matching TCP container port. Hostnames,
container names, and similar values are never matching evidence. Shared
addresses, duplicate route IDs, and multiple matching containers remain
ambiguous. DNS upstreams remain unresolved because DNS is never queried and a
hostname could be a Docker network alias. A numeric address inside a known
Docker subnet without a unique running/port match is unresolved; an address
outside the configured network's known subnets is external. Unsupported Traefik
expressions receive a fixed diagnostic and are not interpreted. Routes are
details only unless the Graph's opt-in Ingress paths toggle is enabled. That
overlay shows configured hostname-to-proxy-to-backend paths and does not imply
traffic or reachability. External numeric upstreams can match a unique
configured Engine LAN address and published TCP binding. Exact normalized host
bindings and same-family wildcard bindings are accepted; duplicate Engine
addresses, multiple owners, and conflicting private ports stay ambiguous.
Published-port rows remain independent of ingress route classification. The UI
follows host, project, and network filters through backend identity; network
filters retain only same-Engine Docker attachment matches.
HTTP and TCP routes that reuse the same proxy and route ID are treated as
ambiguous, so visibility intent cannot accidentally attach to either one.

`proxy_route_visibility` is an explicit handoff for exposure reporting. Entries
are keyed by `engine_id`, `provider`, `proxy_id`, and `route_id`, with
`visibility` set to `lan_only` or `public`. Use the configured Engine ID;
`default` remains an alias for the first configured Engine. Hostnames never
imply visibility.
The same values may be supplied as a JSON array in
`DOCKER_WEB_PROXY_ROUTE_VISIBILITY`. Route/source payloads contain no provider
credentials, and existing API authentication protects these fields.

## Service exposure evidence

`GET /api/topology` includes `exposures`, an array of independently classified
Docker bindings and configured ingress routes. Each row has an `id`, `engine_id`,
nullable resolved `container_id` and `container_name`, nullable `network_name`,
`kind` (`binding` or `ingress`), `classification` (`loopback`, `lan`, `public`,
`unknown`), concise `evidence`, `source`, and `freshness` (`current`, `metadata`,
`unknown`). Docker host bindings retain the original `ports[]` data; ingress rows
retain route hostname/upstream and the proxy route remains separately available
in `proxy_routes[]`.

Every row also has nullable tagged evidence fields. A Docker `binding` row sets
`binding` and leaves `ingress` null; its typed data is `host_ip`,
`published_port`, `private_port`, `protocol`, and `lan_cidr` (null when no
configured LAN subnet matched). An `ingress` row sets `ingress` and leaves
`binding` null; it includes provider, proxy and route IDs, hostnames, upstream
scheme/host/port, configured network, diagnostic, source provenance, and route
freshness. Unresolved ingress rows have a null container identity and remain
visible as unattached evidence under the Unknown filter; they are not assigned
to a guessed container.

A current loopback bind is classified `loopback`. A current specific host address
is `lan` only when it matches a LAN subnet configured for that same Engine.
Subnets from the Engine's LAN configuration are used directly; the optional
`DOCKER_WEB_EXPOSURE_LAN_NETWORKS` JSON array remains available for additional
per-engine CIDRs, for example
`[{"engine_id":"alpha","cidr":"192.168.1.0/24"}]`. `default` remains an
alias for the first configured Engine. Unspecified IPv4/IPv6 addresses
(including IPv4-mapped IPv6 forms) are always `unknown`, even when a configured
CIDR is broad; a CIDR must use the same address family as the specific binding.
Other addresses and missing address information are `unknown`.

Ingress is classified `lan` or `public` only when the matching route has explicit
visibility intent in `proxy_route_visibility`, is enabled, fresh, uniquely
resolved to an active container, and its configured route source is available.
Ambiguous routes and duplicate configured proxy identities have no effective
visibility intent and remain `unknown`. A route from an inactive Traefik label
owner is retained as stale metadata and cannot inherit a live backend resolution.
A failed route source is reported in `proxy_route_sources`; known Docker binding
rows remain available independently. Inactive Docker port rows, when returned
by Docker, are retained as metadata and classify `unknown`. Docker can omit port
rows for stopped containers, so their absence is not evidence that no prior
binding existed.

Exposure categories describe configuration evidence only. The service does not
probe sockets, firewalls, host routing, cloud ingress, or external reachability.
A wildcard bind alone does not establish LAN or public access. Multiple binding
and ingress rows remain separate so one route cannot promote a separate Docker
binding. When filtering by network, Docker bindings follow their container's
network membership; ingress evidence follows only its configured proxy network.

## Host network listener evidence

`GET /api/topology` returns `host_listener_sources` and `host_listeners` separately
from `containers[].ports` and `exposures`. The feature is opt-in. Configure at
most one observer snapshot per Engine. `engine_id: "default"` is a compatibility
alias for the first configured Engine; otherwise use an exact configured Engine
ID. Snapshot `engine_id` values always use the actual Engine ID. The implicit
local Engine ID is `local`.

```yaml
host_listener_sources:
  - engine_id: default
    path: /run/docker-web/listeners.json
```
The default Compose deployment does not require this directory. To opt in,
create a user-owned Compose override and a directory for observer output:

```yaml
services:
  backend:
    volumes:
      - type: bind
        source: ./host-listeners
        target: /run/docker-web
        read_only: true
        bind:
          create_host_path: false
```

Then configure the source path in `deploy/config/config.yaml` and start
Compose with both files. Do not mount `/proc` or give the backend extra Docker
or host privileges. The equivalent
environment override is `DOCKER_WEB_HOST_LISTENER_SOURCES`, a JSON array.

Snapshots are atomically replaced JSON documents with schema version 1 and the
shape `{schema_version, engine_id, generated_at, status, listeners}`. `status`
is `available` or `unavailable`. Each listener record contains
`container_id`, `container_started_at`, `pid`, `process_started_at`,
`namespace_id`, `protocol`, `address`, `address_family`, `port`, and
`socket_state` (`tcp_listen` or `udp_bound`). A producer should set both
container fields to null when ownership cannot be resolved uniquely and must
verify process start identity around socket ownership collection. TCP LISTEN
and UDP bound sockets are distinct states. The backend accepts files up to
256 KiB and 1024 rows, requires an RFC3339 timestamp no more than 120 seconds
old or 30 seconds in the future, and reads only regular files through a bounded
loader. Missing, stale, malformed, oversized, FIFO, or wrong-engine snapshots
are reported as `unavailable`; one invalid row makes the snapshot unavailable.

Source states are `unavailable`, `unknown`, and `observed`. A source is
unavailable while its owning Engine is offline. `observed` with an
empty `host_listeners` array means the observer successfully reported no
listeners. A valid record with no unique owner, ambiguous ownership, no current
container, or failed lifecycle corroboration is retained as a detached row and
sets source state to `unknown`. The API exposes an observer container ID only
when it belongs to the source Engine, matches a current host-network container,
and its
`container_started_at` exactly matches the narrow Docker inspect `State.StartedAt`
projection. Lifecycle and exposed-port hints use the same bounded per-engine
inspect cache as health; unavailable lifecycle evidence never attributes a row. Process
start time must not be later than the snapshot sample time. If it predates the
container `StartedAt` by more than one second, the row is detached as unknown;
this allowance covers process clock/tick rounding only. Exact duplicate records
for the same coherent process and owner collapse to one row. Conflicting duplicate
bind tuples are detached as unknown. These checks prevent stale records from
being carried across a quick container replacement.

Every row includes engine, nullable container ID/name, protocol, bind address,
address family, port, provenance (`observed`, `configured`, or `estimated`),
attribution (`attributed` or `unknown`), optional socket state, sample time, and
description. A bind address describes the socket only; it does not imply that
the address is externally reachable. Unknown attribution is never guessed.

Explicit hints are configured with `host_listener_hints`, for example:

```yaml
host_listener_hints:
  - engine_id: default
    container_name: media-server
    protocol: tcp
    address: 127.0.0.1
    port: 8123
    description: Operator supplied hint
```

Each hint requires exactly one selector, either a full lowercase raw container
ID or an exact stable container name, and is scoped to its stated Engine. Name
hints remain configured across container replacement. A hint only gains a
container association when exactly one current host-network container on that
Engine matches; otherwise its row remains unknown.
Set `DOCKER_WEB_HOST_LISTENER_HINTS` to supply the same array through the
environment.

Docker exposed-port metadata may be included as `estimated` rows only when
`host_listener_estimates_enabled: true` (or
`DOCKER_WEB_HOST_LISTENER_ESTIMATES_ENABLED=true`). Estimates are disabled by
default, have a null bind address, and never count as published mappings or
observed listeners. The UI clears observer rows when the 120-second sample
window expires, even when topology polling is configured less frequently.
Project and network filters follow known container attribution; detached rows
are omitted while a project, network, search, or published-only filter is
active.

## Application references

Containers may declare application dependencies with one label per reference.
The suffix is a 1–64 character reference ID. Values are JSON objects with a
literal IP or ASCII DNS `host`, TCP `port`, and optional `network` and
`target_container`. Unknown or duplicate JSON fields, URLs, credentials, and
invalid hosts are rejected. Labels are parsed into validated declarations;
raw label values are not included in topology responses.

```yaml
labels:
  docker-web.reference.database: '{"host":"db","port":5432,"network":"shop_default","target_container":"shop-db-1"}'
  docker-web.reference.metrics: '{"host":"172.30.0.6","port":9090,"network":"shop_default"}'
```

The response adds `application_references` and
`application_reference_diagnostics`. References are separate from physical
`edges` and `compose_dependencies`. A network-scoped DNS reference resolves
only when the explicit target name is unique on the same Engine and both
running containers have current attachments to the same user-defined bridge.
A network-scoped IP resolves only to a unique current attachment on that
network. A literal IP without a network uses the conservative published TCP
binding lookup. Unresolved records keep a fixed reason and no target identity.
Invalid labels produce fixed diagnostics without echoing label contents.

The graph's **Application references** layer is off by default. Container
details show reference provenance, resolution, and any unresolved reason.
Older topology payloads without these arrays remain valid.

### Opt-in environment and mounted JSON providers

`application_reference_sources` enables exactly selected, bounded providers.
An empty list performs no file reads or inspect requests. Entries match exact
Docker Engine, Compose project, and service labels; Compose one-off containers
are excluded. The JSON-array environment override
`DOCKER_WEB_APPLICATION_REFERENCE_SOURCES` replaces the YAML list.

```yaml
application_reference_sources:
  - engine_id: local
    project: shop
    service: web
    reference_id: billing
    kind: mounted_json
    path: /run/docker-web/app-config/web.json
    pointer: /services/billing/url
    network: shop_default
  - engine_id: local
    project: shop
    service: web
    reference_id: database
    kind: environment
    key: DATABASE_URL
    network: shop_default
    expected_host: db
    target_container: shop-db-1
```

Mount JSON files read-only. A mounted JSON pointer must select one string in a
regular file no larger than 64 KiB; the loader does not follow includes or
references in that document. Environment sources read only the configured key
from a bounded Unix-socket container inspect. They use a transient projection
separate from cached health and issue no inspect requests when disabled. Duplicate
matching environment keys are invalid.

Values may be `http`, `https`, `postgresql`, or `redis` URLs, or a literal
`host:port`. Supported URLs default to ports 80, 443, 5432, and 6379. Userinfo,
paths, queries, and fragments are discarded before a reference is returned.
DNS mappings require a paired `expected_host` and `target_container`; the
mapping applies only when the observed normalized host matches exactly. The
optional loader performs at most eight distinct reads per topology response,
with two process-wide reads at a time and a 500 ms aggregate deadline. Skipped
work is reported with fixed diagnostics and does not affect core topology.
