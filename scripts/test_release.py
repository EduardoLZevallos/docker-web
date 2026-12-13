import io
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest
from unittest.mock import patch

import release


class ReleaseTest(unittest.TestCase):
    def make_release_images(self, registry, *, invalid_first_platform=False):
        images = {}
        source_indexes = {}
        for image_number, name in enumerate(release.DOCKERFILES):
            children = {}
            manifests = []
            for arch_number, arch in enumerate(release.ARCHES):
                child_digest = release.sha256(f"child-{image_number}-{arch_number}".encode())
                children[arch] = {"manifest": child_digest}
                platform_arch = arch
                if invalid_first_platform and image_number == 0 and arch_number == 1:
                    platform_arch = "386"
                manifests.append({
                    "mediaType": release.OCI_MANIFEST,
                    "digest": child_digest,
                    "platform": {"os": "linux", "architecture": platform_arch},
                })
            raw = json.dumps({
                "schemaVersion": 2,
                "mediaType": release.OCI_INDEX,
                "manifests": manifests,
            }, separators=(",", ":")).encode()
            digest = release.sha256(raw)
            images[name] = {
                "ref": f"{registry}/{name}@{digest}",
                "digest": digest,
                "children": children,
            }
            source_indexes[images[name]["ref"]] = raw
        return images, source_indexes

    def write_release_manifest(self, directory, images):
        (directory / "release").mkdir()
        release.json_file(directory / "release/release-manifest.json", {
            "version": "v1.2.3", "source": release.source_sha(), "images": images,
        })

    def fake_subprocess(self, responses):
        reads = []
        writes = []
        real_run = subprocess.run

        def run(command, *args, **kwargs):
            command = list(command)
            if command[:3] == ["git", "rev-parse", "HEAD"]:
                return real_run(command, *args, **kwargs)
            if command[:3] == ["skopeo", "inspect", "--raw"]:
                ref = command[3].removeprefix("docker://")
                if ref not in responses:
                    raise AssertionError(f"unexpected registry lookup: {ref}")
                reads.append(ref)
                return responses[ref]
            raise AssertionError(f"unexpected external command: {command}")

        return run, reads, writes

    def test_compose_bundle_from_source_removes_builds_and_preserves_runtime_boundaries(self):
        # GIVEN a release pinned to one index per image
        images = {name: f"ghcr.io/example/docker-web/{name}@sha256:{'a' * 64}" for name in release.DOCKERFILES}
        with tempfile.TemporaryDirectory() as temp:
            dest = Path(temp)

            # WHEN the production source Compose is rendered and resolved from the new bundle
            release.compose_bundle(dest, images)
            result = subprocess.check_output([
                "docker", "compose", "-f", str(dest / "compose.yaml"), "config", "--format", "json",
            ], env={"PATH": os.environ["PATH"], "HOME": temp, "DOCKER_WEB_FRAME_ANCESTORS": ""})
            config = json.loads(result)

            # THEN no deployment rebuilds source or opens an additional port or socket mount
            self.assertEqual(config["services"].keys(), images.keys())
            for name, settings in config["services"].items():
                self.assertEqual(settings["image"], images[name])
                self.assertNotIn("build", settings)
                self.assertEqual(settings.get("ports", []), [] if name != "web" else [{
                    "host_ip": "127.0.0.1", "mode": "ingress", "protocol": "tcp", "published": "8080", "target": 8080,
                }])
            self.assertEqual(config["services"]["docker-socket-proxy"]["network_mode"], "none")
            self.assertEqual(config["services"]["web"]["environment"]["DOCKER_WEB_FRAME_ANCESTORS"], "")
            self.assertEqual(Path(config["configs"]["docker-web-config"]["file"]), dest / release.CONFIG_PATH)
            self.assertTrue((dest / release.CONFIG_PATH).is_file())

            # GIVEN a release Compose bundle with an explicitly configured exact origin
            # WHEN Compose resolves its runtime environment
            configured = subprocess.check_output([
                "docker", "compose", "-f", str(dest / "compose.yaml"), "config", "--format", "json",
            ], env={"PATH": os.environ["PATH"], "HOME": temp,
                   "DOCKER_WEB_FRAME_ANCESTORS": "https://homepage.example:8443"})

            # THEN the runtime policy value survives release generation unchanged
            configured_web = json.loads(configured)["services"]["web"]["environment"]
            self.assertEqual(configured_web["DOCKER_WEB_FRAME_ANCESTORS"], "https://homepage.example:8443")

    def test_candidate_with_wrong_platform_is_rejected(self):
        # GIVEN a genuine OCI archive shape for an arm64 candidate at the selected commit
        revision = "a" * 40
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "candidate.oci.tar"
            with tarfile.open(path, "w") as tar:
                def add(name, data):
                    item = tarfile.TarInfo(name)
                    item.size = len(data)
                    tar.addfile(item, io.BytesIO(data))

                def blob(data):
                    raw = json.dumps(data).encode()
                    digest = release.sha256(raw)
                    add(f"blobs/sha256/{digest[7:]}", raw)
                    return {"digest": digest, "size": len(raw)}

                config = blob({"os": "linux", "architecture": "arm64", "config": {
                    "Labels": {release.REVISION_LABEL: revision},
                }})
                manifest = blob({"config": config, "layers": []})
                add("index.json", json.dumps({"manifests": [manifest | {"mediaType": release.OCI_MANIFEST}]}).encode())

            # WHEN checking that artifact for publication
            self.assertEqual(release.candidate(path, "arm64", revision)["config"], config["digest"])

            # THEN it cannot be swapped in for the amd64 candidate
            with self.assertRaisesRegex(ValueError, "wrong platform"):
                release.candidate(path, "amd64", revision)

    def test_promote_with_conflicting_version_tag_does_not_write_any_tags(self):
        # GIVEN independently constructed valid staged OCI indexes, with the second version tag conflicting
        registry = "ghcr.io/example/docker-web"
        images, source_indexes = self.make_release_images(registry)
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            self.write_release_manifest(directory, images)
            names = list(release.DOCKERFILES)
            first_tag = f"{registry}/{names[0]}:v1.2.3"
            second_tag = f"{registry}/{names[1]}:v1.2.3"
            different_index = json.dumps({
                "schemaVersion": 2,
                "mediaType": release.OCI_INDEX,
                "manifests": [],
            }, separators=(",", ":")).encode()
            responses = {
                **{
                    ref: subprocess.CompletedProcess([], 0, raw, b"")
                    for ref, raw in source_indexes.items()
                },
                first_tag: subprocess.CompletedProcess([], 1, b"", b"manifest unknown"),
                second_tag: subprocess.CompletedProcess([], 0, different_index, b""),
            }
            fake_external, registry_reads, writes = self.fake_subprocess(responses)

            # WHEN promotion validates staged indexes and inspects version tags
            with patch("release.subprocess.run", side_effect=fake_external):
                with self.assertRaisesRegex(ValueError, "refusing to overwrite"):
                    release.promote(directory, "v1.2.3", registry)

            # THEN both indexes were fetched and checked; the first tag was pending, the second conflict stopped all writes
            expected_reads = []
            for name in names[:2]:
                expected_reads.extend([images[name]["ref"], f"{registry}/{name}:v1.2.3"])
            self.assertEqual(registry_reads, expected_reads)
            self.assertEqual(writes, [])

    def test_promote_with_invalid_staged_index_rejects_before_tag_lookup(self):
        # GIVEN a staged index whose second manifest has the wrong platform
        registry = "ghcr.io/example/docker-web"
        images, source_indexes = self.make_release_images(registry, invalid_first_platform=True)
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            self.write_release_manifest(directory, images)
            invalid_ref = images[list(release.DOCKERFILES)[0]]["ref"]
            responses = {
                invalid_ref: subprocess.CompletedProcess([], 0, source_indexes[invalid_ref], b""),
            }
            fake_external, registry_reads, writes = self.fake_subprocess(responses)

            # WHEN promotion checks the invalid staged index
            with patch("release.subprocess.run", side_effect=fake_external):
                with self.assertRaisesRegex(ValueError, "unexpected image manifest"):
                    release.promote(directory, "v1.2.3", registry)

            # THEN it rejects the staged index before looking up any version tag or writing
            self.assertEqual(registry_reads, [invalid_ref])
            self.assertEqual(writes, [])
