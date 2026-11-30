use super::{
    PictureTransfer, WaylandWireMessage, estimate_capacity, host, io_error, memfd,
    remember_transfer, wire,
};
use crate::gui_backend_wayland::{
    GeneratedEvent, decode_wayland_event, decode_wayland_header, read_string_arg,
    write_wayland_message_async,
};
use crate::ssh_video::{BridgeEncoding, BridgeFrame};
use std::collections::{HashMap, VecDeque};
use std::os::fd::RawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::net::UnixStream;
use tokio::sync::watch;

const SAMPLE_TIME: Duration = Duration::from_secs(1);
const CAPACITY_LIFETIME: Duration = Duration::from_secs(3);
const WIDTH: u32 = 488;
const HEIGHT: u32 = 128;
const BUFFER_BYTES: u32 = WIDTH * HEIGHT * 4;

#[derive(Default)]
struct VideoStats {
    frames: VecDeque<Frame>,
    transfers: VecDeque<PictureTransfer>,
    last_transfer: Option<Instant>,
    capacity: Option<(Instant, u64)>,
}

struct Frame {
    time: Instant,
    surface: (RawFd, u32),
    extent: (u32, u32),
    bytes: u32,
    depth: u32,
    chroma: u32,
    encoding: BridgeEncoding,
}

impl VideoStats {
    fn expired(&mut self, now: Instant) {
        while self
            .frames
            .front()
            .is_some_and(|frame| now.duration_since(frame.time) >= SAMPLE_TIME)
        {
            self.frames.pop_front();
        }
    }

    fn lines(&mut self, now: Instant) -> Vec<String> {
        self.expired(now);
        let Some(frame) = self
            .frames
            .iter()
            .max_by_key(|frame| u64::from(frame.extent.0) * u64::from(frame.extent.1))
        else {
            return vec!["SSH VIDEO IDLE".into()];
        };
        let fps = self
            .frames
            .iter()
            .filter(|f| f.surface == frame.surface)
            .count();
        let bytes: u64 = self.frames.iter().map(|f| u64::from(f.bytes)).sum();
        let (width, height) = frame.extent;
        let encoding = frame.encoding;
        let cap = encoding
            .max_fps
            .map_or_else(|| "OFF".into(), |fps| fps.to_string());
        let rate = if encoding.target_bitrate > 0 {
            let mode = if encoding.link_adaptive {
                "AUTO VBR"
            } else {
                "VBR"
            };
            format!(
                "{mode} TARGET {:.1} MBPS",
                f64::from(encoding.target_bitrate) / 1_000_000.0,
            )
        } else {
            format!("ICQ QUALITY {}", encoding.quality)
        };
        let capacity = self
            .capacity
            .filter(|&(time, _)| now.duration_since(time) < CAPACITY_LIFETIME)
            .map_or_else(
                || "LINK EST. UNMEASURED".into(),
                |(_, bps)| format!("LINK EST. {:.1} MBPS", bps as f64 / 1_000_000.0),
            );
        vec![
            format!("SSH VIDEO  {width}X{height}  {fps} FPS"),
            format!(
                "HEVC {}-BIT {}:{}:{}  CAP {cap}",
                frame.depth,
                frame.chroma / 100,
                frame.chroma / 10 % 10,
                frame.chroma % 10,
            ),
            rate,
            format!(
                "VIDEO USED {:.1} MBPS  NOMINAL {}",
                bytes as f64 * 8e-6,
                encoding.nominal_fps
            ),
            capacity,
        ]
    }
}

pub(crate) struct Overlay {
    enabled: watch::Sender<bool>,
    stats: Mutex<VideoStats>,
}

impl Overlay {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled: watch::Sender::new(enabled),
            stats: Mutex::new(VideoStats::default()),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        *self.enabled.borrow()
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.send_if_modified(|before| {
            if *before == enabled {
                return false;
            }
            *before = enabled;
            true
        });
    }

    pub(super) fn record(
        &self,
        surface: (RawFd, u32),
        extent: (u32, u32),
        frame: &BridgeFrame,
        transfer: PictureTransfer,
    ) {
        if self.enabled()
            && let Some(encoding) = frame.encoding
            && let Ok(mut stats) = self.stats.lock()
        {
            let now = Instant::now();
            if stats
                .last_transfer
                .is_none_or(|last| now.duration_since(last) >= CAPACITY_LIFETIME)
            {
                stats.transfers.clear();
            }
            stats.last_transfer = Some(now);
            stats.expired(now);
            remember_transfer(&mut stats.transfers, transfer);
            if let Some(capacity) = estimate_capacity(&stats.transfers) {
                stats.capacity = Some((now, capacity));
            }
            stats.frames.push_back(Frame {
                time: now,
                surface,
                extent,
                bytes: transfer.bytes,
                depth: frame.depth,
                chroma: frame.chroma,
                encoding,
            });
        }
    }

    pub(crate) async fn run(&self, display: &Path) {
        let mut enabled = self.enabled.subscribe();
        loop {
            let show = *enabled.borrow_and_update();
            if show {
                tokio::select! {
                    result = paint(display, self) => {
                        if let Err(error) = result {
                            eprintln!("SSH Wayland debug overlay: {error}");
                        }
                    }
                    Ok(()) = enabled.changed() => continue,
                }
            }
            if enabled.changed().await.is_err() {
                return;
            }
        }
    }
}

struct Client {
    stream: UnixStream,
    incoming: Vec<u8>,
}

impl Client {
    async fn next(&mut self) -> Result<Vec<u8>, String> {
        loop {
            if self.incoming.len() >= 8 {
                let size =
                    (u32::from_ne_bytes(self.incoming[4..8].try_into().unwrap()) >> 16) as usize;
                if self.incoming.len() >= size {
                    let header = decode_wayland_header(&self.incoming)?;
                    let message: Vec<_> = self.incoming.drain(..size).collect();
                    if header.object_id == 1 && header.opcode == 0 {
                        let detail = read_string_arg(&message, header.size, &mut 16)
                            .ok()
                            .flatten()
                            .unwrap_or_default();
                        return Err(format!("compositor rejected the debug surface: {detail}"));
                    }
                    return Ok(message);
                }
            }
            if self
                .stream
                .read_buf(&mut self.incoming)
                .await
                .map_err(io_error)?
                == 0
            {
                return Err("compositor closed the debug surface connection".into());
            }
        }
    }

    async fn send(&self, message: WaylandWireMessage) -> Result<(), String> {
        write_wayland_message_async(&self.stream, &message).await
    }

    async fn request(&self, id: u32, opcode: u16, words: &[u32]) -> Result<(), String> {
        self.send(wire(id, opcode, words, Vec::new())).await
    }
}

fn named(id: u32, opcode: u16, args: &[u32], name: &str) -> WaylandWireMessage {
    let mut words = args.to_vec();
    let mut name = name.as_bytes().to_vec();
    words.push(name.len() as u32 + 1);
    name.resize((name.len() + 1).next_multiple_of(4), 0);
    words.extend(
        name.as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(u32::from_ne_bytes),
    );
    wire(id, opcode, &words, Vec::new())
}

const REGISTRY: u32 = 2;
const ROUND_TRIP: u32 = 3;
const COMPOSITOR: u32 = 4;
const SHM: u32 = 5;
const SHELL: u32 = 6;
const SURFACE: u32 = 7;
const REGION: u32 = 8;
const ROLE: u32 = 9;
const TOPLEVEL: u32 = 10;

async fn configure(client: &mut Client) -> Result<bool, String> {
    client.request(1, 1, &[REGISTRY]).await?;
    client.request(1, 0, &[ROUND_TRIP]).await?;
    let mut globals = HashMap::new();
    let interfaces = HashMap::from([(REGISTRY, "wl_registry".into())]);
    loop {
        let bytes = client.next().await?;
        match decode_wayland_header(&bytes)?.object_id {
            ROUND_TRIP => break,
            REGISTRY => {
                if let GeneratedEvent::WlRegistryGlobal {
                    name,
                    interface: Some(interface),
                    ..
                } = decode_wayland_event(&interfaces, &bytes)?.generated_event
                {
                    globals.insert(interface, name);
                }
            }
            _ => {}
        }
    }
    let layer = globals.contains_key("zwlr_layer_shell_v1");
    let shell = if layer {
        "zwlr_layer_shell_v1"
    } else {
        "xdg_wm_base"
    };
    for (interface, id) in [
        ("wl_compositor", COMPOSITOR),
        ("wl_shm", SHM),
        (shell, SHELL),
    ] {
        let name = globals
            .get(interface)
            .ok_or_else(|| format!("compositor lacks {interface}"))?;
        client
            .send(host::bind(REGISTRY, *name, interface, 1, id))
            .await?;
    }
    client.request(COMPOSITOR, 0, &[SURFACE]).await?;
    client.request(COMPOSITOR, 1, &[REGION]).await?;
    // An empty region lets pointer events reach the window behind the overlay.
    client.request(SURFACE, 5, &[REGION]).await?;
    client.request(REGION, 0, &[]).await?;
    if layer {
        client
            .send(named(SHELL, 0, &[ROLE, SURFACE, 0, 3], "wayland-mcp-video"))
            .await?;
        client.request(ROLE, 0, &[WIDTH, HEIGHT]).await?;
        client.request(ROLE, 1, &[1 | 8]).await?; // Top-right anchor.
        client.request(ROLE, 3, &[14, 14, 0, 0]).await?;
    } else {
        client.request(SHELL, 2, &[ROLE, SURFACE]).await?;
        client.request(ROLE, 1, &[TOPLEVEL]).await?;
        client
            .send(named(TOPLEVEL, 2, &[], "SSH video diagnostics"))
            .await?;
        client.request(TOPLEVEL, 7, &[WIDTH, HEIGHT]).await?;
        client.request(TOPLEVEL, 8, &[WIDTH, HEIGHT]).await?;
    }
    client.request(SURFACE, 6, &[]).await?;
    Ok(layer)
}

async fn paint(display: &Path, overlay: &Overlay) -> Result<(), String> {
    let stream = UnixStream::connect(display).await.map_err(io_error)?;
    let mut client = Client {
        stream,
        incoming: Vec::new(),
    };
    let layer = tokio::time::timeout(Duration::from_secs(2), configure(&mut client))
        .await
        .map_err(|_| "debug surface registry timed out")??;
    // The layer-shell role uses one object and the XDG role uses two.
    let pool = if layer { ROLE + 1 } else { TOPLEVEL + 1 };
    let buffers = [pool + 1, pool + 2];
    let file = memfd((2 * BUFFER_BYTES) as usize)?;
    client
        .send(wire(
            SHM,
            0,
            &[pool, 2 * BUFFER_BYTES],
            vec![file.try_clone().map_err(io_error)?.into()],
        ))
        .await?;
    for (slot, id) in buffers.into_iter().enumerate() {
        client
            .request(
                pool,
                0,
                &[id, slot as u32 * BUFFER_BYTES, WIDTH, HEIGHT, 4 * WIDTH, 1],
            )
            .await?;
    }
    client.request(pool, 1, &[]).await?;
    let mut tick = tokio::time::interval(Duration::from_millis(300));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut configured = false;
    let mut busy = [false; 2];
    let mut previous = Vec::new();
    loop {
        tokio::select! {
            message = client.next() => {
                let bytes = message?;
                let header = decode_wayland_header(&bytes)?;
                match (header.object_id, header.opcode) {
                    (ROLE, 0) if bytes.len() >= 12 => {
                        let serial = u32::from_ne_bytes(bytes[8..12].try_into().unwrap());
                        client.request(ROLE, if layer { 6 } else { 4 }, &[serial]).await?;
                        configured = true;
                        previous.clear();
                    }
                    (ROLE, 1) if layer => return Ok(()),
                    (TOPLEVEL, 1) if !layer => return Ok(()),
                    (SHELL, 0) if !layer && bytes.len() == 12 => {
                        let serial = u32::from_ne_bytes(bytes[8..12].try_into().unwrap());
                        client.request(SHELL, 3, &[serial]).await?;
                    }
                    (id, 0) => {
                        if let Some(slot) = buffers.iter().position(|&buffer| buffer == id) {
                            busy[slot] = false;
                        }
                    }
                    _ => {}
                }
            }
            _ = tick.tick(), if configured => {
                let Some(slot) = busy.iter().position(|&used| !used) else {
                    continue;
                };
                let lines = overlay.stats.lock().map_err(io_error)?.lines(Instant::now());
                if lines == previous {
                    continue;
                }
                let pixels = render(&lines);
                file.write_all_at(pixels.as_flattened(), slot as u64 * u64::from(BUFFER_BYTES))
                    .map_err(io_error)?;
                client.request(SURFACE, 1, &[buffers[slot], 0, 0]).await?;
                client.request(SURFACE, 2, &[0, 0, WIDTH, HEIGHT]).await?;
                client.request(SURFACE, 6, &[]).await?;
                if crate::ssh_video::timing_enabled() {
                    eprintln!("SSH debug overlay {}", lines.join(" | "));
                }
                busy[slot] = true;
                previous = lines;
            }
        }
    }
}

fn render(lines: &[String]) -> Vec<[u8; 4]> {
    let mut pixels = vec![0xff_111923_u32.to_ne_bytes(); (WIDTH * HEIGHT) as usize];
    for (line, text) in lines.iter().enumerate() {
        let color = if line == 0 {
            0xff_88e5d0_u32
        } else {
            0xff_e2ecf4_u32
        }
        .to_ne_bytes();
        for (column, letter) in text.bytes().take((WIDTH as usize - 28) / 12).enumerate() {
            let glyph = match letter {
                b'A'..=b'Z' => GLYPHS[(letter - b'A') as usize],
                b'0'..=b'9' => GLYPHS[(letter - b'0') as usize + 26],
                b'-' => [0, 0, 0, 31, 0, 0, 0],
                b'.' => [0, 0, 0, 0, 0, 0, 4],
                b':' => [0, 0, 4, 0, 0, 4, 0],
                _ => [0; 7],
            };
            for (y, row) in glyph.into_iter().enumerate() {
                for x in 0..5 {
                    if row & (16 >> x) != 0 {
                        let start =
                            (14 + line * 22 + y * 2) * WIDTH as usize + 14 + column * 12 + x * 2;
                        pixels[start..start + 2].fill(color);
                        let start = start + WIDTH as usize;
                        pixels[start..start + 2].fill(color);
                    }
                }
            }
        }
    }
    pixels
}

// Five-bit rows for the ASCII letters and digits used by the diagnostics.
const GLYPHS: [[u8; 7]; 36] = [
    [14, 17, 17, 31, 17, 17, 17],
    [30, 17, 17, 30, 17, 17, 30],
    [14, 17, 16, 16, 16, 17, 14],
    [30, 17, 17, 17, 17, 17, 30],
    [31, 16, 16, 30, 16, 16, 31],
    [31, 16, 16, 30, 16, 16, 16],
    [14, 17, 16, 23, 17, 17, 15],
    [17, 17, 17, 31, 17, 17, 17],
    [14, 4, 4, 4, 4, 4, 14],
    [7, 2, 2, 2, 18, 18, 12],
    [17, 18, 20, 24, 20, 18, 17],
    [16, 16, 16, 16, 16, 16, 31],
    [17, 27, 21, 21, 17, 17, 17],
    [17, 25, 21, 19, 17, 17, 17],
    [14, 17, 17, 17, 17, 17, 14],
    [30, 17, 17, 30, 16, 16, 16],
    [14, 17, 17, 17, 21, 18, 13],
    [30, 17, 17, 30, 20, 18, 17],
    [15, 16, 16, 14, 1, 1, 30],
    [31, 4, 4, 4, 4, 4, 4],
    [17, 17, 17, 17, 17, 17, 14],
    [17, 17, 17, 17, 17, 10, 4],
    [17, 17, 17, 21, 21, 27, 17],
    [17, 17, 10, 4, 10, 17, 17],
    [17, 17, 10, 4, 4, 4, 4],
    [31, 1, 2, 4, 8, 16, 31],
    [14, 17, 19, 21, 25, 17, 14],
    [4, 12, 4, 4, 4, 4, 14],
    [14, 17, 1, 2, 4, 8, 31],
    [30, 1, 1, 14, 1, 1, 30],
    [2, 6, 10, 18, 31, 2, 2],
    [31, 16, 16, 30, 1, 1, 30],
    [14, 16, 16, 30, 17, 17, 14],
    [31, 1, 2, 4, 8, 8, 8],
    [14, 17, 17, 14, 17, 17, 14],
    [14, 17, 17, 15, 1, 1, 14],
];

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn overlay_preserves_a_partial_event_across_refreshes() -> Result<(), String> {
        let (stream, mut server) = UnixStream::pair().map_err(io_error)?;
        let mut client = Client {
            stream,
            incoming: Vec::new(),
        };
        let configure = wire(ROLE, 0, &[42, WIDTH, HEIGHT], Vec::new()).bytes;
        server.write_all(&configure[..8]).await.map_err(io_error)?;
        assert!(
            tokio::time::timeout(Duration::from_millis(5), client.next())
                .await
                .is_err()
        );
        server.write_all(&configure[8..]).await.map_err(io_error)?;
        assert_eq!(client.next().await?, configure);
        Ok(())
    }
}
