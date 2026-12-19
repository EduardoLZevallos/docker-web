//! Runs the isolated backend E2E suite once for the full mutation profile.
//!
//! This target is ignored during normal test runs. `backend/.cargo/mutants-all.toml`
//! selects it and points `DOCKER_WEB_E2E_RUNNER` at the original runner so the
//! runner can build and test cargo-mutants' current scratch copy of `backend/`.

use std::{env, path::PathBuf, process::Command};

#[test]
#[ignore = "mutation profile wrapper: runs the isolated Docker E2E suite"]
fn run_isolated_backend_e2e_suite_for_mutated_backend_returns_success() {
    // GIVEN the original E2E runner and the backend copy currently under mutation
    let runner = env::var_os("DOCKER_WEB_E2E_RUNNER")
        .map(PathBuf::from)
        .expect("set DOCKER_WEB_E2E_RUNNER to scripts/e2e_runner.py");
    assert!(
        runner.is_file(),
        "DOCKER_WEB_E2E_RUNNER does not exist: {}",
        runner.display()
    );
    let backend_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    // WHEN the complete isolated E2E suite runs against that copy
    let status = Command::new("python3")
        .arg(&runner)
        .arg("backend")
        .env("DOCKER_WEB_BACKEND", &backend_root)
        .status()
        .expect("run the backend E2E suite");

    // THEN the suite succeeds for the current mutation
    assert!(status.success(), "backend E2E suite failed with {status}");
}
