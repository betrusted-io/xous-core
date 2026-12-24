//! `fat` console command: management via fatfs-service plus a real `std::fs`
//! read/list demo over the mounted FAT disk.

use core::fmt::Write;
use std::io::Read;
use std::time::Instant;

use crate::{CommonEnv, ShellCmdApi};

const BENCH_CHUNK: usize = 4096;
const BENCH_DEFAULT_SIZE: usize = 100 * 1024;

/// Small deterministic PRNG used to generate and re-generate the benchmark
/// file without keeping a 100 KiB comparison buffer on the host or device.
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self { Self { state: seed } }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let word = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&word[..chunk.len()]);
        }
    }
}

fn parse_size(s: &str) -> Option<usize> {
    let (digits, mult) = if let Some(v) = s.strip_suffix('k').or_else(|| s.strip_suffix('K')) {
        (v, 1024usize)
    } else if let Some(v) = s.strip_suffix('m').or_else(|| s.strip_suffix('M')) {
        (v, 1024usize * 1024)
    } else {
        (s, 1)
    };
    digits.parse::<usize>().ok().and_then(|n| n.checked_mul(mult))
}

fn parse_seed(s: &str) -> Option<u64> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

fn run_bench(env: &mut CommonEnv, xns: &xous_names::XousNames, args: &[&str]) -> Result<String, String> {
    let size = match args.get(0) {
        Some(s) => parse_size(s).ok_or_else(|| format!("bad size '{s}'"))?,
        None => BENCH_DEFAULT_SIZE,
    };
    if size == 0 {
        return Err("size must be greater than zero".to_string());
    }
    let seed = match args.get(1) {
        Some(s) => parse_seed(s).ok_or_else(|| format!("bad seed '{s}'"))?,
        None => env.trng.get_u64().map_err(|e| format!("TRNG: {e:?}"))?,
    };

    // The volume must be writable before std::fs opens test.txt for creation.
    // Reuse an already-rw mount: re-mounting a USB MSC device for every
    // benchmark run is slow and needlessly exercises device re-enumeration.
    let already_rw = matches!(
        fatfs_service::api::client_command(xns, "info"),
        Ok(r) if r.ok && r.text.contains("(rw,")
    );
    if !already_rw {
        match fatfs_service::api::client_command(xns, "mount rw") {
            Ok(r) if r.ok => {}
            Ok(r) => return Err(format!("mount rw: {}", r.text)),
            Err(e) => return Err(format!("mount rw: {e}")),
        }
    }

    let mut prng = SplitMix64::new(seed);
    let mut write_buf = vec![0u8; BENCH_CHUNK];
    let write_start = Instant::now();
    let write_result = (|| -> Result<(), String> {
        let mut file = std::fs::File::create("test.txt").map_err(|e| format!("create test.txt: {e}"))?;
        let mut left = size;
        while left > 0 {
            let n = left.min(write_buf.len());
            prng.fill(&mut write_buf[..n]);
            std::io::Write::write_all(&mut file, &write_buf[..n])
                .map_err(|e| format!("write test.txt at offset {}: {e}", size - left))?;
            left -= n;
        }
        Ok(())
    })();
    let write_ms = write_start.elapsed().as_millis() as u64;
    write_result?;

    let mut read_buf = vec![0u8; BENCH_CHUNK];
    let mut check_buf = vec![0u8; BENCH_CHUNK];
    let mut verify_prng = SplitMix64::new(seed);
    let read_start = Instant::now();
    let read_result = (|| -> Result<(), String> {
        let mut file = std::fs::File::open("test.txt").map_err(|e| format!("open test.txt: {e}"))?;
        let actual = file.metadata().map(|m| m.len()).map_err(|e| format!("stat test.txt: {e}"))?;
        if actual != size as u64 {
            return Err(format!("size mismatch: wrote {size}, file reports {actual}"));
        }
        let mut left = size;
        while left > 0 {
            let n = left.min(read_buf.len());
            let mut got = 0;
            while got < n {
                let r = file
                    .read(&mut read_buf[got..n])
                    .map_err(|e| format!("read test.txt at offset {}: {e}", size - left))?;
                if r == 0 {
                    return Err(format!("short read at offset {}", size - left));
                }
                got += r;
            }
            verify_prng.fill(&mut check_buf[..n]);
            if read_buf[..n] != check_buf[..n] {
                let off =
                    read_buf[..n].iter().zip(check_buf[..n].iter()).position(|(a, b)| a != b).unwrap_or(0);
                return Err(format!(
                    "data mismatch at offset {}: got {:02x}, expected {:02x}",
                    size - left + off,
                    read_buf[off],
                    check_buf[off]
                ));
            }
            left -= n;
        }
        let mut extra = [0u8; 1];
        if file.read(&mut extra).map_err(|e| format!("read EOF: {e}"))? != 0 {
            return Err("file has trailing bytes beyond expected size".to_string());
        }
        Ok(())
    })();
    let read_ms = read_start.elapsed().as_millis() as u64;
    read_result?;

    let w_kib_s = (size as u64 * 1000) / (write_ms.max(1) * 1024);
    let r_kib_s = (size as u64 * 1000) / (read_ms.max(1) * 1024);
    Ok(format!(
        "fat bench: test.txt {size} bytes seed=0x{seed:016x}\nwrite: {write_ms} ms ({w_kib_s} KiB/s)\nread+verify: {read_ms} ms ({r_kib_s} KiB/s)\nPASS"
    ))
}

pub struct Fat;

impl Fat {
    pub fn new() -> Self { Fat }
}

fn root_relative(path: &str) -> String {
    let trimmed = path.trim().trim_matches('/');
    if trimmed == "." { String::new() } else { trimmed.to_string() }
}

impl<'a> ShellCmdApi<'a> for Fat {
    cmd_api!(fat);

    fn process(&mut self, args: String, env: &mut CommonEnv) -> Result<Option<String>, xous::Error> {
        let args = args.trim();
        let sub: Vec<&str> = args.split_whitespace().collect();
        if sub.is_empty() || sub[0] == "help" {
            return Ok(Some(
                "fat commands: fat info | fat mount [ro|rw] | fat unmount | fat ls [path] | fat stat <path> | fat read <path> [limit] | fat bench [size [seed]]".to_string(),
            ));
        }
        let xns = xous_names::XousNames::new().unwrap();
        match sub[0] {
            "info" | "mount" | "unmount" => {
                let cmd = match sub.as_slice() {
                    ["mount", "rw"] => "mount rw".to_string(),
                    ["mount", "ro"] | ["mount"] => "mount ro".to_string(),
                    ["unmount"] => "unmount".to_string(),
                    _ => "info".to_string(),
                };
                match fatfs_service::api::client_command(&xns, &cmd) {
                    Ok(reply) => {
                        if reply.ok {
                            Ok(Some(reply.text))
                        } else {
                            Ok(Some(format!("ERROR: {}", reply.text)))
                        }
                    }
                    Err(e) => Ok(Some(format!("ERROR: {e}"))),
                }
            }
            "ls" => {
                let path = root_relative(&sub[1..].join(" "));
                let dir = if path.is_empty() { "".to_string() } else { path };
                let entries = match std::fs::read_dir(&dir) {
                    Ok(e) => e,
                    Err(e) => return Ok(Some(format!("ERROR: read_dir({dir:?}): {e}"))),
                };
                let mut rows: Vec<(bool, u64, String)> = Vec::new();
                for entry in entries {
                    match entry {
                        Ok(entry) => {
                            let name = entry.file_name().to_string_lossy().to_string();
                            let meta = std::fs::metadata(entry.path());
                            match meta {
                                Ok(meta) => rows.push((meta.is_dir(), meta.len(), name)),
                                Err(e) => rows.push((false, 0, format!("{name} (stat error: {e})"))),
                            }
                        }
                        Err(e) => return Ok(Some(format!("ERROR: read_dir entry: {e}"))),
                    }
                }
                rows.sort_by(|a, b| a.2.to_ascii_lowercase().cmp(&b.2.to_ascii_lowercase()));
                let mut out = String::new();
                for (is_dir, len, name) in rows {
                    if is_dir {
                        let _ = writeln!(out, "<DIR>        {name}/");
                    } else {
                        let _ = writeln!(out, "{len:10} {name}");
                    }
                }
                if out.is_empty() {
                    out.push_str("(empty directory)");
                }
                Ok(Some(out))
            }
            "stat" => {
                let raw = sub[1..].join(" ");
                if raw.is_empty() {
                    return Ok(Some("usage: fat stat <path>".to_string()));
                }
                let path = root_relative(&raw);
                match std::fs::metadata(&path) {
                    Ok(meta) => {
                        if meta.is_dir() {
                            Ok(Some(format!(
                                "FAT directory {} (size {} (FAT dir entries report 0))",
                                if path.is_empty() { "/" } else { &path },
                                meta.len()
                            )))
                        } else {
                            Ok(Some(format!("FAT file {}: size={} bytes", path, meta.len())))
                        }
                    }
                    Err(e) => Ok(Some(format!("ERROR: metadata({path:?}): {e}"))),
                }
            }
            "read" => {
                let raw = sub[1..].join(" ");
                let mut parts = raw.split_whitespace();
                let raw_path = parts.next().unwrap_or("");
                if raw_path.is_empty() {
                    return Ok(Some("usage: fat read <path> [limit]".to_string()));
                }
                let limit: usize = parts.next().and_then(|s| s.parse().ok()).unwrap_or(512);
                let path = root_relative(raw_path);
                let mut file = match std::fs::File::open(&path) {
                    Ok(f) => f,
                    Err(e) => return Ok(Some(format!("ERROR: open({path:?}): {e}"))),
                };
                let size = file.metadata().map(|m| m.len()).unwrap_or(0);
                let mut buf = Vec::new();
                if let Err(e) = file.by_ref().take(limit as u64).read_to_end(&mut buf) {
                    return Ok(Some(format!("ERROR: read({path:?}): {e}")));
                }
                let mut out = format!("FAT read {path}: size={size}, read={} bytes\n", buf.len());
                match std::str::from_utf8(&buf) {
                    Ok(s) => {
                        out.push_str(s);
                        if size as usize > buf.len() {
                            out.push_str("\n... (truncated)");
                        }
                    }
                    Err(_) => {
                        for chunk in buf.chunks(16) {
                            for b in chunk {
                                let _ = write!(out, "{b:02x} ");
                            }
                            let _ = writeln!(out);
                        }
                    }
                }
                Ok(Some(out))
            }
            "bench" => match run_bench(env, &xns, &sub[1..]) {
                Ok(text) => Ok(Some(text)),
                Err(e) => Ok(Some(format!("ERROR: {e}"))),
            },
            other => Ok(Some(format!("unknown fat subcommand '{other}'; try 'fat help'"))),
        }
    }
}
