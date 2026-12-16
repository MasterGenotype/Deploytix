# Transactional Immutable Root — LVM A/B (dm-verity)

Deploytix can deploy a **transactional immutable** system on the **LVM thin**
layout using an **A/B dual-slot** model with **dm-verity** read-only roots. It is
the LVM-native counterpart to the btrfs backend in
[`IMMUTABLE_SYSTEM.md`](IMMUTABLE_SYSTEM.md); pick whichever matches your disk
layout. When enabled:

- **Two root logical volumes (`root_a`, `root_b`) alternate.** The active slot is
  mounted **read-only** and **dm-verity** integrity-checked; any tampering with an
  on-disk block yields an I/O error instead of corrupt data.
- **`/usr` lives inside the root image** (a single verity-protected tree), so
  `/lib`, `/lib64`, `/bin`, `/sbin` — symlinks into `/usr` — are covered too.
- **Updates are transactional**: `deploytix update` builds the *inactive* slot and
  flips the boot pointer, taking effect on the next reboot. The running slot is
  never touched, so an interrupted or failed update is a no-op.
- **`deploytix rollback`** flips back to the other slot (its image + verity hash
  are intact) — fast and reversible.
- **`/etc` is a writable overlay** (lower = the read-only image `/etc`, upper on a
  persistent `etc_overlay` LV). **`/var`, `/home`** are persistent and shared
  across slots.

Enable it at install time with the wizard prompt *"Enable transactional immutable
root?"* on an LVM-thin config, or `immutable_root = true` with `use_lvm_thin =
true` in the config's `[disk]`/`[packages]`. dm-verity is implied. This backend is
mutually exclusive with the btrfs one (grub-btrfs is not used).

---

## Layout

Logical volumes on the thin pool (inside the LUKS container when encrypted):

| LV | Mount | State | In a slot |
|----|-------|-------|-----------|
| `root_a` | `/` (slot A) | read-only, dm-verity | ✅ |
| `root_b` | `/` (slot B) | read-only, dm-verity | ✅ |
| `hash_a` | — | dm-verity Merkle tree for A | ✅ |
| `hash_b` | — | dm-verity Merkle tree for B | ✅ |
| `var` | `/var` | read-write | ❌ (persistent, shared) |
| `home` | `/home` | read-write | ❌ (persistent, shared) |
| `etc_overlay` | `/etc` overlay upper | read-write | ❌ (persistent, shared) |

`/boot` and EFI are ordinary partitions, shared across slots.

### Slot pointer

The active slot and each slot's verity **root hash** are recorded in a small state
file on the shared `/boot`:

```
# /boot/deploytix-slots.conf
active=A
vg=<volume-group>
roothash_a=<hex>
roothash_b=<hex>
```

The default GRUB entry carries `deploytix.slot=<X> deploytix.roothash=<hashX> ro`
on its kernel cmdline. **Activation is a sed-rewrite of those two tokens in
`/boot/grub/grub.cfg`** — never `grub-mkconfig`, whose `grub-probe` cannot
canonicalize the dm-verity root device.

---

## Boot flow

1. GRUB's default entry sets `deploytix.slot=<X>` and `deploytix.roothash=<hashX>`.
2. The `verity-ab` initramfs hook (a custom mount handler):
   - opens the LUKS container (if encrypted) and activates the VG (`encrypt` +
     `lvm2` hooks);
   - reads `deploytix.slot`/`deploytix.roothash` from `/proc/cmdline`;
   - `veritysetup open`s the slot's `root_*` LV against its `hash_*` tree and the
     root hash, as `/dev/mapper/deploytix_root`;
   - mounts that device **read-only** as `/`;
   - layers a writable overlay over `/etc` (upper/work on the `etc_overlay` LV).
3. `/var`, `/home`, `/boot` and EFI are mounted post-`switch_root` by systemd from
   `/etc/fstab` (stable UUIDs), avoiding double-mount races with the handler.

---

## Updating: `deploytix update`

```
deploytix update                 # full pacman -Syu into the inactive slot
deploytix update vim git         # install only these; nothing is upgraded
deploytix update ./pkg/*.pkg.tar.zst   # install local package files (pacman -U)
deploytix update --reboot        # reboot automatically once staged
deploytix -n update              # dry-run: print the plan, change nothing
```

What it does (active = A → target = B):

1. Mounts `root_b` read-write and `rsync`s the running root tree into it
   (`--delete`, excluding `/var`, `/home`, `/boot` and pseudo-filesystems).
2. `artix-chroot`s the slot and runs `pacman -Syu` with no packages named, or
   `pacman -S <names>` (install only, no upgrade — see `IMMUTABLE_SYSTEM.md`,
   *Installing without upgrading*); local `.pkg.tar.zst` files go through
   `pacman -U`. Then `mkinitcpio -P`.
   pacman's questions go to the user, as on the btrfs backend (see
   `IMMUTABLE_SYSTEM.md`, *Updating*).
3. Freezes the slot and `veritysetup format`s a fresh hash tree → new root hash.
4. Repoints the boot pointer (grub.cfg first), then records the hash +
   `active=B` in the slot-state file, which is replaced atomically
   (temp file + rename). **Reboot to activate.**
5. On any failure, the half-built slot is abandoned and the running slot + boot
   pointer are left untouched.

When a second update composes onto a slot already staged this session (running
A, staged B), boot is first pointed back at A, and only pointed at B again once
B has been resealed. A crash while B is mounted read-write therefore boots A,
not an unsealed B. If that repoint fails, the update stops before touching B.

`update` and `rollback` take the same lock (`/run/deploytix-update.lock`), so a
rollback cannot flip the pointer while an update is rewriting a slot.

---

## Rolling back: `deploytix rollback`

```
deploytix rollback --list        # show both slots, hashes, and the active marker
deploytix rollback               # flip to the other slot
deploytix rollback A             # activate a specific slot
deploytix rollback --reboot      # activate immediately
```

Rollback only moves the boot pointer (both slot images + hashes remain), so it is
itself reversible — flip "forward" again with another rollback.

---

## Direct-pacman prevention

Enforcement is the **read-only, verity-checked `/usr`** itself: a direct
`pacman -Syu` cannot modify it, so it fails. Installs also drop the shared
`/etc/profile.d/deploytix-immutable.sh` nudge (same as the btrfs backend) that
intercepts *interactive* `pacman` upgrade/install/remove and points you at
`deploytix update`. `command pacman …` bypasses it.

---

## Caveats & limitations

- **Shared `/boot`.** The kernel and initramfs live on the shared `/boot`
  partition, so a rollback restores userspace but boots the most recently
  installed kernel. The `verity-ab` hook is version-independent, so this is safe;
  only kernel *contents* are not per-slot.
- **Per-slot package DB.** The pacman database is deliberately *not* shared: it
  lives at `/usr/lib/sysimage/pacman` inside each slot's sealed root and is
  bind-mounted back onto `/var/lib/pacman`, so a slot flip restores the database
  along with the files it describes. `DBPath` stays at its default; the bind is
  the whole mechanism. Existing installs are migrated by the next
  `deploytix update`, which seeds the target slot's copy from the shared one
  without touching the running slot's. (Same design as the btrfs backend — see
  `src/immutable/pacman_db.rs`.)
- **`/etc` overlay is shared, not per-slot.** Runtime `/etc` edits live in the
  persistent `etc_overlay` upper and apply to whichever slot is active; they are
  not versioned with a slot.
- **Root-hash trust.** The active slot's root hash is passed on the (GRUB) kernel
  cmdline. For a full chain of trust, combine with SecureBoot / a signed cmdline;
  by itself dm-verity guarantees integrity of the *image* against the pinned hash,
  not the provenance of the hash.
- **No automatic boot-count fallback.** A bad activated slot is escaped manually:
  edit `deploytix.slot`/`deploytix.roothash` at the GRUB prompt, or boot the good
  slot and run `deploytix rollback`.
- **Storage.** Two full root images (thin-provisioned, so physical use tracks
  actual data).
- **Updates compose within a session.** `run_update` derives its target from the
  slot the system actually booted (`running_slot()`, reading `deploytix.slot=`
  from the cmdline) rather than from `state.active`, which means "boots next".
  A second update before rebooting builds into the already-staged slot, skipping
  the root rsync so the earlier update is not reverted; `select_target_slot()`
  is asserted never to return the running slot, since building there would mount
  a live dm-verity data device read-write. See
  `docs/IMMUTABLE_SET_COMPOSITION.md`.
- **A failed compose loses the staged update.** Composing writes directly into
  the slot the boot pointer already names — LVM offers no cheap snapshot to
  branch from, unlike btrfs. If that transaction fails, the slot's image no
  longer matches its recorded root hash, so the boot pointer is moved back to
  the running slot and the staged update is discarded. The running system is
  never at risk; the staged work is.

---

## Implementation map

| Concern | Location |
|---------|----------|
| Config flag + backend selection (`immutable_lvm_ab`) | `src/config/deployment.rs` |
| A/B volume layout | `src/disk/lvm.rs` (`immutable_ab_thin_volumes`, `ab`) |
| dm-verity helpers | `src/configure/crypto/verity.rs` |
| `verity-ab` initramfs hook + MODULES/HOOKS/BINARIES | `src/configure/system/hooks.rs`, `src/configure/system/mkinitcpio.rs` |
| Read-only fstab (`/`+`/etc` via handler) | `src/install/fstab.rs` (`generate_fstab_lvm_ab`) |
| Two-slot GRUB cmdline | `src/configure/boot/bootloader.rs` (`configure_grub_defaults_lvm_ab`) |
| Install-time slot build + verity sealing | `src/install/installer.rs` (`*_lvm_ab_*`, `finalize_immutable_ab`) |
| `update`/`rollback` engine + boot pointer | `src/immutable/lvm_ab.rs` |
| CLI dispatch (btrfs vs LVM A/B) | `src/main.rs` |
