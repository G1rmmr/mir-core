# WGSL hot reload

Build the native development player and pass a game package plus a shader
workspace directory.

```sh
cargo build --locked -p mir-player --features shader-hot-reload
target/debug/mir-player game.json --watch-wgsl .local/game-shaders
```

The player creates missing WGSL files from the package and game renderer. It
preserves existing files. `material-…`, `material-v2-…` and `post-…` files
identify inline programs by their original source. Shared materials using the
same program update together. Build the game again and reopen the development
player after adding or changing authored programs in the project itself.

`water.wgsl` supplies functions shared by the sprite, custom material, light,
water capture and HUD pipelines. `scanlines.wgsl` supplies scanlines, grain and
the Metal HUD depth reset. `fullscreen.wgsl` is shared by post-processing,
reflection downsampling and camera composition. `filters.wgsl` supplies the
built-in post effects and camera image effects.

Save a file to try a change. After two matching reads, the development player
reports compilation and either applies the entire stable batch before the next
draw or reports the rejected file and diagnostic. Source errors carry
file-relative line and column when Naga provides a span. GPU layout errors can
identify an incompatible binding or pipeline without a source span. The last
valid image pipelines remain active after invalid, missing or unreadable files.
A missing or unreadable file blocks the entire stable batch, including other
valid changes, until it is readable again. Restoring the exact last accepted
sources clears the rejected state without rebuilding the pipelines.
Saving the original source restores its packaged behavior.

Shader replacement is a development operation. Compilation runs during the
frame boundary. The feature is optional and exported executables reject
`--watch-wgsl`. The watcher does not edit game packages or simulation state.
