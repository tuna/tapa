const one = (selector, root = document) => root.querySelector(selector);
const all = (selector, root = document) => root.querySelectorAll(selector);

const toggle = one(".theme");
toggle.hidden = false;
toggle.addEventListener("click", () => {
  const root = document.documentElement;
  root.dataset.theme = root.dataset.theme === "dark" ? "light" : "dark";
  try { localStorage.setItem("tapa-theme", root.dataset.theme); } catch {}
});

const menu = one(".menu-toggle");
menu.hidden = false;
function setMenu(open) {
  menu.setAttribute("aria-expanded", String(open));
}
menu.addEventListener("click", () => {
  const open = menu.getAttribute("aria-expanded") !== "true";
  setMenu(open);
  if (open) one("#primary a").focus();
});
document.addEventListener("focusin", event => {
  if (event.target !== menu && !event.target.closest("#primary")) setMenu(false);
  const panel = one(".manual-tools details[open]");
  if (panel && !panel.contains(event.target)) panel.open = false;
});
document.addEventListener("click", event => {
  if (!menu.contains(event.target)) setMenu(false);
  const panel = one(".manual-tools details[open]");
  if (panel && (!panel.contains(event.target) || event.target.closest("a"))) panel.open = false;
});
document.addEventListener("keydown", event => {
  if (event.key !== "Escape") return;
  if (menu.getAttribute("aria-expanded") === "true") {
    setMenu(false);
    menu.focus();
  }
  const panel = one(".manual-tools details[open]");
  if (panel) {
    panel.open = false;
    one("summary", panel).focus();
  }
});

const copyTemplate = one("#copy-template").content;
for (const pre of all("pre:has(> code)")) {
  const box = document.createElement("div");
  box.className = "code-block";
  const language = one("code", pre).className.match(/\blanguage-(\w+)/)?.[1];
  if (language) box.dataset.lang = { cpp: "C++", bash: "Bash", sh: "Shell" }[language] || language;
  pre.replaceWith(box);
  box.append(pre, copyTemplate.cloneNode(true));
}
let feedback;
for (const button of all(".copy")) {
  button.hidden = false;
  button.addEventListener("click", async () => {
    const code = one("code", button.parentElement);
    const toast = one("div.toast");
    try {
      await navigator.clipboard.writeText(code.textContent.trimEnd());
      button.classList.add("done");
      toast.textContent = "Copied to clipboard";
      setTimeout(() => button.classList.remove("done"), 1700);
    } catch {
      window.getSelection().selectAllChildren(code);
      toast.textContent = "Text selected. Use your device’s Copy command.";
    }
    clearTimeout(feedback);
    feedback = setTimeout(() => { toast.textContent = ""; }, 2400);
  });
}

// Add tab stops only to regions that actually need horizontal scrolling.
const overflow = new ResizeObserver(entries => {
  for (const { target } of entries) {
    if (target.scrollWidth > target.clientWidth) target.tabIndex = 0;
    else target.removeAttribute("tabindex");
  }
});
for (const element of all("pre, .table-wrapper")) overflow.observe(element);

const explorer = one("[data-explorer]");
if (explorer) {
  const instructions = one(".graph-bottom span", explorer);
  const overview = instructions.textContent;
  one(".graph-bottom", explorer).hidden = false;
  const views = all("[data-view]", explorer);
  function showView(view) {
    for (const button of views) {
      const active = button.dataset.view === view;
      button.setAttribute("aria-pressed", String(active));
      document.getElementById(button.getAttribute("aria-controls")).hidden = !active;
    }
  }
  for (const button of views) {
    button.hidden = false;
    button.disabled = false;
    button.addEventListener("click", () => showView(button.dataset.view));
  }
  const lines = [...all('[data-function="VecAdd"] .source-line', explorer)];
  for (const task of all("[data-task]", explorer)) {
    task.disabled = false;
    task.setAttribute("aria-controls", "source-view");
    const { task: name, port } = task.dataset;
    const call = ".invoke(" + name + (port ? ", " + port : "") + ",";
    const line = lines.find(item => item.textContent.includes(call));
    if (line) {
      for (const event of ["pointerenter", "pointerleave", "focus", "blur"]) {
        task.addEventListener(event, () => {
          line.classList.toggle("highlight", task.matches(":hover, :focus-visible"));
        });
      }
    }
    task.addEventListener("click", () => {
      showView("source");
      for (const button of all("[data-task]", explorer)) {
        button.setAttribute("aria-pressed", String(button === task));
      }
      for (const pre of all("[data-function]", explorer)) pre.hidden = pre.dataset.function !== name;
      instructions.textContent = {
        Mmap2Stream: "Read " + port + "[i] into " + port + "_q.",
        Add: "Read one value from each input. Write their sum to c_q.",
        Stream2Mmap: "Write each sum from c_q to c[i].",
        VecAdd: overview,
      }[name];
    });
  }
}

const checker = one(".file-check");
if (checker && globalThis.crypto?.subtle) {
  const fileInput = one("input", checker);
  const status = one('[role="status"]', checker);
  checker.hidden = false;
  fileInput.addEventListener("change", async () => {
    const [file] = fileInput.files;
    if (!file) return;
    const files = [...all(".digest")].filter(row => Number(row.dataset.bytes) === file.size);
    checker.removeAttribute("data-result");
    status.textContent = "Checking " + file.name + "…";
    try {
      // Reject unexpected sizes before allocating a buffer for the file.
      let match;
      if (files.length) {
        const digest = await crypto.subtle.digest("SHA-256", await file.arrayBuffer());
        const hash = Array.from(new Uint8Array(digest), b => b.toString(16).padStart(2, "0")).join("");
        match = files.find(row => one("code", row).textContent === hash);
      }
      if (fileInput.files[0] !== file) return;
      checker.dataset.result = match ? "match" : "different";
      status.textContent = match
        ? file.name + " matches the SHA-256 for " + one("a", match).textContent.trim() + "."
        : file.name + " matches neither checksum. Do not run this file.";
    } catch {
      if (fileInput.files[0] === file) status.textContent = "Could not read this file. Use the terminal check below.";
    }
  });
}

const rail = one(".rail");
if (rail) {
  const current = one("[aria-current]", rail);
  if (current.offsetTop > rail.clientHeight - 60) {
    rail.scrollTop = current.offsetTop - rail.clientHeight / 3;
  }
  for (const panel of all(".manual-tools details")) {
    panel.addEventListener("toggle", () => {
      if (!panel.open) return;
      const nav = one("nav", panel);
      const item = one("[aria-current]", nav);
      nav.scrollTop = item ? item.offsetTop - nav.clientHeight / 3 : 0;
    });
  }
  const anchors = [...all(".on-page nav a")];
  const compact = all(".page-menu a");
  const headings = anchors.map(a => document.getElementById(decodeURIComponent(a.hash.slice(1))));
  let active;
  function updateContents() {
    const offset = parseFloat(getComputedStyle(document.documentElement).scrollPaddingTop);
    const i = headings.findLastIndex(h => h && h.getBoundingClientRect().top <= offset + 10);
    if (i === active) return;
    anchors[active]?.removeAttribute("aria-current");
    compact[active]?.removeAttribute("aria-current");
    active = i;
    if (i < 0) return;
    compact[i]?.setAttribute("aria-current", "location");
    anchors[i].setAttribute("aria-current", "location");
    const bounds = anchors[i].getBoundingClientRect();
    const contents = one(".on-page");
    if (bounds.bottom > innerHeight - 20 || bounds.top < 125) {
      contents.scrollTop = anchors[i].offsetTop - contents.clientHeight / 3;
    }
  }
  addEventListener("resize", updateContents);
  addEventListener("scroll", updateContents, { passive: true });
  updateContents();
}
const launch = one(".search-launch");
const search = one("#search");
const input = one("input", search);
const results = one(".results", search);
const statusLine = one(".search-status", search);
let index;
let loading;
const normalize = text => text.toLowerCase().replaceAll("tapa::", "").replace(/\s+/g, " ");

function resultLink(title, href, group, snippet, query) {
  const link = document.createElement("a");
  link.href = href;
  link.id = "match-" + results.childElementCount;
  link.setAttribute("role", "option");
  link.tabIndex = -1;
  for (const [tag, text] of [["span", group], ["strong", title], ["small", snippet]]) {
    if (!text) continue;
    const el = document.createElement(tag);
    const start = query ? text.toLowerCase().indexOf(query) : -1;
    if (start < 0 || tag === "span") el.textContent = text;
    else {
      const end = start + query.length;
      const mark = document.createElement("mark");
      mark.textContent = text.slice(start, end);
      el.append(text.slice(0, start), mark, text.slice(end));
    }
    link.append(el);
  }
  results.append(link);
}

function matches(query) {
  const words = query.split(" ");
  const found = [];
  for (const entry of index) {
    const { titleKey, pageKey, textKey } = entry;
    if (!words.every(w => titleKey.includes(w) || pageKey.includes(w) || textKey.includes(w))) continue;
    let score = titleKey === query ? 200 : titleKey.includes(query) ? 80 : 0;
    if (textKey.includes(query)) score += 12;
    for (const word of words) {
      if (titleKey.includes(word)) score += 15;
      if (pageKey.includes(word)) score += 8;
    }
    if (!entry.path.includes("#")) score += 7;
    if (entry.path.startsWith("reference/")) {
      if (query.startsWith("--") && textKey.includes(query)) score += 45;
      // A declaration can cover two names or include template arguments.
      if (entry.symbols.includes(query)) score += 160;
      if (titleKey.startsWith(query + "(")) score += 60;
    }
    found.push({ entry, score });
  }
  return found.sort((a,b) => b.score - a.score).slice(0, 24);
}

function selectResult(link) {
  one('[aria-selected="true"]', results)?.removeAttribute("aria-selected");
  if (link) {
    input.setAttribute("aria-activedescendant", link.id);
    link.setAttribute("aria-selected", "true");
  } else {
    input.removeAttribute("aria-activedescendant");
  }
}

function showResults() {
  // Accept a pasted specialization or flag assignment as a lookup.
  const raw = input.value.trim();
  const query = normalize(raw
    .replace(/^(tapa::\w+)\s*<.+>\s*[&*]*$/, "$1")
    .replace(/^(--[\w-]+)=.*$/, "$1")) || raw.toLowerCase();
  results.replaceChildren();
  const root = search.dataset.root;
  const rtd = root !== "/docs/";
  function url(path) {
    return root + (rtd ? path : path.replace("index.html", "").replace(".html", "/"));
  }
  if (!query) {
    statusLine.textContent = "Popular pages";
    for (const [path, title] of [
      ["start/installation", "Install TAPA"], ["start/first-run", "Run vector addition"],
      ["reference/api", "C++ API"], ["reference/cli", "CLI commands"],
      ["troubleshoot/deadlocks-and-hangs", "Deadlocks and hangs"],
    ]) resultLink(title, url(path + ".html"));
  } else if (!index) {
    statusLine.textContent = loading ? "Loading documentation…" : "Search unavailable. Reopen to retry.";
    if (!loading) resultLink("Browse the manual", root);
  } else {
    const hits = matches(query);
    statusLine.textContent = hits.length ? "Search results" : "No results. Try a command, flag or type name.";
    for (const { entry } of hits) {
      const { title, group, page, path, text } = entry;
      const hit = text.toLowerCase().indexOf(query);
      const space = hit > 32 ? text.indexOf(" ", hit - 32) : -1;
      const start = Math.min(space + 1, Math.max(0, hit));
      resultLink(title, url(path), path.includes("#") ? group + " / " + page : group,
        (start ? "…" : "") + text.slice(start, start + 130).trim(), query);
    }
  }
  results.scrollTop = 0;
  selectResult(results.firstElementChild);
}

function openSearch() {
  setMenu(false);
  if (!index && !loading) {
    loading = fetch(search.dataset.root + "search.json").then(response => {
      if (!response.ok) throw new Error("Search index unavailable");
      return response.json();
    }).then(data => {
      index = data.map(entry => ({
        ...entry, titleKey: normalize(entry.title),
        symbols: [...entry.title.matchAll(/\btapa::(\w+)/g)].map(m => m[1].toLowerCase()),
        textKey: normalize(entry.text), pageKey: normalize(entry.page),
      }));
    }).catch(() => { index = null; }).finally(() => {
      loading = null;
      if (search.open) showResults();
    });
  }
  input.value = "";
  showResults();
  search.showModal();
  input.focus();
}
if (/Mac|iPhone|iPad/.test(navigator.platform)) one("kbd", launch).textContent = "⌘ K";
launch.hidden = false;
launch.addEventListener("click", openSearch);
input.addEventListener("input", showResults);
search.addEventListener("click", e => {
  if (e.target.closest("button, a")) search.close();
  if (e.target === search) {
    const box = search.getBoundingClientRect();
    if (e.clientX < box.left || e.clientX > box.right || e.clientY < box.top || e.clientY > box.bottom) search.close();
  }
});
document.addEventListener("keydown", e => {
  if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
    e.preventDefault();
    if (search.open) search.close();
    else openSearch();
  }
});
search.addEventListener("keydown", e => {
  // The native search field consumes Escape to clear text in some browsers.
  if (e.key === "Escape") {
    e.preventDefault();
    search.close();
    return;
  }
  if (e.target !== input) return;
  const current = one('[aria-selected="true"]', results);
  if (!current) return;
  if (e.key === "Enter" && e.target === input) {
    e.preventDefault();
    current.click();
  }
  if (!["ArrowUp", "ArrowDown"].includes(e.key)) return;
  e.preventDefault();
  const next = e.key === "ArrowDown" ? current.nextElementSibling : current.previousElementSibling;
  if (!next) return;
  selectResult(next);
  next.scrollIntoView({ block: "nearest" });
});

const filter = one(".filter");
if (filter) {
  const designs = all(".design");
  const field = one("input", filter);
  function filterDesigns() {
    const words = field.value.toLowerCase().trim().split(/\s+/);
    let count = 0;
    for (const design of designs) {
      const summary = one("summary", design).textContent.toLowerCase();
      design.hidden = !words.every(word => summary.includes(word));
      if (!design.hidden) count++;
    }
    one("[role=status]", filter).textContent = count === 0 ? "No matches. Try a different feature." :
      count + (count === 1 ? " example" : " examples");
  }
  field.addEventListener("input", filterDesigns);
  filter.hidden = false;
  filterDesigns();
}

function openDetail() {
  const item = document.getElementById(location.hash.slice(1));
  if (item?.matches("details")) {
    if (filter && item.hidden) {
      const field = one("input", filter);
      field.value = "";
      field.dispatchEvent(new Event("input"));
    }
    item.open = true;
    item.scrollIntoView();
  }
}
openDetail();
window.addEventListener("hashchange", openDetail);
