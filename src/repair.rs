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
                "{peer} could not count its guests on the SR lately (its beacon serves \
                 `guests_on_sr=?`): nothing was changed"
            ),
            format!("check `twinstor status` on {peer} (its daemon must run), then run this again"),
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

/// Wait while `busy` holds (polling every 2 s), printing progress when it
/// moves; `Err` on a lost link or when nothing moved for `stall`.
async fn wait_while(
    res: &str,
    what: &str,
    stall: Duration,
    busy: impl Fn(&Progress) -> bool,
) -> std::result::Result<Progress, CliError> {
    let mut last_done: Option<f64> = None;
    let mut moved_at = std::time::Instant::now();
    loop {
        let Some(p) = progress(res).await else {
            tokio::time::sleep(Duration::from_secs(2)).await;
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
            if let Some(d) = p.done {
                println!("  {what}: {d:.2}% done");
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
        tokio::time::sleep(Duration::from_secs(2)).await;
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

pub async fn run(config: &Config, mode: Mode, stall_minutes: u64) -> Result<()> {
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
    let mark = format!(
        "twinstor verify-and-repair {res} {} start",
        std::process::id()
    );
    let mark = if std::fs::write("/dev/kmsg", format!("{mark}\n")).is_ok() {
        mark
    } else {
        String::new()
    };
    let running = progress(&res)
        .await
        .is_some_and(|p| p.replication.starts_with("Verify"));
    if running {
        say("an online verify is already running on this pair: following it.");
    } else {
        say(
            "comparing the two copies (DRBD online verify, read-only, from sector 0; on the test \
             pools a full verify ran at about 160 MB/s while the guests kept running)...",
        );
        crate::cmd::run_cmd_for(
            "drbdsetup",
            &["verify", &res, &node_id, "0", "--start", "0"],
            30,
        )
        .await
        .map_err(|e| {
            CliError::new(
                format!("DRBD refused to start the online verify ({e})"),
                "check `drbdadm status` (a resync or verify in progress, a verify-alg missing) \
                 and run this again",
            )
        })?;
    }
    // A verify that starts goes through VerifyS; wait for it to appear, then
    // to end.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = wait_while(&res, "verify", stall, |p| {
        p.replication.starts_with("Verify")
    })
    .await?;
    let klog = kernel_log().await.unwrap_or_default();
    let v = read_verify_log(&klog, &res, &mark);
    if v.dropped {
        return Err(interrupted("the link dropped during the verify").into());
    }
    let oos_kib = after.out_of_sync_kib.unwrap_or(0);
    let blocks = v.found.max(oos_kib / 4);
    if blocks == 0 && v.skipped == 0 {
        match (&plan, &record) {
            (Plan::Repair, Some(r)) => {
                let outcome = format!(
                    "twinstor verify-and-repair on {node}: the copies on {node} and {peer} match \
                     (online verify, 0 blocks differ), so {peer} holds the writes of the interval \
                     at {} too; the record is cleared, nothing was resynced",
                    crate::state_machine::acked_record_when(r)
                );
                clear_record(&outcome);
                say(&format!("{outcome}."));
            }
            (Plan::KeepThisCopy, Some(r)) => {
                let outcome = format!(
                    "twinstor verify-and-repair --keep-this-copy on {node}: the copies on {node} \
                     and {peer} match (online verify, 0 blocks differ), so the writes of both \
                     intervals (this host's at {}) are on both copies; nothing was resynced, and \
                     this record is cleared ({peer}'s daemon clears its own on this host's note)",
                    crate::state_machine::acked_record_when(r)
                );
                write_kept_note(peer_at, KeptOutcome::Match);
                clear_record(&outcome);
                say(&format!("{outcome}."));
                wait_for_peer_clear(config, peer, peer_at).await;
            }
            _ => say(&format!(
                "the copies on {node} and {peer} match (online verify, 0 blocks differ)."
            )),
        }
        return Ok(());
    }
    if blocks == 0 {
        return Err(CliError::new(
            format!(
                "the verify found no differing block, but skipped {} blocks that were being \
                 written meanwhile: the record was not cleared",
                v.skipped
            ),
            "run `twinstor verify-and-repair` again (at a quieter time if the skipped count \
             stays above 0)",
        )
        .into());
    }
    if let Plan::VerifyOnly(_) = plan {
        say(&format!(
            "{blocks} blocks of 4 KiB differ between the copies on {node} and {peer}{}. DRBD \
             marked them on both hosts; nothing was resynced, and the marks go at the next \
             reconnect. Which copy holds the writes to keep is not known from here: see \
             `twinstor status` on both hosts. With a record on one host, `twinstor \
             verify-and-repair` there resyncs from it; with a record on both, `twinstor \
             verify-and-repair --keep-this-copy` on the host whose copy is kept, once the \
             other host runs no guest with a disk on the TwinStor SR.",
            if v.skipped > 0 {
                format!(" (and {} were skipped, being written meanwhile)", v.skipped)
            } else {
                String::new()
            }
        ));
        return Ok(());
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
    let done = wait_while(&res, "resync", stall, |p| {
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
    let when = record
        .as_ref()
        .map(crate::state_machine::acked_record_when)
        .unwrap_or_default();
    let skipped = if v.skipped > 0 {
        format!(
            "; {} blocks were being written during the verify and were skipped: a second run \
             confirms them",
            v.skipped
        )
    } else {
        String::new()
    };
    if plan == Plan::KeepThisCopy {
        let peer_when = crate::state_machine::peer_record_when(&peer_rec)
            .unwrap_or_else(|| "a time it did not report".to_string());
        let outcome = format!(
            "twinstor verify-and-repair --keep-this-copy on {node}: {blocks} blocks differed and \
             were resynced from {node} to {peer}, keeping this copy (the writes of this host's \
             interval at {when} are on both copies now; {peer}'s writes of its interval at \
             {peer_when} were replaced where the copies differed); the record is cleared{skipped}"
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
         {node} to {peer} (the writes of the interval at {when}); the record is cleared{skipped}"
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
        let (what, _) = keep_guest_refusal("demo-2", PeerGuests::Unknown, None).unwrap();
        assert!(what.contains("guests_on_sr=?"), "{what}");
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
}
