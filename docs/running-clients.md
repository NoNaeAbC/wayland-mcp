# Run Wayland clients

## MCP configuration

Configure an MCP client to start the release executable over standard input and
output. The server must inherit the Wayland session environment. For example:

```json
{
  "mcpServers": {
    "wayland": {
      "command": "/absolute/path/to/wayland-mcp"
    }
  }
}
```

The exact configuration format is client-specific. Standard output is reserved
for MCP transport; diagnostic logging is written to standard error.

## Client launch workflow

1. Start the MCP server in the host Wayland session.
2. Call `wayland.environment()`.
3. Launch the target client with the returned `XDG_RUNTIME_DIR` and
   `WAYLAND_DISPLAY` values.
4. Use `waitForWindow` or `windows` to identify the mapped surface.
5. Configure `onVisual` predicates, perform input, and inspect returned events.
6. Terminate the client and confirm that its window disappears.

Keep the app in a foreground process or PTY when your runner reaps detached
jobs. When titles or app IDs are ambiguous, use the window dimensions to
identify the target and pass its `window_id` to subsequent calls.

`environment()` validates the listener and socket before returning. Alongside
`WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR`, it returns `socket_path` and a
`launch_preflight` object. `endpoint_state: "ready"` proves that the endpoint is
a Unix socket and the MCP accept loop is running. Because the MCP cannot inspect
the namespace or device policy of a process launched by its caller,
`caller_namespace_access` and `render_node_access` explicitly remain
`"not_tested"`; the caller should test or grant those narrow paths before
classifying `wl_display_connect` as an application failure. If an earlier proxy
endpoint stopped or its private runtime directory disappeared, the call creates
a fresh endpoint; callers must therefore use the values from the latest call
rather than caching them across MCP instances.

`diagnostics()` returns sanitized endpoint/preflight and console permission status.
Host socket paths, session internals and connection-history details are omitted
from the JS response. Backend selection is trusted startup configuration through
`WAYLAND_MCP_BACKEND_SOCKET`; the JS API cannot change it.

### Wine and Waydroid

These tests ran on KWin with Intel Arc B390 graphics. Capture depends on
the Wayland surface and buffer the app submits.

- **Wine 11.22, native Wayland.** A Win32 Direct3D 11 test app produced 30
  fresh render-buffer captures across three launches, with the expected
  pixel changes after injected clicks and keys. This worked with the
  default WineD3D renderer and with `WINE_D3D_CONFIG=renderer=vulkan`.
  The app closed via injected input and disappeared from `windows()`.
  `resizeWindow()` did not change its extent. The GDI-only test accepted
  input but used shared memory and could not be captured. Wine's X11 driver
  bypassed the proxy when it used the host X server. Use Wine's native
  Wayland driver or run the app inside [a nested compositor with Xwayland](#x11-apps-through-a-nested-compositor).
- **Waydroid 1.6.3.** The Android session booted through the proxy and
  exposed separate Calculator, Settings and Clock toplevels. In a separate
  Android test app, 12 consecutive child captures per launch showed
  changing animation across two starts. Fresh frames also confirmed changes
  from injected keyboard, mouse and touch input. One subsequent keypress
  produced no visible change. An injected touch also completed Android's
  uninstall dialog for the test app, and the package disappeared from the
  app list. Whole-window capture failed on shared-memory parents, and idle
  Calculator and Clock child captures timed out. Stopping the session
  removed its windows.

For Wine, set `XDG_RUNTIME_DIR` and `WAYLAND_DISPLAY` from
`wayland.environment()`, unset `DISPLAY` and `WAYLAND_SOCKET`, then launch
`wine app.exe`. For a new Waydroid session, keep the desktop's
`XDG_RUNTIME_DIR` and use the absolute proxy `socket_path` as
`WAYLAND_DISPLAY` when running `waydroid session start`. Then run
`waydroid app launch PACKAGE`. If the app does not map, try
`waydroid show-full-ui` and launch the app again.
[Waydroid's session and app commands](https://docs.waydro.id/usage/waydroid-command-line-options).

In these tests the GPU image was in a subsurface. Find its current numeric
`surface_id` in the target window's `subsurfaces` with
`has_committed_buffer: true` and `buffer_kind: "dmabuf"`. Use
`screenshot({windowId, surfaceId, coordinateSpace: "buffer"})` during an
animation or start the capture before triggering a redraw. The raw image
omits window decoration and viewport cropping. Input helpers still use
window coordinates. Both visual subscription APIs accept that numeric
`surfaceId` if the child commits independently. Synchronized children
can still be captured by screenshot.

### X11 apps through a nested compositor

The proxy has been tested with nested Wayland compositors. A nested
compositor with Xwayland enabled can host X11 apps.

1. Start the nested compositor as a Wayland client using the environment
   returned by `wayland.environment()`.
2. Enable Xwayland in that compositor and launch the X11 app with the
   `DISPLAY` that the nested compositor provides.
3. Use `wayland.windows()` to find the nested compositor's window. Target
   that window for capture and input.

The nested compositor manages its X11 windows and submits the resulting
Wayland surfaces to the proxy. See the [Wayland guide to Xwayland](https://wayland.freedesktop.org/docs/book/Xwayland.html).

## Configuration

| Variable | Purpose | Default |
| --- | --- | --- |
| `WAYLAND_MCP_ARTIFACT_DIR` | Directory for JSONL operational records (no production PNG captures) | A private, unique directory under the system temporary directory |
| `WAYLAND_MCP_DMABUF_MODE` | Trusted startup negotiation policy: `capture-compatible` filters formats, `transparent` preserves host format/modifier advertisements | capture-compatible |
| `WAYLAND_MCP_EVAL_TIMEOUT_MS` | JavaScript evaluation timeout in milliseconds | 120000; values are clamped to the supported range |
| `WAYLAND_MCP_SOCKET` | Proxy socket name inside its private runtime directory | `wayland-mcp-0` |
| `WAYLAND_MCP_SSH_CONFIG` | OpenSSH configuration file for console `connectSsh()` | OpenSSH defaults |
| `WAYLAND_MCP_BACKEND_SOCKET` | Host compositor socket name or absolute socket path | The inherited `WAYLAND_DISPLAY`, otherwise `wayland-0` |
| `WAYLAND_MCP_TRACE` | Enable verbose proxy tracing on standard error | Unset |

Artifacts can contain input metadata and agent-returned event summaries. Store
them in an appropriately protected location and apply the retention policy of
the environment in which the server runs.

## Limitations

- Protocol exposure follows an explicit capability policy; decoder availability
  alone does not grant access. Registry versions and binds are checked.
- GPU events require successful DMA-BUF import on the selected DRM device.
- The compositor boundary does not provide a semantic widget or accessibility
  tree; assertions are based on frames, surface metadata, and application
  commits.
- `typeText` supports characters directly represented in the target client's
  active XKB layout. Spacing accents supplied by a dead key and Space are
  paced to give the toolkit time to compose. The opt-in `unicode-hex` method requires
  application support for Ctrl+Shift+U; other compose or input-method-mediated
  text requires an input-method companion.
