# Filesystems under `target/` and the soldr cache

This is the decision record for soldr#3093 (filesystem behaviour), soldr#3092
(per-worktree target dirs), and soldr#5818 / soldr#5835 (ext4 non-checkpointing
vs. Btrfs checkpointing invariants). It covers what soldr does for
multi-worktree Rust builds, what the underlying filesystem changes, and what to
tune on ext4 and Btrfs hosts.

## What soldr already does

- **A cache hit is a clone where the volume can clone, otherwise a copy.** By
  default, soldr probes the pair of directories a hit moves between, which are
  the zccache store and the Cargo target dir. It then injects one explicit
  `ZCCACHE_MODE`:
  - `REFLINK` where the volume pair can clone;
  - otherwise `COPY`.

  Soldr **never** delivers a hit into `target/` as a hardlink, even where the
  filesystem supports one (soldr#4382, soldr#4243). Strong types at the
  delivery and materialization boundaries enforce this invariant at compile
  time: a hardlinked output shares its inode with the sealed cache blob, so the
  read-only bit that seals the blob makes rustc's rebuild fail with "is not
  writeable", and `chmod u+w` unseals the shared blob. zccache's own `AUTO`
  refuses hardlinks for Rust outputs for the same reason (zccache#1791). On
  ext4 (`(non-checkpointing)`), `COPY` stays fast via in-kernel
  `copy_file_range` with independent extents. An explicit user `LINK` is still
  honored unchanged outside Rust target-delivery defaults.

  The probe and injection are soldr#3440. `SOLDR_ZCCACHE_MODE` and
  `--zccache-mode` override them (see `docs/API.md`).

- **Never bypass or disable the compiler cache (`#5769`, `#5834`).**
  Cache-disable escape hatches (including `--no-cache` workarounds) are banned
  across soldr workflows, CI lanes, and worktree seeding: disabling the
  compiler cache defeats cross-worktree artifact reuse and causes full cold
  rebuilds across every sibling worktree. If a cache delivery or filesystem
  capability issue occurs, fix the delivery mode or probe rather than bypassing
  the cache.

- **Sibling worktrees share hits.** `ZCCACHE_PATH_REMAP=auto` makes artifacts
  path-independent, so worktree B hits what worktree A compiled (soldr#352).

- **Offline `soldr gc dedupe` fast-exits on ext4 and supports Btrfs cross-subvolume reflinks.**
  Before walking `target/` or hashing any files, `soldr gc dedupe` probes
  reflink capability once per `(store, target)` pair:
  - On **ext4 (`(non-checkpointing)`)** or cross-filesystem pairs, `dedupe`
    exits immediately with **0 files hashed**, **0 `cow/<xx>` directories
    created**, and **0 phantom `bytes_saved`** in both `--dry-run` and apply
    modes (only detaching legacy `hard/` links if `<store>/hard/` exists).
  - On **Linux Btrfs (`(checkpointing)`)**, sibling subvolumes on the same
    filesystem have distinct anonymous `st_dev` (`0:N`) values but share the
    same underlying filesystem identity (`statvfs`/`statfs` `f_fsid` / kernel
    superblock). `FICLONE` works across sibling subvolumes of the same Btrfs
    filesystem, so `dedupe` gates both `deps/*.{rlib,rmeta}` and
    `build/*/out/**` symmetrically on the reflink domain rather than raw
    `st_dev` equality.

- **Attestation snapshots (`soldr attestation snapshot`) enforce explicit backend guarantees.**
  Request policy (`auto`, `btrfs`, `reflink`, `copy`) is separated from the
  realized stored backend (`btrfs`, `reflink`, `copy`): unknown stored values
  fail closed, explicit `btrfs`/`reflink` requests never silently downgrade to
  `copy`, rebasing an existing `delta-layer-1` target inspects the existing
  tree/marker so Btrfs subvolumes are deleted cleanly via `btrfs subvolume
  delete`, freezing a `delta-layer-1` subvolume strips `.soldr-delta-layer.json`
  in a temporary snapshot before publishing a read-only base, and GC never
  drops a SQLite row if on-disk tree/subvolume deletion fails.

- **GC counts a hardlinked file once.** `soldr gc` sizes a directory by unique
  file (soldr#3439). A hardlink shared between the cache and several `target/`
  dirs (from an explicit user `LINK`, or from an older soldr) is not counted
  once per name, so the reclaimable figure is not inflated by the number of
  worktrees. Reflink sharing and Windows hardlinks cannot be seen through the
  file API, so on those the figure is an upper bound. For what a deletion
  actually frees, trust `df`.

- **One shared `CARGO_TARGET_DIR` is rejected.** It funnels every worktree
  through one `.cargo-lock` and makes them unify features against each other.
  See `docs/TARGET_GC_PROPOSAL.md`.

## Ext4 (`(non-checkpointing)`) vs. Btrfs (`(checkpointing)`) Guidance

### Btrfs cross-subvolume reflinks (`f_fsid` vs. `st_dev`)

Standard Fedora, Arch, NixOS, and Omarchy Btrfs layouts mount separate
subvolumes such as `@home` (`~/.soldr`, `~/.zccache`) and `@work` (repo
worktrees) from the **same** Btrfs filesystem. Linux assigns each subvolume its
own anonymous `st_dev` (`0:N`), which can also change across reboots, while the
shared Btrfs pool keeps a stable filesystem identity (`f_fsid` / Btrfs UUID).

- `FICLONE` (reflink) and `copy_file_range` CoW extent sharing succeed across
  sibling subvolumes sharing the same `f_fsid`.
- `rename(2)` and `link(2)` (hardlinks) remain bound to a single subvolume /
  mount (`EXDEV` across subvolumes).
- Because `st_dev` is unstable across reboots on Btrfs, persistent sharing
  stamps and space-pool accounting must not assume `st_dev` equality implies
  the same Btrfs filesystem.

### Btrfs `FS_NOCOW_FL` (`chattr +C`) for SQLite WAL databases

SQLite databases in WAL mode (`snapshots.sqlite3`, daemon state stores,
zccache indices) perform frequent small random writes and periodic WAL
checkpoints. On a default CoW Btrfs directory, those writes amplify into heavy
extent fragmentation and write stalls, and `PRAGMA synchronous=OFF` combined
with CoW reordering risks torn checkpoints on power loss.

- Create a dedicated empty directory (or subvolume) for SQLite databases and
  set `FS_NOCOW_FL` (`chattr +C <dir>`) **before** creating the database files
  (`+C` is inherited by newly created files and is not retroactive on existing
  extents).
- Keep `target/` and zccache artifact blobs on normal **CoW** directories (do
  **not** put `FS_NOCOW_FL` on artifact directories that you expect to
  reflink): Linux Btrfs returns `EINVAL` from `FICLONE` when either file carries
  `FS_NOCOW_FL`.
- Soldr configures bounded WAL parameters (`PRAGMA wal_autocheckpoint=2000`,
  `PRAGMA journal_size_limit=16MiB`, and `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE`)
  and honors `SOLDR_DURABILITY=strict` (`PRAGMA synchronous=NORMAL`) so WAL
  sidecars remain bounded without close-checkpoint stalls.

## Filesystem table

| Filesystem | Clone (reflink) | Hardlink | Cost of rewriting an object | Default compression / checksums | Snapshot pinning | What soldr's probe picks | Recommendation |
|---|---|---|---|---|---|---|---|
| ext4 `(non-checkpointing)` | no | yes | none | none | none, unless LVM snapshots | `COPY` | Baseline Linux layout; `gc dedupe` fast-exits with 0 hashes and 0 `cow/` dirs. |
| XFS (`reflink=1`, the mkfs default since xfsprogs 5.1) | yes | yes | only for shared extents | none | none | `REFLINK` | Best Linux default for a zccache-backed build without CoW DB fragmentation. |
| btrfs `(checkpointing)`, default mount | yes (including across sibling subvolumes sharing `f_fsid`) | yes (same subvolume only) | high: every write is a new extent (CoW) | checksums on; zstd if mounted with `compress` | high with snapper/timeshift | `REFLINK` | Use dedicated subvolumes for `target/`/`~/.soldr` and `FS_NOCOW_FL` (`chattr +C`) on SQLite DB dirs. |
| btrfs `(checkpointing)`, dedicated subvolume + `FS_NOCOW_FL` (`chattr +C`) | no for `+C` files (`EINVAL` on `FICLONE`); yes for normal CoW sibling subvolumes | yes (same subvolume only) | none for files created after `+C` | off for `+C` files | none: a nested subvolume is excluded from snapshots of its parent | `COPY` for `+C` dirs; `REFLINK` for CoW subvolumes | Put `FS_NOCOW_FL` (`chattr +C`) on SQLite/state dirs, keep CoW enabled on artifact cache and `target/` subvolumes so `REFLINK` works. `+C` is not retroactive. |
| ZFS | block cloning since OpenZFS 2.2, off by default (`zfs_bclone_enabled`) | yes | high (CoW) | lz4 and checksums on | high | `COPY` unless cloning is enabled | A dedicated dataset for build output, with snapshots off. |
| APFS (macOS) | yes (`clonefile`) | yes | low | none | Time Machine local snapshots can pin space | `REFLINK` | Exclude `target/` and `~/.soldr` from Time Machine. |
| NTFS | no | yes | none | none | VSS restore points rarely matter | `COPY` | Add Defender exclusions (`soldr doctor` reports these). |
| ReFS / Dev Drive (Windows) | yes (block cloning) | no | low | integrity streams off by default on Dev Drive | none | `REFLINK` | Prefer a Dev Drive for `target/` and the soldr cache. |

btrfs is not faster than ext4 for Rust builds by default. Clones are the main
advantage XFS, btrfs, APFS and ReFS have over ext4/NTFS: each worktree gets an
independent writable copy of a cache hit for free (and btrfs subvolumes allow
O(1) attestation base snapshots). On ext4, ZFS without block cloning, and NTFS,
every hit is a full copy. The Hardlink column records what the filesystem
supports, not what soldr's probe picks (`#4382` forbids hardlinks into
`target/`).

## Decisions

1. **soldr documents filesystem tuning and does not change it.** Creating a
   subvolume, running `chattr +C` (`FS_NOCOW_FL`), changing mount options or
   dataset properties are host-administration actions. soldr never performs
   them.
2. **Per-worktree target isolation (soldr#3092): detect first, do not
   provision.** soldr does not write a worktree's `.cargo/config.toml` or
   choose its target dir; the repository or agent harness that creates the
   worktree owns that. The recommended layout is one target dir per worktree,
   with cross-worktree reuse coming from the zccache layer above.
3. **No filesystem cell in the perf matrix yet.** Hosted runners give no choice
   of filesystem, so such a cell could only run locally. Revisit when a local
   bench needs it.
