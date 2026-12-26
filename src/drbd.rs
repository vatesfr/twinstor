use anyhow::{Context, Result};
use tracing::{debug, info, warn};

use crate::config::Config;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Primary,
    Secondary,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Connected,
    Connecting,
    StandAlone,
    Disconnecting,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskState {
    UpToDate,
    Consistent,
    Inconsistent,
    Outdated,
    Diskless,
    Unknown,
}

/// Replication direction toward the peer while a resync is running. `drbdadm
/// status` prints this only during a resync (the `replication:` field); when
/// the link is idle or Established the line is omitted, so callers see `None`.
/// `WFBitMap` is the bitmap-exchange step (WFBitMapS/WFBitMapT). It normally
/// lasts well under a minute, but a promote race can leave one side stuck there
/// indefinitely while the peer reports Established, so replication silently
/// runs one way. It is parsed explicitly so the stuck-WFBitMap auto-clear can
/// see it. `StartingSyncS` is the source side of a resync the peer asked for
/// (`drbdadm invalidate` there), before the bitmap exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replication {
    Established,
    SyncSource,
    SyncTarget,
    WFBitMap,
    StartingSyncS,
    Other,
}

/// The `fencing` value of a `drbdsetup show` dump, if present.
pub fn parse_fencing(show: &str) -> Option<String> {
    show.lines().find_map(|l| {
        let t = l.trim();
        let rest = t.strip_prefix("fencing")?;
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        Some(rest.trim().trim_end_matches(';').trim().to_string())
    })
}

/// DRBD's default `connect-int` (seconds), which `drbdsetup show` omits.
pub const DRBD_DEFAULT_CONNECT_INT: u32 = 10;

/// The `connect-int` value from a `drbdsetup show` dump, when set.
pub fn parse_connect_int(show: &str) -> Option<u32> {
    show.lines().find_map(|l| {
        let rest = l.trim().strip_prefix("connect-int")?;
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        rest.trim().split(';').next()?.trim().parse().ok()
    })
}

#[derive(Debug, Clone)]
pub struct DrbdStatus {
    pub role: Role,
    pub peer_role: Option<Role>,
    pub connection: ConnectionState,
    pub disk: DiskState,
    pub peer_disk: Option<DiskState>,
    /// I/O suspended by an explicit user or script request (`suspended:user`),
    /// as opposed to DRBD's own fencing and quorum suspends, which resume on
    /// reconnect. The fence-peer handler's `drbdadm suspend-io` lands here and
    /// nothing resumes it automatically, so the daemon lifts it once the
    /// cluster is healthy again.
    pub suspended_user: bool,
    /// I/O suspended by DRBD's own fencing (`suspended:fencing`,
    /// resource-and-stonith): frozen at a connection loss until the fence
    /// handler delivers a verdict or the connection returns. A handler that
    /// exits indeterminate (the administrative-bounce stand-down) leaves this
    /// set until reconnect; if the reconnect never comes the freeze is
    /// unbounded and invisible to heals keyed on `suspended_user`, so the
    /// daemon must at least see and alert on it.
    pub suspended_fencing: bool,
    /// I/O suspended for any reason (`suspended:` with any value but `no`):
    /// user, fencing, and also no-data (`on-no-data-accessible suspend-io`,
    /// no reachable copy) and quorum. For callers that need "is local I/O
    /// running at all", not one specific suspend.
    pub suspended_any: bool,
    /// Replication direction toward the peer, or `None` when no resync is in
    /// progress (idle or Established).
    pub replication: Option<Replication>,
    /// Resync completion percentage (`done:NN.NN`), present only while a resync
    /// is in progress. Used to tell a stuck mutual-SyncSource limbo (no
    /// progress) from a legitimately advancing resync.
    pub resync_done: Option<f64>,
}

/// One replication path of the connection, as reported by
/// `drbdsetup events2 --now`: the addresses and whether the TCP transport
/// currently has this path established. In active-backup one path is
/// established while the connection is up. The raw `ipv4:IP:port` forms and
/// the peer-node-id are kept verbatim because `drbdsetup del-path/new-path`
/// take them as arguments (reconnect steering).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathState {
    /// Peer IP of this path, bare (no `ipv4:` prefix, no port).
    pub peer: String,
    pub established: bool,
    /// `peer-node-id:` field of the path line.
    pub peer_node_id: Option<u32>,
    /// Raw local address as printed, e.g. `ipv4:198.51.100.1:7789`.
    pub local_addr: String,
    /// Raw peer address as printed, e.g. `ipv4:198.51.100.2:7789`.
    pub peer_addr: String,
}

/// A DRBD generation fingerprint for one node: the four generation UUIDs
/// (Current, Bitmap-base, and two History) plus the out-of-sync block count,
/// as DRBD prints them on one side of a `drbd_sync_handshake` kernel block
/// (`self`/`peer` lines) or in `drbdadm get-gi`. The UUIDs are 64-bit.
///
/// During a split-brain the generation lineage is the only data-based answer
/// to "who holds the superset of committed writes". DRBD disk-state labels
/// (UpToDate/Consistent) say whether a node stayed a healthy Primary, not how
/// current its data is: a stale survivor stays UpToDate while a fresher node
/// that crashed while serving comes back Consistent. Only the UUID history
/// shows who advanced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GenId {
    /// Current data generation UUID.
    pub current: u64,
    /// Bitmap's base data generation UUID (the generation the peer was last
    /// known to be at; blocks written since are tracked out-of-sync).
    pub bitmap: u64,
    /// Younger and older history UUIDs.
    pub history: [u64; 2],
    /// Out-of-sync blocks toward the peer (`bits:N`): unreplicated writes,
    /// committed data the peer does not have. Higher means more at stake.
    pub bits: u64,
    /// DRBD's UUID flags (`flags:X`, printed in hex). 0 when absent or
    /// unparseable, which means no flag is assumed.
    pub flags: u64,
}

/// DRBD's `UUID_FLAG_CRASHED_PRIMARY` (drbd_protocol.h): set at attach on a
/// node whose metadata records it was Primary when it went down, and cleared
/// only once both disks are UpToDate together again; a later promotion does
/// not clear it.
pub const UUID_FLAG_CRASHED_PRIMARY: u64 = 1 << 1;

/// DRBD's `UUID_PRIMARY` (drbd.h): bit 0 of a generation UUID records that
/// the node was Primary when the UUID was set, not a different generation.
/// DRBD masks it out of every comparison (`uuid_compare`), so `...74` and
/// `...75` are the same generation and must compare equal here too.
const UUID_PRIMARY: u64 = 1;

/// Whether two generation UUIDs name the same generation, the way DRBD compares
/// them (bit 0 ignored). A zero UUID (unset slot) never matches.
pub fn same_generation(a: u64, b: u64) -> bool {
    let (a, b) = (a & !UUID_PRIMARY, b & !UUID_PRIMARY);
    a != 0 && a == b
}

impl GenId {
    /// Whether `other_current` is a generation this node has already
    /// superseded, that is, it appears as this node's bitmap-base or in its
    /// history. If so this node descends from `other_current`: it holds every
    /// write the node at `other_current` had, and then advanced past it. A
    /// zero UUID never matches (unset slot).
    pub fn descends_from(&self, other_current: u64) -> bool {
        same_generation(other_current, self.bitmap)
            || self
                .history
                .iter()
                .any(|&h| same_generation(other_current, h))
    }

    /// Whether this node came back from a crash while Primary and has not
    /// resynced with the peer since. On that attach DRBD marks every
    /// activity-log extent out of sync, so `bits` overstates its real writes.
    pub fn crashed_primary(&self) -> bool {
        self.flags & UUID_FLAG_CRASHED_PRIMARY != 0
    }
}

/// The `self`+`peer` generation snapshot from the most recent DRBD connection
/// handshake (`drbd_sync_handshake` in the kernel log). This is DRBD's own
/// divergence snapshot, taken when it compared the two nodes, and it carries
/// the peer's UUIDs, which a StandAlone node cannot read any other way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeGen {
    pub local: GenId,
    pub peer: GenId,
}

/// One read of the kernel ring buffer for the split-brain resolver: the latest
/// complete handshake pair (if any) plus how many handshake headers the buffer
/// held for this resource. The count lets the resolver's telemetry tell "no
/// handshake at all" (the peer has not answered DRBD since the buffer last
/// wrapped) from "a handshake happened but its block was incomplete or
/// malformed", two failure classes that are measured separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LineageRead {
    pub pair: Option<HandshakeGen>,
    pub blocks: usize,
}

/// Coarse class of a lineage read, as logged by the resolver's evidence event.
pub fn lineage_class(read: &Result<LineageRead>) -> &'static str {
    match read {
        Err(_) => "collect_failed",
        Ok(r) if r.pair.is_some() => "present",
        Ok(r) if r.blocks > 0 => "incomplete",
        Ok(_) => "absent",
    }
}

#[async_trait::async_trait]
pub trait DrbdControl: Send + Sync {
    async fn status(&self) -> Result<DrbdStatus>;
    /// The local+peer generation UUIDs from the most recent DRBD connection
    /// handshake, read from the kernel ring buffer. `None` when no recent
    /// handshake is visible (peer never reached, or the buffer wrapped); the
    /// split-brain resolver then falls back to its role/keeper election.
    /// Default `None` so test doubles need not implement it.
    async fn handshake_gen(&self) -> Result<Option<HandshakeGen>> {
        Ok(None)
    }
    /// `handshake_gen` plus the handshake block count from the same buffer
    /// read (see `LineageRead`). Default derives from `handshake_gen` so test
    /// doubles keep working; the real controller reads dmesg once for both.
    async fn handshake_read(&self) -> Result<LineageRead> {
        let pair = self.handshake_gen().await?;
        Ok(LineageRead {
            blocks: usize::from(pair.is_some()),
            pair,
        })
    }
    /// Re-create this node's peer connection object (del-peer, then the
    /// resource file's new-peer, new-path and peer-device-options lines,
    /// without connecting). DRBD keeps the RECONNECT bit on a connection
    /// object once it has been Connected and lost, and a reconnect between
    /// two objects that both carry it can drop an owed resync (`no-sync by
    /// rule=reconnected`); a new object starts without it. The bitmap slot
    /// and its bits stay. Refused unless `recreate_shape_ok`, checked first
    /// and again right before the delete (see `guarded_recreate`). The
    /// caller re-applies its live options and connects. Default: refused,
    /// nothing done.
    async fn recreate_connection(&self) -> RecreateOutcome {
        RecreateOutcome::Refused("not supported".to_string())
    }
    /// Out-of-sync KiB toward the peer (`drbdsetup status --statistics`),
    /// `None` when unreadable. Logging only. Default `None`.
    async fn out_of_sync_kib(&self) -> Option<u64> {
        None
    }
    /// Requests from the upper layer (the iSCSI target) that DRBD has not
    /// completed yet (`upper-pending:` of `drbdsetup status --verbose
    /// --statistics`, summed over the volumes). `Ok(None)` when the field is
    /// absent from a readable status, `Err` when the status is unreadable.
    /// Default `Ok(None)` so test doubles need not implement it.
    async fn upper_pending(&self) -> Result<Option<u64>> {
        Ok(None)
    }
    /// One bounded read of this boot's kernel log, walked for a resync DRBD
    /// decided toward this copy and then never ran (see `scan_resync_skip`).
    /// Default: nothing owed, so test doubles need not implement it.
    async fn resync_skip_scan(&self) -> Result<SkipScan> {
        Ok(SkipScan::default())
    }
    /// `drbdadm invalidate`: mark this copy Inconsistent with a full bitmap.
    /// Connected to an UpToDate peer, DRBD starts a full resync with this
    /// node as the target; disconnected, the copy stays Inconsistent until
    /// the next connection resyncs it. The data blocks are not touched.
    /// Default no-op.
    async fn invalidate(&self) -> Result<()> {
        Ok(())
    }
    /// This node's current DRBD generation UUID (`drbdadm show-gi`), bit 0
    /// masked. `None` when unreadable. Default `None` so test doubles need not
    /// implement it.
    async fn local_current_uuid(&self) -> Option<u64> {
        None
    }
    /// The bitmap generation toward the peer (`parse_gi_bitmap`), read from
    /// the kernel with `drbdsetup get-gi <res> <peer-node-id> 0`: a lockless
    /// netlink read that answers while the I/O is suspended. Never through
    /// `drbdadm get-gi`, which falls back to the on-disk metadata (possibly
    /// older than the kernel's) when its drbdsetup call fails. `None` when
    /// unreadable. Default `None`.
    async fn peer_bitmap_uuid(&self) -> Option<u64> {
        None
    }
    /// Per-path state of the connection (arbitrated mode has two paths;
    /// fate-shared one). Default is "unknown" (empty) so test doubles and
    /// transports without path visibility degrade to a no-op in callers.
    async fn paths(&self) -> Result<Vec<PathState>> {
        Ok(Vec::new())
    }
    /// Reconnect-time steering: while the connection is down, remove every
    /// configured path whose peer is not in `keep_peer_ips`, so the next
    /// connect can only use the kept (direct) paths. Returns how many paths
    /// were removed; 0 means nothing to steer (no fallback paths configured,
    /// addresses unknown, or a path still established). The kernel refuses
    /// del-path on an established transport, so callers must only steer from
    /// a disconnected state. Restore the removed standby paths afterwards with
    /// [`DrbdControl::restore_paths`].
    async fn steer_paths_to(&self, _keep_peer_ips: &[String]) -> Result<usize> {
        Ok(0)
    }
    /// Re-add any config-declared paths missing from the kernel (undo of
    /// [`DrbdControl::steer_paths_to`], via `drbdadm adjust`).
    async fn restore_paths(&self) -> Result<()> {
        Ok(())
    }
    /// Whether the kernel has no peer object for this resource while the
    /// resource file declares one (a dry-run `drbdadm adjust` would only
    /// re-create the connection). Default `false`.
    async fn peer_object_missing(&self) -> Result<bool> {
        Ok(false)
    }
    /// Re-create the peer object from the resource file without connecting
    /// (`new-peer`, `new-path`, `peer-device-options` from a dry-run adjust).
    /// The caller re-applies its live net options, then connects. Default
    /// no-op.
    async fn recreate_peer_object(&self) -> Result<()> {
        Ok(())
    }
    /// Whether this node's connection still carries a `--discard-my-data`
    /// offer. DRBD 9 only ever sets that flag on connect: it survives a
    /// disconnect and a `--discard-my-data=no` reconnect, and is cleared only
    /// by a handshake that completes, a successful promote, or deleting the
    /// peer object. Read from debugfs (`CONN_DISCARD_MY_DATA`); `None` when
    /// unreadable. Default `Some(false)` for test doubles.
    async fn discard_offer_pending(&self) -> Option<bool> {
        Some(false)
    }
    /// Withdraw a pending discard offer: delete the peer connection object
    /// and re-create it without connecting (see `recreate_peer_object`); the
    /// caller re-applies its live net options and connects plainly. Refused
    /// on a Primary, a connected or fenced node, or when the resource file
    /// differs from the kernel in more than connection and option lines.
    /// Default no-op.
    async fn withdraw_discard_offer(&self) -> Result<()> {
        Ok(())
    }
    async fn up(&self) -> Result<()>;
    async fn primary(&self) -> Result<()>;
    /// `drbdadm connect`: non-destructive reconnect. Never discards.
    async fn connect(&self) -> Result<()>;
    /// `drbdadm disconnect`: a plain disconnect that the kernel refuses on a
    /// Primary whose peer cannot be outdated (the resource-and-stonith
    /// refusal), which makes it safe to attempt from a demoted Secondary in
    /// the replication-failback dance. The refusal is the safety net; never
    /// bypass it here. `disconnect_force` does, and it creates a split-brain
    /// under dual-Primary write load.
    async fn disconnect(&self) -> Result<()>;
    /// `drbdadm disconnect --force`: drop the connection even when the
    /// resource refuses a plain disconnect ("Need access to UpToDate data").
    /// Paired with `connect` to clear the mutual-SyncSource limbo; never
    /// discards data (both sides are UpToDate).
    async fn disconnect_force(&self) -> Result<()>;
    /// `drbdadm net-options --fencing=<policy>`: set the fencing policy live.
    /// It applies on a Connected Primary with no state change. `dont-care` is
    /// the DRBD default, so `drbdsetup show` omits the line when it is set.
    /// Used only to bracket the stuck-WFBitMap bounce: an admin disconnect
    /// under an armed fencing policy makes the peer fence and outdate this
    /// node and can create a split-brain with no data written; `dont-care` for
    /// the seconds of the bounce removes that path. Callers must restore the
    /// configured policy afterwards: leaving `dont-care` in place removes the
    /// split-brain protection.
    async fn set_fencing(&self, policy: &str) -> Result<()>;
    /// The fencing policy the kernel runs now (`drbdsetup show`), `None`
    /// when unreadable. Re-creating the peer object re-applies the `.res`
    /// file's policy, so a policy set live does not stick by itself.
    async fn live_fencing(&self) -> Option<String>;
    /// DRBD's reconnect interval (`connect-int`, seconds) set live.
    async fn set_connect_int(&self, secs: u32) -> Result<()> {
        let _ = secs;
        Ok(())
    }
    /// The `connect-int` the kernel runs now (`drbdsetup show` leaves the
    /// default, 10, out), `None` when unreadable.
    async fn live_connect_int(&self) -> Option<u32> {
        None
    }
    /// `drbdadm new-current-uuid`: start a new data generation on this
    /// copy. Freeze mode: a frozen Primary that wrote nothing during a split
    /// is merely behind its peer, which DRBD will not resolve in its favour
    /// (a Primary never becomes a sync target); a new generation makes the
    /// next handshake a split-brain, which the peer's discard offer decides.
    async fn new_current_uuid(&self) -> Result<()>;
    /// `drbdadm resume-io`: lift an explicit I/O suspend. The fence-peer
    /// handler never runs it; the daemon does once the cluster heals.
    async fn resume_io(&self) -> Result<()>;
    /// `drbdadm suspend-io`: freeze this copy's I/O again. Only the crash
    /// boundary uses it: it re-freezes a yielded copy whose suspend it lifted
    /// when it then holds instead of discarding.
    async fn suspend_io(&self) -> Result<()>;
    /// `drbdadm connect --discard-my-data`: destructive, throws away this
    /// node's diverged writes and resyncs from the peer. Only the split-brain
    /// loser runs this.
    async fn connect_discard(&self) -> Result<()>;
    /// `drbdadm secondary`: demote (required before `--discard-my-data`, which
    /// needs the device closed).
    async fn secondary(&self) -> Result<()>;
    /// `drbdadm primary --force`: promote even if not UpToDate.
    async fn force_primary(&self) -> Result<()>;
    /// `drbdadm attach`: re-attach the backing disk (fails harmlessly while
    /// the device is absent; used to recover from a transient disk loss).
    async fn attach(&self) -> Result<()>;
}

pub struct DrbdController {
    resource: String,
}

impl DrbdController {
    pub fn new(config: &Config) -> Self {
        Self {
            resource: format!("twinstor-{}", config.storage.drbd_resource),
        }
    }
}

#[async_trait::async_trait]
impl DrbdControl for DrbdController {
    async fn peer_bitmap_uuid(&self) -> Option<u64> {
        let node = peer_node_id(&self.resource).await?.to_string();
        let text =
            crate::cmd::cmd_output_for("drbdsetup", &["get-gi", &self.resource, &node, "0"], 15)
                .await
                .ok()?;
        parse_gi_bitmap(&text)
    }

    async fn local_current_uuid(&self) -> Option<u64> {
        let text = crate::cmd::cmd_output_for("drbdadm", &["show-gi", &self.resource], 15)
            .await
            .ok()?;
        parse_gi_current(&text)
    }

    async fn status(&self) -> Result<DrbdStatus> {
        // `drbdadm status` is the first await of nearly every tick and has
        // many callers, so it must fail fast: drbdsetup can hang indefinitely
        // on a wedged DRBD netlink, and an unbounded call would freeze the
        // loop. A healthy status returns in well under a second; 15 s means
        // netlink is wedged.
        let text = crate::cmd::cmd_output_for("drbdadm", &["status", &self.resource], 15)
            .await
            .context("running drbdadm status")?;
        parse_drbdadm_text(&text)
    }

    async fn up(&self) -> Result<()> {
        info!(resource = %self.resource, "bringing DRBD resource up");
        run_drbdadm(&["up", &self.resource]).await
    }

    async fn primary(&self) -> Result<()> {
        info!(resource = %self.resource, "promoting to primary");
        run_drbdadm(&["primary", &self.resource]).await
    }

    async fn connect(&self) -> Result<()> {
        info!(resource = %self.resource, "drbd connect (non-destructive)");
        // DRBD 9 keeps `--discard-my-data` as a sticky flag on the kernel peer
        // object, and the `=no` spelling below does not clear it: the kernel's
        // connect only ever sets the flag (DRBD 9.2.16 source). A node that
        // offered a discard earlier re-offers it on this connect unless the
        // offer was withdrawn first; see `discard_offer_pending` and
        // `withdraw_discard_offer`, which every plain connect after a discard
        // round goes through (`steered_connect`). The `=no` stays so the
        // intent reads plainly in the logs; drbd-utils that reject the
        // spelling fall back to the bare form.
        if run_drbdadm(&["connect", "--discard-my-data=no", &self.resource])
            .await
            .is_ok()
        {
            return Ok(());
        }
        run_drbdadm(&["connect", &self.resource]).await
    }

    async fn disconnect(&self) -> Result<()> {
        info!(resource = %self.resource, "drbd disconnect (plain, kernel-guarded)");
        run_drbdadm(&["disconnect", &self.resource]).await
    }

    async fn disconnect_force(&self) -> Result<()> {
        warn!(resource = %self.resource, "drbd disconnect --force (dropping the connection; a disconnect discards nothing)");
        run_drbdadm(&["disconnect", "--force", &self.resource]).await
    }

    async fn resume_io(&self) -> Result<()> {
        info!(resource = %self.resource, "drbd resume-io (lifting leftover I/O suspend)");
        run_drbdadm(&["resume-io", &self.resource]).await
    }

    async fn suspend_io(&self) -> Result<()> {
        warn!(resource = %self.resource, "drbd suspend-io (freezing this copy's I/O again)");
        run_drbdadm(&["suspend-io", &self.resource]).await
    }

    async fn connect_discard(&self) -> Result<()> {
        warn!(resource = %self.resource, "drbd connect --discard-my-data (discarding local diverged writes)");
        run_drbdadm(&["connect", "--discard-my-data", &self.resource]).await
    }

    async fn secondary(&self) -> Result<()> {
        info!(resource = %self.resource, "demoting to secondary");
        run_drbdadm(&["secondary", &self.resource]).await
    }

    async fn force_primary(&self) -> Result<()> {
        info!(resource = %self.resource, "force-promoting to primary");
        run_drbdadm(&["primary", "--force", &self.resource]).await
    }

    async fn set_fencing(&self, policy: &str) -> Result<()> {
        info!(resource = %self.resource, policy = %policy, "setting DRBD fencing policy live");
        let arg = format!("--fencing={policy}");
        run_drbdadm(&["net-options", &arg, &self.resource]).await
    }

    async fn live_fencing(&self) -> Option<String> {
        let out = crate::cmd::cmd_output_for("drbdsetup", &["show", &self.resource], 10)
            .await
            .ok()?;
        // `drbdsetup show` leaves the default out: a readable dump with a net
        // section and no fencing line runs `dont-care`.
        parse_fencing(&out).or_else(|| out.contains("net {").then(|| "dont-care".to_string()))
    }

    async fn set_connect_int(&self, secs: u32) -> Result<()> {
        // drbdsetup on the peer connection, not `drbdadm net-options`: drbdadm
        // re-sends every net option of the .res file with it, the fencing
        // policy included, and would put `resource-only` back under freeze
        // mode until the next pass re-armed it. drbdsetup changes only this
        // one.
        let node_id = peer_node_id(&self.resource)
            .await
            .context("peer node-id unreadable (drbdsetup events2)")?;
        info!(resource = %self.resource, secs, "setting DRBD connect-int live");
        let arg = format!("--connect-int={secs}");
        crate::cmd::run_cmd_for(
            "drbdsetup",
            &["net-options", &self.resource, &node_id.to_string(), &arg],
            30,
        )
        .await
    }

    async fn live_connect_int(&self) -> Option<u32> {
        let out = crate::cmd::cmd_output_for("drbdsetup", &["show", &self.resource], 10)
            .await
            .ok()?;
        parse_connect_int(&out)
            .or_else(|| out.contains("net {").then_some(DRBD_DEFAULT_CONNECT_INT))
    }

    async fn new_current_uuid(&self) -> Result<()> {
        warn!(resource = %self.resource, "drbd new-current-uuid (this copy starts a new data generation)");
        run_drbdadm(&["new-current-uuid", &self.resource]).await
    }

    async fn attach(&self) -> Result<()> {
        debug!(resource = %self.resource, "attempting to attach backing disk");
        run_drbdadm(&["attach", &self.resource]).await
    }

    async fn paths(&self) -> Result<Vec<PathState>> {
        // Bounded: drbdsetup can block on wedged DRBD netlink. `events2 --now`
        // is a one-shot snapshot (returns immediately when healthy).
        let text =
            crate::cmd::cmd_output_for("drbdsetup", &["events2", "--now", &self.resource], 15)
                .await
                .context("running drbdsetup events2 --now")?;
        Ok(parse_events2_paths(&text))
    }

    async fn steer_paths_to(&self, keep_peer_ips: &[String]) -> Result<usize> {
        let paths = self.paths().await?;
        // Refuse to steer a live transport: del-path is rejected on an
        // established path anyway, and a half-steered state helps nobody.
        if paths.iter().any(|p| p.established) {
            return Ok(0);
        }
        let keep: Vec<&PathState> = paths
            .iter()
            .filter(|p| keep_peer_ips.contains(&p.peer))
            .collect();
        if keep.is_empty() {
            // Deleting every path would strand the connection entirely.
            return Ok(0);
        }
        let mut removed = 0;
        for p in paths.iter().filter(|p| !keep_peer_ips.contains(&p.peer)) {
            let Some(node_id) = p.peer_node_id else {
                continue;
            };
            if p.local_addr.is_empty() || p.peer_addr.is_empty() {
                continue;
            }
            info!(resource = %self.resource, path = %p.peer,
                  "steering: removing fallback path so the connect lands on the direct link");
            // Bounded (see `paths`): a wedged drbdsetup must not hang the tick.
            match crate::cmd::run_cmd_for(
                "drbdsetup",
                &[
                    "del-path",
                    &self.resource,
                    &node_id.to_string(),
                    &p.local_addr,
                    &p.peer_addr,
                ],
                15,
            )
            .await
            {
                Ok(()) => removed += 1,
                Err(e) => warn!(resource = %self.resource, path = %p.peer, error = %e,
                      "steering: del-path failed; connect may land on the fallback path"),
            }
        }
        Ok(removed)
    }

    async fn restore_paths(&self) -> Result<()> {
        debug!(resource = %self.resource, "restoring standby paths (drbdadm adjust)");
        run_drbdadm(&["adjust", &self.resource]).await
    }

    async fn peer_object_missing(&self) -> Result<bool> {
        let dry = crate::cmd::cmd_output_for("drbdadm", &["-d", "adjust", &self.resource], 30)
            .await
            .context("running drbdadm -d adjust")?;
        Ok(peer_recreate_commands(&dry_run_commands(&dry)).is_some())
    }

    async fn recreate_peer_object(&self) -> Result<()> {
        let dry = crate::cmd::cmd_output_for("drbdadm", &["-d", "adjust", &self.resource], 30)
            .await
            .context("running drbdadm -d adjust")?;
        let cmds = dry_run_commands(&dry);
        let Some(create) = peer_recreate_commands(&cmds) else {
            anyhow::bail!(
                "a dry-run adjust does not propose re-creating the peer object: {cmds:?}"
            );
        };
        for line in create {
            let words = shell_words(line);
            let args: Vec<&str> = words.iter().skip(1).map(String::as_str).collect();
            crate::cmd::run_cmd_for("drbdsetup", &args, 15)
                .await
                .with_context(|| format!("drbdsetup {}", args.join(" ")))?;
        }
        Ok(())
    }

    async fn discard_offer_pending(&self) -> Option<bool> {
        let mounted = std::fs::read_to_string("/proc/mounts").is_ok_and(|m| {
            m.lines()
                .any(|l| l.split_whitespace().nth(2) == Some("debugfs"))
        });
        if !mounted {
            // dom0 normally has debugfs mounted; mount it once if not (bounded).
            let _ = crate::cmd::run_cmd_for(
                "mount",
                &["-t", "debugfs", "none", "/sys/kernel/debug"],
                5,
            )
            .await;
        }
        let dir = format!(
            "/sys/kernel/debug/drbd/resources/{}/connections",
            self.resource
        );
        let mut seen = false;
        let mut pending = false;
        for e in std::fs::read_dir(&dir).ok()?.flatten() {
            let text = std::fs::read_to_string(e.path().join("debug")).ok()?;
            pending |= debugfs_discard_flag(&text)?;
            seen = true;
        }
        // No connection object at all is not "no offer": it is a node whose
        // peer is missing (see `peer_object_missing`).
        seen.then_some(pending)
    }

    async fn withdraw_discard_offer(&self) -> Result<()> {
        // Only on a node that is not serving and whose connection is down:
        // a promote already clears the flag (a Primary never carries it),
        // and deleting the connection of a fenced or connected node would
        // lift its fencing freeze or disconnect it administratively.
        let st = self.status().await.context("drbdadm status")?;
        if st.role != Role::Secondary
            || st.suspended_fencing
            || !matches!(
                st.connection,
                ConnectionState::StandAlone | ConnectionState::Connecting
            )
        {
            anyhow::bail!(
                "not withdrawing: role {:?}, connection {:?}, suspended:fencing {}",
                st.role,
                st.connection,
                st.suspended_fencing
            );
        }
        self.del_peer_and_recreate(
            "withdrawing this node's pending discard offer: re-creating the peer \
             connection object (del-peer, then new-peer/new-path without connecting)",
        )
        .await?;
        match self.discard_offer_pending().await {
            Some(true) => anyhow::bail!("discard offer still pending after re-creating the peer"),
            _ => Ok(()),
        }
    }

    async fn recreate_connection(&self) -> RecreateOutcome {
        guarded_recreate(&ControllerOps(self), std::time::Duration::from_secs(2)).await
    }

    async fn out_of_sync_kib(&self) -> Option<u64> {
        let out = crate::cmd::cmd_output_for(
            "drbdsetup",
            &["status", &self.resource, "--statistics"],
            10,
        )
        .await
        .ok()?;
        parse_out_of_sync_kib(&out)
    }

    async fn upper_pending(&self) -> Result<Option<u64>> {
        let out = crate::cmd::cmd_output_for(
            "drbdsetup",
            &["status", &self.resource, "--verbose", "--statistics"],
            10,
        )
        .await
        .context("running drbdsetup status --verbose --statistics")?;
        Ok(parse_upper_pending(&out))
    }

    async fn handshake_gen(&self) -> Result<Option<HandshakeGen>> {
        // The peer's generation UUIDs are only observable from DRBD's own
        // connection-handshake log, and the kernel ring buffer is the source.
        // Bounded so a slow or oversized dmesg cannot stall the tick.
        let text = crate::cmd::cmd_output_for("dmesg", &[], 10)
            .await
            .context("running dmesg for the DRBD handshake generations")?;
        Ok(parse_handshake_gen(&text, &self.resource))
    }
    async fn handshake_read(&self) -> Result<LineageRead> {
        let text = crate::cmd::cmd_output_for("dmesg", &[], 10)
            .await
            .context("running dmesg for the DRBD handshake generations")?;
        Ok(LineageRead {
            pair: parse_handshake_gen(&text, &self.resource),
            blocks: handshake_block_count(&text, &self.resource),
        })
    }

    async fn resync_skip_scan(&self) -> Result<SkipScan> {
        // Bounded like the handshake read: one dmesg per call.
        let text = crate::cmd::cmd_output_for("dmesg", &[], 10)
            .await
            .context("running dmesg for the DRBD resync decisions")?;
        Ok(scan_resync_skip(&text, &self.resource))
    }

    async fn invalidate(&self) -> Result<()> {
        warn!(resource = %self.resource,
              "drbd invalidate (this copy becomes Inconsistent and is rebuilt by a full resync \
               from the peer; its data blocks are not touched)");
        // Bounded through the command choke point. Writing the full bitmap of
        // a large device takes longer than the usual drbdadm bound.
        crate::cmd::run_cmd_for("drbdadm", &["invalidate", &self.resource], 60).await
    }
}

impl DrbdController {
    /// Delete the peer connection object and re-create it from the resource
    /// file without connecting (see `recreate_peer_object`). The re-add goes
    /// through the lines of a dry-run `adjust`, which would also apply any
    /// drift between the resource file and the kernel: only the connection
    /// itself may change, so anything else refuses before the delete (the
    /// regenerate-config hazard of applying a changed resource file to a
    /// live resource). Option lines are allowed: the caller re-applies its
    /// live options right after, before it connects. Every command is
    /// bounded; the re-creation is retried, because a node left without a
    /// peer object is unreplicated (the periodic check repairs it too).
    async fn del_peer_and_recreate(&self, why: &str) -> Result<()> {
        let dry = crate::cmd::cmd_output_for("drbdadm", &["-d", "adjust", &self.resource], 30)
            .await
            .context("running drbdadm -d adjust")?;
        if let Some(other) = dry_run_beyond_connection(&dry) {
            anyhow::bail!(
                "drbdadm adjust would change more than the connection ({other}); \
                 not re-creating the peer object"
            );
        }
        let node_id = peer_node_id(&self.resource)
            .await
            .context("peer node-id unreadable (drbdsetup events2)")?;
        warn!(resource = %self.resource, peer_node_id = node_id, "{why}");
        crate::cmd::run_cmd_for(
            "drbdsetup",
            &["del-peer", &self.resource, &node_id.to_string()],
            30,
        )
        .await
        .context("drbdsetup del-peer")?;
        let mut last = Ok(());
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            last = self.recreate_peer_object().await;
            if last.is_ok() {
                break;
            }
        }
        last.context("re-creating the peer object after del-peer")
    }
}

/// A dry-run adjust line that would change more than the connection (its
/// paths and its net or resource options), if any.
fn dry_run_beyond_connection(dry: &str) -> Option<String> {
    dry_run_commands(dry)
        .into_iter()
        .find(|l| {
            !["connect", "new-path", "net-options", "resource-options"]
                .iter()
                .any(|c| l.starts_with(&format!("drbdsetup {c} ")))
        })
        .map(str::to_string)
}

/// How a connection re-creation ended (see `guarded_recreate`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecreateOutcome {
    /// Deleted and re-created from the resource file, not connected yet.
    Done,
    /// Refused before anything was deleted: nothing changed.
    Refused(String),
    /// The delete ran (or may have) and the re-creation did not finish: the
    /// caller must restore the peer object and connect.
    FailedAfterDelete(String),
}

/// The returner shape a connection re-creation requires: a Secondary
/// whose disk is Outdated or Consistent (its owed resync not started), I/O
/// not suspended (deleting the connection would lift a fencing freeze),
/// and the connection Connecting, DRBD's own state after a drop (never a
/// connected pair, never a StandAlone resource another flow owns).
pub fn recreate_shape_ok(st: &DrbdStatus) -> bool {
    st.role == Role::Secondary
        && matches!(st.disk, DiskState::Outdated | DiskState::Consistent)
        && st.connection == ConnectionState::Connecting
        && !st.suspended_any
}

/// How long the dry-run adjust of a connection re-creation may take: the
/// whole sequence must fit before DRBD's next reconnect.
const RECREATE_DRY_RUN_SECS: u64 = 5;

/// The steps of a connection re-creation, behind a seam so the ordering of
/// its checks is unit-tested.
#[async_trait::async_trait]
trait RecreateOps: Send + Sync {
    async fn status(&self) -> Result<DrbdStatus>;
    async fn dry_run_adjust(&self, bound_secs: u64) -> Result<String>;
    async fn peer_node_id(&self) -> Option<u32>;
    async fn del_peer(&self, node_id: u32) -> Result<()>;
    async fn recreate_peer_object(&self) -> Result<()>;
}

/// Re-create the connection object, refusing before the delete unless every
/// check passes: the shape, a dry-run adjust (bounded to
/// `RECREATE_DRY_RUN_SECS`) proposing nothing beyond the connection, a
/// readable peer node-id, and the shape again on a status read right
/// before `del-peer`: DRBD may have reconnected during the dry run, and a
/// delete then would cut a live connection. After the delete, the
/// re-creation is retried (`retry_sleep` between attempts).
async fn guarded_recreate(
    ops: &dyn RecreateOps,
    retry_sleep: std::time::Duration,
) -> RecreateOutcome {
    let refuse = |why: String| RecreateOutcome::Refused(why);
    match ops.status().await {
        Ok(st) if recreate_shape_ok(&st) => {}
        Ok(st) => {
            return refuse(format!(
                "not the shape: role {:?}, disk {:?}, connection {:?}, suspended {}",
                st.role, st.disk, st.connection, st.suspended_any
            ));
        }
        Err(e) => return refuse(format!("status unreadable: {e}")),
    }
    let dry = match ops.dry_run_adjust(RECREATE_DRY_RUN_SECS).await {
        Ok(d) => d,
        Err(e) => return refuse(format!("dry-run adjust: {e}")),
    };
    if let Some(other) = dry_run_beyond_connection(&dry) {
        return refuse(format!(
            "adjust would change more than the connection ({other})"
        ));
    }
    let Some(node_id) = ops.peer_node_id().await else {
        return refuse("peer node-id unreadable".to_string());
    };
    match ops.status().await {
        Ok(st) if recreate_shape_ok(&st) => {}
        Ok(st) => {
            return refuse(format!(
                "the state changed before the delete: role {:?}, disk {:?}, connection {:?}",
                st.role, st.disk, st.connection
            ));
        }
        Err(e) => return refuse(format!("status unreadable before the delete: {e}")),
    }
    if let Err(e) = ops.del_peer(node_id).await {
        return RecreateOutcome::FailedAfterDelete(format!("drbdsetup del-peer: {e}"));
    }
    let mut last = Ok(());
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(retry_sleep).await;
        }
        last = ops.recreate_peer_object().await;
        if last.is_ok() {
            return RecreateOutcome::Done;
        }
    }
    RecreateOutcome::FailedAfterDelete(format!(
        "re-creating the peer object after del-peer: {}",
        last.err().map(|e| e.to_string()).unwrap_or_default()
    ))
}

/// `RecreateOps` on the real controller.
struct ControllerOps<'a>(&'a DrbdController);

#[async_trait::async_trait]
impl RecreateOps for ControllerOps<'_> {
    async fn status(&self) -> Result<DrbdStatus> {
        DrbdControl::status(self.0).await
    }
    async fn dry_run_adjust(&self, bound_secs: u64) -> Result<String> {
        crate::cmd::cmd_output_for("drbdadm", &["-d", "adjust", &self.0.resource], bound_secs)
            .await
            .context("running drbdadm -d adjust")
    }
    async fn peer_node_id(&self) -> Option<u32> {
        peer_node_id(&self.0.resource).await
    }
    async fn del_peer(&self, node_id: u32) -> Result<()> {
        warn!(resource = %self.0.resource, peer_node_id = node_id,
              "re-creating the peer connection object so the owed resync is not dropped \
               (del-peer, then new-peer/new-path/peer-device-options without connecting)");
        crate::cmd::run_cmd_for(
            "drbdsetup",
            &["del-peer", &self.0.resource, &node_id.to_string()],
            30,
        )
        .await
    }
    async fn recreate_peer_object(&self) -> Result<()> {
        DrbdControl::recreate_peer_object(self.0).await
    }
}

/// The out-of-sync KiB of `drbdsetup status --statistics` (the first peer
/// device's `out-of-sync:` field).
pub fn parse_out_of_sync_kib(text: &str) -> Option<u64> {
    text.split_whitespace()
        .find_map(|w| w.strip_prefix("out-of-sync:"))
        .and_then(|v| v.parse().ok())
}

/// The `upper-pending:` fields of `drbdsetup status --verbose --statistics`
/// (one per volume), summed. `None` when no volume line carries the field or
/// a value does not parse.
pub fn parse_upper_pending(text: &str) -> Option<u64> {
    let mut total: Option<u64> = None;
    for v in text
        .split_whitespace()
        .filter_map(|w| w.strip_prefix("upper-pending:"))
    {
        total = Some(total.unwrap_or(0) + v.parse::<u64>().ok()?);
    }
    total
}

/// Parse the `path` lines of `drbdsetup events2 --now` output:
///
/// ```text
/// exists path name:twinstor-data peer-node-id:1 conn-name:twinstor-2 \
///     local:ipv4:198.51.100.1:7789 peer:ipv4:198.51.100.2:7789 established:yes
/// ```
///
/// Tolerant of unknown fields; a path line without a parseable `peer:` or
/// `established:` field is skipped rather than failing the whole read.
pub fn parse_events2_paths(text: &str) -> Vec<PathState> {
    let mut out = Vec::new();
    for line in text.lines() {
        if !line.split_whitespace().any(|w| w == "path") {
            continue;
        }
        let mut peer: Option<String> = None;
        let mut established: Option<bool> = None;
        let mut peer_node_id: Option<u32> = None;
        let mut local_addr = String::new();
        let mut peer_addr = String::new();
        for word in line.split_whitespace() {
            if let Some(addr) = word.strip_prefix("peer:") {
                peer_addr = addr.to_string();
                // `ipv4:198.51.100.2:7789` or `ipv6:[::1]:7789` to the bare address.
                let addr = addr
                    .strip_prefix("ipv4:")
                    .or_else(|| addr.strip_prefix("ipv6:"))
                    .unwrap_or(addr);
                let bare = addr.rsplit_once(':').map(|(ip, _port)| ip).unwrap_or(addr);
                peer = Some(bare.trim_matches(['[', ']']).to_string());
            } else if let Some(addr) = word.strip_prefix("local:") {
                local_addr = addr.to_string();
            } else if let Some(v) = word.strip_prefix("peer-node-id:") {
                peer_node_id = v.parse().ok();
            } else if let Some(v) = word.strip_prefix("established:") {
                established = Some(v == "yes");
            }
        }
        if let (Some(peer), Some(established)) = (peer, established) {
            out.push(PathState {
                peer,
                established,
                peer_node_id,
                local_addr,
                peer_addr,
            });
        }
    }
    out
}

/// Extract the peer's DRBD node-id from a `drbdsetup events2 --now` snapshot,
/// from the `connection` object line (`exists connection … peer-node-id:N …`),
/// which carries the id even while StandAlone, unlike the `path` lines, which
/// are absent when disconnected. DRBD does not necessarily assign node-ids in
/// hostname order (a `.res` with no explicit `node-id` can give the
/// lower-hostname node id 1), so callers that address the peer by node-id
/// (`drbdsetup net-options <id>`) read it here instead of guessing from
/// hostname order.
pub fn parse_events2_peer_node_id(text: &str) -> Option<u32> {
    for line in text.lines() {
        let mut is_connection = false;
        let mut id: Option<u32> = None;
        for word in line.split_whitespace() {
            match word {
                "connection" => is_connection = true,
                _ if word.starts_with("peer-node-id:") => {
                    id = word
                        .strip_prefix("peer-node-id:")
                        .and_then(|v| v.parse().ok());
                }
                _ => {}
            }
        }
        if is_connection && let Some(id) = id {
            return Some(id);
        }
    }
    None
}

/// The peer's DRBD node-id from a live `events2` snapshot, or `None` if DRBD is
/// unconfigured or the field is absent.
pub async fn peer_node_id(resource: &str) -> Option<u32> {
    let text = crate::cmd::cmd_output_for("drbdsetup", &["events2", "--now", resource], 15)
        .await
        .ok()?;
    parse_events2_peer_node_id(&text)
}

/// Parse a `self`/`peer` message (kernel prefix already removed) into
/// `(is_peer, GenId)`. Original line shape (DRBD 9.2):
///
/// ```text
/// drbd twinstor-data/0 drbd0 twinstor-2: self 816..:000..:769..:1D1.. bits:79872 flags:22
/// drbd twinstor-data/0 drbd0 twinstor-2: peer 1B8..:816..:449..:08F.. bits:44033 flags:1022
/// ```
///
/// Returns `None` for any line that is not a well-formed self/peer generation
/// line (the four colon-separated 64-bit hex UUIDs and dirty count must parse).
fn parse_gen_line(line: &str) -> Option<(bool, GenId)> {
    let toks: Vec<&str> = line.split_whitespace().collect();
    let is_peer = match *toks.first()? {
        "self" => false,
        "peer" => true,
        _ => return None,
    };
    let uuid_tok = *toks.get(1)?;
    if uuid_tok.matches(':').count() != 3 {
        return None;
    }
    let mut parts = uuid_tok.split(':');
    let current = u64::from_str_radix(parts.next()?, 16).ok()?;
    let bitmap = u64::from_str_radix(parts.next()?, 16).ok()?;
    let h0 = u64::from_str_radix(parts.next()?, 16).ok()?;
    let h1 = u64::from_str_radix(parts.next()?, 16).ok()?;
    let bits = toks
        .iter()
        .find_map(|w| w.strip_prefix("bits:"))
        .and_then(|v| v.parse().ok())?;
    // Flags are advisory: an absent or malformed value reads as "no flags"
    // rather than rejecting a pair whose UUIDs and dirty count parsed.
    let flags = toks
        .iter()
        .find_map(|w| w.strip_prefix("flags:"))
        .and_then(|v| u64::from_str_radix(v, 16).ok())
        .unwrap_or(0);
    Some((
        is_peer,
        GenId {
            current,
            bitmap,
            history: [h0, h1],
            bits,
            flags,
        },
    ))
}

/// How many `drbd_sync_handshake:` headers the buffer holds for this
/// resource's volume 0, with the same record filter as `parse_handshake_gen`,
/// so "blocks > 0 but no pair" means the latest handshake block was incomplete
/// or malformed rather than absent. Telemetry only, never a decision input.
pub fn handshake_block_count(dmesg: &str, resource: &str) -> usize {
    let volume = format!("{resource}/0");
    dmesg
        .lines()
        .filter_map(|line| line.split_once("drbd ").map(|(_, record)| record))
        .filter(|record| record.split_whitespace().next() == Some(volume.as_str()))
        .filter(|record| {
            record
                .split_once(": ")
                .is_some_and(|(_, message)| message.trim() == "drbd_sync_handshake:")
        })
        .count()
}

/// Parse the latest explicitly delimited handshake for volume 0. Only a
/// `drbd_sync_handshake` header opens a window; the next two records in that
/// resource/volume must be self, then peer, with the same device/peer prefix.
/// A newer header invalidates the previous result even if its block is
/// partial. UUID dumps outside a window are diagnostics, neither evidence nor
/// invalidation. This validates log structure, not currency: a complete
/// historical pair cannot by itself authorise a data discard.
pub fn parse_handshake_gen(dmesg: &str, resource: &str) -> Option<HandshakeGen> {
    enum Window<'a> {
        Closed,
        SelfRecord(&'a str),
        PeerRecord(&'a str, GenId),
    }
    let mut window = Window::Closed;
    let mut latest: Option<HandshakeGen> = None;
    let volume = format!("{resource}/0");
    for line in dmesg.lines() {
        let Some((_, record)) = line.split_once("drbd ") else {
            continue;
        };
        if record.split_whitespace().next() != Some(volume.as_str()) {
            continue;
        }
        let Some((context, message)) = record.split_once(": ") else {
            window = Window::Closed;
            continue;
        };
        if message.trim() == "drbd_sync_handshake:" {
            latest = None;
            window = Window::SelfRecord(context);
            continue;
        }
        // Consume the window before parsing: an unexpected or malformed record
        // closes it, so a later diagnostic dump cannot complete the handshake.
        match std::mem::replace(&mut window, Window::Closed) {
            Window::SelfRecord(expected) if context == expected => {
                if let Some((false, local)) = parse_gen_line(message) {
                    window = Window::PeerRecord(context, local);
                }
            }
            Window::PeerRecord(expected, local) if context == expected => {
                if let Some((true, peer)) = parse_gen_line(message) {
                    latest = Some(HandshakeGen { local, peer });
                }
            }
            _ => {}
        }
    }
    latest
}

/// The `uuid_compare` verdict DRBD 9.2.16 reaches on a reconnect between
/// nodes with the same current generation, which drops a resync decided on
/// an earlier connection (evidence only, never the trigger).
const NO_SYNC_RECONNECTED: &str = "uuid_compare()=no-sync by rule=reconnected";

/// An interval of this boot's kernel log in which this copy may have taken
/// writes that the next reconnect did not resync (`scan_unfrozen_windows`).
#[derive(Debug, Clone, PartialEq)]
pub struct UnfrozenWindow {
    /// The record of the loss that opened it, trimmed: its kernel stamp makes
    /// it unique within a boot (the alert key).
    pub key: String,
    /// Kernel stamps (seconds since boot) of the loss and of the reconnect
    /// that closed the interval, when the log carries them.
    pub lost_at: Option<f64>,
    pub reconnected_at: Option<f64>,
    /// DRBD lifted the fencing suspend after the loss with no fence-peer
    /// answer of 3 to 7 before it: its after-fencing work acted on the
    /// state of an earlier connection, and this copy ran unfrozen while
    /// disconnected under its old generation.
    pub stale_clear: bool,
    /// The reconnect was `no-sync by rule=reconnected` with these `bits:`
    /// (self, peer): DRBD dropped that many out-of-sync blocks unsynced.
    pub no_sync_bits: Option<(u64, u64)>,
    /// DRBD's stale after-fencing step cleared the fencing suspend while a
    /// user suspend still held the I/O (`susp-io( user,fencing -> user )`),
    /// which also clears the pending new data generation, and a later lift
    /// while still disconnected ran with no `new current UUID` line between
    /// the two: this copy then served under its old generation.
    pub unguarded_lift: bool,
}

impl UnfrozenWindow {
    /// Whether this host's copy took the writes of the interval (and so is
    /// the one whose blocks the repair copies to the peer): it ran unfrozen
    /// itself, or the closing handshake dropped bits on this side.
    pub fn took_writes_here(&self) -> bool {
        self.stale_clear || self.unguarded_lift || self.no_sync_bits.is_some_and(|(s, _)| s > 0)
    }
}

/// The interval `scan_unfrozen_windows` is in: the window so far, whether a
/// fence-peer answer of 3 to 7 or a run's record came in it, and the last
/// handshake's bits and verdict.
struct OpenWindow {
    w: UnfrozenWindow,
    answered: bool,
    acted: bool,
    self_bits: Option<u64>,
    peer_bits: Option<u64>,
    no_sync: bool,
    /// A stale clear that left a user suspend in place, waiting for a lift.
    held_clear: bool,
    /// A new data generation was started since that clear.
    rotated: bool,
}

/// The kernel stamp of a raw `dmesg` line (`[ 1433.324123] ...`).
pub(crate) fn kernel_stamp(line: &str) -> Option<f64> {
    let rest = &line[line.find('[')? + 1..];
    rest.split_once(']')?.0.trim().parse().ok()
}

/// Walk this boot's kernel log for intervals, each from a loss of the
/// Connected link of `resource` to the reconnect that ends it, in which no
/// fence-peer run recorded this copy (`twinstor-fence-peer acked` mark) and
/// either DRBD cleared the new disconnect's freeze from an earlier
/// connection's state (`stale_clear`) or the reconnect dropped a non-empty
/// bitmap (`no-sync by rule=reconnected` with bits on either side). Only
/// intervals a reconnect has closed are returned: an open one is still the
/// handler's to catch. Evidence for an alert only, never for an action:
/// writes in flight at the loss are also counted in the bitmap and are
/// resent on the reconnect, so the copies may well be identical.
pub fn scan_unfrozen_windows(dmesg: &str, resource: &str) -> Vec<UnfrozenWindow> {
    let named = format!("drbd {resource} ");
    let resource_level = format!("drbd {resource}: ");
    let volume = format!("drbd {resource}/0 ");
    let acked_mark = format!("twinstor-fence-peer acked {resource} ");
    let mut out = Vec::new();
    let mut open: Option<OpenWindow> = None;
    for line in dmesg.lines() {
        if line.contains(&named) && line.contains("conn( Connected -> ") {
            open = Some(OpenWindow {
                w: UnfrozenWindow {
                    key: line.trim().to_string(),
                    lost_at: kernel_stamp(line),
                    reconnected_at: None,
                    stale_clear: false,
                    no_sync_bits: None,
                    unguarded_lift: false,
                },
                answered: false,
                acted: false,
                self_bits: None,
                peer_bits: None,
                no_sync: false,
                held_clear: false,
                rotated: false,
            });
            continue;
        }
        let Some(o) = open.as_mut() else {
            continue;
        };
        if line.contains(&acked_mark) {
            o.acted = true;
        } else if line.contains(&named) && line.contains("fence-peer exit code ") {
            let code = line
                .split("fence-peer exit code ")
                .nth(1)
                .and_then(|r| r.split_whitespace().next())
                .and_then(|c| c.parse::<u32>().ok());
            if code.is_some_and(|c| (3..=7).contains(&c)) {
                o.answered = true;
            }
        } else if line.contains(&resource_level)
            && line.contains("susp-io( ")
            && line.contains("[after-fencing]")
            && !o.answered
        {
            if line.contains(" -> no )") {
                o.w.stale_clear = true;
            } else {
                // Cleared under a hold: nothing ran unfrozen yet, but the
                // pending generation went with the fencing suspend.
                o.held_clear = true;
                o.rotated = false;
            }
        } else if line.contains(&resource_level)
            && line.contains("susp-io( ")
            && line.contains(" -> no )")
            && o.held_clear
            && !o.rotated
        {
            o.w.unguarded_lift = true;
        } else if let Some(record) = line.split_once(&volume).map(|(_, r)| r) {
            let message = record.split_once(": ").map_or("", |(_, m)| m.trim());
            if message.starts_with("new current UUID") {
                o.rotated = true;
            } else if let Some((is_peer, g)) = parse_gen_line(message) {
                if is_peer {
                    o.peer_bits = Some(g.bits);
                } else {
                    o.self_bits = Some(g.bits);
                }
            } else if message == NO_SYNC_RECONNECTED {
                o.no_sync = true;
            }
        } else if line.contains(&named) && line.contains(" -> Connected )") {
            let Some(OpenWindow {
                mut w,
                acted,
                self_bits,
                peer_bits,
                no_sync,
                ..
            }) = open.take()
            else {
                continue;
            };
            w.reconnected_at = kernel_stamp(line);
            let bits = (self_bits.unwrap_or(0), peer_bits.unwrap_or(0));
            if no_sync && (bits.0 > 0 || bits.1 > 0) {
                w.no_sync_bits = Some(bits);
            }
            if !acted && (w.stale_clear || w.unguarded_lift || w.no_sync_bits.is_some()) {
                out.push(w);
            }
        }
    }
    out
}

/// Whether this boot's kernel log shows this copy entering a resync as its
/// target (`repl( ... -> WFBitMapT )` or `-> SyncTarget )` of the resource's
/// volume) at a kernel stamp later than `since`. Pure.
pub fn sync_target_since(dmesg: &str, resource: &str, since: f64) -> bool {
    let volume = format!("drbd {resource}/");
    dmesg.lines().any(|l| {
        l.contains(&volume)
            && l.contains("repl( ")
            && (l.contains("-> WFBitMapT )") || l.contains("-> SyncTarget )"))
            && kernel_stamp(l).is_some_and(|t| t > since)
    })
}

/// Whether this boot's kernel log shows this copy entering a resync as its
/// source (`repl( ... -> WFBitMapS )` or `-> SyncSource )`) at a kernel
/// stamp later than `since`. Pure.
pub fn sync_source_since(dmesg: &str, resource: &str, since: f64) -> bool {
    let volume = format!("drbd {resource}/");
    dmesg.lines().any(|l| {
        l.contains(&volume)
            && l.contains("repl( ")
            && (l.contains("-> WFBitMapS )") || l.contains("-> SyncSource )"))
            && kernel_stamp(l).is_some_and(|t| t > since)
    })
}

/// The bitmap generation of a `drbdsetup get-gi` line (its second field):
/// 0 while no new data generation was started since the copies were last
/// in sync. `None` for anything else. Pure.
pub fn parse_gi_bitmap(text: &str) -> Option<u64> {
    let mut f = text.lines().next()?.trim().split(':');
    let cur = f.next()?;
    let bm = f.next()?;
    if cur.len() != 16 || bm.len() != 16 {
        return None;
    }
    u64::from_str_radix(cur, 16).ok()?;
    u64::from_str_radix(bm, 16).ok()
}

/// The kernel message DRBD logs when it clears the bitmap and its base
/// generation (evidence only).
const CLEARED_BITMAP: &str = "cleared bm UUID and bitmap";

/// The resource-level message DRBD prints when a copy that is not UpToDate
/// is forced Primary (`drbdadm primary --force`), after it sets the copy
/// UpToDate. Whoever forced it took that copy as it is: it closes the debt.
const FORCED_UP_TO_DATE: &str = "Forced to consider local data as UpToDate!";

/// At most this many skip-evidence lines are kept (a flapping link repeats
/// them on every reconnect).
const SKIP_EVIDENCE_MAX: usize = 16;

/// What this boot's kernel log says about a resync DRBD decided toward this
/// copy (see `scan_resync_skip`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkipScan {
    /// A resync toward this copy was decided (replication into `WFBitMapT`
    /// or `StartingSyncT` while the local disk was not already Inconsistent)
    /// and the local disk has not gone Inconsistent since. DRBD only leaves
    /// Inconsistent through a resync, so a resync that ran always closes it.
    pub owed_open: bool,
    /// The latest decision that opened it: the preceding handshake `self`,
    /// `peer` and `uuid_compare()=` records, then the transition record.
    /// Empty when nothing is owed.
    pub owed_evidence: Vec<String>,
    /// The `no-sync by rule=reconnected` and `cleared bm UUID and bitmap`
    /// records seen while it was open (evidence only, bounded).
    pub skip_evidence: Vec<String>,
    /// `bits:` of the last `self` and `peer` handshake records.
    pub self_bits: Option<u64>,
    pub peer_bits: Option<u64>,
    /// After the last transition into `StartingSyncT` (the start of an
    /// invalidate's full resync) and before the next transition into
    /// Inconsistent, a reconnect cleared the bitmap: that full bitmap is
    /// gone, so a resync that follows is not the full one.
    pub invalidate_cleared: bool,
    /// How many times a debt opened in this boot, and how many times the
    /// connection dropped (a local replication transition from `WFBitMapT`
    /// or `StartingSyncT` to `Off`) while the current one is open. Together
    /// they name one drop.
    pub owed_openings: usize,
    pub owed_drops: usize,
    /// Since the last transition into Inconsistent, the copy left
    /// Inconsistent through a force (the force line right after a
    /// `disk( Inconsistent -> X )`), not through a resync: a rebuild that
    /// was forced, not completed.
    pub forced_out_of_inconsistent: bool,
}

impl SkipScan {
    /// The verdict: the resync was skipped when one is owed and DRBD
    /// nonetheless calls this copy UpToDate. `disk` must be read before the
    /// kernel log the scan walked, so a resync that starts in between shows
    /// in the log (and closes it) rather than being missed.
    pub fn skipped(&self, disk: DiskState) -> bool {
        self.owed_open && disk == DiskState::UpToDate
    }

    /// How many `no-sync by rule=reconnected` records the evidence holds.
    pub fn no_sync_count(&self) -> usize {
        self.skip_evidence
            .iter()
            .filter(|l| l.ends_with(NO_SYNC_RECONNECTED))
            .count()
    }

    /// How many `cleared bm UUID and bitmap` records the evidence holds.
    pub fn cleared_bm_count(&self) -> usize {
        self.skip_evidence
            .iter()
            .filter(|l| l.contains(CLEARED_BITMAP))
            .count()
    }

    /// The decision record and the first skip record, on one line.
    pub fn evidence_line(&self) -> String {
        let owed = self.owed_evidence.last().map_or("-", String::as_str);
        match self.skip_evidence.first() {
            Some(skip) => format!("{owed} | {skip}"),
            None => owed.to_string(),
        }
    }
}

/// The `from` and `to` of a kernel state-change field such as
/// `disk( Outdated -> Inconsistent )` in `message`, for the field token
/// `field` (`disk(`, `repl(`). Whole tokens only, so `disk(` never matches
/// `pdsk(`.
fn state_change<'a>(message: &'a str, field: &str) -> Option<(&'a str, &'a str)> {
    let toks: Vec<&str> = message.split_whitespace().collect();
    let i = toks.iter().position(|t| *t == field)?;
    match toks.get(i + 1..i + 4)? {
        [from, "->", to] => Some((from, to)),
        _ => None,
    }
}

/// Walk this boot's kernel log in order for a resync DRBD decided toward
/// this copy that never ran. Only records of `<resource>/0` count, with the
/// same record filter as `parse_handshake_gen`, so a raw (`[ 13.2] drbd ...`)
/// and a syslog-prefixed line parse alike.
///
/// A local replication transition into `WFBitMapT` or `StartingSyncT` opens
/// the debt, unless the local disk is already Inconsistent then (a disk that
/// is Inconsistent can only become UpToDate through a resync). The device's
/// own transition into Inconsistent (`disk( X -> Inconsistent )`, never the
/// peer's `pdsk(`) closes it: the resync started. So does any transition out
/// of Inconsistent (`disk( Inconsistent -> X )`): the disk was Inconsistent,
/// so a debt opened before it would already have been closed, and one that
/// reads open was opened on a disk already Inconsistent whose earlier
/// transition the ring buffer no longer holds. So does a replication
/// transition into `WFBitMapS`, `StartingSyncS` or `SyncSource` while no
/// skip record has been seen since the debt opened: a later handshake made
/// this copy the source and the bitmaps were intact, so the resync covers
/// the regions owed. After a skip it does not: the cleared bits are gone,
/// and a later source phase only covers the bits set since. So
/// does the resource-level `Forced to consider local data as UpToDate!` (an
/// operator's or the daemon's attested force of this copy). DRBD 9.2.16 can drop an
/// owed resync on a later reconnect (`no-sync by rule=reconnected`, both
/// bitmaps cleared, the copy set `Outdated -> UpToDate`); those records are
/// kept as evidence only, the debt alone decides.
pub fn scan_resync_skip(dmesg: &str, resource: &str) -> SkipScan {
    let volume = format!("{resource}/0");
    let mut scan = SkipScan::default();
    let mut inconsistent = false;
    // The last device disk transition left Inconsistent.
    let mut left_inconsistent = false;
    // Inside an invalidate's window: after a StartingSyncT, before the next
    // transition into Inconsistent.
    let mut after_starting_sync_t = false;
    let (mut last_self, mut last_peer, mut last_compare): (
        Option<&str>,
        Option<&str>,
        Option<&str>,
    ) = (None, None, None);
    for line in dmesg.lines() {
        let Some((_, record)) = line.split_once("drbd ") else {
            continue;
        };
        let Some((context, message)) = record.split_once(": ") else {
            continue;
        };
        let message = message.trim();
        if context.trim() == resource && message == FORCED_UP_TO_DATE {
            scan.forced_out_of_inconsistent |= left_inconsistent;
            scan.owed_drops = 0;
            scan.owed_open = false;
            scan.owed_evidence.clear();
            scan.skip_evidence.clear();
            continue;
        }
        if record.split_whitespace().next() != Some(volume.as_str()) {
            continue;
        }
        let record = record.trim();
        if let Some((is_peer, rec)) = parse_gen_line(message) {
            if is_peer {
                last_peer = Some(record);
                scan.peer_bits = Some(rec.bits);
            } else {
                last_self = Some(record);
                scan.self_bits = Some(rec.bits);
            }
            continue;
        }
        if message.starts_with("uuid_compare()=") {
            last_compare = Some(record);
            if scan.owed_open
                && message == NO_SYNC_RECONNECTED
                && scan.skip_evidence.len() < SKIP_EVIDENCE_MAX
            {
                scan.skip_evidence.push(record.to_string());
            }
            continue;
        }
        if message.starts_with(CLEARED_BITMAP) {
            if after_starting_sync_t {
                scan.invalidate_cleared = true;
            }
            if scan.owed_open && scan.skip_evidence.len() < SKIP_EVIDENCE_MAX {
                scan.skip_evidence.push(record.to_string());
            }
            continue;
        }
        // The device's own record (`<res>/0 drbd0:`), not a peer device's.
        if context.split_whitespace().count() == 2
            && let Some((from, to)) = state_change(message, "disk(")
        {
            inconsistent = to == "Inconsistent";
            left_inconsistent = from == "Inconsistent";
            if inconsistent {
                after_starting_sync_t = false;
                scan.forced_out_of_inconsistent = false;
            }
            if inconsistent || from == "Inconsistent" {
                scan.owed_drops = 0;
                scan.owed_open = false;
                scan.owed_evidence.clear();
                scan.skip_evidence.clear();
            }
        }
        if let Some((from, to)) = state_change(message, "repl(")
            && scan.owed_open
            && matches!(from, "WFBitMapT" | "StartingSyncT")
            && to == "Off"
        {
            scan.owed_drops += 1;
        }
        if let Some((_, to)) = state_change(message, "repl(")
            && to == "StartingSyncT"
        {
            after_starting_sync_t = true;
            scan.invalidate_cleared = false;
        }
        if let Some((_, to)) = state_change(message, "repl(")
            && matches!(to, "WFBitMapS" | "StartingSyncS" | "SyncSource")
            && scan.skip_evidence.is_empty()
        {
            scan.owed_drops = 0;
            scan.owed_open = false;
            scan.owed_evidence.clear();
            scan.skip_evidence.clear();
        }
        if let Some((_, to)) = state_change(message, "repl(")
            && matches!(to, "WFBitMapT" | "StartingSyncT")
            && !inconsistent
        {
            if !scan.owed_open {
                scan.skip_evidence.clear();
                scan.owed_openings += 1;
                scan.owed_drops = 0;
            }
            scan.owed_open = true;
            scan.owed_evidence = [last_self, last_peer, last_compare, Some(record)]
                .into_iter()
                .flatten()
                .map(str::to_string)
                .collect();
        }
    }
    scan
}

/// Parse `drbdadm status` text output. Handles both DRBD 8.4 and 9.x formats:
///
/// ```text
/// twinstor-data role:Primary
///   disk:UpToDate
///   twinstor-2 role:Primary
///     replication:SyncSource peer-disk:Inconsistent done:1.52
/// ```
pub fn parse_drbdadm_text(text: &str) -> Result<DrbdStatus> {
    fn extract(line: &str, key: &str) -> Option<String> {
        line.find(key).map(|i| {
            let start = i + key.len();
            line[start..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string()
        })
    }

    let mut role = Role::Unknown;
    let mut disk = DiskState::Unknown;
    let mut connection = ConnectionState::StandAlone;
    let mut peer_role: Option<Role> = None;
    let mut peer_disk: Option<DiskState> = None;
    let mut suspended_user = false;
    let mut suspended_fencing = false;
    let mut suspended_any = false;
    let mut replication: Option<Replication> = None;
    let mut resync_done: Option<f64> = None;
    let mut has_peer = false;
    // Distinguish "StandAlone by default (never parsed a connection)" from
    // "StandAlone stated explicitly". Only the former may be inferred to
    // Connected from peer presence below.
    let mut explicit_connection = false;

    for line in text.lines() {
        let trimmed = line.trim();

        if let Some(r) = extract(trimmed, "role:") {
            if role == Role::Unknown {
                role = parse_role(&r);
            } else {
                // DRBD 9: after the local "<resource> role:..." line, any
                // further "role:" line is the peer's
                // ("<peer-hostname> role:Primary").
                peer_role = Some(parse_role(&r));
                has_peer = true;
            }
        }
        if let Some(d) = extract(trimmed, "disk:")
            && disk == DiskState::Unknown
        {
            disk = parse_disk_state(&d);
        }
        // DRBD 8.4: the peer line starts with the hostname (indented), for
        // example "  xcp-ng-twinstor-1 role:Primary". Count a peer only when
        // peer-disk is present too.
        if extract(trimmed, "peer-disk:").is_some() {
            has_peer = true;
        }
        if let Some(c) = extract(trimmed, "connection:") {
            connection = parse_connection_state(&c);
            explicit_connection = true;
        }
        // DRBD 8.4: "replication:SyncSource peer-disk:Inconsistent"
        // DRBD 9.x: "peer-disk:UpToDate"
        if let Some(d) = extract(trimmed, "peer-disk:") {
            peer_disk = Some(parse_disk_state(&d));
        }
        // DRBD 8.4: "cs:Connected" or "cs:SyncSource"
        if let Some(c) = extract(trimmed, "cs:") {
            connection = parse_connection_state(&c);
            explicit_connection = true;
            // cs: doubles as the replication state in 8.4 (SyncSource/SyncTarget).
            if let Some(r) = parse_replication(&c) {
                replication = Some(r);
            }
        }
        // I/O suspend reason on the resource line (DRBD 9). Only an explicit
        // user/script suspend is actionable; fencing/quorum suspends self-resume.
        // Whole token only: the DRBD 9 peer-device field `resync-suspended:`
        // (a paused resync) is not an I/O suspend.
        if let Some(s) = trimmed
            .split_whitespace()
            .find_map(|t| t.strip_prefix("suspended:"))
            .map(str::to_string)
        {
            // The value can be a comma-joined set ("user,fencing").
            suspended_user = s.split(',').any(|v| v == "user");
            suspended_fencing = s.split(',').any(|v| v == "fencing");
            suspended_any = s.split(',').any(|v| !v.is_empty() && v != "no");
        }
        // DRBD 9 resync line: "replication:SyncSource ... done:NN.NN"
        if let Some(r) = extract(trimmed, "replication:") {
            replication = parse_replication(&r);
        }
        if let Some(d) = extract(trimmed, "done:") {
            resync_done = d.parse().ok();
        }
        // DRBD 8.4: "ds:UpToDate/Inconsistent"
        if let Some(ds) = extract(trimmed, "ds:") {
            let parts: Vec<&str> = ds.split('/').collect();
            if !parts.is_empty() && disk == DiskState::Unknown {
                disk = parse_disk_state(parts[0]);
            }
            if parts.len() > 1 {
                peer_disk = Some(parse_disk_state(parts[1]));
            }
        }
        // DRBD 8.4: "ro:Primary/Primary"
        if let Some(ro) = extract(trimmed, "ro:") {
            let parts: Vec<&str> = ro.split('/').collect();
            if !parts.is_empty() {
                role = parse_role(parts[0]);
            }
            if parts.len() > 1 {
                peer_role = Some(parse_role(parts[1]));
            }
        }
    }

    // DRBD 8.4 does not print "connection:Connected". A peer (role or disk)
    // with no explicit connection state means connected. An explicit
    // StandAlone (DRBD 9 disconnected) is left as is: inferring Connected
    // there could mask a diverged peer.
    if has_peer && !explicit_connection && connection == ConnectionState::StandAlone {
        connection = ConnectionState::Connected;
    }

    Ok(DrbdStatus {
        role,
        peer_role,
        connection,
        disk,
        peer_disk,
        suspended_user,
        suspended_fencing,
        suspended_any,
        replication,
        resync_done,
    })
}

/// Split a dry-run command line into words the way a POSIX shell would for
/// the quoting drbdadm emits (single and double quotes, backslash escapes).
fn shell_words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = line.chars();
    let (mut single, mut double) = (false, false);
    while let Some(c) = chars.next() {
        match c {
            '\'' if !double => {
                single = !single;
                in_word = true;
            }
            '"' if !single => {
                double = !double;
                in_word = true;
            }
            '\\' if !single => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
                in_word = true;
            }
            c if c.is_whitespace() && !single && !double => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}

/// The `drbdsetup` subcommand of a dry-run command line, or "" for anything
/// else.
fn dry_run_kind(l: &str) -> &str {
    l.strip_prefix("drbdsetup ")
        .and_then(|r| r.split_whitespace().next())
        .unwrap_or("")
}

/// The commands that re-create a missing peer object, from a dry-run adjust
/// that proposes nothing else: `new-peer`, `new-path`, `peer-device-options`
/// (run in that order), with `connect` (left to the caller), `net-options`
/// and `resource-options` (re-applied live by the caller) tolerated. `None`
/// when there is no `new-peer` or anything else is proposed.
fn peer_recreate_commands<'a>(cmds: &[&'a str]) -> Option<Vec<&'a str>> {
    let kind = dry_run_kind;
    if !cmds.iter().any(|l| kind(l) == "new-peer") {
        return None;
    }
    let ok = [
        "new-peer",
        "new-path",
        "peer-device-options",
        "connect",
        "net-options",
        "resource-options",
    ];
    if !cmds.iter().all(|l| ok.contains(&kind(l))) {
        return None;
    }
    let mut out = Vec::new();
    for k in ["new-peer", "new-path", "peer-device-options"] {
        out.extend(cmds.iter().filter(|l| kind(l) == k).copied());
    }
    Some(out)
}

/// The commands a `drbdadm -d adjust` dry run would run (blank lines and
/// comments dropped).
fn dry_run_commands(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

/// Whether a DRBD debugfs connection `debug` file shows the sticky
/// `CONN_DISCARD_MY_DATA` flag. `None` when it has no `flags:` line.
fn debugfs_discard_flag(text: &str) -> Option<bool> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("flags:"))?;
    Some(
        line.split(|c: char| c == '|' || c.is_whitespace())
            .any(|t| t == "CONN_DISCARD_MY_DATA"),
    )
}

async fn run_drbdadm(args: &[&str]) -> Result<()> {
    debug!(args = ?args, "running drbdadm");
    // Bounded: every DRBD control operation (up, attach, connect,
    // disconnect, primary, secondary, force-primary) goes through here and
    // can run inline from the tick. drbdadm can block indefinitely on a
    // wedged DRBD netlink; 30 s allows a slow adjust while still bounding a
    // hang.
    crate::cmd::run_cmd_for("drbdadm", args, 30).await
}

fn parse_role(s: &str) -> Role {
    match s {
        "Primary" => Role::Primary,
        "Secondary" => Role::Secondary,
        _ => Role::Unknown,
    }
}

fn parse_connection_state(s: &str) -> ConnectionState {
    match s {
        "Connected" | "SyncSource" | "SyncTarget" => ConnectionState::Connected,
        "Connecting" | "WFConnection" | "WFReportParams" => ConnectionState::Connecting,
        "StandAlone" | "Unconnected" => ConnectionState::StandAlone,
        "Disconnecting" | "TearDown" => ConnectionState::Disconnecting,
        _ => ConnectionState::Unknown,
    }
}

fn parse_replication(s: &str) -> Option<Replication> {
    match s {
        "Established" => Some(Replication::Established),
        "SyncSource" => Some(Replication::SyncSource),
        "SyncTarget" => Some(Replication::SyncTarget),
        "WFBitMapS" | "WFBitMapT" => Some(Replication::WFBitMap),
        "StartingSyncS" => Some(Replication::StartingSyncS),
        // Connected, WFConnection and the like are connection states, not
        // replication states.
        "Connected" | "Connecting" | "WFConnection" | "WFReportParams" | "StandAlone"
        | "Unconnected" | "Disconnecting" | "TearDown" => None,
        // Any other replication state DRBD reports (Paused*, Ahead, Behind, ...).
        _ => Some(Replication::Other),
    }
}

fn parse_disk_state(s: &str) -> DiskState {
    match s {
        "UpToDate" => DiskState::UpToDate,
        // Consistent: a valid point-in-time copy that is not current (such as
        // a node that crashed or rebooted while the peer kept serving). Kept
        // apart from Unknown so the split-brain freshness gate can treat it as
        // known stale and never let it keep its data over an UpToDate peer.
        "Consistent" => DiskState::Consistent,
        "Inconsistent" => DiskState::Inconsistent,
        "Outdated" => DiskState::Outdated,
        "Diskless" => DiskState::Diskless,
        _ => DiskState::Unknown,
    }
}

/// The two local metadata flags the sole-survivor escalation reads from
/// `drbdadm show-gi`. `crashed_primary` is DRBD's "this node was a crashed
/// primary and has not seen its peer since". It proves this node was the last
/// writer among the states this node itself saw, not the last writer overall:
/// a peer that served alone after this node crashed and then lost its disk is
/// invisible to the flag. So the flag is defence in depth behind the peer's
/// own attestation, never proof by itself. `peer_outdated` means the peer's
/// disk was outdated or inconsistent (set by a successful fence; a crashed
/// Primary that did outdate its peer boots UpToDate, not Consistent, and never
/// reaches the escalation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GiFlags {
    pub crashed_primary: bool,
    pub peer_outdated: bool,
}

/// Read the local generation-identifier flags. `None` on any parse or command
/// failure; callers treat `None` as "no evidence", never as a green light.
pub async fn local_gi_flags(resource: &str) -> Option<GiFlags> {
    let res = format!("twinstor-{resource}");
    let text = crate::cmd::cmd_output_for("drbdadm", &["show-gi", &res], 15)
        .await
        .ok()?;
    parse_gi_flags(&text)
}

/// The four generation UUIDs of the `drbdadm show-gi` data line (current,
/// bitmap, two history), bit 0 masked as DRBD compares them.
pub fn parse_gi_uuids(text: &str) -> Option<[u64; 4]> {
    let line = text.lines().find(|l| parse_gi_flags(l).is_some())?;
    let mut out = [0u64; 4];
    for (slot, field) in out.iter_mut().zip(line.trim().split(':')) {
        *slot = u64::from_str_radix(field, 16).ok()? & !UUID_PRIMARY;
    }
    Some(out)
}

/// This node's generation UUIDs (`parse_gi_uuids`); `None` on any failure.
pub async fn local_gi_uuids(resource: &str) -> Option<[u64; 4]> {
    let res = format!("twinstor-{resource}");
    let text = crate::cmd::cmd_output_for("drbdadm", &["show-gi", &res], 15)
        .await
        .ok()?;
    parse_gi_uuids(&text)
}

/// The current generation UUID (bit 0 masked, as DRBD compares) from the
/// `drbdadm show-gi` data line, the same line `parse_gi_flags` reads.
pub fn parse_gi_current(text: &str) -> Option<u64> {
    let line = text.lines().find(|l| parse_gi_flags(l).is_some())?;
    u64::from_str_radix(line.trim().split(':').next()?, 16)
        .ok()
        .map(|u| u & !UUID_PRIMARY)
}

/// Parse the flag fields of a `drbdadm show-gi` data line. The line is four
/// 16-hex-digit UUIDs followed by (at least) 12 single-digit flags, all
/// colon-separated. Flag order per the DRBD 9 legend: 1 consistency,
/// 2 up-to-date, 3 currently-primary, 4 crashed-primary-unseen-peer,
/// 5 al-applied, 6 al-disabled, 7 lost-quorum-as-primary, 8 connected,
/// 9 peer-outdated, 10 fence-policy-used, 11 marking-out-of-sync,
/// 12 seen-attached. Anything that does not match this shape returns `None`.
fn parse_gi_flags(text: &str) -> Option<GiFlags> {
    for line in text.lines() {
        let fields: Vec<&str> = line.trim().split(':').collect();
        if fields.len() < 16 {
            continue;
        }
        let uuids_ok = fields[..4]
            .iter()
            .all(|f| f.len() == 16 && f.chars().all(|c| c.is_ascii_hexdigit()));
        let flags_ok = fields[4..16].iter().all(|f| *f == "0" || *f == "1");
        if !(uuids_ok && flags_ok) {
            continue;
        }
        return Some(GiFlags {
            crashed_primary: fields[7] == "1",
            peer_outdated: fields[12] == "1",
        });
    }
    None
}

/// What a node can prove locally about its own configured backing device.
/// Served to the peer over the backing beacon (see `peer_signal`). The peer's
/// sole-survivor escalation may force-promote automatically only on
/// `Destroyed`, the one state that proves no replica exists on this backing.
/// `Absent` (device node missing) does not prove that: the data may be intact
/// on an unassembled array or a disk that has not enumerated, so it maps to the
/// guided manual path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackingMeta {
    /// Local disk is attached (not Diskless): normal operation.
    Attached,
    /// Configured backing device node exists and is readable, but carries no
    /// valid DRBD metadata: there is provably no replica on it.
    Destroyed,
    /// Configured backing device node exists and carries valid DRBD metadata:
    /// the data exists but is not attached (attach failing or pending). The
    /// peer must never force-promote against this: the copy is real.
    Detached,
    /// Configured backing device node does not exist. The data may still exist
    /// (unassembled md array, disk not enumerated), so this is never proof of
    /// loss.
    Absent,
    /// Could not classify (probe error or timeout, unexpected drbdmeta output).
    Unknown,
}

/// Probe the local backing device's DRBD metadata. Call only while the local
/// disk is Diskless (an attached device belongs to the kernel; report
/// [`BackingMeta::Attached`] without probing).
pub async fn probe_backing_meta(backing: &std::path::Path, resource: &str) -> BackingMeta {
    if !backing.exists() {
        return BackingMeta::Absent;
    }
    let res = format!("twinstor-{resource}");
    // Two-step probe (drbd-utils 9.33):
    // 1. `get-gi` succeeding proves valid metadata exists (Detached: a real
    //    copy, never force against it). It is cheap and safe on a timer.
    // 2. A failing `get-gi` prints no diagnostic on a blank device (exit 255,
    //    empty stderr), so the failure is classified by running `dump-md`,
    //    whose "No valid meta data found" is the one reliable Destroyed
    //    signal. dump-md runs only after get-gi failed, when there is no
    //    metadata (and so no multi-megabyte bitmap) to dump, so its output
    //    stays small.
    // Anything unrecognised stays Unknown, which the peer's escalation treats
    // like Absent (no automatic action).
    let gi = crate::cmd::cmd_status_for("drbdadm", &["get-gi", &res], 15).await;
    match gi {
        Ok((true, _, _)) => BackingMeta::Detached,
        Ok((false, _, _)) => {
            let dump = crate::cmd::cmd_status_for("drbdadm", &["dump-md", &res], 15).await;
            match dump {
                // dump-md succeeding after get-gi failed is contradictory;
                // treat it as metadata present (the conservative reading).
                Ok((true, _, _)) => BackingMeta::Detached,
                Ok((false, stdout, stderr)) => classify_meta_probe_failure(&stdout, &stderr),
                Err(_) => BackingMeta::Unknown,
            }
        }
        Err(_) => BackingMeta::Unknown,
    }
}

fn classify_meta_probe_failure(stdout: &str, stderr: &str) -> BackingMeta {
    let all = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    if all.contains("no valid meta data") || all.contains("no valid meta-data") {
        BackingMeta::Destroyed
    } else if all.contains("open(") && all.contains("no such file or directory") {
        // drbdmeta's device-open failure reads
        // `open(<device>) failed: No such file or directory`. Requiring
        // `open(` keeps an ENOENT about something else (a missing drbdadm
        // config file, say) from passing as a missing device; that case must
        // stay Unknown so the peer's guidance does not point at the wrong
        // problem.
        BackingMeta::Absent
    } else {
        // Includes the "Device ... is configured!" and "is attached" refusals
        // and any unknown drbdmeta wording: never guess Destroyed.
        BackingMeta::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_controller_addresses_the_kernel_resource_not_the_config_name() {
        // twinstor.toml carries the short name; DRBD knows the resource as
        // `twinstor-<name>`. A status read of the short name answers "No such
        // resource", which once let the bring-up reconfigure multipathd under
        // a frozen copy.
        let cfg: crate::config::Config = toml::from_str(
            "[node]\nname = \"a\"\npeer = \"b\"\n[network]\nbond = \"bond0\"\n\
             peer_address = \"10.0.0.2\"\ndrbd_port = 7789\n[storage]\n\
             drbd_resource = \"data\"\nbacking_device = \"/dev/null\"\n\
             drbd_device = \"/dev/drbd0\"\n[iscsi]\n\
             target_iqn = \"iqn.2026-01.com.xcp-ng:twinstor-data\"\nlun_serial = \"x\"\n",
        )
        .unwrap();
        assert_eq!(DrbdController::new(&cfg).resource, "twinstor-data");
    }

    #[test]
    fn connect_int_is_read_from_the_show_dump() {
        let show = "resource twinstor-data {\n    connection {\n        net {\n            connect-int     \t2; # seconds\n            fencing         \tresource-and-stonith;\n        }\n    }\n}\n";
        assert_eq!(super::parse_connect_int(show), Some(2));
        assert_eq!(
            super::parse_connect_int("net {\n  fencing resource-only;\n}"),
            None
        );
        assert_eq!(super::parse_connect_int("connect-interval 3;"), None);
    }

    #[test]
    fn debugfs_discard_flag_reads_the_sticky_bit() {
        // Real DRBD 9.2.16 debugfs lines.
        assert_eq!(
            debugfs_discard_flag(
                "flags: 0x81804 : TWOPC_YES|RECONNECT|CONN_DISCARD_MY_DATA|CONN_HANDSHAKE_READY\n"
            ),
            Some(true)
        );
        assert_eq!(
            debugfs_discard_flag("flags: 0x80804 : TWOPC_YES|RECONNECT|CONN_HANDSHAKE_READY\n"),
            Some(false)
        );
        assert_eq!(
            debugfs_discard_flag("other: 1\nflags: 0x0000 :\n"),
            Some(false)
        );
        assert_eq!(debugfs_discard_flag("no flags here"), None);
        assert_eq!(
            debugfs_discard_flag("flags: 0x1 : NOT_CONN_DISCARD_MY_DATA_X"),
            Some(false)
        );
    }

    #[test]
    fn shell_words_handles_drbdadm_quoting() {
        assert_eq!(
            shell_words("drbdsetup new-peer r 1 --_name=b --shared-secret='a b' --x=\"c d\""),
            vec![
                "drbdsetup",
                "new-peer",
                "r",
                "1",
                "--_name=b",
                "--shared-secret=a b",
                "--x=c d"
            ]
        );
        assert_eq!(shell_words("  a   b "), vec!["a", "b"]);
    }

    #[test]
    fn peer_recreation_runs_only_the_connection_commands_without_connecting() {
        let peer = "drbdsetup new-peer twinstor-data 1 --_name=b --protocol=C";
        let path =
            "drbdsetup new-path twinstor-data 1 ipv4:198.51.100.1:7789 ipv4:198.51.100.2:7789";
        let pdo = "drbdsetup peer-device-options twinstor-data 1 0 --c-min-rate=250M";
        let conn = "drbdsetup connect twinstor-data 1";
        assert_eq!(
            peer_recreate_commands(&[conn, pdo, path, peer]),
            Some(vec![peer, path, pdo]),
            "ordered, and never the connect"
        );
        assert_eq!(
            peer_recreate_commands(&[
                peer,
                path,
                conn,
                "drbdsetup resource-options twinstor-data --on-no-data-accessible=io-error"
            ]),
            Some(vec![peer, path])
        );
        assert_eq!(
            peer_recreate_commands(&[path, conn]),
            None,
            "no missing peer"
        );
        assert_eq!(peer_recreate_commands(&[]), None);
        assert_eq!(
            peer_recreate_commands(&[peer, "drbdsetup attach 0 /dev/x /dev/x internal"]),
            None,
            "anything beyond the connection is not ours"
        );
    }

    #[test]
    fn dry_run_commands_drop_noise() {
        let t = "\n# comment\n  drbdsetup new-path twinstor-data 1 ipv4:198.51.100.1:7789 ipv4:198.51.100.2:7789\ndrbdsetup connect twinstor-data 1\n";
        assert_eq!(
            dry_run_commands(t),
            vec![
                "drbdsetup new-path twinstor-data 1 ipv4:198.51.100.1:7789 ipv4:198.51.100.2:7789",
                "drbdsetup connect twinstor-data 1",
            ]
        );
        assert!(dry_run_commands("").is_empty());
    }

    #[test]
    fn parse_drbd84_connected() {
        let text = "0: cs:SyncSource ro:Primary/Primary ds:UpToDate/Inconsistent C r-----\n\
                     ns:1594616 nr:0 dw:0 dr:1596720";
        let status = parse_drbdadm_text(text).unwrap();
        assert_eq!(status.role, Role::Primary);
        assert_eq!(status.connection, ConnectionState::Connected);
        assert_eq!(status.peer_role, Some(Role::Primary));
        assert_eq!(status.disk, DiskState::UpToDate);
        assert_eq!(status.peer_disk, Some(DiskState::Inconsistent));
    }

    #[test]
    fn parse_drbd9_text() {
        let text = "twinstor-data role:Primary\n  disk:UpToDate\n  \
                     xcp-ng-twinstor-1 role:Primary\n    \
                     replication:SyncSource peer-disk:Inconsistent done:1.52";
        let status = parse_drbdadm_text(text).unwrap();
        assert_eq!(status.role, Role::Primary);
        assert_eq!(status.disk, DiskState::UpToDate);
        // The peer line is "<hostname> role:Primary", with no "peer role:"
        // literal.
        assert_eq!(status.peer_role, Some(Role::Primary));
        assert_eq!(status.peer_disk, Some(DiskState::Inconsistent));
    }

    #[test]
    fn parse_drbd9_healthy_dual_primary() {
        // The shape of `drbdadm status` output (DRBD 9.2).
        let text = "twinstor-data role:Primary\n  disk:UpToDate open:yes\n  \
                     twinstor-2 role:Primary\n    peer-disk:UpToDate";
        let status = parse_drbdadm_text(text).unwrap();
        assert_eq!(status.role, Role::Primary);
        assert_eq!(status.peer_role, Some(Role::Primary));
        assert_eq!(status.connection, ConnectionState::Connected);
        assert_eq!(status.peer_disk, Some(DiskState::UpToDate));
    }

    #[test]
    fn parse_standalone() {
        let text = "twinstor-data role:Secondary\n  disk:UpToDate\n  \
                     xcp-ng-twinstor-1 connection:StandAlone";
        let status = parse_drbdadm_text(text).unwrap();
        assert_eq!(status.role, Role::Secondary);
        assert_eq!(status.connection, ConnectionState::StandAlone);
        assert_eq!(status.disk, DiskState::UpToDate);
    }

    #[test]
    fn parse_suspended_user() {
        // The fence-peer handler's leftover `drbdadm suspend-io`, as it renders
        // in `drbdadm status` (DRBD 9.2): suspended:user on the resource line.
        let text = "twinstor-data role:Primary suspended:user\n  \
                     disk:UpToDate open:yes blocked:upper\n  \
                     twinstor-2 role:Primary\n    peer-disk:UpToDate";
        let status = parse_drbdadm_text(text).unwrap();
        assert!(status.suspended_user);
        assert_eq!(status.connection, ConnectionState::Connected);
        assert_eq!(status.disk, DiskState::UpToDate);
        assert_eq!(status.peer_disk, Some(DiskState::UpToDate));
        assert_eq!(status.replication, None);
    }

    #[test]
    fn parse_suspended_set_variants() {
        // `suspended:` can be a comma-joined set; fencing must be seen both on
        // its own and combined, or a fencing freeze is invisible to the heals.
        let t = |v: &str| {
            parse_drbdadm_text(&format!(
                "twinstor-data role:Primary suspended:{v}\n  disk:UpToDate\n"
            ))
            .unwrap()
        };
        let s = t("fencing");
        assert!(s.suspended_fencing && !s.suspended_user);
        assert!(s.suspended_any);
        // no-data (on-no-data-accessible suspend-io) and quorum are neither
        // user nor fencing, but local I/O is frozen all the same.
        let s = t("no-data");
        assert!(s.suspended_any && !s.suspended_fencing && !s.suspended_user);
        let s = t("quorum");
        assert!(s.suspended_any);
        assert!(!t("no").suspended_any);
        // A paused resync on the peer-device line is not an I/O suspend.
        let s = parse_drbdadm_text(
            "twinstor-data role:Primary suspended:no\n  disk:UpToDate\n  peer role:Primary\n    replication:PausedSyncS peer-disk:Inconsistent resync-suspended:user\n",
        )
        .unwrap();
        assert!(!s.suspended_any && !s.suspended_user);
        let s = t("user,fencing");
        assert!(s.suspended_fencing && s.suspended_user);
        let s = t("user");
        assert!(!s.suspended_fencing && s.suspended_user);
    }

    #[test]
    fn parse_healthy_not_suspended_no_replication() {
        // Established link: drbdadm status omits replication: and done:, and
        // prints suspended:no.
        let text = "twinstor-data role:Primary suspended:no\n  \
                     disk:UpToDate open:yes\n  \
                     twinstor-2 role:Primary\n    peer-disk:UpToDate";
        let status = parse_drbdadm_text(text).unwrap();
        assert!(!status.suspended_user);
        assert_eq!(status.replication, None);
        assert_eq!(status.resync_done, None);
    }

    #[test]
    fn parse_mutual_sync_source_limbo() {
        // The dual-reboot wedge as seen from one node: SyncSource toward an
        // Inconsistent peer, done frozen, while local disk is UpToDate.
        let text = "twinstor-data role:Primary\n  disk:UpToDate open:yes\n  \
                     twinstor-1 role:Primary\n    \
                     replication:SyncSource peer-disk:Inconsistent done:0.00";
        let status = parse_drbdadm_text(text).unwrap();
        assert_eq!(status.role, Role::Primary);
        assert_eq!(status.disk, DiskState::UpToDate);
        assert_eq!(status.replication, Some(Replication::SyncSource));
        assert_eq!(status.peer_disk, Some(DiskState::Inconsistent));
        assert_eq!(status.resync_done, Some(0.0));
        assert_eq!(status.connection, ConnectionState::Connected);
    }

    #[test]
    fn parse_diskless() {
        let text = "twinstor-data role:Secondary\n  disk:Diskless client:no";
        let status = parse_drbdadm_text(text).unwrap();
        assert_eq!(status.disk, DiskState::Diskless);
    }

    #[test]
    fn all_disk_states() {
        assert_eq!(parse_disk_state("UpToDate"), DiskState::UpToDate);
        assert_eq!(parse_disk_state("Inconsistent"), DiskState::Inconsistent);
        assert_eq!(parse_disk_state("Outdated"), DiskState::Outdated);
        assert_eq!(parse_disk_state("Diskless"), DiskState::Diskless);
        assert_eq!(parse_disk_state("SomethingNew"), DiskState::Unknown);
    }

    #[test]
    fn empty_input_fails_closed() {
        // Garbage in must never panic and must land on the safe defaults:
        // no peer, StandAlone, Unknown role/disk. Every transition keys off
        // these, so an unparseable status must look like "nothing is healthy".
        let status = parse_drbdadm_text("").unwrap();
        assert_eq!(status.role, Role::Unknown);
        assert_eq!(status.connection, ConnectionState::StandAlone);
        assert_eq!(status.disk, DiskState::Unknown);
        assert_eq!(status.peer_role, None);
        assert_eq!(status.peer_disk, None);
    }

    #[test]
    fn truncated_input_fails_closed() {
        // Output cut off mid-line (drbdadm killed, say): the local role parses,
        // but with no peer data the result must show no redundancy, not a
        // stale peer.
        let status = parse_drbdadm_text("twinstor-data role:Primary\n  disk:UpTo").unwrap();
        assert_eq!(status.role, Role::Primary);
        assert_eq!(status.disk, DiskState::Unknown);
        assert_eq!(status.peer_disk, None);
        assert_eq!(status.connection, ConnectionState::StandAlone);
    }

    #[test]
    fn explicit_standalone_is_not_flipped_to_connected() {
        // DRBD 9 disconnected: the peer block carries a role and an explicit
        // connection:StandAlone. The has_peer inference must not override it;
        // reporting a diverged node as Connected is the most dangerous
        // misclassification the parser can make.
        let text = "twinstor-data role:Primary\n  disk:UpToDate\n  \
                     twinstor-2 connection:StandAlone role:Secondary";
        let status = parse_drbdadm_text(text).unwrap();
        assert_eq!(status.role, Role::Primary);
        assert_eq!(status.connection, ConnectionState::StandAlone);
    }

    #[test]
    fn drbd84_peer_disk_unknown_when_unreachable() {
        // DRBD 8.4 with the peer down prints only the local disk in ds: (no
        // '/'). peer_disk must stay None so callers treat redundancy as absent.
        let text = "0: cs:WFConnection ro:Primary/Unknown ds:UpToDate r-----";
        let status = parse_drbdadm_text(text).unwrap();
        assert_eq!(status.disk, DiskState::UpToDate);
        assert_eq!(status.peer_disk, None);
        assert_eq!(status.connection, ConnectionState::Connecting);
    }

    #[test]
    fn events2_paths_parse_arbitrated_pair() {
        // Output of drbdsetup 9.2.16 `events2 --now` for an arbitrated pair.
        let text = "\
exists resource name:twinstor-data role:Primary suspended:no\n\
exists connection name:twinstor-data peer-node-id:1 conn-name:twinstor-2 connection:Connected role:Primary\n\
exists path name:twinstor-data peer-node-id:1 conn-name:twinstor-2 local:ipv4:198.51.100.1:7789 peer:ipv4:198.51.100.2:7789 established:yes\n\
exists path name:twinstor-data peer-node-id:1 conn-name:twinstor-2 local:ipv4:192.0.2.102:7789 peer:ipv4:192.0.2.101:7789 established:no\n\
exists -\n";
        let paths = parse_events2_paths(text);
        assert_eq!(
            paths,
            vec![
                PathState {
                    peer: "198.51.100.2".into(),
                    established: true,
                    peer_node_id: Some(1),
                    local_addr: "ipv4:198.51.100.1:7789".into(),
                    peer_addr: "ipv4:198.51.100.2:7789".into(),
                },
                PathState {
                    peer: "192.0.2.101".into(),
                    established: false,
                    peer_node_id: Some(1),
                    local_addr: "ipv4:192.0.2.102:7789".into(),
                    peer_addr: "ipv4:192.0.2.101:7789".into(),
                },
            ]
        );
    }

    #[test]
    fn events2_paths_none_established_and_fate_shared() {
        // Mid-reconnect both paths can be established:no; fate-shared (one
        // implicit path) emits one line. Non-path lines are ignored.
        let text = "\
exists connection name:twinstor-data peer-node-id:1 conn-name:twinstor-2 connection:Connecting role:Unknown\n\
exists path name:twinstor-data peer-node-id:1 conn-name:twinstor-2 local:ipv4:192.0.2.102:7789 peer:ipv4:192.0.2.101:7789 established:no\n";
        let paths = parse_events2_paths(text);
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].peer, "192.0.2.101");
        assert!(!paths[0].established);
        assert_eq!(paths[0].peer_node_id, Some(1));
        assert!(parse_events2_paths("exists resource name:x role:Primary\n").is_empty());
    }

    #[test]
    fn events2_peer_node_id_reads_connection_line_even_standalone() {
        // A .res with no explicit node-id: DRBD gave the lower-hostname node
        // id 1 and the peer id 0, the opposite of hostname order. The
        // connection line reports peer-node-id:0 even while StandAlone, when
        // there are no path lines to read it from.
        let standalone = "\
exists resource name:twinstor-data role:Secondary\n\
exists connection name:twinstor-data peer-node-id:0 conn-name:node-b.example.com connection:StandAlone role:Unknown\n";
        assert_eq!(parse_events2_peer_node_id(standalone), Some(0));
        // Connected pair: peer is node-id 1.
        let connected = "\
exists connection name:twinstor-data peer-node-id:1 conn-name:twinstor-2 connection:Connected role:Primary\n\
exists path name:twinstor-data peer-node-id:1 conn-name:twinstor-2 local:ipv4:198.51.100.1:7789 peer:ipv4:198.51.100.2:7789 established:yes\n";
        assert_eq!(parse_events2_peer_node_id(connected), Some(1));
        // No connection object (unconfigured): None.
        assert_eq!(
            parse_events2_peer_node_id("exists resource name:x role:Primary\n"),
            None
        );
    }

    // A real `drbd_sync_handshake` block (DRBD 9.2). twinstor-2's current
    // (816..E4BC) is twinstor-1's bitmap-base, so node 1 is a strict
    // descendant of node 2 (clean ahead/behind).
    const HANDSHAKE_LOG: &str = "\
[   17.947758] drbd twinstor-data twinstor-2: Handshake to peer 1 successful: Agreed network protocol version 123\n\
[   18.019412] drbd twinstor-data/0 drbd0 twinstor-2: drbd_sync_handshake:\n\
[   18.019415] drbd twinstor-data/0 drbd0 twinstor-2: self 816592755DBCE4BC:0000000000000000:7698A626802BBEBA:1D1846F49D963244 bits:79872 flags:22\n\
[   18.019417] drbd twinstor-data/0 drbd0 twinstor-2: peer 1B8F6CEBED0D772D:816592755DBCE4BC:4492EB8F62D2D574:08FD5D24C8885D78 bits:44033 flags:1022\n";

    #[test]
    fn handshake_block_count_and_lineage_class() {
        use super::{LineageRead, handshake_block_count, lineage_class};
        assert_eq!(handshake_block_count(HANDSHAKE_LOG, "twinstor-data"), 1);
        assert_eq!(handshake_block_count(HANDSHAKE_LOG, "other-res"), 0);
        // A trailing header with no records: a second (incomplete) block.
        let partial = format!(
            "{HANDSHAKE_LOG}[19.0] drbd twinstor-data/0 drbd0 twinstor-2: drbd_sync_handshake:\n"
        );
        assert_eq!(handshake_block_count(&partial, "twinstor-data"), 2);
        assert!(parse_handshake_gen(&partial, "twinstor-data").is_none());
        // The class the resolver logs for each shape.
        let pair = parse_handshake_gen(HANDSHAKE_LOG, "twinstor-data");
        assert_eq!(
            lineage_class(&Ok(LineageRead { pair, blocks: 1 })),
            "present"
        );
        assert_eq!(
            lineage_class(&Ok(LineageRead {
                pair: None,
                blocks: 2
            })),
            "incomplete"
        );
        assert_eq!(
            lineage_class(&Ok(LineageRead {
                pair: None,
                blocks: 0
            })),
            "absent"
        );
        assert_eq!(
            lineage_class(&Err(anyhow::anyhow!("dmesg: timed out"))),
            "collect_failed"
        );
    }

    #[test]
    fn handshake_gen_parses_self_and_peer() {
        let hs = parse_handshake_gen(HANDSHAKE_LOG, "twinstor-data").expect("a pair");
        assert_eq!(hs.local.current, 0x816592755DBCE4BC);
        assert_eq!(hs.local.bitmap, 0);
        assert_eq!(hs.local.history, [0x7698A626802BBEBA, 0x1D1846F49D963244]);
        assert_eq!(hs.local.bits, 79872);
        assert_eq!(hs.peer.current, 0x1B8F6CEBED0D772D);
        assert_eq!(hs.peer.bitmap, 0x816592755DBCE4BC);
        assert_eq!(hs.peer.bits, 44033);
        // The peer descends from the local current (the local current is its
        // bitmap-base), so the peer is ahead.
        assert!(hs.peer.descends_from(hs.local.current));
        assert!(!hs.local.descends_from(hs.peer.current));
        // Flags are hex: 0x22 and 0x1022 both carry the crashed-primary bit.
        assert_eq!(hs.local.flags, 0x22);
        assert_eq!(hs.peer.flags, 0x1022);
        assert!(hs.local.crashed_primary() && hs.peer.crashed_primary());
    }

    #[test]
    fn gen_line_flags_are_hex_and_optional() {
        let line = |flags: &str| format!("self 100:0:0:0 bits:1266688{flags}");
        // Values seen in real handshakes: 20, 120, 1020 and 1120 clean; 22 and
        // 1022 after a crash while Primary (1237 activity-log extents of 1024
        // bits each).
        for (raw, crashed) in [
            ("20", false),
            ("120", false),
            ("1020", false),
            ("1120", false),
            ("22", true),
            ("1022", true),
        ] {
            let (_, g) = parse_gen_line(&line(&format!(" flags:{raw}"))).expect("parses");
            assert_eq!(g.flags, u64::from_str_radix(raw, 16).unwrap());
            assert_eq!(g.crashed_primary(), crashed, "flags:{raw}");
            assert_eq!(g.bits, 1266688);
        }
        // Absent or malformed flags never reject the line: no flags assumed.
        for tail in ["", " flags:", " flags:zz"] {
            let (_, g) = parse_gen_line(&line(tail)).expect("UUIDs and bits still parse");
            assert_eq!(g.flags, 0);
            assert!(!g.crashed_primary());
        }
    }

    #[test]
    fn handshake_gen_takes_the_latest_pair_for_the_resource() {
        // An older pair, then a newer one; lines for a different resource must
        // not leak in. The newest complete pair wins.
        let log = "\
[9.9] drbd twinstor-data/0 drbd0 twinstor-2: drbd_sync_handshake:\n\
[10.0] drbd twinstor-data/0 drbd0 twinstor-2: self AAAA000000000001:0:0:0 bits:1 flags:0\n\
[10.1] drbd twinstor-data/0 drbd0 twinstor-2: peer BBBB000000000002:0:0:0 bits:2 flags:0\n\
[20.0] drbd other-res/0 drbd9 other: self DEAD000000000009:0:0:0 bits:9 flags:0\n\
[20.1] drbd other-res/0 drbd9 other: peer BEEF00000000000A:0:0:0 bits:9 flags:0\n\
[29.9] drbd twinstor-data/0 drbd0 twinstor-2: drbd_sync_handshake:\n\
[30.0] drbd twinstor-data/0 drbd0 twinstor-2: self CCCC000000000003:0:0:0 bits:3 flags:0\n\
[30.1] drbd twinstor-data/0 drbd0 twinstor-2: peer DDDD000000000004:0:0:0 bits:4 flags:0\n";
        let hs = parse_handshake_gen(log, "twinstor-data").expect("a pair");
        assert_eq!(hs.local.current, 0xCCCC000000000003);
        assert_eq!(hs.peer.current, 0xDDDD000000000004);
    }

    #[test]
    fn handshake_gen_none_without_a_complete_pair() {
        assert!(parse_handshake_gen("no drbd here\n", "twinstor-data").is_none());
        // A self line with no following peer line is not a usable pair.
        let only_self = "[1.0] drbd twinstor-data/0 drbd0 twinstor-2: self AAAA000000000001:0:0:0 bits:1 flags:0\n";
        assert!(parse_handshake_gen(only_self, "twinstor-data").is_none());
    }

    #[test]
    fn descends_from_ignores_zero_and_matches_history() {
        let g = GenId {
            current: 5,
            bitmap: 0,
            history: [7, 9],
            bits: 0,
            flags: 0,
        };
        assert!(g.descends_from(7));
        assert!(g.descends_from(9));
        assert!(!g.descends_from(5));
        // A zero UUID (unset slot) must never count as a match.
        assert!(!g.descends_from(0));
        let z = GenId {
            current: 5,
            bitmap: 0,
            history: [0, 0],
            bits: 0,
            flags: 0,
        };
        assert!(!z.descends_from(0));
    }

    #[test]
    fn generation_compare_ignores_the_primary_bit() {
        // From a real handshake: the peer's current ...4074 is this node's
        // bitmap-base ...4075 with the Primary bit set, so the same generation
        // (DRBD resolved it bitmap-self, not split-brain).
        let g = GenId {
            current: 0x9A3F_11C0_77E2_5D10,
            bitmap: 0x5E21_C8B4_06A1_4075,
            history: [0x2B7D_90E3_14C8_A6F2, 0],
            bits: 31,
            flags: 0x120,
        };
        assert!(g.descends_from(0x5E21_C8B4_06A1_4074));
        assert!(g.descends_from(0x2B7D_90E3_14C8_A6F3));
        assert!(same_generation(0x10, 0x11));
        assert!(!same_generation(0x10, 0x12));
        // Masking must not turn an unset slot into a match.
        assert!(!same_generation(0, 1));
        assert!(!g.descends_from(1));
    }

    #[test]
    fn handshake_gen_rejects_incomplete_latest_attempt() {
        for tail in [
            "drbd twinstor-data/0 drbd0 twinstor-2: drbd_sync_handshake:\n",
            "drbd twinstor-data/0 drbd0 twinstor-2: self 100:0:0:0 bits:1 flags:0\n",
            "drbd twinstor-data/0 drbd0 twinstor-2: self truncated\n",
        ] {
            let log = format!(
                "{HANDSHAKE_LOG}drbd twinstor-data/0 drbd0 twinstor-2: drbd_sync_handshake:\n{tail}"
            );
            assert!(
                parse_handshake_gen(&log, "twinstor-data").is_none(),
                "{tail}"
            );
        }
    }

    #[test]
    fn handshake_gen_never_pairs_across_attempt_headers() {
        let log = "drbd twinstor-data/0 drbd0 twinstor-2: self 100:0:0:0 bits:1 flags:0\n\
                   drbd twinstor-data/0 drbd0 twinstor-2: drbd_sync_handshake:\n\
                   drbd twinstor-data/0 drbd0 twinstor-2: peer 200:0:0:0 bits:2 flags:0\n";
        assert!(parse_handshake_gen(log, "twinstor-data").is_none());
    }

    #[test]
    fn handshake_gen_rejects_invalid_dirty_counts_on_either_side() {
        for count in ["", "bits:garbage", "bits:18446744073709551616"] {
            for old_count in ["bits:79872", "bits:44033"] {
                let invalid = HANDSHAKE_LOG.replace(old_count, count);
                // A malformed latest attempt must not resurrect a previous valid one.
                let log = format!("{HANDSHAKE_LOG}{invalid}");
                assert!(parse_handshake_gen(&log, "twinstor-data").is_none());
            }
        }
    }

    #[test]
    fn handshake_gen_ignores_non_handshake_uuid_dumps() {
        // receive_state and bitmap-correction paths also emit these UUID lines.
        let diagnostics = "drbd twinstor-data/0 drbd0 twinstor-2: was SyncSource, missed the resync finished event, corrected myself:\n\
                           drbd twinstor-data/0 drbd0 twinstor-2: self 100:0:0:0 bits:1 flags:0\n\
                           drbd twinstor-data/0 drbd0 twinstor-2: my exposed UUID: 0000000000000000\n\
                           drbd twinstor-data/0 drbd0 twinstor-2: peer 200:0:0:0 bits:1266688 flags:0\n";
        assert!(parse_handshake_gen(diagnostics, "twinstor-data").is_none());
        let expected = parse_handshake_gen(HANDSHAKE_LOG, "twinstor-data");
        assert_eq!(
            parse_handshake_gen(&format!("{HANDSHAKE_LOG}{diagnostics}"), "twinstor-data"),
            expected
        );
        // Ring buffer beginning with an orphan peer must not create evidence.
        let orphan = "drbd twinstor-data/0 drbd0 twinstor-2: peer 200:0:0:0 bits:1 flags:0\n";
        assert!(parse_handshake_gen(orphan, "twinstor-data").is_none());
        assert_eq!(
            parse_handshake_gen(&format!("{HANDSHAKE_LOG}{orphan}"), "twinstor-data"),
            expected
        );
    }

    #[test]
    fn handshake_gen_requires_ordered_records_in_one_context() {
        let header = "drbd twinstor-data/0 drbd0 twinstor-2: drbd_sync_handshake:\n";
        let local = "drbd twinstor-data/0 drbd0 twinstor-2: self 100:0:0:0 bits:1 flags:0\n";
        let peer = "drbd twinstor-data/0 drbd0 twinstor-2: peer 200:0:0:0 bits:2 flags:0\n";
        for tail in [
            format!("{peer}{local}{peer}"),
            format!("{local}{local}{peer}"),
            format!(
                "{local}drbd twinstor-data/0 drbd0 twinstor-2: Lost last syncUUID packet, corrected:\n{peer}"
            ),
            format!("{local}{}", peer.replace("twinstor-2:", "other-peer:")),
        ] {
            assert!(
                parse_handshake_gen(&format!("{header}{tail}"), "twinstor-data").is_none(),
                "{tail}"
            );
        }
        // Interleaved unrelated kernel/resource messages do not break the window.
        let other = "[9.0] unrelated kernel message\ndrbd other/0 drbd9 other: peer 300:0:0:0 bits:3 flags:0\n";
        assert!(
            parse_handshake_gen(
                &format!("{header}{other}{local}{other}{peer}"),
                "twinstor-data"
            )
            .is_some()
        );
    }

    #[test]
    fn handshake_gen_matches_resource_and_volume_exactly() {
        for resource in ["other-twinstor-data", "twinstor-data-backup"] {
            let log = HANDSHAKE_LOG.replace("twinstor-data", resource);
            assert!(parse_handshake_gen(&log, "twinstor-data").is_none());
        }
        let log = HANDSHAKE_LOG.replace("twinstor-data/0", "twinstor-data/1");
        assert!(parse_handshake_gen(&log, "twinstor-data").is_none());
    }

    #[test]
    fn gi_uuids_are_read_with_bit_zero_masked() {
        let u = parse_gi_uuids(SHOW_GI_CRASHED_PRIMARY).unwrap();
        assert_eq!(u[0], 0x17F5075CE30B4AEA);
        assert_eq!(u[1], 0xA0AE9A52B2646D6E);
        assert_eq!(u[3], 0x76BC1F306EEECBE2);
        assert!(parse_gi_uuids("garbage").is_none());
    }

    // Real `show-gi` output of a crashed Primary whose peer was never
    // outdated: crashed-primary set, peer-outdated clear, the metadata shape
    // the sole-survivor escalation keys on.
    const SHOW_GI_CRASHED_PRIMARY: &str = "\n\
       +--<  Current data generation UUID  >-\n\
       |               +--<  Bitmap's base data generation UUID  >-\n\
       V               V\n\
17F5075CE30B4AEA:A0AE9A52B2646D6F:868851C4E8CBB4BC:76BC1F306EEECBE2:1:1:0:1:0:0:0:1:0:1:0:1\n\
                                                                    ^ ^ ^\n";

    #[test]
    fn gi_flags_parse_crashed_primary_bundle_output() {
        let f = parse_gi_flags(SHOW_GI_CRASHED_PRIMARY).expect("must parse");
        assert!(f.crashed_primary, "the field node was a crashed primary");
        assert!(!f.peer_outdated, "fence exit 1 never outdated the peer");
    }

    #[test]
    fn gi_flags_peer_outdated_variant() {
        // Same line with flag 9 (peer-outdated) set: the healthy degraded-boot
        // shape, where fence exit 4 recorded the outdate.
        let text = "17F5075CE30B4AEA:A0AE9A52B2646D6F:868851C4E8CBB4BC:76BC1F306EEECBE2:1:1:0:1:0:0:0:1:1:1:0:1\n";
        let f = parse_gi_flags(text).expect("must parse");
        assert!(f.peer_outdated);
    }

    #[test]
    fn gi_flags_fail_closed_on_garbage() {
        // Legend and arrow lines, truncated flag sets, non-hex UUIDs: all
        // yield None (callers treat None as no evidence and refuse the
        // escalation), never an invented flag reading.
        assert!(parse_gi_flags("").is_none());
        assert_eq!(
            parse_gi_current(
                "17F5075CE30B4AEB:A0AE9A52B2646D6F:868851C4E8CBB4BC:76BC1F306EEECBE2:1:1:0:1:0:0:0:1:0:1:0:1\n"
            ),
            Some(0x17F5_075C_E30B_4AEA),
            "the current generation, Primary bit masked"
        );
        assert_eq!(
            parse_gi_current("       +--<  Current data generation UUID  >-\n"),
            None
        );
        assert!(parse_gi_flags("       +--<  Current data generation UUID  >-\n").is_none());
        assert!(
            parse_gi_flags(
                "17F5075CE30B4AEA:A0AE9A52B2646D6F:868851C4E8CBB4BC:76BC1F306EEECBE2:1:1:0\n"
            )
            .is_none()
        );
        assert!(parse_gi_flags("XYZ5075CE30B4AEA:A0AE9A52B2646D6F:868851C4E8CBB4BC:76BC1F306EEECBE2:1:1:0:1:0:0:0:1:0:1:0:1\n").is_none());
        assert!(parse_gi_flags("17F5075CE30B4AEA:A0AE9A52B2646D6F:868851C4E8CBB4BC:76BC1F306EEECBE2:1:1:0:2:0:0:0:1:0:1:0:1\n").is_none());
    }

    #[test]
    fn meta_probe_failure_classification() {
        // Real drbdmeta wordings (exit 20 with the device gone, and the
        // no-metadata refusal). Anything else, including the "configured!"
        // refusal on a device the kernel holds, must be Unknown, never
        // Destroyed.
        assert_eq!(
            classify_meta_probe_failure(
                "",
                "open(/dev/disk/by-id/md-uuid-5d3b948e) failed: No such file or directory\n"
            ),
            BackingMeta::Absent
        );
        assert_eq!(
            classify_meta_probe_failure(
                "",
                "Command 'drbdmeta 0 v09 /dev/x internal dump-md' terminated\nNo valid meta data found\n"
            ),
            BackingMeta::Destroyed
        );
        assert_eq!(
            classify_meta_probe_failure("", "Device '0' is configured!\n"),
            BackingMeta::Unknown
        );
        // An ENOENT not from the device open (drbdadm missing its config
        // file, say) stays Unknown and never passes as a missing device.
        assert_eq!(
            classify_meta_probe_failure("", "/etc/drbd.conf: No such file or directory\n"),
            BackingMeta::Unknown
        );
        assert_eq!(classify_meta_probe_failure("", ""), BackingMeta::Unknown);
        // drbd-utils 9.33 wordings: a detached loop device reads "is only 0
        // bytes. That's not enough.", a present but empty device whose data
        // may be elsewhere, so Unknown (manual path); dump-md's blank-device
        // failure is the Destroyed signal.
        assert_eq!(
            classify_meta_probe_failure(
                "",
                "/dev/loop7 is only 0 bytes. That's not enough.\n\
                 Command 'drbdmeta 9 v09 /dev/loop7 internal --node-id=0 get-gi' terminated with exit code 10\n"
            ),
            BackingMeta::Unknown
        );
        assert_eq!(
            classify_meta_probe_failure(
                "No valid meta data found\n",
                "Command 'drbdmeta 9 v09 /dev/loop7 internal dump-md' terminated with exit code 255\n"
            ),
            BackingMeta::Destroyed
        );
    }

    use super::resync_skip_fixtures::*;

    /// The raw `dmesg` form of a syslog capture: everything before the
    /// kernel timestamp dropped.
    fn raw_dmesg(syslog: &str) -> String {
        syslog
            .lines()
            .map(|l| l.split_once("kernel: ").map_or(l, |(_, raw)| raw))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_resync_dropped_by_a_reconnect_reads_as_skipped() {
        let scan = scan_resync_skip(RESET_RETURNER, "twinstor-data");
        assert!(scan.owed_open);
        assert!(scan.skipped(DiskState::UpToDate));
        assert_eq!(scan.self_bits, Some(145408));
        assert_eq!(scan.peer_bits, Some(7));
        assert_eq!(scan.no_sync_count(), 1);
        assert_eq!(scan.cleared_bm_count(), 1);
        // The decision and the handshake that made it.
        assert_eq!(scan.owed_evidence.len(), 4, "{:?}", scan.owed_evidence);
        assert!(scan.owed_evidence[0].contains(": self 50290AED3853EBFE:"));
        assert!(scan.owed_evidence[1].contains(": peer 50290AED3853EBFE:"));
        assert!(
            scan.owed_evidence[2]
                .ends_with("uuid_compare()=target-if-both-failed by rule=lost-quorum")
        );
        assert!(scan.owed_evidence[3].ends_with("repl( Off -> WFBitMapT ) [remote]"));
        let line = scan.evidence_line();
        assert!(line.contains("WFBitMapT") && line.contains("no-sync by rule=reconnected"));
        assert!(!line.contains('\n'));
    }

    #[test]
    fn an_owed_resync_on_a_copy_not_uptodate_is_no_skip() {
        let scan = scan_resync_skip(RESET_RETURNER, "twinstor-data");
        for disk in [
            DiskState::Outdated,
            DiskState::Consistent,
            DiskState::Inconsistent,
            DiskState::Diskless,
            DiskState::Unknown,
        ] {
            assert!(!scan.skipped(disk), "{disk:?}");
        }
        // Read before the skip: the resync is owed and DRBD still calls the
        // copy Outdated, which is a resync in progress, not a skip.
        let before: Vec<&str> = RESET_RETURNER
            .lines()
            .take_while(|l| !l.contains("no-sync"))
            .collect();
        let scan = scan_resync_skip(&before.join("\n"), "twinstor-data");
        assert!(scan.owed_open && scan.skip_evidence.is_empty());
        assert!(!scan.skipped(DiskState::Outdated));
    }

    #[test]
    fn the_flap_capture_reads_as_skipped() {
        let scan = scan_resync_skip(FLAP_RETURNER, "twinstor-data");
        assert!(scan.skipped(DiskState::UpToDate), "{scan:?}");
        assert_eq!(scan.self_bits, Some(140288));
        assert_eq!(scan.no_sync_count(), 1);
        assert_eq!(scan.cleared_bm_count(), 1);
    }

    #[test]
    fn a_resync_that_started_closes_the_debt_whatever_follows() {
        // The second WFBitMapT finds the disk Inconsistent already: DRBD can
        // only leave that state through a resync, so it opens nothing, and
        // the no-sync before it is no evidence.
        let scan = scan_resync_skip(BROKEN_RESYNC_RETURNER, "twinstor-data");
        assert!(!scan.owed_open, "{scan:?}");
        assert!(!scan.skipped(DiskState::UpToDate));
        assert!(scan.owed_evidence.is_empty() && scan.skip_evidence.is_empty());
    }

    #[test]
    fn a_real_resync_reads_clean() {
        for log in [SURVIVOR_REAL_RESYNC, FS_RETURN] {
            let scan = scan_resync_skip(log, "twinstor-data");
            assert!(
                !scan.owed_open && !scan.skipped(DiskState::UpToDate),
                "{scan:?}"
            );
        }
    }

    #[test]
    fn the_resync_source_side_owes_nothing() {
        let scan = scan_resync_skip(RESYNC_SOURCE_SIDE, "twinstor-data");
        assert!(
            !scan.owed_open && !scan.skipped(DiskState::UpToDate),
            "{scan:?}"
        );
        assert!(
            scan.skip_evidence.is_empty(),
            "no-sync while nothing is owed"
        );
        assert_eq!((scan.self_bits, scan.peer_bits), (Some(2), Some(2)));
    }

    #[test]
    fn raw_and_syslog_prefixes_read_alike() {
        for log in [RESET_RETURNER, SURVIVOR_REAL_RESYNC, FS_RETURN] {
            let raw = raw_dmesg(log);
            assert!(
                raw.lines()
                    .filter(|l| !l.is_empty())
                    .all(|l| l.starts_with('[')),
                "{raw}"
            );
            assert_eq!(
                scan_resync_skip(&raw, "twinstor-data"),
                scan_resync_skip(log, "twinstor-data")
            );
        }
        assert!(
            scan_resync_skip(&raw_dmesg(RESET_RETURNER), "twinstor-data")
                .skipped(DiskState::UpToDate)
        );
    }

    #[test]
    fn other_resources_and_volumes_are_ignored() {
        let clean = SkipScan::default();
        assert_eq!(scan_resync_skip(RESET_RETURNER, "twinstor-other"), clean);
        assert_eq!(scan_resync_skip(RESET_RETURNER, "twinstor-dat"), clean);
        let volume_1 = RESET_RETURNER.replace("twinstor-data/0", "twinstor-data/1");
        assert_eq!(scan_resync_skip(&volume_1, "twinstor-data"), clean);
        // A skip on another volume does not leak into volume 0's real resync.
        let mixed = format!("{volume_1}\n{SURVIVOR_REAL_RESYNC}");
        assert!(!scan_resync_skip(&mixed, "twinstor-data").owed_open);
    }

    #[test]
    fn starting_sync_as_target_opens_the_debt_too() {
        // The record of the capture with the replication state DRBD enters
        // first on an invalidate.
        let log =
            RESET_RETURNER.replace("repl( Off -> WFBitMapT )", "repl( Off -> StartingSyncT )");
        assert!(scan_resync_skip(&log, "twinstor-data").skipped(DiskState::UpToDate));
        // The source side does not.
        let log =
            RESET_RETURNER.replace("repl( Off -> WFBitMapT )", "repl( Off -> StartingSyncS )");
        assert!(!scan_resync_skip(&log, "twinstor-data").owed_open);
        // A transition out of WFBitMapT is not one into it.
        assert!(state_change("repl( WFBitMapT -> Off )", "repl(") == Some(("WFBitMapT", "Off")));
        assert!(
            state_change(
                "pdsk( Outdated -> Inconsistent ) repl( WFBitMapS -> SyncSource )",
                "disk("
            )
            .is_none()
        );
    }

    #[test]
    fn a_resync_resumed_on_a_disk_already_inconsistent_reads_clean() {
        // Before the final transition the debt reads open: nothing in the
        // buffer says the disk was Inconsistent when WFBitMapT came.
        let cut: Vec<&str> = WRAPPED_RESUMED_RESYNC
            .lines()
            .take_while(|l| !l.contains("Inconsistent -> UpToDate"))
            .collect();
        assert!(scan_resync_skip(&cut.join("\n"), "twinstor-data").owed_open);
        // The transition out of Inconsistent closes it.
        let scan = scan_resync_skip(WRAPPED_RESUMED_RESYNC, "twinstor-data");
        assert!(
            !scan.owed_open && !scan.skipped(DiskState::UpToDate),
            "{scan:?}"
        );
    }

    #[test]
    fn a_forced_copy_owes_nothing() {
        // The returner's debt is open (bitmap exchange broken), then the copy
        // is forced. The force line is spliced from another capture: no
        // capture holds a force over an open debt.
        let open: Vec<&str> = RESET_RETURNER
            .lines()
            .take_while(|l| !l.contains("no-sync"))
            .collect();
        let open = open.join("\n");
        assert!(scan_resync_skip(&open, "twinstor-data").owed_open);
        let forced = format!("{open}\n{FORCE_LINE}\n");
        let scan = scan_resync_skip(&forced, "twinstor-data");
        assert!(!scan.owed_open && scan.owed_evidence.is_empty(), "{scan:?}");
        // Another resource's force does not count.
        let other = format!(
            "{open}\n{}\n",
            FORCE_LINE.replace("twinstor-data:", "twinstor-other:")
        );
        assert!(scan_resync_skip(&other, "twinstor-data").owed_open);
    }

    #[test]
    fn a_rebuild_left_by_a_force_reads_forced() {
        // Lines as the arbitrated rig logged a lone force of an Inconsistent
        // copy (2026-07-23): the disk transition, then the force line.
        let t = "[Thu Jul 23 11:19:23 2026] drbd twinstor-data";
        let into = format!("{t}/0 drbd0: disk( UpToDate -> Inconsistent ) [invalidate]");
        let finished = format!("{t}/0 drbd0: disk( Inconsistent -> UpToDate ) [resync-finished]");
        let forced_up = format!("{t}/0 drbd0: disk( Inconsistent -> UpToDate ) [primary]");
        let force = format!("{t}: Forced to consider local data as UpToDate!");
        let scan = |lines: &[&str]| scan_resync_skip(&lines.join("\n"), "twinstor-data");
        assert!(scan(&[&into, &forced_up, &force]).forced_out_of_inconsistent);
        assert!(!scan(&[&into, &finished]).forced_out_of_inconsistent);
        // Rebuilt, then outdated and forced: the rebuild was not forced.
        let outdated = format!("{t}/0 drbd0: disk( UpToDate -> Outdated ) [disconnected]");
        let forced_outdated = format!("{t}/0 drbd0: disk( Outdated -> UpToDate ) [primary]");
        let s = scan(&[&into, &finished, &outdated, &forced_outdated, &force]);
        assert!(!s.forced_out_of_inconsistent, "{s:?}");
        // A later rebuild starts over.
        assert!(!scan(&[&into, &forced_up, &force, &into]).forced_out_of_inconsistent);
        // Another resource's force does not count.
        let other = force.replace("twinstor-data:", "twinstor-other:");
        assert!(!scan(&[&into, &forced_up, &other]).forced_out_of_inconsistent);
    }

    #[test]
    fn a_copy_a_later_handshake_made_the_source_owes_nothing() {
        // Before it became the source the debt reads open.
        let cut: Vec<&str> = LOSER_TURNED_SOURCE
            .lines()
            .take_while(|l| !l.contains("WFBitMapS"))
            .collect();
        assert!(scan_resync_skip(&cut.join("\n"), "twinstor-data").owed_open);
        let scan = scan_resync_skip(LOSER_TURNED_SOURCE, "twinstor-data");
        assert!(
            !scan.owed_open && !scan.skipped(DiskState::UpToDate),
            "{scan:?}"
        );
    }

    #[test]
    fn a_skip_stays_owed_through_a_later_source_phase() {
        // The whole boot: after the skip this copy became the source over
        // the survivor's bits, which are not the regions the skip cleared.
        let scan = scan_resync_skip(RESET_RETURNER_WHOLE_BOOT, "twinstor-data");
        assert!(RESET_RETURNER_WHOLE_BOOT.contains("repl( WFBitMapS -> SyncSource )"));
        assert!(scan.owed_open, "{scan:?}");
        assert!(scan.skipped(DiskState::UpToDate));
        assert!(scan.no_sync_count() >= 1);
    }

    #[test]
    fn an_invalidate_whose_bitmap_a_reconnect_cleared_is_marked() {
        // StartingSyncT (the invalidate) then a reconnect that clears the
        // bitmap before any Inconsistent: the full bitmap is gone. The
        // StartingSyncT record is the capture's WFBitMapT record with the
        // state an invalidate enters (no capture holds one).
        let cleared =
            RESET_RETURNER.replace("repl( Off -> WFBitMapT )", "repl( Off -> StartingSyncT )");
        assert!(scan_resync_skip(&cleared, "twinstor-data").invalidate_cleared);
        // StartingSyncT then Inconsistent (the full resync started): not.
        let ran = SURVIVOR_REAL_RESYNC
            .replace("repl( Off -> WFBitMapT )", "repl( Off -> StartingSyncT )");
        let scan = scan_resync_skip(&ran, "twinstor-data");
        assert!(!scan.invalidate_cleared && !scan.owed_open, "{scan:?}");
        // A clear without an invalidate before it is no invalidate's.
        assert!(!scan_resync_skip(RESET_RETURNER, "twinstor-data").invalidate_cleared);
    }

    #[test]
    fn the_rig_skip_reads_skipped_until_the_invalidate_starts_the_full_resync() {
        let before: Vec<&str> = RIG_SKIP_THEN_INVALIDATE
            .lines()
            .take_while(|l| !l.contains("[invalidate]"))
            .collect();
        let scan = scan_resync_skip(&before.join("\n"), "twinstor-data");
        assert!(scan.skipped(DiskState::UpToDate), "{scan:?}");
        assert_eq!(scan.self_bits, Some(342016));
        let scan = scan_resync_skip(RIG_SKIP_THEN_INVALIDATE, "twinstor-data");
        assert!(!scan.owed_open && !scan.invalidate_cleared, "{scan:?}");
    }

    /// The log up to and including its first line that contains `marker`.
    fn through(log: &str, marker: &str) -> String {
        let mut out = Vec::new();
        for l in log.lines() {
            out.push(l);
            if l.contains(marker) {
                break;
            }
        }
        out.join("\n")
    }

    #[test]
    fn a_drop_before_the_owed_resync_started_is_seen() {
        for log in [RECREATE_R1, RECREATE_R3, RECREATE_R5, RECREATE_R6] {
            let at_drop = through(log, "repl( WFBitMapT -> Off )");
            let scan = scan_resync_skip(&at_drop, "twinstor-data");
            assert!(scan.owed_open && scan.skip_evidence.is_empty(), "{scan:?}");
            assert_eq!((scan.owed_openings, scan.owed_drops), (1, 1));
            // The next handshake (after the re-creation) opens no new debt and
            // counts no new drop: the same drop.
            let next = through(log, "Outdated/UpToDate");
            let scan = scan_resync_skip(&next, "twinstor-data");
            assert_eq!((scan.owed_openings, scan.owed_drops), (1, 1));
        }
        // Once the resync ran, nothing is owed.
        for log in [RECREATE_R1, RECREATE_R5, RECREATE_R6] {
            let scan = scan_resync_skip(log, "twinstor-data");
            assert!(!scan.owed_open && scan.owed_drops == 0, "{scan:?}");
        }
    }

    #[test]
    fn no_drop_is_seen_in_the_control_runs_or_after_the_resync_started() {
        for log in [RECREATE_R2, RECREATE_R4] {
            let lines: Vec<&str> = log.lines().collect();
            for i in 0..lines.len() {
                let scan = scan_resync_skip(&lines[..=i].join("\n"), "twinstor-data");
                assert_eq!(scan.owed_drops, 0, "{}", lines[i]);
            }
        }
        // The second drop of the third run came from SyncTarget, after the
        // copy went Inconsistent: nothing owed, no drop.
        let second = through(RECREATE_R3, "repl( SyncTarget -> Off )");
        let scan = scan_resync_skip(&second, "twinstor-data");
        assert!(!scan.owed_open && scan.owed_drops == 0, "{scan:?}");
    }

    #[test]
    fn a_drop_followed_by_a_skip_carries_the_skip_evidence() {
        // The reset capture: the drop, then no-sync by rule=reconnected.
        let scan = scan_resync_skip(RESET_RETURNER, "twinstor-data");
        assert_eq!(scan.owed_drops, 1);
        assert!(!scan.skip_evidence.is_empty());
    }

    #[test]
    fn out_of_sync_is_read_from_the_statistics() {
        assert_eq!(
            parse_out_of_sync_kib(RECREATE_R1_AFTER_DROP_STATUS),
            Some(1306624)
        );
        assert_eq!(parse_out_of_sync_kib("no statistics"), None);
    }

    #[test]
    fn upper_pending_is_read_from_the_volume_statistics() {
        assert_eq!(parse_upper_pending(RECREATE_R1_AFTER_DROP_STATUS), Some(0));
        let busy = RECREATE_R1_AFTER_DROP_STATUS.replace("upper-pending:0", "upper-pending:3");
        assert_eq!(parse_upper_pending(&busy), Some(3));
        // Two volumes are summed.
        let two = format!("{busy}  volume:1 minor:1 disk:UpToDate\n      upper-pending:2\n");
        assert_eq!(parse_upper_pending(&two), Some(5));
        // Absent, or unparseable: unknown.
        assert_eq!(parse_upper_pending("no statistics"), None);
        assert_eq!(parse_upper_pending("upper-pending:x"), None);
    }

    /// `RecreateOps` with scripted status reads, recording each step.
    struct FakeRecreate {
        statuses: std::sync::Mutex<std::collections::VecDeque<DrbdStatus>>,
        dry: String,
        recreate_fails: bool,
        calls: std::sync::Mutex<Vec<&'static str>>,
    }

    impl FakeRecreate {
        fn new(statuses: Vec<DrbdStatus>, dry: &str) -> Self {
            Self {
                statuses: std::sync::Mutex::new(statuses.into()),
                dry: dry.to_string(),
                recreate_fails: false,
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }
        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl RecreateOps for FakeRecreate {
        async fn status(&self) -> Result<DrbdStatus> {
            self.calls.lock().unwrap().push("status");
            self.statuses
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| anyhow::anyhow!("no status"))
        }
        async fn dry_run_adjust(&self, bound_secs: u64) -> Result<String> {
            assert_eq!(bound_secs, RECREATE_DRY_RUN_SECS);
            self.calls.lock().unwrap().push("dry_run_adjust");
            Ok(self.dry.clone())
        }
        async fn peer_node_id(&self) -> Option<u32> {
            self.calls.lock().unwrap().push("peer_node_id");
            Some(0)
        }
        async fn del_peer(&self, _node_id: u32) -> Result<()> {
            self.calls.lock().unwrap().push("del_peer");
            Ok(())
        }
        async fn recreate_peer_object(&self) -> Result<()> {
            self.calls.lock().unwrap().push("recreate_peer_object");
            if self.recreate_fails {
                anyhow::bail!("new-path failed");
            }
            Ok(())
        }
    }

    fn after_drop() -> DrbdStatus {
        parse_drbdadm_text(RECREATE_R1_AFTER_DROP_STATUS).unwrap()
    }

    #[tokio::test]
    async fn a_re_creation_deletes_only_after_every_check_passed() {
        let ops = FakeRecreate::new(vec![after_drop(), after_drop()], "");
        let out = guarded_recreate(&ops, std::time::Duration::ZERO).await;
        assert_eq!(out, RecreateOutcome::Done);
        assert_eq!(
            ops.calls(),
            vec![
                "status",
                "dry_run_adjust",
                "peer_node_id",
                "status",
                "del_peer",
                "recreate_peer_object"
            ]
        );
        // A Consistent disk is the same shape.
        let consistent = DrbdStatus {
            disk: DiskState::Consistent,
            ..after_drop()
        };
        let ops = FakeRecreate::new(vec![consistent.clone(), consistent], "");
        assert_eq!(
            guarded_recreate(&ops, std::time::Duration::ZERO).await,
            RecreateOutcome::Done
        );
    }

    #[tokio::test]
    async fn a_reconnect_during_the_dry_run_refuses_before_the_delete() {
        let connected = DrbdStatus {
            connection: ConnectionState::Connected,
            ..after_drop()
        };
        let ops = FakeRecreate::new(vec![after_drop(), connected], "");
        let out = guarded_recreate(&ops, std::time::Duration::ZERO).await;
        assert!(matches!(out, RecreateOutcome::Refused(_)), "{out:?}");
        assert!(!ops.calls().contains(&"del_peer"), "{:?}", ops.calls());
        // Not the shape at the first read: nothing else runs.
        let ops = FakeRecreate::new(
            vec![DrbdStatus {
                role: Role::Primary,
                ..after_drop()
            }],
            "",
        );
        assert!(matches!(
            guarded_recreate(&ops, std::time::Duration::ZERO).await,
            RecreateOutcome::Refused(_)
        ));
        assert_eq!(ops.calls(), vec!["status"]);
        // A dry run that would change more than the connection.
        let ops = FakeRecreate::new(
            vec![after_drop(), after_drop()],
            "drbdsetup peer-device-options twinstor-data 1 0 --c-min-rate=250M\n",
        );
        assert!(matches!(
            guarded_recreate(&ops, std::time::Duration::ZERO).await,
            RecreateOutcome::Refused(_)
        ));
        assert!(!ops.calls().contains(&"del_peer"));
    }

    #[tokio::test]
    async fn a_re_creation_that_fails_after_the_delete_says_so() {
        let mut ops = FakeRecreate::new(vec![after_drop(), after_drop()], "");
        ops.recreate_fails = true;
        let out = guarded_recreate(&ops, std::time::Duration::ZERO).await;
        assert!(
            matches!(out, RecreateOutcome::FailedAfterDelete(_)),
            "{out:?}"
        );
        assert_eq!(
            ops.calls()
                .iter()
                .filter(|c| **c == "recreate_peer_object")
                .count(),
            3,
            "retried"
        );
    }

    #[test]
    fn starting_sync_source_is_parsed() {
        assert_eq!(
            parse_replication("StartingSyncS"),
            Some(Replication::StartingSyncS)
        );
        assert_eq!(parse_replication("StartingSyncT"), Some(Replication::Other));
    }

    /// A fate-shared test pool under 40 % packet loss (host names made
    /// generic): a lift while Connected, DRBD drops the link itself, its
    /// stale after-fencing clears the new disconnect's freeze, and the next
    /// reconnect drops 574 out-of-sync blocks.
    const UNFROZEN_WINDOW: &str = "\
[  940.100000] drbd twinstor-data: susp-io( no -> fencing )
[  940.100001] drbd twinstor-data twinstor-2: conn( Connected -> NetworkFailure ) peer( Primary -> Unknown )
[  940.100100] drbd twinstor-data twinstor-2: helper command: /sbin/drbdadm fence-peer
[  947.000000] drbd twinstor-data/0 drbd0 twinstor-2: drbd_sync_handshake:
[  947.000001] drbd twinstor-data/0 drbd0 twinstor-2: self 5F12914C7723CBA1:0000000000000000:C02ABC42EBB4E4C4:0AC12B31A9D35152 bits:0 flags:120
[  947.000002] drbd twinstor-data/0 drbd0 twinstor-2: peer 5F12914C7723CBA1:0000000000000000:C158042DA0A8FF7E:E94F509E0F38EC02 bits:0 flags:1120
[  947.000003] drbd twinstor-data/0 drbd0 twinstor-2: uuid_compare()=no-sync by rule=reconnected
[  947.100000] drbd twinstor-data twinstor-2: conn( Connecting -> Connected ) peer( Unknown -> Primary ) [connected]
[  947.200000] drbd twinstor-data: susp-io( fencing -> no ) [resume-io]
[  947.200100] drbd twinstor-data twinstor-2: peer request with dagtag 56959736 not found
[  947.200200] drbd twinstor-data: susp-io( no -> fencing )
[  947.200201] drbd twinstor-data twinstor-2: conn( Connected -> NetworkFailure ) peer( Primary -> Unknown )
[  947.214000] drbd twinstor-data: susp-io( fencing -> no ) [after-fencing]
[  947.300000] drbd twinstor-data twinstor-2: helper command: /sbin/drbdadm fence-peer
[  947.540000] drbd twinstor-data: susp-io( no -> user ) [suspend-io]
[  955.000000] drbd twinstor-data/0 drbd0 twinstor-2: drbd_sync_handshake:
[  955.000001] drbd twinstor-data/0 drbd0 twinstor-2: self 5F12914C7723CBA1:0000000000000000:C02ABC42EBB4E4C4:0AC12B31A9D35152 bits:574 flags:120
[  955.000002] drbd twinstor-data/0 drbd0 twinstor-2: peer 5F12914C7723CBA1:0000000000000000:C158042DA0A8FF7E:E94F509E0F38EC02 bits:0 flags:1120
[  955.000003] drbd twinstor-data/0 drbd0 twinstor-2: uuid_compare()=no-sync by rule=reconnected
[  955.100000] drbd twinstor-data twinstor-2: conn( Connecting -> Connected ) peer( Unknown -> Primary ) [connected]
";

    /// A stale clear under a hold ("-> user"), then a lift while still
    /// disconnected with no new generation between them: reported. With the
    /// generation guard's (or DRBD's) "new current UUID" line before the
    /// lift: not reported. A held clear followed by the reconnect alone (no
    /// lift): not reported.
    #[test]
    fn a_lift_after_a_clear_under_a_hold_is_found_only_without_a_new_generation() {
        let base = "\
[  940.100001] drbd twinstor-data twinstor-2: conn( Connected -> NetworkFailure ) peer( Primary -> Unknown )
[  940.100100] drbd twinstor-data: susp-io( user,fencing -> user ) [after-fencing]
[  941.000000] drbd twinstor-data twinstor-2: helper command: /sbin/drbdadm fence-peer
LIFT[  950.000000] drbd twinstor-data/0 drbd0 twinstor-2: uuid_compare()=bitmap-self
[  950.100000] drbd twinstor-data twinstor-2: conn( Connecting -> Connected ) peer( Unknown -> Primary ) [connected]
";
        let unguarded = base.replace(
            "LIFT",
            "[  945.000000] drbd twinstor-data: susp-io( user -> no ) [resume-io]\n",
        );
        let found = scan_unfrozen_windows(&unguarded, "twinstor-data");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].unguarded_lift && !found[0].stale_clear);
        assert!(found[0].took_writes_here());
        let guarded = base.replace(
            "LIFT",
            "[  944.900000] drbd twinstor-data/0 drbd0: new current UUID: 1111222233334444 weak: FFFFFFFFFFFFFFFD\n\
             [  945.000000] drbd twinstor-data: susp-io( user -> no ) [resume-io]\n",
        );
        assert!(scan_unfrozen_windows(&guarded, "twinstor-data").is_empty());
        let no_lift = base.replace("LIFT", "");
        assert!(scan_unfrozen_windows(&no_lift, "twinstor-data").is_empty());
    }

    #[test]
    fn the_bitmap_generation_and_a_resync_as_target_are_read_from_their_lines() {
        assert_eq!(
            parse_gi_bitmap(
                "5F12914C7723CBA1:0000000000000000:C02ABC42EBB4E4C4:0AC12B31A9D35152:1:1:0:0:0:0:0:0:0:1:0:1\n"
            ),
            Some(0)
        );
        assert_eq!(
            parse_gi_bitmap("1111222233334444:5F12914C7723CBA1:0:0:1:1:0:0:0:0:0:0:0:1:0:1"),
            Some(0x5F12_914C_7723_CBA1)
        );
        for bad in [
            "",
            "No such peer device",
            "5F12:0000",
            "exists connection name:x",
        ] {
            assert_eq!(parse_gi_bitmap(bad), None, "{bad}");
        }
        let log = "\
[  100.000000] drbd twinstor-data/0 drbd0 demo-2: repl( Established -> WFBitMapT )
[  200.000000] drbd twinstor-data/0 drbd0 demo-2: repl( Established -> WFBitMapS )
[  300.000000] drbd twinstor-other/0 drbd1 demo-2: repl( WFBitMapT -> SyncTarget )
";
        assert!(sync_target_since(log, "twinstor-data", 99.0));
        assert!(!sync_target_since(log, "twinstor-data", 100.0));
        assert!(!sync_target_since(log, "twinstor-data", 150.0));
    }

    #[test]
    fn an_unfrozen_window_closed_by_a_no_sync_reconnect_is_found() {
        let found = scan_unfrozen_windows(UNFROZEN_WINDOW, "twinstor-data");
        assert_eq!(found.len(), 1, "{found:?}");
        let w = &found[0];
        assert!(w.stale_clear);
        assert_eq!(w.no_sync_bits, Some((574, 0)));
        assert_eq!(w.lost_at, Some(947.200201));
        assert_eq!(w.reconnected_at, Some(955.1));
        assert!(w.key.starts_with("[  947.200201]"), "{}", w.key);
        // Another resource's records are not this one's.
        assert!(scan_unfrozen_windows(UNFROZEN_WINDOW, "twinstor-other").is_empty());
    }

    #[test]
    fn an_unfrozen_window_a_run_recorded_or_drbd_answered_is_not_reported() {
        // A fence-peer run recorded this copy (and started a new
        // generation): the record's own alert covers it.
        let acted = UNFROZEN_WINDOW.replace(
            "[  947.300000]",
            "[  947.250000] twinstor-fence-peer acked twinstor-data 4242 947250000000\n[  947.300000]",
        );
        assert!(scan_unfrozen_windows(&acted, "twinstor-data").is_empty());
        // A fence-peer answer of 4 before the after-fencing line (the peer
        // was outdated: the lift belongs) and an empty bitmap: nothing.
        let answered = UNFROZEN_WINDOW
            .replace(
                "[  947.214000]",
                "[  947.210000] drbd twinstor-data twinstor-2: helper command: /sbin/drbdadm fence-peer exit code 4 (0x400)\n[  947.214000]",
            )
            .replace("bits:574", "bits:0");
        assert!(scan_unfrozen_windows(&answered, "twinstor-data").is_empty());
        // Still open (no reconnect yet): the handler's to catch.
        let open: String = UNFROZEN_WINDOW
            .lines()
            .take_while(|l| !l.starts_with("[  955.000000]"))
            .map(|l| format!("{l}\n"))
            .collect();
        assert!(scan_unfrozen_windows(&open, "twinstor-data").is_empty());
    }

    #[test]
    fn a_no_sync_reconnect_over_bits_alone_is_reported_on_either_side() {
        // No stale clear in the log (the window was on the peer), but the
        // reconnect dropped the peer's bits.
        let peer_only = UNFROZEN_WINDOW
            .replace(
                "[  947.214000] drbd twinstor-data: susp-io( fencing -> no ) [after-fencing]\n",
                "",
            )
            .replace("bits:574 flags:120", "bits:0 flags:120")
            .replace(
                "E94F509E0F38EC02 bits:0 flags:1120\n[  955.000003]",
                "E94F509E0F38EC02 bits:755 flags:1120\n[  955.000003]",
            );
        let found = scan_unfrozen_windows(&peer_only, "twinstor-data");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(!found[0].stale_clear);
        assert_eq!(found[0].no_sync_bits, Some((0, 755)));
        // A no-sync reconnect over empty bitmaps is the normal one.
        let clean = UNFROZEN_WINDOW
            .replace(
                "[  947.214000] drbd twinstor-data: susp-io( fencing -> no ) [after-fencing]\n",
                "",
            )
            .replace("bits:574", "bits:0");
        assert!(scan_unfrozen_windows(&clean, "twinstor-data").is_empty());
        // The syslog-prefixed form carries the same stamps.
        let syslog: String = UNFROZEN_WINDOW
            .lines()
            .map(|l| format!("2026-12-24T23:58:04.000000+01:00 twinstor-1 kernel: {l}\n"))
            .collect();
        let found = scan_unfrozen_windows(&syslog, "twinstor-data");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].lost_at, Some(947.200201));
    }
}

/// Kernel-log captures of the lab rigs for the resync-skip scan, shared with
/// the state machine's tests.
#[cfg(test)]
pub(crate) mod resync_skip_fixtures {
    // Resync-skip scan. Every capture below is copied verbatim from the lab
    // kernel logs (only records of the resource's volume 0 and the role
    // changes kept, in order).

    /// Arbitrated rig, a host back from a hard reset while Primary (syslog prefix), up to the skip: WFBitMapT, the link breaks, then no-sync by rule=reconnected sets it Outdated -> UpToDate.
    pub(crate) const RESET_RETURNER: &str = r#"
2026-11-20T07:17:19.082307+01:00 twinstor-2 kernel: [    9.329873] drbd twinstor-data/0 drbd0: disk( Diskless -> Attaching ) [attach]
2026-11-20T07:17:19.090771+01:00 twinstor-2 kernel: [    9.340111] drbd twinstor-data/0 drbd0: disk( Attaching -> Consistent ) [attach]
2026-11-20T07:17:22.974763+01:00 twinstor-2 kernel: [   13.222885] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
2026-11-20T07:17:22.974777+01:00 twinstor-2 kernel: [   13.222887] drbd twinstor-data/0 drbd0 twinstor-1: self 50290AED3853EBFE:0000000000000000:3E0B5D2DA0DF1F2A:F16E34354E46B5CE bits:145408 flags:22
2026-11-20T07:17:22.974778+01:00 twinstor-2 kernel: [   13.222889] drbd twinstor-data/0 drbd0 twinstor-1: peer 50290AED3853EBFE:0000000000000000:44F29F9A8FEC839C:73810E8073DBD92A bits:0 flags:1120
2026-11-20T07:17:22.974779+01:00 twinstor-2 kernel: [   13.222890] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=target-if-both-failed by rule=lost-quorum
2026-11-20T07:17:22.974779+01:00 twinstor-2 kernel: [   13.222892] drbd twinstor-data/0 drbd0 twinstor-1: strategy = target-use-bitmap due to disk states. (Consistent/UpToDate)
2026-11-20T07:17:22.982760+01:00 twinstor-2 kernel: [   13.232798] drbd twinstor-data/0 drbd0: disk( Consistent -> Outdated ) [remote]
2026-11-20T07:17:22.982761+01:00 twinstor-2 kernel: [   13.232800] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
2026-11-20T07:17:22.982762+01:00 twinstor-2 kernel: [   13.232806] drbd twinstor-data/0 drbd0: Setting exposed data uuid: 50290AED3853EBFE
2026-11-20T07:17:23.086970+01:00 twinstor-2 kernel: [   13.336615] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( UpToDate -> DUnknown ) repl( WFBitMapT -> Off )
2026-11-20T07:17:32.379005+01:00 twinstor-2 kernel: [   22.626583] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
2026-11-20T07:17:32.379021+01:00 twinstor-2 kernel: [   22.626586] drbd twinstor-data/0 drbd0 twinstor-1: self 50290AED3853EBFE:0000000000000000:3E0B5D2DA0DF1F2A:F16E34354E46B5CE bits:145408 flags:122
2026-11-20T07:17:32.379022+01:00 twinstor-2 kernel: [   22.626588] drbd twinstor-data/0 drbd0 twinstor-1: peer 50290AED3853EBFE:0000000000000000:44F29F9A8FEC839C:73810E8073DBD92A bits:7 flags:1120
2026-11-20T07:17:32.379023+01:00 twinstor-2 kernel: [   22.626589] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=no-sync by rule=reconnected
2026-11-20T07:17:32.379026+01:00 twinstor-2 kernel: [   22.628457] drbd twinstor-data/0 drbd0: disk( Outdated -> UpToDate ) [remote]
2026-11-20T07:17:32.379026+01:00 twinstor-2 kernel: [   22.628458] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> Established ) [remote]
2026-11-20T07:17:32.379028+01:00 twinstor-2 kernel: [   22.628512] drbd twinstor-data/0 drbd0 twinstor-1: cleared bm UUID and bitmap 50290AED3853EBFE:0000000000000000:3E0B5D2DA0DF1F2A:F16E34354E46B5CE
"#;

    /// The same shape in `dmesg -T` format, on a link flap: the daemon promoted mid-WFBitMapT, then the skip.
    pub(crate) const FLAP_RETURNER: &str = r#"
[Fri Nov 20 02:47:18 2026] drbd twinstor-data/0 drbd0: disk( Diskless -> Attaching ) [attach]
[Fri Nov 20 02:47:18 2026] drbd twinstor-data/0 drbd0: disk( Attaching -> Consistent ) [attach]
[Fri Nov 20 02:47:23 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Fri Nov 20 02:47:23 2026] drbd twinstor-data/0 drbd0 twinstor-1: self E47B9249760CD8E2:0000000000000000:E2EF72A1F642CA8E:AC7E4054D1002E7E bits:140288 flags:22
[Fri Nov 20 02:47:23 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer E47B9249760CD8E3:0000000000000000:D5009B67E9E03638:02BB17DE1B18E924 bits:0 flags:1120
[Fri Nov 20 02:47:23 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=target-if-both-failed by rule=lost-quorum
[Fri Nov 20 02:47:23 2026] drbd twinstor-data/0 drbd0 twinstor-1: strategy = target-use-bitmap due to disk states. (Consistent/UpToDate)
[Fri Nov 20 02:47:23 2026] drbd twinstor-data/0 drbd0: disk( Consistent -> Outdated ) [remote]
[Fri Nov 20 02:47:23 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
[Fri Nov 20 02:47:23 2026] drbd twinstor-data/0 drbd0: Setting exposed data uuid: E47B9249760CD8E2
[Fri Nov 20 02:47:24 2026] drbd twinstor-data: role( Secondary -> Primary ) [primary]
[Fri Nov 20 02:47:26 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( UpToDate -> DUnknown ) repl( WFBitMapT -> Off )
[Fri Nov 20 02:47:34 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Fri Nov 20 02:47:34 2026] drbd twinstor-data/0 drbd0 twinstor-1: self E47B9249760CD8E2:0000000000000000:E2EF72A1F642CA8E:AC7E4054D1002E7E bits:140288 flags:122
[Fri Nov 20 02:47:34 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer E47B9249760CD8E3:0000000000000000:D5009B67E9E03638:02BB17DE1B18E924 bits:1 flags:1120
[Fri Nov 20 02:47:34 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=no-sync by rule=reconnected
[Fri Nov 20 02:47:34 2026] drbd twinstor-data/0 drbd0: disk( Outdated -> UpToDate ) [remote]
[Fri Nov 20 02:47:34 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> Established ) [remote]
[Fri Nov 20 02:47:34 2026] drbd twinstor-data/0 drbd0 twinstor-1: cleared bm UUID and bitmap E47B9249760CD8E2:0000000000000000:E2EF72A1F642CA8E:AC7E4054D1002E7E
"#;

    /// A returner whose resync started (Inconsistent) and broke; the next no-sync by rule=reconnected is rescued by the disk states (Inconsistent/UpToDate).
    pub(crate) const BROKEN_RESYNC_RETURNER: &str = r#"
[Fri Nov 20 06:21:07 2026] drbd twinstor-data/0 drbd0: disk( Diskless -> Attaching ) [attach]
[Fri Nov 20 06:21:07 2026] drbd twinstor-data/0 drbd0: disk( Attaching -> Consistent ) [attach]
[Fri Nov 20 06:21:31 2026] drbd twinstor-data/0 drbd0 twinstor-2: drbd_sync_handshake:
[Fri Nov 20 06:21:31 2026] drbd twinstor-data/0 drbd0 twinstor-2: self BD1E179E56274F8A:0000000000000000:6C1968AD452C67A6:F2496922BBE15A54 bits:138240 flags:22
[Fri Nov 20 06:21:31 2026] drbd twinstor-data/0 drbd0 twinstor-2: peer BD1E179E56274F8A:0000000000000000:91756489DC0195B4:08A24BC70D31B566 bits:0 flags:1120
[Fri Nov 20 06:21:31 2026] drbd twinstor-data/0 drbd0 twinstor-2: uuid_compare()=target-if-both-failed by rule=lost-quorum
[Fri Nov 20 06:21:31 2026] drbd twinstor-data/0 drbd0 twinstor-2: strategy = target-use-bitmap due to disk states. (Consistent/UpToDate)
[Fri Nov 20 06:21:31 2026] drbd twinstor-data/0 drbd0: disk( Consistent -> Outdated ) [connected]
[Fri Nov 20 06:21:31 2026] drbd twinstor-data/0 drbd0 twinstor-2: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [connected]
[Fri Nov 20 06:21:31 2026] drbd twinstor-data/0 drbd0: Setting exposed data uuid: BD1E179E56274F8A
[Fri Nov 20 06:21:32 2026] drbd twinstor-data: role( Secondary -> Primary ) [primary]
[Fri Nov 20 06:21:38 2026] drbd twinstor-data/0 drbd0: disk( Outdated -> Inconsistent ) [receive-bitmap]
[Fri Nov 20 06:21:38 2026] drbd twinstor-data/0 drbd0 twinstor-2: repl( WFBitMapT -> SyncTarget ) [receive-bitmap]
[Fri Nov 20 06:21:38 2026] drbd twinstor-data/0 drbd0 twinstor-2: Began resync as SyncTarget (will sync 552960 KB [138240 bits set]).
[Fri Nov 20 06:21:38 2026] drbd twinstor-data/0 drbd0 twinstor-2: pdsk( UpToDate -> DUnknown ) repl( SyncTarget -> Off )
[Fri Nov 20 06:21:50 2026] drbd twinstor-data/0 drbd0 twinstor-2: drbd_sync_handshake:
[Fri Nov 20 06:21:50 2026] drbd twinstor-data/0 drbd0 twinstor-2: self BD1E179E56274F8A:0000000000000000:6C1968AD452C67A6:F2496922BBE15A54 bits:138240 flags:126
[Fri Nov 20 06:21:50 2026] drbd twinstor-data/0 drbd0 twinstor-2: peer BD1E179E56274F8A:0000000000000000:91756489DC0195B4:08A24BC70D31B566 bits:138240 flags:1120
[Fri Nov 20 06:21:50 2026] drbd twinstor-data/0 drbd0 twinstor-2: uuid_compare()=no-sync by rule=reconnected
[Fri Nov 20 06:21:50 2026] drbd twinstor-data/0 drbd0 twinstor-2: strategy = target-use-bitmap due to disk states. (Inconsistent/UpToDate)
[Fri Nov 20 06:21:50 2026] drbd twinstor-data/0 drbd0 twinstor-2: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [connected]
[Fri Nov 20 06:21:50 2026] drbd twinstor-data/0 drbd0: sending new current UUID: 44F29F9A8FEC839D
[Fri Nov 20 06:21:50 2026] drbd twinstor-data/0 drbd0 twinstor-2: repl( WFBitMapT -> SyncTarget ) [receive-bitmap]
[Fri Nov 20 06:21:50 2026] drbd twinstor-data/0 drbd0 twinstor-2: Began resync as SyncTarget (will sync 552960 KB [138240 bits set]).
[Fri Nov 20 06:21:50 2026] drbd twinstor-data/0 drbd0 twinstor-2: Resync done (total 1 sec; paused 0 sec; 552960 K/sec)
[Fri Nov 20 06:21:50 2026] drbd twinstor-data/0 drbd0 twinstor-2: updated UUIDs 44F29F9A8FEC839D:0000000000000000:73810E8073DBD92A:6C1968AD452C67A6
[Fri Nov 20 06:21:50 2026] drbd twinstor-data/0 drbd0: disk( Inconsistent -> UpToDate ) [resync-finished]
[Fri Nov 20 06:21:50 2026] drbd twinstor-data/0 drbd0 twinstor-2: repl( SyncTarget -> Established ) [resync-finished]
"#;

    /// The survivor's own later return from a reset, with a real resync.
    pub(crate) const SURVIVOR_REAL_RESYNC: &str = r#"
2026-11-20T07:18:48.064302+01:00 twinstor-1 kernel: [    6.998326] drbd twinstor-data/0 drbd0: disk( Diskless -> Attaching ) [attach]
2026-11-20T07:18:48.070749+01:00 twinstor-1 kernel: [    7.011941] drbd twinstor-data/0 drbd0: disk( Attaching -> Consistent ) [attach]
2026-11-20T07:18:51.234774+01:00 twinstor-1 kernel: [   10.172067] drbd twinstor-data/0 drbd0 twinstor-2: drbd_sync_handshake:
2026-11-20T07:18:51.234790+01:00 twinstor-1 kernel: [   10.172070] drbd twinstor-data/0 drbd0 twinstor-2: self 50290AED3853EBFE:0000000000000000:44F29F9A8FEC839C:73810E8073DBD92A bits:145408 flags:22
2026-11-20T07:18:51.234792+01:00 twinstor-1 kernel: [   10.172072] drbd twinstor-data/0 drbd0 twinstor-2: peer 437B2EAE1E737737:50290AED3853EBFE:3E0B5D2DA0DF1F2A:F16E34354E46B5CE bits:1 flags:1120
2026-11-20T07:18:51.234793+01:00 twinstor-1 kernel: [   10.172073] drbd twinstor-data/0 drbd0 twinstor-2: uuid_compare()=target-use-bitmap by rule=bitmap-peer
2026-11-20T07:18:51.234797+01:00 twinstor-1 kernel: [   10.172125] drbd twinstor-data/0 drbd0: disk( Consistent -> Outdated ) [connected]
2026-11-20T07:18:51.234797+01:00 twinstor-1 kernel: [   10.172126] drbd twinstor-data/0 drbd0 twinstor-2: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [connected]
2026-11-20T07:18:51.234811+01:00 twinstor-1 kernel: [   10.172132] drbd twinstor-data/0 drbd0: Setting exposed data uuid: 437B2EAE1E737736
2026-11-20T07:18:51.242766+01:00 twinstor-1 kernel: [   10.182834] drbd twinstor-data/0 drbd0: disk( Outdated -> Inconsistent ) [receive-bitmap]
2026-11-20T07:18:51.242767+01:00 twinstor-1 kernel: [   10.182836] drbd twinstor-data/0 drbd0 twinstor-2: repl( WFBitMapT -> SyncTarget ) [receive-bitmap]
2026-11-20T07:18:51.242768+01:00 twinstor-1 kernel: [   10.182854] drbd twinstor-data/0 drbd0 twinstor-2: Began resync as SyncTarget (will sync 581632 KB [145408 bits set]).
2026-11-20T07:18:51.586764+01:00 twinstor-1 kernel: [   10.526960] drbd twinstor-data/0 drbd0 twinstor-2: Resync done (total 1 sec; paused 0 sec; 581632 K/sec)
2026-11-20T07:18:51.586777+01:00 twinstor-1 kernel: [   10.526966] drbd twinstor-data/0 drbd0 twinstor-2: updated UUIDs 437B2EAE1E737736:0000000000000000:1193ED295377DB10:9E1AF54F5B2CACD2
2026-11-20T07:18:51.586779+01:00 twinstor-1 kernel: [   10.526970] drbd twinstor-data/0 drbd0: disk( Inconsistent -> UpToDate ) [resync-finished]
2026-11-20T07:18:51.586779+01:00 twinstor-1 kernel: [   10.526972] drbd twinstor-data/0 drbd0 twinstor-2: repl( SyncTarget -> Established ) [resync-finished]
2026-11-20T07:18:54.206794+01:00 twinstor-1 kernel: [   13.144189] drbd twinstor-data: role( Secondary -> Primary ) [primary]
"#;

    /// The survivor side of the first capture: WFBitMapS, the link breaks, then no-sync by rule=reconnected.
    pub(crate) const RESYNC_SOURCE_SIDE: &str = r#"
2026-11-20T07:16:26.963108+01:00 twinstor-1 kernel: [  675.136272] drbd twinstor-data/0 drbd0 twinstor-2: pdsk( UpToDate -> DUnknown ) repl( Established -> Off )
2026-11-20T07:17:23.774960+01:00 twinstor-1 kernel: [  731.946614] drbd twinstor-data/0 drbd0 twinstor-2: drbd_sync_handshake:
2026-11-20T07:17:23.774979+01:00 twinstor-1 kernel: [  731.946617] drbd twinstor-data/0 drbd0 twinstor-2: self 50290AED3853EBFE:0000000000000000:44F29F9A8FEC839C:73810E8073DBD92A bits:0 flags:120
2026-11-20T07:17:23.774980+01:00 twinstor-1 kernel: [  731.946619] drbd twinstor-data/0 drbd0 twinstor-2: peer 50290AED3853EBFE:0000000000000000:3E0B5D2DA0DF1F2A:F16E34354E46B5CE bits:145408 flags:1022
2026-11-20T07:17:23.774981+01:00 twinstor-1 kernel: [  731.946621] drbd twinstor-data/0 drbd0 twinstor-2: uuid_compare()=source-if-both-failed by rule=lost-quorum
2026-11-20T07:17:23.774982+01:00 twinstor-1 kernel: [  731.946622] drbd twinstor-data/0 drbd0 twinstor-2: strategy = source-use-bitmap due to disk states. (UpToDate/Consistent)
2026-11-20T07:17:23.774987+01:00 twinstor-1 kernel: [  731.946678] drbd twinstor-data/0 drbd0 twinstor-2: pdsk( DUnknown -> Consistent ) repl( Off -> WFBitMapS ) [connected]
2026-11-20T07:17:23.774989+01:00 twinstor-1 kernel: [  731.947273] drbd twinstor-data/0 drbd0 twinstor-2: pdsk( Consistent -> Outdated ) [peer-state]
2026-11-20T07:17:23.918808+01:00 twinstor-1 kernel: [  732.092892] drbd twinstor-data/0 drbd0 twinstor-2: repl( WFBitMapS -> Off )
2026-11-20T07:17:33.170850+01:00 twinstor-1 kernel: [  741.342215] drbd twinstor-data/0 drbd0 twinstor-2: drbd_sync_handshake:
2026-11-20T07:17:33.170871+01:00 twinstor-1 kernel: [  741.342219] drbd twinstor-data/0 drbd0 twinstor-2: self 50290AED3853EBFE:0000000000000000:44F29F9A8FEC839C:73810E8073DBD92A bits:7 flags:120
2026-11-20T07:17:33.170872+01:00 twinstor-1 kernel: [  741.342221] drbd twinstor-data/0 drbd0 twinstor-2: peer 50290AED3853EBFE:0000000000000000:3E0B5D2DA0DF1F2A:F16E34354E46B5CE bits:145408 flags:1122
2026-11-20T07:17:33.170873+01:00 twinstor-1 kernel: [  741.342223] drbd twinstor-data/0 drbd0 twinstor-2: uuid_compare()=no-sync by rule=reconnected
2026-11-20T07:17:33.170877+01:00 twinstor-1 kernel: [  741.342272] drbd twinstor-data/0 drbd0 twinstor-2: repl( Off -> Established ) [connected]
2026-11-20T07:17:33.170877+01:00 twinstor-1 kernel: [  741.342360] drbd twinstor-data/0 drbd0 twinstor-2: cleared bm UUID and bitmap 50290AED3853EBFE:0000000000000000:44F29F9A8FEC839C:73810E8073DBD92A
2026-11-20T07:17:33.174805+01:00 twinstor-1 kernel: [  741.347881] drbd twinstor-data/0 drbd0 twinstor-2: pdsk( Outdated -> UpToDate ) [peer-state]
2026-11-20T07:17:41.306796+01:00 twinstor-1 kernel: [  749.480172] drbd twinstor-data/0 drbd0 twinstor-2: pdsk( UpToDate -> DUnknown ) repl( Established -> Off )
2026-11-20T07:18:02.881642+01:00 twinstor-1 kernel: [  771.053297] drbd twinstor-data/0 drbd0 twinstor-2: drbd_sync_handshake:
2026-11-20T07:18:02.881647+01:00 twinstor-1 kernel: [  771.053300] drbd twinstor-data/0 drbd0 twinstor-2: self 50290AED3853EBFE:0000000000000000:44F29F9A8FEC839C:73810E8073DBD92A bits:2 flags:120
2026-11-20T07:18:02.881647+01:00 twinstor-1 kernel: [  771.053302] drbd twinstor-data/0 drbd0 twinstor-2: peer 50290AED3853EBFE:0000000000000000:3E0B5D2DA0DF1F2A:F16E34354E46B5CE bits:2 flags:1120
2026-11-20T07:18:02.881648+01:00 twinstor-1 kernel: [  771.053304] drbd twinstor-data/0 drbd0 twinstor-2: uuid_compare()=no-sync by rule=reconnected
2026-11-20T07:18:02.881650+01:00 twinstor-1 kernel: [  771.053344] drbd twinstor-data/0 drbd0 twinstor-2: pdsk( DUnknown -> UpToDate ) repl( Off -> Established ) [connected]
2026-11-20T07:18:02.881650+01:00 twinstor-1 kernel: [  771.053379] drbd twinstor-data/0 drbd0 twinstor-2: cleared bm UUID and bitmap 50290AED3853EBFE:0000000000000000:44F29F9A8FEC839C:73810E8073DBD92A
"#;

    /// Fate-shared rig, plain syslog prefix, one boot of a returner with a real resync.
    pub(crate) const FS_RETURN: &str = r#"
Nov 19 01:20:24 xcp-ng-demo-2 kernel: [   18.986077] drbd twinstor-data/0 drbd0: disk( Diskless -> Attaching ) [attach]
Nov 19 01:20:25 xcp-ng-demo-2 kernel: [   19.014420] drbd twinstor-data/0 drbd0: disk( Attaching -> Consistent ) [attach]
Nov 19 01:20:28 xcp-ng-demo-2 kernel: [   22.275084] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: drbd_sync_handshake:
Nov 19 01:20:28 xcp-ng-demo-2 kernel: [   22.275087] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: self CA6C70A5DF54FF52:0000000000000000:608C2D6471FC0D04:80C6FEC83D2811EA bits:91136 flags:22
Nov 19 01:20:28 xcp-ng-demo-2 kernel: [   22.275088] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: peer 88C0ADAF2C8C3E7F:CA6C70A5DF54FF53:3FE157139A8E4484:83A63FCB570A0670 bits:332 flags:1120
Nov 19 01:20:28 xcp-ng-demo-2 kernel: [   22.275090] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: uuid_compare()=target-use-bitmap by rule=bitmap-peer
Nov 19 01:20:28 xcp-ng-demo-2 kernel: [   22.275294] drbd twinstor-data/0 drbd0: disk( Consistent -> Outdated ) [remote]
Nov 19 01:20:28 xcp-ng-demo-2 kernel: [   22.275295] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
Nov 19 01:20:28 xcp-ng-demo-2 kernel: [   22.275304] drbd twinstor-data/0 drbd0: Setting exposed data uuid: 88C0ADAF2C8C3E7E
Nov 19 01:20:28 xcp-ng-demo-2 kernel: [   22.284321] drbd twinstor-data/0 drbd0: disk( Outdated -> Inconsistent ) [receive-bitmap]
Nov 19 01:20:28 xcp-ng-demo-2 kernel: [   22.284323] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: repl( WFBitMapT -> SyncTarget ) [receive-bitmap]
Nov 19 01:20:28 xcp-ng-demo-2 kernel: [   22.284374] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: Began resync as SyncTarget (will sync 364544 KB [91136 bits set]).
Nov 19 01:20:29 xcp-ng-demo-2 kernel: [   23.708146] drbd twinstor-data: role( Secondary -> Primary ) [primary]
Nov 19 01:20:32 xcp-ng-demo-2 kernel: [   26.561569] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: Resync done (total 4 sec; paused 0 sec; 91136 K/sec)
Nov 19 01:20:32 xcp-ng-demo-2 kernel: [   26.561578] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: updated UUIDs 88C0ADAF2C8C3E7F:0000000000000000:83DD9AA6D30725DA:B4A2D392E9CD7854
Nov 19 01:20:32 xcp-ng-demo-2 kernel: [   26.561586] drbd twinstor-data/0 drbd0: disk( Inconsistent -> UpToDate ) [resync-finished]
Nov 19 01:20:32 xcp-ng-demo-2 kernel: [   26.561587] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: repl( SyncTarget -> Established ) [resync-finished]
"#;

    /// A capture that starts mid-boot, its Inconsistent transition already
    /// out of the ring buffer: WFBitMapT on a disk already Inconsistent (no
    /// disk line), SyncTarget, then `Inconsistent -> UpToDate`.
    pub(crate) const WRAPPED_RESUMED_RESYNC: &str = r#"
[Sun Oct 25 14:16:04 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Sun Oct 25 14:16:04 2026] drbd twinstor-data/0 drbd0 twinstor-1: self 0A89FD7531FA312A:A038742D2EEFD200:40F02073243F31D6:0000000000000000 bits:456 flags:124
[Sun Oct 25 14:16:04 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer B50CD052D58A8BFD:A038742D2EEFD201:027BC9BD20D4CACA:F14E3FE666842E70 bits:466 flags:1120
[Sun Oct 25 14:16:04 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=split-brain-auto-recover by rule=bitmap-both
[Sun Oct 25 14:16:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Sun Oct 25 14:16:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: self 0A89FD7531FA312A:A038742D2EEFD200:40F02073243F31D6:0000000000000000 bits:456 flags:125
[Sun Oct 25 14:16:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer B50CD052D58A8BFD:A038742D2EEFD201:027BC9BD20D4CACA:F14E3FE666842E70 bits:468 flags:1120
[Sun Oct 25 14:16:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=split-brain-auto-recover by rule=bitmap-both
[Sun Oct 25 14:16:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
[Sun Oct 25 14:16:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: repl( WFBitMapT -> SyncTarget ) [receive-bitmap]
[Sun Oct 25 14:16:32 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( UpToDate -> DUnknown ) repl( SyncTarget -> Off )
[Sun Oct 25 14:16:59 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Sun Oct 25 14:16:59 2026] drbd twinstor-data/0 drbd0 twinstor-1: self 0A89FD7531FA312A:A038742D2EEFD200:40F02073243F31D6:0000000000000000 bits:370 flags:124
[Sun Oct 25 14:16:59 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer B50CD052D58A8BFD:A038742D2EEFD201:027BC9BD20D4CACA:F14E3FE666842E70 bits:501 flags:1120
[Sun Oct 25 14:16:59 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=split-brain-auto-recover by rule=bitmap-both
[Sun Oct 25 14:17:01 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Sun Oct 25 14:17:01 2026] drbd twinstor-data/0 drbd0 twinstor-1: self 0A89FD7531FA312A:A038742D2EEFD200:40F02073243F31D6:0000000000000000 bits:371 flags:125
[Sun Oct 25 14:17:01 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer B50CD052D58A8BFD:A038742D2EEFD201:027BC9BD20D4CACA:F14E3FE666842E70 bits:501 flags:1120
[Sun Oct 25 14:17:01 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=split-brain-auto-recover by rule=bitmap-both
[Sun Oct 25 14:17:01 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
[Sun Oct 25 14:17:01 2026] drbd twinstor-data/0 drbd0 twinstor-1: repl( WFBitMapT -> SyncTarget ) [receive-bitmap]
[Sun Oct 25 14:17:01 2026] drbd twinstor-data/0 drbd0: disk( Inconsistent -> UpToDate ) [resync-finished]
[Sun Oct 25 14:17:01 2026] drbd twinstor-data/0 drbd0 twinstor-1: repl( SyncTarget -> Established ) [resync-finished]
"#;

    /// DRBD's resource-level line after a forced promote of a copy that was
    /// not UpToDate (from a lone promote on the arbitrated rig).
    pub(crate) const FORCE_LINE: &str =
        "[Thu Nov 19 12:35:31 2026] drbd twinstor-data: Forced to consider local data as UpToDate!";

    /// Fate-shared rig, a split-brain loser: its own discard offer took it
    /// into WFBitMapT, the link dropped, a later handshake made this copy the
    /// source (bitmap-self), and the peer's promote set it UpToDate.
    pub(crate) const LOSER_TURNED_SOURCE: &str = r#"
[ 4628.228019] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: drbd_sync_handshake:
[ 4628.228021] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: self 81F4C1EEEC6B23DC:1F7B56AAE66CFDA2:6958EFA353A120C8:EF0CCDB36742D14C bits:1 flags:121
[ 4628.228023] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: peer 1F7B56AAE66CFDA3:0000000000000000:6958EFA353A120C8:7148574D042CBAA4 bits:0 flags:1120
[ 4628.228024] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: uuid_compare()=source-use-bitmap by rule=bitmap-self
[ 4628.228026] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: Resync direction reversed by --discard-my-data. Reverting to older data!
[ 4628.248318] drbd twinstor-data/0 drbd0: disk( UpToDate -> Outdated ) [connected]
[ 4628.248320] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: pdsk( Outdated -> UpToDate ) repl( Off -> WFBitMapT ) [connected]
[ 4628.352308] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: pdsk( UpToDate -> DUnknown ) repl( WFBitMapT -> Off )
[ 4628.964018] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: drbd_sync_handshake:
[ 4628.964021] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: self 81F4C1EEEC6B23DC:1F7B56AAE66CFDA2:6958EFA353A120C8:EF0CCDB36742D14C bits:1 flags:120
[ 4628.964022] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: peer 1F7B56AAE66CFDA3:0000000000000000:6958EFA353A120C8:7148574D042CBAA4 bits:32 flags:1120
[ 4628.964024] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: uuid_compare()=source-use-bitmap by rule=bitmap-self
[ 4648.339999] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: drbd_sync_handshake:
[ 4648.340002] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: self 81F4C1EEEC6B23DC:1F7B56AAE66CFDA2:6958EFA353A120C8:EF0CCDB36742D14C bits:1 flags:120
[ 4648.340003] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: peer 1F7B56AAE66CFDA3:0000000000000000:6958EFA353A120C8:7148574D042CBAA4 bits:32 flags:1120
[ 4648.340005] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: uuid_compare()=source-use-bitmap by rule=bitmap-self
[ 4686.135944] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: drbd_sync_handshake:
[ 4686.135947] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: self 81F4C1EEEC6B23DC:1F7B56AAE66CFDA2:6958EFA353A120C8:EF0CCDB36742D14C bits:1 flags:120
[ 4686.135948] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: peer 1F7B56AAE66CFDA2:0000000000000000:6958EFA353A120C8:7148574D042CBAA4 bits:34 flags:1121
[ 4686.135950] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: uuid_compare()=source-use-bitmap by rule=bitmap-self
[ 4686.135976] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: pdsk( DUnknown -> Consistent ) repl( Off -> WFBitMapS ) [connected]
[ 4686.144966] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: pdsk( Outdated -> Inconsistent ) repl( WFBitMapS -> SyncSource ) [receive-bitmap]
[ 4686.182821] drbd twinstor-data/0 drbd0 xcp-ng-demo-1: pdsk( Inconsistent -> Outdated ) repl( SyncSource -> Established ) [resync-finished]
[ 4727.985602] drbd twinstor-data/0 drbd0: disk( Outdated -> UpToDate ) [remote]
"#;

    /// The lossy run's returner, its whole boot: the skip, then, after the
    /// survivor's reset, this stale copy became the resync source over the
    /// survivor's own bits (WFBitMapS, SyncSource).
    pub(crate) const RESET_RETURNER_WHOLE_BOOT: &str = r#"
2026-11-20T07:17:19.082307+01:00 twinstor-2 kernel: [    9.329873] drbd twinstor-data/0 drbd0: disk( Diskless -> Attaching ) [attach]
2026-11-20T07:17:19.090771+01:00 twinstor-2 kernel: [    9.340111] drbd twinstor-data/0 drbd0: disk( Attaching -> Consistent ) [attach]
2026-11-20T07:17:22.974763+01:00 twinstor-2 kernel: [   13.222885] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
2026-11-20T07:17:22.974777+01:00 twinstor-2 kernel: [   13.222887] drbd twinstor-data/0 drbd0 twinstor-1: self 50290AED3853EBFE:0000000000000000:3E0B5D2DA0DF1F2A:F16E34354E46B5CE bits:145408 flags:22
2026-11-20T07:17:22.974778+01:00 twinstor-2 kernel: [   13.222889] drbd twinstor-data/0 drbd0 twinstor-1: peer 50290AED3853EBFE:0000000000000000:44F29F9A8FEC839C:73810E8073DBD92A bits:0 flags:1120
2026-11-20T07:17:22.974779+01:00 twinstor-2 kernel: [   13.222890] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=target-if-both-failed by rule=lost-quorum
2026-11-20T07:17:22.974779+01:00 twinstor-2 kernel: [   13.222892] drbd twinstor-data/0 drbd0 twinstor-1: strategy = target-use-bitmap due to disk states. (Consistent/UpToDate)
2026-11-20T07:17:22.982760+01:00 twinstor-2 kernel: [   13.232798] drbd twinstor-data/0 drbd0: disk( Consistent -> Outdated ) [remote]
2026-11-20T07:17:22.982761+01:00 twinstor-2 kernel: [   13.232800] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
2026-11-20T07:17:23.086970+01:00 twinstor-2 kernel: [   13.336615] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( UpToDate -> DUnknown ) repl( WFBitMapT -> Off )
2026-11-20T07:17:32.379005+01:00 twinstor-2 kernel: [   22.626583] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
2026-11-20T07:17:32.379021+01:00 twinstor-2 kernel: [   22.626586] drbd twinstor-data/0 drbd0 twinstor-1: self 50290AED3853EBFE:0000000000000000:3E0B5D2DA0DF1F2A:F16E34354E46B5CE bits:145408 flags:122
2026-11-20T07:17:32.379022+01:00 twinstor-2 kernel: [   22.626588] drbd twinstor-data/0 drbd0 twinstor-1: peer 50290AED3853EBFE:0000000000000000:44F29F9A8FEC839C:73810E8073DBD92A bits:7 flags:1120
2026-11-20T07:17:32.379023+01:00 twinstor-2 kernel: [   22.626589] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=no-sync by rule=reconnected
2026-11-20T07:17:32.379026+01:00 twinstor-2 kernel: [   22.628457] drbd twinstor-data/0 drbd0: disk( Outdated -> UpToDate ) [remote]
2026-11-20T07:17:32.379026+01:00 twinstor-2 kernel: [   22.628458] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> Established ) [remote]
2026-11-20T07:17:32.379028+01:00 twinstor-2 kernel: [   22.628512] drbd twinstor-data/0 drbd0 twinstor-1: cleared bm UUID and bitmap 50290AED3853EBFE:0000000000000000:3E0B5D2DA0DF1F2A:F16E34354E46B5CE
2026-11-20T07:17:33.322779+01:00 twinstor-2 kernel: [   23.571420] drbd twinstor-data: role( Secondary -> Primary ) [primary]
2026-11-20T07:17:40.490776+01:00 twinstor-2 kernel: [   30.740279] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( UpToDate -> DUnknown ) repl( Established -> Off )
2026-11-20T07:18:02.882768+01:00 twinstor-2 kernel: [   52.339277] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
2026-11-20T07:18:02.882777+01:00 twinstor-2 kernel: [   52.339278] drbd twinstor-data/0 drbd0 twinstor-1: self 50290AED3853EBFE:0000000000000000:3E0B5D2DA0DF1F2A:F16E34354E46B5CE bits:2 flags:120
2026-11-20T07:18:02.882779+01:00 twinstor-2 kernel: [   52.339280] drbd twinstor-data/0 drbd0 twinstor-1: peer 50290AED3853EBFE:0000000000000000:44F29F9A8FEC839C:73810E8073DBD92A bits:2 flags:1120
2026-11-20T07:18:02.882780+01:00 twinstor-2 kernel: [   52.339283] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=no-sync by rule=reconnected
2026-11-20T07:18:02.882783+01:00 twinstor-2 kernel: [   52.339556] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> Established ) [remote]
2026-11-20T07:18:02.882784+01:00 twinstor-2 kernel: [   52.339586] drbd twinstor-data/0 drbd0 twinstor-1: cleared bm UUID and bitmap 50290AED3853EBFE:0000000000000000:3E0B5D2DA0DF1F2A:F16E34354E46B5CE
2026-11-20T07:18:18.402989+01:00 twinstor-2 kernel: [   67.858859] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( UpToDate -> DUnknown ) repl( Established -> Off )
2026-11-20T07:18:34.322778+01:00 twinstor-2 kernel: [   83.778374] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> Outdated ) [outdate-async]
2026-11-20T07:18:50.979074+01:00 twinstor-2 kernel: [  100.433466] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
2026-11-20T07:18:50.979084+01:00 twinstor-2 kernel: [  100.433468] drbd twinstor-data/0 drbd0 twinstor-1: self 437B2EAE1E737737:50290AED3853EBFE:3E0B5D2DA0DF1F2A:F16E34354E46B5CE bits:1 flags:120
2026-11-20T07:18:50.979085+01:00 twinstor-2 kernel: [  100.433470] drbd twinstor-data/0 drbd0 twinstor-1: peer 50290AED3853EBFE:0000000000000000:44F29F9A8FEC839C:73810E8073DBD92A bits:145408 flags:1022
2026-11-20T07:18:50.979086+01:00 twinstor-2 kernel: [  100.433471] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=source-use-bitmap by rule=bitmap-self
2026-11-20T07:18:50.982777+01:00 twinstor-2 kernel: [  100.439821] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( Outdated -> Consistent ) repl( Off -> WFBitMapS ) [remote]
2026-11-20T07:18:50.986761+01:00 twinstor-2 kernel: [  100.444158] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( Consistent -> Outdated ) [peer-state]
2026-11-20T07:18:50.994781+01:00 twinstor-2 kernel: [  100.450660] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( Outdated -> Inconsistent ) repl( WFBitMapS -> SyncSource ) [receive-bitmap]
2026-11-20T07:18:50.994782+01:00 twinstor-2 kernel: [  100.450705] drbd twinstor-data/0 drbd0 twinstor-1: Began resync as SyncSource (will sync 581632 KB [145408 bits set]).
2026-11-20T07:18:51.342756+01:00 twinstor-2 kernel: [  100.798709] drbd twinstor-data/0 drbd0 twinstor-1: Resync done (total 1 sec; paused 0 sec; 581632 K/sec)
2026-11-20T07:18:51.342761+01:00 twinstor-2 kernel: [  100.798714] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( Inconsistent -> UpToDate ) repl( SyncSource -> Established ) [resync-finished]
"#;

    /// The first arbitrated rig trial of the defence, the returner: a
    /// natural skip (no fault injected), then the daemon's invalidate while
    /// connected and the start of the full resync.
    pub(crate) const RIG_SKIP_THEN_INVALIDATE: &str = r#"
[Fri Nov 20 17:10:53 2026] drbd twinstor-data/0 drbd0: disk( Diskless -> Attaching ) [attach]
[Fri Nov 20 17:10:53 2026] drbd twinstor-data/0 drbd0: disk( Attaching -> Consistent ) [attach]
[Fri Nov 20 17:10:57 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Fri Nov 20 17:10:57 2026] drbd twinstor-data/0 drbd0 twinstor-1: self 8BF085A04E3B8428:0000000000000000:A738D79F73A7D33E:D01F11D3FBE8643C bits:342016 flags:22
[Fri Nov 20 17:10:57 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer 8BF085A04E3B8429:0000000000000000:437B2EAE1E737736:1193ED295377DB10 bits:0 flags:1120
[Fri Nov 20 17:10:57 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=target-if-both-failed by rule=lost-quorum
[Fri Nov 20 17:10:57 2026] drbd twinstor-data/0 drbd0 twinstor-1: strategy = target-use-bitmap due to disk states. (Consistent/UpToDate)
[Fri Nov 20 17:10:57 2026] drbd twinstor-data/0 drbd0: disk( Consistent -> Outdated ) [remote]
[Fri Nov 20 17:10:57 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
[Fri Nov 20 17:10:57 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( UpToDate -> DUnknown ) repl( WFBitMapT -> Off )
[Fri Nov 20 17:11:10 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Fri Nov 20 17:11:10 2026] drbd twinstor-data/0 drbd0 twinstor-1: self 8BF085A04E3B8428:0000000000000000:A738D79F73A7D33E:D01F11D3FBE8643C bits:342016 flags:122
[Fri Nov 20 17:11:10 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer 8BF085A04E3B8429:0000000000000000:437B2EAE1E737736:1193ED295377DB10 bits:2 flags:1120
[Fri Nov 20 17:11:10 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=no-sync by rule=reconnected
[Fri Nov 20 17:11:10 2026] drbd twinstor-data/0 drbd0: disk( Outdated -> UpToDate ) [remote]
[Fri Nov 20 17:11:10 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> Established ) [remote]
[Fri Nov 20 17:11:10 2026] drbd twinstor-data/0 drbd0 twinstor-1: cleared bm UUID and bitmap 8BF085A04E3B8428:0000000000000000:A738D79F73A7D33E:D01F11D3FBE8643C
[Fri Nov 20 17:11:11 2026] drbd twinstor-data/0 drbd0: disk( UpToDate -> Outdated ) [invalidate]
[Fri Nov 20 17:11:11 2026] drbd twinstor-data/0 drbd0 twinstor-1: repl( Established -> StartingSyncT ) [invalidate]
[Fri Nov 20 17:11:11 2026] drbd twinstor-data/0 drbd0: disk( Outdated -> Inconsistent ) [start-sync]
[Fri Nov 20 17:11:11 2026] drbd twinstor-data/0 drbd0 twinstor-1: repl( StartingSyncT -> SyncTarget ) [start-sync]
[Fri Nov 20 17:11:11 2026] drbd twinstor-data/0 drbd0 twinstor-1: Began resync as SyncTarget (will sync 488371640 KB [122092910 bits set]).
"#;

    /// Re-creation trial, run with a drop: the first connection dropped in WFBitMapT, a watcher re-created the connection object, the next handshake decided a bitmap resync.
    pub(crate) const RECREATE_R1: &str = r#"
[Fri Nov 20 21:00:00 2026] drbd twinstor-data/0 drbd0: disk( Diskless -> Attaching ) [attach]
[Fri Nov 20 21:00:00 2026] drbd twinstor-data/0 drbd0: disk( Attaching -> Consistent ) [attach]
[Fri Nov 20 21:00:03 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Fri Nov 20 21:00:03 2026] drbd twinstor-data/0 drbd0 twinstor-1: self 6C9754469EE82356:0000000000000000:9682FA4918D7560C:6C1968AD452C67A6 bits:326656 flags:22
[Fri Nov 20 21:00:03 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer 6C9754469EE82356:0000000000000000:F16673A3BCADEAB0:8BF085A04E3B8428 bits:0 flags:1120
[Fri Nov 20 21:00:03 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=target-if-both-failed by rule=lost-quorum
[Fri Nov 20 21:00:03 2026] drbd twinstor-data/0 drbd0 twinstor-1: strategy = target-use-bitmap due to disk states. (Consistent/UpToDate)
[Fri Nov 20 21:00:03 2026] drbd twinstor-data/0 drbd0: disk( Consistent -> Outdated ) [remote]
[Fri Nov 20 21:00:03 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
[Fri Nov 20 21:00:04 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( UpToDate -> DUnknown ) repl( WFBitMapT -> Off )
[Fri Nov 20 21:00:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Fri Nov 20 21:00:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: self 6C9754469EE82356:0000000000000000:9682FA4918D7560C:6C1968AD452C67A6 bits:326656 flags:22
[Fri Nov 20 21:00:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer 6C9754469EE82356:0000000000000000:F16673A3BCADEAB0:8BF085A04E3B8428 bits:6 flags:1120
[Fri Nov 20 21:00:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=target-if-both-failed by rule=lost-quorum
[Fri Nov 20 21:00:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: strategy = target-use-bitmap due to disk states. (Outdated/UpToDate)
[Fri Nov 20 21:00:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
[Fri Nov 20 21:00:22 2026] drbd twinstor-data/0 drbd0: disk( Outdated -> Inconsistent ) [receive-bitmap]
[Fri Nov 20 21:00:22 2026] drbd twinstor-data/0 drbd0 twinstor-1: repl( WFBitMapT -> SyncTarget ) [receive-bitmap]
[Fri Nov 20 21:00:22 2026] drbd twinstor-data/0 drbd0 twinstor-1: Began resync as SyncTarget (will sync 1306624 KB [326656 bits set]).
[Fri Nov 20 21:00:23 2026] drbd twinstor-data: role( Secondary -> Primary ) [primary]
[Fri Nov 20 21:00:24 2026] drbd twinstor-data/0 drbd0 twinstor-1: Resync done (total 1 sec; paused 0 sec; 1306624 K/sec)
[Fri Nov 20 21:00:24 2026] drbd twinstor-data/0 drbd0: disk( Inconsistent -> UpToDate ) [resync-finished]
"#;

    /// Re-creation trial, control run: one connection, no drop.
    pub(crate) const RECREATE_R2: &str = r#"
[Fri Nov 20 21:51:13 2026] drbd twinstor-data/0 drbd0: disk( Diskless -> Attaching ) [attach]
[Fri Nov 20 21:51:13 2026] drbd twinstor-data/0 drbd0: disk( Attaching -> Consistent ) [attach]
[Fri Nov 20 21:51:17 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Fri Nov 20 21:51:17 2026] drbd twinstor-data/0 drbd0 twinstor-1: self F84C9901D05D879E:0000000000000000:3E0B5D2DA0DF1F2A:8BF085A04E3B8428 bits:378880 flags:22
[Fri Nov 20 21:51:17 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer F84C9901D05D879F:0000000000000000:3236F8FD6E62F01C:6C9754469EE82356 bits:0 flags:1120
[Fri Nov 20 21:51:17 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=target-if-both-failed by rule=lost-quorum
[Fri Nov 20 21:51:17 2026] drbd twinstor-data/0 drbd0 twinstor-1: strategy = target-use-bitmap due to disk states. (Consistent/UpToDate)
[Fri Nov 20 21:51:17 2026] drbd twinstor-data/0 drbd0: disk( Consistent -> Outdated ) [remote]
[Fri Nov 20 21:51:17 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
[Fri Nov 20 21:51:26 2026] drbd twinstor-data/0 drbd0: disk( Outdated -> Inconsistent ) [receive-bitmap]
[Fri Nov 20 21:51:26 2026] drbd twinstor-data/0 drbd0 twinstor-1: repl( WFBitMapT -> SyncTarget ) [receive-bitmap]
[Fri Nov 20 21:51:26 2026] drbd twinstor-data/0 drbd0 twinstor-1: Began resync as SyncTarget (will sync 1515520 KB [378880 bits set]).
[Fri Nov 20 21:51:26 2026] drbd twinstor-data: role( Secondary -> Primary ) [primary]
[Fri Nov 20 21:51:28 2026] drbd twinstor-data/0 drbd0 twinstor-1: Resync done (total 2 sec; paused 0 sec; 757760 K/sec)
[Fri Nov 20 21:51:28 2026] drbd twinstor-data/0 drbd0: disk( Inconsistent -> UpToDate ) [resync-finished]
"#;

    /// Re-creation trial, a drop at WFBitMapT (re-created), then a second drop at the start of the resync, from SyncTarget.
    pub(crate) const RECREATE_R3: &str = r#"
[Fri Nov 20 22:09:51 2026] drbd twinstor-data/0 drbd0: disk( Diskless -> Attaching ) [attach]
[Fri Nov 20 22:09:51 2026] drbd twinstor-data/0 drbd0: disk( Attaching -> Consistent ) [attach]
[Fri Nov 20 22:09:51 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Fri Nov 20 22:09:51 2026] drbd twinstor-data/0 drbd0 twinstor-1: self CF23A8EF9CEC1376:0000000000000000:D01F11D3FBE8643C:F2496922BBE15A54 bits:330752 flags:22
[Fri Nov 20 22:09:51 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer CF23A8EF9CEC1377:0000000000000000:F84C9901D05D879E:3236F8FD6E62F01C bits:0 flags:1120
[Fri Nov 20 22:09:51 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=target-if-both-failed by rule=lost-quorum
[Fri Nov 20 22:09:51 2026] drbd twinstor-data/0 drbd0 twinstor-1: strategy = target-use-bitmap due to disk states. (Consistent/UpToDate)
[Fri Nov 20 22:09:51 2026] drbd twinstor-data/0 drbd0: disk( Consistent -> Outdated ) [remote]
[Fri Nov 20 22:09:51 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
[Fri Nov 20 22:09:51 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( UpToDate -> DUnknown ) repl( WFBitMapT -> Off )
[Fri Nov 20 22:10:01 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Fri Nov 20 22:10:01 2026] drbd twinstor-data/0 drbd0 twinstor-1: self CF23A8EF9CEC1376:0000000000000000:D01F11D3FBE8643C:F2496922BBE15A54 bits:330752 flags:22
[Fri Nov 20 22:10:01 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer CF23A8EF9CEC1377:0000000000000000:F84C9901D05D879E:3236F8FD6E62F01C bits:7 flags:1120
[Fri Nov 20 22:10:01 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=target-if-both-failed by rule=lost-quorum
[Fri Nov 20 22:10:01 2026] drbd twinstor-data/0 drbd0 twinstor-1: strategy = target-use-bitmap due to disk states. (Outdated/UpToDate)
[Fri Nov 20 22:10:01 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
[Fri Nov 20 22:10:08 2026] drbd twinstor-data/0 drbd0: disk( Outdated -> Inconsistent ) [receive-bitmap]
[Fri Nov 20 22:10:08 2026] drbd twinstor-data/0 drbd0 twinstor-1: repl( WFBitMapT -> SyncTarget ) [receive-bitmap]
[Fri Nov 20 22:10:08 2026] drbd twinstor-data/0 drbd0 twinstor-1: Began resync as SyncTarget (will sync 1323008 KB [330752 bits set]).
[Fri Nov 20 22:10:08 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( UpToDate -> DUnknown ) repl( SyncTarget -> Off )
[Fri Nov 20 22:10:17 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Fri Nov 20 22:10:17 2026] drbd twinstor-data/0 drbd0 twinstor-1: self 5F1CD83CB4C8EAA4:0000000000000000:CF23A8EF9CEC1376:D01F11D3FBE8643C bits:330752 flags:126
[Fri Nov 20 22:10:17 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer 5F1CD83CB4C8EAA5:CF23A8EF9CEC1377:F84C9901D05D879E:3236F8FD6E62F01C bits:330752 flags:1120
[Fri Nov 20 22:10:17 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=target-use-bitmap by rule=sync-target-peer-missed-finish
[Fri Nov 20 22:10:17 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
[Fri Nov 20 22:10:17 2026] drbd twinstor-data/0 drbd0 twinstor-1: repl( WFBitMapT -> SyncTarget ) [receive-bitmap]
[Fri Nov 20 22:10:17 2026] drbd twinstor-data/0 drbd0 twinstor-1: Began resync as SyncTarget (will sync 1323008 KB [330752 bits set]).
[Fri Nov 20 22:10:18 2026] drbd twinstor-data: role( Secondary -> Primary ) [primary]
[Fri Nov 20 22:10:20 2026] drbd twinstor-data/0 drbd0 twinstor-1: Resync done (total 3 sec; paused 0 sec; 441004 K/sec)
[Fri Nov 20 22:10:20 2026] drbd twinstor-data/0 drbd0: disk( Inconsistent -> UpToDate ) [resync-finished]
"#;

    /// Re-creation trial, second control run: no drop.
    pub(crate) const RECREATE_R4: &str = r#"
[Fri Nov 20 22:27:51 2026] drbd twinstor-data/0 drbd0: disk( Diskless -> Attaching ) [attach]
[Fri Nov 20 22:27:51 2026] drbd twinstor-data/0 drbd0: disk( Attaching -> Consistent ) [attach]
[Fri Nov 20 22:27:52 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Fri Nov 20 22:27:52 2026] drbd twinstor-data/0 drbd0 twinstor-1: self 5F1CD83CB4C8EAA4:0000000000000000:F5E6474535DF434E:6C1968AD452C67A6 bits:335872 flags:22
[Fri Nov 20 22:27:52 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer 5F1CD83CB4C8EAA5:0000000000000000:CF23A8EF9CEC1376:F84C9901D05D879E bits:0 flags:1120
[Fri Nov 20 22:27:52 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=target-if-both-failed by rule=lost-quorum
[Fri Nov 20 22:27:52 2026] drbd twinstor-data/0 drbd0 twinstor-1: strategy = target-use-bitmap due to disk states. (Consistent/UpToDate)
[Fri Nov 20 22:27:52 2026] drbd twinstor-data/0 drbd0: disk( Consistent -> Outdated ) [remote]
[Fri Nov 20 22:27:52 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
[Fri Nov 20 22:28:01 2026] drbd twinstor-data/0 drbd0: disk( Outdated -> Inconsistent ) [receive-bitmap]
[Fri Nov 20 22:28:01 2026] drbd twinstor-data/0 drbd0 twinstor-1: repl( WFBitMapT -> SyncTarget ) [receive-bitmap]
[Fri Nov 20 22:28:01 2026] drbd twinstor-data/0 drbd0 twinstor-1: Began resync as SyncTarget (will sync 1343488 KB [335872 bits set]).
[Fri Nov 20 22:28:01 2026] drbd twinstor-data: role( Secondary -> Primary ) [primary]
[Fri Nov 20 22:28:04 2026] drbd twinstor-data/0 drbd0 twinstor-1: Resync done (total 3 sec; paused 0 sec; 447832 K/sec)
[Fri Nov 20 22:28:04 2026] drbd twinstor-data/0 drbd0: disk( Inconsistent -> UpToDate ) [resync-finished]
"#;

    /// Re-creation trial, run with a drop (re-created).
    pub(crate) const RECREATE_R5: &str = r#"
[Fri Nov 20 22:46:29 2026] drbd twinstor-data/0 drbd0: disk( Diskless -> Attaching ) [attach]
[Fri Nov 20 22:46:29 2026] drbd twinstor-data/0 drbd0: disk( Attaching -> Consistent ) [attach]
[Fri Nov 20 22:46:35 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Fri Nov 20 22:46:35 2026] drbd twinstor-data/0 drbd0 twinstor-1: self 374AF18577A4F92A:0000000000000000:3E0B5D2DA0DF1F2A:8BF085A04E3B8428 bits:322560 flags:22
[Fri Nov 20 22:46:35 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer 374AF18577A4F92B:0000000000000000:5F1CD83CB4C8EAA4:CF23A8EF9CEC1376 bits:0 flags:1120
[Fri Nov 20 22:46:35 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=target-if-both-failed by rule=lost-quorum
[Fri Nov 20 22:46:35 2026] drbd twinstor-data/0 drbd0 twinstor-1: strategy = target-use-bitmap due to disk states. (Consistent/UpToDate)
[Fri Nov 20 22:46:35 2026] drbd twinstor-data/0 drbd0: disk( Consistent -> Outdated ) [remote]
[Fri Nov 20 22:46:35 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
[Fri Nov 20 22:46:35 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( UpToDate -> DUnknown ) repl( WFBitMapT -> Off )
[Fri Nov 20 22:46:44 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Fri Nov 20 22:46:44 2026] drbd twinstor-data/0 drbd0 twinstor-1: self 374AF18577A4F92A:0000000000000000:3E0B5D2DA0DF1F2A:8BF085A04E3B8428 bits:322560 flags:22
[Fri Nov 20 22:46:44 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer 374AF18577A4F92B:0000000000000000:5F1CD83CB4C8EAA4:CF23A8EF9CEC1376 bits:4 flags:1120
[Fri Nov 20 22:46:44 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=target-if-both-failed by rule=lost-quorum
[Fri Nov 20 22:46:44 2026] drbd twinstor-data/0 drbd0 twinstor-1: strategy = target-use-bitmap due to disk states. (Outdated/UpToDate)
[Fri Nov 20 22:46:44 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
[Fri Nov 20 22:46:53 2026] drbd twinstor-data/0 drbd0: disk( Outdated -> Inconsistent ) [receive-bitmap]
[Fri Nov 20 22:46:53 2026] drbd twinstor-data/0 drbd0 twinstor-1: repl( WFBitMapT -> SyncTarget ) [receive-bitmap]
[Fri Nov 20 22:46:53 2026] drbd twinstor-data/0 drbd0 twinstor-1: Began resync as SyncTarget (will sync 1290240 KB [322560 bits set]).
[Fri Nov 20 22:46:53 2026] drbd twinstor-data: role( Secondary -> Primary ) [primary]
[Fri Nov 20 22:46:54 2026] drbd twinstor-data/0 drbd0 twinstor-1: Resync done (total 1 sec; paused 0 sec; 1290240 K/sec)
[Fri Nov 20 22:46:54 2026] drbd twinstor-data/0 drbd0: disk( Inconsistent -> UpToDate ) [resync-finished]
"#;

    /// Re-creation trial, run with a drop (re-created).
    pub(crate) const RECREATE_R6: &str = r#"
[Fri Nov 20 23:04:57 2026] drbd twinstor-data/0 drbd0: disk( Diskless -> Attaching ) [attach]
[Fri Nov 20 23:04:57 2026] drbd twinstor-data/0 drbd0: disk( Attaching -> Consistent ) [attach]
[Fri Nov 20 23:05:04 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Fri Nov 20 23:05:04 2026] drbd twinstor-data/0 drbd0 twinstor-1: self AC878F2FD1351258:0000000000000000:73810E8073DBD92A:44F29F9A8FEC839C bits:327680 flags:22
[Fri Nov 20 23:05:04 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer AC878F2FD1351259:0000000000000000:374AF18577A4F92A:5F1CD83CB4C8EAA4 bits:0 flags:1120
[Fri Nov 20 23:05:04 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=target-if-both-failed by rule=lost-quorum
[Fri Nov 20 23:05:04 2026] drbd twinstor-data/0 drbd0 twinstor-1: strategy = target-use-bitmap due to disk states. (Consistent/UpToDate)
[Fri Nov 20 23:05:04 2026] drbd twinstor-data/0 drbd0: disk( Consistent -> Outdated ) [remote]
[Fri Nov 20 23:05:04 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
[Fri Nov 20 23:05:04 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( UpToDate -> DUnknown ) repl( WFBitMapT -> Off )
[Fri Nov 20 23:05:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: drbd_sync_handshake:
[Fri Nov 20 23:05:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: self AC878F2FD1351258:0000000000000000:73810E8073DBD92A:44F29F9A8FEC839C bits:327680 flags:22
[Fri Nov 20 23:05:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: peer AC878F2FD1351259:0000000000000000:374AF18577A4F92A:5F1CD83CB4C8EAA4 bits:3 flags:1120
[Fri Nov 20 23:05:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: uuid_compare()=target-if-both-failed by rule=lost-quorum
[Fri Nov 20 23:05:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: strategy = target-use-bitmap due to disk states. (Outdated/UpToDate)
[Fri Nov 20 23:05:13 2026] drbd twinstor-data/0 drbd0 twinstor-1: pdsk( DUnknown -> UpToDate ) repl( Off -> WFBitMapT ) [remote]
[Fri Nov 20 23:05:23 2026] drbd twinstor-data/0 drbd0: disk( Outdated -> Inconsistent ) [receive-bitmap]
[Fri Nov 20 23:05:23 2026] drbd twinstor-data/0 drbd0 twinstor-1: repl( WFBitMapT -> SyncTarget ) [receive-bitmap]
[Fri Nov 20 23:05:23 2026] drbd twinstor-data/0 drbd0 twinstor-1: Began resync as SyncTarget (will sync 1310720 KB [327680 bits set]).
[Fri Nov 20 23:05:23 2026] drbd twinstor-data: role( Secondary -> Primary ) [primary]
[Fri Nov 20 23:05:26 2026] drbd twinstor-data/0 drbd0 twinstor-1: Resync done (total 3 sec; paused 0 sec; 436908 K/sec)
[Fri Nov 20 23:05:26 2026] drbd twinstor-data/0 drbd0: disk( Inconsistent -> UpToDate ) [resync-finished]
"#;

    /// The same run's returner a moment after the drop (`drbdsetup status
    /// --verbose --statistics`, verbatim): Secondary, Outdated, Connecting.
    pub(crate) const RECREATE_R1_AFTER_DROP_STATUS: &str =
        "twinstor-data node-id:1 role:Secondary suspended:no force-io-failures:no
    write-ordering:flush
  volume:0 minor:0 disk:Outdated
      backing_dev:/dev/disk/by-id/nvme-WDS500G1X0E-00AFY0_22050C800217 quorum:yes
      open:no
      size:488371640 read:0 written:0 al-writes:0 bm-writes:0 upper-pending:0
      lower-pending:0 al-suspended:no blocked:no
  twinstor-1 node-id:0 connection:Connecting role:Unknown tls:no congested:no
      ap-in-flight:0 rs-in-flight:0
    volume:0 replication:Off peer-disk:DUnknown resync-suspended:no
        received:0 sent:0 out-of-sync:1306624 pending:0 unacked:0
";
}
