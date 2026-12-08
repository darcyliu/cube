//! Ordered host I/O. Only the PCI owner accesses guest memory; workers return
//! owned buffers, so a reset can discard completions without a DMA race.
use super::*;
use crate::devices::virtio::net::NetIrqHook;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;

// One request per disk in flight bounds memory and preserves flush ordering.
const MAX_TRANSFER: usize = VTBLK_SEG_MAX as usize * 1024 * 1024;
struct Request {
    epoch: u64,
    queue: usize,
    head: u16,
    status_addr: u64,
    destinations: Vec<(u64, usize)>,
    kind: u32,
    offset: u64,
    data: Vec<u8>,
    status: u8,
}

pub(super) struct Worker {
    sender: Option<Sender<Request>>,
    completed: Receiver<Request>,
    thread: Option<JoinHandle<()>>,
    epoch: u64,
    busy: bool,
    pending: Vec<bool>,
    next: usize,
}

impl Worker {
    pub(super) fn reset(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.pending.fill(false);
    }
}

impl VirtioBlock {
    pub(crate) fn enable_worker(&mut self, hook: NetIrqHook) {
        if self.worker.is_some() {
            return;
        }
        let Some(mut backend) = self.backend.take() else {
            return;
        };
        let (sender, requests) = mpsc::channel::<Request>();
        let (done, completed) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("cube-disk".into())
            .spawn(move || {
                while let Ok(mut request) = requests.recv() {
                    if request.status == VIRTIO_BLK_S_OK {
                        let result = match request.kind {
                            VIRTIO_BLK_T_IN => {
                                backend.read_exact_at(request.offset, &mut request.data)
                            }
                            VIRTIO_BLK_T_OUT => backend.write_all_at(request.offset, &request.data),
                            VIRTIO_BLK_T_FLUSH => backend.flush(),
                            _ => Ok(()),
                        };
                        if result.is_err() {
                            request.status = VIRTIO_BLK_S_IOERR;
                        }
                    }
                    if done.send(request).is_err() {
                        break;
                    }
                    hook();
                }
                if let Err(error) = backend.flush() {
                    eprintln!("[cube disk] final flush failed: {error}");
                }
            })
            .expect("could not start Cube disk worker");
        self.worker = Some(Worker {
            sender: Some(sender),
            completed,
            thread: Some(thread),
            epoch: 0,
            busy: false,
            pending: vec![false; self.queues.len()],
            next: 0,
        });
    }

    pub(crate) fn take_worker(&mut self) -> Option<JoinHandle<()>> {
        let worker = self.worker.as_mut()?;
        worker.reset();
        worker.sender.take();
        worker.thread.take()
    }

    pub(super) fn submit_async(&mut self, index: usize) {
        if index >= self.queues.len() || (index != 0 && self.driver_features & VIRTIO_BLK_F_MQ == 0)
        {
            return;
        }
        self.worker.as_mut().unwrap().pending[index] = true;
        self.schedule_async();
    }

    fn schedule_async(&mut self) {
        let worker = self.worker.as_mut().unwrap();
        if !self.bus_master
            || worker.busy
            || worker.sender.is_none()
            || self.status & VIRTIO_STATUS_DRIVER_OK == 0
            || self.status & (VIRTIO_STATUS_NEEDS_RESET | VIRTIO_STATUS_FAILED) != 0
        {
            return;
        }
        for n in 0..self.queues.len() {
            let index = (worker.next + n) % self.queues.len();
            if !worker.pending[index] {
                continue;
            }
            let q = &mut self.queues[index];
            if !q.ready {
                worker.pending[index] = false;
                continue;
            }
            let count = match q.pending_count(&self.mem) {
                Ok(count) => count,
                Err(_) => {
                    self.status |= VIRTIO_STATUS_NEEDS_RESET;
                    return;
                }
            };
            if count == 0 {
                worker.pending[index] = false;
                continue;
            }
            let head = match self
                .mem
                .read_u16(q.avail_ring + 4 + 2 * u64::from(q.last_avail_idx % q.size as u16))
            {
                Ok(head) => head,
                Err(_) => {
                    self.status |= VIRTIO_STATUS_NEEDS_RESET;
                    return;
                }
            };
            let descriptors = match q.descriptors(
                &self.mem,
                head,
                self.driver_features & VIRTIO_RING_F_INDIRECT_DESC != 0,
                MAX_TRANSFER + 4096,
            ) {
                Ok(d) if d.len() >= 2 => d,
                _ => {
                    self.status |= VIRTIO_STATUS_NEEDS_RESET;
                    return;
                }
            };
            let header = &descriptors[0];
            let tail = descriptors.last().unwrap();
            if tail.len == 0 || tail.flags & VRING_DESC_F_WRITE == 0 {
                self.status |= VIRTIO_STATUS_NEEDS_RESET;
                return;
            }
            let kind = self.mem.read_u32(header.addr).unwrap_or(u32::MAX);
            let offset = header
                .addr
                .checked_add(8)
                .and_then(|a| self.mem.read_u64(a).ok())
                .and_then(|s| s.checked_mul(512));
            let data_desc = &descriptors[1..descriptors.len() - 1];
            let len: usize = data_desc.iter().map(|d| d.len as usize).sum();
            let mut status = VIRTIO_BLK_S_OK;
            if header.len < 16 || header.flags & VRING_DESC_F_WRITE != 0 || len > MAX_TRANSFER {
                status = VIRTIO_BLK_S_IOERR;
            }
            if matches!(
                kind,
                VIRTIO_BLK_T_IN | VIRTIO_BLK_T_OUT | VIRTIO_BLK_T_GET_ID
            ) && data_desc
                .iter()
                .any(|d| (d.flags & VRING_DESC_F_WRITE != 0) != (kind != VIRTIO_BLK_T_OUT))
            {
                status = VIRTIO_BLK_S_IOERR;
            }
            if matches!(kind, VIRTIO_BLK_T_IN | VIRTIO_BLK_T_OUT)
                && (len % 512 != 0
                    || offset.is_none_or(|o| {
                        check_disk_range(self.capacity_sectors * 512, o, len).is_err()
                    }))
            {
                status = VIRTIO_BLK_S_IOERR;
            }
            let mut data = Vec::new();
            let mut destinations = Vec::new();
            if status == VIRTIO_BLK_S_OK {
                match kind {
                    VIRTIO_BLK_T_IN | VIRTIO_BLK_T_OUT => {
                        data.resize(len, 0);
                        let mut pos = 0;
                        for d in data_desc {
                            let size = d.len as usize;
                            if kind == VIRTIO_BLK_T_OUT {
                                if self.mem.read(d.addr, &mut data[pos..pos + size]).is_err() {
                                    status = VIRTIO_BLK_S_IOERR;
                                    break;
                                }
                            } else {
                                destinations.push((d.addr, size));
                            }
                            pos += size;
                        }
                    }
                    VIRTIO_BLK_T_GET_ID => {
                        let id = self.serial_id.as_bytes();
                        let mut bytes = [0; 20];
                        let size = id.len().min(20);
                        bytes[..size].copy_from_slice(&id[..size]);
                        for d in data_desc {
                            let size = (d.len as usize).min(20);
                            destinations.push((d.addr, size));
                            data.extend_from_slice(&bytes[..size]);
                        }
                    }
                    VIRTIO_BLK_T_FLUSH => {}
                    _ => status = VIRTIO_BLK_S_UNSUPP,
                }
            }
            let request = Request {
                epoch: worker.epoch,
                queue: index,
                head,
                status_addr: tail.addr,
                destinations,
                kind,
                offset: offset.unwrap_or(0),
                data,
                status,
            };
            if worker.sender.as_ref().unwrap().send(request).is_err() {
                self.status |= VIRTIO_STATUS_NEEDS_RESET;
                return;
            }
            q.last_avail_idx = q.last_avail_idx.wrapping_add(1);
            worker.busy = true;
            worker.next = (index + 1) % self.queues.len();
            return;
        }
    }

    pub(crate) fn complete_async(&mut self) -> bool {
        if !self.bus_master {
            return false;
        }
        let Some(worker) = &mut self.worker else {
            return false;
        };
        let mut interrupt = false;
        while let Ok(mut request) = worker.completed.try_recv() {
            worker.busy = false;
            if request.epoch != worker.epoch {
                continue;
            }
            let q = &mut self.queues[request.queue];
            if !q.ready {
                continue;
            }
            let mut written = 0u32;
            if request.status == VIRTIO_BLK_S_OK {
                let mut pos = 0;
                for (addr, len) in request.destinations {
                    if self.mem.write(addr, &request.data[pos..pos + len]).is_err() {
                        request.status = VIRTIO_BLK_S_IOERR;
                        break;
                    }
                    pos += len;
                    written += len as u32;
                }
            }
            if self
                .mem
                .write(request.status_addr, &[request.status])
                .is_err()
            {
                self.status |= VIRTIO_STATUS_NEEDS_RESET;
                continue;
            }
            publish_used(&self.mem, q, request.head, written + 1);
            interrupt |= avail_wants_interrupt(&self.mem, q.avail_ring);
        }
        self.schedule_async();
        interrupt
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    struct DelayedDisk {
        entered: Sender<()>,
        release: Receiver<()>,
    }
    impl BlockBackend for DelayedDisk {
        fn size_bytes(&self) -> u64 {
            512
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn read_exact_at(&mut self, _: u64, buf: &mut [u8]) -> io::Result<()> {
            self.entered.send(()).unwrap();
            self.release.recv_timeout(Duration::from_secs(5)).unwrap();
            buf.fill(0x5a);
            Ok(())
        }
        fn write_all_at(&mut self, _: u64, _: &[u8]) -> io::Result<()> {
            Ok(())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    fn delayed_read(reset: bool, pause_dma: bool) {
        let mem = Arc::new(GuestMemory::allocate(0, 0x8000).unwrap());
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let (irq_tx, irq) = mpsc::channel();
        let backend = DelayedDisk {
            entered: entered_tx,
            release: release_rx,
        };
        let mut disk = VirtioBlock::new(Some(Box::new(backend)), 0, "async", mem.clone());
        disk.queues[0] = VirtQueue {
            size: 8,
            max_size: 128,
            ready: true,
            desc_table: 0x1000,
            avail_ring: 0x2000,
            used_ring: 0x3000,
            ..Default::default()
        };
        for (i, addr, len, flags, next) in [
            (0, 0x4000u64, 16u32, 1u16, 1u16),
            (1, 0x5000, 512, 3, 2),
            (2, 0x6000, 1, 2, 0),
        ] {
            let base = 0x1000 + i * 16;
            mem.write(base, &addr.to_le_bytes()).unwrap();
            mem.write(base + 8, &len.to_le_bytes()).unwrap();
            mem.write_u16(base + 12, flags).unwrap();
            mem.write_u16(base + 14, next).unwrap();
        }
        mem.write(0x6000, &[0xff]).unwrap();
        mem.write_u16(0x2002, 1).unwrap();
        disk.bus_master = true;
        disk.set_status(VIRTIO_STATUS_DRIVER_OK);
        disk.enable_worker(Arc::new(move || {
            let _ = irq_tx.send(());
        }));
        // Returning before releasing host I/O proves notify does not wait on disk.
        assert!(!disk.process_queue(0));
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(mem.read_u16(0x3002).unwrap(), 0);
        if reset {
            disk.set_status(0);
        }
        if pause_dma {
            disk.bus_master = false;
        }
        release.send(()).unwrap();
        irq.recv_timeout(Duration::from_secs(5)).unwrap();
        if pause_dma {
            assert!(!disk.complete_async());
            assert_eq!(mem.read_u16(0x3002).unwrap(), 0);
            let mut byte = [0];
            mem.read(0x5000, &mut byte).unwrap();
            assert_eq!(byte, [0]);
            disk.bus_master = true;
        }
        assert_eq!(disk.complete_async(), !reset);
        assert_eq!(mem.read_u16(0x3002).unwrap(), if reset { 0 } else { 1 });
        let mut byte = [0];
        mem.read(0x5000, &mut byte).unwrap();
        assert_eq!(byte[0], if reset { 0 } else { 0x5a });
        mem.read(0x6000, &mut byte).unwrap();
        assert_eq!(byte[0], if reset { 0xff } else { 0 });
        disk.take_worker().unwrap().join().unwrap();
    }
    #[test]
    fn bus_master_disable_defers_completion() {
        delayed_read(false, true);
    }
    #[test]
    fn delayed_read_completes_after_notify_returns() {
        delayed_read(false, false);
    }
    #[test]
    fn reset_discards_delayed_read_without_guest_writes() {
        delayed_read(true, false);
    }
}
