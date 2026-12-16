//! `deploytix update` — transactional system update.
//!
//! The running system's `/` and `/usr` are read-only, so updates never modify it
//! in place. Instead:
//!
//! 1. Snapshot a `{root, usr, etc}` trio into a new *writable* set. The source
//!    is whichever trio the next boot would use:
//!    - **nothing staged** — the running trio, read from the kernel cmdline
//!      (see [`crate::immutable::boot::running_subvols`]), which is what the
//!      initramfs itself mounted. That is the base `{@, @usr, @etc}` on a
//!      never-updated system, and a snapshot set once one has been booted.
//!    - **an update already staged this session** — that staged set, so the two
//!      updates *compose* into one. Snapshotting the running trio again here is
//!      what used to make a second update in one session silently discard the
//!      first: the pointer moved to the new set, and the new set had been
//!      branched from a trio that never contained the earlier update.
//!
//!    The distinction is [`crate::immutable::SessionState::pending`]. Because a
//!    composition is still a *fresh* snapshot taken from the staged set, a
//!    failure deletes only the new set and leaves the staged one intact.
//! 2. Mount that set (root + paired usr/etc, with `/var`, `/home`, `/boot`
//!    bind-mounted so state and the kernel/initramfs are shared, and the
//!    `WRITABLE_BIND_PATHS` reproduced so `/opt` & co. land where the booted
//!    system will look for them).
//! 3. Run `pacman -Syu` for a system upgrade, or `pacman -S` / `-U` to install
//!    just the requested packages without upgrading anything; with `--aur` then
//!    rebuild the installed AUR packages that have updates
//!    ([`crate::aur::upgrade`]), and regenerate the initramfs *inside the set*
//!    via `artix-chroot`.
//! 4. On success, point the default boot entry at the new set and regenerate
//!    grub.cfg; the change takes effect on the next reboot. On failure, delete
//!    the half-built set and leave the running system untouched.
//!
//! Old sets are pruned to [`UpdateOptions::keep_sets`], never removing the
//! running set or the one just built.
//!
//! ## Caveat: shared `/boot`
//! `/boot` is a separate, non-snapshotted partition, so the kernel and initramfs
//! are shared across all sets. A rollback restores userspace (`@`/`@usr`/`@etc`)
//! but boots with the most recently installed kernel. The `mountcrypt` hook is
//! version-independent, so this is safe; only kernel *contents* are not rolled
//! back. This is documented in `docs/IMMUTABLE_SYSTEM.md`.
//!
//! The pacman database used to be shared the same way, with worse consequences
//! — a rollback restored files the database no longer described. It now lives
//! inside `@usr` and is bound back onto `/var/lib/pacman`; see
//! [`crate::immutable::pacman_db`].

use crate::immutable::snapshot::{self, ImmutableDevices};
use crate::immutable::{boot, detect_devices, etc, history, pacman_db};
use crate::utils::command::CommandRunner;
use crate::utils::error::{DeploytixError, Result};
use tracing::{info, warn};

/// Options controlling a transactional update.
pub struct UpdateOptions {
    /// Number of previous sets to retain when pruning (excludes the running set
    /// and the newly built one).
    pub keep_sets: usize,
    /// Reboot automatically after a successful update.
    pub reboot: bool,
    /// After the repository upgrade, rebuild every installed AUR package the
    /// AUR has a newer version of, in the same set (see [`crate::aur::upgrade`]).
    pub aur: bool,
}

impl Default for UpdateOptions {
    fn default() -> Self {
        Self {
            keep_sets: 3,
            reboot: false,
            aur: false,
        }
    }
}

/// Directory under `/run` where a set is assembled for the chroot.
pub(crate) fn target_dir(id: &str) -> String {
    format!("/run/deploytix-update/{id}")
}

/// Shell that mounts a set (root + paired usr/etc + bind var/home/boot) at its
/// target so `artix-chroot` can operate on it. Snapshots were created writable,
/// so pacman can write to `/` and `/usr`.
///
/// The chroot must reproduce the booted system's mount topology, not just its
/// filesystems: [`crate::immutable::WRITABLE_BIND_PATHS`] gives `/root`, `/opt`
/// and `/srv` homes on the writable `@var`, so a package installing into `/opt`
/// inside a chroot without those binds writes into the snapshot's own `/opt`
/// directory — which the bind mount then hides on the next boot.
pub fn mount_set_cmd(devices: &ImmutableDevices, id: &str) -> String {
    let target = target_dir(id);
    // Sourced from "$t/var/..." rather than "/var/...": the same directory
    // either way (var is rbound just above), but it keeps the whole chroot
    // described in terms of its own tree.
    let writable_binds: String = crate::immutable::WRITABLE_BIND_PATHS
        .iter()
        .map(|(source, mount_point)| {
            format!(
                "mkdir -p \"$t{source}\" \"$t{mount_point}\"; \
                 mount --bind \"$t{source}\" \"$t{mount_point}\"; "
            )
        })
        .collect();
    format!(
        "set -e; t={target}; mkdir -p \"$t\"; \
         mount -t btrfs -o subvol={root},rw,noatime,compress=zstd {root_fs} \"$t\"; \
         mkdir -p \"$t/usr\" \"$t/etc\"; \
         mount -t btrfs -o subvol={usr},rw,noatime,compress=zstd {usr_fs} \"$t/usr\"; \
         mount -t btrfs -o subvol={etc},rw,noatime,compress=zstd {root_fs} \"$t/etc\"; \
         for d in {shared}; do mkdir -p \"$t/$d\"; mount --rbind \"/$d\" \"$t/$d\"; done; \
         {writable_binds}true",
        target = target,
        shared = crate::immutable::SHARED_LIVE_MOUNTS
            .iter()
            .map(|m| m.trim_start_matches('/'))
            .collect::<Vec<_>>()
            .join(" "),
        root = snapshot::set_root_subvol(id),
        etc = snapshot::set_etc_subvol(id),
        usr = snapshot::set_usr_subvol(id),
        root_fs = devices.root_fs,
        usr_fs = devices.usr_fs,
        writable_binds = writable_binds,
    )
}

/// Shell that recursively unmounts and removes a set's chroot target.
pub fn unmount_set_cmd(id: &str) -> String {
    let target = target_dir(id);
    format!("umount -R {target} 2>/dev/null || true; rmdir {target} 2>/dev/null || true")
}

/// Processes whose root directory is `target` or inside it, as (pid, name).
///
/// Read from `/proc/<pid>/root`, which names the directory a process was
/// chrooted into — so this finds exactly what a chroot under `target` started
/// and left running, and nothing of the host's.
fn processes_rooted_in(target: &str) -> Vec<(i32, String)> {
    let target = std::path::Path::new(target);
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|pid| {
            std::fs::read_link(format!("/proc/{pid}/root"))
                .map(|root| root.starts_with(target))
                .unwrap_or(false)
        })
        .map(|pid| {
            let name = std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .map(|n| n.trim().to_string())
                .unwrap_or_else(|_| "?".to_string());
            (pid, name)
        })
        .collect()
}

/// Stop whatever the transaction left running inside `target`, naming each.
///
/// A package's install script or hook can start a process that outlives
/// pacman (a daemon, an agent). It keeps the chroot's `/proc` busy, so
/// `artix-chroot`'s own teardown reports "target is busy" and the set's mounts
/// cannot all be released. Sent `SIGTERM`, given a few seconds, then
/// `SIGKILL`: nothing started inside a set that is not booted yet has any
/// business outliving the transaction. Called before the set is unmounted.
pub(crate) fn stop_chroot_stragglers(cmd: &CommandRunner, target: &str) {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;

    if cmd.is_dry_run() {
        return;
    }
    let found = processes_rooted_in(target);
    if found.is_empty() {
        return;
    }
    for (pid, name) in &found {
        warn!(
            "[immutable] {name} (pid {pid}) was still running inside {target} after the \
             transaction; stopping it so the set can be unmounted"
        );
        let _ = kill(Pid::from_raw(*pid), Signal::SIGTERM);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && !processes_rooted_in(target).is_empty() {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    for (pid, name) in processes_rooted_in(target) {
        warn!("[immutable] {name} (pid {pid}) ignored SIGTERM; killing it");
        let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
    }
}

/// Staging dir under the shared `/var` (rbind-mounted into the set) where local
/// package files are copied so the chroot can reach them by absolute path.
pub const PKG_STAGE_DIR: &str = "/var/cache/deploytix-update";

/// Whether an update arg is a local package file (installed with `pacman -U`)
/// rather than a repo package name (installed with `pacman -S`).
fn is_local_pkg(arg: &str) -> bool {
    arg.ends_with(".pkg.tar.zst")
        || arg.ends_with(".pkg.tar.xz")
        || std::path::Path::new(arg).is_file()
}

/// Split update args into (local package files, repo package names).
pub fn classify_args(extra: &[String]) -> (Vec<String>, Vec<String>) {
    let mut files = Vec::new();
    let mut names = Vec::new();
    for a in extra {
        if is_local_pkg(a) {
            files.push(a.clone());
        } else {
            names.push(a.clone());
        }
    }
    (files, names)
}

/// Refuse repo targets that are not plain package names (optionally
/// `repo/name`). They are joined into a root shell command, so `x; cmd`
/// must never get that far.
pub fn validate_repo_names(names: &[String]) -> Result<()> {
    for n in names {
        let ok = match n.split_once('/') {
            Some((repo, pkg)) => {
                crate::aur::rpc::is_valid_package_name(repo)
                    && crate::aur::rpc::is_valid_package_name(pkg)
            }
            None => crate::aur::rpc::is_valid_package_name(n),
        };
        if !ok {
            return Err(DeploytixError::ConfigError(format!(
                "'{n}' is not a valid package name"
            )));
        }
    }
    Ok(())
}

/// Build the ordered pacman invocation(s) for a transaction. `staged_files` are
/// absolute paths valid *inside the chroot*; `names` are repo package names.
///
/// A system upgrade happens only when one was asked for — `upgrade` (which
/// `--aur` sets: rebuilding AUR packages is itself an upgrade), or a request
/// with nothing in it, which is what `deploytix update` and the updater's
/// *Upgrade system* button send:
///
/// - nothing, or `upgrade` → `pacman -Syu [<names>]`;
/// - repo names → `pacman -S <names>`: no database refresh and no `-u`, so
///   only the named packages and whatever dependencies they lack are
///   installed, resolved against the package lists of the last system
///   upgrade. Everything already installed keeps the version it has. Refreshing
///   the lists (`-Sy`) without upgrading would be the unsupported partial
///   upgrade: a new package can pull in a newer shared library that the
///   installed packages were not built against;
/// - local files → `pacman -U <files>` (no DB sync, so it works offline /
///   without configured repos — which is why `-Syu <file>` failed with a
///   "missing database" error).
///
/// None of them pass `--noconfirm`: they are run through
/// [`CommandRunner::run_pacman_in_chroot`], whose console answers pacman's
/// questions. `--color never` keeps escape codes out from around those
/// questions (a `Color` line in pacman.conf would otherwise add them), and
/// `--noprogressbar` keeps the transcript to lines.
pub fn pacman_cmds(staged_files: &[String], names: &[String], upgrade: bool) -> Vec<String> {
    use crate::utils::shell::{quote, quote_all};
    const PACMAN: &str = "pacman --noprogressbar --color never";
    let mut cmds = Vec::new();
    if upgrade || (staged_files.is_empty() && names.is_empty()) {
        let mut c = format!("{PACMAN} -Syu");
        for n in names {
            c.push(' ');
            c.push_str(&quote(n));
        }
        cmds.push(c);
    } else if !names.is_empty() {
        cmds.push(format!("{PACMAN} -S {}", quote_all(names)));
    }
    if !staged_files.is_empty() {
        cmds.push(format!("{PACMAN} -U {}", quote_all(staged_files)));
    }
    cmds
}

/// Whether a pacman command from [`pacman_cmds`] installs without upgrading.
fn is_install_only(command: &str) -> bool {
    command.contains(" -S ")
}

/// What an install-only transaction's failure most likely means, when its
/// transcript says so.
///
/// An install resolves against the package lists of the last system upgrade.
/// Once those are old enough, the mirror has moved on: the version they name
/// is gone (a 404), or a package added since is not in them at all. Neither is
/// fixed by retrying — only by upgrading first, which is the user's call.
pub(crate) fn stale_lists_hint(transcript: &str) -> Option<&'static str> {
    let t = transcript.to_ascii_lowercase();
    if t.contains("failed retrieving file")
        || t.contains("failed to retrieve some files")
        || t.contains("404")
        || t.contains("target not found")
    {
        Some(
            "Installing does not upgrade the system, so packages are looked up in the \
             package lists from the last system upgrade. Those lists look out of date: the \
             mirror no longer has the version they name, or the package is newer than \
             them. Run a system upgrade first, then install.",
        )
    } else {
        None
    }
}

/// Run [`pacman_cmds`] inside `target`, explaining an install-only failure that
/// out-of-date package lists account for.
pub(crate) fn run_pacman_cmds(
    cmd: &CommandRunner,
    target: &str,
    staged_files: &[String],
    names: &[String],
    upgrade: bool,
) -> Result<()> {
    for pac in pacman_cmds(staged_files, names, upgrade) {
        match cmd.run_pacman_in_chroot(target, &pac) {
            Ok(_) => {}
            Err(DeploytixError::CommandFailed { command, stderr }) if is_install_only(&pac) => {
                let stderr = match stale_lists_hint(&stderr) {
                    Some(hint) => format!("{stderr}\n\n{hint}"),
                    None => stderr,
                };
                return Err(DeploytixError::CommandFailed { command, stderr });
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Copy local package files into the shared `/var` staging dir so `pacman -U`
/// can reach them inside the chroot. Returns their absolute in-chroot paths.
pub(crate) fn stage_local_pkgs(cmd: &CommandRunner, files: &[String]) -> Result<Vec<String>> {
    let staged: Result<Vec<String>> = files
        .iter()
        .map(|f| {
            std::path::Path::new(f)
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| format!("{PKG_STAGE_DIR}/{n}"))
                .ok_or_else(|| DeploytixError::ConfigError(format!("bad package path: {f}")))
        })
        .collect();
    let staged = staged?;
    if cmd.is_dry_run() {
        return Ok(staged);
    }
    std::fs::create_dir_all(PKG_STAGE_DIR)?;
    for (src, dest) in files.iter().zip(staged.iter()) {
        let abs = std::fs::canonicalize(src).map_err(|e| {
            DeploytixError::ConfigError(format!("package file not found: {src}: {e}"))
        })?;
        std::fs::copy(&abs, dest)?;
    }
    Ok(staged)
}

/// Whether a snapshot set still exists on disk.
///
/// The boot pointer can outlive the set it names — pruned, or removed by hand —
/// and composing onto a set that is gone would fail the whole transaction at the
/// snapshot step. In dry-run there is nothing to inspect, so the answer is
/// "yes": that is the path worth previewing.
fn set_exists(cmd: &CommandRunner, devices: &ImmutableDevices, id: &str) -> bool {
    if cmd.is_dry_run() {
        return true;
    }
    snapshot::list_sets(cmd, &devices.root_fs)
        .map(|sets| sets.iter().any(|s| s == id))
        .unwrap_or(false)
}

/// Lockfile serialising `deploytix update` / `rollback` against each other.
pub const UPDATE_LOCK: &str = "/run/deploytix-update.lock";

/// An exclusive lock held for the duration of a transaction, released on drop.
///
/// Two concurrent updates were merely wasteful when each built its own set from
/// the running system. Now that a second update *composes onto* the set the
/// first one staged, an overlap means two writers inside one snapshot — so the
/// lock is a correctness requirement, not a nicety.
pub struct UpdateLock(#[allow(dead_code)] nix::fcntl::Flock<std::fs::File>);

/// Take the update lock, failing rather than blocking if another run holds it.
///
/// Released when the guard drops — including on panic and on process exit — so a
/// crashed run leaves nothing to clean up by hand.
pub fn acquire_update_lock(cmd: &CommandRunner) -> Result<Option<UpdateLock>> {
    use nix::fcntl::{Flock, FlockArg};

    if cmd.is_dry_run() {
        return Ok(None);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(UPDATE_LOCK)?;
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(locked) => Ok(Some(UpdateLock(locked))),
        Err(_) => Err(DeploytixError::ConfigError(format!(
            "another deploytix update or rollback is already running (lock: {UPDATE_LOCK}). \
             Wait for it to finish before starting another transaction."
        ))),
    }
}

/// Confirm we are on an immutable deploytix system before updating.
pub(crate) fn ensure_immutable(cmd: &CommandRunner) -> Result<()> {
    if cmd.is_dry_run() {
        return Ok(());
    }
    // The live pairing marker at the root of `/` is the reliable signal.
    if std::path::Path::new(&format!("/{}", crate::immutable::PAIR_MARKER)).exists() {
        Ok(())
    } else {
        Err(DeploytixError::ConfigError(
            "not an immutable deploytix system (no /.deploytix-pair marker); \
             `deploytix update` only applies to immutable installs"
                .to_string(),
        ))
    }
}

/// Which of `sets` (oldest first) may be deleted, keeping the newest `keep` and
/// never `running` or `keep_id`.
///
/// Split out from [`prune_sets`] because the protection is the whole point:
/// deleting the set the system is booted from leaves it unbootable on the next
/// reboot, and deleting the one just staged throws away the update.
pub(crate) fn sets_to_prune(
    sets: &[String],
    keep: usize,
    running: &str,
    keep_id: &str,
) -> Vec<String> {
    let removable: Vec<String> = sets
        .iter()
        .filter(|id| id.as_str() != running && id.as_str() != keep_id)
        .cloned()
        .collect();
    if removable.len() <= keep {
        return Vec::new();
    }
    removable[..removable.len() - keep].to_vec()
}

/// Delete sets older than the newest `keep`, never touching `running` or `keep_id`.
///
/// Leftovers of a create or delete that failed part-way go too, whatever
/// `keep` is: they are not sets, and listing them on every prune is what
/// retries a delete that failed.
pub(crate) fn prune_sets(
    cmd: &CommandRunner,
    devices: &ImmutableDevices,
    keep: usize,
    running: &str,
    keep_id: &str,
) -> Result<()> {
    let sets = snapshot::list_sets(cmd, &devices.root_fs)?;
    let mut doomed = sets_to_prune(&sets, keep, running, keep_id);
    match snapshot::list_leftovers(cmd, devices) {
        Ok(leftovers) => doomed.extend(
            leftovers
                .into_iter()
                .filter(|id| id != running && id != keep_id),
        ),
        Err(e) => warn!("[immutable] Could not list leftover sets: {}", e),
    }
    for id in doomed {
        if let Err(e) = snapshot::delete_set(cmd, devices, &id) {
            warn!("[immutable] Failed to prune set {}: {}", id, e);
        }
    }
    Ok(())
}

/// Run one transaction against a fresh snapshot set, and activate it if it
/// succeeds.
///
/// This is the part every transactional operation shares. `update` and `remove`
/// differ only in what they run inside the chroot:
///
/// 1. repair the live fstab, then snapshot a trio into a new writable set: the
///    set already **staged** for next boot if there is one (so a second
///    transaction in a session composes with the first instead of discarding
///    it), otherwise the **running** one (so operations stack rather than each
///    rebasing onto `@`);
/// 2. mount it with `/var`, `/home`, `/boot` rbound and the writable binds
///    reproduced, so the chroot has the booted system's topology;
/// 3. run `body`, which does the actual work and reports what it changed;
/// 4. on success point the boot pointer at the new set, regenerate grub.cfg in
///    a scratch chroot, and prune old sets; on failure delete the half-built
///    set so the running system is untouched.
///
/// `body` is given the mounted chroot target and the set id, and returns what
/// it changed for the history record. Returning `Err` throws the set away.
pub(crate) fn run_in_new_set<F>(
    cmd: &CommandRunner,
    opts: &UpdateOptions,
    request: history::Request,
    body: F,
) -> Result<()>
where
    F: FnOnce(&CommandRunner, &str, &str) -> Result<history::PackageChanges>,
{
    ensure_immutable(cmd)?;
    let _lock = acquire_update_lock(cmd)?;
    let devices = detect_devices();

    // Repair the live fstab *before* snapshotting, so the new set inherits the
    // fixed copy and the base `@` boot is corrected too. Installs predating the
    // fix list `/`, `/usr` and `/etc` there naming the base subvolumes, which
    // `mount -a` then mounts over the set the initramfs just booted.
    etc::repair_fstab(cmd, "");

    // What the system is running now, read from the kernel cmdline before
    // anything moves the boot pointer. Pruning must never delete it.
    let running = boot::running_set_id();

    // ...and what is already staged for the next boot. When an update has
    // already run this session these differ, and the new set must be built from
    // the *staged* one so the two compose. Building from `running` again — what
    // this did before — silently discarded the earlier update the moment the
    // pointer moved to the new set.
    let session = crate::immutable::SessionState {
        running: running.clone(),
        staged: boot::pointer_set_id(&boot::current_boot_pointer())
            .unwrap_or_else(|| crate::immutable::ROOT_SUBVOL.to_string()),
    };
    let composing = match session.pending() {
        // Only compose onto a set that is actually still there: a pointer can
        // outlive its set (pruned, or deleted by hand), and snapshotting a
        // missing subvolume fails the whole transaction.
        Some(pending) => set_exists(cmd, &devices, pending),
        None => false,
    };

    let source = match session.pending() {
        Some(pending) if composing => {
            info!(
                "[immutable] Composing onto the set already staged for next boot ({})",
                pending
            );
            snapshot::SubvolSet::for_root(&snapshot::set_root_subvol(pending))
        }
        Some(pending) => {
            warn!(
                "[immutable] Boot pointer names set {} but it no longer exists; \
                 building from the running system ({}) instead",
                pending, running
            );
            boot::running_subvols()
        }
        None => boot::running_subvols(),
    };

    info!(
        "[immutable] Building transactional set from {}",
        source.root
    );
    let id = snapshot::create_set(cmd, &devices, &source, /* readonly = */ false)?;

    let started_at = history::now_secs();
    let start = std::time::Instant::now();

    let result = (|| -> Result<history::PackageChanges> {
        cmd.run("sh", &["-c", &mount_set_cmd(&devices, &id)])?;
        let target = target_dir(&id);
        // Belt and braces: a set staged before the live repair (or one whose
        // repair failed) must not be activated with a shadowing fstab.
        etc::repair_fstab(cmd, &target);
        // Give the set its own pacman database (migrating an older install on
        // the way), so what this transaction records rolls back with what it
        // installs. Must run after the /var rbind above, which is what the
        // bind covers, and before pacman writes a single entry.
        pacman_db::ensure_in_target(cmd, &target)?;
        let changes = body(cmd, &target, &id)?;
        // Any of the bodies can reinstall `hhd-git` (`--aur`, `deploytix aur`,
        // a local package), which reverts deploytix's patches to it — and on
        // this read-only system the set being built is the only place they can
        // be put back.
        crate::install::packages::reapply_hhd_patches(cmd, &target);
        Ok(changes)
    })();

    // Always release the chroot mounts and clear the package staging dir —
    // after stopping anything the transaction left running in there, which
    // would otherwise hold the mounts busy.
    stop_chroot_stragglers(cmd, &target_dir(&id));
    let _ = cmd.run("sh", &["-c", &unmount_set_cmd(&id)]);
    if !cmd.is_dry_run() {
        let _ = std::fs::remove_dir_all(PKG_STAGE_DIR);
    }

    // Activate only a transaction that succeeded. `id` is the newest set by
    // construction (ids are epoch seconds), so this is always a step forward,
    // never back onto an older one.
    let root_subvol = snapshot::set_root_subvol(&id);
    let result = result
        .and_then(|changes| boot::activate_target(cmd, &devices, &root_subvol).map(|()| changes));

    // On failure, discard the set — unless the boot config already names it
    // (an activation that failed after grub.cfg was rewritten, e.g. while
    // rebuilding a signed EFI binary): deleting it then would leave the next
    // boot pointing at a set that no longer exists.
    let mut kept_note = None;
    if result.is_err() {
        if !cmd.is_dry_run() && boot::grub_cfg_pointer().as_deref() == Some(root_subvol.as_str()) {
            warn!(
                "[immutable] Activation failed after the boot config was already pointed at \
                 set {}; keeping it so the next boot has a target. Run `deploytix rollback` \
                 to go back to {}.",
                id, running
            );
            kept_note = Some(format!(
                " (set {id} was kept: the boot config already points at it)"
            ));
        } else {
            warn!("[immutable] Transaction failed; discarding set {}", id);
            let _ = snapshot::delete_set(cmd, &devices, &id);
        }
    }

    // Best-effort history entry with the real outcome, written after
    // activation and for failures too — a failed transaction is exactly what
    // a user wants to look at afterwards.
    if !cmd.is_dry_run() {
        history::write_record(&history::UpdateRecord {
            started_at,
            duration_secs: start.elapsed().as_secs(),
            backend: history::Backend::Btrfs,
            target: id.clone(),
            composed_from: composing.then(|| session.staged.clone()),
            request,
            outcome: match &result {
                Ok(_) => history::Outcome::Succeeded,
                Err(e) => {
                    history::Outcome::Failed(format!("{e}{}", kept_note.as_deref().unwrap_or("")))
                }
            },
            changes: result.as_ref().ok().cloned().unwrap_or_default(),
        });
    }

    result?;

    // The new set is staged and will boot. Pruning old sets is housekeeping:
    // a failure here must not be reported as a failed update (the GUI would
    // then say the running system is unchanged about a set that will boot).
    // `running` was captured before the activation: reading the boot pointer
    // now would return the set just staged, leaving the actually-booted set
    // unprotected and eligible for deletion.
    if let Err(e) = prune_sets(cmd, &devices, opts.keep_sets, &running, &id) {
        warn!("[immutable] Could not prune old sets: {}", e);
    }
    if composing {
        info!(
            "[immutable] Ready. Set {} composes this update with the one already \
             staged ({}); reboot to activate it (rollback: `deploytix rollback`).",
            id, session.staged
        );
    } else {
        info!(
            "[immutable] Ready. Reboot to activate set {} (rollback: `deploytix rollback`).",
            id
        );
    }
    if opts.reboot {
        cmd.run("reboot", &[])?;
    }
    Ok(())
}

/// The helper and build user an `--aur` update will build with, or why it
/// cannot.
///
/// Asked before the transaction so a system that cannot build fails without
/// snapshotting anything, with the same reason `deploytix aur` gives. The probe
/// only reads (`[ -x ]` tests and a `pacman -Qg`), so a dry run runs it for
/// real: a preview that always reported "no AUR helper" would be no preview.
fn aur_builder(cmd: &CommandRunner) -> Result<(crate::aur::AurHelper, String)> {
    use crate::aur::{capability, install};

    let cap = if cmd.is_dry_run() {
        capability::probe(&CommandRunner::new(false), "")
    } else {
        capability::probe(cmd, "")
    };
    if let Some(reason) = install::refusal_reason(&cap, false) {
        return Err(DeploytixError::ConfigError(format!(
            "cannot upgrade AUR packages: {reason}"
        )));
    }
    match (cap.helper, cap.build_user) {
        (Some(helper), Some(user)) => {
            info!(
                "[aur] AUR packages will be rebuilt with {helper} as {}",
                user.name
            );
            Ok((helper, user.name))
        }
        _ => Err(DeploytixError::ConfigError(
            "cannot upgrade AUR packages: no AUR helper or build user available".to_string(),
        )),
    }
}

/// Perform a transactional update.
pub fn run_update(
    cmd: &CommandRunner,
    extra_packages: &[String],
    opts: &UpdateOptions,
) -> Result<()> {
    let (local_files, repo_names) = classify_args(extra_packages);
    validate_repo_names(&repo_names)?;
    let mut request = history::Request::classify(&repo_names, &local_files);
    let requested: Vec<String> = extra_packages.to_vec();
    // `--aur` rebuilds against upgraded libraries, so it upgrades the system;
    // a plain install never does (see `pacman_cmds`).
    let upgrade = opts.aur;
    let aur = if opts.aur {
        request = history::Request::WithAurUpgrade(Box::new(request));
        Some(aur_builder(cmd)?)
    } else {
        None
    };

    run_in_new_set(cmd, opts, request, move |cmd, target, _id| {
        // Local .pkg.tar.zst files are copied into the shared /var so the
        // chroot can reach them by absolute path and install with `pacman -U`.
        let staged = stage_local_pkgs(cmd, &local_files)?;
        // Bracket the transaction with two `pacman -Q` reads against the set's
        // own database (see `pacman_db`), which is what makes the diff describe
        // this set rather than whatever the shared /var last recorded.
        let before = history::query_packages(cmd, target);
        info!("[immutable] Running pacman in {}", target);
        run_pacman_cmds(cmd, target, &staged, &repo_names, upgrade)?;
        // After pacman, so the builds link against the upgraded libraries.
        if let Some((helper, build_user)) = &aur {
            crate::aur::upgrade::upgrade_in_target(cmd, target, *helper, build_user)?;
        }
        let after = history::query_packages(cmd, target);
        // Regenerate the (shared) initramfs from within the updated set.
        cmd.run_in_chroot(target, "mkinitcpio -P")?;
        let changes = history::diff(&before, &after);
        // pacman exits 0 on a transaction that changed nothing, so an update
        // that quietly installed none of the requested packages would otherwise
        // look identical to a successful one — right up until the reboot.
        if !cmd.is_dry_run() && !requested.is_empty() && changes.is_empty() {
            warn!(
                "[immutable] pacman succeeded but the set gained no packages; requested: {}",
                requested.join(" ")
            );
        }
        Ok(changes)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── package names never reach the shell raw (N-5) ───────────────────────

    #[test]
    fn repo_names_are_validated() {
        let ok: Vec<String> = ["firefox", "extra/foo", "lib32-mesa", "gtk+3"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        validate_repo_names(&ok).unwrap();
        for bad in ["x; id", "$(id)", "a b", "-x", "a/b/c", "`id`"] {
            assert!(validate_repo_names(&[bad.to_string()]).is_err(), "{bad}");
        }
    }

    #[test]
    fn pacman_cmds_quote_their_targets() {
        let cmds = pacman_cmds(
            &["/var/tmp/a b.pkg.tar.zst".into()],
            &["x;id".into()],
            false,
        );
        assert!(cmds[0].ends_with("-S 'x;id'"), "{}", cmds[0]);
        assert!(
            cmds[1].ends_with("-U '/var/tmp/a b.pkg.tar.zst'"),
            "{}",
            cmds[1]
        );
    }

    fn devices() -> ImmutableDevices {
        ImmutableDevices {
            root_fs: "/dev/mapper/Crypt-Root".into(),
            usr_fs: "/dev/mapper/Crypt-Usr".into(),
        }
    }

    fn assert_valid_shell(script: &str) {
        if let Ok(status) = std::process::Command::new("sh")
            .arg("-n")
            .arg("-c")
            .arg(script)
            .status()
        {
            assert!(status.success(), "not valid shell:\n{script}");
        }
    }

    #[test]
    fn mount_cmd_mounts_paired_subvols_and_binds_state() {
        let s = mount_set_cmd(&devices(), "42");
        assert!(s.contains("subvol=@deploytix-sets/42/root,rw"));
        assert!(s.contains("subvol=@deploytix-sets/42/usr,rw"));
        assert!(s.contains("subvol=@deploytix-sets/42/etc,rw"));
        assert!(s.contains("/dev/mapper/Crypt-Usr"));
        // /var, /home and /boot are shared via rbind.
        assert!(s.contains("mount --rbind \"/$d\""));
        assert_valid_shell(&s);
    }

    /// Without these binds a package installing into /opt or /srv writes into
    /// the snapshot's own directory, which the boot-time bind mount from @var
    /// then hides — the files are installed but unreachable.
    #[test]
    fn mount_cmd_reproduces_the_writable_bind_paths() {
        let s = mount_set_cmd(&devices(), "42");
        for (source, mount_point) in crate::immutable::WRITABLE_BIND_PATHS {
            assert!(
                s.contains(&format!("mount --bind \"$t{source}\" \"$t{mount_point}\"")),
                "missing writable bind {source} -> {mount_point} in:\n{s}"
            );
        }
        assert_valid_shell(&s);
    }

    #[test]
    fn nothing_on_the_host_is_rooted_in_an_unused_target() {
        // This test process and the rest of the host are rooted at `/`, so a
        // target that nothing is chrooted into must find nothing to stop.
        assert!(processes_rooted_in("/run/deploytix-update/no-such-set").is_empty());
    }

    #[test]
    fn unmount_cmd_is_recursive_and_safe() {
        let s = unmount_set_cmd("42");
        assert!(s.contains("umount -R /run/deploytix-update/42"));
        assert_valid_shell(&s);
    }

    #[test]
    fn pacman_cmds_full_upgrade_vs_repo_names_vs_local_files() {
        // No args → full upgrade.
        assert_eq!(
            pacman_cmds(&[], &[], false),
            vec!["pacman --noprogressbar --color never -Syu"]
        );
        // Repo names → install only: no refresh, no upgrade.
        assert_eq!(
            pacman_cmds(&[], &["vim".to_string(), "git".to_string()], false),
            vec!["pacman --noprogressbar --color never -S vim git"]
        );
        // Local files → -U (no DB sync).
        assert_eq!(
            pacman_cmds(
                &["/var/cache/deploytix-update/a.pkg.tar.zst".to_string()],
                &[],
                false
            ),
            vec![
                "pacman --noprogressbar --color never -U /var/cache/deploytix-update/a.pkg.tar.zst"
            ]
        );
    }

    /// Installing must never refresh the package lists or upgrade what is
    /// already installed: that is only for an explicit system upgrade.
    #[test]
    fn installing_never_upgrades_the_system() {
        let staged = ["/var/cache/deploytix-update/a.pkg.tar.zst".to_string()];
        for c in pacman_cmds(&staged, &["vim".to_string()], false) {
            assert!(!c.contains("-Sy"), "{c}");
            assert!(!c.contains("-Su"), "{c}");
        }
    }

    /// An explicit upgrade (`--aur`) still upgrades, and installs the names in
    /// the same transaction.
    #[test]
    fn an_explicit_upgrade_upgrades_and_installs_together() {
        assert_eq!(
            pacman_cmds(&[], &["vim".to_string()], true),
            vec!["pacman --noprogressbar --color never -Syu vim"]
        );
        assert_eq!(
            pacman_cmds(&[], &[], true),
            vec!["pacman --noprogressbar --color never -Syu"]
        );
    }

    #[test]
    fn only_install_commands_count_as_install_only() {
        for c in pacman_cmds(&[], &["vim".to_string()], false) {
            assert!(is_install_only(&c), "{c}");
        }
        for c in pacman_cmds(&[], &["vim".to_string()], true) {
            assert!(!is_install_only(&c), "{c}");
        }
        for c in pacman_cmds(&["/x/a.pkg.tar.zst".to_string()], &[], false) {
            assert!(!is_install_only(&c), "{c}");
        }
    }

    #[test]
    fn stale_lists_hint_names_the_way_out() {
        let gone = "error: failed retrieving file 'vim-9.1-1-x86_64.pkg.tar.zst' \
                    from mirror : The requested URL returned error: 404";
        assert!(stale_lists_hint(gone).unwrap().contains("system upgrade"));
        assert!(stale_lists_hint("error: target not found: newpkg").is_some());
        assert!(
            stale_lists_hint("error: failed to commit transaction (conflicting files)").is_none()
        );
    }

    /// `--noconfirm` would answer pacman's questions before the console could,
    /// which is how a conflict used to fail the whole update unasked.
    #[test]
    fn pacman_cmds_leave_questions_to_the_console() {
        let staged = ["/var/cache/deploytix-update/a.pkg.tar.zst".to_string()];
        for c in pacman_cmds(&staged, &["vim".to_string()], false) {
            assert!(!c.contains("--noconfirm"), "{c}");
            assert!(c.contains("--color never"), "{c}");
        }
    }

    #[test]
    fn classify_splits_files_from_names() {
        let (files, names) = classify_args(&[
            "vim".to_string(),
            "pkg/deploytix-git-1-x86_64.pkg.tar.zst".to_string(),
        ]);
        assert_eq!(files, vec!["pkg/deploytix-git-1-x86_64.pkg.tar.zst"]);
        assert_eq!(names, vec!["vim"]);
    }

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn pruning_keeps_the_newest_n_and_deletes_the_oldest() {
        let sets = ids(&["1", "2", "3", "4", "5"]);
        // running and keep_id are excluded first, then the newest `keep` of
        // what remains survive.
        assert_eq!(sets_to_prune(&sets, 2, "5", "5"), ids(&["1", "2"]));
        assert!(sets_to_prune(&sets, 10, "5", "5").is_empty());
        assert!(sets_to_prune(&[], 3, "@", "1").is_empty());
    }

    /// The regression: `run_update` read the boot pointer *after* staging the
    /// new set, so `running` was the new set and the actually-booted one fell
    /// into the deletable list. Deleting it makes the next boot fail and
    /// destroys the obvious rollback target.
    #[test]
    fn the_running_set_is_never_pruned_even_when_it_is_old() {
        let sets = ids(&["1", "2", "3", "4", "5"]);
        // Booted on the oldest set, staging the newest, keeping just one.
        let doomed = sets_to_prune(&sets, 1, "1", "5");
        assert!(
            !doomed.contains(&"1".to_string()),
            "the running set must survive pruning, got {doomed:?}"
        );
        assert!(
            !doomed.contains(&"5".to_string()),
            "the staged set must survive"
        );
        assert_eq!(doomed, ids(&["2", "3"]));
    }

    #[test]
    fn the_aur_upgrade_is_opt_in() {
        assert!(!UpdateOptions::default().aur);
    }

    #[test]
    fn dry_run_update_is_safe_and_ordered() {
        // A dry-run must issue the snapshot → mount → pacman → boot-pointer
        // sequence without touching the system.
        let cmd = CommandRunner::new(true);
        run_update(&cmd, &[], &UpdateOptions::default()).unwrap();
    }
}
