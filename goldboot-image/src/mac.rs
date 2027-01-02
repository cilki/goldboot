//! MAC addresses, and the patterns that say which machines netboot an image.

use anyhow::{Result, bail, ensure};
use binrw::{BinRead, BinWrite};
use std::{fmt::Display, str::FromStr};

/// The MAC address of a network interface, written `aa:bb:cc:dd:ee:ff`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MacAddress(pub [u8; 6]);

impl Display for MacAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

impl FromStr for MacAddress {
    type Err = anyhow::Error;

    /// Accepts colon-, dash-, and Cisco dot-separated forms as well as bare
    /// 12-digit hex.
    fn from_str(s: &str) -> Result<Self> {
        let digits: String = s
            .chars()
            .filter(|c| !matches!(c, ':' | '-' | '.'))
            .collect();
        let mut octets = [0; 6];
        if hex::decode_to_slice(&digits, &mut octets).is_err() {
            bail!("invalid MAC address: '{s}'");
        }
        Ok(Self(octets))
    }
}

/// Matches MAC addresses. Written like one, with `*` for octets that can be
/// anything. A `*` at the end covers all that remain: `52:54:00:*`, or just
/// `*` for every address.
#[derive(BinRead, BinWrite, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[brw(big)]
pub struct MacPattern {
    /// Zero where any octet matches
    octets: [u8; 6],
    /// Whether each octet has to match, from the lowest bit
    fixed: u8,
}

impl MacPattern {
    fn is_fixed(&self, octet: usize) -> bool {
        self.fixed >> octet & 1 == 1
    }

    pub fn matches(&self, mac: MacAddress) -> bool {
        (0..6).all(|i| !self.is_fixed(i) || self.octets[i] == mac.0[i])
    }

    /// How many octets have to match.
    pub fn specificity(&self) -> u32 {
        self.fixed.count_ones()
    }

    /// The pattern of the addresses that both patterns match, if there are any.
    pub fn intersection(&self, other: &Self) -> Option<Self> {
        let mut both = *self;
        for i in (0..6).filter(|&i| other.is_fixed(i)) {
            if self.is_fixed(i) && self.octets[i] != other.octets[i] {
                return None;
            }
            both.octets[i] = other.octets[i];
            both.fixed |= 1 << i;
        }
        Some(both)
    }
}

impl Display for MacPattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Up to the last octet that's fixed, and the `*` that covers the rest
        let end = (0..6).rfind(|&i| self.is_fixed(i)).map_or(0, |i| i + 1);
        for i in 0..6.min(end + 1) {
            if i > 0 {
                write!(f, ":")?;
            }
            if self.is_fixed(i) {
                write!(f, "{:02x}", self.octets[i])?;
            } else {
                write!(f, "*")?;
            }
        }
        Ok(())
    }
}

impl FromStr for MacPattern {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        if !s.contains('*') {
            let MacAddress(octets) = s.parse()?;
            return Ok(Self {
                octets,
                fixed: 0b11_1111,
            });
        }

        let parts: Vec<&str> = s.split([':', '-']).collect();
        ensure!(
            parts.len() == 6 || (parts.len() < 6 && parts.last() == Some(&"*")),
            "invalid MAC address pattern: '{s}' (write it like '52:54:00:*')"
        );
        let mut pattern = Self {
            octets: [0; 6],
            fixed: 0,
        };
        for (i, part) in parts.iter().enumerate().filter(|(_, part)| **part != "*") {
            let mut octet = [0];
            if hex::decode_to_slice(part, &mut octet).is_err() {
                bail!("invalid MAC address pattern: '{part}' in '{s}' isn't two hex digits or '*'");
            }
            pattern.octets[i] = octet[0];
            pattern.fixed |= 1 << i;
        }
        Ok(pattern)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: MacAddress = MacAddress([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);

    #[test]
    fn addresses_are_accepted_in_common_forms() {
        for input in [
            "AA:BB:CC:DD:EE:FF",
            "aa-bb-cc-dd-ee-ff",
            "aabb.ccdd.eeff",
            "AABBCCDDEEFF",
        ] {
            assert_eq!(input.parse::<MacAddress>().unwrap(), MAC);
        }
        assert_eq!(MAC.to_string(), "aa:bb:cc:dd:ee:ff");
        for input in [
            "",
            "aa:bb:cc:dd:ee",
            "aa:bb:cc:dd:ee:ff:00",
            "zz:bb:cc:dd:ee:ff",
            "../../x",
        ] {
            assert!(input.parse::<MacAddress>().is_err(), "'{input}'");
        }
    }

    #[test]
    fn patterns_match_addresses() {
        for (pattern, matches) in [
            ("*", true),
            ("AA:BB:*", true),
            ("aa-bb-cc-dd-ee-ff", true),
            ("aa:*:cc:*:ee:ff", true),
            ("*:*:*:dd:*", true),
            ("aa:bc:*", false),
            ("aa:bb:cc:dd:ee:fe", false),
            ("*:*:*:*:*:00", false),
        ] {
            let parsed: MacPattern = pattern.parse().unwrap();
            assert_eq!(parsed.matches(MAC), matches, "'{pattern}'");
            // Displaying it loses nothing
            assert_eq!(parsed.to_string().parse::<MacPattern>().unwrap(), parsed);
        }
        assert_eq!(
            "AA:BB:*:*:*:*".parse::<MacPattern>().unwrap().to_string(),
            "aa:bb:*"
        );
    }

    #[test]
    fn invalid_patterns_are_rejected() {
        for pattern in [
            "",
            "aa:bb",
            "aa:bb*",
            "*:aa",
            "aa:b:*",
            "a*:*",
            "*:*:*:*:*:*:*",
        ] {
            assert!(pattern.parse::<MacPattern>().is_err(), "'{pattern}'");
        }
    }

    #[test]
    fn intersections_are_what_both_match() {
        let both = |a: &str, b: &str| {
            let (a, b): (MacPattern, MacPattern) = (a.parse().unwrap(), b.parse().unwrap());
            assert_eq!(a.intersection(&b), b.intersection(&a));
            a.intersection(&b).map(|p| p.to_string())
        };
        assert_eq!(both("*", "*").as_deref(), Some("*"));
        assert_eq!(both("aa:bb:*", "aa:*").as_deref(), Some("aa:bb:*"));
        assert_eq!(both("aa:*", "*:bb:*").as_deref(), Some("aa:bb:*"));
        assert_eq!(both("aa:*", "ab:*"), None);
    }
}
