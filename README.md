# reap-build-dirs

Keep many parallel checkouts of a Rust or Terraform repo from filling your disk.

If you (or your coding agents) review every PR in its own git worktree, each one
grows its own cargo build directory, often 5–25 GB, and its own `.terraform`
provider downloads, about 0.7 GB per module. Nothing ever deletes them, and a 1 TB
disk can fill in a week. `reap-build-dirs` runs hourly and deletes build output that
nothing has written to for a few days, or for a few hours once the disk runs low. It
never touches source code or git history, and it always keeps your main checkout's
`target/`.

```console
$ reap-build-dirs --dry-run
2026-10-29 19:46:37 start (free 270.5 GiB, age 3d, dry_run=1)
2026-10-29 19:46:52 would delete 12.4 GiB  /Users/you/git/app/.worktrees/pr-311/target  (cargo, idle 3d+)
2026-10-29 19:47:03 would delete 0.7 GiB  /Users/you/git/app.review-r4/terraform/.terraform  (terraform, idle 3d+)
...
2026-10-29 19:51:19 done (free 270.5 GiB)
```

## What it deletes

| What | Where | When |
|---|---|---|
| Cargo build dirs | under `REAP_ROOTS`, plus the temp dirs (4 levels deep) | nothing written for `REAP_AGE_DAYS`, or for `REAP_LOW_FREE_AGE_HOURS` while free space is under `REAP_LOW_FREE_GB` |
| `.terraform` dirs | in **linked git worktrees** under `REAP_ROOTS` | nothing written in it, or to its module's files, for `REAP_AGE_DAYS` |
| Idle linked git worktrees, only with `REAP_WORKTREES=1` | under `REAP_ROOTS` | HEAD has not moved for `REAP_WORKTREE_AGE_DAYS`, and the tree is clean, unlocked and not any process's working directory (see below) |
| Docker build cache, only with `REAP_DOCKER_BUILD_CACHE=1` | the Docker daemon | unused for `REAP_DOCKER_CACHE_AGE_HOURS`, by BuildKit's own last-used time (see below) |
| A shared cargo `build-dir` (not recommended, see below) | `REAP_SHARED_BUILD_DIR`, if you set it | larger than `REAP_SHARED_CAP_GB`, and no cargo or rustc is running |

Everything it deletes is a cache. The next `cargo build` or `terraform init`
recreates it. One exception: a backend configured with `-backend-config` flags needs
those flags again on the next `terraform init`.

Reads don't count: a dir only read, as by `terraform plan` or a no-op `cargo build`,
is idle.

## What it never touches

- **Your main checkout's top-level `target/`, and every `.terraform/` in it.** These
  hold the build state that makes your daily rebuilds fast. Other build dirs inside the
  main checkout, such as `crates/x/target` or a copy's `target/`, are deleted when idle.
  The main checkout is identified by asking git, not by path, so it works with any
  worktree layout.
- **Anything written in the last `REAP_AGE_DAYS` days**, including builds in progress.
  When free space is under `REAP_LOW_FREE_GB` (150 by default), a cargo build dir is
  kept only while it was written in the last `REAP_LOW_FREE_AGE_HOURS` (16). The run
  logs `low disk (free …)` when this applies. A healthy disk keeps warm caches for days;
  a full one gives them up first.
- **Other users' dirs.** Only dirs owned by the user running it are considered, so a
  shared `/tmp` doesn't produce a failed delete every day.
- **Anything at all if git can't run.** git is what tells a main checkout from a
  worktree, so without it the run stops before deleting anything. If git fails for
  one repo, its `.terraform` dirs are kept and the failure is logged as
  `skip <path>: git failed (<reason>)`.
- **Anything it can't fully inspect.** If checking a dir's age fails, for example
  because a subfolder is unreadable, the dir is kept. An invalid setting stops the
  run before anything is deleted.
- **Terraform modules with local state** (`terraform.tfstate` or `terraform.tfstate.d/`).
- **`.terraform` dirs with a non-default workspace selected.** Re-running
  `terraform init` would quietly switch back to `default`, and a later `apply` could
  target the wrong environment.
- **Crate source trees.** Build dirs are found by the marker files cargo writes
  (`CACHEDIR.TAG`, `.rustc_info.json`) and confirmed by a `debug/` or `release/`
  folder holding `deps/` (Rust 1.99 and earlier) or `build/` (1.100 on), never by
  the name `target`. This also catches custom names such as `.cargo-build-pr42`.

## Removing idle worktrees

Off by default: worktrees are checkouts, not build output. With `REAP_WORKTREES=1`, a
linked worktree is removed when its HEAD (checkout, commit, reset) has not moved for
`REAP_WORKTREE_AGE_DAYS`, by its own reflog rather than the commit's date, so a review
checked out today at an old commit is kept. It is never a main checkout, and it is kept
if it is locked, has tracked edits or untracked files, has no reflog entry, or is any
process's working directory. A tool that works in a worktree by absolute path without
`cd`-ing into it is not seen; lock such worktrees (`git worktree lock`).

A detached HEAD with commits no remote branch has is saved first as
`refs/archive/worktrees/<path>` in the parent repo; a checked-out branch keeps its own
ref. Removal is plain `git worktree remove`, which itself refuses a dirty tree.

## Pruning Docker build cache

Off by default. With `REAP_DOCKER_BUILD_CACHE=1`, each run calls
`docker builder prune --all --force --filter until=<REAP_DOCKER_CACHE_AGE_HOURS>h`,
so only cache BuildKit hasn't used in that time goes. Images, containers and volumes
are never touched. A missing `docker` or an unreachable daemon (Colima stopped) is
logged and skipped, not a failure; a prune that fails counts as a failed delete.

On macOS with Colima, freed space stays inside the VM's disk image until the guest
discards it. So when `colima status` succeeds, a prune is followed by
`colima ssh -- sudo fstrim -a` (default Colima profile only).

## Install

Requires bash, git and standard find/du/df. Runs on macOS and Linux.

```sh
git clone https://github.com/lives-hoth/reap-build-dirs
install -m 755 reap-build-dirs/reap-build-dirs ~/.local/bin/
reap-build-dirs --dry-run      # see what it would delete
```

### Run it hourly on macOS (launchd)

```sh
sed "s|__HOME__|$HOME|g" reap-build-dirs/launchd/reap-build-dirs.plist \
  > ~/Library/LaunchAgents/reap-build-dirs.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/reap-build-dirs.plist
```

It runs every hour. Runs that fall due while the Mac is asleep are skipped, not caught
up. The log is
`~/Library/Logs/reap-build-dirs.log`. To change settings, add them under
`EnvironmentVariables` in the plist.

### Run it hourly on Linux (systemd)

```sh
mkdir -p ~/.config/systemd/user
cp reap-build-dirs/systemd/reap-build-dirs.{service,timer} ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now reap-build-dirs.timer
journalctl --user -u reap-build-dirs     # the log
```

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `REAP_ROOTS` | `$HOME/git` | Colon-separated dirs where your checkouts live |
| `REAP_TEMP_ROOTS` | `/tmp`, `$TMPDIR`, and on macOS the per-user temp dir | Colon-separated temp dirs, searched 4 levels deep |
| `REAP_AGE_DAYS` | `3` | Days without writes before a dir is deleted (a whole number, at least 1) |
| `REAP_LOW_FREE_GB` | `150` | Below this much free disk, cargo build dirs go after `REAP_LOW_FREE_AGE_HOURS`; `0` turns it off |
| `REAP_LOW_FREE_AGE_HOURS` | `16` | Hours without writes before a cargo build dir is deleted on a low disk (at least 1) |
| `REAP_TERRAFORM` | `1` | `0` leaves `.terraform` dirs alone; any value but `0` or `1` stops the run |
| `REAP_SHARED_BUILD_DIR` | unset | A cargo `build-dir` shared across workspaces |
| `REAP_SHARED_CAP_GB` | `100` | Size at which the shared build-dir is wiped |
| `REAP_WORKTREES` | `0` | `1` also removes idle linked worktrees that hold no uncommitted work |
| `REAP_WORKTREE_AGE_DAYS` | `3` | Days since a worktree's HEAD last moved before it is removed (at least 1) |
| `REAP_DOCKER_BUILD_CACHE` | `0` | `1` also prunes Docker build cache |
| `REAP_DOCKER_CACHE_AGE_HOURS` | `24` | Hours unused before build cache is pruned (at least 1) |
| `DRY_RUN` | `0` | `1` reports without deleting, same as `--dry-run` |

## Exit status

| Code | Meaning |
|---|---|
| `0` | Every delete succeeded (or `--dry-run`) |
| `1` | At least one delete failed; the run still finished the rest. Failures are logged as `FAILED  <path>` |
| `2` | Invalid setting or argument, or git can't run; nothing was deleted |

A scheduler therefore shows a run with failed deletes as failed.

## Waste less in the first place

Cleaning up after the fact is only half of it. Two config changes cut how much gets
written to begin with.

**Turn on Terraform's plugin cache.** Without it, every `terraform init` in every
worktree downloads its own full copy of each provider. With it, providers are
downloaded once and linked into each `.terraform`, which then takes almost no space:

```sh
mkdir -p ~/.terraform.d/plugin-cache
echo 'plugin_cache_dir = "$HOME/.terraform.d/plugin-cache"' >> ~/.terraformrc
```

**Move cargo's intermediate build output out of your checkouts, one dir per
workspace.** Since Rust 1.96, a global `build-dir` keeps `deps/`, `incremental/`
and friends out of each worktree's `target/`, so they all sit under one root that
`reap-build-dirs` can sweep:

```toml
# ~/.cargo/config.toml
[build]
build-dir = "{cargo-cache-home}/build/{workspace-path-hash}"
incremental = false   # throwaway trees never get to reuse incremental state
```

Then add that root to the search: `REAP_ROOTS="$HOME/git:$HOME/.cargo/build"`. Each
workspace's dir is deleted once it has been idle for `REAP_AGE_DAYS`, like any other
build dir.

That includes your main checkout's dir: only a main checkout's own `target/` is
protected, and nothing tells which dir under `~/.cargo/build` belongs to it. To keep its
build state through a long break, build it in-tree again with a config file in that
checkout, kept out of git:

```toml
# <main checkout>/.cargo/config.toml
[build]
build-dir = "{workspace-root}/target"
```

Cargo also reads this file in every directory below it, so worktrees nested inside the
checkout (`repo/.worktrees/pr-42`) build into their own `target/` too. That is safe:
`{workspace-root}` differs per worktree, and their idle `target/` dirs are still deleted.

> **Don't share one build-dir across checkouts of the same repo.** A literal path
> (`build-dir = "/Users/you/.cargo/build-shared"`) looks like a way to compile
> dependencies once, but cargo identifies your own crates by name and version, not by
> location. Two checkouts of the same crate then reuse each other's build: `cargo
> build` reports nothing to do, and a worktree runs or tests *another* worktree's
> code. Include `{workspace-path-hash}` so each workspace gets its own dir.

If you already have a shared build-dir, `REAP_SHARED_BUILD_DIR` still wipes it once
it passes `REAP_SHARED_CAP_GB`.

## Testing

`tests/spec.rs` is the specification: one test per rule of what is deleted and what
is kept. Each test builds a throwaway tree of git worktrees, cargo build dirs and
Terraform modules in a temporary directory and checks what a run leaves behind.

```sh
cargo test                                        # the binary
REAP_BIN="$PWD/reap-build-dirs" cargo test        # the bash script, same spec
```

Ignored tests describe decided behavior that isn't implemented yet. The Rust code
follows [`docs/rust-type-design.md`](docs/rust-type-design.md); the migration order is
in [`ROADMAP.md`](ROADMAP.md).

## License

MIT
