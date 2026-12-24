// Compile the distributed shell command on the host. Only the Xous services are doubles.
#![allow(dead_code)]
extern crate self as bao1x_api;
extern crate self as bao1x_hal;
extern crate self as keystore;
extern crate self as log;
extern crate self as utralib;
extern crate self as xous;
extern crate self as xous_names;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::AtomicBool;

macro_rules! cmd_api {
    (bio) => {};
}
#[macro_export]
macro_rules! info { ($($arg:tt)*) => {{ let _ = format_args!($($arg)*); }}; }
#[macro_export]
macro_rules! error { ($($arg:tt)*) => { info!($($arg)*) }; }

#[path = "../../src/cmds/bio.rs"]
mod loader;
#[derive(Debug)]
pub struct Error;
trait ShellCmdApi<'a> {
    fn process(&mut self, args: String, env: &mut CommonEnv) -> Result<Option<String>, Error>;
}
#[derive(Default)]
struct CommonEnv {
    echo: AtomicBool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Fault {
    Write(usize),
    Publish,
    Init,
    Deinit,
    Claim(u8),
    Release(u8),
    Map,
    Unmap,
}
#[derive(Default)]
struct Board {
    keys: BTreeMap<usize, [u8; 32]>,
    owned: BTreeSet<u8>,
    mapped: u32,
    running: bool,
    starts: usize,
    core_image: Vec<u8>,
    writes: usize,
    faults: VecDeque<Fault>,
}
thread_local! { static BOARD: RefCell<Board> = RefCell::new(Board::default()); }
fn board<T>(func: impl FnOnce(&mut Board) -> T) -> T { BOARD.with(|b| func(&mut b.borrow_mut())) }
fn fail(b: &mut Board, op: Fault) -> Result<(), Error> {
    if b.faults.front() == Some(&op) {
        b.faults.pop_front();
        Err(Error)
    } else {
        Ok(())
    }
}
pub mod dabao {
    pub const APP_BIO_CODE_VALID: usize = 2;
    pub const APP_BIO_PINS_INDEX: usize = 1;
    pub const APP_BIO_CLK_INDEX: usize = 0;
    pub const APP_BIO_CODE_INDICES: std::ops::Range<usize> = 3..123;
}
pub struct XousNames;
impl XousNames {
    pub fn new() -> Result<Self, Error> { Ok(Self) }
}
pub struct Keystore;
impl Keystore {
    pub fn new(_: &XousNames) -> Self { Self }

    pub fn read_app_key(&self, k: usize) -> Result<[u8; 32], Error> {
        Ok(board(|b| *b.keys.get(&k).unwrap_or(&[0; 32])))
    }

    pub fn write_app_key(&self, k: usize, v: &[u8; 32]) -> Result<(), Error> {
        board(|b| {
            b.writes += 1;
            fail(b, Fault::Write(k))?;
            if k == dabao::APP_BIO_CODE_VALID && v[0] == 1 {
                fail(b, Fault::Publish)?;
            }
            b.keys.insert(k, *v);
            Ok(())
        })
    }
}
pub mod bio_resources {
    use super::bio::Fifo;
    pub enum CoreRequirement {
        Any,
    }
    pub struct ResourceSpec {
        pub claimer: String,
        pub cores: Vec<CoreRequirement>,
        pub fifos: Vec<Fifo>,
        pub static_pins: Vec<u8>,
        pub dynamic_pin_count: usize,
    }
    #[derive(Debug)]
    pub struct ResourceGrant {
        pub grant_id: usize,
        pub cores: Vec<usize>,
    }
    pub trait Resources {
        fn resource_spec() -> ResourceSpec;
    }
}
pub mod bio {
    use super::bio_resources::*;
    use super::{Error, Fault, board, fail};
    pub enum Fifo {
        Fifo0,
    }
    pub struct TriggerSlot;
    impl TriggerSlot {
        pub fn new_with_raw_value(_: usize) -> Self { Self }
    }
    pub type FifoLevel = TriggerSlot;
    pub struct FifoEventConfig {
        pub which: Fifo,
        pub trigger_slot: TriggerSlot,
        pub level: FifoLevel,
        pub trigger_less_than: bool,
        pub trigger_greater_than: bool,
        pub trigger_equal_to: bool,
    }
    pub struct CoreHandle;
    pub struct CoreCsr {
        pub csr: Csr,
    }
    pub struct Csr;
    impl Csr {
        pub fn rf(&self, _: usize) -> u32 { unreachable!() }

        pub fn r(&self, _: usize) -> u32 { unreachable!() }

        pub fn wo(&mut self, _: usize, _: u32) { unreachable!() }
    }
    impl CoreCsr {
        pub fn from_handle(_: &CoreHandle) -> Self { Self { csr: Csr } }
    }
    pub enum ClockMode {
        TargetFreqInt(u32),
    }
    pub struct CoreConfig {
        pub clock_mode: ClockMode,
    }
    #[derive(Default)]
    pub enum IoConfigMode {
        #[default]
        Overwrite,
        SetOnly,
        ClearOnly,
    }
    #[derive(Default)]
    pub struct IoConfig {
        pub mapped: u32,
        pub mode: IoConfigMode,
    }
    pub struct Bio;
    impl Bio {
        pub fn new() -> Self { Self }

        pub fn claim_resources(&mut self, _: &ResourceSpec) -> Result<ResourceGrant, Error> {
            Ok(ResourceGrant { grant_id: 1, cores: vec![0] })
        }

        pub fn release_resources(&self, _: usize) -> Result<(), Error> { Ok(()) }

        pub unsafe fn get_core_handle(&self, _: Fifo) -> Result<Option<CoreHandle>, Error> {
            Ok(Some(CoreHandle))
        }

        pub fn setup_fifo_event_triggers(&self, _: FifoEventConfig) -> Result<(), Error> { Ok(()) }

        pub fn init_core(
            &self,
            _: usize,
            code: (&[u8], Option<u32>),
            _: CoreConfig,
        ) -> Result<Option<u32>, Error> {
            board(|b| fail(b, Fault::Init))?;
            board(|b| b.core_image = code.0.to_vec());
            Ok(Some(100_000))
        }

        pub fn de_init_core(&self, _: usize) -> Result<(), Error> {
            board(|b| fail(b, Fault::Deinit))?;
            board(|b| b.running = false);
            Ok(())
        }

        pub fn set_core_run_state(&self, _: &ResourceGrant, run: bool) {
            board(|b| {
                b.running = run;
                b.starts += usize::from(run)
            })
        }

        pub fn debug(&self, _: usize) { unreachable!() }

        pub fn claim_dynamic_pin(&self, pin: u8, _: &str) -> Result<(), Error> {
            board(|b| {
                fail(b, Fault::Claim(pin))?;
                b.owned.insert(pin).then_some(()).ok_or(Error)
            })
        }

        pub fn release_dynamic_pin(&self, pin: u8, _: &str) -> Result<(), Error> {
            board(|b| {
                fail(b, Fault::Release(pin))?;
                b.owned.remove(&pin).then_some(()).ok_or(Error)
            })
        }

        pub fn setup_io_config(&self, cfg: IoConfig) -> Result<(), Error> {
            board(|b| match cfg.mode {
                IoConfigMode::Overwrite => panic!("loader must preserve unrelated routes"),
                IoConfigMode::ClearOnly => {
                    fail(b, Fault::Unmap)?;
                    b.mapped &= cfg.mapped;
                    Ok(())
                }
                IoConfigMode::SetOnly => {
                    // An error may arrive after the first mux has changed.
                    b.mapped |= cfg.mapped & cfg.mapped.wrapping_neg();
                    fail(b, Fault::Map)?;
                    b.mapped |= cfg.mapped;
                    Ok(())
                }
            })
        }
    }
}
pub mod utra {
    pub mod bio_bdma {
        pub const SFR_FLEVEL_PCLK_REGFIFO_LEVEL0: usize = 0;
        pub const SFR_RXF0: usize = 1;
        pub const SFR_TXF0: usize = 2;
    }
}
const OTHER_ROUTE: u32 = 1 << 27;
fn saved_board() {
    board(|b| {
        *b = Board::default();
        b.mapped = OTHER_ROUTE;
        let mut pins = [0; 32];
        pins[..3].copy_from_slice(&[1, 2, 3]);
        let mut freq = [0; 32];
        freq[..4].copy_from_slice(&100_000u32.to_le_bytes());
        let mut valid = [0; 32];
        valid[0] = 1;
        b.keys.extend([
            (dabao::APP_BIO_CODE_VALID, valid),
            (dabao::APP_BIO_PINS_INDEX, pins),
            (dabao::APP_BIO_CLK_INDEX, freq),
            (3, [42; 32]),
        ]);
    });
}
fn command(loader: &mut loader::BioLoader, cmd: &str) -> String {
    loader.process(cmd.to_string(), &mut CommonEnv::default()).unwrap().unwrap()
}
fn running() {
    board(|b| {
        assert_eq!(b.owned, BTreeSet::from([1, 2, 3]));
        assert_eq!(b.mapped, OTHER_ROUTE | 0b1110);
        assert!(b.running);
        assert!(b.faults.is_empty());
    });
}
fn reload_failure(fault: Fault, expected: &str, owned: &[u8], route: u32) {
    saved_board();
    let mut loader = loader::BioLoader::new();
    running(); // saved-image automatic load
    board(|b| b.faults.push_back(fault));
    let reply = command(&mut loader, "reload");
    assert!(reply.starts_with("ERR ") && reply.contains(expected), "{reply}");
    board(|b| {
        assert!(!b.running);
        assert_eq!(b.starts, 1);
        assert_eq!(b.owned, owned.iter().copied().collect());
        assert_eq!(b.mapped, OTHER_ROUTE | route);
    });
    assert_eq!(command(&mut loader, "reload"), "BIO load successful");
    running();
}
#[test]
fn unmap_error() { reload_failure(Fault::Unmap, "unmap BIO pins [1, 2, 3]", &[1, 2, 3], 0b1110); }
#[test]
fn release_error() { reload_failure(Fault::Release(2), "release BIO pin 2", &[1, 2], 0); }
#[test]
fn partial_claim_error() { reload_failure(Fault::Claim(3), "claim BIO pin 3", &[], 0); }
#[test]
fn map_error() { reload_failure(Fault::Map, "map BIO pins [1, 2, 3]", &[], 0); }
#[test]
fn failed_boot_mapping_and_failed_rollback_can_be_retried() {
    saved_board();
    board(|b| b.faults.extend([Fault::Map, Fault::Unmap]));
    let mut loader = loader::BioLoader::new();
    board(|b| {
        assert_eq!(b.starts, 0);
        assert_eq!(b.owned, BTreeSet::from([1, 2, 3]));
        assert_eq!(b.mapped, OTHER_ROUTE | 2);
    });
    assert_eq!(command(&mut loader, "reload"), "BIO load successful");
    running();
}
#[test]
fn clear_retries_remaining_reservations() {
    saved_board();
    let mut loader = loader::BioLoader::new();
    board(|b| b.faults.push_back(Fault::Release(2)));
    assert!(command(&mut loader, "clear").starts_with("ERR "));
    assert_eq!(command(&mut loader, "clear"), "CLEAR");
    board(|b| {
        assert!(b.owned.is_empty());
        assert_eq!(b.mapped, OTHER_ROUTE);
        assert!(!b.running);
    });
}

#[test]
fn core_api_errors_leave_core_stopped_until_retry() {
    reload_failure(Fault::Deinit, "deinitialize", &[1, 2, 3], 0b1110);
    reload_failure(Fault::Init, "init core", &[], 0);
}

#[test]
fn rollback_error_identifies_both_failures_and_retains_only_owned_pins() {
    saved_board();
    let mut loader = loader::BioLoader::new();
    board(|b| b.faults.extend([Fault::Claim(3), Fault::Release(1)]));
    let reply = command(&mut loader, "reload");
    assert!(
        reply.starts_with("ERR ") && reply.contains("claim BIO pin 3") && reply.contains("release BIO pin 1"),
        "{reply}"
    );
    board(|b| {
        assert_eq!(b.owned, BTreeSet::from([1]));
        assert_eq!(b.mapped, OTHER_ROUTE);
        assert!(!b.running);
    });
    assert_eq!(command(&mut loader, "reload"), "BIO load successful");
    running();
}

#[test]
fn disjoint_replacement_waits_for_old_pins_to_be_released() {
    saved_board();
    let mut loader = loader::BioLoader::new();
    assert_eq!(command(&mut loader, "pin 4 5"), "OK");
    board(|b| b.faults.push_back(Fault::Release(1)));
    let reply = command(&mut loader, "reload");
    assert!(reply.starts_with("ERR ") && reply.contains("release BIO pin 1"), "{reply}");
    board(|b| assert_eq!(b.owned, BTreeSet::from([1])));
    assert_eq!(command(&mut loader, "reload"), "BIO load successful");
    board(|b| {
        assert_eq!(b.owned, BTreeSet::from([4, 5]));
        assert_eq!(b.mapped, OTHER_ROUTE | 0b110000);
        assert!(b.running);
    });
}

#[path = "console_upload.rs"]
mod upload;
