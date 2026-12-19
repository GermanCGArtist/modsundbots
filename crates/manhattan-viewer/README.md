# Manhattan viewer

Build the launcher and renderer together from the ModsUndBots workspace.

```sh
cargo build --locked --release -p mub-gui -p manhattan-viewer
```

Keep both executables in the same folder. Launch ModsUndBots, open Manhattan → Bots, start a bot and select **Show instance**. Selecting it again restores the existing window. In **Viewer settings** choose limits for new windows. Defaults are 30 FPS focused, 10 FPS in the background and a radius of four chunks.

| Input | Effect |
|---|---|
| F | Detach the camera or follow the bot again |
| Left drag | Look around in free camera |
| W A S D | Fly relative to the camera |
| Space / Left Shift | Ascend / descend |
| Escape | Follow the bot |
| H or F3 | Toggle the developer HUD |
| F11 | Toggle fullscreen |

Only the camera moves. The green line marks upcoming waypoints and yellow outlines mark the breaking target or movement goal. The viewer stays inside loaded terrain and returns to first person when its column unloads. Entity boxes and cube faces are simplified. Local client JARs are tried in order of version folder modification time under shared/versions. Missing textures use colors. No asset downloads are required.

## Session lifecycle

The launcher starts one child on demand. A worker connects directly to the renderer on loopback using a per-view nonce. The renderer requests one update at a time. The engine coalesces changes and copies at most twelve sections per response. A zero-radius request pauses tracking and resets the stream, and restore requests a new snapshot. Closing the last window releases the child. Bot failure messages stay in the launcher.

For external engines build the matching Manhattan rust/engine revision. The launcher checks its startup capability before enabling the action. Older builds still work for automation. The viewer-protocol crate is mirrored under both Rust workspaces so each GitHub archive can build independently. Keep those sources identical and bump the handshake version for incompatible changes.

## Checks

```sh
cargo test --locked -p manhattan-engine -p manhattan-viewer -p viewer-protocol -p mub-core -p mub-gui
cargo test --locked -p manhattan-engine measure_view_tick -- --ignored --nocapture
cargo test --locked -p manhattan-viewer --test live -- --ignored --nocapture
```

The timing fixture measures only the simulation thread's viewer hook with 81 synthetic columns. The native test needs a desktop and GPU. It runs two windows, changes a block and verifies both close. In the external Rust workspace run `cargo test --locked -p manhattan-engine -p viewer-protocol`.

For release testing, repeat the same bot workload before installing, with no viewers, with one and four visible viewers, minimized and after closure. Compare CPU, GPU time, memory, loopback bytes and bot tick latency. Check for growth across repeated open and close cycles. Verify focus, minimize, restore, stop and unexpected worker failure on each packaged OS.
