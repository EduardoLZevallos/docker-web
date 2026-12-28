# Embed Docker Web in Homepage

Docker Web blocks framing by default with `X-Frame-Options: DENY`. To embed its
interactive graph, set `DOCKER_WEB_FRAME_ANCESTORS` to the exact HTTPS origin of
your Homepage instance. Docker Web validates the value before Nginx starts and
emits it as a CSP `frame-ancestors` policy. The configured value is a
space-separated list of HTTPS DNS origins, with an optional numeric port:

```dotenv
DOCKER_WEB_FRAME_ANCESTORS=https://home.example.com
```

For a nonstandard HTTPS port, include it, for example
`https://home.example.com:8443`. Multiple origins can be separated by spaces.
Use DNS hostnames (ASCII or punycode), not IP addresses. Do not include a path,
trailing slash, wildcard, or HTTP scheme. Keep the value in the deployment's
ignored `.env` file. An unset or empty value preserves the default deny policy.

Recreate the web service after changing `.env`:

```sh
docker compose up -d --no-build --force-recreate web
```

In Homepage's `services.yaml`, point the iframe at the HTTPS address users can
reach from their browser:

```yaml
- Infrastructure:
    - Docker Web:
        widget:
          type: iframe
          name: Docker Web
          src: https://docker.example.com/
```

Set a comfortable height in Homepage's `custom.css` (the selector matches the
Docker Web URL):

```css
iframe[src^="https://docker.example.com"] {
  height: 800px !important;
}
```

Omit `allowScrolling: no`; it disables pointer interaction with the embedded
graph. The URL in `src` must use the same Docker Web hostname and port users
open directly. Browser requests for the page, static assets, and `/api/` all go
to that address. The Docker Web container itself stays published on loopback by
Compose; expose it through a reverse proxy that the browser can reach.

## Password authentication

Docker Web can authenticate directly at the backend. Set exactly one of
`DOCKER_WEB_PASSWORD_FILE` (a mounted file containing the password) or
`DOCKER_WEB_PASSWORD_HASH` (an Argon2id PHC hash) in the backend environment.
Set `DOCKER_WEB_PUBLIC_ORIGIN` to the exact browser origin, including its port
when nonstandard. For a local HTTP-only install, use
`DOCKER_WEB_PUBLIC_ORIGIN=http://127.0.0.1:8080` and explicitly set
`DOCKER_WEB_SECURE_COOKIE=false`; startup permits this only for loopback
origins. HTTPS deployments should keep secure cookies enabled and set the
public HTTPS origin explicitly, especially when TLS terminates at an outer
proxy. Forwarded scheme headers are not trusted for origin checks. For
example, keep the password file outside the repository and mount it read-only
at `/run/secrets/docker-web-password`:

```yaml
services:
  backend:
    environment:
      DOCKER_WEB_PASSWORD_FILE: /run/secrets/docker-web-password
    volumes:
      - /secure/path/docker-web-password:/run/secrets/docker-web-password:ro
```

The exact public origin is required while auth is enabled; the backend does not
infer the browser's HTTPS scheme from forwarded headers. For an outer proxy,
preserve the browser authority (including a nonstandard port) with
`proxy_set_header Host $http_host;`.

Sessions expire after eight hours by default. Set
`DOCKER_WEB_SESSION_TTL_SECONDS` (60–2592000) to change that. Set
`DOCKER_WEB_LOGIN_THROTTLE_SECONDS` (1–300, default 2) to tune the per-peer
login attempt interval. Sessions use opaque in-memory tokens; restarting the
backend revokes all sessions. Run one backend instance unless session sharing
is added. Use HTTPS and set
`DOCKER_WEB_SECURE_COOKIE=true`; `DOCKER_WEB_COOKIE_SAME_SITE` defaults to
`strict`. To embed across sites, explicitly set it to `none` with secure
cookies enabled and configure the exact Homepage HTTPS origin in
`DOCKER_WEB_FRAME_ANCESTORS`. This allows the authenticated session in that
iframe; embedding remains denied by default. Browsers may block third-party
cookies even with `SameSite=None`; in that case, use Homepage and Docker Web on
the same site or sign in again within the embedded frame if the browser allows
it. The application reports expiry and rechecks protected API access, so server
revocation is enforced on the next request.
Login attempts are limited per backend peer IP. Requests sharing one reverse
proxy are limited as a group; client-supplied forwarded-IP headers are ignored.

Keep the Compose web port bound to loopback and use an authenticated TLS reverse
proxy for external access. Protecting Docker Web's own backend routes means
inventory stays private even when requests bypass the proxy. A TLS proxy for
`docker.example.com` can use:

```nginx
server {
    listen 443 ssl;
    server_name docker.example.com;
    # Configure ssl_certificate and ssl_certificate_key for this hostname.

    location / {
        auth_basic "Docker Web";
        auth_basic_user_file /etc/nginx/docker-web.htpasswd;
        proxy_pass http://127.0.0.1:8080;
        proxy_set_header Host $http_host;
        proxy_set_header X-Forwarded-Proto https;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    }
}
```

Do not add an `X-Frame-Options` response header at the proxy; it conflicts with
the configured CSP policy. The browser loads Docker Web directly; Homepage's
server does not proxy its API calls.

## Isolated demo and browser evidence

With Docker, Node 26, the frontend dependencies installed, and Playwright
Chromium available, run the production stack and real Homepage container in a
private nested Docker daemon:

```sh
cd frontend/docker-web-ui
npm ci
npx playwright install chromium
cd ../..
bash backend/tests/run_production_smoke.sh build --homepage
```

Add `--auth` to exercise the production nginx password flow and sign in from an
allowed HTTPS Homepage iframe with `SameSite=None; Secure`:

```sh
bash backend/tests/run_production_smoke.sh build --auth --homepage
```

The smoke seeds a disposable container and network, starts the pinned Homepage
v2.9.1 image without a Docker socket, and uses a private TLS gateway. It checks
the default block, an allowed interactive graph, and a blocked unlisted origin.
The smoke writes `frontend/docker-web-ui/test-results/homepage-demo.png` and
`homepage-allowed-<run-id>.zip` in the same directory. Open the trace using the
locked Playwright version:

```sh
cd frontend/docker-web-ui
npx playwright show-trace test-results/homepage-allowed-<run-id>.zip
```
