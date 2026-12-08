//! 8254 counters. Ports `0x40`–`0x43`. Channel 0 drives ISA IRQ0.
//!
//! FreeBSD `i8254_delay` latches counter 0 and waits for the value to
//! decrease at 1.193182 MHz. A frozen counter spins there forever.

use std::sync::{Arc, Condvar, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::PioDevice;

const PIT_HZ: u128 = 1_193_182;

struct Channel {
    /// Mode bits 3:1 of the command byte.
    mode: u8,
    gate: bool,
    elapsed_ticks: u128,
    /// 1 = LSB, 2 = MSB, 3 = both. 0 means no access has been programmed.
    access: u8,
    write_high: bool,
    read_high: bool,
    low: u8,
    /// Programmed count. Zero means 65536.
    reload: u16,
    loaded: Instant,
    latch: Option<u16>,
    status: Option<u8>,
    null_count: bool,
    bcd: bool,
}

impl Channel {
    fn new() -> Self {
        Self {
            mode: 0,
            gate: true,
            elapsed_ticks: 0,
            access: 3,
            write_high: false,
            read_high: false,
            low: 0,
            reload: 0,
            loaded: Instant::now(),
            latch: None,
            status: None,
            null_count: true,
            bcd: false,
        }
    }

    fn ticks(&self) -> u128 {
        self.elapsed_ticks + if self.gate { self.loaded.elapsed().as_nanos() * PIT_HZ / 1_000_000_000 } else { 0 }
    }

    fn period(&self) -> u128 {
        if self.reload == 0 {
            65536
        } else {
            u128::from(self.reload)
        }
    }

    fn remaining(&self) -> u16 {
        let period = self.period();
        let into = match self.mode {
            0 | 1 | 4 | 5 => self.ticks().min(period),
            _ => self.ticks() % period,
        };
        (period - into) as u16
    }

    fn output(&self) -> bool {
        if !self.gate && matches!(self.mode, 2 | 3 | 6 | 7) { return true; }
        let period = self.period();
        let ticks = self.ticks();
        if self.null_count {
            self.mode != 0
        } else {
            match self.mode {
                0 | 1 => ticks >= period,
                2 | 6 => ticks % period != period - 1,
                3 | 7 => ticks % period < period.div_ceil(2),
                _ => ticks != period,
            }
        }
    }

    fn set_gate(&mut self, high: bool) {
        if self.gate == high { return; }
        self.elapsed_ticks = self.ticks();
        if high && matches!(self.mode, 1 | 2 | 3 | 5 | 6 | 7) {
            self.elapsed_ticks = 0;
        }
        self.loaded = Instant::now();
        self.gate = high;
    }

    fn latch_status(&mut self) {
        if self.status.is_some() {
            return;
        }
        let output = self.output();
        self.status = Some(
            (u8::from(output) << 7)
                | (u8::from(self.null_count) << 6)
                | (self.access << 4)
                | (self.mode << 1)
                | u8::from(self.bcd),
        );
    }

    fn latch_now(&mut self) {
        if self.latch.is_none() {
            self.latch = Some(self.remaining());
            self.read_high = false;
        }
    }

    fn read_byte(&mut self) -> u8 {
        if let Some(status) = self.status.take() {
            return status;
        }
        let count = self.latch.unwrap_or_else(|| self.remaining());
        match self.access {
            1 => {
                self.latch = None;
                count as u8
            }
            2 => {
                self.latch = None;
                (count >> 8) as u8
            }
            _ => {
                if self.read_high {
                    self.read_high = false;
                    self.latch = None;
                    (count >> 8) as u8
                } else {
                    self.read_high = true;
                    count as u8
                }
            }
        }
    }

    fn write_byte(&mut self, byte: u8) {
        match self.access {
            1 => {
                self.reload = u16::from(byte);
                self.null_count = false;
                self.loaded = Instant::now();
                self.elapsed_ticks = 0;
                self.latch = None;
            }
            2 => {
                self.reload = u16::from(byte) << 8;
                self.null_count = false;
                self.loaded = Instant::now();
                self.elapsed_ticks = 0;
                self.latch = None;
            }
            _ => {
                if self.write_high {
                    self.reload = (u16::from(byte) << 8) | u16::from(self.low);
                    self.write_high = false;
                    self.null_count = false;
                    self.loaded = Instant::now();
                    self.elapsed_ticks = 0;
                    self.latch = None;
                    self.read_high = false;
                } else {
                    self.low = byte;
                    self.write_high = true;
                }
            }
        }
    }
}

pub struct Pit {
    ch: Mutex<[Channel; 3]>,
    changed: Condvar,
}

impl Pit {
    pub fn new() -> Self {
        Self {
            changed: Condvar::new(),
            ch: Mutex::new([Channel::new(), Channel::new(), Channel::new()]),
        }
    }
    pub fn channel2_output(&self) -> bool { self.ch.lock().unwrap()[2].output() }
    pub fn set_channel2_gate(&self, high: bool) { self.ch.lock().unwrap()[2].set_gate(high); }

}

/// Wakes when channel 0 is reprogrammed or when its output rises. Missed
/// periodic ticks coalesce into one edge, as on the I/O APIC input.
pub struct PitTimer {
    pit: Arc<Pit>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl PitTimer {
    pub fn start(pit: Arc<Pit>, pulse: impl Fn() + Send + 'static) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let timer = Arc::clone(&pit);
        let done = Arc::clone(&stop);
        let worker = thread::Builder::new().name("pit-irq0".into()).spawn(move || {
            let mut channels = timer.ch.lock().unwrap();
            let mut last = None;
            while !done.load(Ordering::Acquire) {
                let ch = &channels[0];
                if ch.null_count || matches!(ch.mode, 1 | 5) {
                    channels = timer.changed.wait(channels).unwrap();
                    continue;
                }
                let period = ch.period();
                let ticks = ch.ticks();
                let periodic = matches!(ch.mode, 2 | 3 | 6 | 7);
                let elapsed = if periodic { ticks / period } else { u128::from(ticks >= period) };
                if elapsed > 0 && last != Some((ch.loaded, elapsed)) {
                    last = Some((ch.loaded, elapsed));
                    drop(channels);
                    pulse();
                    channels = timer.ch.lock().unwrap();
                } else if !periodic && elapsed > 0 {
                    channels = timer.changed.wait(channels).unwrap();
                } else {
                    let ns = ((period - ticks % period) * 1_000_000_000).div_ceil(PIT_HZ);
                    channels = timer.changed.wait_timeout(channels, Duration::from_nanos(ns as u64)).unwrap().0;
                }
            }
        }).map_err(|err| format!("start PIT timer: {err}"))?;
        Ok(Self { pit, stop, worker: Some(worker) })
    }
}

impl Drop for PitTimer {
    fn drop(&mut self) {
        {
            let _guard = self.pit.ch.lock().unwrap();
            self.stop.store(true, Ordering::Release);
            self.pit.changed.notify_one();
        }
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
    }
}

impl Default for Pit {
    fn default() -> Self {
        Self::new()
    }
}

impl PioDevice for Pit {
    fn pio_in(&self, offset: u16, size: usize) -> u64 {
        let mut ch = self.ch.lock().unwrap();
        let mut value = 0u64;
        for i in 0..size {
            let port = (offset as usize + i) % 4;
            if port < 3 {
                value |= u64::from(ch[port].read_byte()) << (8 * i);
            }
        }
        value
    }

    fn pio_out(&self, offset: u16, data: u64, size: usize) {
        let mut ch = self.ch.lock().unwrap();
        self.changed.notify_one();
        for i in 0..size {
            let port = (offset as usize + i) % 4;
            let byte = ((data >> (8 * i)) & 0xff) as u8;
            if port == 3 {
                let select = (byte >> 6) & 3;
                let access = (byte >> 4) & 3;
                if select == 3 {
                    for (idx, channel) in ch.iter_mut().enumerate() {
                        if byte & (2 << idx) != 0 {
                            if byte & 0x20 == 0 {
                                channel.latch_now();
                            }
                            if byte & 0x10 == 0 {
                                channel.latch_status();
                            }
                        }
                    }
                    continue;
                }
                if access == 0 {
                    ch[select as usize].latch_now();
                    continue;
                }
                let channel = &mut ch[select as usize];
                channel.status = None;
                channel.null_count = true;
                channel.bcd = byte & 1 != 0;
                channel.access = access;
                channel.mode = (byte >> 1) & 7;
                channel.write_high = false;
                channel.read_high = false;
                channel.latch = None;
            } else {
                ch[port].write_byte(byte);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port61_reports_channel2_terminal_count_and_gate() {
        let pit = Arc::new(Pit::new());
        let controller = crate::devices::i8042::I8042::with_pit(pit.clone());
        // GRUB calibrates TSC with channel 2 in mode 0 and polls port 0x61 bit 5.
        pit.pio_out(3, 0xb0, 1);
        pit.pio_out(2, 0xff, 1);
        pit.pio_out(2, 0xff, 1);
        assert_eq!(controller.pio_in(1, 1) & 0x23, 0);
        controller.pio_out(1, 1, 1);
        {
            let mut channels = pit.ch.lock().unwrap();
            channels[2].loaded = Instant::now() - Duration::from_millis(100);
        }
        assert_eq!(controller.pio_in(1, 1) & 0x23, 0x21);
        controller.pio_out(1, 0, 1);
        let ticks = pit.ch.lock().unwrap()[2].ticks();
        assert_eq!(pit.ch.lock().unwrap()[2].ticks(), ticks);
        // Reload while gated off resets the terminal output.
        pit.pio_out(2, 0xff, 1);
        pit.pio_out(2, 0xff, 1);
        assert_eq!(controller.pio_in(1, 1) & 0x20, 0);
    }

    #[test]
    fn ticks_advance_past_the_old_overflow_point() {
        let mut channel = Channel::new();
        channel.loaded -= std::time::Duration::from_secs(18_000);
        assert!(channel.ticks() >= 18_000 * PIT_HZ);
    }

    #[test]
    fn single_byte_latches_use_the_programmed_half() {
        let mut channel = Channel::new();
        for (access, expected) in [(1, 0x34), (2, 0x12)] {
            channel.access = access;
            channel.latch = Some(0x1234);
            assert_eq!(channel.read_byte(), expected);
            assert!(channel.latch.is_none());
        }
    }

    #[test]
    fn read_back_selects_channels_and_returns_status_before_count() {
        let pit = Pit::new();
        pit.pio_out(3, 0x74, 1); // Channel 1, both bytes, mode 2.
        pit.pio_out(3, 0xe4, 1); // Status only, channel 1.
        {
            let channels = pit.ch.lock().unwrap();
            assert!(channels[0].status.is_none() && channels[2].status.is_none());
            assert!(channels.iter().all(|channel| channel.latch.is_none()));
        }
        pit.pio_out(1, 0xff, 1);
        pit.pio_out(1, 0xff, 1);
        pit.pio_out(3, 0xc4, 1); // Both latches, preserve unread status.
        assert_eq!(pit.pio_in(1, 1), 0xf4);
        let count = pit.ch.lock().unwrap()[1].latch.unwrap();
        assert_eq!(pit.pio_in(1, 1), u64::from(count as u8));
        assert_eq!(pit.pio_in(1, 1), u64::from(count >> 8));
        pit.pio_out(3, 0xd2, 1); // Count only, channel 0.
        let channels = pit.ch.lock().unwrap();
        assert!(channels[0].latch.is_some());
        assert!(channels[1].latch.is_none() && channels[2].latch.is_none());
        assert!(channels.iter().all(|channel| channel.status.is_none()));
    }

    #[test]
    fn latch_reads_back_the_programmed_count() {
        let pit = Pit::new();
        // Counter 0, both bytes, mode 2 (rate generator).
        pit.pio_out(3, 0x34, 1);
        pit.pio_out(0, 0x34, 1);
        pit.pio_out(0, 0x12, 1);
        pit.pio_out(3, 0x00, 1);
        let low = pit.pio_in(0, 1);
        let high = pit.pio_in(0, 1);
        let count = low | (high << 8);
        assert!(count > 0x1200 && count <= 0x1234, "count {count:#x}");
    }

    #[test]
    fn counter_decreases_across_a_latch() {
        let pit = Pit::new();
        pit.pio_out(3, 0x34, 1);
        pit.pio_out(0, 0xff, 1);
        pit.pio_out(0, 0xff, 1);
        pit.pio_out(3, 0x00, 1);
        let first = pit.pio_in(0, 1) | (pit.pio_in(0, 1) << 8);
        std::thread::sleep(std::time::Duration::from_millis(5));
        pit.pio_out(3, 0x00, 1);
        let second = pit.pio_in(0, 1) | (pit.pio_in(0, 1) << 8);
        let delta = first.wrapping_sub(second);
        assert!(
            delta > 1000 && delta < 40_000,
            "first {first:#x} second {second:#x}"
        );
    }
}
