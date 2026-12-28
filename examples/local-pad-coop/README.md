# Local gamepad co-op

Open this project in MIR and play with two gamepads. Player 1 (green) uses
slot 0 and player 2 (amber) uses slot 1. Move with the left stick or D-pad,
jump with the south button and dash with the west button or right shoulder.

The 45-tick recording in `replay.json` starts with both players grounded.
At tick 16 both players dash in opposite directions and only player 1 jumps.
The second pad disconnects at tick 25, reconnects at tick 41 and resumes
movement at tick 42. The recording is also used by the `input_frames`
integration test to check replay and checkpoint restoration.

```sh
cargo test --locked -p mir-engine --test input_frames local_pad_coop
```
