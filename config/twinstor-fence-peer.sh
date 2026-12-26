#!/bin/bash
#
# DRBD fence-peer handler for TWINSTOR.
#
# Runs on the node that just lost its DRBD peer. In arbitrated mode
# (`fencing resource-and-stonith`) DRBD has already SUSPENDED I/O before
# invoking this handler, so nothing diverges while we decide. In fate-shared
# mode (`fencing resource-only`) I/O keeps flowing while the handler runs: a
# node that ends up yielding has served writes for those seconds (the ping
# timeouts), and they are discarded when it resyncs from the peer. The
# decision is one question: can I still serve clients, i.e. reach the network?
#
#   Any ping target reachable:   exit 4 (peer assumed outdated; DRBD resumes
#                                me as the sole Primary, I serve clients).
#   No target reachable:         exit 1 (I cannot serve clients; DRBD keeps my
#                                I/O frozen, I yield). If a peer is alive on the
#                                direct link it becomes the sole server and XHA
#                                then fences me so my VMs restart on it. If the
#                                peer is gone too I am genuinely isolated and
#                                stay frozen: a clean outage, never corruption.
#
# Ping targets (in order):
#   1. Default gateway (auto-detected from the routing table). When
#      /etc/twinstor/client-probe is set (always-on addresses on the
#      gateway's network, for a gateway that does not answer ping), those
#      addresses and the gateway are one target: they are pinged together
#      and any answer counts.
#   2. /etc/twinstor/ping-targets (managed-switch IP, second router, ...)
#
# Arbitrated mode only: the peer's direct-link IP in /etc/twinstor/direct-peer
# is probed to LABEL the outcome (yield-to-live-peer vs isolated). It does not
# change the survive/yield decision, which is gateway reachability, because
# that is what actually proves we can still serve clients. A node that kept the
# direct link but lost its switch still cannot serve clients and must yield.
#
# "Any of N" reachability is the same model vSphere HA uses: one reachable
# target means we are not isolated.

# The TWINSTOR_* overrides exist for the handler's tests; DRBD never sets them.
export PATH="${TWINSTOR_SHIM_PATH:+$TWINSTOR_SHIM_PATH:}/usr/bin:/usr/sbin:/bin:/sbin:$PATH"
RESOURCE="${DRBD_RESOURCE:-twinstor-data}"
ETC="${TWINSTOR_ETC_DIR:-/etc/twinstor}"
RUN="${TWINSTOR_RUN_DIR:-/run/twinstor}"
LOG="${TWINSTOR_FENCE_LOG:-/var/log/twinstor-fence-peer.log}"
YIELD_MARKER="$RUN/fence-yielded"
# Durable: survives the reboot that pool HA may give this host.
VARLIB="${TWINSTOR_VARLIB_DIR:-/var/lib/twinstor}"
ACKED_RECORD="$VARLIB/acked-while-disconnected"
FS_FREEZE_FLAG="$RUN/fs-freeze"

# Every line names its run ([pid]): DRBD can start a second run while one is
# still deciding, and their lines interleave. Timestamps carry the offset, to
# line up with the daemon's log.
log() {
    echo "$(date '+%Y-%m-%dT%H:%M:%S%z') [$$] $1" >> "$LOG"
    logger -t twinstor "fence-peer[$$]: $1"
}

# DRBD 9.2.16 can also lift the freeze of this very disconnect: the work it
# queues when a connection is established clears the fencing suspend (and the
# mark that makes the next write start a new data generation) from the state
# it saw then, so when the link drops again before that work runs, it clears
# the new disconnect's freeze ("susp-io( fencing -> no ) [after-fencing]" after
# the drop, with no fence-peer answer in between). Writes then complete onto
# this copy alone, acknowledged, under the old generation, and the next
# reconnect can call the copies identical and drop the bitmap ("no-sync by
# rule=reconnected"): a test pool lost acknowledged writes that way. The kernel
# log tells this apart from a lift that belongs (a fence-peer answer of 3 to 7
# before an after-fencing line, a resume while connected): in log order, after
# the latest drop of this resource, an after-fencing line not preceded by such
# an answer.
stale_fencing_clear() {
    timeout 5 dmesg 2>/dev/null | awk -v r="drbd $RESOURCE" '
        index($0, r) && index($0, "conn( Connected -> ") { drop = 1; answered = 0; cleared = 0; next }
        drop && index($0, r) && index($0, "fence-peer exit code") && $0 ~ /exit code [3-7] / { answered = 1 }
        drop && index($0, r) && index($0, "[after-fencing]") && !answered { cleared = 1 }
        END { exit !cleared }'
}
# The live data generation and the bitmap generation toward the peer, as
# "current bitmap" (16 hex digits each), or status 1. Read with `drbdsetup
# get-gi`, which reads DRBD's in-memory state over netlink without taking a
# lock, so it answers while the I/O is suspended. Never `drbdadm get-gi`: when
# its drbdsetup call fails it falls back to drbdmeta, which reads the on-disk
# metadata, and that can be older than the kernel's.
live_gi() {
    local node line cur rest bm
    node="${DRBD_PEER_NODE_ID:-}"
    [ -n "$node" ] || node=$(timeout 10 drbdsetup events2 "$RESOURCE" --now 2>/dev/null \
        | grep -o 'peer-node-id:[0-9]*' | head -1 | cut -d: -f2)
    case "$node" in ""|*[!0-9]*) return 1 ;; esac
    line=$(timeout 10 drbdsetup get-gi "$RESOURCE" "$node" 0 2>/dev/null | head -1)
    cur=${line%%:*}
    rest=${line#*:}
    bm=${rest%%:*}
    is_gen "$cur" && is_gen "$bm" || return 1
    echo "$cur $bm"
}

# This copy may have acknowledged writes while disconnected ($1 says how it
# was found): freeze it, mark the kernel log, and record it durably. The
# record is advisory: it names the interval for the alert, `twinstor status`
# and `twinstor verify-and-repair`, which compares both copies and resyncs
# what differs from this one. It changes no decision of the daemon.
# No new data generation is started here: on a test pool that turned the next
# handshake into a refusal by the peer ("I shall become SyncTarget, but I am
# primary!"), the peer then survived alone on a generation of its own (a fork
# of the two copies), and the writes were lost anyway. Without it the next
# handshake is the same no-sync as before this record existed, and the repair
# command recovers the blocks while both hosts keep serving. No record when a
# generation already exists toward the peer (a lift that landed after a drop
# starts one): the next handshake is then not "no-sync", and it resyncs or
# reports the split itself.
acked_window() {
    local gi cur bm
    suspend_io_live || log "WARNING: $1: suspend-io failed; this copy's I/O may still flow"
    # Marks the window as one a run acted on, for the daemon's after-the-fact
    # check of the kernel log (it alerts only on windows nobody recorded).
    echo "twinstor-fence-peer acked $RESOURCE $$ $(date +%s%N)" >> "$KMSG" 2>/dev/null
    cur=unknown
    bm=""
    if gi=$(live_gi); then
        cur=${gi% *}
        bm=${gi#* }
    fi
    if [ -n "$bm" ] && [ "$bm" != "0000000000000000" ]; then
        log "$1: this copy ran unfrozen while disconnected; frozen now; a data generation exists toward the peer ($cur over $bm), so the next handshake resyncs or reports these writes: no record"
        return 0
    fi
    mkdir -p "$VARLIB" 2>/dev/null
    {
        echo "# this copy may hold writes acknowledged while disconnected that the peer lacks (advisory: see twinstor verify-and-repair)"
        echo "old_current=$cur"
        echo "at=$(date +%s)"
        echo "run=$$"
        echo "why=$1"
    } > "$ACKED_RECORD.tmp" 2>/dev/null && sync && mv -f "$ACKED_RECORD.tmp" "$ACKED_RECORD" 2>/dev/null && sync
    log "$1: this copy ran unfrozen while disconnected and may hold acknowledged writes the peer lacks; frozen now and recorded ($ACKED_RECORD); no new data generation, so the next reconnect may call the copies identical: run twinstor verify-and-repair on this host once the pair is Connected and UpToDate"
}

# DRBD's stale after-fencing step also clears the mark that makes this Primary
# start a new data generation before its next write (NEW_CUR_UUID), and it
# does so even while a user suspend still holds the I/O. A lift while
# disconnected then serves the whole partition under the old generation, and
# the next handshake with a peer that kept it calls the copies identical and
# drops every block written meanwhile ("no-sync by rule=reconnected"). So
# before a lift while disconnected, when no generation was started for this
# disconnect (the bitmap generation toward the peer is still 0), one is
# started here. Never a second one: with one in place, another would push the
# peer's generation into history and make the next handshake a full resync.
# When DRBD's mark was not cleared, DRBD's own rotation at the lift then finds
# the peer's bitmap slot taken and starts nothing, so this is exactly the one
# generation DRBD would have started. Nothing is started when the generation
# cannot be read: the lift then goes on as it did before this guard. Primary
# runs only (a promote-time run is called under DRBD's admin lock, which
# new-current-uuid needs too). $1 names the lift, for the log.
fresh_generation_guard() {
    local disk gi cur bm out rc
    [ "$LOCAL_ROLE" = "Primary" ] || return 0
    connected_now && return 0
    disk=$(timeout 10 drbdadm dstate "$RESOURCE" 2>/dev/null | head -1 | cut -d/ -f1)
    if [ "$disk" != "UpToDate" ]; then
        log "generation guard ($1): this copy is ${disk:-unreadable}, not UpToDate: no new data generation started"
        return 0
    fi
    if ! gi=$(live_gi); then
        log "WARNING: generation guard ($1): the data generation could not be read (drbdsetup get-gi): lifting without starting one"
        return 0
    fi
    cur=${gi% *}
    bm=${gi#* }
    if [ "$bm" != "0000000000000000" ]; then
        log "generation guard ($1): a data generation exists for this disconnect ($cur over $bm): none started"
        return 0
    fi
    out=$(timeout 10 drbdadm new-current-uuid "$RESOURCE" 2>&1 9>&-)
    rc=$?
    if [ "$rc" = 0 ]; then
        log "generation guard ($1): new data generation started before the lift (it was $cur), so the writes from here on resync to the peer"
    else
        log "WARNING: generation guard ($1): new-current-uuid failed (rc=$rc: $(echo "$out" | head -1)): lifting without a new generation"
    fi
    return 0
}

# Only the user suspend is left: DRBD has applied its own after-fencing for
# this connection.
only_user_suspended() {
    local tok
    tok=$(timeout 3 drbdadm status "$RESOURCE" 2>/dev/null | head -1 | grep -o 'suspended:[^ ]*' | head -1)
    [ "${tok#suspended:}" = "user" ]
}
# The kernel log, whole or not at all: `timeout` cuts a slow read short, and a
# cut read holds the oldest lines only, so it would hide the newest drop.
# Status 1 when the read failed or timed out.
kernel_log() {
    local out
    out=$(timeout 5 dmesg 2>/dev/null) || return 1
    [ -n "$out" ] || return 1
    printf '%s\n' "$out"
}
# A drop of this resource in the kernel log after mark $1 (status 0). A log
# that cannot be read, or that no longer holds the mark, is no drop found
# (status 1); callers that must not act without proof use `lift_is_mine`.
dropped_since() {
    local klog
    klog=$(kernel_log) || return 1
    printf '%s\n' "$klog" | awk -v m="$1" -v r="drbd $RESOURCE " '
        index($0, m) { seen = 1; next }
        seen && index($0, r) && index($0, "conn( Connected -> ") { found = 1 }
        END { exit !found }'
}
# Whether this run may lift: it is the newest run, and the kernel log, read
# whole, holds this run's start mark with no drop of this resource after it.
# A newer run writes fence-peer.newest only after its own start work (up to
# about 1.5 s on a busy dom0), while DRBD logs the drop before it even calls
# the handler, so the log closes that gap. Without proof (log unreadable or cut
# short, mark gone from the ring) there is no lift: the daemon lifts a freeze
# left on a pair Connected for 5 s. LIFT_REFUSED says why, for the log.
LIFT_REFUSED=""
lift_is_mine() {
    local klog
    LIFT_REFUSED=""
    if [ "$(cat "$RUN/fence-peer.newest" 2>/dev/null)" != "$$" ]; then
        LIFT_REFUSED="a newer fence-peer run decides"
        return 1
    fi
    if ! klog=$(kernel_log); then
        LIFT_REFUSED="the kernel log could not be read whole"
        return 1
    fi
    printf '%s\n' "$klog" | awk -v m="$RUN_MARK" -v r="drbd $RESOURCE " '
        index($0, m) { seen = 1; drop = 0; next }
        seen && index($0, r) && index($0, "conn( Connected -> ") { drop = 1 }
        END { exit (seen ? (drop ? 2 : 0) : 3) }'
    case $? in
        0) return 0 ;;
        2) LIFT_REFUSED="the link dropped again since this run began" ;;
        *) LIFT_REFUSED="this run's start mark is not in the kernel log" ;;
    esac
    return 1
}
# Lift this run's freeze once the link is back and settled, at most once per
# run: Connected with both copies UpToDate, DRBD's own after-fencing for this
# connection applied (only the user suspend left, so no stale clear of its is
# still queued), still Connected after a 0.5 s hold-down, and `lift_is_mine`
# before the hold-down and again just before the resume. Then check again: a
# drop that came in between makes this copy one that may have taken writes
# while disconnected (`acked_window`). No check can be atomic with the link;
# this bounds the gap to the time between the last check and the resume, and
# a resume that lands on a disconnected Primary starts a new data generation
# (DRBD consumes its pending one), so the fork is visible, never silent.
SETTLE_HOLD_TENTHS="${TWINSTOR_SETTLE_HOLD_TENTHS:-5}"
LIFTED=0
settled_lift() {
    local i
    [ "$LIFTED" = 0 ] || return 1
    [ "$(timeout 2 drbdadm cstate "$RESOURCE" 2>/dev/null | head -1)" = "Connected" ] || return 1
    [ "$(timeout 2 drbdadm dstate "$RESOURCE" 2>/dev/null | head -1)" = "UpToDate/UpToDate" ] || return 1
    only_user_suspended || return 1
    lift_is_mine || return 1
    i=0
    while [ "$i" -lt "$SETTLE_HOLD_TENTHS" ]; do
        sleep 0.1
        [ "$(timeout 2 drbdadm cstate "$RESOURCE" 2>/dev/null | head -1)" = "Connected" ] || return 1
        i=$((i + 1))
    done
    only_user_suspended || return 1
    lift_is_mine || return 1
    LIFTED=1
    timeout 10 drbdadm resume-io "$RESOURCE" >/dev/null 2>&1 9>&-
    if ! connected_now || dropped_since "$RUN_MARK"; then
        io_suspended
        [ $? = 1 ] && acked_window "a lift on a settled link landed after a drop"
        return 1
    fi
    rm -f "$ENTRY_FREEZE" 2>/dev/null
    return 0
}

# Whether this copy ran with no suspend at all after the latest loss of the
# link (a `susp-io( ... -> no )` line of this resource after it): it may then
# hold acknowledged writes the peer lacks. Prints "frozen", "unfrozen" or
# "unknown" (log unreadable or no loss in it), for the texts that would
# otherwise claim that nothing was written here.
frozen_since_drop() {
    local klog
    klog=$(kernel_log) || { echo unknown; return; }
    printf '%s\n' "$klog" | awk -v r="drbd $RESOURCE" '
        index($0, r " ") && index($0, "conn( Connected -> ") { drop = 1; ran = 0; next }
        drop && index($0, r ": susp-io( ") && index($0, " -> no )") { ran = 1 }
        END { print (!drop ? "unknown" : (ran ? "unfrozen" : "frozen")) }'
}
served_text() {
    case "$(frozen_since_drop)" in
        frozen) echo "frozen since the disconnect, served nobody" ;;
        unfrozen) echo "but this copy ran unfrozen for a moment after the disconnect (kernel log), so writes acknowledged then may be on it alone" ;;
        *) echo "whether this copy stayed frozen since the disconnect cannot be read from the kernel log" ;;
    esac
}

# Every exit goes through here: one line naming the verdict (a stable id),
# and the same appended to $RUN/fence-verdict, whose new lines the daemon
# logs (cleared with /run at reboot). The line before it says why.
# A survive verdict lifts an entry freeze (below), from the newest run only:
# DRBD ignores an older run's exit code, and the newer run decides for it.
entry_freeze_release() {
    [ -f "$ENTRY_FREEZE" ] || return 0
    local newest
    newest=$(cat "$RUN/fence-peer.newest" 2>/dev/null)
    # A newer run that has already exited lifts nothing any more: this run's
    # verdict is the last word, so it releases.
    # Not for the arbitrated keeper's survive verdict: a newer keeper run
    # never stands aside for its own copy unless its gateway is gone, and a
    # freeze kept here outlived the verdict DRBD applied (a test pair stayed
    # frozen until the HA watchdog rebooted it).
    if [ "$ARB_KEEPER" != 1 ] && [ "$newest" != "$$" ] && [ -n "$newest" ] && kill -0 "$newest" 2>/dev/null; then
        log "a newer fence-peer run decides this disconnect: the entry freeze stays for it"
        return 0
    fi
    # ... unless it yielded: its suspend is the yield's, which only the
    # daemon lifts.
    if [ "$newest" != "$$" ] && [ -f "$YIELD_MARKER" ]; then
        log "a newer fence-peer run yielded: the freeze stays as its yield"
        return 0
    fi
    # Arbitrated, Connected again: only after a reconnect that replayed the
    # held writes (`reconnect_replayed`).
    if arb_lift_refused; then
        log "arbitrated: connected again but DRBD did not replay the held writes ($REPLAY_SEEN): the entry freeze stays; the daemon lifts it behind a cut of this host's portal"
        return 0
    fi
    # Connected again: only the settled lift, with its checks, releases it.
    if connected_now; then
        settled_lift && { log "connected again and settled: the entry freeze is lifted"; return 0; }
        user_suspended || { rm -f "$ENTRY_FREEZE" 2>/dev/null; return 0; }
        log "connected again but the lift is not proven safe here (${LIFT_REFUSED:-not settled}): the entry freeze stays; the daemon lifts it once the pair has been Connected for 5 s"
        return 0
    fi
    # Disconnected (the survivor's lift): not when the link came back and
    # dropped again since this run began; the run for the newer disconnect
    # decides. An unreadable log does not hold a survivor frozen.
    if [ "$ARB_KEEPER" != 1 ] && dropped_since "$RUN_MARK"; then
        log "the link came back and dropped again since this run began: the entry freeze stays for the run deciding the newer disconnect"
        return 0
    fi
    local pid
    fresh_generation_guard survive_lift
    timeout 10 drbdadm resume-io "$RESOURCE" >/dev/null 2>&1 9>&- &
    pid=$!
    for _ in $(seq 1 20); do
        sleep 0.5
        user_suspended || break
        kill -0 "$pid" 2>/dev/null || { wait "$pid"; user_suspended || break; }
    done
    if user_suspended; then
        log "WARNING: could not lift the entry freeze (drbdadm resume-io): this node stays frozen until the daemon lifts it"
    else
        rm -f "$ENTRY_FREEZE" 2>/dev/null
        log "entry freeze lifted for the survive verdict"
    fi
}

# A survive verdict is stale when the connection came back and dropped again
# while this run decided: DRBD acts on it once this run exits (it lifts the
# freeze), and only then starts the run for the newer disconnect, which may
# yield. Seen on a fate-shared test pool under 40% packet loss: the writes
# queued during the freeze were acknowledged in the moment between the two,
# and discarded. In the modes that rely on the freeze, such a run stays frozen
# instead (exit 1, no yield marker) and leaves the decision to the newer run.
# The newer disconnect is DRBD's own kernel log line after this run's marker
# in the kernel log, in log order: the printk clock and /proc/uptime drift
# apart by tenths of a second on a dom0 (measured), more than the gap between
# the triggering disconnect and this run's start. No marker (it could not be
# written) reads as no newer disconnect. Not when the pair is Connected again
# (writes replicate), nor for an arbitrated keep, which stands for the episode.
KMSG="${TWINSTOR_KMSG:-/dev/kmsg}"
RUN_MARK="twinstor-fence-peer run $$ $(date +%s%N) start"
echo "$RUN_MARK" > "$KMSG" 2>/dev/null
superseded_survive() {
    { [ "$FREEZE" = 1 ] || [ -n "$DIRECT_PEER" ]; } || return 1
    [ "$LOCAL_ROLE" = "Primary" ] || return 1
    case "$(timeout 5 drbdadm cstate "$RESOURCE" 2>/dev/null | head -1)" in
        Connected|Sync*|"") return 1 ;;
    esac
    timeout 5 dmesg 2>/dev/null | awk -v m="$RUN_MARK" -v r="drbd $RESOURCE " '
        index($0, m) { seen = 1; next }
        seen && index($0, r) && index($0, "conn( Connected -> ") { found = 1 }
        END { exit !found }'
}

# A survive verdict given while the pair is Connected again (a flap defused,
# a reconnect during the tiebreak): DRBD keeps its fencing freeze and applies
# this verdict only at its next state change, which can be the link dropping
# again: the writes held since the first disconnect then complete onto this
# copy alone, acknowledged, and a later resolution can discard them (a
# fate-shared test pool under 40% packet loss lost writes that way). Lift the
# freeze here while still Connected, so they replicate; the next disconnect
# then freezes afresh.
resume_if_connected() {
    # One lift decision per run: refused or spent stays so.
    { [ "$LIFTED" = 1 ] || [ -n "$LIFT_REFUSED" ]; } && return 0
    case "$(timeout 5 drbdadm cstate "$RESOURCE" 2>/dev/null | head -1)" in
        Connected|Sync*) ;;
        *) return 0 ;;
    esac
    io_suspended || return 0
    if [ -n "$DIRECT_PEER" ] && ! reconnect_replayed; then
        log "arbitrated: connected again but DRBD did not replay the held writes ($REPLAY_SEEN): the freeze is not lifted here"
        return 0
    fi
    for _ in $(seq 1 10); do
        if settled_lift; then
            log "connected again and settled: the freeze is lifted now, so the held writes replicate"
            return 0
        fi
        # A refusal by `lift_is_mine` never turns into a lift later, nor does
        # a resume already issued.
        if [ -n "$LIFT_REFUSED" ] || [ "$LIFTED" = 1 ]; then
            io_suspended && log "connected again but this run does not lift (${LIFT_REFUSED:-its one lift is spent}): the freeze stays; the daemon lifts it once the pair has been Connected for 5 s"
            return 0
        fi
        io_suspended || return 0
        sleep 0.3
    done
    io_suspended && log "connected again but not settled within about 8 s: the freeze stays; the daemon lifts it once the pair has been Connected for 5 s"
    return 0
}

# Freeze mode and arbitrated mode (both rely on DRBD's fencing freeze): a
# survive verdict given while the pair is Connected again is not handed to
# DRBD as "peer fenced" (exit 4). DRBD keeps that answer and
# applies it at its next state change: when that is the link dropping again,
# it lifts the fresh freeze at once ("susp-io( fencing -> no )
# [after-fencing]") and the writes in flight complete onto this copy alone,
# acknowledged (test pools under 30-40% packet loss lost writes that way in
# both modes, after every other gap was closed). The freeze is lifted here instead
# (`resume_if_connected`), and the run reports no fencing done (exit 1), so the
# next disconnect freezes and runs this handler afresh.
connected_now() {
    case "$(timeout 5 drbdadm cstate "$RESOURCE" 2>/dev/null | head -1)" in
        Connected|Sync*) return 0 ;;
    esac
    return 1
}

# Arbitrated mode: a write held across the replication loss can be written
# locally with its network leg still pending. When the pair reconnects
# without a resync (`uuid_compare()=no-sync`), DRBD sends that write to the
# peer again, and completing it is truthful. When the reconnect makes this
# copy the sync target, DRBD 9.2.16 cancels the network leg and, as soon as
# nothing suspends the resource, completes the write with success from the
# local result alone: the initiator holds an acknowledgement for a write the
# peer never had, which the resync then overwrites (or, with both bitmaps
# empty at the handshake, the copies silently differ). So a lift while
# Connected again first needs proof that every handshake since the writes
# were held was a no-sync one: at least one `uuid_compare()=` line for this
# resource in that window of the kernel log, and every one of them
# `no-sync`. While this host holds a user suspend the window starts at the
# last hold mark (`suspend_io_live`): a later link loss is not enough, since
# a reconnect that made this copy the target, then a brief second loss (DRBD
# drops the connection itself after a lift, "peer request with dagtag N not
# found") and a no-sync reconnect would read as proof while the held writes
# had lost their network leg at the first. No hold mark in the log (the ring
# wrapped, the mark could not be written) is no proof, and neither is a
# window whose last handshake came before the last link loss. Without a user
# suspend (DRBD's fencing suspend alone, as on the keeper) the window starts
# at the last `conn( Connected -> ` (the last loss of the link). No such line,
# an unreadable log or a resync in progress is no proof. REPLAY_SEEN says
# what was found, for the log.
REPLAY_SEEN=""
reconnect_replayed() {
    local cs held=0
    cs=$(timeout 5 drbdadm cstate "$RESOURCE" 2>/dev/null | head -1)
    if [ "$cs" != "Connected" ]; then
        REPLAY_SEEN="connection ${cs:-unreadable}"
        return 1
    fi
    if timeout 3 drbdadm status "$RESOURCE" 2>/dev/null | grep -Eq 'replication:(WFBitMap|[A-Za-z]*Sync)'; then
        REPLAY_SEEN="resync in progress"
        return 1
    fi
    user_suspended && held=1
    REPLAY_SEEN=$(timeout 5 dmesg 2>/dev/null | awk -v c="drbd $RESOURCE " -v v="drbd $RESOURCE/" \
        -v h="twinstor-fence-peer hold $RESOURCE " -v held="$held" '
        held && index($0, h) { n = 0; bad = ""; mark = 1; next }
        index($0, c) && index($0, "conn( Connected -> ") {
            if (!held) { n = 0; bad = "" }
            m = 0
            next
        }
        index($0, v) && (i = index($0, "uuid_compare()=")) {
            s = substr($0, i + 15)
            sub(/ .*/, "", s)
            n++
            m++
            if (s != "no-sync") bad = s
        }
        END {
            if (held && !mark) print "no hold mark in the kernel log"
            else if (!n) print "no handshake in the kernel log since " (held ? "the hold" : "the last link loss")
            else if (!m) print "no handshake in the kernel log since the last link loss"
            else if (bad != "") print "handshake " bad
            else print "no-sync"
        }')
    [ "$REPLAY_SEEN" = "no-sync" ]
}

# 0 (the lift is refused) on an arbitrated host whose pair is Connected again
# without that proof.
arb_lift_refused() {
    [ -n "$DIRECT_PEER" ] && connected_now && ! reconnect_replayed
}

# A refused lift: the user suspend stays (taken now if absent, and then
# recorded as an entry freeze, so that a later survive verdict lifts it),
# nothing is lifted here and the run reports no fencing (exit 1). The daemon
# lifts it once the pair has converged, behind a cut of this host's portal, so
# that a completion released by the lift reaches no initiator, which replays
# the command on the other path.
hold_unproven() {
    local how="in place"
    if ! user_suspended; then
        if suspend_io_live; then
            how="taken now"
            echo "$$" > "$ENTRY_FREEZE" 2>/dev/null
        else
            how="FAILED (suspend-io)"
        fi
    fi
    log "arbitrated: connected again but DRBD did not replay the held writes ($REPLAY_SEEN): the freeze is not lifted here (user suspend $how); the daemon lifts it behind a cut of this host's portal"
}

# DRBD processes a returned fence-peer run at its next state change: when that
# is the link dropping again moments after the return (a run that ended
# because the pair reconnected), it lifts the fresh freeze at once ("susp-io(
# fencing -> no ) [after-fencing]"), whatever the exit code, and the writes in
# flight complete onto this copy alone. A disconnect while a run is still
# pending keeps its freeze. So a run that ends while Connected stays until the
# link has held for a while; if the link drops meanwhile, DRBD's next run
# starts frozen and this one's answer is ignored.
LINGER_SECS="${TWINSTOR_LINGER_SECS:-20}"
linger_while_connected() {
    local held=0
    while [ "$held" -lt "$((LINGER_SECS * 4))" ]; do
        sleep 0.25
        if ! connected_now; then
            log "the link dropped again while this run stayed: exiting; the next run starts frozen"
            return 0
        fi
        held=$((held + 1))
    done
    return 0
}

# Arbitrated keeper: a freeze episode, and a survive decision that sticks.
# On test pairs a write was pending in both Primaries (an initiator retried it
# through the keeper after its local session failed over), so every reconnect
# ended within about 30 ms in "Concurrent writes detected" and a disconnect;
# with a flapping link the reconnects came and went every few seconds. Every
# keeper run then found a newer disconnect and stood aside, the runs queued
# behind each other 25 s at a time, and both hosts stayed frozen until the HA
# watchdog rebooted them. DRBD ignores the exit code of a run during which a
# handshake committed ("Ignoring fence-peer exit code"), so an exit 4 alone
# lifts nothing in that case.
#
# The episode record holds the time of the episode's first keeper run (its
# first freeze); its modification time is the last keeper run's, and after
# KEEPER_EPISODE_IDLE without one the episode is over. A run that starts with
# the pair Connected and I/O running ends it too. Within the episode:
# - a stale keeper run lifts the keeper's freeze itself (`resume-io`, which
#   also starts a new data generation) once the episode is KEEPER_BOUND_AGE
#   old, after the same decision as any keeper survive verdict;
# - once a keeper run decided to survive (that lift, or any keeper exit 4),
#   the decision record holds the generation both copies shared, and a later
#   keeper run whose gateway answers and whose peer neither claims the win
#   nor bounces lifts its freeze and exits 4 at once (`keeper_sticky_try`),
#   before taking any freeze of its own and before waiting for the lock. Such
#   a run is short, so DRBD normally applies its exit 4 and marks the peer
#   Outdated, which ends the handler runs of the episode. The record counts
#   only while that generation is still this node's current or bitmap one, so
#   it never outlives the resync that follows.
# KEEPER_BOUND_AGE: XHA's timeout is 90 s here, and a keeper run takes up to
# about 30 s (probes, then a 25 s wait for the fallback path at the default
# connection interval); at 40 s one more run still ends well before the
# timeout.
KEEPER_EPISODE="$RUN/fence-keeper-episode"
KEEPER_DECIDED="$RUN/fence-keeper-decided"
KEEPER_BOUND_AGE=40
KEEPER_EPISODE_IDLE=120
ARB_KEEPER=0
is_gen() { case "$1" in [0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f]) return 0 ;; esac; return 1; }
# Whether the generation in file $1 is still this node's current or bitmap
# generation (bit 0 is DRBD's primary-at-the-time flag, not part of it).
gen_bound_here() {
    local u gi cur bm
    u=$(head -1 "$1" 2>/dev/null | tr -d ' ')
    is_gen "$u" || return 1
    gi=$(timeout 10 drbdadm get-gi "$RESOURCE" 2>/dev/null | head -1)
    cur=$(echo "$gi" | cut -d: -f1)
    bm=$(echo "$gi" | cut -d: -f2)
    { is_gen "$cur" && [ $(( 0x$cur & ~1 )) -ne 0 ] && [ $(( 0x$cur & ~1 )) -eq $(( 0x$u & ~1 )) ]; } \
        || { is_gen "$bm" && [ $(( 0x$bm & ~1 )) -ne 0 ] && [ $(( 0x$bm & ~1 )) -eq $(( 0x$u & ~1 )) ]; }
}
keeper_episode_end() {
    rm -f "$KEEPER_EPISODE" "$KEEPER_DECIDED" 2>/dev/null
    return 0
}
keeper_episode_live() {
    local at
    at=$(stat -c %Y "$KEEPER_EPISODE" 2>/dev/null) || return 1
    [ $(( $(date +%s) - at )) -lt "$KEEPER_EPISODE_IDLE" ]
}
keeper_episode_age() {
    local first
    first=$(head -1 "$KEEPER_EPISODE" 2>/dev/null | tr -dc '0-9')
    echo $(( $(date +%s) - ${first:-$(date +%s)} ))
}
# At the start of every keeper run: open the episode (dated from this run)
# unless one is live, else mark this run's activity.
keeper_episode_begin() {
    [ "$ARB_KEEPER" = 1 ] || return 0
    if keeper_episode_live; then
        touch "$KEEPER_EPISODE" 2>/dev/null
    else
        keeper_episode_end
        echo "$START_EPOCH" > "$KEEPER_EPISODE" 2>/dev/null
    fi
    return 0
}
keeper_decided() {
    [ "$ARB_KEEPER" = 1 ] && keeper_episode_live && gen_bound_here "$KEEPER_DECIDED"
}
# Record the keeper's survive decision with the generation both copies shared:
# the bitmap generation once this node has moved past it, else the current
# one. Called before the lift, which starts a new generation.
keeper_record_decision() {
    [ "$ARB_KEEPER" = 1 ] && keeper_episode_live || return 0
    keeper_decided && return 0
    local gi cur bm
    gi=$(timeout 10 drbdadm get-gi "$RESOURCE" 2>/dev/null | head -1)
    cur=$(echo "$gi" | cut -d: -f1)
    bm=$(echo "$gi" | cut -d: -f2)
    if is_gen "$bm" && [ $(( 0x$bm & ~1 )) -ne 0 ]; then
        echo "$bm" > "$KEEPER_DECIDED" 2>/dev/null
    elif is_gen "$cur" && [ $(( 0x$cur & ~1 )) -ne 0 ]; then
        echo "$cur" > "$KEEPER_DECIDED" 2>/dev/null
    fi
    return 0
}
# Lift this host's freeze (DRBD's fencing suspend and any user suspend) with
# `resume-io`, when suspended. $1 names the rule, for the log.
keeper_lift() {
    local pid
    io_suspended || return 0
    fresh_generation_guard "$1"
    timeout 10 drbdadm resume-io "$RESOURCE" >/dev/null 2>&1 9>&- &
    pid=$!
    for _ in $(seq 1 20); do
        sleep 0.5
        io_suspended || { rm -f "$ENTRY_FREEZE" 2>/dev/null; log "$1: the keeper's freeze is lifted"; return 0; }
        kill -0 "$pid" 2>/dev/null || break
    done
    io_suspended && log "WARNING: $1: the keeper's freeze could not be lifted (drbdadm resume-io)"
    return 0
}
# The keeper's survive evidence: a gateway or ping target answers.
keeper_gateway_up() {
    local t
    for t in $TARGETS; do
        probe_target "-c 1 -W 1" "$t" && return 0
        probe_target "-c 2 -W 1" "$t" && return 0
    done
    return 1
}
# Whether the peer's beacon claims the split-brain win (`W<gen>`) or an
# administrative bounce (`B`): the decision then does not stick. The first
# beacon line read is authoritative; none read claims nothing.
keeper_peer_objects() {
    local p line
    for p in $DIRECT_PEER $PEER_ADDR; do
        line=$(timeout 1 bash -c "exec 3<>/dev/tcp/$p/7900 && head -c 192 <&3" 2>/dev/null)
        case "$line" in
            *" twinstor1 "*" ${RESOURCE#twinstor-} "*)
                echo "$line" | awk -v r="${RESOURCE#twinstor-}" '
                    $2 == "twinstor1" && $4 == r { for (i = 6; i <= NF; i++) if ($i ~ /^W/ || $i == "B") { found = 1 } }
                    END { exit !found }'
                return
                ;;
        esac
    done
    return 1
}
# A keeper run in an episode whose survive decision stands: lift and exit 4
# at once, or return to decide in full (no gateway, the peer objects, a yield
# of this host in force, no decision).
keeper_sticky_try() {
    keeper_decided || return 0
    [ -f "$YIELD_MARKER" ] && return 0
    if ! keeper_gateway_up; then
        log "keeper_sticky: this episode's survive decision stands, but no gateway or ping target answers: deciding in full"
        return 0
    fi
    if keeper_peer_objects; then
        log "keeper_sticky: the peer's beacon claims the win or a bounce: deciding in full"
        return 0
    fi
    # The sticky lift is this run's verdict, before it waits for the lock; it
    # is still bound to the disconnect this run decides.
    if [ "$(cat "$RUN/fence-peer.newest" 2>/dev/null)" != "$$" ] || dropped_since "$RUN_MARK"; then
        log "keeper_sticky: a newer disconnect or a newer run since this run began: deciding in full"
        return 0
    fi
    log "keeper_sticky: this freeze episode's survive decision stands (episode $(keeper_episode_age)s old, a gateway answers): lifting the freeze -> exit 4"
    keeper_lift keeper_sticky
    verdict keeper_sticky 4
}

verdict() {
    # Arbitrated, Connected again: a survive verdict lifts the freeze only
    # after a reconnect that replayed the held writes (`reconnect_replayed`).
    if [ "$2" = 4 ] && [ -n "$DIRECT_PEER" ] && [ "$LOCAL_ROLE" = "Primary" ] && arb_lift_refused; then
        hold_unproven
        set -- "${1}_unproven" 1
    fi
    if [ "$2" = 4 ] && [ "$1" != keep_win ] && { [ "$FREEZE" = 1 ] || [ -n "$DIRECT_PEER" ]; } \
        && [ "$LOCAL_ROLE" = "Primary" ] && connected_now; then
        resume_if_connected
        if ! io_suspended; then
            linger_while_connected
            log "verdict=$1 given while Connected again: freeze lifted here; no fencing reported to DRBD (exit 1), so the next disconnect freezes afresh"
            set -- "${1}_connected" 1
        fi
    fi
    [ "$2" = 4 ] && [ "$LOCAL_ROLE" = "Primary" ] && resume_if_connected
    if [ "$2" = 4 ] && [ "$1" != keep_win ] && [ "$1" != keeper_sticky ] && superseded_survive; then
        if [ "$ARB_KEEPER" = 1 ] && keeper_episode_live \
            && [ "$(keeper_episode_age)" -ge "$KEEPER_BOUND_AGE" ]; then
            log "superseded_bound: the connection came back and dropped again while this run decided, and this freeze episode is $(keeper_episode_age)s old: DRBD ignores this run's exit code, so the keeper lifts its own freeze -> $1 (exit 4)"
            keeper_record_decision
            keeper_lift superseded_bound
        else
            log "the connection came back and dropped again while this run decided: its $1 verdict is stale, the run for the newer disconnect decides -> stay frozen (exit 1, no yield marker)"
            set -- superseded_survive 1
        fi
    fi
    [ "$2" = 4 ] && keeper_record_decision
    [ "$2" = 4 ] && entry_freeze_release
    [ "$ARB_KEEPER" = 1 ] && [ -f "$KEEPER_EPISODE" ] && touch "$KEEPER_EPISODE" 2>/dev/null
    log "verdict=$1 exit=$2 role=${LOCAL_ROLE:-unread} freeze=$FREEZE elapsed=$(( $(date +%s) - ${START_EPOCH:-$(date +%s)} ))s"
    mkdir -p "$RUN" 2>/dev/null
    echo "$(date +%s) $$ $1 $2" >> "$RUN/fence-verdict" 2>/dev/null
    exit "$2"
}

# Collect ping targets: default gateway first, then operator-supplied.
TARGETS=""
# The gateway is the next hop of the first default route that has one; the
# device is the one the default route leaves by.
ROUTE=$(ip route show default 2>/dev/null | awk '
    $1 == "default" {
        for (i = 2; i < NF; i++) {
            if ($i == "via" && gw == "") gw = $(i + 1)
            if ($i == "dev" && !seen) dev = $(i + 1)
        }
        seen = 1
    }
    END { print gw "|" dev }')
GATEWAY=${ROUTE%%|*}
DEFAULT_DEV=${ROUTE#*|}

# client-probe parse: begin
# The client-network probes: the daemon's list, read the way the daemon
# reads it (same lines, same addresses, same order), with shell builtins
# only: this runs with I/O frozen. A line counts when, after its comment and
# the blanks around it are dropped, it is exactly an IPv4 address in plain
# dotted decimal. At most three distinct addresses from the first 64 lines;
# nothing else in the file is ever handed to ping. A file holding a NUL byte
# is no list: shells disagree on a NUL inside a line, and the daemon refuses
# such a file too. `read -d ''` succeeds only when it meets a NUL.
valid_ipv4() {
    local IFS=. n
    case "$1" in
        ""|*[!0123456789.]*|.*|*.|*..*) return 1 ;;
    esac
    # shellcheck disable=SC2086
    set -- $1
    [ $# -eq 4 ] || return 1
    for n in "$@"; do
        case "$n" in
            0?*|????*) return 1 ;;
        esac
        [ "$n" -le 255 ] || return 1
    done
    return 0
}
PROBE_LIST=""
if [ -f "$ETC/client-probe" ] && ! IFS= read -r -d '' _ < "$ETC/client-probe"; then
    PROBE_COUNT=0
    PROBE_LINES=0
    BLANKS=$' \t\r'
    while IFS= read -r ip || [ -n "$ip" ]; do
        PROBE_LINES=$((PROBE_LINES + 1))
        [ "$PROBE_LINES" -gt 64 ] && break
        ip=${ip%%#*}
        # Longer than any address with its blanks: not worth trimming.
        [ "${#ip}" -gt 256 ] && continue
        ip=${ip#"${ip%%[!$BLANKS]*}"}
        ip=${ip%"${ip##*[!$BLANKS]}"}
        valid_ipv4 "$ip" || continue
        case " $PROBE_LIST " in
            *" $ip "*) continue ;;
        esac
        [ "$PROBE_COUNT" -ge 3 ] && continue
        PROBE_LIST="${PROBE_LIST:+$PROBE_LIST }$ip"
        PROBE_COUNT=$((PROBE_COUNT + 1))
    done < "$ETC/client-probe"
fi
# client-probe parse: end

# With probes, they and the gateway make one target, its addresses joined
# by `+`: they are set when the gateway does not answer, and pinging them in
# turn would cost every verdict the probe time of each silent one, with I/O
# frozen. Without probes the list is the gateway, then the ping targets.
if [ -n "$PROBE_LIST" ]; then
    TARGETS=${PROBE_LIST// /+}
    case " $PROBE_LIST " in
        *" $GATEWAY "*) ;;
        *) [ -n "$GATEWAY" ] && TARGETS="$TARGETS+$GATEWAY" ;;
    esac
else
    [ -n "$GATEWAY" ] && TARGETS="$GATEWAY"
fi

if [ -f "$ETC/ping-targets" ]; then
    while IFS= read -r ip || [ -n "$ip" ]; do
        ip=$(echo "$ip" | sed 's/#.*//' | tr -d ' ')
        # Already pinged with the probes.
        [ -n "$PROBE_LIST" ] && case " $PROBE_LIST $GATEWAY " in
            *" $ip "*) continue ;;
        esac
        [ -n "$ip" ] && TARGETS="$TARGETS $ip"
    done < "$ETC/ping-targets"
fi

# probe_target OPTIONS TARGET: ping one target, and leave the address that
# answered in ANSWERED. An ordinary target is one ping. The probes with the
# gateway are pinged all at once, each with the same options (so each keeps
# the gateway's tolerance to packet loss), and the first answer is the
# answer: the time to a verdict is one target's, however many of them are
# silent. A probe is pinged through the default route's device, as the
# daemon does: an address that has moved to another network must not stand
# for the client network. The pings still running when one has answered end
# on their own within their timeout; they hold neither the handler's lock
# nor its output.
probe_target() {
    local t
    ANSWERED=$2
    case " $PROBE_LIST " in
        *" ${2%%+*} "*) ;;
        *)
            # shellcheck disable=SC2086
            ping $1 "$2" >/dev/null 2>&1
            return
            ;;
    esac
    # shellcheck disable=SC2086
    ANSWERED=$(
        {
            for t in ${2//+/ }; do
                case " $PROBE_LIST " in
                    *" $t "*)
                        ( ping $1 ${DEFAULT_DEV:+-I "$DEFAULT_DEV"} "$t" >/dev/null 2>&1 && echo "$t" ) 9>&- 2>/dev/null &
                        ;;
                    *)
                        ( ping $1 "$t" >/dev/null 2>&1 && echo "$t" ) 9>&- 2>/dev/null &
                        ;;
                esac
            done
        } | {
            IFS= read -r t && echo "$t"
        }
    )
    [ -n "$ANSWERED" ]
}

# Arbitrated mode: peer's direct-link IP (for labelling the outcome only).
DIRECT_PEER=""
if [ -f "$ETC/direct-peer" ]; then
    DIRECT_PEER=$(sed 's/#.*//' "$ETC/direct-peer" | tr -d ' ' | grep -m1 .)
fi

# Fate-shared freeze mode, read once: the daemon keeps the flag (its PID)
# exactly while this node's fencing freezes I/O at a disconnect, never on
# arbitrated. Only a live daemon counts: a freeze-only yield must have a
# daemon here to resolve it (a stopped daemon leaves the policy armed).
FREEZE=0
BRIEFLY_CUT=0
if [ -z "$DIRECT_PEER" ] && [ -e "$FS_FREEZE_FLAG" ]; then
    FLAG_PID=$(tr -dc '0-9' < "$FS_FREEZE_FLAG" 2>/dev/null)
    # The daemon itself, not a reused PID: the installed binary running
    # `daemon` (the CLI runs the same binary). An upgrade replaces the file
    # before it restarts the daemon, and the kernel then names the running
    # one "<path> (deleted)": still the daemon, still in freeze mode (without
    # it, the handler took the keeper path between install and restart).
    FLAG_EXE=$(readlink "/proc/${FLAG_PID:-0}/exe" 2>/dev/null)
    if [ -n "$FLAG_EXE" ] && [ "${FLAG_EXE% (deleted)}" = "${TWINSTOR_DAEMON_EXE:-/usr/local/bin/twinstor}" ] \
        && tr '\0' '\n' < "/proc/$FLAG_PID/cmdline" 2>/dev/null | grep -qx daemon; then
        FREEZE=1
    fi
fi

# In freeze mode the yield marker is dated from here: the daemon counts the
# freeze budget from it, and the I/O froze when this run started, not when
# its probes and waits ended.
START_EPOCH=$(date +%s)
log "started: targets=[$TARGETS] direct_peer=[${DIRECT_PEER:-none}] resource=[$RESOURCE] freeze=[$FREEZE]"

# Promote-time guard: when this node is still Secondary, this handler runs
# because a promote wants the unreachable peer marked outdated. If the
# peer's DRBD listener is in fact accepting on a replication address, the
# partition has already healed under us (a link flap, or our own link coming
# back mid-attempt): outdating it now would promote a stale copy alongside a
# live Primary and manufacture a dual-master split-brain the auto-heal
# ladder then has to unwind. Refuse instead (exit 1): the promote fails
# cleanly, DRBD connects within a couple of connect-int rounds, and the node
# rejoins as a plain sync target. The probe is the DRBD PORT, not ICMP, on
# purpose: a host that pings but whose storage stack is down (dead daemon,
# missing kmod) must not block a lone survivor forever; its closed port lets
# the normal decision below proceed. Serve-time fencing (role Primary, I/O
# suspended) keeps the gateway-only DECISION (refusing there would freeze a
# healthy survivor against a gray-failure peer); when the peer's port
# answers it only DELAYS the verdict briefly so a healed flap reconnects
# instead of diverging (see the flap-defusal block below).
# Every drbdadm/drbdsetup call is bounded: DRBD's netlink can wedge, and an
# unbounded call would hold the handler's lock (and the node's frozen I/O)
# past every other bound here.
LOCAL_ROLE=$(timeout 10 drbdadm role "$RESOURCE" 2>/dev/null | head -1)
PEER_ADDR=$(sed -n 's/^peer_address *= *"\(.*\)".*/\1/p' "$ETC/twinstor.toml" 2>/dev/null | head -1)
if [ -n "${FLAG_PID:-}" ]; then
    FLAG_STATE="pid=$FLAG_PID exe=${FLAG_EXE:-gone} live=$FREEZE"
elif [ -z "$DIRECT_PEER" ] && [ -e "$FS_FREEZE_FLAG" ]; then
    FLAG_STATE="present-without-pid"
elif [ -n "$DIRECT_PEER" ]; then
    FLAG_STATE="arbitrated"
else
    FLAG_STATE="absent"
fi
log "context: role=[${LOCAL_ROLE:-unreadable}] peer_address=[${PEER_ADDR:-none}] yield_marker=[$( [ -f "$YIELD_MARKER" ] && cat "$YIELD_MARKER" 2>/dev/null || echo absent)] freeze_flag=[$FLAG_STATE] drbd_peer_node=[${DRBD_PEER_NODE_ID:-?}]"
DRBD_PORT=$(sed -n 's/^drbd_port *= *\([0-9]*\).*/\1/p' "$ETC/twinstor.toml" 2>/dev/null | head -1)
[ -n "$DRBD_PORT" ] || DRBD_PORT=7789

user_suspended() {
    local tok
    tok=$(timeout 3 drbdadm status "$RESOURCE" 2>/dev/null | head -1 | grep -o 'suspended:[^ ]*' | head -1)
    case ",${tok#suspended:}," in *,user,*) return 0;; esac
    return 1
}
# Arbitrated: a user suspend already in place is left as it is; one taken
# here is first marked in the kernel log (`twinstor-fence-peer hold`), before
# the suspend, so that `reconnect_replayed` judges every handshake since the
# hold began. Every caller goes through here, so none can take a hold
# without its mark.
suspend_io_live() {
    local pid i
    if [ -n "$DIRECT_PEER" ]; then
        user_suspended && return 0
        echo "twinstor-fence-peer hold $RESOURCE $$ $(date +%s%N)" >> "$KMSG" 2>/dev/null
    fi
    # fd 9 (the handler lock) closed for the child: it can outlive this run
    # by up to its timeout, and must not hold the next run off meanwhile.
    timeout 10 drbdadm suspend-io "$RESOURCE" >/dev/null 2>&1 9>&- &
    pid=$!
    for i in $(seq 1 20); do
        sleep 0.5
        user_suspended && return 0
        if ! kill -0 "$pid" 2>/dev/null; then
            wait "$pid"
            local rc=$?
            [ "$rc" = 0 ] && return 0
            user_suspended && return 0
            return "$rc"
        fi
    done
    wait "$pid"
    user_suspended && return 0
    return 124
}
# DRBD's own freeze can be missing. When a connection that came back while a
# run was still deciding drops again, DRBD lifts the fencing suspend
# ("susp-io( fencing -> no ) [after-fencing]"), ignores the pending run's exit
# code and starts the next run with this node's I/O flowing. Seen on a
# fate-shared test pool under 40% packet loss: both nodes served unfrozen, one
# for 16 s, and the loser's acknowledged writes were discarded. Where this
# handler relies on that freeze (arbitrated, fate-shared freeze mode), a
# Primary holding a copy that finds its I/O not suspended while another run
# is deciding, or started within the flap window, freezes it here, before
# waiting or probing.
# A survive verdict of the newest run lifts it (`verdict`); every other exit
# leaves it in place, like DRBD's own freeze (the daemon lifts a leftover
# suspend once the pair is Connected again).
ENTRY_FREEZE="$RUN/fence-entry-freeze"
ENTRY_FROZE=0
mkdir -p "$RUN" 2>/dev/null
# The previous run started within the flap window: it may still be deciding,
# or have exited a moment before this run's check below.
PREV_RUN_AT=$(stat -c %Y "$RUN/fence-peer.newest" 2>/dev/null || echo 0)
RECENT_RUN=0
[ $(( START_EPOCH - PREV_RUN_AT )) -lt "${TWINSTOR_FLAP_WINDOW:-120}" ] && RECENT_RUN=1
echo "$$" > "$RUN/fence-peer.newest" 2>/dev/null
# 0 suspended, 1 not suspended, 2 unreadable.
io_suspended() {
    local out tok
    out=$(timeout 3 drbdadm status "$RESOURCE" 2>/dev/null | head -1)
    [ -n "$out" ] || return 2
    tok=$(echo "$out" | grep -o 'suspended:[^ ]*' | head -1)
    case "${tok#suspended:}" in ""|no) return 1 ;; esac
    return 0
}
# An entry freeze is in force only while a user suspend is: otherwise the
# record is left over from an earlier episode.
[ -f "$ENTRY_FREEZE" ] && ! user_suspended && rm -f "$ENTRY_FREEZE" 2>/dev/null
# A keeper freeze episode is over once the pair is Connected with I/O running
# (the daemon's lift, for one).
if [ -n "$DIRECT_PEER" ] && [ -f "$KEEPER_EPISODE" ] && connected_now; then
    io_suspended
    [ $? = 1 ] && keeper_episode_end
fi
# The arbitrated keeper is the lower host name (the tiebreak below).
read_keeper() {
    MY_NAME=$(hostname)
    PEER_NAME=$(timeout 10 drbdsetup events2 "$RESOURCE" --now 2>/dev/null \
        | grep -o 'conn-name:[^ ]*' | head -1 | cut -d: -f2)
    # No name from DRBD (events2 failed): the configured peer name, the one
    # the daemon's own keeper rule reads, rather than none (which makes this
    # node the keeper, and the peer's run may read it the same way).
    [ -n "$PEER_NAME" ] || PEER_NAME=$(sed -n 's/^peer *= *"\(.*\)".*/\1/p' "$ETC/twinstor.toml" 2>/dev/null | head -1)
    IS_KEEPER=0
    { [ -z "$PEER_NAME" ] || [ "$MY_NAME" \< "$PEER_NAME" ]; } && IS_KEEPER=1
}
# Arbitrated Primary: who the keeper is, read once at the start (an
# unreadable peer name counts as not the keeper). The keeper's episode and
# its standing decision come before any freeze this run would take.
if [ -n "$DIRECT_PEER" ] && [ "$LOCAL_ROLE" = "Primary" ]; then
    read_keeper
    [ -n "$PEER_NAME" ] && [ "$IS_KEEPER" = 1 ] && ARB_KEEPER=1
    keeper_episode_begin
    keeper_sticky_try
fi
other_run_deciding() {
    command -v flock >/dev/null 2>&1 || return 1
    (exec 8>>"$RUN/fence-peer.lock" && ! flock -n 8) 2>/dev/null
}
if { [ "$FREEZE" = 1 ] || [ -n "$DIRECT_PEER" ]; } && [ "$LOCAL_ROLE" = "Primary" ] \
    && ! connected_now && stale_fencing_clear; then
    io_suspended
    case $? in
        1)
            if [ "$(timeout 10 drbdadm dstate "$RESOURCE" 2>/dev/null | head -1 | cut -d/ -f1)" != "Diskless" ]; then
                acked_window "DRBD cleared the freeze of this disconnect"
                user_suspended && { ENTRY_FROZE=1; echo "$$" > "$ENTRY_FREEZE" 2>/dev/null; }
            fi
            ;;
        0)
            # A user suspend held the I/O through DRBD's stale clear, so
            # nothing was acknowledged; but the mark that starts a new data
            # generation before the next write went with it. Every lift while
            # disconnected starts that generation first (`fresh_generation_guard`).
            user_suspended && log "DRBD cleared the fencing freeze of this disconnect while a user suspend held the I/O: nothing was acknowledged, but its pending new data generation was cleared too; a lift while disconnected starts one first"
            ;;
    esac
fi
if { [ "$FREEZE" = 1 ] || [ -n "$DIRECT_PEER" ]; } && [ "$LOCAL_ROLE" = "Primary" ] \
    && { [ "$RECENT_RUN" = 1 ] || other_run_deciding; }; then
    io_suspended
    if [ $? = 1 ] && [ "$(timeout 10 drbdadm dstate "$RESOURCE" 2>/dev/null | head -1 | cut -d/ -f1)" != "Diskless" ]; then
        if suspend_io_live; then
            ENTRY_FROZE=1
            echo "$$" > "$ENTRY_FREEZE" 2>/dev/null
            log "this node's I/O was not frozen at this disconnect (DRBD lifted its fencing suspend while another run was deciding): frozen now, before deciding"
        else
            log "WARNING: this node's I/O was not frozen at this disconnect and suspend-io failed: it keeps flowing while this run decides"
        fi
    fi
fi

# Arbitrated mode, the host that is not the keeper: from the start of every
# run its I/O is held by a user suspend of its own, whatever DRBD's fencing
# suspend says, and recorded as an entry freeze. Only an explicit lift
# releases it: a survive verdict while disconnected (this copy is the one that
# continues), a lift while Connected again after a reconnect that replayed the
# held writes (`reconnect_replayed`), or the daemon's lift behind a cut of
# this host's portal. DRBD's fencing suspend alone does not hold the writes
# that far: when the pair reconnected after the keeper took over, with no
# dirty bits on the keeper (so DRBD did not refuse the handshake), this copy
# became the sync target and DRBD completed a write held here with success
# from the local result as soon as nothing suspended the resource, though the
# keeper never had it. A peer name that cannot be read counts as not the
# keeper here: holding is the safe side.
if [ -n "$DIRECT_PEER" ] && [ "$LOCAL_ROLE" = "Primary" ] && ! user_suspended \
    && [ "$(timeout 10 drbdadm dstate "$RESOURCE" 2>/dev/null | head -1 | cut -d/ -f1)" != "Diskless" ]; then
    if [ -z "$PEER_NAME" ] || [ "$IS_KEEPER" = 0 ]; then
        if suspend_io_live; then
            ENTRY_FROZE=2
            echo "$$" > "$ENTRY_FREEZE" 2>/dev/null
            log "arbitrated, not the keeper ($MY_NAME vs ${PEER_NAME:-unreadable}): I/O held by a user suspend from the start of this run; only an explicit lift releases the held writes"
        else
            log "WARNING: arbitrated, not the keeper ($MY_NAME vs ${PEER_NAME:-unreadable}): suspend-io failed at the start of this run; only DRBD's fencing suspend holds the I/O"
        fi
    fi
fi

# No run lifts a freeze while it is still deciding: a lift by a run that is
# queued on the lock, or that already decided and lingers, read the link as
# Connected and then resumed the I/O of a disconnect that came after its read
# (a test pair served disconnected on both hosts and forked that way). Only the
# deciding run lifts, once, at its verdict (`settled_lift`); DRBD lifts its own
# fencing suspend when the connection comes back, and the daemon lifts a user
# suspend left on a pair Connected for 5 s.

# Fate-shared mode (no direct link): this node's copy keeps taking writes
# while this handler decides (resource-only fencing), so from here on it may
# hold acknowledged writes the peer's copy lacks. Its guests must never reach
# the peer's copy through the peer's iSCSI portal: once the local path stalls
# (a yield freezes the local I/O) multipath fails over to it the moment the
# link returns, and writes made after these would land on the peer's copy
# without them, which corrupts whichever copy wins (seen in testing:
# ext4 metadata from two points in time). Fence that path now: a firewall
# rule rejects this node's traffic to the peer's portal, so the iSCSI
# session cannot recover when the link returns, and its disks are set
# offline so multipath fails the path at once. The daemon removes the rule
# once the pair is Connected (or this node is Secondary): the SAME session
# then recovers and multipath reinstates the same path, with no new login
# and no map reload. Arbitrated mode freezes I/O at the disconnect, so a
# failover there carries no such gap.
# Not on a Diskless node (its local disk failed): it holds no copy, its
# guests' writes can only land on the peer's, and the peer's portal is the one
# path they have left once this node's target stops.
PORTAL_PORT=$(sed -n 's/^portal_port *= *\([0-9]*\).*/\1/p' "$ETC/twinstor.toml" 2>/dev/null | head -1)
[ -n "$PORTAL_PORT" ] || PORTAL_PORT=3260
LOCAL_DISK=$(timeout 10 drbdadm dstate "$RESOURCE" 2>/dev/null | head -1 | cut -d/ -f1)
if [ -z "$DIRECT_PEER" ] && [ "$LOCAL_ROLE" = "Primary" ] && [ "$LOCAL_DISK" = "Diskless" ]; then
    log "fate-shared: this node is Diskless (its local disk failed): no copy here to diverge, the peer's iSCSI portal stays its guests' path (no fence)"
elif [ -z "$DIRECT_PEER" ] && [ "$LOCAL_ROLE" = "Primary" ] && [ -n "$PEER_ADDR" ]; then
    FENCE_RULE="-d $PEER_ADDR/32 -p tcp -m tcp --dport $PORTAL_PORT -m comment --comment twinstor-peer-portal-fence -j REJECT --reject-with tcp-reset"
    if timeout 5 iptables -w 3 -C OUTPUT $FENCE_RULE 2>/dev/null; then
        RULE_STATE="present"
    elif timeout 5 iptables -w 3 -I OUTPUT 1 $FENCE_RULE 2>/dev/null; then
        RULE_STATE="inserted"
    else
        RULE_STATE="INSERT-FAILED rc=$?"
    fi
    PEER_DISKS=$(timeout 5 iscsiadm -m session -P 3 2>/dev/null | awk -v p="$PEER_ADDR:$PORTAL_PORT" '
        /Current Portal:/ { cur = ($3 ~ "^" p) }
        cur && /Attached scsi disk/ { print $4 }')
    OFFLINE_FAILED=""
    for d in $PEER_DISKS; do
        echo offline > "/sys/block/$d/device/state" 2>/dev/null || OFFLINE_FAILED="$OFFLINE_FAILED $d"
    done
    log "fate-shared: path through the peer's iSCSI portal $PEER_ADDR:$PORTAL_PORT fenced (firewall rule: $RULE_STATE; disks offline: ${PEER_DISKS:-none}; offline failed:${OFFLINE_FAILED:- none}); this copy may now diverge from the peer's"
    # The daemon lifts the fence (and removes this) once this node may use
    # the peer's copy again: Secondary, or Connected.
    mkdir -p "$RUN" 2>/dev/null; : > "$RUN/peer-portal-fenced"
elif [ -z "$DIRECT_PEER" ] && [ "$LOCAL_ROLE" = "Primary" ]; then
    log "fate-shared: peer-portal fence NOT applied: no peer_address in $ETC/twinstor.toml"
fi

# Yield: freeze this node's I/O explicitly (also correct under resource-only)
# and record the yield for the daemon. Both results are checked: a yield whose
# suspend failed does NOT freeze the I/O, which the log must say.
# The live state decides, not the exit code: from inside this handler the
# command applies the suspend within seconds but may not return before its
# timeout (and a second call then fails on the suspend already in place), so
# the yield was logged as failed and recorded ~10 s late.
# A yield is bound to the disconnect this run decides: when the link came
# back and dropped again since this run began, the run for the newer
# disconnect decides, and a yield written here would be adopted by it (and by
# the daemon) as that disconnect's, with evidence gathered before it (a test
# pair discarded the copy holding acknowledged writes on such a yield). So no
# yield then: stay frozen, exit 1, no marker, as for a stale survive verdict.
# An unreadable log reads as no newer disconnect (the yield freezes, which is
# the safe side; the daemon re-checks from the marks below).
superseded_yield() {
    [ "$LOCAL_ROLE" = "Primary" ] || return 1
    dropped_since "$RUN_MARK" || return 1
    log "the connection came back and dropped again while this run decided: its yield would decide a disconnect that is no longer the current one -> stay frozen, no yield marker (exit 1); the run for the newer disconnect decides"
    verdict superseded_yield 1
}
suspend_and_mark() {
    superseded_yield
    suspend_io_live
    SUSP_RC=$?
    if [ "$SUSP_RC" != 0 ]; then
        sleep 1
        suspend_io_live
        SUSP_RC=$?
    fi
    mkdir -p "$RUN" 2>/dev/null
    # The run and its start go with the yield, and the kernel log gets a mark
    # beside the run's start mark: the daemon sets aside a yield whose run
    # started before a keep it recorded for the same fork, or whose start and
    # yield marks have a loss of the link between them.
    echo "twinstor-fence-peer yield $RESOURCE $$ $(date +%s%N)" >> "$KMSG" 2>/dev/null
    { date '+%Y-%m-%d %H:%M:%S'; echo "run=$$"; echo "start=$START_EPOCH"; } > "$YIELD_MARKER" 2>/dev/null
    [ "$FREEZE" = 1 ] && touch -d "@$START_EPOCH" "$YIELD_MARKER" 2>/dev/null
    [ "$SUSP_RC" = 0 ] || log "WARNING: drbdadm suspend-io failed (rc=$SUSP_RC, retried once): this yield's own suspend did not take (under resource-only the I/O keeps flowing; under resource-and-stonith only the fencing suspend holds it)"
    [ -f "$YIELD_MARKER" ] || log "WARNING: the yield marker could not be written ($YIELD_MARKER): the daemon cannot see this yield"
}

peer_drbd_listening() {
    for p in $PEER_ADDR $DIRECT_PEER; do
        if timeout 2 bash -c "exec 3<>/dev/tcp/$p/$DRBD_PORT" 2>/dev/null; then
            return 0
        fi
    done
    return 1
}

# The alternate path may be up before its DRBD listener. An answering
# storage portal also warrants waiting for the reconnect. Only the
# arbitrated keeper needs this extra probe (its peer already retries).
keeper_sees_portal() {
    [ -n "$DIRECT_PEER" ] && [ "$IS_KEEPER" = 1 ] && [ -n "$PEER_ADDR" ] || return 1
    timeout 1 bash -c "exec 3<>/dev/tcp/$PEER_ADDR/3260" 2>/dev/null
}

# In arbitrated mode the keeper must give the live fallback a chance
# to replay writes. The default connect-int is ten seconds. Keep the
# window within 25..45 s: an unreadable or shorter interval must not
# make us declare a live peer outdated earlier. A longer interval than
# the budget allows is visible in the log. This is a timing mitigation.
keeper_grace() {
    local interval
    interval=$(timeout 2 drbdsetup show "$RESOURCE" --show-defaults 2>/dev/null |
        awk '$1 == "connect-int" {sub(/;$/, "", $2); print $2; exit}')
    case "$interval" in
        ""|0*|*[!0-9]*|??????*) interval=10 ;;
    esac
    GRACE=$((2 * interval + 5))
    if [ "$GRACE" -lt 25 ]; then GRACE=25; fi
    if [ "$GRACE" -gt 45 ]; then GRACE=45; fi
    log "arbitrated keeper: waiting up to ${GRACE}s for replication (connect-int ${interval}s)"
}

# One verdict at a time. DRBD can start a second fence-peer for the resource
# while the first is still deciding: a direct-link loss reconnects over the
# switched path, the handshake is refused (this Primary would have to become
# the sync target), the connection closes again and the handler runs again.
# The second run then finds the peer's listener closed (the peer went
# StandAlone too), reaches the gateway and resumes I/O with exit 4 while the
# first run is about to yield: both nodes write, a true fork (seen on the
# an arbitrated test pool with a 60 s direct-link drop). So runs queue on a lock,
# and a run that finds a yield still in force keeps it instead of deciding
# again (below). The kernel drops a flock when its holder exits or dies, so a
# crashed run leaves no stale lock, and the lock file lives under /run. The
# wait is bounded: a run that cannot get the lock in time stays frozen
# without outdating anyone (exit 1, no yield marker), never a second writer.
# The bound covers a normal run (yield path ~50 s with the lossy-link
# windows, plus up to 6 s per ping target, each drbdadm call bounded at
# 10 s); a run delayed past it by wedged DRBD calls makes a waiting run
# freeze, which is the safe side.
LOCK_WAIT="${TWINSTOR_FENCE_LOCK_WAIT:-90}"
mkdir -p "$RUN" 2>/dev/null
if command -v flock >/dev/null 2>&1 && exec 9>>"$RUN/fence-peer.lock"; then
    if ! flock -n 9; then
        log "another fence-peer run is still deciding; waiting for it (up to ${LOCK_WAIT}s)"
        if ! flock -w "$LOCK_WAIT" 9; then
            log "the other fence-peer run still holds the lock after ${LOCK_WAIT}s -> stay frozen, outdate nobody (exit 1, no yield marker)"
            verdict lock_timeout 1
        fi
    fi
else
    log "fence-peer lock unavailable ($RUN/fence-peer.lock); deciding unserialized"
fi
# A keeper run that waited for the lock while another run decided: the
# decision stands for it too.
[ "$ARB_KEEPER" = 1 ] && keeper_sticky_try

# An arbitrated mutual-freeze keep (the daemon's decision: both nodes froze
# with guests, the link cannot settle, and this node, the keeper, takes the
# split) stands for the rest of the episode, before any yield rule: a run
# that waited on the lock while the daemon resumed must not freeze this node
# again (its guests would fail over to the peer's portal). The intent holds
# the generation both copies shared at the decision; it counts only while that
# is still this node's current or bitmap generation, so one left by an earlier
# episode never matches once the pair resynced. The daemon removes it at every
# episode end (tmpfs: gone at reboot).
ARB_KEEP="${TWINSTOR_ARB_KEEP_MARKER:-$RUN/arb-mutual-keep}"
keep_bound_here() {
    gen_bound_here "$ARB_KEEP"
}
if [ -n "$DIRECT_PEER" ] && [ -f "$ARB_KEEP" ] && [ "$LOCAL_ROLE" = "Primary" ] && keep_bound_here; then
    log "arbitrated mutual-freeze keep in force ($(head -1 "$ARB_KEEP" 2>/dev/null)): this node takes the split -> keep serving (exit 4)"
    verdict keep_win 4
fi

# A yield of this episode is in force when its marker exists AND the I/O
# suspend it set is still in place (the daemon only ever lifts that suspend
# once replication is healthy again, and never sets one itself). A later run
# must keep it: the yielding node served nobody, its peer is the one serving,
# and a fresh decision taken now cannot see that peer (it may be StandAlone
# with its listener closed) and would resume this node's I/O beside it. The
# daemon owns every exit from a yield. Not on a promote-time run (Secondary),
# which keeps its own guard below. Fails closed: with a marker present, an
# unreadable role or I/O state keeps the yield.
io_suspend_state() {
    local out tok
    out=$(timeout 10 drbdadm status "$RESOURCE" 2>/dev/null | head -1)
    if [ -z "$out" ]; then
        echo unknown
        return
    fi
    tok=$(echo "$out" | grep -o 'suspended:[^ ]*' | head -1)
    case ",${tok#suspended:}," in
        *,user,*) echo user ;;
        *) echo none ;;
    esac
}
# A run that froze this node itself at entry found no suspend in place, so any
# marker is from an earlier episode.
if [ -f "$YIELD_MARKER" ] && [ "$LOCAL_ROLE" != "Secondary" ] && [ "$ENTRY_FROZE" = 1 ]; then
    log "a yield marker is present ($(cat "$YIELD_MARKER" 2>/dev/null)) but this node's I/O was not suspended when this run began -> stale, deciding afresh"
elif [ -f "$YIELD_MARKER" ] && [ "$LOCAL_ROLE" != "Secondary" ] && [ "$ENTRY_FROZE" = 2 ]; then
    # The arbitrated hold above is this run's own suspend: none was in place.
    log "a yield marker is present ($(cat "$YIELD_MARKER" 2>/dev/null)) but this node's I/O was not suspended:user when this run began -> stale, deciding afresh"
elif [ -f "$YIELD_MARKER" ] && [ "$LOCAL_ROLE" != "Secondary" ]; then
    case "$(io_suspend_state)" in
        user)
            log "a yield of this episode is still in force (marker present, I/O suspended:user) -> keep it: stay frozen (exit 1)"
            verdict keep_yield 1
            ;;
        unknown)
            log "a yield marker is present and this node's I/O state cannot be read -> keep the yield (fail closed): stay frozen (exit 1)"
            verdict keep_yield_io_unreadable 1
            ;;
    esac
    if [ -z "$LOCAL_ROLE" ]; then
        log "a yield marker is present and this node's role cannot be read -> keep the yield (fail closed): stay frozen (exit 1)"
        verdict keep_yield_role_unreadable 1
    fi
    log "a yield marker is present ($(cat "$YIELD_MARKER" 2>/dev/null)) but this node's I/O is not suspended:user -> stale, deciding afresh"
fi


# Administrative-bounce guard. A deliberate replication bounce (the
# daemon's stuck-WFBitMap auto-clear, or a runbook maintenance bounce)
# advertises a trailing "B" token on the bouncing node's beacon line
# (port 7900). Fencing must stand down for it: outdating the bouncing peer
# turns a seconds-long administrative reconnect into a fencing incident
# (lab-proven: an unannounced admin disconnect under armed fencing
# made BOTH sides fence and manufactured a zero-data split-brain). Exit 1
# WITHOUT the yield marker: an indeterminate verdict, no outdate;
# resource-and-stonith briefly holds I/O until the reconnect lands
# (~seconds), resource-only continues untouched. An old peer daemon that
# serves no flag simply never matches — today's behavior.
BEACON_PORT=7900
RES_SHORT="${RESOURCE#twinstor-}"
peer_bounce_flagged() {
    # timeout 1, not 3: the only peer that can serve a B flag is a LIVE daemon
    # on a LAN (answers in microseconds); a dead host's blackholed SYN must not
    # add seconds of frozen I/O to every REAL fence. A successfully parsed
    # identity line WITHOUT the flag is authoritative (both addresses serve
    # the same beacon), so stop probing on the first parsed line either way.
    for p in $DIRECT_PEER $PEER_ADDR; do
        line=$(timeout 1 bash -c "exec 3<>/dev/tcp/$p/$BEACON_PORT && head -c 192 <&3" 2>/dev/null)
        case "$line" in
            *" twinstor1 "*" $RES_SHORT "*" B"*) return 0 ;;
            *" twinstor1 "*" $RES_SHORT "*)      return 1 ;;
        esac
    done
    return 1
}

# Freeze mode: a peer whose daemon answers (its beacon) while its DRBD port is
# closed is alive, not gone: after a cut that ended within moments both copies
# can sit StandAlone (an aborted handshake), and its daemon reconnects within
# a pass or two. Surviving on that closed port while the peer's run does the
# same would make two writers. Wait for its listener instead; a dead or
# stopping peer (its beacon silent) costs at most the one-second probe.
freeze_peer_reconnecting() {
    [ "$FREEZE" = 1 ] && [ -n "$PEER_ADDR" ] || return 1
    timeout 1 bash -c "exec 3<>/dev/tcp/$PEER_ADDR/$BEACON_PORT" 2>/dev/null || return 1
    log "freeze mode: the peer's daemon answers but its DRBD port is closed; waiting up to 6s for it to listen"
    for _ in 1 2 3 4 5 6; do
        sleep 1
        peer_drbd_listening && return 0
    done
    return 1
}

# Lossy links. Under heavy packet loss (not a clean cut) DRBD drops and
# re-forms the connection again and again, and one probe of the peer proves
# nothing: both nodes' runs lost their single probe, read the peer as gone and
# survived on a gateway that still answered a retried echo, and the copies
# forked (20 to 40% loss on both hosts, both topologies, test pools). The
# keeper (the lower name, the tiebreak below) still decides on one probe, as
# before. On arbitrated, where the I/O is frozen while this decides, the
# other node reads the peer as gone only after the peer stayed silent for a
# short window; an answer sends it into the tiebreak, where it yields only to
# a peer that demonstrably still serves. Silent means the peer's DRBD port
# and its iSCSI portal: after a lossy disconnect the keeper's DRBD can take
# half a minute to tear the old connection down and listen again while it
# already serves (a test pool forked on that). A peer whose target is down
# serves nobody and still reads as gone. A dead keeper costs the survivor
# this window. In fate-shared freeze mode, which has no keeper, both nodes
# probe (a shorter window, on the DRBD port). Without it, under 40% packet loss
# both nodes missed the peer within one probe, both survived on their
# gateway and the lineage discarded one side's acknowledged writes. With it
# both may yield frozen under sustained loss; the daemons then settle where
# the guests ran, and if both reach the freeze budget both step down and the
# pair recovers by itself within minutes, with no acknowledged write lost.
# Under resource-only fencing this node's copy takes writes while it decides,
# so nothing waits there.
# The keeper is read where the decision needs it (`read_keeper`, above; a
# promote-time or isolated run never does).
FROZEN_IO=0
{ [ -n "$DIRECT_PEER" ] || [ "$FREEZE" = 1 ]; } && FROZEN_IO=1
PEER_SILENT_SECS="${TWINSTOR_PEER_SILENT_SECS:-10}"
[ "$FREEZE" = 1 ] && PEER_SILENT_SECS="${TWINSTOR_PEER_SILENT_SECS:-6}"
# Freeze mode probes the DRBD port alone (the portal is the path this handler
# just fenced; a live peer daemon whose DRBD port stays closed has its own
# wait below), twice at once: two independent chances per round on a lossy
# link.
PROBE_PORTS="$DRBD_PORT $PORTAL_PORT"
[ "$FREEZE" = 1 ] && PROBE_PORTS="$DRBD_PORT $DRBD_PORT"
# One round of the window: the peer's DRBD port and iSCSI portal (in freeze
# mode the DRBD port twice) on every address, all at once with 1 s
# each, so a dead peer costs one second a round (one probe after another at
# 2 s each made a 10 s window last 17 s, the survivor's I/O frozen all along)
# and a lossy link gets several chances. Prints which ports answered.
peer_probe_round() {
    local p port pids=""
    for p in $PEER_ADDR $DIRECT_PEER; do
        for port in $PROBE_PORTS; do
            ( timeout 1 bash -c "exec 3<>/dev/tcp/$p/$port" 2>/dev/null && echo "$port" ) &
            pids="$pids $!"
        done
    done
    # Wait for these probes by pid: a bare wait in this command substitution
    # also waits for the parent's background jobs, which some bash 5.3
    # releases turn into an endless "not a child of this shell" loop.
    wait $pids
}
peer_listening_within_window() {
    local end answered
    end=$(( $(date +%s) + PEER_SILENT_SECS ))
    log "the peer's DRBD port did not answer one probe; I/O frozen$([ "$FREEZE" = 1 ] && echo ' (freeze mode)' || echo ', not the keeper'): probing it on ports ${PROBE_PORTS} for up to ${PEER_SILENT_SECS}s before reading the peer as gone (a lossy link drops single probes)"
    while [ "$(date +%s)" -lt "$end" ]; do
        answered=$(peer_probe_round)
        case " $(echo $answered) " in
            *" $DRBD_PORT "*)
                log "the peer's DRBD port answered within the window: the peer is alive -> tiebreak"
                return 0
                ;;
            *" $PORTAL_PORT "*)
                log "the peer's iSCSI portal answered within the window: the peer serves -> tiebreak"
                return 0
                ;;
        esac
        sleep 0.2
    done
    log "the peer stayed silent for ${PEER_SILENT_SECS}s (its DRBD port$([ "$FREEZE" = 1 ] || echo ' and portal') never answered): reading the peer as gone"
    return 1
}

if peer_bounce_flagged; then
    # An administrative bounce reconnects without a resync and neither host
    # takes over meanwhile: the hold this run took at its start is released
    # here (DRBD's fencing suspend holds the writes until the reconnect
    # replays them), so a bounce does not wait for the daemon's lift.
    [ "$ENTRY_FROZE" = 2 ] && entry_freeze_release
    [ "$ARB_KEEPER" = 1 ] && keeper_episode_end
    log "peer advertises an administrative bounce (beacon B flag) -> standing down: exit 1, no outdate, no yield marker"
    verdict bounce_standdown 1
fi

if [ "$LOCAL_ROLE" = "Secondary" ] && peer_drbd_listening; then
    log "promote-time: peer DRBD listening on a replication address -> refusing to outdate it, let DRBD connect (exit 1)"
    verdict promote_refuse_entry 1
fi

EARLIER_DOWN=""
# Can I still serve clients? Loss-tolerant probe (3 packets) so a single
# dropped packet never triggers a needless self-fence; with
# resource-and-stonith there is no divergence to race while we check.
for target in $TARGETS; do
    # One echo answers in milliseconds when the gateway is up (every second
    # spent here is a second of frozen I/O under resource-and-stonith); two
    # more only if the first is lost.
    FIRST_OK=1
    # With the I/O frozen anyway, a few more before reading the gateway as
    # down: a keeper on a lossy link that yields here leaves both nodes
    # frozen (its peer yields to it in the tiebreak below).
    if probe_target "-c 1 -W 1" "$target" || { FIRST_OK=0; probe_target "-c 2 -W 1" "$target"; } \
        || { [ "$FROZEN_IO" = 1 ] && probe_target "-c 4 -i 0.5 -W 1" "$target"; }; then
        # Of the probes and the gateway, name the one that answered.
        target=$ANSWERED
        # An earlier target that did not answer and answers now: the network
        # came back during this run, as when the first echo here was lost.
        if [ "$FREEZE" = 1 ] && [ "$FIRST_OK" = 1 ] && [ -n "$EARLIER_DOWN" ]; then
            for t in $EARLIER_DOWN; do
                probe_target "-c 1 -W 1" "$t" && { FIRST_OK=0; break; }
            done
        fi
        # The network can return DURING the probes above (a replug landing
        # mid-attempt): re-ask the promote-time question at the decision
        # instant, not just at handler entry. A live peer's listener always
        # answers here; only a genuinely dead storage stack lets a Secondary
        # promote alone.
        if [ "$LOCAL_ROLE" = "Secondary" ] && peer_drbd_listening; then
            log "promote-time: $target reachable but peer DRBD is ALSO listening -> refusing to outdate it, let DRBD connect (exit 1)"
            verdict promote_refuse_decision 1
        fi
        # Freeze mode: the gateway answered only after the first probe was
        # lost, so this node's own network has just come back and it is the
        # side that was cut off. Surviving here, after the peer's own run
        # survived on its gateway, made two writers; the lineage then rolled
        # back the side with fewer guests (a 5 s cut, test pool). Yield
        # frozen instead: where the guests ran decides, and nothing
        # acknowledged here can be lost. A healthy node that merely lost one
        # echo yields for nothing worse than that decision.
        # Only on a live peer daemon (its beacon answers): a dead or still cut
        # off peer cannot decide, and yielding to it would leave no one
        # serving.
        if [ "$FREEZE" = 1 ] && [ "$FIRST_OK" = 0 ] && [ "$LOCAL_ROLE" != "Secondary" ] \
            && timeout 2 bash -c "exec 3<>/dev/tcp/$PEER_ADDR/7900" 2>/dev/null; then
            log "freeze mode: $target answered only after the first probe was lost (this node's network just came back) -> yield frozen"
            BRIEFLY_CUT=1
            break
        fi
        # Serve-time flap defusal. A sub-probe-window carrier flap kills the
        # DRBD TCP instantly, but by the time this handler runs the link is
        # often already back: both sides then reach their gateway, both
        # return exit 4, both bump their data generation at the next write,
        # and a guaranteed (if bounded) split-brain plus a VM-restart round
        # follows on EVERY such flap. The VERDICT stays exit 4 either way
        # (a gray peer, listening but unable to reconnect, must never freeze
        # a healthy survivor); but when the peer's DRBD port answers, the
        # partition has likely healed under us, so give DRBD a few seconds
        # to reconnect FIRST. If it does, the blocked writes resume through
        # replication with no solo-write generation bump on either side:
        # nothing diverges, nothing is discarded, no VMs restart. The
        # true-partition path (peer not listening) is unchanged and instant.
        [ "$LOCAL_ROLE" != "Secondary" ] && read_keeper
        if [ "$LOCAL_ROLE" != "Secondary" ] && { peer_drbd_listening || keeper_sees_portal || freeze_peer_reconnecting \
            || { [ "$FROZEN_IO" = 1 ] && { [ "$IS_KEEPER" = 0 ] || [ "$FREEZE" = 1 ]; } && peer_listening_within_window; }; }; then
            # A four-second keeper decision beats DRBD's default ten-second
            # retry. Outdating the other Primary turns its pending write
            # replay into a resync that can acknowledge then overwrite it.
            # Allow two retry intervals on a live arbitrated pair. Stop at
            # the first reconnect. Keep the wait bounded even on slow calls.
            GRACE=4
            [ -n "$DIRECT_PEER" ] && [ "$IS_KEEPER" = 1 ] && keeper_grace
            DEADLINE=$((SECONDS + GRACE))
            while [ "$SECONDS" -lt "$DEADLINE" ]; do
                sleep 1
                CSTATE=$(timeout 5 drbdadm cstate "$RESOURCE" 2>/dev/null | head -1)
                case "$CSTATE" in
                    Connected|Sync*)
                        log "flap defused: peer reconnected during the fence ($CSTATE) -> exit 4 (writes resume replicated, no divergence)"
                        verdict flap_defused 4
                        ;;
                esac
            done
            # No reconnect within the grace period. Both sides exiting 4 here is the
            # both-survive race: two writers, guaranteed split-brain on
            # every direct-link loss (latent since the first cable-active
            # release; confirmed in testing). Deterministic tiebreak
            # instead: the lexicographically LOWER hostname keeps serving
            # (same keeper convention as the failback dance); the higher
            # one yields IF AND ONLY IF consumers demonstrably still have
            # the keeper's storage (its iSCSI portal answers) — a gray
            # keeper (listening but unable to serve) must never freeze a
            # healthy survivor, so on a dead portal we keep the old
            # both-survive behavior and let the resolver clean up.
            # Fate-shared freeze mode (the daemon keeps $FS_FREEZE_FLAG while
            # it runs the pair in it): no hostname keeper. A cut shorter than
            # this handler ends with the link back here, after the peer's own
            # run already survived on its gateway; the keeper surviving too
            # made two writers and the lineage rolled back the side with fewer
            # guests (15 s of acknowledged writes, test pool). Yielding frozen
            # (on a live peer portal, below) hands the decision to where the
            # guests ran, and nothing acknowledged here can be lost.
            if [ "$FREEZE" = 0 ] && [ "$IS_KEEPER" = 1 ]; then
                log "peer listening, not reconnected after ${GRACE}s; tiebreak KEEPER ($MY_NAME < ${PEER_NAME:-unknown}) -> exit 4 (survive, serve clients)"
                verdict keeper 4
            fi
            # Yield candidate: consumers must have the keeper's portal. In
            # freeze mode the peer's daemon must answer instead (its beacon,
            # 7900): the give-way that ends this yield is its decision, and
            # on a fate-shared pool the portal is the very path this handler
            # just fenced, so it never answers here (a 5 s cut, test pool).
            PROBE_PORT=3260
            [ "$FREEZE" = 1 ] && PROBE_PORT=7900
            PORTAL_OK=0
            PROBE_ADDRS=$(timeout 10 drbdsetup events2 "$RESOURCE" --now 2>/dev/null \
                | grep -o 'peer:ipv4:[0-9.]*' | cut -d: -f3 | sort -u)
            # No address from DRBD (events2 failed): the configured peer address,
            # rather than reading "answers nowhere" and surviving beside it.
            [ -n "$PROBE_ADDRS" ] || PROBE_ADDRS="$PEER_ADDR"
            # One pass when this copy takes writes meanwhile (resource-only);
            # with the I/O frozen, retried over the window, so a lossy link
            # does not read a live peer as gray and make a second writer.
            PROBE_SECS=0
            [ "$FROZEN_IO" = 1 ] && PROBE_SECS=$PEER_SILENT_SECS
            PROBE_END=$(( $(date +%s) + PROBE_SECS ))
            while :; do
                for addr in $PROBE_ADDRS; do
                    if timeout 2 bash -c "exec 3<>/dev/tcp/$addr/$PROBE_PORT" 2>/dev/null; then
                        exec 3<&- 3>&- 2>/dev/null
                        PORTAL_OK=1; break
                    fi
                done
                [ "$PORTAL_OK" = 1 ] || [ "$(date +%s)" -ge "$PROBE_END" ] && break
                sleep 0.5
            done
            if [ "$PORTAL_OK" = 0 ]; then
                log "tiebreak yield candidate but the peer answers NOWHERE on port $PROBE_PORT (probed for ${PROBE_SECS}s: ${PROBE_ADDRS:-none}; gray peer) -> exit 4 (survive; legacy behavior)"
                verdict gray_peer_survive 4
            fi
            # Reconnect can land while both handlers are waiting.
            # The keeper can still be frozen when this side yields.
            for _ in 1 2 3 4 5 6 7 8 9 10 11 12; do
                sleep 1
                CSTATE=$(timeout 5 drbdadm cstate "$RESOURCE" 2>/dev/null | head -1)
                case "$CSTATE" in
                    Connected|Sync*)
                        log "tiebreak: reconnected while yielding ($CSTATE) -> exit 4 ($(served_text))"
                        verdict tiebreak_reconnected 4
                        ;;
                esac
            done
            # Keeper serves, consumers have its portal, we never wrote:
            # yield frozen. The daemon owns every exit from here (leftover
            # -suspend resume on reconnect; stuck-suspended-Primary demote
            # if the freeze persists).
            suspend_and_mark
            log "tiebreak YIELD ($MY_NAME vs $PEER_NAME$([ "$FREEZE" = 1 ] && echo ', freeze mode'), peer portal alive): staying frozen, $(served_text) (exit 1, yield recorded)"
            verdict tiebreak_yield 1
        fi
        # An earlier yield marker is deliberately NOT removed here. The
        # marker means "this node froze and served nobody during the current
        # episode", and that stays true even if the network returns before
        # the split-brain gets resolved: the reconnect itself re-runs this
        # handler, and removing the marker on the exit-4 path would erase
        # the evidence seconds before the resolver reads it. Staleness is
        # guarded by the daemon instead: the marker only ever acts while the
        # yield's I/O suspend is still in place, and it is cleared once the
        # node is healthy again (or by reboot; it lives under /run).
        if [ "$LOCAL_ROLE" = "Secondary" ]; then
            log "$target reachable -> exit 4 (promote-time: the unreachable peer is marked outdated, this node may promote)"
            verdict promote_outdate 4
        fi
        log "$target reachable -> exit 4 (survive, serve clients)"
        verdict survive 4
    fi
    log "${target//+/, } unreachable"
    EARLIER_DOWN="$EARLIER_DOWN $target"
done

# No target reachable: I cannot serve clients, so I must yield. Keep I/O
# suspended explicitly too, so this is also correct under `resource-only`.
# Record the yield where the daemon can read it: a node frozen since its own
# yield served nobody, so if a split-brain must later be resolved, this node
# is the loser regardless of what its (possibly stale) pool role claims. The
# marker lives under /run, so a reboot (which makes the node a clean rejoiner
# again) clears it automatically.
# Not on a promote-time run (Secondary): this node is not serving, so there is
# no yield to record; the promote is refused instead. A yield recorded here
# relatched a node that had just taken a split-brain win, and both nodes held.
if [ "$LOCAL_ROLE" = "Secondary" ]; then
    log "promote-time: no target reachable -> refusing to outdate the peer, the promote fails (exit 1, no yield recorded)"
    verdict promote_refuse_isolated 1
fi
suspend_and_mark
if [ "$BRIEFLY_CUT" = 1 ]; then
    log "freeze mode: cut off until moments ago -> stay frozen, $(served_text) (exit 1, yield recorded)"
    verdict briefly_cut_yield 1
elif [ -n "$DIRECT_PEER" ] && ping -c 2 -W 1 "$DIRECT_PEER" >/dev/null 2>&1; then
    log "gateway unreachable, peer ALIVE on direct link ($DIRECT_PEER) -> yield to peer, stay frozen (exit 1, yield recorded)"
    verdict yield_to_peer 1
elif [ -z "$TARGETS" ]; then
    log "no gateway and no ping-target configured: nothing proves this node can serve -> stay frozen (exit 1, yield recorded)"
    verdict isolated_yield 1
elif [ -z "$DIRECT_PEER" ]; then
    log "gateway unreachable (fate-shared: the peer shares that network, not probed) -> isolated, stay frozen, $(served_text) (exit 1, yield recorded)"
    verdict isolated_yield 1
else
    log "gateway unreachable, peer not reachable -> isolated, stay frozen (exit 1, yield recorded)"
    verdict isolated_yield 1
fi
