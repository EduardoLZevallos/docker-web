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
    def test_compose_bundle_from_source_removes_builds_and_preserves_runtime_boundaries(self):
        # GIVEN a release pinned to one index per image
        images = {name: f"ghcr.io/example/docker-web/{name}@sha256:{'a' * 64}" for name in release.DOCKERFILES}
        with tempfile.TemporaryDirectory() as temp:
            dest = Path(temp)

            # WHEN the production source Compose is rendered and resolved from the new bundle
            release.compose_bundle(dest, images)
            result = subprocess.check_output([
                "docker", "compose", "-f", str(dest / "compose.yaml"), "config", "--format", "json",
            ], env={"PATH": os.environ["PATH"], "HOME": temp})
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
            self.assertEqual(Path(config["configs"]["docker-web-config"]["file"]), dest / release.CONFIG_PATH)
            self.assertTrue((dest / release.CONFIG_PATH).is_file())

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
        # GIVEN a release with one unused tag and one existing, different tag
        registry = "ghcr.io/example/docker-web"
        image = b"verified candidate index"
        digest = release.sha256(image)
        images = {name: {"ref": f"{registry}/{name}@{digest}", "digest": digest, "children": {}}
                  for name in release.DOCKERFILES}
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            (directory / "release").mkdir()
            release.json_file(directory / "release/release-manifest.json", {
                "version": "v1.2.3", "source": "commit", "images": images,
            })
            with (
                patch.object(release, "source_sha", return_value="commit"),
                patch.object(release, "checked_index", return_value=digest),
                patch.object(release, "registry_raw", side_effect=[None, b"different index"]),
                patch.object(release, "run") as registry_write,
            ):
                # WHEN attempting promotion, THEN fail before touching any version tags
                with self.assertRaisesRegex(ValueError, "refusing to overwrite"):
                    release.promote(directory, "v1.2.3", registry)
                registry_write.assert_not_called()
