"""Offline release tests using disposable inputs, no tag or GitHub credentials."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest.mock import patch

sys.dont_write_bytecode = True
import release_manifest as release


ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
BASH = "C:/Program Files/Git/bin/bash.exe" if os.name == "nt" else "bash"


class ManifestTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.dist = self.root / "dist"
        self.env = {
            "TAG": "v1.2.3", "TAG_OBJECT": "a" * 40, "RELEASE_COMMIT": "b" * 40,
            "GITHUB_SHA": "b" * 40, "GITHUB_EVENT_NAME": "push",
            "GITHUB_REF": "refs/tags/v1.2.3", "GITHUB_REPOSITORY": "G1rmmr/mir-core",
        }
        for target, names in release.BUILD.items():
            folder = self.root / "incoming" / ("mir-" + target)
            folder.mkdir(parents=True)
            for name in names:
                (folder / name).write_bytes(name.encode() + b"\0")
        for source in release.SOURCE:
            path = self.root / source
            path.parent.mkdir(exist_ok=True, parents=True)
            path.write_bytes(source.encode())

    def stage(self):
        self.env["ATTESTED_SUMS"] = release.prepare(self.root, self.env)
        release.verify(self.root, self.env)
        return json.loads((self.dist / release.MANIFEST).read_bytes())

    def test_tag_contents(self):
        record = self.stage()
        self.assertEqual(record["workflow_sha"], record["build_commit"])
        self.assertEqual(record["tag_object"], self.env["TAG_OBJECT"])
        self.assertEqual(len(record["files"]), 13)
        names = {f["name"] for f in record["files"]}
        self.assertTrue({"install.ps1", "install.sh", "mir_web_runtime.js",
                         "mir_web_runtime_bg.wasm", "mir-player-windows-x64.exe",
                         "mir-linux-x64", "mir-macos-arm64"} <= names)
        self.assertNotIn(str(self.root), json.dumps(record))

    def test_recovery_keeps_both_commits_and_rejects_gate_changes(self):
        self.env.update(RECOVER="true", GITHUB_EVENT_NAME="workflow_dispatch",
                        GITHUB_REF="refs/heads/main", GITHUB_SHA="c" * 40)
        record = self.stage()
        self.assertEqual(record["build_commit"], "b" * 40)
        self.assertEqual(record["workflow_sha"], "c" * 40)
        for key in ("TAG_OBJECT", "RELEASE_COMMIT", "GITHUB_SHA"):
            with self.subTest(key=key), self.assertRaises(ValueError):
                release.verify(self.root, self.env | {key: "d" * 40})
        with self.assertRaises(ValueError):
            release.verify(self.root, self.env | {"RECOVER": "false"})

    def test_wrong_push_commit(self):
        self.env["GITHUB_SHA"] = "d" * 40
        with self.assertRaises(ValueError):
            release.prepare(self.root, self.env)

    def test_incomplete_or_ambiguous_inputs(self):
        linux = self.root / "incoming/mir-linux/mir-linux-x64"
        duplicate = self.root / "incoming/mir-web/mir-linux-x64"
        duplicate.write_bytes(linux.read_bytes())
        with self.assertRaises(ValueError):
            release.prepare(self.root, self.env)
        shutil.rmtree(self.dist)
        duplicate.unlink()
        with patch.object(release, "SOURCE", release.SOURCE + ("scripts/mir-linux-x64",)):
            with self.assertRaisesRegex(ValueError, "duplicate"):
                release.prepare(self.root, self.env)
        linux.unlink()
        with self.assertRaises(ValueError):
            release.prepare(self.root, self.env)
        shutil.rmtree(self.dist)
        linux.touch()
        with self.assertRaises(ValueError):
            release.prepare(self.root, self.env)

    def test_modified_asset_even_with_regenerated_checksums(self):
        self.stage()
        installer = self.dist / "install.sh"
        installer.write_bytes(b"replaced")
        with self.assertRaises(ValueError):
            release.verify(self.root, self.env)
        manifest, sums = release.metadata(self.dist, self.env)
        (self.dist / release.MANIFEST).write_bytes(manifest)
        (self.dist / release.SUMS).write_bytes(sums)
        with self.assertRaises(ValueError):
            release.verify(self.root, self.env)

    def test_missing_and_extra_files(self):
        self.stage()
        extra = self.dist / "other"
        extra.touch()
        with self.assertRaises(ValueError):
            release.verify(self.root, self.env)
        extra.unlink()
        (self.dist / "install.ps1").unlink()
        with self.assertRaises(ValueError):
            release.verify(self.root, self.env)

    def test_privilege_and_dependency_boundaries(self):
        before, rest = WORKFLOW.split("\n  attest:\n")
        attest, publish = rest.split("\n  release:\n")
        for grant in ("id-token: write", "attestations: write"):
            self.assertIn(grant, attest)
            self.assertNotIn(grant, before + publish)
        self.assertIn("contents: write", publish)
        self.assertNotIn("contents: write", before + attest)
        self.assertIn("needs: [gate, attest]", publish)
        self.assertIn("needs.attest.result == 'success' && !inputs.verify_attestation", publish)
        self.assertNotIn("continue-on-error", attest + publish)
        self.assertRegex(attest, r"actions/attest@[a-f0-9]{40} ")
        self.assertIn("subject-path: dist/*", attest)
        self.assertIn("merge-multiple: false", attest)
        self.assertIn("artifact-ids: ${{ needs.attest.outputs.artifact }}", publish)

    def run_bash(self, script, **changes):
        env = dict(PATH=os.environ["PATH"], PYTHON=Path(sys.executable).as_posix(),
                   RUNNER_TEMP=self.root.as_posix(),
                   REMOTE_OBJECT=self.env["TAG_OBJECT"], TMPDIR=self.root.as_posix(), **self.env)
        if os.name == "nt":
            env["SystemRoot"] = os.environ["SystemRoot"]
        return subprocess.run([BASH, "-c", script], cwd=self.root, env=env | changes,
                              capture_output=True, text=True)

    def test_non_publishing_bundle_probe(self):
        # Exercise both negative controls in the dispatch path without OIDC.
        section = WORKFLOW.split("      - name: Verify the bundle", 1)[1]
        script = textwrap.dedent(section.split("        run: |\n", 1)[1].split("\n      - uses:", 1)[0])
        mock = r"""
gh() {
    [[ "$1 $2" == 'attestation verify' && "$4" == --bundle && "$5" == bundle ]] || exit 2
    [[ "$6 $7" == "--repo $GITHUB_REPOSITORY" && "$8" == --signer-workflow ]] || exit 2
    [[ "${10} ${11} ${12} ${13} ${14}" == "--source-digest $GITHUB_SHA --source-ref $GITHUB_REF --deny-self-hosted-runners" ]] || exit 2
    if [[ "$9" != "$GITHUB_REPOSITORY/.github/workflows/release.yml" ]]; then
        echo workflow >> rejected
        return 1
    fi
    if ! cmp -s "$3" bundle; then echo contents >> rejected; return 1; fi
}
"""
        self.dist.mkdir()
        (self.root / "bundle").write_bytes(b"fixture\n")
        (self.dist / "mir-linux-x64").write_bytes(b"fixture\n")
        probe = self.run_bash(mock + script, VERIFY_ONLY="true", BUNDLE="bundle",
                              GITHUB_REF="refs/heads/main")
        self.assertEqual(probe.returncode, 0, probe.stderr)
        self.assertEqual((self.root / "rejected").read_text().splitlines(), ["workflow", "contents"])

    def test_recovery_assembles_old_tag_with_workflow_helper(self):
        self.env.update(RECOVER="true", GITHUB_EVENT_NAME="workflow_dispatch",
                        GITHUB_REF="refs/heads/main", GITHUB_SHA="c" * 40,
                        GITHUB_OUTPUT="output")
        section = WORKFLOW.split("      - name: Assemble final bytes", 1)[1]
        stage = textwrap.dedent(section.split("        run: |\n", 1)[1].split("\n      - name:", 1)[0])
        mocks = r"""
python3() { "$PYTHON" "$@"; }
git() {
    case "$1" in
        show) [[ "$2" == "$GITHUB_SHA:scripts/release_manifest.py" ]] && cat workflow-helper.py ;;
        checkout) [[ "$2" == --detach && "$3" == "$RELEASE_COMMIT" ]] && echo "$RELEASE_COMMIT" > current ;;
        rev-parse) cat current ;;
        *) return 1 ;;
    esac
}
"""
        shutil.copyfile(release.__file__, self.root / "workflow-helper.py")
        self.assertFalse((self.root / "scripts/release_manifest.py").exists())
        result = self.run_bash(mocks + stage)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.env["ATTESTED_SUMS"] = (self.root / "output").read_text().strip().removeprefix("sums=")
        release.verify(self.root, self.env)

    def test_publish_step_fails_closed(self):
        # Execute the actual final Bash step against stub git/gh and a real
        # checksum tool. An absent attestation output must block publication
        # even if the job dependency were accidentally relaxed.
        self.env.update(RECOVER="true", GITHUB_EVENT_NAME="workflow_dispatch",
                        GITHUB_REF="refs/heads/main", GITHUB_SHA="c" * 40)
        self.stage()
        shutil.copyfile(release.__file__, self.root / "workflow-helper.py")
        script = textwrap.dedent(WORKFLOW.rsplit("        run: |\n", 1)[1])
        mocks = r"""
python3() { "$PYTHON" "$@"; }
git() {
    case "$1" in
        show) [[ "$2" == "$GITHUB_SHA:scripts/release_manifest.py" ]] && cat workflow-helper.py ;;
        rev-parse) if [[ "$2" == "refs/tags/$TAG" ]]; then echo "$TAG_OBJECT"; else echo "$RELEASE_COMMIT"; fi ;;
        cat-file) echo tag ;;
        for-each-ref) echo notes ;;
        *) return 1 ;;
    esac
}
gh() {
    case "$1" in
        api) echo "$REMOTE_OBJECT" ;;
        release) [[ "$2" == create ]] && echo create >> ../calls ;;
        *) return 1 ;;
    esac
}
"""
        def run(**changes):
            return self.run_bash(mocks + script, **changes)

        calls = self.root / "calls"
        self.assertNotEqual(run(ATTESTED_SUMS="").returncode, 0)
        self.assertNotEqual(run(REMOTE_OBJECT="d" * 40).returncode, 0)
        self.assertFalse(calls.exists())
        ok = run()
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertEqual(calls.read_text().splitlines(), ["create"])
        (self.dist / release.MANIFEST).write_bytes(b"{}")
        self.assertNotEqual(run().returncode, 0)
        self.assertEqual(calls.read_text().splitlines(), ["create"])


if __name__ == "__main__":
    unittest.main()
