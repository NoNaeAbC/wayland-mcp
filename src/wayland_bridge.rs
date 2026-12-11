use super::{
    DecodedWaylandArg as Arg, GeneratedArgKind, GeneratedArgSpec, GeneratedDecodedArg,
    GeneratedEvent, WaylandWireMessage, decode_generated_hook_request_by_id, decode_wayland_args,
    decode_wayland_event, decode_wayland_header, find_generated_event_by_opcode,
    find_generated_request_by_opcode, find_generated_request_id_by_opcode,
    read_wayland_wire_message_blocking, rewrite_wire_object_ids, send_wayland_wire_message_to_fd,
};
use crate::gui_color::{ColorDescription, SurfaceColors};
use crate::ssh_video::{
    self, BridgePicture, BridgePixels, BridgePlane, BridgeSource, DisplayPixels, NativeShm,
    VideoSettings,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

#[path = "wayland_bridge_display.rs"]
mod display;
pub(crate) use display::{DisplayBuffer, display_buffer_affinity};
#[path = "wayland_bridge_clipboard.rs"]
mod clipboard;
#[path = "wayland_bridge_buffers.rs"]
mod host;
#[path = "wayland_bridge_overlay.rs"]
pub(crate) mod overlay;
#[path = "wayland_bridge_presentation.rs"]
mod presentation;
#[path = "wayland_bridge_sync.rs"]
mod sync;

const MAX_KEYMAP: usize = 4 * 1024 * 1024;
// SCM_RIGHTS batches can spill across Wayland message boundaries. Apply a
// bound to the pending stream queue rather than to one libwayland send batch.
const MAX_PENDING_FDS: usize = 1024;
const MAX_QUEUED_REQUESTS: usize = 256;
const MAX_POOL: u64 = 512 * 1024 * 1024;
const XR24: u32 = u32::from_le_bytes(*b"XR24");
const AR24: u32 = u32::from_le_bytes(*b"AR24");
const XR30: u32 = u32::from_le_bytes(*b"XR30");
const AR30: u32 = u32::from_le_bytes(*b"AR30");
const XB30: u32 = u32::from_le_bytes(*b"XB30");
const AB30: u32 = u32::from_le_bytes(*b"AB30");
const TF_GAMMA22: u32 = 2;
const TF_SRGB: u32 = 9;
const WIRE_VERSION: &[u8; 15] = b"WMC-WAYLAND-12\0";

fn clock_identity() -> [u8; 44] {
    let mut identity = [0; 44];
    if let (Ok(boot), Ok(namespace)) = (
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id"),
        std::fs::metadata("/proc/self/ns/time"),
    ) && boot.trim().len() == 36
    {
        identity[..36].copy_from_slice(boot.trim().as_bytes());
        identity[36..].copy_from_slice(&namespace.ino().to_le_bytes());
    }
    identity
}

fn display_format(format: u32) -> u32 {
    match format {
        XR30 | XB30 => XR30,
        AR30 | AB30 => AR30,
        _ if ssh_video::has_alpha(format) => AR24,
        _ => XR24,
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum End {
    Application,
    Compositor,
}

enum Payload {
    None,
    Keymap(Vec<u8>),
    Picture(BridgePicture),
    ClipboardFd(u32),
}

struct Packet {
    bytes: Vec<u8>,
    payload: Payload,
}

enum TunnelMessage {
    Wayland(Packet, Option<PictureTransfer>),
    ClockProbe(u64),
    ClockReply([u64; 3]),
    PictureReceived(u32, PictureTransfer),
    ClipboardData(u32, Vec<u8>),
}

#[derive(Clone, Copy)]
struct PictureTransfer {
    bytes: u32,
    nanos: u64,
}

#[derive(Default)]
struct TransportRate {
    samples: VecDeque<PictureTransfer>,
    limit: Option<(u32, Instant)>,
}

const TRANSPORT_WINDOW: usize = 16;

fn estimate_capacity(samples: &VecDeque<PictureTransfer>) -> Option<u64> {
    if samples.len() < TRANSPORT_WINDOW {
        return None;
    }
    // Short transfers and idle-window updates give no reliable capacity data.
    let mut slow = [0; TRANSPORT_WINDOW];
    let mut count = 0;
    for &PictureTransfer { bytes, nanos } in samples {
        if bytes >= 12_000 && nanos >= 12_000_000 {
            slow[count] = u64::from(bytes) * 8_000_000 / (nanos / 1_000);
            count += 1;
        }
    }
    if count < 6 {
        return None;
    }
    let (_, median, _) = slow[..count].select_nth_unstable(count / 2);
    Some(*median)
}

fn remember_transfer(samples: &mut VecDeque<PictureTransfer>, transfer: PictureTransfer) {
    if samples.len() == TRANSPORT_WINDOW {
        samples.pop_front();
    }
    samples.push_back(transfer);
}

impl TransportRate {
    fn received(&mut self, transfer: PictureTransfer, now: Instant) -> Option<u32> {
        remember_transfer(&mut self.samples, transfer);
        let capacity = estimate_capacity(&self.samples)?;
        // VA-API VBR allows peaks at twice the target. Keep that peak
        // within the estimated transport capacity.
        let limit = (capacity / 2_000_000).clamp(2, 80) as u32 * 1_000_000;
        if self.limit.is_some_and(|(previous, changed)| {
            limit >= previous * 3 / 4 || now.duration_since(changed).as_secs() < 2
        }) {
            return None;
        }
        self.limit = Some((limit, now));
        self.samples.clear();
        Some(limit)
    }
}

impl TunnelMessage {
    fn read(stream: &UnixStream) -> Result<TunnelMessage, String> {
        let mut header = [0; 16];
        let mut stream = stream;
        stream.read_exact(&mut header).map_err(io_error)?;
        let length =
            |offset| u32::from_le_bytes(header[offset..offset + 4].try_into().unwrap()) as usize;
        let (wire_len, meta_len, data_len, alpha_len) =
            (length(0), length(4), length(8), length(12));
        if wire_len == 0 && meta_len == 4 && alpha_len == 0 && data_len <= clipboard::MAX_BYTES {
            let mut id = [0; 4];
            stream.read_exact(&mut id).map_err(io_error)?;
            let mut data = vec![0; data_len];
            stream.read_exact(&mut data).map_err(io_error)?;
            return Ok(Self::ClipboardData(u32::from_le_bytes(id), data));
        }
        // A zero Wayland length identifies control messages. They share
        // the tunnel framing but never reach either Wayland connection.
        if wire_len == 0 && data_len == 0 && alpha_len == 0 {
            return match meta_len {
                8 => {
                    let mut probe = [0; 8];
                    stream.read_exact(&mut probe).map_err(io_error)?;
                    Ok(TunnelMessage::ClockProbe(u64::from_le_bytes(probe)))
                }
                16 => {
                    let mut report = [0; 16];
                    stream.read_exact(&mut report).map_err(io_error)?;
                    Ok(Self::PictureReceived(
                        u32::from_le_bytes(report[..4].try_into().unwrap()),
                        PictureTransfer {
                            bytes: u32::from_le_bytes(report[4..8].try_into().unwrap()),
                            nanos: u64::from_le_bytes(report[8..].try_into().unwrap()),
                        },
                    ))
                }
                24 => {
                    let mut reply = [0; 24];
                    stream.read_exact(&mut reply).map_err(io_error)?;
                    let (words, _) = reply.as_chunks::<8>();
                    let words: &[[u8; 8]; 3] = words.try_into().unwrap();
                    Ok(TunnelMessage::ClockReply(words.map(u64::from_le_bytes)))
                }
                _ => Err("invalid SSH Wayland control packet length".into()),
            };
        }
        if !(8..=u16::MAX as usize).contains(&wire_len)
            || (meta_len == 0 && (data_len > MAX_KEYMAP || alpha_len != 0))
            || meta_len > 1024
            || data_len > ssh_video::MAX_ACCESS_UNIT
            || alpha_len > ssh_video::MAX_ACCESS_UNIT
        {
            return Err("invalid SSH Wayland packet length".into());
        }
        let mut bytes = vec![0; wire_len];
        stream.read_exact(&mut bytes).map_err(io_error)?;
        if decode_wayland_header(&bytes)?.size as usize != wire_len {
            return Err("Wayland message length does not match its SSH packet".into());
        }
        let mut meta = vec![0; meta_len];
        stream.read_exact(&mut meta).map_err(io_error)?;
        let mut data = vec![0; data_len];
        let (payload, transfer) = if meta_len == 4 && data_len == 0 && alpha_len == 0 {
            let id = u32::from_le_bytes(meta.as_slice().try_into().unwrap());
            (Payload::ClipboardFd(id), None)
        } else if !meta.is_empty() {
            let mut alpha = vec![0; alpha_len];
            let started = Instant::now();
            stream.read_exact(&mut data).map_err(io_error)?;
            stream.read_exact(&mut alpha).map_err(io_error)?;
            let transfer = PictureTransfer {
                bytes: (data_len + alpha_len) as u32,
                nanos: u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            };
            let picture = BridgePicture {
                frame: serde_json::from_slice(&meta).map_err(io_error)?,
                color: data,
                alpha,
            };
            (Payload::Picture(picture), Some(transfer))
        } else if !data.is_empty() {
            stream.read_exact(&mut data).map_err(io_error)?;
            (Payload::Keymap(data), None)
        } else {
            (Payload::None, None)
        };
        Ok(Self::Wayland(Packet { bytes, payload }, transfer))
    }
}

impl Packet {
    fn write(self, mut stream: &UnixStream) -> Result<(), String> {
        let mut meta = Vec::new();
        let mut alpha = Vec::new();
        let data = match self.payload {
            Payload::None => Vec::new(),
            Payload::Keymap(data) => data,
            Payload::ClipboardFd(id) => {
                meta = id.to_le_bytes().to_vec();
                Vec::new()
            }
            Payload::Picture(picture) => {
                meta = serde_json::to_vec(&picture.frame).map_err(io_error)?;
                alpha = picture.alpha;
                picture.color
            }
        };
        let mut prefix = Vec::with_capacity(16 + self.bytes.len() + meta.len());
        for len in [self.bytes.len(), meta.len(), data.len(), alpha.len()] {
            prefix.extend_from_slice(&(len as u32).to_le_bytes());
        }
        prefix.extend_from_slice(&self.bytes);
        prefix.extend_from_slice(&meta);
        stream.write_all(&prefix).map_err(io_error)?;
        stream.write_all(&data).map_err(io_error)?;
        stream.write_all(&alpha).map_err(io_error)
    }
}

fn write_control(mut stream: &UnixStream, words: &[u64]) -> Result<(), String> {
    let mut packet = [0; 40];
    let len = std::mem::size_of_val(words);
    packet[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    for (field, word) in packet[16..].as_chunks_mut::<8>().0.iter_mut().zip(words) {
        *field = word.to_le_bytes();
    }
    stream.write_all(&packet[..16 + len]).map_err(io_error)
}

fn write_clipboard_data(mut tunnel: &UnixStream, id: u32, bytes: &[u8]) -> Result<(), String> {
    let mut header = [0; 20];
    header[4..8].copy_from_slice(&4u32.to_le_bytes());
    header[8..12].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
    header[16..20].copy_from_slice(&id.to_le_bytes());
    tunnel.write_all(&header).map_err(io_error)?;
    tunnel.write_all(bytes).map_err(io_error)
}

pub(crate) struct Endpoint {
    pub end: End,
    pub promote_shm: bool,
    pub warmup: Option<ssh_video::ConverterWarmup>,
    pub gpu: Option<String>,
    pub video: Arc<std::sync::RwLock<VideoSettings>>,
    pub overlay: Option<Arc<overlay::Overlay>>,
}

struct NativeRelay {
    state: Mutex<State>,
    writer: Mutex<()>,
}

#[derive(Default)]
pub(crate) struct ClientClose(Mutex<Weak<NativeRelay>>);

impl ClientClose {
    pub(crate) fn request(&self, native: &UnixStream) -> Option<bool> {
        let Some(relay) = self.0.lock().ok().and_then(|relay| relay.upgrade()) else {
            return Some(false);
        };
        let _writer = relay.writer.try_lock().ok()?;
        let mut state = relay.state.try_lock().ok()?;
        state.closing_apps = true;
        let mut sent_close = false;
        for (&id, interface) in &state.objects {
            if interface != "xdg_toplevel" {
                continue;
            }
            let close = wire(id, 1, &[], Vec::new());
            let sent = unsafe {
                libc::send(
                    native.as_raw_fd(),
                    close.bytes.as_ptr().cast(),
                    close.bytes.len(),
                    libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
                )
            };
            if sent != close.bytes.len() as isize {
                if sent > 0 {
                    let _ = native.shutdown(Shutdown::Both);
                }
                break;
            }
            sent_close = true;
        }
        Some(sent_close)
    }
}

pub(crate) fn relay(
    native: &UnixStream,
    tunnel: &UnixStream,
    endpoint: &Endpoint,
    close: Option<&ClientClose>,
) -> Result<(), String> {
    let mut peer = tunnel;
    peer.write_all(WIRE_VERSION).map_err(io_error)?;
    let mut version = [0; WIRE_VERSION.len()];
    peer.read_exact(&mut version).map_err(io_error)?;
    if &version != WIRE_VERSION {
        return Err("incompatible SSH Wayland endpoint".into());
    }
    let clock = clock_identity();
    peer.write_all(&clock).map_err(io_error)?;
    let mut peer_clock = [0; 44];
    peer.read_exact(&mut peer_clock).map_err(io_error)?;
    relay_wayland(
        native,
        tunnel,
        endpoint,
        clock != [0; 44] && clock == peer_clock,
        close,
    )
}

fn relay_wayland(
    native: &UnixStream,
    tunnel: &UnixStream,
    endpoint: &Endpoint,
    shared_clock: bool,
    close: Option<&ClientClose>,
) -> Result<(), String> {
    let mut state = State::new(endpoint.end, endpoint.gpu.as_deref());
    state.shared_clock = shared_clock;
    state.promote_shm = endpoint.promote_shm;
    let relay = Arc::new(NativeRelay {
        state: Mutex::new(state),
        writer: Mutex::new(()),
    });
    if let Some(close) = close {
        *close.0.lock().map_err(io_error)? = Arc::downgrade(&relay);
    }
    let state = &relay.state;
    let native_write = &relay.writer;
    let clipboard = clipboard::Transfers::new(tunnel)?;
    std::thread::scope(|scope| {
        let requests = scope.spawn(|| {
            let mut source = SourceRequests::default();
            let result = requests(
                native,
                tunnel,
                endpoint,
                state,
                native_write,
                &clipboard,
                &mut source,
            );
            let _ = native.shutdown(Shutdown::Both);
            let _ = tunnel.shutdown(Shutdown::Both);
            if endpoint.end == End::Application {
                source.release_queued_commits(native, state)?;
            }
            result
        });
        let result = events(native, tunnel, endpoint, state, native_write, &clipboard);
        if let Ok(mut state) = state.lock() {
            state.closed = true;
            state.host.slot_released.notify_all();
            state.presentation.changed.notify_all();
        }
        let _ = native.shutdown(Shutdown::Both);
        let _ = tunnel.shutdown(Shutdown::Both);
        let requests = requests
            .join()
            .map_err(|_| "SSH Wayland request thread panicked")?;
        for error in [requests, result].into_iter().filter_map(Result::err) {
            if !matches!(
                error.as_str(),
                "failed to fill whole buffer"
                    | "backend Wayland stream reached EOF"
                    | "Broken pipe (os error 32)"
                    | "failed to send Wayland wire message with fds: Broken pipe (os error 32)"
                    | "Connection reset by peer (os error 104)"
                    | "failed to receive Wayland wire message with fds: Connection reset by peer (os error 104)"
            ) {
                return Err(error);
            }
        }
        Ok(())
    })
}

fn receive_native(stream: &UnixStream, queue: &mut VecDeque<OwnedFd>) -> Result<Vec<u8>, String> {
    let WaylandWireMessage { bytes, fds } =
        read_wayland_wire_message_blocking(stream, MAX_PENDING_FDS)?;
    queue.extend(fds);
    if queue.len() > MAX_PENDING_FDS {
        return Err("too many pending Wayland descriptors".into());
    }
    Ok(bytes)
}

fn take_fds(queue: &mut VecDeque<OwnedFd>, count: usize) -> Result<Vec<OwnedFd>, String> {
    if queue.len() < count {
        return Err("Wayland message is missing a declared descriptor".into());
    }
    Ok(queue.drain(..count).collect())
}

#[derive(Default)]
struct SourceRequests {
    queued: VecDeque<Vec<u8>>,
    fds: VecDeque<OwnedFd>,
}

impl SourceRequests {
    fn read(&mut self, native: &UnixStream) -> Result<Vec<u8>, String> {
        match self.queued.pop_front() {
            Some(bytes) => Ok(bytes),
            None => receive_native(native, &mut self.fds),
        }
    }

    fn superseded(
        &mut self,
        native: &UnixStream,
        surface: u32,
        latch: u32,
        objects: &HashMap<u32, String>,
    ) -> Result<bool, String> {
        // Read one bounded batch. Its newest picture must reach the encoder
        // even when the application continues to fill the socket.
        if self.queued.is_empty() {
            while self.queued.len() < MAX_QUEUED_REQUESTS
                && self.fds.len() < MAX_PENDING_FDS / 2
                && native_has_complete_request(native)?
            {
                self.queued
                    .push_back(receive_native(native, &mut self.fds)?);
            }
        }
        let mut attached = false;
        let mut picture = false;
        for bytes in &self.queued {
            let header = decode_wayland_header(bytes)?;
            // A later timed update can be held by the compositor, so it
            // cannot replace an earlier picture at its original time.
            // The v1 set_timestamp request is opcode 0 with three u32s.
            // A newly created object can be a timer, but other request
            // shapes on new IDs (such as wl_region.add) are safe to cross.
            if header.opcode == 0
                && header.size == 20
                && matches!(
                    objects.get(&header.object_id).map(String::as_str),
                    None | Some("wp_commit_timer_v1")
                )
            {
                return Ok(false);
            }
            if header.object_id == latch && header.opcode == 0 {
                return Ok(false);
            }
            if header.object_id == surface {
                match header.opcode {
                    0 => return Ok(false),
                    1 if bytes.len() == 20 => {
                        attached = bytes[8..12] != [0; 4];
                        if !attached || bytes[12..20] != [0; 8] {
                            return Ok(false);
                        }
                    }
                    6 if attached => {
                        picture = true;
                        attached = false;
                    }
                    _ => {}
                }
            }
            if picture && header.object_id == latch && header.opcode == 6 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn references_buffer(&self, buffer: u32) -> bool {
        let attachment_header = (20u32 << 16 | 1).to_ne_bytes();
        self.queued.iter().any(|bytes| {
            bytes.len() == 20
                && bytes[4..8] == attachment_header
                && bytes[8..12] == buffer.to_ne_bytes()
        })
    }

    fn release_queued_commits(
        &mut self,
        native: &UnixStream,
        state: &Mutex<State>,
    ) -> Result<(), String> {
        // Linux socket shutdown rejects new requests but leaves received bytes
        // readable. Retire those commits and any requests read ahead for pacing.
        loop {
            let mut bytes = match self.read(native) {
                Err(error)
                    if matches!(
                        error.as_str(),
                        "backend Wayland stream reached EOF" | "EOF inside Wayland message"
                    ) =>
                {
                    return Ok(());
                }
                read => read?,
            };
            let action = state
                .lock()
                .map_err(io_error)?
                .request(&mut bytes, &mut self.fds)?;
            if let Some(sync) = action.commit.and_then(|commit| commit.sync) {
                // These buffers were never read. Wayland permits their release
                // even if the producer's acquire point has yet to signal.
                sync.release()?;
            }
        }
    }
}

fn fd_count(specs: &[super::GeneratedArgSpec]) -> usize {
    specs
        .iter()
        .filter(|arg| arg.kind == GeneratedArgKind::Fd)
        .count()
}

#[derive(Default)]
struct SourceEncoder {
    encoder: ssh_video::BridgeEncoder,
    settings: Option<VideoSettings>,
    extent: Option<(u32, u32, u32, i32, i32)>,
    can_reuse: bool,
}

fn requests(
    native: &UnixStream,
    tunnel: &UnixStream,
    endpoint: &Endpoint,
    state: &Mutex<State>,
    native_write: &Mutex<()>,
    clipboard: &clipboard::Transfers,
    source: &mut SourceRequests,
) -> Result<(), String> {
    let from_app = endpoint.end == End::Application;
    let mut encoders = HashMap::<u32, SourceEncoder>::new();
    let mut last_latch = HashMap::<u32, Instant>::new();
    let mut decoders = HashMap::new();
    loop {
        let (mut packet, transfer) = if from_app {
            (
                Packet {
                    bytes: source.read(native)?,
                    payload: Payload::None,
                },
                None,
            )
        } else {
            match TunnelMessage::read(tunnel)? {
                TunnelMessage::Wayland(packet, transfer) => (packet, transfer),
                TunnelMessage::ClockProbe(sent) => {
                    let received = presentation::monotonic()?;
                    let _writer = clipboard.write_lock()?;
                    write_control(tunnel, &[sent, received, presentation::monotonic()?])?;
                    continue;
                }
                TunnelMessage::ClipboardData(id, data) => {
                    clipboard.deliver(id, data)?;
                    continue;
                }
                _ => return Err("unexpected compositor tunnel control message".into()),
            }
        };
        let (mut action, closing_apps) = {
            let mut state = state.lock().map_err(io_error)?;
            (
                state.request(&mut packet.bytes, &mut source.fds)?,
                state.closing_apps,
            )
        };
        if action.probe_clock {
            let probe = state.lock().map_err(io_error)?.presentation.probe()?;
            if let Some(sent) = probe {
                let _writer = clipboard.write_lock()?;
                write_control(tunnel, &[sent])?;
            }
        }
        if action.translate_deadline {
            let now = presentation::monotonic()?;
            let guard = state.lock().map_err(io_error)?;
            let changed = Arc::clone(&guard.presentation.changed);
            let (guard, _) = changed
                .wait_timeout_while(guard, Duration::from_secs(5), |state| {
                    !state.closed && !state.presentation.deadline_ready(endpoint.end, now)
                })
                .map_err(io_error)?;
            if guard.closed {
                return Err("backend Wayland stream reached EOF".into());
            }
            guard
                .presentation
                .translate_deadline(endpoint.end, now, &mut packet.bytes)?;
        }
        if action.clipboard_receive {
            if from_app {
                let fd = action.fds.pop().ok_or("clipboard receive missing its FD")?;
                let Some(id) = clipboard.destination(fd)? else {
                    continue;
                };
                packet.payload = Payload::ClipboardFd(id);
            } else {
                let Payload::ClipboardFd(id) =
                    std::mem::replace(&mut packet.payload, Payload::None)
                else {
                    return Err("SSH Wayland clipboard receive missing its transfer ID".into());
                };
                let Some(fd) = clipboard.producer(id)? else {
                    continue;
                };
                action.fds.push(fd);
            }
        }
        let mut settings = if from_app && (action.frame_commit.is_some() || action.latch.is_some())
        {
            Some(endpoint.video.read().map_err(io_error)?.clone())
        } else {
            None
        };
        let cap = settings
            .as_ref()
            .and_then(|settings| settings.max_fps)
            .filter(|_| !closing_apps);
        if let Some(surface) = action.retire_video_surface {
            if encoders.remove(&surface).is_some() && encoders.is_empty() {
                ssh_video::release_thread_gpu();
            }
            decoders.remove(&surface);
            last_latch.remove(&surface);
        }
        let mut reused = false;
        let mut skipped = false;
        if let (Some(commit), Some(settings)) = (&action.commit, &mut settings) {
            if settings.rate_control == ssh_video::StreamRateControl::Auto {
                let mut state = state.lock().map_err(io_error)?;
                if let Some((limit, _)) = state.rates.entry(commit.surface).or_default().limit {
                    settings.rate_control = ssh_video::StreamRateControl::TransportVbr(limit);
                }
            }
            let stream = encoders.entry(commit.surface).or_default();
            if commit.unchanged_held_buffer
                && stream.can_reuse
                && stream.settings.as_ref() == Some(settings)
            {
                if ssh_video::timing_enabled() {
                    eprintln!(
                        "SSH reuse surface={} buffer={}",
                        commit.surface, commit.attach.id
                    );
                }
                action.commit = None;
                reused = true;
            } else if commit.sync.is_none()
                && !commit.has_release_callback
                && matches!(commit.attach.buffer.backing, Backing::SourceDma(_))
                && !commit.changed_color
                && commit.attach.x == 0
                && commit.attach.y == 0
                && stream.settings.as_ref() == Some(settings)
                && stream.extent == Some(commit.attach.geometry())
                && let Some(frame) = &action.frame_commit
                && !frame.timed
                && source.superseded(
                    native,
                    commit.surface,
                    frame.latch,
                    &state.lock().map_err(io_error)?.objects,
                )?
            {
                if ssh_video::timing_enabled() {
                    eprintln!("SSH skipped video surface={}", commit.surface);
                }
                stream.can_reuse = false;
                action.commit = None;
                skipped = true;
            }
        }
        if let Some(frame) = &mut action.frame_commit {
            let mut guard = state.lock().map_err(io_error)?;
            action.latch = guard.frame_latch(frame, reused || skipped);
            guard
                .feedback
                .commit(frame.surface, frame.latch, skipped, action.latch.is_some());
            frame.has_buffer &= !skipped && !frame.timed;
        }
        let paced = action.latch.zip(cap);
        if action.forward
            && paced.is_none()
            && let Some(frame) = action.frame_commit.take()
            && let Err(error) =
                finish_frame_commit(native, state, native_write, frame.surface, frame.has_buffer)
        {
            if let Some(sync) = action.commit.and_then(|commit| commit.sync) {
                sync.release()?;
            }
            return Err(error);
        }
        let mut release_after_pacing = None;
        let mut attachment = None;
        if let Some(commit) = action.commit {
            let surface = commit.surface;
            if let Some(settings) = settings {
                let gpu = settings
                    .request
                    .capture_gpu
                    .as_deref()
                    .or(endpoint.gpu.as_deref())
                    .ok_or("no capture render node for SSH Wayland")?;
                let acquire_start = ssh_video::timing_start();
                if let Some(sync) = &commit.sync
                    && let Err(error) = sync.wait()
                {
                    sync.release()?;
                    return Err(error);
                }
                if acquire_start.is_some() {
                    eprintln!(
                        "SSH acquire surface={} acquire_ms={:.3}",
                        commit.surface,
                        ssh_video::timing_ms(acquire_start),
                    );
                }
                let color = commit.color.as_ref().or(settings.source_color.as_ref());
                let implicit_sync = commit.sync.is_none();
                let buffer_id = commit.attach.id;
                let retain_implicit =
                    implicit_sync && matches!(commit.attach.buffer.backing, Backing::SourceDma(_));
                let mut release_source = (!retain_implicit).then_some(move || match commit.sync {
                    Some(sync) => sync.release(),
                    None => {
                        let _writer = native_write.lock().map_err(io_error)?;
                        write_native(native, &wire(buffer_id, 0, &[], Vec::new()).bytes, &[])
                    }
                });
                let stream = encoders.entry(surface).or_default();
                let extent = commit.attach.geometry();
                let mut source_read_complete = false;
                let encoded = commit.attach.buffer.encode(
                    &settings,
                    gpu,
                    color,
                    implicit_sync,
                    &mut stream.encoder,
                    || {
                        source_read_complete = true;
                        if paced.is_none()
                            && let Some(release) = release_source.take()
                        {
                            release()
                        } else {
                            Ok(())
                        }
                    },
                );
                if encoded.is_err()
                    && source_read_complete
                    && let Some(release) = release_source.take()
                {
                    release()?;
                }
                packet.payload = encoded?;
                attachment = Some(
                    wire(
                        surface,
                        1,
                        &[buffer_id, commit.attach.x as u32, commit.attach.y as u32],
                        Vec::new(),
                    )
                    .bytes,
                );
                release_after_pacing = release_source;
                if commit.changed_color && std::env::var_os("WAYLAND_MCP_TRACE").is_some() {
                    let tone_map = settings.request.effective_tone_map(
                        commit.attach.buffer.format,
                        color.is_some_and(ColorDescription::is_hdr),
                    );
                    eprintln!(
                        "SSH Wayland surface {} encoded with {} on {gpu}, tone map {tone_map:?}",
                        commit.surface,
                        color.map_or_else(
                            || serde_json::json!({"source_assumption":"sRGB"}),
                            ColorDescription::source_metadata
                        ),
                    );
                }
                stream.settings = Some(settings);
                stream.extent = Some(extent);
                stream.can_reuse = !commit.has_release_callback;
            } else {
                let Payload::Picture(picture) =
                    std::mem::replace(&mut packet.payload, Payload::None)
                else {
                    return Err("missing H.265 picture for the attached Wayland buffer".into());
                };
                if let Some(PictureTransfer { bytes, nanos }) = transfer {
                    let _writer = clipboard.write_lock()?;
                    let header = u64::from(surface) | (u64::from(bytes) << 32);
                    write_control(tunnel, &[header, nanos])?;
                }
                if let Some(warmup) = &endpoint.warmup {
                    warmup.adopt(picture.decode_gpu());
                }
                let slot_start = ssh_video::timing_start();
                let slot = {
                    let guard = state.lock().map_err(io_error)?;
                    let released = Arc::clone(&guard.host.slot_released);
                    let (mut guard, _) = released
                        .wait_timeout_while(guard, std::time::Duration::from_secs(5), |state| {
                            !state.closed && !state.host.can_commit(commit.attach.id)
                        })
                        .map_err(io_error)?;
                    if guard.closed {
                        return Err("backend Wayland stream reached EOF".into());
                    }
                    guard.display_commit(commit, &mut action.before)?
                };
                slot.publish(
                    &picture,
                    decoders.entry(surface).or_default(),
                    ssh_video::timing_ms(slot_start),
                )?;
                if let (Some(overlay), Some(transfer)) = (&endpoint.overlay, transfer) {
                    overlay.record(
                        (native.as_raw_fd(), surface),
                        (slot.width, slot.height),
                        &picture.frame,
                        transfer,
                    );
                }
            }
        }
        if from_app {
            if action.forward {
                if let Some((latch, max_fps)) = paced
                    && let Some(previous) = last_latch.get(&latch)
                {
                    let interval =
                        Duration::from_nanos(1_000_000_000_u64.div_ceil(u64::from(max_fps.get())));
                    if let Some(remaining) = interval.checked_sub(previous.elapsed()) {
                        if ssh_video::timing_enabled() {
                            eprintln!(
                                "SSH pace latch surface={latch} wait_ms={:.3}",
                                remaining.as_secs_f64() * 1000.0,
                            );
                        }
                        std::thread::sleep(remaining);
                    }
                }
                if let Some(release_source) = release_after_pacing {
                    release_source()?;
                }
                if let Some(frame) = action.frame_commit {
                    // Register the callback before writing the commit, but
                    // only grant early render credit after the pacing wait.
                    finish_frame_commit(
                        native,
                        state,
                        native_write,
                        frame.surface,
                        frame.has_buffer,
                    )?;
                }
                let transfer = match &packet.payload {
                    Payload::Picture(picture) => ssh_video::timing_start()
                        .map(|start| (start, picture.color.len() + picture.alpha.len())),
                    _ => None,
                };
                if let Some(latch) = action.latch {
                    last_latch.insert(latch, Instant::now());
                }
                let _writer = clipboard.write_lock()?;
                if let Some(bytes) = action.direct_attachment {
                    Packet {
                        bytes,
                        payload: Payload::None,
                    }
                    .write(tunnel)?;
                }
                if let Some(bytes) = attachment {
                    Packet {
                        bytes,
                        payload: Payload::None,
                    }
                    .write(tunnel)?;
                }
                packet.write(tunnel)?;
                if let Some((start, bytes)) = transfer {
                    eprintln!(
                        "SSH picture handoff bytes={bytes} write_ms={:.3}",
                        ssh_video::timing_ms(Some(start))
                    );
                }
            }
            if !action.before.is_empty() || action.local_delete.is_some() {
                let _writer = native_write.lock().map_err(io_error)?;
                for message in action.before {
                    write_native(native, &message.bytes, &message.fds)?;
                }
                if let Some(id) = action.local_delete {
                    write_native(native, &wire(1, 1, &[id], Vec::new()).bytes, &[])?;
                }
            }
            release_idle_source_buffers(native, state, native_write, source)?;
        } else {
            let _writer = native_write.lock().map_err(io_error)?;
            if !matches!(packet.payload, Payload::None) {
                return Err("unexpected data in a Wayland request".into());
            }
            for message in action.before {
                write_native(native, &message.bytes, &message.fds)?;
            }
            if action.forward {
                write_native(native, &packet.bytes, &action.fds)?;
            }
        }
    }
}

fn finish_frame_commit(
    native: &UnixStream,
    state: &Mutex<State>,
    native_write: &Mutex<()>,
    surface: u32,
    has_buffer: bool,
) -> Result<(), String> {
    let _writer = native_write.lock().map_err(io_error)?;
    let callbacks =
        state
            .lock()
            .map_err(io_error)?
            .frames
            .commit(surface, has_buffer, Instant::now());
    if !callbacks.is_empty() {
        let now = (presentation::monotonic()? / 1_000_000) as u32;
        for callback in callbacks {
            write_native(native, &wire(callback, 0, &[now], Vec::new()).bytes, &[])?;
        }
    }
    Ok(())
}

fn native_has_requests(native: &UnixStream) -> Result<bool, String> {
    let mut ready = libc::pollfd {
        fd: native.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let result = unsafe { libc::poll(&mut ready, 1, 0) };
        if result >= 0 {
            return Ok(result != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(io_error(error));
        }
    }
}

fn native_has_complete_request(native: &UnixStream) -> Result<bool, String> {
    let fd = native.as_raw_fd();
    let mut available: libc::c_int = 0;
    if unsafe { libc::ioctl(fd, libc::FIONREAD, &mut available) } < 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    let mut header = [0; 8];
    if available < header.len() as libc::c_int {
        return Ok(false);
    }
    loop {
        // Leave SCM_RIGHTS on the stream for the regular reader.
        let peeked = unsafe {
            libc::recv(
                fd,
                header.as_mut_ptr().cast(),
                header.len(),
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if peeked == header.len() as isize {
            let word = u32::from_ne_bytes(header[4..].try_into().unwrap());
            return Ok(available as u32 >= word >> 16);
        }
        if peeked >= 0 {
            return Ok(false);
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(false),
            _ => return Err(io_error(error)),
        }
    }
}

fn release_idle_source_buffers(
    native: &UnixStream,
    state: &Mutex<State>,
    native_write: &Mutex<()>,
    source: &SourceRequests,
) -> Result<(), String> {
    let bytes = {
        let mut state = state.lock().map_err(io_error)?;
        if state.unreleased_dma.is_empty() || native_has_requests(native)? {
            return Ok(());
        }
        // The GPU has finished reading these buffers. Retain any with a
        // queued reattachment, and release the rest even if their decoded
        // copies are still displayed. A single-buffer client can then
        // draw again when it has no further requests queued.
        let State {
            pending,
            committed_dma,
            unreleased_dma,
            ..
        } = &mut *state;
        let mut bytes = Vec::new();
        unreleased_dma.retain(|&buffer| {
            if pending.values().any(
                |attach| matches!(attach, PendingAttachment::Buffer(attach) if attach.id == buffer),
            ) || source.references_buffer(buffer)
            {
                return true;
            }
            bytes.extend(wire(buffer, 0, &[], Vec::new()).bytes);
            false
        });
        committed_dma.retain(|_, buffer| unreleased_dma.contains(buffer));
        bytes
    };
    if bytes.is_empty() {
        return Ok(());
    }
    let _writer = native_write.lock().map_err(io_error)?;
    write_native(native, &bytes, &[])
}

fn events(
    native: &UnixStream,
    tunnel: &UnixStream,
    endpoint: &Endpoint,
    state: &Mutex<State>,
    native_write: &Mutex<()>,
    clipboard: &clipboard::Transfers,
) -> Result<(), String> {
    let from_compositor = endpoint.end == End::Compositor;
    let mut pending_fds = VecDeque::new();
    let mut pending_timing = Vec::<(u32, Vec<u8>)>::new();
    loop {
        let mut packet = if from_compositor {
            Packet {
                bytes: receive_native(native, &mut pending_fds)?,
                payload: Payload::None,
            }
        } else {
            match TunnelMessage::read(tunnel)? {
                TunnelMessage::Wayland(packet, _) => packet,
                TunnelMessage::ClockReply(reply) => {
                    let now = presentation::monotonic()?;
                    state
                        .lock()
                        .map_err(io_error)?
                        .presentation
                        .sample(reply, now)?;
                    continue;
                }
                TunnelMessage::PictureReceived(surface, transfer) => {
                    let mut state = state.lock().map_err(io_error)?;
                    if let Some(rate) = state.rates.get_mut(&surface) {
                        if ssh_video::timing_enabled() {
                            eprintln!(
                                "SSH picture transfer surface={surface} bytes={} read_ms={:.3}",
                                transfer.bytes,
                                transfer.nanos as f64 / 1_000_000.0,
                            );
                        }
                        if let Some(limit) = rate.received(transfer, Instant::now())
                            && ssh_video::timing_enabled()
                        {
                            eprintln!(
                                "SSH transport rate surface={surface} target_bitrate={limit}"
                            );
                        }
                    }
                    continue;
                }
                TunnelMessage::ClipboardData(id, data) => {
                    clipboard.deliver(id, data)?;
                    continue;
                }
                TunnelMessage::ClockProbe(_) => return Err("unexpected clock probe".into()),
            }
        };
        let mut offer_events = Vec::new();
        let mut clock_advertised = false;
        let (event, mut fds, forward, before) = {
            let mut state = state.lock().map_err(io_error)?;
            let (event, fds, mut forward, mut before) =
                state.event(&mut packet.bytes, &mut pending_fds)?;
            if from_compositor
                && forward
                && !state.shared_clock
                && let Some(event) = &event
            {
                match &event.generated_event {
                    GeneratedEvent::WlRegistryGlobal {
                        name,
                        interface: Some(interface),
                        ..
                    } if interface == "wp_commit_timing_manager_v1"
                        && !state
                            .globals
                            .values()
                            .any(|(name, _)| name == "wp_presentation") =>
                    {
                        // Learn the display clock even if the client doesn't
                        // bind wp_presentation. Registry order is arbitrary.
                        pending_timing.push((*name, packet.bytes.clone()));
                        forward = false;
                    }
                    GeneratedEvent::WlRegistryGlobal {
                        interface: Some(interface),
                        ..
                    } if interface == "wp_presentation" => {
                        clock_advertised = true;
                    }
                    GeneratedEvent::WlRegistryGlobalRemove { name } => {
                        let before = pending_timing.len();
                        pending_timing.retain(|(pending, _)| pending != name);
                        forward = pending_timing.len() == before;
                    }
                    _ => {}
                }
            }
            if from_compositor
                && forward
                && let Some(event) = &event
            {
                forward = state.clipboard_offers.event(
                    event,
                    &packet.bytes,
                    &mut before,
                    &mut offer_events,
                )?;
            }
            (event, fds, forward, before)
        };
        if !before.is_empty() {
            let _writer = native_write.lock().map_err(io_error)?;
            for message in before {
                write_native(native, &message.bytes, &message.fds)?;
            }
        }
        if !forward {
            continue;
        }
        match event.as_ref().map(|event| &event.generated_event) {
            Some(GeneratedEvent::WlKeyboardKeymap { size, .. }) => {
                if from_compositor {
                    let fd = fds.pop().ok_or("keyboard keymap fd missing")?;
                    packet.payload = Payload::Keymap(compress_keymap(fd, *size as usize)?);
                } else {
                    let Payload::Keymap(compressed) =
                        std::mem::replace(&mut packet.payload, Payload::None)
                    else {
                        return Err("keyboard keymap data missing".into());
                    };
                    fds.push(decompress_keymap(&compressed, *size as usize)?);
                }
            }
            Some(GeneratedEvent::WlDataSourceSend { .. }) => {
                if from_compositor {
                    let fd = fds.pop().ok_or("clipboard send missing its FD")?;
                    let Some(id) = clipboard.destination(fd)? else {
                        continue;
                    };
                    packet.payload = Payload::ClipboardFd(id);
                } else {
                    let Payload::ClipboardFd(id) =
                        std::mem::replace(&mut packet.payload, Payload::None)
                    else {
                        return Err("SSH Wayland clipboard send missing its transfer ID".into());
                    };
                    let Some(fd) = clipboard.producer(id)? else {
                        continue;
                    };
                    fds.push(fd);
                }
            }
            _ if !fds.is_empty() => return Err("unsupported Wayland event descriptor".into()),
            _ => {}
        }
        if from_compositor {
            let _writer = clipboard.write_lock()?;
            for bytes in offer_events {
                Packet {
                    bytes,
                    payload: Payload::None,
                }
                .write(tunnel)?;
            }
            packet.write(tunnel)?;
            if clock_advertised {
                for (_, bytes) in pending_timing.drain(..) {
                    Packet {
                        bytes,
                        payload: Payload::None,
                    }
                    .write(tunnel)?;
                }
            }
        } else {
            if !matches!(packet.payload, Payload::None) {
                return Err("unexpected data in a Wayland event".into());
            }
            let _writer = native_write.lock().map_err(io_error)?;
            write_native(native, &packet.bytes, &fds)?;
        }
    }
}

struct Pool {
    fd: File,
    size: u64,
    next_offset: u64,
}

struct Commit {
    surface: u32,
    surface_version: u32,
    attach: Attachment,
    color: Option<ColorDescription>,
    changed_color: bool,
    unchanged_held_buffer: bool,
    has_release_callback: bool,
    sync: Option<sync::CommitSync>,
}

struct Attachment {
    id: u32,
    buffer: Arc<Buffer>,
    x: i32,
    y: i32,
}

impl Attachment {
    fn geometry(&self) -> (u32, u32, u32, i32, i32) {
        (
            self.buffer.width,
            self.buffer.height,
            self.buffer.format,
            self.x,
            self.y,
        )
    }
}

enum PendingAttachment {
    Buffer(Attachment),
    Direct { buffer: Option<u32>, bytes: Vec<u8> },
}

#[derive(Default)]
struct LegacyTransfers {
    gamma22: bool,
    srgb: bool,
}

impl LegacyTransfers {
    fn needs_srgb_alias(&self) -> bool {
        self.gamma22 && !self.srgb
    }
}

#[derive(Default)]
struct LegacyColorIdentities {
    next: u32,
    identities: HashMap<(u32, bool), (u32, usize)>,
    objects: HashMap<u32, (u32, bool)>,
}

impl LegacyColorIdentities {
    fn record(&mut self, object: u32, identity: u32, srgb_alias: bool) -> Result<u32, String> {
        let key = (identity, srgb_alias);
        if self.objects.get(&object) == Some(&key) {
            return Ok(self.identities[&key].0);
        }
        self.remove(object);
        self.objects.insert(object, key);
        if let Some((local, references)) = self.identities.get_mut(&key) {
            *references += 1;
            return Ok(*local);
        }
        self.next = self
            .next
            .checked_add(1)
            .ok_or("too many Wayland color identities")?;
        self.identities.insert(key, (self.next, 1));
        Ok(self.next)
    }

    fn remove(&mut self, object: u32) {
        if let Some(key) = self.objects.remove(&object)
            && let Some((_, references)) = self.identities.get_mut(&key)
        {
            *references -= 1;
            if *references == 0 {
                self.identities.remove(&key);
            }
        }
    }
}

struct State {
    end: End,
    gpu: Option<String>,
    promote_shm: bool,
    objects: HashMap<u32, String>,
    versions: HashMap<u32, u32>,
    globals: HashMap<u32, (String, u32)>,
    pools: HashMap<u32, Pool>,
    buffers: HashMap<u32, Arc<Buffer>>,
    single_pixel_buffers: HashSet<u32>,
    clipboard_offers: clipboard::Offers,
    pending: HashMap<u32, PendingAttachment>,
    committed_dma: HashMap<u32, u32>,
    unreleased_dma: HashSet<u32>,
    pending_release_callbacks: HashSet<u32>,
    attached_surfaces: HashSet<u32>,
    dma: display::DmaState,
    host: host::Host,
    colors: SurfaceColors,
    legacy_transfers: HashMap<u32, LegacyTransfers>,
    srgb_alias_creators: HashMap<u32, bool>,
    srgb_alias_descriptions: HashSet<u32>,
    legacy_color_ids: LegacyColorIdentities,
    traced_colors: HashMap<u32, Option<ColorDescription>>,
    sync: sync::SourceSync,
    shared_clock: bool,
    commit_timers: HashMap<u32, u32>,
    timed_surfaces: HashSet<u32>,
    closed: bool,
    closing_apps: bool,
    presentation: presentation::Clock,
    feedback: presentation::Feedback,
    frames: presentation::Frames,
    frame_groups: presentation::PresentationGroups,
    xdg_surfaces: HashMap<u32, u32>,
    rates: HashMap<u32, TransportRate>,
}

struct Request {
    forward: bool,
    clipboard_receive: bool,
    before: Vec<WaylandWireMessage>,
    fds: Vec<OwnedFd>,
    commit: Option<Commit>,
    direct_attachment: Option<Vec<u8>>,
    retire_video_surface: Option<u32>,
    local_delete: Option<u32>,
    probe_clock: bool,
    translate_deadline: bool,
    frame_commit: Option<FrameCommit>,
    latch: Option<u32>,
}

struct FrameCommit {
    surface: u32,
    latch: u32,
    has_buffer: bool,
    updates_buffer: bool,
    timed: bool,
}

impl State {
    fn new(end: End, gpu: Option<&str>) -> Self {
        Self {
            end,
            gpu: gpu.map(str::to_owned),
            promote_shm: false,
            objects: HashMap::from([(1, "wl_display".into())]),
            versions: HashMap::new(),
            globals: HashMap::new(),
            pools: HashMap::new(),
            buffers: HashMap::new(),
            single_pixel_buffers: HashSet::new(),
            clipboard_offers: clipboard::Offers::default(),
            pending: HashMap::new(),
            committed_dma: HashMap::new(),
            unreleased_dma: HashSet::new(),
            pending_release_callbacks: HashSet::new(),
            attached_surfaces: HashSet::new(),
            dma: display::DmaState::default(),
            host: host::Host::default(),
            colors: SurfaceColors::default(),
            legacy_transfers: HashMap::new(),
            srgb_alias_creators: HashMap::new(),
            srgb_alias_descriptions: HashSet::new(),
            legacy_color_ids: LegacyColorIdentities::default(),
            traced_colors: HashMap::new(),
            sync: sync::SourceSync::default(),
            shared_clock: false,
            commit_timers: HashMap::new(),
            timed_surfaces: HashSet::new(),
            closed: false,
            closing_apps: false,
            presentation: presentation::Clock::default(),
            feedback: presentation::Feedback::default(),
            frames: presentation::Frames::default(),
            frame_groups: presentation::PresentationGroups::default(),
            xdg_surfaces: HashMap::new(),
            rates: HashMap::new(),
        }
    }

    fn frame_latch(&mut self, frame: &FrameCommit, reused: bool) -> Option<u32> {
        self.frame_groups
            .commit(frame.surface, frame.updates_buffer && !reused)
    }

    fn replace_dma(&mut self, surface: u32, attachment: Option<u32>) -> Option<u32> {
        match attachment {
            Some(attachment) => {
                self.unreleased_dma.insert(attachment);
                self.committed_dma.insert(surface, attachment)
            }
            None => self.committed_dma.remove(&surface),
        }
    }

    fn request(
        &mut self,
        bytes: &mut [u8],
        pending_fds: &mut VecDeque<OwnedFd>,
    ) -> Result<Request, String> {
        let header = decode_wayland_header(bytes)?;
        let id = header.object_id;
        let interface = self
            .objects
            .get(&id)
            .cloned()
            .ok_or_else(|| format!("unknown Wayland request object {id}"))?;
        let (name, specs) = find_generated_request_by_opcode(&interface, header.opcode)
            .map(|(_, spec)| (spec.name, spec.args))
            .or_else(|| shm_request(&interface, header.opcode))
            .ok_or_else(|| format!("unsupported Wayland request {interface}.{}", header.opcode))?;
        let args = decode_wayland_args(bytes, header.size, specs)?;
        for arg in &args {
            if let Arg::NewId(object) = arg
                && (*object == 0 || *object >= 0xff00_0000 || self.objects.contains_key(object))
            {
                return Err(format!("invalid or live Wayland new_id {object}"));
            }
        }
        let from_app = self.end == End::Application;
        let mut action = Request {
            forward: true,
            clipboard_receive: false,
            before: Vec::new(),
            fds: Vec::new(),
            commit: None,
            direct_attachment: None,
            retire_video_surface: None,
            local_delete: None,
            probe_clock: false,
            translate_deadline: false,
            frame_commit: None,
            latch: None,
        };
        let mut fds = if from_app {
            take_fds(pending_fds, fd_count(specs))?
        } else {
            Vec::new()
        };
        let version = self.versions.get(&id).copied().unwrap_or(1);
        let mut promoted_shm = None;
        let mut bind_presentation_clock = false;

        if from_app
            && (interface.starts_with("wp_color_")
                || interface.starts_with("wp_image_description")
                || matches!(
                    (interface.as_str(), name),
                    ("wl_surface", "commit" | "destroy")
                ))
            && let Some(request_id) = find_generated_request_id_by_opcode(&interface, header.opcode)
        {
            let generated = args
                .iter()
                .map(GeneratedDecodedArg::from_decoded)
                .collect::<Vec<_>>();
            if let Some(request) = decode_generated_hook_request_by_id(request_id, &generated) {
                self.colors.request(id, &request);
            }
        }

        match (interface.as_str(), name, args.as_slice()) {
            ("xdg_wm_base", "get_xdg_surface", [Arg::NewId(xdg), Arg::Object(Some(surface))])
                if from_app =>
            {
                self.xdg_surfaces.insert(*xdg, *surface);
            }
            ("xdg_surface", "get_toplevel", _) if from_app => {
                if let Some(&surface) = self.xdg_surfaces.get(&id) {
                    self.frames.toplevel(surface);
                }
            }
            ("xdg_surface", "destroy", _) if from_app => {
                self.xdg_surfaces.remove(&id);
            }
            ("wl_surface", "frame", [Arg::NewId(callback)]) if from_app => {
                self.frames.request(id, *callback);
            }
            ("wl_surface", "get_release", _) if from_app => {
                self.pending_release_callbacks.insert(id);
            }
            ("wp_presentation", "feedback", [Arg::Object(Some(surface)), Arg::NewId(feedback)]) => {
                action.probe_clock = from_app && !self.shared_clock;
                if from_app {
                    self.feedback.request(*surface, *feedback);
                }
            }
            (
                "wp_commit_timing_manager_v1",
                "get_timer",
                [Arg::NewId(timer), Arg::Object(Some(surface))],
            ) if from_app => {
                self.commit_timers.insert(*timer, *surface);
            }
            ("wp_commit_timer_v1", "set_timestamp", [_, _, Arg::Uint(nanos)]) => {
                // Leave malformed values intact so the compositor reports
                // the protocol error to the requesting client.
                action.translate_deadline = !self.shared_clock && *nanos < 1_000_000_000;
                action.probe_clock = from_app && action.translate_deadline;
                if let Some(surface) = self.commit_timers.get(&id) {
                    self.timed_surfaces.insert(*surface);
                }
            }
            ("wp_commit_timer_v1", "destroy", []) => {
                self.commit_timers.remove(&id);
            }
            (
                "wl_registry",
                "bind",
                [
                    Arg::Uint(name),
                    Arg::String(Some(interface)),
                    Arg::Uint(version),
                    Arg::NewId(object),
                ],
            ) => {
                if !self.globals.get(name).is_some_and(|(advertised, max)| {
                    advertised == interface && *version > 0 && version <= max
                }) {
                    return Err(format!(
                        "Wayland global {interface} {name} version {version} was not advertised"
                    ));
                }
                self.objects.insert(*object, interface.clone());
                self.versions.insert(*object, *version);
                if interface == "wp_commit_timing_manager_v1" && !self.shared_clock {
                    action.probe_clock = from_app;
                    bind_presentation_clock = !from_app && !self.presentation.has_source();
                }
                if from_app && interface == "wp_color_manager_v1" && *version == 1 {
                    self.legacy_transfers
                        .insert(*object, LegacyTransfers::default());
                }
                if from_app && interface == "wp_linux_drm_syncobj_manager_v1" {
                    action.forward = false;
                }
            }
            ("wl_data_device", "start_drag", [Arg::Object(source), ..]) if from_app => {
                // Clipboard selections travel with the upstream compositor.
                // Drag-and-drop remains outside the bridge.
                action.forward = false;
                if let Some(source) = source {
                    if self.objects.get(source).map(String::as_str) != Some("wl_data_source") {
                        return Err("invalid Wayland drag source".into());
                    }
                    action.before.push(WaylandWireMessage {
                        bytes: super::encode_generated_event(
                            *source,
                            &GeneratedEvent::WlDataSourceCancelled,
                        )?,
                        fds: Vec::new(),
                    });
                }
            }
            ("wl_data_offer", "receive", [Arg::String(Some(_)), Arg::Fd]) => {
                if !from_app && !self.clipboard_offers.published(id) {
                    return Err("SSH Wayland clipboard offer has not been selected".into());
                }
                action.clipboard_receive = true;
                action.fds.append(&mut fds);
            }
            ("wl_data_offer", "destroy", []) => {
                self.clipboard_offers.destroy(id);
                self.objects.remove(&id);
                self.versions.remove(&id);
            }
            (
                "wp_linux_drm_syncobj_manager_v1"
                | "wp_linux_drm_syncobj_surface_v1"
                | "wp_linux_drm_syncobj_timeline_v1",
                _,
                _,
            ) if from_app => {
                self.sync
                    .request((&interface, name), id, &args, &mut fds, self.gpu.as_deref())?;
                action.forward = false;
                if name == "destroy" {
                    self.objects.remove(&id);
                    self.versions.remove(&id);
                    action.local_delete = Some(id);
                }
            }
            (
                "wp_color_management_surface_v1",
                "set_image_description" | "unset_image_description",
                _,
            ) if !from_app => {
                // The replacement buffer is already converted to the default
                // SDR surface color space.
                action.forward = false;
            }
            ("wp_color_manager_v1", "create_parametric_creator", [Arg::NewId(creator)])
                if self
                    .legacy_transfers
                    .get(&id)
                    .is_some_and(LegacyTransfers::needs_srgb_alias) =>
            {
                self.srgb_alias_creators.insert(*creator, false);
            }
            ("wp_image_description_creator_params_v1", "set_tf_named", [Arg::Uint(TF_SRGB)])
                if let Some(aliased) = self.srgb_alias_creators.get_mut(&id) =>
            {
                // The source tracker above keeps sRGB for conversion. The compositor
                // validates this description, but never attaches it to the decoded buffer.
                bytes[8..12].copy_from_slice(&TF_GAMMA22.to_ne_bytes());
                *aliased = true;
            }
            ("wp_image_description_creator_params_v1", "create", [Arg::NewId(description)]) => {
                if self.srgb_alias_creators.remove(&id) == Some(true) {
                    self.srgb_alias_descriptions.insert(*description);
                }
            }
            ("wl_shm", "create_pool", [Arg::NewId(pool), Arg::Fd, Arg::Int(size)]) => {
                let size = u64::try_from(*size).map_err(io_error)?;
                if size == 0 || size > MAX_POOL {
                    return Err("wl_shm pool size is out of range".into());
                }
                let (fd, size) = if from_app {
                    (
                        File::from(fds.pop().ok_or("wl_shm pool descriptor missing")?),
                        size,
                    )
                } else {
                    let fd = memfd(4096)?;
                    action.fds.push(fd.try_clone().map_err(io_error)?.into());
                    bytes[12..16].copy_from_slice(&4096i32.to_ne_bytes());
                    (fd, 4096)
                };
                self.pools.insert(
                    *pool,
                    Pool {
                        fd,
                        size,
                        next_offset: 0,
                    },
                );
            }
            ("wl_shm_pool", "resize", [Arg::Int(size)]) => {
                if from_app {
                    let pool = self.pools.get_mut(&id).ok_or("unknown wl_shm pool")?;
                    let size = u64::try_from(*size).map_err(io_error)?;
                    if size < pool.size || size > MAX_POOL {
                        return Err("invalid wl_shm pool resize".into());
                    }
                    pool.size = size;
                } else {
                    action.forward = false;
                }
            }
            (
                "wl_shm_pool",
                "create_buffer",
                [
                    Arg::NewId(buffer),
                    Arg::Int(offset),
                    Arg::Int(width),
                    Arg::Int(height),
                    Arg::Int(stride),
                    Arg::Uint(format),
                ],
            ) => {
                let (width, height) = extent(*width, *height)?;
                let (offset, stride) = (
                    u64::try_from(*offset).map_err(io_error)?,
                    u32::try_from(*stride).map_err(io_error)?,
                );
                let format = match *format {
                    0 => AR24,
                    1 => XR24,
                    _ => return Err("unsupported SSH wl_shm format".into()),
                };
                if stride < width * 4 {
                    return Err("invalid wl_shm stride".into());
                }
                let pool = self.pools.get_mut(&id).ok_or("unknown wl_shm pool")?;
                let backing = if from_app {
                    let bound =
                        offset + u64::from(stride) * u64::from(height - 1) + u64::from(width * 4);
                    if bound > pool.size {
                        return Err("wl_shm buffer exceeds its pool".into());
                    }
                    Backing::Shm(Shm {
                        file: pool.fd.try_clone().map_err(io_error)?,
                        offset,
                        stride,
                    })
                } else if self.promote_shm
                    && self
                        .globals
                        .values()
                        .any(|(name, version)| name == "zwp_linux_dmabuf_v1" && *version >= 2)
                    && let Some(gpu) = self.gpu.as_deref()
                    && let Ok(allocation) = display::DisplayBuffer::new(gpu, width, height, format)
                {
                    action.forward = false;
                    promoted_shm = Some(*buffer);
                    Backing::DisplayDma(allocation, 0)
                } else {
                    let offset = pool.next_offset;
                    let stride = width * 4;
                    pool.next_offset += u64::from(stride) * u64::from(height);
                    if pool.next_offset > MAX_POOL {
                        return Err("reconstructed wl_shm pool is full".into());
                    }
                    if pool.next_offset > pool.size {
                        pool.size = pool.next_offset.next_multiple_of(4096);
                        pool.fd.set_len(pool.size).map_err(io_error)?;
                        action
                            .before
                            .push(wire(id, 2, &[pool.size as u32], Vec::new()));
                    }
                    bytes[12..16].copy_from_slice(&(offset as u32).to_ne_bytes());
                    bytes[24..28].copy_from_slice(&stride.to_ne_bytes());
                    Backing::Shm(Shm {
                        file: pool.fd.try_clone().map_err(io_error)?,
                        offset,
                        stride,
                    })
                };
                self.buffers
                    .insert(*buffer, Buffer::new(width, height, format, backing));
            }
            ("wl_shm_pool", "destroy", _) => {
                self.pools.remove(&id);
            }
            (
                "wp_single_pixel_buffer_manager_v1",
                "create_u32_rgba_buffer",
                [Arg::NewId(buffer), ..],
            ) => {
                self.single_pixel_buffers.insert(*buffer);
            }
            ("wl_buffer", "destroy", _) => {
                self.buffers.remove(&id);
                self.unreleased_dma.remove(&id);
                self.committed_dma.retain(|_, buffer| *buffer != id);
                self.pending.retain(|_, attach| match attach {
                    PendingAttachment::Buffer(attach) => attach.id != id,
                    PendingAttachment::Direct { buffer, .. } => *buffer != Some(id),
                });
            }
            ("wl_surface", "destroy", _) => {
                action.retire_video_surface = Some(id);
                self.frames.destroy(id);
                self.frame_groups.destroy_surface(id);
                self.feedback.destroy_surface(id);
                self.commit_timers.retain(|_, surface| *surface != id);
                self.timed_surfaces.remove(&id);
                self.rates.remove(&id);
                self.pending.remove(&id);
                self.pending_release_callbacks.remove(&id);
                self.attached_surfaces.remove(&id);
                self.replace_dma(id, None);
                self.sync.destroy_surface(id);
                self.traced_colors.remove(&id);
            }
            ("wl_surface", "attach", [Arg::Object(buffer), Arg::Int(x), Arg::Int(y)]) => {
                if let Some(buffer) = buffer
                    && !self.single_pixel_buffers.contains(buffer)
                {
                    let storage = self
                        .buffers
                        .get(buffer)
                        .cloned()
                        .ok_or("unknown attached wl_buffer")?;
                    self.pending.insert(
                        id,
                        PendingAttachment::Buffer(Attachment {
                            id: *buffer,
                            buffer: storage,
                            x: *x,
                            y: *y,
                        }),
                    );
                    // Forward only the final attachment for the commit. A
                    // repeated attachment can keep the displayed copy.
                    action.forward = false;
                } else {
                    // The compositor creates single-pixel buffers from the
                    // RGBA request itself, so no video picture is needed.
                    self.pending.insert(
                        id,
                        PendingAttachment::Direct {
                            buffer: *buffer,
                            bytes: bytes.to_vec(),
                        },
                    );
                    action.forward = !from_app;
                }
            }
            ("wl_surface", "commit", _) => {
                let has_release_callback = self.pending_release_callbacks.remove(&id);
                let (attach, has_single_pixel_buffer) = match self.pending.remove(&id) {
                    Some(PendingAttachment::Buffer(attach)) => (Some(attach), false),
                    Some(PendingAttachment::Direct { buffer, bytes }) => {
                        // Retire video references when the surface switches
                        // to a single-pixel buffer or detaches its buffer.
                        action.retire_video_surface = Some(id);
                        if from_app {
                            action.direct_attachment = Some(bytes);
                            self.replace_dma(id, None);
                        }
                        (None, buffer.is_some())
                    }
                    None => (None, false),
                };
                if from_app {
                    let has_buffer = attach.is_some() || has_single_pixel_buffer;
                    let changes_contents = if has_buffer {
                        self.attached_surfaces.insert(id);
                        true
                    } else {
                        action.direct_attachment.is_some() && self.attached_surfaces.remove(&id)
                    };
                    action.frame_commit = Some(FrameCommit {
                        surface: id,
                        latch: self.frame_groups.latch_for(id),
                        has_buffer,
                        updates_buffer: changes_contents,
                        timed: self.timed_surfaces.remove(&id),
                    });
                }
                let sync = self
                    .sync
                    .commit(id, attach.as_ref().map(|a| a.buffer.as_ref()))?;
                if let Some(attach) = attach {
                    let color = self.colors.get(id).cloned();
                    let changed_color = from_app && self.traced_colors.get(&id) != Some(&color);
                    if changed_color {
                        self.traced_colors.insert(id, color.clone());
                    }
                    let mut unchanged_held_buffer = false;
                    if from_app {
                        if sync.is_none() && matches!(attach.buffer.backing, Backing::SourceDma(_))
                        {
                            unchanged_held_buffer = self.replace_dma(id, Some(attach.id))
                                == Some(attach.id)
                                && attach.x == 0
                                && attach.y == 0
                                && !changed_color
                                && !has_release_callback;
                        } else {
                            self.replace_dma(id, None);
                        }
                    }
                    action.commit = Some(Commit {
                        surface: id,
                        surface_version: version,
                        attach,
                        color,
                        changed_color,
                        unchanged_held_buffer,
                        has_release_callback,
                        sync,
                    });
                }
            }
            (
                "wl_subcompositor",
                "get_subsurface",
                [
                    Arg::NewId(role),
                    Arg::Object(Some(surface)),
                    Arg::Object(Some(parent)),
                ],
            ) if from_app => {
                self.frame_groups.create(*role, *surface, *parent);
            }
            ("wl_subsurface", name @ ("set_sync" | "set_desync"), []) if from_app => {
                action.latch = self.frame_groups.sync(id, name == "set_sync");
            }
            ("wl_subsurface", "destroy", []) if from_app => {
                if let Some(surface) = self.frame_groups.destroy_role(id) {
                    self.attached_surfaces.remove(&surface);
                    self.replace_dma(surface, None);
                }
            }
            ("zwp_linux_dmabuf_v1" | "zwp_linux_buffer_params_v1", _, _) => {
                let mut dma = std::mem::take(&mut self.dma);
                dma.request(
                    self,
                    (&interface, name),
                    &args,
                    bytes,
                    &mut fds,
                    &mut action,
                )?;
                self.dma = dma;
            }
            _ => {}
        }
        if !fds.is_empty() {
            return Err(format!(
                "unsupported Wayland descriptor in {interface}.{name}"
            ));
        }

        for (spec, arg) in specs.iter().zip(&args) {
            if let (Some(interface), Arg::NewId(object)) = (spec.interface, arg) {
                self.objects.insert(*object, interface.into());
                self.versions.insert(*object, version);
            }
        }
        if !from_app {
            for request in &mut action.before {
                rewrite_wire_object_ids(&mut request.bytes, &[], false, |id, _| {
                    self.host.wire_id(id)
                })?;
            }
            if bind_presentation_clock {
                self.host
                    .bind_presentation_clock(&self.globals, &mut action.before)?;
            }
            if action.forward {
                rewrite_wire_object_ids(bytes, specs, false, |id, new| {
                    if new {
                        self.host.register(id)
                    } else {
                        self.host.wire_id(id)
                    }
                })?;
            }
            if let Some(id) = promoted_shm {
                self.host.register_display_dma(
                    id,
                    &self.buffers[&id],
                    &self.globals,
                    &mut action.before,
                )?;
            }
            if interface == "wl_display" && name == "get_registry" {
                let [Arg::NewId(registry)] = args.as_slice() else {
                    return Err("invalid get_registry".into());
                };
                self.host.set_registry(self.host.wire_id(*registry)?);
            }
            if interface == "wl_buffer" && name == "destroy" {
                self.host.destroy_buffer(id, &mut action.before);
            }
        }
        Ok(action)
    }

    fn display_commit(
        &mut self,
        commit: Commit,
        before: &mut Vec<WaylandWireMessage>,
    ) -> Result<Arc<Buffer>, String> {
        let surface = self.host.wire_id(commit.surface)?;
        let slot = self
            .host
            .commit(&commit.attach, &self.globals, self.gpu.as_deref(), before)?;
        before.push(wire(
            surface,
            1,
            &[slot.wire_id, commit.attach.x as u32, commit.attach.y as u32],
            Vec::new(),
        ));
        before.push(full_damage(surface, commit.surface_version, &slot.storage));
        Ok(Arc::clone(&slot.storage))
    }

    fn event(
        &mut self,
        bytes: &mut [u8],
        pending_fds: &mut VecDeque<OwnedFd>,
    ) -> Result<EventAction, String> {
        let mut header = decode_wayland_header(bytes)?;
        if self.end == End::Compositor {
            if self.host.is_presentation_clock(header.object_id) {
                if header.opcode != 0 || header.size != 12 {
                    return Err("invalid private presentation clock event".into());
                }
                self.presentation
                    .set_source(libc::clockid_t::from_ne_bytes(
                        bytes[8..12].try_into().unwrap(),
                    ))?;
                return Ok((None, Vec::new(), false, Vec::new()));
            }
            if !self.host.route_event(
                bytes,
                header.object_id,
                header.opcode,
                &self.objects,
                &self.single_pixel_buffers,
            )? {
                return Ok((None, Vec::new(), false, Vec::new()));
            }
            header = decode_wayland_header(bytes)?;
        }
        let interface = self
            .objects
            .get(&header.object_id)
            .ok_or_else(|| format!("unknown Wayland event object {}", header.object_id))?;
        if interface == "wl_shm" && header.opcode == 0 && header.size == 12 {
            return Ok((
                None,
                Vec::new(),
                matches!(u32::from_ne_bytes(bytes[8..12].try_into().unwrap()), 0 | 1),
                Vec::new(),
            ));
        }
        let (_, spec) = find_generated_event_by_opcode(interface, header.opcode)
            .ok_or_else(|| format!("unsupported Wayland event {interface}.{}", header.opcode))?;
        let mut fds = if self.end == End::Compositor {
            take_fds(pending_fds, fd_count(spec.args))?
        } else {
            Vec::new()
        };
        let event = decode_wayland_event(&self.objects, bytes)?;
        let mut forward = true;
        let mut before = Vec::new();
        match &event.generated_event {
            GeneratedEvent::WlRegistryGlobal {
                name,
                interface: Some(interface),
                version,
            } => {
                let policy = crate::wayland_policy::global(interface);
                forward = policy.exposure != crate::wayland_policy::Exposure::Deny;
                if forward {
                    let max = match interface.as_str() {
                        "wl_shm" => 1,
                        // Version 7 adds per-commit release callbacks. The
                        // bridge currently translates wl_buffer.release.
                        "wl_compositor" => 6,
                        "zwp_linux_dmabuf_v1" => 5,
                        "wp_presentation" => policy
                            .max_version
                            .min(super::generated_interface_version(interface)),
                        _ => policy.max_version,
                    };
                    let version = (*version).min(max);
                    self.globals.insert(*name, (interface.clone(), version));
                    let version_pos = bytes.len() - 4;
                    bytes[version_pos..].copy_from_slice(&version.to_ne_bytes());
                }
            }
            GeneratedEvent::WlRegistryGlobalRemove { name } => {
                forward = self.globals.remove(name).is_some();
            }
            GeneratedEvent::WpColorManagerV1SupportedFeature { feature: 0 } => {
                // ICC profiles require an additional descriptor path and a
                // color transform the bridge does not implement.
                forward = false;
            }
            GeneratedEvent::WpColorManagerV1SupportedTfNamed { tf } => {
                if let Some(transfers) = self.legacy_transfers.get_mut(&header.object_id) {
                    transfers.gamma22 |= *tf == TF_GAMMA22;
                    transfers.srgb |= *tf == TF_SRGB;
                }
            }
            GeneratedEvent::WpColorManagerV1Done => {
                if self
                    .legacy_transfers
                    .get(&header.object_id)
                    .is_some_and(LegacyTransfers::needs_srgb_alias)
                {
                    before.push(WaylandWireMessage {
                        bytes: super::encode_generated_event(
                            header.object_id,
                            &GeneratedEvent::WpColorManagerV1SupportedTfNamed { tf: TF_SRGB },
                        )?,
                        fds: Vec::new(),
                    });
                }
            }
            GeneratedEvent::WpImageDescriptionV1Ready { identity }
            | GeneratedEvent::WpColorManagementSurfaceFeedbackV1PreferredChanged { identity }
                if self.end == End::Application =>
            {
                // A compositor may deduplicate the gamma 2.2 placeholder with another
                // description. The client must still distinguish the real transfer curves.
                let aliased = self.srgb_alias_descriptions.contains(&header.object_id);
                let local = self
                    .legacy_color_ids
                    .record(header.object_id, *identity, aliased)?;
                bytes[8..12].copy_from_slice(&local.to_ne_bytes());
            }
            GeneratedEvent::WpPresentationClockId { clk_id } if self.end == End::Compositor => {
                self.presentation.set_source(*clk_id as libc::clockid_t)?;
                if !self.shared_clock {
                    bytes[8..12].copy_from_slice(&(libc::CLOCK_MONOTONIC as u32).to_ne_bytes());
                }
            }
            GeneratedEvent::WpPresentationFeedbackSyncOutput { .. }
                if self.feedback.discarded(header.object_id) =>
            {
                forward = false;
            }
            GeneratedEvent::WpPresentationFeedbackPresented { .. }
                if self.feedback.finish(header.object_id) =>
            {
                forward = false;
                before.push(wire(header.object_id, 2, &[], Vec::new()));
            }
            GeneratedEvent::WpPresentationFeedbackDiscarded => {
                self.feedback.finish(header.object_id);
            }
            GeneratedEvent::WpPresentationFeedbackPresented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                flags,
                ..
            } => {
                let seconds = u64::from(*tv_sec_hi) << 32 | u64::from(*tv_sec_lo);
                if self.end == End::Compositor && ssh_video::timing_enabled() {
                    eprintln!("SSH presented seconds={seconds} nanos={tv_nsec}");
                }
                self.presentation.presented(
                    self.end,
                    self.shared_clock,
                    bytes,
                    seconds,
                    *tv_nsec,
                    *flags,
                )?;
            }
            GeneratedEvent::WlCallbackDone { .. } if self.end == End::Application => {
                if let Some((sent_early, ready)) =
                    self.frames.finish(header.object_id, Some(Instant::now()))
                {
                    forward = !sent_early;
                    if (forward && !self.shared_clock) || !ready.is_empty() {
                        let now = (presentation::monotonic()? / 1_000_000) as u32;
                        if forward {
                            bytes[8..12].copy_from_slice(&now.to_ne_bytes());
                        }
                        before.extend(
                            ready
                                .into_iter()
                                .map(|callback| wire(callback, 0, &[now], Vec::new())),
                        );
                    }
                }
            }
            GeneratedEvent::WlDisplayDeleteId { id } => {
                self.frames.finish(*id, None);
                self.feedback.finish(*id);
                self.objects.remove(id);
                self.versions.remove(id);
                self.single_pixel_buffers.remove(id);
                self.legacy_transfers.remove(id);
                self.srgb_alias_creators.remove(id);
                self.srgb_alias_descriptions.remove(id);
                self.legacy_color_ids.remove(*id);
                self.dma.delete_id(*id);
            }
            _ => {
                let mut dma = std::mem::take(&mut self.dma);
                forward = dma.event(self, &event, &mut fds, &mut before)?;
                self.dma = dma;
            }
        }
        super::apply_object_interfaces_from_event(&mut self.objects, &event);
        Ok((Some(event), fds, forward, before))
    }
}

type EventAction = (
    Option<super::DecodedWaylandEvent>,
    Vec<OwnedFd>,
    bool,
    Vec<WaylandWireMessage>,
);

const fn arg(kind: GeneratedArgKind, interface: Option<&'static str>) -> GeneratedArgSpec {
    GeneratedArgSpec {
        name: "",
        kind,
        interface,
        allow_null: false,
    }
}

fn shm_request(
    interface: &str,
    opcode: u16,
) -> Option<(&'static str, &'static [GeneratedArgSpec])> {
    use GeneratedArgKind::*;
    const CREATE_POOL: &[GeneratedArgSpec] = &[
        arg(NewId, Some("wl_shm_pool")),
        arg(Fd, None),
        arg(Int, None),
    ];
    const CREATE_BUFFER: &[GeneratedArgSpec] = &[
        arg(NewId, Some("wl_buffer")),
        arg(Int, None),
        arg(Int, None),
        arg(Int, None),
        arg(Int, None),
        arg(Uint, None),
    ];
    const RESIZE: &[GeneratedArgSpec] = &[arg(Int, None)];
    match (interface, opcode) {
        ("wl_shm", 0) => Some(("create_pool", CREATE_POOL)),
        ("wl_shm_pool", 0) => Some(("create_buffer", CREATE_BUFFER)),
        ("wl_shm_pool", 1) => Some(("destroy", &[])),
        ("wl_shm_pool", 2) => Some(("resize", RESIZE)),
        _ => None,
    }
}

fn extent(width: i32, height: i32) -> Result<(u32, u32), String> {
    if !(1..=4096).contains(&width)
        || !(1..=4096).contains(&height)
        || (width as u32).max(160).next_multiple_of(64) as u64
            * (height as u32).max(128).next_multiple_of(64) as u64
            > ssh_video::MAX_CODED_PIXELS
    {
        return Err("SSH Wayland buffer dimensions are out of range".into());
    }
    Ok((width as u32, height as u32))
}

struct Shm {
    file: File,
    offset: u64,
    stride: u32,
}

enum Backing {
    Shm(Shm),
    SourceDma(Vec<display::Plane>),
    DisplayDma(display::DisplayBuffer, u32),
}

struct Buffer {
    width: u32,
    height: u32,
    format: u32,
    backing: Backing,
}

impl Buffer {
    fn new(width: u32, height: u32, format: u32, backing: Backing) -> Arc<Self> {
        Arc::new(Self {
            width,
            height,
            format,
            backing,
        })
    }

    fn encode(
        &self,
        settings: &VideoSettings,
        gpu: &str,
        color: Option<&ColorDescription>,
        implicit_sync: bool,
        encoder: &mut ssh_video::BridgeEncoder,
        release_source: impl FnOnce() -> Result<(), String>,
    ) -> Result<Payload, String> {
        let plane;
        let mut producer_gpu = None;
        let source = match &self.backing {
            Backing::Shm(shm) => BridgePixels::Shm {
                fd: shm.file.as_fd(),
                stride: shm.stride,
                offset: shm.offset,
            },
            Backing::SourceDma(source) => {
                let [source] = source.as_slice() else {
                    return Err("expected a single-plane RGB DMA-BUF".into());
                };
                producer_gpu = source.gpu.as_deref();
                plane = BridgePlane {
                    fd: source.fd.as_raw_fd(),
                    stride: source.stride,
                    offset: source.offset,
                    modifier: source.modifier,
                };
                BridgePixels::Dmabuf(&plane)
            }
            Backing::DisplayDma(..) => return Err("invalid SSH Wayland source buffer".into()),
        };
        Ok(Payload::Picture(ssh_video::encode_bridge(
            settings,
            gpu,
            BridgeSource {
                extent: (self.width, self.height),
                format: self.format,
                pixels: source,
                producer_gpu,
                color,
                implicit_sync,
            },
            encoder,
            release_source,
        )?))
    }

    fn publish(
        &self,
        picture: &BridgePicture,
        decoder: &mut ssh_video::BridgeDecoder,
        slot_ms: f64,
    ) -> Result<(), String> {
        if picture.has_alpha() && !ssh_video::has_alpha(self.format) {
            return Err("unexpected alpha picture for an opaque Wayland buffer".into());
        }
        let decode_start = ssh_video::timing_start();
        let extent = (self.width, self.height);
        let fourcc = display_format(self.format);
        match &self.backing {
            Backing::Shm(shm) => decoder.decode(
                picture,
                extent,
                fourcc,
                DisplayPixels::Shm(&NativeShm {
                    fd: shm.file.as_raw_fd(),
                    stride: shm.stride,
                    offset: shm.offset,
                }),
            ),
            Backing::DisplayDma(buffer, _) => decoder.decode(
                picture,
                extent,
                fourcc,
                DisplayPixels::Dmabuf(&buffer.plane()),
            ),
            Backing::SourceDma(_) => Err("invalid SSH Wayland destination buffer".into()),
        }?;
        if decode_start.is_some() {
            eprintln!(
                "SSH display {}x{} slot_ms={slot_ms:.3} decode_ms={:.3}",
                self.width,
                self.height,
                ssh_video::timing_ms(decode_start)
            );
        }
        Ok(())
    }
}

fn full_damage(surface: u32, version: u32, buffer: &Buffer) -> WaylandWireMessage {
    if version >= 4 {
        wire(surface, 9, &[0, 0, buffer.width, buffer.height], Vec::new())
    } else {
        wire(
            surface,
            2,
            &[
                (-0x4000_0000i32) as u32,
                (-0x4000_0000i32) as u32,
                i32::MAX as u32,
                i32::MAX as u32,
            ],
            Vec::new(),
        )
    }
}

fn wire(id: u32, opcode: u16, words: &[u32], fds: Vec<OwnedFd>) -> WaylandWireMessage {
    let mut bytes = Vec::with_capacity(8 + words.len() * 4);
    bytes.extend_from_slice(&id.to_ne_bytes());
    bytes.extend_from_slice(
        &(((8 + words.len() as u32 * 4) << 16) | u32::from(opcode)).to_ne_bytes(),
    );
    for word in words {
        bytes.extend_from_slice(&word.to_ne_bytes());
    }
    WaylandWireMessage { bytes, fds }
}

fn write_native(native: &UnixStream, bytes: &[u8], fds: &[OwnedFd]) -> Result<(), String> {
    send_wayland_wire_message_to_fd(native.as_raw_fd(), bytes, fds)
}

fn memfd(size: usize) -> Result<File, String> {
    let fd = unsafe {
        libc::memfd_create(
            c"wayland-mcp".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    let file = unsafe { File::from_raw_fd(fd) };
    file.set_len(size as u64).map_err(io_error)?;
    if unsafe {
        libc::fcntl(
            fd,
            libc::F_ADD_SEALS,
            libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL,
        )
    } < 0
    {
        return Err(io_error(io::Error::last_os_error()));
    }
    Ok(file)
}

fn io_error(error: impl std::fmt::Display) -> String {
    error.to_string()
}

#[link(name = "zstd")]
unsafe extern "C" {
    fn ZSTD_compressBound(src_size: usize) -> usize;
    fn ZSTD_compress(
        dst: *mut u8,
        dst_capacity: usize,
        src: *const u8,
        src_size: usize,
        level: i32,
    ) -> usize;
    fn ZSTD_decompress(
        dst: *mut u8,
        dst_capacity: usize,
        src: *const u8,
        compressed_size: usize,
    ) -> usize;
    fn ZSTD_isError(code: usize) -> u32;
}

fn compress_keymap(fd: OwnedFd, size: usize) -> Result<Vec<u8>, String> {
    if size > MAX_KEYMAP {
        return Err("Wayland keymap exceeds bridge limit".into());
    }
    let mut raw = vec![0; size];
    File::from(fd)
        .read_exact_at(&mut raw, 0)
        .map_err(io_error)?;
    let mut compressed = vec![0; unsafe { ZSTD_compressBound(size) }];
    let len = unsafe {
        ZSTD_compress(
            compressed.as_mut_ptr(),
            compressed.len(),
            raw.as_ptr(),
            raw.len(),
            1,
        )
    };
    if unsafe { ZSTD_isError(len) } != 0 || len > MAX_KEYMAP {
        return Err("Wayland keymap compression failed".into());
    }
    compressed.truncate(len);
    Ok(compressed)
}

fn decompress_keymap(compressed: &[u8], size: usize) -> Result<OwnedFd, String> {
    if size > MAX_KEYMAP {
        return Err("Wayland keymap exceeds bridge limit".into());
    }
    let mut raw = vec![0; size];
    let len = unsafe {
        ZSTD_decompress(
            raw.as_mut_ptr(),
            size,
            compressed.as_ptr(),
            compressed.len(),
        )
    };
    if unsafe { ZSTD_isError(len) } != 0 || len != size {
        return Err("Wayland keymap decompression failed".into());
    }
    let file = memfd(size)?;
    file.write_all_at(&raw, 0).map_err(io_error)?;
    Ok(file.into())
}

#[cfg(test)]
mod tests {
    use super::super::encode_generated_event;
    use super::*;
    use std::time::Duration;

    #[test]
    fn single_pixel_buffer_attachment_and_release_cross_the_bridge() -> Result<(), String> {
        let mut application = State::new(End::Application, None);
        let mut compositor = State::new(End::Compositor, None);
        let mut fds = VecDeque::new();

        let mut registry = wire(1, 1, &[10], Vec::new());
        assert!(application.request(&mut registry.bytes, &mut fds)?.forward);
        assert!(compositor.request(&mut registry.bytes, &mut fds)?.forward);
        let registry_id = compositor.host.wire_id(10)?;
        for (global, interface, id) in [
            (3, "wl_compositor", 11),
            (4, "wp_single_pixel_buffer_manager_v1", 12),
        ] {
            let mut event = encode_generated_event(
                registry_id,
                &GeneratedEvent::WlRegistryGlobal {
                    name: global,
                    interface: Some(interface.into()),
                    version: 1,
                },
            )?;
            assert!(compositor.event(&mut event, &mut fds)?.2);
            assert!(application.event(&mut event, &mut fds)?.2);
            let mut bind = host::bind(10, global, interface, 1, id);
            assert!(application.request(&mut bind.bytes, &mut fds)?.forward);
            assert!(compositor.request(&mut bind.bytes, &mut fds)?.forward);
        }

        let rgba = [0x3456_789a, 0x1234_5678, 0, 0xbcde_f012];
        for mut request in [
            wire(11, 0, &[13], Vec::new()),
            wire(12, 1, &[14, rgba[0], rgba[1], rgba[2], rgba[3]], Vec::new()),
        ] {
            assert!(application.request(&mut request.bytes, &mut fds)?.forward);
            assert!(compositor.request(&mut request.bytes, &mut fds)?.forward);
        }
        let mut attach = wire(13, 1, &[14, 0, 0], Vec::new());
        let action = application.request(&mut attach.bytes, &mut fds)?;
        assert!(action.commit.is_none());
        assert!(!action.forward);

        let mut commit = wire(13, 6, &[], Vec::new());
        let action = application.request(&mut commit.bytes, &mut fds)?;
        assert!(action.commit.is_none());
        assert!(action.frame_commit.is_some_and(|frame| frame.has_buffer));
        let mut attach = action
            .direct_attachment
            .ok_or("missing attachment at commit")?;
        assert!(compositor.request(&mut attach, &mut fds)?.forward);
        let buffer_id = compositor.host.wire_id(14)?;
        let surface_id = compositor.host.wire_id(13)?;
        assert_eq!(
            attach,
            wire(surface_id, 1, &[buffer_id, 0, 0], vec![]).bytes
        );
        let action = compositor.request(&mut commit.bytes, &mut fds)?;
        assert!(action.forward && action.commit.is_none());

        let mut release = encode_generated_event(buffer_id, &GeneratedEvent::WlBufferRelease)?;
        assert!(compositor.event(&mut release, &mut fds)?.2);
        assert!(application.event(&mut release, &mut fds)?.2);
        assert_eq!(
            release,
            encode_generated_event(14, &GeneratedEvent::WlBufferRelease)?
        );
        Ok(())
    }

    #[test]
    fn legacy_srgb_is_negotiated_and_kept_for_gpu_conversion() -> Result<(), String> {
        for (version, advertised, aliased) in [
            (1, &[TF_GAMMA22][..], true),
            (1, &[TF_GAMMA22, TF_SRGB][..], false),
            (2, &[TF_GAMMA22][..], false),
            (1, &[][..], false),
        ] {
            let mut state = State::new(End::Application, None);
            let mut fds = VecDeque::new();
            state.request(&mut wire(1, 1, &[2], Vec::new()).bytes, &mut fds)?;
            let mut global = encode_generated_event(
                2,
                &GeneratedEvent::WlRegistryGlobal {
                    name: 10,
                    interface: Some("wp_color_manager_v1".to_owned()),
                    version: 3,
                },
            )?;
            state.event(&mut global, &mut fds)?;
            state.request(
                &mut host::bind(2, 10, "wp_color_manager_v1", version, 3).bytes,
                &mut fds,
            )?;
            for &tf in advertised {
                let mut event = encode_generated_event(
                    3,
                    &GeneratedEvent::WpColorManagerV1SupportedTfNamed { tf },
                )?;
                assert!(state.event(&mut event, &mut fds)?.2);
            }
            let mut done = encode_generated_event(3, &GeneratedEvent::WpColorManagerV1Done)?;
            let (_, _, forward, before) = state.event(&mut done, &mut fds)?;
            assert!(forward);
            assert_eq!(before.len(), usize::from(aliased));
            if aliased {
                let event = decode_wayland_event(&state.objects, &before[0].bytes)?;
                assert!(matches!(
                    event.generated_event,
                    GeneratedEvent::WpColorManagerV1SupportedTfNamed { tf: TF_SRGB }
                ));
            }
            if aliased || advertised.contains(&TF_SRGB) {
                state.request(&mut wire(3, 5, &[4], Vec::new()).bytes, &mut fds)?;
                let mut transfer = wire(4, 1, &[TF_SRGB], Vec::new());
                assert!(state.request(&mut transfer.bytes, &mut fds)?.forward);
                assert_eq!(
                    transfer.bytes[8..12],
                    if aliased { TF_GAMMA22 } else { TF_SRGB }.to_ne_bytes()
                );
                state.request(&mut wire(4, 3, &[1], Vec::new()).bytes, &mut fds)?;
                state.request(&mut wire(4, 0, &[5], Vec::new()).bytes, &mut fds)?;
                state.objects.insert(6, "wl_surface".to_owned());
                state.request(&mut wire(3, 2, &[7, 6], Vec::new()).bytes, &mut fds)?;
                state.request(&mut wire(7, 1, &[5, 0], Vec::new()).bytes, &mut fds)?;
                assert_eq!(
                    state.colors.next(6).unwrap().gpu_profile(2)?.transfer,
                    TF_SRGB
                );
                if aliased {
                    state.request(&mut wire(3, 3, &[8, 6], Vec::new()).bytes, &mut fds)?;
                    state.request(&mut wire(8, 1, &[9], Vec::new()).bytes, &mut fds)?;
                    let ready = GeneratedEvent::WpImageDescriptionV1Ready { identity: 101 };
                    let mut source = encode_generated_event(5, &ready)?;
                    let mut preferred = encode_generated_event(9, &ready)?;
                    state.event(&mut source, &mut fds)?;
                    state.event(&mut preferred, &mut fds)?;
                    assert_ne!(source[8..12], preferred[8..12]);
                    let mut changed = encode_generated_event(
                        8,
                        &GeneratedEvent::WpColorManagementSurfaceFeedbackV1PreferredChanged {
                            identity: 101,
                        },
                    )?;
                    state.event(&mut changed, &mut fds)?;
                    assert_eq!(changed[8..12], preferred[8..12]);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn clipboard_devices_and_keyboard_bindings_forward_to_the_compositor() -> Result<(), String> {
        let mut state = State::new(End::Application, None);
        let mut fds = VecDeque::new();
        state.request(&mut wire(1, 1, &[2], Vec::new()).bytes, &mut fds)?;
        for (name, interface, id) in [(4, "wl_seat", 3), (5, "wl_data_device_manager", 4)] {
            let mut global = super::super::encode_generated_event(
                2,
                &GeneratedEvent::WlRegistryGlobal {
                    name,
                    interface: Some(interface.to_owned()),
                    version: 3,
                },
            )?;
            assert!(state.event(&mut global, &mut fds)?.2);
            let mut bind = host::bind(2, name, interface, 3, id);
            assert!(state.request(&mut bind.bytes, &mut fds)?.forward);
        }
        let data_device = state.request(&mut wire(4, 1, &[5, 3], Vec::new()).bytes, &mut fds)?;
        assert!(data_device.forward && data_device.before.is_empty());
        let keyboard = state.request(&mut wire(3, 1, &[6], Vec::new()).bytes, &mut fds)?;
        assert!(keyboard.forward);
        let release = state.request(&mut wire(5, 2, &[], Vec::new()).bytes, &mut fds)?;
        assert!(release.local_delete.is_none());
        assert!(release.forward);
        Ok(())
    }

    #[test]
    fn clipboard_round_trip_preserves_wayland_fd_contents() -> Result<(), String> {
        let (first, second) = UnixStream::pair().map_err(io_error)?;
        for stream in [&first, &second] {
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .map_err(io_error)?;
        }
        let first_transfers = clipboard::Transfers::new(&first)?;
        let second_transfers = clipboard::Transfers::new(&second)?;
        let data = b"clipboard selection\0\xff";
        for (consumer, consumer_tunnel, producer, producer_tunnel) in [
            (&first_transfers, &first, &second_transfers, &second),
            (&second_transfers, &second, &first_transfers, &first),
        ] {
            let (fd, destination) = crate::gui_backend_wayland::clipboard::clipboard_pipe()?;
            let id = consumer
                .destination(destination)?
                .ok_or("clipboard reader unavailable")?;
            Packet {
                bytes: wire(2, 1, &[], Vec::new()).bytes,
                payload: Payload::ClipboardFd(id),
            }
            .write(consumer_tunnel)?;
            let TunnelMessage::Wayland(
                Packet {
                    payload: Payload::ClipboardFd(producer_id),
                    ..
                },
                None,
            ) = TunnelMessage::read(producer_tunnel)?
            else {
                return Err("clipboard FD missing from Wayland packet".into());
            };
            assert_eq!(producer_id, id);
            File::from(
                producer
                    .producer(producer_id)?
                    .ok_or("clipboard writer unavailable")?,
            )
            .write_all(data)
            .map_err(io_error)?;
            let TunnelMessage::ClipboardData(id, payload) = TunnelMessage::read(consumer_tunnel)?
            else {
                return Err("clipboard contents missing".into());
            };
            consumer.deliver(id, payload)?;
            let mut received = Vec::new();
            File::from(fd)
                .read_to_end(&mut received)
                .map_err(io_error)?;
            assert_eq!(received, data);
        }
        Ok(())
    }

    #[test]
    fn presentation_feedback_reaches_the_application_in_its_clock_domain() -> Result<(), String> {
        exercise_over_relay(exercise_presentation)
    }

    #[test]
    fn commit_deadlines_reach_the_compositor_in_its_clock_domain() -> Result<(), String> {
        exercise_over_relay(exercise_commit_timing)
    }

    fn exercise_over_relay(
        exercise: fn(&UnixStream, &UnixStream, bool) -> Result<(), String>,
    ) -> Result<(), String> {
        for shared_clock in [true, false] {
            let (application, app_native) = UnixStream::pair().map_err(io_error)?;
            let (compositor, host_native) = UnixStream::pair().map_err(io_error)?;
            let (app_tunnel, host_tunnel) = UnixStream::pair().map_err(io_error)?;
            for stream in [&application, &compositor] {
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .map_err(io_error)?;
            }
            let endpoint = |end| -> Result<Endpoint, String> {
                Ok(Endpoint {
                    end,
                    promote_shm: false,
                    warmup: None,
                    overlay: None,
                    gpu: None,
                    video: Arc::new(std::sync::RwLock::new(VideoSettings {
                        request: serde_json::from_value(serde_json::json!({"windowId":""}))
                            .map_err(io_error)?,
                        source_color: None,
                        preserve_alpha: true,
                        rate_control: Default::default(),
                        max_fps: None,
                    })),
                })
            };
            let app = endpoint(End::Application)?;
            let host = endpoint(End::Compositor)?;
            let app_worker = std::thread::spawn(move || {
                relay_wayland(&app_native, &app_tunnel, &app, shared_clock, None)
            });
            let host_worker = std::thread::spawn(move || {
                relay_wayland(&host_native, &host_tunnel, &host, shared_clock, None)
            });
            let result = exercise(&application, &compositor, shared_clock);
            drop(application);
            drop(compositor);
            let app_result = app_worker
                .join()
                .map_err(|_| "application bridge panicked")?;
            let host_result = host_worker
                .join()
                .map_err(|_| "compositor bridge panicked")?;
            app_result?;
            host_result?;
            result?;
        }
        Ok(())
    }

    fn exercise_commit_timing(
        application: &UnixStream,
        compositor: &UnixStream,
        shared_clock: bool,
    ) -> Result<(), String> {
        let send = |stream, message: WaylandWireMessage| write_native(stream, &message.bytes, &[]);
        let receive =
            |stream| Ok::<_, String>(read_wayland_wire_message_blocking(stream, 0)?.bytes);
        let word = |bytes: &[u8], index| u32::from_ne_bytes(bytes.as_chunks::<4>().0[index]);
        let timing = "wp_commit_timing_manager_v1";

        send(application, wire(1, 1, &[10], Vec::new()))?;
        let registry = word(&receive(compositor)?, 2);
        // A compositor can enumerate its globals in either order. The
        // application never binds wp_presentation on this connection.
        for (name, interface) in [(12, timing), (13, "wp_presentation"), (14, "wl_compositor")] {
            write_native(
                compositor,
                &encode_generated_event(
                    registry,
                    &GeneratedEvent::WlRegistryGlobal {
                        name,
                        interface: Some(interface.into()),
                        version: 1,
                    },
                )?,
                &[],
            )?;
        }
        let mut names = Vec::new();
        for _ in 0..3 {
            let advertisement = receive(application)?;
            assert_eq!(word(&advertisement, 0), 10);
            names.push(word(&advertisement, 2));
        }
        names.sort_unstable();
        assert_eq!(names, [12, 13, 14]);

        send(application, host::bind(10, 14, "wl_compositor", 1, 11))?;
        let compositor_id = word(&receive(compositor)?, 9);
        send(application, wire(11, 0, &[12], Vec::new()))?;
        let surface_id = word(&receive(compositor)?, 2);
        send(application, host::bind(10, 12, timing, 1, 13))?;
        if !shared_clock {
            let private_bind = receive(compositor)?;
            assert_eq!(word(&private_bind, 2), 13);
            let clock_object = word(&private_bind, private_bind.len() / 4 - 1);
            write_native(
                compositor,
                &encode_generated_event(
                    clock_object,
                    &GeneratedEvent::WpPresentationClockId {
                        clk_id: libc::CLOCK_REALTIME as u32,
                    },
                )?,
                &[],
            )?;
        }
        let bind = receive(compositor)?;
        assert_eq!(word(&bind, 0), registry);
        assert_eq!(word(&bind, 2), 12);
        let manager_id = word(&bind, bind.len() / 4 - 1);
        send(application, wire(13, 1, &[14, 12], Vec::new()))?;
        let get_timer = receive(compositor)?;
        assert_eq!(word(&get_timer, 0), manager_id);
        let timer_id = word(&get_timer, 2);
        assert_eq!(word(&get_timer, 3), surface_id);
        assert_ne!(surface_id, compositor_id);

        let deadline = presentation::monotonic()? + 2_000_000_000;
        let seconds = deadline / 1_000_000_000;
        let nanos = (deadline % 1_000_000_000) as u32;
        send(
            application,
            wire(
                14,
                0,
                &[(seconds >> 32) as u32, seconds as u32, nanos],
                Vec::new(),
            ),
        )?;
        send(application, wire(14, 1, &[], Vec::new()))?;
        send(application, wire(12, 6, &[], Vec::new()))?;
        let timestamp = receive(compositor)?;
        assert_eq!(word(&timestamp, 0), timer_id);
        let seconds = u64::from(word(&timestamp, 2)) << 32 | u64::from(word(&timestamp, 3));
        let translated = seconds * 1_000_000_000 + u64::from(word(&timestamp, 4));
        if shared_clock {
            assert_eq!(translated, deadline);
        } else {
            let realtime = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(io_error)?
                .as_nanos() as u64;
            let expected = realtime + (deadline - presentation::monotonic()?);
            assert!(translated.abs_diff(expected) < 250_000_000);
        }
        assert_eq!(
            receive(compositor)?,
            wire(timer_id, 1, &[], Vec::new()).bytes
        );
        assert_eq!(
            receive(compositor)?,
            wire(surface_id, 6, &[], Vec::new()).bytes
        );
        Ok(())
    }

    fn exercise_presentation(
        application: &UnixStream,
        compositor: &UnixStream,
        shared_clock: bool,
    ) -> Result<(), String> {
        let request = |message: WaylandWireMessage| -> Result<Vec<u8>, String> {
            write_native(application, &message.bytes, &[])?;
            Ok(read_wayland_wire_message_blocking(compositor, 0)?.bytes)
        };
        let event = |upstream, event: GeneratedEvent| -> Result<Vec<u8>, String> {
            write_native(compositor, &encode_generated_event(upstream, &event)?, &[])?;
            Ok(read_wayland_wire_message_blocking(application, 0)?.bytes)
        };
        let word = |bytes: &[u8], index| u32::from_ne_bytes(bytes.as_chunks::<4>().0[index]);

        let registry = request(wire(1, 1, &[70], Vec::new()))?;
        let mut bound = Vec::new();
        let version = super::super::generated_interface_version("wp_presentation").min(3);
        for (name, interface, version, id) in [
            (13, "wl_compositor", 1, 71),
            (15, "wp_presentation", version, 72),
            (17, "wl_output", 1, 73),
        ] {
            let global = GeneratedEvent::WlRegistryGlobal {
                name,
                interface: Some(interface.into()),
                version,
            };
            assert_eq!(
                event(word(&registry, 2), global.clone())?,
                encode_generated_event(70, &global)?
            );
            let bind = request(host::bind(70, name, interface, version, id))?;
            bound.push(word(&bind, bind.len() / 4 - 1));
        }
        let clock = event(
            bound[1],
            GeneratedEvent::WpPresentationClockId {
                clk_id: libc::CLOCK_REALTIME as u32,
            },
        )?;
        let clock_id = if shared_clock {
            libc::CLOCK_REALTIME
        } else {
            libc::CLOCK_MONOTONIC
        };
        assert_eq!(word(&clock, 2), clock_id as u32);
        let surface = request(wire(71, 0, &[74], Vec::new()))?;
        let shown = request(wire(72, 1, &[74, 75], Vec::new()))?;
        assert_eq!(word(&shown, 2), word(&surface, 2));
        let duplicate = request(wire(72, 1, &[74, 76], Vec::new()))?;
        request(wire(74, 6, &[], Vec::new()))?;
        let hidden = request(wire(72, 1, &[74, 77], Vec::new()))?;
        request(wire(74, 6, &[], Vec::new()))?;
        request(wire(72, 0, &[], Vec::new()))?;

        let mut realtime = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        assert_eq!(
            unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut realtime) },
            0
        );
        let now = presentation::monotonic()?;
        let shown_id = word(&shown, 3);
        let output = event(
            shown_id,
            GeneratedEvent::WpPresentationFeedbackSyncOutput {
                output: Some(bound[2]),
            },
        )?;
        assert_eq!(output, wire(75, 0, &[73], Vec::new()).bytes);
        let refresh_flag = if version == 3 { 0x10 } else { 0 };
        let seconds = realtime.tv_sec as u64;
        let presented = GeneratedEvent::WpPresentationFeedbackPresented {
            tv_sec_hi: (seconds >> 32) as u32,
            tv_sec_lo: seconds as u32,
            tv_nsec: realtime.tv_nsec as u32,
            refresh: 16_666_667,
            seq_hi: 1,
            seq_lo: 9,
            flags: 0xf | refresh_flag,
        };
        let feedback = event(shown_id, presented.clone())?;
        let duplicate_id = word(&duplicate, 3);
        let output = event(
            duplicate_id,
            GeneratedEvent::WpPresentationFeedbackSyncOutput {
                output: Some(bound[2]),
            },
        )?;
        assert_eq!(output, wire(76, 0, &[73], Vec::new()).bytes);
        let repeated = event(duplicate_id, presented.clone())?;
        assert_eq!(word(&feedback, 0), 75);
        assert_eq!(word(&repeated, 0), 76);
        assert_eq!(&feedback[4..], &repeated[4..]);
        assert_eq!(
            (word(&feedback, 5), word(&feedback, 6), word(&feedback, 7)),
            (16_666_667, 1, 9)
        );
        if shared_clock {
            assert_eq!(
                &feedback[8..20],
                &encode_generated_event(75, &presented)?[8..20]
            );
            assert_eq!(word(&feedback, 8), 0x7 | refresh_flag);
        } else {
            let seconds = u64::from(word(&feedback, 2)) << 32 | u64::from(word(&feedback, 3));
            let mapped = seconds * 1_000_000_000 + u64::from(word(&feedback, 4));
            assert!(mapped.abs_diff(now) < 250_000_000);
            assert_eq!(word(&feedback, 8), 0x5 | refresh_flag);
        }
        let discarded = event(
            word(&hidden, 3),
            GeneratedEvent::WpPresentationFeedbackDiscarded,
        )?;
        assert_eq!(discarded, wire(77, 2, &[], Vec::new()).bytes);
        let deleted = event(1, GeneratedEvent::WlDisplayDeleteId { id: shown_id })?;
        assert_eq!(deleted, wire(1, 1, &[75], Vec::new()).bytes);
        request(wire(1, 0, &[75], Vec::new()))?;
        Ok(())
    }

    #[test]
    fn descriptor_batches_can_span_a_single_wayland_message() -> Result<(), String> {
        let (sender, receiver) = UnixStream::pair().map_err(io_error)?;
        let first = memfd(4)?;
        let second = memfd(8)?;
        let bytes = wire(4, 0, &[17, 23], Vec::new()).bytes;
        for (chunk, input) in [(&bytes[..8], &first), (&bytes[8..], &second)] {
            let fds = (0..28)
                .map(|_| input.try_clone().map(OwnedFd::from).map_err(io_error))
                .collect::<Result<Vec<_>, _>>()?;
            write_native(&sender, chunk, &fds)?;
        }
        let mut pending = VecDeque::new();
        assert_eq!(receive_native(&receiver, &mut pending)?, bytes);
        assert_eq!(pending.len(), 56);
        for (index, fd) in pending.into_iter().enumerate() {
            assert_eq!(
                File::from(fd).metadata().map_err(io_error)?.len(),
                if index < 28 { 4 } else { 8 }
            );
        }
        Ok(())
    }

    #[test]
    fn looks_ahead_to_a_complete_newer_frame_and_keeps_its_requests() -> Result<(), String> {
        let (native, client) = UnixStream::pair().map_err(io_error)?;
        let mut source = SourceRequests::default();
        let objects = HashMap::from([(2, "wl_surface".into()), (4, "wl_surface".into())]);
        let attach = wire(2, 1, &[3, 0, 0], Vec::new());
        let commit = wire(2, 6, &[], Vec::new());
        write_native(&client, &attach.bytes[..4], &[])?;
        assert!(!source.superseded(&native, 2, 2, &objects)?);
        assert!(source.queued.is_empty());
        write_native(&client, &attach.bytes[4..12], &[])?;
        assert!(!source.superseded(&native, 2, 2, &objects)?);
        assert!(source.queued.is_empty());
        write_native(&client, &attach.bytes[12..], &[])?;
        assert!(!source.superseded(&native, 2, 2, &objects)?);
        assert!(source.references_buffer(3));
        assert_eq!(source.read(&native)?, attach.bytes);
        write_native(&client, &attach.bytes, &[])?;
        write_native(&client, &commit.bytes, &[])?;
        assert!(source.superseded(&native, 2, 2, &objects)?);
        assert!(!source.superseded(&native, 2, 4, &objects)?);
        assert!(!source.superseded(&native, 4, 4, &objects)?);
        assert_eq!(source.read(&native)?, attach.bytes);
        assert_eq!(source.read(&native)?, commit.bytes);
        assert!(!source.superseded(&native, 2, 2, &objects)?);
        let detach = wire(2, 1, &[0, 0, 0], Vec::new());
        write_native(&client, &detach.bytes, &[])?;
        write_native(&client, &commit.bytes, &[])?;
        write_native(&client, &attach.bytes, &[])?;
        write_native(&client, &commit.bytes, &[])?;
        assert!(!source.superseded(&native, 2, 2, &objects)?);
        source.read(&native)?;
        source.read(&native)?;
        source.read(&native)?;
        source.read(&native)?;
        let parent = wire(4, 6, &[], Vec::new());
        write_native(&client, &attach.bytes, &[])?;
        write_native(&client, &commit.bytes, &[])?;
        write_native(&client, &parent.bytes, &[])?;
        assert!(source.superseded(&native, 2, 4, &objects)?);
        for _ in 0..3 {
            source.read(&native)?;
        }

        // Gamescope creates a region for each frame. Its requests are
        // already queued when the bridge first sees the region's ID.
        let region = wire(5, 1, &[6], Vec::new());
        let add_rectangle = wire(6, 1, &[0, 0, 2880, 1800], Vec::new());
        let opaque_region = wire(2, 4, &[6], Vec::new());
        let destroy_region = wire(6, 0, &[], Vec::new());
        let mut objects = objects;
        objects.insert(5, "wl_compositor".into());
        for request in [
            &region,
            &add_rectangle,
            &opaque_region,
            &destroy_region,
            &attach,
            &commit,
            &parent,
        ] {
            write_native(&client, &request.bytes, &[])?;
        }
        assert!(source.superseded(&native, 2, 4, &objects)?);
        Ok(())
    }

    #[test]
    fn keeps_an_untimed_frame_before_a_queued_deadline() -> Result<(), String> {
        let (native, client) = UnixStream::pair().map_err(io_error)?;
        let mut source = SourceRequests::default();
        let objects = HashMap::from([
            (2, "wl_surface".into()),
            (4, "wp_commit_timer_v1".into()),
            (5, "wp_commit_timing_manager_v1".into()),
        ]);
        let timestamp = wire(4, 0, &[0, 60, 0], Vec::new());
        let attach = wire(2, 1, &[3, 0, 0], Vec::new());
        let commit = wire(2, 6, &[], Vec::new());
        for request in [&timestamp, &attach, &commit] {
            write_native(&client, &request.bytes, &[])?;
        }
        assert!(!source.superseded(&native, 2, 2, &objects)?);
        for request in [timestamp, attach, commit] {
            assert_eq!(source.read(&native)?, request.bytes);
        }
        let create_timer = wire(5, 1, &[6, 2], Vec::new());
        let timestamp = wire(6, 0, &[0, 60, 0], Vec::new());
        let attach = wire(2, 1, &[3, 0, 0], Vec::new());
        let commit = wire(2, 6, &[], Vec::new());
        for request in [&create_timer, &timestamp, &attach, &commit] {
            write_native(&client, &request.bytes, &[])?;
        }
        assert!(!source.superseded(&native, 2, 2, &objects)?);
        Ok(())
    }

    #[test]
    fn accepts_a_decorated_4k_surface_within_the_codec_limit() {
        assert_eq!(extent(3888, 2208).as_ref().ok(), Some(&(3888, 2208)));
        assert!(extent(4096, 4096).is_err());
    }

    #[test]
    fn reattachment_keeps_pixels_only_while_the_source_buffer_is_held() -> Result<(), String> {
        let mut app = State::new(End::Application, None);
        for surface in [2, 5] {
            app.objects.insert(surface, "wl_surface".into());
        }
        for buffer in [3, 4] {
            app.objects.insert(buffer, "wl_buffer".into());
            app.buffers.insert(
                buffer,
                Buffer::new(32, 32, XR24, Backing::SourceDma(Vec::new())),
            );
        }
        let picture = |app: &mut State, surface, buffer, x| -> Result<bool, String> {
            let mut fds = VecDeque::new();
            let attach = app.request(
                &mut wire(surface, 1, &[buffer, x, 0], Vec::new()).bytes,
                &mut fds,
            )?;
            assert!(!attach.forward);
            let request = app.request(&mut wire(surface, 6, &[], Vec::new()).bytes, &mut fds)?;
            assert_eq!(request.direct_attachment.is_some(), buffer == 0);
            Ok(request
                .commit
                .is_some_and(|commit| commit.unchanged_held_buffer))
        };
        assert!(!picture(&mut app, 2, 3, 0)?);
        assert!(picture(&mut app, 2, 3, 0)?);
        let detach = app.request(
            &mut wire(2, 1, &[0, 0, 0], Vec::new()).bytes,
            &mut VecDeque::new(),
        )?;
        assert!(!detach.forward);
        assert!(picture(&mut app, 2, 3, 0)?);
        assert!(!picture(&mut app, 2, 3, 1)?);
        assert!(!picture(&mut app, 2, 3, 1)?);
        picture(&mut app, 5, 3, 0)?;
        picture(&mut app, 2, 4, 0)?;
        assert_eq!(app.unreleased_dma, HashSet::from([3, 4]));
        picture(&mut app, 5, 0, 0)?;
        assert!(!picture(&mut app, 2, 3, 1)?);

        let state = Mutex::new(app);
        let writer = Mutex::new(());
        let (native, client) = UnixStream::pair().map_err(io_error)?;
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .map_err(io_error)?;
        let mut fds = VecDeque::new();
        write_native(&client, &wire(2, 1, &[4, 0, 0], Vec::new()).bytes, &[])?;
        release_idle_source_buffers(&native, &state, &writer, &SourceRequests::default())?;
        assert_eq!(
            state.lock().map_err(io_error)?.unreleased_dma,
            HashSet::from([3, 4])
        );
        let mut attach = receive_native(&native, &mut fds)?;
        state
            .lock()
            .map_err(io_error)?
            .request(&mut attach, &mut fds)?;
        release_idle_source_buffers(&native, &state, &writer, &SourceRequests::default())?;
        assert_eq!(
            state.lock().map_err(io_error)?.unreleased_dma,
            HashSet::from([4])
        );
        let release = read_wayland_wire_message_blocking(&client, 0)?;
        assert_eq!(release.bytes, wire(3, 0, &[], Vec::new()).bytes);
        state
            .lock()
            .map_err(io_error)?
            .request(&mut wire(2, 6, &[], Vec::new()).bytes, &mut fds)?;
        release_idle_source_buffers(&native, &state, &writer, &SourceRequests::default())?;
        assert!(state.lock().map_err(io_error)?.unreleased_dma.is_empty());
        let release = read_wayland_wire_message_blocking(&client, 0)?;
        assert_eq!(release.bytes, wire(4, 0, &[], Vec::new()).bytes);
        let mut app = state.lock().map_err(io_error)?;
        assert!(!picture(&mut app, 2, 4, 0)?);
        Ok(())
    }

    #[test]
    fn reattachment_with_a_release_callback_still_sends_the_buffer() -> Result<(), String> {
        let mut app = State::new(End::Application, None);
        app.objects.insert(2, "wl_surface".into());
        app.versions.insert(2, 7);
        app.objects.insert(3, "wl_buffer".into());
        app.buffers
            .insert(3, Buffer::new(32, 32, XR24, Backing::SourceDma(Vec::new())));
        let mut fds = VecDeque::new();
        let mut request = |opcode, words: &[u32]| {
            app.request(&mut wire(2, opcode, words, Vec::new()).bytes, &mut fds)
        };

        request(1, &[3, 0, 0])?;
        request(6, &[])?;
        request(1, &[3, 0, 0])?;
        assert!(request(11, &[4])?.forward);
        let action = request(6, &[])?;
        assert!(action.forward);
        let commit = action.commit.unwrap();
        assert!(commit.has_release_callback);
        assert!(!commit.unchanged_held_buffer);
        Ok(())
    }

    #[test]
    fn caps_only_the_commit_that_latches_synchronized_content() -> Result<(), String> {
        let mut app = State::new(End::Application, None);
        for (id, interface) in [
            (2, "wl_subcompositor"),
            (3, "wl_surface"),
            (4, "wl_surface"),
            (5, "wl_surface"),
        ] {
            app.objects.insert(id, interface.into());
        }
        app.objects.insert(8, "wl_buffer".into());
        app.buffers
            .insert(8, Buffer::new(32, 32, XR24, Backing::SourceDma(Vec::new())));
        let mut request = |id, opcode, words: &[u32]| {
            let mut action = app.request(
                &mut wire(id, opcode, words, Vec::new()).bytes,
                &mut VecDeque::new(),
            )?;
            if let Some(frame) = &action.frame_commit {
                let reused = action
                    .commit
                    .as_ref()
                    .is_some_and(|commit| commit.unchanged_held_buffer);
                action.latch = app.frame_latch(frame, reused);
            }
            Ok::<_, String>(action)
        };
        request(2, 1, &[6, 4, 3])?;
        request(2, 1, &[7, 5, 4])?;
        request(7, 5, &[])?; // A desynchronized child inherits a synchronized ancestor.
        request(5, 1, &[8, 0, 0])?;
        assert_eq!(request(5, 6, &[])?.latch, None);
        request(4, 1, &[8, 0, 0])?;
        assert_eq!(request(4, 6, &[])?.latch, None);
        assert_eq!(request(3, 6, &[])?.latch, Some(3));
        assert_eq!(request(3, 6, &[])?.latch, None);
        request(5, 1, &[8, 0, 0])?;
        assert_eq!(request(5, 6, &[])?.latch, None);
        assert_eq!(request(3, 6, &[])?.latch, None);

        request(4, 1, &[0, 0, 0])?;
        assert_eq!(request(4, 6, &[])?.latch, None);
        assert_eq!(request(6, 5, &[])?.latch, Some(4));
        assert_eq!(request(3, 6, &[])?.latch, None);
        request(5, 1, &[0, 0, 0])?;
        assert_eq!(request(5, 6, &[])?.latch, Some(5));
        Ok(())
    }

    #[test]
    fn no_commit_reaches_the_compositor_without_a_picture() -> Result<(), String> {
        let (tunnel_worker, mut tunnel) = UnixStream::pair().map_err(io_error)?;
        let (native, compositor) = UnixStream::pair().map_err(io_error)?;
        for stream in [&tunnel, &compositor] {
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .map_err(io_error)?;
        }
        let endpoint = Endpoint {
            warmup: None,
            overlay: None,
            end: End::Compositor,
            promote_shm: false,
            gpu: None,
            video: Arc::new(std::sync::RwLock::new(VideoSettings {
                request: serde_json::from_value(serde_json::json!({"windowId":""}))
                    .map_err(io_error)?,
                source_color: None,
                preserve_alpha: true,
                rate_control: Default::default(),
                max_fps: None,
            })),
        };
        let worker = std::thread::spawn(move || relay(&native, &tunnel_worker, &endpoint, None));
        let mut version = [0; WIRE_VERSION.len()];
        tunnel.read_exact(&mut version).map_err(io_error)?;
        tunnel.write_all(&version).map_err(io_error)?;
        let mut clock = [0; 44];
        tunnel.read_exact(&mut clock).map_err(io_error)?;
        tunnel.write_all(&clock).map_err(io_error)?;

        let request = |message: WaylandWireMessage| -> Result<WaylandWireMessage, String> {
            Packet {
                bytes: message.bytes,
                payload: Payload::None,
            }
            .write(&tunnel)?;
            read_wayland_wire_message_blocking(&compositor, MAX_PENDING_FDS)
        };
        request(wire(1, 1, &[2], Vec::new()))?;
        for (global, interface, id) in [(3, "wl_compositor", 4), (5, "wl_shm", 6)] {
            let event = GeneratedEvent::WlRegistryGlobal {
                name: global,
                interface: Some(interface.into()),
                version: 1,
            };
            write_native(&compositor, &encode_generated_event(2, &event)?, &[])?;
            TunnelMessage::read(&tunnel)?;
            let name = interface.as_bytes();
            let mut string = name.to_vec();
            string.resize((name.len() + 1).next_multiple_of(4), 0);
            let mut bind = vec![global, name.len() as u32 + 1];
            bind.extend(
                string
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .copied()
                    .map(u32::from_ne_bytes),
            );
            bind.extend([1, id]);
            request(wire(2, 0, &bind, Vec::new()))?;
        }
        request(wire(4, 0, &[7], Vec::new()))?;
        let pool = request(wire(6, 0, &[8, 64], Vec::new()))?;
        assert_eq!(pool.fds.len(), 1);
        request(wire(8, 0, &[9, 0, 2, 2, 8, 1], Vec::new()))?;
        let second = request(wire(8, 0, &[10, 0, 2, 2, 8, 1], Vec::new()))?;
        assert_eq!(
            u32::from_ne_bytes(second.bytes[12..16].try_into().unwrap()),
            16
        );
        Packet {
            bytes: wire(7, 1, &[9, 0, 0], Vec::new()).bytes,
            payload: Payload::None,
        }
        .write(&tunnel)?;
        let result = request(wire(7, 6, &[], Vec::new()));
        assert_eq!(result.unwrap_err(), "backend Wayland stream reached EOF");
        let failure = worker
            .join()
            .map_err(|_| "bridge worker panicked")?
            .unwrap_err();
        assert_eq!(
            failure,
            "missing H.265 picture for the attached Wayland buffer"
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires VA-API HEVC, GBM, and Vulkan"]
    fn dma_buf_frames_stay_on_gpu_through_encode_and_presentation() -> Result<(), String> {
        let node =
            std::env::var("WAYLAND_MCP_TEST_GPU").unwrap_or_else(|_| "/dev/dri/renderD128".into());
        let settings = VideoSettings {
            request: serde_json::from_value(serde_json::json!({
                "windowId": "", "captureGpu": node, "encodeGpu": node, "decodeGpu": node,
                "chroma": 420, "bitDepth": 10, "screenContent": false
            }))
            .unwrap(),
            source_color: None,
            preserve_alpha: true,
            rate_control: ssh_video::StreamRateControl::Vbr {
                frame_rate: 60,
                target_bitrate: Some(3_000_000),
            },
            max_fps: None,
        };
        let (width, height) = (640, 360);
        let source = memfd((width * height * 4) as usize)?;
        let first = display::DisplayBuffer::new(&node, width, height, XR30)?;
        let second = display::DisplayBuffer::new(&node, width, height, XR30)?;
        let mut encoder = ssh_video::BridgeEncoder::default();
        let mut decoder = ssh_video::BridgeDecoder::default();
        let mut input = BridgePixels::Shm {
            fd: source.as_fd(),
            stride: width * 4,
            offset: 0,
        };
        let planes = [first.plane(), second.plane()];
        for frame in 0..7 {
            let picture = ssh_video::encode_bridge(
                &settings,
                &node,
                BridgeSource {
                    extent: (width, height),
                    format: XR30,
                    pixels: input,
                    producer_gpu: Some(&node),
                    color: None,
                    implicit_sync: true,
                },
                &mut encoder,
                || Ok(()),
            )?;
            assert!(picture.alpha.is_empty());
            let plane = &planes[frame % planes.len()];
            decoder.decode(
                &picture,
                (width, height),
                XR30,
                DisplayPixels::Dmabuf(plane),
            )?;
            input = BridgePixels::Dmabuf(plane);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires VA-API HEVC and Vulkan host memory import"]
    fn encodes_a_cursor_from_a_nonsealable_wayland_shm_file() -> Result<(), String> {
        let node =
            std::env::var("WAYLAND_MCP_TEST_GPU").unwrap_or_else(|_| "/dev/dri/renderD128".into());
        let settings = VideoSettings {
            request: serde_json::from_value(serde_json::json!({
                "windowId": "", "captureGpu": node, "encodeGpu": node, "decodeGpu": node,
                "chroma": 420, "bitDepth": 8, "screenContent": false
            }))
            .map_err(io_error)?,
            source_color: None,
            preserve_alpha: true,
            rate_control: Default::default(),
            max_fps: None,
        };
        let fd = unsafe { libc::memfd_create(c"test-wayland-cursor".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(io_error(io::Error::last_os_error()));
        }
        let source = unsafe { File::from_raw_fd(fd) };
        let (width, height) = (24, 24);
        source
            .set_len(u64::from(width * height * 4))
            .map_err(io_error)?;
        let picture = ssh_video::encode_bridge(
            &settings,
            &node,
            BridgeSource {
                extent: (width, height),
                format: AR24,
                pixels: BridgePixels::Shm {
                    fd: source.as_fd(),
                    stride: width * 4,
                    offset: 0,
                },
                producer_gpu: None,
                color: None,
                implicit_sync: true,
            },
            &mut ssh_video::BridgeEncoder::default(),
            || Ok(()),
        )?;
        assert!(!picture.color.is_empty());
        assert!(!picture.alpha.is_empty());
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_GET_SEALS) },
            libc::F_SEAL_SEAL
        );
        Ok(())
    }

    #[test]
    fn overlapping_pictures_keep_separate_storage_and_release_only_local_slots()
    -> Result<(), String> {
        let mut state = State::new(End::Compositor, None);
        let mut fds = VecDeque::new();
        state.request(&mut wire(1, 1, &[2], Vec::new()).bytes, &mut fds)?;
        for (name, interface, id) in [(3, "wl_compositor", 3), (5, "wl_shm", 4)] {
            let mut global = encode_generated_event(
                2,
                &GeneratedEvent::WlRegistryGlobal {
                    name,
                    interface: Some(interface.into()),
                    version: 1,
                },
            )?;
            assert!(state.event(&mut global, &mut fds)?.2);
            let mut bind = host::bind(2, name, interface, 1, id);
            state.request(&mut bind.bytes, &mut fds)?;
        }
        for mut message in [
            wire(3, 0, &[5], Vec::new()),
            wire(4, 0, &[6, 64], Vec::new()),
            wire(6, 0, &[7, 0, 2, 2, 8, 0], Vec::new()),
        ] {
            state.request(&mut message.bytes, &mut fds)?;
        }
        let mut picture = |state: &mut State| {
            let attach = state.request(&mut wire(5, 1, &[7, 0, 0], Vec::new()).bytes, &mut fds)?;
            assert!(!attach.forward);
            let mut commit = state.request(&mut wire(5, 6, &[], Vec::new()).bytes, &mut fds)?;
            let storage =
                state.display_commit(commit.commit.take().unwrap(), &mut commit.before)?;
            let replica_format = commit.before.windows(2).find_map(|messages| {
                (!messages[0].fds.is_empty())
                    .then(|| u32::from_ne_bytes(messages[1].bytes[28..32].try_into().unwrap()))
            });
            let attached = &commit.before[commit.before.len() - 2].bytes;
            let id = u32::from_ne_bytes(attached[8..12].try_into().unwrap());
            Ok::<_, String>((id, storage, replica_format))
        };
        let (old_id, old, first_format) = picture(&mut state)?;
        let (new_id, new, replica_format) = picture(&mut state)?;
        assert_eq!(first_format, None);
        assert_eq!(replica_format, Some(0));
        assert_ne!(new_id, old_id);
        let (Backing::Shm(old_shm), Backing::Shm(new_shm)) = (&old.backing, &new.backing) else {
            unreachable!()
        };
        assert_ne!(
            old_shm.file.metadata().map_err(io_error)?.ino(),
            new_shm.file.metadata().map_err(io_error)?.ino()
        );

        let mut old_release = wire(old_id, 0, &[], Vec::new());
        assert!(!state.event(&mut old_release.bytes, &mut VecDeque::new())?.2);
        let mut new_release = wire(new_id, 0, &[], Vec::new());
        assert!(!state.event(&mut new_release.bytes, &mut VecDeque::new())?.2);

        let (reused_id, reused, reused_format) = picture(&mut state)?;
        assert_eq!(reused_format, None);
        assert_eq!(reused_id, old_id);
        assert!(Arc::ptr_eq(&reused, &old));
        let (replica_id, again, replica_format) = picture(&mut state)?;
        assert_eq!(replica_id, new_id);
        assert_eq!(replica_format, None);
        assert!(Arc::ptr_eq(&again, &new));

        for _ in 0..3 {
            assert!(state.host.can_commit(7));
            picture(&mut state)?;
        }
        assert!(!state.host.can_commit(7));
        let locked = Mutex::new(state);
        let released = locked.lock().unwrap().host.slot_released.clone();
        std::thread::scope(|scope| -> Result<(), String> {
            let (waiting, can_release) = std::sync::mpsc::sync_channel(0);
            let state = &locked;
            let waiter = scope.spawn(move || {
                let guard = state.lock().unwrap();
                waiting.send(()).unwrap();
                let (guard, timeout) = released
                    .wait_timeout_while(guard, Duration::from_secs(1), |guard| {
                        !guard.host.can_commit(7)
                    })
                    .unwrap();
                assert!(!timeout.timed_out());
                assert!(guard.host.can_commit(7));
            });
            can_release.recv().unwrap();
            let mut release = wire(old_id, 0, &[], Vec::new());
            assert!(
                !locked
                    .lock()
                    .unwrap()
                    .event(&mut release.bytes, &mut VecDeque::new())?
                    .2
            );
            waiter.join().unwrap();
            Ok(())
        })?;
        let mut state = locked.into_inner().unwrap();
        let (reused_id, reused, replica_format) = picture(&mut state)?;
        assert_eq!((reused_id, replica_format), (old_id, None));
        assert!(Arc::ptr_eq(&reused, &old));

        let mut sync = wire(1, 0, &[8], Vec::new());
        state.request(&mut sync.bytes, &mut fds)?;
        let native_callback = u32::from_ne_bytes(sync.bytes[8..12].try_into().unwrap());
        assert_ne!(native_callback, new_id);
        assert_ne!(native_callback, 8);
        let mut deleted = wire(1, 1, &[native_callback], Vec::new());
        assert!(state.event(&mut deleted.bytes, &mut fds)?.2);
        assert_eq!(&deleted.bytes[8..12], &8u32.to_ne_bytes());
        Ok(())
    }

    #[test]
    fn attached_picture_carries_separate_alpha_access_unit() -> Result<(), String> {
        let (sender, receiver) = UnixStream::pair().map_err(io_error)?;
        let frame = serde_json::from_value(serde_json::json!({
            "depth": 10, "chroma": 444, "screen_content": true, "decode_gpu": "/dev/dri/renderD128",
        }))
        .map_err(io_error)?;
        let bytes = wire(3, 6, &[], Vec::new()).bytes;
        Packet {
            bytes: bytes.clone(),
            payload: Payload::Picture(BridgePicture {
                frame,
                color: vec![1, 2, 3, 4],
                alpha: vec![5, 6, 7],
            }),
        }
        .write(&sender)?;
        let independent = Packet {
            bytes: wire(1, 0, &[6], Vec::new()).bytes,
            payload: Payload::None,
        };
        independent.write(&sender)?;
        let TunnelMessage::Wayland(packet, Some(transfer)) = TunnelMessage::read(&receiver)? else {
            panic!("missing Wayland packet");
        };
        assert_eq!(transfer.bytes, 7);
        assert_eq!(packet.bytes, bytes);
        let Payload::Picture(picture) = packet.payload else {
            panic!("missing picture");
        };
        assert_eq!(picture.color, [1, 2, 3, 4]);
        assert_eq!(picture.alpha, [5, 6, 7]);
        assert!(matches!(
            TunnelMessage::read(&receiver)?,
            TunnelMessage::Wayland(
                Packet {
                    payload: Payload::None,
                    ..
                },
                None
            )
        ));
        write_control(&sender, &[3 | (7 << 32), 1_234])?;
        assert!(matches!(
            TunnelMessage::read(&receiver)?,
            TunnelMessage::PictureReceived(
                3,
                PictureTransfer {
                    bytes: 7,
                    nanos: 1_234
                }
            )
        ));
        Ok(())
    }

    #[test]
    fn transport_rate_reacts_to_sustained_transfer_waits() {
        let mut rate = TransportRate::default();
        let now = Instant::now();
        let fast = PictureTransfer {
            bytes: 45_000,
            nanos: 3_000_000,
        };
        let congested = PictureTransfer {
            bytes: 45_000,
            nanos: 30_000_000,
        };
        assert_eq!(rate.received(congested, now), None);
        for _ in 0..16 {
            assert_eq!(rate.received(fast, now), None);
        }
        for _ in 0..5 {
            assert_eq!(rate.received(congested, now), None);
        }
        assert_eq!(rate.received(congested, now), Some(6_000_000));

        let worse = PictureTransfer {
            bytes: 45_000,
            nanos: 60_000_000,
        };
        for _ in 0..16 {
            assert_eq!(rate.received(worse, now), None);
        }
        assert_eq!(
            rate.received(worse, now + Duration::from_secs(2)),
            Some(3_000_000)
        );
    }

    #[test]
    fn zstd_keymap_recreates_the_descriptor_contents() -> Result<(), String> {
        let keymap = b"xkb_keymap { };\0";
        let input = memfd(keymap.len())?;
        input.write_all_at(keymap, 0).map_err(io_error)?;
        let compressed = compress_keymap(input.into(), keymap.len())?;
        let file = File::from(decompress_keymap(&compressed, keymap.len())?);
        let mut actual = [0; 16];
        file.read_exact_at(&mut actual[..keymap.len()], 0)
            .map_err(io_error)?;
        assert_eq!(&actual[..keymap.len()], keymap);
        assert!(decompress_keymap(&compressed[..compressed.len() - 1], keymap.len()).is_err());
        Ok(())
    }
}
