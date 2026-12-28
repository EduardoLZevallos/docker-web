//! Shared typed IP network parsing and membership checks.

use std::net::IpAddr;

use ipnet::IpNet;

/// Parse an IPv4 or IPv6 CIDR with validated prefix length.
pub(crate) fn parse_cidr(value: &str) -> Option<IpNet> {
    value.trim().parse().ok()
}

/// Return whether an IP address belongs to a validated CIDR of the same family.
pub(crate) fn contains(cidr: &str, address: IpAddr) -> bool {
    parse_cidr(cidr).is_some_and(|network| network.contains(&address))
}

/// Return whether a CIDR is valid and uses the address's IP family.
pub(crate) fn same_family(cidr: &str, address: IpAddr) -> bool {
    matches!(
        (parse_cidr(cidr), address),
        (Some(IpNet::V4(_)), IpAddr::V4(_)) | (Some(IpNet::V6(_)), IpAddr::V6(_))
    )
}
