//! A hung iSCSI target in this host's kernel (LIO), detected locally.
//!
//! The dom0 kernel lacks the upstream fix "scsi: target: iscsi: Fix cmd
//! abort fabric stop race". When a copy stays frozen long enough for this
//! host's own loopback initiator to abort a held command and reset its
//! session (about 45 s or more), the resume that completes the held commands
//! can free the aborted one under the connection close: the close then waits
//! forever, and every later login of that initiator waits behind it in
//! session reinstatement. The target keeps looking enabled in configfs, so
//! nothing else in TwinStor sees it: the SR is unreachable here until the
//! host is rebooted.
//!
//! The signature, read from /proc and the kernel log, no new port: kernel
//! threads `iscsi_trx` / `iscsi_ttx` / `iscsi_np` or login kworkers in D
//! state with `transport_generic_free_cmd` or
//! `iscsi_check_for_session_reinstatement` under an iSCSI frame. The same
//! waits are normal and short while DRBD holds the commands (a freeze), so
//! only time with DRBD not suspended counts. A false positive tells an
//! operator to reboot a host, so the rules are strict:
//! - the same thread stuck, stack readable, through consecutive samples
//!   spanning at least `STUCK_SECS` with DRBD not suspended in every one; or
//! - the kernel's hung-task report for such a thread (blocked for more than
//!   120 s, with the frames), the thread still stuck through samples spanning
//!   `REPORT_SETTLE_SECS` with DRBD not suspended;
//! - and never when a login to this host's own portal succeeded since the
//!   stuck run began (the target answers). Two own-portal login timeouts in
//!   a row corroborate; they are not required, since the daemon only logs in
//!   when a session is missing.
//!
//! Everything but `scan_proc` is pure, for the unit tests from the captured
//! incident.

use std::collections::VecDeque;
use std::io::Read;

/// Kernel functions a hung close or login waits in.
const HANG_FRAMES: [&str; 2] = [
    "transport_generic_free_cmd",
    "iscsi_check_for_session_reinstatement",
];

/// Seconds a thread must stay stuck, DRBD not suspended, before its stack
/// alone names a hang. Login timeout bursts after a freeze last up to about
/// 5.5 min, but those come from waits on commands DRBD still holds; once
/// DRBD runs again a close finishes within seconds.
pub const STUCK_SECS: u64 = 120;

/// Seconds DRBD must have been seen not suspended, the thread still stuck,
/// after the kernel reported it blocked for more than 120 s.
pub const REPORT_SETTLE_SECS: u64 = 30;

/// A gap between two samples longer than this breaks a run: nothing is known
/// about the time in between (the sampler stalled).
pub const MAX_GAP_SECS: u64 = 60;

/// How long samples are kept.
const KEEP_SECS: u64 = 600;

/// The most bytes read from one /proc file: a stat line or a kernel stack
/// is far smaller, and a bounded read cannot grow without end.
const PROC_READ_MAX: u64 = 16 * 1024;

/// A kernel thread seen in D state with a name that can belong to the
/// target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadSample {
    pub pid: u32,
    pub comm: String,
    pub state: char,
    /// `/proc/<pid>/stack`, `None` when it could not be read.
    pub stack: Option<String>,
}

/// One scan, with DRBD's suspension around it (`None`: unknown, which
/// counts as suspended).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    /// Monotonic seconds.
    pub at: u64,
    pub drbd_suspended: Option<bool>,
    pub threads: Vec<ThreadSample>,
}

/// A hung-task report of the kernel for a target thread with the frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HungReport {
    pub pid: u32,
    pub comm: String,
}

/// The daemon's own-portal logins, as `iscsi::own_login_track` keeps them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OwnLogin {
    pub timeouts_in_a_row: u32,
    /// Monotonic seconds of the last login that succeeded.
    pub last_ok_at: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    /// Thread stacks through consecutive samples.
    Stacks,
    /// The kernel's hung-task report, the thread still stuck.
    HungTaskReport,
}

impl Evidence {
    pub fn word(self) -> &'static str {
        match self {
            Evidence::Stacks => "stacks",
            Evidence::HungTaskReport => "hung-task-report",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// Monotonic seconds the stuck run began.
    pub since: u64,
    /// The stuck threads (pid, name).
    pub threads: Vec<(u32, String)>,
    pub evidence: Evidence,
    /// Two own-portal logins in a row timed out.
    pub login_timeouts: bool,
}

/// A kernel thread name the target's stuck waits run under.
pub fn suspect_comm(comm: &str) -> bool {
    matches!(comm, "iscsi_trx" | "iscsi_ttx" | "iscsi_np") || comm.starts_with("kworker/")
}

/// A kworker's name carries its current work queue after `+` or `-`, which
/// can change while the same thread stays stuck.
fn comm_base(comm: &str) -> &str {
    match comm.strip_prefix("kworker/") {
        Some(rest) => {
            &comm[..comm.len() - rest.len() + rest.find(['+', '-']).unwrap_or(rest.len())]
        }
        None => comm,
    }
}

/// The reliable function names of a stack (`/proc/<pid>/stack` or a kernel
/// log trace): a frame the unwinder only guessed (`? name+...`) is skipped.
fn frames(stack: &str) -> impl Iterator<Item = &str> {
    stack.lines().flat_map(|l| {
        let words: Vec<&str> = l.split_whitespace().collect();
        let mut out = Vec::new();
        for (i, w) in words.iter().enumerate() {
            if w.contains("+0x") && (i == 0 || words[i - 1] != "?") {
                out.push(w.split('+').next().unwrap_or(""));
            }
        }
        out
    })
}

/// A stack waiting where the hung close or login waits, under an iSCSI
/// target frame (the generic target function alone can be another fabric).
pub fn hang_stack(stack: &str) -> bool {
    let names: Vec<&str> = frames(stack).collect();
    names.iter().any(|n| HANG_FRAMES.contains(n)) && names.iter().any(|n| n.starts_with("iscsi"))
}

/// The hung-task reports of `log` (dmesg) for target threads whose trace
/// shows the hang frames. Each report's trace runs to `ret_from_fork` or
/// the next report.
pub fn parse_hung_reports(log: &str) -> Vec<HungReport> {
    let lines: Vec<&str> = log.lines().collect();
    let mut out: Vec<HungReport> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        let Some(task) = l
            .split_once("INFO: task ")
            .and_then(|(_, r)| r.split_once(" blocked for more than "))
            .map(|(t, _)| t)
        else {
            continue;
        };
        let Some((comm, pid)) = task.rsplit_once(':') else {
            continue;
        };
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        if !suspect_comm(comm) {
            continue;
        }
        let mut trace = String::new();
        for t in lines.iter().skip(i + 1).take(60) {
            if t.contains("INFO: task ") {
                break;
            }
            trace.push_str(t);
            trace.push('\n');
            if t.contains("ret_from_fork") {
                break;
            }
        }
        if hang_stack(&trace) && !out.iter().any(|r| r.pid == pid) {
            out.push(HungReport {
                pid,
                comm: comm.to_string(),
            });
        }
    }
    out
}

/// Where the run of samples ending with the latest one, in which `t` is
/// stuck and DRBD is not suspended, begins (monotonic seconds). `need_stack`:
/// each sample must show the hang frames; otherwise an unreadable stack also
/// counts (a readable one without the frames never does).
fn run_start(samples: &[Sample], t: &ThreadSample, need_stack: bool) -> Option<u64> {
    let mut start = None;
    let mut next_at: Option<u64> = None;
    for s in samples.iter().rev() {
        if next_at.is_some_and(|n| n.saturating_sub(s.at) > MAX_GAP_SECS) {
            break;
        }
        if s.drbd_suspended != Some(false) {
            break;
        }
        let stuck = s.threads.iter().any(|x| {
            x.pid == t.pid
                && x.state == 'D'
                && comm_base(&x.comm) == comm_base(&t.comm)
                && match x.stack.as_deref() {
                    Some(st) => hang_stack(st),
                    None => !need_stack,
                }
        });
        if !stuck {
            break;
        }
        start = Some(s.at);
        next_at = Some(s.at);
    }
    start
}

/// The verdict over the samples (oldest first), the kernel's hung-task
/// reports and the own-portal logins. Pure.
pub fn decide(samples: &[Sample], reports: &[HungReport], login: OwnLogin) -> Option<Verdict> {
    let last = samples.last()?;
    if last.drbd_suspended != Some(false) {
        return None;
    }
    let mut threads = Vec::new();
    let mut since = u64::MAX;
    let mut by_stacks = false;
    for t in &last.threads {
        if t.state != 'D' || !suspect_comm(&t.comm) {
            continue;
        }
        if t.stack.as_deref().is_some_and(hang_stack)
            && let Some(s) = run_start(samples, t, true)
            && last.at - s >= STUCK_SECS
        {
            threads.push((t.pid, t.comm.clone()));
            since = since.min(s);
            by_stacks = true;
            continue;
        }
        if reports
            .iter()
            .any(|r| r.pid == t.pid && comm_base(&r.comm) == comm_base(&t.comm))
            && let Some(s) = run_start(samples, t, false)
            && last.at - s >= REPORT_SETTLE_SECS
        {
            threads.push((t.pid, t.comm.clone()));
            since = since.min(s);
        }
    }
    if threads.is_empty() {
        return None;
    }
    // The target answered a login while the threads were stuck: whatever
    // they wait on, it is not the hang.
    if login.last_ok_at.is_some_and(|ok| ok >= since) {
        return None;
    }
    Some(Verdict {
        since,
        threads,
        evidence: if by_stacks {
            Evidence::Stacks
        } else {
            Evidence::HungTaskReport
        },
        login_timeouts: login.timeouts_in_a_row >= 2,
    })
}

/// What one update of the watch changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Raised(Verdict),
    Cleared,
    Unchanged,
}

/// The samples and the latched verdict. A raised verdict holds while any of
/// its threads is still stuck, whatever DRBD does meanwhile, so a later
/// freeze does not clear it and raise it again.
#[derive(Debug, Default)]
pub struct LioWatch {
    samples: VecDeque<Sample>,
    reports: Vec<HungReport>,
    latched: Option<Verdict>,
}

impl LioWatch {
    pub fn push(&mut self, s: Sample) {
        let now = s.at;
        self.samples.push_back(s);
        while self
            .samples
            .front()
            .is_some_and(|f| now.saturating_sub(f.at) > KEEP_SECS)
        {
            self.samples.pop_front();
        }
    }

    pub fn set_reports(&mut self, r: Vec<HungReport>) {
        self.reports = r;
    }

    /// Whether the latest scan saw a thread that could be part of a hang
    /// (to pace the kernel log read on it).
    pub fn suspects(&self) -> bool {
        self.samples.back().is_some_and(|s| !s.threads.is_empty())
    }

    pub fn latched(&self) -> Option<&Verdict> {
        self.latched.as_ref()
    }

    pub fn update(&mut self, login: OwnLogin) -> Change {
        let samples: Vec<Sample> = self.samples.iter().cloned().collect();
        if let Some(v) = &self.latched {
            let still = samples.last().is_none_or(|last| {
                v.threads.iter().any(|(pid, comm)| {
                    last.threads.iter().any(|x| {
                        x.pid == *pid && x.state == 'D' && comm_base(&x.comm) == comm_base(comm)
                    })
                })
            });
            let answered = login.last_ok_at.is_some_and(|ok| ok >= v.since);
            if still && !answered {
                return Change::Unchanged;
            }
            self.latched = None;
            return Change::Cleared;
        }
        match decide(&samples, &self.reports, login) {
            Some(v) => {
                self.latched = Some(v.clone());
                Change::Raised(v)
            }
            None => Change::Unchanged,
        }
    }
}

/// What status, doctor and the alert say while a verdict holds.
pub const HUNG_TEXT: &str = "the kernel's iSCSI target on this host is hung: it accepts no login, \
     a known kernel defect after a long freeze; the SR may be unreachable here";

/// What to do about it. Only a reboot clears the stuck kernel threads; both
/// hosts at once would leave no copy serving, and the restarts and releases
/// an operator would try first wait behind the same threads.
pub const HUNG_ADVICE: &str = "Reboot this host; if a normal reboot has not gone down after a few \
     minutes, force it (`timeout 30 sync; echo b > /proc/sysrq-trigger`). One host at a time: \
     reboot the other host, if it shows the same, only once this one is back with DRBD \
     Connected and its target answering (its status no longer shows this). Before the reboot, \
     move to the peer the guests that still run on this host through the peer's portal. After \
     it, start by hand the halted guests TwinStor does not start. Restarting the TwinStor daemon \
     or the target, or releasing disks by hand, waits behind the stuck kernel threads and does \
     not help.";

/// Why this host cannot reach the SR right now, for the texts that would
/// otherwise send an operator to release disks by hand: that release (and
/// the restart waiting on it) needs the SR, so it fails until this clears.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageDown {
    /// This host's kernel iSCSI target is hung (the detector's verdict).
    HungTarget,
    /// The multipath map has paths, none usable.
    NoUsablePath,
}

impl StorageDown {
    /// "`subject` waits for the storage ..." with where to look.
    pub fn waits(self, subject: &str) -> String {
        let why = match self {
            StorageDown::HungTarget => {
                "its kernel iSCSI target is hung; the iscsi line of `twinstor status` says what to \
                 do: a reboot of this host"
            }
            StorageDown::NoUsablePath => {
                "it has no usable iSCSI path to the SR; see the iscsi and multipath lines of \
                 `twinstor status`, and when the iscsi line shows the target hung, follow it"
            }
        };
        format!(
            "{subject} waits for the storage to be reachable on this host: {why}. Releasing disks \
             by hand fails until then"
        )
    }

    #[cfg_attr(test, allow(dead_code))]
    fn code(self) -> u8 {
        match self {
            StorageDown::HungTarget => 1,
            StorageDown::NoUsablePath => 2,
        }
    }
}

/// The daemon's current `StorageDown`, for the restart step's texts, which
/// run below the state machine (`GuestControl`).
static STORAGE_DOWN: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

#[cfg_attr(test, allow(dead_code))]
pub fn set_storage_down(d: Option<StorageDown>) {
    STORAGE_DOWN.store(
        d.map_or(0, StorageDown::code),
        std::sync::atomic::Ordering::Relaxed,
    );
}

pub fn storage_down() -> Option<StorageDown> {
    match STORAGE_DOWN.load(std::sync::atomic::Ordering::Relaxed) {
        1 => Some(StorageDown::HungTarget),
        2 => Some(StorageDown::NoUsablePath),
        _ => None,
    }
}

/// For the CLI: the daemon's live hung-target record, else this host's
/// multipath map with no usable path. Local and bounded.
pub async fn storage_down_now(config: &crate::config::Config) -> Option<StorageDown> {
    if live_marker().is_some() {
        return Some(StorageDown::HungTarget);
    }
    let peer_ip = config.network.peer_address.to_string();
    let local_ip = crate::multipath::local_ip_toward(&peer_ip).await?;
    crate::multipath::no_usable_path(&crate::multipath::probe(&local_ip, &peer_ip).await)
        .then_some(StorageDown::NoUsablePath)
}

/// A restart failure reason as shown while `down` holds: its runbook (the
/// `message-cli` commands to release disks by hand, which fail while the SR
/// is unreachable) cut off at the clause that introduces it, and the wait
/// said instead. Unchanged when `down` is `None` or the reason already says
/// it. Pure.
pub fn restart_reason(reason: &str, down: Option<StorageDown>) -> String {
    let Some(d) = down else {
        return reason.to_string();
    };
    if reason.contains("waits for the storage to be reachable") {
        return reason.to_string();
    }
    let facts = match reason.find("message-cli") {
        Some(i) => {
            let head = &reason[..i];
            let cut = head.rfind("; ").max(head.rfind(". ")).unwrap_or(i);
            reason[..cut].trim_end()
        }
        None => reason.trim_end_matches(['.', ' ']),
    };
    format!("{facts}; {}", d.waits("the restart"))
}

/// The status lines under `iscsi: hung`, wrapped to stay within 80
/// columns after the 18-column indent.
pub fn status_lines(m: &Marker) -> String {
    let mut t = format!(
        "{HUNG_TEXT} (its threads stuck since {}",
        crate::state_machine::unix_time_text(m.since_unix)
    );
    if m.login_timeouts {
        t.push_str("; this host's own logins to it timed out twice in a row");
    }
    t.push_str(").");
    format!(
        "{}\n{}",
        crate::client_probe::wrapped(&t, 62),
        crate::client_probe::wrapped(HUNG_ADVICE, 62)
    )
}

/// The XAPI alert, sent once per hang.
pub fn alert_text(since: &str) -> String {
    format!(
        "TwinStor: {HUNG_TEXT} (its threads stuck since {since}, with this host's copy running). {HUNG_ADVICE}"
    )
}

/// The daemon's record of a raised verdict, for `twinstor status` and
/// `doctor`. Under /run: a reboot, the one fix, clears it with the hang.
pub fn marker_path() -> String {
    crate::heal_state::state_path("/run/twinstor/lio-target-hung")
}

/// A raised verdict as the daemon records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    /// Unix seconds the stuck run began.
    pub since_unix: u64,
    pub evidence: String,
    pub login_timeouts: bool,
    pub threads: Vec<(u32, String)>,
}

pub fn marker_text(v: &Verdict, since_unix: u64) -> String {
    let threads: Vec<String> = v.threads.iter().map(|(p, c)| format!("{p}:{c}")).collect();
    format!(
        "since={since_unix}\nevidence={}\nlogin_timeouts={}\nthreads={}\n",
        v.evidence.word(),
        u8::from(v.login_timeouts),
        threads.join(" ")
    )
}

/// `None` unless every line is understood and a thread is named. Pure.
pub fn parse_marker(text: &str) -> Option<Marker> {
    let (mut since, mut evidence, mut login, mut threads) = (None, None, None, None);
    for l in text.lines().filter(|l| !l.trim().is_empty()) {
        let (k, v) = l.split_once('=')?;
        match k {
            "since" => since = Some(v.parse().ok()?),
            "evidence" => evidence = Some(v.to_string()),
            "login_timeouts" => login = Some(v == "1"),
            "threads" => {
                let mut t = Vec::new();
                for w in v.split_whitespace() {
                    let (p, c) = w.split_once(':')?;
                    t.push((p.parse().ok()?, c.to_string()));
                }
                threads = Some(t);
            }
            _ => return None,
        }
    }
    let threads = threads.filter(|t| !t.is_empty())?;
    Some(Marker {
        since_unix: since?,
        evidence: evidence?,
        login_timeouts: login?,
        threads,
    })
}

/// Whether one of the marker's threads is still stuck under `proc_root`: a
/// record left by an earlier daemon of this boot whose threads are gone (or
/// whose pids now name other threads) is not shown.
pub fn marker_live(m: &Marker, proc_root: &std::path::Path) -> bool {
    m.threads.iter().any(|(pid, comm)| {
        read_bounded(&proc_root.join(pid.to_string()).join("stat"))
            .and_then(|s| parse_stat(&s))
            .is_some_and(|(c, state, ppid)| {
                state == 'D' && ppid == 2 && comm_base(&c) == comm_base(comm)
            })
    })
}

/// The daemon's record when it still holds on this host. Local and cheap,
/// for the CLI.
pub fn live_marker() -> Option<Marker> {
    let m = parse_marker(&std::fs::read_to_string(marker_path()).ok()?)?;
    marker_live(&m, std::path::Path::new("/proc")).then_some(m)
}

fn read_bounded(path: &std::path::Path) -> Option<String> {
    let f = std::fs::File::open(path).ok()?;
    let mut s = String::new();
    f.take(PROC_READ_MAX).read_to_string(&mut s).ok()?;
    Some(s)
}

/// (name, state, parent pid) from a `/proc/<pid>/stat` line. The name sits
/// between the first `(` and the last `)` and may hold blanks.
fn parse_stat(stat: &str) -> Option<(String, char, u32)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let comm = stat.get(open + 1..close)?.to_string();
    let mut rest = stat.get(close + 1..)?.split_whitespace();
    let state = rest.next()?.chars().next()?;
    let ppid = rest.next()?.parse().ok()?;
    Some((comm, state, ppid))
}

/// Scan `proc_root` (`/proc`) for kernel threads (children of kthreadd, pid
/// 2) with a target thread name, in D state, with their stacks. Reads are
/// small and bounded; callers run it off the tick.
pub fn scan_proc(proc_root: &std::path::Path) -> std::io::Result<Vec<ThreadSample>> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(proc_root)?.flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let Some((comm, state, ppid)) =
            read_bounded(&e.path().join("stat")).and_then(|s| parse_stat(&s))
        else {
            continue;
        };
        if ppid != 2 || state != 'D' || !suspect_comm(&comm) {
            continue;
        }
        let stack = read_bounded(&e.path().join("stack"));
        out.push(ThreadSample {
            pid,
            comm,
            state,
            stack,
        });
    }
    out.sort_by_key(|t| t.pid);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // demo-2's sysrq-w at the incident, the two stuck threads.
    const SYSRQ_D2: &str = "\
[ 3532.059509] iscsi_trx       D    0 11526      2 0x80000000
[ 3532.059511] Call Trace:
[ 3532.059513]  ? __schedule+0x2a6/0x880
[ 3532.059514]  ? _raw_spin_unlock_irqrestore+0x14/0x20
[ 3532.059516]  schedule+0x32/0x80
[ 3532.059517]  schedule_timeout+0x1d8/0x300
[ 3532.059519]  wait_for_completion+0xb9/0x140
[ 3532.059520]  ? wake_up_q+0x70/0x70
[ 3532.059533]  transport_generic_free_cmd+0xd1/0x160 [target_core_mod]
[ 3532.059545]  iscsit_free_cmd+0x3e/0x90 [iscsi_target_mod]
[ 3532.059551]  iscsit_close_connection+0x527/0x860 [iscsi_target_mod]
[ 3532.059557]  iscsit_take_action_for_connection_exit+0x7e/0x100 [iscsi_target_mod]
[ 3532.059562]  iscsi_target_rx_thread+0xdf/0xf0 [iscsi_target_mod]
[ 3532.059565]  kthread+0xf8/0x130
[ 3532.059570]  ? iscsi_target_tx_thread+0x200/0x200 [iscsi_target_mod]
[ 3532.059571]  ? kthread_bind+0x10/0x10
[ 3532.059573]  ret_from_fork+0x1f/0x40
[ 3532.059588] kworker/0:2     D    0 71273      2 0x80000000
[ 3532.059596] Workqueue: events iscsi_target_do_login_rx [iscsi_target_mod]
[ 3532.059597] Call Trace:
[ 3532.059599]  ? __schedule+0x2a6/0x880
[ 3532.059600]  schedule+0x32/0x80
[ 3532.059601]  schedule_timeout+0x1d8/0x300
[ 3532.059603]  wait_for_completion+0xb9/0x140
[ 3532.059604]  ? wake_up_q+0x70/0x70
[ 3532.059610]  iscsi_check_for_session_reinstatement+0x1de/0x270 [iscsi_target_mod]
[ 3532.059616]  iscsi_target_do_login+0x301/0x5c0 [iscsi_target_mod]
[ 3532.059621]  iscsi_target_do_login_rx+0x272/0x350 [iscsi_target_mod]
[ 3532.059626]  ? iscsi_target_check_login_request+0x170/0x170 [iscsi_target_mod]
[ 3532.059627]  process_one_work+0x165/0x370
[ 3532.059629]  worker_thread+0x49/0x3e0
[ 3532.059631]  kthread+0xf8/0x130
[ 3532.059632]  ? rescuer_thread+0x310/0x310
[ 3532.059633]  ? kthread_bind+0x10/0x10
[ 3532.059635]  ret_from_fork+0x1f/0x40
";

    // demo-1's /proc/<pid>/stack of the same two threads.
    const STACK_TRX: &str = "\
[<0>] transport_generic_free_cmd+0xd1/0x160 [target_core_mod]
[<0>] iscsit_free_cmd+0x3e/0x90 [iscsi_target_mod]
[<0>] iscsit_close_connection+0x527/0x860 [iscsi_target_mod]
[<0>] iscsit_take_action_for_connection_exit+0x7e/0x100 [iscsi_target_mod]
[<0>] iscsi_target_rx_thread+0xdf/0xf0 [iscsi_target_mod]
[<0>] kthread+0xf8/0x130
[<0>] ret_from_fork+0x1f/0x40
[<0>] 0xffffffffffffffff
";
    const STACK_LOGIN: &str = "\
[<0>] iscsi_check_for_session_reinstatement+0x1de/0x270 [iscsi_target_mod]
[<0>] iscsi_target_do_login+0x301/0x5c0 [iscsi_target_mod]
[<0>] iscsi_target_do_login_rx+0x272/0x350 [iscsi_target_mod]
[<0>] process_one_work+0x165/0x370
[<0>] worker_thread+0x49/0x3e0
[<0>] kthread+0xf8/0x130
[<0>] ret_from_fork+0x1f/0x40
[<0>] 0xffffffffffffffff
";
    // A kworker in D on ordinary block I/O: not the target.
    const STACK_IO: &str = "\
[<0>] io_schedule+0x16/0x40
[<0>] wait_on_page_bit+0x11d/0x1f0
[<0>] process_one_work+0x165/0x370
[<0>] worker_thread+0x49/0x3e0
[<0>] kthread+0xf8/0x130
[<0>] ret_from_fork+0x1f/0x40
";

    // demo-1's kernel log: the warning-only events and login timeouts come
    // before; the hung-task report of the login kworker, then of iscsi_trx.
    const KERN_D1: &str = "\
Dec 25 19:46:47 xcp-ng-demo-1 kernel: [54759.571591] WARNING: CPU: 1 PID: 922325 at drivers/target/iscsi/iscsi_target_util.c:749 __iscsit_free_cmd+0x26b/0x290 [iscsi_target_mod]
Dec 25 19:48:26 xcp-ng-demo-1 kernel: [54859.135803] print_req_error: I/O error, dev dm-0, sector 30720
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613417] INFO: task kworker/1:0:1044479 blocked for more than 120 seconds.
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613431]       Tainted: G        W  O      4.19.0+1 #1
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613434] \"echo 0 > /proc/sys/kernel/hung_task_timeout_secs\" disables this message.
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613440] kworker/1:0     D    0 1044479      2 0x80000000
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613457] Workqueue: events iscsi_target_do_login_rx [iscsi_target_mod]
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613459] Call Trace:
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613469]  ? __schedule+0x2a6/0x880
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613470]  schedule+0x32/0x80
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613472]  schedule_timeout+0x1d8/0x300
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613474]  wait_for_completion+0xb9/0x140
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613477]  ? wake_up_q+0x70/0x70
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613484]  iscsi_check_for_session_reinstatement+0x1de/0x270 [iscsi_target_mod]
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613493]  iscsi_target_do_login+0x301/0x5c0 [iscsi_target_mod]
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613499]  iscsi_target_do_login_rx+0x272/0x350 [iscsi_target_mod]
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613504]  ? iscsi_target_check_login_request+0x170/0x170 [iscsi_target_mod]
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613506]  process_one_work+0x165/0x370
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613508]  worker_thread+0x49/0x3e0
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613510]  kthread+0xf8/0x130
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613512]  ? rescuer_thread+0x310/0x310
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613513]  ? kthread_bind+0x10/0x10
Dec 25 19:48:27 xcp-ng-demo-1 kernel: [54859.613515]  ret_from_fork+0x1f/0x40
Dec 25 19:48:35 xcp-ng-demo-1 kernel: [54868.321207] iSCSI Login timeout on Network Portal 0.0.0.0:3260
Dec 25 19:50:27 xcp-ng-demo-1 kernel: [54980.445000] INFO: task iscsi_trx:977835 blocked for more than 120 seconds.
Dec 25 19:50:27 xcp-ng-demo-1 kernel: [54980.445021] iscsi_trx       D    0 977835      2 0x80000000
Dec 25 19:50:27 xcp-ng-demo-1 kernel: [54980.445023] Call Trace:
Dec 25 19:50:27 xcp-ng-demo-1 kernel: [54980.445035]  ? __schedule+0x2a6/0x880
Dec 25 19:50:27 xcp-ng-demo-1 kernel: [54980.445040]  schedule_timeout+0x1d8/0x300
Dec 25 19:50:27 xcp-ng-demo-1 kernel: [54980.445041]  wait_for_completion+0xb9/0x140
Dec 25 19:50:27 xcp-ng-demo-1 kernel: [54980.445043]  transport_generic_free_cmd+0xd1/0x160 [target_core_mod]
Dec 25 19:50:27 xcp-ng-demo-1 kernel: [54980.445044]  iscsit_free_cmd+0x3e/0x90 [iscsi_target_mod]
Dec 25 19:50:27 xcp-ng-demo-1 kernel: [54980.445045]  iscsit_close_connection+0x527/0x860 [iscsi_target_mod]
Dec 25 19:50:27 xcp-ng-demo-1 kernel: [54980.445046]  kthread+0xf8/0x130
Dec 25 19:50:27 xcp-ng-demo-1 kernel: [54980.445047]  ret_from_fork+0x1f/0x40
";

    fn trx(stack: Option<&str>) -> ThreadSample {
        ThreadSample {
            pid: 977835,
            comm: "iscsi_trx".into(),
            state: 'D',
            stack: stack.map(str::to_string),
        }
    }

    fn login(stack: Option<&str>) -> ThreadSample {
        ThreadSample {
            pid: 1044479,
            comm: "kworker/1:0+events".into(),
            state: 'D',
            stack: stack.map(str::to_string),
        }
    }

    /// Samples every `every` s from `from` to `to` inclusive.
    fn run(
        from: u64,
        to: u64,
        every: u64,
        susp: Option<bool>,
        threads: &[ThreadSample],
    ) -> Vec<Sample> {
        (from..=to)
            .step_by(every as usize)
            .map(|at| Sample {
                at,
                drbd_suspended: susp,
                threads: threads.to_vec(),
            })
            .collect()
    }

    #[test]
    fn the_captured_stacks_are_the_hang_signature() {
        assert!(hang_stack(STACK_TRX));
        assert!(hang_stack(STACK_LOGIN));
        assert!(!hang_stack(STACK_IO));
        // The sysrq-w text, split per thread, reads the same.
        let (a, b) = SYSRQ_D2.split_at(SYSRQ_D2.find("kworker/0:2").unwrap());
        assert!(hang_stack(a));
        assert!(hang_stack(b));
        // The generic target frame alone (another fabric) is not enough, nor
        // a frame the unwinder only guessed.
        assert!(!hang_stack(
            "[<0>] transport_generic_free_cmd+0xd1/0x160 [target_core_mod]\n"
        ));
        assert!(!hang_stack(
            " ? iscsi_check_for_session_reinstatement+0x1de/0x270 [iscsi_target_mod]\n"
        ));
        assert!(suspect_comm("iscsi_trx") && suspect_comm("kworker/1:0+events"));
        assert!(!suspect_comm("tapdisk") && !suspect_comm("xhad"));
        assert_eq!(comm_base("kworker/1:0+events"), "kworker/1:0");
        assert_eq!(comm_base("kworker/1:0-events"), "kworker/1:0");
        assert_eq!(comm_base("kworker/0:1H"), "kworker/0:1H");
        assert_eq!(comm_base("iscsi_trx"), "iscsi_trx");
    }

    #[test]
    fn the_hung_task_reports_are_read_from_the_kernel_log() {
        let r = parse_hung_reports(KERN_D1);
        assert_eq!(
            r,
            vec![
                HungReport {
                    pid: 1044479,
                    comm: "kworker/1:0".into()
                },
                HungReport {
                    pid: 977835,
                    comm: "iscsi_trx".into()
                },
            ]
        );
        // demo-2's reports in the dmesg form, without the syslog prefix.
        let d2 = format!(
            "[  847.883337] INFO: task iscsi_trx:11526 blocked for more than 120 seconds.\n{}",
            SYSRQ_D2.split_at(SYSRQ_D2.find("kworker/0:2").unwrap()).0
        );
        assert_eq!(parse_hung_reports(&d2).len(), 1);
        // A hung-task report of another thread (xhad on the statefile) is not
        // the target's.
        let xhad = "[ 5.0] INFO: task xhad:4242 blocked for more than 120 seconds.\n\
                    [ 5.0]  io_schedule+0x16/0x40\n[ 5.0]  ret_from_fork+0x1f/0x40\n";
        assert!(parse_hung_reports(xhad).is_empty());
        // A kworker reported blocked on ordinary I/O is not either.
        let kw = format!(
            "[ 5.0] INFO: task kworker/0:1:77 blocked for more than 120 seconds.\n{STACK_IO}"
        );
        assert!(parse_hung_reports(&kw).is_empty());
    }

    #[test]
    fn the_incident_is_named_after_two_minutes_with_drbd_running() {
        let stuck = [trx(Some(STACK_TRX)), login(Some(STACK_LOGIN))];
        // Frozen first (DRBD suspended): the waits are normal and never count.
        let mut s = run(0, 300, 15, Some(true), &stuck);
        assert_eq!(decide(&s, &[], OwnLogin::default()), None);
        // Resumed at 315: stuck on, every 15 s.
        s.extend(run(315, 420, 15, Some(false), &stuck));
        assert_eq!(
            decide(&s, &[], OwnLogin::default()),
            None,
            "105 s is not enough"
        );
        s.extend(run(435, 435, 15, Some(false), &stuck));
        let v = decide(&s, &[], OwnLogin::default()).unwrap();
        assert_eq!(v.since, 315);
        assert_eq!(v.evidence, Evidence::Stacks);
        assert_eq!(v.threads.len(), 2);
        assert!(!v.login_timeouts);
        // Corroborated by two own-portal login timeouts in a row.
        let l = OwnLogin {
            timeouts_in_a_row: 2,
            last_ok_at: Some(100),
        };
        assert!(decide(&s, &[], l).unwrap().login_timeouts);
    }

    #[test]
    fn the_kernel_report_names_it_with_an_unreadable_stack() {
        let reports = parse_hung_reports(KERN_D1);
        let blind = [trx(None), login(None)];
        let s = run(0, 15, 15, Some(false), &blind);
        assert_eq!(
            decide(&s, &reports, OwnLogin::default()),
            None,
            "15 s settle only"
        );
        let s = run(0, 30, 15, Some(false), &blind);
        let v = decide(&s, &reports, OwnLogin::default()).unwrap();
        assert_eq!(v.evidence, Evidence::HungTaskReport);
        // Without the report, unreadable stacks never count, however long.
        let s = run(0, 600, 15, Some(false), &blind);
        assert_eq!(decide(&s, &[], OwnLogin::default()), None);
        // The report for a thread that has moved on (now on other frames)
        // does not count.
        let moved = [trx(Some(STACK_IO))];
        let s = run(0, 300, 15, Some(false), &moved);
        assert_eq!(decide(&s, &reports, OwnLogin::default()), None);
    }

    #[test]
    fn a_suspend_a_gap_or_a_thread_that_ran_restarts_the_count() {
        let stuck = [trx(Some(STACK_TRX))];
        // A suspend in the middle: the count starts again after it.
        let mut s = run(0, 90, 15, Some(false), &stuck);
        s.extend(run(105, 105, 15, Some(true), &stuck));
        s.extend(run(120, 225, 15, Some(false), &stuck));
        assert_eq!(decide(&s, &[], OwnLogin::default()), None);
        // An unknown DRBD state counts as suspended.
        let mut s = run(0, 90, 15, Some(false), &stuck);
        s.extend(run(105, 105, 15, None, &stuck));
        s.extend(run(120, 225, 15, Some(false), &stuck));
        assert_eq!(decide(&s, &[], OwnLogin::default()), None);
        // The sampler stalled: a gap over a minute breaks the run.
        let mut s = run(0, 60, 15, Some(false), &stuck);
        s.extend(run(130, 200, 15, Some(false), &stuck));
        assert_eq!(decide(&s, &[], OwnLogin::default()), None);
        // The thread left D for one sample: a wait that progresses.
        let mut s = run(0, 60, 15, Some(false), &stuck);
        s.extend(run(75, 75, 15, Some(false), &[]));
        s.extend(run(90, 200, 15, Some(false), &stuck));
        assert_eq!(decide(&s, &[], OwnLogin::default()), None);
        // Another pid under the same name: a new connection, not the same wait.
        let mut other = trx(Some(STACK_TRX));
        other.pid = 5;
        let mut s = run(0, 60, 15, Some(false), &stuck);
        s.extend(run(75, 180, 15, Some(false), &[other]));
        assert_eq!(decide(&s, &[], OwnLogin::default()), None);
    }

    #[test]
    fn routine_login_timeouts_after_a_freeze_are_not_a_hang() {
        // The routine burst (up to about 323 s): logins time out while the
        // old session's close waits on commands the frozen copy holds. The
        // threads wait with DRBD suspended, then finish within seconds of the
        // resume, and the own-portal login times out meanwhile.
        let stuck = [trx(Some(STACK_TRX)), login(Some(STACK_LOGIN))];
        let mut s = run(0, 315, 15, Some(true), &stuck);
        s.extend(run(330, 345, 15, Some(false), &stuck));
        s.extend(run(360, 900, 15, Some(false), &[]));
        let l = OwnLogin {
            timeouts_in_a_row: 2,
            last_ok_at: None,
        };
        assert_eq!(decide(&s, &[], l), None);
        let mut w = LioWatch::default();
        for x in s {
            w.push(x);
            assert_eq!(w.update(l), Change::Unchanged);
        }
        // Login timeouts alone, no stuck thread at all: never.
        let s = run(0, 900, 15, Some(false), &[]);
        assert_eq!(decide(&s, &[], l), None);
    }

    #[test]
    fn the_warning_only_events_are_not_a_hang() {
        // The kernel warning of the race (iscsi_target_util.c:749) with no
        // stuck thread afterwards: nothing in the reports, nothing stuck.
        assert!(parse_hung_reports(KERN_D1.lines().next().unwrap()).is_empty());
        let s = run(0, 600, 15, Some(false), &[]);
        assert_eq!(
            decide(
                &s,
                &parse_hung_reports(KERN_D1.lines().next().unwrap()),
                OwnLogin::default()
            ),
            None
        );
    }

    #[test]
    fn a_login_the_target_answered_vetoes_and_clears() {
        let stuck = [trx(Some(STACK_TRX))];
        let s = run(15, 315, 15, Some(false), &stuck);
        let ok = OwnLogin {
            timeouts_in_a_row: 0,
            last_ok_at: Some(200),
        };
        assert_eq!(decide(&s, &[], ok), None);
        // A login before the run began says nothing.
        let early = OwnLogin {
            timeouts_in_a_row: 0,
            last_ok_at: Some(10),
        };
        assert!(decide(&s, &[], early).is_some());
        let mut w = LioWatch::default();
        for x in s {
            w.push(x);
        }
        assert!(matches!(w.update(OwnLogin::default()), Change::Raised(_)));
        assert_eq!(w.update(ok), Change::Cleared);
    }

    #[test]
    fn a_raised_verdict_holds_through_a_later_freeze_and_clears_when_the_threads_go() {
        let stuck = [trx(Some(STACK_TRX)), login(Some(STACK_LOGIN))];
        let mut w = LioWatch::default();
        let mut raised = 0;
        for x in run(0, 150, 15, Some(false), &stuck) {
            w.push(x);
            if matches!(w.update(OwnLogin::default()), Change::Raised(_)) {
                raised += 1;
            }
        }
        assert_eq!(raised, 1);
        assert!(w.latched().is_some());
        for x in run(165, 300, 15, Some(true), &stuck) {
            w.push(x);
            assert_eq!(w.update(OwnLogin::default()), Change::Unchanged);
        }
        // Only the login kworker left: still stuck.
        w.push(run(315, 315, 15, Some(false), &[login(Some(STACK_LOGIN))]).remove(0));
        assert_eq!(w.update(OwnLogin::default()), Change::Unchanged);
        // Gone (a reboot does this; so would a kernel that recovers).
        w.push(run(330, 330, 15, Some(false), &[]).remove(0));
        assert_eq!(w.update(OwnLogin::default()), Change::Cleared);
        assert!(w.latched().is_none());
        // The window keeps ten minutes.
        for x in run(345, 2000, 15, Some(false), &[]) {
            w.push(x);
        }
        let last = w.samples.back().unwrap().at;
        assert!(w.samples.front().unwrap().at >= last - KEEP_SECS);
    }

    #[test]
    fn the_marker_round_trips_and_holds_only_while_a_thread_is_stuck() {
        let v = Verdict {
            since: 315,
            threads: vec![
                (977835, "iscsi_trx".into()),
                (1044479, "kworker/1:0+events".into()),
            ],
            evidence: Evidence::Stacks,
            login_timeouts: true,
        };
        let m = parse_marker(&marker_text(&v, 1_766_688_000)).unwrap();
        assert_eq!(m.since_unix, 1_766_688_000);
        assert_eq!(m.evidence, "stacks");
        assert!(m.login_timeouts);
        assert_eq!(m.threads, v.threads);
        assert_eq!(
            parse_marker("since=1\nevidence=stacks\nlogin_timeouts=0\nthreads=\n"),
            None
        );
        assert_eq!(parse_marker("since=1\nbogus=2\n"), None);
        let root = std::env::temp_dir().join(format!("twinstor-lio-marker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        assert!(!marker_live(&m, &root));
        std::fs::create_dir_all(root.join("1044479")).unwrap();
        std::fs::write(
            root.join("1044479/stat"),
            "1044479 (kworker/1:0-events) S 2 0",
        )
        .unwrap();
        assert!(!marker_live(&m, &root), "running again");
        std::fs::write(
            root.join("1044479/stat"),
            "1044479 (kworker/1:0+events) D 2 0",
        )
        .unwrap();
        assert!(marker_live(&m, &root));
        std::fs::write(root.join("1044479/stat"), "1044479 (bash) D 1 0").unwrap();
        assert!(!marker_live(&m, &root), "pid reused by another process");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_texts_send_to_one_reboot_at_a_time_and_nothing_else() {
        let all = format!("{HUNG_TEXT} {HUNG_ADVICE} {}", alert_text("now"));
        assert!(HUNG_TEXT.contains("accepts no login"));
        assert!(HUNG_ADVICE.starts_with("Reboot this host"));
        assert!(HUNG_ADVICE.contains("One host at a time"));
        assert!(HUNG_ADVICE.contains("DRBD Connected"));
        assert!(!all.contains("both hosts"));
        assert!(!all.contains("DP.destroy") && !all.contains("message-cli"));
        assert!(!all.contains("systemctl restart"));
        assert!(!all.contains('\u{2014}'));
        let m = Marker {
            since_unix: 1_766_688_000,
            evidence: "stacks".into(),
            login_timeouts: true,
            threads: vec![(1, "iscsi_trx".into())],
        };
        let lines = status_lines(&m);
        let flat: Vec<&str> = lines.split_whitespace().collect();
        assert!(flat.join(" ").contains("timed out twice in a row"));
        // Printed after an 18-column indent: 80 columns at most.
        assert!(lines.lines().all(|l| l.chars().count() <= 62), "{lines}");
    }

    #[test]
    fn the_restart_reason_drops_the_release_runbook_while_the_storage_is_down() {
        // The reason the rig showed while the target was hung.
        let rig = "not started here: XAPI's storage layer on this host still holds datapaths of \
                   destroyed domains on its disks (vbd/105/xvdb on VDI 5162bd14), so a start here \
                   would reuse a stale attachment; release them on this host with: message-cli \
                   call org.xen.xapi.storage --timeout 60 --body '{\"method\":\"DP.destroy\"}' \
                   ; message-cli call org.xen.xapi.storage --timeout 60 --body '{}'";
        assert_eq!(restart_reason(rig, None), rig);
        let r = restart_reason(rig, Some(StorageDown::HungTarget));
        assert!(r.starts_with("not started here: XAPI's storage layer"));
        assert!(r.contains("would reuse a stale attachment; the restart waits for the storage"));
        assert!(r.contains("kernel iSCSI target is hung"));
        assert!(!r.contains("message-cli") && !r.contains("DP.destroy"));
        assert_eq!(
            restart_reason(&r, Some(StorageDown::HungTarget)),
            r,
            "said once"
        );
        // The leftover-tapdisk reason cuts at its sentence.
        let tap = "disk handles left open (tapdisk 7) hold its disks; closing one now would write \
                   stale metadata, so twinstor does not. Kill each without a close (`kill -9 \
                   <pid>`), then release its datapath (`message-cli call x`)";
        let r = restart_reason(tap, Some(StorageDown::NoUsablePath));
        assert!(
            r.starts_with("disk handles left open (tapdisk 7) hold its disks; closing one now")
        );
        assert!(r.contains("so twinstor does not; the restart waits"));
        assert!(r.contains("no usable iSCSI path"));
        assert!(!r.contains("kill -9") && !r.contains("message-cli"));
        // A reason without a runbook keeps its words.
        let r = restart_reason(
            "cannot read XAPI's storage datapaths on this host (m-cli: Timeout)",
            Some(StorageDown::HungTarget),
        );
        assert!(r.starts_with(
            "cannot read XAPI's storage datapaths on this host (m-cli: Timeout); the restart waits"
        ));
        for d in [StorageDown::HungTarget, StorageDown::NoUsablePath] {
            let w = d.waits("the restart");
            assert!(
                !w.contains("DP.destroy") && !w.contains("both hosts") && !w.contains('\u{2014}')
            );
        }
    }

    #[test]
    fn the_proc_scan_keeps_stuck_target_threads_only() {
        let root = std::env::temp_dir().join(format!("twinstor-lio-proc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let put = |pid: u32, stat: &str, stack: Option<&str>| {
            let d = root.join(pid.to_string());
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("stat"), stat).unwrap();
            if let Some(s) = stack {
                std::fs::write(d.join("stack"), s).unwrap();
            }
        };
        put(
            977835,
            "977835 (iscsi_trx) D 2 0 0 0 -1 2129984 0 0",
            Some(STACK_TRX),
        );
        put(1044479, "1044479 (kworker/1:0+events) D 2 0 0 0", None);
        // Running, not D.
        put(11, "11 (iscsi_np) S 2 0 0 0", Some(STACK_TRX));
        // A user process with a target-like name (not a kernel thread).
        put(4000, "4000 (iscsi_trx) D 1 0 0 0", Some(STACK_TRX));
        // Another kernel thread.
        put(12, "12 (kswapd0) D 2 0 0 0", None);
        std::fs::create_dir_all(root.join("self")).unwrap();
        let t = scan_proc(&root).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(t[0], trx(Some(STACK_TRX)));
        assert_eq!(t[1], login(None));
        assert_eq!(
            parse_stat("5 (a (b) c) D 2 0"),
            Some(("a (b) c".to_string(), 'D', 2))
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
