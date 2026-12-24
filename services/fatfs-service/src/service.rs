//! Xous service exposing a FAT volume to the standard library.
//!
//! Xous's `std::fs` client uses the same PDDB senres protocol and server name
//! (`_Plausibly Deniable Database_`) as the PDDB.  When this service owns that
//! name (the dabao console image does not include PDDB), clients can use
//! ordinary `std::fs::File`, `std::fs::read_dir`, `std::fs::metadata`, etc. on
//! FAT paths.  Paths are FAT-root-relative (`"dir/file.txt"` or
//! `"/dir/file.txt"`); the Xous std path splitter rejects `"/"` for read_dir,
//! so use `""` or `"."` for the root directory in `std::fs::read_dir`.

use std::collections::HashMap;

use block_device::{RemoteBlockDevice, USB_HOST_SERVER_NAME};
use xous::MemoryAddress;
use xous::MemorySize;

use crate::api::{FatCommand, OP_COMMAND, STD_FS_SERVER_NAME};
use crate::fat::{normalize_path, FatError, FatVolume};
use crate::senres::{self, Senres, SenresMut};

/// Return codes shared with the PDDB libstd ABI (see pddb/src/api.rs).
const RET_BASIS_LOST: usize = 2;
const RET_ACCESS_DENIED: usize = 3;
const RET_INTERNAL_ERROR: usize = 5;
const RET_DISK_FULL: usize = 6;

#[derive(Clone)]
struct OpenFile {
    path: String,
    offset: u64,
    len: u64,
}

struct State {
    volume: Option<FatVolume<RemoteBlockDevice>>,
    files: HashMap<Option<xous::PID>, Vec<Option<OpenFile>>>,
}

impl State {
    fn new() -> Self { Self { volume: None, files: HashMap::new() } }

    fn unmount_block_provider(&self) {
        if let Ok(mut dev) = RemoteBlockDevice::new(USB_HOST_SERVER_NAME) {
            let _ = dev.unmount();
        }
    }

    fn mount(&mut self, writable: bool) -> Result<String, FatError> {
        if self.volume.is_some() {
            self.volume = None;
            self.unmount_block_provider();
        }
        let mut dev = RemoteBlockDevice::new(USB_HOST_SERVER_NAME)
            .map_err(|e| FatError::Block(e))?;
        let _info = dev.mount(writable)?;
        match FatVolume::open(dev, writable) {
            Ok(vol) => {
                let info = vol.info().clone();
                let text = format!(
                    "FAT {} volume mounted ({}, cluster {} bytes, label {:?}, partition lba {} blocks {}, table {})",
                    info.fat_type,
                    if info.writable { "rw" } else { "ro" },
                    info.cluster_size,
                    info.volume_label,
                    info.partition_lba,
                    info.partition_blocks,
                    info.partition_table,
                );
                self.volume = Some(vol);
                Ok(text)
            }
            Err(e) => {
                self.unmount_block_provider();
                Err(e)
            }
        }
    }

    fn unmount(&mut self) -> bool {
        let had = self.volume.take().is_some();
        self.files.clear();
        self.unmount_block_provider();
        had
    }

    fn ensure_mounted(&mut self) -> Result<(), FatError> {
        if self.volume.is_some() {
            Ok(())
        } else {
            self.mount(false).map(|_| ())
        }
    }

    fn info_text(&mut self) -> Result<String, FatError> {
        self.ensure_mounted()?;
        let info = self.volume.as_ref().unwrap().info().clone();
        Ok(format!(
            "FAT {} volume ({}, cluster {} bytes, label {:?}, partition lba {} blocks {}, table {}, block size {})",
            info.fat_type,
            if info.writable { "rw" } else { "ro" },
            info.cluster_size,
            info.volume_label,
            info.partition_lba,
            info.partition_blocks,
            info.partition_table,
            info.block_size,
        ))
    }

    fn list_text(&mut self, path: &str) -> Result<String, FatError> {
        self.ensure_mounted()?;
        let entries = self.volume.as_ref().unwrap().list_dir(path)?;
        let mut out = String::new();
        for e in entries {
            use core::fmt::Write;
            if e.is_dir {
                let _ = writeln!(out, "<DIR>        {}", e.name);
            } else {
                let _ = writeln!(out, "{:10} {}", e.size, e.name);
            }
        }
        if out.is_empty() {
            out.push_str("(empty directories)\n");
        }
        Ok(out)
    }

    fn with_fds(&mut self, pid: Option<xous::PID>) -> &mut Vec<Option<OpenFile>> {
        self.files.entry(pid).or_default()
    }

    fn get_fd_mut(&mut self, pid: Option<xous::PID>, fd: usize) -> Result<&mut OpenFile, usize> {
        self.with_fds(pid)
            .get_mut(fd)
            .and_then(|f| f.as_mut())
            .ok_or(RET_BASIS_LOST)
    }

    fn close_fd(&mut self, pid: Option<xous::PID>, fd: usize) -> Result<(), usize> {
        let fds = self.with_fds(pid);
        if fd >= fds.len() || fds[fd].is_none() {
            return Err(RET_BASIS_LOST);
        }
        fds[fd] = None;
        Ok(())
    }
}

fn retcode_from_fat(e: &FatError) -> usize {
    match e {
        FatError::ReadOnly => RET_ACCESS_DENIED,
        FatError::Missing => RET_BASIS_LOST,
        FatError::Block(block_device::BlockError::NotFound)
        | FatError::Block(block_device::BlockError::NotMounted) => RET_BASIS_LOST,
        FatError::Block(block_device::BlockError::ReadOnly) => RET_ACCESS_DENIED,
        FatError::AlreadyExists | FatError::DirectoryNotEmpty => RET_DISK_FULL,
        FatError::IsDirectory | FatError::NotDirectory | FatError::InvalidPath => RET_ACCESS_DENIED,
        _ => RET_INTERNAL_ERROR,
    }
}

fn set_err(mem: &mut xous::MemoryMessage, rc: usize) {
    mem.offset = MemoryAddress::new(rc);
}

fn open_key(
    mem: &mut xous::MemoryMessage,
    state: &mut State,
    pid: Option<xous::PID>,
) -> Result<(), usize> {
    let (path, create_file, create_new, append, truncate) = {
        let backing = senres::Message::from_mut_slice(unsafe { mem.buf.as_slice_mut() })
            .map_err(|_| RET_INTERNAL_ERROR)?;
        let reader = backing.reader(*b"KyOQ").ok_or(RET_INTERNAL_ERROR)?;
        let path = reader.try_get_ref_from::<str>().map_err(|_| RET_INTERNAL_ERROR)?.to_string();
        let create_file = reader.try_get_from::<bool>().map_err(|_| RET_INTERNAL_ERROR)?;
        let _create_path = reader.try_get_from::<bool>().map_err(|_| RET_INTERNAL_ERROR)?;
        let create_new = reader.try_get_from::<bool>().map_err(|_| RET_INTERNAL_ERROR)?;
        let append = reader.try_get_from::<bool>().map_err(|_| RET_INTERNAL_ERROR)?;
        let truncate = reader.try_get_from::<bool>().map_err(|_| RET_INTERNAL_ERROR)?;
        let _alloc_hint = reader.try_get_from::<u64>().map_err(|_| RET_INTERNAL_ERROR)?;
        let _cb_sid = reader.try_get_from::<Option<[u32; 4]>>().map_err(|_| RET_INTERNAL_ERROR)?;
        (path, create_file, create_new, append, truncate)
    };
    let norm = normalize_path(&path).map_err(|e| retcode_from_fat(&e))?;
    state.ensure_mounted().map_err(|e| retcode_from_fat(&e))?;

    let (len, offset) = {
        let vol = state.volume.as_ref().unwrap();
        if create_file || create_new {
            let len = vol
                .create_file(&norm, create_new, truncate)
                .map_err(|e| retcode_from_fat(&e))?;
            (len, if append { len } else { 0 })
        } else {
            let st = vol.stat(&norm).map_err(|e| retcode_from_fat(&e))?;
            if st.is_dir {
                return Err(RET_ACCESS_DENIED);
            }
            (st.size, if append { st.size } else { 0 })
        }
    };

    let fd = {
        let fds = state.with_fds(pid);
        let mut slot = None;
        for (i, item) in fds.iter_mut().enumerate() {
            if item.is_none() {
                *item = Some(OpenFile { path: norm.clone(), offset, len });
                slot = Some(i);
                break;
            }
        }
        match slot {
            Some(i) => i,
            None => {
                fds.push(Some(OpenFile { path: norm.clone(), offset, len }));
                fds.len() - 1
            }
        }
    };

    let mut backing = senres::Message::from_mut_slice(unsafe { mem.buf.as_slice_mut() })
        .map_err(|_| RET_INTERNAL_ERROR)?;
    let mut writer = backing.writer(*b"KyOR").ok_or(RET_INTERNAL_ERROR)?;
    writer.append(fd as u16);
    writer.append(len);
    Ok(())
}

fn read_key(
    mem: &mut xous::MemoryMessage,
    state: &mut State,
    pid: Option<xous::PID>,
    fd: usize,
) -> Result<(), usize> {
    let (path, offset) = {
        let f = state.get_fd_mut(pid, fd)?;
        (f.path.clone(), f.offset)
    };
    let requested = mem.valid.map(|v| v.get()).unwrap_or(0).min(mem.buf.len());
    let n = {
        let vol = state.volume.as_ref().ok_or(RET_BASIS_LOST)?;
        let buf = unsafe { &mut mem.buf.as_slice_mut()[..requested] };
        vol.read_at(&path, offset, buf).map_err(|e| retcode_from_fat(&e))?
    };
    if let Ok(f) = state.get_fd_mut(pid, fd) {
        f.offset += n as u64;
    }
    mem.valid = MemorySize::new(n);
    Ok(())
}

fn write_key(
    mem: &mut xous::MemoryMessage,
    state: &mut State,
    pid: Option<xous::PID>,
    fd: usize,
) -> Result<(), usize> {
    let (path, offset) = {
        let f = state.get_fd_mut(pid, fd)?;
        (f.path.clone(), f.offset)
    };
    let length = mem.valid.map(|v| v.get()).unwrap_or(0).min(mem.buf.len());
    let n = {
        let vol = state.volume.as_ref().ok_or(RET_BASIS_LOST)?;
        let data = unsafe { &mem.buf.as_slice()[..length] };
        vol.write_at(&path, offset, data).map_err(|e| retcode_from_fat(&e))?
    };
    if let Ok(f) = state.get_fd_mut(pid, fd) {
        f.offset += n as u64;
        if f.len < f.offset {
            f.len = f.offset;
        }
    }
    mem.valid = MemorySize::new(n);
    Ok(())
}

fn seek_key(state: &mut State, pid: Option<xous::PID>, fd: usize, seek_type: usize, by_raw: u64) -> Result<u64, usize> {
    let by = by_raw as i64;
    let f = state.get_fd_mut(pid, fd)?;
    let base = match seek_type {
        0 => 0i64,
        1 => f.offset as i64,
        2 => f.len as i64,
        _ => return Err(RET_INTERNAL_ERROR),
    };
    let target = base.checked_add(by).ok_or(RET_BASIS_LOST)?;
    if target < 0 {
        return Err(RET_BASIS_LOST);
    }
    let target = target as u64;
    f.offset = target;
    Ok(target)
}

fn delete_key(mem: &mut xous::MemoryMessage, state: &mut State) -> Result<(), usize> {
    let path = {
        let backing = senres::Message::from_mut_slice(unsafe { mem.buf.as_slice_mut() })
            .map_err(|_| RET_INTERNAL_ERROR)?;
        let reader = backing.reader(*b"RmKQ").ok_or(RET_INTERNAL_ERROR)?;
        reader.try_get_ref_from::<str>().map_err(|_| RET_INTERNAL_ERROR)?.to_string()
    };
    state.ensure_mounted().map_err(|e| retcode_from_fat(&e))?;
    state
        .volume
        .as_ref()
        .ok_or(RET_BASIS_LOST)?
        .remove_file(&path)
        .map_err(|e| retcode_from_fat(&e))
}

fn create_dict(mem: &mut xous::MemoryMessage, state: &mut State) -> Result<(), usize> {
    let path = {
        let backing = senres::Message::from_mut_slice(unsafe { mem.buf.as_slice_mut() })
            .map_err(|_| RET_INTERNAL_ERROR)?;
        let reader = backing.reader(*b"NuDQ").ok_or(RET_INTERNAL_ERROR)?;
        reader.try_get_ref_from::<str>().map_err(|_| RET_INTERNAL_ERROR)?.to_string()
    };
    state.ensure_mounted().map_err(|e| retcode_from_fat(&e))?;
    state
        .volume
        .as_ref()
        .ok_or(RET_BASIS_LOST)?
        .create_dir(&path)
        .map_err(|e| retcode_from_fat(&e))
}

fn delete_dict(mem: &mut xous::MemoryMessage, state: &mut State) -> Result<(), usize> {
    let path = {
        let backing = senres::Message::from_mut_slice(unsafe { mem.buf.as_slice_mut() })
            .map_err(|_| RET_INTERNAL_ERROR)?;
        let reader = backing.reader(*b"RmDQ").ok_or(RET_INTERNAL_ERROR)?;
        reader.try_get_ref_from::<str>().map_err(|_| RET_INTERNAL_ERROR)?.to_string()
    };
    state.ensure_mounted().map_err(|e| retcode_from_fat(&e))?;
    state
        .volume
        .as_ref()
        .ok_or(RET_BASIS_LOST)?
        .remove_dir(&path)
        .map_err(|e| retcode_from_fat(&e))
}

fn stat_path(mem: &mut xous::MemoryMessage, state: &mut State) -> Result<(), usize> {
    let path = {
        let backing = senres::Message::from_mut_slice(unsafe { mem.buf.as_slice_mut() })
            .map_err(|_| RET_INTERNAL_ERROR)?;
        let reader = backing.reader(*b"StaQ").ok_or(RET_INTERNAL_ERROR)?;
        reader.try_get_ref_from::<str>().map_err(|_| RET_INTERNAL_ERROR)?.to_string()
    };
    let (kind, len) = if state.ensure_mounted().is_err() {
        (4u8, 0u64)
    } else {
        match state.volume.as_ref().unwrap().stat(&path) {
            Ok(st) => (if st.is_dir { 1u8 } else { 2u8 }, if st.is_dir { 0 } else { st.size }),
            Err(_) => (4u8, 0u64),
        }
    };
    let mut backing = senres::Message::from_mut_slice(unsafe { mem.buf.as_slice_mut() })
        .map_err(|_| RET_INTERNAL_ERROR)?;
    let mut writer = backing.writer(*b"StaR").ok_or(RET_INTERNAL_ERROR)?;
    writer.append(kind);
    writer.append(len);
    Ok(())
}

fn list_path(mem: &mut xous::MemoryMessage, state: &mut State) -> Result<(), usize> {
    let path = {
        let backing = senres::Message::from_mut_slice(unsafe { mem.buf.as_slice_mut() })
            .map_err(|_| RET_INTERNAL_ERROR)?;
        let reader = backing.reader(*b"PthQ").ok_or(RET_INTERNAL_ERROR)?;
        reader.try_get_ref_from::<str>().map_err(|_| RET_INTERNAL_ERROR)?.to_string()
    };
    state.ensure_mounted().map_err(|e| retcode_from_fat(&e))?;
    let entries = state
        .volume
        .as_ref()
        .ok_or(RET_BASIS_LOST)?
        .list_dir(&path)
        .map_err(|e| retcode_from_fat(&e))?;
    let mut backing = senres::Message::from_mut_slice(unsafe { mem.buf.as_slice_mut() })
        .map_err(|_| RET_INTERNAL_ERROR)?;
    let mut writer = backing.writer(*b"PthR").ok_or(RET_INTERNAL_ERROR)?;
    writer.append(entries.len() as u32);
    for e in &entries {
        writer.append(e.name.as_str());
        writer.append(if e.is_dir { 1u8 } else { 2u8 });
    }
    Ok(())
}

fn list_basis_like(mem: &mut xous::MemoryMessage, fourcc: [u8; 4]) -> Result<(), usize> {
    let mut backing = senres::Message::from_mut_slice(unsafe { mem.buf.as_slice_mut() })
        .map_err(|_| RET_INTERNAL_ERROR)?;
    let mut writer = backing.writer(fourcc).ok_or(RET_INTERNAL_ERROR)?;
    writer.append(0u32);
    Ok(())
}

fn process_command(state: &mut State, cmd: &str) -> FatCommand {
    let args: Vec<&str> = cmd.split_whitespace().collect();
    match args.as_slice() {
        [] | ["help"] => FatCommand::reply(
            true,
            "fat commands: fat info | fat mount [ro|rw] | fat unmount | fat ls [path]\n\
             std::fs paths are FAT-root-relative; use read_dir(\"\") for root in Xous",
        ),
        ["mount"] | ["mount", "ro"] => match state.mount(false) {
            Ok(text) => FatCommand::reply(true, text),
            Err(e) => FatCommand::reply(false, e.to_string()),
        },
        ["mount", "rw"] => match state.mount(true) {
            Ok(text) => FatCommand::reply(true, text),
            Err(e) => FatCommand::reply(false, e.to_string()),
        },
        ["unmount"] => {
            let had = state.unmount();
            FatCommand::reply(true, if had { "FAT volume unmounted" } else { "no FAT volume mounted" })
        }
        ["info"] | ["status"] => match state.info_text() {
            Ok(text) => FatCommand::reply(true, text),
            Err(e) => FatCommand::reply(false, e.to_string()),
        },
        ["ls", path @ ..] => {
            let path = path.join(" ");
            match state.list_text(&path) {
                Ok(text) => FatCommand::reply(true, text),
                Err(e) => FatCommand::reply(false, e.to_string()),
            }
        }
        _ => FatCommand::reply(false, format!("unknown fat command '{}'", cmd)),
    }
}

fn handle_message(mut msg: xous::MessageEnvelope, state: &mut State) {
    let op = (msg.body.id() & 0xffff) as u32;
    let pid = msg.sender.pid();
    match op {
        OP_COMMAND => {
            let mem = match msg.body.memory_message_mut() {
                Some(m) => m,
                None => return,
            };
            let mut buf = unsafe { xous_ipc::Buffer::from_memory_message_mut(mem) };
            let req = match buf.to_original::<FatCommand, _>() {
                Ok(r) => r,
                Err(e) => {
                    log::error!("fatfs command decode: {e:?}");
                    return;
                }
            };
            let reply = process_command(state, &req.cmd);
            if let Err(e) = buf.replace(reply) {
                log::error!("fatfs command reply: {e:?}");
            }
        }
        34 => {
            // CloseKeyStd
            let fd = ((msg.body.id() >> 16) & 0xffff) as usize;
            let result = state.close_fd(pid, fd);
            if msg.body.is_blocking() {
                let _ = match result {
                    Ok(()) => xous::return_scalar2(msg.sender, 0, 0),
                    Err(e) => xous::return_scalar(msg.sender, e),
                };
            }
        }
        39 => {
            // SeekKeyStd
            let fd = ((msg.body.id() >> 16) & 0xffff) as usize;
            if let Some(scalar) = msg.body.scalar_message() {
                let seek_by = (((scalar.arg3 as u32) as u64) << 32) | ((scalar.arg2 as u32) as u64);
                let result = seek_key(state, pid, fd, scalar.arg1, seek_by);
                if msg.body.is_blocking() {
                    let _ = match result {
                        Ok(offset) => xous::return_scalar2(msg.sender, offset as usize, (offset >> 32) as usize),
                        Err(e) => xous::return_scalar(msg.sender, e),
                    };
                }
            }
        }
        30 | 31 | 32 | 35 | 37 | 38 | 40 | 41 | 26 | 28 | 29 | 36 => {
            let fd = ((msg.body.id() >> 16) & 0xffff) as usize;
            if let Some(mem) = msg.body.memory_message_mut() {
                mem.offset = None;
                let result = match op {
                    30 => open_key(mem, state, pid),
                    31 => read_key(mem, state, pid, fd),
                    32 => write_key(mem, state, pid, fd),
                    35 => delete_key(mem, state),
                    37 => list_path(mem, state),
                    38 => stat_path(mem, state),
                    40 => create_dict(mem, state),
                    41 => delete_dict(mem, state),
                    26 => list_basis_like(mem, *b"basR"),
                    28 => list_basis_like(mem, *b"LiDR"),
                    29 => list_basis_like(mem, *b"LiKR"),
                    36 => {
                        mem.valid = MemorySize::new(0);
                        Ok(())
                    }
                    _ => Err(RET_INTERNAL_ERROR),
                };
                if let Err(e) = result {
                    set_err(mem, e);
                }
            }
        }
        _ => {
            log::debug!("fatfs service: unhandled opcode {op} id {:#x}", msg.body.id());
            if let Some(scalar) = msg.body.scalar_message() {
                if msg.body.is_blocking() {
                    let _ = xous::return_scalar(msg.sender, RET_INTERNAL_ERROR);
                }
                let _ = scalar;
            }
        }
    }
}

pub fn run() -> ! {
    log_server::init_wait().unwrap();
    log::set_max_level(log::LevelFilter::Info);
    log::info!("fatfs-service PID {}", xous::process::id());

    let xns = xous_names::XousNames::new().unwrap();
    let sid = match xns.register_name(STD_FS_SERVER_NAME, None) {
        Ok(sid) => sid,
        Err(e) => {
            log::error!(
                "fatfs-service: cannot register std::fs server name {} ({e:?}); \
                 is PDDB already running? A VFS dispatcher is needed to run both providers",
                STD_FS_SERVER_NAME
            );
            std::thread::sleep(std::time::Duration::from_millis(1000));
            std::process::exit(1);
        }
    };
    log::info!("fatfs-service registered as {} (std::fs provider)", STD_FS_SERVER_NAME);

    let mut state = State::new();
    loop {
        let msg = xous::receive_message(sid).expect("fatfs receive failed");
        handle_message(msg, &mut state);
    }
}
