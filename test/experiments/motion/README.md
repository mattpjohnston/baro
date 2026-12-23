# Compare cursor rendering in the desktop window

The [measurement report](https://github.com/mattpjohnston/baro/issues/43) records the decision and limits of this experiment. Baro ships GPUI drawing commands for both trails. These two patches apply only to a throwaway checkout and its private copy of the GPUI 0.3.0 renderer.

Wake sends one bounded quad per track. The fragment shader reconstructs the eight snapped slices and their overlapping opacity. Ripple uses a specialised ring distance function. Both reuse unused gradient and border fields to identify experiment quads. Ordinary quads pay the cost of checking for those markers, so the experiment includes Off in both binaries. The cursor, data paths and event handlers stay the same.

## Build the two binaries

Run these commands from the repository root on x86-64 Linux with Bash, Rust, Git, patch and a Cargo registry with the locked dependencies. Keep the two Cargo target directories separate.

```bash
set -euo pipefail
out=$(mktemp -d)
echo "$out"
cargo build --release --locked -p baro-gui
cp target/release/baro-gui "$out/stock"
mkdir "$out/source"
git archive HEAD | tar -x -C "$out/source"
registry=${CARGO_HOME:-$HOME/.cargo}/registry/src
cp -a "$registry"/*/gpui_renderer_wgpu-0.3.0 "$out/renderer"
chmod -R u+w "$out/renderer"
patch -p1 -d "$out/renderer" < test/experiments/motion/gpui-renderer.patch
patch -p1 -d "$out/source" < test/experiments/motion/baro-view.patch
(
    cd "$out/source"
    CARGO_TARGET_DIR="$out/target" cargo --config "patch.crates-io.gpui_renderer_wgpu.path='$out/renderer'" \
        build --offline --release -p baro-gui
)
cp "$out/target/release/baro-gui" "$out/candidate"
```

## Run the comparison

The profiler needs Python 3.10+, Sway with a headless GLES2 backend, wtype, grim, Mesa Vulkan and an AMDGPU render node. Set `WLR_RENDER_DRM_DEVICE` if the node differs from `/dev/dri/renderD128`. Each invocation creates its own compositor, settings and demo history. Keep the machine otherwise idle. Use a fresh log directory each time.

```bash
scripts/profile-gui-motion "$out/stock" "$out/check" --verify
scripts/profile-gui-motion "$out/candidate" "$out/check-candidate" --verify
scripts/profile-gui-motion "$out/stock" "$out/radv" --shader "$out/candidate" > "$out/radv.jsonl"
scripts/profile-gui-motion "$out/stock" "$out/idle" --idle > "$out/idle.jsonl"
scripts/profile-gui-motion "$out/stock" "$out/software" --software --shader "$out/candidate" > "$out/software.jsonl"
```

Each timed command rotates the starting variant over five rounds at each scale. Each launch uses the same 1280 × 800 logical window. Active runs replay six left steps and three right steps, then interrupt four sidebar toggles and three inspector toggles. Demo ticks wait 60 seconds so they cannot trigger a redraw during replay. Idle runs measure the visible 1 Hz demo for 15 seconds. The separate verification runs check pixel equality after settling, reduced motion, focus loss, hidden and covered windows and pin stability during collection.

Read one JSON object per phase. Group by driver, scale, phase and variant. Report the median and range of the five runs. Keep both the logs and standard output. Reject incomplete runs.

| Field | Meaning |
| --- | --- |
| `input_ms` | Median delay from a Wayland key press to the next main-window buffer attachment. A pending animation may contribute that buffer. This measures submission responsiveness and excludes physical display latency. |
| `frame_ms` | Median time between buffer attachments. Off includes the wait between inputs. |
| `last_ms` | Last key press to last buffer attachment, including the final refresh. |
| `cpu_pct` | Process CPU time as a percentage of one logical core over the replay and settling interval. |
| `gfx_pct`, `gfx_ms` | Graphics engine time from AMDGPU fdinfo, counted once per DRM client. Expressed as a percentage of elapsed time and milliseconds per submitted frame. Software runs have no GPU figures. |
| `rss_mib` | Process resident memory at the end of the phase, including shared pages. |
