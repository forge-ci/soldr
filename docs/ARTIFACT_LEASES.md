# Artifact leases

One set of books per host and user records which build artifacts are in use
(soldr#5325, soldr#5326). soldr implements it in
`crates/soldr-cache/src/cache_lib/artifact_lease.rs`; scripts in other
repositories join with `flock`. This page is the protocol (version `v1`).

## Rules

1. A **user** of an artifact holds a **shared** lock for as long as it uses it.
2. A **deleter** takes the **exclusive** lock without waiting, checks again
   under it, renames the artifact to a sibling, releases, then removes the
   renamed tree.
3. **Unknown means in use.** If the lock file cannot be opened or locked, or a
   check cannot be run, delete nothing.
4. **Never unlink or replace a lock file**, and keep the directory away from
   age-based temporary-file cleaners.
5. A lease covers exactly the path it names. A user of something inside a
   deletable directory (a `target/` inside a private root) also leases that
   directory.
6. Plain Cargo takes no lease, so a deleter of a `target/` also holds every
   `.cargo-lock` inside it while it renames.

## Path, hash input, lock mode

| Item | Value |
|---|---|
| Base directory | `$SOLDR_ARTIFACT_LEASE_DIR` if set and not empty (must be absolute), else `$HOME/.soldr-leases` (`%USERPROFILE%` on Windows) |
| Lock file | `<base>/v1/<first 4 hex digits of the SHA-256>.lock`, created empty if missing |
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
died, and anyone may remove it (under its exclusive lock). soldr does so for
siblings after each deletion. If the staging path's lock file is the source's
own, pick another name.

## Who can see whom

- The books are per user. Two users, or a container and its host, coordinate
  only if `SOLDR_ARTIFACT_LEASE_DIR` points both at one directory on one kernel.
- Older soldr versions know only `<root>/target-leases/` and
  `<root>/build-leases/`. soldr still takes and honours those; an older cleaner
  does not see these books.
- The lock is released when the holding process exits, however it exits. It is
  not inherited by child programs soldr starts, so a killed soldr leaves only
  Cargo's own lock behind.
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
    os.makedirs(os.path.join(base, "v1"), exist_ok=True)
    return os.path.join(base, "v1", name)

with open(lease_file(target), "ab") as lock:
    fcntl.flock(lock, fcntl.LOCK_SH)   # user; released on close or exit
    use(target)
```

## Shell (Linux)

```sh
lease_file() {
    base=${SOLDR_ARTIFACT_LEASE_DIR:-$HOME/.soldr-leases}
    mkdir -p "$base/v1" || return 1
    hex=$(printf '%s' "$(realpath -m -- "$1")" | sha256sum | cut -c1-4)
    printf '%s/v1/%s.lock\n' "$base" "$hex"
}

# User: hold the lease while the command runs.
flock -s "$(lease_file "$dir")" make -C "$dir"

# Deleter. `>>` never truncates; `flock -n` never waits.
staging="$(dirname -- "$dir")/.soldr-deleting-$$-$(date +%s%N)"
(
    flock -n -x 8 || exit 1
    still_idle "$dir" || exit 1
    flock -n -x 9 || exit 1          # also fails if both names share a file
    mv -T -- "$dir" "$staging" || exit 1
    exec 8>&-                        # users may rebuild at the old path now
    rm -rf -- "$staging"
) 8>>"$(lease_file "$dir")" 9>>"$(lease_file "$staging")"
```
