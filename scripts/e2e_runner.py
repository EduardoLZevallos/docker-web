"""Run the backend suite, Playwright suite, or live demo in private fixtures."""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from urllib.error import URLError
from urllib.parse import urlsplit
from urllib.request import ProxyHandler, build_opener


ROOT = Path(__file__).resolve().parents[1]
# Mutation testing runs this script from the original checkout but points it at
# the copied backend tree that cargo-mutants is currently mutating.
BACKEND = Path(os.environ.get("DOCKER_WEB_BACKEND") or ROOT / "backend").resolve()
FRONTEND = ROOT / "frontend" / "docker-web-ui"
BACKEND_RUNNER = BACKEND / "tests" / "run_backend_e2e.sh"
SUITE_LABEL = "com.docker-web.e2e.suite"
HOST_MODE_ENV = "DOCKER_WEB_E2E_HOST_MODE"
BACKEND_MODE_EXCLUSIONS = {
    "single": ("e2e_support::multi_host::",),
    # These cases exercise the legacy response when its only daemon is unavailable.
    "multi": (
        "given_running_fixture_when_daemon_outage_and_restart_occur_then_backend_recovers_without_restarting",
        "given_unresponsive_daemon_when_endpoints_read_then_responses_are_bounded",
    ),
}


class Interrupted(Exception):
    """Carry the signal to the child before unwinding its cleanup."""

    def __init__(self, signum):
        self.signum = signum


def setting(name, default):
    return os.environ.get(name) or default


def host_modes():
    mode = setting(HOST_MODE_ENV, "")
    if mode == "both":
        return ("single", "multi")
    if mode in ("", "single", "multi"):
        return (mode,)
    raise ValueError(f"{HOST_MODE_ENV} must be single, multi, or both")


def seconds(name, default):
    value = setting(name, str(default))
    if not re.fullmatch(r"[0-9]+", value):
        raise ValueError(f"{name} must be a non-negative integer")
    return int(value)


def exit_code(returncode):
    return 128 - returncode if returncode < 0 else returncode


def signal_process(process, signum, *, group):
    try:
        if group:
            os.killpg(process.pid, signum)
        else:
            process.send_signal(signum)
    except ProcessLookupError:
        pass


def stop_process(process, signum, timeout, mode):
    if process.poll() is not None:
        return
    if mode == "cargo":
        # Give the Rust test binary a chance to remove its fixtures before
        # stopping Cargo. If Cargo has no child yet, signal Cargo itself.
        try:
            result = subprocess.run(
                ["pgrep", "-P", str(process.pid)], capture_output=True, text=True
            )
        except FileNotFoundError:
            result = subprocess.run(
                ["ps", "-o", "pid=", "--ppid", str(process.pid)],
                capture_output=True,
                text=True,
            )
        signaled = False
        for pid in result.stdout.split():
            try:
                os.kill(int(pid), signum)
                signaled = True
            except ProcessLookupError:
                pass
        if not signaled:
            signal_process(process, signum, group=False)
    else:
        signal_process(process, signum, group=mode == "group")
    try:
        process.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        signal_process(process, signal.SIGKILL, group=True)
        process.wait()


@contextmanager
def child(command, timeout, *, mode="group", env=None, cwd=None):
    process = subprocess.Popen(command, start_new_session=True, env=env, cwd=cwd)
    signum = signal.SIGTERM
    try:
        yield process
    except Interrupted as error:
        signum = error.signum
        raise
    finally:
        stop_process(process, signum, timeout, mode)


def remove_image(tag):
    for _ in range(5):
        if subprocess.run(
            ["docker", "image", "inspect", tag], capture_output=True
        ).returncode:
            return True
        subprocess.run(["docker", "image", "rm", tag], capture_output=True)
        time.sleep(1)
    return bool(
        subprocess.run(["docker", "image", "inspect", tag], capture_output=True)
        .returncode
    )


def remove_suite_fixtures(suite_id):
    label = f"{SUITE_LABEL}={suite_id}"
    errors = []

    def checked(command, description):
        try:
            result = subprocess.run(command, capture_output=True, text=True)
        except OSError as error:
            errors.append(f"{description} failed: {error}")
            return None
        if result.returncode:
            errors.append(f"{description} failed: {result.stderr.strip() or result.returncode}")
            return None
        return result.stdout.split()

    for resource, list_args, remove_args in (
        ("containers", ["ps", "-aq"], ["rm", "-f"]),
        ("volumes", ["volume", "ls", "-q"], ["volume", "rm", "-f"]),
    ):
        list_command = ["docker", *list_args, "--filter", f"label={label}"]
        fixtures = checked(list_command, f"list suite-labeled {resource}")
        if fixtures:
            checked(["docker", *remove_args, *fixtures], f"remove suite-labeled {resource}")

        remaining = checked(list_command, f"verify suite-labeled {resource}")
        if remaining:
            errors.append(f"suite-labeled {resource} remain: {', '.join(remaining)}")
    return errors


def run_backend(args):
    modes = host_modes()
    timeout = seconds("DOCKER_WEB_E2E_SHUTDOWN_TIMEOUT_SECONDS", 120)
    suite_id = f"{time.time_ns()}-{os.getpid()}"
    default_tag = f"docker-web-e2e:suite-{suite_id}"
    tag = setting("DOCKER_WEB_E2E_SUITE_IMAGE", default_tag)
    env = dict(
        os.environ,
        DOCKER_WEB_E2E_SUITE_IMAGE=tag,
        DOCKER_WEB_E2E_SUITE_ID=suite_id,
    )
    coverage = os.environ.get("DOCKER_WEB_E2E_COVERAGE_DIR")
    coverage_dir = Path(coverage).resolve() if coverage else None
    if coverage_dir is not None:
        coverage_dir.mkdir(parents=True, exist_ok=True)
        profiles = Path(tempfile.mkdtemp(prefix="profiles.", dir=coverage_dir))
        env["DOCKER_WEB_E2E_COVERAGE_DIR"] = str(profiles)
    with tempfile.TemporaryDirectory() as work:
        work = Path(work)
        context = work / "context"
        (context / "backend").mkdir(parents=True)
        for name in ("Cargo.toml", "Cargo.lock"):
            shutil.copy2(BACKEND / name, context / "backend")
        shutil.copytree(BACKEND / "src", context / "backend" / "src")

        build = ["docker", "build"]
        if coverage_dir is not None:
            build += ["--build-arg", "E2E_COVERAGE=1"]
        build += ["--file", BACKEND / "tests/e2e_assets/Dockerfile", "--tag", tag, context]
        try:
            with child(build, timeout) as process:
                if process.wait():
                    print("error: backend test image build failed", file=sys.stderr)
                    return 1

            if coverage_dir is not None:
                container = subprocess.check_output(["docker", "create", tag], text=True).strip()
                binary = work / "docker-web"
                try:
                    subprocess.run(
                        ["docker", "cp", f"{container}:/usr/local/bin/docker-web", binary],
                        check=True,
                    )
                finally:
                    subprocess.run(
                        ["docker", "rm", container],
                        stdout=subprocess.DEVNULL,
                        check=True,
                    )

            command = [
                "cargo", "test", "--locked", "--manifest-path", BACKEND / "Cargo.toml",
                "--test", "backend_e2e", "--", "--test-threads=1", *args,
            ]
            status = 0
            for mode in modes:
                if mode:
                    print(f"==> Backend E2E in {mode}-host mode", flush=True)
                exclusions = [
                    arg for name in BACKEND_MODE_EXCLUSIONS.get(mode, ()) for arg in ("--skip", name)
                ]
                with child(
                    [*command, *exclusions], timeout, mode="cargo", env={**env, HOST_MODE_ENV: mode},
                ) as process:
                    result = exit_code(process.wait())
                status = status or result
            if coverage_dir is not None:
                command = [BACKEND / "tests/coverage_backend_e2e.sh", profiles, binary]
                with child(command, timeout) as process:
                    coverage_status = exit_code(process.wait())
                report = profiles / "coverage.json"
                if report.is_file():
                    shutil.copy2(report, coverage_dir / report.name)
                status = status or coverage_status
        finally:
            cleanup_errors = remove_suite_fixtures(suite_id)
            try:
                if not remove_image(tag):
                    cleanup_errors.append(f"owned test image {tag} remains after cleanup")
            except OSError as error:
                cleanup_errors.append(f"remove owned test image {tag} failed: {error}")
            for error in cleanup_errors:
                print(f"error: {error}", file=sys.stderr)
    return status or int(bool(cleanup_errors))


def frontend_env(*, playwright=False):
    env = os.environ.copy()
    node_paths = (
        Path.home() / ".local/bin",
        Path.home() / ".local/share/node/node-v26.13.1-linux-x64/bin",
    )
    path = env.get("PATH", os.defpath)
    for directory in node_paths:
        if directory.is_dir():
            path = f"{directory}{os.pathsep}{path}"
    env["PATH"] = path
    if not all(shutil.which(program, path=path) for program in ("node", "npm")):
        raise ValueError("Node 26.13.1 and npm are required on PATH")
    modules = FRONTEND / "node_modules"
    if not os.access(modules / ".bin/vite", os.X_OK):
        raise ValueError(f"frontend dependencies are missing; run npm ci in {FRONTEND}")
    if playwright and (
        not (modules / "@playwright/test/package.json").is_file()
        or not os.access(modules / ".bin/playwright", os.X_OK)
    ):
        raise ValueError(f"@playwright/test is missing; run npm ci in {FRONTEND}")
    return env


def run_step(label, command, env, deadline, shutdown_timeout, *, mode="group"):
    print(f"==> {label}", flush=True)
    with child(command, shutdown_timeout, env=env, mode=mode) as process:
        try:
            return exit_code(process.wait(timeout=max(0, deadline - time.monotonic())))
        except subprocess.TimeoutExpired:
            print(f"error: {label} exceeded its deadline", file=sys.stderr)
            return 124


def run_frontend(args):
    modes = host_modes()
    overall_timeout = seconds("FRONTEND_E2E_TIMEOUT_SECONDS", 3600)
    build_timeout = seconds("FRONTEND_E2E_BUILD_TIMEOUT_SECONDS", 600)
    shutdown_timeout = seconds("FRONTEND_E2E_SHUTDOWN_TIMEOUT_SECONDS", 180)
    deadline = time.monotonic() + overall_timeout
    env = frontend_env(playwright=True)
    if args:
        env["E2E_PLAYWRIGHT_ARGS"] = "\x1f".join(args) + "\x1f"
    elif os.environ.get("PLAYWRIGHT_ARGS"):
        env["E2E_PLAYWRIGHT_ARGS"] = os.environ["PLAYWRIGHT_ARGS"]

    env["VITE_E2E"] = "true"
    env["E2E_PLAYWRIGHT_TIMEOUT_SECONDS"] = setting(
        "E2E_PLAYWRIGHT_TIMEOUT_SECONDS", str(overall_timeout)
    )
    coverage = env.get("E2E_COVERAGE") == "true"
    if coverage:
        env["E2E_COVERAGE_MIN"] = setting("E2E_COVERAGE_MIN", "94.17")
        coverage_dir = FRONTEND / "coverage"
        if coverage_dir.is_symlink() or coverage_dir.is_file():
            coverage_dir.unlink()
        elif coverage_dir.exists():
            shutil.rmtree(coverage_dir)

    npm = ["npm", "--prefix", FRONTEND, "run"]
    if run_step(
        "typecheck and E2E UI build", [*npm, "build:e2e"], env,
        min(deadline, time.monotonic() + max(1, build_timeout)), shutdown_timeout,
    ):
        raise ValueError("frontend E2E build failed")
    if deadline - time.monotonic() < 1:
        print("error: frontend E2E deadline expired before browser tests", file=sys.stderr)
        return 124
    env["E2E_UI_PREBUILT"] = "true"
    status = 0
    for mode in modes:
        label = (
            f"Playwright in {mode}-host mode"
            if mode else "Playwright against backend and private DinD"
        )
        mode_env = {**env, HOST_MODE_ENV: mode}
        if len(modes) > 1:
            output_dir = Path(env.get("PLAYWRIGHT_OUTPUT_DIR", "test-results"))
            mode_env["PLAYWRIGHT_OUTPUT_DIR"] = str(output_dir / mode)
        result = run_step(
            label,
            [BACKEND_RUNNER, "playwright_frontend_e2e", "--ignored", "--exact", "--nocapture"],
            mode_env, deadline, shutdown_timeout, mode="leader",
        )
        status = status or result
    if status:
        raise ValueError("frontend browser E2E failed")
    if coverage and subprocess.run([*npm, "report:e2e-coverage"], env=env).returncode:
        raise ValueError("frontend E2E coverage report failed")
    return 0


def wait_until(ready, process, timeout, label, interval):
    deadline = time.monotonic() + timeout
    while not ready():
        if process.poll() is not None:
            raise ValueError(f"{label} exited before becoming ready")
        if time.monotonic() >= deadline:
            raise ValueError(f"{label} did not become ready within {timeout}s")
        time.sleep(interval)


def demo_origin(ready_file):
    try:
        payload = json.loads(ready_file.read_text())
        parsed = urlsplit(payload["base_url"])
        run_id = payload["run_id"]
        if (
            parsed.scheme not in ("http", "https") or not parsed.hostname
            or parsed.path not in ("", "/") or parsed.query or parsed.fragment
            or not isinstance(run_id, str) or not run_id
        ):
            raise ValueError
        host = f"[{parsed.hostname}]" if ":" in parsed.hostname else parsed.hostname
        default_port = 80 if parsed.scheme == "http" else 443
        port = f":{parsed.port}" if parsed.port not in (None, default_port) else ""
        return f"{parsed.scheme}://{host}{port}", run_id
    except (KeyError, TypeError, ValueError) as error:
        raise ValueError("demo readiness file is invalid") from error


def run_demo(_args):
    hold = seconds("DEMO_HOLD_SECONDS", 600)
    startup_timeout = seconds("DEMO_STARTUP_TIMEOUT_SECONDS", 300)
    vite_timeout = seconds("DEMO_VITE_STARTUP_TIMEOUT_SECONDS", 90)
    shutdown_timeout = seconds("DEMO_SHUTDOWN_TIMEOUT_SECONDS", 180)
    env = frontend_env()
    with tempfile.TemporaryDirectory(prefix="docker-web-demo.") as directory:
        ready_file = Path(directory) / "ready.json"
        backend_env = dict(env, DEMO_HOLD_SECONDS=str(hold), DEMO_READY_FILE=str(ready_file))
        print("==> starting isolated demo backend and fixtures", flush=True)
        command = [
            BACKEND_RUNNER, "demo_three_networks_with_fake_containers",
            "--ignored", "--exact", "--nocapture",
        ]
        with child(command, shutdown_timeout, mode="leader", env=backend_env) as backend:
            wait_until(
                lambda: ready_file.is_file() and ready_file.stat().st_size > 0,
                backend, startup_timeout, "demo backend", 0.2,
            )
            backend_url, run_id = demo_origin(ready_file)
            vite_env = dict(env, BACKEND_URL=backend_url)
            print("==> starting Vite dev UI", flush=True)
            opener = build_opener(ProxyHandler({}))
            ui_url = "http://localhost:5173"

            def ui_ready():
                try:
                    with opener.open(ui_url, timeout=2) as response:
                        return response.status == 200
                except (OSError, URLError):
                    return False

            with child(
                ["npm", "run", "dev"], shutdown_timeout, env=vite_env, cwd=FRONTEND
            ) as vite:
                wait_until(ui_ready, vite, vite_timeout, "Vite", 0.25)
                print(
                    f"\nDemo UI:    {ui_url}\nBackend API: {backend_url}\n"
                    f"Run ID:     {run_id}\n"
                    f"Hold:       {hold}s (Ctrl+C stops early and cleans up)\n",
                    flush=True,
                )
                while backend.poll() is None:
                    if vite.poll() is not None:
                        raise ValueError("Vite exited before the demo hold ended")
                    time.sleep(1)
                status = exit_code(backend.returncode)
    if status:
        print(f"error: demo backend failed with status {status}", file=sys.stderr)
    else:
        print("Demo hold ended; UI stopped and backend harness cleanup completed.")
    return status


def main():
    def interrupt(signum, _frame):
        if interrupt.received:
            return
        interrupt.received = True
        raise Interrupted(signum)

    interrupt.received = False
    for signum in (signal.SIGINT, signal.SIGTERM):
        signal.signal(signum, interrupt)

    runners = {"backend": run_backend, "frontend": run_frontend, "demo": run_demo}
    if len(sys.argv) < 2 or sys.argv[1] not in runners:
        print(
            "usage: e2e_runner.py {backend|frontend|demo} [arguments ...]",
            file=sys.stderr,
        )
        return 2
    try:
        return runners[sys.argv[1]](sys.argv[2:])
    except Interrupted as error:
        return 128 + error.signum
    except subprocess.CalledProcessError as error:
        print(f"error: {error}", file=sys.stderr)
        return exit_code(error.returncode)
    except (OSError, ValueError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
