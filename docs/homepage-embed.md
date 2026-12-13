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

## Authenticated HTTPS reverse proxy

Docker Web has no built-in authentication. Keep the Compose web port bound to
loopback and place an authenticated TLS reverse proxy in front of it. Protect
both `/` and `/api/` with the same authentication policy. For example, an Nginx
server with TLS configured for `docker.example.com` can use:

```nginx
server {
    listen 443 ssl;
    server_name docker.example.com;
    # Configure ssl_certificate and ssl_certificate_key for this hostname.

    location / {
        auth_basic "Docker Web";
        auth_basic_user_file /etc/nginx/docker-web.htpasswd;
        proxy_pass http://127.0.0.1:8080;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-Proto https;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    }
}
```

This location protects both the UI and its `/api/` requests. If your proxy uses
separate locations, apply the same authentication there and preserve the
`/api/` path when proxying. Do not add an `X-Frame-Options` response header at
the proxy; it conflicts with the configured CSP policy. A browser must be able
to reach both Homepage and Docker Web over HTTPS, and the user's authenticated
session for `docker.example.com` must be available to the iframe. The browser
loads Docker Web directly; Homepage's server does not proxy its API calls.

To reuse a direct login, serve Homepage and Docker Web from HTTPS subdomains of
the same registrable domain, such as `home.example.com` and
`docker.example.com`. Firefox and other browsers can cache HTTP authentication
separately for each top-level site. A cross-site Homepage iframe can therefore
receive `401 Unauthorized` after the user successfully signs in to Docker Web
in its own tab.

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
