use std::collections::HashSet;
use std::net::IpAddr;

use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
pub struct Request {
    groups: Vec<Vec<Value>>,
    interfaces: Vec<Interface>,
}

#[derive(Deserialize)]
struct Interface {
    name: String,
    address: String,
    netmask: Option<String>,
}

pub fn candidates(request: Request) -> Vec<Vec<String>> {
    let interfaces: Vec<_> = request
        .interfaces
        .into_iter()
        .filter_map(|interface| {
            let ip = interface
                .address
                .split('%')
                .next()?
                .parse::<IpAddr>()
                .ok()?;
            let mask = interface.netmask?.parse::<IpAddr>().ok()?;
            Some((interface.name, ip, mask))
        })
        .collect();
    request
        .groups
        .into_iter()
        .map(|group| {
            let mut seen = HashSet::new();
            let mut accepted = Vec::new();
            for value in group {
                if let Some(raw) = value.as_str()
                    && let Some((address, scope, ip)) = eligible_address(raw)
                {
                    for (name, own, mask) in &interfaces {
                        if (scope.is_empty() || scope == name) && on_link(ip, *own, *mask) {
                            let candidate = match ip {
                                IpAddr::V6(ip) if ip.is_unicast_link_local() => {
                                    format!("{address}%{name}")
                                }
                                _ => address.to_owned(),
                            };
                            if seen.insert(candidate.clone()) {
                                accepted.push(candidate);
                            }
                        }
                    }
                }
            }
            accepted
        })
        .collect()
}

fn eligible_address(raw: &str) -> Option<(&str, &str, IpAddr)> {
    if raw.len() > 100 {
        return None;
    }
    let (address, scope) = raw.split_once('%').unwrap_or((raw, ""));
    if !scope
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    {
        return None;
    }
    let ip = address.parse::<IpAddr>().ok()?;
    let eligible = match ip {
        IpAddr::V4(ip) => {
            ip.octets()[0] != 0
                && ip.octets()[0] < 224
                && !ip.is_loopback()
                && ip.octets() != [169, 254, 169, 254]
        }
        IpAddr::V6(ip) => {
            !ip.is_unspecified()
                && !ip.is_loopback()
                && !ip.is_multicast()
                && !address.contains('.')
                && ip.to_ipv4_mapped().is_none()
        }
    };
    eligible.then_some((address, scope, ip))
}

fn on_link(address: IpAddr, local: IpAddr, mask: IpAddr) -> bool {
    match (address, local, mask) {
        (IpAddr::V4(ip), IpAddr::V4(local), IpAddr::V4(mask)) => {
            let mask = u32::from(mask);
            mask != 0 && (u32::from(ip) & mask) == (u32::from(local) & mask)
        }
        (IpAddr::V6(ip), IpAddr::V6(local), IpAddr::V6(mask)) => {
            let mask = u128::from(mask);
            mask != 0 && (u128::from(ip) & mask) == (u128::from(local) & mask)
        }
        _ => false,
    }
}
