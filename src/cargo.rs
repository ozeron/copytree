//! Cargo's build directory, which Cargo 1.91+ can keep outside `target`.
//!
//! With `build.build-dir = "<cache>/{workspace-path-hash}"`, compiled
//! dependencies live in one directory per workspace path, outside the
//! checkout, so seeding `target` alone leaves a new workspace with a cold
//! build. The seed step clones main's build directory to the one the
//! workspace resolves to, under a [`Hold`] on Cargo's locks, and `rm` deletes
//! it again only when that clone created it and no other worktree resolves to
//! it. A shared build directory (the same path for every workspace) is left
//! alone: Cargo already reuses it.

use crate::clone;
use std::collections::BTreeSet;
use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

/// Per-profile build locks. Cargo 1.99 holds `.cargo-build-lock` in the build
/// directory and `.cargo-artifact-lock` in `target`; older Cargo, `.cargo-lock`.
const LOCK_NAMES: [&str; 3] = [".cargo-build-lock", ".cargo-artifact-lock", ".cargo-lock"];

/// The build directory of the Cargo workspace at `root`, when it lies outside
/// the workspace. `None` for a non-Cargo repo, a build directory inside it
/// (the default, `target`, which the ordinary seed step already clones), or
/// any failure, including a pinned toolchain that is not installed.
pub fn external_build_dir(root: &Path) -> Option<PathBuf> {
    if !root.join("Cargo.toml").is_file() {
        return None;
    }
    let out = Command::new("cargo")
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .env("RUSTUP_AUTO_INSTALL", "0")
        .current_dir(root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let meta: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let build = PathBuf::from(meta.get("build_directory")?.as_str()?);
    let workspace = Path::new(meta.get("workspace_root")?.as_str()?);
    (!build.starts_with(workspace)).then_some(build)
}

/// [`external_build_dir`] for each root, run in parallel.
pub fn external_build_dirs(roots: &[&Path]) -> Vec<Option<PathBuf>> {
    std::thread::scope(|s| {
        let runs: Vec<_> = roots
            .iter()
            .map(|root| s.spawn(move || external_build_dir(root)))
            .collect();
        runs.into_iter().map(|r| r.join().ok().flatten()).collect()
    })
}

/// Cargo build output in main, held while it is cloned into a workspace:
/// shared locks on every profile, and the profiles there were when taken.
pub(crate) struct Hold {
    _locks: Vec<File>,
    build: PathBuf,
    checkout: Option<SystemTime>,
    profiles: Vec<PathBuf>,
}

impl Hold {
    /// `Err` with the reason to skip when a build holds a lock, or the output
    /// can't be cloned for the workspace at `ws` (see [`Hold::check_output`]).
    /// A directory without Cargo output passes with no locks.
    pub(crate) fn take(build: &Path, ws: &Path) -> Result<Hold, String> {
        let profiles = profile_dirs(build);
        let locks = lock_profiles(&profiles, false)
            .ok_or_else(|| "a build in main holds the build lock".to_string())?;
        let hold = Hold {
            _locks: locks,
            build: build.to_path_buf(),
            checkout: checkout_time(ws),
            profiles,
        };
        hold.check_output()?;
        Ok(hold)
    }

    /// Run again once the clone is done, before it is used. A new profile
    /// means a build ran there unlocked.
    pub(crate) fn check(&self) -> Result<(), String> {
        if profile_dirs(&self.build) != self.profiles {
            return Err("a build in main started during the clone".into());
        }
        self.check_output()
    }

    /// Fingerprints written since the workspace was checked out would mark
    /// main's code fresh for its older sources, since Cargo judges freshness
    /// by mtime. A profile with `deps` but no `.fingerprint` is a layout this
    /// check does not understand.
    fn check_output(&self) -> Result<(), String> {
        if self
            .profiles
            .iter()
            .any(|p| p.join("deps").is_dir() && !p.join(".fingerprint").is_dir())
        {
            return Err("unrecognized Cargo build layout".into());
        }
        if let Some(checkout) = self.checkout
            && self
                .profiles
                .iter()
                .any(|p| touched_since(&p.join(".fingerprint"), checkout))
        {
            return Err(
                "main built after this checkout; its fingerprints would hide the workspace's changes"
                    .into(),
            );
        }
        Ok(())
    }
}

/// When `ws` was checked out: `git worktree add` writes `.git` first and every
/// tracked file after it, so the older of `.git` and `Cargo.toml`.
fn checkout_time(ws: &Path) -> Option<SystemTime> {
    [".git", "Cargo.toml"]
        .iter()
        .filter_map(|f| ws.join(f).symlink_metadata().ok()?.modified().ok())
        .min()
}

/// Whether `path`, or anything under it, was modified at or after `t`.
fn touched_since(path: &Path, t: SystemTime) -> bool {
    let Ok(meta) = path.symlink_metadata() else {
        return false;
    };
    meta.modified().is_ok_and(|m| m >= t)
        || (meta.is_dir() && entries(path).any(|e| touched_since(&e.path(), t)))
}

/// Deletes a build directory that seeding created, unless one of `worktrees`
/// (main among them) resolves to it or a build holds its lock. It is moved
/// aside under an exclusive lock, then deleted, in the background unless `wait`.
pub fn remove_build_dir(build: &Path, worktrees: &[&Path], wait: bool, log: &mut dyn FnMut(&str)) {
    if !build.is_dir() {
        return;
    }
    let in_use = external_build_dirs(worktrees)
        .iter()
        .flatten()
        .any(|b| clone::same_path(b, build));
    let why = if in_use {
        "another worktree uses it".to_string()
    } else if let Some(_locks) = lock_profiles(&profile_dirs(build), true) {
        match clone::delete_aside(build, wait) {
            Ok(()) => {
                log(&format!("removing cargo build-dir {}", build.display()));
                return;
            }
            Err(e) => e.to_string(),
        }
    } else {
        "a build holds its lock".to_string()
    };
    log(&format!(
        "keeping cargo build-dir {} ({why})",
        build.display()
    ));
}

/// Locks on every profile's build locks: shared to clone, exclusive to delete.
/// Cargo holds one exclusively while it builds. `None` when one is taken. A
/// volume without file locks passes anyway.
fn lock_profiles(profiles: &[PathBuf], exclusive: bool) -> Option<Vec<File>> {
    let mut locks = Vec::new();
    for file in profiles.iter().flat_map(|dir| lock_files(dir)) {
        let taken = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match taken {
            Ok(()) => locks.push(file),
            Err(TryLockError::WouldBlock) => return None,
            Err(TryLockError::Error(_)) => {}
        }
    }
    Some(locks)
}

/// Every lock name a Cargo version may use, created when missing so that a
/// build by another version contends too, plus any other `.cargo*lock`.
fn lock_files(dir: &Path) -> Vec<File> {
    let names: BTreeSet<String> = LOCK_NAMES
        .iter()
        .map(|n| n.to_string())
        .chain(entries(dir).map(|e| e.file_name().to_string_lossy().into_owned()))
        .filter(|n| is_lock_name(n))
        .collect();
    names
        .iter()
        .filter_map(|n| {
            let path = dir.join(n);
            fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .or_else(|_| File::open(&path))
                .ok()
        })
        .collect()
}

fn is_lock_name(name: &str) -> bool {
    name.starts_with(".cargo") && name.ends_with("lock")
}

/// Cargo profiles under `build`, sorted: `<build>/<profile>` and
/// `<build>/<target-triple>/<profile>` holding a `.fingerprint` or a lock.
fn profile_dirs(build: &Path) -> Vec<PathBuf> {
    fn subdirs(dir: &Path) -> impl Iterator<Item = PathBuf> + use<> {
        entries(dir)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path())
    }
    let mut dirs: Vec<PathBuf> = subdirs(build)
        .flat_map(|d| subdirs(&d).chain([d]))
        .filter(|d| {
            d.join(".fingerprint").is_dir()
                || entries(d).any(|e| is_lock_name(&e.file_name().to_string_lossy()))
        })
        .collect();
    dirs.sort();
    dirs
}

fn entries(dir: &Path) -> impl Iterator<Item = fs::DirEntry> + use<> {
    fs::read_dir(dir).into_iter().flatten().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn locks(build: &Path, exclusive: bool) -> Option<Vec<File>> {
        lock_profiles(&profile_dirs(build), exclusive)
    }

    fn set_mtime(path: &Path, t: SystemTime) {
        File::open(path).unwrap().set_modified(t).unwrap();
    }

    #[test]
    fn a_running_build_blocks_under_any_lock_name() {
        let d = crate::test_dir("cargo-lock");
        fs::create_dir_all(d.join("debug")).unwrap();
        fs::create_dir_all(d.join("aarch64-apple-darwin/release")).unwrap();
        fs::write(d.join("debug/.cargo-lock"), "").unwrap();
        fs::write(
            d.join("aarch64-apple-darwin/release/.cargo-future-lock"),
            "",
        )
        .unwrap();
        // The first lock creates every missing name, so a build by another
        // Cargo version contends on the files it uses too.
        drop(locks(&d, false));
        for profile in ["debug", "aarch64-apple-darwin/release"] {
            for name in LOCK_NAMES {
                let build = File::open(d.join(profile).join(name)).unwrap();
                build.lock().unwrap();
                assert!(
                    locks(&d, false).is_none(),
                    "{profile}/{name} must block a clone"
                );
                assert!(locks(&d, true).is_none(), "{profile}/{name} must block rm");
                build.unlock().unwrap();
            }
        }
        let future = File::open(d.join("aarch64-apple-darwin/release/.cargo-future-lock")).unwrap();
        future.lock().unwrap();
        assert!(
            locks(&d, false).is_none(),
            "an unknown .cargo*lock must block"
        );
        future.unlock().unwrap();

        let cloning = locks(&d, false).unwrap();
        assert!(locks(&d, true).is_none(), "a clone must block rm");
        drop(cloning);
        assert!(locks(&d, true).is_some());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn leaves_non_cargo_caches_alone() {
        let d = crate::test_dir("cargo-plain");
        fs::create_dir_all(d.join("cache/deps")).unwrap();
        let ws = crate::test_dir("cargo-plain-ws");
        assert!(Hold::take(&d, &ws).is_ok());
        assert!(
            !d.join("cache/.cargo-lock").exists(),
            "no lock files outside Cargo output"
        );
        fs::remove_dir_all(&d).unwrap();
        fs::remove_dir_all(&ws).unwrap();
    }

    #[test]
    fn skips_fingerprints_newer_than_the_checkout() {
        let d = crate::test_dir("cargo-race");
        let (build, ws) = (d.join("build"), d.join("ws"));
        let unit = build.join("debug/.fingerprint/app-1234");
        fs::create_dir_all(&unit).unwrap();
        fs::create_dir_all(&ws).unwrap();
        fs::write(unit.join("bin-app"), "").unwrap();
        fs::write(ws.join(".git"), "").unwrap();
        fs::write(ws.join("Cargo.toml"), "").unwrap();
        let checkout = SystemTime::now() - Duration::from_secs(60);
        set_mtime(&ws.join(".git"), checkout);
        set_mtime(&ws.join("Cargo.toml"), checkout + Duration::from_secs(5));
        let fingerprints = [
            &build.join("debug/.fingerprint"),
            &unit,
            &unit.join("bin-app"),
        ];

        for path in fingerprints {
            set_mtime(path, checkout - Duration::from_secs(10));
        }
        assert!(
            Hold::take(&build, &ws).is_ok(),
            "a build before checkout is cloned"
        );

        // Written after `.git` but before `Cargo.toml`: still after the checkout began.
        set_mtime(&unit.join("bin-app"), checkout + Duration::from_secs(2));
        let why = Hold::take(&build, &ws).err().unwrap();
        assert!(why.contains("after this checkout"), "{why}");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_build_during_the_clone_is_caught_by_the_recheck() {
        let d = crate::test_dir("cargo-recheck");
        let (build, ws) = (d.join("build"), d.join("ws"));
        fs::create_dir_all(build.join("debug/.fingerprint")).unwrap();
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join(".git"), "").unwrap();
        set_mtime(
            &build.join("debug/.fingerprint"),
            SystemTime::now() - Duration::from_secs(60),
        );

        let hold = Hold::take(&build, &ws).unwrap();
        fs::create_dir_all(build.join("release")).unwrap();
        fs::write(build.join("release/.cargo-lock"), "").unwrap();
        let why = hold.check().unwrap_err();
        assert!(why.contains("during the clone"), "{why}");
        drop(hold);

        let hold = Hold::take(&build, &ws).unwrap();
        fs::create_dir_all(build.join("debug/.fingerprint/app-1")).unwrap();
        let why = hold.check().unwrap_err();
        assert!(why.contains("after this checkout"), "{why}");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_unknown_layout_is_not_cloned() {
        let d = crate::test_dir("cargo-layout");
        fs::create_dir_all(d.join("debug/deps")).unwrap();
        fs::write(d.join("debug/.cargo-build-lock"), "").unwrap();
        let why = Hold::take(&d, &d).err().unwrap();
        assert!(why.contains("unrecognized"), "{why}");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn removes_only_an_unlocked_build_dir() {
        let d = crate::test_dir("cargo-rm");
        let build = d.join("ws-build");
        fs::create_dir_all(build.join("debug")).unwrap();
        fs::write(build.join("debug/.cargo-lock"), "").unwrap();

        let running = File::open(build.join("debug/.cargo-lock")).unwrap();
        running.lock_shared().unwrap();
        remove_build_dir(&build, &[], true, &mut |_| {});
        assert!(build.is_dir(), "a locked build-dir is kept");
        drop(running);

        remove_build_dir(&build, &[], true, &mut |_| {});
        assert!(!build.exists());
        assert_eq!(fs::read_dir(&d).unwrap().count(), 0, "no trash left behind");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn non_cargo_repo_has_no_build_dir() {
        assert!(external_build_dir(&std::env::temp_dir()).is_none());
    }
}
