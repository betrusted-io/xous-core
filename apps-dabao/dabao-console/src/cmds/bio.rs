// bio.rs - REPL command that receives a BIO program over serial and runs it.
//
// The BIO program is stored in the "data slot" array in the keystore. This is
// a stand-in solution because the Dabao does not have a permanent storage partition
// by default, but the data array is big enough to hold BIO programs with room to spare.
// By putting the programs there, we keep a fairly open slate for future options
// for data storage using e.g. a dedicated chunk of RRAM while also improving utilization
// of an otherwise under-utilized resource on the chip.

use core::fmt::Write;
use std::time::Duration;

use bao1x_api::bio::*;
use bao1x_api::bio_resources::*;
use bao1x_api::dabao::{APP_BIO_CLK_INDEX, APP_BIO_CODE_INDICES, APP_BIO_CODE_VALID, APP_BIO_PINS_INDEX};
use bao1x_hal::bio::{Bio, CoreCsr};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use keystore::Keystore;

use crate::{CommonEnv, ShellCmdApi};

// -- Constants ----------------------------------------------------------------

const CHUNK_DATA_SIZE: usize = 64;
const CHUNK_INDEX_BYTES: usize = 2;
const CHUNK_CRC_BYTES: usize = 4;
/// Total decoded wire size per chunk.
const CHUNK_WIRE_SIZE: usize = CHUNK_INDEX_BYTES + CHUNK_DATA_SIZE + CHUNK_CRC_BYTES; // 70
/// Bytes in the persistent BIO program slot.
const BIO_MEM_BYTES: usize = 0xf00;
const NUM_CHUNKS: usize = BIO_MEM_BYTES / CHUNK_DATA_SIZE;
/// These pins avoid unconnected I/O, I/Os tied to other functions, and the console UART.
const ALLOWED_PINS: [u8; 17] = [1, 2, 3, 4, 5, 11, 12, 16, 17, 18, 19, 23, 24, 26, 27, 28, 29];
const VALID_CODE: [u8; 32] = {
    let mut b = [0u8; 32];
    b[0] = 1;
    b
};

// The single image slot cannot retain the previous program through a partial overwrite.
const WRITING_CODE: [u8; 32] = {
    let mut b = [0; 32];
    b[1] = 1;
    b
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum UploadEnd {
    Pad,
    Chunk(usize),
}

// -- Command state -------------------------------------------------------------
fn check_pins(pins: &mut Vec<u8>) {
    pins.retain(|p| ALLOWED_PINS.contains(p));
    pins.sort();
    pins.dedup();
}

pub struct BioLoader {
    /// Raw 64-byte payloads indexed by chunk number.
    /// `None` means that chunk has not yet been received.
    chunks: Vec<Option<[u8; CHUNK_DATA_SIZE]>>,

    /// How many distinct chunk slots are currently filled.
    received_count: usize,
    /// A lost completion reply can be replayed until the next upload starts.
    committed: Option<UploadEnd>,

    /// Dynamic pins currently owned, including reservations retained for cleanup.
    pin_spec: Vec<u8>,

    store: Keystore,

    bio_ss: Bio,
    _fifo_handle: CoreHandle,
    fifo: CoreCsr,
    resource_grant: ResourceGrant,

    core_init: bool,
}

impl BioLoader {
    pub fn new() -> Self {
        let xns = xous_names::XousNames::new().unwrap();
        let keystore = Keystore::new(&xns);

        let mut bio_ss = Bio::new();
        // claim core resource and initialize it
        let resource_grant =
            bio_ss.claim_resources(&Self::resource_spec()).expect("Couldn't claim BIO resources");

        log::info!("BIO loader reserving core: {:?}", resource_grant.cores[0]);

        // safety: fifo is stored in this object so they aren't Drop'd before the object is
        // destroyed
        let fifo_handle = unsafe { bio_ss.get_core_handle(Fifo::Fifo0) }
            .expect("Didn't get FIFO0 handle")
            .expect("Didn't get FIFO0 handle");
        let fifo = CoreCsr::from_handle(&fifo_handle);

        bio_ss
            .setup_fifo_event_triggers(FifoEventConfig {
                which: Fifo::Fifo0,
                trigger_slot: TriggerSlot::new_with_raw_value(1),
                level: FifoLevel::new_with_raw_value(1),
                trigger_less_than: false,
                trigger_greater_than: true,
                trigger_equal_to: true,
            })
            .expect("couldn't set FIFO trigger configuration");
        bio_ss
            .setup_fifo_event_triggers(FifoEventConfig {
                which: Fifo::Fifo0,
                trigger_slot: TriggerSlot::new_with_raw_value(0),
                level: FifoLevel::new_with_raw_value(0),
                trigger_less_than: false,
                trigger_greater_than: false,
                trigger_equal_to: true,
            })
            .expect("couldn't set FIFO trigger configuration");

        let mut loader = BioLoader {
            chunks: vec![None; NUM_CHUNKS],
            received_count: 0,
            pin_spec: vec![],
            committed: None,
            store: keystore,
            bio_ss,
            _fifo_handle: fifo_handle,
            fifo,
            resource_grant,
            core_init: false,
        };
        match loader.reload() {
            Err(s) => {
                log::error!("Couldn't setup BIO: {:?}", s)
            }
            _ => (),
        }

        loader
    }

    fn pin_mask(&self) -> u32 { self.pin_spec.iter().fold(0, |mask, &pin| mask | (1u32 << pin)) }

    fn release_pins(&mut self) -> Result<(), String> {
        if self.pin_spec.is_empty() {
            return Ok(());
        }
        // In this HAL, ClearOnly disconnects the zero bits of the IO mux mask.
        // Keep every grant until the old route is disconnected.
        let config =
            IoConfig { mode: IoConfigMode::ClearOnly, mapped: !self.pin_mask(), ..Default::default() };
        self.bio_ss
            .setup_io_config(config)
            .map_err(|e| format!("cannot unmap BIO pins {:?}: {:?}", self.pin_spec, e))?;
        let claimer = Self::resource_spec().claimer;
        while let Some(&pin) = self.pin_spec.last() {
            self.bio_ss
                .release_dynamic_pin(pin, &claimer)
                .map_err(|e| format!("cannot release BIO pin {}: {:?}", pin, e))?;
            self.pin_spec.pop();
        }
        Ok(())
    }

    fn apply_pins(&mut self, pins: &[u8]) -> Result<(), String> {
        let claimer = Self::resource_spec().claimer;
        for &pin in pins {
            self.bio_ss
                .claim_dynamic_pin(pin, &claimer)
                .map_err(|e| format!("cannot claim BIO pin {}: {:?}", pin, e))?;
            self.pin_spec.push(pin);
        }
        let mask = self.pin_mask();
        if mask != 0 {
            let config = IoConfig { mode: IoConfigMode::SetOnly, mapped: mask, ..Default::default() };
            self.bio_ss
                .setup_io_config(config)
                .map_err(|e| format!("cannot map BIO pins {:?}: {:?}", self.pin_spec, e))?;
        }
        Ok(())
    }

    fn stop_and_release(&mut self) -> Result<(), String> {
        self.bio_ss.set_core_run_state(&self.resource_grant, false);
        if self.core_init {
            let core = self.resource_grant.cores[0];
            self.bio_ss.de_init_core(core).map_err(|e| format!("cannot deinitialize {:?}: {:?}", core, e))?;
            self.core_init = false;
        }
        self.release_pins()
    }

    fn write_key(&self, key: usize, value: &[u8; 32], purpose: &str) -> Result<(), String> {
        self.store
            .write_app_key(key, value)
            .map_err(|e| format!("cannot write BIO {} (key {}): {:?}", purpose, key, e))
    }

    fn saved_image_present(&self) -> Result<bool, String> {
        let marker = self
            .store
            .read_app_key(APP_BIO_CODE_VALID)
            .map_err(|e| format!("cannot read BIO valid flag: {:?}", e))?;
        if marker == WRITING_CODE {
            return Err("incomplete saved BIO program; retry the upload".into());
        }
        if marker == VALID_CODE {
            return Ok(true);
        }
        if marker != [0; 32] {
            // Initialize factory keys; mark them empty only after both settings are cleared.
            self.write_key(APP_BIO_PINS_INDEX, &[0; 32], "pins")?;
            self.write_key(APP_BIO_CLK_INDEX, &[0; 32], "clock")?;
            self.write_key(APP_BIO_CODE_VALID, &[0; 32], "valid flag")?;
        }
        Ok(false)
    }

    pub fn reload(&mut self) -> Result<(), String> {
        self.stop_and_release()?;
        let code_found = self.saved_image_present()?;
        let config = {
            let mut clk_buf = [0u8; 4];
            let clk_slice = self
                .store
                .read_app_key(APP_BIO_CLK_INDEX)
                .map_err(|_| "Couldn't read keystore".to_string())?;
            clk_buf.copy_from_slice(&clk_slice[..4]);
            if clk_buf != [0u8; 4] {
                let target_freq = u32::from_le_bytes(clk_buf);
                if target_freq > 0 && target_freq <= 350_000_000 {
                    log::info!("target_freq {}", target_freq);
                    CoreConfig { clock_mode: bao1x_api::bio::ClockMode::TargetFreqInt(target_freq) }
                } else {
                    CoreConfig { clock_mode: bao1x_api::bio::ClockMode::TargetFreqInt(350_000_000) }
                }
            } else {
                CoreConfig { clock_mode: bao1x_api::bio::ClockMode::TargetFreqInt(350_000_000) }
            }
        };
        let mut pin_spec = self
            .store
            .read_app_key(APP_BIO_PINS_INDEX)
            .map_err(|_| "Couldn't read keystore".to_string())?
            .to_vec();

        let mut code_buf = [0u8; BIO_MEM_BYTES];
        if code_found {
            for (key, word) in APP_BIO_CODE_INDICES.zip(code_buf.chunks_mut(32)) {
                word.copy_from_slice(
                    &self
                        .store
                        .read_app_key(key)
                        .map_err(|e| format!("cannot read BIO code key {}: {:?}", key, e))?,
                );
            }
        }
        if code_found && code_buf.iter().any(|&b| b != 0) {
            log::info!("code: {:x?}", &code_buf[..16]);
            let actual_freq = self
                .bio_ss
                .init_core(self.resource_grant.cores[0], (&code_buf, None), config)
                .map_err(|e| format!("Couldn't init core: {:?}", e))?;
            if let Some(actual) = actual_freq {
                log::info!("Actual quantum frequency: {}Hz", actual);
            }
            self.core_init = true;
        } else {
            log::info!("No code to load");
        }

        check_pins(&mut pin_spec);
        log::info!("Finalized pin spec {:?}", pin_spec);
        if let Err(error) = self.apply_pins(&pin_spec) {
            return Err(match self.release_pins() {
                Ok(()) => error,
                Err(cleanup) => format!("{}; cleanup failed: {}", error, cleanup),
            });
        }
        if self.core_init {
            self.bio_ss.set_core_run_state(&self.resource_grant, true);
        }
        Ok(())
    }

    fn reset_upload(&mut self) {
        self.chunks.fill(None);
        self.received_count = 0;
        self.committed = None;
    }

    fn commit(&mut self, end: UploadEnd) -> Result<(), String> {
        if self.received_count == 0 {
            return Err("no BIO chunks received".into());
        }
        if let Some(i) = self.chunks[..self.received_count].iter().position(Option::is_none) {
            return Err(format!("missing BIO chunk {}", i));
        }
        // Mark the image unbootable before the first code write. Keep received chunks
        // on every failure so the same terminal command can retry the complete save.
        self.write_key(APP_BIO_CODE_VALID, &WRITING_CODE, "in-progress flag")?;
        for (n, key) in APP_BIO_CODE_INDICES.enumerate() {
            let mut word = [0; 32];
            if let Some(chunk) = &self.chunks[n / 2] {
                let start = (n % 2) * 32;
                word.copy_from_slice(&chunk[start..start + 32]);
            }
            self.write_key(key, &word, "code")?;
        }
        self.write_key(APP_BIO_CODE_VALID, &VALID_CODE, "valid flag")?;
        self.committed = Some(end);
        Ok(())
    }

    fn commit_reply(&mut self, end: UploadEnd) -> String {
        match self.commit(end) {
            Ok(()) => "SUCCESS".into(),
            Err(reason) => format!("ERR {}", reason),
        }
    }
}

impl Resources for BioLoader {
    fn resource_spec() -> ResourceSpec {
        ResourceSpec {
            claimer: "BIO loader".to_string(),
            cores: vec![CoreRequirement::Any],
            fifos: vec![Fifo::Fifo0],
            static_pins: vec![],
            dynamic_pin_count: 17,
        }
    }
}

impl Drop for BioLoader {
    fn drop(&mut self) {
        if let Err(error) = self.stop_and_release() {
            log::error!("BIO loader cleanup failed: {}", error);
            return;
        }
        if let Err(error) = self.bio_ss.release_resources(self.resource_grant.grant_id) {
            log::error!("Cannot release BIO loader grant: {:?}", error);
        }
    }
}

// -- ShellCmdApi implementation ------------------------------------------------

impl<'a> ShellCmdApi<'a> for BioLoader {
    cmd_api!(bio);

    fn process(&mut self, args: String, env: &mut CommonEnv) -> Result<Option<String>, xous::Error> {
        let mut ret = String::new();

        if args == "ready" {
            self.reset_upload(); // bio-loader starts each transfer with this handshake
            env.echo.store(false, std::sync::atomic::Ordering::SeqCst);
            write!(ret, "OK").unwrap();
            return Ok(Some(ret));
        }

        if args == "echo_on" {
            env.echo.store(true, std::sync::atomic::Ordering::SeqCst);
            write!(ret, "OK").unwrap();
            return Ok(Some(ret));
        }

        if args == "echo_off" {
            env.echo.store(false, std::sync::atomic::Ordering::SeqCst);
            write!(ret, "OK").unwrap();
            return Ok(Some(ret));
        }

        if args == "clear" {
            env.echo.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Err(error) = self.stop_and_release() {
                return Ok(Some(format!("ERR {}", error)));
            }
            self.reset_upload();
            // Invalidate the saved image first so boot cannot use a half-cleared configuration.
            for key in [APP_BIO_CODE_VALID, APP_BIO_PINS_INDEX, APP_BIO_CLK_INDEX] {
                if let Err(error) = self.store.write_app_key(key, &[0u8; 32]) {
                    return Ok(Some(format!("ERR cannot clear BIO key {}: {:?}", key, error)));
                }
            }
            write!(ret, "CLEAR").unwrap();
            return Ok(Some(ret));
        }

        if args.starts_with("pin") {
            let arg_list: Vec<&str> = args.split_whitespace().collect();
            let mut pins = Vec::<u8>::new();
            if arg_list.len() >= 2 {
                for pin_str in &arg_list[1..] {
                    if let Ok(pin) = u8::from_str_radix(pin_str, 10) {
                        pins.push(pin);
                    }
                }
                check_pins(&mut pins);
                let mut pin_list = [0u8; 32];
                for (i, p) in pins.iter().enumerate() {
                    pin_list[i] = *p;
                }
                if let Err(e) = self.write_key(APP_BIO_PINS_INDEX, &pin_list, "pins") {
                    return Ok(Some(format!("ERR {}", e)));
                }
                log::info!("Set pin spec of {:x?}", pin_list);
            }
            write!(ret, "OK").unwrap();
            return Ok(Some(ret));
        }

        if args.starts_with("clk") {
            let arg_list: Vec<&str> = args.split_whitespace().collect();
            if arg_list.len() >= 2 {
                if let Ok(clk) = u32::from_str_radix(arg_list[1], 10) {
                    let mut clk_bytes = [0u8; 32];
                    clk_bytes[..4].copy_from_slice(&clk.to_le_bytes());
                    if let Err(e) = self.write_key(APP_BIO_CLK_INDEX, &clk_bytes, "clock") {
                        return Ok(Some(format!("ERR {}", e)));
                    }
                }
            }
            write!(ret, "OK").unwrap();
            return Ok(Some(ret));
        }

        if args.starts_with("reload") {
            env.echo.store(true, std::sync::atomic::Ordering::SeqCst);
            match self.reload() {
                Ok(_) => {
                    write!(ret, "BIO load successful").unwrap();
                    return Ok(Some(ret));
                }
                Err(e) => {
                    write!(ret, "ERR {}", e).unwrap();
                    return Ok(Some(ret));
                }
            }
        }

        if args.starts_with("rx") {
            env.echo.store(true, std::sync::atomic::Ordering::SeqCst);
            self.bio_ss.debug(self.resource_grant.cores[0]);
            let arg_list: Vec<&str> = args.split_whitespace().collect();
            let iters =
                if arg_list.len() >= 2 { usize::from_str_radix(arg_list[1], 10).unwrap_or(1) } else { 1 };
            let timeout = if arg_list.len() >= 3 {
                Duration::from_secs(u64::from_str_radix(arg_list[2], 10).unwrap_or(1))
            } else {
                Duration::from_secs(1)
            };
            for _ in 0..iters {
                let start = std::time::Instant::now();
                while self.fifo.csr.rf(utralib::utra::bio_bdma::SFR_FLEVEL_PCLK_REGFIFO_LEVEL0) == 0 {
                    // wait for entry
                    if std::time::Instant::now().duration_since(start) > timeout {
                        log::info!("timeout");
                        break;
                    }
                }
                let dat = self.fifo.csr.r(utralib::utra::bio_bdma::SFR_RXF0);
                log::info!("{:x?}", dat);
            }
            write!(ret, "OK").unwrap();
            return Ok(Some(ret));
        }

        if args.starts_with("tx") {
            env.echo.store(true, std::sync::atomic::Ordering::SeqCst);
            let arg_list: Vec<&str> = args.split_whitespace().collect();
            if arg_list.len() >= 2 {
                let s = arg_list[1].trim();
                let val = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                    u32::from_str_radix(hex, 16).map_err(|e| e.to_string())
                } else {
                    s.parse::<u32>().map_err(|e| e.to_string())
                };
                let iters =
                    if arg_list.len() == 3 { usize::from_str_radix(arg_list[2], 10).unwrap_or(1) } else { 1 };
                let mut timeout = false;
                if let Ok(val) = val {
                    for _ in 0..iters {
                        let start = std::time::Instant::now();
                        while self.fifo.csr.rf(utralib::utra::bio_bdma::SFR_FLEVEL_PCLK_REGFIFO_LEVEL0) > 7 {
                            // don't overflow the fifo
                            // wait for entry
                            if std::time::Instant::now().duration_since(start) > Duration::from_secs(5) {
                                log::info!("timeout");
                                timeout = true;
                                break;
                            }
                        }
                        if timeout {
                            break;
                        }
                        self.fifo.csr.wo(utralib::utra::bio_bdma::SFR_TXF0, val);
                        log::info!("{:x?}", val);
                    }
                    write!(ret, "OK").unwrap();
                } else {
                    write!(ret, "ERR bad argument").unwrap();
                }
            } else {
                write!(ret, "ERR tx <val> [repeat]").unwrap();
            }
            return Ok(Some(ret));
        }

        if args == "pad" {
            env.echo.store(true, std::sync::atomic::Ordering::SeqCst);
            if self.committed.is_some() {
                return Ok(Some("SUCCESS".into()));
            }
            return Ok(Some(self.commit_reply(UploadEnd::Pad)));
        }

        // -- Decode base64 argument --------------------------------------------
        let b64 = args.trim();
        if b64.is_empty() {
            write!(ret, "ERR").unwrap();
            return Ok(Some(ret));
        }

        let decoded = match B64.decode(b64) {
            Ok(d) => d,
            Err(_) => {
                write!(ret, "ERR").unwrap();
                return Ok(Some(ret));
            }
        };

        if decoded.len() != CHUNK_WIRE_SIZE {
            write!(ret, "ERR").unwrap();
            return Ok(Some(ret));
        }

        // -- Parse fields ------------------------------------------------------
        let index = u16::from_be_bytes([decoded[0], decoded[1]]) as usize;
        // data lives at decoded[2..66]
        let received_crc = u32::from_be_bytes([decoded[66], decoded[67], decoded[68], decoded[69]]);

        // -- Verify CRC over (index bytes || data) -----------------------------
        let computed_crc = crc32fast::hash(&decoded[..CHUNK_INDEX_BYTES + CHUNK_DATA_SIZE]);
        if computed_crc != received_crc {
            write!(ret, "ERR").unwrap();
            return Ok(Some(ret));
        }

        // -- Bounds-check index ------------------------------------------------
        if index >= NUM_CHUNKS {
            write!(ret, "ERR").unwrap();
            return Ok(Some(ret));
        }

        // -- Store chunk (silent overwrite on duplicate) -----------------------
        let mut data_arr = [0u8; CHUNK_DATA_SIZE];
        data_arr.copy_from_slice(&decoded[CHUNK_INDEX_BYTES..CHUNK_INDEX_BYTES + CHUNK_DATA_SIZE]);

        if let Some(end) = self.committed {
            if end == UploadEnd::Chunk(index) && self.chunks[index] == Some(data_arr) {
                return Ok(Some("SUCCESS".into()));
            }
            self.reset_upload();
        }
        let was_empty = self.chunks[index].is_none();
        self.chunks[index] = Some(data_arr);
        if was_empty {
            self.received_count += 1;
        }

        // -- Reply -------------------------------------------------------------
        if self.received_count == NUM_CHUNKS {
            return Ok(Some(self.commit_reply(UploadEnd::Chunk(index))));
        }
        Ok(Some("OK".into()))
    }
}
