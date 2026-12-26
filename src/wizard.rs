//! Interactive setup wizard, run when `twinstor setup` is invoked with no
//! arguments on a terminal. Every prompt has an Enter-through default so the
//! fast path is a handful of keystrokes, and the destructive step (wiping the
//! backing device) always requires an explicit confirmation that shows the
//! device's model, serial and size.

use std::io::{BufRead, IsTerminal, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::cmd::{cmd_output, run_cmd};
use crate::setup::{ARBITRATED_MODE_NOTE, SetupParams};

pub fn stdin_is_tty() -> bool {
    std::io::stdin().is_terminal()
}

/// Print the TwinStor wordmark shown at the top of the interactive wizard
/// (figlet "Standard" font). Raw string so the backslashes stay literal.
fn print_banner() {
    println!(
        r#"
 _____          _       ____  _
|_   _|_      _(_)_ __ / ___|| |_ ___  _ __
  | | \ \ /\ / / | '_ \\___ \| __/ _ \| '__|
  | |  \ V  V /| | | | |___) | || (_) | |
  |_|   \_/\_/ |_|_| |_|____/ \__\___/|_|
"#
    );
}

/// Ask a question; empty input returns the default (when there is one).
pub(crate) fn ask(question: &str, default: Option<&str>) -> Result<String> {
    match default {
        Some(d) if !d.is_empty() => print!("{question} [{d}]: "),
        _ => print!("{question}: "),
    }
    std::io::stdout().flush()?;
    let mut line = String::new();
    let read = std::io::stdin()
        .lock()
        .read_line(&mut line)
        .context("reading input")?;
    // End of input (Ctrl-D, a closed pipe): stop instead of looping on a
    // question that has no default.
    if read == 0 {
        println!();
        bail!("input closed; nothing more was changed");
    }
    let line = line.trim().to_string();
    if line.is_empty() {
        Ok(default.unwrap_or("").to_string())
    } else {
        Ok(line)
    }
}

pub fn ask_yes_no(question: &str, default_yes: bool) -> Result<bool> {
    let hint = if default_yes { "Y/n" } else { "y/N" };
    let answer = ask(&format!("{question} ({hint})"), Some(""))?;
    Ok(match answer.to_lowercase().as_str() {
        "" => default_yes,
        "y" | "yes" => true,
        _ => false,
    })
}

/// Prompt until a valid IP address is entered (no default).
fn ask_ip(question: &str) -> Result<IpAddr> {
    loop {
        match ask(question, None)?.parse() {
            Ok(ip) => return Ok(ip),
            Err(_) => println!("  not a valid IP address, try again"),
        }
    }
}

/// A selectable backing target: a whole raw disk, or a free partition that no
/// SR, mount, swap, or LVM volume group is using. On the system disk only a
/// partition explicitly labeled for TwinStor is eligible (`on_system`).
struct CandidateDisk {
    kernel: String,
    by_id: Option<PathBuf>,
    model: String,
    size_gb: u64,
    is_partition: bool,
    fstype: String,
    on_system: bool,
}

/// The disk hosting the root filesystem (its whole parent device).
fn system_disk() -> Option<String> {
    let mounts = std::fs::read_to_string("/proc/mounts").ok()?;
    let root_dev = mounts.lines().find_map(|l| {
        let mut f = l.split_whitespace();
        let dev = f.next()?;
        (f.next()? == "/").then(|| dev.trim_start_matches("/dev/").to_string())
    })?;
    // Map the partition to its parent disk (nvme0n1p3 to nvme0n1, sda2 to sda).
    for disk in std::fs::read_dir("/sys/block").ok()?.flatten() {
        let name = disk.file_name().to_string_lossy().to_string();
        if root_dev == name || (root_dev.starts_with(&name) && root_dev.len() > name.len()) {
            return Some(name);
        }
    }
    None
}

/// Best /dev/disk/by-id alias per canonical device (model+serial names first).
fn by_id_map() -> std::collections::HashMap<PathBuf, PathBuf> {
    let mut best: std::collections::HashMap<PathBuf, (u8, PathBuf)> = Default::default();
    if let Ok(entries) = std::fs::read_dir("/dev/disk/by-id") {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Ok(target) = std::fs::canonicalize(e.path()) else {
                continue;
            };
            let score = if name.starts_with("nvme-eui.") || name.starts_with("wwn-") {
                2
            } else if name.starts_with("nvme-")
                || name.starts_with("ata-")
                || name.starts_with("scsi-")
            {
                3
            } else {
                1
            };
            let entry = best.entry(target).or_insert((0, e.path()));
            if score > entry.0 {
                *entry = (score, e.path());
            }
        }
    }
    best.into_iter().map(|(k, (_, v))| (k, v)).collect()
}

/// Canonical device paths currently mounted or used as swap.
fn busy_sources() -> std::collections::HashSet<PathBuf> {
    let mut set = std::collections::HashSet::new();
    for (file, skip) in [("/proc/mounts", 0usize), ("/proc/swaps", 1)] {
        if let Ok(text) = std::fs::read_to_string(file) {
            for line in text.lines().skip(skip) {
                if let Some(dev) = line.split_whitespace().next()
                    && dev.starts_with("/dev/")
                    && let Ok(c) = std::fs::canonicalize(dev)
                {
                    set.insert(c);
                }
            }
        }
    }
    set
}

/// Canonical device paths that are LVM physical volumes (backing an SR or a
/// system volume group), which must never be offered.
fn lvm_pv_paths() -> std::collections::HashSet<PathBuf> {
    let mut set = std::collections::HashSet::new();
    if let Ok(out) = std::process::Command::new("pvs")
        .args(["--noheadings", "-o", "pv_name"])
        .output()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let dev = line.trim();
            if !dev.is_empty()
                && let Ok(c) = std::fs::canonicalize(dev)
            {
                set.insert(c);
            }
        }
    }
    set
}

/// Filesystem type per kernel device name (empty string when none), from one
/// lsblk call.
fn fstype_map() -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    if let Ok(out) = std::process::Command::new("lsblk")
        .args(["-rno", "NAME,FSTYPE"])
        .output()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut f = line.split_whitespace();
            if let Some(name) = f.next() {
                map.insert(name.to_string(), f.next().unwrap_or("").to_string());
            }
        }
    }
    map
}

/// Canonical device paths the operator has explicitly earmarked for TwinStor
/// via a GPT partition label starting with "twinstor". Only these are eligible
/// on the system disk, so its free space is never offered unless labeled
/// (e.g. `parted /dev/<systemdisk> mkpart twinstor-data ...`).
fn twinstor_labeled_parts() -> std::collections::HashSet<PathBuf> {
    let mut set = std::collections::HashSet::new();
    if let Ok(entries) = std::fs::read_dir("/dev/disk/by-partlabel") {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with("twinstor")
                && let Ok(c) = std::fs::canonicalize(e.path())
            {
                set.insert(c);
            }
        }
    }
    set
}

/// Kernel names of disks carrying an XCP-ng/XenServer install, detected by its
/// filesystem-label convention: a `root-<suffix>` partition alongside a
/// `boot-`/`swap-`/`logs-` sibling. Such a disk also carries the reserved
/// backup-root partition (an empty ~18 GB partition, same GPT type and no
/// filesystem, kept for upgrade/restore), which looks like free space, so its
/// partitions are treated like the running system disk's and never offered, leaving the backup partition untouched. Takes `lsblk -P`
/// pairs output (`NAME PKNAME LABEL`) so it is testable off-host.
fn parse_xcp_os_disks(pairs_output: &str) -> std::collections::HashSet<String> {
    let field = |line: &str, key: &str| -> Option<String> {
        let pat = format!("{key}=\"");
        let start = line.find(&pat)? + pat.len();
        let rest = &line[start..];
        rest.find('"').map(|end| rest[..end].to_string())
    };
    let mut by_disk: std::collections::HashMap<String, Vec<String>> = Default::default();
    for line in pairs_output.lines() {
        let Some(pk) = field(line, "PKNAME").filter(|s| !s.is_empty()) else {
            continue;
        };
        by_disk
            .entry(pk)
            .or_default()
            .push(field(line, "LABEL").unwrap_or_default().to_lowercase());
    }
    by_disk
        .into_iter()
        .filter_map(|(disk, labels)| {
            let has_root = labels.iter().any(|l| l.starts_with("root-"));
            let has_sibling = labels.iter().any(|l| {
                l.starts_with("boot-") || l.starts_with("swap-") || l.starts_with("logs-")
            });
            (has_root && has_sibling).then_some(disk)
        })
        .collect()
}

fn xcp_os_disks() -> std::collections::HashSet<String> {
    std::process::Command::new("lsblk")
        .args(["-P", "-n", "-o", "NAME,PKNAME,LABEL"])
        .output()
        .map(|o| parse_xcp_os_disks(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

/// A local SR occupying a block device, so its disk cannot be offered until the
/// operator frees it. `dev` is the device the SR sits on, `uuid` the SR uuid.
struct SrBlocker {
    dev: String,
    uuid: String,
    name: Option<String>,
}

/// Devices held by a local SR, as (device, sr-uuid): an EXT/file SR is mounted
/// at `/run/sr-mount/<uuid>`, an LVM SR's PV lives in a `VG_XenStorage-<uuid>`
/// volume group. Parses `/proc/mounts` and `pvs -o pv_name,vg_name` text so
/// it is testable off-host.
fn parse_sr_blockers(mounts: &str, pvs: &str) -> Vec<(String, String)> {
    // A device-mapper / multipath node, i.e. an iSCSI/FC-transported SR (the
    // TwinStor SR itself presents this way). Only SRs on a local disk block a
    // local disk, so these are not blockers.
    let is_dm = |dev: &str| {
        dev.starts_with("/dev/mapper/")
            || dev.starts_with("/dev/dm-")
            || dev.contains("/dm-name-")
            || dev.contains("/dm-uuid-")
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in mounts.lines() {
        let mut f = line.split_whitespace();
        let (Some(dev), Some(mp)) = (f.next(), f.next()) else {
            continue;
        };
        if let Some(rest) = mp.strip_prefix("/run/sr-mount/")
            && dev.starts_with("/dev/")
            && !is_dm(dev)
            && seen.insert(dev.to_string())
        {
            let uuid = rest.split('/').next().unwrap_or(rest).to_string();
            out.push((dev.to_string(), uuid));
        }
    }
    for line in pvs.lines() {
        let mut f = line.split_whitespace();
        let (Some(pv), Some(vg)) = (f.next(), f.next()) else {
            continue;
        };
        // LVM SRs live in VG_XenStorage-<uuid>; the EXT local SR (the XCP-ng
        // installer's default) in XSLocalEXT-<uuid>, whose filesystem is
        // mounted from a device-mapper node and so never shows above. Missing
        // it hid a tester's three data disks with no word on why.
        if let Some(uuid) = vg
            .strip_prefix("VG_XenStorage-")
            .or_else(|| vg.strip_prefix("XSLocalEXT-"))
            && !is_dm(pv)
            && seen.insert(pv.to_string())
        {
            out.push((pv.to_string(), uuid.to_string()));
        }
    }
    out
}

fn local_sr_blockers() -> Vec<SrBlocker> {
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    let pvs = std::process::Command::new("pvs")
        .args(["--noheadings", "-o", "pv_name,vg_name"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    parse_sr_blockers(&mounts, &pvs)
        .into_iter()
        .map(|(dev, uuid)| {
            let name = std::process::Command::new("xe")
                .args([
                    "sr-param-get",
                    &format!("uuid={uuid}"),
                    "param-name=name-label",
                ])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty());
            SrBlocker { dev, uuid, name }
        })
        .collect()
}

/// The local SRs holding disks, grouped: (uuid, name, devices), in first-seen
/// order.
fn group_blockers(blockers: &[SrBlocker]) -> Vec<(String, Option<String>, Vec<String>)> {
    let mut out: Vec<(String, Option<String>, Vec<String>)> = Vec::new();
    for b in blockers {
        match out.iter_mut().find(|(u, _, _)| *u == b.uuid) {
            Some((_, _, devs)) => devs.push(b.dev.clone()),
            None => out.push((b.uuid.clone(), b.name.clone(), vec![b.dev.clone()])),
        }
    }
    out
}

/// What the wizard knows about a local SR before offering to destroy it.
#[derive(Debug, Default)]
struct SrFacts {
    /// XAPI knows this SR (an old volume group from before a reinstall is
    /// not one).
    known: bool,
    shared: bool,
    sr_type: String,
    /// Hosts with a PBD for this SR.
    pbd_hosts: Vec<String>,
    /// None when the list could not be read.
    vdis: Option<usize>,
    /// Files in an EXT SR's mount that are not virtual disks (ISOs,
    /// backups); None when the mount could not be read.
    other_files: Option<Vec<String>>,
    /// A partition of the system disk would have to be labelled to be
    /// offered, and that disk has no GPT label.
    os_disk_not_gpt: bool,
}

/// Why the wizard must not destroy this SR, or None when it may offer to:
/// a local SR (ext or lvm, not shared, attached to this host only) that
/// XAPI knows, holding no virtual disk and, for ext, no other file.
fn destroy_refusal(f: &SrFacts, this_host: &str) -> Option<String> {
    if !f.known {
        return Some("XAPI does not know this SR".into());
    }
    if f.shared || !matches!(f.sr_type.as_str(), "ext" | "lvm") {
        return Some(format!(
            "it is not a local disk SR (type {}, shared {})",
            f.sr_type, f.shared
        ));
    }
    if f.pbd_hosts.iter().any(|h| h != this_host) {
        return Some("another host has it attached".into());
    }
    match f.vdis {
        None => return Some("its virtual disks could not be listed".into()),
        Some(n) if n > 0 => return Some(format!("it holds {n} virtual disk(s)")),
        Some(_) => {}
    }
    if f.sr_type == "ext" {
        match &f.other_files {
            None => return Some("its content could not be read (is it plugged here?)".into()),
            Some(files) if !files.is_empty() => {
                return Some(format!("it holds other files: {}", files.join(", ")));
            }
            Some(_) => {}
        }
    }
    if f.os_disk_not_gpt {
        return Some(
            "it sits on the system disk, which has no GPT label, so the freed partition \
             could not be labelled for TwinStor"
                .into(),
        );
    }
    None
}

async fn xe_param(class: &str, uuid: &str, param: &str) -> Option<String> {
    cmd_output(
        "xe",
        &[
            &format!("{class}-param-get"),
            &format!("uuid={uuid}"),
            &format!("param-name={param}"),
        ],
    )
    .await
    .ok()
    .map(|s| s.trim().to_string())
}

async fn sr_vdi_count(uuid: &str) -> Option<usize> {
    let v = cmd_output("xe", &["vdi-list", &format!("sr-uuid={uuid}"), "--minimal"])
        .await
        .ok()?;
    Some(v.split(',').filter(|s| !s.trim().is_empty()).count())
}

/// The facts behind `destroy_refusal` for one SR occupying `devs`.
async fn sr_facts(uuid: &str, devs: &[String]) -> SrFacts {
    let Some(sr_type) = xe_param("sr", uuid, "type").await else {
        return SrFacts::default();
    };
    let pbd_hosts = cmd_output(
        "xe",
        &[
            "pbd-list",
            &format!("sr-uuid={uuid}"),
            "params=host-uuid",
            "--minimal",
        ],
    )
    .await
    .unwrap_or_default()
    .split(',')
    .map(|h| h.trim().to_string())
    .filter(|h| !h.is_empty())
    .collect();
    let other_files = std::fs::read_dir(format!("/run/sr-mount/{uuid}"))
        .ok()
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| !n.ends_with(".vhd") && n != "lost+found")
                .collect()
        });
    let os = system_disk();
    let xcp = xcp_os_disks();
    let mut os_disk_not_gpt = false;
    for dev in devs {
        let Ok(canon) = std::fs::canonicalize(dev) else {
            continue;
        };
        let kname = canon
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        if let Some((disk, _)) = partition_of(&kname)
            && (os.as_deref() == Some(disk.as_str()) || xcp.contains(&disk))
        {
            let pt = cmd_output("lsblk", &["-dno", "PTTYPE", &format!("/dev/{disk}")])
                .await
                .unwrap_or_default();
            os_disk_not_gpt |= pt.trim() != "gpt";
        }
    }
    SrFacts {
        known: true,
        shared: xe_param("sr", uuid, "shared").await.as_deref() == Some("true"),
        sr_type,
        pbd_hosts,
        vdis: sr_vdi_count(uuid).await,
        other_files,
        os_disk_not_gpt,
    }
}

/// Offer to destroy each local SR that holds disks but no virtual disk (the
/// installer's default local SR on the data disks, never used), after a typed
/// confirmation. An SR with virtual disks is never touched: the note that
/// follows says how to free it by hand. `true` when one was destroyed (the
/// caller scans the disks again).
async fn offer_to_free_empty_local_srs(blockers: &[SrBlocker]) -> Result<bool> {
    let Some((this_host, _)) = two_host_pool().await else {
        return Ok(false);
    };
    let mut freed = false;
    for (uuid, name, devs) in group_blockers(blockers) {
        let label = name.map(|n| format!("\"{n}\" ")).unwrap_or_default();
        if let Some(why) = destroy_refusal(&sr_facts(&uuid, &devs).await, &this_host) {
            // An SR holding virtual disks is the note's business; say why
            // any other one is not offered.
            if !why.starts_with("it holds") || why.contains("other files") {
                println!(
                    "\n{}",
                    crate::render::wrap_after(
                        "",
                        &format!("The SR {label}({uuid}) is not offered for destruction: {why}.")
                    )
                );
            }
            continue;
        }
        println!(
            "\nThe local SR {label}({uuid}) holds no virtual disk and occupies {}.",
            devs.iter()
                .map(|d| kernel_dev(d))
                .collect::<Vec<_>>()
                .join(", ")
        );
        println!(
            "It holds nothing else and only this host uses it: destroying it frees these \
             disks for TwinStor."
        );
        let confirm = ask(
            "Type 'destroy' to destroy this SR now (anything else keeps it)",
            None,
        )?;
        if !confirm.eq_ignore_ascii_case("destroy") {
            println!("Kept.");
            continue;
        }
        // The prompt may have waited a long time: a VM may have been created
        // on it since (the local SR is often the pool's default SR).
        if sr_vdi_count(&uuid).await != Some(0) {
            println!("  it holds a virtual disk now; kept.");
            continue;
        }
        let pbd = cmd_output(
            "xe",
            &[
                "pbd-list",
                &format!("sr-uuid={uuid}"),
                &format!("host-uuid={this_host}"),
                "--minimal",
            ],
        )
        .await
        .unwrap_or_default();
        let pbd = pbd.trim();
        if !pbd.is_empty()
            && let Err(e) = run_cmd("xe", &["pbd-unplug", &format!("uuid={pbd}")]).await
        {
            println!("  could not unplug it ({e}); kept. Free it by hand as described below.");
            continue;
        }
        match run_cmd("xe", &["sr-destroy", &format!("uuid={uuid}")]).await {
            Ok(()) => {
                println!("  destroyed.");
                freed = true;
                for dev in &devs {
                    label_freed_os_partition(dev).await;
                }
            }
            Err(e) => {
                // Plug it back so the host is left as it was.
                let replugged = pbd.is_empty()
                    || run_cmd("xe", &["pbd-plug", &format!("uuid={pbd}")])
                        .await
                        .is_ok();
                if replugged {
                    println!(
                        "  could not destroy it ({e}); left as it was. Free it by hand as described below."
                    );
                } else {
                    println!(
                        "  could not destroy it ({e}), and plugging it back failed too: run \
                         xe pbd-plug uuid={pbd}, then free it by hand as described below."
                    );
                }
            }
        }
    }
    if freed {
        let _ = run_cmd("udevadm", &["settle"]).await;
    }
    Ok(freed)
}

/// `/dev/sda4` for a `/dev/disk/by-id/...` alias: the name operators know.
fn kernel_dev(dev: &str) -> String {
    std::fs::canonicalize(dev)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| dev.to_string())
}

/// The parent disk and partition number of a partition, from sysfs
/// (`sda4` -> `("sda", 4)`). None for a whole disk.
fn partition_of(kname: &str) -> Option<(String, u32)> {
    let sys = std::fs::canonicalize(format!("/sys/class/block/{kname}")).ok()?;
    let num = std::fs::read_to_string(sys.join("partition"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let parent = sys.parent()?.file_name()?.to_string_lossy().to_string();
    Some((parent, num))
}

/// A partition of the system disk (or of another disk holding an XCP-ng
/// install) is offered only when labelled for TwinStor. When the wizard has
/// just destroyed the local SR on such a partition, that partition is known to
/// be the SR's and nothing else's, so label it: otherwise the destroy frees
/// nothing the wizard can use (the installer's default layout on a
/// single-disk host).
async fn label_freed_os_partition(dev: &str) {
    let Ok(canon) = std::fs::canonicalize(dev) else {
        return;
    };
    let kname = canon
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let Some((disk, num)) = partition_of(&kname) else {
        return;
    };
    if system_disk().as_deref() != Some(disk.as_str()) && !xcp_os_disks().contains(&disk) {
        return;
    }
    let disk_dev = format!("/dev/{disk}");
    match run_cmd(
        "sgdisk",
        &["-c", &format!("{num}:twinstor-data"), &disk_dev],
    )
    .await
    {
        Ok(()) => {
            let _ = run_cmd("partprobe", &[&disk_dev]).await;
            // partprobe may refuse a disk with mounted partitions: ask udev to
            // re-read this partition so its by-partlabel link appears.
            let _ = run_cmd(
                "udevadm",
                &["trigger", "--action=change", &format!("/dev/{kname}")],
            )
            .await;
            let _ = run_cmd("udevadm", &["settle"]).await;
            println!("  labelled /dev/{kname} (on the system disk) for TwinStor.");
        }
        Err(e) => println!(
            "  /dev/{kname} is on the system disk, so it is offered only once labelled \
             for TwinStor, and labelling failed ({e}). Run\n    \
             sgdisk -c {num}:twinstor-data {disk_dev}\n  then run setup again."
        ),
    }
}

/// Operator guidance explaining why an SR-backed disk is not offered and how to
/// free it, or None when nothing is blocked. Destroy frees the space (on the
/// system disk it must then be labelled); forget alone leaves LVM/filesystem
/// signatures that still block it.
fn sr_blocker_note(blockers: &[SrBlocker]) -> Option<String> {
    if blockers.is_empty() {
        return None;
    }
    let mut s = String::from("Some devices are not offered because a local SR is using them:\n");
    for b in blockers {
        let label = b
            .name
            .as_deref()
            .map(|n| format!(" \"{n}\""))
            .unwrap_or_default();
        // No name from XAPI: XAPI does not list the SR, only its LVM label
        // is left on the disk (the TwinStor SR after `uninstall --keep-data`,
        // or any forgotten SR). The xe commands below cannot reach it.
        let line = if b.name.is_none() {
            format!(
                "{} carries the LVM label of an SR that XAPI does not list (uuid {}), such as \
                 the TwinStor SR left on its disk by `twinstor uninstall --keep-data`",
                kernel_dev(&b.dev),
                b.uuid
            )
        } else {
            format!(
                "{} is used by local SR{} (uuid {})",
                kernel_dev(&b.dev),
                label,
                b.uuid
            )
        };
        s.push_str(&crate::render::wrap_prefixed("  - ", 4, 4, &line));
        s.push('\n');
    }
    if let Some(b) = blockers.iter().find(|b| b.name.is_none()) {
        s.push_str(&format!(
            "An SR that XAPI does not list holds no live disk any more: once its data is no\n\
             longer needed, clear it with\n\
             \x20   vgchange -an VG_XenStorage-{}; wipefs -a {}\n",
            b.uuid,
            kernel_dev(&b.dev)
        ));
    }
    s.push_str(
        "To reuse such a disk for TwinStor, free it on this node first:\n\
        \x20 - destroy the SR and its data:  xe sr-destroy uuid=<uuid>\n\
        \x20   (detach it first if needed:   xe pbd-unplug uuid=<pbd>)\n\
        \x20 - or keep the data: xe sr-forget uuid=<uuid>, then wipe the leftover\n\
        \x20   LVM/filesystem signatures (wipefs -a / pvremove) before re-running.\n\
        Destroying frees the space; forgetting alone leaves signatures that still\n\
        block it. A freed partition of the system disk is offered only once\n\
        labelled: sgdisk -c <partition number>:twinstor-data /dev/<disk>",
    );
    Some(s)
}

/// Kernel block-device names that are virtual or frontend layers, never a raw
/// backing target: loop/ram/zram/nbd, the dm/drbd/sr device-mapper stacks, td*
/// XCP-ng tapdisk frontends (live VM disks) and xvd* guest block frontends.
/// Software RAID (md*) is absent on purpose: an idle array is a valid backing
/// device, and its member disks are excluded by the holders check instead.
fn is_virtual_device(name: &str) -> bool {
    const VIRTUAL: [&str; 9] = [
        "loop", "ram", "dm-", "drbd", "sr", "zram", "nbd", "td", "xvd",
    ];
    VIRTUAL.iter().any(|p| name.starts_with(p))
}

/// An NVMe controller path node (`nvme<subsys>c<ctrl>n<ns>`): with native
/// NVMe multipath the kernel lists one per path in `/sys/block`, hidden,
/// beside the namespace head (`nvme0n1`) that carries the partitions and the
/// filesystems. The path node shows no partition of its own and a name that
/// is not the system disk's, so it read as an empty whole disk: a tester's
/// wizard offered the XCP-ng boot disk (a Dell BOSS-N1) this way.
fn is_nvme_path_node(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("nvme") else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let Some((subsys, rest)) = rest.split_once('c') else {
        return false;
    };
    let Some((ctrl, ns)) = rest.split_once('n') else {
        return false;
    };
    digits(subsys) && digits(ctrl) && digits(ns)
}

/// A `/sys/block` entry the kernel hides (`hidden` = 1: an NVMe multipath
/// path node, see `is_nvme_path_node`, which also covers kernels without the
/// attribute). Never a backing target: the device it is a path to is listed
/// under its own name.
/// A disk reached over the network: an iSCSI LUN sits under a `session<N>`
/// node of its sysfs path. TwinStor's own LUN is one, and so is any array's;
/// none is a local backing device. Takes the resolved `/sys/block/<name>`.
fn is_network_disk_path(resolved: &str) -> bool {
    resolved.split('/').any(|c| {
        c.strip_prefix("session")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn is_network_disk(sys_path: &std::path::Path) -> bool {
    std::fs::canonicalize(sys_path)
        .map(|p| is_network_disk_path(&p.to_string_lossy()))
        .unwrap_or(false)
}

fn is_hidden_block(name: &str, sys_path: &std::path::Path) -> bool {
    is_nvme_path_node(name)
        || std::fs::read_to_string(sys_path.join("hidden")).is_ok_and(|h| h.trim() == "1")
}

/// Candidate backing targets: whole free disks and free partitions on data
/// disks. Partitions of an OS disk (the running system disk, or a dormant
/// XCP-ng install disk, see `parse_xcp_os_disks`) are excluded, because the
/// backup-root partition looks the same as a free one (same GPT type, no
/// filesystem). The exception is a partition the operator labeled for
/// TwinStor, which is the safe way to use OS-disk free space. Anything
/// mounted, used as swap, an LVM PV (SR or system VG), or with a holder
/// stacked on it is skipped as in use.
fn candidate_disks() -> Vec<CandidateDisk> {
    let system = system_disk();
    let os_disks = xcp_os_disks();
    let ids = by_id_map();
    let busy = busy_sources();
    let pvs = lvm_pv_paths();
    let fstypes = fstype_map();
    let labeled = twinstor_labeled_parts();
    let mut out = Vec::new();

    // Minimum size for a partition to be worth offering (whole disks are always
    // listed). Filters tiny leftover partitions out of the list.
    const MIN_PART_GB: u64 = 1;

    let consider = |name: &str,
                    sys_path: &std::path::Path,
                    model: &str,
                    is_partition: bool,
                    on_system: bool,
                    out: &mut Vec<CandidateDisk>| {
        let dev = PathBuf::from(format!("/dev/{name}"));
        let canon = std::fs::canonicalize(&dev).unwrap_or_else(|_| dev.clone());
        if busy.contains(&canon) || pvs.contains(&canon) {
            return; // mounted, swap, or an LVM PV (SR / system VG)
        }
        let has_holders = std::fs::read_dir(sys_path.join("holders"))
            .map(|mut d| d.next().is_some())
            .unwrap_or(false);
        if has_holders {
            return; // DRBD, multipath, dm-crypt, md, ... stacked on it
        }
        let sectors: u64 = std::fs::read_to_string(sys_path.join("size"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        if sectors == 0 {
            return;
        }
        let size_gb = sectors * 512 / 1_000_000_000;
        if is_partition && size_gb < MIN_PART_GB {
            return;
        }
        out.push(CandidateDisk {
            kernel: name.to_string(),
            by_id: ids.get(&canon).cloned(),
            model: model.to_string(),
            size_gb,
            is_partition,
            fstype: fstypes.get(name).cloned().unwrap_or_default(),
            on_system,
        });
    };

    let Ok(entries) = std::fs::read_dir("/sys/block") else {
        return out;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if is_virtual_device(&name)
            || is_hidden_block(&name, &e.path())
            || is_network_disk(&e.path())
        {
            continue;
        }
        // The running system disk or a dormant XCP-ng install disk: its
        // partitions (including the reserved backup-root) are never auto-offered.
        let is_system = Some(&name) == system.as_ref() || os_disks.contains(&name);
        let model = std::fs::read_to_string(e.path().join("device/model"))
            .map(|m| m.trim().to_string())
            .unwrap_or_default();
        // Partitions of this disk are subdirs that carry a `partition` file.
        let parts: Vec<(String, PathBuf)> = std::fs::read_dir(e.path())
            .map(|d| {
                d.flatten()
                    .filter(|c| c.path().join("partition").exists())
                    .map(|c| (c.file_name().to_string_lossy().to_string(), c.path()))
                    .collect()
            })
            .unwrap_or_default();
        if parts.is_empty() {
            // Whole raw disk with no partition table. Never an OS disk (which
            // always has partitions, so this branch is non-system).
            if !is_system {
                consider(&name, &e.path(), &model, false, false, &mut out);
            }
        } else {
            // Offer the free partitions, not the disk as a whole. On the system
            // disk, only a partition the operator explicitly labeled for
            // TwinStor is eligible.
            for (pname, ppath) in parts {
                if is_system {
                    let canon = std::fs::canonicalize(format!("/dev/{pname}")).ok();
                    if !canon.map(|c| labeled.contains(&c)).unwrap_or(false) {
                        continue;
                    }
                }
                consider(&pname, &ppath, &model, true, is_system, &mut out);
            }
        }
    }
    out.sort_by_key(|d| std::cmp::Reverse(d.size_gb));
    out
}

/// What setup knows about a device given with `--backing-device`, to tell
/// why the wizard would not offer it.
#[derive(Debug, Default)]
struct DeviceFacts {
    /// The wizard's list offers it.
    offered: bool,
    /// Mounted, or used as swap.
    busy: bool,
    /// A local SR sits on it (its name, or its uuid).
    sr: Option<String>,
    lvm_pv: bool,
    /// Something is stacked on it (DRBD, multipath, md, device-mapper).
    holders: bool,
    /// A partition of the system disk or of a dormant XCP-ng install disk
    /// that is not labelled for TwinStor.
    on_os_disk: bool,
    /// A whole disk that carries a partition table.
    has_partitions: bool,
}

/// Why setup refuses a device the wizard would not offer, or None when the
/// wizard would offer it. Free of I/O so it can be unit-tested.
fn device_refusal(f: &DeviceFacts) -> Option<String> {
    if f.offered {
        return None;
    }
    Some(if f.busy {
        "it is mounted or used as swap".to_string()
    } else if let Some(sr) = &f.sr {
        format!("it holds the local SR \"{sr}\"")
    } else if f.lvm_pv {
        "it is an LVM physical volume (an SR or a volume group uses it)".to_string()
    } else if f.holders {
        "something is stacked on it (DRBD, multipath, md RAID or LVM)".to_string()
    } else if f.on_os_disk {
        "it is on the system disk (there, only a partition labelled for TwinStor is used)"
            .to_string()
    } else if f.has_partitions {
        "it has partitions: give one of them, or clear the partition table first (wipefs -a)"
            .to_string()
    } else {
        "it is not a free local disk or partition (too small, or not a local block device)"
            .to_string()
    })
}

/// The `/sys/class/block` directory of a canonical `/dev/<name>` path.
fn sys_block(canon: &Path) -> Option<PathBuf> {
    let name = canon.file_name()?.to_string_lossy().to_string();
    Some(PathBuf::from(format!("/sys/class/block/{name}")))
}

/// Why `dev` is not a device the wizard would offer as the backing device,
/// or None when it is. A device that cannot be resolved is left to setup's
/// own existence check.
pub(crate) fn backing_device_refusal(dev: &Path) -> Option<String> {
    let canon = std::fs::canonicalize(dev).ok()?;
    let offered = candidate_disks()
        .iter()
        .any(|d| std::fs::canonicalize(format!("/dev/{}", d.kernel)).is_ok_and(|c| c == canon));
    let sys = sys_block(&canon)?;
    let is_partition = sys.join("partition").exists();
    let has_children = |p: &Path| {
        std::fs::read_dir(p)
            .map(|d| d.flatten().any(|c| c.path().join("partition").exists()))
            .unwrap_or(false)
    };
    // The whole disk a partition belongs to: its parent directory in sysfs.
    let parent = if is_partition {
        std::fs::canonicalize(&sys).ok().and_then(|p| {
            p.parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().to_string())
        })
    } else {
        None
    };
    let os_disks = xcp_os_disks();
    let system = system_disk();
    let facts = DeviceFacts {
        offered,
        busy: busy_sources().contains(&canon),
        sr: local_sr_blockers()
            .into_iter()
            .find(|b| std::fs::canonicalize(&b.dev).is_ok_and(|c| c == canon))
            .map(|b| b.name.unwrap_or(b.uuid)),
        lvm_pv: lvm_pv_paths().contains(&canon),
        holders: std::fs::read_dir(sys.join("holders"))
            .map(|mut d| d.next().is_some())
            .unwrap_or(false),
        on_os_disk: parent
            .as_ref()
            .is_some_and(|p| os_disks.contains(p) || system.as_ref() == Some(p)),
        has_partitions: !is_partition && has_children(&sys),
    };
    device_refusal(&facts)
}

/// "/dev/sdb, 1920 GB, PERC H755N" for the confirmation prompt.
pub(crate) fn describe_device(dev: &Path) -> String {
    let Ok(canon) = std::fs::canonicalize(dev) else {
        return dev.display().to_string();
    };
    let mut parts = vec![canon.display().to_string()];
    if let Some(sys) = sys_block(&canon) {
        if let Some(gb) = std::fs::read_to_string(sys.join("size"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|sectors| sectors * 512 / 1_000_000_000)
        {
            parts.push(format!("{gb} GB"));
        }
        let model_dir = if sys.join("partition").exists() {
            sys.join("../device")
        } else {
            sys.join("device")
        };
        if let Ok(m) = std::fs::read_to_string(model_dir.join("model"))
            && !m.trim().is_empty()
        {
            parts.push(m.trim().to_string());
        }
    }
    parts.join(", ")
}

/// Parse `parted -m <dev> unit B print free` machine output into the
/// unallocated ("free") regions as (start, end, size) byte triples, largest
/// first. Each machine line is `num:start:end:size:fs:name:flags;`; a free
/// region carries `free` in the filesystem field. Partition and device-header
/// lines never match, so they are dropped.
fn parse_free_regions(machine_output: &str) -> Vec<(u64, u64, u64)> {
    let mut regions: Vec<(u64, u64, u64)> = machine_output
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.trim_end_matches(';').split(':').collect();
            if f.len() >= 5 && f[4].starts_with("free") {
                let p = |s: &str| s.trim_end_matches('B').parse::<u64>().ok();
                if let (Some(s), Some(e), Some(sz)) = (p(f[1]), p(f[2]), p(f[3])) {
                    return Some((s, e, sz));
                }
            }
            None
        })
        .collect();
    regions.sort_by_key(|r| std::cmp::Reverse(r.2));
    regions
}

/// The largest unallocated region on the system disk, as
/// (disk, start_byte, end_byte, size_byte), or None when there is no system
/// disk, parted is unavailable, or the biggest gap is too small to bother with.
///
/// This is the single-disk edge install where local storage was skipped at
/// install time: a large unpartitioned tail sits on the system disk but
/// `candidate_disks()` offers nothing (the system disk is never auto-eligible).
/// The wizard offers to carve a backing partition from this region.
fn system_disk_free_region() -> Option<(String, u64, u64, u64)> {
    // Below this a "free" gap is GPT alignment slack, not usable storage.
    const MIN_FREE_GB: u64 = 10;
    let disk = system_disk()?;
    let out = std::process::Command::new("parted")
        .args([
            "-s",
            "-m",
            &format!("/dev/{disk}"),
            "unit",
            "B",
            "print",
            "free",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let (start, end, size) = parse_free_regions(&String::from_utf8_lossy(&out.stdout))
        .into_iter()
        .next()?;
    if size / 1_000_000_000 < MIN_FREE_GB {
        return None;
    }
    Some((disk, start, end, size))
}

/// A network both hosts share, as a candidate for DRBD replication + iSCSI.
struct PeerNetwork {
    name: String,
    vlan: i32, // -1 = untagged
    local_ip: IpAddr,
    peer_ip: IpAddr,
    is_management: bool,
    /// A /30 or /31 netmask: a strong hint this is a point-to-point link (a
    /// likely back-to-back direct link) rather than a switched subnet.
    point_to_point: bool,
    /// This host's device on the network, and the peer's PIF on it: what the
    /// bridge's forwarding table is read with.
    device: String,
    peer_pif: String,
}

fn vlan_label(vlan: i32) -> String {
    if vlan < 0 {
        "untagged".to_string()
    } else {
        format!("VLAN {vlan}")
    }
}

/// This host's uuid plus the peer's uuid, only for a pool of exactly two hosts
/// (the supported TwinStor topology).
async fn two_host_pool() -> Option<(String, String)> {
    let my_hostname = hostname::get().ok()?.to_string_lossy().to_string();
    let uuids = cmd_output("xe", &["host-list", "--minimal"]).await.ok()?;
    let mut this_uuid = None;
    let mut peer_uuid = None;
    let mut others = 0;
    for uuid in uuids.split(',').map(str::trim).filter(|u| !u.is_empty()) {
        let name = cmd_output(
            "xe",
            &[
                "host-param-get",
                &format!("uuid={uuid}"),
                "param-name=hostname",
            ],
        )
        .await
        .ok()?;
        if name.trim() == my_hostname {
            this_uuid = Some(uuid.to_string());
        } else {
            others += 1;
            peer_uuid = Some(uuid.to_string());
        }
    }
    match (this_uuid, peer_uuid) {
        (Some(t), Some(p)) if others == 1 => Some((t, p)),
        _ => None,
    }
}

/// The other host's hostname, for messages ("paste the password <name>
/// printed"); None when the pool cannot be read.
async fn peer_host_name() -> Option<String> {
    let (_, peer) = two_host_pool().await?;
    cmd_output(
        "xe",
        &[
            "host-param-get",
            &format!("uuid={peer}"),
            "param-name=hostname",
        ],
    )
    .await
    .ok()
    .map(|n| n.trim().to_string())
    .filter(|n| !n.is_empty())
}

/// Ask for the CHAP password on the second node until the paste is plausible:
/// never empty (Enter would generate a new password that the first node's
/// target refuses at the very end), and equal to the first node's when it
/// published a check value.
fn ask_second_node_chap(peer: &str, check: Option<&str>) -> Result<String> {
    use crate::setup::{ChapVerdict, chap_verdict, normalize_chap_paste};
    loop {
        // Not echoed: a password on screen ends up in scrollback, screen
        // captures and recordings of the session.
        let raw = crate::pool_join::ask_secret(&format!(
            "CHAP password (paste the one {peer} printed; not shown)"
        ))?;
        let pw = normalize_chap_paste(&raw);
        if pw.is_empty() {
            println!(
                "  Paste the CHAP password that {peer} printed (it is required on this host)."
            );
            continue;
        }
        if chap_verdict(&pw, check) == ChapVerdict::Differs {
            println!(
                "  This is not the password {peer} printed. Paste it again (it is also in\n\
                 \x20 /etc/twinstor/twinstor.toml on {peer}, key chap_password)."
            );
            continue;
        }
        return Ok(pw);
    }
}

/// Whether the peer's DRBD port is already accepting connections, i.e. it ran
/// setup first and is waiting for this node. One short TCP probe on the default
/// DRBD port; any failure (port closed, peer unreachable, custom port) returns
/// false so the wizard proceeds on the normal first-node path. Used only to
/// reassure the operator that this run is the second node.
async fn peer_drbd_listening(peer_ip: IpAddr) -> bool {
    matches!(
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            tokio::net::TcpStream::connect(format!("{peer_ip}:7789")),
        )
        .await,
        Ok(Ok(_))
    )
}

/// Whether `detect_peer_networks` finds the other host on some network.
pub(crate) async fn shares_a_network_with_peer() -> bool {
    !detect_peer_networks().await.is_empty()
}

/// Networks where both hosts have an IPv4 PIF: the candidates that can carry
/// replication and iSCSI. Includes VLAN networks (a dedicated storage VLAN over
/// the same NIC), so the operator can keep DRBD off the management network.
async fn detect_peer_networks() -> Vec<PeerNetwork> {
    let Some((this_uuid, peer_uuid)) = two_host_pool().await else {
        return vec![];
    };
    let mut out = Vec::new();
    let pifs = cmd_output(
        "xe",
        &["pif-list", &format!("host-uuid={this_uuid}"), "--minimal"],
    )
    .await
    .unwrap_or_default();
    for pif in pifs.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        // One param-list call instead of a query per field.
        let p = pif_params(pif).await;
        let Some(local_ip) = p.get("IP").and_then(|s| s.parse::<IpAddr>().ok()) else {
            continue;
        };
        let Some(net) = p.get("network-uuid").filter(|s| !s.is_empty()) else {
            continue;
        };
        // The peer's IP on the same network (skip if it has none configured).
        let peer_pifs = cmd_output(
            "xe",
            &[
                "pif-list",
                &format!("host-uuid={peer_uuid}"),
                &format!("network-uuid={net}"),
                "--minimal",
            ],
        )
        .await
        .unwrap_or_default();
        let mut peer_end = None;
        for pp in peer_pifs
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            if let Ok(ip) = pif_param(pp, "IP").await.parse::<IpAddr>() {
                peer_end = Some((ip, pp.to_string()));
                break;
            }
        }
        let Some((peer_ip, peer_pif)) = peer_end else {
            continue;
        };
        let name = cmd_output(
            "xe",
            &[
                "network-param-get",
                &format!("uuid={net}"),
                "param-name=name-label",
            ],
        )
        .await
        .unwrap_or_default()
        .trim()
        .to_string();
        out.push(PeerNetwork {
            name,
            vlan: p.get("VLAN").and_then(|s| s.parse().ok()).unwrap_or(-1),
            local_ip,
            peer_ip,
            is_management: p.get("management").map(|s| s == "true").unwrap_or(false),
            point_to_point: p
                .get("netmask")
                .map(|s| is_point_to_point(s))
                .unwrap_or(false),
            device: p.get("device").cloned().unwrap_or_default(),
            peer_pif,
        });
    }
    // Management first (the safe default), then by name.
    out.sort_by(|a, b| {
        b.is_management
            .cmp(&a.is_management)
            .then(a.name.cmp(&b.name))
    });
    out
}

/// Read one PIF parameter, empty string on any failure. For a single field;
/// use `pif_params` when several fields of the same PIF are needed.
async fn pif_param(pif: &str, key: &str) -> String {
    cmd_output(
        "xe",
        &[
            "pif-param-get",
            &format!("uuid={pif}"),
            &format!("param-name={key}"),
        ],
    )
    .await
    .unwrap_or_default()
    .trim()
    .to_string()
}

/// All parameters of a PIF in one `xe pif-param-list` call.
async fn pif_params(pif: &str) -> std::collections::HashMap<String, String> {
    let out = cmd_output("xe", &["pif-param-list", &format!("uuid={pif}")])
        .await
        .unwrap_or_default();
    parse_pif_param_list(&out)
}

/// Parse `xe *-param-list` output (lines like `    device ( RO): eth0`) into a
/// key->value map. The `): ` after the access marker is the field separator,
/// so values containing `:` (e.g. IPv6) survive intact.
fn parse_pif_param_list(out: &str) -> std::collections::HashMap<String, String> {
    let mut m = std::collections::HashMap::new();
    for line in out.lines() {
        if let Some((left, value)) = line.split_once("): ")
            && let Some((key, _marker)) = left.rsplit_once(" (")
        {
            m.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    m
}

/// A /30 or /31 netmask: effectively a point-to-point link.
fn is_point_to_point(netmask: &str) -> bool {
    matches!(netmask, "255.255.255.252" | "255.255.255.254")
}

/// A NIC of this host as a candidate end of a new direct link.
#[derive(Debug, Clone, PartialEq)]
struct NicChoice {
    device: String,
    speed_mbps: Option<u32>,
    /// Why it cannot be the direct link; None when it can.
    exclusion: Option<String>,
}

/// What the kernel says about a NIC's link. XAPI's PIF record can be stale
/// (a NIC gone from the host still reads "carrier: true"), so the kernel's
/// answer wins whenever it has one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KernelLink {
    /// No such device in `/sys/class/net`.
    Absent,
    Up,
    Down,
    /// The device exists but its carrier cannot be read (interface down):
    /// XAPI's value is used.
    Unread,
}

fn kernel_link(device: &str) -> KernelLink {
    let dir = format!("/sys/class/net/{device}");
    if !Path::new(&dir).exists() {
        return KernelLink::Absent;
    }
    match std::fs::read_to_string(format!("{dir}/carrier")).map(|c| c.trim().to_string()) {
        Ok(c) if c == "1" => KernelLink::Up,
        Ok(c) if c == "0" => KernelLink::Down,
        _ => KernelLink::Unread,
    }
}

/// Why a NIC cannot be offered as an end of a new direct link, from its
/// `xe pif-param-list` fields, the kernel's view of its link and the number
/// of VM interfaces on its pool network. On XCP-ng a NIC that carries only
/// VM traffic also has a link and no IP, so "link up, no IP" alone is no
/// evidence of a cable to the peer.
fn direct_link_exclusion(
    p: &std::collections::HashMap<String, String>,
    link: KernelLink,
    vifs: usize,
) -> Option<String> {
    let set = |k: &str| {
        p.get(k)
            .is_some_and(|v| !v.is_empty() && v != "<not in database>")
    };
    if let Some(why) = pif_unusable(p) {
        Some(why.to_string())
    } else if set("IP") {
        Some(format!("it already has the address {}", p["IP"]))
    } else if link == KernelLink::Absent {
        Some("this host's kernel has no such device (XAPI's record of it is stale)".into())
    } else if link == KernelLink::Down
        || (link == KernelLink::Unread && p.get("carrier").is_none_or(|c| c != "true"))
    {
        Some("no link (no cable, or the port at the other end is down)".into())
    } else if set("VLAN-slave-of") {
        Some("it carries VLAN networks".into())
    } else if vifs > 0 {
        Some(format!(
            "its network carries VM traffic ({vifs} virtual interface(s))"
        ))
    } else {
        None
    }
}

/// The link speed the kernel reports for `device`, in Mb/s.
fn nic_speed_mbps(device: &str) -> Option<u32> {
    std::fs::read_to_string(format!("/sys/class/net/{device}/speed"))
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|s| *s > 0)
        .and_then(|s| u32::try_from(s).ok())
}

/// The interfaces of VMs on a pool network. Templates and snapshots carry no
/// traffic, so theirs do not count. An unreadable VM counts.
async fn vm_vifs_on(net: &str) -> usize {
    let vms = cmd_output(
        "xe",
        &[
            "vif-list",
            &format!("network-uuid={net}"),
            "params=vm-uuid",
            "--minimal",
        ],
    )
    .await
    .unwrap_or_default();
    let mut n = 0;
    for vm in vms.split(',').map(str::trim).filter(|v| !v.is_empty()) {
        let flag = |name: &'static str| {
            let vm = vm.to_string();
            async move {
                cmd_output(
                    "xe",
                    &[
                        "vm-param-get",
                        &format!("uuid={vm}"),
                        &format!("param-name={name}"),
                    ],
                )
                .await
                .map(|v| v.trim() == "true")
                .unwrap_or(false)
            }
        };
        if !flag("is-a-template").await && !flag("is-a-snapshot").await {
            n += 1;
        }
    }
    n
}

/// This host's physical NICs other than the management one, each with the
/// reason it cannot be a new direct link, if any. Sorted by device.
async fn direct_link_nics() -> Vec<NicChoice> {
    let Some((this_uuid, _peer)) = two_host_pool().await else {
        return vec![];
    };
    let pifs = cmd_output(
        "xe",
        &["pif-list", &format!("host-uuid={this_uuid}"), "--minimal"],
    )
    .await
    .unwrap_or_default();
    let mut out = Vec::new();
    for pif in pifs.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let p = pif_params(pif).await;
        let device = p.get("device").cloned().unwrap_or_default();
        if device.is_empty()
            || p.get("management").is_some_and(|m| m == "true")
            || p.get("physical").is_none_or(|m| m != "true")
        {
            continue;
        }
        let vifs = match p.get("network-uuid").filter(|n| !n.is_empty()) {
            Some(net) => vm_vifs_on(net).await,
            None => 0,
        };
        out.push(NicChoice {
            speed_mbps: nic_speed_mbps(&device),
            exclusion: direct_link_exclusion(&p, kernel_link(&device), vifs),
            device,
        });
    }
    out.sort_by(|a, b| a.device.cmp(&b.device));
    out.dedup_by(|a, b| a.device == b.device);
    out
}

/// One line of the NIC list: device, speed, and why it is not offered.
fn nic_choice_line(n: &NicChoice) -> String {
    let speed = n
        .speed_mbps
        .map(|s| format!("{s} Mb/s"))
        .unwrap_or_else(|| "speed unknown".into());
    match &n.exclusion {
        None => format!("{:<8} {speed}", n.device),
        Some(why) => format!("{:<8} {speed}, not offered: {why}", n.device),
    }
}

/// What resolving a direct link for arbitrated mode produced.
#[derive(Debug, PartialEq)]
enum DirectLinkOutcome {
    /// A second shared network is already usable; carries the peer's IP on it.
    Ready(IpAddr),
    /// Unconfigured NICs that could be the direct link; the operator picks.
    NeedsConfig { devices: Vec<String> },
    /// Nothing suitable found.
    None,
}

/// A ready peer IP wins; otherwise the NICs that could take a new link (never
/// a guess among them); otherwise nothing. Free of I/O so it can be
/// unit-tested.
fn decide_direct_link(ready_peer_ips: &[IpAddr], nics: &[NicChoice]) -> DirectLinkOutcome {
    let devices: Vec<String> = nics
        .iter()
        .filter(|n| n.exclusion.is_none())
        .map(|n| n.device.clone())
        .collect();
    if let Some(ip) = ready_peer_ips.first() {
        DirectLinkOutcome::Ready(*ip)
    } else if !devices.is_empty() {
        DirectLinkOutcome::NeedsConfig { devices }
    } else {
        DirectLinkOutcome::None
    }
}

const DIRECT_LINK_NETMASK: &str = "255.255.255.252"; // /30 point-to-point

/// Operator instructions to bring up an unconfigured direct link, using the
/// persistent method (`xe pif-reconfigure-ip`, not raw `ip addr`,
/// which XAPI reaps on network events).
fn direct_link_instructions(device: &str) -> String {
    // pif-reconfigure-ip takes uuid= (not device=), so resolve the PIF uuid in
    // the command. Use 10.99.99.1 on the first node and .2 on the second; the
    // peer's NIC name may differ, so each host resolves its own.
    format!(
        "\"{device}\" has a cable/carrier but no IP. Give it a static point-to-point\n\
         address on both hosts (XAPI-managed so it survives reboots), then re-run\n\
         setup and choose arbitrated mode. Use 10.99.99.1 on the first node and\n\
         10.99.99.2 on the second; pick another /30 if that range is already in use.\n\n\
         \x20 # on each host, for its interface on the cable (the device name may\n\
         \x20 # differ between hosts; do not reconfigure the management NIC):\n\
         \x20 PIF=$(xe pif-list device={device} host-uuid=$(xe host-list hostname=$(hostname) --minimal) --minimal)\n\
         \x20 xe pif-reconfigure-ip uuid=$PIF mode=static IP=10.99.99.1 netmask={DIRECT_LINK_NETMASK}\n"
    )
}

/// The other usable host address in the /30 containing `local` (the two usable
/// addresses in each 4-address block are net+1 and net+2). None if `local` is
/// the network or broadcast address of its /30.
fn p2p_peer(local: Ipv4Addr) -> Option<Ipv4Addr> {
    let o = u32::from(local);
    let net = o & !0b11;
    let (h1, h2) = (net + 1, net + 2);
    if o == h1 {
        Some(Ipv4Addr::from(h2))
    } else if o == h2 {
        Some(Ipv4Addr::from(h1))
    } else {
        None
    }
}

/// An existing local address sharing the /30 of `local`: a collision that would
/// make the point-to-point link ambiguous.
fn p2p_collision(existing: &[Ipv4Addr], local: Ipv4Addr) -> Option<Ipv4Addr> {
    let net = u32::from(local) & !0b11;
    existing
        .iter()
        .copied()
        .find(|a| (u32::from(*a) & !0b11) == net)
}

/// Ask for client probes beside a default gateway (`gateway`) that does not
/// answer ping. Every address is checked before it is accepted
/// (`client_probe::validate`), and an empty answer is "none". A host that
/// already holds a list (`existing`) keeps it: setup hands it on.
async fn ask_client_probes(
    gateway: &str,
    arbitrated: bool,
    not_probes: &[IpAddr],
    existing: &[Ipv4Addr],
) -> Result<Vec<Ipv4Addr>> {
    if !existing.is_empty() {
        println!(
            "\nThe default gateway ({gateway}) does not answer ping from this host.\n\
             Keeping the client probe already set on this host: {}.",
            crate::client_probe::shown(existing)
        );
        return Ok(Vec::new());
    }
    println!(
        "\n{}",
        crate::client_probe::wizard_question(gateway, arbitrated)
    );
    loop {
        let answer = ask(
            "Client probes, separated by spaces or commas (Enter for none)",
            Some(""),
        )?;
        match crate::client_probe::parse_answer(&answer) {
            Err(bad) => println!("  not an IPv4 address: {bad}"),
            Ok(list) if list.is_empty() => return Ok(list),
            Ok(list) => match crate::client_probe::validate(&list, not_probes).await {
                Ok(()) => {
                    if list.len() == 1 {
                        println!(
                            "  note: {}",
                            crate::client_probe::single_probe_cost(arbitrated)
                        );
                    }
                    return Ok(list);
                }
                Err(why) => println!("{}", probe_refusal_line(&why.text(), &why.hint())),
            },
        }
    }
}

/// What the wizard adds to the tiebreaker question when the gateway does
/// not answer ping: with client probes, that they are tried first; with
/// none, that the gateway alone decides nothing.
fn silent_gateway_tiebreaker_note(have_probe: bool) -> &'static str {
    if have_probe {
        "The gateway does not answer ping from this host: the client probes are tried\n\
         first, with it."
    } else {
        "The gateway does not answer ping from this host: as the only tiebreaker it\n\
         decides nothing. Name at least one always-on address here."
    }
}

/// Remove from `targets` the ping targets that setup would refuse in
/// fate-shared mode, and return one line per removed address for the
/// operator.
fn drop_objected_targets(
    targets: &mut Vec<IpAddr>,
    objections: &[(IpAddr, String)],
) -> Vec<String> {
    let mut notes = Vec::new();
    for (target, why) in objections {
        if targets.contains(target) {
            targets.retain(|t| t != target);
            notes.push(format!(
                "  ignoring {target}: a ping target must be on the network to the other\n\
                 \x20 host, or behind its gateway.\n\
                 \x20 It {why}."
            ));
        }
    }
    notes
}

/// The word the wizard takes to go on although nothing on the client
/// network answers (the flag path's `--allow-silent-client-network`).
const SILENT_CLIENT_NETWORK_WORD: &str = "silent-client-network";

/// What the wizard says when nothing on the client network answers from
/// this host, and what it takes to go on. On the second host the client
/// probes are the first host's list and cannot be changed here.
fn silent_client_network_insistence(
    gateway: Option<&str>,
    probes: &str,
    second_host: bool,
) -> String {
    let refusal = crate::setup::silent_client_network_refusal(gateway, probes);
    let what = refusal
        .split(". To go on anyway")
        .next()
        .unwrap_or(&refusal);
    let how = if second_host {
        format!(
            "The client probes are the first host's list. Make the gateway or a probe answer \
             from this host and press Enter to check again, or type '{SILENT_CLIENT_NETWORK_WORD}' \
             to go on without."
        )
    } else {
        format!(
            "Enter always-on addresses on the gateway's network (client probes), or allow ICMP \
             echo on the gateway and press Enter to check again, or type \
             '{SILENT_CLIENT_NETWORK_WORD}' to go on without."
        )
    };
    format!(
        "{}\n{}",
        crate::client_probe::wrapped(&format!("WARNING: {what}."), 78),
        crate::client_probe::wrapped(&how, 78)
    )
}

/// Hold the wizard until something on the client network answers from this
/// host: the default gateway, the client probes in force (`effective`), or
/// probes entered here (first host only, checked as any list is). An empty
/// answer pings again; only the typed word goes on without, and returns
/// `true` as the override. Returns the probe list to set (`chosen`, or the
/// one entered here).
async fn insist_on_answering_target(
    gateway: Option<&str>,
    not_probes: &[IpAddr],
    chosen: Vec<Ipv4Addr>,
    effective: &[Ipv4Addr],
    second_host: bool,
) -> Result<(Vec<Ipv4Addr>, bool)> {
    if crate::setup::client_network_answers(gateway, effective).await {
        return Ok((chosen, false));
    }
    println!(
        "\n{}",
        silent_client_network_insistence(
            gateway,
            &crate::client_probe::shown(effective),
            second_host
        )
    );
    loop {
        let answer = ask(
            if second_host {
                "Enter to check again, or the word"
            } else {
                "Client probes (Enter: check again)"
            },
            Some(""),
        )?;
        let answer = answer.trim();
        if answer == SILENT_CLIENT_NETWORK_WORD {
            println!(
                "  Going on without an answering address: the pool starts in a fault state, \
                 and status and doctor keep saying so."
            );
            return Ok((chosen, true));
        }
        if answer.is_empty() {
            if crate::setup::client_network_answers(gateway, effective).await {
                println!("  It answers now.");
                return Ok((chosen, false));
            }
            println!("  Nothing answers yet.");
            continue;
        }
        if second_host {
            println!("  The client probes are the first host's list; they cannot change here.");
            continue;
        }
        match crate::client_probe::parse_answer(answer) {
            Err(bad) => println!("  not an IPv4 address: {bad}"),
            Ok(list) if list.is_empty() => {}
            Ok(list) => match crate::client_probe::validate(&list, not_probes).await {
                Ok(()) => return Ok((list, false)),
                Err(why) => println!("{}", probe_refusal_line(&why.text(), &why.hint())),
            },
        }
    }
}

/// This host's configured IPv4 addresses, parsed from `ip -4 -o addr show`.
async fn host_ipv4_addrs() -> Vec<Ipv4Addr> {
    let out = cmd_output("ip", &["-4", "-o", "addr", "show"])
        .await
        .unwrap_or_default();
    let mut v = Vec::new();
    for line in out.lines() {
        for tok in line.split_whitespace() {
            if let Some((ip, _mask)) = tok.split_once('/')
                && let Ok(a) = ip.parse::<Ipv4Addr>()
            {
                v.push(a);
            }
        }
    }
    v
}

/// The untagged PIF among `(uuid, VLAN)` pairs: the NIC itself, when the
/// device also carries VLAN PIFs.
fn untagged_pif(pifs: &[(String, String)]) -> Option<String> {
    pifs.iter()
        .find(|(_, vlan)| vlan == "-1")
        .map(|(uuid, _)| uuid.clone())
}

/// The PIF uuid for `device` on this host (device names aren't unique across a
/// pool, so the host filter is required). A NIC that carries VLANs has one
/// PIF per VLAN besides its own, all with the same device name: the
/// untagged one is the NIC.
async fn pif_uuid_for_device(device: &str) -> Option<String> {
    let (this_uuid, _) = two_host_pool().await?;
    let u = cmd_output(
        "xe",
        &[
            "pif-list",
            &format!("host-uuid={this_uuid}"),
            &format!("device={device}"),
            "--minimal",
        ],
    )
    .await
    .ok()?;
    let uuids: Vec<&str> = u
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    match uuids.as_slice() {
        [] => None,
        [one] => Some(one.to_string()),
        several => {
            let mut pifs = Vec::new();
            for pif in several {
                pifs.push((pif.to_string(), pif_param(pif, "VLAN").await));
            }
            untagged_pif(&pifs)
        }
    }
}

/// `other-config` key the wizard sets on each PIF it configures as an end of
/// the direct link: a link it finds half configured is resumed only when the
/// address is its own, never an operator's routed /30.
const DIRECT_LINK_TAG: &str = "twinstor-direct-link";

/// Why a PIF cannot be an end of the direct link, from its `xe pif-param-list`
/// fields: only an untagged physical NIC outside any bond, and never the
/// management one.
fn pif_unusable(p: &std::collections::HashMap<String, String>) -> Option<&'static str> {
    let is = |k: &str, v: &str| p.get(k).is_some_and(|s| s == v);
    if is("management", "true") {
        Some("it is the management interface")
    } else if !is("physical", "true") {
        Some("it is not a physical NIC (a bond or a VLAN)")
    } else if p.get("VLAN").is_some_and(|v| v != "-1") {
        Some("it is a VLAN")
    } else if p
        .get("bond-slave-of")
        .is_some_and(|b| !b.is_empty() && b != "<not in database>")
    {
        Some("it is part of a bond")
    } else {
        None
    }
}

/// Whether the wizard configured this PIF as a direct-link end.
fn pif_tagged(p: &std::collections::HashMap<String, String>) -> bool {
    p.get("other-config")
        .is_some_and(|o| o.contains(&format!("{DIRECT_LINK_TAG}: true")))
}

/// What to do with the peer's PIF on the direct-link network, given its
/// current state.
#[derive(Debug, PartialEq)]
enum PeerEnd {
    /// It already holds the expected address.
    Done,
    /// No address and a link: configure it.
    Configure,
    /// Something else is there; the operator decides.
    Refuse(String),
}

fn peer_end_action(ip: &str, carrier: bool, unusable: Option<&str>, expected: Ipv4Addr) -> PeerEnd {
    if let Some(why) = unusable {
        PeerEnd::Refuse(why.to_string())
    } else if ip == expected.to_string() {
        PeerEnd::Done
    } else if !ip.is_empty() {
        PeerEnd::Refuse(format!("it already has the address {ip}"))
    } else if !carrier {
        PeerEnd::Refuse("it shows no link (is the cable on another port of the peer?)".into())
    } else {
        PeerEnd::Configure
    }
}

/// The peer's PIF on the same network as this host's `device`, if exactly one.
async fn peer_pif_on_same_network(device: &str) -> Option<String> {
    let (_, peer_host) = two_host_pool().await?;
    let local = pif_uuid_for_device(device).await?;
    let network = pif_params(&local).await.get("network-uuid").cloned()?;
    let pif = cmd_output(
        "xe",
        &[
            "pif-list",
            &format!("host-uuid={peer_host}"),
            &format!("network-uuid={network}"),
            "--minimal",
        ],
    )
    .await
    .ok()?;
    let pif = pif.trim();
    (!pif.is_empty() && !pif.contains(',')).then(|| pif.to_string())
}

/// The manual way to configure the peer's end, for the messages below.
fn peer_end_manual(peer_dl: Ipv4Addr) -> String {
    format!(
        "configure the peer's end of the direct link by hand, on the peer:\n\
         \x20 PIF=$(xe pif-list device=<its direct-link NIC> host-uuid=$(xe host-list hostname=$(hostname) --minimal) --minimal)\n\
         \x20 xe pif-reconfigure-ip uuid=$PIF mode=static IP={peer_dl} netmask={DIRECT_LINK_NETMASK}\n\
         then run setup here again"
    )
}

/// XAPI refuses to change a PIF's address while pool HA is enabled.
async fn refuse_if_pool_ha() -> Result<()> {
    let pool = cmd_output("xe", &["pool-list", "--minimal"])
        .await
        .unwrap_or_default();
    let ha = cmd_output(
        "xe",
        &[
            "pool-param-get",
            &format!("uuid={}", pool.trim()),
            "param-name=ha-enabled",
        ],
    )
    .await
    .unwrap_or_default();
    if ha.trim() == "true" {
        bail!(
            "pool HA is enabled, and XAPI refuses to change network addresses while it is: \
             disable it (xe pool-ha-disable {}), then run setup again (setup enables it at the \
             end)",
            crate::state_machine::HA_DISABLE_BOUND
        );
    }
    Ok(())
}

/// Give `pif` the address `ip`/30 and tag it as a direct-link end.
async fn set_link_end(pif: &str, ip: Ipv4Addr) -> Result<()> {
    run_cmd(
        "xe",
        &[
            "pif-reconfigure-ip",
            &format!("uuid={pif}"),
            "mode=static",
            &format!("IP={ip}"),
            &format!("netmask={DIRECT_LINK_NETMASK}"),
        ],
    )
    .await?;
    let _ = run_cmd(
        "xe",
        &[
            "pif-param-set",
            &format!("uuid={pif}"),
            &format!("other-config:{DIRECT_LINK_TAG}=true"),
        ],
    )
    .await;
    Ok(())
}

/// Undo `set_link_end`: no address, no tag.
async fn clear_link_end(pif: &str) -> Result<()> {
    let _ = run_cmd(
        "xe",
        &[
            "pif-param-remove",
            &format!("uuid={pif}"),
            "param-name=other-config",
            &format!("param-key={DIRECT_LINK_TAG}"),
        ],
    )
    .await;
    run_cmd(
        "xe",
        &["pif-reconfigure-ip", &format!("uuid={pif}"), "mode=None"],
    )
    .await
}

async fn ping_once(ip: &str) -> bool {
    tokio::process::Command::new("ping")
        .args(["-c", "1", "-W", "1", ip])
        .output()
        .await
        .is_ok_and(|o| o.status.success())
}

/// Bring up the direct link on `device`: this host's end `local_dl` (set
/// unless `local_is_set`) and the peer's end on its PIF in the same pool
/// network. Both hosts are in one pool, so XAPI reaches the peer's PIF from
/// here. The peer's PIF is checked before anything changes; when the peer
/// does not answer afterwards, every address this run set is removed again.
async fn bring_up_direct_link(device: &str, local_dl: Ipv4Addr, local_is_set: bool) -> Result<()> {
    let peer_dl = p2p_peer(local_dl).expect("a validated /30 address");
    let manual = peer_end_manual(peer_dl);
    refuse_if_pool_ha().await?;
    let Some(peer_pif) = peer_pif_on_same_network(device).await else {
        bail!("the peer has no single NIC on the same pool network as {device}; {manual}");
    };
    let p = pif_params(&peer_pif).await;
    let peer_dev = p.get("device").cloned().unwrap_or_default();
    let action = peer_end_action(
        p.get("IP").map(String::as_str).unwrap_or(""),
        p.get("carrier").is_some_and(|s| s == "true"),
        pif_unusable(&p),
        peer_dl,
    );
    if let PeerEnd::Refuse(why) = &action {
        bail!("the peer's {peer_dev} cannot take {peer_dl}: {why}; {manual}");
    }
    if action == PeerEnd::Configure
        && !ask_yes_no(
            &format!("Configure the peer's {peer_dev} with {peer_dl}/30 too?"),
            true,
        )?
    {
        bail!("{manual}");
    }
    let local_pif = pif_uuid_for_device(device)
        .await
        .ok_or_else(|| anyhow::anyhow!("could not resolve a PIF uuid for {device} on this host"))?;
    if !local_is_set {
        set_link_end(&local_pif, local_dl)
            .await
            .with_context(|| format!("reconfiguring {device} with {local_dl}/30"))?;
        println!("  configured {device} = {local_dl}/30.");
    }
    if action == PeerEnd::Configure {
        if let Err(e) = set_link_end(&peer_pif, peer_dl).await {
            if !local_is_set {
                let _ = clear_link_end(&local_pif).await;
            }
            return Err(e)
                .with_context(|| format!("reconfiguring the peer's {peer_dev} with {peer_dl}/30"));
        }
        println!("  configured the peer's {peer_dev} = {peer_dl}/30.");
    } else {
        println!("  the peer's {peer_dev} already has {peer_dl}.");
    }
    // Both ends apply their address asynchronously.
    let mut answered = false;
    for _ in 0..20 {
        if host_ipv4_addrs().await.contains(&local_dl) && ping_once(&peer_dl.to_string()).await {
            answered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // A ping also answers through a switch. The bridge's forwarding table
    // tells a cable (only the peer behind the port) from a switch port
    // (other devices too); when it cannot be read, the link is taken as is.
    let foreign = if answered {
        foreign_macs_on_link(device, &peer_pif)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if answered && foreign.is_empty() {
        return Ok(());
    }
    // A wrong pairing (pool networks pair NICs by device name, so the cable
    // may sit on another NIC of the peer), or a switch port: undo what this
    // run set, so a later run does not take it for a working link.
    let mut undone = Vec::new();
    if action == PeerEnd::Configure && clear_link_end(&peer_pif).await.is_ok() {
        undone.push(format!("the peer's {peer_dev}"));
    }
    if !local_is_set && clear_link_end(&local_pif).await.is_ok() {
        undone.push(device.to_string());
    }
    let undone = if undone.is_empty() {
        String::new()
    } else {
        format!(
            " The addresses set on {} were removed again.",
            undone.join(" and ")
        )
    };
    if !foreign.is_empty() {
        bail!(
            "{device} sees {} other device(s) besides the peer: this looks like a switch port, \
             not a cable between the two hosts.{undone} Pick the NIC that is cabled straight to \
             the other host. If {device} really is, configure the link by hand:\n{}",
            foreign.len(),
            direct_link_instructions(device)
        );
    }
    bail!(
        "{peer_dl} does not answer over {device}: the cable may sit on another NIC of the \
         peer than {peer_dev}.{undone} Check the cabling, or {manual}"
    )
}

/// The device of this host's PIF that holds `ip`, if any.
async fn device_with_ip(ip: IpAddr) -> Option<String> {
    let (this_uuid, _) = two_host_pool().await?;
    let pifs = cmd_output(
        "xe",
        &["pif-list", &format!("host-uuid={this_uuid}"), "--minimal"],
    )
    .await
    .ok()?;
    for pif in pifs.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let p = pif_params(pif).await;
        if p.get("IP").is_some_and(|i| *i == ip.to_string()) {
            return p.get("device").cloned().filter(|d| !d.is_empty());
        }
    }
    None
}

/// MACs the bridge learned on `port` other than `allowed`, from
/// `ovs-appctl fdb/show <bridge>` (`port VLAN MAC age` rows).
fn foreign_macs(fdb: &str, port: &str, allowed: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in fdb.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() >= 3
            && f[0] == port
            && !allowed.iter().any(|a| a.eq_ignore_ascii_case(f[2]))
            && !out.iter().any(|m| m.eq_ignore_ascii_case(f[2]))
        {
            out.push(f[2].to_string());
        }
    }
    out
}

/// Whether the bridge learned `mac` on `port` (same rows as `foreign_macs`).
fn mac_on_port(fdb: &str, port: &str, mac: &str) -> bool {
    fdb.lines().any(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        f.len() >= 3 && f[0] == port && f[2].eq_ignore_ascii_case(mac)
    })
}

/// What this host's bridge has seen behind a device: whether the peer is
/// there, and which other devices are.
struct LinkEvidence {
    peer_seen: bool,
    foreign: Vec<String>,
}

/// The devices other than the peer that this host's bridge has seen behind
/// `device`; None when the bridge cannot be read (a Linux-bridge network
/// backend, or the tools fail), so no check is possible.
async fn foreign_macs_on_link(device: &str, peer_pif: &str) -> Option<Vec<String>> {
    link_evidence(device, peer_pif).await.map(|e| e.foreign)
}

/// Read the bridge's forwarding table for `device`; None when it cannot be
/// read.
async fn link_evidence(device: &str, peer_pif: &str) -> Option<LinkEvidence> {
    let local_pif = pif_uuid_for_device(device).await?;
    let net = pif_params(&local_pif).await.get("network-uuid").cloned()?;
    let bridge = cmd_output(
        "xe",
        &[
            "network-param-get",
            &format!("uuid={net}"),
            "param-name=bridge",
        ],
    )
    .await
    .ok()?;
    let port = cmd_output("ovs-vsctl", &["get", "Interface", device, "ofport"])
        .await
        .ok()?;
    let fdb = cmd_output("ovs-appctl", &["fdb/show", bridge.trim()])
        .await
        .ok()?;
    let peer_mac = pif_params(peer_pif)
        .await
        .get("MAC")
        .cloned()
        .unwrap_or_default();
    // The guests of the pool are not a switch: a VM on the other host with a
    // network card on this network sends its frames over the cable, and the
    // bridge learns its MAC behind the same port as the peer's. XAPI knows
    // every VIF's MAC, so those are not counted as other devices.
    let mut allowed = vec![peer_mac.clone()];
    allowed.extend(pool_vif_macs().await);
    Some(LinkEvidence {
        peer_seen: mac_on_port(&fdb, port.trim(), &peer_mac),
        foreign: foreign_macs(&fdb, port.trim(), &allowed),
    })
}

/// The MACs of every VIF in the pool, from XAPI (empty when it does not
/// answer: the check then counts them as other devices, as before).
async fn pool_vif_macs() -> Vec<String> {
    cmd_output("xe", &["vif-list", "params=MAC", "--minimal"])
        .await
        .map(|out| parse_vif_macs(&out))
        .unwrap_or_default()
}

/// `xe vif-list params=MAC --minimal` output: comma-separated MACs.
fn parse_vif_macs(out: &str) -> Vec<String> {
    out.split(',')
        .map(str::trim)
        .filter(|m| m.len() == 17 && m.matches(':').count() == 5)
        .map(str::to_string)
        .collect()
}

/// What a network both hosts share looks like on the wire. The two kinds of
/// evidence for a cable are kept apart, because they are not worth the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkKind {
    /// A point-to-point netmask: addressed as a cable between the two hosts.
    Cable,
    /// The bridge saw the peer behind the port and nothing else: a cable,
    /// or a quiet switch with only the two hosts on it.
    PeerOnly,
    /// Other devices answer on it: it goes through a switch.
    Switched,
    /// Nothing tells.
    Unknown,
}

/// Other devices behind the port mean a switch, whatever the netmask. A
/// point-to-point netmask means a cable. A port behind which the bridge has
/// seen the peer and nothing else is only a hint. `foreign` is the number
/// of other devices, None when the bridge could not be read.
fn link_kind(point_to_point: bool, peer_seen: bool, foreign: Option<usize>) -> LinkKind {
    match foreign {
        Some(n) if n > 0 => LinkKind::Switched,
        _ if point_to_point => LinkKind::Cable,
        Some(_) if peer_seen => LinkKind::PeerOnly,
        _ => LinkKind::Unknown,
    }
}

/// What a network is without looking at its bridge. The management network
/// is the switched one by definition. A VLAN is not taken for a cable on
/// its netmask, and it shares its bridge port with other networks.
fn preset_link_kind(is_management: bool, vlan: i32) -> Option<LinkKind> {
    if is_management {
        Some(LinkKind::Switched)
    } else if vlan >= 0 {
        Some(LinkKind::Unknown)
    } else {
        None
    }
}

/// Classify each shared network. A ping first makes the peer show up in
/// the bridge's table.
async fn classify_links(nets: &[PeerNetwork]) -> Vec<LinkKind> {
    let mut kinds = Vec::with_capacity(nets.len());
    for n in nets {
        if let Some(kind) = preset_link_kind(n.is_management, n.vlan) {
            kinds.push(kind);
            continue;
        }
        let evidence = if n.device.is_empty() {
            None
        } else {
            ping_once(&n.peer_ip.to_string()).await;
            link_evidence(&n.device, &n.peer_pif).await
        };
        kinds.push(link_kind(
            n.point_to_point,
            evidence.as_ref().is_some_and(|e| e.peer_seen),
            evidence.as_ref().map(|e| e.foreign.len()),
        ));
    }
    kinds
}

/// A direct link this wizard configured on this host (tagged
/// `DIRECT_LINK_TAG`) whose peer end on the same pool network has no address:
/// an earlier run stopped before configuring the peer. Returns the device and
/// this host's address on it.
async fn half_configured_link() -> Option<(String, Ipv4Addr)> {
    let (this_host, _) = two_host_pool().await?;
    let pifs = cmd_output(
        "xe",
        &["pif-list", &format!("host-uuid={this_host}"), "--minimal"],
    )
    .await
    .ok()?;
    for pif in pifs.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let p = pif_params(pif).await;
        let (Some(dev), Some(ip)) = (
            p.get("device"),
            p.get("IP").and_then(|s| s.parse::<Ipv4Addr>().ok()),
        ) else {
            continue;
        };
        if !pif_tagged(&p)
            || pif_unusable(&p).is_some()
            || p.get("netmask").map(String::as_str) != Some(DIRECT_LINK_NETMASK)
            || p2p_peer(ip).is_none()
        {
            continue;
        }
        let Some(peer_pif) = peer_pif_on_same_network(dev).await else {
            continue;
        };
        if pif_params(&peer_pif)
            .await
            .get("IP")
            .is_none_or(|s| s.is_empty())
        {
            return Some((dev.clone(), ip));
        }
    }
    None
}

/// The address this host should take on the direct link: the other half of
/// the /30 the peer's end already holds, if it holds one, else the default.
fn default_local_dl(peer_ip: Option<Ipv4Addr>, peer_mask: Option<&str>) -> Ipv4Addr {
    match (peer_ip, peer_mask) {
        (Some(ip), Some(DIRECT_LINK_NETMASK)) => {
            p2p_peer(ip).unwrap_or(Ipv4Addr::new(10, 99, 99, 1))
        }
        _ => Ipv4Addr::new(10, 99, 99, 1),
    }
}

/// Resolve the direct link for arbitrated mode interactively. Returns the
/// peer's direct-link IP to use, or `None` to fall back to fate-shared, which
/// is offered only when `allow_fate_shared` (the first host choosing its
/// topology; the second host must follow the first).
async fn resolve_direct_link(
    nets: &[PeerNetwork],
    kinds: &[LinkKind],
    replication_peer_ip: IpAddr,
    peer: &str,
    allow_fate_shared: bool,
) -> Result<Option<IpAddr>> {
    // A shared network whose peer endpoint is not the replication peer is a
    // candidate direct link. Matching on the peer IP (not the network name) is
    // robust when replication was entered as a manual IP, or when two networks
    // share a name-label. A network that goes through a switch by its nature
    // (the management one, the gateway's) is left out with the reason, so it
    // is not refused later, after the disk questions.
    let mut ready: Vec<(&PeerNetwork, LinkKind)> = Vec::new();
    let mut left_out: Vec<(&str, &'static str)> = Vec::new();
    for (i, n) in nets.iter().enumerate() {
        let is_switched_pick = n.peer_ip == replication_peer_ip;
        let on_gateway_network = !is_switched_pick
            && !n.is_management
            && matches!(
                crate::layout::observe_gateway_fate(n.peer_ip).await,
                crate::layout::GatewayFate::Shared { .. }
            );
        match not_a_direct_link(is_switched_pick, n.is_management, on_gateway_network) {
            Some(why) => left_out.push((n.name.as_str(), why)),
            None => ready.push((n, kinds.get(i).copied().unwrap_or(LinkKind::Unknown))),
        }
    }
    // The likeliest cable first.
    ready.sort_by_key(|(_, kind)| match kind {
        LinkKind::Cable => 0,
        LinkKind::PeerOnly => 1,
        _ => 2,
    });
    let ready_ips: Vec<IpAddr> = ready.iter().map(|(n, _)| n.peer_ip).collect();
    let ready_kinds: Vec<LinkKind> = ready.iter().map(|(_, kind)| *kind).collect();
    if ready.is_empty()
        && let Some((device, local_dl)) = half_configured_link().await
    {
        let peer_dl = p2p_peer(local_dl).expect("checked by half_configured_link");
        println!(
            "\n{device} has {local_dl}/30 here (set by an earlier setup), but {peer}'s end\n\
             of that link has no address yet."
        );
        bring_up_direct_link(&device, local_dl, true).await?;
        return Ok(Some(IpAddr::V4(peer_dl)));
    }
    // Only probe NICs if there's no ready network to offer.
    let nics = if ready.is_empty() {
        direct_link_nics().await
    } else {
        vec![]
    };
    let none_choice = if allow_fate_shared {
        "none of these: use fate-shared (one network) instead"
    } else {
        "none of these: stop setup here"
    };
    let decline = || -> Result<Option<IpAddr>> {
        if allow_fate_shared {
            println!("  using fate-shared mode.");
            Ok(None)
        } else {
            bail!(
                "{peer} runs in arbitrated mode, so this host needs its end of the direct link: \
                 check the cable between the two hosts, then run setup again"
            )
        }
    };

    match decide_direct_link(&ready_ips, &nics) {
        DirectLinkOutcome::Ready(_) => {
            // The operator must confirm which network is the direct link: a
            // switched second path is not a valid direct link (it shares fate
            // with the first), so we can't auto-pick even when there's one.
            println!("Which network is the direct link (a cable between the two hosts, with no");
            println!("switch on it)? Replication runs on it.");
            for (i, (n, kind)) in ready.iter().enumerate() {
                println!("{}", list_entry(i + 1, &network_entry(n, *kind)));
            }
            println!("  0) {none_choice}");
            if let Some(note) = not_listed_note(&left_out) {
                println!("{note}");
            }
            // A default only when the answer is not a guess.
            let default = direct_link_default(&ready_kinds).map(|i| (i + 1).to_string());
            let chosen = loop {
                match ask("Choice", default.as_deref())?.parse::<usize>() {
                    Ok(0) => return decline(),
                    Ok(k) if k >= 1 && k <= ready.len() => break ready[k - 1].0,
                    _ => println!("  pick a number from the list"),
                }
            };
            // The same check as for a link the wizard sets up: only the peer
            // may sit behind this port. The addresses are the operator's, so
            // nothing is undone.
            if let Some(device) = device_with_ip(chosen.local_ip).await
                && let Some(peer_pif) = peer_pif_on_same_network(&device).await
                && let Some(foreign) = foreign_macs_on_link(&device, &peer_pif).await
                && !foreign.is_empty()
            {
                bail!(
                    "{device} sees {} other device(s) besides {peer}: \"{}\" looks like a \
                     switched network, not a cable between the two hosts. Pick the network of \
                     the direct cable, or connect one, then run setup again",
                    foreign.len(),
                    chosen.name
                );
            }
            Ok(Some(chosen.peer_ip))
        }
        DirectLinkOutcome::NeedsConfig { devices } => {
            println!("\nWhich NIC is cabled directly to {peer} (a cable between the two hosts,");
            println!("no switch)? NICs with VM traffic, an address or no link are not offered.");
            for (i, d) in devices.iter().enumerate() {
                let n = nics.iter().find(|n| &n.device == d).expect("listed above");
                println!("  {}) {}", i + 1, nic_choice_line(n));
            }
            println!("  0) {none_choice}");
            for n in nics.iter().filter(|n| n.exclusion.is_some()) {
                println!("     {}", nic_choice_line(n));
            }
            let device = loop {
                match ask("Choice", None)?.parse::<usize>() {
                    Ok(0) => return decline(),
                    Ok(k) if k >= 1 && k <= devices.len() => break devices[k - 1].clone(),
                    _ => println!("  pick a number from the list"),
                }
            };
            println!(
                "This host takes one end of a point-to-point /30 and {peer} the other;\n\
                 setup configures both. Pick another /30 if 10.99.99.0/30 is in use."
            );
            // The peer's end may already hold its half of a /30 (the
            // manual command, an earlier run): offer the other half.
            let peer_now = match peer_pif_on_same_network(&device).await {
                Some(pp) => pif_params(&pp).await,
                None => Default::default(),
            };
            let default_dl = default_local_dl(
                peer_now.get("IP").and_then(|s| s.parse().ok()),
                peer_now.get("netmask").map(String::as_str),
            )
            .to_string();
            let local_dl = loop {
                let Ok(ip) =
                    ask("This host's direct-link IP", Some(&default_dl))?.parse::<Ipv4Addr>()
                else {
                    println!("  not a valid IPv4 address");
                    continue;
                };
                if p2p_peer(ip).is_none() {
                    println!("  {ip} is not a usable /30 host address (use e.g. .1 or .2)");
                    continue;
                }
                if let Some(c) = p2p_collision(&host_ipv4_addrs().await, ip) {
                    println!(
                        "  the /30 around {ip} is already in use on this host ({c}); pick another /30."
                    );
                    continue;
                }
                break ip;
            };
            let peer_dl = p2p_peer(local_dl).expect("validated in the loop above");
            bring_up_direct_link(&device, local_dl, false).await?;
            Ok(Some(IpAddr::V4(peer_dl)))
        }
        DirectLinkOutcome::None => {
            println!("\nNo NIC of this host can take a direct link.");
            if !nics.is_empty() {
                println!("This host's other NICs:");
                for n in &nics {
                    println!("  {}", nic_choice_line(n));
                }
            }
            println!(
                "A direct-link NIC is cabled straight to {peer} (link up on both ends), has no\n\
                 IP yet, and carries no VM network."
            );
            if allow_fate_shared
                && ask_yes_no("Use fate-shared mode (one network) instead?", false)?
            {
                Ok(None)
            } else {
                bail!(
                    "connect the direct link (a cable between the two hosts), then run setup \
                     again and choose arbitrated mode"
                )
            }
        }
    }
}

/// How the second node takes up the first node's direct link.
#[derive(Debug, PartialEq, Eq)]
enum InheritedLink {
    /// The first node's end answers: use it.
    Use(IpAddr),
    /// This host has no address on that link yet (a first node that only
    /// configured its own end): configure this end, never fate-shared.
    ConfigureHere,
    /// This host has its end, and the first node's does not answer.
    NoAnswer(IpAddr),
}

fn inherited_link_action(
    first_end: Option<IpAddr>,
    answers: bool,
    has_local_end: bool,
) -> InheritedLink {
    match first_end {
        Some(ip) if answers => InheritedLink::Use(ip),
        Some(ip) if has_local_end => InheritedLink::NoAnswer(ip),
        _ => InheritedLink::ConfigureHere,
    }
}

/// The second node in arbitrated mode: follow the first node's direct link
/// (it configured both ends) instead of choosing again, and never fall back
/// to fate-shared, which would leave the two hosts on different topologies.
async fn follow_inherited_direct_link(
    nets: &[PeerNetwork],
    peer_ip: IpAddr,
    peer: &str,
    first_end: Option<IpAddr>,
) -> Result<IpAddr> {
    let mut answers = false;
    let mut has_local_end = false;
    if let Some(ip) = first_end {
        println!(
            "{}",
            crate::render::wrap_after(
                "",
                &format!(
                    "Direct link: {peer}'s end is {ip} (set up by {peer}); checking it answers..."
                )
            )
        );
        for _ in 0..5 {
            if ping_once(&ip.to_string()).await {
                answers = true;
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        has_local_end = match ip {
            IpAddr::V4(v4) => p2p_collision(&host_ipv4_addrs().await, v4).is_some(),
            IpAddr::V6(_) => true,
        };
    }
    match inherited_link_action(first_end, answers, has_local_end) {
        InheritedLink::Use(ip) => {
            println!("  it answers.");
            Ok(ip)
        }
        InheritedLink::NoAnswer(ip) => bail!(
            "the direct link to {ip} ({peer}'s end) does not answer from this host: check the \
             cable between the two hosts (both ports show a link), then run setup again"
        ),
        InheritedLink::ConfigureHere => {
            println!("This host has no address on the direct link yet; set up its end now.");
            let kinds = classify_links(nets).await;
            match resolve_direct_link(nets, &kinds, peer_ip, peer, false).await? {
                Some(ip) if first_end.is_none_or(|f| f == ip) => Ok(ip),
                Some(ip) => bail!(
                    "the link set up here reaches {ip}, but {peer}'s end of the direct link is \
                     {}: pick the NIC cabled to that end, then run setup again",
                    first_end.map(|f| f.to_string()).unwrap_or_default()
                ),
                None => bail!("{peer} runs in arbitrated mode; this host needs the direct link"),
            }
        }
    }
}

/// What an existing configuration on this host stands for.
#[derive(Debug, PartialEq, Eq)]
enum InstallState {
    /// A live pair: the pool has the TwinStor SR (found by any signal), or
    /// DRBD here holds or replicates a current copy. Setup never wipes it.
    Live,
    /// This host finished its part and waits for the other host: it
    /// published the handoff, and its service runs.
    WaitingForPeer,
    /// The second host's setup stopped after DRBD connected but before the
    /// SR was created: the first host's handoff is still in the pool DB.
    SecondUnfinished,
    /// A setup that stopped part-way, with no sign of a live pair.
    Unfinished,
}

/// Classify an existing configuration. Fails closed: any live signal reads
/// as Live, except the two states where the handoff proves the SR was never
/// created.
fn install_state(
    pair: &crate::setup::PairState,
    own_handoff: bool,
    other_handoff: bool,
    daemon_active: bool,
) -> InstallState {
    if pair.sr_exists {
        InstallState::Live
    } else if own_handoff && daemon_active {
        InstallState::WaitingForPeer
    } else if pair.drbd_live() && other_handoff {
        InstallState::SecondUnfinished
    } else if pair.drbd_live() {
        InstallState::Live
    } else {
        InstallState::Unfinished
    }
}

/// The menu for an existing configuration: its lines and the default
/// choice. Resuming is the default only where nothing live can be lost; a
/// live pair is never offered a re-run.
fn install_menu(state: &InstallState, peer: &str) -> (Vec<String>, &'static str) {
    match state {
        InstallState::Live => (
            vec![
                "  q) quit: leave everything as it is (check the pair with `twinstor status`)"
                    .into(),
                "  u) uninstall: remove TwinStor from this host".into(),
                "  To give this host a new disk, run: twinstor replace-backing <new-device>".into(),
            ],
            "q",
        ),
        InstallState::WaitingForPeer => (
            vec![
                format!("  q) quit: leave this host waiting, and run `twinstor setup` on {peer}"),
                "  u) uninstall: remove what setup did on this host".into(),
            ],
            "q",
        ),
        InstallState::SecondUnfinished => (
            vec![
                "  q) quit: leave everything as it is".into(),
                "  r) run setup again on this host (erases this host's TwinStor disk; no SR \
                 exists yet)"
                    .into(),
                "  u) uninstall: remove what setup did on this host".into(),
            ],
            "q",
        ),
        InstallState::Unfinished => (
            vec![
                "  r) run setup again from the start (recommended; erases this host's TwinStor disk)"
                    .into(),
                "  u) remove what the previous setup did on this host (uninstall)".into(),
                "  q) quit: leave everything as it is".into(),
            ],
            "r",
        ),
    }
}

/// Whether a menu offers the choice `key` ("r", "u").
fn menu_offers(lines: &[String], key: &str) -> bool {
    lines
        .iter()
        .any(|l| l.trim_start().starts_with(&format!("{key})")))
}

/// Show the current installation: persisted settings plus a quick live view,
/// and what it means.
async fn show_current_install(state: &InstallState, peer: &str) {
    match state {
        InstallState::Live => println!("TwinStor is installed on this host.\n"),
        InstallState::WaitingForPeer => {
            println!("TwinStor is set up on this host and waits for {peer}.\n")
        }
        InstallState::SecondUnfinished => println!(
            "The setup of this host stopped before the shared SR was created ({peer}'s\n\
             setup is still waiting for it).\n"
        ),
        InstallState::Unfinished => println!(
            "A previous setup on this host did not finish (there is no TwinStor SR yet).\n"
        ),
    }
    let cfg = crate::config::Config::load(Path::new("/etc/twinstor/twinstor.toml")).ok();
    if let Some(cfg) = &cfg {
        println!(
            "  node:    {} (peer: {} @ {})",
            cfg.node.name, cfg.node.peer, cfg.network.peer_address
        );
        println!("  device:  {}", cfg.storage.backing_device.display());
        println!(
            "  DRBD:    {} port {}",
            cfg.storage.drbd_device.display(),
            cfg.network.drbd_port
        );
        println!("  iSCSI:   {}", cfg.iscsi.target_iqn);
        println!(
            "  CHAP:    {} / ********",
            cfg.iscsi.chap_user.as_deref().unwrap_or("(none)")
        );
    }
    let daemon = cmd_output("systemctl", &["is-active", "twinstor"])
        .await
        .unwrap_or_else(|_| "unknown".into());
    println!("  daemon:  {}", daemon.trim());
    if let Ok(drbd) = cmd_output("drbdadm", &["status", "twinstor-data"]).await {
        let line: String = drbd
            .split_whitespace()
            .take(4)
            .collect::<Vec<_>>()
            .join(" ");
        println!("  status:  {line}");
    }
    // By uuid, then IQN, then name: an SR renamed in Xen Orchestra is still
    // this installation's.
    if let Some(sr) = crate::uninstall::resolve_sr_uuid(cfg.as_ref()).await
        && crate::xapi::sr_uuid_exists(&sr).await
    {
        let name = cmd_output(
            "xe",
            &[
                "sr-param-get",
                &format!("uuid={sr}"),
                "param-name=name-label",
            ],
        )
        .await
        .unwrap_or_default();
        println!("  SR:      {sr} (\"{}\")", name.trim());
    }
    println!();
    if *state == InstallState::WaitingForPeer
        && let Some(pw) = cfg.and_then(|c| c.iscsi.chap_password)
    {
        println!("On {peer}, run `twinstor setup` and paste this CHAP password when asked:");
        println!("\n      CHAP password:  {pw}\n");
    }
}

/// The tiebreaker line of the summary, from what was actually chosen.
fn ping_summary(targets: &[IpAddr], no_tiebreaker: bool) -> String {
    let extra = targets
        .iter()
        .map(|t| t.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    match (no_tiebreaker, extra.is_empty()) {
        (true, true) => "none (no tiebreaker accepted)".to_string(),
        (_, true) => "the default gateway".to_string(),
        (_, false) => format!("the default gateway, and {extra}"),
    }
}

/// The topology question, in the docs' terms. The number of switches does not
/// decide the mode: a direct cable between the two hosts does, and it is
/// what arbitrated mode means. A storage network alone is not. Leading with
/// the cable keeps an operator who has one from reading "I have two paths"
/// as fate-shared. It is asked before any network is picked, because what
/// the picked network carries depends on the answer.
const TOPOLOGY_QUESTION: &str = "\
How are the two hosts wired? The number of switches or network cards does
not decide the mode. What decides is a direct cable between the two hosts:
  1) fate-shared: without one. Replication runs on the gateway's network,
     which carries everything (one switch, or a stacked or MLAG switch
     pair).
  2) arbitrated: with one. Replication runs on the cable, and the switched
     network takes over if the cable fails. One switch and the cable are
     enough; a second switch is optional.
Why: when the two hosts lose each other, each one pings the gateway to know
whether it is the one cut off. That is enough only if a host that loses the
other also loses the gateway.
A storage network on its own switches or VLAN is not enough alone: add the
direct cable and choose 2, or run replication on the gateway's network and
choose 1. Details:
https://docs.vates.tech/tech-preview/twinstor/installation/#pick-your-topology
";

/// The two network modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    FateShared,
    Arbitrated,
}

/// The answer to the topology question; None for anything that is not one
/// of the two choices, so that a typo never picks a mode.
fn parse_mode(answer: &str) -> Option<Mode> {
    match answer.trim().to_lowercase().as_str() {
        "1" | "f" | "fate-shared" => Some(Mode::FateShared),
        "2" | "a" | "arbitrated" => Some(Mode::Arbitrated),
        _ => None,
    }
}

/// The default answer to the topology question. A network addressed as a
/// cable makes arbitrated the default. One that only may be a cable leaves
/// no default: the operator has to say which it is.
fn default_mode(kinds: &[LinkKind]) -> Option<&'static str> {
    if kinds.contains(&LinkKind::Cable) {
        Some("2")
    } else if kinds.contains(&LinkKind::PeerOnly) {
        None
    } else {
        Some("1")
    }
}

/// The line under the topology question about a network that is, or may
/// be, a cable between the two hosts. A fact for a point-to-point netmask,
/// a condition when only the bridge's table says so.
fn wiring_hint(nets: &[PeerNetwork], kinds: &[LinkKind]) -> Option<String> {
    let first = |wanted: LinkKind| {
        nets.iter()
            .zip(kinds)
            .find(|(_, k)| **k == wanted)
            .map(|(n, _)| n)
    };
    let text = if let Some(n) = first(LinkKind::Cable) {
        format!(
            "\"{}\" (local {}, peer {}) looks like a cable between the two hosts: with a \
             cable, choose 2.",
            n.name, n.local_ip, n.peer_ip
        )
    } else if let Some(n) = first(LinkKind::PeerOnly) {
        format!(
            "Only the other host was seen on \"{}\" (local {}, peer {}). If it is a cable \
             between the two hosts, choose 2.",
            n.name, n.local_ip, n.peer_ip
        )
    } else {
        return None;
    };
    Some(crate::layout::wrap(&text, 80))
}

/// The network question, which names what the answer carries in each mode.
fn network_question(mode: Mode) -> &'static str {
    match mode {
        Mode::Arbitrated => {
            "\
Which switched network connects the two hosts? In arbitrated mode it carries
the storage traffic (iSCSI) to the other host and is the fallback path for
replication. The cable itself is the next question: do not pick it here.
"
        }
        Mode::FateShared => {
            "\
Which network should carry the replication (every write is copied to the other
host over it) and the storage traffic (iSCSI)? In fate-shared mode it must be
the gateway's network.
"
        }
    }
}

/// The same question when the two hosts share a single network.
fn only_network_question(mode: Mode) -> &'static str {
    match mode {
        Mode::Arbitrated => {
            "Use it as the switched network (iSCSI, and the fallback for replication)?"
        }
        Mode::FateShared => "Use this network to reach the other node?",
    }
}

/// The marker after a network in the lists.
fn network_tag(is_management: bool, kind: LinkKind) -> &'static str {
    match (is_management, kind) {
        (true, _) => " [management]",
        (false, LinkKind::Cable) => " (looks like a cable between the hosts)",
        (false, LinkKind::PeerOnly) => " (only the other host was seen on it)",
        (false, _) => "",
    }
}

/// One network of a list, without its number.
fn network_entry(n: &PeerNetwork, kind: LinkKind) -> String {
    format!(
        "{} ({}): local {}, peer {}{}",
        n.name,
        vlan_label(n.vlan),
        n.local_ip,
        n.peer_ip,
        network_tag(n.is_management, kind)
    )
}

/// The wizard's opening paragraph, wrapped by width: the peer's name sets
/// the length of its first line, so a fixed break overran 80 columns.
fn wizard_intro(peer_label: &str) -> String {
    crate::layout::wrap(
        &format!(
            "This wizard runs on both hosts: here, then on {peer_label}. It erases one disk on \
             each host and creates a shared SR \"twinstor\", whose data DRBD (the Linux disk \
             replication) keeps identical on both hosts. Nothing is changed until you confirm; \
             Ctrl-C quits."
        ),
        80,
    )
}

/// The line that names the only network the other host was found on,
/// wrapped under its text: a long network name overran 80 columns.
fn found_peer_line(peer_ip: IpAddr, name: &str, vlan: &str) -> String {
    crate::layout::wrap_hanging(
        &format!("Found the other host at {peer_ip} on \"{name}\" ({vlan})."),
        2,
        80,
    )
}

/// A refusal of a client probe list, as the wizard prints it under the
/// question, wrapped: an address's reason runs to several hundred columns.
fn probe_refusal_line(text: &str, hint: &str) -> String {
    format!(
        "  {}",
        crate::layout::wrap_hanging(&format!("{text}; {hint}"), 2, 80)
    )
}

/// A numbered list entry, wrapped under its text so that a long network
/// name does not push the line past the screen.
fn list_entry(number: usize, text: &str) -> String {
    let prefix = format!("  {number}) ");
    format!(
        "{prefix}{}",
        crate::layout::wrap_hanging(text, prefix.len(), 80)
    )
}

/// Whether picking this network as the switched one asks for a
/// confirmation: in arbitrated mode, a network that is or may be the cable
/// belongs to the next question.
fn switched_pick_needs_confirmation(mode: Mode, kind: LinkKind) -> bool {
    mode == Mode::Arbitrated && matches!(kind, LinkKind::Cable | LinkKind::PeerOnly)
}

/// What the wizard says before that confirmation.
fn switched_pick_caution(name: &str, kind: LinkKind) -> String {
    let text = if kind == LinkKind::Cable {
        format!(
            "\"{name}\" looks like the cable between the two hosts. The cable is the next \
             question; here, pick the network that goes through a switch."
        )
    } else {
        format!(
            "Only the other host was seen on \"{name}\". If it is the cable between the two \
             hosts, it is the next question; here, pick the network that goes through a switch."
        )
    };
    format!("  {}", crate::layout::wrap_hanging(&text, 2, 80))
}

/// Why a shared network is not offered as the direct link. A cable has no
/// gateway on it and never carries the management traffic.
fn not_a_direct_link(
    is_switched_pick: bool,
    is_management: bool,
    on_gateway_network: bool,
) -> Option<&'static str> {
    if is_switched_pick {
        Some("it is the switched network, which carries iSCSI and the fallback for replication")
    } else if is_management {
        Some("it is the management network, which goes through a switch")
    } else if on_gateway_network {
        Some("it is the gateway's network, which goes through a switch")
    } else {
        None
    }
}

/// The lines under the direct-link list that say which networks are
/// missing from it, and why.
fn not_listed_note(left_out: &[(&str, &str)]) -> Option<String> {
    let lines: Vec<String> = left_out
        .iter()
        .filter(|(name, _)| !name.is_empty())
        .map(|(name, why)| {
            format!(
                "  {}",
                crate::layout::wrap_hanging(&format!("(\"{name}\" is not listed: {why}.)"), 2, 80)
            )
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The default answer of the direct-link list: the only candidate addressed
/// as a cable, when there is exactly one. Anything else would be a guess.
fn direct_link_default(kinds: &[LinkKind]) -> Option<usize> {
    let mut cables = kinds
        .iter()
        .enumerate()
        .filter(|(_, k)| **k == LinkKind::Cable)
        .map(|(i, _)| i);
    match (cables.next(), cables.next()) {
        (Some(i), None) => Some(i),
        _ => None,
    }
}

/// The name of the picked network when it is addressed as a cable. A
/// network that only may be one is left to what the routes say.
fn picked_cable<'a>(
    picked: Option<usize>,
    nets: &'a [PeerNetwork],
    kinds: &[LinkKind],
) -> Option<&'a str> {
    let i = picked?;
    (kinds.get(i) == Some(&LinkKind::Cable)).then(|| nets[i].name.as_str())
}

/// Whether the typed answer keeps fate-shared mode on a network that can
/// fail alone. Anything else goes back to the wiring question.
fn keeps_fate_shared(typed: &str) -> bool {
    typed
        .trim()
        .eq_ignore_ascii_case(crate::layout::SEPARATE_NETWORK_CONFIRMATION)
}

/// Whether to tell an arbitrated pool that its switched network is not the
/// gateway's, and offer another pick: with the cable down, replication
/// falls back to a network that can fail while the gateway still answers.
fn switched_network_off_gateway(
    mode: Mode,
    picked: Option<usize>,
    fate: &crate::layout::GatewayFate,
) -> bool {
    mode == Mode::Arbitrated
        && picked.is_some()
        && matches!(fate, crate::layout::GatewayFate::Separate { .. })
}

const SWITCHED_NOT_GATEWAY_NOTE: &str = "\
  note: this network is not the gateway's. If you can, pick the gateway's
        network here: a host that loses both the cable and that network then
        also loses the gateway, and knows it is the one cut off.";

/// The note for a fate-shared pool with no default gateway: the ping targets
/// decide alone, so they must sit on the replication network.
const TARGETS_ONLY_NOTE: &str = "\
  note: this pool has no default gateway, so the ping targets asked below are
        the only tiebreaker. Give addresses on this network (a switch IP, for
        example): a target on another network would let both hosts keep
        running when this one fails.";

/// The mode line of the summary.
fn mode_summary(direct_ip: Option<IpAddr>, separate_network: bool) -> String {
    match (direct_ip, separate_network) {
        (Some(d), _) => format!(
            "arbitrated: replication on the direct link to {d},\n\
             \x20          iSCSI and the fallback on the peer address above"
        ),
        (None, false) => "fate-shared (one network)".to_string(),
        (None, true) => "fate-shared, kept on a network separate from the gateway's".to_string(),
    }
}

/// What a host is told when the other one already runs TwinStor.
fn second_host_announcement(peer: &str, inherited: bool) -> String {
    let what_next = if inherited {
        format!(
            "Shared settings are inherited from it; you only choose this host's disk\n\
             and paste the CHAP password {peer} printed."
        )
    } else {
        format!("Have the CHAP password {peer} printed ready to paste when asked below.")
    };
    format!(
        "{peer} already runs TwinStor and is waiting for this host.\n\
         This host joins it as the second host and creates the shared SR.\n\
         {what_next}"
    )
}

/// What the first host's operator chose for the networks between the hosts.
struct NetworkChoices {
    peer_ip: IpAddr,
    local_ip: Option<IpAddr>,
    direct_ip: Option<IpAddr>,
    /// Fate-shared mode kept, by typed confirmation, on a network that can
    /// fail while the gateway still answers.
    separate_network: bool,
}

/// Ask which network reaches the other host. Returns the peer's address,
/// this host's when known, and the index of the picked network in `nets`.
fn ask_peer_network(
    nets: &[PeerNetwork],
    kinds: &[LinkKind],
    mode: Mode,
) -> Result<(IpAddr, Option<IpAddr>, Option<usize>)> {
    if nets.len() >= 2 {
        print!("{}", network_question(mode));
        for (i, n) in nets.iter().enumerate() {
            println!("{}", list_entry(i + 1, &network_entry(n, kinds[i])));
        }
        loop {
            let a = ask("Choice", Some("1"))?; // management sorts first
            let i = match a.parse::<usize>() {
                Ok(k) if k >= 1 && k <= nets.len() => k - 1,
                _ => {
                    println!("  pick a number from the list");
                    continue;
                }
            };
            let n = &nets[i];
            // The hint can be wrong on a quiet switched network, so the
            // operator may insist.
            if switched_pick_needs_confirmation(mode, kinds[i]) {
                println!("{}", switched_pick_caution(&n.name, kinds[i]));
                if !ask_yes_no(
                    &format!("  Use \"{}\" as the switched network anyway?", n.name),
                    false,
                )? {
                    continue;
                }
            }
            return Ok((n.peer_ip, Some(n.local_ip), Some(i)));
        }
    } else if let Some(n) = nets.first() {
        println!(
            "{}",
            found_peer_line(n.peer_ip, &n.name, &vlan_label(n.vlan))
        );
        if ask_yes_no(only_network_question(mode), true)? {
            Ok((n.peer_ip, Some(n.local_ip), Some(0)))
        } else {
            Ok((ask_ip("Other node's IP address")?, None, None))
        }
    } else {
        // No XAPI data (not a 2-host pool, or toolstack down): ask directly.
        println!("Could not detect the other host automatically.");
        Ok((ask_ip("Other node's IP address")?, None, None))
    }
}

/// The first host's network questions: the wiring first, then the network
/// that reaches the other host (whose role depends on the wiring), then the
/// direct link in arbitrated mode. Fate-shared mode on a network that can
/// fail while the gateway still answers needs a typed confirmation, whether
/// it was chosen outright or as the way out of the direct-link question;
/// without it the questions start again.
async fn ask_first_host_networks(
    nets: &[PeerNetwork],
    kinds: &[LinkKind],
    peer: &str,
) -> Result<NetworkChoices> {
    use crate::layout::{FateSharedCheck, SEPARATE_NETWORK_CONFIRMATION};
    let hint = wiring_hint(nets, kinds);
    loop {
        print!("{TOPOLOGY_QUESTION}");
        if let Some(hint) = &hint {
            println!("{hint}");
        }
        let mode = loop {
            match parse_mode(&ask("Choice", default_mode(kinds))?) {
                Some(mode) => break mode,
                None => println!("  answer 1 (fate-shared) or 2 (arbitrated)"),
            }
        };
        if mode == Mode::Arbitrated {
            println!("\n{ARBITRATED_MODE_NOTE}");
        }
        println!();
        let (peer_ip, local_ip, picked, fate) = loop {
            let (peer_ip, local_ip, picked) = ask_peer_network(nets, kinds, mode)?;
            let fate = crate::layout::observe_gateway_fate(peer_ip).await;
            if switched_network_off_gateway(mode, picked, &fate) {
                println!("{SWITCHED_NOT_GATEWAY_NOTE}");
                if nets.len() >= 2 && ask_yes_no("  Pick another network?", false)? {
                    println!();
                    continue;
                }
            }
            break (peer_ip, local_ip, picked, fate);
        };
        if mode == Mode::Arbitrated {
            println!();
            if let Some(direct_ip) = resolve_direct_link(nets, kinds, peer_ip, peer, true).await? {
                return Ok(NetworkChoices {
                    peer_ip,
                    local_ip,
                    direct_ip: Some(direct_ip),
                    separate_network: false,
                });
            }
            // The operator left arbitrated mode for fate-shared.
        }
        let cable = picked_cable(picked, nets, kinds);
        let mut separate_network = false;
        match crate::layout::fate_shared_check(&fate, cable.is_some()) {
            FateSharedCheck::NeedsOverride => {
                println!(
                    "\n{}",
                    crate::layout::separate_network_warning(peer_ip, &fate, cable)
                );
                let typed = ask(
                    &format!(
                        "Type '{SEPARATE_NETWORK_CONFIRMATION}' to keep fate-shared mode on this \
                         network (anything else\ngoes back to the wiring question)"
                    ),
                    None,
                )?;
                if !keeps_fate_shared(&typed) {
                    println!("\nBack to the wiring question.\n");
                    continue;
                }
                separate_network = true;
            }
            FateSharedCheck::TargetsOnly => println!("{TARGETS_ONLY_NOTE}"),
            FateSharedCheck::Fits | FateSharedCheck::Unchecked => {}
        }
        return Ok(NetworkChoices {
            peer_ip,
            local_ip,
            direct_ip: None,
            separate_network,
        });
    }
}

/// Run the interactive wizard. Returns `Some(params)` when a (re)install
/// should proceed, `None` when the session was handled in place (status
/// shown, uninstall performed, or the user quit).
pub async fn run() -> Result<Option<SetupParams>> {
    if std::path::Path::new("/etc/twinstor/twinstor.toml").exists() {
        let pair = crate::setup::live_pair_state().await;
        let daemon_active = cmd_output("systemctl", &["is-active", "twinstor"])
            .await
            .is_ok_and(|s| s.trim() == "active");
        let state = install_state(
            &pair,
            crate::setup::own_shared_setup_published().await,
            crate::setup::inherited_shared_setup().await.is_some(),
            daemon_active,
        );
        let peer = peer_host_name()
            .await
            .unwrap_or_else(|| "the other host".to_string());
        show_current_install(&state, &peer).await;
        let (lines, default) = install_menu(&state, &peer);
        for l in &lines {
            println!("{l}");
        }
        let choice = ask("Choice", Some(default))?;
        match choice.to_lowercase().as_str() {
            "u" if menu_offers(&lines, "u") => {
                let keep = ask_yes_no("Keep the backing data (skip deleting the volume)?", false)?;
                // uninstall has its own confirmation prompt. The interactive
                // path never forces past the VM-safety check.
                crate::uninstall::run_uninstall(false, keep, false).await?;
                return Ok(None);
            }
            "r" if menu_offers(&lines, "r") => {
                println!();
                // The menu read "no SR" from lookups that also read a failed
                // or slow XAPI as "none". Stopping this host's target and DRBD
                // is only safe when XAPI positively says no SR exists.
                if !crate::xapi::twinstor_sr_absent_confirmed(crate::setup::TARGET_IQN).await {
                    return Err(crate::render::CliError::new(
                        "XAPI did not confirm that the pool has no TwinStor SR, so setup did \
                         not stop anything on this host; nothing was changed"
                            .to_string(),
                        "check that `xe sr-list` answers on this host, then run setup again",
                    )
                    .into());
                }
                crate::uninstall::release_for_rerun().await;
            }
            _ => {
                println!("nothing changed.");
                return Ok(None);
            }
        }
    }

    print_banner();
    println!("TwinStor interactive setup. Press Enter to accept defaults.\n");
    crate::preflight::run(true).await?;
    let peer_label = peer_host_name()
        .await
        .unwrap_or_else(|| "the other host".to_string());
    println!("{}\n", wizard_intro(&peer_label));

    // 1. The other node and the network that carries replication + iSCSI.
    // TwinStor mirrors storage between the two hosts, so it needs the address of
    // the *other* one. Auto-detect the networks both hosts share, default to
    // management, and let the operator pick a dedicated (e.g. VLAN) network.
    println!("This host pairs with the other XCP-ng host in the pool.");
    let nets = detect_peer_networks().await;
    // If the other node already ran setup it published its cluster-shared
    // choices to the pool DB. When present, this is the second node: inherit
    // those choices (topology, network, ping targets, sync) instead of re-asking
    // them, so the operator only picks this host's own backing device (+ pastes
    // the CHAP password). None = first node / no handoff: ask everything.
    let inherited = crate::setup::inherited_shared_setup().await;
    // What the first host's operator answers; a second host follows it.
    let mut first_direct_ip: Option<IpAddr> = None;
    let mut separate_network = false;
    // Whether the operator was told that the other host already runs
    // TwinStor: once, and before the first question.
    let mut peer_announced = false;

    let (peer_ip, local_ip): (IpAddr, Option<IpAddr>) = if let Some(inh) = &inherited {
        // Match the same replication network the first node chose, keyed by the
        // IP it published, so both ends agree without another prompt.
        if let Some(n) = nets.iter().find(|n| n.peer_ip == inh.peer_ip) {
            println!(
                "{}",
                crate::render::wrap_after(
                    "",
                    &format!(
                        "The other node is already set up; reaching it at {} on \"{}\".",
                        n.peer_ip, n.name
                    )
                )
            );
            (n.peer_ip, Some(n.local_ip))
        } else {
            // Published IP matches no detected shared network (topology changed,
            // or toolstack view differs): use it directly, detect our local IP.
            println!(
                "The other node is already set up at {} (network not auto-matched).",
                inh.peer_ip
            );
            (inh.peer_ip, None)
        }
    } else {
        // The bridge reads, the pings and the port probes below take a
        // few seconds with nothing else on the screen.
        println!("Checking how the two hosts are wired...");
        // No handoff record, yet the other host may already run TwinStor
        // (the record is cleared once both hosts are set up): its DRBD port
        // answers on one of the shared networks.
        for n in &nets {
            if peer_drbd_listening(n.peer_ip).await {
                println!("{}\n", second_host_announcement(&peer_label, false));
                peer_announced = true;
                break;
            }
        }
        let kinds = classify_links(&nets).await;
        // The first host: the wiring question comes before the network one,
        // because what the picked network carries depends on the mode.
        let first = ask_first_host_networks(&nets, &kinds, &peer_label).await?;
        first_direct_ip = first.direct_ip;
        separate_network = first.separate_network;
        (first.peer_ip, first.local_ip)
    };
    println!();

    // Reassure the operator this is the second node: it joins the node that is
    // already up and creates the shared SR, and just needs node A's CHAP
    // password. An inherited handoff is the strong signal; fall back to a live
    // DRBD-port probe when there is none (e.g. the key was already cleared).
    let peer_already_up =
        inherited.is_some() || peer_announced || peer_drbd_listening(peer_ip).await;
    let peer_name = peer_label;
    if peer_already_up && !peer_announced {
        println!(
            "{}\n",
            second_host_announcement(&peer_name, inherited.is_some())
        );
    }

    // 1b. Topology mode. Inherited from the first node when this is the second
    // node (it must match), otherwise asked above: fate-shared (one network,
    // which includes a stacked or MLAG switch pair) is the default; arbitrated
    // is for a cable between the two hosts.
    let direct_ip: Option<IpAddr> = if let Some(inh) = &inherited {
        if inh.arbitrated {
            println!(
                "Topology: arbitrated, chosen on {peer_name}: replication uses a direct cable\n\
                 between the two hosts, with the switched network as a fallback."
            );
            Some(follow_inherited_direct_link(&nets, peer_ip, &peer_name, inh.direct_ip).await?)
        } else {
            println!(
                "Topology: fate-shared, chosen on {peer_name}: one network carries everything."
            );
            // The mode was decided on the first host. Where it sits on a
            // network that can fail while the gateway still answers, say so
            // and follow, instead of failing this host on a choice already
            // made.
            let fate = crate::layout::observe_gateway_fate(peer_ip).await;
            if crate::layout::fate_shared_check(&fate, false)
                == crate::layout::FateSharedCheck::NeedsOverride
            {
                println!(
                    "\n{}",
                    crate::layout::followed_separate_network_warning(
                        peer_ip,
                        &fate,
                        &crate::layout::Decided::FirstHost(peer_name.clone()),
                    )
                );
                separate_network = true;
            }
            None
        }
    } else {
        first_direct_ip
    };
    if inherited.is_some() {
        println!();
    }

    // 2. Backing device: a free whole disk or a free partition (on the system
    // disk, only a TwinStor-labeled one or the carve below). Partition contents
    // are shown so a partition holding data is obvious before it is wiped.
    // There is no "carve from a VG" fallback: it would consume an existing
    // SR's free space.
    let mut disks = candidate_disks();
    // Disks consumed by a local SR are silently excluded above; surface them so
    // "why isn't my big disk offered?" has an answer and a remedy. An empty one
    // (the installer's default local SR, never used) can be destroyed here.
    let mut blockers = local_sr_blockers();
    if offer_to_free_empty_local_srs(&blockers).await? {
        disks = candidate_disks();
        blockers = local_sr_blockers();
    }
    let sr_note = sr_blocker_note(&blockers);
    if disks.is_empty() {
        // No spare disk and no free partition, but the system disk may carry a
        // large unallocated tail (the usual single-disk install where local
        // storage was skipped). Offer to carve the backing partition from it
        // rather than giving up. This is the only place the wizard touches the
        // system disk, so it takes a stricter, typed confirmation than the wipe
        // step, and only ever adds a partition in verified-free space (it never
        // moves or resizes an existing one).
        if let Some((disk, start, end, size)) = system_disk_free_region() {
            let size_gb = size / 1_000_000_000;
            println!("\nNo spare disk or free partition was found, but the system disk");
            println!("/dev/{disk} has {size_gb} GB of unallocated free space, the usual");
            println!("layout when local storage is skipped at install time.");
            println!("\nTwinStor can carve a {size_gb} GB backing partition from it. This puts");
            println!("the replicated storage on the same disk as dom0, which is fine for a");
            println!("single-box edge or demo deployment but has trade-offs to know:");
            println!("  - dom0 and the storage share this disk's I/O and bandwidth");
            println!("  - TwinStor disables the disk's volatile write cache for durability,");
            println!("    which then also applies to dom0's own writes on this disk");
            println!("  - a failure of this disk takes out the OS and the local replica at");
            println!("    once (the peer node still holds a full copy)");
            println!("\nThe partition is created in free space only; existing partitions are");
            println!("not touched. It is wiped on setup like any backing device.");
            let confirm = ask(
                &format!(
                    "\nType 'I confirm' to create a {size_gb} GB partition on /dev/{disk} (anything else skips)"
                ),
                None,
            )?;
            if confirm.eq_ignore_ascii_case("i confirm") {
                println!("\nCreating backing partition on /dev/{disk} ...");
                run_cmd(
                    "parted",
                    &[
                        "-s",
                        "-a",
                        "optimal",
                        &format!("/dev/{disk}"),
                        "mkpart",
                        "twinstor-data",
                        &format!("{start}B"),
                        &format!("{end}B"),
                    ],
                )
                .await
                .context("carving backing partition on the system disk")?;
                // Re-read the table and let udev publish the by-id / by-partlabel
                // aliases before candidate_disks() looks for them.
                let _ = run_cmd("partprobe", &[&format!("/dev/{disk}")]).await;
                let _ = run_cmd("udevadm", &["settle"]).await;
                disks = candidate_disks();
            } else {
                println!("Skipped: no partition created.");
            }
        }
    }
    if disks.is_empty() {
        let hint = sr_note
            .as_deref()
            .map(|n| format!("\n\n{n}"))
            .unwrap_or_default();
        bail!(
            "no free disk or partition found for the backing device. Either:\n\
             - dedicate a spare disk, or create a free partition on a data disk, or\n\
             - to use free space on the system disk, create a partition there and\n\
               label it for TwinStor, e.g.:\n\
               parted /dev/<systemdisk> mkpart twinstor-data <start> <end>\n\
             then re-run setup.{hint}"
        );
    }
    if let Some(note) = &sr_note {
        println!("\n{note}");
    }
    println!("\nBacking device (all data on the chosen target will be erased):");
    for (i, d) in disks.iter().enumerate() {
        let id = d
            .by_id
            .as_ref()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_else(|| "no stable id, not recommended".into());
        let kind = if d.is_partition { "partition" } else { "disk" };
        let contents = if d.fstype.is_empty() {
            "empty".to_string()
        } else {
            format!("has {}", d.fstype)
        };
        let marker = if d.on_system {
            "  (OS disk, labeled)"
        } else {
            ""
        };
        // The stable name goes on its own line: with it the line ran past an
        // 80-column console.
        println!(
            "  {}) /dev/{:<12} {:>6} GB  {:<9} {:<8} {:<20}{}",
            i + 1,
            d.kernel,
            d.size_gb,
            kind,
            contents,
            d.model,
            marker
        );
        println!("       {id}");
    }
    let default_choice = if disks.len() == 1 {
        Some("1".to_string())
    } else {
        None
    };
    let backing_device: PathBuf = loop {
        let answer = ask("Choice", default_choice.as_deref())?;
        if let Ok(n) = answer.parse::<usize>()
            && n >= 1
            && n <= disks.len()
        {
            let d = &disks[n - 1];
            break d
                .by_id
                .clone()
                .unwrap_or_else(|| PathBuf::from(format!("/dev/{}", d.kernel)));
        }
        println!("  pick a number from the list");
    };

    // 3. Options. Full sync, ping targets and the DRBD port are cluster-shared,
    // so the second node inherits them from the first instead of re-asking; only
    // the CHAP password is always prompted (it is a secret, never published).
    let full_sync = match &inherited {
        Some(inh) => inh.full_sync,
        None => ask_yes_no(
            "\nCopy this host's whole disk to the other host, instead of starting from\n\
             two empty disks? Only when the disks hold data to keep; fresh disks: no",
            false,
        )?,
    };
    // When the peer is already up this is the second node: the first node's
    // password is required, and checked against the value it published.
    let chap_password = if peer_already_up {
        Some(ask_second_node_chap(
            &peer_name,
            inherited.as_ref().and_then(|i| i.chap_check.as_deref()),
        )?)
    } else {
        let chap = crate::pool_join::ask_secret(
            "CHAP password (Enter: generate one; typing is not shown)",
        )?;
        let chap = crate::setup::normalize_chap_paste(&chap);
        if chap.is_empty() { None } else { Some(chap) }
    };
    // The gateway is pinged before the tiebreaker question. When it does not
    // answer, the client probes are asked first: they are one list for both
    // hosts (the second host takes the first one's), and they are tried
    // first as tiebreaker too.
    let silent_gateway: Option<String> = match crate::setup::detect_default_gateway().await {
        Some(gw) if inherited.is_none() && !crate::setup::answers_ping(&gw).await => Some(gw),
        _ => None,
    };
    let existing_probes = crate::client_probe::local();
    let client_probes: Vec<Ipv4Addr> = match (&inherited, &silent_gateway) {
        (Some(inh), _) => inh.client_probes.clone(),
        (None, Some(gw)) => {
            let mut not_probes = vec![peer_ip];
            not_probes.extend(direct_ip);
            ask_client_probes(gw, direct_ip.is_some(), &not_probes, &existing_probes).await?
        }
        (None, None) => Vec::new(),
    };
    // An answering address on the client network is required: without one
    // the wizard does not go on until one answers or the operator types the
    // override.
    let effective_probes = if inherited.is_some() || !client_probes.is_empty() {
        client_probes.clone()
    } else {
        existing_probes.clone()
    };
    let mut not_probes = vec![peer_ip];
    not_probes.extend(direct_ip);
    let (client_probes, allow_silent_client_network) = insist_on_answering_target(
        crate::setup::detect_default_gateway().await.as_deref(),
        &not_probes,
        client_probes,
        &effective_probes,
        inherited.is_some(),
    )
    .await?;
    let have_probe = !client_probes.is_empty() || !existing_probes.is_empty();
    let mut allow_no_tiebreaker = false;
    let ping_targets: Vec<IpAddr> = if let Some(inh) = &inherited {
        // Cluster-shared choice made on the first node. If it accepted a
        // no-tiebreaker deployment (no targets and no gateway on this network
        // either), follow it here with a warning instead of failing the
        // second node's setup on a decision already taken.
        if inh.ping_targets.is_empty() && crate::setup::detect_default_gateway().await.is_none() {
            println!(
                "\nWARNING: inheriting a deployment with no partition tiebreaker (no ping\n\
                 targets and no default gateway). Any replication interruption freezes\n\
                 storage until both nodes are back."
            );
            allow_no_tiebreaker = true;
        }
        inh.ping_targets.clone()
    } else {
        let gateway = crate::setup::detect_default_gateway().await;
        match &gateway {
            Some(gw) => println!(
                "\nIf the two hosts lose sight of each other, each pings the gateway\n\
                 ({gw}) to decide which one keeps running (the tiebreaker). You can add\n\
                 other always-on addresses on the gateway's network (a switch, a second\n\
                 router). Do not enter the other host's addresses."
            ),
            None => println!(
                "\nWARNING: no default gateway detected. If the two hosts lose sight of each\n\
                 other, each pings an always-on address to decide which one keeps running\n\
                 (the tiebreaker). With none, this host freezes its storage on any\n\
                 replication interruption, including the other host simply dying (a\n\
                 1-host failure becomes a full outage). Do not enter the other host's\n\
                 addresses."
            ),
        }
        if silent_gateway.is_some() {
            println!("{}", silent_gateway_tiebreaker_note(have_probe));
        }
        // Addresses that prove nothing about this host's reach: the other
        // host's (it may be the one cut off), the direct link's, and this
        // host's own.
        let mut not_targets = host_ipv4_addrs()
            .await
            .into_iter()
            .map(IpAddr::V4)
            .collect::<Vec<_>>();
        not_targets.push(peer_ip);
        not_targets.extend(direct_ip);
        not_targets.extend(nets.iter().map(|n| n.peer_ip));
        let mut targets = Vec::new();
        loop {
            let prompt = if gateway.is_some() {
                "Other always-on addresses, separated by spaces or commas (Enter to skip)"
            } else {
                "Always-on local IPs to probe, separated by spaces or commas (required here; \
                 or type 'no-tiebreaker' to accept freeze-on-disconnect)"
            };
            let ping_raw = ask(prompt, Some(""))?;
            if gateway.is_none() && ping_raw.trim() == "no-tiebreaker" {
                println!(
                    "  Accepted: with no tiebreaker, any replication interruption freezes\n\
                     \x20 this node's storage until the peer returns; HA will not restart\n\
                     \x20 VMs anywhere."
                );
                allow_no_tiebreaker = true;
                break;
            }
            for t in ping_raw.split([',', ' ', '\t']).filter(|t| !t.is_empty()) {
                match t.parse::<IpAddr>() {
                    Ok(ip) if not_targets.contains(&ip) => println!(
                        "  ignoring {ip}: it belongs to one of the two hosts or the direct link, \
                         so it cannot tell which host is cut off"
                    ),
                    Ok(ip) => targets.push(ip),
                    Err(_) => println!("  ignoring invalid IP: {t}"),
                }
            }
            // In fate-shared mode a ping target that can answer while the
            // network to the other host is down lets both hosts keep
            // serving. Say so here; setup would refuse it at the very end.
            // A layout kept by the typed confirmation is past that check.
            if direct_ip.is_none() && !separate_network {
                let objections = crate::layout::ping_target_objections(peer_ip, &targets).await;
                let notes = drop_objected_targets(&mut targets, &objections);
                if !notes.is_empty() {
                    for note in notes {
                        println!("{note}");
                    }
                    continue;
                }
            }
            if gateway.is_some() || !targets.is_empty() {
                break;
            }
            println!("  A tiebreaker is required on a network with no default gateway.");
        }
        targets
    };
    // The DRBD replication port is an advanced setting kept out of the interactive
    // flow (override with --drbd-port); the second node inherits the first's.
    let drbd_port: Option<u16> = inherited.as_ref().map(|i| i.drbd_port);

    // 4. Summary + explicit destructive confirmation
    println!("\nSummary:");
    println!("  peer:    {peer_ip}");
    println!(
        "{}",
        crate::render::wrap_after("  mode:    ", &mode_summary(direct_ip, separate_network))
    );
    println!("  device:  {} (will be wiped)", backing_device.display());
    println!(
        "  sync:    {}",
        if full_sync {
            "full initial sync"
        } else {
            "skip (fresh devices)"
        }
    );
    println!(
        "  CHAP:    {}",
        if chap_password.is_some() {
            "provided"
        } else {
            "auto-generated"
        }
    );
    println!(
        "  ping:    {}",
        ping_summary(&ping_targets, allow_no_tiebreaker)
    );
    if have_probe {
        println!(
            "{}",
            crate::render::wrap_after(
                "  probes:  ",
                &format!(
                    "{} (client probes, pinged beside the gateway)",
                    crate::client_probe::shown(if client_probes.is_empty() {
                        &existing_probes
                    } else {
                        &client_probes
                    })
                )
            )
        );
    }
    if allow_silent_client_network {
        println!(
            "{}",
            crate::render::wrap_after(
                "  client:  ",
                &format!(
                    "nothing answers ping on the client network (going on without, {})",
                    crate::setup::SILENT_CLIENT_NETWORK_FLAG
                )
            )
        );
    }
    let params = SetupParams {
        peer_ip,
        backing_device: Some(backing_device),
        local_ip,
        drbd_port,
        full_sync,
        chap_password,
        ping_targets,
        client_probes,
        direct_ip,
        allow_separate_replication_network: separate_network,
        allow_no_tiebreaker,
        allow_silent_client_network,
        from_wizard: true,
        yes: true,
        force_device: false,
    };
    println!("\nSame setup without questions (for scripts, or to run it yourself):");
    println!("  {}", crate::setup::equivalent_command(&params));
    let confirm = ask("\nType 'yes' to proceed (anything else aborts)", None)?;
    if confirm != "yes" {
        bail!("aborted by user");
    }
    println!();

    Ok(Some(params))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// The text on one line, so that a check does not depend on where a
    /// wrapped sentence breaks.
    fn flat(text: &str) -> String {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn an_existing_config_is_read_fail_closed() {
        use crate::setup::PairState;
        let sr = PairState {
            sr_exists: true,
            ..Default::default()
        };
        let uptodate = PairState {
            local_uptodate: true,
            ..Default::default()
        };
        let connected = PairState {
            connected: true,
            ..Default::default()
        };
        let nothing = PairState::default();
        // A renamed SR still found by its uuid or IQN reads Live, whatever
        // else is true.
        assert_eq!(install_state(&sr, true, true, true), InstallState::Live);
        assert_eq!(install_state(&sr, false, false, false), InstallState::Live);
        // The first host after its part: handoff published, service up.
        assert_eq!(
            install_state(&uptodate, true, false, true),
            InstallState::WaitingForPeer
        );
        // No SR found, but DRBD holds a current copy here: Live, never
        // Unfinished.
        assert_eq!(
            install_state(&uptodate, false, false, true),
            InstallState::Live
        );
        assert_eq!(
            install_state(&connected, false, false, false),
            InstallState::Live
        );
        assert_eq!(
            install_state(&uptodate, true, false, false),
            InstallState::Live
        );
        // The second host after a failed SR creation: the first host's
        // handoff is still there.
        assert_eq!(
            install_state(&connected, false, true, true),
            InstallState::SecondUnfinished
        );
        // Nothing live: the first host whose window was closed during the
        // wait, or any setup that stopped early.
        assert_eq!(
            install_state(&nothing, true, false, false),
            InstallState::Unfinished
        );
        assert_eq!(
            install_state(&nothing, false, false, true),
            InstallState::Unfinished
        );
    }

    #[test]
    fn a_live_pair_is_never_offered_a_rerun() {
        let (lines, d) = install_menu(&InstallState::Live, "host-a");
        assert_eq!(d, "q");
        assert!(!menu_offers(&lines, "r"), "{lines:?}");
        assert!(menu_offers(&lines, "u"));
        assert!(lines.iter().any(|l| l.contains("replace-backing")));
        let (lines, d) = install_menu(&InstallState::WaitingForPeer, "host-a");
        assert_eq!(d, "q");
        assert!(!menu_offers(&lines, "r"), "{lines:?}");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("`twinstor setup` on host-a"))
        );
        let (lines, d) = install_menu(&InstallState::SecondUnfinished, "host-a");
        assert_eq!(d, "q", "a live DRBD never defaults to a re-run");
        assert!(menu_offers(&lines, "r"));
        let (lines, d) = install_menu(&InstallState::Unfinished, "host-a");
        assert_eq!(d, "r");
        assert!(lines[0].contains("run setup again"), "{lines:?}");
        assert!(menu_offers(&lines, "u") && menu_offers(&lines, "q"));
    }

    #[test]
    fn the_second_host_follows_the_first_hosts_direct_link() {
        let first = Some(ip("10.99.99.1"));
        assert_eq!(
            inherited_link_action(first, true, true),
            InheritedLink::Use(ip("10.99.99.1"))
        );
        // The first host configured both ends, but the cable is wrong.
        assert_eq!(
            inherited_link_action(first, false, true),
            InheritedLink::NoAnswer(ip("10.99.99.1"))
        );
        // A first host that configured only its own end.
        assert_eq!(
            inherited_link_action(first, false, false),
            InheritedLink::ConfigureHere
        );
        // A first host that published no address: set up this end, never
        // fall back to fate-shared.
        assert_eq!(
            inherited_link_action(None, false, false),
            InheritedLink::ConfigureHere
        );
    }

    #[test]
    fn a_silent_client_network_needs_the_typed_word() {
        let first_wrapped = silent_client_network_insistence(Some("192.0.2.1"), "", false);
        let first = first_wrapped.replace('\n', " ");
        assert!(first.starts_with("WARNING: nothing on the client network answers"));
        assert!(first.contains("the default gateway (192.0.2.1) does not answer ping"));
        assert!(first.contains("'silent-client-network'"));
        assert!(first.contains("client probes"));
        assert!(!first.contains("To go on anyway"));
        assert!(!first.contains("Enter again to continue"));
        let second_wrapped =
            silent_client_network_insistence(Some("192.0.2.1"), "192.0.2.10", true);
        let second = second_wrapped.replace('\n', " ");
        assert!(second.contains("nor the client probe (192.0.2.10) answers ping"));
        assert!(second.contains("the first host's list"));
        assert!(
            first_wrapped
                .lines()
                .chain(second_wrapped.lines())
                .all(|l| l.len() <= 80)
        );
    }

    #[test]
    fn the_tiebreaker_question_says_what_a_silent_gateway_decides() {
        assert!(silent_gateway_tiebreaker_note(true).contains("tried\nfirst"));
        assert!(silent_gateway_tiebreaker_note(false).contains("decides nothing"));
        for text in [
            silent_gateway_tiebreaker_note(true),
            silent_gateway_tiebreaker_note(false),
        ] {
            assert!(text.lines().all(|l| l.chars().count() <= 80), "{text}");
        }
    }

    #[test]
    fn the_summary_shows_the_tiebreakers_actually_chosen() {
        assert_eq!(ping_summary(&[], false), "the default gateway");
        assert_eq!(ping_summary(&[], true), "none (no tiebreaker accepted)");
        assert_eq!(
            ping_summary(&[ip("192.0.2.250"), ip("192.0.2.251")], false),
            "the default gateway, and 192.0.2.250, 192.0.2.251"
        );
    }

    #[test]
    fn an_objected_ping_target_is_dropped_and_named() {
        let good: IpAddr = "192.0.2.10".parse().unwrap();
        let bad: IpAddr = "198.51.100.7".parse().unwrap();
        let mut targets = vec![good, bad];
        let objections = vec![(bad, "leaves by xenbr2".to_string())];
        let notes = drop_objected_targets(&mut targets, &objections);
        assert_eq!(targets, vec![good]);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("198.51.100.7"));
        assert!(notes[0].contains("leaves by xenbr2"));
        assert!(notes[0].lines().all(|l| l.len() <= 80));
        // Nothing objected: nothing removed, nothing said.
        assert!(drop_objected_targets(&mut targets, &[]).is_empty());
        assert_eq!(targets, vec![good]);
    }

    #[test]
    fn the_topology_question_matches_the_docs() {
        let q = TOPOLOGY_QUESTION;
        // A stacked or MLAG pair is one network: fate-shared.
        assert!(q.contains("MLAG"));
        assert!(!q.contains("redundant networks"));
        assert!(q.contains("#pick-your-topology"));
        assert!(q.lines().all(|l| l.len() <= 80));
        // The docs' lead: the cable decides, not the number of switches.
        assert!(q.contains(
            "The number of switches or network cards does\n\
             not decide the mode. What decides is a direct cable between the two hosts:"
        ));
        assert!(
            q.contains("  1) fate-shared: without one. Replication runs on the gateway's network,")
        );
        assert!(q.contains("  2) arbitrated: with one. Replication runs on the cable,"));
        // The bare question made an operator with a switch and a cable
        // answer "no": it does not label the choices.
        assert!(!q.contains("no, because") && !q.contains("yes, because"));
        // The reason follows, in the docs' words.
        assert!(q.contains("each one pings the gateway to know\nwhether it is the one cut off"));
        assert!(q.contains("only if a host that loses the\nother also loses the gateway"));
        // Arbitrated is defined by the direct cable, never by a storage
        // network: its option says one switch is enough and names neither.
        let start = q.find("  2) arbitrated").unwrap();
        let end = start + q[start..].find("\nWhy:").unwrap();
        let arbitrated = &q[start..end];
        assert!(arbitrated.contains("One switch and the cable are\n     enough"));
        assert!(arbitrated.contains("a second switch is optional"));
        for word in ["storage", "VLAN", "its own network", "separate"] {
            assert!(!arbitrated.contains(word), "{word}");
        }
        assert!(!q.contains("storage switches or a storage VLAN"));
        assert!(q.contains(
            "A storage network on its own switches or VLAN is not enough alone: add the\n\
             direct cable and choose 2"
        ));
        // Nothing steers a pool that has a cable to fate-shared.
        assert!(!q.contains("most setups") && !q.contains("If unsure"));
    }

    #[test]
    fn only_the_two_choices_answer_the_topology_question() {
        for a in ["1", " 1 ", "f", "F", "fate-shared", "Fate-Shared"] {
            assert_eq!(parse_mode(a), Some(Mode::FateShared), "{a}");
        }
        for a in ["2", " 2 ", "a", "A", "arbitrated", "Arbitrated"] {
            assert_eq!(parse_mode(a), Some(Mode::Arbitrated), "{a}");
        }
        // A typo, or Enter with no default, never picks a mode.
        for a in ["", "yes", "y", "n", "2)", "2.", "two", "22", "12", "0", "3"] {
            assert_eq!(parse_mode(a), None, "{a}");
        }
    }

    #[test]
    fn the_default_mode_follows_what_the_networks_look_like() {
        use LinkKind::*;
        // Nothing looks like a cable: fate-shared.
        assert_eq!(default_mode(&[]), Some("1"));
        assert_eq!(default_mode(&[Switched, Unknown]), Some("1"));
        // A network addressed as a cable: arbitrated.
        assert_eq!(default_mode(&[Switched, Cable]), Some("2"));
        assert_eq!(default_mode(&[PeerOnly, Cable]), Some("2"));
        // A network that only may be one: the operator has to say.
        assert_eq!(default_mode(&[Switched, PeerOnly]), None);
    }

    fn net(name: &str, peer: &str, management: bool) -> PeerNetwork {
        PeerNetwork {
            name: name.to_string(),
            vlan: -1,
            local_ip: ip("198.51.100.1"),
            peer_ip: ip(peer),
            is_management: management,
            point_to_point: false,
            device: "eth3".to_string(),
            peer_pif: String::new(),
        }
    }

    #[test]
    fn the_wiring_hint_is_a_fact_only_for_a_point_to_point_link() {
        use LinkKind::*;
        let nets = [
            net("Pool-wide network associated with eth0", "192.0.2.12", true),
            net(
                "Pool-wide network associated with eth3",
                "198.51.100.2",
                false,
            ),
        ];
        let fact = wiring_hint(&nets, &[Switched, Cable]).unwrap();
        assert!(flat(&fact).contains("eth3\" (local 198.51.100.1, peer 198.51.100.2) looks like"));
        assert!(flat(&fact).ends_with("with a cable, choose 2."));
        // The bridge's table alone: a condition, not a statement.
        let hedged = wiring_hint(&nets, &[Switched, PeerOnly]).unwrap();
        assert!(flat(&hedged).starts_with("Only the other host was seen on \"Pool-wide"));
        assert!(flat(&hedged).ends_with("If it is a cable between the two hosts, choose 2."));
        assert!(!flat(&hedged).contains("looks like a cable"));
        for hint in [&fact, &hedged] {
            assert!(hint.lines().all(|l| l.len() <= 80), "{hint}");
        }
        // The netmask wins over the table when both are there.
        let both = [
            net("net-a", "198.51.100.2", false),
            net("net-b", "203.0.113.2", false),
        ];
        assert!(
            wiring_hint(&both, &[PeerOnly, Cable])
                .unwrap()
                .contains("\"net-b\"")
        );
        assert_eq!(wiring_hint(&nets, &[Switched, Unknown]), None);
    }

    #[test]
    fn the_arbitrated_note_says_which_network_carries_what() {
        let note = ARBITRATED_MODE_NOTE;
        assert!(note.contains("replication runs over the direct cable"));
        assert!(note.contains("storage traffic (iSCSI) to the other host"));
        assert!(note.contains("fallback path for replication"));
        assert!(note.lines().all(|l| l.len() <= 80));
        // No hold while pool HA still hears the other host: a router outage
        // with the switch up pauses nothing.
        assert!(!note.contains("handled the same way"));
        assert!(note.contains("router outage seen by both hosts while the switch still works"));
        assert!(note.contains("pauses\nnothing"), "{note}");
        // No line ends half-way through a sentence's clause.
        assert!(
            note.lines()
                .all(|l| l.len() >= 40 || l.starts_with("https://") || l.ends_with(':')),
            "{note}"
        );
    }

    #[test]
    fn the_network_question_names_what_the_answer_carries() {
        let arbitrated = network_question(Mode::Arbitrated);
        assert!(arbitrated.contains("switched network"));
        assert!(arbitrated.contains("(iSCSI)") && arbitrated.contains("fallback path"));
        assert!(arbitrated.contains("do not pick it here"));
        let fate_shared = network_question(Mode::FateShared);
        assert!(fate_shared.contains("replication") && fate_shared.contains("(iSCSI)"));
        assert!(fate_shared.contains("gateway's network"));
        for text in [
            arbitrated,
            fate_shared,
            SWITCHED_NOT_GATEWAY_NOTE,
            TARGETS_ONLY_NOTE,
        ] {
            assert!(text.lines().all(|l| l.len() <= 80), "{text}");
        }
        assert!(only_network_question(Mode::Arbitrated).contains("switched network"));
        assert!(!only_network_question(Mode::FateShared).contains("switched"));
        // No note tells the operator to put a ping target on a cable.
        assert!(!SWITCHED_NOT_GATEWAY_NOTE.contains("ping target"));
    }

    #[test]
    fn a_cable_is_told_from_a_switched_network() {
        // Other devices behind the port: a switch, even with a /30.
        assert_eq!(link_kind(false, true, Some(2)), LinkKind::Switched);
        assert_eq!(link_kind(true, true, Some(1)), LinkKind::Switched);
        // A point-to-point netmask, readable bridge or not.
        assert_eq!(link_kind(true, false, None), LinkKind::Cable);
        assert_eq!(link_kind(true, false, Some(0)), LinkKind::Cable);
        assert_eq!(link_kind(true, true, Some(0)), LinkKind::Cable);
        // Only the peer behind the port: a cable, or a switch with only
        // the two hosts on it. A weaker kind of evidence.
        assert_eq!(link_kind(false, true, Some(0)), LinkKind::PeerOnly);
        // An empty table proves nothing, and neither does an unreadable one.
        assert_eq!(link_kind(false, false, Some(0)), LinkKind::Unknown);
        assert_eq!(link_kind(false, false, None), LinkKind::Unknown);
        assert_eq!(link_kind(false, true, None), LinkKind::Unknown);

        // The management network is the switched one, and a VLAN is never
        // taken for a cable, whatever its netmask: neither is probed.
        assert_eq!(preset_link_kind(true, -1), Some(LinkKind::Switched));
        assert_eq!(preset_link_kind(true, 12), Some(LinkKind::Switched));
        assert_eq!(preset_link_kind(false, 12), Some(LinkKind::Unknown));
        assert_eq!(preset_link_kind(false, 0), Some(LinkKind::Unknown));
        assert_eq!(preset_link_kind(false, -1), None);

        let fdb = " port  VLAN  MAC                Age\n\
                   \x20   1     0  aa:bb:cc:00:00:01    3\n\
                   \x20   2     0  aa:bb:cc:00:00:02    1\n";
        assert!(mac_on_port(fdb, "1", "AA:BB:CC:00:00:01"));
        // A guest of the pool behind the cable port (its MAC known to XAPI
        // as a VIF) is not another device; an unknown MAC is.
        let guest = " port  VLAN  MAC                Age\n\
                    \x20   1     0  aa:bb:cc:00:00:01    3\n\
                    \x20   1     0  ee:cf:9a:12:34:56    5\n";
        let vifs = parse_vif_macs("ee:cf:9a:12:34:56, 7a:00:00:00:00:01,,garbage");
        assert_eq!(vifs.len(), 2);
        let mut allowed = vec!["aa:bb:cc:00:00:01".to_string()];
        assert_eq!(foreign_macs(guest, "1", &allowed).len(), 1);
        allowed.extend(vifs);
        assert!(foreign_macs(guest, "1", &allowed).is_empty());
        assert!(!mac_on_port(fdb, "2", "aa:bb:cc:00:00:01"));
        assert!(!mac_on_port("", "1", "aa:bb:cc:00:00:01"));
        assert!(!mac_on_port(fdb, "1", ""));
    }

    #[test]
    fn a_nic_with_vlans_resolves_to_its_untagged_pif() {
        let pifs = [
            ("uuid-vlan".to_string(), "12".to_string()),
            ("uuid-nic".to_string(), "-1".to_string()),
        ];
        assert_eq!(untagged_pif(&pifs).as_deref(), Some("uuid-nic"));
        assert_eq!(untagged_pif(&pifs[..1]), None);
        assert_eq!(untagged_pif(&[]), None);
    }

    #[test]
    fn the_lists_say_what_a_network_is_and_stay_on_the_screen() {
        use LinkKind::*;
        assert_eq!(network_tag(true, Switched), " [management]");
        assert!(network_tag(false, Cable).contains("looks like a cable"));
        // The hedged tag states what was seen, not what the network is.
        assert_eq!(
            network_tag(false, PeerOnly),
            " (only the other host was seen on it)"
        );
        assert_eq!(network_tag(false, Switched), "");
        assert_eq!(network_tag(false, Unknown), "");

        let short = list_entry(
            2,
            &network_entry(&net("net-A", "198.51.100.2", false), Cable),
        );
        assert_eq!(
            short,
            "  2) net-A (untagged): local 198.51.100.1, peer 198.51.100.2 (looks like a cable\n\
             \x20    between the hosts)"
        );
        // XCP-ng's default network names, with the longest tag.
        let mut long = net(
            "Pool-wide network associated with eth3",
            "198.51.100.2",
            false,
        );
        long.local_ip = ip("192.168.100.101");
        long.peer_ip = ip("192.168.100.102");
        long.vlan = 1234;
        for kind in [Cable, PeerOnly, Switched] {
            let entry = list_entry(10, &network_entry(&long, kind));
            assert!(entry.lines().all(|l| l.len() <= 80), "{entry}");
            assert!(
                entry.lines().skip(1).all(|l| l.starts_with("      ")),
                "{entry}"
            );
        }
        long.is_management = true;
        let entry = list_entry(1, &network_entry(&long, Switched));
        assert!(entry.ends_with("[management]") && entry.contains("(VLAN 1234)"));
        assert!(entry.lines().all(|l| l.len() <= 80), "{entry}");
    }

    #[test]
    fn a_likely_cable_picked_as_the_switched_network_is_questioned() {
        use LinkKind::*;
        for kind in [Cable, PeerOnly] {
            assert!(switched_pick_needs_confirmation(Mode::Arbitrated, kind));
            // In fate-shared mode the routes decide, after the pick.
            assert!(!switched_pick_needs_confirmation(Mode::FateShared, kind));
        }
        for kind in [Switched, Unknown] {
            assert!(!switched_pick_needs_confirmation(Mode::Arbitrated, kind));
        }
        let fact = switched_pick_caution("net-A", Cable);
        assert!(flat(&fact).starts_with("\"net-A\" looks like the cable between the two hosts."));
        let hedged = switched_pick_caution("Pool-wide network associated with eth3", PeerOnly);
        assert!(flat(&hedged).starts_with("Only the other host was seen on \"Pool-wide"));
        assert!(flat(&hedged).contains("If it is the cable"));
        for text in [&fact, &hedged] {
            assert!(flat(text).contains("pick the network that goes through a switch"));
            assert!(
                text.lines().all(|l| l.len() <= 80 && l.starts_with("  ")),
                "{text}"
            );
        }
    }

    /// The texts whose length depends on a name or an address stay within
    /// 80 columns, with the same words (seen at 82, 92 and 423 columns on a
    /// test pool).
    #[test]
    fn the_wizard_texts_that_carry_names_fit_80_columns() {
        let intro = wizard_intro("xcp-ng-demo-1");
        assert!(
            flat(&intro).starts_with(
                "This wizard runs on both hosts: here, then on xcp-ng-demo-1. It erases one disk \
                 on each host"
            ),
            "{intro}"
        );
        assert!(flat(&intro).ends_with("Nothing is changed until you confirm; Ctrl-C quits."));
        let found = found_peer_line(
            "192.168.1.49".parse().unwrap(),
            "Pool-wide network associated with eth0",
            "untagged",
        );
        assert_eq!(
            flat(&found),
            "Found the other host at 192.168.1.49 on \"Pool-wide network associated with \
             eth0\" (untagged)."
        );
        let refusal = probe_refusal_line(
            "192.168.1.47 cannot stand for the client network: it belongs to one of the two \
             hosts or to the direct link, so it answers whenever that host or the cable is up, \
             whatever the client network does",
            "name an always-on address on the gateway's network instead",
        );
        assert!(
            refusal.starts_with("  192.168.1.47 cannot stand"),
            "{refusal}"
        );
        for text in [&intro, &found, &refusal] {
            assert!(text.lines().count() > 1, "{text}");
            assert!(text.lines().all(|l| l.chars().count() <= 80), "{text}");
        }
    }

    #[test]
    fn the_direct_link_list_leaves_out_what_goes_through_a_switch() {
        // The network picked as the switched one.
        assert!(
            not_a_direct_link(true, true, false)
                .unwrap()
                .contains("switched network")
        );
        // The management network and the gateway's network: never a cable.
        assert!(
            not_a_direct_link(false, true, false)
                .unwrap()
                .contains("management network")
        );
        assert!(
            not_a_direct_link(false, false, true)
                .unwrap()
                .contains("gateway's network")
        );
        assert_eq!(not_a_direct_link(false, false, false), None);

        let note = not_listed_note(&[
            ("net-LAN", not_a_direct_link(true, true, false).unwrap()),
            (
                "Pool-wide network associated with eth1",
                not_a_direct_link(false, false, true).unwrap(),
            ),
        ])
        .unwrap();
        assert!(flat(&note).starts_with("(\"net-LAN\" is not listed: it is the switched network,"));
        assert!(flat(&note).contains("eth1\" is not listed: it is the gateway's network"));
        assert!(
            note.lines().all(|l| l.len() <= 80 && l.starts_with("  ")),
            "{note}"
        );
        // A peer address typed by hand matches no network: nothing to explain.
        assert_eq!(not_listed_note(&[]), None);
    }

    #[test]
    fn the_direct_link_default_is_the_only_network_addressed_as_a_cable() {
        use LinkKind::*;
        assert_eq!(direct_link_default(&[Cable]), Some(0));
        assert_eq!(direct_link_default(&[Cable, PeerOnly, Unknown]), Some(0));
        // Two of them, or none: a guess.
        assert_eq!(direct_link_default(&[Cable, Cable]), None);
        assert_eq!(direct_link_default(&[PeerOnly]), None);
        assert_eq!(direct_link_default(&[Unknown, Switched]), None);
        assert_eq!(direct_link_default(&[]), None);
    }

    #[test]
    fn fate_shared_on_a_cable_is_kept_only_by_the_typed_phrase() {
        use LinkKind::*;
        let nets = [
            net("net-LAN", "192.0.2.12", true),
            net("net-cable", "198.51.100.2", false),
        ];
        // Only a network addressed as a cable is called one.
        assert_eq!(
            picked_cable(Some(1), &nets, &[Switched, Cable]),
            Some("net-cable")
        );
        assert_eq!(picked_cable(Some(1), &nets, &[Switched, PeerOnly]), None);
        assert_eq!(picked_cable(Some(0), &nets, &[Switched, Cable]), None);
        // An address typed by hand.
        assert_eq!(picked_cable(None, &nets, &[Switched, Cable]), None);

        for typed in ["fate-shared", " Fate-Shared "] {
            assert!(keeps_fate_shared(typed), "{typed}");
        }
        // Anything else goes back to the wiring question.
        for typed in ["", "yes", "y", "1", "fate shared", "arbitrated"] {
            assert!(!keeps_fate_shared(typed), "{typed}");
        }
    }

    #[test]
    fn an_arbitrated_pool_is_told_when_its_switched_network_is_not_the_gateways() {
        use crate::layout::GatewayFate;
        let separate = GatewayFate::Separate {
            how: "is on xenbr2, and the gateway is on xenbr0".to_string(),
        };
        let shared = GatewayFate::Shared {
            dev: "xenbr0".to_string(),
        };
        assert!(switched_network_off_gateway(
            Mode::Arbitrated,
            Some(1),
            &separate
        ));
        assert!(!switched_network_off_gateway(
            Mode::Arbitrated,
            Some(0),
            &shared
        ));
        // No gateway, or unreadable routes: nothing to prefer.
        assert!(!switched_network_off_gateway(
            Mode::Arbitrated,
            Some(1),
            &GatewayFate::NoGateway
        ));
        // An address typed by hand has no other network to offer.
        assert!(!switched_network_off_gateway(
            Mode::Arbitrated,
            None,
            &separate
        ));
        // Fate-shared mode has its own check.
        assert!(!switched_network_off_gateway(
            Mode::FateShared,
            Some(1),
            &separate
        ));
    }

    #[test]
    fn the_summary_says_what_each_network_carries() {
        let arbitrated = mode_summary(Some(ip("192.168.100.102")), false);
        assert!(
            arbitrated.starts_with("arbitrated: replication on the direct link to 192.168.100.102")
        );
        assert!(arbitrated.contains("iSCSI and the fallback on the peer address above"));
        // As printed, after the "  mode:    " label.
        let printed = format!("  mode:    {arbitrated}");
        assert!(printed.lines().all(|l| l.len() <= 80), "{printed}");
        assert!(
            printed
                .lines()
                .nth(1)
                .unwrap()
                .starts_with("           iSCSI")
        );
        assert_eq!(mode_summary(None, false), "fate-shared (one network)");
        assert!(mode_summary(None, true).contains("separate from the gateway"));
    }

    #[test]
    fn a_host_that_finds_the_other_one_running_is_told_so() {
        let inherited = second_host_announcement("host-a", true);
        assert!(inherited.starts_with("host-a already runs TwinStor and is waiting"));
        assert!(inherited.contains("Shared settings are inherited from it"));
        let bare = second_host_announcement("host-a", false);
        assert!(bare.contains("Have the CHAP password host-a printed ready"));
        assert!(!bare.contains("inherited"));
    }

    #[test]
    fn a_device_the_wizard_would_not_offer_is_refused_with_the_reason() {
        let offered = DeviceFacts {
            offered: true,
            ..Default::default()
        };
        assert_eq!(device_refusal(&offered), None);
        let why = |f: DeviceFacts| device_refusal(&f).expect("refused");
        assert!(
            why(DeviceFacts {
                busy: true,
                ..Default::default()
            })
            .contains("mounted")
        );
        assert!(
            why(DeviceFacts {
                sr: Some("Local storage".into()),
                lvm_pv: true,
                ..Default::default()
            })
            .contains("\"Local storage\"")
        );
        assert!(
            why(DeviceFacts {
                lvm_pv: true,
                ..Default::default()
            })
            .contains("LVM")
        );
        assert!(
            why(DeviceFacts {
                holders: true,
                ..Default::default()
            })
            .contains("stacked")
        );
        assert!(
            why(DeviceFacts {
                on_os_disk: true,
                ..Default::default()
            })
            .contains("system disk")
        );
        assert!(
            why(DeviceFacts {
                has_partitions: true,
                ..Default::default()
            })
            .contains("wipefs -a")
        );
        assert!(why(DeviceFacts::default()).contains("not a free local disk"));
    }

    #[test]
    fn blockers_group_by_sr() {
        let b = |dev: &str, uuid: &str| SrBlocker {
            dev: dev.into(),
            uuid: uuid.into(),
            name: Some("Local storage".into()),
        };
        let g = group_blockers(&[
            b("/dev/sda", "u1"),
            b("/dev/nvme0n1p3", "u2"),
            b("/dev/sdb", "u1"),
        ]);
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].0, "u1");
        assert_eq!(g[0].2, vec!["/dev/sda", "/dev/sdb"]);
        assert_eq!(g[1].2, vec!["/dev/nvme0n1p3"]);
    }

    fn pif(kv: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        kv.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn only_a_free_cabled_nic_can_take_a_new_direct_link() {
        let free = [
            ("device", "eth4"),
            ("physical", "true"),
            ("VLAN", "-1"),
            ("carrier", "true"),
            ("IP", ""),
            ("VLAN-slave-of", ""),
            ("bond-slave-of", "<not in database>"),
        ];
        assert_eq!(
            direct_link_exclusion(&pif(&free), KernelLink::Unread, 0),
            None
        );
        let with = |k: &'static str, v: &'static str| {
            let mut p = pif(&free);
            p.insert(k.to_string(), v.to_string());
            p
        };
        // A NIC that only carries VM traffic: link up and no IP as well.
        assert!(
            direct_link_exclusion(&pif(&free), KernelLink::Unread, 2)
                .unwrap()
                .contains("VM traffic")
        );
        assert!(
            direct_link_exclusion(&with("carrier", "false"), KernelLink::Unread, 0)
                .unwrap()
                .contains("no link")
        );
        assert!(
            direct_link_exclusion(&with("IP", "192.0.2.5"), KernelLink::Unread, 0)
                .unwrap()
                .contains("192.0.2.5")
        );
        assert!(
            direct_link_exclusion(&with("VLAN-slave-of", "OpaqueRef:1"), KernelLink::Unread, 0)
                .unwrap()
                .contains("VLAN")
        );
        assert!(
            direct_link_exclusion(&with("bond-slave-of", "OpaqueRef:2"), KernelLink::Unread, 0)
                .unwrap()
                .contains("bond")
        );
        assert!(
            direct_link_exclusion(&with("management", "true"), KernelLink::Unread, 0).is_some()
        );
        // The kernel's answer wins over XAPI's carrier: a NIC gone from the
        // host (seen on a lab host whose XAPI still read carrier true) and a
        // link the kernel sees down are never offered; a link up is offered
        // even when XAPI says otherwise.
        assert!(
            direct_link_exclusion(&pif(&free), KernelLink::Absent, 0)
                .unwrap()
                .contains("no such device")
        );
        assert!(
            direct_link_exclusion(&pif(&free), KernelLink::Down, 0)
                .unwrap()
                .contains("no link")
        );
        assert_eq!(
            direct_link_exclusion(&with("carrier", "false"), KernelLink::Up, 0),
            None
        );
    }

    #[test]
    fn nic_lines_show_speed_and_reason() {
        let n = NicChoice {
            device: "eth4".into(),
            speed_mbps: Some(25000),
            exclusion: None,
        };
        assert_eq!(nic_choice_line(&n).trim_end(), "eth4     25000 Mb/s");
        let n = NicChoice {
            device: "eth1".into(),
            speed_mbps: None,
            exclusion: Some("no link".into()),
        };
        assert_eq!(
            nic_choice_line(&n),
            "eth1     speed unknown, not offered: no link"
        );
    }

    #[test]
    fn only_the_peer_may_sit_behind_a_direct_link_port() {
        let fdb = " port  VLAN  MAC                Age\n\
                   \x20   1     0  aa:bb:cc:00:00:01    3\n\
                   \x20   2     0  aa:bb:cc:00:00:02    1\n\
                   \x20   2     0  aa:bb:cc:00:00:03   12\n\
                   LOCAL     0  aa:bb:cc:00:00:09    0\n";
        // Port 1 sees only the peer (case does not matter).
        assert!(foreign_macs(fdb, "1", &["AA:BB:CC:00:00:01".into()]).is_empty());
        // Port 2 sees two devices besides the peer: a switch port.
        assert_eq!(
            foreign_macs(fdb, "2", &["aa:bb:cc:00:00:01".into()]),
            vec!["aa:bb:cc:00:00:02", "aa:bb:cc:00:00:03"]
        );
        assert!(foreign_macs("", "1", &[]).is_empty());
    }

    #[test]
    fn nvme_path_nodes_are_never_candidates() {
        for name in ["nvme0c0n1", "nvme1c2n3", "nvme10c11n12"] {
            assert!(is_nvme_path_node(name), "{name}");
        }
        // Namespace heads and their partitions stay eligible.
        for name in [
            "nvme0n1",
            "nvme0n1p4",
            "nvme12n3",
            "sda",
            "md0",
            "nvme",
            "nvmec0n1",
            "nvme0cn1",
            "nvme0c0n",
        ] {
            assert!(!is_nvme_path_node(name), "{name}");
        }
        // The kernel's hidden flag excludes too, whatever the name.
        let dir = crate::heal_state::test_tmp_dir()
            .join(format!("twinstor-hidden-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!is_hidden_block("sdz", &dir), "no attribute: not hidden");
        std::fs::write(dir.join("hidden"), "0\n").unwrap();
        assert!(!is_hidden_block("sdz", &dir));
        std::fs::write(dir.join("hidden"), "1\n").unwrap();
        assert!(is_hidden_block("sdz", &dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn iscsi_luns_are_not_local_disks() {
        // The paths seen on a host during setup: its own SATA disk, and the
        // other host's TwinStor LUN after the iSCSI login.
        assert!(!is_network_disk_path(
            "/sys/devices/pci0000:00/0000:00:17.0/ata2/host1/target1:0:0/1:0:0:0/block/sda"
        ));
        assert!(is_network_disk_path(
            "/sys/devices/platform/host2/session4/target2:0:0/2:0:0:0/block/sdb"
        ));
        assert!(!is_network_disk_path(
            "/sys/devices/virtual/block/sessions/x"
        ));
        assert!(!is_network_disk_path("/sys/devices/session/block/sdc"));
    }

    #[test]
    fn md_arrays_are_not_treated_as_virtual() {
        // Software-RAID arrays must reach the candidate list; their member
        // disks are filtered out separately by the holders check.
        assert!(!is_virtual_device("md0"));
        assert!(!is_virtual_device("md127"));
        // Real backing disks stay eligible.
        assert!(!is_virtual_device("sda"));
        assert!(!is_virtual_device("nvme0n1"));
        // Virtual/frontend layers stay excluded.
        for name in [
            "loop0", "ram0", "dm-3", "drbd0", "sr0", "zram0", "nbd0", "td2", "xvda",
        ] {
            assert!(is_virtual_device(name), "{name} should be virtual");
        }
    }

    #[test]
    fn free_regions_parsed_largest_first() {
        // `parted -m unit B print free` style output: header, partitions, and
        // two free gaps (a tiny pre-first-partition gap and the big tail).
        let out = "BYT;\n\
            /dev/sda:256060514304B:scsi:512:512:gpt:ATA WUXIN G5 256GB:;\n\
            1:17408B:1048575B:1031168B:free;\n\
            1:1048576B:4296015871B:4294967296B:ext3::;\n\
            6:43504369664B:44601933823B:1097564160B:linux-swap(v1)::;\n\
            1:44601933824B:256060514304B:211458580480B:free;\n";
        let regions = parse_free_regions(out);
        // Only the two free gaps, largest first; partitions/header dropped.
        assert_eq!(regions.len(), 2);
        assert_eq!(regions[0], (44601933824, 256060514304, 211458580480));
        assert_eq!(regions[1], (17408, 1048575, 1031168));
    }

    #[test]
    fn free_regions_empty_when_none() {
        let out = "BYT;\n\
            /dev/sda:256060514304B:scsi:512:512:gpt:ATA WUXIN G5 256GB:;\n\
            1:1048576B:256060514304B:256059465728B:ext3::;\n";
        assert!(parse_free_regions(out).is_empty());
    }

    fn nic(device: &str, exclusion: Option<&str>) -> NicChoice {
        NicChoice {
            device: device.into(),
            speed_mbps: None,
            exclusion: exclusion.map(String::from),
        }
    }

    #[test]
    fn ready_network_wins_over_unconfigured_nic() {
        let out = decide_direct_link(&[ip("198.51.100.2")], &[nic("eth0", None)]);
        assert_eq!(out, DirectLinkOutcome::Ready(ip("198.51.100.2")));
    }

    #[test]
    fn every_free_nic_is_offered_and_none_is_picked() {
        let out = decide_direct_link(
            &[],
            &[
                nic("eth1", Some("its network carries VM traffic")),
                nic("eth3", None),
                nic("eth4", None),
            ],
        );
        assert_eq!(
            out,
            DirectLinkOutcome::NeedsConfig {
                devices: vec!["eth3".to_string(), "eth4".to_string()]
            }
        );
    }

    #[test]
    fn nothing_found_yields_none() {
        assert_eq!(decide_direct_link(&[], &[]), DirectLinkOutcome::None);
        // Only excluded NICs: nothing to offer either.
        assert_eq!(
            decide_direct_link(&[], &[nic("eth1", Some("no link"))]),
            DirectLinkOutcome::None
        );
    }

    #[test]
    fn peer_end_configured_only_when_blank_and_cabled() {
        let want: Ipv4Addr = "10.99.99.2".parse().unwrap();
        assert_eq!(peer_end_action("", true, None, want), PeerEnd::Configure);
        assert_eq!(
            peer_end_action("10.99.99.2", true, None, want),
            PeerEnd::Done
        );
        assert!(matches!(
            peer_end_action("192.0.2.7", true, None, want),
            PeerEnd::Refuse(_)
        ));
        assert!(matches!(
            peer_end_action("", false, None, want),
            PeerEnd::Refuse(_)
        ));
        // An unusable PIF (management, bond member, VLAN) is never touched,
        // even blank and cabled.
        assert_eq!(
            peer_end_action("", true, Some("it is part of a bond"), want),
            PeerEnd::Refuse("it is part of a bond".into())
        );
    }

    fn pif_map(kv: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        kv.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn only_an_empty_local_sr_of_this_host_may_be_destroyed() {
        let ok = SrFacts {
            known: true,
            shared: false,
            sr_type: "ext".into(),
            pbd_hosts: vec!["me".into()],
            vdis: Some(0),
            other_files: Some(vec![]),
            os_disk_not_gpt: false,
        };
        assert_eq!(destroy_refusal(&ok, "me"), None);
        let lvm = SrFacts {
            sr_type: "lvm".into(),
            other_files: None,
            ..ok
        };
        assert_eq!(
            destroy_refusal(&lvm, "me"),
            None,
            "lvm has no mount to read"
        );
        let ok = SrFacts {
            sr_type: "ext".into(),
            other_files: Some(vec![]),
            ..lvm
        };
        let refused = |f: SrFacts| destroy_refusal(&f, "me").is_some();
        assert!(refused(SrFacts {
            known: false,
            ..Default::default()
        }));
        assert!(refused(SrFacts {
            shared: true,
            ..ok_clone(&ok)
        }));
        assert!(refused(SrFacts {
            sr_type: "lvmoiscsi".into(),
            ..ok_clone(&ok)
        }));
        assert!(refused(SrFacts {
            pbd_hosts: vec!["me".into(), "peer".into()],
            ..ok_clone(&ok)
        }));
        assert!(refused(SrFacts {
            vdis: Some(1),
            ..ok_clone(&ok)
        }));
        assert!(refused(SrFacts {
            vdis: None,
            ..ok_clone(&ok)
        }));
        assert!(refused(SrFacts {
            other_files: Some(vec!["debian.iso".into()]),
            ..ok_clone(&ok)
        }));
        assert!(refused(SrFacts {
            other_files: None,
            ..ok_clone(&ok)
        }));
        assert!(refused(SrFacts {
            os_disk_not_gpt: true,
            ..ok_clone(&ok)
        }));
    }

    fn ok_clone(f: &SrFacts) -> SrFacts {
        SrFacts {
            known: f.known,
            shared: f.shared,
            sr_type: f.sr_type.clone(),
            pbd_hosts: f.pbd_hosts.clone(),
            vdis: f.vdis,
            other_files: f.other_files.clone(),
            os_disk_not_gpt: f.os_disk_not_gpt,
        }
    }

    #[test]
    fn only_a_plain_physical_nic_can_be_a_link_end() {
        let plain = [
            ("physical", "true"),
            ("VLAN", "-1"),
            ("bond-slave-of", "<not in database>"),
            ("management", "false"),
        ];
        assert_eq!(pif_unusable(&pif_map(&plain)), None);
        let with = |k: &str, v: &str| {
            let mut m = pif_map(&plain);
            m.insert(k.into(), v.into());
            pif_unusable(&m)
        };
        assert!(with("management", "true").is_some());
        assert!(
            with("physical", "false").is_some(),
            "a bond master or VLAN PIF"
        );
        assert!(with("VLAN", "20").is_some());
        assert!(with("bond-slave-of", "OpaqueRef:1234").is_some());
        assert!(
            pif_unusable(&pif_map(&[])).is_some(),
            "unreadable: unusable"
        );
    }

    #[test]
    fn half_configured_link_needs_the_wizards_own_tag() {
        assert!(pif_tagged(&pif_map(&[(
            "other-config",
            "twinstor-direct-link: true"
        )])));
        assert!(pif_tagged(&pif_map(&[(
            "other-config",
            "foo: bar; twinstor-direct-link: true"
        )])));
        assert!(!pif_tagged(&pif_map(&[("other-config", "")])));
        assert!(!pif_tagged(&pif_map(&[])));
    }

    #[test]
    fn local_default_completes_the_peers_30() {
        let ip = |s: &str| s.parse::<Ipv4Addr>().unwrap();
        assert_eq!(default_local_dl(None, None), ip("10.99.99.1"));
        assert_eq!(
            default_local_dl(Some(ip("10.99.99.1")), Some("255.255.255.252")),
            ip("10.99.99.2")
        );
        assert_eq!(
            default_local_dl(Some(ip("10.20.0.6")), Some("255.255.255.252")),
            ip("10.20.0.5")
        );
        // Not a /30: the default, and the operator decides.
        assert_eq!(
            default_local_dl(Some(ip("10.20.0.6")), Some("255.255.255.0")),
            ip("10.99.99.1")
        );
    }

    #[test]
    fn instructions_use_uuid_not_device_and_warn() {
        let s = direct_link_instructions("eth0");
        // pif-reconfigure-ip requires uuid=; device= is an error.
        assert!(s.contains("pif-reconfigure-ip uuid=$PIF"));
        assert!(!s.contains("pif-reconfigure-ip device="));
        assert!(s.contains("management NIC")); // warns not to reconfigure it
        assert!(s.contains("10.99.99.1"));
        assert!(s.contains("10.99.99.2"));
        assert!(s.contains(DIRECT_LINK_NETMASK));
    }

    #[test]
    fn p2p_peer_flips_within_the_30() {
        assert_eq!(
            p2p_peer("198.51.100.1".parse().unwrap()),
            Some("198.51.100.2".parse().unwrap())
        );
        assert_eq!(
            p2p_peer("198.51.100.2".parse().unwrap()),
            Some("198.51.100.1".parse().unwrap())
        );
        // A different /30 block (.4-.7): usable hosts are .5 and .6.
        assert_eq!(
            p2p_peer("198.51.100.5".parse().unwrap()),
            Some("198.51.100.6".parse().unwrap())
        );
        // Network (.0) and broadcast (.3) addresses are not usable hosts.
        assert_eq!(p2p_peer("198.51.100.0".parse().unwrap()), None);
        assert_eq!(p2p_peer("198.51.100.3".parse().unwrap()), None);
    }

    #[test]
    fn p2p_collision_detects_same_30_only() {
        let existing: Vec<Ipv4Addr> = ["192.0.2.102", "198.51.100.2"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        // .1 shares the .0/30 with the existing .2, so it collides.
        assert_eq!(
            p2p_collision(&existing, "198.51.100.1".parse().unwrap()),
            Some("198.51.100.2".parse().unwrap())
        );
        // A different /30 (.4-.7) does not collide.
        assert_eq!(
            p2p_collision(&existing, "198.51.100.5".parse().unwrap()),
            None
        );
    }

    #[test]
    fn parses_pif_param_list_output() {
        let out = "\
uuid ( RO)                  : abc-123
                device ( RO): eth0
                    IP ( RO): 198.51.100.1
               netmask ( RO): 255.255.255.252
            management ( RW): false
               carrier ( RO): true";
        let m = parse_pif_param_list(out);
        assert_eq!(m.get("device").map(String::as_str), Some("eth0"));
        assert_eq!(m.get("IP").map(String::as_str), Some("198.51.100.1"));
        assert_eq!(m.get("management").map(String::as_str), Some("false"));
        assert_eq!(m.get("carrier").map(String::as_str), Some("true"));
        assert!(is_point_to_point(m.get("netmask").unwrap()));
    }

    #[test]
    fn point_to_point_only_for_30_and_31() {
        assert!(is_point_to_point("255.255.255.252"));
        assert!(is_point_to_point("255.255.255.254"));
        assert!(!is_point_to_point("255.255.255.0"));
    }

    #[test]
    fn xcp_install_disk_detected_by_label_convention() {
        // Real XCP-ng 8.3 layout: root-/logs-/swap-/BOOT- labels share a suffix;
        // the backup-root partition (sda2) is empty (no label). sdb is a plain
        // data disk that must not be mistaken for an OS disk.
        let out = "\
NAME=\"sda\" PKNAME=\"\" LABEL=\"\"\n\
NAME=\"sda1\" PKNAME=\"sda\" LABEL=\"root-efqgbm\"\n\
NAME=\"sda2\" PKNAME=\"sda\" LABEL=\"\"\n\
NAME=\"sda3\" PKNAME=\"sda\" LABEL=\"BOOT-EFQGBM\"\n\
NAME=\"sda5\" PKNAME=\"sda\" LABEL=\"logs-efqgbm\"\n\
NAME=\"sda6\" PKNAME=\"sda\" LABEL=\"swap-efqgbm\"\n\
NAME=\"sdb\" PKNAME=\"\" LABEL=\"\"\n\
NAME=\"sdb1\" PKNAME=\"sdb\" LABEL=\"my-data\"\n";
        let disks = parse_xcp_os_disks(out);
        assert!(disks.contains("sda"), "sda is an XCP-ng install disk");
        assert!(!disks.contains("sdb"), "sdb is a plain data disk");
    }

    #[test]
    fn root_label_alone_is_not_an_os_disk() {
        // A lone root- label (no boot/swap/logs sibling) is too weak a signal;
        // require the sibling to avoid excluding a user's data partition.
        let out = "\
NAME=\"sdc1\" PKNAME=\"sdc\" LABEL=\"root-of-my-stuff\"\n";
        assert!(parse_xcp_os_disks(out).is_empty());
    }

    #[test]
    fn sr_blockers_from_ext_mount_and_lvm_vg() {
        // EXT/file SR mounted under /run/sr-mount/<uuid>; LVM SR PV in a
        // VG_XenStorage-<uuid> volume group. Non-SR mounts/VGs are ignored.
        let mounts = "\
/dev/sda1 / ext3 rw 0 0\n\
/dev/nvme0n1p3 /run/sr-mount/1a2b3c4d-0000-1111-2222-333344445555 ext4 rw 0 0\n\
tmpfs /dev/shm tmpfs rw 0 0\n";
        let pvs = "\
  /dev/nvme1n1  VG_XenStorage-9f9f9f9f-aaaa-bbbb-cccc-ddddeeeeffff\n\
  /dev/sda4     twinstor-vg\n";
        let got = parse_sr_blockers(mounts, pvs);
        assert_eq!(got.len(), 2);
        // The installer's EXT local SR over several disks: its mount is a
        // device-mapper node (skipped), its PVs carry the SR uuid.
        let ext_mounts = "/dev/mapper/XSLocalEXT--b7a2eef2--fdef--c3d5--10ba--dcf0e4c440e4-b7a2eef2--fdef--c3d5--10ba--dcf0e4c440e4 /run/sr-mount/b7a2eef2-fdef-c3d5-10ba-dcf0e4c440e4 ext3 rw 0 0\n";
        let ext_pvs = "\
  /dev/sda  XSLocalEXT-b7a2eef2-fdef-c3d5-10ba-dcf0e4c440e4\n\
  /dev/sdb  XSLocalEXT-b7a2eef2-fdef-c3d5-10ba-dcf0e4c440e4\n\
  /dev/sdc  XSLocalEXT-b7a2eef2-fdef-c3d5-10ba-dcf0e4c440e4\n";
        let ext = parse_sr_blockers(ext_mounts, ext_pvs);
        assert_eq!(
            ext.iter().map(|(d, _)| d.as_str()).collect::<Vec<_>>(),
            ["/dev/sda", "/dev/sdb", "/dev/sdc"]
        );
        assert!(
            ext.iter()
                .all(|(_, u)| u == "b7a2eef2-fdef-c3d5-10ba-dcf0e4c440e4")
        );
        assert_eq!(
            got[0],
            (
                "/dev/nvme0n1p3".into(),
                "1a2b3c4d-0000-1111-2222-333344445555".into()
            )
        );
        assert_eq!(
            got[1],
            (
                "/dev/nvme1n1".into(),
                "9f9f9f9f-aaaa-bbbb-cccc-ddddeeeeffff".into()
            )
        );
    }

    #[test]
    fn iscsi_multipath_sr_is_not_a_local_blocker() {
        // The TwinStor SR (lvmoiscsi) reports its PV as a dm-multipath node;
        // it must not be flagged as a local SR to destroy.
        let pvs = "  /dev/disk/by-id/dm-name-36001405daa0000000000000000000000  VG_XenStorage-5e5e0005-0000-4000-8000-000000000005\n";
        assert!(parse_sr_blockers("", pvs).is_empty());
    }

    #[test]
    fn sr_blocker_note_answers_destroy_vs_forget() {
        let blockers = vec![SrBlocker {
            dev: "/dev/nvme0n1".into(),
            uuid: "abc".into(),
            name: Some("Local storage".into()),
        }];
        let note = sr_blocker_note(&blockers).unwrap();
        assert!(note.contains("/dev/nvme0n1"));
        assert!(note.contains("Local storage"));
        assert!(note.contains("sr-destroy"));
        assert!(note.contains("sr-forget"));
        assert!(sr_blocker_note(&[]).is_none());
        // An SR XAPI does not list (the TwinStor SR kept by --keep-data): said
        // so, with the commands that clear it.
        let kept = vec![SrBlocker {
            dev: "/dev/nvme0n1".into(),
            uuid: "23f361c6".into(),
            name: None,
        }];
        let note = sr_blocker_note(&kept).unwrap();
        let flat = note.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("XAPI does not list"), "{note}");
        assert!(flat.contains("uninstall --keep-data"), "{note}");
        assert!(
            note.contains("vgchange -an VG_XenStorage-23f361c6; wipefs -a /dev/nvme0n1"),
            "{note}"
        );
        assert!(note.lines().all(|l| l.chars().count() <= 80), "{note}");
    }
}
