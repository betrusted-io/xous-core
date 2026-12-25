use std::convert::TryInto;
use std::fs;
use std::io::{Cursor, Result, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::Command;

use aes_gcm_siv::{
    Aes256GcmSiv, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use bao1x_api::signatures::{SWAP_VERSION, SwapSourceHeader};

use crate::sign_image::{Version, sign_image};

pub fn git_rev(override_rev: Option<&str>) -> u64 {
    let hash = if let Some(rev) = override_rev {
        rev.to_string()
    } else {
        // Execute the git command
        let output =
            Command::new("git").args(&["rev-parse", "HEAD"]).output().expect("Failed to execute command");

        // Check if the command was successful
        if output.status.success() {
            // Convert the output bytes to a string
            std::str::from_utf8(&output.stdout).expect("Failed to convert output to string").to_string()
        } else {
            // Print an error message if the command failed
            let error_message =
                std::str::from_utf8(&output.stderr).expect("Failed to convert error message to string");
            panic!("Failed to get commit hash: {}", error_message);
        }
    };

    // Print the commit hash
    let partial_hash =
        u64::from_str_radix(&hash.trim_end_matches('\n')[hash.trim_end_matches('\n').len() - 16..], 16)
            .expect("couldn't convert git hash");
    println!("Current commit hash: {}  Extracted nonce: {:x}", hash, partial_hash);
    partial_hash
}

pub struct SwapWriter {
    pub buffer: Cursor<Vec<u8>>,
}

pub struct SwapHeader {
    aad: Vec<u8>,
    partial_nonce: u64,
    /// offset, starting from the top of payload data (so, +0x1000 to get absolute offset after the header)
    mac_offset: usize,
}
impl SwapHeader {
    pub fn new(swap_len: usize, git_rev_override: Option<&str>) -> Self {
        SwapHeader {
            aad: "swap".as_bytes().to_vec(),
            partial_nonce: git_rev(git_rev_override),
            mac_offset: ((swap_len + 0xFFF) / 0x1000) * 0x1000,
        }
    }

    /// Returns exactly a page of data with the header format serialized
    pub fn serialize(&self) -> Result<[u8; bao1x_api::offsets::baosec::SWAP_HEADER_LEN]> {
        let mut data = Cursor::new(Vec::<u8>::new());
        let mut output = [0u8; bao1x_api::offsets::baosec::SWAP_HEADER_LEN];

        let mut ssh = SwapSourceHeader::default();
        ssh.version = SWAP_VERSION;
        ssh.partial_nonce.copy_from_slice(&self.partial_nonce.to_be_bytes());
        ssh.mac_offset = self.mac_offset as u32;
        assert!(self.aad.len() < 64, "AAD is limited to 64 bytes");
        ssh.aad_len = self.aad.len() as u32;
        for (dst, &src) in ssh.aad.iter_mut().zip(self.aad.iter()) {
            *dst = src;
        }

        data.write(ssh.as_ref())?;

        output[..data.position() as usize].copy_from_slice(&data.into_inner());

        Ok(output)
    }
}

pub fn load_pq_key_bytes<P: AsRef<Path>>(
    pq_private_key: Option<(P, Option<P>)>,
) -> std::result::Result<Option<([u8; 64], Option<P>)>, Box<dyn std::error::Error + Send + Sync>> {
    match pq_private_key {
        None => Ok(None),
        Some((path, other)) => {
            let bytes = fs::read(path.as_ref())?;
            if bytes.len() != 64 {
                return Err(
                    format!("Expected exactly 64 bytes for PQ private key, got {}", bytes.len()).into()
                );
            }
            let key_array: [u8; 64] = bytes.try_into().expect("Length already verified");
            Ok(Some((key_array, other)))
        }
    }
}

impl SwapWriter {
    pub fn new() -> Self { SwapWriter { buffer: Cursor::new(Vec::new()) } }

    /// Take the swap file and wrap it data structures that facilitate per-device encryption
    /// after deployment to a user device.
    pub fn encrypt_to<T, P: AsRef<Path>>(
        &mut self,
        f: T,
        private_key: &pem::Pem,
        anti_rollback_manual: Option<usize>,
        git_rev_override: Option<&str>,
        semver: Option<[u8; 16]>,
        pq_private_key: Option<(P, Option<P>)>,
    ) -> Result<usize>
    where
        T: Write + Seek,
    {
        let pq_key_bytes = load_pq_key_bytes(pq_private_key)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        self.encrypt_to_with_pq_bytes(
            f,
            private_key,
            anti_rollback_manual,
            git_rev_override,
            semver,
            pq_key_bytes,
        )
    }

    /// Same as [`Self::encrypt_to`], accepting pre-loaded raw PQ signing key bytes.
    pub fn encrypt_to_with_pq_bytes<T, P: AsRef<Path>>(
        &mut self,
        mut f: T,
        private_key: &pem::Pem,
        anti_rollback_manual: Option<usize>,
        git_rev_override: Option<&str>,
        semver: Option<[u8; 16]>,
        pq_private_key: Option<([u8; 64], Option<P>)>,
    ) -> Result<usize>
    where
        T: Write + Seek,
    {
        let header = SwapHeader::new(self.buffer.get_ref().len(), git_rev_override);
        let mut macs = Vec::<u8>::new();

        let unsigned_header = header.serialize()?;

        let mut image = Vec::new();

        // encrypt using the "zero key" for the default distribution. The intention is not to
        // provide security, but to lay out the data structure so that a future re-encryption to a
        // secret key generated in the device can provide security.
        let zero_key = [0u8; 32];
        let cipher = Aes256GcmSiv::new(&zero_key.try_into().unwrap());
        let buf = self.buffer.get_ref();
        for (offset, block) in buf.chunks(0x1000).enumerate() {
            let padded_block = if block.len() != 0x1000 {
                [block, &vec![0u8; 0x1000 - block.len()]].concat()
            } else {
                block.to_owned()
            };
            let mut nonce_vec = Vec::new();
            // use BE encoding because nonce is cryptographic matter
            nonce_vec.extend_from_slice(&((offset as u32) * 0x1000).to_be_bytes());
            nonce_vec.extend_from_slice(&header.partial_nonce.to_be_bytes());
            let nonce = Nonce::from_slice(&nonce_vec);
            // println!("pt: {:x?}", &padded_block[..32]);
            // println!("nonce: {:x?}", nonce);
            // println!("aad: {:x?}", header.aad);
            let enc = cipher
                .encrypt(nonce, Payload { aad: &header.aad, msg: &padded_block })
                .expect("couldn't encrypt block");
            assert!(enc.len() == 0x1010);
            // println!("ct: {:x?}", &enc[..32]);
            // println!("tag: {:x?}", &enc[0x1000..]);
            image.write(&enc[..0x1000])?;
            macs.extend_from_slice(&enc[0x1000..]);
        }

        image.write(&macs)?;

        let function = Some("swap");
        let signed = sign_image(
            &image,
            private_key,
            false,
            &None,
            semver,
            true,
            bao1x_api::signatures::SIGBLOCK_LEN,
            Version::Bao1xV1,
            function,
            anti_rollback_manual,
            false,
            pq_private_key,
        )
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::Other, "Can't sign swap image"))?;
        // write the header, less space for the signature
        f.write(
            &unsigned_header
                [..bao1x_api::offsets::baosec::SWAP_HEADER_LEN - bao1x_api::signatures::SIGBLOCK_LEN],
        )?;

        f.write(&signed)
    }
}

impl Write for SwapWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> { self.buffer.write(buf) }

    fn flush(&mut self) -> std::io::Result<()> { self.buffer.flush() }
}

impl Seek for SwapWriter {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> { self.buffer.seek(pos) }
}
