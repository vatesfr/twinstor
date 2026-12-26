//! `twinstor doctor`: diagnose the two post-incident "toolstack knots" that
//! block VM starts while the storage layer is healthy: an HA-state
//! disagreement ("pool has HA enabled but this server has HA disabled") and
//! stale VDI `activating` locks (see FAQ, "Storage is healthy but VMs will not
//! start"). Both are mechanical to clear once diagnosed, but clearing them by
//! hand mid-incident is dangerous.
//!
//! `doctor` defers to auto-heal: it reports the safety gates and, with `--fix`,
//! changes something only when they pass and the operator confirms, so a
//! hurried run cannot interrupt an in-progress heal that was about to finish.
//! Without `--fix` it is read-only: it checks the gates by observation and
//! tells the operator whether a fix would be safe.

use crate::config::Config;
use crate::drbd::{ConnectionState, DiskState, DrbdControl, DrbdController, DrbdStatus};
use anyhow::{Context, Result};
use std::sync::Arc;
use std::time::Duration;

/// Gate 3. Before clearing a knot the daemon might still resolve, watch it for
/// this long and confirm it does not change; if it is moving, auto-heal is on it
/// and doctor stands down. Short enough for an interactive session, long enough
/// to catch an in-progress sweep.
const STABLE_SECS: u64 = 20;

/// Gate 1. Storage counts as quiescent (a toolstack-only knot, not a storage
/// heal) only when the pair is connected, both UpToDate, and not resyncing. If
/// storage is mid-heal the daemon is busy and manual toolstack changes must not
/// happen; this is the strongest gate, and it is free to check.
fn storage_quiescent(s: &DrbdStatus) -> bool {
    s.connection == ConnectionState::Connected
        && s.disk == DiskState::UpToDate
        && s.peer_disk == Some(DiskState::UpToDate)
        && s.replication.is_none()
        && s.resync_done.is_none()
}

/// Knot 1. The HA-state disagreement: the pool has HA enabled but this host
/// reads its local HA as disarmed (which blocks its xapi join, static-VDI
/// attach, and `xhad`). `None` on either side is unknown, never a knot: the
/// diagnosis must not invent one from an unreadable value.
fn ha_disagreement(local_armed: Option<bool>, pool_ha: Option<bool>) -> bool {
    local_armed == Some(false) && pool_ha == Some(true)
}

/// Everything the diagnosis gathered, once, read-only.
struct Diagnosis {
    storage: Option<DrbdStatus>, // None = drbdadm status unavailable
    heal: Option<crate::heal_state::HealState>, // Some = an auto-heal episode is active
    daemon_active: bool,
    pool_ha: Option<bool>,
    local_armed: Option<bool>,
    activating: Vec<String>,      // bare (host_-less) 'activating' VDI uuids
    sr_uuid: Option<String>,      // resolved twinstor SR uuid (None = unresolved)
    sr_recorded: bool, // true = from the recorded state file, false = name-label fallback
    sr_exists: bool,   // the resolved uuid actually resolves to an SR in XAPI
    peer_version: Option<String>, // peer daemon's advertised version (None = unreachable/unknown)
    client_net: ClientNet,
    reboot_guard: crate::reboot_drain::GuardState, // reboot-safety guard arming
    reboot_guard_unit_ok: Option<bool>, // installed unit is the correct one (None = unit file absent)
    lift_deadline_off: bool,            // ha.freeze_lift_deadline turned off in the config
    arbitrated: bool,
    ha_timeout: Option<u32>, // pool ha-config:timeout, else the effective xhad.conf value
    // pool ha-reboot-vm-on-internal-shutdown and twinstor's record (None = unreadable / no such field)
    internal_shutdown: Option<(bool, Option<bool>)>,
    // pool other-config:default_ha_timeout (None = unreadable, Some(None) = unset)
    default_ha_timeout: Option<Option<String>>,
    freeze_engaged: bool,
    // local.db ha_peers names the peer (None = unreadable)
    ha_peers_names_peer: Option<bool>,
    // fate-shared only: whether the peer address is on the gateway's network
    // (None = arbitrated, or nothing to compare)
    network_line: Option<String>,
    // the daemon's record of a hung kernel iSCSI target, still holding
    lio_hung: Option<crate::lio_hang::Marker>,
}

impl Diagnosis {
    fn ha_disagreement(&self) -> bool {
        ha_disagreement(self.local_armed, self.pool_ha)
    }
    fn any_knot(&self) -> bool {
        self.ha_disagreement() || !self.activating.is_empty()
    }
    fn quiescent(&self) -> Option<bool> {
        self.storage.as_ref().map(storage_quiescent)
    }
    /// The hard blocker (gate 1 or gate 2), if any, that makes a fix unsafe right
    /// now regardless of confirmation. `None` = the pool is in the safe state.
    fn fix_block_reason(&self) -> Option<String> {
        match self.quiescent() {
            Some(false) => {
                return Some(
                    "storage is still healing, so this is not a pure toolstack knot (gate 1)"
                        .into(),
                );
            }
            None => {
                return Some(
                    "storage state is unknown; drbdadm status did not answer (gate 1)".into(),
                );
            }
            Some(true) => {}
        }
        if let Some(h) = &self.heal {
            return Some(format!(
                "an auto-heal episode is in progress: {}, {} (gate 2)",
                h.stage, h.summary
            ));
        }
        // A fix goes through XAPI and the SR, which wait behind the stuck
        // target; it would hang or change nothing.
        if self.lio_hung.is_some() {
            return Some(
                "this host's kernel iSCSI target is hung; reboot this host first (gate 3)".into(),
            );
        }
        None
    }
}

async fn daemon_active() -> bool {
    tokio::process::Command::new("systemctl")
        .args(["is-active", "--quiet", "twinstor"])
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

async fn diagnose(config: &Config) -> Diagnosis {
    let drbd = DrbdController::new(config);
    let storage = drbd.status().await.ok();
    let heal = crate::heal_state::read();
    let daemon = daemon_active().await;
    let pool_ha = crate::xapi::is_ha_enabled().await;
    let local_armed = crate::xapi::local_ha_armed();
    let sr_uuid = crate::xapi::twinstor_sr_uuid().await;
    // Was it resolved from the recorded state file, or the name-label fallback?
    let sr_recorded = crate::xapi::read_recorded_sr_uuid().is_some();
    // Verify the resolved uuid still names a real SR (a stale recorded uuid resolves
    // here but does not exist; don't print it as if it's live).
    let sr_exists = match &sr_uuid {
        Some(u) => crate::xapi::sr_uuid_exists(u).await,
        None => false,
    };
    let activating = match &sr_uuid {
        Some(sr) if sr_exists => crate::xapi::bare_activating_vdis(sr)
            .await
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let (_, _, peer_version) = crate::xapi::peer_daemon_alive(&config.node.peer).await;
    let client_net = client_net(&config.node.peer).await;
    let reboot_guard = crate::reboot_drain::reboot_guard_state(config).await;
    let reboot_guard_unit_ok = crate::reboot_drain::reboot_guard_unit_ok();
    let arbitrated = is_arbitrated().await;
    let ha_timeout = match crate::xapi::pool_ha_timeout().await {
        Some(t) => Some(t),
        None => crate::setup::effective_xha_timeout(),
    };
    let internal_shutdown = crate::xapi::pool_internal_shutdown_policy().await;
    let default_ha_timeout = crate::xapi::pool_default_ha_timeout()
        .await
        .map(|(current, _)| current);
    // Freeze mode engaged for the pair, by the daemon's own rule.
    let freeze_engaged = crate::state_machine::fs_freeze_engaged(
        arbitrated,
        &crate::state_machine::fs_freeze_off_marker(),
        &crate::state_machine::peer_fs_freeze_record(),
    );
    let ha_peers_names_peer = match crate::xapi::host_uuid(&config.node.peer).await {
        Some(peer_uuid) => std::fs::read_to_string("/var/lib/xcp/local.db")
            .ok()
            .and_then(|db| crate::mgmt_reach::ha_peers_names(&db, &peer_uuid)),
        None => None,
    };
    // Fate-shared mode is safe only where the peer and the gateway share a
    // network; a pool set up otherwise keeps running, so say it here.
    let network_line = if arbitrated {
        None
    } else {
        let peer = config.network.peer_address;
        let fate = crate::layout::observe_gateway_fate(peer).await;
        crate::layout::doctor_line(peer, &fate, WARN)
    };
    Diagnosis {
        lio_hung: crate::lio_hang::live_marker(),
        network_line,
        ha_peers_names_peer,
        storage,
        heal,
        daemon_active: daemon,
        pool_ha,
        local_armed,
        activating,
        sr_uuid,
        sr_recorded,
        sr_exists,
        peer_version,
        client_net,
        reboot_guard,
        reboot_guard_unit_ok,
        lift_deadline_off: !config.ha.freeze_lift_deadline,
        arbitrated,
        ha_timeout,
        internal_shutdown,
        default_ha_timeout,
        freeze_engaged,
    }
}

/// XAPI's built-in HA timeout, used by an enable without `ha-config:timeout`
/// when the pool has no `default_ha_timeout`.
const XAPI_BUILTIN_HA_TIMEOUT: u32 = 60;

/// What this host pings to tell whether it still reaches the client network,
/// and whether it answers now.
#[derive(Clone, Default)]
struct ClientNet {
    gateway: Option<String>,
    gateway_answers: bool,
    /// Other fence-peer ping targets are configured.
    extra_targets: bool,
    /// The client probes, each with why it fails the check a new list gets
    /// (`None`: it passes, so it answers).
    probes: Vec<(String, Option<String>)>,
    /// The probes were checked against the pool database, not only pinged.
    checked_against_pool: bool,
    /// The daemon saw the client network answer earlier since boot: what
    /// is silent now is an outage, not a gateway that never answers.
    answered_earlier: bool,
    /// Whether the peer holds the same probe list (`None`: no direct link
    /// to learn it on).
    agreement: Option<crate::client_probe::Agreement>,
    peer: String,
}

async fn client_net(peer: &str) -> ClientNet {
    let gateway = crate::setup::detect_default_gateway().await;
    let gateway_answers = match &gateway {
        Some(gw) => crate::setup::answers_ping(gw).await,
        None => false,
    };
    let extra_targets = tokio::fs::read_to_string(crate::setup::PING_TARGETS_PATH)
        .await
        .is_ok_and(|t| !crate::setup::parse_ping_targets(&t).is_empty());
    let (checked, checked_against_pool) =
        crate::client_probe::check_stored(&crate::client_probe::local()).await;
    let status = std::fs::read_to_string(crate::state_machine::CLIENT_NET_STATUS_PATH.as_str())
        .unwrap_or_default();
    let answered_earlier = matches!(
        crate::state_machine::client_net_state(&status, crate::heal_state::unix_now()),
        crate::state_machine::ClientNetState::Ok | crate::state_machine::ClientNetState::NoAnswer
    );
    ClientNet {
        gateway,
        gateway_answers,
        extra_targets,
        probes: checked
            .into_iter()
            .map(|(p, why)| (p.to_string(), why))
            .collect(),
        checked_against_pool,
        answered_earlier,
        agreement: crate::client_probe::peer_agreement().await,
        peer: peer.to_string(),
    }
}

/// The doctor lines for the client network: what stands for it, whether it
/// answers, and whether the peer reads it from the same addresses. A
/// reading nothing answers is a warning. When it never answered, the
/// warning says what that costs in this mode, with the remedy; when the
/// daemon saw it answer earlier since boot it is an outage, and says only
/// that.
fn client_net_advice(c: &ClientNet, arbitrated: bool) -> String {
    let any_probe_answers = c.probes.iter().any(|(_, why)| why.is_none());
    let mut lines: Vec<String> = Vec::new();
    for (probe, why) in &c.probes {
        lines.push(match why.as_deref() {
            None => format!("client probe: {probe} answers ping"),
            Some(why) if why == crate::state_machine::PROBE_SILENT_WHY => {
                format!("client probe: {WARN} {probe} does not answer ping")
            }
            Some(why) => format!(
                "client probe: {WARN} {probe} cannot stand for the client network: {why}. Set \
                 another address on both hosts with `twinstor client-probe set`."
            ),
        });
    }
    if !c.probes.is_empty() && !c.checked_against_pool {
        lines.push(
            "             the pool database did not answer: the client probe was only pinged"
                .to_string(),
        );
    }
    lines.push(match &c.gateway {
        None => "gateway:     no default route on this host".to_string(),
        Some(gw) if c.gateway_answers => format!("gateway:     {gw} answers ping"),
        Some(gw) if any_probe_answers => format!(
            "gateway:     {gw} does not answer ping; the client probe stands for the client \
             network"
        ),
        Some(gw) if c.answered_earlier => format!(
            "gateway:     {WARN} {gw} does not answer ping now; the client network answered \
             earlier since boot, so this is an outage, or this host is cut off from it"
        ),
        Some(gw) if c.probes.is_empty() => format!(
            "gateway:     {WARN} {} {}",
            crate::setup::gateway_silent_text(gw, arbitrated, !c.extra_targets),
            crate::setup::GATEWAY_SILENT_REMEDY
        ),
        Some(gw) => format!(
            "gateway:     {WARN} the default gateway ({gw}) does not answer ping from this host \
             either. {} {}",
            crate::setup::gateway_silent_mode_cost(arbitrated, true),
            crate::setup::PROBE_SILENT_REMEDY
        ),
    });
    // The peer's list matters when this host has one, or when the peer has
    // one that this host lacks.
    let differs = matches!(
        c.agreement,
        Some(crate::client_probe::Agreement::Differs(_))
    );
    if !c.probes.is_empty() || differs {
        let local: Vec<std::net::Ipv4Addr> = c
            .probes
            .iter()
            .filter_map(|(p, _)| p.parse().ok())
            .collect();
        let (warn, text) =
            crate::client_probe::agreement_text(c.agreement.as_ref(), &local, &c.peer);
        lines.push(if warn {
            format!("             {WARN} {text}")
        } else {
            format!("             {text}")
        });
    }
    if c.probes.len() == 1 {
        lines.push(crate::render::wrap_after(
            "             ",
            crate::client_probe::single_probe_cost(arbitrated),
        ));
    }
    lines.join("\n")
}

/// The doctor line for the pool's `other-config:default_ha_timeout`, which a
/// `pool-ha-enable` without `ha-config:timeout` uses (else XAPI's 60 s).
/// `current` is `None` when unreadable, `Some(None)` when unset; `in_effect` is
/// the timeout the pool runs with now; `recommended` is the mode's value
/// (`setup::ha_timeout_secs`). The advice never steers the default below
/// `recommended`: a running timeout below it is the thing to raise, not a
/// value to keep.
fn default_ha_timeout_advice(
    current: Option<Option<&str>>,
    in_effect: u32,
    recommended: u32,
) -> String {
    let key = crate::xapi::DEFAULT_HA_TIMEOUT_KEY;
    let fix = |secs: u32| format!("xe pool-param-set uuid=<pool> other-config:{key}={secs}");
    let current = match current {
        None => {
            return "default HA timeout: unknown (could not read the pool's other-config)"
                .to_string();
        }
        Some(c) => c.map(str::trim),
    };
    // What a bare enable would use; None = a value XAPI cannot read as seconds.
    let bare = match current {
        None => Some(XAPI_BUILTIN_HA_TIMEOUT),
        Some(v) => v.parse::<u32>().ok(),
    };
    let shown = match current {
        None => "not set".to_string(),
        Some(v) => format!("{v}s"),
    };
    if in_effect < recommended {
        // The pool runs below the mode's value: never advise keeping that.
        return match bare {
            Some(b) if b >= recommended => format!(
                "default HA timeout: {b}s (fine: at or above the {recommended}s this mode \
                 wants). The pool's running {in_effect}s is the value to raise, to \
                 {recommended}s at the next HA enable."
            ),
            _ => format!(
                "default HA timeout: {WARN} {shown}, and the pool runs {in_effect}s: both are \
                 below the {recommended}s this mode wants. Set the default: {}; and raise the \
                 running timeout at the next HA enable (ha-config:timeout={recommended}).",
                fix(recommended)
            ),
        };
    }
    match (current, bare) {
        (None, _) => format!(
            "default HA timeout: {WARN} not set: an HA enable without ha-config:timeout (by hand \
             or from Xen Orchestra) would use XAPI's {XAPI_BUILTIN_HA_TIMEOUT} s instead of the \
             pool's {in_effect}s. To keep {in_effect}s: {}",
            fix(in_effect)
        ),
        (Some(_), Some(b)) if b == in_effect => {
            format!("default HA timeout: {in_effect}s (a bare HA enable keeps it)")
        }
        (Some(v), _) => format!(
            "default HA timeout: {WARN} {v}s, while the pool runs {in_effect}s: an HA enable \
             without ha-config:timeout would switch to {v}s. To keep {in_effect}s: {}",
            fix(in_effect)
        ),
    }
}

/// The doctor line for the timeout pool HA runs with: `[warn]` when it is
/// below the mode's value. `t` is `None` when unreadable.
fn ha_timeout_line(t: Option<u32>, recommended: u32, sr: Option<&str>) -> String {
    match t {
        Some(t) if t < recommended => format!(
            "HA timeout:  {WARN} {t}s; {recommended}s recommended for this mode: a replication \
             split that heals within the timeout does not get a host rebooted by XHA (cost: a \
             slower VM failover on a real host death). In a maintenance window, from the pool \
             master: xe pool-ha-disable {}; xe pool-ha-enable heartbeat-sr-uuids={} \
             ha-config:timeout={recommended}",
            crate::state_machine::HA_DISABLE_BOUND,
            sr.unwrap_or("<twinstor SR uuid>")
        ),
        Some(t) => format!("HA timeout:  {t}s"),
        None => "HA timeout:  unknown (could not read it)".to_string(),
    }
}

/// The doctor line for `ha.freeze_lift_deadline`, shown only when it is off
/// (the default is on, and a line for a default would be noise).
fn lift_deadline_line(off: bool) -> Option<String> {
    off.then(|| {
        format!(
            "freeze lift deadline: {WARN} off (ha.freeze_lift_deadline = false). In fate-shared \
             mode, a host whose freeze budget ran out may resume its copy a few seconds before \
             pool HA resets it, which can leave both hosts waiting for an operator after a \
             whole-network outage. Remove the setting to turn it back on."
        )
    })
}

// Plain, portable status glyphs (doctor output must read on a wedged dom0).
const OK: &str = "[ ok ]";
const BAD: &str = "[FAIL]";
const WARN: &str = "[warn]";
/// The doctor line for local.db `ha_peers` while pool HA is on.
fn ha_peers_advice(names_peer: Option<bool>, sr: Option<&str>) -> String {
    match names_peer {
        Some(true) => "ha_peers:    names the peer".to_string(),
        Some(false) => format!(
            "ha_peers:    this host's local.db does not name the peer. A host that rejoins \
             heartbeat-first after a partition can then stay a second master. Cycle pool HA \
             once, from the pool master: xe pool-ha-disable {}; xe pool-ha-enable \
             heartbeat-sr-uuids={}",
            crate::state_machine::HA_DISABLE_BOUND,
            sr.unwrap_or("<twinstor SR uuid>")
        ),
        None => "ha_peers:    unknown (local.db or the peer's host record unreadable)".to_string(),
    }
}

/// The doctor line for the kernel iSCSI target: the daemon's hung-target
/// record, or that none holds.
fn lio_line(hung: Option<&crate::lio_hang::Marker>) -> String {
    match hung {
        None => format!("iscsi target: {OK} no hung kernel target thread recorded"),
        Some(m) => crate::render::wrap_after(
            "iscsi target: ",
            &format!(
                "{BAD} {} (its threads stuck since {}). {}",
                crate::lio_hang::HUNG_TEXT,
                crate::state_machine::unix_time_text(m.since_unix),
                crate::lio_hang::HUNG_ADVICE
            ),
        ),
    }
}

fn knot_mark(present: bool) -> &'static str {
    if present { BAD } else { OK }
}

fn ago(started_unix: u64) -> String {
    let secs = crate::heal_state::unix_now().saturating_sub(started_unix);
    if secs < 90 {
        format!("{secs}s ago")
    } else {
        format!("{}m ago", secs / 60)
    }
}

fn print_report(d: &Diagnosis) {
    println!("twinstor doctor: post-incident toolstack check\n");

    match &d.sr_uuid {
        Some(sr) => {
            let src = if d.sr_recorded {
                "recorded"
            } else {
                "name-label fallback"
            };
            if d.sr_exists {
                println!("twinstor SR: {sr} ({src})\n");
            } else {
                println!(
                    "twinstor SR: {sr} ({src}, but not found in XAPI, so it is stale; run `twinstor sr record`)\n"
                );
            }
        }
        None => println!("twinstor SR: unresolved (no recorded uuid, no name-label match)\n"),
    }

    let local_ver = env!("CARGO_PKG_VERSION");
    match &d.peer_version {
        Some(pv) if pv == local_ver => println!("versions:    local {local_ver}, peer {pv}\n"),
        Some(pv) => match crate::xapi::mixed_release_note(local_ver, pv) {
            Some(note) => println!(
                "versions:    local {local_ver}, peer {pv} (mixed releases: the peer runs {note})\n"
            ),
            None => println!(
                "versions:    local {local_ver}, peer {pv} (version skew: finish the rolling upgrade; both nodes should be on {local_ver})\n"
            ),
        },
        None => {
            println!("versions:    local {local_ver}, peer unknown (peer daemon unreachable)\n")
        }
    }

    println!("{}\n", client_net_advice(&d.client_net, d.arbitrated));

    println!("{}\n", lio_line(d.lio_hung.as_ref()));

    // Reboot-safety guard: arming, and whether the installed unit is the correct one
    // (a stale unit from a partial upgrade can look "armed" yet not fire at reboot).
    use crate::reboot_drain::GuardState;
    match d.reboot_guard {
        GuardState::Armed if d.reboot_guard_unit_ok == Some(false) => println!(
            "reboot guard: armed, but the installed unit looks stale (missing After=xapi.service \
             or has DefaultDependencies=no), so it may not fire on a real reboot. Reinstall from \
             the current bundle (./install.sh).\n"
        ),
        GuardState::Armed => println!("reboot guard: armed\n"),
        GuardState::OffByConfig => {
            println!("reboot guard: off (disabled in config; the drain proceeds immediately)\n")
        }
        GuardState::NotArmed => match d.reboot_guard_unit_ok {
            None => println!(
                "reboot guard: not installed; reinstall from the current bundle (./install.sh) to arm it.\n"
            ),
            Some(_) => println!(
                "reboot guard: not armed; arm it with: systemctl enable --now twinstor-reboot-drain.service\n"
            ),
        },
    }

    if let Some(line) = lift_deadline_line(d.lift_deadline_off) {
        println!("{line}\n");
    }

    if let Some(line) = &d.network_line {
        println!("{line}\n");
    }

    // HA timeout advice: a fate-shared split that does not heal within the XHA
    // timeout gets one host rebooted by XHA (see setup::ha_timeout_secs).
    let recommended = crate::setup::ha_timeout_secs(d.arbitrated);
    if d.pool_ha == Some(true) {
        println!(
            "{}\n",
            ha_timeout_line(d.ha_timeout, recommended, d.sr_uuid.as_deref())
        );
    }

    // XAPI demotes a returning ex-master through local.db ha_peers, written
    // only at an HA enable. Without the peer there, a heartbeat-first rejoin
    // can leave it a second master.
    if d.pool_ha == Some(true) {
        println!(
            "{}\n",
            ha_peers_advice(d.ha_peers_names_peer, d.sr_uuid.as_deref())
        );
    }

    let in_effect = d.ha_timeout.unwrap_or(recommended);
    println!(
        "{}\n",
        default_ha_timeout_advice(
            d.default_ha_timeout.as_ref().map(|v| v.as_deref()),
            in_effect,
            recommended
        )
    );

    // Fate-shared freeze mode wants the pool's ha-reboot-vm-on-internal-shutdown
    // off; the arbitrated stand-downs want it on (see
    // state_machine::internal_shutdown_action).
    if d.freeze_engaged {
        match d.internal_shutdown {
            Some((false, _)) => println!(
                "internal shutdown: pool HA does not restart a VM shut down from inside (ha-reboot-vm-on-internal-shutdown=false, as freeze mode wants)\n"
            ),
            Some((true, Some(true))) => println!(
                "internal shutdown: {WARN} pool ha-reboot-vm-on-internal-shutdown is on again (twinstor turned it off once and \
                 does not change it twice). With it on, guests a losing pool master stops can be restarted by HA on that \
                 host and left halted. To turn it off: xe pool-param-set uuid=<pool> ha-reboot-vm-on-internal-shutdown=false\n"
            ),
            Some((true, _)) => println!(
                "internal shutdown: {WARN} pool ha-reboot-vm-on-internal-shutdown is on; the pool master's daemon turns it off \
                 once (on the master, a minute after start). With it on, guests a losing pool master stops can be restarted \
                 by HA on that host and left halted.\n"
            ),
            None => println!(
                "internal shutdown: unknown (XAPI did not answer, or has no such setting)\n"
            ),
        }
    } else if d.arbitrated && matches!(d.internal_shutdown, Some((false, _))) {
        println!(
            "internal shutdown: {WARN} pool ha-reboot-vm-on-internal-shutdown is off on an arbitrated pool: the isolated \
             stand-downs stop their guests at the hypervisor and rely on pool HA to restart them on the peer, which it \
             then does not. Turn it on: xe pool-param-set uuid=<pool> ha-reboot-vm-on-internal-shutdown=true\n"
        );
    }

    println!("Knots (these block VM starts while storage is healthy):");
    let ha = d.ha_disagreement();
    println!(
        "  {} HA-state disagreement (pool HA on, this host disarmed)",
        knot_mark(ha)
    );
    if ha {
        println!(
            "       pool ha-enabled={:?}, this host ha-armed={:?}",
            d.pool_ha, d.local_armed
        );
    }
    let n = d.activating.len();
    println!(
        "  {} stale VDI 'activating' locks: {}",
        knot_mark(n > 0),
        if n > 0 {
            format!("{n} found")
        } else {
            "none".to_string()
        }
    );
    for u in &d.activating {
        println!("       {u}");
    }

    println!("\nSafety gates (a fix runs only when all pass):");
    match d.quiescent() {
        Some(true) => {
            println!("  {OK} storage quiescent (Connected, UpToDate/UpToDate, no resync)")
        }
        Some(false) => {
            println!("  {BAD} storage is not quiescent: it is healing, not a toolstack knot")
        }
        None => println!("  {WARN} storage state unknown (drbdadm status did not answer)"),
    }
    match &d.heal {
        None => println!("  {OK} no auto-heal episode in progress"),
        Some(h) => println!(
            "  {BAD} auto-heal in progress: {}, {} (since {})",
            h.stage,
            h.summary,
            ago(h.started_unix)
        ),
    }
    if d.daemon_active {
        println!("  {OK} daemon running: it clears these on its own; prefer letting it");
    } else {
        println!(
            "  {WARN} daemon not running (masked/stopped): auto-heal will not act; this is the fallback case"
        );
    }

    println!();
    if d.lio_hung.is_some() {
        println!(
            "Verdict: this host's kernel iSCSI target is hung (see iscsi target above); reboot \
             this host first, the toolstack checks wait for it."
        );
        return;
    }
    if !d.any_knot() {
        println!("Verdict: no toolstack knot detected. Nothing to do.");
        return;
    }
    match d.fix_block_reason() {
        Some(reason) => {
            println!("Verdict: a knot is present, but a fix is not safe right now:");
            println!("         {reason}.");
            println!("         Let the automatic path run and re-check with `twinstor doctor`.");
        }
        None => {
            println!(
                "Verdict: a toolstack knot is present and the pool is in the safe state to clear it."
            );
            if d.daemon_active {
                println!(
                    "         The daemon is running and normally clears these itself; give it a few"
                );
                println!(
                    "         minutes first. If it persists, `twinstor doctor --fix` clears it (with confirmation)."
                );
            } else {
                println!(
                    "         The daemon is not running, so `twinstor doctor --fix` is the way to clear it (with confirmation)."
                );
            }
        }
    }
}

/// `twinstor doctor`: diagnose the post-incident toolstack knots and, with
/// `fix`, clear them behind the safety gates (confirm-first).
pub async fn run(config: Arc<Config>, fix: bool) -> Result<()> {
    let d = diagnose(&config).await;
    print_report(&d);
    if fix {
        fix_knots(&config, &d).await?;
    }
    Ok(())
}

async fn recheck_activating() -> Vec<String> {
    match crate::xapi::twinstor_sr_uuid().await {
        Some(sr) => crate::xapi::bare_activating_vdis(&sr)
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    }
}

/// Arbitrated pools carry a direct-link peer file; fate-shared do not. The HA
/// timeout differs (`setup::ha_timeout_secs`: 90 arbitrated / 120 fate-shared).
/// The file's existence decides, the same way the daemon decides its mode, so
/// doctor never judges a pool by the other mode's rules.
async fn is_arbitrated() -> bool {
    tokio::fs::try_exists(crate::setup::DIRECT_PEER_PATH)
        .await
        .unwrap_or(false)
}

async fn fix_knots(config: &Config, d: &Diagnosis) -> Result<()> {
    if !d.any_knot() {
        println!("\nNothing to fix.");
        return Ok(());
    }
    // Gate 4 precondition: confirmation requires a terminal. --fix is not
    // scriptable on purpose; the human check is part of the safety.
    if !crate::wizard::stdin_is_tty() {
        anyhow::bail!(
            "--fix needs an interactive terminal so you can confirm each action; \
             it is intentionally not scriptable. Run it directly, or follow the \
             manual runbook (FAQ: \"Storage is healthy but VMs will not start\")."
        );
    }
    // Gates 1 and 2: hard blockers, independent of any confirmation.
    if let Some(reason) = d.fix_block_reason() {
        println!("\nRefusing to fix: {reason}.");
        println!("Let the automatic path run and re-check with `twinstor doctor`.");
        return Ok(());
    }

    let mut acted = false;
    // Knot 2 first (cheap, common, daemon-owned): stale activating locks.
    if !d.activating.is_empty() {
        acted |= fix_activating_locks(d).await?;
    }
    // Knot 1: the HA-state disagreement, which the daemon does not touch.
    if d.ha_disagreement() {
        acted |= fix_ha_disagreement().await?;
    }

    if acted {
        println!("\nDone. Re-run `twinstor doctor` to confirm it is clear, then start your VMs.");
    } else {
        println!("\nNo changes made.");
    }
    let _ = config; // reserved for future per-knot config needs
    Ok(())
}

async fn fix_activating_locks(d: &Diagnosis) -> Result<bool> {
    println!(
        "\n-- stale VDI 'activating' locks: {} found --",
        d.activating.len()
    );
    // Gates 5 and 3: the running daemon sweeps these itself. Watch first, so we
    // never race a sweep that is already underway.
    if d.daemon_active {
        println!(
            "The daemon is running and clears these on its own. Watching for {STABLE_SECS}s to \
             be sure it is not already doing so..."
        );
        tokio::time::sleep(Duration::from_secs(STABLE_SECS)).await;
        let now = recheck_activating().await;
        if now.len() < d.activating.len() {
            println!(
                "The daemon is clearing them ({} -> {}). Letting it finish; re-check with \
                 `twinstor doctor`.",
                d.activating.len(),
                now.len()
            );
            return Ok(false);
        }
        println!(
            "Unchanged after {STABLE_SECS}s: the daemon is not clearing them; safe to step in."
        );
    }
    if !crate::wizard::ask_yes_no(
        &format!(
            "Clear {} stale 'activating' lock(s) via XenAPI now? (only the bare, half-acquired locks)",
            d.activating.len()
        ),
        false,
    )? {
        println!("Skipped.");
        return Ok(false);
    }
    let mut cleared = 0usize;
    for u in &d.activating {
        if crate::xapi::clear_activating_lock(u).await {
            println!("  cleared {u}");
            cleared += 1;
        } else {
            println!("  Failed to clear {u} (it may have resolved, or needs manual attention)");
        }
    }
    println!("Cleared {cleared}/{} lock(s).", d.activating.len());
    Ok(cleared > 0)
}

async fn fix_ha_disagreement() -> Result<bool> {
    println!("\n-- HA-state disagreement (pool HA on, this host disarmed) --");
    println!(
        "The daemon does not auto-fix this (cycling pool HA is disruptive and pool-wide). \
         The reset must run from the pool master; a host-level toolstack restart does not clear it."
    );
    let sr = crate::xapi::twinstor_sr_uuid()
        .await
        .context("cannot find the twinstor SR to re-enable HA against")?;
    // Keep the pool's configured timeout; a pool without one gets the mode's.
    let timeout = match crate::xapi::pool_ha_timeout().await {
        Some(t) => t,
        None => crate::setup::ha_timeout_secs(is_arbitrated().await),
    };

    let on_master = crate::xapi::is_pool_master_resilient().await == Some(true);
    if !on_master {
        println!(
            "Note: this host is not the pool master. The reset proxies to the master via xe, \
             which usually works, but if this host's xe is in emergency mode it will fail; \
             then run the two commands below on the master."
        );
    }
    println!("Plan (issued against the pool master):");
    println!("  xe pool-ha-disable");
    println!("  {}", crate::state_machine::HA_DISABLE_BOUND);
    println!("  xe pool-ha-enable heartbeat-sr-uuids={sr} ha-config:timeout={timeout}");
    if !crate::wizard::ask_yes_no(
        "Reset pool HA now? VMs keep running; HA protection drops for the few seconds of the cycle",
        false,
    )? {
        println!("Skipped.");
        return Ok(false);
    }

    if let Err(e) = crate::cmd::run_cmd_for("xe", &["pool-ha-disable"], 90).await {
        println!("  pool-ha-disable failed: {e}");
        println!("{}", ha_disable_unfinished_advice(&sr, timeout));
        return Ok(false);
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    if let Err(e) = crate::cmd::run_cmd_for(
        "xe",
        &[
            "pool-ha-enable",
            &format!("heartbeat-sr-uuids={sr}"),
            &format!("ha-config:timeout={timeout}"),
        ],
        120,
    )
    .await
    {
        println!("  pool-ha-enable failed: {e}");
        println!("  HA is now disabled pool-wide. Re-enable it from the master:");
        println!("    xe pool-ha-enable heartbeat-sr-uuids={sr} ha-config:timeout={timeout}");
        return Ok(false);
    }
    println!("Pool HA reset issued (timeout {timeout}s).");
    Ok(true)
}

/// What to do when `doctor --fix`'s pool HA disable returned an error or no
/// answer. A disable that got no answer is still pending on the master: it
/// waits for a host's HA daemon that does not answer, and running it again
/// does not help; a toolstack restart on the master ends it with pool HA off.
/// A refusal from a host whose xe is in emergency mode needs the same steps
/// run on the master.
fn ha_disable_unfinished_advice(sr: &str, timeout: u32) -> String {
    format!(
        "  Do not run the disable again. If it got no answer, it is still pending on the pool \
         master: run 'xe-toolstack-restart' on the pool master, which ends it and leaves pool \
         HA off ('xe pool-list params=ha-enabled' reads false). If it was refused at once \
         (this host's xe in emergency mode), run 'xe pool-ha-disable' on the pool master \
         instead, with the same toolstack restart there if it does not return within 2 \
         minutes. Then, on the pool master:\n    xe pool-ha-enable heartbeat-sr-uuids={sr} \
         ha-config:timeout={timeout}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drbd::{Replication, Role};

    #[test]
    fn an_unfinished_pool_ha_disable_is_ended_by_a_toolstack_restart_on_the_master() {
        let a = ha_disable_unfinished_advice("sr-1", 120);
        assert!(a.contains("Do not run the disable again"), "{a}");
        let r = a.find("'xe-toolstack-restart' on the pool master").unwrap();
        let e = a
            .find("xe pool-ha-enable heartbeat-sr-uuids=sr-1 ha-config:timeout=120")
            .unwrap();
        assert!(r < e, "{a}");
        assert!(!a.contains("host-emergency-ha-disable"), "{a}");
    }

    #[test]
    fn the_lift_deadline_is_listed_only_when_off() {
        assert_eq!(lift_deadline_line(false), None);
        let off = lift_deadline_line(true).unwrap();
        assert!(off.contains("ha.freeze_lift_deadline = false"), "{off}");
    }

    #[test]
    fn ha_peers_advice_names_the_remedy() {
        assert!(ha_peers_advice(Some(true), None).contains("names the peer"));
        let missing = ha_peers_advice(Some(false), Some("sr-1"));
        assert!(missing.contains("xe pool-ha-enable heartbeat-sr-uuids=sr-1"));
        assert!(ha_peers_advice(None, None).contains("unknown"));
    }

    #[test]
    fn default_ha_timeout_advice_names_the_value_a_bare_enable_would_use() {
        // Pool at or above the mode's value, default absent or below: a bare
        // enable would lower it, so keep the running value.
        let unset = default_ha_timeout_advice(Some(None), 120, 120);
        assert!(unset.contains(WARN) && unset.contains("60 s"));
        assert!(unset.contains("other-config:default_ha_timeout=120"));
        let same = default_ha_timeout_advice(Some(Some("120")), 120, 120);
        assert!(!same.contains(WARN), "{same}");
        let other = default_ha_timeout_advice(Some(Some("60")), 90, 90);
        assert!(other.contains(WARN) && other.contains("switch to 60s"));
        assert!(other.contains("other-config:default_ha_timeout=90"));
        // Pool above the mode's value: keeping it is still advised.
        let above = default_ha_timeout_advice(Some(Some("90")), 150, 90);
        assert!(above.contains(WARN) && above.contains("default_ha_timeout=150"));
        assert!(default_ha_timeout_advice(None, 90, 90).contains("unknown"));
        assert!(default_ha_timeout_advice(None, 20, 90).contains("unknown"));
    }

    #[test]
    fn default_ha_timeout_advice_never_steers_below_the_mode_value() {
        // The rig case: HA runs 20 s, the default is 90 s (arbitrated). The
        // default is fine; the running timeout is what to raise.
        let fine = default_ha_timeout_advice(Some(Some("90")), 20, 90);
        assert!(!fine.contains(WARN), "{fine}");
        assert!(
            fine.contains("fine") && fine.contains("running 20s"),
            "{fine}"
        );
        assert!(!fine.contains("default_ha_timeout=20"), "{fine}");
        let higher = default_ha_timeout_advice(Some(Some("120")), 20, 90);
        assert!(!higher.contains(WARN), "{higher}");
        // Both below: the mode's value for both.
        let both = default_ha_timeout_advice(Some(Some("20")), 20, 90);
        assert!(both.contains(WARN) && both.contains("both"), "{both}");
        assert!(both.contains("default_ha_timeout=90"), "{both}");
        assert!(both.contains("ha-config:timeout=90"), "{both}");
        let below_other = default_ha_timeout_advice(Some(Some("30")), 60, 120);
        assert!(
            below_other.contains("default_ha_timeout=120"),
            "{below_other}"
        );
        assert!(
            !below_other.contains("default_ha_timeout=60"),
            "{below_other}"
        );
        // Unset means XAPI's 60 s, below either mode's value.
        let unset = default_ha_timeout_advice(Some(None), 20, 90);
        assert!(unset.contains(WARN) && unset.contains("not set"), "{unset}");
        assert!(unset.contains("default_ha_timeout=90"), "{unset}");
        // A value XAPI cannot read as seconds is not trusted as fine.
        let junk = default_ha_timeout_advice(Some(Some("abc")), 20, 90);
        assert!(junk.contains(WARN) && junk.contains("default_ha_timeout=90"));
    }

    #[test]
    fn ha_timeout_line_warns_below_the_mode_value() {
        let low = ha_timeout_line(Some(20), 90, Some("sr-1"));
        assert!(low.contains(WARN) && low.contains("20s"), "{low}");
        assert!(low.contains("heartbeat-sr-uuids=sr-1 ha-config:timeout=90"));
        let ok = ha_timeout_line(Some(90), 90, None);
        assert_eq!(ok, "HA timeout:  90s");
        let above = ha_timeout_line(Some(150), 120, None);
        assert!(!above.contains(WARN));
        assert!(ha_timeout_line(None, 90, None).contains("unknown"));
    }

    #[test]
    fn client_net_advice_warns_on_a_silent_gateway() {
        let mut c = ClientNet {
            gateway: Some("192.0.2.1".into()),
            gateway_answers: true,
            peer: "node-b".into(),
            ..ClientNet::default()
        };
        assert_eq!(
            client_net_advice(&c, true),
            "gateway:     192.0.2.1 answers ping"
        );
        c.gateway_answers = false;
        let arb = client_net_advice(&c, true);
        assert!(arb.contains(WARN) && arb.contains("switch outage"), "{arb}");
        assert!(arb.contains("Allow ICMP echo from both hosts"), "{arb}");
        assert!(arb.contains("twinstor client-probe set"), "{arb}");
        // A ping target does not do it, and the text says so.
        assert!(
            arb.contains("A ping target is not used for this check"),
            "{arb}"
        );
        let fs = client_net_advice(&c, false);
        assert!(fs.contains(WARN) && !fs.contains("switch outage"), "{fs}");
        // The daemon saw it answer earlier since boot: an outage, without
        // the cost of a gateway that never answers or its remedy.
        c.answered_earlier = true;
        let outage = client_net_advice(&c, true);
        assert!(
            outage.contains(WARN) && outage.contains("answered"),
            "{outage}"
        );
        assert!(!outage.contains("Without an answer"), "{outage}");
        assert!(!outage.contains("client-probe set"), "{outage}");
        c.gateway = None;
        assert!(!client_net_advice(&c, true).contains(WARN));
    }

    #[test]
    fn client_net_advice_shows_the_probe_and_the_peer_list() {
        use crate::client_probe::Agreement;
        let mut c = ClientNet {
            gateway: Some("192.0.2.1".into()),
            gateway_answers: false,
            probes: vec![("192.0.2.10".into(), None), ("192.0.2.11".into(), None)],
            checked_against_pool: true,
            agreement: Some(Agreement::Same),
            peer: "node-b".into(),
            ..ClientNet::default()
        };
        // A probe that answers stands for the silent gateway: no warning.
        let ok = client_net_advice(&c, true);
        assert!(!ok.contains(WARN), "{ok}");
        assert!(ok.contains("client probe: 192.0.2.10 answers ping"), "{ok}");
        assert!(
            ok.contains("the client probe stands for the client network"),
            "{ok}"
        );
        assert!(ok.contains("node-b holds the same list"), "{ok}");
        assert!(!ok.contains("With one address only"), "{ok}");
        // The peer holds another list, or none: it is named.
        c.agreement = Some(Agreement::Differs("192.0.2.12".into()));
        let differs = client_net_advice(&c, true);
        assert!(
            differs.contains(WARN)
                && differs.contains("another list (192.0.2.12)")
                && differs.contains("neither acts"),
            "{differs}"
        );
        // One address is a single point of failure, and it is said.
        c.agreement = Some(Agreement::Same);
        c.probes.truncate(1);
        let one = client_net_advice(&c, true);
        assert!(one.contains("With one address only"), "{one}");
        // Wrapped under the column the other lines' text starts in.
        let note: Vec<&str> = one
            .lines()
            .skip_while(|l| !l.contains("With one address only"))
            .collect();
        assert!(note.len() > 1, "{one}");
        assert!(
            note.iter()
                .all(|l| l.chars().count() <= 80 && l.starts_with("             ")),
            "{one}"
        );
        // A stored address that no longer passes the check: why, and what
        // to do (the second host keeps the first one's list unconfirmed).
        c.probes = vec![(
            "192.0.2.10".into(),
            Some("it is on xenbr1, not on the gateway's network (xenbr0)".into()),
        )];
        let refused = client_net_advice(&c, true);
        assert!(
            refused.contains(WARN) && refused.contains("it is on xenbr1"),
            "{refused}"
        );
        // Nothing answers: the cost with a probe set (no host is stopped),
        // and the probe remedy.
        c.probes = vec![(
            "192.0.2.10".into(),
            Some(crate::state_machine::PROBE_SILENT_WHY.into()),
        )];
        let silent = client_net_advice(&c, true);
        assert!(
            silent.contains("192.0.2.10 does not answer ping"),
            "{silent}"
        );
        assert!(silent.contains("switch outage"), "{silent}");
        assert!(!silent.contains("taken for isolated"), "{silent}");
        assert!(silent.contains("twinstor client-probe show"), "{silent}");
        // The pool database did not answer: said, not hidden.
        c.checked_against_pool = false;
        assert!(client_net_advice(&c, true).contains("was only pinged"));
        c.checked_against_pool = true;
        // Fate-shared: the lists are not compared, and it says so.
        c.agreement = None;
        assert!(client_net_advice(&c, false).contains("not compared with node-b"));
        // No probe here, but the peer has one: the mismatch is shown.
        c.probes.clear();
        c.gateway_answers = true;
        c.agreement = Some(Agreement::Differs("192.0.2.12".into()));
        assert!(client_net_advice(&c, true).contains(WARN));
        c.agreement = Some(Agreement::Same);
        assert_eq!(
            client_net_advice(&c, true),
            "gateway:     192.0.2.1 answers ping"
        );
    }

    fn healthy() -> DrbdStatus {
        DrbdStatus {
            role: Role::Primary,
            peer_role: Some(Role::Primary),
            connection: ConnectionState::Connected,
            disk: DiskState::UpToDate,
            peer_disk: Some(DiskState::UpToDate),
            suspended_user: false,
            suspended_fencing: false,
            suspended_any: false,
            replication: None,
            resync_done: None,
        }
    }

    #[test]
    fn quiescent_requires_connected_uptodate_and_no_resync() {
        assert!(storage_quiescent(&healthy()));
        // Mid-resync is not quiescent: the daemon is busy, gate 1 must block.
        let mut s = healthy();
        s.replication = Some(Replication::SyncTarget);
        s.resync_done = Some(72.0);
        assert!(!storage_quiescent(&s));
        // Not connected, or peer not UpToDate: not quiescent.
        let mut s = healthy();
        s.connection = ConnectionState::Connecting;
        assert!(!storage_quiescent(&s));
        let mut s = healthy();
        s.peer_disk = Some(DiskState::Inconsistent);
        assert!(!storage_quiescent(&s));
    }

    #[test]
    fn ha_disagreement_only_when_pool_on_and_host_disarmed() {
        assert!(ha_disagreement(Some(false), Some(true))); // the knot
        assert!(!ha_disagreement(Some(true), Some(true))); // host armed: fine
        assert!(!ha_disagreement(Some(false), Some(false))); // pool HA off: not the knot
        assert!(!ha_disagreement(None, Some(true))); // unknown host: never a knot
        assert!(!ha_disagreement(Some(false), None)); // unknown pool: never a knot
    }

    #[test]
    fn fix_blocked_while_healing_or_mid_episode() {
        let base = Diagnosis {
            lio_hung: None,
            network_line: None,
            ha_peers_names_peer: None,
            storage: Some(healthy()),
            heal: None,
            daemon_active: false,
            pool_ha: Some(true),
            local_armed: Some(false),
            activating: vec![],
            sr_uuid: None,
            sr_recorded: false,
            sr_exists: false,
            peer_version: None,
            client_net: ClientNet::default(),
            reboot_guard: crate::reboot_drain::GuardState::Armed,
            reboot_guard_unit_ok: Some(true),
            lift_deadline_off: false,
            arbitrated: false,
            ha_timeout: Some(120),
            internal_shutdown: None,
            default_ha_timeout: None,
            freeze_engaged: false,
        };
        // Quiescent, no episode, and a real knot: safe to fix (no blocker).
        assert!(base.any_knot());
        assert!(base.fix_block_reason().is_none());
        // Storage healing: blocked (gate 1).
        let mut d = Diagnosis {
            storage: Some(healthy()),
            ..cloneish(&base)
        };
        d.storage.as_mut().unwrap().replication = Some(Replication::SyncSource);
        assert!(d.fix_block_reason().unwrap().contains("gate 1"));
        // Unknown storage: blocked (gate 1).
        let d = Diagnosis {
            storage: None,
            ..cloneish(&base)
        };
        assert!(d.fix_block_reason().unwrap().contains("gate 1"));
        // Heal episode active: blocked (gate 2).
        let d = Diagnosis {
            heal: Some(crate::heal_state::HealState {
                stage: "survivor_keep".into(),
                summary: "waiting for peer".into(),
                next: None,
                attempts: 0,
                restarts: 0,
                holds: 0,
                started_unix: 100,
                updated_unix: 200,
            }),
            ..cloneish(&base)
        };
        assert!(d.fix_block_reason().unwrap().contains("gate 2"));
        // A hung kernel target: blocked (gate 3), and the line says so.
        let hung = crate::lio_hang::Marker {
            since_unix: 100,
            evidence: "stacks".into(),
            login_timeouts: false,
            threads: vec![(1, "iscsi_trx".into())],
        };
        let d = Diagnosis {
            lio_hung: Some(hung.clone()),
            ..cloneish(&base)
        };
        assert!(d.fix_block_reason().unwrap().contains("gate 3"));
        let line = lio_line(Some(&hung));
        assert!(line.contains("[FAIL] the kernel's iSCSI target on this host is hung"));
        assert!(line.lines().all(|l| l.chars().count() <= 80));
        assert!(lio_line(None).contains("[ ok ]"));
    }

    // DrbdStatus/HealState aren't Clone; rebuild the parts the tests vary.
    fn cloneish(b: &Diagnosis) -> Diagnosis {
        Diagnosis {
            lio_hung: b.lio_hung.clone(),
            network_line: b.network_line.clone(),
            ha_peers_names_peer: b.ha_peers_names_peer,
            storage: b.storage.as_ref().map(|_| healthy()),
            heal: None,
            daemon_active: b.daemon_active,
            pool_ha: b.pool_ha,
            local_armed: b.local_armed,
            activating: b.activating.clone(),
            sr_uuid: b.sr_uuid.clone(),
            sr_recorded: b.sr_recorded,
            sr_exists: b.sr_exists,
            peer_version: b.peer_version.clone(),
            client_net: b.client_net.clone(),
            reboot_guard: b.reboot_guard,
            reboot_guard_unit_ok: b.reboot_guard_unit_ok,
            lift_deadline_off: b.lift_deadline_off,
            arbitrated: b.arbitrated,
            ha_timeout: b.ha_timeout,
            internal_shutdown: b.internal_shutdown,
            default_ha_timeout: b.default_ha_timeout.clone(),
            freeze_engaged: b.freeze_engaged,
        }
    }
}
