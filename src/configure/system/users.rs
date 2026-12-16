//! User creation and management

use crate::config::DeploymentConfig;
use crate::utils::command::CommandRunner;
use crate::utils::error::Result;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use tracing::{info, warn};

/// Create user account
pub fn create_user(
    cmd: &CommandRunner,
    config: &DeploymentConfig,
    install_root: &str,
) -> Result<()> {
    let username = &config.user.name;
    let password = &config.user.password;
    let groups = &config.user.groups;

    info!(
        "Creating user '{}' with groups [{}]",
        username,
        groups.join(", "),
    );

    if cmd.is_dry_run() {
        println!(
            "  [dry-run] Would create user {} with groups {:?}",
            username, groups,
        );
        return Ok(());
    }

    // Build groups string
    let groups_str = groups.join(",");

    let useradd_cmd = build_useradd_command(
        username,
        &groups_str,
        existing_home_ownership(config, install_root, username),
    );
    cmd.run_in_chroot(install_root, &useradd_cmd)?;

    // Set password using chpasswd, passing credentials via a temp file to
    // avoid shell injection when the password contains single quotes or
    // other shell metacharacters.
    run_chpasswd(cmd, install_root, username, password)?;

    // Configure sudoers if user should be sudoer
    if config.user.sudoer {
        configure_sudoers(cmd, install_root)?;
    }

    // Raise nofile ulimit so gamescope-session-plus can set ulimit -n 524288
    configure_ulimits(install_root)?;

    // Ensure ~/.local/bin is in PATH via .bashrc
    configure_bashrc_path(install_root, username)?;

    info!("User {} created successfully", username);
    Ok(())
}

/// Set `user`'s password with chpasswd inside the target.
///
/// The `user:password` line goes through a file rather than the shell
/// command line, so quotes and metacharacters in the password are inert. The
/// file is created 0600 from the start (it used to be written world-readable
/// and chmodded afterwards) and removed whether or not chpasswd succeeds.
fn run_chpasswd(cmd: &CommandRunner, install_root: &str, user: &str, password: &str) -> Result<()> {
    let temp_path = format!("{}/var/tmp/.deploytix_chpasswd", install_root);
    let _ = fs::remove_file(&temp_path);
    crate::utils::secret::write_private(&temp_path, format!("{}:{}\n", user, password))?;
    let result = cmd.run_in_chroot(install_root, "chpasswd < /var/tmp/.deploytix_chpasswd");
    let _ = fs::remove_file(&temp_path);
    result?;
    Ok(())
}

/// Owner of an existing home directory that a recovery install must adopt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HomeOwnership {
    pub uid: u32,
    pub gid: u32,
}

/// Read the owner of `/home/<user>` when this run is preserving an existing
/// home, so the new account can take the UID and GID that already own the
/// files.
///
/// Returns `None` for an ordinary install, or when the directory is not
/// there — in both cases the account is created normally.
fn existing_home_ownership(
    config: &DeploymentConfig,
    install_root: &str,
    username: &str,
) -> Option<HomeOwnership> {
    if !config.disk.recovery.reuse_home {
        return None;
    }

    let home = format!("{}/home/{}", install_root, username);
    let meta = fs::metadata(&home).ok()?;
    let ownership = HomeOwnership {
        uid: meta.uid(),
        gid: meta.gid(),
    };
    if !is_regular_id(ownership.uid) || !is_regular_id(ownership.gid) {
        // A root- or system-owned /home/<user> would give the new account
        // uid 0 (or a system id) and abort the install late, or worse.
        warn!(
            "Recovery install: /home/{} is owned by uid {} / gid {}, which is not a \
             regular user id (below {}); creating the account normally instead. \
             Fix the ownership of the preserved files after the install.",
            username, ownership.uid, ownership.gid, FIRST_REGULAR_ID
        );
        return None;
    }
    info!(
        "Recovery install: adopting uid {} / gid {} from the existing /home/{}",
        ownership.uid, ownership.gid, username
    );
    Some(ownership)
}

/// Lowest uid/gid a recovery install will hand to the adopted account.
const FIRST_REGULAR_ID: u32 = 1000;

fn is_regular_id(id: u32) -> bool {
    id >= FIRST_REGULAR_ID && id != u32::MAX && id != 65534
}

/// Build the `useradd` invocation for this account.
///
/// With an existing home, the account takes over the UID and GID that own
/// the files already there and `-M` keeps useradd from touching the
/// directory. Without that, the new account gets whatever UID happens to be
/// free — usually 1000, so it works by luck on a blank system and silently
/// leaves the user unable to read their own data when it does not.
fn build_useradd_command(
    username: &str,
    groups_str: &str,
    existing: Option<HomeOwnership>,
) -> String {
    // Validation already restricts these to plain account names; quoting is
    // the second line of defence for the root shell this runs in.
    let user = crate::utils::shell::quote(username);
    let groups = crate::utils::shell::quote(groups_str);
    match existing {
        Some(HomeOwnership { uid, gid }) => format!(
            // Reuse the gid if a group already has it; otherwise create the
            // user's group with it. A failing groupadd (name or gid clash)
            // stops here instead of being swallowed.
            "{{ getent group {gid} >/dev/null || groupadd -g {gid} {user}; }} && \
             useradd -M -u {uid} -g {gid} -G {groups} -s /bin/bash {user}",
        ),
        None => format!("useradd -m -G {groups} -s /bin/bash {user}"),
    }
}

/// Write /etc/security/limits.d drop-in to raise the nofile limit.
///
/// gamescope-session-plus calls `ulimit -n 524288`; PAM must allow this.
fn configure_ulimits(install_root: &str) -> Result<()> {
    let limits_dir = format!("{}/etc/security/limits.d", install_root);
    fs::create_dir_all(&limits_dir)?;

    let limits_path = format!("{}/99-deploytix-nofile.conf", limits_dir);
    info!("Writing nofile limits to {}", limits_path);
    fs::write(
        &limits_path,
        "# Deploytix: raise file descriptor limit for gamescope-session-plus\n\
         * soft nofile 524288\n\
         * hard nofile 524288\n",
    )?;

    Ok(())
}

/// Append `~/.local/bin` to PATH in the user's `.bashrc` if not already present.
fn configure_bashrc_path(install_root: &str, username: &str) -> Result<()> {
    let bashrc_path = format!("{}/home/{}/.bashrc", install_root, username);

    let existing = fs::read_to_string(&bashrc_path).unwrap_or_default();

    // Skip if the export is already present
    if existing.contains("$HOME/.local/bin") {
        info!("~/.local/bin PATH export already present in .bashrc");
        return Ok(());
    }

    let snippet = "\n# Add ~/.local/bin to PATH\n\
                    export PATH=\"$HOME/.local/bin${PATH:+:$PATH}\"\n";

    let mut content = existing;
    content.push_str(snippet);
    fs::write(&bashrc_path, content)?;

    info!(
        "Added ~/.local/bin PATH export to /home/{}/.bashrc",
        username
    );
    Ok(())
}

/// Drop-in that grants the wheel group sudo. Behaviour is unchanged from the
/// old in-place edit (NOPASSWD, as the original bash installer did); only the
/// mechanism moved.
const SUDOERS_DROPIN: &str = "/etc/sudoers.d/10-deploytix-wheel";
const SUDOERS_WHEEL_RULE: &str = "%wheel ALL=(ALL:ALL) NOPASSWD: ALL\n";

/// Whether a sudoers file pulls in `/etc/sudoers.d` (`@includedir`, or the
/// older `#includedir` spelling, which is a directive, not a comment).
fn includes_sudoers_d(sudoers: &str) -> bool {
    sudoers.lines().any(|l| {
        let l = l.trim_start();
        l.starts_with("@includedir /etc/sudoers.d") || l.starts_with("#includedir /etc/sudoers.d")
    })
}

/// Configure sudoers for the wheel group.
///
/// Writes a 0440 drop-in under `/etc/sudoers.d` and checks it with
/// `visudo -cf` inside the target, removing it again if the check fails.
/// `/etc/sudoers` itself is no longer rewritten: the old code read it with
/// `unwrap_or_default`, so a read failure replaced it with an empty file, and
/// nothing checked the result. A sudoers that does not include
/// `/etc/sudoers.d` is an error rather than a silent no-op.
fn configure_sudoers(cmd: &CommandRunner, install_root: &str) -> Result<()> {
    use crate::utils::error::DeploytixError;
    info!("Configuring sudoers for wheel group");

    if cmd.is_dry_run() {
        println!(
            "  [dry-run] Would write {} for the wheel group",
            SUDOERS_DROPIN
        );
        return Ok(());
    }

    let sudoers_path = format!("{}/etc/sudoers", install_root);
    let content = fs::read_to_string(&sudoers_path).map_err(|e| {
        DeploytixError::ConfigError(format!(
            "cannot read {sudoers_path} to check that it includes /etc/sudoers.d: {e}"
        ))
    })?;
    if !includes_sudoers_d(&content) {
        return Err(DeploytixError::ConfigError(format!(
            "{sudoers_path} does not include /etc/sudoers.d; not editing it in place. \
             Add `@includedir /etc/sudoers.d` or grant wheel sudo by hand."
        )));
    }

    let dir = format!("{}/etc/sudoers.d", install_root);
    fs::create_dir_all(&dir)?;
    let dropin = format!("{}{}", install_root, SUDOERS_DROPIN);
    crate::utils::secret::write_private(&dropin, SUDOERS_WHEEL_RULE)?;
    fs::set_permissions(&dropin, fs::Permissions::from_mode(0o440))?;

    if let Err(e) = cmd.run_in_chroot(install_root, &format!("visudo -cf {}", SUDOERS_DROPIN)) {
        let _ = fs::remove_file(&dropin);
        return Err(e);
    }
    Ok(())
}

/// Set root password
#[allow(dead_code)]
pub fn set_root_password(cmd: &CommandRunner, password: &str, install_root: &str) -> Result<()> {
    info!("Setting root password");

    if cmd.is_dry_run() {
        println!("  [dry-run] Would set root password");
        return Ok(());
    }

    run_chpasswd(cmd, install_root, "root", password)?;

    Ok(())
}

/// Lock root account (disable root login)
#[allow(dead_code)]
pub fn lock_root_account(cmd: &CommandRunner, install_root: &str) -> Result<()> {
    info!("Locking root account");

    if cmd.is_dry_run() {
        println!("  [dry-run] Would lock root account");
        return Ok(());
    }

    cmd.run_in_chroot(install_root, "passwd -l root")?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sudoers_includedir_detection() {
        assert!(includes_sudoers_d(
            "root ALL=(ALL:ALL) ALL\n@includedir /etc/sudoers.d\n"
        ));
        assert!(includes_sudoers_d("#includedir /etc/sudoers.d\n"));
        assert!(!includes_sudoers_d("## @includedir /etc/sudoers.d\n"));
        assert!(!includes_sudoers_d(""));
    }

    #[test]
    fn useradd_quotes_username_and_groups() {
        let c = build_useradd_command("alice", "wheel,video", None);
        assert_eq!(c, "useradd -m -G wheel,video -s /bin/bash alice");
    }

    #[test]
    fn an_ordinary_install_creates_the_home_directory() {
        let cmd = build_useradd_command("gamer", "wheel,video", None);
        assert_eq!(cmd, "useradd -m -G wheel,video -s /bin/bash gamer");
    }

    /// A recovery install must take the UID and GID that already own the
    /// preserved files, or the user cannot read their own data — and `-M`
    /// keeps useradd from touching the directory that is already there.
    #[test]
    fn a_preserved_home_hands_its_uid_and_gid_to_the_new_account() {
        let cmd = build_useradd_command(
            "gamer",
            "wheel,video",
            Some(HomeOwnership {
                uid: 1007,
                gid: 1007,
            }),
        );
        assert!(cmd.contains("getent group 1007 >/dev/null || groupadd -g 1007 gamer; } &&"));
        assert!(
            !cmd.contains("|| true"),
            "groupadd errors must not be hidden: {}",
            cmd
        );
        assert!(cmd.contains("useradd -M -u 1007 -g 1007 -G wheel,video -s /bin/bash gamer"));
        assert!(
            !cmd.contains("useradd -m"),
            "must not recreate the home: {}",
            cmd
        );
    }

    /// An unusual UID from the old install is carried over verbatim rather
    /// than normalised to 1000.
    #[test]
    fn a_non_default_uid_is_carried_over_verbatim() {
        let cmd = build_useradd_command(
            "gamer",
            "wheel",
            Some(HomeOwnership {
                uid: 2345,
                gid: 1600,
            }),
        );
        assert!(
            cmd.contains("-u 2345 -g 1600"),
            "unexpected command: {}",
            cmd
        );
    }

    #[test]
    fn system_and_root_ids_are_not_adopted() {
        assert!(!is_regular_id(0));
        assert!(!is_regular_id(999));
        assert!(!is_regular_id(65534));
        assert!(is_regular_id(1000));
        assert!(is_regular_id(2345));
    }
}
