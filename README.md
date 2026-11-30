# wayland-mcp

`wayland-mcp` is a Linux MCP server that lets an agent observe and control
native Wayland applications. Launch an app through its Wayland proxy to inspect
windows, capture screenshots, send pointer and keyboard input, or run GPU
observers that react to changes as the app renders.

The server exposes one MCP tool, `gui_console`, with a persistent JavaScript
session. It also supports app-scoped D-Bus, background recording, and SSH
workflows for remote applications and desktops.

## Quick start

1. From a Linux Wayland desktop, install the [build and runtime dependencies](docs/build-and-validation.md#requirements), then build from the repository root.

   ```sh
   cargo build --locked --release
   ```

2. Configure your MCP client to launch the executable over stdio. Use the
   absolute path to `target/release/wayland-mcp` and let the server inherit the
   desktop's Wayland environment. Adapt this example to your client.

   ```json
   {
     "mcpServers": {
       "wayland": {
         "command": "/absolute/path/to/wayland-mcp/target/release/wayland-mcp"
       }
     }
   }
   ```

3. In `gui_console`, get the proxy's launch environment.

   ```js
   return await wayland.environment();
   ```

4. In a terminal, launch a native Wayland app with the returned
   `XDG_RUNTIME_DIR` and `WAYLAND_DISPLAY`. For a graphics test app, install
   `vkcube` from Vulkan Tools and replace the placeholders below.

   ```sh
   env -u WAYLAND_SOCKET XDG_RUNTIME_DIR='<returned XDG_RUNTIME_DIR>' \
     WAYLAND_DISPLAY='<returned WAYLAND_DISPLAY>' vkcube --wsi wayland
   ```

5. With the cube running and one proxied window open, capture it from
   `gui_console`.

   ```js
   const window = await wayland.waitForWindow();
   return await wayland.screenshot({windowId: window.window_id});
   ```

## Documentation

| I want to… | Guide |
| --- | --- |
| Configure the server or run Wine, Waydroid, or X11 apps through Xwayland | [Run Wayland clients](docs/running-clients.md) |
| Capture, send input, record video, or script visual and D-Bus reactions | [Console API](docs/console.md) |
| Display a remote app locally or control apps on a remote desktop | [SSH workflows](docs/ssh.md) |
| Check capture and input limitations or clipboard routing | [Limitations](docs/running-clients.md#limitations), [clipboard routing](docs/clipboard-attribution.md) |
| Build the project or run release and GPU checks | [Build and validation](docs/build-and-validation.md) |

Run `return wayland.help` in the console for the API supported by your build.
The proxy tracks applications launched through its socket. GPU capture of
DMA-BUFs requires a compatible driver and access to the render node.

## License

Apache-2.0. See [LICENSE](LICENSE).
