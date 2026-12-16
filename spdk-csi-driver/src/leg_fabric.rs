//! Which fabric the node-to-node legs run on, and at which address.
//!
//! A LEG here is every SPDK-initiator-to-SPDK-target connection between two
//! nodes: a raid1's remote replica, a remote volume imported on its
//! consumer's node, catch-up's source export and hot rejoin's E_f export.
//! Each is a `bdev_nvme` controller on one node's spdk-tgt attached to an
//! nvmf subsystem on another's. The kernel's own NVMe-oF connections (the
//! pod's loopback device, `nvme connect` in `node_agent`) are NOT legs and
//! stay TCP whatever this says: they reach the target on their own node,
//! where a NIC carries nothing.
//!
//! Two settings, both CLUSTER-WIDE: the controller and every node agent
//! must carry the same values, which the chart guarantees by rendering both
//! from `driver.legTransport` and `driver.legInterface`.
//!
//! * `FLINT_LEG_TRANSPORT`: `tcp` (the default) or `rdma`. Cluster-wide
//!   rather than per StorageClass because the dead-leg timeout that
//!   matters most is ONE global option per spdk-tgt and means different
//!   things on the two transports (`nvme_recovery::DeadTargetTimeouts`), so
//!   a node cannot run legs of both kinds with the right bound for each.
//! * `FLINT_LEG_INTERFACE`: the network interface that carries legs. Unset,
//!   a node's legs use its Kubernetes InternalIP, exactly as before. Set,
//!   each node agent answers for its own node with the one IPv4 address on
//!   that interface (`GET /api/leg-address`), so legs can run on a separate
//!   storage network, or, on a one-box rig, on the two ports of one card in
//!   two network namespaces. No node stores the answer: it is read from the
//!   interface each time it is asked.
//!
//! An unknown value is an ERROR, at startup, never a quiet fallback: a typo
//! in `rdma` that left legs on TCP would pass every test while measuring the
//! wrong thing.

use std::net::Ipv4Addr;

/// The transport of every leg in the cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegTransport {
    Tcp,
    Rdma,
}

impl LegTransport {
    pub const ENV: &'static str = "FLINT_LEG_TRANSPORT";

    /// Unset or empty is TCP, the behaviour before this setting existed.
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim) {
            None | Some("") => Ok(Self::Tcp),
            Some(v) => Self::from_trtype(v)
                .ok_or_else(|| format!("{}={:?}: expected \"tcp\" or \"rdma\"", Self::ENV, v)),
        }
    }

    pub fn from_env() -> Result<Self, String> {
        Self::parse(std::env::var(Self::ENV).ok().as_deref())
    }

    /// A transport as SPDK or a publish context spells it, in any case.
    pub fn from_trtype(s: &str) -> Option<Self> {
        if s.eq_ignore_ascii_case("tcp") {
            Some(Self::Tcp)
        } else if s.eq_ignore_ascii_case("rdma") {
            Some(Self::Rdma)
        } else {
            None
        }
    }

    /// The spelling the driver keeps in `nvmeof_transport` and in publish
    /// contexts: lowercase, as `"tcp"` always was. SPDK RPCs upper-case it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Rdma => "rdma",
        }
    }
}

pub const LEG_INTERFACE_ENV: &str = "FLINT_LEG_INTERFACE";

/// The node agent route that answers this node's leg address.
pub const LEG_ADDRESS_PATH: &str = "/api/leg-address";

/// `FLINT_LEG_INTERFACE`, validated. Unset or empty is `None`. A name the
/// kernel could never have given an interface is an error, so a mangled
/// value fails where it is set instead of as "no IPv4 address" on a node.
pub fn parse_leg_interface(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(name) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    // Linux: IFNAMSIZ is 16 including the NUL; '/' and whitespace are
    // refused by dev_valid_name, and so are "." and "..".
    let valid = name.len() <= 15
        && name != "."
        && name != ".."
        && !name.chars().any(|c| c == '/' || c == ':' || c.is_whitespace());
    if valid {
        Ok(Some(name.to_string()))
    } else {
        Err(format!("{}={:?} is not a network interface name", LEG_INTERFACE_ENV, name))
    }
}

pub fn leg_interface() -> Result<Option<String>, String> {
    parse_leg_interface(std::env::var(LEG_INTERFACE_ENV).ok().as_deref())
}

/// The one usable IPv4 address `iface` holds among `addrs` (interface name,
/// address). Loopback, link-local and unspecified addresses are not leg
/// addresses: another node cannot reach them. None left is an error, and so
/// is more than one: picking one would be a guess about which network the
/// operator meant.
pub fn pick_ipv4(iface: &str, addrs: &[(String, Ipv4Addr)]) -> Result<Ipv4Addr, String> {
    let usable: Vec<Ipv4Addr> = addrs
        .iter()
        .filter(|(name, _)| name == iface)
        .map(|(_, a)| *a)
        .filter(|a| !a.is_loopback() && !a.is_link_local() && !a.is_unspecified())
        .collect();
    match usable.as_slice() {
        [one] => Ok(*one),
        [] => Err(format!(
            "{} {:?} has no usable IPv4 address on this node (loopback and link-local do not count)",
            LEG_INTERFACE_ENV, iface
        )),
        many => Err(format!(
            "{} {:?} has {} IPv4 addresses ({}); a leg address must be unambiguous",
            LEG_INTERFACE_ENV,
            iface,
            many.len(),
            many.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// `iface`'s leg address on THIS host, read from the kernel now.
pub fn local_ipv4_of(iface: &str) -> Result<Ipv4Addr, String> {
    let ifaddrs = nix::ifaddrs::getifaddrs().map_err(|e| format!("getifaddrs: {}", e))?;
    let addrs: Vec<(String, Ipv4Addr)> = ifaddrs
        .filter_map(|ifa| {
            let sin = ifa.address.as_ref()?.as_sockaddr_in()?;
            Some((ifa.interface_name.clone(), Ipv4Addr::from(sin.ip())))
        })
        .collect();
    pick_ipv4(iface, &addrs)
}

/// The node agent's answer to `GET /api/leg-address`.
pub fn leg_address_reply(address: Ipv4Addr) -> serde_json::Value {
    serde_json::json!({ "address": address.to_string() })
}

/// Read a `GET /api/leg-address` answer. Anything but one IPv4 address is
/// an error: an attach to a garbage address would fail later, and further
/// from the cause.
pub fn parse_leg_address_reply(reply: &serde_json::Value) -> Result<Ipv4Addr, String> {
    let raw = reply
        .get("address")
        .and_then(|a| a.as_str())
        .ok_or_else(|| format!("leg address reply has no \"address\": {}", reply))?;
    raw.parse::<Ipv4Addr>()
        .map_err(|e| format!("leg address reply {:?} is not an IPv4 address: {}", raw, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_or_empty_transport_is_tcp() {
        assert_eq!(LegTransport::parse(None), Ok(LegTransport::Tcp));
        assert_eq!(LegTransport::parse(Some("")), Ok(LegTransport::Tcp));
        assert_eq!(LegTransport::parse(Some("  ")), Ok(LegTransport::Tcp));
    }

    #[test]
    fn transport_names_parse_in_any_case() {
        assert_eq!(LegTransport::parse(Some("tcp")), Ok(LegTransport::Tcp));
        assert_eq!(LegTransport::parse(Some("TCP")), Ok(LegTransport::Tcp));
        assert_eq!(LegTransport::parse(Some(" rdma ")), Ok(LegTransport::Rdma));
        assert_eq!(LegTransport::parse(Some("RDMA")), Ok(LegTransport::Rdma));
    }

    #[test]
    fn an_unknown_transport_is_an_error_not_tcp() {
        for bad in ["rmda", "roce", "tcp,rdma", "efa"] {
            let e = LegTransport::parse(Some(bad)).unwrap_err();
            assert!(e.contains("FLINT_LEG_TRANSPORT"), "{}", e);
        }
    }

    #[test]
    fn the_driver_spelling_round_trips() {
        for t in [LegTransport::Tcp, LegTransport::Rdma] {
            assert_eq!(LegTransport::from_trtype(t.as_str()), Some(t));
            assert_eq!(LegTransport::from_trtype(&t.as_str().to_uppercase()), Some(t));
        }
        assert_eq!(LegTransport::Tcp.as_str(), "tcp");
    }

    #[test]
    fn interface_names_are_validated() {
        assert_eq!(parse_leg_interface(None), Ok(None));
        assert_eq!(parse_leg_interface(Some(" ")), Ok(None));
        assert_eq!(parse_leg_interface(Some("ens1f0np0")), Ok(Some("ens1f0np0".into())));
        assert_eq!(parse_leg_interface(Some(" rdma0 ")), Ok(Some("rdma0".into())));
        for bad in ["a/b", "eth 0", "..", "abcdefghijklmnop", "eth0:1"] {
            assert!(parse_leg_interface(Some(bad)).is_err(), "{:?} accepted", bad);
        }
    }

    fn a(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    #[test]
    fn the_one_address_on_the_interface_is_picked() {
        let addrs = vec![
            ("eth0".to_string(), a("172.18.0.2")),
            ("rdma0".to_string(), a("192.168.50.1")),
        ];
        assert_eq!(pick_ipv4("rdma0", &addrs), Ok(a("192.168.50.1")));
        assert_eq!(pick_ipv4("eth0", &addrs), Ok(a("172.18.0.2")));
    }

    #[test]
    fn no_usable_address_is_an_error() {
        let addrs = vec![
            ("lo".to_string(), a("127.0.0.1")),
            ("rdma0".to_string(), a("169.254.3.4")),
        ];
        assert!(pick_ipv4("lo", &addrs).unwrap_err().contains("no usable IPv4"));
        assert!(pick_ipv4("rdma0", &addrs).unwrap_err().contains("no usable IPv4"));
        assert!(pick_ipv4("missing0", &addrs).unwrap_err().contains("no usable IPv4"));
    }

    #[test]
    fn two_addresses_on_the_interface_are_an_error() {
        let addrs = vec![
            ("rdma0".to_string(), a("192.168.50.1")),
            ("rdma0".to_string(), a("10.9.0.1")),
        ];
        let e = pick_ipv4("rdma0", &addrs).unwrap_err();
        assert!(e.contains("2 IPv4 addresses") && e.contains("10.9.0.1"), "{}", e);
    }

    #[test]
    fn the_leg_address_reply_round_trips_and_garbage_is_refused() {
        let r = leg_address_reply(a("192.168.50.2"));
        assert_eq!(parse_leg_address_reply(&r), Ok(a("192.168.50.2")));
        assert!(parse_leg_address_reply(&serde_json::json!({})).is_err());
        assert!(parse_leg_address_reply(&serde_json::json!({"address": null})).is_err());
        assert!(parse_leg_address_reply(&serde_json::json!({"address": "rdma0"})).is_err());
        assert!(parse_leg_address_reply(&serde_json::json!({"address": "fe80::1"})).is_err());
    }

    /// The kernel read itself: loopback exists everywhere and holds only a
    /// loopback address, so it must be refused, and a name no host has must
    /// be refused the same way.
    #[test]
    fn local_lookup_refuses_loopback_and_absent_interfaces() {
        assert!(local_ipv4_of("lo").is_err());
        assert!(local_ipv4_of("flintnosuch0").is_err());
    }
}
