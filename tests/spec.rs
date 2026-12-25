//! The behavior spec for reap-build-dirs: one test per rule of what it deletes
//! and what it keeps.
//!
//! Runs against the built binary, or against any other implementation named by
//! `REAP_BIN` (for example the bash script), so every implementation is held to
//! the same spec. Tests that use command-line flags only run against the binary.
//!
//! An `#[ignore]`d test is decided behavior that is not built yet; its reason says
//! what is missing.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use filetime::FileTime;
use tempfile::TempDir;

/// The implementation under test.
fn bin() -> PathBuf {
    // A cargo build-dir shared between checkouts of this repo can hand this test
    // binary to another checkout, still pointing at that checkout's program. Cargo
    // runs tests from the package root, so compare it with the compiled-in one.
    let here = std::env::current_dir().unwrap().canonicalize().unwrap();
    let built_for = Path::new(env!("CARGO_MANIFEST_DIR")).canonicalize().unwrap();
    assert_eq!(here, built_for, "stale test binary built for another checkout; rerun after `cargo clean`");
    match std::env::var_os("REAP_BIN") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(env!("CARGO_BIN_EXE_reap-build-dirs")),
    }
}

fn testing_binary() -> bool {
    std::env::var_os("REAP_BIN").is_none()
}

fn running_as_root() -> bool {
    let out = Command::new("id").arg("-u").output().expect("run id");
    String::from_utf8_lossy(&out.stdout).trim() == "0"
}

/// Every setting the implementations read, cleared so the caller's can't leak in.
const SETTINGS: &[&str] = &["REAP_ROOTS", "REAP_TEMP_ROOTS", "REAP_AGE_DAYS", "REAP_TERRAFORM",
    "REAP_SHARED_BUILD_DIR", "REAP_SHARED_CAP_GB", "REAP_LOW_FREE_GB",
    "REAP_LOW_FREE_AGE_HOURS", "REAP_WORKTREES", "REAP_WORKTREE_AGE_DAYS",
    "REAP_DOCKER_BUILD_CACHE", "REAP_DOCKER_CACHE_AGE_HOURS", "DRY_RUN"];

/// A throwaway tree of checkouts, temp dirs and build output.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("create fixture dir");
        let f = Fixture { dir };
        fs::create_dir_all(f.path("git")).unwrap();
        fs::create_dir_all(f.path("tmp")).unwrap();
        f
    }

    fn root(&self) -> PathBuf {
        // Canonical, because the script reports canonical paths (macOS /var -> /private/var).
        self.dir.path().canonicalize().unwrap()
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root().join(rel)
    }

    fn exists(&self, rel: &str) -> bool {
        self.path(rel).exists()
    }

    fn git(&self, args: &[&str]) {
        self.git_env(args, &[]);
    }

    fn git_env(&self, args: &[&str], env: &[(&str, &str)]) {
        let ok = Command::new("git")
            .envs(env.iter().copied())
            .args(["-c", "init.defaultBranch=main", "-c", "user.name=t", "-c", "user.email=t@t"])
            // Otherwise `commit` starts a detached `git maintenance`, whose lock files
            // can vanish while a test walks the tree to age it.
            .args(["-c", "maintenance.auto=false"])
            // A global commit.gpgsign would prompt for a key passphrase.
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .expect("run git")
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    }

    /// A main checkout at `git/<name>`.
    fn main_checkout(&self, name: &str) -> &Self {
        let p = self.path(&format!("git/{name}"));
        fs::create_dir_all(&p).unwrap();
        let p = p.to_str().unwrap().to_owned();
        self.git(&["-C", &p, "init", "-q"]);
        self.git(&["-C", &p, "commit", "-q", "--allow-empty", "-m", "init"]);
        self
    }

    /// A linked worktree of `git/<main>` at `git/<name>`.
    fn worktree(&self, main: &str, name: &str) -> &Self {
        let m = self.path(&format!("git/{main}"));
        let w = self.path(&format!("git/{name}"));
        self.git(&["-C", m.to_str().unwrap(), "worktree", "add", "-q", "--detach", w.to_str().unwrap()]);
        self
    }

    /// A cargo build dir: a marker file at its root plus `debug/deps`.
    fn cargo_dir(&self, rel: &str, marker: &str) -> &Self {
        let d = self.path(rel);
        fs::create_dir_all(d.join("debug/deps")).unwrap();
        fs::write(d.join(marker), "").unwrap();
        fs::write(d.join("debug/deps/libfoo.rlib"), "x").unwrap();
        self
    }

    /// A cargo build dir in the layout cargo uses from Rust 1.100: per-crate dirs
    /// under `debug/build/<crate>/<hash>/`, and no `debug/deps`.
    fn cargo_dir_new_layout(&self, rel: &str, marker: &str) -> &Self {
        let d = self.path(rel);
        let out = d.join("debug/build/foo/046198c1e40e5895/out");
        fs::create_dir_all(&out).unwrap();
        fs::write(d.join(marker), "").unwrap();
        fs::write(out.join("libfoo.rlib"), "x").unwrap();
        self
    }

    /// A Terraform module dir with downloaded providers.
    fn tf_dir(&self, module: &str) -> &Self {
        let d = self.path(module).join(".terraform/providers");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("provider-bin"), "x").unwrap();
        self
    }

    fn write(&self, rel: &str, contents: &str) -> &Self {
        let p = self.path(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, contents).unwrap();
        self
    }

    /// Set the mtime of everything under `rel` to `days` ago.
    fn age(&self, rel: &str, days: u64) -> &Self {
        self.age_hours(rel, days * 24)
    }

    fn age_hours(&self, rel: &str, hours: u64) -> &Self {
        let t = FileTime::from_system_time(SystemTime::now() - Duration::from_secs(hours * 3600));
        set_mtime_tree(&self.path(rel), t);
        self
    }

    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Run {
        let mut cmd = Command::new(bin());
        // Isolate from the caller's settings, and never let a run reach real dirs.
        for var in SETTINGS {
            cmd.env_remove(var);
        }
        cmd.env("HOME", self.root())
            // The real disk's free space must not decide a test: low-disk mode is off
            // unless a test turns it on.
            .env("REAP_LOW_FREE_GB", "0")
            .env("REAP_ROOTS", self.path("git"))
            .env("REAP_TEMP_ROOTS", self.path("tmp"))
            .envs(env.iter().copied())
            .args(args);
        Run(cmd.output().expect("run implementation"))
    }
}

fn set_mtime_tree(p: &Path, t: FileTime) {
    if p.is_dir() && !p.is_symlink() {
        for e in fs::read_dir(p).unwrap() {
            set_mtime_tree(&e.unwrap().path(), t);
        }
    }
    filetime::set_symlink_file_times(p, t, t).unwrap();
}

/// One reported deletion: `<date> <time> {deleted|would delete} <n> GiB  <path>  (<reason>)`.
#[derive(Debug, PartialEq)]
struct Reaped {
    path: String,
    reason: String,
}

struct Run(Output);

impl Run {
    fn code(&self) -> i32 {
        self.0.status.code().expect("exited normally")
    }
    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.0.stdout).into_owned()
    }
    fn reaped(&self) -> Vec<Reaped> {
        self.stdout().lines().filter_map(parse_reaped).collect()
    }
    fn reaped_paths(&self) -> Vec<String> {
        self.reaped().into_iter().map(|r| r.path).collect()
    }
    /// Whether the report has `<date> <time> FAILED  <path>` for `path`.
    fn failed(&self, path: &Path) -> bool {
        let failed = format!("FAILED  {}", path.display());
        self.stdout().lines().any(|l| l.get(20..) == Some(failed.as_str()))
    }
}

fn parse_reaped(line: &str) -> Option<Reaped> {
    let rest = line.get(20..)?;
    let rest = rest.strip_prefix("would delete ").or_else(|| rest.strip_prefix("deleted "))?;
    let (_size, rest) = rest.split_once(" GiB  ")?;
    let (path, reason) = rest.rsplit_once("  (")?;
    Some(Reaped { path: path.to_owned(), reason: reason.strip_suffix(')')?.to_owned() })
}

// --- Cargo build dirs -------------------------------------------------------------

#[test]
fn r01_idle_cargo_dir_in_a_worktree_is_deleted() {
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review")
        .cargo_dir("git/repo-review/target", "CACHEDIR.TAG")
        .cargo_dir("git/repo-review/.cargo-build-pr1", ".rustc_info.json")
        .age("git", 10);
    let run = f.run(&[], &[]);
    assert_eq!(run.code(), 0);
    assert!(!f.exists("git/repo-review/target"));
    assert!(!f.exists("git/repo-review/.cargo-build-pr1"), "found by either marker, any name");
}

#[test]
fn r01_idle_cargo_dir_in_a_temp_root_is_deleted() {
    let f = Fixture::new();
    f.cargo_dir("tmp/job-build", "CACHEDIR.TAG").age("tmp", 10);
    f.run(&[], &[]);
    assert!(!f.exists("tmp/job-build"));
}

#[test]
fn r02_recently_written_cargo_dir_is_kept() {
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review")
        .cargo_dir("git/repo-review/busy", "CACHEDIR.TAG")
        .age("git", 10)
        .age("git/repo-review/busy/debug/deps/libfoo.rlib", 0);
    f.run(&[], &[]);
    assert!(f.exists("git/repo-review/busy"));
}

#[test]
#[ignore = "not built yet: delete only while holding cargo's build lock"]
fn r03_build_dir_locked_by_a_running_build_is_kept() {
    // Idle by mtime, but cargo holds its lock on it: a build has just started.
    unimplemented!("hold <dir>/debug/.cargo-lock with an flock, then assert the dir is kept");
}

#[test]
fn r04_main_checkout_top_level_target_is_kept() {
    let f = Fixture::new();
    f.main_checkout("repo").cargo_dir("git/repo/target", "CACHEDIR.TAG").age("git", 10);
    f.run(&[], &[]);
    assert!(f.exists("git/repo/target"));
}

#[test]
fn r05_other_target_dirs_inside_the_main_checkout_are_deleted() {
    let f = Fixture::new();
    f.main_checkout("repo")
        .cargo_dir("git/repo/.review-copy/target", "CACHEDIR.TAG")
        .cargo_dir("git/repo/crates/x/target", "CACHEDIR.TAG")
        .age("git", 10);
    f.run(&[], &[]);
    assert!(!f.exists("git/repo/.review-copy/target"));
    assert!(!f.exists("git/repo/crates/x/target"));
}

#[test]
fn r06_custom_named_build_dir_inside_the_main_checkout_is_deleted() {
    let f = Fixture::new();
    f.main_checkout("repo").cargo_dir("git/repo/.cargo-build", "CACHEDIR.TAG").age("git", 10);
    f.run(&[], &[]);
    assert!(!f.exists("git/repo/.cargo-build"));
}

#[test]
fn r07_marker_without_deps_is_not_a_build_dir() {
    let f = Fixture::new();
    f.write("git/notes/CACHEDIR.TAG", "").age("git", 10);
    f.run(&[], &[]);
    assert!(f.exists("git/notes/CACHEDIR.TAG"));
}

#[test]
fn r07_build_dir_in_the_new_cargo_layout_is_deleted() {
    // Rust 1.100 stopped writing `debug/deps`; checking only for it kept every build
    // dir from then on.
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review")
        .cargo_dir_new_layout("git/repo-review/target", "CACHEDIR.TAG")
        .cargo_dir_new_layout("tmp/job", ".rustc_info.json")
        .age("git", 10).age("tmp", 10);
    let run = f.run(&[], &[]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(!f.exists("git/repo-review/target"));
    assert!(!f.exists("tmp/job"));
}

#[test]
fn r07_new_layout_build_dir_written_deep_inside_is_kept() {
    let f = Fixture::new();
    f.cargo_dir_new_layout("tmp/job", "CACHEDIR.TAG").age("tmp", 10)
        .age("tmp/job/debug/build/foo/046198c1e40e5895/out/libfoo.rlib", 0);
    f.run(&[], &[]);
    assert!(f.exists("tmp/job"));
}

#[test]
fn r07_crate_source_with_a_target_module_is_kept() {
    let f = Fixture::new();
    f.cargo_dir("git/vendor/registry/src/cc-1.0/src/target", "CACHEDIR.TAG").age("git", 10);
    f.run(&[], &[]);
    assert!(f.exists("git/vendor/registry/src/cc-1.0/src/target"));
}

#[test]
fn r07_temp_root_is_searched_only_four_levels_deep() {
    let f = Fixture::new();
    f.cargo_dir("tmp/a/b/c/d/e/deep", "CACHEDIR.TAG").age("tmp", 10);
    f.run(&[], &[]);
    assert!(f.exists("tmp/a/b/c/d/e/deep"));
}

#[test]
fn r07_dir_whose_age_cannot_be_checked_is_kept() {
    if running_as_root() {
        eprintln!("skipped: root can read everything, so this case can't be set up");
        return;
    }
    let f = Fixture::new();
    f.cargo_dir("tmp/unreadable", "CACHEDIR.TAG");
    fs::create_dir(f.path("tmp/unreadable/locked")).unwrap();
    f.age("tmp", 10);
    set_mode(&f.path("tmp/unreadable/locked"), 0o000);
    // Dry run: rm can't remove an unreadable folder either, so only the report
    // shows whether the implementation tried.
    let run = f.run(&["--dry-run"], &[("DRY_RUN", "1")]);
    set_mode(&f.path("tmp/unreadable/locked"), 0o755);
    assert!(run.reaped().is_empty(), "tried to delete: {:?}", run.reaped());

    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review").tf_dir("git/repo-review/infra");
    fs::create_dir(f.path("git/repo-review/infra/.terraform/locked")).unwrap();
    f.age("git", 10);
    set_mode(&f.path("git/repo-review/infra/.terraform/locked"), 0o000);
    let run = f.run(&["--dry-run"], &[("DRY_RUN", "1")]);
    set_mode(&f.path("git/repo-review/infra/.terraform/locked"), 0o755);
    assert!(run.reaped().is_empty(), "tried to delete: {:?}", run.reaped());
}

#[test]
fn r15_idle_per_workspace_build_dir_under_a_build_root_is_deleted() {
    // `build-dir = "{cargo-cache-home}/build/{workspace-path-hash}"` lays dirs out
    // as <root>/<2 hex>/<hash>, with no checkout to tie them to.
    let f = Fixture::new();
    f.cargo_dir("build/59/a9c965ec3ac137", ".rustc_info.json")
        .cargo_dir("build/b0/7114977524b2ca", "CACHEDIR.TAG")
        .age("build", 10)
        .age("build/b0/7114977524b2ca/debug/deps/libfoo.rlib", 0);
    let roots = format!("{}:{}", f.path("git").display(), f.path("build").display());
    f.run(&[], &[("REAP_ROOTS", &roots)]);
    assert!(!f.exists("build/59/a9c965ec3ac137"));
    assert!(f.exists("build/b0/7114977524b2ca"), "a recently used workspace's dir is kept");
}

// --- Terraform -----------------------------------------------------------------

#[test]
fn r08_idle_terraform_dir_in_a_worktree_is_deleted() {
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review").tf_dir("git/repo-review/infra").age("git", 10);
    f.run(&[], &[]);
    assert!(!f.exists("git/repo-review/infra/.terraform"));
}

#[test]
fn r02_terraform_dir_written_anywhere_inside_recently_is_kept() {
    // `terraform init` writes providers several levels down and leaves `.terraform`
    // and its direct children untouched.
    let provider = "git/repo-review/infra/.terraform/providers/registry.terraform.io/hashicorp/aws/6.0.0/darwin_arm64/terraform-provider-aws";
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review")
        .tf_dir("git/repo-review/infra").write(provider, "x")
        .age("git", 10)
        .age(provider, 0);
    f.run(&[], &[]);
    assert!(f.exists(provider));
}

#[test]
fn r02_terraform_dir_of_a_recently_edited_module_is_kept() {
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review")
        .tf_dir("git/repo-review/infra").write("git/repo-review/infra/main.tf", "")
        .age("git", 10)
        .age("git/repo-review/infra/main.tf", 0);
    f.run(&[], &[]);
    assert!(f.exists("git/repo-review/infra/.terraform"));
}

#[test]
fn r09_terraform_dir_in_the_main_checkout_is_kept() {
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review")
        .tf_dir("git/repo/infra").tf_dir("git/repo").tf_dir("git/repo-review")
        .age("git", 10);
    f.run(&[], &[]);
    assert!(f.exists("git/repo/infra/.terraform"));
    // At a checkout's top level git names the repo's dir relative to it.
    assert!(f.exists("git/repo/.terraform"));
    assert!(!f.exists("git/repo-review/.terraform"));
}

#[test]
fn r09_terraform_dir_with_local_state_is_kept() {
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review")
        .tf_dir("git/repo-review/state-file").write("git/repo-review/state-file/terraform.tfstate", "{}")
        .tf_dir("git/repo-review/state-dir").write("git/repo-review/state-dir/terraform.tfstate.d/dev/terraform.tfstate", "{}")
        .tf_dir("git/repo-review/state-link");
    // A link to state kept elsewhere, currently missing: the state may come back.
    std::os::unix::fs::symlink("/nonexistent/terraform.tfstate", f.path("git/repo-review/state-link/terraform.tfstate")).unwrap();
    f.age("git", 10);
    f.run(&[], &[]);
    assert!(f.exists("git/repo-review/state-file/.terraform"));
    assert!(f.exists("git/repo-review/state-dir/.terraform"));
    assert!(f.exists("git/repo-review/state-link/.terraform"));
}

#[test]
fn r09_terraform_dir_with_a_non_default_workspace_is_kept() {
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review")
        .tf_dir("git/repo-review/infra").write("git/repo-review/infra/.terraform/environment", "staging")
        .age("git", 10);
    f.run(&[], &[]);
    assert!(f.exists("git/repo-review/infra/.terraform"));
}

#[test]
fn r09_terraform_dir_whose_workspace_cannot_be_read_is_kept() {
    if running_as_root() {
        eprintln!("skipped: root can read everything, so this case can't be set up");
        return;
    }
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review")
        .tf_dir("git/repo-review/infra").write("git/repo-review/infra/.terraform/environment", "staging")
        .age("git", 10);
    set_mode(&f.path("git/repo-review/infra/.terraform/environment"), 0o000);
    let run = f.run(&["--dry-run"], &[("DRY_RUN", "1")]);
    set_mode(&f.path("git/repo-review/infra/.terraform/environment"), 0o644);
    assert!(run.reaped().is_empty(), "tried to delete: {:?}", run.reaped());
}

#[test]
fn r10_terraform_dir_is_kept_when_git_fails_for_its_repo() {
    // git runs, but can't read this repo: it can't tell a worktree from a main checkout.
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review")
        .tf_dir("git/repo-review/infra").tf_dir("git/repo/infra")
        .main_checkout("other").worktree("other", "other-review").tf_dir("git/other-review/infra")
        .age("git", 10);
    let repo = f.path("git/repo");
    f.git(&["-C", repo.to_str().unwrap(), "config", "core.repositoryformatversion", "1"]);
    f.git(&["-C", repo.to_str().unwrap(), "config", "extensions.unknownToGit", "true"]);
    let run = f.run(&[], &[]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(f.exists("git/repo-review/infra/.terraform"));
    assert!(f.exists("git/repo/infra/.terraform"));
    assert!(!f.exists("git/other-review/infra/.terraform"), "one broken repo stopped the rest");
    if testing_binary() {
        let skip = format!("skip {}: git failed", f.path("git/repo-review/infra/.terraform").display());
        assert!(run.stdout().contains(&skip), "{}", run.stdout());
    }
}

#[test]
fn r10_terraform_dir_outside_any_git_repo_is_kept() {
    let f = Fixture::new();
    f.tf_dir("git/loose").age("git", 10);
    f.run(&[], &[]);
    assert!(f.exists("git/loose/.terraform"));
}

#[test]
fn r10_terraform_can_be_switched_off() {
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review").tf_dir("git/repo-review/infra").age("git", 10);
    f.run(&[], &[("REAP_TERRAFORM", "0")]);
    assert!(f.exists("git/repo-review/infra/.terraform"));
}

#[test]
fn r12_terraform_switch_is_0_or_1_and_empty_means_on() {
    for bad in ["yes", "true", "2"] {
        let f = Fixture::new();
        f.cargo_dir("tmp/job", "CACHEDIR.TAG").age("tmp", 10);
        let run = f.run(&[], &[("REAP_TERRAFORM", bad)]);
        assert_eq!(run.code(), 2, "REAP_TERRAFORM={bad}");
        assert!(f.exists("tmp/job"), "REAP_TERRAFORM={bad} deleted");
    }
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review").tf_dir("git/repo-review/infra").age("git", 10);
    let run = f.run(&[], &[("REAP_TERRAFORM", "")]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(!f.exists("git/repo-review/infra/.terraform"));
}

// --- Shared build-dir ----------------------------------------------------------

#[test]
fn r11_shared_build_dir_under_the_cap_is_kept() {
    let f = Fixture::new();
    f.cargo_dir("shared", ".rustc_info.json").age("shared", 10);
    let shared = f.path("shared");
    f.run(&[], &[("REAP_SHARED_BUILD_DIR", shared.to_str().unwrap()), ("REAP_SHARED_CAP_GB", "1000")]);
    assert!(f.exists("shared"));
}

#[test]
fn r11_shared_build_dir_is_not_reaped_as_an_ordinary_build_dir() {
    // Under ~/git it would also match the cargo search; only the cap may remove it.
    let f = Fixture::new();
    f.cargo_dir("git/shared", ".rustc_info.json").age("git", 10);
    let shared = f.path("git/shared");
    f.run(&[], &[("REAP_SHARED_BUILD_DIR", shared.to_str().unwrap())]);
    assert!(f.exists("git/shared"));
}

#[test]
#[ignore = "not built yet: wipe over the cap unless cargo holds the dir's lock"]
fn r11_shared_build_dir_over_the_cap_is_wiped_unless_locked() {
    // Today this depends on whether any cargo process runs on the machine, so it
    // can't be tested deterministically.
    unimplemented!("wiped when unlocked; kept with a 'retry next run' line when locked");
}

// --- Low disk ------------------------------------------------------------------

/// Settings that put every run in low-disk mode, whatever the real disk holds.
const LOW_DISK: (&str, &str) = ("REAP_LOW_FREE_GB", "999999999");

#[test]
fn r26_low_disk_reaps_cargo_dirs_idle_for_the_low_disk_hours() {
    let f = Fixture::new();
    f.cargo_dir("tmp/h4", "CACHEDIR.TAG").cargo_dir_new_layout("tmp/h8", "CACHEDIR.TAG")
        .age_hours("tmp/h4", 4).age_hours("tmp/h8", 8);
    let run = f.run(&[], &[LOW_DISK, ("REAP_LOW_FREE_AGE_HOURS", "6")]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(f.exists("tmp/h4"), "deleted before 6 hours");
    assert_eq!(run.reaped(), vec![Reaped {
        path: f.path("tmp/h8").to_str().unwrap().to_owned(),
        reason: String::from("cargo, idle 6h+, low disk"),
    }]);
    assert!(run.stdout().contains("low disk (free "), "{}", run.stdout());
}

#[test]
fn r26_low_disk_keeps_a_dir_idle_overnight_by_default() {
    // Yesterday's work survives the night; review trees still go within a day.
    let f = Fixture::new();
    f.cargo_dir("tmp/h12", "CACHEDIR.TAG").cargo_dir("tmp/h20", "CACHEDIR.TAG")
        .age_hours("tmp/h12", 12).age_hours("tmp/h20", 20);
    f.run(&[], &[LOW_DISK]);
    assert!(f.exists("tmp/h12"), "deleted a dir idle only overnight");
    assert!(!f.exists("tmp/h20"));
}

#[test]
fn r26_with_enough_free_space_the_day_rule_applies() {
    let f = Fixture::new();
    f.cargo_dir("tmp/h8", "CACHEDIR.TAG").age_hours("tmp/h8", 8);
    let run = f.run(&[], &[("REAP_LOW_FREE_GB", "0"), ("REAP_LOW_FREE_AGE_HOURS", "6")]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(f.exists("tmp/h8"));
    assert!(!run.stdout().contains("low disk"), "{}", run.stdout());
}

#[test]
fn r26_low_disk_compares_free_space_in_gib() {
    // A df reporting exactly 100 GiB free: a 101 GB threshold is low disk, 99 is not.
    let f = Fixture::new();
    let df = "#!/bin/sh\necho 'Filesystem 1024-blocks Used Available Capacity Mounted on'\n\
              echo 'fake 0 0 104857600 0% /'\n";
    let path = path_without(&f, "df", Some(df));
    f.cargo_dir("tmp/h8", "CACHEDIR.TAG").age_hours("tmp/h8", 8);
    f.run(&[], &[("PATH", &path), ("REAP_LOW_FREE_GB", "99"), ("REAP_LOW_FREE_AGE_HOURS", "6")]);
    assert!(f.exists("tmp/h8"), "99 GB threshold with 100 GiB free counted as low disk");
    let run = f.run(&[], &[("PATH", &path), ("REAP_LOW_FREE_GB", "101"), ("REAP_LOW_FREE_AGE_HOURS", "6")]);
    assert!(!f.exists("tmp/h8"), "101 GB threshold with 100 GiB free not counted as low disk");
    assert!(run.stdout().contains("low disk (free 100.0 GiB < 101 GiB)"), "{}", run.stdout());
}

#[test]
fn r26_low_disk_still_keeps_the_main_checkout_target() {
    let f = Fixture::new();
    f.main_checkout("repo").cargo_dir("git/repo/target", "CACHEDIR.TAG").age("git", 10);
    f.run(&[], &[LOW_DISK]);
    assert!(f.exists("git/repo/target"));
}

#[test]
fn r26_low_disk_leaves_terraform_on_the_day_rule() {
    // .terraform dirs are small once providers come from a plugin cache; low disk
    // is about build output.
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review").tf_dir("git/repo-review/infra")
        .age("git", 10).age_hours("git/repo-review/infra", 8);
    f.run(&[], &[LOW_DISK, ("REAP_LOW_FREE_AGE_HOURS", "6")]);
    assert!(f.exists("git/repo-review/infra/.terraform"));
}

#[test]
fn r26_low_disk_hours_longer_than_the_day_rule_never_keep_more() {
    // Low disk only ever lowers the threshold.
    let f = Fixture::new();
    f.cargo_dir("tmp/d2", "CACHEDIR.TAG").age("tmp/d2", 2);
    f.run(&[], &[LOW_DISK, ("REAP_AGE_DAYS", "1"), ("REAP_LOW_FREE_AGE_HOURS", "100")]);
    assert!(!f.exists("tmp/d2"));
}

// --- Settings ------------------------------------------------------------------

#[test]
fn r12_invalid_age_stops_before_deleting_anything() {
    for bad in ["3d", "three", "-1", "0"] {
        let f = Fixture::new();
        f.main_checkout("repo").worktree("repo", "repo-review")
            .cargo_dir("git/repo-review/target", "CACHEDIR.TAG").age("git", 10);
        let run = f.run(&[], &[("REAP_AGE_DAYS", bad)]);
        assert_eq!(run.code(), 2, "REAP_AGE_DAYS={bad}");
        assert!(f.exists("git/repo-review/target"), "REAP_AGE_DAYS={bad} deleted");
    }
}

#[test]
fn r12_invalid_low_disk_settings_stop_before_deleting_anything() {
    for (var, bad) in [("REAP_LOW_FREE_AGE_HOURS", "0"), ("REAP_LOW_FREE_AGE_HOURS", "6h"),
                       ("REAP_LOW_FREE_AGE_HOURS", "-1"), ("REAP_LOW_FREE_GB", "lots"),
                       ("REAP_LOW_FREE_GB", "-1"), ("REAP_LOW_FREE_GB", "9999999999999")] {
        let f = Fixture::new();
        f.cargo_dir("tmp/job", "CACHEDIR.TAG").age("tmp", 10);
        let run = f.run(&[], &[(var, bad)]);
        assert_eq!(run.code(), 2, "{var}={bad}");
        assert!(f.exists("tmp/job"), "{var}={bad} deleted");
    }
}

#[test]
fn r12_invalid_shared_cap_stops_before_deleting_anything() {
    let f = Fixture::new();
    f.cargo_dir("tmp/job", "CACHEDIR.TAG").age("tmp", 10);
    let run = f.run(&[], &[("REAP_SHARED_CAP_GB", "lots")]);
    assert_eq!(run.code(), 2);
    assert!(f.exists("tmp/job"));
}

#[test]
fn r12_shared_cap_too_large_to_compute_stops_before_deleting_anything() {
    // In bash, cap × 1048576 KB wraps past 2^63 to a negative limit, so "never
    // wipe" turned into "always wipe".
    let f = Fixture::new();
    f.cargo_dir("shared", ".rustc_info.json").age("shared", 10);
    let shared = f.path("shared");
    let run = f.run(&[], &[("REAP_SHARED_BUILD_DIR", shared.to_str().unwrap()),
                            ("REAP_SHARED_CAP_GB", "9999999999999")]);
    assert_eq!(run.code(), 2, "{}", run.stdout());
    assert!(f.exists("shared"));
}

#[test]
fn r12_empty_roots_mean_the_default() {
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review")
        .cargo_dir("git/repo-review/target", "CACHEDIR.TAG").tf_dir("git/repo-review/infra")
        .age("git", 10);
    let run = f.run(&[], &[("REAP_ROOTS", "")]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(!f.exists("git/repo-review/target"));
    assert!(!f.exists("git/repo-review/infra/.terraform"));
}

#[test]
fn r12_flag_overrides_environment_variable() {
    if !testing_binary() {
        return;
    }
    let f = Fixture::new();
    f.cargo_dir("tmp/job", "CACHEDIR.TAG").age("tmp", 3);
    // The variable alone would delete a 3-day-old dir; the flag says 5 days.
    f.run(&["--age-days", "5"], &[("REAP_AGE_DAYS", "1")]);
    assert!(f.exists("tmp/job"));
    f.run(&[], &[("REAP_AGE_DAYS", "1")]);
    assert!(!f.exists("tmp/job"));
}

#[test]
fn r12_low_disk_flags_override_environment_variables() {
    if !testing_binary() {
        return;
    }
    // The variable says low disk; the flag turns it off.
    let f = Fixture::new();
    f.cargo_dir("tmp/h8", "CACHEDIR.TAG").age_hours("tmp/h8", 8);
    f.run(&["--low-free-gb", "0"], &[LOW_DISK]);
    assert!(f.exists("tmp/h8"), "--low-free-gb 0 ignored");
    // The variable alone would keep an 8-hour-old dir; the flag says 6 hours.
    f.run(&["--low-free-age-hours", "6"], &[LOW_DISK, ("REAP_LOW_FREE_AGE_HOURS", "12")]);
    assert!(!f.exists("tmp/h8"), "--low-free-age-hours ignored");
}

#[test]
fn r12_invalid_flag_stops_before_deleting_anything() {
    if !testing_binary() {
        return;
    }
    let f = Fixture::new();
    f.cargo_dir("tmp/job", "CACHEDIR.TAG").age("tmp", 10);
    let run = f.run(&["--age-days", "0"], &[]);
    assert_eq!(run.code(), 2);
    assert!(f.exists("tmp/job"));
}

// --- Failures, dry run, report -------------------------------------------------

#[test]
fn r13_failed_delete_is_reported() {
    if running_as_root() {
        eprintln!("skipped: root can delete anything");
        return;
    }
    let f = Fixture::new();
    f.cargo_dir("tmp/stuck", "CACHEDIR.TAG").write("tmp/stuck/sealed/file", "x").age("tmp", 10);
    set_mode(&f.path("tmp/stuck/sealed"), 0o555);
    let run = f.run(&[], &[]);
    set_mode(&f.path("tmp/stuck/sealed"), 0o755);
    assert!(run.stdout().contains("FAILED"), "{}", run.stdout());
}

#[test]
fn r13_failed_cargo_delete_exits_nonzero_after_finishing() {
    if running_as_root() {
        eprintln!("skipped: root can delete anything");
        return;
    }
    let f = Fixture::new();
    f.cargo_dir("tmp/stuck", "CACHEDIR.TAG").write("tmp/stuck/sealed/file", "x")
        .cargo_dir("tmp/fine", "CACHEDIR.TAG")
        .age("tmp", 10);
    set_mode(&f.path("tmp/stuck/sealed"), 0o555);
    let run = f.run(&[], &[]);
    set_mode(&f.path("tmp/stuck/sealed"), 0o755);
    assert_eq!(run.code(), 1, "{}", run.stdout());
    assert!(!f.exists("tmp/fine"), "one failure must not stop the other deletes");
    assert!(run.stdout().lines().last().is_some_and(|l| l.contains(" done (free ")));
}

#[test]
fn r13_failed_terraform_delete_exits_nonzero() {
    if running_as_root() {
        eprintln!("skipped: root can delete anything");
        return;
    }
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review")
        .tf_dir("git/repo-review/infra").write("git/repo-review/infra/.terraform/sealed/file", "x")
        .age("git", 10);
    set_mode(&f.path("git/repo-review/infra/.terraform/sealed"), 0o555);
    let run = f.run(&[], &[]);
    set_mode(&f.path("git/repo-review/infra/.terraform/sealed"), 0o755);
    assert_eq!(run.code(), 1, "{}", run.stdout());
    assert!(run.failed(&f.path("git/repo-review/infra/.terraform")), "{}", run.stdout());
}

#[test]
fn r13_successful_run_exits_zero() {
    let f = Fixture::new();
    f.cargo_dir("tmp/fine", "CACHEDIR.TAG").age("tmp", 10);
    assert_eq!(f.run(&[], &[]).code(), 0);
    assert!(!f.exists("tmp/fine"));
}

#[test]
fn r14_dry_run_changes_nothing_but_reports_the_plan() {
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review")
        .cargo_dir("git/repo-review/target", "CACHEDIR.TAG")
        .tf_dir("git/repo-review/infra")
        .age("git", 10);
    for (args, env) in [(vec!["--dry-run"], vec![]), (vec![], vec![("DRY_RUN", "1")])] {
        let run = f.run(&args, &env);
        assert_eq!(run.code(), 0);
        assert!(f.exists("git/repo-review/target") && f.exists("git/repo-review/infra/.terraform"));
        let target = f.path("git/repo-review/target").to_str().unwrap().to_owned();
        let tf = f.path("git/repo-review/infra/.terraform").to_str().unwrap().to_owned();
        let mut paths = run.reaped_paths();
        paths.sort();
        assert_eq!(paths, vec![tf, target]);
    }
}

#[test]
fn report_lines_have_the_stable_format() {
    let f = Fixture::new();
    f.cargo_dir("tmp/job", "CACHEDIR.TAG").age("tmp", 10);
    f.main_checkout("repo").worktree("repo", "repo-review").tf_dir("git/repo-review/infra").age("git", 10);
    let run = f.run(&[], &[]);
    let lines: Vec<String> = run.stdout().lines().map(str::to_owned).collect();
    assert!(lines.first().is_some_and(|l| l.contains(" start (free ")), "{lines:?}");
    assert!(lines.last().is_some_and(|l| l.contains(" done (free ")), "{lines:?}");
    for l in &lines {
        let ts = &l[..19];
        let shape = ts.char_indices().all(|(i, c)| match i {
            4 | 7 => c == '-',
            10 => c == ' ',
            13 | 16 => c == ':',
            _ => c.is_ascii_digit(),
        });
        assert!(shape && l.as_bytes()[19] == b' ', "timestamp: {l}");
    }
    let mut reaped = run.reaped();
    reaped.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(
        reaped,
        vec![
            Reaped { path: f.path("git/repo-review/infra/.terraform").to_str().unwrap().to_owned(),
                     reason: "terraform, idle 3d+".into() },
            Reaped { path: f.path("tmp/job").to_str().unwrap().to_owned(), reason: "cargo, idle 3d+".into() },
        ]
    );
}

// --- Environment the reaper can't assume ---------------------------------------

#[test]
fn r16_refuses_to_start_when_git_cannot_run() {
    // Without git a main checkout can't be recognized, so its target/ would lose
    // its protection. Covers git missing and git present but broken (as after a
    // macOS update breaks the command line tools).
    for broken_git in [None, Some("#!/bin/sh\necho 'xcrun: error: invalid active developer path' >&2\nexit 1\n")] {
        let f = Fixture::new();
        f.main_checkout("repo").cargo_dir("git/repo/target", "CACHEDIR.TAG")
            .cargo_dir("tmp/job", "CACHEDIR.TAG")
            .age("git", 10).age("tmp", 10);
        let path = path_without(&f, "git", broken_git);
        let run = f.run(&[], &[("PATH", &path)]);
        assert_eq!(run.code(), 2, "broken_git={}: {}", broken_git.is_some(), run.stdout());
        assert!(f.exists("git/repo/target") && f.exists("tmp/job"), "deleted without git");
        assert_eq!(run.stdout(), "", "started without git");
    }
}

#[test]
fn r17_another_users_build_dir_is_skipped_silently() {
    let f = Fixture::new();
    f.cargo_dir("tmp/theirs", "CACHEDIR.TAG").cargo_dir("tmp/mine", "CACHEDIR.TAG").age("tmp", 10);
    if !as_superuser(&["chown", "-R", "65534", f.path("tmp/theirs").to_str().unwrap()]) {
        eprintln!("skipped: needs root or passwordless sudo to create another user's dir");
        return;
    }
    let run = f.run(&[], &[]);
    as_superuser(&["chown", "-R", &uid(), f.path("tmp/theirs").to_str().unwrap()]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(f.exists("tmp/theirs"));
    assert!(!f.exists("tmp/mine"));
    assert!(!run.stdout().contains("tmp/theirs"), "mentioned: {}", run.stdout());
}

#[test]
fn r17_another_users_terraform_dir_is_skipped_silently() {
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review")
        .tf_dir("git/repo-review/theirs").tf_dir("git/repo-review/mine")
        .age("git", 10);
    let theirs = f.path("git/repo-review/theirs/.terraform");
    if !as_superuser(&["chown", "-R", "65534", theirs.to_str().unwrap()]) {
        eprintln!("skipped: needs root or passwordless sudo to create another user's dir");
        return;
    }
    let run = f.run(&[], &[]);
    as_superuser(&["chown", "-R", &uid(), theirs.to_str().unwrap()]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(f.exists("git/repo-review/theirs/.terraform"));
    assert!(!f.exists("git/repo-review/mine/.terraform"));
}

#[test]
fn r18_reading_a_dir_is_not_activity() {
    // Only writes count: a dir that is only read, as by `terraform plan` or a no-op
    // `cargo build`, is idle. Recreating it costs a rebuild or a `terraform init`.
    let f = Fixture::new();
    f.cargo_dir("tmp/job", "CACHEDIR.TAG").age("tmp", 10);
    f.main_checkout("repo").worktree("repo", "repo-review").tf_dir("git/repo-review/infra").age("git", 10);
    for read in ["tmp/job/debug/deps/libfoo.rlib", "git/repo-review/infra/.terraform/providers/provider-bin"] {
        filetime::set_file_atime(f.path(read), FileTime::now()).unwrap();
    }
    f.run(&[], &[]);
    assert!(!f.exists("tmp/job"));
    assert!(!f.exists("git/repo-review/infra/.terraform"));
}

#[test]
fn r18_idle_means_no_write_for_the_full_number_of_days() {
    // Same boundary on every OS: BSD and GNU find round -mtime differently.
    let f = Fixture::new();
    f.cargo_dir("tmp/h70", "CACHEDIR.TAG").cargo_dir("tmp/h74", "CACHEDIR.TAG")
        .age_hours("tmp/h70", 70).age_hours("tmp/h74", 74);
    f.run(&[], &[("REAP_AGE_DAYS", "3")]);
    assert!(f.exists("tmp/h70"), "deleted before 3 full days");
    assert!(!f.exists("tmp/h74"));

    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo-review")
        .tf_dir("git/repo-review/h70").tf_dir("git/repo-review/h74")
        .age("git", 10).age_hours("git/repo-review/h70", 70).age_hours("git/repo-review/h74", 74);
    f.run(&[], &[("REAP_AGE_DAYS", "3")]);
    assert!(f.exists("git/repo-review/h70/.terraform"), "deleted before 3 full days");
    assert!(!f.exists("git/repo-review/h74/.terraform"));
}

#[test]
fn r19_links_are_not_followed_out_of_a_root() {
    let f = Fixture::new();
    f.cargo_dir("outside/target", "CACHEDIR.TAG").age("outside", 10);
    std::os::unix::fs::symlink(f.path("outside"), f.path("git/link")).unwrap();
    f.run(&[], &[]);
    assert!(f.exists("outside/target"));

    // A worktree reached only through a link is outside the roots too.
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "../outside/wt").tf_dir("outside/wt/infra").age("outside", 10);
    std::os::unix::fs::symlink(f.path("outside"), f.path("git/link")).unwrap();
    f.run(&[], &[]);
    assert!(f.exists("outside/wt/infra/.terraform"));
}

#[test]
fn r20_paths_with_spaces_are_handled() {
    let f = Fixture::new();
    f.cargo_dir("tmp/my build", "CACHEDIR.TAG").age("tmp", 10);
    let run = f.run(&[], &[]);
    assert!(!f.exists("tmp/my build"));
    assert_eq!(run.reaped_paths(), vec![f.path("tmp/my build").to_str().unwrap().to_owned()]);
}

#[test]
fn r21_nested_build_dirs() {
    // All idle: the outer dir goes, and the inner one is not reported separately.
    let f = Fixture::new();
    f.cargo_dir("tmp/outer", "CACHEDIR.TAG").cargo_dir("tmp/outer/inner", "CACHEDIR.TAG").age("tmp", 10);
    let run = f.run(&[], &[]);
    assert_eq!(run.code(), 0);
    assert_eq!(run.reaped_paths(), vec![f.path("tmp/outer").to_str().unwrap().to_owned()]);
    // Inner written recently: the whole outer tree counts as in use.
    let f = Fixture::new();
    f.cargo_dir("tmp/outer", "CACHEDIR.TAG").cargo_dir("tmp/outer/inner", "CACHEDIR.TAG")
        .age("tmp", 10).age("tmp/outer/inner/debug/deps/libfoo.rlib", 0);
    f.run(&[], &[]);
    assert!(f.exists("tmp/outer/inner"));
}

#[test]
fn r23_worktree_nested_inside_the_main_checkout_is_a_worktree() {
    // Review worktrees often live inside the main checkout (`repo/.worktrees/pr1`).
    // Being under the main checkout's path doesn't make their target/ the main one.
    let f = Fixture::new();
    f.main_checkout("repo").worktree("repo", "repo/.worktrees/pr1")
        .cargo_dir("git/repo/target", "CACHEDIR.TAG")
        .cargo_dir("git/repo/.worktrees/pr1/target", "CACHEDIR.TAG")
        .age("git", 10);
    let run = f.run(&[], &[]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(f.exists("git/repo/target"), "main checkout's target/ deleted");
    assert!(!f.exists("git/repo/.worktrees/pr1/target"), "nested worktree's target/ kept");
}

// --- Deleting safely while other tools run ---------------------------------------

#[test]
#[ignore = "not built yet: keep a dir that any process holds a BSD lock on"]
fn r24_dir_locked_by_any_process_is_kept() {
    // The systemd-tmpfiles convention: a tool keeps its dir by holding flock on it. The
    // reaper also holds that lock while deleting, so the tool waits instead of failing.
    use rustix::fs::{FlockOperation, flock};
    let f = Fixture::new();
    f.cargo_dir("tmp/job", "CACHEDIR.TAG").age("tmp", 10);
    f.main_checkout("repo").worktree("repo", "repo-review").tf_dir("git/repo-review/infra").age("git", 10);
    let locks: Vec<fs::File> = ["tmp/job", "git/repo-review/infra/.terraform"].iter().map(|d| {
        let dir = fs::File::open(f.path(d)).unwrap();
        flock(&dir, FlockOperation::NonBlockingLockExclusive).unwrap();
        dir
    }).collect();
    let run = f.run(&[], &[]);
    drop(locks);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(f.exists("tmp/job"));
    assert!(f.exists("git/repo-review/infra/.terraform"));
}

#[test]
#[ignore = "not built yet: rename a dir aside before deleting it"]
fn r25_failed_delete_leaves_nothing_at_the_original_path() {
    // A half-deleted cache at its real path is worse than none: the next build or
    // `terraform init` reads it. Renamed first, a failure leaves the remains aside.
    if running_as_root() {
        eprintln!("skipped: root can delete anything");
        return;
    }
    let f = Fixture::new();
    f.cargo_dir("tmp/stuck", "CACHEDIR.TAG").write("tmp/stuck/sealed/file", "x").age("tmp", 10);
    set_mode(&f.path("tmp/stuck/sealed"), 0o555);
    let run = f.run(&[], &[]);
    let leftovers: Vec<PathBuf> = fs::read_dir(f.path("tmp")).unwrap().map(|e| e.unwrap().path())
        .filter(|p| p.file_name().unwrap().to_str().unwrap().starts_with("stuck.reap-")).collect();
    for l in &leftovers {
        set_mode(&l.join("sealed"), 0o755);
    }
    assert_eq!(run.code(), 1, "{}", run.stdout());
    assert!(!f.exists("tmp/stuck"), "half-deleted dir left at its path");
    assert_eq!(leftovers.len(), 1, "{leftovers:?}");
    assert!(run.failed(&f.path("tmp/stuck")), "{}", run.stdout());

    // The next run finishes the job, whatever the remains' age.
    let run = f.run(&[], &[]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(!leftovers[0].exists());
}

#[test]
#[cfg(target_os = "macos")]
fn r22_macos_user_temp_dir_is_searched_without_tmpdir() {
    // cron or a wrapper script may start the reaper without TMPDIR, and the per-user
    // temp dir's path differs on every Mac, so it must be found without either. With
    // no REAP_TEMP_ROOTS this searches the real temp dirs: dry run, and an `rm` that
    // always fails, so a broken dry run can't delete anything real.
    let out = Command::new("getconf").arg("DARWIN_USER_TEMP_DIR").output().unwrap();
    let user_tmp = String::from_utf8(out.stdout).unwrap();
    let dir = tempfile::tempdir_in(user_tmp.trim()).unwrap();
    let job = dir.path().canonicalize().unwrap().join("job");
    fs::create_dir_all(job.join("debug/deps")).unwrap();
    fs::write(job.join("CACHEDIR.TAG"), "").unwrap();
    set_mtime_tree(&job, FileTime::from_system_time(SystemTime::now() - Duration::from_secs(10 * 86400)));
    let git = dir.path().join("git");
    fs::create_dir_all(&git).unwrap();

    let no_rm = Fixture::new();
    let path = path_without(&no_rm, "rm", Some("#!/bin/sh\nexit 1\n"));
    let mut cmd = Command::new(bin());
    cmd.env("PATH", path);
    for var in SETTINGS.iter().chain(&["TMPDIR"]).filter(|v| **v != "REAP_ROOTS") {
        cmd.env_remove(var);
    }
    cmd.env("REAP_LOW_FREE_GB", "0");
    let run = Run(cmd.env("REAP_ROOTS", &git).arg("--dry-run").output().unwrap());
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(job.exists());
    assert!(run.reaped_paths().contains(&job.to_str().unwrap().to_owned()), "{}", run.stdout());
}

/// A PATH holding every command on the current PATH except `cmd`, plus, when
/// given, a `cmd` that runs this script instead.
fn path_without(f: &Fixture, cmd: &str, replacement: Option<&str>) -> String {
    use std::os::unix::fs::PermissionsExt;
    let bin = f.path("bin");
    fs::create_dir_all(&bin).unwrap();
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap()) {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let name = e.file_name();
            if name == cmd || bin.join(&name).exists() {
                continue;
            }
            let _ = std::os::unix::fs::symlink(e.path(), bin.join(&name));
        }
    }
    if let Some(script) = replacement {
        fs::write(bin.join(cmd), script).unwrap();
        fs::set_permissions(bin.join(cmd), fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin.to_str().unwrap().to_owned()
}

fn uid() -> String {
    let out = Command::new("id").arg("-u").output().expect("run id");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Run a command as root: directly when already root, else via `sudo -n`.
fn as_superuser(cmd: &[&str]) -> bool {
    let mut c = if running_as_root() {
        let mut c = Command::new(cmd[0]);
        c.args(&cmd[1..]);
        c
    } else {
        let mut c = Command::new("sudo");
        c.arg("-n").args(cmd);
        c
    };
    c.output().is_ok_and(|o| o.status.success())
}

fn set_mode(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
}

// --- Idle linked worktrees (REAP_WORKTREES=1) --------------------------------------

const WORKTREES_ON: (&str, &str) = ("REAP_WORKTREES", "1");

/// `GIT_COMMITTER_DATE` for `days` ago. Git stamps reflog entries with it, so a
/// worktree added under it records its HEAD as having moved then.
fn git_date_days_ago(days: u64) -> String {
    let t = SystemTime::now() - Duration::from_secs(days * 86400);
    format!("@{} +0000", t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs())
}

impl Fixture {
    /// A main checkout at `git/<name>` whose only commit is `days` old.
    fn main_checkout_committed_days_ago(&self, name: &str, days: u64) -> &Self {
        let p = self.path(&format!("git/{name}"));
        fs::create_dir_all(&p).unwrap();
        let p = p.to_str().unwrap().to_owned();
        let date = git_date_days_ago(days);
        let env = [("GIT_COMMITTER_DATE", date.as_str()), ("GIT_AUTHOR_DATE", date.as_str())];
        self.git(&["-C", &p, "init", "-q"]);
        self.git_env(&["-C", &p, "commit", "-q", "--allow-empty", "-m", "init"], &env);
        self
    }

    /// A detached linked worktree of `git/<main>` at `git/<name>`, its HEAD last moved
    /// `days` ago.
    fn worktree_moved_days_ago(&self, main: &str, name: &str, days: u64) -> &Self {
        let m = self.path(&format!("git/{main}"));
        let w = self.path(&format!("git/{name}"));
        let date = git_date_days_ago(days);
        self.git_env(&["-C", m.to_str().unwrap(), "worktree", "add", "-q", "--detach", w.to_str().unwrap()],
            &[("GIT_COMMITTER_DATE", date.as_str())]);
        self
    }

    fn rev_parse(&self, dir: &str, rev: &str) -> Option<String> {
        let out = Command::new("git").args(["-C", self.path(dir).to_str().unwrap(), "rev-parse", "--verify", "-q", rev])
            .output().expect("run git");
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }
}

/// An idle, clean, detached worktree: the case every keep rule below starts from.
fn idle_worktree() -> Fixture {
    let f = Fixture::new();
    f.main_checkout_committed_days_ago("repo", 30).worktree_moved_days_ago("repo", "repo-review", 10);
    f
}

#[test]
fn r27_worktrees_are_left_alone_by_default() {
    let f = idle_worktree();
    let run = f.run(&[], &[]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(f.exists("git/repo-review"));
}

#[test]
fn r27_idle_clean_worktree_is_removed() {
    let f = idle_worktree();
    let run = f.run(&[], &[WORKTREES_ON]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(!f.exists("git/repo-review"), "{}", run.stdout());
    assert!(f.exists("git/repo"));
}

#[test]
fn r27_worktree_just_checked_out_at_an_old_commit_is_kept() {
    // Idle means HEAD has not moved, not that the commit is old: a review worktree is
    // usually created today at a commit from days ago.
    let f = Fixture::new();
    f.main_checkout_committed_days_ago("repo", 30).worktree_moved_days_ago("repo", "repo-review", 0);
    let run = f.run(&[], &[WORKTREES_ON]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(f.exists("git/repo-review"), "{}", run.stdout());
}

#[test]
fn r27_worktree_idle_for_less_than_the_age_is_kept() {
    let f = Fixture::new();
    f.main_checkout_committed_days_ago("repo", 30).worktree_moved_days_ago("repo", "repo-review", 2);
    let run = f.run(&[], &[WORKTREES_ON]);
    assert!(f.exists("git/repo-review"), "{}", run.stdout());
    let run = f.run(&[], &[WORKTREES_ON, ("REAP_WORKTREE_AGE_DAYS", "1")]);
    assert!(!f.exists("git/repo-review"), "{}", run.stdout());
}

#[test]
fn r27_worktree_with_a_tracked_edit_is_kept() {
    let f = idle_worktree();
    let w = f.path("git/repo-review");
    f.write("git/repo-review/file", "v1");
    f.git_env(&["-C", w.to_str().unwrap(), "add", "file"], &[]);
    f.git_env(&["-C", w.to_str().unwrap(), "commit", "-q", "-m", "add"],
        &[("GIT_COMMITTER_DATE", git_date_days_ago(10).as_str())]);
    f.write("git/repo-review/file", "v2");
    let run = f.run(&[], &[WORKTREES_ON]);
    assert!(f.exists("git/repo-review/file"), "{}", run.stdout());
}

#[test]
fn r27_worktree_with_an_untracked_file_is_kept() {
    let f = idle_worktree();
    f.write("git/repo-review/notes.md", "only here");
    let run = f.run(&[], &[WORKTREES_ON]);
    assert!(f.exists("git/repo-review/notes.md"), "{}", run.stdout());
}

#[test]
fn r27_locked_worktree_is_kept() {
    let f = idle_worktree();
    f.git(&["-C", f.path("git/repo").to_str().unwrap(), "worktree", "lock", f.path("git/repo-review").to_str().unwrap()]);
    let run = f.run(&[], &[WORKTREES_ON]);
    assert!(f.exists("git/repo-review"), "{}", run.stdout());
}

#[test]
fn r27_worktree_a_process_is_working_in_is_kept() {
    let f = idle_worktree();
    fs::create_dir_all(f.path("git/repo-review/sub")).unwrap();
    let mut child = Command::new("sleep").arg("60").current_dir(f.path("git/repo-review/sub")).spawn().unwrap();
    let run = f.run(&[], &[WORKTREES_ON]);
    child.kill().ok();
    child.wait().ok();
    assert!(f.exists("git/repo-review"), "{}", run.stdout());
}

#[test]
fn r27_main_checkout_is_never_removed() {
    let f = Fixture::new();
    f.main_checkout_committed_days_ago("repo", 30);
    let run = f.run(&[], &[WORKTREES_ON, ("REAP_WORKTREE_AGE_DAYS", "1")]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(f.exists("git/repo/.git"));
}

#[test]
fn r27_detached_head_no_remote_has_is_archived_before_removal() {
    let f = idle_worktree();
    let head = f.rev_parse("git/repo-review", "HEAD").unwrap();
    let run = f.run(&[], &[WORKTREES_ON]);
    assert!(!f.exists("git/repo-review"), "{}", run.stdout());
    assert_eq!(f.rev_parse("git/repo", "refs/archive/worktrees/git__repo-review").as_deref(), Some(head.as_str()));
}

#[test]
fn r27_worktree_on_a_branch_keeps_its_branch_and_is_not_archived() {
    let f = Fixture::new();
    f.main_checkout_committed_days_ago("repo", 30);
    let date = git_date_days_ago(10);
    f.git_env(&["-C", f.path("git/repo").to_str().unwrap(), "worktree", "add", "-q", "-b", "feature",
        f.path("git/repo-feature").to_str().unwrap()], &[("GIT_COMMITTER_DATE", date.as_str())]);
    let run = f.run(&[], &[WORKTREES_ON]);
    assert!(!f.exists("git/repo-feature"), "{}", run.stdout());
    assert!(f.rev_parse("git/repo", "refs/heads/feature").is_some());
    assert!(f.rev_parse("git/repo", "refs/archive/worktrees/git__repo-feature").is_none());
}

#[test]
fn r27_dry_run_removes_and_archives_nothing() {
    let f = idle_worktree();
    let run = f.run(&["--dry-run"], &[WORKTREES_ON]);
    let run2 = f.run(&[], &[WORKTREES_ON, ("DRY_RUN", "1")]);
    for r in [&run, &run2] {
        assert_eq!(r.code(), 0, "{}", r.stdout());
        assert!(r.stdout().contains("would remove worktree"), "{}", r.stdout());
    }
    assert!(f.exists("git/repo-review"));
    assert!(f.rev_parse("git/repo", "refs/archive/worktrees/git__repo-review").is_none());
}

#[test]
fn r27_invalid_worktree_settings_stop_before_removing_anything() {
    for (var, bad) in [("REAP_WORKTREES", "yes"), ("REAP_WORKTREE_AGE_DAYS", "0"), ("REAP_WORKTREE_AGE_DAYS", "3d")] {
        let f = idle_worktree();
        let run = f.run(&[], &[WORKTREES_ON, (var, bad)]);
        assert_eq!(run.code(), 2, "{var}={bad}: {}", run.stdout());
        assert!(f.exists("git/repo-review"), "{var}={bad} removed it");
    }
}

#[test]
fn r27_worktree_whose_head_has_no_reflog_is_kept() {
    // Without a record of when HEAD moved, idleness is unknown: keep it, and still
    // finish the rest of the run.
    let f = idle_worktree();
    f.cargo_dir("tmp/job", "CACHEDIR.TAG").age("tmp", 10);
    fs::remove_file(f.path("git/repo/.git/worktrees/repo-review/logs/HEAD")).unwrap();
    let run = f.run(&[], &[WORKTREES_ON]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(f.exists("git/repo-review"), "{}", run.stdout());
    assert!(!f.exists("tmp/job"), "the build-dir pass still ran: {}", run.stdout());
}

// --- Docker build cache (REAP_DOCKER_BUILD_CACHE=1) --------------------------------

const DOCKER_ON: (&str, &str) = ("REAP_DOCKER_BUILD_CACHE", "1");

/// Fake `docker` and `colima` that record every call. They live in a dir of their
/// own, first on PATH: writing through `path_without`'s symlinks would overwrite the
/// real commands. Behavior is switched by files in that dir: `daemon-down`,
/// `prune-fails`, `colima-running`.
struct FakeDocker {
    dir: PathBuf,
    path: String,
}

impl FakeDocker {
    fn new(f: &Fixture) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = f.path("fakebin");
        fs::create_dir_all(&dir).unwrap();
        let d = dir.display();
        let docker = format!(r#"#!/bin/sh
echo "docker $*" >> "{d}/calls"
case "$1" in
  info) [ -e "{d}/daemon-down" ] && exit 1; exit 0 ;;
  builder) [ -e "{d}/prune-fails" ] && {{ echo "Error response from daemon" >&2; exit 1; }}
           printf 'ID\tRECLAIMABLE\tSIZE\nTotal:\t1.5GB\n'; exit 0 ;;
esac
exit 0
"#);
        let colima = format!(r#"#!/bin/sh
echo "colima $*" >> "{d}/calls"
case "$1" in
  status) [ -e "{d}/colima-running" ] || exit 1; exit 0 ;;
esac
exit 0
"#);
        for (name, body) in [("docker", docker), ("colima", colima)] {
            fs::write(dir.join(name), body).unwrap();
            fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
        FakeDocker { dir, path }
    }

    fn set(&self, flag: &str) -> &Self {
        fs::write(self.dir.join(flag), "").unwrap();
        self
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.dir.join("calls")).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    fn pruned(&self) -> Vec<String> {
        self.calls().into_iter().filter(|c| c.starts_with("docker builder prune")).collect()
    }

    fn trimmed(&self) -> bool {
        self.calls().iter().any(|c| c.starts_with("colima ssh") && c.contains("fstrim"))
    }
}

#[test]
fn r28_docker_build_cache_is_left_alone_by_default() {
    let f = Fixture::new();
    let d = FakeDocker::new(&f);
    let run = f.run(&[], &[("PATH", &d.path)]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert_eq!(d.calls(), Vec::<String>::new(), "docker or colima was called");
}

#[test]
fn r28_build_cache_unused_for_the_age_is_pruned() {
    let f = Fixture::new();
    let d = FakeDocker::new(&f);
    let run = f.run(&[], &[("PATH", &d.path), DOCKER_ON]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert_eq!(d.pruned(), vec!["docker builder prune --all --force --filter until=24h"]);
    assert!(run.stdout().contains("docker build cache: pruned 1.5GB (unused 24h+)"), "{}", run.stdout());
}

#[test]
fn r28_build_cache_age_is_configurable() {
    let f = Fixture::new();
    let d = FakeDocker::new(&f);
    let run = f.run(&[], &[("PATH", &d.path), DOCKER_ON, ("REAP_DOCKER_CACHE_AGE_HOURS", "6")]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert_eq!(d.pruned(), vec!["docker builder prune --all --force --filter until=6h"]);
}

#[test]
fn r28_unreachable_daemon_is_skipped_without_failing() {
    // Colima stopped or restarting is normal for an hourly job.
    let f = Fixture::new();
    let d = FakeDocker::new(&f);
    d.set("daemon-down").set("colima-running");
    let run = f.run(&[], &[("PATH", &d.path), DOCKER_ON]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(d.pruned().is_empty());
    assert!(!d.trimmed());
    assert!(run.stdout().contains("skip docker build cache: daemon not reachable"), "{}", run.stdout());
}

#[test]
fn r28_missing_docker_is_skipped_without_failing() {
    let f = Fixture::new();
    let path = path_without(&f, "docker", None);
    let run = f.run(&[], &[("PATH", &path), DOCKER_ON]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert!(run.stdout().contains("skip docker build cache: docker not found"), "{}", run.stdout());
}

#[test]
fn r28_failed_prune_is_reported_and_exits_nonzero_after_finishing() {
    let f = Fixture::new();
    f.cargo_dir("tmp/job", "CACHEDIR.TAG").age("tmp", 10);
    let d = FakeDocker::new(&f);
    d.set("prune-fails").set("colima-running");
    let run = f.run(&[], &[("PATH", &d.path), DOCKER_ON]);
    assert_eq!(run.code(), 1, "{}", run.stdout());
    assert!(run.stdout().contains("FAILED  docker build cache prune"), "{}", run.stdout());
    assert!(!f.exists("tmp/job"), "the build-dir pass still ran");
    assert!(!d.trimmed(), "trimmed after a failed prune");
}

#[test]
fn r28_colima_disk_is_trimmed_after_a_prune() {
    // Without fstrim the VM's disk image keeps its size and macOS gets nothing back.
    let f = Fixture::new();
    let d = FakeDocker::new(&f);
    d.set("colima-running");
    let run = f.run(&[], &[("PATH", &d.path), DOCKER_ON]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    let calls = d.calls();
    let prune = calls.iter().position(|c| c.starts_with("docker builder prune")).expect("pruned");
    let trim = calls.iter().position(|c| c.starts_with("colima ssh")).expect("trimmed");
    assert!(prune < trim, "{calls:?}");
    assert_eq!(calls[trim], "colima ssh -- sudo fstrim -a");
}

#[test]
fn r28_no_trim_without_a_running_colima() {
    let f = Fixture::new();
    let d = FakeDocker::new(&f);
    let run = f.run(&[], &[("PATH", &d.path), DOCKER_ON]);
    assert_eq!(run.code(), 0, "{}", run.stdout());
    assert_eq!(d.pruned().len(), 1);
    assert!(!d.trimmed());
}

#[test]
fn r28_dry_run_prunes_and_trims_nothing() {
    let f = Fixture::new();
    let d = FakeDocker::new(&f);
    d.set("colima-running");
    let run = f.run(&["--dry-run"], &[("PATH", &d.path), DOCKER_ON]);
    let run2 = f.run(&[], &[("PATH", &d.path), DOCKER_ON, ("DRY_RUN", "1")]);
    for r in [&run, &run2] {
        assert_eq!(r.code(), 0, "{}", r.stdout());
        assert!(r.stdout().contains("would prune docker build cache unused 24h+"), "{}", r.stdout());
    }
    assert!(d.pruned().is_empty());
    assert!(!d.trimmed());
}

#[test]
fn r28_invalid_docker_settings_stop_before_deleting_anything() {
    for (var, bad) in [("REAP_DOCKER_BUILD_CACHE", "yes"), ("REAP_DOCKER_CACHE_AGE_HOURS", "0"),
                       ("REAP_DOCKER_CACHE_AGE_HOURS", "24h")] {
        let f = Fixture::new();
        f.cargo_dir("tmp/job", "CACHEDIR.TAG").age("tmp", 10);
        let d = FakeDocker::new(&f);
        let run = f.run(&[], &[("PATH", &d.path), DOCKER_ON, (var, bad)]);
        assert_eq!(run.code(), 2, "{var}={bad}: {}", run.stdout());
        assert!(f.exists("tmp/job"), "{var}={bad} deleted");
        assert!(d.pruned().is_empty(), "{var}={bad} pruned");
    }
}
