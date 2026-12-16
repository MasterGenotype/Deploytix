//! Main installation orchestrator

use crate::cleanup::guards::{Resource, ResourceStack};
use crate::config::{DeploymentConfig, Filesystem, SwapType};
use crate::configure;
use crate::configure::encryption::{
    close_multi_luks, setup_multi_volume_encryption, verify_luks_credential, AdoptSpec, Credential,
    LuksContainer,
};
use crate::configure::keyfiles::{setup_keyfiles_for_volumes, VolumeKeyfile};
use crate::desktop;
use crate::disk::detection::{get_device_info, partition_path};
use crate::disk::existing::{find_home_partition, read_partition_table, HomeMatch};
use crate::disk::formatting::{
    create_btrfs_subvolumes, format_all_partitions, format_boot_partition, format_efi,
    format_partition, format_swap, mount_btrfs_subvolumes,
};
use crate::disk::layouts::{
    compute_layout_from_config, get_luks_partitions, multi_volume_subvolumes, print_layout_summary,
    ComputedLayout, PinnedExtent,
};
use crate::disk::lvm::{self, lv_path, ThinVolumeDef};
use crate::disk::partitioning::apply_partitions;
use crate::install::crypttab::generate_crypttab_multi_volume;
use crate::install::fstab::{
    append_swap_file_entry, generate_fstab_lvm_ab, generate_fstab_lvm_thin,
    generate_fstab_multi_volume, LvmAbFstabParams, LvmThinFstabParams, MultiVolumeFstabParams,
};
use crate::install::packages;
use crate::install::{
    generate_fstab, mount_boot_btrfs_subvolume, mount_partitions, mount_partitions_zfs,
    run_basestrap, unmount_all,
};
use crate::utils::command::{CommandRunner, OperationRecord};
use crate::utils::deps::ensure_dependencies;
use crate::utils::error::{DeploytixError, Result};
use crate::utils::idle;
use crate::utils::prompt::{prompt_password, warn_confirm};
use crate::utils::signal;
use std::fs;
use std::path::PathBuf;
use tracing::{info, warn};

/// Installation target path
pub const INSTALL_ROOT: &str = "/install";

/// Where the post-install extras step persists the merged config.
/// `~/.config/deploytix/last-install.toml`.
fn extras_save_path() -> Result<PathBuf> {
    // Honour XDG_CONFIG_HOME if set, otherwise fall back to ~/.config.
    let base = if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        PathBuf::from(xdg)
    } else if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home).join(".config")
    } else {
        return Err(DeploytixError::ConfigError(
            "neither HOME nor XDG_CONFIG_HOME is set".to_string(),
        ));
    };
    Ok(base.join("deploytix").join("last-install.toml"))
}

/// Persist the merged deployment config (with collected extras) to
/// `last-install.toml`.  Called from phase 5.95 only when the user
/// opts in.
fn save_config_with_extras(config: &DeploymentConfig) -> Result<()> {
    let path = extras_save_path()?;
    config.save_to(&path)?;
    info!("Saved merged config with extras to {}", path.display());
    println!("  → Saved extras config to {}", path.display());
    Ok(())
}

/// Progress callback type for reporting installation progress.
/// Takes a value between 0.0 and 1.0, and a status message describing the current phase.
pub type ProgressCallback = Box<dyn Fn(f32, &str) + Send>;

/// Main installer struct
pub struct Installer {
    config: DeploymentConfig,
    cmd: CommandRunner,
    layout: Option<ComputedLayout>,
    /// LUKS containers for multi-volume encryption (root, usr, var, home)
    luks_containers: Vec<LuksContainer>,
    /// LUKS1 container for /boot (when boot_encryption is enabled)
    luks_boot_container: Option<LuksContainer>,
    /// Keyfiles for automatic unlocking
    keyfiles: Vec<VolumeKeyfile>,
    /// LVM thin volumes for LvmThin layout
    lvm_thin_volumes: Vec<ThinVolumeDef>,
    /// Immutable A/B logical volumes (LVM immutable backend only)
    ab_volumes: Vec<crate::disk::lvm::AbLvDef>,
    /// LUKS container for LVM PV (LvmThin layout)
    luks_lvm_container: Option<LuksContainer>,
    /// Skip interactive confirmation prompt (e.g. when GUI already confirmed)
    skip_confirm: bool,
    /// Optional progress callback for GUI integration
    progress_cb: Option<ProgressCallback>,
    /// Set when this run is a recovery install adopting an existing /home.
    /// Resolved in `prepare()`, before anything is written to the disk.
    recovery: Option<RecoveryPlan>,
    /// Resources this run has opened. Released on drop if the install never
    /// got as far as releasing them itself — see `crate::cleanup::guards`.
    guards: ResourceStack,
}

/// What a recovery install resolved about the existing disk, established in
/// the prepare phase and relied on by every later phase.
///
/// Its existence is the proof that the credential was verified *before*
/// repartitioning: if it could not be verified, `prepare()` fails and no
/// phase that writes to the disk ever runs.
#[derive(Debug)]
struct RecoveryPlan {
    /// The partition being preserved, exactly as it exists on disk.
    home_partition: crate::disk::existing::ExistingPartition,
    /// The credential proven to unlock it (`None` when it is not encrypted).
    credential: Option<Credential>,
}

impl RecoveryPlan {
    /// The adopt instruction for the encryption and keyfile phases.
    fn adopt_spec(&self) -> Option<AdoptSpec> {
        self.credential.as_ref().map(|c| AdoptSpec {
            volume_name: "Home".to_string(),
            credential: c.clone(),
        })
    }
}

/// Which storage backend an install is using.
///
/// Resolved once per run from the config and consulted by every step that
/// cares, rather than re-deriving "which backend" separately at setup,
/// format, mount, fstab and crypttab time.  The variants are ordered by the
/// precedence the config implies: the immutable A/B backend also sets
/// `use_lvm_thin`, and multi-volume LUKS only applies when no volume manager
/// is in play.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Storage {
    /// LVM immutable A/B slots with dm-verity roots.
    LvmAb,
    /// LVM thin provisioning.
    LvmThin,
    /// A LUKS container per volume, on plain partitions.
    MultiLuks,
    /// ZFS pools and datasets.
    Zfs,
    /// Plain partitions: no encryption, no volume manager.
    Plain,
}

/// What a pipeline step does.
///
/// A plain tag rather than a boxed closure: nearly every step needs
/// `&mut self`, which a `Vec<Box<dyn FnMut(&mut Installer)>>` cannot hold
/// without a fight with the borrow checker.  Dispatch happens in
/// `run_step()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepKind {
    Partition,
    StorageSetup,
    StorageFormat,
    StorageMount,
    BaseSystem,
    LocalRepo,
    TkgKernel,
    Fstab,
    Crypttab,
    Swap,
    ConfigureSystem,
    CustomHooks,
    SecureBoot,
    GpuDrivers,
    Desktop,
    Wine,
    Gaming,
    GamescopeUpdate,
    SessionSwitching,
    Yay,
    ZenBrowser,
    IwdFrontend,
    BtrfsTools,
    GrubBtrfs,
    ImmutableLockdown,
    Autostart,
    SysctlGaming,
    SysctlNetwork,
    HandheldQuirks,
    Hhd,
    DeckyLoader,
    Evdevhook2,
    Extras,
    Finalize,
}

/// One entry in the install pipeline: what to run, what to tell the user
/// while it runs, and what fraction of the progress bar it is worth relative
/// to the other steps in the same run.
struct Step {
    kind: StepKind,
    status: &'static str,
    weight: u32,
}

fn step(kind: StepKind, status: &'static str, weight: u32) -> Step {
    Step {
        kind,
        status,
        weight,
    }
}

impl Installer {
    pub fn new(config: DeploymentConfig, dry_run: bool) -> Self {
        Self {
            config,
            cmd: CommandRunner::new(dry_run),
            layout: None,
            luks_containers: Vec::new(),
            luks_boot_container: None,
            keyfiles: Vec::new(),
            lvm_thin_volumes: Vec::new(),
            ab_volumes: Vec::new(),
            luks_lvm_container: None,
            skip_confirm: false,
            progress_cb: None,
            recovery: None,
            guards: ResourceStack::new(dry_run),
        }
    }

    /// Skip the interactive confirmation prompt.
    /// Use this when confirmation has already been obtained (e.g. via GUI).
    #[allow(dead_code)]
    pub fn with_skip_confirm(mut self, skip: bool) -> Self {
        self.skip_confirm = skip;
        self
    }

    /// Set a progress callback for reporting installation progress.
    /// The callback receives a progress value (0.0–1.0) and a status message.
    #[allow(dead_code)]
    pub fn with_progress_callback(mut self, cb: ProgressCallback) -> Self {
        self.progress_cb = Some(cb);
        self
    }

    /// Attach a recording channel to the internal `CommandRunner`.
    /// Every command executed during installation will send an
    /// `OperationRecord` through the channel.  Used by the rehearsal system.
    #[allow(dead_code)]
    pub fn with_recorder(mut self, tx: std::sync::mpsc::Sender<OperationRecord>) -> Self {
        self.cmd = self.cmd.with_recorder(tx);
        self
    }

    /// Attach an interactive policy that reviews pacman / basestrap /
    /// yay invocations before they run, and prompts for extras at the
    /// end of phase 5.
    pub fn with_policy(mut self, policy: crate::utils::interactive::PolicyHandle) -> Self {
        self.cmd = self.cmd.with_policy(policy);
        self
    }

    /// Report progress via the callback, if one is set.
    fn report_progress(&self, progress: f32, status: &str) {
        if let Some(ref cb) = self.progress_cb {
            cb(progress, status);
        }
    }

    /// Run the full installation process
    pub fn run(mut self) -> Result<()> {
        // Install signal handlers so SIGINT/SIGTERM trigger cleanup
        // instead of immediate termination. The guard restores whatever mode
        // was in force before, so a GUI that ran an install gets its
        // first-signal-is-fatal behaviour back afterwards.
        let _signal_mode = signal::install_signal_handlers();

        // Hold off console blanking, X DPMS and elogind's idle/lid actions for
        // the whole run.  Phases 4-6 go many minutes without user input, and a
        // blanked screen mid-`basestrap` reads as a hang — users power-cycle.
        // Skipped for a dry run, which must not touch the host at all.
        let mut _awake = if self.cmd.is_dry_run() {
            None
        } else {
            Some(idle::keep_awake("Installing Artix Linux"))
        };

        info!(
            "Starting Deploytix installation on {} ({} partitions, {} init)",
            self.config.disk.device,
            self.config.disk.partitions.len(),
            self.config.system.init
        );

        // Phase 1: Preparation (no resources to clean up if this fails)
        self.report_progress(0.0, "Preparing installation...");
        self.prepare()?;

        // Run all remaining phases with cleanup guard
        let result = self.run_phases();

        // Run emergency cleanup on any error or if interrupted
        if result.is_err() || signal::is_interrupted() {
            if let Err(ref err) = result {
                eprintln!("\n✗ Installation failed: {}", err);
            }
            eprintln!("  Performing emergency cleanup...");
            self.emergency_cleanup();
        }

        // Re-raise the caught signal so the parent shell sees the
        // correct exit status (e.g. 128 + signal number).
        if signal::is_interrupted() {
            // `reraise()` terminates the process with the default handler, so
            // `Drop` never runs past this point — release explicitly.
            if let Some(ref mut awake) = _awake {
                awake.release();
            }
            signal::reraise();
        }

        result
    }

    /// Which storage backend this run is using.
    ///
    /// The branch order matters and mirrors what the config means: the
    /// immutable A/B backend also sets `use_lvm_thin`, so it has to be asked
    /// about first, and multi-volume LUKS only applies when no volume
    /// manager is in play.
    fn storage(&self) -> Storage {
        if self.config.immutable_lvm_ab() {
            Storage::LvmAb
        } else if self.config.disk.use_lvm_thin {
            Storage::LvmThin
        } else if self.config.disk.encryption {
            Storage::MultiLuks
        } else if self.config.disk.filesystem == Filesystem::Zfs {
            Storage::Zfs
        } else {
            Storage::Plain
        }
    }

    /// The steps this config calls for, in the order they must run.
    ///
    /// This is the pipeline: every conditional in the install is a decision
    /// about whether a step is in this list, and the progress bar is the sum
    /// of the weights of the steps that made it in.  Weights are relative to
    /// each other, not percentages — a run that skips the gaming stack
    /// simply has a smaller total to divide by.
    fn pipeline(&self) -> Vec<Step> {
        let cfg = &self.config;
        let storage = self.storage();
        let mut steps = Vec::new();

        steps.push(step(StepKind::Partition, "Partitioning disk...", 5));

        // The setup step creates the volume manager or the LUKS containers.
        // Plain and ZFS layouts have nothing to set up: they go straight
        // from partitioning to formatting.
        let setup_status = match storage {
            Storage::LvmAb => Some("Setting up LVM immutable A/B provisioning..."),
            Storage::LvmThin => Some("Setting up LVM thin provisioning..."),
            Storage::MultiLuks => Some("Setting up encryption..."),
            Storage::Zfs | Storage::Plain => None,
        };
        if let Some(status) = setup_status {
            steps.push(step(StepKind::StorageSetup, status, 7));
        }

        steps.push(step(
            StepKind::StorageFormat,
            match storage {
                Storage::LvmAb => "Formatting A/B slot volumes...",
                Storage::LvmThin => "Formatting LVM volumes...",
                Storage::MultiLuks => "Formatting encrypted partitions...",
                Storage::Zfs => "Formatting partitions and creating ZFS pools...",
                Storage::Plain => "Formatting partitions...",
            },
            6,
        ));
        steps.push(step(
            StepKind::StorageMount,
            match storage {
                Storage::LvmAb => "Mounting slot A for installation...",
                Storage::LvmThin => "Mounting LVM volumes...",
                Storage::MultiLuks => "Mounting encrypted partitions...",
                Storage::Zfs => "Creating ZFS datasets and mounting...",
                Storage::Plain => "Mounting partitions...",
            },
            2,
        ));

        steps.push(step(
            StepKind::BaseSystem,
            "Installing base system (this may take a while)...",
            22,
        ));

        // Hand the local [deploytix] repo to the system being installed, so it
        // can install another machine later. Placed here because basestrap has
        // just created the target's pacman.conf and every in-chroot pacman
        // invocation from this point on should be able to see the repo.
        steps.push(step(
            StepKind::LocalRepo,
            "Installing the local package repository...",
            1,
        ));

        // The linux-tkg kernel's position is load-bearing, and is why this is
        // not a post-install extra like Warp Terminal.  It has to land before
        // ConfigureSystem, which is where `mkinitcpio -P` picks up the
        // kernel's own preset and, more importantly, where grub-mkconfig runs
        // for the only time: Finalize re-runs mkinitcpio but never
        // grub-mkconfig, and the pacman hook that would otherwise catch a
        // late kernel (create_grub_reinstall_hook) is only installed on
        // encrypted or LVM-thin layouts.  Installed any later on a plain
        // layout, the kernel would get an initramfs and no boot entry.
        //
        // The package's own post-install hook runs mkinitcpio here against a
        // mkinitcpio.conf deploytix has not customised yet; that image is
        // discarded by the `mkinitcpio -P` runs in ConfigureSystem and
        // Finalize.
        if cfg.packages.install_tkg_kernel {
            steps.push(step(
                StepKind::TkgKernel,
                "Installing linux-tkg kernel...",
                3,
            ));
        }

        steps.push(step(StepKind::Fstab, "Generating fstab...", 5));

        let crypttab_status = match storage {
            Storage::MultiLuks => Some("Setting up keyfiles and crypttab..."),
            Storage::LvmThin | Storage::LvmAb => Some("Setting up LVM crypttab..."),
            Storage::Zfs | Storage::Plain => None,
        };
        if let Some(status) = crypttab_status {
            steps.push(step(StepKind::Crypttab, status, 2));
        }

        if cfg.disk.swap_type != SwapType::Partition {
            steps.push(step(StepKind::Swap, "Configuring swap...", 3));
        }

        steps.push(step(StepKind::ConfigureSystem, "Configuring system...", 10));

        // Encrypted layouts need their unlock hooks; the LVM immutable A/B
        // backend needs the verity-ab hook even when it is unencrypted.
        if cfg.disk.encryption || storage == Storage::LvmAb {
            steps.push(step(StepKind::CustomHooks, "Installing custom hooks...", 3));
        }

        if cfg.system.secureboot {
            steps.push(step(StepKind::SecureBoot, "Setting up SecureBoot...", 1));
        }

        // GPU drivers go in before the desktop environment.
        if !cfg.packages.gpu_drivers.is_empty() {
            steps.push(step(StepKind::GpuDrivers, "Installing GPU drivers...", 1));
        }

        steps.push(step(
            StepKind::Desktop,
            "Installing desktop environment...",
            3,
        ));

        if cfg.packages.install_wine {
            steps.push(step(
                StepKind::Wine,
                "Installing Wine compatibility packages...",
                2,
            ));
        }

        if cfg.packages.install_gaming {
            steps.push(step(StepKind::Gaming, "Installing gaming packages...", 2));
            steps.push(step(
                StepKind::GamescopeUpdate,
                "Installing gamescope update utility...",
                1,
            ));
        }

        if cfg.packages.install_session_switching {
            steps.push(step(
                StepKind::SessionSwitching,
                "Installing session switching scripts...",
                1,
            ));
        }

        // yay needs the user account, so it follows the gaming stack; the two
        // AUR packages below need yay.
        if cfg.packages.install_yay {
            steps.push(step(
                StepKind::Yay,
                "Building and installing yay AUR helper...",
                1,
            ));

            if cfg.packages.install_zen_browser {
                steps.push(step(
                    StepKind::ZenBrowser,
                    "Installing Zen Browser (AUR)...",
                    1,
                ));
            }

            if cfg.network.backend == crate::config::NetworkBackend::Iwd {
                steps.push(step(
                    StepKind::IwdFrontend,
                    "Installing iwd GUI frontend (AUR)...",
                    1,
                ));
            }
        }

        if cfg.packages.install_btrfs_tools {
            steps.push(step(
                StepKind::BtrfsTools,
                "Installing btrfs snapshot tools (snapper, btrfs-assistant)...",
                1,
            ));
        }

        // grub-btrfs must run after the bootloader step (the 91-patch hook is
        // then in place to patch the generator during this pacman
        // transaction) and before Finalize's `mkinitcpio -P` (which needs the
        // package's grub-btrfs-overlayfs hook installed).
        if cfg.packages.install_grub_btrfs {
            steps.push(step(
                StepKind::GrubBtrfs,
                "Installing grub-btrfs (snapshot boot support)...",
                1,
            ));
        }

        // Immutable root — a friendly interactive nudge toward
        // `deploytix update`.  Enforcement is the read-only /usr mount; a
        // pacman hook would break basestrap/pacman -r image builds and
        // deploys.
        if cfg.packages.immutable_root {
            steps.push(step(
                StepKind::ImmutableLockdown,
                "Installing immutable-root shell nudge...",
                1,
            ));
        }

        // Unconditional, and after user creation.
        steps.push(step(
            StepKind::Autostart,
            "Installing user autostart entries...",
            1,
        ));

        if cfg.packages.sysctl_gaming_tweaks {
            steps.push(step(
                StepKind::SysctlGaming,
                "Applying gaming sysctl performance settings...",
                1,
            ));
        }

        if cfg.packages.sysctl_network_performance {
            steps.push(step(
                StepKind::SysctlNetwork,
                "Applying network performance sysctl settings...",
                1,
            ));
        }

        // Ahead of HHD deliberately: the rules govern how the controllers
        // bind and whether their hidraw nodes are reachable, which is what
        // HHD builds its emulated pad on top of.
        steps.push(step(
            StepKind::HandheldQuirks,
            "Applying handheld controller quirks...",
            1,
        ));

        if cfg.packages.install_hhd {
            steps.push(step(
                StepKind::Hhd,
                "Installing Handheld Daemon (HHD)...",
                1,
            ));
        }

        if cfg.packages.install_decky_loader {
            steps.push(step(StepKind::DeckyLoader, "Installing Decky Loader...", 1));
        }

        if cfg.packages.install_evdevhook2 {
            steps.push(step(StepKind::Evdevhook2, "Installing evdevhook2...", 1));
        }

        steps.push(step(StepKind::Extras, "Installing extra packages...", 2));
        steps.push(step(StepKind::Finalize, "Finalizing installation...", 4));

        steps
    }

    /// Perform one step.
    ///
    /// Steps that depend on the storage backend ask `storage()` here, once,
    /// rather than each having its own copy of the "which backend" ladder.
    fn run_step(&mut self, kind: StepKind) -> Result<()> {
        match kind {
            StepKind::Partition => self.partition_disk(),

            StepKind::StorageSetup => {
                let result = match self.storage() {
                    Storage::LvmAb | Storage::LvmThin => self.setup_lvm_thin(),
                    Storage::MultiLuks => self.setup_multi_volume_encryption(),
                    Storage::Zfs | Storage::Plain => Ok(()),
                };
                // Register whatever the step opened, including on the failure
                // path: a setup that got halfway still left containers open.
                self.track_open_resources();
                result
            }

            StepKind::StorageFormat => match self.storage() {
                Storage::LvmAb => self.format_lvm_ab_volumes(),
                Storage::LvmThin => self.format_lvm_volumes(),
                Storage::MultiLuks => self.format_multi_volume_partitions(),
                // ZFS formats its non-ZFS partitions (EFI, swap, boot) here;
                // the pools and datasets come with the mount step.
                Storage::Zfs | Storage::Plain => self.format_partitions(),
            },

            StepKind::StorageMount => {
                // Registered before the mounts happen, not after: a mount step
                // that fails partway has still mounted something.
                self.guards
                    .register(Resource::MountTree(INSTALL_ROOT.to_string()));
                match self.storage() {
                    Storage::LvmAb => self.mount_lvm_ab_volumes(),
                    Storage::LvmThin => self.mount_lvm_volumes(),
                    Storage::MultiLuks => self.mount_multi_volume_partitions(),
                    Storage::Zfs => self.mount_partitions_zfs(),
                    Storage::Plain => self.mount_partitions(),
                }
            }

            StepKind::BaseSystem => self.install_base_system(),

            StepKind::LocalRepo => {
                crate::install::install_local_repo_into_target(&self.cmd, INSTALL_ROOT)
            }

            StepKind::TkgKernel => {
                packages::install_tkg_kernel(&self.cmd, &self.config, INSTALL_ROOT)
            }

            StepKind::Fstab => {
                match self.storage() {
                    Storage::LvmAb => self.generate_fstab_lvm_ab()?,
                    Storage::LvmThin => self.generate_fstab_lvm_thin()?,
                    Storage::MultiLuks => self.generate_fstab_multi_volume()?,
                    Storage::Zfs | Storage::Plain => self.generate_fstab()?,
                }

                // The swap file is created for every layout that asks for one
                // (the Swap step runs on any non-partition swap type), so its
                // fstab entry belongs to every layout too.  It used to be
                // appended only in the plain branch, which meant an
                // encrypted, LVM-thin or immutable A/B install built and
                // `mkswap`ed a multi-gigabyte file that nothing ever swapped
                // on — and, with hibernation enabled, wrote a
                // `resume=`/`resume_offset=` pointing into it.
                if self.config.disk.swap_type == SwapType::FileZram {
                    append_swap_file_entry(&self.config, INSTALL_ROOT)?;
                }
                Ok(())
            }

            StepKind::Crypttab => match self.storage() {
                Storage::MultiLuks => {
                    self.setup_keyfiles()?;
                    self.generate_crypttab_multi_volume()
                }
                Storage::LvmThin | Storage::LvmAb => {
                    if self.config.disk.boot_encryption {
                        self.setup_lvm_thin_keyfiles()?;
                    }
                    self.generate_crypttab_lvm_thin()
                }
                Storage::Zfs | Storage::Plain => Ok(()),
            },

            StepKind::Swap => self.configure_swap(),
            StepKind::ConfigureSystem => self.configure_system(),
            StepKind::CustomHooks => self.install_custom_hooks(),
            StepKind::SecureBoot => self.setup_secureboot(),
            StepKind::GpuDrivers => self.install_gpu_drivers(),
            StepKind::Desktop => self.install_desktop(),
            StepKind::Wine => self.install_wine_packages(),
            StepKind::Gaming => self.install_gaming_packages(),
            StepKind::GamescopeUpdate => self.install_gamescope_update(),
            StepKind::SessionSwitching => self.install_session_switching(),
            StepKind::Yay => self.install_yay(),
            StepKind::ZenBrowser => self.install_zen_browser(),
            StepKind::IwdFrontend => self.install_iwd_frontend(),
            StepKind::BtrfsTools => self.install_btrfs_tools(),
            StepKind::GrubBtrfs => self.install_grub_btrfs(),

            StepKind::ImmutableLockdown => {
                crate::immutable::lockdown::install(&self.cmd, INSTALL_ROOT)?;
                // Boot-wipe policy for disk-backed /tmp (@tmp).
                crate::immutable::tmp::install_tmpfiles(&self.cmd, INSTALL_ROOT)
            }

            StepKind::Autostart => self.install_autostart_entries(),
            StepKind::SysctlGaming => self.install_sysctl_gaming(),
            StepKind::SysctlNetwork => self.install_sysctl_network_performance(),

            StepKind::HandheldQuirks => {
                configure::handheld_quirks::install(&self.cmd, &self.config, INSTALL_ROOT)
            }

            StepKind::Hhd => {
                self.install_hhd()?;
                self.enable_fresh_service("hhd")
            }

            StepKind::DeckyLoader => {
                self.install_decky_loader()?;
                self.enable_fresh_service("plugin_loader")
            }

            StepKind::Evdevhook2 => {
                self.install_evdevhook2()?;
                self.enable_fresh_service("evdevhook2")
            }

            StepKind::Extras => self.run_extras_phase(),
            StepKind::Finalize => self.finalize(),
        }
    }

    /// Track every LUKS container and volume group this run currently has
    /// open, so that dropping the installer releases them.
    ///
    /// Reads the installer's own state rather than being told what to track:
    /// the setup steps already record what they opened, and a second list
    /// would only be a list that could disagree with the first.
    fn track_open_resources(&mut self) {
        let names: Vec<String> = self
            .luks_containers
            .iter()
            .chain(self.luks_boot_container.iter())
            .chain(self.luks_lvm_container.iter())
            .map(|c| c.mapper_name.clone())
            .collect();
        for name in names {
            self.guards.register(Resource::Luks(name));
        }
        if self.config.disk.use_lvm_thin {
            self.guards
                .register(Resource::VolumeGroup(self.config.disk.lvm_vg_name.clone()));
        }
    }

    /// Enable a service whose definition this run just wrote.
    ///
    /// The s6 repository has to be synced first so the enable can see a
    /// definition that did not exist when the base system was installed; for
    /// every other init system the sync is a no-op.
    fn enable_fresh_service(&self, name: &str) -> Result<()> {
        configure::services::sync_service_repository(
            &self.cmd,
            &self.config.system.init,
            INSTALL_ROOT,
        )?;
        configure::services::enable_service(&self.cmd, &self.config.system.init, name, INSTALL_ROOT)
    }

    /// Run all installation phases after preparation.
    /// Separated from `run()` so that `emergency_cleanup()` can be called on failure.
    ///
    /// The pipeline is feature-driven rather than layout-driven: `pipeline()`
    /// decides which steps this config calls for, and this loop runs them.
    /// Progress is the running sum of the weights of the steps that made the
    /// list, mapped into the range `prepare()` left over.
    fn run_phases(&mut self) -> Result<()> {
        let steps = self.pipeline();
        let total: u32 = steps.iter().map(|s| s.weight).sum();

        // `prepare()` owns the first tenth of the bar.
        const PREPARE_SHARE: f32 = 0.10;

        let mut done = 0u32;
        for step in &steps {
            let progress = PREPARE_SHARE + (1.0 - PREPARE_SHARE) * (done as f32 / total as f32);
            self.report_progress(progress, step.status);
            self.run_step(step.kind)?;
            done += step.weight;
        }

        // Finalize unmounted the filesystems and closed the containers
        // deliberately; there is nothing left for the guards to release.
        self.guards.disarm();

        self.report_progress(1.0, "Installation complete");
        info!(
            "Installation to {} finished successfully",
            self.config.disk.device
        );
        println!("\n✓ Installation completed successfully!");
        println!("  You can now reboot into your new Artix Linux system.");

        Ok(())
    }

    /// Best-effort emergency cleanup when installation fails or is interrupted.
    /// Unmounts filesystems, deactivates LVM, kills orphaned cryptsetup
    /// processes, and closes LUKS devices (including temporary ones left
    /// behind by interrupted `cryptsetup luksFormat` operations).
    ///
    /// Uses `force_run()` so commands execute even when the interrupt flag
    /// is set.  All errors are logged but otherwise ignored.
    fn emergency_cleanup(&mut self) {
        use tracing::warn;

        info!(
            "Emergency cleanup: releasing all resources on {}",
            INSTALL_ROOT
        );

        // 1. Unmount all filesystems under INSTALL_ROOT (deepest first)
        if let Ok(mounts) = fs::read_to_string("/proc/mounts") {
            // At or under INSTALL_ROOT only: a bare prefix match would also
            // take a sibling such as /installer.
            let mut mount_points = crate::cleanup::mounts_under(&mounts, INSTALL_ROOT);

            mount_points.sort_by_key(|b| std::cmp::Reverse(b.matches('/').count()));

            for mp in &mount_points {
                let mp = mp.as_str();
                info!("Emergency cleanup: unmounting {}", mp);
                if self.cmd.force_run("umount", &[mp]).is_err() {
                    // Try lazy unmount as fallback
                    if let Err(e) = self.cmd.force_run("umount", &["-l", mp]) {
                        warn!("Emergency cleanup: failed to unmount {}: {}", mp, e);
                    }
                }
            }
        }

        // 2. Deactivate LVM volume group if it was created
        if self.config.disk.use_lvm_thin {
            let vg_name = &self.config.disk.lvm_vg_name;
            info!("Emergency cleanup: deactivating VG {}", vg_name);
            if let Err(e) = self.cmd.force_run("vgchange", &["-an", vg_name]) {
                warn!(
                    "Emergency cleanup: failed to deactivate VG {}: {}",
                    vg_name, e
                );
            }
        }

        // 3. Kill any orphaned cryptsetup processes (e.g. luksFormat with
        //    integrity still writing tags).  These hold dm mappings open.
        Self::kill_orphaned_cryptsetup();

        // 4. Close all LUKS and temporary-cryptsetup dm mappings.
        //    Enumerate /dev/mapper for both Crypt-* (deploytix-created)
        //    and temporary-cryptsetup-* (cryptsetup internal).
        let mapper_dir = std::path::Path::new("/dev/mapper");
        if let Ok(entries) = fs::read_dir(mapper_dir) {
            let mut names: Vec<String> = entries
                .filter_map(|e| e.ok())
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    // Only mappings on the target disk: the host's own
                    // Crypt-Root on a deploytix-installed machine shares the
                    // naming scheme and must not be force-closed.
                    if (name.starts_with("Crypt-") || name.starts_with("temporary-cryptsetup-"))
                        && crate::cleanup::owns_mapping(&name, Some(&self.config.disk.device))
                    {
                        Some(name)
                    } else {
                        None
                    }
                })
                .collect();

            // Sort reverse so inner volumes close before outer ones
            // (e.g. Crypt-LVM before Crypt-LVM_dif, temp before temp_dif)
            names.sort();
            names.reverse();

            for name in names {
                info!("Emergency cleanup: closing {}", name);
                if let Err(e) = self.cmd.force_run("cryptsetup", &["close", &name]) {
                    warn!("Emergency cleanup: failed to close {}: {}", name, e);
                }
            }
        }

        // This rescan is strictly more thorough than the tracked resources
        // (it also catches cryptsetup's own temporary mappings), so there is
        // nothing left for the guards to do on drop.
        self.guards.disarm();

        info!("Emergency cleanup complete");
    }

    /// Kill orphaned `cryptsetup` processes (e.g. a `luksFormat --integrity`
    /// that is still writing wipe-tags after the parent was interrupted).
    /// These processes prevent dm mappings from being closed.
    fn kill_orphaned_cryptsetup() {
        use tracing::warn;

        // Read /proc to find cryptsetup processes whose parent is init (PPID=1),
        // indicating they were orphaned when deploytix was interrupted.
        let Ok(proc_entries) = fs::read_dir("/proc") else {
            return;
        };

        for entry in proc_entries.filter_map(|e| e.ok()) {
            let pid_str = entry.file_name().to_string_lossy().to_string();
            let Ok(pid) = pid_str.parse::<u32>() else {
                continue;
            };

            // Read the command line
            let cmdline_path = format!("/proc/{}/cmdline", pid);
            let Ok(cmdline) = fs::read_to_string(&cmdline_path) else {
                continue;
            };

            // Check if this is a cryptsetup process (cmdline is NUL-separated)
            if !cmdline.starts_with("cryptsetup\0") && !cmdline.starts_with("cryptsetup ") {
                continue;
            }

            // Check if orphaned (PPID == 1)
            let stat_path = format!("/proc/{}/stat", pid);
            let Ok(stat) = fs::read_to_string(&stat_path) else {
                continue;
            };
            // Format: pid (comm) state ppid ...
            // Find PPID after the closing paren of comm
            if let Some(after_comm) = stat.rfind(')') {
                let fields: Vec<&str> = stat[after_comm + 1..].split_whitespace().collect();
                // fields[0] = state, fields[1] = ppid
                if fields.len() >= 2 && fields[1] == "1" {
                    info!(
                        "Emergency cleanup: killing orphaned cryptsetup process (PID {})",
                        pid
                    );
                    unsafe {
                        libc::kill(pid as i32, libc::SIGTERM);
                    }
                    // Give it a moment to exit
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    // Force-kill if still alive
                    if std::path::Path::new(&format!("/proc/{}", pid)).exists() {
                        warn!(
                            "Emergency cleanup: SIGTERM failed, sending SIGKILL to PID {}",
                            pid
                        );
                        unsafe {
                            libc::kill(pid as i32, libc::SIGKILL);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                }
            }
        }
    }

    /// Prepare for installation
    fn prepare(&mut self) -> Result<()> {
        info!(
            "[Phase 1/6] Preparing installation for {}",
            self.config.disk.device
        );

        // Check host system dependencies
        self.report_progress(0.02, "Checking host dependencies...");
        ensure_dependencies(
            &self.cmd,
            &self.config.disk.filesystem,
            &self.config.disk.boot_filesystem,
            self.config.disk.encryption,
            self.config.disk.use_lvm_thin,
            &self.config.system.bootloader,
            self.config.immutable_lvm_ab(),
        )?;

        // Binaries being present says nothing about the kernel behind them.
        // lvcreate/cryptsetup/veritysetup are front-ends: they run, then fail at
        // the ioctl when the running kernel has no such device-mapper target.
        // That failure lands in phase 2, after the disk is partitioned, so the
        // check belongs here — before partition_disk() at 0.10.
        crate::utils::deps::ensure_kernel_dm_targets(
            &self.cmd,
            self.config.disk.encryption,
            self.config.disk.integrity,
            self.config.disk.use_lvm_thin,
            self.config.immutable_lvm_ab(),
        )?;

        // linux-tkg replaces linux-zen, so an install that cannot reach the
        // release must fail here — before partition_disk() at 0.10 — rather
        // than after basestrap, where the disk is already gone and there is no
        // stock kernel to fall back to.
        self.preflight_tkg_kernel()?;

        // Refuse a disk that is in use: mounted (the live root included),
        // holding active swap, or backing a mounted dm-crypt/LVM device.
        // Repartitioning it would destroy the running system or another
        // mounted filesystem. A leftover mount from an earlier failed run is
        // the common case, so point at `deploytix cleanup`.
        let users = crate::disk::detection::device_users(&self.config.disk.device);
        if !users.is_empty() {
            return Err(crate::utils::error::DeploytixError::DeviceMounted(format!(
                "{} is in use and will not be repartitioned:\n  {}\n\
                 Unmount it first (for a leftover install, run `deploytix cleanup`), \
                 or pick another disk.",
                self.config.disk.device,
                users.join("\n  ")
            )));
        }

        // Get device info and compute layout
        let device_info = get_device_info(&self.config.disk.device)?;
        let disk_mib = device_info.size_mib();

        info!(
            "Target disk: {} ({}, {} MiB)",
            self.config.disk.device,
            device_info.model.as_deref().unwrap_or("Unknown"),
            disk_mib
        );

        // Compute partition layout (features are applied as layers)
        let mut layout = compute_layout_from_config(&self.config.disk, disk_mib)?;

        // Recovery install: resolve the existing /home and prove we can open
        // it, then pin it in the layout. All of this happens before the
        // confirmation prompt and long before partition_disk() runs — a
        // credential that only fails later would leave the disk already
        // repartitioned and the data gone.
        if self.config.disk.recovery.reuse_home {
            self.recovery = Some(self.resolve_recovery(&mut layout)?);
        }

        print_layout_summary(&layout);
        self.layout = Some(layout);

        // Confirm with user
        let warning = match &self.recovery {
            Some(plan) => format!(
                "This will ERASE ALL DATA on {} EXCEPT the existing HOME partition \
                 ({}). This operation cannot be undone!",
                self.config.disk.device, plan.home_partition.node,
            ),
            None => format!(
                "This will ERASE ALL DATA on {}. This operation cannot be undone!",
                self.config.disk.device
            ),
        };

        if !self.cmd.is_dry_run() && !self.skip_confirm && !warn_confirm(&warning)? {
            return Err(crate::utils::error::DeploytixError::UserCancelled);
        }

        // Create installation directory
        if !self.cmd.is_dry_run() {
            std::fs::create_dir_all(INSTALL_ROOT)?;
        }

        Ok(())
    }

    /// Resolve the existing /home for a recovery install and pin it in the
    /// layout.
    ///
    /// Four things have to hold before this run may touch the disk:
    /// the existing table has a single unambiguous HOME partition; its
    /// filesystem matches what the config asks for; the supplied credential
    /// opens it; and the layout can be written without any other partition
    /// landing on top of it (enforced when the sfdisk script is built).
    fn resolve_recovery(&self, layout: &mut ComputedLayout) -> Result<RecoveryPlan> {
        let device = &self.config.disk.device;
        info!(
            "Recovery install: reading the existing partition table on {}",
            device
        );

        let table = read_partition_table(device)?;

        let home = match find_home_partition(&table) {
            HomeMatch::Found(p) => p.clone(),
            HomeMatch::NotFound => {
                return Err(DeploytixError::ValidationError(format!(
                    "recovery.reuse_home: no HOME partition exists on {}. Run \
                     `deploytix inspect {}` to see the current table.",
                    device, device
                )))
            }
            HomeMatch::Ambiguous(candidates) => {
                let nodes: Vec<&str> = candidates.iter().map(|p| p.node.as_str()).collect();
                return Err(DeploytixError::ValidationError(format!(
                    "recovery.reuse_home: {} partitions on {} are named HOME ({}). \
                     Refusing to guess which one to preserve.",
                    candidates.len(),
                    device,
                    nodes.join(", "),
                )));
            }
        };

        info!(
            "Recovery install: preserving {} ({} sectors at {}, {})",
            home.node,
            home.size_sectors,
            home.start_sector,
            home.fs_type.as_deref().unwrap_or("no filesystem signature"),
        );

        // Verify the credential now, while the disk is still intact.
        let credential = if self.config.disk.encryption {
            if !home.is_luks() {
                return Err(DeploytixError::ValidationError(format!(
                    "recovery.reuse_home: {} is {}, but this install is encrypted. \
                     The existing home is not a LUKS container and cannot be adopted.",
                    home.node,
                    home.fs_type.as_deref().unwrap_or("unformatted"),
                )));
            }
            Some(self.resolve_home_credential(&home.node)?)
        } else {
            // Unencrypted: the filesystem must already match, since the
            // partition will be mounted as-is rather than formatted.
            let expected = self.config.disk.filesystem.to_string();
            match home.fs_type.as_deref() {
                Some(found) if found.eq_ignore_ascii_case(&expected) => {}
                other => {
                    return Err(DeploytixError::ValidationError(format!(
                        "recovery.reuse_home: {} holds {}, but the config asks for {}. \
                         The preserved home is never reformatted, so the filesystems \
                         must match.",
                        home.node,
                        other.unwrap_or("no recognisable filesystem"),
                        expected,
                    )))
                }
            }
            None
        };

        // Pin the layout's /home entry to the extent that already exists, so
        // sfdisk rewrites that table entry unchanged.
        let home_part = layout
            .partitions
            .iter_mut()
            .find(|p| p.mount_point.as_deref() == Some("/home"))
            .ok_or_else(|| {
                DeploytixError::ConfigError(
                    "recovery.reuse_home: the computed layout has no /home partition".to_string(),
                )
            })?;

        if home_part.number != home.number {
            return Err(DeploytixError::ValidationError(format!(
                "recovery.reuse_home: the existing HOME is partition {} but this \
                 layout places /home at partition {}. Adjust disk.partitions so the \
                 ordering matches the disk, or reinstall without reuse_home.",
                home.number, home_part.number,
            )));
        }

        home_part.pinned = Some(PinnedExtent {
            start_sector: home.start_sector,
            size_sectors: home.size_sectors,
            part_uuid: home.part_uuid.clone(),
        });
        let home_subvolume = home_part.subvolume_name.clone();

        // Look inside before anything is rewritten: the filesystem must be
        // the one this install will mount, and on btrfs the subvolume it
        // will mount must already exist. Otherwise the install would fail at
        // mount time after the rest of the disk was reformatted, or — for a
        // btrfs home without @home — create an empty @home over the user's
        // files and report success.
        self.check_preserved_home(&home.node, credential.as_ref(), home_subvolume.as_deref())?;

        Ok(RecoveryPlan {
            home_partition: home,
            credential,
        })
    }

    /// Check what a recovery install is about to adopt: open the existing
    /// home read-only (unlocking it with the verified credential when it is
    /// encrypted), confirm its filesystem is the configured one, and on btrfs
    /// that `subvolume` exists at the top level. Everything is closed again
    /// before returning, whatever the outcome.
    fn check_preserved_home(
        &self,
        node: &str,
        credential: Option<&Credential>,
        subvolume: Option<&str>,
    ) -> Result<()> {
        let expected = self.config.disk.filesystem.to_string();
        if self.cmd.is_dry_run() {
            println!(
                "  [dry-run] Would open {} read-only and check it holds {}{}",
                node,
                expected,
                subvolume
                    .map(|s| format!(" with subvolume {}", s))
                    .unwrap_or_default()
            );
            return Ok(());
        }

        const CHECK_MAPPER: &str = "deploytix-recovery-check";
        let device = match credential {
            Some(cred) => {
                let out = crate::configure::encryption::run_cryptsetup(
                    &["open", "--readonly", node, CHECK_MAPPER],
                    cred,
                    "cryptsetup open --readonly",
                )?;
                if !out.status.success() {
                    return Err(DeploytixError::CommandFailed {
                        command: "cryptsetup open --readonly".to_string(),
                        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
                    });
                }
                format!("/dev/mapper/{}", CHECK_MAPPER)
            }
            None => node.to_string(),
        };

        let checked = (|| -> Result<()> {
            let found = self
                .cmd
                .run("blkid", &["-p", "-o", "value", "-s", "TYPE", &device])
                .ok()
                .flatten()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            if !found.eq_ignore_ascii_case(&expected) {
                return Err(DeploytixError::ValidationError(format!(
                    "recovery.reuse_home: the existing home on {} holds {}, but the \
                     config asks for {}. The preserved home is never reformatted, so \
                     the filesystems must match. Nothing has been changed on the disk.",
                    node,
                    if found.is_empty() {
                        "no recognisable filesystem"
                    } else {
                        found.as_str()
                    },
                    expected,
                )));
            }

            let Some(subvol) = subvolume else {
                return Ok(());
            };
            if self.config.disk.filesystem != Filesystem::Btrfs {
                return Ok(());
            }
            let mnt = crate::utils::paths::runtime_path(&format!(
                "recovery-check-{}",
                std::process::id()
            ));
            fs::create_dir_all(&mnt)?;
            let mounted = self.cmd.run(
                "mount",
                &["-t", "btrfs", "-o", "ro,subvolid=5", &device, &mnt],
            );
            let has_subvol = mounted.is_ok()
                && self
                    .cmd
                    .run(
                        "btrfs",
                        &["subvolume", "show", &format!("{}/{}", mnt, subvol)],
                    )
                    .is_ok();
            if mounted.is_ok() {
                let _ = self.cmd.run("umount", &[&mnt]);
            }
            let _ = fs::remove_dir(&mnt);
            mounted?;
            if !has_subvol {
                return Err(DeploytixError::ValidationError(format!(
                    "recovery.reuse_home: the existing btrfs home on {} has no {} \
                     subvolume (it was probably installed with subvolumes off). \
                     Adopting it would mount a new, empty {} over your files. \
                     Nothing has been changed on the disk.",
                    node, subvol, subvol
                )));
            }
            Ok(())
        })();

        if credential.is_some() {
            let _ = self.cmd.run("cryptsetup", &["close", CHECK_MAPPER]);
        }
        checked
    }

    /// Obtain a credential that demonstrably opens the existing HOME
    /// container: the configured keyfile, else a prompted passphrase.
    fn resolve_home_credential(&self, node: &str) -> Result<Credential> {
        let recovery = &self.config.disk.recovery;

        if let Some(path) = &recovery.home_keyfile {
            let credential = Credential::Keyfile(path.clone());
            match verify_luks_credential(&self.cmd, node, &credential) {
                Ok(()) => return Ok(credential),
                Err(e) if !recovery.allow_passphrase_fallback => return Err(e),
                Err(e) => warn!("{} — falling back to a passphrase prompt", e),
            }
        }

        if !recovery.allow_passphrase_fallback {
            return Err(DeploytixError::ValidationError(format!(
                "recovery.reuse_home: no credential available for {} \
                 (set recovery.home_keyfile or allow_passphrase_fallback)",
                node
            )));
        }

        // In dry-run there is nothing to unlock and nothing to prompt for.
        if self.cmd.is_dry_run() {
            return Ok(Credential::Passphrase(String::new()));
        }

        let passphrase = prompt_password(
            &format!("Passphrase for the existing home container ({})", node),
            false,
        )?;
        let credential = Credential::Passphrase(passphrase);
        verify_luks_credential(&self.cmd, node, &credential)?;
        Ok(credential)
    }

    /// Partition the disk
    fn partition_disk(&self) -> Result<()> {
        let layout = self.layout.as_ref().unwrap();
        info!(
            "[Phase 2/6] Partitioning {} ({} data partitions)",
            self.config.disk.device,
            self.config.disk.partitions.len()
        );
        apply_partitions(&self.cmd, &self.config.disk.device, layout)?;
        Ok(())
    }

    /// Format partitions
    fn format_partitions(&self) -> Result<()> {
        info!(
            "[Phase 2/6] Formatting partitions on {} as {}",
            self.config.disk.device, self.config.disk.filesystem
        );

        let layout = self.layout.as_ref().unwrap();
        format_all_partitions(
            &self.cmd,
            &self.config.disk.device,
            layout,
            &self.config.disk.filesystem,
            &self.config.disk.boot_filesystem,
        )?;

        Ok(())
    }

    /// Mount partitions
    fn mount_partitions(&self) -> Result<()> {
        info!("[Phase 2/6] Mounting partitions to {}", INSTALL_ROOT);

        let layout = self.layout.as_ref().unwrap();
        mount_partitions(
            &self.cmd,
            &self.config.disk.device,
            layout,
            INSTALL_ROOT,
            &self.config.disk.boot_filesystem,
        )?;

        // Immutable root: /etc lives on its own writable @etc subvolume, mounted
        // before basestrap so the base system's /etc is written into it.
        if self.config.packages.immutable_root {
            let root_part = layout
                .partitions
                .iter()
                .find(|p| p.name == "ROOT")
                .ok_or_else(|| {
                    DeploytixError::ConfigError(
                        "No ROOT partition found for immutable @etc setup".to_string(),
                    )
                })?;
            let root_fs_device = partition_path(&self.config.disk.device, root_part.number);
            crate::immutable::etc::create_and_mount_etc(&self.cmd, &root_fs_device, INSTALL_ROOT)?;
            // Disk-backed /tmp (@tmp on root btrfs) — not a half-RAM tmpfs.
            crate::immutable::tmp::create_and_mount_tmp(&self.cmd, &root_fs_device, INSTALL_ROOT)?;
            crate::immutable::write_live_pair_marker(&self.cmd, INSTALL_ROOT)?;
            // Bind sources for the read-only root's writable paths. /var is
            // mounted by now, so these land on @var and persist across sets.
            crate::immutable::create_writable_path_sources(&self.cmd, INSTALL_ROOT)?;
            // ...and bind them over /opt, /root and /srv for the rest of the
            // install, so packages that write there land on @var instead of
            // inside @ where the boot-time bind mount would hide them.
            crate::immutable::mount_writable_path_binds(&self.cmd, INSTALL_ROOT)?;
            // ...and put the pacman database inside @usr, where it is
            // snapshotted with the system rather than shared across every set.
            // Before basestrap, so the base system's database is written there.
            crate::immutable::pacman_db::create_and_bind(&self.cmd, INSTALL_ROOT)?;
        }

        Ok(())
    }

    /// Create ZFS pools/datasets and mount everything
    fn mount_partitions_zfs(&self) -> Result<()> {
        info!(
            "[Phase 2/6] Creating ZFS pools/datasets and mounting to {}",
            INSTALL_ROOT
        );

        let layout = self.layout.as_ref().unwrap();
        mount_partitions_zfs(
            &self.cmd,
            &self.config.disk.device,
            layout,
            &self.config.disk.filesystem,
            &self.config.disk.boot_filesystem,
            INSTALL_ROOT,
        )?;

        Ok(())
    }

    /// Prove the linux-tkg release is reachable before the disk is touched.
    ///
    /// Because linux-tkg replaces linux-zen, a download that fails during
    /// phase 3 leaves a repartitioned disk with no kernel on it.  A HEAD
    /// request against the pinned fallback asset is enough to catch the cases
    /// worth catching here — no network, no DNS, GitHub down, a proxy in the
    /// way — cheaply and without depending on the API rate limit.  The real
    /// resolve still happens in the chroot, where the newest build is picked.
    fn preflight_tkg_kernel(&self) -> Result<()> {
        if !self.config.packages.install_tkg_kernel || self.cmd.is_dry_run() {
            return Ok(());
        }

        let sched = self.config.packages.tkg_scheduler;
        let (kernel_url, _) = crate::config::tkg_fallback_urls(sched);
        info!("Checking that the linux-tkg release is reachable ({sched})");

        // -I alone would be answered by the redirect, not the asset; -L
        // follows it to the storage host that actually serves the file.
        self.cmd
            .run(
                "curl",
                &[
                    "-fsIL",
                    "--retry",
                    "2",
                    "--connect-timeout",
                    "15",
                    "-o",
                    "/dev/null",
                    &kernel_url,
                ],
            )
            .map_err(|e| {
                DeploytixError::ValidationError(format!(
                    "the linux-tkg kernel was requested but its release is unreachable: {e}. \
                     It replaces linux-zen, so continuing would install a system with no \
                     kernel. Check network access to github.com, or untick the linux-tkg \
                     option to use linux-zen instead."
                ))
            })?;

        Ok(())
    }

    /// Install base system using basestrap
    fn install_base_system(&self) -> Result<()> {
        info!("[Phase 3/6] Installing base system via basestrap");

        run_basestrap(&self.cmd, &self.config, INSTALL_ROOT)?;

        Ok(())
    }

    /// Generate fstab
    fn generate_fstab(&self) -> Result<()> {
        info!("[Phase 3/6] Generating /etc/fstab with partition UUIDs");

        let layout = self.layout.as_ref().unwrap();
        generate_fstab(
            &self.cmd,
            &self.config.disk.device,
            layout,
            INSTALL_ROOT,
            &self.config.disk.filesystem,
            &self.config.disk.boot_filesystem,
            // The btrfs backend only. Skipping `/`, `/usr` and `/etc` here is
            // what lets the initramfs mount a booted snapshot set without
            // `mount -a` shadowing it with the base subvolumes, and that
            // mechanism is specific to btrfs snapshot booting. The LVM A/B
            // backend has its own fstab (generate_fstab_lvm_ab), and a plain
            // non-immutable install must list all three as normal.
            self.config.immutable_btrfs(),
        )?;

        Ok(())
    }

    /// Configure the system in chroot
    fn configure_system(&self) -> Result<()> {
        info!("[Phase 4/6] Configuring system in chroot (locale, users, bootloader, network, services)");

        // Ensure the chroot's pacman keyring trusts current Artix signing
        // keys.  basestrap copies the host keyring, but it can be stale if
        // the ISO is old or a buildbot key has been rotated.
        //
        // Sequence:
        //   1. pacman-key --init          — create the GPG keyring
        //   2. pacman -Sy artixlinux-keyring — pull the latest keyring
        //      package so --populate has the current keys (the version
        //      basestrap installed may be too old to know about a
        //      rotated buildbot key)
        //   3. pacman-key --populate      — import all keys from the
        //      (now-updated) keyring package
        if !self.cmd.is_dry_run() {
            info!("Initialising pacman keyring in chroot");
            self.cmd.run_in_chroot(INSTALL_ROOT, "pacman-key --init")?;
            // Refresh the keyring package before populating. The old
            // keyring can still verify the *keyring package* itself
            // (Artix signs keyring updates with the master key that
            // ships in every keyring version).  Best-effort: if this
            // fails we still populate with whatever is installed.
            let _ = self
                .cmd
                .run_in_chroot(INSTALL_ROOT, "pacman -Sy --noconfirm artix-keyring");
            self.cmd
                .run_in_chroot(INSTALL_ROOT, "pacman-key --populate artix")?;
        }

        // Locale and timezone
        configure::locale::configure_locale(&self.cmd, &self.config, INSTALL_ROOT)?;

        // Dinit needs an explicit keymap-loading service (other inits
        // handle this through their own boot infrastructure).
        if self.config.system.init == crate::config::InitSystem::Dinit {
            configure::locale::create_dinit_keymap_service(
                INSTALL_ROOT,
                &self.config.system.keymap,
            )?;
        }

        // User creation
        configure::users::create_user(&self.cmd, &self.config, INSTALL_ROOT)?;

        // mkinitcpio
        configure::mkinitcpio::configure_mkinitcpio(&self.cmd, &self.config, INSTALL_ROOT)?;

        // Bootloader (use layout-aware version when encryption or LVM thin is active)
        if self.config.disk.encryption || self.config.disk.use_lvm_thin {
            let layout = self.layout.as_ref().unwrap();
            configure::bootloader::install_bootloader_with_layout(
                &self.cmd,
                &self.config,
                &self.config.disk.device,
                layout,
                INSTALL_ROOT,
            )?;

            // Pacman hook to reinstall GRUB on kernel/grub updates.
            // Without this, a kernel update breaks boot on encrypted systems
            // because the standalone EFI binary (or GRUB core image) still
            // references the old kernel and must be rebuilt.
            configure::bootloader::create_grub_reinstall_hook(
                &self.cmd,
                &self.config,
                &self.config.disk.device,
                INSTALL_ROOT,
            )?;

            // grub-btrfs aborts grub-mkconfig on encrypted btrfs layouts,
            // silently breaking GRUB regeneration on every kernel update.
            // Ship the compat patch + pacman hook now; both are inert until
            // grub-btrfs appears (whether via Phase 5.45 or a later manual
            // install).
            if self.config.disk.encryption
                && self.config.disk.filesystem == crate::config::Filesystem::Btrfs
            {
                // With an encrypted /boot, snapshot entries need the UUID of
                // the container GRUB unlocks, or they fall back to prompting
                // for every container on the disk.
                let boot_luks_uuid = if self.config.disk.boot_encryption {
                    self.boot_luks_uuid()?
                } else {
                    None
                };

                configure::bootloader::create_grub_btrfs_compat(
                    &self.cmd,
                    &self.config,
                    boot_luks_uuid.as_deref(),
                    INSTALL_ROOT,
                )?;
            }
        } else {
            let layout = self.layout.as_ref().unwrap();
            configure::bootloader::install_bootloader(
                &self.cmd,
                &self.config,
                &self.config.disk.device,
                layout,
                INSTALL_ROOT,
            )?;
        }

        // Network
        configure::network::configure_network(&self.cmd, &self.config, INSTALL_ROOT)?;

        // Display manager configuration (if desktop environment selected);
        // dispatches on desktop.display_manager (greetd auto-login default)
        configure::display_manager::configure_display_manager(
            &self.cmd,
            &self.config,
            INSTALL_ROOT,
        )?;

        // Services
        configure::services::enable_services(&self.cmd, &self.config, INSTALL_ROOT)?;

        Ok(())
    }

    /// Install desktop environment
    fn install_desktop(&self) -> Result<()> {
        desktop::install(&self.cmd, &self.config, INSTALL_ROOT)
    }

    // ==================== OPTIONAL PACKAGE COLLECTION METHODS ====================

    /// Install GPU driver packages
    fn install_gpu_drivers(&self) -> Result<()> {
        info!("Installing selected GPU driver packages");
        packages::install_gpu_drivers(&self.cmd, &self.config, INSTALL_ROOT)
    }

    /// Install Wine compatibility packages
    fn install_wine_packages(&self) -> Result<()> {
        info!("Installing Wine compatibility packages");
        packages::install_wine_packages(&self.cmd, &self.config, INSTALL_ROOT)
    }

    /// Install gaming packages
    fn install_gaming_packages(&self) -> Result<()> {
        info!("Installing gaming packages");
        packages::install_gaming_packages(&self.cmd, &self.config, INSTALL_ROOT)
    }

    /// Install the gamescope update utility (canonical rebuild + AUR guard)
    fn install_gamescope_update(&self) -> Result<()> {
        info!("Installing gamescope update utility");
        configure::gamescope_update::setup_gamescope_update(&self.cmd, &self.config, INSTALL_ROOT)
    }

    /// Install session switching scripts (gamescope ↔ desktop)
    fn install_session_switching(&self) -> Result<()> {
        info!("Installing session switching (gamescope ↔ desktop)");
        configure::session_switching::setup_session_switching(&self.cmd, &self.config, INSTALL_ROOT)
    }

    /// Install yay AUR helper from source
    fn install_yay(&self) -> Result<()> {
        info!("Building and installing yay AUR helper from source");
        packages::install_yay(&self.cmd, &self.config, INSTALL_ROOT)
    }

    /// Install AUR packages via yay
    fn install_zen_browser(&self) -> Result<()> {
        info!("Installing Zen Browser via yay");
        packages::install_zen_browser(&self.cmd, &self.config, INSTALL_ROOT)
    }

    /// Install the chosen iwd GUI frontend (iwgtk / iwdgui / iwqt) via yay
    fn install_iwd_frontend(&self) -> Result<()> {
        info!("Installing iwd GUI frontend via yay");
        packages::install_iwd_frontend(&self.cmd, &self.config, INSTALL_ROOT)
    }

    /// Install btrfs snapshot tools (snapper, btrfs-assistant) via yay
    fn install_btrfs_tools(&self) -> Result<()> {
        info!("Installing btrfs snapshot tools via yay");
        packages::install_btrfs_tools(&self.cmd, &self.config, INSTALL_ROOT)
    }

    /// LUKS UUID of the container holding `/boot`, for the grub-btrfs compat
    /// patch. `None` when the layout has no Boot container or under dry-run
    /// (where the containers were never actually created).
    fn boot_luks_uuid(&self) -> Result<Option<String>> {
        if self.cmd.is_dry_run() {
            return Ok(None);
        }

        let Some(container) = self
            .luks_containers
            .iter()
            .find(|c| c.volume_name == "Boot")
        else {
            warn!("boot_encryption is set but no Boot LUKS container was recorded");
            return Ok(None);
        };

        configure::encryption::get_luks_uuid(&container.device).map(Some)
    }

    /// Install grub-btrfs: packages, snapper root config with a top-level
    /// @snapshots subvolume, /etc/default/grub-btrfs/config, and an
    /// init-specific grub-btrfsd service.
    fn install_grub_btrfs(&self) -> Result<()> {
        info!("[Phase 5.45] Installing grub-btrfs (snapshot boot menu entries)");

        // The block device carrying the root btrfs filesystem: the Root LUKS
        // mapper on encrypted layouts, the ROOT partition otherwise.
        let root_fs_device = if self.config.disk.encryption {
            match self
                .luks_containers
                .iter()
                .find(|c| c.volume_name == "Root")
            {
                Some(c) => c.mapped_path.clone(),
                None if self.cmd.is_dry_run() => "/dev/mapper/Crypt-Root".to_string(),
                None => {
                    return Err(DeploytixError::ConfigError(
                        "No Root LUKS container found for grub-btrfs setup".to_string(),
                    ))
                }
            }
        } else {
            let layout = self.layout.as_ref().unwrap();
            let root_part = layout
                .partitions
                .iter()
                .find(|p| crate::disk::layouts::is_root_partition(p))
                .ok_or_else(|| {
                    DeploytixError::ConfigError(
                        "No root partition found for grub-btrfs setup".to_string(),
                    )
                })?;
            partition_path(&self.config.disk.device, root_part.number)
        };

        let installed = configure::grub_btrfs::install_grub_btrfs(
            &self.cmd,
            &self.config,
            &root_fs_device,
            INSTALL_ROOT,
        )?;

        // Declining the transaction leaves mkinitcpio.conf referencing hooks
        // and modules that ship with the package. Phase 6's `mkinitcpio -P`
        // hard-fails on a missing hook, so rewrite the config as if the
        // feature had never been enabled rather than failing the install over
        // an optional package the operator chose to skip.
        if !installed {
            warn!(
                "grub-btrfs was not installed — regenerating mkinitcpio.conf without \
                 its hooks so the final mkinitcpio -P still succeeds"
            );
            let mut config = self.config.clone();
            config.packages.install_grub_btrfs = false;

            // configure_mkinitcpio backs up whatever is currently on disk,
            // which this second call would be our own Phase 5 output. Keep
            // the pristine pre-install backup instead.
            let conf = format!("{}/etc/mkinitcpio.conf", INSTALL_ROOT);
            let backup = format!("{}.bak", conf);
            let original = std::fs::read(&backup).ok();

            configure::mkinitcpio::configure_mkinitcpio(&self.cmd, &config, INSTALL_ROOT)?;

            if let Some(original) = original {
                std::fs::write(&backup, original)?;
            }
            return Ok(());
        }

        // The service definition was just written (for s6, into
        // /etc/s6/adminsv) — sync the s6 repository so the enable can see it
        // (no-op for other init systems), then enable for the target init.
        configure::services::sync_service_repository(
            &self.cmd,
            &self.config.system.init,
            INSTALL_ROOT,
        )?;
        configure::services::enable_service(
            &self.cmd,
            &self.config.system.init,
            "grub-btrfsd",
            INSTALL_ROOT,
        )?;

        Ok(())
    }

    /// Install user autostart entries (audio-startup, nm-applet)
    fn install_autostart_entries(&self) -> Result<()> {
        info!("Installing user autostart entries");
        packages::install_autostart_entries(&self.cmd, &self.config, INSTALL_ROOT)
    }

    /// Write /etc/sysctl.d/99-gaming.conf with gaming performance tweaks
    fn install_sysctl_gaming(&self) -> Result<()> {
        info!("Installing gaming sysctl tweaks");
        packages::install_sysctl_gaming(&self.cmd, &self.config, INSTALL_ROOT)
    }

    /// Write /etc/sysctl.d/99-network-performance.conf with network tuning
    fn install_sysctl_network_performance(&self) -> Result<()> {
        info!("Installing network performance sysctl tweaks");
        packages::install_sysctl_network_performance(&self.cmd, &self.config, INSTALL_ROOT)
    }

    /// Install Handheld Daemon (HHD) via yay + init-specific service file
    fn install_hhd(&self) -> Result<()> {
        info!("Installing Handheld Daemon (HHD)");
        packages::install_hhd(&self.cmd, &self.config, INSTALL_ROOT)
    }

    /// Install Decky Loader + init-specific service file
    fn install_decky_loader(&self) -> Result<()> {
        info!("Installing Decky Loader");
        packages::install_decky_loader(&self.cmd, &self.config, INSTALL_ROOT)
    }

    /// Install evdevhook2 (Cemuhook UDP motion server) via yay + udev rule
    /// + init-specific service file
    fn install_evdevhook2(&self) -> Result<()> {
        info!("Installing evdevhook2 (Cemuhook UDP motion server)");
        packages::install_evdevhook2(&self.cmd, &self.config, INSTALL_ROOT)
    }

    /// Report an optional step that failed without aborting the run.
    ///
    /// These used to be `warn!` only. The logger writes to stderr, which the
    /// GUI does not read, so an install where Warp or the extras failed looked
    /// exactly like one where they succeeded -- "Installation completed
    /// successfully" and a system missing the packages. Anything best-effort
    /// has to say so on the same channel that reports the successes.
    fn report_failure(&self, progress: f32, what: &str, err: &str) {
        warn!("{} failed: {}", what, err);
        self.report_progress(progress, &format!("WARNING: {} failed: {}", what, err));
    }

    /// Phase 5.95 — post-install extras.
    ///
    /// Pulls the latest extras from two sources, in order:
    ///   1. Whatever is already in `config.packages.extra_packages`
    ///      (typically loaded from a saved TOML).
    ///   2. The attached interactive policy, if any — its `prompt_extras`
    ///      runs the user through pacman/yay loops and may opt to merge
    ///      results back into the config and persist them.
    ///
    /// Both layers install; failures are logged but don't abort the run.
    fn run_extras_phase(&mut self) -> Result<()> {
        // (1) install whatever is already in the config.
        let pre_pacman = self.config.packages.extra_packages.pacman.clone();
        let pre_aur = self.config.packages.extra_packages.aur.clone();
        if !pre_pacman.is_empty() {
            self.report_progress(
                0.94,
                &format!("Installing {} extra pacman package(s)...", pre_pacman.len()),
            );
            if let Err(e) = packages::install_extras_pacman(&self.cmd, INSTALL_ROOT, &pre_pacman) {
                self.report_failure(0.94, "extra pacman packages", &e.to_string());
            }
        }
        if !pre_aur.is_empty() {
            self.report_progress(
                0.945,
                &format!("Installing {} extra AUR package(s)...", pre_aur.len()),
            );
            if let Err(e) =
                packages::install_extras_aur(&self.cmd, &self.config, INSTALL_ROOT, &pre_aur)
            {
                self.report_failure(0.945, "extra AUR packages", &e.to_string());
            }
        }

        if self.config.packages.install_warp_terminal {
            self.report_progress(0.948, "Installing Warp Terminal...");
            match packages::install_warp_terminal(&self.cmd, &self.config, INSTALL_ROOT) {
                Ok(_) => self.report_progress(0.949, "Warp Terminal installed"),
                Err(e) => self.report_failure(0.949, "Warp Terminal", &e.to_string()),
            }
        }

        // (2) prompt for more, if a policy is attached.
        if let Some(policy) = self.cmd.policy().cloned() {
            self.report_progress(0.95, "Optional: install extra packages...");
            let can_use_yay = self.config.packages.install_yay;
            let (extras, save) = policy.prompt_extras(can_use_yay);
            if !extras.pacman.is_empty() {
                if let Err(e) =
                    packages::install_extras_pacman(&self.cmd, INSTALL_ROOT, &extras.pacman)
                {
                    warn!("interactive pacman extras failed: {}", e);
                }
                self.config
                    .packages
                    .extra_packages
                    .pacman
                    .extend(extras.pacman.iter().cloned());
            }
            if !extras.aur.is_empty() {
                if let Err(e) =
                    packages::install_extras_aur(&self.cmd, &self.config, INSTALL_ROOT, &extras.aur)
                {
                    warn!("interactive AUR extras failed: {}", e);
                }
                self.config
                    .packages
                    .extra_packages
                    .aur
                    .extend(extras.aur.iter().cloned());
            }
            if save {
                if let Err(e) = save_config_with_extras(&self.config) {
                    warn!("could not persist extras to config: {}", e);
                }
            }
        }

        Ok(())
    }

    /// Finalize installation
    fn finalize(&self) -> Result<()> {
        info!("[Phase 6/6] Finalizing installation (regenerating initramfs, unmounting)");

        // Commit the s6 service database: every `s6 set enable` staged in
        // the earlier phases is compiled (`s6 set commit`) and installed as
        // the boot database (`s6 live install --init`) in one go (no-op for
        // the other init systems).
        configure::services::commit_service_database(
            &self.cmd,
            &self.config.system.init,
            INSTALL_ROOT,
        )?;

        // Regenerate initramfs
        self.cmd.run_in_chroot(INSTALL_ROOT, "mkinitcpio -P")?;

        // Immutable A/B: clone slot A → B, seal both with dm-verity, write the
        // slot-pointer state, and patch the boot pointer. Handles its own
        // unmounting of slot A (verity requires the data device unmounted).
        if self.config.immutable_lvm_ab() {
            self.finalize_immutable_ab()?;
        }

        // Unmount all partitions
        unmount_all(&self.cmd, INSTALL_ROOT)?;

        // Export ZFS pools if ZFS was used
        if self.config.disk.filesystem == crate::config::Filesystem::Zfs
            || self.config.disk.boot_filesystem == crate::config::Filesystem::Zfs
        {
            crate::disk::formatting::export_zfs_pools(&self.cmd)?;
        }

        // Close LUKS boot container if opened (close before root volumes)
        if let Some(ref boot_container) = self.luks_boot_container {
            configure::encryption::close_luks(&self.cmd, &boot_container.mapper_name)?;
        }

        // Close all LUKS containers (in reverse order: home, var, usr, root)
        if !self.luks_containers.is_empty() {
            close_multi_luks(&self.cmd, &self.luks_containers)?;
        }

        // Close LVM thin container if used
        if let Some(ref lvm_container) = self.luks_lvm_container {
            // Deactivate VG first
            let vg_name = &self.config.disk.lvm_vg_name;
            lvm::deactivate_vg(&self.cmd, vg_name)?;
            configure::encryption::close_luks(&self.cmd, &lvm_container.mapper_name)?;
        }

        Ok(())
    }

    // ==================== MULTI-VOLUME ENCRYPTION METHODS ====================

    /// Setup multi-volume LUKS encryption (root, usr, var, home)
    fn setup_multi_volume_encryption(&mut self) -> Result<()> {
        info!(
            "[Phase 2/6] Setting up multi-volume LUKS2 encryption on {}",
            self.config.disk.device
        );

        let layout = self.layout.as_ref().unwrap();

        // Get all LUKS partitions from layout
        let all_luks_parts: Vec<(u32, &str)> = get_luks_partitions(layout)
            .iter()
            .map(|p| (p.number, p.name.as_str()))
            .collect();

        if all_luks_parts.is_empty() {
            return Err(DeploytixError::ConfigError(
                "No LUKS partitions found in layout".to_string(),
            ));
        }

        let adopt = self.recovery.as_ref().and_then(|r| r.adopt_spec());
        let containers = setup_multi_volume_encryption(
            &self.cmd,
            &self.config,
            &self.config.disk.device,
            &all_luks_parts,
            adopt.as_ref(),
        )?;

        self.luks_containers = containers;

        // Setup LUKS1 encryption on /boot partition if enabled
        if self.config.disk.boot_encryption {
            let boot_part = layout
                .partitions
                .iter()
                .find(|p| p.is_boot_fs)
                .ok_or_else(|| {
                    DeploytixError::ConfigError("No Boot partition found in layout".to_string())
                })?;

            let boot_container = configure::encryption::setup_boot_encryption(
                &self.cmd,
                &self.config,
                &self.config.disk.device,
                boot_part.number,
            )?;

            self.luks_boot_container = Some(boot_container);
        }

        info!(
            "Multi-volume encryption setup complete: {} containers",
            self.luks_containers.len()
        );
        Ok(())
    }

    /// Format all partitions for multi-volume encrypted layout
    fn format_multi_volume_partitions(&self) -> Result<()> {
        info!("[Phase 2/6] Formatting multi-volume encrypted partitions");

        let layout = self.layout.as_ref().unwrap();

        // Format each LUKS-mapped device with the configured filesystem.
        // An adopted container is skipped: it was opened, not created, and
        // mkfs would destroy the data the recovery install is preserving.
        let adopt = self.recovery.as_ref().and_then(|r| r.adopt_spec());
        for container in &self.luks_containers {
            if adopt
                .as_ref()
                .is_some_and(|a| a.matches(&container.volume_name))
            {
                info!(
                    "Preserving existing filesystem on {} ({}) — not formatting",
                    container.mapped_path, container.volume_name
                );
                continue;
            }
            format_partition(
                &self.cmd,
                &container.mapped_path,
                &self.config.disk.filesystem,
                Some(&container.volume_name),
            )?;
        }

        // Format SWAP partition
        let swap_part = layout.partitions.iter().find(|p| p.is_swap);
        if let Some(swap) = swap_part {
            let swap_device = partition_path(&self.config.disk.device, swap.number);
            format_swap(&self.cmd, &swap_device, Some("SWAP"))?;
        }

        // Format BOOT partition with the configured boot filesystem
        if let Some(ref boot_container) = self.luks_boot_container {
            format_boot_partition(
                &self.cmd,
                &boot_container.mapped_path,
                &self.config.disk.boot_filesystem,
            )?;
        } else {
            let boot_part = layout
                .partitions
                .iter()
                .find(|p| p.is_boot_fs)
                .ok_or_else(|| {
                    DeploytixError::ConfigError("No Boot partition found in layout".to_string())
                })?;
            let boot_device = partition_path(&self.config.disk.device, boot_part.number);
            format_boot_partition(&self.cmd, &boot_device, &self.config.disk.boot_filesystem)?;
        }

        // Format EFI partition as FAT32
        let efi_part = layout.partitions.iter().find(|p| p.is_efi).ok_or_else(|| {
            DeploytixError::ConfigError("No EFI partition found in layout".to_string())
        })?;
        let efi_device = partition_path(&self.config.disk.device, efi_part.number);
        format_efi(&self.cmd, &efi_device)?;

        info!("Multi-volume partitions formatted successfully");
        Ok(())
    }

    /// Mount multi-volume encrypted partitions for installation
    fn mount_multi_volume_partitions(&self) -> Result<()> {
        info!(
            "[Phase 2/6] Mounting multi-volume encrypted partitions to {}",
            INSTALL_ROOT
        );

        let layout = self.layout.as_ref().unwrap();

        if layout.uses_subvolumes() {
            self.mount_multi_volume_with_subvolumes()?;
        } else {
            self.mount_multi_volume_plain()?;
        }

        // Mount BOOT partition
        let boot_source = if let Some(ref boot_container) = self.luks_boot_container {
            boot_container.mapped_path.clone()
        } else {
            let boot_part = layout
                .partitions
                .iter()
                .find(|p| p.is_boot_fs)
                .ok_or_else(|| {
                    DeploytixError::ConfigError("No Boot partition found in layout".to_string())
                })?;
            partition_path(&self.config.disk.device, boot_part.number)
        };

        if self.config.disk.boot_filesystem == Filesystem::Btrfs {
            mount_boot_btrfs_subvolume(&self.cmd, &boot_source, INSTALL_ROOT)?;
        } else {
            let boot_mount = format!("{}/boot", INSTALL_ROOT);
            if !self.cmd.is_dry_run() {
                fs::create_dir_all(&boot_mount)?;
            }
            self.cmd.run("mount", &[&boot_source, &boot_mount])?;
            info!("Mounted {} to {}", boot_source, boot_mount);
        }

        // Mount EFI partition
        let efi_part = layout.partitions.iter().find(|p| p.is_efi).ok_or_else(|| {
            DeploytixError::ConfigError("No EFI partition found in layout".to_string())
        })?;
        let efi_device = partition_path(&self.config.disk.device, efi_part.number);
        let efi_mount = format!("{}/boot/efi", INSTALL_ROOT);

        if !self.cmd.is_dry_run() {
            fs::create_dir_all(&efi_mount)?;
        }
        self.cmd.run("mount", &[&efi_device, &efi_mount])?;
        info!("Mounted {} to {}", efi_device, efi_mount);

        // Enable swap partitions
        for part in &layout.partitions {
            if part.is_swap {
                let swap_device = partition_path(&self.config.disk.device, part.number);
                info!("Enabling swap on {}", swap_device);
                self.cmd.run("swapon", &[&swap_device])?;
            }
        }

        Ok(())
    }

    /// Mount multi-volume encrypted partitions with btrfs subvolumes.
    ///
    /// Creates subvolumes on each LUKS-mapped btrfs volume and mounts them:
    /// - Root: @ (→ /)
    /// - Usr:  @usr (→ /usr)
    /// - Var:  @var (→ /var), @log (→ /var/log)
    /// - Home: @home (→ /home)
    fn mount_multi_volume_with_subvolumes(&self) -> Result<()> {
        let temp_mount = crate::utils::paths::runtime_path("btrfs-crypto");
        let temp_mount = temp_mount.as_str();

        // Root container must be mounted first
        let root_container = self
            .luks_containers
            .iter()
            .find(|c| c.volume_name == "Root")
            .ok_or_else(|| DeploytixError::ConfigError("No Root container found".to_string()))?;

        let root_svols = multi_volume_subvolumes("Root");
        create_btrfs_subvolumes(
            &self.cmd,
            &root_container.mapped_path,
            &root_svols,
            temp_mount,
        )?;
        mount_btrfs_subvolumes(
            &self.cmd,
            &root_container.mapped_path,
            &root_svols,
            INSTALL_ROOT,
        )?;

        // Mount other encrypted volume subvolumes
        for container in &self.luks_containers {
            if container.volume_name == "Root" {
                continue;
            }

            let svols = multi_volume_subvolumes(&container.volume_name);
            create_btrfs_subvolumes(&self.cmd, &container.mapped_path, &svols, temp_mount)?;
            mount_btrfs_subvolumes(&self.cmd, &container.mapped_path, &svols, INSTALL_ROOT)?;
        }

        // Immutable root: /etc lives on its own writable @etc subvolume on the
        // root btrfs (Crypt-Root), mounted before basestrap.
        if self.config.packages.immutable_root {
            crate::immutable::etc::create_and_mount_etc(
                &self.cmd,
                &root_container.mapped_path,
                INSTALL_ROOT,
            )?;
            // Disk-backed /tmp (@tmp on Crypt-Root) — not a half-RAM tmpfs.
            crate::immutable::tmp::create_and_mount_tmp(
                &self.cmd,
                &root_container.mapped_path,
                INSTALL_ROOT,
            )?;
            crate::immutable::write_live_pair_marker(&self.cmd, INSTALL_ROOT)?;
            // Bind sources for the read-only root's writable paths. /var is
            // mounted by now, so these land on @var and persist across sets.
            crate::immutable::create_writable_path_sources(&self.cmd, INSTALL_ROOT)?;
            // ...and bind them over /opt, /root and /srv for the rest of the
            // install, so packages that write there land on @var instead of
            // inside @ where the boot-time bind mount would hide them.
            crate::immutable::mount_writable_path_binds(&self.cmd, INSTALL_ROOT)?;
            // ...and put the pacman database inside @usr, where it is
            // snapshotted with the system rather than shared across every set.
            crate::immutable::pacman_db::create_and_bind(&self.cmd, INSTALL_ROOT)?;
        }

        Ok(())
    }

    /// Mount multi-volume encrypted partitions without subvolumes (plain mount).
    fn mount_multi_volume_plain(&self) -> Result<()> {
        let root_container = self
            .luks_containers
            .iter()
            .find(|c| c.volume_name == "Root")
            .ok_or_else(|| DeploytixError::ConfigError("No Root container found".to_string()))?;

        if !self.cmd.is_dry_run() {
            fs::create_dir_all(INSTALL_ROOT)?;
        }
        self.cmd
            .run("mount", &[&root_container.mapped_path, INSTALL_ROOT])?;
        info!("Mounted {} to {}", root_container.mapped_path, INSTALL_ROOT);

        for container in &self.luks_containers {
            if container.volume_name == "Root" {
                continue;
            }

            let mount_name = container.volume_name.to_lowercase();
            let mount_point = format!("{}/{}", INSTALL_ROOT, mount_name);

            if !self.cmd.is_dry_run() {
                fs::create_dir_all(&mount_point)?;
            }
            self.cmd
                .run("mount", &[&container.mapped_path, &mount_point])?;
            info!("Mounted {} to {}", container.mapped_path, mount_point);
        }

        Ok(())
    }

    /// Setup keyfiles for automatic unlocking
    fn setup_keyfiles(&mut self) -> Result<()> {
        info!("[Phase 3/6] Setting up keyfiles for automatic unlocking");

        let password = self
            .config
            .disk
            .encryption_password
            .as_ref()
            .ok_or_else(|| {
                DeploytixError::ValidationError(
                    "Encryption password required for keyfile setup".to_string(),
                )
            })?;

        // Collect all containers that need keyfiles (data volumes + optional boot)
        let mut all_containers: Vec<LuksContainer> = self.luks_containers.clone();
        if let Some(ref boot_container) = self.luks_boot_container {
            all_containers.push(boot_container.clone());
        }

        let adopt_owned = self.recovery.as_ref().and_then(|r| r.adopt_spec());
        let keyfiles = setup_keyfiles_for_volumes(
            &self.cmd,
            &all_containers,
            password,
            INSTALL_ROOT,
            adopt_owned.as_ref(),
        )?;

        self.keyfiles = keyfiles;
        info!("Keyfiles created for {} volumes", all_containers.len());
        Ok(())
    }

    /// Generate fstab for multi-volume encrypted system
    fn generate_fstab_multi_volume(&self) -> Result<()> {
        info!("[Phase 3/6] Generating /etc/fstab for multi-volume encrypted system");

        let layout = self.layout.as_ref().unwrap();

        generate_fstab_multi_volume(&MultiVolumeFstabParams {
            cmd: &self.cmd,
            containers: &self.luks_containers,
            device: &self.config.disk.device,
            layout,
            filesystem: &self.config.disk.filesystem,
            boot_filesystem: &self.config.disk.boot_filesystem,
            swap_type: &self.config.disk.swap_type,
            swap_file: crate::configure::swap::swap_file_path(&self.config),
            install_root: INSTALL_ROOT,
            // btrfs snapshot backend only — see generate_fstab above.
            immutable: self.config.immutable_btrfs(),
        })
    }

    /// Generate crypttab for multi-volume encrypted system
    fn generate_crypttab_multi_volume(&self) -> Result<()> {
        info!("[Phase 3/6] Generating /etc/crypttab for multi-volume encrypted system");

        generate_crypttab_multi_volume(
            &self.cmd,
            &self.luks_containers,
            self.luks_boot_container.as_ref(),
            &self.keyfiles,
            self.config.disk.integrity,
            INSTALL_ROOT,
        )
    }

    /// Install custom mkinitcpio hooks
    fn install_custom_hooks(&self) -> Result<()> {
        let layout = self.layout.as_ref().unwrap();

        configure::hooks::install_custom_hooks(&self.cmd, &self.config, layout, INSTALL_ROOT)
    }

    // ==================== LVM THIN PROVISIONING METHODS ====================

    /// Setup LVM thin provisioning with LUKS encryption
    fn setup_lvm_thin(&mut self) -> Result<()> {
        info!(
            "[Phase 2/6] Setting up LVM thin provisioning on {}",
            self.config.disk.device
        );

        let layout = self.layout.as_ref().unwrap();
        let vg_name = &self.config.disk.lvm_vg_name;
        let pool_name = &self.config.disk.lvm_thin_pool_name;
        let pool_percent = self.config.disk.lvm_thin_pool_percent;

        // Find the LVM PV partition (marked as root for LvmThin layout - it's the large partition)
        // In LvmThin layout, the "root" partition is actually the LVM PV
        let lvm_part = layout
            .partitions
            .iter()
            .find(|p| {
                p.mount_point.as_deref() == Some("/") || p.name.to_lowercase().contains("lvm")
            })
            .ok_or_else(|| {
                DeploytixError::ConfigError("No LVM PV partition found in layout".to_string())
            })?;

        let lvm_device = partition_path(&self.config.disk.device, lvm_part.number);

        // Setup LUKS encryption on LVM PV partition
        if self.config.disk.encryption {
            let password = self
                .config
                .disk
                .encryption_password
                .as_ref()
                .ok_or_else(|| {
                    DeploytixError::ValidationError(
                        "Encryption password required for LVM thin layout".to_string(),
                    )
                })?;

            let container = if self.config.disk.integrity {
                self.report_progress(
                    0.16,
                    "Setting up encrypted LVM partition with dm-integrity...",
                );
                configure::encryption::setup_single_luks_with_integrity(
                    &self.cmd,
                    &lvm_device,
                    password,
                    "Crypt-LVM",
                    "Lvm",
                )?
            } else {
                self.report_progress(0.16, "Setting up encrypted LVM partition...");
                configure::encryption::setup_single_luks(
                    &self.cmd,
                    &lvm_device,
                    password,
                    "Crypt-LVM",
                    "Lvm",
                )?
            };

            // Create PV on the LUKS container
            self.report_progress(0.18, "Creating LVM physical volume and volume group...");
            lvm::create_pv(&self.cmd, &container.mapped_path)?;
            lvm::create_vg(&self.cmd, vg_name, &container.mapped_path)?;

            self.luks_lvm_container = Some(container);
        } else {
            // Create PV directly on partition
            lvm::create_pv(&self.cmd, &lvm_device)?;
            lvm::create_vg(&self.cmd, vg_name, &lvm_device)?;
        }

        // Create thin pool
        self.report_progress(0.19, "Creating LVM thin pool and volumes...");
        lvm::create_thin_pool(&self.cmd, vg_name, pool_name, pool_percent)?;

        // Immutable A/B backend uses a dedicated volume set (root_a/root_b +
        // verity hash LVs + shared var/home/etc_overlay) rather than the plain
        // thin volumes. Both paths then share the /boot-encryption setup below.
        if self.config.immutable_lvm_ab() {
            let ab = lvm::immutable_ab_thin_volumes();
            lvm::create_ab_thin_volumes(&self.cmd, vg_name, pool_name, &ab)?;
            self.ab_volumes = ab;
        } else {
            // Create thin volumes from the layout's planned_thin_volumes (which
            // reflect the actual partitions that were collapsed into the LVM PV).
            // Falls back to default_thin_volumes() for legacy layouts that don't
            // populate planned_thin_volumes.
            let thin_volumes = if let Some(ref planned) = layout.planned_thin_volumes {
                if planned.is_empty() {
                    lvm::default_thin_volumes()
                } else {
                    planned
                        .iter()
                        .map(|pv| lvm::ThinVolumeDef {
                            name: pv.name.clone(),
                            virtual_size: pv.virtual_size.clone(),
                            mount_point: pv.mount_point.clone(),
                        })
                        .collect()
                }
            } else {
                lvm::default_thin_volumes()
            };
            lvm::create_all_thin_volumes(&self.cmd, vg_name, pool_name, &thin_volumes)?;
            self.lvm_thin_volumes = thin_volumes;
        }

        // Activate VG to make LVs available
        lvm::activate_vg(&self.cmd, vg_name)?;

        // Setup LUKS1 encryption on /boot partition if enabled
        if self.config.disk.boot_encryption {
            self.report_progress(0.20, "Encrypting /boot partition (LUKS1)...");
            let boot_part = layout
                .partitions
                .iter()
                .find(|p| p.is_boot_fs)
                .ok_or_else(|| {
                    DeploytixError::ConfigError("No Boot partition found in layout".to_string())
                })?;

            let boot_container = configure::encryption::setup_boot_encryption(
                &self.cmd,
                &self.config,
                &self.config.disk.device,
                boot_part.number,
            )?;

            self.luks_boot_container = Some(boot_container);
        }

        info!(
            "LVM thin provisioning setup complete: VG={}, pool={}",
            vg_name, pool_name
        );
        Ok(())
    }

    /// Format LVM thin volumes as btrfs
    fn format_lvm_volumes(&self) -> Result<()> {
        info!("[Phase 2/6] Formatting LVM thin volumes");

        let layout = self.layout.as_ref().unwrap();
        let vg_name = &self.config.disk.lvm_vg_name;

        // Format each thin volume with the configured filesystem
        for vol in &self.lvm_thin_volumes {
            let lv_device = lv_path(vg_name, &vol.name);
            format_partition(
                &self.cmd,
                &lv_device,
                &self.config.disk.filesystem,
                Some(&vol.name),
            )?;
        }

        // Format SWAP partition if present and using partition swap
        if self.config.disk.swap_type == SwapType::Partition {
            let swap_part = layout.partitions.iter().find(|p| p.is_swap);
            if let Some(swap) = swap_part {
                let swap_device = partition_path(&self.config.disk.device, swap.number);
                format_swap(&self.cmd, &swap_device, Some("SWAP"))?;
            }
        }

        // Format BOOT partition with the configured boot filesystem
        if let Some(ref boot_container) = self.luks_boot_container {
            // Encrypted boot: format the mapped device
            format_boot_partition(
                &self.cmd,
                &boot_container.mapped_path,
                &self.config.disk.boot_filesystem,
            )?;
        } else {
            let boot_part = layout
                .partitions
                .iter()
                .find(|p| p.is_boot_fs)
                .ok_or_else(|| {
                    DeploytixError::ConfigError("No Boot partition found in layout".to_string())
                })?;
            let boot_device = partition_path(&self.config.disk.device, boot_part.number);
            format_boot_partition(&self.cmd, &boot_device, &self.config.disk.boot_filesystem)?;
        }

        // Format EFI partition as FAT32
        let efi_part = layout.partitions.iter().find(|p| p.is_efi).ok_or_else(|| {
            DeploytixError::ConfigError("No EFI partition found in layout".to_string())
        })?;
        let efi_device = partition_path(&self.config.disk.device, efi_part.number);
        format_efi(&self.cmd, &efi_device)?;

        info!("LVM thin volumes formatted successfully");
        Ok(())
    }

    /// Mount LVM thin volumes for installation
    fn mount_lvm_volumes(&self) -> Result<()> {
        info!("[Phase 2/6] Mounting LVM thin volumes to {}", INSTALL_ROOT);

        let layout = self.layout.as_ref().unwrap();
        let vg_name = &self.config.disk.lvm_vg_name;

        // Ensure VG is activated and LVs are visible
        // This is a safety measure in case the VG wasn't properly activated
        lvm::scan_and_activate(&self.cmd)?;

        // Mount root first (use lv_paths for logging both formats)
        let (root_device, root_mapper) = lvm::lv_paths(vg_name, "root");
        info!("Root LV paths: {} (or {})", root_device, root_mapper);
        if !self.cmd.is_dry_run() {
            fs::create_dir_all(INSTALL_ROOT)?;
        }
        self.cmd.run("mount", &[&root_device, INSTALL_ROOT])?;
        info!("Mounted {} to {}", root_device, INSTALL_ROOT);

        // Mount other volumes in order
        for vol in &self.lvm_thin_volumes {
            if vol.mount_point == "/" {
                continue; // Already mounted
            }

            let lv_device = lv_path(vg_name, &vol.name);
            let mount_point = format!("{}{}", INSTALL_ROOT, vol.mount_point);

            if !self.cmd.is_dry_run() {
                fs::create_dir_all(&mount_point)?;
            }
            self.cmd.run("mount", &[&lv_device, &mount_point])?;
            info!("Mounted {} to {}", lv_device, mount_point);
        }

        // Mount BOOT partition
        let boot_source = if let Some(ref boot_container) = self.luks_boot_container {
            boot_container.mapped_path.clone()
        } else {
            let boot_part = layout
                .partitions
                .iter()
                .find(|p| p.is_boot_fs)
                .ok_or_else(|| {
                    DeploytixError::ConfigError("No Boot partition found in layout".to_string())
                })?;
            partition_path(&self.config.disk.device, boot_part.number)
        };

        if self.config.disk.boot_filesystem == Filesystem::Btrfs {
            mount_boot_btrfs_subvolume(&self.cmd, &boot_source, INSTALL_ROOT)?;
        } else {
            let boot_mount = format!("{}/boot", INSTALL_ROOT);
            if !self.cmd.is_dry_run() {
                fs::create_dir_all(&boot_mount)?;
            }
            self.cmd.run("mount", &[&boot_source, &boot_mount])?;
            info!("Mounted {} to {}", boot_source, boot_mount);
        }

        // Mount EFI partition
        let efi_part = layout.partitions.iter().find(|p| p.is_efi).ok_or_else(|| {
            DeploytixError::ConfigError("No EFI partition found in layout".to_string())
        })?;
        let efi_device = partition_path(&self.config.disk.device, efi_part.number);
        let efi_mount = format!("{}/boot/efi", INSTALL_ROOT);

        if !self.cmd.is_dry_run() {
            fs::create_dir_all(&efi_mount)?;
        }
        self.cmd.run("mount", &[&efi_device, &efi_mount])?;
        info!("Mounted {} to {}", efi_device, efi_mount);

        // Enable swap partitions
        for part in &layout.partitions {
            if part.is_swap {
                let swap_device = partition_path(&self.config.disk.device, part.number);
                info!("Enabling swap on {}", swap_device);
                self.cmd.run("swapon", &[&swap_device])?;
            }
        }

        Ok(())
    }

    /// Generate fstab for LVM thin layout
    fn generate_fstab_lvm_thin(&self) -> Result<()> {
        info!("[Phase 3/6] Generating /etc/fstab for LVM thin layout");

        let layout = self.layout.as_ref().unwrap();
        let vg_name = &self.config.disk.lvm_vg_name;

        // Pass encrypted boot mapped device path if boot encryption is enabled
        let boot_mapped = self
            .luks_boot_container
            .as_ref()
            .map(|c| c.mapped_path.as_str());

        generate_fstab_lvm_thin(&LvmThinFstabParams {
            cmd: &self.cmd,
            vg_name,
            thin_volumes: &self.lvm_thin_volumes,
            device: &self.config.disk.device,
            layout,
            filesystem: &self.config.disk.filesystem,
            swap_type: &self.config.disk.swap_type,
            swap_file: crate::configure::swap::swap_file_path(&self.config),
            boot_mapped_device: boot_mapped,
            boot_filesystem: &self.config.disk.boot_filesystem,
            install_root: INSTALL_ROOT,
        })
    }

    /// Format the immutable A/B slot volumes.
    ///
    /// Formats both root slots (slot A is installed into, slot B is cloned from
    /// A at finalize), the persistent `var`/`home`, and the `/etc` overlay upper.
    /// The dm-verity hash LVs are raw and must NOT be formatted. Boot/EFI/swap are
    /// formatted as on the thin path.
    fn format_lvm_ab_volumes(&self) -> Result<()> {
        use crate::disk::lvm::AbVolumeRole;
        info!("[Phase 2/6] Formatting immutable A/B slot volumes");

        let layout = self.layout.as_ref().unwrap();
        let vg_name = &self.config.disk.lvm_vg_name;

        for vol in &self.ab_volumes {
            if vol.role == AbVolumeRole::VerityHash {
                continue; // raw hash-tree store — never formatted
            }
            let lv_device = lv_path(vg_name, &vol.name);
            format_partition(
                &self.cmd,
                &lv_device,
                &self.config.disk.filesystem,
                Some(&vol.name),
            )?;
        }

        // Swap / boot / EFI (identical to the thin path).
        if self.config.disk.swap_type == SwapType::Partition {
            if let Some(swap) = layout.partitions.iter().find(|p| p.is_swap) {
                let swap_device = partition_path(&self.config.disk.device, swap.number);
                format_swap(&self.cmd, &swap_device, Some("SWAP"))?;
            }
        }
        if let Some(ref boot_container) = self.luks_boot_container {
            format_boot_partition(
                &self.cmd,
                &boot_container.mapped_path,
                &self.config.disk.boot_filesystem,
            )?;
        } else {
            let boot_part = layout
                .partitions
                .iter()
                .find(|p| p.is_boot_fs)
                .ok_or_else(|| {
                    DeploytixError::ConfigError("No Boot partition found in layout".to_string())
                })?;
            let boot_device = partition_path(&self.config.disk.device, boot_part.number);
            format_boot_partition(&self.cmd, &boot_device, &self.config.disk.boot_filesystem)?;
        }
        let efi_part = layout.partitions.iter().find(|p| p.is_efi).ok_or_else(|| {
            DeploytixError::ConfigError("No EFI partition found in layout".to_string())
        })?;
        let efi_device = partition_path(&self.config.disk.device, efi_part.number);
        format_efi(&self.cmd, &efi_device)?;

        info!("Immutable A/B slot volumes formatted");
        Ok(())
    }

    /// The /boot source device for the A/B layout: the LUKS1-mapped device when
    /// boot is encrypted, otherwise the BOOT partition.
    fn ab_boot_source(&self) -> Result<String> {
        if let Some(ref boot_container) = self.luks_boot_container {
            return Ok(boot_container.mapped_path.clone());
        }
        let layout = self.layout.as_ref().unwrap();
        let boot_part = layout
            .partitions
            .iter()
            .find(|p| p.is_boot_fs)
            .ok_or_else(|| {
                DeploytixError::ConfigError("No Boot partition found in layout".to_string())
            })?;
        Ok(partition_path(&self.config.disk.device, boot_part.number))
    }

    /// Mount /boot (honouring the `@boot` subvolume on btrfs) and the EFI ESP
    /// under INSTALL_ROOT — needed during install (basestrap kernel, mkinitcpio,
    /// grub-install/grub-mkconfig all write there) and when re-writing the boot
    /// pointer at finalize.
    fn mount_ab_boot_and_efi(&self) -> Result<()> {
        let layout = self.layout.as_ref().unwrap();
        let boot_source = self.ab_boot_source()?;
        if self.config.disk.boot_filesystem == Filesystem::Btrfs {
            mount_boot_btrfs_subvolume(&self.cmd, &boot_source, INSTALL_ROOT)?;
        } else {
            let boot_mount = format!("{}/boot", INSTALL_ROOT);
            if !self.cmd.is_dry_run() {
                fs::create_dir_all(&boot_mount)?;
            }
            self.cmd.run("mount", &[&boot_source, &boot_mount])?;
        }

        let efi_part = layout.partitions.iter().find(|p| p.is_efi).ok_or_else(|| {
            DeploytixError::ConfigError("No EFI partition found in layout".to_string())
        })?;
        let efi_device = partition_path(&self.config.disk.device, efi_part.number);
        let efi_mount = format!("{}/boot/efi", INSTALL_ROOT);
        if !self.cmd.is_dry_run() {
            fs::create_dir_all(&efi_mount)?;
        }
        self.cmd.run("mount", &[&efi_device, &efi_mount])?;
        Ok(())
    }

    /// Mount slot A (root image) at INSTALL_ROOT, the persistent var/home, and the
    /// shared /boot + EFI for installation. Slot B, the hash LVs, and the /etc
    /// overlay are left alone — slot B is cloned and both slots sealed at finalize.
    fn mount_lvm_ab_volumes(&self) -> Result<()> {
        use crate::disk::lvm::{ab, AbVolumeRole};
        info!("[Phase 2/6] Mounting slot A to {}", INSTALL_ROOT);

        let vg_name = &self.config.disk.lvm_vg_name;
        lvm::scan_and_activate(&self.cmd)?;

        // Slot A is the install target.
        let root_a = lv_path(vg_name, ab::ROOT_A);
        if !self.cmd.is_dry_run() {
            fs::create_dir_all(INSTALL_ROOT)?;
        }
        self.cmd.run("mount", &[&root_a, INSTALL_ROOT])?;
        info!("Mounted {} (slot A) to {}", root_a, INSTALL_ROOT);

        // Persistent writable data volumes (var, home).
        for vol in &self.ab_volumes {
            if vol.role != AbVolumeRole::Data {
                continue;
            }
            let lv_device = lv_path(vg_name, &vol.name);
            let mount_point = format!("{}{}", INSTALL_ROOT, vol.mount_point);
            if !self.cmd.is_dry_run() {
                fs::create_dir_all(&mount_point)?;
            }
            self.cmd.run("mount", &[&lv_device, &mount_point])?;
            info!("Mounted {} -> {}", lv_device, mount_point);
        }

        // Shared /boot + EFI (kernel, initramfs and GRUB config are written here
        // during install and must land on the real partitions, not inside the
        // sealed slot-A image).
        self.mount_ab_boot_and_efi()?;

        // The sealed root has no writable /tmp to offer, so it gets one on the
        // shared /var. Before basestrap, so the install itself has the same
        // writable /tmp the booted system will have.
        crate::immutable::tmp::create_and_bind_ab_tmp(&self.cmd, INSTALL_ROOT)?;

        // The pacman database belongs inside the slot image, not on the shared
        // /var — otherwise a slot flip restores the files and leaves the
        // database describing the other slot. /var is mounted by now, so the
        // bind can be put in place before basestrap writes the first entry.
        crate::immutable::pacman_db::create_and_bind(&self.cmd, INSTALL_ROOT)?;

        // Enable swap partition if present.
        for part in &self.layout.as_ref().unwrap().partitions {
            if part.is_swap {
                let swap_device = partition_path(&self.config.disk.device, part.number);
                info!("Enabling swap on {}", swap_device);
                self.cmd.run("swapon", &[&swap_device])?;
            }
        }
        Ok(())
    }

    /// Generate fstab for the immutable A/B layout.
    fn generate_fstab_lvm_ab(&self) -> Result<()> {
        info!("[Phase 3/6] Generating /etc/fstab for immutable A/B layout");
        let layout = self.layout.as_ref().unwrap();
        let boot_mapped = self
            .luks_boot_container
            .as_ref()
            .map(|c| c.mapped_path.as_str());
        generate_fstab_lvm_ab(&LvmAbFstabParams {
            cmd: &self.cmd,
            vg_name: &self.config.disk.lvm_vg_name,
            volumes: &self.ab_volumes,
            device: &self.config.disk.device,
            layout,
            filesystem: &self.config.disk.filesystem,
            swap_type: &self.config.disk.swap_type,
            swap_file: crate::configure::swap::swap_file_path(&self.config),
            boot_mapped_device: boot_mapped,
            boot_filesystem: &self.config.disk.boot_filesystem,
            install_root: INSTALL_ROOT,
        })
    }

    /// Finalize the immutable A/B install: clone slot A → slot B, seal both slots
    /// with dm-verity, write the slot-pointer state file, and patch the boot
    /// pointer with slot A's real root hash. Runs after `mkinitcpio -P`, while
    /// slot A is still mounted at INSTALL_ROOT.
    fn finalize_immutable_ab(&self) -> Result<()> {
        use crate::configure::verity;
        use crate::disk::lvm::ab;
        use crate::immutable::lvm_ab::SlotState;

        info!("[Phase 6/6] Sealing immutable A/B slots (dm-verity)");
        let vg = self.config.disk.lvm_vg_name.clone();
        let root_a = lv_path(&vg, ab::ROOT_A);
        let root_b = lv_path(&vg, ab::ROOT_B);
        let hash_a = lv_path(&vg, ab::HASH_A);
        let hash_b = lv_path(&vg, ab::HASH_B);

        // 1. Clone slot A (the freshly installed image) into slot B so both slots
        //    start identical. INSTALL_ROOT is slot A; mount B at a scratch dir and
        //    rsync the root tree (excluding the separate var/home/boot mounts).
        let clone = format!(
            "set -e; b=/run/deploytix-clone; mkdir -p \"$b\"; mount {root_b} \"$b\"; \
             rsync -aHAX --delete \
               --exclude='/var/*' --exclude='/home/*' --exclude='/boot/*' \
               --exclude='/proc/*' --exclude='/sys/*' --exclude='/dev/*' \
               --exclude='/run/*' --exclude='/tmp/*' --exclude='/lost+found' \
               {root}/ \"$b/\"; \
             umount \"$b\"; rmdir \"$b\" 2>/dev/null || true",
            root_b = root_b,
            root = INSTALL_ROOT,
        );
        self.cmd.run("sh", &["-c", &clone])?;

        // 2. Seal both slots. veritysetup requires the data device unmounted, so
        //    slot A must be unmounted here; the pipeline's own unmount in finalize
        //    handles INSTALL_ROOT, but verity needs it done first for slot A.
        //    Unmount INSTALL_ROOT subtree now (best-effort) before sealing A.
        let _ = self.cmd.run(
            "sh",
            &[
                "-c",
                &format!("umount -R {INSTALL_ROOT} 2>/dev/null || true"),
            ],
        );

        let roothash_a = verity::format_verity(&self.cmd, &root_a, &hash_a)?;
        let roothash_b = verity::format_verity(&self.cmd, &root_b, &hash_b)?;

        // 3. Write the slot-pointer state file to the shared /boot. /boot was
        //    unmounted with INSTALL_ROOT above; re-mount just /boot to write it.
        let state = SlotState {
            active: "A".to_string(),
            vg: vg.clone(),
            roothash_a: roothash_a.clone(),
            roothash_b,
        };
        self.write_ab_state_and_pointer(&state, &roothash_a)?;

        info!("Immutable A/B install sealed: active slot A");
        Ok(())
    }

    /// Mount the shared /boot, write the A/B slot-state file, and patch the boot
    /// pointer (grub.cfg + /etc/default/grub) with slot A's real root hash.
    fn write_ab_state_and_pointer(
        &self,
        state: &crate::immutable::lvm_ab::SlotState,
        roothash_a: &str,
    ) -> Result<()> {
        use crate::immutable::lvm_ab;

        if self.cmd.is_dry_run() {
            println!(
                "  [dry-run] Would write {} and patch boot pointer (slot A, roothash {})",
                lvm_ab::STATE_FILE,
                &roothash_a[..roothash_a.len().min(12)]
            );
            return Ok(());
        }

        // Re-mount /boot (honouring @boot on btrfs) and EFI at INSTALL_ROOT so we
        // can write the state file and patch grub.cfg, then unmount again.
        self.mount_ab_boot_and_efi()?;

        // State file lives on the shared /boot.
        let state_path = format!("{}/boot/{}", INSTALL_ROOT, "deploytix-slots.conf");
        fs::write(&state_path, state.to_conf())?;

        // Patch the authoritative grub.cfg on /boot with slot A's real root hash.
        // /etc/default/grub lives inside the now-sealed slot A (unmounted here), so
        // only grub.cfg is reachable — which is the one that governs the next boot.
        let grub_cfg = format!("{}/boot/grub/grub.cfg", INSTALL_ROOT);
        let sed = format!(
            "sed -i 's|deploytix.slot=[^ \"]*|deploytix.slot=A|g; \
             s|deploytix.roothash=[^ \"]*|deploytix.roothash={h}|g' {cfg} 2>/dev/null || true",
            h = roothash_a,
            cfg = grub_cfg,
        );
        self.cmd.run("sh", &["-c", &sed])?;

        let _ = self.cmd.run(
            "sh",
            &[
                "-c",
                &format!("umount -R {r}/boot 2>/dev/null || true", r = INSTALL_ROOT),
            ],
        );
        info!("A/B slot state written and boot pointer set to slot A");
        Ok(())
    }

    /// Generate crypttab for LVM thin layout
    fn generate_crypttab_lvm_thin(&self) -> Result<()> {
        if let Some(ref container) = self.luks_lvm_container {
            info!("[Phase 3/6] Generating /etc/crypttab for LVM LUKS container");

            let crypttab_path = format!("{}/etc/crypttab", INSTALL_ROOT);
            if !self.cmd.is_dry_run() {
                fs::create_dir_all(format!("{}/etc", INSTALL_ROOT))?;
            }

            // Get LUKS UUID
            let luks_uuid = configure::encryption::get_luks_uuid(&container.device)?;

            // Determine keyfile path for LVM container
            let lvm_keyfile = if !self.keyfiles.is_empty() {
                self.keyfiles
                    .iter()
                    .find(|k| k.volume_name == "Lvm" || k.volume_name == "LVM")
                    .map(|k| k.keyfile_path.clone())
                    .unwrap_or_else(|| "none".to_string())
            } else {
                "none".to_string()
            };

            let lvm_options =
                crate::install::crypttab::crypttab_options_pub(self.config.disk.integrity);
            let mut content = format!(
                "# /etc/crypttab: LUKS containers for LVM thin provisioning\n\
                 # <target name>  <source device>  <key file>  <options>\n\
                 {}  UUID={}  {}  {}\n",
                container.mapper_name, luks_uuid, lvm_keyfile, lvm_options
            );

            // Add boot LUKS1 entry if boot encryption is enabled
            // Boot always uses discard (LUKS1 doesn't support integrity)
            if let Some(ref boot_container) = self.luks_boot_container {
                let boot_uuid = configure::encryption::get_luks_uuid(&boot_container.device)?;

                let boot_keyfile = self
                    .keyfiles
                    .iter()
                    .find(|k| k.volume_name == "Boot")
                    .map(|k| k.keyfile_path.clone())
                    .unwrap_or_else(|| "none".to_string());

                content.push_str(&format!(
                    "Boot  UUID={}  {}  luks,discard\n",
                    boot_uuid, boot_keyfile
                ));
            }

            if !self.cmd.is_dry_run() {
                fs::write(&crypttab_path, content)?;
            }
            info!("Crypttab written to {}", crypttab_path);
        }
        Ok(())
    }

    /// Setup keyfiles for LVM thin layout with boot encryption
    ///
    /// Creates keyfiles for the LVM LUKS container and the boot LUKS1 container,
    /// enabling automatic unlocking during initramfs.
    fn setup_lvm_thin_keyfiles(&mut self) -> Result<()> {
        info!("[Phase 3/6] Setting up keyfiles for LVM thin boot encryption");

        let password = self
            .config
            .disk
            .encryption_password
            .as_ref()
            .ok_or_else(|| {
                DeploytixError::ValidationError(
                    "Encryption password required for keyfile setup".to_string(),
                )
            })?;

        // Collect containers that need keyfiles
        let mut all_containers: Vec<configure::encryption::LuksContainer> = Vec::new();

        // Add LVM container
        if let Some(ref lvm_container) = self.luks_lvm_container {
            all_containers.push(lvm_container.clone());
        }

        // Add boot container
        if let Some(ref boot_container) = self.luks_boot_container {
            all_containers.push(boot_container.clone());
        }

        if all_containers.is_empty() {
            return Ok(());
        }

        // Recovery installs are rejected for the LVM backends in
        // validate_recovery(), so there is never a volume to adopt here.
        let keyfiles = configure::keyfiles::setup_keyfiles_for_volumes(
            &self.cmd,
            &all_containers,
            password,
            INSTALL_ROOT,
            None,
        )?;

        self.keyfiles = keyfiles;
        info!(
            "Keyfiles created for {} LVM thin volumes",
            all_containers.len()
        );
        Ok(())
    }

    // ==================== SWAP CONFIGURATION METHODS ====================

    /// Configure swap (ZRAM and/or swap file)
    fn configure_swap(&self) -> Result<()> {
        info!(
            "[Phase 3/6] Configuring swap: {:?}",
            self.config.disk.swap_type
        );

        // Use the unified configure_swap function
        configure::swap::configure_swap(&self.cmd, &self.config, INSTALL_ROOT)
    }

    // ==================== SECUREBOOT METHODS ====================

    /// Setup SecureBoot signing
    fn setup_secureboot(&self) -> Result<()> {
        info!("[Phase 4/6] Setting up SecureBoot");

        configure::secureboot::setup_secureboot(&self.cmd, &self.config, INSTALL_ROOT)?;

        // Sign boot files
        configure::secureboot::sign_boot_files(&self.cmd, &self.config, INSTALL_ROOT)?;

        // Print enrollment instructions for user
        configure::secureboot::print_enrollment_instructions(&self.config);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CustomPartitionEntry;

    // ── the pipeline ─────────────────────────────────────────────────────

    fn kinds(config: DeploymentConfig) -> Vec<StepKind> {
        Installer::new(config, true)
            .pipeline()
            .iter()
            .map(|s| s.kind)
            .collect()
    }

    /// The pipeline with every optional feature switched off. This is the
    /// order the install has always run in, written down: if a change to
    /// `pipeline()` reorders or drops one of these, it shows up here rather
    /// than on someone's disk.
    #[test]
    fn a_plain_install_runs_the_expected_steps_in_order() {
        let mut cfg = DeploymentConfig::sample();
        cfg.disk.encryption = false;
        cfg.disk.use_lvm_thin = false;
        cfg.disk.swap_type = SwapType::Partition;
        cfg.system.secureboot = false;
        cfg.packages = Default::default();

        assert_eq!(
            kinds(cfg),
            vec![
                StepKind::Partition,
                StepKind::StorageFormat,
                StepKind::StorageMount,
                StepKind::BaseSystem,
                StepKind::LocalRepo,
                StepKind::Fstab,
                StepKind::ConfigureSystem,
                StepKind::Desktop,
                StepKind::Autostart,
                StepKind::HandheldQuirks,
                StepKind::Extras,
                StepKind::Finalize,
            ]
        );
    }

    /// Setup only exists for backends that have something to set up, and the
    /// crypttab step follows the storage rather than the encryption flag —
    /// an LVM layout writes one whether or not it is encrypted.
    #[test]
    fn the_storage_backend_decides_the_storage_steps() {
        let mut plain = DeploymentConfig::sample();
        plain.disk.encryption = false;
        plain.disk.use_lvm_thin = false;
        let steps = kinds(plain);
        assert!(!steps.contains(&StepKind::StorageSetup));
        assert!(!steps.contains(&StepKind::Crypttab));

        let mut encrypted = DeploymentConfig::sample();
        encrypted.disk.encryption = true;
        encrypted.disk.use_lvm_thin = false;
        let steps = kinds(encrypted);
        assert!(steps.contains(&StepKind::StorageSetup));
        assert!(steps.contains(&StepKind::Crypttab));
        assert!(steps.contains(&StepKind::CustomHooks));

        let mut lvm = DeploymentConfig::sample();
        lvm.disk.encryption = false;
        lvm.disk.use_lvm_thin = true;
        let steps = kinds(lvm);
        assert!(steps.contains(&StepKind::StorageSetup));
        assert!(steps.contains(&StepKind::Crypttab));
    }

    /// Every step in the list is reachable, and the ones that depend on
    /// another step being present are never listed without it.
    #[test]
    fn dependent_steps_never_appear_without_what_they_need() {
        let mut cfg = DeploymentConfig::sample();
        cfg.packages.install_yay = false;
        cfg.packages.install_zen_browser = true;
        cfg.network.backend = crate::config::NetworkBackend::Iwd;

        let steps = kinds(cfg);
        // Both AUR steps build through yay; without it, neither runs.
        assert!(!steps.contains(&StepKind::ZenBrowser));
        assert!(!steps.contains(&StepKind::IwdFrontend));
    }

    /// Progress must climb from the tenth `prepare()` leaves to exactly 1.0,
    /// without a step ever reporting less than the one before it.
    #[test]
    fn progress_is_monotonic_across_the_whole_pipeline() {
        let steps = Installer::new(DeploymentConfig::sample(), true).pipeline();
        let total: u32 = steps.iter().map(|s| s.weight).sum();
        assert!(total > 0);

        let mut done = 0u32;
        let mut last = 0.0f32;
        for step in &steps {
            let progress = 0.10 + 0.90 * (done as f32 / total as f32);
            assert!(
                progress >= last,
                "{} went backwards: {} after {}",
                step.status,
                progress,
                last
            );
            assert!((0.10..1.0).contains(&progress), "{progress} out of range");
            last = progress;
            done += step.weight;
        }
        assert_eq!(done, total);
    }

    /// A config whose layout matches the scratch disk the ignored tests
    /// below expect: EFI, BOOT, then ROOT/USR/VAR/HOME as partitions 3-6.
    fn recovery_config(device: &str, keyfile: Option<&str>) -> DeploymentConfig {
        let mut cfg = DeploymentConfig::sample();
        cfg.disk.device = device.to_string();
        cfg.disk.filesystem = Filesystem::Btrfs;
        cfg.disk.encryption = true;
        cfg.disk.encryption_password = Some("unused-for-adoption".to_string());
        cfg.disk.swap_type = SwapType::ZramOnly;
        cfg.disk.use_lvm_thin = false;
        cfg.disk.partitions = vec![
            CustomPartitionEntry {
                mount_point: "/".to_string(),
                label: None,
                size_mib: 6144,
                encryption: None,
            },
            CustomPartitionEntry {
                mount_point: "/usr".to_string(),
                label: None,
                size_mib: 8192,
                encryption: None,
            },
            CustomPartitionEntry {
                mount_point: "/var".to_string(),
                label: None,
                size_mib: 4096,
                encryption: None,
            },
            CustomPartitionEntry {
                mount_point: "/home".to_string(),
                label: None,
                size_mib: 0,
                encryption: None,
            },
        ];
        cfg.disk.recovery.reuse_home = true;
        cfg.disk.recovery.home_keyfile = keyfile.map(str::to_string);
        cfg.disk.recovery.allow_passphrase_fallback = false;
        cfg
    }

    /// Resolving a recovery install reads the disk and verifies the
    /// credential for real, so it needs a scratch disk. Ignored by default;
    /// set one up with:
    ///
    /// ```sh
    /// truncate -s 40G /tmp/rec.img
    /// sfdisk /tmp/rec.img <<'PARTS'
    /// label: gpt
    /// unit: sectors
    /// start=2048,     size=1048576,  type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name="EFI"
    /// start=1050624,  size=4194304,  type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name="BOOT"
    /// start=5244928,  size=12582912, type=4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709, name="ROOT"
    /// start=17827840, size=16777216, type=3B8F8425-20E0-4F3B-907F-1A25A76F98E8, name="USR"
    /// start=34605056, size=8388608,  type=4D21B016-B534-45C2-A9FB-5C16E091FD2D, name="VAR"
    /// start=42993664, size=40892383, type=933AC7E1-2EB4-4F13-B844-0E14E2AEF915, name="HOME"
    /// PARTS
    /// losetup -f --show /tmp/rec.img   # assume /dev/loop0
    /// partx -a /dev/loop0
    /// head -c 512 /dev/urandom > /tmp/good.key
    /// head -c 512 /dev/urandom > /tmp/bad.key
    /// cryptsetup luksFormat --type luks2 --batch-mode \
    ///     --key-file /tmp/good.key /dev/loop0p6
    /// cargo test --lib install::installer -- --ignored
    /// ```
    const SCRATCH_DEVICE: &str = "/dev/loop0";

    /// HOME's extent from the scratch disk above.
    const HOME_START: u64 = 42_993_664;
    const HOME_SECTORS: u64 = 40_892_383;

    fn scratch_layout(cfg: &DeploymentConfig) -> ComputedLayout {
        // 40 GiB, matching the scratch image.
        compute_layout_from_config(&cfg.disk, 40 * 1024).expect("layout computes")
    }

    /// The whole contract of the prepare phase: identify the existing home,
    /// prove the credential opens it, and pin it to its exact on-disk extent
    /// — all before anything is written.
    #[test]
    #[ignore = "needs a prepared scratch disk (see the module docs)"]
    fn resolves_and_pins_the_existing_home() {
        let cfg = recovery_config(SCRATCH_DEVICE, Some("/tmp/good.key"));
        let installer = Installer::new(cfg, false);
        let mut layout = scratch_layout(&installer.config);

        let plan = installer
            .resolve_recovery(&mut layout)
            .expect("the existing home must resolve");

        assert_eq!(plan.home_partition.node, "/dev/loop0p6");
        assert!(plan.home_partition.is_luks());
        assert!(plan.adopt_spec().is_some_and(|a| a.matches("Home")));

        let home = layout
            .partitions
            .iter()
            .find(|p| p.mount_point.as_deref() == Some("/home"))
            .expect("layout has /home");
        let pin = home.pinned.as_ref().expect("/home must be pinned");
        assert_eq!(pin.start_sector, HOME_START);
        assert_eq!(pin.size_sectors, HOME_SECTORS);
        assert!(
            pin.part_uuid.is_some(),
            "the original PARTUUID is carried over"
        );

        // Nothing else may be pinned — the rest of the disk is erased.
        assert_eq!(
            layout
                .partitions
                .iter()
                .filter(|p| p.pinned.is_some())
                .count(),
            1
        );

        // And the table that would actually be written preserves the extent
        // verbatim, with no other partition placed over it.
        let script = crate::disk::partitioning::build_sfdisk_script(
            SCRATCH_DEVICE,
            &layout,
            512,
            40 * 1024 * 1024 * 1024 / 512,
        )
        .expect("the pinned layout must produce a valid table");
        assert!(
            script.contains(&format!(
                "/dev/loop0p6 : start={}, size={}",
                HOME_START, HOME_SECTORS
            )),
            "HOME not preserved in the generated table:\n{}",
            script
        );
    }

    /// A wrong keyfile must stop the install in the prepare phase, while the
    /// disk is still intact. Failing later would leave it repartitioned and
    /// the preserved data gone.
    #[test]
    #[ignore = "needs a prepared scratch disk (see the module docs)"]
    fn a_wrong_keyfile_fails_before_anything_is_written() {
        let cfg = recovery_config(SCRATCH_DEVICE, Some("/tmp/bad.key"));
        let installer = Installer::new(cfg, false);
        let mut layout = scratch_layout(&installer.config);

        let err = installer
            .resolve_recovery(&mut layout)
            .expect_err("an unrelated keyfile must be rejected")
            .to_string();
        assert!(err.contains("does not unlock"), "unexpected error: {}", err);

        assert!(
            layout.partitions.iter().all(|p| p.pinned.is_none()),
            "nothing may be pinned when the credential fails"
        );
    }

    /// The layout's /home has to be the partition the disk actually holds;
    /// pinning a different number would preserve the wrong extent.
    #[test]
    #[ignore = "needs a prepared scratch disk (see the module docs)"]
    fn a_layout_whose_home_is_a_different_partition_is_refused() {
        let mut cfg = recovery_config(SCRATCH_DEVICE, Some("/tmp/good.key"));
        // Drop /var so /home lands at partition 5 rather than 6.
        cfg.disk.partitions.retain(|p| p.mount_point != "/var");
        let installer = Installer::new(cfg, false);
        let mut layout = scratch_layout(&installer.config);

        let err = installer
            .resolve_recovery(&mut layout)
            .expect_err("a mismatched partition number must be refused")
            .to_string();
        assert!(
            err.contains("partition 6") && err.contains("partition 5"),
            "unexpected error: {}",
            err
        );
    }
}
