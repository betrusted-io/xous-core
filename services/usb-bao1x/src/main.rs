mod api;
#[cfg(all(feature = "ccid-openpgp", target_os = "xous"))]
mod ccid_transport;
mod debug;
mod ep_budget;
#[cfg(target_os = "xous")]
mod hw;
#[cfg(not(target_os = "xous"))]
mod main_hosted;
mod mappings;

#[derive(num_derive::FromPrimitive, num_derive::ToPrimitive, Debug)]
#[cfg(target_os = "xous")]
enum TimeoutOp {
    Pump,
    InvalidCall,
    Quit,
}

#[derive(Debug)]
#[cfg(all(target_os = "xous", not(feature = "ccid-openpgp")))]
enum SerialListenMode {
    // this just causes data incoming to be printed to the debug log; it is the default
    NoListener,
    // this assumes there will be a CR/LF character to delimit lines (the `char` arg), and
    // will buffer data until two conditions are met: 1) a listener is hooked and 2) a CR/LF is received.
    // This will "infinitely" buffer incoming characters if no listener is hooked.
    AsciiListener(Option<char>),
    // this will simply buffer the data until the `usize` argument is met and passes it back to
    // hooked listener. If this mode is set and there is no listener, it will buffer data "indefinitely"
    // (e.g. until local heap is exhausted and the system panics)
    BinaryListener,
    // this will take any serial input and pass it on as if one was typing at the console
    ConsoleListener,
}

fn main() -> ! {
    #[cfg(target_os = "xous")]
    main_hw();
    #[cfg(not(target_os = "xous"))]
    main_hosted::main_hosted();
}

#[cfg(target_os = "xous")]
pub(crate) fn main_hw() -> ! {
    use core::convert::TryFrom;
    use core::num::NonZeroU8;
    use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    #[cfg(feature = "ccid-openpgp")]
    use std::cell::RefCell;
    use std::collections::VecDeque;
    // Install a local panic handler
    #[cfg(feature = "debug-print-usb")]
    use std::panic;
    #[cfg(feature = "ccid-openpgp")]
    use std::rc::Rc;
    use std::sync::Arc;

    use api::*;
    use bao1x_api::IoGpio;
    use bao1x_api::keyboard::KeyMap;
    #[cfg(all(feature = "board-baosec", not(feature = "oem-baosec-lite")))]
    use bao1x_hal::axp2101::VbusIrq;
    use bao1x_hal::usb::driver::{CorigineUsb, CorigineWrapper};
    use hw::{Bao1xUsb, UsbIrqReq};
    use num_traits::*;
    use packed_struct::PackedStructSlice;
    use usb_device::class_prelude::*;
    use utralib::{AtomicCsr, utra};
    use xous::msg_scalar_unpack;
    use xous_ipc::Buffer;
    use xous_usb_hid::device::fido::RawFidoReport;
    use xous_usb_hid::page::Keyboard;

    #[cfg(feature = "usbd-debug")]
    bao1x_hal::claim_duart();

    #[cfg(feature = "debug-print-usb")]
    panic::set_hook(Box::new(|info| {
        crate::println!("{}", info);
    }));

    log_server::init_wait().unwrap();
    log::set_max_level(log::LevelFilter::Info);
    log::info!("my PID is {}", xous::process::id());

    let xns = xous_names::XousNames::new().unwrap();
    let usbdev_sid = xns.register_name(api::SERVER_NAME_USB_DEVICE, None).expect("can't register server");
    let cid = xous::connect(usbdev_sid).expect("couldn't create suspend callback connection");
    log::trace!("registered with NS -- {:?}", usbdev_sid);
    let tt = ticktimer::Ticktimer::new().unwrap();

    let serial_number = std::env::vars()
        .find(|(key, _value)| key == "PUBLIC_SERIAL")
        .map(|(_key, value)| value)
        .expect("Missing PUBLIC_SERIAL in environment");

    let usb_mapping = xous::syscall::map_memory(
        xous::MemoryAddress::new(bao1x_hal::usb::utra::CORIGINE_USB_BASE),
        None,
        bao1x_hal::usb::utra::CORIGINE_USB_LEN,
        xous::MemoryFlags::R | xous::MemoryFlags::W,
    )
    .expect("couldn't reserve register pages");
    let ifram_range = xous::syscall::map_memory(
        xous::MemoryAddress::new(bao1x_hal::usb::driver::CRG_UDC_MEMBASE),
        xous::MemoryAddress::new(bao1x_hal::usb::driver::CRG_UDC_MEMBASE), /* make P & V addresses
                                                                            * line up */
        bao1x_hal::usb::driver::CRG_IFRAM_PAGES * 0x1000,
        xous::MemoryFlags::R | xous::MemoryFlags::W,
    )
    .expect("couldn't allocate IFRAM pages");
    assert!(
        bao1x_hal::usb::driver::CRG_UDC_TOTAL_MEM_LEN <= bao1x_hal::usb::driver::CRG_IFRAM_PAGES * 0x1000
    );
    log::debug!(
        "total memory len: {:x}, allocated: {:x}",
        bao1x_hal::usb::driver::CRG_UDC_TOTAL_MEM_LEN,
        bao1x_hal::usb::driver::CRG_IFRAM_PAGES * 0x1000
    );
    let irq_range = xous::syscall::map_memory(
        xous::MemoryAddress::new(utra::irqarray1::HW_IRQARRAY1_BASE),
        None,
        0x1000,
        xous::MemoryFlags::R | xous::MemoryFlags::W,
    )
    .expect("couldn't allocate IRQ1 pages");
    let usb = AtomicCsr::new(usb_mapping.as_ptr() as *mut u32);
    let irq_csr = AtomicCsr::new(irq_range.as_ptr() as *mut u32);
    log::debug!("IRQ1 csr: {:x} -> {:x}", utra::irqarray1::HW_IRQARRAY1_BASE, unsafe {
        irq_csr.base() as usize
    });

    let mut corigine_usb =
        unsafe { CorigineUsb::new(ifram_range.as_ptr() as usize, usb.clone(), irq_csr.clone()) };
    corigine_usb.reset(); // initial reset of the core; we want some time to pass before doing the next items

    // safety: this is only safe because we will actually claim the IRQ after all the initializations are
    // done, and we promise not to enable interrupts until that time, either.
    unsafe {
        corigine_usb.irq_claimed();
        log::debug!("claimed irq");
    }
    let cw = CorigineWrapper::new(corigine_usb);
    let usb_alloc = UsbBusAllocator::new(cw.clone());
    let mut ep_ledger = crate::ep_budget::EpBudgetLedger::new("bao1x USB composite");

    // Notes:
    //  - Most drivers would `Box()` the hardware management structure to make sure the compiler doesn't move
    //    its location. However, we can't do this here because we are trying to maintain compatibility with
    //    another crate that implements the USB stack which can't handle Box'd structures.
    //  - It is safe to call `.init()` repeatedly because within `init()` we have an atomic bool that tracks
    //    if the interrupt handler has been hooked, and ignores further requests to hook it.
    // Persona A: CCID images allocate CCID+FIDO+NKRO only (6/8 Corigine slots; CCID bulk-only).
    // USB CDC (debug and provisioning) is not present — console/log mirroring stays on
    // xous-log UART/DUART (services/xous-log/.../bao1x). PIN lines in PDDB are offline-only.
    #[cfg(feature = "ccid-openpgp")]
    let ccid_rx_q = Rc::new(RefCell::new(VecDeque::new()));

    #[cfg(not(feature = "ccid-openpgp"))]
    let mut cu = Box::new(Bao1xUsb::new(
        usb.clone(),
        irq_csr.clone(),
        cid,
        cw,
        &usb_alloc,
        &serial_number,
        &mut ep_ledger,
    ));

    #[cfg(feature = "ccid-openpgp")]
    let mut cu = Box::new({
        let ccid = hw::make_ccid_transport(&usb_alloc, ccid_rx_q.clone(), cid, &mut ep_ledger);
        Bao1xUsb::new(
            usb.clone(),
            irq_csr.clone(),
            cid,
            cw,
            &usb_alloc,
            &serial_number,
            &mut ep_ledger,
            ccid,
            ccid_rx_q,
        )
    });

    // Match boot1 SE0 / EMS4000 sequencing (bao1x-boot/boot1/src/main.rs ~220–247):
    // setup_usb_pins → Low → delay(X≈500) → controller init → delay(Y=150) → High.
    let iox = bao1x_api::IoxHal::new();
    let (se0_port, se0_pin) = bao1x_hal::board::setup_usb_pins(&iox);
    iox.set_gpio_pin_value(se0_port, se0_pin, bao1x_api::IoxValue::Low);
    // boot1 Low hold before glue::setup is ~500 ms (OLED or non-OLED path).
    tt.sleep_ms(500).ok();
    cu.init();
    // boot1 delay(150) after glue::setup before SE0 High (main.rs:243).
    tt.sleep_ms(150).ok();
    iox.set_gpio_pin_value(se0_port, se0_pin, bao1x_api::IoxValue::High);

    // Prime CCID bulk OUT once before the main loop / first host traffic.
    // Corigine UsbBus::read only queues a receive TRB after SET_ADDRESS
    // (`address_is_set`); this call is a best-effort early attempt. A one-shot
    // prime also runs in the main loop on the first LinkStatus that reports
    // Configured (outside the USB IRQ path).
    #[cfg(feature = "ccid-openpgp")]
    {
        cu.ccid.prime_bulk_out();
    }

    // Serial driver variables (USB CDC debug — not allocated on Persona A ccid-openpgp images)
    #[cfg(not(feature = "ccid-openpgp"))]
    let mut serial_listener: Option<xous::MessageEnvelope> = None;
    #[cfg(not(feature = "ccid-openpgp"))]
    let mut serial_listen_mode: SerialListenMode = SerialListenMode::NoListener;
    #[cfg(not(feature = "ccid-openpgp"))]
    let mut serial_buf = Vec::<u8>::new();
    #[cfg(not(feature = "ccid-openpgp"))]
    let mut serial_rx_trigger = false; // when true, the condition was met to pass data to the listener (but the listener was not yet installed)

    // under the theory that PIDs cannot be forged.
    // also if someone commandeers a process, all bets are off within that process (this is a general
    // statement)
    let mut fido_listener_pid: Option<NonZeroU8> = None;
    let mut fido_listener: Option<xous::MessageEnvelope> = None;
    let mut fido_rx_queue: VecDeque<[u8; 64]> = VecDeque::new();

    #[cfg(all(feature = "ccid-openpgp", not(feature = "ccid-echo")))]
    let mut ccid_listener_pid: Option<NonZeroU8> = None;
    #[cfg(all(feature = "ccid-openpgp", not(feature = "ccid-echo")))]
    let mut ccid_listener: Option<xous::MessageEnvelope> = None;
    let mut autotype_delay_ms = 30;

    // event observer connection
    let mut observer_conn: Option<xous::CID> = None;
    let mut observer_op: Option<usize> = None;

    // manage FIDO Rx timeouts -- not tested yet
    let to_server = xous::create_server().unwrap();
    let to_conn = xous::connect(to_server).unwrap();
    // we don't have AtomicU64 on this platform, so we suffer from a rollover condition in timeouts once every
    // 46 days this manifests as a timeout that happens to be scheduled on the rollover being rounded to a
    // max limit timeout of 5 seconds, and/or an immediate timeout happening during the 5 seconds before
    // the 46-day limit
    let target_time_lsb = Arc::new(AtomicU32::new(0));
    let to_run = Arc::new(AtomicBool::new(false));
    const MAX_TIMEOUT_LIMIT_MS: u32 = 5000;
    const POLL_INTERVAL_MS: u64 = 50;
    std::thread::spawn({
        let cid = cid;
        let to_conn = to_conn;
        let target_time_lsb = target_time_lsb.clone();
        let to_run = to_run.clone();
        move || {
            let tt = ticktimer::Ticktimer::new().unwrap();
            let mut msg_opt = None;
            let mut return_type = 0;
            let mut next_wake = tt.elapsed_ms();
            loop {
                xous::reply_and_receive_next_legacy(to_server, &mut msg_opt, &mut return_type).unwrap();
                let msg = msg_opt.as_mut().unwrap();
                // loop only consumes CPU time when a timeout is active. Once it has timed out,
                // it will wait for a new pump call.
                let now = tt.elapsed_ms();
                let opcode =
                    num_traits::FromPrimitive::from_usize(msg.body.id()).unwrap_or(TimeoutOp::InvalidCall);
                log::debug!("Timeout thread: {:?}", opcode);
                match opcode {
                    TimeoutOp::Pump => {
                        if to_run.load(Ordering::SeqCst) {
                            let tt_lsb = target_time_lsb.load(Ordering::SeqCst);
                            if tt_lsb >= (now as u32) || (now as u32) - tt_lsb > MAX_TIMEOUT_LIMIT_MS
                            // limits rollover case
                            {
                                xous::try_send_message(
                                    cid,
                                    xous::Message::new_scalar(
                                        Opcode::U2fRxTimeout.to_usize().unwrap(),
                                        0,
                                        0,
                                        0,
                                        0,
                                    ),
                                )
                                .ok();
                                // no need to set to_run to `false` because a Pump message isn't initiated;
                                // the loop de-facto stops from a lack of new Pump messages
                            } else {
                                if next_wake <= now {
                                    next_wake = now + POLL_INTERVAL_MS;
                                    tt.sleep_ms(POLL_INTERVAL_MS as usize).ok();
                                    xous::try_send_message(
                                        to_conn,
                                        xous::Message::new_scalar(
                                            TimeoutOp::Pump.to_usize().unwrap(),
                                            0,
                                            0,
                                            0,
                                            0,
                                        ),
                                    )
                                    .ok();
                                } else {
                                    // don't issue more wakeups if we already have a wakeup scheduled
                                }
                            }
                        }
                    }
                    TimeoutOp::Quit => {
                        if let Some(scalar) = msg.body.scalar_message_mut() {
                            scalar.id = 0;
                            scalar.arg1 = 1;
                            break;
                        }
                    }
                    TimeoutOp::InvalidCall => {
                        log::error!(
                            "Unknown opcode received in FIDO Rx timeout handler: {:?}",
                            msg.body.id()
                        );
                    }
                }
            }
            // safety: server must have no pending blocking messages or lent pages
            unsafe {
                xous::destroy_server(to_server).unwrap();
            }
        }
    });

    // Periodic CCID bulk-OUT re-arm: Corigine can drop the OUT TRB after inline IN
    // responses or between host sessions while staying Configured. Sleep + scalar to
    // main (same pattern as the U2F timeout pump) so priming stays off the USB IRQ path.
    #[cfg(all(feature = "ccid-openpgp", target_os = "xous"))]
    std::thread::spawn({
        let cid = cid;
        move || {
            let tt = ticktimer::Ticktimer::new().unwrap();
            const CCID_PRIME_INTERVAL_MS: usize = 100;
            loop {
                tt.sleep_ms(CCID_PRIME_INTERVAL_MS).ok();
                xous::try_send_message(
                    cid,
                    xous::Message::new_scalar(Opcode::CcidPrimeBulkOut.to_usize().unwrap(), 0, 0, 0, 0),
                )
                .ok();
            }
        }
    });

    #[cfg(all(feature = "board-baosec", not(feature = "oem-baosec-lite")))]
    let mut i2c = bao1x_hal::i2c::I2c::new();
    #[cfg(all(feature = "board-baosec", not(feature = "oem-baosec-lite")))]
    let pmic = {
        log::info!("Registering PMIC handler to detect USB plug/unplug events");
        bao1x_hal::board::setup_pmic_irq(
            &iox,
            api::SERVER_NAME_USB_DEVICE,
            Opcode::PmicIrq.to_usize().unwrap(),
        );
        let mut pmic = bao1x_hal::axp2101::Axp2101::new(&mut i2c).expect("couldn't open PMIC");
        pmic.setup_vbus_irq(&mut i2c, bao1x_hal::axp2101::VbusIrq::Remove).expect("couldn't setup IRQ");
        pmic
    };

    // Defer Keyboard::new until after SE0 High: KBD server sets SFR_IOX=1 (PF incl. SE0/PF5).
    let native_kbd = bao1x_api::keyboard::Keyboard::new(&xns).expect("couldn't connect to keyboard service");

    let mut key_map = KeyMap::Qwerty;

    log::debug!("Entering main loop");

    let mut msg_opt = None;
    loop {
        xous::reply_and_receive_next(usbdev_sid, &mut msg_opt).expect("Error fetching next message");
        let msg = msg_opt.as_mut().unwrap();
        let opcode = num_traits::FromPrimitive::from_usize(msg.body.id()).unwrap_or(Opcode::InvalidCall);
        log::debug!("{:?}", opcode);
        if cu.double_lock_detected() {
            log::warn!(
                "Double lock error detected in USB stack. Meditations: services/usb-bao1x/src/hw.rs@226 (composite_handler inner loop) and consider adding more IRQ enable/disable similar to libs/bao1x-hal/src/usb/driver.rs@2549 (write impl)"
            );
        }
        match opcode {
            #[cfg(all(feature = "board-baosec", not(feature = "oem-baosec-lite")))]
            Opcode::PmicIrq => match pmic.get_vbus_irq_status(&mut i2c).unwrap() {
                VbusIrq::Insert => {
                    log::error!("VBUS insert reported by PMIC, but we didn't ask for the event!");
                }
                VbusIrq::Remove => {
                    log::info!("VBUS removed. Resetting stack.");
                    cu.unplug();
                    #[cfg(all(feature = "ccid-openpgp", not(feature = "ccid-echo")))]
                    {
                        // unplug() calls ccid.reset(); hang up deferred waiter explicitly too.
                        if let Some(mut listener) = ccid_listener.take() {
                            let mut response = unsafe {
                                Buffer::from_memory_message_mut(listener.body.memory_message_mut().unwrap())
                            };
                            let mut deferred_buf = response.to_original::<CcidMsgIpc, _>().unwrap();
                            deferred_buf.code = CcidCode::Hangup;
                            response.replace(deferred_buf).unwrap();
                        }
                        ccid_listener_pid = None;
                        cu.ccid.release_deferred_handler();
                        let _ = cu.ccid.take_session_hangup();
                    }
                }
                VbusIrq::InsertAndRemove => {
                    panic!("Unexpected report from vbus_irq status");
                }
                VbusIrq::None => {
                    // log::warn!("Received an interrupt but no actual event reported");
                }
            },
            #[cfg(all(feature = "board-baosec", feature = "oem-baosec-lite"))]
            Opcode::PmicIrq => {
                use bao1x_hal::axp2101::VbusIrq;
                if let Some(scalar) = msg.body.scalar_message_mut() {
                    let vbus_irq = VbusIrq::from(scalar.arg1);
                    if vbus_irq == VbusIrq::Remove {
                        cu.unplug();
                        #[cfg(all(feature = "ccid-openpgp", not(feature = "ccid-echo")))]
                        {
                            if let Some(mut listener) = ccid_listener.take() {
                                let mut response = unsafe {
                                    Buffer::from_memory_message_mut(
                                        listener.body.memory_message_mut().unwrap(),
                                    )
                                };
                                let mut deferred_buf = response.to_original::<CcidMsgIpc, _>().unwrap();
                                deferred_buf.code = CcidCode::Hangup;
                                response.replace(deferred_buf).unwrap();
                            }
                            ccid_listener_pid = None;
                            cu.ccid.release_deferred_handler();
                            let _ = cu.ccid.take_session_hangup();
                        }
                    }
                }
            }
            Opcode::U2fRxDeferred => {
                // notify the event listener, if any
                if observer_conn.is_some() && observer_op.is_some() {
                    xous::try_send_message(
                        observer_conn.unwrap(),
                        xous::Message::new_scalar(observer_op.unwrap(), 0, 0, 0, 0),
                    )
                    .ok();
                }

                if fido_listener_pid.is_none() {
                    fido_listener_pid = msg.sender.pid();
                }
                if fido_listener.is_some() {
                    log::error!(
                        "Double-listener request detected. There should only ever by one registered listener at a time."
                    );
                    log::error!(
                        "This will cause an upstream server to misbehave, but not panicing so the problem can be debugged."
                    );
                    // the receiver will get a response with the `code` field still in the `RxWait` state to
                    // indicate the problem
                }
                if fido_listener_pid == msg.sender.pid() {
                    // preferentially pull from the rx queue if it has elements
                    if let Some(data) = fido_rx_queue.pop_front() {
                        log::debug!(
                            "no deferral: ret queued data: {:?} queue len: {}",
                            &data[..8],
                            fido_rx_queue.len() + 1
                        );
                        let mut response = unsafe {
                            Buffer::from_memory_message_mut(msg.body.memory_message_mut().unwrap())
                        };
                        let mut buf = response.to_original::<U2fMsgIpc, _>().unwrap();
                        assert_eq!(buf.code, U2fCode::RxWait, "Expected U2fcode::RxWait in wrapper");
                        buf.data.copy_from_slice(&data);
                        buf.code = U2fCode::RxAck;
                        response.replace(buf).unwrap();
                    } else {
                        log::trace!("registering deferred listener");
                        {
                            // not tested
                            let spec = unsafe {
                                Buffer::from_memory_message_mut(msg.body.memory_message_mut().unwrap())
                            };
                            if let Some(to) = spec.to_original::<U2fMsgIpc, _>().unwrap().timeout_ms {
                                let target = tt.elapsed_ms() + to;
                                target_time_lsb.store(target as u32, Ordering::SeqCst); // this will keep updating the target time later and later
                                // run must always be set *after* target time is updated, because there is
                                // always a chance we timed out and checked
                                // target time between these two steps
                                to_run.store(true, Ordering::SeqCst);
                                xous::try_send_message(
                                    to_conn,
                                    xous::Message::new_scalar(
                                        TimeoutOp::Pump.to_usize().unwrap(),
                                        0,
                                        0,
                                        0,
                                        0,
                                    ),
                                )
                                .ok();
                            }
                        };
                        fido_listener = msg_opt.take();
                    }
                } else {
                    log::warn!(
                        "U2F interface capability is locked on first use; additional servers are ignored: {:?}",
                        msg.sender
                    );
                    let mut buffer =
                        unsafe { Buffer::from_memory_message_mut(msg.body.memory_message_mut().unwrap()) };
                    let mut u2f_ipc = buffer.to_original::<U2fMsgIpc, _>().unwrap();
                    u2f_ipc.code = U2fCode::Denied;
                    buffer.replace(u2f_ipc).unwrap();
                }
            }
            // Note: not tested
            Opcode::U2fRxTimeout => {
                // put the lock in its own scope so we release it as soon as we've taken the message
                let maybe_listener = { fido_listener.take() };
                if let Some(mut listener) = maybe_listener {
                    let mut response = unsafe {
                        Buffer::from_memory_message_mut(listener.body.memory_message_mut().unwrap())
                    };
                    let mut buf = response.to_original::<U2fMsgIpc, _>().unwrap();
                    assert_eq!(buf.code, U2fCode::RxWait, "Expected U2fcode::RxWait in wrapper");
                    buf.code = U2fCode::RxTimeout;
                    response.replace(buf).unwrap();
                }
            }
            Opcode::IrqFidoRx => {
                if let Some(raw_report) = cu.hid_packet.pop_front() {
                    let u2f_report = HIDReport(raw_report);
                    if let Some(mut listener) = fido_listener.take() {
                        let mut response = unsafe {
                            Buffer::from_memory_message_mut(listener.body.memory_message_mut().unwrap())
                        };
                        let mut deferred_buf = response.to_original::<U2fMsgIpc, _>().unwrap();

                        deferred_buf.data.copy_from_slice(&u2f_report.0);
                        log::trace!("ret deferred data {:x?}", &u2f_report.0[..8]);
                        deferred_buf.code = U2fCode::RxAck;
                        response.replace(deferred_buf).unwrap();
                    } else {
                        crate::println!("Got U2F packet, but no server to respond...queuing.");
                        fido_rx_queue.push_back(u2f_report.0);
                    }
                } else {
                    // I *think* this is harmless, can remove this later on if protocol is robust
                    log::warn!("got IrqFidoRx but no data");
                }
            }
            Opcode::U2fTx => {
                if fido_listener_pid.is_none() {
                    fido_listener_pid = msg.sender.pid();
                }
                let mut buffer =
                    unsafe { Buffer::from_memory_message_mut(msg.body.memory_message_mut().unwrap()) };
                let mut u2f_ipc = buffer.to_original::<U2fMsgIpc, _>().unwrap();
                if cu.device.state() != usb_device::device::UsbDeviceState::Configured {
                    log::warn!("U2fTx: HANGUP");
                    u2f_ipc.code = U2fCode::Hangup;
                    buffer.replace(u2f_ipc).unwrap();
                    continue;
                }
                if fido_listener_pid == msg.sender.pid() {
                    let mut u2f_msg = RawFidoReport::default();
                    assert_eq!(u2f_ipc.code, U2fCode::Tx, "Expected U2fCode::Tx in wrapper");
                    u2f_msg.packet.copy_from_slice(&u2f_ipc.data);
                    {
                        // scope this so the borrow is released before the IRQ is tripped
                        cu.fido_tx_queue.borrow_mut().push_back(u2f_msg);
                    }
                    cu.sw_irq(UsbIrqReq::FidoTx);
                    // ensure that the interrupt has happened, because the interrupt can create
                    // concurrency issues on the fido_tx_queue if we've re-entered this function
                    // before the interrupt has processed
                    while !cu.irq_serviced.load(Ordering::SeqCst) {
                        xous::yield_slice();
                    }
                    // clear the serviced flag here - this is OK because this is the only other thread
                    // that can access the variable.
                    cu.irq_serviced.store(false, Ordering::SeqCst);
                    log::debug!("enqueued U2F packet {:x?}", u2f_ipc.data);
                    u2f_ipc.code = U2fCode::TxAck;
                } else {
                    u2f_ipc.code = U2fCode::Denied;
                }
                buffer.replace(u2f_ipc).unwrap();
            }
            #[cfg(all(feature = "ccid-openpgp", not(feature = "ccid-echo")))]
            Opcode::CcidRxDeferred => {
                if ccid_listener_pid.is_none() {
                    ccid_listener_pid = msg.sender.pid();
                }
                if ccid_listener_pid == msg.sender.pid() {
                    // Always re-claim: CcidTransportClass::reset() clears
                    // deferred_handler_claimed on USB reset; without this, post-hangup
                    // XfrBlocks stay on the IRQ stub path while PID is still set.
                    cu.ccid.claim_deferred_handler();
                    // Pop in its own statement so the RefMut is dropped before the else
                    // branch. Edition 2021 keeps `if let` scrutinee temporaries alive for
                    // the whole if-else; a second borrow_mut() there panics ("RefCell
                    // already borrowed") the first time the queue is empty — which is the
                    // normal CcidRxDeferred wait at startup.
                    // Mask: `ccid_rx` is the same RefCell as IRQ `complete_rx`.
                    let irq_prev = cu.device.bus().disable_interrupts();
                    let queued = cu.ccid_rx.borrow_mut().pop_front();
                    cu.device.bus().restore_interrupts(irq_prev);
                    if let Some(frame) = queued {
                        let mut response = unsafe {
                            Buffer::from_memory_message_mut(msg.body.memory_message_mut().unwrap())
                        };
                        let mut buf = response.to_original::<CcidMsgIpc, _>().unwrap();
                        assert_eq!(buf.code, CcidCode::RxWait, "Expected CcidCode::RxWait");
                        buf.data = frame;
                        buf.code = CcidCode::RxAck;
                        response.replace(buf).unwrap();
                    } else {
                        ccid_listener = msg_opt.take();
                        // Re-arm bulk OUT whenever a new deferred listener connects so the
                        // host's next WriteUSB is not left without a TRB. Use prime_bulk_out
                        // (no-op until SET_ADDRESS); force_prime here races SET_ADDRESS
                        // and leaves the host at descriptor timeout -110.
                        cu.ccid.prime_bulk_out();
                        // Re-check after park: a frame may have landed between the empty
                        // check and msg_opt.take() (lost IrqCcidRx would otherwise hang).
                        let irq_prev = cu.device.bus().disable_interrupts();
                        let frame = cu.ccid_rx.borrow_mut().pop_front();
                        cu.device.bus().restore_interrupts(irq_prev);
                        if let Some(frame) = frame {
                            if let Some(mut listener) = ccid_listener.take() {
                                let mut response = unsafe {
                                    Buffer::from_memory_message_mut(
                                        listener.body.memory_message_mut().unwrap(),
                                    )
                                };
                                let mut buf = response.to_original::<CcidMsgIpc, _>().unwrap();
                                assert_eq!(buf.code, CcidCode::RxWait);
                                buf.data = frame;
                                buf.code = CcidCode::RxAck;
                                response.replace(buf).unwrap();
                            }
                        }
                    }
                } else {
                    let mut buffer =
                        unsafe { Buffer::from_memory_message_mut(msg.body.memory_message_mut().unwrap()) };
                    let mut ipc = buffer.to_original::<CcidMsgIpc, _>().unwrap();
                    ipc.code = CcidCode::Denied;
                    buffer.replace(ipc).unwrap();
                }
            }
            #[cfg(all(feature = "ccid-openpgp", not(feature = "ccid-echo")))]
            Opcode::CcidRxTimeout => {}
            #[cfg(all(feature = "ccid-openpgp", target_os = "xous"))]
            Opcode::CcidPrimeBulkOut => {
                #[cfg(feature = "irq-pending-trace")]
                {
                    // Main-loop context (same timer as force_prime): read-only irqarray + USBSTS.
                    // EV_PENDING / EV_ENABLE: volatile CSR loads, no ack. USBSTS sticky bits are
                    // W1C on write only — a plain read does not clear or block.
                    let pending = cu.irq_csr.r(utralib::utra::irqarray1::EV_PENDING);
                    let enable = cu.irq_csr.r(utralib::utra::irqarray1::EV_ENABLE);
                    let usbsts = cu.csr.r(bao1x_hal::usb::utra::USBSTS);
                    bao1x_hal::usb::driver::usb_flight_record_main_loop_status(pending, enable, usbsts);
                }
                // Use device.bus() — the UsbBusAllocator clone has ep_meta; outer wrapper does not.
                // Skip until Configured: force_prime during SET_ADDRESS breaks enumeration (-110).
                if cu.device.state() == usb_device::device::UsbDeviceState::Configured {
                    cu.ccid.force_prime_bulk_out(cu.device.bus());
                }
                #[cfg(feature = "irq-pending-trace")]
                {
                    // Periodic counter dump (~1 Hz at 100 ms prime interval) for UART correlation
                    // with keepalive timeouts — no behavior change beyond logging.
                    static PRIME_LOG: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                    let n = PRIME_LOG.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    if n % 10 == 0 {
                        let (clears, disable_pending, last) = cu.device.bus().irq_pending_trace_stats();
                        log::info!(
                            "irq-pending-trace stats: enable_cleared_nonempty={} disable_with_pending={} last_pending=0x{:x}",
                            clears,
                            disable_pending,
                            last
                        );
                    }
                }
            }
            #[cfg(feature = "irq-pending-trace")]
            Opcode::IrqPendingTraceStats => {
                if let Some(scalar) = msg.body.scalar_message_mut() {
                    let (clears, disable_pending, last) = cu.device.bus().irq_pending_trace_stats();
                    scalar.arg1 = clears as usize;
                    scalar.arg2 = disable_pending as usize;
                    scalar.arg3 = last as usize;
                    scalar.arg4 = 0;
                }
            }
            #[cfg(feature = "ccid-openpgp")]
            Opcode::IrqCcidRx => {
                // arg1 != 0: USB reset/unplug via CcidTransportClass::reset() — hang up deferred waiter.
                let reset_hangup = msg.body.scalar_message().map(|s| s.arg1 != 0).unwrap_or(false);
                #[cfg(not(feature = "ccid-echo"))]
                {
                    if reset_hangup || cu.ccid.take_session_hangup() {
                        if let Some(mut listener) = ccid_listener.take() {
                            log::debug!("CcidRxDeferred waiter dropped on hangup");
                            let mut response = unsafe {
                                Buffer::from_memory_message_mut(listener.body.memory_message_mut().unwrap())
                            };
                            let mut deferred_buf = response.to_original::<CcidMsgIpc, _>().unwrap();
                            deferred_buf.code = CcidCode::Hangup;
                            response.replace(deferred_buf).unwrap();
                        }
                        // Drop stale frames from the prior session. Keep listener PID /
                        // deferred_handler_claimed so post-reset XfrBlocks re-queue instead
                        // of the no-handler stub (6A82) while openpgp-apdu waits Configured.
                        let irq_prev = cu.device.bus().disable_interrupts();
                        cu.ccid_rx.borrow_mut().clear();
                        cu.device.bus().restore_interrupts(irq_prev);
                        continue;
                    }
                }
                #[cfg(feature = "ccid-echo")]
                {
                    if reset_hangup || cu.ccid.take_session_hangup() {
                        continue;
                    }
                }
                // Same edition-2021 if-let temporary rule as CcidRxDeferred: drop the
                // RefMut before any later borrow_mut (push_front when no listener).
                // Mask: shared with IRQ `complete_rx`.
                let irq_prev = cu.device.bus().disable_interrupts();
                let queued = cu.ccid_rx.borrow_mut().pop_front();
                cu.device.bus().restore_interrupts(irq_prev);
                if let Some(frame) = queued {
                    #[cfg(feature = "ccid-echo")]
                    {
                        cu.ccid.enqueue_response(frame);
                    }
                    #[cfg(not(feature = "ccid-echo"))]
                    {
                        if let Some(mut listener) = ccid_listener.take() {
                            let mut response = unsafe {
                                Buffer::from_memory_message_mut(listener.body.memory_message_mut().unwrap())
                            };
                            let mut deferred_buf = response.to_original::<CcidMsgIpc, _>().unwrap();
                            assert_eq!(deferred_buf.code, CcidCode::RxWait);
                            deferred_buf.data = frame;
                            deferred_buf.code = CcidCode::RxAck;
                            response.replace(deferred_buf).unwrap();
                        } else if ccid_listener_pid.is_none() {
                            // No process has ever parked CcidRxDeferred (7-process
                            // dabao-ccid has no openpgp-apdu). Answer every deferred
                            // frame so the host ReadUSB cannot hang ~13s. Once a
                            // handler has claimed the slot (pid set), re-queue while
                            // it is momentarily between receive and re-park.
                            let mut pending = frame;
                            loop {
                                let resp = usb_bao1x::ccid_framing::deferred_unhandled_response(&pending);
                                cu.ccid.enqueue_response(resp);
                                for _ in 0..8 {
                                    cu.irq_serviced.store(false, Ordering::SeqCst);
                                    cu.sw_irq(UsbIrqReq::CcidTx);
                                    while !cu.irq_serviced.load(Ordering::SeqCst) {
                                        xous::yield_slice();
                                    }
                                    cu.irq_serviced.store(false, Ordering::SeqCst);
                                    if !cu.ccid.has_tx_pending() {
                                        break;
                                    }
                                }
                                cu.ccid.force_prime_bulk_out(cu.device.bus());
                                let irq_prev = cu.device.bus().disable_interrupts();
                                let next = cu.ccid_rx.borrow_mut().pop_front();
                                cu.device.bus().restore_interrupts(irq_prev);
                                match next {
                                    Some(next) => pending = next,
                                    None => break,
                                }
                            }
                        } else {
                            let irq_prev = cu.device.bus().disable_interrupts();
                            cu.ccid_rx.borrow_mut().push_front(frame);
                            cu.device.bus().restore_interrupts(irq_prev);
                        }
                    }
                } else {
                    // IrqCcidRx with empty queue: deny a parked deferred waiter (lost frame /
                    // spurious notify). ccid-echo has no deferred listener.
                    #[cfg(not(feature = "ccid-echo"))]
                    if let Some(mut listener) = ccid_listener.take() {
                        let mut response = unsafe {
                            Buffer::from_memory_message_mut(listener.body.memory_message_mut().unwrap())
                        };
                        let mut deferred_buf = response.to_original::<CcidMsgIpc, _>().unwrap();
                        deferred_buf.code = CcidCode::Denied;
                        response.replace(deferred_buf).unwrap();
                    }
                }
            }
            #[cfg(feature = "ccid-openpgp")]
            Opcode::CcidTx => {
                // Same ownership rule as U2fTx (#875): only the deferred-handler PID may TX.
                if ccid_listener_pid.is_none() {
                    ccid_listener_pid = msg.sender.pid();
                    cu.ccid.claim_deferred_handler();
                }
                let mut buffer =
                    unsafe { Buffer::from_memory_message_mut(msg.body.memory_message_mut().unwrap()) };
                let mut ipc = buffer.to_original::<CcidMsgIpc, _>().unwrap();
                if cu.device.state() != usb_device::device::UsbDeviceState::Configured {
                    ipc.code = CcidCode::Hangup;
                    buffer.replace(ipc).unwrap();
                    continue;
                }
                let owner = ccid_listener_pid.map(|p| p.get());
                let sender = msg.sender.pid().map(|p| p.get());
                if !ccid_tx_sender_allowed(owner, sender) {
                    log::warn!("CcidTx Denied: sender PID {:?} != owner {:?}", sender, owner);
                    ipc.code = CcidCode::Denied;
                    buffer.replace(ipc).unwrap();
                    continue;
                }
                if ipc.code != CcidCode::Tx {
                    ipc.code = CcidCode::Denied;
                    buffer.replace(ipc).unwrap();
                    continue;
                }
                let data = core::mem::take(&mut ipc.data);
                cu.ccid.enqueue_response(data);
                // Soft-IRQ: composite_handler runs SW before CORIGINE and must not
                // `return` early on try_lock FAIL (that skipped CcidTx and wedged main).
                // Retry while `tx_pending`: `poll_bulk_in` may WouldBlock on write
                // try_lock / full IN ring — bytes stay queued, so re-pend SW rather
                // than TxAck with data stranded until the next OUT.
                const CCID_TX_SOFT_IRQ_ATTEMPTS: usize = 8;
                for attempt in 0..CCID_TX_SOFT_IRQ_ATTEMPTS {
                    cu.irq_serviced.store(false, Ordering::SeqCst);
                    cu.sw_irq(UsbIrqReq::CcidTx);
                    while !cu.irq_serviced.load(Ordering::SeqCst) {
                        xous::yield_slice();
                    }
                    cu.irq_serviced.store(false, Ordering::SeqCst);
                    if !cu.ccid.has_tx_pending() {
                        break;
                    }
                    if attempt + 1 == CCID_TX_SOFT_IRQ_ATTEMPTS {
                        log::warn!(
                            "CcidTx: tx_pending after {} soft-IRQ attempts",
                            CCID_TX_SOFT_IRQ_ATTEMPTS
                        );
                    }
                }
                // Bulk IN can drop the Corigine bulk-OUT TRB; re-arm for next WriteUSB.
                cu.ccid.force_prime_bulk_out(cu.device.bus());
                ipc.code = CcidCode::TxAck;
                buffer.replace(ipc).unwrap();
            }
            Opcode::SendKeyCode => {
                if let Some(scalar) = msg.body.scalar_message_mut() {
                    if cu.device.state() != usb_device::device::UsbDeviceState::Configured {
                        continue;
                    }

                    let code0 = scalar.arg1;
                    let code1 = scalar.arg2;
                    let code2 = scalar.arg3;
                    let autoup = scalar.arg4;
                    if code0 != 0 {
                        cu.kbd_tx_queue.borrow_mut().push_back(match key_map {
                            KeyMap::Dvorak => mappings::char_to_hid_code_dvorak(code0 as u8 as char)[0],
                            _ => mappings::char_to_hid_code_us101(code0 as u8 as char)[0],
                        });
                    }
                    if code1 != 0 {
                        cu.kbd_tx_queue.borrow_mut().push_back(match key_map {
                            KeyMap::Dvorak => mappings::char_to_hid_code_dvorak(code1 as u8 as char)[0],
                            _ => mappings::char_to_hid_code_us101(code1 as u8 as char)[0],
                        });
                    }
                    if code2 != 0 {
                        cu.kbd_tx_queue.borrow_mut().push_back(match key_map {
                            KeyMap::Dvorak => mappings::char_to_hid_code_dvorak(code2 as u8 as char)[0],
                            _ => mappings::char_to_hid_code_us101(code2 as u8 as char)[0],
                        });
                    }
                    let auto_up = if autoup == 1 { true } else { false };
                    // kbd_tx_queue borrow_mut() should be out of scope before the IRQ is fired
                    cu.sw_irq(UsbIrqReq::KbdTx);
                    tt.sleep_ms(autotype_delay_ms).ok();
                    if auto_up {
                        {
                            // ensure borrow_mut() is scoped out before IRQ is fired
                            cu.kbd_tx_queue.borrow_mut().push_back(Keyboard::NoEventIndicated);
                        }
                        cu.sw_irq(UsbIrqReq::KbdTx);
                        tt.sleep_ms(autotype_delay_ms).ok();
                    }
                    scalar.arg1 = 0;
                }
            }
            Opcode::SendString => {
                let mut buffer =
                    unsafe { Buffer::from_memory_message_mut(msg.body.memory_message_mut().unwrap()) };
                let mut usb_send = buffer.to_original::<api::UsbString, _>().unwrap();
                let mut sent = 0;
                if cu.device.state() != usb_device::device::UsbDeviceState::Configured {
                    log::warn!("Aborting send, no USB configured");
                    usb_send.sent = Some(0);
                    buffer.replace(usb_send).unwrap();
                    continue;
                }

                // check keymap on every call because we may need to toggle this for e.g. plugging
                // into a new host with a different map
                for ch in usb_send.s.as_str().chars() {
                    // ASSUME: user's keyboard type matches the preference on their Precursor device.
                    let codes = match key_map {
                        KeyMap::Dvorak => mappings::char_to_hid_code_dvorak(ch),
                        _ => mappings::char_to_hid_code_us101(ch),
                    };
                    for code in codes {
                        cu.kbd_tx_queue.borrow_mut().push_back(code);
                    }
                    // key down
                    cu.sw_irq(UsbIrqReq::KbdTx);
                    tt.sleep_ms(autotype_delay_ms).ok();
                    // key up
                    {
                        // ensure that borrow_mut() is scoped out before IRQ is fired
                        cu.kbd_tx_queue.borrow_mut().push_back(Keyboard::NoEventIndicated);
                    }
                    cu.sw_irq(UsbIrqReq::KbdTx);
                    tt.sleep_ms(autotype_delay_ms).ok();

                    sent += 1;
                }
                usb_send.sent = Some(sent as _);
                buffer.replace(usb_send).unwrap();
            }
            Opcode::RegisterUsbObserver => {
                let buffer = unsafe { Buffer::from_memory_message(msg.body.memory_message().unwrap()) };
                let ur = buffer.as_flat::<UsbListenerRegistration, _>().unwrap();
                if observer_conn.is_none() {
                    match xns.request_connection_blocking(ur.server_name.as_str()) {
                        Ok(cid) => {
                            observer_conn = Some(cid);
                            observer_op = Some(<u32 as From<u32>>::from(ur.listener_op_id.into()) as usize);
                        }
                        Err(e) => {
                            log::error!("couldn't connect to observer: {:?}", e);
                            observer_conn = None;
                            observer_op = None;
                        }
                    }
                }
            }
            Opcode::SetAutotypeRate => msg_scalar_unpack!(msg, rate, _, _, _, {
                // limit rate to 0.5s delay. Even then, this will probably cause repeated characters because
                // it also adjusts keydown delays
                let checked_rate = if rate > 500 { 500 } else { rate };
                // there is no limit on the minimum rate. good luck if you set it to 0!
                autotype_delay_ms = checked_rate;
            }),
            Opcode::SetLogLevel => msg_scalar_unpack!(msg, level_code, _, _, _, {
                let level = LogLevel::try_from(level_code).unwrap_or(LogLevel::Info);
                match level {
                    LogLevel::Trace => log::set_max_level(log::LevelFilter::Trace),
                    LogLevel::Info => log::set_max_level(log::LevelFilter::Info),
                    LogLevel::Debug => log::set_max_level(log::LevelFilter::Debug),
                    LogLevel::Warn => log::set_max_level(log::LevelFilter::Warn),
                    LogLevel::Err => log::set_max_level(log::LevelFilter::Error),
                }
            }),
            #[cfg(not(feature = "ccid-openpgp"))]
            Opcode::IrqSerialRx => {
                if let Some(scalar) = msg.body.scalar_message() {
                    let valid_bytes = scalar.arg1;
                    serial_buf.extend_from_slice(&cu.serial_rx[..valid_bytes]);
                    match serial_listen_mode {
                        SerialListenMode::NoListener => {
                            match std::str::from_utf8(&serial_buf) {
                                Ok(s) => log::info!("No listener ascii: {}", s),
                                Err(_) => {
                                    log::info!("No listener binary: {:x?}", &serial_buf);
                                }
                            }
                            serial_buf.clear();
                        }
                        SerialListenMode::ConsoleListener => {
                            match std::str::from_utf8(&serial_buf) {
                                Ok(s) => {
                                    for c in s.chars() {
                                        native_kbd.inject_key(c);
                                    }
                                }
                                Err(_) => {
                                    log::info!("Non UTF-8 received on console: {:x?}", &serial_buf);
                                }
                            }
                            serial_buf.clear();
                        }
                        SerialListenMode::AsciiListener(maybe_delimiter) => {
                            if let Some(delimiter) = maybe_delimiter {
                                if !delimiter.is_ascii() {
                                    log::warn!(
                                        "Chosen ASCII delimiter {} is not ASCII. Serial receive will not function properly.",
                                        delimiter
                                    );
                                }
                                if !serial_rx_trigger {
                                    // once true, sticks as true
                                    serial_rx_trigger =
                                        serial_buf.iter().find(|&&c| c == (delimiter as u8)).is_some();
                                }
                            } else {
                                serial_rx_trigger = true;
                            }
                            // now see if we should pass it back to the listener (if it is hooked)
                            if serial_rx_trigger && serial_listener.is_some() {
                                let mut rx_msg = serial_listener.take().unwrap();
                                let mut response = unsafe {
                                    Buffer::from_memory_message_mut(rx_msg.body.memory_message_mut().unwrap())
                                };
                                let mut buf = response.to_original::<UsbSerialAscii, _>().unwrap();
                                use std::fmt::Write; // is this really the best way to do it? probably not.
                                write!(buf.s, "{}", std::string::String::from_utf8_lossy(&serial_buf)).ok();

                                response.replace(buf).unwrap();
                                // the rx_msg will drop and respond to the listener
                                serial_rx_trigger = false;
                                serial_buf.clear();
                            }
                        }
                        SerialListenMode::BinaryListener => {
                            match serial_listener.take() {
                                Some(mut rx_msg) => {
                                    let mut response = unsafe {
                                        Buffer::from_memory_message_mut(
                                            rx_msg.body.memory_message_mut().unwrap(),
                                        )
                                    };
                                    let mut buf = response.to_original::<UsbSerialBinary, _>().unwrap();
                                    let n = serial_buf.len().min(SERIAL_BINARY_BUFLEN);
                                    let at_most_one_page: Vec<u8> = serial_buf.drain(..n).collect();
                                    buf.d.extend_from_slice(&at_most_one_page);
                                    response.replace(buf).unwrap();
                                    // the rx_msg will drop and respond to the listener
                                }
                                None => {
                                    // do nothing, keep queuing data...
                                }
                            }
                        }
                    }
                }
            }
            #[cfg(not(feature = "ccid-openpgp"))]
            Opcode::SerialHookAscii => {
                let maybe_delimiter = {
                    let buffer = unsafe { Buffer::from_memory_message(msg.body.memory_message().unwrap()) };
                    let data = buffer.to_original::<UsbSerialAscii, _>().unwrap();
                    data.delimiter
                };
                serial_listen_mode = SerialListenMode::AsciiListener(maybe_delimiter);
                serial_listener = msg_opt.take();
            }
            #[cfg(not(feature = "ccid-openpgp"))]
            Opcode::SerialHookBinary => {
                serial_listen_mode = SerialListenMode::BinaryListener;
                serial_listener = msg_opt.take();
            }
            #[cfg(not(feature = "ccid-openpgp"))]
            Opcode::SerialHookConsole => msg_scalar_unpack!(msg, _, _, _, _, {
                let log_conn = xous::connect(xous::SID::from_bytes(b"xous-log-server ").unwrap()).unwrap();
                match xous::send_message(
                    log_conn,
                    xous::Message::new_blocking_scalar(
                        log_server::api::Opcode::TryHookUsbMirror.to_usize().unwrap(),
                        0,
                        0,
                        0,
                        0,
                    ),
                ) {
                    Ok(xous::Result::Scalar1(result)) => {
                        if result == 1 {
                            serial_listen_mode = SerialListenMode::ConsoleListener;
                            // unhook any previous pending listener
                            serial_listener.take();
                        } else {
                            log::error!("Error trying to connect USB console.");
                        }
                    }
                    _ => {
                        log::error!("Could not connect USB console");
                    }
                }
            }),
            #[cfg(not(feature = "ccid-openpgp"))]
            Opcode::SerialClearHooks => {
                let log_conn = xous::connect(xous::SID::from_bytes(b"xous-log-server ").unwrap()).unwrap();
                // it is never harmful to double-unhook this
                xous::send_message(
                    log_conn,
                    xous::Message::new_blocking_scalar(
                        log_server::api::Opcode::UnhookUsbMirror.to_usize().unwrap(),
                        0,
                        0,
                        0,
                        0,
                    ),
                )
                .ok();

                serial_listen_mode = SerialListenMode::NoListener;
                serial_listener.take();
            }
            #[cfg(not(feature = "ccid-openpgp"))]
            Opcode::SerialFlush => msg_scalar_unpack!(msg, _, _, _, _, {
                if cu.device.state() != usb_device::device::UsbDeviceState::Configured {
                    continue;
                }
                // The interrupt handler may access the same usbd-serial state through
                // UsbDevice::poll(), so the flush must use the IRQ-safe wrapper.
                cu.serial_flush_irq_safe().ok();
                // this tries to return any data that's pending within the main loop's buffers
                match serial_listen_mode {
                    SerialListenMode::BinaryListener => {
                        match serial_listener.take() {
                            Some(mut rx_msg) => {
                                let mut response = unsafe {
                                    Buffer::from_memory_message_mut(rx_msg.body.memory_message_mut().unwrap())
                                };
                                let mut buf = response.to_original::<UsbSerialBinary, _>().unwrap();
                                let chars_avail = serial_buf.len().min(SERIAL_BINARY_BUFLEN);
                                buf.d.copy_from_slice(serial_buf.drain(..chars_avail).as_slice());
                                response.replace(buf).unwrap();
                                // the rx_msg will drop and respond to the listener
                            }
                            None => {
                                // do nothing, keep queuing data...
                            }
                        }
                    }
                    SerialListenMode::AsciiListener(_) => {
                        match serial_listener.take() {
                            Some(mut rx_msg) => {
                                let mut response = unsafe {
                                    Buffer::from_memory_message_mut(rx_msg.body.memory_message_mut().unwrap())
                                };
                                let mut buf = response.to_original::<UsbSerialAscii, _>().unwrap();
                                use std::fmt::Write; // is this really the best way to do it? probably not.
                                write!(buf.s, "{}", std::string::String::from_utf8_lossy(&serial_buf)).ok();

                                response.replace(buf).unwrap();
                                // the rx_msg will drop and respond to the listener
                                serial_rx_trigger = false;
                                // what was just handed over must not be handed over again
                                serial_buf.clear();
                            }
                            None => {} // do nothing
                        }
                    }
                    _ => {}
                }
            }),
            #[cfg(not(feature = "ccid-openpgp"))]
            Opcode::SerialSendData => {
                if cu.device.state() != usb_device::device::UsbDeviceState::Configured {
                    continue;
                }
                let buffer = unsafe { Buffer::from_memory_message(msg.body.memory_message().unwrap()) };
                let data = buffer.to_original::<UsbSerialBinary, _>().unwrap();

                // This is a best-effort, non-blocking path. Stop at the first short
                // write or error because only a contiguous prefix can be accepted.
                for chunk in data.d.chunks(crate::hw::SERIAL_MAX_PACKET_SIZE) {
                    match cu.serial_write_irq_safe(chunk) {
                        Ok(sent) if sent == chunk.len() => {}
                        Ok(_) | Err(_) => break,
                    }
                }
            }
            #[cfg(not(feature = "ccid-openpgp"))]
            Opcode::SerialSendDataBlocking => {
                let mut buffer =
                    unsafe { Buffer::from_memory_message_mut(msg.body.memory_message_mut().unwrap()) };

                let mut request = buffer.to_original::<UsbSerialSend, _>().unwrap();

                if cu.device.state() != usb_device::device::UsbDeviceState::Configured {
                    // The IPC request itself was handled successfully, but no bytes
                    // can be accepted while the USB device is not configured.
                    request.sent = Some(0);
                    buffer.replace(request).unwrap();
                    continue;
                }

                let mut total_sent = 0usize;

                // usbd-serial has a smaller internal transmit buffer than the IPC
                // payload, so submit the request in USB-sized chunks.
                //
                // Only a contiguous prefix is reported as accepted. Stop at the
                // first short write or error and let the caller retry the remainder.
                for chunk in request.d.chunks(crate::hw::SERIAL_MAX_PACKET_SIZE) {
                    match cu.serial_write_irq_safe(chunk) {
                        Ok(sent) => {
                            total_sent += sent;

                            if sent < chunk.len() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }

                request.sent = Some(total_sent as u32);
                buffer.replace(request).unwrap();
            }
            #[cfg(not(feature = "ccid-openpgp"))]
            Opcode::LogString => {
                // the logger API is "best effort" only. Because retries and response codes can cause problems
                // in the logger API, if anything goes wrong, we prefer to discard characters rather than get
                // the whole subsystem stuck in some awful recursive error handling hell.
                if let Some(mem_msg) = msg.body.memory_message() {
                    let buffer = unsafe { Buffer::from_memory_message(mem_msg) };
                    match buffer.to_original::<api::UsbString, _>() {
                        Ok(usb_send) => {
                            for chunk in
                                usb_send.s.as_bytes().chunks(bao1x_hal::usb::driver::CRG_UDC_APP_BUFSIZE)
                            {
                                cu.serial_write_irq_safe(&chunk).ok();
                            }
                        }
                        _ => {} // silent errors
                    }
                }
            }
            // Persona A: no USB CDC on CCID images — discard LogString (logger "prefer discard" convention);
            // prefer xous-log UART/DUART for console output.
            #[cfg(feature = "ccid-openpgp")]
            Opcode::LogString => {}
            #[cfg(feature = "ccid-openpgp")]
            Opcode::SerialHookAscii
            | Opcode::SerialHookBinary
            | Opcode::SerialHookConsole
            | Opcode::SerialClearHooks
            | Opcode::SerialFlush
            | Opcode::SerialSendData
            | Opcode::SerialSendDataBlocking
            | Opcode::IrqSerialRx => {
                log::warn!("USB serial unavailable on CCID Persona A image (use UART / xous-log)");
            }
            Opcode::LinkStatus => {
                if let Some(scalar) = msg.body.scalar_message_mut() {
                    // `UsbDevice::state(&self)` reads a Copy enum field — not a RefCell.
                    // IRQ `device.borrow_mut()` is std::borrow identity (`hw.rs`); no
                    // RefCell overlap with this path (single-hart: IRQ preempts, does not
                    // interleave a live RefMut with main).
                    let state = cu.device.state();
                    scalar.arg1 = state as usize;
                    // Re-arm bulk OUT whenever LinkStatus reports Configured (main
                    // context, not IRQ). One-shot was insufficient: after an inline
                    // response or between pcscd sessions the OUT TRB can be lost while
                    // the device stays Configured; subsequent WriteUSB then times out.
                    // prime_bulk_out is idempotent when already armed (WouldBlock).
                    #[cfg(feature = "ccid-openpgp")]
                    {
                        use usb_device::device::UsbDeviceState;
                        if state == UsbDeviceState::Configured {
                            // prime_bulk_out masks irqarray around shared RefCell borrows.
                            cu.ccid.prime_bulk_out();
                        }
                    }
                }
            }
            Opcode::GetLedState => {
                if let Some(scalar) = msg.body.scalar_message_mut() {
                    let mut code = [0u8; 1];
                    cu.led_state.pack_to_slice(&mut code).unwrap();
                    scalar.arg1 = code[0] as usize;
                }
            }
            Opcode::SetKeyMap => {
                if let Some(scalar) = msg.body.scalar_message_mut() {
                    key_map = KeyMap::from(scalar.arg1);
                }
            }
            Opcode::InvalidCall => {
                log::warn!("Illegal opcode received {:?}", msg);
            }
            Opcode::Quit => {
                log::warn!("Quit received, goodbye world!");
                break;
            }
            _ => {
                log::warn!(
                    "Opcode {:?} not implemented for this version of the USB stack: {:?}",
                    opcode,
                    msg
                );
            }
        }
    }
    // clean up our program
    log::warn!("main loop exit, destroying servers");
    xns.unregister_server(usbdev_sid).unwrap();
    // safety: server must have no pending blocking messages or lent pages
    unsafe {
        xous::destroy_server(usbdev_sid).unwrap();
    }
    log::info!("quitting");
    xous::terminate_process(0)
}
