// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Multi-algorithm file checksums (SHA-256, BLAKE3, SHA-1, MD5): the file is read on one thread
//! and all four digests are updated on another in a single overlapped pass so disk and CPU work
//! overlap with zero extra reads.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use sha2::{Digest, Sha256};

/// How much of a file a checksum reads at a time.
const HASH_BUFFER: usize = 1024 * 1024;
/// Buffers passed between the thread that reads a file and the one that hashes it.
const HASH_BUFFERS: usize = 3;

/// Supported checksum algorithms shown in the Properties window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum HashAlgo {
    #[default]
    Sha256,
    Blake3,
    Sha1,
    Md5,
}

impl HashAlgo {
    pub(super) const ALL: [Self; 4] = [Self::Sha256, Self::Blake3, Self::Sha1, Self::Md5];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Sha256 => "SHA-256",
            Self::Blake3 => "BLAKE3",
            Self::Sha1 => "SHA-1",
            Self::Md5 => "MD5",
        }
    }
}

/// All four digests computed in a single streaming pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FileHashes {
    pub(super) sha256: String,
    pub(super) blake3: String,
    pub(super) sha1: String,
    pub(super) md5: String,
}

impl FileHashes {
    pub(super) fn get(&self, algo: HashAlgo) -> &str {
        match algo {
            HashAlgo::Sha256 => &self.sha256,
            HashAlgo::Blake3 => &self.blake3,
            HashAlgo::Sha1 => &self.sha1,
            HashAlgo::Md5 => &self.md5,
        }
    }

    /// Checks whether user-pasted `expected` matches any of the 4 digests (case-insensitive,
    /// ignoring surrounding whitespace and optional hyphens).
    pub(super) fn match_expected(&self, expected: &str) -> Option<HashAlgo> {
        let cleaned: String = expected
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .collect();
        if cleaned.is_empty() {
            return None;
        }
        HashAlgo::ALL
            .into_iter()
            .find(|&algo| self.get(algo).eq_ignore_ascii_case(&cleaned))
    }
}

/// Computes SHA-256, BLAKE3, SHA-1, and MD5 of a file in a single overlapped pass; `Ok(None)` when
/// cancelled. `progress` gets the percent read whenever it changes. Background thread.
pub(super) fn hash_file_all(
    fs: &dyn arke_core::Fs,
    path: &Path,
    total: u64,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u8),
) -> std::io::Result<Option<FileHashes>> {
    hash_reader_all(fs.open_sequential(path)?, total, cancel, progress)
}

/// Fills `buf` from `reader`; shorter only at the end of the data.
fn read_full(reader: &mut impl std::io::Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

/// Streams `reader` once into SHA-256, BLAKE3, SHA-1, and MD5 hashers on an overlapped pipeline.
fn hash_reader_all<R: std::io::Read + Send>(
    mut reader: R,
    total: u64,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u8),
) -> std::io::Result<Option<FileHashes>> {
    use std::sync::mpsc;
    type Filled = std::io::Result<(Vec<u8>, usize)>;
    std::thread::scope(|scope| {
        let (full_tx, full_rx) = mpsc::sync_channel::<Filled>(HASH_BUFFERS);
        let (free_tx, free_rx) = mpsc::channel::<Vec<u8>>();
        let buf_len = usize::try_from(total.clamp(4096, HASH_BUFFER as u64)).unwrap_or(HASH_BUFFER);
        for _ in 0..HASH_BUFFERS {
            let _ = free_tx.send(vec![0u8; buf_len]);
        }
        scope.spawn(move || {
            // Ends when the other side drops its channel ends (done, failed or cancelled).
            while let Ok(mut buf) = free_rx.recv() {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                match read_full(&mut reader, &mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if full_tx.send(Ok((buf, n))).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = full_tx.send(Err(err));
                        break;
                    }
                }
            }
        });
        let mut sha256 = Sha256::new();
        let mut b3 = blake3::Hasher::new();
        let mut sha1 = Sha1::new();
        let mut md5_ctx = md5::Context::new();
        let (mut read, mut shown) = (0u64, 0u8);
        // The reader hanging up (end of the file) ends the loop.
        while let Ok(filled) = full_rx.recv() {
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let (buf, n) = filled?;
            let slice = &buf[..n];
            sha256.update(slice);
            b3.update(slice);
            sha1.update(slice);
            md5_ctx.consume(slice);
            let _ = free_tx.send(buf);
            read = read.saturating_add(n as u64);
            let percent = u8::try_from(
                (u128::from(read) * 100)
                    .checked_div(u128::from(total))
                    .unwrap_or(0)
                    .min(99),
            )
            .unwrap_or(99);
            if percent != shown {
                shown = percent;
                progress(percent);
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        Ok(Some(FileHashes {
            sha256: arke_core::format::hex(&sha256.finalize()),
            blake3: b3.finalize().to_hex().to_string(),
            sha1: arke_core::format::hex(&sha1.finalize()),
            md5: arke_core::format::hex(&md5_ctx.finalize().0),
        }))
    })
}

/// Minimal pure-Rust RFC 3174 / FIPS 180-4 SHA-1 hasher (verification checksums only).
struct Sha1 {
    state: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha1 {
    const fn new() -> Self {
        Self {
            state: [
                0x6745_2301,
                0xEFCD_AB89,
                0x98BA_DCFE,
                0x1032_5476,
                0xC3D2_E1F0,
            ],
            buf: [0; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        let (chunks, rem) = data.as_chunks::<64>();
        for block in chunks {
            self.compress(block);
        }
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn finalize(mut self) -> [u8; 20] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut out = [0u8; 20];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = self.state;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC_u32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
    }
}

#[cfg(test)]
mod hash_tests {
    use super::*;
    use std::io::{Cursor, Read};

    fn expected(data: &[u8]) -> String {
        arke_core::format::hex(&Sha256::digest(data))
    }

    fn hash_all(data: &[u8]) -> FileHashes {
        let cancel = AtomicBool::new(false);
        hash_reader_all(
            Cursor::new(data.to_vec()),
            data.len() as u64,
            &cancel,
            &mut |_| {},
        )
        .expect("hashes")
        .expect("not cancelled")
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    #[test]
    fn known_vectors_for_all_four_algorithms() {
        let empty = hash_all(b"");
        assert_eq!(
            empty.sha256,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(empty.sha1, "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(empty.md5, "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(
            empty.blake3,
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );

        let abc = hash_all(b"abc");
        assert_eq!(
            abc.sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(abc.sha1, "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(abc.md5, "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            abc.match_expected(&abc.md5.to_uppercase()),
            Some(HashAlgo::Md5)
        );
        assert_eq!(abc.match_expected("deadbeef"), None);
    }

    #[test]
    fn sizes_around_the_buffer_match_a_plain_hash() {
        for len in [
            0,
            1,
            HASH_BUFFER - 1,
            HASH_BUFFER,
            HASH_BUFFER + 1,
            2 * HASH_BUFFER,
            // More buffers than the pipeline holds, so they are recycled several times.
            (HASH_BUFFERS * 3) * HASH_BUFFER + 17,
        ] {
            let data = pattern(len);
            assert_eq!(hash_all(&data).sha256, expected(&data), "{len} bytes");
        }
    }

    /// A reader that returns a few bytes per call.
    struct Trickle(Cursor<Vec<u8>>);

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(4099);
            self.0.read(&mut buf[..n])
        }
    }

    #[test]
    fn short_reads_fill_the_same_hash() {
        let data = pattern(HASH_BUFFER + 12_345);
        let cancel = AtomicBool::new(false);
        let hashes = hash_reader_all(
            Trickle(Cursor::new(data.clone())),
            data.len() as u64,
            &cancel,
            &mut |_| {},
        )
        .expect("hashes")
        .expect("not cancelled");
        assert_eq!(hashes.sha256, expected(&data));
    }

    #[test]
    fn cancelling_stops_mid_stream() {
        let data = pattern(HASH_BUFFER * 6);
        let cancel = AtomicBool::new(false);
        let got = hash_reader_all(
            Cursor::new(data.clone()),
            data.len() as u64,
            &cancel,
            &mut |p| {
                if p >= 20 {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
        )
        .expect("ok");
        assert_eq!(got, None);
    }
}
