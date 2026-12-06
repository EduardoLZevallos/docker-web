"""Build native OCI candidates and publish the same manifests after CI passes."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tarfile
import uuid


ROOT = Path(__file__).resolve().parents[1]
DOCKERFILES = {
    "backend": "backend/Dockerfile",
    "web": "frontend/docker-web-ui/Dockerfile",
    "docker-socket-proxy": "deploy/docker-socket-proxy/Dockerfile",
}
ARCHES = ("amd64", "arm64")
OCI_MANIFEST = "application/vnd.oci.image.manifest.v1+json"
OCI_INDEX = "application/vnd.oci.image.index.v1+json"
REVISION_LABEL = "org.opencontainers.image.revision"
CONFIG_PATH = Path("deploy/config/config.yaml")


def run(*args, capture=False, **kwargs):
    return subprocess.run(args, cwd=ROOT, check=True, capture_output=capture, **kwargs)


def output(*args):
    return run(*args, capture=True).stdout.decode().strip()


def require(condition, message):
    if not condition:
        raise ValueError(message)


def sha256(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def file_sha(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def source_sha():
    commit = output("git", "rev-parse", "HEAD")
    require(commit == os.getenv("GITHUB_SHA", commit), "checkout is not the release commit")
    return commit


def json_file(path, value):
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def candidate(archive, arch, revision):
    with tarfile.open(archive, "r:") as tar:
        def read(member):
            with tar.extractfile(member) as f:
                return f.read()

        def blob(descriptor):
            digest = descriptor["digest"]
            require(re.fullmatch(r"sha256:[0-9a-f]{64}", digest), f"invalid digest in {archive}")
            data = read("blobs/sha256/" + digest.removeprefix("sha256:"))
            require(sha256(data) == digest and len(data) == descriptor["size"], f"corrupt blob in {archive}")
            return json.loads(data)

        [manifest] = json.loads(read("index.json"))["manifests"]
        require(manifest["mediaType"] == OCI_MANIFEST, f"expected one OCI image manifest in {archive}")
        config = blob(manifest)["config"]
        image = blob(config)
        require((image["os"], image["architecture"]) == ("linux", arch), f"wrong platform in {archive}")
        require(image["config"]["Labels"][REVISION_LABEL] == revision, f"wrong source commit in {archive}")
        return {"manifest": manifest["digest"], "config": config["digest"]}


def compose_bundle(dest, images):
    dest.mkdir(parents=True, exist_ok=True)
    compose = json.loads(output(
        "docker", "compose", "-f", "compose.yaml", "config", "--format", "json",
        "--no-interpolate", "--no-normalize", "--no-path-resolution",
    ))
    require(compose["services"].keys() == images.keys(), "unexpected production Compose services")
    for service, settings in compose["services"].items():
        del settings["build"]
        settings["image"] = images[service]
    # Compose accepts JSON as YAML; this avoids a second YAML parser or a duplicate template.
    json_file(dest / "compose.yaml", compose)
    (dest / CONFIG_PATH.parent).mkdir(parents=True, exist_ok=True)
    shutil.copyfile(ROOT / CONFIG_PATH, dest / CONFIG_PATH)
    run("docker", "compose", "-f", str(dest / "compose.yaml"), "config", "--quiet")


def build(arch, directory):
    aliases = {"amd64": ("amd64", "x86_64"), "arm64": ("arm64", "aarch64")}
    require(os.uname().machine in aliases[arch], f"runner is not native linux/{arch}")
    daemon_arch = output("docker", "info", "--format", "{{.Architecture}}")
    require(daemon_arch in aliases[arch], f"Docker daemon is not native linux/{arch}")
    revision = source_sha()
    images = {name: f"docker-web/{name}:local" for name in DOCKERFILES}
    smoke = directory / "smoke"
    compose_bundle(smoke, images)
    expected_ids = {}
    builder = f"docker-web-release-{uuid.uuid4().hex[:12]}"
    source = f"https://github.com/{os.getenv('GITHUB_REPOSITORY', 'EduardoLZevallos/docker-web')}"
    run("docker", "buildx", "create", "--name", builder, "--driver", "docker-container")
    try:
        for name, dockerfile in DOCKERFILES.items():
            archive = directory / f"{name}.oci.tar"
            run(
                "docker", "buildx", "build", "--builder", builder, "--platform", f"linux/{arch}",
                "--provenance=false", "--sbom=false", "--file", dockerfile,
                "--label", f"{REVISION_LABEL}={revision}",
                "--label", f"org.opencontainers.image.source={source}",
                "--output", f"type=oci,dest={archive}", ".",
            )
            image = candidate(archive, arch, revision)
            # Only the inner smoke daemon loads these archives; the publisher copies the OCI originals.
            run("skopeo", "copy", f"oci-archive:{archive}",
                f"docker-archive:{smoke / (name + '.docker.tar')}:{images[name]}")
            expected_ids[name] = image["config"]
    finally:
        run("docker", "buildx", "rm", builder)
    json_file(smoke / "image-ids.json", expected_ids)


def registry_raw(ref, *, optional=False):
    result = subprocess.run(["skopeo", "inspect", "--raw", f"docker://{ref}"], capture_output=True)
    if result.returncode == 0:
        return result.stdout
    error = result.stderr.decode(errors="replace")
    if optional and re.search(r"manifest unknown|MANIFEST_UNKNOWN", error, re.IGNORECASE):
        return None
    raise RuntimeError(f"cannot read registry manifest for {ref}: {error.strip()}")


def checked_index(ref, children):
    raw = registry_raw(ref)
    index = json.loads(raw)
    require(index["mediaType"] == OCI_INDEX, f"expected an OCI index at {ref}")
    manifests = index["manifests"]
    expected = {("linux", arch, child["manifest"], OCI_MANIFEST) for arch, child in children.items()}
    actual = {
        (m["platform"]["os"], m["platform"]["architecture"], m["digest"], m["mediaType"])
        for m in manifests
    }
    require(len(manifests) == len(expected) and actual == expected, f"unexpected image manifest(s) at {ref}")
    return sha256(raw)


def publish(directory, version, registry):
    revision = source_sha()
    run_id, attempt = os.environ["GITHUB_RUN_ID"], os.environ["GITHUB_RUN_ATTEMPT"]
    require(run_id.isdecimal() and attempt.isdecimal(), "invalid run identity")
    stage_tag = f"candidate-{run_id}-{attempt}"
    release_dir = directory / "release"
    evidence = release_dir / "evidence"
    evidence.mkdir(parents=True, exist_ok=True)
    manifest = {"version": version, "source": revision, "images": {}}
    for name in DOCKERFILES:
        repository = f"{registry}/{name}"
        children = {}
        for arch in ARCHES:
            path = directory / f"candidate-{arch}"
            archive = path / f"{name}.oci.tar"
            child = candidate(archive, arch, revision)
            for suffix, key in (("spdx.json", "sbom"), ("grype.json", "scan")):
                source = path / f"{name}.{suffix}"
                target = evidence / f"{name}-{arch}.{suffix}"
                require(source.is_file() and source.stat().st_size > 0, f"missing {source}")
                shutil.copyfile(source, target)
                child[key] = {"name": target.name, "sha256": file_sha(target)}
            children[arch] = child
            ref = f"{repository}:{stage_tag}-{arch}"
            run("skopeo", "copy", "--preserve-digests", f"oci-archive:{archive}", f"docker://{ref}")
            require(sha256(registry_raw(ref)) == child["manifest"], f"pushed digest changed: {ref}")
        ref = f"{repository}:{stage_tag}"
        run("docker", "buildx", "imagetools", "create", "--tag", ref,
            *(f"{repository}@{children[arch]['manifest']}" for arch in ARCHES))
        index = checked_index(ref, children)
        manifest["images"][name] = {"ref": f"{repository}@{index}", "digest": index, "children": children}

    bundle = release_dir / "bundle"
    compose_bundle(bundle, {name: image["ref"] for name, image in manifest["images"].items()})
    archive = release_dir / f"docker-web-{version}.tar.gz"
    with tarfile.open(archive, "w:gz") as tar:
        tar.add(bundle / "compose.yaml", arcname="compose.yaml")
        tar.add(bundle / CONFIG_PATH, arcname=str(CONFIG_PATH))
        tar.add(ROOT / "LICENSE", arcname="LICENSE")
    manifest_path = release_dir / "release-manifest.json"
    json_file(manifest_path, manifest)
    checksums = [archive, manifest_path, *sorted(evidence.iterdir())]
    (release_dir / "SHA256SUMS").write_text(
        "".join(f"{file_sha(path)}  {path.name}\n" for path in checksums), encoding="utf-8",
    )
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as outputs:
        for name, image in manifest["images"].items():
            outputs.write(f"{name}={image['digest']}\n")


def promote(directory, version, registry):
    manifest = json.loads((directory / "release/release-manifest.json").read_text(encoding="utf-8"))
    require(manifest["version"] == version and manifest["source"] == source_sha(), "wrong release manifest")
    pending = []
    # Check all three tags before making any changes. Only an explicit
    # manifest-not-found response is treated as an unused tag.
    for name in DOCKERFILES:
        image = manifest["images"][name]
        repository = f"{registry}/{name}"
        ref = f"{repository}:{version}"
        require(image["ref"] == f"{repository}@{image['digest']}", f"wrong repository for {name}")
        require(checked_index(image["ref"], image["children"]) == image["digest"], f"candidate changed: {name}")
        current = registry_raw(ref, optional=True)
        if current is None:
            pending.append((ref, image))
        else:
            require(sha256(current) == image["digest"], f"refusing to overwrite existing tag {ref}")
    for ref, image in pending:
        # A single index source is copied verbatim by imagetools.
        run("docker", "buildx", "imagetools", "create", "--tag", ref, image["ref"])
        require(sha256(registry_raw(ref)) == image["digest"], f"promoted digest changed: {ref}")


def promote_main(directory, revision, registry, *, update_main):
    manifest = json.loads((directory / "release/release-manifest.json").read_text(encoding="utf-8"))
    require(
        manifest["version"] == "main" and manifest["source"] == revision == source_sha(),
        "wrong main image manifest",
    )
    require(re.fullmatch(r"[0-9a-f]{40}", revision), "invalid source commit")
    pending = []
    for name in DOCKERFILES:
        image = manifest["images"][name]
        repository = f"{registry}/{name}"
        require(image["ref"] == f"{repository}@{image['digest']}", f"wrong repository for {name}")
        require(checked_index(image["ref"], image["children"]) == image["digest"], f"candidate changed: {name}")
        ref = f"{repository}:sha-{revision}"
        current = registry_raw(ref, optional=True)
        if current is None:
            pending.append((ref, image))
        else:
            require(sha256(current) == image["digest"], f"refusing to overwrite existing tag {ref}")

    for ref, image in pending:
        run("docker", "buildx", "imagetools", "create", "--tag", ref, image["ref"])
        require(sha256(registry_raw(ref)) == image["digest"], f"promoted digest changed: {ref}")

    if update_main:
        for name in DOCKERFILES:
            image = manifest["images"][name]
            ref = f"{registry}/{name}:main"
            run("docker", "buildx", "imagetools", "create", "--tag", ref, image["ref"])
            require(sha256(registry_raw(ref)) == image["digest"], f"main tag changed: {name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    native = commands.add_parser("build")
    native.add_argument("arch", choices=ARCHES)
    native.add_argument("directory", type=Path)
    for name in ("publish", "promote"):
        command = commands.add_parser(name)
        command.add_argument("directory", type=Path)
        command.add_argument("version")
        command.add_argument("registry")
    main_images = commands.add_parser("promote-main")
    main_images.add_argument("directory", type=Path)
    main_images.add_argument("revision")
    main_images.add_argument("registry")
    main_images.add_argument("--update-main", action="store_true")
    args = parser.parse_args()
    try:
        if args.command == "build":
            build(args.arch, args.directory.resolve())
        elif args.command == "promote-main":
            require(re.fullmatch(r"ghcr\.io/[a-z0-9_.-]+/[a-z0-9_.-]+", args.registry), "invalid GHCR repository")
            promote_main(args.directory.resolve(), args.revision, args.registry, update_main=args.update_main)
        else:
            if args.command == "publish" and args.version == "main":
                valid_version = True
            else:
                valid_version = re.fullmatch(
                    r"v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)", args.version,
                )
            require(valid_version, "invalid release version")
            require(re.fullmatch(r"ghcr\.io/[a-z0-9_.-]+/[a-z0-9_.-]+", args.registry), "invalid GHCR repository")
            action = publish if args.command == "publish" else promote
            action(args.directory.resolve(), args.version, args.registry)
    except (ValueError, RuntimeError, OSError, subprocess.CalledProcessError) as exc:
        parser.exit(1, f"release: {exc}\n")


if __name__ == "__main__":
    main()
