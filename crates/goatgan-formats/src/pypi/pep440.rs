//! Python package versions (PEP 440): parsing and ordering.

use std::cmp::Ordering;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Version {
    epoch: u64,
    /// Without trailing zeros, so `1.0` and `1.0.0` are equal.
    release: Vec<u64>,
    /// `a` = 0, `b` = 1, `rc` = 2.
    pre: Option<(u8, u64)>,
    post: Option<u64>,
    dev: Option<u64>,
    local: Vec<Local>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Local {
    Num(u64),
    Text(String),
}

impl Ord for Local {
    /// Numbers sort after text, as PEP 440 says for local segments.
    fn cmp(&self, o: &Self) -> Ordering {
        match (self, o) {
            (Local::Num(a), Local::Num(b)) => a.cmp(b),
            (Local::Text(a), Local::Text(b)) => a.cmp(b),
            (Local::Num(_), Local::Text(_)) => Ordering::Greater,
            (Local::Text(_), Local::Num(_)) => Ordering::Less,
        }
    }
}

impl PartialOrd for Local {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

/// Reads digits at the start of `s`.
fn digits(s: &str) -> (Option<u64>, &str) {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    if end == 0 {
        return (None, s);
    }
    (s[..end].parse().ok(), &s[end..])
}

/// Drops one leading `.`, `-` or `_`.
fn sep(s: &str) -> &str {
    s.strip_prefix(['.', '-', '_']).unwrap_or(s)
}

fn parse(v: &str) -> Option<Version> {
    let v = v.trim().to_ascii_lowercase();
    let (v, local) = match v.split_once('+') {
        Some((v, l)) => (v.to_string(), Some(l.to_string())),
        None => (v, None),
    };
    let mut s = v.strip_prefix('v').unwrap_or(&v);

    let mut epoch = 0;
    if let Some((e, rest)) = s.split_once('!') {
        epoch = e.parse().ok()?;
        s = rest;
    }

    let mut release = Vec::new();
    loop {
        let (n, rest) = digits(s);
        release.push(n?);
        match rest.strip_prefix('.') {
            Some(r) if r.starts_with(|c: char| c.is_ascii_digit()) => s = r,
            _ => {
                s = rest;
                break;
            }
        }
    }
    while release.len() > 1 && release.last() == Some(&0) {
        release.pop();
    }

    let mut pre = None;
    {
        let t = sep(s);
        let kinds: [(&str, u8); 7] = [
            ("alpha", 0),
            ("a", 0),
            ("beta", 1),
            ("b", 1),
            ("preview", 2),
            ("pre", 2),
            ("rc", 2),
        ];
        let kinds = kinds.iter().chain([("c", 2u8)].iter());
        for (word, kind) in kinds {
            if let Some(rest) = t.strip_prefix(word) {
                // A separator without a number after it belongs to what follows.
                let (n, after) = digits(sep(rest));
                pre = Some((*kind, n.unwrap_or(0)));
                s = if n.is_some() { after } else { rest };
                break;
            }
        }
    }

    let mut post = None;
    if let Some(rest) = s
        .strip_prefix('-')
        .filter(|r| r.starts_with(|c: char| c.is_ascii_digit()))
    {
        let (n, rest) = digits(rest);
        post = n;
        s = rest;
    } else {
        let t = sep(s);
        for word in ["post", "rev", "r"] {
            if let Some(rest) = t.strip_prefix(word) {
                let (n, rest) = digits(sep(rest));
                post = Some(n.unwrap_or(0));
                s = rest;
                break;
            }
        }
    }

    let mut dev = None;
    {
        let t = sep(s);
        if let Some(rest) = t.strip_prefix("dev") {
            let (n, rest) = digits(sep(rest));
            dev = Some(n.unwrap_or(0));
            s = rest;
        }
    }

    if !s.is_empty() {
        return None;
    }
    let local = match local {
        None => Vec::new(),
        Some(l) => {
            let parts: Vec<Local> = l
                .split(['.', '-', '_'])
                .map(|p| match p.parse() {
                    Ok(n) => Local::Num(n),
                    Err(_) => Local::Text(p.to_string()),
                })
                .collect();
            let ok = parts.iter().all(|p| match p {
                Local::Num(_) => true,
                Local::Text(t) => !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric()),
            });
            if !ok {
                return None;
            }
            parts
        }
    };
    Some(Version {
        epoch,
        release,
        pre,
        post,
        dev,
        local,
    })
}

/// Whether `v` is a valid PEP 440 version.
pub fn valid(v: &str) -> bool {
    parse(v).is_some()
}

/// The canonical spelling of a version (`1.0.0` stays, `1.0-RC1` becomes `1.0rc1`).
pub fn normalize(v: &str) -> Option<String> {
    let p = parse(v)?;
    let raw = v.trim().to_ascii_lowercase();
    let raw = raw.strip_prefix('v').unwrap_or(&raw);
    // Release digits as written (trailing zeros kept), the rest canonical.
    let release: String = {
        let r = raw.split_once('!').map_or(raw, |(_, r)| r);
        let end = r
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(r.len());
        r[..end]
            .trim_end_matches('.')
            .split('.')
            .map(|d| d.parse::<u64>().unwrap_or(0).to_string())
            .collect::<Vec<_>>()
            .join(".")
    };
    let mut out = String::new();
    if p.epoch != 0 {
        out.push_str(&format!("{}!", p.epoch));
    }
    out.push_str(&release);
    if let Some((k, n)) = p.pre {
        out.push_str(["a", "b", "rc"][k as usize]);
        out.push_str(&n.to_string());
    }
    if let Some(n) = p.post {
        out.push_str(&format!(".post{n}"));
    }
    if let Some(n) = p.dev {
        out.push_str(&format!(".dev{n}"));
    }
    if !p.local.is_empty() {
        let l: Vec<String> = p
            .local
            .iter()
            .map(|s| match s {
                Local::Num(n) => n.to_string(),
                Local::Text(t) => t.clone(),
            })
            .collect();
        out.push('+');
        out.push_str(&l.join("."));
    }
    Some(out)
}

/// Whether a version is a pre-release or a development release.
pub fn prerelease(v: &str) -> bool {
    parse(v).is_some_and(|p| p.pre.is_some() || p.dev.is_some())
}

/// Orders two versions by PEP 440. Invalid versions sort before valid ones,
/// and among themselves by their text.
pub fn compare(a: &str, b: &str) -> Ordering {
    match (parse(a), parse(b)) {
        (Some(x), Some(y)) => cmp(&x, &y),
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (None, None) => a.cmp(b),
    }
}

fn cmp(a: &Version, b: &Version) -> Ordering {
    // A dev release of the release itself (1.0.dev1) comes before its pre-releases.
    fn pre_key(v: &Version) -> (i8, u8, u64) {
        match v.pre {
            Some((k, n)) => (0, k, n),
            None if v.post.is_none() && v.dev.is_some() => (-1, 0, 0),
            None => (1, 0, 0),
        }
    }
    fn post_key(v: &Version) -> (i8, u64) {
        v.post.map_or((-1, 0), |n| (0, n))
    }
    fn dev_key(v: &Version) -> (i8, u64) {
        v.dev.map_or((1, 0), |n| (0, n))
    }
    a.epoch
        .cmp(&b.epoch)
        .then_with(|| {
            let n = a.release.len().max(b.release.len());
            (0..n)
                .map(|i| {
                    a.release
                        .get(i)
                        .unwrap_or(&0)
                        .cmp(b.release.get(i).unwrap_or(&0))
                })
                .find(|o| o.is_ne())
                .unwrap_or(Ordering::Equal)
        })
        .then_with(|| pre_key(a).cmp(&pre_key(b)))
        .then_with(|| post_key(a).cmp(&post_key(b)))
        .then_with(|| dev_key(a).cmp(&dev_key(b)))
        .then_with(|| a.local.cmp(&b.local))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordering() {
        let mut vs = vec![
            "1.0.post1",
            "1.0",
            "1.0rc1",
            "1.0.dev0",
            "1.0b2",
            "1.0a1",
            "0.9",
            "1.0+local.1",
            "2!0.1",
            "1.1.dev1",
            "1.0a1.dev1",
        ];
        vs.sort_by(|a, b| compare(a, b));
        assert_eq!(
            vs,
            [
                "0.9",
                "1.0.dev0",
                "1.0a1.dev1",
                "1.0a1",
                "1.0b2",
                "1.0rc1",
                "1.0",
                "1.0+local.1",
                "1.0.post1",
                "1.1.dev1",
                "2!0.1"
            ]
        );
        assert_eq!(compare("1.0", "1.0.0"), Ordering::Equal);
        assert_eq!(compare("1.10", "1.9"), Ordering::Greater);
    }

    #[test]
    fn spelling() {
        assert!(valid("2.31.0"));
        assert!(valid("1.0-1"));
        assert!(valid("v1.0"));
        assert!(!valid("1.0.x"));
        assert!(!valid("latest"));
        assert_eq!(normalize("1.0-RC1").as_deref(), Some("1.0rc1"));
        assert_eq!(normalize("1.0.0").as_deref(), Some("1.0.0"));
        assert_eq!(normalize("1.0-1").as_deref(), Some("1.0.post1"));
        assert_eq!(normalize("1.0.DEV3").as_deref(), Some("1.0.dev3"));
        assert!(prerelease("1.0b1"));
        assert!(prerelease("1.0.dev1"));
        assert!(!prerelease("1.0.post1"));
    }
}
