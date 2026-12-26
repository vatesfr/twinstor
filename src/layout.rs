//! Whether a mode fits the network the two hosts reach each other on.
//!
//! Fate-shared mode keeps a host serving when it loses its peer but still
//! reaches the gateway or a ping target. That is safe only when the peer and
//! every such tiebreaker sit on the same network, so that losing one means
//! losing the others. The checks here read the routing table and say whether
//! the peer address is on the gateway's network and whether each ping target
//! leaves by the peer's network; setup, the wizard and `twinstor doctor`
//! share them.

use std::net::IpAddr;

use crate::state_machine::{default_route_dev, route_get_direct_dev};

/// The flag that keeps fate-shared mode on a network separate from the
/// gateway's, or with a ping target on another network.
pub(crate) const SEPARATE_NETWORK_FLAG: &str = "--allow-separate-replication-network";

/// The phrase the wizard asks for to keep fate-shared mode on such a network.
pub(crate) const SEPARATE_NETWORK_CONFIRMATION: &str = "fate-shared";

const MODE_DOCS: &str =
    "https://docs.vates.tech/tech-preview/twinstor/installation/#pick-your-topology";

/// Where an address of the other host sits relative to the default gateway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GatewayFate {
    /// Directly connected on the default route's device: the address and the
    /// gateway are on the same network.
    Shared { dev: String },
    /// Reached another way. `how` completes "the other host's address (X) ...".
    Separate { how: String },
    /// No default route through a gateway: there is no gateway to share a
    /// network with, and the ping targets alone are the tiebreaker.
    NoGateway,
    /// The routing table gave no answer to compare.
    Unknown(String),
}

/// The device of the gateway the hosts ping, from `ip route show default`.
#[derive(Debug, PartialEq, Eq)]
enum GatewayDev {
    Dev(String),
    /// No default route with a next hop.
    None,
    /// A default route that names no single device.
    Unclear,
}

/// The first default route that has a next hop decides: it is the gateway
/// setup shows and the one in use. A default route with no next hop (a
/// tunnel, a point-to-point device) has no gateway address to ping, so it
/// is passed over even when it is listed first. A multipath default has no
/// single device.
fn gateway_dev(default_route: &str) -> GatewayDev {
    let defaults: Vec<&str> = default_route
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("default"))
        .collect();
    let has_word = |line: &str, word: &str| line.split_whitespace().any(|w| w == word);
    if let Some(line) = defaults.iter().find(|l| has_word(l, "via")) {
        return match default_route_dev(line) {
            Some(dev) => GatewayDev::Dev(dev),
            None => GatewayDev::Unclear,
        };
    }
    if defaults.iter().any(|l| !has_word(l, "dev")) {
        GatewayDev::Unclear
    } else {
        GatewayDev::None
    }
}

/// Compare the route to the other host (`ip route get <address>`) with the
/// default route (`ip route show default`).
pub(crate) fn gateway_fate(route_get: &str, default_route: &str) -> GatewayFate {
    let gateway_dev = match gateway_dev(default_route) {
        GatewayDev::Dev(dev) => dev,
        GatewayDev::None => return GatewayFate::NoGateway,
        GatewayDev::Unclear => {
            return GatewayFate::Unknown("the default route names no single device".to_string());
        }
    };
    match route_get_direct_dev(route_get) {
        Ok(dev) if dev == gateway_dev => GatewayFate::Shared { dev },
        Ok(dev) => GatewayFate::Separate {
            how: format!("is on {dev}, and the gateway is on {gateway_dev}"),
        },
        Err(_) if route_dev(route_get).is_some() => GatewayFate::Separate {
            how: "is reached through a router, not on the gateway's own network".to_string(),
        },
        Err(why) => GatewayFate::Unknown(why),
    }
}

/// The device a unicast `ip route get` reply leaves by, directly connected
/// or through a next hop.
fn route_dev(route_get: &str) -> Option<String> {
    let line = route_get.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut words = line.split_whitespace();
    words.next()?.parse::<IpAddr>().ok()?;
    words.skip_while(|w| *w != "dev").nth(1).map(str::to_string)
}

/// An `ip route get` reply for one of this host's own addresses.
fn is_local_route(route_get: &str) -> bool {
    route_get
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .is_some_and(|l| l.split_whitespace().next() == Some("local"))
}

/// `ip route get <address>`, or why there is no reply to read.
async fn read_route_get(address: IpAddr) -> Result<String, String> {
    match crate::cmd::cmd_status_for("ip", &["route", "get", &address.to_string()], 5).await {
        Ok((true, out, _)) => Ok(out),
        Ok((false, _, err)) => Err(format!("no route to {address} ({})", err.trim())),
        Err(e) => Err(format!("`ip route get` did not run: {e}")),
    }
}

/// Read the two routes and compare them. A command that fails or does not
/// answer gives `Unknown`, never a verdict.
pub(crate) async fn observe_gateway_fate(address: IpAddr) -> GatewayFate {
    let route_get = match read_route_get(address).await {
        Ok(out) => out,
        Err(why) => return GatewayFate::Unknown(why),
    };
    let default_route =
        match crate::cmd::cmd_status_for("ip", &["route", "show", "default"], 5).await {
            Ok((true, out, _)) => out,
            Ok((false, _, err)) => {
                return GatewayFate::Unknown(format!(
                    "`ip route show default` failed ({})",
                    err.trim()
                ));
            }
            Err(e) => {
                return GatewayFate::Unknown(format!("`ip route show default` did not run: {e}"));
            }
        };
    gateway_fate(&route_get, &default_route)
}

/// What fate-shared mode on a network comes down to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FateSharedCheck {
    /// The other host is on the gateway's network: the mode fits.
    Fits,
    /// The network can fail while the gateway still answers: only with the
    /// operator's explicit choice.
    NeedsOverride,
    /// No default gateway: the ping targets are the only tiebreaker, and they
    /// have to sit on this network.
    TargetsOnly,
    /// Nothing to compare: setup goes on as before.
    Unchecked,
}

/// Decide from the routes, and from whether the network looks like a cable
/// between the two hosts. A cable has no third address, so no gateway or
/// ping target can sit on it, whatever the routes say.
pub(crate) fn fate_shared_check(fate: &GatewayFate, looks_like_cable: bool) -> FateSharedCheck {
    if looks_like_cable {
        return FateSharedCheck::NeedsOverride;
    }
    match fate {
        GatewayFate::Shared { .. } => FateSharedCheck::Fits,
        GatewayFate::Separate { .. } => FateSharedCheck::NeedsOverride,
        GatewayFate::NoGateway => FateSharedCheck::TargetsOnly,
        GatewayFate::Unknown(_) => FateSharedCheck::Unchecked,
    }
}

/// How a ping target relates to the network to the other host. A host
/// keeps serving when any target answers, so one that can answer while that
/// network is down lets both hosts serve through a split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetFate {
    /// It leaves by the peer address's device, directly or through a
    /// gateway on that network: it is lost with the peer.
    Shared,
    /// It leaves by another device. `how` completes "<target> ...".
    Separate { how: String },
    /// One of this host's own addresses: it always answers.
    Local,
    /// Nothing to compare (no route, or the peer is not directly connected).
    Unknown,
}

/// Compare the route to a ping target with the route to the other host
/// (both `ip route get` replies).
pub(crate) fn ping_target_fate(peer_route_get: &str, target_route_get: &str) -> TargetFate {
    if is_local_route(target_route_get) {
        return TargetFate::Local;
    }
    let (Ok(peer_dev), Some(target_dev)) = (
        route_get_direct_dev(peer_route_get),
        route_dev(target_route_get),
    ) else {
        return TargetFate::Unknown;
    };
    if target_dev == peer_dev {
        TargetFate::Shared
    } else {
        TargetFate::Separate {
            how: format!("leaves by {target_dev}, and the other host's address is on {peer_dev}"),
        }
    }
}

/// Why a ping target must not be used in fate-shared mode, as the words that
/// follow its address; None when it is fine or nothing can be compared.
pub(crate) fn ping_target_objection(fate: &TargetFate) -> Option<String> {
    match fate {
        TargetFate::Separate { how } => Some(how.clone()),
        TargetFate::Local => Some("is an address of this host, so it always answers".to_string()),
        TargetFate::Shared | TargetFate::Unknown => None,
    }
}

/// The ping targets that do not share the fate of the network to `peer`,
/// each with the reason. A route that cannot be read is never an objection.
pub(crate) async fn ping_target_objections(
    peer: IpAddr,
    targets: &[IpAddr],
) -> Vec<(IpAddr, String)> {
    let mut out = Vec::new();
    if targets.is_empty() {
        return out;
    }
    let Ok(peer_route) = read_route_get(peer).await else {
        return out;
    };
    for target in targets {
        if let Ok(target_route) = read_route_get(*target).await
            && let Some(why) = ping_target_objection(&ping_target_fate(&peer_route, &target_route))
        {
            out.push((*target, why));
        }
    }
    out
}

/// What the two hosts still reach when they lose each other on such a network.
fn tiebreaker_word(fate: &GatewayFate) -> &'static str {
    match fate {
        GatewayFate::NoGateway => "a ping target",
        _ => "the gateway",
    }
}

/// Break `text` at spaces so that no line is longer than `width`, for the
/// sentences whose length depends on names and addresses.
pub(crate) fn wrap(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut line_len = 0;
    for word in text.split_whitespace() {
        if line_len > 0 && line_len + 1 + word.len() > width {
            out.push('\n');
            line_len = 0;
        } else if line_len > 0 {
            out.push(' ');
            line_len += 1;
        }
        out.push_str(word);
        line_len += word.len();
    }
    out
}

/// `wrap` with every line after the first indented by `indent` spaces, the
/// total width staying within `width`.
pub(crate) fn wrap_hanging(text: &str, indent: usize, width: usize) -> String {
    wrap(text, width.saturating_sub(indent)).replace('\n', &format!("\n{}", " ".repeat(indent)))
}

/// One sentence on where the other host's address sits, for the messages.
/// What the routes say comes first; a network is called a cable only when
/// they say nothing.
fn where_sentence(peer: IpAddr, fate: &GatewayFate, cable: Option<&str>) -> String {
    match (fate, cable) {
        (GatewayFate::Separate { how }, _) => format!("The other host's address ({peer}) {how}."),
        (_, Some(name)) => format!("\"{name}\" looks like a cable between the two hosts."),
        (_, None) => format!("The other host's address ({peer}) is not on the gateway's network."),
    }
}

/// What both hosts do when the network between them fails alone.
fn risk_sentence(fate: &GatewayFate) -> String {
    format!(
        "If this network fails alone, the two hosts lose each other while both still reach {}. \
         Both keep running, their copies drift apart, and one side's recent writes are discarded \
         when they reconnect.",
        tiebreaker_word(fate)
    )
}

/// The warning the wizard shows before it asks for the typed confirmation.
/// `cable` names the network when it looks like a cable between the hosts.
pub(crate) fn separate_network_warning(
    peer: IpAddr,
    fate: &GatewayFate,
    cable: Option<&str>,
) -> String {
    let way_out = if cable.is_some() {
        "The safe choice: arbitrated mode, with replication on the cable and the switched \
         network as its fallback."
    } else {
        "The safe choices: add a direct cable between the two hosts and choose arbitrated mode \
         (replication on the cable, the switched network as its fallback), or run replication \
         on the gateway's network."
    };
    [
        "WARNING: fate-shared mode is not safe on this network.".to_string(),
        wrap(&where_sentence(peer, fate, cable), 80),
        wrap(&risk_sentence(fate), 80),
        wrap(way_out, 80),
    ]
    .join("\n")
}

/// Who chose fate-shared mode before this run, when this run only follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decided {
    /// The first host, by name: this one is the second.
    FirstHost(String),
    /// The pool is in service: this run rebuilds one of its hosts.
    LivePool,
}

impl Decided {
    fn opening(&self) -> String {
        match self {
            Decided::FirstHost(name) => format!("{name} chose fate-shared mode"),
            Decided::LivePool => "this pool runs fate-shared mode".to_string(),
        }
    }

    fn closing(&self) -> String {
        match self {
            Decided::FirstHost(name) => format!("This host follows {name}'s choice."),
            Decided::LivePool => "This run keeps the pool's mode.".to_string(),
        }
    }
}

/// The warning when the mode was decided before this run (the first host
/// already set up, or a pool in service): refusing here would leave the
/// operator with advice that cannot be followed.
pub(crate) fn followed_separate_network_warning(
    peer: IpAddr,
    fate: &GatewayFate,
    decided: &Decided,
) -> String {
    [
        wrap(
            &format!(
                "WARNING: {} on a network that can fail alone.",
                decided.opening()
            ),
            80,
        ),
        wrap(&where_sentence(peer, fate, None), 80),
        wrap(
            &format!("{} {}", risk_sentence(fate), decided.closing()),
            80,
        ),
    ]
    .join("\n")
}

/// The sentence on ping targets that can answer while the network to the
/// other host is down.
fn targets_sentence(targets: &[(IpAddr, String)]) -> String {
    let listed = targets
        .iter()
        .map(|(ip, why)| format!("{ip} {why}"))
        .collect::<Vec<_>>()
        .join("; ");
    let noun = if targets.len() == 1 {
        "Ping target"
    } else {
        "Ping targets:"
    };
    format!(
        "{noun} {listed}. A host keeps running when any ping target answers: if the network to \
         the other host fails alone, both hosts can keep running, and one side's recent writes \
         are discarded when they reconnect."
    )
}

/// The refusal of `twinstor setup --peer-ip` without `--direct-ip` on such a
/// network.
pub(crate) fn separate_network_refusal(
    peer: IpAddr,
    fate: &GatewayFate,
) -> crate::render::CliError {
    let how = match fate {
        GatewayFate::Separate { how } => how.clone(),
        _ => "is not on the gateway's network".to_string(),
    };
    crate::render::CliError::new(
        format!("fate-shared mode is not safe on this network: the peer address {peer} {how}"),
        format!(
            "use arbitrated mode: give the peer's address on the gateway's network as --peer-ip \
             and its address on the cable between the two hosts as --direct-ip. To keep \
             fate-shared mode because the two networks cannot fail separately, add \
             {SEPARATE_NETWORK_FLAG}. How to choose: {MODE_DOCS}"
        ),
    )
    .explain(
        "if this network fails alone, the two hosts lose each other while both still reach the \
         gateway: both keep running, and one side's recent writes are discarded when they \
         reconnect.",
    )
}

/// The refusal of a ping target that can answer while the network to the
/// other host is down.
pub(crate) fn ping_target_refusal(
    peer: IpAddr,
    targets: &[(IpAddr, String)],
) -> crate::render::CliError {
    let listed = targets
        .iter()
        .map(|(ip, why)| format!("{ip} {why}"))
        .collect::<Vec<_>>()
        .join("; ");
    crate::render::CliError::new(
        format!("fate-shared mode is not safe with this ping target: {listed}"),
        format!(
            "give ping targets on the network of the peer address {peer}, or behind that \
             network's gateway, and none that is an address of this host. To keep this one \
             because the two networks cannot fail separately, add {SEPARATE_NETWORK_FLAG}"
        ),
    )
    .explain(
        "A host keeps running when any ping target answers. If the network to the other host \
         fails alone and this target still answers, both hosts keep running, and one side's \
         recent writes are discarded when they reconnect.",
    )
}

/// The refusal of a direct link whose address is on the gateway's network:
/// that network goes through a switch, so it is the switched one, and the two
/// addresses were most likely given the wrong way round.
pub(crate) fn direct_link_on_gateway_network_refusal(
    direct: IpAddr,
    peer: IpAddr,
    dev: &str,
) -> crate::render::CliError {
    crate::render::CliError::new(
        format!(
            "the direct-link address {direct} is on the gateway's network ({dev}): that is the \
             switched network, not the cable between the two hosts"
        ),
        format!(
            "give the peer's address on the cable as --direct-ip and its address on the \
             gateway's network as --peer-ip; if {peer} is the address on the cable, the two are \
             swapped. How to choose: {MODE_DOCS}"
        ),
    )
    .explain(
        "in arbitrated mode replication runs on the cable, and the switched network carries \
         iSCSI to the other host and the fallback for replication.",
    )
}

/// What setup does with fate-shared mode, given what the routes say.
#[derive(Debug)]
pub(crate) enum Gate {
    /// Nothing to say.
    Proceed,
    /// Print this, then go on.
    Print(String),
    /// Stop before anything is written.
    Refuse(Box<crate::render::CliError>),
}

/// Decide for a fate-shared setup. `bad_targets` are the ping targets that
/// can answer while the network to the peer is down. A layout already
/// decided elsewhere (`decided`) is followed with a warning; one the
/// operator allowed by flag goes on with a note; anything else is refused.
/// `peer_explained` is set when the wizard already showed the warning about
/// the peer's network, so only the rest is printed.
pub(crate) fn fate_shared_gate(
    peer: IpAddr,
    fate: &GatewayFate,
    bad_targets: &[(IpAddr, String)],
    allowed: bool,
    decided: Option<&Decided>,
    peer_explained: bool,
) -> Gate {
    let peer_problem = fate_shared_check(fate, false) == FateSharedCheck::NeedsOverride;
    if !peer_problem && bad_targets.is_empty() {
        return Gate::Proceed;
    }
    let mut parts = Vec::new();
    if let Some(decided) = decided {
        if peer_problem && !peer_explained {
            parts.push(followed_separate_network_warning(peer, fate, decided));
        }
        if !bad_targets.is_empty() {
            parts.push(format!(
                "WARNING: a ping target can answer while the network to the other host is down.\n{}",
                wrap(
                    &format!("{} {}", targets_sentence(bad_targets), decided.closing()),
                    80,
                )
            ));
        }
    } else if allowed {
        let mut what = Vec::new();
        if peer_problem && !peer_explained {
            what.push(where_sentence(peer, fate, None));
            what.push(risk_sentence(fate));
        }
        if !bad_targets.is_empty() {
            what.push(targets_sentence(bad_targets));
        }
        if !what.is_empty() {
            parts.push(format!(
                "  {}",
                wrap_hanging(
                    &format!(
                        "Override ({SEPARATE_NETWORK_FLAG}): fate-shared mode is kept. {}",
                        what.join(" ")
                    ),
                    2,
                    80
                )
            ));
        }
    } else if peer_problem {
        return Gate::Refuse(Box::new(separate_network_refusal(peer, fate)));
    } else {
        return Gate::Refuse(Box::new(ping_target_refusal(peer, bad_targets)));
    }
    if parts.is_empty() {
        Gate::Proceed
    } else {
        Gate::Print(parts.join("\n"))
    }
}

/// The `twinstor doctor` line for a fate-shared pool; None when there is
/// nothing to compare.
pub(crate) fn doctor_line(peer: IpAddr, fate: &GatewayFate, warn: &str) -> Option<String> {
    match fate {
        GatewayFate::Shared { dev } => Some(format!(
            "network:     fate-shared, the peer address {peer} is on the gateway's network ({dev})"
        )),
        GatewayFate::Separate { how } => Some(format!(
            "network:     {warn} fate-shared mode, but the peer address {peer} {how}. If that \
             network fails alone, the two hosts lose each other while both still reach the \
             gateway: both keep running, and one side's recent writes are discarded when they \
             reconnect. Arbitrated mode (a cable between the two hosts, with the gateway's \
             network as the fallback) is made for this layout; the mode is chosen at setup. \
             See {MODE_DOCS}"
        )),
        GatewayFate::NoGateway | GatewayFate::Unknown(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT: &str = "default via 192.0.2.1 dev xenbr0 \n";
    const ON_LAN: &str = "192.0.2.12 dev xenbr0 src 192.0.2.11 uid 0 \n    cache \n";
    const ON_CABLE: &str = "198.51.100.2 dev xenbr1 src 198.51.100.1 uid 0\n";

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn peer() -> IpAddr {
        ip("198.51.100.2")
    }

    fn separate() -> GatewayFate {
        gateway_fate(ON_CABLE, DEFAULT)
    }

    fn shared() -> GatewayFate {
        GatewayFate::Shared {
            dev: "xenbr0".to_string(),
        }
    }

    fn max_line(text: &str) -> usize {
        text.lines().map(str::len).max().unwrap_or(0)
    }

    /// The text on one line, so that a check does not depend on where a
    /// wrapped sentence breaks.
    fn flat(text: &str) -> String {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn the_peer_shares_the_gateways_fate_only_on_its_network() {
        // Same device as the default route: one network.
        assert_eq!(gateway_fate(ON_LAN, DEFAULT), shared());
        // A cable or a storage network: another device.
        assert_eq!(
            separate(),
            GatewayFate::Separate {
                how: "is on xenbr1, and the gateway is on xenbr0".to_string()
            }
        );
        // Behind a router: reaching the gateway does not prove reaching it.
        let routed = gateway_fate(
            "203.0.113.9 via 192.0.2.1 dev xenbr0 src 192.0.2.11 uid 0\n",
            DEFAULT,
        );
        assert!(
            matches!(&routed, GatewayFate::Separate { how } if how.contains("router")),
            "{routed:?}"
        );
    }

    #[test]
    fn no_gateway_or_no_answer_is_never_a_verdict() {
        // No default route at all: the ping-target-only deployment.
        assert_eq!(gateway_fate(ON_CABLE, ""), GatewayFate::NoGateway);
        assert_eq!(
            gateway_fate(ON_CABLE, "192.0.2.0/24 dev xenbr0\n"),
            GatewayFate::NoGateway
        );
        assert_eq!(gateway_fate("", ""), GatewayFate::NoGateway);
        // A multipath default has no single gateway network.
        let ecmp = "default proto static metric 1024\n\
                    \tnexthop via 192.0.2.1 dev xenbr0 weight 1\n\
                    \tnexthop via 203.0.113.1 dev xenbr2 weight 1\n";
        assert!(matches!(
            gateway_fate(ON_CABLE, ecmp),
            GatewayFate::Unknown(_)
        ));
        // No route, or a local address: nothing to compare.
        assert!(matches!(gateway_fate("", DEFAULT), GatewayFate::Unknown(_)));
        let local = "local 192.0.2.11 dev lo table local src 192.0.2.11 uid 0\n";
        assert!(matches!(
            gateway_fate(local, DEFAULT),
            GatewayFate::Unknown(_)
        ));
    }

    #[test]
    fn the_gateway_is_the_first_default_route_with_a_next_hop() {
        // Two default routes with metrics: the first one is the one in use.
        let two = "default via 192.0.2.1 dev xenbr0 metric 100\n\
                   default via 198.51.100.254 dev xenbr1 metric 200\n";
        assert_eq!(gateway_fate(ON_LAN, two), shared());
        assert!(matches!(
            gateway_fate(ON_CABLE, two),
            GatewayFate::Separate { .. }
        ));
        // A default route with no next hop has no gateway address to ping.
        let device_only = "default dev tun0 scope link\n";
        assert_eq!(gateway_dev(device_only), GatewayDev::None);
        assert_eq!(gateway_fate(ON_LAN, device_only), GatewayFate::NoGateway);
        // Listed first, it does not hide the gateway behind it.
        let tunnel_first = "default dev tun0 scope link\n\
                            default via 192.0.2.1 dev xenbr0 metric 100\n";
        assert_eq!(
            gateway_dev(tunnel_first),
            GatewayDev::Dev("xenbr0".to_string())
        );
        assert_eq!(gateway_fate(ON_LAN, tunnel_first), shared());
        assert!(matches!(
            gateway_fate(ON_CABLE, tunnel_first),
            GatewayFate::Separate { .. }
        ));
    }

    #[test]
    fn fate_shared_needs_an_override_only_off_the_gateways_network() {
        assert_eq!(fate_shared_check(&shared(), false), FateSharedCheck::Fits);
        assert_eq!(
            fate_shared_check(&separate(), false),
            FateSharedCheck::NeedsOverride
        );
        // A pool with no gateway, or unreadable routes, is not held up.
        assert_eq!(
            fate_shared_check(&GatewayFate::NoGateway, false),
            FateSharedCheck::TargetsOnly
        );
        assert_eq!(
            fate_shared_check(&GatewayFate::Unknown("x".into()), false),
            FateSharedCheck::Unchecked
        );
        // A cable carries no gateway and no ping target, whatever the routes.
        for fate in [
            shared(),
            separate(),
            GatewayFate::NoGateway,
            GatewayFate::Unknown("x".into()),
        ] {
            assert_eq!(
                fate_shared_check(&fate, true),
                FateSharedCheck::NeedsOverride
            );
        }
    }

    #[test]
    fn a_ping_target_must_leave_by_the_peers_network() {
        // On the peer's network.
        let on_lan = "192.0.2.250 dev xenbr0 src 192.0.2.11 uid 0\n";
        assert_eq!(ping_target_fate(ON_LAN, on_lan), TargetFate::Shared);
        // Behind that network's gateway (an Internet address).
        let behind = "203.0.113.9 via 192.0.2.1 dev xenbr0 src 192.0.2.11 uid 0\n";
        assert_eq!(ping_target_fate(ON_LAN, behind), TargetFate::Shared);
        // On a storage or out-of-band network: it answers while the
        // network to the peer is down.
        let other = "203.0.113.50 dev xenbr2 src 203.0.113.11 uid 0\n";
        let fate = ping_target_fate(ON_LAN, other);
        assert_eq!(
            ping_target_objection(&fate).as_deref(),
            Some("leaves by xenbr2, and the other host's address is on xenbr0")
        );
        // The peer on a cable: every target is on another network.
        assert!(matches!(
            ping_target_fate(ON_CABLE, on_lan),
            TargetFate::Separate { .. }
        ));
        // An address of this host always answers.
        let local = "local 192.0.2.11 dev lo table local src 192.0.2.11 uid 0\n";
        assert_eq!(ping_target_fate(ON_LAN, local), TargetFate::Local);
        assert!(
            ping_target_objection(&TargetFate::Local)
                .unwrap()
                .contains("always answers")
        );
        // No route to the target, or a peer that is not directly connected:
        // nothing to compare, so no objection.
        assert_eq!(ping_target_fate(ON_LAN, ""), TargetFate::Unknown);
        assert_eq!(ping_target_fate(behind, on_lan), TargetFate::Unknown);
        assert_eq!(ping_target_objection(&TargetFate::Unknown), None);
        assert_eq!(ping_target_objection(&TargetFate::Shared), None);
    }

    fn bad_target() -> Vec<(IpAddr, String)> {
        vec![(
            ip("203.0.113.50"),
            "leaves by xenbr2, and the other host's address is on xenbr0".to_string(),
        )]
    }

    #[test]
    fn the_gate_refuses_only_what_nobody_decided() {
        let lan_peer = ip("192.0.2.12");
        // The gateway's network and targets on it: nothing to say.
        assert!(matches!(
            fate_shared_gate(lan_peer, &shared(), &[], false, None, false),
            Gate::Proceed
        ));
        // No gateway, or unreadable routes: not held up.
        for fate in [GatewayFate::NoGateway, GatewayFate::Unknown("x".into())] {
            assert!(matches!(
                fate_shared_gate(peer(), &fate, &[], false, None, false),
                Gate::Proceed
            ));
        }
        // A separate network: refused, with the way to arbitrated mode.
        let Gate::Refuse(refusal) = fate_shared_gate(peer(), &separate(), &[], false, None, false)
        else {
            panic!("a refusal")
        };
        assert!(refusal.to_string().contains("198.51.100.2 is on xenbr1"));
        let text = format!("{refusal:?}");
        assert!(text.contains("--direct-ip") && text.contains(SEPARATE_NETWORK_FLAG));
        assert!(text.contains("both still reach the gateway"));
        // A ping target on another network: refused by name, same flag.
        let Gate::Refuse(refusal) =
            fate_shared_gate(lan_peer, &shared(), &bad_target(), false, None, false)
        else {
            panic!("a refusal")
        };
        assert!(
            refusal
                .to_string()
                .contains("ping target: 203.0.113.50 leaves by xenbr2")
        );
        let text = format!("{refusal:?}");
        assert!(text.contains(SEPARATE_NETWORK_FLAG) && !text.contains("--direct-ip"));
        // With no gateway, a target off the peer's network is refused too:
        // it is the only tiebreaker.
        assert!(matches!(
            fate_shared_gate(
                peer(),
                &GatewayFate::NoGateway,
                &bad_target(),
                false,
                None,
                false
            ),
            Gate::Refuse(_)
        ));
    }

    #[test]
    fn the_gate_notes_an_override_and_follows_an_earlier_decision() {
        // The flag: a note naming both the network and the target.
        let Gate::Print(note) =
            fate_shared_gate(peer(), &separate(), &bad_target(), true, None, false)
        else {
            panic!("a note")
        };
        assert!(note.starts_with("  Override (--allow-separate-replication-network):"));
        assert!(
            flat(&note).contains("xenbr1") && flat(&note).contains("203.0.113.50 leaves by xenbr2")
        );
        assert!(max_line(&note) <= 80, "{note}");
        // The wizard explained the network already: nothing is repeated,
        // but a target it did not check is still named.
        assert!(matches!(
            fate_shared_gate(peer(), &separate(), &[], true, None, true),
            Gate::Proceed
        ));
        let Gate::Print(note) =
            fate_shared_gate(peer(), &separate(), &bad_target(), true, None, true)
        else {
            panic!("a note")
        };
        assert!(flat(&note).contains("203.0.113.50") && !flat(&note).contains("xenbr1,"));
        // The first host decided: the second one warns and goes on, flag or
        // not, because the first host is already set up and waiting.
        let first = Decided::FirstHost("host-a".to_string());
        for allowed in [false, true] {
            let Gate::Print(w) =
                fate_shared_gate(peer(), &separate(), &[], allowed, Some(&first), false)
            else {
                panic!("a warning")
            };
            assert!(
                flat(&w).contains("host-a chose fate-shared mode") && flat(&w).contains("xenbr1")
            );
            assert!(flat(&w).contains("This host follows host-a's choice."));
            assert!(!flat(&w).contains("--direct-ip"));
            assert!(max_line(&w) <= 80, "{w}");
        }
        // A pool in service: the rebuild keeps its mode.
        let Gate::Print(w) = fate_shared_gate(
            peer(),
            &separate(),
            &bad_target(),
            false,
            Some(&Decided::LivePool),
            false,
        ) else {
            panic!("a warning")
        };
        assert!(flat(&w).contains("this pool runs fate-shared mode"));
        assert!(flat(&w).contains("Ping target 203.0.113.50 leaves by xenbr2"));
        assert!(flat(&w).contains("This run keeps the pool's mode."));
        assert!(max_line(&w) <= 80, "{w}");
        // Nothing wrong: an earlier decision is not mentioned at all.
        assert!(matches!(
            fate_shared_gate(ip("192.0.2.12"), &shared(), &[], false, Some(&first), false),
            Gate::Proceed
        ));
    }

    #[test]
    fn the_wizard_warnings_name_the_risk_and_the_way_out() {
        let w = separate_network_warning(peer(), &separate(), None);
        assert!(
            flat(&w).contains("198.51.100.2")
                && flat(&w).contains("xenbr1")
                && flat(&w).contains("xenbr0")
        );
        assert!(flat(&w).contains("both still reach the gateway"));
        assert!(flat(&w).contains("add a direct cable") && flat(&w).contains("arbitrated mode"));
        assert!(flat(&w).contains("or run replication on the gateway's network."));
        assert!(max_line(&w) <= 80, "{w}");
        // The examples of what can fail are not guessed.
        assert!(!flat(&w).contains("a NIC") && !flat(&w).contains("storage switch"));

        // What the routes say comes first: a network they call separate is
        // not described as a cable, even when it looks like one.
        let w = separate_network_warning(peer(), &separate(), Some("net-direct"));
        assert!(flat(&w).contains("is on xenbr1") && !flat(&w).contains("looks like a cable"));
        assert!(!flat(&w).contains("only the other host is on it"));
        assert!(flat(&w).contains("replication on the cable"));

        // A cable is named as such when the routes say nothing, and a pool
        // without a gateway does not read about one.
        let w = separate_network_warning(peer(), &GatewayFate::NoGateway, Some("net-direct"));
        assert!(flat(&w).contains("\"net-direct\" looks like a cable between the two hosts."));
        assert!(
            flat(&w).contains("both still reach a ping target")
                && !flat(&w).contains("the gateway")
        );

        // A long host name does not push a line past the screen.
        let long = Decided::FirstHost("xcp-ng-host-with-a-rather-long-name-01.lab.example".into());
        let w = followed_separate_network_warning(peer(), &separate(), &long);
        assert!(flat(&w).contains("chose fate-shared mode") && flat(&w).contains("xenbr1"));
        assert!(max_line(&w) <= 80, "{w}");

        assert_eq!(wrap("one two three", 7), "one two\nthree");
        assert_eq!(wrap("one two", 80), "one two");
        assert_eq!(wrap_hanging("one two three", 2, 9), "one two\n  three");
    }

    #[test]
    fn a_direct_link_on_the_gateways_network_is_taken_for_swapped_addresses() {
        let swapped = direct_link_on_gateway_network_refusal(ip("192.0.2.12"), peer(), "xenbr0");
        assert!(
            swapped
                .to_string()
                .contains("192.0.2.12 is on the gateway's network")
        );
        assert!(format!("{swapped:?}").contains("198.51.100.2 is the address on the cable"));
    }

    #[test]
    fn doctor_warns_only_on_a_separate_network() {
        let ok = doctor_line(peer(), &shared(), "[warn]").unwrap();
        assert!(!ok.contains("[warn]") && ok.contains("xenbr0"));
        let bad = doctor_line(peer(), &separate(), "[warn]").unwrap();
        assert!(bad.contains("[warn]") && bad.contains("xenbr1") && bad.contains("Arbitrated"));
        assert_eq!(doctor_line(peer(), &GatewayFate::NoGateway, "[warn]"), None);
        assert_eq!(
            doctor_line(peer(), &GatewayFate::Unknown("x".into()), "[warn]"),
            None
        );
    }
}
