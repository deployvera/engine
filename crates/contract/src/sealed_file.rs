// SPDX-License-Identifier: FSL-1.1-ALv2
//! Encryption of a backup file before it leaves the server (docs/databases.md, "The encrypted
//! file"). Streaming, in chunks, so memory does not grow with the file.
//!
//! A file is a header of 48 bytes, `EVBACK01`, the 8 characters of the key's id and 32 random
//! bytes, followed by chunks. The file's key is `HMAC-SHA256(HMAC key, header)`, where the HMAC key
//! is `engine-backup-file:` followed by the 32 bytes of the secret key. Each chunk is AES-256-GCM of
//! 1 MiB of the original, the last one of what is left (possibly nothing), with its tag of 16 bytes
//! behind it. The nonce is the chunk's number (11 bytes, big endian, from 0) and one byte that is 1
//! in the last chunk only: a cut, reordered or extended file does not open.

use crate::secret::{self, Key};
use ring::aead::{Aad, LessSafeKey, MAX_TAG_LEN, NONCE_LEN, Nonce};
use ring::rand::{SecureRandom, SystemRandom};
use std::io::{self, Read};

const MAGIC: &[u8; 8] = b"EVBACK01";
const KEY_ID_LEN: usize = 8;
const HEADER_LEN: usize = 48;
const CHUNK: usize = 1 << 20;
const SEALED_CHUNK: usize = CHUNK + MAX_TAG_LEN;

const NO_KEY: &str = "ENGINE_SECRET_KEY_FILE is not set";
const DAMAGED: &str = "the encrypted file is damaged or incomplete";

fn nonce(chunk: u64, last: bool) -> Nonce {
    let mut bytes = [0; NONCE_LEN];
    bytes[3..11].copy_from_slice(&chunk.to_be_bytes());
    bytes[11] = u8::from(last);
    Nonce::assume_unique_for_key(bytes)
}

/// The size of the encrypted file.
pub fn sealed_size(bytes: u64) -> u64 {
    HEADER_LEN as u64 + bytes + bytes.div_ceil(CHUNK as u64).max(1) * MAX_TAG_LEN as u64
}

/// Reads as the encrypted form of the reader inside.
pub struct Sealer<R> {
    inner: R,
    key: LessSafeKey,
    chunk: u64,
    /// Read from `inner`, not encrypted yet; one byte more than a chunk tells whether it is the last.
    ahead: Vec<u8>,
    out: Vec<u8>,
    given: usize,
    done: bool,
}

impl<R: Read> Sealer<R> {
    /// Encrypts with the configured key.
    pub fn new(inner: R) -> Result<Self, String> {
        Self::with_key(secret::configured()?.ok_or(NO_KEY)?, inner)
    }

    fn with_key(key: &Key, inner: R) -> Result<Self, String> {
        let mut header = [0; HEADER_LEN];
        header[..8].copy_from_slice(MAGIC);
        header[8..16].copy_from_slice(key.id().as_bytes());
        SystemRandom::new().fill(&mut header[16..]).map_err(|_| "no randomness".to_owned())?;
        Ok(Self {
            inner,
            key: key.file_key(&header),
            chunk: 0,
            ahead: Vec::new(),
            out: header.to_vec(),
            given: 0,
            done: false,
        })
    }

    pub fn into_inner(self) -> R {
        self.inner
    }

    fn next_chunk(&mut self) -> io::Result<()> {
        let missing = CHUNK + 1 - self.ahead.len();
        self.inner.by_ref().take(missing as u64).read_to_end(&mut self.ahead)?;
        let last = self.ahead.len() <= CHUNK;
        // The two buffers take turns, so no chunk allocates.
        std::mem::swap(&mut self.out, &mut self.ahead);
        self.ahead.clear();
        self.ahead.extend(self.out.drain(CHUNK.min(self.out.len())..));
        self.key
            .seal_in_place_append_tag(nonce(self.chunk, last), Aad::empty(), &mut self.out)
            .map_err(|_| io::Error::other("a chunk cannot be encrypted"))?;
        self.chunk += 1;
        self.given = 0;
        self.done = last;
        Ok(())
    }
}

impl<R: Read> Read for Sealer<R> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        if self.given == self.out.len() {
            if self.done {
                return Ok(0);
            }
            self.next_chunk()?;
        }
        let some = into.len().min(self.out.len() - self.given);
        into[..some].copy_from_slice(&self.out[self.given..self.given + some]);
        self.given += some;
        Ok(some)
    }
}

/// Takes an encrypted file in pieces of any size and gives back the original. What came out counts
/// only once [`Opener::finish`] has succeeded: before that the end may be missing.
pub struct Opener<'a> {
    key: &'a Key,
    file: Option<LessSafeKey>,
    chunk: u64,
    held: Vec<u8>,
}

impl Opener<'static> {
    /// Decrypts with the configured key.
    pub fn new() -> Result<Self, String> {
        Ok(Self::with_key(secret::configured()?.ok_or(NO_KEY)?))
    }
}

impl<'a> Opener<'a> {
    fn with_key(key: &'a Key) -> Self {
        Self { key, file: None, chunk: 0, held: Vec::new() }
    }

    fn header(&mut self) -> Result<(), String> {
        if self.file.is_some() || self.held.len() < HEADER_LEN {
            return Ok(());
        }
        let header: Vec<u8> = self.held.drain(..HEADER_LEN).collect();
        if !header.starts_with(MAGIC) {
            return Err("this is not an encrypted backup of the engine".into());
        }
        let id = &header[MAGIC.len()..MAGIC.len() + KEY_ID_LEN];
        if id != self.key.id().as_bytes() {
            return Err(format!(
                "the file was encrypted with another key ({}) than the configured one ({})",
                String::from_utf8_lossy(id).escape_default(),
                self.key.id()
            ));
        }
        self.file = Some(self.key.file_key(&header));
        Ok(())
    }

    fn open(&mut self, sealed: usize, last: bool, out: &mut Vec<u8>) -> Result<(), String> {
        let key = self.file.as_ref().ok_or(DAMAGED)?;
        let plain = key
            .open_in_place(nonce(self.chunk, last), Aad::empty(), &mut self.held[..sealed])
            .map_err(|_| DAMAGED.to_owned())?;
        out.extend_from_slice(plain);
        self.held.drain(..sealed);
        self.chunk += 1;
        Ok(())
    }

    /// Appends what can be decrypted so far to `out`.
    pub fn push(&mut self, bytes: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
        for piece in bytes.chunks(CHUNK) {
            self.held.extend_from_slice(piece);
            self.header()?;
            // A chunk with something behind it is not the last.
            while self.file.is_some() && self.held.len() > SEALED_CHUNK {
                self.open(SEALED_CHUNK, false, out)?;
            }
        }
        Ok(())
    }

    /// Appends the rest. An error means the file as a whole must not be used.
    pub fn finish(mut self, out: &mut Vec<u8>) -> Result<(), String> {
        self.open(self.held.len(), true, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sealed(plain: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        Sealer::with_key(&Key::test(1), plain).unwrap().read_to_end(&mut out).unwrap();
        assert_eq!(out.len() as u64, sealed_size(plain.len() as u64));
        out
    }

    fn open(key: u8, sealed: &[u8], piece: usize) -> Result<Vec<u8>, String> {
        let key = Key::test(key);
        let (mut opener, mut out) = (Opener::with_key(&key), Vec::new());
        for part in sealed.chunks(piece) {
            opener.push(part, &mut out)?;
        }
        opener.finish(&mut out).map(|()| out)
    }

    fn plain(bytes: usize) -> Vec<u8> {
        (0..bytes).map(|i| (i / 7 + i / CHUNK) as u8).collect()
    }

    #[test]
    fn files_of_every_size_come_back_whatever_the_pieces() {
        for size in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK] {
            let plain = plain(size);
            let sealed = sealed(&plain);
            for piece in [1000, SEALED_CHUNK, usize::MAX] {
                assert!(open(1, &sealed, piece).unwrap() == plain, "{size} in {piece}");
            }
        }
        assert_ne!(sealed(b"same"), sealed(b"same"));
        assert!(!sealed(b"customer row").windows(8).any(|part| part == b"customer"));
    }

    #[test]
    fn a_cut_file_does_not_open_even_at_the_edge_of_a_chunk() {
        for size in [0, 5, CHUNK, 2 * CHUNK + 9] {
            let sealed = sealed(&plain(size));
            let edge = HEADER_LEN + SEALED_CHUNK;
            for cut in [0, 10, HEADER_LEN, HEADER_LEN + 3, edge, edge + 20, sealed.len() - 1] {
                if cut < sealed.len() {
                    assert!(open(1, &sealed[..cut], 9999).is_err(), "{size} cut to {cut}");
                }
            }
        }
    }

    #[test]
    fn reordered_repeated_extended_and_changed_files_do_not_open() {
        let whole = sealed(&plain(3 * CHUNK + 5));
        let (header, chunks) = whole.split_at(HEADER_LEN);
        let chunks: Vec<&[u8]> = chunks.chunks(SEALED_CHUNK).collect();
        assert_eq!(chunks.len(), 4);
        let with = |order: &[usize]| {
            let body: Vec<&[u8]> = order.iter().map(|i| chunks[*i]).collect();
            open(1, &[header, &body.concat()].concat(), 1 << 20)
        };
        assert!(with(&[0, 1, 2, 3]).is_ok());
        for order in [&[1, 0, 2, 3][..], &[0, 0, 1, 2, 3], &[0, 2, 3], &[0, 1, 2], &[0, 1, 2, 3, 3]]
        {
            assert!(with(order).is_err(), "{order:?}");
        }
        for at in [0, 9, 20, HEADER_LEN, HEADER_LEN + SEALED_CHUNK, whole.len() - 1] {
            let mut changed = whole.clone();
            changed[at] ^= 1;
            assert!(open(1, &changed, 1 << 20).is_err(), "byte {at}");
        }
        // Chunks of another file under this file's header.
        let other = sealed(&plain(3 * CHUNK + 5));
        let mixed = [header, &other[HEADER_LEN..]].concat();
        assert!(open(1, &mixed, 1 << 20).is_err());
    }

    #[test]
    fn another_key_is_named() {
        let error = open(2, &sealed(b"x"), 100).unwrap_err();
        assert!(error.contains("another key"), "{error}");
        assert!(
            open(1, b"PGDMP, a dump that was never encrypted, long enough to look", 9).is_err()
        );
    }
}
