//! Platform transport used by the BIO USB host controller.

use std::time::Duration;

/// Low-level access to the BIO host firmware and (in simulation) the USB device model.
pub trait BioTransport {
    /// The 32-bit SFR_FLEVEL register (four 4-bit FIFO levels).
    fn flevel(&self) -> u32;
    /// Push words into a FIFO (only as many as fit).
    fn fifo_write(&self, bank: u8, words: &[u32]);
    /// Pop `n` words from a FIFO.
    fn fifo_read(&self, bank: u8, n: u32) -> Vec<u32>;
    /// Advance the simulation / wait for core progress.
    fn run_cycles(&self, cycles: u32);
    /// Set core 0's quantum clock. In simulation this is the driven `clock` request.
    fn set_core0_clock_hz(&self, hz: u32);
    /// Send a model command (simulation only); returns `None` on real hardware.
    fn model_command(&self, cmd: &str) -> Option<String>;
    /// Drive the out-of-band device VBUS switch (not part of the BIO host
    /// firmware).  The default is a no-op for boards whose port is always
    /// powered; Xous boards with a switch or BMS hook override this.
    fn set_device_power(&self, _on: bool) -> Result<(), String> { Ok(()) }
    /// Sleep/wait roughly the given number of nanoseconds on hardware (simulation ignores it).
    fn wait_ns(&self, _ns: u64) {}
    /// Read the BIO SFR_EXTCLOCK register on hardware, if accessible.
    fn sfr_extclock(&self) -> Option<u32> { None }
    /// True when talking to real BIO hardware (shorter software poll limits).
    fn is_hardware(&self) -> bool { false }
    /// Milliseconds since boot on hardware (for diagnostics); 0 in simulation.
    fn now_ms(&self) -> u64 { 0 }
    /// Per-core debug PC words for diagnostics.
    fn debug_pcs(&self) -> String { String::new() }
}

#[derive(Debug, Clone)]
pub struct BioError {
    pub op: u8,
    pub code: u8,
}

impl std::fmt::Display for BioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "BIO op {} error {}", self.op, self.code)
    }
}
impl std::error::Error for BioError {}

pub fn default_wait() {
    std::thread::sleep(Duration::from_micros(1));
}
