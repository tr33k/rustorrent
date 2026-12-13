//! Addresses not to exchange data with, as read from the usual blocklist files.
use std::net::IpAddr;

/// A set of address ranges. IPv4 and IPv6 are kept apart.
#[derive(Debug, Default, Clone)]
pub struct IpFilter {
    v4: Vec<(u128, u128)>,
    v6: Vec<(u128, u128)>,
}

fn number(ip: IpAddr) -> (bool, u128) {
    match ip.to_canonical() {
        IpAddr::V4(a) => (false, u128::from(u32::from(a))),
        IpAddr::V6(a) => (true, u128::from(a)),
    }
}

/// An address, also in the zero-padded `001.002.003.004` form eMule lists use.
fn address(s: &str) -> Option<IpAddr> {
    let s = s.trim();
    if let Ok(a) = s.parse() {
        return Some(a);
    }
    let parts: Vec<u8> = s.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    <[u8; 4]>::try_from(parts).ok().map(IpAddr::from)
}

fn range(s: &str) -> Option<(IpAddr, IpAddr)> {
    let (from, to) = s.split_once('-')?;
    Some((address(from)?, address(to)?))
}

/// One line in any of the forms: `address`, `address/bits`, `from-to`, `name:from-to` (PeerGuardian) and
/// `from - to , level , name` (eMule, where levels of 128 and up are allowed).
fn line(s: &str) -> Option<Option<(IpAddr, IpAddr)>> {
    let mut fields = s.split(',');
    let first = fields.next()?.trim();
    if let (Some(r), Some(level)) = (range(first), fields.next().and_then(|l| l.trim().parse::<u32>().ok())) {
        return Some((level < 128).then_some(r));
    }
    if let Some(r) = range(s) {
        return Some(Some(r));
    }
    if let Some((ip, bits)) = s.split_once('/') {
        let ip = address(ip)?;
        let width = if ip.is_ipv4() { 32 } else { 128 };
        let bits: u32 = bits.trim().parse().ok().filter(|b| *b <= width)?;
        let host = u128::MAX.checked_shr(128 - (width - bits)).unwrap_or(0);
        let at = |n: u128| match ip {
            IpAddr::V4(_) => IpAddr::from((n as u32).to_be_bytes()),
            IpAddr::V6(_) => IpAddr::from(n.to_be_bytes()),
        };
        let n = number(ip).1;
        return Some(Some((at(n & !host), at(n | host))));
    }
    if let Some(a) = address(s) {
        return Some(Some((a, a)));
    }
    // PeerGuardian: the name may itself hold colons and dashes, the range is after the last colon
    let (_, r) = s.rsplit_once(':')?;
    range(r).map(Some)
}

/// Sorted and without overlaps, for binary search.
fn merge(mut r: Vec<(u128, u128)>) -> Vec<(u128, u128)> {
    r.sort_unstable();
    let mut out: Vec<(u128, u128)> = Vec::with_capacity(r.len());
    for (from, to) in r {
        match out.last_mut() {
            Some(last) if from <= last.1.saturating_add(1) => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    out
}

impl IpFilter {
    /// Read a blocklist. Blank lines and `#` comments are skipped; the first line that is neither a comment nor
    /// understood is an error, giving its number: a filter silently half-loaded would be worse than none.
    pub fn parse(text: &str) -> Result<IpFilter, usize> {
        let mut f = IpFilter::default();
        for (i, s) in text.lines().enumerate() {
            let s = s.trim();
            if s.is_empty() || s.starts_with('#') || s.starts_with("//") {
                continue;
            }
            let Some((from, to)) = line(s).ok_or(i + 1)? else { continue };
            let ((v6, a), (other, b)) = (number(from), number(to));
            if v6 != other || a > b {
                return Err(i + 1);
            }
            if v6 { &mut f.v6 } else { &mut f.v4 }.push((a, b));
        }
        f.v4 = merge(f.v4);
        f.v6 = merge(f.v6);
        Ok(f)
    }

    pub fn blocks(&self, ip: IpAddr) -> bool {
        let (v6, n) = number(ip);
        let r = if v6 { &self.v6 } else { &self.v4 };
        let after = r.partition_point(|&(from, _)| from <= n);
        after > 0 && n <= r[after - 1].1
    }

    /// Number of separate ranges.
    pub fn len(&self) -> usize {
        self.v4.len() + self.v6.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks(f: &IpFilter, ip: &str) -> bool {
        f.blocks(ip.parse().unwrap())
    }

    #[test]
    fn every_format_is_read() {
        let f = IpFilter::parse(
            "# comment\n\n10.0.0.0/8\n192.168.1.5\n172.16.0.10-172.16.0.20\nSome: org - inc:1.2.3.0-1.2.3.255\n\
             005.006.007.000 - 005.006.007.255 , 000 , bad\n009.009.009.000 - 009.009.009.255 , 200 , fine\n\
             2001:db8::/32\nfe80::1\n",
        )
        .unwrap();
        for ip in
            ["10.255.0.1", "192.168.1.5", "172.16.0.10", "172.16.0.20", "1.2.3.4", "5.6.7.8", "2001:db8::9", "fe80::1"]
        {
            assert!(blocks(&f, ip), "{ip}");
        }
        for ip in ["11.0.0.0", "192.168.1.6", "172.16.0.21", "9.9.9.9", "2001:db9::", "::1"] {
            assert!(!blocks(&f, ip), "{ip}");
        }
        assert!(blocks(&f, "::ffff:10.1.1.1"), "a mapped address is the same host");
    }

    #[test]
    fn overlaps_merge_and_mistakes_are_reported() {
        let f = IpFilter::parse("1.0.0.0-1.0.0.9\n1.0.0.5-1.0.0.20\n1.0.0.21\n").unwrap();
        assert_eq!(f.len(), 1);
        assert!(blocks(&IpFilter::parse("0.0.0.0/0").unwrap(), "255.255.255.255"));
        assert_eq!(IpFilter::parse("1.1.1.1\nnonsense").unwrap_err(), 2);
        assert_eq!(IpFilter::parse("2.0.0.0-1.0.0.0").unwrap_err(), 1);
    }
}
