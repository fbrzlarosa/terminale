//! Self-update from GitHub releases — safe and non-destructive.
//!
//! Safety model (the whole reason this module is careful):
//! - The running process is NEVER killed. We replace the on-disk binary
//!   atomically — `self_replace` handles the Windows running-exe rename dance
//!   and the Unix unlink-and-replace — so the live session keeps running and
//!   the new version applies only on the next launch. No tabs, scrollback or
//!   PTYs are ever lost, and we never force a restart.
//! - Downloads go over HTTPS from the official GitHub release only.
//! - The downloaded archive's SHA-256 is verified against the published
//!   `<asset>.sha256` sidecar before anything touches the installed binary; a
//!   mismatch aborts the update. (Full tamper protection would need
//!   code-signing, which this project does not do yet; the checksum guards
//!   against corrupted or truncated downloads.)
//!
//! All functions here are blocking and do real network I/O, so callers run them
//! off the UI thread (a background `std::thread`) and report back via the event
//! loop — never inline in `about_to_wait`.

use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};
#[cfg(target_os = "macos")]
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};

const OWNER: &str = "fbrzlarosa";
const REPO: &str = "terminale";

/// The semver this binary was built as.
#[must_use]
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Fetch the latest published release version (semver, no leading `v`).
pub fn latest_version() -> Result<String> {
    let releases = self_update::backends::github::ReleaseList::configure()
        .repo_owner(OWNER)
        .repo_name(REPO)
        .build()?
        .fetch()?;
    let latest = releases.latest().context("no releases found")?;
    Ok(latest.version().to_owned())
}

/// `Some(new_version)` if a newer release than the running binary exists,
/// `None` if we're already up to date.
pub fn check_for_update() -> Result<Option<String>> {
    let latest = latest_version()?;
    if self_update::version::bump_is_greater(current_version(), &latest)? {
        Ok(Some(latest))
    } else {
        Ok(None)
    }
}

/// What an update attempt actually did. Callers turn this into user-facing
/// copy — the three success shapes need very different follow-up actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// Already running the latest published version.
    UpToDate,
    /// The new binary was verified and swapped on disk; it applies on the
    /// next launch. The running session is untouched.
    Staged(String),
    /// A newer version exists but this is a legacy system-wide Windows
    /// install (non-writable, typically the pre-0.1.27 MSI under
    /// `Program Files`). The modern MSI is per-user and REFUSES to upgrade
    /// it, so launching it would only show a blocked installer. The fix is
    /// the one-time migration — `migrate_to_user_install` (Windows-only, so
    /// no intra-doc link: the item is absent from other targets' docs),
    /// surfaced as "Switch to self-updating install" in Settings → About —
    /// which updates AND migrates in a single step.
    SwitchRequired(String),
    /// A newer version exists but applying it needs an action this process
    /// can't take silently (e.g. a macOS `.app` in a directory this user
    /// can't write). Nothing was launched; the caller should point the user
    /// at the manual path. Only constructed on macOS (the non-interactive
    /// bundle-swap guard) — matched everywhere, hence the cfg'd allow.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    InstallerRequired(String),
}

/// Download the latest release for this target, verify its SHA-256, and apply
/// it. Two strategies:
///
/// * **Writable install** (zip/tarball/portable/dev): extract the binary and
///   atomically replace the on-disk image — `self_replace` handles the
///   Windows running-exe rename dance — returning [`UpdateOutcome::Staged`].
///   The running process is untouched; the new version applies on the next
///   launch.
/// * **Non-writable install** (MSI under `Program Files`): in-place
///   replacement is impossible without elevation, and silently rewriting a
///   Windows-Installer-managed tree would desync the MSI database anyway.
///   [`UpdateOutcome::SwitchRequired`] is returned: the modern per-user MSI
///   refuses to upgrade a legacy tree, so the only path is the one-time
///   migration (`migrate_to_user_install`), which the caller surfaces.
pub fn download_and_apply(interactive: bool) -> Result<UpdateOutcome> {
    let releases = self_update::backends::github::ReleaseList::configure()
        .repo_owner(OWNER)
        .repo_name(REPO)
        .build()?
        .fetch()?;
    let latest = releases.latest().context("no releases found")?;
    if !self_update::version::bump_is_greater(current_version(), latest.version())? {
        return Ok(UpdateOutcome::UpToDate);
    }

    // macOS: when we're running from a `.app` bundle, update by swapping the
    // WHOLE bundle, not the inner binary. Replacing just the Mach-O would
    // invalidate the bundle's (ad-hoc) code signature and Gatekeeper would
    // reject the app as "damaged". This path is taken before the generic
    // writable-dir check below because the inner `Contents/MacOS` dir is itself
    // writable, which would otherwise route us into the wrong (binary-swap)
    // strategy.
    #[cfg(target_os = "macos")]
    {
        if let Some(bundle) = macos_app_bundle_path() {
            return apply_macos_bundle_swap(latest, &bundle, interactive);
        }
    }

    if !install_dir_is_writable() {
        return apply_via_installer(latest, interactive);
    }

    let target = self_update::get_target();
    // cargo-dist asset names are lowercase, so a plain case-sensitive suffix
    // check is correct here.
    #[allow(clippy::case_sensitive_file_extension_comparisons)]
    let asset = latest
        .assets()
        .iter()
        .find(|a| {
            a.name().contains(target)
                && (a.name().ends_with(".tar.gz") || a.name().ends_with(".zip"))
        })
        .ok_or_else(|| anyhow!("no release asset matching target {target}"))?;

    let tmp = tempfile::tempdir().context("create temp dir for download")?;
    let archive = tmp.path().join(asset.name());
    download_and_verify(latest.version(), asset.name(), latest.assets(), &archive)?;

    // Extract the binary and atomically replace ourselves on disk.
    let bin = if cfg!(windows) {
        "terminale.exe"
    } else {
        "terminale"
    };
    let out = tmp.path().join("extracted");
    std::fs::create_dir_all(&out)?;

    let candidates = archive_bin_candidates(asset.name(), bin);

    // Whichever candidate matches, the file lands at `out.join(candidate)`:
    // both the tar (`unpack_in`) and zip backends preserve the entry's full
    // path relative to the output dir.
    let mut extracted: Option<std::path::PathBuf> = None;
    let mut last_err = None;
    for cand in &candidates {
        match self_update::Extract::from_source(&archive).extract_file(&out, cand) {
            Ok(()) => {
                extracted = Some(out.join(cand));
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let extracted = extracted.ok_or_else(|| {
        let tried = candidates.join(", ");
        match last_err {
            Some(e) => anyhow!("extract {bin} from {} (tried: {tried}): {e}", asset.name()),
            None => anyhow!("extract {bin} from {} (tried: {tried})", asset.name()),
        }
    })?;
    if running_binary_is_gone() {
        bail!(
            "the binary this session is running was deleted from disk and nothing took its \
             place, so there is no installed copy to update. Relaunch terminale and try again."
        );
    }
    place_new_binary(&extracted)?;

    Ok(UpdateOutcome::Staged(latest.version().to_owned()))
}

/// Candidate archive-internal paths for the binary, in priority order.
///
/// cargo-dist's layout is not uniform: the unix `.tar.gz` nests the binary
/// under a top-level directory named after the archive stem
/// (`terminale-x86_64-apple-darwin/terminale`), while the Windows `.zip` keeps
/// it flat at the root (`terminale.exe`). `self_update`'s `extract_file`
/// matches the entry path *exactly*, so we try the nested path first and fall
/// back to the bare name — a single code path covering both layouts (and a
/// future cargo-dist change in either direction) without guessing.
fn archive_bin_candidates(asset_name: &str, bin: &str) -> [String; 2] {
    let stem = asset_name
        .strip_suffix(".tar.gz")
        .or_else(|| asset_name.strip_suffix(".zip"))
        .unwrap_or(asset_name);
    [format!("{stem}/{bin}"), bin.to_string()]
}

/// `true` when this process runs from the LEGACY per-machine MSI tree under
/// `Program Files` — the only install type whose updates need elevation and
/// `msiexec`. The per-user MSI and the PowerShell installer both live under
/// `%LOCALAPPDATA%` (writable), so they never match: the in-app "switch to
/// the self-updating install" offer is shown exclusively to legacy installs
/// and can never appear on an already-migrated or per-user setup.
#[must_use]
pub fn is_legacy_machine_install() -> bool {
    if !cfg!(windows) {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let in_program_files = ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
        .iter()
        .any(|var| {
            std::env::var_os(var)
                .filter(|v| !v.is_empty())
                .is_some_and(|pf| exe.starts_with(Path::new(&pf)))
        });
    in_program_files && !install_dir_is_writable()
}

/// Migrate a legacy per-machine MSI install to the self-updating per-user
/// layout, so every future update is a silent in-place binary swap:
///
/// 1. download + SHA-256-verify the portable archive for this target,
/// 2. install the binary under `%LOCALAPPDATA%\terminale\bin` (the same
///    layout the per-user MSI uses),
/// 3. point the Start-menu shortcut there and add the dir to the USER `PATH`
///    (no elevation needed for either),
/// 4. start the new copy, and launch a passive `msiexec /x` uninstall of the
///    per-machine product (one final elevation consent — the last ever).
///
/// Returns the path of the newly installed binary. The caller must EXIT this
/// process promptly afterwards so the uninstall finds no files in use.
#[cfg(windows)]
pub fn migrate_to_user_install() -> Result<std::path::PathBuf> {
    use std::os::windows::process::CommandExt as _;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    // ── 1. Download + verify the portable archive for this target ──────────
    let releases = self_update::backends::github::ReleaseList::configure()
        .repo_owner(OWNER)
        .repo_name(REPO)
        .build()?
        .fetch()?;
    let latest = releases.latest().context("no releases found")?;
    let target = self_update::get_target();
    #[allow(clippy::case_sensitive_file_extension_comparisons)]
    let asset = latest
        .assets()
        .iter()
        .find(|a| a.name().contains(target) && a.name().ends_with(".zip"))
        .ok_or_else(|| anyhow!("no portable release asset matching target {target}"))?;
    let tmp = tempfile::tempdir().context("create temp dir for download")?;
    let archive = tmp.path().join(asset.name());
    download_and_verify(latest.version(), asset.name(), latest.assets(), &archive)?;

    let out = tmp.path().join("extracted");
    std::fs::create_dir_all(&out)?;
    let candidates = archive_bin_candidates(asset.name(), "terminale.exe");
    let mut extracted: Option<std::path::PathBuf> = None;
    for cand in &candidates {
        if self_update::Extract::from_source(&archive)
            .extract_file(&out, cand)
            .is_ok()
        {
            extracted = Some(out.join(cand));
            break;
        }
    }
    let extracted =
        extracted.ok_or_else(|| anyhow!("extract terminale.exe from {}", asset.name()))?;

    // ── 2. Install under %LOCALAPPDATA%\terminale\bin ───────────────────────
    let local = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA not set")?;
    let bin_dir = std::path::PathBuf::from(local)
        .join("terminale")
        .join("bin");
    std::fs::create_dir_all(&bin_dir).context("create per-user install dir")?;
    let new_exe = bin_dir.join("terminale.exe");
    std::fs::copy(&extracted, &new_exe).context("copy binary into the per-user install")?;

    // ── 3. USER PATH entry + Start-menu shortcut (no elevation) ─────────────
    // One PowerShell 5.1-compatible helper script: appends the bin dir to the
    // user PATH only if missing (SetEnvironmentVariable broadcasts the change)
    // and rewrites the Start-menu shortcut to the new target.
    let script = format!(
        "$dir = '{dir}'\n\
         $exe = '{exe}'\n\
         $p = [Environment]::GetEnvironmentVariable('Path', 'User')\n\
         if ($null -eq $p) {{ $p = '' }}\n\
         if (-not (($p -split ';') -contains $dir)) {{\n\
             [Environment]::SetEnvironmentVariable('Path', ($p.TrimEnd(';') + ';' + $dir), 'User')\n\
         }}\n\
         $lnk = Join-Path ([Environment]::GetFolderPath('Programs')) 'terminale.lnk'\n\
         $ws = New-Object -ComObject WScript.Shell\n\
         $sc = $ws.CreateShortcut($lnk)\n\
         $sc.TargetPath = $exe\n\
         $sc.WorkingDirectory = $dir\n\
         $sc.Save()\n",
        dir = bin_dir.display(),
        exe = new_exe.display(),
    );
    let script_path = tmp.path().join("migrate.ps1");
    std::fs::write(&script_path, &script).context("write migration helper script")?;
    let status = std::process::Command::new("powershell")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&script_path)
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .context("run the PATH/shortcut helper")?;
    if !status.success() {
        tracing::warn!(
            ?status,
            "migration helper script failed; PATH/shortcut may be stale"
        );
    }

    // ── 4. Product code of the per-machine MSI, for the uninstall ──────────
    let product_code = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "Get-ChildItem 'HKLM:\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall' | \
             Get-ItemProperty | Where-Object { $_.DisplayName -eq 'terminale' } | \
             Select-Object -First 1 -ExpandProperty PSChildName",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();

    // ── 5. Start the new copy, then the passive uninstall ──────────────────
    // Both must break away from terminale's kill-on-close Job Object (see
    // apply_via_installer) so they survive this process exiting — which the
    // caller does right after, freeing the Program Files exe for removal.
    std::process::Command::new(&new_exe)
        .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
        .context("launch the migrated terminale")?;
    if product_code.starts_with('{') {
        std::process::Command::new("msiexec")
            .args(["/x", &product_code, "/passive", "/norestart"])
            .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
            .context("launch msiexec to remove the per-machine install")?;
    } else {
        tracing::warn!(
            "per-machine MSI product code not found; old install left in place \
             (remove it from Settings → Apps)"
        );
    }
    Ok(new_exe)
}

/// Strip Linux's `(deleted)` marker off an executable path, when it is one.
///
/// Pure half of [`running_exe`], so the rule is testable without a process
/// whose binary has been unlinked. Returns `None` when there is nothing to
/// strip.
fn strip_deleted_marker(path: &Path) -> Option<PathBuf> {
    const MARKER: &str = " (deleted)";
    let s = path.to_str()?;
    let stripped = s.strip_suffix(MARKER)?;
    if stripped.is_empty() {
        return None;
    }
    Some(PathBuf::from(stripped))
}

/// The path of the binary backing this process, with Linux's `(deleted)`
/// marker resolved away.
///
/// `std::env::current_exe()` reads `/proc/self/exe` on Linux, and the kernel
/// appends ` (deleted)` to that link once the file has been unlinked — which is
/// precisely what happens to a binary replaced under a running process: a
/// completed self-update, a package-manager upgrade, a rebuild during
/// development. What the call then returns is a path that does not exist, so
/// every operation on it fails with `ENOENT`, surfacing as
/// "No such file or directory" a long way from the cause. It is also what would
/// otherwise be written into a `.desktop` entry's `Exec=`, quietly producing a
/// launcher that cannot launch anything.
///
/// The marker is only stripped when the stripped path exists and the original
/// does not, so a file genuinely named `… (deleted)` is left alone.
///
/// # Errors
///
/// Propagates whatever `current_exe` failed with.
///
/// Linux-only, because the marker is: it comes from `/proc/self/exe`, and no
/// other platform lets a running executable be unlinked in the first place.
#[cfg(target_os = "linux")]
pub fn running_exe() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    if exe.exists() {
        return Ok(exe);
    }
    match strip_deleted_marker(&exe) {
        Some(stripped) if stripped.exists() => Ok(stripped),
        _ => Ok(exe),
    }
}

/// Whether the binary backing this process has been unlinked, and nothing has
/// taken its place. Nothing can be replaced at that path, and the only way
/// forward is a relaunch from whatever binary is installed now.
fn running_binary_is_gone() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    if exe.exists() {
        return false;
    }
    !strip_deleted_marker(&exe).is_some_and(|p| p.exists())
}

/// Put `new_binary` where this process's binary lives.
///
/// Normally this is [`self_replace::self_replace`], which knows the Windows
/// running-exe rename dance and the Unix unlink-and-replace. The exception is
/// the case `self_replace` cannot see: it resolves the target through
/// `current_exe()` itself, so when that carries Linux's `(deleted)` marker it
/// tries to replace a path that does not exist and fails with `ENOENT`. There
/// the old inode is *already* unlinked, which means there is no running image
/// to swap out and no atomicity to preserve on its behalf — placing the file is
/// all that is left, and a rename within the same directory is atomic for
/// anyone reading it.
fn place_new_binary(new_binary: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let raw = std::env::current_exe().context("locate the running binary")?;
        if !raw.exists() {
            if let Some(target) = strip_deleted_marker(&raw).filter(|p| p.exists()) {
                place_binary_at(new_binary, &target)?;
                tracing::info!(
                    target = %target.display(),
                    "replaced the installed binary directly; the running image was already unlinked"
                );
                return Ok(());
            }
        }
    }
    self_replace::self_replace(new_binary).context("atomically replace the running binary")
}

/// Put `new_binary` at `target`, atomically for anyone reading `target`.
///
/// Staged inside `target`'s own directory so the rename cannot cross a
/// filesystem — `rename(2)` is only atomic within one. The mode is carried over
/// from whatever is at `target` today rather than assumed, because an install
/// may legitimately be group-executable; `0o755` is the fallback when there is
/// nothing to read it from.
#[cfg(unix)]
fn place_binary_at(new_binary: &Path, target: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let dir = target
        .parent()
        .ok_or_else(|| anyhow!("the installed binary has no parent directory"))?;
    let staged = dir.join(".terminale-update-staged");
    std::fs::copy(new_binary, &staged)
        .with_context(|| format!("stage the new binary at {}", staged.display()))?;
    let mode = std::fs::metadata(target)
        .map(|m| m.permissions().mode())
        .unwrap_or(0o755);
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(mode))
        .context("make the staged binary executable")?;
    std::fs::rename(&staged, target)
        .with_context(|| format!("move the new binary into place at {}", target.display()))?;
    Ok(())
}

/// Can this process create files in the directory the running binary lives
/// in? Probed with a real `create_new` + delete, which is the only reliable
/// answer on Windows (ACLs) and Unix (mount flags, ownership) alike.
fn install_dir_is_writable() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    dir_is_writable(dir)
}

/// Can this process create (and remove) a file in `dir`? Real `create_new`
/// probe — the only reliable test across Windows ACLs and Unix ownership/mount
/// flags. Used both for the install dir and, on macOS, for the `.app` bundle's
/// parent (e.g. `/Applications`, which admin users can write but standard users
/// cannot).
fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".terminale-update-probe-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// If `exe` lives inside a macOS application bundle
/// (`…/Foo.app/Contents/MacOS/foo`), return the bundle directory
/// (`…/Foo.app`). `None` for a bare binary anywhere else. Pure path logic —
/// unit-testable on any OS (only wired into the updater on macOS).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn app_bundle_from_exe(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?; // …/Contents/MacOS
    if macos.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents = macos.parent()?; // …/Contents
    if contents.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let app = contents.parent()?; // …/Foo.app
    if app.extension()?.to_str()? != "app" {
        return None;
    }
    Some(app.to_path_buf())
}

/// Release asset name for the zipped `.app` bundle of `target` (e.g.
/// `terminale-aarch64-apple-darwin-app.zip`). Mirrors the name the release
/// workflow uploads.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_app_asset_name(target: &str) -> String {
    format!("terminale-{target}-app.zip")
}

/// The `.app` bundle we're running from, if any.
#[cfg(target_os = "macos")]
fn macos_app_bundle_path() -> Option<PathBuf> {
    app_bundle_from_exe(&std::env::current_exe().ok()?)
}

/// Update a macOS `.app` install by downloading the new bundle and swapping it
/// in place — no installer, no Gatekeeper prompt (the bundle we download
/// ourselves carries no quarantine flag), and the running session is left
/// untouched (the new bundle applies on the next launch, like every other
/// platform's staged update).
///
/// Requires the bundle's parent directory to be writable (true for `/Applications`
/// on an admin account, and always for `~/Applications`). When it isn't, there
/// is no silent path, so we point the user at the `.dmg`.
#[cfg(target_os = "macos")]
fn apply_macos_bundle_swap(
    latest: &self_update::update::Release,
    bundle: &Path,
    interactive: bool,
) -> Result<UpdateOutcome> {
    let parent = bundle
        .parent()
        .context("app bundle has no parent directory")?;
    if !dir_is_writable(parent) {
        if interactive {
            bail!(
                "terminale.app is in a location this account can't modify ({}). \
                 Update by downloading the latest .dmg and dragging it over, or move \
                 terminale.app into ~/Applications for silent auto-updates.",
                parent.display()
            );
        }
        return Ok(UpdateOutcome::InstallerRequired(
            latest.version().to_owned(),
        ));
    }

    let target = self_update::get_target();
    let asset_name = macos_app_asset_name(target);
    if !latest.assets().iter().any(|a| a.name() == asset_name) {
        bail!("no {asset_name} published for this release");
    }

    let tmp = tempfile::tempdir().context("create temp dir for download")?;
    let zip = tmp.path().join(&asset_name);
    download_and_verify(latest.version(), &asset_name, latest.assets(), &zip)?;

    // Extract with `ditto`, which preserves the bundle's symlinks, permissions,
    // and code signature (plain unzip can mangle all three).
    let extracted = tmp.path().join("extracted");
    std::fs::create_dir_all(&extracted)?;
    ditto(&[
        OsStr::new("-x"),
        OsStr::new("-k"),
        zip.as_os_str(),
        extracted.as_os_str(),
    ])
    .context("extract the .app archive")?;
    let new_app = extracted.join("terminale.app");
    if !new_app.exists() {
        bail!("archive {asset_name} did not contain terminale.app");
    }
    // We downloaded the bundle ourselves so it carries no quarantine flag, but
    // strip it defensively in case a future download path is quarantine-aware.
    let _ = std::process::Command::new("xattr")
        .arg("-dr")
        .arg("com.apple.quarantine")
        .arg(&new_app)
        .status();

    // Stage the new bundle on the SAME volume as the target (the temp dir is on
    // a different volume, so a cross-volume rename would fail). `ditto` keeps
    // the signature intact on copy.
    let pid = std::process::id();
    let staged = parent.join(format!(".terminale-new-{pid}.app"));
    let old = parent.join(format!(".terminale-old-{pid}.app"));
    for p in [&staged, &old] {
        if p.exists() {
            std::fs::remove_dir_all(p).ok();
        }
    }
    ditto(&[new_app.as_os_str(), staged.as_os_str()])
        .context("stage the new bundle next to the install location")?;

    // Swap: move the live bundle aside, move the new one in, drop the old.
    // Same-volume renames are atomic and safe while the app runs (the live
    // process keeps its already-mapped image). Roll back on any failure so the
    // user is never left without an app.
    std::fs::rename(bundle, &old).context("move the current app bundle aside")?;
    match std::fs::rename(&staged, bundle) {
        Ok(()) => {
            std::fs::remove_dir_all(&old).ok();
            Ok(UpdateOutcome::Staged(latest.version().to_owned()))
        }
        Err(e) => {
            std::fs::rename(&old, bundle).ok();
            std::fs::remove_dir_all(&staged).ok();
            Err(e).context("install the new app bundle")
        }
    }
}

/// Run macOS `ditto` with the given args, failing on a non-zero exit.
#[cfg(target_os = "macos")]
fn ditto(args: &[&OsStr]) -> Result<()> {
    let status = std::process::Command::new("ditto")
        .args(args)
        .status()
        .context("run ditto (macOS)")?;
    if !status.success() {
        bail!("ditto failed (args: {args:?})");
    }
    Ok(())
}

/// Non-writable install: an in-place update is impossible from this process.
///
/// Windows: the modern release MSI is a PER-USER package that refuses to
/// upgrade a legacy system-wide tree (launching it would only show a blocked
/// installer dialog), so the answer is always the one-time migration —
/// [`UpdateOutcome::SwitchRequired`] points the caller at it. Elsewhere a
/// read-only install means a package manager owns the binary, so we bail
/// with a pointer to it rather than fight the ownership.
fn apply_via_installer(
    latest: &self_update::update::Release,
    _interactive: bool,
) -> Result<UpdateOutcome> {
    if !cfg!(windows) {
        bail!(
            "terminale is installed in a read-only location; update it with the package \
             manager that installed it (e.g. `brew upgrade terminale` or your distro's tool)"
        );
    }
    Ok(UpdateOutcome::SwitchRequired(latest.version().to_owned()))
}

/// Download release asset `name` to `dest` and verify it against its
/// published `.sha256` sidecar. Fails (and removes nothing) on any mismatch —
/// the caller's `dest` must be treated as poisoned in that case.
fn download_and_verify(
    version: &str,
    name: &str,
    assets: &[self_update::update::ReleaseAsset],
    dest: &Path,
) -> Result<()> {
    let sum_name = format!("{name}.sha256");
    if !assets.iter().any(|a| a.name() == sum_name) {
        bail!("no {sum_name} checksum published for this release");
    }

    // Download archive + checksum over HTTPS — via the BROWSER download URL,
    // not the `api.github.com` asset endpoint that `asset.download_url`
    // carries. API downloads count against GitHub's unauthenticated rate
    // limit (60 requests/hour per IP) and fail with 403 once exhausted;
    // `github.com/<owner>/<repo>/releases/download/…` is the CDN path with no
    // API rate limit. Only the small release-list metadata call still touches
    // the API.
    download_to_file(&browser_download_url(version, name), dest)?;
    let expected = parse_sha256(&download_to_string(&browser_download_url(
        version, &sum_name,
    ))?);

    // Verify BEFORE anything acts on the downloaded file.
    let actual = sha256_of(dest)?;
    if expected.is_empty() || !actual.eq_ignore_ascii_case(&expected) {
        bail!(
            "checksum mismatch for {name} (expected {expected:?}, got {actual}) — refusing to \
             install. If the release was published minutes ago its assets may still be \
             uploading; retry shortly"
        );
    }
    Ok(())
}

fn download_to_file(url: &str, dest: &Path) -> Result<()> {
    let mut file = std::fs::File::create(dest)?;
    self_update::Download::from_url(url)
        .download_to(&mut file)
        .with_context(|| format!("download {url}"))?;
    Ok(())
}

fn download_to_string(url: &str) -> Result<String> {
    let mut buf: Vec<u8> = Vec::new();
    self_update::Download::from_url(url)
        .download_to(&mut buf)
        .with_context(|| format!("download {url}"))?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Rate-limit-free download URL for a release asset. Our tags are always
/// `v{semver}` (cargo-dist), and `self_update` strips the leading `v` from
/// `Release::version`, so the tag is reconstructed here.
fn browser_download_url(version: &str, asset_name: &str) -> String {
    format!("https://github.com/{OWNER}/{REPO}/releases/download/v{version}/{asset_name}")
}

/// A cargo-dist `.sha256` file is `"<hex>  <filename>"`; take the first token.
fn parse_sha256(s: &str) -> String {
    s.split_whitespace().next().unwrap_or("").to_owned()
}

fn sha256_of(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    // sha2 0.11 (digest 0.11) no longer implements `io::Write` on the hasher
    // and `finalize()` returns a hybrid-array `Array` with no `LowerHex` impl,
    // so we feed it in chunks and hex-encode the digest bytes by hand.
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        write!(hex, "{b:02x}").expect("writing to a String never fails");
    }
    Ok(hex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn place_binary_at_replaces_an_unlinked_install_and_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("terminale-place-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        // An install with a deliberately non-default mode, so carrying it over
        // is observable rather than coincidental.
        let target = dir.join("terminale");
        std::fs::write(&target, b"old version").expect("write target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o750))
            .expect("chmod target");

        // Hold the old inode open and unlink it: this is the state a running
        // process is in after its binary has been replaced, and the reason
        // `self_replace` cannot help — its target no longer exists by name.
        let held = std::fs::File::open(&target).expect("open target");
        std::fs::remove_file(&target).expect("unlink target");
        assert!(!target.exists(), "the install path must be gone");
        // Put it back, as a package upgrade or a rebuild would.
        std::fs::write(&target, b"old version").expect("restore target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o750))
            .expect("chmod restored");

        let new_binary = dir.join("downloaded");
        std::fs::write(&new_binary, b"new version").expect("write new");

        place_binary_at(&new_binary, &target).expect("place");

        assert_eq!(
            std::fs::read(&target).expect("read placed"),
            b"new version",
            "the install path must now hold the new binary"
        );
        let mode = std::fs::metadata(&target)
            .expect("stat")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o750, "the install's own mode must be carried over");
        // Nothing left behind in the install directory.
        assert!(!dir.join(".terminale-update-staged").exists());

        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn strips_the_deleted_marker_only_when_it_is_one() {
        assert_eq!(
            strip_deleted_marker(Path::new("/usr/bin/terminale (deleted)")),
            Some(PathBuf::from("/usr/bin/terminale"))
        );
        // An ordinary path has nothing to strip.
        assert_eq!(strip_deleted_marker(Path::new("/usr/bin/terminale")), None);
        // The marker has to be a suffix, not merely present.
        assert_eq!(
            strip_deleted_marker(Path::new("/opt/x (deleted)/terminale")),
            None
        );
        // Stripping must not produce an empty path.
        assert_eq!(strip_deleted_marker(Path::new(" (deleted)")), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn running_exe_leaves_a_real_path_alone() {
        // Whatever this test binary is, it exists — so nothing is stripped and
        // the answer matches `current_exe` exactly.
        let exe = std::env::current_exe().expect("current_exe");
        assert_eq!(running_exe().expect("running_exe"), exe);
    }

    #[test]
    fn a_file_actually_named_deleted_is_not_mistaken_for_the_marker() {
        // The marker is only honoured when the stripped path exists and the
        // original does not. Here the original exists, so it wins.
        let dir = std::env::temp_dir().join(format!("terminale-del-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let odd = dir.join("terminale (deleted)");
        std::fs::write(&odd, b"x").expect("write");
        assert!(odd.exists());
        // `strip_deleted_marker` is purely syntactic; the existence rule lives
        // in `running_exe`, so assert the rule the caller relies on.
        let stripped = strip_deleted_marker(&odd).expect("suffix present");
        assert!(!stripped.exists(), "the stripped path must not exist here");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_sha256_takes_first_token() {
        assert_eq!(parse_sha256("abc123  terminale.tar.gz\n"), "abc123");
        assert_eq!(parse_sha256("deadbeef"), "deadbeef");
        assert_eq!(parse_sha256(""), "");
    }

    #[test]
    fn current_version_is_set() {
        assert!(!current_version().is_empty());
    }

    /// Dev/test binaries live in `target/…`, never under `Program Files` —
    /// the legacy-install probe must be false so the migration offer can
    /// never appear outside a real per-machine MSI install.
    #[test]
    fn dev_build_is_not_a_legacy_machine_install() {
        assert!(!is_legacy_machine_install());
    }

    /// Dev/test binaries live in `target/…`, which is always writable — the
    /// probe must say so (and clean up after itself; the probe file must not
    /// survive the call).
    #[test]
    fn install_dir_writable_probe_is_clean() {
        assert!(install_dir_is_writable());
        let dir = std::env::current_exe()
            .expect("current_exe")
            .parent()
            .expect("exe parent")
            .to_path_buf();
        let leftover = std::fs::read_dir(dir)
            .expect("read exe dir")
            .filter_map(Result::ok)
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".terminale-update-probe-")
            });
        assert!(!leftover, "writability probe file must be removed");
    }

    #[test]
    fn browser_download_url_uses_cdn_not_api() {
        let url = browser_download_url("0.1.14", "terminale-x86_64-pc-windows-msvc.zip");
        assert_eq!(
            url,
            "https://github.com/fbrzlarosa/terminale/releases/download/v0.1.14/terminale-x86_64-pc-windows-msvc.zip",
        );
        assert!(
            !url.contains("api.github.com"),
            "asset downloads must never go through the rate-limited API host"
        );
    }

    #[test]
    fn archive_bin_candidates_cover_both_cargo_dist_layouts() {
        // unix `.tar.gz`: the binary is nested under the archive stem, so the
        // first (nested) candidate is the one that matches.
        assert_eq!(
            archive_bin_candidates("terminale-x86_64-apple-darwin.tar.gz", "terminale"),
            [
                "terminale-x86_64-apple-darwin/terminale".to_string(),
                "terminale".to_string(),
            ],
        );
        // Windows `.zip`: the binary sits flat at the root, so the second
        // (bare-name) candidate is the one that matches.
        assert_eq!(
            archive_bin_candidates("terminale-x86_64-pc-windows-msvc.zip", "terminale.exe"),
            [
                "terminale-x86_64-pc-windows-msvc/terminale.exe".to_string(),
                "terminale.exe".to_string(),
            ],
        );
    }

    #[test]
    fn app_bundle_from_exe_detects_bundle() {
        // Inside a bundle → returns the .app dir.
        assert_eq!(
            app_bundle_from_exe(Path::new(
                "/Applications/terminale.app/Contents/MacOS/terminale"
            )),
            Some(PathBuf::from("/Applications/terminale.app"))
        );
        assert_eq!(
            app_bundle_from_exe(Path::new(
                "/Users/me/Applications/terminale.app/Contents/MacOS/terminale"
            )),
            Some(PathBuf::from("/Users/me/Applications/terminale.app"))
        );
        // Bare binaries / wrong layout → None.
        assert_eq!(
            app_bundle_from_exe(Path::new("/usr/local/bin/terminale")),
            None
        );
        assert_eq!(
            app_bundle_from_exe(Path::new("/home/me/.terminale/terminale")),
            None
        );
        // A binary in a `MacOS` dir that isn't under `Contents/*.app` → None.
        assert_eq!(app_bundle_from_exe(Path::new("/tmp/MacOS/terminale")), None);
    }

    #[test]
    fn macos_app_asset_name_matches_release_naming() {
        assert_eq!(
            macos_app_asset_name("aarch64-apple-darwin"),
            "terminale-aarch64-apple-darwin-app.zip"
        );
        assert_eq!(
            macos_app_asset_name("x86_64-apple-darwin"),
            "terminale-x86_64-apple-darwin-app.zip"
        );
    }

    #[test]
    fn sha256_of_matches_known_vector() {
        use std::io::Write as _;
        // The canonical SHA-256 test vector: sha256("abc").
        let mut f = tempfile::NamedTempFile::new().expect("temp file");
        f.write_all(b"abc").expect("write");
        f.flush().expect("flush");
        assert_eq!(
            sha256_of(f.path()).expect("hash"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        );
    }
}
