//! HostController implementation over the BIO USB host firmware protocol.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::{Future, ready};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

use cotton_usb_host::host_controller::{
    DataPhase, DeviceStatus, HostController, InterruptPacket, TransferExtras, TransferType, UsbError,
    UsbSpeed,
};
use cotton_usb_host::wire::SetupPacket;
use futures::Stream;

use crate::proto::*;
use crate::transport::{BioError, BioTransport};

const FIFO_DEPTH: u32 = 8;
const POLL_CYCLES: u32 = 3500;
const MAX_REPLY_POLLS: u32 = 2500;
const MAX_ERROR_RETRIES: u32 = 24;
const MAX_NAK_RETRIES: u32 = 1200;

pub fn speed_hz(speed: UsbSpeed) -> u32 {
    match speed {
        UsbSpeed::Low1_5 => 1_500_000,
        UsbSpeed::Full12 => 12_000_000,
        UsbSpeed::High480 => 12_000_000,
    }
}

pub fn speed_is_full(speed: UsbSpeed) -> bool { matches!(speed, UsbSpeed::Full12) }

#[derive(Debug, Clone)]
pub struct ModelStatus {
    pub dev: String,
    pub speed: String,
    pub attached: bool,
    pub powered: bool,
    pub reset_seen: bool,
    pub addr: u32,
    pub config: u32,
}

impl ModelStatus {
    pub fn parse(reply: &str) -> Option<Self> {
        // reply is e.g. "usb ok dev=msc speed=full attached=1 powered=1 ..."
        let mut dev = String::new();
        let mut speed = String::new();
        let mut attached = false;
        let mut powered = false;
        let mut reset_seen = false;
        let mut addr = 0;
        let mut config = 0;
        let mut any = false;
        for tok in reply.split_whitespace() {
            if let Some((k, v)) = tok.split_once('=') {
                any = true;
                match k {
                    "dev" => dev = v.to_string(),
                    "speed" => speed = v.to_string(),
                    "attached" => attached = v == "1",
                    "powered" => powered = v == "1",
                    "reset_seen" => reset_seen = v == "1",
                    "addr" => addr = v.parse().unwrap_or(0),
                    "config" => config = v.parse().unwrap_or(0),
                    _ => {}
                }
            }
        }
        if any && !speed.is_empty() {
            Some(Self { dev, speed, attached, powered, reset_seen, addr, config })
        } else {
            None
        }
    }

    pub fn speed_enum(&self) -> Option<UsbSpeed> {
        match self.speed.as_str() {
            "full" => Some(UsbSpeed::Full12),
            "low" => Some(UsbSpeed::Low1_5),
            _ => None,
        }
    }
}

pub struct Inner<T: BioTransport> {
    t: T,
    qper: Cell<u32>,
    speed: Cell<UsbSpeed>,
    pins: PinsConfig,
    retries: Cell<u32>,
    debug: bool,
    rx_words: RefCell<Vec<u32>>,
    rx_pending: RefCell<VecDeque<RxRecord>>,
}

pub struct Bao1xHost<T: BioTransport> {
    inner: Rc<Inner<T>>,
}

impl<T: BioTransport> Clone for Bao1xHost<T> {
    fn clone(&self) -> Self { Self { inner: Rc::clone(&self.inner) } }
}

fn map_bio_err(_e: BioError) -> UsbError { UsbError::ProtocolError }

fn xfer_err_from_flags(pkt: &RxPacket) -> UsbError {
    let f = pkt.error_flags();
    if f & PF_CRC != 0 {
        UsbError::CrcError
    } else if f & PF_STUFF != 0 {
        UsbError::BitStuffError
    } else if f & (PF_PID | PF_LEN) != 0 {
        UsbError::ProtocolError
    } else if f & PF_NO_EOP != 0 {
        UsbError::ProtocolError
    } else {
        UsbError::ProtocolError
    }
}

pub enum XferReply {
    AckWith(RxPacket),
    Answer(Option<RxPacket>),
    Timeout,
    NoEnd(Option<RxPacket>),
}

impl XferReply {
    pub fn outcome(&self) -> u32 {
        match self {
            XferReply::AckWith(_) => XFER_ACK,
            XferReply::Answer(_) => XFER_ANSWER,
            XferReply::Timeout => XFER_TIMEOUT,
            XferReply::NoEnd(_) => XFER_NO_END,
        }
    }

    pub fn packet(&self) -> Option<&RxPacket> {
        match self {
            XferReply::AckWith(p) => Some(p),
            XferReply::Answer(p) | XferReply::NoEnd(p) => p.as_ref(),
            XferReply::Timeout => None,
        }
    }

    fn into_packet(self) -> Option<RxPacket> {
        match self {
            XferReply::AckWith(p) => Some(p),
            XferReply::Answer(p) | XferReply::NoEnd(p) => p,
            _ => None,
        }
    }
}

/// Clean handshake reply: PID ACK/NAK/STALL, length 1, no error flags.
fn clean_handshake(reply: &XferReply) -> Option<u8> {
    if let XferReply::Answer(Some(p)) = reply {
        if p.flags == PF_RESP && p.length == 1 && (p.pid == PID_ACK || p.pid == PID_NAK || p.pid == PID_STALL)
        {
            return Some(p.pid);
        }
    }
    None
}

impl<T: BioTransport> Bao1xHost<T> {
    pub fn new(t: T, pins: PinsConfig, debug: bool) -> Self {
        Self {
            inner: Rc::new(Inner {
                t,
                qper: Cell::new(0),
                speed: Cell::new(UsbSpeed::Full12),
                pins,
                retries: Cell::new(0),
                debug,
                rx_words: RefCell::new(Vec::new()),
                rx_pending: RefCell::new(VecDeque::new()),
            }),
        }
    }

    pub fn transport(&self) -> &T { &self.inner.t }

    pub fn pins(&self) -> PinsConfig { self.inner.pins }

    pub fn qper(&self) -> u32 { self.inner.qper.get() }

    pub fn speed(&self) -> UsbSpeed { self.inner.speed.get() }

    pub fn retries(&self) -> u32 { self.inner.retries.get() }

    pub fn debug(&self) -> bool { self.inner.debug }

    pub fn note_retry(&self) { self.inner.retries.set(self.inner.retries.get() + 1); }

    pub fn log(&self, s: &str) {
        if self.inner.debug {
            #[cfg(target_os = "xous")]
            println!("[host] {s}");
            #[cfg(not(target_os = "xous"))]
            eprintln!("[host] {s}");
        }
    }

    pub fn model_command(&self, cmd: &str) -> Option<String> { self.inner.t.model_command(cmd) }

    pub fn model_status(&self) -> Option<ModelStatus> {
        let r = self.inner.t.model_command("status")?;
        let r = r.strip_prefix("usb ok").unwrap_or(&r);
        ModelStatus::parse(r)
    }

    fn max_err(&self) -> u32 { if self.inner.t.is_hardware() { 3 } else { MAX_ERROR_RETRIES } }

    fn max_nak(&self) -> u32 { if self.inner.t.is_hardware() { 1000 } else { MAX_NAK_RETRIES } }

    fn nak_delay(&self) {
        if self.inner.t.is_hardware() {
            self.inner.t.wait_ns(1_000_000);
        } else {
            self.inner.t.run_cycles(500);
        }
    }

    pub fn push_words(&self, mut words: Vec<u32>) -> Result<(), BioError> {
        let mut spins = 0u32;
        while !words.is_empty() {
            let lvl = (self.inner.t.flevel() & 0xF) as usize;
            let room = (FIFO_DEPTH as usize).saturating_sub(lvl);
            if room == 0 {
                self.inner.t.run_cycles(500);
                spins += 1;
                if spins > 2000 {
                    return Err(BioError { op: OP_XFER, code: 0xEE });
                }
                continue;
            }
            let n = room.min(words.len());
            self.inner.t.fifo_write(0, &words[..n]);
            words.drain(..n);
            spins = 0;
        }
        Ok(())
    }

    pub fn wait_reply(&self) -> Result<u32, BioError> {
        let polls = if self.inner.t.is_hardware() { 4000 } else { MAX_REPLY_POLLS };
        let mut lastf = 0u32;
        for _ in 0..polls {
            let f = self.inner.t.flevel();
            lastf = f;
            let lvl = (f >> 4) & 0xF;
            if lvl > 0 {
                let w = self.inner.t.fifo_read(1, 1);
                return Ok(w[0]);
            }
            self.inner.t.run_cycles(POLL_CYCLES);
        }
        self.log(&format!("wait_reply timeout flevel={lastf:#x} pcs={}", self.inner.t.debug_pcs()));
        Err(BioError { op: 0, code: 0xFE })
    }

    pub fn simple(&self, op: u8, payload: u32) -> Result<u32, BioError> {
        let w = ((op as u32) << 24) | (payload & 0x00FF_FFFF);
        self.push_words(vec![w])?;
        let r = self.wait_reply()?;
        let top = (r >> 24) as u8;
        if top == (0x80 | OP_ERROR) {
            return Err(BioError { op: ((r >> 8) & 0xFF) as u8, code: (r & 0xFF) as u8 });
        }
        if top != (0x80 | op) {
            return Err(BioError { op, code: 0xF0 });
        }
        Ok(r & 0x00FF_FFFF)
    }

    pub fn configure_pins(&self) -> Result<u32, BioError> { self.simple(OP_PINS, self.inner.pins.payload()) }

    pub fn set_speed_command(&self, speed: UsbSpeed) -> Result<u32, BioError> {
        let full = matches!(speed, UsbSpeed::Full12) as u32;
        let q = self.simple(OP_SPEED, full)?;
        self.inner.speed.set(speed);
        self.inner.qper.set(q & 0xFFFFFF);
        Ok(q)
    }

    /// Send the driven `clock` request (or hardware clock setup) and re-measure the speed.
    pub fn set_speed_clock(&self, speed: UsbSpeed) -> Result<u32, BioError> {
        self.inner.t.set_core0_clock_hz(speed_hz(speed));
        self.inner.t.run_cycles(200);
        self.set_speed_command(speed)
    }

    /// Drive the out-of-band device power switch.  Power is deliberately not
    /// a BIO command: boards may have no switch, or may cut VBUS from a BMS or
    /// user policy, while the USB firmware only sees D+/D-/DIR.
    pub fn power(&self, on: bool) -> Result<(), String> { self.inner.t.set_device_power(on) }

    pub fn sof(&self, on: bool) -> Result<u32, BioError> { self.simple(OP_SOF, on as u32) }

    pub fn rx_config(&self, echo: bool, stats: bool) -> Result<u32, BioError> {
        let mut p = 0;
        if echo {
            p |= RX_ECHO;
        }
        if stats {
            p |= RX_STATS;
        }
        self.simple(OP_RX, p)
    }

    pub fn reset_bits(&self, bits: u32) -> Result<u32, BioError> { self.simple(OP_RESET, bits & 0xFFFFFF) }

    /// Reset the bus. The simulator accepts the short 20 us reset the reference
    /// scripts use; real USB devices need the spec's >= 10 ms bus reset.
    pub fn reset_20us(&self) -> Result<u32, BioError> {
        let hw = self.inner.t.is_hardware();
        let bits = if hw {
            match self.speed() {
                UsbSpeed::Low1_5 => 15_500, // ~10.33 ms at 1.5 Mbps (spec >=10 ms)
                _ => 125_000,               // ~10.36 ms at 12 Mbps (spec >=10 ms)
            }
        } else {
            match self.speed() {
                UsbSpeed::Low1_5 => 30,
                _ => 240,
            }
        };
        let w = ((OP_RESET as u32) << 24) | (bits & 0x00FF_FFFF);
        self.push_words(vec![w])?;
        if hw {
            self.inner.t.wait_ns(11_000_000);
        }
        let r = self.wait_reply()?;
        let top = (r >> 24) as u8;
        if top == (0x80 | OP_ERROR) {
            return Err(BioError { op: ((r >> 8) & 0xFF) as u8, code: (r & 0xFF) as u8 });
        }
        if top != (0x80 | OP_RESET) {
            return Err(BioError { op: OP_RESET, code: 0xF0 });
        }
        self.inner.t.run_cycles(2000);
        Ok(r & 0x00FF_FFFF)
    }

    pub fn status(&self) -> Result<Status, BioError> {
        let r = self.simple(OP_STATUS, 0)?;
        Ok(Status { frame: r & 0x7FF, dp: (r >> 11) & 1, dm: (r >> 12) & 1, flags: r >> 13 })
    }

    pub fn status_line(&self) -> Result<&'static str, BioError> { Ok(self.status()?.line()) }

    fn pump_records(&self) -> Result<(), String> {
        let lvl = (self.inner.t.flevel() >> 12) & 0xF;
        if lvl > 0 {
            let words = self.inner.t.fifo_read(3, lvl);
            if self.inner.debug {
                self.log(&format!("fifo3 lvl={lvl} words={:08x?}", words));
            }
            self.inner.rx_words.borrow_mut().extend(words);
        }
        let mut words = self.inner.rx_words.borrow_mut();
        let mut recs = Vec::new();
        if let Err(e) = parse_records(&mut words, &mut recs) {
            if self.inner.debug {
                self.log(&format!("parse_records err={e} left={:08x?}", *words));
            }
            return Err(e);
        }
        if self.inner.debug {
            for r in &recs {
                self.log(&format!("rec={r:?}"));
            }
        }
        let mut pending = self.inner.rx_pending.borrow_mut();
        for r in recs {
            pending.push_back(r);
        }
        Ok(())
    }

    pub fn clear_rx(&self) {
        self.inner.rx_words.borrow_mut().clear();
        self.inner.rx_pending.borrow_mut().clear();
        for _ in 0..100 {
            let _ = self.pump_records();
            self.inner.rx_pending.borrow_mut().clear();
            self.inner.t.run_cycles(POLL_CYCLES);
        }
        self.inner.rx_words.borrow_mut().clear();
        self.inner.rx_pending.borrow_mut().clear();
    }

    pub fn wait_stats(&self, polls: u32) -> Result<RxStats, UsbError> {
        for _ in 0..polls {
            self.pump_records().map_err(|_| UsbError::ProtocolError)?;
            {
                let mut pending = self.inner.rx_pending.borrow_mut();
                if let Some(idx) = pending.iter().position(|r| matches!(r, RxRecord::Stats(_))) {
                    if let Some(RxRecord::Stats(st)) = pending.remove(idx) {
                        return Ok(st);
                    }
                }
            }
            self.inner.t.run_cycles(POLL_CYCLES);
        }
        Err(UsbError::Timeout)
    }

    pub fn send_packet_sync(&self, pkt: &[u8]) -> Result<(), UsbError> {
        let words = burst_words(&[pkt.to_vec()], 0, OP_SEND);
        self.push_words(words).map_err(map_bio_err)?;
        let r = self.wait_reply().map_err(map_bio_err)?;
        let top = (r >> 24) as u8;
        if top == (0x80 | OP_SEND) { Ok(()) } else { Err(UsbError::ProtocolError) }
    }

    /// One interrupt IN poll for the Xous keyboard service. Returns the report
    /// payload if a DATA packet arrived, None for NAK/STALL/timeout.
    pub fn interrupt_poll_once(
        &self,
        address: u8,
        endpoint: u8,
        max_payload: u16,
    ) -> Result<Option<Vec<u8>>, UsbError> {
        let pkts = [token(PID_IN, address, endpoint)];
        let reply = self.xfer_raw(&pkts, answer_reserve(max_payload as usize))?;
        if clean_handshake(&reply).is_some() {
            return Ok(None);
        }
        if let XferReply::AckWith(pkt) = reply {
            if pkt.flags == PF_RESP && (pkt.pid == PID_DATA0 || pkt.pid == PID_DATA1) && pkt.length >= 3 {
                return Ok(Some(pkt.payload().to_vec()));
            }
            if pkt.flags != PF_RESP {
                return Err(xfer_err_from_flags(&pkt));
            }
        }
        Ok(None)
    }

    pub fn wait_own_packet(&self, max_polls: u32) -> Result<RxPacket, UsbError> {
        for _ in 0..max_polls {
            self.pump_records().map_err(|_| UsbError::ProtocolError)?;
            {
                let mut pending = self.inner.rx_pending.borrow_mut();
                if let Some(idx) =
                    pending.iter().position(|r| matches!(r, RxRecord::Packet(p) if (p.flags & PF_OWN) != 0))
                {
                    if let Some(RxRecord::Packet(p)) = pending.remove(idx) {
                        return Ok(p);
                    }
                }
            }
            self.inner.t.run_cycles(POLL_CYCLES);
        }
        Err(UsbError::Timeout)
    }

    fn wait_answer(&self, max_polls: u32) -> Result<RxPacket, UsbError> {
        let polls = if self.inner.t.is_hardware() { max_polls.max(2000) } else { max_polls };
        for _ in 0..polls {
            self.pump_records().map_err(|_| UsbError::ProtocolError)?;
            {
                let mut pending = self.inner.rx_pending.borrow_mut();
                if let Some(idx) =
                    pending.iter().position(|r| matches!(r, RxRecord::Packet(p) if (p.flags & PF_RESP) != 0))
                {
                    if let Some(RxRecord::Packet(p)) = pending.remove(idx) {
                        return Ok(p);
                    }
                }
            }
            self.inner.t.run_cycles(POLL_CYCLES);
        }
        self.log(&format!("wait_answer timeout pcs={}", self.inner.t.debug_pcs()));
        Err(UsbError::Timeout)
    }

    fn flush_rx(&self) {
        self.inner.rx_pending.borrow_mut().clear();
        self.inner.rx_words.borrow_mut().clear();
        let lvl = (self.inner.t.flevel() >> 12) & 0xF;
        if lvl > 0 {
            let _ = self.inner.t.fifo_read(3, lvl);
        }
    }

    pub fn xfer_raw(&self, packets: &[Vec<u8>], reserve_bits: u16) -> Result<XferReply, UsbError> {
        self.flush_rx();
        let words = burst_words(packets, reserve_bits, OP_XFER);
        let t0 = self.inner.t.now_ms();
        if self.inner.debug {
            self.log(&format!(
                "xfer_raw pkts={} reserve={} t={t0} qper={} flevel={:#x}",
                packets.len(),
                reserve_bits,
                self.qper(),
                self.inner.t.flevel()
            ));
        }
        self.push_words(words).map_err(map_bio_err)?;
        if self.inner.debug {
            self.log(&format!("xfer_raw pushed flevel={:#x}", self.inner.t.flevel()));
        }
        let r = self.wait_reply().map_err(map_bio_err)?;
        let top = (r >> 24) as u8;
        if self.inner.debug {
            self.log(&format!("xfer_raw reply={r:#010x} dt={}ms", self.inner.t.now_ms().saturating_sub(t0)));
        }
        if top == (0x80 | OP_ERROR) {
            self.note_retry();
            return Ok(XferReply::Timeout);
        }
        if top != (0x80 | OP_XFER) {
            return Err(UsbError::ProtocolError);
        }
        let outcome = (r >> 11) & 7;
        if self.inner.debug {
            self.log(&format!("xfer_raw outcome={outcome}"));
        }
        match outcome {
            XFER_ACK => {
                let pkt = self.wait_answer(120)?;
                Ok(XferReply::AckWith(pkt))
            }
            XFER_ANSWER => {
                let pkt = self.wait_answer(160)?;
                Ok(XferReply::Answer(Some(pkt)))
            }
            XFER_TIMEOUT => Ok(XferReply::Timeout),
            XFER_NO_END => {
                let pkt = self.wait_answer(80).ok();
                Ok(XferReply::NoEnd(pkt))
            }
            _ => Err(UsbError::ProtocolError),
        }
    }

    fn handshake_only(&self, packets: &[Vec<u8>], max_errors: u32, nak_limit: u32) -> Result<(), UsbError> {
        let mut errors = 0;
        let mut naks = 0;
        let last_err = Cell::new(UsbError::Timeout);
        loop {
            match self.xfer_raw(packets, answer_reserve(0)) {
                Ok(reply) => {
                    if let Some(pid) = clean_handshake(&reply) {
                        match pid {
                            PID_ACK => return Ok(()),
                            PID_NAK => {
                                naks += 1;
                                if naks > nak_limit {
                                    return Err(UsbError::Timeout);
                                }
                                self.nak_delay();
                                continue;
                            }
                            PID_STALL => return Err(UsbError::Stall),
                            _ => {}
                        }
                    }
                    if let Some(p) = reply.packet() {
                        last_err.set(xfer_err_from_flags(p));
                    } else {
                        last_err.set(UsbError::Timeout);
                    }
                    self.note_retry();
                    errors += 1;
                    if errors > max_errors {
                        return Err(last_err.get());
                    }
                }
                Err(e) => {
                    last_err.set(e);
                    self.note_retry();
                    errors += 1;
                    if errors > max_errors {
                        return Err(e);
                    }
                }
            }
        }
    }

    pub fn control_sync(
        &self,
        address: u8,
        packet_size: u8,
        setup: SetupPacket,
        mut data_phase: DataPhase<'_>,
    ) -> Result<usize, UsbError> {
        let setup_bytes = [
            setup.bmRequestType,
            setup.bRequest,
            (setup.wValue & 0xFF) as u8,
            (setup.wValue >> 8) as u8,
            (setup.wIndex & 0xFF) as u8,
            (setup.wIndex >> 8) as u8,
            (setup.wLength & 0xFF) as u8,
            (setup.wLength >> 8) as u8,
        ];
        let setup_pkts = [token(PID_SETUP, address, 0), data_packet(PID_DATA0, &setup_bytes)];
        self.handshake_only(&setup_pkts, self.max_err(), self.max_nak())?;

        let mps = packet_size.max(1) as usize;
        let status_out = || -> Result<(), UsbError> {
            let pkts = [token(PID_OUT, address, 0), data_packet(PID_DATA1, &[])];
            self.handshake_only(&pkts, self.max_err(), self.max_nak())
        };
        let status_in = || -> Result<(), UsbError> {
            let mut errors = 0u32;
            let mut naks = 0u32;
            loop {
                let pkts = [token(PID_IN, address, 0)];
                let reply = self.xfer_raw(&pkts, answer_reserve(0))?;
                if let Some(pid) = clean_handshake(&reply) {
                    if pid == PID_NAK {
                        naks += 1;
                        if naks > self.max_nak() {
                            return Err(UsbError::Timeout);
                        }
                        self.nak_delay();
                        continue;
                    }
                    if pid == PID_STALL {
                        return Err(UsbError::Stall);
                    }
                }
                if let Some(pkt) = reply.into_packet() {
                    if pkt.flags == PF_RESP && pkt.pid == PID_DATA1 && pkt.payload().is_empty() {
                        return Ok(());
                    }
                    if pkt.flags != PF_RESP {
                        errors += 1;
                        self.note_retry();
                        if errors > self.max_err() {
                            return Err(xfer_err_from_flags(&pkt));
                        }
                        continue;
                    }
                }
                errors += 1;
                self.note_retry();
                if errors > self.max_err() {
                    return Err(UsbError::Timeout);
                }
            }
        };

        match &mut data_phase {
            DataPhase::In(buf) => {
                let want = buf.len().min(setup.wLength as usize);
                let mut off = 0usize;
                let mut expect_data1 = true;
                let mut errors = 0u32;
                let mut naks = 0u32;
                while off < want {
                    let pkts = [token(PID_IN, address, 0)];
                    let reply = match self.xfer_raw(&pkts, answer_reserve(mps)) {
                        Ok(r) => r,
                        Err(e) => {
                            errors += 1;
                            self.note_retry();
                            if errors > self.max_err() {
                                return Err(e);
                            }
                            continue;
                        }
                    };
                    if let Some(pid) = clean_handshake(&reply) {
                        if pid == PID_NAK {
                            naks += 1;
                            if naks > self.max_nak() {
                                return Err(UsbError::Timeout);
                            }
                            self.nak_delay();
                            continue;
                        }
                        if pid == PID_STALL {
                            return Err(UsbError::Stall);
                        }
                    }
                    if matches!(reply, XferReply::AckWith(_)) {
                        if let XferReply::AckWith(pkt) = reply {
                            let good = pkt.flags == PF_RESP
                                && (pkt.pid == PID_DATA0 || pkt.pid == PID_DATA1)
                                && pkt.length >= 3;
                            let got1 = pkt.pid == PID_DATA1;
                            if good && got1 == expect_data1 {
                                let pl = pkt.payload();
                                let n = pl.len().min(want - off);
                                buf[off..off + n].copy_from_slice(&pl[..n]);
                                off += n;
                                expect_data1 = !expect_data1;
                                if pl.len() < mps || off >= want {
                                    break;
                                }
                                continue;
                            }
                            errors += 1;
                            self.note_retry();
                            if errors > self.max_err() {
                                return Err(if good {
                                    UsbError::DataSeqError
                                } else {
                                    xfer_err_from_flags(&pkt)
                                });
                            }
                            continue;
                        }
                    }
                    errors += 1;
                    self.note_retry();
                    if let Some(p) = reply.packet() {
                        if p.flags != PF_RESP {
                            if errors > self.max_err() {
                                return Err(xfer_err_from_flags(p));
                            }
                        }
                    }
                    if errors > self.max_err() {
                        return Err(UsbError::Timeout);
                    }
                }
                status_out()?;
                Ok(off)
            }
            DataPhase::Out(data) => {
                let want = if setup.wLength == 0 { 0 } else { data.len().min(setup.wLength as usize) };
                let mut off = 0usize;
                let mut expect_data1 = true;
                while off < want {
                    let end = (off + mps).min(want);
                    let pid = if expect_data1 { PID_DATA1 } else { PID_DATA0 };
                    let pkts = [token(PID_OUT, address, 0), data_packet(pid, &data[off..end])];
                    self.handshake_only(&pkts, self.max_err(), self.max_nak())?;
                    expect_data1 = !expect_data1;
                    off = end;
                }
                if want == 0 && !data.is_empty() {
                    let pkts = [token(PID_OUT, address, 0), data_packet(PID_DATA1, &[])];
                    self.handshake_only(&pkts, self.max_err(), self.max_nak())?;
                }
                status_in()?;
                Ok(data.len())
            }
            DataPhase::None => {
                status_in()?;
                Ok(0)
            }
        }
    }

    fn do_bulk_in(
        &self,
        address: u8,
        endpoint: u8,
        packet_size: u16,
        buf: &mut [u8],
        transfer_type: TransferType,
        data_toggle: &Cell<bool>,
    ) -> Result<usize, UsbError> {
        let mps = packet_size.max(1) as usize;
        let mut off = 0usize;
        let mut expect_data1 = data_toggle.get();
        let mut errors = 0u32;
        let mut naks = 0u32;
        let mut last_short = false;
        while off < buf.len() {
            let pkts = [token(PID_IN, address, endpoint)];
            let reply = match self.xfer_raw(&pkts, answer_reserve(mps)) {
                Ok(r) => r,
                Err(e) => {
                    errors += 1;
                    self.note_retry();
                    if errors > self.max_err() {
                        return Err(e);
                    }
                    continue;
                }
            };
            if let Some(pid) = clean_handshake(&reply) {
                if pid == PID_NAK {
                    naks += 1;
                    if naks > self.max_nak() {
                        return Err(UsbError::Timeout);
                    }
                    self.nak_delay();
                    continue;
                }
                if pid == PID_STALL {
                    return Err(UsbError::Stall);
                }
            }
            match reply {
                XferReply::AckWith(pkt) => {
                    let good = pkt.flags == PF_RESP
                        && (pkt.pid == PID_DATA0 || pkt.pid == PID_DATA1)
                        && pkt.length >= 3;
                    let got1 = pkt.pid == PID_DATA1;
                    if good && got1 == expect_data1 {
                        errors = 0;
                        let pl = pkt.payload();
                        let n = pl.len().min(buf.len() - off);
                        buf[off..off + n].copy_from_slice(&pl[..n]);
                        off += n;
                        expect_data1 = !expect_data1;
                        data_toggle.set(expect_data1);
                        if pl.len() < mps {
                            last_short = true;
                            break;
                        }
                        continue;
                    }
                    errors += 1;
                    self.note_retry();
                    if errors > self.max_err() {
                        return Err(if !good { xfer_err_from_flags(&pkt) } else { UsbError::DataSeqError });
                    }
                }
                other => {
                    if let Some(pkt) = other.packet() {
                        if pkt.flags != PF_RESP {
                            errors += 1;
                            self.note_retry();
                            if errors > self.max_err() {
                                return Err(xfer_err_from_flags(pkt));
                            }
                            continue;
                        }
                    }
                    errors += 1;
                    self.note_retry();
                    if errors > self.max_err() {
                        return Err(UsbError::Timeout);
                    }
                }
            }
        }
        if matches!(transfer_type, TransferType::VariableSize)
            && !last_short
            && off == buf.len()
            && buf.len() % mps == 0
        {
            // Consume a trailing zero-length packet if the device sent one.
            let pkts = [token(PID_IN, address, endpoint)];
            let mut try_count = 0;
            loop {
                try_count += 1;
                if try_count > self.max_err() {
                    break;
                }
                match self.xfer_raw(&pkts, answer_reserve(mps)) {
                    Ok(XferReply::AckWith(pkt)) if pkt.flags == PF_RESP && pkt.length >= 3 => {
                        let got1 = pkt.pid == PID_DATA1;
                        if got1 == expect_data1 {
                            data_toggle.set(!expect_data1);
                            if pkt.payload().is_empty() {
                                break;
                            }
                            // Device had more data than the buffer: report buffer too small.
                            return Err(UsbError::BufferTooSmall);
                        }
                        return Err(UsbError::DataSeqError);
                    }
                    Ok(reply) => {
                        if let Some(PID_NAK) = clean_handshake(&reply) {
                            break;
                        }
                        self.note_retry();
                    }
                    Err(_) => {
                        self.note_retry();
                    }
                }
            }
        }
        Ok(off)
    }

    fn do_bulk_out(
        &self,
        address: u8,
        endpoint: u8,
        packet_size: u16,
        data: &[u8],
        transfer_type: TransferType,
        data_toggle: &Cell<bool>,
    ) -> Result<usize, UsbError> {
        let mps = packet_size.max(1) as usize;
        let mut off = 0usize;
        let mut expect_data1 = data_toggle.get();
        let mut errors = 0u32;
        let mut naks = 0u32;
        loop {
            let send_len = if off < data.len() { (data.len() - off).min(mps) } else { 0 };
            if off >= data.len() {
                if send_len != 0 {
                    unreachable!();
                }
                let need_zlp = matches!(transfer_type, TransferType::VariableSize) && data.len() % mps == 0;
                if !need_zlp {
                    break;
                }
                if off > data.len() {
                    break;
                }
                let pkts = [
                    token(PID_OUT, address, endpoint),
                    data_packet(if expect_data1 { PID_DATA1 } else { PID_DATA0 }, &[]),
                ];
                match self.xfer_raw(&pkts, answer_reserve(0)) {
                    Ok(reply) => {
                        if let Some(pid) = clean_handshake(&reply) {
                            if pid == PID_ACK {
                                expect_data1 = !expect_data1;
                                data_toggle.set(expect_data1);
                                break;
                            }
                            if pid == PID_STALL {
                                return Err(UsbError::Stall);
                            }
                            if pid == PID_NAK {
                                naks += 1;
                                if naks > self.max_nak() {
                                    return Err(UsbError::Timeout);
                                }
                                continue;
                            }
                        }
                        errors += 1;
                        self.note_retry();
                        if errors > self.max_err() {
                            return Err(UsbError::Timeout);
                        }
                    }
                    Err(e) => {
                        errors += 1;
                        self.note_retry();
                        if errors > self.max_err() {
                            return Err(e);
                        }
                    }
                }
                continue;
            }
            let end = (off + send_len).min(data.len());
            let need_zlp = matches!(transfer_type, TransferType::VariableSize) && data.len() % mps == 0;
            if end == data.len() && need_zlp && send_len == mps {
                // send this full packet; loop will then send ZLP on off==data.len()
            }
            let pid = if expect_data1 { PID_DATA1 } else { PID_DATA0 };
            let pkts = [token(PID_OUT, address, endpoint), data_packet(pid, &data[off..end])];
            match self.xfer_raw(&pkts, answer_reserve(0)) {
                Ok(reply) => {
                    if let Some(pidh) = clean_handshake(&reply) {
                        if pidh == PID_ACK {
                            errors = 0;
                            naks = 0;
                            expect_data1 = !expect_data1;
                            data_toggle.set(expect_data1);
                            off = end;
                            continue;
                        }
                        if pidh == PID_STALL {
                            return Err(UsbError::Stall);
                        }
                        if pidh == PID_NAK {
                            naks += 1;
                            if naks > self.max_nak() {
                                return Err(UsbError::Timeout);
                            }
                            self.nak_delay();
                            continue;
                        }
                    }
                    errors += 1;
                    self.note_retry();
                    if errors > self.max_err() {
                        return Err(UsbError::Timeout);
                    }
                }
                Err(e) => {
                    errors += 1;
                    self.note_retry();
                    if errors > self.max_err() {
                        return Err(e);
                    }
                }
            }
        }
        Ok(data.len())
    }
}

impl XferReply {
    pub fn is_ack(&self) -> bool { matches!(self, XferReply::AckWith(_)) }
}

pub struct DeviceDetectStream<T: BioTransport> {
    host: Bao1xHost<T>,
    done: bool,
}

impl<T: BioTransport> Unpin for DeviceDetectStream<T> {}

impl<T: BioTransport> Stream for DeviceDetectStream<T> {
    type Item = DeviceStatus;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let me = self.get_mut();
        if me.done {
            Poll::Pending
        } else {
            me.done = true;
            Poll::Ready(Some(DeviceStatus::Present(me.host.speed())))
        }
    }
}

pub struct InterruptPipe<T: BioTransport> {
    host: Bao1xHost<T>,
    address: u8,
    endpoint: u8,
    max_packet_size: u16,
    interval_ms: u8,
}

impl<T: BioTransport> Unpin for InterruptPipe<T> {}

impl<T: BioTransport> InterruptPipe<T> {
    fn poll_one(&self) -> Option<InterruptPacket> {
        let max_payload = self.max_packet_size as usize;
        let mut errors = 0u32;
        let mut naks = 0u32;
        loop {
            let pkts = [token(PID_IN, self.address, self.endpoint)];
            let reply = match self.host.xfer_raw(&pkts, answer_reserve(max_payload)) {
                Ok(r) => r,
                Err(_) => {
                    errors += 1;
                    self.host.note_retry();
                    if errors > self.host.max_err() {
                        return None;
                    }
                    continue;
                }
            };
            if let Some(pid) = clean_handshake(&reply) {
                if pid == PID_NAK {
                    naks += 1;
                    if naks > 200 {
                        return None;
                    }
                    if self.host.inner.t.is_hardware() {
                        self.host.inner.t.wait_ns(1_000_000);
                    } else {
                        self.host.inner.t.run_cycles(5000);
                    }
                    continue;
                }
                if pid == PID_STALL {
                    return None;
                }
            }
            if reply.is_ack() {
                if let XferReply::AckWith(pkt) = reply {
                    if pkt.flags == PF_RESP
                        && (pkt.pid == PID_DATA0 || pkt.pid == PID_DATA1)
                        && pkt.length >= 3
                    {
                        let pl = pkt.payload();
                        let mut out = InterruptPacket::new();
                        out.address = self.address;
                        out.endpoint = self.endpoint;
                        out.size = pl.len().min(out.data.len()) as u8;
                        out.data[..out.size as usize].copy_from_slice(&pl[..out.size as usize]);
                        let _ = self.interval_ms;
                        return Some(out);
                    }
                    self.host.note_retry();
                    errors += 1;
                    if errors > self.host.max_err() {
                        return None;
                    }
                    continue;
                }
            }
            if let Some(pkt) = reply.packet() {
                if pkt.flags != PF_RESP {
                    self.host.note_retry();
                    errors += 1;
                    if errors > self.host.max_err() {
                        return None;
                    }
                    continue;
                }
            }
            errors += 1;
            self.host.note_retry();
            if errors > self.host.max_err() {
                return None;
            }
        }
    }
}

impl<T: BioTransport> Stream for InterruptPipe<T> {
    type Item = InterruptPacket;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let me = self.get_mut();
        Poll::Ready(me.poll_one())
    }
}

impl<T: BioTransport> HostController for Bao1xHost<T> {
    type DeviceDetect = DeviceDetectStream<T>;
    type InterruptPipe = InterruptPipe<T>;

    fn device_detect(&self) -> Self::DeviceDetect { DeviceDetectStream { host: self.clone(), done: false } }

    fn reset_root_port(&self, rst: bool) {
        if rst {
            if let Err(e) = self.reset_20us() {
                self.log(&format!("reset failed: {e}"));
            }
        }
    }

    fn control_transfer(
        &self,
        address: u8,
        _transfer_extras: TransferExtras,
        packet_size: u8,
        setup: SetupPacket,
        data_phase: DataPhase<'_>,
    ) -> impl Future<Output = Result<usize, UsbError>> {
        let res = self.control_sync(address, packet_size, setup, data_phase);
        ready(res)
    }

    fn bulk_in_transfer(
        &self,
        address: u8,
        endpoint: u8,
        packet_size: u16,
        data: &mut [u8],
        transfer_type: TransferType,
        data_toggle: &Cell<bool>,
    ) -> impl Future<Output = Result<usize, UsbError>> {
        let res = self.do_bulk_in(address, endpoint, packet_size, data, transfer_type, data_toggle);
        ready(res)
    }

    fn bulk_out_transfer(
        &self,
        address: u8,
        endpoint: u8,
        packet_size: u16,
        data: &[u8],
        transfer_type: TransferType,
        data_toggle: &Cell<bool>,
    ) -> impl Future<Output = Result<usize, UsbError>> {
        let res = self.do_bulk_out(address, endpoint, packet_size, data, transfer_type, data_toggle);
        ready(res)
    }

    fn alloc_interrupt_pipe(
        &self,
        address: u8,
        _transfer_extras: TransferExtras,
        endpoint: u8,
        max_packet_size: u16,
        interval_ms: u8,
    ) -> impl Future<Output = Self::InterruptPipe> {
        ready(InterruptPipe { host: self.clone(), address, endpoint, max_packet_size, interval_ms })
    }

    fn try_alloc_interrupt_pipe(
        &self,
        address: u8,
        _transfer_extras: TransferExtras,
        endpoint: u8,
        max_packet_size: u16,
        interval_ms: u8,
    ) -> Result<Self::InterruptPipe, UsbError> {
        Ok(InterruptPipe { host: self.clone(), address, endpoint, max_packet_size, interval_ms })
    }
}
