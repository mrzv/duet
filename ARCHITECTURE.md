# Architecture

Duet is a Rust command-line synchronizer for two directory trees. It keeps a
serialized snapshot of the last known shared state, scans both sides for changes
since that state, turns those changes into per-path actions, optionally resolves
conflicts, transfers only the data needed for selected actions, applies the
changes through a bilateral staged wave engine, and finally writes paired
snapshots.

The binary is implemented as a single crate. There is no library target; module
boundaries are internal to the CLI.

## High-Level Flow

The default `duet <profile> [path]` and `duet --profile-file <file> [path]`
flows are dispatched by `src/main.rs` and coordinated by `orchestrator::sync()`
in `src/orchestrator.rs`.

```text
CLI arguments
    |
    v
load profile, open retained roots, acquire per-profile state locks
    |
    v
inspect mountpoints, snapshot headers, and recovery journals; auto-recover if needed
    |
    v
start local scan/state load and remote scan/state load (with inbound validation)
    |
    v
merge local and remote changes into per-path actions (or reconcile full trees)
    |
    v
resolve conflicts, filter conflict dependencies, check bulk-deletion guard, dry-run, or abort
    |
    v
preflight local and remote apply targets and partition into staging waves
    |
    v
for each wave: exchange signatures & details -> stage -> validate -> commit -> save paired snapshots -> finish journals
```

The local process launches a second `duet --server` process for the other side.
That server can run either as a local child process or over SSH. The two
processes communicate over stdin/stdout using Duet's length-delimited bincode-2
transport (Protocol V6).

## Entry Points

`src/main.rs` installs error reporting, parses the command line through
`cli::parse_from_env()`, and dispatches to command-specific modules.

User-facing commands:

- `duet <profile> [path]`: synchronize a named profile, optionally restricted to
  a path under the local base.
- `duet --profile-file <file> [path]`: synchronize a profile file with a local
  remote and keep state next to that file (SSH remotes are rejected because the
  derived remote state directory is local to the client).
- `duet --dry-run <profile> [path]`: scan both sides, report actions, apply
  blockers (listing each prunable directory as one blocker without enumerating
  its contents), and the staging wave/capacity plan without writing to
  synchronized targets, probing clones, or saving state (state locks and server
  logs are still opened in the state directory).
- `duet recover <profile-or-statefile>`: summarize whether a local sync was
  interrupted and what to do next; `--clear` cleans up and flags reconciliation
  when needed (or moves damaged/unusable journals aside).
- `duet recover --remote <profile>`: inspect or clear remote-side recovery state
  using the profile's remote endpoint and selected remote state id.
- `duet --server`: run the RPC server used by another Duet process.
- `duet --version`, `--license`, `--help`: informational commands.

Hidden maintenance commands:

- `_snapshot <profile> [statefile]`: scan the local side and save a V3 snapshot.
- `_inspect <statefile>`: print the header (if V3) and entries from a snapshot.
- `_changes <profile> [statefile]`: print local changes against a snapshot.
- `_info <profile>`: print the profile file location.
- `_walk <path>`: print paths discovered by the scanner.
- `_recover <profile-or-statefile>`: hidden alias for `recover`.

`src/commands.rs` implements the informational and maintenance commands. Normal
synchronization is implemented in `src/orchestrator.rs`.

## Profiles And State

Profiles are parsed by `src/profile.rs`. A profile contains:

- local base path
- remote endpoint
- relative include/exclude location rules (absolute paths and `..` are rejected)
- optional ignore glob patterns under `[ignore]`
- optional disposable prune glob patterns under `[prune]`
- optional required relative paths under `[mountpoint]`
- an optional profile-specific minimum free-space reserve under `[staging]`

Outside `[ignore]` and `[prune]`, lines starting with `#` are comments; inside
`[ignore]` and `[prune]`, `#` starts an ordinary glob pattern (such as `#*#`).

Duet supports two profile sources:

- named profiles from `~/.config/duet/<name>.prf`
- explicit profile files passed with `--profile-file <file>` (local remotes only;
  SSH remotes are rejected)

Named profile state lives under `~/.config/duet`:

- local snapshot: `~/.config/duet/<profile>.snp`
- local state lock: `~/.config/duet/.<profile>.snp.duet-lock`
- local recovery journal: `~/.config/duet/.<profile>.snp.duet-apply`
- remote snapshot directory: `~/.config/duet/remotes/`
- remote snapshot file: `~/.config/duet/remotes/<local-id>`
- client id fallback: `~/.config/duet/client-id` (published under
  `.client-id.lock` via atomic hard link, or locked rename where hard links are
  unsupported)
- default server log: `~/.config/duet/remote.log` (created with mode `0600`)

Profile-file state lives next to the profile file:

- local snapshot: same path with extension `.snp`
- remote snapshot directory: same path with extension `.remotes`
- server log: same path with extension `.remote.log`

`orchestrator::local_ids()` derives the remote snapshot key from the machine id
(or persisted client id) and profile identity. This lets the remote side keep
separate remembered states for different clients and profiles.

Before reading or mutating a state file, each side acquires a non-blocking
exclusive `flock` via `session::StateLock` on `.<state>.duet-lock`. Lock
contention fails immediately; filesystems that do not support `flock` emit a
warning and continue, while transient lock errors such as `ENOLCK` fail closed.
Lock files are left in place so concurrent waiters always lock the same inode.

All snapshot writes use centralized atomic helpers in `src/state.rs`. Current
**V3** snapshots begin with the 8-byte magic `DUETSNP\0`, version byte `3`, and
a bincode-encoded `SnapshotHeader`:

- `pair_id`: 32-hex-character random id shared by both replicas (empty with
  `generation == 0` until the first paired save)
- `generation`: monotonically increasing committed-save counter (`u64`, starting
  at `1` once paired; `0` before the first paired save)
- `canonical_root`: optional resolved sync root path the snapshot describes
- `saved_at`: scan-start timestamp in Unix seconds (used for racy-clean checks)
- `pending_checkpoint`: optional attempt id of an interrupted sync
- `reconcile_required`: whether both sides must be compared in full before
  trusting the snapshot again

The decoder also reads headerless V1 snapshots and V2 (`DUETSNP\0` + `2`)
snapshots from older releases; the next sync that saves state rewrites them as
V3. No-op saves can refresh one or both sides; `preflight_state_save()` runs for
each side that will be saved before either side writes. No-op identity-refresh
saves persist verified file identities without incrementing `generation`.

Remote endpoints are parsed by `remote::parse_remote()` and support two forms:

- `<duet-command> <remote-base>` for a local child server
- `ssh <server> <duet-command> <remote-base>` for an SSH server

When `<duet-command>` is omitted, Duet uses `duet`.

## Module Map

```text
src/main.rs
  Crate module declarations, color_eyre setup, top-level command dispatch,
  and path expansion helper.

src/cli.rs
  pico_args parsing, SyncOptions, and Command enum.

src/commands.rs
  Help/version/license output, local recovery inspection/clearing, and hidden
  maintenance commands.

src/orchestrator.rs
  Main sync coordinator: profile loading, session checks, auto-recovery and
  reconciliation, SSH/local server launch, change/action flow, conflict
  resolution, bilateral staged wave execution, and paired state saves.

src/profile.rs
  Profile sources, profile parser ([ignore], [prune], [mountpoint], [staging]),
  locked atomic client-id creation, and state/log paths.

src/remote.rs
  Remote endpoint parsing, local/SSH server launch, process-group cleanup, and
  Protocol V6 client construction.

src/transport.rs
  Protocol V6 wire framing: DUETRPC\0 + version 6 handshake, startup timeout
  and stray-output quoting, length-delimited frames, and bounded bincode-2
  encode/decode.

src/rpc.rs
  Protocol V6 request/response definitions (rpc_methods! macro), DuetServer
  implementation, single-stream detail/apply state, and active-staged lock
  protection.

src/baseline.rs
  Synced-field BaselineDigest (contents, checksums, is_complete), per-file
  hybrid content comparison, and BaselineUse mode for scanning and scoped
  reconciliation.

src/session.rs
  StateLock (flock), canonical root opening, mountpoint checks, StateSession,
  PairGeneration agreement, root-change guard, and unattended bulk-delete guard.

src/root.rs
  SyncRoot retained directory handle, Stat wrapper, root-anchored one-component
  traversal (O_DIRECTORY | O_NOFOLLOW with platform-specific access flags for
  directories; O_NOFOLLOW | O_NONBLOCK for regular files), and verify_in_place()
  checks on both configured and canonical root paths.

src/inbound.rs
  Client-side validation of server-reported changes and migration entries
  against the profile's ScanFilter (scope, locations, ignore) and digests.

src/state.rs
  V1/V2/V3 snapshot load/save helpers, SnapshotHeader, scan collection,
  sub-second identity comparison, racy-clean rehashing, and bounded parallel
  content hashing.

src/journal.rs
  Recovery Journal V4 (duet-journal-v4): JSON-quoted paths, BLAKE2b-chained
  header, 5 in-place phase slots, and appended records, streaming bounded-line
  reader, quarantine (.duet-q-*), and damaged-journal set-aside (.duet-damaged-*).

src/recovery.rs
  Bilateral recovery planning (Nothing/CleanUp/FinishCleanUp/Reconcile),
  automatic settlement, manual clear/status formatting, temporary directory
  mode restoration, and verified stage/prune cleanup.

src/limits.rs
  Shared RLIMIT_NOFILE descriptor budget governing concurrency across scanning,
  hashing, output batching, and commit validation.

src/scan/mod.rs
  Root-anchored async filesystem scanner, ScanScope, ScanFilter, internal
  artifact filtering, and DirEntryWithMeta snapshot record.

src/scan/location.rs
  Include/exclude location rules and canonicalization.

src/scan/change.rs
  Change model and old-vs-current diff iterator.

src/actions.rs
  Per-path action model, conflict/identical classification, size formatting,
  depth-rolled-up summary listings (`--depth`), and local/remote action reversal.

src/resolution.rs
  Conflict display, prompts, ancestor restoration on conflict resolution,
  libc::poll readiness checks, and flicker-free interactive TUI (expandable
  directory tree folding, entry/subtree skipping, subtree bulk conflict
  resolution, and per-directory size sorting).

src/sync/
  Staged synchronization engine, split into focused submodules:
    mod.rs         - crate-internal and public re-exports
    plan.rs        - wave partitioning, splittable directory waves, hard-link
                     and staging budgets
    capacity.rs    - fstatvfs reserve computation, clone probing, credit tracking
    preflight.rs   - non-mutating destination and state-save preflight checks
    removal.rs     - directory-removal blocker inspection and authorized pruning
    stream.rs      - signature generation, DetailProducer, DetailFrame/FileByteChunk
    apply.rs       - DetailApplier streaming preparation state machine
    output.rs      - TempOutput batching, parallel fsync gate, publication
    cow.rs         - APFS fclonefileat (with ACL/xattr normalization & fallback)
                     and Linux FICLONE copy-on-write cloning
    staging.rs     - lazy side-local .duet-stage-* directory management
    commit.rs      - PreparedApply validation, forward/reverse commit passes,
                     reconstructed manifest merging, and commit/marker profiling
    directory.rs   - descriptor-relative directory ops, identity checks, and
                     WritableDirGuard
    durability.rs  - MutationDurabilityLedger, parent syncs, dir-mode journaling
    metadata.rs    - Unix permission/mtime updates and hard-link detection
    verify.rs      - target/output BLAKE2b verification and FileFingerprint receipts
    change.rs      - action-to-change helpers
    validate.rs    - path, manifest, change, and action structural validation
    tuning.rs      - SyncTuning negotiation and adaptive u64::isqrt windows
    testing.rs     - shared unit-test fixtures

src/rustsync.rs
  Embedded rsync-like rolling Adler-32 + BLAKE2b signature and buffered
  streaming comparison with equal-offset repeat-block preference (plus
  test-only compare/restore_seek helpers).

src/performance.rs
  Phase timings, staging capacity counters, and human/JSON performance reports.

src/progress.rs
  Terminal progress bars for scanning, hashing, transfer, and commit phases.

src/sync_error.rs
  Structured sync errors, OS error classification, and terminal control-char
  escaping.

src/utils.rs
  Sorted iterator merge helper, flock wrapper, and hex encoding.

build.rs
  Generates build metadata (with conditional VCS/Cargo.lock rerun triggers)
  consumed by --version and ServerInfo.
```

## Data Model

`scan::DirEntryWithMeta` is the core snapshot record. It stores the path relative
to the synchronization base plus metadata needed to detect and reproduce state:

- size
- modification time (whole-second `mtime` synchronized across replicas, plus
  `mtime_nsec` nanoseconds for local change detection)
- status change time (`ctime` seconds and `ctime_nsec` nanoseconds for local
  change detection)
- inode
- mode
- symlink target (compared as raw path bytes, preserving trailing `/` and `.`)
- directory flag
- legacy Adler-32 checksum and optional BLAKE2b-256 content digest for regular files

Entries are ordered by relative path. This ordering is important because change
detection and action construction are implemented as sorted merges.

`scan::Change` represents one side's difference from its saved snapshot:

- `Added(new_entry)`
- `Removed(old_entry)`
- `Modified(old_entry, new_entry)`

`actions::Action` merges the local and remote change streams for the same path:

- `Remote(change)`: a local-only change that should be applied to the remote
  side
- `Local(change)`: a remote-only change that should be applied to the local side
- `Identical(local, remote)`: both sides changed to equivalent state
- `Conflict(local, remote)`: both sides changed differently
- `ResolvedLocal(...)`: conflict resolved by updating the local side
- `ResolvedRemote(...)`: conflict resolved by updating the remote side

The `Local` and `Remote` names describe where an action is applied, not where the
change originated. This is why `actions::reverse()` is sent to the server: what
is local from one process's point of view is remote from the other.

## Scanning And Root Anchoring

Each side opens its synchronization root once at session start via
`session::open_root()`, producing a `root::SyncRoot` that retains an open
directory handle alongside both the configured path (which may traverse
symlinks) and the canonical resolved path. All scanning, hashing, preflight,
staging, commit, and pruning operations walk relative to this retained root one
component at a time without following symlinks (using `O_DIRECTORY | O_NOFOLLOW`
with platform-specific access flags for directories, and `O_NOFOLLOW |
O_NONBLOCK` for regular files), so a symlink swapped in for a directory can
never redirect Duet outside the root. `verify_in_place()` checks that both the
configured path and canonical path still resolve to the retained root before
commit and immediately before every snapshot save.

Scanning is asynchronous and implemented in `src/scan/mod.rs`.

`scan::scan_scope()` receives:

- retained `SyncRoot` (whose target device defines the scan filesystem)
- a serializable `ScanScope` containing the restricted path and compacted hard
  subtree exclusions
- include/exclude locations
- ignore globs (compiled with `(?s)` so `*` matches filenames containing line
  breaks)
- a Tokio `mpsc::Sender` for discovered entries

Location rules are canonicalized before local scanning and the remote scan RPC.
Equivalent relative paths are collapsed to their last source rule, while the
most-specific matching path controls descendants. This also makes `.` and the
bare root path equivalent without changing the serialized `Location` shape.

The scanner:

1. Prefixes canonical, sorted, unique location rules with the root path.
2. Walks directories relative to `SyncRoot` while honoring include/exclude rules
   and `ScanScope`.
3. Rejects hard-excluded entries before metadata or directory reads, preventing
   profile descendant includes from re-entering them.
4. Skips ignored entries and Duet's own internal artifacts (`.duet-stage-*`,
   `.duet-prune-*`), while failing fast on non-UTF-8 file names or symlink
   targets, unsupported special files, and filesystem boundary crossings inside
   the selected scope.
5. Reads symlink targets as metadata instead of following symlinks.
6. Sends reported entries through the channel as `DirEntryWithMeta`.

`state::collect_scan()` (called via `state::scan_scope_entries()` during normal
syncs and `state::scan_entries()` for unrestricted commands) directly owns and
polls the scanner future while receiving entries from the channel. Cancellation
drops the scan instead of detaching it; failures discard partial entries, and
successful results are sorted by path.

Restricted synchronization is handled at scan time. A path is scanned only when
it is under the restriction or is an ancestor of the restriction, allowing Duet to
avoid walking unrelated parts of large trees.

## Change Detection And Inbound Validation

`state::old_and_changes()` runs two operations concurrently:

- scans the current restricted tree (recording `scan_started` before scanning)
- loads the saved snapshot, if one exists

State loading uses `try_exists()`, rejects snapshots with unsorted or duplicate
paths, and returns path-aware read/decode errors so permission failures are not
mistaken for missing state. Entries that a profile now excludes
are dropped from each side's baseline without deleting files, adjusting tracked
counts and marking the snapshot for saving (`needs_save`); legacy internal
`.duet-stage-*`/`.duet-prune-*` entries are also dropped from the in-memory
baseline without deleting files (though dropping them does not independently set
`needs_save`). Temporary CLI `--exclude` paths remain in the baseline.

Change detection compares old and current sorted entries within the selected
scope:

- old only -> removed
- current only -> added
- both paths present with differing synced metadata or unverified content ->
  rehashed/checked and reported as modified if contents or synced metadata differ
- both paths equivalent -> no change

To catch same-second, same-size in-place edits without rehashing unchanged trees
on every run, Duet tracks `mtime_nsec`, `ctime`, and `ctime_nsec` alongside the
effective racy-clean cutoff (the earlier of `SnapshotHeader::saved_at` and the
snapshot file's `mtime`):

- Entries with unknown sub-second identity (loaded from V1/V2 snapshots, newly
  published files, or files modified after `scan_started` whose precise identity
  was cleared before saving) are rehashed on the next scan.
- Entries whose `mtime` or `ctime` is at or after the effective cutoff second
  (the racy-clean window) are rehashed; if a restricted sync carries forward
  unverified racy entries into a newer snapshot, their precise identity is
  cleared first so a later full scan still verifies them.
- Host-only metadata changes (such as a reverted `chmod` or a new hard link)
  trigger a rehash; if contents and synced metadata match, the file is not
  reported as modified, and the refreshed identity is persisted on no-op syncs
  without incrementing `generation`.

For added, modified, and rehashed regular files, `state.rs` computes Adler-32
and BLAKE2b-256 in one streaming pass via root-anchored `O_NOFOLLOW | O_NONBLOCK`
handles, verifying identity stability across the read. Cross-side content
equality and apply verification always use BLAKE2b-256.

When a requested scope contains V1 entries without BLAKE2b digests, each side
independently determines whether it must hash all current entries in that scope
(a peer whose snapshot already holds verified strong digests can reuse them),
while initial change comparison against a V1 baseline falls back to the legacy
metadata and Adler-32 fields. The client then fetches the remote scanned
manifest via `prepare_migration()` and updates baselines via
`set_migration_baseline()`. Hidden divergent edits with no visible metadata
change become synthetic conflicts rather than silent overwrites or deletions.
Multi-wave upgrades remain resumable if interrupted between waves, and empty
migrations persist the upgraded V3 snapshots.

Before merging remote changes or migration entries, the client validates every
remote path through `inbound::validate_changes()` /
`inbound::validate_entries()` using the profile's `ScanFilter`, and requires
BLAKE2b digests on current regular files (`Added`, `Modified` new entries, and
migration entries; `Removed` and old entries may lack digests during migration).
A faulty or compromised server cannot direct the client to read or write outside
the requested scope, location rules, or ignore patterns.

### Baseline verification and scoped reconciliation

Every scan computes a `baseline::BaselineDigest` over the canonical synced
fields of `restricted_old` (regular files: `path`, `synced_mode`, whole-second
`mtime`, `size`, and BLAKE2b `digest` / Adler-32 `checksum`; directories:
`path`, `synced_mode`; symlinks: `path`, whole-second `mtime`, raw `target`
bytes; excluding host-local `ino`, `mtime_nsec`, `ctime`, `ctime_nsec`,
directory `mtime`/`size`, and symlink `mode`/`size`). `BaselineDigest` holds a
`contents` hash, a `checksums` hash, and `is_complete`:

- When both sides are complete, `agrees_with()` compares the 32-byte `contents`
  hashes directly (ignoring Adler-32 checksums).
- Otherwise (when at least one side has digestless V1/hybrid entries), differing
  `checksums` hashes immediately report disagreement, while matching `checksums`
  return `None` and the client fetches per-file digests via
  `baseline_contents()` to compare every file that has a strong digest on both
  sides.

If the in-scope baselines disagree, Duet refuses normal 3-way `build_actions()`
and runs **scoped reconciliation**: both sides freshly re-hash all live files in
`scope` (`state::verify_current()` locally and `reconcile_scope()` remotely),
compare the live manifests with `build_migration_actions(&[], &[], ...)`, adopt
matching entries without creating actions, escalate real differences to
`Conflict` (which `--force` cannot bypass), use live `EntryCounts` for
bulk-deletion checks, and replace only the `scope` slice of each snapshot via
scope-validated `set_migration_baseline()` while advancing `generation` on save
(out-of-scope synchronized baseline entries are preserved, though host-local
precise identities on unsettled out-of-scope entries may still be cleared for
racy-clean protection). Passing `--reconcile` runs this same scoped
reconciliation directly via `BaselineUse::OutsideScope` (hashing in-scope files
on the first scan without a second pass), while still requiring an unrestricted
run if `recovery::Plan::Reconcile` is pending.

When either side loads a pre-V3 snapshot (`header.is_none()`), both sides also
compute `full_baseline_digest` over all profile-included entries; if the
in-scope baselines agree but the full baselines disagree, Duet prints a note
while still allowing a restricted sync to proceed (V3/V3 pairs skip the full
digest to stay proportional to `scope`).

## Session Checks And Conflict Resolution

Before scanning, both sides run `session::StateSession::open()`:

1. Verify every path listed under `[mountpoint]` exists relative to `SyncRoot`.
2. Read the snapshot preamble (`load_summary`) and inspect any recovery journals
   (`recovery::inspect`).
3. Verify `PairGeneration::agree()` (refusing snapshots saved by two different
   replica pairs) and check `canonical_root` (refusing moved roots unless
   `--allow-root-change` is set).
4. Plan and execute automatic recovery if journals are present or snapshots are
   out of step (`recovery::plan()`).

After local and remote changes are available, `orchestrator::sync()` merges them
with `utils::match_sorted()` and `Action::create()`.

Conflict handling depends on flags:

- `--batch`: print actions and abort if conflicts exist.
- `--force`: in batch mode, apply non-conflicting actions and skip unresolved
  conflicts (cannot bypass unresolved conflicts during V1 migration or
  reconciliation).
- `--interactive`: paged, expandable directory-tree terminal UI (`Enter`/`Space`
  to toggle fold, `Backspace` to jump to parent, `-`/`+`/`=` and `0`–`9`/`e` for
  fold depth, `-d <N>` for initial fold depth, `Tab`/`Shift+Tab` stopping on
  conflict directories (collapsed or expanded) and conflict entries, `x` to
  skip/unskip entries or subtrees on normal syncs, bulk `l`/`r`/`c` subtree resolution, `s` to toggle per-directory
  filename vs. largest-first aggregate size order, and `Shift+Up`/`Shift+Down`
  paging), buffered with DEC Mode 2026 synchronized output and `libc::poll`
  (with a macOS `select` fallback) so high file descriptors work reliably.
- default mode: ask about conflicts sequentially, then confirm before applying.
- `--yes`: proceed automatically only when there are no unresolved conflicts.
- `--dry-run`: print actions, run non-mutating local/remote preflight checks,
  blocker/pruning reports, and wave/capacity planning, and exit without writing
  to synchronized targets, probing clones, or saving state.

After resolution and unresolved-conflict dependency filtering, for unattended
runs (`-b`, or `-y` with zero unresolved conflicts),
`session::PlannedDeletions::count()` and `bulk_deletion()` block plans that
would delete every tracked entry in scope (including directory-only trees) or at
least 10 files representing 50% or more of tracked files on either side, unless
`--allow-bulk-delete` is passed (`--dry-run` prints a note instead when run
under those unattended conditions).

When resolving a conflict keeps a child entry whose ancestor directory was
removed or replaced with a file or symlink on the other side, `resolution.rs`
automatically restores the required ancestor directories (excluding resolved
children beneath unresolved directory conflicts). If restoring an ancestor
discards a replacement file or symlink, Duet reports this and requires explicit
confirmation for both `y` and `f`.

## RPC Boundary (Protocol V6)

`src/transport.rs` and `src/rpc.rs` implement Duet's Protocol V6 over
stdin/stdout, replacing the former `essrpc` layer and capability negotiation.
Both sides must speak `PROTOCOL_VERSION = 6`.

Transport guarantees (`src/transport.rs`):

- **Handshake:** both sides exchange the 12-byte preamble `DUETRPC\0` +
  little-endian `u32` version `6`. The client enforces a startup timeout
  (default 30 seconds, overridable via `DUET_STARTUP_TIMEOUT_MS`). Stray output
  from remote shell startup files (such as `.bashrc`) fails immediately and
  quotes up to 256 bytes of the unexpected text.
- **Bounded framing:** messages are split into length-delimited frames up to
  128 MiB (`MAX_FRAME_BYTES`), reassembled up to 1 GiB (`MAX_MESSAGE_BYTES`),
  and decoded with a bincode-2 limit of 8 GiB (`DECODE_LIMIT_BYTES`) to account
  for varint expansion. Any mid-message I/O failure or cancellation marks the
  transport permanently broken.

RPC methods are declared once via the `rpc_methods!` macro in `src/rpc.rs`:

- **Setup & session:** `set_base`, `set_remote_state_dir`, `server_info`,
  `select_remote_state_id`, `set_prune_patterns`, `begin_state_session`,
  `settle_interrupted`
- **Scanning, baseline verification & reconciliation/migration:** `scan_changes`,
  `baseline_contents`, `prepare_migration`, `reconcile_scope`,
  `set_migration_baseline`
- **Tuning, preflight & planning:** `negotiate_sync_tuning`,
  `set_state_generation`, `preflight_state_save`, `save_unchanged_state`,
  `set_apply_options`, `removal_blocker_report`, `preflight_apply`,
  `set_staging_policy`, `staging_filesystem_info`, `hard_linked_files`
- **Staged wave transfer & commit:** `set_actions`, `get_signatures`,
  `begin_detail_stream`, `next_detail_chunks`, `end_detail_stream`,
  `begin_staged_apply`, `apply_detail_chunks`, `apply_file_byte_chunk`,
  `finish_staged_prepare`, `abort_staged_apply`, `validate_staged_apply`,
  `commit_staged_apply`, `save_staged_state`, `complete_staged_apply`
- **Telemetry & recovery:** `stream_performance`, `recovery_status`,
  `clear_interrupted`

The server allows at most one active detail stream and one active staged apply
at a time, and rejects `set_base`, `set_remote_state_dir`,
`begin_state_session`, and `scan_changes` while a staged apply attempt is active
so its context and `StateLock` can never be replaced mid-attempt.

`ServerInfo` carries `duet_version`, and `--debug-info` prints client/server
versions, protocol version `6`, and the negotiated `SyncTuning`.

`rpc::server()` uses `DUET_SERVER_LOG` (`rpc::SERVER_LOG_ENV`) when provided or
falls back to `~/.config/duet/remote.log` (created with mode `0600`), and serves
requests over stdin/stdout until the client disconnects.

## Transfer, Staging, And Apply

The synchronization engine lives under `src/sync/`. Every sync runs through the
bilateral staged wave engine; there are no legacy non-staged apply paths.

### Signatures and deltas

For modified regular files, the destination computes adaptive-window signatures
with `get_signatures_with_config()` (window size `size.isqrt()` clamped to
negotiated `signature_window_min..=signature_window_max`, default 1 KiB–64 KiB).
`src/rustsync.rs` implements:

- `signature()`: rolling Adler-32 + BLAKE2b block index
- `compare_stream()`: buffered source reads (`BufReader`), empty-file/EOF
  handling, and equal-offset preference for repeated blocks so COW clones
  continue sharing identical regions (`compare()` and `restore_seek()` are
  retained as `#[cfg(test)]` helpers; production delta reconstruction lives in
  `sync/apply.rs`)

`DetailProducer` reads ordinary file frames directly in `sync/stream.rs`, and
spawns a cancellable, joinable background thread for delta (`compare_stream`)
production. For local-to-remote uploads, `FileBytes` payloads of at least 8 MiB
route through `apply_file_byte_chunk()`, while smaller payloads stay in normal
`apply_detail_chunks()` batches.

### Wave planning and splittable directories

`sync/plan.rs` partitions eligible actions into deterministic, path-sorted
bilateral waves bounded independently by each host's staging budget:

- **Splittable directory additions:** newly added directories (and directories
  replacing a file or symlink) may span multiple waves when their contents
  exceed `--staging-limit`. Intermediate waves create the directory with a
  private owner-only mode (`0700`, or `01700` when the final target mode is
  `0700` so an interrupted wave still triggers final mode and mtime restoration
  on resume without changing the snapshot format). Existing directories update
  mode after their contents.
- **Atomic dependency groups:** removed directories, directories replaced with a
  file or symlink, and new read-only directories with bidirectional contents
  stay together with their tracked descendants in a single wave.
- **Hard-link alias isolation:** before planning, both sides inspect file
  metadata targets (`hard_linked_files`) to find files with `nlink > 1`. Each
  hard-linked target is staged as a private replacement copy and budgeted in the
  wave's byte and inode limits; if an unplanned hard link appears later, apply
  refuses it cleanly and asks to rerun.
- **Free-space admission:** each host computes `usable = available - reserve`
  from `fstatvfs` (default reserve 5%). In `StagingBudget::fits`, zero-byte
  outputs always fit, while nonempty writes (including COW-backed modifications)
  require `usable >= block_size` before starting. `--dry-run` skips
  `probe_cow_clone` so it never writes into synchronized targets or staging.

### Staging, verification, and commit

`DetailApplier` stages regular outputs into a lazy side-local mode-`0700`
`.duet-stage-*` directory under `SyncRoot`:

- **COW cloning (`sync/cow.rs`):** for modified regular files, Duet attempts a
  same-filesystem clone of the verified old destination (`fclonefileat` on macOS,
  `FICLONE` on Linux), applies only literals and moved ranges, and keeps
  same-offset copied ranges shared. On macOS, cloned files have permissions,
  ACLs, and removable xattrs normalized before writing (ignoring undeletable
  `com.apple.provenance`). Unsupported clone errors or normalization failures
  fall back to full materialization once the unusable clone is successfully
  discarded; unexpected `fclonefileat` or cleanup errors propagate.
- **Output batching & durability (`sync/output.rs`):** each `TempOutput` uses a
  unique mode-`0600` name, verifies the expected BLAKE2b-256 digest while
  writing, applies final metadata, and joins a bounded batch (default 256 files,
  64 MiB, capped by `RLIMIT_NOFILE` and `DUET_SYNC_OUTPUT_BATCH_*` /
  `DUET_SYNC_OUTPUT_SYNC_WORKERS`). Batches `sync_all()` concurrently, capture
  `(dev, ino)` identity, and close without publishing.
- **Verification (`sync/verify.rs`):** existing destination targets are hashed
  once at validation and recorded with a `FileFingerprint` (`dev`, `ino`, `mode`,
  `nlink`, `uid`, `gid`, `size`, sub-second `mtime`/`ctime`); subsequent rechecks
  skip redundant destination re-hashing when the fingerprint matches and `ctime`
  is both sub-second and at least 1 second old. **Staged outputs are always
  re-hashed with BLAKE2b-256 immediately before publication**, and `sync_all()`
  runs again after final metadata is set before becoming visible.
- **Commit passes (`sync/commit.rs`):** after both sides seal outputs and pass
  the shared bilateral validation barrier, commits run concurrently: each side
  independently performs final revalidation (including
  `SyncRoot::verify_in_place()` and a fresh reserve check), durably enters
  `committing`, and executes two passes:
  1. Forward pass in action order creates directories (including replacing files
     or symlinks with non-empty directories), publishes files (no-clobber
     `linkat` for additions, descriptor-relative `renameat` for replacements),
     creates/updates symlinks, and applies non-directory metadata.
  2. Reverse pass handles child-before-parent removals, authorized pruning of
     ignored blockers (using bounded `.duet-prune-*` quarantine names),
     directory-to-symlink and native staged directory-to-regular-file
     replacements, and final directory metadata.
- **Durability & read-only parents (`sync/durability.rs`, `sync/directory.rs`):**
  `MutationDurabilityLedger` tracks exact identity-checked dirtied parent
  directories and retired directories, syncing remaining obligations
  deepest-first before entering `committed`. `WritableDirGuard` temporarily
  widens read-only destination parents (journaled via `dir-mode` and retired via
  `dir-mode-restored`, checking current mode before restoring so user `chmod`s
  are preserved). On Linux/Android, mode-`000` parent bootstrap uses `O_PATH`
  with identity verification; on Apple platforms it fails closed rather than
  chmodding by pathname.

After both sides reach `committed`, they save paired V3 snapshots concurrently
while both journals remain, each side re-verifying its own
`SyncRoot::verify_in_place()` before writing its snapshot; once both saves
succeed, both journals advance to `finished`, quarantine, and unlink.

## Recovery Journal V4 And Automatic Recovery

`src/journal.rs` implements the V4 recovery journal (`duet-journal-v4`), stored
next to the state file as `.<state>.duet-apply`:

- **Format:** line-oriented with a 64 KiB per-line cap, JSON-quoted paths (so
  newlines and special characters cannot forge records), and no 50-path cap.
  1. Header describing side, canonical root, `(dev, ino)` root identity, attempt
     id, target `(pair_id, generation)`, and every planned operation, terminated
     by a BLAKE2b header digest.
  2. Five preallocated fixed-size in-place phase slots (`prepared`,
     `committing`, `committed`, `state-save`, `finished`), forming a BLAKE2b
     hash chain rooted in the header digest and updated in place via an
     identity-checked `O_NOFOLLOW` handle without replacing the inode.
  3. Append-only progress records (`stage-name`, `stage`, `stage-entry`,
     `prune`, `dir-mode`, `recovery-dir-mode`, `dir-mode-restored`, `done`),
     each ending in a 32-hex-digit BLAKE2b tag forming a second, independent
     hash chain also rooted in the header digest.
- **Streaming & O(N) durability:** journals of any size are read in bounded
  lines without loading full text into memory; writes flush incrementally rather
  than reparsing the growing file.
- **Quarantine & damaged handling:** finishing, aborting, or settling first
  renames the exact journal inode to a discoverable quarantine name
  (`.duet-q-<state>-<nonce>`) in the state directory, verifies its identity,
  performs cleanup, unlinks it, and syncs the parent directory (or restores it
  if cleanup fails). `duet recover --clear` moves damaged, pre-V4, or
  mismatched-device journals aside to `.duet-damaged-<nonce>-<state>` (with the
  state filename truncated to at most 40 characters).

`src/recovery.rs` coordinates bilateral recovery at session start:

- **`Plan::Nothing`:** no recovery journals, reconciliation flags, or
  out-of-step snapshots; normal sync proceeds.
- **`Plan::CleanUp`:** interrupted in `preparing` or `prepared` (no targets
  mutated). Restores any temporary modes, removes verified `.duet-stage-*`
  entries (re-checking each `(dev, ino)` immediately before `unlinkat`/`rmdir`),
  removes the journal, and continues the sync.
- **`Plan::FinishCleanUp`:** interrupted in `state-save` or `finished` once both
  snapshots already record the journal's target `(pair_id, generation)`. Removes
  the leftover journal (skipping already-completed sync `dir-mode` records while
  still honoring any `recovery-dir-mode` records) and continues.
- **`Plan::Reconcile`:** triggered when any journal reached `committing` or
  later without both snapshots saved, when a snapshot carries
  `reconcile_required` / `pending_checkpoint`, or when snapshots are out of step
  (mismatched generations or missing on one side). Before settling anything, the
  orchestrator verifies the sync scope is unrestricted (refusing path
  restrictions or `--exclude`). Settlement then runs locally and then remotely,
  with each side durably marking its own snapshot `reconcile_required = true`,
  restoring temporary directory modes, cleaning verified staging/pruning
  artifacts, and removing its journals. The sync then scans both full trees
  from scratch (clearing baseline change lists): live entries that match on both
  sides produce `None` (adopted without creating an action), while every real
  difference becomes a `Conflict` for user resolution.

## Concurrency Model

Duet uses Tokio for orchestration and asynchronous filesystem scanning, with
blocking filesystem work (hashing, signature/delta generation, streaming disk
I/O, staged apply/commit, and snapshot saves) offloaded to
`tokio::task::spawn_blocking()` or scoped worker pools so Ctrl+C and server I/O
remain responsive.

Concurrency across scanning, hashing, output batching, and commit validation
shares a single `RLIMIT_NOFILE` descriptor budget in `src/limits.rs`
(`DESCRIPTORS_PER_PATH = 3`, `RESERVED_DESCRIPTORS = 64`), reducing
descriptor-exhaustion risk under low `ulimit -n` settings (always allowing at
least one worker even under extremely low limits).

Important concurrent phases:

- after local session setup completes and remote setup finishes, local and
  remote scanning and signature collection run concurrently
- inside `state::old_and_changes()`, local snapshot loading and scanning run
  concurrently
- each staging wave interleaves remote-to-local and local-to-remote preparation
  batches in one loop
- each staged side syncs bounded batches of private outputs and validates
  staged outputs through scoped worker pools (`DUET_SYNC_OUTPUT_SYNC_WORKERS`,
  `DUET_SYNC_VALIDATION_WORKERS`), while destination target validation runs
  sequentially
- local and remote staged commits run concurrently after the bilateral prepared
  and validated barrier
- local and remote snapshot saves run concurrently at every wave checkpoint

The scanner uses a flat global `VecDeque`/`FuturesUnordered` scheduler with at
most 64 directory scans active (clamped by `limits::workers`). File hashing
defaults to up to one worker per CPU capped at 64 (`DUET_HASH_WORKERS` may
override this above the CPU count, still capped at 64 and clamped by
`limits::workers`), reading in 1 MiB chunks (`DUET_HASH_BUFFER_BYTES`, up to
4 MiB), with out-of-order completion committed in deterministic path order.
Output sync worker panics are caught and returned as indexed batch errors.

## Platform Assumptions

The implementation is Unix-oriented:

- uses Unix metadata extensions (`st_dev`, `st_ino`, `st_mode`, `st_nlink`,
  sub-second `mtime`/`ctime`)
- syncs mode bits and whole-second mtimes, but not uid/gid, ACLs, or xattrs
- creates Unix symlinks and compares targets as raw bytes
- fails fast on unsupported special files (block devices, character devices,
  FIFOs, sockets) and filesystem boundary crossings inside the selected sync
  scope (special files outside a restricted path are skipped); uses `O_NONBLOCK`
  on opens/reopens so a raced-in FIFO cannot block indefinitely
- fails fast on non-UTF-8 file names and symlink targets

SSH support depends on the `openssh` crate and assumes passwordless
authentication with strict known-hosts checking. Remote commands use the native
multiplexing client so a terminal SIGINT cannot kill a per-command SSH helper.
The control master closes with the initial connection instead of persisting after
an abrupt client exit.

## Failure Boundaries

For mutating syncs, snapshot saves start only after both sides have durably
committed a wave, and run concurrently with each side re-verifying its own
`SyncRoot::verify_in_place()` before persisting its snapshot. No-op
identity-refresh and empty-migration saves bypass wave commits (preflighting
before saving), and recovery settlement can write a `reconcile_required`-flagged
snapshot before scanning so the need to reconcile survives journal removal. On
a precommit failure — including a final-revalidation failure when neither
journal has durably entered `committing` — Duet attempts to abort private
staging and remove the journals, leaving the previous snapshots valid (if abort
cleanup itself fails, the precommit journal remains for automatic cleanup on
the next run). Once either journal durably enters `committing`, a failure
retains the V4 recovery journal: if both snapshots already recorded the wave's
target `(pair_id, generation)`, the next run cleans up via `FinishCleanUp`
without reconciling; otherwise the next unrestricted `duet <profile>` run
cleans up verified temporary state and reconciles both trees in full without
deleting or overwriting files by guesswork.

Permission, encoding, special-file, and boundary errors are fail-fast. Scanner
errors propagate through `state::collect_scan()` / `state::scan_scope_entries()`,
state file existence checks use `try_exists()`, local and remote state saves
preflight and report errors, and all user-facing paths, symlink targets, profile
names, and recovery messages escape terminal control characters.

The first SIGINT before a wave commit cancels cooperatively between completed
RPC/batch operations, aborts private staging, and exits with code 6 without
changing targets or snapshots. Once commit starts, cancellation is deferred
through that wave's state save and journal cleanup: after an intermediate wave
Duet exits with code 6 before the next wave, while after the final wave the sync
completes normally. A second SIGINT kills an isolated local server process
group, if present, and exits immediately with code 6, leaving V4 journals for
automatic recovery on the next run.

The commit phase performs real filesystem mutations on both sides. File content
writes and snapshot writes use temporary/atomic output where practical, but the
two hosts and a multi-entry synchronization are not globally atomic.
