# Clipboard routing

Physical input uses the desktop clipboard. Input sent through the MCP uses a
separate private clipboard, including when it replays a recording of physical
input. Both selections retain their contents when you switch between physical
and scripted input. The private clipboard starts empty.

The latest trusted input to the client and Wayland seat selects the clipboard.
For example, a physical paste uses the desktop selection and a paste sent by
`wayland.pressShortcut()` uses the private selection. Delayed clipboard
requests use the selection active when the app makes the request.

The client receives its first clipboard offer after trusted input or focus.
Physical desktop focus selects the desktop clipboard when there has been
no previous input. Once input has arrived, later focus changes preserve the
selection associated with the last input.

Apps launched through the SSH Wayland socket use the same clipboard selection
as a local app on the same proxy seat. Copy and paste can cross the SSH
connection in either direction. The input origin controls which selection is
available. [Wayland over SSH](ssh.md#wayland-over-ssh)

When input switches between you and the MCP in the same app, the proxy can
save the app's current selection. Each clipboard keeps its contents if the
app releases its previous selection when you copy again.

## JavaScript clipboard access

```js
await wayland.clipboard.write({
  windowId,
  formats: { "text/html": "<p><strong>Ready</strong> for review.</p>",
             "text/plain": "Ready for review." },
});
await wayland.pressShortcut({ windowId, keys: ["CTRL", "v"] });
```

`wayland.clipboard.types({windowId})` lists the current MIME types in the
window's private clipboard. Use `read({windowId, mimeType})` for bytes
or `readText({windowId, mimeType})` for UTF-8. Both return `null` when the
requested format is absent. This works for selections copied by applications
through model input as well as selections published by JS.

`write` replaces the selection with the supplied MIME types. Values can be
strings or `Uint8Array` objects. An empty format map clears the selection.
Console reads and writes are limited to 1 MiB. For a window with multiple
Wayland seats, pass the `seatId` reported by `wayland.inputCapabilities`.
