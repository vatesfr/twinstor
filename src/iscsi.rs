use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

use crate::config::Config;

/// A DRBD device presenting fewer than this many 512-byte sectors is a
/// half-attached device briefly reporting a phantom size (the source of
/// "cmd exceeds last lba 64" errors), not a real TwinStor volume, which is
/// GB-scale (hundreds of millions of sectors). A backstore built on a phantom
/// publishes a malformed LUN that the node's own loopback initiator reads past
/// the end of, giving I/O errors and then a fence or reboot. The 1 MiB floor
/// is far above the phantom and far below any real SR volume.
const MIN_SANE_LUN_SECTORS: u64 = 2048;
/// Bounded wait for the DRBD device to present its real size before building.
/// A force_primary that just ran usually settles in under a second, so a short
/// retry closes the window without a full tick's delay; if it never settles,
/// start() bails and the caller holds and retries next tick.
const DEVICE_READY_TRIES: u32 = 5;
const DEVICE_READY_GAP: Duration = Duration::from_millis(200);

/// Whether a reported sector count is the phantom (half-attached) size rather
/// than a real volume. Separate so the floor is unit-tested without a device.
fn is_phantom_size(sectors: u64) -> bool {
    sectors < MIN_SANE_LUN_SECTORS
}

/// The sector count the kernel is currently presenting for `device`, or None if
/// it cannot be read. Resolves symlinks (such as /dev/drbd/by-res/…) to /dev/drbdN
/// so the sysfs lookup lands on the real block device.
fn device_sectors(device: &Path) -> Option<u64> {
    let real = std::fs::canonicalize(device).ok()?;
    let name = real.file_name()?.to_str()?;
    std::fs::read_to_string(format!("/sys/block/{name}/size"))
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

/// Whether `device` presents its real size, retried briefly (see the
/// atomic-publish gate in start()).
async fn device_presents_real_size(device: &Path) -> bool {
    for attempt in 0..DEVICE_READY_TRIES {
        match device_sectors(device) {
            Some(s) if !is_phantom_size(s) => return true,
            other => warn!(
                device = %device.display(),
                sectors = ?other,
                "DRBD device not presenting its real size yet (phantom/half-attached); \
                 waiting before building the iSCSI target"
            ),
        }
        if attempt + 1 < DEVICE_READY_TRIES {
            tokio::time::sleep(DEVICE_READY_GAP).await;
        }
    }
    false
}

/// Lift a cut of this host's portal left by a loser's teardown (or an
/// operator's discard), once the target exports nothing or a complete LUN.
/// The portal's sockets go first (`lift_portal_cut`).
async fn lift_leftover_cut(port: u16) {
    if !cfg!(test) && !lift_portal_cut(port).await {
        warn!("could not remove a leftover block on this host's iSCSI portal");
    }
}

#[async_trait::async_trait]
pub trait IscsiControl: Send + Sync {
    async fn start(&mut self, config: &Config) -> Result<()>;
    async fn stop(&mut self) -> Result<()>;
    /// Release the DRBD device (the backstore, and with it the LUN) but leave
    /// the target and its portal in place, for the next start() to rebuild the
    /// LUN in place. Only while the portal is cut (`block_portal_logins`): a
    /// reachable LUN-less target answers on a virtual, write-protected LUN 0.
    /// `port` is this host's portal (the cut is checked on it).
    async fn release_device(&mut self, port: u16) -> Result<()> {
        let _ = port;
        self.stop().await
    }
    /// Whether this process exports the target (started, not stopped or
    /// released since).
    fn is_active(&self) -> bool {
        true
    }
}

/// The targetcli commands the controller issues, behind a seam so the
/// start/stop bookkeeping is unit-tested without LIO.
#[async_trait::async_trait]
trait TargetCli: Send + Sync {
    /// Run one targetcli command; Err on failure or timeout.
    async fn run(&self, cmd: &str) -> Result<()>;
    /// `targetcli ls <path>` output; None on failure or timeout.
    async fn ls(&self, path: &str) -> Option<String>;
    /// Whether a cut of this host's portal is in place (`portal_cut_present`).
    async fn cut_present(&self, port: u16) -> Option<bool>;
    /// Whether the full cut (the loopback included) is in place
    /// (`full_portal_cut_present`).
    async fn full_cut_present(&self, port: u16) -> Option<bool>;
}

struct RealTargetCli;

#[async_trait::async_trait]
impl TargetCli for RealTargetCli {
    async fn run(&self, cmd: &str) -> Result<()> {
        run_targetcli(cmd).await
    }
    async fn ls(&self, path: &str) -> Option<String> {
        // Bounded so a wedged targetcli cannot freeze the tick.
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            tokio::process::Command::new("targetcli")
                .arg(format!("ls {path}"))
                .kill_on_drop(true)
                .output(),
        )
        .await
        .ok()?
        .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }
    async fn cut_present(&self, port: u16) -> Option<bool> {
        portal_cut_present(port).await
    }
    async fn full_cut_present(&self, port: u16) -> Option<bool> {
        full_portal_cut_present(port).await
    }
}

pub struct IscsiController {
    active: bool,
    // Remembered from the last start() so stop() can close the listening
    // portal first during teardown (see stop()).
    portal_spec: Option<(String, u16)>,
    // Whether this process has already settled if a target it did not build
    // itself exists (see stop()). `active` starts false on every daemon start
    // while LIO keeps whatever an earlier run exported.
    adoption_checked: bool,
    // release_device() left this process's target and portal in place
    // (`portal_spec`), LUN-less behind the cut: start() rebuilds the LUN
    // without touching the portal.
    released_in_place: bool,
    cli: Box<dyn TargetCli>,
}

impl IscsiController {
    pub fn new() -> Self {
        Self::with_cli(Box::new(RealTargetCli))
    }

    fn with_cli(cli: Box<dyn TargetCli>) -> Self {
        Self {
            active: false,
            portal_spec: None,
            adoption_checked: false,
            released_in_place: false,
            cli,
        }
    }
}

#[async_trait::async_trait]
impl IscsiControl for IscsiController {
    async fn start(&mut self, config: &Config) -> Result<()> {
        if self.active {
            return Ok(());
        }

        let iqn = &config.iscsi.target_iqn;
        let device = &config.storage.drbd_device;
        let port = config.iscsi.portal_port;
        let serial = &config.iscsi.lun_serial;
        info!(iqn = %iqn, device = %device.display(), serial = %serial, "starting iSCSI target");

        if self.released_in_place {
            return self.rebuild_lun_in_place(device, serial).await;
        }

        let chap_expected = config.iscsi.chap_user.is_some()
            && config.iscsi.chap_password.is_some()
            && config.iscsi.initiator_iqns.is_some();
        // A daemon restart forgets a release in place: recognise this host's
        // own LUN-less target (portal kept, no backstore) and rebuild it in
        // place too, rather than clearconfig deleting the portal (the delete
        // LIO can hang on). One snapshot governs both decisions. Unknown
        // must neither clear a live target nor cache a missing one as active.
        let listing = self
            .cli
            .ls("/iscsi")
            .await
            .filter(|listing| !listing.trim().is_empty())
            .context("cannot confirm the iSCSI target configuration; retrying")?;
        // A target found disabled, or without the access entry of one of its
        // initiators (a teardown cut short inside clearconfig leaves exactly
        // that), is never adopted. Behind a portal cut (or when that cannot
        // be read) it is repaired in place: clearconfig there can hang on a
        // session the cut keeps from closing. Without a cut it takes the
        // clean rebuild below.
        let initiators: Vec<String> = if chap_expected {
            config.iscsi.initiator_iqns.clone().unwrap_or_default()
        } else {
            Vec::new()
        };
        if target_damaged(&listing, iqn, &initiators)
            && self.cli.cut_present(port).await != Some(false)
        {
            return self.repair_in_place(config, &listing, &initiators).await;
        }
        if released_leftover(&listing, iqn, chap_expected, &initiators)
            && !self.target_left_over().await
        {
            info!("found a released target from an earlier daemon run; rebuilding its LUN");
            self.portal_spec = Some((iqn.clone(), port));
            self.released_in_place = true;
            return self.rebuild_lun_in_place(device, serial).await;
        }
        if target_is_configured(&listing, iqn, chap_expected, &initiators) {
            info!("iSCSI target already configured, skipping setup");
            lift_leftover_cut(port).await;
            self.active = true;
            self.adoption_checked = true;
            self.portal_spec = Some((iqn.clone(), port));
            return Ok(());
        }

        // From here this process mutates LIO itself. Until the build completes
        // (it can fail, or be cancelled by the caller's timeout, after the
        // backstore exists) the next stop() must check for what was left
        // instead of trusting that nothing is exported.
        self.adoption_checked = false;

        // Clean slate and configure from scratch
        info!("clearing existing iSCSI configuration");
        if let Err(e) = self.cli.run("clearconfig confirm=True").await {
            warn!(error = %e, "clearconfig failed (may be empty, continuing)");
        }
        // Nothing is exported now, and the portal opens last: a cut left over
        // from a loser's teardown can go.
        lift_leftover_cut(port).await;

        // Atomic-publish gate: never build the backstore on a device that is
        // not presenting its real size. LIO records the device size when the
        // backstore is created, so a device caught mid-promote (a phantom of
        // about 64 sectors) produces a malformed LUN that the local loopback
        // initiator reads past, giving I/O errors and a fence. The check runs
        // right before create (with a short retry for a just-issued
        // force_primary to settle), so only one command separates them. With
        // the portal opened last (below), publication is atomic: an initiator
        // can only reach a correctly sized LUN. On a persistent phantom, bail;
        // the caller holds and retries, and the cleared config gives the
        // loopback connection-refused, never a malformed LUN.
        if !device_presents_real_size(device).await {
            bail!(
                "iSCSI target not built: DRBD device {} is not presenting its real size \
                 (phantom/half-attached); holding to avoid publishing a malformed LUN",
                device.display()
            );
        }

        self.cli
            .run(&format!(
                "/backstores/block create twinstor {}",
                device.display()
            ))
            .await?;

        let serial_path = "/sys/kernel/config/target/core/iblock_0/twinstor/wwn/vpd_unit_serial";
        tokio::fs::write(serial_path, format!("{serial}\n"))
            .await
            .with_context(|| format!("setting LUN serial at {serial_path}"))?;

        self.cli.run(&format!("/iscsi create {iqn}")).await?;
        self.cli
            .run(&format!(
                "/iscsi/{iqn}/tpg1/luns create /backstores/block/twinstor"
            ))
            .await?;

        if let (Some(user), Some(pass), Some(initiators)) = (
            &config.iscsi.chap_user,
            &config.iscsi.chap_password,
            &config.iscsi.initiator_iqns,
        ) {
            self.cli.run(&format!(
                "/iscsi/{iqn}/tpg1 set attribute authentication=1 demo_mode_write_protect=0 generate_node_acls=0"
            )).await?;
            for initiator in initiators {
                self.cli
                    .run(&format!("/iscsi/{iqn}/tpg1/acls create {initiator}"))
                    .await?;
                self.cli
                    .run(&format!(
                        "/iscsi/{iqn}/tpg1/acls/{initiator} set auth userid={user} password={pass}"
                    ))
                    .await?;
            }
            // XCP-ng's SM performs CHAP-authenticated SendTargets discovery
            // whenever the SR has CHAP credentials; LIO rejects that unless
            // discovery auth is enabled with the same credentials (otherwise
            // sr-probe/sr-create fail with "discovery login rejected").
            self.cli
                .run(&format!(
                    "/iscsi set discovery_auth enable=1 userid={user} password={pass}"
                ))
                .await?;
        } else {
            self.cli.run(&format!(
                "/iscsi/{iqn}/tpg1 set attribute authentication=0 demo_mode_write_protect=0 generate_node_acls=1"
            )).await?;
        }
        self.cli
            .run(&format!("/iscsi/{iqn}/tpg1/portals delete 0.0.0.0 {port}"))
            .await
            .ok();
        self.cli
            .run(&format!("/iscsi/{iqn}/tpg1/portals create 0.0.0.0 {port}"))
            .await?;
        self.cli.run("saveconfig").await?;

        self.active = true;
        self.adoption_checked = true;
        self.portal_spec = Some((iqn.clone(), port));
        info!("iSCSI target started");
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        if !self.active {
            // After a daemon restart nothing has adopted the target an earlier
            // run exported (only start() does), yet LIO still holds the DRBD
            // device open through it. A teardown path reached before start()
            // (the isolated stand-down, the split-brain loser, a stuck-Primary
            // demote) would otherwise skip the stop and fail its demote with
            // the device held open. Check once per process; when in doubt, tear
            // down (deleting an absent target is harmless). Later stops on a
            // target this process stopped itself stay a cheap no-op.
            if self.adoption_checked {
                return Ok(());
            }
            // Settled only once the probe answered "nothing here", or the
            // teardown below completed: a caller timeout that cancels this
            // stop part-way must leave the next one looking again.
            if !self.target_left_over().await {
                self.adoption_checked = true;
                return Ok(());
            }
            warn!("an iSCSI target from an earlier daemon run is still exported; stopping it");
        }

        info!("stopping iSCSI target");

        // Close the listening portal before dismantling the target: with the
        // socket gone, retrying initiators get connection-refused at once
        // instead of parking 15 s login threads inside LIO. A login storm
        // against a half-torn-down target can delay the next start()'s
        // configfs writes past the wedge watchdog, which then self-fences the
        // node.
        let spec = self.portal_spec.take();
        if let Some((iqn, port)) = &spec {
            self.cli
                .run(&format!("/iscsi/{iqn}/tpg1/portals delete 0.0.0.0 {port}"))
                .await
                .ok();
        }
        // Deleting the backstore is what releases the DRBD device: rtslib
        // removes every LUN that maps the storage object with it. Already
        // absent counts as released.
        let backstore_gone = self
            .cli
            .run("/backstores/block delete twinstor")
            .await
            .is_ok()
            || !self.target_left_over().await;
        // Then drop the target itself, now LUN-less, so no listener or ACL
        // lingers. By IQN when this process built it; a target adopted from an
        // earlier run has no known IQN, and clearconfig is what start() runs
        // anyway. A failure here holds no device: start() rebuilds from a
        // cleared config whatever is left.
        let target_cmd = match &spec {
            Some((iqn, _)) => format!("/iscsi delete {iqn}"),
            None => "clearconfig confirm=True".to_string(),
        };
        if let Err(e) = self.cli.run(&target_cmd).await {
            warn!(error = %e, "iSCSI backstore released, but the empty target could not be removed");
        }
        // The live state no longer depends on saveconfig: whatever it answers,
        // this process is not exporting. A backstore that is still there leaves
        // the next stop() to look again rather than trust a no-op.
        self.active = false;
        self.adoption_checked = backstore_gone;
        if let Err(e) = self.cli.run("saveconfig").await {
            // Only the persisted copy is stale; the live target is down, which
            // is what callers act on.
            warn!(error = %e, "iSCSI target stopped, but saveconfig failed");
        }
        if !backstore_gone {
            bail!(
                "iSCSI teardown incomplete (backstore delete failed): LIO may still hold the device"
            );
        }
        info!("iSCSI target stopped");
        Ok(())
    }

    fn is_active(&self) -> bool {
        self.active
    }

    async fn release_device(&mut self, port: u16) -> Result<()> {
        // A target this process did not build (a daemon restart, the
        // operator's command) behind the full cut: release only its device
        // too. The full teardown's clearconfig deletes the ACLs, which can
        // wait for good on a session the cut keeps from closing, and a
        // caller's bound then cuts it short with the TPG disabled and ACLs
        // half gone. The next start() rebuilds the LUN in place.
        if !self.active && self.cli.full_cut_present(port).await == Some(true) {
            return self.release_leftover_in_place().await;
        }
        // Otherwise only a target this process built and still exports is
        // released in place; anything else gets the full teardown.
        if !self.active || self.portal_spec.is_none() {
            return self.stop().await;
        }
        // Deleting the portal or the target resets LIO's portal thread, which
        // a login timed out under frozen I/O can leave unable to answer: the
        // delete then hangs in the kernel for good. The backstore alone holds
        // the device, and its delete never waits on that thread.
        info!("releasing the DRBD device from the iSCSI target; the cut portal stays in place");
        let gone = self
            .cli
            .run("/backstores/block delete twinstor")
            .await
            .is_ok()
            || !self.target_left_over().await;
        if !gone {
            bail!("iSCSI backstore delete failed: LIO may still hold the device");
        }
        self.active = false;
        self.adoption_checked = true;
        self.released_in_place = true;
        Ok(())
    }
}

impl IscsiController {
    /// `release_device` for a target an earlier run (or another process)
    /// exported, behind the full cut: delete only the backstore, which holds
    /// the device; the target, its ACLs and its portal stay, LUN-less behind
    /// the cut, for the next start() to rebuild the LUN in place
    /// (`released_leftover`).
    async fn release_leftover_in_place(&mut self) -> Result<()> {
        if self.adoption_checked {
            return Ok(());
        }
        if !self.target_left_over().await {
            self.adoption_checked = true;
            return Ok(());
        }
        info!(
            "an iSCSI target from an earlier run is still exported behind the full portal cut: \
             releasing only its device (the backstore); the target and its portal stay for the \
             next start to rebuild the LUN in place"
        );
        let gone = self
            .cli
            .run("/backstores/block delete twinstor")
            .await
            .is_ok()
            || !self.target_left_over().await;
        if !gone {
            bail!("iSCSI backstore delete failed: LIO may still hold the device");
        }
        self.adoption_checked = true;
        Ok(())
    }

    /// start() on a target found disabled or without the access entry of one
    /// of its initiators while a portal cut is (or may be) in place: no
    /// clearconfig, whose ACL deletes can wait for good on a session the cut
    /// keeps from closing. Re-create the missing ACLs, enable the TPG, and
    /// either rebuild a missing LUN in place or map the existing one to the
    /// re-created ACLs; the cut is lifted last.
    async fn repair_in_place(
        &mut self,
        config: &Config,
        listing: &str,
        initiators: &[String],
    ) -> Result<()> {
        let iqn = &config.iscsi.target_iqn;
        let port = config.iscsi.portal_port;
        let sub = target_subtree(listing, iqn).unwrap_or_default();
        warn!(
            heal_event = "iscsi_target_repair",
            disabled = tpg_disabled(&sub),
            "the iSCSI target is disabled or lacks an initiator's access entry, and this host's \
             portal is cut: repairing it in place (no clearconfig behind the cut)"
        );
        self.adoption_checked = false;
        let mut added = Vec::new();
        for initiator in initiators.iter().filter(|i| !acl_listed(&sub, i)) {
            self.cli
                .run(&format!(
                    "/iscsi/{iqn}/tpg1/acls create {initiator} add_mapped_luns=false"
                ))
                .await?;
            if let (Some(user), Some(pass)) = (&config.iscsi.chap_user, &config.iscsi.chap_password)
            {
                self.cli
                    .run(&format!(
                        "/iscsi/{iqn}/tpg1/acls/{initiator} set auth userid={user} password={pass}"
                    ))
                    .await?;
            }
            added.push(initiator.clone());
        }
        if tpg_disabled(&sub) {
            self.cli.run(&format!("/iscsi/{iqn}/tpg1 enable")).await?;
        }
        if sub.contains("[LUNs: 0]") {
            // The LUN goes back mapped to every ACL, the re-created ones
            // included, and the rebuild lifts the cut last.
            self.portal_spec = Some((iqn.clone(), port));
            self.released_in_place = true;
            return self
                .rebuild_lun_in_place(&config.storage.drbd_device, &config.iscsi.lun_serial)
                .await;
        }
        for initiator in &added {
            self.cli
                .run(&format!(
                    "/iscsi/{iqn}/tpg1/acls/{initiator} create mapped_lun=0 tpg_lun_or_backstore=lun0"
                ))
                .await?;
        }
        self.cli.run("saveconfig").await?;
        lift_leftover_cut(port).await;
        self.active = true;
        self.adoption_checked = true;
        self.portal_spec = Some((iqn.clone(), port));
        info!("iSCSI target repaired in place");
        Ok(())
    }

    /// start() after release_device(): the target, its access settings and
    /// its portal are still in place, cut off; put the backstore and the LUN
    /// back, then lift the cut. The portal is never touched.
    async fn rebuild_lun_in_place(&mut self, device: &Path, serial: &str) -> Result<()> {
        let Some((iqn, port)) = self.portal_spec.clone() else {
            self.released_in_place = false;
            bail!("iSCSI target released in place without a known portal");
        };
        if !device_presents_real_size(device).await {
            bail!(
                "iSCSI LUN not rebuilt: DRBD device {} is not presenting its real size \
                 (phantom/half-attached); holding to avoid publishing a malformed LUN",
                device.display()
            );
        }
        // From here LIO may hold the device again until this completes; a
        // failure part-way leaves the next start() the full rebuild.
        self.adoption_checked = false;
        self.released_in_place = false;
        self.cli
            .run(&format!(
                "/backstores/block create twinstor {}",
                device.display()
            ))
            .await?;
        let serial_path = "/sys/kernel/config/target/core/iblock_0/twinstor/wwn/vpd_unit_serial";
        tokio::fs::write(serial_path, format!("{serial}\n"))
            .await
            .with_context(|| format!("setting LUN serial at {serial_path}"))?;
        // The ACLs' mapped LUNs went with the LUN: map it to them again,
        // whatever the host's auto_add_mapped_luns preference says.
        self.cli
            .run(&format!(
                "/iscsi/{iqn}/tpg1/luns create /backstores/block/twinstor add_mapped_luns=true"
            ))
            .await?;
        self.cli.run("saveconfig").await?;
        lift_leftover_cut(port).await;
        self.active = true;
        self.adoption_checked = true;
        info!("iSCSI target started (LUN rebuilt in place)");
        Ok(())
    }

    /// Whether LIO still exports anything this daemon owns: the `twinstor`
    /// block backstore. Unreadable reads as present (a teardown of nothing is
    /// harmless; skipping one that is needed is not).
    async fn target_left_over(&self) -> bool {
        match self.cli.ls("/backstores/block").await {
            Some(out) => backstore_present(&out),
            None => true,
        }
    }
}

/// Whether `targetcli ls /backstores/block` lists the `twinstor` backstore.
fn backstore_present(ls_output: &str) -> bool {
    ls_output
        .lines()
        .any(|l| l.split_whitespace().any(|w| w == "twinstor"))
}

/// Decide whether our target is already configured and serving, from the
/// `targetcli ls /iscsi` output. Returns true only when the target is present
/// with a LUN mapped (and, when CHAP is expected, has at least one ACL).
///
/// A target with auth enforced but no ACLs is a half-built leftover (an
/// earlier run failed on an invalid initiator IQN, say): nobody can log in, so
/// rebuilding is safe and required; treating it as present would leave it
/// serving no one indefinitely.
fn target_is_configured(
    ls_output: &str,
    iqn: &str,
    chap_expected: bool,
    initiators: &[String],
) -> bool {
    if target_damaged(ls_output, iqn, initiators) {
        warn!(
            "iSCSI target exists but is disabled or lacks an initiator's access entry; not adopting it"
        );
        return false;
    }
    // Judge only this target's own subtree: another LIO target on the host
    // without a portal or ACL must not make a healthy twinstor target look
    // half torn down. An unfamiliar layout falls back to the whole listing
    // for presence and never triggers a rebuild.
    let (scope, scoped) = match target_subtree(ls_output, iqn) {
        Some(sub) => (sub, true),
        None => (ls_output.to_string(), false),
    };
    let present = ls_output.contains(iqn) && (scope.contains("LUNs: 1") || scope.contains("lun0"));
    if !scoped {
        return present;
    }
    let ls_output = scope.as_str();
    if present && chap_expected && ls_output.contains("[ACLs: 0]") {
        warn!("iSCSI target exists but has no ACLs (half-configured); rebuilding");
        return false;
    }
    // A teardown that closed the portal and then failed leaves target and LUN
    // without a listening portal: adopting it would export nothing. Only an
    // explicit zero count rebuilds (an unfamiliar listing still adopts).
    if present && ls_output.contains("[Portals: 0]") {
        warn!("iSCSI target exists but has no portal (half torn down); rebuilding");
        return false;
    }
    present
}

/// Whether `targetcli ls /iscsi` shows this host's target as a loser's
/// teardown leaves it (`release_device`): the target and its portal present,
/// no LUN, and (when CHAP is expected) its ACLs still there.
fn released_leftover(
    ls_output: &str,
    iqn: &str,
    chap_expected: bool,
    initiators: &[String],
) -> bool {
    let Some(sub) = target_subtree(ls_output, iqn) else {
        return false;
    };
    if target_damaged(ls_output, iqn, initiators) {
        return false;
    }
    sub.contains("[LUNs: 0]")
        && sub.contains("[Portals: ")
        && !sub.contains("[Portals: 0]")
        && (!chap_expected || !sub.contains("[ACLs: 0]"))
}

/// Whether this host's target, in `targetcli ls /iscsi` output, has its TPG
/// disabled (`[disabled]` on the tpg line) or lacks the access entry (ACL)
/// of one of `initiators`. Only what the listing shows is judged: no subtree
/// for `iqn`, or no `acls` node in it (an unfamiliar layout), reads as not
/// damaged, so such a listing is adopted as before. Pure.
fn target_damaged(ls_output: &str, iqn: &str, initiators: &[String]) -> bool {
    let Some(sub) = target_subtree(ls_output, iqn) else {
        return false;
    };
    let acls_shown = sub.lines().any(|l| l.contains("o- acls "));
    tpg_disabled(&sub) || (acls_shown && initiators.iter().any(|i| !acl_listed(&sub, i)))
}

/// Whether a tpg line of this subtree reads `[disabled]`.
fn tpg_disabled(sub: &str) -> bool {
    sub.lines().any(|l| {
        l.trim_start_matches([' ', '|'])
            .strip_prefix("o- tpg")
            .is_some_and(|rest| rest.trim_end().ends_with("[disabled]"))
    })
}

/// Whether this subtree lists an ACL node for `initiator`.
fn acl_listed(sub: &str, initiator: &str) -> bool {
    let node = format!("o- {initiator} ");
    sub.lines().any(|l| l.contains(&node))
}

/// The lines of `targetcli ls` that belong to the node naming `iqn`: that
/// line and every following line indented deeper. `None` when no line names
/// it.
fn target_subtree(ls_output: &str, iqn: &str) -> Option<String> {
    let indent = |l: &str| l.find("o-").unwrap_or(usize::MAX);
    let mut lines = ls_output.lines();
    let head = lines
        .by_ref()
        .find(|l| l.contains(iqn) && l.contains("o-"))?;
    let base = indent(head);
    let mut out = vec![head];
    out.extend(lines.take_while(|l| indent(l) > base && indent(l) != usize::MAX));
    Some(out.join("\n"))
}

/// Whether an iSCSI session line for `portal` ("ip:port") is present in
/// `iscsiadm -m session` output. Session lines look like
/// `tcp: [1] 192.0.2.101:3260,1 iqn...`; the match is anchored on the
/// surrounding space and comma so one portal cannot match inside a longer
/// address (`192.0.2.10` must not match `192.0.2.101`).
fn session_line_present(iscsiadm_output: &str, portal: &str) -> bool {
    iscsiadm_output.contains(&format!(" {portal},"))
}

/// iSCSI session recovery timeout for the TwinStor sessions, in seconds.
///
/// A failed path must be reported to multipath well inside XHA's statefile
/// timeout (the pool's HA timeout: 120 s or 90 s with TwinStor's defaults, as
/// low as 30 s on a pool tuned down): with two paths, I/O on the failed one is
/// queued until
/// session recovery gives up, and if that window plus the noop detection
/// (noop_out_interval + noop_out_timeout, 5 + 5 s stock) exceeds the XHA
/// budget, a single path failure freezes the statefile long enough to get
/// the host self-fenced. 5 + 5 + 5 = 15 s worst case, a 2x margin even at 30 s. The stock
/// XCP-ng values land past the budget (replacement_timeout 120 in
/// iscsid.conf, 25 set live on the sessions at PBD plug), which is why the
/// node records are overridden at discovery and the live value is enforced
/// by the daemon's path watchdog for peer paths. Arbitrated loopback
/// uses a separate live budget when HA allows it (multipath::recovery_secs).
pub const REPLACEMENT_TIMEOUT_SECS: u32 = 5;

/// The OUTPUT rule that fences this node off the peer's iSCSI portal during
/// a fate-shared split (see the fence-peer handler, which adds the same rule).
fn peer_portal_rule(peer_ip: &str, port: u16) -> Vec<String> {
    format!(
        "-d {peer_ip}/32 -p tcp -m tcp --dport {port} -m comment --comment \
         twinstor-peer-portal-fence -j REJECT --reject-with tcp-reset"
    )
    .split_whitespace()
    .map(str::to_string)
    .collect()
}

async fn iptables_output(op: &str, peer_ip: &str, port: u16) -> bool {
    let mut args: Vec<String> = vec!["-w".into(), "3".into(), op.into(), "OUTPUT".into()];
    if op == "-I" {
        args.push("1".into());
    }
    args.extend(peer_portal_rule(peer_ip, port));
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    crate::cmd::run_cmd_for("iptables", &refs, 10).await.is_ok()
}

/// Whether the peer-portal fence rule is installed. Only iptables' "no such
/// rule" (exit 1) reads as absent: a lock timeout or any other failure reads
/// as present, so a removal is never reported done on an error.
pub async fn peer_portal_rule_present(peer_ip: &str, port: u16) -> bool {
    peer_portal_rule_state(peer_ip, port).await != Some(false)
}

/// The peer-portal fence rule as iptables reports it: `Some(true)` installed
/// (exit 0), `Some(false)` absent (exit 1), `None` unknown (a lock timeout,
/// any other failure). Each caller fails closed its own way: a removal is not
/// done on `None`, an installation is not either.
pub async fn peer_portal_rule_state(peer_ip: &str, port: u16) -> Option<bool> {
    let mut args: Vec<String> = vec!["-w".into(), "3".into(), "-C".into(), "OUTPUT".into()];
    args.extend(peer_portal_rule(peer_ip, port));
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::process::Command::new("iptables")
            .args(&args)
            .kill_on_drop(true)
            .output(),
    )
    .await;
    match out {
        Ok(Ok(o)) if o.status.code() == Some(0) => Some(true),
        Ok(Ok(o)) if o.status.code() == Some(1) => Some(false),
        _ => None,
    }
}

/// Install the peer-portal fence rule (idempotent). `false` on failure. An
/// unknown state is not taken for installed: the insert runs (a duplicate is
/// harmless, the removal loops until none is left).
pub async fn add_peer_portal_rule(peer_ip: &str, port: u16) -> bool {
    peer_portal_rule_state(peer_ip, port).await == Some(true)
        || iptables_output("-I", peer_ip, port).await
}

/// Remove every copy of the peer-portal fence rule. `false` if one stays.
pub async fn remove_peer_portal_rule(peer_ip: &str, port: u16) -> bool {
    for _ in 0..8 {
        if !peer_portal_rule_present(peer_ip, port).await {
            return true;
        }
        let _ = iptables_output("-D", peer_ip, port).await;
    }
    !peer_portal_rule_present(peer_ip, port).await
}

/// This host's own iSCSI target cut off from every initiator (this host's
/// own loopback session included): new connections to its portal are reset
/// (INPUT), and its target's replies are rejected (OUTPUT, which also resets
/// the target's side of each session). The arbitrated split-brain loser sets
/// it before anything lifts its frozen I/O: a write held in its suspended DRBD
/// then completes onto the copy it discards without any initiator receiving
/// the acknowledgement, and every login fails at once with a reset instead of
/// timing out (a login timeout left LIO unable to remove the portal, wedging
/// the teardown into a forced reboot). Removed by the next `start()`.
///
/// In fate-shared mode the cut first spares this host's own loopback session
/// (over `lo`): its guests are stopped before the loser lifts its I/O, and the
/// crash boundary needs that path to close their disk handles. With it cut
/// too, two losers (both peer portals fenced, both own portals cut) had no
/// path left to the SR, neither boundary could finish, and the pair held down
/// for an hour. The teardown then cuts `lo` too (the loopback is logged out by
/// then), before the device is released: a session over `lo` must never reach
/// the LUN-less target. `legacy` is the full form (no exemption).
fn portal_block_rule(chain: &str, port: u16, legacy: bool) -> Vec<String> {
    let (dir, iface) = if chain == "INPUT" {
        ("--dport", "! -i lo")
    } else {
        ("--sport", "! -o lo")
    };
    let iface = if legacy { "" } else { iface };
    format!(
        "-p tcp {iface} -m tcp {dir} {port} -m comment --comment twinstor-loser-portal-block \
         -j REJECT --reject-with tcp-reset"
    )
    .split_whitespace()
    .map(str::to_string)
    .collect()
}

async fn iptables_portal_block(op: &str, chain: &str, port: u16, legacy: bool) -> Option<bool> {
    let mut args: Vec<String> = vec!["-w".into(), "3".into(), op.into(), chain.into()];
    if op == "-I" {
        args.push("1".into());
    }
    args.extend(portal_block_rule(chain, port, legacy));
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::process::Command::new("iptables")
            .args(&args)
            .kill_on_drop(true)
            .output(),
    )
    .await;
    match out {
        Ok(Ok(o)) if o.status.code() == Some(0) => Some(true),
        Ok(Ok(o)) if o.status.code() == Some(1) => Some(false),
        _ => None,
    }
}

/// A segment from a peer's iSCSI portal that belongs to no connection this
/// host still tracks is answered with a TCP reset. Without it the stock XCP-ng
/// chain answers with ICMP host-prohibited, which Linux treats as a soft error
/// on an established socket: a portal whose login reply an initiator gave up
/// on (its logins stalled while the I/O was frozen) retransmits for about 15
/// minutes, and LIO's portal thread accepts no other login meanwhile. Nothing
/// is accepted by this rule.
fn stray_reset_rule(port: u16) -> Vec<String> {
    format!(
        "-p tcp -m tcp --sport {port} ! --tcp-flags SYN,RST,ACK SYN -m conntrack --ctstate NEW \
         -m comment --comment twinstor-portal-stray-reset -j REJECT --reject-with tcp-reset"
    )
    .split_whitespace()
    .map(str::to_string)
    .collect()
}

/// Insert the stray-segment reset rule (`stray_reset_rule`) unless present.
pub async fn ensure_stray_reset_rule(port: u16) {
    let rule = stray_reset_rule(port);
    let mut check = vec![
        "-w".to_string(),
        "3".to_string(),
        "-C".to_string(),
        "INPUT".to_string(),
    ];
    check.extend(rule.iter().cloned());
    let check: Vec<&str> = check.iter().map(String::as_str).collect();
    if crate::cmd::run_cmd_quiet("iptables", &check).await.is_ok() {
        return;
    }
    let mut insert = vec![
        "-w".to_string(),
        "3".to_string(),
        "-I".to_string(),
        "INPUT".to_string(),
        "1".to_string(),
    ];
    insert.extend(rule);
    let insert: Vec<&str> = insert.iter().map(String::as_str).collect();
    if let Err(e) = crate::cmd::run_cmd_quiet("iptables", &insert).await {
        warn!(error = %e, "could not insert the iSCSI stray-segment reset rule");
    }
}

/// Cut this host's target off from every initiator; `spare_loopback` leaves
/// this host's own session over `lo` (see `portal_block_rule`). `false` on
/// failure.
pub async fn block_portal_logins(port: u16, spare_loopback: bool) -> bool {
    let legacy = !spare_loopback;
    let mut ok = true;
    for chain in ["INPUT", "OUTPUT"] {
        ok &= iptables_portal_block("-C", chain, port, legacy).await == Some(true)
            || iptables_portal_block("-I", chain, port, legacy).await == Some(true);
    }
    ok
}

/// Whether the full cut of this host's portal (its own loopback session
/// included, both chains) is in place: `None` when iptables cannot tell.
pub async fn full_portal_cut_present(port: u16) -> Option<bool> {
    let mut all = true;
    for chain in ["INPUT", "OUTPUT"] {
        match iptables_portal_block("-C", chain, port, true).await {
            Some(true) => {}
            Some(false) => all = false,
            None => return None,
        }
    }
    Some(all)
}

/// Whether a cut of this host's portal is in place: `Some(true)` when any of
/// its rules is (either form, either chain), `Some(false)` when none is,
/// `None` when iptables cannot tell.
pub async fn portal_cut_present(port: u16) -> Option<bool> {
    let mut unknown = false;
    for chain in ["INPUT", "OUTPUT"] {
        for legacy in [false, true] {
            match iptables_portal_block("-C", chain, port, legacy).await {
                Some(true) => return Some(true),
                Some(false) => {}
                None => unknown = true,
            }
        }
    }
    if unknown { None } else { Some(false) }
}

/// The `ss` filter of this host's portal sockets: the accepted, server-side
/// ones (source port = the portal), in every connected state, so a
/// half-closed socket that still queues data counts. Never with `-a` or `-l`:
/// with `-K` that would destroy the listener.
pub fn portal_ss_args(port: u16, kill: bool) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if kill {
        args.push("-K".into());
    }
    args.extend(["-tn".into(), "state".into(), "connected".into()]);
    args.push(format!("( sport = :{port} )"));
    args
}

/// The portal sockets an `ss -tn state connected` read found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortalSockets {
    /// Sockets the target may still own and queue a response on (ESTAB,
    /// CLOSE-WAIT, SYN-RECV, and any state not known here): `ss -K` destroys
    /// those it owns.
    pub live: usize,
    /// Sockets the target side has closed (FIN-WAIT-1, FIN-WAIT-2, CLOSING,
    /// LAST-ACK): nothing new can be queued on them, and what they still hold
    /// reaches only an initiator whose connection is still alive. `ss -K`
    /// cannot destroy an orphaned one (a 4.19 kernel skips them); a test pair
    /// kept one in FIN-WAIT-1 for many minutes after a loser step-down.
    pub closing: usize,
    /// The counted lines, whitespace trimmed, for the log.
    pub lines: Vec<String>,
}

impl PortalSockets {
    pub fn total(&self) -> usize {
        self.live + self.closing
    }
}

/// Classify the sockets of `ss -tn state connected` output. Neither the
/// header nor TIME-WAIT (no socket, no data; `ss -K` cannot destroy one)
/// counts.
pub fn classify_portal_sockets(out: &str) -> PortalSockets {
    let mut found = PortalSockets::default();
    for line in out.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let Some(&first) = words.first() else {
            continue;
        };
        match first {
            "State" | "Recv-Q" | "Netid" | "TIME-WAIT" => continue,
            "FIN-WAIT-1" | "FIN-WAIT-2" | "CLOSING" | "LAST-ACK" => found.closing += 1,
            _ => found.live += 1,
        }
        found.lines.push(words.join(" "));
    }
    found
}

/// Destroy this host's server-side portal sockets (`ss -K`; the kernel
/// discards their queued data) and read what remains. `None` when `ss`
/// cannot tell (missing or failed; on a kernel without socket destroy the
/// live count stays above zero).
pub async fn kill_portal_sockets(port: u16) -> Option<PortalSockets> {
    let kill = portal_ss_args(port, true);
    let kill: Vec<&str> = kill.iter().map(String::as_str).collect();
    let _ = crate::cmd::cmd_output_for("ss", &kill, 5).await;
    let count = portal_ss_args(port, false);
    let count: Vec<&str> = count.iter().map(String::as_str).collect();
    let out = crate::cmd::cmd_output_for("ss", &count, 5).await.ok()?;
    Some(classify_portal_sockets(&out))
}

/// How long `drain_portal_sockets` destroys and recounts.
const PORTAL_KILL_WAIT: Duration = Duration::from_secs(5);

/// `kill_portal_sockets` once a second until no live socket is left (closing
/// ones cannot be destroyed, and behind the cut they do not move), `ss`
/// cannot tell, or `PORTAL_KILL_WAIT` has passed; the last read.
pub async fn drain_portal_sockets(port: u16) -> Option<PortalSockets> {
    let until = tokio::time::Instant::now() + PORTAL_KILL_WAIT;
    loop {
        let remaining = kill_portal_sockets(port).await;
        if remaining.as_ref().is_none_or(|s| s.live == 0) || tokio::time::Instant::now() >= until {
            return remaining;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// How `lift_portal_cut` reports what its drain left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CutLiftNote {
    /// No socket left.
    Clean,
    /// Only sockets the target side has closed: logged at INFO.
    ClosingOnly,
    /// Live sockets left, or `ss` could not tell: a warning.
    Live,
}

fn cut_lift_note(remaining: Option<&PortalSockets>) -> CutLiftNote {
    match remaining {
        Some(s) if s.total() == 0 => CutLiftNote::Clean,
        Some(s) if s.live == 0 => CutLiftNote::ClosingOnly,
        _ => CutLiftNote::Live,
    }
}

/// The steps of `lift_portal_cut`, behind a seam for its tests.
#[async_trait::async_trait]
trait PortalCutOps: Send + Sync {
    async fn cut_present(&self) -> Option<bool>;
    async fn drain(&self) -> Option<PortalSockets>;
    async fn unblock(&self) -> bool;
}

struct RealPortalCut(u16);

#[async_trait::async_trait]
impl PortalCutOps for RealPortalCut {
    async fn cut_present(&self) -> Option<bool> {
        portal_cut_present(self.0).await
    }
    async fn drain(&self) -> Option<PortalSockets> {
        drain_portal_sockets(self.0).await
    }
    async fn unblock(&self) -> bool {
        unblock_portal_logins(self.0).await
    }
}

/// Lift the cut of this host's portal, destroying its server-side sockets
/// first. The cut's reset rules reset nothing (each reset is dropped by the
/// opposite rule), so behind it the target's sockets stay established with
/// their queued responses, and TCP delivered such a stale response 62 ms
/// after a cut was lifted on a test pair. Here the cut is lifted even when
/// sockets remain or `ss` cannot tell, with a warning: these callers lift
/// long after the responses were sent and must not hold a target down (the
/// guarded lift keeps its own stricter rule). No cut in place (or iptables
/// cannot tell): no socket is destroyed, so a normal target start never
/// resets healthy sessions. `false` if a rule stays.
pub async fn lift_portal_cut(port: u16) -> bool {
    lift_portal_cut_with(&RealPortalCut(port)).await
}

async fn lift_portal_cut_with(ops: &dyn PortalCutOps) -> bool {
    if ops.cut_present().await == Some(true) {
        let remaining = ops.drain().await;
        let live = remaining.as_ref().map(|s| s.live);
        let closing = remaining.as_ref().map(|s| s.closing);
        match cut_lift_note(remaining.as_ref()) {
            CutLiftNote::Clean => {}
            CutLiftNote::ClosingOnly => {
                info!(heal_event = "portal_cut_lift_closing_sockets", live = ?live, closing = ?closing,
                      "lifting the cut of this host's iSCSI portal with only sockets the target \
                       side has closed left: nothing new can be queued on them, and an \
                       initiator cut off long enough has dropped its connection");
            }
            CutLiftNote::Live => {
                warn!(heal_event = "portal_cut_lift_with_sockets", live = ?live, closing = ?closing,
                      "lifting the cut of this host's iSCSI portal while portal sockets remain (or \
                       ss cannot tell): a response one still queues could reach an initiator \
                       whose connection is still alive");
            }
        }
        if let Some(s) = remaining.as_ref().filter(|s| s.total() > 0) {
            info!(heal_event = "portal_sockets_left", sockets = %s.lines.join(" | "),
                  "portal sockets left when the cut was lifted");
        }
    }
    ops.unblock().await
}

/// Lift the cut. `false` if a rule stays.
pub async fn unblock_portal_logins(port: u16) -> bool {
    let mut ok = true;
    for chain in ["INPUT", "OUTPUT"] {
        for legacy in [false, true] {
            let mut gone = false;
            for _ in 0..8 {
                if iptables_portal_block("-C", chain, port, legacy).await == Some(false) {
                    gone = true;
                    break;
                }
                let _ = iptables_portal_block("-D", chain, port, legacy).await;
            }
            ok &= gone || iptables_portal_block("-C", chain, port, legacy).await == Some(false);
        }
    }
    ok
}

/// The SCSI disks (`sdc`) attached through the session(s) to `portal`, from
/// `iscsiadm -m session -P 3` (bounded). Empty on any failure.
pub async fn session_disks(portal: &str) -> Vec<String> {
    match crate::cmd::cmd_output_for("iscsiadm", &["-m", "session", "-P", "3"], 10).await {
        Ok(text) => parse_session_disks(&text, portal),
        Err(_) => Vec::new(),
    }
}

/// Parser for `session_disks`.
pub fn parse_session_disks(text: &str, portal: &str) -> Vec<String> {
    let mut cur = false;
    let mut v = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        if let Some(p) = l.strip_prefix("Current Portal:") {
            cur = p.trim().starts_with(portal);
        } else if cur
            && let Some(rest) = l.strip_prefix("Attached scsi disk")
            && let Some(d) = rest.split_whitespace().next()
        {
            v.push(d.to_string());
        }
    }
    v
}

/// Whether an iSCSI session to `portal` ("ip:port") is established (see
/// `session_line_present`).
pub async fn session_exists(portal: &str) -> bool {
    // Bounded: reached inline from the tick (restore, plug); a wedged iscsid
    // must not hang the loop. On any failure or timeout, report no session.
    match crate::cmd::cmd_output_for("iscsiadm", &["-m", "session"], 10).await {
        Ok(text) => session_line_present(&text, portal),
        Err(_) => false,
    }
}

/// Discover an iSCSI portal and log in to the discovered targets, with CHAP
/// when configured. With CHAP, plain `iscsiadm -m discovery` no longer works:
/// the target enforces discovery auth (see `start`), so discovery must go
/// through discoverydb with credentials, and the node records need session
/// credentials before login. Best-effort: failures are logged and tolerated
/// (the local portal is down while this node is still syncing, for example,
/// because the readiness gate holds it down).
pub async fn discover_and_login(portal: &str, chap: Option<(&str, &str)>) {
    // Quiet runner: discovery often races a peer target that is still
    // starting; callers expect and retry those failures, so they are not
    // logged as warnings.
    use crate::cmd::run_cmd_quiet as run_cmd;
    if let Some((user, pass)) = chap {
        let db = ["-m", "discoverydb", "-t", "sendtargets", "-p", portal];
        let _ = run_cmd("iscsiadm", &[&db[..], &["--op", "new"]].concat()).await;
        for (key, val) in [
            ("discovery.sendtargets.auth.authmethod", "CHAP"),
            ("discovery.sendtargets.auth.username", user),
            ("discovery.sendtargets.auth.password", pass),
        ] {
            let _ = run_cmd(
                "iscsiadm",
                &[&db[..], &["--op", "update", "-n", key, "-v", val]].concat(),
            )
            .await;
        }
        let _ = run_cmd("iscsiadm", &[&db[..], &["--discover"]].concat()).await;
        for (key, val) in [
            ("node.session.auth.authmethod", "CHAP"),
            ("node.session.auth.username", user),
            ("node.session.auth.password", pass),
        ] {
            let _ = run_cmd(
                "iscsiadm",
                &[
                    "-m", "node", "-p", portal, "--op", "update", "-n", key, "-v", val,
                ],
            )
            .await;
        }
    } else {
        let _ = run_cmd("iscsiadm", &["-m", "discovery", "-t", "st", "-p", portal]).await;
    }
    // Failure-detection budget (see REPLACEMENT_TIMEOUT_SECS): the node
    // record covers this login and future ones; the path watchdog enforces
    // the live session value against later overrides.
    let _ = run_cmd(
        "iscsiadm",
        &[
            "-m",
            "node",
            "-p",
            portal,
            "--op",
            "update",
            "-n",
            "node.session.timeo.replacement_timeout",
            "-v",
            &REPLACEMENT_TIMEOUT_SECS.to_string(),
        ],
    )
    .await;
    let login = run_cmd("iscsiadm", &["-m", "node", "-p", portal, "--login"]).await;
    note_login(portal, &login);
}

/// The last login outcomes per portal, for the hung-target detector: a login
/// to this host's own portal that times out twice in a row corroborates a
/// hung target, and one that succeeds rules it out.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoginTrack {
    pub timeouts_in_a_row: u32,
    pub last_ok: Option<std::time::Instant>,
}

static LOGINS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, LoginTrack>>,
> = std::sync::LazyLock::new(Default::default);

fn note_login(portal: &str, outcome: &Result<()>) {
    let Ok(mut m) = LOGINS.lock() else {
        return;
    };
    let t = m.entry(portal.to_string()).or_default();
    match outcome {
        Ok(()) => {
            t.timeouts_in_a_row = 0;
            t.last_ok = Some(std::time::Instant::now());
        }
        Err(e) if crate::cmd::is_timeout(e) => t.timeouts_in_a_row += 1,
        // Refused, already logged in, no record: none says the target hangs.
        Err(_) => t.timeouts_in_a_row = 0,
    }
}

/// The login outcomes recorded for `portal` (`<ip>:<port>`) in this process.
pub fn login_track(portal: &str) -> LoginTrack {
    LOGINS
        .lock()
        .ok()
        .and_then(|m| m.get(portal).copied())
        .unwrap_or_default()
}

/// Log out of all iSCSI initiator sessions on this host, cutting this node's
/// client access to the SR entirely. Used by the isolated-master stand-down: a
/// node that has lost the client network must stop writing the shared LUN by
/// any path (its own target, or the peer's target through multipath over the
/// still-up direct link), so its VMs lose their disks and XHA restarts them on
/// the reachable peer. Demoting local DRBD alone is not enough: the multipath
/// path to the peer's target would keep the VMs writing. Best-effort and
/// idempotent: "no active sessions" is success.
pub async fn logout_all_sessions() {
    use crate::cmd::run_cmd_quiet as run_cmd;
    // `-u` on the whole node database logs out every session; the "no
    // matching sessions" non-zero exit is tolerated. Node records are kept
    // (deleting them risks the XCP-ng SR's own reconnection): the daemon's
    // park logic suppresses re-login while stood down, and discovery and
    // login re-establish the sessions on rejoin.
    let _ = run_cmd("iscsiadm", &["-m", "node", "-u"]).await;
}

/// Log out this host's initiator session to a single portal, leaving every
/// other portal's session up. Used by the split-brain loser to drop its own
/// local loopback path before its DRBD device goes Secondary (read-only) or is
/// torn down. Otherwise the loopback session lingers and its in-flight writes
/// hit the write-protected or mis-sized local device, returning SCSI
/// Data-Protect or "exceeds last lba" hard errors that multipath passes to the
/// guests (which remount read-only) instead of failing the path over to the
/// winner's remote portal. The node record is kept so the post-convergence
/// `plug_and_multipath` logs in again once this node is a healthy Primary.
/// Best-effort and idempotent: "no matching sessions" is success.
pub async fn logout_portal(portal: &str) {
    use crate::cmd::run_cmd_quiet as run_cmd;
    let _ = run_cmd("iscsiadm", &["-m", "node", "-p", portal, "-u"]).await;
}

async fn run_targetcli(cmd: &str) -> Result<()> {
    // Bounded: targetcli can wedge on a stuck backstore or a login storm, and
    // iSCSI start/stop runs inline from the tick at sites that do not all wrap
    // it in a timeout, so an unbounded call would freeze the loop. The bound
    // is inline rather than through crate::cmd to keep both stdout and stderr
    // in the error. 60 s means targetcli is wedged; kill_on_drop reaps the
    // abandoned child.
    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(60),
        tokio::process::Command::new("targetcli")
            .arg(cmd)
            .kill_on_drop(true)
            .output(),
    )
    .await
    {
        Ok(r) => r.with_context(|| format!("running targetcli {cmd}"))?,
        Err(_) => bail!("targetcli {cmd}: timed out after 60s"),
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!("targetcli {cmd} failed: {stdout} {stderr}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    struct MockCut {
        present: Option<bool>,
        remaining: Option<super::PortalSockets>,
        calls: std::sync::Mutex<Vec<&'static str>>,
    }

    #[async_trait::async_trait]
    impl super::PortalCutOps for MockCut {
        async fn cut_present(&self) -> Option<bool> {
            self.calls.lock().unwrap().push("present");
            self.present
        }
        async fn drain(&self) -> Option<super::PortalSockets> {
            self.calls.lock().unwrap().push("drain");
            self.remaining.clone()
        }
        async fn unblock(&self) -> bool {
            self.calls.lock().unwrap().push("unblock");
            true
        }
    }

    // Behind a cut the target's sockets keep their queued responses: they
    // are destroyed before the cut goes. Without a cut nothing is destroyed,
    // so a normal target start never resets healthy sessions.
    #[tokio::test]
    async fn a_portal_cut_is_lifted_after_its_sockets_and_none_are_killed_without_one() {
        let socks = |live, closing| {
            Some(super::PortalSockets {
                live,
                closing,
                lines: Vec::new(),
            })
        };
        let lift = |present, remaining| async move {
            let ops = MockCut {
                present,
                remaining,
                calls: std::sync::Mutex::new(Vec::new()),
            };
            assert!(super::lift_portal_cut_with(&ops).await);
            ops.calls.into_inner().unwrap()
        };
        assert_eq!(lift(Some(false), socks(4, 0)).await, ["present", "unblock"]);
        assert_eq!(lift(None, socks(4, 0)).await, ["present", "unblock"]);
        assert_eq!(
            lift(Some(true), socks(0, 0)).await,
            ["present", "drain", "unblock"]
        );
        // Sockets left, or ss cannot tell: lifted anyway on these paths.
        for left in [socks(2, 0), socks(0, 1), None] {
            assert_eq!(
                lift(Some(true), left).await,
                ["present", "drain", "unblock"]
            );
        }
    }

    // Only live sockets (or no answer from ss) make the lift a warning;
    // sockets the target side has closed are logged at INFO.
    #[test]
    fn a_cut_lift_warns_only_on_live_sockets() {
        use super::{CutLiftNote, PortalSockets, cut_lift_note};
        let socks = |live, closing| PortalSockets {
            live,
            closing,
            lines: Vec::new(),
        };
        assert_eq!(cut_lift_note(Some(&socks(0, 0))), CutLiftNote::Clean);
        assert_eq!(cut_lift_note(Some(&socks(0, 2))), CutLiftNote::ClosingOnly);
        assert_eq!(cut_lift_note(Some(&socks(1, 0))), CutLiftNote::Live);
        assert_eq!(cut_lift_note(Some(&socks(1, 3))), CutLiftNote::Live);
        assert_eq!(cut_lift_note(None), CutLiftNote::Live);
    }

    #[test]
    fn portal_sockets_are_the_server_side_ones_never_the_listener() {
        use super::{classify_portal_sockets, portal_ss_args};
        assert_eq!(
            portal_ss_args(3260, true),
            ["-K", "-tn", "state", "connected", "( sport = :3260 )"]
        );
        assert_eq!(
            portal_ss_args(3260, false),
            ["-tn", "state", "connected", "( sport = :3260 )"]
        );
        for args in [portal_ss_args(3260, true), portal_ss_args(3260, false)] {
            assert!(!args.iter().any(|a| a == "-a" || a == "-l"));
        }
        // Each state: closed by the target side, live, or not counted.
        for (state, live, closing) in [
            ("ESTAB", 1, 0),
            ("CLOSE-WAIT", 1, 0),
            ("SYN-RECV", 1, 0),
            ("UNKNOWN-STATE", 1, 0),
            ("FIN-WAIT-1", 0, 1),
            ("FIN-WAIT-2", 0, 1),
            ("CLOSING", 0, 1),
            ("LAST-ACK", 0, 1),
            ("TIME-WAIT", 0, 0),
        ] {
            let found = classify_portal_sockets(&format!(
                "{state} 0 49 192.168.1.133:3260 192.168.1.133:44442\n"
            ));
            assert_eq!((found.live, found.closing), (live, closing), "{state}");
        }
        // Mixed output: the header and TIME-WAIT do not count; the counted
        // lines are kept, trimmed.
        let out = "State      Recv-Q Send-Q Local Address:Port Peer Address:Port\n\
                   ESTAB      0      48     10.0.0.1:3260      10.0.0.2:51234\n\
                   FIN-WAIT-1 0      49     10.0.0.1:3260      10.0.0.3:40000\n\
                   CLOSE-WAIT 1      0      10.0.0.1:3260      10.0.0.5:40002\n\
                   TIME-WAIT  0      0      10.0.0.1:3260      10.0.0.4:40001\n";
        let found = classify_portal_sockets(out);
        assert_eq!((found.live, found.closing, found.total()), (2, 1, 3));
        assert_eq!(
            found.lines[1],
            "FIN-WAIT-1 0 49 10.0.0.1:3260 10.0.0.3:40000"
        );
        assert_eq!(
            classify_portal_sockets("State Recv-Q Send-Q Local Address:Port Peer Address:Port\n"),
            super::PortalSockets::default()
        );
    }

    use super::*;

    #[test]
    fn session_disks_are_read_per_portal() {
        let t = "Target: iqn.x (non-flash)\n\tCurrent Portal: 192.0.2.49:3260,1\n\tPersistent Portal: 192.0.2.49:3260,1\n\t\tAttached scsi disk sdb\t\tState: running\nTarget: iqn.x (non-flash)\n\tCurrent Portal: 192.0.2.47:3260,1\n\t\tAttached scsi disk sdc\t\tState: running\n";
        assert_eq!(parse_session_disks(t, "192.0.2.49:3260"), vec!["sdb"]);
        assert_eq!(parse_session_disks(t, "192.0.2.47:3260"), vec!["sdc"]);
        assert!(parse_session_disks(t, "10.0.0.1:3260").is_empty());
    }

    const IQN: &str = "iqn.2026-01.com.xcp-ng:twinstor-data";

    /// Records every command; `ls` answers from a fixed listing (None = the
    /// targetcli call failed).
    struct FakeCli {
        listing: Option<&'static str>,
        log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        /// Commands starting with this fail.
        fail_on: Option<&'static str>,
        /// Commands starting with this never return (a wedged targetcli).
        hang_on: Option<&'static str>,
        /// What `cut_present` answers (a cut of this host's portal).
        cut: Option<bool>,
        /// What `full_cut_present` answers.
        full_cut: Option<bool>,
    }

    #[async_trait::async_trait]
    impl TargetCli for FakeCli {
        async fn run(&self, cmd: &str) -> Result<()> {
            self.log.lock().unwrap().push(cmd.to_string());
            if self.hang_on.is_some_and(|h| cmd.starts_with(h)) {
                std::future::pending::<()>().await;
            }
            match self.fail_on {
                Some(f) if cmd.starts_with(f) => bail!("{cmd} failed"),
                _ => Ok(()),
            }
        }
        async fn ls(&self, path: &str) -> Option<String> {
            self.log.lock().unwrap().push(format!("ls {path}"));
            self.listing.map(str::to_string)
        }
        async fn cut_present(&self, _port: u16) -> Option<bool> {
            self.cut
        }
        async fn full_cut_present(&self, _port: u16) -> Option<bool> {
            self.full_cut
        }
    }

    fn fresh(
        listing: Option<&'static str>,
    ) -> (
        IscsiController,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            IscsiController::with_cli(Box::new(FakeCli {
                listing,
                log: log.clone(),
                fail_on: None,
                hang_on: None,
                cut: Some(false),
                full_cut: Some(false),
            })),
            log,
        )
    }

    fn failing(
        listing: Option<&'static str>,
        fail_on: &'static str,
    ) -> (
        IscsiController,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            IscsiController::with_cli(Box::new(FakeCli {
                listing,
                log: log.clone(),
                fail_on: Some(fail_on),
                hang_on: None,
                cut: Some(false),
                full_cut: Some(false),
            })),
            log,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn target_probe_failure_preserves_lio_and_retries() {
        for listing in [None, Some("  \n")] {
            let (mut c, log) = fresh(listing);
            assert!(c.start(&cfg()).await.is_err());
            assert!(!c.is_active());
            assert_eq!(*log.lock().unwrap(), ["ls /iscsi"]);

            // A second attempt can adopt the existing target without touching LIO.
            c.cli = Box::new(FakeCli {
                listing: Some(
                    "o- iscsi [Targets: 1]\n  o- iqn.2026-01.com.xcp-ng:twinstor-data [LUNs: 1]",
                ),
                log: log.clone(),
                fail_on: None,
                hang_on: None,
                cut: Some(false),
                full_cut: Some(false),
            });
            c.start(&cfg()).await.unwrap();
            assert!(c.is_active());
            assert_eq!(*log.lock().unwrap(), ["ls /iscsi", "ls /iscsi"]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn target_probe_empty_uses_one_snapshot_and_attempts_to_build() {
        let (mut c, log) = fresh(Some("o- iscsi [1-way disc auth, Targets: 0]"));
        // The nonexistent DRBD device must prevent publication.
        assert!(c.start(&cfg()).await.is_err());
        assert!(!c.is_active());
        assert_eq!(
            *log.lock().unwrap(),
            ["ls /iscsi", "clearconfig confirm=True"]
        );
    }

    fn cfg() -> Config {
        toml::from_str(
            r#"
[node]
name = "node-a"
peer = "node-b"
[network]
peer_address = "10.0.0.2"
drbd_port = 7789
[storage]
drbd_resource = "data"
backing_device = "/dev/null"
drbd_device = "/dev/twinstor-test-no-such-drbd"
[iscsi]
target_iqn = "iqn.2026-01.com.xcp-ng:twinstor-data"
lun_serial = "twinstor0001"
[timers]
poll_interval_ms = 10
"#,
        )
        .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_start_that_fails_after_touching_lio_leaves_the_next_stop_effective() {
        // This process already stopped a target (adoption settled), then a
        // start clears the config and fails part-way: whatever it left must
        // be torn down by the next stop, not skipped as "nothing exported".
        let (mut c, log) = fresh(Some(LEFT_OVER));
        c.stop().await.unwrap();
        assert!(
            c.start(&cfg()).await.is_err(),
            "the test device never presents a real size"
        );
        log.lock().unwrap().clear();
        c.stop().await.unwrap();
        let cmds = log.lock().unwrap().clone();
        assert!(
            cmds.contains(&"ls /backstores/block".to_string())
                && cmds.contains(&"/backstores/block delete twinstor".to_string()),
            "{cmds:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_saveconfig_is_still_a_stop_but_a_failed_delete_is_reported() {
        // The live target is down: callers (the failback dance restores
        // serving on Ok) must not read a stale persisted copy as "not stopped".
        let (mut c, _log) = failing(Some(LEFT_OVER), "saveconfig");
        assert!(c.stop().await.is_ok());
        assert!(
            !c.active,
            "the live state is torn down whatever saveconfig answered"
        );
        // A delete that failed is an error, and the next stop looks again.
        let (mut c, log) = failing(Some(LEFT_OVER), "/backstores/block delete");
        assert!(c.stop().await.is_err(), "LIO may still hold the device");
        log.lock().unwrap().clear();
        let _ = c.stop().await;
        assert!(
            log.lock()
                .unwrap()
                .contains(&"ls /backstores/block".to_string())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_cancelled_mid_teardown_leaves_the_next_stop_looking_again() {
        // The leftover teardown wedges and the caller's timeout cancels it:
        // the next stop must look again, not trust a settled no-op.
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut c = IscsiController::with_cli(Box::new(FakeCli {
            listing: Some(LEFT_OVER),
            log: log.clone(),
            fail_on: None,
            hang_on: Some("/backstores/block delete"),
            cut: Some(false),
            full_cut: Some(false),
        }));
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(30), c.stop())
                .await
                .is_err()
        );
        assert!(!c.adoption_checked);
        c.cli = Box::new(FakeCli {
            listing: Some(LEFT_OVER),
            log: log.clone(),
            fail_on: None,
            hang_on: None,
            cut: Some(false),
            full_cut: Some(false),
        });
        log.lock().unwrap().clear();
        c.stop().await.unwrap();
        assert!(
            log.lock()
                .unwrap()
                .contains(&"ls /backstores/block".to_string()),
            "{:?}",
            log.lock().unwrap()
        );
    }

    const LEFT_OVER: &str = "o- block .......................... [Storage Objects: 1]\n  \
        o- twinstor ........ [/dev/drbd0 (100.0GiB) write-thru activated]\n";
    const EMPTY: &str = "o- block .......................... [Storage Objects: 0]\n";

    #[tokio::test]
    async fn stop_tears_down_a_target_left_by_an_earlier_daemon_run() {
        // A restarted daemon has not run start(), so nothing adopted the
        // target its predecessor exported. stop() must still withdraw it, or
        // the demote that follows fails with the device held open.
        let (mut c, log) = fresh(Some(LEFT_OVER));
        c.stop().await.unwrap();
        let cmds = log.lock().unwrap().clone();
        assert_eq!(
            cmds,
            [
                "ls /backstores/block",
                "/backstores/block delete twinstor",
                "clearconfig confirm=True",
                "saveconfig"
            ]
        );
        // Stopped by this process now: further stops (the Degraded tick calls
        // it every tick) cost nothing, no probe and no command.
        c.stop().await.unwrap();
        assert_eq!(log.lock().unwrap().len(), cmds.len());
    }

    #[tokio::test]
    async fn stop_probes_once_and_skips_when_nothing_is_exported() {
        let (mut c, log) = fresh(Some(EMPTY));
        c.stop().await.unwrap();
        c.stop().await.unwrap();
        assert_eq!(*log.lock().unwrap(), ["ls /backstores/block"]);
    }

    #[tokio::test]
    async fn stop_tears_down_when_the_listing_is_unreadable() {
        let (mut c, log) = fresh(None);
        c.stop().await.unwrap();
        assert!(
            log.lock()
                .unwrap()
                .iter()
                .any(|c| c == "/backstores/block delete twinstor")
        );
    }

    #[tokio::test]
    async fn stop_releases_the_backstore_then_removes_its_own_target_by_iqn() {
        // targetcli has no `/iscsi delete_all`; the device is released by the
        // backstore delete (its LUNs go with it), then the empty target is
        // removed by the IQN this process built it with.
        let (mut c, log) = fresh(Some(EMPTY));
        c.active = true;
        c.adoption_checked = true;
        c.portal_spec = Some((IQN.to_string(), 3260));
        c.stop().await.unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            [
                format!("/iscsi/{IQN}/tpg1/portals delete 0.0.0.0 3260"),
                "/backstores/block delete twinstor".to_string(),
                format!("/iscsi delete {IQN}"),
                "saveconfig".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn release_deletes_only_the_backstore_and_start_never_touches_the_portal() {
        // Behind the loser's cut, the portal and the target stay: deleting
        // either resets LIO's portal thread, the step that hangs for good.
        let (mut c, log) = fresh(Some(EMPTY));
        c.active = true;
        c.adoption_checked = true;
        c.portal_spec = Some((IQN.to_string(), 3260));
        c.release_device(3260).await.unwrap();
        assert_eq!(*log.lock().unwrap(), ["/backstores/block delete twinstor"]);
        assert!(!c.active && c.adoption_checked && c.released_in_place);
        // A later stop() has nothing left to release.
        c.stop().await.unwrap();
        assert_eq!(log.lock().unwrap().len(), 1);
        // start() rebuilds in place: whatever happens (here the device is not
        // a real volume, so it holds), no clearconfig and no portal command.
        let cfg: Config = toml::from_str(&format!(
            "[node]\nname = \"a\"\npeer = \"b\"\n[network]\nbond = \"bond0\"\n\
             peer_address = \"10.0.0.2\"\ndrbd_port = 7789\n[storage]\n\
             drbd_resource = \"data\"\nbacking_device = \"/dev/null\"\n\
             drbd_device = \"/nonexistent/drbd\"\n[iscsi]\ntarget_iqn = \"{IQN}\"\n\
             lun_serial = \"twinstor0001\"\n"
        ))
        .unwrap();
        assert!(c.start(&cfg).await.is_err());
        assert!(
            c.released_in_place,
            "a device not ready yet keeps the in-place rebuild"
        );
        assert!(
            !log.lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("clearconfig") || l.contains("portals"))
        );
    }

    #[tokio::test]
    async fn a_restarted_daemon_rebuilds_a_released_target_in_place() {
        let listing = "o- iscsi\n  o- iqn.2026-01.com.xcp-ng:twinstor-data ..... [TPGs: 1]\n    o- tpg1 ..... [gen-acls]\n      o- acls ..... [ACLs: 0]\n      o- luns ..... [LUNs: 0]\n      o- portals ..... [Portals: 1]\n        o- 0.0.0.0:3260 ..... [OK]\n";
        assert!(released_leftover(listing, IQN, false, &[]));
        assert!(
            !released_leftover(listing, IQN, true, &[]),
            "CHAP expected, no ACL: full rebuild"
        );
        assert!(!released_leftover(
            &listing.replace("[LUNs: 0]", "[LUNs: 1]"),
            IQN,
            false,
            &[]
        ));
        let leaked: &'static str = Box::leak(listing.to_string().into_boxed_str());
        let (mut c, log) = fresh(Some(leaked));
        let cfg: Config = toml::from_str(&format!(
            "[node]\nname = \"a\"\npeer = \"b\"\n[network]\nbond = \"bond0\"\n\
             peer_address = \"10.0.0.2\"\ndrbd_port = 7789\n[storage]\n\
             drbd_resource = \"data\"\nbacking_device = \"/dev/null\"\n\
             drbd_device = \"/nonexistent/drbd\"\n[iscsi]\ntarget_iqn = \"{IQN}\"\n\
             lun_serial = \"twinstor0001\"\n"
        ))
        .unwrap();
        // The device is not a real volume here, so the rebuild holds: what
        // matters is that the portal was never touched.
        assert!(c.start(&cfg).await.is_err());
        assert!(c.released_in_place);
        assert!(
            !log.lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("clearconfig") || l.contains("portals"))
        );
    }

    #[tokio::test]
    async fn a_restarted_release_behind_the_full_cut_deletes_only_the_backstore() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut c = IscsiController::with_cli(Box::new(FakeCli {
            listing: Some(LEFT_OVER),
            log: log.clone(),
            fail_on: None,
            hang_on: None,
            cut: Some(true),
            full_cut: Some(true),
        }));
        c.release_device(3260).await.unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            ["ls /backstores/block", "/backstores/block delete twinstor"]
        );
        assert!(!c.is_active());
        // The next start finds the LUN-less target with its portal and ACLs
        // and rebuilds the LUN in place: no clearconfig, no portal command.
        let released = Box::leak(
            HEALTHY_LS
                .replace("[LUNs: 1]", "[LUNs: 0]")
                .into_boxed_str(),
        );
        c.cli = Box::new(FakeCli {
            listing: Some(released),
            log: log.clone(),
            fail_on: None,
            hang_on: None,
            cut: Some(true),
            full_cut: Some(true),
        });
        log.lock().unwrap().clear();
        assert!(
            c.start(&chap_cfg()).await.is_err(),
            "the test device holds the rebuild"
        );
        assert!(c.released_in_place);
        let cmds = log.lock().unwrap().clone();
        assert!(
            !cmds
                .iter()
                .any(|l| l.contains("clearconfig") || l.contains("portals")),
            "{cmds:?}"
        );
        // Without the full cut (fate-shared spares the loopback, or no cut
        // at all), a restarted release is today's full stop.
        for full_cut in [Some(false), None] {
            let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let mut c = IscsiController::with_cli(Box::new(FakeCli {
                listing: Some(LEFT_OVER),
                log: log.clone(),
                fail_on: None,
                hang_on: None,
                cut: Some(true),
                full_cut,
            }));
            c.release_device(3260).await.unwrap();
            assert!(
                log.lock()
                    .unwrap()
                    .iter()
                    .any(|l| l == "clearconfig confirm=True"),
                "{full_cut:?}"
            );
        }
    }

    #[tokio::test]
    async fn release_without_a_target_built_here_is_the_full_stop() {
        let (mut c, log) = fresh(Some(LEFT_OVER));
        c.release_device(3260).await.unwrap();
        assert!(!c.released_in_place);
        assert!(
            log.lock()
                .unwrap()
                .iter()
                .any(|l| l == "clearconfig confirm=True")
        );
        // And a failed backstore delete is an error that keeps the target.
        let (mut c, _log) = failing(Some(LEFT_OVER), "/backstores/block delete");
        c.active = true;
        c.portal_spec = Some((IQN.to_string(), 3260));
        assert!(c.release_device(3260).await.is_err());
        assert!(c.active && !c.released_in_place);
    }

    #[tokio::test]
    async fn undeletable_target_after_backstore_delete_is_not_a_failed_stop() {
        // A failed target delete after a successful backstore delete: the
        // device is released, so the discard must not read it as LIO holding
        // it.
        let (mut c, _log) = failing(Some(EMPTY), "clearconfig");
        c.active = true;
        assert!(c.stop().await.is_ok());
        assert!(c.adoption_checked);
        // A backstore delete that failed while the listing still shows it is.
        let (mut c, _log) = failing(Some(LEFT_OVER), "/backstores/block delete");
        c.active = true;
        assert!(c.stop().await.is_err());
        assert!(!c.adoption_checked);
    }

    #[test]
    fn loser_cut_spares_the_loopback_and_still_matches_the_legacy_form() {
        let input = portal_block_rule("INPUT", 3260, false).join(" ");
        let output = portal_block_rule("OUTPUT", 3260, false).join(" ");
        assert!(
            input.contains("! -i lo") && input.contains("--dport 3260"),
            "{input}"
        );
        assert!(
            output.contains("! -o lo") && output.contains("--sport 3260"),
            "{output}"
        );
        let legacy = portal_block_rule("INPUT", 3260, true).join(" ");
        assert!(
            !legacy.contains("-i lo") && legacy.contains("--dport 3260"),
            "{legacy}"
        );
    }

    #[test]
    fn stray_reset_rule_only_resets_untracked_non_syn_segments_from_the_portal() {
        let r = stray_reset_rule(3260).join(" ");
        assert!(r.contains("--sport 3260"), "{r}");
        assert!(r.contains("! --tcp-flags SYN,RST,ACK SYN"), "{r}");
        assert!(r.contains("--ctstate NEW -m"), "{r}");
        assert!(r.ends_with("-j REJECT --reject-with tcp-reset"), "{r}");
        assert!(!r.contains("ACCEPT"), "{r}");
    }

    #[test]
    fn backstore_listing_parse() {
        assert!(backstore_present(LEFT_OVER));
        assert!(!backstore_present(EMPTY));
        assert!(!backstore_present("o- twinstor-old ..... [/dev/drbd1]\n"));
    }

    #[test]
    fn phantom_size_floor_separates_half_attached_from_real_volumes() {
        // The phantom size ("cmd exceeds last lba 64") and 0 are rejected; a
        // real ~211 GB volume (413,071,616 sectors) and anything at or above
        // the 1 MiB floor is accepted.
        assert!(is_phantom_size(0));
        assert!(is_phantom_size(64));
        assert!(is_phantom_size(MIN_SANE_LUN_SECTORS - 1));
        assert!(!is_phantom_size(MIN_SANE_LUN_SECTORS));
        assert!(!is_phantom_size(413_071_616));
    }

    #[test]
    fn configured_when_target_present_with_lun() {
        let ls = format!("o- iscsi\n  o- {IQN} ......\n    o- tpg1\n      o- luns [LUNs: 1]\n");
        assert!(target_is_configured(&ls, IQN, false, &[]));
    }

    #[test]
    fn configured_via_lun0_marker() {
        // Older targetcli prints individual "lun0" entries rather than a count.
        let ls = format!("o- {IQN}\n  o- lun0 .....\n");
        assert!(target_is_configured(&ls, IQN, false, &[]));
    }

    #[test]
    fn not_configured_when_iqn_absent() {
        let ls = "o- iscsi\n  o- iqn.2026-01.com.xcp-ng:other [LUNs: 1]\n";
        assert!(!target_is_configured(ls, IQN, false, &[]));
    }

    #[test]
    fn not_configured_when_no_lun() {
        let ls = format!("o- iscsi\n  o- {IQN} [LUNs: 0]\n");
        assert!(!target_is_configured(&ls, IQN, false, &[]));
    }

    #[test]
    fn half_built_with_chap_and_no_acls_triggers_rebuild() {
        // Auth expected but zero ACLs: nobody can log in. Must rebuild.
        let ls = format!("o- {IQN} [LUNs: 1]\n  o- acls [ACLs: 0]\n");
        assert!(!target_is_configured(&ls, IQN, true, &[]));
    }

    #[test]
    fn zero_acls_without_chap_expected_is_still_configured() {
        // generate_node_acls=1 (no CHAP): [ACLs: 0] is normal, not a leftover.
        let ls = format!("o- {IQN} [LUNs: 1]\n  o- acls [ACLs: 0]\n");
        assert!(target_is_configured(&ls, IQN, false, &[]));
    }

    #[test]
    fn another_targets_missing_portal_does_not_rebuild_ours() {
        let ls = format!(
            "o- iscsi [Targets: 2]\n  o- iqn.2003-01.org.other:x [TPGs: 1]\n  | o- tpg1 [no-gen-acls]\n  |   o- acls [ACLs: 0]\n  |   o- portals [Portals: 0]\n  o- {IQN} [TPGs: 1]\n    o- tpg1 [gen-acls]\n      o- luns [LUNs: 1]\n      o- portals [Portals: 1]\n"
        );
        assert!(target_is_configured(&ls, IQN, false, &[]));
        assert!(
            target_is_configured(&ls, IQN, true, &[]),
            "the other target's ACLs do not count either"
        );
    }

    #[test]
    fn a_target_without_a_portal_is_rebuilt_not_adopted() {
        let ls = format!("o- {IQN} [LUNs: 1]\n  o- portals [Portals: 0]\n");
        assert!(!target_is_configured(&ls, IQN, false, &[]));
        let ls = format!("o- {IQN} [LUNs: 1]\n  o- portals [Portals: 1]\n");
        assert!(target_is_configured(&ls, IQN, false, &[]));
    }

    #[test]
    fn chap_expected_with_acls_present_is_configured() {
        let ls = format!("o- {IQN} [LUNs: 1]\n  o- acls [ACLs: 1]\n");
        assert!(target_is_configured(&ls, IQN, true, &[]));
    }

    const NODE_A: &str = "iqn.2026-01.com.xcp-ng:node-a";
    const NODE_B: &str = "iqn.2026-01.com.xcp-ng:node-b";

    /// `targetcli ls /iscsi` of a healthy target (two initiators, CHAP).
    const HEALTHY_LS: &str = "o- iscsi .......................... [1-way disc auth, Targets: 1]\n\
        \x20 o- iqn.2026-01.com.xcp-ng:twinstor-data ........................ [TPGs: 1]\n\
        \x20   o- tpg1 ........................................ [no-gen-acls, auth per-acl]\n\
        \x20     o- acls ...................................................... [ACLs: 2]\n\
        \x20     | o- iqn.2026-01.com.xcp-ng:node-a ......... [1-way auth, Mapped LUNs: 1]\n\
        \x20     | | o- mapped_lun0 ............................ [lun0 block/twinstor (rw)]\n\
        \x20     | o- iqn.2026-01.com.xcp-ng:node-b ......... [1-way auth, Mapped LUNs: 1]\n\
        \x20     |   o- mapped_lun0 ............................ [lun0 block/twinstor (rw)]\n\
        \x20     o- luns ...................................................... [LUNs: 1]\n\
        \x20     | o- lun0 ........... [block/twinstor (/dev/drbd0) (default_tg_pt_gp)]\n\
        \x20     o- portals ................................................ [Portals: 1]\n\
        \x20       o- 0.0.0.0:3260 ................................................. [OK]\n";

    /// The heal1 leftover (rig capture, trimmed): clearconfig cut short after
    /// it disabled the TPG and deleted node-b's ACL; the LUN rebuilt since.
    const DISABLED_LS: &str = "o- iscsi .......................... [1-way disc auth, Targets: 1]\n\
        \x20 o- iqn.2026-01.com.xcp-ng:twinstor-data ........................ [TPGs: 1]\n\
        \x20   o- tpg1 ........................................................ [disabled]\n\
        \x20     o- acls ...................................................... [ACLs: 1]\n\
        \x20     | o- iqn.2026-01.com.xcp-ng:node-a ......... [1-way auth, Mapped LUNs: 1]\n\
        \x20     |   o- mapped_lun0 ............................ [lun0 block/twinstor (rw)]\n\
        \x20     o- luns ...................................................... [LUNs: 1]\n\
        \x20     | o- lun0 ........... [block/twinstor (/dev/drbd0) (default_tg_pt_gp)]\n\
        \x20     o- portals ................................................ [Portals: 1]\n\
        \x20       o- 0.0.0.0:3260 ................................................. [OK]\n";

    fn both() -> Vec<String> {
        vec![NODE_A.to_string(), NODE_B.to_string()]
    }

    #[test]
    fn a_disabled_or_incomplete_target_is_never_adopted() {
        assert!(!target_damaged(HEALTHY_LS, IQN, &both()));
        assert!(target_is_configured(HEALTHY_LS, IQN, true, &both()));
        // The heal1 leftover: disabled, and node-b's ACL gone.
        assert!(target_damaged(DISABLED_LS, IQN, &both()));
        assert!(!target_is_configured(DISABLED_LS, IQN, true, &both()));
        // Each defect alone.
        let enabled = DISABLED_LS.replace("[disabled]", "[no-gen-acls, auth per-acl]");
        assert!(target_damaged(&enabled, IQN, &both()), "missing ACL");
        assert!(!target_damaged(&enabled, IQN, &[NODE_A.to_string()]));
        let disabled_full = HEALTHY_LS.replace("[no-gen-acls, auth per-acl]", "[disabled]");
        assert!(target_damaged(&disabled_full, IQN, &both()), "disabled");
        // A released leftover with the same defects is not one either.
        let released = DISABLED_LS.replace("[LUNs: 1]", "[LUNs: 0]");
        assert!(!released_leftover(&released, IQN, true, &both()));
        assert!(released_leftover(
            &HEALTHY_LS.replace("[LUNs: 1]", "[LUNs: 0]"),
            IQN,
            true,
            &both()
        ));
        // An unfamiliar listing (no subtree for this target) adopts as before.
        let ls = format!("o- {IQN}\n  o- lun0 .....\n");
        assert!(!target_damaged(&ls, IQN, &both()));
        assert!(target_is_configured(&ls, IQN, true, &both()));
    }

    fn chap_cfg() -> Config {
        toml::from_str(&format!(
            "[node]\nname = \"node-a\"\npeer = \"node-b\"\n[network]\npeer_address = \"10.0.0.2\"\n\
             drbd_port = 7789\n[storage]\ndrbd_resource = \"data\"\nbacking_device = \"/dev/null\"\n\
             drbd_device = \"/dev/twinstor-test-no-such-drbd\"\n[iscsi]\ntarget_iqn = \"{IQN}\"\n\
             lun_serial = \"twinstor0001\"\nchap_user = \"u\"\nchap_password = \"p\"\n\
             initiator_iqns = [\"{NODE_A}\", \"{NODE_B}\"]\n"
        ))
        .unwrap()
    }

    fn with_listing(
        listing: &'static str,
        cut: Option<bool>,
    ) -> (
        IscsiController,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            IscsiController::with_cli(Box::new(FakeCli {
                listing: Some(listing),
                log: log.clone(),
                fail_on: None,
                hang_on: None,
                cut,
                full_cut: Some(false),
            })),
            log,
        )
    }

    #[tokio::test]
    async fn a_damaged_target_behind_a_cut_is_repaired_in_place() {
        for cut in [Some(true), None] {
            let (mut c, log) = with_listing(DISABLED_LS, cut);
            c.start(&chap_cfg()).await.unwrap();
            let cmds = log.lock().unwrap().clone();
            assert_eq!(
                cmds,
                [
                    "ls /iscsi".to_string(),
                    format!("/iscsi/{IQN}/tpg1/acls create {NODE_B} add_mapped_luns=false"),
                    format!("/iscsi/{IQN}/tpg1/acls/{NODE_B} set auth userid=u password=p"),
                    format!("/iscsi/{IQN}/tpg1 enable"),
                    format!(
                        "/iscsi/{IQN}/tpg1/acls/{NODE_B} create mapped_lun=0 tpg_lun_or_backstore=lun0"
                    ),
                    "saveconfig".to_string(),
                ],
                "cut={cut:?}"
            );
            assert!(c.is_active());
        }
        // LUN-less: the ACL and the enable first, then the in-place LUN
        // rebuild (which holds here: the test device is not a real volume).
        let (mut c, log) = with_listing(
            Box::leak(
                DISABLED_LS
                    .replace("[LUNs: 1]", "[LUNs: 0]")
                    .into_boxed_str(),
            ),
            Some(true),
        );
        assert!(c.start(&chap_cfg()).await.is_err());
        let cmds = log.lock().unwrap().clone();
        assert!(
            cmds.contains(&format!("/iscsi/{IQN}/tpg1 enable")),
            "{cmds:?}"
        );
        assert!(c.released_in_place);
        assert!(
            !cmds
                .iter()
                .any(|l| l.contains("clearconfig") || l.contains("portals")),
            "{cmds:?}"
        );
    }

    #[tokio::test]
    async fn a_damaged_target_without_a_cut_takes_the_clean_rebuild() {
        let (mut c, log) = with_listing(DISABLED_LS, Some(false));
        // The rebuild holds on the test device; what matters is the path.
        assert!(c.start(&chap_cfg()).await.is_err());
        let cmds = log.lock().unwrap().clone();
        assert_eq!(cmds, ["ls /iscsi", "clearconfig confirm=True"]);
        // A healthy target is still adopted without a command.
        let (mut c, log) = with_listing(HEALTHY_LS, Some(false));
        c.start(&chap_cfg()).await.unwrap();
        assert_eq!(*log.lock().unwrap(), ["ls /iscsi"]);
    }

    #[test]
    fn session_match_is_anchored_on_comma() {
        let out = "tcp: [1] 192.0.2.101:3260,1 iqn.2026-01.com.xcp-ng:twinstor-data\n";
        assert!(session_line_present(out, "192.0.2.101:3260"));
        // A shorter portal must not match inside a longer address.
        assert!(!session_line_present(out, "192.0.2.10:3260"));
    }

    #[test]
    fn session_absent_when_no_match() {
        assert!(!session_line_present("", "192.0.2.101:3260"));
        let out = "tcp: [1] 10.0.0.5:3260,1 iqn...\n";
        assert!(!session_line_present(out, "192.0.2.101:3260"));
    }
}
