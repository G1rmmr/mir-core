#!/usr/bin/env python3
"""Exercise the runtime boundary checker against disposable Cargo workspaces."""
import importlib.util
import pathlib
import subprocess
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location(
    "runtime_boundary", pathlib.Path(__file__).with_name("check-runtime-boundary.py")
)
boundary = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(boundary)


class RuntimeBoundaryTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="mir-boundary-")
        self.addCleanup(self.directory.cleanup)
        self.root = pathlib.Path(self.directory.name)
        (self.root / "Cargo.toml").write_text(
            '[workspace]\nresolver = "3"\nmembers = ["crates/*"]\n',
            encoding="utf-8",
        )

    def package(self, name, manifest=""):
        path = self.root / "crates" / name
        (path / "src").mkdir(parents=True)
        (path / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2024"\n' + manifest,
            encoding="utf-8",
        )
        (path / "src" / "lib.rs").write_text("", encoding="utf-8")
        return path

    def lock(self):
        subprocess.run(
            ["cargo", "generate-lockfile", "--offline"],
            cwd=self.root, check=True, capture_output=True, text=True,
        )

    def check(self, root="mir-engine", target=boundary.NATIVE[1], flags=()):
        return boundary.check(self.root, [(root, target, flags)], offline=True)

    def test_allowed_tooling_and_development_dependencies(self):
        self.package("mir-editor-core")
        self.package("mir-project", '\n[dependencies]\nmir-editor-core = { path = "../mir-editor-core" }\n')
        self.package("mir-cli", '\n[dependencies]\nmir-project = { path = "../mir-project" }\n')
        self.package("winit")
        self.package(
            "mir-engine",
            '\n[dependencies]\nwinit = { path = "../winit" }\n'
            '\n[dev-dependencies]\nmir-cli = { path = "../mir-cli" }\n',
        )
        self.lock()
        self.assertEqual(self.check(), [])

    def test_direct_forbidden_dependency(self):
        self.package("mir-compiler")
        self.package("mir-engine", '\n[dependencies]\nmir-compiler = { path = "../mir-compiler" }\n')
        self.lock()
        result = self.check()
        self.assertEqual(len(result), 1)
        self.assertRegex(result[0], r"mir-engine.*target=x86_64-unknown-linux-gnu.*features=default.*mir-engine.* --normal--> .*mir-compiler")

    def test_transitive_build_dependency_and_renamed_package(self):
        self.package("gpui")
        helper = self.package("helper", '\n[build-dependencies]\ninnocent = { package = "gpui", path = "../gpui" }\n')
        (helper / "build.rs").write_text("fn main() {}\n", encoding="utf-8")
        self.package("mir-engine", '\n[dependencies]\nhelper = { path = "../helper" }\n')
        self.lock()
        result = self.check()
        self.assertEqual(len(result), 1)
        self.assertRegex(result[0], r"mir-engine.* --normal--> .*helper.* --build--> .*gpui")

    def test_optional_features_are_resolved_per_root(self):
        self.package("mir-editor-core")
        self.package(
            "helper",
            '\n[features]\nauthoring = ["dep:mir-editor-core"]\n'
            '\n[dependencies]\nmir-editor-core = { path = "../mir-editor-core", optional = true }\n',
        )
        # Tooling enables the helper feature, but isolated runtime selection must
        # not inherit that feature from workspace-wide metadata.
        self.package("mir-cli", '\n[dependencies]\nhelper = { path = "../helper", features = ["authoring"] }\n')
        self.package(
            "mir-engine",
            '\n[features]\nleak = ["helper/authoring"]\n'
            '\n[dependencies]\nhelper = { path = "../helper" }\n',
        )
        self.lock()
        self.assertEqual(self.check(), [])
        for flags in [("--features", "leak"), ("--all-features",)]:
            result = self.check(flags=flags)
            self.assertEqual(len(result), 1)
            self.assertIn("mir-editor-core", result[0])

    def test_target_specific_dependency(self):
        self.package("gpui-component")
        self.package(
            "mir-engine",
            '\n[target.\'cfg(windows)\'.dependencies]\ngpui-component = { path = "../gpui-component" }\n',
        )
        self.lock()
        self.assertEqual(self.check(target=boundary.NATIVE[1]), [])
        for target in [boundary.NATIVE[0], "all"]:
            errors = self.check(target=target)
            self.assertEqual(len(errors), 1)
            self.assertIn(f"target={target}", errors[0])
            self.assertIn("gpui-component", errors[0])

    def test_missing_root_is_rejected(self):
        self.package("mir-engine")
        self.lock()
        errors = self.check(root="mir-player")
        self.assertEqual(len(errors), 1)
        self.assertIn("Expected one workspace root mir-player", errors[0])

    def test_resolution_failure_is_not_a_pass(self):
        self.package("mir-engine")
        self.lock()
        result = self.check(flags=("--features", "does-not-exist"))
        self.assertEqual(len(result), 1)
        self.assertIn("Cargo resolution failed", result[0])
        manifest = self.root / "crates" / "mir-engine" / "Cargo.toml"
        with manifest.open("a", encoding="utf-8") as stream:
            stream.write('\n[dependencies]\nmissing = { path = "../missing" }\n')
        with self.assertRaisesRegex(boundary.BoundaryError, "Cargo resolution failed"):
            self.check()

    def test_unrecognized_tree_or_identity_is_not_a_pass(self):
        self.package("mir-engine")
        self.lock()
        import json
        identities = boundary.Identities(json.loads(boundary.cargo(
            self.root, ["metadata", "--format-version", "1", "--all-features"], True,
        )))
        for tree in (
            "", "unknown v0.1.0", "mir-engine v0.1.0\n|-- unknown v0.1.0",
            "mir-engine v0.1.0\n|   `-- mir-engine v0.1.0",
        ):
            with self.assertRaises(boundary.BoundaryError):
                boundary.inspect_tree(tree, identities, "mir-engine")


if __name__ == "__main__":
    unittest.main()
