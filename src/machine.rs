//! Shared devices for every vCPU. Hypervisor calls stay in `vcpu`.

use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::Instant;

use vmm::devices::i8042::I8042;
use vmm::devices::ioapic::{IOAPIC_MMIO, IOAPIC_MMIO_LEN, IoApic, IoapicMsg};
use vmm::devices::lapic::{
    DeliveryMode, LAPIC_MMIO, LAPIC_MMIO_LEN, Lapic, LapicEffect, Peer, logical_match,
};
use vmm::devices::pci::{PciAction, PciHost, PciIrq, XHCI_GSI, deliver_intx_then_send};
use vmm::devices::usb::xhci::XhciController;
use vmm::devices::{MmioBus, MmioDevice, PioBus};
use vmm::gpa::GuestSpace;
use vmm::terminal::host_log;

use crate::vcpu::Kick;

pub struct Machine {
    pub space: GuestSpace,
    pub pio: PioBus,
    mmio: Mutex<MmioBus>,
    pci: Option<Mutex<PciHost>>,
    i8042: Option<Arc<I8042>>,
    pub firmware: bool,
    /// Serializes PCI INTx state transitions from vCPUs and asynchronous
    /// device workers. PCI returns level deltas while locked, but delivery to
    /// the IOAPIC happens after dropping that lock; without this gate, two
    /// concurrent callers can deliver their captured levels out of order.
    intx_delivery: Mutex<()>,
    ioapic: Mutex<IoApic>,
    lapics: Vec<Mutex<Lapic>>,
    kicks: Vec<Arc<Kick>>,
}

impl Machine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        space: GuestSpace,
        pio: PioBus,
        mmio: MmioBus,
        pci: Option<PciHost>,
        i8042: Option<Arc<I8042>>,
        firmware: bool,
        lapics: Vec<Mutex<Lapic>>,
        kicks: Vec<Arc<Kick>>,
    ) -> Self {
        Self {
            space,
            pio,
            mmio: Mutex::new(mmio),
            pci: pci.map(Mutex::new),
            i8042,
            firmware,
            intx_delivery: Mutex::new(()),
            ioapic: Mutex::new(IoApic::new()),
            lapics,
            kicks,
        }
    }

    pub fn cpus(&self) -> u32 {
        self.lapics.len() as u32
    }

    pub fn cr8_read(&self, cpu: usize) -> u64 {
        u64::from(self.lapics[cpu].lock().unwrap().tpr() >> 4)
    }

    pub fn cr8_write(&self, cpu: usize, value: u64) {
        self.lapics[cpu]
            .lock()
            .unwrap()
            .set_tpr(((value as u32) & 0xf) << 4);
    }

    pub fn pio_read(&self, port: u16, size: usize) -> Result<u64, String> {
        if let Some(pci) = &self.pci
            && let Some(value) = pci.lock().unwrap().try_in(port, size)
        {
            return Ok(value);
        }
        match self.pio.read(port, size) {
            Ok(value) => Ok(value),
            Err(_) if self.firmware => {
                trace_unhandled_pio(port, false, 0, size);
                Ok(pio_ones(size))
            }
            Err(e) => Err(e),
        }
    }

    pub fn pio_write(&self, port: u16, data: u64, size: usize) -> Result<(), String> {
        if let Some(pci) = &self.pci {
            let action = {
                let _delivery = self.intx_delivery.lock().unwrap();
                let mut pci = pci.lock().unwrap();
                if !pci.try_out(port, data, size) {
                    None
                } else {
                    let action = pci.take_action();
                    let irqs = pci.take_intx();
                    let link = pci.take_xhci_link();
                    drop(pci);
                    if let Some(link) = link {
                        link.apply();
                    }
                    self.deliver_intx(irqs);
                    Some(action)
                }
            };
            if let Some(action) = action {
                self.apply_pci(action);
                return Ok(());
            }
        }
        match self.pio.write(port, data, size) {
            Ok(()) => {
                if self.i8042.as_ref().is_some_and(|kbd| kbd.take_reboot()) {
                    host_log(format_args!("[Cube] 8042 reset"));
                    vmm::terminal::request_reboot();
                    self.stop_cpus();
                }
                Ok(())
            }
            Err(_) if self.firmware => {
                trace_unhandled_pio(port, true, data, size);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn apply_pci(&self, action: PciAction) {
        match action {
            PciAction::None => {}
            PciAction::Shutdown => {
                host_log(format_args!("[Cube] PM1 shutdown"));
                self.stop_cpus();
            }
            PciAction::Reboot => {
                host_log(format_args!("[Cube] port 0xCF9 reset"));
                vmm::terminal::request_reboot();
                self.stop_cpus();
            }
        }
    }

    pub fn set_gsi(&self, gsi: u32, high: bool) {
        let msgs = self.ioapic.lock().unwrap().set_level(gsi, high);
        self.route(msgs);
    }

    /// Drop the PCI lock before the I/O APIC. `high` is the electrical level.
    fn deliver_intx(&self, irqs: Vec<PciIrq>) {
        for irq in irqs {
            self.set_gsi(irq.gsi, irq.high);
        }
    }

    pub fn wire_uart_irq(self: &std::sync::Arc<Self>, serial: &vmm::devices::serial::Ns16550) {
        let weak: Weak<Machine> = std::sync::Arc::downgrade(self);
        serial.set_irq_notify(std::sync::Arc::new(move |high| {
            if let Some(machine) = weak.upgrade() {
                machine.set_gsi(4, high);
            }
        }));
    }

    /// Install network RX and disk completion hooks, then latch pending work. The hook
    /// is stored while `PciHost` is locked and invoked only after that lock drops.
    pub fn wire_net_irq(self: &Arc<Self>) {
        let Some(pci) = &self.pci else {
            return;
        };
        let weak = Arc::downgrade(self);
        let hook: vmm::devices::virtio::net::NetIrqHook = Arc::new(move || {
            if let Some(machine) = weak.upgrade() {
                machine.kick_net_irq();
            }
        });
        pci.lock().unwrap().set_net_hook(hook);
        self.kick_net_irq();
    }

    /// The hook calls `set_gsi` and must not take `PciHost`: VNC holds the
    /// controller across a HID update and may raise the pin from that lock.
    pub fn wire_xhci_irq(self: &Arc<Self>) {
        let Some(pci) = &self.pci else {
            return;
        };
        let Some(ctrl) = pci.lock().unwrap().xhci_controller() else {
            return;
        };
        let weak = Arc::downgrade(self);
        lock_xhci(&ctrl).set_irq_hook(Arc::new(move |pin_high| {
            if let Some(machine) = weak.upgrade() {
                machine.set_gsi(XHCI_GSI, pin_high);
            }
        }));
    }

    /// Stop the RX thread while this `Arc` is still alive. `Drop` cannot do
    /// that when the hook's upgrade is the last owner: that runs on the RX
    /// thread and `JoinHandle::join` would wait for itself.
    pub fn join_net_worker(&self) {
        let worker = self.take_net_worker();
        join_foreign_worker(worker);
        let workers = self.pci.as_ref().map(|pci| pci.lock().unwrap().take_block_workers()).unwrap_or_default();
        for worker in workers { join_foreign_worker(Some(worker)); }
    }

    fn take_net_worker(&self) -> Option<JoinHandle<()>> {
        // Release PciHost before the caller joins. The hook locks it.
        self.pci
            .as_ref()
            .and_then(|pci| pci.lock().unwrap().take_net_worker())
    }

    pub fn console_input(&self, data: &[u8], size: Option<(u16,u16)>) -> bool {
        let Some(pci) = &self.pci else { return false };
        let _delivery = self.intx_delivery.lock().unwrap();
        let (accepted,irqs) = pci.lock().unwrap().console_input(data,size);
        self.deliver_intx(irqs);
        accepted
    }
    pub fn host_input(&self, event: vmm::devices::virtio::input::HostEvent) {
        if let Some(pci) = &self.pci {
            let _delivery = self.intx_delivery.lock().unwrap();
            let irqs = pci.lock().unwrap().host_input(event);
            self.deliver_intx(irqs);
        }
    }
    pub fn vsock_irq(&self) {
        if let Some(pci) = &self.pci {
            let _delivery = self.intx_delivery.lock().unwrap();
            let irqs = pci.lock().unwrap().latch_vsock_irq();
            self.deliver_intx(irqs);
        }
    }

    pub fn balloon_config_change(&self) {
        if let Some(pci) = &self.pci {
            let _delivery = self.intx_delivery.lock().unwrap();
            let irqs = pci.lock().unwrap().balloon_config_change();
            self.deliver_intx(irqs);
        }
    }

    fn kick_net_irq(&self) {
        let Some(pci) = &self.pci else {
            return;
        };
        let _delivery = self.intx_delivery.lock().unwrap();
        let irqs = pci.lock().unwrap().latch_net_irq();
        self.deliver_intx(irqs);
    }

    pub fn expire_timer(&self, cpu: usize) {
        self.lapics[cpu].lock().unwrap().expire_timer();
    }

    pub fn timer_remaining_ns(&self, cpu: usize) -> Option<u64> {
        let mut lapic = self.lapics[cpu].lock().unwrap();
        let now = mono_ns();
        lapic.poll(now);
        lapic.remaining_ns(now)
    }

    pub fn has_deliverable(&self, cpu: usize) -> bool {
        self.lapics[cpu]
            .lock()
            .unwrap()
            .highest_deliverable()
            .is_some()
    }

    pub fn accept_irq(&self, cpu: usize) -> Option<u8> {
        self.lapics[cpu].lock().unwrap().accept()
    }

    pub fn requeue_irq(&self, cpu: usize, vector: u8) {
        self.lapics[cpu].lock().unwrap().requeue(vector);
    }

    pub fn stop_cpus(&self) {
        vmm::terminal::request_shutdown();
        for kick in &self.kicks {
            kick.request_stop();
            kick.signal();
        }
    }

    /// UART wake. A shutdown byte must also unstick vCPUs parked outside `hv_vcpu_run`.
    pub fn on_console_kick(&self) {
        if vmm::terminal::shutdown_requested() {
            self.stop_cpus();
        } else {
            for kick in &self.kicks {
                kick.signal();
            }
        }
    }

    pub fn mmio_read(&self, cpu: usize, gpa: u64, size: usize) -> Result<u64, String> {
        if (in_range(gpa, LAPIC_MMIO, LAPIC_MMIO_LEN)
            || in_range(gpa, IOAPIC_MMIO, IOAPIC_MMIO_LEN))
            && size != 4
        {
            return Err(format!("MMIO read width {size} at {gpa:#x}"));
        }
        if in_range(gpa, LAPIC_MMIO, LAPIC_MMIO_LEN) {
            let off = (gpa - LAPIC_MMIO) as u32;
            let value = self.lapics[cpu].lock().unwrap().read32(off, mono_ns());
            return Ok(value as u64);
        }
        if in_range(gpa, IOAPIC_MMIO, IOAPIC_MMIO_LEN) {
            let off = (gpa - IOAPIC_MMIO) as u32;
            return Ok(self.ioapic.lock().unwrap().read32(off) as u64);
        }
        if let Ok(value) = self.mmio.lock().unwrap().read(gpa, size) {
            return Ok(value);
        }
        if let Some(value) = self.pci_bar_read(gpa, size) {
            return Ok(value);
        }
        if self.firmware {
            note_unmapped_mmio(gpa);
            return Ok(match size {
                1 => 0xff,
                2 => 0xffff,
                4 => 0xffff_ffff,
                _ => 0xffff_ffff_ffff_ffff,
            });
        }
        Err(format!("MMIO read at unmapped {gpa:#x}"))
    }

    pub fn mmio_write(&self, cpu: usize, gpa: u64, value: u64, size: usize) -> Result<(), String> {
        if (in_range(gpa, LAPIC_MMIO, LAPIC_MMIO_LEN)
            || in_range(gpa, IOAPIC_MMIO, IOAPIC_MMIO_LEN))
            && size != 4
        {
            return Err(format!(
                "MMIO write width {size} at {gpa:#x} val {value:#x}"
            ));
        }
        if !(in_range(gpa, LAPIC_MMIO, LAPIC_MMIO_LEN)
            || in_range(gpa, IOAPIC_MMIO, IOAPIC_MMIO_LEN))
        {
            if self.mmio.lock().unwrap().write(gpa, value, size).is_ok() {
                return Ok(());
            }
            if self.pci_bar_write(gpa, value, size) {
                return Ok(());
            }
            if self.firmware {
                note_unmapped_mmio(gpa);
                return Ok(());
            }
            return Err(format!("MMIO write at unmapped {gpa:#x}"));
        }
        let value = value as u32;
        if in_range(gpa, LAPIC_MMIO, LAPIC_MMIO_LEN) {
            let off = (gpa - LAPIC_MMIO) as u32;
            let peers = self.peers();
            let effect = self.lapics[cpu]
                .lock()
                .unwrap()
                .write32(off, value, mono_ns());
            match effect {
                LapicEffect::None => {}
                LapicEffect::Icr => self.dispatch_icr(cpu, &peers),
                LapicEffect::Eoi(event) => {
                    if event.level {
                        let msgs = self.ioapic.lock().unwrap().eoi(event.vector);
                        self.route(msgs);
                    }
                }
            }
            return Ok(());
        }
        if in_range(gpa, IOAPIC_MMIO, IOAPIC_MMIO_LEN) {
            let off = (gpa - IOAPIC_MMIO) as u32;
            let msgs = self.ioapic.lock().unwrap().write32(off, value);
            self.route(msgs);
            return Ok(());
        }
        Err(format!("MMIO write at unmapped {gpa:#x}"))
    }

    fn pci_bar_read(&self, gpa: u64, size: usize) -> Option<u64> {
        let pci = self.pci.as_ref()?;
        let xhci = {
            let pci = pci.lock().unwrap();
            pci.xhci_mmio_target(gpa, size)
        };
        if let Some((ctrl, offset)) = xhci {
            return Some(lock_xhci(&ctrl).read(offset, size));
        }
        let _delivery = self.intx_delivery.lock().unwrap();
        let mut pci = pci.lock().unwrap();
        let value = pci.mmio_read(gpa, size)?;
        let irqs = pci.take_intx();
        drop(pci);
        self.deliver_intx(irqs);
        Some(value)
    }

    fn pci_bar_write(&self, gpa: u64, value: u64, size: usize) -> bool {
        let Some(pci) = self.pci.as_ref() else {
            return false;
        };
        let xhci = {
            let pci = pci.lock().unwrap();
            pci.xhci_mmio_target(gpa, size)
        };
        if let Some((ctrl, offset)) = xhci {
            lock_xhci(&ctrl).write(offset, value, size);
            return true;
        }
        let delivery = self.intx_delivery.lock().unwrap();
        let (irqs, tx) = {
            let mut pci = pci.lock().unwrap();
            if !pci.mmio_write(gpa, value, size) {
                return false;
            }
            (pci.take_intx(), pci.take_tx())
        };
        // Deliver the captured PCI level before releasing the serialization
        // gate. TX can block on vmnet, so send only after both PCI and the
        // interrupt gate are released.
        deliver_intx_then_send(irqs, tx, |irqs| {
            self.deliver_intx(irqs);
            drop(delivery);
        });
        true
    }

    fn dispatch_icr(&self, cpu: usize, peers: &[Peer]) {
        let ipis = {
            let lapic = self.lapics[cpu].lock().unwrap();
            lapic.icr_targets(lapic.icr_low(), peers)
        };
        for ipi in ipis {
            let Some(index) = self.index_of(ipi.dest) else {
                continue;
            };
            match ipi.mode {
                DeliveryMode::Init => {
                    if self.kicks[index].init_ipi() {
                        host_log(format_args!(
                            "[Cube] vCPU {index} INIT, waiting for SIPI"
                        ));
                    }
                }
                DeliveryMode::Startup => {
                    if self.kicks[index].sipi(ipi.vector) {
                        host_log(format_args!(
                            "[Cube] vCPU {index} SIPI vector {:#x}",
                            ipi.vector
                        ));
                    }
                }
                DeliveryMode::Fixed => {
                    self.lapics[index].lock().unwrap().raise(ipi.vector, false);
                    self.kicks[index].signal();
                }
                DeliveryMode::Other(_) => {}
            }
        }
    }

    fn route(&self, msgs: Vec<IoapicMsg>) {
        if msgs.is_empty() {
            return;
        }
        let peers = self.peers();
        for msg in msgs {
            let targets: Vec<usize> = if msg.logical {
                peers
                    .iter()
                    .enumerate()
                    .filter(|(_, peer)| logical_match(peer.dfr, peer.ldr, msg.dest))
                    .map(|(index, _)| index)
                    .collect()
            } else if msg.dest == 0xff {
                (0..peers.len()).collect()
            } else {
                self.index_of(msg.dest).into_iter().collect()
            };
            for index in targets {
                self.lapics[index]
                    .lock()
                    .unwrap()
                    .raise(msg.vector, msg.level_triggered);
                self.kicks[index].signal();
            }
        }
    }

    fn peers(&self) -> Vec<Peer> {
        self.lapics
            .iter()
            .map(|lapic| {
                let lapic = lapic.lock().unwrap();
                Peer {
                    id: lapic.id(),
                    ldr: lapic.ldr(),
                    dfr: lapic.dfr(),
                }
            })
            .collect()
    }

    fn index_of(&self, id: u32) -> Option<usize> {
        self.lapics
            .iter()
            .position(|lapic| lapic.lock().unwrap().id() == id)
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        // boot_cpus normally joins first. A hook may hold the last Arc,
        // so join_foreign_worker avoids joining the current I/O thread.
        self.join_net_worker();
    }
}

fn lock_xhci(ctrl: &Mutex<XhciController>) -> std::sync::MutexGuard<'_, XhciController> {
    ctrl.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn join_foreign_worker(worker: Option<JoinHandle<()>>) {
    if let Some(worker) = worker
        && worker.thread().id() != std::thread::current().id()
    {
        let _ = worker.join();
    }
}

fn in_range(gpa: u64, base: u64, len: u64) -> bool {
    gpa >= base && gpa < base + len
}

fn pio_ones(size: usize) -> u64 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        _ => 0xffff_ffff,
    }
}

fn trace_unhandled_pio(port: u16, write: bool, data: u64, size: usize) {
    if std::env::var("VMM_TRACE_EXITS").ok().as_deref() != Some("1") {
        return;
    }
    static SEEN: Mutex<Vec<u16>> = Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap();
    if seen.contains(&port) {
        return;
    }
    seen.push(port);
    if write {
        host_log(format_args!(
            "[Cube] unhandled PIO write {port:#04x} val {data:#x} size {size}"
        ));
    } else {
        host_log(format_args!(
            "[Cube] unhandled PIO read {port:#04x} size {size}"
        ));
    }
}

fn note_unmapped_mmio(gpa: u64) {
    static SEEN: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    let page = gpa & !0xfff;
    let mut seen = SEEN.lock().unwrap();
    if seen.len() >= 32 || seen.contains(&page) {
        return;
    }
    seen.push(page);
    host_log(format_args!("[Cube] unmapped MMIO {gpa:#x}"));
}

pub fn mono_ns() -> u64 {
    static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_nanos() as u64
}
