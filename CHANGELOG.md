# Changelog

All notable changes to TwinStor are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

TwinStor is in the 0.x tech-preview series: treat every release as
potentially behaviour-changing and read the notes before upgrading a live
pool.

## [0.7.8] - 2026-12-26

In arbitrated mode, a job running in the control domain on a disk of the
SR no longer holds the losing host's step-down in a split for as long as it
runs: the job continues on the kept copy. A host that yielded with blocks of
its own out of sync no longer stays frozen when its copy is merely behind
the peer's. `twinstor discard-and-resync` checks for open
disks before it changes anything, and its messages no longer suggest a
cancel that does not exist. A logged-in iSCSI session left without its disk
after a step-down is rescanned, so the host gets its second path back by
itself.
`twinstor doctor` and `twinstor status` show an HA timeout below the mode's
value.

`twinstor setup` now decides the mode on one fact, a direct cable between
the two hosts, and refuses fate-shared mode on a network or with a ping
target that can fail apart from the gateway's network. It also refuses to
go on when nothing on the client network answers ping from the host,
unless told to, and addresses on the gateway's network, the client probes,
can be pinged beside a gateway that drops ping.

The DRBD configuration version is unchanged (8). The fence-peer handler
changes, and is replaced on each host when its daemon restarts.

### Setup
- **The wizard asks how the hosts are wired before it asks for a network.**
  On a pool with one switch and a cable between the two hosts, the first
  question used to ask for the network that carries replication, and the
  natural answer was the cable. In arbitrated mode that answer is used for
  the switched network (iSCSI to the other host, and the fallback path for
  replication), so the cable was then missing from the direct-link list,
  with no explanation. The first host is now asked the wiring question
  first, and the network question names what the answer carries in the
  chosen mode. The second host still inherits the first host's answers.
- The wiring question leads with what decides the mode: a direct cable
  between the two hosts. Without one, fate-shared (replication runs on the
  gateway's network); with one, arbitrated (replication runs on the cable).
  It says that one switch and the cable are enough, and that a storage
  network on its own switches or VLAN is not enough without the cable.
  "[most setups]" and "If unsure, choose 1" are gone, so nothing steers a
  pool that has a cable to fate-shared. Only `1`, `f`, `fate-shared`, `2`,
  `a` and `arbitrated` are accepted: any other answer asks again instead of
  selecting fate-shared. The arbitrated note says which network carries
  what, and the README describes the two modes the same way.
- A network addressed as a point-to-point link (a /30 or /31 netmask) is
  marked "looks like a cable between the hosts" in the lists, and makes
  arbitrated the default answer. A network on which the bridge saw only the
  other host (and the pool's own guests, whose addresses XAPI knows: a guest
  on the other host with a card on that network sends its frames over the
  cable too) is marked "only the other host was seen on it": it may be a
  cable, or a switch with only the two hosts on it, so the wizard says "if
  it is a cable between the two hosts, choose 2" and offers no default.
  Picking either kind as the switched network asks for a confirmation. The
  management network and VLANs are never marked.
- The direct-link list carries the same marks, offers a default when
  exactly one candidate is addressed as a cable, and says which networks it
  leaves out and why: the one picked as the switched network, the
  management network and the gateway's network. The last two used to be
  offered and refused only at the end of setup.
- The note "add a ping target on this network", printed for any network
  other than the management one, is gone: nothing but the other host
  answers on a cable, and the gateway is always one of the tiebreakers, so
  a target on a storage network did not make that layout safe. A fate-shared
  pool with no default gateway is told that its ping targets must sit on
  the replication network. An arbitrated pool whose switched network is
  not the gateway's is told to prefer the gateway's network, and can pick
  again.
- **Fate-shared mode is refused when the other host's address is not on the
  gateway's network**, unless it is chosen explicitly. On such a network (a
  cable, a storage network on its own NICs or switches, an address behind a
  router), a failure of that network alone cuts replication while both
  hosts still reach the gateway: both keep running, and one side's recent
  writes are discarded when they reconnect. Setup compares the route to the
  other host with the default route. The wizard explains the risk, names
  the safe choices and asks to type `fate-shared` to go on; anything else
  goes back to the wiring question, and so does the "use fate-shared
  instead" exit of the direct-link question. `twinstor setup --peer-ip`
  without `--direct-ip` refuses, with nothing changed, unless
  `--allow-separate-replication-network` is given; the command printed for
  the second host carries the flag whenever it was given. A pool with no
  default gateway is not checked on this point, and neither is one whose
  routes cannot be read.
- **Fate-shared mode is refused with a ping target that does not leave by
  the network of the other host's address.** A host keeps running when any
  ping target answers, so a target on a storage or out-of-band network, or
  an address of the host itself, let both hosts keep running when the
  network between them failed alone. `twinstor setup` now refuses such a
  `--ping-target`, by name, unless `--allow-separate-replication-network`
  is given. A target on that network, or behind its gateway, is accepted.
  This also covers a pool with no default gateway: its ping targets are the
  only tiebreaker, and one on another network than the other host's address
  is refused.
- A mode decided before the run is followed, not refused. The second host
  of a fate-shared pool on such a network, and a host rebuilt in a pool
  that is in service, print the warning and go on, through the wizard and
  through `twinstor setup --peer-ip` alike.
- `twinstor setup --direct-ip` refuses a direct-link address that is on the
  gateway's network: that is the switched network, and the two addresses
  were most likely swapped.
- A second host that finds the other one already running TwinStor, with no
  settings to inherit, is told so before the first question.
- **CHAP passwords no longer reach the log, the support bundle or the
  terminal through a failed command.** A command that failed or timed out
  was logged with its whole command line, and the commands that set up
  iSCSI authentication carry the CHAP password (`targetcli ... set auth
  ... password=`, `xe sr-create device-config:chappassword=`, `iscsiadm
  ... node.session.auth.password -v`). It could then be read in
  `/var/log/twinstor.log`, in the support bundle that includes it, and in
  the error setup printed. Such values are now shown as `***`. Lines
  logged before the upgrade are not changed. This also existed in 0.7.7.
- **The wizard reads the CHAP password without echo**, on both hosts, and
  says that the typing is not shown; Enter on the first host still
  generates one. It was shown as typed or pasted, also in 0.7.7.
- **`twinstor setup` and `twinstor uninstall` no longer restart the
  iptables service.** The restart reloaded `/etc/sysconfig/iptables` and
  dropped every firewall rule added at runtime and not saved. Setup still
  writes its two rules (the DRBD port and iSCSI port 3260) to that file for
  the next boot and inserts them into the running rules; uninstall removes
  them from the file and from the running rules. This also existed in
  0.7.7.
- **A rebuild of a host in a healthy pair is no longer refused as if the
  other copy could not be seen.** Before
  rebuilding a host of a pool in service (`--full-sync` on a live pair,
  from the wizard or the flags), setup checked that the other host's DRBD
  port answered, but DRBD stops listening once the pair is connected: a
  rebuild of a Connected pair was refused as if the other copy could not be
  seen. The pair seen Connected from this host with the other copy
  UpToDate now counts as that check; otherwise the port must answer, as
  before. DRBD's status is read twice before giving up, and a refusal that
  rests on a status that could not be read says so, with the command to
  check. This also existed in 0.7.7. Past that check, setup still cannot
  rebuild a host while the pair is in service: it stops before erasing
  anything, because the host's own TwinStor iSCSI target holds the DRBD
  device, and now says so, pointing to `twinstor replace-backing` for a
  replaced or new disk.
- A disk that still carries the LVM label of an SR that XAPI does not list
  (the TwinStor SR left on its disk by `twinstor uninstall --keep-data`, or
  any forgotten SR) is named as such in the wizard's note on disks it does
  not offer, with the commands that clear it (`vgchange -an` and `wipefs
  -a`); the note offered only `xe` commands, which cannot reach such an SR.
- `twinstor uninstall` numbers its steps right with `--keep-data`, says
  that an SR it cannot destroy because XAPI still lists the HA metadata
  disk on it is forgotten instead, as usual (it printed "failed"), names
  an SR the other host's uninstall already removed, and with `--keep-data`
  ends by saying that the kept disk still carries the old SR's LVM label,
  so setup lists it as used until it is cleared, and how to clear it.
- The texts TwinStor writes in setup and the wizard (errors, next steps,
  warnings, notes, the summary) are wrapped to 80 columns. Log lines printed
  during setup and uninstall, and some `twinstor status` and `twinstor
  doctor` lines, can still be longer.
- Log lines a command prints carry colour codes only on a terminal, and
  not with `NO_COLOR` set; captured into a file or a pipe they no longer
  do. In 0.7.7 they always did.

### Network
- **A default gateway that does not answer ping is reported.** TwinStor
  pings the default gateway to tell whether a host still reaches the client
  network, and the fence-peer handler probes it first. Many gateways drop
  ICMP echo from servers, and until now nothing said so: setup pinged the
  gateway only when no other ping target was given. `twinstor setup` (the
  wizard and the flags) now always pings it and says what a gateway that
  never answers costs in the chosen mode. None of this is new behaviour;
  it was not said.
  - Arbitrated mode: the two hosts cannot hold their VMs through a switch
    outage (pool HA may reboot both), and a pool member that loses its
    switch link is not stopped. The pool master is taken for isolated and
    stopped whenever the other host stops answering it over the gateway
    network while replication continues, which is when the other host
    loses its switch link, or when its address is not on that network:
    after 1 minute when the master runs no VM, after 10 minutes with pool
    HA on when it runs some. Setup checks the second case itself and
    prints it on a WARNING line of its own.
  - Fate-shared mode: a host that comes back disabled after a failure is
    not enabled again automatically.
  - Both modes: the handler waits for the gateway before it tries the
    other ping targets, and with no other target both hosts freeze their
    storage on any replication loss.

  `twinstor doctor` shows the same warning on a `gateway:` line and the
  requirements check prints a note. Setup refuses to go on when nothing
  answers (next entry). When
  the daemon has seen the client network answer earlier since boot, setup
  and doctor say that the gateway does not answer now, without the cost of
  a gateway that never answers: that is an outage. The remedy printed
  everywhere is: allow ICMP echo from both hosts on the gateway, or set a
  client probe (next entry). A ping target is not used for this check; the
  same address can be both.
- **Setup requires an answering address on the client network.** A pool
  where neither the default gateway nor any client probe answers ping is
  in a fault state from the start: every check that tells whether a host
  still reaches its clients reads "no". `twinstor setup` now stops, on the
  first and the second host and in both modes, before anything is written,
  when nothing answers from the host it runs on. The wizard does not go on:
  it takes client probes (first host), checks again on an empty answer, and
  goes on without only when `silent-client-network` is typed. With flags,
  the run fails with the reason unless `--allow-silent-client-network` is
  given; the command printed for the second host, and the equivalent
  command the wizard prints, carry that flag when it was used. A second
  host set up without the flag follows the first host's choice with a
  warning, as it follows its other pool-wide choices, instead of refusing
  with half the pool installed. A refused client probe names the way to
  install without one. A ping
  target does not count: it is not used to tell whether a host reaches its
  clients. A rebuild of a pool in service (`--full-sync` on a live pair)
  follows the pool, with the warning, as before. Status and doctor keep
  saying that nothing answers. For scripts: a `twinstor setup` command
  that used to complete with the WARNING line about a silent gateway now
  exits non-zero; add `--client-probe <IP>` or
  `--allow-silent-client-network`.
- **Client probes for a gateway that does not answer ping.** One to three
  always-on addresses on the gateway's network can now be pinged beside
  the gateway: `twinstor client-probe set <IP>...`, run on each host. The
  host reaches the client network when any of them or the gateway answers,
  and has lost it only when all are silent. Prefer the switch both hosts
  are plugged into, and give two addresses if you can: with one address
  behind a gateway that never answers, that device going off reads as a
  switch outage on both hosts until it is back (in arbitrated mode pool HA
  is paused only if its own daemons stop hearing each other too).
  - What a client probe must be: a physical device outside the pool. Not
    a host, not a host's management card (iDRAC, iLO, IPMI), not a VM
    running on this pool (the management appliance included). `set`
    refuses an address that is not directly connected on the default
    route's device, that belongs to either host or to the direct link,
    that is the gateway, that does not answer ping, or whose hardware
    address is that of a VM of this pool. It refuses every address when
    the pool database does not answer, since none of this can then be
    checked.
  - Both hosts must hold the same list. A host with a list serves it on
    the direct link beside its reading, on a second line of the reply,
    and a host acts on the other's reading only when the list served is
    its own, compared whole. With different lists, a list on one host
    only, or one host on an earlier version, each reads the other as
    "unknown": no whole-switch hold forms and no pool member is stopped
    for isolation. The pool master still decides its own isolation on its
    own reading: when a list no longer answers, set the new one on the pool
    master first. Every earlier version reads the first line or the first
    byte of the reply only, and a host without a list serves exactly what
    it served before.
  - With a list set, a host whose list has not answered since it started
    watching takes no decision about isolation: it forms no whole-switch
    hold, a pool member is not stopped, and the pool master is not
    stopped, with VMs or without. Until an address answers from that host
    it cannot tell a cut from a list that never answers there. Pools
    without a list keep every decision they had.
  - The daemon reads the file every few seconds, so nothing is restarted.
    A changed list comes into force when two readings in a row give it,
    and starts from "not confirmed". `set` and `clear` are refused, unless
    `--force` is given, while the client network does not answer and
    answered earlier since boot: changing the list then makes the host
    drop out of a hold in progress. The file is replaced in one step.
  - The fence-peer handler pings the client probes and the gateway
    together at each of its steps and takes the first answer, so its
    worst-case time to a verdict is the one it has with the gateway alone,
    however many addresses are silent (measured: 5.6 s with I/O frozen,
    with zero to three silent probes). A probe is pinged through the
    default route's device, by the daemon and by the handler. Without a
    list the handler pings what it pinged before, in the same order, with
    two corrections: the gateway is the next hop of the first default
    route that has one (a default route without a next hop was taken for
    a gateway named after its device), and a last line of
    `/etc/twinstor/ping-targets` without its newline is no longer
    dropped. The handler file changes and the daemon replaces it at
    start, as on every upgrade; the DRBD resource file and the DRBD
    configuration version (8) do not change.
  - `twinstor setup` takes `--client-probe <IP>` (repeatable). The wizard
    pings the gateway before the tiebreaker question; when it is silent,
    it asks for client probes first, which are also tried first as
    tiebreaker, and does not go on while nothing answers (previous
    entry). Both
    wizard questions take addresses separated by spaces or commas. The
    second host takes the first host's list from the pool, exactly: a
    different list given there is refused, and a list left by an earlier
    install is removed when the first host has none. A list that cannot
    be confirmed from the second host is kept, with a WARNING. A first
    host set up again without the flag keeps its list and hands it on.
  - `twinstor client-probe show` prints the list, whether each address
    still passes the checks, the gateway, and the other host's list.
    `twinstor doctor` shows the same on `client probe:` lines. `clear`
    removes the list and says what a silent gateway then costs. The
    support bundle includes the list and `twinstor uninstall` removes it.

### High availability
- **Arbitrated mode: a pool member that loses its switch link no longer
  stops its own VMs; pool HA decides.** About two minutes after it lost its
  switch link, an isolated pool member destroyed its VMs and tried to stand
  its storage down so that the master would restart them. Pool HA's own
  partition rule acts first: about twice the HA timeout after the link is
  lost it keeps one of the two hosts, in a fixed host order, and resets the
  other. So the stand-down could only stop VMs that pool HA was about to keep
  or restart anyway, and the stopped VMs' disks stayed attached on that host,
  so a restart elsewhere could fail until they were released by hand. The
  stand-down is now off by default (new setting
  `ha.self_standdown_isolated_member`, default `false`), and pool HA alone
  decides what happens to that member and its VMs. The isolated pool
  master's stand-down is unchanged. This also existed in 0.7.7.

- **Arbitrated mode: a router outage no longer pauses pool HA while pool
  HA still hears both hosts.** When both hosts lost their gateway at once,
  TwinStor formed the whole-switch hold, which turns pool HA off on each
  host so that it cannot reset either one. When the switch is up and only
  the router is gone, pool HA's own daemons still hear each other and would
  reset no one. The hold only caused harm: on the lab rig the master's HA
  daemon did not stop in time and removed the other host, which then could
  not rejoin pool HA without an operator. The hold now does not form while
  this host's HA daemon has heard the peer's heartbeat recently and the
  peer, writing the HA statefile recently, still lists this host. This is
  read locally from the HA daemon, the same reading TwinStor already uses;
  when it cannot be read (pool HA off, the daemon stopped or slow), the hold
  decides as before. When the switch really fails, the heartbeat stops
  within seconds and the hold forms as it did, well before pool HA would
  act. A host that forms the hold stops its HA daemon, so the other host
  stops hearing it and follows within about 30 s. The router outage is
  still shown in `twinstor status` as a degraded reason. The same check
  applies to the hold formed when the client probes stop answering.

### Storage
- **Acknowledged writes could be lost after a flap of the replication
  link (both modes; the exposure exists since 0.7.3).** Two ways, both
  seen in lab runs under heavy packet loss on the replication network:
  - A DRBD 9.2.16 defect. When the link comes back and drops again within
    a few milliseconds, work DRBD queued for the reconnect can lift the
    freeze of the new disconnect, and with it the mark that makes the next
    write start a new data generation. The Primary then completes writes on
    its own copy alone, under its old data generation, until the next
    fence-peer run freezes it (between about 0.34 s and 1.3 s in the lab
    runs that showed it, under about 40 % packet loss or with the link cut
    again within milliseconds of a reconnect). At the next
    reconnect DRBD sees the same generation on both copies, calls them
    identical ("no-sync by rule=reconnected") and drops the record of those
    blocks: the copies differ while DRBD reports them in sync, and a later
    resync from the other copy erases the writes on both. One run lost 8
    acknowledged records per guest this way.
  - The fence-peer handler itself. A run waiting behind another run, or one
    that had decided and stayed while the link held, lifted the freeze as
    soon as it read the link as back. When the link dropped between that
    read and the lift, the copy took writes while disconnected. On both
    hosts at once this made a fork, and a run that had decided an older
    disconnect then yielded and sent the copy holding acknowledged writes
    towards the discard (in that run the discard did not land, by the order
    of events, not by design).
- **What 0.7.8 does.**
  - Only the fence-peer run that decides lifts a freeze, once, at its
    verdict, and only while it is still the newest run and the kernel log
    shows no new loss of the link since it began. A run waiting for the
    lock and a run staying after its verdict never lift. A freeze the
    handler took itself therefore stays over a reconnect until that verdict
    (a second or two in the usual case), or until the daemon lifts it once
    the pair has been Connected for 5 s; DRBD still lifts its own freeze on
    the reconnect, as before.
  - A yield is bound to the disconnect its run decided: a run that saw the
    link come back and drop again does not yield (the run for the newer
    disconnect decides), and the daemon sets aside a yield whose run
    started before it kept its copy for the same fork. A keep the resolver
    decided for a fork is never turned into a discard of that copy by a
    later path (the freeze budget, a late yield). The freeze budget counts
    only the time the copy was really frozen.
  - **An interval of the DRBD defect is detected, recorded and can be
    repaired.** When the fence-peer handler finds that DRBD lifted the
    freeze of the current disconnect by itself, it freezes the copy again
    and records it durably (`/var/lib/twinstor/acked-while-disconnected`).
    An interval that no handler run caught, because a reconnect closed it
    first, is found afterwards in the kernel log, within a minute: the host
    whose copy took the writes records it the same way, and the other host
    raises an alert naming that host. When that host's beacon shows a
    record of the same disconnect (its handler caught it), the other host's
    alert says so and points to the repair there, instead of presenting a
    second, unrecorded interval: its own interval runs from its own drop to
    the reconnect, so its times differ. A lift by the daemon that a drop
    overtook, with no new data generation after it, is recorded too. A
    reconnect that only dropped out-of-sync marks of a disconnect this host
    stayed frozen for writes no second record while the other host holds
    one (read from its beacon at that moment): no write was acknowledged on
    this host alone, the other host's repair covers those blocks, and an
    alert says to run it there.
  - The record is advisory: it changes no decision. No new data generation
    is started when it is written: in lab runs of the release candidates a
    generation started there made the other host refuse the next handshake
    ("I shall become SyncTarget, but I am primary!"), the other host then
    served alone on a generation of its own, and resolving that fork lost
    the interval's writes anyway. Without it the next reconnect is the same
    "no-sync" as in 0.7.7, both hosts keep serving, and the record says what
    to run.
  - **New command `twinstor verify-and-repair`**, run on the host that holds
    the record, with the pair Connected and both copies UpToDate. It
    compares the two copies with DRBD's online verify (read-only, with
    progress), resyncs the blocks that differ from this copy to the other
    host while both keep serving, then clears the record; when no block
    differs it clears the record and says so. It refuses, and changes
    nothing, when the other host holds such a record too (each copy may
    then hold writes the other lacks: nothing is lost yet, the guests on
    each host see their own writes, and the difference becomes a loss only
    for the guests of a host whose copy is later resynced from the other),
    or when the other host runs an older version that cannot say. If the
    link drops during the verify or before the resync, the blocks the verify
    marked do not survive the reconnect, so the command keeps the record and
    asks to be run again. A result (a match, a count, a record cleared)
    needs evidence that this verify started (DRBD's status or kernel log)
    and its "Online verify done" line; without it, or when the kernel log
    cannot be read, the command changes nothing and asks to be run again.
    `--verify-only` compares without resyncing; it is
    also what the command does on a host without a record, since no
    direction is known then.
  - **The verify is capped at 30 MiB/s by default.** An uncapped verify of
    a whole device on a test pool (1 GbE, SATA SSDs) ran at about 150 MB/s
    for 23 minutes, and the guests' write latency went from a 6 ms median to
    157 to 234 ms for all of it (95th percentile about 1 s, stalls up to
    9.6 s in the first minute); they completed about 15 % of their usual
    writes. DRBD bounds a verify with the same controller as a resync, so the
    command sets the peer device's `c-max-rate` and `resync-rate` to the cap
    for the run and puts the previous values back afterwards, on an error or
    an interrupt too. If the command is killed, or interrupted while DRBD's
    verify carries on in the kernel (9.2.16 cannot stop it), the daemon puts
    them back once that verify has ended. At the default rate, on the same
    test pool with the guests writing, the verify of 197 GiB took 2 h 10 min
    (about 26 MiB/s: the disks under that load did not keep up with the cap),
    the guests' write rate was about 22 % lower, and their small writes took
    a median of 33 to 38 ms, the worst 2.3 s; uncapped, their write rate was
    about 85 % lower, with stalls of several seconds. The command states the
    rate, the least time the verify takes from the device size and the rate
    that applies (at least about 1 h 53 min for 197 GiB at the default; with
    `--rate 0`, the time at the configured `c-max-rate`; on the same pool,
    `--rate 60` runs over the whole device took 61 min with the guests idle
    and 71 min with them writing, against the stated at least about 57 min,
    and a second default-rate `--verify-only` run with the guests writing
    2 h 14 min), that it takes
    longer when the guests keep the disks busy or the disks cannot sustain
    the rate (the two test pools, both with `c-max-rate` 800 MiB/s, ran at
    about 150 and 525 MB/s, the second below its `c-min-rate` of 625 MiB/s),
    and the measured impact. `--rate <MiB/s>` goes faster, `--rate 0` keeps
    the configured rates. With `--rate 0` under heavy guest load, a verify
    on the 1 GbE fate-shared test pool delayed DRBD's replies until DRBD
    dropped the replication link after 15 s; the guests paused until the
    reconnect and the run stopped with the record kept. The plan text says
    so. The command prints no log lines below warnings
    (`RUST_LOG` overrides). The number of blocks that differ counts each
    block once: DRBD reports the whole out-of-sync count after every verify, the
    ranged ones too. While a verify runs, `twinstor status` on both hosts
    names it ("online verify running (read-only ...), started on <host>, N%
    done") and stays healthy for it, where it read "degraded (resyncing
    (peer catching up, N%))"; `--plain` prints `verify_percent` and
    `verify_started_on`, `--json` a `verify` object.
  - **Blocks the verify skipped are compared again.** DRBD skips a block
    whose comparison overlaps a guest's request in flight, and names the
    ranges in its kernel log. The command compares those ranges again, up to
    3 more times within the run. A block skipped at every attempt is one a
    guest keeps writing: what the writes covered is the same on both copies,
    the rest of that 4 KiB block was not compared. The record then stays,
    the command names those sectors, and writes them into the record: the
    next run compares only them (seconds), and clears the record once they
    match or have been resynced (`--full` compares the whole device again).
    Before, any skipped block kept the record, with "run again at a quieter
    time", which a guest that always writes could make endless. The final
    line says how many skipped blocks were compared again.
  - **The repair does not change blocks under a guest that moved.** Within
    about 5 s of the handler writing a record, the daemon writes into it
    the guests then running on this host with a disk on the SR: those whose
    writes the interval may hold (from a local scan, during the
    disconnect's quiet minutes too). The command refuses while one of them runs on the
    other host (moved or restarted there since, it has been reading the
    other copy, which may lack those writes, and may hold that version in
    memory), names it, and says to move it back or shut it down first. A
    record without that list (written before the daemon saw it, or seen
    too late to know which guests ran then) or a pool that XAPI cannot
    answer for makes the command refuse unless `--guests-checked` is given,
    which proceeds with a warning on the operator's word.
  - **`twinstor verify-and-repair --keep-this-copy`, when both hosts hold a
    record.** Run on the host whose copy is kept. It refuses unless the
    other host runs no guest with a disk on the TwinStor SR, by that host's
    own count on its beacon, checked before the verify and again right
    before the resync (a guest started in between stops it, with nothing
    changed beyond the read-only verify), and unless XAPI places none there
    either. It states what is lost (the other host's interval, by its time
    and origin), asks to type KEEP (`--yes` skips the prompt), runs
    the verify, resyncs the blocks that differ onto the other host, and
    clears both records: this host's at once, the other host's by its own
    daemon, with an alert that those writes are lost. Since a resync of a
    few hundred blocks can end between two status reads there, the keeping
    host also leaves a note on its beacon naming the record it overwrote,
    which the other host's daemon reads once a minute and clears that very
    record on; the note goes once the other host no longer reports it. A
    resync onto its copy that the other host sees before the note waits up
    to 90 s for it, so its alert names the keep rather than a resync from
    the peer before the repair. The
    two-record refusal names this mode and the guests to shut down first.
    Those guests must be shut down, not moved to the host whose copy is
    kept: a guest moved there keeps running on blocks the resync replaces,
    and the command cannot detect it, as the plan, `twinstor status` and
    the alert say. An option that worked in one lab run, not a guarantee:
    before the keep, move the disks of the other host's guests to another SR
    on that same host (storage migration, the guests may keep running); the
    move reads that host's own copy, so those guests kept their writes, and
    their disks were moved back afterwards. The guests that ran on the other host during its
    interval lose that interval's writes only, while their later writes
    stay: their disks are not taken back to a point in time, so their
    filesystems and applications can be left inconsistent (on a test pool,
    such a guest, cleanly shut down before the keep, booted with its ext4
    filesystem corrupted and read-only). Run a filesystem check on each of
    those guests before using it, and restore it from backup if the check
    cannot repair it; the plan, the final line, the alert on the other host
    and `twinstor status` say so. The same holds for a record holder whose
    copy was resynced from the other host before the repair ran.
  - The record's alert and `twinstor status` on both hosts name the
    interval, the command and the host to run it on, and say that until it
    has run the other copy may lack that interval's writes. With a record on
    both hosts they give the two-record text only, with the other host's
    interval when it serves it; when the other host's state is unknown (an
    older version, or no answer), they say so and do not advise a repair the
    command would refuse. The daemon reads the other host's beacon once a
    minute while a record stands and raises the alert once more when what
    it says changes (a record there, none, unknown). Each host publishes on
    the beacon it already serves (port 7900) whether it holds a record (a
    line `acked=0` or `acked=1`, which versions up to 0.7.7 do not read),
    with the record's time and origin on a line of its own while one stands
    (`acked_at=<unix time> why=<token>`), the keep note above
    (`acked_kept=`), and, last, the number of guests running on it with a
    disk on the SR (`guests_on_sr=<n>`; counted every 5 s while a record
    stands, every 30 s otherwise, each count served until the next is due
    plus 10 s, and at most 15 s while a record stands; `?` before the first
    count or after a failed one, which `--keep-this-copy` refuses with
    "retry in a moment"). Each reader ignores lines it does not know, the 0.7.8 ones
    included. If the record holder's copy is resynced from the other host
    (a discard included) before the repair ran, an alert says those writes
    are lost and the record is cleared. That alert and its log line name the
    guests the record lists (with their names when XAPI answers), say that
    it lists none, or, for a record without a list, the host and the time
    the guests to check ran. It also says that a reset of that host while
    the other serves leads there with no operator action, and that
    `twinstor status` shows nothing of the loss afterwards, so the alert and
    the log are its only trace. A healthy pair alone never clears a
    record: after the "no-sync" reconnect the record exists for, the pair
    looks healthy while the other copy still lacks the blocks.
  - **`twinstor status` is degraded while a record stands on either host**
    (the other host's as its beacon says): the headline reads degraded,
    "serving; the copies may differ until `twinstor verify-and-repair` has
    run (record on <host>)", and `--plain` prints `health degraded`. Monitoring that reads
    `health` sees it; nothing in TwinStor acts on that word, so the repair
    command, `upgrade-apply`, failback and setup are not blocked by it. The
    readiness line no longer says "peer redundant" then.
  - **A lift while disconnected starts the data generation DRBD's stale
    work cleared.** The same defect clears the pending new data generation
    even while a user suspend still holds the I/O. A later lift while still
    disconnected (a survive verdict lifting the handler's freeze, the
    arbitrated keeper's lift, the freeze-budget keep) then served the whole
    partition under the old generation, and the next reconnect with a peer
    that kept it would have dropped every block written meanwhile, silently
    (found by reading the DRBD source, not seen in a run). Before every such
    lift, the handler and the daemon now start a new data generation when
    none was started for this disconnect (the bitmap generation toward the
    peer, read from the kernel, is still 0), and never a second one (which
    would turn the next resync into a full one). When DRBD's own mark was
    intact, DRBD then starts nothing more, so an ordinary failover still
    makes exactly one generation. Nothing is started when the generation
    cannot be read. The handler logs `generation guard`, the daemon
    `generation_guard`.
  - Log lines and alerts no longer say that a yielding copy "served
    nobody", that "nothing was written here", that the peer "is gone" or
    that nothing the stopped guests wrote "was acknowledged", unless the
    kernel log shows it.
- **What it does not do.** The DRBD defect remains until the kernel module
  is fixed (it is reported upstream): the sub-second window can still open
  on either host, and its writes still miss the other copy until the
  repair command has run. Nothing repairs automatically in this release.
  When both hosts had such a window, TwinStor tells, and leaves the choice
  of a copy to the operator (`--keep-this-copy`, with the other host's
  guests shut down), as 0.7.7 left the same situation without any notice. A check of the link followed by a lift
  cannot be atomic with the link: a drop in between still unfreezes the
  copy for the moment of one command. An interval found afterwards can be a
  false alarm (writes in flight at the drop are counted too, and DRBD
  resends them); the verify settles it, and finds 0 blocks then. A host
  still running an older handler keeps its own exposure until it is
  upgraded.
- **Guest writes queued with every SR path down no longer fail after about
  50 s when the pair reconnects for a moment.** With every path to the SR
  down, the multipath map queues guest I/O for 30 checker intervals (about
  150 s). At a brief reconnect during a freeze, the daemon reconfigured
  multipathd while every path of the map was still down; multipathd then
  kept the map with the stock retry count (10 intervals, about 50 s) and
  started the countdown again, so a second freeze longer than that failed
  the queued writes. On the fate-shared test pool, under 40 % packet loss
  for 130 s, two guests got write errors 3 s before their copy resumed,
  remounted their filesystems read-only, and one lost a file. The check
  meant to prevent this never worked: it read the DRBD state under the
  short resource name from `twinstor.toml`, which DRBD does not know, and
  took the error for "not frozen". All released versions are affected:
  0.7.0 to 0.7.7 carry the broken check, earlier versions reconfigured
  without one. Both modes run this code; it matters when every path of the
  map is down at a reconnect, which a freeze in fate-shared mode produces
  (the peer's path is fenced for its duration).
  - Now every reconfigure the daemon issues (the bring-up at a reconnect,
    the reconnect re-pin, the loopback re-login, the path self-heal) leaves
    the map alone while it has paths and none of them is usable, logging
    `multipath_reconfigure_held`. A frozen copy with a usable path is still
    reconfigured, as before: the map keeps its own retry count then. The
    path self-heal re-asserts the map, and
    restores a shortened retry count, once a path is back. No timeout
    changed; nothing to do on upgrade.
- **Fate-shared mode: a pool under heavy load no longer drops out of
  freeze mode.** Since 0.7.0, a pool under heavy XAPI or storage load could
  drop out of freeze mode for up to a minute at a time. Each host reads the
  other host's freeze-mode advertisement in XAPI once a minute, and each
  host rewrites its own once a minute; XAPI applies that rewrite as a
  removal then an addition of each key, and a read that landed in between
  saw the key missing and read it as "off". On an idle pool that gap lasts
  milliseconds; on the test pool, during a whole-device verify with the
  guests writing, it lasted seconds and each host dropped out twice in
  about 20 minutes. For that minute the host ran without freeze mode: DRBD
  fencing `resource-only`, a 10 s reconnect interval, pool HA's
  `ha-reboot-vm-on-internal-shutdown` put back on, and a disconnect then
  was handled as without freeze mode. On the next reading it engaged again
  and raised a `twinstor_degraded` alert about the pool setting.
  - Now only a complete reading turns freeze mode off: the key reading
    `off`, or the other host running a release without freeze mode. A read
    that XAPI does not answer or that lacks a key keeps the last reading,
    logs `fs_freeze_peer_unread` once, and after 10 minutes in a row raises
    a `twinstor_degraded` alert saying that freeze mode stays as last read;
    `fs_freeze_peer_read_again` is logged when a reading comes back. If the
    other host really turned freeze mode off while unreadable, the two
    hosts disagree on it until it can be read: the same disagreement as in
    the minute after an opt-out before.
  - Each host now rewrites its version and freeze-mode keys only when they
    change, at its daemon's start, and once an hour, and its liveness stamp
    alone every minute, so readers on older versions meet the gap rarely
    too.
- **Fate-shared mode: a host that pool HA is about to reset no longer
  resumes its copy just before the reset.** In a whole-network outage, the
  host with the longer freeze budget (the keeper) stepped down about 106 s
  after the outage began and resumed its own copy 10 to 16 s later. Pool
  HA's heartbeat fault handler runs at its timeout (120 s by default), and
  a host survives it only if its statefile write is seen in time, about 5
  to 6 s after the resume. A resume landing in the last seconds before the
  handler moved the copy and then the host was reset. Neither host could
  then prove that its copy held every acknowledged write, so the pool
  waited for the operator steps. About half the lab runs landed there.
  - Now such a host does not resume when its HA daemon has not heard the
    other host for the HA timeout minus 15 s. Its copy stays frozen, pool
    HA resets it, and it resyncs from the other host with no fork. If the
    network returns first, it rejoins as a sync target.
  - Only in fate-shared freeze mode, only on a host whose pool HA is
    armed, and only when its HA daemon answers with the time since it last
    heard the other host. Heavy packet loss that still lets heartbeats
    through keeps the earlier behaviour. Arbitrated mode is unchanged.
  - It can only keep a copy frozen. The check that the copy stays frozen
    unless every open disk belongs to a guest recorded as stopped before
    its poweroff is unchanged.
  - Status shows the hold ("this host stays frozen: pool HA ... is
    expected to reset this host; its copy then resyncs from the other
    host"), and the daemon logs `lift_deadline_hold`.
  - New setting `ha.freeze_lift_deadline`, default `true`; `false` restores
    the earlier behaviour, and `twinstor doctor` shows a line while it is
    off.
- **Fate-shared mode: after a whole-network outage longer than the freeze
  budgets, both hosts no longer wait for an operator.** When both hosts lose
  the network together, both run VMs, and the loss lasts longer than their
  freeze budgets (about two minutes), both freeze, stop their VMs, resume
  their own copies without each other, and each then offers to discard its
  copy. DRBD refuses two discards, and with both copies Consistent after the
  pool HA resets, neither host took the win: no copy served until an
  operator ran the recipe. One host now takes the win by itself, about two
  to three minutes after the hosts see each other again, and the other
  resyncs from it. This applies when both hosts completed their
  stand-aside (stopped their guests, resumed and re-froze their copy)
  before pool HA reset them. When pool HA reset one host in between, that
  host cannot prove that nothing written to its copy since was
  acknowledged, and the wedge needs the operator steps, which `twinstor
  status` prints on both hosts. On the lab rig, pool HA reset a host in
  between in about half of the runs.
  - When: freeze mode is on for both hosts. Both copies forked from the
    generation this host stood aside at, and both moved past it. This
    host's boot-gate record says its I/O was resumed only by the guarded
    lift (target cut, guests stopped, every open disk theirs). Its yield
    latch follows its copy. The other host serves a yield claim bound to
    its own copy, which it can only do after the same guarded lift and
    without serving since. The other host refused this host's discard.
    Nothing recorded says the episode went another way (a win, a give-way,
    an operator discard, a dom0 job left on the copy). Under these
    conditions nothing written to either copy after the fork was
    acknowledged to anyone, so both hold every acknowledged write.
  - Which host: the one whose copy did not go down as a crashed Primary
    when only one did; otherwise the one with fewer out-of-sync blocks that
    the activity log does not explain; otherwise the lower host name. Both
    hosts compute this from the same handshake. It is the copy the wedge
    status already named.
  - How: the same two-phase step as before (an announced intent, a wait,
    and a commit only if the other host still claims its yield), then the
    host promotes its copy and the other host's pending discard lands.
  - Not in arbitrated mode, which has its own decision, and never when any
    of the conditions fails. Status and the alert say on each host whether
    TwinStor keeps a copy by itself; when it does not, they say plainly
    that the steps are needed. Both hosts log `mutual_yield_hold` with the
    reason, including when the other host serves no claim or this host has
    no latch.
  - This replaces the earlier guard of the same automatic step, which
    refused only when it had seen the other host freeze with guests. That
    record travels on the management network, which a whole-network
    outage cuts, so it was missing exactly when both hosts froze with
    guests.
- **Arbitrated mode: a job in the control domain no longer holds the
  losing host's step-down for as long as it runs.** In a split, the host
  that loses stops its guests that use the SR before its copy is replaced
  by the peer's. A job
  running in the control domain (dom0) on a disk of the SR, such as an
  export, a backup, a copy or an import, was counted as a guest being
  started. The host then stayed frozen for as long as the job ran, and its
  guests stayed down with it; lab runs showed holds of 110 to 577 s. The
  losing host froze its I/O at the disconnect and served nobody, and its
  iSCSI portal is cut, so the job's disk handle already reads and writes
  the kept copy through the peer's portal. The job now continues there and
  its result is valid. The host no longer waits for it: the step-down
  completes, and its guests are restarted on the peer without waiting for
  the job. TwinStor leaves the job's disk open and logs it
  (`dom0_consumer_on_winner`); no alert is raised. This applies only when
  the losing host is the one that yielded and its portal has been cut
  since before its I/O was first released; otherwise the host waits for
  the job as before. Nothing changes when a guest is being started on the
  host at the same time: that guest is stopped first, as before. When the
  storage layer cannot be read during the step-down, the job cannot be
  recognised at once and the host retries a minute later (see Known
  limitations).
- **Arbitrated mode: a host that yielded with blocks of its own out of sync
  now steps down when its copy is merely behind the peer's.** The host that
  yields in a split freezes its copy when the replication link drops. If
  DRBD counted a few blocks of that copy as out of sync toward the peer,
  the host read its copy as holding writes of its own and did not step
  down: it stayed a frozen Primary, retried the connection and alerted,
  until an operator intervened. It now steps down
  when its copy has been frozen without a break since it lost the
  connection (the peer's disk UpToDate at that moment, no resume and no new
  data generation since, read from the kernel log) and the peer's copy
  descends directly from it. Such a copy acknowledged nothing the peer
  lacks, and the resync from the peer replaces those blocks. The host logs
  `arb_yield_frozen_bits` with the number of blocks. This also existed in
  0.7.7.
- **Arbitrated mode: a losing host whose own iSCSI session is still up at
  its step-down no longer stalls its HA statefile past the timeout.** When
  the losing host steps down it cuts its iSCSI portal, its own session to
  that portal included. If that session was still logged in at that
  moment, it noticed the cut only through its keepalive and then waited
  out its 30 s recovery. This host's I/O, the HA statefile included, stayed
  blocked for about 100 s from the start of the fault, and pool HA fenced
  the losing host after the pair had already recovered, which also stopped
  the VMs on its local storage. That session now gives up 5 s after it
  notices the cut, and the statefile is back within about 15 s of the cut;
  the lab saw no fence with the 90 s HA timeout. The step-down itself is
  not shorter (see Known limitations), and a session that has already
  failed when the portal is cut is not changed. No write is acknowledged
  from the losing copy: what that session held completes on that copy
  behind the cut, and is sent again through the peer's portal. The 30 s
  wait is restored once the cut is lifted. This also existed in 0.7.7.
- **A hold caused by a job in the control domain is named as such when the
  storage layer cannot be read.** With guests stopped on the losing host
  and the storage layer not answering, a job in the control domain holding
  a disk of the SR made the release of the stopped guests' disks time out.
  The hold was reported as that release, its alert blamed the stopped VMs,
  and it said that the host kept serving its own copy while that copy was
  frozen. A disk held by something other than the stopped guests is now
  reported as a job in the control domain, with that alert, and every hold
  alert of the losing host says what its copy does meanwhile (frozen, or
  cut off from the other hosts). The behaviour is unchanged. The wording
  also existed in 0.7.7.
- **Arbitrated mode: a losing host whose daemon stopped before its discard
  now resumes its step-down.** If the daemon was killed or crashed after the
  host had stopped its guests and before it discarded its copy, the host
  stayed frozen, cut off and disabled until an operator ran `twinstor
  discard-and-resync`. This also existed in 0.7.7. At start the daemon now
  recognises this state from the host's own evidence (it yielded in this
  boot, the loser verdict is recorded for this very copy, it is still frozen
  or cut off) and continues the step-down. If the peer is not reachable it
  waits as a Secondary with its target off, as it does when the daemon keeps
  running.
- **`twinstor discard-and-resync` no longer leaves the iSCSI target half
  removed.** When its target teardown timed out behind the portal cut, it
  could leave the target disabled with one host's access entry deleted, so
  that host stayed on one path even after the resync. Behind the full cut it
  now releases only the device, and the daemon rebuilds the LUN in place at
  its next start; a daemon restarted during a step-down does the same. This
  also existed in 0.7.7.
- **An armed discard on a host left Primary now completes.** When the
  command stopped after arming the discard, the daemon offered the discard
  every 30 s on a Primary, which DRBD refuses. It now demotes the copy first
  (DRBD refuses while anything still opens it) and then offers the discard.
  This also existed in 0.7.7.
- **A target found disabled, or without the access entry of one of its
  initiators, is rebuilt at start** instead of being adopted. Behind a
  portal cut it is repaired in place (the missing entries re-created, the
  target enabled) rather than cleared. This also existed in 0.7.7.
- **A job in the control domain no longer has writes acknowledged from a
  copy that is then discarded.** On a losing host, a job in the control
  domain with a disk of the SR open could have a few seconds of its writes
  acknowledged from that host's copy, which was then discarded. This
  happened when the storage layer's state could not be read while the host's
  guests were being stopped (seen in fate-shared mode; in arbitrated mode
  such writes go to the kept copy). The copy now stays frozen unless every
  open disk is known to belong to a stopped guest. This also existed in
  0.7.7.
- **A logged-in iSCSI session left without its disk is rescanned.** After a
  step-down, the path self-heal could log the local session in before the
  LUN was back. The session then existed with no disk, nothing scanned it
  again, and the host stayed on one path until someone ran `iscsiadm -m
  session -r <sid> --rescan`. The path self-heal now rescans a logged-in
  TwinStor session that has no disk, once the LUN is back on this host's
  target, at most once every 30 s per session (every 5 minutes after five
  attempts), and logs each rescan. It never rescans the peer's session
  while logins to the peer's portal are withheld.

### Alerts and status
- **A hung iSCSI target in a host's kernel is detected and named.** After
  a long freeze the dom0 kernel's iSCSI target can hang for good (see Known
  limitations). Until now `twinstor status` kept saying `iscsi: active`
  (the target stays enabled in configfs) and blamed a missing path. The
  daemon now samples, every 15 seconds and without waiting on it, the
  kernel threads that carry the target's connections and logins: one stuck
  in a connection close or a login reinstatement, under an iSCSI frame,
  through samples spanning two minutes with DRBD not suspended in any of
  them, or reported by the kernel as blocked for more than 120 seconds and
  still stuck with DRBD running, names a hang; a login to the host's own
  portal that succeeds since rules it out, and two that time out in a row
  are reported with it. The waits are normal while DRBD holds I/O during a
  freeze, so that time never counts, and the login timeout bursts that
  follow a freeze do not trigger it. On a hang, `twinstor status` fails the
  `iscsi:` line (`hung`) with the reason, the health is degraded with that
  reason first (`--plain`: `iscsi hung` and `iscsi_reason`; `--json`:
  `iscsi_hung`), `twinstor doctor` shows it, makes it its verdict and
  refuses `--fix`, and one alert is raised. They say to reboot that host
  (forced if a normal reboot does not go down), one host at a time, the
  second only once the first is back with DRBD Connected and its target
  answering, after moving to the peer the guests still running on that
  host through the peer's portal, then to start by hand the halted guests
  TwinStor does not start.
- **A host with no usable iSCSI path says so.** The path check counted path
  devices, and a device stays visible long after its session died: a host
  whose every path was failed read "only 1 iSCSI path" or "active multipath
  path is the remote one". It now counts the paths multipath does not
  report failed, faulty or offline, and when there is none says "no usable
  iSCSI path to the SR on this host: the SR and the HA statefile are
  unreachable here", in red. A failed path beside a working one reads as
  before.
- **No release by hand is offered while a host cannot reach the SR.** The
  owed-restart failure reasons (status, alert) and the crash boundary's
  hold advice gave `message-cli ... DP.destroy` commands to release a
  guest's disks. With the host's target hung or no usable path, those
  fail (`SR_BACKEND_FAILURE_46`) and `message-cli` still exits 0. Meanwhile
  these texts now say that the restart (or the release) waits for the
  storage to be reachable on this host and point to `twinstor status`.
  Wherever a `message-cli` command is given, the text now says to read the
  JSON it prints: an `error` field means the call failed, even with exit
  status 0. When and how restarts are attempted is unchanged.
- **Split-brain alerts state a discard only once it has happened.** The
  alert DRBD's split-brain handler raises on detection said "Auto-resolving
  now: the losing node's diverged writes will be discarded", also when the
  split then ended held for the operator. It now says that both copies took
  writes, that nothing has been discarded yet, and that a later alert or
  `twinstor status` says what was kept or what to do. The true-fork alert,
  sent when the copy to keep is decided, says the other host's blocks are
  discarded when it resyncs from the kept copy, not that they were.
- A split-brain winner waiting for the other host to reconnect now names the
  next step in `twinstor status`: nothing on this host, and `twinstor status`
  on the other host if it has not reconnected within a few minutes.
- **The manual pool HA cycle no longer leaves the operator waiting on a
  disable that never returns.** When a host could not rejoin pool HA, the
  alert and `twinstor doctor --fix` said to run `xe pool-ha-disable` on the
  master, then enable. On a pool where one host's HA daemon does not answer,
  that disable stays pending on the master for good, and running it again
  or cancelling its task does not help. The alert (and the one raised when
  TwinStor restarts the HA daemon of a host left disarmed) now says to wait
  for it at most 2 minutes, then to run `xe-toolstack-restart` on the
  master, which ends it and leaves pool HA off, then `xe pool-ha-enable`
  with the heartbeat SR and the HA timeout. `doctor --fix` says the same
  when its disable fails or gets no answer, instead of saying to run the
  same commands again on the master. The alert no longer offers the
  emergency HA disable on both hosts.
- **`twinstor status` shows what stands for the client network and
  whether it answers.** A new `client net:` line, in both modes, lists the
  client probes and the gateway. It is green only on a fresh reading that
  answers. "No answer to ping now" (it answered earlier since boot) and
  "no answer to ping since boot (or since the daemon started watching
  it)" are warnings, the second with the remedy; both read degraded in
  the headline, after every other reason. With no fresh reading from the
  daemon the line says "not known" and carries no marker. `twinstor status
  --plain` gains `client_network` and `client_network_state` (`ok`,
  `no-answer`, `silent-since-boot`, `unknown`) on every pool, and its
  `tiebreaker` value lists the client probes first when some are set. A
  client probe that does not answer while the client network still does
  (through the gateway or another probe) is named on a warning line of its
  own, with the advice to fix or clear it, and `--plain` prints
  `client_probe_silent <list>`; the headline does not change for it.
- **A gateway that has never answered is no longer shown as a router
  outage.** On an arbitrated pool whose gateway drops ICMP echo, `twinstor
  status` showed "auto-heal in progress: gateway unreachable but the peer
  answers over the switch: router outage" for ever. That stage is now
  shown only when the client network has answered since boot and then
  stopped. With client probes set it reads "nothing answers on the client
  network (...) but the peer answers over the switch", with the hint to
  check the probe device and the gateway.
- **Two hosts with different client probe lists read degraded.** On an
  arbitrated pool each daemon asks the other host once a minute, and
  after a change, which list it holds. When they differ, `twinstor status`
  names the other host's list under `client net:`, the headline reads
  "the two hosts do not hold the same client probe list", and `--plain`
  prints `client_probe_peer differs`. `twinstor doctor` and `twinstor
  client-probe show` ask the other host themselves.
- **New alert `twinstor_gateway_silent`.** Raised once per boot on each
  host, when nothing on the client network has answered for 5 minutes
  after the daemon started watching it. It is not repeated, and a daemon
  restart does not raise it again. It says what the silence costs in the
  pool's mode.
- **Fate-shared mode: a gateway that never answered no longer raises the
  "this pool master is isolated from the client network" alert.** That
  alert asks to reconnect the host's cable, which is false for a gateway
  that drops ICMP echo. It is raised as before once the client network
  has answered since boot and is then lost. Arbitrated mode is unchanged.
- In fate-shared mode the daemon now pings the gateway every 10 s in a
  task of its own, as it does every 3 s in arbitrated mode, to keep the
  `client net:` line fresh. Its reading only shows in status and gates
  the alerts about a silent gateway; the decisions that read the client
  network (the host auto-enable among them) ping it themselves, as before,
  with the client probe list the task keeps in force.

- **A guest restart TwinStor owes and that keeps failing shows in
  `twinstor status`.** After a split-brain loser stopped its guests, a
  restart that failed is listed under `owed restart:` with the guest's name
  and uuid, the number of attempts, when it first failed and the last
  error, with the command to start it by hand; `--plain` prints
  `owed_restart_failing <guest> attempts=<n>`. Once the restart has failed
  as many times as the escalation alert waits for (10), the headline reads
  degraded too ("a guest TwinStor stopped is still down"). The last error
  is kept beside the restart record, not in it, so it adds nothing to the
  record that an older binary would reject (see Upgrading for the record
  itself before a downgrade).
- **A guest left "suspended" with no suspend image after TwinStor powered
  it off is reset and started.** Seen in 2 of 4 soak runs on the arbitrated
  test pool:
  after the loser's hypervisor power-off and a destroy, XAPI recorded the
  guest as suspended with no suspend image, every owed restart failed (a
  start needs a halted guest), and the guest stayed down until it was shut
  down by hand. The owed restart now resets such a guest with `xe
  vm-shutdown --force` (there is no memory image to resume from, so
  nothing is lost) and starts it, at most 3 times per daemon run, logged
  as `suspended_without_image`. A guest that is suspended with a suspend
  image is never touched (someone may have suspended it on purpose): the
  restart reports it and says to resume it or shut it down.

### Commands
- **New command `twinstor verify-and-repair`** (see Storage), with
  `--keep-this-copy` for a record on both hosts and `--guests-checked` for
  a record that does not list its guests.
- `twinstor discard-and-resync`, `twinstor replace-backing` and `twinstor
  upgrade-apply` exit with an error when their confirmation prompt is
  declined, instead of 0. A copy discarded with `twinstor discard-and-resync`
  takes its record of writes acknowledged while disconnected with it, and
  the command says so.
- `twinstor discard-and-resync` now checks for open disks before it changes
  anything. A disk held by a guest being started, or by a job in the
  control domain, makes it refuse with nothing changed; the message names
  the disk and says to stop the job and run the command again. Once the
  discard request is armed, it cannot be cancelled by deleting
  `/var/lib/twinstor/discard-requested`: that leaves the host disabled,
  with its portal cut, and the daemon does not reconnect it. Every refusal
  after that point now says so, and says to remove the cause and run the
  command again. The refusals that come after the host was disabled no
  longer say "nothing was changed". In fate-shared mode, a job whose I/O is
  frozen with the host's copy may not stop when the command asks for it;
  the command then keeps refusing until the job ends or the host is
  restarted.
- `twinstor doctor` marks the HA timeout line with `[warn]` when pool HA
  runs with a timeout below the mode's value (90 s arbitrated, 120 s
  fate-shared). Its advice on the pool's `default_ha_timeout` no longer
  suggests lowering the default below the mode's value: when the default is
  at or above it, the default is reported as fine and the running timeout
  is the one to raise. The exit code and the verdict are unchanged.
- `twinstor status` shows the running HA timeout on the pool HA line, read
  from this host's `xhad.conf`, and marks it when it is below the mode's
  value. The health verdict is unchanged.
- `twinstor doctor` prints a `network:` line on a fate-shared pool. It is
  marked `[warn]` when the peer address is not on the gateway's network,
  with the risk and a pointer to arbitrated mode. The exit code and the
  verdict are unchanged.

### Known limitations
- **The dom0 kernel's iSCSI target can hang after a long freeze, and only a
  reboot of the host clears it.** Mostly in fate-shared mode: when a copy
  stays frozen long enough for the host's own iSCSI session to abort a
  command (about 45 seconds or more), the kernel target can hang when I/O
  resumes: the close of that connection waits forever, and every later
  login waits behind it. The SR is then unreachable on that host. The lab
  reached it on both hosts at once under sustained 40 % packet loss on
  both hosts for two minutes; the guests stayed down until the hosts were
  rebooted, one at a time. This is a race in the kernel's iSCSI target,
  fixed upstream by "scsi: target: iscsi: Fix cmd abort fabric stop race"
  and not in the XCP-ng 8.3 kernel. Earlier TwinStor versions are affected
  too. 0.7.8 detects it and says what to do (Alerts and status, above).
- **DRBD 9.2.16 can still let a Primary serve while disconnected, for up
  to about 1.3 s,** when the replication link flaps under heavy packet loss
  (Storage, above). TwinStor detects it, records it, alerts, and offers the
  repair (`twinstor verify-and-repair`, with `--keep-this-copy` when both
  hosts hold a record). If a host that holds such a record is reset (pool
  HA fencing it, a reboot or a crash) before the repair, DRBD resyncs its
  copy from the other host's at the reconnect, with no operator action:
  the writes acknowledged only on that host are lost, and a guest's
  filesystem can need a check. `twinstor status`, the repair command and
  the alerts say so. Run the repair before anything resets a host, and do
  not reboot a host that holds a record.
- **Arbitrated mode: after a rare iSCSI session timeout during a network
  fault, a host can keep closed but unacknowledged iSCSI target sockets
  until its next reboot.** In each later fault that freezes that host
  behind its portal cut, the lift that ends the freeze waits about 20 s for
  those sockets, so the guests of that host pause about 20 s longer.
  Nothing is lost. Rebooting the host clears it.
- Releases before 0.7.8: a multipathd reconfigure while every path of the
  SR map was down could shorten the map's queueing of guest writes from
  about 150 s to about 50 s (Storage, above). Fixed in 0.7.8.
- **Both hosts can still end up waiting for the other to keep its copy,
  with no copy serving, when pool HA reset one host between its stand-aside
  steps, or when another condition of the automatic exit (Storage, above)
  fails.** The operator steps are then needed; `twinstor status` prints
  them. This can happen when both hosts lose the network
  together, both run VMs, and the loss lasts longer than their freeze
  budgets (about two minutes): in fate-shared mode, a whole-switch outage
  or heavy packet loss on both hosts. It was already reached in an earlier
  release's testing this way, from that single fault. It can also follow a
  gateway that never answered plus one host's cut. Both hosts freeze, stop
  their VMs, and each resumes its own copy without the other. Each then
  offers to discard its copy, and DRBD refuses two discards. If pool HA has
  reset the hosts, both copies come back Consistent and neither host takes
  the win. All VMs stay down until an operator picks the copy to keep. Pool
  HA cannot start meanwhile, because its statefile is on the SR, so XAPI
  does not answer and the alert may not reach Xen Orchestra.

  `twinstor status` now shows this state steadily on both hosts as a
  split-brain wedge, from the first refused discard, with the full way out:
  stop TwinStor on the host whose copy is kept, remove its peer from DRBD
  and adjust, clear its yield records, and start TwinStor again; the other
  host's pending discard then lands and it resyncs. On the lab rig this
  brought the pool back in about two minutes, VMs included, with no other
  step. The status and the alert name the copy to keep: not one that went
  down as a crashed Primary, then the one with fewer out-of-sync blocks the
  activity log does not explain, then the lower host name. They say which
  copy carries the crashed-primary flag. They say that both copies hold
  every acknowledged write only when this host stood aside at the
  generation both copies forked from, and otherwise that TwinStor could not
  check it on this host (a reset between the host's resume and its record
  leaves no proof, even when its guests were already stopped) and that the
  copy given up may lose writes, if any were acknowledged on it. A host
  whose handler yielded before a reset is no longer
  reported as one that did not yield. The other changes in this state: the
  alert no longer says never to keep a copy that is not UpToDate, which
  ruled out both copies. The alert about a host that cannot bring its
  storage online no longer says it converges when the peer returns while
  the peer is there and refusing. An alert written to the kernel log
  because XAPI does not answer is split into parts instead of being cut.
  A wedge alert still waiting for XAPI when the wedge ends is withdrawn
  instead of being delivered late, after the pool is whole again.

- Fate-shared mode: a job in the control domain on a disk of the SR, on the
  host that loses a split, still holds that host's step-down until the job
  ends. The host's copy stays frozen meanwhile, and pool HA can fence the
  host if the job outlasts the HA timeout. Nothing the job writes meanwhile
  is acknowledged. Stop the job to let the host step down; its I/O is frozen
  with that copy, so it may not stop, and pool HA then resets the host when
  the wait outlasts its timeout. In arbitrated mode the same hold applies
  whenever the conditions above are not met; there the job runs on through
  the peer's portal, and stopping it lets the host step down.
- Arbitrated mode: when the losing host's own iSCSI session fails late,
  shortly before or after its step-down, the stopped guests' disks are
  released only on the next attempt, about a minute later, so those guests
  restart on the other host after about 90 s instead of about 35 s. A
  session already failing when the portal is cut keeps its 30 s wait; the
  daemon then logs a warning "failed to set recovery_tmo ... Resource busy"
  at the step-down, which is expected and needs no action. Pool
  HA can still fence the losing host if its HA statefile stays blocked
  beyond the HA timeout; the lab no longer saw this with the 90 s timeout.
  Seen in a minority of lab runs.
- Arbitrated mode: when the storage layer cannot be read during the
  step-down, a job in the control domain holding a disk of the SR is
  recognised only at the next attempt, about a minute later; the host's
  copy stays frozen until then.
- Arbitrated mode: if the losing host's daemon is stopped in the seconds
  between its discard and the update of its record, while a guest is still
  owed a restart, the host is enabled again only by the 5-minute automatic
  enable, and the guest is then restarted on that host (about 7 minutes in
  the lab run instead of about 35 s).
- Arbitrated mode: under a replication link that flaps (drops again a few
  seconds after each reconnect), the host that yields can stay frozen from
  one drop to the next. Once its handler has yielded, its copy is released
  at a reconnect only by the daemon, 6 to 8 s after the pair is Connected
  again, so a link that drops sooner keeps it frozen, and its guests' I/O
  waits. In a minority of the lab runs with flaps it stayed frozen for more
  than 75 s (78 to 92 s), and once pool HA fenced it (HA timeout 90 s). No
  acknowledged write was lost in any run. This is not new in 0.7.8.
- In arbitrated mode, keep the HA timeout at the value setup sets (90 s).
  With a timeout close to the length of a keeper freeze (seen at 60 s), a
  host can be fenced by XHA after a replication fault. No data was lost in
  those runs.
- After a split-brain loser steps down, its host can rarely show a
  duplicate local iSCSI session (three paths shown instead of two). No data
  is at risk: the extra path has the lowest priority and is not used.
  `twinstor status` and `twinstor doctor` do not report it. It goes away at
  the next step-down or reboot, and it can be removed by logging out the
  session whose path multipath shows with priority 0 (`iscsiadm -m session
  -r <sid> -u`).
- The `discard-and-resync` limitations of 0.7.7 are resolved. The other
  limitations of 0.7.7 are unchanged.
- A device that shares a network port with a host (a management card on
  a shared port), a VM of another pool, and a device that sleeps cannot
  be told from a good client probe. Do not name one.
- One client probe behind a gateway that never answers is a single point
  of failure for reading the client network: when it is off, both hosts
  read a switch outage until it answers. In arbitrated mode pool HA is
  paused only if its own daemons stop hearing each other too. Give two.
- A client probe list that differs between the hosts is shown by `twinstor
  status` and `twinstor doctor`, and raises no alert.
- Fate-shared mode has no direct link to compare the lists on: compare
  `twinstor client-probe show` on both hosts.
- `twinstor client-probe set` changes this host only and does not update
  the record a second host reads at setup. A host set up later takes the
  list recorded when the first host was last set up; run `twinstor
  client-probe set` on it afterwards.
- After a daemon start on a host whose network comes up late, `twinstor
  status` reads degraded with "no answer to ping yet" until the first
  answer, for up to a minute before it says more.

### Upgrading
- Upgrade one host with `twinstor upgrade-apply`, then upgrade the second
  host as soon as the first is back Connected and UpToDate. No change to
  the TwinStor configuration file is needed, and it is not rewritten. The
  DRBD configuration version stays 8, so the resource file is not
  migrated.
- A 0.7.7 peer keeps its own behaviour until it is upgraded. While one host
  runs 0.7.7, `twinstor verify-and-repair` on the other refuses (the 0.7.7
  beacon cannot say whether that host holds a record of its own), and
  `twinstor status` says so. The new `acked=` beacon line comes after every
  line earlier versions read, so a 0.7.7 host reads the beacon as before.
- Install the same version on both hosts before running setup. The command
  that setup prints for the second host can now carry
  `--allow-separate-replication-network` and `--client-probe`, which
  earlier versions reject as unknown options. An earlier version also
  ignores the client probes recorded in the pool.
- A pool whose gateway does not answer ping reads degraded on both hosts
  after the upgrade, and each host raises `twinstor_gateway_silent` once,
  5 minutes after its daemon starts. Monitoring that reads `health` from
  `twinstor status --plain` sees `degraded` on such a pool where it saw
  `healthy`. The two remedies: allow ICMP echo from both hosts on the
  gateway, or set client probes.
- Fate-shared mode: a host upgraded while its gateway does not answer
  reads that gateway as silent since boot until it answers once, since
  the earlier version kept no record of its answers in that mode. Only
  `twinstor status` and the alerts read it so; no decision changes.
- The upgraded daemon replaces the fence-peer and split-brain handlers
  atomically when it starts, so a handler run in progress at that moment
  finishes with the version it started with.
- Set client probes once both hosts run this version. A host on an
  earlier version ignores the list, and the two hosts read each other as
  "unknown" until both hold the same list, which is what a gateway that
  never answers already gives.
- Before a downgrade, check two files on each host.
  `/var/lib/twinstor/loser-boundary` exists after a split-brain step-down
  until TwinStor has restarted the guests it stopped and enabled the host
  again. 0.7.8 can write lines into it that earlier versions reject (the
  disk handles of the guests it stopped, a control-domain job's disk left
  on the kept copy), and an earlier daemon that cannot read it does not
  restart those guests (it alerts and says to start them by hand and
  delete the file), holds the next step-down on that host with both copies
  kept, and, right after a discard there, stops every guest started on
  that host since its copy was withdrawn. Downgrade once the file is gone.
  `/var/lib/twinstor/acked-while-disconnected` is a record of writes
  acknowledged while the hosts were disconnected: earlier versions ignore
  it, so the other copy can lack those writes with nothing saying so; run
  `twinstor verify-and-repair` first. Let a running `twinstor
  verify-and-repair` end too: if its command is killed, only a 0.7.8
  daemon puts back the resync rates it capped.
- Nothing else needs cleanup. An earlier version ignores
  `/etc/twinstor/client-probe` and reads the gateway alone again. The
  record "the gateway has answered since boot" that every version
  restores is written only for the gateway pinged alone, never for a
  client probe's answer, so an earlier daemon started after a downgrade
  does not take one for the other.

## [0.7.7] - 2026-12-14

In arbitrated mode, a write held on the host that is not the keeper while
replication is lost is no longer acknowledged from a copy the keeper then
overwrites. The fence-peer handler holds that host's I/O from the start of
the episode. TwinStor lifts the hold only once DRBD has replayed the held
writes, or behind a cut of the host's iSCSI portal so that no initiator
receives a stale acknowledgement. The keeper now waits for a live fallback
link before declaring its peer outdated, failback to the direct link checks
fresh paths on both hosts, and iSCSI target starts and bring-up retry more
safely. `twinstor discard-and-resync` now cuts this host's portal before it
changes anything on the copy. The DRBD configuration version is unchanged
(8).

### Storage
- **Arbitrated mode: a held write is no longer acknowledged from a copy
  that is then overwritten.** When replication is lost, DRBD freezes I/O on
  both hosts and the keeper (the lower hostname) goes on serving alone.
  A write held on the other host could be written locally while its copy
  to the peer was still pending. If the pair then reconnected with that
  host as the resync target and nothing to refuse the handshake (the keeper
  had no unreplicated writes), DRBD 9.2.16 dropped the pending copy and
  completed the write with success from the local result. The initiator
  held an acknowledgement for a write the keeper never had: the resync
  overwrote it, or the two copies silently differed. TwinStor now closes
  this as follows:
  - The fence-peer handler on the host that is not the keeper takes its own
    I/O suspend at the start of every run and records it in the kernel log.
    The hold is released in one of four ways: a survive verdict while the
    pair is still disconnected (that copy is the one that continues), a
    lift by the handler while connected again once DRBD has resent the
    held writes, the daemon's guarded lift behind a portal cut, or an
    administrative replication bounce, which reconnects without a resync.
  - A lift by the handler while connected again requires the kernel log to
    show that every DRBD handshake since the hold began was a reconnect
    without a resync (`uuid_compare()=no-sync`). DRBD resends the pending
    writes in that case. A resync handshake, a missing log line or an
    unreadable log keeps the hold, and the daemon lifts it instead. The
    keeper holds no such suspend: its own lifts while connected again check
    the handshakes since the last link loss in the same way.
  - The daemon lifts a leftover suspend on an arbitrated host behind a cut
    of that host's iSCSI portal. It cuts the portal, resumes I/O, waits up
    to 30 s for the released writes to complete, then destroys the portal's
    connections (`ss -K`, which discards the stale responses they queue)
    and lifts the cut only once none is left. Initiators replay the
    commands that got no answer on the keeper's path. The cut stays, and is
    checked again at each pass, while writes are still pending or while
    connections remain or cannot be counted. Connections the target side
    has already closed hold the cut for at most 20 s. After 90 s the cut is
    lifted anyway, with a warning. A host frozen by its own yield and found
    in sync with both copies UpToDate is now lifted the same way, since
    that state does not prove it was the resync source.
- **Arbitrated mode: the keeper's freeze is bounded, and its decision
  stands.** When reconnects keep failing (a flapping link, or the same write
  pending on both hosts), the keeper's fence-peer runs no longer stand aside
  one after another until the HA watchdog reboots both hosts. Once the
  freeze episode is 40 s old, a keeper run that finds the connection dropped
  again makes the keeper's ordinary survive decision and lifts its freeze
  itself. Once the keeper has decided to survive, later fence-peer runs of
  the same episode lift any freeze and confirm the decision within seconds,
  without waiting again for the fallback path, as long as a gateway answers
  and the peer claims neither the split-brain win nor an administrative
  bounce. DRBD then marks the peer outdated, and the keeper does not stay
  frozen again for that disturbance. The decision is tied to the data
  generation both copies shared, so it ends with the resync that follows,
  and an episode also ends after 120 s without a fence-peer run.
- **Every removal of a portal cut destroys the portal's connections
  first.** The cut drops traffic in both directions without resetting any
  connection, so the target kept the responses it had queued and sent them
  once the cut was removed. The target start, the split-brain loser's cut
  and the guarded lift now destroy the portal's server-side connections
  before removing the cut. A normal target start with no cut in place
  touches no connection.
- **Arbitrated mode: the keeper waits for a live fallback before declaring
  its peer outdated.** When the peer still answers, the keeper now waits
  two DRBD connection intervals plus 5 s (between 25 and 45 s) for the
  switched fallback path to reconnect, and stops waiting as soon as it
  does. Declaring the peer outdated earlier turned its pending write replay
  into a resync.
- **Arbitrated mode with pool HA: the local iSCSI session gets time for the
  replay.** When the effective XHA timeout is 90 s or more, the session to
  this host's own portal now waits up to 30 s before failing its commands
  over, so a write DRBD is about to replay is not retried through the other
  host at the same time. Sessions to the peer's portal keep the 5 s
  timeout, so a dead peer is never waited for. Without HA, or with a
  shorter timeout, every session keeps 5 s.
- **Failback to the direct link checks fresh paths on both hosts.** The
  host with the higher hostname is now always the one that moves, whatever
  the VM placement; 0.7.6 picked the side with fewer VMs. The lower
  hostname keeps serving, and the higher one withdraws its export only once
  both hosts report a working path through the lower one: the TwinStor
  version, the LUN's WWID, a ready local multipath path and the portal,
  then a fresh replication check right before the logout. A refusal leaves
  replication on the switched path and does not count against the failback
  attempts. Run `twinstor failback-replication` on the higher hostname; on
  the lower one it now explains this and stops.
- **Multipath readiness is read per path.** Active, ready and running paths
  are mapped back to their portal, so a local path and a peer path to the
  same LUN are told apart, and an unhealthy path in the active group no
  longer counts as ready. Maps with an alias are matched by their exact
  WWID.
- **A skipped resync is rechecked against the promotion's own status.** A
  reconnect can complete during one bring-up pass; promotion is now held
  when the later status shows a skipped resync or the check is uncertain,
  also on recovery after a stuck Primary.
- **Arbitrated mode: a parked host rejoins only with a current, connected
  copy.** A ping answer alone no longer counts. The host promotes normally,
  rechecks its status before starting its iSCSI target, and returns to
  bring-up if the attempt fails.
- **iSCSI target starts are more robust.** A target start that fails or
  times out is retried through bring-up instead of being treated as done.
  The target's configuration is read once per start, so an empty or failed
  listing can no longer mark a host without a LUN as serving. On failback,
  the target reopens only after a successful promotion, its restart is
  bounded, and a new attempt waits after a timeout.

### Commands
- `twinstor discard-and-resync` now always cuts this host's iSCSI portal
  off from the other hosts' initiators before it changes anything on the
  copy. This host's own loopback session stays, because releasing the disk
  handles needs it. Before, a write held for an initiator on the peer host
  could be acknowledged and then discarded with the copy. If the cut cannot
  be confirmed, the command refuses. The cut stays when the command
  returns, whatever the outcome, until the daemon next starts the target
  (it destroys the portal's connections first); a reboot also clears it.

### Known limitations
- After a split-brain loser steps down, its host can show a duplicate local
  iSCSI session (three paths shown instead of two). It is harmless.
- `twinstor discard-and-resync` disables the host in XAPI before its last
  checks and the portal cut. When it refuses at that point, the host stays
  disabled; the refusal for the portal cut says "nothing was changed",
  which is misleading on that point. Re-enable the host with
  `xe host-enable uuid=<host>`. When an armed discard is cancelled by
  deleting `/var/lib/twinstor/discard-requested`, the host can also stay
  disabled, and the DRBD resource can be left StandAlone, since the
  command disconnects it before reconnecting with the discard. Reconnect
  it with `drbdadm connect twinstor-<resource>`.
- The lifts behind a portal cut rely on dom0's default iscsid NOP settings
  (5 s interval, 5 s timeout), which TwinStor does not set: an initiator
  cut off drops its connection within about 8 s. With NOP-Out disabled or
  much longer timers, an initiator could keep a connection open across the
  cut.
- In arbitrated mode, a lift behind the portal cut makes the guests on that
  host use the peer's path for a few seconds (up to about 90 s in the worst
  case) while the cut is in place.
- If the fallback path reconnects before the fence-peer handler has taken
  its hold (within about a second of the disconnect), or the reconnect
  makes the keeper the resync source, the handler cannot prove the replay
  and leaves the lift to the daemon's guarded lift, which costs a short
  portal cut.
- A fence-peer run that ends undecided on the host that is not the keeper
  (it timed out waiting for another run, or its verdict was overtaken by a
  newer disconnect) now leaves that host frozen until the daemon lifts it,
  once the connection has held 5 s.
- With failing reconnects, the keeper can still stay frozen for up to about
  70 s with the default DRBD connection interval of 10 s (a run that stands
  aside before the episode is 40 s old, then one full run), and up to about
  90 s with an interval of 20 s or more, which can reach the HA timeout.
- During a rolling upgrade, failback waits until both hosts run 0.7.7 (see
  Upgrading).
- The other limitations of 0.7.6 are unchanged.

### Upgrading
- Upgrade one host with `twinstor upgrade-apply`, then upgrade the second
  host as soon as the first is back Connected and UpToDate. No change to
  the TwinStor configuration file is needed, and it is not rewritten. The
  DRBD configuration version stays 8, so the resource file is not
  migrated.
- Replication may stay on the switched (fallback) path until both hosts run
  0.7.7; failback to the direct link resumes after the second upgrade.
- A 0.7.6 peer keeps its own behaviour until it is upgraded.

## [0.7.6] - 2026-11-21

A returning host whose resync DRBD skipped is no longer served: TwinStor
detects the skip, rebuilds that copy with a full resync, and only then
serves it. A host that stood aside while its peer kept serving no longer
comes back and serves its older copy alone, and in arbitrated mode a
survivor frozen after XHA fenced its peer resumes sooner once the fenced
host is back. The DRBD configuration version is now 8; `upgrade-apply`
migrates it live (see Upgrading).

### Storage
- **A resync that DRBD skipped is detected and rebuilt.** With the DRBD
  version shipped in XCP-ng 8.3 (9.2.16), a connection drop while a
  returning host negotiates its resync can make DRBD skip that resync on
  the next reconnect and mark the host's stale copy UpToDate. Earlier
  TwinStor versions could then promote and serve that copy, and writes the
  peer had acknowledged were lost. TwinStor now reads this from the
  kernel log, records it in `/var/lib/twinstor/resync-skipped`, keeps the
  copy from being promoted or exported, rebuilds it with a full resync
  from the peer (`drbdadm invalidate`), and serves it only once that
  resync is under way and the copy is UpToDate again. The record survives
  a daemon restart and a reboot, and is cleared only by that full resync.
- **No promote while a resync from an UpToDate peer is pending.** A
  returning host is promoted only once its resync has started, no longer
  while it still waits for the bitmap exchange. Its iSCSI target still
  starts only once its copy is UpToDate.
- **Arbitrated pools: the skip is prevented in the usual case.** When the
  connection drops before the returning host's resync has started,
  TwinStor re-creates that host's DRBD connection before DRBD reconnects,
  so the next handshake runs the normal short resync instead of skipping
  it. The full rebuild above remains the fallback.
- **DRBD configuration version 8: `max-buffers 16384`.** DRBD's default
  (2048 pages) kept a full resync far below the link speed. The new value
  is applied live by `upgrade-apply`, with no reconnect, and each host
  uses its own value. Full resyncs are several times faster once both
  hosts are upgraded: on the test rig (NVMe, 40 GbE link) a 466 GiB full
  resync took 16 minutes, against 70 to 76 minutes before.
- **A host that stood aside no longer serves an old copy alone.** When a
  host loses replication and its fence-peer handler makes it stand aside
  (frozen, serving nothing) while the peer can keep serving, TwinStor now
  records that on disk (`/var/lib/twinstor/boot-gate-yielded`) once the
  stand-aside has lasted 20 s with the pair still disconnected; in tests the
  record was written about 28 s after the host stood aside. The record also
  survives the steps TwinStor itself takes later on a host that is still
  standing aside: in fate-shared mode the freeze budget resumes that host's
  I/O to stop its guests, which starts a new DRBD generation, and the record
  is marked on disk before that so it still holds at the next boot. If that
  host is then fenced or rebooted and comes back while the peer is down, it
  no longer promotes its copy alone, which silently dropped every write the
  peer had acknowledged in between. It holds its storage, raises an alert,
  and rejoins and serves by itself as soon as the peer is back and the
  resync completes. If the peer is lost for good, run
  `drbdadm primary --force twinstor-<resource>` on the held host; writes
  made only on the peer are then lost. The record is cleared once the pair
  is connected again, or once the host has served its own copy since. A host
  whose DRBD disk comes back UpToDate (it fenced the peer and kept writing)
  is not held. When both hosts lose power, recovery is unchanged if
  replication was still connected, or was lost less than about 20 s before
  the power went and TwinStor had not yet begun to step that host down.
- Arbitrated mode: when XHA fenced one host and the survivor froze its own
  I/O on the disconnect, the survivor now resumes sooner once the fenced
  host is back. Once DRBD has reconnected with the survivor as the resync
  source (or with nothing to resync), TwinStor re-checks the lift every
  second until the connection has held 5 s, instead of once per regular
  pass, which takes several seconds during a management cut. The
  conditions are unchanged (the pair connected, no split-brain, the
  survivor the resync source or nothing to resync, the connection held
  5 s) and are all re-read at every check; the second confirming read now
  comes one second after the first instead of one pass later. A survivor
  still frozen when the returning host starts a full rebuild is lifted the
  same way. On the test rig, I/O resumed 6 to 10 s after DRBD reconnected
  (20 to 23 s with 0.7.5).

### Alerts and status
- A skipped resync raises an alert. In the usual case the rebuild starts
  at once, and the alert says so: this host's copy is being rebuilt with a
  full resync from the peer, the pool runs on a single copy until it
  completes, no action is needed, and the peer must not be powered off
  meanwhile. While the rebuild waits (the peer not UpToDate, a split-brain
  or an operator discard pending), an alert says what it waits for, and a
  new one is sent when the reason changes (at most every 10 minutes). When
  the rebuild starts, the "being rebuilt" alert is sent unless the daemon
  itself delivered one of these waiting alerts for the skip; one delivered
  later from the held-back alerts can be followed by it. If the record
  cannot be written, the alert says the copy is held and names the file,
  so the filesystem holding it can be checked. A host just fenced and
  rebooted usually finds XAPI not answering yet when its rebuild starts:
  the "being rebuilt" alert is then raised again every 30 s, also after a
  daemon restart, for as long as the rebuild runs. If the rebuild
  completes and nothing about the skip had reached XAPI, a single alert
  says so instead, in the past tense: DRBD skipped the resync this host's
  copy needed, TwinStor rebuilt the copy with a full resync from the peer,
  the resync has completed, and no action is needed. That alert waits
  until the pair is connected with both copies UpToDate. A copy an
  operator forced out of its rebuild, in the boot the daemon finds it,
  gets no such alert. The alert is itself dropped if XAPI stays
  unreachable 15 more minutes.
- On a host that is already Primary when the daemon starts and whose
  kernel log shows a skipped resync (a release without this check promoted
  it), TwinStor changes nothing, because the copy may be serving, and
  raises an alert recommending `drbdadm verify twinstor-<resource>`, or a
  rebuild with `drbdadm invalidate` in a maintenance window.
- `twinstor status` shows the rebuild hold as the `resync_skip_repair`
  stage, the startup line logs `resync_skip=`, and
  `twinstor upgrade-apply --check` refuses while a record is open.
- The alert for a DRBD configuration older than the binary expects no
  longer names what the newer template adds; it asks to run
  `twinstor upgrade-apply` or `twinstor regenerate-config` on each host,
  one at a time.
- An alert XAPI could not take is now retried by the daemon itself once
  XAPI answers again, no longer only after another alert is sent: the first
  retry comes up to about two minutes after XAPI is back, then about every
  30 s. This applies to alerts not raised again for about a minute (one
  raised again is sent by its own next attempt). It is not attempted in the
  first two minutes of a split-brain or of a freeze, while this host's own
  I/O is frozen in freeze mode, or while the pool master does not answer.
  Undelivered alerts are still dropped after 15 minutes.
- While a host is held alone, `twinstor status` on that host shows the hold
  on its `auto-heal:` line and the force command on its `next:` line, and
  the daemon log records it. The status line asking not to run manual
  recovery commands now makes an exception for a command named on the
  `next:` line.
- The way out given by the alert for a host held as the loser of a
  split-brain now also removes `/var/lib/twinstor/boot-gate-yielded`, so a
  host that followed it after a reboot is not then held by the new record.
- The recovery steps in the alert for a split-brain where both hosts hold
  as the loser no longer ask to stop when the dry run
  (`drbdadm -d adjust`) prints a `drbdsetup net-options` line. That line
  is expected, on fate-shared pools in every case: TwinStor sets some
  connection options at run time, and the steps re-create the connection
  from the configuration file anyway.

### Known limitations
- While a copy is rebuilt after a skipped resync, the pool runs on the
  peer's copy alone. Do not power off or restart the peer until the
  resync completes (`twinstor status`).
- If the peer is lost for good during a rebuild, run
  `drbdadm primary --force twinstor-<resource>` on the held host, accepting
  that recent writes may be missing. Do it while the TwinStor daemon is
  running: it then serves that copy for the rest of the boot. A force made
  while the daemon is stopped is not seen if the host reboots first, and
  the copy is held again.
- Do not downgrade a host while `/var/lib/twinstor/resync-skipped`
  exists: an older release ignores it and can serve the stale copy. Wait
  until the rebuild has completed and the file is gone.
- During a rolling upgrade, a host still running 0.7.5 or earlier has no
  skipped-resync defence until it is upgraded.
- Fate-shared pools do not get the connection re-creation: a skip there is
  always repaired by the full rebuild.
- The connection drop that leads to a skip comes from DRBD itself. It can
  still cost a second reboot of the returning host, or a longer freeze of
  the survivor, before the pair heals.
- The alert for a skipped resync on a host that was already Primary is
  raised again after each daemon restart in the same boot. TwinStor never
  rebuilds that copy by itself.
- If XAPI does not answer from the skip until 15 minutes after the rebuild
  completed, no alert about the skip reaches XAPI; only the daemon log
  records it.
- If the kernel log cannot be read, TwinStor holds the promote for 60 s
  from the first failure in a row, then proceeds without the check, with
  a warning.
- During a rebuild the peer holds the only valid copy. If it loses power,
  writes it acknowledged just before can be lost when its drives do not
  keep completed writes. Drives with power-loss protection, or a UPS, are
  recommended.
- In rare cases a copy is rebuilt with a second full resync (the daemon
  stopped between the invalidate and its record, or a host rebooted while
  the record was still open). This costs time, not data.
- A host that dies abruptly while the pair is in sync (a crash, a power
  loss of that host alone, an HA fence while replication was still
  connected, a reboot) keeps no record of it. If its peer keeps serving and
  then goes down before that host is back and resynced, the host still
  promotes its own copy alone when it returns, and the writes the peer
  made in between are lost. Nothing on the returning host tells this apart
  from both hosts losing power together.
- If the network goes down more than about 20 s before both hosts lose
  power (for example hosts on a UPS and the switch not), both hosts record
  that they stood aside. If only one of them comes back, it holds its
  storage even though its copy is current, until the other host returns or
  an operator runs `drbdadm primary --force twinstor-<resource>` on it.
- After a whole-switch outage longer than about 20 s in which both hosts
  stood aside, if one host is then lost for good and the other reboots,
  the survivor holds its storage and needs
  `drbdadm primary --force twinstor-<resource>` to serve again.
- A host that stood aside and afterwards kept or was forced to serve its own
  copy, and is reset or powered off within seconds, before TwinStor has seen
  it serving, can hold its storage at a boot with the peer down. The same
  applies if the pair reconnected and resynced only while the TwinStor
  daemon was stopped. `drbdadm primary --force twinstor-<resource>` on that
  host is the way out.
- The hold's alert may not reach the pool's message list: XAPI is not
  available on a host held alone. `twinstor status` and the log on that
  host show the hold regardless.
- Arbitrated mode: the survivor's frozen I/O still waits for the fenced
  host to boot and reconnect, then for the connection to hold 5 s. After
  the lift, the guests' I/O returns once iSCSI has logged the survivor's
  path back in and multipath has reinstated it, on their own retry timers.
  The whole freeze must still end within the pool's HA timeout, or XHA
  resets the survivor and both hosts reboot; a fenced host that does not
  boot and reconnect well within that timeout still sees both hosts reboot.
- The other limitations of 0.7.5 are unchanged.

### Upgrading
- Upgrade the two hosts one after the other with `twinstor upgrade-apply`.
  No change to the TwinStor configuration file is needed, and it is not
  rewritten.
- The DRBD configuration version is now 8 (`max-buffers 16384`).
  `twinstor upgrade-apply` migrates the resource file live, as for 0.7.5;
  a pool upgraded from 0.7.4 or earlier also gets the 0.7.5 migration (see
  0.7.5, Upgrading).
- A 0.7.5 peer keeps its own behaviour until it is upgraded.

## [0.7.5] - 2026-11-19

TwinStor no longer changes pool HA across a management partition, its HA
repairs are re-checked when they fire, an arbitrated-mode storage freeze is
fixed, and fate-shared replication rides out heavier packet loss. Validated
on a fate-shared and on an arbitrated lab pool. Upgrade both hosts; the
DRBD resource file is migrated live (see Upgrading).

### During a partition
- **No HA change across a management partition.** When one host loses its
  client and management network but keeps replication, TwinStor no longer
  disables pool HA, disarms a host or restarts a toolstack across the cut.
  Every such action now checks, when it fires, that the peer's management
  address answers: a TCP connect to port 443 every 10 s, answered by at
  least 4 of the last 6 probes including the last one. A repair triggered by
  a missing answer (the peer's xapi silent, the local HA daemon not in the
  liveset) also waits 330 s after the network returns, the time XAPI took to
  reassemble the pool by itself in tests. A withheld action is logged
  (`ha_action_withheld`), shown by `twinstor status`, and retried later.
- A host that XAPI holds in its HA startup loop (locally armed, not in the
  liveset, the peer's management address silent) is never disarmed,
  transitioned to master or reset by TwinStor, whatever replication says.
  The whole-switch hold keeps its exemption.
- Pool HA is re-armed only when TwinStor recorded that it turned it off.
  Pool HA found off after a peer rejoin, with no such record, raises an
  alert instead of being re-enabled (it overrode an operator's disable in a
  test). Every local emergency disarm TwinStor makes is now recorded.
- A host held out of the pool in XAPI's HA startup loop alerted "stop xhad on
  both hosts for 90s, then re-arm" and could restart its HA daemon. Neither
  happens any more on such a host, nor on a pool whose HA reads off. An
  unknown pool HA state does not hold them: a host in a real join deadlock
  often cannot read it.
- A slave cut off from its pool master, on a pool whose HA an operator
  had just turned off, raised the join-deadlock runbook ("on the pool
  master run 'xe pool-ha-disable' ...") every few minutes: pool HA could
  not be read from there, and its HA daemon's exit had cleared the armed
  flag that held such a host back. The revive and the runbook alert now
  also wait while a slave is cut off from its master's management address
  with the peer alive on replication, and when the host's own HA daemon
  last exited with "Invalid pool state (1906)" (what it logs when pool HA
  is disabled) and nothing restarted it.
- While the peer's management address does not answer, the probes that
  could only time out are not sent, and a pool slave skips its XAPI
  housekeeping (every call would go to the unreachable master), which keeps
  the daemon's check loop at its normal pace during a cut.
- On a slave whose pool master's management address is silent, the
  once-a-minute check for an unplugged TwinStor PBD no longer asks the
  master (the call could only time out, holding the daemon's loop for
  15 seconds every minute).

### Repairs
- Every pool HA disable and enable the daemon issues on its own (the
  peer-emergency reset, the recorded-disarm re-arm, the re-admission
  recovery, the survivor's dual-master reset, the re-arm owed after
  TwinStor's own disable, the masterless recovery; not setup or the
  doctor's operator-run fix) runs outside the check loop and re-checks,
  right before each step, that the peer's management address answers (not
  on the masterless recovery's lone-survivor path, whose premise is a peer
  gone), that this host's pool role is unchanged, that XAPI does not hold it
  in its HA startup loop and that no host is in maintenance. Before a
  disable, pool HA must read on and no pool HA operation may be pending in
  XAPI; otherwise nothing is issued. A disable counts as TwinStor's only if
  it returned, or got no answer in time and pool HA then reads off; any
  error answer from XAPI with pool HA off afterwards is not taken as
  TwinStor's: nothing re-enables it, and an alert says that pool HA is off,
  that TwinStor's own disable was refused, and how to re-enable it by hand.
  A withheld enable is left to the re-arm obligation (on the lone-survivor
  path, to its own retry every 2 minutes: at most 5 enables issued and 30
  minutes in all, each only while this host's copy serves and the peer is
  still gone; once the peer is back, the normal re-arm takes over). The survivor's
  dual-master reset no longer writes the pool's failures-to-tolerate after
  its re-enable: pool HA disable and enable leave it unchanged, and writing
  back a value read before the disable could undo an operator's change made
  meanwhile.
- The peer's xapi role is read from its real answer: a slave wedged
  disarmed under an armed pool, or one just released from the HA startup
  loop, no longer reads as the pool master.
- While pool HA is on and the peer's management address answers, the pool
  master checks every minute whether the peer's XAPI answers as locally
  disarmed under the armed pool, so the reset that frees such a peer starts
  before XAPI's own HA restarts the peer's VMs elsewhere.
- The peer-emergency reset (a pool HA disable and re-enable) acts only when
  the peer's xapi answers that it is locally disarmed under the armed pool,
  on two probes 30 s to 5 minutes apart (the second taken 30 s after the
  first, not at the next minute's check), and the probe the reset fires on
  must itself give that answer; a single normal answer in between, as the
  disarmed slave's xapi gives while it restarts itself, does not reset the
  count, two in a row do. Its older signature (the peer's agent not
  answering) and the fast paths that fired during a normal rejoin are gone;
  `[ha] readmission_flap_debounce`, which tuned that signature, is still
  accepted but has no effect.
- The peer-emergency reset is limited by a budget instead of a one-hour
  cooldown: at most 3 resets in 6 hours, at least 10 minutes apart (an hour
  after a reset that did not free the peer), kept for the boot across daemon
  restarts, with each reset's pending verdict (a daemon restarted past the
  verdict's time counts that reset as not having freed the peer); a budget
  that cannot be written runs no reset. A reset whose disable was refused or
  never issued is given back;
  one that timed out may still take and counts. Whether a reset freed the peer is
  read from the peer's own xapi answer (two normal answers in a row after
  the reset, none locally disarmed), not from its agent, which answers
  throughout the wedge: the "freed, no action needed" alert is sent only
  then; a peer that answers locally disarmed again within 30 minutes of
  that verdict is the same wedge, and the reset counts as not having freed
  it. The verdict starts once pool HA reads on with no HA task pending
  (after the re-arm record's enable when the reset's own did not run), and
  whether a timed-out disable took is read from the re-arm record; every
  such wait ends 30 minutes after the reset's cycle, the reset then counting
  as not having freed the peer, with an alert saying only what was read. A
  verdict taken up again past that bound (a daemon restart, mastership
  back) is never reported as freed. Pool HA turned off by hand while the
  verdict probes the peer ends that verdict with no judgement: no hour's
  hold and no alert (the HA-off alert already says it). A reset that did
  not free the peer raises one alert saying so, until when TwinStor waits, and the manual
  pool HA cycle. A second wedge on the same master soon after a reset was
  left unrepaired for the rest of the hour, with
  nothing saying why, while XAPI showed the wedged host's running VMs as
  halted. While the budget holds a reset, TwinStor logs it as withheld with
  the rule that holds it, the PeerDisarmed status says until when, and for
  the long holds (the budget, the hour after a futile reset) one alert says
  that the peer's VMs are unprotected and may be restarted on another host,
  with the manual pool HA cycle.
- The re-arm record now says what TwinStor knows: its disable is pending
  (issued, not yet seen to take, for 7 minutes, and up to 4 minutes after
  TwinStor's own HA task was last seen pending; a cancelled task ends it once
  pool HA reads on),
  owed (pool HA read off after TwinStor's own
  disable) or enabled (TwinStor's enable call returned success, or pool HA
  has read on and stayed so for the settle period with no HA task pending).
  Only an owed record leads to an enable, and every enable reads the record
  again right before it runs; a pool HA-off seen after the record became
  enabled, or after a pending disable's window, is not TwinStor's and is
  never re-enabled (an alert says so). A record written by an earlier
  version reads as owed; the file stays readable by 0.7.4.
- A host that TwinStor itself disarmed (a whole-switch hold, a stand-down)
  and that is back in the HA liveset still locally disarmed under the armed
  pool, where HA protects nothing, gets one pool HA cycle (disable, then
  enable), which re-arms both hosts. It runs once per disarm, from the pool
  master when both hosts were disarmed, only with both hosts live in the
  liveset for 2 minutes, the peer's management address answering, a single
  pool master and no HA operation pending; `[ha]
  auto_resolve_peer_emergency = false` turns it into an alert. In a test both
  hosts stayed in that state for over 15 minutes after a whole-switch hold.
- A host whose xapi answers as pool master demotes itself to slave of the
  peer when its own HA liveset names the peer as master (two reads 30 s
  apart), or when XAPI released it from the HA startup loop because the
  pool's HA was disabled while it was cut off, and the peer is shown alive.
  It only points pool.conf at a peer management address that answers, and
  demotes at most 3 times per incident. In a test a host stayed a second
  master for 20 minutes after a partial heal; nothing else collapsed it.
- The automatic XHA re-admission recovery (`[ha] readmission_assist`, still
  on by default: a local HA disarm on both hosts, then one pool HA cycle) is
  gated where it acts. Before its local disarm each host checks only itself:
  the fire-time gate (the peer's management address answering for the
  settle period), pool HA on, XAPI's task list readable and showing no
  pending HA task (unreadable, the dance is cancelled rather than leave
  phase 1 less than its normal lead of the HA timeout plus a minute before
  the sync point), not held in XAPI's HA startup loop, and its own HA daemon out of
  the liveset (for the 5-minute suspicion window). Phase 2 runs through the
  gated pool HA cycle off the daemon's loop; if it does not start, one alert
  says so at once, and a host still locally disarmed 300 s after the sync
  point raises an alert about itself. Each alert names the
  host, says it stays locally disarmed, and gives the manual re-arm.
  TwinStor does not retry. A scheduled recovery is cancelled as soon as the
  host is back in the HA liveset.
- An HA re-arm that waits on a pending pool HA operation in XAPI no longer
  waits forever: TwinStor cancels its own operation once it has been pending
  for 6 minutes after its attempt (a failed enable could leave it pending and
  block every later re-arm). An operation TwinStor did not start is reported
  in `twinstor status` and by an alert, and never touched.
- A pool HA operation left pending in XAPI that holds TwinStor's HA repairs
  for more than 6 minutes is reported (or, if TwinStor started it,
  cancelled) even when no re-arm is owed; the alert names the task and how
  long it has been pending. An unreadable task list holds the re-arm rather
  than reading as "nothing pending".
- Hosts are identified by UUID, never by name-label. The peer's enabled
  flag (which gates the pool HA re-arm) and its host-metrics-live (which
  feeds the dual-master and stranded-master checks) were looked up by
  name-label using the peer's hostname. After a host was renamed in Xen
  Orchestra, both lookups matched nothing: the re-arm held forever, so pool
  HA stayed off after a TwinStor recovery disable, and the two master checks
  only worked when this host's own XAPI was hung. The peer's hostname is now
  resolved to its UUID once (again if that host was re-installed or
  re-joined), and every peer query goes by UUID.
- Pool HA is re-armed when the pool master has moved. The re-arm is owed on
  the host that disabled pool HA, and only the pool master attempted it:
  when the master later moved to the peer (an XHA election, or the operator
  designating it), pool HA stayed off for good. A holder that is no longer
  master now enables from the slave side (XAPI forwards the call to the
  master), with the same preconditions plus this host enabled, and only once
  its own last attempt has settled, so a master holding its own re-arm goes
  first and two enables do not race. From the slave side it runs the local
  self-heals (statefile refresh, PBD plug), not the orphan-xhad stop or the
  toolstack restart, which act on the master.
- The re-arm's toolstack escalation now actually runs. In 0.7.4 it called
  `xe-toolstack-restart` by its bare name, which is not on the daemon's
  PATH, so it never ran; it now uses the full path. It restarts the pool
  master's toolstack to clear a stuck "HA ... in progress" lock when a
  re-arm `pool-ha-enable` owed by TwinStor keeps failing: only on the
  master, only after the lighter remedies failed twice, only while the
  peer's management address answers, at least 10 minutes apart, and at
  most twice per incident (the count is kept on disk across daemon
  restarts, counted before the restart runs, and cleared when the re-arm
  is fulfilled).
- The protected-VM watchdog starts VMs only on the host that holds the HA
  master lock in its own liveset.
- The isolated-master stand-down (arbitrated) takes "I am the master" from
  the local xapi, not from pool.conf alone.

### Storage
- Fate-shared pools: DRBD now waits 3 s instead of 0.5 s for a ping reply
  (or, with both hosts Primary, a missing acknowledgement) before it drops
  the replication connection. At 0.5 s a link losing 20% of its packets was
  dropped and reconnected many times a minute, because TCP needs
  retransmits to get a lost packet through, and every drop started a
  fence-peer round. A dead peer is now noticed up to 2.5 s later. Arbitrated
  pools keep 0.5 s: there the same timer also decides how fast replication
  moves from a failed direct cable to the switched path. Existing pools get
  the new value when `twinstor upgrade-apply` migrates their resource file
  (see Upgrading).
- Arbitrated mode: when XHA fenced one host and the survivor had frozen its
  own I/O on the disconnect, the survivor's freeze could never lift once the
  fenced host came back behind: DRBD waits for the frozen writes before it
  starts the resync, and TwinStor waited for the resync. The HA statefile
  watchdog then reset the survivor too, and both hosts rebooted. The freeze
  now lifts once DRBD has made the survivor the resync source (no
  split-brain, the peer behind) and the connection has held 5 s; in tests
  the survivor resumed I/O about 20 s after the peer reconnected. The whole
  freeze must still end within the pool's HA timeout (see Known
  limitations).

### Alerts and status
- Alerts no longer advise `xe host-emergency-ha-disable --force` as a
  harmless first step. Run on one host that runs VMs while pool HA stays
  armed and the master's HA is live, it gets that host declared dead after
  about the HA timeout, and XAPI restarts its VMs on the other host while
  they still run (seen in testing about two minutes after the command). The
  alerts now give the pool-level command first (`xe pool-ha-disable` on the
  master), use the emergency disable only after that, or on both hosts
  within 30 seconds when the pool-level command fails, state the configured
  HA timeout, and no longer claim that VMs are unaffected. The emergency
  master transition's manual procedure applies only if no host answers as
  pool master. A host locally disarmed under the armed pool that runs VMs,
  not by TwinStor's own recorded disarm, now raises an alert saying so.
  The pool master raises one too, once per wedge (kept across a restart),
  on first seeing its peer answer that way, saying whether TwinStor's reset
  is expected, on hold until a given time, or turned off by configuration;
  not when TwinStor's own hold or reset explains the peer's state, nor
  within 30 minutes of a reset that freed it.
- A host held out of the pool after a fence (its HA daemon still starting)
  no longer alerts that the isolated pool master "is still in the HA
  liveset": it has no liveset of its own to tell. It now alerts that the
  master does not answer on the management network and that, if it still
  runs VMs, clients likely cannot reach them. A host whose liveset still
  shows the master does not claim so until XHA has had longer than it takes
  to decide (three heartbeat timeouts plus a minute) since both the
  isolation was first seen and the last change this host saw in what XHA
  decides on (the master's management address, the peer on replication, the
  DRBD connection, the peer's liveset entry, or XHA's own log of a
  membership change): the master may be about to be removed. It waits at
  most 15 minutes from the isolation; past that, with changes still seen,
  the alert goes out without the liveset claim. The alert
  also needs the master's management address silent, not merely this host's
  `xe` failing (a slave disarmed under the armed pool fails `xe` with
  nothing cut).
- When the peer rejoined with pool HA off and the master had not been master
  long enough to see HA while the peer was live, TwinStor logged that HA "was
  already off while the peer was alive" and raised no alert. It now raises
  the "pool HA is off and TwinStor did not turn it off" alert, saying it does
  not know whether HA was on before; HA is still not re-enabled.
- "Pool HA is off and TwinStor did not turn it off" depended on the pool
  master sampling the peer as not live (every 10 minutes): a peer fenced
  and back between two samples, with pool HA turned off by hand meanwhile,
  got no such alert. The master now also remembers a peer absence its
  partition view showed (peer gone, parked or cut off from its clients)
  and takes it as the peer's last state at the next sample. Still alert
  only; nothing re-enables pool HA. One pool-HA-off episode is reported
  once; and "HA was seen off while the peer was live" is said only when
  that sample was taken before the peer's absence began.
- "The twinstor daemon on <peer> has not reported liveness for ~23
  minutes" was raised a few minutes after a long management-network cut
  ended, while the peer's daemon had run throughout: its report travels
  over the management network and could not arrive. The time the peer's
  management address is silent is no longer counted, the staleness counts
  from its return, and the alert says that no report arrived rather than
  that the daemon is down.
- The no-tiebreaker alert said the gateway had been unreachable "for ~30
  minutes" after a 3-minute outage that followed an earlier one. The checks
  now also use the partition view's 10-second probe of the same targets: a
  gateway that answered most of those probes since the previous check starts
  the count of failed checks afresh, and the alert states the time since the
  last answer, or how many probes answered over the failing period.
- Alerts that advise `pool-ha-disable` or `host-emergency-ha-disable` say
  that the advice applies only when both hosts' management networks are up.
- Alerts whose remedy is `pool-ha-disable` or `host-emergency-ha-disable`
  are held back, not dropped, while a host is held out of the pool, and are
  delivered once none is.
- An alert held because XAPI did not answer is no longer delivered once
  untrue: "serving without redundancy" is withdrawn when redundancy
  returns, an isolated-master alert (either side's) when the isolation
  clears, a reset-hold alert when its hold ends, the master's alert about a
  disarmed peer when that wedge ends, and a disarmed host's own alert once
  it reads armed again; any other held alert is dropped once 15 minutes
  old unless raised again (checked every second, and again right before
  delivery). A one-off report (such as a cleared wedge) and a day-paced
  alert (such as a second pool master) count as sent only once delivered:
  they are not queued, and are raised again until delivered.
- `twinstor status` shows the partition view (for example ClientIsolated,
  Parked, PeerParked, Rejoining) with what to do, the peer's management
  reachability, the last withheld HA action, why an owed HA re-arm waits,
  and a warning when this host's local.db `ha_peers` lacks the peer.
  `twinstor doctor` reports `ha_peers` with its remedy.
- `twinstor status` no longer reads healthy on a second pool master or on a
  host left disarmed under the armed pool (views SecondMaster and
  DisarmedMember); in a test both hosts of a dual master read healthy.
- The partition view names the side that is cut off from its own client
  probe: when XHA keeps the cut-off host by host order, that host says its
  VMs are likely unreachable and its own network needs fixing, and the
  fenced host says its own network is fine and the peer is cut off. A host
  reads Parked only after a failed HA join, a host that stood its own storage
  down (and its peer) says so instead of naming an XHA restart, both hosts
  of a whole-switch hold show the hold, no view is shown while the
  management probes warm up after a daemon start, and a view must hold for
  about 30 s before it replaces another.
- While the peer's management address answers again but the probes have not
  confirmed it yet (after a cut is restored, or a peer reboots), and when a
  peer shown unreachable everywhere answers on replication again, the view
  reads Settling at once instead of naming a side cut off. A host armed for
  HA and out of the liveset reads Joining before its first failed HA join,
  and a confirmed park holds until the host joins, the peer's management
  address answers, or the host is released, instead of flapping with XAPI's
  join cycle. The Rejoining views no longer say the network was away.
- A host disarmed under the armed pool with its HA daemon stopped reads
  DisarmedMember (its own XAPI refuses logins with the armed-mismatch code;
  not asked on a pool whose HA was last read off), and the master reads
  PeerDisarmed, not healthy, while it sees the peer in that state.
- Advice to disable HA stays held while a host is held out of the pool even
  when the view reads Settling (a management link that answers now and
  then): the hold follows the park itself, not the text shown.
- A whole-switch hold keeps its status line for as long as it lasts.

### Configuration
- `[ha] rejoin_assist` (default on) governs the rejoin repairs (the
  stranded-master yield and reset, the returning-slave reconnect, the
  HA-deadlock exit, the masterless active rejoin, the dual-master yield, the
  self-unwedge, the HA-daemon revive and the second-master demote); setting
  `rejoin_assist = false` switches them off and keeps their detections and
  alerts.
- `[ha] readmission_assist` (default on) now governs only the re-admission
  recovery, whose two phases are also gated when they fire.
- `[ha] auto_resolve_peer_emergency` now also governs the re-arm of a host
  TwinStor itself disarmed (the recorded-disarm pool HA cycle): with it off,
  that host gets an alert asking for the cycle instead.

### Known limitations
- XHA still keeps the lowest-index host in a one-against-one tie, which can
  be the host that lost its network; that host's VMs then run where clients
  cannot reach them until the network returns.
- Arbitrated mode: the surviving host's frozen I/O is lifted only once the
  fenced host is back and replication has picked a direction, about 20 s
  after the fenced host reconnects. The whole freeze must end within the
  pool's HA timeout (90 s by default on arbitrated pools), or XHA still
  resets the survivor and both hosts reboot. The fix therefore only helps
  where the fenced host boots and reconnects in under about a minute. On
  the test hosts, back on the network about 50 to 55 s after the fence, the
  freeze lasted from 71 s to just over 90 s and the survivor was still
  reset in 4 runs of 15. A host that takes longer to boot, as most servers
  do, sees both hosts reboot as in 0.7.4. If the
  fenced host takes longer to come back than the HA statefile watchdog
  allows (about 105 s), the survivor can still be reset by that watchdog,
  and both hosts reboot.
- Arbitrated mode: the same freeze is not lifted when replication makes the
  frozen survivor the copy that receives the resync instead of the one that
  sends it; that case can still end the same way.
- Arbitrated mode: an isolated master that stands its storage down keeps
  answering as pool master until its network returns, so two masters answer
  during the hold; the second-master demote ends it after the release.
- Arbitrated mode: lifting the survivor's frozen I/O relies on DRBD
  refusing to make a Primary the resync target (its default `rr-conflict`
  policy); the generated resource file does not set that option itself.
- After a TwinStor re-enable whose call got no answer, pool HA reads on
  before it is certain; if an operator disables pool HA within the
  following settle period (5 minutes, longer while an HA task is pending
  or XAPI's task list cannot be read), TwinStor still takes the HA-off as
  its own and re-enables it.
- An operator's pool HA disable is read as TwinStor's, and TwinStor
  re-enables pool HA, when it lands between TwinStor's disable and its
  enable, during the 7 minutes TwinStor's own disable is pending, or up to 4
  minutes after TwinStor's own disable was last seen pending in XAPI.
- To keep pool HA off after TwinStor turned it off, delete
  /var/lib/twinstor/ha-rearm-obligation on the host that raised the alert:
  TwinStor then issues no further enable for it.
- The other limitations of 0.7.4 are unchanged. On fate-shared pools, the
  3 s ping timeout makes the heavy packet loss case rarer, not impossible;
  arbitrated pools are unchanged there.

### Upgrading
- Upgrade the two hosts back to back with `twinstor upgrade-apply`. No
  configuration change is needed: `[ha] rejoin_assist` is new and defaults
  on, `[ha] readmission_assist` keeps its default (on), and the
  configuration file is not rewritten.
- The DRBD resource file moves from configuration version 6 to 7. On each
  host, `twinstor upgrade-apply` regenerates it from the current template,
  keeps the old file beside it
  (`/etc/drbd.d/twinstor-<resource>.res.pre-regen`), and applies the new
  one live with `drbdadm adjust` before it restarts the daemon; replication
  stays connected. If the live apply is refused, the old file is put back
  and the upgrade goes on; `twinstor status` then shows a `config:` line,
  safe to leave until a maintenance window. The lines that can differ:
  - the configuration version line;
  - fate-shared pools: `ping-timeout 30;` (3 s) instead of
    `ping-timeout 5;` (arbitrated pools keep 5);
  - `c-fill-target` and `c-min-rate`, recomputed from the link speeds
    measured during the migration, as setup computes them: unchanged unless
    a speed reads differently from when the file was written. An arbitrated
    pool whose file was written before 0.7.4 and not regenerated since gets
    the sizing 0.7.4 introduced: the fill target from the direct cable, and
    the floor the lower of 80% of the cable and half the switched link
    (before, both came from the switched link);
  - in a file written before 0.7.4, comment lines (wording only).
- A 0.7.4 peer keeps its own behaviour until it is upgraded.

## [0.7.4] - 2026-10-29

A small fix release for 0.7.3. Upgrade both hosts.

### Fixed
- Arbitrated mode: setup sizes the resync from the direct cable, which
  carries it, instead of the switched network.
- `twinstor status` while a copy is being built shows the single iSCSI path
  as expected instead of degraded, and shows "no TwinStor SR yet" between
  the two hosts' setup steps instead of "XAPI did not answer". The
  install.sh warning about pending XCP-ng updates now says to apply them
  before running setup.
- The fence-peer handler no longer relies on a behaviour of `wait` that
  some bash 5.3 releases changed (XCP-ng's bash is not affected).

### Upgrading
- Upgrade the two hosts back to back with `twinstor upgrade-apply`. No
  configuration change. Existing arbitrated pools keep their resync
  settings until `twinstor regenerate-config`.

### Known limitations
- **Heavy packet loss between the hosts:** when the replication network
  keeps dropping a large share of its packets (20% or more, for minutes)
  without cutting the hosts apart, both hosts can still accept writes for a
  moment, and the last few writes of the host that loses are discarded; a
  VM that ran on it may need a filesystem check. An alert names the VMs
  concerned. In arbitrated mode this needs both the direct cable and the
  switched network to drop packets at once. (0.7.3 put the threshold at
  30%; further tests lost a few writes at 20%.)
- On a fate-shared pool, such a link can also leave both hosts stepped
  down, with nothing serving the SR until an operator picks the copy to
  keep; no acknowledged write is lost in that case. A link that keeps
  dropping packets is a hardware fault to fix (cable, optic, switch port).
- The other limitations of 0.7.3 are unchanged.

## [0.7.3] - 2026-10-28

A fix release for 0.7.2, from fault campaigns on both test pools (heavy
packet loss, both hosts yielding at once, disk failures, router outages)
and a fresh-install run of the setup wizard. Upgrade both hosts: the new
handling of a split where both hosts yield acts only when both run 0.7.3.

### Fixed
- **Heavy packet loss no longer makes two writers in most cases.** A
  replication link that keeps dropping packets without staying down made
  both hosts read the other as gone and accept writes, and the resolution
  then discarded one side's acknowledged writes. The fence-peer handler now:
  watches the peer for a few seconds before it survives (arbitrated
  non-keeper: DRBD port and iSCSI portal for 10 s; fate-shared freeze mode:
  the DRBD port for 6 s); freezes I/O at entry when DRBD dropped its
  fencing suspend during a flap; keeps the freeze when a newer disconnect
  overtook its verdict; lifts the freeze itself, and reports no fencing,
  when the pair is connected again before it answers, and stays until the
  link has held for 20 s. Some loss remains possible, see Known
  limitations.
- **When both hosts yield, one of them takes over.** Arbitrated: when both
  hosts froze with guests and every reconnect aborts, the keeper resumes on
  its copy once the peer attests it is frozen at the same generation, takes
  the replication link down until its pending writes complete, and the
  other host stops its guests and resyncs. Fate-shared: a host whose copy
  holds everything the other's has takes the win, also after a daemon
  restart or a refused discard; when neither copy holds the other's, the
  keeper takes it after 90 s, in two published steps so that never both
  do; a host whose peer's copy is Inconsistent takes it at once. A host
  that took the win keeps serving through the next fence-peer run. The
  freeze budgets are staggered so the two hosts no longer step down
  together.
- **The losing host of a split-brain cuts its own iSCSI target before it
  lifts its frozen I/O,** in both modes, so a write still queued there is
  never acknowledged from the copy that is discarded. Its teardown now
  releases only the backstore behind that cut and rebuilds the LUN in place
  at the next start: deleting the portal could hang in the kernel after a
  timed-out login, and the host then rebooted itself.
- **An iSCSI portal is no longer unreachable for about 15 minutes after a
  frozen login.** The stock firewall answered the portal's retransmits with
  ICMP, so its socket lingered and LIO accepted no login meanwhile. The
  daemon now keeps a rule that answers such segments with a TCP reset.
- **A disk failure on the pool master no longer makes the slave take the
  mastership.** The slave read the master's Diskless state as stale and
  ran its emergency master transition, which could run a VM on both hosts
  at once. In fate-shared mode a Diskless host also keeps its path through
  the peer's portal during a link drop, and it stops its own target only
  after the peer has been gone for 10 s, logging its own session out
  first.
- **Arbitrated mode: releasing a whole-switch hold no longer reboots the
  host.** The release restarted XHA while DRBD I/O was suspended, and the
  XHA watchdog reset the host about 105 s later. A host with no guest now
  waits for I/O and for its HA statefile, repairing the statefile link if
  needed, and alerts after 5 minutes; a host running guests re-arms at once
  as before.
- **Arbitrated mode: losing only the gateway no longer stands a host down
  when the peer still answers on the gateway network.** The isolated-slave
  and isolated-master stand-downs first ping the peer's address when it is
  on the gateway network. A router outage seen by both hosts still holds
  as a whole-switch outage.
- **The stuck-Primary recovery never tears down storage or reboots a host
  that runs guests.** It held frozen copies on repeated aborted reconnects
  alone; it now also needs DRBD's own refusal and no guest, and otherwise
  holds and alerts.
- **Pool HA is armed again after a reboot that disabled it.** A master
  rebooted (or whose toolstack restarted) after an emergency HA disarm came
  back with pool HA off and left its stopped guests halted.
- **Write cache on hardware RAID volumes and SAS disks.** The cache check
  only spoke ATA, so these read as unknown and the pair as degraded. RAID
  volumes are now left to their controller, and other SCSI disks are read
  and set through the kernel.
- **`twinstor uninstall` leaves no state behind** after a wipe: it empties
  `/var/lib/twinstor` and `/run/twinstor`, and removes the backup copies
  setup and upgrades make of their files. Without a wipe the state stays.
- **Setup never wipes a live pair.** A re-run on a pair whose SR was
  renamed read as an unfinished install, and a rebuild could promote an
  empty disk; a live pair is now detected by the recorded SR uuid, the
  target IQN, the name or DRBD, and is never offered a re-run. The checks
  run before setup writes anything.
- **The setup wizard never offers an NVMe multipath path node or a disk
  reached over iSCSI** as the backing device: both looked like empty
  disks (the first was a boot disk on one server, the second the other
  host's TwinStor volume after an interrupted setup).
- Setup changes nothing on the host before its confirmation (it corrected
  an initiator name LIO refuses while still planning). A local SR left by
  the installer is named when it holds the disks. A failure after setup
  started says what to do next and never leaves the service stopped.
- `twinstor status` and `twinstor doctor` end quietly when the reader of
  their output exits early (`twinstor status | grep -q healthy`) instead of
  panicking on the broken pipe.

### Changed
- **`twinstor setup` with flags asks for a typed confirmation** before it
  erases the backing device, and without a terminal refuses unless `--yes`
  is given. Add `--yes` to scripted setups.
- `twinstor setup` with flags runs the wizard's requirement checks (a pool
  of exactly two hosts stops it; other findings are warnings) and refuses a
  backing device the wizard would not offer, with the reason;
  `--force-device` overrides that. The device a host already uses is
  exempt.
- On the second host, setup refuses a missing or wrong `--chap-password`
  and a topology that differs from the first host's, before changing
  anything.
- The first host waits up to 30 minutes for the second one (it was 5)
  before it promotes alone.
- `install.sh` refuses XCP-ng versions other than 8.3 (overridable with
  `TWINSTOR_SKIP_PREFLIGHT=1`), gives up the update check after a minute
  without network, and stops with the list of missing packages when yum did
  not install them all.
- `twinstor status` on a host receiving its first copy reads degraded with
  the copy's progress instead of critical, unless its own target is open
  meanwhile; other degraded reasons are listed first.

### Added
- **VMs marked auto_poweron start again after a reboot of both hosts.**
  XCP-ng tries them once per host boot, before the pool is whole, and HA
  refuses those starts while it cannot keep its failover plan, so they
  stayed halted. Once after it boots, the pool master now starts the VMs
  marked `other-config:auto_poweron=true` (with the pool's flag set, as
  XCP-ng requires) that have stayed halted since the boot, once both hosts
  are enabled, live and in the HA liveset, both copies are UpToDate and
  the SR is plugged on both. It never starts a VM HA still protects, one
  that ran since the boot or one whose disks are marked suspect, and it
  raises an alert listing what it started. `[ha] complete_autostart =
  false` turns it off.
- **The setup wizard checks the requirements first** (two hosts in one
  pool, same updates, every SR plugged) and, on a host alone in its pool,
  offers to join it to the other host's pool. As with any pool join, that
  host's root password becomes the other host's.
- In arbitrated mode the wizard lists the NICs with their speed, offers
  only those fit for a direct cable, configures both ends, and refuses a
  link with a switch behind it (read from the bridge's forwarding table).
  The second host follows the first host's topology.
- The wizard can destroy an empty local SR that holds the disks (typed
  confirmation; an SR with virtual disks is never touched), checks the
  pasted CHAP password before anything is erased, recognises a setup that
  stopped part-way and offers to run it again, and prints the equivalent
  `twinstor setup` command before its confirmation.

### Upgrading
- Upgrade the two hosts back to back with `twinstor upgrade-apply`. While
  one host still runs 0.7.2, a split where both hosts yield ends as on
  0.7.2. No configuration change; the install replaces the fence-peer
  handler, and the daemon adds its firewall rule at start.
- Scripts that run `twinstor setup` with flags need `--yes`.
- After a reboot of both hosts, the pool master starts the VMs marked
  auto_poweron that are still halted (see Added). Remove the mark from a VM
  that must stay off, or set `[ha] complete_autostart = false`.

### Known limitations
- **Heavy packet loss between the hosts:** when the replication network
  keeps dropping a large share of its packets (30% or more, for minutes)
  without cutting the hosts apart, both hosts can still accept writes for a
  moment, and the last few writes of the host that loses are discarded; a
  VM that ran on it may need a filesystem check. An alert names the VMs
  concerned. In arbitrated mode this needs both the direct cable and the
  switched network to drop packets at once. DRBD applies a fence-peer
  answer at its next state change, which a link that flaps every second
  can turn against the freeze.
- When such loss makes both hosts yield while each runs VMs, neither takes
  over by itself, because each copy may hold writes the other lacks: the
  pool stops serving until an operator picks the copy to keep. An alert on
  each host gives the steps.
- Arbitrated mode: if the direct link's address or NIC disappears (not a
  cable pull), DRBD does not use the switched path either; the host that
  does not keep serving stays frozen until the address is back.
- Arbitrated mode: a switch isolation of the pool master that outlasts the
  XHA timeout can reboot both hosts. Fate-shared mode: a cut longer than
  about 60 s can end with XHA rebooting either host.
- The wizard's switch-port check cannot tell a dedicated switch with nothing
  else on it from a cable, and needs the Open vSwitch backend (the
  default). During the wizard's pool join the master's password is visible
  in the joining host's process list (`xe pool-join` takes it only on its
  command line).

## [0.7.2] - 2026-10-25

Follow-up release to 0.7.1: the pool default HA timeout, quieter and safer
uninstall, and plain log messages.

### Changed
- **`twinstor setup` sets the pool's default HA timeout** (pool
  `other-config:default_ha_timeout`) to the mode's value: 90 s arbitrated,
  120 s fate-shared. A bare `xe pool-ha-enable` without `ha-config:timeout`
  otherwise arms XHA at 60 s, too short for the mode. Setup records the value
  it found, and `twinstor uninstall` puts it back if nobody has changed the
  key since. `twinstor upgrade-apply` does the same once on existing pools
  (see Upgrading). `twinstor doctor` reports the setting and how to fix it.
- Log, alert and CLI messages use plain descriptions instead of internal
  scenario tags. The `scenario` field takes the values `peer_emergency`,
  `local_emergency_wedge`, `xha_join_deadlock`, `masterless_pool` and
  `ha_deadlock_exit`; `heal_event` names are unchanged. Update any log filter
  that matched the old tags.
- The alert raised when pool HA is left disarmed says which timeout a bare
  `xe pool-ha-enable` uses (the pool default, or 60 s if unset) instead of
  30 s.
- `twinstor uninstall` reports commands that fail as expected (HA already
  off, no iSCSI session, setup key already gone) on one line instead of as
  warnings, and says whether the SR forget that follows a failed destroy
  worked.
- The bundle ships the README instead of `INSTALL.md`. The user
  documentation is at https://docs.vates.tech/tech-preview/twinstor/.

### Fixed
- **`twinstor uninstall` could check the wrong SR for running VMs.** The
  recorded SR uuid (`/var/lib/twinstor/sr-uuid`) survived uninstall and
  setup, so after a reinstall the safety check could count the VMs of a
  deleted SR, find none, and go ahead. Uninstall now removes the record,
  setup drops a leftover one, and the check prefers the SR it can find in
  XAPI over a recorded uuid.
- **The config file is never readable by other users while it is written.**
  It holds the CHAP secret. `twinstor setup` and `twinstor replace-backing`
  now write it to a temporary file that already has its final mode (0600
  for a new config, the existing mode otherwise), sync it before the rename
  and sync the directory after, so a crash cannot leave an empty config.

### Upgrading
- `twinstor upgrade-apply` sets the pool's default HA timeout on a pool that
  has none: to the pool's `ha-config:timeout`, or the mode's value when
  there is none. A value already there is left alone, as is a pool where
  the key was removed after TwinStor set it. The setting is recorded the
  same way as by setup, so uninstall puts it back.

## [0.7.1] - 2026-10-23

First public release. A fix release for 0.7.0, from the fault campaigns run
on both test pools after its release. Upgrade both hosts: the fate-shared
freeze-mode fixes act only when both run 0.7.1.

### Fixed
- **Fate-shared freeze mode: a short cut of both hosts no longer leaves both
  down.** A cut of a few seconds, with a brief reconnect in the middle, could
  release the fencing freeze the next fence decision depended on; both hosts
  then stepped down and one stayed down until a daemon restart. Lifting a
  leftover suspend now waits for the connection to hold and never runs under
  a fencing freeze, and a frozen copy that the last handshake shows as behind
  its peer steps down at once.
- **Fate-shared freeze mode: after a long cut only the losing host offers its
  discard.** The I/O lift at the freeze budget starts a new DRBD generation,
  which made the host drop its yield and claim guests it had already
  stopped. The yield record now follows the generation across every resume
  the daemon issues, durably.
- **The fence-peer handler records its yield at once** instead of about 11 s
  late: `drbdadm suspend-io` applies within seconds but did not return before
  its timeout.
- **Arbitrated mode: a yielded copy that is behind its peer steps down about
  10 s after the cut ends, not 44 s.** The decision uses DRBD's own refusal to
  reconnect, read from the kernel log, and waits up to 180 s for XAPI and the
  storage layer so the guests are stopped cleanly.
- **Arbitrated mode: a frozen host keeps XAPI calls out of its loop for the
  first two minutes,** so a slow call cannot delay its decision.
- **The stale-serving-Primary demote fires again on long-running hosts,**
  whose full kernel ring buffer hid new refusal lines from the count.
- **A host disabled by the crash boundary is enabled again when it ends up
  serving alone** (the winner died after the convergence).
- **Pool HA resets keep their settings and their re-arm obligation:** the
  survivor's reset restores `ha-host-failures-to-tolerate`, a failed or timed
  out disable keeps the obligation, the re-arm watchdog waits while XAPI has
  an HA task pending, and the peer-emergency cooldown applies only after a
  successful disable.
- **The halted-VM backstop starts at most three VMs per scan.**
- The crash-boundary restart alert names the host each guest was started on;
  `twinstor doctor` detects arbitrated mode the way the daemon does;
  `twinstor uninstall` says what to run by hand when XAPI does not answer.

### Added
- A guest that lands on a host whose copy is frozen (a live migration or HA
  start during the split) is logged once
  (`heal_event="guest_arrived_while_frozen"`).

### Upgrading
- Upgrade the two hosts back to back with `twinstor upgrade-apply`. While
  one host still runs 0.7.0, a cut ends as on 0.7.0. No configuration change;
  the install replaces the fence-peer handler.

### Known limitations
- Arbitrated mode: a switch isolation of the pool master that outlasts the
  XHA timeout can reboot both hosts.
- Fate-shared mode: a cut longer than about 60 s can end with XHA rebooting
  either host.
- A guest whose disk handle the crash boundary had to close itself cannot
  start on that host until its datapath is released; the alert names the
  cleanup.

## Before 0.7.1

TwinStor was developed in a private repository from 0.1.0 (June 2026) to
0.7.0 (October 2026) and tested by early users on their own pools. The main
steps:

- **0.7.0:** fate-shared freeze mode on by default (no acknowledged write is
  lost at a fate-shared split); the crash boundary (the losing side stops its
  guests before its copy is discarded); `twinstor discard-and-resync`; every
  decision path identifiable from the logs.
- **0.6.x:** stand-down of an isolated non-master host in arbitrated mode;
  resync rate scaled to the link; automatic recovery from a stuck DRBD
  handshake; bounded status probes.
- **0.5.x:** split-brain winner chosen from DRBD's generation lineage instead
  of the pool role; Xen Orchestra advertisement through XAPI `other_config`;
  health-gated `twinstor upgrade-apply`.
- **0.4.x:** stand-down of an isolated pool master in arbitrated mode; XHA
  re-admission and dual-master recovery; `twinstor replace-backing` for disk
  replacement.
- **0.1.x to 0.3.x:** dual-primary DRBD 9 with LIO iSCSI and multipath; the
  setup wizard; fate-shared and arbitrated modes; write-cache handling on
  consumer drives; XHA integration; split-brain detection and resolution.
