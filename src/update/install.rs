//! Putting a newer release in place of the running binary (ADR-089).
//!
//! The same steps `install.sh` takes, in the same order and with the same
//! programs, so an update from inside the editor is the install line run again
//! and not a second installer with ideas of its own: download the tarball and
//! its `.sha256` with `curl` or `wget`, check one against the other, unpack it
//! with `tar`, and rename the new binary over the old one.
//!
//! Two things differ, both because the editor knows more than the script does.
//! The build to download is the one this binary was compiled as, not whatever
//! `uname` says — an Intel build running under Rosetta stays an Intel build,
//! which is what the user installed. And the destination is the file that is
//! running, wherever it is, rather than `~/.local/bin`: an update that put a
//! second copy somewhere else would leave the one on `PATH` exactly as old.
//!
//! The new binary is run with `--version` before it replaces anything. A
//! download that checks out against its own checksum can still be the wrong
//! architecture or a build that does not start, and finding that out after the
//! rename leaves the user with no editor at all.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::thread;

use super::{detect_fetcher, run, Fetcher, Version, TIMEOUT_SECS};
use crate::event::AppEvent;

/// Where release assets are downloaded from; the tag and the file name follow.
const DOWNLOAD_URL: &str = "https://github.com/korkholeh/ferroedit/releases/download";

/// A tarball is a few megabytes, so the check's ten seconds is not enough on a
/// slow line. Still bounded: a download that never finishes would hold the
/// "installing" state, and with it the menu entry, for the rest of the session.
const DOWNLOAD_TIMEOUT_SECS: &str = "300";

/// What an install found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    /// The new binary is in place. The running editor is still the old one
    /// until it is started again — nothing here can change that.
    Installed { version: String, path: PathBuf },
    /// Nothing was replaced. The string is the reason, worded for the status
    /// bar or a dialog.
    Failed(String),
}

/// The release target this binary was built as, in the names `release.yml`
/// publishes, or `None` for a build there is no release of.
///
/// Linux maps to the musl build whatever this one was linked against: the
/// release binaries are static, so they run wherever a glibc build of the
/// same architecture did (ADR-003).
pub fn release_target() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("aarch64-apple-darwin")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("x86_64-apple-darwin")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("aarch64-unknown-linux-musl")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("x86_64-unknown-linux-musl")
    } else {
        None
    }
}

/// The tarball's name for a target, as `release.yml` writes it.
pub fn asset_name(target: &str) -> String {
    format!("ferroedit-{target}.tar.gz")
}

/// Downloads and installs `version` on a thread of its own, and answers on the
/// main loop's channel — the same shape as the check (ADR-065).
pub fn spawn(events: Sender<AppEvent>, version: String) {
    let started = thread::Builder::new()
        .name("update-install".into())
        .spawn(move || {
            let outcome = install(&version);
            log::info!("update install finished: {outcome:?}");
            let _ = events.send(AppEvent::UpdateInstalled(outcome));
        });
    if let Err(err) = started {
        log::warn!("could not start the update install: {err}");
    }
}

fn install(version: &str) -> InstallOutcome {
    match try_install(version) {
        Ok(path) => InstallOutcome::Installed {
            version: version.to_string(),
            path,
        },
        Err(reason) => InstallOutcome::Failed(reason),
    }
}

fn try_install(version: &str) -> Result<PathBuf, String> {
    let version = Version::parse(version)
        .ok_or_else(|| format!("{version:?} is not a version"))?
        .to_string();
    let exe = current_binary()?;
    install_over(&version, &exe)?;
    Ok(exe)
}

/// The install proper, with the destination passed in so a test can point it
/// somewhere other than the test binary.
fn install_over(version: &str, exe: &Path) -> Result<(), String> {
    let target = release_target()
        .ok_or("there is no FerroEdit release for this platform; build from source instead")?;
    let dir = exe
        .parent()
        .ok_or_else(|| format!("{} has no directory", exe.display()))?;
    // Asked before downloading anything: a directory that cannot be written is
    // the commonest way this fails (`/usr/local/bin` without sudo), and it is
    // not worth megabytes to find out.
    ensure_writable(dir)?;

    let fetcher = detect_fetcher().ok_or("neither curl nor wget is installed")?;
    let work = WorkDir::new()?;
    let asset = asset_name(target);
    let url = format!("{DOWNLOAD_URL}/v{version}/{asset}");
    let tarball = work.path().join(&asset);
    let sums = work.path().join(format!("{asset}.sha256"));
    download(&fetcher, &url, &tarball)?;
    download(&fetcher, &format!("{url}.sha256"), &sums)?;
    verify(&tarball, &sums)?;

    unpack(&tarball, work.path())?;
    let fresh = work.path().join("ferroedit");
    if !fresh.is_file() {
        return Err(format!("{asset} did not contain a ferroedit binary"));
    }
    check_runs(&fresh, version)?;
    place(&fresh, exe)
}

/// The file that is running, with symlinks followed: replacing a link in
/// `~/.local/bin` would leave the binary it pointed at exactly as old, and
/// break whatever else pointed at it.
fn current_binary() -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|err| format!("could not find the running binary: {err}"))?;
    fs::canonicalize(&exe).map_err(|err| format!("could not resolve {}: {err}", exe.display()))
}

/// Whether a new file can be made in `dir`, which is what a rename needs — the
/// binary's own permissions do not matter, the directory's do.
fn ensure_writable(dir: &Path) -> Result<(), String> {
    let probe = dir.join(format!(".ferroedit.probe.{}", std::process::id()));
    match fs::File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(_) => Err(format!(
            "{} is not writable; re-run the install script with --dir, or with sudo",
            dir.display()
        )),
    }
}

fn download(fetcher: &Fetcher, url: &str, dest: &Path) -> Result<(), String> {
    let dest = dest.to_string_lossy();
    let args: Vec<&str> = match fetcher {
        Fetcher::Curl => vec![
            "-fsSL",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--max-time",
            DOWNLOAD_TIMEOUT_SECS,
            "-o",
            &dest,
            url,
        ],
        Fetcher::Wget => vec![
            "-q",
            "--timeout",
            TIMEOUT_SECS,
            "--tries",
            "1",
            "-O",
            &dest,
            url,
        ],
    };
    let program = match fetcher {
        Fetcher::Curl => "curl",
        Fetcher::Wget => "wget",
    };
    run(program, &args)
        .map(drop)
        .map_err(|reason| format!("could not download {url}: {reason}"))
}

/// The hash out of a `.sha256` file: `<hash>  <filename>`, or the hash alone.
fn published_hash(text: &str) -> Option<String> {
    let hash = text.split_whitespace().next()?.to_ascii_lowercase();
    (hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit())).then_some(hash)
}

/// The tarball's hash, by whichever of `sha256sum` and `shasum` the machine has.
///
/// No unverified fallback, unlike the script's `FERROEDIT_NO_VERIFY`: that is
/// for a person at a shell who can read the warning, and an editor replacing
/// itself in the background has nobody to read it.
fn sha256_of(file: &Path) -> Result<String, String> {
    let file = file.to_string_lossy();
    let attempts: [(&str, &[&str]); 2] = [("sha256sum", &[]), ("shasum", &["-a", "256"])];
    for (program, flags) in attempts {
        let mut args = flags.to_vec();
        args.push(&file);
        let Ok(output) = Command::new(program)
            .args(&args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            continue;
        };
        if output.status.success() {
            return published_hash(&String::from_utf8_lossy(&output.stdout))
                .ok_or_else(|| format!("{program} gave no hash"));
        }
    }
    Err("no sha256sum or shasum to check the download with".into())
}

fn verify(tarball: &Path, sums: &Path) -> Result<(), String> {
    let text = fs::read_to_string(sums)
        .map_err(|err| format!("could not read the published checksum: {err}"))?;
    let want = published_hash(&text).ok_or("the published checksum is not a SHA-256 hash")?;
    let got = sha256_of(tarball)?;
    if got == want {
        Ok(())
    } else {
        Err("the download does not match its checksum; nothing was installed".into())
    }
}

fn unpack(tarball: &Path, into: &Path) -> Result<(), String> {
    let output = Command::new("tar")
        .arg("-xzf")
        .arg(tarball)
        .arg("-C")
        .arg(into)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("could not run tar: {err}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "could not unpack the download: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// Runs the new binary once and checks it calls itself `version`.
fn check_runs(binary: &Path, version: &str) -> Result<(), String> {
    make_executable(binary)?;
    let output = Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|err| format!("the downloaded binary does not run: {err}"))?;
    let said = String::from_utf8_lossy(&output.stdout);
    if output.status.success() && said.split_whitespace().any(|word| word == version) {
        Ok(())
    } else {
        Err(format!(
            "the downloaded binary is not FerroEdit {version} (it said {:?})",
            said.trim()
        ))
    }
}

#[cfg(unix)]
fn make_executable(file: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(file, fs::Permissions::from_mode(0o755))
        .map_err(|err| format!("could not make {} executable: {err}", file.display()))
}

#[cfg(not(unix))]
fn make_executable(_file: &Path) -> Result<(), String> {
    Ok(())
}

/// Copies `fresh` beside `dest` and renames it over it.
///
/// The rename is the whole point, as in `install.sh`: it is atomic and unlinks
/// the old inode rather than writing into it, so the editor that is running
/// keeps running from the file it was started from, and an interrupted copy
/// never leaves a truncated `ferroedit` on `PATH`.
fn place(fresh: &Path, dest: &Path) -> Result<(), String> {
    let dir = dest
        .parent()
        .ok_or_else(|| format!("{} has no directory", dest.display()))?;
    let staged = dir.join(format!(".ferroedit.update.{}", std::process::id()));
    let result = fs::copy(fresh, &staged)
        .map_err(|err| format!("could not write to {}: {err}", dir.display()))
        .and_then(|_| make_executable(&staged))
        .and_then(|()| {
            fs::rename(&staged, dest)
                .map_err(|err| format!("could not replace {}: {err}", dest.display()))
        });
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result
}

/// A scratch directory that is removed however the install ends.
struct WorkDir(PathBuf);

impl WorkDir {
    fn new() -> Result<Self, String> {
        let path = std::env::temp_dir().join(format!("ferroedit-update.{}", std::process::id()));
        // A leftover from an install this process started and abandoned.
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)
            .map_err(|err| format!("could not make a temporary directory: {err}"))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The four names are exactly the four `release.yml` builds; a fifth here
    /// would be a download that 404s.
    #[test]
    fn this_build_maps_to_a_published_target() {
        let published = [
            "x86_64-unknown-linux-musl",
            "aarch64-unknown-linux-musl",
            "aarch64-apple-darwin",
            "x86_64-apple-darwin",
        ];
        if let Some(target) = release_target() {
            assert!(published.contains(&target), "{target}");
        }
        assert_eq!(
            asset_name("aarch64-apple-darwin"),
            "ferroedit-aarch64-apple-darwin.tar.gz"
        );
    }

    #[test]
    fn the_published_checksum_is_the_first_word_of_its_file() {
        let hash = "a".repeat(64);
        assert_eq!(
            published_hash(&format!("{hash}  ferroedit-x.tar.gz\n")),
            Some(hash.clone())
        );
        assert_eq!(published_hash(&hash.to_uppercase()), Some(hash));
        assert_eq!(published_hash(""), None);
        assert_eq!(published_hash("not-a-hash  file"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_matching_checksum_verifies_and_a_wrong_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("t.tar.gz");
        fs::write(&file, b"abc").unwrap();
        // SHA-256 of "abc".
        let good = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let sums = dir.path().join("t.sha256");
        fs::write(&sums, format!("{good}  t.tar.gz\n")).unwrap();
        if sha256_of(&file).is_err() {
            return; // no hashing tool on this machine
        }
        assert_eq!(verify(&file, &sums), Ok(()));

        fs::write(&sums, format!("{}  t.tar.gz\n", "0".repeat(64))).unwrap();
        assert!(verify(&file, &sums).is_err());
    }

    /// The rename leaves one file at the destination, executable, with the new
    /// contents — and no staging file beside it.
    #[cfg(unix)]
    #[test]
    fn placing_replaces_the_destination_and_leaves_nothing_behind() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh");
        let dest = dir.path().join("bin").join("ferroedit");
        fs::create_dir(dest.parent().unwrap()).unwrap();
        fs::write(&fresh, b"new").unwrap();
        fs::write(&dest, b"old").unwrap();

        place(&fresh, &dest).unwrap();

        assert_eq!(fs::read(&dest).unwrap(), b"new");
        let mode = fs::metadata(&dest).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        let left: Vec<_> = fs::read_dir(dest.parent().unwrap()).unwrap().collect();
        assert_eq!(left.len(), 1, "a staging file was left behind");
    }

    /// A download that does not run, or runs and names another version, must
    /// not replace a binary that works.
    #[cfg(unix)]
    #[test]
    fn a_binary_is_only_accepted_when_it_names_the_version_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("ferroedit");
        fs::write(&fake, "#!/bin/sh\necho ferroedit 9.9.9\n").unwrap();
        assert_eq!(check_runs(&fake, "9.9.9"), Ok(()));
        assert!(check_runs(&fake, "9.9.10").is_err());

        fs::write(&fake, "#!/bin/sh\nexit 1\n").unwrap();
        assert!(check_runs(&fake, "9.9.9").is_err());
    }

    #[test]
    fn a_directory_that_cannot_be_written_is_refused_before_any_download() {
        let missing = Path::new("/nonexistent/ferroedit/bin");
        let reason = ensure_writable(missing).unwrap_err();
        assert!(reason.contains("not writable"), "{reason}");
    }

    /// The whole path against a real release: download, checksum, unpack, run,
    /// rename. Ignored by default because it needs the network; run it with
    /// `cargo test -- --ignored a_published_release`.
    #[test]
    #[ignore]
    fn a_published_release_installs_over_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("ferroedit");
        fs::write(&dest, b"old").unwrap();
        install_over("0.1.11", &dest).unwrap();
        check_runs(&dest, "0.1.11").unwrap();
    }

    #[test]
    fn an_install_of_something_that_is_not_a_version_fails_at_once() {
        assert!(matches!(install("nightly"), InstallOutcome::Failed(_)));
    }
}
