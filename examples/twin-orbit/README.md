# Twin Orbit

A local co-op arena for one or two pilots. Protect the white relay through four
waves. Each pink shard takes three pulses. A pip at the top takes the color of
the pilot who landed the last hit, or turns pink if the shard got through.
Intercept six of eight to win. The third breach ends the run.

| Pilot | Move | Aim | Fire |
| --- | --- | --- | --- |
| Cyan | WASD or arrows | Mouse | Left button or Space |
| Cyan on pad 1 | Left stick | Right stick | South button or right trigger |
| Amber on pad 2 | Left stick | Right stick | South button or right trigger |

Press fire to start. Hold to repeat every ten ticks. Release and press again
after the result to retry. The small diamond in front of a ship shows its aim.
An active right stick takes priority over the mouse. Release the right stick
while holding the trigger to keep that heading.

Connect both pads at rest for co-op. Amber joins when slot 1 is connected.
The keyboard and mouse always fly Cyan, including when slot 0 disconnects.
A single pad occupies slot 0 on a fresh start. The arena is framed for a
landscape window of at least 4:3.

## Run and verify

The Rust script needs the `wasm32-unknown-unknown` target at build time.
From the core workspace with `mir` and the I4 player on the path, run

```sh
mir run examples/twin-orbit
mir replay examples/twin-orbit examples/twin-orbit/replay.json
```

The v2 trace covers 186 ticks. Cyan sights the first pair with a pointer
sampled at 1920 × 1080. Amber uses the second pad throughout. Both pilots
then use independent sticks. Slot 0 drops out during a keyboard maneuver,
leaving Amber in slot 1. The trace ends with four kills and twelve pulses
per pilot, zero breaches and `result = 1`. A loss writes `result = -1`.

The scene uses only untextured sprites. `scripts/orbit.rs` handles both pilots,
the two active shards, the pulse traces and the score. The two pilots can
concentrate on a single shard. A hit resolves immediately, in pilot order,
so two simultaneous pulses cannot count a shard twice.
