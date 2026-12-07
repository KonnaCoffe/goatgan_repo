//! NuGet V3: a generated service index, the flat container (restore),
//! package push and delete, and registration metadata (`dotnet add package`).
//!
//! Storage layout (lowercase, see `formats/nuget.yaml`):
//!
//! ```text
//! <id>/index.json                       versions, regenerated on every change
//! <id>/<version>/<id>.<version>.nupkg
//! <id>/<version>/<id>.nuspec
//! ```

use std::path::Path;

use async_trait::async_trait;
use goatgan_rules::RuleSet;
use serde_json::{json, Value};

use crate::{project, Coordinates, Format, RepoAccess, Request, Response};

mod multipart;
mod nuspec;
mod version;

pub use version::{compare as compare_versions, normalize as normalize_version};

const MAX_PUSH: u64 = 512 << 20;
const FLAT_PREFIX: &str = "v3/flatcontainer/";
const REGISTRATION_DIR: &str = "v3/registration/";
pub const MERGER: &str = "nuget-versions";

pub struct NuGet {
    rules: RuleSet,
}

impl NuGet {
    pub fn new(rules: RuleSet) -> Self {
        Self { rules }
    }
}

fn index_json(versions: &[String]) -> Vec<u8> {
    serde_json::to_vec(&json!({ "versions": versions })).expect("serializable")
}

fn sort_versions(vs: &mut [String]) {
    vs.sort_by(|a, b| version::compare(a, b));
}

/// The versions of `id` that have a stored `.nupkg`, ascending.
async fn list_versions(repo: &dyn RepoAccess, id: &str) -> anyhow::Result<Vec<String>> {
    let mut vs: Vec<String> = Vec::new();
    for p in repo.list(&format!("{id}/")).await? {
        let parts: Vec<&str> = p.split('/').collect();
        if parts.len() == 3 && parts[2].ends_with(".nupkg") && !vs.iter().any(|v| v == parts[1]) {
            vs.push(parts[1].to_string());
        }
    }
    sort_versions(&mut vs);
    Ok(vs)
}

/// Keeps `<id>/index.json` in step with the stored packages.
async fn regenerate_index(repo: &dyn RepoAccess, id: &str) -> anyhow::Result<()> {
    let vs = list_versions(repo, id).await?;
    let path = format!("{id}/index.json");
    if vs.is_empty() {
        repo.delete(&path).await
    } else {
        repo.write(&path, index_json(&vs)).await
    }
}

/// Unions the version lists of group members.
pub fn merge_versions(parts: &[Vec<u8>]) -> anyhow::Result<Vec<u8>> {
    #[derive(serde::Deserialize)]
    struct Index {
        versions: Vec<String>,
    }
    let mut all: Vec<String> = Vec::new();
    let mut ok = false;
    for p in parts {
        let Ok(idx) = serde_json::from_slice::<Index>(p) else {
            continue;
        };
        ok = true;
        for v in idx.versions {
            if !all.contains(&v) {
                all.push(v);
            }
        }
    }
    anyhow::ensure!(ok, "no parsable version index");
    sort_versions(&mut all);
    Ok(index_json(&all))
}

fn service_index(repo_url: &str, kind: &str) -> Response {
    let reg = format!("{repo_url}{REGISTRATION_DIR}");
    let mut res = vec![
        json!({ "@id": format!("{repo_url}{FLAT_PREFIX}"), "@type": "PackageBaseAddress/3.0.0", "comment": "Package content and version listing" }),
        // Registration lets `dotnet add package` find the latest version; every kind offers it.
        json!({ "@id": reg, "@type": "RegistrationsBaseUrl", "comment": "Package metadata" }),
        json!({ "@id": reg, "@type": "RegistrationsBaseUrl/3.6.0" }),
        json!({ "@id": reg, "@type": "RegistrationsBaseUrl/Versioned" }),
    ];
    if kind == "hosted" {
        res.push(json!({ "@id": format!("{repo_url}v2/package"), "@type": "PackagePublish/2.0.0", "comment": "Push and delete packages" }));
    }
    Response::json(200, &json!({ "version": "3.0.0", "resources": res }))
}

/// Handles `PUT v2/package` (multipart form with the `.nupkg`). The package
/// is copied out of the spooled request to a temporary file; only its zip
/// directory and `.nuspec` are read, then the file is stored as is.
async fn push(req: &Request<'_>, repo: &dyn RepoAccess) -> anyhow::Result<Response> {
    let Some(boundary) = req.header("content-type").and_then(multipart::boundary) else {
        return Ok(Response::text(400, "expected a multipart/form-data body"));
    };
    let Some(body) = req.body else {
        return Ok(Response::text(400, "no package in request"));
    };
    let (body, tmp_dir) = (body.to_path_buf(), req.tmp_dir.to_path_buf());
    // Zip and multipart parsing are blocking file I/O.
    let parsed = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let mut tmp = tempfile_in(&tmp_dir)?;
        let src = std::io::BufReader::new(std::fs::File::open(&body)?);
        let out = multipart::copy_first_part(src, &boundary, tmp.as_file_mut(), MAX_PUSH)?;
        let res = match out {
            multipart::Outcome::Invalid(m) => Err(Response::text(400, m)),
            multipart::Outcome::TooLarge => Err(Response::text(413, "package too large")),
            multipart::Outcome::Copied(0) => Err(Response::text(400, "no package in request")),
            multipart::Outcome::Copied(_) => {
                std::io::Write::flush(tmp.as_file_mut())?;
                nuspec::read_from_nupkg(tmp.path())
                    .map(|(raw, spec)| (raw, spec, tmp))
                    .map_err(|e| Response::text(400, e))
            }
        };
        Ok(res)
    })
    .await??;
    let (raw_spec, spec, tmp) = match parsed {
        Ok(x) => x,
        Err(resp) => return Ok(resp),
    };

    let raw_id = spec.metadata.id.trim();
    if !version::valid_id(raw_id) {
        return Ok(Response::text(
            400,
            format!("invalid package id {raw_id:?}"),
        ));
    }
    let Some(ver) = version::normalize(&spec.metadata.version) else {
        return Ok(Response::text(
            400,
            format!("invalid package version {:?}", spec.metadata.version),
        ));
    };
    let id = raw_id.to_ascii_lowercase();
    let dir = format!("{id}/{ver}/");
    let nupkg = format!("{dir}{id}.{ver}.nupkg");
    let nuspec_path = format!("{dir}{id}.nuspec");
    if repo.exists(&nupkg).await? {
        return Ok(Response::text(
            409,
            format!("Package {raw_id} {ver} already exists. Versions are immutable."),
        ));
    }
    // nuspec first, then the package, then the index that makes it visible.
    repo.write(&nuspec_path, raw_spec).await?;
    if let Err(e) = repo.write_file(&nupkg, tmp.path()).await {
        let _ = repo.delete(&nuspec_path).await;
        return Err(e);
    }
    regenerate_index(repo, &id).await?;
    Ok(Response {
        status: 201,
        content_type: "text/plain".into(),
        body: Vec::new(),
    })
}

fn tempfile_in(dir: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new().prefix("nupkg-").tempfile_in(dir)
}

/// Handles `DELETE v2/package/<id>/<version>` (removes the version for good;
/// there is no unlisted state).
async fn remove(repo: &dyn RepoAccess, rest: &str) -> anyhow::Result<Response> {
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() != 2 {
        return Ok(Response::text(400, "expected /<id>/<version>"));
    }
    let (Some(ver), true) = (version::normalize(parts[1]), version::valid_id(parts[0])) else {
        return Ok(Response::text(400, "invalid id or version"));
    };
    let id = parts[0].to_ascii_lowercase();
    let paths = repo.list(&format!("{id}/{ver}/")).await?;
    if paths.is_empty() {
        return Ok(Response::text(404, "package not found"));
    }
    for p in paths {
        repo.delete(&p).await?;
    }
    regenerate_index(repo, &id).await?;
    Ok(Response {
        status: 204,
        content_type: "text/plain".into(),
        body: Vec::new(),
    })
}

/// Serves `v3/registration/<id>/index.json` with every version inline in a
/// single page, which is enough for client version lookups.
async fn registration(req: &Request<'_>, repo_url: &str, rest: &str) -> anyhow::Result<Response> {
    let rest = rest.to_ascii_lowercase();
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() != 2 || parts[1] != "index.json" {
        return Ok(Response::text(404, "not found"));
    }
    let id = parts[0];
    let hosted = match req.repo {
        Some(repo) if req.kind == "hosted" => Some(repo),
        _ => None,
    };
    let versions = match hosted {
        Some(repo) => list_versions(repo, id).await?,
        None => {
            // Proxies and groups: derive the version list from their (merged) flat-container index.
            let Some(b) = req.get.get(&format!("{id}/index.json")).await? else {
                return Ok(Response::text(404, "package not found"));
            };
            #[derive(serde::Deserialize)]
            struct Index {
                versions: Vec<String>,
            }
            serde_json::from_slice::<Index>(&b)?.versions
        }
    };
    let (Some(lower), Some(upper)) = (versions.first(), versions.last()) else {
        return Ok(Response::text(404, "package not found"));
    };
    let reg_url = format!("{repo_url}{REGISTRATION_DIR}{id}/index.json");
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let mut items = Vec::with_capacity(versions.len());
    for v in &versions {
        let nupkg_url = format!("{repo_url}{FLAT_PREFIX}{id}/{v}/{id}.{v}.nupkg");
        let mut entry = json!({
            "@id": format!("{reg_url}#{v}"), "@type": "PackageDetails", "id": id, "version": v,
            "listed": true, "packageContent": nupkg_url, "dependencyGroups": [],
            // Only versions are known without fetching every nuspec; restore reads
            // dependencies from the flat container, not from here. Clients still
            // expect the descriptive fields to exist.
            "description": "", "authors": "", "summary": "", "projectUrl": "", "tags": [],
        });
        if let Some(repo) = hosted {
            let path = format!("{id}/{v}/{id}.nuspec");
            if let Some(raw) = repo.read_at_most(&path, nuspec::MAX_NUSPEC).await? {
                if let Ok(spec) = nuspec::parse(&raw) {
                    let m = &spec.metadata;
                    if !m.id.is_empty() {
                        entry["id"] = Value::from(m.id.as_str());
                    }
                    entry["description"] = Value::from(m.description.as_str());
                    entry["authors"] = Value::from(m.authors.as_str());
                    entry["summary"] = Value::from(m.summary.as_str());
                    entry["projectUrl"] = Value::from(m.project_url.as_str());
                    entry["tags"] = m.tags.split_whitespace().collect::<Vec<_>>().into();
                    entry["dependencyGroups"] = spec.dependency_groups();
                }
            }
        }
        items.push(json!({
            "@id": format!("{reg_url}#leaf/{v}"), "@type": "Package", "commitTimeStamp": now,
            "catalogEntry": entry, "packageContent": nupkg_url, "registration": reg_url,
        }));
    }
    let page = json!({
        "@id": format!("{reg_url}#page/{lower}/{upper}"), "@type": "catalog:CatalogPage",
        "count": items.len(), "lower": lower, "upper": upper, "items": items,
    });
    Ok(Response::json(
        200,
        &json!({ "@id": reg_url, "count": 1, "items": [page] }),
    ))
}

#[async_trait]
impl Format for NuGet {
    fn name(&self) -> &str {
        &self.rules.name
    }

    fn rules(&self) -> &RuleSet {
        &self.rules
    }

    fn parse_coordinates(&self, p: &str) -> Option<Coordinates> {
        let parts: Vec<&str> = p.split('/').collect();
        if parts.len() != 3 || !parts[2].ends_with(".nupkg") {
            return None;
        }
        Some(Coordinates {
            namespace: String::new(),
            name: parts[0].into(),
            version: parts[1].into(),
        })
    }

    fn version_order(&self) -> Option<fn(&str, &str) -> std::cmp::Ordering> {
        Some(version::compare)
    }

    fn describes(&self, path: &str) -> bool {
        path.ends_with(".nuspec")
    }

    /// The package and its stored `.nuspec` both belong to the version;
    /// the `.nuspec` describes it.
    fn package_of(&self, path: &str) -> Option<String> {
        match path.split('/').collect::<Vec<_>>()[..] {
            [id, "index.json"] => Some(id.into()),
            _ => self.index_file(path, None).map(|i| i.key),
        }
    }

    fn index_file(&self, path: &str, data: Option<&[u8]>) -> Option<project::Indexed> {
        let parts: Vec<&str> = path.split('/').collect();
        let [id, version, file] = parts[..] else {
            return None;
        };
        if !(file.ends_with(".nupkg") || file.ends_with(".nuspec")) {
            return None;
        }
        let info = data.filter(|_| self.describes(path)).and_then(|d| {
            let m = nuspec::parse(d).ok()?.metadata;
            let description = if m.description.trim().is_empty() {
                m.summary
            } else {
                m.description
            };
            let license = if m.license.text.trim().is_empty() {
                m.license_url
            } else {
                m.license.text
            };
            Some(project::ProjectInfo {
                description: project::clip(description.trim().to_string(), 2000),
                license: license.trim().to_string(),
                homepage: m.project_url.trim().to_string(),
            })
        });
        Some(project::Indexed {
            key: id.into(),
            scope: String::new(),
            name: id.into(),
            version: Some(version.into()),
            info,
        })
    }

    fn merge(&self, merger: &str, parts: &[Vec<u8>]) -> Option<anyhow::Result<Vec<u8>>> {
        (merger == MERGER).then(|| merge_versions(parts))
    }

    fn regenerated(&self, p: &str) -> bool {
        matches!(p.split('/').collect::<Vec<_>>()[..], [_, "index.json"])
    }

    async fn on_changed(&self, repo: &dyn RepoAccess, p: &str) -> anyhow::Result<()> {
        match p.split('/').collect::<Vec<_>>()[..] {
            [id, _, _] => regenerate_index(repo, id).await,
            _ => Ok(()),
        }
    }

    /// The flat container is served under `v3/flatcontainer/` and stored
    /// lowercase at the root (ids and versions are case-insensitive).
    fn asset_path(&self, p: &str) -> String {
        match p.strip_prefix(FLAT_PREFIX) {
            Some(rest) => rest.to_ascii_lowercase(),
            None => p.to_string(),
        }
    }

    /// dotnet fetches the service index anonymously before it pushes with an
    /// API key, as it does on nuget.org. The index only lists URLs.
    fn public_path(&self, p: &str) -> bool {
        p == "index.json" || p == "v3/index.json"
    }

    fn intercepts(&self) -> bool {
        true
    }

    async fn intercept(&self, req: &Request<'_>) -> anyhow::Result<Option<Response>> {
        let p = req.path.trim_start_matches('/');
        let repo_url = format!(
            "{}/repository/{}/",
            req.base_url.trim_end_matches('/'),
            req.repo_name
        );
        let read = matches!(req.method, "GET" | "HEAD");
        if read && self.public_path(p) {
            return Ok(Some(service_index(&repo_url, req.kind)));
        }
        if read {
            if let Some(rest) = p.strip_prefix(REGISTRATION_DIR) {
                return registration(req, &repo_url, rest).await.map(Some);
            }
        }
        if p == "v2/package" && req.method == "PUT" {
            return match req.repo.filter(|_| req.kind == "hosted") {
                Some(repo) => push(req, repo).await.map(Some),
                None => Ok(Some(Response::text(
                    405,
                    "this repository is read-only; push to a hosted NuGet repository",
                ))),
            };
        }
        if let Some(rest) = p.strip_prefix("v2/package/") {
            if req.method == "DELETE" {
                return match req.repo.filter(|_| req.kind == "hosted") {
                    Some(repo) => remove(repo, rest).await.map(Some),
                    None => Ok(Some(Response::text(405, "this repository is read-only"))),
                };
            }
        }
        if p.starts_with("v2/") || (p.starts_with("v3/") && !p.starts_with(FLAT_PREFIX)) {
            return Ok(Some(Response::text(404, "unsupported NuGet endpoint")));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RepoAccess, Resolver};
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    fn nuget() -> NuGet {
        let y = crate::BUILTIN_RULES
            .iter()
            .find(|y| y.contains("name: nuget"))
            .unwrap();
        NuGet::new(RuleSet::parse(y).unwrap())
    }

    #[test]
    fn path_mapping() {
        let f = nuget();
        assert_eq!(
            f.asset_path("v3/flatcontainer/Newtonsoft.Json/13.0.1/Newtonsoft.Json.13.0.1.nupkg"),
            "newtonsoft.json/13.0.1/newtonsoft.json.13.0.1.nupkg"
        );
        assert_eq!(f.asset_path("index.json"), "index.json");
        assert_eq!(f.asset_path("v2/package"), "v2/package");
        let c = f
            .parse_coordinates("foo.bar/1.0.0/foo.bar.1.0.0.nupkg")
            .unwrap();
        assert_eq!((c.name.as_str(), c.version.as_str()), ("foo.bar", "1.0.0"));
        assert!(f.parse_coordinates("foo.bar/index.json").is_none());
        assert!(f.rules().matches("foo/1.0.0/foo.1.0.0.nupkg").is_some());
        assert!(f.rules().matches("foo/index.json").unwrap().merge.is_some());
        assert!(f.rules().matches("index.json").is_none());
    }

    #[test]
    fn merges_versions() {
        let out = merge_versions(&[
            br#"{"versions":["1.0.0","1.1.0"]}"#.to_vec(),
            br#"{"versions":["1.1.0","1.0.0-beta","2.0.0"]}"#.to_vec(),
            b"junk".to_vec(),
        ])
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            r#"{"versions":["1.0.0-beta","1.0.0","1.1.0","2.0.0"]}"#
        );
        assert!(merge_versions(&[b"x".to_vec()]).is_err());
    }

    #[derive(Default)]
    struct Fake(Mutex<BTreeMap<String, Vec<u8>>>);

    #[async_trait]
    impl RepoAccess for Fake {
        async fn list(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
            let m = self.0.lock().unwrap();
            Ok(m.keys()
                .filter(|k| k.starts_with(prefix))
                .cloned()
                .collect())
        }
        async fn read(&self, path: &str) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(self.0.lock().unwrap().get(path).cloned())
        }
        async fn write(&self, path: &str, data: Vec<u8>) -> anyhow::Result<()> {
            self.0.lock().unwrap().insert(path.into(), data);
            Ok(())
        }
        async fn delete(&self, path: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().remove(path);
            Ok(())
        }
    }

    struct NoGet;
    #[async_trait]
    impl Resolver for NoGet {
        async fn get(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    fn multipart_body(pkg: &[u8]) -> Vec<u8> {
        let mut v = b"--XyZ\r\nContent-Disposition: form-data; name=\"package\"; filename=\"p.nupkg\"\r\n\r\n".to_vec();
        v.extend_from_slice(pkg);
        v.extend_from_slice(b"\r\n--XyZ--\r\n");
        v
    }

    async fn call(
        f: &NuGet,
        repo: &Fake,
        method: &str,
        path: &str,
        body: Option<&Path>,
        tmp: &Path,
    ) -> Option<Response> {
        let headers = [(
            "content-type".to_string(),
            "multipart/form-data; boundary=\"XyZ\"".to_string(),
        )];
        f.intercept(&Request {
            method,
            path,
            query: "",
            headers: &headers,
            body,
            base_url: "http://h:1/",
            repo_name: "nh",
            kind: "hosted",
            username: "u",
            tmp_dir: tmp,
            repo: Some(repo),
            get: &NoGet,
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn push_registration_delete() {
        let f = nuget();
        let repo = Fake::default();
        let dir = tempfile::tempdir().unwrap();
        let body = dir.path().join("body");
        let pkg = nuspec::tests::make_nupkg(&[
            ("Acme.Lib.nuspec", nuspec::tests::SPEC),
            ("lib/net8.0/a.dll", "MZ"),
        ]);
        std::fs::write(&body, multipart_body(&pkg)).unwrap();

        let r = call(&f, &repo, "PUT", "v2/package", Some(&body), dir.path())
            .await
            .unwrap();
        assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
        assert_eq!(
            repo.read("acme.lib/1.2.0/acme.lib.1.2.0.nupkg")
                .await
                .unwrap()
                .unwrap(),
            pkg
        );
        assert_eq!(
            repo.read("acme.lib/index.json").await.unwrap().unwrap(),
            br#"{"versions":["1.2.0"]}"#
        );
        let r = call(&f, &repo, "PUT", "v2/package", Some(&body), dir.path())
            .await
            .unwrap();
        assert_eq!(r.status, 409);

        let r = call(&f, &repo, "GET", "index.json", None, dir.path())
            .await
            .unwrap();
        let idx: Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(
            idx["resources"][0]["@id"],
            "http://h:1/repository/nh/v3/flatcontainer/"
        );
        assert_eq!(idx["resources"][4]["@type"], "PackagePublish/2.0.0");

        let r = call(
            &f,
            &repo,
            "GET",
            "v3/registration/ACME.LIB/index.json",
            None,
            dir.path(),
        )
        .await
        .unwrap();
        let reg: Value = serde_json::from_slice(&r.body).unwrap();
        let entry = &reg["items"][0]["items"][0]["catalogEntry"];
        assert_eq!(entry["id"], "Acme.Lib");
        assert_eq!(entry["tags"], json!(["a", "b"]));
        assert_eq!(
            entry["dependencyGroups"][0]["dependencies"][0]["id"],
            "Dep.A"
        );

        assert!(call(
            &f,
            &repo,
            "GET",
            "v3/flatcontainer/acme.lib/index.json",
            None,
            dir.path()
        )
        .await
        .is_none());
        assert_eq!(
            call(&f, &repo, "GET", "v3/search", None, dir.path())
                .await
                .unwrap()
                .status,
            404
        );

        let r = call(
            &f,
            &repo,
            "DELETE",
            "v2/package/Acme.Lib/1.2",
            None,
            dir.path(),
        )
        .await
        .unwrap();
        assert_eq!(r.status, 204);
        assert!(repo.list("acme.lib/").await.unwrap().is_empty());
        let r = call(
            &f,
            &repo,
            "DELETE",
            "v2/package/Acme.Lib/1.2",
            None,
            dir.path(),
        )
        .await
        .unwrap();
        assert_eq!(r.status, 404);
    }

    #[tokio::test]
    async fn push_rejects_bad_packages() {
        let f = nuget();
        let repo = Fake::default();
        let dir = tempfile::tempdir().unwrap();
        let body = dir.path().join("body");
        for (pkg, want) in [
            (b"not a zip".to_vec(), "not a valid .nupkg"),
            (
                nuspec::tests::make_nupkg(&[(
                    "x.nuspec",
                    "<package><metadata><id>../x</id><version>1.0</version></metadata></package>",
                )]),
                "invalid package id",
            ),
            (
                nuspec::tests::make_nupkg(&[(
                    "x.nuspec",
                    "<package><metadata><id>x</id><version>latest</version></metadata></package>",
                )]),
                "invalid package version",
            ),
            (Vec::new(), "no package"),
        ] {
            std::fs::write(&body, multipart_body(&pkg)).unwrap();
            let r = call(&f, &repo, "PUT", "v2/package", Some(&body), dir.path())
                .await
                .unwrap();
            assert_eq!(r.status, 400);
            assert!(String::from_utf8_lossy(&r.body).contains(want), "{want}");
        }
        assert!(repo.list("").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn on_changed_keeps_index() {
        let f = nuget();
        assert!(f.regenerated("a/index.json") && !f.regenerated("a/1.0.0/a.nuspec"));
        let repo = Fake::default();
        for p in [
            "a/1.0.0/a.1.0.0.nupkg",
            "a/1.0.0-rc.1/a.1.0.0-rc.1.nupkg",
            "a/2.0.0/a.nuspec",
        ] {
            repo.write(p, b"x".to_vec()).await.unwrap();
        }
        f.on_changed(&repo, "a/1.0.0/a.1.0.0.nupkg").await.unwrap();
        assert_eq!(
            repo.read("a/index.json").await.unwrap().unwrap(),
            br#"{"versions":["1.0.0-rc.1","1.0.0"]}"#
        );
        repo.delete("a/1.0.0/a.1.0.0.nupkg").await.unwrap();
        repo.delete("a/1.0.0-rc.1/a.1.0.0-rc.1.nupkg")
            .await
            .unwrap();
        f.on_changed(&repo, "a/1.0.0/a.1.0.0.nupkg").await.unwrap();
        assert!(repo.read("a/index.json").await.unwrap().is_none());
    }
}
