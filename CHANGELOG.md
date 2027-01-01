# Changelog

## Unreleased

## 0.10.1 - 2027-01-01

Protocol V6, snapshot V3, and journal V4 are unchanged; `0.10.1` interoperates
with `0.10.0` peers without upgrading both sides at once.

### Added

- Added `-d, --depth <N>` to roll up displayed changes deeper than `N` levels below `[path]` into directory summary lines showing direction, total size, change-kind counts, and conflicts (`0` prints a single total summary line; also supported by `_changes`, and sets the initial fold depth in `-i`/`--interactive`).
- Added expandable directory tree folding in `-i`/`--interactive` mode (`Enter`/`Space` to toggle fold, `Backspace` to jump to parent, `-`/`+`/`=` and `0`–`9` to adjust fold depth, `e` to expand all, `Tab`/`Shift+Tab` stopping on conflict directories whether collapsed or expanded, bulk `l`/`r`/`c` conflict resolution on directory rows, and per-directory aggregate size sorting with `s`).
- Added `x` in `-i`/`--interactive` mode to skip or unskip individual entries or directory subtrees (including conflicts) for the current sync without modifying either side or their snapshots.

### Changed

- CLI errors now print in a cleaner, human-readable format (`Error:` with indented causes and standalone `Hint:`/`Next:` copy-pasteable commands without backticks) instead of Rust's numbered crash-dump frames, source locations, and backtrace prompt; setting `RUST_BACKTRACE=1` (or `full`) still prints the full debug report.
- `duet recover` now puts suggested commands on their own indented line without backticks for easy copy-pasting.
- Unsupported special-file scan errors now identify the file type (Unix socket, FIFO, character device, or block device) and suggest ignoring or excluding it via `[ignore]`, `[prune]`, profile `-` rules, or `--exclude`.

### Fixed

- Eliminated screen blinking during `-i`/`--interactive` redraws by computing frames before updating the terminal, buffering output on `Term::buffered_stderr()`, and wrapping redraws in DEC Mode 2026 synchronized output.
- Fixed an excluded special file still failing a scan when a profile also contained a descendant include rule beneath it.

## 0.10.0 - 2026-12-28

### Added

- Added an interactive `s` toggle between filename order and largest-first file size, preserving selection and updating size order after conflict resolution.
- Added profile-level `[staging]` `reserve = <size|percent>` configuration, with `--staging-reserve` taking precedence.
- Added an optional `[mountpoint]` profile section listing relative paths that must exist inside both sync roots; a sync refuses to scan either side while one is missing.
- Added a default-on guard that stops `-b` and `-y` from deleting everything tracked in scope, including directory-only trees, or at least 10 files that make up half or more of the tracked files, on either side. `--allow-bulk-delete` overrides it, prompts still ask as before, and dry runs only print a note.
- Added `--allow-root-change`; without it, a sync is refused when either sync root resolves to a different directory than the one its snapshot was saved for.
- Added automatic recovery from interrupted syncs: just run `duet <profile>` again. If no files had been changed, or everything had already been saved, it cleans up, says so in one line, and goes on. Otherwise it restores temporary directory modes, removes its own staging and pruning leftovers, and compares both sides in full: what is the same on both is adopted without copying or asking, and every difference is a conflict to resolve, so nothing is deleted or overwritten by guesswork. `-b` stops and lists the conflicts, and a run restricted to a path or with `--exclude` is refused until an unrestricted one has recovered. The same happens when the two snapshots are of different syncs, or when only one side has one; previously both were errors.
- Added a check that both snapshots record the same about the paths of a sync. Older releases never compared them, so the snapshots could disagree without anyone noticing, and Duet then planned changes that made no sense, such as deleting a file that neither side has. If they disagree, a sync now says so, reads the files in its scope on both sides, adopts what is the same, and presents every other difference as a conflict. Only the part of both snapshots about that path is replaced, so there is no need to compare everything. If snapshots of older releases disagree elsewhere, a restricted sync points that out.
- Added `--reconcile`, which does the same on request: `duet --reconcile <profile> [path]` compares both sides without relying on what the snapshots say about that path. Recovering from an interrupted sync still takes an unrestricted one.
- Added a time limit for the server to start, 30 seconds unless `DUET_STARTUP_TIMEOUT_MS` says otherwise. If a shell startup file such as `.bashrc` prints something on the remote host, or a different Duet version answers, the sync stops at once and says so, quoting the unexpected output.

### Changed

- Both sides must now run a Duet with the same protocol version, which is 6; upgrade them together. Compact messages with bounded sizes replace the previous RPC layer, and capabilities are no longer negotiated. `--debug-info` shows both versions and the tuning in use instead.
- Every sync now uses staged synchronization, including the one that upgrades V1 snapshots, which is no longer limited to a single wave. If such an upgrade is interrupted between waves, the next sync continues with the remaining changes. The other ways to apply changes are gone.
- Recovery journals have a new V4 format, which older markers are not converted to: if an older release left one behind, Duet says so, and `duet recover --clear` moves it aside. File names are quoted, so that line breaks and other special characters cannot damage the journal. It lists every planned and finished change instead of the first 50, along with everything temporary that has to be cleaned up, and is only written to while it is the same private file. Digests cover every record, so that recovery never acts on a damaged one. Journals of any size are read in bounded pieces.
- `duet recover` now says in a few lines whether files were changed, how far the sync got, and what to do next. `duet recover --clear` also cleans up, makes the next sync compare both sides in full if files may have changed, and moves a damaged journal aside instead of refusing to clear it. That is also the way out if the file system with the sync root has another device number since the interruption, because Duet then cannot tell whether it is the same directory. Deleting a journal by hand is never necessary.
- `--staging-limit` now also applies within new directories, whose contents arrive in as many waves as they need instead of having to fit into one. Until the last of them, the directory is only accessible to its owner; then it gets its mode and modification time. The same goes for directories that replace a file or symlink, and existing directories change their mode after their contents. Directories that are removed, or replaced with a file or symlink, still change in one wave together with their contents, and so do new read-only directories whose contents go in both directions.
- `--dry-run` no longer writes anything into either sync root, so it works on read-only ones. It therefore cannot tell whether the filesystem can clone files, and says so if the sync depends on that. Real syncs only test it if they modify files.
- `--dry-run` now always lists what would be pruned from directories that are going to be removed, instead of only when something else prevents the removal.
- Large modified files are compared much faster where they differ, because reading them no longer takes one system call per byte. Blocks that occur several times, such as long runs of zeros, are now matched at the same offset if possible, so that clones keep sharing them.
- Files that a sync replaces, changes, or removes are hashed once before the commit, and only again if their identity, size, mode, or timestamps change afterwards, or if those are too recent or too coarse to show every change. Staged files are still hashed right before they are published.
- Split the synchronization engine in `src/sync.rs` into modules under `src/sync/`, without changing what it does.
- The number of files that scanning, hashing, staging, and validation open at the same time now depends on the open file limit (`ulimit -n`).
- Errors now say either that the sync stopped before modifying any files, or that it was interrupted while applying changes and which command recovers from that.
- Directories replaced with regular files now use staged synchronization, so they respect `--staging-limit` and `--staging-reserve`, and an interruption before the commit leaves the directory untouched.
- Changing the mode or modification time of a hard-linked file now replaces only the synchronized name, instead of also changing its other names. The private copy this takes counts toward `--staging-limit` and `--staging-reserve`.
- Published files are synced to disk once more after receiving their final mode and modification time, before they become visible.
- Snapshots now record sub-second mtime and ctime in a new V3 format, with a header holding an id shared by both replicas, a generation that counts committed saves, the resolved sync root, and the scan time. A sync is refused if the two snapshots were saved by different pairs of replicas. V1 and V2 snapshots are still read and are rewritten as V3 by the next sync that saves state; older Duet releases cannot read V3.
- Lines starting with `#` in `[ignore]` and `[prune]` are now glob patterns rather than comments, so patterns such as `#*#` work.
- Profile location rules (`+`/`-`) with absolute paths or `..` components are rejected when the profile is loaded.
- Display remote-to-local transfer hints as `local <- remote` to match the sync plan's direction layout.
- Show right-aligned binary file sizes before filenames in sync plans and local change listings; directories and symlinks leave the size column blank, unresolved conflicts show the larger file size, and resolved conflicts show the selected version's size.
- Clarified dependency-group staging-capacity failures with human-readable sizes, the minimum-free-space reserve policy, and actionable `--staging-reserve` guidance.
- Replaced staged commit's action-inferred directory durability discovery with an exact identity-checked, descriptor-relative mutation and retirement ledger that records only successfully dirtied namespace parents, retires only descriptor-verified and confirmed-unlinked directories, and syncs remaining obligations deepest-first before syncing accumulated recovery records and entering the committed phase.
- Parallelized staged-output commit validation with bounded deterministic workers, reduced recovery-marker writes, skipped irrelevant directory durability discovery, and added local/remote staged commit subphase profiling.
- Reconstructed staged checkpoint manifests with a linear move-based merge and reused immutable commit-plan data across validation, mutation, and durability planning.
- Cached immutable staged-output identities and reused validated destination-parent identities, avoiding redundant metadata syscalls while preserving publication, content, metadata, recovery, and durability checks.
- Reused a single-use validated staged-output receipt to skip only the duplicate commit-start staged-file hash; commit still fully validates targets and capacity, and publication still rehashes each staged output immediately before mutation.
- Added local and remote staged-marker lifecycle profiling for prepare, state-save, finish, unlink, and marker-directory durability steps without changing synchronization behavior.
- Recovery journals now change phase in place, with five preallocated fixed-size BLAKE2b-256 hash-chained slots, instead of being replaced each time. Removing one moves it aside first, and puts it back if anything about it is unexpected.

### Security
- The client now checks everything the server reports against the profile's locations, ignore patterns, and restrictions, so that a faulty or compromised server cannot make it write anywhere else.
- Synchronized files are now opened, changed, and removed relative to an open handle of the sync root, one directory at a time and without following symlinks. A symlink that is put in place of a directory, even during a sync, can no longer redirect Duet outside of the root. Each side opens its root once per sync; if another directory takes its place, or a symlink leading to it changes, the sync stops: without touching either directory before the changes are committed, and keeping the recovery markers instead of saving a snapshot afterwards.
- The remote log, which names synchronized files, is now readable only by its owner.
- Control characters in symlink targets, in lists of paths that block a removal, in recovery descriptions, in profile names, and in error messages are now escaped before they reach the terminal.

### Fixed
- Fixed syncs that only delete files or change metadata being refused when the filesystem has less free space than the reserve, although `--dry-run` accepted them.
- Fixed syncs that change a file through a clone being planned, and accepted by `--dry-run`, without the one free filesystem block that they need to start.
- Fixed Ctrl+C and the connection to the server having to wait while the local side reads or writes files.
- Fixed "too many open files" errors with a low open file limit.
- Fixed a comparison of a large file continuing in the background after its sync had stopped.
- Fixed prompts failing when the terminal has a file descriptor of 1024 or more.
- Fixed interrupted syncs leaving read-only directories writable.
- Fixed deletions being undone after both recovery markers of an interrupted sync had been cleared by hand; the next sync now reports such differences as conflicts.
- Fixed file names with line breaks corrupting the recovery marker partway through a sync, and never matching `*` in `[ignore]` and `[prune]` patterns.
- Fixed ignored directories with long names failing to be pruned, because their temporary names became too long.
- Fixed a crash while a recovery marker was being removed leaving it under a name that nothing looked for.
- Fixed reads of files that were replaced with a named pipe waiting forever.
- Fixed paths that a profile starts to exclude staying in the snapshots, where they counted as tracked files in the bulk deletion guard. Both sides now forget them without deleting anything, even if only one snapshot lists them. Paths left out with `--exclude` stay in the snapshots as before.
- Fixed syncs that replace a file or symlink with a non-empty directory being refused, or inspecting paths behind the replaced symlink.
- Fixed two hard links whose metadata changes in the same sync failing partway through.
- Fixed removals and additions of files, directories, and symlinks in read-only (`0555`) directories being refused, and symlinks being recreated when only their modification time changes.
- Fixed interrupted syncs leaving an empty staging directory and a recovery marker behind in a read-only sync root, and reporting the same cleanup failure twice.
- Fixed symlink metadata updates failing when something reads the symlink at the same time, or truncating its access time to whole seconds.
- Fixed resolved conflicts being refused when the other side had removed a directory above the kept entry, or replaced it with a file or symlink; those directories are now kept or restored too. Duet says so when this discards a replacement, and asks for confirmation before going on.
- Fixed errors while listing a staging directory being mistaken for its end.
- Fixed inverted ACL checks and undeletable `com.apple.provenance` attributes making private clones fail on macOS; an unusable clone now falls back to a full copy.
- Fixed overlapping syncs and recoveries of one profile overwriting each other's snapshots; each side's state file is now locked before it is read, and a second run stops at once.
- Fixed upgrades from V1 snapshots deleting or overwriting files whose contents had changed without a visible timestamp change; they are reported as conflicts. An upgrade that finds nothing to synchronize now saves the new snapshots instead of repeating on every run.
- Fixed syncs into a symlinked sync root failing with `is not a directory`.
- Fixed `--profile-performance` and `--profile-performance-json` reporting nothing when there was nothing to synchronize.
- Fixed missed same-size edits made within the same second as the last sync, by comparing sub-second mtime and ctime and rehashing files whose timestamps are not older than the snapshot that last verified them, including across restricted syncs, unresolved conflicts, and slow syncs. Files that Duet has just written, or that V1 or V2 snapshots recorded, are rehashed once by the next run, which saves the verified identities even if it finds nothing to synchronize.
- Fixed host-only metadata changes, such as a reverted chmod or a new hard link, being reported as modifications of files whose contents and synchronized metadata are unchanged.
- Fixed files and symlinks on another filesystem being silently skipped and treated as deleted; scans now refuse any selected entry that crosses a filesystem boundary, and scanning and pruning under a symlinked sync root use its target's filesystem.
- Fixed leftover `.duet-stage-*` and `.duet-prune-*` paths being synchronized as user data; ones that older releases already recorded are dropped from the snapshot without being deleted.
- Fixed a file or symlink touched while Duet was updating its metadata having the new modification time recorded as already synchronized.
- Fixed missed symlink edits that only add or remove a trailing `/`, repeated separators, or `.` components.
- Fixed opaque serialization failures for non-UTF-8 file names and symlink targets; scans now stop with an error naming the path.
- Fixed concurrent first runs observing an empty client id file or choosing different ids; running out of file locks (`ENOLCK`) is now reported instead of risking a second id.
- Fixed panics when displaying out-of-range modification times or non-UTF-8 location rules, misclassified OS error codes, and ignored errors when checking for existing remote state.
- Fixed staged synchronization of directories replaced with symlinks, applying tracked descendant removals before the replacement while preserving external targets, removal blockers, and conflicting descendants.
- Fixed permission-denied failures when staging modifications to read-only files on macOS by normalizing private clone permissions before opening them for writes.
- Fixed staged creation of missing destination directories on Linux by normalizing restrictive umask results through descriptor-relative operations before reopening the exact directory with a descriptor usable for metadata updates.

## 0.9.2 - 2026-08-09

### Added
- Added repeatable CLI-only `--exclude <path>` hard scan exclusions, including restricted-sync composition, preserved excluded baseline state, removal safety, and the append-only `scan-excludes-v1` method-47 RPC.
- Added the `staged-apply-v1` capability and append-only RPC methods for bilateral prepare, validation, commit, state save, and exact-attempt completion.
- Added V2 apply recovery markers with durable prepare/commit phases and identity-checked, retry-safe cleanup of abandoned precommit staging.
- Added subprocess SIGINT coverage for cancellation at the prepared barrier and deferred interruption after staged commit completes.
- Added `--staging-limit` and `--staging-reserve`, with a 5% per-filesystem default reserve, dry-run wave reporting, and staging capacity counters in human and JSON performance profiles.
- Added checkpointed bilateral staging waves so plans larger than one wave save clean canonical checkpoints before continuing.
- Added prepare-time APFS clone and Linux reflink support for modified regular files, preserving atomic publication while reducing physical staging to changed blocks where supported.

### Changed
- Made streamed progress identify preparation versus legacy synchronization, transfer direction, current path, staging wave, and final sealing work.
- Added post-stream staged progress for validation, commit, snapshot saving, and checkpoint finalization, and exposed validation as a separate performance phase.
- Changed supported streamed synchronization to reconstruct, verify, fsync, and seal every regular-file output in the current wave before either side mutates that wave's synchronized targets, then validate both plans before crossing a shared commit fence.
- Made the first Ctrl+C cooperatively abort before commit or defer through commit, state save, marker cleanup, and server shutdown after the fence; a second Ctrl+C still forces an immediate code-6 exit.
- Kept legacy peers compatible by retaining their existing apply paths with an earlier non-cancellable boundary.
- Switched SSH command execution to native multiplexing with a non-persistent control master and explicitly wait for local and remote server children during graceful shutdown.
- Changed Ctrl+C during an intermediate committed wave to finish that checkpoint and stop before the next wave; a deferred final-wave interrupt still finishes successfully.
- Enforced host-local staging reserves during materialized writes, after durability barriers, and immediately before commit, while retaining default legacy fallback for peers that cannot negotiate the policy.

### Fixed
- Prevented directory-removal preflight from following a tracked child symlink and misreporting the symlink target's contents as unexpected blockers.
- Kept destructive directory actions pending when unresolved descendant conflicts are skipped, preventing tracked children from being misreported as unexpected removal blockers.
- Fixed Ctrl+C only terminating the signal-handler thread while synchronization continued in the background.
- Added validation checkpoints that detect prepared output identity or content changes before the fence and immediately before publication.
- Prevented precommit cancellation from orphaning recovery markers or staging, including retries after partially completed cleanup.
- Corrected commit and state-save recovery guidance to require tree and snapshot reconciliation instead of rerunning against stale state.
- Batched staged-output recovery-record durability at sealed-output boundaries instead of syncing and reparsing the growing marker for every file, avoiding a severe many-small-file performance regression.
- Verified streamed output incrementally while writing full-file and delta data, avoiding an extra complete staged-file read while retaining commit-time validation.
- Classified native no-space and quota errors explicitly and kept reserve failures in the abortable precommit path.

## 0.9.0 - 2026-07-28

### Added
- Added BLAKE2b-256 content identity and verification, versioned V2 snapshots, append-only V2 RPC methods, and automatic scope-aware migration from legacy state.
- Added `--prune-ignored` to explicitly delete ignored files or directories that block removal of a synced parent directory.
- Added `[prune]` profile patterns for disposable ignored content that may be pruned automatically when blocking synced parent directory removal.
- Added structured local/remote preflight blocker reports for directory removal blockers.
- Added profile-aware `duet recover <profile>` and `duet recover --remote <profile>` recovery marker inspection and clearing.

### Changed
- Removed duplicated byte counts from the streamed SSH transfer progress message.
- Normalized progress display styling across scanning, content hashing, and streamed transfer.
- Interactive mode now uses Shift+Up/Shift+Down page navigation and preserves the selected row when moving a page at a time.
- Strong-capable peers now use BLAKE2b-256 for cross-side equivalence, stale file checks, and final output verification while retaining Adler-32 only for negotiated compatibility and rustsync rolling blocks.
- Snapshot maintenance now hashes complete file contents and writes the current version atomically.
- Expanded `--dry-run` to run the full non-mutating preflight checks, including local and remote directory removal blocker reports.
- Bounded directory scanning globally to 64 concurrent reads and made content hashing CPU-parallel across files, defaulting to up to one whole-file worker per available CPU (maximum 64) while preserving deterministic results.
- Reused one private staging directory in the first output parent per side-local apply phase, verified published parent identities, and batched source-stage and destination-parent durability barriers while retaining per-file output durability.
- Batched private regular-file outputs by count and content bytes, synced each batch concurrently with bounded portable workers, and published only fully synced batches in action order before recording recovery progress.
- Kept restrictive destination-parent modes unchanged while outputs are pending, limited pending descriptors using `RLIMIT_NOFILE`, and recorded each successful ordered publication before attempting the next batch item.
- Made streamed apply fail closed after any frame error, recorded file completion immediately after successful publication syscalls, validated parent identity before temporary chmod, and converted output-sync worker panics into deterministic batch errors.
- Replaced output-parent pathname chmod bootstrap with verified retained-inode descriptors on Linux/Android and fail-closed handling where no safe permission-independent descriptor is available.

### Fixed
- Made scan cancellation own and stop in-flight work, and prevented scan failures from exposing partial entries.
- Detect Adler-32 collisions during state migration as conflicts instead of silently treating divergent files as equivalent.
- Kept staged files and new directories private and applied final file metadata before publication.
- Made the most-specific location rule win, with later rules winning for equivalent paths, and fixed `+.` and bare `+` root includes.
- Report ignored and excluded children separately when they block destination directory removal, instead of presenting all blockers as unexpected children.
- Kept ignored directory removal blockers blocking unless `--prune-ignored` is explicitly supplied or the pattern is listed in `[prune]`.
- Ignored symlink permission bits when rechecking remove/replace targets, matching Duet's existing symlink metadata behavior.

## 0.8.8 - 2026-06-20

### Fixed
- Released scanner directory concurrency permits before recursive descent to avoid hanging on deeply nested trees.
- Reported restricted scans that would cross a filesystem boundary on the way to the requested path instead of treating tracked entries as removed.
- Batched small and medium streamed file-byte frames over SSH to avoid one apply RPC per file while preserving the dedicated large-file transfer path.
- Raised the streamed file-byte chunk RPC cutoff from 64 KiB to 8 MiB based on SSH benchmarks, keeping medium payloads in batched detail frames.

### Added
- Added a public `duet recover` command to inspect unfinished apply markers and optionally clear them after manual recovery.

### Documentation
- Updated architecture notes for streamed apply RPCs, file-byte chunk routing, and staged output verification.

## 0.8.7 - 2026-06-18

### Added
- Added stable remote-state identity selection that preserves existing legacy remote state files while using stable IDs for new state.
- Added a persisted client ID fallback when the machine ID is unavailable.
- Added validation for RPC-selected remote state IDs and named profile names.

### Changed
- Hardened restricted-path normalization to resolve paths against their intended base before enforcing sync-root boundaries, including symlink-aware parent handling.
- Rejected `--profile-file` SSH remotes when the derived remote state directory would be local to the client.
- Limited non-streamed detail transfer to avoid materializing very large payloads when a peer cannot stream details.
- Documented basename-only ignore glob behavior and unsupported spaces in remote profile entries.

### Fixed
- Flushed serialized state snapshots before committing atomic state writes and kept local recovery markers until both local and remote state saves succeed.
- Rejected unknown CLI arguments, extra positionals, unsafe named profile paths, and sync-only flags on hidden maintenance commands.
- Fixed profile include/exclude parsing when markers are preceded by whitespace.
- Validated deserialized action, state, RPC, and scan paths before filesystem access.
- Created apply temporary files with randomized `create_new` names instead of truncating predictable paths.
- Validated diff signatures, delta windows, detail ordering, expected detail kinds, and staged output contents before recording synchronized state.
- Detected stale diff sources before applying deltas.
- Reported unsupported special files and filesystem-boundary crossings inside the requested sync tree instead of silently propagating removals.
- Fixed short-read handling and invalid-window errors in the rsync-style comparison and restore paths.
- Propagated `_walk` scanner errors.
- Escaped control characters in user-facing action paths and structured sync errors.
- Removed an unused `scan::self` import warning in normal builds.

### Documentation
- Refreshed README usage for profile-file, debug-info, and performance flags.
- Updated architecture notes for recovery, RPC capabilities, and remote state ID selection.

## 0.8.6 - 2026-06-18

### Added
- Added build-time version suffixes for unreleased commits and dirty working copies while keeping RPC version negotiation on the package version.

### Fixed
- Preserved append-only RPC method ordering for file-byte chunk streaming so existing essrpc method numbers remain stable.
- Clamped RPC detail stream size requests to negotiated server limits.

## 0.8.5 - 2026-06-17

### Added
- Added developer-facing sync performance profiling flags for phase timings, transfer counters, and optional JSON output.
- Added hidden `DUET_SYNC_*` environment overrides for experimenting with sync tuning values during profiling.
- Added streamed sync server-side performance telemetry to separate transport time from remote detail/apply work.
- Added a `file-byte-chunks-v1` streamed apply fast path that uses byte-optimized RPC parameters for large whole-file uploads.

### Changed
- Split streamed sync performance profile output into detail-generation and apply sub-phases for both directions.
- Lowered the preferred adaptive signature-window ceiling to 64 KiB to avoid large-window diff performance cliffs observed during profiling.
- Increased preferred detail chunk and payload sizes to 64 MiB to reduce SSH round trips for large file transfers.
- Reduced allocation overhead when streaming many small whole-file changes.
- Reused the streamed apply recovery-marker append handle to reduce per-file apply overhead.

## 0.8.0 - 2026-06-17

### Added
- Added `sync-tuning-v1` capability negotiation so newer clients and servers can agree on signature-window and detail-stream batching settings without requiring lockstep upgrades.
- Added adaptive per-file signature windows for modified files, using the square root of the file size clamped by negotiated limits.
- Added debug output for the selected sync tuning values.

### Changed
- Increased preferred detail chunk and payload sizes from 1 MiB to 4 MiB when both peers support sync tuning negotiation.
- Made signature and delta application use the window size carried by the received signature or delta instead of assuming the local legacy window size.
- Kept legacy sync tuning as the fallback for older peers that do not advertise `sync-tuning-v1`.

### Development
- Ignored local `.opencode` configuration in version control.

## 0.7.1 - 2026-06-16

### Added
- Created missing parent directories when syncing added files to a peer that advertises support for creatable added parents.
- Added `creatable-added-parents-v1` capability gating so newer clients can avoid unsafe behavior with older servers.

### Fixed
- Prevented non-empty directory removals from being applied without preflight checks for untracked children.
- Improved unfinished apply recovery messages so interrupted syncs are easier to inspect and resolve.

### Development
- Cleaned up hardening plan documentation.

## 0.7.0 - 2026-06-04

### Added
- Added phase-specific apply recovery markers that record interrupted apply attempts.
- Added operation summaries, committed-operation records, committed-step records, staged-file records, and correlation IDs for recovery markers.
- Added an apply recovery inspection command.
- Added tests for post-preflight remote permission races.

### Changed
- Hardened change application by unifying file content staging and recording both staged and direct apply commit steps.
- Tightened Unix mode handling to synchronize permission and special bits without treating file-type bits as normal mode metadata.
- Improved apply recovery advice with more specific guidance about removed paths, metadata operations, and file content changes.

### Fixed
- Replaced setup panic paths with structured errors.
- Expanded permission preflight checks before applying changes.
- Preserved structured setup and RPC error source chains.
- Rendered local profile setup errors, remote server setup errors, and general setup errors consistently through the sync error model.

### Documentation
- Added and revised permission-handling documentation, including metadata model and skip policy notes.
- Updated architecture documentation and consolidated permissions follow-up docs.

## 0.6.0 - 2026-06-03

### Added
- Added permission behavior tests and enabled permission stress tests.
- Added documentation analyzing permission-handling problems and tradeoffs.

### Fixed
- Propagated scan permission errors instead of treating unreadable paths as ordinary deletions or updates.
- Reported local and remote state file permission errors with better context.
- Preserved remote permission error context across RPC boundaries.
- Returned apply permission errors and preflighted readonly apply conflicts.
- Shortened streamed apply temporary filenames to avoid path length problems.

## 0.5.0 - 2026-06-03

### Added
- Added profile-file sync support.
- Added local sync integration tests and regression tests around refactor seams.
- Added remote protocol negotiation and made remote protocol negotiation run before sync behavior depends on server capabilities.
- Added streamed detailed change transfer to avoid materializing all detailed changes before applying them.
- Added batching for streamed detail frames and progress reporting for streamed syncs.
- Added a sync debug information flag that reports protocol and capability negotiation details.

### Changed
- Refactored the command entry point into focused modules.
- Split sync orchestration into explicit phases.
- Propagated errors through straightforward refactor paths instead of hiding them behind older control flow.

### Fixed
- Fixed tab navigation behavior when there are no conflicts.

### Documentation
- Added architecture documentation.

## 0.3.2 - 2026-05-03

### Changed
- Shortened hexadecimal components in path display.

### Dependencies
- Updated `bytes` from 1.10.1 to 1.11.1.
- Updated `rand` from 0.8.5 to 0.8.6.
- Updated `tracing-subscriber` from 0.3.19 to 0.3.20.

## 0.3.1 - 2025-09-27

### Added
- Added an interactive-mode hint about using Tab and Shift-Tab.
