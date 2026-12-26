//! `twinstor verify-and-repair`: compare the two copies with DRBD's online
//! verify and resync the blocks that differ from the copy holding the record
//! of writes acknowledged while disconnected (`state_machine::AckedRecord`).
//!
//! Why it exists: DRBD 9.2.16 can lift the fencing freeze of a disconnect by
//! itself (its after-fencing work acts on the state of an earlier connection),
//! so a Primary takes writes while disconnected under its old data generation,
//! and the next reconnect calls the copies identical ("no-sync by
//! rule=reconnected") and clears the bitmap of those blocks. Nothing in DRBD
//! remembers them afterwards. Online verify is the only primitive that marks
//! exactly the blocks that differ (on both sides), and `invalidate-remote
//! --reset-bitmap=no` from the copy holding the writes resyncs exactly those
//! marked blocks toward the peer while both keep serving (DRBD accepts a
//! Primary peer as the target of such a resync: drbd_state.c, the
//! WF_BITMAP_T check of a Primary with an UpToDate source).
//!
//! What it never does: pick a direction without a record on this host, or
//! by itself with a record on both hosts (each copy may then hold writes the
//! other lacks, and a resync copies whole blocks: only the operator's
//! `--keep-this-copy` chooses, once the other host runs no guest on the SR),
//! resync onto a copy a guest of the interval now reads (it moved to the
//! peer since and may hold the stale version of its blocks in memory), or
//! clear the record on anything but a verify that found nothing or a resync
//! that completed with the link held throughout. Verify marks survive only
//! while the link holds: a drop before the resync clears them at the next
//! no-sync reconnect, or carries them in whatever direction the data
//! generations then decide, so after any drop the command stops and asks to
//! be run again.

use std::time::Duration;

use anyhow::Result;

use crate::config::Config;
use crate::loser_boundary::GuestRef;
use crate::peer_signal::{KeptOutcome, PeerAcked, PeerGuests, PeerRecord};
use crate::render::CliError;
use crate::state_machine::RecordGuests;

/// What the command does, from what this host and the peer hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Verify, then resync what differs from this copy to the peer, then
    /// clear the record.
    Repair,
    /// Both hosts hold a record and the operator chose this copy: verify,
    /// resync what differs from this copy to the peer, clear both records.
    KeepThisCopy,
    /// Verify and report only; the reason is printed.
    VerifyOnly(String),
}

/// How the command was asked to run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mode {
    pub verify_only: bool,
    pub keep_this_copy: bool,
    pub guests_checked: bool,
    pub yes: bool,
    /// The verify rate cap in MiB/s (0: the configured rates).
    pub rate_mib: u64,
    /// Compare the whole device even when the record names the only
    /// ranges left to compare.
    pub full: bool,
}

/// The plan, or why the command refuses (what, next). Pure.
pub fn plan(
    node: &str,
    peer: &str,
    have_record: bool,
    mode: Mode,
    peer_rec: &PeerRecord,
) -> std::result::Result<Plan, (String, String)> {
    let peer_acked = peer_rec.acked;
    if mode.keep_this_copy {
        if mode.verify_only {
            return Err((
                "--keep-this-copy and --verify-only exclude each other: nothing was changed".into(),
                "run `twinstor verify-and-repair --verify-only` to count the blocks that differ, \
                 then `twinstor verify-and-repair --keep-this-copy` to keep this copy"
                    .into(),
            ));
        }
        return match (have_record, peer_acked) {
            (true, PeerAcked::Record) => Ok(Plan::KeepThisCopy),
            (false, _) => Err((
                format!(
                    "{node} holds no record of writes acknowledged while disconnected: \
                     --keep-this-copy is only for the case where both hosts hold one, and \
                     nothing was changed"
                ),
                format!(
                    "see `twinstor status` on both hosts; with a record on {peer} only, the \
                     repair runs on {peer} (`twinstor verify-and-repair` there)"
                ),
            )),
            (true, PeerAcked::NoRecord) => Err((
                format!(
                    "{peer} holds no record of its own, so there are not two copies to choose \
                     between: nothing was changed"
                ),
                "run `twinstor verify-and-repair` here without --keep-this-copy".into(),
            )),
            (true, PeerAcked::Absent) => Err(older_peer(peer)),
            (true, PeerAcked::Unreachable) => Err(unreachable_peer(peer)),
        };
    }
    if mode.verify_only {
        return Ok(Plan::VerifyOnly(
            "--verify-only: the copies are compared, nothing is resynced or cleared".into(),
        ));
    }
    match (have_record, peer_acked) {
        (true, PeerAcked::NoRecord) => Ok(Plan::Repair),
        (true, PeerAcked::Record) => Err((
            format!(
                "both {node} and {peer} hold a record of writes acknowledged while the hosts \
                 were disconnected: nothing was changed"
            ),
            crate::state_machine::both_records_text(
                node,
                peer,
                crate::state_machine::peer_record_when(peer_rec).as_deref(),
            ),
        )),
        (true, PeerAcked::Absent) => Err(older_peer(peer)),
        (true, PeerAcked::Unreachable) => Err(unreachable_peer(peer)),
        (false, PeerAcked::Record) => Ok(Plan::VerifyOnly(format!(
            "{node} holds no record, and {peer} does: the repair runs on {peer} (`twinstor \
             verify-and-repair` there); here the copies are only compared"
        ))),
        (false, _) => Ok(Plan::VerifyOnly(format!(
            "{node} holds no record of writes acknowledged while disconnected, so the copies \
             are only compared: without a record no direction is known for a resync"
        ))),
    }
}

fn older_peer(peer: &str) -> (String, String) {
    (
        format!(
            "{peer} runs a TwinStor version that does not say whether it holds such a record \
             too, so the direction of a resync cannot be checked: nothing was changed"
        ),
        format!("upgrade {peer} to TwinStor 0.7.8 or later, then run this again"),
    )
}

fn unreachable_peer(peer: &str) -> (String, String) {
    (
        format!(
            "{peer}'s beacon did not answer, so whether it holds such a record too is not \
             known: nothing was changed"
        ),
        "check that the twinstor daemon runs on the other host and that the hosts reach each \
         other, then run this again"
            .into(),
    )
}

/// Guests as `name (uuid)`, for the refusals.
fn guest_names(guests: &[GuestRef]) -> String {
    guests
        .iter()
        .map(|g| {
            if g.name.is_empty() {
                g.uuid.clone()
            } else {
                format!("{} ({})", g.name, g.uuid)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Why `--keep-this-copy` must not resync onto the peer now (what, next),
/// from the peer's own count of its guests with a disk on the SR (its
/// beacon) and, when XAPI answered, the guests XAPI places there. A resync
/// onto the peer's copy changes blocks under any guest running there, and
/// the guests that ran there during its interval would keep the version
/// they read in memory: none may run. The beacon is the authority (a
/// local count on the peer); XAPI only adds names, or a guest the count
/// has not seen yet. `None`: nothing runs there. Pure.
pub fn keep_guest_refusal(
    peer: &str,
    count: PeerGuests,
    on_peer: Option<&[GuestRef]>,
) -> Option<(String, String)> {
    let shut = |gs: &[GuestRef]| -> String {
        if gs.is_empty() {
            format!(
                "shut down every guest with a disk on the TwinStor SR that runs on {peer} \
                 (`xe vm-list resident-on=<{peer}'s host uuid>`)"
            )
        } else {
            let cmds: Vec<String> = gs
                .iter()
                .map(|g| format!("`xe vm-shutdown uuid={}`", g.uuid))
                .collect();
            format!(
                "shut them down first ({}), or move them to this host",
                cmds.join(", ")
            )
        }
    };
    let listed = on_peer.unwrap_or(&[]);
    match count {
        PeerGuests::Absent => Some((
            format!(
                "{peer} runs a TwinStor version that does not report its guests on the SR, so \
                 whether a guest there would see its disk change cannot be checked: nothing was \
                 changed"
            ),
            format!("upgrade {peer} to TwinStor 0.7.8 or later, then run this again"),
        )),
        PeerGuests::Unreachable => Some(unreachable_peer(peer)),
        PeerGuests::Unknown => Some((
            format!(
                "{peer} has no current count of its guests on the SR (its beacon serves \
                 `guests_on_sr=?`: its daemon has not counted them since it started, or its last \
                 count failed): nothing was changed"
            ),
            format!(
                "retry in a moment ({peer}'s daemon counts them every 5 s while it holds a \
                 record); if it keeps refusing, check `twinstor status` on {peer} (its daemon \
                 must run)"
            ),
        )),
        PeerGuests::Count(n) if n > 0 => Some((
            format!(
                "{peer} runs {n} guest{} with a disk on the TwinStor SR{}: resyncing onto \
                 {peer}'s copy would change blocks under {}, so nothing was changed",
                if n == 1 { "" } else { "s" },
                if listed.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", guest_names(listed))
                },
                if n == 1 { "it" } else { "them" }
            ),
            format!("{}, then run this again", shut(listed)),
        )),
        PeerGuests::Count(_) if !listed.is_empty() => Some((
            format!(
                "XAPI places guests with a disk on the TwinStor SR on {peer} ({}), though \
                 {peer}'s own count is 0 (a guest starting, or a stale XAPI record): nothing \
                 was changed",
                guest_names(listed)
            ),
            format!("{}, then run this again", shut(listed)),
        )),
        PeerGuests::Count(_) => None,
    }
}

/// Whether a guest of the record now runs on the peer (one-record repair):
/// it ran here during the interval, moved to the peer since, and has been
/// reading the peer's stale version of its blocks; the repair would change
/// those under it. `Ok(Some(warning))` when the check cannot be made and
/// `--guests-checked` takes the operator's word for it; `Err((what, next))`
/// to refuse. `on_peer`: the guests XAPI places on the peer with a disk on
/// the SR (`None`: XAPI did not answer). Pure.
pub fn moved_guest_refusal(
    node: &str,
    peer: &str,
    when: &str,
    guests: &RecordGuests,
    on_peer: Option<&[GuestRef]>,
    guests_checked: bool,
) -> std::result::Result<Option<String>, (String, String)> {
    let unchecked = |why: String| -> std::result::Result<Option<String>, (String, String)> {
        if guests_checked {
            Ok(Some(format!(
                "warning: {why}. With --guests-checked the command takes your word that no guest \
                 that ran on {node} at {when} runs on {peer} now. If one does, the resync \
                 changes blocks of its disks that it may have read in their stale version since \
                 it moved, which can corrupt its data: stop now (Ctrl-C) if unsure."
            )))
        } else {
            Err((
                format!("{why}: nothing was changed"),
                format!(
                    "make sure that no guest that ran on {node} at {when} runs on {peer} now \
                     (moved or restarted there since): move such a guest back to {node} or shut \
                     it down, then run `twinstor verify-and-repair --guests-checked`"
                ),
            ))
        }
    };
    let list = match guests {
        RecordGuests::Known(l) => l,
        RecordGuests::NotWritten | RecordGuests::Unknown => {
            return unchecked(format!(
                "the record does not list the guests that ran on {node} when it was written \
                 (the daemon saw it too late, or could not list them then), so whether one of \
                 them now runs on {peer} cannot be checked"
            ));
        }
    };
    if list.is_empty() {
        return Ok(None);
    }
    let Some(on_peer) = on_peer else {
        return unchecked(format!(
            "XAPI did not answer, so whether one of the guests that ran on {node} at {when} now \
             runs on {peer} cannot be checked"
        ));
    };
    let moved: Vec<GuestRef> = on_peer
        .iter()
        .filter(|g| list.iter().any(|u| u.eq_ignore_ascii_case(&g.uuid)))
        .cloned()
        .collect();
    if moved.is_empty() {
        return Ok(None);
    }
    let cmds: Vec<String> = moved
        .iter()
        .map(|g| format!("`xe vm-migrate uuid={} host={node}`", g.uuid))
        .collect();
    Err((
        format!(
            "{} ran on {node} at {when} and now run{} on {peer}: since moving it has been reading \
             {peer}'s copy, which may lack that interval's writes, and the resync would change \
             those blocks under it: nothing was changed",
            guest_names(&moved),
            if moved.len() == 1 { "s" } else { "" }
        ),
        format!(
            "move {} back to {node} ({}) or shut {} down, then run this again",
            if moved.len() == 1 { "it" } else { "them" },
            cmds.join(", "),
            if moved.len() == 1 { "it" } else { "them" }
        ),
    ))
}

/// Why the pair cannot be verified now (what, next), from `drbdadm status`.
/// Pure.
pub fn pair_refusal(s: &crate::drbd::DrbdStatus) -> Option<(String, String)> {
    use crate::drbd::{ConnectionState, DiskState};
    if s.connection != ConnectionState::Connected {
        return Some((
            format!(
                "the pair is not Connected (DRBD is {:?}): an online verify needs the link",
                s.connection
            ),
            "wait until `twinstor status` shows the pair Connected and both copies UpToDate, \
             then run this again"
                .into(),
        ));
    }
    if s.disk != DiskState::UpToDate || s.peer_disk != Some(DiskState::UpToDate) {
        return Some((
            format!(
                "both copies must be UpToDate (this copy {:?}, the peer's {:?})",
                s.disk, s.peer_disk
            ),
            "wait until a resync in progress has finished (`twinstor status`), then run this \
             again"
                .into(),
        ));
    }
    None
}

/// The peer device's progress, from `drbdsetup status <res> --verbose
/// --statistics`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Progress {
    pub connection: String,
    pub replication: String,
    pub peer_disk: String,
    pub done: Option<f64>,
    pub out_of_sync_kib: Option<u64>,
}

/// Parse the peer device of a `drbdsetup status --verbose --statistics`
/// dump (one peer). Pure.
pub fn parse_progress(text: &str) -> Progress {
    let mut p = Progress::default();
    for word in text.split_whitespace() {
        if let Some(v) = word.strip_prefix("connection:") {
            p.connection = v.to_string();
        } else if let Some(v) = word.strip_prefix("replication:") {
            p.replication = v.to_string();
        } else if let Some(v) = word.strip_prefix("peer-disk:") {
            p.peer_disk = v.to_string();
        } else if let Some(v) = word.strip_prefix("done:") {
            p.done = v.parse().ok();
        } else if let Some(v) = word.strip_prefix("out-of-sync:") {
            p.out_of_sync_kib = v.parse().ok();
        }
    }
    p
}

/// What this boot's kernel log says about a verify started after `mark`
/// (the command's own kernel mark, or else the last "Starting Online Verify"
/// of the resource).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifyLog {
    /// "Online verify done" logged.
    pub done: bool,
    /// "Online verify found N 4k blocks out of sync!" (0 when not logged
    /// with a done line).
    pub found: u64,
    /// "but N 4k blocks skipped" (blocks with writes in flight).
    pub skipped: u64,
    /// The link dropped (`conn( Connected -> `) after the mark.
    pub dropped: bool,
    /// The mark was found.
    pub marked: bool,
}

/// Read the verify's outcome from the kernel log after `mark`. Pure.
pub fn read_verify_log(dmesg: &str, resource: &str, mark: &str) -> VerifyLog {
    let named = format!("drbd {resource} ");
    let volume = format!("drbd {resource}/");
    let mut v = VerifyLog::default();
    let start = if !mark.is_empty() && dmesg.contains(mark) {
        v.marked = true;
        dmesg.rfind(mark).unwrap_or(0)
    } else {
        dmesg
            .lines()
            .rfind(|l| l.contains(&volume) && l.contains("Starting Online Verify"))
            .and_then(|l| dmesg.rfind(l))
            .unwrap_or(dmesg.len())
    };
    for line in dmesg[start..].lines() {
        if line.contains(&named) && line.contains("conn( Connected -> ") {
            v.dropped = true;
        } else if line.contains(&volume) && line.contains("Online verify done") {
            v.done = true;
            v.skipped = line
                .split(" but ")
                .nth(1)
                .and_then(|r| r.split_whitespace().next())
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
        } else if line.contains(&volume)
            && let Some(rest) = line.split("Online verify found ").nth(1)
        {
            v.found = rest
                .split_whitespace()
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
        }
    }
    v
}

/// A range of the device, in 512-byte sectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub start: u64,
    pub size: u64,
}

impl Range {
    /// `<start>+<size>` sectors, as the record keeps it.
    pub fn token(&self) -> String {
        format!("{}+{}", self.start, self.size)
    }

    pub fn parse(t: &str) -> Option<Self> {
        let (a, b) = t.trim().split_once('+')?;
        Some(Range {
            start: a.parse().ok()?,
            size: b.parse().ok().filter(|n| *n > 0)?,
        })
    }

    /// In words: the sector range and its byte offset on the device.
    pub fn words(&self) -> String {
        format!(
            "sectors {}-{} (bytes {} to {} of the device)",
            self.start,
            self.start + self.size - 1,
            self.start * 512,
            (self.start + self.size) * 512 - 1
        )
    }
}

/// The ranges this host's kernel log names as skipped by the verify after
/// `mark` ("Skipped verify, too busy: start=S, size=N (sectors)", printed by
/// DRBD for each run of consecutive skipped blocks): blocks a request of a
/// guest overlapped while they were compared (an application request in
/// flight in DRBD's interval tree on either host, drbd_sender.c
/// `w_e_end_ov_reply`, drbd_receiver.c). Without the mark, nothing: ranges
/// from an earlier verify must not be taken for this one's. Pure.
pub fn read_skipped_ranges(dmesg: &str, resource: &str, mark: &str) -> Vec<Range> {
    let volume = format!("drbd {resource}/");
    if mark.is_empty() || !dmesg.contains(mark) {
        return Vec::new();
    }
    let start = dmesg.rfind(mark).unwrap_or(0);
    let mut out = Vec::new();
    for line in dmesg[start..].lines() {
        if !line.contains(&volume) {
            continue;
        }
        let Some(rest) = line.split("Skipped verify, too busy: ").nth(1) else {
            continue;
        };
        let field = |k: &str| {
            rest.split(|c: char| c == ',' || c.is_whitespace())
                .find_map(|w| w.strip_prefix(k))
                .and_then(|v| v.parse::<u64>().ok())
        };
        if let (Some(start), Some(size)) = (field("start="), field("size="))
            && size > 0
        {
            out.push(Range { start, size });
        }
    }
    out
}

/// One drop or stop while the command waited, in words: the record stays.
fn interrupted(what: &str) -> CliError {
    CliError::new(
        format!("{what}: the record was not cleared"),
        "the blocks the verify marked are lost at the next reconnect, or may travel in either \
         direction with a later resync, so nothing can be concluded from this run; once the \
         pair is Connected and both copies are UpToDate, run `twinstor verify-and-repair` again",
    )
}

fn say(text: &str) {
    println!("{}", crate::client_probe::wrapped(text, 78));
}

async fn progress(res: &str) -> Option<Progress> {
    crate::cmd::cmd_output_for(
        "drbdsetup",
        &["status", res, "--verbose", "--statistics"],
        15,
    )
    .await
    .ok()
    .map(|t| parse_progress(&t))
}

async fn kernel_log() -> Option<String> {
    crate::cmd::cmd_output_for("dmesg", &[], 10).await.ok()
}

/// Wait while `busy` holds, polling every `poll`, printing progress at each
/// whole percent when `report`; `Err` on a lost link or when nothing moved
/// for `stall`.
async fn wait_while(
    res: &str,
    what: &str,
    stall: Duration,
    poll: Duration,
    report: bool,
    busy: impl Fn(&Progress) -> bool,
) -> std::result::Result<Progress, CliError> {
    let mut last_done: Option<f64> = None;
    let mut last_shown: Option<u64> = None;
    let mut moved_at = std::time::Instant::now();
    loop {
        let Some(p) = progress(res).await else {
            tokio::time::sleep(poll).await;
            if moved_at.elapsed() >= stall {
                return Err(interrupted(&format!(
                    "the DRBD status stayed unreadable during the {what}"
                )));
            }
            continue;
        };
        if p.connection != "Connected" {
            return Err(interrupted(&format!(
                "the link dropped during the {what} (connection {})",
                p.connection
            )));
        }
        if !busy(&p) {
            return Ok(p);
        }
        if p.done != last_done {
            if let Some(d) = p.done
                && report
                && last_shown != Some(d as u64)
            {
                println!("  {what}: {d:.0}% done");
                last_shown = Some(d as u64);
            }
            last_done = p.done;
            moved_at = std::time::Instant::now();
        } else if moved_at.elapsed() >= stall {
            return Err(CliError::new(
                format!(
                    "the {what} made no progress for {} minutes: stopped waiting (DRBD carries on \
                     with it; the record was not cleared)",
                    stall.as_secs() / 60
                ),
                "follow it with `drbdsetup status --verbose --statistics`, and run `twinstor \
                 verify-and-repair` again once it has ended",
            ));
        }
        tokio::time::sleep(poll).await;
    }
}

/// The verify rate this command uses unless told otherwise, in MiB/s. A
/// whole-device verify on the fate-shared test pool ran at about 150 MB/s,
/// DRBD's controller left uncapped (c-max-rate 800M), and the guests' write
/// latency went from a 6 ms median to 157 to 234 ms for all 23 minutes (they
/// completed about 15 % of their usual writes): the verify reads the whole
/// device on both hosts, and its read queue starves the guests' writes.
/// DRBD's own yield to application I/O (c-min-rate, 62M there) did not hold
/// it near that rate either; why is not proven (the yield engages only when
/// the backing disk shows more than 64 sectors of other I/O since its last
/// check, and starved guests may not). A fifth of that rate leaves most of
/// the disks to the guests; its impact has not been measured yet.
pub const DEFAULT_RATE_MIB: u64 = 30;

/// Where the command keeps the rates it replaced for the run, so that a
/// command killed before it restored them is undone: by the next run, or by
/// the daemon (`restore_stale_rate_override`).
pub(crate) fn rate_override_marker() -> String {
    crate::heal_state::state_path("/run/twinstor/verify-rate-override")
}

/// The rates that bound an online verify on the peer device, in KiB/s,
/// from `drbdsetup show --show-defaults <res>` (the connection's volume).
/// They bound a verify as they bound a resync: `make_ov_request` takes its
/// request count from the resync controller (`drbd_rs_number_requests`),
/// which with `c-plan-ahead` > 0 caps each 100 ms turn at `c-max-rate` and
/// with `c-plan-ahead` 0 uses `resync-rate`; and `c-min-rate` is the rate
/// below which it no longer yields to application I/O
/// (`drbd_rs_c_min_rate_throttle`) (drbd_sender.c, drbd_receiver.c, 9.2.16).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifyRates {
    pub c_max_k: u64,
    pub resync_k: u64,
    pub plan_ahead: u64,
    /// `None` when the dump does not show it.
    pub c_min_k: Option<u64>,
}

/// Parse the peer device's rates (see `VerifyRates`). Pure.
pub fn parse_peer_device_rates(show: &str) -> Option<VerifyRates> {
    let conn = show.find("connection {")?;
    let tail = &show[conn..];
    let word = |key: &str| -> Option<&str> {
        let line = tail
            .lines()
            .map(str::trim)
            .find(|l| l.split_whitespace().next() == Some(key))?;
        Some(line.split_whitespace().nth(1)?.trim_end_matches(';'))
    };
    Some(VerifyRates {
        c_max_k: word("c-max-rate").and_then(parse_kib)?,
        resync_k: word("resync-rate").and_then(parse_kib)?,
        plan_ahead: word("c-plan-ahead")
            .and_then(|v| v.parse().ok())
            .unwrap_or(20),
        c_min_k: word("c-min-rate").and_then(parse_kib),
    })
}

/// The rates in force on the peer device now, `None` when unreadable.
async fn read_rates(res: &str) -> Option<VerifyRates> {
    let show = crate::cmd::cmd_output_for("drbdsetup", &["show", "--show-defaults", res], 15)
        .await
        .ok()?;
    parse_peer_device_rates(&show)
}

/// What bounds this run's verify, for the plan text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifySpeed {
    /// This command's cap, in KiB/s.
    Capped(u64),
    /// The configured rates (`--rate 0`, or already at or below the cap).
    Configured(VerifyRates),
    /// The configured rates, unread.
    Unknown,
}

/// The speed that applies to a run asking for `rate_mib` (0: the
/// configured rates), as `cap_rate` decides it. Pure.
pub fn verify_speed(rates: Option<VerifyRates>, rate_mib: u64) -> VerifySpeed {
    let cap = rate_mib * 1024;
    match rates {
        Some(r) if rate_mib == 0 || (r.c_max_k != 0 && r.c_max_k <= cap && r.resync_k <= cap) => {
            VerifySpeed::Configured(r)
        }
        _ if rate_mib > 0 => VerifySpeed::Capped(cap),
        _ => VerifySpeed::Unknown,
    }
}

/// A DRBD rate as `drbdsetup show` prints it (`819200k`, `800M`, a bare
/// number in KiB), in KiB. Pure.
fn parse_kib(v: &str) -> Option<u64> {
    let (num, mult) = match v.chars().last()? {
        'k' | 'K' => (&v[..v.len() - 1], 1),
        'M' | 'm' => (&v[..v.len() - 1], 1024),
        'G' | 'g' => (&v[..v.len() - 1], 1024 * 1024),
        c if c.is_ascii_digit() => (v, 1),
        _ => return None,
    };
    num.parse::<u64>().ok().map(|n| n * mult)
}

/// The rates a run replaced, and how to put them back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateOverride {
    pub res: String,
    pub node_id: String,
    pub c_max_rate_k: u64,
    pub resync_rate_k: u64,
}

impl RateOverride {
    fn body(&self) -> String {
        format!(
            "pid={}\nres={}\nnode_id={}\nc_max_rate={}\nresync_rate={}\n",
            std::process::id(),
            self.res,
            self.node_id,
            self.c_max_rate_k,
            self.resync_rate_k
        )
    }
}

/// Parse the marker: its owner's pid and the rates to restore. Pure.
pub fn parse_rate_override(text: &str) -> Option<(u32, RateOverride)> {
    let get = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(k).and_then(|v| v.strip_prefix('=')))
            .map(str::trim)
    };
    Some((
        get("pid")?.parse().ok()?,
        RateOverride {
            res: get("res")?.to_string(),
            node_id: get("node_id")?.to_string(),
            c_max_rate_k: get("c_max_rate")?.parse().ok()?,
            resync_rate_k: get("resync_rate")?.parse().ok()?,
        },
    ))
}

async fn set_rates(res: &str, node_id: &str, c_max_k: u64, resync_k: u64) -> bool {
    crate::cmd::run_cmd_for(
        "drbdsetup",
        &[
            "peer-device-options",
            res,
            node_id,
            "0",
            &format!("--c-max-rate={c_max_k}k"),
            &format!("--resync-rate={resync_k}k"),
        ],
        15,
    )
    .await
    .is_ok()
}

/// Cap the verify (and the resync that may follow) at `rate_mib` MiB/s on
/// this peer device for the run, after recording what to restore. Only
/// these two options change (`drbdsetup peer-device-options` without
/// `--set-defaults` leaves the others as they are, drbd_nl.c
/// `drbd_adm_peer_device_opts`); the verify's target side only answers this
/// host's requests, so this host's cap bounds both. `Ok(None)`: no cap
/// asked (`--rate 0`), or the configured ceiling is already lower.
async fn cap_rate(
    res: &str,
    node_id: &str,
    rate_mib: u64,
    rates: Option<VerifyRates>,
) -> std::result::Result<Option<RateOverride>, CliError> {
    if rate_mib == 0 {
        return Ok(None);
    }
    let Some(VerifyRates {
        c_max_k: c_max,
        resync_k: resync,
        ..
    }) = rates
    else {
        return Err(CliError::new(
            "the current resync rates could not be read (drbdsetup show --show-defaults), so a \
             cap could not be restored afterwards: nothing was changed",
            "run this again; `--rate 0` runs the verify at the configured rates (see the \
             impact in `twinstor verify-and-repair --help`)",
        ));
    };
    let cap = rate_mib * 1024;
    if c_max != 0 && c_max <= cap && resync <= cap {
        return Ok(None);
    }
    let o = RateOverride {
        res: res.to_string(),
        node_id: node_id.to_string(),
        c_max_rate_k: c_max,
        resync_rate_k: resync,
    };
    crate::state_machine::write_file_durably(&rate_override_marker(), &o.body()).map_err(|e| {
        CliError::new(
            format!("could not record the rates to restore ({e}): nothing was changed"),
            "check /run/twinstor, then run this again",
        )
    })?;
    if !set_rates(res, node_id, cap, cap).await {
        let _ = std::fs::remove_file(rate_override_marker());
        return Err(CliError::new(
            "DRBD refused the verify rate cap (drbdsetup peer-device-options): nothing was \
             changed",
            "run this again, or with `--rate 0` at the configured rates",
        ));
    }
    Ok(Some(o))
}

/// Put back the rates a run replaced, and remove its marker.
async fn restore_rates(o: &RateOverride) -> bool {
    let ok = set_rates(&o.res, &o.node_id, o.c_max_rate_k, o.resync_rate_k).await;
    if ok {
        let _ = std::fs::remove_file(rate_override_marker());
    }
    ok
}

/// A marker left by a run that did not restore its rates (killed, or the
/// host's command died): restore them once its process is gone. Called by
/// the next run and by the daemon. A marker whose process still runs is
/// that run's own. `Some(true)` when restored now.
pub(crate) async fn restore_stale_rate_override() -> Option<bool> {
    let text = std::fs::read_to_string(rate_override_marker()).ok()?;
    let Some((pid, o)) = parse_rate_override(&text) else {
        let _ = std::fs::remove_file(rate_override_marker());
        return Some(false);
    };
    if std::path::Path::new(&format!("/proc/{pid}")).exists() {
        return None;
    }
    // The verify it started may still run in the kernel: put the rates back
    // only once it has ended, or it would go on uncapped.
    if progress(&o.res)
        .await
        .is_none_or(|p| p.replication.starts_with("Verify"))
    {
        return None;
    }
    Some(restore_rates(&o).await)
}

/// The device size in bytes (`blockdev --getsize64`), for the duration.
async fn device_bytes(dev: &std::path::Path) -> Option<u64> {
    crate::cmd::cmd_output_for("blockdev", &["--getsize64", &dev.to_string_lossy()], 10)
        .await
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// What the verify costs, said before it starts: its rate, its expected
/// duration from the device size and the rate that will apply, and its
/// expected impact on the guests, measured where it was. Uncapped, the real
/// speed depends on the disks (a verify reads both copies; it sends digests,
/// not data, so the link matters less): a range from the configured
/// ceiling to the floor DRBD keeps while yielding to the guests. Pure.
pub fn verify_cost_text(bytes: Option<u64>, speed: VerifySpeed, ranges: Option<usize>) -> String {
    if let Some(n) = ranges {
        return format!(
            "comparing only the {n} block range{} the last run could not compare (read-only, \
             seconds)...",
            if n == 1 { "" } else { "s" }
        );
    }
    let size = bytes.map_or("the whole device".to_string(), |b| {
        format!(
            "the whole device ({:.0} GiB)",
            b as f64 / (1u64 << 30) as f64
        )
    });
    let at = |k: u64| bytes.map(|b| duration_text(b / (k * 1024)));
    let mib = |k: u64| k / 1024;
    let impact_uncapped = "Expect the guests to slow down sharply meanwhile: on the \
                           fate-shared test pool an uncapped verify ran at about 150 MB/s and \
                           raised the guests' write latency from a 6 ms median to 157 to 234 ms \
                           for its whole 23 minutes, with stalls up to 9.6 s in its first \
                           minute...";
    match speed {
        VerifySpeed::Capped(cap) => {
            let dur = at(cap).map_or(String::new(), |d| {
                format!(", about {d} (longer if the disks cannot keep up)")
            });
            format!(
                "comparing {size} with DRBD's online verify (read-only) at most {} MiB/s{dur} \
                 (`--rate <MiB/s>` goes faster; the previous rates are put back afterwards). The \
                 verify reads the whole device on both hosts while the guests run: expect them to \
                 be slower meanwhile. At this rate the impact has not been measured yet; \
                 uncapped (about 150 MB/s on the fate-shared test pool) it raised the guests' \
                 write latency from a 6 ms median to 157 to 234 ms for the whole verify...",
                mib(cap)
            )
        }
        VerifySpeed::Configured(r) if r.plan_ahead == 0 && r.resync_k > 0 => {
            let dur = at(r.resync_k).map_or(String::new(), |d| {
                format!(", about {d} (longer if the disks cannot keep up)")
            });
            format!(
                "comparing {size} with DRBD's online verify (read-only) at the configured fixed \
                 rate (resync-rate {} MiB/s, c-plan-ahead 0){dur}. {impact_uncapped}",
                mib(r.resync_k)
            )
        }
        VerifySpeed::Configured(r) => {
            let fast = (r.c_max_k > 0).then(|| at(r.c_max_k)).flatten().map(|d| {
                format!(
                    "about {d} at the configured ceiling (c-max-rate {} MiB/s)",
                    mib(r.c_max_k)
                )
            });
            let slow = r
                .c_min_k
                .filter(|k| *k > 0 && (r.c_max_k == 0 || *k < r.c_max_k))
                .and_then(|k| {
                    at(k).map(|d| {
                        format!(
                            "about {d} if the guests keep the disks busy and DRBD slows it down to \
                             c-min-rate {} MiB/s",
                            mib(k)
                        )
                    })
                });
            let dur = match (fast, slow) {
                (Some(f), Some(s)) => format!(": between {f} and {s}"),
                (Some(f), None) => format!(": at least {f}"),
                (None, Some(s)) => format!(": at most {s}"),
                (None, None) => String::new(),
            };
            format!(
                "comparing {size} with DRBD's online verify (read-only) at the configured resync \
                 rates (--rate 0){dur}; the real speed depends on the disks and the link (on the \
                 test pools, with c-max-rate 800 MiB/s, it ran at about 150 MB/s on one and 525 \
                 MB/s on the other). {impact_uncapped}"
            )
        }
        VerifySpeed::Unknown => format!(
            "comparing {size} with DRBD's online verify (read-only) at the configured resync \
             rates (--rate 0; they could not be read, so no duration is given). \
             {impact_uncapped}"
        ),
    }
}

/// Seconds in words (minutes, or hours and minutes). Pure.
pub fn duration_text(secs: u64) -> String {
    let mins = secs.div_ceil(60).max(1);
    if mins < 60 {
        format!("{mins} min")
    } else {
        format!("{} h {:02} min", mins / 60, mins % 60)
    }
}

/// Leave the outcome for the daemon's alert, then remove the record.
fn clear_record(outcome: &str) {
    let _ = crate::state_machine::write_file_durably(
        &crate::state_machine::acked_cleared_note(),
        &format!("{outcome}\n"),
    );
    let _ = std::fs::remove_file(crate::state_machine::acked_record_marker());
}

/// The guests XAPI places on the peer with a disk on the SR (`None`: XAPI
/// did not answer one of the reads).
async fn guests_on_peer() -> Option<Vec<GuestRef>> {
    let sr = crate::xapi::twinstor_sr_uuid().await?;
    let this = crate::xapi::local_host_uuid().await?;
    let peer = crate::xapi::peer_host_uuid(&this).await?;
    crate::xapi::guests_on_sr_of_host(&peer, &sr).await
}

/// The one-record trap check (see `moved_guest_refusal`), printing its
/// warning when `--guests-checked` stands in for it.
async fn check_moved_guests(
    node: &str,
    peer: &str,
    record: &crate::state_machine::AckedRecord,
    guests_checked: bool,
) -> std::result::Result<(), CliError> {
    let on_peer = match &record.guests {
        RecordGuests::Known(l) if !l.is_empty() => guests_on_peer().await,
        _ => None,
    };
    match moved_guest_refusal(
        node,
        peer,
        &crate::state_machine::acked_record_when(record),
        &record.guests,
        on_peer.as_deref(),
        guests_checked,
    ) {
        Ok(Some(warning)) => {
            say(&warning);
            Ok(())
        }
        Ok(None) => Ok(()),
        Err((what, next)) => Err(CliError::new(what, next)),
    }
}

/// The `--keep-this-copy` guest check (see `keep_guest_refusal`), from a
/// fresh read of the peer's beacon. Returns that read.
async fn check_keep_guests(
    config: &Config,
    peer: &str,
) -> std::result::Result<PeerRecord, CliError> {
    let rec = crate::state_machine::read_peer_record(config).await;
    let on_peer = guests_on_peer().await;
    match keep_guest_refusal(peer, rec.guests_on_sr, on_peer.as_deref()) {
        Some((what, next)) => Err(CliError::new(what, next)),
        None => Ok(rec),
    }
}

/// What `--keep-this-copy` gives up, in words, before the confirmation.
fn keep_statement(node: &str, peer: &str, peer_rec: &PeerRecord) -> String {
    let peer_when = crate::state_machine::peer_record_when(peer_rec)
        .unwrap_or_else(|| format!("a time {peer} does not report"));
    format!(
        "Both hosts hold a record, and --keep-this-copy keeps the copy on {node}: the online \
         verify marks the blocks that differ, and they are then resynced from {node} to {peer}. \
         What is lost: the writes {peer} acknowledged alone in its interval ({peer_when}), \
         wherever this copy differs from {peer}'s; the guests that ran on {peer} during that \
         interval lose up to that interval of writes (a fraction of a second as recorded). The \
         writes of this host's interval are kept and reach {peer}. {peer} reports no guest \
         with a disk on the TwinStor SR running there, which this requires: a resync onto its \
         copy must not change blocks under a running guest. The check is made again right \
         before the resync."
    )
}

/// After a `--keep-this-copy`, wait a little for the peer's daemon to clear
/// its record (it reads this host's note on the beacon once a minute, and
/// its kernel log for the resync), and say what happened.
async fn wait_for_peer_clear(config: &Config, peer: &str, peer_at: Option<u64>) {
    say(&format!(
        "waiting up to 2 minutes for {peer}'s daemon to clear its own record..."
    ));
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_secs(10)).await;
        let p = crate::state_machine::read_peer_record(config).await;
        let gone = match p.acked {
            PeerAcked::NoRecord => true,
            PeerAcked::Record => peer_at.is_some() && p.at != peer_at,
            PeerAcked::Absent | PeerAcked::Unreachable => false,
        };
        if gone {
            say(&format!(
                "{peer}'s record is cleared (its daemon alerts that the writes of its interval \
                 were given up)."
            ));
            return;
        }
    }
    say(&format!(
        "{peer} still reports its record. Its daemon clears it once it reads this host's note on \
         the beacon (once a minute while its record stands) or finds the resync in its kernel \
         log; check `twinstor status` on {peer} in a few minutes, and if the record stays, see \
         the daemon log there (heal_event acked_writes_lost)."
    ));
}

/// The typed confirmation, as `discard-and-resync` asks for DISCARD.
fn confirm_keep() -> std::result::Result<(), CliError> {
    use std::io::Write;
    print!("type KEEP to proceed: ");
    let _ = std::io::stdout().flush();
    let mut input = String::new();
    let _ = std::io::stdin().read_line(&mut input);
    if input.trim() != "KEEP" {
        // A declined prompt is no success: scripts and runbooks read the
        // exit status.
        return Err(CliError::new(
            "aborted at the prompt: nothing was changed",
            "re-run and type KEEP to proceed",
        ));
    }
    Ok(())
}

/// How many more times, within one run, the blocks the verify skipped are
/// compared again, and the pause before each pass: a guest rewriting a
/// block now and then lets a later pass through; one rewriting it all the
/// time does not, and the run ends rather than loop.
pub const SKIP_PASSES: u32 = 3;
const SKIP_PASS_PAUSE: Duration = Duration::from_secs(5);

/// Write a kernel mark that bounds the next reads of the log to what
/// follows it (empty when the log cannot be written to).
fn kernel_mark(res: &str, what: &str) -> String {
    let mark = format!(
        "twinstor verify-and-repair {res} {} {what}",
        std::process::id()
    );
    if std::fs::write("/dev/kmsg", format!("{mark}\n")).is_ok() {
        mark
    } else {
        String::new()
    }
}

/// One verify, of the whole device (`range` None: from sector 0, or the one
/// already running) or of one range, waited for: its outcome from the
/// kernel log and the ranges it skipped.
async fn verify_once(
    res: &str,
    node_id: &str,
    range: Option<Range>,
    stall: Duration,
) -> std::result::Result<(VerifyLog, Vec<Range>), CliError> {
    let mark = kernel_mark(
        res,
        &range.map_or("start".to_string(), |r| format!("range {}", r.token())),
    );
    let running = range.is_none()
        && progress(res)
            .await
            .is_some_and(|p| p.replication.starts_with("Verify"));
    if running {
        say("an online verify is already running on this pair: following it.");
    } else {
        let (start, stop) = match range {
            Some(r) => (r.start.to_string(), Some((r.start + r.size).to_string())),
            None => ("0".to_string(), None),
        };
        let mut args = vec!["verify", res, node_id, "0", "--start", &start];
        if let Some(stop) = &stop {
            args.extend(["--stop", stop.as_str()]);
        }
        crate::cmd::run_cmd_for("drbdsetup", &args, 30)
            .await
            .map_err(|e| {
                CliError::new(
                    format!("DRBD refused to start the online verify ({e})"),
                    "check `drbdadm status` (a resync or verify in progress, a verify-alg \
                     missing) and run this again",
                )
            })?;
    }
    // A verify that starts goes through VerifyS; wait for it to end. A range
    // of a few blocks ends within moments.
    let (pause, poll) = if range.is_some() {
        (Duration::from_millis(300), Duration::from_millis(300))
    } else {
        (Duration::from_secs(2), Duration::from_secs(2))
    };
    tokio::time::sleep(pause).await;
    wait_while(res, "verify", stall, poll, range.is_none(), |p| {
        p.replication.starts_with("Verify")
    })
    .await?;
    let klog = kernel_log().await.unwrap_or_default();
    let v = read_verify_log(&klog, res, &mark);
    if v.dropped {
        return Err(interrupted("the link dropped during the verify"));
    }
    Ok((v.clone(), read_skipped_ranges(&klog, res, &mark)))
}

/// What a comparison concluded: blocks found differing (and marked by DRBD
/// on both hosts), the ranges still skipped after the passes, blocks
/// skipped that the kernel log did not locate, the attempts made, and the
/// blocks the whole-device pass skipped that later passes compared again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Compared {
    pub found: u64,
    pub unverified: Vec<Range>,
    pub unlocated: u64,
    pub attempts: u32,
    pub rechecked: u64,
}

impl Compared {
    /// Take one verify's "found" count. DRBD 9.2.16 prints, at the end of
    /// every verify, whole-device or ranged, the weight of the peer's whole
    /// out-of-sync bitmap (`drbd_resync_finished`, drbd_sender.c:
    /// `n_oos = drbd_bm_total_weight(peer_device)`), not what that verify
    /// marked: a ranged pass after a whole-device pass that marked 68 blocks
    /// prints 68 again. Nothing clears a bit between the passes (no resync
    /// runs meanwhile), so the distinct count is the largest weight seen:
    /// the whole-device count plus what the ranged passes newly marked.
    /// Summing counted the same blocks once per pass.
    pub fn took(&mut self, v: &VerifyLog) {
        self.found = self.found.max(v.found);
    }
}

/// The clause naming the blocks the whole-device pass skipped and the later
/// passes compared again (empty when none), so the outcome line does not
/// read as if every block had been compared at the first go. Pure.
pub fn recheck_clause(rechecked: u64, matched: bool) -> String {
    if rechecked == 0 {
        return String::new();
    }
    let one = rechecked == 1;
    format!(
        "; the {rechecked} block{} the first pass skipped (a guest was writing {}) {} compared \
         again{}",
        if one { "" } else { "s" },
        if one { "it" } else { "them" },
        if one { "was" } else { "were" },
        match (matched, one) {
            (false, _) => "",
            (true, true) => " and matches",
            (true, false) => " and match",
        }
    )
}

/// Compare the copies: the whole device, then the skipped ranges again up
/// to `SKIP_PASSES` times; or (`ranges`) only those ranges, the same way.
async fn compare(
    res: &str,
    node_id: &str,
    ranges: Option<Vec<Range>>,
    stall: Duration,
) -> std::result::Result<Compared, CliError> {
    let mut c = Compared::default();
    let mut remaining = match ranges {
        Some(r) => r,
        None => {
            let (v, skipped) = verify_once(res, node_id, None, stall).await?;
            c.took(&v);
            c.attempts = 1;
            let located: u64 = skipped.iter().map(|r| r.size.div_ceil(8)).sum();
            c.unlocated = v.skipped.saturating_sub(located);
            c.rechecked = located;
            skipped
        }
    };
    for pass in 1..=SKIP_PASSES {
        if remaining.is_empty() {
            break;
        }
        let blocks: u64 = remaining.iter().map(|r| r.size.div_ceil(8)).sum();
        say(&format!(
            "comparing again the {blocks} block{} a guest was writing while they were compared \
             (pass {pass} of at most {SKIP_PASSES})...",
            if blocks == 1 { "" } else { "s" }
        ));
        tokio::time::sleep(SKIP_PASS_PAUSE).await;
        let mut next = Vec::new();
        for r in &remaining {
            let (v, skipped) = verify_once(res, node_id, Some(*r), stall).await?;
            c.took(&v);
            next.extend(skipped);
        }
        c.attempts += 1;
        remaining = next;
    }
    c.unverified = remaining;
    Ok(c)
}

/// The blocks a run could not compare, in words: what is known and what is
/// not, and what to do (what, next). Pure.
pub fn unverified_text(c: &Compared, resynced: u64) -> (String, String) {
    let blocks: u64 = c.unverified.iter().map(|r| r.size.div_ceil(8)).sum();
    let rest = if resynced > 0 {
        format!(
            "Every other block was compared: {resynced} differed and were resynced, the rest \
             match."
        )
    } else {
        "Every other block was compared and matches.".to_string()
    };
    if c.unverified.is_empty() {
        return (
            format!(
                "{} blocks were skipped by the verify (a guest was writing them), and the kernel \
                 log does not say which. {rest} The record was not cleared",
                c.unlocated
            ),
            "run `twinstor verify-and-repair` again (it compares the whole device again)".into(),
        );
    }
    let list: Vec<String> = c.unverified.iter().map(Range::words).collect();
    (
        format!(
            "{blocks} block{} of 4 KiB could not be compared: a guest's request to each was in \
             flight at every one of {} attempts in this run ({}). {rest} For those blocks, what \
             the writes in flight covered is the same on both copies once they complete; the \
             rest of each 4 KiB block was not compared and may still lack a write of the \
             interval. The record was not cleared",
            if blocks == 1 { "" } else { "s" },
            c.attempts,
            list.join("; ")
        ),
        "run `twinstor verify-and-repair` again later, when those guests write less: it compares \
         only these blocks (seconds), and clears the record once they match or have been \
         resynced (`--full` compares the whole device again)"
            .into(),
    )
}

/// The record line naming the ranges a run could not compare, with when:
/// a later run compares only those (the rest was compared after the
/// record's interval, and every write since was mirrored).
pub fn unverified_line(at: u64, ranges: &[Range]) -> String {
    let toks: Vec<String> = ranges.iter().map(Range::token).collect();
    format!("unverified={at}:{}\n", toks.join(","))
}

/// The ranges of a record's `unverified=` value (`None`: none, or not
/// readable). Pure.
pub fn parse_unverified(v: &str) -> Option<(u64, Vec<Range>)> {
    let (at, list) = v.split_once(':')?;
    let ranges: Option<Vec<Range>> = list.split(',').map(Range::parse).collect();
    let ranges = ranges?;
    (!ranges.is_empty()).then_some((at.parse().ok()?, ranges))
}

pub async fn run(config: &Config, mode: Mode, stall_minutes: u64) -> Result<()> {
    // A cap left by a run that did not put the rates back: undone first.
    if restore_stale_rate_override().await == Some(true) {
        say("the resync rates an earlier run of this command capped were put back.");
    }
    let slot: std::sync::Arc<std::sync::Mutex<Option<RateOverride>>> = Default::default();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    let stopped = |how: &str| -> anyhow::Error {
        CliError::new(
            format!("{how}: the record was not cleared"),
            "a verify DRBD started keeps running in the kernel (read-only; 9.2.16 has no \
             operation to stop it); a run after it ends starts over",
        )
        .into()
    };
    let r = tokio::select! {
        r = run_inner(config, mode, stall_minutes, slot.clone()) => r,
        _ = tokio::signal::ctrl_c() => Err(stopped("interrupted")),
        _ = term.recv() => Err(stopped("terminated")),
        _ = hup.recv() => Err(stopped("hung up")),
    };
    let taken = slot.lock().ok().and_then(|mut s| s.take());
    if let Some(o) = taken {
        finish_rates(&o, &format!("twinstor-{}", config.storage.drbd_resource)).await;
    }
    r
}

/// Put the rates back at the end of a run, unless a verify still runs in
/// the kernel (the run was interrupted, or stopped waiting): putting them
/// back then would let it run uncapped. Its marker stays, and the daemon
/// (or the next run) puts them back once it has ended.
async fn finish_rates(o: &RateOverride, res: &str) {
    let verifying = progress(res)
        .await
        .is_some_and(|p| p.replication.starts_with("Verify"));
    if verifying {
        eprintln!(
            "the verify still runs in the kernel at the capped rate; the twinstor daemon puts the \
             previous resync rates back once it has ended"
        );
    } else if restore_rates(o).await {
        say("the previous resync rates were put back.");
    } else {
        eprintln!(
            "warning: the previous resync rates could not be put back; the twinstor daemon \
             retries, or run `drbdsetup peer-device-options {} {} 0 --c-max-rate={}k \
             --resync-rate={}k`",
            o.res, o.node_id, o.c_max_rate_k, o.resync_rate_k
        );
    }
}

async fn run_inner(
    config: &Config,
    mode: Mode,
    stall_minutes: u64,
    slot: std::sync::Arc<std::sync::Mutex<Option<RateOverride>>>,
) -> Result<()> {
    use crate::drbd::DrbdControl;
    let node = config.node.name.as_str();
    let peer = config.node.peer.as_str();
    let res = format!("twinstor-{}", config.storage.drbd_resource);
    let stall = Duration::from_secs(stall_minutes.max(1) * 60);
    let drbd = crate::drbd::DrbdController::new(config);
    let record = std::fs::read_to_string(crate::state_machine::acked_record_marker())
        .ok()
        .map(|t| crate::state_machine::parse_acked_record(&t));

    let st = drbd.status().await.map_err(|e| {
        CliError::new(
            format!("the DRBD status could not be read ({e})"),
            "check `drbdadm status` and that the resource is up, then run this again",
        )
    })?;
    if let Some((what, next)) = pair_refusal(&st) {
        return Err(CliError::new(format!("{what}: nothing was changed"), next).into());
    }
    let peer_rec = crate::state_machine::read_peer_record(config).await;
    let plan = plan(node, peer, record.is_some(), mode, &peer_rec)
        .map_err(|(what, next)| CliError::new(what, next))?;
    // The peer record this run keeps over, bound by its time: a newer record
    // there since is another interval, which this run did not state.
    let peer_at = peer_rec.at;
    // Only the ranges an earlier run of this plan could not compare, unless
    // --full: the rest was compared after the record's interval.
    let ranges_only = match (&plan, &record) {
        (Plan::Repair | Plan::KeepThisCopy, Some(r)) if !mode.full => r
            .unverified
            .as_deref()
            .and_then(parse_unverified)
            .map(|(_, ranges)| ranges),
        _ => None,
    };
    match (&plan, &record) {
        (Plan::Repair, Some(r)) => {
            check_moved_guests(node, peer, r, mode.guests_checked).await?;
            say(&format!(
                "{node} holds a record: {}",
                crate::state_machine::acked_record_text(node, peer, r)
            ));
        }
        (Plan::KeepThisCopy, _) => {
            let now = check_keep_guests(config, peer).await?;
            say(&keep_statement(node, peer, &now));
            if !mode.yes {
                confirm_keep()?;
            }
        }
        (Plan::VerifyOnly(why), _) => say(&format!("verify only: {why}.")),
        (Plan::Repair, None) => {}
    }
    let node_id = crate::drbd::peer_node_id(&res).await.ok_or_else(|| {
        CliError::new(
            "the peer's DRBD node id could not be read (drbdsetup events2)",
            "check `drbdsetup events2 --now` for the resource, then run this again",
        )
    })?;
    let node_id = node_id.to_string();

    // The kernel mark bounds every later read of the log to this run.
    let mark = kernel_mark(&res, "start");
    let rates = read_rates(&res).await;
    say(&verify_cost_text(
        device_bytes(&config.storage.drbd_device).await,
        verify_speed(rates, mode.rate_mib),
        ranges_only.as_ref().map(Vec::len),
    ));
    if ranges_only.is_none()
        && let Some(o) = cap_rate(&res, &node_id, mode.rate_mib, rates).await?
        && let Ok(mut s) = slot.lock()
    {
        *s = Some(o);
    }
    let c = compare(&res, &node_id, ranges_only.clone(), stall).await?;
    let after = progress(&res).await.unwrap_or_default();
    let oos_kib = after.out_of_sync_kib.unwrap_or(0);
    let blocks = c.found.max(oos_kib / 4);
    let doubt = !c.unverified.is_empty() || c.unlocated > 0;
    let previous = ranges_only.as_ref().map_or(String::new(), |r| {
        format!(
            " (this run compared only the {} range{} the last run could not; it had compared \
             the rest)",
            r.len(),
            if r.len() == 1 { "" } else { "s" }
        )
    });
    let rechecked = recheck_clause(c.rechecked, blocks == 0);
    if blocks == 0 && !doubt {
        match (&plan, &record) {
            (Plan::Repair, Some(r)) => {
                let outcome = format!(
                    "twinstor verify-and-repair on {node}: the copies on {node} and {peer} match \
                     (online verify, 0 blocks differ{previous}{rechecked}), so {peer} holds the \
                     writes of the interval at {} too; the record is cleared, nothing was \
                     resynced",
                    crate::state_machine::acked_record_when(r)
                );
                clear_record(&outcome);
                say(&format!("{outcome}."));
            }
            (Plan::KeepThisCopy, Some(r)) => {
                let outcome = format!(
                    "twinstor verify-and-repair --keep-this-copy on {node}: the copies on {node} \
                     and {peer} match (online verify, 0 blocks differ{previous}{rechecked}), so \
                     the writes of both intervals (this host's at {}) are on both copies; \
                     nothing was resynced, and this record is cleared ({peer}'s daemon clears its \
                     own on this host's note)",
                    crate::state_machine::acked_record_when(r)
                );
                write_kept_note(peer_at, KeptOutcome::Match);
                clear_record(&outcome);
                say(&format!("{outcome}."));
                wait_for_peer_clear(config, peer, peer_at).await;
            }
            _ => say(&format!(
                "the copies on {node} and {peer} match (online verify, 0 blocks \
                 differ{rechecked})."
            )),
        }
        return Ok(());
    }
    if let Plan::VerifyOnly(_) = plan {
        if blocks > 0 {
            say(&format!(
                "{blocks} blocks of 4 KiB differ between the copies on {node} and {peer}. DRBD \
                 marked them on both hosts; nothing was resynced, and the marks go at the next \
                 reconnect. Which copy holds the writes to keep is not known from here: see \
                 `twinstor status` on both hosts. With a record on one host, `twinstor \
                 verify-and-repair` there resyncs from it; with a record on both, `twinstor \
                 verify-and-repair --keep-this-copy` on the host whose copy is kept, once the \
                 other host runs no guest with a disk on the TwinStor SR."
            ));
        }
        if doubt {
            say(&unverified_text(&c, 0)
                .0
                .replace(" The record was not cleared", ""));
        }
        return Ok(());
    }
    // Remember what could not be compared: the next run compares only that.
    let note_unverified = |r: &crate::state_machine::AckedRecord| {
        if !c.unverified.is_empty() {
            let _ = crate::state_machine::append_to_record(
                &crate::state_machine::acked_record_marker(),
                r.at,
                &unverified_line(crate::heal_state::unix_now(), &c.unverified),
            );
        }
    };
    if blocks == 0 {
        if let Some(r) = &record {
            note_unverified(r);
        }
        let (what, next) = unverified_text(&c, 0);
        return Err(CliError::new(what, next).into());
    }
    // Repair: check again what the decision rests on, right before it.
    let st = drbd.status().await.ok();
    if st.as_ref().is_none_or(|s| pair_refusal(s).is_some()) {
        return Err(interrupted("the pair changed state after the verify").into());
    }
    match (&plan, &record) {
        (Plan::Repair, Some(r)) => {
            if crate::state_machine::read_peer_acked(config).await != PeerAcked::NoRecord {
                return Err(CliError::new(
                    format!(
                        "{peer} no longer reports that it holds no record of its own: nothing \
                         was resynced"
                    ),
                    "see `twinstor status` on both hosts, then run this again",
                )
                .into());
            }
            check_moved_guests(node, peer, r, mode.guests_checked)
                .await
                .map_err(|e| {
                    e.explain(
                        "checked again right before the resync: only the read-only verify ran",
                    )
                })?;
        }
        (Plan::KeepThisCopy, _) => {
            // A guest started on the peer during the verify: stop here; only
            // the read-only verify ran.
            let now = check_keep_guests(config, peer).await.map_err(|e| {
                e.explain("checked again right before the resync: only the read-only verify ran")
            })?;
            if now.acked != PeerAcked::Record || now.at != peer_at {
                return Err(CliError::new(
                    format!(
                        "{peer}'s record is not the one stated before the verify any more (it \
                         was cleared or replaced): nothing was resynced"
                    ),
                    "see `twinstor status` on both hosts, then run this again",
                )
                .into());
            }
        }
        _ => {}
    }
    if read_verify_log(&kernel_log().await.unwrap_or_default(), &res, &mark).dropped {
        return Err(interrupted("the link dropped after the verify").into());
    }
    say(&format!(
        "{blocks} blocks of 4 KiB differ: resyncing them from {node} to {peer} (DRBD \
         invalidate-remote with the verify's marks; both hosts keep serving)..."
    ));
    crate::cmd::run_cmd_for(
        "drbdsetup",
        &[
            "invalidate-remote",
            &res,
            &node_id,
            "0",
            "--reset-bitmap=no",
        ],
        30,
    )
    .await
    .map_err(|e| {
        interrupted(&format!(
            "DRBD refused to start the resync toward {peer} ({e})"
        ))
    })?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let done = wait_while(&res, "resync", stall, Duration::from_secs(2), true, |p| {
        p.replication != "Established" || p.peer_disk != "UpToDate"
    })
    .await?;
    if read_verify_log(&kernel_log().await.unwrap_or_default(), &res, &mark).dropped {
        return Err(interrupted("the link dropped during the resync").into());
    }
    if done.out_of_sync_kib.unwrap_or(0) > 0 {
        return Err(interrupted(&format!(
            "the resync ended with {} KiB still out of sync",
            done.out_of_sync_kib.unwrap_or(0)
        ))
        .into());
    }
    if doubt {
        // What differed is resynced; what could not be compared keeps the
        // record, and the next run compares only that.
        if let Some(r) = &record {
            note_unverified(r);
        }
        let (what, next) = unverified_text(&c, blocks);
        return Err(CliError::new(what, next).into());
    }
    let when = record
        .as_ref()
        .map(crate::state_machine::acked_record_when)
        .unwrap_or_default();
    if plan == Plan::KeepThisCopy {
        let peer_when = crate::state_machine::peer_record_when(&peer_rec)
            .unwrap_or_else(|| "a time it did not report".to_string());
        let outcome = format!(
            "twinstor verify-and-repair --keep-this-copy on {node}: {blocks} blocks differed and \
             were resynced from {node} to {peer}{previous}{rechecked}, keeping this copy (the \
             writes of this host's interval at {when} are on both copies now; {peer}'s writes of \
             its interval at {peer_when} were replaced where the copies differed); the record is \
             cleared"
        );
        // The note first: a beacon read that sees this record gone also
        // sees why.
        write_kept_note(peer_at, KeptOutcome::Resynced);
        clear_record(&outcome);
        say(&format!("{outcome}."));
        wait_for_peer_clear(config, peer, peer_at).await;
        return Ok(());
    }
    let outcome = format!(
        "twinstor verify-and-repair on {node}: {blocks} blocks differed and were resynced from \
         {node} to {peer}{previous}{rechecked} (the writes of the interval at {when}); the \
         record is cleared"
    );
    clear_record(&outcome);
    say(&format!(
        "{outcome}. Running `twinstor verify-and-repair --verify-only` again should find 0 \
         blocks."
    ));
    Ok(())
}

/// Leave the `--keep-this-copy` note the beacon serves to the peer, bound
/// to the peer record's time. Without that time (a peer record that names
/// none) the peer's daemon still clears its record on the resync it sees in
/// its kernel log.
fn write_kept_note(peer_at: Option<u64>, outcome: KeptOutcome) {
    if let Some(at) = peer_at {
        let _ = crate::state_machine::write_file_durably(
            &crate::state_machine::acked_kept_note(),
            &crate::state_machine::kept_note_body(at, outcome),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(acked: PeerAcked) -> PeerRecord {
        PeerRecord {
            acked,
            at: (acked == PeerAcked::Record).then_some(1_798_175_791),
            why: (acked == PeerAcked::Record).then(|| "drbd_cleared_freeze".to_string()),
            kept: None,
            guests_on_sr: PeerGuests::Count(0),
        }
    }

    const PLAIN: Mode = Mode {
        verify_only: false,
        keep_this_copy: false,
        guests_checked: false,
        yes: false,
        rate_mib: DEFAULT_RATE_MIB,
        full: false,
    };

    #[test]
    fn the_plan_repairs_only_with_a_record_here_and_a_known_none_there() {
        assert_eq!(
            plan("demo-1", "demo-2", true, PLAIN, &peer(PeerAcked::NoRecord)),
            Ok(Plan::Repair)
        );
        // Both records: refused, with the text that says what it means and
        // names the mode that keeps one copy, with its precondition.
        let (what, next) =
            plan("demo-1", "demo-2", true, PLAIN, &peer(PeerAcked::Record)).unwrap_err();
        assert!(what.contains("nothing was changed"), "{what}");
        assert!(next.contains("Nothing is lost yet"), "{next}");
        assert!(next.contains("--keep-this-copy"), "{next}");
        assert!(
            next.contains("first shut down every guest with a disk on the TwinStor SR"),
            "{next}"
        );
        assert!(next.contains("2026-12-25 05:16:31 UTC"), "{next}");
        assert!(!next.contains("with support"), "{next}");
        // An older peer or no answer: refused, saying why and what to do.
        let (what, next) =
            plan("demo-1", "demo-2", true, PLAIN, &peer(PeerAcked::Absent)).unwrap_err();
        assert!(what.contains("does not say"), "{what}");
        assert!(next.contains("upgrade demo-2"), "{next}");
        let (_, next) = plan(
            "demo-1",
            "demo-2",
            true,
            PLAIN,
            &peer(PeerAcked::Unreachable),
        )
        .unwrap_err();
        assert!(next.contains("run this again"), "{next}");
        // No record here: verify only, never a direction guess.
        for p in [
            PeerAcked::NoRecord,
            PeerAcked::Absent,
            PeerAcked::Unreachable,
        ] {
            assert!(matches!(
                plan("demo-1", "demo-2", false, PLAIN, &peer(p)),
                Ok(Plan::VerifyOnly(_))
            ));
        }
        let Ok(Plan::VerifyOnly(why)) =
            plan("demo-1", "demo-2", false, PLAIN, &peer(PeerAcked::Record))
        else {
            panic!("verify only");
        };
        assert!(why.contains("runs on demo-2"), "{why}");
        // --verify-only always verifies only, even with a record here.
        let verify = Mode {
            verify_only: true,
            ..PLAIN
        };
        assert!(matches!(
            plan("demo-1", "demo-2", true, verify, &peer(PeerAcked::NoRecord)),
            Ok(Plan::VerifyOnly(_))
        ));
    }

    /// `--keep-this-copy` only with a record on both hosts; every other
    /// shape refuses with the next step.
    #[test]
    fn keeping_this_copy_needs_a_record_on_both_hosts() {
        let keep = Mode {
            keep_this_copy: true,
            ..PLAIN
        };
        assert_eq!(
            plan("demo-1", "demo-2", true, keep, &peer(PeerAcked::Record)),
            Ok(Plan::KeepThisCopy)
        );
        let (what, _) =
            plan("demo-1", "demo-2", false, keep, &peer(PeerAcked::Record)).unwrap_err();
        assert!(
            what.contains("only for the case where both hosts hold one"),
            "{what}"
        );
        let (_, next) =
            plan("demo-1", "demo-2", true, keep, &peer(PeerAcked::NoRecord)).unwrap_err();
        assert!(next.contains("without --keep-this-copy"), "{next}");
        let (_, next) = plan("demo-1", "demo-2", true, keep, &peer(PeerAcked::Absent)).unwrap_err();
        assert!(next.contains("upgrade demo-2"), "{next}");
        let (_, next) = plan(
            "demo-1",
            "demo-2",
            true,
            keep,
            &peer(PeerAcked::Unreachable),
        )
        .unwrap_err();
        assert!(next.contains("run this again"), "{next}");
        let both = Mode {
            verify_only: true,
            ..keep
        };
        let (what, _) = plan("demo-1", "demo-2", true, both, &peer(PeerAcked::Record)).unwrap_err();
        assert!(what.contains("exclude each other"), "{what}");
    }

    fn g(uuid: &str, name: &str) -> GuestRef {
        GuestRef {
            uuid: uuid.into(),
            name: name.into(),
        }
    }

    /// The peer must run no guest with a disk on the SR: its own count
    /// decides, XAPI adds names and a guest the count has not seen yet; an
    /// older peer, an unknown count or no answer refuse.
    #[test]
    fn keeping_this_copy_refuses_while_the_peer_runs_a_guest_on_the_sr() {
        let a = g("0d831cf3-e80a-a83c-94c1-43fb8958a0af", "Lab1");
        assert!(keep_guest_refusal("demo-2", PeerGuests::Count(0), Some(&[])).is_none());
        assert!(keep_guest_refusal("demo-2", PeerGuests::Count(0), None).is_none());
        let (what, next) = keep_guest_refusal(
            "demo-2",
            PeerGuests::Count(1),
            Some(std::slice::from_ref(&a)),
        )
        .unwrap();
        assert!(what.contains("demo-2 runs 1 guest with a disk"), "{what}");
        assert!(what.contains("Lab1 (0d831cf3"), "{what}");
        assert!(
            next.contains("`xe vm-shutdown uuid=0d831cf3-e80a-a83c-94c1-43fb8958a0af`"),
            "{next}"
        );
        let (what, next) = keep_guest_refusal("demo-2", PeerGuests::Count(2), None).unwrap();
        assert!(what.contains("2 guests"), "{what}");
        assert!(next.contains("shut down every guest"), "{next}");
        // The count is 0 but XAPI places one there: refused too.
        let (what, _) = keep_guest_refusal(
            "demo-2",
            PeerGuests::Count(0),
            Some(std::slice::from_ref(&a)),
        )
        .unwrap();
        assert!(what.contains("XAPI places guests"), "{what}");
        let (_, next) = keep_guest_refusal("demo-2", PeerGuests::Absent, None).unwrap();
        assert!(next.contains("upgrade demo-2"), "{next}");
        let (what, next) = keep_guest_refusal("demo-2", PeerGuests::Unknown, None).unwrap();
        assert!(what.contains("guests_on_sr=?"), "{what}");
        assert!(next.starts_with("retry in a moment"), "{next}");
        assert!(keep_guest_refusal("demo-2", PeerGuests::Unreachable, None).is_some());
    }

    /// One record: refused while a guest of the record runs on the peer;
    /// a missing list or no XAPI answer refuses unless `--guests-checked`,
    /// which then warns.
    #[test]
    fn the_repair_refuses_while_a_guest_of_the_record_runs_on_the_peer() {
        let a = g("0d831cf3-e80a-a83c-94c1-43fb8958a0af", "Lab1");
        let b = g("cf5f3c0d-cc7f-0332-1531-7a5ec69e383b", "Lab2");
        let when = "about 2026-12-25 05:16:31 UTC";
        let known = RecordGuests::Known(vec![a.uuid.to_uppercase()]);
        // Lab1 ran here then; Lab2 runs on the peer, Lab1 not: fine.
        assert_eq!(
            moved_guest_refusal(
                "demo-1",
                "demo-2",
                when,
                &known,
                Some(std::slice::from_ref(&b)),
                false
            ),
            Ok(None)
        );
        // Lab1 moved to the peer: refused, named, with the way back.
        let (what, next) = moved_guest_refusal(
            "demo-1",
            "demo-2",
            when,
            &known,
            Some(&[a.clone(), b.clone()]),
            false,
        )
        .unwrap_err();
        assert!(what.contains("Lab1 (0d831cf3"), "{what}");
        assert!(!what.contains("Lab2"), "{what}");
        assert!(what.contains("nothing was changed"), "{what}");
        assert!(
            next.contains("xe vm-migrate uuid=0d831cf3-e80a-a83c-94c1-43fb8958a0af host=demo-1"),
            "{next}"
        );
        // --guests-checked never overrides a guest seen on the peer.
        assert!(
            moved_guest_refusal(
                "demo-1",
                "demo-2",
                when,
                &known,
                Some(std::slice::from_ref(&a)),
                true
            )
            .is_err()
        );
        // No guest ran here then: nothing to check, XAPI not needed.
        assert_eq!(
            moved_guest_refusal(
                "demo-1",
                "demo-2",
                when,
                &RecordGuests::Known(vec![]),
                None,
                false
            ),
            Ok(None)
        );
        // No list, or XAPI silent: refused, unless --guests-checked.
        for (list, on_peer) in [
            (RecordGuests::NotWritten, Some(vec![])),
            (RecordGuests::Unknown, Some(vec![])),
            (known.clone(), None),
        ] {
            let (what, next) =
                moved_guest_refusal("demo-1", "demo-2", when, &list, on_peer.as_deref(), false)
                    .unwrap_err();
            assert!(what.contains("cannot be checked"), "{what}");
            assert!(next.contains("--guests-checked"), "{next}");
            let warning =
                moved_guest_refusal("demo-1", "demo-2", when, &list, on_peer.as_deref(), true)
                    .unwrap()
                    .unwrap();
            assert!(warning.starts_with("warning:"), "{warning}");
            assert!(warning.contains("takes your word"), "{warning}");
        }
    }

    /// What `--keep-this-copy` gives up is stated before the prompt: the
    /// peer's interval, its guests' writes of it, and the guest condition.
    #[test]
    fn keeping_this_copy_states_what_is_lost() {
        let t = keep_statement("demo-1", "demo-2", &peer(PeerAcked::Record));
        assert!(t.contains("keeps the copy on demo-1"), "{t}");
        assert!(
            t.contains(
                "about 2026-12-25 05:16:31 UTC (DRBD cleared the freeze of that disconnect)"
            ),
            "{t}"
        );
        assert!(
            t.contains("the guests that ran on demo-2 during that interval lose up to that interval of writes"),
            "{t}"
        );
        assert!(
            t.contains("checked again right before the resync")
                || t.contains("made again right before the resync"),
            "{t}"
        );
        let mut no_time = peer(PeerAcked::Record);
        no_time.at = None;
        let t = keep_statement("demo-1", "demo-2", &no_time);
        assert!(t.contains("a time demo-2 does not report"), "{t}");
    }

    /// The rates read back from `drbdsetup show --show-defaults` (the
    /// connection's volume, as DRBD prints it), in KiB/s; the marker that
    /// restores them reads back.
    #[test]
    fn the_verify_rate_cap_reads_and_records_the_rates_it_replaces() {
        let show = "resource \"twinstor-data\" {
    options {
    }
    _this_host {
        node-id\t\t\t0;
        volume 0 {
            disk {
                resync-rate     \t250k; # bytes/second
            }
        }
    }
    connection {
        _peer_node_id 1;
        volume 0 {
            disk {
                resync-rate     \t250k; # bytes/second
                c-plan-ahead    \t20; # 1/10 seconds
                c-fill-target   \t20480s; # bytes
                c-max-rate      \t819200k; # bytes/second
                c-min-rate      \t63488k; # bytes/second
            }
        }
    }
}";
        assert_eq!(
            parse_peer_device_rates(show),
            Some(VerifyRates {
                c_max_k: 819_200,
                resync_k: 250,
                plan_ahead: 20,
                c_min_k: Some(63_488),
            })
        );
        assert_eq!(
            parse_peer_device_rates("connection {\n c-max-rate 800M;\n}"),
            None
        );
        assert_eq!(parse_kib("800M"), Some(819_200));
        assert_eq!(parse_kib("102400"), Some(102_400));
        assert_eq!(parse_kib("1G"), Some(1_048_576));
        assert_eq!(parse_kib("20480s"), None);
        let o = RateOverride {
            res: "twinstor-data".into(),
            node_id: "1".into(),
            c_max_rate_k: 819_200,
            resync_rate_k: 250,
        };
        let (pid, back) = parse_rate_override(&o.body()).unwrap();
        assert_eq!(pid, std::process::id());
        assert_eq!(back, o);
        assert_eq!(parse_rate_override("pid=1\nres=x\n"), None);
    }

    /// The plan text states the rate, the duration and the measured impact.
    #[test]
    fn the_verify_states_its_rate_duration_and_impact() {
        let gib197 = 211_492_667_392;
        let rig = VerifyRates {
            c_max_k: 819_200,
            resync_k: 250,
            plan_ahead: 20,
            c_min_k: Some(63_488),
        };
        let capped = verify_speed(Some(rig), DEFAULT_RATE_MIB);
        assert_eq!(capped, VerifySpeed::Capped(30_720));
        let t = verify_cost_text(Some(gib197), capped, None);
        assert!(t.contains("at most 30 MiB/s, about 1 h 53 min"), "{t}");
        assert!(t.contains("197 GiB"), "{t}");
        assert!(t.contains("has not been measured yet"), "{t}");
        assert!(t.contains("157 to 234 ms"), "{t}");
        assert!(t.contains("--rate"), "{t}");
        // Uncapped: a range from the device size and the configured rates,
        // not the fate-shared pool's speed (the arbitrated pool's 466 GiB
        // took 15.6 min, not the 56 the old text announced).
        let fast = verify_cost_text(Some(gib197), verify_speed(Some(rig), 0), None);
        assert!(
            fast.contains(
                "between about 5 min at the configured ceiling (c-max-rate 800 MiB/s) and about \
                 55 min if the guests keep the disks busy and DRBD slows it down to c-min-rate 62 \
                 MiB/s"
            ),
            "{fast}"
        );
        assert!(fast.contains("depends on the disks and the link"), "{fast}");
        assert!(!fast.contains("about 24 min at 150 MB/s"), "{fast}");
        assert!(fast.contains("9.6 s"), "{fast}");
        // A fixed rate, a ceiling already below the cap, unread rates.
        let fixed = VerifyRates {
            plan_ahead: 0,
            resync_k: 102_400,
            ..rig
        };
        let f = verify_cost_text(Some(gib197), verify_speed(Some(fixed), 0), None);
        assert!(
            f.contains("resync-rate 100 MiB/s, c-plan-ahead 0), about 34 min"),
            "{f}"
        );
        let low = VerifyRates {
            c_max_k: 20_480,
            resync_k: 250,
            plan_ahead: 20,
            c_min_k: Some(10_240),
        };
        assert_eq!(
            verify_speed(Some(low), DEFAULT_RATE_MIB),
            VerifySpeed::Configured(low)
        );
        assert_eq!(
            verify_speed(None, DEFAULT_RATE_MIB),
            VerifySpeed::Capped(30_720)
        );
        assert_eq!(verify_speed(None, 0), VerifySpeed::Unknown);
        let u = verify_cost_text(Some(gib197), VerifySpeed::Unknown, None);
        assert!(u.contains("no duration is given"), "{u}");
        let some = verify_cost_text(Some(gib197), capped, Some(3));
        assert!(some.contains("only the 3 block ranges"), "{some}");
        assert_eq!(duration_text(59), "1 min");
        assert_eq!(duration_text(3600), "1 h 00 min");
        assert_eq!(duration_text(6730), "1 h 53 min");
    }

    /// The skipped ranges come from this run's kernel log only (the rig's
    /// lines); the record keeps them and reads them back; the text says
    /// exactly what is known and what is not, and the next step.
    #[test]
    fn skipped_blocks_are_located_compared_again_and_named() {
        let mark = "twinstor verify-and-repair twinstor-data 77 start";
        let log = format!(
            "[ 6000.0] drbd twinstor-data/0 drbd0 xcp-ng-demo-2: Skipped verify, too busy: start=1, size=8 (sectors)\n\
             [ 6419.9] {mark}\n\
             [ 6590.4] drbd twinstor-data/0 drbd0 xcp-ng-demo-2: Skipped verify, too busy: start=52912448, size=8 (sectors)\n\
             [ 6627.2] drbd twinstor-data/0 drbd0 xcp-ng-demo-2: Skipped verify, too busy: start=63456648, size=16 (sectors)\n\
             [ 6627.3] drbd twinstor-other/0 drbd1 x: Skipped verify, too busy: start=5, size=8 (sectors)\n\
             [ 7795.8] drbd twinstor-data/0 drbd0 xcp-ng-demo-2: Online verify done but 3 4k blocks skipped (total 1375 sec; paused 0 sec; 150208 K/sec)\n"
        );
        let r = read_skipped_ranges(&log, "twinstor-data", mark);
        assert_eq!(
            r,
            vec![
                Range {
                    start: 52_912_448,
                    size: 8
                },
                Range {
                    start: 63_456_648,
                    size: 16
                }
            ]
        );
        assert!(read_skipped_ranges(&log, "twinstor-data", "").is_empty());
        let line = unverified_line(1_798_178_640, &r);
        assert_eq!(line, "unverified=1798178640:52912448+8,63456648+16\n");
        let rec = crate::state_machine::parse_acked_record(&format!("at=5\n{line}"));
        assert_eq!(
            rec.unverified.as_deref().and_then(parse_unverified),
            Some((1_798_178_640, r.clone()))
        );
        assert_eq!(parse_unverified("5:"), None);
        assert_eq!(parse_unverified("5:1+0"), None);
        let c = Compared {
            found: 0,
            unverified: r.clone(),
            unlocated: 0,
            attempts: 4,
            rechecked: 3,
        };
        let (what, next) = unverified_text(&c, 0);
        assert!(
            what.contains("3 blocks of 4 KiB could not be compared"),
            "{what}"
        );
        assert!(what.contains("every one of 4 attempts"), "{what}");
        assert!(
            what.contains("sectors 52912448-52912455 (bytes 27091173376 to 27091177471"),
            "{what}"
        );
        assert!(
            what.contains("rest of each 4 KiB block was not compared"),
            "{what}"
        );
        assert!(what.contains("The record was not cleared"), "{what}");
        assert!(next.contains("compares only these blocks"), "{next}");
        assert!(!next.contains("quieter time"), "{next}");
        let (what, _) = unverified_text(&c, 7);
        assert!(what.contains("7 differed and were resynced"), "{what}");
        let lost = Compared {
            unverified: vec![],
            unlocated: 2,
            ..c
        };
        let (what, next) = unverified_text(&lost, 0);
        assert!(what.contains("does not say which"), "{what}");
        assert!(next.contains("whole device"), "{next}");
    }

    #[test]
    fn the_pair_must_be_connected_with_both_copies_up_to_date() {
        use crate::drbd::{ConnectionState, DiskState, DrbdStatus, Role};
        let ok = DrbdStatus {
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
        };
        assert!(pair_refusal(&ok).is_none());
        let down = DrbdStatus {
            connection: ConnectionState::Connecting,
            ..ok.clone()
        };
        assert!(pair_refusal(&down).unwrap().0.contains("not Connected"));
        let syncing = DrbdStatus {
            peer_disk: Some(DiskState::Inconsistent),
            ..ok
        };
        assert!(pair_refusal(&syncing).unwrap().0.contains("UpToDate"));
    }

    #[test]
    fn progress_and_the_verify_outcome_are_read_from_drbd_and_the_kernel_log() {
        let st = "twinstor-data node-id:0 role:Primary suspended:no
  volume:0 minor:0 disk:UpToDate
  demo-2 node-id:1 connection:Connected role:Primary tls:no congested:no
    volume:0 replication:VerifyS peer-disk:UpToDate done:12.50 resync-suspended:no
        received:0 sent:0 out-of-sync:2724 pending:0 unacked:0";
        let p = parse_progress(st);
        assert_eq!(p.connection, "Connected");
        assert_eq!(p.replication, "VerifyS");
        assert_eq!(p.peer_disk, "UpToDate");
        assert_eq!(p.done, Some(12.5));
        assert_eq!(p.out_of_sync_kib, Some(2724));
        let mark = "twinstor verify-and-repair twinstor-data 4242 start";
        let log = format!(
            "[  10.0] drbd twinstor-data demo-2: conn( Connected -> NetworkFailure )\n\
             [  20.0] {mark}\n\
             [  20.1] drbd twinstor-data/0 drbd0 demo-2: Starting Online Verify from sector 0\n\
             [ 900.0] drbd twinstor-data/0 drbd0 demo-2: Online verify done but 3 4k blocks skipped (total 880 sec; paused 0 sec; 160000 K/sec)\n\
             [ 900.0] drbd twinstor-data/0 drbd0 demo-2: Online verify found 681 4k blocks out of sync!\n"
        );
        let v = read_verify_log(&log, "twinstor-data", mark);
        assert!(v.marked && v.done && !v.dropped, "{v:?}");
        assert_eq!((v.found, v.skipped), (681, 3));
        // A drop after the mark: the run concludes nothing.
        let dropped = format!(
            "{log}[ 901.0] drbd twinstor-data demo-2: conn( Connected -> NetworkFailure )\n"
        );
        assert!(read_verify_log(&dropped, "twinstor-data", mark).dropped);
        // No mark (the kernel log could not be written): from the last
        // verify start.
        let v = read_verify_log(&log, "twinstor-data", "");
        assert!(!v.marked && v.done && !v.dropped && v.found == 681);
        // A clean verify.
        let clean = format!(
            "[  20.0] {mark}\n[ 900.0] drbd twinstor-data/0 drbd0 demo-2: Online verify done (total 880 sec; paused 0 sec; 160000 K/sec)\n"
        );
        let v = read_verify_log(&clean, "twinstor-data", mark);
        assert_eq!((v.done, v.found, v.skipped), (true, 0, 0));
    }

    /// The rig's RACE8a run: the whole-device verify marked 68 blocks, and
    /// each of the 25 ranged verifies that followed ended with the kernel's
    /// "Online verify found 68", the bitmap's whole weight. The command said
    /// 1700 (25 x 68); 68 differed.
    #[test]
    fn the_block_count_is_the_bitmap_weight_not_a_sum_over_passes() {
        let line = |n: u64| {
            format!(
                "[  20.0] MARK\n[ 30.0] drbd twinstor-data/0 drbd0 xcp-ng-demo-2: Online verify \
                 done (total 1 sec; paused 0 sec; 4 K/sec)\n[ 30.0] drbd twinstor-data/0 drbd0 \
                 xcp-ng-demo-2: Online verify found {n} 4k blocks out of sync!\n"
            )
        };
        let mut c = Compared::default();
        c.took(&read_verify_log(&line(68), "twinstor-data", "MARK"));
        for _ in 0..25 {
            c.took(&read_verify_log(&line(68), "twinstor-data", "MARK"));
        }
        assert_eq!(c.found, 68);
        // A ranged pass that marks blocks of its own raises the weight by
        // exactly those.
        c.took(&read_verify_log(&line(70), "twinstor-data", "MARK"));
        assert_eq!(c.found, 70);
        // A ranged pass with nothing out of sync prints no "found" line.
        let clean = "[  20.0] MARK\n[ 30.0] drbd twinstor-data/0 drbd0 xcp-ng-demo-2: Online \
                     verify done (total 1 sec; paused 0 sec; 4 K/sec)\n";
        c.took(&read_verify_log(clean, "twinstor-data", "MARK"));
        assert_eq!(c.found, 70);
    }

    /// The outcome says that blocks the first pass skipped were compared
    /// again, and the "match" wording only when nothing differed.
    #[test]
    fn the_outcome_restates_the_blocks_compared_again() {
        assert_eq!(recheck_clause(0, true), "");
        assert_eq!(
            recheck_clause(22, true),
            "; the 22 blocks the first pass skipped (a guest was writing them) were compared \
             again and match"
        );
        assert_eq!(
            recheck_clause(1, true),
            "; the 1 block the first pass skipped (a guest was writing it) was compared again \
             and matches"
        );
        assert_eq!(
            recheck_clause(28, false),
            "; the 28 blocks the first pass skipped (a guest was writing them) were compared \
             again"
        );
    }
}
