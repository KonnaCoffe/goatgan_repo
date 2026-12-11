/* Goatgan Repo 관리 콘솔. 빌드 도구 없이 쓰는 바닐라 JS예요.
 * 화면은 docs/control-ui/prototype.html(A안)을 옮겼고, 프로토콜은 docs/control-ui.md 4장이에요.
 * 로그인은 세션 쿠키(HttpOnly)로 하고, 파일 본문은 WebSocket이 아니라 HTTP로 올려요. */
"use strict";
const rnd = (a, b) => a + Math.random() * (b - a);
const nowSec = () => Math.floor(Date.now() / 1000);
const DAY = 86400;

/* =======================================================================
 * 2. 클라이언트 상태와 연결
 * ======================================================================= */
const OUT = {
  hit: { label: "캐시", c: "var(--hit)" }, fetch: { label: "원격", c: "var(--fetch)" }, stale: { label: "오래된 캐시", c: "var(--stale)" },
  miss: { label: "없음", c: "var(--miss)" }, upload: { label: "업로드", c: "var(--upload)" }, error: { label: "오류", c: "var(--error)" },
};
const ORDER = ["hit", "fetch", "stale", "miss", "upload", "error"];
const ROLE = {
  admin: "모든 저장소를 관리해요",
  system_manager: "저장소와 서버 설정을 REST로 관리하고, 모든 저장소에 쓸 수 있어요",
  user_manager: "사용자와 토큰을 REST로 관리하고, 따로 정하지 않은 저장소를 읽을 수 있어요",
  deployer: "따로 정하지 않은 저장소에 쓸 수 있어요",
  reader: "따로 정하지 않은 저장소를 읽을 수 있어요",
};
const ROLES = Object.keys(ROLE);
/* 저장소별 권한과 상관없이 모든 저장소를 쓰는 역할 */
const everyRepo = (role) => role === "admin" || role === "system_manager";
const TOPICS = ["service", "network", "repos", "requests", "jobs", "users", "tokens", "audit"];
const wsUrl = () => `${location.protocol === "https:" ? "wss:" : "ws:"}//${location.host}/api/console/ws`;

const S = {
  ws: null, conn: "connecting", attempt: 0, retryAt: 0, closeCode: 0,
  hello: null, service: null, network: null,
  repos: new Map(), users: new Map(), tokens: new Map(), jobs: new Map(), audit: [], auditReady: false, auditPast: null, log: [],
  seq: {}, cmdSeq: 0, pending: new Map(),
  route: { page: "overview" },
  draft: {}, ui: {}, listing: new Map(), fresh: null,
  livePaused: false, liveMissed: 0, liveFilter: "all", repoFilter: "all", auditFilter: "all", foldedFormats: loadFolded(),
  me: null, signedIn: false, ended: null,
};

const $ = (id) => document.getElementById(id);
function el(tag, attrs = {}, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v == null || v === false) continue;
    if (k === "class") e.className = v;
    else if (k === "style") e.style.cssText = v;
    else if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
    else if (k === "value") e.value = v;
    else if (k === "checked") e.checked = !!v;
    else e.setAttribute(k, v === true ? "" : v);
  }
  for (const k of kids.flat(Infinity)) if (k != null && k !== false) e.append(k.nodeType ? k : String(k));
  return e;
}
const icon = (name, style) => { const s = document.createElementNS("http://www.w3.org/2000/svg", "svg"); s.setAttribute("class", "i"); if (style) s.setAttribute("style", style); const u = document.createElementNS("http://www.w3.org/2000/svg", "use"); u.setAttribute("href", "#i-" + name); s.append(u); return s; };
const fmtN = (n) => Number(n).toLocaleString(I18N.lang);
const fmtBytes = (b) => { const u = ["B", "KB", "MB", "GB", "TB"]; let i = 0; while (b >= 1024 && i < 4) { b /= 1024; i++; } return `${b.toFixed(b < 10 && i ? 1 : 0)} ${u[i]}`; };
const pad = (n) => String(n).padStart(2, "0");
const fmtClock = (ms) => { const d = new Date(ms); return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`; };
const fmtDate = (sec) => new Date(sec * 1000).toLocaleDateString(I18N.lang, { year: "numeric", month: "short", day: "numeric" });
/* 연도 없는 날짜예요. */
const fmtDay = (sec) => new Date(sec * 1000).toLocaleDateString(I18N.lang, { month: "short", day: "numeric" });
/* 개수를 넣는 문구의 값이에요. n은 복수형을 고르는 데 쓰고, 화면에는 자릿수를 끊은 count가 나와요. */
const cnt = (n) => ({ n: Number(n) || 0, count: fmtN(Number(n) || 0) });
/* 같은 한국어가 영어에서 둘로 갈릴 때 "사용자|한 명"처럼 | 뒤에 쓰임을 적은 키를 써요. 번역이 없으면(한국어) | 앞만 보여요. */
const trx = (key) => { const t = tr(key); const i = key.indexOf("|"); return i >= 0 && t === key ? key.slice(0, i) : t; };
function fmtAgo(sec) {
  const d = nowSec() - sec;
  if (d < 0) { const f = -d; return f < DAY ? tr("{n}시간 뒤", { n: Math.ceil(f / 3600) }) : tr("{n}일 뒤", { n: Math.ceil(f / DAY) }); }
  if (d < 60) return tr("{n}초 전", { n: Math.max(1, d) });
  if (d < 3600) return tr("{n}분 전", { n: Math.floor(d / 60) });
  if (d < DAY) return tr("{n}시간 전", { n: Math.floor(d / 3600) });
  if (d < 2 * DAY) return tr("어제");
  if (d < 30 * DAY) return tr("{n}일 전", { n: Math.floor(d / DAY) });
  return fmtDay(sec);
}
/* 서버가 켜진 지 얼마나 됐는지예요. */
function fmtUptime(sec) {
  const d = Math.max(0, nowSec() - sec);
  if (d < 60) return tr("{n}초째", { n: Math.max(1, d) });
  if (d < 3600) return tr("{n}분째", { n: Math.floor(d / 60) });
  if (d < DAY) return tr("{n}시간째", { n: Math.floor(d / 3600) });
  return tr("{n}일째", { n: Math.floor(d / DAY) });
}
/* 클라이언트 설정에 적는 주소. server.baseUrl을 정해 두었으면 그 주소, 아니면 지금 연 주소예요. */
const baseUrl = () => { const ep = S.service?.endpoint; return ep && !ep.baseUrlGuessed ? ep.baseUrl : location.origin; };

/* =======================================================================
 * 연결. 다시 연결은 1초에서 2배씩, 최대 30초, ±20% 지터(문서 4.5).
 * ======================================================================= */
function connect() {
  clearTimeout(S.retryTimer);
  if (!S.signedIn) return;
  S.conn = "connecting"; renderChrome();
  let opened = false;
  const ws = new WebSocket(wsUrl(), "goatgan.console.v1");
  S.ws = ws;
  ws.onopen = () => {
    opened = true;
    S.attempt = 0; S.conn = "open"; S.closeCode = 0;
    S.seq = {};
    ws.send(JSON.stringify({ type: "subscribe", topics: TOPICS }));
    for (const p of S.pending.values()) ws.send(JSON.stringify(p.msg));
    renderChrome();
  };
  ws.onmessage = (e) => onMessage(JSON.parse(e.data));
  ws.onclose = async (e) => {
    if (S.ws !== ws) return;
    S.closeCode = e.code;
    S.ws = null;
    if (e.code === 4401) return signedOut(S.ended || "expired");
    if (e.code === 4403) return signedOut("forbidden");
    if (e.code === 4409) { S.conn = "closed"; renderChrome(); return; }
    // 업그레이드가 401·403으로 거절되면 브라우저는 1006만 알려 줘요. 로그인이 살아 있는지 따로 물어봐요.
    if (!opened) {
      const who = await whoAmI();
      if (who.status === 401) return signedOut("expired");
      if (who.status === 403) return signedOut("forbidden");
    }
    const wait = Math.round(Math.min(30000, 1000 * 2 ** S.attempt++) * rnd(.8, 1.2));
    S.conn = "waiting"; S.retryAt = Date.now() + wait;
    S.retryTimer = setTimeout(connect, wait);
    renderChrome();
  };
}

function send(name, args = {}) {
  return new Promise((resolve, reject) => {
    if (S.conn !== "open") return reject({ code: "unavailable", message: tr("서버와 연결이 끊겨서 보내지 못했어요. 다시 연결되면 한 번 더 눌러 주세요.") });
    const id = "c" + (++S.cmdSeq);
    const msg = { type: "command", id, name, args };
    S.pending.set(id, { msg, resolve, reject: (err) => reject({ code: err.code, message: errText(name, err), detail: err.message }) });
    S.ws.send(JSON.stringify(msg));
  });
}

/* =======================================================================
 * 오류 문구. 서버의 영어 메시지 대신 error.code와 명령으로 한국어 문구를 골라요(문서 5.1).
 * 서버 메시지는 detail에 남겨 두고, 몇 가지는 어디가 틀렸는지만 알아봐요.
 * ======================================================================= */
const ERR_BY_COMMAND = {
  "repo.create": { conflict: "같은 이름의 저장소가 이미 있어요." },
  "repo.update": { not_found: "저장소가 이미 지워졌어요." },
  "repo.delete": { conflict: "이 저장소를 멤버로 쓰는 group이 있어서 지울 수 없어요. group에서 먼저 빼 주세요.", not_found: "저장소가 이미 지워졌어요." },
  "audit.query": { bad_request: "찾는 조건이 맞지 않아요." },
  "assets.list": { bad_request: "group은 파일을 직접 갖지 않아요. 멤버 저장소에서 봐 주세요." },
  "assets.delete": { not_found: "지울 파일이 없어요. 이미 지워졌을 수 있어요.", bad_request: "group에서는 지울 수 없어요. 멤버 저장소에서 지워 주세요." },
  "cache.count": { bad_request: "proxy 저장소만 캐시를 만료시킬 수 있어요." },
  "cache.invalidate": { not_found: "이 경로로 시작하는 캐시 파일이 없어요.", bad_request: "proxy 저장소만 캐시를 만료시킬 수 있어요." },
  "negativeCache.clear": { bad_request: "proxy나 group 저장소만 네거티브 캐시가 있어요." },
  "import.dir": { not_found: "서버에 그 폴더가 없어요. 경로를 확인해 주세요.", bad_request: "서버의 절대 경로 폴더를 적어 주세요. hosted 저장소에만 반입할 수 있어요." },
  "import.archive": { not_found: "올린 파일을 찾지 못했어요. 한 시간이 지나 지워졌을 수 있어요. 다시 올려 주세요.", bad_request: "hosted 저장소에만 반입할 수 있어요." },
  "jobs.cancel": { not_found: "작업을 찾지 못했어요." },
  "users.create": { conflict: "같은 아이디나 이메일이 이미 있어요." },
  "users.update": { forbidden: "자기 자신의 admin 역할은 뺄 수 없어요.", conflict: "admin이 한 명뿐이라 역할을 바꿀 수 없어요." },
  "users.delete": { forbidden: "자기 자신은 지울 수 없어요.", conflict: "admin이 한 명뿐이라 지울 수 없어요." },
  "perms.set": { bad_request: "권한은 읽기, 쓰기, 관리 중에서 골라 주세요." },
  "perms.revoke": { not_found: "따로 준 권한이 없어요." },
  "tokens.create": { bad_request: "토큰 이름과 범위를 확인해 주세요." },
  "tokens.revoke": { not_found: "토큰이 이미 폐기됐어요." },
  "tokens.reveal": { forbidden: "비밀번호가 맞지 않거나, 비밀번호로 로그인한 콘솔이 아니에요.", not_found: "이 토큰은 값을 보관하지 않았어요." },
  "rules.reload": { bad_request: "룰셋 파일을 읽지 못해서 지금 룰셋을 그대로 써요. 설정 폴더의 YAML을 확인해 주세요.", conflict: "쓰고 있는 저장소의 룰셋이 폴더에서 빠져서 다시 읽지 않았어요. 파일을 되돌리거나 그 저장소를 먼저 지워 주세요." },
  "bundle.export": { not_found: "고른 범위에 내보낼 파일이 없어요. 저장소, 경로, 기간을 넓혀 보세요.", conflict: "같은 이름의 번들이 번들 폴더에 이미 있어요. 이름을 바꾸거나 그 파일을 지워 주세요." },
  "bundle.import": { not_found: "번들 파일을 찾지 못했어요. 이름이나 경로를 확인해 주세요." },
  "bundle.delete": { not_found: "이미 지워진 파일이에요." },
  "cleanup.preview": { not_found: "저장소가 이미 지워졌어요." },
  "cleanup.run": { conflict: "이 저장소의 정리가 이미 돌고 있어요. 끝난 뒤에 다시 해 주세요.", not_found: "저장소가 이미 지워졌어요." },
  "gc.run": { conflict: "블롭 GC가 이미 돌고 있어요. 끝난 뒤에 다시 해 주세요." },
  "blobs.verify": { conflict: "블롭 검증이 이미 돌고 있어요. 끝난 뒤에 다시 해 주세요." },
  "update.apply": { forbidden: "비밀번호가 맞지 않거나, 비밀번호로 로그인한 콘솔이 아니에요.", unavailable: "원격 업데이트가 꺼져 있거나 업데이트 도우미가 준비되지 않았어요.", conflict: "실행 중인 작업이 있거나 이미 업데이트를 적용하는 중이에요. 작업이 끝난 뒤에 다시 해 주세요.", not_found: "올라온 패키지가 바뀌었어요. 화면을 다시 확인해 주세요.", db_backup_required: "DB 마이그레이션이 있는 업데이트예요. DB를 백업한 뒤 확인란을 켜 주세요." },
  "update.cancel": { forbidden: "비밀번호로 로그인한 콘솔에서만 취소할 수 있어요.", conflict: "이미 적용하는 중이라 취소할 수 없어요." },
};
const ERR_GENERIC = {
  forbidden: "이 작업을 할 권한이 없어요.",
  bad_request: "입력한 값을 확인해 주세요.",
  not_found: "대상을 찾지 못했어요. 이미 지워졌을 수 있어요.",
  conflict: "지금 상태와 맞지 않아서 하지 못했어요.",
  unavailable: "서버가 멈추는 중이라 하지 못했어요. 잠시 뒤에 다시 해 주세요.",
  internal: "서버 오류로 하지 못했어요. 서버 로그를 확인해 주세요.",
};
/* 저장소 설정의 bad_request는 어느 칸이 틀렸는지 알려 줘야 고칠 수 있어요. */
function repoBadRequest(msg) {
  if (/repository name/.test(msg)) return tr("이름에는 영문, 숫자, 점, 밑줄, 하이픈만 쓸 수 있어요.");
  if (/proxy\.url/.test(msg)) return tr("원격 주소는 http:// 나 https://로 시작해야 해요.");
  if (/needs members/.test(msg)) return tr("group에는 멤버가 하나 이상 있어야 해요.");
  if (/listed twice/.test(msg)) return tr("같은 멤버를 두 번 넣었어요.");
  if (/contain itself|cycle/.test(msg)) return tr("group이 자기 자신을 품게 되는 구성이에요. 멤버를 확인해 주세요.");
  if (/does not exist/.test(msg)) return tr("멤버 중에 없는 저장소가 있어요.");
  if (/format/.test(msg) && /member/.test(msg)) return tr("멤버는 group과 같은 형식이어야 해요.");
  if (/unknown format/.test(msg)) return tr("서버가 모르는 형식이에요.");
  if (/ruleOverrides|rule/.test(msg)) return tr("룰 덮어쓰기를 읽지 못했어요. 룰 id와 값을 확인해 주세요.");
  return null;
}
/* 번들의 bad_request도 무엇을 고쳐야 하는지 알려 줘요. 저장소 이름은 서버 메시지에서 그대로 가져와요. */
function bundleBadRequest(name, msg) {
  let m;
  if ((m = msg.match(/split size is too small.*about (\d+) bytes/))) return tr("나눌 크기가 너무 작아요. 파트마다 번들 목록이 들어가서 {size}보다 커야 해요.", { size: fmtBytes(Number(m[1])) });
  if ((m = msg.match(/no repository (.+) on this server/))) return tr("이 서버에 {repo} 저장소가 없어요. 만들어 두거나, 다른 이름으로 바꿔 넣거나, '없는 저장소는 hosted로 만들기'를 켜 주세요.", { repo: m[1] });
  if ((m = msg.match(/the bundle has no repository "(.+?)" \(it has: (.*)\)/))) return tr("번들에 {repo} 저장소가 없어요. 번들에 든 저장소는 {list}예요.", { repo: m[1], list: m[2] });
  if ((m = msg.match(/^(\S+) is a group; import/))) return tr("{repo}은 group이라 가져올 수 없어요. hosted나 proxy 저장소로 바꿔 넣어 주세요.", { repo: m[1] });
  if ((m = msg.match(/^(\S+) is a (\S+) repository but (\S+) in the bundle is (\S+)/))) return tr("{repo}은 {format} 저장소인데 번들의 {from}은 {fromFormat}예요. 같은 형식의 저장소로 넣어 주세요.", { repo: m[1], format: m[2], from: m[3], fromFormat: m[4] });
  if ((m = msg.match(/part (\d+) of (\d+) \((.+?)\) is not next to/))) return tr("번들 파트 {count}개 중 {file}이 같은 폴더에 없어요. 파트를 모두 올리거나 같은 폴더에 두어 주세요.", { ...cnt(m[2]), file: m[3] });
  if (/is a group and stores no files/.test(msg)) return tr("group은 파일이 없어서 내보낼 수 없어요. 멤버 저장소를 골라 주세요.");
  if (/invalid bundle name/.test(msg)) return tr("번들 이름에는 영문, 숫자, 점, 밑줄, 하이픈만 쓸 수 있어요.");
  if (/invalid bundle file name/.test(msg)) return tr("번들 파일 이름은 영문, 숫자, 점, 밑줄, 하이픈으로 된 .tar여야 해요.");
  if (/invalid prefix/.test(msg)) return tr("경로 접두사를 확인해 주세요. ..이나 빈 칸이 든 경로는 쓸 수 없어요.");
  if (/invalid time/.test(msg)) return tr("기간을 읽지 못했어요.");
  if (/invalid size|invalid splitSize|splitSize must/.test(msg)) return tr("나눌 크기는 700M, 2G처럼 숫자와 단위로 적어 주세요.");
  if (/absolute/.test(msg)) return tr("서버의 절대 경로(/로 시작)를 적어 주세요.");
  if (/repository/.test(msg) && (m = msg.match(/no repository "?([^"\s]+)"?/))) return tr("{repo} 저장소가 없어요.", { repo: m[1] });
  if (name === "bundle.import") return tr("번들 파일을 읽지 못했어요. Goatgan에서 내보낸 번들(.tar)인지 확인해 주세요.");
  return tr(ERR_GENERIC.bad_request);
}
/* 정리 정책의 bad_request(cleanup.*, repo.update의 "cleanup: …")는 어느 칸이 틀렸는지 알려 줘요. */
function cleanupBadRequest(msg) {
  if (/has no cleanup policy/.test(msg)) return tr("정리 정책이 없어요. 규칙을 정해 주세요.");
  if (/needs unusedDays, keepSnapshots or maxSize/.test(msg)) return tr("규칙을 하나 이상 정해 주세요. 0이나 빈 칸은 그 규칙을 끄는 거예요.");
  if (/are for proxy caches/.test(msg)) return tr("hosted 저장소는 원본이라 스냅숏 개수만 정할 수 있어요.");
  if (/a group stores no files/.test(msg)) return tr("group은 파일이 없어서 정책을 둘 수 없어요. 멤버 저장소에 정해 주세요.");
  if (/invalid size/.test(msg)) return tr("최대 용량은 200G, 500M처럼 숫자와 단위로 적어 주세요.");
  if (/too short/.test(msg)) return tr("주기 실행 간격은 1초보다 길어야 해요.");
  if (/invalid duration/.test(msg)) return tr("주기 실행 간격은 24h, 30m처럼 숫자와 단위(h, m, s)로 적어 주세요.");
  if (/unknown field|invalid type/.test(msg)) return tr("정책 값을 읽지 못했어요. 기간과 개수는 0 이상의 정수예요.");
  return null;
}
/* 비밀번호 규칙은 서버 설정이에요(GET /api/account/options). */
function passwordRules() {
  const r = S.passwordRules;
  if (!r) return tr("비밀번호 규칙에 맞게");
  const kinds = [[r.requireUppercase, tr("대문자")], [r.requireLowercase, tr("소문자")], [r.requireNumber, tr("숫자")], [r.requireSymbol, tr("기호")]].filter(([on]) => on).map(([, n]) => n);
  return kinds.length ? tr("{count}자 이상, {kinds} 포함", { ...cnt(r.minLength), kinds: kinds.join("·") }) : tr("{count}자 이상", cnt(r.minLength));
}
function userBadRequest(msg) {
  if (/^password must/.test(msg)) return tr("비밀번호가 규칙에 맞지 않아요. 규칙: {rules}.", { rules: passwordRules() });
  if (/email/.test(msg)) return tr("이메일 주소를 확인해 주세요.");
  if (/display name/.test(msg)) return tr("표시 이름은 100자까지예요.");
  if (/^role must/.test(msg)) return tr("역할은 {roles} 중에서 골라 주세요.", { roles: ROLES.join(", ") });
  return tr("아이디는 영문, 숫자, '_', '.', '@', '-'로 64자까지예요.");
}
/* 서버 주소와 방화벽의 bad_request는 서버 메시지로 무엇이 틀렸는지 알려 줘요. */
function serverBadRequest(msg) {
  if (/^listen:/.test(msg)) return tr("듣는 주소는 :8081이나 127.0.0.1:8081처럼 적어 주세요.");
  if (/^baseUrl:/.test(msg)) return tr("서버 주소는 http:// 나 https://로 시작하고 쿼리가 없는 주소로 적어 주세요.");
  if (/^cannot listen on/.test(msg)) return tr("그 주소로 열지 못했어요. 다른 프로그램이 쓰는 포트이거나 권한이 없어요. ({detail})", { detail: msg });
  if (/needs root|administrator|elevation/i.test(msg)) return tr("방화벽을 바꾸려면 관리자 권한이 필요해요. 설치한 서비스는 관리자 권한으로 실행돼요.");
  if (/no active firewalld or ufw/.test(msg)) return tr("켜진 firewalld나 ufw가 없어요. 다른 방화벽이 포트를 막고 있으면 그쪽에서 열어 주세요.");
  if (/managed on Linux \(firewalld, ufw\) and Windows only/.test(msg)) return tr("이 OS에서는 서버가 방화벽을 다루지 않아요. 필요하면 직접 열어 주세요.");
  return tr("하지 못했어요: {detail}", { detail: msg });
}
function errText(name, err) {
  const code = err && err.code;
  if (name.startsWith("server.") && code === "bad_request") return serverBadRequest(err.message || "");
  if (code === "conflict" && /is disabled/.test(err.message || "")) return tr("비활성 저장소라서 하지 못했어요. 저장소 설정에서 다시 활성화해 주세요.");
  if ((name === "users.create" || name === "users.update") && code === "bad_request") return userBadRequest(err.message || "");
  if (name.startsWith("bundle.") && code === "bad_request") return bundleBadRequest(name, err.message || "");
  if ((name.startsWith("cleanup.") || name === "repo.update") && code === "bad_request") {
    const t = cleanupBadRequest(err.message || "");
    if (t) return t;
  }
  if ((name === "repo.create" || name === "repo.update") && code === "bad_request") {
    const t = repoBadRequest(err.message || "");
    if (t) return t;
  }
  const key = ERR_BY_COMMAND[name]?.[code] || ERR_GENERIC[code];
  return key ? tr(key) : tr("하지 못했어요. 잠시 뒤에 다시 해 주세요.");
}

function onMessage(m) {
  if (m.type === "hello") { S.hello = m; S.bootVer ||= m.server.version; renderChrome(); return; }
  if (m.type === "reply") { const p = S.pending.get(m.id); if (!p) return; S.pending.delete(m.id); m.ok ? p.resolve(m.data) : p.reject(m.error); return; }
  if (m.type === "resync") { S.ws.send(JSON.stringify({ type: "subscribe", topics: m.topics })); return; }
  if (m.type === "event" && S.seq[m.topic] != null && m.seq !== S.seq[m.topic] + 1 && m.topic !== "requests") {
    S.ws.send(JSON.stringify({ type: "subscribe", topics: [m.topic] }));
  }
  S.seq[m.topic] = m.seq;
  const snap = m.type === "snapshot", d = m.data;
  switch (m.topic) {
    case "service": {
      const moved = JSON.stringify(S.service?.endpoint) !== JSON.stringify(d.endpoint);
      S.service = d; renderChrome();
      if (moved && S.route.page === "settings") render();
      break;
    }
    case "network": S.network = d; renderChrome(); if (["live", "settings", "overview"].includes(S.route.page)) render(); break;
    case "repos":
      if (snap) { S.repos = new Map(d.map((r) => [r.name, r])); S.listing.clear(); render(); break; }
      if (d.op === "stats") {
        if (d.total) S.total = d.total;
        for (const it of d.items) { const r = S.repos.get(it.name); if (r) Object.assign(r, it); }
        if (S.route.page === "repos" || S.route.page === "overview") renderMain();
        if (S.route.page === "repos" && (S.route.tab || "props") === "props") renderSide();
        if (S.route.page === "live") renderSide();
        break;
      }
      if (d.op === "upsert") { S.repos.set(d.repo.name, d.repo); invalidateListing(d.repo.name); }
      if (d.op === "delete") { S.repos.delete(d.name); invalidateListing(d.name); if (S.route.page === "repos" && S.route.id === d.name) { go("#/repos"); return; } }
      render(); break;
    case "users":
      if (snap) S.users = new Map(d.map((u) => [u.username, u]));
      else if (d.op === "upsert") S.users.set(d.user.username, d.user);
      else { S.users.delete(d.username); if (S.route.page === "users" && S.route.id === d.username) { go("#/users"); return; } }
      render(); break;
    case "tokens":
      if (snap) S.tokens = new Map(d.map((t) => [t.id, t]));
      else if (d.op === "upsert") S.tokens.set(d.token.id, d.token);
      else S.tokens.delete(d.id);
      render(); break;
    case "jobs": {
      if (snap) { S.jobs = new Map(d.map((j) => [j.id, j])); S.bundles = null; render(); break; }
      const prev = S.jobs.get(d.id); S.jobs.set(d.id, d);
      if (prev?.state === "running" && d.state === "done") toast(jobDoneText(d));
      if (prev?.state === "running" && d.state === "cancelled") toast(tr("작업을 멈췄어요. {count}개는 이미 처리됐어요.", cnt(d.done)));
      if (prev?.state === "running" && d.state === "failed") toast(tr("{job} 작업이 실패했어요.", { job: jobName(d) }), true);
      if (isBundleJob(d) && d.state !== "running" && prev?.state !== d.state) loadBundles(true);
      render(); break;
    }
    case "audit":
      if (snap) { S.audit = d.recent.slice(); S.auditReady = true; S.auditPast = null; } // 실시간 창이 바뀌었으니 지난 기록도 다시 받아요.
      else { S.audit.push(d); if (S.audit.length > 2000) auditSpill(S.audit.shift()); }
      if (["audit", "repos", "users", "overview"].includes(S.route.page)) render();
      break;
    case "requests":
      if (snap) { S.log = d.recent.slice(); S.total = d.total || null; if (S.route.page === "live" || S.route.page === "overview") render(); }
      else onRequest(d);
      break;
  }
}
function invalidateListing(repo) { for (const k of [...S.listing.keys()]) if (k.startsWith(repo + "\u0000")) S.listing.delete(k); }
function jobDoneText(j) {
  const r = j.result || {};
  const join = (...parts) => parts.filter(Boolean).join(" ");
  if (j.name === "bundle.export") return r.parts?.length ? tr("번들 {name}을 만들었어요. 파일 {count}개, {size}예요.", { ...cnt(r.files), name: r.name, size: fmtBytes(r.bytes) }) : tr("내보낼 파일이 없어서 번들을 만들지 않았어요.");
  if (j.name === "bundle.import") return join(tr("번들을 가져왔어요. 새로 넣은 파일은 {count}개예요.", cnt(r.imported || 0)), r.unchanged && tr("{count}개는 이미 있었어요.", cnt(r.unchanged)), r.failed && tr("{count}개는 넣지 못했어요.", cnt(r.failed)));
  if (j.name === "cache.invalidate") return tr("{repo} 캐시 {count}개를 만료시켰어요. 다음 요청 때 원격에서 다시 받아요.", { ...cnt(r.expired ?? j.total), repo: j.repo });
  if (j.name === "cache.prefetch") return join(tr("{repo}에 원격 파일 {count}개를 미리 받았어요.", { ...cnt(r.fetched || 0), repo: j.repo }), r.missing?.length && tr("{count}개는 원격에 없었어요.", cnt(r.missing.length)), r.failed?.length && tr("{count}개는 받지 못했어요.", cnt(r.failed.length)));
  if (j.name === "cleanup.run") return r.removed ? join(tr("{repo}에서 파일 {count}개, {size}를 정리했어요.", { ...cnt(r.removed), repo: j.repo, size: fmtBytes(r.bytes) }), r.skipped && tr("{count}개는 그 사이에 바뀌어서 남겼어요.", cnt(r.skipped))) : tr("{repo}에서 정리할 파일이 없었어요.", { repo: j.repo });
  if (j.name === "blobs.verify") { const bad = (r.corrupt || 0) + (r.missing || 0); return bad ? tr("블롭 {count}개를 검증했어요. {bad}개가 망가졌어요. 네트워크와 설정에서 확인해 주세요.", { ...cnt(r.scanned), bad: fmtN(bad) }) : tr("블롭 {count}개를 검증했어요. 모두 주소와 내용이 같아요.", cnt(r.scanned)); }
  if (j.name === "gc") return r.dryRun ? tr("블롭 GC를 미리 봤어요. {size}를 회수할 수 있어요.", { size: fmtBytes(r.reclaimedBytes || 0) }) : tr("블롭 GC로 {size}를 회수했어요.", { size: fmtBytes(r.reclaimedBytes || 0) });
  const extra = [r.skipped && tr("{count}개는 이미 있어서 건너뛰었어요", cnt(r.skipped)), r.failed && tr("{count}개는 넣지 못했어요", cnt(r.failed))].filter(Boolean).join(", ");
  return tr("{repo}에 파일 {count}개를 반입했어요.", { ...cnt(r.imported ?? j.total), repo: j.repo }) + (extra ? ` ${extra}.` : "");
}
const pct = (done, total) => (total ? Math.min(100, done / total * 100) : 0).toFixed(1);

/* =======================================================================
 * 3. 화면 틀: 메뉴, 연결 상태, 라우팅
 * ======================================================================= */
function parseRoute(hash = location.hash) {
  const parts = hash.replace(/^#\/?/, "").split("/").map(decodeURIComponent);
  /* #/repos/<저장소>/files/<폴더> 는 그 폴더를 연 파일 탭이에요(둘러보기 화면의 관리자 링크). */
  return { page: parts[0] || "overview", id: parts[1] || null, tab: parts[2] || null, folder: parts.slice(3).filter(Boolean).join("/") };
}
/* 화면 이동. 주소의 # 뒤만 바꿔요. 파일로 열었을 때도 움직이게 hashchange에만 기대지 않아요. */
function go(hash, push = true) {
  const next = parseRoute(hash);
  const samePage = next.page === S.route.page && next.id === S.route.id;
  S.route = next;
  if (!samePage) { S.ui = {}; S.fresh = null; }
  if (next.folder) S.ui.prefix = next.folder + "/";
  if (push) { try { history.pushState(null, "", hash); } catch {} }
  setNav(false);
  render();
  if (!samePage) $("side").scrollTop = 0;
}
addEventListener("popstate", () => go(location.hash || "#/overview", false));
addEventListener("hashchange", () => go(location.hash || "#/overview", false));
document.addEventListener("click", (e) => {
  const a = e.target.closest('a[href^="#/"]');
  if (!a || e.metaKey || e.ctrlKey || e.shiftKey) return;
  e.preventDefault(); go(a.getAttribute("href"));
});

function renderChrome() {
  const h = S.hello;
  $("srvName").title = h ? h.server.name : "";
  $("srvVer").textContent = h ? h.server.version : "";
  $("nRepos").textContent = S.repos.size || "";
  const running = [...S.jobs.values()].filter((j) => j.state === "running").length;
  $("nJobs").textContent = running || "";
  $("nUsers").textContent = S.users.size || "";
  $("nTokens").textContent = S.tokens.size || "";
  document.querySelectorAll("[data-nav]").forEach((a) => a.classList.toggle("on", a.dataset.nav === S.route.page));
  document.querySelectorAll("[data-nav]").forEach((a) => a.toggleAttribute("aria-current", a.dataset.nav === S.route.page));
  const n = S.network, fn = $("footNet");
  if (n) {
    const modeTxt = { online: tr("온라인"), auto: tr("자동"), offline: tr("오프라인") }[n.mode];
    fn.textContent = n.offline ? tr("외부망 끊김, {mode}", { mode: modeTxt }) : n.lastError ? tr("외부망 응답 없음, {mode}", { mode: modeTxt }) : tr("외부망 연결됨, {mode}", { mode: modeTxt });
    fn.style.setProperty("--c", n.offline || n.lastError ? "var(--warn)" : "var(--ok)");
  }
  $("footUser").textContent = S.me ? S.me.username : "";
  $("footAv").textContent = S.me ? S.me.username.slice(0, 2) : "";
  const fc = $("footConn");
  const svcDraining = S.service?.state === "draining";
  fc.textContent = S.conn === "open" ? (svcDraining ? tr("서버가 멈추는 중, 남은 요청 {count}개", cnt(S.service.inflight)) : tr("콘솔 실시간 연결")) : S.conn === "connecting" ? tr("연결하는 중") : S.conn === "waiting" ? tr("연결 끊김") : tr("연결 종료");
  fc.style.setProperty("--c", S.conn === "open" && !svcDraining ? "var(--ok)" : S.conn === "closed" ? "var(--bad)" : "var(--warn)");
  document.body.classList.toggle("disconnected", S.conn !== "open");
  const b = $("banner");
  if (b) {
    const s = Math.max(0, Math.ceil((S.retryAt - Date.now()) / 1000));
    let txt = "";
    if (S.conn === "waiting") txt = S.closeCode === 1012 ? tr("서버가 다시 시작하는 중이에요. {n}초 뒤 다시 연결해요.", { n: s }) : tr("서버와 연결이 끊겼어요. {n}초 뒤 다시 연결해요. 화면의 숫자는 끊기기 전 값이에요.", { n: s });
    if (S.conn === "closed") txt = tr("콘솔 버전이 서버와 달라요. 페이지를 새로 고쳐 주세요.");
    b.classList.toggle("show", !!txt);
    $("bannerText").textContent = txt;
    $("bannerBtn").hidden = S.conn !== "waiting";
  }
}
setInterval(() => { if (S.conn === "waiting") renderChrome(); }, 1000);

/* 다시 그릴 때 입력 중인 칸의 포커스와 스크롤을 지켜요. */
function keep(fn) {
  const a = document.activeElement;
  const id = a && a.id && (a.tagName === "INPUT" || a.tagName === "TEXTAREA" || a.tagName === "SELECT") ? a.id : null;
  const sel = id && a.selectionStart != null ? [a.selectionStart, a.selectionEnd] : null;
  const scrolls = [...document.querySelectorAll("#main .scroll, #side")].map((x) => [x.id || x.className, x.scrollTop]);
  fn();
  for (const [k, t] of scrolls) { const x = k === "side" ? $("side") : document.querySelector("#main .scroll"); if (x) x.scrollTop = t; }
  if (id) { const n = $(id); if (n) { n.focus(); if (sel && n.setSelectionRange) try { n.setSelectionRange(...sel); } catch {} } }
}
function render() { renderChrome(); keep(() => { renderMain(true); renderSide(true); }); }
function renderMain(inner) {
  const P = PAGES[S.route.page] || PAGES.overview;
  const go2 = () => {
    const main = $("main");
    const banner = el("div", { class: "banner", id: "banner", role: "status" }, el("span", { id: "bannerText" }), el("button", { type: "button", class: "btn", id: "bannerBtn", onclick: connect }, tr("지금 다시 연결")));
    main.replaceChildren(banner, ...[P.main()].flat(Infinity).filter(Boolean));
    $("shell").classList.toggle("wide", !P.side);
    renderChrome();
  };
  inner ? go2() : keep(go2);
}
/* 좁은 화면에서 측면 패널은 본문을 덮어요. 닫으면 그 화면의 목록으로 돌아가요. */
function closeSide() { go(`#/${S.route.page}`); }
/* 좁은 화면(720px 이하)에서는 메뉴가 숨어 있다가 버튼으로 서랍처럼 열려요. */
function setNav(open) { $("shell").classList.toggle("nav-open", open); document.querySelectorAll(".nav-btn").forEach((b) => b.setAttribute("aria-expanded", String(open))); }
function renderSide(inner) {
  const P = PAGES[S.route.page] || PAGES.overview;
  const f = () => {
    const s = P.side ? P.side() : null;
    const close = S.route.id ? el("button", { type: "button", class: "btn ghost side-close", "aria-label": tr("닫기"), title: tr("닫기"), onclick: closeSide }, icon("x")) : null;
    $("side").replaceChildren(...[close, ...(s ? [s].flat(Infinity) : [])].filter(Boolean));
    $("shell").classList.toggle("has-sel", !!S.route.id);
  };
  inner ? f() : keep(f);
}

/* 입력 칸: 값은 S.draft에 두고 다시 그려도 남아요. */
function draft(key, init = "") { if (!(key in S.draft)) S.draft[key] = init; return S.draft[key]; }
const idOf = (key) => "d-" + key.replace(/[^a-z0-9-]/gi, "_");
function input(key, attrs = {}, init = "") {
  const { onchange2, ...rest } = attrs;
  return el("input", { class: "in", id: idOf(key), value: draft(key, init), ...rest, oninput: (e) => { S.draft[key] = e.target.value; onchange2 && onchange2(e); } });
}
function textarea(key, init = "", attrs = {}) { return el("textarea", { class: "in", id: "d-" + key.replace(/[^a-z0-9-]/gi, "_"), spellcheck: "false", oninput: (e) => { S.draft[key] = e.target.value; }, ...attrs }, draft(key, init)); }
function select(key, options, init, onchange) {
  const v = draft(key, init);
  return el("select", { class: "in", id: "d-" + key.replace(/[^a-z0-9-]/gi, "_"), onchange: (e) => { S.draft[key] = e.target.value; onchange && onchange(e.target.value); } },
    options.map(([val, label]) => el("option", { value: val, selected: val === v ? "" : null }, trx(label))));
}
function checkbox(key, label, init) {
  const v = draft(key, init);
  return el("label", { class: "check" }, el("input", { type: "checkbox", checked: v, onchange: (e) => { S.draft[key] = e.target.checked; render(); } }), label);
}
const field = (label, control, hint) => el("label", { class: "f" }, el("span", {}, label), control, hint ? el("small", {}, hint) : null);
const clearDraft = (prefix) => { for (const k of Object.keys(S.draft)) if (k.startsWith(prefix)) delete S.draft[k]; };

async function act(btn, fn, okText) {
  if (btn) btn.disabled = true;
  try { const r = await fn(); if (okText) toast(typeof okText === "function" ? okText(r) : okText); return r; }
  catch (e) { toast(e.message || String(e), true); return undefined; }
  finally { if (btn && btn.isConnected) btn.disabled = false; }
}
function toast(msg, bad = false) {
  const t = el("div", { class: "toast" + (bad ? " bad" : "") }, msg);
  $("toasts").append(t); setTimeout(() => t.remove(), bad ? 7000 : 4200);
}
async function copyText(text, done, ask) {
  try { await navigator.clipboard.writeText(text); toast(done); }
  catch { prompt(ask, text); }
}
/* what은 "주소" 같은 이름 키예요. */
const copy = (text, what = tr("주소")) => copyText(text, tr("{what}를 복사했어요.", { what: tr(what) }), tr("{what}를 복사해 주세요.", { what: tr(what) }));
const copyBtn = (text, what, label = "") => el("button", { type: "button", class: "btn ghost", title: tr("{what} 복사", { what: tr(what) }), "aria-label": tr("{what} 복사", { what: tr(what) }), onclick: (e) => { e.stopPropagation(); copy(text, what); } }, icon("copy", "width:14px;height:14px"), label);
/* 좁은 화면의 메뉴 버튼은 화면마다 상단 줄 맨 앞에 있어서, 연결 끊김 배너가 뜨면 함께 내려가요. */
const bar = (title, ...rest) => el("div", { class: "bar" },
  el("button", { type: "button", class: "btn nav-btn", "aria-label": tr("메뉴 열기"), "aria-expanded": String($("shell").classList.contains("nav-open")), onclick: () => setNav(!$("shell").classList.contains("nav-open")) }, icon("menu")),
  el("h1", {}, title), ...rest);
/* 필터 칩. 좁은 화면에서는 같은 선택지를 고르기 상자 하나로 보여줘요(console.css). 상자에는 개수 없이 이름만(세 번째 값) 써요. */
const chipFilter = (opts, cur, pick) => [
  ...opts.map(([k, l]) => el("button", { type: "button", class: "chip", "aria-pressed": String(cur === k), onclick: () => pick(k) }, l)),
  el("select", { class: "in chip-select", "aria-label": tr("필터"), onchange: (e) => pick(e.target.value) },
    opts.map(([k, l, name = l]) => el("option", { value: k, selected: cur === k ? "" : null }, name))),
];
const scroll = (...kids) => el("div", { class: "scroll" }, ...kids);
const pageTop = (crumb, title, sub) => el("div", { class: "p-top" }, el("div", { class: "crumbs" }, crumb), el("h2", {}, title), sub);
const tabs = (base, list, cur) => el("nav", { class: "tabs", "aria-label": tr("탭") }, list.map(([k, label]) => el("a", { href: `${base}/${k}`, class: k === cur ? "on" : null, "aria-current": k === cur ? "page" : null }, label)));
const sec = (title, ...kids) => el("div", { class: "sec" }, title ? el("h3", {}, ...[title].flat()) : null, ...kids);

/* =======================================================================
 * 4. 화면들
 * ======================================================================= */
const PAGES = {};

/* ---------- 저장소 ---------- */
const repoUrl = (n) => `${baseUrl()}/repository/${n}/`;
/* 공개 범위. 서버는 숨김일 때만 settings.visibility를 보내요(문서 4.3). */
const VISIBILITY = [["public", "공개"], ["hidden", "숨김"], ["private", "비공개"]];
const visibilityOf = (s) => s.visibility || (s.anonymousRead ? "public" : "private");
const VIS_LABEL = Object.fromEntries(VISIBILITY);
const VIS_HINT = "공개는 로그인 없이 읽어요. 숨김은 주소를 알면 로그인 없이 읽지만 익명 목록과 검색에는 안 나와요. 비공개는 로그인해야 읽어요.";
const kindLetter = { hosted: "H", proxy: "P", group: "G" };
/* 콘솔에서 파일을 올려 넣는 형식이에요(skill은 zip, tar.gz 패키지, pypi는 whl, sdist, go는 모듈 zip, helm은 차트 tgz, mcp-registry는 server.json). npm, NuGet, Docker, Cargo는 각자의 클라이언트로 배포해요(클라이언트 설정 탭). */
const UPLOADABLE = ["maven2", "raw", "skill", "pypi", "go", "helm", "mcp-registry"];
/* proxy로 둘 수 없는 형식이에요. */
const NO_PROXY = ["skill", "mcp-registry"];
const DEFAULT_REMOTE = {
  maven2: "https://repo1.maven.org/maven2/", npm: "https://registry.npmjs.org/", nuget: "https://api.nuget.org/v3/index.json",
  docker: "https://registry-1.docker.io", cargo: "https://index.crates.io/", pypi: "https://pypi.org/simple/",
  go: "https://proxy.golang.org/",
};
const NAME_HINT = { maven2: "maven-thirdparty", npm: "npm-local", nuget: "nuget-local", docker: "docker-hub", cargo: "crates-io", raw: "files", skill: "skills", pypi: "pypi", go: "go-modules", helm: "charts", "mcp-registry": "mcp-servers" };
/* Docker 이미지 주소의 앞부분이에요. 저장소 이름이 그다음에 와요(host:port/<저장소>/<이미지>). */
const regHost = () => new URL(baseUrl()).host;
function spark(series, on) {
  const max = Math.max(1, ...series);
  const pts = series.map((v, i) => `${(i * 96 / 9).toFixed(1)},${(17 - v / max * 14).toFixed(1)}`).join(" ");
  const s = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  s.setAttribute("width", "96"); s.setAttribute("height", "20"); s.setAttribute("aria-hidden", "true");
  s.innerHTML = `<polyline points="${pts}" fill="none" style="stroke: var(${on ? "--accent" : "--ink-4"})" stroke-width="1.5" stroke-linejoin="round"/>`;
  return s;
}
const total5 = (r) => ORDER.reduce((a, k) => a + (r.stats?.[k] || 0), 0);
/* 접어 둔 형식 묶음은 이 브라우저에 기억해요. */
function loadFolded() { try { return new Set(JSON.parse(localStorage.getItem("goatgan.foldedFormats") || "[]")); } catch { return new Set(); } }
function toggleFold(fmt) {
  const f = S.foldedFormats; f.has(fmt) ? f.delete(fmt) : f.add(fmt);
  try { localStorage.setItem("goatgan.foldedFormats", JSON.stringify([...f])); } catch {}
  renderMain();
}
/* 검색어는 띄어쓰기로 나눠 모두 들어 있어야 해요. 이름, 형식, 종류, proxy 주소, group 멤버에서 찾아요. */
function repoMatches(r, q) {
  if (!q) return true;
  const hay = [r.name, r.format, r.kind, r.settings.proxy?.url || "", ...(r.settings.group?.members || [])].join(" ").toLowerCase();
  return q.toLowerCase().split(/\s+/).filter(Boolean).every((w) => hay.includes(w));
}
function repoSub(r) {
  if (r.kind === "group") return tr("멤버 {count}개", cnt(r.settings.group?.members.length || 0));
  if (r.kind === "proxy") { try { return new URL(r.settings.proxy.url).host; } catch { return ""; } }
  if (r.stats?.error) return null;
  return r.settings.ruleOverrides?.release?.write?.redeploy === "allow" ? tr("릴리스 다시 올리기 허용") : "";
}
PAGES.repos = {
  main() {
    const all = [...S.repos.values()];
    const counts = { hosted: 0, proxy: 0, group: 0 }; all.forEach((r) => counts[r.kind]++);
    const f = S.repoFilter;
    const chips = chipFilter([["all", tr("전체 {count}", cnt(all.length)), tr("전체")], ...["hosted", "proxy", "group"].map((k) => [k, `${k} ${counts[k]}`, k])],
      f, (k) => { S.repoFilter = k; renderMain(); });
    const q = (S.draft["repos.q"] || "").trim();
    const list = all.filter((r) => (f === "all" || r.kind === f) && repoMatches(r, q));
    const byFmt = new Map(); list.forEach((r) => { if (!byFmt.has(r.format)) byFmt.set(r.format, []); byFmt.get(r.format).push(r); });
    const search = input("repos.q", { type: "search", class: "in search", placeholder: tr("저장소 찾기"), "aria-label": tr("저장소 찾기"),
      onkeydown: (e) => { if (e.key === "Escape" && e.target.value) { S.draft["repos.q"] = ""; e.target.value = ""; renderMain(); } },
      onchange2: () => renderMain() });
    const body = [];
    for (const [fmt, rs] of byFmt) {
      // 찾는 중에는 접힌 묶음도 펼쳐서 보여 줘요.
      const folded = !q && S.foldedFormats.has(fmt);
      body.push(el("button", { type: "button", class: "grouph", "aria-expanded": String(!folded), onclick: () => toggleFold(fmt) },
        icon("chev", folded ? "transform:rotate(-90deg)" : ""), fmt, el("span", {}, rs.length)));
      if (folded) continue;
      for (const r of rs) {
        const on = S.route.id === r.name;
        const sub = repoSub(r);
        body.push(el("div", { class: "row repo-row" + (on ? " on" : ""), role: "link", tabindex: "0", "aria-current": on ? "true" : null,
          onclick: () => go(`#/repos/${encodeURIComponent(r.name)}/${S.route.tab || "props"}`),
          onkeydown: (e) => { if (e.key === "Enter") go(`#/repos/${encodeURIComponent(r.name)}/${S.route.tab || "props"}`); } },
          el("span", { class: `kind k-${r.kind}`, title: r.kind }, kindLetter[r.kind]),
          el("span", { class: "name" }, r.name, r.stats?.error ? el("small", { style: "color:var(--bad)" }, tr("오류 {count}건", cnt(r.stats.error))) : sub ? el("small", {}, sub) : null),
          el("span", { class: "m", style: r.active ? null : "color:var(--bad)" }, r.active ? tr(VIS_LABEL[visibilityOf(r.settings)]) : tr("비활성")),
          el("span", { class: "m num" }, r.kind === "group" ? "-" : fmtBytes(r.cache.bytes)),
          el("span", { class: "m num", title: tr("최근 5분 요청") }, tr("{count}건", cnt(total5(r)))),
          spark(r.stats?.series || [], on)));
      }
    }
    if (!list.length) body.push(q || f !== "all"
      ? el("div", { class: "empty" }, el("b", {}, tr("찾는 저장소가 없어요")), tr("검색어나 종류를 바꿔 보세요."))
      : el("div", { class: "empty" }, el("img", { class: "art", src: "brand/empty.webp", alt: "" }), el("b", {}, tr("저장소가 없어요")), tr("새 저장소를 만들면 여기에 나와요.")));
    return [bar(tr("저장소"), ...chips, search, el("span", { class: "end" }, el("button", { type: "button", class: "btn primary", "data-mut": "", "aria-label": tr("새 저장소"), onclick: openNewRepo }, icon("plus"), el("span", { class: "btn-label" }, tr("새 저장소"))))), scroll(...body)];
  },
  side() {
    let r = S.repos.get(S.route.id);
    if (!r) {
      if (!S.repos.size) return null;
      return el("div", { class: "empty" }, el("b", {}, tr("저장소를 골라 주세요")), tr("목록에서 줄을 누르면 속성과 파일, 설정이 여기에 나와요."));
    }
    const tab = S.route.tab || "props";
    const list = [["props", tr("속성")]];
    if (r.kind !== "group") list.push(["files", r.kind === "proxy" ? tr("캐시 파일") : tr("파일")]);
    if (r.kind === "hosted" && UPLOADABLE.includes(r.format)) list.push(["upload", tr("올리기")]);
    if (r.kind === "proxy") list.push(["cache", tr("캐시 관리")]);
    if (cleanupAllowed(r)) list.push(["cleanup", tr("정리")]);
    list.push(["perms", tr("권한")], ["settings", tr("설정")], ["client", tr("클라이언트 설정")]);
    const base = `#/repos/${encodeURIComponent(r.name)}`;
    const T = { props: repoProps, files: repoFiles, upload: repoUpload, cache: repoCache, perms: repoPerms, settings: repoSettings, client: repoClient, cleanup: cleanupAllowed(r) ? repoCleanup : null }[tab] || repoProps;
    return [
      pageTop(tr("저장소 / {format}", { format: r.format }), r.name, [r.format === "docker"
        ? el("div", { class: "url mono", title: tr("이미지 주소의 앞부분이에요") }, `${regHost()}/${r.name}/`, copyBtn(`${regHost()}/${r.name}/`, tr("이미지 주소")))
        : el("div", { class: "url mono" }, `/repository/${r.name}/`, copyBtn(repoUrl(r.name), tr("주소"))),
        el("a", { class: "small", href: `../browse/#/r/${encodeURIComponent(r.name)}`, target: "_blank", rel: "noopener" }, tr("둘러보기에서 보기 ↗"))]),
      r.active ? null : el("p", { class: "note", style: "color:var(--bad)" }, tr("비활성 저장소예요. 모든 요청을 거절하고 group에서도 읽지 않아요.")),
      tabs(base, list, tab), T(r),
    ];
  },
};

function repoProps(r) {
  const s = r.settings;
  const writers = [...S.users.values()].filter((u) => everyRepo(u.role) || u.perms.some((p) => p.repo === r.name && p.perm !== "read") || (u.role === "deployer" && !u.perms.some((p) => p.repo === r.name)));
  const groups = [...S.repos.values()].filter((g) => g.kind === "group" && g.settings.group?.members.includes(r.name));
  const tot = total5(r);
  const props = [
    [tr("종류"), `${r.kind}, ${r.format}`],
    r.kind !== "group" ? [tr("파일"), tr("{count}개, {size}", { ...cnt(r.cache.assets), size: fmtBytes(r.cache.bytes) })] : null,
    r.kind === "proxy" ? [tr("원격"), el("span", { class: "mono" }, s.proxy.url)] : null,
    r.kind === "group" ? [tr("멤버"), s.group.members.map((m, i) => el("a", { class: "tag", href: `#/repos/${encodeURIComponent(m)}/props` }, `${i + 1}. ${m}`))] : null,
    r.kind === "hosted" && r.format === "maven2" ? [tr("다시 올리기"), s.ruleOverrides?.release?.write?.redeploy === "allow" ? tr("릴리스도 허용") : tr("릴리스 막음, 스냅숏 허용")] : null,
    [tr("공개 범위"), tr(VIS_LABEL[visibilityOf(s)])],
    [tr("상태"), r.active ? tr("활성") : tr("비활성")],
    r.kind === "hosted" ? [tr("쓸 수 있는 사람"), writers.map((u) => el("a", { class: "tag", href: `#/users/${encodeURIComponent(u.username)}` }, u.username))] : null,
    r.kind !== "group" && r.cache.negative ? [tr("네거티브 캐시"), tr("{count}개", cnt(r.cache.negative))] : null,
    groups.length ? [tr("속한 group"), groups.map((g) => el("a", { class: "tag", href: `#/repos/${encodeURIComponent(g.name)}/props` }, g.name))] : null,
    [tr("만든 날"), fmtDate(r.createdAt)],
  ].filter(Boolean);
  const meters = ORDER.filter((k) => r.stats?.[k]).map((k) => el("div", { class: "meter" }, el("span", { class: "st", style: `--c:${OUT[k].c}` }, tr(OUT[k].label)), el("i", { style: `--c:${OUT[k].c};width:${(r.stats[k] / Math.max(1, tot) * 100).toFixed(1)}%` }), el("span", { class: "num" }, fmtN(r.stats[k]))));
  const acts = S.audit.filter((a) => a.target === r.name || a.target.startsWith(r.name + "/") || a.target.startsWith(r.name + ":") || a.target.includes(` / ${r.name}`)).slice(-6).reverse();
  return [
    sec(null, el("dl", { class: "props" }, props.flatMap(([k, v]) => [el("dt", {}, k), el("dd", {}, v)]))),
    sec(tr("최근 5분 요청"), tot ? meters : el("p", { class: "note" }, tr("최근 5분 동안 들어온 요청이 없어요."))),
    sec(tr("최근 활동"), acts.length ? acts.map(auditEv) : el("p", { class: "note" }, tr("아직 기록된 활동이 없어요."))),
  ];
}
function auditEv(a) {
  return el("div", { class: "ev" }, el("span", { class: "av" }, a.username.slice(0, 2)), el("span", {}, auditText(a)), el("time", { title: new Date(a.at * 1000).toLocaleString(I18N.lang) }, fmtAgo(a.at)));
}

/* 폴더 한 단계를 받아 S.listing에 둬요. 받는 중이면 null이에요. */
function listing(r, prefix) {
  const key = r.name + "\u0000" + prefix;
  const data = S.listing.get(key);
  if (data) return data;
  S.ui.loading = S.ui.loading || {};
  if (S.ui.loading[key] === "failed") return null;
  if (!S.ui.loading[key]) {
    S.ui.loading[key] = true;
    send("assets.list", { repo: r.name, prefix }).then((d) => { S.listing.set(key, d); if (S.ui.loading) delete S.ui.loading[key]; },
      (e) => { toast(e.message, true); if (S.ui.loading) S.ui.loading[key] = "failed"; }).finally(() => renderSide());
  }
  return null;
}
/* Docker 저장 경로(<이미지>/_blobs/sha256/…, _manifests, _tags/<태그>)를 읽기 쉬운 이름으로 보여줘요. */
const OCI_DIR = { _blobs: "레이어와 config", _manifests: "매니페스트", _tags: "태그", "_taglist.json": "태그 목록" };
const shownName = (r, name) => r.format !== "docker" ? name : OCI_DIR[name] ? tr(OCI_DIR[name]) : (/^[0-9a-f]{64}$/.test(name) ? `sha256:${name.slice(0, 12)}…` : name);
function repoFiles(r) {
  const prefix = S.ui.prefix || "";
  const data = listing(r, prefix);
  if (!data) return sec(null, S.ui.loading?.[r.name + "\u0000" + prefix] === "failed"
    ? [el("p", { class: "note" }, tr("파일 목록을 받지 못했어요.")), el("button", { type: "button", class: "btn", onclick: () => { delete S.ui.loading[r.name + "\u0000" + prefix]; renderSide(); } }, tr("다시 받기"))]
    : el("p", { class: "note" }, tr("파일 목록을 받는 중이에요.")));
  const open = (p) => (e) => { e.preventDefault(); S.ui.prefix = p; renderSide(); };
  const parts = prefix.split("/").filter(Boolean);
  const crumb = el("div", { class: "path-crumb" },
    el("a", { href: "#", onclick: open("") }, r.name),
    parts.map((p, i) => [" / ", el("a", { href: "#", onclick: open(parts.slice(0, i + 1).join("/") + "/") }, shownName(r, p))]));
  const isProxy = r.kind === "proxy";
  const fileRow = (x, label, sub, copyText, copyWhat) => el("div", { class: "fr" }, icon(x.dir ? "folder" : "file"),
    x.dir ? el("span", { class: "nm" }, el("a", { href: "#", onclick: open(x.path + "/") }, label), sub ? [el("br"), el("small", {}, sub)] : null)
      : el("span", { class: "nm", title: `${x.path}\n${originText(x)}, ${fmtAgo(x.at)}` }, label, el("br"), el("small", {}, sub || `${originText(x)}, ${fmtAgo(x.at)}`)),
    el("small", { class: "num" }, x.dir ? tr("{count}개", cnt(x.count)) : fmtBytes(x.size)),
    x.dir ? el("span", { class: "acts" }) : el("span", { class: "acts" }, copyBtn(copyText || `${repoUrl(r.name)}${x.path}`, copyWhat || tr("주소")),
      el("button", { type: "button", class: "btn ghost", "data-mut": "", title: isProxy ? tr("캐시에서 빼기") : tr("삭제"), "aria-label": `${label} ${isProxy ? tr("캐시에서 빼기") : tr("삭제")}`, onclick: () => askDelete(r, x, label) }, icon("x", "width:14px;height:14px"))));
  const conf = S.ui.del && S.ui.del.repo === r.name ? el("div", { class: "confirm" },
    S.ui.del.tag ? (isProxy ? tr("{name} 태그를 캐시에서 빼요. 다음 요청 때 원격에서 다시 받아요.", { name: S.ui.del.name }) : tr("{name} 태그를 지워요. 이 태그로 받던 pull은 실패해요. 매니페스트와 레이어는 다이제스트로 남아요.", { name: S.ui.del.name }))
      : isProxy ? tr("{name} 파일을 캐시에서 빼요. 다음 요청 때 원격에서 다시 받아요.", { name: S.ui.del.name }) : tr("{name} 파일을 지워요. 이 파일에 기대던 빌드는 실패해요. 되돌릴 수 없어요.", { name: S.ui.del.name }),
    el("div", { class: "inline", style: "margin-top:8px" },
      el("button", { type: "button", class: "btn danger solid", "data-mut": "", onclick: (e) => act(e.currentTarget, () => send("assets.delete", { repo: r.name, path: S.ui.del.path }), isProxy ? tr("캐시에서 뺐어요.") : S.ui.del.tag ? tr("태그를 지웠어요.") : tr("파일을 지웠어요.")).then(() => { S.ui.del = null; renderSide(); }) }, isProxy ? tr("캐시에서 빼기") : tr("지우기")),
      el("button", { type: "button", class: "btn", onclick: () => { S.ui.del = null; renderSide(); } }, tr("취소")))) : null;
  const empty = el("div", { class: "empty" }, el("img", { class: "art", src: "brand/empty.webp", alt: "" }), el("b", {}, isProxy ? tr("아직 캐시한 파일이 없어요") : tr("아직 파일이 없어요")),
    isProxy ? tr("클라이언트가 이 저장소로 받으면 여기에 쌓여요.") : UPLOADABLE.includes(r.format) ? tr("올리기 탭이나 파일 등록 메뉴에서 파일을 넣을 수 있어요.") : tr("클라이언트 설정 탭의 명령으로 배포하면 여기에 나와요."));
  if (!data.entries.length) return sec(null, crumb, empty);
  // 이미지 폴더(_tags가 있는 곳)에서는 태그를 먼저 보여주고, 다이제스트로 저장한 내용은 아래에 둬요.
  const image = r.format === "docker" && data.entries.some((x) => x.dir && x.name === "_tags") ? prefix.replace(/\/$/, "") : null;
  if (image) {
    const tags = listing(r, prefix + "_tags/");
    const pull = (t) => `docker pull ${regHost()}/${r.name}/${image}:${t}`;
    const tagRows = !tags ? el("p", { class: "note" }, S.ui.loading?.[r.name + "\u0000" + prefix + "_tags/"] === "failed" ? tr("태그를 받지 못했어요. 태그 폴더를 열어 보세요.") : tr("태그를 받는 중이에요."))
      : tags.entries.filter((x) => !x.dir).map((x) => fileRow({ ...x, tag: true }, `${image}:${x.name}`, `${originText(x)}, ${fmtAgo(x.at)}`, pull(x.name), tr("pull 명령")));
    return [
      sec(null, crumb, conf),
      sec(tr("이미지 {image}", { image }), el("div", { class: "files" }, tagRows),
        tags && !tags.entries.length ? el("p", { class: "note" }, tr("태그가 없어요. 다이제스트로만 받을 수 있어요.")) : null),
      sec(tr("저장한 내용"), el("div", { class: "files" }, data.entries.filter((x) => x.name !== "_tags").map((x) => fileRow(x, shownName(r, x.name)))),
        el("p", { class: "note" }, tr("레이어와 매니페스트는 내용의 sha256으로 저장해요. 같은 레이어는 이미지가 달라도 한 번만 저장돼요."))),
    ];
  }
  return sec(null, crumb, conf, el("div", { class: "files" }, data.entries.map((x) => fileRow(x, shownName(r, x.name)))),
    r.format === "docker" && !prefix ? el("p", { class: "note" }, tr("폴더가 이미지 이름이에요. 이미지 폴더를 열면 태그가 나와요.")) : null);
}
const originText = (x) => x.origin === "proxy" ? tr("원격에서 받음") : x.origin === "import" ? (x.by ? tr("{user} 반입", { user: x.by }) : trx("반입|출처")) : (x.by ? tr("{user} 업로드", { user: x.by }) : trx("업로드|출처"));
function askDelete(r, x, label) { S.ui.del = { repo: r.name, path: x.path, name: label || x.name, tag: !!x.tag }; renderSide(); }

function repoUpload(r) {
  return sec(null,
    el("p", { class: "note", style: "margin:0 0 12px" }, tr("파일 등록 화면에 파일을 놓으면 종류를 알아보고 넣을 곳을 정해 줘요.")),
    el("button", { type: "button", class: "btn primary", "data-mut": "", onclick: () => { S.ui.regRepo = r.name; go("#/imports"); } }, tr("{repo}에 파일 등록", { repo: r.name })));
}
/* 업로드 응답의 상태 코드를 한국어로 바꿔요. 401이면 로그인이 끝난 거라 로그인 화면으로 가요. */
const UPLOAD_ERR = {
  400: "이 형식의 룰에 맞지 않는 경로나 파일이에요.",
  403: "이 저장소에 올릴 권한이 없어요.",
  404: "저장소를 찾지 못했어요.",
  405: "이 저장소에는 파일을 올릴 수 없어요.",
  409: "같은 릴리스가 이미 있어서 다시 올릴 수 없어요.",
  413: "파일이 너무 커요.",
  503: "서버가 멈추는 중이라 올리지 못했어요.",
};
function xhrSend(method, url, body, onProgress) {
  return new Promise((res, rej) => {
    const x = new XMLHttpRequest(); x.open(method, url);
    x.setRequestHeader("X-Requested-With", "goatgan");
    x.upload.onprogress = (e) => e.lengthComputable && onProgress && onProgress(e.loaded / e.total);
    x.onload = () => {
      if (x.status < 300) { try { return res(x.responseText ? JSON.parse(x.responseText) : null); } catch { return res(null); } }
      if (x.status === 401) { signedOut("expired"); return rej(null); }
      // PUT은 403, 관리 API는 409로 비활성 저장소를 거절해요.
      const message = /is disabled/.test(x.responseText) ? tr("비활성 저장소라서 올리지 못했어요. 저장소 설정에서 다시 활성화해 주세요.") : UPLOAD_ERR[x.status] && tr(UPLOAD_ERR[x.status]);
      rej({ status: x.status, text: x.responseText, message: message || tr("올리지 못했어요. 서버 응답 {status}", { status: x.status }) });
    };
    x.onerror = () => rej({ message: tr("네트워크 오류로 올리지 못했어요.") });
    x.send(body);
  });
}

function repoCache(r) {
  const k = `cache.${r.name}.`;
  const job = [...S.jobs.values()].filter((j) => j.repo === r.name && j.name === "cache.invalidate").pop();
  const running = job && job.state === "running";
  return [
    sec(tr("캐시 만료시키기"),
      field(tr("경로"), input(k + "prefix", { placeholder: tr("비워 두면 저장소 전체"), spellcheck: "false" }), tr("이 경로로 시작하는 파일의 만료 시각을 지금으로 바꿔요. 파일은 지우지 않아요.")),
      S.ui.count && S.ui.count.repo === r.name ? el("div", { class: "confirm info" },
        tr("{prefix}에서 {count}개를 만료시켜요. 다음 요청 때 원격에서 다시 받아요.", { ...cnt(S.ui.count.assets), prefix: S.ui.count.prefix || tr("저장소 전체") }),
        el("div", { class: "inline", style: "margin-top:8px" },
          el("button", { type: "button", class: "btn primary", "data-mut": "", onclick: (e) => act(e.currentTarget, () => send("cache.invalidate", { repo: r.name, prefix: S.ui.count.prefix })).then(() => { S.ui.count = null; renderSide(); }) }, tr("만료시키기")),
          el("button", { type: "button", class: "btn", onclick: () => { S.ui.count = null; renderSide(); } }, tr("취소"))))
        : el("button", { type: "button", class: "btn", "data-mut": "", disabled: running, onclick: (e) => act(e.currentTarget, () => send("cache.count", { repo: r.name, prefix: (S.draft[k + "prefix"] || "").trim() })).then((d) => { if (d) { S.ui.count = { repo: r.name, prefix: (S.draft[k + "prefix"] || "").trim(), assets: d.assets }; renderSide(); } }) }, tr("대상 세기")),
      running ? el("div", { style: "margin-top:12px;font-size:13px" }, tr("{total}개 중 {done}개를 만료시켰어요.", { total: fmtN(job.total), done: fmtN(job.done) }), el("div", { class: "progress" }, el("i", { style: `width:${pct(job.done, job.total)}%` })),
        el("button", { type: "button", class: "btn", style: "margin-top:8px", "data-mut": "", onclick: (e) => act(e.currentTarget, () => send("jobs.cancel", { jobId: job.id })) }, tr("멈추기"))) : null),
    sec(tr("네거티브 캐시"),
      el("p", { class: "note", style: "margin:0 0 10px" }, tr("원격에 없다고 기억해 둔 경로가 {count}개 있어요. 원격에 방금 올라온 파일을 받아야 하면 비워요.", cnt(r.cache.negative))),
      el("button", { type: "button", class: "btn", "data-mut": "", disabled: !r.cache.negative, onclick: (e) => act(e.currentTarget, () => send("negativeCache.clear", { repo: r.name }), (d) => tr("네거티브 캐시 {count}개를 비웠어요.", cnt(d.removed))) }, tr("비우기"))),
  ];
}

/* ---------- 정리 정책 (architecture.md 10.1) ----------
 * 정책은 repo.update의 settings.cleanup에 저장해요. 미리보기(cleanup.preview)로 지울 파일을 먼저 보여주고,
 * 한 번 더 눌러야 정리(cleanup.run)를 작업으로 시작해요. 캐시 만료와 같은 흐름이에요.
 * hosted는 원본이라 maven2 스냅숏 개수만 정할 수 있어요. group은 파일이 없어서 탭이 없어요. */
const cleanupAllowed = (r) => r.kind === "proxy" || (r.kind === "hosted" && r.format === "maven2");
const EVERY = [["", "손으로만"], ["6h", "6시간마다"], ["12h", "12시간마다"], ["24h", "하루마다"], ["168h", "일주일마다"], ["custom", "직접 적기"]];
const everyText = (e) => { const x = EVERY.find(([v]) => v === e && v && v !== "custom"); return x ? tr(x[1]) : tr("{every}마다", { every: e }); };
/* 저장한 정책을 서버와 같은 모양으로 맞춰요. 0이나 빈 값은 규칙을 끈 거라 빼요. */
function normPolicy(p) {
  const o = {};
  if (Number(p?.unusedDays) > 0) o.unusedDays = Number(p.unusedDays);
  if (Number(p?.keepSnapshots) > 0) o.keepSnapshots = Number(p.keepSnapshots);
  if ((p?.maxSize || "").trim()) o.maxSize = p.maxSize.trim();
  if ((p?.every || "").trim()) o.every = p.every.trim();
  return o;
}
/* 24h, 1h30m, 45s 같은 간격을 초로 바꿔요(서버의 parse_duration과 같은 단위). 못 읽으면 null이에요. */
function parseDur(t) {
  const m = String(t || "").trim().match(/^(?:\d+(?:ms|h|m|s))+$/);
  if (!m) return null;
  let sec = 0;
  for (const [, n, u] of t.trim().matchAll(/(\d+)(ms|h|m|s)/g)) sec += Number(n) * { ms: 0.001, h: 3600, m: 60, s: 1 }[u];
  return sec;
}
/* 주기 실행이 다음에 언제 도는지예요. 마지막 정리(손으로 한 것 포함)는 감사 기록에서 읽어요. 지금 돌 차례면 0이에요. */
function cleanupDueIn(r, every) {
  const sec = parseDur(every);
  if (!sec) return null;
  const last = S.audit.filter((a) => a.action === "cleanup.run" && a.target === r.name).pop();
  return last ? Math.max(0, last.at + sec - nowSec()) : 0;
}
const samePolicy = (a, b) => JSON.stringify(normPolicy(a)) === JSON.stringify(normPolicy(b));
const hasRule = (p) => !!(p.unusedDays || p.keepSnapshots || p.maxSize);
/* 입력 칸의 값으로 정책을 만들어요. 숫자 칸이 틀리면 { err }예요. */
function cleanupForm(r) {
  const k = `cl.${r.name}.`, saved = r.settings.cleanup || {};
  const preset = EVERY.some(([v]) => v === (saved.every || "") && v !== "custom") ? saved.every || "" : "custom";
  const every = draft(k + "every", preset);
  const raw = {
    unusedDays: r.kind === "proxy" ? draft(k + "unused", saved.unusedDays ? String(saved.unusedDays) : "") : "",
    keepSnapshots: r.format === "maven2" ? draft(k + "keep", saved.keepSnapshots ? String(saved.keepSnapshots) : "") : "",
    maxSize: r.kind === "proxy" ? draft(k + "max", saved.maxSize || "") : "",
    every: every === "custom" ? draft(k + "everyCustom", saved.every || "") : every,
  };
  for (const [f, label] of [["unusedDays", tr("쓰지 않은 기간")], ["keepSnapshots", tr("남길 스냅숏 빌드 수")]]) {
    const v = String(raw[f]).trim();
    if (v && !/^\d+$/.test(v)) return { k, err: tr("{label}은 0 이상의 정수로 적어 주세요.", { label }) };
  }
  return { k, policy: normPolicy(raw) };
}
const lastJob = (name, pred) => [...S.jobs.values()].filter((j) => j.name === name && pred(j)).sort((a, b) => a.id - b.id).pop();
const tallyText = (t) => tr("{count}개, {size}", { ...cnt(t.files), size: fmtBytes(t.bytes) });
const RULE_LABEL = [["unused", "오래 받지 않음"], ["snapshots", "오래된 스냅숏 빌드"], ["maxSize", "최대 용량 넘음"]];

function repoCleanup(r) {
  const { k, policy, err } = cleanupForm(r);
  const saved = normPolicy(r.settings.cleanup);
  const dirty = !err && !samePolicy(policy, saved);
  const job = lastJob("cleanup.run", (j) => j.repo === r.name);
  const running = job && job.state === "running";
  const last = S.audit.filter((a) => a.action === "cleanup.run" && a.target === r.name).pop();
  // 미리 본 뒤 칸을 바꾸면 그 결과는 더 맞지 않아요.
  let plan = S.ui.clPlan && S.ui.clPlan.repo === r.name ? S.ui.clPlan : null;
  if (plan && (err || !samePolicy(plan.policy, policy))) { plan = null; S.ui.clPlan = null; }
  let saving = S.ui.clSave && S.ui.clSave.repo === r.name ? S.ui.clSave : null;
  if (saving && (err || !samePolicy(saving.policy, policy))) { saving = null; S.ui.clSave = null; }
  const proxy = r.kind === "proxy", maven = r.format === "maven2";
  const every = draft(k + "every");

  const form = sec(tr("정리 정책"),
    el("p", { class: "note", style: "margin:0 0 12px" }, proxy
      ? tr("파일이 어느 규칙에든 걸리면 캐시에서 지워요. 지운 파일은 다음 요청 때 원격에서 다시 받아요. 0이나 빈 칸은 그 규칙을 꺼요.")
      : tr("hosted 파일은 원본이라 스냅숏 빌드만 정리해요. 릴리스와 비고유 스냅숏(-SNAPSHOT.jar)은 지우지 않아요.")),
    proxy ? el("div", { class: "inline", style: "align-items:flex-start" },
      field(tr("쓰지 않은 기간(일)"), input(k + "unused", { type: "number", min: "0", placeholder: tr("끔"), inputmode: "numeric" }, r.settings.cleanup?.unusedDays ? String(r.settings.cleanup.unusedDays) : ""), tr("이 기간 동안 아무도 받지 않은 파일")),
      field(tr("최대 용량"), input(k + "max", { placeholder: tr("끔. 예: 200G"), spellcheck: "false" }, r.settings.cleanup?.maxSize || ""), tr("넘으면 오래 안 받은 것부터"))) : null,
    maven ? field(tr("스냅숏 빌드 남기기"), input(k + "keep", { type: "number", min: "0", placeholder: tr("끔"), inputmode: "numeric", style: "max-width:160px" }, r.settings.cleanup?.keepSnapshots ? String(r.settings.cleanup.keepSnapshots) : ""),
      tr("SNAPSHOT 버전마다 최근 빌드를 이 개수만 남겨요. 지운 뒤 maven-metadata.xml을 다시 만들어요.")) : null,
    el("div", { class: "f" }, el("span", {}, tr("주기 실행")),
      select(k + "every", EVERY, every, () => renderSide()),
      every === "custom" ? input(k + "everyCustom", { placeholder: tr("예: 2h, 30m, 48h"), spellcheck: "false", style: "margin-top:6px" }) : null,
      el("small", {}, tr("서버가 이 간격마다 저절로 정리해요(감사 기록의 사용자는 system). 손으로 정리한 것도 마지막 실행으로 쳐요."))),
    err ? el("p", { class: "err" }, err) : null,
    saving ? el("div", { class: "confirm", style: "margin:0 0 10px" },
      tr("저장하면 주기 실행이 바로 이 정책으로 정리해요(아직 정리한 적이 없거나 간격이 지났어요). 지금이면 파일 {count}개, {size}를 지워요.", { ...cnt(saving.data.remove.files), size: fmtBytes(saving.data.remove.bytes) }),
      saving.data.sample.length ? el("ul", { class: "sample mono" }, saving.data.sample.map((p) => el("li", { title: p }, p))) : null,
      el("div", { class: "inline", style: "margin-top:8px" },
        el("button", { type: "button", class: "btn danger solid", "data-mut": "", onclick: (e) => saveCleanup(e.currentTarget, r, policy, true) }, tr("정책 저장")),
        el("button", { type: "button", class: "btn", onclick: () => { S.ui.clSave = null; renderSide(); } }, tr("취소")))) : null,
    el("div", { class: "inline" },
      saving ? null : el("button", { type: "button", class: "btn primary", "data-mut": "", disabled: !!err || !dirty || !hasRule(policy), onclick: (e) => saveCleanup(e.currentTarget, r, policy) }, tr("정책 저장")),
      dirty ? el("button", { type: "button", class: "btn", onclick: () => { clearDraft(k); S.ui.clPlan = null; renderSide(); } }, tr("되돌리기")) : null,
      r.settings.cleanup ? el("button", { type: "button", class: "btn ghost", "data-mut": "", style: "margin-left:auto", onclick: (e) => saveCleanup(e.currentTarget, r, null) }, tr("정책 지우기")) : null),
    !err && dirty && !hasRule(policy) ? el("p", { class: "note" }, r.settings.cleanup ? tr("규칙을 모두 껐어요. 정책을 없애려면 '정책 지우기'를 눌러요.") : tr("규칙을 하나 이상 정하면 저장할 수 있어요.")) : null,
    el("p", { class: "note" }, r.settings.cleanup
      ? tr("저장한 정책: {policy}.", { policy: policyText(saved, r) }) + " " + (last ? tr("마지막 정리는 {ago}, {user}.", { ago: fmtAgo(last.at), user: last.username }) : tr("아직 정리한 적이 없어요.")) + nextText(r, saved)
      : tr("저장한 정책이 없어요. 저장하지 않고 미리 보거나 한 번만 정리할 수도 있어요.")));

  const canPreview = !err && hasRule(policy) && !running;
  const preview = sec(tr("미리 보고 정리하기"),
    plan ? planBox(r, plan) : [
      el("p", { class: "note", style: "margin:0 0 10px" }, dirty ? tr("저장하지 않은 지금 칸의 정책으로 미리 봐요. 아무것도 지우지 않아요.") : tr("지울 파일 수와 용량을 먼저 세어 보여줘요. 아무것도 지우지 않아요.")),
      el("button", { type: "button", class: "btn", "data-mut": "", disabled: !canPreview, onclick: (e) => previewCleanup(e.currentTarget, r, policy, dirty) }, tr("미리 보기")),
    ],
    running ? el("div", { style: "margin-top:12px;font-size:13px" }, job.total ? tr("{total}개 중 {done}개를 정리했어요.", { total: fmtN(job.total), done: fmtN(job.done) }) : tr("지울 파일을 고르는 중이에요."),
      el("div", { class: "progress" }, el("i", { style: `width:${pct(job.done, job.total)}%` })),
      el("button", { type: "button", class: "btn", style: "margin-top:8px", "data-mut": "", onclick: (e) => act(e.currentTarget, () => send("jobs.cancel", { jobId: job.id })) }, tr("멈추기"))) : null);

  const result = job && !running ? sec(tr("마지막 정리 결과"), cleanupResult(job)) : null;
  return [form, preview, result];
}
function nextText(r, p) {
  const due = p.every ? cleanupDueIn(r, p.every) : null;
  if (due == null) return "";
  return " " + (due === 0 ? tr("다음 주기 정리가 곧 돌아요.") : tr("다음 주기 정리는 {ago}예요.", { ago: fmtAgo(nowSec() + due) }));
}
function policyText(p, r) {
  const parts = [];
  if (p.unusedDays) parts.push(tr("{count}일 동안 안 받은 파일", cnt(p.unusedDays)));
  if (p.keepSnapshots) parts.push(tr("스냅숏 빌드 {count}개만 남기기", cnt(p.keepSnapshots)));
  if (p.maxSize) parts.push(tr("{size} 넘으면 줄이기", { size: p.maxSize }));
  parts.push(p.every ? everyText(p.every) : tr("손으로만"));
  return parts.join(", ");
}
function planBox(r, plan) {
  const d = plan.data;
  const rules = RULE_LABEL.filter(([key]) => d[key]?.files);
  const more = d.remove.files - d.sample.length;
  if (!d.remove.files) return el("div", { class: "confirm info" }, tr("지금은 지울 파일이 없어요. 저장소에는 파일 {tally}가 있어요.", { tally: tallyText(d.stored) }),
    el("div", { class: "inline", style: "margin-top:8px" }, el("button", { type: "button", class: "btn", onclick: () => { S.ui.clPlan = null; renderSide(); } }, tr("닫기"))));
  return el("div", { class: "confirm" },
    el("div", {}, tr("파일 {count}개({size}) 중", { ...cnt(d.stored.files), size: fmtBytes(d.stored.bytes) }), " ", el("b", {}, tallyText(d.remove)), tr("를 지워요.")),
    rules.length ? el("dl", { class: "props", style: "margin-top:8px;row-gap:4px" }, rules.flatMap(([key, label]) => [el("dt", {}, tr(label)), el("dd", {}, tallyText(d[key]))])) : null,
    el("ul", { class: "sample mono" }, d.sample.map((p) => el("li", { title: p }, p))),
    more > 0 ? el("p", { class: "note", style: "margin:2px 0 0" }, tr("이 밖에 {count}개가 더 있어요.", cnt(more))) : null,
    el("p", { class: "note" }, r.kind === "proxy" ? tr("캐시에서만 지워서 다음 요청 때 원격에서 다시 받아요. 외부망이 끊겨 있으면 다시 받을 수 없어요.") : tr("지운 스냅숏 빌드는 되돌릴 수 없어요. 그 빌드 번호를 고정해 받던 빌드는 실패해요."),
      plan.dirty ? " " + tr("저장하지 않은 정책이라 이번 한 번만 이 정책으로 정리해요.") : ""),
    el("div", { class: "inline", style: "margin-top:8px" },
      el("button", { type: "button", class: "btn danger solid", "data-mut": "", onclick: (e) => runCleanup(e.currentTarget, r, plan) }, tr("정리하기")),
      el("button", { type: "button", class: "btn", onclick: () => { S.ui.clPlan = null; renderSide(); } }, tr("취소"))));
}
function cleanupResult(j) {
  const r = j.result || {};
  if (j.state === "failed") return el("p", { class: "note", style: "margin:0;color:var(--bad)" }, tr("{ago}에 실패했어요. 서버 로그를 확인해 주세요.", { ago: fmtAgo(j.finishedAt || j.startedAt) }));
  return [el("dl", { class: "props" },
    el("dt", {}, tr("언제")), el("dd", {}, `${fmtAgo(j.finishedAt || j.startedAt)}, ${j.by}${j.state === "cancelled" || r.cancelled ? tr(", 도중에 멈춤") : ""}`),
    el("dt", {}, tr("정리한 파일")), el("dd", {}, tr("{count}개, {size}", { ...cnt(r.removed || 0), size: fmtBytes(r.bytes || 0) })),
    ...RULE_LABEL.filter(([key]) => r[key]?.files).flatMap(([key, label]) => [el("dt", {}, tr(label)), el("dd", {}, tallyText(r[key]))]),
    r.skipped ? [el("dt", {}, tr("남긴 파일")), el("dd", {}, tr("{count}개. 미리 본 뒤에 다시 받았거나 바뀐 파일이에요.", cnt(r.skipped)))] : null)];
}
/* 정책 저장. repo.update는 설정을 통째로 바꾸니 지금 설정을 그대로 담아 보내요.
 * 원격 비밀번호는 비워 보내면 서버가 기존 값을 지켜요(문서 4.4). */
function currentSettings(r) {
  const s = r.settings, o = { visibility: visibilityOf(s) };
  if (s.ruleOverrides) o.ruleOverrides = s.ruleOverrides;
  if (r.kind === "proxy") o.proxy = { url: s.proxy.url, username: s.proxy.username || "", password: "" };
  if (r.kind === "group") o.group = { members: s.group.members };
  return o;
}
/* 주기 실행이 있는 정책은 저장하자마자 돌 수 있어요(한 번도 안 돌았거나 간격이 지났으면 바로, architecture.md 10.1).
 * 그래서 지울 파일이 있으면 먼저 보여주고 한 번 더 눌러야 저장해요. */
async function saveCleanup(btn, r, policy, confirmed) {
  if (policy?.every && !confirmed && cleanupDueIn(r, policy.every) === 0) {
    const d = await act(btn, () => send("cleanup.preview", { repo: r.name, policy }));
    if (!d) return;
    if (d.remove.files) { S.ui.clSave = { repo: r.name, policy, data: d }; renderSide(); return; }
  }
  S.ui.clSave = null;
  const s = currentSettings(r);
  if (policy) s.cleanup = policy;
  const ok = await act(btn, () => send("repo.update", { name: r.name, settings: s }), policy ? tr("정리 정책을 저장했어요.") : tr("정리 정책을 지웠어요. 주기 정리도 멈춰요."));
  if (ok) { clearDraft(`cl.${r.name}.`); renderSide(); }
}
async function previewCleanup(btn, r, policy, dirty) {
  const d = await act(btn, () => send("cleanup.preview", { repo: r.name, policy }));
  if (d) { S.ui.clPlan = { repo: r.name, policy, dirty, data: d }; renderSide(); }
}
async function runCleanup(btn, r, plan) {
  const ok = await act(btn, () => send("cleanup.run", { repo: r.name, policy: plan.policy }), tr("정리를 시작했어요. 파일 등록 메뉴의 작업 목록에서도 진행을 볼 수 있어요."));
  if (ok) { S.ui.clPlan = null; renderSide(); }
}

const PERM_LABEL = { read: "읽기", write: "쓰기", admin: "관리" };
function effective(u, repo) {
  if (everyRepo(u.role)) return [u.role === "admin" ? "admin" : "write", tr("역할이 {role}", { role: u.role })];
  const p = u.perms.find((x) => x.repo === repo);
  if (p) return [p.perm, tr("직접 줌")];
  return [u.role === "deployer" ? "write" : "read", tr("역할이 {role}", { role: u.role })];
}
function repoPerms(r) {
  const k = `perm.${r.name}.`;
  const users = [...S.users.values()];
  const explicit = users.filter((u) => u.perms.some((p) => p.repo === r.name));
  const rows = users.map((u) => {
    const [perm, why] = effective(u, r.name);
    const direct = u.perms.some((p) => p.repo === r.name);
    return el("div", { class: "ev", style: "grid-template-columns:20px 1fr auto auto;align-items:center" },
      el("span", { class: "av" }, u.username.slice(0, 2)),
      el("span", {}, el("a", { href: `#/users/${encodeURIComponent(u.username)}` }, u.username), el("br"), el("small", { class: "muted" }, why)),
      el("span", {}, tr(PERM_LABEL[perm])),
      direct ? el("button", { type: "button", class: "btn ghost", "data-mut": "", onclick: (e) => act(e.currentTarget, () => send("perms.revoke", { username: u.username, repo: r.name }), tr("{user}에게 따로 준 권한을 뺐어요.", { user: u.username })) }, tr("빼기")) : el("span"));
  });
  const candidates = users.filter((u) => !everyRepo(u.role));
  return [
    sec(tr("사용자별 권한"), rows, el("p", { class: "note" }, r.settings.anonymousRead ? tr("로그인하지 않아도 읽을 수 있어요.") : tr("로그인해야 읽을 수 있어요."), " " + tr("역할에서 오는 권한은 사용자 화면에서 바꿔요."))),
    sec(tr("권한 따로 주기"),
      candidates.length ? [
        el("div", { class: "inline" },
          select(k + "user", candidates.map((u) => [u.username, u.username]), candidates[0].username),
          select(k + "perm", [["read", tr("읽기")], ["write", tr("쓰기")], ["admin", tr("관리")]], "write"),
          el("button", { type: "button", class: "btn", "data-mut": "", onclick: (e) => { const u = draft(k + "user"), p = draft(k + "perm"); act(e.currentTarget, () => send("perms.set", { username: u, repo: r.name, perm: p }), tr("{user}에게 {perm} 권한을 줬어요.", { user: u, perm: tr(PERM_LABEL[p]) })); } }, tr("주기"))),
        el("p", { class: "note" }, tr("토큰으로 접속하면 이 권한과 토큰 범위 중 좁은 쪽이 적용돼요.")),
      ] : el("p", { class: "note" }, tr("권한을 따로 줄 수 있는 사용자가 없어요."))),
  ];
}

function repoSettings(r) {
  const k = `set.${r.name}.`;
  const s = r.settings;
  const parts = [];
  if (r.kind === "proxy") {
    parts.push(field(tr("원격 주소"), input(k + "url", { spellcheck: "false" }, s.proxy.url)));
    parts.push(el("div", { class: "inline" }, field(tr("원격 계정"), input(k + "user", { autocomplete: "off" }, s.proxy.username || ""), tr("원격이 로그인을 요구할 때만")), field(tr("비밀번호"), input(k + "pw", { type: "password", autocomplete: "new-password", placeholder: tr("바꿀 때만 입력") }))));
  }
  if (r.kind === "group") {
    const members = draft(k + "members", s.group.members.slice());
    const cands = [...S.repos.values()].filter((x) => x.format === r.format && x.kind !== "group" && !members.includes(x.name));
    const mv = (i, d) => { const m = members.slice(); [m[i], m[i + d]] = [m[i + d], m[i]]; S.draft[k + "members"] = m; renderSide(); };
    parts.push(el("div", { class: "f" }, el("span", {}, tr("멤버")), el("small", {}, tr("위에서부터 차례로 찾고, 메타데이터는 모두 합쳐요.")),
      el("ol", { class: "members" }, members.map((m, i) => el("li", {}, el("span", {}, m),
        el("button", { type: "button", class: "btn ghost", disabled: i === 0, "aria-label": tr("{name} 위로", { name: m }), onclick: () => mv(i, -1) }, tr("위로")),
        el("button", { type: "button", class: "btn ghost", disabled: i === members.length - 1, "aria-label": tr("{name} 아래로", { name: m }), onclick: () => mv(i, 1) }, tr("아래로")),
        el("button", { type: "button", class: "btn ghost", "aria-label": tr("{name} 빼기", { name: m }), onclick: () => { S.draft[k + "members"] = members.filter((x) => x !== m); renderSide(); } }, tr("빼기"))))),
      cands.length ? el("div", { class: "inline" }, cands.map((c) => el("button", { type: "button", class: "btn", onclick: () => { S.draft[k + "members"] = members.concat(c.name); renderSide(); } }, icon("plus"), c.name))) : null));
  }
  parts.push(field(tr("공개 범위"), select(k + "vis", VISIBILITY, visibilityOf(s)), tr(VIS_HINT)));
  if (r.kind === "hosted" && r.format === "maven2") parts.push(checkbox(k + "redeploy", tr("같은 릴리스 버전을 다시 올릴 수 있게 하기"), s.ruleOverrides?.release?.write?.redeploy === "allow"));
  const ro = { ...(s.ruleOverrides || {}) }; if (ro.release?.write?.redeploy) { delete ro.release; }
  parts.push(field(tr("룰 덮어쓰기"), textarea(k + "rules", Object.keys(ro).length ? JSON.stringify(ro, null, 2) : ""), tr("형식 룰을 이 저장소에서만 바꿔요. 룰 id를 키로 쓰는 JSON이에요.")));
  if (S.ui.ruleErr) parts.push(el("p", { class: "err" }, S.ui.ruleErr));
  parts.push(el("div", { class: "inline" },
    el("button", { type: "button", class: "btn primary", "data-mut": "", onclick: (e) => saveRepo(e.currentTarget, r, k) }, tr("설정 저장")),
    el("button", { type: "button", class: "btn", onclick: () => { clearDraft(k); S.ui.ruleErr = null; renderSide(); } }, tr("되돌리기"))));

  const delK = `del.${r.name}`;
  const typed = draft(delK, "");
  const groups = [...S.repos.values()].filter((g) => g.settings.group?.members.includes(r.name));
  const lone = groups.filter((g) => g.settings.group.members.length === 1).map((g) => g.name);
  const detach = !!draft(delK + ".detach", false);
  const danger = sec(tr("저장소 삭제"),
    el("p", { class: "note", style: "margin:0 0 10px" }, r.kind === "group" ? tr("group만 지워요. 멤버 저장소와 파일은 그대로예요.") : tr("파일 {count}개, {size}가 함께 지워져요. 되돌릴 수 없어요.", { ...cnt(r.cache.assets), size: fmtBytes(r.cache.bytes) })),
    r.configured ? el("p", { class: "err" }, tr("설정 파일의 repositories에 있는 저장소예요. 설정 파일에서도 빼지 않으면 서버를 다시 시작할 때 빈 저장소로 다시 만들어져요.")) : null,
    lone.length ? el("p", { class: "err" }, tr("{groups} group의 유일한 멤버라서 지울 수 없어요. 그 group에 다른 멤버를 넣거나 group을 먼저 지워 주세요.", { groups: lone.join(", ") }))
      : groups.length ? checkbox(delK + ".detach", tr("{groups} group에서 빼고 지우기", { groups: groups.map((g) => g.name).join(", ") }), false) : null,
    field(tr("지우려면 {name}을 그대로 적어 주세요", { name: r.name }), input(delK, { autocomplete: "off", spellcheck: "false" })),
    el("button", { type: "button", class: "btn danger solid", "data-mut": "", disabled: typed !== r.name || lone.length > 0 || (groups.length > 0 && !detach), onclick: (e) => act(e.currentTarget, () => send("repo.delete", { name: r.name, detach }), tr("{name} 저장소를 지웠어요.", { name: r.name })) }, tr("저장소 삭제")));
  return [sec(null, parts), repoState(r), danger];
}
/* 비활성화는 되돌릴 수 있지만 바로 클라이언트가 실패하니 한 번 더 눌러요. 설정 저장과 따로 repo.setActive를 보내요. */
function repoState(r) {
  const set = (active, done) => async (e) => {
    const ok = await act(e.currentTarget, () => send("repo.setActive", { name: r.name, active }), done);
    if (ok) { S.ui.disableAsk = null; renderSide(); }
  };
  const asking = S.ui.disableAsk === r.name;
  return sec(tr("저장소 상태"),
    el("p", { class: "note", style: "margin:0 0 10px" }, r.active
      ? tr("비활성화하면 모든 요청을 거절하고 group에서도 읽지 않아요. 반입, 번들, 정리도 멈춰요. 설정과 파일은 그대로 남아요.")
      : tr("비활성 상태예요. 활성화하면 지금 설정 그대로 다시 응답해요.")),
    !r.active ? el("button", { type: "button", class: "btn primary", "data-mut": "", onclick: set(true, tr("{name} 저장소를 활성화했어요.", { name: r.name })) }, tr("다시 활성화"))
      : asking ? el("div", { class: "inline" },
        el("button", { type: "button", class: "btn danger solid", "data-mut": "", onclick: set(false, tr("{name} 저장소를 비활성화했어요.", { name: r.name })) }, tr("비활성화하기")),
        el("button", { type: "button", class: "btn", onclick: () => { S.ui.disableAsk = null; renderSide(); } }, tr("취소")))
        : el("button", { type: "button", class: "btn danger", "data-mut": "", onclick: () => { S.ui.disableAsk = r.name; renderSide(); } }, tr("비활성화")));
}
async function saveRepo(btn, r, k) {
  let ro = {};
  const raw = (S.draft[k + "rules"] ?? (() => { const x = { ...(r.settings.ruleOverrides || {}) }; delete x.release; return Object.keys(x).length ? JSON.stringify(x) : ""; })()).trim();
  if (raw) { try { ro = JSON.parse(raw); S.ui.ruleErr = null; } catch (e) { S.ui.ruleErr = tr("JSON을 읽지 못했어요. {error}", { error: e.message }); renderSide(); return; } }
  const redeploy = k + "redeploy" in S.draft ? S.draft[k + "redeploy"] : r.settings.ruleOverrides?.release?.write?.redeploy === "allow";
  if (r.kind === "hosted" && r.format === "maven2" && redeploy) ro.release = { write: { redeploy: "allow" } };
  const s = { visibility: S.draft[k + "vis"] ?? visibilityOf(r.settings) };
  if (Object.keys(ro).length) s.ruleOverrides = ro;
  if (r.kind === "proxy") s.proxy = { url: (S.draft[k + "url"] ?? r.settings.proxy.url).trim(), username: (S.draft[k + "user"] ?? r.settings.proxy.username ?? "").trim(), password: S.draft[k + "pw"] || "" };
  if (r.kind === "group") s.group = { members: S.draft[k + "members"] ?? r.settings.group.members };
  // repo.update는 설정을 통째로 바꿔요. 이 탭에 없는 설정(정리 정책, Docker 도메인, 소개 페이지)은 그대로 보내요.
  if (r.settings.cleanup) s.cleanup = r.settings.cleanup;
  if (r.settings.docker) s.docker = r.settings.docker;
  if (r.settings.page) s.page = r.settings.page;
  const ok = await act(btn, () => send("repo.update", { name: r.name, settings: s }), tr("설정을 저장했어요."));
  if (ok) { clearDraft(k); renderSide(); }
}

function repoClient(r) {
  const url = repoUrl(r.name);
  const snips = [];
  if (r.format === "maven2") {
    if (r.kind !== "hosted") snips.push([tr("이 저장소로 의존성 받기"), "~/.m2/settings.xml", `<settings>
  <mirrors>
    <mirror>
      <id>goatgan</id>
      <mirrorOf>*</mirrorOf>
      <url>${url}</url>
    </mirror>
  </mirrors>${r.settings.anonymousRead ? "" : `
  <servers>
    <server>
      <id>goatgan</id>
      <username>${tr("사용자 이름")}</username>
      <password>${tr("goatgan_ 토큰")}</password>
    </server>
  </servers>`}
</settings>`]);
    if (r.kind === "hosted") snips.push([tr("이 저장소에 배포하기"), "pom.xml", `<distributionManagement>
  <${/snapshot/i.test(r.name) ? "snapshotRepository" : "repository"}>
    <id>goatgan</id>
    <url>${url}</url>
  </${/snapshot/i.test(r.name) ? "snapshotRepository" : "repository"}>
</distributionManagement>`], [tr("배포할 때 쓸 계정"), "~/.m2/settings.xml", `<servers>
  <server>
    <id>goatgan</id>
    <username>ci</username>
    <password>${tr("goatgan_ 토큰")}</password>
  </server>
</servers>`]);
    snips.push(["Gradle", "settings.gradle.kts", `dependencyResolutionManagement {
  repositories {
    maven {
      url = uri("${url}")${r.settings.anonymousRead ? "" : `
      credentials {
        username = providers.gradleProperty("goatganUser").get()
        password = providers.gradleProperty("goatganToken").get()
      }`}
    }
  }
}`]);
  } else if (r.format === "npm") {
    snips.push([tr("이 저장소로 받기"), tr("프로젝트의 .npmrc"), `registry=${url}${r.settings.anonymousRead ? "" : `
//${url.slice(url.indexOf("//") + 2)}:_authToken=${tr("goatgan_토큰")}`}`]);
    if (r.kind === "hosted") snips.push([tr("이 저장소에 배포하기"), tr("터미널"), `npm publish --registry ${url}`]);
  } else if (r.format === "nuget") {
    snips.push([tr("패키지 원본 더하기"), tr("터미널"), `dotnet nuget add source ${url}index.json -n goatgan${r.settings.anonymousRead ? "" : ` -u ${trx("사용자|명령")} -p ${tr("goatgan_토큰")} --store-password-in-clear-text`}`]);
    if (r.kind === "hosted") snips.push([tr("이 저장소에 배포하기"), tr("터미널"), `dotnet nuget push ${tr("패키지")}.nupkg -s ${url}index.json -k ${tr("goatgan_토큰")}`]);
  } else if (r.format === "docker") {
    snips.push(...dockerClient(r));
  } else if (r.format === "cargo") {
    snips.push(...cargoClient(r, url));
  } else if (r.format === "skill") {
    snips.push(...skillClient(r, url));
  } else if (r.format === "pypi") {
    snips.push(...pypiClient(r, url));
  } else if (r.format === "go") {
    snips.push(...goClient(r, url));
  } else if (r.format === "helm") {
    snips.push(...helmClient(r, url));
  } else if (r.format === "mcp-registry") {
    snips.push(...mcpRegistryClient(r, url));
  } else {
    snips.push([tr("curl로 올리고 받기"), tr("터미널"), `curl -u ${trx("사용자|명령")}:${tr("goatgan_토큰")} -T agent.msi ${url}tools/agent/agent.msi
curl -u ${trx("사용자|명령")}:${tr("goatgan_토큰")} -O ${url}tools/agent/agent.msi`]);
  }
  return snips.map(([t, where, code, note]) => !code ? sec(t, el("p", { class: "note", style: "margin:0" }, note)) : sec(null, el("div", { class: "snip-h" }, el("span", {}, t, " ", el("span", { class: "muted" }, where)), el("button", { type: "button", class: "btn", onclick: () => copyText(code, tr("설정을 복사했어요."), tr("설정을 복사해 주세요.")) }, icon("copy", "width:14px;height:14px"), tr("복사"))), el("pre", { class: "snip" }, code), note ? el("p", { class: "note" }, note) : null));
}
/* skill 저장소는 저장소마다 MCP 서버예요. 연결 설정은 서버가 만든 mcp.json을 받아 그대로 보여 줘요. */
const mcpConfigs = new Map();
function skillMcpConfig(r) {
  if (!mcpConfigs.has(r.name)) {
    mcpConfigs.set(r.name, null);
    api("GET", `/repository/${encodeURIComponent(r.name)}/mcp.json`).then((res) => {
      mcpConfigs.set(r.name, res.status === 200 ? res.data : { failed: true });
      renderSide();
    });
  }
  return mcpConfigs.get(r.name);
}
function skillClient(r, url) {
  const cfg = skillMcpConfig(r);
  const out = [];
  if (!cfg) out.push([tr("MCP 서버 연결"), "", "", tr("연결 설정을 불러오는 중이에요.")]);
  else if (cfg.failed) out.push([tr("MCP 서버 연결"), "", "", tr("연결 설정을 불러오지 못했어요.")]);
  else out.push([tr("MCP 서버 연결"), ".mcp.json", JSON.stringify(cfg, null, 2), r.settings.anonymousRead
    ? tr("에이전트가 이 저장소의 skill을 찾아 읽어요. 새 버전을 올리면 다음 호출부터 바로 반영돼요.")
    : tr("에이전트가 이 저장소의 skill을 찾아 읽어요. GOATGAN_TOKEN 환경 변수에 이 저장소를 읽을 수 있는 goatgan_ 토큰을 넣어요.")]);
  const mcpUrl = cfg?.mcpServers?.[r.name]?.url || `${url}mcp`;
  out.push(["Claude Code", tr("터미널"), `claude mcp add --transport http ${r.name} ${mcpUrl}${r.settings.anonymousRead ? "" : ` --header "Authorization: Bearer ${tr("goatgan_토큰")}"`}`]);
  if (r.kind === "hosted") out.push([tr("이 저장소에 배포하기"), tr("터미널"), `curl -u ${trx("사용자|명령")}:${tr("goatgan_토큰")} -T pdf-1.0.0.zip ${url}pdf/1.0.0/pdf-1.0.0.zip`,
    tr("경로는 <이름>/<버전>/<이름>-<버전>.zip(또는 .tar.gz)이에요. 올리기 탭에 zip이나 tar.gz를 놓으면 이름과 버전을 SKILL.md에서 읽어 넣어 줘요.")]);
  return out;
}
/* pip, uv는 simple/ 주소를 읽어요. 토큰은 사용자 이름 __token__과 함께 보내요(architecture.md PyPI 절). */
function pypiClient(r, url) {
  const index = `${url}simple/`;
  const auth = !r.settings.anonymousRead;
  const withToken = index.replace("://", `://__token__:${tr("goatgan_토큰")}@`);
  const out = [[tr("이 저장소로 받기"), "pip.conf", `[global]\nindex-url = ${auth ? withToken : index}`,
    tr("Linux와 macOS는 ~/.config/pip/pip.conf, Windows는 %APPDATA% 아래 pip/pip.ini예요. 한 번만 쓰려면 pip install --index-url로 줘요.")]];
  out.push(["uv", "pyproject.toml", `[[tool.uv.index]]\nname = "goatgan"\nurl = "${index}"\ndefault = true`,
    auth ? tr("토큰은 환경 변수로 줘요: UV_INDEX_GOATGAN_USERNAME=__token__, UV_INDEX_GOATGAN_PASSWORD=goatgan_ 토큰.") : null]);
  if (r.kind === "hosted") {
    out.push([tr("이 저장소에 배포하기"), "~/.pypirc", `[distutils]\nindex-servers = goatgan\n\n[goatgan]\nrepository = ${url}\nusername = __token__\npassword = ${tr("goatgan_토큰")}`,
      tr("twine upload --repository goatgan dist/*로 올려요. uv는 uv publish --publish-url {url}에 같은 사용자 이름과 토큰을 줘요.", { url })]);
  }
  return out;
}
/* go 명령은 GOPROXY 주소 아래에서 모듈 프로토콜로 받아요. 끝의 /는 빼고 적어요(architecture.md Go 절). */
function goClient(r, url) {
  const base = url.replace(/\/$/, "");
  const out = [[tr("이 저장소로 받기"), tr("터미널"), `go env -w GOPROXY=${base}\ngo env -w GONOSUMDB=corp.example.com`,
    r.kind === "hosted"
      ? tr("이 저장소의 모듈은 공개 체크섬 DB에 없어서 GONOSUMDB에 모듈 경로 앞부분을 넣어요. GOPRIVATE는 이 저장소도 거치지 않게 하니 쓰지 않아요.")
      : tr("공개 모듈의 체크섬은 이 저장소를 거쳐 sum.golang.org에서 확인해요. 사내 모듈 경로는 GONOSUMDB에 넣어요.")]];
  if (!r.settings.anonymousRead) out.push(baseUrl().startsWith("http:")
    ? [tr("로그인"), "", "", tr("go 명령은 HTTPS 주소에만 계정을 보내요. 이 서버는 HTTP로 열려 있어서 비공개 저장소를 읽지 못해요. TLS를 켜거나 이 저장소를 공개로 둬요.")]
    : [tr("로그인"), "~/.netrc", `machine ${regHost().split(":")[0]}\nlogin ${trx("사용자|명령")}\npassword ${tr("goatgan_토큰")}`,
      tr("go 명령은 .netrc의 계정으로 GOPROXY에 Basic 인증을 보내요. Windows는 %USERPROFILE% 아래 _netrc예요.")]);
  if (r.kind === "hosted") out.push([tr("이 저장소에 배포하기"), tr("터미널"), `git archive --format=zip --prefix=corp.example.com/lib@v1.2.0/ -o lib.zip v1.2.0\ncurl -u ${trx("사용자|명령")}:${tr("goatgan_토큰")} -T lib.zip ${url}corp.example.com/lib/@v/v1.2.0.zip`,
    tr("모듈 zip의 파일은 모두 <모듈>@<버전>/ 아래에 있어야 해요. 서버가 .mod, .info, 버전 목록을 만들어요. 경로의 대문자는 !와 소문자로 적어요(Azure → !azure). 올리기 탭에 zip을 놓아도 돼요.")]);
  return out;
}
/* Helm은 저장소 주소 아래 index.yaml을 읽어요. 차트 주소는 저장소 기준 상대 경로예요(architecture.md Helm 절). */
function helmClient(r, url) {
  const auth = r.settings.anonymousRead ? "" : ` --username ${trx("사용자|명령")} --password ${tr("goatgan_토큰")}`;
  const out = [[tr("저장소 더하기"), tr("터미널"), `helm repo add ${r.name} ${url}${auth}\nhelm repo update\nhelm search repo ${r.name}/`,
    r.kind === "proxy" ? tr("upstream 색인의 차트 주소를 이 저장소로 바꿔서, 차트도 이 서버를 거쳐 받고 캐시해요.") : null]];
  if (r.kind === "hosted") out.push([tr("이 저장소에 배포하기"), tr("터미널"), `helm package ./web\ncurl -u ${trx("사용자|명령")}:${tr("goatgan_토큰")} --data-binary @web-1.0.0.tgz ${url}api/charts`,
    tr("서버가 Chart.yaml을 읽어 charts/<이름>-<버전>.tgz에 두고 index.yaml에 더해요. 같은 버전은 다시 올릴 수 없어요. 올리기 탭에 tgz를 놓아도 돼요.")]);
  return out;
}
/* MCP 서버 카탈로그는 MCP 레지스트리 API(v0.1)의 읽기 부분을 줘요(architecture.md MCP 서버 카탈로그 절). */
function mcpRegistryClient(r, url) {
  const auth = r.settings.anonymousRead ? "" : ` -u ${trx("사용자|명령")}:${tr("goatgan_토큰")}`;
  const out = [[tr("카탈로그 읽기"), tr("터미널"), `curl${auth} "${url}v0.1/servers?version=latest"\ncurl${auth} "${url}v0.1/servers/io.github.acme%2Fweather/versions/latest"`,
    tr("레지스트리 API를 읽는 도구에는 이 저장소 주소를 레지스트리 주소로 줘요. 둘러보기 화면의 서버마다 .mcp.json과 claude mcp add 설정이 있어요.")]];
  if (r.kind === "hosted") out.push([tr("이 저장소에 서버 더하기"), tr("터미널"), `curl -u ${trx("사용자|명령")}:${tr("goatgan_토큰")} -T server.json ${url}servers/io.github.acme/weather/1.0.0/server.json`,
    tr("경로는 servers/<이름>/<버전>/server.json이고 server.json의 name·version과 같아야 해요. 같은 버전은 바꿀 수 없어요. 올리기 탭에 server.json을 놓아도 돼요.")]);
  return out;
}
/* Docker는 /repository/ 주소가 아니라 /v2/를 써요. 이미지 이름의 첫 부분이 저장소예요(architecture.md Docker/OCI 절). */
function dockerClient(r) {
  const h = regHost(), ref = `${h}/${r.name}`;
  const hub = r.kind === "proxy" && /(^|\.)docker\.io$/.test((() => { try { return new URL(r.settings.proxy.url).hostname; } catch { return ""; } })());
  const out = [];
  if (r.kind === "hosted" || !r.settings.anonymousRead) {
    out.push([tr("로그인"), tr("터미널"), `docker login ${h} -u ${tr("사용자 이름")}`, tr("비밀번호를 물으면 goatgan_ 토큰을 넣어요. 계정 비밀번호도 되지만 요청마다 확인 비용이 커서 CI에는 토큰을 권해요.")]);
  }
  const sample = hub ? "alpine:3" : r.kind === "hosted" ? "team/app:1.0" : "library/alpine:3";
  out.push([tr("이미지 받기"), tr("터미널"), `docker pull ${ref}/${sample}`,
    hub ? tr("Docker Hub 공식 이미지는 library/를 빼고 적어도 돼요. 서버가 붙여서 받아 와요.")
      : r.kind === "group" ? tr("멤버를 차례로 찾아 처음 나온 이미지를 줘요. 태그 목록은 모든 멤버 것을 합쳐요.") : null]);
  if (r.kind === "hosted") out.push([tr("이미지 올리기"), tr("터미널"), `docker tag app:1.0 ${ref}/team/app:1.0\ndocker push ${ref}/team/app:1.0`, tr("이미지 이름은 저장소 다음부터예요. 위 예에서 저장소는 {repo}, 이미지는 team/app이에요.", { repo: r.name })]);
  else out.push([tr("올리기"), "", "", tr("{kind}에는 이미지를 올릴 수 없어요. hosted 저장소 주소로 올려 주세요.", { kind: r.kind })]);
  if (baseUrl().startsWith("http:")) {
    out.push([tr("HTTP 레지스트리 허용"), "/etc/docker/daemon.json", `{\n  "insecure-registries": ["${h}"]\n}`,
      tr("이 서버는 TLS 없이 열려 있어서 Docker에 따로 허용해야 해요. 고친 뒤 Docker를 다시 시작해요(Docker Desktop은 설정 > Docker Engine). podman은 --tls-verify=false를 붙여요.")]);
  }
  return out.filter((s) => s[2] || s[3]);
}
/* Cargo는 sparse 레지스트리만 지원해요(architecture.md Cargo 절). */
function cargoClient(r, url) {
  const auth = r.kind === "hosted" || !r.settings.anonymousRead;
  const conf = [`[registries.goatgan]\nindex = "sparse+${url}"`];
  if (r.kind !== "hosted") conf.push(`[source.crates-io]\nreplace-with = "goatgan"`);
  if (auth) conf.push(`[registry]\nglobal-credential-providers = ["cargo:token"]`);
  const out = [[tr("레지스트리 등록"), "~/.cargo/config.toml", conf.join("\n\n"),
    (r.kind === "hosted" ? tr("crates.io 대신 쓰지 않고, 이 레지스트리를 이름(goatgan)으로 따로 불러요.") : tr("crates.io에서 받던 의존성을 모두 이 저장소로 받아요.")) + " " + tr("한 프로젝트에만 쓰려면 프로젝트의 .cargo/config.toml에 넣어요.")]];
  if (auth) out.push([tr("로그인"), tr("터미널"), "cargo login --registry goatgan", tr("토큰을 물으면 goatgan_ 토큰을 붙여 넣어요. global-credential-providers 줄이 있어야 인증이 필요한 레지스트리에 토큰을 보내요.")]);
  if (r.kind === "hosted") {
    out.push([tr("이 저장소에 배포하기"), tr("터미널"), "cargo publish --registry goatgan"]);
    out.push([tr("배포한 크레이트 쓰기"), "Cargo.toml", `[dependencies]\nmy-crate = { version = "0.1", registry = "goatgan" }`]);
  }
  return out;
}

/* 새 저장소 대화상자 */
function openNewRepo() {
  clearDraft("new.");
  S.ui.newErr = null; S.ui.visTouched = false;
  S.dlgDraw = drawNewRepo;
  drawNewRepo();
  $("dlg").showModal();
  setTimeout(() => $("d-new_name")?.focus(), 0);
}
const defaultVisibility = (kind) => kind === "hosted" ? "private" : "public";
function drawNewRepo() {
  const d = $("dlg");
  const kind = draft("new.kind", "hosted"), fmt = draft("new.format", "maven2");
  const extra = [];
  if (kind === "proxy") extra.push(field(tr("원격 주소"), input("new.url", { spellcheck: "false", placeholder: "https://" }, DEFAULT_REMOTE[fmt] || "")));
  if (kind === "group") {
    const cands = [...S.repos.values()].filter((x) => x.format === fmt && x.kind !== "group");
    const mem = draft("new.members", []);
    extra.push(el("div", { class: "f" }, el("span", {}, tr("멤버")), el("small", {}, tr("고른 순서대로 찾아요.")),
      cands.length ? cands.map((c) => el("label", { class: "check" }, el("input", { type: "checkbox", checked: mem.includes(c.name), onchange: (e) => { S.draft["new.members"] = e.target.checked ? mem.concat(c.name) : mem.filter((x) => x !== c.name); drawNewRepo(); } }), c.name, el("span", { class: "muted" }, c.kind), mem.includes(c.name) ? el("span", { class: "muted", style: "margin-left:auto" }, tr("{n}번째", { n: mem.indexOf(c.name) + 1 })) : null))
        : el("small", {}, tr("{format} 형식의 hosted나 proxy 저장소가 아직 없어요.", { format: fmt }))));
  }
  d.replaceChildren(el("form", { method: "dialog", onsubmit: (e) => { e.preventDefault(); createRepo(e.submitter); } },
    el("div", { class: "dlg-h" }, tr("새 저장소")),
    el("div", { class: "dlg-b" },
      field(tr("이름"), input("new.name", { placeholder: NAME_HINT[fmt] || "my-repo", spellcheck: "false", autocomplete: "off" }), fmt === "docker" ? tr("이미지 주소의 첫 부분이 돼요(host/이름/이미지). Docker는 소문자만 받아요.") : tr("주소에 들어가요. 소문자, 숫자, 점, 밑줄, 하이픈만 써요.")),
      el("div", { class: "inline", style: "align-items:flex-start" },
        field(tr("형식"), el("select", { class: "in", id: "d-new_format", onchange: (e) => { S.draft["new.format"] = e.target.value; S.draft["new.members"] = []; delete S.draft["new.url"]; if (NO_PROXY.includes(e.target.value) && S.draft["new.kind"] === "proxy") S.draft["new.kind"] = "hosted"; drawNewRepo(); } }, (S.hello?.formats?.length ? S.hello.formats : ["maven2", "npm", "nuget", "pypi", "go", "helm", "raw", "skill", "mcp-registry"]).map((v) => el("option", { value: v, selected: v === fmt ? "" : null }, v)))),
        el("div", { class: "f" }, el("span", {}, tr("종류")), el("div", { class: "seg", role: "radiogroup", "aria-label": tr("종류") }, [["hosted", "hosted"], ["proxy", "proxy"], ["group", "group"]].filter(([v]) => !(NO_PROXY.includes(fmt) && v === "proxy")).map(([v, l]) => el("button", { type: "button", role: "radio", "aria-checked": String(kind === v), onclick: () => { S.draft["new.kind"] = v; if (!S.ui.visTouched) delete S.draft["new.vis"]; drawNewRepo(); } }, l))))),
      el("p", { class: "note", style: "margin:-4px 0 12px" }, { hosted: tr("직접 올린 파일을 보관해요."), proxy: tr("원격 저장소에서 받은 파일을 캐시해요. 외부망이 끊겨도 캐시한 파일은 계속 내보내요."), group: tr("여러 저장소를 주소 하나로 묶어요.") }[kind]),
      ...extra,
      field(tr("공개 범위"), select("new.vis", VISIBILITY, defaultVisibility(kind), () => { S.ui.visTouched = true; }), tr(VIS_HINT)),
      S.ui.newErr ? el("p", { class: "err" }, S.ui.newErr) : null),
    el("div", { class: "dlg-f" }, el("button", { type: "button", class: "btn", onclick: () => d.close() }, tr("취소")), el("button", { type: "submit", class: "btn primary", "data-mut": "" }, tr("저장소 만들기")))));
}
async function createRepo(btn) {
  const kind = draft("new.kind"), fmt = draft("new.format"), name = (S.draft["new.name"] || "").trim();
  const settings = { visibility: draft("new.vis", defaultVisibility(kind)) };
  if (kind === "proxy") settings.proxy = { url: (S.draft["new.url"] ?? (DEFAULT_REMOTE[fmt] || "")).trim() };
  if (kind === "group") settings.group = { members: draft("new.members", []) };
  btn && (btn.disabled = true);
  try {
    await send("repo.create", { name, format: fmt, kind, settings });
    $("dlg").close(); toast(tr("{name} 저장소를 만들었어요.", { name }));
    go(`#/repos/${encodeURIComponent(name)}/${kind !== "hosted" ? "props" : UPLOADABLE.includes(fmt) ? "upload" : "client"}`);
  } catch (e) { S.ui.newErr = e.message; drawNewRepo(); }
  finally { if (btn && btn.isConnected) btn.disabled = false; }
}

/* ---------- 실시간 요청 ---------- */
/* ---------- 개요 ----------
 * 로그인하고 처음 보는 화면이에요. 콘솔이 이미 받는 주제(repos, users, tokens, jobs, audit, network,
 * service)만으로 그려서 서버에 따로 묻지 않아요. 요청 수는 최근 5분(30초 칸 10개)이에요. 합계는 서버가
 * 요청마다 한 번 센 total(requests 스냅숏, repos의 stats)이고, 저장소 순위는 저장소마다 센 수예요.
 * group으로 온 요청은 group과 멤버 둘 다에 세요. */
const OV_ORDER = ["hit", "fetch", "upload", "stale", "miss", "error"]; // 붙은 색끼리 구분되는 순서예요.
function ovTraffic() {
  const all = S.total || {};
  const t = { series: (all.series || []).slice(), by: [] };
  if (t.series.length !== 10) t.series = Array(10).fill(0);
  for (const k of ORDER) t[k] = all[k] || 0;
  for (const r of S.repos.values()) {
    const n = r.stats ? ORDER.reduce((a, k) => a + (r.stats[k] || 0), 0) : 0;
    if (n) t.by.push([r, n]);
  }
  t.total = ORDER.reduce((a, k) => a + t[k], 0);
  t.by.sort((a, b) => b[1] - a[1]);
  return t;
}
const pctText = (n, of) => of ? `${Math.round(n / of * 100)}%` : "-";
function ovKpi(label, value, sub, href) {
  return el(href ? "a" : "div", { class: "kpi", href }, el("span", { class: "kpi-l" }, label), el("b", { class: "kpi-v" }, value), el("span", { class: "kpi-s" }, sub));
}
/* 30초 칸 10개의 막대. 칸마다 마우스를 올리면 수와 때를 보여요(title). */
function ovColumns(series) {
  const W = 520, H = 120, gap = 2, n = series.length, bw = Math.min(24, (W - gap * (n - 1)) / n);
  const step = (W - bw) / Math.max(1, n - 1), max = Math.max(1, ...series);
  const nice = max <= 5 ? 5 : Math.ceil(max / 5) * 5;
  const y = (v) => H - v / nice * (H - 8);
  const parts = [`<line x1="0" x2="${W}" y1="${H}" y2="${H}" class="ax"/>`, `<line x1="0" x2="${W}" y1="${y(nice)}" y2="${y(nice)}" class="grid"/>`];
  series.forEach((v, i) => {
    const x = i * step, top = y(v), h = H - top;
    const ago = (n - 1 - i) * 30;
    const when = ago ? tr("{n}초 전부터 30초", { n: ago + 30 }) : tr("지금까지 30초");
    const tip = `${when}: ${tr("요청 {count}건", cnt(v))}`;
    parts.push(`<g><title>${tip.replace(/[<&]/g, (c) => c === "<" ? "&lt;" : "&amp;")}</title><rect class="hitbox" x="${(x - gap / 2).toFixed(1)}" y="0" width="${(bw + gap).toFixed(1)}" height="${H}"/>` +
      (v ? `<path class="col" d="M${x.toFixed(1)},${H}V${(top + Math.min(4, h)).toFixed(1)}q0,-${Math.min(4, h).toFixed(1)} ${Math.min(4, h).toFixed(1)},-${Math.min(4, h).toFixed(1)}h${(bw - 2 * Math.min(4, h)).toFixed(1)}q${Math.min(4, h).toFixed(1)},0 ${Math.min(4, h).toFixed(1)},${Math.min(4, h).toFixed(1)}V${H}z"/>` : "") + "</g>");
  });
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", `0 -2 ${W} ${H + 4}`); svg.setAttribute("class", "ov-cols"); svg.setAttribute("preserveAspectRatio", "none");
  svg.setAttribute("role", "img"); svg.setAttribute("aria-label", tr("30초마다 들어온 요청 수: {list}", { list: series.join(", ") }));
  svg.innerHTML = parts.join("");
  return el("div", { class: "ov-chart" },
    el("div", { class: "ov-yax" }, el("span", {}, fmtN(nice)), el("span", {}, "0")),
    svg,
    el("div", { class: "ov-xax" }, el("span", {}, tr("5분 전")), el("span", {}, tr("지금"))));
}
/* 결과별 비율 막대와 범례. 색만으로 읽지 않게 범례에 이름, 수, 비율을 함께 적어요. */
function ovOutcomes(t) {
  const shown = OV_ORDER.filter((k) => t[k]);
  return [
    el("div", { class: "ov-stack", role: "img", "aria-label": shown.map((k) => `${tr(OUT[k].label)} ${t[k]}`).join(", ") },
      shown.map((k) => el("i", { style: `flex:${t[k]} 1 0;background:${OUT[k].c}`, title: `${tr(OUT[k].label)}: ${fmtN(t[k])} (${pctText(t[k], t.total)})` }))),
    el("ul", { class: "ov-legend" }, OV_ORDER.map((k) => el("li", { class: t[k] ? null : "zero" },
      el("span", { class: "sw", style: `background:${OUT[k].c}` }), el("span", {}, tr(OUT[k].label)),
      el("b", {}, fmtN(t[k])), el("span", { class: "muted" }, pctText(t[k], t.total))))),
  ];
}
/* 가로 막대 순위. 값은 막대 끝에 글자색으로 적어요. */
function ovRank(rows, fmt, hrefOf) {
  const max = Math.max(1, ...rows.map((x) => x[1]));
  return el("ol", { class: "ov-rank" }, rows.map(([r, v]) => el("li", {},
    el("a", { href: hrefOf(r) }, el("span", { class: `kind k-${r.kind}` }, r.kind[0].toUpperCase()), el("span", { class: "nm" }, r.name), el("span", { class: "fmt" }, r.format)),
    el("span", { class: "track" }, el("i", { style: `width:${Math.max(1.5, v / max * 100).toFixed(1)}%` })),
    el("span", { class: "v" }, fmt(v)))));
}
const ovPanel = (title, link, ...kids) => el("section", { class: "ov-p" }, el("h2", {}, title, link ? el("a", { href: link[0] }, link[1]) : null), ...kids);
PAGES.overview = {
  main() {
    const repos = [...S.repos.values()];
    const kinds = ["hosted", "proxy", "group"].map((k) => [k, repos.filter((r) => r.kind === k).length]).filter(([, n]) => n);
    const files = repos.reduce((a, r) => a + (r.cache?.assets || 0), 0);
    const bytes = repos.reduce((a, r) => a + (r.cache?.bytes || 0), 0);
    const t = ovTraffic();
    const served = t.hit + t.fetch + t.stale + t.miss;
    const toks = [...S.tokens.values()];
    const soon = toks.filter((x) => x.expiresAt && x.expiresAt > nowSec() && x.expiresAt < nowSec() + 30 * DAY).length;
    const running = [...S.jobs.values()].filter((j) => j.state === "running");
    const h = S.hello, n = S.network;

    const kpis = el("div", { class: "kpis" },
      ovKpi(tr("저장소"), fmtN(repos.length), kinds.length ? kinds.map(([k, c]) => `${k} ${c}`).join(", ") : tr("아직 없어요"), "#/repos"),
      ovKpi(tr("저장한 파일"), fmtN(files), fmtBytes(bytes), null),
      ovKpi(tr("최근 5분 요청"), fmtN(t.total), served ? tr("캐시에서 바로 낸 비율 {pct}", { pct: pctText(t.hit, served) }) : tr("받은 요청이 없어요"), "#/live"),
      ovKpi(tr("사용자"), fmtN(S.users.size), soon ? tr("토큰 {count}개, 30일 안에 만료 {soon}개", { ...cnt(toks.length), soon: fmtN(soon) }) : tr("토큰 {count}개", cnt(toks.length)), "#/users"));

    const traffic = ovPanel(tr("최근 5분 요청"), ["#/live", tr("실시간 요청 보기")],
      t.total ? [ovColumns(t.series), ...ovOutcomes(t)] : el("p", { class: "note" }, tr("최근 5분 동안 들어온 요청이 없어요. 빌드가 이 서버를 쓰기 시작하면 30초마다 채워져요.")));

    const netLine = !n ? [tr("외부망을 아직 확인하지 않았어요."), "var(--idle)"]
      : n.mode === "offline" ? [tr("오프라인으로 고정했어요. 캐시에 있는 파일만 내보내요."), "var(--warn)"]
      : n.offline ? [tr("외부망이 끊겼어요. 캐시에 있는 파일만 내보내요."), "var(--warn)"]
      : n.lastError ? [tr("원격이 응답하지 않아요."), "var(--warn)"]
      : [tr("외부망에 닿아요."), "var(--ok)"];
    const server = ovPanel(tr("서버"), ["#/settings", tr("설정")],
      el("dl", { class: "props" },
        el("dt", {}, tr("외부망")), el("dd", {}, el("span", { class: "st", style: `--c:${netLine[1]}` }, netLine[0])),
        el("dt", {}, tr("실행")), el("dd", {}, S.service ? fmtUptime(S.service.startedAt) : "-"),
        el("dt", {}, tr("버전")), el("dd", {}, h ? h.server.version : "-"),
        el("dt", {}, tr("작업")), el("dd", {}, running.length
          ? el("a", { href: "#/imports", class: "st", style: "--c:var(--fetch)" }, tr("{count}개 진행 중", cnt(running.length)))
          : tr("진행 중인 작업이 없어요"))));

    const start = repos.length ? null : ovPanel(tr("처음 할 일"), null,
      el("ol", { class: "ov-steps" },
        el("li", {}, el("a", { href: "#/repos", onclick: (e) => { e.preventDefault(); go("#/repos"); openNewRepo(); } }, tr("저장소 만들기")), el("span", {}, tr("Maven, npm, Docker 같은 형식을 고르고 hosted, proxy, group 중 하나로 만들어요."))),
        el("li", {}, el("a", { href: "#/users" }, tr("사용자 만들기")), el("span", {}, tr("개발자와 CI가 쓸 계정을 역할과 함께 만들어요."))),
        el("li", {}, el("a", { href: "#/tokens/new" }, tr("토큰 만들기")), el("span", {}, tr("빌드 서버에는 비밀번호 대신 범위를 좁힌 토큰을 넣어요.")))));

    const big = repos.filter((r) => r.cache?.bytes).map((r) => [r, r.cache.bytes]).sort((a, b) => b[1] - a[1]).slice(0, 6);
    const repoHref = (r) => `#/repos/${encodeURIComponent(r.name)}/props`;
    const storage = repos.length ? ovPanel(tr("용량이 큰 저장소"), ["#/repos", tr("저장소 전체")],
      big.length ? ovRank(big, fmtBytes, repoHref) : el("p", { class: "note" }, tr("아직 저장한 파일이 없어요."))) : null;
    const busy = repos.length ? ovPanel(tr("요청이 많은 저장소"), null,
      t.by.length ? ovRank(t.by.slice(0, 6), (v) => tr("{count}건", cnt(v)), repoHref) : el("p", { class: "note" }, tr("최근 5분 동안 요청이 없어요."))) : null;

    const acts = S.audit.slice(-6).reverse();
    const activity = ovPanel(tr("최근 활동"), ["#/audit", tr("감사 기록")],
      acts.length ? acts.map(auditEv) : el("p", { class: "note" }, tr("아직 기록된 활동이 없어요.")));

    return [bar(tr("개요"), el("span", { class: "m muted", style: "font-size:12.5px" }, h ? `${h.server.name}, ${h.server.version}` : "")),
      scroll(el("div", { class: "ov" }, kpis,
        el("div", { class: "ov-grid" }, traffic, server, start, storage, busy, activity)))];
  },
  side: null,
};

PAGES.live = {
  main() {
    const f = S.liveFilter;
    const chips = chipFilter([["all", tr("전체")], ["fetch", tr("원격까지 간 요청")], ["error", tr("오류와 없음")], ["upload", tr("업로드")]],
      f, (k) => { S.liveFilter = k; renderMain(); });
    const rows = S.log.filter(liveMatch).slice(-200).reverse().map(liveRow);
    return [
      bar(tr("실시간 요청"), ...chips, el("span", { class: "end" }, el("button", { type: "button", class: "btn", id: "pauseBtn", "aria-pressed": String(S.livePaused), onclick: () => { S.livePaused = !S.livePaused; S.liveMissed = 0; renderMain(); } }, S.livePaused ? (S.liveMissed ? tr("새 요청 {count}건 보기", cnt(S.liveMissed)) : tr("이어 보기")) : tr("멈추기")))),
      scroll(el("table", { class: "t" }, el("thead", {}, el("tr", {}, el("th", {}, tr("시각")), el("th", {}, trx("저장소|열")), el("th", {}, tr("경로")), el("th", {}, tr("결과")), el("th", { class: "num" }, tr("상태")), el("th", { class: "num" }, tr("시간")))),
        el("tbody", { id: "liveBody" }, rows)),
        rows.length ? null : el("div", { class: "empty" }, el("b", {}, tr("아직 들어온 요청이 없어요")), tr("mvn이나 curl로 저장소를 부르면 여기에 쌓여요."))),
    ];
  },
  side() {
    const n = S.network;
    const items = [...S.repos.values()];
    const sum = Object.fromEntries(ORDER.map((k) => [k, 0]));
    items.filter((r) => r.kind !== "group").forEach((r) => ORDER.forEach((k) => { sum[k] += r.stats?.[k] || 0; }));
    const tot = ORDER.reduce((a, k) => a + sum[k], 0);
    return [
      pageTop(tr("서버"), tr("지금 상태")),
      netSection(n),
      sec(tr("최근 5분, 저장소 기준"), tot ? ORDER.map((k) => el("div", { class: "meter" }, el("span", { class: "st", style: `--c:${OUT[k].c}` }, tr(OUT[k].label)), el("i", { style: `--c:${OUT[k].c};width:${(sum[k] / tot * 100).toFixed(1)}%` }), el("span", { class: "num" }, fmtN(sum[k]))))
        : el("p", { class: "note" }, tr("아직 요청이 없어요.")),
        tot ? el("p", { class: "note" }, tr("{pct}%는 원격에 가지 않고 끝났어요.", { pct: Math.round((sum.hit + sum.stale) / tot * 100) })) : null),
      sec(tr("서버"), el("dl", { class: "props" },
        el("dt", {}, tr("이름")), el("dd", {}, S.hello ? `${S.hello.server.name}, ${S.hello.server.version}` : "-"),
        el("dt", {}, tr("실행")), el("dd", {}, S.service ? (S.service.state === "draining" ? tr("멈추는 중, 남은 요청 {count}개", cnt(S.service.inflight)) : fmtUptime(S.service.startedAt)) : "-"))),
    ];
  },
};
function netSection(n) {
  if (!n) return sec(tr("외부망"), el("p", { class: "note" }, tr("아직 확인하지 않았어요.")));
  const line = n.mode === "offline" ? tr("오프라인으로 고정했어요. 캐시에 있는 파일만 내보내요.")
    : n.mode === "online" ? (n.lastError ? tr("원격이 응답하지 않아요. {error}", { error: n.lastError }) : tr("요청마다 원격을 확인해요."))
    : !n.lastProbe ? tr("아직 원격을 확인하지 않았어요.")
    : n.offline ? tr("원격 확인이 두 번 연속 실패해서 끊었어요. 마지막 확인은 {ago}.", { ago: fmtAgo(n.lastProbe) })
    : tr("{ago}에 확인했고 원격이 응답해요.", { ago: fmtAgo(n.lastProbe) });
  return sec(tr("외부망"),
    el("div", { class: "seg", role: "radiogroup", "aria-label": tr("네트워크 모드") },
      [["online", tr("온라인")], ["auto", tr("자동")], ["offline", tr("오프라인")]].map(([v, l]) => el("button", { type: "button", role: "radio", "aria-checked": String(n.mode === v), "data-mut": "",
        onclick: (e) => { if (n.mode !== v) act(e.currentTarget, () => send("network.setMode", { mode: v }), { online: tr("온라인으로 바꿨어요. 요청마다 원격을 확인해요."), auto: tr("자동으로 바꿨어요. 원격을 지금 한 번 확인했어요."), offline: tr("오프라인으로 바꿨어요. 캐시에 있는 파일만 내보내요.") }[v]); } }, l))),
    el("p", { class: "note", style: "margin-top:10px" }, el("span", { class: "st", style: `--c:${n.offline ? "var(--warn)" : n.lastError ? "var(--warn)" : "var(--ok)"}` }, line)),
    n.mode === "auto" ? el("button", { type: "button", class: "btn", style: "margin-top:10px", "data-mut": "", onclick: (e) => act(e.currentTarget, () => send("network.probe"), (d) => d.offline ? tr("원격이 아직 응답하지 않아요.") : tr("원격이 응답해요.")) }, tr("지금 확인")) : null);
}
function liveMatch(ev) {
  if (ev.dropped) return true;
  const f = S.liveFilter;
  return f === "all" || (f === "fetch" && (ev.outcome === "fetch" || ev.outcome === "stale")) || (f === "error" && (ev.outcome === "error" || ev.outcome === "miss")) || (f === "upload" && ev.outcome === "upload");
}
function liveRow(ev) {
  if (ev.dropped) return el("tr", { class: "dropped" }, el("td", {}, fmtClock(ev.at)), el("td", { colspan: 5 }, tr("요청 {count}건은 서버가 바빠서 여기 적지 못했어요. 저장소 숫자에는 들어가 있어요.", cnt(ev.dropped))));
  const o = OUT[ev.outcome];
  return el("tr", {},
    el("td", {}, fmtClock(ev.at)),
    el("td", {}, ev.repo, ev.via ? el("span", { class: "via" }, " " + tr("{group}에서", { group: ev.via })) : null),
    el("td", { class: "p", title: `${ev.method} ${ev.path}` }, ev.method === "GET" ? ev.path : `${ev.method} ${ev.path}`),
    el("td", {}, el("span", { class: "st", style: `--c:${o.c}` }, tr(o.label))),
    el("td", { class: "num" }, String(ev.status)),
    el("td", { class: "num" }, ev.ms >= 1000 ? `${(ev.ms / 1000).toFixed(1)}s` : `${ev.ms}ms`));
}
function onRequest(ev) {
  S.log.push(ev); if (S.log.length > 400) S.log.splice(0, S.log.length - 400);
  if (S.route.page !== "live" || !liveMatch(ev)) return;
  if (S.livePaused) { if (!ev.dropped) { S.liveMissed++; const b = $("pauseBtn"); if (b) b.textContent = tr("새 요청 {count}건 보기", cnt(S.liveMissed)); } return; }
  const body = $("liveBody"); if (!body) return;
  body.prepend(liveRow(ev));
  while (body.rows.length > 200) body.lastChild.remove();
  const empty = document.querySelector("#main .empty"); if (empty) empty.remove();
}

/* ---------- 반입 ---------- */
const JOB_NAME = { "cache.invalidate": "캐시 만료", "cache.prefetch": "미리 받기", "cleanup.run": "정리", gc: "블롭 GC", "blobs.verify": "블롭 검증", "import.dir": "서버 폴더 반입", "import.archive": "zip 반입", "bundle.export": "번들 내보내기", "bundle.import": "번들 가져오기" };
const jobName = (j) => JOB_NAME[j.name] ? tr(JOB_NAME[j.name]) : j.name;
const isBundleJob = (j) => j.name.startsWith("bundle.");
const jobCount = (j) => j.result?.imported ?? j.result?.expired ?? j.result?.removed ?? j.result?.files ?? j.total;
const jobRepos = (j) => (j.repo || "").split(",").filter(Boolean).join(", ") || (j.name === "gc" || j.name === "blobs.verify" ? tr("블롭 저장소 전체") : tr("저장소 없음"));
const jobDone = (j) => j.name === "gc" ? (j.result?.dryRun ? tr("미리 봄, {size}", { size: fmtBytes(j.result.reclaimedBytes || 0) }) : tr("{size} 회수", { size: fmtBytes(j.result?.reclaimedBytes || 0) }))
  : j.name === "blobs.verify" ? ((j.result?.corrupt || 0) + (j.result?.missing || 0) ? tr("{count}개 망가짐", cnt((j.result.corrupt || 0) + (j.result.missing || 0))) : tr("{count}개 정상", cnt(j.result?.scanned ?? j.done)))
  : j.name === "cleanup.run" ? tr("{count}개 정리", cnt(jobCount(j))) : tr("{count}개 끝남", cnt(jobCount(j)));
/* 서버가 적은 작업 설명(영어)을 정리·GC만 한국어로 바꿔요. 반입과 번들은 경로나 이름이라 그대로예요. */
const jobDetail = (j) => j.name === "gc" ? (j.detail === "dry run" ? tr("미리보기") : tr("회수"))
  : j.name === "cleanup.run" ? j.detail.replace(/unused (\d+)d|keep (\d+) snapshots|max (\S+)/g, (all, days, keep, max) =>
    days ? tr("{count}일 안 받음", cnt(days)) : keep ? tr("스냅숏 {count}개 남김", cnt(keep)) : tr("최대 {size}", { size: max })) : j.detail;
/* 작업을 누르면 가는 곳이에요. 번들은 번들 메뉴, 정리는 그 저장소의 정리 탭, GC는 네트워크와 설정이에요. */
const jobHref = (j) => isBundleJob(j) ? `#/bundles/job/${j.id}` : j.name === "cleanup.run" ? `#/repos/${encodeURIComponent(j.repo)}/cleanup` : j.name === "gc" || j.name === "blobs.verify" ? "#/settings" : null;
/* 작업 한 줄. 반입 메뉴와 번들 메뉴가 같이 써요. 번들 작업은 누르면 결과를 오른쪽에 보여줘요. */
function jobRow(j, link) {
  const on = link && S.route.id === "job" && S.route.tab === String(j.id);
  const href = link && jobHref(j);
  link = !!href;
  const go2 = link ? () => go(href) : null;
  return el("div", { class: "row" + (on ? " on" : ""), style: `grid-template-columns:minmax(0,1fr) 140px 120px;${link ? "" : "cursor:default"}`, role: link ? "link" : null, tabindex: link ? "0" : null,
    onclick: go2, onkeydown: link ? (e) => { if (e.key === "Enter") go2(); } : null },
    el("span", { class: "name" }, `${jobName(j)}, ${jobRepos(j)}`, el("small", { class: j.name === "gc" || j.name === "cleanup.run" ? null : "mono" }, jobDetail(j))),
    j.state === "running" ? el("span", {}, el("span", { class: "m" }, `${fmtN(j.done)} / ${fmtN(j.total)}`), el("div", { class: "progress" }, el("i", { style: `width:${pct(j.done, j.total)}%` })))
      : el("span", { class: "st m", style: `--c:${j.state === "done" ? "var(--ok)" : j.state === "failed" ? "var(--bad)" : "var(--idle)"}`, title: j.error || null }, j.state === "done" ? jobDone(j) : j.state === "failed" ? tr("실패") : tr("멈춤, {count}개 처리", cnt(j.done))),
    el("span", { class: "m num" }, j.state === "running" ? el("button", { type: "button", class: "btn", "data-mut": "", onclick: (e) => { e.stopPropagation(); act(e.currentTarget, () => send("jobs.cancel", { jobId: j.id })); } }, tr("멈추기")) : fmtAgo(j.finishedAt || j.startedAt)));
}
/* ---------- 파일 등록 ----------
 * 놓은 파일은 먼저 POST /api/admin/uploads로 올리고, 서버가 알려 준 종류에 맞춰 넣을 곳과 이름을 정해요.
 * 압축 묶음은 import.archive 작업으로, 나머지는 POST /api/admin/uploads/{id}/register로 등록해요. */
let regSeq = 0;
const regItems = () => (S.ui.reg ||= []);
const REG_KIND = { npm: "npm 패키지", maven: "Maven 파일", skill: "skill 패키지", pypi: "Python 패키지", go: "Go 모듈", helm: "Helm 차트", mcp: "MCP 서버", archive: "저장소 묶음", file: "일반 파일" };
/* 이 형식의 저장소는 자기 종류의 패키지만 받아요. 다른 파일을 경로로 넣으면 색인에 오르지 않아요. */
const OWN_PACKAGES = { skill: "skill", pypi: "pypi", go: "go", helm: "helm", "mcp-registry": "mcp" };
function regRepos(it) {
  const hosted = [...S.repos.values()].filter((r) => r.kind === "hosted" && r.format !== "docker");
  const type = it.det?.type;
  const own = Object.entries(OWN_PACKAGES).find(([, t]) => t === type);
  if (own) return hosted.filter((r) => r.format === own[0]);
  const formats = hosted.filter((r) => !OWN_PACKAGES[r.format]);
  if (type === "npm") return formats.filter((r) => r.format === "npm");
  if (type === "archive") return formats;
  if (type === "maven") return formats.filter((r) => r.format === "maven2" || r.format === "raw");
  return formats.filter((r) => r.format !== "npm");
}
const regKey = (it, name) => `reg.${it.id}.${name}`;
const regVal = (it, name) => (S.draft[regKey(it, name)] || "").trim();
function regRepo(it) {
  const list = regRepos(it);
  const chosen = list.find((r) => r.name === S.draft[regKey(it, "repo")]);
  /* Maven 파일과 Maven 배치 묶음은 maven2 저장소를 먼저 골라요. SNAPSHOT은 이름에 snapshot이 든 저장소예요. */
  const hint = it.det?.type === "archive" ? it.det.sample.join(" ") : `${it.file.name} ${it.det?.version || ""}`;
  const maven = it.det?.type === "maven" || /\.(pom|jar)(\s|$)/.test(hint);
  const preferred = maven ? list.filter((r) => r.format === "maven2") : [];
  const snapshot = /SNAPSHOT/.test(hint);
  return chosen || list.find((r) => r.name === S.ui.regRepo) || preferred.find((r) => /snapshot/i.test(r.name) === snapshot) || preferred[0] || list[0] || null;
}
function regSetCoords(it) {
  const m = it.file.name.match(/^(.+?)-(\d[\w.\-]*?)(?:-(sources|javadoc|tests))?\.(jar|war|pom|aar)$/);
  const d = it.det;
  S.draft[regKey(it, "g")] = d.groupId || "";
  S.draft[regKey(it, "a")] = d.artifactId || (m ? m[1] : "");
  S.draft[regKey(it, "v")] = d.version || (m ? m[2] : "");
  /* 파일 이름에서 좌표 뒤에 남는 부분이 분류자예요. */
  const base = `${S.draft[regKey(it, "a")]}-${S.draft[regKey(it, "v")]}`;
  const stem = it.file.name.replace(/\.[^.]+$/, "");
  S.draft[regKey(it, "c")] = stem.startsWith(base + "-") ? stem.slice(base.length + 1) : "";
  S.draft[regKey(it, "p")] = (it.file.name.match(/\.([^.]+)$/) || [])[1] || "jar";
}
/* 쓰지 않을 업로드는 바로 지워요. 못 지워도 한 시간 뒤에 서버가 지워요. */
function regDiscard(it) {
  if (it.uploadId && it.state !== "done") api("DELETE", `/api/admin/uploads/${encodeURIComponent(it.uploadId)}`).catch(() => {});
  it.removed = true;
}
async function regUpload(it) {
  it.state = "uploading"; it.error = null; renderMain();
  try {
    const up = await xhrSend("POST", `/api/admin/uploads?name=${encodeURIComponent(it.file.name)}`, it.file, (p) => { const bar = document.querySelector(`#reg-${it.id} i`); if (bar) bar.style.width = `${(p * 100).toFixed(0)}%`; });
    it.uploadId = up.uploadId; it.det = up.detected; it.state = "ready";
    /* 올리는 동안 목록에서 뺐으면 도착한 파일도 지워요. */
    if (it.removed) { regDiscard(it); return; }
    if (it.det.type === "maven") regSetCoords(it);
    if (it.det.type === "skill") S.draft[regKey(it, "v")] ||= it.det.version;
    if (it.det.type === "file" || it.det.type === "maven") S.draft[regKey(it, "path")] ||= it.file.name;
  } catch (e) { it.state = "failed"; it.error = e?.message || tr("올리지 못했어요."); }
  renderMain();
}
function regAdd(files) {
  for (const file of files) { const it = { id: ++regSeq, file }; regItems().push(it); regUpload(it); }
}
function regPlacement(it, repo) {
  if (it.det.type === "npm") return { as: "npm" };
  if (it.det.type === "skill") { const version = regVal(it, "v"); return version ? { as: "skill", version } : null; }
  if (it.det.type === "pypi") return { as: "pypi" };
  if (it.det.type === "go") return { as: "go" };
  if (it.det.type === "helm") return { as: "helm" };
  if (it.det.type === "mcp") return { as: "mcp" };
  if (repo.format === "maven2") {
    const [groupId, artifactId, version] = ["g", "a", "v"].map((n) => regVal(it, n));
    if (!groupId || !artifactId || !version) return null;
    return { as: "maven", groupId, artifactId, version, packaging: regVal(it, "p") || "jar", classifier: regVal(it, "c"), generatePom: !!draft(regKey(it, "pom"), true) };
  }
  const path = regVal(it, "path") || it.file.name;
  return { as: "path", path };
}
async function regOne(it, retry = true) {
  const repo = regRepo(it);
  if (!repo) { it.error = tr("이 파일을 넣을 hosted 저장소가 없어요."); return; }
  try {
    if (it.det.type === "archive") {
      await send("import.archive", { repo: repo.name, uploadId: it.uploadId, strip: Number(regVal(it, "strip")) || 0 });
      it.result = tr("{repo}에 반입을 시작했어요. 아래 작업에서 결과를 확인해요.", { repo: repo.name });
    } else {
      const placement = regPlacement(it, repo);
      if (!placement) { it.error = it.det.type === "skill" ? tr("버전을 채워 주세요. 예: 1.0.0") : tr("그룹 ID, 아티팩트 ID, 버전을 채워 주세요."); return; }
      await xhrSend("POST", `/api/admin/uploads/${encodeURIComponent(it.uploadId)}/register`, JSON.stringify({ repo: repo.name, ...placement }));
      it.result = tr("{repo}에 등록했어요.", { repo: repo.name });
      invalidateListing(repo.name);
    }
    it.state = "done"; it.error = null;
  } catch (e) {
    /* 한 시간이 지나 지워진 업로드는 한 번 다시 올려요. */
    if (retry && (e?.status === 404 || e?.code === "not_found")) { await regUpload(it); return it.state === "ready" ? regOne(it, false) : undefined; }
    let why = null; try { why = JSON.parse(e.text).error; } catch {}
    it.error = (e?.status !== 409 && why) || e?.message || tr("등록하지 못했어요.");
  }
}
async function regRun() {
  S.ui.regBusy = true; renderMain();
  for (const it of regItems().filter((x) => x.state === "ready")) { await regOne(it); renderMain(); }
  S.ui.regBusy = false; renderMain();
}
function regFields(it, repo) {
  const k = (n) => regKey(it, n);
  const small = (name, label, extra = {}) => field(label, input(k(name), { spellcheck: "false", ...extra }));
  if (it.det.type === "npm") return el("span", { class: "mono" }, `${it.det.name} ${it.det.version}`);
  /* skill 버전은 SKILL.md의 version을 따르고, 없을 때만 적어요. */
  if (it.det.type === "skill") return [
    el("span", { class: "mono" }, it.det.name),
    el("small", { style: "display:block;white-space:normal" }, it.det.description),
    small("v", tr("버전"), { placeholder: "1.0.0", disabled: it.det.version ? "" : null })];
  if (it.det.type === "go") return el("span", { class: "mono" }, `${it.det.module} ${it.det.version}`);
  if (it.det.type === "mcp") return [
    el("span", { class: "mono" }, `${it.det.name} ${it.det.version}`),
    it.det.description ? el("small", { style: "display:block;white-space:normal" }, it.det.description) : null];
  if (it.det.type === "helm") return [
    el("span", { class: "mono" }, `${it.det.name} ${it.det.version}`),
    it.det.description ? el("small", { style: "display:block;white-space:normal" }, it.det.description) : null];
  if (it.det.type === "pypi") return [
    el("span", { class: "mono" }, `${it.det.name} ${it.det.version}`),
    it.det.summary ? el("small", { style: "display:block;white-space:normal" }, it.det.summary) : null];
  if (it.det.type === "archive") return [el("small", { class: "mono", style: "display:block;white-space:normal" }, it.det.sample.slice(0, 2).join(", ")), small("strip", tr("앞에서 뺄 폴더 수"), { type: "number", min: "0", placeholder: "0" })];
  if (repo?.format === "maven2") return [
    el("div", { class: "inline" }, small("g", tr("그룹 ID")), small("a", tr("아티팩트 ID"))),
    el("div", { class: "inline" }, small("v", tr("버전")), small("p", tr("패키징")), small("c", tr("분류자"))),
    checkbox(k("pom"), tr("pom 파일이 없으면 만들어 넣기"), true)];
  return small("path", tr("저장소 안 경로"));
}
function regRow(it) {
  const remove = el("button", { type: "button", class: "btn ghost", "aria-label": tr("목록에서 빼기"), title: tr("목록에서 빼기"), onclick: () => { regDiscard(it); S.ui.reg = regItems().filter((x) => x !== it); clearDraft(`reg.${it.id}.`); renderMain(); } }, icon("x"));
  const head = el("div", { class: "reg-name" }, el("b", {}, it.file.name), el("small", {}, fmtBytes(it.file.size), it.det ? `, ${tr(REG_KIND[it.det.type])}` : "", it.det?.type === "archive" ? `, ${tr("파일 {count}개", cnt(it.det.files))}` : ""));
  let body;
  if (it.state === "uploading") body = [el("div", { class: "progress", id: `reg-${it.id}` }, el("i", { style: "width:0%" }))];
  else if (it.state === "done") body = [el("span", { class: "st", style: "--c:var(--ok)" }, it.result)];
  else if (!it.det) body = [el("button", { type: "button", class: "btn", "data-mut": "", onclick: () => regUpload(it) }, tr("다시 올리기"))];
  else if (it.det.error) {
    const why = { why: it.det.error };
    body = [el("p", { class: "err" }, it.det.type === "pypi" ? tr("Python 패키지로 넣을 수 없어요: {why}", why)
      : it.det.type === "go" ? tr("Go 모듈로 넣을 수 없어요: {why}", why)
      : it.det.type === "helm" ? tr("Helm 차트로 넣을 수 없어요: {why}", why)
      : it.det.type === "mcp" ? tr("MCP 서버로 넣을 수 없어요: {why}", why)
        : tr("skill 패키지로 넣을 수 없어요: {why}", why))];
  }
  else {
    const repo = regRepo(it);
    body = [
      repo ? field(tr("넣을 저장소"), select(regKey(it, "repo"), regRepos(it).map((r) => [r.name, `${r.name}, ${r.format}`]), repo.name, () => renderMain()))
        : el("p", { class: "err" }, tr("이 파일을 넣을 hosted 저장소가 없어요.")),
      el("div", { class: "reg-fields" }, regFields(it, repo))];
  }
  return el("div", { class: "reg-row" }, head, el("div", { class: "reg-body" }, body, it.error ? el("p", { class: "err" }, it.error) : null), remove);
}
function regBox() {
  const items = regItems();
  const ready = items.filter((x) => x.state === "ready").length;
  const pick = el("input", { type: "file", multiple: true, hidden: "", id: "regFile", onchange: (e) => { regAdd([...e.target.files]); e.target.value = ""; } });
  const over = (on) => (e) => { e.preventDefault(); e.currentTarget.classList.toggle("over", on); };
  return el("div", { class: "sec" },
    el("div", { class: "drop", ondragover: over(true), ondragleave: over(false), ondrop: (e) => { over(false)(e); regAdd([...e.dataTransfer.files]); } },
      el("b", {}, tr("파일을 여기에 놓거나 선택해요")),
      el("small", {}, tr("jar, pom, npm 패키지, Python 패키지(whl, sdist), Go 모듈 zip, Helm 차트(tgz), MCP server.json, skill 패키지, 저장소 묶음(zip, tar.gz). 여러 개를 함께 넣을 수 있어요.")),
      el("button", { type: "button", class: "btn", "data-mut": "", onclick: () => pick.click() }, tr("파일 선택")), pick),
    items.map(regRow),
    items.length ? el("div", { class: "inline", style: "justify-content:flex-end;margin-top:12px" },
      el("button", { type: "button", class: "btn", onclick: () => { for (const it of items) { regDiscard(it); clearDraft(`reg.${it.id}.`); } S.ui.reg = []; renderMain(); } }, tr("비우기")),
      el("button", { type: "button", class: "btn primary", "data-mut": "", disabled: !ready || S.ui.regBusy, onclick: regRun }, tr("{count}개 등록", cnt(ready)))) : null);
}
PAGES.imports = {
  main() {
    const jobs = [...S.jobs.values()].reverse();
    const rows = jobs.map((j) => jobRow(j, true));
    return [bar(tr("파일 등록")), scroll(regBox(),
      el("div", { class: "sec" }, el("h3", {}, tr("작업"))),
      rows.length ? rows : el("div", { class: "empty" }, el("b", {}, tr("아직 작업이 없어요")), tr("반입, 캐시 만료, 정리, 블롭 GC, 번들 작업이 여기에 쌓여요.")))];
  },
  side() {
    const hosted = [...S.repos.values()].filter((r) => r.kind === "hosted");
    if (!hosted.length) return [pageTop(tr("파일 등록"), tr("서버 폴더 반입")), sec(null, el("p", { class: "note" }, tr("반입할 hosted 저장소가 없어요. 저장소 메뉴에서 먼저 만들어 주세요.")))];
    return [
      pageTop(tr("파일 등록"), tr("서버 폴더 반입"), el("p", { class: "note", style: "margin:2px 0 0" }, tr("서버에 있는 폴더를 저장소에 넣어요. 다른 Goatgan 서버에서 내보낸 번들은") + " ", el("a", { href: "#/bundles/import", style: "color:var(--accent)" }, tr("망분리 번들")), tr("에서 가져와요."))),
      sec(null,
        field(tr("넣을 저장소"), select("imp.repo", hosted.map((r) => [r.name, `${r.name}, ${r.format}`]), hosted[0].name)),
        field(tr("서버의 폴더 경로"), input("imp.dir", { placeholder: "/mnt/usb/m2/repository", spellcheck: "false", onchange2: () => { const b = $("impStart"); if (b) b.disabled = !(S.draft["imp.dir"] || "").trim(); } }), tr("USB나 공유 폴더를 서버에 붙인 경로예요.")),
        field(tr("앞에서 뺄 폴더 수"), input("imp.strip", { type: "number", min: "0" }, "0"), tr("묶음 안 경로가 repository/com/... 처럼 시작하면 1이에요.")),
        el("button", { type: "button", class: "btn primary", id: "impStart", "data-mut": "", disabled: !(S.draft["imp.dir"] || "").trim(), onclick: (e) => startImport(e.currentTarget) }, tr("반입 시작"))),
    ];
  },
};
async function startImport(btn) {
  const repo = draft("imp.repo"), strip = Number(draft("imp.strip", "0")) || 0;
  const r = await act(btn, () => send("import.dir", { repo, dir: S.draft["imp.dir"].trim(), strip }), tr("반입을 시작했어요. 작업 목록에서 진행을 볼 수 있어요."));
  if (r) delete S.draft["imp.dir"];
  renderSide();
}

/* ---------- 망분리 번들 ----------
 * 번들 폴더(<data>/bundles)의 파일은 주제가 아니라 bundle.list 명령으로 받아요. 이 화면을 열 때,
 * 번들 작업이 끝날 때, 올리거나 지운 뒤에 다시 받아요(architecture.md 9장, control-ui.md 4.4). */
const bundleUrl = (file) => `/api/admin/bundles/${encodeURIComponent(file)}`;
function loadBundles(force) {
  if (S.conn !== "open" || S.bundlesLoading || (S.bundles && !force)) return;
  S.bundlesLoading = true;
  send("bundle.list").then((d) => { S.bundles = d.bundles; }, (e) => { S.bundles = S.bundles || []; toast(e.message, true); })
    .finally(() => { S.bundlesLoading = false; if (S.route.page === "bundles") render(); });
}
const downloadBtn = (file, label = tr("내려받기")) => el("a", { class: "btn", href: bundleUrl(file), download: file, title: tr("{file} 내려받기", { file }), "aria-label": tr("{file} 내려받기", { file }), onclick: (e) => e.stopPropagation() }, icon("in", "width:14px;height:14px"), label);
PAGES.bundles = {
  main() {
    loadBundles();
    const jobs = [...S.jobs.values()].filter(isBundleJob).reverse();
    const files = S.bundles || [];
    const body = [el("div", { class: "grouph" }, tr("작업"), el("span", {}, jobs.length || ""))];
    body.push(...(jobs.length ? jobs.map((j) => jobRow(j, true)) : [el("p", { class: "note", style: "padding:0 20px" }, tr("아직 내보내거나 가져온 번들이 없어요."))]));
    body.push(el("div", { class: "grouph" }, tr("번들 폴더"), el("span", {}, files.length || "")));
    body.push(...(!S.bundles ? [el("p", { class: "note", style: "padding:0 20px" }, tr("번들 폴더를 읽는 중이에요."))]
      : files.length ? files.map((b) => {
        const on = S.route.id === "file" && S.route.tab === b.file;
        const open = () => go(`#/bundles/file/${encodeURIComponent(b.file)}`);
        return el("div", { class: "row" + (on ? " on" : ""), style: "grid-template-columns:18px minmax(0,1fr) 90px 90px auto", role: "link", tabindex: "0", onclick: open, onkeydown: (e) => { if (e.key === "Enter") open(); } },
          icon("file"), el("span", { class: "name mono", style: "font-weight:400;font-size:12.5px" }, b.file),
          el("span", { class: "m num" }, fmtBytes(b.size)), el("span", { class: "m num" }, fmtAgo(b.modifiedAt)), downloadBtn(b.file));
      }) : [el("p", { class: "note", style: "padding:0 20px" }, tr("번들 폴더가 비어 있어요. 내보낸 번들이 여기에 쌓이고, 올린 번들은 가져오고 나면 지워져요."))]));
    return [bar(tr("망분리 번들"), el("span", { class: "m muted", style: "font-size:12.5px" }, tr("외부망 서버에서 내보내고, USB로 옮겨 내부망 서버에서 가져와요.")),
      el("span", { class: "end" }, el("a", { class: "btn", href: "#/bundles/import" }, tr("가져오기")), el("a", { class: "btn primary", href: "#/bundles/export", "data-mut": "" }, tr("내보내기")))), scroll(...body)];
  },
  side() {
    const id = S.route.id;
    if (id === "job") return bundleJobPanel(S.jobs.get(Number(S.route.tab)));
    if (id === "file") return bundleFilePanel(S.route.tab);
    const tab = id === "import" ? "import" : "export";
    return [pageTop(tr("망분리 번들"), tab === "export" ? tr("번들 내보내기") : tr("번들 가져오기"),
      el("p", { class: "note", style: "margin:2px 0 0" }, tab === "export" ? tr("이 서버의 파일을 tar 파일로 묶어요. 내려받아 USB로 옮겨요.") : tr("다른 Goatgan 서버에서 내보낸 번들을 이 서버의 저장소에 넣어요."))),
    tabs("#/bundles", [["export", tr("내보내기")], ["import", tr("가져오기")]], tab),
    tab === "export" ? bundleExportForm() : bundleImportForm()];
  },
};

function bundleExportForm() {
  const k = "bx.";
  const repos = [...S.repos.values()].filter((r) => r.kind !== "group").sort((a, b) => a.name.localeCompare(b.name));
  const picked = draft(k + "repos", []);
  const last = [...S.jobs.values()].filter((j) => j.name === "bundle.export" && j.state === "done" && j.result?.createdAt).pop();
  const periods = [["all", tr("전체")], ["7d", tr("최근 7일")], ["30d", tr("최근 30일")], ["date", tr("날짜부터")]];
  if (last) periods.splice(1, 0, ["last", tr("지난 번들 이후")]);
  const period = draft(k + "period", "all");
  const split = draft(k + "split", "");
  return [
    sec(null,
      el("div", { class: "f" }, el("span", {}, tr("저장소")), el("small", {}, tr("고르지 않으면 group을 뺀 모든 저장소를 담아요. group은 파일이 없어서 멤버를 골라요.")),
        repos.length ? el("div", { class: "checks" }, repos.map((r) => el("label", { class: "check" },
          el("input", { type: "checkbox", checked: picked.includes(r.name), onchange: (e) => { S.draft[k + "repos"] = e.target.checked ? picked.concat(r.name) : picked.filter((x) => x !== r.name); renderSide(); } }),
          r.name, el("span", { class: "muted" }, `${r.format}, ${r.kind}, ${tr("{count}개", cnt(r.cache.assets))}`))))
          : el("small", {}, tr("내보낼 저장소가 없어요."))),
      field(tr("경로 접두사"), input(k + "prefix", { placeholder: tr("비우면 저장소 전체. 예: org/springframework/"), spellcheck: "false" }), tr("저장소 안 경로가 이것으로 시작하는 파일만 담아요.")),
      el("div", { class: "f" }, el("span", {}, tr("기간")),
        el("div", { class: "seg", role: "radiogroup", "aria-label": tr("기간") }, periods.map(([v, l]) => el("button", { type: "button", role: "radio", "aria-checked": String(period === v), onclick: () => { S.draft[k + "period"] = v; renderSide(); } }, l))),
        period === "date" ? input(k + "date", { type: "date", style: "margin-top:8px;max-width:180px" }) : null,
        el("small", {}, period === "last" ? tr("{time}에 만든 {name} 이후에 받거나 올린 파일만 담아요.", { time: new Date(last.result.createdAt * 1000).toLocaleString(I18N.lang), name: last.result.name }) : tr("그 뒤에 받거나 올린 파일만 담아요. 지난번에 옮긴 뒤로 바뀐 것만 옮길 때 써요."))),
      field(tr("파일 나누기"), select(k + "split", [["", tr("나누지 않기")], ["4000M", tr("4,000 MB씩 (FAT32 USB)")], ["1G", tr("1 GB씩")], ["custom", tr("직접 적기")]], "", () => renderSide()),
        tr("USB가 FAT32면 파일 하나가 4 GB를 넘을 수 없어요. 나눈 파일은 모두 같은 폴더에 두고 가져와요.")),
      split === "custom" ? field(tr("나눌 크기"), input(k + "splitCustom", { placeholder: "700M, 2G", spellcheck: "false" })) : null,
      field(tr("이름"), input(k + "name", { placeholder: tr("비우면 goatgan-bundle-날짜-시각"), spellcheck: "false", autocomplete: "off" }), tr("영문, 숫자, 점, 밑줄, 하이픈만 써요. 파일 이름은 이름.tar나 이름.part001.tar예요.")),
      el("button", { type: "button", class: "btn primary", "data-mut": "", disabled: period === "date" && !S.draft[k + "date"], onclick: (e) => startExport(e.currentTarget, last) }, tr("내보내기 시작"))),
  ];
}
async function startExport(btn, last) {
  const k = "bx.";
  const period = draft(k + "period", "all");
  let since = null;
  if (period === "7d" || period === "30d") since = period;
  if (period === "last" && last) since = last.result.createdAt;
  if (period === "date") { const [y, m, d] = S.draft[k + "date"].split("-").map(Number); since = Math.floor(new Date(y, m - 1, d).getTime() / 1000); }
  const splitSel = draft(k + "split", "");
  const args = { repos: draft(k + "repos", []), prefix: (S.draft[k + "prefix"] || "").trim() };
  if (since != null) args.since = since;
  const split = splitSel === "custom" ? (S.draft[k + "splitCustom"] || "").trim() : splitSel;
  if (split) args.splitSize = split;
  const name = (S.draft[k + "name"] || "").trim();
  if (name) args.name = name;
  const r = await act(btn, () => send("bundle.export", args), tr("내보내기를 시작했어요."));
  if (r) { delete S.draft[k + "name"]; go(`#/bundles/job/${r.jobId}`); }
}

function bundleImportForm() {
  const k = "bi.";
  const files = S.bundles || [];
  const mode = draft(k + "mode", "upload");
  const up = S.ui.biFiles || [];
  const source = mode === "upload" ? field(tr("번들 파일"), el("input", { type: "file", class: "in", id: "biFile", multiple: true, accept: ".tar", onchange: (e) => { S.ui.biFiles = [...e.target.files]; renderSide(); } }),
      up.length ? up.map((f) => `${f.name}, ${fmtBytes(f.size)}`).join(" · ") : tr("파트가 여러 개면 모두 골라 주세요. 올린 파일은 다 가져오면 지우고 기록만 남겨요."))
    : mode === "folder" ? (files.length ? field(tr("번들 폴더의 파일"), select(k + "file", files.map((b) => [b.file, `${b.file}, ${fmtBytes(b.size)}`]), files[0].file), tr("파트가 여러 개면 어느 파트를 골라도 돼요."))
      : el("p", { class: "note" }, tr("번들 폴더가 비어 있어요. 파일을 올리거나 서버 경로를 적어 주세요.")))
    : field(tr("서버의 파일 경로"), input(k + "path", { placeholder: "/media/usb/goatgan-bundle-20261125-093000.part001.tar", spellcheck: "false" }), tr("USB를 서버에 붙인 경로예요. 어느 파트를 적어도 되고, 나머지 파트는 같은 폴더에 있어야 해요."));
  const ready = mode === "upload" ? up.length > 0 : mode === "folder" ? files.length > 0 : (S.draft[k + "path"] || "").trim().startsWith("/");
  return [
    sec(null,
      el("div", { class: "seg", role: "radiogroup", "aria-label": tr("번들 위치"), style: "margin-bottom:14px" },
        [["upload", tr("파일 올리기")], ["folder", tr("번들 폴더")], ["path", tr("서버 경로")]].map(([v, l]) => el("button", { type: "button", role: "radio", "aria-checked": String(mode === v), onclick: () => { S.draft[k + "mode"] = v; renderSide(); } }, l))),
      source),
    sec(tr("넣을 저장소"),
      el("p", { class: "note", style: "margin:0 0 10px" }, tr("번들의 저장소는 이 서버의 같은 이름 저장소로 가요. 대상이 hosted면 업로드처럼 넣고(같은 릴리스는 덮어쓰지 않아요), proxy면 캐시로 넣어요.")),
      checkbox(k + "create", tr("이 서버에 없는 저장소는 hosted로 만들기"), false),
      field(tr("이름 바꿔 넣기"), textarea(k + "map", "", { rows: "2", placeholder: "npmjs = npm-local" }), tr("한 줄에 하나씩, 번들 저장소 = 이 서버 저장소. 비우면 같은 이름이에요.")),
      field(tr("가져올 저장소만"), input(k + "only", { placeholder: tr("비우면 번들의 저장소 전부. 쉼표로 나눠요."), spellcheck: "false" }))),
    sec(null,
      S.ui.biProg != null ? el("div", { class: "progress", style: "margin-bottom:12px" }, el("i", { style: `width:${(S.ui.biProg * 100).toFixed(0)}%` })) : null,
      S.ui.biErr ? el("p", { class: "err" }, S.ui.biErr) : null,
      el("button", { type: "button", class: "btn primary", "data-mut": "", disabled: !ready || S.ui.biProg != null, onclick: (e) => startBundleImport(e.currentTarget) }, mode === "upload" ? tr("올리고 가져오기") : tr("가져오기 시작"))),
  ];
}
function parseMap(text) {
  const map = {};
  for (const line of (text || "").split("\n")) {
    const t = line.trim(); if (!t) continue;
    const m = t.match(/^([^=\s]+)\s*(?:=|->|→)\s*([^=\s]+)$/);
    if (!m) throw new Error(tr("\"{line}\" 줄을 읽지 못했어요. 번들 저장소 = 이 서버 저장소 모양으로 적어 주세요.", { line: t }));
    map[m[1]] = m[2];
  }
  return map;
}
/* 파일을 고른 경우 PUT /api/admin/bundles/{file}로 하나씩 올린 뒤 bundle.import { file }을 보내요.
 * 번들 폴더에 같은 이름, 같은 크기의 파일이 이미 있으면 다시 올리지 않아요. */
async function startBundleImport(btn) {
  const k = "bi.";
  const mode = draft(k + "mode", "upload");
  S.ui.biErr = null;
  let map;
  try { map = parseMap(S.draft[k + "map"]); } catch (e) { S.ui.biErr = e.message; renderSide(); return; }
  const args = { map, create: !!draft(k + "create", false), repos: (S.draft[k + "only"] || "").split(",").map((x) => x.trim()).filter(Boolean) };
  btn.disabled = true;
  try {
    if (mode === "upload") {
      const files = S.ui.biFiles || [];
      /* 가져오면 지워지는 파일이 있어서 목록은 지금 것을 다시 받아요. */
      const have = new Map((await send("bundle.list")).bundles.map((b) => [b.file, b.size]));
      const total = files.reduce((a, f) => a + f.size, 0) || 1;
      let sent = 0, skipped = 0;
      S.ui.biProg = 0; renderSide();
      for (const f of files) {
        if (have.get(f.name) === f.size) { skipped++; sent += f.size; continue; }
        try {
          await xhrSend("PUT", bundleUrl(f.name), f, (p) => { S.ui.biProg = (sent + p * f.size) / total; const b = document.querySelector("#side .progress i"); if (b) b.style.width = `${(S.ui.biProg * 100).toFixed(0)}%`; });
        } catch (e) {
          if (!e) return;
          throw new Error(e.status === 409 ? tr("번들 폴더에 {file} 파일이 이미 있는데 크기가 달라요. 번들 폴더에서 지운 뒤 다시 올려 주세요.", { file: f.name })
            : e.status === 400 ? tr("{file}: 번들 파일 이름은 영문, 숫자, 점, 밑줄, 하이픈으로 된 .tar여야 해요.", { file: f.name }) : e.message);
        }
        sent += f.size;
      }
      if (skipped) toast(tr("번들 폴더에 이미 있는 파일 {count}개는 다시 올리지 않았어요.", cnt(skipped)));
      loadBundles(true);
      args.file = files[0].name;
    } else if (mode === "folder") args.file = draft(k + "file", S.bundles?.[0]?.file);
    else args.path = S.draft[k + "path"].trim();
    const r = await send("bundle.import", args);
    toast(tr("가져오기를 시작했어요."));
    S.ui.biFiles = null; S.ui.biProg = null; delete S.draft[k + "path"];
    go(`#/bundles/job/${r.jobId}`);
  } catch (e) {
    S.ui.biErr = e.message || String(e);
    S.ui.biProg = null;
    if (btn.isConnected) btn.disabled = false;
    renderSide();
  }
}

function bundleJobPanel(j) {
  if (!j) return el("div", { class: "empty" }, el("b", {}, tr("작업을 찾지 못했어요")), tr("서버는 최근 작업 100개만 기억해요."));
  const exp = j.name === "bundle.export", r = j.result || {};
  const head = pageTop(exp ? tr("망분리 번들 / 내보내기") : tr("망분리 번들 / 가져오기"), exp ? (r.name || j.detail.replace(/(\.part\d+)?\.tar(, .*)?$/, "")) : j.detail,
    el("p", { class: "note", style: "margin:2px 0 0" }, tr("{user}, {time}에 시작", { user: j.by, time: new Date(j.startedAt * 1000).toLocaleString(I18N.lang) })));
  if (j.state === "running") return [head, sec(exp ? tr("내보내는 중") : tr("가져오는 중"),
    el("div", { style: "font-size:13px" }, tr("파일 {total}개 중 {done}개", { total: fmtN(j.total), done: fmtN(j.done) })), el("div", { class: "progress" }, el("i", { style: `width:${pct(j.done, j.total)}%` })),
    el("p", { class: "note" }, exp ? tr("다 쓰면 여기에서 내려받을 수 있어요. 멈추면 이번에 쓴 파일은 지워요.") : tr("멈추면 이미 넣은 파일은 남고, 메타데이터는 다시 만들어요.")),
    el("button", { type: "button", class: "btn", "data-mut": "", onclick: (e) => act(e.currentTarget, () => send("jobs.cancel", { jobId: j.id })) }, tr("멈추기")))];
  if (j.state === "failed") return [head, sec(tr("실패했어요"), el("p", { class: "err mono", style: "overflow-wrap:anywhere" }, j.error || tr("이유를 받지 못했어요.")), el("p", { class: "note" }, tr("자세한 내용은 서버 로그에 있어요.")))];
  if (j.state === "cancelled" && exp) return [head, sec(tr("멈췄어요"), el("p", { class: "note", style: "margin:0" }, tr("이번에 쓰던 파일은 지웠어요. 다시 내보내 주세요.")))];
  return exp ? exportResult(head, j, r) : importResult(head, j, r);
}
function exportResult(head, j, r) {
  const parts = r.parts || [];
  const exists = (f) => !S.bundles || S.bundles.some((b) => b.file === f);
  return [head,
    sec(null, el("dl", { class: "props" },
      el("dt", {}, tr("파일")), el("dd", {}, tr("{count}개", cnt(r.files || 0)), r.blobs != null && r.blobs !== r.files ? el("span", { class: "muted" }, "  " + tr("같은 내용을 빼면 {count}개", cnt(r.blobs))) : null),
      el("dt", {}, tr("크기")), el("dd", {}, fmtBytes(r.bytes || 0)),
      el("dt", {}, tr("저장소")), el("dd", {}, Object.entries(r.repos || {}).map(([n, c]) => el("span", { class: "tag" }, `${n} ${fmtN(c)}`))),
      r.createdAt ? [el("dt", {}, tr("만든 시각")), el("dd", {}, new Date(r.createdAt * 1000).toLocaleString(I18N.lang))] : null)),
    r.missing?.length ? sec(tr("빠진 파일"), el("p", { class: "note", style: "margin:0 0 6px;color:var(--warn)" }, tr("블롭 저장소에 내용이 없어서 {count}개를 뺐어요.", cnt(r.missing.length))), el("pre", { class: "snip" }, r.missing.slice(0, 20).join("\n"))) : null,
    sec(parts.length > 1 ? tr("내려받기, 파트 {count}개", cnt(parts.length)) : tr("내려받기"),
      parts.length ? el("div", { class: "files" }, parts.map((p) => el("div", { class: "fr", style: "grid-template-columns:18px minmax(0,1fr) auto auto" }, icon("file"),
        el("span", { class: "nm mono", title: `sha256 ${p.sha256}` }, p.file, el("br"), el("small", {}, `sha256 ${p.sha256.slice(0, 16)}…`)),
        el("small", { class: "num" }, fmtBytes(p.size)),
        el("span", { class: "acts" }, copyBtn(`${p.sha256}  ${p.file}`, "sha256"), exists(p.file) ? downloadBtn(p.file, "") : el("small", { class: "muted" }, tr("지움"))))))
        : el("p", { class: "note", style: "margin:0" }, tr("만든 파일이 없어요.")),
      el("p", { class: "note" }, tr("옮긴 뒤 sha256sum -c로 맞춰 볼 수 있어요. 내부망 서버의 망분리 번들 > 가져오기에서 파트를 모두 골라 올려요."))),
  ];
}
const IMPORT_COUNTS = [["imported", "새로 넣음", "var(--ok)"], ["unchanged", "이미 있음", "var(--idle)"], ["denied", "덮어쓰지 않음", "var(--warn)"], ["regenerated", "메타데이터 다시 만듦", "var(--fetch)"], ["failed", "실패", "var(--bad)"]];
function importResult(head, j, r) {
  const tot = Math.max(1, r.files || 0);
  const repos = Object.entries(r.repos || {});
  return [head,
    j.state === "cancelled" ? sec(null, el("p", { class: "note", style: "margin:0" }, tr("중간에 멈췄어요. {count}개는 이미 처리됐어요.", cnt(j.done)))) : null,
    sec(null, el("dl", { class: "props" },
      el("dt", {}, tr("원본 서버")), el("dd", { class: "mono" }, r.source || "-"),
      el("dt", {}, tr("번들 만든 시각")), el("dd", {}, r.createdAt ? new Date(r.createdAt * 1000).toLocaleString(I18N.lang) : "-"),
      el("dt", {}, tr("번들 파일")), el("dd", {}, tr("{count}개", cnt(r.files || 0))),
      r.created?.length ? [el("dt", {}, tr("새로 만든 저장소")), el("dd", {}, r.created.map((n) => el("a", { class: "tag", href: `#/repos/${encodeURIComponent(n)}/props` }, n)))] : null)),
    sec(tr("결과"), IMPORT_COUNTS.filter(([key]) => r[key]).map(([key, label, c]) => el("div", { class: "meter" }, el("span", { class: "st", style: `--c:${c}` }, tr(label)), el("i", { style: `--c:${c};width:${(r[key] / tot * 100).toFixed(1)}%` }), el("span", { class: "num" }, fmtN(r[key])))),
      r.denied ? el("p", { class: "note" }, tr("덮어쓰지 않음은 hosted 저장소에 같은 경로의 다른 내용이 있고 룰이 다시 올리기를 막은 파일이에요. 이 서버의 것을 그대로 뒀어요.")) : null,
      r.regenerated ? el("p", { class: "note" }, tr("메타데이터는 hosted 저장소가 스스로 다시 만들어서 번들의 것을 넣지 않았어요.")) : null),
    repos.length ? sec(tr("저장소별"), repos.map(([n, c]) => el("div", { class: "ev", style: "grid-template-columns:1fr auto;align-items:center" },
      el("span", {}, el("a", { href: `#/repos/${encodeURIComponent(n)}/files` }, n), c.from !== n ? el("span", { class: "muted" }, `  ← ${c.from}`) : null, el("span", { class: "muted" }, `  ${c.kind === "proxy" ? tr("캐시로") : tr("hosted로")}`)),
      el("small", { class: "num muted" }, [tr("새로 {count}", cnt(c.imported)), c.unchanged ? tr("있음 {count}", cnt(c.unchanged)) : "", c.denied ? tr("막힘 {count}", cnt(c.denied)) : "", c.failed ? tr("실패 {count}", cnt(c.failed)) : ""].filter(Boolean).join(" · "))))) : null,
    r.removed?.length ? sec(null, el("p", { class: "note", style: "margin:0" }, tr("올린 번들 파일은 다 쓰고 지웠어요: {files}", { files: r.removed.join(", ") }))) : null,
    r.errors?.length ? sec(tr("실패한 파일"), el("pre", { class: "snip" }, r.errors.join("\n")), r.failed > r.errors.length ? el("p", { class: "note" }, tr("처음 {count}개만 보여요.", cnt(r.errors.length))) : null) : null,
  ];
}
function bundleFilePanel(file) {
  const b = (S.bundles || []).find((x) => x.file === file);
  if (!b) return el("div", { class: "empty" }, el("b", {}, S.bundles ? tr("파일이 없어요") : tr("번들 폴더를 읽는 중이에요")), S.bundles ? tr("이미 지워졌을 수 있어요.") : "");
  const made = [...S.jobs.values()].find((j) => j.name === "bundle.export" && j.result?.parts?.some((p) => p.file === file));
  const part = made?.result.parts.find((p) => p.file === file);
  return [
    pageTop(tr("망분리 번들 / 번들 폴더"), file),
    sec(null, el("dl", { class: "props" },
      el("dt", {}, tr("크기")), el("dd", {}, fmtBytes(b.size)),
      el("dt", {}, tr("바뀐 시각")), el("dd", {}, new Date(b.modifiedAt * 1000).toLocaleString(I18N.lang)),
      part ? [el("dt", {}, "sha256"), el("dd", { class: "mono", style: "overflow-wrap:anywhere;font-size:12px" }, part.sha256)] : null,
      made ? [el("dt", {}, tr("내보낸 작업")), el("dd", {}, el("a", { class: "tag", href: `#/bundles/job/${made.id}` }, tr("{name}, 파트 {count}개", { ...cnt(made.result.parts.length), name: made.result.name })))] : null),
      el("div", { class: "inline", style: "margin-top:12px" }, downloadBtn(file),
        el("button", { type: "button", class: "btn", "data-mut": "", onclick: () => { S.draft["bi.mode"] = "folder"; S.draft["bi.file"] = file; go("#/bundles/import"); } }, tr("이 번들 가져오기")))),
    sec(tr("파일 삭제"),
      el("p", { class: "note", style: "margin:0 0 10px" }, tr("번들 폴더에서 이 파일만 지워요. 이미 가져온 저장소의 파일은 그대로예요.")),
      S.ui.delBundle === file
        ? el("div", { class: "inline" }, el("button", { type: "button", class: "btn danger solid", "data-mut": "", onclick: (e) => act(e.currentTarget, () => send("bundle.delete", { file }), tr("{file} 파일을 지웠어요.", { file })).then((ok) => { if (ok !== undefined) { S.bundles = S.bundles.filter((x) => x.file !== file); go("#/bundles"); } }) }, tr("지우기")), el("button", { type: "button", class: "btn", onclick: () => { S.ui.delBundle = null; renderSide(); } }, tr("취소")))
        : el("button", { type: "button", class: "btn danger", "data-mut": "", onclick: () => { S.ui.delBundle = file; renderSide(); } }, tr("파일 삭제"))),
  ];
}

/* ---------- 사용자 ---------- */
PAGES.users = {
  main() {
    const users = [...S.users.values()];
    const tokCount = (u) => [...S.tokens.values()].filter((t) => t.username === u).length;
    const rows = users.map((u) => {
      const on = S.route.id === u.username;
      return el("div", { class: "row" + (on ? " on" : ""), style: "grid-template-columns:24px minmax(0,1fr) 130px 150px 70px", role: "link", tabindex: "0",
        onclick: () => go(`#/users/${encodeURIComponent(u.username)}`), onkeydown: (e) => { if (e.key === "Enter") go(`#/users/${encodeURIComponent(u.username)}`); } },
        el("span", { class: "av", style: "width:24px;height:24px;font-size:11px" }, u.username.slice(0, 2)),
        el("span", { class: "name" }, u.username, u.username === S.hello?.user.name ? el("small", {}, tr("나")) : null),
        el("span", { class: "m" }, u.role),
        el("span", { class: "m" }, u.perms.length ? tr("저장소 {count}개에 따로 권한", cnt(u.perms.length)) : tr("역할대로")),
        el("span", { class: "m num" }, tr("토큰 {count}", cnt(tokCount(u.username)))));
    });
    return [bar(tr("사용자"), el("span", { class: "end" }, el("button", { type: "button", class: "btn primary", "data-mut": "", onclick: openNewUser }, icon("plus"), tr("새 사용자")))), scroll(rows)];
  },
  side() {
    const u = S.users.get(S.route.id);
    if (!u) return el("div", { class: "empty" }, el("b", {}, tr("사용자를 골라 주세요")), tr("역할, 비밀번호, 저장소 권한, 토큰을 여기서 다뤄요."));
    const me = u.username === S.hello?.user.name;
    const k = `user.${u.username}.`;
    const toks = [...S.tokens.values()].filter((t) => t.username === u.username);
    const repos = [...S.repos.values()];
    const permRows = u.perms.map((p) => el("div", { class: "ev", style: "grid-template-columns:1fr auto auto;align-items:center" },
      el("a", { href: `#/repos/${encodeURIComponent(p.repo)}/perms` }, p.repo), el("span", {}, tr(PERM_LABEL[p.perm])),
      el("button", { type: "button", class: "btn ghost", "data-mut": "", onclick: (e) => act(e.currentTarget, () => send("perms.revoke", { username: u.username, repo: p.repo }), tr("{repo} 권한을 뺐어요.", { repo: p.repo })) }, tr("빼기"))));
    const rest = repos.filter((r) => !u.perms.some((p) => p.repo === r.name));
    return [
      pageTop(tr("사용자"), u.username, el("p", { class: "note", style: "margin:2px 0 0" }, tr("{date}에 만들었어요.", { date: fmtDate(u.createdAt) }))),
      sec(tr("역할"),
        el("div", { class: "seg wrap", role: "radiogroup", "aria-label": tr("역할") }, ROLES.map((r) => el("button", { type: "button", role: "radio", "aria-checked": String(u.role === r), "data-mut": "", disabled: me && r !== "admin",
          onclick: (e) => { if (u.role !== r) act(e.currentTarget, () => send("users.update", { username: u.username, role: r }), tr("{user}의 역할을 {role}로 바꿨어요.", { user: u.username, role: r })); } }, r))),
        el("p", { class: "note" }, tr(ROLE[u.role]) + ".", me ? " " + tr("지금 로그인한 계정이라 admin에서 바꿀 수 없어요.") : "")),
      everyRepo(u.role) ? null : sec(tr("저장소 권한"),
        permRows.length ? permRows : el("p", { class: "note", style: "margin:0 0 10px" }, tr("따로 준 권한이 없어서 역할대로 적용돼요.")),
        rest.length ? el("div", { class: "inline", style: "margin-top:8px" },
          select(k + "repo", rest.map((r) => [r.name, r.name]), rest[0].name),
          select(k + "perm", [["read", tr("읽기")], ["write", tr("쓰기")], ["admin", tr("관리")]], "read"),
          el("button", { type: "button", class: "btn", "data-mut": "", onclick: (e) => { const r = draft(k + "repo"), p = draft(k + "perm"); act(e.currentTarget, () => send("perms.set", { username: u.username, repo: r, perm: p }), tr("{repo}에 {perm} 권한을 줬어요.", { repo: r, perm: tr(PERM_LABEL[p]) })).then(() => clearDraft(k + "repo")); } }, tr("주기"))) : null),
      sec([tr("토큰"), el("a", { class: "btn ghost", href: `#/tokens/new/${encodeURIComponent(u.username)}` }, icon("plus"), tr("새 토큰"))],
        toks.length ? toks.map((t) => el("div", { class: "ev", style: "grid-template-columns:1fr auto" }, el("a", { href: `#/tokens/${t.id}` }, t.name, el("span", { class: "muted" }, `  ${t.scopes.join(", ")}`)), el("time", {}, expiryText(t))))
          : el("p", { class: "note", style: "margin:0" }, tr("토큰이 없어요. CI나 빌드 서버에는 비밀번호 대신 토큰을 써요."))),
      sec(tr("비밀번호 바꾸기"),
        el("div", { class: "inline" }, input(k + "pw", { type: "password", autocomplete: "new-password", placeholder: passwordRules() }),
          el("button", { type: "button", class: "btn", "data-mut": "", onclick: (e) => changePassword(e.currentTarget, u.username, me, k) }, tr("바꾸기"))),
        el("p", { class: "note" }, me ? tr("내 비밀번호를 바꾸면 모든 브라우저에서 로그아웃돼요. 새 비밀번호로 다시 로그인해 주세요.") : tr("바꾸면 이 사용자의 콘솔 로그인이 모두 끝나요. 토큰은 그대로 써요."))),
      me ? null : sec(tr("사용자 삭제"),
        el("p", { class: "note", style: "margin:0 0 10px" }, tr("토큰 {count}개도 함께 폐기돼요. 그 토큰을 쓰는 빌드는 바로 실패해요.", cnt(toks.length))),
        S.ui.delUser === u.username
          ? el("div", { class: "inline" }, el("button", { type: "button", class: "btn danger solid", "data-mut": "", onclick: (e) => act(e.currentTarget, () => send("users.delete", { username: u.username }), tr("{user}을 지웠어요.", { user: u.username })) }, tr("{user} 지우기", { user: u.username })), el("button", { type: "button", class: "btn", onclick: () => { S.ui.delUser = null; renderSide(); } }, tr("취소")))
          : el("button", { type: "button", class: "btn danger", "data-mut": "", onclick: () => { S.ui.delUser = u.username; renderSide(); } }, tr("사용자 삭제"))),
    ];
  },
};
/* 비밀번호를 바꾸면 서버가 그 사용자의 세션을 지우고 콘솔 연결을 4401로 닫아요. 내 것이면 로그인 화면으로 가요. */
async function changePassword(btn, username, me, k) {
  if (me) S.ended = "password";
  const ok = await act(btn, () => send("users.update", { username, password: S.draft[k + "pw"] }), tr("비밀번호를 바꿨어요."));
  if (ok === undefined) { S.ended = null; return; }
  delete S.draft[k + "pw"]; renderSide();
}
function openNewUser() {
  clearDraft("nu."); S.ui.newErr = null;
  const d = $("dlg");
  const draw = S.dlgDraw = () => d.replaceChildren(el("form", { method: "dialog", onsubmit: async (e) => {
      e.preventDefault();
      try { await send("users.create", { username: (S.draft["nu.name"] || "").trim(), password: S.draft["nu.pw"] || "", role: draft("nu.role", "reader") }); d.close(); toast(tr("{user} 사용자를 만들었어요.", { user: S.draft["nu.name"] })); go(`#/users/${encodeURIComponent(S.draft["nu.name"].trim())}`); }
      catch (err) { S.ui.newErr = err.message; draw(); }
    } },
    el("div", { class: "dlg-h" }, tr("새 사용자")),
    el("div", { class: "dlg-b" },
      field(tr("아이디"), input("nu.name", { autocomplete: "off", spellcheck: "false", placeholder: "build-server" })),
      field(tr("처음 비밀번호"), input("nu.pw", { type: "password", autocomplete: "new-password", placeholder: passwordRules() }), tr("사용자에게 따로 알려 주세요. 로그인한 뒤 바꿀 수 있어요.")),
      el("div", { class: "f" }, el("span", {}, tr("역할")), el("div", { class: "seg wrap", role: "radiogroup", "aria-label": tr("역할") }, ROLES.map((r) => el("button", { type: "button", role: "radio", "aria-checked": String(draft("nu.role", "reader") === r), onclick: () => { S.draft["nu.role"] = r; draw(); } }, r))), el("small", {}, tr(ROLE[draft("nu.role", "reader")]) + ".")),
      S.ui.newErr ? el("p", { class: "err" }, S.ui.newErr) : null),
    el("div", { class: "dlg-f" }, el("button", { type: "button", class: "btn", onclick: () => d.close() }, tr("취소")), el("button", { type: "submit", class: "btn primary", "data-mut": "" }, tr("사용자 만들기")))));
  draw(); d.showModal(); setTimeout(() => $("d-nu_name")?.focus(), 0);
}

/* ---------- 토큰 ---------- */
function expiryText(t) {
  if (!t.expiresAt) return tr("만료 없음");
  return t.expiresAt < nowSec() ? tr("만료됨, {ago}", { ago: fmtAgo(t.expiresAt) }) : tr("{ago} 만료", { ago: fmtAgo(t.expiresAt) });
}
const BASE_SCOPES = [["read", "모든 저장소에서 받기"], ["write", "모든 저장소에 올리기와 지우기"], ["admin", "전부, 콘솔 포함"]];
const MANAGE_SCOPES = [
  ["repo:create", "저장소 만들기"], ["repo:delete", "저장소 지우기"], ["repo:edit", "저장소 설정과 관리 작업"],
  ["user:read", "사용자와 토큰 보기"], ["user:create", "사용자 만들기"], ["user:edit", "역할, 비밀번호, 권한, 토큰 바꾸기"], ["user:delete", "사용자 지우기"],
  ["system:read", "설정, 작업, 감사 기록 보기"], ["system:edit", "서버 설정, 번들, GC"],
];
const REPO_ACTION = { read: "받기", write: "올리기와 지우기", edit: "설정|저장소 범위" };
/* 이 사용자에게 그 범위가 조금이라도 쓸모가 있는지. admin 범위는 "역할이 하는 것 전부"예요. */
function roleUses(u, scope) {
  if (u.role === "admin" || scope === "admin" || scope === "read") return true;
  if (scope === "write") return everyRepo(u.role) || u.role === "deployer" || u.perms.some((p) => p.perm !== "read");
  const [head, name, action] = scope.split(":");
  if (head === "user") return u.role === "user_manager";
  if (head === "repo" && action === "read") return true;
  if (head === "repo" && action === "write") return effective(u, name)[0] !== "read";
  return u.role === "system_manager";
}
PAGES.tokens = {
  main() {
    const toks = [...S.tokens.values()].sort((a, b) => a.username.localeCompare(b.username) || b.createdAt - a.createdAt);
    const rows = toks.map((t) => {
      const on = String(t.id) === S.route.id;
      const expired = t.expiresAt && t.expiresAt < nowSec();
      return el("div", { class: "row" + (on ? " on" : ""), style: "grid-template-columns:minmax(0,1fr) 90px 150px 110px 100px", role: "link", tabindex: "0",
        onclick: () => go(`#/tokens/${t.id}`), onkeydown: (e) => { if (e.key === "Enter") go(`#/tokens/${t.id}`); } },
        el("span", { class: "name" }, t.name, el("small", {}, t.username, t.kept ? el("span", { class: "tag", title: tr("값을 보관해서 다시 볼 수 있어요.") }, tr("보관")) : null)),
        el("span", { class: "m" }, t.scopes.join(", ")),
        el("span", { class: "m st", style: `--c:${expired ? "var(--bad)" : "var(--ok)"}` }, expiryText(t)),
        el("span", { class: "m" }, t.lastUsedAt ? tr("{ago} 사용", { ago: fmtAgo(t.lastUsedAt) }) : tr("쓴 적 없음")),
        el("span", { class: "m num" }, fmtDay(t.createdAt)));
    });
    return [bar(tr("토큰"), el("span", { class: "m muted", style: "font-size:12.5px" }, tr("값을 보관한 토큰만 비밀번호를 다시 넣고 볼 수 있어요.")), el("span", { class: "end" }, el("a", { class: "btn primary", href: "#/tokens/new", "data-mut": "" }, icon("plus"), tr("새 토큰")))),
      scroll(rows.length ? rows : el("div", { class: "empty" }, el("b", {}, tr("토큰이 없어요")), tr("CI나 빌드 서버에는 비밀번호 대신 토큰을 만들어 써요.")))];
  },
  side() {
    if (S.route.id === "new" || !S.route.id) return newTokenPanel(S.route.tab);
    const t = S.tokens.get(Number(S.route.id));
    if (!t) return el("div", { class: "empty" }, el("b", {}, tr("토큰이 없어요")), tr("이미 폐기됐을 수 있어요."));
    const u = S.users.get(t.username);
    const eff = u ? t.scopes.filter((s) => roleUses(u, s)) : [];
    const reach = !u ? "" : eff.length < t.scopes.length
      ? tr("{scopes}. {role} 역할이 더 좁아서 나머지 범위는 쓸 수 없어요.", { scopes: eff.join(", ") || trx("없음|범위"), role: u.role })
      : t.scopes.includes("admin") && u.role !== "admin" ? tr("{role} 역할이 할 수 있는 것 전부예요.", { role: u.role })
      : tr("범위 그대로예요. 저장소별 권한과 겹치는 만큼만 써요.");
    return [
      pageTop(tr("토큰 / {user}", { user: t.username }), t.name),
      sec(null, el("dl", { class: "props" },
        el("dt", {}, trx("사용자|한 명")), el("dd", {}, el("a", { class: "tag", href: `#/users/${encodeURIComponent(t.username)}` }, t.username), u ? el("span", { class: "muted" }, u.role) : null),
        el("dt", {}, tr("범위")), el("dd", {}, t.scopes.map((s) => el("span", { class: "tag" }, s))),
        el("dt", {}, tr("실제 권한")), el("dd", {}, reach),
        el("dt", {}, tr("만든 날")), el("dd", {}, fmtDate(t.createdAt)),
        el("dt", {}, tr("만료")), el("dd", {}, t.expiresAt ? `${fmtDate(t.expiresAt)}, ${expiryText(t)}` : tr("만료 없음")),
        el("dt", {}, tr("마지막 사용")), el("dd", {}, t.lastUsedAt ? fmtAgo(t.lastUsedAt) : tr("쓴 적 없음")))),
      tokenValueSection(t),
      sec(tr("폐기"),
        el("p", { class: "note", style: "margin:0 0 10px" }, tr("폐기하면 이 토큰을 쓰는 빌드가 바로 401로 실패해요. 콘솔에 이 토큰으로 붙은 연결도 끊어요.")),
        S.ui.revoke === t.id
          ? el("div", { class: "inline" }, el("button", { type: "button", class: "btn danger solid", "data-mut": "", onclick: (e) => act(e.currentTarget, () => send("tokens.revoke", { id: t.id }), tr("{name} 토큰을 폐기했어요.", { name: t.name })).then((ok) => { if (ok !== undefined) go("#/tokens"); }) }, tr("폐기하기")), el("button", { type: "button", class: "btn", onclick: () => { S.ui.revoke = null; renderSide(); } }, tr("취소")))
          : el("button", { type: "button", class: "btn danger", "data-mut": "", onclick: () => { S.ui.revoke = t.id; renderSide(); } }, tr("토큰 폐기"))),
    ];
  },
};
/* 보관한 토큰 값은 비밀번호를 다시 넣어야 보여요. 받은 값은 이 화면에만 두고, 다른 토큰을 고르면 잊어요. */
function tokenValueSection(t) {
  if (!t.kept) return sec(tr("토큰 값"), el("p", { class: "note", style: "margin:0" }, tr("이 토큰은 값을 보관하지 않아서 다시 볼 수 없어요. 잃어버리면 폐기하고 새로 만들어 주세요.")));
  const shown = S.ui.revealed && S.ui.revealed.id === t.id ? S.ui.revealed.token : null;
  if (shown) return sec(tr("토큰 값"),
    el("div", { class: "secret" }, el("code", {}, shown), el("button", { type: "button", class: "btn", onclick: () => copyText(shown, tr("토큰을 복사했어요."), tr("토큰을 복사해 주세요.")) }, icon("copy", "width:14px;height:14px"), tr("복사"))),
    el("button", { type: "button", class: "btn", style: "margin-top:10px", onclick: () => { S.ui.revealed = null; renderSide(); } }, tr("숨기기")));
  const k = `tokv.${t.id}.`;
  const reveal = async (btn) => {
    const r = await act(btn, () => send("tokens.reveal", { id: t.id, password: S.draft[k + "pw"] || "" }));
    clearDraft(k);
    if (r) { S.ui.revealed = { id: t.id, token: r.token }; }
    renderSide();
  };
  return sec(tr("토큰 값"),
    el("p", { class: "note", style: "margin:0 0 10px" }, tr("값을 보관한 토큰이에요. 내 비밀번호를 다시 넣으면 보여요. 볼 때마다 감사 기록에 남아요.")),
    el("div", { class: "inline" },
      input(k + "pw", { type: "password", autocomplete: "current-password", placeholder: tr("내 비밀번호"), onkeydown: (e) => { if (e.key === "Enter") reveal(e.currentTarget.nextSibling); } }),
      el("button", { type: "button", class: "btn", "data-mut": "", onclick: (e) => reveal(e.currentTarget) }, tr("값 보기"))));
}
function newTokenPanel(forUser) {
  if (S.fresh) {
    const f = S.fresh;
    return [pageTop(tr("토큰"), tr("{name} 토큰을 만들었어요", { name: f.name })),
      sec(null,
        el("div", { class: "secret" }, el("code", {}, f.token), el("button", { type: "button", class: "btn", onclick: () => copyText(f.token, tr("토큰을 복사했어요."), tr("토큰을 복사해 주세요.")) }, icon("copy", "width:14px;height:14px"), tr("복사"))),
        el("p", { class: "note" }, f.kept ? tr("값을 보관했어요. 토큰 화면에서 비밀번호를 다시 넣으면 다시 볼 수 있어요.") : tr("이 값은 지금만 보여요. 서버에는 해시만 남아서 다시 볼 수 없어요. 잃어버리면 폐기하고 새로 만들어 주세요.")),
        el("button", { type: "button", class: "btn", style: "margin-top:12px", onclick: () => { const id = f.id; S.fresh = null; go(`#/tokens/${id}`); } }, tr("다 적었어요")))];
  }
  const users = [...S.users.values()];
  const k = "tok.";
  if (forUser && S.draft[k + "user"] !== forUser && S.users.has(forUser) && !S.ui.tokUserSet) { S.draft[k + "user"] = forUser; S.ui.tokUserSet = true; }
  const uname = draft(k + "user", users[0]?.username);
  const u = S.users.get(uname);
  const scopes = draft(k + "scopes", ["read"]);
  const tooWide = u ? scopes.filter((s) => !roleUses(u, s)) : [];
  const setScopes = (next) => { S.draft[k + "scopes"] = next; renderSide(); };
  const scopeBox = ([s, what]) => el("label", { class: "check", style: "margin-bottom:4px" },
    el("input", { type: "checkbox", id: idOf(k + s), checked: scopes.includes(s), onchange: (e) => setScopes(e.target.checked ? scopes.concat(s) : scopes.filter((x) => x !== s)) }),
    s, el("span", { class: "muted" }, trx(what)));
  const repos = [...S.repos.values()];
  const bound = scopes.filter((s) => s.split(":").length === 3);
  return [
    pageTop(tr("토큰"), tr("새 토큰"), el("p", { class: "note", style: "margin:2px 0 0" }, tr("비밀번호 대신 빌드 도구에 넣는 값이에요."))),
    sec(null,
      field(trx("사용자|한 명"), select(k + "user", users.map((x) => [x.username, `${x.username}, ${x.role}`]), uname, () => renderSide())),
      field(tr("이름"), input(k + "name", { placeholder: "jenkins", autocomplete: "off" }), tr("어디에 쓰는지 알 수 있게 지어 주세요.")),
      el("div", { class: "f" }, el("span", {}, tr("범위")),
        BASE_SCOPES.map(scopeBox),
        el("small", {}, tr("필요한 것만 주려면 아래에서 골라요.")),
        el("div", { class: "checks", id: idOf(k + "fine") }, MANAGE_SCOPES.map(scopeBox)),
        repos.length ? el("div", { class: "inline", style: "margin-top:8px" },
          select(k + "repo", repos.map((r) => [r.name, r.name]), repos[0].name),
          select(k + "action", Object.entries(REPO_ACTION), "read"),
          el("button", { type: "button", class: "btn", onclick: () => { const s = `repo:${draft(k + "repo")}:${draft(k + "action")}`; if (!scopes.includes(s)) setScopes(scopes.concat(s)); } }, tr("저장소 하나만 넣기"))) : null,
        bound.map((s) => scopeBox([s, tr("이 저장소에서 {action}", { action: trx(REPO_ACTION[s.split(":")[2]]) })])),
        tooWide.length ? el("small", { style: "color:var(--warn)" }, tr("{user}은 {role}라서 {scopes} 범위는 효과가 없어요.", { user: uname, role: u.role, scopes: tooWide.join(", ") })) : null),
      field(tr("만료"), select(k + "exp", [["30", tr("30일")], ["90", tr("90일")], ["365", tr("1년")], ["0", tr("만료 없음")]], "90")),
      el("div", { class: "f" }, checkbox(k + "keep", tr("값 보관하기"), false),
        el("small", {}, tr("에이전트나 서버에 넣어 두는 고정 토큰이면 켜요. 서버 키로 암호화해 두고, 관리자가 비밀번호를 다시 넣으면 볼 수 있어요."))),
      el("button", { type: "button", class: "btn primary", "data-mut": "", disabled: !(S.draft[k + "name"] || "").trim() || !scopes.length, onclick: (e) => createToken(e.currentTarget) }, tr("토큰 만들기"))),
  ];
}
async function createToken(btn) {
  const k = "tok.";
  const name = S.draft[k + "name"].trim();
  const keep = !!S.draft[k + "keep"];
  const r = await act(btn, () => send("tokens.create", { username: draft(k + "user"), name, scopes: draft(k + "scopes"), expiresInDays: Number(draft(k + "exp", "90")) || null, keep }));
  if (r) { S.fresh = { id: r.id, token: r.token, name, kept: keep }; clearDraft(k); S.ui.tokUserSet = false; renderSide(); }
}

/* ---------- 감사 기록 ---------- */
/* 감사 기록의 대상은 "사용자 / 저장소: 권한"처럼 나뉘어 와요. sep 앞뒤로 나눠요. */
const cut = (t, sep) => { const i = t.indexOf(sep); return i < 0 ? [t, ""] : [t.slice(0, i), t.slice(i + sep.length)]; };
const ACTION = {
  "repo.create": (t) => tr("{repo} 저장소를 만들었어요", { repo: t }), "repo.update": (t) => tr("{repo} 설정을 바꿨어요", { repo: t }), "repo.delete": (t) => tr("{repo} 저장소를 지웠어요", { repo: t }),
  "repo.disable": (t) => tr("{repo} 저장소를 비활성화했어요", { repo: t }), "repo.enable": (t) => tr("{repo} 저장소를 활성화했어요", { repo: t }),
  "asset.put": (t) => tr("{file} 파일을 올렸어요", { file: t.split("/").pop() }), "asset.put.denied": (t) => tr("{file} 파일을 다시 올리려 해서 거절했어요", { file: t.split("/").pop() }), "asset.delete": (t) => tr("{file} 파일을 지웠어요", { file: t.split("/").pop() }),
  "cache.evict": (t) => tr("{file} 파일을 캐시에서 뺐어요", { file: t.split("/").pop() }), "cache.invalidate": (t) => tr("{path} 캐시를 만료시켰어요", { path: t.replace(/\/$/, "") }), "cache.negative.clear": (t) => tr("{repo} 네거티브 캐시를 비웠어요", { repo: t }), "cache.prefetch": (t) => tr("원격 파일을 미리 받았어요, {target}", { target: t }),
  "update.upload": (t) => tr("업데이트 패키지를 올렸어요, {target}", { target: t }), "update.schedule": (t) => tr("{version} 업데이트를 예약했어요", { version: t }), "update.request": (t) => tr("{version} 업데이트를 시작했어요", { version: t }), "update.cancel": (t) => tr("{version} 업데이트를 취소했어요", { version: t }),
  "update.applied": (t) => tr("업데이트를 적용했어요, {target}", { target: t }), "update.rolledBack": (t) => tr("업데이트에 실패해서 되돌렸어요, {target}", { target: t }), "update.failed": (t) => tr("업데이트에 실패했어요, {target}", { target: t }),
  "import.dir": (t) => tr("서버 폴더를 반입했어요, {target}", { target: t }), "import.archive": (t) => tr("zip을 반입했어요, {target}", { target: t }), "job.cancel": (t) => tr("{job} 작업을 멈췄어요", { job: t }),
  "user.create": (t) => tr("{user} 사용자를 만들었어요", { user: t }), "user.delete": (t) => tr("{user} 사용자를 지웠어요", { user: t }),
  "user.role": (t) => { const [user, role] = cut(t, ": "); return tr("{user}의 역할을 {role}로 바꿨어요", { user, role }); }, "user.password": (t) => tr("{user}의 비밀번호를 바꿨어요", { user: t }),
  "user.password.reset": (t) => tr("{user}의 비밀번호를 메일 링크로 다시 정했어요", { user: t }), "user.profile": (t) => tr("계정 정보를 바꿨어요, {target}", { target: t }),
  "token.revokeAll": (t) => tr("토큰을 모두 폐기했어요, {target}", { target: t }),
  "perm.set": (t) => { const [user, rest] = cut(t, " / "); const [repo, perm] = cut(rest, ": "); return tr("{user}에게 {repo} {perm} 권한을 줬어요", { user, repo, perm }); },
  "perm.revoke": (t) => { const [user, repo] = cut(t, " / "); return tr("{user}에게서 {repo} 권한을 뺐어요", { user, repo }); },
  "token.create": (t) => { const [user, name] = cut(t, " / "); return tr("{user}의 {name} 토큰을 만들었어요", { user, name }); },
  "token.revoke": (t) => { const [user, name] = cut(t, " / "); return tr("{user}의 {name} 토큰을 폐기했어요", { user, name }); },
  "token.reveal": (t) => { const [user, name] = cut(t, " / "); return tr("{user}의 {name} 토큰 값을 봤어요", { user, name }); },
  "network.mode": (t) => tr("네트워크 모드를 {mode}으로 바꿨어요", { mode: { online: tr("온라인"), auto: tr("자동"), offline: tr("오프라인") }[t] || t }),
  "console.login": (t) => t ? tr("콘솔에 로그인했어요, {detail}", { detail: t }) : tr("콘솔에 로그인했어요"), "console.logout": () => tr("콘솔에서 로그아웃했어요"),
  "bundle.export": (t) => tr("번들 내보내기를 시작했어요, {target}", { target: t }), "bundle.import": (t) => tr("번들 가져오기를 시작했어요, {target}", { target: t }),
  "bundle.upload": (t) => tr("{file} 번들 파일을 올렸어요", { file: t }), "bundle.delete": (t) => tr("{file} 번들 파일을 지웠어요", { file: t }),
  "cleanup.run": (t) => tr("{repo} 정리를 시작했어요", { repo: t }), "gc.run": (t) => t === "dry-run" ? tr("블롭 GC를 미리 봤어요") : tr("블롭 GC로 회수를 시작했어요"),
  "blobs.verify": () => tr("블롭 검증을 시작했어요"),
};
const auditText = (a) => (ACTION[a.action] ? ACTION[a.action](a.target) : `${a.action} ${a.target}`);
/* 분류는 action 접두사 목록이에요. 지난 기록은 이 목록을 그대로 audit.query의 actions로 보내요. */
const AUDIT_GROUPS = [["all", "전체", []], ["repo", "저장소", ["repo."]],
  ["asset", "파일과 캐시", ["asset.", "cache.", "import.", "job.", "bundle.", "cleanup.", "gc.", "blobs."]],
  ["access", "사용자와 토큰", ["user.", "perm.", "token.", "console."]], ["network", "네트워크", ["network.", "rules."]]];
/* 지금 분류와 검색을 서버 조건으로 바꿔요. 검색어가 아는 사용자 이름과 똑같으면 그 사용자의 기록, 아니면 대상에 든 글자로 찾아요. */
function auditCond() {
  const q = (S.draft["audit.q"] || "").trim();
  const actions = AUDIT_GROUPS.find(([k]) => k === S.auditFilter)?.[2] || [];
  const user = q && S.users.has(q) ? q : "";
  return { actions, user, target: user ? "" : q };
}
const auditMatch = (a, c) => (!c.actions.length || c.actions.some((p) => a.action.startsWith(p)))
  && (!c.user || a.username === c.user) && (!c.target || a.target.toLowerCase().includes(c.target.toLowerCase()));
/* 지난 기록: 실시간 창(S.audit)의 가장 오래된 id(cut)보다 앞선 기록을 audit.query로 받아요. 조건이 바뀌면 비우고 첫 페이지부터 다시 받아요. */
function auditPast(c) {
  if (!S.auditReady) return null;
  const key = JSON.stringify(c);
  if (S.auditPast?.key !== key) {
    const p = S.auditPast = { key, c, entries: [], next: undefined, cut: S.audit[0]?.id ?? null, at: null, loading: true, failed: false };
    p.at = p.cut;
    clearTimeout(S.auditTimer); // 검색 칸에 치는 동안에는 기다렸다가 한 번만 보내요.
    S.auditTimer = setTimeout(() => fetchAuditPast(p, p.cut), 250);
  }
  return S.auditPast;
}
function fetchAuditPast(p, before) {
  if (S.auditPast !== p) return;
  p.at = before; p.failed = false;
  if (before == null) { p.loading = false; p.next = null; if (S.route.page === "audit") renderMain(); return; } // 기록이 하나도 없어요.
  p.loading = true;
  send("audit.query", { ...p.c, before }).then((d) => {
    if (S.auditPast !== p) return;
    const seen = new Set(p.entries.map((a) => a.id));
    p.entries.push(...d.entries.filter((a) => !seen.has(a.id))); p.next = d.next;
  }, (e) => { if (S.auditPast === p) p.failed = true; toast(e.message, true); })
    .finally(() => { if (S.auditPast === p) p.loading = false; if (S.route.page === "audit") renderMain(); });
}
/* 실시간 창에서 밀려난 기록은 지난 기록 맨 앞으로 옮겨요. 그래야 cut과 지난 기록 사이에 빈틈이 생기지 않아요. */
function auditSpill(a) {
  const p = S.auditPast;
  if (p && p.cut != null && a.id >= p.cut && auditMatch(a, p.c)) p.entries.unshift(a);
}
const auditFind = (id) => S.audit.find((x) => String(x.id) === id) || S.auditPast?.entries.find((x) => String(x.id) === id);
PAGES.audit = {
  main() {
    const c = auditCond();
    const f = S.auditFilter;
    const p = auditPast(c);
    const seen = new Set();
    const list = [...S.audit.filter((a) => auditMatch(a, c)).reverse(), ...(p?.entries || [])].filter((a) => !seen.has(a.id) && seen.add(a.id));
    const rows = list.map((a) => {
      const on = String(a.id) === S.route.id;
      return el("div", { class: "row" + (on ? " on" : ""), style: "grid-template-columns:24px minmax(0,1fr) 140px", role: "link", tabindex: "0", onclick: () => go(`#/audit/${a.id}`), onkeydown: (e) => { if (e.key === "Enter") go(`#/audit/${a.id}`); } },
        el("span", { class: "av", style: "width:24px;height:24px;font-size:11px" }, a.username.slice(0, 2)),
        el("span", { class: "name", style: "font-weight:400" }, el("b", { style: "font-weight:500" }, a.username), " ", auditText(a)),
        el("span", { class: "m num", title: new Date(a.at * 1000).toLocaleString(I18N.lang) }, fmtAgo(a.at)));
    });
    const more = !p ? null
      : p.loading ? el("div", { class: "more" }, el("button", { type: "button", class: "btn", disabled: true }, tr("불러오는 중…")))
      : p.failed ? el("div", { class: "more" }, el("button", { type: "button", class: "btn", onclick: () => fetchAuditPast(p, p.at) }, tr("다시 받기")))
      : p.next != null ? el("div", { class: "more" }, el("button", { type: "button", class: "btn", onclick: () => fetchAuditPast(p, p.next) }, tr("더 보기")))
      : rows.length ? el("p", { class: "note more" }, tr("더 오래된 기록이 없어요.")) : null;
    const chips = chipFilter(AUDIT_GROUPS.map(([k, l]) => [k, tr(l)]), f, (k) => { S.auditFilter = k; renderMain(); });
    return [bar(tr("감사 기록"), ...chips, el("span", { class: "end audit-q" }, input("audit.q", { placeholder: tr("사용자 이름이나 대상으로 찾기") }))),
      scroll(rows.length ? [...rows, more] : p?.loading ? more : el("div", { class: "empty" }, el("b", {}, tr("맞는 기록이 없어요")), tr("찾는 말을 줄이거나 다른 분류를 골라 보세요.")))];
  },
  side() {
    const a = auditFind(S.route.id);
    if (!a) return el("div", { class: "empty" }, el("b", {}, tr("기록을 골라 주세요")), tr("누가, 언제, 무엇을 바꿨는지 여기에 자세히 나와요."));
    return [pageTop(tr("감사 기록 / {action}", { action: a.action }), auditText(a)),
      sec(null, el("dl", { class: "props" },
        el("dt", {}, trx("사용자|한 명")), el("dd", {}, S.users.has(a.username) ? el("a", { class: "tag", href: `#/users/${encodeURIComponent(a.username)}` }, a.username) : a.username),
        el("dt", {}, tr("시각")), el("dd", {}, new Date(a.at * 1000).toLocaleString(I18N.lang)),
        el("dt", {}, tr("동작")), el("dd", { class: "mono" }, a.action),
        el("dt", {}, tr("대상")), el("dd", { class: "mono" }, a.target))),
      sec(tr("원본"), el("pre", { class: "snip" }, JSON.stringify(a, null, 2)))];
  },
};
/* 검색 칸은 입력할 때마다 목록을 다시 그려요. */
document.addEventListener("input", (e) => { if (e.target.id === "d-audit_q") renderMain(); if (e.target.id?.startsWith("d-del_")) renderSide(); if (/^d-(tok_name|user_.*_pw|imp_dir|up_.*|bi_path|bx_date)$/.test(e.target.id || "") || /^d-cl_/.test(e.target.id || "")) renderSide(); });

/* ---------- 네트워크와 설정 ---------- */
PAGES.settings = {
  main() {
    return [bar(tr("네트워크와 설정")), scroll(el("div", { style: "max-width:640px" },
      netSection(S.network),
      endpointSection(),
      firewallSection(),
      gcSection(),
      verifySection(),
      sec(tr("원격 확인"), el("p", { class: "note", style: "margin:0" }, tr("확인 주소와 간격은 설정 파일 goatgan.yaml의 network 항목(probeUrl, probeInterval)에서 바꿔요. 자동 모드에서 두 번 연속 실패하면 끊어요."))),
      sec(tr("서버"), el("dl", { class: "props" },
        el("dt", {}, tr("이름")), el("dd", {}, S.hello ? S.hello.server.name : "-"),
        el("dt", {}, tr("버전")), el("dd", {}, S.hello ? S.hello.server.version : "-"),
        el("dt", {}, tr("실행")), el("dd", {}, S.service ? tr("{date}부터", { date: fmtDate(S.service.startedAt) }) : "-"),
        el("dt", {}, tr("형식")), el("dd", {}, (S.hello?.formats || []).map((f) => el("span", { class: "tag" }, f))),
        el("dt", {}, tr("콘솔 연결")), el("dd", {}, "WebSocket, goatgan.console.v1"))),
      sec(tr("내 계정"), el("dl", { class: "props" },
        el("dt", {}, trx("로그인|계정")), el("dd", {}, S.me ? `${S.me.username}, ${S.me.role}` : "-"),
        el("dt", {}, tr("세션")), el("dd", {}, tr("로그인하고 12시간 동안 유지돼요. 서버를 다시 시작해도 이어져요."))),
        el("button", { type: "button", class: "btn", style: "margin-top:12px", onclick: logout }, tr("로그아웃"))),
    ))];
  },
  side: null,
};

/* 서버 주소 (architecture.md 8.2). 설정 파일 값을 콘솔에서 바꿔 DB에 둬요. 듣는 주소는 바로 새로 열고 이전 주소는 10초 뒤 닫혀요. */
function endpointSection() {
  const ep = S.service?.endpoint;
  if (!ep) return sec(tr("서버 주소"), el("p", { class: "note", style: "margin:0" }, tr("서버 상태를 받는 중이에요.")));
  const listen = el("input", { class: "in mono", value: ep.listen, spellcheck: "false", "aria-label": tr("듣는 주소") });
  const base = el("input", { class: "in mono", value: ep.baseUrlGuessed ? "" : ep.baseUrl, placeholder: ep.baseUrl, spellcheck: "false", "aria-label": tr("서버 주소") });
  const from = (changed, file) => changed ? tr("콘솔에서 바꾼 값이에요. 설정 파일 값: {value}", { value: file || tr("(없음)") }) : tr("설정 파일 값이에요.");
  const save = (values) => async (e) => {
    const before = ep;
    const ok = await act(e.currentTarget, () => send("server.setEndpoint", values), tr("서버 주소를 저장했어요."));
    if (!ok) return;
    const to = movedConsole(before, S.service?.endpoint);
    S.ui.firewall = undefined;
    if (to) { toast(tr("새 주소로 옮겨 가요: {url}", { url: to })); setTimeout(() => { location.href = to; }, 1500); }
    else render();
  };
  return sec(tr("서버 주소"),
    el("label", { class: "f" }, el("span", {}, tr("서버 주소 (baseUrl)")), base,
      el("small", {}, tr("클라이언트 설정, 메일 링크, npm 웹 로그인, Docker 토큰에 쓰는 주소예요. 비우면 http://localhost:포트예요.")), el("small", {}, from(ep.baseUrlChanged, ep.fileBaseUrl))),
    el("label", { class: "f" }, el("span", {}, tr("듣는 주소 (listen)")), listen,
      el("small", {}, tr(":8081처럼 포트만 적거나 127.0.0.1:8081처럼 IP와 포트를 적어요. 바꾸면 바로 새 주소로 열고, 이전 주소는 10초 뒤에 닫혀요.")), el("small", {}, from(ep.listenChanged, ep.fileListen))),
    el("p", { class: "note", style: "margin:0 0 12px" }, tr("리버스 프록시 뒤에 있으면 프록시 설정도 함께 바꿔 주세요. 서버가 연 방화벽 포트는 새 포트로 옮겨요.")),
    el("div", { class: "inline" },
      el("button", { type: "button", class: "btn primary", "data-mut": "", onclick: (e) => save({ listen: listen.value.trim() || null, baseUrl: base.value.trim() || null })(e) }, tr("저장")),
      ep.listenChanged || ep.baseUrlChanged ? el("button", { type: "button", class: "btn", "data-mut": "", onclick: (e) => save({ listen: null, baseUrl: null })(e) }, tr("설정 파일 값으로 되돌리기")) : null));
}

/* 방화벽 (architecture.md 8.2). 서버가 OS 도구(netsh, firewall-cmd, ufw)로 확인해요. 화면을 열 때 한 번 물어봐요. */
function firewallSection() {
  const f = S.ui.firewall;
  if (f === undefined) {
    S.ui.firewall = null;
    send("server.firewall").then((r) => { S.ui.firewall = r; render(); }, (e) => { S.ui.firewall = { error: e.message }; render(); });
  }
  const refresh = el("button", { type: "button", class: "btn ghost", onclick: () => { S.ui.firewall = undefined; render(); } }, tr("다시 확인"));
  if (!f) return sec(tr("방화벽"), el("p", { class: "note", style: "margin:0" }, tr("방화벽 상태를 확인하는 중이에요.")));
  if (f.error) return sec(tr("방화벽"), el("p", { class: "err", style: "margin:0 0 10px" }, f.error), refresh);
  const note = (n) => /ufw answers only to root/.test(n) ? tr("ufw는 root만 확인할 수 있어요. 설치한 서비스는 root로 실행돼요.")
    : /no active firewalld or ufw/.test(n) ? tr("켜진 firewalld나 ufw가 없어요. 다른 방화벽이 포트를 막고 있으면 그쪽에서 열어 주세요.")
    : /Linux \(firewalld, ufw\) and Windows only/.test(n) ? tr("이 OS에서는 서버가 방화벽을 다루지 않아요. 필요하면 직접 열어 주세요.")
    : n;
  if (!f.firewall || !f.canChange && !f.allowed && f.note) {
    return sec(tr("방화벽"), el("p", { class: "note", style: "margin:0 0 10px" }, note(f.note)), refresh);
  }
  const set = (allow) => async (e) => {
    const r = await act(e.currentTarget, () => send("server.setFirewall", { allow }), allow ? tr("방화벽에서 허용했어요.") : tr("방화벽 규칙을 지웠어요."));
    if (r) { S.ui.firewall = r; render(); }
  };
  return sec(tr("방화벽"),
    el("dl", { class: "props" },
      el("dt", {}, tr("방화벽")), el("dd", {}, f.firewall === "windows" ? "Windows Defender" : f.firewall),
      el("dt", {}, tr("규칙")), el("dd", {}, f.scope === "program" ? tr("goatgan 프로그램 (모든 포트)") : tr("{port}/tcp 포트", { port: f.port })),
      el("dt", {}, tr("상태")), el("dd", {}, f.allowed ? tr("다른 PC에서 접속할 수 있어요.") : el("span", { style: "color:var(--warn)" }, tr("다른 PC에서 접속할 수 없어요.")))),
    f.scope === "port" ? el("p", { class: "note", style: "margin:0 0 12px" }, tr("포트 규칙이라 듣는 주소의 포트를 바꾸면 규칙도 새 포트로 옮겨요.")) : null,
    f.canChange ? null : el("p", { class: "note", style: "margin:0 0 12px" }, f.note ? note(f.note) : tr("방화벽을 바꾸려면 관리자 권한이 필요해요. 설치한 서비스는 관리자 권한으로 실행돼요.")),
    el("div", { class: "inline" },
      f.allowed
        ? el("button", { type: "button", class: "btn", "data-mut": "", disabled: !f.canChange, onclick: set(false) }, tr("허용 규칙 지우기"))
        : el("button", { type: "button", class: "btn primary", "data-mut": "", disabled: !f.canChange, onclick: set(true) }, tr("다른 PC에서 접속 허용")),
      refresh));
}

/* 블롭 GC (architecture.md 10.3). 미리보기(dryRun)도 작업으로 돌아요. 미리 본 결과가 있어야 회수 버튼이 나와요. */
const GC_ROWS = [
  ["unreferenced", "unreferencedBytes", "참조 없는 블롭", "어떤 파일도 가리키지 않는 내용이에요."],
  ["stray", "strayBytes", "DB가 모르는 파일", "블롭 저장소에만 남은 내용이에요."],
  ["spoolFiles", "spoolBytes", "오래된 임시 파일", "업로드, 반입, OCI 세션이 남긴 tmp 폴더의 파일이에요."],
  ["tempFiles", "tempBytes", "블롭 저장소 임시 파일", "쓰다 만 put-*, move-* 파일이에요."],
];
function gcResult(r) {
  const rows = [[tr("훑어본 블롭"), tr("{count}개", cnt(r.scanned))]];
  for (const [n, b, label, hint] of GC_ROWS) if (r[n]) rows.push([tr(label), el("span", { title: tr(hint) }, tr("{count}개, {size}", { ...cnt(r[n]), size: fmtBytes(r[b]) }))]);
  if (r.refsFixed) rows.push([tr("참조 수"), r.dryRun ? tr("{count}개를 고칠 거예요", cnt(r.refsFixed)) : tr("{count}개를 고쳤어요", cnt(r.refsFixed))]);
  if (r.young) rows.push([tr("남긴 새 파일"), tr("{count}개. DB에 없지만 만든 지 얼마 안 돼서 다음 GC로 미뤄요.", cnt(r.young))]);
  if (r.missing) rows.push([tr("없어진 내용"), el("span", { style: "color:var(--bad)" }, tr("{count}개. 파일은 있는데 블롭 저장소에 내용이 없어요. proxy 파일이면 지워서 다시 받게 해 주세요.", cnt(r.missing)))]);
  rows.push([r.dryRun ? tr("회수할 수 있는 용량") : tr("회수한 용량"), el("b", {}, fmtBytes(r.reclaimedBytes || 0))]);
  return [el("dl", { class: "props" }, rows.flatMap(([k, v]) => [el("dt", {}, k), el("dd", {}, v)])),
    r.missingSample?.length ? el("ul", { class: "sample mono" }, r.missingSample.map((p) => el("li", { title: p }, p))) : null,
    r.dryRun ? el("p", { class: "note" }, tr("저장소 임시 파일은 미리보기에서 세지 않아요.")) : null];
}
function gcSection() {
  const job = lastJob("gc", () => true);
  const running = job && job.state === "running";
  const lastRun = S.audit.filter((a) => a.action === "gc.run" && a.target !== "dry-run").pop();
  const start = (dryRun) => (e) => act(e.currentTarget, () => send("gc.run", { dryRun }), dryRun ? tr("블롭 GC 미리보기를 시작했어요. 다 세면 여기에 나와요.") : tr("회수를 시작했어요. 반입 메뉴의 작업 목록에서도 진행을 볼 수 있어요.")).then((ok) => { if (ok) { S.ui.gcHide = null; render(); } });
  const r = job && job.state === "done" && S.ui.gcHide !== job.id ? job.result || {} : null;
  let body;
  if (running) {
    body = el("div", { style: "font-size:13px" }, job.detail === "dry run" ? tr("미리 보려고 블롭을 세는 중이에요.") + " " : tr("회수하는 중이에요.") + " ", job.total ? tr("{total}개 중 {done}개를 봤어요.", { total: fmtN(job.total), done: fmtN(job.done) }) : "",
      el("div", { class: "progress" }, el("i", { style: `width:${pct(job.done, job.total)}%` })),
      el("button", { type: "button", class: "btn", style: "margin-top:8px", "data-mut": "", onclick: (e) => act(e.currentTarget, () => send("jobs.cancel", { jobId: job.id })) }, tr("멈추기")));
  } else if (r && r.dryRun) {
    const any = (r.reclaimedBytes || 0) > 0 || r.unreferenced || r.stray || r.spoolFiles || r.refsFixed;
    body = el("div", { class: any ? "confirm" : "confirm info" },
      el("div", { style: "margin-bottom:8px" }, tr("{ago}에 미리 본 결과예요.", { ago: fmtAgo(job.finishedAt) }), any ? " " + tr("회수하면 아래 내용을 지워요. 되돌릴 수 없어요.") : " " + tr("지금은 회수할 것이 없어요.")),
      gcResult(r),
      el("div", { class: "inline", style: "margin-top:8px" },
        any ? el("button", { type: "button", class: "btn danger solid", "data-mut": "", onclick: start(false) }, tr("회수하기")) : null,
        el("button", { type: "button", class: "btn", "data-mut": "", onclick: start(true) }, tr("다시 미리 보기")),
        el("button", { type: "button", class: "btn ghost", onclick: () => { S.ui.gcHide = job.id; render(); } }, tr("닫기"))));
  } else {
    body = [
      r ? el("div", { class: "confirm info", style: "margin:0 0 12px" }, el("div", { style: "margin-bottom:8px" }, tr("{ago}에 회수한 결과예요.", { ago: fmtAgo(job.finishedAt) }) + (r.cancelled ? " " + tr("도중에 멈췄어요.") : "")), gcResult(r)) : null,
      job && job.state === "failed" && S.ui.gcHide !== job.id ? el("p", { class: "err", style: "margin:0 0 10px" }, tr("지난 블롭 GC가 실패했어요. 서버 로그를 확인해 주세요.")) : null,
      el("button", { type: "button", class: "btn", "data-mut": "", onclick: start(true) }, tr("미리 보기")),
    ];
  }
  return sec(tr("저장 공간 회수 (블롭 GC)"),
    el("p", { class: "note", style: "margin:0 0 12px" }, tr("파일을 지워도 같은 내용을 쓰는 다른 파일이 있으면 블롭은 남아요. 아무도 쓰지 않는 블롭, DB가 모르는 파일, 오래된 임시 파일을 찾아 지워요. 업로드와 동시에 돌아도 안전해요. 먼저 미리 보고 회수해요.")),
    body,
    el("p", { class: "note" }, lastRun ? tr("마지막 회수는 {ago}, {user}.", { ago: fmtAgo(lastRun.at), user: lastRun.username }) : tr("아직 회수한 적이 없어요."), " " + tr("주기 실행은 설정 파일의 maintenance.gc.every에서 정해요.")));
}

/* 블롭 검증 (architecture.md 3.5). 모든 블롭을 다시 읽어 sha256 주소와 맞춰 봐요. 보고만 하고 고치거나 지우지 않아요. */
function verifySection() {
  const job = lastJob("blobs.verify", () => true);
  const running = job && job.state === "running";
  const r = job && job.state === "done" ? job.result || {} : null;
  const bad = r ? (r.corrupt || 0) + (r.missing || 0) : 0;
  let body;
  if (running) {
    body = el("div", { style: "font-size:13px" }, tr("블롭을 읽는 중이에요.") + " ", job.total ? tr("{total}개 중 {done}개를 봤어요.", { total: fmtN(job.total), done: fmtN(job.done) }) : "",
      el("div", { class: "progress" }, el("i", { style: `width:${pct(job.done, job.total)}%` })),
      el("button", { type: "button", class: "btn", style: "margin-top:8px", "data-mut": "", onclick: (e) => act(e.currentTarget, () => send("jobs.cancel", { jobId: job.id })) }, tr("멈추기")));
  } else {
    body = [
      r ? el("div", { class: bad ? "confirm" : "confirm info", style: "margin:0 0 12px" },
        el("div", { style: "margin-bottom:8px" }, tr("{ago}에 검증한 결과예요.", { ago: fmtAgo(job.finishedAt) }) + (r.cancelled ? " " + tr("도중에 멈췄어요.") : "")),
        el("dl", { class: "props" },
          el("dt", {}, tr("읽은 블롭")), el("dd", {}, tr("{count}개, {size}", { ...cnt(r.scanned), size: fmtBytes(r.bytes || 0) })),
          el("dt", {}, tr("내용이 바뀜")), el("dd", { style: r.corrupt ? "color:var(--bad)" : null }, tr("{count}개", cnt(r.corrupt || 0))),
          el("dt", {}, tr("내용이 없음")), el("dd", { style: r.missing ? "color:var(--bad)" : null }, tr("{count}개", cnt(r.missing || 0)))),
        r.bad?.length ? el("ul", { class: "sample mono" }, r.bad.map((b) => el("li", { title: b.sha256 }, `${b.sha256.slice(0, 12)} ${b.assets.join(", ") || tr("(파일 없음)")}`))) : null,
        bad ? el("p", { class: "note" }, tr("망가진 파일은 다시 올리거나, proxy 파일이면 지워서 다시 받게 해 주세요.")) : null) : null,
      job && job.state === "failed" ? el("p", { class: "err", style: "margin:0 0 10px" }, tr("지난 블롭 검증이 실패했어요. 서버 로그를 확인해 주세요.")) : null,
      el("button", { type: "button", class: "btn", "data-mut": "", onclick: (e) => act(e.currentTarget, () => send("blobs.verify", {}), tr("검증을 시작했어요. 블롭이 많으면 오래 걸려요.")) }, tr("검증하기")),
    ];
  }
  return sec(tr("블롭 검증"),
    el("p", { class: "note", style: "margin:0 0 12px" }, tr("저장한 내용을 모두 다시 읽어 sha256 주소와 같은지 확인해요. 디스크나 버킷에서 망가진 파일을 찾아 보고만 하고, 고치거나 지우지는 않아요.")),
    body);
}

/* =======================================================================
 * 업데이트 (architecture.md 14.5). 서명된 .update 파일을 올리고, 미리 보고, 비밀번호를 다시 넣어 적용하거나 예약해요.
 * 교체는 서버 밖의 업데이트 도우미가 해요. 서버가 다시 시작하는 동안 연결이 끊기고, 다시 붙으면 마지막 결과를 보여 줘요.
 * ======================================================================= */
const INSTALL_KIND = { archive: "압축 파일 (tar.gz, zip)", deb: "deb 패키지", rpm: "rpm 패키지", msi: "Windows 설치 프로그램 (msi)", container: "컨테이너 이미지" };
const UPDATE_REFUSED = {
  bad_package: "업데이트 패키지가 아니거나 망가진 파일이에요. 릴리스에서 받은 .update 파일인지 확인해 주세요.",
  bad_signature: "Goatgan Repo 릴리스 키로 서명되지 않은 패키지예요. 정식 릴리스에서 받은 파일만 올릴 수 있어요.",
  bad_checksum: "패키지 안의 파일이 서명된 내용과 달라요. 파일을 다시 받아 주세요.",
  wrong_platform: "다른 OS나 CPU용 패키지예요. 파일 이름의 OS와 CPU가 이 서버와 맞는지 확인해 주세요.",
  wrong_install: "이 서버의 설치 방식에 쓸 파일이 패키지에 없어요.",
  not_newer: "지금 버전보다 새 버전이 아니에요. 낮은 버전으로는 콘솔에서 내릴 수 없어요.",
  too_old_to_upgrade_from: "지금 버전에서 바로 올릴 수 없는 패키지예요. 릴리스 노트의 중간 버전을 먼저 적용해 주세요.",
};
const UPDATE_UPLOAD_ERR = {
  403: "비밀번호로 로그인한 관리자만 올릴 수 있어요.",
  409: "업데이트를 적용하는 중이라 올릴 수 없어요.",
  503: "원격 업데이트가 꺼져 있어요.",
};
/* "1.2.3"끼리 비교해요. 프리릴리스(-rc.1)는 같은 숫자의 정식보다 낮아요. */
function cmpVer(a, b) {
  const p = (v) => { const [core, pre] = String(v).split("-", 2); return [core.split(".").map(Number), pre]; };
  const [x, xp] = p(a), [y, yp] = p(b);
  for (let i = 0; i < 3; i++) if ((x[i] || 0) !== (y[i] || 0)) return (x[i] || 0) - (y[i] || 0);
  return xp === yp ? 0 : !xp ? 1 : !yp ? -1 : xp < yp ? -1 : 1;
}
const fmtWhen = (sec) => new Date(sec * 1000).toLocaleString(I18N.lang, { year: "numeric", month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" });
function loadUpdate(force) {
  if (!force && S.ui.upd !== undefined) return;
  if (S.conn !== "open") return;
  if (S.ui.upd === undefined) S.ui.upd = null;
  send("update.status").then((r) => { S.ui.upd = r; S.ui.updErr = null; render(); }, (e) => { S.ui.updErr = e.message; render(); });
}
/* 적용 중이거나 예약이 있으면 3초마다, 연결이 끊겼다 붙으면 바로 다시 물어봐요. */
setInterval(() => {
  if (!S.signedIn || S.route.page !== "update" || S.conn !== "open") return;
  const st = S.ui.upd;
  if (st === undefined) return render();
  if (S.ui.updWatch || st?.applying || st?.scheduled || S.ui.updLostAt) { S.ui.updLostAt = 0; loadUpdate(true); }
}, 3000);
setInterval(() => { if (S.route.page === "update" && S.conn !== "open" && S.ui.updWatch) S.ui.updLostAt = Date.now(); }, 1000);

PAGES.update = {
  main() {
    loadUpdate();
    const st = S.ui.upd;
    const body = st ? [
      updateVersionSection(st),
      st.applying || (S.ui.updWatch && S.conn !== "open") ? updateApplyingSection(st) : null,
      st.last ? updateLastSection(st) : null,
      st.applying ? null : st.staged ? updateStagedSection(st) : null,
      st.applying ? null : updateUploadSection(st),
      updateHowSection(st),
    ] : [sec(null, S.ui.updErr ? el("p", { class: "err", style: "margin:0" }, S.ui.updErr) : el("p", { class: "note", style: "margin:0" }, tr("업데이트 상태를 받는 중이에요.")))];
    return [bar(tr("업데이트")), scroll(el("div", { style: "max-width:680px" }, ...body))];
  },
  side: null,
};

function updateVersionSection(st) {
  const newer = st.latest && cmpVer(st.latest, st.current) > 0;
  return sec(tr("지금 버전"), el("dl", { class: "props" },
    el("dt", {}, tr("버전")), el("dd", { class: "mono" }, st.current),
    el("dt", {}, tr("설치 방식")), el("dd", {}, tr(INSTALL_KIND[st.installKind] || st.installKind)),
    el("dt", {}, tr("실행")), el("dd", {}, st.service ? tr("OS 서비스") : tr("서비스 없이 직접 실행")),
    el("dt", {}, tr("새 릴리스")), el("dd", {}, newer ? el("b", { style: "color:var(--accent)" }, tr("{version}이 나왔어요.", { version: st.latest }))
      : st.latest ? tr("최신 버전이에요.") : tr("확인하지 않아요. 설정 파일의 update.check를 켜면 하루에 한 번 확인해요."))));
}

function updateApplyingSection(st) {
  const v = st.applying?.version || S.ui.updWatch?.version;
  const lost = S.conn !== "open";
  return sec(tr("적용하는 중"), el("div", { class: "confirm info", style: "margin:0" },
    el("div", {}, tr("{version}을 적용하고 있어요.", { version: v }) + " " + (lost
      ? tr("서버가 다시 시작하는 동안 연결이 끊겼어요. 다시 연결되면 결과를 보여 줘요.")
      : tr("업데이트 도우미가 서버를 멈추고 바꾼 뒤 다시 시작해요. 보통 1분 안에 끝나요."))),
    el("div", { class: "progress" }, el("i", { style: "width:100%;opacity:.5" }))));
}

function updateLastSection(st) {
  const o = st.last;
  // 지켜보던 적용의 결과가 오면 그만 물어봐요.
  if (S.ui.updWatch && o.at >= S.ui.updWatch.at && !st.applying) S.ui.updWatch = null;
  const head = o.ok ? tr("{from}에서 {to}로 바꿨어요.", { from: o.from, to: o.to })
    : o.rolledBack ? tr("{to}로 바꾸지 못해서 {from}으로 되돌렸어요.", { from: o.from, to: o.to })
    : tr("{to}로 바꾸지 못했어요.", { to: o.to });
  const who = o.requestedBy ? tr("{ago}, {user} 요청", { ago: fmtAgo(o.at), user: o.requestedBy }) : fmtAgo(o.at);
  return sec(tr("마지막 업데이트"), el("div", { class: o.ok ? "confirm info" : "confirm", style: "margin:0" },
    el("div", { style: "margin-bottom:6px" }, el("b", {}, head), " ", el("span", { class: "muted" }, who)),
    o.ok ? null : el("p", { class: "mono", style: "margin:0 0 6px;font-size:12px;white-space:pre-wrap" }, o.message),
    o.ok ? null : el("p", { class: "note", style: "margin:0" }, o.rolledBack ? tr("서버는 이전 버전과 업데이트 전 DB로 돌아왔어요. 서버 로그와 위 메시지를 확인해 주세요.")
      : tr("자동으로 되돌리지 못했어요. 위 메시지대로 이전 패키지를 설치하고 DB를 백업에서 복사해 주세요.")),
    o.ok && S.bootVer && S.bootVer !== st.current ? el("div", { class: "inline", style: "margin-top:8px" },
      el("span", { class: "note", style: "margin:0" }, tr("콘솔 화면도 새 버전으로 바뀌었어요.")),
      el("button", { type: "button", class: "btn", onclick: () => location.reload() }, tr("새로 고침"))) : null));
}

function updateStagedSection(st) {
  const p = st.staged;
  const k = "upd.";
  const running = [...S.jobs.values()].filter((j) => j.state === "running").length;
  const ready = st.remote && st.helper;
  const when = draft(k + "when", "now");
  const needBackup = st.databaseServer && p.newMigrations.length > 0;
  const cancel = (e) => act(e.currentTarget, () => send("update.cancel"), st.scheduled ? tr("예약을 취소하고 올린 패키지를 지웠어요.") : tr("올린 패키지를 지웠어요.")).then((r) => { if (r) { S.ui.upd = r; render(); } });
  const apply = async (btn) => {
    let at = null;
    if (when === "later") {
      const v = S.draft[k + "at"];
      at = v ? Math.floor(new Date(v).getTime() / 1000) : NaN;
      if (!Number.isFinite(at) || at <= nowSec()) return toast(tr("앞으로 올 시각을 골라 주세요."), true);
    }
    if (needBackup && !S.draft[k + "backedUp"]) return toast(tr("DB를 백업했는지 확인해 주세요."), true);
    const r = await act(btn, () => send("update.apply", { version: p.version, at, password: S.draft[k + "pw"] || "", dbBackedUp: !!S.draft[k + "backedUp"] }),
      at ? tr("{when}에 적용하도록 예약했어요.", { when: fmtWhen(at) }) : tr("업데이트를 시작했어요. 곧 서버가 다시 시작해요."));
    delete S.draft[k + "pw"];
    delete S.draft[k + "backedUp"];
    if (r) {
      S.ui.upd = r;
      if (!at) S.ui.updWatch = { version: p.version, at: nowSec() - 5 };
    }
    render();
  };
  const scheduled = st.scheduled;
  return sec(tr("올린 패키지"),
    el("dl", { class: "props" },
      el("dt", {}, tr("바뀌는 버전")), el("dd", { class: "mono" }, `${st.current} → `, el("b", {}, p.version)),
      el("dt", {}, tr("설치할 파일")), el("dd", { class: "mono" }, p.file),
      el("dt", {}, tr("올린 때")), el("dd", {}, fmtAgo(p.uploadedAt)),
      el("dt", {}, tr("DB 변경")), el("dd", {}, p.newMigrations.length
        ? [tr("마이그레이션 {count}개", cnt(p.newMigrations.length)), el("ul", { class: "sample mono" }, p.newMigrations.map((m) => el("li", { title: m }, m)))]
        : tr("없어요")),
      p.notes ? [el("dt", {}, tr("릴리스 노트")), el("dd", { style: "white-space:pre-wrap" }, /^https?:\/\/\S+$/.test(p.notes.trim()) ? el("a", { href: p.notes.trim(), target: "_blank", rel: "noopener" }, p.notes.trim()) : p.notes)] : null),
    el("p", { class: "note", style: "margin:12px 0 10px" },
      st.databaseServer
        ? tr("적용하는 동안 서버가 멈춰요. 새 버전이 뜨지 않으면 이전 버전으로 되돌려요. DB 서버는 복사해 두지 않아요.")
        : tr("적용하는 동안 서버가 멈춰요. 바꾸기 전에 DB를 데이터 폴더의 backups에 복사해 두고, 새 버전이 뜨지 않으면 이전 버전으로 되돌려요."),
      p.newMigrations.length ? " " + (st.databaseServer
        ? tr("DB 마이그레이션이 있어서 적용한 뒤에는 이 화면에서 되돌릴 수 없어요. 되돌리려면 이전 패키지를 설치하고 DB를 백업에서 복원해요.")
        : tr("DB 마이그레이션이 있어서 되돌리면 업데이트 뒤에 바뀐 내용은 잃어요.")) : ""),
    running ? el("p", { class: "err", style: "margin:0 0 10px" }, tr("실행 중인 작업이 {count}개 있어요. 작업이 끝나야 적용할 수 있어요.", cnt(running)), " ", el("a", { href: "#/imports" }, tr("작업 보기"))) : null,
    st.service ? null : el("p", { class: "note", style: "margin:0 0 10px" }, tr("서비스로 실행하지 않아서 바꾼 뒤 서버를 직접 다시 시작해야 해요.")),
    scheduled ? el("div", { class: "confirm info", style: "margin:0 0 10px" }, tr("{when}에 적용하도록 예약돼 있어요. {user} 요청.", { when: fmtWhen(scheduled.notBefore), user: scheduled.requestedBy })) : null,
    !ready ? el("p", { class: "err", style: "margin:0 0 10px" }, !st.remote ? tr("원격 업데이트가 꺼져 있어서 적용할 수 없어요. 아래 켜는 방법을 봐 주세요.") : tr("업데이트 도우미가 준비되지 않아서 적용할 수 없어요. 아래 켜는 방법을 봐 주세요.")) : null,
    ready && !scheduled ? [
      needBackup ? el("div", { style: "margin-bottom:8px" }, checkbox(k + "backedUp", tr("DB 서버를 백업했어요"), false)) : null,
      el("div", { class: "inline", style: "margin-bottom:8px" },
        field(tr("언제"), select(k + "when", [["now", "지금"], ["later", "시각 정하기"]], "now", () => render())),
        when === "later" ? field(tr("적용할 시각"), input(k + "at", { type: "datetime-local" })) : null),
      el("div", { class: "inline" },
        input(k + "pw", { type: "password", autocomplete: "current-password", placeholder: tr("내 비밀번호"), "aria-label": tr("내 비밀번호"), onkeydown: (e) => { if (e.key === "Enter") apply(e.currentTarget.nextSibling); } }),
        el("button", { type: "button", class: "btn primary", "data-mut": "", disabled: when === "now" && running > 0, onclick: (e) => apply(e.currentTarget) }, when === "later" ? tr("예약하기") : tr("적용하기")),
        el("button", { type: "button", class: "btn", "data-mut": "", onclick: cancel }, tr("패키지 지우기"))),
      el("p", { class: "note" }, tr("소프트웨어를 설치하는 일이라 내 비밀번호를 다시 넣어요. 감사 기록에 남아요.")),
    ] : el("div", { class: "inline" }, el("button", { type: "button", class: "btn", "data-mut": "", onclick: cancel }, scheduled ? tr("예약 취소") : tr("패키지 지우기"))));
}

function updateUploadSection(st) {
  const up = S.ui.updUp;
  const pick = el("input", { type: "file", accept: ".update", hidden: "", onchange: (e) => { const f = e.target.files[0]; e.target.value = ""; if (f) uploadUpdate(f); } });
  return sec(tr("패키지 올리기"),
    el("p", { class: "note", style: "margin:0 0 10px" }, st.staged
      ? tr("다른 패키지를 올리면 지금 올라온 패키지 대신 써요. 거절된 파일은 지금 패키지를 지우지 않아요.")
      : tr("릴리스 페이지의 goatgan-<버전>-<OS>-<CPU>.update 파일을 올려요. 서명, 파일, OS, 버전을 확인한 뒤에 보관해요. 24시간 동안 적용하지 않으면 지워요.")),
    up ? el("div", { style: "font-size:13px" }, tr("{file} 올리는 중", { file: up.name }), up.p >= 1 ? " " + tr("서명을 확인하는 중이에요.") : ` ${Math.round(up.p * 100)}%`,
      el("div", { class: "progress" }, el("i", { style: `width:${(up.p * 100).toFixed(1)}%` })))
      : el("div", { class: "inline" }, pick, el("button", { type: "button", class: "btn", "data-mut": "", disabled: !st.remote, onclick: () => pick.click() }, icon("in", "width:14px;height:14px"), tr("파일 고르기"))),
    S.ui.updUpErr ? el("p", { class: "err" }, S.ui.updUpErr) : null,
    st.remote ? null : el("p", { class: "note" }, tr("원격 업데이트가 꺼져 있어서 올릴 수 없어요.")));
}

async function uploadUpdate(file) {
  S.ui.updUp = { name: file.name, p: 0 }; S.ui.updUpErr = null; render();
  try {
    await xhrSend("PUT", `/api/admin/update/packages/${encodeURIComponent(file.name)}`, file, (p) => { S.ui.updUp = { name: file.name, p }; renderMain(); });
    toast(tr("패키지를 확인하고 보관했어요."));
    S.ui.updUp = null;
    loadUpdate(true);
  } catch (e) {
    S.ui.updUp = null;
    if (!e) return render();
    let msg = UPDATE_UPLOAD_ERR[e.status] ? tr(UPDATE_UPLOAD_ERR[e.status]) : e.message;
    if (e.status === 400) {
      let err = "";
      try { err = JSON.parse(e.text).error || ""; } catch {}
      const code = err.split(":", 1)[0];
      msg = UPDATE_REFUSED[code] ? tr(UPDATE_REFUSED[code]) : tr("올린 파일을 받지 않았어요: {reason}", { reason: err });
    }
    S.ui.updUpErr = msg;
    render();
  }
}

function updateHowSection(st) {
  const off = !st.remote, noHelper = st.remote && !st.helper;
  const container = st.installKind === "container";
  const unsupported = !container && !st.service && st.installKind === "archive";
  return sec(tr("원격 업데이트 켜기"),
    el("dl", { class: "props" },
      el("dt", {}, tr("설정")), el("dd", {}, st.remote ? tr("켜짐 (update.remote: true)") : el("span", { style: "color:var(--warn)" }, tr("꺼짐"))),
      el("dt", {}, tr("업데이트 도우미")), el("dd", {}, st.helper ? tr("준비됨") : el("span", { style: "color:var(--warn)" }, tr("준비 안 됨")))),
    off ? el("p", { class: "note", style: "margin:10px 0 8px" }, tr("서버 관리자가 설정 파일 goatgan.yaml에 update.remote: true를 넣고 서버를 다시 시작해야 켜져요. 관리자 계정으로 서버에 소프트웨어를 설치하게 되는 기능이라 기본은 꺼져 있어요.")) : null,
    noHelper && !unsupported && !container ? [el("p", { class: "note", style: "margin:10px 0 6px" }, tr("Linux에서는 서버에서 한 번 아래 명령으로 업데이트 도우미를 켜요.")),
      el("div", { class: "inline" }, el("code", { class: "mono" }, "sudo systemctl enable --now goatgan-update.path"), copyBtn("sudo systemctl enable --now goatgan-update.path", "명령"))] : null,
    container ? el("p", { class: "note", style: "margin:10px 0 8px" }, tr("컨테이너로 실행하는 서버는 원격 업데이트를 쓸 수 없어요. 새 버전 태그의 이미지로 컨테이너를 다시 만들어 주세요.")) : null,
    unsupported ? el("p", { class: "note", style: "margin:10px 0 8px" }, tr("서비스로 설치하지 않은 서버는 원격 업데이트를 쓸 수 없어요. 서버에서 goatgan update --file <패키지>로 바꿔 주세요.")) : null,
    el("p", { class: "note", style: "margin:0" }, tr("인터넷에 닿는 서버는 서버에서 goatgan update로 바로 받아 바꿀 수도 있어요. 낮은 버전으로 내리는 것도 그 명령으로만 해요.")));
}

/* =======================================================================
 * 5. 찾기 창 (⌘K)
 * ======================================================================= */
const MENUS = [["overview", "개요"], ["live", "실시간 요청"], ["repos", "저장소"], ["imports", "파일 등록"], ["bundles", "망분리 번들"], ["users", "사용자"], ["tokens", "토큰"], ["audit", "감사 기록"], ["settings", "네트워크와 설정"], ["update", "업데이트"]];
let palSel = 0;
function palItems() {
  const q = $("palInput").value.trim().toLowerCase();
  const items = [
    ...MENUS.map(([k, l]) => ({ label: tr(l), hint: tr("메뉴"), href: `#/${k}` })),
    { label: tr("새 저장소 만들기"), hint: tr("동작"), run: openNewRepo },
    { label: tr("새 사용자 만들기"), hint: tr("동작"), run: openNewUser },
    { label: tr("새 토큰 만들기"), hint: tr("동작"), href: "#/tokens/new" },
    { label: tr("번들 내보내기"), hint: tr("동작"), href: "#/bundles/export" },
    { label: tr("번들 가져오기"), hint: tr("동작"), href: "#/bundles/import" },
    { label: tr("블롭 GC 미리 보기"), hint: tr("동작"), href: "#/settings" },
    ...[...S.repos.values()].map((r) => ({ label: r.name, hint: tr("저장소, {kind}", { kind: r.kind }), href: `#/repos/${encodeURIComponent(r.name)}/props` })),
    ...[...S.users.values()].map((u) => ({ label: u.username, hint: tr("사용자, {role}", { role: u.role }), href: `#/users/${encodeURIComponent(u.username)}` })),
  ];
  return q ? items.filter((x) => x.label.toLowerCase().includes(q) || x.hint.toLowerCase().includes(q)) : items.slice(0, 10);
}
function drawPalette() {
  const items = palItems(); palSel = Math.min(palSel, Math.max(0, items.length - 1));
  $("palList").replaceChildren(...(items.length ? items.map((x, i) => el("li", { role: "option", "aria-selected": String(i === palSel), onmousemove: () => { if (palSel !== i) { palSel = i; drawPalette(); } }, onclick: () => runPal(x) }, x.label, el("small", {}, x.hint)))
    : [el("li", { "aria-disabled": "true" }, tr("맞는 항목이 없어요."))]));
}
function runPal(x) { $("palette").close(); if (x.run) x.run(); else go(x.href); }
function openPalette() { $("palInput").value = ""; palSel = 0; drawPalette(); $("palette").showModal(); $("palInput").focus(); }
$("openPalette").addEventListener("click", () => { setNav(false); openPalette(); });
$("scrim").addEventListener("click", () => setNav(false));
addEventListener("keydown", (e) => {
  if (e.key !== "Escape" || e.defaultPrevented || document.querySelector("dialog[open]")) return;
  if ($("shell").classList.contains("nav-open")) return setNav(false);
  if (e.target.closest("input, textarea, select")) return;
  if (S.route.id && matchMedia("(max-width: 1100px)").matches) closeSide();
});
$("palInput").addEventListener("input", () => { palSel = 0; drawPalette(); });
$("palInput").addEventListener("keydown", (e) => {
  const items = palItems();
  if (e.key === "ArrowDown") { palSel = Math.min(items.length - 1, palSel + 1); drawPalette(); e.preventDefault(); }
  if (e.key === "ArrowUp") { palSel = Math.max(0, palSel - 1); drawPalette(); e.preventDefault(); }
  if (e.key === "Enter" && items[palSel]) { runPal(items[palSel]); e.preventDefault(); }
});
$("palette").addEventListener("click", (e) => { if (e.target === $("palette")) $("palette").close(); });
$("dlg").addEventListener("click", (e) => { if (e.target === $("dlg")) $("dlg").close(); });
if (!/Mac|iPhone|iPad/.test(navigator.platform)) $("kbdHint").textContent = "Ctrl K";
addEventListener("keydown", (e) => { if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") { e.preventDefault(); $("palette").open ? $("palette").close() : openPalette(); } });

/* =======================================================================
 * 6. 로그인. 세션은 HttpOnly 쿠키라 스크립트는 값을 몰라요.
 *    GET /api/admin/me로 살아 있는지 보고, 로그인·로그아웃은 /api/admin/login|logout이에요.
 *    쿠키로 보내는 쓰기 요청에는 X-Requested-With: goatgan을 꼭 붙여요(서버의 CSRF 검사).
 * ======================================================================= */
async function api(method, url, body) {
  const headers = { "X-Requested-With": "goatgan" };
  if (body !== undefined) headers["Content-Type"] = "application/json";
  try {
    const res = await fetch(url, { method, headers, body: body === undefined ? undefined : JSON.stringify(body), credentials: "same-origin", cache: "no-store" });
    let data = null; try { data = await res.json(); } catch {}
    return { status: res.status, data, retryAfter: Number(res.headers.get("Retry-After")) || 0 };
  } catch { return { status: 0, data: null }; }
}
const whoAmI = () => api("GET", "/api/admin/me");

const SIGNED_OUT = {
  expired: ["로그인이 만료됐어요. 다시 로그인해 주세요.", false],
  password: ["비밀번호를 바꿨어요. 새 비밀번호로 다시 로그인해 주세요.", true],
  logout: ["로그아웃했어요.", true],
  created: ["관리자를 만들었어요. 방금 정한 비밀번호로 로그인해 주세요.", true],
  taken: ["이미 관리자가 있어서 첫 설정은 닫혔어요. 로그인해 주세요.", true],
  forbidden: ["이 계정은 admin 역할이 아니라서 콘솔을 쓸 수 없어요. 저장소에서 받고 올리는 데는 그대로 쓸 수 있어요.", false],
};
/* 로그인 화면의 알림은 문구를 만드는 함수로 둬요. 언어를 바꾸면 다시 불러요. */
function loginMsg(text, info = false) { S.loginMsg = text ? { text, info } : null; drawLoginMsg(); }
function drawLoginMsg() {
  const m = $("loginMsg"), x = S.loginMsg;
  m.hidden = !x;
  if (x) { m.textContent = x.text(); m.classList.toggle("info", x.info); }
}
function showLogin(reason) {
  document.body.classList.remove("loading");
  document.body.classList.add("signed-out");
  const r = reason && SIGNED_OUT[reason];
  loginMsg(r && (() => tr(r[0])), r && r[1]);
  if ($("dlg").open) $("dlg").close();
  if ($("palette").open) $("palette").close();
  setTimeout(() => ($("loginUser").value ? $("loginPw") : $("loginUser")).focus(), 0);
}
/* 로그인이 끝났어요. 다시 연결하지 않고, 화면의 값은 지워요(다른 사람이 앉을 수 있어요). */
function signedOut(reason) {
  S.signedIn = false; S.ended = null;
  clearTimeout(S.retryTimer);
  const ws = S.ws; S.ws = null;
  if (ws) try { ws.close(1000); } catch {}
  S.pending.clear(); // 답을 기다리던 버튼은 화면과 함께 사라져요.
  S.conn = "closed"; S.hello = null; S.service = null; S.network = null;
  S.repos = new Map(); S.users = new Map(); S.tokens = new Map(); S.jobs = new Map(); S.audit = []; S.auditReady = false; S.auditPast = null; S.log = [];
  S.listing.clear(); S.draft = {}; S.ui = {}; S.fresh = null; S.bundles = null;
  $("loginPw").value = "";
  showLogin(reason);
}
function signedIn(me) {
  S.me = me; S.signedIn = true; S.attempt = 0;
  api("GET", "/api/account/options").then((r) => { if (r.status === 200) { S.passwordRules = r.data.passwordRules; render(); } });
  document.body.classList.remove("loading", "signed-out");
  render();
  connect();
}
async function logout() {
  S.ended = "logout";
  await api("POST", "/api/admin/logout");
  signedOut("logout");
}
$("logoutBtn").addEventListener("click", logout);
$("loginForm").addEventListener("submit", async (e) => {
  e.preventDefault();
  const btn = $("loginBtn");
  const username = $("loginUser").value.trim(), password = $("loginPw").value;
  const say = (text) => loginMsg(text);
  if (!username || !password) return say(() => tr("아이디와 비밀번호를 적어 주세요."));
  btn.disabled = true;
  const r = await api("POST", "/api/admin/login", { username, password });
  btn.disabled = false;
  if (r.status === 200) { $("loginPw").value = ""; loginMsg(null); return signedIn(r.data); }
  $("loginPw").value = ""; $("loginPw").focus();
  if (r.status === 401) return say(() => tr("아이디나 비밀번호가 맞지 않아요."));
  if (r.status === 403) return say(() => tr(SIGNED_OUT.forbidden[0]));
  if (r.status === 429) { const wait = r.retryAfter || r.data?.retryAfter || 1; return say(() => tr("로그인에 여러 번 실패해서 잠시 막았어요. {count}초 뒤에 다시 해 주세요.", cnt(wait))); }
  if (r.status === 0) return say(() => tr("서버에 닿지 않아요. 서버가 켜져 있는지 확인해 주세요."));
  say(() => tr("로그인하지 못했어요. 서버 로그를 확인해 주세요."));
});

/* 첫 관리자. 사용자가 아무도 없으면 로그인 대신 이 폼을 보여요(architecture.md 4.5).
 * 설정 코드는 서버가 첫 시작에 데이터 폴더의 setup.code와 시작 로그에 남겨요. 만들고 나면 같은 아이디로 바로 로그인해요. */
function setupMsg(text) {
  S.setupMsg = text;
  const m = $("setupMsg");
  m.hidden = !text; m.textContent = text ? text() : "";
}
function showSetup(st) {
  S.setup = st;
  document.body.classList.remove("loading");
  document.body.classList.add("signed-out");
  $("loginForm").hidden = true; $("setupForm").hidden = false;
  api("GET", "/api/account/options").then((r) => { if (r.status === 200) { S.passwordRules = r.data.passwordRules; drawSetupRules(); } });
  drawSetupRules();
  /* 서버가 도는 PC에서 연 브라우저는 설정 코드가 필요 없어요. */
  $("setupCodeRow").hidden = !st.codeRequired;
  const ep = st.endpoint;
  $("setupListen").value = ep.listen;
  $("setupBase").value = ep.baseUrlGuessed ? "" : ep.baseUrl;
  $("setupBase").placeholder = ep.baseUrl;
  setTimeout(() => (st.codeRequired ? $("setupCode") : $("setupUser")).focus(), 0);
}
/* 듣는 주소나 서버 주소가 바뀐 뒤 콘솔을 열 주소. 그대로면 null이에요.
 * 지금 server.baseUrl로 열었으면 새 baseUrl로, 아니면 지금 호스트에 새 포트로 가요. */
function movedConsole(before, after) {
  if (!before || !after || (before.listen === after.listen && before.baseUrl === after.baseUrl)) return null;
  const atBase = (() => { try { return new URL(before.baseUrl).origin === location.origin; } catch { return false; } })();
  if (atBase && !after.baseUrlGuessed) return after.baseUrl === before.baseUrl ? null : after.baseUrl + "/console/";
  if (before.listen === after.listen) return null;
  const port = after.listen.split(":").pop();
  return `${location.protocol}//${location.hostname}:${port}/console/`;
}
function drawSetupRules() { $("setupRules").textContent = tr("비밀번호: {rules}", { rules: passwordRules() }); }
function leaveSetup(reason) {
  $("setupForm").hidden = true; $("loginForm").hidden = false;
  showLogin(reason);
}
$("setupForm").addEventListener("submit", async (e) => {
  e.preventDefault();
  const btn = $("setupBtn");
  const needCode = S.setup?.codeRequired !== false;
  const setupCode = $("setupCode").value.trim(), username = $("setupUser").value.trim(), password = $("setupPw").value;
  if ((needCode && !setupCode) || !username || !password) return setupMsg(() => needCode ? tr("설정 코드, 아이디, 비밀번호를 모두 적어 주세요.") : tr("아이디와 비밀번호를 적어 주세요."));
  if (password !== $("setupPw2").value) { $("setupPw2").focus(); return setupMsg(() => tr("비밀번호 두 칸이 서로 달라요.")); }
  const before = S.setup?.endpoint;
  const listen = $("setupListen").value.trim(), baseUrl = $("setupBase").value.trim();
  const body = { setupCode, username, password };
  if (before && listen !== before.listen) body.listen = listen;
  if (before && baseUrl !== (before.baseUrlGuessed ? "" : before.baseUrl)) body.baseUrl = baseUrl;
  btn.disabled = true;
  const r = await api("POST", "/api/setup", body);
  if (r.status === 201) {
    const li = await api("POST", "/api/admin/login", { username, password });
    btn.disabled = false;
    $("setupPw").value = ""; $("setupPw2").value = ""; setupMsg(null);
    if (r.data?.endpointError) toast(tr("관리자는 만들었지만 서버 주소는 바꾸지 못했어요: {error}", { error: r.data.endpointError }), true);
    const to = movedConsole(before, r.data?.endpoint);
    if (to) { setupMsg(() => tr("관리자를 만들었어요. 새 주소로 옮겨 가요: {url}", { url: to })); setTimeout(() => { location.href = to; }, 1500); return; }
    if (li.status === 200) { $("setupForm").hidden = true; $("loginForm").hidden = false; history.replaceState(null, "", "#/overview"); S.route = parseRoute("#/overview"); return signedIn(li.data); }
    $("loginUser").value = username;
    return leaveSetup("created");
  }
  btn.disabled = false;
  if (r.status === 404) { $("loginUser").value = ""; return leaveSetup("taken"); }
  if (r.status === 403) { $("setupCode").focus(); return setupMsg(() => tr(r.data?.error?.includes("setup code") ? "설정 코드가 맞지 않아요. setup.code 파일의 값을 그대로 붙여 넣어 주세요." : "이 주소로는 만들 수 없어요. server.baseUrl, localhost, IP 주소 중 하나로 콘솔을 열어 주세요.")); }
  if (r.status === 429) { const wait = r.retryAfter || r.data?.retryAfter || 1; return setupMsg(() => tr("설정 코드가 여러 번 틀려서 잠시 막았어요. {count}초 뒤에 다시 해 주세요.", cnt(wait))); }
  if (r.status === 400) { const err = r.data?.error || ""; return setupMsg(() => /password/.test(err) ? tr("비밀번호가 규칙에 맞지 않아요. {rules}", { rules: passwordRules() }) : /user ?name|username/i.test(err) ? tr("아이디는 영문 소문자, 숫자, -, _, . 로 적어 주세요.") : tr("입력을 확인해 주세요: {error}", { error: err })); }
  if (r.status === 0) return setupMsg(() => tr("서버에 닿지 않아요. 서버가 켜져 있는지 확인해 주세요."));
  setupMsg(() => tr("관리자를 만들지 못했어요. 서버 로그를 확인해 주세요."));
});

/* 언어를 바꾸면 지금 보이는 것을 모두 다시 그려요. 고정 글자는 I18N이 data-i18n으로 바꿔요. */
function relabel() {
  drawLoginMsg();
  if (!$("setupForm").hidden) { drawSetupRules(); setupMsg(S.setupMsg); }
  if (S.signedIn) render();
  if ($("dlg").open && S.dlgDraw) S.dlgDraw();
  if ($("palette").open) drawPalette();
}

/* 시작 */
S.route = parseRoute(location.hash || "#/overview");
if (S.route.folder) S.ui.prefix = S.route.folder + "/";
(async () => {
  await I18N.ready;
  $("loginLang").replaceWith(I18N.switcher("lang"));
  $("setupLang").replaceWith(I18N.switcher("lang"));
  $("navLang").replaceWith(I18N.switcher("lang"));
  for (const id of ["loginTheme", "setupTheme", "navTheme"]) {
    const s = Theme.switcher("lang");
    $(id).replaceWith(s);
    I18N.apply(s.parentNode);
  }
  I18N.onChange(relabel);
  const r = await whoAmI();
  if (r.status === 200) return signedIn(r.data);
  if (r.status === 401) {
    const st = (await api("GET", "/api/setup")).data;
    if (st?.open) return showSetup(st);
  }
  showLogin(r.status === 403 ? "forbidden" : null);
})();
