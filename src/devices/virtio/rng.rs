//! Host entropy exposed through a modern single-queue virtio PCI function.
use super::transport::{PciIdent, VirtioPciDev};
use super::*;
use crate::memory::GuestMemory;
use std::sync::Arc;

pub struct VirtioRng {
    mem: Arc<GuestMemory>,
    queue: VirtQueue,
    features: u64,
    status: u32,
    config_irq: bool,
}

impl VirtioRng {
    pub fn new(mem: Arc<GuestMemory>) -> Self {
        Self {
            mem,
            queue: VirtQueue {
                size: 64,
                max_size: 64,
                ..Default::default()
            },
            features: 0,
            status: 0,
            config_irq: false,
        }
    }

    fn fill_request(&mut self) -> Result<(), String> {
        let q = &mut self.queue;
        let slot = u64::from(q.last_avail_idx) % u64::from(q.size);
        let head = self.mem.read_u16(q.avail_ring + 4 + 2 * slot)?;
        let chain = q.descriptors(&self.mem, head, false, usize::MAX)?;
        if chain.iter().any(|d| d.flags & VRING_DESC_F_WRITE == 0) {
            return Err("entropy buffers must be writable".into());
        }
        // A device may return fewer bytes than requested. Bound host work per request.
        let mut random = [0; 4096];
        let count = chain
            .iter()
            .map(|d| d.len as usize)
            .sum::<usize>()
            .min(random.len());
        getrandom::getrandom(&mut random[..count]).map_err(|e| e.to_string())?;
        let mut offset = 0;
        for d in chain {
            let len = (count - offset).min(d.len as usize);
            self.mem.write(d.addr, &random[offset..offset + len])?;
            offset += len;
            if offset == count {
                break;
            }
        }
        publish_used(&self.mem, q, head, count as u32);
        q.last_avail_idx = q.last_avail_idx.wrapping_add(1);
        Ok(())
    }
}

impl VirtioPciDev for VirtioRng {
    fn pci_ident(&self) -> PciIdent {
        PciIdent {
            device_id: 0x1044,
            subsystem_id: 0x1100,
            class: 0xff,
            subclass: 0,
            config_len: 0,
        }
    }
    fn queue(&self, index: u16) -> Option<&VirtQueue> {
        (index == 0).then_some(&self.queue)
    }
    fn queue_mut(&mut self, index: u16) -> Option<&mut VirtQueue> {
        (index == 0).then_some(&mut self.queue)
    }
    fn set_queue_ready(&mut self, index: u16, ready: bool) {
        if index != 0 {
            return;
        }
        self.queue.ready = ready;
    }
    fn device_feature_word(&self, select: u32) -> u32 {
        u32::from(select == 1)
    }
    fn driver_feature_word(&self, select: u32) -> u32 {
        match select {
            0 => self.features as u32,
            1 => (self.features >> 32) as u32,
            _ => 0,
        }
    }
    fn set_driver_feature_word(&mut self, select: u32, word: u32) {
        if select <= 1 && self.status & VIRTIO_STATUS_FEATURES_OK == 0 {
            let shift = select * 32;
            self.features =
                (self.features & !(0xffff_ffffu64 << shift)) | (u64::from(word) << shift);
        }
    }
    fn status(&self) -> u32 {
        self.status
    }
    fn set_status(&mut self, status: u32) {
        if status == 0 {
            *self = Self::new(Arc::clone(&self.mem));
            return;
        }
        self.status |= status;
        if self.features != VIRTIO_F_VERSION_1 {
            self.status &= !VIRTIO_STATUS_FEATURES_OK;
        }
        if self.status & VIRTIO_STATUS_FEATURES_OK == 0 {
            self.status &= !VIRTIO_STATUS_DRIVER_OK;
        }
    }
    fn read_config(&self, _: usize, _: usize) -> u64 {
        0
    }
    fn process_queue(&mut self, index: u16) -> bool {
        if index != 0 {
            return false;
        }
        if !self.queue.ready
            || self.status
                & (VIRTIO_STATUS_DRIVER_OK | VIRTIO_STATUS_FAILED | VIRTIO_STATUS_NEEDS_RESET)
                != VIRTIO_STATUS_DRIVER_OK
        {
            return false;
        }
        let mut completed = false;
        let result = self.queue.pending_count(&self.mem).and_then(|count| {
            for _ in 0..count {
                self.fill_request()?;
                completed = true;
            }
            Ok(())
        });
        if result.is_err() {
            self.status |= VIRTIO_STATUS_NEEDS_RESET;
            self.config_irq = true;
        }
        completed && avail_wants_interrupt(&self.mem, self.queue.avail_ring)
    }
    fn consume_config_isr(&mut self) -> bool {
        std::mem::take(&mut self.config_irq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_entropy_and_requires_reset_on_readable_buffer() {
        let mem = Arc::new(GuestMemory::allocate(0, 0x8000).unwrap());
        let mut rng = VirtioRng::new(Arc::clone(&mem));
        rng.set_driver_feature_word(1, 1);
        rng.set_status(VIRTIO_STATUS_FEATURES_OK | VIRTIO_STATUS_DRIVER_OK);
        rng.queue = VirtQueue {
            size: 8,
            max_size: 64,
            ready: true,
            desc_table: 0x1000,
            avail_ring: 0x2000,
            used_ring: 0x3000,
            ..Default::default()
        };
        mem.write_u64(0x1000, 0x4000).unwrap();
        mem.write_u32(0x1008, 32).unwrap();
        mem.write_u16(0x100c, VRING_DESC_F_WRITE).unwrap();
        mem.write_u16(0x2002, 1).unwrap();
        assert!(rng.process_queue(0));
        assert_eq!(mem.read_u32(0x3008).unwrap(), 32);
        let mut data = [0; 32];
        mem.read(0x4000, &mut data).unwrap();
        assert_ne!(data, [0; 32]);
        mem.write_u16(0x100c, 0).unwrap();
        mem.write_u16(0x2002, 2).unwrap();
        assert!(!rng.process_queue(0));
        assert!(rng.consume_config_isr());
        assert_ne!(rng.status() & VIRTIO_STATUS_NEEDS_RESET, 0);
        rng.set_status(0);
        assert!(!rng.queue.ready && rng.status() == 0);
    }
}
