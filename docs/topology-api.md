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
- `GET /api/networks`
- `GET /api/topology`
- `GET /api/config`
- `GET /api/health`

The container object below is used by both `/api/containers` and
`/api/topology.containers`; the network object is used by both `/api/networks`
and `/api/topology.networks`.

## Docker data source and packaging boundary

Discovery is still list-only. No container or network inspect requests are
needed for the topology payload. The log endpoints additionally call Docker's
`GET /containers/{id}/logs`.

| Backend method | Docker API path | Used for |
| --- | --- | --- |
| `DockerClient::list_containers()` | `GET /containers/json?all=true&size=false` | all containers, including inactive ones |
| `DockerClient::list_networks()` | `GET /networks` | all networks and IPAM metadata |
| `DockerClient::probe_logs()` | `GET /containers/{id}/logs?...&follow=false&tail=0` | log availability probe before a follow stream |
| `DockerClient::container_logs()` | `GET /containers/{id}/logs` | finite history and live follow streams |

The production topology path calls the all-state container list and the network
list concurrently. The log endpoints call Docker's container logs endpoint,
including a finite `tail=0&follow=false` probe before a follow stream. The
backend does not call `/containers/{id}/json`, `/networks/{id}`, stats, or
events. Packaging therefore only needs read-only access to the Docker
socket/API and the application HTTP port.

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

## Docker socket proxy

The deployment proxy permits only `GET` requests to the versioned and
unversioned ping, container-list, network-list, and container-log paths. Ping
and network-list requests accept no query parameters. Container-list requests
accept no query or exactly `all=true&size=false` or `all=false&size=false`.
Container-log requests accept only full 64-character lowercase hexadecimal
container IDs. Their query must be exactly
`follow=(true|false)&stdout=true&stderr=true&since=0&until=0&timestamps=true&tail=0..1000`,
where `tail` is an integer from 0 to 1000. Container names, short IDs, uppercase
IDs, extra or reordered parameters, and `tail=all` do not match the allowlist and
are rejected. Unknown paths return 403, other methods return 405, and invalid
query parameters return 400. The log locations disable proxy buffering and use a
35-minute read timeout for follow streams. A shared limiter covers every
permitted request, including ping and log streams; each stream consumes one
request slot when it is established. Defaults are 10 requests per second with a
burst of 20. Set `DOCKER_PROXY_RATE_PER_SECOND` and `DOCKER_PROXY_RATE_BURST` in
the deployment environment or `.env` to positive integers of at most four
digits. Saturated requests receive 429. Docker operation failures on backend
inventory endpoints return HTTP 503 with the generic `Docker connection failed`
message. Detailed daemon errors remain in server logs.

## Container logs

`GET /api/containers/{id}/logs` returns a finite snapshot of recent log output.
`{id}` must be a full 64-character lowercase hexadecimal Docker container ID.
The optional `tail` query parameter defaults to `200` and accepts `1..=1000`.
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
| 404 | `container_not_found` | Docker does not know the container |
| 429 | `docker_rate_limited` | Docker is rate limiting log requests |
| 429 | `too_many_streams` | four follow streams are already active |
| 501 | `logs_unsupported` | the logging driver cannot be read |
| 503 | `docker_unavailable` | Docker is unreachable |

Container logs may contain credentials, tokens, or other sensitive output. The
application has no authentication and must remain bound to loopback.

## Container object

```json
{
  "id": "f0d5c0e37a8f4c8d9b7a6e5d4c3b2a10987654321fedcba09876543210abcdef",
  "name": "demo-web-1",
  "image": "nginx:1.27-alpine",
  "status": "Up 3 minutes",
  "state": "running",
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

### `state`

`state` is the raw Docker container state string from the list endpoint, for
example `running`, `paused`, `restarting`, `created`, `exited`, `dead`, or
`removing`. It is not rewritten or lowercased by the backend. A missing or blank
Docker state becomes `null`.

`status` remains the existing human-readable Docker status string. Clients must
use `state` for machine decisions and must not infer state from `status`.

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
