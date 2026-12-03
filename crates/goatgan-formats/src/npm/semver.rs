//! Semver 2.0 ordering of npm versions.

use std::cmp::Ordering;

struct Semver {
    nums: [u64; 3],
    pre: Vec<String>,
}

fn parse(v: &str) -> Option<Semver> {
    let v = v.trim();
    let v = v.strip_prefix('v').unwrap_or(v);
    let v = v.split_once('+').map_or(v, |(a, _)| a);
    let (core, pre) = v.split_once('-').unwrap_or((v, ""));
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut nums = [0u64; 3];
    for (n, p) in nums.iter_mut().zip(parts) {
        *n = p.parse().ok()?;
    }
    let pre = if pre.is_empty() {
        Vec::new()
    } else {
        pre.split('.').map(String::from).collect()
    };
    Some(Semver { nums, pre })
}

pub fn valid(v: &str) -> bool {
    parse(v).is_some()
}

/// Orders versions per semver 2.0 (build metadata ignored). Unparsable
/// versions sort below valid ones and among themselves lexically.
pub fn compare(a: &str, b: &str) -> Ordering {
    let (x, y) = match (parse(a), parse(b)) {
        (None, None) => return a.cmp(b),
        (None, Some(_)) => return Ordering::Less,
        (Some(_), None) => return Ordering::Greater,
        (Some(x), Some(y)) => (x, y),
    };
    let ord = x.nums.cmp(&y.nums);
    if ord != Ordering::Equal {
        return ord;
    }
    match (x.pre.is_empty(), y.pre.is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater, // a release outranks its prereleases
        (false, true) => return Ordering::Less,
        _ => {}
    }
    for (p, q) in x.pre.iter().zip(&y.pre) {
        let ord = match (p.parse::<u64>(), q.parse::<u64>()) {
            (Ok(pn), Ok(qn)) => pn.cmp(&qn),
            (Ok(_), Err(_)) => Ordering::Less, // numeric identifiers sort first
            (Err(_), Ok(_)) => Ordering::Greater,
            _ => p.cmp(q),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    x.pre.len().cmp(&y.pre.len())
}

pub fn is_prerelease(v: &str) -> bool {
    parse(v).is_some_and(|s| !s.pre.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordering() {
        let ordered = [
            "0.9.0",
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
            "1.0.1",
            "1.2.0",
            "1.10.0",
            "2.0.0",
        ];
        for w in ordered.windows(2) {
            assert_eq!(compare(w[0], w[1]), Ordering::Less, "{} < {}", w[0], w[1]);
        }
        assert_eq!(compare("v1.0.0+build.5", "1.0.0"), Ordering::Equal);
        assert_eq!(compare("not-a-version", "0.0.1"), Ordering::Less);
        assert!(is_prerelease("2.0.0-rc.1") && !is_prerelease("2.0.0") && !is_prerelease("x"));
    }
}
