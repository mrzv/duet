use rand::{RngCore, SeedableRng};
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::AtomicUsize;

use crate::sync::preflight::preflight_read_file;
use crate::sync::testing::{root_with_an_escape, test_file_entry};

use super::*;

#[test]
fn dropping_a_producer_stops_its_comparison() {
    /// Never matches anything, and never ends.
    struct Endless(Arc<AtomicUsize>);
    impl Read for Endless {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.0.fetch_add(1, AtomicOrdering::SeqCst);
            buffer.fill(b'x');
            Ok(buffer.len())
        }
    }
    let signature = signature(&b"0123456789abcdef"[..], [0; 16]).unwrap();
    // With small chunks it waits for its frames to be taken, otherwise it reads on.
    for max_chunk_bytes in [16, usize::MAX] {
        let reads = Arc::new(AtomicUsize::new(0));
        let dir = tempfile::tempdir().unwrap();
        let mut producer = DetailProducer::new(
            SyncRoot::open(dir.path()).unwrap(),
            Vec::new(),
            Vec::new(),
            max_chunk_bytes,
        );
        let diff = DiffThread::start(
            Endless(Arc::clone(&reads)),
            0,
            signature.clone(),
            max_chunk_bytes,
        )
        .unwrap();
        producer.state = Some(ProducerState::Diff(diff));
        while reads.load(AtomicOrdering::SeqCst) == 0 {
            thread::yield_now();
        }

        drop(producer);

        // The thread is gone, and its reader with it.
        assert_eq!(Arc::strong_count(&reads), 1);
    }
}

#[test]
fn stream_diff_frames_coalesces_adjacent_copy_ops() {
    const WINDOW: usize = 1024;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    let mut contents = vec![0; WINDOW * 8];
    rand::rngs::StdRng::seed_from_u64(1).fill_bytes(&mut contents);
    fs::write(&path, &contents).unwrap();

    let sig = signature(fs::File::open(&path).unwrap(), [0; WINDOW]).unwrap();
    let (sender, receiver) = mpsc::sync_channel(16);

    stream_diff_frames(fs::File::open(path).unwrap(), 0, sig, 1024 * 1024, sender).unwrap();

    let frames = receiver
        .into_iter()
        .map(|frame| frame.unwrap())
        .collect::<Vec<_>>();

    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].action_index, 0);
    assert!(matches!(
        frames[0].payload,
        DetailPayload::DiffCopy { offset: 0, len }
            if len >= contents.len() as u64 && len <= (contents.len() + WINDOW) as u64
    ));
    assert!(matches!(frames[1].payload, DetailPayload::DiffEnd));
}

#[test]
fn detail_frames_transfer_bytes_counts_reconstructed_bytes() {
    let frames = vec![
        DetailFrame {
            action_index: 0,
            payload: DetailPayload::FileBegin,
        },
        DetailFrame {
            action_index: 0,
            payload: DetailPayload::FileBytes(vec![0; 7]),
        },
        DetailFrame {
            action_index: 1,
            payload: DetailPayload::DiffCopy { offset: 0, len: 11 },
        },
        DetailFrame {
            action_index: 1,
            payload: DetailPayload::DiffBytes(vec![0; 13]),
        },
        DetailFrame {
            action_index: 1,
            payload: DetailPayload::DiffEnd,
        },
    ];

    assert_eq!(detail_frames_transfer_bytes(&frames), 31);
}

#[test]
fn source_reads_stay_below_the_root_and_never_block() {
    let (_dir, base, _outside) = root_with_an_escape();
    let fifo = std::ffi::CString::new(base.join("fifo").as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    std::os::unix::fs::symlink("dir/file", base.join("link")).unwrap();
    fs::write(base.join("signed"), b"old contents").unwrap();
    let signature = signature(fs::File::open(base.join("signed")).unwrap(), [0; 16]).unwrap();

    let root = SyncRoot::open(&base).unwrap();
    for path in ["dir/file", "link", "fifo"] {
        let modified = || {
            Change::Modified(
                test_file_entry(path, b"old contents"),
                test_file_entry(path, b"new contents"),
            )
        };
        let config = SignatureWindowConfig {
            min: 1024,
            max: 1024,
        };
        let signatures =
            get_signatures_with_config(&root, &vec![Action::Local(modified())], config);
        assert!(signatures.is_err(), "{}", path);

        let read = |change, signatures| {
            let actions = vec![Action::Remote(change)];
            let mut producer = DetailProducer::new(root.clone(), actions, signatures, 1024);
            while producer.next_frame()?.is_some() {}
            Ok::<_, color_eyre::eyre::Report>(())
        };
        let added = Change::Added(test_file_entry(path, b"private"));
        assert!(read(added, Vec::new()).is_err(), "{}", path);
        let signatures = vec![SignatureWithPath(PathBuf::from(path), signature.clone())];
        assert!(read(modified(), signatures).is_err(), "{}", path);

        assert!(preflight_read_file(&root, Path::new(path), "source").is_err());
    }
}

#[test]
fn adjacent_copies_are_joined_without_overflowing() {
    assert_eq!(extended_copy((10, 5), 15, 5), Some((10, 10)));
    assert_eq!(extended_copy((10, 5), 14, 5), None);
    assert_eq!(extended_copy((0, u64::MAX), u64::MAX, 1), None);
    assert_eq!(extended_copy((u64::MAX - 1, 1), u64::MAX, 1), None);
    assert_eq!(extended_copy((u64::MAX, 1), 0, 1), None);
    let end = (u64::MAX - 2, 1);
    assert_eq!(extended_copy(end, u64::MAX - 1, 1), Some((u64::MAX - 2, 2)));
}
