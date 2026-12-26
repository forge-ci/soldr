# Artifact leases

One set of books per host and user records which build artifacts are in use
(soldr#5325, soldr#5326). soldr implements it in
`crates/soldr-cache/src/cache_lib/artifact_lease.rs`; scripts in other
repositories join with `flock`. This page is the protocol (version `v1`).

## Rules

1. A **user** of an artifact holds a **shared** lock for as long as it uses it.
2. **Lease first, then look.** Take the lock, and only then check for, create or
   open the artifact. Anything seen before may have been renamed away while you
   asked or waited (soldr's `ArtifactUse::state` says `RenamedAway`).
3. **A user that cannot take the lock fails**, unless something else also tells
   every deleter the artifact is in use. Cargo's lock does that for a compile in
   a `target/`; roots, shims, toolchains and services have nothing else
   (soldr returns `Unprotected`, which has to be handled).
4. A **deleter** takes the **exclusive** lock without waiting, checks again
   under it, renames the artifact to a sibling, releases, then removes the
   renamed tree.
5. **Unknown means in use.** If the lock file cannot be opened or locked, or a
   check cannot be run, delete nothing. **A deleter never creates `<base>/v1`:**
   if it is missing, delete nothing. Only users create it, so a missing one was
   never used or has been wiped together with every lease in it.
6. **Never unlink or replace a lock file**, and keep the directory away from
   age-based temporary-file cleaners. A wiped directory loses every held lease.
7. A lease covers exactly the path it names. A user of something inside a
   deletable directory (a `target/` inside a private root) also leases that
   directory.
8. Plain Cargo takes no lease, so a deleter of a `target/` also holds every
   `.cargo-lock` inside it while it renames. In soldr that is `delete_target`;
   nothing else removes a `target/`.

## Path, hash input, lock mode

| Item | Value |
|---|---|
| Base directory | `$SOLDR_ARTIFACT_LEASE_DIR` if set and not empty (must be absolute), else `$HOME/.soldr-leases` (`%USERPROFILE%` on Windows) |
| Lock file | `<base>/v1/<first 4 hex digits of the SHA-256>.lock`, created empty if missing |
| Open mode | read-only is enough for either lock; create the file only when it is missing |
| Hash input | the bytes of the artifact's resolved absolute path, no trailing newline or separator |
| Lock | Linux and macOS: `flock(2)`, `LOCK_SH` for users, `LOCK_EX \| LOCK_NB` for deleters. Windows: `LockFileEx` on one byte at offset `2^62`, without or with `LOCKFILE_EXCLUSIVE_LOCK` |

**Resolved path** is what `realpath -m` (GNU) or Python's `os.path.realpath`
prints: absolute, `.` and `..` removed, every symlink followed, a missing tail
kept as written. It is computed the same way before and after the artifact
exists. On Windows the `\\?\` prefix of a drive path is removed. On Windows
and macOS the path is then lowercased (Unicode `lower()`), because their usual
volumes ignore case; on a case-sensitive volume this only makes two artifacts
share a lock. Known limit: two Unicode normalisations of one name are two
paths.

**Worked example** (pinned by a test): `/home/alice/project/target` hashes to
`cc537446...`, so its lock file is `v1/cc53.lock`.

**The directory stays bounded** because four hex digits allow at most 65,536
empty files, however many artifacts come and go. Artifacts that share a name
share a lock. That can make a deleter skip, or make a user wait while another
deletion holds the lock; it never lets a used artifact be deleted.

## Renamed trees

A deleter renames to `<parent>/.soldr-deleting-<anything unique>` and holds the
exclusive lock of **that** path, taken before the rename, until the tree is
gone. So a tree with this prefix whose lock is free belongs to a deleter that
died, and anyone may remove it (under its exclusive lock). If the staging
path's lock file is the source's own, pick another name. Before the rename:

- write (or append) a `*` line to `.gitignore` inside the tree, so that the
  renamed tree never dirties a checkout; put the old file back if the rename
  fails;
- write the staging path into `<base>/v1/pending/<staging file name>`, and
  remove that record once the tree is gone.

soldr removes dead deleters' trees beside each deletion, and from daemon
maintenance for every record in `pending/`.

## Sharing one directory between users

soldr opens lock files read-only and gives what it creates at least mode 0644
(files) and 0755 (directories), whatever the umask. A user who cannot create a
missing lock file, because another user owns the directory, is unprotected
(rule 3). To share on purpose, make `<base>/v1` group-writable and setgid.

## Who can see whom

- The books are per user. Two users, or a container and its host, coordinate
  only if `SOLDR_ARTIFACT_LEASE_DIR` points both at one directory on one kernel
  **and** both resolve the artifact to the same path: a bind mount at another
  path is another name, and another `HOME` is other books.
- Older soldr versions know only files under `<root>`. `delete_target` honours
  `<root>/target-leases/` for the target (soldr 0.9.67 has none) and
  `<root>/build-leases/` as below. Both help only when build and deleter use the
  **same** root: a 0.9.68 or 0.9.69 build under another root is visible only
  through Cargo's lock. An older cleaner does not see these books at all.
- What another build in the same root means depends on who deletes:

  | Deleter | A build lease in the root keeps every target |
  |---|---|
  | `gc purge`, `gc target --purge`, daemon sweep | always |
  | stale and pressure GC, the automatic block tier | only if it does not declare target leases |

  A build declares it in the typed field `build-leases/declared/<session>`
  (`target_leases=taken`) when it also holds a target lease; then only its own
  target is kept. No field (an older soldr), another value or an unreadable file
  count as "does not". Stale and pressure GC are never deferred by a busy host
  (soldr#4227, soldr#4489), and an older build must still not lose its target
  (soldr#5327). Pruning inside an idle target does not look at build leases. When
  pressure GC misses its goal because of such a lease, `auto-gc.log` gets one
  `level=WARN` line naming it.
- A soldr root is moved away only while no build lease, no lease below it
  (`<root>/target-leases/`) and no host-wide lease on the root itself is held.
  Leases on folders below a root that another root's build took are keyed by
  hash and cannot be listed.
- A new protocol version (`v2`) must also take the `v1` lock, as user and as
  deleter, until no `v1` program remains. Otherwise each is blind to the other.
- The lock is released when the holding process exits, however it exits. It is
  not inherited by child programs soldr starts, so a killed soldr leaves only
  Cargo's own lock behind, which Cargo drops before it runs test programs.
  That is accepted: an inherited lock would be held for ever by any background
  program a build leaves running. A deleter's age and idle checks cover the rest.
- A soldr build also leases the soldr root it uses, before it creates anything in
  it. Without that lease it goes on, since its build lease says the same.
- soldr's build waits while a deleter holds the lock. It advertises that with a
  locked `v1/waiters/*.wait` file so that a long prune yields; scripts need not.

## Python

```python
import fcntl, hashlib, os, sys

def lease_file(artifact):
    base = os.environ.get("SOLDR_ARTIFACT_LEASE_DIR") or os.path.expanduser("~/.soldr-leases")
    path = os.path.realpath(artifact)
    if sys.platform == "darwin":
        path = path.lower()
    name = hashlib.sha256(os.fsencode(path)).hexdigest()[:4] + ".lock"
    os.makedirs(os.path.join(base, "v1"), exist_ok=True)  # users only, never a deleter
    lock = os.path.join(base, "v1", name)
    if not os.path.exists(lock):
        open(lock, "ab").close()
    return lock

with open(lease_file(target), "rb") as lock:
    fcntl.flock(lock, fcntl.LOCK_SH)   # user; released on close or exit
    use(target)                        # look for it only now
```

## Shell (Linux)

```sh
lease_file() {
    base=${SOLDR_ARTIFACT_LEASE_DIR:-$HOME/.soldr-leases}
    mkdir -p "$base/v1" || return 1
    hex=$(printf '%s' "$(realpath -m -- "$1")" | sha256sum | cut -c1-4)
    file="$base/v1/$hex.lock"
    [ -e "$file" ] || : >>"$file" || return 1
    printf '%s\n' "$file"
}

# User: hold the lease while the command runs; it looks for "$dir" itself.
flock -s "$(lease_file "$dir")" make -C "$dir"

# Deleter. `flock -n` never waits.
name=".soldr-deleting-$$-$(date +%s%N)"
staging="$(dirname -- "$dir")/$name"
books=${SOLDR_ARTIFACT_LEASE_DIR:-$HOME/.soldr-leases}/v1
[ -d "$books" ] || exit 1            # a deleter never creates it
source_lock=$(lease_file "$dir") && staging_lock=$(lease_file "$staging") && (
    flock -n -x 8 || exit 1
    still_idle "$dir" || exit 1
    flock -n -x 9 || exit 1          # also fails if both names share a file
    printf '\n*\n' >>"$dir/.gitignore"
    mkdir -p "$books/pending" && printf '%s' "$staging" >"$books/pending/$name"
    mv -T -- "$dir" "$staging" || exit 1
    exec 8<&-                        # users may rebuild at the old path now
    rm -rf -- "$staging" && rm -f -- "$books/pending/$name"
) 8<"$source_lock" 9<"$staging_lock"
```
