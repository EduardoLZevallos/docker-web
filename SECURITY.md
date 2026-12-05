# Security

## Supported deployment boundary

Docker Web is a read-only inventory viewer for one local Docker daemon. It has
no built-in user authentication, authorization, TLS, or tenant isolation. It
reports the daemon's whole visible inventory (containers, networks, addresses,
and published-port metadata), rather than a per-user or per-project subset.
The default Compose deployment publishes the UI only on `127.0.0.1:8080` and
supports a rootful Docker Engine by default. Use an SSH tunnel or an
authentication-enforcing HTTPS reverse proxy for remote access; do not expose
the unauthenticated application directly to a network. Docker Engine 28 or
newer is required for the expected loopback port-publishing behavior.

The Docker socket is a privileged host boundary even when its bind mount is
read-only. The proxy runs as UID 0 to access the standard rootful socket, with
all Linux capabilities dropped and no network access. It accepts a
narrow Docker API allowlist, but access still reveals the complete inventory
available to the daemon. Rootless Docker is not part of release qualification.

The socket proxy permits only GET requests to the versioned and unversioned
ping, container-list, and network-list paths. Ping and network-list requests
accept no query parameters. Container-list requests accept no query or exactly
`all=true&size=false` or `all=false&size=false`. Unknown paths return 403 and
other methods return 405. A shared limiter covers every permitted request,
including ping. Defaults are 10 requests per second with a burst of 20. Set
`DOCKER_PROXY_RATE_PER_SECOND` and `DOCKER_PROXY_RATE_BURST` in the deployment
environment or `.env` to positive integers of at most four digits. Saturated
requests receive 429. The backend API returns a generic `Docker connection
failed` error. Detailed daemon errors remain in server logs.

## Reporting a vulnerability

Please report suspected vulnerabilities through GitHub's **Private vulnerability
reporting** for this repository. Repository maintainers must enable Private
vulnerability reporting in the repository's **Settings → Code security and
analysis** first. Do not put sensitive exploit details in a public issue.

## Releases and verification

Deployment archives use `docker-web-vX.Y.Z.tar.gz` and contain `compose.yaml`
and `deploy/config/config.yaml`. Release images are published under:

- `ghcr.io/eduardolzevallos/docker-web/backend`
- `ghcr.io/eduardolzevallos/docker-web/web`
- `ghcr.io/eduardolzevallos/docker-web/docker-socket-proxy`

Before deploying, compare downloaded archive checksums and image digests with
the GitHub release metadata. Verify GitHub artifact attestations with the GitHub
CLI, for example:

```sh
gh attestation verify docker-web-vX.Y.Z.tar.gz \
  --repo EduardoLZevallos/docker-web --source-ref refs/tags/vX.Y.Z \
  --signer-workflow EduardoLZevallos/docker-web/.github/workflows/release.yml
gh attestation verify "oci://$(jq -r .images.backend.ref release-manifest.json)" \
  --repo EduardoLZevallos/docker-web --source-ref refs/tags/vX.Y.Z \
  --signer-workflow EduardoLZevallos/docker-web/.github/workflows/release.yml
```

Repeat image verification for `web` and `docker-socket-proxy`. Attestations
provide provenance to evaluate; verify the expected repository, workflow, and
release identity rather than treating successful cryptographic verification as
an independent security audit. The exact published artifact names and
attestation subjects must match the release.

## Repository security settings for maintainers

Configure GitHub repository rules before relying on releases:

1. Protect `main` with a ruleset or branch protection rule: require pull
   requests, require the **CI required** check from the **CI** workflow,
   dismiss stale approvals, and restrict
   force-pushes and deletion. Coordinate the stable check name with CI changes;
   do not silently replace it with a transient matrix job name.
2. Protect `v*` release tags with a tag ruleset that restricts creation,
   updating, and deletion to authorized release maintainers/workflows.
3. Set each of the three GHCR packages to public. On first publication, GHCR
   may create the staged packages as private. The workflow stops before tagging
   the version if anonymous digest access fails; set package visibility and
   rerun the failed publish job. Keep both platform runners enabled. Once the
   first release completes, verify anonymous `docker compose pull` and the
   installation on both architectures.
4. Optionally configure a GitHub Environment named `production-release` for
   production releases, with required reviewers and deployment restrictions.
   The release workflow must target this exact environment name if the
   environment gate is enabled; coordinate any name change with workflow
   configuration.
5. Enable Private vulnerability reporting as described above.

The tag workflow reruns required CI and audits dependency locks and all final
images. The High/Critical gate fails closed on findings or scanner errors;
review the per-architecture scanner artifacts to remediate before releasing.
The version tags point to the exact OCI manifests that passed scanning and
native smoke checks. Use the GitHub Release as the completion signal.

## Secret hygiene

Local `.env` files are ignored and must not contain committed credentials.
Provide deployment-specific values through the process environment or an
untracked local file. The tracked environment files previously contained only
non-secret local defaults and have been removed; their defaults remain
documented in the project and Compose configuration.
