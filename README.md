# crabapple

MIT-licensed Rust daemon that serves Linux-hosted Apple simulators (run by [x86sim](https://github.com/x86sim/x86sim)) to tools that expect a Mac.

> **Status:** Early working prototype.

`crabapple` does not bundle or link against `x86sim` or any Apple files. `x86sim` stays a separate program on the user's machine, and each user supplies/attaches the simulator runtime themselves.

## What it provides

One loopback HTTP server (`crabapple serve`) with three faces, plus a `simctl` passthrough:

- `/v1/devices...` — list, boot, shut down, and screenshot devices
- `/vendor/serve-sim/...` — live H.264 video (repackaged to AVCC without re-encoding) and touch/button input in the formats T3 Code's Device panel expects
- `/wd/...` — minimal WebDriver server for the `agent-device` provider plugin
- `crabapple simctl VERB DEVICE [ARGS...]` — `xcrun simctl` argument order forwarded to `x86sim`

## Building & running

Requires Rust (2024 edition) and `x86sim` on `PATH` (or passed via `--x86sim` / `X86SIM`).

```bash
cargo build --release
./target/release/crabapple serve --listen 127.0.0.1:7390
```

When `CRABAPPLE_TOKEN` is set, every request (except `/health`) requires `Authorization: Bearer <token>`. The server records its listening URL and token in `$CRABAPPLE_ENDPOINT_FILE` (or `$XDG_RUNTIME_DIR/crabapple-serve.json`, mode `0600`).

## Repository layout

- `crates/crabapple/` — the combined `crabapple` binary (`serve` and `simctl`)
- `spikes/agent-control/plugin-v3/` — prototype `agent-device` 0.22 (plugin API v3) provider plugin
- `spikes/agent-control/` — earlier WebDriver bridge spike, v2 plugin, and `e2e.sh` verification script
- `spikes/stream-bridge/` — standalone AVCC stream bridge spike
- `scripts/boot-loop.sh` — repeated cold-boot reliability check against `x86sim`

## License

MIT — see [LICENSE](LICENSE).
