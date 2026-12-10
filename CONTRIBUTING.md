# Contributing to Docker Web

Branch from `main` and keep each pull request focused. For bug reports, include
reproduction steps, expected and actual behavior, and the relevant Docker and
Compose versions. Use the [security reporting process](SECURITY.md#reporting-a-vulnerability)
for suspected vulnerabilities.

## Develop locally

The Rust API lives in [`backend/`](backend/) and the React UI in
[`frontend/docker-web-ui/`](frontend/docker-web-ui/). Use the toolchain versions
in the [CI workflow](.github/workflows/ci.yml). The
[local demo](frontend/docker-web-ui/README.md#one-command-local-demo) runs the UI
against a seeded, isolated Docker fixture.

Keep deployment-specific settings in the environment or an ignored local
`.env` file. If you change the API payload, update the frontend types and
[topology contract](docs/topology-api.md) where applicable.

## Run checks

For backend changes, run the Rust checks from the repository root.

```sh
(
  cd backend
  cargo fmt --all -- --check
  cargo clippy --locked --all-targets -- -D warnings
)
```

For frontend changes, run the frontend checks from the repository root.

```sh
(
  cd frontend/docker-web-ui
  npm ci
  npm run typecheck
  npm run test:unit
  npm run build
)
```

Prefer end-to-end coverage for behavior changes. Add unit tests for pure logic
that is impractical to exercise end to end. Use the isolated runners so the
application under test uses a private Docker daemon.

| Change | Command from the repository root |
| --- | --- |
| Backend API or topology | `bash backend/tests/run_backend_e2e.sh` |
| Browser behavior | `bash frontend/docker-web-ui/tests/run_frontend_e2e.sh` |
| Production Compose or images | `bash backend/tests/run_production_smoke.sh build` |

See the [backend runner guide](backend/tests/e2e_assets/README.md) and
[Playwright setup](frontend/docker-web-ui/README.md#browser-e2e) for prerequisites.

Backend [mutation testing](docs/mutation-testing.md) is available as a manual
diagnostic. It is not part of CI.

## Open a pull request

Target `main`. Use conventional commit prefixes such as `fix:` or `docs:`.
Describe the change, link any related issue, and list the checks you ran. For
visible UI changes, include screenshots showing the affected states. The
**CI required** check reports the result of the full CI suite.
