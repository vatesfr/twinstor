//! Peer signal beacon: gateway state and backing attestation on one port
//! (7900).
//!
//! Each node serves a single reply line per connection:
//!
//! ```text
//! <g> twinstor1 <node-name> <resource> <backing>[ <claim>][ B]\n
//! ```
//!
//! The first byte is the gateway byte (`'1'`/`'0'`/`'?'`, this node's
//! gateway_ok). Daemons before 0.6.11 read only that one byte, so they keep
//! working against a newer responder. Newer daemons read the whole line for
//! the backing attestation; an older responder's bare byte fails that parse
//! and reads as no attestation. A mixed-version pool degrades safely in both
//! directions, and the firewall requirement stays a single port.
//!
//! Gateway semantics (arbitrated mode, where this tells a whole-switch outage
//! from a single-host one):
//!
//!   * **single-host isolation**: peer reachable on the direct link and its
//!     gateway is up. The peer can still serve clients, so this node stands
//!     down and the peer reclaims its VMs.
//!   * **whole-switch outage**: peer reachable on the direct link but its
//!     gateway is also down. Moving VMs is pointless, so both hold and keep
//!     running (suppressing the XHA state-file fence) until the gateway
//!     returns. A router outage with the switch still up reads the same way
//!     and holds the same way on both hosts: the hold uses only this beacon,
//!     which both hosts read alike, so they always hold together.
//!   * **gateway lost on one host only**: the peer's gateway is up, but the
//!     peer still answers over the gateway network. This host is not cut off
//!     from the client network, so it is not stood down. That check pings the
//!     peer address out of the default route's device, so it applies only when
//!     the peer address sits directly on the gateway (management) network, and
//!     on the XHA heartbeat network when xhad.conf names one; with the peer
//!     address on a separate storage network the stand-down uses the gateway
//!     alone.
//!   * **true host death**: peer not reachable on the direct link at all. The
//!     real failover path.
//!
//! Backing attestation (for the sole-survivor escalation, both topologies):
//! what this node can prove locally about its own backing device,
//! identity-checked by the querier; see [`PeerBacking`]. The responder binds
//! every peer-facing local address (direct link and replication path) and
//! sends one reply per connection, then drops it; it is not a general peer
//! channel.
//!
//! Split-brain claim (optional `<claim>` token, served only during a
//! split-brain episode): `Y<uuid>` means this node's fence-peer yielded and it
//! will not claim the win for the fork in which its current generation is
//! `<uuid>`; `W<uuid>` means this node took the win for that fork. Freeze mode
//! adds `G` and `R` (see [`ForkClaim`]). Each is bound to a generation UUID
//! (16 hex digits) that the querier compares with the generations in its own
//! handshake read, so a claim from an earlier fork can never match. Absent
//! outside an episode, so the everyday line is unchanged. An older querier
//! parses a line carrying a claim as "no backing attestation" (guided-manual
//! only), which is harmless for the seconds to minutes of an episode. The
//! token never starts with `B`, so the fence-peer script's bounce glob cannot
//! match it.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Fixed TCP port for the peer-signal responder (gateway byte and backing
/// attestation). The only peer-facing port this daemon requires.
pub const GATEWAY_SIGNAL_PORT: u16 = 7900;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const READ_TIMEOUT: Duration = Duration::from_secs(3);

/// The peer's client-gateway reachability, learned over the direct link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerGateway {
    /// Peer reachable on the direct link and its gateway is up (single-host case).
    Up,
    /// Peer reachable on the direct link and its gateway is confirmed down: it
    /// was up since boot and has since been lost. The only reading that may
    /// drive a whole-switch keep-VMs hold.
    Down,
    /// Peer reachable on the direct link but it has not yet confirmed a gateway
    /// state since boot (still coming up). A rebooting peer whose network is
    /// not up yet must not read as `Down`: an isolated node would take a
    /// single-host isolation for a whole-switch outage, keep its VMs, and
    /// dual-run them when the healthy peer's XHA restarts them. `Unknown` is
    /// never a whole-switch; it falls through to the stand-down / failover path.
    Unknown,
    /// Peer not reachable on the direct link at all (true host death / link down).
    Unreachable,
}

/// Shared, cheaply updated peer-signal state served by the responder: the
/// gateway state (0 = down, 1 = up, 2 = unknown / not confirmed up since
/// boot), the backing attestation, and the node identity included in every
/// reply.
#[derive(Clone)]
pub struct PeerBeacon {
    gw_state: Arc<AtomicU8>,
    /// Latched once the local gateway has been reachable at least once since this
    /// process started. `down` (0) is served only after this is set, so only
    /// for a real loss (was up, now down), never for a still-booting node whose
    /// network is not up yet. A process restart or reboot resets it.
    ever_up: Arc<std::sync::atomic::AtomicBool>,
    /// This host's client-network probe list; empty with no probe. It picks
    /// the letter served as the first byte and is served whole on a second
    /// line, so the peer acts on this reading only when it holds the same
    /// list.
    probe_list: Arc<std::sync::Mutex<Vec<std::net::Ipv4Addr>>>,
    /// backing attestation wire char (`O`/`D`/`M`/`A`/`?`).
    backing: Arc<AtomicU8>,
    /// Administrative-bounce flag: raised for the seconds of an intentional
    /// replication bounce so the peer's fence-peer handler (which probes this
    /// beacon) stands down instead of outdating the bouncing node. An
    /// unannounced admin disconnect makes the peer fence and outdate the
    /// disconnecting node, which can create a split-brain with no diverged
    /// data.
    bouncing: Arc<std::sync::atomic::AtomicBool>,
    /// This node's configured name and resource, included in every reply so
    /// the querier can reject an answer from the wrong host or pool.
    identity: Arc<(String, String)>,
    /// Split-brain claim served for the current fork (see the module docs).
    claim: Arc<std::sync::Mutex<Option<ForkClaim>>>,
    /// The record that this copy may hold writes acknowledged while
    /// disconnected (`state_machine::AckedRecord`): served as the last line,
    /// `acked=1` while the file exists and `acked=0` otherwise, read at each
    /// connection so it is never older than the file. Always served, so a
    /// reader tells "no record" (`acked=0`) from a version that predates the
    /// line (no such line). While it exists, its time and how it was found
    /// follow on a line of their own (`acked_at=`), so the peer can name the
    /// interval a `--keep-this-copy` there would give up.
    acked_path: Arc<std::sync::Mutex<String>>,
    /// The note `twinstor verify-and-repair --keep-this-copy` leaves on this
    /// host after it resynced over (or found equal) the peer's copy with the
    /// peer's record standing (`acked_kept=` line): the peer's daemon reads
    /// it and clears its own record, since a resync of a few hundred blocks
    /// can end between two of its status reads.
    kept_path: Arc<std::sync::Mutex<String>>,
    /// The guests running here with a disk on the SR, as the daemon's local
    /// scan last counted them, when, and for how long the count stands
    /// (`guests_on_sr=` line). The peer's `--keep-this-copy` refuses unless
    /// this host runs none of them, since a resync onto this copy changes
    /// blocks under any guest reading it.
    guests_on_sr: Arc<std::sync::Mutex<Option<(u32, std::time::Instant, Duration)>>>,
}

/// How long a guest count stays servable while a record stands here, which
/// is when the peer's `--keep-this-copy` reads it: the daemon then recounts
/// every 5 s, and an older count is served as `?`. Without a record a count
/// stands for its own refresh period (`set_guests_on_sr`).
const GUESTS_ON_SR_FRESH: Duration = Duration::from_secs(15);

/// The `guests_on_sr=` value: the last count while it stands, else `?`
/// (never counted, the last count failed, or it is older than its period;
/// with a record here, older than `GUESTS_ON_SR_FRESH`). Pure.
fn guests_token(stored: Option<(u32, std::time::Instant, Duration)>, record: bool) -> String {
    stored
        .filter(|(_, at, valid)| {
            let bound = if record {
                (*valid).min(GUESTS_ON_SR_FRESH)
            } else {
                *valid
            };
            at.elapsed() <= bound
        })
        .map_or_else(|| "?".to_string(), |(n, _, _)| n.to_string())
}

/// A split-brain claim this node attests about the current fork, bound to its
/// own current generation UUID (bit 0 masked) so it cannot outlive the fork.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkClaim {
    /// This node's fence-peer yielded: it is frozen and never claims the win
    /// for this fork.
    Yielded(u64),
    /// This node took the win for this fork: the peer must not keep its copy.
    Won(u64),
    /// Freeze mode: this node's fence-peer yielded with guests on the SR,
    /// frozen since the disconnect (nothing acknowledged the peer lacks); its
    /// guests continue if the peer gives way.
    FrozenGuests(u64),
    /// Freeze mode: this node gives way to the peer's frozen guests (it ran
    /// none during the split); carries the peer's generation.
    GiveWay(u64),
}

impl ForkClaim {
    fn token(self) -> String {
        match self {
            ForkClaim::Yielded(u) => format!("Y{u:016X}"),
            ForkClaim::Won(u) => format!("W{u:016X}"),
            ForkClaim::FrozenGuests(u) => format!("G{u:016X}"),
            ForkClaim::GiveWay(u) => format!("R{u:016X}"),
        }
    }
}

impl PeerBeacon {
    pub fn new(node_name: &str, resource: &str) -> Self {
        Self {
            gw_state: Arc::new(AtomicU8::new(2)),
            ever_up: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            probe_list: Arc::new(std::sync::Mutex::new(Vec::new())),
            backing: Arc::new(AtomicU8::new(b'?')),
            bouncing: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            identity: Arc::new((node_name.to_string(), resource.to_string())),
            claim: Arc::new(std::sync::Mutex::new(None)),
            acked_path: Arc::new(std::sync::Mutex::new(
                crate::state_machine::acked_record_marker(),
            )),
            kept_path: Arc::new(std::sync::Mutex::new(
                crate::state_machine::acked_kept_note(),
            )),
            guests_on_sr: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Where the `--keep-this-copy` note served as `acked_kept=` lives.
    pub fn set_kept_path(&self, path: &str) {
        if let Ok(mut p) = self.kept_path.lock() {
            *p = path.to_string();
        }
    }

    /// The daemon's latest count of guests running here with a disk on the
    /// SR, served for `valid_for` (the daemon's refresh period plus a
    /// margin, so a reader between two counts gets a number, not `?`);
    /// `None` when the scan failed (served as `?`).
    pub fn set_guests_on_sr(&self, count: Option<u32>, valid_for: Duration) {
        if let Ok(mut g) = self.guests_on_sr.lock() {
            *g = count.map(|n| (n, std::time::Instant::now(), valid_for));
        }
    }

    fn guests_on_sr_token(&self) -> String {
        let record = self
            .acked_path
            .lock()
            .map(|p| std::path::Path::new(p.as_str()).exists())
            .unwrap_or(false);
        guests_token(self.guests_on_sr.lock().ok().and_then(|g| *g), record)
    }

    /// The record line, and the line naming its time and origin while one
    /// stands. The origin is a fixed lowercase token: no space and no
    /// capital, so the fence-peer handlers' bounce glob (a space then `B`,
    /// matched over the whole reply they read) can never match it.
    fn record_lines(&self) -> String {
        let path = self
            .acked_path
            .lock()
            .map(|p| p.clone())
            .unwrap_or_default();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let r = crate::state_machine::parse_acked_record(&text);
                let at = if r.at > 0 {
                    format!(
                        "{ACKED_AT_LINE_PREFIX}{} why={}\n",
                        r.at,
                        crate::state_machine::acked_why_token(r.why.as_deref())
                    )
                } else {
                    String::new()
                };
                format!("{ACKED_LINE_PREFIX}1\n{at}")
            }
            Err(_) if std::path::Path::new(&path).exists() => format!("{ACKED_LINE_PREFIX}1\n"),
            Err(_) => format!("{ACKED_LINE_PREFIX}0\n"),
        }
    }

    fn kept_line(&self) -> String {
        let path = self.kept_path.lock().map(|p| p.clone()).unwrap_or_default();
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| crate::state_machine::parse_kept_note(&t))
            .map_or(String::new(), |(at, outcome)| {
                format!("{KEPT_LINE_PREFIX}{at}:{}\n", outcome.as_str())
            })
    }

    /// Where the record served as `acked=` lives (the daemon's own path).
    pub fn set_acked_path(&self, path: &str) {
        if let Ok(mut p) = self.acked_path.lock() {
            *p = path.to_string();
        }
    }

    /// Set (or clear) the split-brain claim served on the beacon line.
    pub fn set_claim(&self, claim: Option<ForkClaim>) {
        if let Ok(mut c) = self.claim.lock() {
            *c = claim;
        }
    }

    /// Update from the daemon tick's local `ping_default_gateway()` result.
    /// `down` is advertised only once the gateway has been up since boot;
    /// before that it is `unknown`, so a booting node never tells an isolated
    /// peer "my gateway is down" (which reads as a whole-switch outage).
    pub fn set_gateway(&self, gateway_ok: bool) {
        if gateway_ok {
            self.ever_up.store(true, Ordering::Relaxed);
            self.gw_state.store(1, Ordering::Relaxed);
        } else if self.ever_up.load(Ordering::Relaxed) {
            self.gw_state.store(0, Ordering::Relaxed); // genuine loss: was up, now down
        } else {
            self.gw_state.store(2, Ordering::Relaxed); // never up since boot: unknown
        }
    }

    /// Serve the reading of another client-network probe list (empty: the
    /// gateway alone). The reading starts again from "not confirmed since
    /// boot", whatever the lists: a `down` earned on the previous addresses
    /// must never be served for these.
    pub fn reset_list(&self, list: &[std::net::Ipv4Addr]) {
        // "Unknown" first: a reply built meanwhile must not pair the new
        // list with the old reading.
        self.ever_up.store(false, Ordering::Relaxed);
        self.gw_state.store(2, Ordering::Relaxed);
        if let Ok(mut l) = self.probe_list.lock() {
            *l = list.to_vec();
        }
    }

    fn list(&self) -> Vec<std::net::Ipv4Addr> {
        self.probe_list
            .lock()
            .map(|l| l.clone())
            .unwrap_or_default()
    }

    /// Whether the reading has been confirmed up since boot.
    #[cfg(test)]
    pub fn confirmed(&self) -> bool {
        self.ever_up.load(Ordering::Relaxed)
    }

    /// Latch `ever_up` without changing the advertised state. Called on daemon
    /// start when a runtime marker shows the gateway was already confirmed up
    /// this boot, so a daemon restart (e.g. a binary upgrade) mid-outage does not
    /// start advertising `unknown`, which would defeat a surviving peer's
    /// whole-switch hold. A reboot clears the tmpfs marker, so a fresh boot
    /// still starts with `ever_up=false`.
    pub fn note_confirmed_up_since_boot(&self) {
        self.ever_up.store(true, Ordering::Relaxed);
    }

    /// Update the backing attestation from the daemon's periodic local
    /// probe. The caller (the beacon updater task) applies the publish
    /// hysteresis for `Destroyed`; this is a plain store.
    pub fn set_backing(&self, meta: crate::drbd::BackingMeta) {
        self.backing
            .store(backing_wire_char(meta), Ordering::Relaxed);
    }

    fn gw_served(&self) -> crate::client_probe::Served {
        use crate::client_probe::Served;
        match self.gw_state.load(Ordering::Relaxed) {
            1 => Served::Up,
            0 => Served::Down,
            _ => Served::Unknown,
        }
    }

    #[cfg(test)]
    fn gw_wire_byte(&self) -> u8 {
        crate::client_probe::gateway_byte(self.gw_served(), crate::client_probe::tag(&self.list()))
    }

    /// Raise/clear the administrative-bounce flag (appends a trailing
    /// `B` token to the reply line while raised).
    pub fn set_bouncing(&self, on: bool) {
        self.bouncing.store(on, Ordering::Relaxed);
    }

    /// The full reply line. Byte 0 is the gateway byte, which is all that
    /// daemons before 0.6.11 read; never put anything before it.
    pub(crate) fn wire_line(&self) -> String {
        let (node, res) = &*self.identity;
        let bounce = if self.bouncing.load(Ordering::Relaxed) {
            " B"
        } else {
            ""
        };
        let claim = self
            .claim
            .lock()
            .ok()
            .and_then(|c| *c)
            .map(|c| format!(" {}", c.token()))
            .unwrap_or_default();
        // The list line follows only with a probe set. The record lines come
        // after it, and the guest count last: readers up to 0.7.7 read the
        // first line only, the probe readers since take the second line as
        // the list only when it starts with `probe=`, and the 0.7.8-rc.7
        // reader takes the first line that starts with `acked=` exactly
        // (`acked_at=` and `acked_kept=` do not), so none of them sees what
        // it does not know.
        let list = self.list();
        format!(
            "{} twinstor1 {node} {res} {}{claim}{bounce}\n{}{}{}{GUESTS_LINE_PREFIX}{}\n",
            crate::client_probe::gateway_byte(self.gw_served(), crate::client_probe::tag(&list))
                as char,
            self.backing.load(Ordering::Relaxed) as char,
            crate::client_probe::list_line(&list),
            self.record_lines(),
            self.kept_line(),
            self.guests_on_sr_token(),
        )
    }
}

/// Spawn a small TCP responder bound to one local peer-facing address that
/// replies to each connection with the beacon line (see [`PeerBeacon`]; byte
/// 0 is the gateway byte older queriers read). Best-effort: if the bind fails
/// (interface not up yet) it retries. Never blocks the daemon.
pub fn spawn_responder(bind_ip: String, beacon: PeerBeacon) {
    tokio::spawn(async move {
        loop {
            match TcpListener::bind((bind_ip.as_str(), GATEWAY_SIGNAL_PORT)).await {
                Ok(listener) => loop {
                    match listener.accept().await {
                        Ok((mut sock, _)) => {
                            // Serve each connection on its own task: both the
                            // whole-switch and the isolated-slave checks probe
                            // the peer every tick, so a serial accept loop can
                            // queue queries until they time out (read as a
                            // spurious Unreachable). One line, then drop.
                            let line = beacon.wire_line();
                            tokio::spawn(async move {
                                let _ = sock.write_all(line.as_bytes()).await;
                                let _ = sock.shutdown().await;
                            });
                        }
                        // Transient per-connection errors (ECONNABORTED) do
                        // not invalidate the listener; keep accepting.
                        Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                    }
                },
                Err(_) => {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
            }
        }
    });
}

/// Query the peer's gateway_ok over the direct link. Any transport failure
/// (unreachable, timeout, short read) reads as [`PeerGateway::Unreachable`]; a
/// peer that answers "unknown" (`'?'`, not confirmed up since boot) reads as
/// [`PeerGateway::Unknown`], never as `Down`, so a still-booting peer cannot
/// be mistaken for a whole-switch outage and cause a dual-run.
///
/// The same goes for a reading the peer made with another client-network
/// probe list than this host's, with none, or with a version that predates
/// the probe: this host cannot tell what that reading measured, so it is
/// `Unknown` too. A host without a probe asks exactly as every version does
/// (one byte); a host with one reads the whole reply, since the peer's list
/// follows the first line.
async fn peer_gateway(peer_dl_ip: &str) -> PeerGateway {
    let local = crate::client_probe::in_force();
    if local.is_empty() {
        return match query(peer_dl_ip).await {
            Some(b'1') => PeerGateway::Up,
            Some(b'0') => PeerGateway::Down,
            Some(_) => PeerGateway::Unknown, // '?' not confirmed since boot: never a whole-switch
            None => PeerGateway::Unreachable,
        };
    }
    peer_gateway_with_list(peer_reply(peer_dl_ip).await.as_ref(), &local)
}

/// The peer's client-network reading as this host may act on it, the only
/// way out of this module: a peer `Down` counts only when this host's own
/// reading counts (`client_probe::own_reading_counts`); otherwise it reads
/// as `Unknown`, which never forms a whole-switch hold and never says a host
/// is isolated.
pub async fn peer_gateway_gated(peer_dl_ip: &str, own_reading_counts: bool) -> PeerGateway {
    gated(peer_gateway(peer_dl_ip).await, own_reading_counts)
}

/// The gate of `peer_gateway_gated`. Pure.
pub fn gated(peer: PeerGateway, own_reading_counts: bool) -> PeerGateway {
    if peer == PeerGateway::Down && !own_reading_counts {
        PeerGateway::Unknown
    } else {
        peer
    }
}

/// The peer's reading for a host holding the probe list `local`.
fn peer_gateway_with_list(
    reply: Option<&crate::client_probe::PeerReply>,
    local: &[std::net::Ipv4Addr],
) -> PeerGateway {
    use crate::client_probe::Served;
    match reply.map(|r| crate::client_probe::peer_reading(r, local)) {
        Some(Served::Up) => PeerGateway::Up,
        Some(Served::Down) => PeerGateway::Down,
        Some(Served::Unknown) => PeerGateway::Unknown, // never a whole-switch
        None => PeerGateway::Unreachable,
    }
}

/// Everything the peer serves on one connection: its first byte and, when
/// it holds a client-network probe list, that list. `None` on any transport
/// failure, a timeout before the peer closed included: a reply that may be
/// cut short is not one to compare lists on.
pub async fn peer_reply(peer_dl_ip: &str) -> Option<crate::client_probe::PeerReply> {
    peer_reply_port(peer_dl_ip, GATEWAY_SIGNAL_PORT).await
}

async fn peer_reply_port(peer_ip: &str, port: u16) -> Option<crate::client_probe::PeerReply> {
    crate::client_probe::parse_reply(&peer_reply_bytes(peer_ip, port).await?)
}

/// The whole reply, bounded in size and time. `None` on any transport
/// failure, a timeout before the peer closed included.
async fn peer_reply_bytes(peer_ip: &str, port: u16) -> Option<Vec<u8>> {
    let mut stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((peer_ip, port)))
        .await
        .ok()?
        .ok()?;
    let mut buf = Vec::with_capacity(512);
    let read = async {
        let mut chunk = [0u8; 256];
        while buf.len() < 1024 {
            match stream.read(&mut chunk).await {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => return None,
            }
        }
        Some(())
    };
    tokio::time::timeout(READ_TIMEOUT, read).await.ok()??;
    Some(buf)
}

/// The beacon line naming the peer's record (see `PeerBeacon::acked_path`).
const ACKED_LINE_PREFIX: &str = "acked=";

/// What the peer's beacon says about its own record of writes acknowledged
/// while disconnected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerAcked {
    /// `acked=1`: the peer's copy may hold writes this copy lacks.
    Record,
    /// `acked=0`: no record on the peer.
    NoRecord,
    /// The peer answered without the line: a version before 0.7.8, which
    /// cannot say.
    Absent,
    /// No answer, or one cut short.
    Unreachable,
}

/// The line naming the record's time and origin: `acked_at=<unix>
/// why=<token>`. A line of its own, not fields on the `acked=` line: the
/// 0.7.8-rc.7 reader takes anything but a bare `0` or `1` after `acked=` as
/// "a version that cannot say", so `acked=1 at=...` would read there as an
/// older peer.
const ACKED_AT_LINE_PREFIX: &str = "acked_at=";

/// The `--keep-this-copy` note: `acked_kept=<the peer's record time>:<resynced|match>`.
const KEPT_LINE_PREFIX: &str = "acked_kept=";

/// The guest count, always the last line: `guests_on_sr=<n>` or `?`.
const GUESTS_LINE_PREFIX: &str = "guests_on_sr=";

/// What a `--keep-this-copy` on the peer did to this host's copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeptOutcome {
    /// The blocks that differed were resynced from the peer onto this copy.
    Resynced,
    /// The verify found the copies equal: nothing was resynced.
    Match,
}

impl KeptOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            KeptOutcome::Resynced => "resynced",
            KeptOutcome::Match => "match",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "resynced" => Some(KeptOutcome::Resynced),
            "match" => Some(KeptOutcome::Match),
            _ => None,
        }
    }
}

/// The peer's count of guests running there with a disk on the SR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerGuests {
    Count(u32),
    /// The peer serves the line but could not count lately (`?`).
    Unknown,
    /// The peer answered without the line: a version before 0.7.8-rc.8.
    Absent,
    /// No answer, or one cut short.
    Unreachable,
}

/// Everything the peer's beacon says about its record and its guests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerRecord {
    pub acked: PeerAcked,
    /// The record's time (unix seconds), when the peer names it.
    pub at: Option<u64>,
    /// How the record was found, as the peer's token (see
    /// `state_machine::acked_why_token`).
    pub why: Option<String>,
    /// The note of a `--keep-this-copy` the peer ran over this host's
    /// record: that record's time and what was done.
    pub kept: Option<(u64, KeptOutcome)>,
    pub guests_on_sr: PeerGuests,
}

impl PeerRecord {
    pub fn unreachable() -> Self {
        Self {
            acked: PeerAcked::Unreachable,
            at: None,
            why: None,
            kept: None,
            guests_on_sr: PeerGuests::Unreachable,
        }
    }
}

/// The whole lines after the first of a reply (a reply cut short could end
/// inside its last line, which is never taken), or `None` for no reply.
fn tail_lines(text: &str) -> Option<Vec<&str>> {
    let lines: Vec<&str> = text.split('\n').collect();
    // The last element follows the last newline: never a whole line.
    let whole = &lines[..lines.len() - 1];
    if whole.is_empty() {
        return None;
    }
    Some(whole.iter().skip(1).map(|l| l.trim_end()).collect())
}

/// The `acked=` line of a whole reply: only a line after the first, ended by
/// its newline. Its first word only, so a later version may add fields to
/// it. Pure.
pub fn parse_acked(bytes: &[u8]) -> PeerAcked {
    if bytes.is_empty() {
        return PeerAcked::Unreachable;
    }
    let text = String::from_utf8_lossy(bytes);
    let Some(tail) = tail_lines(&text) else {
        return PeerAcked::Unreachable;
    };
    match tail.iter().find_map(|l| l.strip_prefix(ACKED_LINE_PREFIX)) {
        Some(v) => match v.split_whitespace().next() {
            Some("1") => PeerAcked::Record,
            Some("0") => PeerAcked::NoRecord,
            _ => PeerAcked::Absent,
        },
        None => PeerAcked::Absent,
    }
}

/// [`parse_acked`] and the lines that go with it. Unknown fields and lines
/// are ignored. Pure.
pub fn parse_peer_record(bytes: &[u8]) -> PeerRecord {
    let acked = parse_acked(bytes);
    if acked == PeerAcked::Unreachable {
        return PeerRecord::unreachable();
    }
    let text = String::from_utf8_lossy(bytes);
    let tail = tail_lines(&text).unwrap_or_default();
    let field = |line: &str, key: &str| -> Option<String> {
        line.split_whitespace()
            .find_map(|w| w.strip_prefix(key))
            .map(str::to_string)
    };
    let at_line = tail
        .iter()
        .find(|l| l.starts_with(ACKED_AT_LINE_PREFIX))
        .copied();
    let at = at_line
        .and_then(|l| l.strip_prefix(ACKED_AT_LINE_PREFIX))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse().ok())
        .filter(|_| acked == PeerAcked::Record);
    let why = at_line
        .and_then(|l| field(l, "why="))
        .filter(|w| !w.is_empty() && acked == PeerAcked::Record);
    let kept = tail
        .iter()
        .find_map(|l| l.strip_prefix(KEPT_LINE_PREFIX))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| {
            let (at, outcome) = v.split_once(':')?;
            Some((at.parse().ok()?, KeptOutcome::parse(outcome)?))
        });
    let guests_on_sr = match tail.iter().find_map(|l| l.strip_prefix(GUESTS_LINE_PREFIX)) {
        Some(v) => match v.split_whitespace().next().map(str::parse::<u32>) {
            Some(Ok(n)) => PeerGuests::Count(n),
            _ => PeerGuests::Unknown,
        },
        None => PeerGuests::Absent,
    };
    PeerRecord {
        acked,
        at,
        why,
        kept,
        guests_on_sr,
    }
}

/// Ask the peer's beacon (at `peer_ip`) whether it holds a record. A reply
/// whose first line does not name the expected peer and resource (another
/// host behind that address, a bare byte of an old daemon) is no answer.
pub async fn peer_record(peer_ip: &str, expect_node: &str, expect_resource: &str) -> PeerRecord {
    let Some(b) = peer_reply_bytes(peer_ip, GATEWAY_SIGNAL_PORT).await else {
        return PeerRecord::unreachable();
    };
    let text = String::from_utf8_lossy(&b);
    let first = text.split('\n').next().unwrap_or("");
    if parse_tail(first, expect_node, expect_resource).is_none() {
        return PeerRecord::unreachable();
    }
    parse_peer_record(&b)
}

async fn query(peer_dl_ip: &str) -> Option<u8> {
    query_port(peer_dl_ip, GATEWAY_SIGNAL_PORT).await
}

async fn query_port(peer_ip: &str, port: u16) -> Option<u8> {
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((peer_ip, port)))
        .await
        .ok()?
        .ok()?;
    let mut stream = stream;
    let mut buf = [0u8; 1];
    tokio::time::timeout(READ_TIMEOUT, stream.read_exact(&mut buf))
        .await
        .ok()?
        .ok()?;
    Some(buf[0])
}

// ---------------------------------------------------------------------------
// Backing attestation, carried on the same beacon line and port as the
// gateway signal. The peer's sole-survivor escalation may auto-force-promote
// only on a positive, identity-verified `Destroyed` attestation, the one
// reading that proves no replica exists on the peer's backing. Every
// transport, parse or identity failure reads as "no attestation" (no
// automatic action), so an older peer whose responder serves only the bare
// gateway byte degrades to the guided-manual path.
// ---------------------------------------------------------------------------

/// The peer's attestation about its own backing device, learned over the
/// beacon. Mirrors [`crate::drbd::BackingMeta`] plus the transport failure
/// case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerBacking {
    /// Peer's disk is attached (it is not the Diskless peer we thought, or it
    /// just recovered). Never escalate.
    Attached,
    /// Peer proves its device node exists but carries no valid DRBD metadata:
    /// no replica exists on it. The only reading that may permit auto-force.
    Destroyed,
    /// Peer has valid metadata on the device (data exists, attach pending).
    /// Never escalate.
    Detached,
    /// Peer's configured device node is missing; data plausibly intact
    /// elsewhere (unassembled array, unenumerated disk). Guided-manual only.
    Absent,
    /// Peer answered but could not classify its own state. Guided-manual only.
    Unknown,
    /// No answer on the beacon (old daemon, port blocked, peer down).
    /// Guided-manual only.
    Unreachable,
}

/// Wire character for the backing attestation served by the responder.
/// State chars: `O` attached, `D` destroyed, `M` metadata-present (detached),
/// `A` absent, `?` unknown.
///
/// The attestation rides the shared beacon line (see [`PeerBeacon`]):
/// `<g> twinstor1 <node-name> <resource> <state-char>\n`. The identity fields
/// let the querier reject an answer from the wrong host or the wrong pool
/// (stale direct-peer file, IP reuse, cross-pool cabling): an attestation as
/// consequential as `Destroyed` must never be accepted from a node we cannot
/// name. Anything that does not parse (including an older daemon's bare
/// one-byte gateway reply) or names the wrong node/resource reads as
/// `Unknown`, never as `Destroyed`.
fn backing_wire_char(meta: crate::drbd::BackingMeta) -> u8 {
    match meta {
        crate::drbd::BackingMeta::Attached => b'O',
        crate::drbd::BackingMeta::Destroyed => b'D',
        crate::drbd::BackingMeta::Detached => b'M',
        crate::drbd::BackingMeta::Absent => b'A',
        crate::drbd::BackingMeta::Unknown => b'?',
    }
}

/// Parse a beacon reply's attestation against the expected peer identity.
/// Token 0 is the gateway byte (any single char; its own consumer validates
/// it, not this function); every malformed, truncated, or
/// wrong-identity reply is `Unknown` (an answer arrived, but not one we may
/// act on).
fn parse_backing_reply(line: &str, expect_node: &str, expect_resource: &str) -> PeerBacking {
    // The optional claim token and the optional trailing `B` (administrative
    // bounce) do not change the attestation reading.
    match parse_tail(line, expect_node, expect_resource) {
        Some(("O", _)) => PeerBacking::Attached,
        Some(("D", _)) => PeerBacking::Destroyed,
        Some(("M", _)) => PeerBacking::Detached,
        Some(("A", _)) => PeerBacking::Absent,
        _ => PeerBacking::Unknown,
    }
}

/// Split a reply line into its backing token and optional claim token after
/// checking the header and identity. `None` for anything malformed: wrong
/// identity, unknown or repeated tokens, or text after the bounce flag.
fn parse_tail<'a>(
    line: &'a str,
    expect_node: &str,
    expect_resource: &str,
) -> Option<(&'a str, Option<&'a str>)> {
    let mut parts = line.trim_end().split(' ');
    let gw_ok = parts.next().is_some_and(|g| g.chars().count() == 1);
    if !gw_ok
        || parts.next() != Some("twinstor1")
        || parts.next() != Some(expect_node)
        || parts.next() != Some(expect_resource)
    {
        return None;
    }
    let backing = parts.next()?;
    let rest: Vec<&str> = parts.collect();
    let claim = match rest.as_slice() {
        [] | ["B"] => None,
        [c] | [c, "B"] if parse_claim_token(c).is_some() => Some(*c),
        _ => return None,
    };
    Some((backing, claim))
}

/// `Y`, `W`, `G` or `R` followed by 16 hex digits; anything else is not a
/// claim.
fn parse_claim_token(t: &str) -> Option<ForkClaim> {
    let (kind, hex) = t.split_at_checked(1)?;
    if hex.len() != 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let u = u64::from_str_radix(hex, 16).ok()?;
    match kind {
        "Y" => Some(ForkClaim::Yielded(u)),
        "W" => Some(ForkClaim::Won(u)),
        "G" => Some(ForkClaim::FrozenGuests(u)),
        "R" => Some(ForkClaim::GiveWay(u)),
        _ => None,
    }
}

/// What the peer's beacon says about the current split-brain fork.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerClaim {
    /// The peer answered with a valid line carrying no claim.
    None,
    /// The peer attests a claim (see [`ForkClaim`]).
    Claim(ForkClaim),
    /// The peer answered, but not with a line we may act on (older daemon's
    /// bare byte, wrong identity, malformed).
    Unknown,
    /// No answer on the beacon.
    Unreachable,
}

fn parse_claim_reply(line: &str, expect_node: &str, expect_resource: &str) -> PeerClaim {
    match parse_tail(line, expect_node, expect_resource) {
        Some((_, None)) => PeerClaim::None,
        Some((_, Some(t))) => parse_claim_token(t).map_or(PeerClaim::Unknown, PeerClaim::Claim),
        None => PeerClaim::Unknown,
    }
}

/// Query the peer's split-brain claim over the beacon port, identity-checked
/// like [`peer_backing`].
#[cfg_attr(test, allow(dead_code))]
pub async fn peer_claim(peer_ip: &str, expect_node: &str, expect_resource: &str) -> PeerClaim {
    match query_line(peer_ip, GATEWAY_SIGNAL_PORT).await {
        Some(line) => parse_claim_reply(&line, expect_node, expect_resource),
        None => PeerClaim::Unreachable,
    }
}

/// Whether the node at `ip` serves the line-format beacon for our resource:
/// the capability probe for the administrative-bounce guard (stuck WFBitMap
/// auto-clear). An older daemon answers one bare gateway byte and its
/// fence-peer script has no bounce stand-down, so an automatic bounce against
/// it would let it fence and outdate the bouncing node and roll back acked
/// writes on reconnect. The bounce therefore fails closed unless the peer
/// speaks the line format (which shipped together with the guarded script).
pub async fn peer_speaks_line_format(
    peer_ip: &str,
    expect_node: &str,
    expect_resource: &str,
) -> bool {
    match query_line(peer_ip, GATEWAY_SIGNAL_PORT).await {
        Some(line) => {
            let mut parts = line.trim_end().split(' ');
            parts.next().is_some_and(|g| g.chars().count() == 1)
                && parts.next() == Some("twinstor1")
                && parts.next() == Some(expect_node)
                && parts.next() == Some(expect_resource)
        }
        None => false,
    }
}

/// Self-check that our own beacon at `ip` is reachable and currently serving the
/// bounce flag (trailing `B`). Run by the bouncing node immediately before
/// the disconnect: if the flag is not actually being served (responder not
/// bound, firewall dropped the rule, truncation), the peer's fence handler
/// will fence us, so the bounce must be aborted.
pub async fn self_check_bounce_flag(ip: &str, node: &str, resource: &str) -> bool {
    match query_line(ip, GATEWAY_SIGNAL_PORT).await {
        Some(line) => {
            let t = line.trim_end();
            let mut parts = t.split(' ');
            parts.next().is_some_and(|g| g.chars().count() == 1)
                && parts.next() == Some("twinstor1")
                && parts.next() == Some(node)
                && parts.next() == Some(resource)
                && t.ends_with(" B")
        }
        None => false,
    }
}

/// Query the peer's backing attestation over the shared beacon port and
/// verify the reply names the expected peer node and resource. Any transport
/// failure reads as `Unreachable`; any parse or identity mismatch (including
/// an older daemon's bare gateway byte) as `Unknown`, never as `Destroyed`.
pub async fn peer_backing(peer_ip: &str, expect_node: &str, expect_resource: &str) -> PeerBacking {
    match query_line(peer_ip, GATEWAY_SIGNAL_PORT).await {
        Some(line) => parse_backing_reply(&line, expect_node, expect_resource),
        None => PeerBacking::Unreachable,
    }
}

/// Read one short reply line (bounded size and time). `None` on any transport
/// failure.
async fn query_line(peer_ip: &str, port: u16) -> Option<String> {
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((peer_ip, port)))
        .await
        .ok()?
        .ok()?;
    let mut stream = stream;
    let mut buf = Vec::with_capacity(256);
    let read = async {
        let mut byte = [0u8; 1];
        while buf.len() < 256 {
            match stream.read(&mut byte).await {
                Ok(0) => break,
                Ok(_) => {
                    if byte[0] == b'\n' {
                        break;
                    }
                    buf.push(byte[0]);
                }
                Err(_) => return None,
            }
        }
        Some(())
    };
    tokio::time::timeout(READ_TIMEOUT, read).await.ok()??;
    String::from_utf8(buf).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_beacon() -> PeerBeacon {
        let b = PeerBeacon::new("peer-node", "data");
        b.set_acked_path("/nonexistent/twinstor-test-acked-record");
        b.set_kept_path("/nonexistent/twinstor-test-acked-kept");
        b
    }

    #[test]
    fn beacon_wire_bytes() {
        let b = test_beacon();
        assert_eq!(b.gw_wire_byte(), b'?'); // unknown until first sample
        b.set_gateway(true);
        assert_eq!(b.gw_wire_byte(), b'1');
        b.set_gateway(false);
        assert_eq!(b.gw_wire_byte(), b'0'); // real loss (was up, now down)
    }

    #[test]
    fn beacon_wire_line_first_byte_is_the_gateway_byte() {
        // Backward compatibility: byte 0 of the reply line is the gateway byte.
        // Daemons before 0.6.11 read only that byte, so nothing may be put
        // before it.
        let b = test_beacon();
        assert_eq!(b.wire_line().as_bytes()[0], b'?');
        b.set_gateway(true);
        assert_eq!(b.wire_line().as_bytes()[0], b'1');
        b.set_backing(crate::drbd::BackingMeta::Destroyed);
        assert_eq!(
            b.wire_line(),
            "1 twinstor1 peer-node data D\nacked=0\nguests_on_sr=?\n"
        );
        b.set_gateway(false);
        assert_eq!(
            b.wire_line(),
            "0 twinstor1 peer-node data D\nacked=0\nguests_on_sr=?\n"
        );
    }

    #[test]
    fn beacon_never_serves_down_before_gateway_confirmed_up() {
        // A still-booting node (gateway never up yet) must advertise unknown,
        // not down; otherwise an isolated peer takes a single-host isolation
        // for a whole-switch outage, keeps its VMs, and dual-runs.
        let b = test_beacon();
        assert_eq!(b.gw_wire_byte(), b'?'); // fresh: unknown
        b.set_gateway(false); // gateway ping fails during boot: still unknown, not down
        assert_eq!(b.gw_wire_byte(), b'?');
        b.set_gateway(false);
        assert_eq!(b.gw_wire_byte(), b'?');
        // Only after the gateway is confirmed up does a later loss read as down.
        b.set_gateway(true);
        assert_eq!(b.gw_wire_byte(), b'1');
        b.set_gateway(false);
        assert_eq!(b.gw_wire_byte(), b'0');
    }

    #[test]
    fn ever_up_restored_from_boot_marker_serves_down_not_unknown() {
        // A daemon restart mid-outage: the updater sees the tmpfs marker (gateway
        // was up earlier this boot) and restores the latch, so the node advertises
        // `down` and does not defeat a surviving peer's whole-switch hold.
        let b = test_beacon();
        b.set_gateway(false); // isolated, latch not set: unknown
        assert_eq!(b.gw_wire_byte(), b'?');
        b.note_confirmed_up_since_boot(); // restored from the boot marker
        b.set_gateway(false); // still isolated, but now a known real loss
        assert_eq!(b.gw_wire_byte(), b'0');
    }

    #[test]
    fn every_new_list_starts_unconfirmed_whatever_its_letter() {
        use crate::client_probe::{Served, gateway_byte, tag};
        let a: Vec<std::net::Ipv4Addr> = vec!["192.0.2.10".parse().unwrap()];
        // Another list that gets the same letter.
        let clash = (1..=254u8)
            .map(|n| vec![std::net::Ipv4Addr::new(192, 0, 2, n)])
            .find(|l| *l != a && tag(l) == tag(&a))
            .unwrap();
        let b = test_beacon();
        b.reset_list(&a);
        assert_eq!(b.gw_wire_byte(), b'?');
        b.set_gateway(true);
        assert_eq!(b.gw_wire_byte(), gateway_byte(Served::Up, tag(&a)));
        b.set_gateway(false);
        assert_eq!(b.gw_wire_byte(), gateway_byte(Served::Down, tag(&a)));
        assert!(
            b.wire_line()
                .ends_with("\nprobe=192.0.2.10\nacked=0\nguests_on_sr=?\n"),
            "{}",
            b.wire_line()
        );
        // A list with the same letter: the "down" earned on the old one is
        // not served for it, and the peer is told which list this is.
        b.reset_list(&clash);
        assert!(!b.confirmed());
        assert_eq!(b.gw_wire_byte(), b'?');
        b.set_gateway(false);
        assert_eq!(b.gw_wire_byte(), b'?');
        assert!(!b.wire_line().contains("probe=192.0.2.10\n"));
        b.set_gateway(true);
        b.set_gateway(false);
        assert_eq!(b.gw_wire_byte(), gateway_byte(Served::Down, tag(&clash)));
        // The same list set again starts unconfirmed too: the reset does
        // not depend on what the list is.
        b.reset_list(&clash);
        assert_eq!(b.gw_wire_byte(), b'?');
        // The probe removed: the first line every version serves, then only
        // the record line.
        b.reset_list(&[]);
        b.set_gateway(false);
        assert_eq!(b.gw_wire_byte(), b'?');
        b.set_gateway(true);
        assert_eq!(
            b.wire_line(),
            "1 twinstor1 peer-node data ?\nacked=0\nguests_on_sr=?\n"
        );
    }

    #[test]
    fn the_first_line_reads_the_same_with_a_list_line_after_it() {
        // Every reader of the first line, in this version and the earlier
        // ones, stops at its end: the attestation, the claim and the bounce
        // flag are read as without a probe.
        let b = test_beacon();
        b.reset_list(&["192.0.2.10".parse().unwrap(), "192.0.2.11".parse().unwrap()]);
        b.set_gateway(true);
        b.set_backing(crate::drbd::BackingMeta::Destroyed);
        b.set_claim(Some(ForkClaim::Won(0x711F_99C5_62B8_1B52)));
        b.set_bouncing(true);
        let reply = b.wire_line();
        let first = reply.split('\n').next().unwrap();
        assert_eq!(first.split(' ').next().map(str::len), Some(1));
        assert_eq!(
            parse_backing_reply(first, "peer-node", "data"),
            PeerBacking::Destroyed
        );
        assert_eq!(
            parse_tail(first, "peer-node", "data"),
            Some(("D", Some("W711F99C562B81B52")))
        );
        assert!(first.ends_with(" B"));
        assert_eq!(
            reply.split('\n').nth(1),
            Some("probe=192.0.2.10,192.0.2.11")
        );
    }

    /// The `acked=` line: `1` while the record file exists, `0` otherwise,
    /// read whole only; with a record, its time and origin on a line of
    /// their own; the keep note while it stands; the guest count last, `?`
    /// unless fresh.
    #[test]
    fn the_record_line_says_whether_the_record_stands() {
        let dir = crate::heal_state::test_tmp_dir()
            .join(format!("twinstor-test-acked-line-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let rec = dir.join("acked-while-disconnected");
        let kept = dir.join("acked-kept-over-peer");
        let _ = std::fs::remove_file(&rec);
        let _ = std::fs::remove_file(&kept);
        let b = test_beacon();
        b.set_acked_path(rec.to_str().unwrap());
        b.set_kept_path(kept.to_str().unwrap());
        b.set_gateway(true);
        assert_eq!(parse_acked(b.wire_line().as_bytes()), PeerAcked::NoRecord);
        let none = parse_peer_record(b.wire_line().as_bytes());
        assert_eq!((none.at, none.kept), (None, None));
        assert_eq!(none.guests_on_sr, PeerGuests::Unknown);
        std::fs::write(&rec, "at=1\n").unwrap();
        assert!(
            b.wire_line()
                .ends_with("\nacked=1\nacked_at=1 why=recorded\nguests_on_sr=?\n"),
            "{}",
            b.wire_line()
        );
        assert_eq!(parse_acked(b.wire_line().as_bytes()), PeerAcked::Record);
        b.reset_list(&["192.0.2.10".parse().unwrap()]);
        assert_eq!(parse_acked(b.wire_line().as_bytes()), PeerAcked::Record);
        std::fs::write(
            &rec,
            "at=1798175791\nwhy=DRBD cleared the freeze of this disconnect\n",
        )
        .unwrap();
        std::fs::write(
            &kept,
            crate::state_machine::kept_note_body(1_798_175_790, KeptOutcome::Resynced),
        )
        .unwrap();
        b.set_guests_on_sr(Some(0), Duration::from_secs(15));
        let line = b.wire_line();
        assert!(
            line.ends_with(
                "\nacked=1\nacked_at=1798175791 why=drbd_cleared_freeze\n\
                 acked_kept=1798175790:resynced\nguests_on_sr=0\n"
            ),
            "{line}"
        );
        assert_eq!(
            parse_peer_record(line.as_bytes()),
            PeerRecord {
                acked: PeerAcked::Record,
                at: Some(1_798_175_791),
                why: Some("drbd_cleared_freeze".into()),
                kept: Some((1_798_175_790, KeptOutcome::Resynced)),
                guests_on_sr: PeerGuests::Count(0),
            }
        );
        b.set_guests_on_sr(Some(3), Duration::from_secs(15));
        assert_eq!(
            parse_peer_record(b.wire_line().as_bytes()).guests_on_sr,
            PeerGuests::Count(3)
        );
        b.set_guests_on_sr(None, Duration::from_secs(15));
        assert_eq!(
            parse_peer_record(b.wire_line().as_bytes()).guests_on_sr,
            PeerGuests::Unknown
        );
        // A later version's fields on the record line are ignored.
        assert_eq!(
            parse_acked(b"1 twinstor1 peer-node data O\nacked=1 at=5 more=x\n"),
            PeerAcked::Record
        );
        // A version before the line, a reply cut short, nothing at all.
        assert_eq!(
            parse_acked(b"1 twinstor1 peer-node data O\n"),
            PeerAcked::Absent
        );
        assert_eq!(
            parse_acked(b"1 twinstor1 peer-node data O\nprobe=192.0.2.10\n"),
            PeerAcked::Absent
        );
        assert_eq!(
            parse_acked(b"1 twinstor1 peer-node data O\nacked=1"),
            PeerAcked::Absent
        );
        assert_eq!(parse_acked(b"1"), PeerAcked::Unreachable);
        assert_eq!(parse_acked(b""), PeerAcked::Unreachable);
        assert_eq!(parse_peer_record(b""), PeerRecord::unreachable());
        // An rc.7 peer: the record line, no guest count.
        let rc7 = parse_peer_record(b"1 twinstor1 peer-node data O\nacked=1\n");
        assert_eq!(rc7.acked, PeerAcked::Record);
        assert_eq!(rc7.at, None);
        assert_eq!(rc7.guests_on_sr, PeerGuests::Absent);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Readers of earlier versions never see the lines they do not know, with or
    /// without a probe list and whatever the first line carries. Each reader
    /// below is copied verbatim from git history: the 0.7.7 daemon reads the
    /// first line only (`query_line`, a byte loop that stops at the newline)
    /// and parses it with `parse_tail` / `parse_claim_token` (commit 01c22361,
    /// "TwinStor 0.7.7", src/peer_signal.rs); the 0.7.8-rc.5 and rc.6 daemons
    /// read the list with `client_probe::parse_reply`, which this crate still
    /// carries unchanged (no change to it between 71b9879b, rc.5, and this
    /// tree); every fence-peer handler from 0.7.7 to rc.6 reads `head -c 192`
    /// of the reply into `peer_bounce_flagged` and `keeper_peer_objects`,
    /// whose patterns are run here through bash as written.
    #[test]
    fn older_readers_ignore_the_record_line() {
        fn first_line_077(reply: &[u8]) -> String {
            let mut buf = Vec::new();
            for &byte in reply {
                if buf.len() >= 256 || byte == b'\n' {
                    break;
                }
                buf.push(byte);
            }
            String::from_utf8(buf).unwrap()
        }
        fn parse_claim_token_077(t: &str) -> Option<ForkClaim> {
            let (kind, hex) = t.split_at_checked(1)?;
            if hex.len() != 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let u = u64::from_str_radix(hex, 16).ok()?;
            match kind {
                "Y" => Some(ForkClaim::Yielded(u)),
                "W" => Some(ForkClaim::Won(u)),
                "G" => Some(ForkClaim::FrozenGuests(u)),
                "R" => Some(ForkClaim::GiveWay(u)),
                _ => None,
            }
        }
        fn parse_tail_077<'a>(
            line: &'a str,
            expect_node: &str,
            expect_resource: &str,
        ) -> Option<(&'a str, Option<&'a str>)> {
            let mut parts = line.trim_end().split(' ');
            let gw_ok = parts.next().is_some_and(|g| g.chars().count() == 1);
            if !gw_ok
                || parts.next() != Some("twinstor1")
                || parts.next() != Some(expect_node)
                || parts.next() != Some(expect_resource)
            {
                return None;
            }
            let backing = parts.next()?;
            let rest: Vec<&str> = parts.collect();
            let claim = match rest.as_slice() {
                [] | ["B"] => None,
                [c] | [c, "B"] if parse_claim_token_077(c).is_some() => Some(*c),
                _ => return None,
            };
            Some((backing, claim))
        }
        let handler = r#"
            RES_SHORT=data; RESOURCE=twinstor-data
            line=$(printf '%s' "$REPLY" | head -c 192)
            case "$line" in
                *" twinstor1 "*" $RES_SHORT "*" B"*) echo bounce ;;
                *" twinstor1 "*" $RES_SHORT "*)      echo nobounce ;;
                *) echo unparsed ;;
            esac
            case "$line" in
                *" twinstor1 "*" ${RESOURCE#twinstor-} "*)
                    echo "$line" | awk -v r="${RESOURCE#twinstor-}" '
                        $2 == "twinstor1" && $4 == r { for (i = 6; i <= NF; i++) if ($i ~ /^W/ || $i == "B") { found = 1 } }
                        END { exit !found }' && echo objects || echo noobjects
                    ;;
            esac
        "#;
        let run_handler = |reply: &str| -> String {
            let out = std::process::Command::new("bash")
                .args(["-c", handler])
                .env("REPLY", reply)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        // The 0.7.8-rc.7 daemon's reader of the record line, verbatim from
        // 4d7d2e34 (src/peer_signal.rs `parse_acked`).
        fn parse_acked_rc7(bytes: &[u8]) -> PeerAcked {
            if bytes.is_empty() {
                return PeerAcked::Unreachable;
            }
            let text = String::from_utf8_lossy(bytes);
            let lines: Vec<&str> = text.split('\n').collect();
            // The last element follows the last newline: never a whole line.
            let whole = &lines[..lines.len() - 1];
            match whole
                .iter()
                .skip(1)
                .find_map(|l| l.trim_end().strip_prefix(ACKED_LINE_PREFIX))
            {
                Some("1") => PeerAcked::Record,
                Some("0") => PeerAcked::NoRecord,
                Some(_) => PeerAcked::Absent,
                None if whole.is_empty() => PeerAcked::Unreachable,
                None => PeerAcked::Absent,
            }
        }
        let dir = crate::heal_state::test_tmp_dir()
            .join(format!("twinstor-test-acked-old-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let rec = dir.join("acked-while-disconnected");
        let kept = dir.join("acked-kept-over-peer");
        std::fs::write(
            &rec,
            "at=1798175791\nwhy=DRBD cleared the freeze of this disconnect\n",
        )
        .unwrap();
        std::fs::write(
            &kept,
            crate::state_machine::kept_note_body(1_798_175_790, KeptOutcome::Match),
        )
        .unwrap();
        let long_list: Vec<std::net::Ipv4Addr> = (10..18)
            .map(|n| std::net::Ipv4Addr::new(192, 0, 2, n))
            .collect();
        for probe in [0, 1, 8] {
            for (claim, bounce) in [
                (None, false),
                (Some(ForkClaim::Won(0x711F_99C5_62B8_1B52)), false),
                (Some(ForkClaim::Yielded(0x711F_99C5_62B8_1B52)), true),
            ] {
                let b = test_beacon();
                b.set_acked_path(rec.to_str().unwrap());
                b.set_kept_path(kept.to_str().unwrap());
                b.set_guests_on_sr(Some(2), Duration::from_secs(15));
                if probe > 0 {
                    b.reset_list(&long_list[..probe]);
                }
                b.set_gateway(true);
                b.set_backing(crate::drbd::BackingMeta::Attached);
                b.set_claim(claim);
                b.set_bouncing(bounce);
                let with = b.wire_line();
                assert!(with.contains("acked=1\nacked_at="), "{with}");
                assert!(with.contains("acked_kept="), "{with}");
                assert!(with.ends_with("guests_on_sr=2\n"), "{with}");
                // What a 0.7.7 to rc.6 responder served: the first line and
                // the probe line.
                let without: String = with
                    .split_inclusive('\n')
                    .enumerate()
                    .filter(|(i, l)| *i == 0 || l.starts_with("probe="))
                    .map(|(_, l)| l)
                    .collect();
                let tag = format!("probe={probe} claim={claim:?} bounce={bounce}");
                // 0.7.7 daemon.
                let first = first_line_077(with.as_bytes());
                assert_eq!(first, first_line_077(without.as_bytes()), "{tag}");
                assert_eq!(
                    parse_tail_077(&first, "peer-node", "data")
                        .map(|(b, c)| (b.to_string(), c.map(str::to_string))),
                    Some(("O".to_string(), claim.map(|c| c.token()))),
                    "{tag}"
                );
                // rc.5 and rc.6 daemons.
                assert_eq!(
                    crate::client_probe::parse_reply(with.as_bytes()),
                    crate::client_probe::parse_reply(without.as_bytes()),
                    "{tag}"
                );
                // rc.7 daemon: still reads the record flag, both ways.
                assert_eq!(parse_acked_rc7(with.as_bytes()), PeerAcked::Record, "{tag}");
                let no_record = with
                    .replace("acked=1\n", "acked=0\n")
                    .split_inclusive('\n')
                    .filter(|l| !l.starts_with("acked_at="))
                    .collect::<String>();
                assert_eq!(
                    parse_acked_rc7(no_record.as_bytes()),
                    PeerAcked::NoRecord,
                    "{tag}"
                );
                // Handlers 0.7.7 to rc.8 (these readers are unchanged).
                assert_eq!(run_handler(&with), run_handler(&without), "{tag}");
                let expect_bounce = if bounce { "bounce" } else { "nobounce" };
                assert!(run_handler(&with).starts_with(expect_bounce), "{tag}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_peer_reading_counts_only_with_the_same_probe_list() {
        // A responder that serves a probe list, read whole by a host with a
        // probe and as one line or one byte by every other reader.
        let list: Vec<std::net::Ipv4Addr> = vec!["192.0.2.10".parse().unwrap()];
        let other: Vec<std::net::Ipv4Addr> = vec!["192.0.2.11".parse().unwrap()];
        let b = test_beacon();
        b.reset_list(&list);
        b.set_gateway(true);
        b.set_gateway(false);
        spawn_responder("127.0.0.14".to_string(), b.clone());
        tokio::time::sleep(Duration::from_millis(150)).await;
        let port = GATEWAY_SIGNAL_PORT;
        let reply = peer_reply_port("127.0.0.14", port).await;
        assert_eq!(
            reply.as_ref().and_then(|r| r.list.as_deref()),
            Some("192.0.2.10")
        );
        assert_eq!(
            peer_gateway_with_list(reply.as_ref(), &list),
            PeerGateway::Down
        );
        // Another list here: not a reading to act on.
        assert_eq!(
            peer_gateway_with_list(reply.as_ref(), &other),
            PeerGateway::Unknown
        );
        assert_eq!(
            peer_gateway_with_list(None, &list),
            PeerGateway::Unreachable
        );
        // A reader without the probe (this version with none, or an earlier
        // one) takes the first byte: a letter, never `0`.
        let byte = query_port("127.0.0.14", port).await.unwrap();
        assert!(byte.is_ascii_alphabetic());
        // And the line readers stop at the end of the first line.
        let line = query_line("127.0.0.14", port).await.unwrap();
        assert!(!line.contains("probe="), "{line}");
        assert!(parse_tail(&line, "peer-node", "data").is_some(), "{line}");
        // Nobody listening.
        assert!(peer_reply_port("127.0.0.15", port).await.is_none());
    }

    #[tokio::test]
    async fn booting_peer_reads_unknown_not_down() {
        // A peer that has never confirmed its gateway up serves '?', read as Unknown.
        // Separate loopback IP so the responder's port does not collide with the
        // other tests that bind 127.0.0.1:7900 (they run in parallel).
        let beacon = test_beacon();
        beacon.set_gateway(false); // boot: gateway not up yet
        spawn_responder("127.0.0.3".to_string(), beacon.clone());
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(peer_gateway("127.0.0.3").await, PeerGateway::Unknown);
    }

    #[tokio::test]
    async fn responder_and_query_roundtrip() {
        // The one-byte gateway read still works against the line-serving
        // responder in each state.
        let beacon = test_beacon();
        beacon.set_gateway(true);
        spawn_responder("127.0.0.1".to_string(), beacon.clone());
        // give the responder a moment to bind
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(peer_gateway("127.0.0.1").await, PeerGateway::Up);
        beacon.set_gateway(false);
        assert_eq!(peer_gateway("127.0.0.1").await, PeerGateway::Down);
    }

    #[tokio::test]
    async fn unreachable_when_nobody_listens() {
        // Port with no responder: Unreachable (the true-death reading).
        assert_eq!(peer_gateway("127.0.0.2").await, PeerGateway::Unreachable);
    }

    #[tokio::test]
    async fn backing_attestation_roundtrip_all_states_same_port() {
        use crate::drbd::BackingMeta;
        // One responder, one port: the gateway byte and the attestation share
        // the same reply. Separate loopback IP for parallel tests.
        let beacon = test_beacon();
        beacon.set_gateway(true);
        spawn_responder("127.0.0.4".to_string(), beacon.clone());
        // Bounded retry instead of a fixed sleep: a slow bind under CI load
        // must not read as Unreachable and flake the first assertion.
        let mut first = PeerBacking::Unreachable;
        for _ in 0..40 {
            first = peer_backing("127.0.0.4", "peer-node", "data").await;
            if first != PeerBacking::Unreachable {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Fresh beacon: unknown. A peer that has not probed yet must never
        // read as Destroyed.
        assert_eq!(first, PeerBacking::Unknown);
        for (meta, expect) in [
            (BackingMeta::Attached, PeerBacking::Attached),
            (BackingMeta::Destroyed, PeerBacking::Destroyed),
            (BackingMeta::Detached, PeerBacking::Detached),
            (BackingMeta::Absent, PeerBacking::Absent),
            (BackingMeta::Unknown, PeerBacking::Unknown),
        ] {
            beacon.set_backing(meta);
            assert_eq!(peer_backing("127.0.0.4", "peer-node", "data").await, expect);
        }
        // Identity mismatch: an answer from the wrong node or pool must read
        // Unknown even when its state says Destroyed.
        beacon.set_backing(BackingMeta::Destroyed);
        assert_eq!(
            peer_backing("127.0.0.4", "other-node", "data").await,
            PeerBacking::Unknown
        );
        assert_eq!(
            peer_backing("127.0.0.4", "peer-node", "other-res").await,
            PeerBacking::Unknown
        );
        // The one-byte gateway read against the same responder still works.
        assert_eq!(peer_gateway("127.0.0.4").await, PeerGateway::Up);
    }

    #[tokio::test]
    async fn backing_unreachable_when_nobody_listens() {
        // A dead peer (nothing on the port) reads as Unreachable: no
        // attestation, so never grounds for an automatic force-promote.
        assert_eq!(
            peer_backing("127.0.0.5", "peer-node", "data").await,
            PeerBacking::Unreachable
        );
    }

    #[tokio::test]
    async fn old_daemon_bare_byte_reads_as_no_attestation() {
        // A responder from before the backing attestation serves one gateway
        // byte. The attestation query against it must read Unknown, never
        // Destroyed.
        tokio::spawn(async {
            let l = TcpListener::bind(("127.0.0.13", GATEWAY_SIGNAL_PORT))
                .await
                .unwrap();
            loop {
                if let Ok((mut s, _)) = l.accept().await {
                    let _ = s.write_all(b"1").await;
                    let _ = s.shutdown().await;
                }
            }
        });
        let mut got = PeerBacking::Unreachable;
        for _ in 0..40 {
            got = peer_backing("127.0.0.13", "peer-node", "data").await;
            if got != PeerBacking::Unreachable {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(got, PeerBacking::Unknown);
        // The gateway reading on the same reply is intact.
        assert_eq!(peer_gateway("127.0.0.13").await, PeerGateway::Up);
    }

    #[test]
    fn backing_reply_parse_fails_closed() {
        // Malformed, truncated, wrong-protocol, and trailing-junk replies all
        // read Unknown, never Destroyed. Token 0 is the gateway byte.
        for bad in [
            "",
            "D",
            "1", // older daemon: bare gateway byte
            "1 twinstor1",
            "1 twinstor1 peer data",         // no state
            "1 twinstor1 peer data D extra", // trailing junk
            "1 twinstor2 peer data D",       // wrong protocol tag
            "1 twinstor1 other data D",      // wrong node
            "1 twinstor1 peer other D",      // wrong resource
            "1 twinstor1 peer data X",       // unknown state char
            "1 twinstor1 peer data DD",      // not a single char
            "11 twinstor1 peer data D",      // malformed gateway token
            "twinstor1 peer data D",         // missing gateway token
        ] {
            assert_eq!(
                parse_backing_reply(bad, "peer", "data"),
                PeerBacking::Unknown,
                "reply {bad:?} must fail closed"
            );
        }
        assert_eq!(
            parse_backing_reply("1 twinstor1 peer data D\n", "peer", "data"),
            PeerBacking::Destroyed
        );
        assert_eq!(
            parse_backing_reply("? twinstor1 peer data A", "peer", "data"),
            PeerBacking::Absent
        );
        // The bounce flag (stuck-WFBitMap auto-clear): the trailing B must not
        // change the attestation reading, and junk after it still fails closed.
        assert_eq!(
            parse_backing_reply("1 twinstor1 peer data O B\n", "peer", "data"),
            PeerBacking::Attached
        );
        assert_eq!(
            parse_backing_reply("1 twinstor1 peer data D B", "peer", "data"),
            PeerBacking::Destroyed
        );
        assert_eq!(
            parse_backing_reply("1 twinstor1 peer data D B x", "peer", "data"),
            PeerBacking::Unknown
        );
    }

    #[test]
    fn bounce_flag_wire_format() {
        // Byte 0 stays the gateway byte with the flag up (older daemons
        // unaffected), and the flag is a trailing " B" token.
        let b = test_beacon();
        b.set_gateway(true);
        b.set_backing(crate::drbd::BackingMeta::Attached);
        assert_eq!(
            b.wire_line(),
            "1 twinstor1 peer-node data O\nacked=0\nguests_on_sr=?\n"
        );
        b.set_bouncing(true);
        assert_eq!(
            b.wire_line(),
            "1 twinstor1 peer-node data O B\nacked=0\nguests_on_sr=?\n"
        );
        assert_eq!(b.wire_line().as_bytes()[0], b'1');
        b.set_bouncing(false);
        assert_eq!(
            b.wire_line(),
            "1 twinstor1 peer-node data O\nacked=0\nguests_on_sr=?\n"
        );
    }

    #[test]
    fn claim_token_rides_between_backing_and_bounce() {
        let b = test_beacon();
        b.set_gateway(true);
        b.set_backing(crate::drbd::BackingMeta::Attached);
        assert_eq!(
            b.wire_line(),
            "1 twinstor1 peer-node data O\nacked=0\nguests_on_sr=?\n",
            "no claim outside an episode"
        );
        b.set_claim(Some(ForkClaim::Yielded(0x35F4_1E02_F8DB_6890)));
        assert_eq!(
            b.wire_line(),
            "1 twinstor1 peer-node data O Y35F41E02F8DB6890\nacked=0\nguests_on_sr=?\n"
        );
        b.set_bouncing(true);
        assert_eq!(
            b.wire_line(),
            "1 twinstor1 peer-node data O Y35F41E02F8DB6890 B\nacked=0\nguests_on_sr=?\n"
        );
        b.set_bouncing(false);
        b.set_claim(Some(ForkClaim::Won(1)));
        assert_eq!(
            b.wire_line(),
            "1 twinstor1 peer-node data O W0000000000000001\nacked=0\nguests_on_sr=?\n"
        );
        b.set_claim(None);
        assert_eq!(
            b.wire_line(),
            "1 twinstor1 peer-node data O\nacked=0\nguests_on_sr=?\n"
        );
    }

    #[test]
    fn claim_reply_parse_fails_closed() {
        let y = "1 twinstor1 peer data O Y35F41E02F8DB6890";
        assert_eq!(
            parse_claim_reply(y, "peer", "data"),
            PeerClaim::Claim(ForkClaim::Yielded(0x35F4_1E02_F8DB_6890))
        );
        assert_eq!(
            parse_claim_reply(
                "1 twinstor1 peer data O W00000000000000FF B\n",
                "peer",
                "data"
            ),
            PeerClaim::Claim(ForkClaim::Won(0xFF))
        );
        assert_eq!(
            parse_claim_reply("1 twinstor1 peer data O\n", "peer", "data"),
            PeerClaim::None
        );
        assert_eq!(
            parse_claim_reply("1 twinstor1 peer data O B", "peer", "data"),
            PeerClaim::None
        );
        for bad in [
            "1",                                                           // older daemon: bare gateway byte
            "1 twinstor1 other data O Y35F41E02F8DB6890",                  // wrong node
            "1 twinstor1 peer other O Y35F41E02F8DB6890",                  // wrong resource
            "1 twinstor1 peer data O Y35F41E02F8DB689",                    // 15 hex digits
            "1 twinstor1 peer data O Y35F41E02F8DB6890X",                  // 17 chars of payload
            "1 twinstor1 peer data O Z35F41E02F8DB6890",                   // unknown kind
            "1 twinstor1 peer data O YZZZZZZZZZZZZZZZZ",                   // not hex
            "1 twinstor1 peer data O B Y35F41E02F8DB6890", // claim after the bounce flag
            "1 twinstor1 peer data O Y35F41E02F8DB6890 W35F41E02F8DB6890", // two claims
        ] {
            assert_eq!(
                parse_claim_reply(bad, "peer", "data"),
                PeerClaim::Unknown,
                "{bad}"
            );
        }
    }

    #[test]
    fn a_claim_does_not_change_the_backing_reading_or_the_bounce_flag() {
        assert_eq!(
            parse_backing_reply("1 twinstor1 peer data D Y35F41E02F8DB6890", "peer", "data"),
            PeerBacking::Destroyed
        );
        assert_eq!(
            parse_backing_reply(
                "1 twinstor1 peer data O W35F41E02F8DB6890 B",
                "peer",
                "data"
            ),
            PeerBacking::Attached
        );
        assert_eq!(
            parse_backing_reply("1 twinstor1 peer data O Q35F41E02F8DB6890", "peer", "data"),
            PeerBacking::Unknown
        );
        // The fence-peer script detects the bounce with the glob *" B"*: a claim
        // token never starts with B, so it cannot fake the flag, and the line
        // still ends with " B" while bouncing.
        for c in [
            ForkClaim::Yielded(0xBBBB_BBBB_BBBB_BBBB),
            ForkClaim::Won(0xB000_0000_0000_0000),
        ] {
            let b = test_beacon();
            b.set_claim(Some(c));
            assert!(!b.wire_line().contains(" B"), "{}", b.wire_line());
            b.set_bouncing(true);
            assert!(b.wire_line().lines().next().unwrap().ends_with(" B"));
        }
    }

    #[tokio::test]
    async fn claim_roundtrip_over_the_shared_port() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let b = PeerBeacon::new("peer", "data");
        b.set_claim(Some(ForkClaim::Yielded(0xABCDEF)));
        let line = b.wire_line();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = s.write_all(line.as_bytes()).await;
        });
        let got = query_line("127.0.0.1", port).await.unwrap();
        assert_eq!(
            parse_claim_reply(&got, "peer", "data"),
            PeerClaim::Claim(ForkClaim::Yielded(0xABCDEF))
        );
    }

    /// Without a record, a count stands for the daemon's whole refresh
    /// period (30 s plus a margin), so a reader between two counts gets the
    /// number; with a record here the 15 s bound of `--keep-this-copy`
    /// holds; never counted or failed: `?`.
    #[test]
    fn the_guest_count_stands_for_its_refresh_period() {
        let ago = |secs: u64| {
            std::time::Instant::now()
                .checked_sub(Duration::from_secs(secs))
                .unwrap()
        };
        let period = Duration::from_secs(40);
        assert_eq!(guests_token(Some((2, ago(25), period)), false), "2");
        assert_eq!(guests_token(Some((2, ago(39), period)), false), "2");
        assert_eq!(guests_token(Some((2, ago(45), period)), false), "?");
        assert_eq!(guests_token(Some((2, ago(25), period)), true), "?");
        assert_eq!(
            guests_token(Some((0, ago(4), Duration::from_secs(15))), true),
            "0"
        );
        assert_eq!(guests_token(None, false), "?");
    }
}
