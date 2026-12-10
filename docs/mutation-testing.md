# Mutation testing

Backend mutation testing is a manual diagnostic, not a CI gate. It mutates
production Rust code and reports whether the existing tests notice the change.
It helps find weak assertions and untested behavior; it does not identify tests
that can simply be deleted.

## Prerequisites

Install the Rust toolchain used by CI and `cargo-mutants`:

```sh
cargo install --locked cargo-mutants@27.1.0
```

The full unit + E2E profile also needs the normal isolated E2E prerequisites:
Linux, Docker with privileged containers, Python 3.9+, and outbound registry
access on the first run.

## Run

From the repository root:

```sh
cargo mutants --manifest-path backend/Cargo.toml
```

If `/tmp` is a small tmpfs, point the scratch build at a larger filesystem:

```sh
TMPDIR=/var/tmp cargo mutants --manifest-path backend/Cargo.toml
```

The command uses [`backend/.cargo/mutants.toml`](../backend/.cargo/mutants.toml),
which runs only the fast, Docker-free targets:

- library unit tests
- `test_config`
- `api_error_regression`

The isolated Docker-in-Docker E2E suite is excluded from this fast profile
because it is too expensive to run once per mutant. The binary entrypoint is
also excluded because it only wires configuration, logging, and signals.

Reports are written to `backend/mutants.out/` and are ignored by Git.

## Full run with E2E

To run every mutant against the unit, config, API regression, and isolated E2E
suites:

```sh
DOCKER_WEB_E2E_RUNNER="$PWD/scripts/e2e_runner.py" \
TMPDIR=/var/tmp \
cargo mutants --manifest-path backend/Cargo.toml \
  --config backend/.cargo/mutants-all.toml --jobs 1
```

This profile uses [`backend/.cargo/mutants-all.toml`](../backend/.cargo/mutants-all.toml)
and includes `src/main.rs` because the E2E suite exercises the real binary. Each
mutant rebuilds the backend image and runs the complete E2E suite, so a full run
takes hours. Keep `--jobs 1`; parallel jobs would contend for Docker resources.

The wrapper test invokes the existing E2E runner against cargo-mutants' scratch
copy of `backend/`. The runner still owns image, container, and volume cleanup
for each mutant. Use the same `--file`, `--in-diff`, or `--re` filters to test a
smaller subset.

## Focused runs

List the selected mutants without running them:

```sh
cargo mutants --manifest-path backend/Cargo.toml --list
```

Mutate only one file:

```sh
cargo mutants --manifest-path backend/Cargo.toml --file src/config.rs
```

Mutate only lines changed by a diff:

```sh
git -C backend diff origin/main...HEAD --relative -- src > /tmp/backend-change.diff
cargo mutants --manifest-path backend/Cargo.toml --in-diff /tmp/backend-change.diff
```

The diff paths must be relative to `backend/`; `--relative` keeps them in the
form cargo-mutants expects.

## Interpret results

- **caught**: a test failed with the mutation applied. Good signal.
- **missed**: tests still passed. Investigate whether a meaningful behavior is
  untested or weakly asserted.
- **unviable**: the mutation did not compile. No action is needed.
- **timeout**: the mutation caused the tests to hang. Investigate or exclude the
  function with a documented reason.

Actionable output is in `backend/mutants.out/missed.txt` and
`backend/mutants.out/timeout.txt`. Diffs and logs for each mutant are also in
that directory.

For a missed mutant, prefer adding or strengthening a test at the public API or
behavior level instead of testing the mutated private implementation detail.
Equivalent or unreachable mutants can be skipped with `#[mutants::skip]` or an
`exclude_re` entry in the active cargo-mutants config, with a comment explaining
why. Adding `#[mutants::skip]` requires the `mutants` crate as a regular
dependency; add it with `cargo add` only when a skip is actually needed.

Do not delete existing tests solely because they do not catch a particular
mutant. Browser and Docker integration behavior is covered by Playwright and the
isolated E2E suite, which are outside this mutation run.

## Current fast-profile result

The fast profile with `cargo-mutants 27.1.0` finds 52 mutants: 22 caught, 4
missed, and 26 unviable. The remaining missed mutants are a triage backlog, not a
reason to remove tests:

- `timestamp_now` returning a fixed string: the API regression test only checks
  that the timestamp is non-empty.
- `configure_routes` becoming a no-op: route wiring is exercised by E2E.
- `DockerClient::ping` and `DockerClient::list_containers` returning success or
  an empty list: Docker integration is exercised by E2E.

Add a focused test for the timestamp gap if it becomes important. The
route-wiring and Docker client gaps should stay covered by the isolated E2E
suite unless a fast, non-flaky test can exercise the same behavior.

## Full-profile baseline

The first unit + E2E run, before the empty-socket test was added, took 78
minutes: 25 caught, 1 missed, 26 unviable, and 1 timeout. The only missed mutant
was `validate_socket_path`; the new empty-path config test now catches it in the
fast profile.

`configure_routes` timed out because an empty router makes every E2E health wait
expire, so it is excluded from `mutants-all.toml` instead of consuming the full
mutation timeout. The route wiring is already covered by the E2E suite.

Treat full-profile results as advisory. A focused validation run reported
`validate_socket_path` as caught only because
`given_image_build_failure_when_startup_runs_then_owned_resources_are_removed`
failed independently; the full run then reported it as missed. An unrelated E2E
flake can therefore create a false `caught` result. The fast unit profile is
more stable and is the better routine signal.


