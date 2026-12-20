# Legacy layout identity fixtures

The 0.8.3 `target/debug/mir` executable present before issue #23 work produced
`game.json` and replayed its layout variants on 2026-12-20. Its executable SHA-256
was `dcc8dc0be175dd64e9466ef82b305aa0180ea31e7e19a2fd21ac2678904fd883`.
The precise source revision of that pre-existing binary is unavailable. The
fixture's source uses fixed UUIDs and a positions-only scene graph, a two-node
logic graph (wait four ticks, then write Counter=7), and grid spacing 2.
There are no scripts, textures or native entities.

The `state_3` and `state_12` strings in `expected.json` are the actual outputs of
`mir replay <package> replay.json --ticks 3` and `--ticks 12`.
The variants are independent edits to the same document. The content and input
hashes are calculated independently from the frozen JSON using the pre-change
compiler's serialization formula. The game ID uses the same compact
serialization with schema_version=1. This fixture deliberately contains no
entities or prefabs that require additional legacy layout conversions.

The version-2 replay checkpoint envelope was constructed from the recorded state
at tick 3 and its frozen game ID; the version-6 named progress slot is a
synthetic, frozen example of the pre-change schema with its graph completed
and saved Counter=7. Neither checkpoint envelope was exported by the old
player binary. The tests verify their compatibility in the current readers.
They do not alone establish migration safety for user files or OS slot paths.

Keep these expectations when adding a new identity mode. The old mode and
prior game packages must continue to behave as recorded. New identity fixtures
should be separate.
