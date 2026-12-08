//! Map guest RAM at GPA 0 and run a payload or OVMF. vCPU 0 is the BSP.
//! Extra vCPUs are created, then wait for INIT/SIPI outside `hv_vcpu_run`.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::Duration;

use vmm::cli::{self, DiskSpec, NetConfig};
use vmm::devices::MmioBus;
use vmm::devices::PioBus;
use vmm::devices::cmos::Cmos;
use vmm::devices::debugcon::DebugCon;
use vmm::devices::display::{self, Ramfb};
use vmm::devices::fw_cfg::{FwCfg, FwCfgPio};
use vmm::devices::i8042::I8042;
use vmm::devices::lapic::Lapic;
use vmm::devices::pci::PciHost;
use vmm::devices::pflash::CfiPflash;
use vmm::devices::pic::Pic;
use vmm::devices::pit::{Pit, PitTimer};
use vmm::devices::serial::{ConsoleHooks, HostConsole, Ns16550};
use vmm::devices::virtio::input::{HostInput, InputKind, VirtioInput};
use vmm::devices::virtio::gpu::{GpuMode,VirtioGpu};
use vmm::devices::virtio::vsock::{CidLease, VirtioVsock, VsockConfig};
use vmm::devices::virtio::block::VirtioBlock;
use vmm::devices::virtio::net::{VirtioNet, net_learns_dhcp};
use vmm::devices::virtio::p9::P9Core;
use vmm::devices::virtio::transport::VirtioPciDev;
use vmm::forward::{self, ForwardRule, PortForward};
use vmm::gpa::{self, GuestSpace};
use vmm::memory::GuestMemory;
use vmm::shared_fs::{ShareConfig, ShareTransport};
use vmm::terminal::{self, TerminalGuard};
use vmm::x86::{self, GUEST_RAM_BYTES, PAYLOAD_GPA};

use crate::hypervisor::*;
use crate::machine::Machine;
use crate::vcpu::{self, Entry, Kick, VcpuDone};

struct VmGuard;

impl Drop for VmGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = hv_vm_destroy();
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_payload(
    path: Option<PathBuf>,
    serial_log: Option<PathBuf>,
    cpus: u32,
    ram_mb: Option<u32>,
    disks: Vec<DiskSpec>,
    blk_queues: u32,
    net: NetConfig,
    forwards: Vec<ForwardRule>,
    share: Vec<ShareConfig>,
    vnc: Option<SocketAddr>,
    display: Option<(u32, u32)>,
) -> Vec<VcpuDone> {
    match run_payload_inner(
        path, serial_log, cpus, ram_mb, disks, blk_queues, net, forwards, share, vnc, display,
    ) {
        Ok(done) => done,
        Err(error) => vec![failed(error)],
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_uefi(
    firmware: PathBuf,
    serial_log: Option<PathBuf>,
    cpus: u32,
    ram_mb: Option<u32>,
    disks: Vec<DiskSpec>,
    blk_queues: u32,
    net: NetConfig,
    forwards: Vec<ForwardRule>,
    efi_vars: Option<PathBuf>,
    share: Vec<ShareConfig>,
    vnc: Option<SocketAddr>,
    display: Option<(u32, u32)>,
    gui: bool,
    balloon_target: Option<u32>,
    balloon_control: Option<PathBuf>,
    vsock: VsockConfig,
    gpu: GpuMode,
    virtio_input: bool,
    virtio_console: bool,
) -> Vec<VcpuDone> {
    match run_uefi_inner(
        firmware, serial_log, cpus, ram_mb, disks, blk_queues, net, forwards, efi_vars, share, vnc,
        display, gui, balloon_target, balloon_control, vsock, gpu, virtio_input, virtio_console,
    ) {
        Ok(done) => done,
        Err(error) => vec![failed(error)],
    }
}

fn failed(error: String) -> VcpuDone {
    VcpuDone {
        index: 0,
        exec_ns: None,
        error: Some(error),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_payload_inner(
    path: Option<PathBuf>,
    serial_log: Option<PathBuf>,
    cpus: u32,
    ram_mb: Option<u32>,
    disks: Vec<DiskSpec>,
    blk_queues: u32,
    net: NetConfig,
    forwards: Vec<ForwardRule>,
    share: Vec<ShareConfig>,
    vnc: Option<SocketAddr>,
    display: Option<(u32, u32)>,
) -> Result<Vec<VcpuDone>, String> {
    let n = cpu_count(cpus)?;
    let bytes = load_payload(path)?;
    let ram_bytes = match ram_mb {
        Some(mb) => cli::ram_bytes(mb)?,
        None => GUEST_RAM_BYTES,
    };
    // Tables have to fit under the stack page. Reject before the guest allocation.
    x86::identity_map_fits(ram_bytes as u64)?;
    let mem = Arc::new(GuestMemory::allocate(0, ram_bytes)?);
    let cr3 = x86::install_identity_map(&mem)?;
    x86::write_gdt_tss(&mem)?;
    let entry = PAYLOAD_GPA;
    if entry as usize + bytes.len() > mem.size() {
        return Err("payload does not fit in guest RAM".into());
    }
    mem.write(entry, &bytes)?;
    // A missing image, forward bind, NIC, share, or VNC port must not call hv_vm_create.
    let blocks = load_blocks(&mem, &disks, blk_queues)?;
    let (nic, _forwards) = attach_net(&mem, &net, &forwards)?;
    let share = open_share(&mem, share)?;
    let _vnc = if let Some(addr) = vnc {
        let (width, height) = display.unwrap_or((display::FB_WIDTH, display::FB_HEIGHT));
        let ramfb = Arc::new(Ramfb::reserve(ram_bytes as u64, width, height)?);
        let cfg = ramfb.config();
        eprintln!(
            "[Cube] ramfb {}x{} stride {} at GPA {:#x}",
            cfg.width, cfg.height, cfg.stride, cfg.gpa
        );
        Some(display::vnc::spawn(Arc::clone(&mem), ramfb, addr, None)?)
    } else {
        None
    };
    let pci = assemble_pci(blocks, nic, share, false)?;
    let gsis = pci.as_ref().map(PciHost::intx_gsis).unwrap_or_default();

    let _vm = create_vm(&mem)?;
    let slot: Arc<OnceLock<Weak<Machine>>> = Arc::new(OnceLock::new());
    let serial = open_serial(serial_log.as_deref(), &slot)?;
    let (kicks, lapics) = vcpu_parts(n);
    let machine = Arc::new(Machine::new(
        GuestSpace::new(Arc::clone(&mem), None),
        standard_pio(serial.clone(), Arc::new(Pit::new())),
        MmioBus::new(),
        pci,
        None,
        false,
        lapics,
        kicks.clone(),
    ));
    let _ = slot.set(Arc::downgrade(&machine));
    machine.wire_uart_irq(&serial);
    machine.wire_net_irq();
    machine.wire_xhci_irq();
    idle_intx(&machine, &gsis);
    boot_cpus(machine, kicks, serial, Entry::Payload { cr3 })
}

#[allow(clippy::too_many_arguments)]
fn run_uefi_inner(
    firmware: PathBuf,
    serial_log: Option<PathBuf>,
    cpus: u32,
    ram_mb: Option<u32>,
    disks: Vec<DiskSpec>,
    blk_queues: u32,
    net: NetConfig,
    forwards: Vec<ForwardRule>,
    efi_vars: Option<PathBuf>,
    share: Vec<ShareConfig>,
    vnc: Option<SocketAddr>,
    display: Option<(u32, u32)>,
    gui: bool,
    balloon_target: Option<u32>,
    balloon_control: Option<PathBuf>,
    vsock: VsockConfig,
    gpu: GpuMode,
    virtio_input: bool,
    virtio_console: bool,
) -> Result<Vec<VcpuDone>, String> {
    let n = cpu_count(cpus)?;
    let code_bytes =
        std::fs::read(&firmware).map_err(|e| format!("reading {}: {e}", firmware.display()))?;
    if code_bytes.len() != gpa::CODE_FLASH_SIZE as usize {
        return Err(format!(
            "{} is {} bytes, want {}",
            firmware.display(),
            code_bytes.len(),
            gpa::CODE_FLASH_SIZE
        ));
    }
    let sibling = firmware.with_file_name("OVMF_VARS.fd");
    let template_path = if sibling.is_file() { sibling } else { PathBuf::from("firmware/OVMF_VARS.fd") };
    let template = std::fs::read(&template_path)
        .map_err(|e| format!("reading {}: {e}", template_path.display()))?;
    if template.len() != gpa::VARS_FLASH_SIZE as usize {
        return Err(format!(
            "{} is {} bytes, want {}",
            template_path.display(),
            template.len(),
            gpa::VARS_FLASH_SIZE
        ));
    }
    // First boot copies the template. Later boots reopen this same file.
    let store = cli::efi_store_path(efi_vars.as_deref(), &disks);
    eprintln!("[Cube] EFI variable store {}", store.display());
    let flash = CfiPflash::open(&store, template, 4096)?;

    let ram_bytes = cli::ram_bytes(ram_mb.unwrap_or(cli::DEFAULT_RAM_MB))?;
    let ram = Arc::new(GuestMemory::allocate_pc(ram_bytes)?);
    let code = Arc::new(GuestMemory::from_buffer(gpa::CODE_FLASH_BASE, &code_bytes)?);
    // A missing image, forward bind, NIC, share, or VNC port must not call hv_vm_create.
    let blocks = load_blocks(&ram, &disks, blk_queues)?;
    let (nic, _forwards) = attach_net(&ram, &net, &forwards)?;
    let share = open_share(&ram, share)?;
    let (width, height) = display.unwrap_or((display::FB_WIDTH, display::FB_HEIGHT));
    let ramfb = Arc::new(Ramfb::reserve(ram.low_size() as u64, width, height)?);
    // Pointer exists only with --vnc or --gui. Serial-only and payload boots stay without xHCI.
    let tablet = (u16::try_from(width).map_err(|_| "tablet width overflow")?,
                  u16::try_from(height).map_err(|_| "tablet height overflow")?);
    let slot: Arc<OnceLock<Weak<Machine>>> = Arc::new(OnceLock::new());
    let xhci = if (vnc.is_some() || gui) && !virtio_input {
        Some(Arc::new(Mutex::new(vmm::devices::usb::xhci::XhciController::new(
            vmm::devices::pci::XHCI_GSI, Arc::clone(&ram), tablet.0, tablet.1))))
    } else { None };
    let input: Option<Arc<dyn HostInput>> = if virtio_input {
        let slot = Arc::clone(&slot);
        Some(Arc::new(move |event| {
            if let Some(machine) = slot.get().and_then(Weak::upgrade) { machine.host_input(event); }
        }))
    } else { xhci.clone().map(|usb| usb as Arc<dyn HostInput>) };
    // `_vnc` stays live across `boot_cpus` so Drop joins the worker on this thread.
    let _vnc = match vnc {
        Some(addr) => Some(display::vnc::spawn(
            Arc::clone(&ram),
            Arc::clone(&ramfb),
            addr,
            input.clone(),
        )?),
        None => None,
    };
    let mut pci = assemble_pci(blocks, nic, share, true)?.expect("UEFI always has a PCI host");
    pci.add_rng(vmm::devices::virtio::rng::VirtioRng::new(Arc::clone(&ram)))?;
    let serial = open_serial(serial_log.as_deref(), &slot)?;
    if virtio_console {
        pci.add_console(vmm::devices::virtio::console::VirtioConsole::new(ram.clone(), serial.clone()));
        let slot = slot.clone();
        serial.set_console_input(Arc::new(move |data,size| {
            slot.get().and_then(Weak::upgrade).is_some_and(|machine| machine.console_input(data,size))
        }));
    }
    if virtio_input {
        pci.add_input(VirtioInput::new(InputKind::Keyboard, ram.clone()),
            VirtioInput::new(InputKind::Tablet { abs_max_x: tablet.0, abs_max_y: tablet.1 }, ram.clone()));
    }
    if gpu == GpuMode::Virtio {
        let frames = ramfb.enable_gpu(width, height);
        pci.add_gpu(VirtioGpu::new(Arc::clone(&ram), width, height, frames));
    }
    let mut vsock_irq = None;
    let _cid_lease = if vsock.enabled() {
        let home = std::env::home_dir().ok_or("cannot locate user's home for vsock CID lease")?;
        let dir = home.join("Library/Application Support/cube/vsock");
        let lease = match vsock.cid {
            Some(cid) => CidLease::acquire(&dir, cid)?,
            None => CidLease::allocate(&dir)?,
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let device = VirtioVsock::open(Some(sender), Arc::clone(&ram), lease.cid(), vsock.maps, vsock.listen)?;
        pci.add_vsock(device);
        vsock_irq = Some(receiver);
        eprintln!("[Cube] virtio-vsock CID {}", lease.cid());
        Some(lease)
    } else { None };
    let mut balloon_state = None;
    if let Some(target) = balloon_target {
        let start = ramfb.reserved_base();
        let balloon = vmm::devices::virtio::balloon::VirtioBalloon::new(
            Arc::clone(&ram), target, start..start + ramfb.reserved_len());
        balloon_state = Some(balloon.control_state());
        pci.add_balloon(balloon);
    }
    if let Some(ctrl) = xhci.clone() {
        pci.add_xhci(ctrl)?;
        eprintln!(
            "[Cube] xHCI HID keyboard and tablet at 00:0a.0 INTx GSI {}",
            vmm::devices::pci::XHCI_GSI
        );
    }
    let gsis = pci.intx_gsis();
    let mut tables = vmm::acpi::build_with_prt(cpus, ram_bytes as u64, &pci.prt());
    tables.e820 = vmm::acpi::e820_reserving(
        ram_bytes as u64,
        ramfb.reserved_base(),
        ramfb.reserved_len(),
    );
    let cfg_now = ramfb.config();
    eprintln!(
        "[Cube] ramfb {}x{} stride {} at GPA {:#x}",
        cfg_now.width, cfg_now.height, cfg_now.stride, cfg_now.gpa
    );
    // Held until this function returns, including `boot_cpus`, so Drop releases
    // keys. The window reads `Ramfb::config` per frame and does not borrow PciHost.
    let _attachment = if gui {
        input.map(|ctrl| crate::native::attach(Arc::clone(&ram), Arc::clone(&ramfb), ctrl, tablet))
    } else {
        None
    };
    let files = [
        ("etc/e820", tables.e820.as_slice()),
        ("etc/acpi/rsdp", tables.rsdp.as_slice()),
        ("etc/acpi/tables", tables.tables.as_slice()),
        ("etc/table-loader", tables.loader.as_slice()),
    ];
    let cfg = if gpu == GpuMode::None {
        FwCfg::from_files(Arc::clone(&ram), &files)
    } else {
        FwCfg::from_files_with_ramfb(Arc::clone(&ram), &files, ramfb)
    };

    let _vm = create_vm(&ram)?;
    let rx = HV_MEMORY_READ | HV_MEMORY_EXEC;
    let map_rx = unsafe { hv_vm_map(code.host_ptr().cast(), code.guest_base(), code.size(), rx) };
    if map_rx == HV_BAD_ARGUMENT {
        // Some 10.15 builds reject a mapping that was never writable.
        check_hv(unsafe {
            hv_vm_map(
                code.host_ptr().cast(),
                code.guest_base(),
                code.size(),
                rx | HV_MEMORY_WRITE,
            )
        })
        .map_err(|e| format!("hv_vm_map code: {e}"))?;
        check_hv(unsafe { hv_vm_protect(code.guest_base(), code.size(), rx) })
            .map_err(|e| format!("hv_vm_protect code: {e}"))?;
        eprintln!("[Cube] code flash mapped RWX then protected read|exec");
    } else {
        check_hv(map_rx).map_err(|e| format!("hv_vm_map code: {e}"))?;
    }


    if gui {
        // `hv_vcpu_run` does not return for `request_shutdown` alone. The UART
        // hook interrupts; closing the window has to do the same, and must not
        // join the worker (that join is on the main thread).
        let slot_stop = Arc::clone(&slot);
        crate::native::set_stop_hook(Arc::new(move || {
            terminal::request_shutdown();
            if let Some(machine) = slot_stop.get().and_then(|weak| weak.upgrade()) {
                machine.stop_cpus();
            }
        }));
    }
    let (kicks, lapics) = vcpu_parts(n);
    let pit = Arc::new(Pit::new());
    let mut pio = standard_pio(serial.clone(), Arc::clone(&pit));
    // DMA low is a dword at 0x518, so the window runs through 0x51B.
    pio.register(0x510, 12, Arc::new(FwCfgPio::new(cfg)));
    pio.register(0x70, 2, Arc::new(Cmos::new(ram_bytes as u64)));
    let kbd = Arc::new(I8042::with_pit(Arc::clone(&pit)));
    pio.register(0x60, 5, kbd.clone());
    let mut mmio = MmioBus::new();
    mmio.register(gpa::VARS_FLASH_BASE, gpa::VARS_FLASH_SIZE, Box::new(flash));
    let machine = Arc::new(Machine::new(
        GuestSpace::new(ram, Some(code)),
        pio,
        mmio,
        Some(pci),
        Some(kbd),
        true,
        lapics,
        kicks.clone(),
    ));
    let _ = slot.set(Arc::downgrade(&machine));
    machine.wire_uart_irq(&serial);
    machine.wire_net_irq();
    machine.wire_xhci_irq();
    idle_intx(&machine, &gsis);
    let timer_machine = Arc::downgrade(&machine);
    let _pit_timer = PitTimer::start(pit, move || {
        if let Some(machine) = timer_machine.upgrade() {
            machine.set_gsi(2, true);
            machine.set_gsi(2, false);
        }
    })?;
    if let Some(receiver) = vsock_irq {
        let machine = Arc::downgrade(&machine);
        thread::Builder::new().name("vsock-pci-irq".into()).spawn(move || {
            while receiver.recv().is_ok() {
                let Some(machine) = machine.upgrade() else { break };
                machine.vsock_irq();
            }
        }).map_err(|e| format!("start vsock interrupt thread: {e}"))?;
    }
    let _balloon_controller = if let (Some(path), Some(state)) = (balloon_control, balloon_state) {
        let machine = Arc::downgrade(&machine);
        Some(vmm::devices::virtio::balloon::BalloonController::start(path, state, move || {
            if let Some(machine) = machine.upgrade() { machine.balloon_config_change(); }
        })?)
    } else { None };
    boot_cpus(machine, kicks, serial, Entry::Firmware)
}

fn load_blocks(
    mem: &Arc<GuestMemory>,
    disks: &[DiskSpec],
    blk_queues: u32,
) -> Result<Vec<VirtioBlock>, String> {
    let mut blocks = Vec::with_capacity(disks.len());
    for (i, disk) in disks.iter().enumerate() {
        let serial = format!("vtbd{i}");
        let path = disk
            .path
            .to_str()
            .ok_or_else(|| format!("disk path is not utf-8: {}", disk.path.display()))?;
        let mut block = if disk.cow {
            VirtioBlock::from_cow(path, &format!("{path}.cow"), 0, &serial, Arc::clone(mem))?
        } else {
            VirtioBlock::from_raw(path, disk.read_only, 0, &serial, Arc::clone(mem))?
        };
        block.configure_queues(blk_queues)?;
        blocks.push(block);
    }
    Ok(blocks)
}

fn attach_net(
    mem: &Arc<GuestMemory>,
    net: &NetConfig,
    forwards: &[ForwardRule],
) -> Result<(Option<VirtioNet>, Vec<PortForward>), String> {
    if net.ssh_port.is_some() && !net_learns_dhcp(&net.mode) {
        return Err("--ssh-port requires a DHCP-capable vmnet/bridge NIC; use --forward for an explicit destination".into());
    }
    let mut running = Vec::new();
    for rule in forwards {
        running.push(forward::start_port_forward(rule)?);
    }
    if net.mode == "none" {
        return Ok((None, running));
    }
    let nic = VirtioNet::new(net.mac, Arc::clone(mem), &net.mode, net.socket.as_deref())?;
    nic.configure_queue_pairs(net.queue_pairs)?;
    if let Some(port) = net.ssh_port {
        running.push(forward::start_ssh_forward(port, nic.guest_address())?);
    }
    Ok((Some(nic), running))
}

fn open_share(
    mem: &Arc<GuestMemory>,
    share: Vec<ShareConfig>,
) -> Result<Vec<Box<dyn VirtioPciDev>>, String> {
    share
        .iter()
        .map(|config| -> Result<Box<dyn VirtioPciDev>, String> {
            Ok(match config.transport {
                ShareTransport::P9 => Box::new(P9Core::open(config, Arc::clone(mem))?),
                ShareTransport::VirtioFs => Box::new(vmm::devices::virtio::fs::VirtioFs::open(
                    config,
                    Arc::clone(mem),
                )?),
            })
        })
        .collect()
}

fn assemble_pci(
    blocks: Vec<VirtioBlock>,
    net: Option<VirtioNet>,
    share: Vec<Box<dyn VirtioPciDev>>,
    always: bool,
) -> Result<Option<PciHost>, String> {
    if !always && blocks.is_empty() && net.is_none() && share.is_empty() {
        return Ok(None);
    }
    let mut pci = PciHost::new();
    for block in blocks {
        pci.add_block(block)?;
    }
    if let Some(net) = net {
        pci.add_net(net)?;
    }
    for p9 in share {
        pci.add_share(p9)?;
    }
    Ok(Some(pci))
}

/// PCI INTx is active-low. Park each line high while the pin is still masked.
fn idle_intx(machine: &Machine, gsis: &[u32]) {
    for &gsi in gsis {
        machine.set_gsi(gsi, true);
    }
}

fn cpu_count(cpus: u32) -> Result<usize, String> {
    if !(1..=16).contains(&cpus) {
        return Err("--cpus must be from 1 to 16".into());
    }
    Ok(cpus as usize)
}

fn create_vm(mem: &GuestMemory) -> Result<VmGuard, String> {
    check_hv(unsafe { hv_vm_create(HV_VM_DEFAULT) }).map_err(|e| {
        format!("{e} (codesign --entitlements entitlements.plist --force -s - target/debug/cube)")
    })?;
    let guard = VmGuard;
    check_hv(unsafe {
        hv_vm_map(
            mem.host_ptr().cast(),
            mem.guest_base(),
            mem.low_size(),
            HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC,
        )
    })
    .map_err(|e| format!("hv_vm_map: {e}"))?;
    if mem.low_size() < mem.size() {
        check_hv(unsafe {
            hv_vm_map(mem.host_ptr().add(mem.low_size()).cast(), vmm::memory::HIGH_RAM_BASE,
                mem.size() - mem.low_size(), HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC)
        }).map_err(|e| format!("hv_vm_map above 4 GiB: {e}"))?;
    }
    Ok(guard)
}

fn vcpu_parts(n: usize) -> (Vec<Arc<Kick>>, Vec<Mutex<Lapic>>) {
    let mut kicks = Vec::with_capacity(n);
    let mut lapics = Vec::with_capacity(n);
    for i in 0..n {
        kicks.push(Arc::new(if i == 0 { Kick::bsp() } else { Kick::ap() }));
        lapics.push(Mutex::new(Lapic::new(i as u32)));
    }
    (kicks, lapics)
}

fn open_serial(
    serial_log: Option<&Path>,
    slot: &Arc<OnceLock<Weak<Machine>>>,
) -> Result<Arc<Ns16550>, String> {
    let slot_shutdown = Arc::clone(slot);
    let slot_kick = Arc::clone(slot);
    Ok(Arc::new(Ns16550::new(
        serial_log,
        ConsoleHooks {
            on_shutdown: Arc::new(move || {
                terminal::request_shutdown();
                if let Some(machine) = slot_shutdown.get().and_then(|weak| weak.upgrade()) {
                    machine.stop_cpus();
                }
            }),
            on_kick: Arc::new(move || {
                if let Some(machine) = slot_kick.get().and_then(|weak| weak.upgrade()) {
                    machine.on_console_kick();
                }
            }),
        },
    )?))
}

fn standard_pio(serial: Arc<Ns16550>, pit: Arc<Pit>) -> PioBus {
    let mut pio = PioBus::new();
    pio.register(0x3f8, 8, serial);
    pio.register(0x20, 2, Arc::new(Pic::new()));
    pio.register(0xa0, 2, Arc::new(Pic::new()));
    pio.register(0x40, 4, pit);
    pio.register(0x402, 1, Arc::new(DebugCon));
    pio
}

fn boot_cpus(
    machine: Arc<Machine>,
    kicks: Vec<Arc<Kick>>,
    serial: Arc<Ns16550>,
    entry: Entry,
) -> Result<Vec<VcpuDone>, String> {
    let mut console = HostConsole::start(serial);
    let _raw = TerminalGuard::enter_raw_mode();
    terminal::install_shutdown_handlers();
    // A close during firmware load sets the flag before any vCPU exists.
    // APs park on `boot.stop`, which `request_shutdown` does not set.
    if terminal::shutdown_requested() {
        machine.stop_cpus();
    }

    let n = kicks.len();
    let sample_stop = Arc::new(AtomicBool::new(false));
    let sample_thread = if std::env::var_os("VMM_SAMPLE").is_some() {
        let sample_kicks: Vec<_> = kicks.iter().cloned().collect();
        let stop = Arc::clone(&sample_stop);
        Some(
            thread::Builder::new()
                .name("vmm-sample".into())
                .spawn(move || {
                    while !stop.load(Ordering::Acquire) && !terminal::shutdown_requested() {
                        thread::sleep(Duration::from_secs(1));
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        for kick in &sample_kicks {
                            kick.signal();
                        }
                    }
                })
                .map_err(|e| format!("spawn sample thread: {e}"))?,
        )
    } else {
        None
    };
    let mut handles = Vec::with_capacity(n);
    for (i, kick) in kicks.into_iter().enumerate() {
        let machine_thread = Arc::clone(&machine);
        match thread::Builder::new()
            .name(format!("vmm-vcpu-{i}"))
            .spawn(move || vcpu::run(i, kick, machine_thread, entry))
        {
            Ok(handle) => handles.push(handle),
            Err(e) => {
                machine.stop_cpus();
                sample_stop.store(true, Ordering::Release);
                for handle in handles {
                    let _ = handle.join();
                }
                machine.join_net_worker();
                return Err(format!("spawn vCPU thread: {e}"));
            }
        }
    }

    let mut dones = Vec::with_capacity(n);
    for (i, handle) in handles.into_iter().enumerate() {
        match handle.join() {
            Ok(done) => dones.push(done),
            Err(_) => {
                machine.stop_cpus();
                dones.push(VcpuDone {
                    index: i as u32,
                    exec_ns: None,
                    error: Some("vCPU thread panicked".into()),
                });
            }
        }
    }
    sample_stop.store(true, Ordering::Release);
    if let Some(thread) = sample_thread {
        let _ = thread.join();
    }
    console.stop();
    // Join while this Arc is still held, so Machine::drop cannot run on the
    // RX thread that the hook upgrades.
    machine.join_net_worker();
    Ok(dones)
}

fn load_payload(path: Option<PathBuf>) -> Result<Vec<u8>, String> {
    let bytes = if let Some(path) = path {
        std::fs::read(&path).map_err(|e| format!("reading {}: {e}", path.display()))?
    } else {
        include_bytes!(concat!(env!("OUT_DIR"), "/payload.bin")).to_vec()
    };
    if bytes.is_empty() {
        return Err("payload is empty".into());
    }
    Ok(bytes)
}
