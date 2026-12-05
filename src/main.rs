mod gui_backend;
mod gui_backend_wayland;
mod gui_color;
mod gui_vulkan_dmabuf;
#[allow(dead_code)]
mod gui_wayland_generated {
    include!(concat!(env!("OUT_DIR"), "/gui_wayland_generated.rs"));
}
mod console_runtime;
mod dbus_console;
mod dbus_endpoint;
mod dbus_fd;
mod gui_xkb;
mod input_events;
mod js_console;
mod ssh_transport;
mod ssh_video;
mod ssh_wayland;
mod visual_events;
mod wayland_policy;
mod wayland_protocol_registry;
mod wayland_writer;

// Carry Shaderc's bundled static native library into the final link. Its C API
// is called by shader_compiler.cpp rather than by Rust.
use shaderc_sys as _;

use std::borrow::Cow;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use image::GenericImageView;
use js_console::JsConsole;
use rmcp::ErrorData as McpError;
use rmcp::ServiceExt;
use rmcp::handler::server::ServerHandler;
use rmcp::model::CallToolRequestParams;
use rmcp::model::CallToolResult;
use rmcp::model::Content;
use rmcp::model::JsonObject;
use rmcp::model::ListToolsResult;
use rmcp::model::PaginatedRequestParams;
use rmcp::model::ServerCapabilities;
use rmcp::model::ServerInfo;
use rmcp::model::Tool;
use rmcp::service::RequestContext;
use rmcp::service::RoleServer;
use serde::Deserialize;
use serde_json::json;

#[derive(Clone)]
struct WaylandMcp {
    tools: Arc<Vec<Tool>>,
    artifacts: Arc<ArtifactStore>,
    js_console: JsConsole,
}

pub(crate) struct ArtifactStore {
    directory: PathBuf,
    secure_directory: bool,
    event_log_lock: Mutex<()>,
}

static NEXT_ARTIFACT_STORE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Deserialize)]
struct ConsoleArgs {
    code: String,
}

impl WaylandMcp {
    pub(crate) fn new() -> Self {
        gui_backend::ensure_default_gui_backend_initialized();
        let tools = Arc::new(tool_inventory());
        let artifacts = Arc::new(ArtifactStore::new());
        artifacts.record(
            "server_start",
            json!({
                "pid": std::process::id(),
                "tools": tools.iter().map(|tool| json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.input_schema,
                })).collect::<Vec<_>>()
            }),
        );
        let backend = gui_backend::default_gui_backend();
        let js_console = JsConsole::new(backend.clone(), Arc::clone(&artifacts));
        Self {
            tools,
            artifacts,
            js_console,
        }
    }

    async fn call_console(&self, arguments: serde_json::Value) -> Result<CallToolResult, McpError> {
        let args: ConsoleArgs = parse_args(arguments)?;
        match self.js_console.eval(args.code).await {
            Ok(output) => {
                self.artifacts.record(
                    "console_javascript_evaluated",
                    json!({
                        "value": &output.value,
                        "logs": &output.logs,
                        "image_count": output.images.len(),
                    }),
                );
                let mut image_content = Vec::new();
                let mut image_metadata = Vec::new();
                for image in output.images {
                    if let Some(packet) = image.encoded {
                        image_metadata.push(json!({"color": image.color, "packet": packet}));
                        image_content.push(Content::image(
                            BASE64_STANDARD.encode(image.bytes),
                            ssh_video::MIME,
                        ));
                    } else {
                        let (returned, metadata) = prepare_png_image(image.bytes, image.color);
                        image_metadata.push(metadata);
                        image_content.push(Content::image(
                            BASE64_STANDARD.encode(returned),
                            "image/png",
                        ));
                    }
                }
                let structured = json!({
                    "value": output.value,
                    "logs": output.logs,
                    "images": image_metadata,
                });
                let mut content = vec![Content::text(
                    serde_json::to_string_pretty(&structured)
                        .map_err(|err| McpError::internal_error(err.to_string(), None))?,
                )];
                content.extend(image_content);
                let mut result = CallToolResult::success(content);
                result.structured_content = Some(structured);
                Ok(result)
            }
            Err(err) => Ok(tool_error(err)),
        }
    }
}
pub(crate) fn video_preview_extent(color: &serde_json::Value) -> Option<[u32; 4]> {
    let sizes: [u32; 4] =
        serde_json::from_value(color.get("video_preview_extent")?.clone()).ok()?;
    sizes.iter().all(|&value| value != 0).then_some(sizes)
}

pub(crate) fn prepare_png_image(
    bytes: Vec<u8>,
    color: Option<serde_json::Value>,
) -> (Vec<u8>, serde_json::Value) {
    let buffer_coordinates = color
        .as_ref()
        .and_then(|color| color.get("coordinate_space"))
        .and_then(serde_json::Value::as_str)
        == Some("buffer");
    let preview = if let Some([width, height, preview_width, preview_height]) =
        color.as_ref().and_then(video_preview_extent)
    {
        Some((None, width, height, preview_width, preview_height))
    } else {
        bounded_png_preview(&bytes).map(
            |(preview, width, height, preview_width, preview_height)| {
                (Some(preview), width, height, preview_width, preview_height)
            },
        )
    };
    let (returned, mut metadata) = match preview {
        Some((preview, full_width, full_height, preview_width, preview_height)) => (
            preview.unwrap_or(bytes),
            json!({
                "storage": "memory",
                "full": {"width":full_width, "height":full_height},
                "embedded_preview": {"width":preview_width, "height":preview_height},
                "preview_to_full_scale": {
                    "x": full_width as f64 / preview_width as f64,
                    "y": full_height as f64 / preview_height as f64,
                },
                "coordinate_space": "All Wayland input x/y values use full screenshot pixels. Multiply preview coordinates by preview_to_full_scale.",
            }),
        ),
        None => {
            let dimensions = image::load_from_memory(&bytes)
                .map(|image| (image.width(), image.height()))
                .unwrap_or((0, 0));
            (
                bytes,
                json!({
                    "storage": "memory",
                    "full": {"width":dimensions.0, "height":dimensions.1},
                    "embedded_preview": {"width":dimensions.0, "height":dimensions.1},
                    "preview_to_full_scale": {"x":1.0, "y":1.0},
                    "coordinate_space": "All Wayland input x/y values use full screenshot pixels.",
                }),
            )
        }
    };
    metadata["color"] = color.unwrap_or(serde_json::Value::Null);
    if buffer_coordinates {
        metadata["coordinateSpace"] = json!("buffer");
        metadata["coordinate_space"] = json!(
            "Raw committed-buffer pixels match GLSL image coordinates. Multiply preview coordinates by preview_to_full_scale. Input helpers use window coordinates; keyboard input needs no conversion."
        );
    } else {
        metadata["coordinateSpace"] = json!("window");
    }
    (returned, metadata)
}

impl ArtifactStore {
    pub(crate) fn new() -> Self {
        let configured_directory = std::env::var_os("WAYLAND_MCP_ARTIFACT_DIR");
        let secure_directory = configured_directory.is_none();
        let directory = configured_directory
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let epoch_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|duration| duration.as_millis())
                    .unwrap_or(0);
                let instance = NEXT_ARTIFACT_STORE_ID.fetch_add(1, Ordering::Relaxed);
                std::env::temp_dir().join(format!(
                    "wayland-mcp-artifacts-{}-{epoch_ms}-{instance}",
                    std::process::id(),
                ))
            });
        let store = Self {
            directory,
            secure_directory,
            event_log_lock: Mutex::new(()),
        };
        if let Err(err) = store.ensure_directory() {
            eprintln!(
                "wayland-mcp: failed to create artifact directory {}: {err}",
                store.directory.display()
            );
        }
        store
    }

    fn ensure_directory(&self) -> std::io::Result<()> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        if self.secure_directory {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&self.directory)?;
        #[cfg(unix)]
        if self.secure_directory {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.directory, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }

    pub(crate) fn record(&self, event: &str, data: serde_json::Value) {
        let entry = json!({
            "timestamp_unix_ms": unix_time_ms(),
            "event": event,
            "data": data,
        });
        let path = self.directory.join("events.jsonl");
        let _guard = match self.event_log_lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Err(err) = self.ensure_directory() {
            eprintln!(
                "wayland-mcp: failed to prepare artifact directory {}: {err}",
                self.directory.display()
            );
            return;
        }
        let mut encoded = match serde_json::to_vec(&entry) {
            Ok(encoded) => encoded,
            Err(err) => {
                eprintln!("wayland-mcp: failed to encode event log entry: {err}");
                return;
            }
        };
        encoded.push(b'\n');
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let result = options
            .open(&path)
            .and_then(|mut file| file.write_all(&encoded));
        if let Err(err) = result {
            eprintln!("wayland-mcp: failed to append {}: {err}", path.display());
        }
    }
}

fn unix_time_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

impl ServerHandler for WaylandMcp {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "This server intentionally advertises one persistent graphics tool: gui_console. Evaluate JavaScript with the required code field; variables and globalThis function definitions survive calls. Begin with `return wayland.help`, which documents supported click/drag/scroll/key/shortcut/text/wait helpers and the raw wl_pointer/wl_keyboard event shapes. Use wayland.environment/diagnostics/windows for metadata, screenshot/captureNextFrame for explicit in-memory visual bootstrap, and onVisualProgram/onVisual for continuous GPU analysis with bounded results. Use videoFrame for verified H.265 capture with SSH and startRecording for background .265 files with a required frame limit. Screenshot images are retained only in memory; no image files or paths are created. New captures automatically evict the oldest handles when the 16-image/32 MiB cache fills; manual disposal is optional. Agent GLSL compiles in memory with statically linked Shaderc. A delivered event is not proof the application accepted it. Launch the GUI as a live foreground process session when the caller reaps detached &/nohup jobs. This MCP cannot configure the caller sandbox; native-GPU applications may require caller-granted access to the returned Unix socket and /dev/dri/renderD*. Request the caller's supported permission if launch diagnostics show those resources are blocked; do not silently switch to software rendering. This MCP is for graphics/input diagnostics, not DOM automation."
        )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        self.artifacts.record(
            "tools_listed",
            json!({"tool_names": self.tools.iter().map(|tool| tool.name.as_ref()).collect::<Vec<_>>() }),
        );
        Ok(ListToolsResult {
            tools: (*self.tools).clone(),
            next_cursor: None,
            meta: None,
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let arguments = serde_json::Value::Object(request.arguments.unwrap_or_default());
        self.artifacts.record(
            "tool_called",
            json!({"name": request.name.as_ref(), "arguments": &arguments}),
        );
        if request.name.as_ref() == "gui_console" {
            return self.call_console(arguments).await;
        }
        Err(McpError::invalid_params(
            format!("unknown tool: {}", request.name),
            None,
        ))
    }
}

fn parse_args<T: for<'de> Deserialize<'de>>(value: serde_json::Value) -> Result<T, McpError> {
    serde_json::from_value(value).map_err(|err| McpError::invalid_params(err.to_string(), None))
}

fn bounded_png_preview(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32, u32, u32)> {
    const MAX_PREVIEW_WIDTH: u32 = 1600;
    const MAX_PREVIEW_HEIGHT: u32 = 1000;

    let image = image::load_from_memory(bytes).ok()?;
    let (full_width, full_height) = image.dimensions();
    if full_width <= MAX_PREVIEW_WIDTH && full_height <= MAX_PREVIEW_HEIGHT {
        return None;
    }
    let preview = image.thumbnail(MAX_PREVIEW_WIDTH, MAX_PREVIEW_HEIGHT);
    let (preview_width, preview_height) = preview.dimensions();
    let encoded = gui_backend_wayland::encode_rgba_png(
        preview_width,
        preview_height,
        preview.to_rgba8().as_raw(),
        None,
    )
    .ok()?;
    Some((
        encoded,
        full_width,
        full_height,
        preview_width,
        preview_height,
    ))
}

fn tool_error(message: String) -> CallToolResult {
    CallToolResult::error(vec![Content::text(message)])
}

fn tool_inventory() -> Vec<Tool> {
    vec![tool(
        "gui_console",
        "Persistent JavaScript Wayland graphics console. Pass code; state and globalThis function definitions survive calls. First evaluate `return wayland.help` for the exact API. Supported helpers cover click, drag, scroll, named keys, keymap-aware shortcuts and text, window discovery, and action/commit waits; raw pointerEvent and keyboardEvent calls remain available. Explicit screenshot/captureNextFrame calls require windowId and return disposable in-memory image handles; foreground captures attach images to the MCP response. No image files or paths are created. screenshot({windowId,coordinateSpace:'buffer'}) uses native buffer coordinates for GLSL bootstrap. presentImage/disposeImage manage retained images. onVisualProgram accepts agent-written GLSL compiled in memory with statically linked Shaderc, runs Vulkan on the DMA-BUF-affine DRM device, and passes bounded result buffers to JS callbacks. Continuous current/optional previous frames stay on GPU as FP16 linear BT.2020. videoFrame exposes verified H.265 capture and GPU color controls. startRecording writes a background .265 capture with a required maxFrames limit. onVisual fixed rules also remain available. Shader files/plugins are unsupported. Native GPU apps need caller-granted access to the returned Unix socket and /dev/dri/renderD*; request caller-supported permission if blocked, never silently substitute software rendering.",
        json!({
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "JavaScript evaluated in the persistent console. Use `return wayland.help` first; define persistent helpers with globalThis.name = async function (...) { ... }."
                }
            },
            "required": ["code"],
            "additionalProperties": false
        }),
    )]
}

fn tool(name: &'static str, description: &'static str, schema: serde_json::Value) -> Tool {
    let schema: JsonObject = serde_json::from_value(schema).expect("static tool schema is valid");
    Tool::new(
        Cow::Borrowed(name),
        Cow::Borrowed(description),
        Arc::new(schema),
    )
}

fn stdio() -> (tokio::io::Stdin, tokio::io::Stdout) {
    (tokio::io::stdin(), tokio::io::stdout())
}

struct VulkanInstances;

impl Drop for VulkanInstances {
    fn drop(&mut self) {
        visual_events::cache_vulkan_instances(false);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1).peekable();
    // The remote forwarding worker can outlive every application. Let its
    // Vulkan instances die with the last GPU context that uses them.
    let cache_instances = args
        .peek()
        .is_none_or(|flag| flag != "--ssh-wayland-worker");
    let _instances = cache_instances.then(|| {
        visual_events::cache_vulkan_instances(true);
        VulkanInstances
    });
    run(args)
}

#[tokio::main]
async fn run(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<(), Box<dyn std::error::Error>> {
    match args.next().as_deref() {
        Some(flag) if flag == "--ssh-wayland" => {
            return ssh_wayland::run(args).await.map_err(Into::into);
        }
        Some(flag) if flag == "--ssh-wayland-worker" => {
            return ssh_wayland::worker(args).await.map_err(Into::into);
        }
        Some(flag) if flag == "--ssh" => return ssh_transport::run(args).await.map_err(Into::into),
        Some(flag) if flag == "--ssh-worker" => {
            if let Some(path) = args.next() {
                if args.next().is_some() {
                    return Err("--ssh-worker accepts a single runtime socket".into());
                }
                js_console::use_console_socket(path.into());
            }
            ssh_video::enable_ssh_worker()?;
        }
        Some(flag) => return Err(format!("unknown option {}", flag.to_string_lossy()).into()),
        None => {}
    }
    let filter = if std::env::var_os("WAYLAND_MCP_TRACE").is_some() {
        "error,wayland_mcp_proxy=trace"
    } else {
        "error"
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    let running = WaylandMcp::new().serve(stdio()).await?;
    let result = running.waiting().await;
    if let gui_backend::GuiBackendHandle::Wayland(backend) = gui_backend::default_gui_backend() {
        backend.shutdown().await;
    }
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertises_exactly_one_persistent_console() {
        let tools = tool_inventory();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name.as_ref(), "gui_console");
        assert_eq!(
            tools[0]
                .input_schema
                .get("required")
                .and_then(serde_json::Value::as_array)
                .cloned(),
            Some(vec![json!("code")])
        );
        assert!(
            tools[0]
                .input_schema
                .get("properties")
                .and_then(serde_json::Value::as_object)
                .is_some_and(|properties| !properties.contains_key("action"))
        );
    }

    #[test]
    fn artifact_store_recreates_missing_directory_for_events() {
        let temporary = tempfile::tempdir().expect("create temporary directory");
        let directory = temporary.path().join("artifacts");
        let store = ArtifactStore {
            directory: directory.clone(),
            secure_directory: true,
            event_log_lock: Mutex::new(()),
        };

        store.ensure_directory().expect("initialize artifact store");
        std::fs::remove_dir_all(&directory).expect("remove artifact directory");
        store.record("directory_recreated", json!({"write": "event"}));
        let events = std::fs::read_to_string(directory.join("events.jsonl"))
            .expect("event log should be recreated");
        assert!(events.contains("directory_recreated"));

        assert!(directory.join("events.jsonl").is_file());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&directory)
                .expect("artifact directory metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }
    }
}
