//! Driven bio-sim socket transport (used by the `bio-sim-host` runner).

use crate::transport::BioTransport;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct SimConn {
    writer: TcpStream,
    reader: BufReader<TcpStream>,
}

#[derive(Clone)]
pub struct SimTransport {
    conn: Arc<Mutex<SimConn>>,
}

impl SimTransport {
    pub fn connect(addr: &str) -> Result<Self, String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let stream = loop {
            match TcpStream::connect(addr) {
                Ok(s) => break s,
                Err(e) => {
                    if Instant::now() > deadline {
                        return Err(format!("connect {addr}: {e}"));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        };
        stream.set_nodelay(true).ok();
        let reader_stream = stream.try_clone().map_err(|e| e.to_string())?;
        let mut conn = SimConn { writer: stream, reader: BufReader::new(reader_stream) };
        let mut banner = String::new();
        conn.reader.read_line(&mut banner).map_err(|e| e.to_string())?;
        if !banner.contains("driven") {
            return Err(format!("not a driven serve socket: {banner:?}"));
        }
        Ok(Self { conn: Arc::new(Mutex::new(conn)) })
    }

    fn request(&self, line: &str) -> Result<String, String> {
        let mut c = self.conn.lock().unwrap();
        c.writer.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        c.writer.write_all(b"\n").map_err(|e| e.to_string())?;
        c.writer.flush().map_err(|e| e.to_string())?;
        let mut reply = String::new();
        let n = c.reader.read_line(&mut reply).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("sim closed the connection".to_string());
        }
        let reply = reply.trim_end_matches(['\r', '\n']).to_string();
        if reply.starts_with("# err") {
            return Err(reply);
        }
        Ok(reply)
    }
}

impl BioTransport for SimTransport {
    fn flevel(&self) -> u32 {
        let r = self.request("flevel").expect("flevel");
        let hex = r.split_whitespace().nth(1).unwrap_or("0");
        u32::from_str_radix(hex.trim_start_matches("0x"), 16).unwrap_or(0)
    }

    fn fifo_write(&self, bank: u8, words: &[u32]) {
        if words.is_empty() {
            return;
        }
        let mut line = format!("fifo_write {bank}");
        for w in words {
            line.push_str(&format!(" 0x{w:08x}"));
        }
        let r = self.request(&line).expect("fifo_write");
        if !r.starts_with(&format!("wrote {bank} {}", words.len())) {
            panic!("fifo_write: unexpected reply {r:?}");
        }
    }

    fn fifo_read(&self, bank: u8, n: u32) -> Vec<u32> {
        if n == 0 {
            return Vec::new();
        }
        let mut c = self.conn.lock().unwrap();
        let line = format!("fifo_read {bank} {n}");
        c.writer.write_all(line.as_bytes()).unwrap();
        c.writer.write_all(b"\n").unwrap();
        c.writer.flush().unwrap();
        let mut hdr = String::new();
        c.reader.read_line(&mut hdr).unwrap();
        if !hdr.starts_with(&format!("drain {bank} {n}")) {
            panic!("fifo_read: bad header {hdr:?}");
        }
        let mut out = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let mut s = String::new();
            c.reader.read_line(&mut s).unwrap();
            let hex = s.split_whitespace().nth(1).unwrap_or("0");
            out.push(u32::from_str_radix(hex.trim_start_matches("0x"), 16).unwrap_or(0));
        }
        out
    }

    fn run_cycles(&self, cycles: u32) {
        let r = self.request(&format!("run {cycles}")).expect("run");
        if !r.starts_with("ran ") {
            panic!("run: unexpected reply {r:?}");
        }
    }

    fn set_core0_clock_hz(&self, hz: u32) {
        let r = self.request(&format!("clock 0 {hz}")).expect("clock");
        if !r.starts_with("clock 0 ") {
            panic!("clock: unexpected reply {r:?}");
        }
    }

    fn model_command(&self, cmd: &str) -> Option<String> {
        for _ in 0..20 {
            let r = self.request(&format!("usb {cmd}")).expect("usb model command");
            if r.contains("err busy") {
                self.run_cycles(500);
                continue;
            }
            return Some(r);
        }
        self.request(&format!("usb {cmd}")).ok()
    }

    fn set_device_power(&self, on: bool) -> Result<(), String> {
        let cmd = if on { "power on" } else { "power off" };
        let reply = self.model_command(cmd).ok_or_else(|| "no USB device model".to_string())?;
        if reply.starts_with("usb ok") {
            Ok(())
        } else {
            Err(reply)
        }
    }
}
