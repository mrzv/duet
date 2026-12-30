# Duet

Bi-directional synchronization, similar to [unison](https://www.cis.upenn.edu/~bcpierce/unison/).
Maintains the last known state of two directories, identifies and synchronizes
changes from that state.

## Usage

```
USAGE:
    duet [FLAGS] <profile> [path]
    duet [FLAGS] --profile-file <file> [path]
    duet recover [--clear] [--yes] [--remote] <profile-or-statefile>

FLAGS:
    -i, --interactive   interactive conflict resolution
    -y, --yes           assume yes (i.e., synchronize, if there are no conflicts)
    -b, --batch         run as a batch (abort on conflict)
    -f, --force         in batch mode, apply what's possible, even if there are conflicts
    -v, --verbose       verbose output
    -n, --dry-run       check what sync would do without applying changes
    -d, --depth <N>     summarize changes deeper than N levels below [path]
                         (0 prints a single total summary line; with -i, sets initial fold depth)
        --debug-info    print the versions, protocol, and tuning in use
        --exclude <path>
                         exclude a subtree from this sync; may be repeated
        --prune-ignored delete ignored files/directories that block removing a synced parent
        --allow-bulk-delete
                         let -b or -y delete everything tracked, or at least 10 files
                         that are half or more of the tracked files, on either side
        --reconcile     compare both sides without relying on the saved snapshots, in full
                         or only below <path>, and ask about every difference; what is
                         outside of <path> or excluded stays as it was saved
        --allow-root-change
                         use the saved snapshots although a sync root has moved
        --profile-performance
                         print sync phase timings and transfer counters
        --profile-performance-json <file>
                         write sync phase timings and transfer counters as JSON
        --staging-limit <size>
                         cap one staging wave (for example, 4GiB); unlimited by default
        --staging-reserve <size|percent>
                         preserve free staging space on each host; defaults to 5%

        --profile-file <file>
                         read profile from a local file and keep state next to it

        --version       prints version information
        --license       prints license information (including dependencies)
    -h, --help          prints help information

RECOVERY:
    A sync that was interrupted needs no special care: run `duet <profile>` again. If
    files may have changed, that compares both sides in full, and asks about every
    difference instead of guessing which side is right.

    recover <profile-or-statefile>
        explain whether a sync was interrupted on this side, and what to do
    recover --remote <profile>
        explain the same about the remote side of a named profile
    recover --clear <profile-or-statefile>
        clean up after it without syncing, for example if its recovery journal is
        damaged; the next sync still compares both sides in full if necessary
    recover --clear --yes <profile-or-statefile>
        do so without asking

    Local recovery accepts a profile name, such as `duet recover cole`, and falls
    back to treating the argument as an explicit state file path when no named
    profile exists. Remote recovery uses the profile's remote server and selected
    remote state id.

ARGS:
    <profile>    profile to synchronize
    <path>       path to synchronize

DRY RUN:
    --dry-run checks what sync would do, reports directory removal blockers on
    both sides, validates preflight checks, and exits without applying changes
    or saving state.

COMPATIBILITY:
    Both sides must run a duet with the same protocol version. Snapshots of older
    releases are still read, and are saved in the current format after the next
    sync.
```

## Profiles

Profiles are defined in `~/.config/duet/my_profile.prf` and have the following structure:
```
~
ssh my_server duet ~

+Path1
+Path2
+Path3
-Path3/Path4
-Path3/Path5
+Path6

[ignore]
glob1*
glob2*
#*#

[prune]
__pycache__
target

[mountpoint]
Path1/.mounted

[staging]
reserve = 10GiB
```
The first two lines specify the directories to synchronize. Either both are
local, or the second one can have the form `ssh server-name path/to/duet
directory-to-synchronize`. `--profile-file` supports local remotes only; SSH
remotes are rejected because the derived remote state directory would be local
to the client. After a blank line, there is a list of
inclusion-exclusion of paths under `directory-to-synchronize` (by default
nothing is included). Remote commands and base paths are split on whitespace;
paths containing spaces are not supported in remote profile entries.

The most-specific matching path rule wins. For equivalent paths, the later rule
in the profile wins. `+.` and a bare `+` are equivalent ways to include the
entire synchronization root. Location rules (`+`/`-`) must be relative paths;
absolute paths and `..` components are rejected when the profile is loaded.
Lines starting with `#` are treated as comments everywhere except inside
`[ignore]` and `[prune]`, where they are parsed as glob patterns.

Subsequently, `duet my_profile` will synchronize the two directories.

## Ignore and Prune

An optional `[ignore]` section specifies glob patterns to ignore. Ignore globs
match entry basenames, not full relative paths, so `*.tmp` matches
`dir/file.tmp` but `dir/*.tmp` does not. `*` also matches filenames containing
line breaks, and lines starting with `#` are treated as glob patterns (for
example `#*#`) rather than comments.

Ignored paths are not synchronized or tracked. They are also not deleted by
default if they physically block removal of a synced parent directory. Use
`--prune-ignored` only for disposable ignored content, such as generated caches,
when those ignored children should be deleted to allow the parent removal.

Use `[prune]` for generated, disposable basename globs that should be ignored and
automatically deleted when they are the only reason a synced parent directory
cannot be removed. Excluded paths (`-path`) are never pruned automatically.
Run `duet --dry-run <profile> [path]` to inspect blockers and list the ignored
entries that would be pruned from directories scheduled for removal (a prunable
directory is listed as one blocker without enumerating its contents).
`--dry-run` does not write into synchronized targets or create staging files, so
it works on read-only sync roots (state locks and server logs are still opened
in the state directory).

## Safety Guards

Duet includes several safeguards to prevent accidental data loss:

- **Mountpoint checks (`[mountpoint]`):** an optional `[mountpoint]` section
  lists relative paths that must exist inside both sync roots before either side
  is scanned. If any listed path is missing, Duet refuses to scan so an
  unmounted volume cannot be mistaken for deleted files.
- **Root-change guard:** V3 snapshots record the resolved canonical path of each
  synchronization root. Between runs, if either root resolves to a different
  path than the one its snapshot was saved for, Duet refuses to sync unless
  `--allow-root-change` is passed. (Replacing a directory at the same canonical
  path does not trigger this guard; use `[mountpoint]` and the bulk-deletion
  guard to catch unmounted or swapped directories at the same path.)
- **Bulk-deletion guard:** for unattended runs — `-b`, or `-y` when there are no
  unresolved conflicts — Duet checks the resolved, dependency-filtered plan and
  refuses to delete everything tracked in scope (including directory-only
  trees), or at least 10 files that make up 50% or more of the tracked files, on
  either side. Pass `--allow-bulk-delete` to override this guard. Interactive
  prompts still ask as usual, and `--dry-run` prints a note when run with `-b`
  or conflict-free `-y`.
- **Concurrent-run locking:** each side takes an exclusive per-profile lock
  next to its state file before reading state, so overlapping syncs or
  recoveries stop immediately instead of overwriting each other's snapshots. On
  filesystems that do not support `flock`, Duet prints a warning and continues
  without exclusion.
- **Root-anchored access:** each side opens its sync root once and performs file
  operations relative to that handle without following symlinks inside the root.
  If the root directory or a symlink leading to it is replaced mid-sync, Duet
  stops without mutating the replacement or saving a mismatched snapshot.
- **Fail-fast boundaries:** non-UTF-8 file names and symlink targets,
  unsupported special files (such as FIFOs or sockets), and filesystem boundary
  crossings inside the selected sync tree stop the sync with a path-specific
  error rather than silently skipping entries.

## Metadata, Permissions, and Type Transitions

Duet synchronizes regular file contents, directory structure, symlink targets,
Unix mode bits, and whole-second modification times. V3 snapshots also record
sub-second `mtime` and `ctime` timestamps for local change detection, catching
same-size edits made within the same second.

Duet does not synchronize file ownership, groups, ACLs, extended attributes, or
platform-specific permission models. Symlink permissions are ignored; the symlink
target is synchronized instead. When applying mode metadata, Duet applies only
Unix permission and special bits, not file-type bits. Changing the mode or
modification time of a hard-linked file replaces only the synchronized name via
a private staged copy (counted toward `--staging-limit` and `--staging-reserve`)
rather than modifying its other hard links.

Staged sync supports full type transitions in both directions, including:

- replacing a file or symlink with a directory (including a non-empty subtree)
- replacing a tracked directory with a symlink
- replacing a tracked directory with a regular file

When replacing a tracked directory with a file or symlink, Duet removes the
selected, tracked descendants on the receiving side before replacing the empty
directory, and never follows a symlink to copy or delete its target. Excluded or
untracked children block replacement, ignored children follow the pruning rules
above, and unresolved descendant conflicts keep the replacement pending.
Restrict such a sync to a parent directory that includes the replacement and its
old descendants.

The symlink target text is copied unchanged, so make sure it makes sense on both
machines.

Permission failures are treated as sync errors. Duet fails fast rather than
silently skipping unreadable or unwritable paths, because skipping a path can be
mistaken for a deletion or a legitimate update. Fix the reported permission
problem and rerun the sync.

## Compatibility and SSH Caveat

Both sides must run a Duet binary speaking the same protocol version (currently
protocol 6); upgrade both machines together. Snapshots from older releases (V1
and V2) are still read and are upgraded to V3 on the next sync that saves state;
older Duet releases cannot read V3 snapshots or V4 recovery journals.

Duet uses the [openssh](https://docs.rs/openssh/) crate, which only supports
password-less authentication over SSH. By default, Duet waits up to 30 seconds
for the remote server to answer (`DUET_STARTUP_TIMEOUT_MS` overrides this in
milliseconds). If the peer answers the handshake with a different protocol
version, Duet reports the version mismatch immediately; older releases that do
not send the new handshake can instead hit the startup timeout. If a shell
startup file such as `.bashrc` prints unexpected text in a non-interactive SSH
session, Duet stops immediately and quotes up to 256 bytes of that output.

## Comparison to Unison

Advantages of Unison:
- much more mature and battle-tested
- supports Windows
- provides GUI

Advantages of Duet:
- **restricted synchronization**
- interactive TUI

Restricted synchronization is perhaps the biggest advantage of Duet. Briefly,
it's possible to restrict the directory scan to a specific path. Because the
scan typically dominates the running time, this can speed up the
synchronization by two orders of magnitude, making this a major boost for
certain workflows. It is possible to achieve something similar in Unison by
creating several profiles that share the same state, but in practice it's much
more convenient to not have to set these up for every project one wants to
synchronize on demand.

The restricted path can be either absolute, or relative. In the former case,
the base is automatically stripped. In the latter case, if the path starts with
`.` or `..`, then it's relative to the current directory; otherwise it's
relative to the base directory.

`--exclude <path>` may be repeated to hard-exclude subtrees from one
synchronization. Excludes use the same path rules as the restricted positional
path. They are normalized, deduplicated, and collapsed; an exclude outside the
current restriction is a no-op, while excluding the restriction itself or one
of its ancestors selects nothing. Excluded subtrees are not scanned or treated
as removed, profile includes cannot re-enter them, and their saved baseline is
preserved so a later run without the exclusion discovers accumulated changes.
Absolute excludes must remain under the local synchronization base.

For example,
```
duet my_profile ~/Path1/...

duet my_profile .

duet --exclude build --exclude ./private/cache my_profile src
```

In `--interactive` mode, changes are organized as an expandable directory tree
(expanded by default, or initially folded to depth `N` when `-d <N>` /
`--depth <N>` is passed):
- Press `Enter` or `Space` to collapse or expand the selected directory, `Backspace`
  to jump to the parent directory, `-` / `+` (or `=`) to fold shallower / expand
  deeper a level at a time, `0`–`9` to fold to an exact depth, and `e` to expand
  everything.
- Press `Tab` / `Shift+Tab` to jump between conflicts (stopping on directories
  that contain conflicts, whether collapsed or expanded).
- Press `Left`/`l`, `Right`/`r`, or `c` on a directory row to bulk-resolve or
  reset all conflicts in that subtree, or expand it to inspect and resolve
  entries individually (a directory with its own change also appears as
  `. (directory)` when expanded).
- Press `x` to skip or unskip the selected entry or directory subtree so it is
  left unsynchronized for this run (not available during `--reconcile` or
  legacy snapshot migration, where a shared baseline must be saved). Skipped
  conflicts no longer block `y`/`g`, and pressing `l`, `r`, or `c` on a skipped
  conflict clears its skip flag while resolving or restoring it.
- Press `s` to toggle between filename order and largest-first aggregate size
  order within each directory, and `Shift+Up`/`Shift+Down` to move a page at a
  time.

In non-interactive modes (especially `--dry-run`), pass `-d <N>` / `--depth <N>`
to roll up displayed changes deeper than `N` levels below `[path]` into summary
lines showing direction, aggregate file size, change-kind counts, and conflicts
(`-d 0` prints a single total summary line). `--depth` only summarizes printed
output — Duet still scans and synchronizes the full selected `[path]`.

## Staging Capacity

Every sync prepares changes in dependency-safe bilateral waves. Each wave is
fully prepared and validated on both sides, committed, and saved as a canonical
checkpoint before the next wave starts. This bounds private staging without
making the complete invocation atomic: if a later wave is interrupted or fails,
earlier checkpoints remain synchronized and a normal rerun discovers the
remaining changes.

`--staging-limit` sets the target reconstructed bytes in one wave on each host.
New directories (and directories replacing a file or symlink) are split across
as many waves as their contents require; until the final wave finishes, the
directory stays accessible only to its owner, then receives its final mode and
modification time. Directories that are removed or replaced with a file or
symlink, as well as new read-only directories with bidirectional contents, stay
in one wave with their contents. One regular file larger than `--staging-limit`
is isolated in its own wave, but it may never consume the configured reserve.

`--staging-reserve` accepts a byte size or percentage of total filesystem
capacity and defaults to 5% independently on each host. Duet checks capacity
before every wave, monitors materialized writes, and refreshes free space after
output durability barriers and immediately before commit. A no-space or quota
error during preparation aborts the current wave without changing synchronized
targets. A concurrent writer can race the final check, and a later commit or
state-save failure can leave a recovery journal and a partially applied wave.

For modified regular files, Duet uses APFS clones on macOS or reflinks on Linux
when supported, applies the delta to the private clone, and publishes it
atomically. This can make physical staging proportional to changed blocks rather
than full logical file size (nonempty modified files still require at least one
free filesystem block above the reserve to start). Additions and
clone-unavailable modifications still require materialized staging. On macOS,
cloned staging files are normalized before opening them for writing; unsupported
cloning or normalization failures fall back to a full copy once the unusable
clone is discarded, while unexpected clone creation or cleanup errors fail the
wave. `--dry-run` does not write into synchronized targets or create staging
files, so it does not probe clone support and notes when the plan depends on
cloning.

An optional `[staging]` section in the profile can set the minimum free-space
reserve for this profile. `reserve` accepts the same absolute sizes or
percentages as `--staging-reserve`, for example `10GiB` or `5%`. The
command-line option takes precedence when both are specified. If neither is
specified, the reserve is 5% of each staging filesystem's total capacity.

## Recovery

The first Ctrl+C before a wave's commit safely removes that wave's private
staging and exits with code 6 without changing its targets. If an intermediate
wave commit has started, Duet finishes and saves that checkpoint, then exits
with code 6 before the next wave. An interrupt after the final commit fence is
deferred through finalization and a successful completed sync exits normally.
Press Ctrl+C a second time to force an immediate code-6 exit; this can leave a
recovery journal or staging behind.

### Automatic recovery

If a sync is interrupted, you do not normally need manual cleanup: **run
`duet <profile>` again**.

- **Before files changed, or after both snapshots were saved:** Duet removes its
  own temporary staging and recovery journal, prints a short notice, and
  continues the sync normally.
- **After files may have changed (or when snapshots are out of step or one side
  is missing its snapshot):** Duet restores any temporary directory modes it set,
  cleans up its verified `.duet-stage-*` and `.duet-prune-*` leftovers, and
  compares both trees in full. Entries that match on both sides are adopted
  without copying or prompting, and every real difference is presented as a
  conflict so nothing is deleted or overwritten by guesswork. Under `-b`, Duet
  stops and lists those conflicts. Restricted paths and `--exclude` are refused
  until an unrestricted run completes recovery.

### Baseline verification and `--reconcile`

On every sync, both sides compare a digest of what their saved snapshots record
for the requested scope. If the two snapshots disagree about that scope, Duet
automatically reconciles just that scope: it re-reads the live files in scope on
both sides, adopts entries that already match without copying or prompting,
presents every real difference as a conflict (`--force` cannot bypass unresolved
reconciliation conflicts), and updates only that scope's slice of both snapshots
without touching out-of-scope baseline entries. When upgrading older (pre-V3)
snapshots during a restricted sync and the in-scope baselines agree, Duet also
checks whether out-of-scope entries disagree and prints a note if they do, while
still letting the restricted sync proceed (if the requested scope itself
disagrees, Duet reconciles the requested scope without printing that note, and
checks other paths when they are next synced).

Pass `--reconcile` to run this same comparison on demand — either across the
entire profile (`duet --reconcile <profile>`) or restricted to a subtree
(`duet --reconcile <profile> <path>`, with or without `--exclude`), leaving
out-of-scope snapshot entries as saved. If full-tree recovery is already pending
from an interrupted sync or mismatched/missing snapshots, an unrestricted run is
still required first.

### Inspecting or clearing manually

Use `duet recover` when you want to see what happened without syncing, or when
automatic recovery cannot clean up on its own (for example, if a journal is
damaged, came from an older release, or the sync root's filesystem now has a
different device number):

- `duet recover <profile>` (or `<statefile>`) summarizes in a few lines whether
  files may have changed, how far the sync got, and what to do next.
- `duet recover --remote <profile>` reports the same for the remote side.
- `duet recover --clear <profile>` (with optional `--yes`) cleans up verified
  leftovers on that side, marks the snapshot for full-scope reconciliation on
  the next sync if files may have changed, and moves any damaged, legacy, or
  unusable journal aside to a `.duet-damaged-*` file next to the state file.
  Deleting a recovery journal by hand is never necessary.

Recovery journals use the V4 format (`duet-journal-v4`, stored next to the state
file as `.<state>.duet-apply`). Paths are JSON-quoted so newlines and special
characters are safe, every planned and completed change is recorded without a
path-count cap, and BLAKE2b digests chain across the header, five in-place phase
slots, and every appended record. Journals of any size are streamed in bounded
pieces (individual lines up to 64 KiB), and journal removal moves the exact file
to a discoverable quarantine name (`.duet-q-<state>-<nonce>`) before cleanup
and unlink.
