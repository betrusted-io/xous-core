//! Wire-level USB and BIO host protocol helpers (shared by sim and Xous).

pub const OP_PINS: u8 = 1;
pub const OP_SPEED: u8 = 2;
pub const OP_SOF: u8 = 4;
pub const OP_RESET: u8 = 5;
pub const OP_SEND: u8 = 6;
pub const OP_STATUS: u8 = 7;
pub const OP_RX: u8 = 8;
pub const OP_XFER: u8 = 9;
pub const OP_ERROR: u8 = 0x7F;

pub const SEND_MORE: u32 = 0x800;
pub const SEND_RESERVE_SHIFT: u32 = 12;
pub const PINS_DIR_DRIVE_HIGH: u32 = 1 << 15;
pub const PINS_INPUTS_INVERTED: u32 = 1 << 16;
pub const PINS_VERSION: u32 = 4;
pub const RX_ECHO: u32 = 0x1;
pub const RX_STATS: u32 = 0x2;

pub const XFER_ACK: u32 = 0;
pub const XFER_ANSWER: u32 = 1;
pub const XFER_TIMEOUT: u32 = 2;
pub const XFER_NO_END: u32 = 3;

pub const F_PINS: u32 = 1 << 0;
pub const F_SPEED: u32 = 1 << 1;
pub const F_FULL: u32 = 1 << 2;
pub const F_SOF: u32 = 1 << 4;
pub const F_RESETTING: u32 = 1 << 5;
pub const F_DROPPED: u32 = 1 << 6;

pub const REC_PACKET: u32 = 0xA;
pub const REC_STATS: u32 = 0xC;
pub const REC_DROP: u32 = 0xE;
pub const RX_MAX_WORDS: usize = 17;

pub const PF_RESP: u16 = 1 << 0;
pub const PF_OWN: u16 = 1 << 1;
pub const PF_CRC: u16 = 1 << 2;
pub const PF_STUFF: u16 = 1 << 3;
pub const PF_ALIGN: u16 = 1 << 4;
pub const PF_PID: u16 = 1 << 5;
pub const PF_LEN: u16 = 1 << 6;
pub const PF_LONG: u16 = 1 << 7;
pub const PF_NO_EOP: u16 = 1 << 8;
pub const PF_SYNC: u16 = 1 << 9;
pub const STAMP_MASK: u32 = (1 << 29) - 1;

pub const PID_OUT: u8 = 0xE1;
pub const PID_IN: u8 = 0x69;
pub const PID_SOF: u8 = 0xA5;
pub const PID_SETUP: u8 = 0x2D;
pub const PID_DATA0: u8 = 0xC3;
pub const PID_DATA1: u8 = 0x4B;
pub const PID_ACK: u8 = 0xD2;
pub const PID_NAK: u8 = 0x5A;
pub const PID_STALL: u8 = 0x1E;

pub const NO_ANSWER_BITS: u16 = 24;

/// Bit times an XFER keeps after its burst (same formula as the reference clients).
pub fn answer_reserve(max_payload: usize) -> u16 {
    let bits = 8 + 8 * (3 + max_payload);
    (16 + bits + bits / 6 + 3 + 8 + 20 + 8) as u16
}

fn crc5(value: u32, nbits: u32) -> u8 {
    let mut crc = 0x1F;
    for i in 0..nbits {
        let bit = (value >> i) & 1;
        crc = if ((crc ^ bit) & 1) != 0 { (crc >> 1) ^ 0x14 } else { crc >> 1 };
    }
    (crc ^ 0x1F) as u8
}

fn crc16(payload: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &byte in payload {
        crc ^= byte as u16;
        for _ in 0..8 {
            crc = if (crc & 1) != 0 { (crc >> 1) ^ 0xA001 } else { crc >> 1 };
        }
    }
    crc ^ 0xFFFF
}

pub fn token(pid: u8, addr: u8, ep: u8) -> Vec<u8> {
    let mut field = (addr & 0x7F) as u32 | ((ep & 0x0F) as u32) << 7;
    field |= (crc5(field, 11) as u32) << 11;
    vec![pid, (field & 0xFF) as u8, ((field >> 8) & 0xFF) as u8]
}

pub fn data_packet(pid: u8, payload: &[u8]) -> Vec<u8> {
    let c = crc16(payload);
    let mut v = Vec::with_capacity(payload.len() + 3);
    v.push(pid);
    v.extend_from_slice(payload);
    v.push((c & 0xFF) as u8);
    v.push((c >> 8) as u8);
    v
}

pub fn handshake(pid: u8) -> Vec<u8> { vec![pid] }

/// Build the FIFO0 word stream for one burst.
pub fn burst_words(packets: &[Vec<u8>], reserve_bits: u16, last_op: u8) -> Vec<u32> {
    let mut words = Vec::new();
    for (i, pkt) in packets.iter().enumerate() {
        let more = i + 1 < packets.len();
        let mut hdr = (if more { OP_SEND as u32 } else { last_op as u32 }) << 24;
        hdr |= pkt.len() as u32;
        if more {
            hdr |= SEND_MORE;
        } else {
            hdr |= ((reserve_bits as u32) & 0xFFF) << SEND_RESERVE_SHIFT;
        }
        words.push(hdr);
        let mut j = 0;
        while j < pkt.len() {
            let mut w = [0u8; 4];
            let n = (pkt.len() - j).min(4);
            w[..n].copy_from_slice(&pkt[j..j + n]);
            words.push(u32::from_le_bytes(w));
            j += 4;
        }
    }
    words
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct PinsConfig {
    pub dp: u8,
    pub dm: u8,
    pub dir: u8,
    pub dir_high: bool,
    pub inverted: bool,
}

impl PinsConfig {
    pub fn payload(&self) -> u32 {
        let mut w = (self.dp & 31) as u32;
        w |= ((self.dm & 31) as u32) << 5;
        w |= ((self.dir & 31) as u32) << 10;
        if self.dir_high {
            w |= PINS_DIR_DRIVE_HIGH;
        }
        if self.inverted {
            w |= PINS_INPUTS_INVERTED;
        }
        w
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Status {
    pub frame: u32,
    pub dp: u32,
    pub dm: u32,
    pub flags: u32,
}

impl Status {
    pub fn line(&self) -> &'static str {
        match (self.dp, self.dm) {
            (0, 0) => "SE0",
            (1, 0) => "D+",
            (0, 1) => "D-",
            _ => "SE1",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RxPacket {
    pub flags: u16,
    pub length: usize,
    pub pid: u8,
    pub stamp: u32,
    pub data: Vec<u8>,
}

impl RxPacket {
    pub fn clean(&self) -> bool { self.flags == PF_RESP }

    pub fn payload(&self) -> &[u8] {
        if self.data.len() >= 3 { &self.data[1..self.data.len() - 2] } else { &[] }
    }

    pub fn error_flags(&self) -> u16 { self.flags & !(PF_RESP | PF_OWN) }
}

#[derive(Debug, Copy, Clone)]
pub struct RxStats {
    pub packets: u32,
    pub sop_lag: u32,
    pub done: u32,
    pub dropped: u32,
}

#[derive(Debug, Clone)]
pub enum RxRecord {
    Packet(RxPacket),
    Stats(RxStats),
    Drop(u32),
}

pub fn parse_records(words: &mut Vec<u32>, out: &mut Vec<RxRecord>) -> Result<(), String> {
    loop {
        if words.is_empty() {
            return Ok(());
        }
        let w = words[0];
        let kind = w >> 28;
        if kind == REC_PACKET {
            let length = ((w >> 8) & 0x3FF) as usize;
            let nw = ((length + 3) / 4).min(RX_MAX_WORDS);
            if words.len() < 2 + nw {
                return Ok(());
            }
            let flags = ((w >> 18) & 0x3FF) as u16;
            let pid = (w & 0xFF) as u8;
            let stamp = words[1] & STAMP_MASK;
            let mut body = Vec::with_capacity(nw * 4);
            for x in &words[2..2 + nw] {
                body.extend_from_slice(&x.to_le_bytes());
            }
            body.truncate(length);
            out.push(RxRecord::Packet(RxPacket { flags, length, pid, stamp, data: body }));
            words.drain(..2 + nw);
        } else if kind == REC_STATS {
            if w != 0xC0000004 {
                return Err(format!("bad STATS header {w:#010x}"));
            }
            if words.len() < 5 {
                return Ok(());
            }
            out.push(RxRecord::Stats(RxStats {
                packets: words[1],
                sop_lag: words[2],
                done: words[3],
                dropped: words[4],
            }));
            words.drain(..5);
        } else if kind == REC_DROP {
            out.push(RxRecord::Drop(w & 0x0FFF_FFFF));
            words.drain(..1);
        } else {
            return Err(format!("bad FIFO3 record {w:#010x}"));
        }
    }
}

pub fn boot_report_to_char(modifiers: u8, key: u8) -> Option<char> {
    let shift = (modifiers & 0x22) != 0;
    let c = match key {
        0x04 => {
            if shift {
                'A'
            } else {
                'a'
            }
        }
        0x05 => {
            if shift {
                'B'
            } else {
                'b'
            }
        }
        0x06 => {
            if shift {
                'C'
            } else {
                'c'
            }
        }
        0x07 => {
            if shift {
                'D'
            } else {
                'd'
            }
        }
        0x08 => {
            if shift {
                'E'
            } else {
                'e'
            }
        }
        0x09 => {
            if shift {
                'F'
            } else {
                'f'
            }
        }
        0x0A => {
            if shift {
                'G'
            } else {
                'g'
            }
        }
        0x0B => {
            if shift {
                'H'
            } else {
                'h'
            }
        }
        0x0C => {
            if shift {
                'I'
            } else {
                'i'
            }
        }
        0x0D => {
            if shift {
                'J'
            } else {
                'j'
            }
        }
        0x0E => {
            if shift {
                'K'
            } else {
                'k'
            }
        }
        0x0F => {
            if shift {
                'L'
            } else {
                'l'
            }
        }
        0x10 => {
            if shift {
                'M'
            } else {
                'm'
            }
        }
        0x11 => {
            if shift {
                'N'
            } else {
                'n'
            }
        }
        0x12 => {
            if shift {
                'O'
            } else {
                'o'
            }
        }
        0x13 => {
            if shift {
                'P'
            } else {
                'p'
            }
        }
        0x14 => {
            if shift {
                'Q'
            } else {
                'q'
            }
        }
        0x15 => {
            if shift {
                'R'
            } else {
                'r'
            }
        }
        0x16 => {
            if shift {
                'S'
            } else {
                's'
            }
        }
        0x17 => {
            if shift {
                'T'
            } else {
                't'
            }
        }
        0x18 => {
            if shift {
                'U'
            } else {
                'u'
            }
        }
        0x19 => {
            if shift {
                'V'
            } else {
                'v'
            }
        }
        0x1A => {
            if shift {
                'W'
            } else {
                'w'
            }
        }
        0x1B => {
            if shift {
                'X'
            } else {
                'x'
            }
        }
        0x1C => {
            if shift {
                'Y'
            } else {
                'y'
            }
        }
        0x1D => {
            if shift {
                'Z'
            } else {
                'z'
            }
        }
        0x2C => ' ',
        0x2D => {
            if shift {
                '_'
            } else {
                '-'
            }
        }
        0x2E => {
            if shift {
                '+'
            } else {
                '='
            }
        }
        0x2F => {
            if shift {
                '{'
            } else {
                '['
            }
        }
        0x30 => {
            if shift {
                '}'
            } else {
                ']'
            }
        }
        0x33 => {
            if shift {
                ':'
            } else {
                ';'
            }
        }
        0x34 => {
            if shift {
                '"'
            } else {
                '\''
            }
        }
        0x35 => {
            if shift {
                '~'
            } else {
                '`'
            }
        }
        0x36 => {
            if shift {
                '<'
            } else {
                ','
            }
        }
        0x37 => {
            if shift {
                '>'
            } else {
                '.'
            }
        }
        0x38 => {
            if shift {
                '?'
            } else {
                '/'
            }
        }
        0x29 => '\u{1b}',
        0x2A => '\u{8}',
        0x2B => '\t',
        0x39 => '0',
        0x3A => {
            if shift {
                ')'
            } else {
                '1'
            }
        }
        0x3B => {
            if shift {
                '!'
            } else {
                '2'
            }
        }
        0x3C => {
            if shift {
                '@'
            } else {
                '3'
            }
        }
        0x3D => {
            if shift {
                '#'
            } else {
                '4'
            }
        }
        0x3E => {
            if shift {
                '$'
            } else {
                '5'
            }
        }
        0x3F => {
            if shift {
                '%'
            } else {
                '6'
            }
        }
        0x40 => {
            if shift {
                '^'
            } else {
                '7'
            }
        }
        0x41 => {
            if shift {
                '&'
            } else {
                '8'
            }
        }
        0x42 => {
            if shift {
                '*'
            } else {
                '9'
            }
        }
        0x43 => {
            if shift {
                '('
            } else {
                '0'
            }
        }
        0x44 => '\n',
        0x45 => {
            if shift {
                ')'
            } else {
                '1'
            }
        }
        0x4F => '➡',
        0x54 => '/',
        0x55 => '*',
        0x56 => '-',
        0x57 => '+',
        0x58 => '\n',
        0x59 => {
            if shift {
                '1'
            } else {
                '1'
            }
        }
        0x5A => '2',
        0x5B => '3',
        0x5C => '4',
        0x5D => '5',
        0x5E => '6',
        0x5F => '7',
        0x60 => '8',
        0x61 => '9',
        0x62 => '0',
        0x63 => '.',
        _ => return None,
    };
    Some(c)
}
