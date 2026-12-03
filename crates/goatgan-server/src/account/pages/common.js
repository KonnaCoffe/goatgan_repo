function byId(id) { return document.getElementById(id); }

/* 주소는 상대 경로예요. 리버스 프록시가 하위 경로에 둬도 그대로 동작해요.
 * X-Requested-With는 다른 출처의 페이지가 붙일 수 없고, 브라우저의 비밀번호 창도 막아요. */
function api(method, path, body, auth) {
  var headers = { 'X-Requested-With': 'goatgan' };
  if (body !== undefined) headers['Content-Type'] = 'application/json';
  if (auth) headers.Authorization = auth;
  return fetch(path, {
    method: method,
    credentials: 'omit',
    headers: headers,
    body: body === undefined ? undefined : JSON.stringify(body)
  }).then(function (r) {
    return r.json().catch(function () { return {}; }).then(function (b) {
      return { ok: r.ok, status: r.status, body: b, retryAfter: r.headers.get('Retry-After') };
    });
  }, function () {
    return { ok: false, status: 0, body: {} };
  });
}

/* 화면에 쓴 안내는 글을 만드는 함수로 기억해 두었다가 언어를 바꾸면 다시 그려요. */
var shown = {};
function show(id, text) {
  shown[id] = typeof text === 'function' ? text : function () { return text; };
  byId(id).textContent = shown[id]();
}
function unshow(id) {
  delete shown[id];
  byId(id).textContent = '';
}

function say(id, text, ok) {
  byId(id).className = 'msg ' + (ok ? 'ok' : 'err');
  show(id, text);
}

function failure(r) {
  if (r.status === 0) return tr("서버에 연결하지 못했어요.");
  if (r.status === 429) {
    var n = Number(r.retryAfter);
    return n > 0 ? tr("요청이 많아요. {n}초 뒤에 다시 하세요.", { n: n }) : tr("요청이 많아요. 잠시 뒤에 다시 하세요.");
  }
  return tr("하지 못했어요: {error}", { error: r.body.error || r.status });
}

function rulesText(rules) {
  var kinds = [
    [rules.requireUppercase, "대문자"], [rules.requireLowercase, "소문자"],
    [rules.requireNumber, "숫자"], [rules.requireSymbol, "기호"]
  ].filter(function (k) { return k[0]; }).map(function (k) { return tr(k[1]); });
  var n = rules.minLength;
  return kinds.length
    ? tr("비밀번호는 {n}자 이상이고 {kinds}를 넣어야 해요.", { n: n, kinds: kinds.join(', ') })
    : tr("비밀번호는 {n}자 이상이에요.", { n: n });
}

/* 서버의 규칙을 안내문에 보여 줘요. 검사는 서버가 해요. */
var rules = null;
function drawRules() {
  if (!rules) return;
  var text = rulesText(rules);
  Array.prototype.forEach.call(document.querySelectorAll('.rules'), function (el) { el.textContent = text; });
}
function showRules(options) {
  if (!options.passwordRules) return;
  rules = options.passwordRules;
  drawRules();
}

/* data-i18n-rich 문구는 {이름} 자리에 data-slot="이름"인 자식 요소(코드, 링크)를 넣어요.
 * data-n이 있으면 그 수로 복수형을 골라요. */
function drawRich() {
  Array.prototype.forEach.call(document.querySelectorAll('[data-i18n-rich]'), function (el) {
    if (!el.slots) {
      el.slots = {};
      Array.prototype.forEach.call(el.querySelectorAll('[data-slot]'), function (s) { el.slots[s.dataset.slot] = s; });
    }
    var params = el.dataset.n == null ? undefined : { n: Number(el.dataset.n) };
    var parts = String(tr(el.dataset.i18nRich, params)).split(/\{(\w+)\}/);
    el.replaceChildren.apply(el, parts.map(function (p, i) {
      return i % 2 ? (el.slots[p] || '{' + p + '}') : document.createTextNode(p);
    }));
  });
}

/* 한 번 누르면 이전 안내를 지우고, 응답이 올 때까지 다시 못 누르게 해요. */
function onSubmit(id, handler) {
  var form = byId(id);
  form.addEventListener('submit', function (ev) {
    ev.preventDefault();
    var message = form.parentNode.querySelector('.msg');
    if (message) unshow(message.id);
    var button = form.querySelector('button');
    button.disabled = true;
    Promise.resolve(handler(form)).then(function () { button.disabled = false; });
  });
}

/* 언어 고르기는 오른쪽 위에 둬요. 언어를 받을 때까지 본문을 숨겨 한국어가 잠깐 보이지 않게 해요. */
(function () {
  function redraw() {
    drawRich();
    drawRules();
    Object.keys(shown).forEach(function (id) { byId(id).textContent = shown[id](); });
  }
  function reveal() { document.documentElement.classList.remove('i18n-wait'); }
  document.body.appendChild(I18N.switcher('lang'));
  redraw();
  I18N.onChange(redraw);
  I18N.ready.then(function () { I18N.apply(document); redraw(); }).then(reveal, reveal);
  setTimeout(reveal, 2000);
})();
