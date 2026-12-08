//! Classic PCI memory balloon. Each guest PFN is one Intel host page.
use super::transport::{PciIdent, VirtioPciDev};
use super::*;
use crate::memory::{GuestMemory, GUEST_PAGE_SIZE};
use std::sync::{Arc, Mutex};
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const CONTROL_REQUEST_MAX: usize = 4096;
const CONTROL_POLL: Duration = Duration::from_millis(20);
const TARGET_STEP_PAGES: u32 = 16 * 1024;
const TARGET_STEP_TIMEOUT: Duration = Duration::from_secs(30);

pub struct BalloonState {
    target: u32,
    actual: u32,
    held: u32,
    max: u32,
    operational: bool,
    changed: bool,
    generation: u8,
}

impl BalloonState {
    fn set_target_pages(&mut self, requested: u32) -> u32 {
        let requested = requested.min(self.max);
        let target = if self.operational {
            requested.clamp(self.target.saturating_sub(TARGET_STEP_PAGES),
                            self.target.saturating_add(TARGET_STEP_PAGES))
        } else {
            requested
        };
        if target != self.target {
            self.target = target;
            self.generation = self.generation.wrapping_add(1);
            self.changed = self.operational;
        }
        target
    }
}

const MUST_TELL_HOST: u64 = 1;
const FEATURES: u64 = VIRTIO_F_VERSION_1 | MUST_TELL_HOST;

pub struct VirtioBalloon {
    mem: Arc<GuestMemory>,
    queues: [VirtQueue; 2],
    features: u64,
    status: u32,
    config_irq: bool,
    state: Arc<Mutex<BalloonState>>,
    protected_framebuffer: std::ops::Range<u64>,
    inflated: Vec<bool>,
}

impl VirtioBalloon {
    pub fn new(mem: Arc<GuestMemory>, target_mb: u32, framebuffer: std::ops::Range<u64>) -> Self {
        let max = ((mem.size() as u64 - 0x10_0000 - (framebuffer.end - framebuffer.start)) / 4096) as u32;
        let state = Arc::new(Mutex::new(BalloonState { target: target_mb.saturating_mul(256).min(max),
            actual: 0, held: 0, max, operational: false, changed: false, generation: 0 }));
        let inflated = vec![false; mem.size() / GUEST_PAGE_SIZE];
        Self { mem, queues: [Self::fresh(); 2], features: 0, status: 0, config_irq: false,
            state, protected_framebuffer: framebuffer, inflated }
    }

    pub fn control_state(&self) -> Arc<Mutex<BalloonState>> { Arc::clone(&self.state) }

    fn fresh() -> VirtQueue {
        VirtQueue { size: 128, max_size: 128, ..Default::default() }
    }

    fn advise(&self, page: usize, advice: i32) -> Result<(), String> {
        let rc = unsafe { libc::madvise(self.mem.host_ptr().add(page * GUEST_PAGE_SIZE).cast(),
            GUEST_PAGE_SIZE, advice) };
        if rc != 0 { return Err(std::io::Error::last_os_error().to_string()); }
        Ok(())
    }

    fn release_pages(&mut self) -> Result<(), String> {
        for page in 0..self.inflated.len() {
            if self.inflated[page] {
                if self.features & MUST_TELL_HOST != 0 { self.advise(page, libc::MADV_FREE_REUSE)?; }
                self.inflated[page] = false;
            }
        }
        Ok(())
    }

    fn request(&mut self, index: usize) -> Result<(), String> {
        let q = self.queues[index];
        let slot = u64::from(q.last_avail_idx) % u64::from(q.size);
        let head = self.mem.read_u16(q.avail_ring + 4 + 2 * slot)?;
        let descriptors = q.descriptors(&self.mem, head, false, 1024 * 1024)?;
        let mut pages = Vec::new();
        for desc in descriptors {
            if desc.flags & VRING_DESC_F_WRITE != 0 || desc.len % 4 != 0 {
                return Err("invalid balloon PFN list".into());
            }
            for offset in (0..desc.len).step_by(4) {
                let pfn = self.mem.read_u32(desc.addr + u64::from(offset))?;
                let gpa = u64::from(pfn) * GUEST_PAGE_SIZE as u64;
                if gpa < 0x10_0000 || self.protected_framebuffer.contains(&gpa) {
                    return Err("balloon PFN overlaps reserved memory".into());
                }
                pages.push(self.mem.checked_offset(gpa, GUEST_PAGE_SIZE)? / GUEST_PAGE_SIZE);
            }
        }
        // With MUST_TELL_HOST the guest waits for deflate completion before
        // using the page again. Otherwise only account for the guest's balloon.
        let inflate = index == 0;
        let mut state = self.state.lock().unwrap();
        for page in pages {
            if self.inflated[page] != inflate {
                if self.features & MUST_TELL_HOST != 0 {
                    self.advise(page, if inflate { libc::MADV_FREE_REUSABLE } else { libc::MADV_FREE_REUSE })?;
                }
                self.inflated[page] = inflate;
                if inflate { state.held += 1; } else { state.held -= 1; }
            }
        }
        let q = &mut self.queues[index];
        publish_used(&self.mem, q, head, 0);
        q.last_avail_idx = q.last_avail_idx.wrapping_add(1);
        Ok(())
    }
}

impl Drop for VirtioBalloon {
    fn drop(&mut self) {
        if let Err(error) = self.release_pages() {
            eprintln!("releasing inflated balloon pages: {error}");
        }
    }
}

impl VirtioPciDev for VirtioBalloon {
    fn pci_ident(&self) -> PciIdent {
        PciIdent {
            device_id: 0x1045,
            subsystem_id: 0x1100,
            class: 0x05,
            subclass: 0x00,
            config_len: 8,
        }
    }
    fn num_queues(&self) -> u16 {
        2
    }
    fn queue(&self, i: u16) -> Option<&VirtQueue> {
        self.queues.get(i as usize)
    }
    fn queue_mut(&mut self, i: u16) -> Option<&mut VirtQueue> {
        self.queues.get_mut(i as usize)
    }
    fn set_queue_ready(&mut self, i: u16, ready: bool) {
        if let Some(q) = self.queue_mut(i) {
            q.ready = ready;
        }
    }
    fn device_feature_word(&self, i: u32) -> u32 {
        match i {
            0 => FEATURES as u32,
            1 => (FEATURES >> 32) as u32,
            _ => 0,
        }
    }
    fn driver_feature_word(&self, i: u32) -> u32 {
        match i {
            0 => self.features as u32,
            1 => (self.features >> 32) as u32,
            _ => 0,
        }
    }
    fn set_driver_feature_word(&mut self, i: u32, word: u32) {
        if i < 2 && self.status & VIRTIO_STATUS_FEATURES_OK == 0 {
            let shift = i * 32;
            self.features =
                (self.features & !(0xffff_ffffu64 << shift)) | (u64::from(word) << shift);
        }
    }
    fn status(&self) -> u32 {
        self.status
    }
    fn set_status(&mut self, status: u32) {
        if status == 0 {
            self.queues.fill(Self::fresh());
            self.status = 0;
            self.config_irq = false;

            if self.release_pages().is_err() {
                self.status = VIRTIO_STATUS_NEEDS_RESET;
                self.config_irq = true;
            }
            self.features = 0;
            let mut state = self.state.lock().unwrap();
            state.actual = 0;
            state.held = 0;
            state.operational = false;
            state.changed = false;
            return;
        }
        self.status |= status;
        if self.features & !FEATURES != 0 || self.features & VIRTIO_F_VERSION_1 == 0 {
            self.status &= !VIRTIO_STATUS_FEATURES_OK;
        }
        if self.status & VIRTIO_STATUS_FEATURES_OK == 0 {
            self.status &= !VIRTIO_STATUS_DRIVER_OK;
        }
        self.state.lock().unwrap().operational = self.status &
            (VIRTIO_STATUS_DRIVER_OK | VIRTIO_STATUS_FAILED | VIRTIO_STATUS_NEEDS_RESET) == VIRTIO_STATUS_DRIVER_OK;
    }
    fn config_generation(&self) -> u8 { self.state.lock().unwrap().generation }

    fn read_config(&self, offset: usize, size: usize) -> u64 {
        let state = self.state.lock().unwrap();
        let config = u64::from(state.target) | (u64::from(state.actual) << 32);
        let mut bytes = [0; 8];
        if offset + size <= 8 {
            bytes[..size].copy_from_slice(&config.to_le_bytes()[offset..offset+size]);
        }
        u64::from_le_bytes(bytes)
    }
    fn write_config(&mut self, offset: usize, size: usize, data: u64) {
        if offset >= 4 && offset + size <= 8 {
            let mut state = self.state.lock().unwrap();
            let mut bytes = state.actual.to_le_bytes();
            bytes[offset-4..offset-4+size].copy_from_slice(&data.to_le_bytes()[..size]);
            state.actual = u32::from_le_bytes(bytes);
        }
    }
    fn process_queue(&mut self, index: u16) -> bool {
        let Some(q) = self.queue(index) else {
            return false;
        };
        if !q.ready
            || self.status
                & (VIRTIO_STATUS_DRIVER_OK | VIRTIO_STATUS_NEEDS_RESET | VIRTIO_STATUS_FAILED)
                != VIRTIO_STATUS_DRIVER_OK
        {
            return false;
        }
        let avail = q.avail_ring;
        let mut published = false;
        let result = q.pending_count(&self.mem).and_then(|count| {
            for _ in 0..count {
                self.request(index as usize)?;
                published = true;
            }
            Ok(())
        });
        if let Err(err) = result {
            eprintln!("[virtio-balloon] {err}");
            self.state.lock().unwrap().operational = false;
            self.status |= VIRTIO_STATUS_NEEDS_RESET;
            self.config_irq = true;
        }
        published && avail_wants_interrupt(&self.mem, avail)
    }
    fn consume_config_isr(&mut self) -> bool {
        std::mem::take(&mut self.config_irq)
    }
}

#[derive(Default)]
struct TargetState {
    requested_pages: u32,
    waiting_since: Option<Instant>,
    error: Option<String>,
}

impl TargetState {
    fn new(requested_pages: u32) -> Self {
        Self {
            requested_pages,
            waiting_since: None,
            error: None,
        }
    }

    fn set_requested(&mut self, pages: u32) {
        self.requested_pages = pages;
        self.waiting_since = None;
        self.error = None;
    }

    fn advance(&mut self, dev: &mut BalloonState, now: Instant) {
        if !dev.operational {
            self.waiting_since = None;
            self.error = None;
            if dev.target != self.requested_pages {
                dev.set_target_pages(self.requested_pages);
            }
            return;
        }
        if dev.actual == dev.target {
            self.waiting_since = None;
            self.error = None;
            if dev.target != self.requested_pages {
                let before = dev.target;
                let applied = dev.set_target_pages(self.requested_pages);
                if applied != before {
                    self.waiting_since = Some(now);
                }
            }
        } else {
            let since = self.waiting_since.get_or_insert(now);
            if now.duration_since(*since) >= TARGET_STEP_TIMEOUT && self.error.is_none() {
                self.error = Some(format!(
                    "guest balloon did not converge: advertised={} actual={}",
                    dev.target,
                    dev.actual
                ));
            }
        }
    }

    fn response(&self, dev: &BalloonState) -> Value {
        let driver_ok = dev.operational;
        let converged = driver_ok
            && self.requested_pages == dev.target
            && dev.target == dev.actual
            && dev.actual == dev.held;
        json!({
            "ok": self.error.is_none(),
            "driver_ok": driver_ok,
            "converged": converged,
            "requested_pages": self.requested_pages,
            "requested_mib": self.requested_pages / 256,
            "target_pages": dev.target,
            "target_mib": dev.target / 256,
            "actual_pages": dev.actual,
            "actual_mib": dev.actual / 256,
            "held_pages": dev.held,
            "max_pages": dev.max,
            "error": self.error,
        })
    }
}

fn socket_identity(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::symlink_metadata(path).ok()?;
    meta.file_type()
        .is_socket()
        .then_some((meta.dev(), meta.ino()))
}

fn remove_socket_if_same(path: &Path, identity: (u64, u64)) {
    if socket_identity(path) == Some(identity) {
        let _ = fs::remove_file(path);
    }
}

fn bind_control(path: &Path) -> Result<(UnixListener, (u64, u64)), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("create balloon control directory: {e}"))?;
    }
    if path.exists() {
        let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        if !meta.file_type().is_socket() {
            return Err(format!(
                "{} exists and is not a unix socket",
                path.display()
            ));
        }
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err(format!("{} is owned by another user", path.display()));
        }
        match UnixStream::connect(path) {
            Ok(_) => return Err(format!("{} is already in use", path.display())),
            Err(err) if err.raw_os_error() == Some(libc::ECONNREFUSED) => {
                fs::remove_file(path).map_err(|e| e.to_string())?;
            }
            Err(err) => {
                return Err(format!(
                    "cannot verify whether {} is stale: {err}",
                    path.display()
                ));
            }
        }
    }
    let listener = UnixListener::bind(path)
        .map_err(|e| format!("balloon control listen {}: {e}", path.display()))?;
    if let Err(err) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
        drop(listener);
        let _ = fs::remove_file(path);
        return Err(format!(
            "secure balloon control listener {}: {err}",
            path.display()
        ));
    }
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set balloon control nonblocking: {e}"))?;
    let identity = socket_identity(path)
        .ok_or_else(|| format!("cannot identify balloon listener {}", path.display()))?;
    Ok((listener, identity))
}

fn read_request(stream: &mut UnixStream) -> Result<Value, String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    while bytes.len() <= CONTROL_REQUEST_MAX {
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) => bytes.push(byte[0]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("read balloon request: {err}")),
        }
    }
    if bytes.len() > CONTROL_REQUEST_MAX {
        return Err("balloon control request is too large".into());
    }
    if bytes.is_empty() {
        return Err("empty balloon control request".into());
    }
    serde_json::from_slice(&bytes).map_err(|e| format!("invalid balloon control JSON: {e}"))
}

fn apply_request(
    request: Value,
    state: &mut TargetState,
    dev: &mut BalloonState,
) -> Result<Value, String> {
    let object = request
        .as_object()
        .ok_or("balloon control request must be a JSON object")?;
    if object.len() != 1 {
        return Err("balloon control request must contain exactly one command".into());
    }
    if let Some(value) = object.get("set_mib") {
        let mib = value
            .as_u64()
            .ok_or("set_mib must be a non-negative integer")?;
        let requested = mib.saturating_mul(256).min(u64::from(u32::MAX)) as u32;
        state.set_requested(requested.min(dev.max));
        state.advance(dev, Instant::now());
        return Ok(state.response(dev));
    }
    if object.get("status").and_then(Value::as_bool) == Some(true) {
        state.advance(dev, Instant::now());
        return Ok(state.response(dev));
    }
    Err("unknown balloon control command; use set_mib or status:true".into())
}

fn write_response(stream: &mut UnixStream, response: Value) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut bytes = response.to_string().into_bytes();
    bytes.push(b'\n');
    let _ = stream.write_all(&bytes);
}

fn serve_client(
    mut stream: UnixStream,
    state: &mut TargetState,
    device: &Arc<Mutex<BalloonState>>,
) {
    let response = match read_request(&mut stream) {
        Ok(request) => match device.lock() {
            Ok(mut dev) => apply_request(request, state, &mut dev)
                .unwrap_or_else(|error| json!({"ok": false, "error": error})),
            Err(_) => json!({"ok": false, "error": "balloon device lock is poisoned"}),
        },
        Err(error) => json!({"ok": false, "error": error}),
    };
    write_response(&mut stream, response);
}

/// Lifetime guard for the per-VM runtime balloon control socket.
pub struct BalloonController {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    path: PathBuf,
    identity: (u64, u64),
}

impl BalloonController {
    pub fn start(path: PathBuf, device: Arc<Mutex<BalloonState>>, notify: impl Fn() + Send + 'static) -> Result<Self, String> {
        let (listener, identity) = bind_control(&path)?;
        let requested = device
            .lock()
            .map_err(|_| "balloon device lock is poisoned")?
            .target;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread_path = path.clone();
        let worker = thread::Builder::new()
            .name("cube-balloon-control".into())
            .spawn(move || {
                let mut state = TargetState::new(requested);
                while !thread_stop.load(Ordering::Acquire) {
                    loop {
                        match listener.accept() {
                            Ok((stream, _)) => serve_client(stream, &mut state, &device),
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(err) => {
                                eprintln!("[VirtIO-Balloon] control accept failed: {err}");
                                thread_stop.store(true, Ordering::Release);
                                break;
                            }
                        }
                    }
                    let changed = {
                        let mut dev = device.lock().unwrap();
                        state.advance(&mut dev, Instant::now());
                        std::mem::take(&mut dev.changed)
                    };
                    if changed { notify(); }
                    thread::sleep(CONTROL_POLL);
                }
                remove_socket_if_same(&thread_path, identity);
            })
            .map_err(|e| {
                remove_socket_if_same(&path, identity);
                format!("start balloon control worker: {e}")
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
            path,
            identity,
        })
    }
}

impl Drop for BalloonController {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        remove_socket_if_same(&self.path, self.identity);
    }
}
