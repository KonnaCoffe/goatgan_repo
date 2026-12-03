//! NuGet ids and versions.

use std::cmp::Ordering;

/// `^[A-Za-z0-9][A-Za-z0-9._-]{0,99}$`
pub fn valid_id(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b.len() <= 100
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

#[derive(Debug, PartialEq, Eq)]
struct Version {
    nums: [u64; 4],
    pre: Vec<String>,
}

fn ident_ok(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-')
}

/// Parses `N(.N){0,3}(-pre)?(+build)?`.
fn parse(v: &str) -> Option<Version> {
    let v = v.trim();
    let (v, build) = match v.split_once('+') {
        Some((a, b)) => (a, Some(b)),
        None => (v, None),
    };
    if build.is_some_and(|b| !ident_ok(b)) {
        return None;
    }
    let (core, pre) = match v.split_once('-') {
        Some((a, p)) => (a, Some(p)),
        None => (v, None),
    };
    if pre.is_some_and(|p| !ident_ok(p)) {
        return None;
    }
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() > 4 {
        return None;
    }
    let mut nums = [0u64; 4];
    for (i, p) in parts.iter().enumerate() {
        if p.is_empty() || !p.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        nums[i] = p.parse().ok()?;
    }
    Some(Version {
        nums,
        pre: pre
            .map(|p| p.split('.').map(str::to_string).collect())
            .unwrap_or_default(),
    })
}

/// The NuGet-normalized form used in URLs and paths: lowercase, build metadata
/// dropped, at least three numeric parts, a zero fourth part dropped
/// (`1.0` -> `1.0.0`, `1.0.0.0` -> `1.0.0`).
pub fn normalize(v: &str) -> Option<String> {
    let p = parse(v)?;
    let mut s = format!("{}.{}.{}", p.nums[0], p.nums[1], p.nums[2]);
    if p.nums[3] != 0 {
        s += &format!(".{}", p.nums[3]);
    }
    if !p.pre.is_empty() {
        s += "-";
        s += &p.pre.join(".").to_ascii_lowercase();
    }
    Some(s)
}

/// Orders versions; prereleases sort below releases, unparsable ones first.
pub fn compare(a: &str, b: &str) -> Ordering {
    let (x, y) = match (parse(a), parse(b)) {
        (None, None) => return a.cmp(b),
        (None, Some(_)) => return Ordering::Less,
        (Some(_), None) => return Ordering::Greater,
        (Some(x), Some(y)) => (x, y),
    };
    x.nums
        .cmp(&y.nums)
        .then_with(|| match (x.pre.is_empty(), y.pre.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                for (p, q) in x.pre.iter().zip(&y.pre) {
                    let o = match (p.parse::<u64>(), q.parse::<u64>()) {
                        (Ok(m), Ok(n)) => m.cmp(&n),
                        (Ok(_), Err(_)) => Ordering::Less,
                        (Err(_), Ok(_)) => Ordering::Greater,
                        _ => p.to_ascii_lowercase().cmp(&q.to_ascii_lowercase()),
                    };
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                x.pre.len().cmp(&y.pre.len())
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes() {
        for (inp, want) in [
            ("1.0", "1.0.0"),
            ("1.0.0.0", "1.0.0"),
            ("1.2.3.4", "1.2.3.4"),
            ("1", "1.0.0"),
            ("1.0.0-Beta.1", "1.0.0-beta.1"),
            ("2.0.0+build.7", "2.0.0"),
            ("01.2.3", "1.2.3"),
        ] {
            assert_eq!(normalize(inp).as_deref(), Some(want), "{inp}");
        }
        for bad in ["", "a.b", "1.2.3.4.5", "1.0.0-", "latest", "1..2", "1.0+"] {
            assert_eq!(normalize(bad), None, "{bad}");
        }
    }

    #[test]
    fn orders() {
        let ordered = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
            "1.0.0.1",
            "1.0.1",
            "1.10.0",
            "2.0.0",
        ];
        for w in ordered.windows(2) {
            assert_eq!(compare(w[0], w[1]), Ordering::Less, "{} < {}", w[0], w[1]);
        }
    }

    #[test]
    fn ids() {
        assert!(valid_id("Newtonsoft.Json"));
        assert!(valid_id("a_b-c"));
        for bad in ["", ".a", "a/b", "a b", &"a".repeat(101)] {
            assert!(!valid_id(bad), "{bad}");
        }
    }
}
