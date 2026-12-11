//! Bootstrap data center addresses and DC id encoding.
//!
//! The table is only used before `help.getConfig` has returned the authoritative `dc_options`.
//! DC2 is the session-less default. The addresses are the long-standing published ones.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// Home DC used when there is no session yet.
pub const DEFAULT_DC: u8 = 2;

/// Port used for every bootstrap address.
pub const DEFAULT_PORT: u16 = 443;

/// Offset added to DC ids on the test servers (in `p_q_inner_data_dc` and the MTProxy header).
pub const TEST_DC_OFFSET: i16 = 10_000;

/// Production or test servers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DcEnvironment {
    /// Production servers.
    #[default]
    Production,
    /// Test servers (separate accounts, test RSA key).
    Test,
}

impl DcEnvironment {
    /// The environment selected by a `TELEGRAM_TEST_DC` value: `1`, `true`, `yes` or `on`
    /// (any case) pick the test servers, anything else (or no value) production.
    #[must_use]
    pub fn from_flag(value: Option<&str>) -> Self {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("1" | "true" | "yes" | "on") => Self::Test,
            _ => Self::Production,
        }
    }
}

struct DcRow {
    id: u8,
    v4: Ipv4Addr,
    v6: Ipv6Addr,
}

const PRODUCTION: [DcRow; 5] = [
    DcRow {
        id: 1,
        v4: Ipv4Addr::new(149, 154, 175, 53),
        v6: Ipv6Addr::new(0x2001, 0x0b28, 0xf23d, 0xf001, 0, 0, 0, 0x000a),
    },
    DcRow {
        id: 2,
        v4: Ipv4Addr::new(149, 154, 167, 51),
        v6: Ipv6Addr::new(0x2001, 0x067c, 0x04e8, 0xf002, 0, 0, 0, 0x000a),
    },
    DcRow {
        id: 3,
        v4: Ipv4Addr::new(149, 154, 175, 100),
        v6: Ipv6Addr::new(0x2001, 0x0b28, 0xf23d, 0xf003, 0, 0, 0, 0x000a),
    },
    DcRow {
        id: 4,
        v4: Ipv4Addr::new(149, 154, 167, 92),
        v6: Ipv6Addr::new(0x2001, 0x067c, 0x04e8, 0xf004, 0, 0, 0, 0x000a),
    },
    DcRow {
        id: 5,
        v4: Ipv4Addr::new(91, 108, 56, 190),
        v6: Ipv6Addr::new(0x2001, 0x0b28, 0xf23f, 0xf005, 0, 0, 0, 0x000a),
    },
];

const TEST: [DcRow; 3] = [
    DcRow {
        id: 1,
        v4: Ipv4Addr::new(149, 154, 175, 10),
        v6: Ipv6Addr::new(0x2001, 0x0b28, 0xf23d, 0xf001, 0, 0, 0, 0x000e),
    },
    DcRow {
        id: 2,
        v4: Ipv4Addr::new(149, 154, 167, 40),
        v6: Ipv6Addr::new(0x2001, 0x067c, 0x04e8, 0xf002, 0, 0, 0, 0x000e),
    },
    DcRow {
        id: 3,
        v4: Ipv4Addr::new(149, 154, 175, 117),
        v6: Ipv6Addr::new(0x2001, 0x0b28, 0xf23d, 0xf003, 0, 0, 0, 0x000e),
    },
];

/// Bootstrap address of `dc`, or `None` for an unknown DC.
#[must_use]
pub fn bootstrap_addr(dc: u8, env: DcEnvironment, ipv6: bool) -> Option<SocketAddr> {
    let table: &[DcRow] = match env {
        DcEnvironment::Production => &PRODUCTION,
        DcEnvironment::Test => &TEST,
    };
    table.iter().find(|row| row.id == dc).map(|row| {
        let ip = if ipv6 {
            IpAddr::V6(row.v6)
        } else {
            IpAddr::V4(row.v4)
        };
        SocketAddr::new(ip, DEFAULT_PORT)
    })
}

/// DC ids present in the bootstrap table for `env`.
#[must_use]
pub fn known_dcs(env: DcEnvironment) -> Vec<u8> {
    match env {
        DcEnvironment::Production => PRODUCTION.iter().map(|r| r.id).collect(),
        DcEnvironment::Test => TEST.iter().map(|r| r.id).collect(),
    }
}

/// The signed DC id carried in the obfuscated2/MTProxy header: `+10000` on the test servers and
/// negated for media-only DCs. `None` if the result does not fit in an `i16`.
#[must_use]
pub fn header_dc_id(dc: i32, env: DcEnvironment, media: bool) -> Option<i16> {
    let id = i16::try_from(dc).ok()?;
    let id = match env {
        DcEnvironment::Production => id,
        DcEnvironment::Test => id.checked_add(TEST_DC_OFFSET)?,
    };
    if media { id.checked_neg() } else { Some(id) }
}

/// The address and header DC id of the server to connect to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DcEndpoint {
    /// DC id as written in the obfuscated header (see [`header_dc_id`]).
    pub dc_id: i16,
    /// Server address. With an MTProxy the proxy address is used instead and this one is only
    /// informational.
    pub addr: SocketAddr,
}

impl DcEndpoint {
    /// Bootstrap endpoint for `dc`.
    #[must_use]
    pub fn bootstrap(dc: u8, env: DcEnvironment, ipv6: bool) -> Option<Self> {
        Some(Self {
            dc_id: header_dc_id(i32::from(dc), env, false)?,
            addr: bootstrap_addr(dc, env, ipv6)?,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn default_dc_bootstrap_addresses() {
        assert_eq!(
            bootstrap_addr(DEFAULT_DC, DcEnvironment::Production, false).unwrap(),
            "149.154.167.51:443".parse().unwrap()
        );
        assert_eq!(
            bootstrap_addr(2, DcEnvironment::Production, true).unwrap(),
            "[2001:67c:4e8:f002::a]:443".parse().unwrap()
        );
        assert_eq!(
            bootstrap_addr(2, DcEnvironment::Test, false).unwrap(),
            "149.154.167.40:443".parse().unwrap()
        );
        assert_eq!(
            bootstrap_addr(3, DcEnvironment::Test, true).unwrap(),
            "[2001:b28:f23d:f003::e]:443".parse().unwrap()
        );
        assert_eq!(
            bootstrap_addr(5, DcEnvironment::Production, false).unwrap(),
            "91.108.56.190:443".parse().unwrap()
        );
        assert!(bootstrap_addr(4, DcEnvironment::Test, false).is_none());
        assert!(bootstrap_addr(0, DcEnvironment::Production, false).is_none());
        assert_eq!(known_dcs(DcEnvironment::Production), [1, 2, 3, 4, 5]);
        assert_eq!(known_dcs(DcEnvironment::Test), [1, 2, 3]);
    }

    #[test]
    fn header_ids() {
        assert_eq!(header_dc_id(2, DcEnvironment::Production, false), Some(2));
        assert_eq!(header_dc_id(2, DcEnvironment::Production, true), Some(-2));
        assert_eq!(header_dc_id(2, DcEnvironment::Test, false), Some(10_002));
        assert_eq!(header_dc_id(4, DcEnvironment::Test, true), Some(-10_004));
        assert_eq!(header_dc_id(40_000, DcEnvironment::Production, false), None);
        assert_eq!(header_dc_id(30_000, DcEnvironment::Test, false), None);
        let ep = DcEndpoint::bootstrap(1, DcEnvironment::Test, false).unwrap();
        assert_eq!(ep.dc_id, 10_001);
    }

    #[test]
    fn test_flag_selects_the_environment() {
        for on in ["1", "true", "TRUE", " yes ", "On"] {
            assert_eq!(
                DcEnvironment::from_flag(Some(on)),
                DcEnvironment::Test,
                "{on}"
            );
        }
        for off in ["", "0", "false", "no", "off", "test"] {
            assert_eq!(
                DcEnvironment::from_flag(Some(off)),
                DcEnvironment::Production,
                "{off}"
            );
        }
        assert_eq!(DcEnvironment::from_flag(None), DcEnvironment::Production);
    }
}
