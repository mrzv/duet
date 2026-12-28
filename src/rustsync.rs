// [package]
// name = "rustsync"
// version = "0.2.3"
// description = "A pure Rust implementation of rsync"
// license = "Apache-2.0/MIT"
// authors = ["pe@pijul.org <pe@pijul.org>"]
// include = [ "Cargo.toml", "src/lib.rs" ]
// documentation = "https://docs.rs/rustsync"
// repository = "https://nest.pijul.com/pmeunier/rustsync"

//! An implementation of an rsync-like protocol (not compatible with
//! rsync), in pure Rust.
//!
//! ```
//! extern crate rand;
//! extern crate rustsync;
//! use rustsync::*;
//! use rand::Rng;
//! fn main() {
//!   // Create 4 different random strings first.
//!   let chunk_size = 1000;
//!   let a = rand::thread_rng()
//!           .gen_ascii_chars()
//!           .take(chunk_size)
//!           .collect::<String>();
//!   let b = rand::thread_rng()
//!           .gen_ascii_chars()
//!           .take(50)
//!           .collect::<String>();
//!   let b_ = rand::thread_rng()
//!           .gen_ascii_chars()
//!           .take(100)
//!           .collect::<String>();
//!   let c = rand::thread_rng()
//!           .gen_ascii_chars()
//!           .take(chunk_size)
//!           .collect::<String>();
//!
//!   // Now concatenate them in two different ways.
//!
//!   let mut source = a.clone() + &b + &c;
//!   let mut modified = a + &b_ + &c;
//!
//!   // Suppose we want to download `modified`, and we already have
//!   // `source`, which only differs by a few characters in the
//!   // middle.
//!
//!   // We first have to choose a block size, which will be recorded
//!   // in the signature below. Blocks should normally be much bigger
//!   // than this in order to be efficient on large files.
//!
//!   let block = [0; 32];
//!
//!   // We then create a signature of `source`, to be uploaded to the
//!   // remote machine. Signatures are typically much smaller than
//!   // files, with just a few bytes per block.
//!
//!   let source_sig = signature(source.as_bytes(), block).unwrap();
//!
//!   // Then, we let the server compare our signature with their
//!   // version.
//!
//!   let comp = compare(&source_sig, modified.as_bytes(), block).unwrap();
//!
//!   // We finally download the result of that comparison, and
//!   // restore their file from that.
//!
//!   let mut restored = Vec::new();
//!   restore_seek(&mut restored, std::io::Cursor::new(source.as_bytes()), vec![0; 1000], &comp).unwrap();
//!   assert_eq!(&restored[..], modified.as_bytes())
//! }
//! ```

use std::collections::HashMap;
use std::io::{self, ErrorKind, Read};
#[cfg(test)]
use std::io::{Seek, SeekFrom, Write};

use serde::{Deserialize, Serialize};

const BLAKE2_SIZE: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct Blake2b([u8; BLAKE2_SIZE]);

impl std::borrow::Borrow<[u8]> for Blake2b {
    fn borrow(&self) -> &[u8] {
        &self.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
/// The "signature" of the file, which is essentially a
/// content-indexed description of the blocks in the file.
pub struct Signature {
    pub window: usize,
    chunks: HashMap<u32, HashMap<Blake2b, Vec<Run>>>,
}

/// Equal blocks that directly follow each other, such as those of a zero-filled region.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
struct Run {
    offset: u64,
    blocks: u64,
}

impl Run {
    fn contains(&self, offset: u64, window: usize) -> bool {
        let window = window as u64;
        offset
            .checked_sub(self.offset)
            .is_some_and(|distance| distance % window == 0 && distance / window < self.blocks)
    }
}

/// Choose between equal blocks. One at the same offset may not have to be copied at all,
/// and one that follows the last copy extends that. The order of `runs` is that of offsets.
fn best_offset(runs: &[Run], window: usize, preferred: [u64; 2]) -> Option<u64> {
    preferred
        .iter()
        .copied()
        .find(|&offset| {
            let after = runs.partition_point(|run| run.offset <= offset);
            after > 0 && runs[after - 1].contains(offset, window)
        })
        .or_else(|| runs.first().map(|run| run.offset))
}

/// Create the "signature" of a file, essentially a content-indexed
/// map of blocks. The first step of the protocol is to run this
/// function on the "source" (the remote file when downloading, the
/// local file while uploading).
pub fn signature<R: Read, B: AsRef<[u8]> + AsMut<[u8]>>(
    mut r: R,
    mut block: B,
) -> Result<Signature, std::io::Error> {
    let mut chunks: HashMap<u32, HashMap<Blake2b, Vec<Run>>> = HashMap::new();

    let mut i = 0;
    let block = block.as_mut();
    let window = block.len() as u64;
    let mut eof = false;
    while !eof {
        let mut j = 0;
        while j < block.len() {
            let r = r.read(&mut block[j..])?;
            if r == 0 {
                eof = true;
                break;
            }
            j += r
        }
        let block = &block[..j];
        if block.is_empty() {
            break;
        }
        let hash = adler32::RollingAdler32::from_buffer(block);
        let mut blake2 = [0; BLAKE2_SIZE];
        blake2.clone_from_slice(blake2_rfc::blake2b::blake2b(BLAKE2_SIZE, &[], &block).as_bytes());
        //println!("{:?} {:?}", block, blake2);
        let runs = chunks
            .entry(hash.hash())
            .or_default()
            .entry(Blake2b(blake2))
            .or_default();
        match runs.last_mut() {
            Some(run) if run.offset + run.blocks * window == i => run.blocks += 1,
            _ => runs.push(Run {
                offset: i,
                blocks: 1,
            }),
        }

        i += block.len() as u64
    }

    Ok(Signature {
        window: block.len(),
        chunks,
    })
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    FromSource(u64),
    Literal(Vec<u8>),
}

struct State {
    block_oldest: usize,
    block_len: usize,
    pending: Vec<u8>,
}

impl State {
    fn new() -> Self {
        State {
            block_oldest: 0,
            block_len: 1,
            pending: Vec::new(),
        }
    }
}

/// The result of comparing two files
#[cfg(test)]
#[derive(Default, Debug, PartialEq)]
pub struct Delta {
    /// Description of the new file in terms of blocks.
    pub blocks: Vec<Block>,
    /// Size of the window.
    pub window: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DeltaOp {
    FromSource(u64),
    Literal(Vec<u8>),
}

/// Compare a signature with an existing file. This is the second step
/// of the protocol, `r` is the local file when downloading, and the
/// remote file when uploading.
///
/// `block` must be a buffer the same size as `sig.window`. This reads single bytes, so `r`
/// should be buffered.
#[cfg(test)]
pub fn compare<R: Read, B: AsRef<[u8]> + AsMut<[u8]>>(
    sig: &Signature,
    mut r: R,
    mut block: B,
) -> Result<Delta, std::io::Error> {
    let mut blocks = Vec::new();
    compare_stream(sig, &mut r, &mut block, usize::MAX, |op| {
        match op {
            DeltaOp::FromSource(offset) => blocks.push(Block::FromSource(offset)),
            DeltaOp::Literal(bytes) => blocks.push(Block::Literal(bytes)),
        }
        Ok(())
    })?;

    Ok(Delta {
        blocks,
        window: sig.window,
    })
}

/// Compare a signature with a file, and pass on the differences as they are found. This
/// reads single bytes, so `r` should be buffered.
pub fn compare_stream<R, B, F>(
    sig: &Signature,
    mut r: R,
    mut block: B,
    max_literal_bytes: usize,
    mut emit: F,
) -> Result<(), std::io::Error>
where
    R: Read,
    B: AsRef<[u8]> + AsMut<[u8]>,
    F: FnMut(DeltaOp) -> Result<(), std::io::Error>,
{
    let mut st = State::new();
    let block = block.as_mut();
    if sig.window == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "signature window must be non-zero",
        ));
    }
    if block.len() != sig.window {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "signature window {} does not match buffer length {}",
                sig.window,
                block.len()
            ),
        ));
    }
    let max_literal_bytes = max_literal_bytes.max(1);
    // Where the current block starts, and where in the source the last copy ended.
    let mut position = 0;
    let mut copied_to = 0;

    while st.block_len > 0 {
        let mut hash = {
            let mut j = 0;
            let block = {
                while j < sig.window {
                    let r = r.read(&mut block[j..sig.window])?;
                    if r == 0 {
                        break;
                    }
                    j += r
                }
                st.block_oldest = 0;
                st.block_len = j;
                &block[..j]
            };
            adler32::RollingAdler32::from_buffer(block)
        };

        // Starting from the current block (with hash `hash`), find
        // the next block with a hash that appears in the signature.
        while st.block_len > 0 {
            if let Some(runs) = matching_blocks(&st, sig, &block, &hash) {
                let Some(offset) = best_offset(runs, sig.window, [position, copied_to]) else {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "signature has a block without an offset",
                    ));
                };
                if !st.pending.is_empty() {
                    emit(DeltaOp::Literal(std::mem::replace(
                        &mut st.pending,
                        Vec::new(),
                    )))?;
                }
                emit(DeltaOp::FromSource(offset))?;
                position += st.block_len as u64;
                copied_to = offset.saturating_add(st.block_len as u64);
                break;
            }
            // The blocks are not equal. Move the hash by one byte
            // until finding an equal block.
            let oldest = block[st.block_oldest];
            hash.remove(st.block_len, oldest);
            let r = r.read(&mut block[st.block_oldest..st.block_oldest + 1])?;
            if r > 0 {
                // If there are still bytes to read, update the hash.
                hash.update(block[st.block_oldest]);
            } else {
                // Else, just shrink the window, so that the current
                // block's blake2 hash can be compared with the
                // signature.
                st.block_len -= 1;
            }
            st.pending.push(oldest);
            position += 1;
            if st.pending.len() >= max_literal_bytes {
                emit(DeltaOp::Literal(std::mem::replace(
                    &mut st.pending,
                    Vec::new(),
                )))?;
            }
            st.block_oldest = (st.block_oldest + 1) % sig.window;
        }
        if !st.pending.is_empty() {
            // We've reached the end of the file, and have never found
            // a matching block again.
            emit(DeltaOp::Literal(std::mem::replace(
                &mut st.pending,
                Vec::new(),
            )))?;
        }
    }

    Ok(())
}

fn matching_blocks<'a>(
    st: &State,
    sig: &'a Signature,
    block: &[u8],
    hash: &adler32::RollingAdler32,
) -> Option<&'a [Run]> {
    if let Some(h) = sig.chunks.get(&hash.hash()) {
        let blake2 = {
            let mut b = blake2_rfc::blake2b::Blake2b::new(BLAKE2_SIZE);
            if st.block_oldest + st.block_len > sig.window {
                b.update(&block[st.block_oldest..]);
                b.update(&block[..(st.block_oldest + st.block_len) % sig.window]);
            } else {
                b.update(&block[st.block_oldest..st.block_oldest + st.block_len])
            }
            b.finalize()
        };

        if let Some(runs) = h.get(blake2.as_bytes()) {
            return Some(runs);
        }
    }
    None
}

/// Same as [`restore`](fn.restore.html), except that this function
/// uses a seekable, readable stream instead of the entire file in a
/// slice.
///
/// `buf` must be a buffer the same size as `sig.window`.
#[cfg(test)]
pub fn restore_seek<W: Write, R: Read + Seek, B: AsRef<[u8]> + AsMut<[u8]>>(
    mut w: W,
    mut s: R,
    mut buf: B,
    delta: &Delta,
) -> Result<(), std::io::Error> {
    let buf = buf.as_mut();
    if delta.window == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "delta window must be non-zero",
        ));
    }
    if buf.len() < delta.window {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "delta window {} exceeds buffer length {}",
                delta.window,
                buf.len()
            ),
        ));
    }

    for d in delta.blocks.iter() {
        match *d {
            Block::FromSource(i) => {
                s.seek(SeekFrom::Start(i as u64))?;
                // fill the buffer from r.
                let mut n = 0;
                loop {
                    let r = s.read(&mut buf[n..delta.window])?;
                    if r == 0 {
                        break;
                    }
                    n += r;
                    if n == delta.window {
                        break;
                    }
                }
                // write the buffer to w.
                w.write_all(&buf[..n])?;
            }
            Block::Literal(ref l) => {
                w.write_all(l)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::distributions::{Alphanumeric, DistString};
    use std::cmp;
    const WINDOW: usize = 32;

    struct ShortReader<R> {
        inner: R,
        max_read: usize,
    }

    impl<R: Read> Read for ShortReader<R> {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize, std::io::Error> {
            let len = cmp::min(buf.len(), self.max_read);
            self.inner.read(&mut buf[..len])
        }
    }

    #[test]
    fn basic() {
        for index in 0..10 {
            let source = Alphanumeric.sample_string(&mut rand::thread_rng(), WINDOW * 10 + 8);
            let mut modified = source.clone();
            let index = WINDOW * index + 3;
            unsafe {
                modified.as_bytes_mut()[index] =
                    ((source.as_bytes()[index] as usize + 1) & 255) as u8
            }
            let block = [0; WINDOW];
            let source_sig = signature(source.as_bytes(), block).unwrap();
            let comp = compare(&source_sig, modified.as_bytes(), block).unwrap();

            let mut restored = Vec::new();
            let source = std::io::Cursor::new(source.as_bytes());
            restore_seek(&mut restored, source, [0; WINDOW], &comp).unwrap();
            if &restored[..] != modified.as_bytes() {
                for i in 0..10 {
                    let a = &restored[i * WINDOW..(i + 1) * WINDOW];
                    let b = &modified.as_bytes()[i * WINDOW..(i + 1) * WINDOW];
                    println!("{:?}\n{:?}\n", a, b);
                    if a != b {
                        println!(">>>>>>>>");
                    }
                }
                panic!("different");
            }
        }
    }

    fn delta(source: &[u8], modified: &[u8]) -> Vec<Block> {
        let sig = signature(source, [0; WINDOW]).unwrap();
        let delta = compare(&sig, modified, [0; WINDOW]).unwrap();
        let mut restored = Vec::new();
        let source = std::io::Cursor::new(source);
        restore_seek(&mut restored, source, [0; WINDOW], &delta).unwrap();
        assert_eq!(restored, modified);
        delta.blocks
    }

    fn copies(offsets: &[usize]) -> Vec<Block> {
        offsets
            .iter()
            .map(|offset| Block::FromSource(*offset as u64))
            .collect()
    }

    #[test]
    fn files_of_whole_windows_have_no_empty_block() {
        let source: Vec<u8> = (0..WINDOW as u8 * 3).collect();
        let sig = signature(&source[..], [0; WINDOW]).unwrap();
        let blocks = sig.chunks.values().map(HashMap::len).sum::<usize>();
        assert_eq!(blocks, 3);
        assert_eq!(delta(&source, &source), copies(&[0, WINDOW, 2 * WINDOW]));

        let sig = signature(&b""[..], [0; WINDOW]).unwrap();
        assert!(sig.chunks.is_empty());
    }

    #[test]
    fn empty_files_have_no_differences() {
        for source in [&b""[..], b"short", &[7; WINDOW], &[7; WINDOW * 2 + 1]] {
            assert_eq!(delta(source, b""), vec![]);
        }
        assert_eq!(delta(b"", b"new"), vec![Block::Literal(b"new".to_vec())]);
    }

    #[test]
    fn repeated_blocks_match_at_the_same_offset() {
        // Zeros, something else, and zeros again.
        let mut source = vec![0; WINDOW * 8];
        source[WINDOW * 3..WINDOW * 4].fill(1);
        let sig = signature(&source[..], [0; WINDOW]).unwrap();
        let mut runs: Vec<_> = sig.chunks.values().flat_map(HashMap::values).collect();
        runs.sort_by_key(|runs| runs.len());
        assert_eq!(runs[1].len(), 2);
        let all: Vec<_> = (0..8).map(|block| block * WINDOW).collect();
        assert_eq!(delta(&source, &source), copies(&all));

        // Changing one block leaves all others where they are.
        let mut modified = source.clone();
        modified[WINDOW * 5..WINDOW * 6].fill(2);
        let mut expected = copies(&all);
        expected[5] = Block::Literal(vec![2; WINDOW]);
        assert_eq!(delta(&source, &modified), expected);

        // After an insertion, consecutive blocks still give one copy.
        let mut shifted = vec![3; 5];
        shifted.extend(&source[..WINDOW * 3]);
        let mut expected = vec![Block::Literal(vec![3; 5])];
        expected.extend(copies(&[0, WINDOW, WINDOW * 2]));
        assert_eq!(delta(&source, &shifted), expected);

        // Without either, it is the first one.
        assert_eq!(
            best_offset(sig_runs(&sig), WINDOW, [7, 9]),
            Some(0),
            "{:?}",
            sig
        );
    }

    fn sig_runs(sig: &Signature) -> &[Run] {
        sig.chunks
            .values()
            .flat_map(HashMap::values)
            .max_by_key(|runs| runs.len())
            .unwrap()
    }

    #[test]
    fn compare_stream_handles_short_reads() {
        let source = b"abcdefghijklmnopqrstuvwxyz0123456789";
        let modified = b"abcdefghijklmnopqrstuvwxyz9876543210";
        let sig = signature(&source[..], [0; 8]).unwrap();
        let reader = ShortReader {
            inner: &modified[..],
            max_read: 3,
        };

        let delta = compare(&sig, reader, [0; 8]).unwrap();
        let mut restored = Vec::new();
        restore_seek(&mut restored, std::io::Cursor::new(source), [0; 8], &delta).unwrap();

        assert_eq!(&restored, modified);
    }

    #[test]
    fn compare_stream_rejects_invalid_buffers() {
        let sig = Signature {
            window: 8,
            chunks: HashMap::new(),
        };
        let err = compare_stream(&sig, &b"data"[..], [0; 4], usize::MAX, |_| Ok(())).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);

        let sig = Signature {
            window: 0,
            chunks: HashMap::new(),
        };
        let err = compare_stream(&sig, &b"data"[..], [], usize::MAX, |_| Ok(())).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn restore_seek_rejects_invalid_buffers() {
        let delta = Delta {
            blocks: Vec::new(),
            window: 8,
        };
        let err =
            restore_seek(Vec::new(), std::io::Cursor::new(Vec::new()), [0; 4], &delta).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);

        let delta = Delta {
            blocks: Vec::new(),
            window: 0,
        };
        let err =
            restore_seek(Vec::new(), std::io::Cursor::new(Vec::new()), [], &delta).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }
}
