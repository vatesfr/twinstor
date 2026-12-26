//! Consumer-side (initiator) multipath management and health for the
//! twinstor device.
//!
//! The producer side (the LIO target) is gated by `readiness::assess`; this
//! module watches the *initiator* stack that consumes it: iSCSI sessions to
//! both portals, the multipath map over them, and which path group is
//! active. A broken initiator stack is silent (VMs and the XHA statefile
//! keep working over whatever single path LVM grabbed) until the peer dies
//! and the lone path dies with it, freezing statefile I/O long enough for
//! XHA to self-fence the host. So this health is **reported and
//! self-healed, never used to gate the target**: the target must stay up
//! regardless (it is the *peer's* second path), and at boot the map cannot
//! exist before the target it rides on (gating would deadlock bootstrap).

use tracing::{info, warn};

/// Snapshot of the initiator-side path stack for the twinstor LUN.
///
/// `None` fields mean the signal could not be read; callers must fail open
/// on those during bring-up. Elective failback requires positive path proof.
#[derive(Debug, Clone, Default)]
pub struct PathHealth {
    /// Multipath-format WWID (`3` + NAA id) of the twinstor LUN, when at
    /// least one path device is visible.
    pub wwid: Option<String>,
    /// SCSI disks backed by the twinstor LIO LUN currently visible,
    /// whether or not multipath has claimed them.
    pub session_paths: usize,
    /// The map has a usable path through the peer's portal. Required
    /// before deliberately removing the local path.
    pub peer_ready: bool,
    pub local_ready: bool,
    /// Whether a multipath map exists for the WWID.
    pub map_present: bool,
    /// Whether the map's active path group rides the local portal. `None`
    /// when there is no map or the local portal could not be identified.
    pub local_path_active: Option<bool>,
    /// Whether the WWID is registered in `/etc/multipath/wwids` (required
    /// for the map to assemble at boot). `None` when the file is unreadable.
    pub wwid_registered: Option<bool>,
    /// Whether the live map queues for fewer checker intervals than
    /// `NO_PATH_RETRY` with all paths gone. A reconfigure while a path is
    /// missing can rebuild the map with the default retry count (10, ~50 s)
    /// and nothing restores it: the next total path loss fails guest I/O at
    /// 50 s instead of 150 s. `None` when unreadable.
    pub queueing_short: Option<bool>,
    /// Paths of the map that multipath does not report failed, faulty or
    /// offline. A path device can stay visible long after its session died
    /// (a hung target, a dead portal), so `session_paths` alone reads "one
    /// path" while there is none. `None` when the map could not be read.
    pub usable_paths: Option<usize>,
}

/// The degradation text when the map has paths but none is usable: guest
/// I/O and the HA statefile on this host have nowhere to go.
pub const NO_USABLE_PATH: &str =
    "no usable iSCSI path to the SR on this host: the SR and the HA statefile are unreachable here";

/// Whether the snapshot shows a map whose every path is failed. Pure.
pub fn no_usable_path(h: &PathHealth) -> bool {
    h.session_paths > 0 && h.map_present && h.usable_paths == Some(0)
}

/// Checker intervals the twinstor map queues I/O for with all paths gone
/// (see `configure_local_prio`).
pub const NO_PATH_RETRY: u32 = 30;

/// The degradation verdict over a [`PathHealth`] snapshot: `None` when
/// healthy, otherwise the most severe problem. Free of I/O, so it is
/// unit-testable.
///
/// Severity order: storage on a raw device (no map: no failover at all),
/// then a map with no usable path (nothing reaches the SR here), then a
/// missing path (no redundancy), then a remote active path (a peer
/// failure freezes I/O for the full failure-detection window, most of the
/// XHA statefile budget), then an unregistered WWID (latent: breaks the
/// *next* boot).
pub fn degradation(h: &PathHealth) -> Option<String> {
    if h.session_paths == 0 {
        return Some("no iSCSI path devices visible".to_string());
    }
    if !h.map_present {
        return Some("no multipath map: storage I/O rides a raw single-path device".to_string());
    }
    if no_usable_path(h) {
        return Some(NO_USABLE_PATH.to_string());
    }
    // A failed path beside a working one is left to the checks below, as
    // before: during every peer outage the peer's path is failed, and
    // calling that a path fault would raise the path alert each time.
    if h.session_paths < 2 {
        return Some(format!(
            "only {} iSCSI path (local or peer portal session missing)",
            h.session_paths
        ));
    }
    if h.local_path_active == Some(false) {
        return Some(
            "active multipath path is the remote one (local-path priority not in effect)"
                .to_string(),
        );
    }
    if h.queueing_short == Some(true) {
        return Some(format!(
            "multipath map queues I/O for fewer than {NO_PATH_RETRY} checker intervals with all paths gone"
        ));
    }
    if h.wwid_registered == Some(false) {
        return Some(
            "WWID not registered in /etc/multipath/wwids (map will not assemble at next boot)"
                .to_string(),
        );
    }
    None
}

/// The queueing column (`%Q`) of `multipathd show maps format "%n %Q"` for
/// `wwid`: `30 chk` (retries left to a checker count), `on` (queue
/// forever), `off`, or `-`.
fn parse_map_queueing(text: &str, wwid: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        (it.next()? == wwid).then(|| it.collect::<Vec<_>>().join(" "))
    })
}

/// Whether a `%Q` value queues for fewer than `want` checker intervals.
/// `on` (forever) is not short; `off` is; anything unrecognised is unknown.
fn queueing_short(q: &str, want: u32) -> Option<bool> {
    let first = q.split_whitespace().next()?;
    match first {
        "on" => Some(false),
        "off" => Some(true),
        n => n.parse::<u32>().ok().map(|n| n < want),
    }
}

/// Probe the initiator-side path stack. `local_ip` is this node's address on
/// the storage network and `peer_ip` the peer's; the probe only counts path
/// devices whose iSCSI session targets one of those two portals, so foreign
/// LIO sessions on the same host cannot skew the verdict or the WWID. Both
/// addresses are required: without knowing which portal is local the verdict
/// would miscount paths, so callers that cannot resolve the local address
/// must skip the probe (fail open) instead.
pub async fn probe(local_ip: &str, peer_ip: &str) -> PathHealth {
    let mut h = PathHealth::default();

    let hosts = iscsi_host_targets();
    let twinstor_hosts: Vec<&str> = hosts
        .iter()
        .filter(|(_, ip)| ip == local_ip || ip == peer_ip)
        .map(|(host, _)| host.as_str())
        .collect();

    let devices = twinstor_path_devices(&twinstor_hosts);
    h.session_paths = devices.len();
    h.wwid = consensus_wwid(&devices);
    let Some(wwid) = h.wwid.clone() else {
        return h;
    };

    h.wwid_registered = std::fs::read_to_string("/etc/multipath/wwids")
        .ok()
        .map(|t| t.contains(&format!("/{wwid}/")));

    // Bounded: multipath -ll talks to multipathd, which can hang when the
    // daemon is wedged; a stuck probe must not stall the caller forever.
    // kill_on_drop: without it the abandoned child outlives the timeout and
    // is reparented to init, leaking one `multipath -ll` per probe on a
    // wedged node (both `twinstor status` and the daemon tick run this probe).
    let ll = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::process::Command::new("multipath")
            .args(["-ll"])
            .kill_on_drop(true)
            .output(),
    )
    .await;
    if let Ok(Ok(out)) = ll
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        if let Some(topo) = parse_map_topology(&text, &wwid) {
            h.map_present = true;
            let ready = |address: &str| {
                hosts
                    .iter()
                    .any(|(host, ip)| ip == address && topo.ready_hosts.contains(host))
            };
            h.peer_ready = ready(peer_ip);
            h.local_ready = ready(local_ip);
            h.usable_paths = Some(topo.usable);
            h.local_path_active = local_path_in_active_group(&hosts, local_ip, &topo.active_hosts);
        }
    }
    if h.map_present {
        let q = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tokio::process::Command::new("multipathd")
                .args(["show", "maps", "format", "%n %Q"])
                .kill_on_drop(true)
                .output(),
        )
        .await;
        if let Ok(Ok(out)) = q {
            let text = String::from_utf8_lossy(&out.stdout).to_string();
            h.queueing_short =
                parse_map_queueing(&text, &wwid).and_then(|v| queueing_short(&v, NO_PATH_RETRY));
        }
    }
    h
}

/// The WWID shared by the path devices. The two twinstor portals export the
/// same LUN, so disagreement means a foreign or stale device slipped through
/// the portal filter; majority wins and the anomaly is logged.
fn consensus_wwid(devices: &[PathDevice]) -> Option<String> {
    let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for d in devices {
        *counts.entry(d.wwid.as_str()).or_default() += 1;
    }
    if counts.len() > 1 {
        warn!(wwids = ?counts.keys().collect::<Vec<_>>(), "twinstor path devices disagree on WWID");
    }
    counts
        .into_iter()
        .max_by_key(|&(w, n)| (n, w))
        .map(|(w, _)| w.to_string())
}

/// Run the safe self-heal steps for a degraded path stack: re-register the
/// WWID, re-run discovery/login for missing sessions, and re-assert the
/// local-path-preferred multipath config. Discovery against a dead portal
/// blocks for the full iscsiadm timeout, so callers in latency-sensitive
/// loops must run this in a background task.
///
/// `peer_login` false keeps the peer's portal logged out (a fate-shared
/// Primary whose copy is disconnected from the peer's: its guests must not
/// reach the peer's copy, see the fence-peer handler).
///
/// A TwinStor session already logged in but carrying no SCSI disk (a login
/// that raced the LUN rebuild: the target answered LUN-less, and nothing scans
/// the session again once the LUN is back) gets a rate-limited rescan (see
/// `rescan_due`). Only sessions seen before this heal's own logins count.
pub async fn self_heal(
    health: PathHealth,
    local_ip: String,
    peer_ip: String,
    port: u16,
    chap: Option<(String, String)>,
    peer_login: bool,
    iqn: String,
) {
    if health.wwid_registered == Some(false)
        && let Some(wwid) = &health.wwid
    {
        register_wwid(wwid).await;
    }
    // Observed before any login below, so a session this heal logs in (whose
    // own scan may still be running) is never rescanned in the same pass.
    let diskless = if health.session_paths < 2 {
        diskless_sessions(&local_ip, &peer_ip, &iqn)
    } else {
        Vec::new()
    };
    if health.session_paths < 2 {
        // A missing session is usually a failed discovery/login (e.g. the
        // CHAP race against a target still starting up): retry it.
        let chap_ref = chap.as_ref().map(|(u, p)| (u.as_str(), p.as_str()));
        for ip in [local_ip.as_str(), peer_ip.as_str()] {
            if ip == peer_ip && !peer_login {
                continue;
            }
            let portal = format!("{ip}:{port}");
            if !crate::iscsi::session_exists(&portal).await {
                info!(portal = %portal, "path self-heal: re-running iSCSI discovery/login");
                crate::iscsi::discover_and_login(&portal, chap_ref).await;
            }
        }
        rescan_diskless_sessions(&diskless, peer_login).await;
    }
    // A short retry count is restored only with both paths up: a reconfigure
    // with one missing is what shortens it (callers never self-heal while
    // this copy's I/O is frozen).
    let short_queue = health.queueing_short == Some(true) && health.session_paths >= 2;
    if short_queue {
        warn!(
            heal_event = "multipath_queue_restore",
            "multipath map queues fewer retries than configured; reconfiguring with both paths up"
        );
    }
    if !health.map_present || health.local_path_active == Some(false) || short_queue {
        // Re-asserts local-path priority (failback immediate) and reconfigures
        // multipathd; with both sessions present and the WWID registered this
        // is what assembles a missing map. It cannot claim a device LVM
        // already holds raw; that case persists and reaches the alert with
        // the manual fix.
        configure_local_prio(Some(&local_ip), &peer_ip).await;
    }
}

/// A TwinStor iSCSI session as sysfs shows it, for the rescan decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionView {
    /// sysfs name, `session<SID>`.
    pub name: String,
    /// The session's portal is this host's own (loopback) one.
    pub local: bool,
    /// sysfs session state is `LOGGED_IN` (not in recovery or failed).
    pub logged_in: bool,
    /// A TwinStor LUN disk is attached through the session.
    pub has_disk: bool,
    /// Whether the target behind the portal exports the LUN: `Some` for the
    /// local portal (this host's LIO configfs), `None` when not knowable
    /// locally (the peer's portal).
    pub lun_present: Option<bool>,
}

/// What the rescan limiter remembers per session.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RescanRecord {
    pub last: std::time::Instant,
    pub attempts: u32,
}

/// Minimum spacing of two rescans of one session for its first
/// `RESCAN_FAST_ATTEMPTS` rescans, then the slower spacing. The path
/// watchdog runs about once a minute, so in practice one rescan per round
/// while the path is missing, then one every five minutes.
const RESCAN_FAST_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
const RESCAN_FAST_ATTEMPTS: u32 = 5;
const RESCAN_SLOW_EVERY: std::time::Duration = std::time::Duration::from_secs(300);

/// Whether to rescan `s` now. Only a logged-in TwinStor session with no disk,
/// whose target is not known to lack the LUN, and never the peer's portal
/// while its logins are withheld (`peer_login` false: the guests must not
/// reach the peer's copy). Rate-limited per session by `rec`. Pure.
pub(crate) fn rescan_due(
    s: &SessionView,
    rec: Option<&RescanRecord>,
    now: std::time::Instant,
    peer_login: bool,
) -> bool {
    if s.has_disk || !s.logged_in || s.lun_present == Some(false) {
        return false;
    }
    if !s.local && !peer_login {
        return false;
    }
    match rec {
        None => true,
        Some(r) => {
            let every = if r.attempts < RESCAN_FAST_ATTEMPTS {
                RESCAN_FAST_EVERY
            } else {
                RESCAN_SLOW_EVERY
            };
            now.saturating_duration_since(r.last) >= every
        }
    }
}

/// Per-session rescan records, kept across heals (each heal is its own task).
static RESCANS: std::sync::Mutex<Option<std::collections::HashMap<String, RescanRecord>>> =
    std::sync::Mutex::new(None);

/// Rescan the sessions `rescan_due` picks, one bounded `iscsiadm` call each,
/// logged. Records of sessions no longer diskless are dropped, so a session
/// that loses its disk again starts over at the fast spacing.
async fn rescan_diskless_sessions(sessions: &[SessionView], peer_login: bool) {
    let now = std::time::Instant::now();
    let mut due: Vec<(SessionView, u32)> = Vec::new();
    {
        let mut guard = RESCANS.lock().unwrap_or_else(|e| e.into_inner());
        let map = guard.get_or_insert_with(Default::default);
        map.retain(|name, _| sessions.iter().any(|s| &s.name == name && !s.has_disk));
        for s in sessions {
            if !rescan_due(s, map.get(&s.name), now, peer_login) {
                continue;
            }
            let rec = map.entry(s.name.clone()).or_insert(RescanRecord {
                last: now,
                attempts: 0,
            });
            rec.last = now;
            rec.attempts += 1;
            due.push((s.clone(), rec.attempts));
        }
    }
    for (s, attempt) in due {
        let Some(sid) = s.name.strip_prefix("session") else {
            continue;
        };
        info!(
            heal_event = "path_session_rescan",
            session = %s.name,
            local = s.local,
            attempt,
            "path self-heal: TwinStor iSCSI session is logged in with no disk; rescanning it"
        );
        if let Err(e) = crate::cmd::run_cmd_for(
            "iscsiadm",
            &["-m", "session", "-r", sid, "--rescan"],
            RESCAN_CMD_SECS,
        )
        .await
        {
            warn!(session = %s.name, error = %e, "path self-heal: session rescan failed");
        }
    }
}

/// Bound on one session rescan. A rescan over a logged-in session answers in
/// well under a second; anything longer means the target stopped answering.
const RESCAN_CMD_SECS: u64 = 15;

/// The TwinStor sessions (target `iqn`, portal `local_ip` or `peer_ip`) that
/// carry no TwinStor disk, from sysfs only (no command). Each software iSCSI
/// session has its own SCSI host, so a session has a disk when a TwinStor LUN
/// disk sits on its host.
fn diskless_sessions(local_ip: &str, peer_ip: &str, iqn: &str) -> Vec<SessionView> {
    let with_disk = twinstor_disk_hosts();
    let lun_present = local_lun_present(iqn);
    let mut v = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/iscsi_host") else {
        return v;
    };
    for entry in entries.flatten() {
        let host_id = entry.file_name().to_string_lossy().to_string();
        let device_dir = format!("/sys/class/iscsi_host/{host_id}/device");
        let Some(ip) = find_session_target_ip(&device_dir) else {
            continue;
        };
        if ip != local_ip && ip != peer_ip {
            continue;
        }
        let host = host_id.trim_start_matches("host").to_string();
        let Ok(sessions) = std::fs::read_dir(&device_dir) else {
            continue;
        };
        for session in sessions.flatten() {
            let name = session.file_name().to_string_lossy().to_string();
            if !name.starts_with("session") {
                continue;
            }
            let dir = format!("/sys/class/iscsi_session/{name}");
            let read = |f: &str| {
                std::fs::read_to_string(format!("{dir}/{f}"))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default()
            };
            if read("targetname") != iqn {
                continue;
            }
            let local = ip == local_ip;
            let view = SessionView {
                name,
                local,
                logged_in: read("state") == "LOGGED_IN",
                has_disk: with_disk.contains(&host),
                lun_present: if local { lun_present } else { None },
            };
            if !view.has_disk {
                v.push(view);
            }
        }
    }
    v
}

/// SCSI host numbers carrying a TwinStor LUN disk (any portal).
fn twinstor_disk_hosts() -> Vec<String> {
    twinstor_disks().into_iter().map(|(host, _)| host).collect()
}

/// Whether this host's LIO exports a LUN on the TwinStor target, from
/// configfs. `None` when the target's LUN directory is unreadable.
fn local_lun_present(iqn: &str) -> Option<bool> {
    let dir = format!("/sys/kernel/config/target/iscsi/{iqn}/tpgt_1/lun");
    match std::fs::read_dir(dir) {
        Ok(entries) => Some(
            entries
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("lun_")),
        ),
        // LIO is loaded but exports no such target: no LUN.
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && std::path::Path::new("/sys/kernel/config/target/iscsi").is_dir() =>
        {
            Some(false)
        }
        Err(_) => None,
    }
}

/// Register the WWID in `/etc/multipath/wwids` so multipathd assembles the
/// map at boot. Safe to repeat (`multipath -a` is idempotent).
pub async fn register_wwid(wwid: &str) {
    let out = tokio::process::Command::new("multipath")
        .args(["-a", wwid])
        .output()
        .await;
    match out {
        Ok(o) if o.status.success() => {
            info!(wwid = %wwid, "registered WWID in /etc/multipath/wwids")
        }
        Ok(o) => warn!(
            wwid = %wwid,
            error = %String::from_utf8_lossy(&o.stderr).trim(),
            "failed to register WWID"
        ),
        Err(e) => warn!(wwid = %wwid, error = %e, "failed to register WWID"),
    }
}

/// This node's source address toward `peer` (i.e. its address on the
/// storage network), from the kernel's routing decision.
pub async fn local_ip_toward(peer: &str) -> Option<String> {
    // Bounded (reached inline from the rejoin path): a wedged `ip` must not
    // hang the tick.
    let s = crate::cmd::cmd_output_for("ip", &["route", "get", peer], 10)
        .await
        .ok()?;
    s.split_whitespace()
        .skip_while(|w| *w != "src")
        .nth(1)
        .map(|ip| ip.to_string())
}

/// Write the multipath config that prefers the local path (weighted prio +
/// `failback immediate`) and reconfigure multipathd. Re-runnable: it is the
/// self-heal for a map with the remote path active. Only sessions to the two
/// twinstor portals are considered; a foreign iSCSI session must not end up
/// weighted as the peer path.
pub async fn configure_local_prio(local_ip: Option<&str>, peer_ip: &str) {
    let Some(local_ip) = local_ip else {
        warn!("configure_local_prio: local storage IP unknown, skipping");
        return;
    };

    let mut local_host: Option<String> = None;
    let mut remote_host: Option<String> = None;
    for (host, addr) in iscsi_host_targets() {
        if addr == local_ip {
            local_host = Some(host);
        } else if addr == peer_ip {
            remote_host = Some(host);
        }
    }

    let (local_h, remote_h) = match (local_host, remote_host) {
        (Some(l), Some(r)) => (l, r),
        (l, r) => {
            warn!(
                local = l.is_some(),
                remote = r.is_some(),
                "configure_local_prio: missing iSCSI session (need both portals), skipping"
            );
            return;
        }
    };

    let devices = twinstor_path_devices(&[local_h.as_str(), remote_h.as_str()]);
    let wwid = match consensus_wwid(&devices) {
        Some(w) => w,
        None => {
            warn!("configure_local_prio: twinstor WWID not found, skipping");
            return;
        }
    };

    // Never with every path of the map failed. multipathd then finds no path
    // to rebuild the map from, cannot flush it (it is in use) and keeps it
    // with the defaults section's retry count, 10 checker intervals (about
    // 50 s) instead of the 30 below, restarting the countdown: a freeze that
    // outlasts it fails the queued guest writes (seen on the fate-shared rig
    // with both paths down at a brief reconnect). Whatever asked for the
    // reconfigure asks again once a path is back (the path watchdog
    // re-asserts the config and restores a shortened retry count).
    if map_without_usable_path(&wwid).await {
        warn!(
            heal_event = "multipath_reconfigure_held",
            reason = NO_USABLE_PATH,
            "configure_local_prio: leaving the multipath map as it is until a path is back"
        );
        return;
    }

    // no_path_retry 30: with all paths gone, queue I/O for 30 checker intervals
    // (~150s) and then fail it with EIO, instead of the stock queue_if_no_path
    // queueing forever. Total path loss means no data source at all; XHA fences
    // the host on the frozen statefile long before the 150s expire, and
    // surviving processes get clean errors rather than unkillable D-state.
    // Irrelevant while any path works.
    //
    // no_path_retry does not address guest read-only remounts under a
    // split-brain. Those are not a no-path condition: a split-brain target
    // rebuild against a not-yet-UpToDate DRBD device briefly publishes a phantom
    // 64-block LUN, so the initiator gets a SCSI Illegal Request (LBA out of
    // range), which is a hard I/O error, not a path failure; multipath passes it
    // straight through and no queue value can mask it. The fix for that lives in
    // the split-brain resolver (a correctly elected loser holds down instead of
    // thrashing target rebuilds) and the atomic iSCSI publish, not here. For
    // context, a Windows guest's PV disk driver (win-xenvbd) has no timeout of
    // its own and waits on the ring like Linux blkfront; the bound is the
    // disk-class TimeOutValue the XCP-ng INF sets to 120s, so a stall under that
    // is ridden out on Windows too.
    let conf = format!(
        "multipaths {{\n    multipath {{\n        wwid \"{wwid}\"\n        \
         path_grouping_policy group_by_prio\n        \
         path_selector \"queue-length 0\"\n        \
         prio weightedpath\n        \
         prio_args \"hbtl {local_h}:.*:.*:.* 50 {remote_h}:.*:.*:.* 10\"\n        \
         failback immediate\n        \
         no_path_retry {NO_PATH_RETRY}\n    }}\n}}\n"
    );

    let conf_dir = std::path::Path::new("/etc/multipath/conf.d");
    if !conf_dir.exists() {
        let _ = std::fs::create_dir_all(conf_dir);
    }

    if let Err(e) = std::fs::write(conf_dir.join("twinstor.conf"), &conf) {
        warn!(error = %e, "failed to write multipath config");
        return;
    }

    info!(local_host = %local_h, remote_host = %remote_h, "multipath: local path preferred");
    // Bounded (reached inline from the rejoin path): a wedged multipathd must
    // not hang the tick.
    let _ = crate::cmd::run_cmd_quiet("multipathd", &["reconfigure"]).await;

    // The multipath map was just reloaded out of band (re-pinning local-path prio
    // after a path re-logged in under a new SCSI host). A reload brings the path
    // to `active` via a `change` uevent without DM_ACTION=PATH_REINSTATED, and
    // XCP-ng's 65-multipath.rules only recounts on PATH_REINSTATED/PATH_FAILED or
    // a path add/remove, never on a bare reload. So the PBD `mpath-<id>` path
    // count XO/operators read would stay frozen at its pre-reload value (e.g.
    // [1,2]) while the map is actually [2,2]. Kick XCP-ng's own recount the same
    // way udev does; it no-ops safely if the pipe/daemon is absent.
    let _ = crate::cmd::run_cmd_quiet("/opt/xensource/libexec/kickpipe", &["mpathcount"]).await;
}

/// Whether the live map for `wwid` has paths and none of them usable. An
/// absent or unreadable map is not: a missing map is the one a reconfigure
/// assembles, and no queueing budget can be cut on a map that is not there.
async fn map_without_usable_path(wwid: &str) -> bool {
    // Bounded like the probe's read: a wedged multipathd must not hang the
    // caller (some reach this inline from the rejoin path).
    let ll = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::process::Command::new("multipath")
            .args(["-ll"])
            .kill_on_drop(true)
            .output(),
    )
    .await;
    match ll {
        Ok(Ok(out)) if out.status.success() => {
            map_text_without_usable_path(&String::from_utf8_lossy(&out.stdout), wwid)
        }
        _ => false,
    }
}

/// `map_without_usable_path` over a `multipath -ll` text. Pure.
fn map_text_without_usable_path(text: &str, wwid: &str) -> bool {
    parse_map_topology(text, wwid).is_some_and(|t| t.usable == 0)
}

struct PathDevice {
    wwid: String,
}

/// SCSI disks reached through the given iSCSI hosts (the twinstor portals'
/// sessions), from sysfs. Sees the paths whether or not multipath has
/// claimed them, because the broken state to detect is "sessions up, no map".
fn twinstor_path_devices(allowed_hosts: &[&str]) -> Vec<PathDevice> {
    twinstor_disks()
        .into_iter()
        .filter(|(host, _)| allowed_hosts.contains(&host.as_str()))
        .map(|(_, wwid)| PathDevice { wwid })
        .collect()
}

/// Every TwinStor LUN disk visible in sysfs, as `(SCSI host number, WWID)`.
fn twinstor_disks() -> Vec<(String, String)> {
    let mut v = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/block") else {
        return v;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with("sd") {
            continue;
        }
        let dev = e.path().join("device");
        let read = |f: &str| {
            std::fs::read_to_string(dev.join(f))
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        // The device symlink resolves to .../<H:C:T:L>; H is the SCSI host.
        let host = std::fs::read_link(&dev)
            .ok()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
            .and_then(|hctl| hctl.split(':').next().map(|h| h.to_string()))
            .unwrap_or_default();
        if read("vendor") != "LIO-ORG" || !read("model").starts_with("twinstor") {
            continue;
        }
        // sysfs reports "naa.6001405..."; multipath names it "36001405...".
        if let Some(naa) = read("wwid").strip_prefix("naa.") {
            v.push((host, format!("3{naa}")));
        }
    }
    v
}

/// Every twinstor LUN disk (any session) currently in the `offline` SCSI
/// state. Only the split fence sets these disks offline, so all of them are
/// the fence's to bring back.
pub fn offline_twinstor_disks() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/block") else {
        return Vec::new();
    };
    let mut v = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with("sd") {
            continue;
        }
        let dev = e.path().join("device");
        let read = |f: &str| {
            std::fs::read_to_string(dev.join(f))
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        if read("vendor") == "LIO-ORG"
            && read("model").starts_with("twinstor")
            && read("state") == "offline"
        {
            v.push(name);
        }
    }
    v.sort();
    v
}

/// A SCSI disk's state (`running`, `offline`, `transport-offline`,
/// `blocked`...), from sysfs.
pub fn device_state(dev: &str) -> Option<String> {
    std::fs::read_to_string(format!("/sys/block/{dev}/device/state"))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Set a SCSI disk's state (`offline` / `running`). An offline disk fails
/// every command at once, so multipath fails the path and its checker keeps
/// it failed; the iSCSI session and the device itself stay, so setting it
/// back to `running` lets the checker reinstate the same path, with no new
/// login and no map reload. The kernel refuses `offline` on a disk whose
/// session already timed out (`transport-offline`).
pub fn set_device_state(dev: &str, state: &str) -> bool {
    std::fs::write(format!("/sys/block/{dev}/device/state"), state).is_ok()
}

// A stalled loopback target can lose its iSCSI session while DRBD holds
// an unacknowledged write. Retrying through the other Primary before the
// reconnect can put the same sector in both request queues. DRBD then
// rejects the replay as a concurrent write on every handshake. Give only
// the local session time for the normal 25 s keeper wait, with headroom
// under a confirmed 90 s (or longer) HA timeout. Never delay a dead peer.
//
// That reason ends with the arbitrated loser's verdict (`loser_cut`: its
// portal is fully cut, its own loopback included): its held writes are
// never resent to the peer, they complete on this copy at the lift, behind
// the cut, and are discarded with it. Waiting 30 s more only keeps this
// host's own I/O (the HA statefile, the stopped guests' disk handles) on a
// path that can no longer answer, so the loopback session then fails as fast
// as the peer's.
fn recovery_secs(local: bool, arbitrated: bool, ha: Option<u32>, loser_cut: bool) -> u32 {
    if local && arbitrated && !loser_cut && ha.is_some_and(|s| s >= 90) {
        30
    } else {
        crate::iscsi::REPLACEMENT_TIMEOUT_SECS
    }
}

/// One recovery_tmo written by `enforce_recovery_tmo_at`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TmoChange {
    pub session: String,
    pub portal: String,
    pub from: Option<u32>,
    pub to: u32,
    /// The session is to this host's own portal.
    pub local: bool,
}

/// Reapply the live policy after login or a PBD plug changes the timers.
/// `loser_cut`: this host is the arbitrated loser of the split and its
/// portal is fully cut (see `recovery_secs`). A failed write is logged and
/// skipped.
pub fn enforce_recovery_tmo(
    local_ip: &str,
    peer_ip: &str,
    iqn: &str,
    arbitrated: bool,
    loser_cut: bool,
) {
    let ha = crate::setup::effective_xha_timeout();
    for c in enforce_recovery_tmo_at(
        std::path::Path::new("/sys/class"),
        local_ip,
        peer_ip,
        iqn,
        arbitrated,
        loser_cut,
        ha,
    ) {
        if c.local && loser_cut {
            warn!(
                heal_event = "loser_loopback_recovery_tmo",
                session = %c.session,
                portal = %c.portal,
                from = ?c.from,
                to = c.to,
                "arbitrated loser: this host's own iSCSI session now gives up after the short \
                 recovery timeout once its cut portal stops answering, so this host's I/O (the HA \
                 statefile, the stopped guests' disks) moves to the peer's portal"
            );
        } else {
            info!(
                session = %c.session,
                portal = %c.portal,
                from = ?c.from,
                to = c.to,
                "enforced iSCSI session recovery_tmo"
            );
        }
    }
}

/// `enforce_recovery_tmo` under `sys_class` (`/sys/class` live): the changes
/// made.
pub(crate) fn enforce_recovery_tmo_at(
    sys_class: &std::path::Path,
    local_ip: &str,
    peer_ip: &str,
    iqn: &str,
    arbitrated: bool,
    loser_cut: bool,
    ha: Option<u32>,
) -> Vec<TmoChange> {
    let mut changes = Vec::new();
    let Ok(entries) = std::fs::read_dir(sys_class.join("iscsi_host")) else {
        return changes;
    };
    for entry in entries.flatten() {
        let host_id = entry.file_name().to_string_lossy().to_string();
        let device_dir = sys_class.join("iscsi_host").join(&host_id).join("device");
        let device_dir = device_dir.to_string_lossy().to_string();
        let Some(ip) = find_session_target_ip(&device_dir) else {
            continue;
        };
        if ip != local_ip && ip != peer_ip {
            continue;
        }
        let Ok(sessions) = std::fs::read_dir(&device_dir) else {
            continue;
        };
        for session in sessions.flatten() {
            let name = session.file_name().to_string_lossy().to_string();
            if !name.starts_with("session") {
                continue;
            }
            let dir = sys_class.join("iscsi_session").join(&name);
            let Ok(target) = std::fs::read_to_string(dir.join("targetname")) else {
                continue;
            };
            if target.trim() != iqn {
                continue;
            }
            let local = ip == local_ip;
            let secs = recovery_secs(local, arbitrated, ha, loser_cut);
            let path = dir.join("recovery_tmo");
            let current = std::fs::read_to_string(&path)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok());
            if current == Some(secs) {
                continue;
            }
            match std::fs::write(&path, secs.to_string()) {
                Ok(()) => changes.push(TmoChange {
                    session: name,
                    portal: ip.clone(),
                    from: current,
                    to: secs,
                    local,
                }),
                Err(e) => warn!(session = %name, error = %e, "failed to set recovery_tmo"),
            }
        }
    }
    changes
}

/// All iSCSI sessions on this node as (SCSI host number, target portal IP).
fn iscsi_host_targets() -> Vec<(String, String)> {
    let mut v = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/iscsi_host") else {
        return v;
    };
    for entry in entries.flatten() {
        let host_id = entry.file_name().to_string_lossy().to_string();
        let device_dir = format!("/sys/class/iscsi_host/{host_id}/device");
        if let Some(addr) = find_session_target_ip(&device_dir) {
            v.push((host_id.trim_start_matches("host").to_string(), addr));
        }
    }
    v
}

/// Whether a session to the local portal carries the active path group.
/// Any of them counts: a duplicate login to the local portal (a give-way's
/// logout raced by two re-logins) can leave one local host prioritized and
/// active while the first one listed is not, and checking only the first
/// would report "remote path active" indefinitely. `None` with no local
/// session.
fn local_path_in_active_group(
    hosts: &[(String, String)],
    local_ip: &str,
    active: &[String],
) -> Option<bool> {
    let mut local = hosts.iter().filter(|(_, ip)| ip == local_ip).peekable();
    local.peek()?;
    Some(local.any(|(host, _)| active.contains(host)))
}

fn find_session_target_ip(device_dir: &str) -> Option<String> {
    for session in std::fs::read_dir(device_dir).ok()?.flatten() {
        let name = session.file_name();
        if !name.to_string_lossy().starts_with("session") {
            continue;
        }
        for conn in std::fs::read_dir(session.path()).ok()?.flatten() {
            if !conn.file_name().to_string_lossy().starts_with("connection") {
                continue;
            }
            let iscsi_conn = conn.path().join("iscsi_connection");
            for ic in std::fs::read_dir(iscsi_conn).ok()?.flatten() {
                let addr_file = ic.path().join("persistent_address");
                if let Ok(addr) = std::fs::read_to_string(&addr_file) {
                    return Some(addr.trim().to_string());
                }
            }
        }
    }
    None
}

struct MapTopology {
    /// SCSI host numbers of the paths in the `status=active` path group.
    active_hosts: Vec<String>,
    ready_hosts: Vec<String>,
    /// Path lines not reported failed, faulty or offline.
    usable: usize,
}

/// Parse `multipath -ll` output for the map named `wwid`. Returns `None`
/// when no such map exists. Free of I/O, so the topology cases are
/// unit-testable.
fn parse_map_topology(text: &str, wwid: &str) -> Option<MapTopology> {
    let mut in_map = false;
    let mut found = false;
    let mut group_active = false;
    let mut topo = MapTopology {
        active_hosts: Vec::new(),
        ready_hosts: Vec::new(),
        usable: 0,
    };

    for line in text.lines() {
        let is_subline = line.starts_with([' ', '\t', '|', '`']) || line.starts_with("size=");
        if !is_subline {
            // A map header line: enter/leave our map's section.
            let mut fields = line.split_whitespace();
            in_map = fields.next() == Some(wwid)
                || fields.next().is_some_and(|id| {
                    id.strip_prefix('(').and_then(|s| s.strip_suffix(')')) == Some(wwid)
                });
            group_active = false;
            if in_map {
                found = true;
            }
            continue;
        }
        if !in_map {
            continue;
        }
        if line.contains("policy=") {
            group_active = line.contains("status=active");
            continue;
        }
        // Path line: the H:C:T:L token identifies it.
        let hctl = line.split_whitespace().find(|w| {
            w.split(':').count() == 4 && w.chars().next().is_some_and(|c| c.is_ascii_digit())
        });
        if let Some(hctl) = hctl {
            let host = hctl.split(':').next().unwrap_or("");
            if group_active {
                topo.active_hosts.push(host.to_string());
            }
            // The last three words are the dm state (active/failed), the
            // checker state (ready/faulty/ghost/...) and the device state
            // (running/offline). A checker that has not run yet (undef) is
            // not a failure.
            if !line
                .split_whitespace()
                .rev()
                .take(3)
                .any(|w| matches!(w, "failed" | "faulty" | "offline"))
            {
                topo.usable += 1;
            }
            // A ready standby group can carry I/O after failover. A failed
            // path in the current group cannot.
            if line
                .split_whitespace()
                .rev()
                .take(3)
                .eq(["running", "ready", "active"])
            {
                topo.ready_hosts.push(host.to_string());
            }
        }
    }
    found.then_some(topo)
}

#[cfg(test)]
mod queueing_tests {
    use super::*;

    #[test]
    fn map_queueing_is_read_and_judged() {
        let text = "name                              queueing paths\n\
                    36001405daa0000000000000000000000 10 chk   1    \n\
                    3600other 30 chk 2\n";
        let q = parse_map_queueing(text, "36001405daa0000000000000000000000").unwrap();
        assert_eq!(q, "10 chk 1");
        assert_eq!(queueing_short(&q, NO_PATH_RETRY), Some(true));
        assert_eq!(queueing_short("30 chk 2", NO_PATH_RETRY), Some(false));
        assert_eq!(queueing_short("on 2", NO_PATH_RETRY), Some(false));
        assert_eq!(queueing_short("off 0", NO_PATH_RETRY), Some(true));
        assert_eq!(queueing_short("- 2", NO_PATH_RETRY), None);
        assert!(parse_map_queueing(text, "3600missing").is_none());
        let h = PathHealth {
            session_paths: 2,
            map_present: true,
            local_path_active: Some(true),
            queueing_short: Some(true),
            ..Default::default()
        };
        assert!(degradation(&h).unwrap().contains("fewer than 30"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_arbitrated_loopback_with_ha_headroom_waits_for_replay() {
        for ha in [Some(90), Some(120)] {
            assert_eq!(recovery_secs(true, true, ha, false), 30);
            assert_eq!(recovery_secs(false, true, ha, false), 5);
            assert_eq!(recovery_secs(true, false, ha, false), 5);
            // The arbitrated loser behind its full cut: the loopback fails
            // as fast as the peer's session.
            assert_eq!(recovery_secs(true, true, ha, true), 5);
            assert_eq!(recovery_secs(false, true, ha, true), 5);
        }
        for ha in [None, Some(30), Some(89)] {
            assert_eq!(recovery_secs(true, true, ha, false), 5);
        }
    }

    /// A `/sys/class` tree with one session on `host<h>` to `ip` for `iqn`,
    /// its recovery_tmo set to `tmo`.
    fn sys_session(root: &std::path::Path, h: u32, sid: u32, ip: &str, iqn: &str, tmo: u32) {
        let conn = root
            .join("iscsi_host")
            .join(format!("host{h}"))
            .join("device")
            .join(format!("session{sid}"))
            .join(format!("connection{sid}:0"))
            .join("iscsi_connection")
            .join(format!("connection{sid}:0"));
        std::fs::create_dir_all(&conn).unwrap();
        std::fs::write(conn.join("persistent_address"), format!("{ip}\n")).unwrap();
        let s = root.join("iscsi_session").join(format!("session{sid}"));
        std::fs::create_dir_all(&s).unwrap();
        std::fs::write(s.join("targetname"), format!("{iqn}\n")).unwrap();
        std::fs::write(s.join("recovery_tmo"), format!("{tmo}\n")).unwrap();
    }

    fn tmo_of(root: &std::path::Path, sid: u32) -> String {
        std::fs::read_to_string(
            root.join("iscsi_session")
                .join(format!("session{sid}"))
                .join("recovery_tmo"),
        )
        .unwrap()
        .trim()
        .to_string()
    }

    #[test]
    fn the_loser_cut_shortens_only_the_loopback_sessions_and_the_end_of_the_cut_restores_them() {
        const IQN: &str = "iqn.2025-01.com.xcp-ng:twinstor-data";
        let root = crate::heal_state::test_tmp_dir()
            .join(format!("twinstor-test-sysclass-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // Two loopback sessions (a duplicate login), the peer's, and a
        // foreign target on the local address.
        sys_session(&root, 7, 38, "192.168.1.133", IQN, 30);
        sys_session(&root, 10, 39, "192.168.1.133", IQN, 30);
        sys_session(&root, 6, 1, "192.168.1.138", IQN, 5);
        sys_session(&root, 8, 3, "192.168.1.147", "iqn.2026-11.other:x", 25);
        let run = |cut| {
            enforce_recovery_tmo_at(
                &root,
                "192.168.1.133",
                "192.168.1.138",
                IQN,
                true,
                cut,
                Some(90),
            )
        };
        let cut = run(true);
        let mut changed: Vec<(String, Option<u32>, u32, bool)> = cut
            .iter()
            .map(|c| (c.session.clone(), c.from, c.to, c.local))
            .collect();
        changed.sort();
        assert_eq!(
            changed,
            vec![
                ("session38".to_string(), Some(30), 5, true),
                ("session39".to_string(), Some(30), 5, true),
            ]
        );
        assert_eq!(tmo_of(&root, 1), "5");
        assert_eq!(tmo_of(&root, 3), "25", "a foreign target is never touched");
        // While the cut holds, nothing raises it back.
        assert!(run(true).is_empty());
        // The cut cleared: the first enforce restores the keeper wait.
        let back = run(false);
        assert_eq!(back.len(), 2);
        assert!(
            back.iter()
                .all(|c| c.local && c.from == Some(5) && c.to == 30)
        );
        assert_eq!(
            (tmo_of(&root, 38), tmo_of(&root, 39)),
            ("30".into(), "30".into())
        );
        // Fate-shared: never the 30 s, whatever the cut.
        assert!(
            enforce_recovery_tmo_at(
                &root,
                "192.168.1.133",
                "192.168.1.138",
                IQN,
                false,
                false,
                Some(90)
            )
            .iter()
            .all(|c| c.to == 5)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn diskless_local() -> SessionView {
        SessionView {
            name: "session41".into(),
            local: true,
            logged_in: true,
            has_disk: false,
            lun_present: Some(true),
        }
    }

    #[test]
    fn a_logged_in_session_without_a_disk_is_rescanned_once_the_lun_is_back() {
        let now = std::time::Instant::now();
        // The rig case: local session logged in before the LUN rebuild.
        assert!(rescan_due(&diskless_local(), None, now, true));
        // LUN still absent on this host's target: nothing to find yet.
        let absent = SessionView {
            lun_present: Some(false),
            ..diskless_local()
        };
        assert!(!rescan_due(&absent, None, now, true));
        // A session with its disk, or one in recovery, is left alone.
        let with_disk = SessionView {
            has_disk: true,
            ..diskless_local()
        };
        assert!(!rescan_due(&with_disk, None, now, true));
        let recovering = SessionView {
            logged_in: false,
            ..diskless_local()
        };
        assert!(!rescan_due(&recovering, None, now, true));
    }

    #[test]
    fn the_peer_session_is_rescanned_only_while_its_logins_are_allowed() {
        let now = std::time::Instant::now();
        let peer = SessionView {
            name: "session9".into(),
            local: false,
            lun_present: None,
            ..diskless_local()
        };
        assert!(rescan_due(&peer, None, now, true));
        // A fate-shared fence withholds the peer's portal: never rescan it.
        assert!(!rescan_due(&peer, None, now, false));
        // peer_login does not gate the local session.
        assert!(rescan_due(&diskless_local(), None, now, false));
    }

    #[test]
    fn session_rescans_are_rate_limited() {
        let t0 = std::time::Instant::now();
        let s = diskless_local();
        let rec = |attempts, last| RescanRecord { last, attempts };
        let secs = std::time::Duration::from_secs;
        // Fast spacing for the first attempts.
        assert!(!rescan_due(&s, Some(&rec(1, t0)), t0 + secs(29), true));
        assert!(rescan_due(&s, Some(&rec(1, t0)), t0 + secs(30), true));
        assert!(rescan_due(
            &s,
            Some(&rec(RESCAN_FAST_ATTEMPTS - 1, t0)),
            t0 + secs(30),
            true
        ));
        // Then the slow spacing.
        assert!(!rescan_due(
            &s,
            Some(&rec(RESCAN_FAST_ATTEMPTS, t0)),
            t0 + secs(299),
            true
        ));
        assert!(rescan_due(
            &s,
            Some(&rec(RESCAN_FAST_ATTEMPTS, t0)),
            t0 + secs(300),
            true
        ));
        // A clock read before the record never fires early.
        assert!(!rescan_due(&s, Some(&rec(1, t0 + secs(5))), t0, true));
    }

    #[test]
    fn any_local_session_in_the_active_group_is_the_local_path() {
        let hosts = vec![
            ("2".to_string(), "192.0.2.47".to_string()),
            ("3".to_string(), "192.0.2.49".to_string()),
            ("4".to_string(), "192.0.2.49".to_string()),
        ];
        // The duplicate local session (host 4) is the prioritized, active one.
        assert_eq!(
            local_path_in_active_group(&hosts, "192.0.2.49", &["4".to_string()]),
            Some(true)
        );
        assert_eq!(
            local_path_in_active_group(&hosts, "192.0.2.49", &["2".to_string()]),
            Some(false)
        );
        assert_eq!(
            local_path_in_active_group(&hosts, "10.0.0.1", &["2".to_string()]),
            None
        );
    }

    const WWID: &str = "36001405daa0000000000000000000000";

    // Real `multipath -ll` output: local path (host 7) prio 50 active,
    // remote path (host 6) prio 10 enabled.
    fn ll_local_active() -> &'static str {
        "36001405daa0000000000000000000000 dm-0 LIO-ORG ,twinstor        \n\
         size=466G features='1 queue_if_no_path' hwhandler='1 alua' wp=rw\n\
         |-+- policy='queue-length 0' prio=50 status=active\n\
         | `- 7:0:0:0 sdb 8:16 active ready running\n\
         `-+- policy='queue-length 0' prio=10 status=enabled\n\
         \x20 `- 6:0:0:0 sda 8:0  active ready running\n"
    }

    fn ll_remote_active() -> &'static str {
        "36001405daa0000000000000000000000 dm-0 LIO-ORG ,twinstor        \n\
         size=466G features='1 queue_if_no_path' hwhandler='1 alua' wp=rw\n\
         |-+- policy='queue-length 0' prio=10 status=active\n\
         | `- 6:0:0:0 sda 8:0  active ready running\n\
         `-+- policy='queue-length 0' prio=50 status=enabled\n\
         \x20 `- 7:0:0:0 sdb 8:16 active ready running\n"
    }

    fn healthy() -> PathHealth {
        PathHealth {
            wwid: Some(WWID.to_string()),
            peer_ready: true,
            local_ready: true,
            session_paths: 2,
            map_present: true,
            local_path_active: Some(true),
            wwid_registered: Some(true),
            queueing_short: Some(false),
            usable_paths: Some(2),
        }
    }

    #[test]
    fn parses_active_group_hosts() {
        let topo = parse_map_topology(ll_local_active(), WWID).unwrap();
        assert_eq!(topo.active_hosts, vec!["7"]);
        let topo = parse_map_topology(ll_remote_active(), WWID).unwrap();
        assert_eq!(topo.active_hosts, vec!["6"]);
    }

    #[test]
    fn failed_paths_do_not_qualify_for_failback() {
        let good = ll_local_active();
        assert_eq!(
            parse_map_topology(good, WWID).unwrap().ready_hosts,
            ["7", "6"]
        );
        let alias = good.replace(WWID, &format!("mpatha ({WWID})"));
        assert_eq!(
            parse_map_topology(&alias, WWID).unwrap().ready_hosts,
            ["7", "6"]
        );
        assert!(parse_map_topology(&good.replace(WWID, &format!("{WWID}1")), WWID).is_none());
        let failed = good.replace("8:0  active ready running", "8:0  failed faulty running");
        assert_eq!(
            parse_map_topology(&failed, WWID).unwrap().ready_hosts,
            ["7"]
        );
    }

    #[test]
    fn missing_map_is_none() {
        assert!(parse_map_topology("", WWID).is_none());
        // Another map's output must not be mistaken for ours.
        let other = ll_local_active().replace(WWID, "3600140599999999999999999999999");
        assert!(parse_map_topology(&other, WWID).is_none());
    }

    #[test]
    fn ignores_other_maps_sublines() {
        // Our map absent, another map present with paths: still None, and
        // the other map's paths must not leak into a found result when ours
        // is present later in the output.
        let text = format!(
            "3600140599999999999999999999999 dm-1 LIO-ORG ,other\n\
             size=10G features='0' hwhandler='1 alua' wp=rw\n\
             `-+- policy='queue-length 0' prio=50 status=active\n\
             \x20 `- 9:0:0:0 sdz 8:64 active ready running\n\
             {}",
            ll_local_active()
        );
        let topo = parse_map_topology(&text, WWID).unwrap();
        assert_eq!(topo.active_hosts, vec!["7"]);
    }

    #[test]
    fn healthy_has_no_degradation() {
        assert_eq!(degradation(&healthy()), None);
    }

    #[test]
    fn missing_map_dominates() {
        // No map is the worst condition and must win over the others.
        let h = PathHealth {
            map_present: false,
            local_path_active: None,
            wwid_registered: Some(false),
            ..healthy()
        };
        assert!(degradation(&h).unwrap().contains("no multipath map"));
    }

    #[test]
    fn single_path_is_degraded() {
        let h = PathHealth {
            session_paths: 1,
            ..healthy()
        };
        assert!(degradation(&h).unwrap().contains("only 1 iSCSI path"));
    }

    #[test]
    fn remote_active_path_is_degraded() {
        let h = PathHealth {
            local_path_active: Some(false),
            ..healthy()
        };
        assert!(degradation(&h).unwrap().contains("remote"));
    }

    #[test]
    fn unregistered_wwid_is_degraded() {
        let h = PathHealth {
            wwid_registered: Some(false),
            ..healthy()
        };
        assert!(degradation(&h).unwrap().contains("wwids"));
    }

    #[test]
    fn unreadable_signals_fail_open() {
        // Undetermined local-path / wwids signals must not degrade.
        let h = PathHealth {
            local_path_active: None,
            wwid_registered: None,
            ..healthy()
        };
        assert_eq!(degradation(&h), None);
    }

    // Real `multipath -ll` from the hung-target incident: demo-1 kept one
    // path device (to the peer's hung portal), failed; demo-2 kept both,
    // both failed, and no group active.
    fn ll_demo1_hung() -> &'static str {
        "36001405daa0000000000000000000000 dm-0 LIO-ORG ,twinstor        \n\
         size=197G features='0' hwhandler='0' wp=rw\n\
         `-+- policy='service-time 0' prio=0 status=enabled\n\
         \x20 `- 2:0:0:0 sdb 8:16 failed faulty offline\n"
    }

    fn ll_demo2_hung() -> &'static str {
        "36001405daa0000000000000000000000 dm-0 LIO-ORG ,twinstor        \n\
         size=197G features='1 queue_if_no_path' hwhandler='1 alua' wp=rw\n\
         |-+- policy='queue-length 0' prio=0 status=enabled\n\
         | `- 3:0:0:0 sdc 8:32 failed faulty running\n\
         `-+- policy='queue-length 0' prio=0 status=enabled\n\
         \x20 `- 2:0:0:0 sdb 8:16 failed faulty offline\n"
    }

    #[test]
    fn usable_paths_are_counted_from_the_path_states() {
        assert_eq!(
            parse_map_topology(ll_local_active(), WWID).unwrap().usable,
            2
        );
        assert_eq!(parse_map_topology(ll_demo1_hung(), WWID).unwrap().usable, 0);
        assert_eq!(parse_map_topology(ll_demo2_hung(), WWID).unwrap().usable, 0);
        let one =
            ll_local_active().replace("8:0  active ready running", "8:0  failed faulty running");
        assert_eq!(parse_map_topology(&one, WWID).unwrap().usable, 1);
        // A checker that has not run yet is not a failed path.
        let undef =
            ll_local_active().replace("8:0  active ready running", "8:0  active undef running");
        assert_eq!(parse_map_topology(&undef, WWID).unwrap().usable, 2);
    }

    #[test]
    fn a_map_with_no_usable_path_says_so_whatever_the_device_count() {
        // demo-1: one device, failed. Was "only 1 iSCSI path".
        let d1 = PathHealth {
            session_paths: 1,
            usable_paths: Some(parse_map_topology(ll_demo1_hung(), WWID).unwrap().usable),
            local_ready: false,
            peer_ready: false,
            local_path_active: Some(false),
            ..healthy()
        };
        assert_eq!(degradation(&d1).as_deref(), Some(NO_USABLE_PATH));
        assert!(no_usable_path(&d1));
        // demo-2: two devices, both failed. Was "active multipath path is the
        // remote one".
        let d2 = PathHealth {
            usable_paths: Some(parse_map_topology(ll_demo2_hung(), WWID).unwrap().usable),
            local_ready: false,
            peer_ready: false,
            local_path_active: Some(false),
            ..healthy()
        };
        assert_eq!(degradation(&d2).as_deref(), Some(NO_USABLE_PATH));
        assert!(NO_USABLE_PATH.contains("HA statefile"));
        // No map, or no devices, keep their own texts first.
        let raw = PathHealth {
            map_present: false,
            usable_paths: None,
            ..d1.clone()
        };
        assert!(degradation(&raw).unwrap().contains("no multipath map"));
        assert!(!no_usable_path(&raw));
        // Unread map states fail open.
        let unread = PathHealth {
            usable_paths: None,
            ..healthy()
        };
        assert_eq!(degradation(&unread), None);
    }

    #[test]
    fn no_reconfigure_reads_a_map_whose_every_path_failed() {
        // The rig's maps with every path failed (one device, two devices).
        assert!(map_text_without_usable_path(ll_demo1_hung(), WWID));
        assert!(map_text_without_usable_path(ll_demo2_hung(), WWID));
        // A path left, in either group, lets the reconfigure run: the map
        // is rebuilt from it with its own entry.
        assert!(!map_text_without_usable_path(ll_local_active(), WWID));
        let one_left = ll_local_active().replace(
            "7:0:0:0 sdb 8:16 active ready running",
            "7:0:0:0 sdb 8:16 failed faulty running",
        );
        assert!(!map_text_without_usable_path(&one_left, WWID));
        // No map (or another map only): a reconfigure is what assembles it.
        assert!(!map_text_without_usable_path("", WWID));
        assert!(!map_text_without_usable_path(
            ll_local_active(),
            "36001405ffff0000000000000000000000"
        ));
    }

    /// The bring-up holds its reconfigure on the map alone (`no_usable_path`
    /// over the parsed `multipath -ll`), whatever DRBD's suspension.
    #[test]
    fn the_bring_up_hold_reads_the_map_not_the_freeze() {
        let from = |text: &str| PathHealth {
            usable_paths: Some(parse_map_topology(text, WWID).unwrap().usable),
            ..healthy()
        };
        // Fate-shared, LOSS13b demo-1 at 07:36:38 and LOSS13c demo-2 at
        // 08:03:25: the local path failed by multipath, the peer path failed
        // and offlined by the peer-portal fence. Holds.
        assert!(no_usable_path(&from(ll_demo2_hung())));
        let both_failed_running =
            ll_demo2_hung().replace("8:16 failed faulty offline", "8:16 failed faulty running");
        assert!(no_usable_path(&from(&both_failed_running)));
        // Arbitrated loser behind its portal cut, DRBD suspended: the local
        // path's write is held, the peer path is usable. Does not hold (the
        // reconfigure moves the held write to the peer path).
        let peer_usable = ll_local_active().replace(
            "7:0:0:0 sdb 8:16 active ready running",
            "7:0:0:0 sdb 8:16 failed faulty running",
        );
        assert!(!no_usable_path(&from(&peer_usable)));
        // A frozen local path that multipath still shows active (the target
        // holds the command, the session is up): usable, no hold.
        assert!(!no_usable_path(&from(ll_local_active())));
    }

    #[test]
    fn existing_path_texts_stay_for_their_cases() {
        // One device, usable: as before.
        let one = PathHealth {
            session_paths: 1,
            usable_paths: Some(1),
            ..healthy()
        };
        assert!(
            degradation(&one)
                .unwrap()
                .starts_with("only 1 iSCSI path (local or peer portal")
        );
        // A failed path beside the working local one (a peer outage) stays
        // as before: not a path fault.
        let peer_down = PathHealth {
            usable_paths: Some(1),
            peer_ready: false,
            ..healthy()
        };
        assert_eq!(degradation(&peer_down), None);
        let remote = PathHealth {
            usable_paths: Some(1),
            local_path_active: Some(false),
            ..healthy()
        };
        assert!(degradation(&remote).unwrap().contains("remote one"));
    }

    #[test]
    fn no_paths_at_all_is_degraded() {
        let h = PathHealth::default();
        assert!(degradation(&h).unwrap().contains("no iSCSI path"));
    }
}
