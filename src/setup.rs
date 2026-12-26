use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::cmd::{cmd_output, run_cmd, run_cmd_quiet};

const CONFIG_DIR: &str = "/etc/twinstor";
const CONFIG_PATH: &str = "/etc/twinstor/twinstor.toml";
pub(crate) const PING_TARGETS_PATH: &str = "/etc/twinstor/ping-targets";
pub(crate) const DIRECT_PEER_PATH: &str = "/etc/twinstor/direct-peer";

/// Parse the ping-targets file the same way the fence-peer handler's shell
/// loop does: one entry per line, `#` comments, whitespace stripped. Shared
/// by the daemon's tiebreaker-health monitor and `twinstor status` so the
/// probe set they report is the set the handler would use.
pub(crate) fn parse_ping_targets(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim().replace(' ', ""))
        .filter(|l| !l.is_empty())
        .collect()
}

/// Format version of the generated DRBD resource file, stamped into its
/// header at setup time. Bump whenever the generated .res content changes
/// semantically, so an upgraded binary can tell a stale resource file from a
/// current one: safety fixes often land in the generated artifacts, and a
/// binary upgrade never re-runs setup. An unstamped file (written before the
/// stamp existed) reads as version 0. The handler scripts and logrotate config
/// are not stamped: they carry no per-deployment state, so the daemon
/// byte-reconciles them against the embedded copies at every start instead
/// (`reconcile_static_artifacts`).
// The resync tuning keeps c-fill-target and c-max-rate (they lift fast links
// past DRBD's ~95 MiB/s default cap) and raises c-min-rate, the floor that
// protects resync from application I/O, whose 250k default lets the resync
// collapse under load. A fixed resync-rate without those knobs re-imposes the
// cap and still collapses under application I/O. Existing pools pick up
// template changes via `regenerate-config` (a live disk-options adjust).
// Version 7: fate-shared pools wait 3 s instead of 0.5 s for a DRBD ping reply
// (see `drbd_ping_timeout`); applied live by the same adjust.
// Version 8: `max-buffers` raised (see `DRBD_MAX_BUFFERS`) so the resync is no
// longer paced below the fill target; a net option, applied live by the same
// adjust (DRBD changes it on a connected resource without a reconnect).
pub(crate) const CONFIG_VERSION: u32 = 8;

/// DRBD `max-buffers` (pages of 4 KiB) for the `.res` net section, both
/// modes. DRBD's default, 2048 pages (8 MiB), sits below the 10M
/// `c-fill-target` used on fast links: the sync target keeps no more than
/// `max-buffers` worth of resync requests in flight (drbd_sender.c,
/// make_resync_request), and a receiver whose page pool is at `max-buffers`
/// sleeps 100 ms before each further allocation (drbd_receiver.c,
/// drbd_alloc_pages). A full resync then ran at about 110 MB/s on a 40 Gb
/// direct link. 16384 pages (64 MiB) lifts that cap; it is also the most
/// the page pool of the connection may hold, from dom0 memory. Each node
/// applies its own value (it is not negotiated), so a pair mid-upgrade with
/// different values is fine. The value is still to be confirmed on the rig.
pub(crate) const DRBD_MAX_BUFFERS: u32 = 16384;
const DRBD_CONF_DIR: &str = "/etc/drbd.d";

/// Single source of truth for the arbitrated-mode caveat, shown by both the
/// interactive wizard and the non-interactive CLI path so the operator makes
/// this choice with the known scope in front of them.
pub const ARBITRATED_MODE_NOTE: &str = "\
Note: in arbitrated mode, replication runs over the direct cable. The switched
network carries the storage traffic (iSCSI) to the other host and is the
fallback path for replication, so a switch failure does not split the two
copies. If the whole switch dies, each host still sees the other over the
cable and learns that it lost the gateway too; about 15 to 30 s later both
pause the automatic HA reboot (fencing) and keep their VMs running
(unreachable by clients until the switch returns), then turn it back on. A
router outage seen by both hosts while the switch still works pauses
nothing: pool HA still hears both hosts, both keep running, and status
reports the outage. When a host loses only its own switch link, pool HA
keeps one of the two hosts, in a fixed host order, and resets the other
about twice its timeout later; the VMs then run on the host it kept, which
clients may not reach until the link returns. A host that loses only its
gateway while the other host still answers over the management network is
not stopped (that check applies only when the other host's address is on
that network). The direct link protects the storage path, not the VMs'
network. How to choose the mode:
https://docs.vates.tech/tech-preview/twinstor/installation/";

pub struct SetupParams {
    pub peer_ip: IpAddr,
    pub backing_device: Option<PathBuf>,
    pub local_ip: Option<IpAddr>,
    pub drbd_port: Option<u16>,
    pub full_sync: bool,
    pub chap_password: Option<String>,
    pub ping_targets: Vec<IpAddr>,
    /// Always-on addresses pinged beside the default gateway to tell whether
    /// this host still reaches the client network (`client_probe`).
    pub client_probes: Vec<std::net::Ipv4Addr>,
    /// Peer's IP on a back-to-back direct link (arbitrated mode). When set,
    /// DRBD is configured with two replication paths in active-backup mode:
    /// the direct link is the default active path (declared first, reconnects
    /// steered onto it) and the switched network is the fallback a
    /// cable or NIC failure fails over to (not load-balance, which resets the
    /// connection on any path change). None means single-path fate-shared
    /// mode.
    pub direct_ip: Option<IpAddr>,
    /// Keep fate-shared mode although the peer address is not on the
    /// gateway's network. That network can then fail while both hosts still
    /// reach the gateway, so both keep serving and one side's writes are
    /// discarded at the reconnect. Only for sites where the two networks
    /// cannot fail separately. Ignored in arbitrated mode.
    pub allow_separate_replication_network: bool,
    /// Accept a deployment with no partition tiebreaker (no default gateway
    /// and no ping targets). The fence-peer handler then has nothing to
    /// probe, so any replication interruption, including a plain peer host
    /// death, freezes this node's storage until the peer returns. Only for
    /// sites that knowingly accept freeze-on-disconnect semantics.
    pub allow_no_tiebreaker: bool,
    /// Go on although nothing on the client network answers ping from this
    /// host: neither the default gateway nor any client probe. Every check
    /// that tells whether a host still reaches its clients then reads "no",
    /// so the pool starts in a fault state; status and doctor keep saying so.
    pub allow_silent_client_network: bool,
    /// Set by the interactive wizard, which already showed the
    /// arbitrated-mode note and asked for the confirmation; the flag path
    /// shows and asks them itself.
    pub from_wizard: bool,
    /// The operator confirmed the destructive steps up front (`--yes`, or
    /// the wizard's typed confirmation).
    pub yes: bool,
    /// Use a backing device the wizard would not offer (`--force-device`).
    pub force_device: bool,
}

/// What asking for the destructive confirmation comes down to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Confirmation {
    /// Already given: `--yes`, or the wizard asked.
    Given,
    /// Ask on the terminal.
    Ask,
    /// No terminal to ask on and no `--yes`: refuse.
    Refuse,
}

pub(crate) fn confirmation(yes: bool, from_wizard: bool, tty: bool) -> Confirmation {
    if yes || from_wizard {
        Confirmation::Given
    } else if tty {
        Confirmation::Ask
    } else {
        Confirmation::Refuse
    }
}

/// The `twinstor setup` command that runs the same setup without questions,
/// printed by the wizard for admins who prefer to run commands themselves.
/// The disk path is this host's own; the password is left out when setup
/// generates it, and shown as a placeholder when it was given.
pub(crate) fn equivalent_command(p: &SetupParams) -> String {
    let mut cmd = format!("twinstor setup --peer-ip {}", p.peer_ip);
    if let Some(l) = p.local_ip {
        cmd.push_str(&format!(" --local-ip {l}"));
    }
    if let Some(d) = &p.backing_device {
        cmd.push_str(&format!(" --backing-device {}", d.display()));
    }
    if let Some(d) = p.direct_ip {
        cmd.push_str(&format!(" --direct-ip {d}"));
    } else if p.allow_separate_replication_network {
        cmd.push_str(&format!(" {}", crate::layout::SEPARATE_NETWORK_FLAG));
    }
    for t in &p.ping_targets {
        cmd.push_str(&format!(" --ping-target {t}"));
    }
    for t in &p.client_probes {
        cmd.push_str(&format!(" --client-probe {t}"));
    }
    if let Some(port) = p.drbd_port.filter(|port| *port != 7789) {
        cmd.push_str(&format!(" --drbd-port {port}"));
    }
    if p.full_sync {
        cmd.push_str(" --full-sync");
    }
    // Never the password itself: this line is meant to be copied into notes
    // and scripts.
    if p.chap_password.is_some() {
        cmd.push_str(" --chap-password '<the CHAP password the first host printed>'");
    }
    if p.allow_no_tiebreaker {
        cmd.push_str(" --allow-no-tiebreaker");
    }
    if p.allow_silent_client_network {
        cmd.push_str(&format!(" {SILENT_CLIENT_NETWORK_FLAG}"));
    }
    cmd.push_str(" --yes");
    cmd
}

/// The choices of this run that the second host must repeat.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PeerCommandFlags {
    pub full_sync: bool,
    pub separate_network: bool,
    pub no_tiebreaker: bool,
    pub silent_client_network: bool,
}

/// The command printed for the operator to run on the other host. It carries
/// the choices that must match on both hosts, and every flag without which
/// the other host would refuse a choice already made on this one. The
/// direct-link address is this host's own end, which is the other host's
/// peer. The fate-shared override means nothing next to a direct link.
pub(crate) fn peer_setup_command(
    local_ip: IpAddr,
    chap_password: &str,
    ping_targets: &[IpAddr],
    client_probes: &[std::net::Ipv4Addr],
    local_direct: Option<IpAddr>,
    flags: PeerCommandFlags,
) -> String {
    let mut cmd = format!("twinstor setup --peer-ip {local_ip} --chap-password {chap_password}");
    if flags.full_sync {
        cmd.push_str(" --full-sync");
    }
    for t in ping_targets {
        cmd.push_str(&format!(" --ping-target {t}"));
    }
    for t in client_probes {
        cmd.push_str(&format!(" --client-probe {t}"));
    }
    if let Some(local_direct) = local_direct {
        cmd.push_str(&format!(" --direct-ip {local_direct}"));
    } else if flags.separate_network {
        cmd.push_str(&format!(" {}", crate::layout::SEPARATE_NETWORK_FLAG));
    }
    if flags.no_tiebreaker {
        cmd.push_str(" --allow-no-tiebreaker");
    }
    if flags.silent_client_network {
        cmd.push_str(&format!(" {SILENT_CLIENT_NETWORK_FLAG}"));
    }
    cmd
}

/// The setup flag that goes on although nothing on the client network
/// answers ping from this host.
pub(crate) const SILENT_CLIENT_NETWORK_FLAG: &str = "--allow-silent-client-network";

/// What setup does about the client network as this host sees it: whether
/// the default gateway or a client probe answers ping (`answers`), whether
/// the operator chose to go on without (`allowed`), and whether this run
/// rebuilds a pool already in service (`live`), which follows the pool with
/// the warning instead of refusing what it cannot change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClientNetGate {
    Proceed,
    Warn,
    Refuse,
}

pub(crate) fn client_net_gate(answers: bool, allowed: bool, live: bool) -> ClientNetGate {
    if answers {
        ClientNetGate::Proceed
    } else if allowed || live {
        ClientNetGate::Warn
    } else {
        ClientNetGate::Refuse
    }
}

/// Whether anything on the client network answers ping from this host: the
/// default gateway, or one of the client probes.
pub(crate) async fn client_network_answers(
    gateway: Option<&str>,
    probes: &[std::net::Ipv4Addr],
) -> bool {
    if let Some(gw) = gateway
        && answers_ping(gw).await
    {
        return true;
    }
    for p in probes {
        if crate::state_machine::client_probe_answers(*p).await {
            return true;
        }
    }
    false
}

/// Why setup stops when nothing on the client network answers, and the two
/// ways on.
pub(crate) fn silent_client_network_refusal(gateway: Option<&str>, probes: &str) -> String {
    let what = match (gateway, probes.is_empty()) {
        (Some(gw), true) => format!("the default gateway ({gw}) does not answer ping"),
        (Some(gw), false) => format!(
            "neither the default gateway ({gw}) nor the client probe ({probes}) answers ping"
        ),
        (None, true) => "there is no default gateway and no client probe".to_string(),
        (None, false) => format!("the client probe ({probes}) does not answer ping"),
    };
    format!(
        "nothing on the client network answers from this host: {what}. TwinStor needs one \
         answering address to tell whether a host still reaches its clients; without one the \
         pool starts in a fault state. Allow ICMP echo from both hosts on the gateway, or name \
         an always-on address on the gateway's network with --client-probe. To go on anyway, \
         add {SILENT_CLIENT_NETWORK_FLAG}."
    )
}

/// The warning of a second host that follows the first host's
/// `--allow-silent-client-network`.
pub(crate) fn silent_client_network_followed(gateway: Option<&str>, peer: &str) -> String {
    let what = match gateway {
        Some(gw) => format!("the default gateway ({gw}) does not answer ping from this host"),
        None => "this host has no default gateway".to_string(),
    };
    format!(
        "{what}, and {peer} was set up with {SILENT_CLIENT_NETWORK_FLAG}. This host follows \
         {peer}'s choice: the pool starts in a fault state that `twinstor status` and \
         `twinstor doctor` keep reporting until an address on the client network answers \
         (allow ICMP echo on the gateway, or set one with `twinstor client-probe set`)."
    )
}

/// Who decided on fate-shared mode before this run, if anyone: the first
/// host when its published choice is fate-shared (`inherited_arbitrated` is
/// its mode, None when it published nothing), else the pool itself when it
/// is already in service.
pub(crate) fn layout_decided(
    inherited_arbitrated: Option<bool>,
    live: bool,
    peer_name: &str,
) -> Option<crate::layout::Decided> {
    match inherited_arbitrated {
        Some(false) => Some(crate::layout::Decided::FirstHost(peer_name.to_string())),
        _ if live => Some(crate::layout::Decided::LivePool),
        _ => None,
    }
}

/// Set once `run_setup` starts changing this host (the config write), so a
/// failure after it is reported as a part-way setup with the way to resume.
static HOST_CHANGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the setup run in this process changed this host before failing.
pub(crate) fn host_changed() -> bool {
    HOST_CHANGED.load(std::sync::atomic::Ordering::SeqCst)
}

/// The error `twinstor setup` reports: a failure after setup started changing
/// this host gets a `next:` line that says how to resume or undo it, unless
/// it already carries its own guidance.
pub(crate) fn part_way_failure(
    err: anyhow::Error,
    host_changed: bool,
    service_stopped: bool,
) -> anyhow::Error {
    if !host_changed || err.downcast_ref::<crate::render::CliError>().is_some() {
        return err;
    }
    let mut next = "fix the problem above, then run `twinstor setup` again, which says how to go \
                    on, or `twinstor uninstall` to undo what it did"
        .to_string();
    if service_stopped {
        next.push_str(
            ". Setup stopped the twinstor service: if you do not run setup again, start it \
             with `systemctl start twinstor`",
        );
    }
    crate::render::CliError::new("setup stopped part-way on this host", next)
        .caused_by(err)
        .into()
}

/// Whether DRBD names the iSCSI target configuration tool as the opener of
/// the device (its "list of openers" in the refused down): the host's own
/// TwinStor target holds it, which no guest move releases.
fn held_by_own_target(down_error: &str) -> bool {
    down_error.contains("opened by targetcli")
}

/// The refusal when the DRBD resource cannot be taken down (the iSCSI target
/// or a VM still holds it). Nothing was wiped; it says whether the service
/// setup stopped is running again. When the opener is this host's own
/// target, the pair is in service and moving guests does not help, so the
/// guest advice would send the operator the wrong way. The tools it names
/// are said only for what they do, and the reinstall only with its cost
/// (the SR goes), so a hint never steers anyone into removing the SR.
fn down_refused(
    service_was_active: bool,
    restarted: bool,
    own_target: bool,
) -> crate::render::CliError {
    let service = match (service_was_active, restarted) {
        (true, true) => " The twinstor service was started again.",
        (true, false) => {
            " Setup stopped the twinstor service and could not start it again: run \
             `systemctl start twinstor` now."
        }
        (false, _) => "",
    };
    let next = if own_target {
        "this host's own TwinStor iSCSI target holds the DRBD device because the pair is in \
         service, and moving or stopping guests does not release it: setup cannot rebuild a \
         host while the pair is in service, and nothing was erased. To put this host's copy \
         on a replaced or new blank disk, run `twinstor replace-backing <new-device>` with its \
         /dev/disk/by-id path: it resyncs that disk in full from the other host. `twinstor \
         discard-and-resync` only gives up this host's copy in a split-brain TwinStor holds \
         (it refuses on a connected pair). A full reinstall of the pair is `twinstor \
         uninstall` on both hosts, which removes the TwinStor SR"
    } else {
        "if VMs on this host use the TwinStor SR, move them to the other host or shut them \
         down, then run `twinstor setup` again; or run `twinstor uninstall` to remove what \
         setup did"
    };
    crate::render::CliError::new(
        format!(
            "could not take this host's DRBD resource down: something still uses it. Nothing \
             was erased.{service}"
        ),
        next,
    )
}

/// Set while setup has stopped the twinstor service and not started it
/// again, so a failure in between says so.
static SERVICE_STOPPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn service_stopped() -> bool {
    SERVICE_STOPPED.load(std::sync::atomic::Ordering::SeqCst)
}

pub async fn run_setup(params: SetupParams) -> Result<()> {
    // The wizard ran the requirement checks before its first question.
    if !params.from_wizard {
        crate::preflight::run(false).await?;
    }
    let local_name = hostname::get()
        .context("hostname")?
        .to_string_lossy()
        .to_string();
    let peer_name = detect_peer_hostname(params.peer_ip).await?;
    // Refuse, before anything is written, the two name states that break
    // storage at the next reboot, and the tiebreaker state that turns a
    // 1-node failure into a full-pool outage. All three are cheap to fix
    // now and expensive to diagnose later.
    validate_node_names(&local_name, &peer_name)?;
    if let Some(xapi_name) = local_xapi_hostname().await {
        validate_local_name_matches_xapi(&local_name, &xapi_name)?;
    }
    tiebreaker_gate(
        !params.ping_targets.is_empty(),
        detect_default_gateway().await.is_some(),
        params.allow_no_tiebreaker,
    )?;
    // The first node's handoff, present when this is the second node. Read
    // before anything is written: a wrong CHAP password must stop here, not
    // at the SR creation after this host's disk is wiped.
    let inherited = inherited_shared_setup().await;
    if let Some(inh) = &inherited {
        second_node_chap_gate(
            params.chap_password.as_deref(),
            inh.chap_check.as_deref(),
            &peer_name,
        )?;
        if let Some(refusal) =
            topology_mismatch(inh.arbitrated, inh.direct_ip, params.direct_ip, &peer_name)
        {
            return Err(refusal.into());
        }
    }
    // The client-network probe is one list for both hosts: the second host
    // takes the first one's. A list given here is checked before anything is
    // written; an inherited one is kept even if it cannot be confirmed from
    // this host, since two different lists are worse than one unconfirmed.
    let client_probes = crate::client_probe::resolve_at_setup(
        &params.client_probes,
        inherited.as_ref().map(|inh| inh.client_probes.as_slice()),
        &peer_name,
    )
    .map_err(anyhow::Error::msg)?;
    let not_probes: Vec<IpAddr> = std::iter::once(params.peer_ip)
        .chain(params.direct_ip)
        .collect();
    // A first-host run without the flag hands over the list this host
    // already holds, so the second host does not end up without it.
    let (client_probes, probe_source) = match (&inherited, client_probes.is_empty()) {
        (Some(_), _) => (client_probes, ProbeSource::Inherited),
        (None, false) => (client_probes, ProbeSource::Given),
        (None, true) => (crate::client_probe::local(), ProbeSource::AlreadySet),
    };
    if !client_probes.is_empty()
        && let Err(why) = crate::client_probe::validate(&client_probes, &not_probes).await
    {
        match client_probe_setup_outcome(probe_source, &why, &peer_name) {
            Err(refusal) => anyhow::bail!("{refusal}"),
            Ok(warning) => println!("{}", crate::render::wrap_after("  WARNING: ", &warning)),
        }
    }
    // An accidental re-run on a working pair must stop before any file is
    // rewritten or DRBD taken down, so the live-SR guard runs first.
    let pair = live_pair_state().await;
    let live = pair.live(inherited.is_some());
    if let Some(refusal) = rerun_refusal(
        rerun_guard(
            live,
            params.full_sync,
            pair.local_uptodate,
            pair.peer_uptodate,
        ),
        &peer_name,
        pair.drbd_unread.as_deref(),
    ) {
        return Err(refusal.into());
    }
    // An answering address on the client network is required: a pool
    // without one is in a fault state from the start. A rebuild of a pool in
    // service follows the pool, with the warning printed further on.
    let gateway = detect_default_gateway().await;
    let client_answers = client_network_answers(gateway.as_deref(), &client_probes).await;
    // The second host follows the first host's choice to go on without an
    // answering address, as it follows its other pool-wide choices: refusing
    // here would leave half a pool installed.
    let first_host_allowed = inherited
        .as_ref()
        .is_some_and(|inh| inh.silent_client_network);
    if !client_answers && first_host_allowed && !params.allow_silent_client_network {
        println!(
            "{}",
            crate::render::wrap_after(
                "  WARNING: ",
                &silent_client_network_followed(gateway.as_deref(), &peer_name)
            )
        );
    }
    match client_net_gate(
        client_answers,
        params.allow_silent_client_network || first_host_allowed,
        live,
    ) {
        ClientNetGate::Proceed | ClientNetGate::Warn => {}
        ClientNetGate::Refuse => anyhow::bail!(
            "{}",
            silent_client_network_refusal(
                gateway.as_deref(),
                &crate::client_probe::shown(&client_probes)
            )
        ),
    }
    // A rebuild of a live pair copies back from the peer: make sure its
    // DRBD answers now, before anything is stopped or wiped. Without it the
    // run would take the first-node path and promote an empty disk.
    if live
        && !rebuild_peer_proven(
            pair.connected,
            pair.peer_uptodate,
            wait_for_peer(params.peer_ip, params.drbd_port.unwrap_or(7789), 15),
        )
        .await
    {
        return Err(rerun_refusal(
            RerunGuard::PeerUnknown,
            &peer_name,
            pair.drbd_unread.as_deref(),
        )
        .expect("a refusal")
        .into());
    }
    // Fate-shared mode with the peer, or a ping target, on a network that
    // can fail while another tiebreaker still answers lets both hosts keep
    // serving through a split. Refused before anything is written, unless
    // the operator chose it explicitly. Where the mode was decided before
    // this run (the first host is set up and waiting, or the pool is in
    // service), the refusal could not be acted on: warn and go on.
    if params.direct_ip.is_none() {
        let fate = crate::layout::observe_gateway_fate(params.peer_ip).await;
        let bad_targets =
            crate::layout::ping_target_objections(params.peer_ip, &params.ping_targets).await;
        let decided = layout_decided(
            inherited.as_ref().map(|inh| inh.arbitrated),
            live,
            &peer_name,
        );
        match crate::layout::fate_shared_gate(
            params.peer_ip,
            &fate,
            &bad_targets,
            params.allow_separate_replication_network,
            decided.as_ref(),
            // The wizard showed its own warning about the network.
            params.from_wizard,
        ) {
            crate::layout::Gate::Proceed => {}
            crate::layout::Gate::Print(text) => println!("{text}"),
            crate::layout::Gate::Refuse(refusal) => return Err((*refusal).into()),
        }
    }
    let local_ip = match params.local_ip {
        Some(ip) => ip,
        None => detect_local_ip(params.peer_ip).await?,
    };
    // Arbitrated mode: a back-to-back direct link gives DRBD a second
    // replication path that does not share fate with the switch. Derive this
    // node's address on that link from the route to the peer's direct IP, and
    // reject it if it is not a distinct path (same source as the switched
    // path means the direct interface is not configured).
    let direct = match params.direct_ip {
        Some(peer_direct) => {
            let local_direct = detect_local_ip(peer_direct).await.with_context(|| {
                format!(
                    "no route to the peer direct-link IP {peer_direct}: configure this node's \
                 direct-link interface with a static IP first (e.g. `xe pif-reconfigure-ip`)"
                )
            })?;
            if local_direct == local_ip {
                bail!(
                    "--direct-ip {peer_direct} resolves to the same local source as the \
                     switched path ({local_ip}); the direct link is not a separate path. \
                     Configure a dedicated interface/subnet for the direct link."
                );
            }
            // A cable has no gateway on it. An address on the gateway's
            // network is the switched one, given in the wrong place: with
            // it as the direct link, nothing would run on a separate path.
            if let crate::layout::GatewayFate::Shared { dev } =
                crate::layout::observe_gateway_fate(peer_direct).await
            {
                return Err(crate::layout::direct_link_on_gateway_network_refusal(
                    peer_direct,
                    params.peer_ip,
                    &dev,
                )
                .into());
            }
            // The direct link is the default replication path and carries
            // every synchronous write, so a bad cable missed now becomes an
            // outage later. Validate it before trusting it.
            validate_direct_link(peer_direct).await?;
            Some((local_direct, peer_direct))
        }
        None => None,
    };
    let backing = match params.backing_device {
        Some(dev) => {
            if !dev.exists() {
                bail!("{} does not exist", dev.display());
            }
            // The same checks as the wizard's disk list, except for the
            // device this host already uses (a re-run or a rebuild, which
            // DRBD holds).
            let current = crate::config::Config::load(Path::new(CONFIG_PATH))
                .ok()
                .and_then(|c| std::fs::canonicalize(c.storage.backing_device).ok());
            let same_as_current = current.is_some() && current == std::fs::canonicalize(&dev).ok();
            if !params.from_wizard
                && !params.force_device
                && !same_as_current
                && let Some(why) = crate::wizard::backing_device_refusal(&dev)
            {
                return Err(crate::render::CliError::new(
                    format!("{} is not a device setup can erase: {why}", dev.display()),
                    "run `twinstor setup` with no arguments to see the disks it offers and why \
                     others are not; if you are sure, add --force-device",
                )
                .into());
            }
            dev
        }
        None => bail!(
            "no backing device specified. Pass --backing-device <path> (a free disk\n\
             or partition), or run `twinstor setup` with no arguments to pick one."
        ),
    };
    // Persist only a stable device path. Kernel names (/dev/nvme0n1, /dev/sdX)
    // can change across boots; written into the DRBD config they can point
    // DRBD at a different disk, including the system disk.
    let backing = stable_device_path(&backing).await?;

    let port = params.drbd_port.unwrap_or(7789);
    let res = "twinstor-data";
    let drbd_dev = "/dev/drbd0";
    let iqn = TARGET_IQN.to_string();

    let chap_user = "twinstor".to_string();
    // Rebuilding this host of a live pair keeps the password the SR was
    // created with: a new one would lock this host out of its own SR.
    let chap_password = match params.chap_password {
        Some(p) => p,
        None => match live.then(existing_chap_password).flatten() {
            Some(p) => p,
            None => generate_chap_password()?,
        },
    };
    let initiators = plan_initiator_iqns().await?;

    // The command we tell the operator to run on the peer. It carries the
    // flags that must match across the two nodes (CHAP password; a mismatched
    // --full-sync makes the second node take the wrong sync path). It does not
    // carry --backing-device: that is per-host (this node's by-id path embeds
    // this node's serial and would be wrong on the peer), so the peer chooses
    // its own disk.
    let peer_cmd = peer_setup_command(
        local_ip,
        &chap_password,
        &params.ping_targets,
        &client_probes,
        direct.map(|(local_direct, _)| local_direct),
        PeerCommandFlags {
            full_sync: params.full_sync,
            separate_network: params.allow_separate_replication_network,
            no_tiebreaker: params.allow_no_tiebreaker,
            silent_client_network: params.allow_silent_client_network,
        },
    );

    println!("TwinStor setup");
    println!("  local:   {local_name} ({local_ip})");
    println!("  peer:    {peer_name} ({})", params.peer_ip);
    println!("  device:  {}", backing.display());
    println!("  iSCSI:   {iqn}");
    println!("  CHAP user:     {chap_user}");
    println!("  CHAP password: {chap_password}");
    println!();

    // The destructive step, confirmed before anything is written.
    match confirmation(
        params.yes,
        params.from_wizard,
        crate::wizard::stdin_is_tty(),
    ) {
        Confirmation::Given => {}
        Confirmation::Ask => {
            println!(
                "This erases {} on {local_name}.",
                crate::wizard::describe_device(&backing)
            );
            print!("Type 'yes' to proceed (anything else aborts): ");
            use std::io::Write;
            std::io::stdout().flush()?;
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            if answer.trim() != "yes" {
                bail!("aborted by user; nothing was changed");
            }
        }
        Confirmation::Refuse => {
            return Err(crate::render::CliError::new(
                format!(
                    "setup would erase {} and has no terminal to confirm it on; nothing was \
                     changed",
                    crate::wizard::describe_device(&backing)
                ),
                "add --yes to confirm, or run `twinstor setup` from a terminal",
            )
            .into());
        }
    }

    apply_initiator_fixes(&initiators).await?;
    let initiator_iqns = initiators.iqns;

    tokio::fs::create_dir_all(CONFIG_DIR)
        .await
        .context("creating config dir")?;
    tokio::fs::create_dir_all(DRBD_CONF_DIR)
        .await
        .context("creating drbd config dir")?;

    let iqn_list = initiator_iqns
        .iter()
        .map(|i| format!("\"{}\"", i))
        .collect::<Vec<_>>()
        .join(", ");

    let config_text = format!(
        r#"[node]
name = "{local_name}"
peer = "{peer_name}"

[network]
peer_address = "{peer_ip}"
drbd_port = {port}
allow_no_tiebreaker = {allow_no_tiebreaker}

[storage]
drbd_resource = "data"
backing_device = "{backing}"
drbd_device = "{drbd_dev}"

[iscsi]
target_iqn = "{iqn}"
lun_serial = "{res}"
chap_user = "{chap_user}"
chap_password = "{chap_password}"
initiator_iqns = [{iqn_list}]
"#,
        peer_ip = params.peer_ip,
        backing = backing.display(),
        allow_no_tiebreaker = params.allow_no_tiebreaker
    );
    // From here on a failure leaves this host part-way set up.
    HOST_CHANGED.store(true, std::sync::atomic::Ordering::SeqCst);
    // The config contains the CHAP password: created root-only, never readable
    // by others even briefly (an older config keeps its mode, so set it after).
    crate::cli::write_atomic(std::path::Path::new(CONFIG_PATH), config_text.as_bytes())
        .await
        .context("writing config")?;
    tokio::fs::set_permissions(CONFIG_PATH, std::fs::Permissions::from_mode(0o600))
        .await
        .context("setting config permissions")?;
    println!("wrote {CONFIG_PATH}");

    // A recorded SR uuid left by an earlier install names an SR that is gone.
    // The node that creates the SR records the new one below; the other
    // node's daemon records it on its first run.
    let _ = std::fs::remove_file(crate::xapi::sr_uuid_path());

    write_ping_targets(&params.ping_targets).await?;
    // The second host holds exactly the first one's list, so a list left
    // here by an earlier install goes when the first host has none. On the
    // first host a run without the flag keeps what `twinstor client-probe`
    // set.
    if client_probe_file_follows(probe_source) {
        crate::client_probe::store(&client_probes)
            .await
            .with_context(|| format!("writing {}", crate::client_probe::CLIENT_PROBE_PATH))?;
    }
    if !client_probes.is_empty() {
        println!(
            "  client probe: {} (pinged beside the default gateway)",
            crate::client_probe::shown(&client_probes)
        );
        if client_probes.len() == 1 {
            println!(
                "{}",
                crate::render::wrap_after(
                    "  note: ",
                    crate::client_probe::single_probe_cost(direct.is_some())
                )
            );
        }
    }

    // Arbitrated mode: record the peer's direct-link IP so the fence-peer
    // handler can tell a switch loss (peer still alive on the cable) from real
    // isolation. The survive/yield decision stays gateway-based.
    match direct {
        Some((_, peer_direct)) => {
            write_managed(
                DIRECT_PEER_PATH,
                &format!("# peer direct-link IP (arbitrated mode)\n{peer_direct}\n"),
                0o644,
            )
            .await
            .context("writing direct-peer")?;
        }
        None => {
            let _ = tokio::fs::remove_file(DIRECT_PEER_PATH).await;
        }
    }
    // After the direct-link record: the check of the other host's address
    // reads it.
    report_gateway_answer(
        direct.is_some(),
        !params.ping_targets.is_empty(),
        &params.peer_ip.to_string(),
    )
    .await;

    // Backing-disk volatile write cache: must be off for write-completion
    // durability (the dom0 stack does not propagate guest flushes; see
    // write_cache.rs). The daemon re-asserts this after every boot; doing
    // it here too means the disk is durable before the initial sync starts.
    for (disk, outcome) in crate::write_cache::enforce(&backing).await {
        use crate::write_cache::EnforceOutcome::*;
        match outcome {
            NoVolatileCache => {
                println!("  cache:   {disk}: no volatile write cache (durable on completion)")
            }
            AlreadyDisabled => println!("  cache:   {disk}: volatile write cache already disabled"),
            Disabled => println!("  cache:   {disk}: volatile write cache disabled"),
            ControllerDelegated(driver) => println!(
                "  cache:   {disk}: hardware RAID volume ({driver}); the controller owns the\n\
                 \x20          cache: keep it battery- or flash-backed and the disks' own\n\
                 \x20          cache off (the controller's settings)"
            ),
            ZvolDelegated => println!(
                "  cache:   {disk}: ZFS zvol; flush durability is ZFS's job; keep the\n\
                 \x20          dataset's sync property at 'standard' (never 'disabled')"
            ),
            Failed(e) => println!(
                "  cache:   WARNING: {disk}: could not disable the volatile write cache ({e}).\n\
                 \x20          fsync'd guest data can be lost if this host is fenced while\n\
                 \x20          its peer is disconnected. Use a drive with power-loss\n\
                 \x20          protection, or disable the disk write cache manually."
            ),
        }
    }

    // Resync controller tuning. The DRBD defaults keep so little resync data
    // in flight that resync caps near 95 MiB/s regardless of link speed; a
    // larger fill target unlocks fast links. On slow links a large fill
    // target makes application writes queue behind resync data (up to
    // fill/bandwidth of added latency), so it is scaled to the link. The
    // controller's c-min-rate yield to application I/O applies either way.
    let link_mbps = detect_link_speed_mbps(params.peer_ip).await;
    let direct_mbps = match params.direct_ip {
        Some(peer_direct) => detect_link_speed_mbps(peer_direct).await,
        None => None,
    };
    let (fill_target, min_rate) = resync_sizing(link_mbps, direct.is_some(), direct_mbps);
    let speed = |m: Option<u32>| m.map_or("speed unknown".to_string(), |m| format!("{m} Mbps"));
    if direct.is_some() {
        println!(
            "{}",
            crate::render::wrap_after(
                "  link:    ",
                &format!(
                    "direct cable {}, switched {} (arbitrated) -> resync c-fill-target \
                     {fill_target}, c-min-rate {min_rate}",
                    speed(direct_mbps),
                    speed(link_mbps)
                )
            )
        );
    } else {
        println!(
            "{}",
            crate::render::wrap_after(
                "  link:    ",
                &format!(
                    "{} (fate-shared) -> resync c-fill-target {fill_target}, c-min-rate {min_rate}",
                    speed(link_mbps)
                )
            )
        );
    }

    // Topology: a single switched path (fate-shared) or two active-backup
    // paths (arbitrated mode, --direct-ip). See drbd_topology().
    if let Some((local_direct, _)) = direct {
        println!(
            "{}",
            crate::render::wrap_after(
                "  direct:  ",
                &format!(
                    "arbitrated mode: replication over {local_ip} (switch) + {local_direct} \
                     (direct link)"
                )
            )
        );
        // Show the scope note (storage-path redundancy only) before writing
        // the config, so the operator knows what arbitrated mode does and does
        // not cover. The wizard showed it already, right after the choice.
        if !params.from_wizard {
            println!("\n{ARBITRATED_MODE_NOTE}\n");
        }
    }
    // New pool: write explicit sorted-hostname node-ids for both topologies so a
    // fate-shared pool never leaves DRBD to auto-assign ids, which may not follow
    // hostname order. create-md then writes these into the metadata.
    let topology = drbd_topology(
        &local_name,
        &peer_name,
        drbd_dev,
        &backing.display().to_string(),
        local_ip,
        params.peer_ip,
        port,
        direct,
        Some(sorted_node_ids(&local_name, &peer_name)),
    );

    // Arbitrated mode (two paths) uses `resource-and-stonith` so DRBD freezes
    // I/O the instant the peer is lost, before the fence-peer handler runs. That
    // closes the brief both-Primary window where each node would otherwise keep
    // writing (the XHA statefile, for example) and diverge into a split-brain on
    // a switch failure. Fate-shared mode keeps `resource-only`: there, losing the peer
    // always means losing the gateway too, so both nodes self-fence cleanly and
    // there is nothing to freeze against (and resource-and-stonith would only
    // add an I/O stall to an ordinary single-node failover).
    let fencing_policy = if direct.is_some() {
        "resource-and-stonith"
    } else {
        "resource-only"
    };

    // drbdadm, run by DRBD's own helpers at any moment, parses this file.
    write_managed(
        &format!("{DRBD_CONF_DIR}/{res}.res"),
        &render_res_file(
            res,
            fencing_policy,
            drbd_ping_timeout(direct.is_some()),
            fill_target,
            &min_rate,
            &topology,
        ),
        0o644,
    )
    .await
    .context("writing DRBD config")?;
    println!("wrote {DRBD_CONF_DIR}/{res}.res");

    // Install the static artifacts: fence-peer handler (deterministic
    // survive or self-fence on partition), split-brain handler (marks real
    // two-primary divergence for the daemon to resolve), and the logrotate
    // config. The daemon reconciles these on every start, so a binary upgrade
    // also refreshes them.
    for (path, content) in static_artifacts() {
        if write_managed(path, content, artifact_mode(path))
            .await
            .with_context(|| format!("writing {path}"))?
        {
            println!("wrote {path}");
        } else {
            println!("{path} is up to date");
        }
    }

    install_lvm_filter(&backing).await?;

    println!("opening firewall for DRBD and iSCSI...");
    open_firewall_ports(port).await;

    // Re-runnable after an aborted attempt: a previous run may have left the
    // service running and the resource up, and wipefs/create-md need the
    // device closed. The service goes first: it manages the resource and
    // would bring it back up behind setup's back.
    let service_active = cmd_output("systemctl", &["is-active", "twinstor"])
        .await
        .is_ok_and(|s| s.trim() == "active");
    if service_active {
        println!("stopping the twinstor service left by the previous run...");
        run_cmd("systemctl", &["stop", "twinstor"]).await?;
        SERVICE_STOPPED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    let res_up = tokio::process::Command::new("drbdadm")
        .args(["status", res])
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false);
    if res_up {
        println!("previous DRBD resource is up, taking it down first...");
        if let Err(e) = run_cmd("drbdadm", &["down", res]).await {
            // Nothing was wiped: give the resource back to the service.
            let restarted =
                service_active && run_cmd("systemctl", &["start", "twinstor"]).await.is_ok();
            if restarted {
                SERVICE_STOPPED.store(false, std::sync::atomic::Ordering::SeqCst);
            }
            let own_target = held_by_own_target(&format!("{e:#}"));
            return Err(down_refused(service_active, restarted, own_target)
                .caused_by(e)
                .into());
        }
    }

    run_cmd("wipefs", &["-a", &backing.display().to_string()]).await?;

    println!("creating DRBD metadata...");
    run_cmd("drbdadm", &["create-md", "--force", res]).await?;

    println!("bringing DRBD up...");
    run_cmd("drbdadm", &["up", res]).await?;

    // Probe the peer's DRBD port to learn whether the other node is already up
    // (second node or rejoin) or not yet (first node). When it is not up the
    // probe runs its full timeout, so print the bound to explain the pause
    // before the "action required" notice.
    println!("checking whether the other node ({peer_name}) is already set up");
    println!("(please wait, up to 15s)...");
    let peer_exists = wait_for_peer(params.peer_ip, port, 15).await;
    // Whether the peer joined while this (first) node was waiting for it.
    // peer_exists is the snapshot from the probe above and stays false for the
    // first node; the final guidance must reflect the state after the wait, or
    // it tells the user to set up a peer that has already connected.
    let mut peer_connected = false;

    // First node: hand the choices common to both nodes to the second node via the
    // pool DB, so its wizard inherits them instead of re-asking (the per-host
    // backing device is the only thing it then needs to choose). Best-effort.
    // A live pair never reaches here without its peer (checked above); never
    // publish a first-node handoff on a pool that already has a pair.
    if !peer_exists && !live {
        publish_shared_setup(&SharedSetup {
            arbitrated: direct.is_some(),
            peer_ip: local_ip,
            direct_ip: direct.map(|(local_direct, _)| local_direct),
            ping_targets: params.ping_targets.clone(),
            client_probes: client_probes.clone(),
            full_sync: params.full_sync,
            drbd_port: port,
            chap_user: chap_user.clone(),
            publisher_uuid: local_host_uuid().await.unwrap_or_default(),
            chap_check: Some(chap_check_value(&chap_password)),
            silent_client_network: params.allow_silent_client_network,
        })
        .await;
    }

    if peer_exists && params.full_sync {
        // Second node with --full-sync: sync from the peer
        println!("peer found, syncing from peer (full sync requested)...");
        run_cmd("drbdadm", &["disconnect", res]).await.ok();
        run_cmd("drbdadm", &["connect", "--discard-my-data", res]).await?;

        println!("waiting for sync to start...");
        for _ in 0..30 {
            if let Ok(out) = tokio::process::Command::new("drbdadm")
                .args(["status", res])
                .output()
                .await
            {
                let s = String::from_utf8_lossy(&out.stdout);
                if s.contains("connection:Connected") || s.contains("SyncTarget") {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }

        println!("promoting (dual-primary)...");
        run_cmd("drbdadm", &["primary", "--force", res]).await?;
    } else if peer_exists {
        // Second node: peer is up.
        println!("peer found, waiting for DRBD connection...");
        wait_for_drbd_connected(res, 30).await;

        // SyncTarget means the peer holds real data and is syncing it to us:
        // either an initial --full-sync, or a rejoin to an SR the peer already
        // serves. Skipping the sync (clear-bitmap) would then be wrong (it
        // would mark this still-empty node UpToDate), and force-promoting now
        // would expose Inconsistent data through the iSCSI target. So follow the
        // resync and do not promote until UpToDate; the daemon promotes this
        // node to dual-Primary once the resync completes. A fresh second node
        // (both devices empty) is not SyncTarget: skip-sync and promote now.
        let syncing = tokio::process::Command::new("drbdadm")
            .args(["status", res])
            .output()
            .await
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("SyncTarget"))
            .unwrap_or(false);
        if syncing {
            println!(
                "This host is receiving its copy from {peer_name} (follow it with: twinstor status)."
            );
            println!("Until it completes, this host reaches the data through {peer_name}, and");
            println!("does not serve from its own disk. DRBD may show this host Primary with an");
            println!("Inconsistent disk meanwhile: that is expected.");
        } else {
            establish_skip_sync(res).await?;
            println!("promoting (dual-primary)...");
            run_cmd("drbdadm", &["primary", "--force", res]).await?;
        }
    } else if params.full_sync && live {
        // A rebuild whose peer stopped answering after the check above: an
        // empty disk must never be promoted on a live pair.
        bail!(
            "{peer_name} stopped answering during the rebuild, so this host was not promoted. \
             Bring {peer_name} back, then run `twinstor setup` here again"
        );
    } else if params.full_sync {
        // First node with --full-sync: promote immediately, sync starts when peer joins
        println!("no peer found yet, promoting (full sync will start when peer joins)...");
        run_cmd("drbdadm", &["primary", "--force", res]).await?;
    } else {
        // First node: do not promote yet; wait for the peer to join so the
        // sync can be skipped. Lead with the interactive `twinstor setup`: it
        // auto-detects this node and picks the peer's own backing disk, which
        // the non-interactive one-liner cannot do (the disk path is per-host and
        // unknown from here). The only thing the operator must carry across is
        // the CHAP password, so it gets its own line, ready to copy.
        println!("\n======================================================================");
        println!("  Action required: now set up the other node ({peer_name}).");
        println!("======================================================================");
        println!("  This host is configured and is now waiting for {peer_name} to connect.");
        println!(
            "  Keep this window open: this host waits up to {} minutes for {peer_name}.",
            PEER_WAIT_SECS / 60
        );
        println!("  If {peer_name} is set up later, it copies the whole disk from this host");
        println!("  (hours for large disks). Do not press Ctrl-C here. If this window closes");
        println!("  anyway, run `twinstor setup` here again: it offers to start over.");
        println!();
        println!("  On {peer_name}, simply run:");
        println!();
        println!("      twinstor setup");
        println!();
        println!("  The wizard detects this node automatically, picks {peer_name}'s own");
        println!("  backing disk, then asks for the CHAP password. Paste this one in:");
        println!();
        println!("      CHAP password:  {chap_password}");
        println!();
        println!("  {peer_name} then creates the shared SR and finishes the cluster.");
        println!();
        println!("  (Non-interactive alternative, substituting {peer_name}'s own disk:");
        println!("      {peer_cmd} --backing-device <disk-on-peer> --yes )");
        println!("  (use --full-sync to promote this node immediately and sync later instead)");
        println!("======================================================================\n");

        if wait_for_drbd_connected(res, PEER_WAIT_SECS).await {
            println!("peer connected.");
            peer_connected = true;
            establish_skip_sync(res).await?;

            println!("promoting (dual-primary)...");
            run_cmd("drbdadm", &["primary", "--force", res]).await?;
        } else {
            let size = cmd_output("blockdev", &["--getsize64", &backing.display().to_string()])
                .await
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok());
            println!(
                "{}",
                peer_wait_timeout_text(&peer_name, PEER_WAIT_SECS, size, link_mbps)
            );
            run_cmd("drbdadm", &["primary", "--force", res]).await?;
        }
    }

    if Path::new("/usr/lib/systemd/system/twinstor.service").exists() {
        run_cmd("systemctl", &["daemon-reload"]).await?;
        run_cmd("systemctl", &["enable", "--now", "twinstor"]).await?;
        SERVICE_STOPPED.store(false, std::sync::atomic::Ordering::SeqCst);
        println!("twinstor service started");
    }

    if peer_exists {
        // We're the second node. Both iSCSI targets are up.
        // Create the SR, plug PBDs, enable multipath and XHA.
        println!("\nboth nodes ready, configuring shared storage...\n");
        create_sr(
            local_ip,
            params.peer_ip,
            &peer_name,
            &iqn,
            &chap_user,
            &chap_password,
            direct.is_some(),
        )
        .await?;
        // Cluster is formed: the first node's shared-setup handoff has served
        // its purpose, so drop it from the pool DB rather than leave it behind.
        clear_shared_setup().await;
    } else if peer_connected {
        // First node, and the peer joined during the wait above: it is the
        // second node and is now creating the SR. Repeating the "set up the
        // peer with this CHAP password" guidance here would be wrong: the peer
        // is already configured and connected (that is why the wait ended).
        println!("\nsetup complete on {local_name}; peer connected.\n");
        println!("the peer node ({peer_name}) creates the SR and finishes the cluster.");
    } else {
        // First node, peer not up yet (the wait timed out, or --full-sync
        // promoted without waiting): the peer still needs setup, so
        // the CHAP password and next-step guidance are what the user needs.
        println!("\nsetup complete on {local_name}.\n");
        println!("CHAP password (you need it on the peer): {chap_password}\n");
        println!("on the peer node ({peer_name}), run setup with that CHAP password and");
        println!("the peer's own backing device:");
        println!("  {peer_cmd} --backing-device <disk-on-peer> --yes");
        println!("  (or just run `twinstor setup` on the peer to pick its disk interactively)");
        println!("\nthe second node creates the SR and finishes the cluster.");
    }

    Ok(())
}

/// The second node must carry the first node's CHAP password: refuse a
/// missing one, and one the first node's published check value disproves.
fn second_node_chap_gate(given: Option<&str>, check: Option<&str>, peer: &str) -> Result<()> {
    let next = format!(
        "pass the password {peer} printed with --chap-password <password> (it is also in \
         /etc/twinstor/twinstor.toml on {peer}, key chap_password), or run `twinstor setup` \
         with no arguments for the wizard"
    );
    let why = format!(
        "with another password the iSCSI login to {peer} fails at the very end, after this \
         host's disk is wiped; nothing was changed on this host"
    );
    match given {
        None => Err(crate::render::CliError::new(
            format!("{peer} is already set up and waiting, and this host needs its CHAP password"),
            next,
        )
        .explain(why)
        .into()),
        Some(p) if chap_verdict(p, check) == ChapVerdict::Differs => {
            Err(crate::render::CliError::new(
                format!("this is not the CHAP password {peer} printed"),
                next,
            )
            .explain(why)
            .into())
        }
        Some(_) => Ok(()),
    }
}

/// The second node must run the first node's topology: a pair where one host
/// replicates over a direct link and the other over the switch alone is not
/// a supported configuration. None when they agree.
fn topology_mismatch(
    first_arbitrated: bool,
    first_direct: Option<IpAddr>,
    given_direct: Option<IpAddr>,
    peer: &str,
) -> Option<crate::render::CliError> {
    let flag = first_direct
        .map(|d| format!("--direct-ip {d}"))
        .unwrap_or_else(|| "--direct-ip <its direct-link IP>".into());
    match (first_arbitrated, given_direct) {
        (true, None) => Some(
            crate::render::CliError::new(
                format!(
                    "{peer} runs in arbitrated mode (a direct cable between the two hosts), and \
                     this command sets up fate-shared mode; nothing was changed"
                ),
                format!("add {flag} to this command"),
            )
            .explain("both hosts of a pair must use the same topology"),
        ),
        (false, Some(_)) => Some(
            crate::render::CliError::new(
                format!(
                    "{peer} runs in fate-shared mode (one network), and this command sets up a \
                     direct link; nothing was changed"
                ),
                "drop --direct-ip from this command",
            )
            .explain("both hosts of a pair must use the same topology"),
        ),
        (true, Some(given)) if first_direct.is_some_and(|f| f != given) => {
            Some(crate::render::CliError::new(
                format!(
                    "--direct-ip {given} is not {peer}'s end of the direct link; nothing was \
                     changed"
                ),
                format!("use {flag}"),
            ))
        }
        _ => None,
    }
}

/// The SR-creation failure when the first node's iSCSI target never accepts
/// this host's login: almost always a CHAP password that differs from the
/// first node's, or a first node whose service is not running.
fn iscsi_login_refused(peer_name: &str, peer_ip: IpAddr) -> crate::render::CliError {
    crate::render::CliError::new(
        format!("{peer_name} ({peer_ip}) refused the iSCSI login after {PROBE_ATTEMPTS} attempts"),
        format!(
            "check the CHAP password on both hosts (chap_password in \
             /etc/twinstor/twinstor.toml) and that `systemctl status twinstor` shows it active \
             on {peer_name}; then run `twinstor setup` here again and choose r"
        ),
    )
    .explain(format!(
        "most likely the CHAP password given here differs from the one {peer_name} printed, \
         or the twinstor service is not running on {peer_name}"
    ))
}

/// Hostnames matter: drbdadm matches `on <name>` sections against `uname -n`,
/// node-ids are assigned by sorted hostname so both nodes agree without
/// talking, and the dual-master keeper tiebreak sorts by name. Two hosts with
/// the same name (the default when operators skip naming) collide on all
/// three, and the failure shows up at the next reboot as missing storage, far
/// from the cause. Refuse at setup instead.
fn validate_node_names(local: &str, peer: &str) -> Result<()> {
    if local == peer {
        bail!(
            "both hosts are named '{local}'. TwinStor keys the DRBD config, the \
             node-id assignment and its recovery tiebreaks on unique hostnames; \
             duplicate names break storage at the next reboot. Rename one host first:\n\
             \x20 xe host-set-hostname-live host-uuid=<uuid> host-name=<new-name>\n\
             then make /etc/hostname match and re-run setup."
        );
    }
    Ok(())
}

/// The peer resolves this host's name through XAPI (`detect_peer_hostname`),
/// while the local DRBD config uses `uname -n`. If the two disagree (possible
/// after a manual rename that updated only one of them), each node writes a
/// .res that names this host differently, and in arbitrated mode the pinned
/// per-path host names then prevent the connection from ever establishing.
fn validate_local_name_matches_xapi(uname: &str, xapi: &str) -> Result<()> {
    if uname != xapi {
        bail!(
            "this host's kernel hostname ('{uname}') and its XAPI hostname record \
             ('{xapi}') disagree. The peer resolves this host via XAPI, so the two \
             nodes would generate DRBD configs that disagree about this node's name. \
             Make them match first:\n\
             \x20 xe host-set-hostname-live host-uuid=<uuid> host-name={uname}\n\
             (or set the kernel hostname to '{xapi}'), then re-run setup."
        );
    }
    Ok(())
}

/// This host's hostname as XAPI records it, or None when XAPI cannot answer
/// (the duplicate-name check above still ran; this cross-check is best-effort).
async fn local_xapi_hostname() -> Option<String> {
    let uuid = local_host_uuid().await?;
    cmd_output(
        "xe",
        &[
            "host-param-get",
            &format!("uuid={uuid}"),
            "param-name=hostname",
        ],
    )
    .await
    .ok()
    .filter(|n| !n.is_empty())
}

/// The iSCSI target name setup gives the TwinStor LUN; the SR's PBDs carry
/// it in their device-config, which finds the SR whatever its name.
pub(crate) const TARGET_IQN: &str = "iqn.2025-01.com.xcp-ng:twinstor-data";

/// What setup sees of an existing installation, read before it changes
/// anything.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PairState {
    /// The pool has a TwinStor SR, found by any of: the SR uuid the daemon
    /// recorded, a PBD whose target is TwinStor's IQN, or the name setup
    /// gave it.
    pub sr_exists: bool,
    /// This host's DRBD disk is UpToDate (the resource is up here).
    pub local_uptodate: bool,
    /// This host's DRBD resource is connected to the peer.
    pub connected: bool,
    /// The peer's disk is UpToDate as this host sees it right now.
    pub peer_uptodate: bool,
    /// Why DRBD's status could not be read here, when it could not: a
    /// refusal that rests on an unread status says so instead of reading as
    /// "the other copy is not current".
    pub drbd_unread: Option<String>,
}

impl PairState {
    /// DRBD on this host holds or replicates a current copy: a pair that may
    /// serve data, even when no SR is found (renamed, or XAPI did not
    /// answer). Detection fails closed on it.
    pub(crate) fn drbd_live(&self) -> bool {
        self.local_uptodate || self.connected
    }

    /// Whether this is a live pair that setup must not wipe. `second_pending`
    /// is the other host's handoff still in the pool DB: the cluster was not
    /// formed (the handoff is removed once the SR exists), so a live DRBD
    /// alone then means a second host whose setup stopped before the SR.
    pub(crate) fn live(&self, second_pending: bool) -> bool {
        self.sr_exists || (self.drbd_live() && !second_pending)
    }
}

/// Whether the TwinStor SR exists, by any of the three signals. Each one
/// alone is enough: a renamed SR misses the name, a fresh install has no
/// recorded uuid.
pub(crate) fn sr_signals(recorded_uuid_exists: bool, by_iqn: bool, by_name: bool) -> bool {
    recorded_uuid_exists || by_iqn || by_name
}

pub(crate) async fn twinstor_sr_exists() -> bool {
    let recorded = match crate::xapi::read_recorded_sr_uuid() {
        Some(u) => crate::xapi::sr_uuid_exists(&u).await,
        None => false,
    };
    sr_signals(
        recorded,
        crate::xapi::discover_sr_uuid_by_iqn(TARGET_IQN)
            .await
            .is_some(),
        crate::xapi::twinstor_sr_uuid_by_name().await.is_some(),
    )
}

pub(crate) async fn live_pair_state() -> PairState {
    // Read twice before giving up: a single failed read (a drbdadm call that
    // met a state change, a timeout) turned a healthy pair into "cannot see
    // the other copy" at a rebuild.
    let mut drbd_unread = None;
    let mut status = None;
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        match crate::cmd::cmd_output_for("drbdadm", &["status", "twinstor-data"], 15).await {
            Ok(text) => match crate::drbd::parse_drbdadm_text(&text) {
                Ok(s) => {
                    status = Some(s);
                    drbd_unread = None;
                    break;
                }
                Err(e) => drbd_unread = Some(format!("{e:#}")),
            },
            Err(e) => drbd_unread = Some(format!("{e:#}")),
        }
    }
    use crate::drbd::{ConnectionState::Connected, DiskState::UpToDate};
    PairState {
        drbd_unread,
        sr_exists: twinstor_sr_exists().await,
        local_uptodate: status.as_ref().is_some_and(|s| s.disk == UpToDate),
        connected: status.as_ref().is_some_and(|s| s.connection == Connected),
        peer_uptodate: status
            .as_ref()
            .is_some_and(|s| s.peer_disk == Some(UpToDate)),
    }
}

/// The CHAP password of the current configuration, if any.
fn existing_chap_password() -> Option<String> {
    crate::config::Config::load(Path::new(CONFIG_PATH))
        .ok()
        .and_then(|c| c.iscsi.chap_password)
}

/// Whether a setup run may go on, given what already exists.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RerunGuard {
    /// No live pair (a first install, or one that stopped before the SR), or
    /// a rebuild of this host while it sees the peer's copy UpToDate.
    Proceed,
    /// A live pair and no rebuild asked: an accidental re-run.
    LiveSr,
    /// A rebuild asked while this host holds the only current copy: wiping
    /// it would lose the data.
    OnlyCurrentCopy,
    /// A rebuild asked while this host cannot see the peer's copy UpToDate
    /// (its DRBD is down, or the peer is): nothing proves a good copy
    /// survives the wipe.
    PeerUnknown,
}

pub(crate) fn rerun_guard(
    live: bool,
    full_sync: bool,
    local_uptodate: bool,
    peer_uptodate: bool,
) -> RerunGuard {
    if !live {
        RerunGuard::Proceed
    } else if !full_sync {
        RerunGuard::LiveSr
    } else if peer_uptodate {
        RerunGuard::Proceed
    } else if local_uptodate {
        RerunGuard::OnlyCurrentCopy
    } else {
        RerunGuard::PeerUnknown
    }
}

/// The documented way to give a host of a live pair a fresh copy.
const REPLACE_BACKING_HINT: &str = "to give this host a new disk, use `twinstor replace-backing \
     <new-device>`, which copies the data back from the other host";

/// The refusal for a guard that stops setup, with the way out.
pub(crate) fn rerun_refusal(
    guard: RerunGuard,
    peer: &str,
    drbd_unread: Option<&str>,
) -> Option<crate::render::CliError> {
    match guard {
        RerunGuard::Proceed => None,
        RerunGuard::LiveSr => Some(
            crate::render::CliError::new(
                "this pool already has a live TwinStor pair, so this host's copy is live; \
                 nothing was changed",
                format!(
                    "if the pair works, there is nothing to do (check it with `twinstor \
                     status`); {REPLACE_BACKING_HINT}"
                ),
            )
            .explain("running setup again would erase this host's TwinStor disk"),
        ),
        RerunGuard::OnlyCurrentCopy => Some(
            crate::render::CliError::new(
                format!(
                    "this host holds the only current copy of the data ({peer}'s copy is not \
                     UpToDate); nothing was changed"
                ),
                "wait until `twinstor status` shows both copies UpToDate",
            )
            .explain("rebuilding this host would erase the only good copy"),
        ),
        RerunGuard::PeerUnknown if drbd_unread.is_some() => Some(
            crate::render::CliError::new(
                format!(
                    "this pool already has a TwinStor SR, and DRBD's status could not be read \
                     on this host ({}); nothing was changed",
                    drbd_unread.unwrap_or_default()
                ),
                format!(
                    "check `drbdadm status twinstor-data` here; when it shows {peer}'s copy \
                     UpToDate, run this again"
                ),
            )
            .explain("erasing this host's disk is only safe while the other copy is current"),
        ),
        RerunGuard::PeerUnknown => Some(
            crate::render::CliError::new(
                format!(
                    "this pool already has a TwinStor SR, and this host cannot see {peer}'s \
                     copy as UpToDate; nothing was changed"
                ),
                format!(
                    "bring {peer} back and check `twinstor status` there; {REPLACE_BACKING_HINT}"
                ),
            )
            .explain("erasing this host's disk is only safe while the other copy is current"),
        ),
    }
}

/// Refuse a deployment whose fence-peer would have nothing to probe. The
/// handler collects the default gateway at fence time plus the ping-targets
/// file; with an empty set every invocation falls through to suspend-io and
/// yield, so a plain peer host death freezes the healthy survivor too and a
/// one-node failure becomes a full-pool outage, worse than no HA at all.
/// Isolated industrial and air-gapped segments often have no default gateway
/// on the storage network.
fn tiebreaker_gate(
    have_targets: bool,
    have_gateway: bool,
    allow_no_tiebreaker: bool,
) -> Result<()> {
    if have_targets || have_gateway {
        return Ok(());
    }
    if allow_no_tiebreaker {
        println!(
            "  Override (--allow-no-tiebreaker): with no gateway and no ping targets, any\n\
             \x20 replication interruption, including the peer simply dying, freezes this\n\
             \x20 node's storage until the peer returns. HA will not restart VMs anywhere."
        );
        return Ok(());
    }
    bail!(
        "no partition tiebreaker: no default gateway detected and no --ping-target \
         given. The fence-peer handler would have nothing to probe and would freeze \
         this node on any replication interruption, including a plain peer host \
         death: a 1-node failure would take down the whole pool. Add at least one \
         always-on local IP with --ping-target <ip> (a managed switch, a router, any \
         device that proves this node can still serve clients). If this site \
         deliberately accepts freeze-on-disconnect semantics, re-run with \
         --allow-no-tiebreaker."
    );
}

/// Write /etc/twinstor/ping-targets for the fence-peer handler.
///
/// The default gateway is always probed by the handler, so this file only
/// holds *additional* targets. The list is any-of-N: a node survives if it
/// can reach any target. Extra local always-on IPs (a managed switch, a
/// second router) stop one flaky device from fencing both nodes at once.
async fn write_ping_targets(targets: &[IpAddr]) -> Result<()> {
    let gateway = detect_default_gateway().await;

    let mut body = String::from(
        "# TWINSTOR fence-peer ping targets (any-of-N partition tiebreaker).\n\
         # The default gateway is always probed automatically; the entries below\n\
         # are additional local always-on IPs (e.g. your managed switch's\n\
         # management address, a second router). One IP per line; '#' comments.\n\
         #\n\
         # Probing more local targets makes a node less likely to self-fence on a\n\
         # single flaky device. Prefer local targets that prove you can still\n\
         # serve clients, not an internet host (which is only reachable via the\n\
         # gateway anyway).\n",
    );

    if targets.is_empty() {
        body.push_str("#\n# Example:\n#   192.0.2.2\n");
    } else {
        body.push('\n');
        for t in targets {
            body.push_str(&t.to_string());
            body.push('\n');
        }
    }

    write_managed(PING_TARGETS_PATH, &body, 0o644)
        .await
        .context("writing ping-targets")?;
    println!("wrote {PING_TARGETS_PATH}");

    if targets.is_empty() {
        match &gateway {
            Some(gw) => {
                println!(
                    "{}",
                    crate::render::wrap_after(
                        "  note: ",
                        &format!(
                            "no extra ping targets set. Only the default gateway ({gw}) will be \
                             used as the partition tiebreaker. Recommended: add a local \
                             always-on IP (e.g. your switch) with --ping-target, or edit \
                             {PING_TARGETS_PATH}."
                        )
                    )
                );
            }
            None => println!(
                "{}",
                crate::render::wrap_after(
                    "  warning: ",
                    "no extra ping targets set and no default gateway detected \
                     (--allow-no-tiebreaker accepted). The fence-peer handler has nothing to \
                     probe and will freeze this node on any DRBD disconnect."
                )
            ),
        }
    } else {
        // Check the targets now so a typo shows up at setup, not at the first
        // partition.
        for t in targets {
            let ok = tokio::process::Command::new("ping")
                .args(["-c", "1", "-W", "2", &t.to_string()])
                .output()
                .await
                .map(|o| o.status.success())
                .unwrap_or(false);
            if ok {
                println!("  ping target {t}: reachable");
            } else {
                println!("  ping target {t}: WARNING unreachable right now (check the address)");
            }
        }
    }

    Ok(())
}

/// `c-fill-target` for the `.res`, picked by link speed. DRBD's default keeps
/// so little resync data in flight that resync caps near 95 MiB/s whatever the
/// link speed; a larger fill target unlocks fast links. On slow links a large
/// fill only makes application writes queue behind resync traffic, so below
/// 10 GbE, and for an unknown speed, the small value is used.
pub(crate) fn resync_fill_target(link_mbps: Option<u32>) -> &'static str {
    match link_mbps {
        Some(m) if m >= 10_000 => "10M",
        _ => "1M",
    }
}

/// `c-min-rate` for the `.res`: the floor below which application I/O does not
/// throttle the resync. DRBD's 250k default lets the resync collapse under load
/// (to a few MB/s on a fast link), leaving the pool single-copy far too long and
/// risking the reboot-drain hold cap. Raised to favour redundancy, scaled by
/// topology: 80% of the link on a dedicated direct link (arbitrated, nothing else
/// uses the wire), 50% on a shared link (fate-shared, leaving headroom for
/// management, XHA heartbeat, iSCSI and VM traffic; a starved heartbeat could
/// cause a fence). Capped at c-max-rate (800M; a floor above the ceiling is
/// invalid) and floored at 10 MB/s. An unknown link is treated as 1 GbE.
pub(crate) fn resync_min_rate(link_mbps: Option<u32>, arbitrated: bool) -> String {
    format!("{}M", min_rate_mbytes(link_mbps, arbitrated))
}

fn min_rate_mbytes(link_mbps: Option<u32>, dedicated: bool) -> u32 {
    let mbps = link_mbps.unwrap_or(1000); // unknown: assume 1 GbE
    let link_mbytes = mbps / 8; // Mb/s to MB/s
    let pct = if dedicated { 80 } else { 50 }; // dedicated vs shared link
    (link_mbytes.saturating_mul(pct) / 100).clamp(10, 800) // floor 10, cap c-max-rate
}

/// The resync controller values for the `.res`: `(c-fill-target, c-min-rate)`.
/// Fate-shared: both from the one switched link (`direct_mbps` is `None`).
/// Arbitrated: the resync rides the direct cable, so the fill target is sized
/// from it (the switched link's speed when the cable's is unknown). The floor
/// must hold on whichever path DRBD uses: with the cable down the resync rides
/// the switched link beside the XHA heartbeat, iSCSI and VM traffic, so it is
/// the lower of 80% of the cable and half of the switched link.
pub(crate) fn resync_sizing(
    switched_mbps: Option<u32>,
    arbitrated: bool,
    direct_mbps: Option<u32>,
) -> (&'static str, String) {
    if !arbitrated {
        return (
            resync_fill_target(switched_mbps),
            resync_min_rate(switched_mbps, false),
        );
    }
    let cable = direct_mbps.or(switched_mbps);
    let floor = min_rate_mbytes(cable, true).min(min_rate_mbytes(switched_mbps, false));
    (resync_fill_target(cable), format!("{floor}M"))
}

/// Preflight the direct link before making it the default replication path.
/// Reachability is a hard requirement (replication lands there on
/// every connect); MTU and link speed are advisory, matching the other
/// per-mode preflight checks. A degraded but working cable slows every
/// synchronous write and nothing else uses that wire to reveal it, so catch
/// it at setup time.
async fn validate_direct_link(peer_direct: IpAddr) -> Result<()> {
    let peer = peer_direct.to_string();
    // 3 attempts: a single lost packet must not fail a setup.
    let mut reachable = false;
    for _ in 0..3 {
        if tokio::process::Command::new("ping")
            .args(["-c", "1", "-W", "2", &peer])
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            reachable = true;
            break;
        }
    }
    if !reachable {
        bail!(
            "the peer direct-link IP {peer} does not answer ping. The direct link is \
             the default replication path, so it must work before setup can trust it: \
             check the cable, the peer's direct interface configuration, and that the \
             peer host is up."
        );
    }
    println!("  direct link {peer}: reachable");

    // MTU blackhole probe: a full-MTU do-not-fragment ping catches a mismatch
    // (jumbo frames on one side only, for example) that small frames pass
    // but replication traffic hits immediately.
    let dev_mtu: Option<(String, u32)> = async {
        let out = cmd_output("ip", &["route", "get", &peer]).await.ok()?;
        let dev = out
            .split_whitespace()
            .skip_while(|w| *w != "dev")
            .nth(1)?
            .to_string();
        let mtu = tokio::fs::read_to_string(format!("/sys/class/net/{dev}/mtu"))
            .await
            .ok()?
            .trim()
            .parse::<u32>()
            .ok()?;
        Some((dev, mtu))
    }
    .await;
    if let Some((dev, mtu)) = dev_mtu {
        // IPv4 header (20) + ICMP header (8).
        let payload = mtu.saturating_sub(28).to_string();
        let ok = tokio::process::Command::new("ping")
            .args(["-c", "1", "-W", "2", "-M", "do", "-s", &payload, &peer])
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ok {
            println!(
                "{}",
                crate::render::wrap_after(
                    "  WARNING: ",
                    &format!(
                        "a full-MTU ({mtu} on {dev}) do-not-fragment ping to {peer} fails: MTU \
                         mismatch on the direct link. Replication will underperform or stall on \
                         large writes; align the MTU on both ends."
                    )
                )
            );
        }
    }

    if let Some(speed) = detect_link_speed_mbps(peer_direct).await {
        if speed < 1000 {
            println!(
                "{}",
                crate::render::wrap_after(
                    "  WARNING: ",
                    &format!(
                        "the direct link negotiated only {speed} Mbps. Every synchronous write \
                         rides this cable; check for a bad cable/NIC or autonegotiation failure."
                    )
                )
            );
        } else {
            println!("  direct link speed: {speed} Mbps");
        }
    }
    Ok(())
}

/// Best-effort link speed (Mbps) of the interface routing to the peer.
/// Handles the XCP-ng case where the route device is an OVS bridge: the
/// speed is read from the bridge's physical member ports.
pub(crate) async fn detect_link_speed_mbps(peer_ip: IpAddr) -> Option<u32> {
    let dev = cmd_output("ip", &["route", "get", &peer_ip.to_string()])
        .await
        .ok()?;
    let dev = dev
        .split_whitespace()
        .skip_while(|w| *w != "dev")
        .nth(1)?
        .to_string();

    async fn sysfs_speed(dev: &str) -> Option<u32> {
        let s = tokio::fs::read_to_string(format!("/sys/class/net/{dev}/speed"))
            .await
            .ok()?;
        s.trim()
            .parse::<i64>()
            .ok()
            .filter(|v| *v > 0)
            .map(|v| v as u32)
    }

    if let Some(s) = sysfs_speed(&dev).await {
        return Some(s);
    }
    // OVS bridge: read the member ports' speed.
    if let Ok(ports) = cmd_output("ovs-vsctl", &["list-ports", &dev]).await {
        for port in ports.lines() {
            if let Some(s) = sysfs_speed(port.trim()).await {
                return Some(s);
            }
        }
    }
    None
}

/// Resolve a block device to a stable `/dev/disk/by-id` alias. Device-mapper
/// targets (LVM LVs) already have stable user-facing names and pass through
/// unchanged. Raw disks without a stable alias are refused: a volatile name in
/// the DRBD config can later point DRBD at the wrong disk.
async fn stable_device_path(dev: &Path) -> Result<PathBuf> {
    let real = tokio::fs::canonicalize(dev)
        .await
        .context("resolving backing device")?;
    let real_name = real
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if real_name.starts_with("dm-") {
        return Ok(dev.to_path_buf());
    }
    // ZFS zvols never get /dev/disk/by-id aliases, but udev's zvol rules
    // provide an equally stable name: /dev/zvol/<pool>/<dataset>, derived
    // from the dataset name (not enumeration order). Accept a given
    // /dev/zvol/* path as-is, and reverse-resolve a raw /dev/zdN to its
    // zvol alias. Community-supported: durability then depends on ZFS
    // (ZIL, sync property) below DRBD.
    if real_name.starts_with("zd") {
        let alias = if dev.starts_with("/dev/zvol/") {
            Some(dev.to_path_buf())
        } else {
            zvol_alias_for(&real, Path::new("/dev/zvol")).await
        };
        match alias {
            Some(p) => {
                println!(
                    "  device:  {} is a ZFS zvol (community-supported). Flush durability\n\
                     \x20          is governed by ZFS below DRBD: keep the dataset's sync\n\
                     \x20          property at 'standard' (never 'disabled').",
                    p.display()
                );
                return Ok(p);
            }
            None => bail!(
                "{} is a ZFS zvol but no /dev/zvol/<pool>/<dataset> alias resolves to it; \
                 refusing to write the volatile zd name into the DRBD config. Check \
                 `udevadm trigger` / the zfs udev rules, then pass the /dev/zvol path.",
                dev.display()
            ),
        }
    }

    let mut best: Option<(u8, PathBuf)> = None;
    let mut entries = tokio::fs::read_dir("/dev/disk/by-id")
        .await
        .context("reading /dev/disk/by-id")?;
    while let Some(e) = entries.next_entry().await? {
        let name = e.file_name().to_string_lossy().to_string();
        let Ok(target) = tokio::fs::canonicalize(e.path()).await else {
            continue;
        };
        if target != real {
            continue;
        }
        // Prefer model+serial names (readable, printable on a disk label)
        // over the eui/wwn forms. For mdraid, prefer the array-UUID alias:
        // md-name-* embeds the array name and creating host, both of which
        // can change on a rename or reassembly, while md-uuid-* comes from the
        // member superblocks and survives both.
        let score = if name.starts_with("nvme-eui.")
            || name.starts_with("wwn-")
            || name.starts_with("md-uuid-")
        {
            2
        } else if name.starts_with("nvme-") || name.starts_with("ata-") || name.starts_with("scsi-")
        {
            3
        } else {
            1
        };
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, e.path()));
        }
    }
    match best {
        Some((_, p)) => Ok(p),
        None => bail!(
            "no stable /dev/disk/by-id alias found for {}; refusing to write a volatile \
             device name into the DRBD config (device enumeration can change across boots \
             and point DRBD at a different disk)",
            dev.display()
        ),
    }
}

/// DRBD `ping-timeout` (tenths of a second): how long DRBD waits for a ping
/// reply, and in dual-primary for a missing ack packet, before it drops the
/// connection. A link that loses packets without going down needs TCP
/// retransmits (the first after 200 ms, then backing off), so at 0.5 s a
/// 20% loss made DRBD drop and reconnect the link many times a minute, and
/// every drop started a fence-peer round. Fate-shared mode waits 3 s; the
/// cost is that a dead peer is noticed up to 2.5 s later, small next to the
/// XHA timeout. Arbitrated mode keeps 0.5 s: there the same timer decides how
/// fast replication moves from a failed direct cable to the switched path,
/// and heavy loss hurts only when both paths lose packets at once.
pub(crate) fn drbd_ping_timeout(arbitrated: bool) -> u32 {
    if arbitrated { 5 } else { 30 }
}

/// Render the full DRBD resource file from its variable inputs. Shared
/// between setup (initial write) and `regenerate-config` (upgrading a
/// setup-time file in place), so the two can never drift.
pub(crate) fn render_res_file(
    res: &str,
    fencing_policy: &str,
    ping_timeout: u32,
    fill_target: &str,
    min_rate: &str,
    topology: &str,
) -> String {
    format!(
        r#"# twinstor-config-version: {CONFIG_VERSION}
resource {res} {{
    protocol C;
    options {{
        # When a Primary has no up-to-date data reachable (local Inconsistent
        # mid-resync while the peer is momentarily unreachable, e.g. a node
        # mid split-brain loser-resolution), suspend I/O instead of returning a
        # hard error. A hard error propagates through the still-live iSCSI /
        # multipath path (which queue_if_no_path cannot hold: it only queues on
        # *no path*, not on an error returned via a live path) straight to the
        # guest, wedging a booting VM at initramfs or corrupting a running
        # guest's filesystem on a torn write. suspend-io blocks the bio and
        # resumes transparently the instant data is accessible again (~1s once
        # resync completes); Linux blkfront waits on the ring, Windows xenvbd
        # tolerates its 120s disk timeout; both ride the stall.
        on-no-data-accessible suspend-io;
    }}
    handlers {{
        fence-peer "/usr/lib/drbd/twinstor-fence-peer.sh";
        split-brain "/usr/lib/drbd/twinstor-split-brain.sh";
    }}
    startup {{
        # Honour a startup connection-wait before the daemon promotes, so a
        # staggered double reboot does not split the pair. DRBD
        # selects the budget from its persisted metadata for free: a node
        # that was a healthy pair when it went down boots non-degraded and
        # waits wfc-timeout (long enough for the peer to finish booting, so
        # they connect instead of both promoting Primary alone and
        # splitting); a node that already knew the peer was gone boots
        # degraded and waits only degr-wfc-timeout, serving fast. The daemon
        # drives this via `drbdadm wait-connect` in try_go_online; the
        # in-daemon ceiling (state_machine.rs CONNECT_WAIT_CEILING) must
        # exceed wfc-timeout.
        wfc-timeout 90;
        degr-wfc-timeout 10;
        outdated-wfc-timeout 10;
    }}
    disk {{
        on-io-error detach;
        fencing {fencing_policy};
        # Resync controller (SyncTarget side). c-fill-target unlocks fast links
        # (the DRBD default caps resync near ~95 MiB/s regardless of link speed);
        # c-max-rate is the ceiling. c-min-rate is the redundancy-first fix:
        # DRBD's 250k default is the resync-vs-application-I/O floor and collapses
        # the resync under app I/O (down to ~6 MB/s during a rolling
        # update), leaving the pool single-copy far too long and nearly capping the
        # reboot-drain hold. Raised, topology-scaled (see resync_sizing()),
        # so the resync keeps making real progress under
        # load and the single-copy window / drain hold stay bounded.
        c-fill-target {fill_target};
        c-max-rate 800M;
        c-min-rate {min_rate};
    }}
    net {{
        allow-two-primaries;
        timeout 50;
        ping-int 2;
        ping-timeout {ping_timeout};
        ko-count 3;
        # Resync throughput: DRBD's default (2048 pages, 8 MiB) is below the
        # c-fill-target above and paces the resync at about 110 MB/s; see
        # DRBD_MAX_BUFFERS. Changeable live (drbdadm adjust, no reconnect).
        max-buffers {DRBD_MAX_BUFFERS};
        # Never let DRBD silently auto-discard a diverged copy. In all split-brain
        # cases, including 0-primary (both nodes Secondary at reconnect, which the
        # heal/demote path transiently creates), DRBD disconnects and fires the
        # split-brain handler; twinstor then resolves deterministically, loudly, and
        # freshness-aware (never rolls back the fresher copy). The old
        # `after-sb-0pri discard-zero-changes` let DRBD auto-pick a winner with no
        # handler and no daemon control, silently rolling back a whole SR and
        # corrupting every guest on it.
        after-sb-0pri disconnect;
        after-sb-1pri disconnect;
        after-sb-2pri disconnect;
        # Online-verify checksum: without it every
        # `drbdadm verify` fails "Need a verify algorithm", and after any
        # lopsided recovery (rebuilt backing, force-promote) an online verify
        # is exactly the right integrity check, so it must work out of the
        # box. crc32c: hardware-accelerated, ample for scrub-grade detection.
        # Note: the verify-findings repair is `drbdsetup invalidate-remote
        # <res> <peer> 0 --reset-bitmap=no` from the verify initiator (a plain
        # disconnect/connect discards the findings).
        verify-alg crc32c;
    }}
{topology}
}}
"#
    )
}

/// Find the /dev/zvol symlink that resolves to `real` (a /dev/zdN node).
/// Bounded recursive walk: pools nest datasets, so the alias can live at
/// any depth under the zvol root.
async fn zvol_alias_for(real: &Path, zvol_root: &Path) -> Option<PathBuf> {
    let mut stack = vec![(zvol_root.to_path_buf(), 0u32)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 6 {
            continue;
        }
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
            continue;
        };
        while let Ok(Some(e)) = entries.next_entry().await {
            let p = e.path();
            let Ok(ft) = e.file_type().await else {
                continue;
            };
            if ft.is_dir() {
                stack.push((p, depth + 1));
            } else if let Ok(target) = tokio::fs::canonicalize(&p).await
                && target == real
            {
                return Some(p);
            }
        }
    }
    None
}

/// Hide the raw DRBD backing device from LVM, in the system LVM config and
/// in SM's private tree (XCP-ng SM runs its LVM calls with
/// `LVM_SYSTEM_DIR=/etc/lvm/master`). The VG on the exported LUN is also
/// visible through the raw backing device (DRBD keeps its metadata at the
/// end of the device, so the PV label at the start shows through), giving
/// LVM a duplicate PV. That is a data hazard (the VG could be activated
/// directly on the backing, bypassing DRBD) and it breaks SR attach: sm's
/// PV identity check runs `scsi_id` against every PV path, which fails on a
/// non-SCSI (NVMe) backing device.
async fn install_lvm_filter(backing: &Path) -> Result<()> {
    // Raw-disk by-id paths and zvols expose the duplicate PV under another
    // name (the underlying sdX/zdN node); LV-backed setups have nothing to
    // hide.
    if !backing.starts_with("/dev/disk/by-id") && !backing.starts_with("/dev/zvol/") {
        return Ok(());
    }
    let name = backing
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    for conf in ["/etc/lvm/lvm.conf", "/etc/lvm/master/lvm.conf"] {
        let content = match tokio::fs::read_to_string(conf).await {
            Ok(c) => c,
            Err(_) => {
                println!("  note: {conf} not found, skipping LVM filter");
                continue;
            }
        };
        // None means the filter is already present.
        if let Some(patched) = patch_lvm_global_filter(&content, &name) {
            // LVM commands, the storage manager's included, parse this file
            // at any moment.
            crate::cli::write_atomic_mode(std::path::Path::new(conf), patched.as_bytes(), 0o644)
                .await
                .with_context(|| format!("writing {conf}"))?;
            println!(
                "{}",
                crate::render::wrap_after("LVM filter: ", &format!("hiding {name} in {conf}"))
            );
        }
    }
    let _ = run_cmd("pvscan", &["--cache"]).await;
    Ok(())
}

/// Add a reject pattern for `name` to the active `global_filter` in an
/// lvm.conf, or create one inside `devices {` if none is active. Returns
/// `None` when the filter is already present.
fn patch_lvm_global_filter(content: &str, name: &str) -> Option<String> {
    if content.contains(name) {
        return None;
    }
    let reject = format!("\"r|{name}|\"");

    let mut out: Vec<String> = Vec::new();
    let mut patched = false;
    for line in content.lines() {
        let t = line.trim_start();
        if !patched && !t.starts_with('#') && t.starts_with("global_filter") && t.contains('[') {
            out.push(line.replacen(
                "global_filter = [",
                &format!("global_filter = [ {reject},"),
                1,
            ));
            patched = true;
        } else {
            out.push(line.to_string());
        }
    }
    if !patched {
        let mut with_insert: Vec<String> = Vec::new();
        for line in out {
            let is_devices = line.trim_start().starts_with("devices {");
            with_insert.push(line);
            if !patched && is_devices {
                with_insert.push(format!("\tglobal_filter = [ {reject} ]"));
                patched = true;
            }
        }
        out = with_insert;
    }
    if !patched {
        // No devices section either: append one.
        out.push(format!("devices {{\n\tglobal_filter = [ {reject} ]\n}}"));
    }
    Some(out.join("\n") + "\n")
}

/// Best-effort default gateway from the routing table, for setup messages.
pub(crate) async fn detect_default_gateway() -> Option<String> {
    let text = crate::cmd::cmd_output_for("ip", &["route", "show", "default"], 10)
        .await
        .ok()?;
    text.split_whitespace()
        .skip_while(|w| *w != "via")
        .nth(1)
        .map(|s| s.to_string())
}

/// Whether `addr` answers ICMP echo: three packets 200 ms apart, any reply
/// counts, so one lost packet does not read as silence.
pub(crate) async fn answers_ping(addr: &str) -> bool {
    matches!(
        crate::cmd::cmd_status_for("ping", &["-c", "3", "-i", "0.2", "-W", "1", addr], 6).await,
        Ok((true, _, _))
    )
}

/// How to make the client network readable again when the gateway stays
/// silent. It says that a ping target does not do it: the two lists look
/// alike and serve different checks.
pub(crate) const GATEWAY_SILENT_REMEDY: &str = "Allow ICMP echo from both hosts on the gateway, or run `twinstor client-probe set <IP>` \
     on each host with an always-on address on the gateway's network. A ping target is not \
     used for this check; the same address can be both.";

/// The same when a client probe is set and does not answer either.
pub(crate) const PROBE_SILENT_REMEDY: &str = "Check the client probe and the gateway. `twinstor client-probe show` says what answers; \
     `twinstor client-probe set <IP>` on each host names other addresses.";

/// What a client network that never answers costs the isolation checks, in
/// each mode. `probe_set`: a client probe is set, and a host whose list has
/// not answered since it started watching decides nothing about isolation,
/// so no host is stopped; with the gateway alone the checks act on "down".
pub(crate) fn gateway_silent_mode_cost(arbitrated: bool, probe_set: bool) -> &'static str {
    match (arbitrated, probe_set) {
        (true, false) => {
            "Without an answer: the two hosts cannot hold their VMs through a switch outage \
             (pool HA may reboot both), a pool member that loses its switch link is not \
             stopped (its VMs are not restarted on the other host), and the pool master is \
             taken for isolated and stopped whenever the other host stops answering it over \
             the gateway network while replication continues (the other host lost its switch \
             link, or its address is not on that network): after 1 minute when it runs no VM, \
             after 10 minutes with pool HA on when it runs some."
        }
        (true, true) => {
            "Without an answer: the two hosts cannot hold their VMs through a switch outage \
             (pool HA may reboot both), and a host that loses its switch link is not stopped \
             (its VMs are not restarted on the other host)."
        }
        (false, _) => {
            "Without an answer: a host that comes back disabled after a failure is not enabled \
             again automatically."
        }
    }
}

/// What a silent default gateway costs in each mode: the daemon reads "this
/// host still reaches the client network" from it, and the fence-peer
/// handler probes it first. `only_tiebreaker`: no other ping target is
/// configured.
pub(crate) fn gateway_silent_cost(arbitrated: bool, only_tiebreaker: bool) -> String {
    let tiebreaker = if only_tiebreaker {
        "It is also the only tiebreaker target: on any replication loss both hosts freeze their \
         storage."
    } else {
        "After a replication loss each host also waits a few seconds for an answer before it \
         tries the other ping targets."
    };
    format!(
        "{} {tiebreaker}",
        gateway_silent_mode_cost(arbitrated, false)
    )
}

/// A default gateway that does not answer ping now, with its cost. One text
/// for setup and doctor.
pub(crate) fn gateway_silent_text(gw: &str, arbitrated: bool, only_tiebreaker: bool) -> String {
    format!(
        "the default gateway ({gw}) does not answer ping from this host. TwinStor pings it to \
         tell whether a host still reaches the client network. {}",
        gateway_silent_cost(arbitrated, only_tiebreaker)
    )
}

/// Since when a client network is called silent. The daemon knows what
/// answered since it started watching: from boot, or from a later start or
/// change of list when nothing was recorded before.
pub(crate) const SILENT_SINCE: &str = "since boot (or since the daemon started watching it)";

/// A client network that has not answered ping since the daemon started
/// watching it (the default gateway, and the client probes when some are
/// set), with its cost: the text of the daemon's alert. `gw` is `None` on a
/// host with no default route.
pub(crate) fn gateway_silent_since_boot_text(
    gw: Option<&str>,
    probes: &str,
    arbitrated: bool,
    only_tiebreaker: bool,
) -> String {
    let subject = match (probes.is_empty(), gw) {
        (true, gw) => format!(
            "the default gateway ({}) has not answered ping {SILENT_SINCE}: it is down, or it \
             drops ICMP echo from this host. TwinStor pings it",
            gw.unwrap_or("none")
        ),
        (false, Some(gw)) => format!(
            "neither the client probe ({probes}) nor the default gateway ({gw}) has answered \
             ping {SILENT_SINCE}. TwinStor pings them"
        ),
        (false, None) => format!(
            "the client probe ({probes}) has not answered ping {SILENT_SINCE}, and this host \
             has no default gateway. TwinStor pings it"
        ),
    };
    let cost = if probes.is_empty() {
        gateway_silent_cost(arbitrated, only_tiebreaker)
    } else {
        gateway_silent_mode_cost(arbitrated, true).to_string()
    };
    format!("{subject} to tell whether a host still reaches the client network. {cost}")
}

/// The fact setup prints on its own line when the gateway is silent, no
/// client probe is set, and the other host's address is not reached over the
/// gateway network (`why`): the pool master is then taken for isolated for
/// as long as replication runs, not only when the other host loses a link.
pub(crate) fn master_stop_expected_text(peer_ip: &str, why: &str) -> String {
    format!(
        "the other host's address ({peer_ip}) cannot be pinged over the gateway network \
         ({why}). With a gateway that does not answer, the pool master is taken for isolated \
         as soon as replication runs, and stopped: after 1 minute when it runs no VM, after 10 \
         minutes with pool HA on when it runs some. Make the gateway answer or set a client \
         probe before this pool carries VMs."
    )
}

/// What setup prints about a default gateway that does not answer ping
/// now, and whether it is the full warning (the cost of a gateway that
/// never answers). With a client probe set, the probe is pinged beside it:
/// a note. When the daemon saw the client network answer earlier since
/// boot, this is an outage: a note too, without the cost of a gateway that
/// never answers.
pub(crate) fn silent_gateway_report(
    gw: &str,
    probe_set: bool,
    answered_earlier: bool,
    arbitrated: bool,
    extra_targets: bool,
) -> (bool, String) {
    if probe_set {
        return (
            false,
            format!(
                "note: the default gateway ({gw}) does not answer ping from this host; the \
                 client probe is pinged beside it."
            ),
        );
    }
    if answered_earlier {
        return (
            false,
            format!(
                "note: the default gateway ({gw}) does not answer ping now. It answered \
                 earlier since boot, so this is an outage, or this host is cut off from it."
            ),
        );
    }
    (
        true,
        format!(
            "WARNING: {} {GATEWAY_SILENT_REMEDY}",
            gateway_silent_text(gw, arbitrated, !extra_targets)
        ),
    )
}

/// Ping the default gateway and say what a silent one costs in the chosen
/// mode: many gateways drop ICMP from servers, and nothing else reports it
/// before the first incident. `peer_ip` is the other host's address, for
/// the arbitrated case where it is not on the gateway network.
async fn report_gateway_answer(arbitrated: bool, extra_targets: bool, peer_ip: &str) {
    let Some(gw) = detect_default_gateway().await else {
        return;
    };
    if answers_ping(&gw).await {
        return;
    }
    let status = std::fs::read_to_string(crate::state_machine::CLIENT_NET_STATUS_PATH.as_str())
        .unwrap_or_default();
    let answered_earlier = matches!(
        crate::state_machine::client_net_state(&status, crate::heal_state::unix_now()),
        crate::state_machine::ClientNetState::Ok | crate::state_machine::ClientNetState::NoAnswer
    );
    let (never_answers, text) = silent_gateway_report(
        &gw,
        !crate::client_probe::local().is_empty(),
        answered_earlier,
        arbitrated,
        extra_targets,
    );
    println!("{}", crate::render::wrap_prefixed("  ", 2, 4, &text));
    if never_answers
        && arbitrated
        && let Some(why) = crate::state_machine::peer_off_gateway_network(peer_ip).await
    {
        println!(
            "{}",
            crate::render::wrap_after("  WARNING: ", &master_stop_expected_text(peer_ip, &why))
        );
    }
}

/// Where a client probe list comes from at setup, which decides what a list
/// that fails its check does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeSource {
    /// Given on this host (the flag, the wizard's answer).
    Given,
    /// The first host's list, taken by the second.
    Inherited,
    /// Set on this host before this run, and handed on by it.
    AlreadySet,
}

/// What setup does with a client probe list that failed its check (`why`):
/// `Err` stops setup before anything is written, `Ok` is a warning to print
/// and the list is kept. A list given here is refused. The first host's
/// list is kept on the second even when it cannot be confirmed from there:
/// two different lists are worse than one unconfirmed, and a host whose
/// list has not answered decides nothing about isolation. A list already
/// set is kept too: setup did not choose it.
/// `text` ending with exactly one full stop.
fn sentence(text: &str) -> String {
    format!("{}.", text.trim_end().trim_end_matches(['.', ';']))
}

pub(crate) fn client_probe_setup_outcome(
    source: ProbeSource,
    why: &crate::client_probe::Refusal,
    peer_name: &str,
) -> std::result::Result<String, String> {
    match source {
        ProbeSource::Given => Err(format!(
            "{}. {} Fix the address (or name another one that answers), or, to install \
             without an answering address on the client network, leave out --client-probe \
             and add {SILENT_CLIENT_NETWORK_FLAG}: the pool then starts in a fault state \
             that status and doctor keep reporting.",
            why.text(),
            sentence(&capitalized(&why.hint()))
        )),
        ProbeSource::Inherited => Ok(format!(
            "the client probe set on {peer_name} cannot be confirmed from this host: {}. It is \
             kept so that both hosts hold the same list. Until one of its addresses answers \
             from this host, this host takes no decision about a host cut off from the client \
             network. Check it after setup with `twinstor client-probe show`.",
            why.text()
        )),
        ProbeSource::AlreadySet => Ok(format!(
            "the client probe already set on this host cannot be confirmed: {}. It is kept, \
             and handed to {peer_name}. Check it with `twinstor client-probe show`, and change \
             it on both hosts with `twinstor client-probe set`.",
            why.text()
        )),
    }
}

/// Whether setup writes the client probe file: yes for a list given here
/// and for the first host's list, an empty one included (the file is then
/// removed); no for a list that is the file itself.
pub(crate) fn client_probe_file_follows(source: ProbeSource) -> bool {
    source != ProbeSource::AlreadySet
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// How many times to probe the peer's iSCSI target for the LUN before giving
/// up, and the delay between tries. The peer daemon brings its target up
/// asynchronously after promotion, so the target can take a moment to start
/// answering CHAP discovery.
const PROBE_ATTEMPTS: u32 = 10;
const PROBE_RETRY_SECS: u64 = 2;

async fn create_sr(
    local_ip: IpAddr,
    peer_ip: IpAddr,
    peer_name: &str,
    iqn: &str,
    chap_user: &str,
    chap_password: &str,
    arbitrated: bool,
) -> Result<()> {
    // Enable multipath on both hosts. multipathhandle=dmp must be set
    // alongside multipathing=true: with it unset on a fresh host, SM tries to
    // O_EXCL-open the raw scsi- path that multipathd has already claimed, which
    // fails EBUSY (SR_BACKEND_FAILURE_47) at sr-create. dmp is the standard
    // XCP-ng value and is harmless where already set, so apply it unconditionally.
    println!("enabling multipath on both hosts...");
    let hosts = cmd_output("xe", &["host-list", "--minimal"]).await?;
    for host_uuid in hosts.split(',') {
        let host_uuid = host_uuid.trim();
        if host_uuid.is_empty() {
            continue;
        }
        let _ = run_cmd(
            "xe",
            &[
                "host-param-set",
                &format!("uuid={host_uuid}"),
                "multipathing=true",
                "other-config:multipathhandle=dmp",
            ],
        )
        .await;
    }

    // Discover both iSCSI targets so multipath has two paths from the start.
    // CHAP-aware: the targets enforce discovery auth (see iscsi.rs).
    println!("discovering iSCSI targets on both portals...");
    for ip in [&peer_ip.to_string(), &local_ip.to_string()] {
        crate::iscsi::discover_and_login(&format!("{ip}:3260"), Some((chap_user, chap_password)))
            .await;
    }
    let _ = run_cmd("multipathd", &["reconfigure"]).await;

    // Idempotent against an existing twinstor SR. On a re-run or a node rejoin
    // the SR is already present; running sr-create again would duplicate it (or
    // fail against the live one) and force-promote/probe needlessly. Reuse the
    // existing SR and only (re)plug the PBDs below. Probe and create only when
    // it is absent.
    let existing_sr = cmd_output(
        "xe",
        &["sr-list", "name-label=twinstor", "params=uuid", "--minimal"],
    )
    .await
    .ok()
    .map(|u| u.trim().to_string())
    .filter(|u| !u.is_empty());

    let sr_uuid: String = if let Some(uuid) = existing_sr {
        println!("twinstor SR already exists ({uuid}); reusing it (re-run / rejoin)");
        uuid
    } else {
        // Probe the peer's target (the first node has UpToDate data) for the
        // LUN's SCSI ID. The peer brings its target up asynchronously after
        // promotion, so at setup time the first probe can race a not-yet-ready
        // target (discovery auth fails). Retry with a short delay, re-priming
        // the peer login each round, rather than failing on a transient miss.
        println!("probing iSCSI target...");
        let peer_portal = format!("{peer_ip}:3260");
        let mut scsi_id = None;
        for attempt in 1..=PROBE_ATTEMPTS {
            let probe_out = cmd_output(
                "xe",
                &[
                    "sr-probe",
                    "type=lvmoiscsi",
                    &format!("device-config:target={peer_ip}"),
                    &format!("device-config:targetIQN={iqn}"),
                    &format!("device-config:chapuser={chap_user}"),
                    &format!("device-config:chappassword={chap_password}"),
                ],
            )
            .await;

            // sr-probe prints the LUN list on stdout, or (commonly) exits
            // non-zero with the same list in its error message.
            scsi_id = match &probe_out {
                Ok(out) => extract_scsi_id(out),
                Err(e) => extract_scsi_id(&e.to_string()),
            };
            if scsi_id.is_some() {
                break;
            }

            if attempt < PROBE_ATTEMPTS {
                println!(
                    "  target not ready yet (attempt {attempt}/{PROBE_ATTEMPTS}), retrying..."
                );
                // Re-prime the peer login in case its target only just came up.
                crate::iscsi::discover_and_login(&peer_portal, Some((chap_user, chap_password)))
                    .await;
                tokio::time::sleep(std::time::Duration::from_secs(PROBE_RETRY_SECS)).await;
            }
        }

        let Some(scsi_id) = scsi_id else {
            return Err(iscsi_login_refused(peer_name, peer_ip).into());
        };
        println!("  SCSI ID: {scsi_id}");

        // Create the SR using the peer's target (first node, UpToDate data)
        println!("creating shared LVMoiSCSI SR...");
        let multihomelist = format!("{peer_ip}:3260,{local_ip}:3260");
        let created = cmd_output(
            "xe",
            &[
                "sr-create",
                "type=lvmoiscsi",
                "name-label=twinstor",
                "shared=true",
                &format!("device-config:target={peer_ip}"),
                &format!("device-config:targetIQN={iqn}"),
                &format!("device-config:SCSIid={scsi_id}"),
                "device-config:port=3260",
                &format!("device-config:multihomelist={multihomelist}"),
                &format!("device-config:chapuser={chap_user}"),
                &format!("device-config:chappassword={chap_password}"),
            ],
        )
        .await?;
        let created = created.trim().to_string();
        println!("  SR created: {created}");
        created
    };
    let sr_uuid = sr_uuid.as_str();

    // Record the SR's uuid (immutable) so the daemon resolves it by identity, not
    // by the mutable name-label: a later SR rename must not break HA re-arm, PBD
    // re-plug, capacity, or doctor.
    if let Err(e) = crate::xapi::write_recorded_sr_uuid(sr_uuid) {
        println!("  warning: could not record SR uuid ({e}); the daemon will re-record on startup");
    }

    // Plug PBDs on both hosts
    println!("plugging storage on both hosts...");
    let pbds = cmd_output(
        "xe",
        &["pbd-list", &format!("sr-uuid={sr_uuid}"), "--minimal"],
    )
    .await?;
    for pbd_uuid in pbds.split(',') {
        let pbd_uuid = pbd_uuid.trim();
        if pbd_uuid.is_empty() {
            continue;
        }
        let _ = run_cmd("xe", &["pbd-plug", &format!("uuid={pbd_uuid}")]).await;
    }

    // Verify
    let attached = cmd_output(
        "xe",
        &[
            "pbd-list",
            &format!("sr-uuid={sr_uuid}"),
            "currently-attached=true",
            "--minimal",
        ],
    )
    .await?;
    let count = attached.split(',').filter(|s| !s.trim().is_empty()).count();
    println!("  {count} host(s) attached to SR");

    // Confirm this node has both iSCSI paths (local + peer portal) so the SR
    // starts fully redundant. The local target may have come up moments ago, so
    // re-prime the logins and give the sessions a few seconds to establish
    // rather than leaving the operator looking at a one-path (degraded) state.
    println!("verifying both storage paths...");
    let portals = [format!("{local_ip}:3260"), format!("{peer_ip}:3260")];
    let mut redundant = false;
    for _ in 0..10 {
        let mut up = 0;
        for p in &portals {
            if crate::iscsi::session_exists(p).await {
                up += 1;
            }
        }
        if up >= 2 {
            redundant = true;
            break;
        }
        for p in &portals {
            crate::iscsi::discover_and_login(p, Some((chap_user, chap_password))).await;
        }
        let _ = run_cmd("multipathd", &["reconfigure"]).await;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    if redundant {
        println!("  both paths active: storage is redundant");
    } else if receiving_copy_now().await {
        println!(
            "  one path active until this host's copy is complete; the second appears after \
             the copy"
        );
    } else {
        println!(
            "  one path active for now; the daemon's path watchdog will add the second shortly"
        );
    }

    // Enable XHA with the mode's timeout (see ha_timeout_secs). The pool
    // default is set first, so a later `pool-ha-enable` without
    // `ha-config:timeout` (by hand, or from Xen Orchestra) keeps this value
    // instead of XAPI's 60 s. The value found is recorded so uninstall can put
    // it back.
    let ha_timeout = ha_timeout_secs(arbitrated);
    match crate::xapi::pool_default_ha_timeout().await {
        Some((found, existing)) => {
            let record = crate::xapi::default_ha_timeout_record(
                ha_timeout,
                found.as_deref(),
                existing.as_deref(),
            );
            if crate::xapi::set_pool_default_ha_timeout(ha_timeout, record.as_deref()).await {
                println!("pool default HA timeout set to {ha_timeout}s");
            } else {
                println!(
                    "could not set the pool default HA timeout; run: xe pool-param-set \
                     uuid=<pool> other-config:{}={ha_timeout}",
                    crate::xapi::DEFAULT_HA_TIMEOUT_KEY
                );
            }
        }
        None => println!(
            "could not read the pool's other-config; set the default HA timeout later: \
             xe pool-param-set uuid=<pool> other-config:{}={ha_timeout}",
            crate::xapi::DEFAULT_HA_TIMEOUT_KEY
        ),
    }
    println!("enabling High Availability (timeout={ha_timeout}s)...");
    match run_cmd(
        "xe",
        &[
            "pool-ha-enable",
            &format!("heartbeat-sr-uuids={sr_uuid}"),
            &format!("ha-config:timeout={ha_timeout}"),
        ],
    )
    .await
    {
        Ok(()) => {
            println!("  XHA enabled");
            let pool_uuid = cmd_output("xe", &["pool-list", "--minimal"]).await?;
            let _ = run_cmd(
                "xe",
                &[
                    "pool-param-set",
                    &format!("uuid={pool_uuid}"),
                    "ha-host-failures-to-tolerate=1",
                ],
            )
            .await;
            println!("  host-failures-to-tolerate=1");
        }
        Err(e) => println!("  XHA not enabled (can be done later): {e}"),
    }

    println!("\nsetup complete. shared SR 'twinstor' is ready.");
    println!("you can now create VMs on this SR.");

    Ok(())
}

/// This host's DRBD resource is receiving its copy from the peer right now.
async fn receiving_copy_now() -> bool {
    tokio::process::Command::new("drbdadm")
        .args(["status", "twinstor-data"])
        .output()
        .await
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("SyncTarget"))
}

fn extract_scsi_id(text: &str) -> Option<String> {
    // Look for SCSIid in XML output: <SCSIid>...</SCSIid>
    if let Some(start) = text.find("<SCSIid>") {
        let start = start + 8;
        if let Some(end) = text[start..].find("</SCSIid>") {
            return Some(text[start..start + end].to_string());
        }
    }
    None
}

async fn open_firewall_ports(drbd_port: u16) {
    let iptables_file = "/etc/sysconfig/iptables";
    let marker = "# TWINSTOR";

    let content = match tokio::fs::read_to_string(iptables_file).await {
        Ok(c) => c,
        Err(_) => return,
    };

    if content.contains(marker) {
        return;
    }

    // Detect which chain to use (RH-Firewall-1-INPUT or INPUT)
    let chain = if content.contains("RH-Firewall-1-INPUT") {
        "RH-Firewall-1-INPUT"
    } else {
        "INPUT"
    };

    let rules = [
        format!("{marker}: DRBD replication"),
        format!("-A {chain} -p tcp -m tcp --dport {drbd_port} -j ACCEPT"),
        format!("{marker}: iSCSI target"),
        format!("-A {chain} -p tcp -m tcp --dport 3260 -j ACCEPT"),
    ];

    // Insert whole lines before the REJECT rule (or before COMMIT if there is
    // none). A substring replace of the REJECT rule would split that line in
    // two and corrupt the file, breaking iptables.service on every later load.
    let mut out: Vec<String> = Vec::new();
    let mut inserted = false;
    for line in content.lines() {
        let t = line.trim_start();
        if !inserted && ((t.starts_with("-A") && t.contains("-j REJECT")) || t == "COMMIT") {
            out.extend(rules.iter().cloned());
            inserted = true;
        }
        out.push(line.to_string());
    }
    if !inserted {
        out.extend(rules.iter().cloned());
    }
    let new_content = out.join("\n") + "\n";

    // The file is for the next boot (or the next iptables restart); the
    // running rules get the same two ACCEPTs inserted below. No restart of
    // the iptables service here: it reloads the file and drops every rule an
    // operator added at runtime without saving it.
    let _ = tokio::fs::write(iptables_file, &new_content).await;

    // Also add live rules in case iptables service uses a different chain.
    // Guard each insert with `-C` so repeated `twinstor setup` runs don't stack
    // duplicate ACCEPT rules (the persisted-file write above is marker-guarded,
    // but these live inserts are reached whenever the file lacks the marker).
    // Mirrors the runtime path in state_machine.rs try_go_online.
    for port in [drbd_port.to_string(), "3260".to_string()] {
        let present = tokio::process::Command::new("iptables")
            .args(["-C", "INPUT", "-p", "tcp", "--dport", &port, "-j", "ACCEPT"])
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !present {
            let _ = tokio::process::Command::new("iptables")
                .args(["-I", "INPUT", "-p", "tcp", "--dport", &port, "-j", "ACCEPT"])
                .output()
                .await;
        }
    }
}

/// How long the first node waits for the second before it promotes alone.
/// Long enough to read the second host's prompts, free its disks and paste
/// the CHAP password; after it, the second host copies the whole disk.
const PEER_WAIT_SECS: u64 = 30 * 60;

/// A rough duration for copying `bytes` over a `link_mbps` link, for the
/// operator ("about 1 h 30 min"); DRBD's resync reaches most of the link.
pub(crate) fn full_copy_estimate(bytes: u64, link_mbps: u32) -> String {
    let usable_bytes_per_sec = (u64::from(link_mbps) * 1_000_000 / 8) * 8 / 10;
    let secs = bytes / usable_bytes_per_sec.max(1);
    let (h, m) = (secs / 3600, (secs % 3600).div_ceil(60));
    match (h, m) {
        (0, m) => format!("about {} min", m.max(1)),
        (h, 0) => format!("about {h} h"),
        (h, m) => format!("about {h} h {m} min"),
    }
}

/// What the first node says when the second did not connect in time.
fn peer_wait_timeout_text(
    peer: &str,
    waited_secs: u64,
    bytes: Option<u64>,
    link_mbps: Option<u32>,
) -> String {
    let copy = match (bytes, link_mbps) {
        (Some(b), Some(l)) => format!(
            " ({} for {} GB at {l} Mb/s)",
            full_copy_estimate(b, l),
            b / 1_000_000_000
        ),
        _ => " (hours for large disks)".to_string(),
    };
    format!(
        "{peer} did not connect within {} minutes. This host now serves alone; when\n\
         {peer} is set up, it copies the whole disk from this host{copy}.\n\
         promoting this host...",
        waited_secs / 60
    )
}

/// Whether a rebuild may count on the peer's copy: this host sees the pair
/// Connected with the peer UpToDate (DRBD stops listening on a path once the
/// connection is up, so the peer's port does not answer on a healthy pair,
/// and a rebuild of one was refused), else the peer's DRBD port answers
/// (`probe`, run only when needed: it waits up to its timeout).
async fn rebuild_peer_proven(
    connected: bool,
    peer_uptodate: bool,
    probe: impl std::future::Future<Output = bool>,
) -> bool {
    (connected && peer_uptodate) || probe.await
}

async fn wait_for_peer(peer_ip: IpAddr, drbd_port: u16, timeout_secs: u64) -> bool {
    for _ in 0..timeout_secs {
        if let Ok(stream) = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            tokio::net::TcpStream::connect(format!("{peer_ip}:{drbd_port}")),
        )
        .await
            && stream.is_ok()
        {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    false
}

async fn wait_for_drbd_connected(resource: &str, timeout_secs: u64) -> bool {
    let mut sp = crate::render::Spinner::new("waiting for the peer node to connect");
    for i in 0..timeout_secs {
        if let Ok(out) = tokio::process::Command::new("drbdadm")
            .args(["status", resource])
            .output()
            .await
        {
            let s = String::from_utf8_lossy(&out.stdout);
            if s.contains("connection:Connected") || s.contains("peer-disk:") {
                sp.finish();
                return true;
            }
        }
        if !sp.is_tty() && i % 10 == 9 {
            println!(
                "  still waiting for the peer node to connect... ({}/{}s)",
                i + 1,
                timeout_secs
            );
        }
        // Four sub-ticks per second keep the spinner moving between the 1 s
        // status polls (no-ops when piped).
        for _ in 0..4 {
            sp.tick(&format!(" ({}/{}s)", i + 1, timeout_secs));
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }
    sp.finish();
    false
}

fn generate_chap_password() -> Result<String> {
    use std::io::Read;
    let mut password = String::new();
    let mut file = std::fs::File::open("/dev/urandom").context("opening /dev/urandom")?;
    let mut buf = [0u8; 1];
    while password.len() < 16 {
        file.read_exact(&mut buf)?;
        if buf[0].is_ascii_alphanumeric() {
            password.push(buf[0] as char);
        }
    }
    Ok(password)
}

/// Whether LIO (rtslib) will accept this IQN as an ACL WWN. rtslib requires
/// `iqn.YYYY-MM.<authority>[:<id>]` where the naming authority has at least
/// two labels ("com.example" passes, a bare DHCP domain like "home" does
/// not). XCP-ng generates host initiator IQNs from the DNS domain, so a
/// single-label domain produces an IQN the initiator accepts but the LIO
/// target refuses, which would leave the target with no ACLs if not caught
/// here.
fn iqn_is_lio_compatible(iqn: &str) -> bool {
    let rest = match iqn.strip_prefix("iqn.") {
        Some(r) => r,
        None => return false,
    };
    let (date, rest) = match rest.split_once('.') {
        Some(x) => x,
        None => return false,
    };
    let date_ok = date.len() == 7
        && date[..4].chars().all(|c| c.is_ascii_digit())
        && date.as_bytes()[4] == b'-'
        && date[5..].chars().all(|c| c.is_ascii_digit());
    if !date_ok {
        return false;
    }
    let authority = rest.split(':').next().unwrap_or("");
    !authority.is_empty() && authority.contains('.')
}

/// Repair a LIO-incompatible IQN by appending a synthetic second label to a
/// single-label naming authority, keeping XCP-ng's date and unique id verbatim
/// (`iqn.2026-06.home:abcd` becomes `iqn.2026-06.home.lan:abcd`). Returns None when
/// the IQN is already valid or its shape is unfamiliar enough that repairing it
/// would be guessing.
fn sanitize_iqn(iqn: &str) -> Option<String> {
    if iqn_is_lio_compatible(iqn) {
        return None; // nothing to fix
    }
    let rest = iqn.strip_prefix("iqn.")?;
    let (date, rest) = rest.split_once('.')?;
    let date_ok = date.len() == 7
        && date[..4].chars().all(|c| c.is_ascii_digit())
        && date.as_bytes()[4] == b'-'
        && date[5..].chars().all(|c| c.is_ascii_digit());
    if !date_ok {
        return None; // only repair the standard iqn.YYYY-MM. shape
    }
    let (authority, id) = match rest.split_once(':') {
        Some((a, i)) => (a, Some(i)),
        None => (rest, None),
    };
    // Only the single-label-authority case is repairable here; an empty
    // authority is too broken to invent one for.
    if authority.is_empty() || authority.contains('.') {
        return None;
    }
    Some(match id {
        Some(i) => format!("iqn.{date}.{authority}.lan:{i}"),
        None => format!("iqn.{date}.{authority}.lan"),
    })
}

/// This host's UUID from the XCP-ng inventory (the canonical local identity,
/// no hostname matching needed).
pub(crate) async fn local_host_uuid() -> Option<String> {
    let inv = tokio::fs::read_to_string("/etc/xensource-inventory")
        .await
        .ok()?;
    inv.lines().find_map(|l| {
        l.strip_prefix("INSTALLATION_UUID=")
            .map(|v| v.trim().trim_matches('\'').trim_matches('"').to_string())
    })
}

/// Pool-wide XAPI key (`pool other-config:<KEY>`) the first node uses to hand
/// the setup choices common to both nodes to the second node, so the second
/// node's wizard inherits them instead of asking again. The pool DB is a trusted
/// channel the code already relies on (it reads host `other-config:iscsi_iqn`
/// the same way), so this needs no dom0-to-dom0 SSH. It is cleared once the
/// cluster is formed (second node creates the SR) or on uninstall. The CHAP
/// password is not stored: it is a secret, so the operator pastes it on the
/// second node.
const SHARED_SETUP_KEY: &str = "twinstor_setup";

/// The setup choices common to both nodes. Every field is identical on both
/// nodes (or, for `direct_ip`, names the other node's endpoint); the per-host
/// backing device is absent, since it is always chosen locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedSetup {
    pub arbitrated: bool,
    /// The publishing (first) node's replication IP: the address the second node
    /// uses to reach it, and the key to match the same replication network.
    pub peer_ip: IpAddr,
    /// The first node's direct-link IP (arbitrated only), which is the second
    /// node's direct-link peer.
    pub direct_ip: Option<IpAddr>,
    pub ping_targets: Vec<IpAddr>,
    /// The client-network probe list, which must be the same on both hosts.
    /// Empty from a first node that has none or predates it.
    pub client_probes: Vec<std::net::Ipv4Addr>,
    pub full_sync: bool,
    pub drbd_port: u16,
    pub chap_user: String,
    /// UUID of the host that published this, so a first-node re-run does not
    /// mistake its own handoff for an inherited one.
    pub publisher_uuid: String,
    /// A short check value of the first node's CHAP password
    /// (`chap_check_value`), so the second node can tell a wrong paste before
    /// it wipes anything. None from a first node that predates it: the paste
    /// is then accepted unchecked, as before.
    pub chap_check: Option<String>,
    /// The first node was set up with `--allow-silent-client-network`
    /// (nothing on the client network answered there): the second node
    /// follows that choice with a warning instead of refusing. False from a
    /// first node that predates it.
    pub silent_client_network: bool,
}

impl SharedSetup {
    /// Encode to a single line (`k=v;k=v`) for an `xe other-config` value: all
    /// fields are simple scalars or IPs, so this is more robust in a one-line
    /// slot than multi-line TOML and needs no extra dependency.
    fn encode(&self) -> String {
        let pings = self
            .ping_targets
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let direct = self.direct_ip.map(|d| d.to_string()).unwrap_or_default();
        format!(
            "v=1;arbitrated={};peer_ip={};direct_ip={};ping={};full_sync={};drbd_port={};chap_user={};publisher={};chap_check={};client_probe={};silent_client={}",
            self.arbitrated as u8,
            self.peer_ip,
            direct,
            pings,
            self.full_sync as u8,
            self.drbd_port,
            self.chap_user,
            self.publisher_uuid,
            self.chap_check.as_deref().unwrap_or_default(),
            crate::client_probe::canonical(&self.client_probes),
            self.silent_client_network as u8,
        )
    }

    /// Parse the line `encode` produced. Returns None for an absent, foreign
    /// or malformed value so the caller falls back to asking.
    fn decode(s: &str) -> Option<Self> {
        let mut map = std::collections::HashMap::new();
        for kv in s.trim().split(';') {
            if let Some((k, v)) = kv.split_once('=') {
                map.insert(k, v);
            }
        }
        if map.get("v") != Some(&"1") {
            return None;
        }
        let ping_targets = map
            .get("ping")
            .map(|s| {
                s.split(',')
                    .filter(|x| !x.is_empty())
                    .filter_map(|x| x.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        let direct_ip = match map.get("direct_ip") {
            Some(s) if !s.is_empty() => Some(s.parse().ok()?),
            _ => None,
        };
        // Absent from an older first node: no probe. An entry that is not an
        // IPv4 address is dropped, like a malformed line of the file.
        let client_probes = map
            .get("client_probe")
            .map(|s| crate::client_probe::parse(&s.replace(',', "\n")))
            .unwrap_or_default();
        Some(SharedSetup {
            arbitrated: map.get("arbitrated") == Some(&"1"),
            peer_ip: map.get("peer_ip")?.parse().ok()?,
            direct_ip,
            ping_targets,
            client_probes,
            full_sync: map.get("full_sync") == Some(&"1"),
            drbd_port: map.get("drbd_port")?.parse().ok()?,
            chap_user: map.get("chap_user")?.to_string(),
            publisher_uuid: map.get("publisher")?.to_string(),
            // An added key, so the format stays v=1: an older second node
            // ignores it, and an older first node simply does not publish it.
            chap_check: map
                .get("chap_check")
                .filter(|c| !c.is_empty())
                .map(|c| c.to_string()),
            silent_client_network: map.get("silent_client") == Some(&"1"),
        })
    }
}

/// SHA-256 of `data` (FIPS 180-4). Only for the CHAP check value below, which
/// does not justify a crypto dependency.
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(v);
        }
    }
    let mut out = [0u8; 32];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

/// The check value the first node publishes for its CHAP password: the first
/// 8 hex digits of SHA-256 over a fixed prefix and the password. Enough to
/// catch a wrong or truncated paste on the second node, too short to say
/// anything useful about the password itself.
pub(crate) fn chap_check_value(password: &str) -> String {
    sha256(format!("twinstor-chap:{password}").as_bytes())[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What a CHAP password typed on the second node is worth against the check
/// value the first node published.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ChapVerdict {
    /// It is the first node's password.
    Matches,
    /// It is not: setup would fail at the very end, after the wipe.
    Differs,
    /// The first node published no check value (an older version): accepted
    /// unchecked.
    Unchecked,
}

pub(crate) fn chap_verdict(password: &str, published: Option<&str>) -> ChapVerdict {
    match published {
        None => ChapVerdict::Unchecked,
        Some(c) if c.eq_ignore_ascii_case(&chap_check_value(password)) => ChapVerdict::Matches,
        Some(_) => ChapVerdict::Differs,
    }
}

/// A CHAP password as pasted: surrounding blanks and quotes dropped, and the
/// `CHAP password:` label removed when the whole line was copied from the
/// first node's banner.
pub(crate) fn normalize_chap_paste(raw: &str) -> String {
    let mut s = raw.trim();
    let label = "chap password";
    if s.len() >= label.len()
        && s.is_char_boundary(label.len())
        && s[..label.len()].eq_ignore_ascii_case(label)
    {
        s = s[label.len()..].trim_start().trim_start_matches(':').trim();
    }
    s.trim_matches(|c| c == '"' || c == '\'').trim().to_string()
}

async fn pool_uuid() -> Option<String> {
    cmd_output("xe", &["pool-list", "--minimal"])
        .await
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Publish the first node's shared choices for the second node to inherit.
/// Best-effort: on failure the second node asks the questions itself.
async fn publish_shared_setup(s: &SharedSetup) {
    let Some(pool) = pool_uuid().await else {
        return;
    };
    let _ = run_cmd(
        "xe",
        &[
            "pool-param-set",
            &format!("uuid={pool}"),
            &format!("other-config:{SHARED_SETUP_KEY}={}", s.encode()),
        ],
    )
    .await;
}

/// Shared setup another node published, or None when absent, malformed, or
/// published by this host (a first-node re-run reading its own handoff). Only a
/// real second node gets a value back, so the wizard can key inheritance on it.
pub async fn inherited_shared_setup() -> Option<SharedSetup> {
    let s = published_shared_setup().await?;
    if local_host_uuid().await.as_deref() == Some(s.publisher_uuid.as_str()) {
        return None; // our own handoff: we are the first node re-running
    }
    Some(s)
}

/// Whether this host published the handoff that is in the pool DB now: it
/// is the first node, and the second has not created the SR yet.
pub(crate) async fn own_shared_setup_published() -> bool {
    match (published_shared_setup().await, local_host_uuid().await) {
        (Some(s), Some(me)) => s.publisher_uuid == me,
        _ => false,
    }
}

/// The handoff in the pool DB, whoever published it.
async fn published_shared_setup() -> Option<SharedSetup> {
    let pool = pool_uuid().await?;
    let raw = cmd_output(
        "xe",
        &[
            "pool-param-get",
            &format!("uuid={pool}"),
            "param-name=other-config",
            &format!("param-key={SHARED_SETUP_KEY}"),
        ],
    )
    .await
    .ok()?;
    SharedSetup::decode(&raw)
}

/// Remove the shared-setup handoff key. Called once the cluster is formed (the
/// second node created the SR) and defensively on uninstall. Idempotent.
pub async fn clear_shared_setup() {
    let Some(pool) = pool_uuid().await else {
        return;
    };
    // Fails when the key is already gone, which is the usual case.
    let _ = run_cmd_quiet(
        "xe",
        &[
            "pool-param-remove",
            &format!("uuid={pool}"),
            "param-name=other-config",
            &format!("param-key={SHARED_SETUP_KEY}"),
        ],
    )
    .await;
}

/// Whether the pool already has an iSCSI SR. Used as a brownfield guard before
/// auto-rewriting a host's initiator IQN: an existing iSCSI SR may depend on the
/// current IQN, so changing it could break those sessions. TwinStor's own SR
/// does not exist yet at this point (setup creates it later), so any match here
/// is a pre-existing one.
async fn pool_has_other_iscsi_sr() -> bool {
    for ty in ["lvmoiscsi", "iscsi"] {
        if let Ok(out) = cmd_output("xe", &["sr-list", &format!("type={ty}"), "--minimal"]).await
            && !out.trim().is_empty()
        {
            return true;
        }
    }
    false
}

/// Make this host's OS initiator name (`/etc/iscsi/initiatorname.iscsi`) match
/// the given IQN and restart iscsid, unless it already matches. The login the
/// SR makes uses this file, so it must equal the IQN the LIO ACL allows (which
/// may have been sanitized in XAPI by either node).
async fn ensure_local_initiator(iqn: &str) -> Result<()> {
    const PATH: &str = "/etc/iscsi/initiatorname.iscsi";
    let want = format!("InitiatorName={iqn}");
    let current = tokio::fs::read_to_string(PATH).await.unwrap_or_default();
    if current.lines().any(|l| l.trim() == want) {
        return Ok(());
    }
    // Every iSCSI login, the storage manager's included, reads this file.
    crate::cli::write_atomic_mode(
        std::path::Path::new(PATH),
        format!("{want}\n").as_bytes(),
        0o644,
    )
    .await
    .with_context(|| format!("writing {PATH}"))?;
    run_cmd("systemctl", &["restart", "iscsid"])
        .await
        .context("restarting iscsid after IQN change")?;
    println!("  set local iSCSI initiator name to {iqn}");
    Ok(())
}

/// The pool's initiator IQNs as the LIO ACL will list them, and the changes
/// that takes. Planning only reads: `apply_initiator_fixes` makes the
/// changes, after the operator confirmed the setup.
struct InitiatorPlan {
    iqns: Vec<String>,
    /// (host uuid, LIO-valid IQN) to write to XAPI.
    xapi_fixes: Vec<(String, String)>,
    /// This host's IQN, which its OS initiator name must match.
    local: Option<String>,
}

async fn apply_initiator_fixes(plan: &InitiatorPlan) -> Result<()> {
    for (uuid, iqn) in &plan.xapi_fixes {
        // Pool-wide XAPI update (forwards to the master from any node).
        run_cmd(
            "xe",
            &[
                "host-param-set",
                &format!("uuid={uuid}"),
                &format!("other-config:iscsi_iqn={iqn}"),
            ],
        )
        .await
        .with_context(|| format!("setting iscsi_iqn on host {uuid}"))?;
        println!("  host {uuid}: iSCSI IQN set to '{iqn}'");
    }
    // This host's OS initiator name must match its (possibly sanitized) XAPI
    // IQN, whether this node rewrote it or the peer did. The peer fixes its own
    // file when its setup runs.
    if let Some(iqn) = &plan.local {
        ensure_local_initiator(iqn).await?;
    }
    Ok(())
}

async fn plan_initiator_iqns() -> Result<InitiatorPlan> {
    let hosts = cmd_output("xe", &["host-list", "--minimal"])
        .await
        .context("listing hosts (is this node in a pool?)")?;
    let local_uuid = local_host_uuid().await;
    // (host_uuid, iscsi_iqn) for every pool host that has one in XAPI.
    let mut pairs: Vec<(String, String)> = Vec::new();
    for uuid in hosts.split(',') {
        let uuid = uuid.trim();
        if uuid.is_empty() {
            continue;
        }
        if let Ok(iqn) = cmd_output(
            "xe",
            &[
                "host-param-get",
                &format!("uuid={uuid}"),
                "param-name=other-config",
                "param-key=iscsi_iqn",
            ],
        )
        .await
        {
            let iqn = iqn.trim().to_string();
            if !iqn.is_empty() {
                pairs.push((uuid.to_string(), iqn));
            }
        }
    }

    // Auto-sanitize any LIO-invalid IQN (XCP-ng derives the IQN from the DNS
    // domain, so a single-label domain like '.home' yields one LIO refuses as
    // an ACL). Skip the rewrite when an iSCSI SR already depends on the current
    // IQN (brownfield guard): in that case fall through to the bail below with
    // manual guidance.
    let mut xapi_fixes = Vec::new();
    let any_invalid = pairs.iter().any(|(_, iqn)| !iqn_is_lio_compatible(iqn));
    if any_invalid && !pool_has_other_iscsi_sr().await {
        for (uuid, iqn) in pairs.iter_mut() {
            if let Some(fixed) = sanitize_iqn(iqn) {
                println!(
                    "  host {uuid}: iSCSI IQN '{iqn}' is invalid for LIO; setup sets '{fixed}'"
                );
                xapi_fixes.push((uuid.clone(), fixed.clone()));
                *iqn = fixed;
            }
        }
    }

    // After any sanitize, every IQN must be valid. A survivor here means the
    // brownfield guard blocked the auto-fix or the shape was unrepairable.
    for (_, iqn) in &pairs {
        if !iqn_is_lio_compatible(iqn) {
            bail!(
                "initiator IQN '{iqn}' (from XAPI other-config:iscsi_iqn) is not accepted by \
                 LIO as an ACL: the naming authority needs at least two labels \
                 (e.g. iqn.2026-06.com.example:host). XCP-ng generates this from the host's \
                 DNS domain, so a single-label domain (e.g. '.home') produces an invalid one.\n\
                 An iSCSI SR already exists on this pool, so setup did not rewrite the IQN \
                 automatically (that could break those sessions). Fix on each affected host, \
                 then re-run setup:\n\
                 \x20  echo 'InitiatorName=iqn.2026-06.lab.example:<hostname>' > /etc/iscsi/initiatorname.iscsi\n\
                 \x20  xe host-param-set uuid=<host-uuid> other-config:iscsi_iqn=iqn.2026-06.lab.example:<hostname>\n\
                 \x20  systemctl restart iscsid"
            );
        }
    }

    let local = local_uuid
        .as_ref()
        .and_then(|l| pairs.iter().find(|(u, _)| u == l))
        .map(|(_, iqn)| iqn.clone());

    let mut iqns: Vec<String> = pairs.into_iter().map(|(_, iqn)| iqn).collect();
    if iqns.is_empty() {
        // Fallback: read local initiator IQN from file
        let content = tokio::fs::read_to_string("/etc/iscsi/initiatorname.iscsi")
            .await
            .context("reading /etc/iscsi/initiatorname.iscsi")?;
        for line in content.lines() {
            if let Some(iqn) = line.strip_prefix("InitiatorName=") {
                let iqn = iqn.trim();
                if !iqn.is_empty() {
                    iqns.push(iqn.to_string());
                }
            }
        }
    }
    if iqns.is_empty() {
        bail!(
            "no initiator IQNs found (check /etc/iscsi/initiatorname.iscsi and XAPI other-config:iscsi_iqn)"
        );
    }
    Ok(InitiatorPlan {
        iqns,
        xapi_fixes,
        local,
    })
}

/// Given this host's UUID and every pool host's UUID, pick the single peer.
/// TwinStor is strictly two-node, so the peer is the other host.
/// Returns `None` when the local UUID is unknown or the pool does not hold
/// exactly one other host, so the caller never guesses on an ambiguous pool.
fn peer_uuid_from_pool(local_uuid: Option<&str>, all_uuids: &[String]) -> Option<String> {
    let local = local_uuid?;
    let mut others = all_uuids.iter().filter(|u| u.as_str() != local);
    let peer = others.next()?;
    if others.next().is_some() {
        return None;
    }
    Some(peer.clone())
}

async fn detect_peer_hostname(peer_ip: IpAddr) -> Result<String> {
    // Try XAPI by address. This is correct and fast when storage and management
    // share a network, since XAPI matches `address=` on the management IP.
    if let Ok(out) = tokio::process::Command::new("xe")
        .args([
            "host-list",
            &format!("address={peer_ip}"),
            "params=hostname",
            "--minimal",
        ])
        .output()
        .await
    {
        let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if out.status.success() && !name.is_empty() {
            return Ok(name);
        }
    }
    // On split storage/management networks the DRBD IP does not match any
    // management `address=`, so the lookup above returns empty. Fall back to
    // pool membership: in a two-node pool the peer is the other host.
    let all_uuids: Vec<String> = cmd_output("xe", &["host-list", "--minimal"])
        .await
        .unwrap_or_default()
        .split(',')
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .collect();
    if let Some(peer) = peer_uuid_from_pool(local_host_uuid().await.as_deref(), &all_uuids)
        && let Ok(name) = cmd_output(
            "xe",
            &[
                "host-param-get",
                &format!("uuid={peer}"),
                "param-name=hostname",
            ],
        )
        .await
        && !name.is_empty()
    {
        return Ok(name);
    }
    // Fall back to DNS
    if let Ok(out) = tokio::process::Command::new("getent")
        .args(["hosts", &peer_ip.to_string()])
        .output()
        .await
    {
        let name = String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .nth(1)
            .unwrap_or("")
            .to_string();
        if !name.is_empty() {
            return Ok(name);
        }
    }
    bail!("could not determine peer hostname for {peer_ip} (is the pool formed?)")
}

/// XHA failover timeout (`ha-config:timeout`), in seconds, by mode. The XHA
/// statefile lives on the DRBD-backed SR, so each host writes its own copy of it
/// while replication is split. Fate-shared mode: a node that loses its peer
/// keeps its guests off the peer's copy until the pair is Connected again, so
/// the statefile copies stay apart for the whole split (the cut, then 15-75 s
/// of resolution); a split that outlasts the timeout makes XHA reboot one host
/// of its own choosing, which can be the host running the VMs. 120 s lets a
/// split of roughly 45-100 s heal without a reboot; 60 s covers only splits up
/// to about 45 s. Arbitrated mode freezes I/O at the disconnect and rides a
/// switch fault over the direct link, for which 90 s is enough. A larger value
/// means a slower failover on a real host death.
pub(crate) fn ha_timeout_secs(arbitrated: bool) -> u32 {
    if arbitrated { 90 } else { 120 }
}

/// The HA timeout to give in an alert's re-enable command: the pool's
/// configured one (xhad.conf), else the default of the mode this host is in.
pub(crate) fn configured_ha_timeout() -> u32 {
    configured_ha_timeout_for(std::path::Path::new(DIRECT_PEER_PATH).exists())
}

/// `configured_ha_timeout` for a known mode: the one definition of the
/// fallback to the mode's default.
pub(crate) fn configured_ha_timeout_for(arbitrated: bool) -> u32 {
    configured_ha_timeout_from(effective_xha_timeout(), arbitrated)
}

pub(crate) fn configured_ha_timeout_from(configured: Option<u32>, arbitrated: bool) -> u32 {
    configured.unwrap_or_else(|| ha_timeout_secs(arbitrated))
}

/// The HA timeout XHA actually runs with on this host (`StateFileTimeout` in
/// `xhad.conf`): what applies when the pool's `ha-config:timeout` is unset.
pub(crate) fn effective_xha_timeout() -> Option<u32> {
    let text = std::fs::read_to_string("/etc/xensource/xhad.conf").ok()?;
    let start = text.find("<StateFileTimeout>")? + "<StateFileTimeout>".len();
    let end = text[start..].find('<')? + start;
    text[start..end].trim().parse().ok()
}

/// The sorted-hostname (local, peer) DRBD node-id pair for a new pool: the lower
/// hostname is node-id 0. Both nodes compute the same mapping without talking, and
/// it matches the daemon's keeper convention. Used at setup so `drbdadm create-md`
/// writes these ids into the metadata.
pub(crate) fn sorted_node_ids(local_name: &str, peer_name: &str) -> (u32, u32) {
    if local_name < peer_name {
        (0, 1)
    } else {
        (1, 0)
    }
}

/// Build the DRBD `on`/`connection` section of the resource config.
///
/// `direct = None` gives a single switched path (fate-shared mode). `direct =
/// Some((local_direct, peer_direct))` gives arbitrated mode: two replication
/// paths (direct link first, switched second) in DRBD's default active-backup
/// mode. The direct link is the normal replication path; the switched path is
/// the fallback a cable or NIC failure fails over to (not load-balance-paths, a
/// throughput feature that resets the connection on any path state change).
/// The explicit connection/path form requires node-ids.
///
/// `node_ids` is the (local, peer) DRBD node-id pair to write into the `on`
/// sections. New-pool setup passes the sorted-hostname pair (via
/// [`sorted_node_ids`]) for both topologies, so a fate-shared pool does not
/// leave DRBD to auto-assign ids that may not follow hostname order.
/// `regenerate-config` passes the pool's existing ids (parsed from the running
/// `.res`) so it never writes an id that mismatches the on-disk metadata. `None`
/// keeps the fate-shared section id-less, preserving a pool created without
/// explicit ids; in arbitrated mode it falls back to the sorted-hostname pair.
// The args are flat node and address fields with no useful grouping, so they
// stay positional rather than becoming a struct. The backing path is
// double-quoted: by-id aliases for mdraid arrays contain colons, which DRBD's
// parser otherwise reads as the address host:port separator.
#[allow(clippy::too_many_arguments)]
pub(crate) fn drbd_topology(
    local_name: &str,
    peer_name: &str,
    drbd_dev: &str,
    backing: &str,
    local_ip: IpAddr,
    peer_ip: IpAddr,
    port: u16,
    direct: Option<(IpAddr, IpAddr)>,
    node_ids: Option<(u32, u32)>,
) -> String {
    match direct {
        None => {
            let (l_nid, p_nid) = match node_ids {
                Some((l, p)) => (
                    format!("\n        node-id {l};"),
                    format!("\n        node-id {p};"),
                ),
                None => (String::new(), String::new()),
            };
            format!(
                "    on {local_name} {{{l_nid}
        device {drbd_dev}; disk \"{backing}\"; address {local_ip}:{port}; meta-disk internal;
    }}
    on {peer_name} {{{p_nid}
        device {drbd_dev}; disk \"{backing}\"; address {peer_ip}:{port}; meta-disk internal;
    }}"
            )
        }
        Some((local_direct, peer_direct)) => {
            let (local_node_id, peer_node_id) = node_ids.unwrap_or(if local_name < peer_name {
                (0, 1)
            } else {
                (1, 0)
            });
            format!(
                "    on {local_name} {{
        node-id {local_node_id};
        device {drbd_dev}; disk \"{backing}\"; meta-disk internal;
    }}
    on {peer_name} {{
        node-id {peer_node_id};
        device {drbd_dev}; disk \"{backing}\"; meta-disk internal;
    }}
    connection {{
        # Arbitrated mode: two replication paths, the back-to-back direct link
        # and the switched network, in DRBD's default active-backup mode (one
        # path active, the other a hot standby). Losing the active path fails
        # over to the standby via a reconnect: under active dual-primary
        # writes that reconnect always sees unacknowledged in-flights on both
        # sides (bitmap-both), so the fence-peer tiebreak resolves it
        # deterministically (lower hostname serves throughout; the other side
        # yields frozen and resyncs; the discard is only never-acked
        # in-flights). Losing the standby is a no-op. We deliberately do not set
        # `load-balance-paths` here: that is a throughput feature (lb-tcp
        # stripes one stream across all paths) and any single path state change
        # (down or up) resets the whole connection (StandAlone/resync),
        # which on a dual-Primary pair opens a split-brain window.
        #
        # The direct link is declared first on purpose: replication
        # belongs on the dedicated cable in steady state. It keeps synchronous
        # writes and resync storms off the switch, and it means switch faults
        # (the common ones) never touch replication. The switch path is the
        # fallback; while replication runs there the topology is temporarily
        # fate-shared (safer, not less safe) and the daemon alerts.
        path {{
            host {local_name} address {local_direct}:{port};
            host {peer_name} address {peer_direct}:{port};
        }}
        path {{
            host {local_name} address {local_ip}:{port};
            host {peer_name} address {peer_ip}:{port};
        }}
    }}"
            )
        }
    }
}

async fn detect_local_ip(peer_ip: IpAddr) -> Result<IpAddr> {
    let out = tokio::process::Command::new("ip")
        .args(["route", "get", &peer_ip.to_string()])
        .output()
        .await
        .context("ip route get")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .split_whitespace()
        .skip_while(|w| *w != "src")
        .nth(1)
        .context("no src in ip route output")?
        .parse()
        .context("invalid source IP")
}

/// Bring the local node UpToDate without a full initial sync, tolerating the
/// race between the two nodes. `drbdadm --clear-bitmap new-current-uuid`
/// requires StandAlone, so once the peer has connected only one side can run
/// it; the other comes up UpToDate over the connection (both devices are
/// fresh, so the connect-time sync is a no-op) and must neither need nor run
/// clear-bitmap. Whichever node wins the StandAlone window initialises the
/// current-UUID; the loser is tolerated as long as it ends up UpToDate.
async fn establish_skip_sync(res: &str) -> Result<()> {
    if drbd_disk_uptodate(res).await {
        println!("already UpToDate, no initial sync needed...");
        return Ok(());
    }
    println!("skipping initial sync (both devices are fresh)...");
    if let Err(e) = run_cmd(
        "drbdadm",
        &["--", "--clear-bitmap", "new-current-uuid", res],
    )
    .await
    {
        // Lost the race: clear-bitmap is rejected now that we are Connected.
        // That is fine as long as the connection brings us UpToDate shortly.
        for _ in 0..5 {
            if drbd_disk_uptodate(res).await {
                println!("  peer already initialised the bitmap, continuing...");
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        return Err(e);
    }
    Ok(())
}

/// Whether the local DRBD disk for `res` is UpToDate, per `drbdadm status`.
async fn drbd_disk_uptodate(res: &str) -> bool {
    tokio::process::Command::new("drbdadm")
        .args(["status", res])
        .output()
        .await
        .ok()
        .and_then(|o| crate::drbd::parse_drbdadm_text(&String::from_utf8_lossy(&o.stdout)).ok())
        .map(|s| s.disk == crate::drbd::DiskState::UpToDate)
        .unwrap_or(false)
}

/// The static generated artifacts: content ships embedded in the binary and
/// carries no per-deployment state, so overwriting is always safe. Written by
/// setup and byte-reconciled by the daemon at every start: safety fixes
/// often land in the handlers, and a binary upgrade never re-runs setup.
pub(crate) fn static_artifacts() -> [(&'static str, &'static str); 3] {
    [
        (
            "/usr/lib/drbd/twinstor-fence-peer.sh",
            include_str!("../config/twinstor-fence-peer.sh"),
        ),
        (
            "/usr/lib/drbd/twinstor-split-brain.sh",
            include_str!("../config/twinstor-split-brain.sh"),
        ),
        (
            "/etc/logrotate.d/twinstor",
            include_str!("../config/twinstor.logrotate"),
        ),
    ]
}

/// Bring the on-disk static artifacts back in line with the embedded copies.
/// Best-effort (the daemon must come up even on a read-only or half-broken
/// filesystem); a drifted file is backed up once to `<path>.bak-prev` before
/// the overwrite so a hand-patched handler is recoverable. Missing files are
/// (re)created: the daemon only runs on set-up hosts, so absence is damage,
/// not a fresh system.
pub(crate) async fn reconcile_static_artifacts() {
    for (path, want) in static_artifacts() {
        let current = tokio::fs::read_to_string(path).await.ok();
        if current.as_deref() == Some(want) {
            continue;
        }
        if current.is_some() {
            let _ = tokio::fs::copy(path, format!("{path}.bak-prev")).await;
        }
        match write_managed(path, want, artifact_mode(path)).await {
            Ok(_) => {
                tracing::info!(
                    path,
                    existed = current.is_some(),
                    "reconciled managed artifact with this binary's embedded copy (config drift)"
                );
            }
            Err(e) => tracing::warn!(path, error = %e, "could not reconcile managed artifact"),
        }
    }
}

/// The mode of a static artifact created new: the handlers are executed.
fn artifact_mode(path: &str) -> u32 {
    if path.ends_with(".sh") { 0o755 } else { 0o644 }
}

/// Write a file that something else may run or read at any moment (DRBD runs
/// the handlers, and they read the files next to their configuration): only
/// when its content changes, and atomically (`cli::write_atomic_mode`). A
/// handler run in flight keeps the version it started with, and a new run
/// reads one version whole. Bash reads a script from its open file as it
/// goes, so a file rewritten in place under a running handler would hand it
/// the new text at the old offset. `new_mode` applies to a file that does not
/// exist yet; an existing one keeps its mode and owner. Returns whether it
/// wrote.
pub(crate) async fn write_managed(path: &str, content: &str, new_mode: u32) -> Result<bool> {
    if tokio::fs::read_to_string(path).await.ok().as_deref() == Some(content) {
        return Ok(false);
    }
    crate::cli::write_atomic_mode(std::path::Path::new(path), content.as_bytes(), new_mode).await?;
    Ok(true)
}

/// The `# twinstor-config-version: N` stamp of a generated .res, 0 when the
/// file predates the stamp. Detection only: rewriting the .res needs `drbdadm
/// adjust` and a topology-change guard, which `regenerate-config` (also run by
/// `upgrade-apply`) provides.
pub(crate) fn res_config_version(res_text: &str) -> u32 {
    res_text
        .lines()
        .find_map(|l| l.trim().strip_prefix("# twinstor-config-version:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{CONFIG_VERSION, res_config_version, static_artifacts};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_managed_file_is_replaced_whole_and_an_open_reader_keeps_the_old_one() {
        use std::io::{Read, Seek};
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::heal_state::test_tmp_dir()
            .join(format!("twinstor-test-managed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("twinstor-fence-peer.sh");
        let p = path.to_str().unwrap().to_string();
        let old = format!("#!/bin/bash\n{}", "echo old\n".repeat(20_000));
        let new = format!("#!/bin/bash\n{}", "echo NEW\n".repeat(30_000));
        // Created with the mode asked for a new file.
        assert!(super::write_managed(&p, &old, 0o755).await.unwrap());
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o755);
        // Identical content: nothing written, not even a new inode.
        let ino = |p: &std::path::Path| {
            std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap())
        };
        let before = ino(&path);
        assert!(!super::write_managed(&p, &old, 0o755).await.unwrap());
        assert_eq!(ino(&path), before);
        // A reader with the file open (a running handler) part-way in.
        let mut open = std::fs::File::open(&path).unwrap();
        let mut head = vec![0u8; 100];
        open.read_exact(&mut head).unwrap();
        // Readers that open it meanwhile see one version whole.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (stop2, path2, old2, new2) = (stop.clone(), path.clone(), old.clone(), new.clone());
        let watcher = std::thread::spawn(move || {
            let mut reads = 0u32;
            while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok(text) = std::fs::read_to_string(&path2) {
                    assert!(text == old2 || text == new2, "a partial file was exposed");
                    reads += 1;
                }
            }
            reads
        });
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o750)).unwrap();
        for i in 0..20 {
            let text = if i % 2 == 0 { &new } else { &old };
            assert!(super::write_managed(&p, text, 0o755).await.unwrap());
        }
        assert!(super::write_managed(&p, &new, 0o755).await.unwrap());
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(watcher.join().unwrap() > 0);
        // The open reader still reads the content it started with.
        let mut rest = String::new();
        open.read_to_string(&mut rest).unwrap();
        open.rewind().unwrap();
        let mut whole = String::new();
        open.read_to_string(&mut whole).unwrap();
        assert_eq!(whole, old);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), new);
        // An existing file keeps its mode; no temp file is left.
        assert_eq!(mode(&path), 0o750);
        assert!(!dir.join(".twinstor-fence-peer.sh.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn res_version_stamp_roundtrip() {
        let stamped = format!("# twinstor-config-version: {CONFIG_VERSION}\nresource r {{}}\n");
        assert_eq!(res_config_version(&stamped), CONFIG_VERSION);
        // Pre-stamp deployments read as version 0.
        assert_eq!(res_config_version("resource r {}\n"), 0);
        assert_eq!(res_config_version(""), 0);
    }

    /// Run the embedded fence-peer handler against PATH shims in a scratch
    /// root. `state` files drive the shims: role, susp (the resource's
    /// suspended: set), ping_rc, hostname. Nothing on the replication or
    /// beacon addresses listens (127.0.0.254), so the peer reads as down.
    struct FenceRig {
        root: std::path::PathBuf,
    }

    impl FenceRig {
        fn new(tag: &str) -> Self {
            let root = crate::heal_state::test_tmp_dir()
                .join(format!("twinstor-test-fence-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            for d in ["bin", "etc", "run", "state", "varlib"] {
                std::fs::create_dir_all(root.join(d)).unwrap();
            }
            let script = static_artifacts()
                .into_iter()
                .find(|(p, _)| p.ends_with("twinstor-fence-peer.sh"))
                .unwrap()
                .1;
            std::fs::write(root.join("fence-peer.sh"), script).unwrap();
            std::fs::write(
                root.join("etc/twinstor.toml"),
                "peer_address = \"127.0.0.254\"\ndrbd_port = 1\n",
            )
            .unwrap();
            let st = root.join("state");
            let shims = [
                (
                    "drbdadm",
                    format!(
                        "#!/bin/sh\nS={st}\necho \"$*\" >> $S/drbdadm.calls\n[ -f $S/newest_after_start ] && [ -f $S/../run/fence-peer.newest ] && cp $S/newest_after_start $S/../run/fence-peer.newest\ncase \"$1\" in\n\
                     role) [ -f $S/role_fails ] && exit 1; cat $S/role ;;\n\
                     status) [ -f $S/status_fails ] && exit 1; s=$(cat $S/susp); [ \"$(cat $S/cstate 2>/dev/null)\" = Connected ] && [ ! -f $S/keep_fencing ] && s=$(echo \"$s\" | sed 's/,*fencing//; s/^,//'); [ -n \"$s\" ] || s=no; [ \"$(cat $S/susp)\" = \"\" ] && s=; echo \"$2 role:$(cat $S/role) suspended:$s\" ;;\n\
                     cstate) cat $S/cstate 2>/dev/null || echo StandAlone ;;\n\
                     get-gi) cat $S/gi 2>/dev/null ;;\n\
                     dstate) cat $S/dstate 2>/dev/null || echo UpToDate/UpToDate ;;\n\
                     suspend-io) [ -f $S/suspend_rc ] && exit $(cat $S/suspend_rc); echo user,fencing > $S/susp; [ -f $S/suspend_hangs ] && sleep 30 ;;\n\
                     resume-io) echo no > $S/susp; [ -f $S/drop_on_resume ] && {{ echo '[9.9] drbd twinstor-data x: conn( Connected -> NetworkFailure )' >> $S/dmesg_after; echo Connecting > $S/cstate; }} ;;\n\
                     new-current-uuid) [ -f $S/ncu_rc ] && {{ echo 'Failure: (151) Device is connected' >&2; exit $(cat $S/ncu_rc); }}; if [ -f $S/gi_new ]; then cat $S/gi_new > $S/gi; else g=$(cat $S/gi); r=${{g#*:}}; echo \"AAAA0000AAAA0000:${{g%%:*}}:${{r#*:}}\" > $S/gi; fi ;;\n\
                     esac\nexit 0\n",
                        st = st.display()
                    ),
                ),
                (
                    "drbdsetup",
                    format!(
                        "#!/bin/sh\nS={st}\ncase \"$1\" in\n\
                     get-gi) echo \"$*\" >> $S/drbdsetup.calls; [ -f $S/getgi_fails ] && exit 10; cat $S/gi 2>/dev/null ;;\n\
                     esac\nexit 0\n",
                        st = st.display()
                    ),
                ),
                (
                    "ping",
                    format!("#!/bin/sh\nexit $(cat {}/ping_rc)\n", st.display()),
                ),
                (
                    "ip",
                    "#!/bin/sh\necho 'default via 127.0.0.253 dev lo'\n".to_string(),
                ),
                (
                    "hostname",
                    format!("#!/bin/sh\ncat {}/hostname\n", st.display()),
                ),
                ("logger", "#!/bin/sh\nexit 0\n".to_string()),
                (
                    "dmesg",
                    format!(
                        "#!/bin/sh\n[ -f {s}/dmesg_fails ] && exit 1\ncat {s}/dmesg 2>/dev/null; cat {s}/kmsg 2>/dev/null; cat {s}/dmesg_after 2>/dev/null\nexit 0\n",
                        s = st.display()
                    ),
                ),
            ];
            for (name, body) in shims {
                let p = root.join("bin").join(name);
                std::fs::write(&p, body).unwrap();
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let rig = FenceRig { root };
            rig.set("role", "Primary");
            rig.set("susp", "fencing");
            rig.set("ping_rc", "0");
            rig.set("hostname", "twinstor-2");
            rig
        }
        fn set(&self, key: &str, val: &str) {
            std::fs::write(self.root.join("state").join(key), val).unwrap();
        }
        fn marker(&self) -> std::path::PathBuf {
            self.root.join("run/fence-yielded")
        }
        fn lock(&self) -> std::path::PathBuf {
            self.root.join("run/fence-peer.lock")
        }
        fn command(&self, lock_wait: u32) -> std::process::Command {
            let mut c = std::process::Command::new("bash");
            c.arg(self.root.join("fence-peer.sh"))
                .env("TWINSTOR_SHIM_PATH", self.root.join("bin"))
                .env("TWINSTOR_ETC_DIR", self.root.join("etc"))
                .env("TWINSTOR_RUN_DIR", self.root.join("run"))
                .env("TWINSTOR_FENCE_LOG", self.root.join("fence.log"))
                .env("TWINSTOR_FENCE_LOCK_WAIT", lock_wait.to_string())
                .env("TWINSTOR_LINGER_SECS", "1")
                .env("TWINSTOR_KMSG", self.root.join("state/kmsg"))
                .env("TWINSTOR_VARLIB_DIR", self.root.join("varlib"))
                .env("DRBD_RESOURCE", "twinstor-data")
                .env("DRBD_PEER_NODE_ID", "1")
                .env("TWINSTOR_DAEMON_EXE", self.daemon_exe());
            c
        }
        fn run(&self, lock_wait: u32) -> i32 {
            self.command(lock_wait).status().unwrap().code().unwrap()
        }
        fn log(&self) -> String {
            std::fs::read_to_string(self.root.join("fence.log")).unwrap_or_default()
        }
        /// The freeze verdict of the latest run (its `started:` line).
        fn last_freeze(&self) -> String {
            let log = self.log();
            let line = log
                .lines()
                .rfind(|l| l.contains("started:"))
                .unwrap_or("")
                .to_string();
            line.rsplit("freeze=[")
                .next()
                .unwrap_or("")
                .trim_end_matches(']')
                .to_string()
        }
        fn daemon_exe(&self) -> std::path::PathBuf {
            self.root.join("daemon/twinstor")
        }
        /// A process standing in for the daemon: the rig's "installed binary"
        /// (a copy of bash) running with `arg` among its arguments, as the
        /// unit runs `twinstor ... daemon`.
        fn fake_process(&self, arg: &str) -> FakeProc {
            let exe = self.daemon_exe();
            if !exe.exists() {
                std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
                let bash = std::process::Command::new("sh")
                    .args(["-c", "command -v bash"])
                    .output()
                    .unwrap()
                    .stdout;
                std::fs::copy(String::from_utf8_lossy(&bash).trim(), &exe).unwrap();
            }
            // `; :` keeps bash from exec'ing sleep (the exe must stay ours).
            // A fork elsewhere in the test process can still hold the copy's
            // write descriptor for a moment (ETXTBSY): retry.
            let child = (0..50)
                .find_map(|_| {
                    std::process::Command::new(&exe)
                        .args(["-c", "sleep 300; :", arg])
                        .spawn()
                        .map_err(|_| std::thread::sleep(std::time::Duration::from_millis(20)))
                        .ok()
                })
                .expect("spawn the fake daemon");
            // Wait until the kernel shows it running the rig's binary.
            for _ in 0..100 {
                if std::fs::read_link(format!("/proc/{}/exe", child.id())).is_ok_and(|p| p == exe) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            FakeProc(child)
        }
        fn flag(&self, pid: u32) {
            std::fs::write(self.root.join("run/fs-freeze"), pid.to_string()).unwrap();
        }
    }

    struct FakeProc(std::process::Child);
    impl FakeProc {
        fn pid(&self) -> u32 {
            self.0.id()
        }
    }
    impl Drop for FakeProc {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A listener on `ip:port`, waiting while another test holds it.
    fn bind_or_wait(ip: &str, port: u16) -> std::net::TcpListener {
        (0..1500)
            .find_map(|_| {
                std::net::TcpListener::bind((ip, port))
                    .map_err(|_| std::thread::sleep(std::time::Duration::from_millis(100)))
                    .ok()
            })
            .unwrap_or_else(|| panic!("could not bind {ip}:{port}"))
    }

    impl Drop for FenceRig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn fence_rig_usable() -> bool {
        ["bash", "flock"].iter().all(|b| {
            std::process::Command::new("sh")
                .args(["-c", &format!("command -v {b}")])
                .output()
                .is_ok_and(|o| o.status.success())
        })
    }

    #[test]
    fn fence_peer_baseline_gateway_reachable_survives() {
        if !fence_rig_usable() {
            return;
        }
        let rig = FenceRig::new("base");
        assert_eq!(rig.run(5), 4, "{}", rig.log());
        rig.set("ping_rc", "1");
        assert_eq!(rig.run(5), 1, "{}", rig.log());
        assert!(rig.marker().exists(), "an isolated node records its yield");
    }

    /// A yield is bound to the disconnect its run decides: with a loss of
    /// the link after the run's start mark, no yield marker (the run for the
    /// newer disconnect decides). A yield that stands names its run and start,
    /// and marks the kernel log beside the run's start mark.
    #[test]
    fn fence_peer_yields_only_for_the_disconnect_it_decides() {
        if !fence_rig_usable() {
            return;
        }
        let rig = FenceRig::new("yieldbound");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("ping_rc", "1");
        assert_eq!(rig.run(5), 1, "{}", rig.log());
        let marker = std::fs::read_to_string(rig.marker()).expect("yield recorded");
        let run = rig
            .log()
            .lines()
            .find(|l| l.contains("verdict=isolated_yield"))
            .and_then(|l| l.split_once('[').and_then(|(_, r)| r.split_once(']')))
            .map(|(pid, _)| pid.to_string())
            .expect("the run's pid");
        assert!(marker.contains(&format!("run={run}\n")), "{marker}");
        assert!(marker.contains("start="), "{marker}");
        let kmsg = std::fs::read_to_string(rig.root.join("state/kmsg")).unwrap();
        let start = kmsg
            .find(&format!("twinstor-fence-peer run {run} "))
            .expect("start mark");
        let mark = kmsg
            .find(&format!("twinstor-fence-peer yield twinstor-data {run} "))
            .expect("yield mark");
        assert!(start < mark, "{kmsg}");
        // A loss after this run's start mark: no yield, exit 1.
        let rig = FenceRig::new("yieldsuperseded");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("ping_rc", "1");
        rig.set(
            "dmesg_after",
            "[200.000001] drbd twinstor-data twinstor-2: conn( Connected -> NetworkFailure ) peer( Primary -> Unknown )\n",
        );
        assert_eq!(rig.run(5), 1, "{}", rig.log());
        assert!(
            rig.log().contains("verdict=superseded_yield exit=1"),
            "{}",
            rig.log()
        );
        assert!(!rig.marker().exists(), "{}", rig.log());
        assert!(
            !drbdadm_calls(&rig).contains("suspend-io"),
            "{}",
            drbdadm_calls(&rig)
        );
    }

    /// The yield texts say "served nobody" only when the kernel log shows
    /// the copy frozen since the disconnect.
    #[test]
    fn fence_peer_says_served_nobody_only_when_the_log_shows_it() {
        if !fence_rig_usable() {
            return;
        }
        let drop = "[100.000001] drbd twinstor-data: susp-io( no -> fencing )\n\
                    [100.000002] drbd twinstor-data twinstor-2: conn( Connected -> NetworkFailure ) peer( Primary -> Unknown )\n";
        let rig = FenceRig::new("servedfrozen");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("ping_rc", "1");
        rig.set("dmesg", drop);
        let _ = std::fs::remove_file(rig.root.join("run/fence-peer.newest"));
        assert_eq!(rig.run(5), 1, "{}", rig.log());
        assert!(
            rig.log()
                .contains("frozen since the disconnect, served nobody"),
            "{}",
            rig.log()
        );
        let rig = FenceRig::new("servedunfrozen");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("ping_rc", "1");
        rig.set("susp", "no");
        rig.set(
            "dmesg",
            &format!(
                "{drop}[100.000100] drbd twinstor-data: susp-io( fencing -> no ) [after-fencing]\n"
            ),
        );
        let _ = rig.run(5);
        assert!(!rig.log().contains("served nobody"), "{}", rig.log());
        assert!(
            rig.log()
                .contains("ran unfrozen for a moment after the disconnect"),
            "{}",
            rig.log()
        );
        // The record path marks the kernel log for the daemon's check.
        let kmsg = std::fs::read_to_string(rig.root.join("state/kmsg")).unwrap();
        assert!(
            kmsg.contains("twinstor-fence-peer acked twinstor-data "),
            "{kmsg}"
        );
    }

    /// A `ping` for the rig that records its arguments and answers only
    /// for `answering`.
    fn recording_ping(rig: &FenceRig, answering: &str) -> std::path::PathBuf {
        let calls = rig.root.join("state/ping.calls");
        let p = rig.root.join("bin/ping");
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\nfor a; do t=$a; done\necho \"$*\" >> {}\n[ \"$t\" = \"{answering}\" ]\n",
                calls.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        calls
    }

    #[test]
    fn fence_peer_pings_the_client_probes_with_the_gateway() {
        if !fence_rig_usable() {
            return;
        }
        let rig = FenceRig::new("clientprobe");
        let calls = recording_ping(&rig, "192.0.2.10");
        // Only plain IPv4 lines count, each once, and nothing else in the
        // file is ever run or pinged.
        std::fs::write(
            rig.root.join("etc/client-probe"),
            "# beside the gateway\n192.0.2.10 # the switch\nnas.example\n$(touch pwned)\n\
             192.0.2.10\n1.2.3.4.5\n-c 1000\n192.0.2.11",
        )
        .unwrap();
        std::fs::write(
            rig.root.join("etc/ping-targets"),
            "192.0.2.10\n192.0.2.20\n",
        )
        .unwrap();
        assert_eq!(rig.run(5), 4, "{}", rig.log());
        // The probes and the gateway are one target; a ping target that is
        // also a probe is not pinged a second time.
        assert!(
            rig.log()
                .contains("targets=[192.0.2.10+192.0.2.11+127.0.0.253 192.0.2.20]"),
            "{}",
            rig.log()
        );
        assert!(
            rig.log().contains("192.0.2.10 reachable -> exit 4"),
            "{}",
            rig.log()
        );
        // All three were pinged at the first step, the probes through the
        // default route's device and the gateway as every version pings it.
        // The answer ended the run: no further step, no ping target.
        let pinged = std::fs::read_to_string(&calls).unwrap();
        let mut first: Vec<&str> = pinged.lines().collect();
        first.sort_unstable();
        assert_eq!(
            first,
            [
                "-c 1 -W 1 -I lo 192.0.2.10",
                "-c 1 -W 1 -I lo 192.0.2.11",
                "-c 1 -W 1 127.0.0.253",
            ],
            "{pinged}"
        );
        assert!(!rig.root.join("pwned").exists());
        // The probes are one more way to answer, not the only one: when
        // they fall silent the ping targets are still tried, and a node
        // that reaches none of them yields as before.
        let _ = std::fs::remove_file(&calls);
        recording_ping(&rig, "192.0.2.20");
        assert_eq!(rig.run(5), 4, "{}", rig.log());
        let pinged = std::fs::read_to_string(&calls).unwrap();
        assert!(pinged.contains("192.0.2.20"), "{pinged}");
        assert!(
            rig.log()
                .contains("192.0.2.10, 192.0.2.11, 127.0.0.253 unreachable"),
            "{}",
            rig.log()
        );
        // Silent probes cost the steps of one target, not of three: each
        // step pings the three addresses once.
        for step in ["-c 1 -W 1", "-c 2 -W 1"] {
            assert_eq!(
                pinged
                    .lines()
                    .filter(|l| l.starts_with(step) && !l.ends_with("192.0.2.20"))
                    .count(),
                3,
                "{step}: {pinged}"
            );
        }
        let rig = FenceRig::new("clientprobe-none");
        recording_ping(&rig, "none");
        std::fs::write(rig.root.join("etc/client-probe"), "192.0.2.10\n").unwrap();
        assert_eq!(rig.run(5), 1, "{}", rig.log());
        // A file with nothing usable in it changes nothing.
        let rig = FenceRig::new("clientprobe-junk");
        std::fs::write(rig.root.join("etc/client-probe"), "garbage\n\n").unwrap();
        std::fs::write(rig.root.join("etc/ping-targets"), "192.0.2.20\n").unwrap();
        assert_eq!(rig.run(5), 4, "{}", rig.log());
        assert!(
            rig.log().contains("targets=[127.0.0.253 192.0.2.20]"),
            "{}",
            rig.log()
        );
    }

    #[test]
    fn fence_peer_without_a_client_probe_pings_as_every_version_does() {
        if !fence_rig_usable() {
            return;
        }
        // No probe file: the gateway, then the ping targets in the order of
        // the file, a repeated address included, one ping at a time, with
        // the steps and the options every version uses.
        let sequence = |rig: &FenceRig, steps: &[&str]| {
            let calls = recording_ping(rig, "none");
            std::fs::write(
                rig.root.join("etc/ping-targets"),
                "127.0.0.253\n192.0.2.20 # the switch\n192.0.2.21",
            )
            .unwrap();
            assert_eq!(rig.run(5), 1, "{}", rig.log());
            assert!(
                rig.log()
                    .contains("targets=[127.0.0.253 127.0.0.253 192.0.2.20 192.0.2.21]"),
                "{}",
                rig.log()
            );
            let pinged = std::fs::read_to_string(&calls).unwrap();
            let mut expected: Vec<String> = Vec::new();
            for t in ["127.0.0.253", "127.0.0.253", "192.0.2.20", "192.0.2.21"] {
                for step in steps {
                    expected.push(format!("{step} {t}"));
                }
            }
            // The direct-link address is pinged after the targets, to label
            // the outcome.
            let targets: Vec<&str> = pinged
                .lines()
                .filter(|l| !l.ends_with("127.0.0.250"))
                .collect();
            assert_eq!(targets, expected, "{pinged}");
            assert!(!pinged.contains("-I"), "{pinged}");
        };
        sequence(
            &FenceRig::new("noprobe-sequence"),
            &["-c 1 -W 1", "-c 2 -W 1"],
        );
        // With I/O frozen (a direct link), the third step.
        let rig = FenceRig::new("noprobe-sequence-frozen");
        std::fs::write(rig.root.join("etc/direct-peer"), "127.0.0.250\n").unwrap();
        sequence(&rig, &["-c 1 -W 1", "-c 2 -W 1", "-c 4 -i 0.5 -W 1"]);
    }

    #[test]
    fn the_handler_reads_the_client_probe_file_as_the_daemon_does() {
        if !fence_rig_usable() {
            return;
        }
        let script = static_artifacts()
            .into_iter()
            .find(|(p, _)| p.ends_with("twinstor-fence-peer.sh"))
            .unwrap()
            .1;
        let begin = script.find("# client-probe parse: begin").unwrap();
        let end = script.find("# client-probe parse: end").unwrap();
        let dir = crate::heal_state::test_tmp_dir()
            .join(format!("twinstor-test-probe-parse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let driver = dir.join("parse.sh");
        std::fs::write(
            &driver,
            format!("ETC=$1\n{}\necho \"$PROBE_LIST\"\n", &script[begin..end]),
        )
        .unwrap();
        let handler = |locale: &str| -> Vec<String> {
            let out = std::process::Command::new("bash")
                .arg(&driver)
                .arg(&dir)
                .env("LC_ALL", locale)
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .map(str::to_string)
                .collect()
        };
        // No file: no probe.
        assert!(handler("C").is_empty());
        let many_comments = format!("{}192.0.2.10\n", "# comment\n".repeat(64));
        let just_in_time = format!("{}192.0.2.10\n", "# comment\n".repeat(63));
        let padded = |n: usize| format!("192.0.2.10{}# {}\n", " ".repeat(n), "x".repeat(400));
        let (padded_in, padded_out) = (padded(246), padded(247));
        let files: Vec<&[u8]> = vec![
            b"",
            b"\n\n",
            b"192.0.2.10\n",
            b"192.0.2.10",
            b"192.0.2.10\n192.0.2.11",
            b"# the firewall\n192.0.2.10\n\n  192.0.2.11  # the switch\n",
            b"192.0.2.10\r\n192.0.2.11\r\n",
            b"\t192.0.2.10\t\r\n",
            b"\r192.0.2.10\n \r\t192.0.2.11 \t\r \n",
            b"192.0.2.10#x\n#192.0.2.11\n",
            b"192.0.2.010\n192.0.2.\n.192.0.2.1\n192.0.2\n192.0.2.1.1\n192..2.1\n",
            b"192.0. 2.1\n192.0.2.1 192.0.2.2\n192.0.2.1,192.0.2.2\n",
            b"256.0.0.1\n1.2.3.256\n1.2.3.1000\n0001.2.3.4\n00.0.0.1\n",
            b"0.0.0.0\n255.255.255.255\n1.2.3.4\n10.0.0.01\n",
            b"192.0.2.1\n192.0.2.1\nx\n192.0.2.2\n192.0.2.2\n192.0.2.3\n192.0.2.4\n",
            b"192.0.2.4\n192.0.2.3\n192.0.2.2\n192.0.2.1\n192.0.2.4\n",
            b"nas.example\n$(touch pwned)\n`touch pwned`\n-c 1000\n*\n?.?.?.?\n[0-9].1.1.1\n",
            b"192.0.2.10\\\n192.0.2.11\\\n",
            b"+1.2.3.4\n-1.2.3.4\n1.2.3.4-\n0x7f.0.0.1\n1e1.0.0.1\n",
            b"192.0.2.10\x00\n19\x002.0.2.11\n",
            b"192.0.2.\xff10\n192.0.2.11 # caf\xe9\n\xc3\xa9 192.0.2.12\n",
            "١٩٢.0.2.1\n1².0.2.1\n192.0.2.10 # été\n192.0.2.11\u{a0}\n".as_bytes(),
            many_comments.as_bytes(),
            just_in_time.as_bytes(),
            padded_in.as_bytes(),
            padded_out.as_bytes(),
        ];
        for (i, bytes) in files.iter().enumerate() {
            std::fs::write(dir.join("client-probe"), bytes).unwrap();
            let daemon: Vec<String> = crate::client_probe::parse(&String::from_utf8_lossy(bytes))
                .iter()
                .map(|p| p.to_string())
                .collect();
            for locale in ["C", "C.UTF-8", "en_US.UTF-8"] {
                assert_eq!(
                    handler(locale),
                    daemon,
                    "file {i} ({locale}): {:?}",
                    String::from_utf8_lossy(bytes)
                );
            }
        }
        // A NUL anywhere in the file: no list on either side, whatever the
        // rest says.
        for bytes in [
            &b"192.0.2.10\n\x00"[..],
            b"\x00192.0.2.10\n",
            b"192.0.2.10\n192.0.2.11\x00",
        ] {
            std::fs::write(dir.join("client-probe"), bytes).unwrap();
            assert!(handler("C").is_empty(), "{bytes:?}");
            assert!(crate::client_probe::parse(&String::from_utf8_lossy(bytes)).is_empty());
        }
        // The corpus is not all refusals.
        std::fs::write(dir.join("client-probe"), files[5]).unwrap();
        assert_eq!(handler("C"), ["192.0.2.10", "192.0.2.11"]);
        assert!(!dir.join("pwned").exists());
    }

    #[test]
    fn the_handoff_carries_the_client_probe_and_older_nodes_ignore_it() {
        use super::SharedSetup;
        let s = SharedSetup {
            arbitrated: true,
            peer_ip: "192.0.2.133".parse().unwrap(),
            direct_ip: Some("10.99.99.1".parse().unwrap()),
            ping_targets: vec![],
            client_probes: vec!["192.0.2.11".parse().unwrap(), "192.0.2.10".parse().unwrap()],
            full_sync: false,
            drbd_port: 7789,
            chap_user: "twinstor".into(),
            publisher_uuid: "u".into(),
            chap_check: None,
            silent_client_network: false,
        };
        let line = s.encode();
        // An added key at the end: the format stays v=1.
        assert!(line.starts_with("v=1;"), "{line}");
        assert!(
            line.ends_with(";client_probe=192.0.2.10,192.0.2.11;silent_client=0"),
            "{line}"
        );
        let back = SharedSetup::decode(&line).unwrap();
        assert_eq!(
            crate::client_probe::canonical(&back.client_probes),
            "192.0.2.10,192.0.2.11"
        );
        // A handoff from a first node without the key, and one with an entry
        // that is not an address: no probe, the rest still read.
        let older = line.rsplit_once(";client_probe=").unwrap().0;
        assert!(SharedSetup::decode(older).unwrap().client_probes.is_empty());
        let junk = format!("{older};client_probe=nas.example");
        assert!(SharedSetup::decode(&junk).unwrap().client_probes.is_empty());
    }

    #[test]
    fn fence_peer_arbitrated_keep_intent_keeps_serving() {
        if !fence_rig_usable() {
            return;
        }
        // Arbitrated, gateway down, peer reachable: without a keep intent the
        // node yields. With the daemon's mutual-freeze keep intent bound to
        // this node's generation it keeps serving, before any yield rule (a
        // run that waited on the lock while the daemon resumed must not freeze
        // the keeper again), and only while the intent names this node's
        // current or bitmap generation.
        let rig = FenceRig::new("keepintent");
        std::fs::write(rig.root.join("etc/direct-peer"), "127.0.0.253\n").unwrap();
        let intent = rig.root.join("run/arb-mutual-keep");
        rig.set("ping_rc", "1");
        rig.set("susp", "user");
        std::fs::write(rig.marker(), "yielded\n").unwrap();
        // Bound to the current generation (before the keeper's new generation).
        std::fs::write(&intent, "711F99C562B81B52\n").unwrap();
        rig.set(
            "gi",
            "711F99C562B81B53:0000000000000000:264E6B831F610398:0:1:1:1:1:0:0:0:1:0:1:0:1",
        );
        assert_eq!(rig.run(5), 4, "{}", rig.log());
        assert!(rig.log().contains("keep_win"), "{}", rig.log());
        // Bound to the bitmap generation (after it).
        rig.set(
            "gi",
            "06B424565A635FA7:711F99C562B81B53:264E6B831F610398:0:1:1:1:1:0:0:0:1:0:1:0:1",
        );
        assert_eq!(rig.run(5), 4, "{}", rig.log());
        assert_eq!(rig.log().matches("keep_win").count(), 2, "{}", rig.log());
        // An intent from an earlier episode (the pair resynced since): the
        // yield in force stands.
        rig.set(
            "gi",
            "38DD10FC3F5DEEFF:0000000000000000:06B424565A635FA6:711F99C562B81B52:1:1:1:1:0:0:0:1:0:1:0:1",
        );
        assert_eq!(rig.run(5), 1, "{}", rig.log());
        assert_eq!(rig.log().matches("keep_win").count(), 2, "{}", rig.log());
        // Fate-shared (no direct link): never.
        std::fs::remove_file(rig.root.join("etc/direct-peer")).unwrap();
        rig.set(
            "gi",
            "711F99C562B81B53:0000000000000000:264E6B831F610398:0:1:1:1:1:0:0:0:1:0:1:0:1",
        );
        let _ = rig.run(5);
        assert_eq!(rig.log().matches("keep_win").count(), 2, "{}", rig.log());
    }

    #[test]
    fn fence_peer_diskless_node_keeps_the_peer_portal() {
        if !fence_rig_usable() {
            return;
        }
        // Fate-shared (no direct link), Primary: an UpToDate node fences the
        // path through the peer's portal; a Diskless one holds no copy, so
        // that path is its guests' only one and stays.
        let rig = FenceRig::new("diskless");
        let fenced = rig.root.join("run/peer-portal-fenced");
        rig.set("dstate", "Diskless/UpToDate");
        let _ = rig.run(5);
        assert!(!fenced.exists(), "{}", rig.log());
        assert!(rig.log().contains("Diskless"), "{}", rig.log());
        rig.set("dstate", "UpToDate/UpToDate");
        let _ = rig.run(5);
        assert!(fenced.exists(), "{}", rig.log());
    }

    #[test]
    fn fence_peer_suspend_is_judged_by_the_live_state_not_the_exit_code() {
        // Called from inside the handler, suspend-io can apply the suspend
        // within seconds yet not return before its 10 s timeout, and a retry
        // then fails on the suspend already in place. Without checking the
        // live state every yield would be logged as a failed suspend, late.
        if !fence_rig_usable() {
            return;
        }
        let rig = FenceRig::new("susphang");
        rig.set("ping_rc", "1");
        rig.set("suspend_hangs", "");
        let t0 = std::time::Instant::now();
        assert_eq!(rig.run(5), 1, "{}", rig.log());
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(5),
            "took {:?}: {}",
            t0.elapsed(),
            rig.log()
        );
        assert!(rig.marker().exists(), "{}", rig.log());
        assert!(!rig.log().contains("suspend-io failed"), "{}", rig.log());
        // A suspend that really fails is still reported.
        let rig = FenceRig::new("suspfail");
        rig.set("ping_rc", "1");
        rig.set("suspend_rc", "20");
        assert_eq!(rig.run(5), 1, "{}", rig.log());
        assert!(
            rig.log().contains("suspend-io failed (rc=20"),
            "{}",
            rig.log()
        );
        assert!(rig.marker().exists(), "{}", rig.log());
    }

    #[test]
    fn fence_peer_freeze_yields_to_live_peer_over_keeper() {
        // A cut shorter than the handler: the link is back, the peer's DRBD
        // listens and its portal answers, DRBD sits StandAlone. Without freeze
        // mode the lower hostname keeps serving; in freeze mode it yields
        // frozen so where the guests ran decides.
        if !fence_rig_usable() {
            return;
        }
        // Freeze mode probes the peer's beacon (7900), not its portal (3260,
        // fenced by this same handler on a fate-shared pool): no portal here.
        // A loopback address of its own, so no other test's beacon answers.
        let beacon = bind_or_wait("127.0.0.8", 7900);
        let drbd = bind_or_wait("127.0.0.8", 0);
        let _keep = (&drbd, &beacon);
        let rig = FenceRig::new("fzkeeper");
        std::fs::write(
            rig.root.join("etc/twinstor.toml"),
            format!(
                "peer_address = \"127.0.0.8\"\ndrbd_port = {}\n",
                drbd.local_addr().unwrap().port()
            ),
        )
        .unwrap();
        let shim = rig.root.join("bin/drbdsetup");
        std::fs::write(&shim, "#!/bin/sh\necho 'exists connection name:twinstor-data peer-node-id:1 conn-name:twinstor-2 connection:StandAlone'\necho 'exists path name:twinstor-data peer-node-id:1 conn-name:twinstor-2 local:ipv4:127.0.0.1:7789 peer:ipv4:127.0.0.8:7789 established:no'\n").unwrap();
        rig.set("hostname", "twinstor-1");
        assert_eq!(rig.run(60), 4, "{}", rig.log());
        assert!(rig.log().contains("tiebreak KEEPER"), "{}", rig.log());
        // A flag left by a daemon that is gone counts for nothing.
        std::fs::write(rig.root.join("run/fs-freeze"), "999999999").unwrap();
        assert_eq!(rig.run(60), 4, "{}", rig.log());
        let _ = std::fs::remove_file(rig.root.join("run/fs-freeze"));
        // The non-keeper without freeze mode still needs the portal: none
        // answers here, so it survives.
        rig.set("hostname", "twinstor-3");
        assert_eq!(rig.run(60), 4, "{}", rig.log());
        assert!(rig.log().contains("port 3260"), "{}", rig.log());
        rig.set("hostname", "twinstor-1");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("susp", "fencing");
        assert_eq!(rig.run(60), 1, "{}", rig.log());
        assert!(
            rig.marker().exists(),
            "the yield is recorded: {}",
            rig.log()
        );
        assert!(rig.log().contains("freeze mode"), "{}", rig.log());
    }

    #[test]
    fn fence_peer_freeze_yields_when_gateway_answers_after_lost_probe() {
        // The cut node's handler started during the cut: its first echo is
        // lost, the next ones answer once the link is back. Without freeze
        // mode it survives as before; in freeze mode it yields frozen.
        if !fence_rig_usable() {
            return;
        }
        let rig = FenceRig::new("fzlateping");
        let st = rig.root.join("state");
        let shim = rig.root.join("bin/ping");
        std::fs::write(&shim, format!(
            "#!/bin/sh\nif [ -f {s}/first_lost ]; then rm -f {s}/first_lost; exit 1; fi\nexit 0\n",
            s = st.display())).unwrap();
        std::fs::write(st.join("first_lost"), "").unwrap();
        assert_eq!(rig.run(60), 4, "{}", rig.log());
        assert!(!rig.marker().exists());
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        // No live peer daemon (nothing listens on this address's beacon):
        // yielding would leave no one to decide, so it survives.
        std::fs::write(
            rig.root.join("etc/twinstor.toml"),
            "peer_address = \"127.0.0.9\"\ndrbd_port = 1\n",
        )
        .unwrap();
        std::fs::write(st.join("first_lost"), "").unwrap();
        assert_eq!(rig.run(60), 4, "{}", rig.log());
        assert!(!rig.marker().exists());
        let beacon = bind_or_wait("127.0.0.7", 7900);
        let _keep = &beacon;
        std::fs::write(
            rig.root.join("etc/twinstor.toml"),
            "peer_address = \"127.0.0.7\"\ndrbd_port = 1\n",
        )
        .unwrap();
        std::fs::write(st.join("first_lost"), "").unwrap();
        assert_eq!(rig.run(60), 1, "{}", rig.log());
        assert!(
            rig.marker().exists(),
            "the yield is recorded: {}",
            rig.log()
        );
        assert!(
            rig.log().contains("network just came back"),
            "{}",
            rig.log()
        );
        // A gateway that answers at once: survive, freeze mode or not.
        let _ = std::fs::remove_file(rig.marker());
        rig.set("susp", "fencing");
        assert_eq!(rig.run(60), 4, "{}", rig.log());
    }

    #[test]
    fn fence_peer_freeze_mode_needs_the_running_daemon_itself() {
        if !fence_rig_usable() {
            return;
        }
        let rig = FenceRig::new("fzpid");
        assert_eq!(rig.run(5), 4, "{}", rig.log());
        assert_eq!(rig.last_freeze(), "0", "no flag: {}", rig.log());
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.run(5);
        assert_eq!(rig.last_freeze(), "1", "the daemon's PID: {}", rig.log());
        // An upgrade replaced the binary and has not restarted the daemon yet:
        // the kernel names it "<path> (deleted)", and it is still the daemon.
        std::fs::remove_file(rig.daemon_exe()).unwrap();
        assert!(
            std::fs::read_link(format!("/proc/{}/exe", daemon.pid()))
                .unwrap()
                .to_string_lossy()
                .ends_with(" (deleted)")
        );
        rig.run(5);
        assert_eq!(rig.last_freeze(), "1", "a replaced binary: {}", rig.log());
        drop(daemon);
        // The CLI runs the same binary, without `daemon`.
        let cli = rig.fake_process("status");
        rig.flag(cli.pid());
        rig.run(5);
        assert_eq!(
            rig.last_freeze(),
            "0",
            "the CLI reusing the PID: {}",
            rig.log()
        );
        // Another program reusing the PID, and a PID that is gone.
        rig.flag(std::process::id());
        rig.run(5);
        assert_eq!(rig.last_freeze(), "0", "another binary: {}", rig.log());
        rig.flag(999_999_999);
        rig.run(5);
        assert_eq!(rig.last_freeze(), "0", "a gone PID: {}", rig.log());
        // Arbitrated (a direct-link peer): never freeze mode, whatever the flag.
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        std::fs::write(rig.root.join("etc/direct-peer"), "127.0.0.253\n").unwrap();
        rig.run(5);
        assert_eq!(rig.last_freeze(), "0", "arbitrated: {}", rig.log());
    }

    #[test]
    fn fence_peer_freeze_waits_for_live_peer_with_closed_drbd_port() {
        // Both copies StandAlone after an aborted handshake: the peer's daemon
        // answers but its DRBD port opens only when its daemon reconnects.
        // Surviving on the closed port while the peer's run does the same
        // makes two writers; in freeze mode the handler waits for the listener
        // and then yields to the live peer.
        if !fence_rig_usable() {
            return;
        }
        let beacon = bind_or_wait("127.0.0.6", 7900);
        let drbd_port = bind_or_wait("127.0.0.6", 0).local_addr().unwrap().port();
        let _keep = &beacon;
        let rig = FenceRig::new("fzclosed");
        std::fs::write(
            rig.root.join("etc/twinstor.toml"),
            format!("peer_address = \"127.0.0.6\"\ndrbd_port = {drbd_port}\n"),
        )
        .unwrap();
        std::fs::write(rig.root.join("bin/drbdsetup"), "#!/bin/sh\necho 'exists connection name:twinstor-data peer-node-id:1 conn-name:twinstor-2 connection:StandAlone'\necho 'exists path name:twinstor-data peer-node-id:1 conn-name:twinstor-2 local:ipv4:127.0.0.1:7789 peer:ipv4:127.0.0.6:7789 established:no'\n").unwrap();
        rig.set("hostname", "twinstor-1");
        // Without freeze mode: the closed port reads as a gone peer, survive.
        assert_eq!(rig.run(60), 4, "{}", rig.log());
        assert!(!rig.log().contains("waiting up to"), "{}", rig.log());
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        // The port never opens: survive after the wait.
        assert_eq!(rig.run(60), 4, "{}", rig.log());
        assert!(rig.log().contains("waiting up to 6s"), "{}", rig.log());
        assert!(!rig.marker().exists());
        // The peer's daemon reconnects 2 s in: its port opens, yield frozen.
        let opener = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(2));
            bind_or_wait("127.0.0.6", drbd_port)
        });
        let waits = rig.log().matches("waiting up to 6s").count();
        assert_eq!(rig.run(60), 1, "{}", rig.log());
        assert!(
            rig.marker().exists(),
            "the yield is recorded: {}",
            rig.log()
        );
        assert_eq!(
            rig.log().matches("waiting up to 6s").count(),
            waits + 1,
            "{}",
            rig.log()
        );
        let log = rig.log();
        let last: Vec<&str> = log.lines().rev().take(2).collect();
        assert!(last[0].contains("verdict=tiebreak_yield exit=1"), "{log}");
        assert!(last[1].contains("freeze mode"), "{log}");
        // The run took the wait and the defusal (over 15 s); the marker is
        // dated from its start, where the freeze budget must count from.
        let age = std::fs::metadata(rig.marker())
            .unwrap()
            .modified()
            .unwrap()
            .elapsed()
            .unwrap();
        assert!(
            age >= std::time::Duration::from_secs(15),
            "marker dated {age:?} ago: {}",
            rig.log()
        );
        drop(opener.join().unwrap());
        // A peer whose daemon is silent too (dead or still cut off) costs no wait.
        let _ = std::fs::remove_file(rig.marker());
        rig.set("susp", "fencing");
        std::fs::write(
            rig.root.join("etc/twinstor.toml"),
            "peer_address = \"127.0.0.9\"\ndrbd_port = 1\n",
        )
        .unwrap();
        let before = rig.log().matches("waiting up to").count();
        assert_eq!(rig.run(60), 4, "{}", rig.log());
        assert_eq!(
            rig.log().matches("waiting up to").count(),
            before,
            "{}",
            rig.log()
        );
    }

    /// A rig whose DRBD (events2) names the peer `twinstor-2` at `ip`,
    /// StandAlone, with the toml pointing at `ip` and `drbd_port`.
    fn lossy_rig(tag: &str, ip: &str, drbd_port: u16) -> FenceRig {
        let rig = FenceRig::new(tag);
        std::fs::write(
            rig.root.join("etc/twinstor.toml"),
            format!("peer_address = \"{ip}\"\ndrbd_port = {drbd_port}\n"),
        )
        .unwrap();
        std::fs::write(rig.root.join("bin/drbdsetup"), format!("#!/bin/sh\nif [ \"$1\" = get-gi ]; then cat {st}/gi 2>/dev/null; exit 0; fi\necho 'exists connection name:twinstor-data peer-node-id:1 conn-name:twinstor-2 connection:StandAlone'\necho 'exists path name:twinstor-data peer-node-id:1 conn-name:twinstor-2 local:ipv4:127.0.0.1:7789 peer:ipv4:{ip}:7789 established:no'\n", st = rig.root.join("state").display())).unwrap();
        rig
    }

    fn run_window(rig: &FenceRig, secs: u32) -> i32 {
        rig.command(90)
            .env("TWINSTOR_PEER_SILENT_SECS", secs.to_string())
            .status()
            .unwrap()
            .code()
            .unwrap()
    }

    #[test]
    fn arbitrated_keeper_waits_for_the_fallback_before_outdating_a_live_peer() {
        if !fence_rig_usable() {
            return;
        }
        let listener = bind_or_wait("127.0.0.8", 0);
        let rig = lossy_rig(
            "keeper-retry",
            "127.0.0.8",
            listener.local_addr().unwrap().port(),
        );
        std::fs::write(rig.root.join("etc/direct-peer"), "127.0.0.253\n").unwrap();
        rig.set("hostname", "twinstor-1");
        rig.set("cstate", "Connecting");
        let setup = rig.root.join("bin/drbdsetup");
        let body = std::fs::read_to_string(&setup).unwrap();
        std::fs::write(&setup,body.replacen("#!/bin/sh", "#!/bin/sh\nif [ \"$1\" = show ]; then echo '    connect-int  14; # seconds'; exit; fi",1)).unwrap();
        // Later than the old four-second verdict, within a DRBD retry.
        let mut handler = rig.command(5).spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_secs(6));
        // The fallback reconnect replayed the pending writes (no resync).
        rig.set("dmesg", &reconnect_kmsg("no-sync"));
        rig.set("cstate", "Connected");
        assert_eq!(handler.wait().unwrap().code(), Some(1), "{}", rig.log());
        assert!(
            rig.log().contains("flap_defused_connected"),
            "{}",
            rig.log()
        );
        assert!(rig.log().contains("waiting up to 33s"), "{}", rig.log());
        // DRBD lifted its own fencing suspend on the reconnect, and the
        // keeper holds no user suspend: nothing for the run to lift.
        assert!(
            !drbdadm_calls(&rig).contains("resume-io"),
            "{}",
            drbdadm_calls(&rig)
        );
        assert!(!rig.marker().exists());
    }

    /// The kernel log of a link loss followed by a reconnect whose handshake
    /// chose `strategy` (`uuid_compare()=<strategy>`).
    fn reconnect_kmsg(strategy: &str) -> String {
        format!(
            "[100.000001] drbd twinstor-data twinstor-2: conn( Connected -> NetworkFailure ) peer( Primary -> Unknown )\n\
             [110.000001] drbd twinstor-data twinstor-2: conn( Connecting -> Connected ) peer( Unknown -> Primary )\n\
             [110.000002] drbd twinstor-data/0 drbd0 twinstor-2: uuid_compare()={strategy} by rule=bitmap-peer\n"
        )
    }

    /// The loss that started a run, logged before the run's own marks.
    const RECONNECT_DROP: &str = "[100.000001] drbd twinstor-data twinstor-2: conn( Connected -> NetworkFailure ) peer( Primary -> Unknown )\n";

    /// The reconnect of `reconnect_kmsg` without its loss: what the kernel
    /// logs after a run started (and after its marks).
    fn reconnect_after(strategy: &str) -> String {
        reconnect_kmsg(strategy)
            .lines()
            .skip(1)
            .map(|l| format!("{}\n", l.trim_start()))
            .collect()
    }

    #[test]
    fn fence_peer_arbitrated_non_keeper_holds_its_io_from_the_start() {
        // A write held on the non-keeper across a replication loss must not
        // complete without an explicit lift: DRBD's fencing suspend alone
        // lets it complete, from the local result, once this copy reconnects
        // as the sync target. The non-keeper takes a user suspend at once.
        if !fence_rig_usable() {
            return;
        }
        let rig = lossy_rig("arbhold", "127.0.0.2", 1);
        std::fs::write(rig.root.join("etc/direct-peer"), "127.0.0.253\n").unwrap();
        rig.set("hostname", "twinstor-3");
        // The peer is gone: this copy continues, the hold is lifted for the
        // survive verdict.
        assert_eq!(run_window(&rig, 1), 4, "{}", rig.log());
        let calls = drbdadm_calls(&rig);
        let susp = calls.find("suspend-io").expect("held at entry");
        let resume = calls.find("resume-io").expect("lifted for the survive");
        assert!(susp < resume, "{calls}");
        assert!(rig.log().contains("not the keeper"), "{}", rig.log());
        assert!(!rig.root.join("run/fence-entry-freeze").exists());
        // Isolated (gateway down): the hold stays as the yield's suspend.
        std::fs::remove_file(rig.root.join("state/drbdadm.calls")).unwrap();
        rig.set("susp", "fencing");
        rig.set("ping_rc", "1");
        assert_eq!(run_window(&rig, 1), 1, "{}", rig.log());
        assert!(rig.marker().exists(), "{}", rig.log());
        assert!(!drbdadm_calls(&rig).contains("resume-io"));
        assert!(
            std::fs::read_to_string(rig.root.join("state/susp"))
                .unwrap()
                .contains("user")
        );
        // The keeper takes no hold.
        let _ = std::fs::remove_file(rig.marker());
        std::fs::remove_file(rig.root.join("state/drbdadm.calls")).unwrap();
        rig.set("susp", "fencing");
        rig.set("ping_rc", "0");
        rig.set("hostname", "twinstor-1");
        assert_eq!(run_window(&rig, 1), 4, "{}", rig.log());
        assert!(
            !drbdadm_calls(&rig).contains("suspend-io"),
            "{}",
            drbdadm_calls(&rig)
        );
        // A peer name that cannot be read: held (the safe side).
        let rig = FenceRig::new("arbholdnoname");
        std::fs::write(rig.root.join("etc/direct-peer"), "127.0.0.253\n").unwrap();
        assert_eq!(run_window(&rig, 1), 4, "{}", rig.log());
        assert!(drbdadm_calls(&rig).contains("suspend-io"));
        assert!(rig.log().contains("vs unreadable"), "{}", rig.log());
        // Fate-shared without freeze mode: no hold.
        let rig = lossy_rig("arbholdfs", "127.0.0.2", 1);
        rig.set("hostname", "twinstor-3");
        assert_eq!(run_window(&rig, 1), 4, "{}", rig.log());
        assert!(
            !drbdadm_calls(&rig).contains("suspend-io"),
            "{}",
            drbdadm_calls(&rig)
        );
    }

    #[test]
    fn fence_peer_arbitrated_lift_while_connected_needs_a_replayed_reconnect() {
        // Connected again when the run gives a survive verdict: the freeze is
        // lifted only when the handshake of this connection was a no-sync
        // one (DRBD resent the held writes). After a handshake that made this
        // copy the sync target, a lift completes them from the local result.
        if !fence_rig_usable() {
            return;
        }
        let rig = lossy_rig("arbreplay", "127.0.0.2", 1);
        std::fs::write(rig.root.join("etc/direct-peer"), "127.0.0.253\n").unwrap();
        rig.set("hostname", "twinstor-3");
        rig.set("cstate", "Connected");
        let susp_user = || {
            std::fs::read_to_string(rig.root.join("state/susp"))
                .unwrap()
                .contains("user")
        };
        // The kernel log after this run's hold mark (the shim prints the
        // run's own kernel log lines before `dmesg_after`).
        // The loss that started the run comes before the run's marks; what
        // came after them is the reconnect. A loss after this run's start
        // mark is a newer disconnect, which no lift of this run may follow.
        let reset = |before: &str, after: &str| {
            let _ = std::fs::remove_file(rig.root.join("state/drbdadm.calls"));
            rig.set("susp", "fencing");
            rig.set("dmesg", before);
            rig.set("dmesg_after", after);
        };
        // A resync handshake: held, exit 1, no lift, no yield marker.
        reset(RECONNECT_DROP, &reconnect_after("target-use-bitmap"));
        assert_eq!(run_window(&rig, 1), 1, "{}", rig.log());
        assert!(
            rig.log().contains("verdict=survive_unproven exit=1"),
            "{}",
            rig.log()
        );
        assert!(
            rig.log().contains("(handshake target-use-bitmap)"),
            "{}",
            rig.log()
        );
        assert!(!drbdadm_calls(&rig).contains("resume-io"));
        assert!(susp_user());
        assert!(rig.root.join("run/fence-entry-freeze").exists());
        assert!(!rig.marker().exists());
        // The hold this run took is marked in the kernel log, once.
        let kmsg = std::fs::read_to_string(rig.root.join("state/kmsg")).unwrap();
        assert_eq!(
            kmsg.matches("twinstor-fence-peer hold twinstor-data ")
                .count(),
            1,
            "{kmsg}"
        );
        // A no-sync handshake from before the last loss proves nothing.
        reset(
            "[90.000001] drbd twinstor-data/0 drbd0 twinstor-2: uuid_compare()=no-sync by rule=reconnected\n\
             [100.000001] drbd twinstor-data twinstor-2: conn( Connected -> NetworkFailure ) peer( Primary -> Unknown )\n",
            "",
        );
        assert_eq!(run_window(&rig, 1), 1, "{}", rig.log());
        assert!(!drbdadm_calls(&rig).contains("resume-io"));
        assert!(rig.log().contains("no handshake in the kernel log"));
        // No kernel log at all: no proof.
        reset("", "");
        assert_eq!(run_window(&rig, 1), 1, "{}", rig.log());
        assert!(!drbdadm_calls(&rig).contains("resume-io"));
        // A no-sync reconnect: DRBD resent the held writes, lifted here.
        reset(RECONNECT_DROP, &reconnect_after("no-sync"));
        assert_eq!(run_window(&rig, 1), 1, "{}", rig.log());
        assert!(
            rig.log().contains("verdict=survive_connected exit=1"),
            "{}",
            rig.log()
        );
        assert!(drbdadm_calls(&rig).contains("resume-io"));
        assert!(!susp_user());
        assert!(!rig.root.join("run/fence-entry-freeze").exists());
        // The keeper's lift goes through the same proof: after a resync
        // handshake it takes the user suspend itself and holds.
        rig.set("hostname", "twinstor-1");
        reset(RECONNECT_DROP, &reconnect_after("source-use-bitmap"));
        // No earlier run in the flap window, so no entry freeze of its own:
        // the hold is taken by the refusal.
        let _ = std::fs::remove_file(rig.root.join("run/fence-peer.newest"));
        assert_eq!(run_window(&rig, 1), 1, "{}", rig.log());
        assert!(
            rig.log().contains("user suspend taken now"),
            "{}",
            rig.log()
        );
        assert!(!drbdadm_calls(&rig).contains("resume-io"));
        assert!(susp_user());
        // Fate-shared without freeze mode: unchanged, the survive verdict
        // lifts a user suspend while Connected whatever the handshake (DRBD
        // lifts its own fencing suspend on the reconnect).
        std::fs::remove_file(rig.root.join("etc/direct-peer")).unwrap();
        rig.set("hostname", "twinstor-3");
        reset(RECONNECT_DROP, &reconnect_after("target-use-bitmap"));
        rig.set("susp", "user,fencing");
        assert_eq!(run_window(&rig, 1), 4, "{}", rig.log());
        assert!(drbdadm_calls(&rig).contains("resume-io"));
        assert!(!rig.log().lines().last().unwrap().contains("unproven"));
    }

    #[test]
    fn fence_peer_arbitrated_proof_covers_every_handshake_since_the_hold() {
        // While this host holds a user suspend, the proof covers every
        // handshake since the hold began, not only since the last loss: a
        // reconnect that made this copy the target (the held writes lost
        // their network leg), a brief second loss and a no-sync reconnect
        // must not read as a replay.
        if !fence_rig_usable() {
            return;
        }
        let rig = lossy_rig("arbholdwin", "127.0.0.2", 1);
        std::fs::write(
            rig.root.join("etc/direct-peer"),
            "127.0.0.253
",
        )
        .unwrap();
        rig.set("hostname", "twinstor-3");
        rig.set("cstate", "Connected");
        let hold = "[95.000001] twinstor-fence-peer hold twinstor-data 4242 95000001000\n";
        let run = |dmesg: &str| {
            let _ = std::fs::remove_file(rig.root.join("state/drbdadm.calls"));
            // The hold was taken by an earlier run and is still in place.
            rig.set("susp", "user,fencing");
            rig.set("dmesg", dmesg);
            let code = run_window(&rig, 1);
            let kmsg = std::fs::read_to_string(rig.root.join("state/kmsg")).unwrap();
            assert!(
                !kmsg.contains("twinstor-fence-peer hold"),
                "a hold in place is not marked again: {kmsg}"
            );
            code
        };
        // Loss, target reconnect, second loss, no-sync reconnect: refused.
        let two = format!(
            "{hold}{}{}",
            reconnect_kmsg("target-use-bitmap"),
            reconnect_kmsg("no-sync")
        );
        assert_eq!(run(&two), 1, "{}", rig.log());
        assert!(
            rig.log().contains("(handshake target-use-bitmap)"),
            "{}",
            rig.log()
        );
        assert!(!drbdadm_calls(&rig).contains("resume-io"));
        // No hold mark in the kernel log while user-suspended: refused.
        assert_eq!(run(&reconnect_kmsg("no-sync")), 1, "{}", rig.log());
        assert!(
            rig.log().contains("no hold mark in the kernel log"),
            "{}",
            rig.log()
        );
        assert!(!drbdadm_calls(&rig).contains("resume-io"));
        // The hold mark, then a single no-sync reconnect: lifted.
        let one = format!("{hold}{}", reconnect_kmsg("no-sync"));
        assert_eq!(run(&one), 1, "{}", rig.log());
        assert!(
            rig.log().contains("verdict=survive_connected exit=1"),
            "{}",
            rig.log()
        );
        assert!(drbdadm_calls(&rig).contains("resume-io"));
        // The keeper without a user suspend: the window is the last loss, as
        // before (an older target handshake does not count).
        rig.set("hostname", "twinstor-1");
        let _ = std::fs::remove_file(rig.root.join("state/drbdadm.calls"));
        let _ = std::fs::remove_file(rig.root.join("run/fence-peer.newest"));
        rig.set("susp", "fencing");
        rig.set("dmesg", &two);
        assert_eq!(run_window(&rig, 1), 1, "{}", rig.log());
        assert!(
            rig.log().contains("verdict=survive_connected exit=1"),
            "{}",
            rig.log()
        );
        // DRBD lifted its own fencing suspend on the reconnect and this
        // keeper holds no user suspend: nothing is left to lift.
        assert!(!drbdadm_calls(&rig).contains("resume-io"));
    }

    #[test]
    fn fence_peer_arbitrated_bounce_releases_the_entry_hold() {
        // An administrative bounce reconnects without a resync and nobody
        // takes over: the non-keeper's entry hold is released at the
        // stand-down instead of waiting for the daemon's lift.
        if !fence_rig_usable() {
            return;
        }
        let beacon = bind_or_wait("127.0.0.11", 7900);
        let server = std::thread::spawn(move || {
            use std::io::Write;
            for mut conn in beacon.incoming().take(4).flatten() {
                let _ = conn.write_all(b"twinstor-2 twinstor1 1 data 0 B\n");
            }
        });
        let rig = lossy_rig("arbbounce", "127.0.0.11", 1);
        std::fs::write(rig.root.join("etc/direct-peer"), "127.0.0.253\n").unwrap();
        rig.set("hostname", "twinstor-3");
        assert_eq!(run_window(&rig, 1), 1, "{}", rig.log());
        assert!(rig.log().contains("bounce_standdown"), "{}", rig.log());
        let calls = drbdadm_calls(&rig);
        let susp = calls.find("suspend-io").expect("held at entry");
        let resume = calls.find("resume-io").expect("released at the bounce");
        assert!(susp < resume, "{calls}");
        assert!(!rig.root.join("run/fence-entry-freeze").exists());
        // The keeper took no hold: nothing to release.
        let _ = std::fs::remove_file(rig.root.join("state/drbdadm.calls"));
        rig.set("susp", "fencing");
        rig.set("hostname", "twinstor-1");
        assert_eq!(run_window(&rig, 1), 1, "{}", rig.log());
        assert!(
            rig.log()
                .lines()
                .last()
                .unwrap()
                .contains("bounce_standdown")
        );
        assert!(
            !drbdadm_calls(&rig).contains("resume-io"),
            "{}",
            drbdadm_calls(&rig)
        );
        // Unblock the beacon thread if it still waits.
        for _ in 0..4 {
            let _ = std::net::TcpStream::connect(("127.0.0.11", 7900));
        }
        let _ = server.join();
    }

    #[test]
    fn fence_peer_non_keeper_rides_out_a_lossy_probe() {
        // Heavy loss on both hosts: the first probe of the live peer's DRBD
        // port is lost. Both runs reading the peer as gone and surviving made
        // two writers. On arbitrated the non-keeper probes for a window and
        // yields to the keeper it then sees; the keeper still decides on one
        // probe; a peer silent for the whole window is gone.
        if !fence_rig_usable() {
            return;
        }
        let drbd_port = bind_or_wait("127.0.0.5", 0).local_addr().unwrap().port();
        let rig = lossy_rig("lossy", "127.0.0.5", drbd_port);
        std::fs::write(rig.root.join("etc/direct-peer"), "127.0.0.253\n").unwrap();
        // Keeper, nothing answers: survives at once, no window.
        rig.set("hostname", "twinstor-1");
        let t0 = std::time::Instant::now();
        assert_eq!(run_window(&rig, 6), 4, "{}", rig.log());
        assert!(!rig.log().contains("probing it"), "{}", rig.log());
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(5),
            "{}",
            rig.log()
        );
        // Non-keeper, nothing answers for the window: the peer is gone.
        rig.set("hostname", "twinstor-3");
        let t0 = std::time::Instant::now();
        assert_eq!(run_window(&rig, 2), 4, "{}", rig.log());
        assert!(rig.log().contains("silent for 2s"), "{}", rig.log());
        assert!(
            t0.elapsed() >= std::time::Duration::from_secs(1),
            "{}",
            rig.log()
        );
        assert!(!rig.marker().exists());
        // Non-keeper, the keeper's DRBD port and portal answer 2 s in (the
        // first probes lost): yield frozen to it.
        let opener = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(2));
            (
                bind_or_wait("127.0.0.5", drbd_port),
                bind_or_wait("127.0.0.5", 3260),
            )
        });
        assert_eq!(run_window(&rig, 8), 1, "{}", rig.log());
        assert!(rig.marker().exists(), "{}", rig.log());
        let log = rig.log();
        assert!(log.contains("answered within the window"), "{log}");
        assert!(
            log.lines()
                .last()
                .unwrap()
                .contains("verdict=tiebreak_yield exit=1"),
            "{log}"
        );
        drop(opener.join().unwrap());
        // Freeze mode (fate-shared, no keeper at the tiebreak) and
        // resource-only: no window, the decision is the 0.7.3 one.
        std::fs::remove_file(rig.root.join("etc/direct-peer")).unwrap();
        let _ = std::fs::remove_file(rig.marker());
        rig.set("susp", "fencing");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        assert_eq!(run_window(&rig, 6), 4, "{}", rig.log());
        assert_eq!(rig.last_freeze(), "1", "{}", rig.log());
        drop(daemon);
        assert_eq!(run_window(&rig, 6), 4, "{}", rig.log());
        let tail: String = rig.log().lines().rev().take(8).collect();
        assert!(!tail.contains("probing it"), "{tail}");
    }

    #[test]
    fn fence_peer_arbitrated_non_keeper_retries_the_portal_proof() {
        // Arbitrated, heavy loss: the non-keeper sees the peer's DRBD port,
        // but its probes of the keeper's portal are lost at first. One pass
        // read the keeper as gray and survived beside it; the retry yields.
        if !fence_rig_usable() {
            return;
        }
        let drbd = bind_or_wait("127.0.0.4", 0);
        let rig = lossy_rig("arbportal", "127.0.0.4", drbd.local_addr().unwrap().port());
        std::fs::write(rig.root.join("etc/direct-peer"), "127.0.0.253\n").unwrap();
        rig.set("hostname", "twinstor-3");
        let opener = std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(6));
            bind_or_wait("127.0.0.4", 3260)
        });
        assert_eq!(run_window(&rig, 8), 1, "{}", rig.log());
        assert!(
            rig.log()
                .lines()
                .last()
                .unwrap()
                .contains("verdict=tiebreak_yield exit=1"),
            "{}",
            rig.log()
        );
        let portal = opener.join().unwrap();
        // A portal that never answers in the window: gray peer, survive.
        drop(portal);
        let _ = std::fs::remove_file(rig.marker());
        rig.set("susp", "fencing");
        assert_eq!(run_window(&rig, 2), 4, "{}", rig.log());
        assert!(rig.log().contains("probed for 2s"), "{}", rig.log());
        drop(drbd);
    }

    #[test]
    fn fence_peer_arbitrated_non_keeper_reads_a_serving_portal_as_alive() {
        // After a lossy disconnect the keeper's DRBD can stay in teardown for
        // half a minute, its port closed, while it already serves. The
        // non-keeper must not read that as a dead peer and survive beside it:
        // the keeper's portal answers, so it goes to the tiebreak and yields.
        if !fence_rig_usable() {
            return;
        }
        let rig = lossy_rig("arbportalgate", "127.0.0.3", 1);
        std::fs::write(rig.root.join("etc/direct-peer"), "127.0.0.253\n").unwrap();
        rig.set("hostname", "twinstor-3");
        let portal = bind_or_wait("127.0.0.3", 3260);
        assert_eq!(run_window(&rig, 6), 1, "{}", rig.log());
        let log = rig.log();
        assert!(
            log.contains("iSCSI portal answered within the window"),
            "{log}"
        );
        assert!(
            log.lines()
                .last()
                .unwrap()
                .contains("verdict=tiebreak_yield exit=1"),
            "{log}"
        );
        // Target down too (a peer that serves nobody): gone, survive.
        drop(portal);
        let _ = std::fs::remove_file(rig.marker());
        rig.set("susp", "fencing");
        assert_eq!(run_window(&rig, 2), 4, "{}", rig.log());
        assert!(rig.log().contains("silent for 2s"), "{}", rig.log());
    }

    #[test]
    fn fence_peer_keeps_a_yield_in_force() {
        // An earlier run yielded (suspend-io and marker); the next run finds
        // the gateway reachable and the peer's listener closed
        // (it is StandAlone). Deciding afresh would resume I/O beside the
        // serving peer; the yield must hold.
        if !fence_rig_usable() {
            return;
        }
        let rig = FenceRig::new("inherit");
        std::fs::write(rig.marker(), "earlier").unwrap();
        rig.set("susp", "user,fencing");
        assert_eq!(rig.run(5), 1, "{}", rig.log());
        assert!(rig.log().contains("still in force"), "{}", rig.log());
        // A marker whose suspend was lifted is history, not a verdict.
        rig.set("susp", "no");
        assert_eq!(rig.run(5), 4, "{}", rig.log());
        // Promote-time runs keep their own guard.
        rig.set("susp", "user");
        rig.set("role", "Secondary");
        assert_eq!(rig.run(5), 4, "{}", rig.log());
    }

    #[test]
    fn fence_peer_keeps_a_yield_when_its_state_cannot_be_read() {
        // Deciding afresh on an unreadable state could resume this node's I/O
        // beside the serving peer: with a marker present, keep the yield.
        if !fence_rig_usable() {
            return;
        }
        let rig = FenceRig::new("failclosed");
        std::fs::write(rig.marker(), "earlier").unwrap();
        rig.set("status_fails", "1");
        assert_eq!(rig.run(5), 1, "{}", rig.log());
        assert!(
            rig.log().contains("cannot be read -> keep the yield"),
            "{}",
            rig.log()
        );
        std::fs::remove_file(rig.root.join("state/status_fails")).unwrap();
        rig.set("susp", "no");
        rig.set("role_fails", "1");
        assert_eq!(rig.run(5), 1, "{}", rig.log());
        // Without a marker an unreadable state changes nothing.
        std::fs::remove_file(rig.marker()).unwrap();
        assert_eq!(rig.run(5), 4, "{}", rig.log());
    }

    #[test]
    fn fence_peer_second_run_waits_for_the_first_and_inherits_its_yield() {
        if !fence_rig_usable() {
            return;
        }
        let rig = FenceRig::new("serial");
        // Stand-in for the first run: holds the handler's lock while it
        // decides, then yields the way the handler does.
        let st = rig.root.join("state");
        let mut first = std::process::Command::new("flock")
            .arg(rig.lock())
            .args([
                "sh",
                "-c",
                &format!(
                    "touch {ready}; sleep 2; echo user > {susp}; date > {marker}",
                    ready = st.join("first-holds").display(),
                    susp = st.join("susp").display(),
                    marker = rig.marker().display(),
                ),
            ])
            .spawn()
            .unwrap();
        while !st.join("first-holds").exists() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let code = rig.run(20);
        first.wait().unwrap();
        assert_eq!(code, 1, "{}", rig.log());
        assert!(rig.log().contains("waiting for it"), "{}", rig.log());
        assert!(rig.log().contains("still in force"), "{}", rig.log());
    }

    /// Freeze mode with DRBD's fencing suspend gone (`susp` empty), as DRBD
    /// leaves it when a connection that came back during a run drops again.
    fn unfrozen_flap_rig(tag: &str) -> (FenceRig, FakeProc) {
        let rig = FenceRig::new(tag);
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("susp", "");
        // A run started moments ago (the flap's first disconnect).
        std::fs::write(rig.root.join("run/fence-peer.newest"), "1").unwrap();
        (rig, daemon)
    }

    fn drbdadm_calls(rig: &FenceRig) -> String {
        std::fs::read_to_string(rig.root.join("state/drbdadm.calls")).unwrap_or_default()
    }

    /// The kernel log of the lab rig's loss: a reconnect, its unfence, our
    /// resume while still connected, the drop, then DRBD's own after-fencing
    /// clear of the new disconnect's freeze, with no fence-peer answer
    /// between the drop and it.
    const STALE_CLEAR_DMESG: &str = "\
[ 5000.100000] drbd twinstor-data xcp-ng-demo-2: conn( Connecting -> Connected ) peer( Unknown -> Primary ) [connected]\n\
[ 5000.400000] drbd twinstor-data: susp-io( fencing -> no ) [resume-io]\n\
[ 5000.400100] drbd twinstor-data xcp-ng-demo-2: conn( Connected -> NetworkFailure ) peer( Primary -> Unknown )\n\
[ 5000.400200] drbd twinstor-data: susp-io( fencing -> no ) [after-fencing]\n\
[ 5000.400300] drbd twinstor-data xcp-ng-demo-2: helper command: /sbin/drbdadm unfence-peer\n";

    fn acked_rig(tag: &str, dmesg: &str, gi: &str) -> (FenceRig, FakeProc) {
        let (rig, daemon) = unfrozen_flap_rig(tag);
        // No gateway: the run yields, so no survive lift (and its generation
        // guard) mixes into what detection itself did.
        rig.set("ping_rc", "1");
        rig.set("dmesg", dmesg);
        rig.set("cstate", "Connecting");
        rig.set("gi", gi);
        (rig, daemon)
    }

    const GI_NO_NEW_GEN: &str = "5F12914C7723CBA1:0000000000000000:C02ABC42EBB4E4C4:0AC12B31A9D35152:1:1:0:0:0:0:0:0:0:1:0:1\n";

    /// DRBD cleared the freeze of this very disconnect: the copy is frozen and
    /// recorded durably, and no new data generation is started (on a test
    /// pool one made the peer refuse the handshake and fork; without it the
    /// next handshake is the old no-sync, which the repair command fixes).
    #[test]
    fn fence_peer_records_a_copy_drbd_unfroze_without_a_new_generation() {
        if !fence_rig_usable() {
            return;
        }
        let (rig, _daemon) = acked_rig("ackedwin", STALE_CLEAR_DMESG, GI_NO_NEW_GEN);
        let _ = rig.run(5);
        let calls = drbdadm_calls(&rig);
        assert!(calls.contains("suspend-io"), "frozen: {calls}");
        assert!(!calls.contains("new-current-uuid"), "{calls}");
        assert!(!calls.contains("get-gi"), "read with drbdsetup: {calls}");
        let setup_calls =
            std::fs::read_to_string(rig.root.join("state/drbdsetup.calls")).unwrap_or_default();
        assert!(
            setup_calls.contains("get-gi twinstor-data 1 0"),
            "{setup_calls}"
        );
        let rec = std::fs::read_to_string(rig.root.join("varlib/acked-while-disconnected"))
            .expect("recorded");
        assert!(rec.contains("old_current=5F12914C7723CBA1"), "{rec}");
        assert!(!rec.contains("new_current="), "{rec}");
        assert!(!rec.contains("verify=1"), "{rec}");
        assert!(rig.log().contains("verify-and-repair"), "{}", rig.log());
        assert!(
            std::fs::read_to_string(rig.root.join("state/kmsg"))
                .unwrap_or_default()
                .contains("twinstor-fence-peer acked twinstor-data"),
            "the scan's mark"
        );
    }

    /// A generation already started toward the peer carries the writes (the
    /// next handshake is no no-sync): frozen, marked, but no record, and no
    /// second generation.
    #[test]
    fn fence_peer_does_not_record_a_window_a_generation_carries() {
        if !fence_rig_usable() {
            return;
        }
        let gi = "1111222233334444:5F12914C7723CBA1:C02ABC42EBB4E4C4:0AC12B31A9D35152:1:1:0:0:0:0:0:0:0:1:0:1\n";
        let (rig, _daemon) = acked_rig("ackedgen", STALE_CLEAR_DMESG, gi);
        let _ = rig.run(5);
        assert!(!drbdadm_calls(&rig).contains("new-current-uuid"));
        assert!(drbdadm_calls(&rig).contains("suspend-io"));
        assert!(!rig.root.join("varlib/acked-while-disconnected").exists());
        assert!(rig.log().contains("no record"), "{}", rig.log());
    }

    /// The generation cannot be read: the window is recorded anyway (the
    /// record is advisory, and a missing one would hide the interval).
    #[test]
    fn fence_peer_records_a_window_when_the_generation_cannot_be_read() {
        if !fence_rig_usable() {
            return;
        }
        let (rig, _daemon) = acked_rig("ackedunread", STALE_CLEAR_DMESG, GI_NO_NEW_GEN);
        rig.set("getgi_fails", "");
        let _ = rig.run(5);
        let rec = std::fs::read_to_string(rig.root.join("varlib/acked-while-disconnected"))
            .expect("recorded");
        assert!(rec.contains("old_current=unknown"), "{rec}");
        assert!(!drbdadm_calls(&rig).contains("new-current-uuid"));
    }

    /// DRBD's stale clear while a user suspend holds the I/O ("susp-io(
    /// user,fencing -> user ) [after-fencing]"): nothing was acknowledged, so
    /// no record, but the run says the pending generation is gone.
    #[test]
    fn fence_peer_notes_a_stale_clear_under_a_hold_without_a_record() {
        if !fence_rig_usable() {
            return;
        }
        let dmesg = "\
[ 5000.100000] drbd twinstor-data xcp-ng-demo-2: conn( Connecting -> Connected ) peer( Unknown -> Primary ) [connected]\n\
[ 5000.400100] drbd twinstor-data xcp-ng-demo-2: conn( Connected -> NetworkFailure ) peer( Primary -> Unknown )\n\
[ 5000.400200] drbd twinstor-data: susp-io( user,fencing -> user ) [after-fencing]\n";
        let (rig, _daemon) = acked_rig("ackeduser", dmesg, GI_NO_NEW_GEN);
        rig.set("susp", "user");
        rig.set("ping_rc", "1");
        let _ = rig.run(5);
        assert!(!rig.root.join("varlib/acked-while-disconnected").exists());
        assert!(
            rig.log()
                .contains("pending new data generation was cleared too"),
            "{}",
            rig.log()
        );
        assert!(!drbdadm_calls(&rig).contains("new-current-uuid"));
    }

    /// A lift that belongs is not a window: a survive answer (fence-peer exit
    /// code 4) before the after-fencing line, or no drop at all.
    #[test]
    fn fence_peer_does_not_record_a_lift_that_belongs() {
        if !fence_rig_usable() {
            return;
        }
        let survive = "\
[ 5000.100000] drbd twinstor-data xcp-ng-demo-2: conn( Connected -> NetworkFailure ) peer( Primary -> Unknown )\n\
[ 5007.000000] drbd twinstor-data xcp-ng-demo-2: helper command: /sbin/drbdadm fence-peer exit code 4 (0x400)\n\
[ 5007.000100] drbd twinstor-data: susp-io( fencing -> no ) [after-fencing]\n";
        for (tag, dmesg) in [("ackedsurv", survive), ("ackednone", "")] {
            let (rig, _daemon) = acked_rig(tag, dmesg, GI_NO_NEW_GEN);
            let _ = rig.run(5);
            assert!(
                !rig.root.join("varlib/acked-while-disconnected").exists(),
                "{tag}: {}",
                rig.log()
            );
            assert!(!drbdadm_calls(&rig).contains("new-current-uuid"), "{tag}");
        }
        // A promote-time run (Secondary) never records.
        let (rig, _daemon) = acked_rig("ackedsec", STALE_CLEAR_DMESG, GI_NO_NEW_GEN);
        rig.set("role", "Secondary");
        let _ = rig.run(5);
        assert!(!rig.root.join("varlib/acked-while-disconnected").exists());
    }

    /// The reconnect lift waits for DRBD's own after-fencing (only the user
    /// suspend left): while the fencing suspend stands on a Connected pair,
    /// nothing is lifted; once it is gone, the lift follows the hold-down.
    #[test]
    fn fence_peer_lifts_on_a_settled_link_only() {
        if !fence_rig_usable() {
            return;
        }
        let rig = FenceRig::new("settledno");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("cstate", "Connected");
        rig.set("susp", "user,fencing");
        rig.set("keep_fencing", "");
        let _ = rig.run(5);
        assert!(
            !drbdadm_calls(&rig).contains("resume-io"),
            "{}",
            drbdadm_calls(&rig)
        );
        assert!(rig.log().contains("not settled"), "{}", rig.log());
        let rig = FenceRig::new("settledyes");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("cstate", "Connected");
        rig.set("susp", "user,fencing");
        let _ = rig.run(5);
        assert_eq!(
            drbdadm_calls(&rig).matches("resume-io").count(),
            1,
            "one lift per run: {}\n{}",
            drbdadm_calls(&rig),
            rig.log()
        );
        assert!(
            drbdadm_calls(&rig).contains("resume-io"),
            "{}",
            drbdadm_calls(&rig)
        );
        assert!(!rig.root.join("varlib/acked-while-disconnected").exists());
    }

    /// A lift whose resume lands just after a drop: found by the check after
    /// the resume, the copy is frozen again and recorded.
    #[test]
    fn fence_peer_records_a_lift_that_landed_after_a_drop() {
        if !fence_rig_usable() {
            return;
        }
        let rig = FenceRig::new("liftraced");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("cstate", "Connected");
        rig.set("susp", "user,fencing");
        rig.set("drop_on_resume", "");
        rig.set("gi", GI_NO_NEW_GEN);
        let _ = rig.run(5);
        let calls = drbdadm_calls(&rig);
        let resume = calls.find("resume-io").expect("lifted");
        let refreeze = calls[resume..].find("suspend-io").expect("frozen again");
        assert!(refreeze > 0, "{calls}");
        let rec = std::fs::read_to_string(rig.root.join("varlib/acked-while-disconnected"))
            .expect("recorded");
        assert!(
            rec.contains("a lift on a settled link landed after a drop"),
            "{rec}"
        );
        assert!(!rec.contains("new_current="), "{rec}");
        assert!(!drbdadm_calls(&rig).contains("new-current-uuid"));
        // When the lift's resume-io started a generation (DRBD's pending one
        // was intact), the next handshake carries the writes: no record.
        let rig = FenceRig::new("liftracedgen");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("cstate", "Connected");
        rig.set("susp", "user,fencing");
        rig.set("drop_on_resume", "");
        rig.set(
            "gi",
            "1111222233334444:5F12914C7723CBA1:C02ABC42EBB4E4C4:0AC12B31A9D35152:1:1:0:0:0:0:0:0:0:1:0:1\n",
        );
        let _ = rig.run(5);
        assert!(drbdadm_calls(&rig).contains("resume-io"));
        assert!(!rig.root.join("varlib/acked-while-disconnected").exists());
    }

    #[test]
    fn fence_peer_refreezes_an_unfrozen_flap_and_lifts_it_to_survive() {
        if !fence_rig_usable() {
            return;
        }
        let (rig, _daemon) = unfrozen_flap_rig("flapsurvive");
        assert_eq!(rig.run(5), 4, "{}", rig.log());
        let calls = drbdadm_calls(&rig);
        let susp = calls.find("suspend-io").expect("frozen at entry");
        let resume = calls.find("resume-io").expect("lifted for the survive");
        assert!(susp < resume, "{calls}");
        assert!(
            rig.log().contains("frozen now, before deciding"),
            "{}",
            rig.log()
        );
        assert!(!rig.root.join("run/fence-entry-freeze").exists());
    }

    /// The generation guard. A lift while disconnected (the survivor's lift
    /// of an entry freeze) starts a new data generation first when none was
    /// started for this disconnect (bitmap generation 0, read with drbdsetup),
    /// never a second one, none when the generation cannot be read or the
    /// copy is not UpToDate, and the lift happens in every case. A plain
    /// exit 4 starts none: DRBD lifts its own fencing freeze there and starts
    /// the generation itself.
    #[test]
    fn fence_peer_starts_a_generation_before_a_disconnected_lift_only_when_none_exists() {
        if !fence_rig_usable() {
            return;
        }
        let run = |rig: &FenceRig| {
            rig.command(5)
                .env("TWINSTOR_PEER_SILENT_SECS", "1")
                .status()
                .unwrap()
                .code()
                .unwrap()
        };
        let (rig, _daemon) = unfrozen_flap_rig("guardzero");
        rig.set("gi", GI_NO_NEW_GEN);
        assert_eq!(run(&rig), 4, "{}", rig.log());
        let calls = drbdadm_calls(&rig);
        let ncu = calls.find("new-current-uuid").expect("new generation");
        let resume = calls.find("resume-io").expect("lifted");
        assert!(ncu < resume, "{calls}");
        assert_eq!(calls.matches("new-current-uuid").count(), 1, "{calls}");
        assert!(!calls.contains("get-gi"), "never drbdadm get-gi: {calls}");
        assert!(
            rig.log()
                .contains("new data generation started before the lift"),
            "{}",
            rig.log()
        );
        let with_gen = "1111222233334444:5F12914C7723CBA1:C02ABC42EBB4E4C4:0AC12B31A9D35152:1:1:0:0:0:0:0:0:0:1:0:1\n";
        for (tag, gi, extra) in [
            ("guardgen", with_gen, None),
            ("guardunread", GI_NO_NEW_GEN, Some(("getgi_fails", ""))),
            (
                "guardnotutd",
                GI_NO_NEW_GEN,
                Some(("dstate", "Consistent/DUnknown")),
            ),
        ] {
            let (rig, _daemon) = unfrozen_flap_rig(tag);
            rig.set("gi", gi);
            if let Some((k, v)) = extra {
                rig.set(k, v);
            }
            assert_eq!(run(&rig), 4, "{tag}: {}", rig.log());
            let calls = drbdadm_calls(&rig);
            assert!(!calls.contains("new-current-uuid"), "{tag}: {calls}");
            assert!(
                calls.contains("resume-io"),
                "{tag}: the lift still happens: {calls}"
            );
        }
        // A plain exit 4: only DRBD's fencing freeze, no user suspend.
        let rig = FenceRig::new("guardplain");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("gi", GI_NO_NEW_GEN);
        assert_eq!(run(&rig), 4, "{}", rig.log());
        let calls = drbdadm_calls(&rig);
        assert!(!calls.contains("new-current-uuid"), "{calls}");
        assert!(!calls.contains("resume-io"), "{calls}");
    }

    #[test]
    fn fence_peer_entry_freeze_holds_through_a_yield() {
        if !fence_rig_usable() {
            return;
        }
        let (rig, _daemon) = unfrozen_flap_rig("flapyield");
        rig.set("ping_rc", "1");
        assert_eq!(rig.run(5), 1, "{}", rig.log());
        assert!(
            !drbdadm_calls(&rig).contains("resume-io"),
            "{}",
            drbdadm_calls(&rig)
        );
        assert!(rig.marker().exists());
        assert!(
            std::fs::read_to_string(rig.root.join("state/susp"))
                .unwrap()
                .contains("user")
        );
    }

    #[test]
    fn fence_peer_entry_freeze_reads_an_old_yield_marker_as_stale() {
        if !fence_rig_usable() {
            return;
        }
        let (rig, _daemon) = unfrozen_flap_rig("flapstale");
        std::fs::write(rig.marker(), "2026-01-01 00:00:00").unwrap();
        assert_eq!(rig.run(5), 4, "{}", rig.log());
        assert!(
            rig.log().contains("was not suspended when this run began"),
            "{}",
            rig.log()
        );
    }

    #[test]
    fn fence_peer_first_disconnect_is_not_frozen_by_the_handler() {
        // No run in flight or recent, or not freeze mode: the handler never
        // adds a suspend of its own before deciding (DRBD's freeze, or
        // resource-only fencing, governs as before).
        if !fence_rig_usable() {
            return;
        }
        let (rig, _daemon) = unfrozen_flap_rig("flapfirst");
        let _ = std::fs::remove_file(rig.root.join("run/fence-peer.newest"));
        assert_eq!(rig.run(5), 4, "{}", rig.log());
        assert!(
            !drbdadm_calls(&rig).contains("suspend-io"),
            "{}",
            drbdadm_calls(&rig)
        );
        let rig = FenceRig::new("flapnofreeze");
        rig.set("susp", "");
        std::fs::write(rig.root.join("run/fence-peer.newest"), "1").unwrap();
        assert_eq!(rig.run(5), 4, "{}", rig.log());
        assert!(
            !drbdadm_calls(&rig).contains("suspend-io"),
            "{}",
            drbdadm_calls(&rig)
        );
    }

    #[test]
    fn fence_peer_survive_is_stale_after_a_newer_disconnect() {
        if !fence_rig_usable() {
            return;
        }
        // Log order, not timestamps: a printk clock ahead of /proc/uptime
        // stamps the triggering disconnect later than the run's start.
        let line = "[99999999.000001] drbd twinstor-data twinstor-1: conn( Connected -> NetworkFailure ) peer( Primary -> Unknown )\n";
        let rig = FenceRig::new("stale");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        // The triggering disconnect is logged before the run's marker:
        // survive as before, whatever its timestamp.
        rig.set("dmesg", line);
        assert_eq!(rig.run(5), 4, "{}", rig.log());
        // The connection dropped again after the marker: stay frozen, no
        // yield recorded, the newer run decides.
        let _ = std::fs::remove_file(rig.root.join("state/kmsg"));
        rig.set("dmesg_after", line);
        assert_eq!(rig.run(5), 1, "{}", rig.log());
        assert!(rig.log().contains("verdict is stale"), "{}", rig.log());
        assert!(!rig.marker().exists());
        drop(daemon);
        // Fate-shared without freeze mode (resource-only): unchanged.
        let rig = FenceRig::new("stalenofreeze");
        rig.set("dmesg_after", line);
        assert_eq!(rig.run(5), 4, "{}", rig.log());
    }

    const KEEPER_DROP: &str = "[99999999.000001] drbd twinstor-data twinstor-2: conn( Connected -> NetworkFailure ) peer( Primary -> Unknown )\n";
    const KEEPER_GI: &str =
        "711F99C562B81B53:0000000000000000:264E6B831F610398:0:1:1:1:1:0:0:0:1:0:1:0:1";

    /// The arbitrated keeper (`twinstor-1` against `twinstor-2` at `ip`),
    /// with a readable generation.
    fn keeper_rig(tag: &str, ip: &str) -> FenceRig {
        let rig = lossy_rig(tag, ip, 1);
        std::fs::write(rig.root.join("etc/direct-peer"), "127.0.0.253\n").unwrap();
        rig.set("hostname", "twinstor-1");
        rig.set("gi", KEEPER_GI);
        rig
    }

    /// Date the keeper's freeze episode `age` seconds back (last run now).
    fn keeper_episode_aged(rig: &FenceRig, age: u64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        std::fs::write(
            rig.root.join("run/fence-keeper-episode"),
            format!("{}\n", now - age),
        )
        .unwrap();
    }

    fn keeper_run(rig: &FenceRig, susp: &str) -> i32 {
        let _ = std::fs::remove_file(rig.root.join("state/drbdadm.calls"));
        rig.set("susp", susp);
        run_window(rig, 1)
    }

    #[test]
    fn fence_peer_arbitrated_keeper_bound_is_time_based() {
        // Every keeper run found a newer disconnect and stood aside, run
        // after run, until the HA watchdog rebooted both hosts. A stale
        // keeper run lifts its own freeze once the episode is 40 s old,
        // however many runs stood aside or lifted while Connected before.
        if !fence_rig_usable() {
            return;
        }
        let rig = keeper_rig("arbbound", "127.0.0.2");
        let episode = rig.root.join("run/fence-keeper-episode");
        let decided = rig.root.join("run/fence-keeper-decided");
        // The first run opens the episode; stale and young: stands aside.
        rig.set("dmesg_after", KEEPER_DROP);
        assert_eq!(keeper_run(&rig, "fencing"), 1, "{}", rig.log());
        assert!(rig.log().contains("verdict=superseded_survive exit=1"));
        assert!(episode.exists());
        assert!(!decided.exists());
        assert!(!drbdadm_calls(&rig).contains("resume-io"));
        // A run lifted while Connected again (a replayed reconnect) leaves
        // the episode open.
        rig.set("cstate", "Connected");
        rig.set("dmesg", RECONNECT_DROP);
        rig.set("dmesg_after", &reconnect_after("no-sync"));
        assert_eq!(keeper_run(&rig, "fencing"), 1, "{}", rig.log());
        assert!(rig.log().contains("verdict=survive_connected exit=1"));
        assert!(episode.exists());
        // Stale and under 40 s old: stands aside.
        rig.set("cstate", "StandAlone");
        rig.set("dmesg_after", KEEPER_DROP);
        keeper_episode_aged(&rig, 30);
        assert_eq!(keeper_run(&rig, "fencing"), 1, "{}", rig.log());
        assert!(
            rig.log()
                .lines()
                .last()
                .unwrap()
                .contains("superseded_survive")
        );
        // Stale at 40 s or more: the bound lifts the freeze and decides.
        keeper_episode_aged(&rig, 50);
        assert_eq!(keeper_run(&rig, "fencing"), 4, "{}", rig.log());
        assert!(
            rig.log()
                .contains("superseded_bound: the connection came back"),
            "{}",
            rig.log()
        );
        assert!(drbdadm_calls(&rig).contains("resume-io"));
        assert!(decided.exists(), "the decision is recorded");
        assert_eq!(
            std::fs::read_to_string(&decided).unwrap().trim(),
            "711F99C562B81B53"
        );
        // Gateway down: the keeper never survives; it yields frozen (for the
        // disconnect it decides: the loss is the one that started it).
        let _ = std::fs::remove_file(&decided);
        keeper_episode_aged(&rig, 50);
        rig.set("ping_rc", "1");
        rig.set("dmesg", KEEPER_DROP);
        let _ = std::fs::remove_file(rig.root.join("state/dmesg_after"));
        assert_eq!(keeper_run(&rig, "fencing"), 1, "{}", rig.log());
        assert!(!rig.log().lines().last().unwrap().contains("superseded"));
        assert!(rig.marker().exists(), "{}", rig.log());
        // The same with a loss after this run's start mark: the yield would
        // decide a disconnect that is no longer the current one.
        let _ = std::fs::remove_file(rig.marker());
        rig.set("dmesg_after", KEEPER_DROP);
        assert_eq!(keeper_run(&rig, "fencing"), 1, "{}", rig.log());
        assert!(
            rig.log()
                .lines()
                .last()
                .unwrap()
                .contains("superseded_yield"),
            "{}",
            rig.log()
        );
        assert!(!rig.marker().exists());
        assert!(!drbdadm_calls(&rig).contains("resume-io"));
        assert!(!decided.exists());
        rig.set("ping_rc", "0");
        let _ = std::fs::remove_file(rig.marker());
        // The non-keeper is never bounded and records nothing.
        let rig = lossy_rig("arbboundnk", "127.0.0.2", 1);
        std::fs::write(rig.root.join("etc/direct-peer"), "127.0.0.253\n").unwrap();
        rig.set("hostname", "twinstor-3");
        rig.set("gi", KEEPER_GI);
        rig.set("dmesg_after", KEEPER_DROP);
        keeper_episode_aged(&rig, 50);
        assert_eq!(keeper_run(&rig, "fencing"), 1, "{}", rig.log());
        assert!(
            rig.log()
                .lines()
                .last()
                .unwrap()
                .contains("superseded_survive")
        );
        assert!(!rig.root.join("run/fence-keeper-decided").exists());
        // Fate-shared freeze mode: unchanged, no record.
        let rig = FenceRig::new("fsbound");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("dmesg_after", KEEPER_DROP);
        for _ in 0..2 {
            assert_eq!(rig.run(5), 1, "{}", rig.log());
            assert!(rig.log().contains("verdict is stale"));
        }
        assert!(!rig.root.join("run/fence-keeper-episode").exists());
        assert!(!rig.log().contains("superseded_bound"));
    }

    #[test]
    fn fence_peer_arbitrated_keeper_decision_sticks_for_the_episode() {
        // After the keeper decided to survive, a later run of the episode
        // took the full path again: a 20 s wait for the lock, a fresh 25 s
        // wait for the fallback, or a freeze of its own on a handshake DRBD
        // refused, until the HA watchdog rebooted the host. The decision now
        // stands: a later keeper run whose gateway answers lifts and exits 4
        // at once, before any freeze of its own and before the lock.
        if !fence_rig_usable() {
            return;
        }
        let rig = keeper_rig("arbsticky", "127.0.0.2");
        let episode = rig.root.join("run/fence-keeper-episode");
        let decided = rig.root.join("run/fence-keeper-decided");
        // An ordinary keeper exit 4 records the decision.
        assert_eq!(keeper_run(&rig, "fencing"), 4, "{}", rig.log());
        assert!(decided.exists());
        // A later run of the episode, while another run holds the lock and
        // with I/O running (DRBD froze nothing for a refused handshake): it
        // decides at once and takes no freeze.
        let st = rig.root.join("state");
        let mut holder = std::process::Command::new("flock")
            .arg(rig.lock())
            .args([
                "sh",
                "-c",
                &format!("touch {}; sleep 8", st.join("held").display()),
            ])
            .spawn()
            .unwrap();
        while !st.join("held").exists() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // The loss that started this run, before its start mark.
        rig.set("dmesg", KEEPER_DROP);
        let t0 = std::time::Instant::now();
        assert_eq!(keeper_run(&rig, "no"), 4, "{}", rig.log());
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(6),
            "{:?}: {}",
            t0.elapsed(),
            rig.log()
        );
        holder.wait().unwrap();
        assert!(
            rig.log().contains("verdict=keeper_sticky exit=4"),
            "{}",
            rig.log()
        );
        let calls = drbdadm_calls(&rig);
        assert!(!calls.contains("suspend-io"), "{calls}");
        assert!(!rig.root.join("run/fence-entry-freeze").exists());
        // Frozen by DRBD: the sticky run lifts it.
        assert_eq!(keeper_run(&rig, "fencing"), 4, "{}", rig.log());
        // The lift is while disconnected and no generation exists toward
        // the peer yet: the guard starts one first, exactly once.
        let calls = drbdadm_calls(&rig);
        let resume = calls.find("resume-io").expect("lifted");
        let ncu = calls.find("new-current-uuid").expect("guard");
        assert!(ncu < resume, "{calls}");
        assert_eq!(calls.matches("new-current-uuid").count(), 1, "{calls}");
        // A loss after this run's start mark: the sticky lift is bound to the
        // disconnect the run decides, so it decides in full instead.
        rig.set("dmesg_after", KEEPER_DROP);
        let _ = keeper_run(&rig, "fencing");
        assert!(
            rig.log()
                .contains("keeper_sticky: a newer disconnect or a newer run since this run began"),
            "{}",
            rig.log()
        );
        let _ = std::fs::remove_file(rig.root.join("state/dmesg_after"));
        let _ = std::fs::remove_file(rig.marker());
        // Gateway down: the full path, frozen as today.
        rig.set("ping_rc", "1");
        assert_eq!(keeper_run(&rig, "fencing"), 1, "{}", rig.log());
        assert!(
            rig.log()
                .contains("no gateway or ping target answers: deciding in full")
        );
        assert!(!drbdadm_calls(&rig).contains("resume-io"));
        rig.set("ping_rc", "0");
        let _ = std::fs::remove_file(rig.marker());
        // The generation moved on (the pair resynced): no longer standing.
        rig.set(
            "gi",
            "38DD10FC3F5DEEFF:0000000000000000:06B424565A635FA6:711F99C562B81B52:1:1:1:1:0:0:0:1:0:1:0:1",
        );
        let stickies = rig.log().matches("verdict=keeper_sticky").count();
        let _ = keeper_run(&rig, "fencing");
        assert_eq!(rig.log().matches("verdict=keeper_sticky").count(), stickies);
        rig.set("gi", KEEPER_GI);
        // An episode idle for more than 120 s is over.
        std::fs::write(&decided, "711F99C562B81B53\n").unwrap();
        let old = std::process::Command::new("touch")
            .args(["-d", "@1"])
            .arg(&episode)
            .status()
            .unwrap();
        assert!(old.success());
        let stickies = rig.log().matches("verdict=keeper_sticky").count();
        let _ = keeper_run(&rig, "fencing");
        assert_eq!(rig.log().matches("verdict=keeper_sticky").count(), stickies);
        // A run that starts with the pair Connected and I/O running ends the
        // episode and its decision.
        keeper_episode_aged(&rig, 10);
        std::fs::write(&decided, "711F99C562B81B53\n").unwrap();
        rig.set("cstate", "Connected");
        rig.set("dmesg", RECONNECT_DROP);
        rig.set("dmesg_after", &reconnect_after("no-sync"));
        let stickies = rig.log().matches("verdict=keeper_sticky").count();
        let _ = keeper_run(&rig, "no");
        assert_eq!(rig.log().matches("verdict=keeper_sticky").count(), stickies);
        assert!(!decided.exists());
        rig.set("cstate", "StandAlone");
        // The non-keeper never takes the fast path.
        let rig = lossy_rig("arbstickynk", "127.0.0.2", 1);
        std::fs::write(rig.root.join("etc/direct-peer"), "127.0.0.253\n").unwrap();
        rig.set("hostname", "twinstor-3");
        rig.set("gi", KEEPER_GI);
        keeper_episode_aged(&rig, 10);
        std::fs::write(
            rig.root.join("run/fence-keeper-decided"),
            "711F99C562B81B53\n",
        )
        .unwrap();
        let _ = keeper_run(&rig, "fencing");
        assert!(!rig.log().contains("keeper_sticky"), "{}", rig.log());
        assert!(
            drbdadm_calls(&rig).contains("suspend-io"),
            "its entry hold stays"
        );
    }

    #[test]
    fn fence_peer_arbitrated_keeper_decision_yields_to_a_peer_claiming_the_win() {
        if !fence_rig_usable() {
            return;
        }
        let beacon = bind_or_wait("127.0.0.12", 7900);
        let server = std::thread::spawn(move || {
            use std::io::Write;
            for mut conn in beacon.incoming().take(6).flatten() {
                let _ = conn.write_all(b"1 twinstor1 twinstor-2 data D W711F99C562B81B53\n");
            }
        });
        let rig = keeper_rig("arbstickyw", "127.0.0.12");
        keeper_episode_aged(&rig, 10);
        std::fs::write(
            rig.root.join("run/fence-keeper-decided"),
            "711F99C562B81B53\n",
        )
        .unwrap();
        let _ = keeper_run(&rig, "fencing");
        assert!(
            rig.log()
                .contains("the peer's beacon claims the win or a bounce: deciding in full"),
            "{}",
            rig.log()
        );
        assert!(
            !rig.log().contains("verdict=keeper_sticky"),
            "{}",
            rig.log()
        );
        for _ in 0..6 {
            let _ = std::net::TcpStream::connect(("127.0.0.12", 7900));
        }
        let _ = server.join();
    }

    #[test]
    fn fence_peer_arbitrated_keeper_exit_4_lifts_its_entry_freeze_despite_a_newer_run() {
        // The keeper's applied exit 4 logged "a newer fence-peer run decides:
        // the entry freeze stays" and the host stayed frozen behind it.
        if !fence_rig_usable() {
            return;
        }
        let rig = keeper_rig("arbnewer", "127.0.0.2");
        rig.set("gi", "");
        // A run started moments ago: the next run freezes at entry.
        std::fs::write(rig.root.join("run/fence-peer.newest"), "1").unwrap();
        rig.set("susp", "");
        let st = rig.root.join("state");
        let mut holder = std::process::Command::new("flock")
            .arg(rig.lock())
            .args([
                "sh",
                "-c",
                &format!("touch {}; sleep 4", st.join("held").display()),
            ])
            .spawn()
            .unwrap();
        while !st.join("held").exists() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let first = rig.command(30).spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_secs(2));
        let second = rig.command(30).spawn().unwrap();
        let out = first.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(4), "{}", rig.log());
        let log = rig.log();
        assert!(log.contains("frozen now, before deciding"), "{log}");
        assert!(
            log.contains("entry freeze lifted for the survive verdict"),
            "{log}"
        );
        assert!(!log.contains("a newer fence-peer run decides"), "{log}");
        let _ = second.wait_with_output();
        holder.wait().unwrap();
    }

    #[test]
    fn fence_peer_freeze_probes_a_silent_drbd_port_before_surviving() {
        // Freeze mode, gateway up, the peer's DRBD port missed at the first
        // probe (a lossy link) and answering a moment later: the handler
        // finds it within the window instead of surviving beside it.
        if !fence_rig_usable() {
            return;
        }
        let port = bind_or_wait("127.0.0.5", 0).local_addr().unwrap().port();
        let rig = FenceRig::new("fzwindow");
        std::fs::write(
            rig.root.join("etc/twinstor.toml"),
            format!("peer_address = \"127.0.0.5\"\ndrbd_port = {port}\n"),
        )
        .unwrap();
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        let opener = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(2500));
            let l = bind_or_wait("127.0.0.5", port);
            std::thread::sleep(std::time::Duration::from_secs(20));
            drop(l);
        });
        rig.run(60);
        assert!(rig.log().contains("probing it on ports"), "{}", rig.log());
        assert!(
            rig.log().contains("answered within the window"),
            "{}",
            rig.log()
        );
        opener.join().unwrap();
        // The port stays closed: the peer reads as gone after the window.
        let rig = FenceRig::new("fzwindowgone");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        assert_eq!(rig.run(60), 4, "{}", rig.log());
        assert!(rig.log().contains("stayed silent for 6s"), "{}", rig.log());
    }

    #[test]
    fn fence_peer_survive_while_connected_again_lifts_the_freeze_itself() {
        // DRBD applies a survive verdict only at its next state change, which
        // can be the link dropping again: lifted here while Connected.
        if !fence_rig_usable() {
            return;
        }
        // A user suspend held (a run froze this copy itself): lifted by the
        // verdict.
        let rig = FenceRig::new("connlift");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("cstate", "Connected");
        rig.set("susp", "user,fencing");
        // Freeze mode: no fencing reported to DRBD (exit 1), so it keeps no
        // stale "peer fenced" answer for the next disconnect.
        assert_eq!(rig.run(5), 1, "{}", rig.log());
        assert!(rig.log().contains("no fencing reported"), "{}", rig.log());
        assert!(
            drbdadm_calls(&rig).contains("resume-io"),
            "{}",
            drbdadm_calls(&rig)
        );
        assert!(rig.log().contains("lifted now"), "{}", rig.log());
        // DRBD's fencing suspend alone: DRBD lifts it itself on the
        // reconnect, so the run has nothing to lift.
        let rig = FenceRig::new("connliftdrbd");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("cstate", "Connected");
        assert_eq!(rig.run(5), 1, "{}", rig.log());
        assert!(rig.log().contains("no fencing reported"), "{}", rig.log());
        assert!(
            !drbdadm_calls(&rig).contains("resume-io"),
            "{}",
            drbdadm_calls(&rig)
        );
        // Not connected: DRBD's own handling, unchanged.
        let rig = FenceRig::new("connliftno");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        assert_eq!(rig.run(5), 4, "{}", rig.log());
        assert!(
            !drbdadm_calls(&rig).contains("resume-io"),
            "{}",
            drbdadm_calls(&rig)
        );
    }

    #[test]
    fn fence_peer_does_not_lift_while_it_waits_for_the_lock() {
        // Freeze mode: another run holds the lock; the pair reconnects
        // meanwhile. A run queued on the lock lifts nothing: its read of the
        // link can be older than a drop that lands before its resume. It
        // lifts at its own verdict, once it decides.
        if !fence_rig_usable() {
            return;
        }
        let rig = FenceRig::new("watch");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("cstate", "Connected");
        rig.set("susp", "user,fencing");
        let st = rig.root.join("state");
        let mut holder = std::process::Command::new("flock")
            .arg(rig.lock())
            .args([
                "sh",
                "-c",
                &format!(
                    "touch {}; sleep 3; echo released >> {}",
                    st.join("held").display(),
                    st.join("drbdadm.calls").display()
                ),
            ])
            .spawn()
            .unwrap();
        while !st.join("held").exists() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        rig.run(10);
        holder.wait().unwrap();
        let calls = drbdadm_calls(&rig);
        let released = calls
            .find("released")
            .expect("the holder released the lock");
        let resume = calls.find("resume-io").expect("lifted at the verdict");
        assert!(released < resume, "{calls}");
        assert_eq!(calls.matches("resume-io").count(), 1, "{calls}");
    }

    /// A run that is not the newest, or whose start mark is followed by a
    /// drop in the kernel log, never lifts.
    #[test]
    fn fence_peer_lifts_only_as_the_newest_run_of_the_current_disconnect() {
        if !fence_rig_usable() {
            return;
        }
        // A newer run is live: its verdict decides.
        let rig = FenceRig::new("liftnewer");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("cstate", "Connected");
        rig.set("susp", "user,fencing");
        let newer = rig.fake_process("fence-peer");
        rig.set("newest_after_start", &newer.pid().to_string());
        let _ = rig.run(5);
        assert!(
            !drbdadm_calls(&rig).contains("resume-io"),
            "{}",
            drbdadm_calls(&rig)
        );
        assert!(
            rig.log().contains("a newer fence-peer run decides"),
            "{}",
            rig.log()
        );
        // The link came back and dropped again after this run's start mark.
        let rig = FenceRig::new("liftdropped");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("cstate", "Connected");
        rig.set("susp", "user,fencing");
        rig.set(
            "dmesg_after",
            "[200.000001] drbd twinstor-data twinstor-2: conn( Connected -> NetworkFailure ) peer( Primary -> Unknown )\n\
             [205.000001] drbd twinstor-data twinstor-2: conn( Connecting -> Connected ) peer( Unknown -> Primary )\n",
        );
        let _ = rig.run(5);
        assert!(
            !drbdadm_calls(&rig).contains("resume-io"),
            "{}",
            drbdadm_calls(&rig)
        );
        assert!(
            rig.log()
                .contains("the link dropped again since this run began"),
            "{}",
            rig.log()
        );
        // The kernel log cannot be read: no proof, no lift.
        let rig = FenceRig::new("liftnolog");
        let daemon = rig.fake_process("daemon");
        rig.flag(daemon.pid());
        rig.set("cstate", "Connected");
        rig.set("susp", "user,fencing");
        rig.set("dmesg_fails", "");
        let _ = rig.run(5);
        assert!(
            !drbdadm_calls(&rig).contains("resume-io"),
            "{}",
            drbdadm_calls(&rig)
        );
        assert!(
            rig.log().contains("the kernel log could not be read whole"),
            "{}",
            rig.log()
        );
    }

    #[test]
    fn fence_peer_lock_timeout_freezes_without_outdating() {
        if !fence_rig_usable() {
            return;
        }
        let rig = FenceRig::new("timeout");
        let st = rig.root.join("state");
        let mut holder = std::process::Command::new("flock")
            .arg(rig.lock())
            .args([
                "sh",
                "-c",
                &format!("touch {}; sleep 4", st.join("held").display()),
            ])
            .spawn()
            .unwrap();
        while !st.join("held").exists() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let code = rig.run(1);
        holder.wait().unwrap();
        assert_eq!(code, 1, "{}", rig.log());
        assert!(!rig.marker().exists(), "a timed-out run records no yield");
        let calls = std::fs::read_to_string(st.join("drbdadm.calls")).unwrap_or_default();
        assert!(!calls.contains("suspend-io"), "{calls}");
        // The lock dies with its holder: the next run decides normally.
        assert_eq!(rig.run(1), 4, "{}", rig.log());
    }

    #[test]
    fn static_artifacts_are_nonempty_and_absolute() {
        for (path, content) in static_artifacts() {
            assert!(path.starts_with('/'), "{path} not absolute");
            assert!(!content.is_empty(), "{path} embedded content empty");
        }
    }
    use super::{
        DRBD_MAX_BUFFERS, tiebreaker_gate, validate_local_name_matches_xapi, validate_node_names,
    };
    use super::{
        SharedSetup, chap_check_value, drbd_ping_timeout, drbd_topology, ha_timeout_secs,
        iqn_is_lio_compatible, patch_lvm_global_filter, peer_uuid_from_pool, render_res_file,
        resync_fill_target, resync_min_rate, resync_sizing, sanitize_iqn,
    };

    #[test]
    fn duplicate_hostnames_are_refused() {
        // Duplicate names collide in the DRBD on-sections, the sorted node-id
        // assignment and the keeper tiebreak, and the failure would show up at
        // the next reboot. Setup must refuse before generating any topology.
        assert!(validate_node_names("xcp-ng", "xcp-ng").is_err());
        let err = validate_node_names("xcp-ng", "xcp-ng")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("host-set-hostname-live"),
            "error must carry the remedy: {err}"
        );
        assert!(validate_node_names("node-a", "node-b").is_ok());
    }

    #[test]
    fn uname_vs_xapi_hostname_drift_is_refused() {
        // The peer resolves this host via XAPI while the local .res uses
        // uname; drift between them writes configs that disagree about this
        // node's name.
        assert!(validate_local_name_matches_xapi("node-a", "node-a-renamed").is_err());
        assert!(validate_local_name_matches_xapi("node-a", "node-a").is_ok());
    }

    #[test]
    fn zero_tiebreaker_deployment_is_refused_unless_overridden() {
        // With nothing to probe, the fence-peer freezes the healthy survivor
        // on a plain peer death: a one-node failure becomes a full-pool outage.
        assert!(tiebreaker_gate(false, false, false).is_err());
        let err = tiebreaker_gate(false, false, false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("--allow-no-tiebreaker"),
            "error must name the override: {err}"
        );
        // Any tiebreaker source, or the explicit override, passes.
        assert!(tiebreaker_gate(true, false, false).is_ok());
        assert!(tiebreaker_gate(false, true, false).is_ok());
        assert!(tiebreaker_gate(false, false, true).is_ok());
    }

    fn ip(s: &str) -> std::net::IpAddr {
        s.parse().unwrap()
    }

    fn uuids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn peer_is_the_single_other_pool_host() {
        let all = uuids(&["local-uuid", "peer-uuid"]);
        assert_eq!(
            peer_uuid_from_pool(Some("local-uuid"), &all),
            Some("peer-uuid".to_string())
        );
    }

    #[test]
    fn peer_none_when_local_is_only_host() {
        let all = uuids(&["local-uuid"]);
        assert_eq!(peer_uuid_from_pool(Some("local-uuid"), &all), None);
    }

    #[test]
    fn peer_none_when_more_than_one_other() {
        // A pool of three or more hosts is ambiguous: never guess.
        let all = uuids(&["local-uuid", "peer-a", "peer-b"]);
        assert_eq!(peer_uuid_from_pool(Some("local-uuid"), &all), None);
    }

    #[test]
    fn peer_none_when_local_uuid_unknown() {
        let all = uuids(&["a", "b"]);
        assert_eq!(peer_uuid_from_pool(None, &all), None);
    }

    #[test]
    fn gateway_silent_text_names_the_cost_of_each_mode() {
        let arb = super::gateway_silent_text("192.0.2.1", true, false);
        assert!(arb.starts_with("the default gateway (192.0.2.1) does not answer ping"));
        assert!(
            arb.contains("switch outage") && arb.contains("pool member"),
            "{arb}"
        );
        // The stop of the master, as the code decides it: whenever the
        // other host stops answering over the gateway network, with both
        // waits, and pool HA only where it is needed.
        assert!(
            arb.contains("whenever the other host stops answering it over the gateway network"),
            "{arb}"
        );
        assert!(
            arb.contains("after 1 minute when it runs no VM")
                && arb.contains("after 10 minutes with pool HA on when it runs some"),
            "{arb}"
        );
        assert!(arb.contains("other ping targets") && !arb.contains("only tiebreaker"));
        let fs = super::gateway_silent_text("192.0.2.1", false, true);
        assert!(fs.contains("not enabled again automatically"), "{fs}");
        assert!(!fs.contains("switch outage"), "{fs}");
        assert!(
            fs.contains("only tiebreaker target") && fs.contains("freeze"),
            "{fs}"
        );
        for t in [&arb, &fs] {
            assert!(
                !t.contains('\n') && !t.contains("  "),
                "one plain paragraph: {t}"
            );
        }
        // With a client probe set, a host whose list has not answered
        // decides nothing: no host is stopped, and the text does not say so.
        let probed = super::gateway_silent_mode_cost(true, true);
        assert!(probed.contains("switch outage") && !probed.contains("taken for isolated"));
        // The remedy says a ping target does not do it.
        assert!(super::GATEWAY_SILENT_REMEDY.contains("A ping target is not used for this check"));
    }

    #[test]
    fn the_alert_text_names_what_is_pinged() {
        let gw = super::gateway_silent_since_boot_text(Some("192.0.2.1"), "", true, false);
        assert!(gw.starts_with("the default gateway (192.0.2.1) has not answered ping since"));
        assert!(gw.contains("taken for isolated"), "{gw}");
        let both =
            super::gateway_silent_since_boot_text(Some("192.0.2.1"), "192.0.2.10", true, true);
        assert!(both.starts_with("neither the client probe (192.0.2.10) nor the default"));
        assert!(!both.contains("taken for isolated"), "{both}");
        assert!(!both.contains("only tiebreaker"), "{both}");
        // Probes set and no default route: still a text.
        let alone = super::gateway_silent_since_boot_text(None, "192.0.2.10", false, false);
        assert!(
            alone.contains("this host has no default gateway"),
            "{alone}"
        );
        for t in [&gw, &both, &alone] {
            assert!(t.contains("or since the daemon started watching"), "{t}");
        }
    }

    #[test]
    fn setup_reports_a_silent_gateway_for_what_it_is() {
        // Never answered, no probe: the warning with its cost and remedy.
        let (warning, text) = super::silent_gateway_report("192.0.2.1", false, false, true, true);
        assert!(warning && text.starts_with("WARNING: the default gateway (192.0.2.1)"));
        assert!(text.contains("Without an answer") && text.contains("client-probe set"));
        // A client probe is pinged beside it: a note.
        let (warning, text) = super::silent_gateway_report("192.0.2.1", true, false, true, true);
        assert!(!warning && text.starts_with("note:") && !text.contains("Without an answer"));
        // It answered earlier since boot: an outage, not a configuration.
        let (warning, text) = super::silent_gateway_report("192.0.2.1", false, true, true, true);
        assert!(
            !warning && text.contains("answered earlier since boot"),
            "{text}"
        );
        assert!(!text.contains("Without an answer"), "{text}");
        // The other host's address off the gateway network is a fact of
        // its own.
        let fact = super::master_stop_expected_text("10.0.0.2", "no route to the peer address");
        assert!(fact.contains("10.0.0.2") && fact.contains("as soon as replication runs"));
    }

    #[test]
    fn a_client_probe_that_fails_its_check_stops_setup_only_when_given_here() {
        use super::{ProbeSource, client_probe_setup_outcome};
        use crate::client_probe::Refusal;
        let why = Refusal::Address {
            probe: "192.0.2.10".parse().unwrap(),
            why: "it does not answer ping from this host".into(),
        };
        // Given on this host: refused before anything is written.
        let refused = client_probe_setup_outcome(ProbeSource::Given, &why, "node-a").unwrap_err();
        assert!(
            refused.starts_with("192.0.2.10 cannot stand for the client network"),
            "{refused}"
        );
        assert!(
            refused.contains("physical device outside the pool"),
            "{refused}"
        );
        assert!(refused.contains("Fix the address"), "{refused}");
        assert!(
            refused.contains("leave out --client-probe and add --allow-silent-client-network"),
            "{refused}"
        );
        assert!(!refused.contains(".;"), "{refused}");
        assert!(!refused.contains(".."), "{refused}");
        // The first host's list: kept, with what it means for this host.
        let kept = client_probe_setup_outcome(ProbeSource::Inherited, &why, "node-a").unwrap();
        assert!(kept.contains("set on node-a cannot be confirmed"), "{kept}");
        assert!(kept.contains("takes no decision"), "{kept}");
        // Already set here: kept and handed on, the address named.
        let kept = client_probe_setup_outcome(ProbeSource::AlreadySet, &why, "node-b").unwrap();
        assert!(
            kept.contains("192.0.2.10") && kept.contains("handed to node-b"),
            "{kept}"
        );
        // The pool database did not answer: the same branches, its own hint.
        let db = Refusal::PoolUnreadable("xe timed out".into());
        let refused = client_probe_setup_outcome(ProbeSource::Given, &db, "node-a").unwrap_err();
        assert!(refused.contains("`xe host-list`"), "{refused}");
        assert!(client_probe_setup_outcome(ProbeSource::Inherited, &db, "node-a").is_ok());
        // The second host's file follows the first host's list, an empty
        // one included; a list already set is not rewritten.
        assert!(super::client_probe_file_follows(ProbeSource::Inherited));
        assert!(super::client_probe_file_follows(ProbeSource::Given));
        assert!(!super::client_probe_file_follows(ProbeSource::AlreadySet));
    }

    #[test]
    fn shared_setup_round_trips_fate_shared() {
        let s = SharedSetup {
            arbitrated: false,
            peer_ip: ip("192.0.2.20"),
            direct_ip: None,
            ping_targets: vec![ip("192.0.2.1"), ip("192.0.2.2")],
            client_probes: vec!["192.0.2.10".parse().unwrap(), "192.0.2.11".parse().unwrap()],
            full_sync: false,
            drbd_port: 7789,
            chap_user: "twinstor".to_string(),
            publisher_uuid: "5e5e0004-0000-4000-8000-000000000004".to_string(),
            chap_check: Some(chap_check_value("s3cret")),
            silent_client_network: true,
        };
        assert_eq!(SharedSetup::decode(&s.encode()), Some(s));
    }

    #[test]
    fn shared_setup_round_trips_arbitrated_with_empties() {
        let s = SharedSetup {
            arbitrated: true,
            peer_ip: ip("10.0.0.1"),
            direct_ip: Some(ip("198.51.100.1")),
            ping_targets: vec![],
            client_probes: vec![],
            full_sync: true,
            drbd_port: 7790,
            chap_user: "twinstor".to_string(),
            publisher_uuid: "abc".to_string(),
            chap_check: None,
            silent_client_network: false,
        };
        assert_eq!(SharedSetup::decode(&s.encode()), Some(s));
    }

    /// A first host set up with --allow-silent-client-network hands that
    /// choice to the second host (an older first host's line reads false),
    /// and the second host says it follows it.
    #[test]
    fn the_second_host_follows_the_first_hosts_silent_client_network_choice() {
        let line = "v=1;arbitrated=1;peer_ip=192.0.2.133;direct_ip=;ping=;full_sync=0;drbd_port=7789;chap_user=twinstor;publisher=u;chap_check=;client_probe=";
        assert!(!SharedSetup::decode(line).unwrap().silent_client_network);
        let with = format!("{line};silent_client=1");
        assert!(SharedSetup::decode(&with).unwrap().silent_client_network);
        let w = super::silent_client_network_followed(Some("192.0.2.1"), "host-a");
        assert!(
            w.contains("host-a was set up with --allow-silent-client-network"),
            "{w}"
        );
        assert!(w.contains("This host follows host-a's choice"), "{w}");
        // The gate lets a second host on when the first host chose it.
        assert_eq!(
            super::client_net_gate(false, true, false),
            super::ClientNetGate::Warn
        );
    }

    #[test]
    fn shared_setup_decode_rejects_foreign_and_malformed() {
        assert_eq!(SharedSetup::decode(""), None);
        assert_eq!(SharedSetup::decode("garbage"), None);
        // Missing version tag (some other other-config value, for example).
        assert_eq!(SharedSetup::decode("peer_ip=1.2.3.4;drbd_port=7789"), None);
        // Wrong or future version.
        assert_eq!(SharedSetup::decode("v=2;peer_ip=1.2.3.4"), None);
    }

    #[test]
    fn ha_timeout_by_mode() {
        // Fate-shared: a split must heal within it or XHA reboots a host.
        assert_eq!(ha_timeout_secs(false), 120);
        assert_eq!(ha_timeout_secs(true), 90); // arbitrated: covers a switch-fault reconnect
    }

    #[test]
    fn topology_single_path_fate_shared_node_ids() {
        // New setup: a fate-shared pool writes explicit sorted-hostname node-ids
        // so DRBD does not auto-assign ids that mismatch hostname order.
        let with_ids = drbd_topology(
            "node-a",
            "node-b",
            "/dev/drbd0",
            "/dev/disk/by-id/x",
            "192.0.2.10".parse().unwrap(),
            "192.0.2.11".parse().unwrap(),
            7789,
            None,
            Some((0, 1)),
        );
        assert!(with_ids.contains("address 192.0.2.10:7789;"));
        assert!(with_ids.contains("disk \"/dev/disk/by-id/x\";"));
        assert!(
            !with_ids.contains("connection"),
            "still single-path, no explicit connection"
        );
        assert!(!with_ids.contains("load-balance-paths"));
        assert!(
            with_ids.contains("on node-a {\n        node-id 0;"),
            "node-a must be node-id 0"
        );
        assert!(
            with_ids.contains("on node-b {\n        node-id 1;"),
            "node-b must be node-id 1"
        );
        // regenerate-config on an id-less pool passes None and stays id-less, so
        // it never injects an id that mismatches the on-disk metadata.
        let id_less = drbd_topology(
            "node-a",
            "node-b",
            "/dev/drbd0",
            "/dev/disk/by-id/x",
            "192.0.2.10".parse().unwrap(),
            "192.0.2.11".parse().unwrap(),
            7789,
            None,
            None,
        );
        assert!(!id_less.contains("node-id"));
        assert!(!id_less.contains("connection"));
    }

    #[test]
    fn topology_quotes_colon_bearing_md_backing() {
        // mdraid by-id aliases (md-uuid-..., md-name-host:N) contain colons.
        // Unquoted, DRBD parses the first colon as address:port and errors
        // ("';' expected, but got ':'"). Quoting keeps the whole path one token.
        let md = "/dev/disk/by-id/md-uuid-1c2f3a4b:5d6e7f80:91a2b3c4:d5e6f708";
        for direct in [
            None,
            Some((
                "198.51.100.1".parse().unwrap(),
                "198.51.100.2".parse().unwrap(),
            )),
        ] {
            let t = drbd_topology(
                "node-a",
                "node-b",
                "/dev/drbd0",
                md,
                "192.0.2.10".parse().unwrap(),
                "192.0.2.11".parse().unwrap(),
                7789,
                direct,
                Some((0, 1)),
            );
            assert!(
                t.contains(&format!("disk \"{md}\";")),
                "md backing must be quoted: {t}"
            );
            // The bare (unquoted) form must never appear.
            assert!(
                !t.contains(&format!("disk {md};")),
                "md backing must not be bare: {t}"
            );
        }
    }

    #[test]
    fn topology_direct_link_is_arbitrated() {
        let t = drbd_topology(
            "node-a",
            "node-b",
            "/dev/drbd0",
            "/dev/disk/by-id/x",
            "192.0.2.10".parse().unwrap(),
            "192.0.2.11".parse().unwrap(),
            7789,
            Some((
                "198.51.100.1".parse().unwrap(),
                "198.51.100.2".parse().unwrap(),
            )),
            None,
        );
        // Both the switched and the direct path are present, in active-backup
        // (two `path` blocks in one connection, no load-balance-paths). The
        // comment in the generated config names the directive, so assert on
        // the `load-balance-paths yes` setting, not the bare substring.
        assert!(t.contains("address 192.0.2.10:7789;"));
        assert!(t.contains("address 198.51.100.1:7789;"));
        assert!(t.contains("address 198.51.100.2:7789;"));
        assert!(!t.contains("load-balance-paths yes"));
        assert_eq!(t.matches("path {").count(), 2);
        // Addresses live in the paths, not the on-sections.
        assert!(!t.contains("disk /dev/disk/by-id/x; address"));
        // The direct path is declared first: replication belongs on the
        // dedicated cable in steady state, the switched path is the fallback.
        let direct_at = t.find("address 198.51.100.1:7789").unwrap();
        let switch_at = t.find("address 192.0.2.10:7789").unwrap();
        assert!(
            direct_at < switch_at,
            "direct path must be declared before the switched path"
        );
    }

    #[test]
    fn topology_node_ids_agree_across_both_nodes() {
        // Node A's view (local = node-a) and node B's view (local = node-b)
        // must assign the same node-id to each host, or the DRBD metadata is
        // inconsistent.
        let a = drbd_topology(
            "node-a",
            "node-b",
            "/dev/drbd0",
            "/d",
            "10.0.0.1".parse().unwrap(),
            "10.0.0.2".parse().unwrap(),
            7789,
            Some((
                "203.0.113.1".parse().unwrap(),
                "203.0.113.2".parse().unwrap(),
            )),
            None,
        );
        let b = drbd_topology(
            "node-b",
            "node-a",
            "/dev/drbd0",
            "/d",
            "10.0.0.2".parse().unwrap(),
            "10.0.0.1".parse().unwrap(),
            7789,
            Some((
                "203.0.113.2".parse().unwrap(),
                "203.0.113.1".parse().unwrap(),
            )),
            None,
        );
        for cfg in [&a, &b] {
            assert!(
                cfg.contains("on node-a {\n        node-id 0;"),
                "node-a must be node-id 0"
            );
            assert!(
                cfg.contains("on node-b {\n        node-id 1;"),
                "node-b must be node-id 1"
            );
        }
    }

    #[tokio::test]
    async fn zvol_alias_reverse_resolves_and_misses_cleanly() {
        let td = crate::heal_state::test_tmp_dir().join("twinstor-test-zvol");
        let _ = std::fs::remove_dir_all(&td);
        std::fs::create_dir_all(td.join("dev")).unwrap();
        std::fs::create_dir_all(td.join("zvol/localzfs/nested")).unwrap();
        std::fs::write(td.join("dev/zd0"), b"").unwrap();
        std::fs::write(td.join("dev/zd16"), b"").unwrap();
        std::os::unix::fs::symlink("../../dev/zd0", td.join("zvol/localzfs/disk1")).unwrap();
        std::os::unix::fs::symlink("../../../dev/zd16", td.join("zvol/localzfs/nested/disk2"))
            .unwrap();

        let real0 = std::fs::canonicalize(td.join("dev/zd0")).unwrap();
        let hit = super::zvol_alias_for(&real0, &td.join("zvol")).await;
        assert_eq!(hit, Some(td.join("zvol/localzfs/disk1")));

        // Nested dataset resolves too.
        let real16 = std::fs::canonicalize(td.join("dev/zd16")).unwrap();
        let hit = super::zvol_alias_for(&real16, &td.join("zvol")).await;
        assert_eq!(hit, Some(td.join("zvol/localzfs/nested/disk2")));

        // A device with no alias returns None (caller refuses with guidance).
        let other = td.join("dev/zd32");
        std::fs::write(&other, b"").unwrap();
        let real32 = std::fs::canonicalize(&other).unwrap();
        assert_eq!(super::zvol_alias_for(&real32, &td.join("zvol")).await, None);
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn lvm_filter_patches_existing_line() {
        let conf = "devices {\n\tglobal_filter = [ \"r|^/dev/drbd.*|\" ]\n}\n";
        let out = patch_lvm_global_filter(conf, "nvme-MODEL_SERIAL123").unwrap();
        assert!(
            out.contains("global_filter = [ \"r|nvme-MODEL_SERIAL123|\", \"r|^/dev/drbd.*|\" ]")
        );
        // Idempotent: a second call is a no-op.
        assert!(patch_lvm_global_filter(&out, "nvme-MODEL_SERIAL123").is_none());
    }

    #[test]
    fn lvm_filter_inserts_when_absent() {
        let conf = "# comment\ndevices {\n\tdir = \"/dev\"\n}\n";
        let out = patch_lvm_global_filter(conf, "nvme-MODEL_SERIAL123").unwrap();
        assert!(out.contains("global_filter = [ \"r|nvme-MODEL_SERIAL123|\" ]"));
        // Inserted inside devices{}, right after the opening line.
        let dev_pos = out.find("devices {").unwrap();
        let filt_pos = out.find("global_filter").unwrap();
        assert!(filt_pos > dev_pos);
    }

    #[test]
    fn lvm_filter_ignores_commented_lines() {
        let conf = "devices {\n\t# global_filter = [ \"a|.*|\" ]\n\tglobal_filter = [ \"r|^/dev/drbd.*|\" ]\n}\n";
        let out = patch_lvm_global_filter(conf, "nvme-X_1").unwrap();
        // The comment is untouched, the active line is patched.
        assert!(out.contains("# global_filter = [ \"a|.*|\" ]"));
        assert!(out.contains("global_filter = [ \"r|nvme-X_1|\", \"r|^/dev/drbd.*|\" ]"));
    }

    #[test]
    fn arbitrated_resync_is_sized_from_the_cable_with_a_floor_safe_on_both_paths() {
        // Fate-shared: unchanged, from the one switched link.
        assert_eq!(
            resync_sizing(Some(10_000), false, None),
            ("10M", "625M".to_string())
        );
        // A 10 GbE cable beside a 1 GbE switched network: the fill target
        // follows the cable; the floor stays at half the switched link, the
        // path the resync rides when the cable is down.
        assert_eq!(
            resync_sizing(Some(1000), true, Some(10_000)),
            ("10M", "62M".to_string())
        );
        // Both fast: the cable's 80% is capped at c-max-rate, half the
        // switched link is lower.
        assert_eq!(
            resync_sizing(Some(10_000), true, Some(100_000)),
            ("10M", "625M".to_string())
        );
        // A cable slower than the switched network: the cable's 80% decides.
        assert_eq!(
            resync_sizing(Some(10_000), true, Some(1000)),
            ("1M", "100M".to_string())
        );
        // Unknown cable speed: the switched link's speed stands in for it.
        assert_eq!(
            resync_sizing(Some(1000), true, None),
            ("1M", "62M".to_string())
        );
    }

    #[test]
    fn only_fate_shared_waits_longer_for_a_ping_reply() {
        let render = |arbitrated: bool| {
            render_res_file(
                "twinstor-data",
                "resource-only",
                drbd_ping_timeout(arbitrated),
                "1M",
                "62M",
                "",
            )
        };
        assert!(render(false).contains("        ping-timeout 30;\n"));
        assert!(render(true).contains("        ping-timeout 5;\n"));
    }

    #[test]
    fn both_modes_raise_max_buffers_in_the_net_section() {
        for arbitrated in [false, true] {
            let res = render_res_file(
                "twinstor-data",
                "resource-only",
                drbd_ping_timeout(arbitrated),
                "10M",
                "800M",
                "",
            );
            let net = res.split("    net {").nth(1).unwrap();
            let net = &net[..net.find("\n    }").unwrap()];
            assert!(
                net.contains(&format!("        max-buffers {DRBD_MAX_BUFFERS};\n")),
                "{net}"
            );
            assert!(res.starts_with(&format!("# twinstor-config-version: {CONFIG_VERSION}\n")));
        }
        // Within DRBD's limits (drbd_limits.h: 32 to 131072 pages), and
        // above the largest fill target (10M = 2560 pages).
        const { assert!(DRBD_MAX_BUFFERS >= 32 && DRBD_MAX_BUFFERS <= 131_072) };
        const { assert!(DRBD_MAX_BUFFERS > 10 * 1024 / 4) };
    }

    #[test]
    fn resync_fill_target_scales_with_link() {
        assert_eq!(resync_fill_target(Some(25_000)), "10M");
        assert_eq!(resync_fill_target(Some(10_000)), "10M");
        assert_eq!(resync_fill_target(Some(2_500)), "1M");
        assert_eq!(resync_fill_target(Some(1_000)), "1M");
        assert_eq!(resync_fill_target(None), "1M");
    }

    #[test]
    fn resync_min_rate_scales_with_link_and_topology() {
        // Arbitrated (dedicated link): 80% of link. Fate-shared (shared): 50%.
        // Capped at c-max-rate (800M), floored at 10 MB/s.
        assert_eq!(resync_min_rate(Some(10_000), true), "800M"); // 1250*0.8=1000, capped at 800
        assert_eq!(resync_min_rate(Some(10_000), false), "625M"); // 1250*0.5
        assert_eq!(resync_min_rate(Some(1_000), true), "100M"); // 125*0.8
        assert_eq!(resync_min_rate(Some(1_000), false), "62M"); // 125*0.5
        assert_eq!(resync_min_rate(Some(40_000), true), "800M"); // 5000*0.8, capped at 800
        // Unknown link: assume 1 GbE, still topology-scaled.
        assert_eq!(resync_min_rate(None, true), "100M");
        assert_eq!(resync_min_rate(None, false), "62M");
        // Never below the 10 MB/s floor on a very slow link.
        assert_eq!(resync_min_rate(Some(100), false), "10M"); // 12*0.5=6, floored at 10
    }

    #[test]
    fn lio_iqn_validation() {
        // The shapes that matter: XCP-ng's standard form passes; the
        // single-label DHCP-domain form must fail.
        assert!(iqn_is_lio_compatible("iqn.2026-06.lab.vates:twinstor-1"));
        assert!(iqn_is_lio_compatible("iqn.1993-08.org.debian:01:abcdef"));
        assert!(iqn_is_lio_compatible(
            "iqn.2025-01.com.xcp-ng:twinstor-data"
        ));
        assert!(!iqn_is_lio_compatible("iqn.2026-06.home:371e5ce6"));
        assert!(!iqn_is_lio_compatible("iqn.26-06.com.example:x"));
        assert!(!iqn_is_lio_compatible("eui.02004567A425678D"));
        assert!(!iqn_is_lio_compatible("iqn.2026-06.:x"));
    }

    #[test]
    fn sanitize_iqn_repairs_single_label_authority() {
        // The main case: keep the date and unique id, fix the authority.
        let fixed = sanitize_iqn("iqn.2026-06.home:371e5ce6").unwrap();
        assert_eq!(fixed, "iqn.2026-06.home.lan:371e5ce6");
        assert!(iqn_is_lio_compatible(&fixed));
        // No unique id is fine too.
        assert_eq!(
            sanitize_iqn("iqn.2026-06.home").unwrap(),
            "iqn.2026-06.home.lan"
        );
    }

    #[test]
    fn sanitize_iqn_leaves_valid_and_unrepairable_alone() {
        // Already valid: no change.
        assert_eq!(sanitize_iqn("iqn.2026-06.com.example:host"), None);
        // Unfamiliar shapes: do not guess.
        assert_eq!(sanitize_iqn("eui.02004567A425678D"), None);
        assert_eq!(sanitize_iqn("iqn.26-06.home:x"), None);
        assert_eq!(sanitize_iqn("iqn.2026-06.:x"), None);
    }
}

/// Fields regenerate-config needs from an existing res file: the per-host
/// facts that live only there (the peer's backing path can differ from
/// ours) plus the topology addresses that must never change under a live
/// regeneration.
pub(crate) struct ParsedRes {
    pub local_backing: Option<String>,
    pub peer_backing: Option<String>,
    pub drbd_dev: Option<String>,
    pub addresses: Vec<String>,
}

/// Tolerant line-scan of a TwinStor-generated res file. Only the shapes our
/// own templates emit are recognized; anything else is not captured
/// (the caller refuses to proceed on missing fields).
pub(crate) fn parse_res_file(text: &str, local_name: &str, peer_name: &str) -> ParsedRes {
    let mut out = ParsedRes {
        local_backing: None,
        peer_backing: None,
        drbd_dev: None,
        addresses: Vec::new(),
    };
    let mut in_host: Option<bool> = None; // Some(true)=local section
    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("on ") {
            let name = rest.trim_end_matches('{').trim();
            in_host = Some(name == local_name);
            if name != local_name && name != peer_name {
                in_host = None;
            }
        }
        if t.contains("device ") {
            // Statement-split on ';' so "meta-disk internal" never matches
            // and both the quoted (v1+) and unquoted (v0) disk forms parse:
            // the backing path itself contains the substring "disk"
            // (/dev/disk/by-id/...), so keyword splitting is unsafe.
            for seg in t.split(';') {
                let seg = seg.trim();
                if let Some(dev) = seg.strip_prefix("device ") {
                    out.drbd_dev = Some(dev.trim().to_string());
                } else if let Some(disk) = seg.strip_prefix("disk ") {
                    let disk = disk.trim().trim_matches('"').to_string();
                    if !disk.is_empty() {
                        match in_host {
                            Some(true) => out.local_backing = Some(disk),
                            Some(false) => out.peer_backing = Some(disk),
                            None => {}
                        }
                    }
                }
            }
        }
        if t.contains("address") {
            for w in t.split_whitespace() {
                if w.contains(':') && w.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    out.addresses.push(w.trim_end_matches(';').to_string());
                }
            }
        }
    }
    out.addresses.sort();
    out.addresses.dedup();
    out
}

#[cfg(test)]
mod regen_tests {
    use super::parse_res_file;

    #[test]
    fn parse_res_extracts_backings_device_and_addresses() {
        let text = r#"# twinstor-config-version: 0
resource twinstor-data {
    on twinstor-1 {
        node-id 0;
        device /dev/drbd0; disk "/dev/disk/by-id/nvme-X"; meta-disk internal;
    }
    on twinstor-2 {
        node-id 1;
        device /dev/drbd0; disk "/dev/disk/by-id/nvme-Y"; meta-disk internal;
    }
    connection {
        path {
            host twinstor-2 address 198.51.100.2:7789;
            host twinstor-1 address 198.51.100.1:7789;
        }
        path {
            host twinstor-2 address 192.0.2.101:7789;
            host twinstor-1 address 192.0.2.102:7789;
        }
    }
}
"#;
        let p = parse_res_file(text, "twinstor-1", "twinstor-2");
        assert_eq!(p.local_backing.as_deref(), Some("/dev/disk/by-id/nvme-X"));
        assert_eq!(p.peer_backing.as_deref(), Some("/dev/disk/by-id/nvme-Y"));
        assert_eq!(p.drbd_dev.as_deref(), Some("/dev/drbd0"));
        assert_eq!(p.addresses.len(), 4);

        // Version 0 files have the disk path unquoted.
        let v0 = r#"    on twinstor-2 {
        device /dev/drbd0; disk /dev/disk/by-id/nvme-Z; meta-disk internal;
    }
"#;
        let p = parse_res_file(v0, "twinstor-2", "twinstor-1");
        assert_eq!(p.local_backing.as_deref(), Some("/dev/disk/by-id/nvme-Z"));
        assert_eq!(p.drbd_dev.as_deref(), Some("/dev/drbd0"));
    }
}

#[cfg(test)]
mod setup_flow_tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn sha256_matches_the_standard_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // Two blocks: the padding spills into a second one.
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn chap_check_is_short_stable_and_discriminating() {
        let c = chap_check_value("Abcdef0123456789");
        assert_eq!(c.len(), 8);
        assert!(c.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_eq!(c, chap_check_value("Abcdef0123456789"));
        assert_ne!(c, chap_check_value("Abcdef012345678"), "a truncated paste");
        assert_ne!(c, chap_check_value("abcdef0123456789"), "a case slip");
    }

    #[test]
    fn chap_verdict_checks_only_when_a_value_was_published() {
        let check = chap_check_value("right");
        assert_eq!(chap_verdict("right", Some(&check)), ChapVerdict::Matches);
        assert_eq!(
            chap_verdict("right", Some(&check.to_uppercase())),
            ChapVerdict::Matches
        );
        assert_eq!(chap_verdict("wrong", Some(&check)), ChapVerdict::Differs);
        // A first node that predates the check value: accepted unchecked.
        assert_eq!(chap_verdict("anything", None), ChapVerdict::Unchecked);
    }

    #[test]
    fn pasted_chap_lines_are_cleaned() {
        assert_eq!(normalize_chap_paste("  Xy12  "), "Xy12");
        assert_eq!(normalize_chap_paste("CHAP password:  Xy12"), "Xy12");
        assert_eq!(normalize_chap_paste("chap password: \"Xy12\""), "Xy12");
        assert_eq!(normalize_chap_paste("'Xy12'"), "Xy12");
        assert_eq!(normalize_chap_paste(""), "");
        assert_eq!(normalize_chap_paste("CHAP password:"), "");
        // A password that merely starts like the label is kept whole.
        assert_eq!(normalize_chap_paste("chapXy12"), "chapXy12");
    }

    #[test]
    fn second_node_refuses_a_missing_or_disproved_password() {
        let check = chap_check_value("right");
        let err = second_node_chap_gate(None, Some(&check), "host-a").unwrap_err();
        let g = err
            .downcast_ref::<crate::render::CliError>()
            .expect("guidance");
        assert!(g.to_string().contains("host-a"), "{g}");
        let err = second_node_chap_gate(Some("wrong"), Some(&check), "host-a")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("not the CHAP password host-a printed"),
            "{err}"
        );
        assert!(second_node_chap_gate(Some("right"), Some(&check), "host-a").is_ok());
        // No check value published (an older first node): only the empty
        // password is refused.
        assert!(second_node_chap_gate(Some("x"), None, "host-a").is_ok());
        assert!(second_node_chap_gate(None, None, "host-a").is_err());
    }

    #[test]
    fn handoff_without_a_check_value_still_decodes() {
        // As a first node before the check value existed published it.
        let old = "v=1;arbitrated=0;peer_ip=192.0.2.20;direct_ip=;ping=;full_sync=0;\
                   drbd_port=7789;chap_user=twinstor;publisher=abc";
        let s = SharedSetup::decode(old).expect("decodes");
        assert_eq!(s.chap_check, None);
    }

    #[test]
    fn iscsi_refusal_names_chap_and_the_service() {
        let e = iscsi_login_refused("host-a", "192.0.2.11".parse().unwrap());
        let text = format!("{e} {e:?}");
        assert!(text.contains("refused the iSCSI login"), "{text}");
        assert!(text.contains("CHAP password"), "{text}");
        assert!(text.contains("systemctl status twinstor"), "{text}");
    }

    #[test]
    fn rerun_guard_protects_a_live_pair() {
        // Fresh install, or one that stopped before the pair was live.
        assert_eq!(rerun_guard(false, false, false, false), RerunGuard::Proceed);
        assert_eq!(rerun_guard(false, true, false, false), RerunGuard::Proceed);
        // A live pair and no rebuild asked: an accidental re-run.
        assert_eq!(rerun_guard(true, false, true, true), RerunGuard::LiveSr);
        // A rebuild while this host sees the peer's copy UpToDate.
        assert_eq!(rerun_guard(true, true, true, true), RerunGuard::Proceed);
        assert_eq!(rerun_guard(true, true, false, true), RerunGuard::Proceed);
        // A rebuild of the host that holds the only current copy.
        assert_eq!(
            rerun_guard(true, true, true, false),
            RerunGuard::OnlyCurrentCopy
        );
        // This host's DRBD is down or the peer is not seen: nothing proves a
        // good copy survives the wipe.
        assert_eq!(
            rerun_guard(true, true, false, false),
            RerunGuard::PeerUnknown
        );
    }

    #[test]
    fn a_pair_reads_live_on_any_signal() {
        // A renamed SR is still found by its recorded uuid or its target IQN.
        assert!(sr_signals(true, false, false));
        assert!(sr_signals(false, true, false));
        assert!(sr_signals(false, false, true));
        assert!(!sr_signals(false, false, false));
        let renamed = PairState {
            sr_exists: sr_signals(true, true, false),
            ..Default::default()
        };
        assert!(renamed.live(false));
        assert!(renamed.live(true), "an SR always means live");
        // No SR found (XAPI silent), but DRBD holds a current copy here.
        let uptodate = PairState {
            local_uptodate: true,
            ..Default::default()
        };
        assert!(uptodate.live(false));
        let connected = PairState {
            connected: true,
            ..Default::default()
        };
        assert!(connected.live(false));
        // The same DRBD state while the other host's handoff is still there:
        // a second host whose setup stopped before the SR.
        assert!(!connected.live(true));
        assert!(!PairState::default().live(false));
    }

    #[test]
    fn rerun_refusals_say_nothing_changed_and_the_way_out() {
        assert!(rerun_refusal(RerunGuard::Proceed, "host-a", None).is_none());
        let live = rerun_refusal(RerunGuard::LiveSr, "host-a", None).expect("refused");
        let text = format!("{live} {live:?}");
        assert!(text.contains("nothing was changed"), "{text}");
        assert!(text.contains("replace-backing"), "{text}");
        assert!(text.contains("twinstor status"), "{text}");
        let unknown = rerun_refusal(RerunGuard::PeerUnknown, "host-a", None).expect("refused");
        let text = format!("{unknown} {unknown:?}");
        assert!(text.contains("nothing was changed"), "{text}");
        assert!(text.contains("replace-backing"), "{text}");
        let only = rerun_refusal(RerunGuard::OnlyCurrentCopy, "host-a", None).expect("refused");
        let text = format!("{only} {only:?}");
        assert!(text.contains("only current copy"), "{text}");
        assert!(text.contains("host-a"), "{text}");
        // A status that could not be read is named as such, not as a peer
        // copy that is not current.
        let unread = rerun_refusal(
            RerunGuard::PeerUnknown,
            "host-a",
            Some("drbdadm status twinstor-data: exit Some(10)"),
        )
        .expect("refused");
        let text = format!("{unread} {unread:?}");
        assert!(text.contains("could not be read"), "{text}");
        assert!(text.contains("exit Some(10)"), "{text}");
        assert!(!text.contains("cannot see"), "{text}");
    }

    /// A rebuild of a healthy, Connected pair: the peer's DRBD port does not
    /// answer (DRBD listens only while connecting), and the Connected,
    /// UpToDate view proves the peer's copy instead. The probe is not run.
    #[tokio::test]
    async fn a_rebuild_of_a_connected_pair_needs_no_port_answer() {
        let probe_ran = std::sync::atomic::AtomicBool::new(false);
        let probe = async {
            probe_ran.store(true, std::sync::atomic::Ordering::SeqCst);
            false
        };
        assert!(rebuild_peer_proven(true, true, probe).await);
        assert!(!probe_ran.load(std::sync::atomic::Ordering::SeqCst));
        // Not Connected, or the peer not UpToDate: the port must answer.
        assert!(!rebuild_peer_proven(true, false, async { false }).await);
        assert!(!rebuild_peer_proven(false, true, async { false }).await);
        assert!(rebuild_peer_proven(false, false, async { true }).await);
    }

    #[test]
    fn a_failure_after_the_first_change_says_how_to_resume() {
        let e = part_way_failure(anyhow::anyhow!("wipefs failed"), true, false);
        let g = e
            .downcast_ref::<crate::render::CliError>()
            .expect("guidance attached");
        let text = format!("{g:?}");
        assert!(text.contains("twinstor setup"), "{text}");
        assert!(text.contains("twinstor uninstall"), "{text}");
        assert!(e.chain().any(|c| c.to_string() == "wipefs failed"));
        // Before any change, the error stays as it is.
        let e = part_way_failure(anyhow::anyhow!("bad flag"), false, false);
        assert!(e.downcast_ref::<crate::render::CliError>().is_none());
        // An error with its own guidance keeps it.
        let own: anyhow::Error = crate::render::CliError::new("refused", "do this").into();
        let e = part_way_failure(own, true, true);
        assert_eq!(e.to_string(), "refused");
        // A failure while setup holds the service stopped says how to start it.
        let e = part_way_failure(anyhow::anyhow!("wipefs failed"), true, true);
        let text = format!("{:?}", e.downcast_ref::<crate::render::CliError>().unwrap());
        assert!(text.contains("systemctl start twinstor"), "{text}");
    }

    #[test]
    fn a_resource_that_stays_up_leaves_the_service_running() {
        let msg = |a, r| format!("{:?}", down_refused(a, r, false));
        assert!(msg(true, true).contains("started again"));
        assert!(msg(true, false).contains("systemctl start twinstor"));
        assert!(!msg(false, false).contains("systemctl start"));
        assert!(msg(false, false).contains("Nothing was erased"));
        assert!(msg(true, true).contains("if VMs on this host use the TwinStor SR"));
    }

    /// A down refused because this host's own target holds the device (the
    /// opener DRBD listed on a test pool): the hint names the target and
    /// taking the pair out of service, not moving guests.
    #[test]
    fn a_down_held_by_the_own_target_says_the_pair_is_in_service() {
        let err = "drbdadm down twinstor-data: exit Some(11): twinstor-data: State change \
                   failed: (-12) Device is held open by someone\nadditional info from kernel:\n\
                   failed to demote\n/dev/drbd0 open_ro_cnt:0, open_rw_cnt:1; list of openers \
                   follows\ndrbd0 opened by targetcli (pid 916270) at 2026-12-26 14:33:50.975";
        assert!(held_by_own_target(err));
        assert!(!held_by_own_target("drbd0 opened by tapdisk (pid 4242)"));
        let t = format!("{:?}", down_refused(true, true, true));
        assert!(
            t.contains("this host's own TwinStor iSCSI target holds"),
            "{t}"
        );
        assert!(t.contains("because the pair is in service"), "{t}");
        assert!(
            t.contains("setup cannot rebuild a host while the pair is in service"),
            "{t}"
        );
        assert!(t.contains("nothing was erased"), "{t}");
        assert!(t.contains("`twinstor replace-backing <new-device>`"), "{t}");
        assert!(
            t.contains("only gives up this host's copy in a split-brain"),
            "{t}"
        );
        // The reinstall only as such, with its cost, never as the way on.
        assert!(
            t.contains(
                "A full reinstall of the pair is `twinstor uninstall` on both hosts, which \
                        removes the TwinStor SR"
            ),
            "{t}"
        );
        assert!(!t.contains("then `twinstor setup`"), "{t}");
        assert!(!t.contains("if VMs on this host use"), "{t}");
        assert!(t.contains("started again"), "{t}");
    }

    #[test]
    fn full_copy_estimates_read_naturally() {
        // 500 GB at 1 Gb/s: about 83 min at 80 % of the link.
        assert_eq!(
            full_copy_estimate(500_000_000_000, 1000),
            "about 1 h 24 min"
        );
        assert_eq!(full_copy_estimate(1_000_000_000, 10_000), "about 1 min");
        assert_eq!(full_copy_estimate(3_600_000_000_000, 10_000), "about 1 h");
        // An unknown speed reported as 0 does not divide by zero.
        assert!(full_copy_estimate(1, 0).starts_with("about"));
    }

    #[test]
    fn the_wait_timeout_says_what_happens_next() {
        let t = peer_wait_timeout_text("host-b", PEER_WAIT_SECS, Some(500_000_000_000), Some(1000));
        assert!(t.contains("within 30 minutes"), "{t}");
        assert!(t.contains("serves alone"), "{t}");
        assert!(t.contains("500 GB at 1000 Mb/s"), "{t}");
        let t = peer_wait_timeout_text("host-b", PEER_WAIT_SECS, None, Some(1000));
        assert!(t.contains("hours for large disks"), "{t}");
    }

    #[test]
    fn the_second_host_must_follow_the_first_hosts_topology() {
        let d: IpAddr = "10.99.99.1".parse().unwrap();
        let other: IpAddr = "10.99.99.5".parse().unwrap();
        let e = topology_mismatch(true, Some(d), None, "host-a").expect("refused");
        assert!(format!("{e:?}").contains("--direct-ip 10.99.99.1"), "{e:?}");
        assert!(topology_mismatch(false, None, Some(d), "host-a").is_some());
        assert!(topology_mismatch(true, Some(d), Some(other), "host-a").is_some());
        assert!(topology_mismatch(true, Some(d), Some(d), "host-a").is_none());
        assert!(topology_mismatch(false, None, None, "host-a").is_none());
        // A first node that published no direct-link address: any is taken.
        assert!(topology_mismatch(true, None, Some(other), "host-a").is_none());
    }

    #[test]
    fn the_flag_path_confirms_before_erasing() {
        assert_eq!(confirmation(true, false, false), Confirmation::Given);
        assert_eq!(confirmation(false, true, false), Confirmation::Given);
        assert_eq!(confirmation(false, false, true), Confirmation::Ask);
        assert_eq!(confirmation(false, false, false), Confirmation::Refuse);
    }

    fn params(direct: Option<&str>, chap: Option<&str>) -> SetupParams {
        SetupParams {
            peer_ip: "192.0.2.12".parse().unwrap(),
            backing_device: Some("/dev/disk/by-id/wwn-0x5000".into()),
            local_ip: None,
            drbd_port: None,
            full_sync: false,
            chap_password: chap.map(String::from),
            ping_targets: vec!["192.0.2.250".parse().unwrap()],
            client_probes: vec!["192.0.2.10".parse().unwrap()],
            direct_ip: direct.map(|d| d.parse().unwrap()),
            allow_separate_replication_network: false,
            allow_no_tiebreaker: false,
            allow_silent_client_network: false,
            from_wizard: true,
            yes: true,
            force_device: false,
        }
    }

    #[test]
    fn setup_refuses_a_silent_client_network_unless_told_to_go_on() {
        assert_eq!(client_net_gate(true, false, false), ClientNetGate::Proceed);
        assert_eq!(client_net_gate(true, true, true), ClientNetGate::Proceed);
        assert_eq!(client_net_gate(false, false, false), ClientNetGate::Refuse);
        assert_eq!(
            super::client_net_gate(false, true, false),
            super::ClientNetGate::Warn
        );
        // A rebuild of a pool in service follows the pool, with the warning.
        assert_eq!(client_net_gate(false, false, true), ClientNetGate::Warn);
        let gw = silent_client_network_refusal(Some("192.0.2.1"), "");
        assert!(gw.contains("the default gateway (192.0.2.1) does not answer ping"));
        assert!(gw.contains("--client-probe") && gw.contains("--allow-silent-client-network"));
        let both = silent_client_network_refusal(Some("192.0.2.1"), "192.0.2.10");
        assert!(both.contains("nor the client probe (192.0.2.10) answers ping"));
        let none = silent_client_network_refusal(None, "");
        assert!(none.contains("no default gateway and no client probe"));
    }

    #[test]
    fn the_override_is_repeated_in_both_printed_commands() {
        let mut p = params(None, None);
        p.allow_silent_client_network = true;
        assert!(equivalent_command(&p).ends_with(" --allow-silent-client-network --yes"));
        let cmd = peer_setup_command(
            "192.0.2.11".parse().unwrap(),
            "pw",
            &[],
            &[],
            None,
            PeerCommandFlags {
                silent_client_network: true,
                ..Default::default()
            },
        );
        assert!(cmd.ends_with(" --allow-silent-client-network"), "{cmd}");
        assert!(!equivalent_command(&params(None, None)).contains("--allow-silent-client-network"));
    }

    #[test]
    fn the_equivalent_command_repeats_every_choice() {
        assert_eq!(
            equivalent_command(&params(Some("10.99.99.2"), None)),
            "twinstor setup --peer-ip 192.0.2.12 --backing-device /dev/disk/by-id/wwn-0x5000 \
             --direct-ip 10.99.99.2 --ping-target 192.0.2.250 --client-probe 192.0.2.10 --yes"
        );
        let mut p = params(None, Some("Xy12"));
        p.full_sync = true;
        p.drbd_port = Some(7790);
        p.allow_no_tiebreaker = true;
        assert_eq!(
            equivalent_command(&p),
            "twinstor setup --peer-ip 192.0.2.12 --backing-device /dev/disk/by-id/wwn-0x5000 \
             --ping-target 192.0.2.250 --client-probe 192.0.2.10 --drbd-port 7790 --full-sync \
             --chap-password \
             '<the CHAP password the first host printed>' --allow-no-tiebreaker --yes"
        );
        assert!(
            !equivalent_command(&p).contains("Xy12"),
            "never the password itself"
        );
        // A fate-shared layout kept by explicit choice is repeated too, and
        // the flag means nothing next to a direct link.
        let mut p = params(None, None);
        p.allow_separate_replication_network = true;
        assert!(equivalent_command(&p).contains(" --allow-separate-replication-network "));
        let mut p = params(Some("10.99.99.2"), None);
        p.allow_separate_replication_network = true;
        assert!(!equivalent_command(&p).contains("--allow-separate"));
    }

    #[test]
    fn the_peer_command_carries_the_client_probes() {
        let local: IpAddr = "192.0.2.1".parse().unwrap();
        let probes: Vec<std::net::Ipv4Addr> =
            vec!["192.0.2.10".parse().unwrap(), "192.0.2.11".parse().unwrap()];
        let cmd = peer_setup_command(
            local,
            "Xy12",
            &[],
            &probes,
            None,
            PeerCommandFlags {
                full_sync: false,
                separate_network: false,
                no_tiebreaker: false,
                silent_client_network: false,
            },
        );
        assert!(cmd.contains(" --client-probe 192.0.2.10 --client-probe 192.0.2.11"));
        let none = peer_setup_command(
            local,
            "Xy12",
            &[],
            &[],
            None,
            PeerCommandFlags {
                full_sync: false,
                separate_network: false,
                no_tiebreaker: false,
                silent_client_network: false,
            },
        );
        assert!(!none.contains("--client-probe"));
    }

    #[test]
    fn the_second_host_command_carries_every_choice_it_would_refuse_without() {
        let local: IpAddr = "192.0.2.11".parse().unwrap();
        let targets: Vec<IpAddr> = vec!["192.0.2.250".parse().unwrap()];
        // Fate-shared, nothing special.
        assert_eq!(
            peer_setup_command(
                local,
                "Xy12",
                &targets,
                &[],
                None,
                PeerCommandFlags {
                    full_sync: false,
                    separate_network: false,
                    no_tiebreaker: false,
                    silent_client_network: false,
                }
            ),
            "twinstor setup --peer-ip 192.0.2.11 --chap-password Xy12 --ping-target 192.0.2.250"
        );
        // The override is repeated whenever it was given, whatever this
        // host's routes said.
        assert_eq!(
            peer_setup_command(
                local,
                "Xy12",
                &targets,
                &[],
                None,
                PeerCommandFlags {
                    full_sync: true,
                    separate_network: true,
                    no_tiebreaker: true,
                    silent_client_network: false,
                }
            ),
            "twinstor setup --peer-ip 192.0.2.11 --chap-password Xy12 --full-sync \
             --ping-target 192.0.2.250 --allow-separate-replication-network \
             --allow-no-tiebreaker"
        );
        // Arbitrated: this host's end of the direct link, and no override.
        let direct: IpAddr = "10.99.99.1".parse().unwrap();
        let cmd = peer_setup_command(
            local,
            "Xy12",
            &[],
            &[],
            Some(direct),
            PeerCommandFlags {
                full_sync: false,
                separate_network: true,
                no_tiebreaker: false,
                silent_client_network: false,
            },
        );
        assert_eq!(
            cmd,
            "twinstor setup --peer-ip 192.0.2.11 --chap-password Xy12 --direct-ip 10.99.99.1"
        );
    }

    #[test]
    fn a_mode_decided_before_this_run_is_followed() {
        use crate::layout::Decided;
        // The first host published fate-shared: this is the second host.
        assert_eq!(
            layout_decided(Some(false), false, "host-a"),
            Some(Decided::FirstHost("host-a".to_string()))
        );
        assert_eq!(
            layout_decided(Some(false), true, "host-a"),
            Some(Decided::FirstHost("host-a".to_string()))
        );
        // A pool in service, rebuilt on one host.
        assert_eq!(
            layout_decided(None, true, "host-a"),
            Some(Decided::LivePool)
        );
        // The first host of a new pool decides here.
        assert_eq!(layout_decided(None, false, "host-a"), None);
        assert_eq!(layout_decided(Some(true), false, "host-a"), None);
    }
}
