//! VirtIO network device. The PCI transport owns the register file; this
//! module walks the split queues and talks to vmnet, the proxy, or a tap.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::*;
use crate::memory::GuestMemory;

const NET_QUEUE_SIZE: u32 = 128;

/// `--ssh-port` learns an address only from a DHCP ACK on these backends.
pub fn net_learns_dhcp(mode: &str) -> bool {
    matches!(mode, "vmnet" | "vmnet-proxy" | "bridge" | "bridged")
        || mode.starts_with("bridge:")
        || mode.starts_with("bridged:")
}

pub type NetIrqHook = Arc<dyn Fn() + Send + Sync>;

/// The RX thread sets `pending` and then calls `hook` without the queue lock.
/// The hook takes the PCI lock and latches INTx, so the two locks never nest
/// the other way.
struct IrqGate {
    pending: AtomicBool,
    hook: Mutex<Option<NetIrqHook>>,
}

impl IrqGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            pending: AtomicBool::new(false),
            hook: Mutex::new(None),
        })
    }
}

fn signal_irq(gate: &IrqGate) {
    if !gate.pending.load(Ordering::Acquire) {
        return;
    }
    let hook = gate.hook.lock().unwrap().clone();
    if let Some(hook) = hook {
        hook();
    }
}

const VIRTIO_NET_F_CTRL_VQ: u64 = 1 << 17;
const VIRTIO_NET_F_MQ: u64 = 1 << 22;
const VIRTIO_NET_CTRL_MQ: u8 = 4;
const VIRTIO_NET_CTRL_MQ_VQ_PAIRS_SET: u8 = 0;
const VIRTIO_NET_OK: u8 = 0;
const VIRTIO_NET_ERR: u8 = 1;

fn fnv1a(bytes: &[u8]) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    for byte in bytes {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Stable RX steering. Uses the five-tuple when the frame parses as IPv4 or
/// IPv6 TCP/UDP, and the Ethernet header otherwise.
fn flow_hash(frame: &[u8]) -> u32 {
    if frame.len() < 14 {
        return fnv1a(frame);
    }
    let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    if ethertype == 0x0800 && frame.len() >= 34 {
        let ihl = usize::from(frame[14] & 0x0f) * 4;
        if frame[14] >> 4 == 4 && ihl >= 20 && frame.len() >= 14 + ihl {
            let proto = frame[23];
            let mut hash = fnv1a(&frame[26..30]);
            hash ^= fnv1a(&frame[30..34]);
            hash ^= fnv1a(&[proto]);
            if (proto == 6 || proto == 17) && frame.len() >= 14 + ihl + 4 {
                hash ^= fnv1a(&frame[14 + ihl..14 + ihl + 4]);
            }
            return hash;
        }
    }
    if ethertype == 0x86dd && frame.len() >= 54 && frame[14] >> 4 == 6 {
        let proto = frame[20];
        let mut hash = fnv1a(&frame[22..38]);
        hash ^= fnv1a(&frame[38..54]);
        hash ^= fnv1a(&[proto]);
        if (proto == 6 || proto == 17) && frame.len() >= 58 {
            hash ^= fnv1a(&frame[54..58]);
        }
        return hash;
    }
    fnv1a(&frame[..14])
}

fn flow_pair(frame: &[u8], pairs: u32) -> usize {
    if pairs <= 1 {
        0
    } else {
        (flow_hash(frame) as usize) % pairs as usize
    }
}

fn offered_features(max_pairs: u32) -> u64 {
    let mq = if max_pairs > 1 {
        VIRTIO_NET_F_MQ | VIRTIO_NET_F_CTRL_VQ
    } else {
        0
    };
    mq | VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS | VIRTIO_RING_F_INDIRECT_DESC | VIRTIO_F_VERSION_1
}

struct NetDebugStats {
    tx_pkts: AtomicU64,
    tx_bytes: AtomicU64,
    rx_pkts: AtomicU64,
    rx_bytes: AtomicU64,
    rx_drop: AtomicU64,
    rx_nomem: AtomicU64,
    irq_raise: AtomicU64,
    tx_notify: AtomicU64,
    vmnet_err: AtomicU64,
    sock_drop: AtomicU64,
}

static NET_STATS: NetDebugStats = NetDebugStats {
    tx_pkts: AtomicU64::new(0),
    tx_bytes: AtomicU64::new(0),
    rx_pkts: AtomicU64::new(0),
    rx_bytes: AtomicU64::new(0),
    rx_drop: AtomicU64::new(0),
    rx_nomem: AtomicU64::new(0),
    irq_raise: AtomicU64::new(0),
    tx_notify: AtomicU64::new(0),
    vmnet_err: AtomicU64::new(0),
    sock_drop: AtomicU64::new(0),
};

fn net_log(msg: &str) {
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open("/tmp/vmm-net.log")
    {
        let _ = writeln!(f, "{}", msg);
        let _ = f.flush();
    }
}

fn write_net_stats(inner: &VirtioNetInner) {
    let rx_avail = inner
        .mem
        .read_u16(inner.queues[0].avail_ring.saturating_add(2))
        .unwrap_or(0);
    let rx_used = inner
        .mem
        .read_u16(inner.queues[0].used_ring.saturating_add(2))
        .unwrap_or(0);
    let tx_avail = inner
        .mem
        .read_u16(inner.queues[1].avail_ring.saturating_add(2))
        .unwrap_or(0);
    let tx_used = inner
        .mem
        .read_u16(inner.queues[1].used_ring.saturating_add(2))
        .unwrap_or(0);
    net_log(&format!(
        "tx_pkts={} tx_bytes={} rx_pkts={} rx_bytes={} rx_drop={} rx_nomem={} irq_raise={} tx_notify={} vmnet_err={} sock_drop={} backlog={} irq_pending={} rx_last={} rx_avail={} rx_used={} tx_last={} tx_avail={} tx_used={} rx_ready={} tx_ready={}",
        NET_STATS.tx_pkts.load(Ordering::Relaxed),
        NET_STATS.tx_bytes.load(Ordering::Relaxed),
        NET_STATS.rx_pkts.load(Ordering::Relaxed),
        NET_STATS.rx_bytes.load(Ordering::Relaxed),
        NET_STATS.rx_drop.load(Ordering::Relaxed),
        NET_STATS.rx_nomem.load(Ordering::Relaxed),
        NET_STATS.irq_raise.load(Ordering::Relaxed),
        NET_STATS.tx_notify.load(Ordering::Relaxed),
        NET_STATS.vmnet_err.load(Ordering::Relaxed),
        NET_STATS.sock_drop.load(Ordering::Relaxed),
        inner.rx_backlog.len(),
        inner.irq_gate.pending.load(Ordering::Relaxed),
        inner.queues[0].last_avail_idx,
        rx_avail,
        rx_used,
        inner.queues[1].last_avail_idx,
        tx_avail,
        tx_used,
        inner.queues[0].ready,
        inner.queues[1].ready,
    ));
}

/// Network backend trait for sending and receiving Ethernet frames.
pub trait NetBackend: Send {
    fn send_packet(&mut self, packet: &[u8]) -> Result<(), String>;
}

// -----------------------------------------------------------------------------
// macOS vmnet.framework FFI & Backend
// -----------------------------------------------------------------------------

#[repr(C)]
struct VmPktDesc {
    vm_pkt_size: u64,
    vm_pkt_iov: *mut Iovec,
    vm_pkt_iovcnt: u32,
    vm_flags: u32,
}

#[repr(C)]
struct Iovec {
    iov_base: *mut c_void,
    iov_len: usize,
}

#[repr(C)]
struct BlockDescriptor {
    reserved: usize,
    size: usize,
}

static BLOCK_DESCRIPTOR: BlockDescriptor = BlockDescriptor {
    reserved: 0,
    size: std::mem::size_of::<BlockLiteral>(),
};

#[repr(C)]
struct BlockLiteral {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: unsafe extern "C" fn(*mut BlockLiteral, u32, *mut c_void),
    descriptor: *const BlockDescriptor,
}

unsafe impl Sync for BlockLiteral {}
unsafe impl Send for BlockLiteral {}

#[derive(Clone, Copy)]
struct SendPtr(*mut c_void);
unsafe impl Send for SendPtr {}
impl SendPtr {
    fn get(&self) -> *mut c_void {
        self.0
    }
}

unsafe extern "C" {
    static _NSConcreteGlobalBlock: [u8; 0];
}

#[link(name = "vmnet", kind = "framework")]
unsafe extern "C" {
    fn vmnet_start_interface(
        interface_desc: *mut c_void,
        queue: *mut c_void,
        handler: *const c_void,
    ) -> *mut c_void;

    fn vmnet_stop_interface(
        interface: *mut c_void,
        queue: *mut c_void,
        handler: *const c_void,
    ) -> u32;

    fn vmnet_read(interface: *mut c_void, packets: *mut VmPktDesc, pktcnt: *mut i32) -> u32;

    fn vmnet_write(interface: *mut c_void, packets: *mut VmPktDesc, pktcnt: *mut i32) -> u32;

    fn vmnet_interface_set_event_callback(
        interface: *mut c_void,
        event_mask: u32,
        queue: *mut c_void,
        callback: *const c_void,
    ) -> u32;
}

unsafe extern "C" {
    fn xpc_dictionary_create(
        keys: *const *const i8,
        values: *const *mut c_void,
        count: usize,
    ) -> *mut c_void;

    fn xpc_dictionary_set_uint64(dictionary: *mut c_void, key: *const i8, value: u64);

    fn xpc_dictionary_set_string(dictionary: *mut c_void, key: *const i8, value: *const i8);

    fn xpc_release(object: *mut c_void);

    fn dispatch_queue_create(label: *const i8, attr: *mut c_void) -> *mut c_void;

    fn dispatch_release(object: *mut c_void);
}

// From <vmnet/vmnet.h> operating_modes_t / vmnet_return_t
const VMNET_HOST_MODE: u64 = 1000;
const VMNET_SHARED_MODE: u64 = 1001;
const VMNET_BRIDGED_MODE: u64 = 1002;
const VMNET_SUCCESS: u32 = 1000;
const VMNET_FAILURE: u32 = 1001;
const VMNET_INTERFACE_PACKETS_AVAILABLE: u32 = 1;

#[allow(dead_code)]
const _: () = assert!(VMNET_HOST_MODE == 1000);

static VMNET_INIT_STATUS: Mutex<Option<u32>> = Mutex::new(None);

unsafe extern "C" fn vmnet_completion_invoke(
    _block: *mut BlockLiteral,
    status: u32,
    _iface_param: *mut c_void,
) {
    let mut st = VMNET_INIT_STATUS.lock().unwrap();
    *st = Some(status);
}

static VMNET_COMPLETION_BLOCK: BlockLiteral = BlockLiteral {
    isa: unsafe { _NSConcreteGlobalBlock.as_ptr() as *const c_void },
    flags: (1 << 29) | (1 << 28), // BLOCK_IS_GLOBAL
    reserved: 0,
    invoke: vmnet_completion_invoke,
    descriptor: &BLOCK_DESCRIPTOR,
};

/// Write end of the in-process RX wake pipe. Not `vmnet_sys::EVENT_PIPE`:
/// that one belongs to the vmnet service process.
static VMNET_RX_EVENT_FD: AtomicI32 = AtomicI32::new(-1);

unsafe extern "C" fn vmnet_rx_event_invoke(
    _block: *mut BlockLiteral,
    _event: u32,
    _info: *mut c_void,
) {
    let fd = VMNET_RX_EVENT_FD.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    let byte = [1u8];
    unsafe {
        let _ = libc::write(fd, byte.as_ptr() as *const c_void, 1);
    }
}

static VMNET_RX_EVENT_BLOCK: BlockLiteral = BlockLiteral {
    isa: unsafe { _NSConcreteGlobalBlock.as_ptr() as *const c_void },
    flags: (1 << 29) | (1 << 28),
    reserved: 0,
    invoke: vmnet_rx_event_invoke,
    descriptor: &BLOCK_DESCRIPTOR,
};

pub struct VmnetBackend {
    interface: *mut c_void,
    dispatch_queue: *mut c_void,
}

unsafe impl Send for VmnetBackend {}

impl VmnetBackend {
    /// Shared/NAT mode (guest on 192.168.x via vmnet + optional host PF NAT).
    pub fn new() -> Result<Self, String> {
        Self::start(VMNET_SHARED_MODE, None)
    }

    /// Bridged onto a host NIC (e.g. "en0"). Guest uses LAN DHCP — no PF NAT needed.
    pub fn new_bridged(host_if: &str) -> Result<Self, String> {
        if host_if.is_empty() {
            return Err("bridge mode requires a host interface name (e.g. bridge:en0)".into());
        }
        host_interface_ready(host_if)?;
        Self::start(VMNET_BRIDGED_MODE, Some(host_if))
    }

    fn start(mode: u64, bridge_if: Option<&str>) -> Result<Self, String> {
        let desc = unsafe { xpc_dictionary_create(std::ptr::null(), std::ptr::null(), 0) };
        if desc.is_null() {
            return Err("Failed to create XPC dictionary for vmnet".into());
        }

        // vmnet copies the name, but the CString has to outlive set_string.
        let iface_name = match bridge_if {
            Some(iface) => Some(
                std::ffi::CString::new(iface)
                    .map_err(|_| "bridge interface name contains interior NUL".to_string())?,
            ),
            None => None,
        };
        unsafe {
            xpc_dictionary_set_uint64(desc, b"vmnet_operation_mode\0".as_ptr() as *const i8, mode);
            if let Some(name) = iface_name.as_ref() {
                // Framework key vmnet_shared_interface_name_key.
                xpc_dictionary_set_string(
                    desc,
                    b"vmnet_shared_interface_name\0".as_ptr() as *const i8,
                    name.as_ptr(),
                );
            }
        }

        let queue = unsafe {
            dispatch_queue_create(
                b"org.vmm.vmnet\0".as_ptr() as *const i8,
                std::ptr::null_mut(),
            )
        };
        if queue.is_null() {
            unsafe { xpc_release(desc) };
            return Err("Failed to create dispatch queue for vmnet".into());
        }

        {
            let mut st = VMNET_INIT_STATUS.lock().unwrap();
            *st = None;
        }

        let interface = unsafe {
            vmnet_start_interface(
                desc,
                queue,
                &VMNET_COMPLETION_BLOCK as *const BlockLiteral as *const c_void,
            )
        };

        unsafe { xpc_release(desc) };

        if interface.is_null() {
            unsafe { dispatch_release(queue) };
            return Err("vmnet_start_interface returned null. Run with sudo or an authorized networking signature; use --net mock or --net none for offline operation.".into());
        }

        let start = std::time::Instant::now();
        let mut status = None;
        while start.elapsed() < Duration::from_secs(15) {
            {
                let st = VMNET_INIT_STATUS.lock().unwrap();
                if let Some(s) = *st {
                    status = Some(s);
                    break;
                }
            }
            // Bridged start completes on this thread's run loop. Sleeping
            // through the wait drops that callback.
            crate::vmnet_sys::pump_main_runloop(0.05);
        }

        match status {
            Some(VMNET_SUCCESS) => {
                match mode {
                    VMNET_BRIDGED_MODE => {
                        let iface = bridge_if.unwrap_or("?");
                        println!(
                            "[VirtIO-Net] macOS vmnet BRIDGED on {iface} — guest uses LAN DHCP (no host PF NAT)."
                        );
                    }
                    VMNET_SHARED_MODE => {
                        println!("[VirtIO-Net] macOS vmnet SHARED/NAT interface started.");
                        Self::setup_host_nat();
                    }
                    _ => {
                        println!("[VirtIO-Net] macOS vmnet interface started (mode={mode}).");
                    }
                }
                Ok(Self {
                    interface,
                    dispatch_queue: queue,
                })
            }
            Some(code) => {
                drop_vmnet(interface, queue);
                Err(format!(
                    "vmnet_start_interface failed with {}",
                    crate::vmnet_sys::start_failure(code)
                ))
            }
            None => {
                drop_vmnet(interface, queue);
                let target = bridge_if.unwrap_or("shared mode");
                Err(format!(
                    "vmnet did not finish starting {target} within 15s. Stop other vmnet clients (the vmm service, Docker) and confirm the interface is up"
                ))
            }
        }
    }

    /// Automatically configure macOS PF NAT packet forwarding for guest internet access.
    fn setup_host_nat() {
        // Enable host IPv4 packet forwarding
        let _ = std::process::Command::new("sysctl")
            .args(["-w", "net.inet.ip.forwarding=1"])
            .output();

        // Detect default outbound host network interface (e.g. en0)
        let iface = std::process::Command::new("netstat")
            .args(["-rn", "-f", "inet"])
            .output()
            .ok()
            .and_then(|o| {
                let stdout = String::from_utf8_lossy(&o.stdout);
                for line in stdout.lines() {
                    if line.starts_with("default") {
                        let parts: Vec<&str> = line.split_whitespace().collect();
                        if parts.len() >= 4 {
                            return Some(parts[parts.len() - 1].to_string());
                        }
                    }
                }
                None
            })
            .unwrap_or_else(|| "en0".to_string());

        // Configure macOS Packet Filter NAT anchor com.apple/vmm
        let rules = format!(
            "nat on {} from 192.168.18.0/24 to any -> ({})\npass in quick on bridge100 all\npass out quick on {} all\n",
            iface, iface, iface
        );

        if let Ok(mut child) = std::process::Command::new("pfctl")
            .args(["-a", "com.apple/vmm", "-f", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                use std::io::Write;
                let _ = stdin.write_all(rules.as_bytes());
            }
            let _ = child.wait();
            println!(
                "[VirtIO-Net] Configured macOS PF NAT packet forwarding on {}.",
                iface
            );
        }
    }
}

impl NetBackend for VmnetBackend {
    fn send_packet(&mut self, packet: &[u8]) -> Result<(), String> {
        if self.interface.is_null() {
            return Ok(());
        }
        let mut iov = Iovec {
            iov_base: packet.as_ptr() as *mut c_void,
            iov_len: packet.len(),
        };
        let mut desc = VmPktDesc {
            vm_pkt_size: packet.len() as u64,
            vm_pkt_iov: &mut iov,
            vm_pkt_iovcnt: 1,
            vm_flags: 0,
        };
        let mut pktcnt: i32 = 1;
        let ret = unsafe { vmnet_write(self.interface, &mut desc, &mut pktcnt) };
        if ret == VMNET_SUCCESS {
            Ok(())
        } else {
            NET_STATS.vmnet_err.fetch_add(1, Ordering::Relaxed);
            Err(format!("vmnet_write error: {}", ret))
        }
    }
}

impl Drop for VmnetBackend {
    fn drop(&mut self) {
        if !self.interface.is_null() {
            unsafe {
                let _ = vmnet_stop_interface(self.interface, self.dispatch_queue, std::ptr::null());
                dispatch_release(self.dispatch_queue);
            }
        }
    }
}

// -----------------------------------------------------------------------------
// TAP / File descriptor backend
// -----------------------------------------------------------------------------

pub struct TapBackend {
    file: std::fs::File,
}

impl TapBackend {
    pub fn open(path: &str) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("Failed to open TAP device '{}': {}", path, e))?;
        println!("[VirtIO-Net] Opened TAP device '{}'", path);
        Ok(Self { file })
    }
}

impl NetBackend for TapBackend {
    fn send_packet(&mut self, packet: &[u8]) -> Result<(), String> {
        self.file
            .write_all(packet)
            .map_err(|e| format!("TAP write error: {}", e))
    }
}

// -----------------------------------------------------------------------------
// Unprivileged client of the long-running vmnet service
// -----------------------------------------------------------------------------

enum ProxyFlush {
    Done,
    Blocked,
    Dead,
}

pub struct SocketBackend {
    stream: UnixStream,
    pending: Vec<u8>,
}

impl SocketBackend {
    /// Handshake, then `SO_NOSIGPIPE` and `O_NONBLOCK` before `try_clone`.
    pub fn connect(path: &Path, mac: [u8; 6]) -> Result<(Self, UnixStream, usize), String> {
        let mut stream = UnixStream::connect(path).map_err(|err| proxy_offline(path, &err))?;
        let hello = crate::vmnet_proto::ClientHello {
            version: crate::vmnet_proto::VERSION,
            mac,
            flags: 0,
            max_frame: crate::vmnet_proto::MAX_FRAME,
        };
        if stream.write_all(&hello.encode()).is_err() {
            return Err(proxy_handshake(path));
        }
        let mut reply_buf = [0u8; crate::vmnet_proto::SERVER_HELLO_LEN];
        if crate::vmnet_proto::read_exact_deadline(
            &mut stream,
            &mut reply_buf,
            Duration::from_secs(2),
        )
        .is_err()
        {
            return Err(proxy_handshake(path));
        }
        let reply = crate::vmnet_proto::decode_server_hello(&reply_buf)
            .map_err(|_| proxy_handshake(path))?;
        if reply.status != crate::vmnet_proto::STATUS_OK || reply.max_frame == 0 {
            return Err(proxy_status(reply.status, mac));
        }
        set_nosigpipe(stream.as_raw_fd())?;
        stream
            .set_nonblocking(true)
            .map_err(|err| format!("Cannot start vmnet: {err}"))?;
        let rx = stream
            .try_clone()
            .map_err(|err| format!("Cannot start vmnet: {err}"))?;
        Ok((
            Self {
                stream,
                pending: Vec::new(),
            },
            rx,
            reply.max_frame as usize,
        ))
    }

    fn write_pending(&mut self) -> ProxyFlush {
        while !self.pending.is_empty() {
            match self.stream.write(&self.pending) {
                Ok(0) => return ProxyFlush::Blocked,
                Ok(n) => {
                    self.pending.drain(..n);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    return ProxyFlush::Blocked;
                }
                Err(_) => {
                    self.pending.clear();
                    return ProxyFlush::Dead;
                }
            }
        }
        ProxyFlush::Done
    }
}

fn set_nosigpipe(fd: i32) -> Result<(), String> {
    let one: libc::c_int = 1;
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            &one as *const libc::c_int as *const libc::c_void,
            std::mem::size_of_val(&one) as libc::socklen_t,
        )
    };
    if rc != 0 {
        Err(format!(
            "Cannot start vmnet: SO_NOSIGPIPE: {}",
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(())
    }
}

fn proxy_offline(path: &Path, err: &std::io::Error) -> String {
    let argv0 = std::env::args().next().unwrap_or_else(|| "vmm".into());
    format!(
        "Cannot start vmnet: vmnet service is not listening at {} ({err}). Start it once with sudo {argv0} --vmnet-service, then re-run this VMM without sudo. Use --net mock or --net none for offline operation.",
        path.display()
    )
}

fn proxy_handshake(path: &Path) -> String {
    format!(
        "Cannot start vmnet: vmnet service at {} did not complete the handshake.",
        path.display()
    )
}

fn proxy_status(status: u32, mac: [u8; 6]) -> String {
    match status {
        crate::vmnet_proto::STATUS_DUPLICATE_MAC => format!(
            "Cannot start vmnet: MAC {} is already attached to the vmnet service. Pass a different --mac.",
            format_mac(mac)
        ),
        crate::vmnet_proto::STATUS_UNAUTHORIZED => format!(
            "Cannot start vmnet: vmnet service rejected this connection because peer uid {} is not the socket owner. Run the VMM without sudo, as the user who started the service.",
            unsafe { libc::geteuid() }
        ),
        crate::vmnet_proto::STATUS_TOO_MANY_CLIENTS => {
            "Cannot start vmnet: vmnet service rejected the handshake (status 6).".into()
        }
        other => {
            format!("Cannot start vmnet: vmnet service rejected the handshake (status {other}).")
        }
    }
}

fn format_mac(mac: [u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

fn socket_rx_loop(
    mut stream: UnixStream,
    max_frame: usize,
    mac: [u8; 6],
    inner: Arc<Mutex<VirtioNetInner>>,
    running: Arc<AtomicBool>,
    discovered: crate::forward::GuestAddress,
) {
    let mut downlink = crate::vmnet_proto::Downlink::new(max_frame);
    let mut buf = [0u8; 8192];
    let mut last_stats = Instant::now();
    let mut logged_disconnect = false;
    let fd = stream.as_raw_fd();
    let _ = File::create("/tmp/vmm-net.log");
    net_log("[net] vmnet-proxy rx thread started");
    while running.load(Ordering::Relaxed) {
        let (backlog_full, gate) = {
            let mut inner = inner.lock().unwrap();
            if !inner.rx_backlog.is_empty() {
                inner.drain_rx_backlog();
            }
            let gate = Arc::clone(&inner.irq_gate);
            let full = inner.rx_backlog.len() >= 64;
            (full, gate)
        };
        // Hook locks PciHost. Do that only after the queue lock is released.
        signal_irq(&gate);
        if last_stats.elapsed() >= Duration::from_secs(1) {
            last_stats = Instant::now();
            let inner = inner.lock().unwrap();
            write_net_stats(&inner);
        }
        if backlog_full {
            thread::sleep(Duration::from_millis(1));
            continue;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            log_proxy_disconnect(&mut logged_disconnect);
            break;
        }
        if rc == 0 {
            continue;
        }
        match stream.read(&mut buf) {
            Ok(0) => {
                log_proxy_disconnect(&mut logged_disconnect);
                break;
            }
            Ok(n) => {
                let mut stop = false;
                for record in downlink.push(&buf[..n]) {
                    match record {
                        crate::vmnet_proto::ClientRecord::Forward(frame) => {
                            if let Some(ip) = dhcp_guest_address(&frame, mac) {
                                let changed = {
                                    let mut address = discovered.lock().unwrap();
                                    if *address != Some(ip) {
                                        *address = Some(ip);
                                        true
                                    } else {
                                        false
                                    }
                                };
                                if changed {
                                    crate::forward::publish_guest_address(ip);
                                    crate::host_log!(
                                        "[VirtIO-Net] Guest DHCP address: {ip} (--ssh-port destination)"
                                    );
                                }
                            }
                            let gate = {
                                let mut inner = inner.lock().unwrap();
                                inner.receive_packet(&frame);
                                Arc::clone(&inner.irq_gate)
                            };
                            signal_irq(&gate);
                        }
                        crate::vmnet_proto::ClientRecord::Discard => {}
                        crate::vmnet_proto::ClientRecord::Close
                        | crate::vmnet_proto::ClientRecord::Spoof => {
                            log_proxy_disconnect(&mut logged_disconnect);
                            stop = true;
                            break;
                        }
                    }
                }
                if stop {
                    break;
                }
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => {
                log_proxy_disconnect(&mut logged_disconnect);
                break;
            }
        }
    }
}

fn log_proxy_disconnect(logged: &mut bool) {
    if !*logged {
        crate::host_log!("[VirtIO-Net] vmnet service disconnected");
        *logged = true;
    }
}

impl NetBackend for SocketBackend {
    fn send_packet(&mut self, packet: &[u8]) -> Result<(), String> {
        match self.write_pending() {
            ProxyFlush::Blocked | ProxyFlush::Dead => {
                NET_STATS.sock_drop.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            ProxyFlush::Done => {}
        }
        self.pending = crate::vmnet_proto::encode_record(packet);
        if matches!(self.write_pending(), ProxyFlush::Dead) {
            NET_STATS.sock_drop.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// User-mode / Mock fallback backend
// -----------------------------------------------------------------------------

pub struct UserMockBackend {
    last_sent_len: usize,
}

impl UserMockBackend {
    pub fn new() -> Self {
        println!("[VirtIO-Net] Initialized user-mode mock backend (loopback / drop)");
        Self { last_sent_len: 0 }
    }
}

impl NetBackend for UserMockBackend {
    fn send_packet(&mut self, packet: &[u8]) -> Result<(), String> {
        self.last_sent_len = packet.len();
        // In user mock mode, packets are safely consumed/dropped
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// VirtIO Network Device Core Implementation
// -----------------------------------------------------------------------------

pub struct VirtioNetInner {
    mac: [u8; 6],
    status: u32,
    driver_features: u64,
    queues: Vec<VirtQueue>,
    max_pairs: u32,
    active_pairs: u32,
    mem: Arc<GuestMemory>,
    backend: Arc<Mutex<Box<dyn NetBackend>>>,
    rx_backlog: VecDeque<Vec<u8>>,
    irq_gate: Arc<IrqGate>,
    /// PCI command bit 2. The transport stores this before it locks the queue.
    bus_master: Arc<AtomicBool>,
}

fn fresh_queue() -> VirtQueue {
    VirtQueue {
        max_size: NET_QUEUE_SIZE,
        size: NET_QUEUE_SIZE,
        ..Default::default()
    }
}

impl VirtioNetInner {
    fn new(
        mac: [u8; 6],
        mem: Arc<GuestMemory>,
        backend: Box<dyn NetBackend>,
        irq_gate: Arc<IrqGate>,
    ) -> Self {
        Self {
            mac,
            status: 0,
            driver_features: 0,
            queues: vec![fresh_queue(); 2],
            max_pairs: 1,
            active_pairs: 1,
            mem,
            backend: Arc::new(Mutex::new(backend)),
            rx_backlog: VecDeque::new(),
            irq_gate,
            bus_master: Arc::new(AtomicBool::new(false)),
        }
    }

    fn reset(&mut self) {
        self.status = 0;
        self.driver_features = 0;
        self.queues.fill(fresh_queue());
        self.active_pairs = 1;
        self.rx_backlog.clear();
        self.irq_gate.pending.store(false, Ordering::Relaxed);
    }

    fn queue_mut(&mut self, sel: u16) -> Option<&mut VirtQueue> {
        self.queues.get_mut(usize::from(sel))
    }

    fn device_feature_word(&self, select: u32) -> u32 {
        let features = offered_features(self.max_pairs);
        match select {
            0 => features as u32,
            1 => (features >> 32) as u32,
            _ => 0,
        }
    }

    fn driver_feature_word(&self, select: u32) -> u32 {
        match select {
            0 => self.driver_features as u32,
            1 => (self.driver_features >> 32) as u32,
            _ => 0,
        }
    }

    fn set_driver_feature_word(&mut self, select: u32, word: u32) {
        match select {
            0 => self.driver_features = (self.driver_features & !0xffff_ffff) | u64::from(word),
            1 => {
                self.driver_features =
                    (self.driver_features & 0xffff_ffff) | (u64::from(word) << 32)
            }
            _ => {}
        }
    }

    fn read_config(&self, offset: usize, size: usize) -> u64 {
        let mut cfg = [0u8; 10];
        cfg[8..10].copy_from_slice(&(self.max_pairs as u16).to_le_bytes());
        cfg[..6].copy_from_slice(&self.mac);
        cfg[6..8].copy_from_slice(&VIRTIO_NET_S_LINK_UP.to_le_bytes());
        if size == 0 || offset >= cfg.len() || size > cfg.len() - offset {
            return 0;
        }
        let mut value = 0u64;
        for (i, &byte) in cfg[offset..offset + size].iter().enumerate() {
            value |= u64::from(byte) << (i * 8);
        }
        value
    }

    fn dma_allowed(&self) -> bool {
        self.bus_master.load(Ordering::Acquire)
    }

    fn push_backlog(&mut self, packet: &[u8]) {
        if self.rx_backlog.len() < 64 {
            self.rx_backlog.push_back(packet.to_vec());
        } else {
            NET_STATS.rx_drop.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn notify_used(&mut self, avail_ring: u64) {
        // Driver sets NO_INTERRUPT while it polls used.idx. PCI INTx stays
        // level-triggered, so a later notify is enough; do not edge-defer.
        if !avail_wants_interrupt(&self.mem, avail_ring) {
            return;
        }
        self.irq_gate.pending.store(true, Ordering::Release);
        NET_STATS.irq_raise.fetch_add(1, Ordering::Relaxed);
    }

    /// Receives an Ethernet frame from the network backend and delivers it into the guest RX queue.
    pub fn receive_packet(&mut self, packet: &[u8]) {
        // Bus master clear: keep the frame on the host. Do not write guest RAM.
        if !self.dma_allowed() {
            self.push_backlog(packet);
            return;
        }
        self.drain_rx_backlog();

        if !self.rx_backlog.is_empty() || !self.deliver_to_rx_queue(packet) {
            // Queue was full, or an older frame is still waiting. Keep order.
            self.push_backlog(packet);
        }
    }

    fn deliver_to_rx_queue(&mut self, packet: &[u8]) -> bool {
        if !self.dma_allowed() {
            return false;
        }
        let index = 2 * flow_pair(packet, self.active_pairs);
        if !self.queues[index].ready {
            return false;
        }
        let q_size = self.queues[index].size;
        if q_size == 0 {
            return false;
        }

        match self.queues[index].pending_count(&self.mem) {
            Ok(0) => {
                NET_STATS.rx_nomem.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            Ok(_) => {}
            Err(_) => {
                self.status |= VIRTIO_STATUS_NEEDS_RESET;
                self.queues[index].ready = false;
                return false;
            }
        }
        let ring_elem_offset = self.queues[index].avail_ring
            + 4
            + 2 * (self.queues[index].last_avail_idx as u64 % q_size as u64);
        let head_desc = self.mem.read_u16(ring_elem_offset).unwrap();
        let chain = match self.queues[index].descriptors(
            &self.mem,
            head_desc,
            self.driver_features & VIRTIO_RING_F_INDIRECT_DESC != 0,
            65536,
        ) {
            Ok(d) => d,
            Err(_) => {
                self.status |= VIRTIO_STATUS_NEEDS_RESET;
                self.queues[index].ready = false;
                return false;
            }
        };
        if chain.iter().any(|d| d.flags & VRING_DESC_F_WRITE == 0) {
            self.status |= VIRTIO_STATUS_NEEDS_RESET;
            self.queues[index].ready = false;
            return false;
        }
        let total: usize = chain.iter().map(|d| d.len as usize).sum();
        if total < VIRTIO_NET_HDR_SIZE + packet.len() {
            // The descriptor stays posted for a later frame that fits.
            NET_STATS.rx_drop.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        let buffers = chain;

        // Header is 12 bytes with VIRTIO_F_VERSION_1 and no MRG_RXBUF.
        // num_buffers stays 0 because mergeable buffers are not offered.
        let hdr = [0u8; VIRTIO_NET_HDR_SIZE];
        let mut total_written = 0usize;
        let total_packet_bytes = hdr.len() + packet.len();

        let mut data_to_write = Vec::with_capacity(total_packet_bytes);
        data_to_write.extend_from_slice(&hdr);
        data_to_write.extend_from_slice(packet);

        let mut src_offset = 0;
        for desc in buffers {
            if !self.dma_allowed() {
                return false;
            }
            let (buf_addr, buf_len) = (desc.addr, desc.len);
            if src_offset >= data_to_write.len() {
                break;
            }
            let to_write = (buf_len as usize).min(data_to_write.len() - src_offset);
            if self
                .mem
                .write(buf_addr, &data_to_write[src_offset..src_offset + to_write])
                .is_err()
            {
                self.status |= VIRTIO_STATUS_NEEDS_RESET;
                return false;
            }
            src_offset += to_write;
            total_written += to_write;
        }

        publish_used(
            &self.mem,
            &mut self.queues[index],
            head_desc,
            total_written as u32,
        );
        self.queues[index].last_avail_idx = self.queues[index].last_avail_idx.wrapping_add(1);

        NET_STATS.rx_pkts.fetch_add(1, Ordering::Relaxed);
        NET_STATS
            .rx_bytes
            .fetch_add(packet.len() as u64, Ordering::Relaxed);
        self.notify_used(self.queues[index].avail_ring);
        true
    }

    fn drain_rx_backlog(&mut self) {
        if !self.dma_allowed() {
            return;
        }
        while let Some(pkt) = self.rx_backlog.pop_front() {
            if !self.dma_allowed() || !self.deliver_to_rx_queue(&pkt) {
                self.rx_backlog.push_front(pkt);
                break;
            }
        }
    }

    fn process_ctrl(&mut self) {
        let index = (2 * self.max_pairs) as usize;
        if self.status
            & (VIRTIO_STATUS_DRIVER_OK | VIRTIO_STATUS_NEEDS_RESET | VIRTIO_STATUS_FAILED)
            != VIRTIO_STATUS_DRIVER_OK
            || self.driver_features & VIRTIO_NET_F_CTRL_VQ == 0
        {
            return;
        }
        let mut queue = self.queues[index];
        if !queue.ready || queue.avail_ring == 0 || queue.desc_table == 0 || queue.size == 0 {
            return;
        }
        let count = match queue.pending_count(&self.mem) {
            Ok(n) => n,
            Err(_) => {
                self.status |= VIRTIO_STATUS_NEEDS_RESET;
                return;
            }
        };
        let indirect = self.driver_features & VIRTIO_RING_F_INDIRECT_DESC != 0;
        let mut curr_idx = queue.last_avail_idx;
        let mut processed_any = false;
        for _ in 0..count {
            let ring_elem_offset = queue.avail_ring + 4 + 2 * (curr_idx as u64 % queue.size as u64);
            let head = match self.mem.read_u16(ring_elem_offset) {
                Ok(head) => head,
                Err(_) => {
                    self.status |= VIRTIO_STATUS_NEEDS_RESET;
                    break;
                }
            };
            let descriptors = match queue.descriptors(&self.mem, head, indirect, 256) {
                Ok(d)
                    if d.len() >= 2
                        && d.last()
                            .is_some_and(|d| d.flags & VRING_DESC_F_WRITE != 0 && d.len >= 1) =>
                {
                    d
                }
                _ => {
                    self.status |= VIRTIO_STATUS_NEEDS_RESET;
                    break;
                }
            };
            let status_at = descriptors.len() - 1;
            if descriptors[..status_at]
                .iter()
                .any(|d| d.flags & VRING_DESC_F_WRITE != 0)
            {
                self.status |= VIRTIO_STATUS_NEEDS_RESET;
                break;
            }
            let mut data = Vec::new();
            let mut read_ok = true;
            for desc in &descriptors[..status_at] {
                let start = data.len();
                data.resize(start + desc.len as usize, 0);
                if self.mem.read(desc.addr, &mut data[start..]).is_err() {
                    self.status |= VIRTIO_STATUS_NEEDS_RESET;
                    read_ok = false;
                    break;
                }
            }
            if !read_ok {
                break;
            }
            let status = self.ctrl_command(&data);
            if self
                .mem
                .write(descriptors[status_at].addr, &[status])
                .is_err()
            {
                self.status |= VIRTIO_STATUS_NEEDS_RESET;
                break;
            }
            publish_used(&self.mem, &mut queue, head, 1);
            curr_idx = curr_idx.wrapping_add(1);
            processed_any = true;
        }
        queue.last_avail_idx = curr_idx;
        let avail = queue.avail_ring;
        self.queues[index] = queue;
        if processed_any {
            self.notify_used(avail);
        }
    }

    fn ctrl_command(&mut self, data: &[u8]) -> u8 {
        if data.first() == Some(&VIRTIO_NET_CTRL_MQ)
            && data.get(1) == Some(&VIRTIO_NET_CTRL_MQ_VQ_PAIRS_SET)
        {
            if self.driver_features & VIRTIO_NET_F_MQ == 0 || data.len() < 4 {
                return VIRTIO_NET_ERR;
            }
            let pairs = u16::from_le_bytes([data[2], data[3]]) as u32;
            if pairs == 0 || pairs > self.max_pairs {
                return VIRTIO_NET_ERR;
            }
            self.active_pairs = pairs;
            return VIRTIO_NET_OK;
        }
        VIRTIO_NET_ERR
    }

    fn process_tx(&mut self, index: usize) -> Vec<Vec<u8>> {
        let mut to_send = Vec::new();
        if !self.queues[index].ready
            || self.queues[index].avail_ring == 0
            || self.queues[index].desc_table == 0
        {
            return to_send;
        }

        let q_size = self.queues[index].size;
        if q_size == 0 {
            return to_send;
        }

        let count = match self.queues[index].pending_count(&self.mem) {
            Ok(n) => n,
            Err(_) => {
                self.status |= VIRTIO_STATUS_NEEDS_RESET;
                return to_send;
            }
        };
        let mut curr_idx = self.queues[index].last_avail_idx;
        let mut processed_any = false;

        for _ in 0..count {
            let ring_elem_offset =
                self.queues[index].avail_ring + 4 + 2 * (curr_idx as u64 % q_size as u64);
            let head_desc = match self.mem.read_u16(ring_elem_offset) {
                Ok(h) => h,
                Err(_) => break,
            };

            let descriptors = match self.queues[index].descriptors(
                &self.mem,
                head_desc,
                self.driver_features & VIRTIO_RING_F_INDIRECT_DESC != 0,
                65536,
            ) {
                Ok(d) if d.iter().all(|d| d.flags & VRING_DESC_F_WRITE == 0) => d,
                _ => {
                    self.status |= VIRTIO_STATUS_NEEDS_RESET;
                    break;
                }
            };
            let mut full_data = vec![0; descriptors.iter().map(|d| d.len as usize).sum()];
            let mut offset = 0;
            for d in descriptors {
                let end = offset + d.len as usize;
                if self.mem.read(d.addr, &mut full_data[offset..end]).is_err() {
                    self.status |= VIRTIO_STATUS_NEEDS_RESET;
                    return to_send;
                }
                offset = end;
            }

            // The queue mutex covers the guest rings. The payload is returned
            // to the caller, which writes it after that mutex is released.
            if full_data.len() > VIRTIO_NET_HDR_SIZE {
                let payload = &full_data[VIRTIO_NET_HDR_SIZE..];
                NET_STATS.tx_pkts.fetch_add(1, Ordering::Relaxed);
                NET_STATS
                    .tx_bytes
                    .fetch_add(payload.len() as u64, Ordering::Relaxed);
                to_send.push(payload.to_vec());
            }

            publish_used(&self.mem, &mut self.queues[index], head_desc, 0);

            curr_idx = curr_idx.wrapping_add(1);
            processed_any = true;
        }

        self.queues[index].last_avail_idx = curr_idx;

        if processed_any {
            self.notify_used(self.queues[index].avail_ring);
        }
        to_send
    }
}

fn host_interface_ready(name: &str) -> Result<(), String> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Err("cannot list host interfaces".into());
    }
    let mut flags = None;
    let mut cursor = list;
    while !cursor.is_null() {
        let iface = unsafe { &*cursor };
        if !iface.ifa_name.is_null() {
            let ifname = unsafe { std::ffi::CStr::from_ptr(iface.ifa_name) };
            if ifname.to_bytes() == name.as_bytes() {
                flags = Some(iface.ifa_flags);
                break;
            }
        }
        cursor = iface.ifa_next;
    }
    unsafe { libc::freeifaddrs(list) };
    let Some(flags) = flags else {
        return Err(format!("interface {name} does not exist"));
    };
    let flags = flags as libc::c_int;
    if flags & libc::IFF_UP == 0 || flags & libc::IFF_RUNNING == 0 {
        return Err(format!("interface {name} has no link"));
    }
    Ok(())
}

fn drop_vmnet(interface: *mut c_void, queue: *mut c_void) {
    unsafe {
        if !interface.is_null() && !queue.is_null() {
            let _ = vmnet_stop_interface(interface, queue, std::ptr::null());
            crate::vmnet_sys::pump_main_runloop(0.1);
        }
        if !queue.is_null() {
            dispatch_release(queue);
        }
    }
}

fn bridge_start_failure(host_if: &str, error: &str) -> String {
    format!("Cannot start bridge:{host_if}: {error}")
}

fn default_host_iface() -> String {
    std::process::Command::new("route")
        .args(["get", "default"])
        .output()
        .ok()
        .and_then(|o| {
            let stdout = String::from_utf8_lossy(&o.stdout);
            for line in stdout.lines() {
                let line = line.trim();
                if let Some(rest) = line.strip_prefix("interface:") {
                    let name = rest.trim();
                    if !name.is_empty() {
                        return Some(name.to_string());
                    }
                }
            }
            None
        })
        .unwrap_or_else(|| "en0".to_string())
}

#[cfg(test)]
pub(crate) struct CaptureBackend {
    sent: Arc<Mutex<Vec<Vec<u8>>>>,
}

#[cfg(test)]
impl CaptureBackend {
    pub(crate) fn new() -> (Self, Arc<Mutex<Vec<Vec<u8>>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                sent: Arc::clone(&sent),
            },
            sent,
        )
    }
}

#[cfg(test)]
impl NetBackend for CaptureBackend {
    fn send_packet(&mut self, packet: &[u8]) -> Result<(), String> {
        self.sent.lock().unwrap().push(packet.to_vec());
        Ok(())
    }
}

/// TX payloads collected under the queue mutex. Sent after `PciHost` is dropped.
pub struct TxSubmit {
    backend: Arc<Mutex<Box<dyn NetBackend>>>,
    frames: Vec<Vec<u8>>,
}

impl TxSubmit {
    pub(crate) fn send(self) {
        let mut backend = self.backend.lock().unwrap();
        for frame in self.frames {
            let _ = backend.send_packet(&frame);
        }
    }
}

pub struct VirtioNet {
    guest_address: crate::forward::GuestAddress,
    inner: Arc<Mutex<VirtioNetInner>>,
    running: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    bus_master: Arc<AtomicBool>,
}

impl VirtioNet {
    pub fn guest_address(&self) -> crate::forward::GuestAddress {
        self.guest_address.clone()
    }

    pub fn new(
        mac: [u8; 6],
        mem: Arc<GuestMemory>,
        backend_choice: &str,
        vmnet_socket: Option<&Path>,
    ) -> Result<Self, String> {
        let (backend, vmnet_rx, socket_rx) = match backend_choice {
            s if s == "bridge"
                || s.starts_with("bridge:")
                || s == "bridged"
                || s.starts_with("bridged:") =>
            {
                let host_if = if let Some(rest) = s
                    .strip_prefix("bridge:")
                    .or_else(|| s.strip_prefix("bridged:"))
                {
                    if rest.is_empty() {
                        default_host_iface()
                    } else {
                        rest.to_string()
                    }
                } else {
                    default_host_iface()
                };
                match VmnetBackend::new_bridged(&host_if) {
                    Ok(b) => {
                        let iface = SendPtr(b.interface);
                        let queue = SendPtr(b.dispatch_queue);
                        (
                            Box::new(b) as Box<dyn NetBackend>,
                            Some((iface, queue)),
                            None,
                        )
                    }
                    Err(e) => return Err(bridge_start_failure(&host_if, &e)),
                }
            }
            "vmnet-proxy" => {
                let path = match vmnet_socket {
                    Some(path) => path.to_path_buf(),
                    None => crate::vmnet_service::default_socket_path().map_err(|err| {
                        if err.starts_with("Cannot start vmnet") {
                            err
                        } else {
                            format!("Cannot start vmnet: {err}")
                        }
                    })?,
                };
                match SocketBackend::connect(&path, mac) {
                    Ok((backend, rx, max_frame)) => {
                        println!("[VirtIO-Net] vmnet-proxy connected to {}", path.display());
                        (
                            Box::new(backend) as Box<dyn NetBackend>,
                            None,
                            Some((rx, max_frame)),
                        )
                    }
                    Err(err) => return Err(err),
                }
            }
            "vmnet" => match VmnetBackend::new() {
                Ok(b) => {
                    let iface = SendPtr(b.interface);
                    let queue = SendPtr(b.dispatch_queue);
                    (
                        Box::new(b) as Box<dyn NetBackend>,
                        Some((iface, queue)),
                        None,
                    )
                }
                Err(e) => {
                    return Err(format!(
                        "Cannot start vmnet: {e}. Run with sudo or an authorized networking signature (docs/entitlements.md); use --net mock or --net none for offline operation."
                    ));
                }
            },
            s if s.starts_with("tap:") => {
                let path = &s[4..];
                match TapBackend::open(path) {
                    Ok(b) => (Box::new(b) as Box<dyn NetBackend>, None, None),
                    Err(e) => {
                        return Err(format!("Cannot start tap backend '{path}': {e}"));
                    }
                }
            }
            "mock" => (
                Box::new(UserMockBackend::new()) as Box<dyn NetBackend>,
                None,
                None,
            ),
            _ => {
                return Err(format!(
                    "Unknown network mode '{backend_choice}'; expected vmnet, vmnet-proxy, bridge[:interface], tap:<path>, mock, or none"
                ));
            }
        };

        println!(
            "[VirtIO-Net] Registered network device: MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
        );

        let mut dev = Self::from_backend(mac, mem, backend);
        dev.start(mac, vmnet_rx, socket_rx);
        Ok(dev)
    }

    /// No RX thread. Tests and `new` share this so a capture backend never touches vmnet.
    pub(crate) fn from_backend(
        mac: [u8; 6],
        mem: Arc<GuestMemory>,
        backend: Box<dyn NetBackend>,
    ) -> Self {
        let irq_gate = IrqGate::new();
        let inner = VirtioNetInner::new(mac, mem, backend, irq_gate);
        let bus_master = Arc::clone(&inner.bus_master);
        Self {
            guest_address: Arc::new(Mutex::new(None)),
            inner: Arc::new(Mutex::new(inner)),
            running: Arc::new(AtomicBool::new(true)),
            worker: None,
            bus_master,
        }
    }

    fn start(
        &mut self,
        mac: [u8; 6],
        vmnet_rx: Option<(SendPtr, SendPtr)>,
        socket_rx: Option<(UnixStream, usize)>,
    ) {
        let inner = Arc::clone(&self.inner);
        let running = Arc::clone(&self.running);
        let guest_address = self.guest_address.clone();
        if let Some((iface_ptr, queue_ptr)) = vmnet_rx {
            self.worker = Some(
                thread::Builder::new()
                    .name("vmm-vmnet-rx".into())
                    .spawn(move || {
                        vmnet_rx_loop(iface_ptr, queue_ptr, mac, inner, running, guest_address)
                    })
                    .expect("Failed to spawn vmnet RX thread"),
            );
        } else if let Some((stream, max_frame)) = socket_rx {
            self.worker = Some(
                thread::Builder::new()
                    .name("vmm-vmnet-rx".into())
                    .spawn(move || {
                        socket_rx_loop(stream, max_frame, mac, inner, running, guest_address)
                    })
                    .expect("Failed to spawn vmnet proxy RX thread"),
            );
        }
    }

    pub fn configure_queue_pairs(&self, pairs: u32) -> Result<(), String> {
        let mut inner = self.inner.lock().unwrap();
        if !(1..=16).contains(&pairs) || inner.status != 0 {
            return Err("net queue pairs must be 1–16 and configured before activation".into());
        }
        inner.max_pairs = pairs;
        inner
            .queues
            .resize((pairs * 2 + u32::from(pairs > 1)) as usize, fresh_queue());
        Ok(())
    }

    pub(crate) fn num_queues(&self) -> u16 {
        self.inner.lock().unwrap().queues.len() as u16
    }

    pub(crate) fn device_feature_word(&self, select: u32) -> u32 {
        self.inner.lock().unwrap().device_feature_word(select)
    }

    pub(crate) fn driver_feature_word(&self, select: u32) -> u32 {
        self.inner.lock().unwrap().driver_feature_word(select)
    }

    pub(crate) fn set_driver_feature_word(&self, select: u32, word: u32) {
        self.inner
            .lock()
            .unwrap()
            .set_driver_feature_word(select, word);
    }

    pub(crate) fn status(&self) -> u32 {
        self.inner.lock().unwrap().status
    }

    /// Status 0 is a device reset. The transport clears its own selects.
    pub(crate) fn set_status(&self, status: u32) {
        let failed = {
            let mut inner = self.inner.lock().unwrap();
            let mut next = status;
            let became_features_ok = next & VIRTIO_STATUS_FEATURES_OK != 0
                && inner.status & VIRTIO_STATUS_FEATURES_OK == 0;
            if became_features_ok {
                let driver = inner.driver_features;
                let offered = offered_features(inner.max_pairs);
                // Non-transitional: FEATURES_OK sticks only when VERSION_1 is
                // set and every driver bit was offered. Mask either way.
                if driver & VIRTIO_F_VERSION_1 == 0
                    || driver & !offered != 0
                    || (driver & VIRTIO_NET_F_MQ != 0 && driver & VIRTIO_NET_F_CTRL_VQ == 0)
                {
                    next &= !(VIRTIO_STATUS_FEATURES_OK | VIRTIO_STATUS_DRIVER_OK);
                }
                inner.driver_features = driver & offered;
            }
            inner.status = next;
            if next == 0 {
                inner.reset();
            }
            next & VIRTIO_STATUS_FAILED != 0
        };
        if status == 0 {
            *self.guest_address.lock().unwrap() = None;
        } else if failed {
            eprintln!("[VirtIO-Net] Guest marked device as FAILED");
        }
    }

    pub(crate) fn read_config(&self, offset: usize, size: usize) -> u64 {
        self.inner.lock().unwrap().read_config(offset, size)
    }

    pub(crate) fn queue(&self, sel: u16) -> Option<VirtQueue> {
        let inner = self.inner.lock().unwrap();
        inner.queues.get(usize::from(sel)).copied()
    }

    pub(crate) fn update_queue(&self, sel: u16, update: impl FnOnce(&mut VirtQueue)) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(queue) = inner.queue_mut(sel) {
            update(queue);
        }
    }

    /// `bus_master` was stored by the transport before this lock. Publish the
    /// backlog only while bus master is set.
    pub(crate) fn set_ready_low(&self, sel: u16, ready: bool) {
        let master = self.bus_master.load(Ordering::Acquire);
        let mut inner = self.inner.lock().unwrap();
        let Some(queue) = inner.queue_mut(sel) else {
            return;
        };
        queue.ready = ready;
        if sel % 2 == 0 && ready && master {
            inner.drain_rx_backlog();
        }
    }

    pub(crate) fn set_bus_master(&self, enabled: bool) {
        self.bus_master.store(enabled, Ordering::Release);
    }

    /// IRQ bit plus TX frames. The caller sends the frames after it drops
    /// `PciHost`. This does not invoke the RX hook.
    pub(crate) fn notify(&self, queue: u16) -> (bool, Option<TxSubmit>) {
        let mut inner = self.inner.lock().unwrap();
        if inner.max_pairs > 1 && u32::from(queue) == inner.max_pairs * 2 {
            inner.process_ctrl();
            return (inner.irq_gate.pending.swap(false, Ordering::AcqRel), None);
        }
        if u32::from(queue) >= inner.active_pairs * 2 {
            return (false, None);
        }
        if queue % 2 == 0 {
            inner.drain_rx_backlog();
            return (inner.irq_gate.pending.swap(false, Ordering::AcqRel), None);
        }
        NET_STATS.tx_notify.fetch_add(1, Ordering::Relaxed);
        let frames = inner.process_tx(usize::from(queue));
        let pending = inner.irq_gate.pending.swap(false, Ordering::AcqRel);
        let tx = if frames.is_empty() {
            None
        } else {
            Some(TxSubmit {
                backend: Arc::clone(&inner.backend),
                frames,
            })
        };
        (pending, tx)
    }

    pub(crate) fn take_irq_pending(&self) -> bool {
        self.inner
            .lock()
            .unwrap()
            .irq_gate
            .pending
            .swap(false, Ordering::AcqRel)
    }

    pub(crate) fn set_irq_hook(&self, hook: NetIrqHook) {
        *self.inner.lock().unwrap().irq_gate.hook.lock().unwrap() = Some(hook);
    }

    pub(crate) fn take_worker(&mut self) -> Option<thread::JoinHandle<()>> {
        self.running.store(false, Ordering::Relaxed);
        self.worker.take()
    }

    #[cfg(test)]
    pub(crate) fn inject_rx(&self, frame: &[u8]) -> bool {
        let mut inner = self.inner.lock().unwrap();
        inner.receive_packet(frame);
        inner.irq_gate.pending.swap(false, Ordering::AcqRel)
    }
}

struct RxWake {
    interface: *mut c_void,
    read: i32,
    write: i32,
}

impl Drop for RxWake {
    fn drop(&mut self) {
        VMNET_RX_EVENT_FD.store(-1, Ordering::Relaxed);
        unsafe {
            // Both NULL disables the callback (vmnet.h). Do this before close
            // so a late block does not write a closed fd.
            let _ = vmnet_interface_set_event_callback(
                self.interface,
                0,
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            libc::close(self.read);
            libc::close(self.write);
        }
    }
}

/// `vmnet_read` has no timeout. The packets-available callback is the wake;
/// shutdown polls this pipe instead of sitting in the read.
fn install_rx_wake(interface: *mut c_void, queue: *mut c_void) -> Option<RxWake> {
    if interface.is_null() || queue.is_null() {
        return None;
    }
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return None;
    }
    for fd in fds {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            return None;
        }
    }
    VMNET_RX_EVENT_FD.store(fds[1], Ordering::Relaxed);
    let rc = unsafe {
        vmnet_interface_set_event_callback(
            interface,
            VMNET_INTERFACE_PACKETS_AVAILABLE,
            queue,
            &VMNET_RX_EVENT_BLOCK as *const BlockLiteral as *const c_void,
        )
    };
    if rc == VMNET_SUCCESS {
        Some(RxWake {
            interface,
            read: fds[0],
            write: fds[1],
        })
    } else {
        VMNET_RX_EVENT_FD.store(-1, Ordering::Relaxed);
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        None
    }
}

fn drain_rx_wake(fd: i32) {
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

fn vmnet_pull(interface: *mut c_void, buf: &mut [u8]) -> Option<usize> {
    let mut iov = Iovec {
        iov_base: buf.as_mut_ptr() as *mut c_void,
        iov_len: buf.len(),
    };
    let mut desc = VmPktDesc {
        vm_pkt_size: buf.len() as u64,
        vm_pkt_iov: &mut iov,
        vm_pkt_iovcnt: 1,
        vm_flags: 0,
    };
    let mut pktcnt: i32 = 1;
    let ret = unsafe { vmnet_read(interface, &mut desc, &mut pktcnt) };
    if ret == VMNET_SUCCESS && pktcnt > 0 && desc.vm_pkt_size > 0 {
        Some((desc.vm_pkt_size as usize).min(buf.len()))
    } else {
        None
    }
}

fn deliver_host_frame(
    packet: &mut [u8],
    mac: [u8; 6],
    inner: &Mutex<VirtioNetInner>,
    discovered: &crate::forward::GuestAddress,
) {
    if let Some(ip) = dhcp_guest_address(packet, mac) {
        let changed = {
            let mut address = discovered.lock().unwrap();
            if *address != Some(ip) {
                *address = Some(ip);
                true
            } else {
                false
            }
        };
        if changed {
            crate::forward::publish_guest_address(ip);
            crate::host_log!("[VirtIO-Net] Guest DHCP address: {ip} (--ssh-port destination)");
        }
    }
    patch_dhcp_response(packet);
    let gate = {
        let mut inner = inner.lock().unwrap();
        inner.receive_packet(packet);
        Arc::clone(&inner.irq_gate)
    };
    signal_irq(&gate);
}

fn vmnet_rx_loop(
    iface_ptr: SendPtr,
    queue_ptr: SendPtr,
    mac: [u8; 6],
    inner: Arc<Mutex<VirtioNetInner>>,
    running: Arc<AtomicBool>,
    discovered: crate::forward::GuestAddress,
) {
    let mut buf = [0u8; 2048];
    let mut last_stats = Instant::now();
    let _ = File::create("/tmp/vmm-net.log");
    net_log("[net] rx thread started");
    let wake = install_rx_wake(iface_ptr.get(), queue_ptr.get());
    if wake.is_none() {
        eprintln!(
            "[VirtIO-Net] vmnet packets-available callback failed; RX will not call vmnet_read"
        );
    }
    while running.load(Ordering::Relaxed) {
        let (backlog_full, gate) = {
            let mut inner = inner.lock().unwrap();
            if !inner.rx_backlog.is_empty() {
                inner.drain_rx_backlog();
            }
            let gate = Arc::clone(&inner.irq_gate);
            let full = inner.rx_backlog.len() >= 64;
            (full, gate)
        };
        signal_irq(&gate);
        if last_stats.elapsed() >= Duration::from_secs(1) {
            last_stats = Instant::now();
            let inner = inner.lock().unwrap();
            write_net_stats(&inner);
        }
        if backlog_full {
            thread::sleep(Duration::from_millis(1));
            continue;
        }
        let Some(wake) = wake.as_ref() else {
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        let mut pfd = libc::pollfd {
            fd: wake.read,
            events: libc::POLLIN,
            revents: 0,
        };
        // vmnet_read has no timeout. This poll is the shutdown wake; the
        // proxy loop keeps its own 50 ms poll.
        let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            thread::sleep(Duration::from_millis(1));
            continue;
        }
        if rc == 0 || pfd.revents & libc::POLLIN == 0 {
            continue;
        }
        drain_rx_wake(wake.read);
        // Header: a read with no packet returns pktcnt 0. Cap the burst so
        // `running` is checked. Do not call vmnet_stop from this thread.
        for _ in 0..32 {
            if !running.load(Ordering::Relaxed) {
                break;
            }
            let Some(len) = vmnet_pull(iface_ptr.get(), &mut buf) else {
                break;
            };
            deliver_host_frame(&mut buf[..len], mac, &inner, &discovered);
        }
    }
}

// Only accept a complete DHCP ACK addressed to this NIC, never another VM's
// broadcast offer or an old host lease-file entry.
fn dhcp_guest_address(packet: &[u8], mac: [u8; 6]) -> Option<std::net::Ipv4Addr> {
    if packet.get(12..14)? != [0x08, 0x00] {
        return None;
    }
    let ip = packet.get(14..)?;
    let header_len = usize::from(*ip.first()? & 15) * 4;
    if ip[0] >> 4 != 4 || header_len < 20 || *ip.get(9)? != 17 {
        return None;
    }
    let total_len = u16::from_be_bytes([*ip.get(2)?, *ip.get(3)?]) as usize;
    let fragments = u16::from_be_bytes([*ip.get(6)?, *ip.get(7)?]);
    if fragments & 0x3fff != 0 {
        return None;
    }
    let udp = ip.get(..total_len)?.get(header_len..)?;
    if udp.get(..4)? != [0, 67, 0, 68] {
        return None;
    }
    let udp_len = u16::from_be_bytes([*udp.get(4)?, *udp.get(5)?]) as usize;
    let bootp = udp.get(..udp_len)?.get(8..)?;
    if bootp.get(..3)? != [2, 1, 6]
        || bootp.get(28..34)? != mac
        || bootp.get(236..240)? != [99, 130, 83, 99]
    {
        return None;
    }
    let mut options = bootp.get(240..)?;
    let mut ack = false;
    while let Some((&code, rest)) = options.split_first() {
        options = rest;
        if code == 255 {
            break;
        }
        if code == 0 {
            continue;
        }
        let (&len, rest) = options.split_first()?;
        let value = rest.get(..len as usize)?;
        options = rest.get(len as usize..)?;
        if code == 53 {
            ack = value == [5];
        }
    }
    let ip = std::net::Ipv4Addr::new(bootp[16], bootp[17], bootp[18], bootp[19]);
    (ack && !ip.is_unspecified() && !ip.is_broadcast() && !ip.is_multicast()).then_some(ip)
}

#[cfg(test)]
mod backend_tests {
    use super::*;

    #[test]
    fn control_queue_enables_second_pair_and_reset_returns_to_one() {
        let mem = Arc::new(GuestMemory::allocate(0, 0x8000).unwrap());
        let nic =
            VirtioNet::from_backend([0; 6], Arc::clone(&mem), Box::new(UserMockBackend::new()));
        nic.configure_queue_pairs(2).unwrap();
        assert_eq!(nic.num_queues(), 5);
        nic.set_driver_feature_word(0, (VIRTIO_NET_F_CTRL_VQ | VIRTIO_NET_F_MQ) as u32);
        nic.set_driver_feature_word(1, 1);
        nic.set_status(15);
        nic.set_bus_master(true);
        nic.update_queue(4, |q| {
            q.desc_table = 0x1000;
            q.avail_ring = 0x2000;
            q.used_ring = 0x3000;
            q.ready = true;
        });
        mem.write_u64(0x1000, 0x4000).unwrap();
        mem.write_u32(0x1008, 4).unwrap();
        mem.write_u16(0x100c, VRING_DESC_F_NEXT).unwrap();
        mem.write_u16(0x100e, 1).unwrap();
        mem.write_u64(0x1010, 0x4010).unwrap();
        mem.write_u32(0x1018, 1).unwrap();
        mem.write_u16(0x101c, VRING_DESC_F_WRITE).unwrap();
        mem.write(0x4000, &[4, 0, 2, 0]).unwrap();
        mem.write(0x4010, &[0xff]).unwrap();
        mem.write_u16(0x2002, 1).unwrap();
        assert!(nic.notify(4).0);
        assert_eq!(mem.read_u16(0x4010).unwrap(), 0);
        assert_eq!(nic.inner.lock().unwrap().active_pairs, 2);
        nic.set_status(0);
        assert_eq!(nic.inner.lock().unwrap().active_pairs, 1);
        assert!(!nic.queue(4).unwrap().ready);
    }

    #[test]
    fn reset_discards_firmware_queues_before_os_reinitializes_them() {
        let memory = Arc::new(GuestMemory::from_buffer(0, &vec![0; 0x4000]).unwrap());
        let mut inner = VirtioNetInner::new(
            [0; 6],
            memory,
            Box::new(UserMockBackend::new()),
            IrqGate::new(),
        );
        inner.status = VIRTIO_STATUS_DRIVER_OK;
        inner.driver_features = VIRTIO_F_VERSION_1;
        inner.queues[0].ready = true;
        inner.queues[0].size = 64;
        inner.queues[0].last_avail_idx = 4;
        inner.queues[0].used_idx = 4;
        inner.queues[1].ready = true;
        inner.queues[1].last_avail_idx = 2;
        inner.queues[1].used_idx = 2;
        inner.irq_gate.pending.store(true, Ordering::Relaxed);
        inner.rx_backlog.push_back(vec![1]);

        inner.reset();

        assert_eq!(inner.status, 0);
        assert_eq!(inner.driver_features, 0);
        for queue in [inner.queues[0], inner.queues[1]] {
            assert!(!queue.ready);
            assert_eq!(queue.size, NET_QUEUE_SIZE);
            assert_eq!(queue.last_avail_idx, 0);
            assert_eq!(queue.used_idx, 0);
            assert_eq!(queue.avail_ring, 0);
            assert_eq!(queue.used_ring, 0);
        }
        assert!(!inner.irq_gate.pending.load(Ordering::Relaxed));
        assert!(inner.rx_backlog.is_empty());
    }

    #[test]
    fn discovers_only_complete_ack_for_this_guest() {
        let mac = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
        let mut packet = vec![0; 14 + 20 + 8 + 244];
        packet[12..14].copy_from_slice(&[8, 0]);
        packet[14] = 0x45;
        packet[16..18].copy_from_slice(&272u16.to_be_bytes());
        packet[23] = 17;
        packet[34..40].copy_from_slice(&[0, 67, 0, 68, 0, 252]);
        packet[42..45].copy_from_slice(&[2, 1, 6]);
        packet[58..62].copy_from_slice(&[192, 168, 2, 2]);
        packet[70..76].copy_from_slice(&mac);
        packet[278..286].copy_from_slice(&[99, 130, 83, 99, 53, 1, 5, 255]);
        assert_eq!(
            dhcp_guest_address(&packet, mac),
            Some(std::net::Ipv4Addr::new(192, 168, 2, 2))
        );
        assert_eq!(dhcp_guest_address(&packet, [0; 6]), None);
        for end in 0..packet.len() {
            assert_eq!(dhcp_guest_address(&packet[..end], mac), None);
        }
        packet[284] = 2; // OFFER isn't an assigned lease.
        assert_eq!(dhcp_guest_address(&packet, mac), None);
    }

    #[test]
    fn failed_or_unknown_backends_do_not_become_mock() {
        let memory = Arc::new(GuestMemory::from_buffer(0, &vec![0; 0x4000]).unwrap());
        let dir = crate::test_support::TestDir::new();
        let missing = format!("tap:{}", dir.path("missing-tap").display());
        for mode in [missing.as_str(), "typo"] {
            assert!(VirtioNet::new([0; 6], memory.clone(), mode, None).is_err());
        }
        assert!(VirtioNet::new([0; 6], memory, "mock", None).is_ok());
    }

    #[test]
    fn vmnet_connect_refused_does_not_select_mock() {
        let memory = Arc::new(GuestMemory::from_buffer(0, &vec![0; 0x4000]).unwrap());
        let dir = crate::test_support::TestDir::new();
        let path = dir.path("vmnet.sock");
        let err = match VirtioNet::new(
            [0x52, 0x54, 0, 0x12, 0x34, 0x56],
            memory,
            "vmnet-proxy",
            Some(&path),
        ) {
            Err(err) => err,
            Ok(_) => panic!("vmnet-proxy attached without a service"),
        };
        assert!(err.contains("vmnet service is not listening"));
        assert!(!err.contains("Initialized user-mode mock"));
        assert!(err.starts_with("Cannot start vmnet:"));
    }

    #[test]
    fn gateway_dns_rewrite_keeps_dhcp_ack() {
        let mac = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
        let mut packet = vec![0u8; 292];
        packet[12..14].copy_from_slice(&[8, 0]);
        packet[14] = 0x45;
        packet[16..18].copy_from_slice(&278u16.to_be_bytes());
        packet[23] = 17;
        packet[34..40].copy_from_slice(&[0, 67, 0, 68, 1, 2]);
        packet[42..45].copy_from_slice(&[2, 1, 6]);
        packet[58..62].copy_from_slice(&[192, 168, 18, 20]);
        packet[70..76].copy_from_slice(&mac);
        packet[278..292].copy_from_slice(&[99, 130, 83, 99, 6, 4, 192, 168, 18, 1, 53, 1, 5, 255]);
        patch_dhcp_response(&mut packet);
        assert_eq!(
            dhcp_guest_address(&packet, mac),
            Some(std::net::Ipv4Addr::new(192, 168, 18, 20))
        );
        assert_eq!(&packet[284..288], &[1, 1, 1, 1]);
        assert_eq!(&packet[40..42], &[0, 0]);
    }

    #[test]
    fn status_zero_forgets_the_learned_dhcp_address() {
        let memory = Arc::new(GuestMemory::from_buffer(0, &vec![0; 0x1000]).unwrap());
        let net = VirtioNet::from_backend([0; 6], memory, Box::new(UserMockBackend::new()));
        *net.guest_address.lock().unwrap() = Some(std::net::Ipv4Addr::new(192, 168, 1, 9));
        net.set_status(0);
        assert!(net.guest_address.lock().unwrap().is_none());
    }
}

/// In-process shared and bridge RX. Only `192.168.x.1` moves to `1.1.1.1`.
/// The vmnet service uses `DhcpDnsScope::SharedBridge` on its own copy of the frame.
fn patch_dhcp_response(buf: &mut [u8]) {
    if crate::vmnet_proto::rewrite_dhcp_dns(buf, crate::vmnet_proto::DhcpDnsScope::GatewayOnly, &[
        std::net::Ipv4Addr::new(1, 1, 1, 1),
    ]) {
        crate::device_trace!(
            "[VirtIO-Net] Rewrote DHCP DNS server option from macOS host IP to 1.1.1.1"
        );
    }
}

impl Drop for VirtioNet {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
