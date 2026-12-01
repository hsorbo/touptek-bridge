# touptek-mcp

Native Rust MCP server for the **X5FCAM4K8MPA**, USB **`a547:000b`**,
part of [touptek-bridge](../README.md). Licensed under [MIT](../LICENSE).

**No subprocesses or external executable dependencies.** Runs on Linux and macOS:

| | Linux | macOS |
|---|---|---|
| Discovery | sysfs + V4L2 nodes | libusb + AVFoundation device id |
| Direct controls | V4L2 ioctls (uvcvideo) | UVC class requests over libusb |
| Private controls | libusb, **detaches uvcvideo, interrupts video** | libusb, shared with Apple's UVC driver, video continues |
| Capture | V4L2 mmap, **original camera JPEG bytes** | AVFoundation, **decoded by macOS, re-encoded as JPEG** (quality 92) |

No crop, scaler, optical-zoom claim or desktop screenshot code on either
platform. On macOS the camera's original JPEG bytes are not reachable without
detaching Apple's driver (root only), so capture metadata states the
re-encoding in its `processing` field.

## Build

Requires Linux or macOS and Rust **1.89+**.
Run the commands below from the `touptek-bridge` repository root.

Build prerequisites:

- C toolchain and pkg-config.
- libusb development headers/library.
- Linux only: V4L2 headers and libclang for generating native bindings.

For example, package names are `libusb-1.0-0-dev`, `libclang-dev`,
`linux-libc-dev`, `pkg-config`, and `build-essential` on Debian/Ubuntu;
`libusb`, `clang`, `linux-api-headers`, `pkgconf`, and `base-devel` on Arch.
On macOS, install the Xcode command-line tools and `brew install libusb pkgconf`;
V4L2 headers and libclang are not needed there.

```sh
cargo build --release --locked -p touptek-mcp
```

The installed server needs **libusb and normal system C libraries** at runtime,
but no `ffmpeg`, `v4l2-ctl`, Python, shell, compiler or libclang. The `v4l`
dependency uses its **direct `v4l2` backend**, not libv4l conversion/emulation.

Your user needs permission to open the video nodes. Private operations also
need access to the corresponding USB device. Do not solve permissions by
running the server as root.

On macOS no USB permissions are needed, but capture needs **camera permission**,
which macOS grants to the app that launched the server (your terminal or MCP
client). The first capture triggers the prompt; if it was denied, enable it in
System Settings → Privacy & Security → Camera.

## Transports: stdio and Streamable HTTP

Choose one transport per process. **stdio remains the default.** HTTP exposes
the same nine tools at **`/mcp`**, with every client sharing one hardware worker.
It is Streamable HTTP, not the deprecated standalone SSE transport.

### LAN / remote workstation

On the **machine connected to the microscope**, build the server and run:

```sh
./target/release/touptek-mcp \
  --transport http \
  --listen 192.168.1.50:8080
```

Replace `192.168.1.50` with that machine's actual LAN address. The server runs
independently of stdin. Use a service manager if you want it to survive logouts;
no service is installed automatically.

On the **workstation**, configure a Streamable HTTP MCP client with:

- URL: `http://192.168.1.50:8080/mcp`
- No authentication header is required by default.

**Authentication is optional.** To enable it, set `TOUPTEK_MCP_TOKEN` on the
microscope machine before starting the server, and configure the workstation
client with `Authorization: Bearer <the same secret>`. For example, generate
a secret once in your setup shell (the server itself never executes this command):

```sh
export TOUPTEK_MCP_TOKEN="$(openssl rand -hex 32)"
```

Leave the environment variable unset for unauthenticated access.

For clients that support `url` entries, an unauthenticated configuration looks
like this (exact outer configuration syntax depends on the client):

```json
{
  "mcpServers": {
    "touptek": {
      "url": "http://192.168.1.50:8080/mcp"
    }
  }
}
```

If using authentication, add `"headers": {"Authorization": "Bearer <the same secret>"}`
to the client entry. Store the secret securely. The server reads it from `TOUPTEK_MCP_TOKEN`, not
a command-line argument, and never logs it. For persistent deployments, keep a
stable secret in your service's protected environment rather than generating a
new one at every restart. All authenticated clients currently have the same
microscope permissions; this is a shared token, not per-user accounts or OAuth.

Images are returned inline over HTTP. If `--capture-dir`/`save: true` are used,
saved paths refer to files on the **microscope machine**, not the workstation.

### Binding, DNS and security

- HTTP defaults to **`127.0.0.1:8080`** when no `--listen` is specified.
- A bearer token is **optional on both localhost and LAN**. If configured, it must
  contain 32–512 allowed characters. Length validation cannot verify entropy:
  generate a genuinely random secret.
- When configured, authentication is checked on every HTTP method, not just initialization.
- Without a token, anyone who can reach the listener using an allowed Host can
  control the microscope. A startup warning makes this explicit. Host/origin
  validation is not a substitute for authentication or a firewall.
- A specific bind IP is automatically accepted as an HTTP `Host`.
  Add `--allow-host microscope.local:8080` if clients use that hostname.
- Binding to all interfaces requires explicit reachable hosts:

  ```sh
  ./target/release/touptek-mcp --transport http \
    --listen 0.0.0.0:8080 --allow-host microscope.local:8080
  ```

  `--allow-host` is repeatable; use
  actual LAN hostnames/IPs, never `*` or `0.0.0.0`.
- Unexpected `Host` headers and **all browser `Origin` headers** are refused.
  This endpoint is intended for native MCP clients; permissive CORS is not enabled.
- Requests are limited to 1 MiB. Responses include `Cache-Control: no-store`.
- MCP transport is stateless: no persistent per-client session id is required.
  Camera settings remain shared physical state, not isolated per client.
- Multiple clients can connect, but hardware operations remain serialized.
  Authentication does not bypass the separate `allow_interrupt_stream` interlock.
- **Plain HTTP does not encrypt the token, images or commands.** Use it only on
  a trusted LAN. Use HTTPS through a reverse proxy, or a trusted VPN/SSH tunnel,
  on untrusted networks. TLS is not built into this executable.
- Restrict the port to the intended LAN/workstations with your firewall.
  No firewall changes, public exposure or router port forwarding are performed.

### Local stdio

Generic stdio MCP configuration, with absolute paths:

```json
{
  "mcpServers": {
    "touptek": {
      "command": "/absolute/path/to/touptek-bridge/target/release/touptek-mcp",
      "args": [
        "--capture-dir",
        "/absolute/path/to/captures"
      ]
    }
  }
}
```

`--capture-dir` is optional. Images are returned inline regardless. The server
only writes JPEG files when the caller passes `save: true`, which requires this
server-side directory. Generated filenames are unique; tools cannot choose
arbitrary paths. Saved files are not automatically removed.

The executable is an MCP server, not an interactive control CLI. Diagnostics go
to stderr. In stdio mode stdout contains only MCP protocol messages; HTTP mode
does not write protocol traffic to stdout. `--help` describes options.

## Tools

| Tool | Operation |
|---|---|
| `list_microscopes` | USB identity, serial, firmware and native capture/metadata nodes, including inaccessible/unbound devices. |
| `get_capabilities` | Advertised formats, resolutions and frame intervals; actual control values/ranges; private controls/defaults; known limitations. |
| `get_controls` | Read the six verified direct controls. |
| `set_controls` | Set explicitly selected direct controls; validate the whole batch before writing and check readback. |
| `reset_controls` | Reset selected direct controls to device-advertised defaults. |
| `capture_image` | Capture one original MJPEG/JPEG frame using native mmap. Return inline image and metadata; optionally save. |
| `set_private_controls` | Native USB private-control writes. **Interrupts video; explicit opt-in required.** |
| `reset_private_controls` | Selected captured ToupLite Defaults-button values. **Interrupts video; explicit opt-in required.** |
| `autofocus_once` | Send observed `0x22 ← 3` focus-button command. **Moves focus and interrupts video; explicit opt-in required.** |

Start with `list_microscopes`, then `get_capabilities`.

Device-taking tools accept optional `device`: either a USB port id such as
`2-2.2`, or a capture node such as `/dev/video0`. Omit it only when exactly one
matching microscope is connected. Prefer the USB id across detach/reattach:
video-node numbering can change.

Control mappings are restricted to the investigated firmware **`bcdDevice=0419`**.
Other revisions can be discovered and may support generic MJPEG capture, but
firmware-specific direct/private controls are refused rather than guessed.
The USB revision is a compatibility check, not proof that every device with
that revision has identical firmware behavior.

### Direct controls

Use the **actual microscope function**, not its misleading nominal UVC label:

| Tool setting | Native kernel control |
|---|---|
| `focus` | `backlight_compensation` |
| `exposure_time` | `brightness` |
| `gain` | `gain` |
| `wb_red` | `focus_absolute` |
| `wb_green` | `contrast` |
| `wb_blue` | `sharpness` |

Values/ranges/defaults are read natively from the driver. They use **raw firmware
units**, not milliseconds, calibrated focus distance or calibrated gains.
Automatic/manual modes are not silently changed.

`set_controls` example:

```json
{
  "device": "2-2.2",
  "changes": [
    {"setting": "focus", "value": 289},
    {"setting": "wb_green", "value": 512}
  ]
}
```

Focus writes physically request lens movement. All batch values and step sizes
are checked before the first write. Each write is checked by readback. Focus
readback reports the old position until the motor arrives (about 0.1 s for one
step, 1.1 s for 512 units on macOS), so it is polled for up to 4 s. A failure
triggers rollback attempts, including the failing write, because it may have
reached the device before an error was reported. Rollback errors are surfaced.
This is **not a hardware-atomic transaction**, and unrelated programs do not
participate in the server's lock.

`reset_controls` example:

```json
{"device": "2-2.2", "settings": ["wb_red", "wb_green", "wb_blue"]}
```

These are device-advertised `GET_DEF` values, **not necessarily ToupLite's UI
defaults**. There is no implicit “all.” A focus reset moves focus. No auto modes,
calibration, factory reset or unrelated controls are included.

### Original camera images

`capture_image` example:

```json
{
  "device": "2-2.2",
  "options": {
    "width": 3840,
    "height": 2160,
    "warmup_frames": 4,
    "timeout_ms": 10000
  },
  "save": true
}
```

Defaults: **1920×1080**, four startup frames discarded, 10-second dequeue
deadline, no disk save.

- Source resolution must be an exact advertised discrete MJPEG mode.
- Driver format substitutions are rejected, not silently resized.
- Dequeued buffers are checked for error flags, bounds and complete matching
  JPEG headers. Returned bytes are copied directly from the camera buffer.
- The response contains the image, source resolution, byte count, sequence,
  raw V4L2 timestamp/clock flags, restoration status and optional saved path.
- Timestamp fields are **V4L2 timestamps**, not claimed to be wall-clock time.
- Native buffer allocation/mapping has fixed memory bounds.
- Startup frames: 0–10. Dequeue deadline: 100–30000 ms, with a bounded number
  of frame attempts. Kernel ioctl/USB timing is additionally governed by the driver.
- Capture stops its own stream, unmaps/releases its buffers and restores the
  previous format and frame interval. Cleanup/restoration errors are reported.
- **Close other capture applications.** A busy camera causes an error.
  Capture never detaches the driver to evict another application.

There is intentionally **no zoom, scaling, video recording, live-video transport,
image enhancement or software autofocus** in this version.

### Private controls

`set_private_controls` example:

```json
{
  "device": "2-2.2",
  "changes": [{"setting": "hflip", "value": 1}],
  "allow_interrupt_stream": true
}
```

Available settings: `hflip`, `vflip`, `exposure_target`, `denoise`, `wb_mode`,
`auto_exposure`, `sharpness`, `saturation`, `gamma`, `contrast`, `brightness`,
`antiflicker`, `color_mode`, `af_mode`, `bitrate`.

Get the accepted-value catalog from `get_capabilities`. These are conservative
envelopes derived from recorded values, **not validated firmware ranges**.
Mode values checked against the scope's own HDMI menu (2026-12-01):

| Setting | Values |
|---|---|
| `color_mode` | 0 color, 1 black and white |
| `wb_mode` | 0 Manual, 1 Auto (R/B gains keep adjusting, green fixed at 512), 2 ROI (balances once on the area chosen in the scope's menu, then holds) |
| `antiflicker` | 0 AC 60 Hz (by elimination, matching ToupTek's SDK), 1 AC 50 Hz, 2 DC |
| `af_mode` | Write 2 = One Push AF (contrast scan of about 3 s; the scope shows "Focusing", then "Focused"). Write 3 = conjugate calibration, the menu's "Conj. Cal.": the sensor returns to the C-mount position, focus 288. This matches ToupTek's SDK (0 manual, 1 auto, 2 once, 3 conjugate calibration). **`autofocus_once` sends 3, so it currently performs Conj. Cal., not autofocus.** The menu's modes (Auto Focus, Manual Focus, AF + EDF, Auto EDF) revert to Manual after leaving it. Readback was 4 in every case, probably Manual. |

Other numeric mode labels and bitrate units remain unknown. Settings made in
the scope's menu survive a USB replug. WB mode 2 generated additional
application traffic, probably the ROI area, so setting that mode register alone
is not claimed as a complete replay of its UI action.

**Readback exists, though this server does not use it yet.** Selecting a
command (`0x0f ← command`) without a data write, then `GET_CUR` on the data
selector (`bmRequestType 0xa1`, `wValue 0x0b00`, `wIndex 0x0100`, 2 bytes)
returns that setting's current value. Selecting alone did not change any
setting. Verified for every setting except `af_mode`, which always reads 4:
modes against the scope's menu, the rest by writing, reading back and
restoring. `GET_CUR` on `0x0f` reads 1 regardless of the selected command.

On **macOS**, private writes go over the default control pipe shared with
Apple's UVC driver: no detach, no claim, video continues, and
`allow_interrupt_stream` is not required. `get_capabilities` reports this as
`"private_access": "shared_control_pipe"`. The rest of this section describes
**Linux**.

**The user must explicitly permit video interruption** before passing
`allow_interrupt_stream: true`. Stock `uvcvideo` owns the private channel's
interface. The server:

1. Finishes/closes its own V4L2 operations.
2. Verifies USB identity and firmware, then detaches interface 0 if bound.
3. Claims it and sends serialized command-select/data pairs with observed delays.
4. Preserves the observed flip follow-up selector `0x23`, whose meaning is unknown.
5. Releases the interface and reattaches the driver if the server detached it.
6. Rediscovers the microscope and reports its current video nodes.

If the driver was originally unbound, it remains unbound. No automatic initial
reattachment, driver installation or kernel changes are included.

Data is never sent after failed/short command selection. Partial batches can
still change hardware; verified private readback and rollback are unavailable.
USB completion is reported as **completed writes**, not confirmed setting
state, persistence or optical autofocus success.

**Never run concurrently with ToupLite.** Existing external captures are torn
down by an authorized private operation. Driver recovery can fail after unplugging
or USB errors; failures are reported and may need manual recovery.

### Private defaults and Once autofocus

`reset_private_controls` accepts only observed ToupLite Defaults-button values:

| Setting | Captured default |
|---|---:|
| `exposure_target` | 6 |
| `denoise` | 10 |
| `auto_exposure` | 1 |
| `sharpness` | 20 |
| `saturation` | 50 |
| `gamma` | 10 |
| `brightness` | 50 |
| `bitrate` | 20 |

Example:

```json
{"settings": ["gamma", "saturation"], "allow_interrupt_stream": true}
```

Missing defaults are rejected. This restores selected values, not every side
effect of a whole UI Defaults group, and is not a factory reset.

`autofocus_once`:

```json
{"device": "2-2.2", "allow_interrupt_stream": true}
```

This reproduces the observed `0x22 ← 3` command. Firmware/app paths have shown
state-dependent behavior; successful writes do **not** independently verify
motor travel or optical focus. Calibration is not exposed.

## Implementation and ownership

OS-independent modules know the device; `platform/` knows the operating system.
Each backend implements the `Platform` trait in `platform/mod.rs`.

| Module | Responsibility |
|---|---|
| `discovery.rs` | Microscope identity, USB port ids, selection and profile check. |
| `controls.rs` | Corrected function → nominal UVC control mapping; validation/readback/rollback over a mockable `ControlIo`. |
| `protocol.rs` | Private command protocol; `ControlPipe` writes plus optional `InterfaceOwnership` (detach/claim) sessions, independently mockable. |
| `capture.rs` | Capture options, frame metadata, structural JPEG validation. |
| `usb.rs` | Identity-verified libusb handle for the video-control interface. |
| `backend.rs` | Hardware operations over `platform::Native`, capability reports and optional saves. |
| `platform/linux/` | sysfs discovery, V4L2 ioctl wrappers, V4L2 controls, bounded mmap capture, uvcvideo detach. |
| `platform/macos/` | libusb discovery, UVC class-request controls, AVFoundation capture and re-encoding. |
| `server.rs` | MCP tools and one dedicated hardware-worker thread. |
| `http.rs` | Streamable HTTP, bearer authentication and host/origin restrictions. |
| `main.rs` | Transport selection and graceful shutdown. |

Production Rust dependencies: `rmcp`, `serde`, `serde_json`, `tokio`,
`rusb`, `base64`, `anyhow`, `fs2` (advisory process lock), `axum` (HTTP),
`tokio-util` (shutdown) and `subtle` (constant-time token comparison).
Linux only: `v4l` and `libc` (poll/mmap). macOS only: the `objc2` AVFoundation,
CoreMedia, CoreVideo and Foundation bindings, `block2`, `dispatch2` and
`jpeg-encoder`. `jpeg-decoder`, `tempfile`, `reqwest` and `libc` (test
signals) are **test-only** dependencies.

The worker serializes all hardware operations. Server processes also coordinate
through `touptek-bridge.lock` in the system temporary directory (`TMPDIR`, or `/tmp`
by default); this does not coordinate ToupLite or
other video applications. Device handles are request-scoped, never cached across
USB detach.

Cancellation before execution skips the request. Once execution starts,
cancellation does not abandon hardware ownership: the operation completes and
runs cleanup. SIGINT/stdio shutdown waits for the hardware worker. **SIGKILL,
power loss and unplugging cannot guarantee restoration.**

Only trusted MCP clients should connect. Consent flags are safety interlocks,
not authentication; the HTTP bearer token is a separate access check.

## Tests

```sh
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
```

Tests cover mappings, full-batch validation, rollback, selected defaults, USB
setup bytes/order, failed/short selection, claim failure, reattachment errors,
identity/firmware selection, capture option/JPEG-header validation, MCP schemas,
consent guards and absence of process-launching APIs in application source.

The stdio and HTTP integration tests start the server with **`PATH=""`**.
Process launching exists only in the Rust test harness, to start the server
being tested—not in the application.

HTTP tests cover authentication (including GET/DELETE and duplicate headers),
host/origin refusal, oversized requests, concurrent clients, the unchanged tool
  catalog, native discovery, consent guards, ambiguous wildcard bind refusal, and graceful
shutdown. They bind only ephemeral localhost ports; no LAN listener is left running.

Opt-in hardware checks:

```sh
# Live discovery/controls and exact-byte JPEG capture, decoded by a Rust library.
# No control writes or USB detach:
cargo test --locked --test mcp hardware_read_and_original_jpeg_with_empty_path -- --ignored --nocapture

# Original JPEG over authenticated HTTP, with an empty PATH:
cargo test --locked --test http native_capture_over_http_with_empty_path -- --ignored --nocapture

# Physically requests one focus step and restores it.
# Also checks selected-default reset if original focus already equals its default:
cargo test --locked --test focus -- --ignored --nocapture
```

The default suite never sends private commands to hardware. Without consent
they are refused before USB only on Linux, so the guard tests that rely on
that refusal run only there.

Private USB commands/Once autofocus are tested with simulated transports by
default. Real private-control tests require separate permission to interrupt
video and are not implied by passing the mock tests.
