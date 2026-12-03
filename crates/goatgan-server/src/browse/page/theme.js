"use strict";
/* 화면 테마. <head>에서 바로 읽어서 첫 그림부터 고른 테마로 그려요.
 * 고른 값은 localStorage("goatgan.theme")에 "light" 또는 "dark"로 두고, 없으면 시스템 설정을 따라요.
 * 실제로 쓰는 테마는 <html data-theme="light|dark">에 적어요. */
const Theme = (() => {
  const KEY = "goatgan.theme";
  const media = matchMedia("(prefers-color-scheme: dark)");
  const stored = () => { try { return localStorage.getItem(KEY); } catch { return null; } };
  let choice = ["light", "dark"].includes(stored()) ? stored() : "system";

  function apply() {
    const dark = choice === "dark" || (choice === "system" && media.matches);
    document.documentElement.dataset.theme = dark ? "dark" : "light";
  }
  function set(c) {
    choice = c;
    try { c === "system" ? localStorage.removeItem(KEY) : localStorage.setItem(KEY, c); } catch { /* 저장할 수 없어도 이 화면에서는 바뀌어요 */ }
    apply();
  }
  media.addEventListener("change", apply);
  addEventListener("storage", (e) => { if (e.key === KEY) { choice = e.newValue || "system"; apply(); } });
  apply();
  return { get: () => choice, set };
})();
