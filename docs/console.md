# Console API

Use this reference when writing or debugging console scripts. JavaScript
state persists between calls. Run `return wayland.help` to inspect the API
available in the running server.

Continuous observation is **GPU-only and event-only**. Your script submits
GLSL source strings and receives bounded result records. Explicit `screenshot({windowId})`
and `captureNextFrame({windowId})` support visual bootstrap through this MCP:
images remain in memory, attach to the foreground response and return opaque
`imageHandle` metadata. `presentImage(handle)` presents a retained image;
`disposeImage(handle)` releases it early. New captures automatically evict the oldest
handles when the 16-image/32 MiB cache fills and report `evictedImageHandles`.
Evicted handles expire; manual disposal is optional. No PNG files or image paths are created.
JavaScript does not receive image bytes or arbitrary GPU-buffer access.
Screenshots and recordings can capture committed SHM pixels for scene
composition. Screenshot imports use the
same canonical DRM-device context and serialized queue as programmable observers.
When neither Wayland feedback nor the DMA-BUF exporter identifies a device,
capture and visual observers can try the only DRM render node on the host.
The import must succeed.

### Background video recording

```js
const {window_id: windowId} = (await wayland.windows()).find(w => w.mapped);
globalThis.recording = await wayland.startRecording({windowId, maxFrames: 300, frameRate: 30});
return recording;
```

The server records that window while the console is idle or runs other commands.
In a later call, use `wayland.recordingStatus({recordingId: recording.recordingId})`
to see progress and the final stop reason. Pass the same ID to
`wayland.endRecording({recordingId})` to stop early and finish the buffered
pictures. The server retains status for the most recent recording.

`maxFrames` is required. `frameRate` defaults to 30 and accepts integers from
1 to 60. The frame budget can cover up to eight hours at that rate. One
recording can run per server. Capture stops at the frame limit, the
corresponding elapsed duration, 512 MiB, or when the next group would leave
less than 256 MiB free. The file is in the server's artifact directory on the
capture host (`WAYLAND_MCP_ARTIFACT_DIR` when configured). Status reports the
number of pictures written, which can be lower than the limit when capture
or encoding falls behind. A recording that writes zero pictures leaves no
file.

The output is a raw Annex B `.265` stream encoded by VA-API in HEVC Main with
a B-frame pyramid. Every sequence carries VUI with BT.709 primaries and matrix,
sRGB transfer, limited range, and frame timing. Wayland subsurfaces are
composited in stacking order with alpha blending in linear light. Transparent
areas are flattened over black. The first composition sets the output size,
rounded up to the encoder's alignment. Later changes fit within that canvas.
If the proxy has no retained pixels for a surface whose buffer was already
released, that surface needs a fresh commit before it can be recorded.

### Screenshots

For shader bootstrap, `screenshot({windowId, coordinateSpace:"buffer"})` presents
the selected render buffer at its native extent, so sampled pixel coordinates
match GLSL images. The default `"window"` mode retains scene composition and its
input coordinate mapping. Apply `preview_to_full_scale` when viewing a reduced
MCP preview. Buffer mode does not crop or compose other surfaces.
If a decoration prevents window capture, the error identifies its surface
and suggests buffer mode when the render buffer is DMA-BUF-backed.
Screenshots report `commitSerial`, `baselineCommitSerial`, and `fresh`.
`fresh: false` means the capture reused pixels already available at the
baseline. A newer frame can still show an app partway through processing input.
For example, an animation can commit while the app is handling a touch
sequence. Use an application acknowledgment or check the intended visual
state when the outcome matters. `captureNextFrame` waits for a newer pixel
commit and times out if the producer stays idle. An idle SHM surface needs
to redraw when the proxy has no copy and has already released its buffer.
The same applies when a DMA-BUF window reports that it has no GPU-owned
render buffer yet. Start observation before a redraw with `actAndCapture`.
The `capturable` field from `windows()` describes the scene at the time of
the call. A later commit can make it capturable. If GPU capture slots are
busy, retry during another redraw or after the competing capture completes.
To capture a specific rendering child rather than a SHM parent, use
`screenshot({windowId, surfaceId:30, coordinateSpace:"buffer"})` with a numeric
surface ID from `windows().subsurfaces`. Explicit surface capture validates
membership in that window's live tree and requires a committed DMA-BUF. It holds
an observation lease and waits up to one second for a fresh commit, copying the
GPU buffer before forwarding that commit. Released producer buffers are never
reimported. The returned image is in memory and excludes every other surface;
its metadata records `surface_id` and `commit_serial`.
Eligible render-buffer commits retain a bounded latest-frame cache in device-local
Vulkan storage. Buffer-mode screenshots can therefore present a completed frame
while the client is idle, without reimporting a producer buffer after release.

Capture leases, active visual subscriptions and explicitly targeted input drive committed `wl_surface.frame`
callbacks locally, so covered windows can render without being raised on the host
desktop. Input grants a 500 ms rendering lease for its target window. Callbacks
already forwarded to the host can complete once during observation; their IDs
remain reserved until the host releases them, and late duplicate completions are
suppressed.

`actAndCapture` starts capture observation before invoking its action and releases
the lease on success or failure. An action that closes the target can return
`surfaceDisappeared: true` with no image and no capture error.
The first capture after a click can show the button repaint while its popup
is still opening. If the popup is absent, use `captureNextFrame` with the
returned image's `commitSerial` as `afterCommitSerial` and check the result.
`waitForCommit` holds a scoped observation lease
while waiting. Targeted input retains capture pixels for its 500 ms render lease,
so capture can follow a quick update without rereading a released producer buffer.
Visual subscriptions drive the frame clock without enabling CPU pixel capture.
`wayland.help` documents helper arguments, raw event fields, coordinate and scroll
units, observation lifetimes, image limits, and the precise color calculations used
by the fixed and programmable visual APIs.

The principal calls are `environment()`, `diagnostics()`, `windows()`,
`waitForWindow()`, `waitForWindowGone()`, `visualInfo()`, `onVisualProgram()`, and `onVisual()`.
`windows()` includes `subsurface_count` and `subsurfaces`: the exact live
`wl_subsurface` descendants of each window root, including nested and unbuffered
children. Each entry reports the role ID, surface ID, parent ID, committed
position, effective synchronization, committed buffer ID/type/dimensions, commit
serial and capture diagnostics. Pending attachments are not reported as committed
buffers. Destroyed roles are excluded. Protocol IDs are local to a client connection.
Window-level `buffer_kind` and `capture_details` describe `render_surface_id` only;
a SHM root does not imply a SHM rendering child. `visualInfo()` also includes
`subsurfaceCount` and `subsurfaces` for the same tree.

`visualInfo({windowId})` reports protocol buffer dimensions, scale/viewport, format,
and DRM affinity, without pixels or a promise of successful import.
Viewport destination dimensions describe Wayland logical coordinates; they do not
identify browser CSS dimensions, zoom or device-pixel ratio. Shader coordinates
and the default input coordinates use committed-buffer pixels.
`waitForCommit()` waits
for serial metadata and returns no image.

### Scripted visual reactions

Define GLSL compute passes and script reactions in JavaScript.

```js
globalThis.watch = await wayland.onVisualProgram({
  windowId,
  passes: [{source: agentWrittenGLSL, dispatch: [groupsX, groupsY, 1]}],
  resultBytes: 16,
  stateBytes: 16,
  scratchBytes: 4096,
  parameters: new Uint8Array(64),
  previousFrame: true,
  feedback: "previousResult",
  sourceColor: {transfer: "srgb", primaries: "bt709", alpha: "opaque"},
  maxFps: 60,
  durationMs: 120000
}, async (buffer, metadata) => {
  const words = new Uint32Array(buffer);
  // Interpret agent-defined bools/coordinates and conditionally generate input.
  globalThis.latestResult = {words: Array.from(words), metadata};
});
return watch.initialState;
```

All resources use descriptor set 0. Bindings 0/1 are readonly `rgba16f image2D`
current/optional previous images in linear BT.2020. Bindings 2–6 are `std430`
storage buffers: readonly previous state, next state, scratch, result, readonly
CPU-authored parameters. Push constants are four consecutive `uint` values:
width, height, processed sequence, history-valid. Atomic boolean flags use `uint`.
The agent supplies dispatch workgroup counts; local dimensions are declared in GLSL.

Scratch and result are zeroed on GPU each processed frame. Separate state is
carried forward before passes; `previousResult` copies the completed result to
GPU state. History refers to processed frames, including frames whose results JS
ignores. Multiple passes execute in order with GPU memory dependencies.

Results are delivered as fresh ArrayBuffers plus commit/timestamp/sequence metadata.
`status()`, `metrics()` and `unsubscribe()` are available. Callback authority
persists between console evaluations. Queue overflow, callback failure/timeout,
expiry and geometry/format/device changes terminate explicitly. Resubscription
starts with zero state and invalid history. Compilation occurs on subscription,
and parameters remain fixed until resubscription.

Limits: 1–8 passes, source ≤256 KiB/pass, result 4–256 bytes, state 4–65,536
bytes, scratch 4–1,048,576 bytes, parameters ≤4096 bytes; buffer sizes are multiples
of four. Frames have at most 8,388,608 pixels. One subscription per window, at most
eight windows; maxFps 1–120, lease 1–600,000 ms. SPIR-V resources, readonly access,
local workgroups and dispatch dimensions are checked before execution. Programs
are trusted agent analysis code: bounded output is not proof of semantic content.

Tracked Wayland color descriptions control GPU normalization, including named and
custom primaries, custom transfer powers, luminance ranges, PQ and HLG. An explicit
`sourceColor` supplies a fallback only for untagged buffers. Transfer names include
`srgb`, `linear`, `pq`, `hlg`, `bt1886`, `gamma22`, and `gamma28`, or Wayland IDs
1–14; primaries include `bt709`, `bt2020`, `display-p3`, and `adobe-rgb`, or Wayland
IDs 1–10. Optional `luminances: [minimum, maximum, referenceWhite]` specifies cd/m².
Alpha can be opaque, straight, or encoded premultiplied (the default); RGBX formats
always have alpha 1. Results identify the actual source description and whether
it was assumed. Color interpretation changes start a new `epoch` with
`historyValid: false` and zero GPU state. Source decoding preserves HDR highlights,
negative extended values and wide gamut in linear BT.2020 RGBA16F without SDR
clamping or tone mapping.

The earlier fixed predicate API remains available:

Configure fixed predicates and handle their events in JavaScript. For example,
this watches an application's status area; it contains no application-specific
controller:

```js
globalThis.statusWatch = await wayland.onVisual({
  windowId,
  rules: [{
    id: "status-lit",
    rect: [100, 100, 100, 100], // x, y, width, height in committed-buffer pixels
    kind: "luminance",
    polarity: "above",
    threshold: 0.8,
    minPixels: 100,
    debounceFrames: 2,
    cooldownFrames: 3
  }],
  maxFps: 60,
  durationMs: 120000
}, async event => {
  // Script the application's reaction here; callbacks run between console calls.
  globalThis.latestStatusEvent = event;
});
return statusWatch.initialState;
```

`luminance` reduces linear BT.2020 RGB (`0.2627002 R + 0.6779981 G + 0.0593017 B`) entirely on
GPU. A rule becomes active when at least `minPixels` meet its threshold. It emits
its initial occupancy, then occupancy transitions. `polarity` is `below` by
default; `above` is also supported. `change` compares maximum absolute RGB-channel
difference against a previous frame retained only on the GPU. Its first frame
establishes history; subsequent sufficiently changed frames emit active pulses.
Neither pixel counts nor samples are returned. Thresholds are finite and nonnegative;
HDR values may exceed 1. Both fixed and programmable observers use the tracked
source color profile or an explicit fallback for untagged buffers.

Events contain `windowId`, optional target `surfaceId`, `ruleId`, `active`, processed `frame`,
`commitSerial`, observation `timestampMs`, `deliveryTimestampMs`, `sequence`,
`sourceColor`, `epoch`, and `historyValid`.
Rule order is stable within a processed commit. Frame debounce and cooldown run
in the embedded compute kernel and count processed frames, not wall time.
`maxFps` limits processing. A busy GPU or running analysis can also cause
commits to be skipped. History compares consecutive processed frames.
Set `requireEveryFrame: true` on either observer to end the subscription
with a gap error on the first skipped pixel commit. An active subscription
can be idle while its producer submits no new pixels.

The handle offers `status()` and `unsubscribe({drain:true})`. Inside its own
callback use `drain:false`. Callback exceptions/timeouts, bounded-queue overflow,
expiry, window destruction, and geometry/format/device changes terminate the
stream explicitly. An overflow reports a gap. `metrics()` remains available
after termination and includes frame admission counts, the age of the last
pixel commit and CPU wall time spent in GPU submission and wait, including
import work.

Budgets: one subscription per window, at most eight windows and sixteen rules
per window. Each rectangle needs width/height at least four and area at least
64 pixels; aggregate area per window is at most 1,048,576 pixels. Rule IDs are
unique strings of at most 64 bytes. `maxFps` is 1–120, `durationMs` is
1–3,600,000; debounce/cooldown are 1–3,600 processed frames.

### Vulkan ownership and readback boundary

Shaderc and its compiler dependencies are statically linked as archives. GLSL
source submitted through the console compiles entirely in memory; filesystem
includes, shader files, SPIR-V uploads and runtime compiler plugins are absent.
The fixed kernel is compiled into an embedded array by the Cargo build script,
using the same pinned, statically linked compiler as the runtime.

Contexts are retained per DRM device (primary/render nodes are canonicalized),
each with its own Vulkan instance,
device, queue, and pipeline. Wayland DMA-BUF `main_device` feedback is matched
against `VkPhysicalDeviceDrmPropertiesEXT`. Feedback is a preferred-device hint,
not proof of the producer's device: imports must succeed on that device; there is
no attempt to assume another GPU can import a compressed buffer. Missing affinity
or failed import terminates observation. No CPU/software fallback exists.

Imports are cached (eight buffers per subscription). The buffer's inode remains
pinned by imported memory and a duplicated FD, preventing reused Wayland buffer
IDs or recycled process FDs from selecting stale images. Producer fences are
exported as sync files and waited on by the Vulkan transfer submission. Explicit
Wayland acquire timeline points are honored before observation. Foreign queue
ownership is acquired and returned. The proxy completes the GPU copy into owned device-local storage before forwarding
the source commit, preventing premature buffer reuse. Programmable normalization
and analysis then run on owned resources in a worker, after forwarding. Busy or
rate-limited observations are skipped before acquisition, with counters exposed
through `metrics()`. Acquisition still adds a measured bounded commit delay.

For continuous observers, frame/history images, raw pixels, scratch and state are never mapped. Only the
agent-declared result (at most 256 bytes) is read back. The other CPU-visible
buffer holds CPU-authored parameters. The fixed predicate path maps a separate
272-byte transition packet. No frame resource becomes CPU-readable through the
observer interface, including on unified-memory hardware.

Explicit screenshots require a windowId and use a separate temporary host output
after copying and releasing the producer on its DRM device. PNG encoding and MCP
presentation stay in memory; source resources are not mapped. This bootstrap
readback does not run for `onVisualProgram`/`onVisual` subscriptions. Screenshot
handles are bounded to 16 images/32 MiB; new captures automatically evict the oldest
handles, so repeated screenshots do not require manual disposal. Each foreground
evaluation remains limited to 16 attached images/32 MiB.
The GPU cache holds at most eight windows and is released when their clients or
windows disappear. Cache copies skip busy devices; a screenshot reports its
retained commit serial, which can precede the latest commit. Observer metrics
measure observer acquisition and processing, not the additional cache copy.

Observers handle all advertised 8-bit, packed 10-bit and FP16 RGB DMA-BUF formats in raw
buffer coordinates. Destination-only viewport scaling and buffer scale are supported in these raw
coordinates. SHM, transformed/cropped content,
synchronized render subsurfaces and scene composition need additional GPU support; unsupported content
fails explicitly. It does not claim to observe host desktop windows that bypass
the proxy.

### Input and background scripts

Use `click`, `doubleClick`, `move`, `drag`, `scroll`, `pressKey`, `pressShortcut`,
`typeText`, `resizeWindow`, and `resetInputState`. Raw `pointerEvent`,
`keyboardEvent`, `touchEvent`, and `inputCapabilities` remain available.
`pressKey({windowId,key:"Space",holdMs:20})` accepts evdev codes, named keys, and
characters; `wayland.keyNames` lists named keys. Character helpers honor the
client's XKB layout. `resizeWindow` sends a size suggestion; confirm the applied
size through window metadata. A delivered input event does not prove that the
application accepted it.

Visual callbacks may schedule input using ordinary JavaScript and timers. Their
subscription authority survives foreground evaluations and is revoked on stop.
Keep callbacks bounded and store summaries in `globalThis` for later
inspection. Callbacks run between evaluations, so a script can react to
events as they arrive.

`onInput({windowId,origin:"human",devices:["pointer"]}, callback)` observes input
between calls with the same handle lifecycle. The `human` origin covers upstream
compositor events, including focus and modifier changes that can follow scripted
input. Filter protocol events by type when recording physical actions. Input
recording and playback remain agent-written JavaScript. Clipboard routing preserves
independent human and model selections. See [clipboard attribution](clipboard-attribution.md).

## D-Bus

Use `wayland.dbus.connect({address})` to open a regular client connection.
Use `wayland.dbus.open({session: true, accessibility: true})` to create
app-scoped endpoints and pass the returned `environment` to the app at launch.
The console can call methods, subscribe to signals, and serve JavaScript
handlers through these connections. Run `return wayland.dbus.help()` for
protocol guides and examples.
