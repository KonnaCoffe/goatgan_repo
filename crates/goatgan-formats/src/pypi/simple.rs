//! The simple repository API documents. Both are stored as PEP 691 JSON:
//!
//! ```text
//! simple/index.json          { meta, projects: [{ name }] }
//! simple/<project>/index.json  { meta, name, files: [...], versions: [...] }
//! ```
//!
//! A stored file `url` without a scheme is a path in the repository
//! (`packages/<project>/...`); it becomes an absolute URL when served.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use super::{dist, pep440};

pub const JSON: &str = "application/vnd.pypi.simple.v1+json";
pub const HTML: &str = "application/vnd.pypi.simple.v1+html";
const API_VERSION: &str = "1.1";
const PYTHONHOSTED: &str = "https://files.pythonhosted.org/packages/";
/// Key of the project description the repository keeps for its own pages
/// (PEP 691 leaves keys starting with `_` to the index server).
pub const INFO: &str = "_info";

pub fn meta() -> Value {
    json!({ "api-version": API_VERSION })
}

pub fn empty_project(name: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("meta".into(), meta());
    m.insert("name".into(), name.into());
    m.insert("files".into(), json!([]));
    m.insert("versions".into(), json!([]));
    m
}

pub fn files(doc: &Map<String, Value>) -> Vec<Map<String, Value>> {
    doc.get("files")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|f| f.as_object().cloned()).collect())
        .unwrap_or_default()
}

fn filename(f: &Map<String, Value>) -> &str {
    f.get("filename")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// Sets `files` (sorted by name) and the `versions` they hold.
pub fn set_files(doc: &mut Map<String, Value>, mut fs: Vec<Map<String, Value>>) {
    fs.sort_by(|a, b| filename(a).cmp(filename(b)));
    let mut versions: Vec<String> = Vec::new();
    for f in &fs {
        if let Some(n) = dist::parse_filename(filename(f)) {
            let v = pep440::normalize(&n.version).unwrap_or(n.version);
            if !versions.contains(&v) {
                versions.push(v);
            }
        }
    }
    versions.sort_by(|a, b| pep440::compare(a, b));
    doc.insert(
        "files".into(),
        Value::Array(fs.into_iter().map(Value::Object).collect()),
    );
    doc.insert("versions".into(), json!(versions));
}

pub fn parse(data: &[u8]) -> anyhow::Result<Map<String, Value>> {
    serde_json::from_slice(data).map_err(|e| anyhow::anyhow!("invalid index document: {e}"))
}

// ---- documents from an upstream index ----

/// The address files of a project page resolve against when they are not on
/// files.pythonhosted.org: the upstream URL without its trailing `simple/`.
pub fn upstream_root(upstream: &str) -> String {
    let u = format!("{}/", upstream.trim_end_matches('/'));
    match u.strip_suffix("simple/") {
        Some(r) if r.ends_with('/') => r.to_string(),
        _ => u,
    }
}

/// Turns an upstream page (JSON or HTML) into a stored document. File URLs on
/// files.pythonhosted.org become `packages/<project>/<path>`, URLs below the
/// upstream root `packages/<project>/~/<path>`; other hosts stay absolute.
pub fn adopt(project: Option<&str>, upstream: &str, data: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut doc = if looks_like_html(data) {
        from_html(project, data)
    } else {
        parse(data)?
    };
    let Some(project) = project else {
        doc.insert("meta".into(), meta());
        return Ok(serde_json::to_vec(&doc)?);
    };
    let page = format!("{}/{project}/", upstream.trim_end_matches('/'));
    let root = upstream_root(upstream);
    let mut out = Vec::new();
    for mut f in files(&doc) {
        let Some(url) = f.get("url").and_then(Value::as_str) else {
            continue;
        };
        let (url, fragment) = match url.split_once('#') {
            Some((u, frag)) => (u.to_string(), Some(frag.to_string())),
            None => (url.to_string(), None),
        };
        // `#sha256=...` of an HTML page goes to `hashes`.
        if let Some((alg, h)) = fragment.as_deref().and_then(|f| f.split_once('=')) {
            let hashes = f.entry("hashes").or_insert_with(|| json!({}));
            if let Some(m) = hashes.as_object_mut() {
                m.entry(alg.to_string()).or_insert_with(|| h.into());
            }
        }
        let abs = resolve(&page, &url);
        let stored = if let Some(rest) = abs.strip_prefix(PYTHONHOSTED) {
            format!("packages/{project}/{rest}")
        } else if let Some(rest) = abs.strip_prefix(&root) {
            format!("packages/{project}/~/{rest}")
        } else {
            abs
        };
        f.insert("url".into(), stored.into());
        out.push(f);
    }
    doc.insert("meta".into(), meta());
    if doc.get("name").and_then(Value::as_str).is_none() {
        doc.insert("name".into(), project.into());
    }
    let versions = doc.get("versions").cloned();
    set_files(&mut doc, out);
    if let Some(v) = versions.filter(Value::is_array) {
        // The upstream may list versions without files (all yanked or removed).
        doc.insert("versions".into(), v);
    }
    Ok(serde_json::to_vec(&doc)?)
}

fn looks_like_html(data: &[u8]) -> bool {
    let start = data
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(0);
    data.get(start) == Some(&b'<')
}

/// Resolves `href` against the page URL.
pub fn resolve(page: &str, href: &str) -> String {
    if href.contains("://") {
        return href.to_string();
    }
    let (scheme, rest) = page.split_once("://").unwrap_or(("https", page));
    let host_end = rest.find('/').unwrap_or(rest.len());
    let (host, path) = rest.split_at(host_end);
    if let Some(abs) = href.strip_prefix("//") {
        return format!("{scheme}://{abs}");
    }
    let joined = if href.starts_with('/') {
        href.to_string()
    } else {
        let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
        format!("{dir}{href}")
    };
    let mut parts: Vec<&str> = Vec::new();
    let trailing = joined.ends_with('/');
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    let mut out = format!("{scheme}://{host}/{}", parts.join("/"));
    if trailing && !out.ends_with('/') {
        out.push('/');
    }
    out
}

/// Reads the anchors of a PEP 503 page.
fn from_html(project: Option<&str>, data: &[u8]) -> Map<String, Value> {
    let text = String::from_utf8_lossy(data);
    let mut anchors = Vec::new();
    let lower = text.to_ascii_lowercase();
    let mut at = 0;
    while let Some(i) = lower[at..].find("<a") {
        let start = at + i;
        let Some(tag_end) = text[start..].find('>').map(|j| start + j) else {
            break;
        };
        let Some(close) = lower[tag_end..].find("</a").map(|j| tag_end + j) else {
            break;
        };
        let attrs = attributes(&text[start + 2..tag_end]);
        let label = unescape(text[tag_end + 1..close].trim());
        anchors.push((attrs, label));
        at = close + 3;
    }
    let mut doc = Map::new();
    match project {
        None => {
            let projects: Vec<Value> = anchors
                .into_iter()
                .filter(|(_, l)| !l.is_empty())
                .map(|(_, l)| json!({ "name": l }))
                .collect();
            doc.insert("projects".into(), projects.into());
        }
        Some(p) => {
            let mut fs = Vec::new();
            for (attrs, label) in anchors {
                let Some(href) = attrs
                    .iter()
                    .find(|(k, _)| k == "href")
                    .map(|(_, v)| v.clone())
                else {
                    continue;
                };
                let mut f = Map::new();
                let name = if label.is_empty() {
                    href.split('#')
                        .next()
                        .unwrap_or_default()
                        .rsplit('/')
                        .next()
                        .unwrap_or_default()
                        .to_string()
                } else {
                    label
                };
                f.insert("filename".into(), name.into());
                f.insert("url".into(), href.into());
                f.insert("hashes".into(), json!({}));
                for (k, v) in &attrs {
                    match k.as_str() {
                        "data-requires-python" => {
                            f.insert("requires-python".into(), v.clone().into());
                        }
                        "data-yanked" => {
                            let y: Value = if v.is_empty() {
                                true.into()
                            } else {
                                v.clone().into()
                            };
                            f.insert("yanked".into(), y);
                        }
                        "data-core-metadata" | "data-dist-info-metadata" => {
                            let m = match v.split_once('=') {
                                Some((alg, h)) => json!({ alg: h }),
                                None => true.into(),
                            };
                            f.insert("core-metadata".into(), m);
                        }
                        _ => {}
                    }
                }
                fs.push(f);
            }
            doc.insert("name".into(), p.into());
            doc.insert(
                "files".into(),
                Value::Array(fs.into_iter().map(Value::Object).collect()),
            );
        }
    }
    doc
}

/// `key="value"` pairs of a tag (keys lowercase, values unescaped).
fn attributes(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let ks = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' {
            i += 1;
        }
        let key = s[ks..i].to_ascii_lowercase();
        if key.is_empty() {
            i += 1;
            continue;
        }
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() || b[i] != b'=' {
            out.push((key, String::new()));
            continue;
        }
        i += 1;
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let value = if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
            let q = b[i];
            let vs = i + 1;
            let ve = s[vs..].find(q as char).map_or(b.len(), |j| vs + j);
            i = (ve + 1).min(b.len());
            &s[vs..ve]
        } else {
            let vs = i;
            while i < b.len() && !b[i].is_ascii_whitespace() {
                i += 1;
            }
            &s[vs..i]
        };
        out.push((key, unescape(value)));
    }
    out
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&amp;", "&")
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// ---- group merge and pruning ----

/// Combines members' documents: project lists by name, a project's files by
/// file name. The first member's entry wins.
pub fn merge(parts: &[Vec<u8>]) -> anyhow::Result<Vec<u8>> {
    let docs: Vec<Map<String, Value>> = parts.iter().filter_map(|p| parse(p).ok()).collect();
    let Some(first) = docs.first() else {
        anyhow::bail!("no index document to merge");
    };
    let mut out = first.clone();
    if first.contains_key("projects") {
        let mut seen = HashSet::new();
        let mut projects = Vec::new();
        for d in &docs {
            for p in d
                .get("projects")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let n = p.get("name").and_then(Value::as_str).unwrap_or_default();
                if seen.insert(dist::normalize(n)) {
                    projects.push(p.clone());
                }
            }
        }
        projects.sort_by_key(|p| {
            dist::normalize(p.get("name").and_then(Value::as_str).unwrap_or_default())
        });
        out.insert("projects".into(), projects.into());
        return Ok(serde_json::to_vec(&out)?);
    }
    let mut seen = HashSet::new();
    let mut fs = Vec::new();
    let mut versions: Vec<String> = Vec::new();
    for d in &docs {
        for f in files(d) {
            if seen.insert(filename(&f).to_string()) {
                fs.push(f);
            }
        }
        for v in d
            .get("versions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(v) = v.as_str().filter(|v| !versions.iter().any(|x| x == v)) {
                versions.push(v.to_string());
            }
        }
    }
    set_files(&mut out, fs);
    let mut listed: Vec<String> = out
        .get("versions")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    for v in versions {
        if !listed.contains(&v) {
            listed.push(v);
        }
    }
    listed.sort_by(|a, b| pep440::compare(a, b));
    out.insert("versions".into(), json!(listed));
    Ok(serde_json::to_vec(&out)?)
}

/// Drops files that are not stored. `Ok(None)` = all of them are.
pub fn prune(data: &[u8], present: &HashSet<String>) -> anyhow::Result<Option<Vec<u8>>> {
    let mut doc = parse(data)?;
    let fs = files(&doc);
    let kept: Vec<_> = fs
        .iter()
        .filter(|f| present.contains(filename(f)))
        .cloned()
        .collect();
    if kept.len() == fs.len() {
        return Ok(None);
    }
    set_files(&mut doc, kept);
    Ok(Some(serde_json::to_vec(&doc)?))
}

// ---- serving ----

/// Which representation the client asked for: JSON or HTML (with its content type).
pub fn negotiate(accept: &str, query: &str) -> (bool, &'static str) {
    let asked = query
        .split('&')
        .find_map(|p| p.strip_prefix("format="))
        .map(|f| {
            f.replace("%2B", "+")
                .replace("%2b", "+")
                .replace("%2F", "/")
                .replace("%2f", "/")
        });
    let pick =
        |t: &str| -> Option<(bool, &'static str)> {
            match t {
                "application/vnd.pypi.simple.v1+json"
                | "application/vnd.pypi.simple.latest+json" => Some((true, JSON)),
                "application/vnd.pypi.simple.v1+html"
                | "application/vnd.pypi.simple.latest+html" => Some((false, HTML)),
                "text/html" | "*/*" | "text/*" => Some((false, "text/html; charset=utf-8")),
                _ => None,
            }
        };
    if let Some(f) = asked.as_deref().and_then(pick) {
        return f;
    }
    let mut best: Option<(f32, usize, (bool, &'static str))> = None;
    for (i, item) in accept.split(',').enumerate() {
        let mut parts = item.split(';');
        let t = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
        let q = parts
            .find_map(|p| {
                p.trim()
                    .strip_prefix("q=")
                    .and_then(|q| q.trim().parse::<f32>().ok())
            })
            .unwrap_or(1.0);
        let Some(choice) = pick(&t) else { continue };
        if q <= 0.0 {
            continue;
        }
        if best.is_none_or(|(bq, bi, _)| q > bq || (q == bq && i < bi)) {
            best = Some((q, i, choice));
        }
    }
    best.map_or((false, "text/html; charset=utf-8"), |(_, _, c)| c)
}

fn absolute(url: &str, files_base: &str) -> String {
    if url.contains("://") {
        url.to_string()
    } else {
        format!("{files_base}{url}")
    }
}

/// The project page for a client. `files_base` is `<origin>/repository/<repo>/`.
pub fn render_project(data: &[u8], files_base: &str, json: bool) -> anyhow::Result<Vec<u8>> {
    let mut doc = parse(data)?;
    doc.remove(INFO);
    let name = doc
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut fs = files(&doc);
    for f in &mut fs {
        let url = f.get("url").and_then(Value::as_str).unwrap_or_default();
        let abs = absolute(url, files_base);
        f.insert("url".into(), abs.into());
    }
    if json {
        doc.insert("meta".into(), meta());
        doc.insert(
            "files".into(),
            Value::Array(fs.into_iter().map(Value::Object).collect()),
        );
        return Ok(serde_json::to_vec(&doc)?);
    }
    let mut html = format!(
        "<!DOCTYPE html>\n<html>\n<head>\n<meta name=\"pypi:repository-version\" content=\"{API_VERSION}\">\n<title>Links for {n}</title>\n</head>\n<body>\n<h1>Links for {n}</h1>\n",
        n = escape(&name)
    );
    for f in &fs {
        let mut href = f
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if let Some(h) = f
            .get("hashes")
            .and_then(|h| h.get("sha256"))
            .and_then(Value::as_str)
        {
            href.push_str(&format!("#sha256={h}"));
        }
        let mut a = format!("<a href=\"{}\"", escape(&href));
        if let Some(rp) = f
            .get("requires-python")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            a.push_str(&format!(" data-requires-python=\"{}\"", escape(rp)));
        }
        match f
            .get("core-metadata")
            .or_else(|| f.get("dist-info-metadata"))
        {
            Some(Value::Object(m)) => {
                if let Some((alg, h)) = m.iter().next().and_then(|(k, v)| Some((k, v.as_str()?))) {
                    let v = escape(&format!("{alg}={h}"));
                    a.push_str(&format!(
                        " data-core-metadata=\"{v}\" data-dist-info-metadata=\"{v}\""
                    ));
                }
            }
            Some(Value::Bool(true)) => {
                a.push_str(" data-core-metadata=\"true\" data-dist-info-metadata=\"true\"")
            }
            _ => {}
        }
        match f.get("yanked") {
            Some(Value::String(reason)) => {
                a.push_str(&format!(" data-yanked=\"{}\"", escape(reason)))
            }
            Some(Value::Bool(true)) => a.push_str(" data-yanked=\"\""),
            _ => {}
        }
        html.push_str(&format!("{a}>{}</a><br/>\n", escape(filename(f))));
    }
    html.push_str("</body>\n</html>\n");
    Ok(html.into_bytes())
}

/// The project list for a client.
pub fn render_root(data: &[u8], json: bool) -> anyhow::Result<Vec<u8>> {
    let mut doc = parse(data)?;
    if json {
        doc.insert("meta".into(), meta());
        return Ok(serde_json::to_vec(&doc)?);
    }
    let mut html = format!(
        "<!DOCTYPE html>\n<html>\n<head>\n<meta name=\"pypi:repository-version\" content=\"{API_VERSION}\">\n<title>Simple index</title>\n</head>\n<body>\n"
    );
    for p in doc
        .get("projects")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let n = p.get("name").and_then(Value::as_str).unwrap_or_default();
        html.push_str(&format!(
            "<a href=\"{}/\">{}</a><br/>\n",
            escape(&dist::normalize(n)),
            escape(n)
        ));
    }
    html.push_str("</body>\n</html>\n");
    Ok(html.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolving() {
        let page = "https://idx.example.com/simple/demo/";
        assert_eq!(
            resolve(page, "../../packages/demo-1.0.tar.gz"),
            "https://idx.example.com/packages/demo-1.0.tar.gz"
        );
        assert_eq!(
            resolve(page, "/files/a.whl"),
            "https://idx.example.com/files/a.whl"
        );
        assert_eq!(
            resolve(page, "a.whl"),
            "https://idx.example.com/simple/demo/a.whl"
        );
        assert_eq!(resolve(page, "https://x.org/a.whl"), "https://x.org/a.whl");
        assert_eq!(
            upstream_root("https://pypi.org/simple/"),
            "https://pypi.org/"
        );
        assert_eq!(
            upstream_root("https://idx.example.com/pypi"),
            "https://idx.example.com/pypi/"
        );
    }

    #[test]
    fn upstream_pages_are_adopted() {
        let page = json!({
            "meta": { "api-version": "1.1" },
            "name": "demo",
            "files": [
                { "filename": "demo-1.0-py3-none-any.whl",
                  "url": "https://files.pythonhosted.org/packages/ab/cd/0123/demo-1.0-py3-none-any.whl",
                  "hashes": { "sha256": "aa" }, "requires-python": ">=3.8", "core-metadata": { "sha256": "bb" } },
                { "filename": "demo-1.1.tar.gz", "url": "../../packages/demo-1.1.tar.gz#sha256=cc", "hashes": {} },
                { "filename": "demo-0.9.tar.gz", "url": "https://elsewhere.example.org/demo-0.9.tar.gz", "hashes": {} }
            ],
            "versions": ["0.9", "1.0", "1.1"]
        });
        let out = adopt(
            Some("demo"),
            "https://idx.example.com/simple/",
            &serde_json::to_vec(&page).unwrap(),
        )
        .unwrap();
        let doc = parse(&out).unwrap();
        let fs = files(&doc);
        let url = |n: &str| {
            fs.iter().find(|f| filename(f) == n).unwrap()["url"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(
            url("demo-1.0-py3-none-any.whl"),
            "packages/demo/ab/cd/0123/demo-1.0-py3-none-any.whl"
        );
        assert_eq!(
            url("demo-1.1.tar.gz"),
            "packages/demo/~/packages/demo-1.1.tar.gz"
        );
        assert_eq!(
            url("demo-0.9.tar.gz"),
            "https://elsewhere.example.org/demo-0.9.tar.gz"
        );
        let tgz = fs
            .iter()
            .find(|f| filename(f) == "demo-1.1.tar.gz")
            .unwrap();
        assert_eq!(tgz["hashes"]["sha256"], "cc");

        let html = br#"<!DOCTYPE html><html><body>
            <a href="../../packages/demo-1.1.tar.gz#sha256=cc" data-requires-python="&gt;=3.8">demo-1.1.tar.gz</a><br/>
            <A HREF='https://files.pythonhosted.org/packages/ab/cd/0123/demo-1.0-py3-none-any.whl' data-yanked>demo-1.0-py3-none-any.whl</A>
        </body></html>"#;
        let doc =
            parse(&adopt(Some("demo"), "https://idx.example.com/simple/", html).unwrap()).unwrap();
        let fs = files(&doc);
        assert_eq!(fs.len(), 2);
        let tgz = fs
            .iter()
            .find(|f| filename(f) == "demo-1.1.tar.gz")
            .unwrap();
        assert_eq!(tgz["requires-python"], ">=3.8");
        assert_eq!(tgz["hashes"]["sha256"], "cc");
        assert_eq!(doc["versions"], json!(["1.0", "1.1"]));
        let whl = fs
            .iter()
            .find(|f| filename(f) == "demo-1.0-py3-none-any.whl")
            .unwrap();
        assert_eq!(whl["yanked"], true);
    }

    #[test]
    fn serving() {
        let mut doc = empty_project("Demo");
        set_files(
            &mut doc,
            vec![
                json!({ "filename": "demo-1.0.tar.gz", "url": "packages/demo/1.0/demo-1.0.tar.gz",
                          "hashes": { "sha256": "aa" }, "requires-python": ">=3.8" })
                .as_object()
                .unwrap()
                .clone(),
            ],
        );
        doc.insert(INFO.into(), json!({ "summary": "x" }));
        let data = serde_json::to_vec(&doc).unwrap();
        let base = "http://h/repository/py/";
        let j: Value = serde_json::from_slice(&render_project(&data, base, true).unwrap()).unwrap();
        assert_eq!(
            j["files"][0]["url"],
            "http://h/repository/py/packages/demo/1.0/demo-1.0.tar.gz"
        );
        assert!(j.get(INFO).is_none());
        let h = String::from_utf8(render_project(&data, base, false).unwrap()).unwrap();
        assert!(h.contains(r#"<a href="http://h/repository/py/packages/demo/1.0/demo-1.0.tar.gz#sha256=aa" data-requires-python="&gt;=3.8">demo-1.0.tar.gz</a>"#), "{h}");

        assert!(negotiate("application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html; q=0.1, text/html; q=0.01", "").0);
        assert_eq!(
            negotiate("text/html", ""),
            (false, "text/html; charset=utf-8")
        );
        assert_eq!(negotiate("", ""), (false, "text/html; charset=utf-8"));
        assert!(negotiate("text/html", "format=application/vnd.pypi.simple.v1%2Bjson").0);
    }

    #[test]
    fn merging_and_pruning() {
        let a = json!({ "meta": meta(), "name": "demo", "files": [
            { "filename": "demo-1.0.tar.gz", "url": "packages/demo/1.0/demo-1.0.tar.gz", "hashes": {} }
        ], "versions": ["1.0"] });
        let b = json!({ "meta": meta(), "name": "demo", "files": [
            { "filename": "demo-1.0.tar.gz", "url": "packages/demo/ab/cd/00/demo-1.0.tar.gz", "hashes": {} },
            { "filename": "demo-2.0.tar.gz", "url": "packages/demo/ab/cd/01/demo-2.0.tar.gz", "hashes": {} }
        ], "versions": ["1.0", "2.0"] });
        let m = parse(
            &merge(&[
                serde_json::to_vec(&a).unwrap(),
                serde_json::to_vec(&b).unwrap(),
            ])
            .unwrap(),
        )
        .unwrap();
        let fs = files(&m);
        assert_eq!(fs.len(), 2);
        assert_eq!(fs[0]["url"], "packages/demo/1.0/demo-1.0.tar.gz");
        assert_eq!(m["versions"], json!(["1.0", "2.0"]));

        let present: HashSet<String> = ["demo-2.0.tar.gz".to_string()].into();
        let p = parse(
            &prune(&serde_json::to_vec(&b).unwrap(), &present)
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(files(&p).len(), 1);
        assert_eq!(p["versions"], json!(["2.0"]));

        let ra = json!({ "meta": meta(), "projects": [{ "name": "B" }, { "name": "a" }] });
        let rb = json!({ "meta": meta(), "projects": [{ "name": "b" }, { "name": "c" }] });
        let r = parse(
            &merge(&[
                serde_json::to_vec(&ra).unwrap(),
                serde_json::to_vec(&rb).unwrap(),
            ])
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            r["projects"],
            json!([{ "name": "a" }, { "name": "B" }, { "name": "c" }])
        );
    }
}
