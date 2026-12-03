//! Package documents ("packuments"): group merging, tarball URL rewriting
//! and dropping versions whose tarball is not stored.

use std::cmp::Ordering;
use std::collections::HashSet;

use serde_json::{Map, Value};

use super::semver;

pub type Doc = Map<String, Value>;

/// The object at `d[key]`, created (or replaced, if not an object) on demand.
pub fn obj<'a>(d: &'a mut Doc, key: &str) -> &'a mut Doc {
    let v = d
        .entry(key.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !v.is_object() {
        *v = Value::Object(Map::new());
    }
    v.as_object_mut().expect("just made an object")
}

pub fn get_obj<'a>(d: &'a Doc, key: &str) -> Option<&'a Doc> {
    d.get(key).and_then(Value::as_object)
}

pub fn sorted_versions(m: &Doc) -> Vec<String> {
    let mut ks: Vec<String> = m.keys().cloned().collect();
    ks.sort_by(|a, b| semver::compare(a, b));
    ks
}

/// Combines package documents from group members. Members are in priority
/// order: for a version present in several, the first wins. The "latest" tag
/// is the highest stable version across members.
pub fn merge(parts: &[Vec<u8>]) -> anyhow::Result<Vec<u8>> {
    let docs: Vec<Doc> = parts
        .iter()
        .filter_map(|p| serde_json::from_slice::<Doc>(p).ok())
        .collect();
    let Some(first) = docs.first() else {
        anyhow::bail!("no parsable package document");
    };
    let mut out = first.clone();
    let (mut versions, mut tags, mut times) = (Doc::new(), Doc::new(), Doc::new());
    for d in &docs {
        for (v, o) in get_obj(d, "versions").into_iter().flatten() {
            versions.entry(v.clone()).or_insert_with(|| o.clone());
        }
        for (t, v) in get_obj(d, "dist-tags").into_iter().flatten() {
            let next = v.as_str().unwrap_or_default();
            match tags.get(t).and_then(Value::as_str) {
                None => {
                    tags.insert(t.clone(), next.into());
                }
                Some(cur)
                    if t == "latest"
                        && semver::compare(next, cur) == Ordering::Greater
                        && !semver::is_prerelease(next) =>
                {
                    tags.insert(t.clone(), next.into());
                }
                _ => {}
            }
        }
        for (k, v) in get_obj(d, "time").into_iter().flatten() {
            let next = v.as_str().unwrap_or_default();
            let replace = match times.get(k).and_then(Value::as_str) {
                None => true,
                Some(cur) => (k == "modified" && next > cur) || (k == "created" && next < cur),
            };
            if replace {
                times.insert(k.clone(), next.into());
            }
        }
    }
    // A tag must not point at a version that is not in the merged set.
    tags.retain(|_, v| v.as_str().is_some_and(|v| versions.contains_key(v)));
    out.insert("versions".into(), versions.into());
    out.insert("dist-tags".into(), tags.into());
    if !times.is_empty() {
        out.insert("time".into(), times.into());
    }
    out.remove("_rev");
    Ok(serde_json::to_vec(&out)?)
}

/// Escapes a repository name for use as one URL path segment.
fn path_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The file name at the end of a tarball URL or stored path.
fn url_file(url: &str) -> Option<&str> {
    let url = url.split(['?', '#']).next().unwrap_or_default();
    url.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|f| !f.is_empty())
}

/// Keeps only the versions whose tarball is stored (`present` holds file
/// names), with their times and the dist-tags that point at them. A missing
/// `latest` moves to the highest remaining stable version (or the highest
/// prerelease if there is no stable one). `Ok(None)` = every tarball is here.
pub fn prune(data: &[u8], present: &HashSet<String>) -> anyhow::Result<Option<Vec<u8>>> {
    let mut d: Doc = serde_json::from_slice(data)?;
    let pkg = d.get("name").and_then(Value::as_str).unwrap_or_default();
    let base = pkg.rsplit_once('/').map_or(pkg, |(_, b)| b).to_string();
    let Some(Value::Object(versions)) = d.get_mut("versions") else {
        return Ok(None);
    };
    let mut removed = Vec::new();
    versions.retain(|ver, v| {
        let file = v
            .get("dist")
            .and_then(|d| d.get("tarball"))
            .and_then(Value::as_str)
            .and_then(url_file)
            .map_or_else(|| format!("{base}-{ver}.tgz"), str::to_string);
        let keep = present.contains(&file);
        if !keep {
            removed.push(ver.clone());
        }
        keep
    });
    if removed.is_empty() {
        return Ok(None);
    }
    let left = versions.clone();
    if let Some(Value::Object(times)) = d.get_mut("time") {
        for v in &removed {
            times.remove(v);
        }
    }
    let tags = obj(&mut d, "dist-tags");
    tags.retain(|_, v| v.as_str().is_some_and(|v| left.contains_key(v)));
    if !tags.contains_key("latest") {
        let sorted = sorted_versions(&left);
        let best = sorted
            .iter()
            .rev()
            .find(|v| !semver::is_prerelease(v))
            .or(sorted.last());
        if let Some(best) = best {
            tags.insert("latest".into(), best.clone().into());
        }
    }
    Ok(Some(serde_json::to_vec(&d)?))
}

/// Points every `dist.tarball` at this server.
pub fn rewrite_tarballs(data: &[u8], repo_name: &str, base_url: &str) -> anyhow::Result<Vec<u8>> {
    let mut d: Doc = serde_json::from_slice(data)?;
    let Some(pkg) = d
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Ok(data.to_vec());
    };
    let base = format!(
        "{}/repository/{}/{pkg}/-/",
        base_url.trim_end_matches('/'),
        path_escape(repo_name)
    );
    if let Some(Value::Object(versions)) = d.get_mut("versions") {
        for v in versions.values_mut() {
            let Some(Value::Object(dist)) = v.get_mut("dist") else {
                continue;
            };
            let Some(file) = dist
                .get("tarball")
                .and_then(Value::as_str)
                .and_then(url_file)
            else {
                continue;
            };
            let url = format!("{base}{file}");
            dist.insert("tarball".into(), url.into());
        }
    }
    Ok(serde_json::to_vec(&d)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merges_members() {
        let a = r#"{"name":"p","description":"from a","dist-tags":{"latest":"1.0.0","next":"2.0.0-rc.1"},"versions":{"1.0.0":{"v":"a"},"2.0.0-rc.1":{"v":"a"}},"time":{"created":"2020-01-02","modified":"2021-01-01","1.0.0":"2020-01-02"},"_rev":"3-x"}"#;
        let b = r#"{"name":"p","description":"from b","dist-tags":{"latest":"1.5.0","gone":"7.0.0"},"versions":{"1.0.0":{"v":"b"},"1.5.0":{"v":"b"}},"time":{"created":"2020-01-01","modified":"2022-01-01"}}"#;
        let out = merge(&[a.into(), b.into(), b"garbage".to_vec()]).unwrap();
        let m: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(m["versions"].as_object().unwrap().len(), 3);
        assert_eq!(
            m["versions"]["1.0.0"]["v"], "a",
            "first member wins duplicates"
        );
        assert_eq!(m["dist-tags"]["latest"], "1.5.0");
        assert_eq!(m["dist-tags"]["next"], "2.0.0-rc.1");
        assert!(m["dist-tags"].get("gone").is_none());
        assert_eq!(m["time"]["created"], "2020-01-01");
        assert_eq!(m["time"]["modified"], "2022-01-01");
        assert_eq!(m["description"], "from a");
        assert!(m.get("_rev").is_none());
        assert!(merge(&[b"x".to_vec()]).is_err());
    }

    #[test]
    fn prunes_versions_without_tarballs() {
        let doc = json!({
            "name": "@s/pkg",
            "dist-tags": {"latest": "2.0.0", "next": "3.0.0-rc.1", "old": "1.0.0"},
            "versions": {
                "1.0.0": {"dist": {"tarball": "https://r.example/@s/pkg/-/pkg-1.0.0.tgz"}},
                "1.1.0": {"dist": {"tarball": "https://r.example/@s/pkg/-/pkg-1.1.0.tgz?x=1"}},
                "1.2.0-beta.1": {"dist": {"tarball": "https://r.example/@s/pkg/-/pkg-1.2.0-beta.1.tgz"}},
                "2.0.0": {"dist": {"tarball": "https://r.example/@s/pkg/-/pkg-2.0.0.tgz"}},
                "3.0.0-rc.1": {"dist": {"tarball": "https://r.example/@s/pkg/-/pkg-3.0.0-rc.1.tgz"}},
                "4.0.0": {"name": "no dist: the default file name counts"},
            },
            "time": {"created": "c", "modified": "m", "1.0.0": "t1", "2.0.0": "t2"},
        });
        let data = serde_json::to_vec(&doc).unwrap();
        let have = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<HashSet<_>>();

        let all = have(&[
            "pkg-1.0.0.tgz",
            "pkg-1.1.0.tgz",
            "pkg-1.2.0-beta.1.tgz",
            "pkg-2.0.0.tgz",
            "pkg-3.0.0-rc.1.tgz",
            "pkg-4.0.0.tgz",
        ]);
        assert!(prune(&data, &all).unwrap().is_none(), "nothing missing");

        let out = prune(
            &data,
            &have(&["pkg-1.0.0.tgz", "pkg-1.1.0.tgz", "pkg-1.2.0-beta.1.tgz"]),
        )
        .unwrap()
        .unwrap();
        let m: Value = serde_json::from_slice(&out).unwrap();
        let vs: Vec<&str> = m["versions"]
            .as_object()
            .unwrap()
            .keys()
            .map(|s| s.as_str())
            .collect();
        assert_eq!(vs, ["1.0.0", "1.1.0", "1.2.0-beta.1"]);
        assert_eq!(m["dist-tags"], json!({"latest": "1.1.0", "old": "1.0.0"}));
        assert_eq!(
            m["time"],
            json!({"created": "c", "modified": "m", "1.0.0": "t1"})
        );

        // Only prereleases left: latest takes the highest of them.
        let out = prune(
            &data,
            &have(&["pkg-1.2.0-beta.1.tgz", "pkg-3.0.0-rc.1.tgz"]),
        )
        .unwrap()
        .unwrap();
        let m: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            m["dist-tags"],
            json!({"latest": "3.0.0-rc.1", "next": "3.0.0-rc.1"})
        );

        // Nothing stored: no versions, no tags.
        let out = prune(&data, &HashSet::new()).unwrap().unwrap();
        let m: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(m["versions"], json!({}));
        assert_eq!(m["dist-tags"], json!({}));
        assert!(prune(b"not json", &all).is_err());
    }

    #[test]
    fn rewrites_tarballs() {
        let doc = r#"{"name":"@s/pkg","versions":{"1.0.0":{"dist":{"tarball":"https://registry.npmjs.org/@s/pkg/-/pkg-1.0.0.tgz?x=1","shasum":"abc"}},"2.0.0":{"name":"nodist"}}}"#;
        let out =
            rewrite_tarballs(doc.as_bytes(), "npm-public", "http://goatgan.local:8081/").unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(
            s.contains(r#""tarball":"http://goatgan.local:8081/repository/npm-public/@s/pkg/-/pkg-1.0.0.tgz""#),
            "{s}"
        );
        assert!(s.contains(r#""shasum":"abc""#));
    }
}
