# Build and validation

## Requirements

Build requirements:

- Linux;
- Rust 1.89 or newer, including Cargo and a native linker;
- Python 3.10 or newer (`python3`, or the executable specified by `PYTHON`);
- installed Wayland core and `wayland-protocols` XML files under `/usr/share`;
- libxkbcommon development files providing the `xkbcommon` linker library;
- Vulkan loader development files providing the `vulkan` linker library;
- libva development files with DRM support, libdrm headers, and OpenSSL development files;
- GBM and Zstandard development files providing the `gbm` and `zstd` linker libraries;
- a C++26 compiler (GCC or Clang) and `ar`;
  project C++ is built with `-fno-rtti -fno-exceptions` and strict warnings;
  set `CXX` to select the compiler;
- Shaderc development headers (the `shaderc` package on Arch Linux);
- CMake and a native build tool (Ninja or Make) to build the bundled Shaderc,
  glslang and SPIRV-Tools sources. Python is also used by that build.

Runtime requirements:

- Node.js 26 or newer available as `node` on `PATH`;
- an active Wayland session with `XDG_RUNTIME_DIR` and `WAYLAND_DISPLAY` set;
- a Vulkan 1.1 loader and a compatible graphics driver for DMA-BUF capture;
- the OpenSSH client (`ssh`) on the launcher host for SSH workflows;
- the libva, libva-drm, OpenSSL libcrypto, GBM, and Zstandard shared libraries;
- permission to connect to the compositor socket and, for GPU clients, the
  applicable `/dev/dri/renderD*` device.

Distribution package names vary. Common packages are `libxkbcommon-dev` and
`libvulkan-dev` on Debian-family systems, `libxkbcommon-devel` and
`vulkan-loader-devel` on Fedora, and `libxkbcommon`, `vulkan-headers`, and
`vulkan-loader` on Arch Linux. On Arch, install `shaderc`, `cmake`, and `ninja`
alongside the other build dependencies. Compiler and runtime commands are
resolved on `PATH`. The first build compiles and statically links the compiler
dependencies pinned in `Cargo.lock`.
The project limits Cargo's default build concurrency to two jobs to keep the
native compiler build within a reasonable memory budget.

## Build and test

Cargo.lock is committed, so reproducible local builds should use `--locked`:

```sh
cargo build --locked --release
```

The release executable is `target/release/wayland-mcp`. To run formatting,
linting, unit tests, and a release build together:

```sh
./scripts/validate.sh
```

Cargo runs `scripts/generate_wayland_protocols.py` against the installed XML files
in `/usr/share/wayland` and `/usr/share/wayland-protocols`. Generated Rust lives
only in Cargo's `OUT_DIR` under the build target directory; it is not source and
must not be committed. A fresh build regenerates it automatically. Changes to
the generator or any consumed system XML file trigger regeneration. Missing XML
files fail the build with their paths; install the corresponding Wayland development
and `wayland-protocols` packages. Protocol versions follow the installed packages.

Set `CARGO_TARGET_DIR` to the absolute path of an existing target directory
to reuse cached dependencies when validating a clean copy of the source.

## What tests establish

Tests exist to catch specific regressions. For a new regression test, name the
failure it guards and check that it fails when the defect is present and passes
after the fix. Report a passing check in terms of the behavior it exercises.

Verify a GUI workflow by running it against the real application and observing
the requested outcome through Wayland MCP. For playback, inspect a paused
frame, send Play, and check that the captured video advances. A successful
protocol reply establishes that the call returned. Report the visual outcome
and any failures or gaps in coverage separately.

## Programmable observer validation

`python3 tests/visual_program/console_contract_probe.py` checks cross-VM
ArrayBuffer packing and callback decoding. Run
`python3 scripts/validate-gpu-boundary.py` against the built production binary
to check that failed captures create no image files and the memory-only API is advertised.

Native probes live in `tests/visual_program`. Configure CMake with
`BASELINE_HEADER_DIR` pointing to Cargo's generated `visual_spirv.h` directory
and `SHADERC_ARCHIVE` pointing to Cargo's complete
`target/release/build/shaderc-sys-*/out/lib/libshaderc_combined.a`. Select the
archive from the current build when more than one build directory exists.
Both Cargo and CMake enforce C++26, `-fno-exceptions`, `-fno-rtti`,
`-Wall -Wextra -Wpedantic -Werror -Wold-style-cast` without warning suppressions
for project-owned C++. Cargo respects `CXX`; CMake accepts
`CMAKE_CXX_COMPILER=g++` or `clang++`. Third-party compiler sources use their
upstream build flags; project warning and sanitizer flags do not rebuild or
instrument the bundled compiler archive.
Run native configurations sequentially with `cmake --build ... --parallel 2`
and remove temporary probe artifacts after validation.
For GCC static analysis, configure the CMake build with
`CMAKE_CXX_COMPILER=g++` and `CMAKE_CXX_FLAGS="-fanalyzer"`, then build all targets.
For native sanitizers, configure the CMake build with
`CMAKE_CXX_FLAGS="-fsanitize=address,undefined -fno-omit-frame-pointer"` and run
the compiler, runtime, normalization, and edge probes. Leak detection remains
enabled. A configuration with `-fsanitize=thread -fno-omit-frame-pointer` runs
`concurrency_probe`: compilation/destruction overlaps 200 GPU submissions on
one context.

`runtime_probe --validation` exercises the actual programmable engine with
GPU-generated sources, both state modes, bounded results and invalid-resource
rejections. `runtime_edge_probe --validation` checks zero/partial writes in both
feedback modes, rejection of oversized push blocks, all ten advertised RGB
formats, all fourteen transfer functions, HDR/extended FP16 values, alpha,
color-change history resets and import-cache layout identity.
`normalization_probe --validation` checks channel order, color and
alpha through predicate outputs, with `--wrong-reference` as a negative control.
These probes select DRM device major 226, minor 128 (`/dev/dri/renderD128`)
and leave source frames on the GPU.

`python3 tests/visual_program/live_capture_probe.py` launches the release MCP and
an actual Wayland Vulkan cube. It decodes in-memory screenshots, checks that the
pixels change, then verifies changing program results and fixed motion events.
It also checks that native reads complete during shader compilation and that
ending an evaluation during compilation reclaims the late subscription.
It requires `vkcube`, Pillow and access to the host Wayland/DRM session. This
checks live DMA-BUF acquisition and callback delivery; synthetic GPU numerical
probes separately cover every supported source format and color transfer.
