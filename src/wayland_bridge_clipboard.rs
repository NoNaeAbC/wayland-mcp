use super::{GeneratedEvent, WaylandWireMessage, io_error, wire};
use crate::gui_backend_wayland::DecodedWaylandEvent;
use crate::gui_backend_wayland::clipboard::{TRANSFER_TIMEOUT, clipboard_pipe};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::Instant;

pub(super) const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_TRANSFERS: usize = 8;
const MAX_PENDING_OFFERS: usize = 64;
const MAX_MIMES: usize = 64;

/// A data offer is introduced before the compositor says whether it belongs
/// to the clipboard or to a drag. Forward it only with a selection event.
#[derive(Default)]
pub(super) struct Offers {
    pending: HashMap<u32, Vec<Vec<u8>>>,
    published: HashSet<u32>,
}

impl Offers {
    pub(super) fn published(&self, id: u32) -> bool {
        self.published.contains(&id)
    }

    pub(super) fn destroy(&mut self, id: u32) {
        self.published.remove(&id);
    }

    pub(super) fn event(
        &mut self,
        event: &DecodedWaylandEvent,
        bytes: &[u8],
        upstream: &mut Vec<WaylandWireMessage>,
        to_application: &mut Vec<Vec<u8>>,
    ) -> Result<bool, String> {
        match &event.generated_event {
            GeneratedEvent::WlDataDeviceDataOffer { id } => {
                if self.pending.len() >= MAX_PENDING_OFFERS {
                    return Err("too many pending SSH Wayland clipboard offers".into());
                }
                self.pending.insert(*id, vec![bytes.to_vec()]);
                Ok(false)
            }
            GeneratedEvent::WlDataOfferOffer { mime_type }
                if let Some(messages) = self.pending.get_mut(&event.object_id) =>
            {
                if messages.len() > MAX_MIMES || mime_type.as_ref().is_some_and(|m| m.len() > 512) {
                    return Err("SSH Wayland clipboard MIME limit exceeded".into());
                }
                messages.push(bytes.to_vec());
                Ok(false)
            }
            GeneratedEvent::WlDataDeviceSelection { id: Some(id) } => {
                if let Some(messages) = self.pending.remove(id) {
                    *to_application = messages;
                    self.published.insert(*id);
                }
                Ok(self.published(*id))
            }
            GeneratedEvent::WlDataDeviceEnter { id, .. } => {
                if let Some(id) = id
                    && self.pending.remove(id).is_some()
                {
                    upstream.push(wire(*id, 2, &[], Vec::new()));
                }
                Ok(false)
            }
            GeneratedEvent::WlDataDeviceLeave
            | GeneratedEvent::WlDataDeviceMotion { .. }
            | GeneratedEvent::WlDataDeviceDrop
            | GeneratedEvent::WlDataOfferSourceActions { .. }
            | GeneratedEvent::WlDataOfferAction { .. } => Ok(false),
            _ => Ok(true),
        }
    }
}

#[derive(Default)]
struct Pending {
    last_id: u32,
    transfers: HashMap<u32, mpsc::Sender<Vec<u8>>>,
}

pub(super) struct Transfers {
    tunnel: UnixStream,
    writer: Arc<Mutex<()>>,
    pending: Arc<Mutex<Pending>>,
    active: Arc<AtomicUsize>,
}

impl Transfers {
    pub(super) fn new(tunnel: &UnixStream) -> Result<Self, String> {
        Ok(Self {
            tunnel: tunnel.try_clone().map_err(io_error)?,
            writer: Arc::default(),
            pending: Arc::default(),
            active: Arc::default(),
        })
    }

    pub(super) fn write_lock(&self) -> Result<MutexGuard<'_, ()>, String> {
        self.writer.lock().map_err(io_error)
    }

    fn reserve(&self) -> Option<Permit> {
        if self.active.fetch_add(1, Ordering::AcqRel) >= MAX_TRANSFERS {
            self.active.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Permit(self.active.clone()))
    }

    /// Keep a Wayland client's paste FD here. Send the peer only a transfer ID.
    pub(super) fn destination(&self, fd: OwnedFd) -> Result<Option<u32>, String> {
        let Some(permit) = self.reserve() else {
            return Ok(None);
        };
        let (send, receive) = mpsc::channel();
        let id = {
            let mut pending = self.pending.lock().map_err(io_error)?;
            let id = pending
                .last_id
                .checked_add(1)
                .ok_or("SSH Wayland clipboard transfer IDs exhausted")?;
            pending.last_id = id;
            pending.transfers.insert(id, send);
            id
        };
        let pending = self.pending.clone();
        if let Err(error) = std::thread::Builder::new().spawn(move || {
            let _permit = permit;
            let deadline = Instant::now() + TRANSFER_TIMEOUT;
            let data = receive.recv_timeout(TRANSFER_TIMEOUT);
            if let Ok(mut pending) = pending.lock() {
                pending.transfers.remove(&id);
            }
            if let Ok(data) = data {
                let _ = write_payload(fd, &data, deadline);
            }
        }) {
            self.pending.lock().map_err(io_error)?.transfers.remove(&id);
            return Err(io_error(error));
        }
        Ok(Some(id))
    }

    /// Give the producer a local FD and collect its data independently of
    /// Wayland request and event processing.
    pub(super) fn producer(&self, id: u32) -> Result<Option<OwnedFd>, String> {
        let Some(permit) = self.reserve() else {
            let _guard = self.writer.lock().map_err(io_error)?;
            super::write_clipboard_data(&self.tunnel, id, &[])?;
            return Ok(None);
        };
        let (reader, writer) = clipboard_pipe()?;
        let tunnel = self.tunnel.try_clone().map_err(io_error)?;
        let tunnel_writer = self.writer.clone();
        std::thread::Builder::new()
            .spawn(move || {
                let _permit = permit;
                let data = read_payload(reader).unwrap_or_default();
                if let Ok(_guard) = tunnel_writer.lock() {
                    let _ = super::write_clipboard_data(&tunnel, id, &data);
                }
            })
            .map_err(io_error)?;
        Ok(Some(writer))
    }

    pub(super) fn deliver(&self, id: u32, data: Vec<u8>) -> Result<(), String> {
        if let Some(send) = self.pending.lock().map_err(io_error)?.transfers.remove(&id) {
            let _ = send.send(data);
        }
        Ok(())
    }
}

impl Drop for Transfers {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.transfers.clear();
        }
    }
}

struct Permit(Arc<AtomicUsize>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn set_nonblocking(fd: &OwnedFd) -> Result<(), String> {
    let fd = fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    Ok(())
}

fn wait_ready(file: &File, events: libc::c_short, deadline: Instant) -> Result<(), String> {
    let mut poll = libc::pollfd {
        fd: file.as_raw_fd(),
        events,
        revents: 0,
    };
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("SSH Wayland clipboard transfer timed out".into());
        }
        let ready = unsafe { libc::poll(&mut poll, 1, remaining.as_millis().max(1) as i32) };
        if ready > 0 {
            return Ok(());
        }
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(io_error(error));
            }
        }
    }
}

fn read_payload(fd: OwnedFd) -> Result<Vec<u8>, String> {
    set_nonblocking(&fd)?;
    let mut file = File::from(fd);
    let mut data = Vec::new();
    let mut buffer = [0; 16 * 1024];
    let deadline = Instant::now() + TRANSFER_TIMEOUT;
    loop {
        wait_ready(&file, libc::POLLIN, deadline)?;
        match file.read(&mut buffer) {
            Ok(0) => return Ok(data),
            Ok(count) if data.len() + count <= MAX_BYTES => {
                data.extend_from_slice(&buffer[..count])
            }
            Ok(_) => return Err("SSH Wayland clipboard transfer exceeded 64 MiB".into()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
            Err(error) => return Err(io_error(error)),
        }
    }
}

fn write_payload(fd: OwnedFd, mut bytes: &[u8], deadline: Instant) -> Result<(), String> {
    set_nonblocking(&fd)?;
    let mut file = File::from(fd);
    while !bytes.is_empty() {
        wait_ready(&file, libc::POLLOUT, deadline)?;
        match file.write(bytes) {
            Ok(0) => return Err("SSH Wayland clipboard destination closed".into()),
            Ok(count) => bytes = &bytes[count..],
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
            Err(error) => return Err(io_error(error)),
        }
    }
    Ok(())
}
