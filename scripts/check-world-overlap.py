"""Reference calculation for the two-region contract, independent of the runtime."""
import json
from pathlib import Path
import sys


def check(data):
    regions, entities = data["regions"], data["entities"]
    if data["version"] != 1 or set(entities) != {"guard-01"} or set(regions) != {"harbour", "forest"}:
        raise ValueError("expected version 1 and one persistent guard")
    guard = entities["guard-01"]
    if guard != {"source": "authored", "lifetime": "persistent", "features": ["physics"]}:
        raise ValueError("unexpected source, lifetime or guard feature")
    if [row["tick"] for row in data["ticks"]] != [9, 10, 11]:
        raise ValueError("missing or reordered transition samples")
    if regions["harbour"]["features"] or regions["forest"]["features"] != ["bloom"]:
        raise ValueError("bloom must be exclusive to the forest")
    features = set()
    for name, region in regions.items():
        if (region["refs"] != ["guard-01"] or region["size"] != [100, 50]
                or region["origin"] != ([0, 0] if name == "harbour" else [100, 0])):
            raise ValueError(f"{name}: unexpected bounds or guard reference")
        features.update(region["features"])
        for key in region["refs"]:
            features.update(entities[key]["features"])
    peak_entities = peak_regions = 0
    for tick in data["ticks"]:
        for field in ("visible", "physics", "remote", "resident"):
            if len(tick[field]) != len(set(tick[field])):
                raise ValueError(f"tick {tick['tick']}: duplicate {field} region")
        resident = set(tick["resident"])
        physics, remote, visible = map(set, (tick["physics"], tick["remote"], tick["visible"]))
        active = physics | remote
        if physics & remote or not (active | visible) <= resident:
            raise ValueError(f"tick {tick['tick']}: missing resident region")
        # Check the scenario independently of the claimed owner and local position.
        frame = tick["tick"]
        expected_visible = set(regions) if frame == 10 else {"harbour"}
        expected_remote = {"forest"} if frame == 9 else set()
        if (visible != expected_visible or physics != expected_visible
                or remote != expected_remote or resident != expected_visible | expected_remote):
            raise ValueError(f"tick {frame}: unexpected visibility, execution or residency")
        boundary, y = regions["forest"]["origin"]
        if (regions["harbour"]["origin"][0] + regions["harbour"]["size"][0] != boundary
                or tick["world"] != [boundary - (frame - 9), y + 25]
                or tick["owner"] != ("forest" if frame == 9 else "harbour")):
            raise ValueError(f"tick {frame}: guard must move from the shared edge into the harbour")
        ids = {key for name in resident for key in regions[name]["refs"]}
        owners = {}
        for name, region in regions.items():
            local = [a - b for a, b in zip(tick["world"], region["origin"], strict=True)]
            if all(0 <= x < n for x, n in zip(local, region["size"], strict=True)):
                owners[name] = local
        if owners != {tick["owner"]: tick["local"]} or tick["owner"] not in active:
            raise ValueError(f"tick {tick['tick']}: unexpected ownership {owners}")
        if ids != {"guard-01"} or "guard-01" not in regions[tick["owner"]]["refs"]:
            raise ValueError(f"tick {tick['tick']}: guard missing")
        peak_entities = max(peak_entities, len(ids))
        peak_regions = max(peak_regions, len(resident))
    result = dict(features=sorted(features), peak_entities=peak_entities, peak_regions=peak_regions)
    if result != data["expected"]:
        raise ValueError(f"expected {data['expected']}, got {result}")
    return result


if __name__ == "__main__":
    path = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parents[1] / "docs/world-overlap.json"
    print(json.dumps(check(json.loads(path.read_text(encoding="utf-8"))), sort_keys=True))
