// Read the saved choice before the first paint. Storage can be disabled.
const preferredTheme = window.matchMedia("(prefers-color-scheme: dark)");
function applyTheme() {
  let theme;
  try { theme = localStorage.getItem("tapa-theme"); } catch {}
  document.documentElement.dataset.theme = theme || (preferredTheme.matches ? "dark" : "light");
}
applyTheme();
preferredTheme.addEventListener("change", applyTheme);
