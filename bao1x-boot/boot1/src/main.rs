#![cfg_attr(not(test), no_main)]
#![cfg_attr(not(test), no_std)]

extern crate alloc;
// contains runtime setup
mod asm;
mod audit;
mod platform;
mod repl;
mod secboot;
mod uf2;
mod version;

use alloc::collections::VecDeque;
use core::{
    cell::RefCell,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

use bao1x_api::{BoardTypeCoding, BootWaitCoding, UsbDefaultSpeed, bollard};
use bao1x_hal::{
    board::KeyPress,
    iox::Iox,
    usb::driver::{PortSpeed, UsbDeviceState},
};
use bao1x_hal::{buram::BackupManager, hardening::*};
use bao1x_hal::{sh1107::Oled128x128, udma::GlobalConfig};
use critical_section::Mutex;
use platform::*;
#[allow(unused_imports)]
use utralib::*;
use ux_api::minigfx::{DrawStyle, FrameBuffer, Point, Rectangle};

use crate::delay;
use crate::platform::usb::glue;
use crate::secboot::try_boot;

// Notes:
// - "Towards" - not a release yet, but working towards the stated milestone
// - Eliminating "Towards" is done at the tag-out point.
// - The "base" name is the name of the signing key used in the release.
const RELEASE_DESCRIPTION: &'static str = "0.10.2 bao1";

static UART_RX: Mutex<RefCell<VecDeque<u8>>> = Mutex::new(RefCell::new(VecDeque::new()));
#[allow(dead_code)]
static USB_RX: Mutex<RefCell<VecDeque<u8>>> = Mutex::new(RefCell::new(VecDeque::new()));
static USB_TX: Mutex<RefCell<VecDeque<u8>>> = Mutex::new(RefCell::new(VecDeque::new()));
static USB_CONNECTED: AtomicBool = AtomicBool::new(false);
static DISK_BUSY: AtomicBool = AtomicBool::new(false);

// limit incoming characters to 16k unhandled input queue. This should be large enough
// to handle e.g. uf2 packets and other serial transfers, but small enough not to exhaust
// the 256k heap allocated to the loader.
const RX_BUFFER_LIMIT: usize = 16384;

// telemetry for updates. Has to be accessible in an interrupt context, hence the Atomics
static BAREMETAL_BYTES: AtomicU32 = AtomicU32::new(0);
static KERNEL_BYTES: AtomicU32 = AtomicU32::new(0);
static SWAP_BYTES: AtomicU32 = AtomicU32::new(0);
static APP_BYTES: AtomicU32 = AtomicU32::new(0);
static IS_BAOSEC: AtomicBool = AtomicBool::new(false);

pub fn uart_irq_handler() {
    use crate::debug::SerialRead;
    let mut uart = crate::debug::Uart {};

    loop {
        match uart.getc() {
            Some(c) => {
                critical_section::with(|cs| {
                    let mut queue = UART_RX.borrow(cs).borrow_mut();

                    // Check length before pushing
                    if queue.len() < RX_BUFFER_LIMIT {
                        queue.push_back(c);
                    }
                    // If over limit, we simply drop 'c' (discard it)
                });
            }
            _ => break,
        }
    }
}

/// Entrypoint
///
/// # Safety
///
/// This function is safe to call exactly once.
#[export_name = "rust_entry"]
pub unsafe extern "C" fn rust_entry() -> ! {
    // clocks and TRNG are set up by boot0 already
    let mut csprng = Csprng::new();
    csprng.random_delay();

    let one_way = bao1x_hal::acram::OneWayCounter::new();
    let mut board_type =
        one_way.get_decoded::<bao1x_api::BoardTypeCoding>().expect("Board type coding error");

    // crate::println_d!("TX_IDLE: {:?}", crate::platform::usb::TX_IDLE.load(Ordering::SeqCst));
    let perclk: u32;
    (board_type, perclk) = crate::platform::early_init(board_type);
    // ensure we're running off the PLL
    csprng.random_delay();
    bollard!(die, 4);
    check_pll();

    #[cfg(not(feature = "alt-boot1"))]
    crate::println!("\n~~Boot1 up! ({}: {})~~\n", crate::version::SEMVER, RELEASE_DESCRIPTION);
    #[cfg(feature = "alt-boot1")]
    crate::println!("\n~~Alt-Boot1 up! ({}: {})~~\n", crate::version::SEMVER, RELEASE_DESCRIPTION);
    crate::println!("Configured board type: {:?}", board_type);

    #[cfg(feature = "alt-boot1")]
    {
        // in alt-boot1, always enable bootwait - otherwise we enter a boot loop
        while one_way.get_decoded::<bao1x_api::BootWaitCoding>().expect("couldn't fetch flag")
            != bao1x_api::BootWaitCoding::Enable
        {
            one_way.inc_coded::<bao1x_api::BootWaitCoding>().unwrap();
        }
    }

    if board_type == BoardTypeCoding::Baosec {
        IS_BAOSEC.store(true, Ordering::SeqCst);
    }
    #[cfg(feature = "oem-baosec-lite")]
    if board_type == BoardTypeCoding::Oem {
        IS_BAOSEC.store(true, Ordering::SeqCst);
    }

    let iox = Iox::new(utra::iox::HW_IOX_BASE as *mut u32);

    let mut current_key = if let Some(key) = crate::platform::get_key(&board_type, &iox) {
        // TODO: on baosec v2, we should not get Invalid keys. However, as we wait for the new
        // boards to come in this will be a thing.
        if key != KeyPress::Invalid {
            // skip boot if a key is pressed; record what key it is so we know to check that it has
            // become *unpressed* before looking for a new press
            Some(key)
        } else {
            None
        }
    } else {
        None
    };

    let one_way = bao1x_hal::acram::OneWayCounter::new();
    let boot_wait = one_way.get_decoded::<BootWaitCoding>().expect("internal error");

    // ensure we're running off the PLL
    csprng.random_delay();
    bollard!(die, 4);
    check_pll();
    // Follow up the mesh check in boot1 - it takes 100ms or so for the mesh to settle, we can't afford
    // to wait that long in boot0.
    // Note: for alpha firmwares that don't set up the mesh check, it's thought that this won't create
    // a false alarm because you effectively have a settling time from "whatever" the pattern is by default.
    // So, what alpha users miss out on is the half of the states set up & checked by boot0 in the beta+
    // firmwares.
    bao1x_hal::hardening::mesh_check_and_react(&mut csprng, &one_way);
    bollard!(die, 4);
    // Mesh check takes 100ms for the signal to propagate. Setup the mesh check here, then check the
    // result in loader. This is the opposite polarity of what was checked in boot0.
    mesh_setup(true, None);
    bollard!(die, 4);
    // This checks the attack counter and applies a reaction policy. This is done in boot1 so that it
    // has a chance to be updated.
    bao1x_hal::hardening::apply_attack_policy(&mut csprng, &one_way);

    // this triggers template code that handles third party code: at a minimum, collateral keys.
    #[cfg(feature = "thirdparty")]
    thirdparty_init();

    // This causes the chip to automatically emit an audit log on the first few boots. The main
    // purpose of this is to get a reading out of the chip probe station if the chip was programmed
    // correctly or not. Apparently it is "impossible" to send serial data to the chip, and it's
    // questionable even if I can attach a serial adapter to the probe station - the chip tester
    // is claiming the best they can do is "give me an oscilloscope trace of the serial line".
    // I think there is some restriction on what equipment is allowed to connect to the tester, but
    // everyone is being super-dodgy about answering any question I have about this.
    #[cfg(not(feature = "alt-boot1"))]
    crate::audit::early_audit();

    // Below is our first divergence out of boot1, and thus, all security checks must happen above
    // this line!
    // If warm boot, always go straight to booting - don't override with key press.
    let bu = BackupManager::new();
    if bu.get_flags().warm_boot() || (boot_wait == BootWaitCoding::Disable && current_key.is_none()) {
        // diverges if there is code to run
        try_boot(false, &mut csprng);
        // or_die == false means the rest of this gets run if there is no valid image
    }

    if boot_wait == BootWaitCoding::Enable {
        crate::println!("Boot bypassed because bootwait was enabled");
    } else if current_key.is_some() {
        crate::println!("Boot bypassed with keypress: {:?}", current_key);
    }

    // grab a handle to the OLED if it exists on the board.
    let mut udma_global = GlobalConfig::new();
    let mut oled_iox = iox.clone();
    #[cfg(feature = "oem-baosec-lite")]
    let mut oled = if board_type == BoardTypeCoding::Oem {
        Some(bao1x_hal::sh1107::Oled128x128::new(
            bao1x_hal::sh1107::MainThreadToken::new(),
            perclk,
            &mut oled_iox,
            &mut udma_global,
        ))
    } else {
        None
    };
    #[cfg(not(feature = "oem-baosec-lite"))]
    let mut oled = if board_type == BoardTypeCoding::Baosec {
        bao1x_hal::board::assert_periph_reset(&iox, false);
        let oled_pwr = bao1x_hal::board::setup_oled_power_pin(&iox);
        iox.set_gpio_pin(oled_pwr.0, oled_pwr.1, bao1x_api::IoxValue::High);

        Some(bao1x_hal::sh1107::Oled128x128::new(
            bao1x_hal::sh1107::MainThreadToken::new(),
            perclk,
            &mut oled_iox,
            &mut udma_global,
        ))
    } else {
        None
    };

    // put both options for USB port switch into SE0 - at this point we may not know what board
    // type we have. This works for both dabao and for baosec.
    let se0_baosec = bao1x_hal::board::setup_usb_pins(&iox);
    let se0_dabao = crate::platform::setup_dabao_se0_pin(&iox);
    iox.set_gpio_pin(se0_baosec.0, se0_baosec.1, bao1x_api::IoxValue::Low);
    iox.set_gpio_pin(se0_dabao.0, se0_dabao.1, bao1x_api::IoxValue::Low);
    // use the USB disconnect time to initialize the display - at least 100ms is
    // needed after reset for the display to initialize
    if let Some(ref mut sh1107) = oled {
        // show the boot logo
        sh1107.init().ok();
        delay(100);
        sh1107.blit_screen(&ux_api::bitmaps::baochip128x128::BITMAP);
        sh1107.draw().ok();
        delay(150);
    } else {
        delay(250);
    }

    delay(250);
    // setup the USB port
    let (mut last_usb_state, mut portsc) = match one_way.get_decoded::<UsbDefaultSpeed>() {
        Ok(UsbDefaultSpeed::Full) => glue::setup(Some(PortSpeed::Fs)),
        _ => glue::setup(Some(PortSpeed::Hs)),
    };
    delay(150);

    // release SE0
    iox.set_gpio_pin(se0_baosec.0, se0_baosec.1, bao1x_api::IoxValue::High);
    iox.set_gpio_pin(se0_dabao.0, se0_dabao.1, bao1x_api::IoxValue::High);
    // return the pin to an input
    match board_type {
        BoardTypeCoding::Dabao | BoardTypeCoding::Oem => {
            crate::platform::setup_dabao_boot_pin(&iox);
        }
        _ => {
            // no need to switch back
        }
    }
    // USB should have a solid shot of connecting now.
    crate::println!("USB device ready");
    if let Some(ref mut sh1107) = oled {
        marquee(sh1107, "Update mode");
    }

    // if Baosec, initialize the QPI SPI flash interface (for receiving updates)
    if board_type == BoardTypeCoding::Baosec {
        crate::glue::setup_spim(perclk);
    }
    #[cfg(feature = "oem-baosec-lite")]
    if board_type == BoardTypeCoding::Oem {
        crate::glue::setup_spim(perclk);
    }

    // it's in this loop that the board type would be set after initial boot
    let mut repl = crate::repl::Repl::new(perclk);
    let mut new_key: Option<KeyPress>;
    loop {
        let (new_usb_state, new_portsc) = glue::usb_status();

        // update key state
        new_key = crate::platform::get_key(&board_type, &iox);
        if current_key.is_some() && new_key.is_none() {
            delay(10);
            // debounce the release
            new_key = crate::platform::get_key(&board_type, &iox);
        }
        // break if a key is pressed, but only after we have detected the original key being released
        if new_key.is_some() && current_key.is_none() {
            break;
        }
        current_key = new_key;

        // provide feedback when connection is established
        if new_usb_state != last_usb_state {
            crate::println_d!("new state {:?}", new_usb_state);
            if new_usb_state == UsbDeviceState::Configured {
                crate::println!("USB is connected!");
                crate::println!("Console moved to USB serial");
                last_usb_state = new_usb_state;
                USB_CONNECTED.store(true, core::sync::atomic::Ordering::SeqCst);
                if let Some(ref mut sh1107) = oled {
                    marquee(sh1107, "Connected");
                }
            }
        }

        // repl handling; USB is entirely interrupt driven, so there is no loop to handle it
        if USB_CONNECTED.load(Ordering::SeqCst) {
            // fetch characters from the Rx buffer
            critical_section::with(|cs| {
                let mut queue = USB_RX.borrow(cs).borrow_mut();
                while let Some(byte) = queue.pop_front() {
                    repl.rx_char(byte);
                }
            });

            // Process any command line requests
            match repl.process() {
                Err(e) => {
                    if let Some(m) = e.message {
                        crate::println!("{}", m);
                        repl.abort_cmd();
                    }
                }
                _ => (),
            };
            if !DISK_BUSY.load(Ordering::SeqCst) {
                glue::flush_tx();
            }
        } else {
            // Handle keyboard events.
            critical_section::with(|cs| {
                let mut queue = UART_RX.borrow(cs).borrow_mut();
                while let Some(byte) = queue.pop_front() {
                    repl.rx_char(byte);
                }
            });

            // Process any command line requests
            match repl.process() {
                Err(e) => {
                    if let Some(m) = e.message {
                        crate::println!("{}", m);
                        repl.abort_cmd();
                    }
                }
                _ => (),
            };
        }

        // break out of the loop when USB is disconnected
        if new_portsc != portsc {
            portsc = new_portsc;
            crate::println_d!("new portsc {:x}", portsc);
            if glue::is_disconnected(portsc) && new_usb_state == UsbDeviceState::Configured {
                crate::println_d!("USB disconnected!");
                USB_CONNECTED.store(false, core::sync::atomic::Ordering::SeqCst);
                // last_usb_state = UsbDeviceState::NotAttached;
                break;
            }
        }
    }

    // ensure we're running off the PLL
    csprng.random_delay();
    bollard!(die, 4);
    check_pll();

    // se0 exact mapping should be known by now. Set the off-target mapping to an input - this is the safest
    // option - and then pass the on-target mapping into the boot() routine
    let (se0_port, se0_pin) = match board_type {
        BoardTypeCoding::Baosec => {
            iox.set_gpio_dir(se0_dabao.0, se0_dabao.1, bao1x_api::IoxDir::Input);
            (se0_baosec.0, se0_baosec.1)
        }
        #[cfg(feature = "oem-baosec-lite")]
        BoardTypeCoding::Oem => {
            iox.set_gpio_dir(se0_dabao.0, se0_dabao.1, bao1x_api::IoxDir::Input);
            (se0_baosec.0, se0_baosec.1)
        }
        _ => {
            iox.set_gpio_dir(se0_baosec.0, se0_baosec.1, bao1x_api::IoxDir::Input);
            (se0_dabao.0, se0_dabao.1)
        }
    };
    boot(&iox, oled, se0_port, se0_pin, &mut csprng)
}

pub fn boot(
    iox: &Iox,
    mut oled: Option<Oled128x128>,
    se0_port: bao1x_api::IoxPort,
    se0_pin: u8,
    csprng: &mut Csprng,
) -> ! {
    if let Some(ref mut sh1107) = oled {
        marquee(sh1107, "Booting...");
    }

    // stop the USB subsystem so it can be re-init'd by the next stage.
    // without this, USB init will hang later on.
    glue::shutdown();
    iox.set_gpio_dir(se0_port, se0_pin, bao1x_api::IoxDir::Output);
    iox.set_gpio_pin(se0_port, se0_pin, bao1x_api::IoxValue::Low); // put the USB port into SE0, so we re-enumerate with the OS stack

    // check that all pages in the SPI memory page cache have been written out
    critical_section::with(|cs| {
        if let Some(assembler) = &mut *crate::glue::SECTOR_TRACKER.borrow(cs).borrow_mut() {
            if assembler.active_pages() > 0 {
                loop {
                    if let Some((addr, data)) = assembler.take_next_incomplete() {
                        // the "holes" will just have 0 in them, which is fine for these purposes
                        // the primary case that triggers this is when the last sector written doesn't fill
                        // up a whole page.
                        crate::print_d!("Flushing final swap page at {:x}", addr);
                        crate::glue::write_spim_page(addr, data);
                    } else {
                        break;
                    }
                }
            }
        }
    });

    // reset instead of boot
    #[cfg(feature = "alt-boot1")]
    {
        let mut rcurst = CSR::new(utra::sysctrl::HW_SYSCTRL_BASE as *mut u32);
        rcurst.wo(utra::sysctrl::SFR_RCURST0, 0x55AA);
    }

    // when we get to this point, there's only two options...
    try_boot(true, csprng);
    unreachable!("`or_die = true` means this should be unreachable");
}

pub fn marquee(sh1107: &mut Oled128x128, msg: &str) {
    use bao1x_hal::sh1107::{COLUMN, ROW};
    use ux_api::bitmaps::baochip128x128::MARQUEE_BELOW;

    // blank out the marquee
    ux_api::minigfx::op::rectangle(
        sh1107,
        Rectangle::new_with_style(
            Point::new(0, MARQUEE_BELOW as isize),
            Point::new(COLUMN, ROW),
            DrawStyle::new(ux_api::minigfx::PixelColor::Dark, ux_api::minigfx::PixelColor::Dark, 1),
        ),
        None,
        false,
    );

    // now try best-effort to fit the message. No word-wrapping here.
    let msg_width = msg.len() as isize * crate::gfx::CHAR_WIDTH;
    let x_pos = (COLUMN - msg_width) / 2;
    let y_midline = MARQUEE_BELOW as isize + (ROW - MARQUEE_BELOW as isize) / 2;
    let y_pos = y_midline - crate::gfx::CHAR_HEIGHT / 2;
    gfx::msg(
        sh1107,
        msg,
        Point::new(x_pos, y_pos),
        bao1x_hal::sh1107::Mono::White.into(),
        bao1x_hal::sh1107::Mono::Black.into(),
    );
    sh1107.draw().ok();
}

/// This is a *demonstration* of how one might handle collateral keys. It's fine to use, but third parties may
/// also want to layer in other initializations or tricks in this stub. If this feature is active while the
/// image is signed with any Baochip keys, the RRAM will churn on collateral, ping-ponging between erase and
/// provisioned states.
#[cfg(feature = "thirdparty")]
fn thirdparty_init() {
    use alloc::vec::Vec;

    use bao1x_api::{
        COLLATERAL_ERASURE_ALIAS, COLLATERAL_PUBLIC, OEM_MODE, SLOT_ELEMENT_LEN_BYTES,
        offsets::DataSlotAccess,
    };
    use bao1x_hal::{ERASE_VALUE, acram::AccessSettings, rram::Reram};

    let slot_mgr = bao1x_hal::acram::SlotManager::new();
    let owc = bao1x_hal::acram::OneWayCounter::new();

    if owc.get(OEM_MODE).expect("couldn't check OEM mode") == 0 {
        // safety: OEM_MODE is checked to be in-range
        unsafe { owc.inc(OEM_MODE).expect("couldn't set OEM mode") };
    }

    // we can only check the public slot - the private slots always read as 0
    if slot_mgr.read(&COLLATERAL_PUBLIC).unwrap().iter().all(|&b| b == 0 || b == ERASE_VALUE) {
        let mut rram = Reram::new();
        crate::println!("Generating collateral keys...");
        // collateral keys are erased - provision them. Only invoke the TRNG here because it is "expensive" to
        // build
        let mut trng = crate::trng::ManagedTrng::new();
        if slot_mgr
            .get_acl(&COLLATERAL_ERASURE_ALIAS)
            .unwrap_or(AccessSettings::Data(DataSlotAccess::new_with_raw_value(0xFFFF_FFFF)))
            .raw_u32()
            != 0
        {
            // clear the ACL so we can operate on the data
            // Don't panic on failure: the panic can be used as a primitive to prevent
            // further erasure.
            slot_mgr
                .set_acl(
                    &mut rram,
                    &COLLATERAL_ERASURE_ALIAS,
                    &AccessSettings::Data(DataSlotAccess::new_with_raw_value(0)),
                )
                .ok();
        }
        let mut keys: Vec<u8> = alloc::vec![0u8; COLLATERAL_ERASURE_ALIAS.len() * SLOT_ELEMENT_LEN_BYTES];
        for key in keys.chunks_exact_mut(SLOT_ELEMENT_LEN_BYTES) {
            key.copy_from_slice(&trng.generate_key());
        }
        slot_mgr
            .write(&mut rram, &COLLATERAL_ERASURE_ALIAS, &keys)
            .expect("couldn't commit fresh collateral");

        #[cfg(feature = "unsafe-debug")]
        crate::println!("bef acl {:x?}", slot_mgr.read(&COLLATERAL_ERASURE_ALIAS));

        // restores ACLs after write operation
        crate::platform::slots::check_slots();

        // the below is not actually unsafe anymore, but it is the comparison point against the unsafe
        // print operation above
        #[cfg(feature = "unsafe-debug")]
        crate::println!("aft acl sec {:x?}", slot_mgr.read(&bao1x_api::COLLATERAL_SECRET));
        #[cfg(feature = "unsafe-debug")]
        crate::println!("aft acl pub {:x?}", slot_mgr.read(&COLLATERAL_PUBLIC));
    }

    if slot_mgr.read(&COLLATERAL_PUBLIC).unwrap().iter().all(|&b| b == 0 || b == ERASE_VALUE) {
        crate::println!("Collateral is not correct")
    } else {
        crate::println!("Collateral public value is all non-zero, non-erase");
    }
    // NB: run `audit` to examine the collateral audit key in slot 3
}
