//! The contents that the two sides exchange.

use color_eyre::eyre::{eyre, Result, WrapErr};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{mpsc, Arc};
use std::thread;

use crate::actions::Action;
use crate::root::SyncRoot;
use crate::rustsync::{compare_stream, signature, DeltaOp, Signature};
use crate::scan::Change;

use super::tuning::{validate_signature_window, SignatureWindowConfig};
use super::validate::{safe_join, validate_actions};
use super::verify::COPY_BUFFER_BYTES;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignatureWithPath(PathBuf, Signature);

pub fn get_signatures_with_config(
    root: &SyncRoot,
    actions: &Vec<Action>,
    window_config: SignatureWindowConfig,
) -> Result<Vec<SignatureWithPath>> {
    validate_actions(actions)?;
    let mut signatures: Vec<SignatureWithPath> = Vec::new();
    for action in actions {
        match action {
            Action::Local(Change::Modified(e1, e2))
            | Action::ResolvedLocal((_, _), Change::Modified(e1, e2)) => {
                if e1.is_file() && e2.is_file() && !e1.same_contents(&e2) {
                    let f = open_source(root, e1.path())?;
                    let block = vec![0; window_config.window_for_size(e1.size())];
                    let sig = signature(BufReader::with_capacity(COPY_BUFFER_BYTES, f), block)?;
                    signatures.push(SignatureWithPath(e1.path().clone(), sig));
                }
            }
            _ => {}
        }
    }
    Ok(signatures)
}

fn open_source(root: &SyncRoot, path: &Path) -> Result<fs::File> {
    let filename = safe_join(root.path(), path)?;
    root.open_file(&filename)
        .wrap_err_with(|| format!("failed to open {}", filename.display()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DetailStreamId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ApplyStreamId(pub u64);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetailFrame {
    pub action_index: u32,
    pub payload: DetailPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DetailPayload {
    FileBegin,
    FileBytes(#[serde(with = "serde_bytes")] Vec<u8>),
    FileEnd,
    DiffBegin,
    DiffCopy { offset: u64, len: u64 },
    DiffBytes(#[serde(with = "serde_bytes")] Vec<u8>),
    DiffEnd,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileByteChunk {
    pub action_index: u32,
    pub bytes: serde_bytes::ByteBuf,
}

impl FileByteChunk {
    pub fn new(action_index: u32, bytes: Vec<u8>) -> Self {
        Self {
            action_index,
            bytes: serde_bytes::ByteBuf::from(bytes),
        }
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes.into_vec()
    }
}

pub fn detail_transfer_bytes(actions: &[Action]) -> u64 {
    actions
        .iter()
        .map(action_detail_bytes)
        .fold(0, u64::saturating_add)
}

pub fn detail_frame_transfer_bytes(frame: &DetailFrame) -> u64 {
    match &frame.payload {
        DetailPayload::FileBytes(bytes) | DetailPayload::DiffBytes(bytes) => bytes.len() as u64,
        DetailPayload::DiffCopy { len, .. } => *len,
        DetailPayload::FileBegin
        | DetailPayload::FileEnd
        | DetailPayload::DiffBegin
        | DetailPayload::DiffEnd => 0,
    }
}

pub fn detail_frames_transfer_bytes(frames: &[DetailFrame]) -> u64 {
    frames
        .iter()
        .map(detail_frame_transfer_bytes)
        .fold(0, u64::saturating_add)
}

fn action_detail_bytes(action: &Action) -> u64 {
    let change = match action {
        Action::Local(change)
        | Action::Remote(change)
        | Action::ResolvedLocal((_, _), change)
        | Action::ResolvedRemote((_, _), change) => change,
        Action::Conflict(_, _) | Action::Identical(_, _) => return 0,
    };

    match change {
        Change::Removed(_) => 0,
        Change::Added(entry) => entry.is_file().then_some(entry.size()).unwrap_or(0),
        Change::Modified(old, new) => {
            if new.is_file() && (!old.is_file() || !old.same_contents(new)) {
                new.size()
            } else {
                0
            }
        }
    }
}

enum ProducerState {
    File {
        action_index: u32,
        file: fs::File,
        remaining: u64,
    },
    Diff(DiffThread),
}

/// Compares a file with a signature in the background.
struct DiffThread {
    receiver: Option<mpsc::Receiver<Result<DetailFrame>>>,
    handle: Option<thread::JoinHandle<()>>,
    cancelled: Arc<AtomicBool>,
}

impl DiffThread {
    fn start(
        file: impl Read + Send + 'static,
        action_index: u32,
        signature: Signature,
        max_chunk_bytes: usize,
    ) -> Result<Self> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let file = CancellableReader {
            inner: file,
            cancelled: Arc::clone(&cancelled),
        };
        let (sender, receiver) = mpsc::sync_channel(4);
        let handle = thread::Builder::new()
            .name("duet-diff".to_string())
            .spawn(move || {
                let result = stream_diff_frames(
                    file,
                    action_index,
                    signature,
                    max_chunk_bytes,
                    sender.clone(),
                );
                if let Err(error) = result {
                    let _ = sender.send(Err(error));
                }
            })
            .wrap_err("unable to start a thread to compare files")?;
        Ok(Self {
            receiver: Some(receiver),
            handle: Some(handle),
            cancelled,
        })
    }

    /// `None` if it stopped.
    fn next(&self) -> Option<Result<DetailFrame>> {
        self.receiver.as_ref()?.recv().ok()
    }
}

impl Drop for DiffThread {
    fn drop(&mut self) {
        // It may be reading or waiting for someone to take a frame.
        self.cancelled.store(true, AtomicOrdering::Relaxed);
        self.receiver = None;
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct CancellableReader<R> {
    inner: R,
    cancelled: Arc<AtomicBool>,
}

impl<R: Read> Read for CancellableReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.cancelled.load(AtomicOrdering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Other, "comparison cancelled"));
        }
        self.inner.read(buffer)
    }
}

pub struct DetailProducer {
    root: SyncRoot,
    actions: Vec<Action>,
    signatures: Vec<SignatureWithPath>,
    max_chunk_bytes: usize,
    action_index: usize,
    signature_index: usize,
    pending: VecDeque<DetailFrame>,
    state: Option<ProducerState>,
}

impl DetailProducer {
    pub fn new(
        root: SyncRoot,
        actions: Vec<Action>,
        signatures: Vec<SignatureWithPath>,
        max_chunk_bytes: usize,
    ) -> Self {
        DetailProducer {
            root,
            actions,
            signatures,
            max_chunk_bytes: max_chunk_bytes.max(1),
            action_index: 0,
            signature_index: 0,
            pending: VecDeque::new(),
            state: None,
        }
    }

    pub fn next_frame(&mut self) -> Result<Option<DetailFrame>> {
        if let Some(frame) = self.pending.pop_front() {
            return Ok(Some(frame));
        }

        if let Some(state) = self.state.take() {
            match state {
                ProducerState::File {
                    action_index,
                    mut file,
                    mut remaining,
                } => {
                    if remaining == 0 {
                        return Ok(Some(DetailFrame {
                            action_index,
                            payload: DetailPayload::FileEnd,
                        }));
                    }

                    let chunk_bytes = remaining.min(self.max_chunk_bytes as u64) as usize;
                    let mut buf = vec![0; chunk_bytes];
                    let n = file.read(&mut buf)?;
                    if n == 0 {
                        return Ok(Some(DetailFrame {
                            action_index,
                            payload: DetailPayload::FileEnd,
                        }));
                    }

                    buf.truncate(n);
                    remaining = remaining.saturating_sub(n as u64);
                    self.state = Some(ProducerState::File {
                        action_index,
                        file,
                        remaining,
                    });
                    return Ok(Some(DetailFrame {
                        action_index,
                        payload: DetailPayload::FileBytes(buf),
                    }));
                }
                ProducerState::Diff(diff) => {
                    let frame = diff
                        .next()
                        .ok_or_else(|| eyre!("detail diff stream ended without DiffEnd"))??;
                    if !matches!(frame.payload, DetailPayload::DiffEnd) {
                        self.state = Some(ProducerState::Diff(diff));
                    }
                    return Ok(Some(frame));
                }
            }
        }

        while self.action_index < self.actions.len() {
            let index = self.action_index;
            self.action_index += 1;
            let action_index = index as u32;
            let Some(kind) = source_detail_kind(&self.actions[index]) else {
                continue;
            };

            match kind {
                SourceDetailKind::File(path) => {
                    let file = open_source(&self.root, path)?;
                    let remaining = file.metadata()?.len();
                    self.state = Some(ProducerState::File {
                        action_index,
                        file,
                        remaining,
                    });
                    return Ok(Some(DetailFrame {
                        action_index,
                        payload: DetailPayload::FileBegin,
                    }));
                }
                SourceDetailKind::Diff(path) => {
                    let signature_with_path = self
                        .signatures
                        .get(self.signature_index)
                        .ok_or_else(|| eyre!("missing signature for {}", path.display()))?;
                    if signature_with_path.0 != *path {
                        return Err(eyre!(
                            "signature path mismatch: expected {}, got {}",
                            path.display(),
                            signature_with_path.0.display()
                        ));
                    }
                    validate_signature_window(signature_with_path.1.window).wrap_err_with(
                        || {
                            format!(
                                "invalid signature window for {}",
                                signature_with_path.0.display()
                            )
                        },
                    )?;
                    let signature = signature_with_path.1.clone();
                    self.signature_index += 1;

                    let file = open_source(&self.root, path)?;
                    self.state = Some(ProducerState::Diff(DiffThread::start(
                        file,
                        action_index,
                        signature,
                        self.max_chunk_bytes,
                    )?));
                    return Ok(Some(DetailFrame {
                        action_index,
                        payload: DetailPayload::DiffBegin,
                    }));
                }
            }
        }

        if let Some(extra) = self.signatures.get(self.signature_index) {
            return Err(eyre!("unexpected signature for {}", extra.0.display()));
        }

        Ok(None)
    }

    pub fn next_frames(
        &mut self,
        max_frames: usize,
        max_payload_bytes: usize,
    ) -> Result<Vec<DetailFrame>> {
        let max_frames = max_frames.max(1);
        let max_payload_bytes = max_payload_bytes.max(1);
        let mut frames = Vec::new();
        let mut payload_bytes = 0;

        while frames.len() < max_frames {
            let Some(frame) = self.next_frame()? else {
                break;
            };

            let frame_payload_bytes = detail_payload_bytes(&frame.payload);
            if !frames.is_empty() && payload_bytes + frame_payload_bytes > max_payload_bytes {
                self.pending.push_front(frame);
                break;
            }

            payload_bytes += frame_payload_bytes;
            frames.push(frame);
        }

        Ok(frames)
    }
}

fn detail_payload_bytes(payload: &DetailPayload) -> usize {
    match payload {
        DetailPayload::FileBytes(bytes) | DetailPayload::DiffBytes(bytes) => bytes.len(),
        DetailPayload::FileBegin
        | DetailPayload::FileEnd
        | DetailPayload::DiffBegin
        | DetailPayload::DiffCopy { .. }
        | DetailPayload::DiffEnd => 0,
    }
}

pub(super) enum SourceDetailKind<'a> {
    File(&'a PathBuf),
    Diff(&'a PathBuf),
}

pub(super) fn source_detail_kind(action: &Action) -> Option<SourceDetailKind<'_>> {
    let change = match action {
        Action::Remote(change) | Action::ResolvedRemote((_, _), change) => change,
        _ => return None,
    };

    match change {
        Change::Removed(_) => None,
        Change::Added(e) => e.is_file().then(|| SourceDetailKind::File(e.path())),
        Change::Modified(e1, e2) => {
            if e1.is_file() && e2.is_file() && !e1.same_contents(e2) {
                Some(SourceDetailKind::Diff(e1.path()))
            } else if !e1.is_file() && e2.is_file() {
                Some(SourceDetailKind::File(e2.path()))
            } else {
                None
            }
        }
    }
}

/// The offset and length of a copy together with one that starts at `offset`, if that
/// directly follows. The offsets come from the signature that the other side sent.
fn extended_copy(copy: (u64, u64), offset: u64, len: u64) -> Option<(u64, u64)> {
    let (start, copied) = copy;
    if start.checked_add(copied)? != offset {
        return None;
    }
    let extended = copied.checked_add(len)?;
    start.checked_add(extended)?;
    Some((start, extended))
}

fn stream_diff_frames(
    file: impl Read,
    action_index: u32,
    signature: Signature,
    max_chunk_bytes: usize,
    sender: mpsc::SyncSender<Result<DetailFrame>>,
) -> Result<()> {
    validate_signature_window(signature.window)?;
    let block = vec![0; signature.window];
    let mut pending_copy: Option<(u64, u64)> = None;

    let send_frame = |payload| {
        sender
            .send(Ok(DetailFrame {
                action_index,
                payload,
            }))
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "detail stream closed")
            })
    };

    let flush_copy = |pending_copy: &mut Option<(u64, u64)>| {
        if let Some((offset, len)) = pending_copy.take() {
            send_frame(DetailPayload::DiffCopy { offset, len })?;
        }
        Ok::<(), std::io::Error>(())
    };

    let file = BufReader::with_capacity(COPY_BUFFER_BYTES, file);
    compare_stream(&signature, file, block, max_chunk_bytes, |op| {
        match op {
            DeltaOp::FromSource(offset) => {
                let copy_len = signature.window as u64;
                pending_copy = match pending_copy {
                    Some(copy) => match extended_copy(copy, offset, copy_len) {
                        Some(extended) => Some(extended),
                        None => {
                            flush_copy(&mut pending_copy)?;
                            Some((offset, copy_len))
                        }
                    },
                    None => Some((offset, copy_len)),
                };
            }
            DeltaOp::Literal(bytes) => {
                flush_copy(&mut pending_copy)?;
                send_frame(DetailPayload::DiffBytes(bytes))?;
            }
        }
        Ok(())
    })?;
    flush_copy(&mut pending_copy)?;
    send_frame(DetailPayload::DiffEnd)?;
    Ok(())
}

#[cfg(test)]
mod tests;
