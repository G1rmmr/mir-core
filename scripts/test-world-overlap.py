"""Contract regressions. Each repository runs only its local checker."""
from copy import deepcopy
import hashlib
import json
from pathlib import Path
import runpy
import unittest

SCRIPT = Path(__file__).resolve()
INPUT = (SCRIPT.parents[1] / "docs/world-overlap.json").read_text(encoding="utf-8")
CHECK = runpy.run_path(str(SCRIPT.with_name("check-world-overlap.py")))["check"]


class WorldOverlap(unittest.TestCase):
    def test_reference(self):
        self.assertEqual(hashlib.sha256(INPUT.encode()).hexdigest(),
                         "50d89b10ddb506f8748200e546be30d76546d778a7f2013832d5a5850c32aac3")
        self.assertEqual(CHECK(json.loads(INPUT)),
                         {"features": ["bloom", "physics"], "peak_entities": 1, "peak_regions": 2})

    def test_order_independent_region_sets(self):
        data = json.loads(INPUT)
        data["ticks"][1]["resident"].reverse()
        self.assertEqual(CHECK(data), data["expected"])

    def test_reject_invalid_transition(self):
        original = json.loads(INPUT)
        for path, value in (
            (("ticks", 0, "owner"), "harbour"),
            (("ticks", 0, "local"), [100, 25]),
            (("ticks", 0, "remote"), []),
            (("ticks", 0, "physics"), ["harbour", "forest"]),
            (("ticks", 1, "visible"), ["harbour"]),
            (("ticks", 1, "resident"), ["harbour"]),
            (("ticks", 1, "resident"), ["harbour", "forest", "forest"]),
            (("ticks", 2, "resident"), ["harbour", "forest"]),
            (("regions", "forest", "refs"), []),
            (("regions", "harbour", "refs"), ["guard-01", "guard-01"]),
            (("regions", "forest", "origin"), [99, 0]),
            (("entities", "guard-01", "source"), "spawn"),
            (("entities", "guard-01", "lifetime"), "region"),
            (("expected", "peak_entities"), 2),
            (("expected", "features"), ["physics"]),
        ):
            with self.subTest(path=path, value=value):
                data = deepcopy(original)
                node = data
                for key in path[:-1]:
                    node = node[key]
                node[path[-1]] = value
                with self.assertRaises(ValueError):
                    CHECK(data)

    def test_cannot_drop_feature_by_changing_expectation(self):
        data = json.loads(INPUT)
        data["regions"]["forest"]["features"] = []
        data["expected"]["features"] = ["physics"]
        with self.assertRaises(ValueError):
            CHECK(data)


if __name__ == "__main__":
    unittest.main()
