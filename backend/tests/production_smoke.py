"""Smoke-test the production Compose stack in a private Docker daemon."""

import argparse
from functools import partial
from html.parser import HTMLParser
import json
import os
from pathlib import Path
import secrets
import signal
import subprocess
import sys
import tempfile
import time


ROOT = Path(__file__).resolve().parents[2]
DIND_IMAGE = "docker:28.5.2-dind"
SERVICES = ("docker-socket-proxy", "backend", "web")
WEB_URL = "http://127.0.0.1:8080"
PROXY_SOCKET = "/run/docker-api/docker.sock"


def docker(*args, capture=False, quiet=False, check=True, stdin=None):
    stdout = subprocess.PIPE if capture else subprocess.DEVNULL if quiet else None
    return subprocess.run(
        ("docker", *args), stdout=stdout, stdin=stdin, check=check,
        stderr=subprocess.DEVNULL if quiet and not check else None,
    )


def require(condition, message):
    if not condition:
        raise ValueError(message)


def load_images(inner, compose, bundle):
    services = json.loads(compose("config", "--format", "json", capture=True).stdout)["services"]
    require(set(services) == set(SERVICES), f"unexpected Compose services: {list(services)}")
    image_ids = json.loads((bundle / "image-ids.json").read_bytes())
    for service in SERVICES:
        image = f"docker-web/{service}:local"
        config = services[service]
        require(
            "build" not in config and config.get("image") == image,
            f"unexpected Compose image or build configuration for {service}",
        )
    for service in SERVICES:
        image = f"docker-web/{service}:local"
        with (bundle / f"{service}.docker.tar").open("rb") as archive:
            inner("load", stdin=archive, interactive=True)
        actual = inner("image", "inspect", "--format", "{{.Id}}", image, capture=True)
        actual_id = actual.stdout.decode().strip()
        expected_id = image_ids[service]
        require(
            expected_id == actual_id,
            f"loaded image ID mismatch for {image}: expected={expected_id} actual={actual_id}",
        )


def verify_service(service, container, inner):
    info = json.loads(inner("inspect", container, capture=True).stdout)[0]
    host = info["HostConfig"]
    mounts = {mount["Destination"]: mount for mount in info["Mounts"]}
    require(host["ReadonlyRootfs"], f"{service}: rootfs is writable")
    require(
        host["CapDrop"] == ["ALL"] and not host["CapAdd"],
        f"{service}: unexpected capabilities",
    )
    require(
        "no-new-privileges:true" in host["SecurityOpt"],
        f"{service}: no-new-privileges is missing",
    )
    if service == "docker-socket-proxy":
        require(info["Config"]["User"] == "0:10001", f"{service}: unexpected user")
        require(host["NetworkMode"] == "none", f"{service}: unexpected network mode")
        daemon = mounts["/var/run/docker.sock"]
        require(daemon["Type"] == "bind" and not daemon["RW"], f"{service}: {daemon}")
        require(mounts["/run/docker-api"]["RW"], f"{service}: proxy mount is read-only")
    else:
        require("/var/run/docker.sock" not in mounts, f"{service}: daemon socket mounted")
        if service == "backend":
            require(not mounts["/run/docker-api"]["RW"], f"{service}: proxy mount is writable")
        else:
            require("/run/docker-api" not in mounts, f"{service}: proxy socket mounted")

    # Read the actual PID 1 credentials rather than relying on the configuration.
    result = inner("exec", container, "cat", "/proc/1/status", capture=True)
    status = dict(line.split(":", 1) for line in result.stdout.decode().splitlines() if ":" in line)
    require(
        all(int(status[key], 16) == 0 for key in ("CapEff", "CapBnd")),
        f"{service}: PID 1 has capabilities",
    )
    require(status["NoNewPrivs"].strip() == "1", f"{service}: PID 1 allows new privileges")
    uid, gid = (int(status[key].split()[0]) for key in ("Uid", "Gid"))
    expected_user = (uid, gid) == (0, 10001) if service == "docker-socket-proxy" else uid != 0
    require(expected_user, f"{service}: unexpected PID 1 uid:gid {uid}:{gid}")
    return info


def verify_socket(inner, proxy):
    for path, expected in (("/run/docker-api", b"0:10001:710"), (PROXY_SOCKET, b"0:10001:660")):
        stat = inner("exec", proxy, "stat", "-c", "%u:%g:%a", path, capture=True)
        require(stat.stdout.strip() == expected, f"unexpected ownership or mode for {path}")


def verify_proxy(inner, proxy):
    verify_socket(inner, proxy)
    curl = partial(
        inner, "exec", proxy, "curl", "--silent", "--show-error",
        "--unix-socket", PROXY_SOCKET, capture=True,
    )
    ping = curl("--fail", "http://localhost/_ping").stdout.strip()
    require(ping == b"OK", f"unexpected proxy ping response: {ping!r}")
    containers = json.loads(curl("--fail", "http://localhost/containers/json").stdout)
    require(isinstance(containers, list), "proxy container inventory is not a list")
    require(containers and len(containers[0].get("Id", "")) == 64, "proxy fixture has no full container ID")
    inspect_id = containers[0]["Id"]
    for path in (f"/containers/{inspect_id}/json", f"/v1.44/containers/{inspect_id}/json"):
        code = curl_status(inner, proxy, "GET", path)
        require(code == b"200", f"exact full-ID health inspect was denied: {path}: {code!r}")
    for method, path, expected in (
        ("GET", f"/containers/{inspect_id[:12]}/json", b"403"),
        ("GET", f"/v1x44/containers/{inspect_id}/json", b"403"),
        ("GET", f"/containers/{inspect_id.upper()}/json", b"403"),
        ("GET", f"/containers/{inspect_id}/json?probe=1", b"400"),
        ("POST", f"/containers/{inspect_id}/json", b"405"),
    ):
        code = curl_status(inner, proxy, method, path)
        require(code == expected, f"unexpected health inspect status for {method} {path}: {code!r}")

    # GIVEN a running container in the private production fixture
    stats_path = f"/containers/{inspect_id}/stats"
    stats_query = "stream=false&one-shot=false"
    # WHEN the socket proxy receives the supported one-response request and alternate forms
    for prefix in ("", "/v1.44"):
        stats_url = f"http://localhost{prefix}{stats_path}?{stats_query}"
        sample = json.loads(curl("--fail", "--max-time", "8", stats_url).stdout)
        require("cpu_stats" in sample and "memory_stats" in sample,
                "canonical stats request did not return a Docker sample")
    # THEN only a full-ID read with the exact query is permitted
    for method, path, expected in (
        ("GET", stats_path, b"400"),
        ("GET", f"{stats_path}?stream=false", b"400"),
        ("GET", f"{stats_path}?stream=true&one-shot=false", b"400"),
        ("GET", f"{stats_path}?stream=false&one-shot=true", b"400"),
        ("GET", f"{stats_path}?{stats_query}&stream=false", b"400"),
        ("GET", f"/containers/{inspect_id[:12]}/stats?{stats_query}", b"403"),
        ("POST", f"/v1.44{stats_path}?{stats_query}", b"405"),
    ):
        code = curl_status(inner, proxy, method, path)
        require(code == expected, f"unexpected stats status for {method} {path}: {code!r}")

    # GIVEN a burst large enough to exhaust the dedicated stats bucket
    parallel = [
        "exec", proxy, "curl", "--silent", "--show-error", "--parallel",
        "--parallel-immediate", "--parallel-max", "12", "--max-time", "8",
        "--unix-socket", PROXY_SOCKET, "-w", "%{http_code} %{url_effective}\\n",
    ]
    paths = [f"{stats_path}?{stats_query}"] * 9 + ["/_ping", "/networks", "/containers/json"]
    for path in paths:
        parallel.extend(("-o", "/dev/null", f"http://localhost{path}"))
    # WHEN stats and inventory requests arrive at the same time
    responses = [line.split(maxsplit=1) for line in inner(*parallel, capture=True).stdout.splitlines()]
    stats_codes = [code for code, url in responses if b"/stats?" in url]
    inventory_codes = [code for code, url in responses if b"/stats?" not in url]
    # THEN only stats requests are throttled
    require(len(stats_codes) == 9 and set(stats_codes) == {b"200", b"429"},
            f"stats did not use their own limiter: {stats_codes}")
    require(inventory_codes == [b"200"] * 3,
            f"stats saturation interfered with inventory: {inventory_codes}")

    for path in ("/v1.44/_ping", "/containers/json?all=true&size=false",
                 "/v1.44/containers/json?all=false&size=false", "/v1.44/networks", "/volumes", "/v1.44/volumes"):
        curl("--fail", f"http://localhost{path}")
    for path in ("/containers/json?all=true&size=false&probe=1", "/containers/json?all=True&size=false",
                 "/_ping?x=1", "/networks?x=1", "/volumes?all=1"):
        code = curl_status(inner, proxy, "GET", path)
        require(code == b"400", f"unexpected query status for {path}: {code!r}")
    for method, path, expected in (("GET", "/version", b"403"), ("GET", "/volumes/named-volume/json", b"403"), ("POST", "/volumes/create", b"405"), ("GET", "/v1.45/events?filters=%7B%7D", b"403"), ("POST", "/_ping", b"405")):
        code = curl_status(inner, proxy, method, path)
        require(code == expected, f"unexpected status for {method} {path}: {code!r}")

    # GIVEN the proxy's one canonical container/network/volume event filter
    # WHEN the supported event paths are opened and malformed filters are requested
    event_filter = "filters=%7B%22type%22%3A%5B%22container%22%2C%22network%22%2C%22volume%22%5D%7D"
    for path in (f"/events?{event_filter}", f"/v1.44/events?{event_filter}"):
        result = inner(
            "exec", proxy, "curl", "--silent", "--show-error", "--max-time", "1",
            "--output", "/dev/null", "--write-out", "%{http_code}",
            "--unix-socket", PROXY_SOCKET, f"http://localhost{path}",
            capture=True, check=False,
        )
        require(result.stdout == b"200", f"canonical event filter was denied: {path}: {result.stdout!r}")
    for path in ("/events", f"/events?{event_filter}&extra=1", "/events?filters=%7B%7D"):
        code = curl_status(inner, proxy, "GET", path)
        require(code == b"400", f"unexpected event filter status for {path}: {code!r}")
    code = curl_status(inner, proxy, "POST", f"/events?{event_filter}")
    require(code == b"405", f"event stream accepted non-GET request: {code!r}")
    # THEN only the exact read-only filtered event GET reaches Docker


    # Each endpoint receives fewer than the burst allowance; together they exceed it.
    batch_args = [
        "exec", proxy, "curl", "--silent", "--show-error", "--parallel",
        "--parallel-immediate", "--parallel-max", "36", "--unix-socket", PROXY_SOCKET,
        "-w", "%{http_code}\\n",
    ]
    for path in ("/_ping", "/networks", "/containers/json"):
        for _ in range(12):
            batch_args.extend(("-o", "/dev/null", f"http://localhost{path}"))
    outcomes = inner(*batch_args, capture=True).stdout.splitlines()
    require(len(outcomes) == 36 and set(outcomes) == {b"200", b"429"},
            f"shared proxy limiter did not produce success and 429: {outcomes}")



def curl_status(inner, proxy, method, path):
    return inner(
        "exec", proxy, "curl", "--silent", "--show-error",
        "--unix-socket", PROXY_SOCKET, "--max-time", "8", "-o", "/dev/null", "-w", "%{http_code}",
        "-X", method, f"http://localhost{path}", capture=True,
    ).stdout


def wait_for(check, attempts, error):
    for _ in range(attempts):
        if check():
            return
        time.sleep(2)
    raise ValueError(error)


def container_id(compose, service):
    container = compose("ps", "-q", service, capture=True).stdout.decode().strip()
    require(container, f"{service} has no container")
    return container


def verify_health(curl):
    health = json.loads(curl(f"{WEB_URL}/api/health").stdout)
    require(health["status"] == "healthy" and health.get("docker", True) is True, f"unhealthy API: {health}")


def verify_web_event_stream(curl, auth=False):
    auth_args = ("-b", "/tmp/docker-web-cookies") if auth else ()
    result = curl(
        *auth_args, "--max-time", "1", "-o", "/dev/null", "-w", "%{http_code} %{content_type}",
        f"{WEB_URL}/api/topology/events", check=False,
    )
    require(
        result.stdout.strip() == b"200 text/event-stream",
        f"production web event route did not serve SSE: {result.stdout!r}",
    )


def verify_password_auth(inner, compose, curl, backend, execute):
    status = json.loads(curl(f"{WEB_URL}/api/auth/status").stdout)
    require(status["enabled"] is True and status["authenticated"] is False, f"unexpected auth status: {status}")
    direct = inner("exec", backend, "sh", "-c", "wget -S -q -O - http://127.0.0.1:3000/api/topology 2>&1", capture=True, check=False)
    require(b"401 Unauthorized" in direct.stdout,
            f"direct backend inventory request was not denied: {direct.stdout!r}")

    # curl is installed in the DinD fixture itself, where 127.0.0.1:8080 is the published web port.
    def http(*args, **kwargs):
        kwargs.setdefault("check", False)
        return execute("curl", "--silent", "--show-error", *args, capture=True, **kwargs)

    origin = "http://127.0.0.1:8080"
    wrong = http("-o", "/tmp/docker-web-auth", "-w", "%{http_code}", "-H", f"Origin: {origin}",
                 "-H", "Content-Type: application/json", "--data", '{"password":"wrong-password"}',
                 f"{WEB_URL}/api/auth/login")
    require(wrong.stdout.strip() == b"401", f"wrong password was not rejected: {wrong.stdout!r}")
    time.sleep(2)
    login = http("-o", "/tmp/docker-web-auth", "-w", "%{http_code}", "-c", "/tmp/docker-web-cookies",
                 "-H", f"Origin: {origin}", "-H", "Content-Type: application/json",
                 "--data", '{"password":"isolated-smoke-password"}', f"{WEB_URL}/api/auth/login")
    require(login.stdout.strip() == b"204", f"valid sign-in failed: {login.stdout!r}")
    topology = http("-b", "/tmp/docker-web-cookies", "-o", "/tmp/docker-web-topology", "-w", "%{http_code}",
                    f"{WEB_URL}/api/topology")
    require(topology.stdout.strip() == b"200", f"authenticated inventory request failed: {topology.stdout!r}")
    verify_web_event_stream(http, auth=True)
    logout = http("-b", "/tmp/docker-web-cookies", "-c", "/tmp/docker-web-cookies", "-o", "/tmp/docker-web-auth",
                  "-w", "%{http_code}", "-X", "POST", "-H", f"Origin: {origin}", f"{WEB_URL}/api/auth/logout")
    require(logout.stdout.strip() == b"204", f"sign-out failed: {logout.stdout!r}")
    rejected = http("-b", "/tmp/docker-web-cookies", "-o", "/tmp/docker-web-auth", "-w", "%{http_code}",
                    f"{WEB_URL}/api/topology")
    require(rejected.stdout.strip() == b"401", f"signed-out inventory request was not rejected: {rejected.stdout!r}")
    page = http("-o", "/tmp/docker-web-shell", "-w", "%{http_code}", f"{WEB_URL}/")
    require(page.stdout.strip() == b"200", "public sign-in shell was not served")
    relogin = http("-o", "/tmp/docker-web-auth", "-w", "%{http_code}", "-c", "/tmp/docker-web-cookies",
                   "-H", f"Origin: {origin}", "-H", "Content-Type: application/json",
                   "--data", '{"password":"isolated-smoke-password"}', f"{WEB_URL}/api/auth/login")
    require(relogin.stdout.strip() == b"204", f"could not establish isolated inventory session: {relogin.stdout!r}")


class ScriptAsset(HTMLParser):
    def __init__(self):
        super().__init__()
        self.path = ""

    def handle_starttag(self, tag, attrs):
        source = dict(attrs).get("src", "")
        if tag == "script" and source and source.endswith(".js"):
            self.path = source


def response_parts(response):
    header, body = response.stdout.split(b"\r\n\r\n", 1)
    return header.lower().splitlines(), body


def verify_web(curl):
    response = curl("-D", "-", f"{WEB_URL}/")
    headers, body = response_parts(response)
    require(b"x-frame-options: deny" in headers, "default UI response is not framed DENY")
    require(not any(line.startswith(b"content-security-policy:") for line in headers),
            "default UI unexpectedly has a framing policy")
    page = body.decode()
    require("<html" in page or "<!doctype html" in page, "production UI HTML missing")
    asset = ScriptAsset()
    asset.feed(page)
    require(asset.path.startswith("/"), f"production JS asset not found: {asset.path}")
    headers, body = response_parts(curl("-D", "-", f"{WEB_URL}{asset.path}"))
    js_types = (b"content-type: application/javascript", b"content-type: text/javascript")
    require(any(line.startswith(js_types) for line in headers), f"unexpected asset type: {headers}")
    require(b"x-content-type-options: nosniff" in headers, "asset is missing nosniff header")
    require(b"createRoot" in body, "production JS asset is missing the React entry point")


def browser_homepage_check(port, mode, run_id, container_id, network_id, trace_path):
    script = ROOT / "frontend/docker-web-ui/tests/homepage_smoke.mjs"
    result = subprocess.run(
        ("node", str(script), str(port), mode, run_id, container_id, network_id, str(trace_path)),
        cwd=ROOT / "frontend/docker-web-ui", check=False,
    )
    require(result.returncode == 0, f"Homepage browser smoke failed in {mode} mode; trace={trace_path}")


def homepage_fixture(inner, compose, curl, run_id, fixture_container_id, network_id,
                     fixture_dir, host_port, name, compose_file, trace_dir, auth=False):
    homepage_host = f"homepage.localhost:{host_port}"
    denied_host = f"unlisted.localhost:{host_port}"
    app_host = f"docker-web.localhost:{host_port}"
    homepage_config = fixture_dir / "homepage"
    homepage_config.mkdir()
    cert = fixture_dir / "localhost.crt"
    key = fixture_dir / "localhost.key"
    fixture_dir.chmod(0o755)
    subprocess.run(("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                    "-subj", "/CN=homepage.localhost", "-addext",
                    "subjectAltName=DNS:homepage.localhost,DNS:unlisted.localhost,DNS:docker-web.localhost",
                    "-keyout", str(key), "-out", str(cert)), check=True,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    (homepage_config / "services.yaml").write_text(
        "- Docker Web:\n"
        "    - Topology:\n"
        "        widget:\n"
        "          type: iframe\n"
        "          name: Docker Web\n"
        f"          src: https://{app_host}\n",
        encoding="utf-8",
    )
    (homepage_config / "settings.yaml").write_text("title: Docker Web isolated demo\n", encoding="utf-8")
    (homepage_config / "widgets.yaml").write_text("[]\n", encoding="utf-8")
    (homepage_config / "custom.css").write_text(
        f'iframe[src^="https://{app_host}"] {{ height: 800px !important; }}\n', encoding="utf-8")
    key.chmod(0o644)
    cert.chmod(0o644)
    (fixture_dir / "nginx.conf").write_text(f'''pid /tmp/nginx.pid;
error_log /dev/stderr warn;
events {{ worker_connections 128; }}
http {{
  include /etc/nginx/mime.types;
  access_log /dev/stdout;
  client_body_temp_path /tmp/client_body;
  proxy_temp_path /tmp/proxy;
  fastcgi_temp_path /tmp/fastcgi;
  uwsgi_temp_path /tmp/uwsgi;
  scgi_temp_path /tmp/scgi;
  server {{ listen 8443 ssl; server_name homepage.localhost unlisted.localhost;
    ssl_certificate /fixtures/localhost.crt; ssl_certificate_key /fixtures/localhost.key;
    location / {{ proxy_pass http://127.0.0.1:3000;
      proxy_set_header Host $http_host; proxy_set_header X-Forwarded-Host $http_host;
      proxy_set_header X-Forwarded-Proto https; proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    }}
  }}
  server {{ listen 8443 ssl; server_name docker-web.localhost;
    ssl_certificate /fixtures/localhost.crt; ssl_certificate_key /fixtures/localhost.key;
    location / {{ proxy_pass http://127.0.0.1:8080;
      proxy_set_header Host $http_host; proxy_set_header X-Forwarded-Host $http_host;
      proxy_set_header X-Forwarded-Proto https; proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    }}
  }}
}}\n''', encoding="utf-8")
    # GIVEN a default-deny web deployment and a real Homepage process without a Docker socket
    homepage_container = f"{run_id}-homepage"
    inner("create", "--name", homepage_container, "--network", "host",
          "-e", "HOSTNAME=127.0.0.1",
          "-e", f"HOMEPAGE_ALLOWED_HOSTS={homepage_host},{denied_host}",
          "ghcr.io/gethomepage/homepage:v2.9.1@sha256:62d91aa40aaa6ce04facb0d378d683f0b1e1b55c5d529153ecf589d87e5fd35e", quiet=True)
    inner("cp", "/fixtures/homepage", f"{homepage_container}:/app/config")
    inner("start", homepage_container, quiet=True)
    homepage_info = json.loads(inner("inspect", homepage_container, capture=True).stdout)[0]
    homepage_mounts = {mount["Destination"] for mount in homepage_info["Mounts"]}
    require("/var/run/docker.sock" not in homepage_mounts,
            "Homepage test container unexpectedly has a Docker socket")
    inner("run", "-d", "--name", f"{run_id}-gateway", "--network", "host",
          "--mount", "type=bind,source=/fixtures/nginx.conf,destination=/fixtures/nginx.conf,readonly",
          "--mount", "type=bind,source=/fixtures/localhost.crt,destination=/fixtures/localhost.crt,readonly",
          "--mount", "type=bind,source=/fixtures/localhost.key,destination=/fixtures/localhost.key,readonly",
          "--entrypoint", "/usr/bin/nginx", "docker-web/web:local",
          "-e", "stderr", "-g", "daemon off;", "-c", "/fixtures/nginx.conf", quiet=True)
    gateway_state = inner("inspect", "-f", "{{.State.Status}}", f"{run_id}-gateway",
                          capture=True).stdout.decode().strip()
    if gateway_state != "running":
        details = inner("inspect", "-f", "{{json .State}}", f"{run_id}-gateway",
                        capture=True).stdout.decode(errors="replace")
        gateway_logs = inner("logs", f"{run_id}-gateway", capture=True,
                             check=False).stdout.decode(errors="replace")
        raise ValueError(f"TLS gateway did not stay running: state={details} logs={gateway_logs}")
    gateway_config = inner("exec", f"{run_id}-gateway", "sh", "-c",
                            "nginx -t -c /fixtures/nginx.conf 2>&1", capture=True, check=False)
    require(gateway_config.returncode == 0,
            f"TLS gateway configuration failed: {gateway_config.stdout.decode(errors='replace')}")
    external_check = subprocess.run(
        ("curl", "--silent", "--show-error", "--fail", "--insecure",
         "--retry", "10", "--retry-connrefused", "--retry-delay", "1", "--max-time", "3",
         "--resolve", f"homepage.localhost:{host_port}:127.0.0.1",
         f"https://homepage.localhost:{host_port}/"),
        capture_output=True, check=False,
    )
    require(external_check.returncode == 0,
            f"TLS gateway is not reachable from host loopback: "
            f"{external_check.stderr.decode(errors='replace')}")
    browser_homepage_check(host_port, "default", run_id, fixture_container_id, network_id,
                           trace_dir / f"homepage-default-{run_id}.zip")

    # GIVEN malformed origins and browser-interpreted IPv4 forms in one-off Compose containers
    for invalid_origin in (
        "https://invalid.example/path",
        "https://127.0.0.1",
        "https://2130706433",
        "https://0177.0.0.1",
        "https://0x7f000001",
        "https://0x",
    ):
        rejected_compose = partial(
            docker, "exec", "-e", "DOCKER_HOST_SOCKET_PATH=/var/run/docker.sock",
            "-e", f"DOCKER_WEB_FRAME_ANCESTORS={invalid_origin}", name,
            "docker", "compose", "-p", name, "-f", f"/bundle/{compose_file}",
        )
        # WHEN the web entrypoint validates each value before serving
        rejected = rejected_compose("run", "--rm", "--no-deps", "--pull", "never", "web",
                                    quiet=True, check=False)
        # THEN invalid configuration exits before the existing web service is recreated
        require(rejected.returncode == 64,
                f"invalid frame origin {invalid_origin} did not fail closed with status 64: "
                f"{rejected.returncode}")

    # WHEN only the web service is recreated with Homepage and digit-leading DNS origins allowed
    allowed_origins = f"https://{homepage_host} https://3home https://home.3internal"
    allowed_compose = partial(
        docker, "exec", "-e", "DOCKER_HOST_SOCKET_PATH=/var/run/docker.sock",
        "-e", f"DOCKER_WEB_FRAME_ANCESTORS={allowed_origins}", name,
        "docker", "compose", "-p", name, "-f", f"/bundle/{compose_file}",
    )
    allowed_compose("up", "-d", "--no-build", "--pull", "never", "--no-deps",
                    "--force-recreate", "web")
    web_id = container_id(allowed_compose, "web")
    wait_for(lambda: inner("inspect", "-f", "{{.State.Health.Status}}", web_id,
                           capture=True, check=False).stdout.strip() == b"healthy",
             60, "allowed web did not become healthy")
    headers, _body = response_parts(curl("-D", "-", f"{WEB_URL}/"))
    expected_policy = f"content-security-policy: frame-ancestors {allowed_origins}".encode()
    require(expected_policy in headers, f"unexpected allowed framing policy: {headers}")
    require(not any(line.startswith(b"x-frame-options:") for line in headers),
            "allowed deployment still emits a conflicting X-Frame-Options header")
    browser_mode = "auth" if auth else "allowed"
    if auth:
        (fixture_dir / "auth-compose.yaml").write_text(
            "services:\n  backend:\n    environment:\n"
            "      DOCKER_WEB_PASSWORD_FILE: /run/secrets/docker-web-password\n"
            f"      DOCKER_WEB_PUBLIC_ORIGIN: https://docker-web.localhost:{host_port}\n"
            "      DOCKER_WEB_SECURE_COOKIE: 'true'\n      DOCKER_WEB_COOKIE_SAME_SITE: none\n"
            "    volumes:\n      - /fixtures/password:/run/secrets/docker-web-password:ro\n", encoding="utf-8")
        compose("up", "-d", "--no-build", "--pull", "never", "--no-deps", "--force-recreate", "backend")
        wait_for(lambda: inner("inspect", "-f", "{{.State.Health.Status}}", container_id(compose, "backend"),
                               capture=True, check=False).stdout.strip() == b"healthy",
                 60, "HTTPS-origin auth backend did not become healthy")
    browser_homepage_check(host_port, browser_mode, run_id, fixture_container_id, network_id,
                           trace_dir / f"homepage-allowed-{run_id}.zip")
    logs = inner("logs", f"{run_id}-homepage", capture=True, check=False).stdout
    print(f"Homepage logs: {logs.decode(errors='replace')[-2000:]}", flush=True)


def verify_inventory(inner, curl, run_id, auth=False):
    network = f"docker-web-smoke-net-{run_id}"
    container = f"docker-web-smoke-container-{run_id}"
    inner("network", "create", network, quiet=True)
    inner("pull", "busybox:1.37", quiet=True)
    inner("run", "-d", "--name", container, "--network", network,
          "busybox:1.37", "sleep", "600", quiet=True)
    container_id = inner(
        "inspect", "-f", "{{.Id}}", container, capture=True
    ).stdout.decode().strip()
    network_id = inner(
        "network", "inspect", "-f", "{{.Id}}", network, capture=True
    ).stdout.decode().strip()
    verify_health(curl)
    inventory = {}
    auth_args = ("-b", "/tmp/docker-web-cookies") if auth else ()
    for endpoint in ("containers", "networks", "topology"):
        headers, body = response_parts(curl(*auth_args, "-D", "-", f"{WEB_URL}/api/{endpoint}"))
        require(b"cache-control: no-store" in headers, f"{endpoint} is missing no-store header")
        inventory[endpoint] = json.loads(body)

    topology = inventory["topology"]
    require(isinstance(topology, dict), "topology response is not an object")
    if auth:
        # GIVEN a private route export mounted read-only into the authenticated service
        # WHEN the same topology is requested with and without a session
        denied = curl("-o", "/dev/null", "-w", "%{http_code}", f"{WEB_URL}/api/topology",
                      check=False).stdout
        # THEN route data is only present in the authenticated response
        require(denied == b"401", f"configured topology was accessible without a session: {denied!r}")
        require(any(route.get("provider") == "nginx_proxy_manager"
                    and route.get("proxy_id") == "npm-production-smoke"
                    and route.get("hostnames") == ["private-route.example.test"]
                    for route in topology.get("proxy_routes", [])),
                "authenticated topology omitted the mounted proxy route")
    for key, expected in (("containers", container_id), ("networks", network_id)):
        for response in (inventory[key], topology.get(key)):
            require(
                isinstance(response, list) and any(item.get("id") == expected for item in response),
                f"{key}: fixture {expected} is missing",
            )
    require(
        any(
            edge.get("source") == container_id
            and edge.get("target") == network_id
            and edge.get("kind") == "membership"
            for edge in topology["edges"]
        ),
        "topology edge between the fixture container and network is missing",
    )

    # GIVEN the running fixture in topology
    metrics_url = f"{WEB_URL}/api/engines/local/containers/{container_id}/metrics"
    # WHEN the UI-facing endpoint is called through the production web proxy
    if auth:
        denied = curl("-o", "/dev/null", "-w", "%{http_code}", metrics_url, check=False).stdout
        require(denied == b"401", f"metrics were accessible without a session: {denied!r}")
    headers, body = response_parts(curl(*auth_args, "-D", "-", metrics_url))
    sample = json.loads(body)
    # THEN the authenticated running-container sample came through the exact Docker stats route
    require(b"cache-control: no-store" in headers, "metrics response is missing no-store header")
    require(sample.get("status") == "available" and sample.get("container_id") == container_id,
            f"metrics for the production fixture are unavailable: {sample}")
    require(isinstance(sample.get("memory_used_bytes"), int) and sample["memory_used_bytes"] >= 0,
            f"metrics did not include Docker-reported memory usage: {sample}")
    return container_id, network_id


def verify_logs(inner, curl, proxy, run_id, auth=False):
    history_name = f"docker-web-smoke-logs-{run_id}"
    follow_name = f"docker-web-smoke-follow-{run_id}"
    follow_project = f"smoke-{run_id}"
    inner(
        "run", "-d", "--name", history_name, "busybox:1.37",
        "sh", "-c", "echo smoke-log-marker; sleep 60", quiet=True,
    )
    inner(
        "run", "-d", "--name", follow_name,
        "--label", f"com.docker.compose.project={follow_project}",
        "--label", "com.docker.compose.service=api", "busybox:1.37",
        "sh", "-c",
        "while [ ! -f /tmp/smoke-live ]; do sleep 0.1; done; "
        "echo smoke-live-marker; sleep 30",
        quiet=True,
    )
    history_id = inner(
        "inspect", "-f", "{{.Id}}", history_name, capture=True
    ).stdout.decode().strip()
    follow_id = inner(
        "inspect", "-f", "{{.Id}}", follow_name, capture=True
    ).stdout.decode().strip()
    require(
        len(history_id) == 64 and len(follow_id) == 64,
        f"log fixtures did not produce full IDs: {history_id!r}, {follow_id!r}",
    )

    canonical = "follow=false&stdout=true&stderr=true&since=0&until=0&timestamps=true&tail=10"
    history_path = f"/containers/{history_id}/logs?{canonical}"
    proxy_curl = partial(
        inner, "exec", proxy, "curl", "--silent", "--show-error",
        "--unix-socket", PROXY_SOCKET, capture=True,
    )

    def proxy_history():
        headers, body = response_parts(proxy_curl("-D", "-", f"http://localhost{history_path}"))
        require(headers, "proxy log history returned no HTTP headers")
        status_line = headers[0].split(b" ", 2)
        require(len(status_line) == 3, f"unexpected log status line: {headers[0]!r}")
        status = status_line[1]
        require(status == b"200", f"proxy log history returned HTTP {status!r}")
        return body

    wait_for(
        lambda: b"smoke-log-marker" in proxy_history(),
        10,
        "proxy log history never returned smoke-log-marker",
    )

    uppercase_id = "A" + history_id[1:]
    for path in (
        f"/containers/{history_name}/logs?{canonical}",
        f"/containers/{history_id[:12]}/logs?{canonical}",
        f"/containers/{uppercase_id}/logs?{canonical}",
    ):
        code = curl_status(inner, proxy, "GET", path)
        require(code == b"403", f"unexpected log path status for {path}: {code!r}")
    for tail in ("all", "1001"):
        path = (
            f"/containers/{history_id}/logs?follow=false&stdout=true&stderr=true"
            f"&since=0&until=0&timestamps=true&tail={tail}"
        )
        code = curl_status(inner, proxy, "GET", path)
        require(code == b"400", f"unexpected log query status for {path}: {code!r}")
    extra_path = f"/containers/{history_id}/logs?{canonical}&probe=1"
    code = curl_status(inner, proxy, "GET", extra_path)
    require(code == b"400", f"unexpected log query status for {extra_path}: {code!r}")
    code = curl_status(inner, proxy, "POST", history_path)
    require(code == b"405", f"unexpected POST log status: {code!r}")

    history_url = f"{WEB_URL}/api/containers/{history_id}/logs?tail=10"
    stream_url = f"{WEB_URL}/api/containers/{follow_id}/logs/stream?tail=0"
    project_stream_url = f"{WEB_URL}/api/project-logs/stream?engine_id=local&project={follow_project}&services=api"
    auth_args = ("-b", "/tmp/docker-web-cookies") if auth else ()
    if auth:
        for url in (history_url, stream_url, project_stream_url):
            denied = curl("--max-time", "3", "-o", "/dev/null", "-w", "%{http_code}", url,
                          check=False).stdout.strip()
            require(denied == b"401", f"unauthenticated logs request returned {denied!r}")

    history = json.loads(curl(*auth_args, history_url).stdout)
    entries = history.get("entries")
    require(isinstance(entries, list), "web log history entries are not a list")
    require(
        any(
            entry.get("line") == "smoke-log-marker"
            and isinstance(entry.get("timestamp"), str)
            for entry in entries
        ),
        "web log history is missing smoke-log-marker with a timestamp",
    )

    fixture = f"docker-web-smoke-{run_id}"
    process = subprocess.Popen(
        (
            "docker", "exec", fixture, "curl", "--fail", "--silent", "--no-buffer",
            "--max-time", "8", *auth_args, project_stream_url,
        ),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        time.sleep(1)
        inner("exec", follow_name, "sh", "-c", "touch /tmp/smoke-live", quiet=True)
        try:
            stdout, stderr = process.communicate(timeout=15)
        except subprocess.TimeoutExpired:
            process.kill()
            process.communicate()
            raise ValueError("live log stream did not finish within 15s")
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
    require(
        b"smoke-live-marker" in stdout,
        f"project live log stream through nginx is missing smoke-live-marker; exit={process.returncode}, "
        f"stderr={stderr[-400:]!r}",
    )
    require(b'"type":"start"' in stdout and b'"type":"line"' in stdout,
            f"nginx did not deliver project NDJSON start and line frames: {stdout[-800:]!r}")


def smoke(mode, bundle, compose_file, homepage=False, auth=False):
    docker("compose", "version", quiet=True)
    docker("info", quiet=True)
    version = docker("version", "--format", "{{.Server.Version}}", capture=True)
    server = version.stdout.decode().strip()
    require(server.partition(".")[0].isdigit() and int(server.partition(".")[0]) >= 28,
            f"Docker >=28 required; found {server}")

    run_id = f"{int(time.time())}-{os.getpid()}-{secrets.token_hex(2)}"
    name = f"docker-web-smoke-{run_id}"
    fixture_dir = Path(tempfile.mkdtemp(prefix="docker-web-smoke-")) if homepage or auth else None
    host_port = None
    execute = partial(docker, "exec", name)

    def inner(*args, interactive=False, **kwargs):
        if interactive:
            return docker("exec", "-i", name, "docker", *args, **kwargs)
        return execute("docker", *args, **kwargs)

    compose_args = ["-p", name, "-f", f"/bundle/{compose_file}"]
    if auth:
        (fixture_dir / "password").write_text("isolated-smoke-password\n", encoding="utf-8")
        (fixture_dir / "auth-compose.yaml").write_text(
            "services:\n  backend:\n    environment:\n      DOCKER_WEB_PASSWORD_FILE: /run/secrets/docker-web-password\n"
            "      DOCKER_WEB_PUBLIC_ORIGIN: http://127.0.0.1:8080\n      DOCKER_WEB_SECURE_COOKIE: 'false'\n"
            "    volumes:\n      - /fixtures/password:/run/secrets/docker-web-password:ro\n", encoding="utf-8")
        compose_args.extend(("-f", "/fixtures/auth-compose.yaml"))
        route_dir = fixture_dir / "proxy-routes"
        route_dir.mkdir(mode=0o755)
        (route_dir / "route-export.json").write_text(json.dumps({
            "schema_version": 1,
            "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "proxy_hosts": [{
                "id": "smoke",
                "enabled": False,
                "domain_names": ["private-route.example.test"],
                "forward_scheme": "http",
                "forward_host": "198.51.100.23",
                "forward_port": 8080,
            }],
        }), encoding="utf-8")
        (fixture_dir / "routes-compose.yaml").write_text(
            "services:\n  backend:\n    environment:\n"
            "      DOCKER_WEB_PROXY_ROUTE_SOURCES: >-\n"
            '        [{"provider":"nginx_proxy_manager","proxy_id":"npm-production-smoke",'
            '"path":"/run/docker-web/proxy-routes/route-export.json","network":"bridge"}]\n'
            "    volumes:\n      - /fixtures/proxy-routes:/run/docker-web/proxy-routes:ro\n",
            encoding="utf-8",
        )
        compose_args.extend(("-f", "/fixtures/routes-compose.yaml"))
    compose = partial(
        docker, "exec", "-e", "DOCKER_HOST_SOCKET_PATH=/var/run/docker.sock",
        "-e", "DOCKER_WEB_FRAME_ANCESTORS=",
        name, "docker", "compose", *compose_args,
    )
    curl = partial(execute, "curl", "--fail", "--silent", "--show-error", capture=True)
    print(f"Starting private {DIND_IMAGE} for {mode} smoke ({run_id})", flush=True)
    fixture_args = ["run", "-d", "--privileged", "--name", name,
                    "--label", f"com.docker-web.production-smoke={run_id}",
                    "--mount", f"type=bind,source={bundle},target=/bundle,readonly"]
    if fixture_dir:
        if homepage:
            fixture_args.extend(("-p", "127.0.0.1::8443"))
        fixture_args.extend(("--mount", f"type=bind,source={fixture_dir},target=/fixtures,readonly"))
    fixture_args.extend((DIND_IMAGE, "dockerd", "--host=unix:///var/run/docker.sock", "--storage-driver=overlay2"))
    fixture = docker(*fixture_args, capture=True).stdout.decode().strip()
    try:
        if homepage:
            publication = docker("port", fixture, "8443/tcp", capture=True).stdout.decode().strip()
            require(publication.startswith("127.0.0.1:"),
                    f"TLS gateway is not published on loopback: {publication}")
            host_port = int(publication.rsplit(":", 1)[1])
        wait_for(
            lambda: inner("info", quiet=True, check=False).returncode == 0,
            90, "private DinD did not start",
        )
        if any(
            inner(tool, "version", quiet=True, check=False).returncode
            for tool in ("buildx", "compose")
        ):
            execute("apk", "add", "--no-cache", "docker-cli-compose", "docker-buildx", quiet=True)
        execute("sh", "-ec", "command -v curl || apk add --no-cache curl >/dev/null")
        inner("buildx", "version")
        inner("compose", "version")
        stat = execute("stat", "-c", "%u:%a", "/var/run/docker.sock", capture=True)
        require(stat.stdout.strip() == b"0:660", "unexpected private daemon socket permissions")

        if mode == "build":
            compose("build")
        else:
            load_images(inner, compose, bundle)
        compose("up", "-d", "--no-build", "--pull", "never", "--wait", "--wait-timeout", "180")

        services = {}
        for service in SERVICES:
            container = container_id(compose, service)
            services[service] = verify_service(service, container, inner)
        if auth:
            require(any(mount["Type"] == "bind" and not mount["RW"]
                        and mount["Destination"] == "/run/docker-web/proxy-routes"
                        for mount in services["backend"]["Mounts"]),
                    "proxy route export directory is not mounted read-only")
        verify_proxy(inner, container_id(compose, "docker-socket-proxy"))
        wait_for(
            lambda: (curl(f"{WEB_URL}/api/auth/status", check=False).returncode == 0 if auth else curl(f"{WEB_URL}/api/topology", check=False).returncode == 0),
            15, "API did not recover after proxy rate limiting",
        )
        compose("up", "-d", "--no-build", "--pull", "never", "--no-deps",
                "--force-recreate", "docker-socket-proxy")
        proxy = container_id(compose, "docker-socket-proxy")

        def proxy_healthy():
            result = inner(
                "inspect", "-f", "{{.State.Health.Status}}", proxy, capture=True, check=False
            )
            return result.returncode == 0 and result.stdout.strip() == b"healthy"

        wait_for(proxy_healthy, 60, "proxy did not recover after recreation")
        verify_socket(inner, proxy)
        verify_health(curl)
        if not auth:
            verify_web_event_stream(curl)
        verify_web(curl)
        if auth:
            verify_password_auth(inner, compose, curl, container_id(compose, "backend"), execute)
        fixture_container, fixture_network = verify_inventory(inner, curl, run_id, auth=auth)
        verify_logs(inner, curl, proxy, run_id, auth=auth)

        ports = services["web"]["NetworkSettings"]["Ports"].get("8080/tcp")
        require(
            ports and all(port["HostIp"] in ("127.0.0.1", "::1") for port in ports),
            f"web publication is not loopback-bound: {ports}",
        )
        for service in ("docker-socket-proxy", "backend"):
            info = services[service]
            require(
                not any((info["NetworkSettings"]["Ports"] or {}).values()),
                f"{service} has published ports",
            )
        if homepage:
            trace_dir = ROOT / "frontend/docker-web-ui/test-results"
            trace_dir.mkdir(exist_ok=True)
            homepage_fixture(inner, compose, curl, run_id, fixture_container, fixture_network,
                             fixture_dir, host_port, name, compose_file, trace_dir, auth=auth)
    except BaseException:
        compose("ps", "-a", check=False)
        compose("logs", "--tail", "80", check=False)
        if homepage:
            for container_name in (f"{run_id}-homepage", f"{run_id}-gateway"):
                logs = docker("exec", name, "docker", "logs", "--tail", "80", container_name,
                              capture=True, check=False).stdout
                print(f"{container_name} logs:\n{logs.decode(errors='replace')}", file=sys.stderr)
        docker("logs", "--tail", "50", fixture, check=False)
        raise
    finally:
        if docker("rm", "-fv", fixture, quiet=True, check=False).returncode:
            raise ValueError(f"could not remove owned DinD fixture: {fixture}")
        if fixture_dir:
            import shutil
            shutil.rmtree(fixture_dir, ignore_errors=True)
    print(f"PASS: {mode} production smoke completed in isolated DinD ({run_id})")


class Interrupted(Exception):
    def __init__(self, signum):
        self.signum = signum


def main():
    parser = argparse.ArgumentParser(prog="run_production_smoke.sh")
    modes = parser.add_subparsers(dest="mode", required=True)
    build = modes.add_parser("build")
    build.add_argument("--homepage", action="store_true",
                       help="also run the isolated official Homepage browser smoke")
    build.add_argument("--auth", action="store_true", help="also check password auth through production nginx")
    prebuilt = modes.add_parser("prebuilt")
    prebuilt.add_argument("compose_file", type=Path)
    args = parser.parse_args()
    if args.mode == "build":
        path = ROOT / "compose.yaml"
    else:
        path = args.compose_file.resolve()
        if not path.is_file():
            parser.error(f"Compose file not found: {args.compose_file}")

    def interrupt(signum, _frame):
        for handled_signal in (signal.SIGINT, signal.SIGTERM):
            signal.signal(handled_signal, signal.SIG_IGN)
        raise Interrupted(signum)

    for signum in (signal.SIGINT, signal.SIGTERM):
        signal.signal(signum, interrupt)
    try:
        smoke(args.mode, path.parent, path.name, homepage=getattr(args, "homepage", False), auth=getattr(args, "auth", False))
    except Interrupted as error:
        return 128 + error.signum
    except (OSError, subprocess.SubprocessError, ValueError, KeyError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
