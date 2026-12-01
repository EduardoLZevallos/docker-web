#!/usr/bin/env bash
set -Eeuo pipefail

ROOT="$(git -C "$(dirname "$0")/../.." rev-parse --show-toplevel)"
MODE="${1:-}"
case "$MODE" in
  build)
    [[ $# == 1 ]] || { echo 'usage: bash backend/tests/run_production_smoke.sh build' >&2; exit 2; }
    BUNDLE="$ROOT"
    COMPOSE_REL=compose.yaml
    ;;
  prebuilt)
    [[ $# == 2 ]] || { echo 'usage: bash backend/tests/run_production_smoke.sh prebuilt <compose-file>' >&2; exit 2; }
    FILE="$(realpath "$2")"
    [[ -f "$FILE" ]] || { echo "Compose file not found: $2" >&2; exit 2; }
    BUNDLE="$(dirname "$FILE")"
    COMPOSE_REL="$(basename "$FILE")"
    ;;
  *) echo 'usage: bash backend/tests/run_production_smoke.sh {build|prebuilt <compose-file>}' >&2; exit 2 ;;
esac

for bin in docker python3 realpath; do command -v "$bin" >/dev/null || { echo "$bin is required" >&2; exit 2; }; done
docker compose version >/dev/null
docker info >/dev/null
VERSION="$(docker version --format '{{.Server.Version}}')"
[[ "${VERSION%%.*}" -ge 28 ]] || { echo "Docker >=28 required; found $VERSION" >&2; exit 2; }

RUN="$(date +%s)-$$-$RANDOM"
NAME="docker-web-smoke-$RUN"
DIND=docker:28.5.2-dind
FIXTURE_ID=
RESULTS="$(mktemp -d)"
DC=(docker exec -e DOCKER_HOST_SOCKET_PATH=/var/run/docker.sock "$NAME" docker compose -p "$NAME" -f "/bundle/$COMPOSE_REL")
cleanup() {
  local rc=$?
  trap - EXIT INT TERM
  if [[ -n "$FIXTURE_ID" ]]; then
    if (( rc != 0 )); then
      "${DC[@]}" ps -a >&2 || true
      "${DC[@]}" logs --tail 80 >&2 || true
      docker logs --tail 50 "$FIXTURE_ID" >&2 || true
    fi
    if ! docker rm -fv "$FIXTURE_ID" >/dev/null; then
      echo "could not remove owned DinD fixture: $FIXTURE_ID" >&2
      rc=1
    fi
  fi
  rm -rf "$RESULTS"
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

echo "Starting private $DIND for $MODE smoke ($RUN)"
FIXTURE_ID="$(docker run -d --privileged --name "$NAME" --label "com.docker-web.production-smoke=$RUN" \
  --mount "type=bind,source=$BUNDLE,target=/bundle,readonly" \
  "$DIND" dockerd --host=unix:///var/run/docker.sock --storage-driver=overlay2)"
for _ in $(seq 1 90); do docker exec "$NAME" docker info >/dev/null 2>&1 && break; sleep 2; done
docker exec "$NAME" docker info >/dev/null || { echo 'private DinD did not start' >&2; exit 1; }
docker exec "$NAME" sh -ec 'docker buildx version && docker compose version' >/dev/null 2>&1 || \
  docker exec "$NAME" apk add --no-cache docker-cli-compose docker-buildx >/dev/null
docker exec "$NAME" sh -ec 'command -v curl || apk add --no-cache curl >/dev/null'
docker exec "$NAME" sh -ec 'docker buildx version && docker compose version'
docker exec "$NAME" sh -ec 'test "$(stat -c %u:%a /var/run/docker.sock)" = 0:660'

if [[ "$MODE" == build ]]; then
  "${DC[@]}" build
else
  # The builder converts the scanned OCI candidates into local-tag archives.
  # Verify each loaded image ID against its OCI config digest before use.
  "${DC[@]}" config --format json | python3 -c '
import json, sys
services = json.load(sys.stdin)["services"]
assert set(services) == {"backend", "web", "docker-socket-proxy"}, services.keys()
for name, config in services.items():
    assert "build" not in config and config["image"] == f"docker-web/{name}:local", (name, config)
'
  for service in docker-socket-proxy backend web; do
    image="docker-web/$service:local"
    expected="$(python3 -c 'import json,sys; print(json.load(sys.stdin)[sys.argv[1]])' "$service" < "$BUNDLE/image-ids.json")"
    docker exec -i "$NAME" docker load < "$BUNDLE/$service.docker.tar"
    actual="$(docker exec "$NAME" docker image inspect --format '{{.Id}}' "$image")"
    [[ "$expected" == "$actual" ]] || {
      echo "loaded image ID mismatch for $image: expected=$expected actual=$actual" >&2
      exit 1
    }
  done
fi

# Enforce build-free startup even if a generated bundle accidentally retains
# build keys. Both modes use the same actual Compose project for the runtime.
"${DC[@]}" up -d --no-build --pull never --wait --wait-timeout 180

for service in docker-socket-proxy backend web; do
  id="$("${DC[@]}" ps -q "$service")"
  [[ -n "$id" ]] || { echo "$service has no container" >&2; exit 1; }
  docker exec "$NAME" docker inspect "$id" | python3 -c '
import json, sys
c = json.load(sys.stdin)[0]
h = c["HostConfig"]
name = c["Config"]["Labels"]["com.docker.compose.service"]
mounts = {m["Destination"]: m for m in c["Mounts"]}
assert h["ReadonlyRootfs"], (name, "rootfs is writable")
assert h["CapDrop"] == ["ALL"] and not h["CapAdd"], (name, h)
assert "no-new-privileges:true" in h["SecurityOpt"], (name, h["SecurityOpt"])
if name == "docker-socket-proxy":
    assert c["Config"]["User"] == "0:10001", c["Config"]["User"]
    assert h["NetworkMode"] == "none", h["NetworkMode"]
    daemon = mounts["/var/run/docker.sock"]
    assert daemon["Type"] == "bind" and not daemon["RW"], daemon
    assert mounts["/run/docker-api"]["RW"], mounts
else:
    assert "/var/run/docker.sock" not in mounts, (name, mounts)
    if name == "backend":
        assert not mounts["/run/docker-api"]["RW"], mounts
    else:
        assert "/run/docker-api" not in mounts, mounts
'
done

PROXY_ID="$("${DC[@]}" ps -q docker-socket-proxy)"
BACKEND_ID="$("${DC[@]}" ps -q backend)"
WEB_ID="$("${DC[@]}" ps -q web)"
# Verify actual PID 1 credentials, capability mask, and no_new_privs from procfs.
for spec in "proxy:$PROXY_ID" "backend:$BACKEND_ID" "web:$WEB_ID"; do
  role="${spec%%:*}"; id="${spec#*:}"
  proc="$(docker exec "$NAME" docker exec "$id" sh -c 'cat /proc/1/status')"
  python3 -c 'import sys; d={k:v for k,v in (x.split(":",1) for x in sys.stdin if ":" in x)}; assert all(int(d[k],16)==0 for k in ("CapEff","CapBnd")), d; assert d["NoNewPrivs"].strip()=="1", d["NoNewPrivs"]; u=list(map(int,d["Uid"].split())); g=list(map(int,d["Gid"].split())); role=sys.argv[1]; assert (u[0],g[0]) == (0,10001) if role=="proxy" else u[0] != 0, (role,u,g)' "$role" <<<"$proc"
done

# Proxy socket is root-owned, group 10001, mode 0660; parent permits group
# traversal only. Confirm it from inside the proxy namespace after startup.
docker exec "$NAME" docker exec "$PROXY_ID" sh -ec \
  'test "$(stat -c %u:%g:%a /run/docker-api)" = 0:10001:710; test "$(stat -c %u:%g:%a /run/docker-api/docker.sock)" = 0:10001:660'

# The proxy's only Docker API is GET ping and read-only inventory. Requests go
# over its Unix socket from the proxy container and cannot reach another daemon.
docker exec "$NAME" docker exec "$PROXY_ID" curl --fail --silent --show-error --unix-socket /run/docker-api/docker.sock http://localhost/_ping | python3 -c 'import sys; assert sys.stdin.read().strip()=="OK"'
docker exec "$NAME" docker exec "$PROXY_ID" curl --fail --silent --show-error --unix-socket /run/docker-api/docker.sock http://localhost/containers/json | python3 -c 'import json,sys; assert isinstance(json.load(sys.stdin),list)'
CODE="$(docker exec "$NAME" docker exec "$PROXY_ID" curl -sS -o /dev/null -w '%{http_code}' --unix-socket /run/docker-api/docker.sock http://localhost/version)"
[[ "$CODE" == 403 ]]
CODE="$(docker exec "$NAME" docker exec "$PROXY_ID" curl -sS -o /dev/null -w '%{http_code}' -X POST --unix-socket /run/docker-api/docker.sock http://localhost/_ping)"
[[ "$CODE" == 405 ]]

# Recreate the proxy to cover socket lifecycle and confirm the backend remains
# connected to the newly-created named-volume socket.
"${DC[@]}" up -d --no-build --pull never --no-deps --force-recreate docker-socket-proxy
for _ in $(seq 1 60); do
  PROXY_ID="$("${DC[@]}" ps -q docker-socket-proxy)"
  STATUS="$(docker exec "$NAME" docker inspect -f '{{.State.Health.Status}}' "$PROXY_ID" 2>/dev/null || true)"
  [[ "$STATUS" == healthy ]] && break
  sleep 2
done
[[ "$STATUS" == healthy ]] || { echo 'proxy did not recover after recreation' >&2; exit 1; }
docker exec "$NAME" docker exec "$PROXY_ID" sh -ec \
  'test "$(stat -c %u:%g:%a /run/docker-api)" = 0:10001:710; test "$(stat -c %u:%g:%a /run/docker-api/docker.sock)" = 0:10001:660'
docker exec "$NAME" curl --fail --silent --show-error http://127.0.0.1:8080/api/health | \
  python3 -c 'import json,sys; x=json.load(sys.stdin); assert x["status"]=="healthy" and x["docker"] is True, x'

# The master process presents the production UI and assets. Parse HTML as data
# (never interpolate it into a shell command), then fetch its script URL.
HTML="$(docker exec "$NAME" curl --fail --silent --show-error http://127.0.0.1:8080/)"
ASSET="$(python3 -c '
from html.parser import HTMLParser
import sys
class P(HTMLParser):
 def __init__(self): super().__init__(); self.src=""
 def handle_starttag(self, tag, attrs):
  src=dict(attrs).get("src","")
  if tag=="script" and src.endswith(".js"): self.src=src
p=P(); p.feed(sys.stdin.read()); print(p.src)
' <<<"$HTML")"
[[ "$HTML" == *'<html'* || "$HTML" == *'<!doctype html'* ]] || { echo 'production UI HTML missing' >&2; exit 1; }
[[ -n "$ASSET" && "$ASSET" == /* ]] || { echo "production JS asset not found: $ASSET" >&2; exit 1; }
docker exec "$NAME" curl --fail --silent --show-error -D - "http://127.0.0.1:8080$ASSET" | python3 -c '
import sys
header, body = sys.stdin.buffer.read().split(b"\r\n\r\n", 1)
lines = header.lower().splitlines()
assert any(line.startswith((b"content-type: application/javascript", b"content-type: text/javascript")) for line in lines), header
assert b"x-content-type-options: nosniff" in lines, header
assert b"createRoot" in body
'

# Seed a private real container/network only inside the isolated inner daemon.
FIXTURE_NET="docker-web-smoke-net-$RUN"
FIXTURE_CONTAINER="docker-web-smoke-container-$RUN"
docker exec "$NAME" docker network create "$FIXTURE_NET" >/dev/null
docker exec "$NAME" docker pull busybox:1.37 >/dev/null
docker exec "$NAME" docker run -d --name "$FIXTURE_CONTAINER" --network "$FIXTURE_NET" busybox:1.37 sleep 600 >/dev/null
FIXTURE_CONTAINER_ID="$(docker exec "$NAME" docker inspect -f '{{.Id}}' "$FIXTURE_CONTAINER")"
FIXTURE_NETWORK_ID="$(docker exec "$NAME" docker network inspect -f '{{.Id}}' "$FIXTURE_NET")"

HEALTH="$(docker exec "$NAME" curl --fail --silent --show-error http://127.0.0.1:8080/api/health)"
python3 -c 'import json,sys; x=json.load(sys.stdin); assert x["status"]=="healthy" and x["docker"] is True, x' <<<"$HEALTH"
for endpoint in containers networks topology; do
  docker exec "$NAME" curl --fail --silent --show-error -D - "http://127.0.0.1:8080/api/$endpoint" | \
    python3 -c 'import sys; h,b=sys.stdin.buffer.read().split(b"\r\n\r\n",1); assert b"cache-control: no-store" in h.lower().splitlines(), h; sys.stdout.buffer.write(b)' >"$RESULTS/$endpoint.json"
done

python3 - "$RESULTS" "$FIXTURE_CONTAINER_ID" "$FIXTURE_NETWORK_ID" <<'PY'
import json, pathlib, sys
d=pathlib.Path(sys.argv[1])
containers=json.loads((d/'containers.json').read_text())
networks=json.loads((d/'networks.json').read_text())
topology=json.loads((d/'topology.json').read_text())
assert isinstance(containers,list) and isinstance(networks,list), (containers,networks)
assert isinstance(topology,dict) and isinstance(topology.get('containers'),list) and isinstance(topology.get('networks'),list), topology
assert any(x.get('id') == sys.argv[2] for x in containers), containers
assert any(x.get('id') == sys.argv[3] for x in networks), networks
assert any(x.get('id') == sys.argv[2] for x in topology['containers']), topology
assert any(x.get('id') == sys.argv[3] for x in topology['networks']), topology
assert any(
    edge.get('source') == sys.argv[2]
    and edge.get('target') == sys.argv[3]
    and edge.get('kind') == 'membership'
    for edge in topology['edges']
), topology['edges']
PY

# UI host publication must be exactly loopback-bound, never wildcard.
docker exec "$NAME" docker inspect "$WEB_ID" | python3 -c 'import json,sys; c=json.load(sys.stdin)[0]; p=c["NetworkSettings"]["Ports"].get("8080/tcp"); assert p and all(x["HostIp"] in ("127.0.0.1","::1") for x in p), p'
docker exec "$NAME" docker inspect "$PROXY_ID" "$BACKEND_ID" | python3 -c 'import json,sys; cs=json.load(sys.stdin); assert all(not p for c in cs for p in (c["NetworkSettings"]["Ports"] or {}).values()), [(c["Name"],c["NetworkSettings"]["Ports"]) for c in cs]'

echo "PASS: $MODE production smoke completed in isolated DinD ($RUN)"
