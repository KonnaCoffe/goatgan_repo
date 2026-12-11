"use strict";
/* 둘러보기 화면 (docs/architecture.md 5장). 바꾸는 동작은 없고 /api/browse, /api/search만 읽어요.
 * 주소는 상대 경로예요. 리버스 프록시가 하위 경로에 둬도 그대로 동작해요. */

const $ = (id) => document.getElementById(id);
let auth = null; // "Basic ..." — 메모리에만 둬요. 콘솔 세션 쿠키가 있으면 그것도 같이 가요.
let who = null;
let viaSession = false; // 콘솔 세션 쿠키로 들어왔으면 로그아웃은 콘솔에서 해요.
let whoRole = null; // admin이면 프로젝트 화면에 콘솔로 가는 링크를 보여요.

function el(tag, attrs, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v == null || v === false) continue;
    if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
    else if (k === "html") e.innerHTML = v;
    else e.setAttribute(k, v === true ? "" : v);
  }
  for (const k of kids.flat(Infinity)) {
    if (k == null || k === false) continue;
    e.append(k instanceof Node ? k : String(k));
  }
  return e;
}

async function api(path) {
  const headers = { "X-Requested-With": "goatgan" };
  if (auth) headers.Authorization = auth;
  let r;
  try {
    r = await fetch(path, { headers, credentials: "same-origin" });
  } catch {
    return { ok: false, status: 0, body: {} };
  }
  const body = await r.json().catch(() => ({}));
  return { ok: r.ok, status: r.status, body };
}

const repoUrl = (path) => new URL(".." + path, location.href).href;
/* 클라이언트 설정에 적는 주소. server.baseUrl을 정해 두었으면 그 주소, 아니면 지금 연 주소예요. */
let serverBase = null;
const clientUrl = (path) => serverBase ? serverBase + path : repoUrl(path);
const clientHost = () => serverBase ? new URL(serverBase).host : location.host;
const enc = encodeURIComponent;
const fmtTime = (s) => s ? new Date(s * 1000).toLocaleString(I18N.lang, { dateStyle: "medium", timeStyle: "short" }) : "";
function fmtSize(n) {
  if (n < 1024) return n + " B";
  const u = ["KiB", "MiB", "GiB", "TiB"];
  let i = -1;
  do { n /= 1024; i++; } while (n >= 1024 && i < u.length - 1);
  return n.toFixed(n < 10 ? 1 : 0) + " " + u[i];
}
const TYPES = { stable: "정식", snapshot: "스냅샷", alpha: "알파", beta: "베타", rc: "RC", pre: "시험판" };
const typeChip = (t) => el("span", { class: "chip " + (t === "stable" ? "stable" : "pre") }, TYPES[t] ? tr(TYPES[t]) : t);
const VIS = { public: "공개", hidden: "숨김", private: "비공개" };
const visText = (v) => VIS[v] ? tr(VIS[v]) : v;

function failure(r, what) {
  what = tr(what);
  if (r.status === 0) return tr("서버에 연결하지 못했어요.");
  if (r.status === 401) return tr("{what}을(를) 보려면 로그인해야 해요.", { what });
  if (r.status === 403) return r.body.error === "repository is disabled" ? tr("비활성 저장소예요.") : tr("{what}을(를) 볼 권한이 없어요.", { what });
  if (r.status === 404) return tr("{what}을(를) 찾지 못했어요.", { what });
  return tr("불러오지 못했어요: {error}", { error: r.body.error || r.status });
}

function show(...nodes) { $("main").replaceChildren(...nodes); }
const art = (name, ...text) => el("div", { class: "art" }, el("span", { class: "art-pic" }, el("img", { src: `/console/brand/${name}.webp`, alt: "" })), ...text);
function problem(msg, r) { show(r?.status === 404 ? art("not-found", el("p", { class: "err" }, msg)) : el("p", { class: "err" }, msg)); }

function copyButton(text) {
  return el("button", {
    type: "button", class: "btn copy",
    onclick: (e) => navigator.clipboard.writeText(text).then(() => { e.target.textContent = tr("복사했어요"); setTimeout(() => { e.target.textContent = tr("복사"); }, 1500); }),
  }, tr("복사"));
}
function snippets(list) {
  return list.map(([title, where, code]) => el("div", { class: "snip" },
    el("div", { class: "snip-h" }, el("span", {}, title, " ", el("span", { class: "muted" }, where && tr(where))), copyButton(code)),
    el("pre", {}, code)));
}

/* ---- 클라이언트 설정 ---- */

function dockerRef(r) {
  return r.dockerDomain ? r.dockerDomain : `${clientHost()}/${r.name}`;
}

function repoSnippets(r) {
  const url = clientUrl(r.path);
  switch (r.format) {
    case "maven2": return [
      ["Maven", "pom.xml", `<repositories>\n  <repository>\n    <id>${r.name}</id>\n    <url>${url}</url>\n  </repository>\n</repositories>`],
      ["Gradle", "settings.gradle.kts", `dependencyResolutionManagement {\n  repositories {\n    maven { url = uri("${url}") }\n  }\n}`],
    ];
    case "npm": return [["npm", ".npmrc", `registry=${url}`]];
    case "cargo": return [["Cargo", ".cargo/config.toml", `[registries.goatgan]\nindex = "sparse+${url}"`]];
    case "go": return [["Go", "터미널", `go env -w GOPROXY=${url.replace(/\/$/, "")}`]];
    case "helm": return [["Helm", "터미널", `helm repo add ${r.name} ${url}\nhelm repo update`]];
    case "mcp-registry": return [[tr("MCP 레지스트리"), tr("터미널"), `curl "${url}v0.1/servers?version=latest"`]];
    case "pypi": return [["pip", "pip.conf", `[global]\nindex-url = ${url}simple/`], ["uv", "pyproject.toml", `[[tool.uv.index]]\nname = "goatgan"\nurl = "${url}simple/"\ndefault = true`]];
    case "nuget": return [["NuGet", "터미널", `dotnet nuget add source ${url}${r.kind === "hosted" ? "v3/" : ""}index.json -n ${r.name}`]];
    case "docker": return [["Docker", "터미널", `docker login ${dockerRef(r).split("/")[0]}\ndocker pull ${dockerRef(r)}/${tr("이미지")}:${tr("태그")}`]];
    case "skill": {
      const mcpUrl = r.mcp?.mcpServers?.[r.name]?.url || `${url}mcp`;
      const out = r.mcp?.mcpServers ? [["MCP", ".mcp.json", JSON.stringify(r.mcp, null, 2)]] : [];
      const header = r.mcp?.mcpServers?.[r.name]?.headers ? ` --header "Authorization: Bearer ${tr("goatgan_토큰")}"` : "";
      return out.concat([["Claude Code", "터미널", `claude mcp add --transport http ${r.name} ${mcpUrl}${header}`]]);
    }
    default: return [["curl", "터미널", `curl -O ${url}${tr("경로/파일")}`]];
  }
}

function projectSnippets(r, p, v, files = []) {
  switch (r.format) {
    case "maven2": {
      const [g, a] = [p.scope, p.name];
      return [
        ["Maven", "pom.xml", `<dependency>\n  <groupId>${g}</groupId>\n  <artifactId>${a}</artifactId>\n  <version>${v}</version>\n</dependency>`],
        ["Gradle", "build.gradle.kts", `implementation("${g}:${a}:${v}")`],
      ];
    }
    case "npm": return [["npm", "터미널", `npm install ${p.key}@${v}`], ["package.json", "", `"${p.key}": "^${v}"`]];
    case "cargo": return [["Cargo", "터미널", `cargo add ${p.key}@${v} --registry goatgan`], ["Cargo.toml", "", `${p.key} = { version = "${v}", registry = "goatgan" }`]];
    case "nuget": return [["NuGet", "터미널", `dotnet add package ${p.name} --version ${v}`]];
    case "go": return [["Go", "터미널", `go get ${p.key}@${v}`]];
    case "helm": return [["Helm", "터미널", `helm install ${p.key} ${r.name}/${p.key} --version ${v}`]];
    case "pypi": return [["pip", "터미널", `pip install ${p.key}==${v}`], ["requirements.txt", "", `${p.key}==${v}`]];
    case "docker": return [["Docker", "터미널", `docker pull ${dockerRef(r)}/${p.key}:${v}`]];
    case "mcp-registry": return p.server ? mcpServerSnippets(p.server) : [];
    case "skill": {
      const pkg = files.map((f) => f.path).find((f) => /\.(zip|tar\.gz)$/.test(f)) || `${p.key}/${v}/${p.key}-${v}.zip`;
      return [["curl", "터미널", `curl -O ${clientUrl(r.path)}${pkg}`]];
    }
    default: return [];
  }
}

/* MCP 카탈로그의 server.json을 클라이언트 연결 설정으로 바꿔요. 원격 주소가 있으면 그것을, 없으면 stdio 패키지를
 * 실행하는 명령을 써요. 환경 변수와 헤더 값은 자리표시자예요. */
function mcpServerSnippets(s) {
  const id = s.name.split("/").pop();
  const hold = (n) => `<${n}>`;
  const remote = (s.remotes || []).find((x) => x.url);
  if (remote) {
    const type = remote.type === "sse" ? "sse" : "http";
    const headers = Object.fromEntries((remote.headers || []).map((h) => [h.name, h.value || hold(h.name)]));
    const conf = { mcpServers: { [id]: { type, url: remote.url, ...(Object.keys(headers).length ? { headers } : {}) } } };
    return [
      ["MCP", ".mcp.json", JSON.stringify(conf, null, 2)],
      ["Claude Code", tr("터미널"), `claude mcp add --transport ${type} ${id} ${remote.url}${Object.entries(headers).map(([k, v]) => ` --header "${k}: ${v}"`).join("")}`],
    ];
  }
  const pkg = (s.packages || []).find((x) => x.transport?.type === "stdio");
  if (!pkg) return [];
  const ver = pkg.version ? pkg.version : "";
  const env = Object.fromEntries((pkg.environmentVariables || []).map((e) => [e.name, e.value || e.default || hold(e.name)]));
  const run = {
    npm: ["npx", ["-y", ver ? `${pkg.identifier}@${ver}` : pkg.identifier]],
    pypi: ["uvx", [ver ? `${pkg.identifier}==${ver}` : pkg.identifier]],
    oci: ["docker", ["run", "-i", "--rm", ...Object.keys(env).flatMap((k) => ["-e", k]), ver && !pkg.identifier.includes(":") ? `${pkg.identifier}:${ver}` : pkg.identifier]],
    nuget: ["dnx", [ver ? `${pkg.identifier}@${ver}` : pkg.identifier, "--yes"]],
  }[pkg.registryType] || [pkg.runtimeHint || pkg.identifier, pkg.runtimeHint ? [pkg.identifier] : []];
  const [command, args] = run;
  const conf = { mcpServers: { [id]: { command, args, ...(Object.keys(env).length ? { env } : {}) } } };
  return [
    ["MCP", ".mcp.json", JSON.stringify(conf, null, 2)],
    ["Claude Code", tr("터미널"), `claude mcp add ${id}${Object.entries(env).map(([k, v]) => ` -e ${k}=${v}`).join("")} -- ${[command, ...args].join(" ")}`],
  ];
}

/* ---- 화면 ---- */

/* 첫 화면. 로그인하지 않은 사람에게는 공개 저장소의 안내판이에요. 저장소를 형식별로 묶고, 각 줄에 빌드에
 * 붙일 주소와 복사 단추를 둬요. 프로젝트를 찾는 검색 칸이 맨 위에 있어요. */
const FORMATS = {
  maven2: ["Maven", "pom.xml이나 Gradle 설정의 저장소 주소로 써요."],
  npm: ["npm", ".npmrc의 registry로 써요."],
  nuget: ["NuGet", "dotnet nuget add source로 더해요."],
  docker: ["Docker", "docker pull 이미지 이름 앞에 붙여요."],
  cargo: ["Cargo", ".cargo/config.toml의 레지스트리로 써요."],
  go: ["Go", "끝의 /를 빼고 GOPROXY로 써요."],
  helm: ["Helm", "helm repo add로 더해요."],
  "mcp-registry": ["MCP", "MCP 레지스트리 API(v0.1/servers)로 승인한 MCP 서버 목록을 읽어요."],
  pypi: ["PyPI", "저장소 주소 뒤에 simple/을 붙여 pip의 index-url로 써요."],
  skill: ["Skill", "저장소 주소 뒤에 mcp를 붙여 MCP 서버로 연결해요."],
  raw: ["Raw", "curl이나 브라우저로 파일을 바로 받아요."],
};
const KINDS = { hosted: "올린 파일", proxy: "원격 캐시", group: "묶음" };
const FORMAT_ORDER = Object.keys(FORMATS);
function address(x) {
  return x.format === "docker" ? `${clientHost()}/${x.name}` : clientUrl(`/repository/${x.name}/`);
}

async function repoList() {
  const r = await api("../api/browse/repos");
  if (!r.ok) return problem(failure(r, "저장소 목록"), r);
  const repos = r.body.repos;
  serverBase = r.body.baseUrl || null;
  const projects = repos.reduce((a, x) => a + (x.kind === "group" ? 0 : x.projects), 0);
  const search = el("input", { type: "search", class: "hero-q", placeholder: tr("프로젝트 이름이나 설명으로 찾기"), "aria-label": tr("프로젝트 찾기"), spellcheck: "false", autocomplete: "off" });
  const hero = el("section", { class: "hero" },
    el("h1", {}, tr("필요한 패키지를 찾고, 저장소 주소를 빌드에 붙여요.")),
    el("p", { class: "hero-sub" }, who
      ? tr("{who} 계정으로 볼 수 있는 저장소예요.", { who })
      : tr("로그인 없이 볼 수 있는 공개 저장소예요. 권한이 있는 저장소는 로그인하면 함께 보여요.")),
    el("form", { class: "hero-search", role: "search", onsubmit: (e) => { e.preventDefault(); location.hash = `#/search?q=${enc(search.value.trim())}`; } },
      search, el("button", { type: "submit", class: "btn primary" }, tr("찾기"))),
    repos.length ? el("p", { class: "hero-count" }, tr("저장소 {n}개", { n: repos.length }), ", ", tr("프로젝트 {count}개", { n: projects, count: projects.toLocaleString(I18N.lang) })) : null);
  if (!repos.length) {
    return show(hero, el("div", { class: "sheet" }, art("empty",
      el("p", { class: "empty" }, who ? tr("볼 수 있는 저장소가 없어요.") : tr("아직 공개한 저장소가 없어요. 계정이 있으면 로그인해서 권한이 있는 저장소를 봐요.")),
      who ? null : el("button", { type: "button", class: "btn primary", onclick: () => $("signInBtn").click() }, tr("로그인")))));
  }
  const groups = new Map();
  for (const x of repos) (groups.get(x.format) || groups.set(x.format, []).get(x.format)).push(x);
  const order = [...groups.keys()].sort((a, b) => (FORMAT_ORDER.indexOf(a) + 1 || 99) - (FORMAT_ORDER.indexOf(b) + 1 || 99) || a.localeCompare(b));
  const dir = el("div", { class: "sheet" }, order.map((f) => {
    const [label, how] = FORMATS[f] || [f, ""];
    return el("section", { class: "fmt" },
      el("header", {}, el("h2", {}, label), how ? el("span", { class: "muted small" }, tr(how)) : null),
      el("ul", { class: "repos" }, groups.get(f).sort((a, b) => a.name.localeCompare(b.name)).map((x) => {
        const url = address(x);
        return el("li", {},
          el("a", { class: "rname", href: `#/r/${enc(x.name)}` }, el("span", { class: `kmark k-${x.kind}`, title: tr(KINDS[x.kind] || x.kind) }, x.kind[0].toUpperCase()), el("span", {}, x.name)),
          el("span", { class: "rmeta small muted" }, tr(KINDS[x.kind] || x.kind), x.visibility !== "public" ? [", ", visText(x.visibility)] : null),
          el("code", { class: "addr", title: url }, url),
          copyButton(url),
          el("span", { class: "rproj small muted" }, x.kind === "group" ? "" : tr("프로젝트 {count}개", { n: x.projects, count: x.projects.toLocaleString(I18N.lang) })));
      })));
  }));
  show(hero, dir);
}

function repoHead(r, tab) {
  const base = `#/r/${enc(r.name)}`;
  return [
    el("div", { class: "crumbs" }, el("a", { href: "#/" }, tr("저장소")), " / "),
    el("div", { class: "head" }, el("h1", {}, r.name),
      el("span", { class: "chip" }, r.format), el("span", { class: "chip" }, r.kind),
      el("span", { class: "chip" }, visText(r.visibility))),
    el("nav", { class: "tabs" },
      el("a", { href: base, class: tab === "projects" ? "on" : null }, tr("프로젝트")),
      r.kind === "group" ? null : el("a", { href: `${base}/files/`, class: tab === "files" ? "on" : null }, tr("파일"))),
  ];
}

async function loadRepo(name) {
  const r = await api(`../api/browse/repos/${enc(name)}`);
  if (!r.ok) { problem(failure(r, "저장소 정보"), r); return null; }
  serverBase = r.body.baseUrl || null;
  /* skill 저장소의 MCP 연결 설정은 서버가 만든 mcp.json을 그대로 보여 줘요. */
  if (r.body.format === "skill") {
    const m = await api(`../repository/${enc(name)}/mcp.json`);
    if (m.ok) r.body.mcp = m.body;
  }
  return r.body;
}

async function repoPage(name, params) {
  const r = await loadRepo(name);
  if (!r) return;
  const q = params.get("q") || "", offset = Number(params.get("o") || 0), limit = 50;
  const side = el("div", {},
    el("div", { class: "panel" }, el("h2", {}, tr("클라이언트 설정")), snippets(repoSnippets(r))),
    r.members && r.members.length ? el("div", { class: "panel" }, el("h2", {}, tr("멤버")), el("p", { class: "small muted" }, tr("적힌 순서대로 찾아요.")),
      el("ol", {}, r.members.map((m) => el("li", {}, el("a", { href: `#/r/${enc(m)}` }, m))))) : null);
  const body = el("div", {});
  if (r.pageHtml) body.append(el("div", { class: "panel md", html: r.pageHtml }));
  if (r.kind === "group") {
    body.append(el("div", { class: "panel" }, el("p", { class: "muted flush" }, tr("group은 자기 프로젝트가 없어요. 멤버 저장소나 검색에서 찾아요."))));
  } else {
    const list = await api(`../api/browse/repos/${enc(name)}/projects?q=${enc(q)}&limit=${limit}&offset=${offset}`);
    const input = el("input", { type: "search", value: q, placeholder: tr("이름이나 설명으로 거르기"), "aria-label": tr("프로젝트 거르기") });
    const go = (o) => { location.hash = `#/r/${enc(name)}?q=${enc(input.value.trim())}${o ? "&o=" + o : ""}`; };
    input.addEventListener("keydown", (e) => { if (e.key === "Enter") go(0); });
    const panel = el("div", { class: "panel" }, el("div", { class: "list-tools" }, input));
    if (!list.ok) panel.append(el("p", { class: "err" }, failure(list, "프로젝트 목록")));
    else {
      const ps = list.body.projects;
      panel.append(ps.length ? el("table", {},
        el("thead", {}, el("tr", {}, el("th", {}, tr("프로젝트")), el("th", {}, tr("최신")), el("th", { class: "num" }, tr("버전")), el("th", {}, tr("바뀐 때")))),
        el("tbody", {}, ps.map((p) => el("tr", {},
          el("td", {}, el("a", { href: `#/r/${enc(name)}/p/${enc(p.key)}` }, p.key), p.description ? el("div", { class: "small muted" }, p.description) : null),
          el("td", {}, p.latest ? el("span", { class: "mono" }, p.latest) : null, p.latestPreRelease ? el("div", { class: "small muted mono" }, p.latestPreRelease) : null),
          el("td", { class: "num" }, p.versions),
          el("td", { class: "small muted" }, fmtTime(p.updatedAt))))))
        : q || r.format === "raw"
          ? el("p", { class: "empty" }, tr(q ? "맞는 프로젝트가 없어요." : "raw 저장소는 프로젝트를 나누지 않아요. 파일 탭에서 봐요."))
          : art("empty", el("p", { class: "empty" }, tr("아직 프로젝트가 없어요."))));
      const total = list.body.total;
      if (total > limit) panel.append(el("div", { class: "pager" },
        el("span", { class: "muted" }, `${offset + 1}–${Math.min(offset + limit, total)} / ${total}`),
        el("button", { class: "btn", disabled: offset === 0, onclick: () => go(Math.max(0, offset - limit)) }, tr("이전")),
        el("button", { class: "btn", disabled: offset + limit >= total, onclick: () => go(offset + limit) }, tr("다음"))));
    }
    body.append(panel);
  }
  show(...repoHead(r, "projects"), el("div", { class: "grid" }, body, side));
}

async function filesPage(name, path) {
  const r = await loadRepo(name);
  if (!r) return;
  const t = await api(`../api/browse/repos/${enc(name)}/tree?path=${enc(path)}`);
  const parts = path.split("/").filter(Boolean);
  const crumbs = el("div", { class: "crumbs mono" }, el("a", { href: `#/r/${enc(name)}/files/` }, name), parts.map((p, i) =>
    [" / ", el("a", { href: `#/r/${enc(name)}/files/${parts.slice(0, i + 1).map(enc).join("/")}/` }, p)]));
  const panel = el("div", { class: "panel" }, crumbs);
  if (!t.ok) panel.append(el("p", { class: "err" }, failure(t, "폴더 내용")));
  else if (!t.body.entries.length) panel.append(el("p", { class: "empty" }, tr("파일이 없어요.")));
  else {
    panel.append(el("table", {},
      el("thead", {}, el("tr", {}, el("th", {}, tr("이름")), el("th", { class: "num" }, tr("크기")), el("th", {}, tr("저장한 때")))),
      el("tbody", {}, t.body.entries.map((e) => {
        const dir = e.name.endsWith("/");
        const full = path + e.name;
        return el("tr", {},
          el("td", { class: "mono" }, dir
            ? el("a", { href: `#/r/${enc(name)}/files/${full.split("/").filter(Boolean).map(enc).join("/")}/` }, e.name)
            : el("a", { href: repoUrl(r.path) + full.split("/").map(enc).join("/") }, e.name),
            dir ? el("span", { class: "muted small" }, "  " + tr("파일 {n}개", { n: e.files })) : null),
          el("td", { class: "num" }, fmtSize(e.size)),
          el("td", { class: "small muted" }, fmtTime(e.storedAt)));
      }))));
    if (t.body.truncated) panel.append(el("p", { class: "hint" }, tr("처음 1000개만 보여요.")));
  }
  show(...repoHead(r, "files"), panel);
}

/* 검증 파일(.sha1, .asc 등)은 본 파일 줄에 접고, 스냅샷 파일은 빌드별로 묶어 새 빌드부터 보여요. */
const SIDECAR = /\.(sha1|md5|sha256|sha512|asc)$/;
function fileTable(r, files) {
  const paths = new Set(files.map((f) => f.path));
  const extras = new Map();
  const main = [];
  for (const f of files) {
    const base = f.path.replace(SIDECAR, "");
    if (base !== f.path && paths.has(base)) (extras.get(base) || extras.set(base, []).get(base)).push(f);
    else main.push(f);
  }
  const href = (f) => repoUrl(r.path) + f.path.split("/").map(enc).join("/");
  const row = (f) => el("tr", {},
    el("td", { class: "mono" }, el("a", { href: href(f) }, f.path),
      (extras.get(f.path) || []).map((x) => [" ", el("a", { class: "small muted", href: href(x) }, x.path.slice(f.path.length + 1))])),
    el("td", { class: "num" }, fmtSize(f.size)));
  const builds = [...new Set(main.map((f) => f.build).filter(Boolean))].sort().reverse();
  const plain = main.filter((f) => !f.build);
  return el("table", {}, el("tbody", {},
    builds.map((b, i) => [
      el("tr", {}, el("td", { colspan: 2 }, el("b", { class: "mono" }, tr("빌드 {build}", { build: b })),
        i === 0 ? [" ", el("span", { class: "small muted" }, tr("받을 때 쓰는 빌드"))] : null)),
      main.filter((f) => f.build === b).map(row)]),
    plain.map(row)));
}
/* 파일이 모두 든 가장 깊은 폴더. */
function commonFolder(files) {
  const dirs = files.map((f) => f.path.split("/").slice(0, -1));
  if (!dirs.length) return "";
  let common = dirs[0];
  for (const d of dirs) { let i = 0; while (i < common.length && common[i] === d[i]) i++; common = common.slice(0, i); }
  return common.join("/");
}

async function projectPage(name, key, params) {
  const r = await loadRepo(name);
  if (!r) return;
  const pr = await api(`../api/browse/repos/${enc(name)}/project?key=${enc(key)}`);
  if (!pr.ok) return problem(failure(pr, "프로젝트 정보"), pr);
  const p = pr.body;
  const v = params.get("v") || p.latest || (p.versionList[0] && p.versionList[0].version);
  const base = `#/r/${enc(name)}/p/${enc(p.key)}`;
  const files = v ? await api(`../api/browse/repos/${enc(name)}/project/files?key=${enc(p.key)}&version=${enc(v)}`) : null;
  /* MCP 카탈로그는 그 버전의 server.json으로 연결 설정을 만들어요. */
  if (r.format === "mcp-registry" && v) {
    const s = await api(`../repository/${enc(name)}/v0.1/servers/${enc(p.key)}/versions/${enc(v)}`);
    if (s.ok) p.server = s.body.server;
  }
  const meta = el("dl", { class: "meta" },
    p.scope ? [el("dt", {}, r.format === "maven2" ? "groupId" : tr("범위")), el("dd", { class: "mono" }, p.scope)] : null,
    el("dt", {}, tr("최신")), el("dd", { class: "mono" }, p.latest || "-"),
    p.latestPreRelease ? [el("dt", {}, tr("시험판")), el("dd", { class: "mono" }, p.latestPreRelease)] : null,
    p.license ? [el("dt", {}, tr("라이선스")), el("dd", {}, p.license)] : null,
    p.homepage && /^https?:/i.test(p.homepage) ? [el("dt", {}, tr("홈페이지")), el("dd", {}, el("a", { href: p.homepage, rel: "noopener noreferrer", target: "_blank" }, p.homepage))] : null,
    el("dt", {}, tr("버전")), el("dd", {}, tr("{n}개", { n: p.versions })));
  const badge = new URL(`../badge/${enc(r.name)}/${p.key.split("/").map(enc).join("/")}`, location.href).href;
  const versions = el("div", { class: "panel" }, el("h2", {}, tr("버전")), el("table", {},
    el("thead", {}, el("tr", {}, el("th", {}, tr("버전")), el("th", {}, tr("종류")), el("th", { class: "num" }, tr("파일")), el("th", { class: "num" }, tr("크기")), el("th", {}, tr("올린 때")))),
    el("tbody", {}, p.versionList.map((x) => el("tr", { class: x.version === v ? "sel" : null },
      el("td", { class: "mono" }, el("a", { href: `${base}?v=${enc(x.version)}` }, x.version)),
      el("td", {}, typeChip(x.type)),
      el("td", { class: "num" }, x.files), el("td", { class: "num" }, fmtSize(x.size)),
      el("td", { class: "small muted" }, fmtTime(x.createdAt)))))));
  const filePanel = el("div", { class: "panel" }, el("h2", {}, v ? tr("{version}의 파일", { version: v }) : tr("파일")));
  if (files && files.ok) {
    filePanel.append(fileTable(r, files.body.files));
    const folder = commonFolder(files.body.files);
    if (whoRole === "admin" && folder) filePanel.append(el("p", { class: "hint" },
      el("a", { href: new URL(`../console/#/repos/${enc(r.name)}/files/${folder.split("/").map(enc).join("/")}`, location.href).href }, tr("콘솔에서 파일 보기"))));
  } else if (files) filePanel.append(el("p", { class: "err" }, failure(files, "파일 목록")));
  const side = el("div", {},
    el("div", { class: "panel" }, el("h2", {}, tr("정보")), meta),
    v ? el("div", { class: "panel" }, el("h2", {}, tr("{version} 쓰기", { version: v })), snippets(projectSnippets(r, p, v, files && files.ok ? files.body.files : []))) : null,
    el("div", { class: "panel" }, el("h2", {}, tr("배지")),
      r.visibility === "private"
        ? el("p", { class: "hint" }, tr("비공개 저장소의 배지는 인증한 요청에만 보여요. README 같은 곳의 이미지로는 보이지 않아요."))
        : [el("img", { src: badge, alt: tr("{name} 최신 버전 배지", { name: p.name }) }), snippets([["Markdown", "README.md", `![${p.name}](${badge})`]])]));
  show(
    el("div", { class: "crumbs" }, el("a", { href: "#/" }, tr("저장소")), " / ", el("a", { href: `#/r/${enc(name)}` }, name), " / "),
    el("div", { class: "head" }, el("h1", { class: "mono" }, p.key), p.description ? el("p", { class: "desc full" }, p.description) : null),
    el("div", { class: "grid" }, el("div", {}, versions, filePanel), side));
}

const OPS = /==|!=|~=|!~|>|</;

async function searchPage(params) {
  const q = params.get("q") || "", offset = Number(params.get("o") || 0), limit = 50;
  $("searchInput").value = q;
  const mode = OPS.test(q) ? "query" : "text";
  const r = await api(`../api/search?${mode}=${enc(q)}&limit=${limit}&offset=${offset}`);
  const fields = el("details", { class: "small" }, el("summary", {}, tr("검색 언어")),
    el("p", {}, tr("필드 연산자 값을 and, or, not, 괄호로 묶어요. 연산자: == != ~=(글롭 * ?) !~, 날짜에는 > >= < <=.")),
    el("p", {}, el("code", {}, "group == com.acme and version ~= 1.* and type != snapshot"), " ", el("code", {}, "created >= 2026-01-01"), " ", el("code", {}, "file ~= *.jar")));
  const head = el("div", { class: "head" }, el("h1", {}, tr("검색")), el("span", { class: "muted" }, q ? `"${q}"` : tr("모든 버전")));
  if (r.status === 400 && r.body.start != null) {
    const chars = [...q];
    return show(head, el("div", { class: "panel qerr" }, el("p", { class: "err" }, tr("검색어를 읽지 못했어요: {error}", { error: r.body.error })),
      el("pre", {}, chars.slice(0, r.body.start).join(""), el("mark", {}, chars.slice(r.body.start, Math.max(r.body.end, r.body.start + 1)).join("") || " "), chars.slice(r.body.end).join("")), fields));
  }
  if (!r.ok) return show(head, el("p", { class: "err" }, failure(r, "검색 결과")));
  const hits = r.body.results, total = r.body.total;
  const go = (o) => { location.hash = `#/search?q=${enc(q)}${o ? "&o=" + o : ""}`; };
  show(head, el("div", { class: "panel" }, fields, hits.length ? el("table", {},
    el("thead", {}, el("tr", {}, el("th", {}, tr("프로젝트")), el("th", {}, tr("버전")), el("th", {}, tr("저장소")), el("th", {}, tr("바뀐 때")))),
    el("tbody", {}, hits.map((h) => el("tr", {},
      el("td", {}, el("a", { href: `#/r/${enc(h.repo)}/p/${enc(h.key)}` }, h.key), h.description ? el("div", { class: "small muted" }, h.description) : null),
      el("td", { class: "mono" }, el("a", { href: `#/r/${enc(h.repo)}/p/${enc(h.key)}?v=${enc(h.version)}` }, h.version), " ", typeChip(h.type)),
      el("td", {}, h.repo, el("div", { class: "small muted" }, h.format)),
      el("td", { class: "small muted" }, fmtTime(h.updatedAt))))))
    : el("p", { class: "empty" }, tr("찾은 버전이 없어요.")),
    total > limit ? el("div", { class: "pager" },
      el("span", { class: "muted" }, `${offset + 1}–${Math.min(offset + limit, total)} / ${total}`),
      el("button", { class: "btn", disabled: offset === 0, onclick: () => go(Math.max(0, offset - limit)) }, tr("이전")),
      el("button", { class: "btn", disabled: offset + limit >= total, onclick: () => go(offset + limit) }, tr("다음"))) : null));
}

/* ---- 주소 ----
 * #/                         저장소 목록
 * #/r/<저장소>?q=&o=          저장소 (프로젝트 목록)
 * #/r/<저장소>/files/<폴더>/  파일
 * #/r/<저장소>/p/<키>?v=      프로젝트
 * #/search?q=&o=             검색 */
async function route() {
  const raw = location.hash.replace(/^#/, "") || "/";
  const [path, query] = raw.split("?");
  const params = new URLSearchParams(query || "");
  const seg = path.split("/").slice(1);
  if (seg[0] !== "search") $("searchInput").value = "";
  document.body.classList.toggle("home", !seg[0]);
  try {
    if (seg[0] === "r" && seg[1]) {
      const name = decodeURIComponent(seg[1]);
      if (seg[2] === "files") return await filesPage(name, seg.slice(3).filter(Boolean).map(decodeURIComponent).map((s) => s + "/").join(""));
      if (seg[2] === "p" && seg[3]) return await projectPage(name, decodeURIComponent(seg.slice(3).join("/")), params);
      return await repoPage(name, params);
    }
    if (seg[0] === "search") return await searchPage(params);
    if (seg[0]) return problem(tr("페이지를 찾지 못했어요."), { status: 404 });
    return await repoList();
  } catch (e) {
    problem(tr("화면을 그리지 못했어요: {error}", { error: e.message }));
  }
}

/* ---- 로그인 ---- */

function renderWho() {
  $("whoName").hidden = !who;
  $("whoName").textContent = who || "";
  $("signInBtn").hidden = !!who;
  $("signOutBtn").hidden = !who || viaSession;
}

async function signIn(e) {
  e.preventDefault();
  const user = $("siUser").value.trim(), pass = $("siPass").value;
  const tried = "Basic " + btoa(String.fromCharCode(...new TextEncoder().encode(user + ":" + pass)));
  const before = auth;
  auth = tried;
  const r = await api("../api/account");
  if (!r.ok) {
    auth = before;
    $("siMsg").textContent = tr(r.status === 429 ? "실패가 많아요. 잠시 뒤에 다시 하세요." : r.status === 0 ? "서버에 연결하지 못했어요." : "사용자 이름이나 비밀번호가 맞지 않아요.");
    return;
  }
  who = r.body.username;
  whoRole = r.body.role;
  viaSession = false;
  $("siPass").value = "";
  $("signInDlg").close();
  renderWho();
  route();
}

async function init() {
  await I18N.ready;
  $("langSlot").replaceWith(I18N.switcher());
  const theme = Theme.switcher("lang");
  $("themeSlot").replaceWith(theme);
  I18N.apply(theme.parentNode);
  I18N.onChange(() => { renderWho(); route(); });
  $("signInBtn").addEventListener("click", () => { $("siMsg").textContent = ""; $("signInDlg").showModal(); $("siUser").focus(); });
  $("siCancel").addEventListener("click", () => $("signInDlg").close());
  $("signInForm").addEventListener("submit", signIn);
  $("signOutBtn").addEventListener("click", () => { auth = null; who = null; whoRole = null; renderWho(); route(); });
  $("searchForm").addEventListener("submit", (e) => {
    e.preventDefault();
    location.hash = `#/search?q=${enc($("searchInput").value.trim())}`;
  });
  window.addEventListener("hashchange", route);
  // 콘솔에 로그인해 둔 관리자는 그 세션으로 봐요.
  const me = await api("../api/account");
  if (me.ok) { who = me.body.username; whoRole = me.body.role; viaSession = true; }
  renderWho();
  route();
}

init();
