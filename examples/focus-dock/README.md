# Focus Dock

A quiet 25-minute focus / 5-minute break timer for Termie’s side dock. It never switches modes automatically or starts a timer for you.

| To do this | Click this |
| --- | --- |
| Start, pause, or resume | **Focus Dock** timer card |
| Switch between focus and break | **5-minute break** / **25-minute focus** card, when no timer is active |
| Cancel and return to the full duration | **Reset timer** card while running or paused |
| Repeat the same mode after it ends | **Focus Dock** timer card |

Completion shows one in-Termie notice. No sound, account, network, clipboard, or terminal access is used. It remembers nothing after the plugin exits.

## Try it from source on Windows

This is a source-only example, not in Termie’s marketplace. Build with a Rust toolchain that supports edition 2024:

```powershell
cd examples/focus-dock
cargo test --locked
cargo build --release --locked
$dst = "$env:APPDATA\termie\plugins\focus-dock"
New-Item -ItemType Directory -Force $dst | Out-Null
Copy-Item plugin.json, target/release/focus-dock.exe $dst
```

Relaunch Termie to load the plugin. To remove it, close Termie and remove only the `focus-dock` folder you copied.

The plugin uses the [Termie v1 plugin protocol](https://github.com/zeo/termie/blob/main/src/plugin/proto.rs) and has no Rust dependencies. It waits without redraws while ready, paused, or done.
