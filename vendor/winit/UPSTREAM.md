# winit

MIR vendors [winit 0.30.13](https://crates.io/crates/winit/0.30.13) under Apache-2.0.
The release archive has SHA-256
`a6755fa58a9f8350bd1e472d4c3fcc25f824ec358933bba33306d0b63df5978d` and records
[upstream commit e9809ef](https://github.com/rust-windowing/winit/tree/e9809ef54b18499bb4f2cac945719ecc2a61061b).

In `src/platform_impl/macos/app_state.rs`, the AppKit event loop reuses two
redraw buffers. Each reserves space for one window during initialization.
The loop dispatches the current batch in its original order and callbacks
can enqueue the next batch while dispatch is in progress. The drained
buffer is reused on the next turn, avoiding a heap request on each redraw.

In the initial redraw test on Apple M4 with Metal, the player replayed 750 ticks across two
scenes with a persistent entity. The six scene transitions and all gameplay
through the final GPU fence issued zero Rust allocator requests. One
64-byte request remained during winit's event-loop shutdown. The player's
strict audit still reported Metal resource requests.

The macOS backend also creates the user event channel lazily on the first
`EventLoop::create_proxy` call. Event loops without a proxy do not need a
channel or sender disconnect lock at shutdown.

In `src/platform_impl/macos/event.rs`, short key text and decoded UTF-16
characters go directly into the event's inline `SmolStr`. Longer text can
still allocate. In `view.rs`, the IME retains and compares native input-source
identifiers while enabled. As before, an absent identifier compares equal
to an empty one.

In the Windows backend, disabling IME explicitly cancels the native
composition with `ImmNotifyIME(NI_COMPOSITIONSTR, CPS_CANCEL)` before
disassociating its context. The state is marked disabled before native calls
that may synchronously dispatch callbacks. A delayed `WM_IME_ENDCOMPOSITION`
cannot recover a result after IME is disabled; the Hangul result fallback is
retained only for an enabled composition. During preedit, dispatch a left
press to the application before changing mouse capture so a text-field hit
test can cancel the abandoned composition first.

Microsoft Korean IME can deliver `GCS_RESULTSTR` followed by a synchronous
`WM_IME_ENDCOMPOSITION` before the message pump retrieves a left press.
Both that result and the result recovered from a synchronous end are held
on the window until the press has been hit-tested, new input begins, or the
queue drains. Disabling IME drops the result even if the same click focuses
a new field. A continuing syllable flushes the previous result before its
preedit. Enter still commits once, before the next key is processed.

The same synchronous result and end can precede an Escape keydown. In that
window, leave the result pending through keyboard dispatch so the field can
cancel it by disabling IME. If the application keeps IME enabled, the normal
queue drain delivers the result. To check this on Windows with Microsoft
Korean IME, record a text field, confirm 한 and 글 separately with Enter,
then compose 다 and press Escape. The field must lose focus and the recording
must contain only 한글. Refocus and repeat cancellation by clicking outside
the field. Also check consecutive syllables without an intervening Enter.

The macOS backend also ports the narrowly scoped first-key Korean IME retry
from [winit#4744](https://github.com/rust-windowing/winit/pull/4744)
(kijoong-kim, revision `5c5c4db9`). When Apple Korean returns one matching raw
compatibility jamo during an eligible initial key, the retained event is
interpreted once more before ordinary keyboard dispatch. The policy rejects
changed focus/source, other callbacks, nested dispatch, repeats and shortcuts;
it does not synthesize text or rewrite committed content. Disabling IME also
discards the native marked text after disarming the client, preventing delayed
callbacks from reviving an abandoned field.

The release's standalone Cargo lockfile and Cargo VCS metadata are omitted.

Linux rejects missing XKB symbols and missing or empty XIM style arrays before reading them. Non-null XIM style allocations are released even on fallback.
