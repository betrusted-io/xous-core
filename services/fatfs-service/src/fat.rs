//! FAT volume layer built on the generic block-device trait.
//!
//! The `fatfs` crate (rafalh/rust-fatfs) provides the on-disk FAT12/16/32
//! parser, LFN support, and file/directory operations.  This module adapts our
//! synchronous [`BlockDevice`] to `fatfs`'s `Read + Write + Seek` storage
//! traits, wraps the filesystem in a small path-oriented API, and handles MBR
//! partition windows so services above do not need to know whether the disk is
//! a superfloppy or a partitioned volume.

use core::fmt;

use block_device::{BlockDevice, BlockError, BLOCK_SIZE};
use fatfs::{Read as FatRead, Seek as FatSeek, SeekFrom as FatSeekFrom, Write as FatWrite};

#[derive(Debug)]
pub struct StorageError(pub BlockError);

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl fatfs::IoError for StorageError {
    fn is_interrupted(&self) -> bool { false }
    fn new_unexpected_eof_error() -> Self {
        StorageError(BlockError::Io("unexpected end of FAT storage".to_string()))
    }
    fn new_write_zero_error() -> Self {
        StorageError(BlockError::Io("write returned zero bytes".to_string()))
    }
}

#[derive(Debug)]
pub enum FatError {
    Block(BlockError),
    Missing,
    IsDirectory,
    NotDirectory,
    AlreadyExists,
    DirectoryNotEmpty,
    ReadOnly,
    InvalidPath,
    Corrupted(String),
    Unsupported(String),
    Io(String),
}

impl fmt::Display for FatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FatError::Block(e) => write!(f, "{e}"),
            FatError::Missing => write!(f, "file or directory not found"),
            FatError::IsDirectory => write!(f, "path is a directory"),
            FatError::NotDirectory => write!(f, "path is not a directory"),
            FatError::AlreadyExists => write!(f, "file or directory already exists"),
            FatError::DirectoryNotEmpty => write!(f, "directory is not empty"),
            FatError::ReadOnly => write!(f, "volume is mounted read-only"),
            FatError::InvalidPath => write!(f, "invalid FAT path"),
            FatError::Corrupted(s) => write!(f, "corrupted FAT filesystem: {s}"),
            FatError::Unsupported(s) => write!(f, "unsupported FAT operation: {s}"),
            FatError::Io(s) => write!(f, "FAT I/O error: {s}"),
        }
    }
}

impl std::error::Error for FatError {}

impl From<BlockError> for FatError {
    fn from(e: BlockError) -> Self { FatError::Block(e) }
}

fn map_fs_error(e: fatfs::Error<StorageError>) -> FatError {
    match e {
        fatfs::Error::Io(StorageError(err)) => match err {
            BlockError::ReadOnly => FatError::ReadOnly,
            BlockError::Io(s) => FatError::Io(s),
            other => FatError::Block(other),
        },
        fatfs::Error::NotFound => FatError::Missing,
        fatfs::Error::AlreadyExists => FatError::AlreadyExists,
        fatfs::Error::DirectoryIsNotEmpty => FatError::DirectoryNotEmpty,
        fatfs::Error::InvalidInput | fatfs::Error::InvalidFileNameLength
        | fatfs::Error::UnsupportedFileNameCharacter => FatError::InvalidPath,
        fatfs::Error::CorruptedFileSystem => FatError::Corrupted("invalid FAT structures".to_string()),
        fatfs::Error::NotEnoughSpace => FatError::Io("not enough free space".to_string()),
        fatfs::Error::UnexpectedEof | fatfs::Error::WriteZero => {
            FatError::Io("unexpected end of storage".to_string())
        }
        _ => FatError::Io("unclassified FAT error".to_string()),
    }
}

/// A `fatfs` storage adapter over a whole-disk block device limited to a
/// partition window.  Writes are write-through so a directory entry update is
/// visible to a subsequent read without a separate cache flush.
pub struct BlockStorage<B: BlockDevice> {
    dev: B,
    base_lba: u64,
    blocks: u64,
    pos: u64,
    cache: [u8; BLOCK_SIZE],
    cached_lba: Option<u64>,
}

impl<B: BlockDevice> BlockStorage<B> {
    pub fn new(dev: B, base_lba: u64, blocks: u64) -> Result<Self, FatError> {
        if dev.block_size() != BLOCK_SIZE {
            return Err(FatError::Unsupported(format!("block size {} (want {BLOCK_SIZE})", dev.block_size())));
        }
        Ok(Self {
            dev,
            base_lba,
            blocks,
            pos: 0,
            cache: [0u8; BLOCK_SIZE],
            cached_lba: None,
        })
    }

    fn byte_len(&self) -> u64 { self.blocks.saturating_mul(BLOCK_SIZE as u64) }

    fn load_sector(&mut self, rel_lba: u64) -> Result<(), StorageError> {
        if self.cached_lba != Some(rel_lba) {
            if rel_lba >= self.blocks {
                return Err(StorageError(BlockError::OutOfRange));
            }
            self.dev
                .read_block(self.base_lba + rel_lba, &mut self.cache)
                .map_err(StorageError)?;
            self.cached_lba = Some(rel_lba);
        }
        Ok(())
    }
}

impl<B: BlockDevice> fatfs::IoBase for BlockStorage<B> {
    type Error = StorageError;
}

impl<B: BlockDevice> FatRead for BlockStorage<B> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let len = self.byte_len();
        if self.pos >= len || buf.is_empty() {
            return Ok(0);
        }
        let n = (buf.len() as u64).min(len - self.pos) as usize;
        let mut done = 0;
        while done < n {
            let rel_lba = self.pos / BLOCK_SIZE as u64;
            let off = (self.pos % BLOCK_SIZE as u64) as usize;
            self.load_sector(rel_lba)?;
            let chunk = (n - done).min(BLOCK_SIZE - off);
            buf[done..done + chunk].copy_from_slice(&self.cache[off..off + chunk]);
            done += chunk;
            self.pos += chunk as u64;
        }
        Ok(done)
    }
}

impl<B: BlockDevice> FatWrite for BlockStorage<B> {
    fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        if !self.dev.is_writable() {
            return Err(StorageError(BlockError::ReadOnly));
        }
        let len = self.byte_len();
        if self.pos.saturating_add(buf.len() as u64) > len {
            return Err(StorageError(BlockError::OutOfRange));
        }
        let mut done = 0;
        while done < buf.len() {
            let rel_lba = self.pos / BLOCK_SIZE as u64;
            let off = (self.pos % BLOCK_SIZE as u64) as usize;
            let chunk = (buf.len() - done).min(BLOCK_SIZE - off);
            // A full-sector write does not need the old contents; avoid a
            // read-modify-write READ(10) for every sequential data sector.
            if off != 0 || chunk != BLOCK_SIZE {
                self.load_sector(rel_lba)?;
            }
            self.cache[off..off + chunk].copy_from_slice(&buf[done..done + chunk]);
            self.dev
                .write_block(self.base_lba + rel_lba, &self.cache)
                .map_err(StorageError)?;
            self.cached_lba = Some(rel_lba);
            done += chunk;
            self.pos += chunk as u64;
        }
        Ok(done)
    }

    fn flush(&mut self) -> Result<(), Self::Error> { Ok(()) }
}

impl<B: BlockDevice> FatSeek for BlockStorage<B> {
    fn seek(&mut self, pos: FatSeekFrom) -> Result<u64, Self::Error> {
        let len = self.byte_len();
        let new_pos = match pos {
            FatSeekFrom::Start(p) => Some(p),
            FatSeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
            FatSeekFrom::End(delta) => len.checked_add_signed(delta),
        };
        let new_pos = new_pos.filter(|p| *p <= len).ok_or(StorageError(BlockError::OutOfRange))?;
        self.pos = new_pos;
        Ok(new_pos)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStat {
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct DirEntryInfo {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct VolumeInfo {
    pub fat_type: &'static str,
    pub cluster_size: u32,
    pub volume_label: String,
    pub block_size: u32,
    pub partition_lba: u64,
    pub partition_blocks: u64,
    pub has_mbr: bool,
    pub partition_table: &'static str,
    pub writable: bool,
}

const FAT_PARTITION_TYPES: &[u8] = &[0x01, 0x04, 0x06, 0x0B, 0x0C, 0x0E];

pub fn normalize_path(path: &str) -> Result<String, FatError> {
    if path.starts_with(':') {
        return Err(FatError::InvalidPath);
    }
    let mut parts = Vec::new();
    for component in path.split(['/', '\\']) {
        match component {
            "" | "." => {}
            ".." => return Err(FatError::InvalidPath),
            name => {
                if name.contains(':') {
                    return Err(FatError::InvalidPath);
                }
                parts.push(name);
            }
        }
    }
    Ok(parts.join("/"))
}

fn split_parent(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some((parent, name)) => (parent, name),
        None => ("", path),
    }
}

fn plausible_bpb(block: &[u8]) -> bool {
    if block.len() < 512 || block[510] != 0x55 || block[511] != 0xAA {
        return false;
    }
    let bytes_per_sector = u16::from_le_bytes([block[11], block[12]]);
    let sectors_per_cluster = block[13];
    let reserved = u16::from_le_bytes([block[14], block[15]]);
    let fats = block[16];
    bytes_per_sector == 512
        && sectors_per_cluster != 0
        && sectors_per_cluster.is_power_of_two()
        && reserved > 0
        && (fats == 1 || fats == 2)
}

fn is_protective_mbr(block0: &[u8]) -> bool {
    if block0[510] != 0x55 || block0[511] != 0xAA {
        return false;
    }
    (0..4).any(|i| {
        let ptype = block0[446 + i * 16 + 4];
        ptype == 0xEE
    })
}

/// Locate the first GPT partition whose first sector looks like a FAT BPB.
/// EFI System and Microsoft Basic Data partition types are preferred, but a
/// plausible FAT boot sector is accepted for any non-empty partition type so
/// vendor-formatted disks with unusual type GUIDs still work.
fn find_gpt_fat_partition<B: BlockDevice>(
    dev: &B,
    total_blocks: u64,
) -> Result<Option<(u64, u64)>, FatError> {
    const EFI_SYSTEM: [u8; 16] = [
        0x28, 0x73, 0x2A, 0xC1, 0x1D, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B,
    ];
    const MS_BASIC_DATA: [u8; 16] = [
        0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7,
    ];
    let mut hdr = [0u8; BLOCK_SIZE];
    if total_blocks < 2 {
        return Ok(None);
    }
    dev.read_block(1, &mut hdr)?;
    if &hdr[0..8] != b"EFI PART" {
        return Ok(None);
    }
    let header_size = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
    if header_size < 92 || header_size > BLOCK_SIZE {
        return Err(FatError::Corrupted("invalid GPT header size".to_string()));
    }
    let entry_lba = u64::from_le_bytes(hdr[72..80].try_into().unwrap());
    let entry_count = u32::from_le_bytes(hdr[80..84].try_into().unwrap()) as usize;
    let entry_size = u32::from_le_bytes(hdr[84..88].try_into().unwrap()) as usize;
    if entry_lba == 0 || entry_size < 128 || entry_size > BLOCK_SIZE || entry_count == 0 || entry_count > 4096 {
        return Err(FatError::Corrupted("invalid GPT partition table".to_string()));
    }
    let per_block = BLOCK_SIZE / entry_size;
    if per_block == 0 {
        return Err(FatError::Corrupted("unsupported GPT entry size".to_string()));
    }
    let mut entry_block = [0u8; BLOCK_SIZE];
    let mut fallback: Option<(u64, u64)> = None;
    let mut loaded_block: Option<u64> = None;
    for idx in 0..entry_count {
        let block = entry_lba + (idx / per_block) as u64;
        let within = (idx % per_block) * entry_size;
        if loaded_block != Some(block) {
            if block >= total_blocks {
                break;
            }
            dev.read_block(block, &mut entry_block)?;
            loaded_block = Some(block);
        }
        let e = &entry_block[within..within + entry_size];
        if e[0..16].iter().all(|&b| b == 0) {
            continue;
        }
        let first_lba = u64::from_le_bytes(e[32..40].try_into().unwrap());
        let last_lba = u64::from_le_bytes(e[40..48].try_into().unwrap());
        if first_lba == 0 || last_lba < first_lba {
            continue;
        }
        let blocks = last_lba - first_lba + 1;
        if first_lba.saturating_add(blocks) > total_blocks {
            continue;
        }
        let mut probe = [0u8; BLOCK_SIZE];
        if dev.read_block(first_lba, &mut probe).is_err() || !plausible_bpb(&probe) {
            continue;
        }
        let ptype = &e[0..16];
        if ptype == EFI_SYSTEM || ptype == MS_BASIC_DATA {
            return Ok(Some((first_lba, blocks)));
        }
        if fallback.is_none() {
            fallback = Some((first_lba, blocks));
        }
    }
    Ok(fallback)
}

/// Mounted FAT volume.  All path arguments are FAT-root-relative; leading and
/// trailing slashes are accepted by [`normalize_path`].
pub struct FatVolume<B: BlockDevice> {
    fs: fatfs::FileSystem<BlockStorage<B>>,
    info: VolumeInfo,
}

impl<B: BlockDevice> FatVolume<B> {
    pub fn open(dev: B, writable: bool) -> Result<Self, FatError> {
        if dev.block_size() != BLOCK_SIZE {
            return Err(FatError::Unsupported(format!("block size {} (want {BLOCK_SIZE})", dev.block_size())));
        }
        let total_blocks = dev.block_count();
        if total_blocks < 2 {
            return Err(FatError::Corrupted("device too small".to_string()));
        }
        let mut block0 = [0u8; BLOCK_SIZE];
        dev.read_block(0, &mut block0)?;

        let (has_mbr, partition_table, base_lba, blocks) = if plausible_bpb(&block0) {
            (false, "none", 0u64, total_blocks)
        } else if block0[510] == 0x55 && block0[511] == 0xAA {
            if is_protective_mbr(&block0) {
                match find_gpt_fat_partition(&dev, total_blocks)? {
                    Some((lba, sectors)) => (true, "GPT", lba, sectors),
                    None => {
                        return Err(FatError::Unsupported(
                            "no FAT partition in GPT partition table".to_string(),
                        ));
                    }
                }
            } else {
                let mut chosen = None;
                for i in 0..4 {
                    let off = 446 + i * 16;
                    let ptype = block0[off + 4];
                    let lba = u32::from_le_bytes([block0[off + 8], block0[off + 9], block0[off + 10], block0[off + 11]]) as u64;
                    let sectors = u32::from_le_bytes([
                        block0[off + 12],
                        block0[off + 13],
                        block0[off + 14],
                        block0[off + 15],
                    ]) as u64;
                    if FAT_PARTITION_TYPES.contains(&ptype) && lba > 0 && sectors > 0 {
                        if lba.saturating_add(sectors) <= total_blocks {
                            chosen = Some((lba, sectors));
                            break;
                        }
                    }
                }
                let (lba, sectors) = chosen.map_or_else(
                    || Err(FatError::Unsupported("no FAT partition in MBR".to_string())),
                    Ok,
                )?;
                (true, "MBR", lba, sectors)
            }
        } else {
            return Err(FatError::Unsupported("no FAT BPB or MBR partition table".to_string()));
        };

        let storage = BlockStorage::new(dev, base_lba, blocks)?;
        let fs = fatfs::FileSystem::new(storage, fatfs::FsOptions::new()).map_err(map_fs_error)?;
        let fat_type = match fs.fat_type() {
            fatfs::FatType::Fat12 => "FAT12",
            fatfs::FatType::Fat16 => "FAT16",
            fatfs::FatType::Fat32 => "FAT32",
        };
        let info = VolumeInfo {
            fat_type,
            cluster_size: fs.cluster_size(),
            volume_label: fs.volume_label(),
            block_size: BLOCK_SIZE as u32,
            partition_lba: base_lba,
            partition_blocks: blocks,
            has_mbr,
            partition_table,
            writable,
        };
        Ok(Self { fs, info })
    }

    pub fn info(&self) -> &VolumeInfo { &self.info }

    pub fn fat_type(&self) -> &'static str { self.info.fat_type }

    fn find_entry(&self, path: &str) -> Result<Option<FileStat>, FatError> {
        if path.is_empty() {
            return Ok(Some(FileStat { is_dir: true, size: 0 }));
        }
        let (parent, name) = split_parent(path);
        let dir = if parent.is_empty() {
            self.fs.root_dir()
        } else {
            self.fs.root_dir().open_dir(parent).map_err(map_fs_error)?
        };
        for entry in dir.iter() {
            let entry = entry.map_err(map_fs_error)?;
            if entry.file_name().eq_ignore_ascii_case(name) {
                return Ok(Some(FileStat { is_dir: entry.is_dir(), size: entry.len() }));
            }
        }
        Ok(None)
    }

    pub fn stat(&self, path: &str) -> Result<FileStat, FatError> {
        let path = normalize_path(path)?;
        self.find_entry(&path)?.ok_or(FatError::Missing)
    }

    pub fn list_dir(&self, path: &str) -> Result<Vec<DirEntryInfo>, FatError> {
        let path = normalize_path(path)?;
        let dir = if path.is_empty() {
            self.fs.root_dir()
        } else {
            let st = self.find_entry(&path)?.ok_or(FatError::Missing)?;
            if !st.is_dir {
                return Err(FatError::NotDirectory);
            }
            self.fs.root_dir().open_dir(&path).map_err(map_fs_error)?
        };
        let mut out = Vec::new();
        for entry in dir.iter() {
            let entry = entry.map_err(map_fs_error)?;
            let name = entry.file_name();
            if name == "." || name == ".." {
                continue;
            }
            out.push(DirEntryInfo {
                name,
                is_dir: entry.is_dir(),
                size: entry.len(),
            });
        }
        out.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
        Ok(out)
    }

    pub fn read_at(&self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, FatError> {
        let path = normalize_path(path)?;
        if path.is_empty() {
            return Err(FatError::IsDirectory);
        }
        let st = self.find_entry(&path)?.ok_or(FatError::Missing)?;
        if st.is_dir {
            return Err(FatError::IsDirectory);
        }
        if buf.is_empty() || offset >= st.size {
            return Ok(0);
        }
        let mut file = self.fs.root_dir().open_file(&path).map_err(map_fs_error)?;
        file.seek(FatSeekFrom::Start(offset)).map_err(map_fs_error)?;
        let limit = (st.size - offset).min(buf.len() as u64) as usize;
        let n = file.read(&mut buf[..limit]).map_err(map_fs_error)?;
        Ok(n)
    }

    fn require_writable(&self) -> Result<(), FatError> {
        if !self.info.writable {
            Err(FatError::ReadOnly)
        } else {
            Ok(())
        }
    }

    pub fn create_file(&self, path: &str, create_new: bool, truncate: bool) -> Result<u64, FatError> {
        self.require_writable()?;
        let path = normalize_path(path)?;
        if path.is_empty() {
            return Err(FatError::IsDirectory);
        }
        let existing = self.find_entry(&path)?;
        if create_new && existing.is_some() {
            return Err(FatError::AlreadyExists);
        }
        if let Some(st) = existing {
            if st.is_dir {
                return Err(FatError::IsDirectory);
            }
            if truncate {
                let mut file = self.fs.root_dir().open_file(&path).map_err(map_fs_error)?;
                file.truncate().map_err(map_fs_error)?;
                file.flush().map_err(map_fs_error)?;
                return Ok(0);
            }
            return Ok(st.size);
        }
        let mut file = self.fs.root_dir().create_file(&path).map_err(map_fs_error)?;
        file.flush().map_err(map_fs_error)?;
        Ok(0)
    }

    pub fn write_at(&self, path: &str, offset: u64, data: &[u8]) -> Result<usize, FatError> {
        self.require_writable()?;
        let path = normalize_path(path)?;
        if path.is_empty() {
            return Err(FatError::IsDirectory);
        }
        let st = self.find_entry(&path)?.ok_or(FatError::Missing)?;
        if st.is_dir {
            return Err(FatError::IsDirectory);
        }
        let mut file = self.fs.root_dir().open_file(&path).map_err(map_fs_error)?;
        file.seek(FatSeekFrom::Start(offset)).map_err(map_fs_error)?;
        let n = file.write(data).map_err(map_fs_error)?;
        file.flush().map_err(map_fs_error)?;
        Ok(n)
    }

    pub fn create_dir(&self, path: &str) -> Result<(), FatError> {
        self.require_writable()?;
        let path = normalize_path(path)?;
        if path.is_empty() {
            return Err(FatError::AlreadyExists);
        }
        if self.find_entry(&path)?.is_some() {
            return Err(FatError::AlreadyExists);
        }
        self.fs.root_dir().create_dir(&path).map_err(map_fs_error)?;
        Ok(())
    }

    pub fn remove_file(&self, path: &str) -> Result<(), FatError> {
        self.require_writable()?;
        let path = normalize_path(path)?;
        let st = self.find_entry(&path)?.ok_or(FatError::Missing)?;
        if st.is_dir {
            return Err(FatError::IsDirectory);
        }
        self.fs.root_dir().remove(&path).map_err(map_fs_error)?;
        Ok(())
    }

    pub fn remove_dir(&self, path: &str) -> Result<(), FatError> {
        self.require_writable()?;
        let path = normalize_path(path)?;
        if path.is_empty() {
            return Err(FatError::InvalidPath);
        }
        let st = self.find_entry(&path)?.ok_or(FatError::Missing)?;
        if !st.is_dir {
            return Err(FatError::NotDirectory);
        }
        self.fs.root_dir().remove(&path).map_err(map_fs_error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone)]
    struct MemoryBlock {
        data: Rc<RefCell<Vec<u8>>>,
        writable: bool,
    }

    impl MemoryBlock {
        fn new(blocks: usize, writable: bool) -> Self {
            Self { data: Rc::new(RefCell::new(vec![0u8; blocks * BLOCK_SIZE])), writable }
        }
    }

    impl BlockDevice for MemoryBlock {
        fn block_size(&self) -> usize { BLOCK_SIZE }
        fn block_count(&self) -> u64 { (self.data.borrow().len() / BLOCK_SIZE) as u64 }
        fn is_writable(&self) -> bool { self.writable }
        fn read_block(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            if buf.len() != BLOCK_SIZE {
                return Err(BlockError::Io("bad buffer".to_string()));
            }
            let d = self.data.borrow();
            let start = (lba as usize).checked_mul(BLOCK_SIZE).ok_or(BlockError::OutOfRange)?;
            if start + BLOCK_SIZE > d.len() {
                return Err(BlockError::OutOfRange);
            }
            buf.copy_from_slice(&d[start..start + BLOCK_SIZE]);
            Ok(())
        }
        fn write_block(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
            if !self.writable {
                return Err(BlockError::ReadOnly);
            }
            if buf.len() != BLOCK_SIZE {
                return Err(BlockError::Io("bad buffer".to_string()));
            }
            let mut d = self.data.borrow_mut();
            let start = (lba as usize).checked_mul(BLOCK_SIZE).ok_or(BlockError::OutOfRange)?;
            if start + BLOCK_SIZE > d.len() {
                return Err(BlockError::OutOfRange);
            }
            d[start..start + BLOCK_SIZE].copy_from_slice(buf);
            Ok(())
        }
    }

    fn formatted_volume(blocks: usize) -> (MemoryBlock, FatVolume<MemoryBlock>) {
        let mem = MemoryBlock::new(blocks, true);
        let dev = mem.clone();
        let mut storage = BlockStorage::new(dev, 0, mem.block_count()).unwrap();
        let opts = fatfs::FormatVolumeOptions::new()
            .fat_type(fatfs::FatType::Fat16)
            .total_sectors(mem.block_count() as u32)
            .bytes_per_cluster(512);
        fatfs::format_volume(&mut storage, opts).unwrap();
        let vol = FatVolume::open(mem.clone(), true).unwrap();
        (mem, vol)
    }

    #[test]
    fn list_read_write_and_stat() {
        let (_mem, vol) = formatted_volume(16384);
        assert_eq!(vol.info().fat_type, "FAT16");
        vol.create_dir("sub").unwrap();
        assert_eq!(vol.create_file("sub/hello.txt", true, false).unwrap(), 0);
        let data = b"hello from FAT\n";
        assert_eq!(vol.write_at("sub/hello.txt", 0, data).unwrap(), data.len());
        let st = vol.stat("/sub/hello.txt").unwrap();
        assert!(!st.is_dir);
        assert_eq!(st.size, data.len() as u64);
        let mut buf = [0u8; 32];
        let n = vol.read_at("sub/hello.txt", 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], data);
        let entries = vol.list_dir("/sub").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "hello.txt");
        assert_eq!(entries[0].size, data.len() as u64);
        vol.remove_file("sub/hello.txt").unwrap();
        assert!(matches!(vol.stat("sub/hello.txt"), Err(FatError::Missing)));
        vol.remove_dir("sub").unwrap();
        assert!(vol.list_dir("").unwrap().is_empty());
    }

    #[test]
    fn read_only_volume_rejects_writes() {
        let (mem, _) = formatted_volume(16384);
        let vol = FatVolume::open(mem, false).unwrap();
        assert_eq!(vol.list_dir("").unwrap().len(), 0);
        assert!(matches!(vol.create_file("x", true, false), Err(FatError::ReadOnly)));
    }

    #[test]
    fn path_normalization() {
        assert_eq!(normalize_path("").unwrap(), "");
        assert_eq!(normalize_path("/").unwrap(), "");
        assert_eq!(normalize_path("/a//./b/").unwrap(), "a/b");
        assert!(matches!(normalize_path("../a"), Err(FatError::InvalidPath)));
        assert!(matches!(normalize_path(":basis:a"), Err(FatError::InvalidPath)));
    }
}
