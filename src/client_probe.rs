//! The client-network probe: the always-on addresses that stand for "this
//! host still reaches the client network" beside the default gateway.
//!
//! The daemon reads the client network from the default gateway. A gateway
//! that drops ICMP echo from the hosts never answers, so every check built
//! on that reading is blind. The probe gives those checks an address that
//! does answer. It is not a ping target: a ping target only has to tell
//! which host is cut off, while a probe must sit on the client network
//! itself (directly connected on the default route's device, on a device
//! outside the pool), because a host that reaches it is taken to reach its
//! clients.
//!
//! The two hosts must hold the same list. Each host serves its list with
//! its reading on the direct link, and a host acts on the other's reading
//! only when the list served is its own (`peer_reading`). A host with a
//! different list, with none, or running a version that predates the probe
//! therefore reads as "unknown", which never forms a whole-switch hold and
//! never stops a host.
//!
//! One rule covers every decision: with a probe set, a host whose reading
//! has not answered since it booted decides nothing about isolation
//! (`own_reading_counts`). The watch state (`Watch`) keeps the list in
//! force, what it has confirmed, and what is served, so the three always
//! move together.

use std::net::Ipv4Addr;

/// One IPv4 address per line, `#` comments. Read by the daemon on every
/// probe and by the fence-peer handler at fence time, so a change needs no
/// restart.
pub const CLIENT_PROBE_PATH: &str = "/etc/twinstor/client-probe";

/// More addresses add nothing: any one that answers is enough.
pub const MAX_PROBES: usize = 3;

/// Lines read from the file. The fence-peer handler reads it with I/O
/// frozen, so the work a file can cost is bounded; the two parsers stop at
/// the same line.
pub const MAX_LINES: usize = 64;

/// Longer than any address with blanks around it: such a line is ignored
/// without being looked at further, for the same reason.
pub const MAX_ENTRY_LEN: usize = 256;

/// The probe addresses in `text`: one per line, at most `MAX_PROBES`
/// distinct ones from the first `MAX_LINES` lines. A line counts when,
/// after its `#` comment and the blanks around it (space, tab, carriage
/// return) are dropped, it is exactly an IPv4 address in plain dotted
/// decimal. Anything else makes the line ignored, so a malformed file reads
/// as fewer probes or none, never as something to ping. A file holding a
/// NUL byte is no list at all. The fence-peer handler parses the same file
/// in shell and must give the same list.
pub fn parse(text: &str) -> Vec<Ipv4Addr> {
    let mut probes: Vec<Ipv4Addr> = Vec::new();
    // Shells disagree on a NUL inside a line (bash 4.2, dom0's, cuts the
    // line there, later ones drop the byte), so the handler could read
    // another address than this: such a file is refused on both sides.
    if text.contains('\0') {
        return probes;
    }
    for line in text.split('\n').take(MAX_LINES) {
        let entry = line.split('#').next().unwrap_or("");
        if entry.len() > MAX_ENTRY_LEN {
            continue;
        }
        let entry = entry.trim_matches([' ', '\t', '\r']);
        if let Ok(ip) = entry.parse::<Ipv4Addr>()
            && !probes.contains(&ip)
            && probes.len() < MAX_PROBES
        {
            probes.push(ip);
        }
    }
    probes
}

/// The list typed at the wizard's question: addresses separated by commas
/// or spaces, each once. The error is the first entry that is not an IPv4
/// address.
pub fn parse_answer(answer: &str) -> Result<Vec<Ipv4Addr>, String> {
    let mut probes: Vec<Ipv4Addr> = Vec::new();
    for entry in answer.split([',', ' ', '\t']).filter(|e| !e.is_empty()) {
        let ip: Ipv4Addr = entry.parse().map_err(|_| entry.to_string())?;
        if !probes.contains(&ip) {
            probes.push(ip);
        }
    }
    Ok(probes)
}

/// The list a host ends up with at setup: the first host's when there is
/// one (the handoff), else the one given. A list given on the second host
/// that differs from the first host's is refused: the two must match, and
/// nothing is guessed about which one is meant.
pub fn resolve_at_setup(
    given: &[Ipv4Addr],
    inherited: Option<&[Ipv4Addr]>,
    peer: &str,
) -> Result<Vec<Ipv4Addr>, String> {
    match inherited {
        None => Ok(given.to_vec()),
        Some(first) if given.is_empty() || canonical(given) == canonical(first) => {
            Ok(first.to_vec())
        }
        Some(first) => Err(format!(
            "--client-probe ({}) differs from the list {peer} was set up with ({}). Both hosts \
             must hold the same list. Run setup without --client-probe to take that list, then \
             change it on both hosts with `twinstor client-probe set`.",
            shown(given),
            shown(first)
        )),
    }
}

/// The list as an operator reads it; "none" when empty.
pub fn shown(probes: &[Ipv4Addr]) -> String {
    if probes.is_empty() {
        "none".to_string()
    } else {
        canonical(probes).replace(',', ", ")
    }
}

/// The file content for `probes`.
pub fn render(probes: &[Ipv4Addr]) -> String {
    let mut out = String::from(
        "# Addresses that stand for the client network beside the default gateway.\n\
         # Managed by `twinstor client-probe`; keep the same list on both hosts.\n",
    );
    for p in probes {
        out.push_str(&format!("{p}\n"));
    }
    out
}

/// One read of the file: the list, an empty one when there is no file. An
/// error when the file exists and cannot be read, which says nothing about
/// the list. Bytes that are not text spoil their own line only, as they do
/// for the handler.
pub fn read_file() -> Result<Vec<Ipv4Addr>, std::io::ErrorKind> {
    match std::fs::read(CLIENT_PROBE_PATH) {
        Ok(bytes) => Ok(parse(&String::from_utf8_lossy(&bytes))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.kind()),
    }
}

/// The list in this host's file, for the commands (status, doctor, setup,
/// `client-probe`). Empty when none is set or the file cannot be read, and
/// in unit tests.
pub fn local() -> Vec<Ipv4Addr> {
    if cfg!(test) {
        return Vec::new();
    }
    read_file().unwrap_or_default()
}

/// The list in force in the daemon: the one its watch last adopted
/// (`Watch::read`). Every reader in the daemon uses this one and not the
/// file, so the pings, the reading served to the peer and the reading asked
/// of the peer never belong to two different lists.
static IN_FORCE: std::sync::Mutex<Vec<Ipv4Addr>> = std::sync::Mutex::new(Vec::new());

pub fn in_force() -> Vec<Ipv4Addr> {
    IN_FORCE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn set_in_force(list: &[Ipv4Addr]) {
    *IN_FORCE.lock().unwrap_or_else(|e| e.into_inner()) = list.to_vec();
}

/// The list in a form that does not depend on its order: what identifies
/// "the same probes" on the two hosts. Empty for no probe.
pub fn canonical(probes: &[Ipv4Addr]) -> String {
    let mut sorted: Vec<Ipv4Addr> = probes.to_vec();
    sorted.sort();
    sorted.dedup();
    sorted
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// A value in 0..26 derived from the list, `None` for no probe. It only
/// picks the letter served as the first byte, which keeps a version without
/// the probe from reading the byte as `1` or `0`. Whether two lists are the
/// same is decided on the lists themselves (`peer_reading`), never on this.
pub fn tag(probes: &[Ipv4Addr]) -> Option<u8> {
    if probes.is_empty() {
        return None;
    }
    // FNV-1a: stable across versions and architectures.
    let mut hash: u32 = 0x811c_9dc5;
    for b in canonical(probes).bytes() {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    Some((hash % 26) as u8)
}

/// What a host tells its peer about its own client network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Served {
    Up,
    /// Lost after it answered since boot.
    Down,
    /// Not confirmed since boot.
    Unknown,
}

/// The byte a host serves for its reading. With no probe: `1`, `0`, `?`, as
/// every version does. With a probe: a letter, lower case for up and upper
/// case for down, which a version without the probe reads as "unknown".
pub fn gateway_byte(state: Served, tag: Option<u8>) -> u8 {
    match (state, tag) {
        (Served::Unknown, _) => b'?',
        (Served::Up, None) => b'1',
        (Served::Down, None) => b'0',
        (Served::Up, Some(t)) => b'a' + t % 26,
        (Served::Down, Some(t)) => b'A' + t % 26,
    }
}

/// The start of the line a host with a probe serves after its beacon line.
/// Every reader that predates it stops at the end of the first line or at
/// its first byte, and the text carries no space and no upper-case letter,
/// so the fence-peer handler's patterns for the first line cannot match in
/// it.
pub const LIST_LINE_PREFIX: &str = "probe=";

/// The second line served for `probes`; empty with no probe, so a host
/// without one serves exactly what every version does.
pub fn list_line(probes: &[Ipv4Addr]) -> String {
    if probes.is_empty() {
        String::new()
    } else {
        format!("{LIST_LINE_PREFIX}{}\n", canonical(probes))
    }
}

/// What a peer served: its first byte, and the list of its second line
/// (`None` when it served none: no probe, or a version without it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerReply {
    pub byte: u8,
    pub list: Option<String>,
}

/// Read a whole reply. `None` for an empty one. The list line counts only
/// with the newline that ends it: a reply cut short could otherwise end on
/// a list that is a prefix of the one served.
pub fn parse_reply(bytes: &[u8]) -> Option<PeerReply> {
    let byte = *bytes.first()?;
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.split('\n');
    let _first = lines.next();
    let second = lines.next();
    let ended = lines.next().is_some();
    let list = second
        .filter(|_| ended)
        .and_then(|l| l.strip_prefix(LIST_LINE_PREFIX))
        .map(|l| l.trim_end().to_string());
    Some(PeerReply { byte, list })
}

/// The peer's reading as far as a host holding `local` may act on it. With
/// no probe here: `1` and `0`, as every version reads them. With a probe:
/// only when the peer served this host's own list, and the letter that goes
/// with it. Everything else is `Unknown`.
pub fn peer_reading(reply: &PeerReply, local: &[Ipv4Addr]) -> Served {
    let same_list = match &reply.list {
        None => local.is_empty(),
        Some(list) => !local.is_empty() && *list == canonical(local),
    };
    if !same_list {
        return Served::Unknown;
    }
    for state in [Served::Up, Served::Down] {
        if reply.byte == gateway_byte(state, tag(local)) {
            return state;
        }
    }
    Served::Unknown
}

/// Whether the peer holds the same probe list, from what it serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Agreement {
    /// Same list (or none on both hosts).
    Same,
    /// The peer holds this other list; empty when it serves none (it has no
    /// probe, or runs a version without it).
    Differs(String),
    /// No answer on the direct link.
    Unreachable,
}

impl Agreement {
    /// The word the daemon publishes for `twinstor status`.
    pub fn key(&self) -> &'static str {
        match self {
            Agreement::Same => "same",
            Agreement::Differs(_) => "differs",
            Agreement::Unreachable => "unreachable",
        }
    }
}

/// Compare what the peer serves with this host's list. Exact: the lists
/// themselves are compared.
pub fn agreement(reply: Option<&PeerReply>, local: &[Ipv4Addr]) -> Agreement {
    let Some(reply) = reply else {
        return Agreement::Unreachable;
    };
    let peer = reply.list.clone().unwrap_or_default();
    if peer == canonical(local) {
        Agreement::Same
    } else {
        Agreement::Differs(peer)
    }
}

/// Whether this host's own "client network down" may count in a decision
/// about isolation: the whole-switch hold, the stop of an isolated pool
/// member, the stop of an isolated pool master. With a probe set the
/// reading must have answered since boot. Before that this host cannot
/// tell a cut from a list that never answers from here, and it serves
/// "unknown" to its peer, which therefore decides nothing with it either.
/// Without a probe nothing changes.
pub fn own_reading_counts(probe_set: bool, answered_since_boot: bool) -> bool {
    !probe_set || answered_since_boot
}

/// Which marker records "answered since boot" for a list. The gateway alone
/// keeps the marker every version uses, with its meaning: the gateway has
/// answered since boot. A probe list has its own, so a version without the
/// probe never takes a probe's answer for the gateway's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Marker {
    Gateway,
    /// With the list it was written for.
    Probes(String),
}

/// The client-network watch: the list in force, a different list read once
/// and not yet in force, and whether the reading of the list in force has
/// answered since boot. Its three steps are the only way these change.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Watch {
    pub list: Vec<Ipv4Addr>,
    pub pending: Option<Vec<Ipv4Addr>>,
    pub answered: bool,
}

impl Watch {
    /// At daemon start: the list in the file, and what the markers say it
    /// confirmed earlier this boot. `gateway_marker` is whether the gateway
    /// marker exists; `probe_marker` is the content of the probe marker. A
    /// marker counts only for the list it belongs to.
    pub fn start(list: Vec<Ipv4Addr>, gateway_marker: bool, probe_marker: Option<&str>) -> Watch {
        let answered = if list.is_empty() {
            gateway_marker
        } else {
            probe_marker.map(str::trim) == Some(canonical(&list).as_str())
        };
        Watch {
            list,
            pending: None,
            answered,
        }
    }

    /// One read of the file. Returns whether the list in force changed. A
    /// different list comes into force only when two reads in a row give
    /// it: a file caught half-written by a hand edit reads as another list
    /// once, and must not restart the confirmation in the middle of an
    /// outage. A failed read changes nothing. A change starts from "not
    /// confirmed": what the old addresses confirmed says nothing about the
    /// new ones.
    pub fn read(&mut self, read: Result<Vec<Ipv4Addr>, std::io::ErrorKind>) -> bool {
        let Ok(now) = read else {
            return false;
        };
        if canonical(&now) == canonical(&self.list) {
            self.pending = None;
            return false;
        }
        if self.pending.as_deref().map(canonical) == Some(canonical(&now)) {
            self.list = now;
            self.pending = None;
            self.answered = false;
            return true;
        }
        self.pending = Some(now);
        false
    }

    /// One reading of the list in force. Returns what to serve: "down" only
    /// after it has answered since boot.
    pub fn observe(&mut self, ok: bool) -> Served {
        if ok {
            self.answered = true;
            Served::Up
        } else if self.answered {
            Served::Down
        } else {
            Served::Unknown
        }
    }

    /// The marker that records `answered` for the list in force.
    pub fn marker(&self) -> Marker {
        if self.list.is_empty() {
            Marker::Gateway
        } else {
            Marker::Probes(canonical(&self.list))
        }
    }
}

/// What to print about the peer's list: whether it is a warning, and the
/// text. `None` for `agreement`: the pool has no direct link to learn it on.
pub fn agreement_text(
    agreement: Option<&Agreement>,
    local: &[Ipv4Addr],
    peer: &str,
) -> (bool, String) {
    match agreement {
        Some(Agreement::Same) if local.is_empty() => {
            (false, format!("{peer} has no client probe either"))
        }
        Some(Agreement::Same) => (false, format!("{peer} holds the same list")),
        Some(Agreement::Differs(list)) => {
            let theirs = if list.is_empty() {
                format!("{peer} holds no client probe (or runs a TwinStor version without it)")
            } else {
                format!("{peer} holds another list ({})", list.replace(',', ", "))
            };
            (
                true,
                format!(
                    "{theirs}. Until both hosts hold the same list, neither acts on the \
                     other's reading: no hold through a switch outage, and a pool member that \
                     loses its switch link is not stopped. The pool master still decides its \
                     own isolation on its own reading. Set the same list on both with \
                     `twinstor client-probe set`, on the pool master first when the old list \
                     no longer answers."
                ),
            )
        }
        Some(Agreement::Unreachable) => (
            false,
            format!("{peer} does not answer on the direct link, so its list cannot be compared"),
        ),
        None => (
            false,
            format!(
                "not compared with {peer}: the hosts exchange the list over a direct link, \
                 which this pool does not have. Check `twinstor client-probe show` there."
            ),
        ),
    }
}

/// Whether the peer holds this host's list, asked on the direct link.
/// `None` on a pool without one (fate-shared).
pub async fn peer_agreement() -> Option<Agreement> {
    let text = tokio::fs::read_to_string(crate::setup::DIRECT_PEER_PATH)
        .await
        .ok()?;
    let peer_dl = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))?;
    let reply = crate::peer_signal::peer_reply(peer_dl).await;
    Some(agreement(reply.as_ref(), &local()))
}

/// The addresses in `xe pif-list params=IP --minimal` output: every address
/// of every host of the pool.
pub fn parse_pif_ips(text: &str) -> Vec<std::net::IpAddr> {
    text.split([',', '\n'])
        .filter_map(|t| t.trim().parse().ok())
        .collect()
}

/// The hardware addresses in `xe vif-list params=MAC --minimal` output, in
/// lower case: every virtual interface of every VM of the pool.
pub fn parse_macs(text: &str) -> Vec<String> {
    text.split([',', '\n'])
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| t.len() == 17 && t.bytes().filter(|b| *b == b':').count() == 5)
        .collect()
}

/// The hardware address in `ip neigh show <address>` output, in lower case.
pub fn neigh_mac(text: &str) -> Option<String> {
    text.split_whitespace()
        .skip_while(|w| *w != "lladdr")
        .nth(1)
        .map(str::to_ascii_lowercase)
}

/// What a probe must not be, from the pool database: an address of either
/// host or of the direct link, or a VM of the pool.
pub struct PoolFacts {
    pub host_addresses: Vec<std::net::IpAddr>,
    pub vif_macs: Vec<String>,
}

/// Read `PoolFacts`. An error when the pool database cannot be read: a
/// probe that is in fact the other host's address would make this host read
/// the other's death as its own isolation, and a probe that is a VM of the
/// pool answers from inside a host that is cut off. So nothing is accepted
/// unchecked.
pub async fn pool_facts() -> Result<PoolFacts, String> {
    let pifs = crate::cmd::cmd_output_for("xe", &["pif-list", "params=IP", "--minimal"], 20)
        .await
        .map_err(|e| format!("cannot list the addresses of the pool's hosts: {e}"))?;
    let vifs = crate::cmd::cmd_output_for("xe", &["vif-list", "params=MAC", "--minimal"], 20)
        .await
        .map_err(|e| format!("cannot list the network interfaces of the pool's VMs: {e}"))?;
    let mut host_addresses = parse_pif_ips(&pifs);
    if let Ok(text) = tokio::fs::read_to_string(crate::setup::DIRECT_PEER_PATH).await {
        host_addresses.extend(text.lines().filter_map(|l| {
            l.split('#')
                .next()
                .unwrap_or("")
                .trim()
                .parse::<std::net::IpAddr>()
                .ok()
        }));
    }
    Ok(PoolFacts {
        host_addresses,
        vif_macs: parse_macs(&vifs),
    })
}

/// Why a client probe list is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    TooMany,
    /// The pool database did not answer, so nothing could be checked.
    PoolUnreadable(String),
    /// One address cannot stand for the client network.
    Address {
        probe: Ipv4Addr,
        why: String,
    },
}

impl Refusal {
    pub fn text(&self) -> String {
        match self {
            Refusal::TooMany => format!("at most {MAX_PROBES} client probe addresses"),
            Refusal::PoolUnreadable(why) => {
                format!("the client probe cannot be checked: {why}")
            }
            Refusal::Address { probe, why } => {
                format!("{probe} cannot stand for the client network: {why}")
            }
        }
    }

    /// What to do about it; each refusal has its own.
    pub fn hint(&self) -> String {
        match self {
            Refusal::TooMany => format!("name at most {MAX_PROBES} addresses"),
            Refusal::PoolUnreadable(_) => {
                "the pool database did not answer; run the command again when `xe host-list` \
                 works"
                    .to_string()
            }
            Refusal::Address { .. } => {
                format!("name an always-on address on the gateway's network. {PROBE_REQUIREMENT}")
            }
        }
    }
}

/// Check every address of a new list (`state_machine::check_client_probe`).
/// `also_excluded` adds addresses the caller knows belong to a host (the
/// peer addresses given to setup).
pub async fn validate(
    probes: &[Ipv4Addr],
    also_excluded: &[std::net::IpAddr],
) -> Result<(), Refusal> {
    validate_in(probes, pool_facts().await, also_excluded).await
}

/// `validate` with the pool's facts as read. When they could not be read,
/// every list is refused before anything is pinged: a probe that is in fact
/// a host's address or a VM of the pool must never be accepted unchecked.
pub async fn validate_in(
    probes: &[Ipv4Addr],
    pool: Result<PoolFacts, String>,
    also_excluded: &[std::net::IpAddr],
) -> Result<(), Refusal> {
    if probes.len() > MAX_PROBES {
        return Err(Refusal::TooMany);
    }
    let mut pool = pool.map_err(Refusal::PoolUnreadable)?;
    pool.host_addresses.extend_from_slice(also_excluded);
    for p in probes {
        crate::state_machine::check_client_probe(*p, &pool)
            .await
            .map_err(|why| Refusal::Address { probe: *p, why })?;
    }
    Ok(())
}

/// What the stored list looks like from this host now: for each address,
/// `None` when it passes the check a new list gets, else why not. With
/// `pool` unreadable only the ping is checked, and the second value says
/// so.
pub async fn check_stored(probes: &[Ipv4Addr]) -> (Vec<(Ipv4Addr, Option<String>)>, bool) {
    let pool = pool_facts().await.ok();
    let mut out = Vec::new();
    for p in probes {
        let why = match &pool {
            Some(pool) => crate::state_machine::check_client_probe(*p, pool)
                .await
                .err(),
            None if crate::state_machine::client_probe_answers(*p).await => None,
            None => Some(crate::state_machine::PROBE_SILENT_WHY.to_string()),
        };
        out.push((*p, why));
    }
    (out, pool.is_some())
}

/// Write this host's list; an empty one removes the file. The file is
/// replaced in one step (`cli::write_atomic`), so the daemon and the
/// fence-peer handler, which read it each time, never see half of it.
/// Nothing is restarted.
pub async fn store(probes: &[Ipv4Addr]) -> anyhow::Result<()> {
    store_at(std::path::Path::new(CLIENT_PROBE_PATH), probes).await
}

async fn store_at(path: &std::path::Path, probes: &[Ipv4Addr]) -> anyhow::Result<()> {
    if probes.is_empty() {
        match tokio::fs::remove_file(path).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        // The removal itself, so it survives a power cut.
        if let Some(dir) = path.parent()
            && let Ok(dir) = std::fs::File::open(dir)
        {
            let _ = dir.sync_all();
        }
        return Ok(());
    }
    crate::cli::write_atomic(path, render(probes).as_bytes()).await?;
    // Read by the handler and the daemon, never secret.
    use std::os::unix::fs::PermissionsExt;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).await?;
    Ok(())
}

/// The name `store` writes under before the rename, for uninstall.
pub fn temp_path() -> String {
    let path = std::path::Path::new(CLIENT_PROBE_PATH);
    format!(
        "{}/.{}.tmp",
        path.parent()
            .map(|d| d.display().to_string())
            .unwrap_or_default(),
        path.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    )
}

/// The status line for client probes that do not answer while the client
/// network still reads as reachable (the gateway or another probe answers):
/// nothing is degraded, but such a probe no longer stands for the client
/// network, and one that stays silent is a list to fix.
pub fn silent_probe_status_text(silent: &[Ipv4Addr]) -> String {
    let list: Vec<String> = silent.iter().map(|p| p.to_string()).collect();
    let (what, verb) = if silent.len() == 1 {
        ("client probe", "does")
    } else {
        ("client probes", "do")
    };
    format!(
        "{what} {} {verb} not answer ping (the client network still answers through the \
         others); fix the address or clear it: `twinstor client-probe show`",
        list.join(", ")
    )
}

/// What to tell the operator after a change on this host: when it takes
/// effect, and that the other host needs the same.
pub fn after_change_note(
    arbitrated: bool,
    peer: &str,
    daemon_running: bool,
    peer_holds_same: bool,
) -> String {
    let both = if peer_holds_same {
        format!(
            "{peer} already holds the same list: both hosts read the client network the same way."
        )
    } else if arbitrated {
        format!(
            "If not already done, run the same command on {peer}. Until both hosts hold the same \
             list, neither acts \
             on the other's reading: no hold through a switch outage, and a pool member that \
             loses its switch link is not stopped. The pool master still decides its own \
             isolation on its own reading, so when the old list no longer answers, set the new \
             one on the pool master first."
        )
    } else {
        format!(
            "If not already done, run the same command on {peer}, so that both hosts read the \
             client network the same way."
        )
    };
    let when = if daemon_running {
        "The daemon takes it up within about a minute or two (its next client-network \
         pings); no restart is needed, and `twinstor status` shows it then."
    } else {
        "The daemon is not running on this host: it reads the list when it starts."
    };
    format!("{when}\n{both}")
}

/// What a client probe must be. A management card and a VM of another pool
/// cannot be told from any other device, so this is said wherever an
/// address is asked for; a VM of this pool is also refused by the check.
pub const PROBE_REQUIREMENT: &str = "It must be a physical device outside the pool: not a host, not a host's management card \
     (iDRAC, iLO, IPMI), not a VM running on this pool (the management appliance included).";

/// Which device to choose, and what happens when every address falls
/// silent with the gateway.
pub fn probe_advice(arbitrated: bool) -> &'static str {
    if arbitrated {
        "Prefer the switch both hosts are plugged into, and give two addresses if you can. If \
         every address and the gateway stop answering on both hosts, they read a switch \
         outage: pool HA is paused once its own daemons stop hearing each other too, and stays \
         armed while they still do."
    } else {
        "Prefer the switch both hosts are plugged into, and give two addresses if you can. If \
         every address and the gateway stop answering, a host that comes back disabled after a \
         failure is not enabled again until one answers."
    }
}

/// What a list of one address costs: behind a gateway that does not answer,
/// that one device is all the hosts read the client network from.
pub fn single_probe_cost(arbitrated: bool) -> &'static str {
    if arbitrated {
        "With one address only, if that device is off, both hosts read a switch outage until it \
         is back, and pool HA is paused if a real switch outage follows (its daemons stop \
         hearing each other). Give two addresses if you can."
    } else {
        "With one address only, if that device is off, a host that comes back disabled after a \
         failure is not enabled again until it is back. Give two addresses if you can."
    }
}

/// Fold `text` into lines of at most `width` columns, for text printed in
/// a block that is wrapped by hand.
pub fn wrapped(text: &str, width: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines.join("\n")
}

/// What the wizard says before it asks for client probes: the gateway is
/// silent, what that costs in this mode, and what can stand beside it.
pub fn wizard_question(gateway: &str, arbitrated: bool) -> String {
    [
        format!(
            "The default gateway ({gateway}) does not answer ping from this host. TwinStor \
             pings it to tell whether a host still reaches the client network. {}",
            crate::setup::gateway_silent_mode_cost(arbitrated, false)
        ),
        format!(
            "You can name always-on addresses on the gateway's network to ping beside it \
             (client probes). They are also tried first as tiebreaker. {} {PROBE_REQUIREMENT}",
            probe_advice(arbitrated)
        ),
        "Or allow ICMP echo from both hosts on the gateway and leave this empty: setup \
         checks again, and does not go on while nothing answers."
            .to_string(),
    ]
    .map(|paragraph| wrapped(&paragraph, 78))
    .join("\n")
}

/// Why a change of the list is refused while the client network does not
/// answer.
pub const CHANGE_DURING_OUTAGE: &str = "the client network answered earlier since boot and does not answer now: an outage may be \
     in progress, and changing the list now makes this host drop out of a hold in progress";

/// `twinstor client-probe`.
pub enum Action {
    Show,
    Set {
        addresses: Vec<Ipv4Addr>,
        force: bool,
    },
    Clear {
        force: bool,
    },
}

/// The addresses given to `client-probe set`: separated by spaces or
/// commas, each once.
pub fn parse_set_arguments(arguments: &[String]) -> Result<Vec<Ipv4Addr>, String> {
    let probes =
        parse_answer(&arguments.join(" ")).map_err(|bad| format!("not an IPv4 address: {bad}"))?;
    if probes.is_empty() {
        return Err("no address given".to_string());
    }
    if probes.len() > MAX_PROBES {
        return Err(Refusal::TooMany.text());
    }
    Ok(probes)
}

/// One line of `client-probe show` for a stored address.
pub fn stored_probe_line(probe: Ipv4Addr, why: Option<&str>) -> String {
    match why {
        None => format!("client probe: {probe} (answers ping)"),
        Some(why) if why == crate::state_machine::PROBE_SILENT_WHY => {
            format!("client probe: {probe} (no answer to ping)")
        }
        Some(why) => format!("client probe: {probe} (cannot stand for the client network: {why})"),
    }
}

pub async fn run(action: Action, peer: &str) -> anyhow::Result<()> {
    let arbitrated = std::path::Path::new(crate::setup::DIRECT_PEER_PATH).exists();
    let status = std::fs::read_to_string(crate::state_machine::CLIENT_NET_STATUS_PATH.as_str())
        .unwrap_or_default();
    let now = crate::heal_state::unix_now();
    let daemon_running = crate::state_machine::client_net_watch_fresh(&status, now);
    let refuse_change = |force: bool| -> anyhow::Result<()> {
        if crate::state_machine::client_probe_change_refused(
            crate::state_machine::client_net_state(&status, now),
            force,
        ) {
            return Err(crate::render::CliError::new(
                format!("not changed: {CHANGE_DURING_OUTAGE}"),
                "run the command again when the client network answers, or add --force",
            )
            .into());
        }
        Ok(())
    };
    match action {
        Action::Show => {
            let probes = local();
            if probes.is_empty() {
                println!(
                    "client probe: none (the default gateway alone stands for the client network)"
                );
            }
            let (checked, against_pool) = check_stored(&probes).await;
            for (probe, why) in &checked {
                println!("{}", stored_probe_line(*probe, why.as_deref()));
            }
            match crate::setup::detect_default_gateway().await {
                Some(gw) => {
                    let answer = if crate::setup::answers_ping(&gw).await {
                        "answers ping"
                    } else {
                        "no answer to ping"
                    };
                    println!("gateway:      {gw} ({answer})");
                }
                None => println!("gateway:      no default route on this host"),
            }
            let agreement = if arbitrated {
                peer_agreement().await
            } else {
                None
            };
            println!(
                "other host:   {}",
                agreement_text(agreement.as_ref(), &probes, peer).1
            );
            if !probes.is_empty() && !against_pool {
                println!(
                    "note:         the pool database did not answer: only the ping was checked"
                );
            }
            if probes.len() == 1 {
                println!(
                    "{}",
                    crate::render::wrap_after("note:         ", single_probe_cost(arbitrated))
                );
            }
        }
        Action::Set { addresses, force } => {
            refuse_change(force)?;
            validate(&addresses, &[])
                .await
                .map_err(|refusal| crate::render::CliError::new(refusal.text(), refusal.hint()))?;
            store(&addresses).await.map_err(|e| {
                crate::render::CliError::new(
                    format!("cannot write {CLIENT_PROBE_PATH}"),
                    "check that /etc/twinstor exists and is writable, then run the command again",
                )
                .caused_by(e)
            })?;
            println!("Client probe set on this host: {}", shown(&addresses));
            if addresses.len() == 1 {
                println!("{}", wrapped(single_probe_cost(arbitrated), 80));
            }
            let same = arbitrated && matches!(peer_agreement().await, Some(Agreement::Same));
            println!(
                "{}",
                after_change_note(arbitrated, peer, daemon_running, same)
            );
        }
        Action::Clear { force } => {
            if local().is_empty() {
                println!("No client probe is set on this host.");
                return Ok(());
            }
            refuse_change(force)?;
            store(&[]).await.map_err(|e| {
                crate::render::CliError::new(
                    format!("cannot remove {CLIENT_PROBE_PATH}"),
                    "remove the file by hand, then run `twinstor client-probe show`",
                )
                .caused_by(e)
            })?;
            println!(
                "Client probe removed on this host: the default gateway alone stands for the \
                 client network again."
            );
            // Say what that leaves when the gateway is the reason a probe
            // was set in the first place.
            if let Some(gw) = crate::setup::detect_default_gateway().await
                && !crate::setup::answers_ping(&gw).await
            {
                let extra_targets = tokio::fs::read_to_string(crate::setup::PING_TARGETS_PATH)
                    .await
                    .is_ok_and(|t| !crate::setup::parse_ping_targets(&t).is_empty());
                println!(
                    "WARNING: {} {}",
                    crate::setup::gateway_silent_text(&gw, arbitrated, !extra_targets),
                    crate::setup::GATEWAY_SILENT_REMEDY
                );
            }
            let same = arbitrated && matches!(peer_agreement().await, Some(Agreement::Same));
            println!(
                "{}",
                after_change_note(arbitrated, peer, daemon_running, same)
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_holding_a_nul_byte_is_no_list() {
        assert!(parse("192.0.2.10\n\0").is_empty());
        assert!(parse("19\x002.0.2.11\n192.0.2.10\n").is_empty());
        assert_eq!(
            parse("192.0.2.10\n192.0.2.11\n"),
            vec![Ipv4Addr::new(192, 0, 2, 10), Ipv4Addr::new(192, 0, 2, 11)]
        );
    }

    fn ip(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    fn ips(list: &[&str]) -> Vec<Ipv4Addr> {
        list.iter().map(|s| ip(s)).collect()
    }

    #[test]
    fn parse_keeps_only_valid_ipv4_lines() {
        let text = "# the firewall\n192.0.2.10\n\n  192.0.2.11  # the switch\nnas.example\n\
                    192.0.2.10\n2001:db8::1\n192.0.2.999\n$(reboot)\n192.0.2.12\n192.0.2.13\n";
        assert_eq!(
            parse(text),
            ips(&["192.0.2.10", "192.0.2.11", "192.0.2.12"])
        );
        assert!(parse("").is_empty());
        assert!(parse("not an address\n").is_empty());
        // A last line without its newline counts, CRLF and tabs are blanks.
        assert_eq!(parse("192.0.2.10"), ips(&["192.0.2.10"]));
        assert_eq!(parse("\t192.0.2.10\t\r\n"), ips(&["192.0.2.10"]));
        // Not plain dotted decimal, or blanks inside: ignored.
        for bad in [
            "192.0.2.010",
            "192.0.2.",
            ".192.0.2.1",
            "192.0.2",
            "192.0.2.1.1",
            "192.0. 2.1",
        ] {
            assert!(parse(bad).is_empty(), "{bad}");
        }
        // Duplicates and bad lines do not use up the three places.
        assert_eq!(
            parse("192.0.2.1\n192.0.2.1\nx\n192.0.2.2\n192.0.2.2\n192.0.2.3\n192.0.2.4\n"),
            ips(&["192.0.2.1", "192.0.2.2", "192.0.2.3"])
        );
        // Only the first lines are read.
        let late = format!("{}192.0.2.10\n", "# comment\n".repeat(MAX_LINES));
        assert!(parse(&late).is_empty());
        let in_time = format!("{}192.0.2.10\n", "# comment\n".repeat(MAX_LINES - 1));
        assert_eq!(parse(&in_time), ips(&["192.0.2.10"]));
        // A line that is mostly blanks is ignored past a length, whatever
        // follows its comment mark.
        let padded = |n: usize| format!("192.0.2.10{}# {}\n", " ".repeat(n), "x".repeat(400));
        assert_eq!(parse(&padded(MAX_ENTRY_LEN - 10)), ips(&["192.0.2.10"]));
        assert!(parse(&padded(MAX_ENTRY_LEN - 9)).is_empty());
        // What is written is read back.
        let probes = ips(&["192.0.2.10", "192.0.2.11"]);
        assert_eq!(parse(&render(&probes)), probes);
        assert!(parse(&render(&[])).is_empty());
    }

    #[tokio::test]
    async fn the_list_is_written_in_one_step() {
        let dir = crate::heal_state::test_tmp_dir()
            .join(format!("twinstor-test-client-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("client-probe");
        let probes = ips(&["192.0.2.10", "192.0.2.11"]);
        store_at(&path, &probes).await.unwrap();
        assert_eq!(parse(&std::fs::read_to_string(&path).unwrap()), probes);
        store_at(&path, &ips(&["192.0.2.12"])).await.unwrap();
        assert_eq!(
            parse(&std::fs::read_to_string(&path).unwrap()),
            ips(&["192.0.2.12"])
        );
        // Nothing is left beside it, under the name uninstall removes.
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, ["client-probe"]);
        assert!(
            temp_path().ends_with("/.client-probe.tmp"),
            "{}",
            temp_path()
        );
        // An empty list removes the file, twice without error.
        store_at(&path, &[]).await.unwrap();
        assert!(!path.exists());
        store_at(&path, &[]).await.unwrap();
    }

    #[tokio::test]
    async fn an_unreadable_pool_database_refuses_every_list() {
        // Refused before anything is pinged: an address that is in fact a
        // host's, or a VM of the pool, is never accepted unchecked.
        let refusal = validate_in(
            &ips(&["192.0.2.10"]),
            Err("cannot list the addresses of the pool's hosts: timed out".into()),
            &[],
        )
        .await
        .unwrap_err();
        assert!(matches!(refusal, Refusal::PoolUnreadable(_)));
        assert!(
            refusal.text().contains("cannot be checked"),
            "{}",
            refusal.text()
        );
        assert!(
            refusal.hint().contains("`xe host-list`"),
            "{}",
            refusal.hint()
        );
        // Too many is said before the pool is asked, in plain words.
        let many = validate_in(
            &ips(&["192.0.2.1", "192.0.2.2", "192.0.2.3", "192.0.2.4"]),
            Err("unused".into()),
            &[],
        )
        .await
        .unwrap_err();
        assert_eq!(many, Refusal::TooMany);
        assert_eq!(many.text(), "at most 3 client probe addresses");
        // Each refusal has its own hint.
        let address = Refusal::Address {
            probe: ip("192.0.2.10"),
            why: "it is the default gateway, which is pinged already".into(),
        };
        assert!(
            address
                .text()
                .starts_with("192.0.2.10 cannot stand for the client network")
        );
        assert!(address.hint().contains("physical device outside the pool"));
        assert_ne!(address.hint(), refusal.hint());
        assert_ne!(many.hint(), refusal.hint());
    }

    #[test]
    fn the_set_command_takes_spaces_or_commas_and_at_most_three() {
        let args = |list: &[&str]| -> Vec<String> { list.iter().map(|a| a.to_string()).collect() };
        let two = ips(&["192.0.2.10", "192.0.2.11"]);
        assert_eq!(
            parse_set_arguments(&args(&["192.0.2.10", "192.0.2.11"])),
            Ok(two.clone())
        );
        assert_eq!(
            parse_set_arguments(&args(&["192.0.2.10,192.0.2.11"])),
            Ok(two.clone())
        );
        assert_eq!(
            parse_set_arguments(&args(&["192.0.2.10,", "192.0.2.11", "192.0.2.10"])),
            Ok(two)
        );
        assert_eq!(
            parse_set_arguments(&args(&["192.0.2.1", "192.0.2.2", "192.0.2.3", "192.0.2.4"])),
            Err("at most 3 client probe addresses".to_string())
        );
        assert_eq!(
            parse_set_arguments(&args(&["192.0.2.1", "switch"])),
            Err("not an IPv4 address: switch".to_string())
        );
        assert!(parse_set_arguments(&args(&[","])).is_err());
        // What `show` prints for a stored address.
        assert_eq!(
            stored_probe_line(ip("192.0.2.10"), None),
            "client probe: 192.0.2.10 (answers ping)"
        );
        assert_eq!(
            stored_probe_line(
                ip("192.0.2.10"),
                Some(crate::state_machine::PROBE_SILENT_WHY)
            ),
            "client probe: 192.0.2.10 (no answer to ping)"
        );
        assert!(
            stored_probe_line(ip("192.0.2.10"), Some("it is a VM of this pool"))
                .contains("cannot stand for the client network: it is a VM of this pool")
        );
    }

    #[test]
    fn the_tag_depends_on_the_list_not_on_its_order() {
        let a = ips(&["192.0.2.10", "192.0.2.11"]);
        let b = ips(&["192.0.2.11", "192.0.2.10"]);
        assert_eq!(canonical(&a), "192.0.2.10,192.0.2.11");
        assert_eq!(tag(&a), tag(&b));
        assert_eq!(tag(&[]), None);
        assert!(tag(&a).is_some_and(|t| t < 26));
        assert_eq!(shown(&a), "192.0.2.10, 192.0.2.11");
        assert_eq!(shown(&[]), "none");
        // A served byte is a letter that an older reader takes for
        // "unknown", never `1` or `0`.
        for tag in (0..26).map(Some) {
            for state in [Served::Up, Served::Down] {
                assert!(gateway_byte(state, tag).is_ascii_alphabetic());
            }
            assert_eq!(gateway_byte(Served::Unknown, tag), b'?');
        }
        assert_eq!(gateway_byte(Served::Up, None), b'1');
        assert_eq!(gateway_byte(Served::Down, None), b'0');
    }

    /// The reply a host holding `list` serves for `state`.
    fn reply(state: Served, list: &[Ipv4Addr]) -> PeerReply {
        let line = format!(
            "{} twinstor1 node-b data O\n{}",
            gateway_byte(state, tag(list)) as char,
            list_line(list)
        );
        parse_reply(line.as_bytes()).unwrap()
    }

    #[test]
    fn only_a_reading_made_with_the_same_list_counts() {
        let a = ips(&["192.0.2.10", "192.0.2.11"]);
        let other = ips(&["192.0.2.10", "192.0.2.12"]);
        // No probe on either host: what every version serves and reads.
        assert_eq!(peer_reading(&reply(Served::Up, &[]), &[]), Served::Up);
        assert_eq!(peer_reading(&reply(Served::Down, &[]), &[]), Served::Down);
        assert_eq!(
            peer_reading(&reply(Served::Unknown, &[]), &[]),
            Served::Unknown
        );
        // The same list on both, in any order.
        let reordered = ips(&["192.0.2.11", "192.0.2.10"]);
        for state in [Served::Up, Served::Down, Served::Unknown] {
            assert_eq!(peer_reading(&reply(state, &a), &reordered), state);
        }
        for state in [Served::Up, Served::Down] {
            // One host set, the other not (or an older version), either way.
            assert_eq!(peer_reading(&reply(state, &a), &[]), Served::Unknown);
            assert_eq!(peer_reading(&reply(state, &[]), &a), Served::Unknown);
            // Different lists.
            assert_eq!(peer_reading(&reply(state, &other), &a), Served::Unknown);
        }
    }

    #[test]
    fn two_lists_with_the_same_letter_do_not_act_on_each_other() {
        // The letter has 26 values, so some different lists share one. The
        // list served beside it decides, and it is compared whole.
        let a = ips(&["192.0.2.10"]);
        let clash = (1..=254u8)
            .map(|n| vec![Ipv4Addr::new(192, 0, 2, n)])
            .find(|l| *l != a && tag(l) == tag(&a))
            .expect("a list with the same letter");
        for state in [Served::Up, Served::Down] {
            assert_eq!(
                reply(state, &clash).byte,
                reply(state, &a).byte,
                "the same first byte"
            );
            assert_eq!(peer_reading(&reply(state, &clash), &a), Served::Unknown);
        }
        assert_eq!(
            agreement(Some(&reply(Served::Up, &clash)), &a),
            Agreement::Differs(canonical(&clash))
        );
        // A letter with no list line (a reply cut short) counts for nothing.
        let cut = PeerReply {
            byte: reply(Served::Down, &a).byte,
            list: None,
        };
        assert_eq!(peer_reading(&cut, &a), Served::Unknown);
    }

    #[test]
    fn a_reply_is_read_whatever_the_version_that_served_it() {
        // One bare byte: the oldest responders.
        assert_eq!(
            parse_reply(b"1"),
            Some(PeerReply {
                byte: b'1',
                list: None
            })
        );
        // One line, with a claim and the bounce flag.
        let one = parse_reply(b"0 twinstor1 node-b data O W711F99C562B81B53 B\n").unwrap();
        assert_eq!((one.byte, one.list), (b'0', None));
        // Two lines.
        let two = parse_reply(b"k twinstor1 node-b data O\nprobe=192.0.2.10,192.0.2.11\n").unwrap();
        assert_eq!(two.list.as_deref(), Some("192.0.2.10,192.0.2.11"));
        // A list line without its newline: cut short, not a list.
        let cut = parse_reply(b"k twinstor1 node-b data O\nprobe=192.0.2.1").unwrap();
        assert_eq!(cut.list, None);
        assert_eq!(parse_reply(b""), None);
        // The line added for a list has no space and no upper-case letter:
        // the fence-peer handler's patterns for the first line (a field
        // equal to `B`, a field starting with `W`, the text ` B`) cannot
        // match in it.
        let line = list_line(&ips(&["192.0.2.10", "192.0.2.11", "192.0.2.12"]));
        assert!(line.ends_with('\n'));
        assert!(!line.contains(' ') && !line.bytes().any(|b| b.is_ascii_uppercase()));
        assert_eq!(list_line(&[]), "");
    }

    #[test]
    fn agreement_compares_the_lists_themselves() {
        let a = ips(&["192.0.2.10"]);
        assert_eq!(agreement(None, &a), Agreement::Unreachable);
        // Known whatever the peer's reading, even before it is confirmed.
        for state in [Served::Up, Served::Down, Served::Unknown] {
            assert_eq!(agreement(Some(&reply(state, &a)), &a), Agreement::Same);
            assert_eq!(agreement(Some(&reply(state, &[])), &[]), Agreement::Same);
        }
        // The peer has no probe, or an older version.
        assert_eq!(
            agreement(Some(&reply(Served::Up, &[])), &a),
            Agreement::Differs(String::new())
        );
        // The peer has one and this host has none.
        assert_eq!(
            agreement(Some(&reply(Served::Up, &a)), &[]),
            Agreement::Differs("192.0.2.10".into())
        );
    }

    #[test]
    fn a_host_that_never_confirmed_its_probe_decides_nothing() {
        // No probe: every decision is taken as it always was.
        assert!(own_reading_counts(false, false));
        assert!(own_reading_counts(false, true));
        // A probe: only after it answered since boot.
        assert!(!own_reading_counts(true, false));
        assert!(own_reading_counts(true, true));
    }

    #[test]
    fn the_watch_restores_a_confirmation_only_for_its_list() {
        let a = ips(&["192.0.2.10", "192.0.2.11"]);
        // No probe: the gateway marker, as every version reads it.
        assert!(Watch::start(vec![], true, None).answered);
        assert!(!Watch::start(vec![], false, None).answered);
        // The probe marker says nothing about the gateway alone.
        assert!(!Watch::start(vec![], false, Some("192.0.2.10,192.0.2.11")).answered);
        // A probe: its own marker, for this list only, in any order.
        assert!(Watch::start(a.clone(), false, Some("192.0.2.10,192.0.2.11\n")).answered);
        assert!(
            Watch::start(
                ips(&["192.0.2.11", "192.0.2.10"]),
                false,
                Some("192.0.2.10,192.0.2.11")
            )
            .answered
        );
        assert!(!Watch::start(a.clone(), false, Some("192.0.2.10")).answered);
        assert!(!Watch::start(a.clone(), false, None).answered);
        // The gateway's marker says nothing about a probe list.
        assert!(!Watch::start(a.clone(), true, None).answered);
        assert_eq!(Watch::start(vec![], false, None).marker(), Marker::Gateway);
        assert_eq!(
            Watch::start(a, false, None).marker(),
            Marker::Probes("192.0.2.10,192.0.2.11".into())
        );
    }

    #[test]
    fn a_new_list_comes_into_force_on_the_second_read_and_starts_unconfirmed() {
        let a = ips(&["192.0.2.10"]);
        let b = ips(&["192.0.2.11"]);
        let mut w = Watch::start(a.clone(), false, None);
        assert_eq!(w.observe(false), Served::Unknown);
        assert_eq!(w.observe(true), Served::Up);
        assert_eq!(w.observe(false), Served::Down);
        // The same list again, in another order: nothing changes.
        assert!(!w.read(Ok(a.clone())));
        assert!(w.answered);
        // A file caught half-written reads as "no probe" once.
        assert!(!w.read(Ok(vec![])));
        assert_eq!((w.list.clone(), w.answered), (a.clone(), true));
        assert_eq!(w.observe(false), Served::Down);
        assert!(!w.read(Ok(a.clone())));
        assert_eq!(w.pending, None);
        // A read that fails changes nothing and does not count as a read.
        assert!(!w.read(Ok(b.clone())));
        assert!(!w.read(Err(std::io::ErrorKind::PermissionDenied)));
        assert_eq!(w.list, a);
        // Two different lists in a row are not two reads of one.
        assert!(!w.read(Ok(vec![])));
        assert!(!w.read(Ok(b.clone())));
        assert_eq!(w.list, a);
        // The second read of the same new list: in force, unconfirmed.
        assert!(w.read(Ok(b.clone())));
        assert_eq!(
            (w.list.clone(), w.answered, w.pending.clone()),
            (b.clone(), false, None)
        );
        assert_eq!(w.observe(false), Served::Unknown);
        // Removing the list is a change like another.
        assert!(!w.read(Ok(vec![])));
        assert!(w.read(Ok(vec![])));
        assert!(w.list.is_empty() && !w.answered);
    }

    #[test]
    fn the_pool_addresses_and_vms_are_read_from_xe() {
        let ips = parse_pif_ips("192.0.2.133,,10.99.99.1, 192.0.2.138 ,10.99.99.2\n");
        assert_eq!(ips.len(), 4);
        assert!(ips.contains(&"192.0.2.138".parse().unwrap()));
        assert!(parse_pif_ips("").is_empty());
        assert_eq!(
            parse_macs("AA:BB:CC:00:00:01, aa:bb:cc:00:00:02,,garbage\n"),
            vec!["aa:bb:cc:00:00:01", "aa:bb:cc:00:00:02"]
        );
        assert_eq!(
            neigh_mac("192.0.2.10 dev xenbr0 lladdr AA:BB:CC:00:00:01 REACHABLE\n").as_deref(),
            Some("aa:bb:cc:00:00:01")
        );
        // Asked with `dev`, `ip` leaves the device out of the line.
        assert_eq!(
            neigh_mac("192.0.2.10 lladdr aa:bb:cc:00:00:02 STALE\n").as_deref(),
            Some("aa:bb:cc:00:00:02")
        );
        assert_eq!(neigh_mac("192.0.2.10 dev xenbr0  FAILED\n"), None);
        assert_eq!(neigh_mac(""), None);
    }

    #[test]
    fn a_list_that_differs_is_a_warning_with_what_it_costs() {
        let a = ips(&["192.0.2.10"]);
        let (warn, text) =
            agreement_text(Some(&Agreement::Differs("192.0.2.11".into())), &a, "node-b");
        assert!(warn);
        assert!(
            text.starts_with("node-b holds another list (192.0.2.11)."),
            "{text}"
        );
        assert!(
            text.contains("neither acts on the other's reading"),
            "{text}"
        );
        let (warn, text) = agreement_text(Some(&Agreement::Differs(String::new())), &a, "node-b");
        assert!(
            warn && text.starts_with("node-b holds no client probe"),
            "{text}"
        );
        assert_eq!(
            agreement_text(Some(&Agreement::Same), &a, "node-b"),
            (false, "node-b holds the same list".to_string())
        );
        assert_eq!(
            agreement_text(Some(&Agreement::Same), &[], "node-b").1,
            "node-b has no client probe either"
        );
        assert!(!agreement_text(Some(&Agreement::Unreachable), &a, "node-b").0);
        // Without a direct link the comparison is not made, and says so.
        let (warn, text) = agreement_text(None, &a, "node-b");
        assert!(!warn && text.contains("not compared"), "{text}");
        let one = silent_probe_status_text(&["192.0.2.7".parse().unwrap()]);
        assert!(
            one.starts_with("client probe 192.0.2.7 does not answer ping"),
            "{one}"
        );
        assert!(one.contains("twinstor client-probe show"), "{one}");
        let two =
            silent_probe_status_text(&["192.0.2.7".parse().unwrap(), "192.0.2.8".parse().unwrap()]);
        assert!(
            two.starts_with("client probes 192.0.2.7, 192.0.2.8 do not"),
            "{two}"
        );
        let note = after_change_note(true, "node-b", true, false);
        assert!(
            note.contains("Until both hosts hold the same list"),
            "{note}"
        );
        assert!(
            note.starts_with("The daemon takes it up within about a minute or two"),
            "{note}"
        );
        assert!(!note.contains("within seconds"), "{note}");
        assert!(
            note.contains("If not already done, run the same command"),
            "{note}"
        );
        // The second host's run, once both hold the same list, asks nothing.
        let same = after_change_note(true, "node-b", true, true);
        assert!(
            same.contains("node-b already holds the same list"),
            "{same}"
        );
        assert!(!same.contains("run the same command"), "{same}");
        assert!(!after_change_note(false, "node-b", true, false).contains("switch outage"));
        // Nothing is promised of a daemon that is not running.
        let stopped = after_change_note(true, "node-b", false, false);
        assert!(
            stopped.starts_with("The daemon is not running on this host"),
            "{stopped}"
        );
        // One address is a single point of failure, and says so.
        assert!(single_probe_cost(true).contains("read a switch outage"));
        assert!(!single_probe_cost(false).contains("pool HA"));
        for arbitrated in [true, false] {
            assert!(single_probe_cost(arbitrated).contains("two addresses"));
            assert!(probe_advice(arbitrated).contains("the switch both hosts are plugged into"));
        }
        assert!(probe_advice(true).contains("stays armed while they still do"));
        // What a probe must be is said in full wherever one is asked for.
        for part in [
            "physical device outside the pool",
            "iDRAC, iLO, IPMI",
            "management appliance",
        ] {
            assert!(PROBE_REQUIREMENT.contains(part), "{part}");
            assert!(
                wizard_question("192.0.2.1", true)
                    .replace('\n', " ")
                    .contains(part),
                "{part}"
            );
        }
        assert!(CHANGE_DURING_OUTAGE.contains("drop out of a hold in progress"));
    }

    #[test]
    fn setup_gives_both_hosts_the_first_hosts_list() {
        let a = ips(&["192.0.2.10", "192.0.2.11"]);
        let reordered = ips(&["192.0.2.11", "192.0.2.10"]);
        // First host: what was given.
        assert_eq!(resolve_at_setup(&a, None, "node-a"), Ok(a.clone()));
        assert_eq!(resolve_at_setup(&[], None, "node-a"), Ok(vec![]));
        // Second host: the first host's list, with or without the flag.
        assert_eq!(resolve_at_setup(&[], Some(&a), "node-a"), Ok(a.clone()));
        assert_eq!(
            resolve_at_setup(&reordered, Some(&a), "node-a"),
            Ok(a.clone())
        );
        assert_eq!(resolve_at_setup(&[], Some(&[]), "node-a"), Ok(vec![]));
        // A different list on the second host is refused, never merged.
        let other = resolve_at_setup(&[ip("192.0.2.12")], Some(&a), "node-a").unwrap_err();
        assert!(
            other.contains("differs from the list node-a was set up with"),
            "{other}"
        );
        let none = resolve_at_setup(&a, Some(&[]), "node-a").unwrap_err();
        assert!(none.contains("(none)"), "{none}");
        // The wizard's answer.
        assert_eq!(parse_answer("192.0.2.10, 192.0.2.11 192.0.2.10"), Ok(a));
        assert_eq!(parse_answer(""), Ok(vec![]));
        assert_eq!(parse_answer("192.0.2.10,nas"), Err("nas".to_string()));
    }

    #[test]
    fn the_wizard_question_says_what_a_silent_gateway_costs() {
        let flat = |text: &str| text.replace('\n', " ");
        let arbitrated = wizard_question("192.168.100.254", true);
        let text = flat(&arbitrated);
        assert!(text.contains("switch outage"), "{arbitrated}");
        // The stop of the pool master is not left out of the short form.
        assert!(
            text.contains("the pool master is taken for isolated and stopped"),
            "{arbitrated}"
        );
        assert!(
            text.contains("give two addresses if you can"),
            "{arbitrated}"
        );
        assert!(
            text.contains("also tried first as tiebreaker"),
            "{arbitrated}"
        );
        let fate_shared = wizard_question("192.168.100.254", false);
        let text = flat(&fate_shared);
        assert!(!text.contains("switch outage"), "{fate_shared}");
        assert!(
            text.contains("not enabled again automatically"),
            "{fate_shared}"
        );
        for text in [arbitrated, fate_shared] {
            assert!(text.lines().all(|l| l.chars().count() <= 80), "{text}");
            // Nothing that sleeps or roams is suggested.
            assert!(
                !text.contains("printer") && !text.contains("access point"),
                "{text}"
            );
        }
        assert_eq!(wrapped("a bb ccc dddd", 6), "a bb\nccc\ndddd");
        assert_eq!(wrapped("", 6), "");
    }
}
