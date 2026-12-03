/* Goatgan Repo 화면 번역 런타임 (docs/architecture.md 6).
 *
 * 화면은 한국어로 쓰고, 그 한국어 문구를 키로 다른 언어의 문구를 찾아요.
 *   tr("저장소")                     문구
 *   tr("파일 {n}개", { n: 3 })        {이름} 자리 채우기. 값이 복수형 묶음이면 n으로 골라요.
 *   <h1 data-i18n>저장소</h1>         I18N.apply()가 글자를 바꿔요(처음 글자가 키).
 *   <input data-i18n-attr="placeholder,title" placeholder="…">  속성도 같아요.
 *   await I18N.ready                  첫 그리기 전에 기다려요.
 *   I18N.onChange(다시 그리는 함수)     언어를 바꾸면 불러요.
 *   I18N.switcher()                   언어 고르는 <select>를 만들어요.
 *
 * 고른 언어는 localStorage("goatgan.lang")에 둬요. 같은 서버의 모든 화면이 함께 따라요.
 * 처음에는 브라우저 언어 중 팩이 있는 것, 없으면 영어예요.
 * 팩에 없는 문구는 영어, 그래도 없으면 한국어 원문으로 보여요. */
(function () {
  "use strict";
  var SOURCE = "ko", FALLBACK = "en", KEY = "goatgan.lang";
  var script = document.currentScript;
  var base = window.GOATGAN_I18N_BASE || (script && script.src ? new URL(".", script.src).href : new URL("/i18n/", location.href).href);
  var langs = [{ lang: SOURCE, name: "한국어" }];
  var lang = SOURCE, dict = {}, fallback = {}, plural = null, subs = [];

  function get(path) {
    return fetch(base + path, { credentials: "omit" }).then(function (r) {
      if (!r.ok) throw new Error(path + " " + r.status);
      return r.json();
    });
  }
  function stored() { try { return localStorage.getItem(KEY); } catch (e) { return null; } }
  function store(l) { try { localStorage.setItem(KEY, l); } catch (e) { /* 저장할 수 없어도 이 화면에서는 바뀌어요 */ } }
  function has(l) { return langs.some(function (x) { return x.lang === l; }); }
  function pick() {
    var s = stored();
    if (s && has(s)) return s;
    var wanted = navigator.languages && navigator.languages.length ? navigator.languages : [navigator.language || ""];
    for (var i = 0; i < wanted.length; i++) {
      var w = String(wanted[i]);
      if (has(w)) return w;
      var primary = w.split("-")[0].toLowerCase();
      if (has(primary)) return primary;
    }
    return has(FALLBACK) ? FALLBACK : SOURCE;
  }

  function load(l) {
    var want = l === SOURCE ? Promise.resolve({}) : get(l + ".json");
    var fb = l === SOURCE || l === FALLBACK || !has(FALLBACK) ? Promise.resolve({}) : get(FALLBACK + ".json");
    return Promise.all([want, fb]).then(function (r) {
      lang = l; dict = r[0]; fallback = r[1];
      try { plural = new Intl.PluralRules(l); } catch (e) { plural = null; }
      document.documentElement.lang = l;
    });
  }

  function tr(src, params) {
    var m = Object.prototype.hasOwnProperty.call(dict, src) ? dict[src]
      : Object.prototype.hasOwnProperty.call(fallback, src) ? fallback[src] : src;
    if (m && typeof m === "object") {
      var n = params && typeof params.n === "number" ? params.n : 0;
      var cat = plural ? plural.select(n) : (n === 1 ? "one" : "other");
      m = m[cat] != null ? m[cat] : m.other;
    }
    if (!params) return m;
    return String(m).replace(/\{(\w+)\}/g, function (all, k) {
      return Object.prototype.hasOwnProperty.call(params, k) ? String(params[k]) : all;
    });
  }

  function apply(root) {
    root = root || document;
    var els = root.querySelectorAll("[data-i18n]");
    for (var i = 0; i < els.length; i++) {
      var e = els[i];
      if (e.dataset.i18nSrc == null) e.dataset.i18nSrc = e.dataset.i18n || e.textContent.trim();
      e.textContent = tr(e.dataset.i18nSrc);
    }
    var withAttrs = root.querySelectorAll("[data-i18n-attr]");
    for (var j = 0; j < withAttrs.length; j++) {
      var a = withAttrs[j];
      a.dataset.i18nAttr.split(",").forEach(function (name) {
        name = name.trim();
        var keep = "i18nSrc" + name.replace(/(^|-)(\w)/g, function (x, d, c) { return c.toUpperCase(); });
        if (a.dataset[keep] == null) a.dataset[keep] = a.getAttribute(name) || "";
        if (a.dataset[keep]) a.setAttribute(name, tr(a.dataset[keep]));
      });
    }
  }

  function set(l) {
    if (!has(l) || l === lang) return Promise.resolve();
    store(l);
    return load(l).then(function () {
      apply(document);
      syncSwitchers();
      subs.forEach(function (f) { try { f(lang); } catch (e) { console.error(e); } });
    });
  }

  var switchers = [];
  function syncSwitchers() {
    switchers.forEach(function (s) {
      s.replaceChildren.apply(s, langs.map(function (x) {
        var o = document.createElement("option");
        o.value = x.lang; o.textContent = x.name; o.selected = x.lang === lang;
        return o;
      }));
      s.hidden = langs.length < 2;
    });
  }
  function switcher(className) {
    var s = document.createElement("select");
    s.className = className || "lang";
    s.setAttribute("aria-label", "Language");
    s.addEventListener("change", function () { set(s.value); });
    switchers.push(s);
    syncSwitchers();
    return s;
  }

  var ready = get("langs.json")
    .then(function (list) { if (Array.isArray(list) && list.length) langs = list; })
    .catch(function () { /* 목록을 못 받으면 한국어로 보여요 */ })
    .then(function () { return load(pick()).catch(function () { return load(SOURCE); }); })
    .then(function () { apply(document); syncSwitchers(); });

  window.tr = tr;
  window.I18N = {
    ready: ready,
    tr: tr,
    apply: apply,
    set: set,
    switcher: switcher,
    onChange: function (f) { subs.push(f); },
    get lang() { return lang; },
    get langs() { return langs.slice(); },
  };
})();
