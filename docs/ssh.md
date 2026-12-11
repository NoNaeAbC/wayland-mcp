# SSH workflows

- [Wayland over SSH](#wayland-over-ssh) displays an app running on the SSH
  host on your local desktop.
- [MCP and capture over SSH](#mcp-and-capture-over-ssh) lets a local MCP client
  observe and control apps on the SSH host's desktop.

## Wayland over SSH

Connect from the `gui_console` you already use for local apps. Enter the SSH
login for the host that will run the app.

```js
return await wayland.connectSsh({host: "user@compute.example"});
```

The result says `connected: true` after a Wayland check makes the round trip
over SSH. Set `WAYLAND_MCP_SSH_CONFIG=/path/to/ssh_config` in the MCP server's
launch environment to use a specific OpenSSH configuration file. Copy the path from
`environment.WAYLAND_DISPLAY` and use it when
starting the app from a terminal. For example, replace the path below with
the one you received.

```sh
ssh -t user@compute.example 'env -u WAYLAND_SOCKET WAYLAND_DISPLAY=/tmp/wmc-app-EXAMPLE/wayland vkcube --wsi wayland'
```

While the app is running, use `return await wayland.windows()` in the same
console. The usual capture and input commands work on the forwarded window.
This MCP handles both capture and input. Use `wayland.disconnectSsh()` to end
the connection. The bridge sends the forwarded windows a normal Wayland close
request and briefly keeps relaying frames so applications can exit. The call
waits for the worker to finish teardown and reports an error if shutdown times
out. Connecting to a new host closes the old connection after the new one is ready.

```text
Wayland server ↔ Wayland MCP (capture and input) ↔ SSH ↔ Wayland MCP ↔ Wayland client
```

### Start the bridge from a terminal

Run `--ssh-wayland` from a terminal on the desktop where you want the windows
to appear. Your local compositor places the windows and handles physical input.
To run a standalone remote MCP for testing, see
[MCP and capture over SSH](#mcp-and-capture-over-ssh).

Enable Unix-socket forwarding on the SSH server. The launcher reuses a private
copy of its exact build on the SSH host and uploads the running executable when
the cached build differs or the cache is unavailable. The SSH host needs a
compatible architecture and runtime libraries.

### Run the agent on the SSH host

```sh
target/release/wayland-mcp --ssh-wayland user@compute.example -- bash
```

Start your agent in that shell and configure its Wayland MCP server to execute
`wayland-mcp`. The launcher adds the executable to `PATH` and exports its
absolute path as `WAYLAND_MCP_EXECUTABLE`. The shell also includes
`WAYLAND_MCP_BACKEND_SOCKET` for the bridge and `WAYLAND_MCP_SSH_VIDEO_SOCKET`
for codec settings. Pass these variables through if your MCP client restricts
the server's environment. Launch tracked apps using the environment returned
by the agent's `wayland.environment()`. Running an ordinary Wayland app
directly from the shell also displays it on the local desktop.

### Run the agent on the local desktop

Start the local Wayland MCP server in your desktop session. Use the absolute
`socket_path` from its `wayland.environment()` as `--local-display`.

```sh
target/release/wayland-mcp --ssh-wayland user@compute.example \
  --local-display "$MCP_SOCKET" \
  --local-control "$XDG_RUNTIME_DIR/wayland-mcp-ssh-video" -- bash
```

Here `MCP_SOCKET` is the returned absolute path. Launch apps from the SSH shell.
To enable codec changes, give the local MCP server the `--local-control` path
as `WAYLAND_MCP_SSH_VIDEO_SOCKET`.

### Gamescope startup on the SSH host

With the Wayland backend, Gamescope can stall after loading its scripts,
before Vulkan initialization. Its `libdecor` plugin reads the cursor theme
synchronously from the SSH host's desktop portal. After a reboot, the remote
machine may still be at the login screen. Without a graphical login for the
SSH user, the portal backend may log `cannot open display` and the read can
time out.

Run this on the SSH host to check the same portal request:

```sh
busctl --user --timeout=5s call org.freedesktop.portal.Desktop \
  /org/freedesktop/portal/desktop org.freedesktop.portal.Settings \
  Read ss org.gnome.desktop.interface cursor-theme
```

If it times out and the remote machine is at its login screen, log into the
remote graphical desktop as the SSH user. Once the portal responds, retry
the original Gamescope command.

### Buffers and video options

Wayland requests and events travel in order over SSH. Each end creates the
descriptors it needs. Keyboard keymaps use Zstandard. Supported RGB DMA-BUFs
and RGB SHM buffers travel as H.265. The bridge passes raw pixels between
GPU surfaces and sends only compressed video over SSH. SHM pools use
memfds sealed against shrinking and require Vulkan host-memory import.
The bridge reuses up to five display slots per buffer. If they are all in
use, it waits for the compositor to release one. It waits for decode and
conversion before forwarding the attachment and commit.
The bridge releases implicitly synchronized DMA-BUFs after the GPU read
and after processing queued reattachments of the same buffer. A reattachment
made before release can reuse the previous decoded pixels and skip the
pacing wait when it leaves the displayed picture unchanged.

The bridge needs hardware HEVC and Vulkan compute. The display host uses
VA-API to decode. The remote host can encode opaque DMA-BUFs using Vulkan
Video with 8- or 10-bit 4:2:0 and VBR. VA-API also supports other source
types, profiles, and rate-control modes, depending on the driver. The
bridge checks the remote GPUs against the display host's decoder
capabilities before launching the application. It prefers the remote boot
graphics device for Wayland DMA-BUF feedback. For each DMA-BUF, it prefers the
producer's GPU when the exporter identifies it and it can encode a common
profile. Another GPU can import the original buffer or receive a GPU copy
through a reusable linear DMA-BUF when the original layout cannot be shared.
The bridge prefers the source's integer bit depth and a common 4:4:4 profile.
For 10-bit sources it
tries SCC when the driver supports it in the selected rate-control mode. Use `--remote-gpu`
for capture and encoding and `--display-gpu` for local DMA-BUF allocation
on multi-GPU systems. Both take DRM render-node paths. OpenSSH handles
configuration and host keys. Use `--ssh-config` in the terminal launcher or
`WAYLAND_MCP_SSH_CONFIG` in the MCP server's launch environment.

```js
return await wayland.configureSshVideo({
  maxFps: 60,
  toneMap: "knee",
  rateControl: {mode: "auto"},
});
```

This sets the session's options for newly encoded buffers. Omitted options
use their defaults. The options include
`encodeGpu`, `decodeGpu`, `captureGpu`, `chroma`, `bitDepth`,
`screenContent`, `rateControl`, `maxFps`, `toneMap`, `toneCurve`, `exposure`,
`background`, and `sourceColor`. GPU paths refer to the host that performs
the operation.

The default `rateControl` mode is `"auto"`. It tries the driver's adaptive
constant-quality mode, then VBR. When picture transfers consistently stall on
the SSH link, auto mode can switch that surface's color stream to VBR with a
target based on the observed transfer rate. Set `mode` to `"constantQuality"`
to select `quality` from 1 to 51. Lower values request higher quality and 24 is
the default. With `"vbr"`, `targetBitrate` sets the target in bits per second
and defaults to a value based on the buffer size. Both explicit modes accept
a nominal `frameRate`, which defaults to 120.

`maxFps` limits how often the bridge presents video updates. Synchronized
subsurfaces share the pacing of the commit that makes them visible together.
When several compatible DMA-BUF frames are already queued for the same
surface, the bridge can skip older frames before encoding them.
The cap also limits the encoder's nominal `frameRate`. Set a launch default with
`wayland.connectSsh({host: "user@host", maxFps: 60})` or from a terminal:

```bash
target/release/wayland-mcp --ssh-wayland user@host --max-fps 60 -- bash
```

Use a positive integer from 1 to 65535. In `configureSshVideo`, omit
`maxFps` to use the launch default. Pass `maxFps: null` to remove the cap
for that configuration. Launches without a cap are unrestricted.

Set `debugOverlay: true` in `connectSsh` or pass `--debug-overlay` to the
terminal launcher to show video diagnostics on the display host. To toggle it
on a running connection, call `wayland.configureSshVideo({debugOverlay: true})`
or pass `false`. For a terminal-launched bridge, use its local video control
socket. A call with only `debugOverlay` keeps the active video settings.

The display shows the active surface's format, cadence, nominal encoder FPS
and ICQ quality or VBR target. `VIDEO USED` counts received compressed video
payloads across the session over the last second. `LINK EST.` uses recent
picture receive times and reads `UNMEASURED` until enough large, slow
transfers are observed. The estimate uses existing picture traffic.

Each Wayland surface has its own color and alpha reference state. On profiles
with driver support for inter-frame coding, each picture can reference the
preceding encoded picture of its stream. Resizes, codec changes, and periodic
refreshes produce an IDR. Commits from other surfaces can interleave with that
sequence. Each VA encoder reuses a pool of five input surfaces.

For opaque sRGB DMA-BUFs, the driver can convert directly between RGB and
encoder or decoder surfaces using VA video processing. The Vulkan shader
handles other supported layouts. The bridge reads the producer's Wayland
parametric color description and signals full-range BT.709 YCbCr with sRGB
transfer. The default tone map applies a highlight knee to HDR in FP16 RGB
or packed 10-bit RGB. The compositor receives
the converted SDR buffer, including 10-bit RGB for 10-bit RGB DMA-BUF sources.

Untagged buffers default to sRGB. Use `sourceColor` to supply their color
description, such as `{transfer: "pq", primaries: "bt2020"}` for a PQ source.
A color change takes effect on the next attached buffer. ICC-tagged buffers
and compositor-provided source descriptions are currently unsupported.

The bridge preserves transparency by default. For buffers with nonopaque
pixels, a separate 8-bit 4:2:0 HEVC stream stores alpha in luma. This can
round opacity values. When the GPU finds identical opacity samples and the
codec settings match, it reuses the receiver's alpha surface. X formats
carry no alpha stream. The GPU produces premultiplied sRGB for the
compositor. Set `background` to `"black"` or `"checkerboard"` to composite
on the GPU.
The bridge supports implicit DMA-BUF synchronization, explicit DRM timelines
on the application host, and keyboard and pointer events. The bridge forwards
`wp_presentation` feedback from the display compositor. On separate hosts or in
separate time namespaces, it translates presentation timestamps to the
application's `CLOCK_MONOTONIC` using round-trip clock samples. Network delay
asymmetry affects the accuracy of translated timestamps.

The bridge exposes `wp_commit_timing_manager_v1` when the display compositor
supports it. Across separate clocks it also requires `wp_presentation`, so it
can translate each requested timestamp into the display compositor's clock.
Encoding and transport can make a commit arrive after its requested time.

Clipboard selections travel in both directions for apps launched through the
SSH Wayland socket. Clipboard data uses Wayland MIME transfers, with a 64 MiB
limit per transfer. When a Wayland MCP proxy handles input,
physical input uses the desktop clipboard and MCP input uses its private
clipboard. Drag-and-drop stays on its originating host.
[Clipboard routing](clipboard-attribution.md)

Set `WAYLAND_MCP_TRACE_TIMING=1` on the SSH Wayland launcher to log buffer
acquisition, GPU conversion, codec work, and publication times on both hosts.
Vulkan timings separate command finalization, submission, and fence wait.

## MCP and capture over SSH

The Wayland proxy runs on the desktop host and owns the Wayland socket, application
buffers, and encode GPU. Launch applications on that host with the
`WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR` returned by `wayland.environment()`.

### Start a remote MCP for terminal testing or client configuration

In a terminal on the SSH host's desktop, read its active socket name with
`printenv WAYLAND_DISPLAY`. Use that socket name and the OpenSSH destination
in your local MCP client's stdio server configuration.

```json
{
  "mcpServers": {
    "wayland": {
      "command": "/absolute/path/to/wayland-mcp",
      "args": ["--ssh", "user@desktop.example", "--remote-display", "wayland-0", "--local-js"]
    }
  }
}
```

Start or restart the server in your MCP client. In `gui_console`, run
`return await wayland.environment()` and use its returned `WAYLAND_DISPLAY`
and `XDG_RUNTIME_DIR` to launch a native Wayland app on the SSH host. Then run
`return await wayland.windows()` and look for the app with `mapped: true`.
This checks that the app connected through the remote proxy.
To keep sessions open for several hosts, configure a separate MCP server entry
for each destination and use the corresponding `gui_console`.

With `--ssh`, the local launcher starts the remote MCP. It uses the same
automatic executable staging as `--ssh-wayland`. The local JavaScript console uses
an OpenSSH reverse Unix-socket forward and requires stream-local forwarding on
the SSH server. Omit `--local-js` to keep JavaScript on the desktop host while
the local launcher still decodes video.

```sh
target/release/wayland-mcp --ssh user@desktop.example \
  --remote-display wayland-0 --local-js
```

The launcher uses non-interactive OpenSSH authentication and host-key verification.
`--remote-display` overrides the desktop host's `WAYLAND_DISPLAY`, and
`--ssh-config` selects an alternate SSH config.

### Use an installed remote executable

To run the entire MCP and JavaScript console on the desktop host using SSH
stdio directly, install a release executable on that host.

```sh
ssh -T -o BatchMode=yes user@desktop.example 'mkdir -p "$HOME/.local/bin"'
scp -o BatchMode=yes target/release/wayland-mcp user@desktop.example:.local/bin/wayland-mcp
```

Configure the MCP client to launch this SSH command over stdio. Substitute
your SSH destination and the socket name from the remote desktop session.

```sh
ssh -T -o BatchMode=yes user@desktop.example \
  'WAYLAND_DISPLAY=wayland-0 exec "$HOME/.local/bin/wayland-mcp"'
```

### H.265 capture

`wayland.videoFrame()` returns a normal in-memory image handle and attaches a PNG
to the foreground MCP result. With the local launcher, the desktop host sends a
complete H.265 access unit over SSH and the local GPU decodes it. With the full
remote MCP, the desktop GPU decodes it before attaching the PNG.

```js
return await wayland.videoFrame({
  windowId: (await wayland.windows()).find(w => w.mapped).window_id,
  chroma: 444,
  bitDepth: 10,
  toneMap: "knee",
  background: "black",
  qp: 20,
});
```

Omit `chroma`, `bitDepth`, and `screenContent` to prefer 10-bit 4:4:4 SCC and
fall back to 8-bit 4:2:0 HEVC Main when either endpoint lacks SCC support. Set
`chroma` with a number such as `444` or a string such as `"4:4:4"`. Exact
requests also support 8- and 10-bit 4:2:0 and 4:4:4, and 10-bit 4:2:2 in the
range-extension profile, subject to VA-API support on both codec devices.
With explicit 4:4:4 sampling and no
`screenContent` setting, SCC is preferred and the range-extension profile is
the fallback at the requested bit depth. Set `screenContent` to pin the profile.
Options can change between calls. `encodeGpu` must match the GPU that owns
the captured buffer. `decodeGpu` pins the decoder on the receiving host. The image metadata reports
the selected profile parameters and render nodes. The input is a committed root
DMA-BUF in buffer coordinates. If the producer does not publish DRM feedback,
the proxy tries `captureGpu`, then the explicitly selected encode GPU, then
the only render node if there is one. The import must succeed. Use
`afterCommitSerial` and `timeoutMs` to request a newer commit.

Vulkan interprets the committed Wayland color description and assumes sRGB
with BT.709 primaries for untagged surfaces. It uses linear FP16 BT.2020
internally and composites alpha over black or a fixed checkerboard. Explicit
tone maps apply to FP16 RGB and tagged packed 10-bit HDR input. The default
`auto` applies a highlight knee to both HDR formats and clips other inputs. Set
`toneMap: "curve"` and supply up to 16 ordered
linear input/output knots with `toneCurve` to define a GPU-evaluated curve. The
H.265 sequence signals full-range
BT.709 YCbCr with the sRGB transfer function and centered chroma for 4:2:0.
Source color information and the chosen conversion are included in image
metadata when available. The PNG preview uses opaque sRGB.

Each access unit carries one IDR picture with parameter sets. There are no
inter-frame dependencies or reorder delay. The decoder parses the access unit,
checks the access unit's SHA-256 and its negotiated coding and color parameters,
and waits for hardware completion. The GPU sizes and compresses the PNG preview.
An invalid or incomplete picture is returned as a tool error. The next capture
can recover independently.
