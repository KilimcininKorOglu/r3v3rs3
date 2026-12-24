//! The encryption of a disaster recovery bundle (`.r3bundle`).
//!
//! Version 3 seals the content in chunks, so the writer and the reader hold one chunk in memory
//! for a bundle of any size. It is the STREAM construction (https://eprint.iacr.org/2015/189):
//! the nonce of a chunk holds its number and a flag for the last one, so a bundle with a missing,
//! moved, repeated or added chunk does not open.
//!
//! Versions 1 and 2 of older releases are one sealed message. A reader has to hold it completely.

use anyhow::{Context as _, anyhow};
use argon2::Argon2;
use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use r3v3rs3_api::error::Error;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::path::Path;

const MAGIC: &[u8; 4] = b"R3DR";
const VERSION: u8 = 3;
const AAD_BYTES: &[u8] = b"r3v3rs3-disaster-recovery";
const SALT_LEN: usize = 16;
const TAG_LEN: usize = 16;
/// The random part of a nonce. The number of the chunk (4 bytes) and the last flag follow it.
const PREFIX_LEN: usize = NONCE_LEN - 5;
const SALT_AT: usize = MAGIC.len() + 1;
const PREFIX_AT: usize = SALT_AT + SALT_LEN;
const HEADER_LEN: usize = PREFIX_AT + PREFIX_LEN;
const CHUNK_LEN: usize = 1024 * 1024;

/// The largest bundle of an older release that is read, because its content has to fit in memory.
const MAX_OLD_BUNDLE_BYTES: u64 = 512 * 1024 * 1024;

pub(super) const REFUSED: Error = Error::DisasterRecoveryBundleRefused;

type Header = [u8; HEADER_LEN];

/// Derives a 32-byte AES-256 key from a passphrase and salt using Argon2id.
fn derive_key(passphrase: &str, salt: &[u8]) -> anyhow::Result<[u8; 32]> {
    let mut key = [0u8; 32];
    Argon2::default()
        .hash_password_into(passphrase.as_bytes(), salt, &mut key)
        .map_err(|e| anyhow!("failed to derive key with Argon2id: {e}"))?;
    Ok(key)
}

/// The key derivation of version 1, an iterated SHA-256.
fn derive_key_v1(passphrase: &str, salt: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"R3DR-KDF-V1");
    hasher.update(salt);
    hasher.update(passphrase.as_bytes());
    let mut round = hasher.finalize();
    for i in 0..10_000u32 {
        let mut h = Sha256::new();
        h.update(round);
        h.update(i.to_le_bytes());
        h.update(salt);
        h.update(passphrase.as_bytes());
        round = h.finalize();
    }
    round.into()
}

fn aes_key(bytes: &[u8; 32]) -> anyhow::Result<LessSafeKey> {
    UnboundKey::new(&AES_256_GCM, bytes)
        .map(LessSafeKey::new)
        .map_err(|_| anyhow!("invalid encryption key"))
}

/// The key of one bundle and the number of its next chunk.
struct ChunkCipher {
    key: LessSafeKey,
    header: Header,
    next: u32,
}

impl ChunkCipher {
    fn new(passphrase: &str, header: Header) -> anyhow::Result<Self> {
        let key = aes_key(&derive_key(passphrase, &header[SALT_AT..PREFIX_AT])?)?;
        Ok(Self {
            key,
            header,
            next: 0,
        })
    }

    fn nonce(&mut self, last: bool) -> io::Result<Nonce> {
        let mut nonce = [0u8; NONCE_LEN];
        nonce[..PREFIX_LEN].copy_from_slice(&self.header[PREFIX_AT..]);
        nonce[PREFIX_LEN..NONCE_LEN - 1].copy_from_slice(&self.next.to_be_bytes());
        nonce[NONCE_LEN - 1] = u8::from(last);
        self.next = self
            .next
            .checked_add(1)
            .ok_or_else(|| io::Error::other("the disaster recovery bundle has too many chunks"))?;
        Ok(Nonce::assume_unique_for_key(nonce))
    }

    fn aad(&self) -> Aad<Vec<u8>> {
        Aad::from([AAD_BYTES, &self.header].concat())
    }

    fn seal(&mut self, chunk: &mut Vec<u8>, last: bool) -> io::Result<()> {
        let nonce = self.nonce(last)?;
        self.key
            .seal_in_place_append_tag(nonce, self.aad(), chunk)
            .map_err(|_| io::Error::other("failed to encrypt disaster recovery bundle"))
    }

    fn open(&mut self, chunk: &mut Vec<u8>, last: bool) -> io::Result<()> {
        let nonce = self.nonce(last)?;
        let len = self
            .key
            .open_in_place(nonce, self.aad(), chunk)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, REFUSED))?
            .len();
        chunk.truncate(len);
        Ok(())
    }
}

/// Encrypts what is written into it. Without `finish` the bundle does not open.
pub(super) struct BundleWriter<W: Write> {
    out: W,
    cipher: ChunkCipher,
    chunk: Vec<u8>,
}

impl<W: Write> BundleWriter<W> {
    pub(super) fn new(mut out: W, passphrase: &str) -> anyhow::Result<Self> {
        let mut header = [0u8; HEADER_LEN];
        header[..MAGIC.len()].copy_from_slice(MAGIC);
        header[MAGIC.len()] = VERSION;
        SystemRandom::new()
            .fill(&mut header[SALT_AT..])
            .map_err(|_| anyhow!("failed to generate a random salt and nonce"))?;
        let cipher = ChunkCipher::new(passphrase, header)?;
        out.write_all(&header)?;
        Ok(Self {
            out,
            cipher,
            chunk: Vec::with_capacity(CHUNK_LEN + TAG_LEN),
        })
    }

    fn write_chunk(&mut self, last: bool) -> io::Result<()> {
        self.cipher.seal(&mut self.chunk, last)?;
        self.out.write_all(&self.chunk)?;
        self.chunk.clear();
        Ok(())
    }

    pub(super) fn finish(mut self) -> io::Result<W> {
        self.write_chunk(true)?;
        Ok(self.out)
    }
}

impl<W: Write> Write for BundleWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // A full chunk waits for more content, because the last one carries the flag.
        if self.chunk.len() == CHUNK_LEN {
            self.write_chunk(false)?;
        }
        let taken = bytes.len().min(CHUNK_LEN - self.chunk.len());
        self.chunk.extend_from_slice(&bytes[..taken]);
        Ok(taken)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Decrypts a version 3 bundle. It gives out only content whose chunk is authentic. The end of
/// the bundle is authentic only after a read returned no bytes.
struct ChunkReader<R: BufRead> {
    input: R,
    cipher: ChunkCipher,
    chunk: Vec<u8>,
    at: usize,
    done: bool,
}

impl<R: BufRead> ChunkReader<R> {
    fn next_chunk(&mut self) -> io::Result<()> {
        self.at = 0;
        self.chunk.clear();
        (&mut self.input)
            .take((CHUNK_LEN + TAG_LEN) as u64)
            .read_to_end(&mut self.chunk)?;
        self.done = self.input.fill_buf()?.is_empty();
        self.cipher.open(&mut self.chunk, self.done)
    }
}

impl<R: BufRead> Read for ChunkReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.at == self.chunk.len() && !self.done {
            self.next_chunk()?;
        }
        let taken = out.len().min(self.chunk.len() - self.at);
        out[..taken].copy_from_slice(&self.chunk[self.at..self.at + taken]);
        self.at += taken;
        Ok(taken)
    }
}

/// Opens the bundle file at `path` and returns its decrypted content, a `.tar.gz`.
pub(super) fn open_bundle(path: &Path, passphrase: &str) -> anyhow::Result<Box<dyn Read>> {
    let file = File::open(path)
        .with_context(|| format!("failed to read bundle file: {}", path.display()))?;
    let size = file.metadata()?.len();
    // Every version has a header and at least one tag.
    anyhow::ensure!(size >= (HEADER_LEN + TAG_LEN) as u64, REFUSED);
    let mut input = BufReader::new(file);
    let mut header = [0u8; HEADER_LEN];
    input.read_exact(&mut header)?;
    anyhow::ensure!(header.starts_with(MAGIC), REFUSED);
    match header[MAGIC.len()] {
        1 | 2 => open_old_bundle(input, size, &header, passphrase),
        VERSION => Ok(Box::new(ChunkReader {
            input,
            cipher: ChunkCipher::new(passphrase, header)?,
            chunk: Vec::with_capacity(CHUNK_LEN + TAG_LEN),
            at: 0,
            done: false,
        })),
        version => anyhow::bail!(Error::RestoreFailed {
            reason: format!("this release does not know version {version} of the bundle"),
        }),
    }
}

/// Gives an error of the readers its own type again. They return it inside an `io::Error`, which
/// hides it from a downcast.
pub(super) fn unwrap_refusal(err: anyhow::Error) -> anyhow::Error {
    let refused = err
        .chain()
        .filter_map(|cause| cause.downcast_ref::<io::Error>()?.get_ref())
        .any(|inner| inner.is::<Error>());
    if refused { REFUSED.into() } else { err }
}

/// Decrypts a bundle of version 1 or 2. Its nonce has no counter, so the header of version 3
/// holds only the first part of it.
fn open_old_bundle(
    mut input: impl Read,
    size: u64,
    header: &Header,
    passphrase: &str,
) -> anyhow::Result<Box<dyn Read>> {
    anyhow::ensure!(
        size <= MAX_OLD_BUNDLE_BYTES,
        Error::RestoreFailed {
            reason: format!(
                "the bundle of an older release is larger than {MAX_OLD_BUNDLE_BYTES} bytes"
            ),
        }
    );
    let mut nonce = [0u8; NONCE_LEN];
    nonce[..PREFIX_LEN].copy_from_slice(&header[PREFIX_AT..]);
    input.read_exact(&mut nonce[PREFIX_LEN..])?;
    let salt = &header[SALT_AT..PREFIX_AT];
    let key = match header[MAGIC.len()] {
        1 => derive_key_v1(passphrase, salt),
        _ => derive_key(passphrase, salt)?,
    };
    let mut body = Vec::with_capacity(size as usize);
    input.take(MAX_OLD_BUNDLE_BYTES).read_to_end(&mut body)?;
    let len = aes_key(&key)?
        .open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(AAD_BYTES),
            &mut body,
        )
        .map_err(|_| REFUSED)?
        .len();
    body.truncate(len);
    Ok(Box::new(Cursor::new(body)))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::platform::tests::TempDir;

    const PASS: &str = "my-secret-dr-passphrase";
    const SEALED_CHUNK: usize = CHUNK_LEN + TAG_LEN;

    /// A bundle as an older release wrote it, in version 1 or 2.
    pub(in crate::platform) fn seal_old(version: u8, content: &[u8], passphrase: &str) -> Vec<u8> {
        let (salt, nonce) = ([42u8; SALT_LEN], [7u8; NONCE_LEN]);
        let key = match version {
            1 => derive_key_v1(passphrase, &salt),
            _ => derive_key(passphrase, &salt).unwrap(),
        };
        let mut body = content.to_vec();
        aes_key(&key)
            .unwrap()
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(AAD_BYTES),
                &mut body,
            )
            .unwrap();
        [MAGIC.as_slice(), &[version], &salt, &nonce, &body].concat()
    }

    fn seal(content: &[u8]) -> Vec<u8> {
        let mut writer = BundleWriter::new(Vec::new(), PASS).unwrap();
        writer.write_all(content).unwrap();
        writer.finish().unwrap()
    }

    fn scratch() -> TempDir {
        let name = format!("r3dr_bundle_{:016x}", rand::random::<u64>());
        let dir = TempDir(std::env::temp_dir().join(name));
        std::fs::create_dir_all(&dir.0).unwrap();
        dir
    }

    fn open(bundle: &[u8], passphrase: &str) -> anyhow::Result<Vec<u8>> {
        let dir = scratch();
        let path = dir.0.join("test.r3bundle");
        std::fs::write(&path, bundle)?;
        let mut content = Vec::new();
        open_bundle(&path, passphrase)?.read_to_end(&mut content)?;
        Ok(content)
    }

    fn content(len: usize) -> Vec<u8> {
        let mut content = vec![0u8; len];
        rand::fill(&mut content[..]);
        content
    }

    /// Whoever has the passphrase gets the content back at every size around a chunk border, and
    /// nobody else gets any of it.
    #[test]
    fn a_bundle_opens_only_with_its_passphrase() {
        for len in [0, 1, CHUNK_LEN - 1, CHUNK_LEN, CHUNK_LEN + 1, 2 * CHUNK_LEN] {
            let content = content(len);
            let bundle = seal(&content);
            assert!(open(&bundle, PASS).unwrap() == content, "{len} bytes");
            assert!(open(&bundle, "wrong-passphrase").is_err(), "{len} bytes");
        }
    }

    /// AES-GCM protects one chunk. The attacker holds the bundle file, for example in the bucket,
    /// and changes the chunks as a whole. A bundle that is not the written one must not open.
    #[test]
    fn a_bundle_with_changed_chunks_is_refused() {
        let bundle = seal(&content(2 * CHUNK_LEN + 100));
        let (header, sealed) = bundle.split_at(HEADER_LEN);
        let chunks: Vec<&[u8]> = sealed.chunks(SEALED_CHUNK).collect();
        let [a, b, c] = chunks[..] else {
            panic!("{} chunks", chunks.len())
        };
        assert!(open(&[header, a, b, c].concat(), PASS).is_ok());
        let cases: [(&str, &[&[u8]]); 9] = [
            ("no chunk", &[]),
            ("cut after the first chunk", &[a]),
            ("cut after the second chunk", &[a, b]),
            ("cut inside a chunk", &[a, &b[..100]]),
            ("first chunk dropped", &[b, c]),
            ("middle chunk dropped", &[a, c]),
            ("chunks swapped", &[b, a, c]),
            ("chunk repeated", &[a, a, b, c]),
            ("last chunk repeated", &[a, b, c, c]),
        ];
        for (name, chunks) in cases {
            let changed = [header, &chunks.concat()].concat();
            assert!(open(&changed, PASS).is_err(), "{name}");
        }
    }

    /// Every byte of the file is covered: the header, the content and the tags.
    #[test]
    fn a_bundle_with_a_changed_byte_is_refused() {
        let bundle = seal(&content(CHUNK_LEN + 100));
        for at in [0, 4, SALT_AT, PREFIX_AT, HEADER_LEN, bundle.len() - 1] {
            let mut changed = bundle.clone();
            changed[at] ^= 1;
            assert!(open(&changed, PASS).is_err(), "byte {at}");
        }
        assert!(open(&bundle[..HEADER_LEN - 1], PASS).is_err());
    }

    /// The requirement: a backup of an older release still restores.
    #[test]
    fn the_bundles_of_older_releases_open() {
        for version in [1, 2] {
            let content = content(CHUNK_LEN + 100);
            let bundle = seal_old(version, &content, PASS);
            assert!(open(&bundle, PASS).unwrap() == content, "version {version}");
            assert!(open(&bundle, "wrong").is_err(), "version {version}");
            let cut = &bundle[..bundle.len() - 1];
            assert!(open(cut, PASS).is_err(), "version {version}");
        }
    }

    /// An older bundle is held in memory, so the size that is accepted has a limit. The file is
    /// sparse and needs no room on the disk.
    #[test]
    fn an_older_bundle_that_is_too_large_is_refused_before_it_is_read() {
        let dir = scratch();
        let path = dir.0.join("large.r3bundle");
        std::fs::write(&path, seal_old(2, b"content", PASS)).unwrap();
        let file = File::options().write(true).open(&path).unwrap();
        file.set_len(MAX_OLD_BUNDLE_BYTES + 1).unwrap();
        let err = open_bundle(&path, PASS).err().unwrap().to_string();
        assert!(err.contains("larger than"), "{err}");
    }
}
