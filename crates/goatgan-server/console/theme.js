"use strict";
/* 화면 테마. 관리 콘솔과 둘러보기 화면이 <head>에서 바로 읽어서 첫 그림부터 고른 테마로 그려요.
 * 고른 값은 localStorage("goatgan.theme")에 "light" 또는 "dark"로 두고, 없으면 시스템 설정을 따라요.
 * 실제로 쓰는 테마는 <html data-theme="light|dark">에 적어요.
 *
 *   Theme.switcher("lang")   테마 고르는 <select>를 만들어요. 글자는 I18N.apply()가 바꿔요. */
const Theme = (() => {
  const KEY = "goatgan.theme";
  const CHOICES = [["system", "시스템"], ["light", "라이트"], ["dark", "다크"]];
  const media = matchMedia("(prefers-color-scheme: dark)");
  const known = (c) => CHOICES.some(([v]) => v === c);
  let choice = "system";
  try { const c = localStorage.getItem(KEY); if (known(c)) choice = c; } catch { /* 저장소를 못 쓰면 시스템 설정을 따라요 */ }
  const switchers = [];

  function apply() {
    const dark = choice === "dark" || (choice === "system" && media.matches);
    document.documentElement.dataset.theme = dark ? "dark" : "light";
    switchers.forEach((s) => { s.value = choice; });
  }
  function set(c) {
    choice = known(c) ? c : "system";
    try { choice === "system" ? localStorage.removeItem(KEY) : localStorage.setItem(KEY, choice); } catch { /* 저장할 수 없어도 이 화면에서는 바뀌어요 */ }
    apply();
  }
  function switcher(className) {
    const s = document.createElement("select");
    s.className = className || "lang";
    s.setAttribute("aria-label", "테마");
    s.dataset.i18nAttr = "aria-label";
    for (const [v, label] of CHOICES) {
      const o = document.createElement("option");
      o.value = v; o.textContent = label; o.dataset.i18n = "";
      s.append(o);
    }
    s.value = choice;
    s.addEventListener("change", () => set(s.value));
    switchers.push(s);
    return s;
  }
  media.addEventListener("change", apply);
  addEventListener("storage", (e) => { if (e.key === KEY) { choice = known(e.newValue) ? e.newValue : "system"; apply(); } });
  apply();
  return { get: () => choice, set, switcher };
})();
