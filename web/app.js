// codamend 的网页。只和本机的 codamend 通信，不联网，没有用任何框架。
//
// 每次有新消息就把当前页面整个算一遍，再由 morph 只改变了的地方。点击统一在最后处理：
// 元素上的 data-act 写着做什么，data-arg 是参数。
"use strict";

/** 图标来自 Tabler Icons（MIT），每个是几条路径。 */
const ICONS = {
  home: ["M5 4h4a1 1 0 0 1 1 1v6a1 1 0 0 1 -1 1h-4a1 1 0 0 1 -1 -1v-6a1 1 0 0 1 1 -1", "M5 16h4a1 1 0 0 1 1 1v2a1 1 0 0 1 -1 1h-4a1 1 0 0 1 -1 -1v-2a1 1 0 0 1 1 -1", "M15 12h4a1 1 0 0 1 1 1v6a1 1 0 0 1 -1 1h-4a1 1 0 0 1 -1 -1v-6a1 1 0 0 1 1 -1", "M15 4h4a1 1 0 0 1 1 1v2a1 1 0 0 1 -1 1h-4a1 1 0 0 1 -1 -1v-2a1 1 0 0 1 1 -1"],
  package: ["M12 3l8 4.5l0 9l-8 4.5l-8 -4.5l0 -9l8 -4.5", "M12 12l8 -4.5", "M12 12l0 9", "M12 12l-8 -4.5", "M16 5.25l-8 4.5"],
  folders: ["M9 3h3l2 2h5a2 2 0 0 1 2 2v7a2 2 0 0 1 -2 2h-10a2 2 0 0 1 -2 -2v-9a2 2 0 0 1 2 -2", "M17 16v2a2 2 0 0 1 -2 2h-10a2 2 0 0 1 -2 -2v-9a2 2 0 0 1 2 -2h2"],
  chart: ["M3 13a1 1 0 0 1 1 -1h4a1 1 0 0 1 1 1v6a1 1 0 0 1 -1 1h-4a1 1 0 0 1 -1 -1l0 -6", "M15 9a1 1 0 0 1 1 -1h4a1 1 0 0 1 1 1v10a1 1 0 0 1 -1 1h-4a1 1 0 0 1 -1 -1l0 -10", "M9 5a1 1 0 0 1 1 -1h4a1 1 0 0 1 1 1v14a1 1 0 0 1 -1 1h-4a1 1 0 0 1 -1 -1l0 -14", "M4 20h14"],
  health: ["M6 4h-1a2 2 0 0 0 -2 2v3.5a5.5 5.5 0 0 0 11 0v-3.5a2 2 0 0 0 -2 -2h-1", "M8 15a6 6 0 1 0 12 0v-3", "M11 3v2", "M6 3v2", "M18 10a2 2 0 1 0 4 0a2 2 0 1 0 -4 0"],
  ai: ["M16 18a2 2 0 0 1 2 2a2 2 0 0 1 2 -2a2 2 0 0 1 -2 -2a2 2 0 0 1 -2 2m0 -12a2 2 0 0 1 2 2a2 2 0 0 1 2 -2a2 2 0 0 1 -2 -2a2 2 0 0 1 -2 2m-7 12a6 6 0 0 1 6 -6a6 6 0 0 1 -6 -6a6 6 0 0 1 -6 6a6 6 0 0 1 6 6"],
  history: ["M12 8l0 4l2 2", "M3.05 11a9 9 0 1 1 .5 4m-.5 5v-5h5"],
  copy: ["M7 9.667a2.667 2.667 0 0 1 2.667 -2.667h8.666a2.667 2.667 0 0 1 2.667 2.667v8.666a2.667 2.667 0 0 1 -2.667 2.667h-8.666a2.667 2.667 0 0 1 -2.667 -2.667l0 -8.666", "M4.012 16.737a2.005 2.005 0 0 1 -1.012 -1.737v-10c0 -1.1 .9 -2 2 -2h10c.75 0 1.158 .385 1.5 1"],
  check: ["M5 12l5 5l10 -10"],
  search: ["M3 10a7 7 0 1 0 14 0a7 7 0 1 0 -14 0", "M21 21l-6 -6"],
  close: ["M18 6l-12 12", "M6 6l12 12"],
  refresh: ["M20 11a8.1 8.1 0 0 0 -15.5 -2m-.5 -4v4h4", "M4 13a8.1 8.1 0 0 0 15.5 2m.5 4v-4h-4"],
  download: ["M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2 -2v-2", "M7 11l5 5l5 -5", "M12 4l0 12"],
  trash: ["M4 7l16 0", "M10 11l0 6", "M14 11l0 6", "M5 7l1 12a2 2 0 0 0 2 2h8a2 2 0 0 0 2 -2l1 -12", "M9 7v-3a1 1 0 0 1 1 -1h4a1 1 0 0 1 1 1v3"],
  chevron: ["M9 6l6 6l-6 6"],
  ok: ["M3 12a9 9 0 1 0 18 0a9 9 0 1 0 -18 0", "M9 12l2 2l4 -4"],
  info: ["M3 12a9 9 0 1 0 18 0a9 9 0 0 0 -18 0", "M12 9h.01", "M11 12h1v4h1"],
  warn: ["M12 9v4", "M10.363 3.591l-8.106 13.534a1.914 1.914 0 0 0 1.636 2.871h16.214a1.914 1.914 0 0 0 1.636 -2.87l-8.106 -13.536a1.914 1.914 0 0 0 -3.274 0", "M12 16h.01"],
  danger: ["M3 12a9 9 0 1 0 18 0a9 9 0 0 0 -18 0", "M12 8v4", "M12 16h.01"],
  undo: ["M9 14l-4 -4l4 -4", "M5 10h11a4 4 0 1 1 0 8h-1"],
  node: ["M9 9v8.044a2 2 0 0 1 -2.996 1.734l-1.568 -.9a3 3 0 0 1 -1.436 -2.561v-6.635a3 3 0 0 1 1.436 -2.56l6 -3.667a3 3 0 0 1 3.128 0l6 3.667a3 3 0 0 1 1.436 2.561v6.634a3 3 0 0 1 -1.436 2.56l-6 3.667a3 3 0 0 1 -3.128 0", "M17 9h-3.5a1.5 1.5 0 0 0 0 3h2a1.5 1.5 0 0 1 0 3h-3.5"],
  python: ["M12 9h-7a2 2 0 0 0 -2 2v4a2 2 0 0 0 2 2h3", "M12 15h7a2 2 0 0 0 2 -2v-4a2 2 0 0 0 -2 -2h-3", "M8 9v-4a2 2 0 0 1 2 -2h4a2 2 0 0 1 2 2v5a2 2 0 0 1 -2 2h-4a2 2 0 0 0 -2 2v5a2 2 0 0 0 2 2h4a2 2 0 0 0 2 -2v-4", "M11 6l0 .01", "M13 18l0 .01"],
  java: ["M3 14c.83 .642 2.077 1.017 3.5 1c1.423 .017 2.67 -.358 3.5 -1c.83 -.642 2.077 -1.017 3.5 -1c1.423 -.017 2.67 .358 3.5 1", "M8 3a2.4 2.4 0 0 0 -1 2a2.4 2.4 0 0 0 1 2", "M12 3a2.4 2.4 0 0 0 -1 2a2.4 2.4 0 0 0 1 2", "M3 10h14v5a6 6 0 0 1 -6 6h-2a6 6 0 0 1 -6 -6v-5", "M16.746 16.726a3 3 0 1 0 .252 -5.555"],
  go: ["M15.695 14.305c1.061 1.06 2.953 .888 4.226 -.384c1.272 -1.273 1.444 -3.165 .384 -4.226c-1.061 -1.06 -2.953 -.888 -4.226 .384c-1.272 1.273 -1.444 3.165 -.384 4.226", "M12.68 9.233c-1.084 -.497 -2.545 -.191 -3.591 .846c-1.284 1.273 -1.457 3.165 -.388 4.226c1.07 1.06 2.978 .888 4.261 -.384a3.669 3.669 0 0 0 1.038 -1.921h-2.427", "M5.5 15h-1.5", "M6 9h-2", "M5 12h-3"],
  terminal: ["M8 9l3 3l-3 3", "M13 15l3 0", "M3 6a2 2 0 0 1 2 -2h14a2 2 0 0 1 2 2v12a2 2 0 0 1 -2 2h-14a2 2 0 0 1 -2 -2l0 -12"],
  offline: ["M20 16l-4 4", "M7 12l5 5l-1.5 1.5a3.536 3.536 0 1 1 -5 -5l1.5 -1.5", "M17 12l-5 -5l1.5 -1.5a3.536 3.536 0 1 1 5 5l-1.5 1.5", "M3 21l2.5 -2.5", "M18.5 5.5l2.5 -2.5", "M10 11l-2 2", "M13 14l-2 2", "M16 16l4 4"],
  merge: ["M5 18a2 2 0 1 0 4 0a2 2 0 1 0 -4 0", "M5 6a2 2 0 1 0 4 0a2 2 0 1 0 -4 0", "M15 12a2 2 0 1 0 4 0a2 2 0 1 0 -4 0", "M7 8l0 8", "M7 8a4 4 0 0 0 4 4h4"],
  wand: ["M6 21l15 -15l-3 -3l-15 15l3 3", "M15 6l3 3", "M9 3a2 2 0 0 0 2 2a2 2 0 0 0 -2 2a2 2 0 0 0 -2 -2a2 2 0 0 0 2 -2", "M19 13a2 2 0 0 0 2 2a2 2 0 0 0 -2 2a2 2 0 0 0 -2 -2a2 2 0 0 0 2 -2"],
  stack: ["M12 4l-8 4l8 4l8 -4l-8 -4", "M4 12l8 4l8 -4", "M4 16l8 4l8 -4"],
  sliders: ["M14 6m-2 0a2 2 0 1 0 4 0a2 2 0 1 0 -4 0", "M4 6l8 0", "M16 6l4 0", "M8 12m-2 0a2 2 0 1 0 4 0a2 2 0 1 0 -4 0", "M4 12l2 0", "M10 12l10 0", "M17 18m-2 0a2 2 0 1 0 4 0a2 2 0 1 0 -4 0", "M4 18l11 0", "M19 18l1 0"],
  spinner: ["M12 3v3", "M18.4 5.6l-2.1 2.1", "M21 12h-3", "M18.4 18.4l-2.1 -2.1", "M12 21v-3", "M5.6 18.4l2.1 -2.1", "M3 12h3", "M5.6 5.6l2.1 2.1"],
};

/* ---------- 建页面的小工具 ---------- */

const $ = (id) => document.getElementById(id);

/** 建一个元素。`--` 开头的是样式变量；false 和空的不写。磁盘上来的文字只会成为文本，不会变成标签。 */
function h(tag, props, ...kids) {
  const el = document.createElement(tag);
  for (const [key, value] of Object.entries(props ?? {})) {
    if (value == null || value === false) continue;
    if (key.startsWith("--")) el.style.setProperty(key, value);
    else el.setAttribute(key, value === true ? "" : value);
  }
  el.append(...kids.flat(9).filter((kid) => kid != null && kid !== false && kid !== ""));
  return el;
}

function icon(name, size = 16, look) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  const props = { viewBox: "0 0 24 24", width: size, height: size, "aria-hidden": "true", ...(look && { class: look }) };
  for (const [key, value] of Object.entries(props)) svg.setAttribute(key, value);
  for (const d of ICONS[name]) {
    const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
    path.setAttribute("d", d);
    svg.append(path);
  }
  return svg;
}

/** 把旧的一棵改成新的样子，能不动的元素就不动：焦点、滚动位置和过渡动画都还在。 */
function morph(old, next) {
  const same = old.nodeType === next.nodeType && old.nodeName === next.nodeName;
  if (!same || (old.nodeType === 1 && old.dataset.key !== next.dataset.key)) return void old.replaceWith(next);
  if (old.nodeType === 3) return void (old.data === next.data || (old.data = next.data));
  for (const { name } of [...old.attributes]) {
    if (name !== "style" && !next.hasAttribute(name)) old.removeAttribute(name);
  }
  for (const { name, value } of next.attributes) {
    if (name !== "style" && old.getAttribute(name) !== value) old.setAttribute(name, value);
  }
  const width = next.style.getPropertyValue("--w");
  if (width) old.style.setProperty("--w", width);
  fill(old, [...next.childNodes]);
}

function fill(el, kids) {
  const old = [...el.childNodes];
  kids.forEach((kid, i) => (old[i] ? morph(old[i], kid) : el.append(kid)));
  old.slice(kids.length).forEach((kid) => kid.remove());
}

/** 按钮，点了之后做什么见 ACTS。 */
function button(label, act, { arg, target, look = "fill", size = "", lead, tip, off } = {}) {
  const bare = !label;
  const props = { type: "button", class: `btn ${look} ${size} ${bare ? "icon" : ""}`, disabled: off };
  return h(
    "button",
    { ...props, "data-act": act, "data-arg": arg, "data-target": target, "data-tip": tip, "aria-label": bare && tip },
    lead && icon(lead, size === "lg" ? 18 : 16),
    label,
  );
}

const tag = (text, look = "", lead, tip) => h("span", { class: `tag ${look}`, "data-tip": tip }, lead && icon(lead, 14), text);
const statusTag = (b) => b && tag(b.text, b.tone, b.icon || null);
const card = (title, side, ...kids) =>
  h("section", { class: "card" }, title && h("div", { class: "cardHead" }, h("h2", null, title), side), kids);
const alert = (look, lead, text, side) => h("div", { class: `alert ${look}` }, icon(lead, 18), h("div", null, text), side);
const empty = (lead, text, look) => h("div", { class: "empty" }, icon(lead, 28, look), text);
const command = (text) =>
  h("div", { class: "command" }, h("code", null, text), button("", "copy", { arg: text, look: "", lead: "copy", tip: "复制命令" }));

function row({ lead, title, desc, side, key }) {
  return h(
    "div",
    { class: "row", "data-key": key },
    lead && icon(lead, 20),
    h("div", { class: "rowText" }, h("div", { class: "rowTitle" }, title), desc && h("div", { class: "rowDesc" }, desc)),
    side && h("div", { class: "rowSide" }, side),
  );
}

/** 可以展开的一行，`body` 在展开时才算。 */
function fold(key, { lead, title, desc, side }, body) {
  const open = app.open.has(key);
  const text = h("div", { class: "rowText" }, h("div", { class: "rowTitle" }, title), desc && h("div", { class: "rowDesc" }, desc));
  const head = [lead && icon(lead, 20), text, side && h("div", { class: "rowSide" }, side), icon("chevron", 16)];
  return h(
    "div",
    { class: "fold", "data-key": key },
    h("button", { type: "button", "data-act": "fold", "data-arg": key, "aria-expanded": String(open) }, head),
    open && h("div", { class: "foldBody" }, body()),
  );
}

/** 分段选择：[值, 文字]。 */
function seg(name, label, options) {
  const one = ([value, text]) =>
    h("button", { type: "button", "data-act": "pick", "data-arg": `${name} ${value}`, "aria-pressed": String(app[name] === value) }, text);
  return h("div", { class: "seg", role: "group", "aria-label": label }, options.map(one));
}

/** 太长的列表先显示一部分。 */
function list(name, items, one) {
  const shown = app.more[name] ?? 60;
  const rest = items.length - shown;
  return [
    items.slice(0, shown).map(one),
    rest > 0 && h("div", { class: "actions", "data-key": "more" }, button(`再显示一些，还有 ${rest} 个`, "more", { arg: name })),
  ];
}

const pageHead = (title, desc, side) =>
  h("div", { class: "pageHead" }, h("div", null, h("h1", { tabindex: "-1" }, title), desc && h("p", null, desc)), side);

function size(bytes) {
  if (bytes == null) return "";
  for (const unit of ["B", "KB", "MB", "GB"]) {
    if (bytes < 1024) return `${unit === "B" || bytes >= 100 ? bytes.toFixed(0) : bytes.toFixed(1)} ${unit}`;
    bytes /= 1024;
  }
  return `${bytes.toFixed(1)} TB`;
}

function ago(seconds) {
  const passed = Date.now() / 1000 - seconds;
  if (passed < 3600) return "刚刚动过";
  if (passed < 86400) return `${Math.floor(passed / 3600)} 小时前动过`;
  if (passed < 86400 * 60) return `${Math.floor(passed / 86400)} 天前动过`;
  return `${Math.floor(passed / 86400 / 30)} 个月前动过`;
}

/** `20261224-163012` → `12-24 16:30` */
const when = (stamp) => stamp.replace(/^\d{4}(\d\d)(\d\d)-(\d\d)(\d\d).*$/, "$1-$2 $3:$4");
const some = (names, most) => names.slice(0, most).join("、") + (names.length > most ? ` 等 ${names.length} 个` : "");
/** 前面已经说过总数的，只用省略号。 */
const few = (names, most) => names.slice(0, most).join("、") + (names.length > most ? "……" : "");
const sum = (items, pick) => items.reduce((total, item) => total + (pick(item) ?? 0), 0);
/** Python 的包名不分大小写，`-`、`_`、`.` 也算同一个字符。 */
const normal = (name) => name.toLowerCase().replace(/[-_.]+/g, "-");
const RUNTIME = { "Node.js": "node", Python: "python", Java: "java", Go: "go" };

/* ---------- 和本机的 codamend 说话 ---------- */

const app = {
  rev: 0,
  dirs: 0,
  data: null,
  dataRev: 0,
  stage: "",
  trouble: "",
  job: null,
  lost: "",
  open: new Set(),
  more: {},
  dialog: null,
  found: null,
  view: "name",
  kind: "all",
  need: "all",
  envFilter: "all",
};

/** 记在浏览器里，刷新之后还在。给了值就先存下。浏览器不让存也不要紧。 */
function remember(name, value) {
  try {
    if (value) localStorage.setItem(name, value);
    return value ?? localStorage.getItem(name) ?? "";
  } catch {
    return value ?? "";
  }
}

/** 令牌跟在网址的 # 后面来，从地址栏里拿掉。确实管用才存下：别的网站也能带着一个假的把人引过来。 */
let given = location.hash.match(/^#([0-9a-f]{32})$/)?.[1];
let key = given ?? remember("token");
if (given) history.replaceState(null, "", "#/");

async function call(what, body = {}, more = {}) {
  const options = { method: "POST", headers: { "X-Token": key }, body: JSON.stringify(body), ...more };
  const answer = await fetch(`api/${what}`, options);
  const value = await answer.json();
  if (!answer.ok) throw Object.assign(new Error(value.error), { code: answer.status });
  return value;
}

const sleep = (time) => new Promise((done) => setTimeout(done, time));

/** 一直问有没有新消息，有就重画。 */
async function listen() {
  for (;;) {
    try {
      const { job } = app;
      const news = await call("state", { rev: app.rev, dirs: app.dirs, job: job?.id, line: job?.lines.length });
      if (given) remember("token", given);
      given = null;
      if (news.data !== app.dataRev) {
        app.data = await call("overview");
        app.dataRev = news.data;
        app.index = null;
        remember("me", app.data.me);
      }
      Object.assign(app, { rev: news.rev, dirs: news.dirs ?? 0, stage: news.stage, trouble: news.trouble, lost: "" });
      follow(news.job);
    } catch (error) {
      app.lost = error.code === 403 ? "token" : "gone";
      app.rev = 0;
      if (app.lost === "token") given = null;
      // 别的标签页可能刚打开过新的。
      key = given ?? (remember("token") || key);
    }
    render();
    if (app.lost) await sleep(1500);
  }
}

/** 正在做的事说到哪了。 */
function follow(job) {
  if (!job) return;
  if (job.id !== app.job?.id) app.job = { ...job, lines: [], done: null };
  const mine = app.job;
  mine.lines.splice(job.from, mine.lines.length, ...job.lines);
  // 对话框只认自己的那件事：别的标签页可能又开始了一件。
  if (app.dialog?.id === job.id) app.dialog.job = mine;
  if (mine.done != null || job.done == null) return;
  mine.done = job.done;
  const started = app.started === job.id;
  app.started = null;
  if (!started) return;
  if (!job.done && !app.dialog) app.dialog = { kind: "job", id: job.id, job: mine };
  else if (job.done && job.act === "tell") toast("已写好。重新打开的对话就会先看这份清单");
  else if (job.done && job.act === "untell") toast("已拿掉");
}

async function run(act, arg) {
  try {
    const { job } = await call("do", { act, arg });
    app.started = job;
    const quiet = act === "tell" || act === "untell";
    app.dialog = quiet ? null : { kind: act === "plan" ? "plan" : "job", id: job };
    render();
  } catch (error) {
    toast(error.message, "danger");
  }
}

const working = () => app.job != null && app.job.done == null;
/** 现在能不能动手：上一件事还没有做完，或者服务已经关了，都不行。 */
const busy = () => working() || app.lost !== "";

/* ---------- 总览 ---------- */

function overviewPage(d) {
  return [
    hero(d),
    app.trouble && alert("danger", "danger", app.trouble),
    h("div", { class: "cols" }, h("div", null, haveCard(d), spaceCard(d)), h("div", null, lackCard(d), healthCard(d))),
  ];
}

function hero(d) {
  const off = d.tools.filter((t) => !t.on);
  const names = off.map((t) => t.name);
  const all = d.tools.length > 0 && off.length === 0;
  const label = names.length > 2 ? `写进 ${names.length} 个 AI 工具` : `写进 ${names.join("、")}`;
  return h(
    "section",
    { class: "card hero" },
    h("h2", null, "让 AI 先看看这台机器有什么"),
    h("p", null, "新开的对话不知道你装过什么，就会再装一遍。把这份清单交给它，它会先用已有的。"),
    h(
      "div",
      { class: "actions" },
      button("复制给 AI", "prompt", { look: "ignite", size: "lg", lead: "copy" }),
      off.length > 0 && button(label, "tell", { size: "lg", lead: "wand", off: busy(), tip: names.length > 2 ? names.join("、") : null }),
      all && tag(`已写进 ${some(d.tools.map((t) => t.name), 3)}，会自动更新`, "success", "check"),
      h("a", { class: "btn md", href: "#/ai" }, "看看写了什么"),
    ),
  );
}

function haveCard(d) {
  const tools = [
    d.have.map((name) => tag(name)),
    d.hidden.filter(([name]) => !name.includes(" ")).map(([name, path]) =>
      h("button", { type: "button", class: "tag warning", "data-act": "copy", "data-arg": path, "data-tip": `复制 ${path}` }, `${name} 不在 PATH 里`),
    ),
  ];
  const lack = d.wanting.filter((name) => !d.runtimes.some((rt) => rt.name === name));
  const stores = [
    ["Python 环境", d.envs.filter((e) => ["venv", "conda", "tool"].includes(e.kind)).length],
    ["node_modules", d.envs.filter((e) => e.kind === "modules").length],
  ];
  const packages = stores.filter(([, n]) => n > 0).map(([name, n]) => `${name} ${n} 处`);
  return card(
    "有什么",
    h("a", { class: "btn", href: "#/packages" }, "看有哪些包", icon("chevron")),
    d.runtimes.map((rt) => runtimeRow(rt, d)),
    row({
      lead: "terminal",
      title: "命令",
      desc: [h("div", { class: "chips" }, tools), lack.length > 0 && h("div", null, `没有 ${lack.join("、")}`)],
      key: "tools",
    }),
    packages.length > 0 && row({ lead: "package", title: "装过包的地方", desc: packages.join(" · "), key: "stores" }),
  );
}

/** 本机已经有、只是没有运行过的，用户点个头就能用，不用下载。 */
const adopt = (root, target) => button("用它", "adopt", { arg: root, target, lead: "check", off: busy() });

/** 一种运行时：先说正在用的那份，展开是全部。 */
function runtimeRow(rt, d) {
  const rank = (i) => (i.live ? 0 : i.usable ? 1 : i.idle ? 2 : 3);
  const all = [...rt.installs].sort((a, b) => rank(a) - rank(b));
  const [main] = all;
  if (!main || !(main.live || main.usable)) {
    const title = h("span", { class: "quiet" }, rt.name);
    if (main?.idle) {
      const side = d.canAdopt ? adopt(main.idle) : button("复制路径", "copy", { arg: main.root, lead: "copy", tip: main.root });
      return row({ lead: rt.id, title: [title, main.owner && tag(main.owner)], desc: `有一份 ${main.version}，没有运行过，要你确认一下 · ${main.root}`, side, key: rt.id });
    }
    const side = d.canInstall && button("安装", "install", { arg: rt.id, lead: "download", off: busy() });
    const desc = rt.emptyDesc ?? (all.length > 0 ? `没有。别的应用自带的有 ${all.length} 份，不能拿来用` : "没有");
    return row({ lead: rt.id, title, desc, side, key: rt.id });
  }
  const rest = all.filter((i) => i.usable && i !== main).length;
  const one = (i) =>
    h(
      "div",
      { class: "place" },
      h(
        "div",
        null,
        h("div", { class: "rowTitle" }, i.version, i.owner && tag(i.owner), i.flavor && tag(i.flavor), i.live && tag("正在用", "success", "check"), i.broken && tag("装坏了", "danger", "danger")),
        h("div", { class: "rowDesc" }, [i.root, i.note].filter(Boolean).join(" · ")),
      ),
      i.idle && d.canAdopt
        ? adopt(i.idle)
        : i.idle
          ? button("复制路径", "copy", { arg: i.root, lead: "copy", tip: i.root })
          : h("span", { class: "amount" }, size(i.size)),
    );
  return fold(
    rt.id,
    {
      lead: rt.id,
      title: [rt.name, h("b", null, main.version), main.owner && tag(main.owner), !rt.live && tag("不在 PATH 里", "warning")],
      desc: main.root,
      side: rest > 0 && tag(`还有 ${rest} 份能用`),
    },
    () => all.map(one),
  );
}

/** 缺的东西怎么补：能直接装的给按钮，有命令的给命令，都没有就让 AI 去装。 */
function remedy(gap, names, d) {
  if (gap.spare && d.canAdopt) return adopt(gap.spare, gap.target);
  if (gap.kind === "runtime" && d.canInstall) return button("安装", "install", { arg: gap.target, lead: "download", off: busy() });
  if (gap.easy && d.canInstall) return button("安装", "tool", { arg: gap.what, lead: "download", off: busy() });
  if (gap.fix) return button("复制命令", "copy", { arg: gap.fix, lead: "copy", tip: gap.fix });
  const text = `请在这台机器上装好 ${gap.what}，${names}要用它，现在没有。装之前先看看本机已有的 Java、Node.js、Python 能不能直接用，不要重复安装。`;
  return button("让 AI 装", "handOver", { arg: text, lead: "ai", tip: "各个系统的装法不一样。复制一段话，粘贴给 AI" });
}

/** 项目叫什么：`repo`、`web` 这样说明不了什么的，带上上一级。 */
function short(path) {
  const sep = path.includes("\\") ? "\\" : "/";
  const parts = path.split(/[\\/]+/).filter(Boolean);
  if (parts.length === 0) return path;
  const vague = /^(repo|src|app|web|api|main|code|server|client|backend|frontend|project|workspace)$/i.test(parts.at(-1));
  return parts.slice(vague ? -2 : -1).join(sep);
}

function lackCard(d) {
  const bare = repos(d).filter((p) => p.gaps.some((g) => g.kind === "deps"));
  const rows = d.lacks.slice(0, 6).map(({ gap, projects }) => {
    const names = few(projects.map(short), 3);
    const desc = `${projects.length} 个项目要用：${names}${gap.spare && d.canAdopt ? "。本机有一份没有运行过的，要你确认一下" : ""}`;
    return row({ title: gap.what, desc, side: remedy(gap, names, d), key: gap.what });
  });
  const none = rows.length === 0 && bare.length === 0;
  return card(
    "缺什么",
    d.lacks.length > 6 && h("a", { class: "btn", href: "#/projects" }, `全部 ${d.lacks.length} 样`, icon("chevron")),
    none && empty("ok", "最近的项目要用的，这里都有", "good"),
    rows,
    bare.length > 0 &&
      row({
        title: `${bare.length} 个项目的依赖没装齐`,
        desc: few(bare.map((p) => short(p.repo)), 4),
        side: h("a", { class: "btn fill", href: "#/projects" }, "查看"),
        key: "bare",
      }),
  );
}

/** 一条占用：名字、长短、大小，和一句说明。 */
function meter(name, bytes, most, note, href) {
  const width = bytes == null || most === 0 ? "0%" : `${Math.max(0.5, (bytes / most) * 100).toFixed(1)}%`;
  const bar = h("span", { class: "bar", "aria-hidden": "true" }, bytes > 0 && h("i", { "--w": width }));
  const kids = [
    h("span", { class: "name" }, name),
    bar,
    h("span", { class: "amount" }, bytes != null ? size(bytes) : app.stage ? "正在量" : "还没量"),
    note && h("span", { class: "note" }, note),
  ];
  return h(href ? "a" : "div", { class: "meter", href, "data-key": name }, kids);
}

function usage(d) {
  const python = d.envs.filter((e) => ["venv", "conda", "tool"].includes(e.kind));
  const modules = d.envs.filter((e) => e.kind === "modules");
  // 一处都没量过才说不知道。
  const total = (items, pick) => (items.some((item) => pick(item) != null) ? sum(items, pick) : null);
  // 各处共用的文件只算在一处，加起来才是真正占的地方。
  const taken = (e) => (e.own == null ? null : e.own + e.linked);
  const twice = (items) => {
    const waste = sum(items, (e) => e.waste);
    return waste > 50 << 20 ? `其中 ${size(waste)} 是重复的` : "";
  };
  const spare = sum(d.spares, (s) => s.size);
  return [
    ["下载缓存", d.caches[0] || d.weighed ? sum(d.caches, (c) => c.size) : null, d.caches[0] && `最大的是 ${d.caches[0].name}`],
    modules.length > 0 && ["node_modules", total(modules, taken), twice(modules)],
    python.length > 0 && ["Python 环境", total(python, taken), twice(python)],
    ["运行时", total(d.runtimes.flatMap((rt) => rt.installs.filter((i) => i.flavor !== "conda")), (i) => i.size), spare > 0 && `其中 ${size(spare)} 重复或闲置`],
  ].filter(Boolean);
}

function spaceCard(d) {
  const rows = usage(d);
  const most = Math.max(...rows.map(([, bytes]) => bytes ?? 0));
  const all = sum(rows, ([, bytes]) => bytes);
  return card(
    "占多少地方",
    all > 0 && h("span", { class: "amount" }, `共 ${size(all)}`),
    rows.map(([name, bytes, note]) => meter(name, bytes, most, note, "#/space")),
  );
}

const LEVEL = { critical: ["danger", "严重"], warning: ["warn", "警告"], info: ["info", "提示"] };
const serious = (d) => d.findings.filter((f) => f.level !== "info");

function healthCard(d) {
  const items = serious(d);
  const rows = items.slice(0, 4).map((f) => {
    const [lead, name] = LEVEL[f.level];
    return row({ title: [icon(lead, 16, f.level), h("span", { class: "srOnly" }, name), h("span", { class: "rowName" }, f.title)], key: f.title });
  });
  return h(
    "section",
    { class: "card finding" },
    h(
      "div",
      { class: "cardHead" },
      h("h2", null, "环境"),
      d.findings.length > 0 && h("a", { class: "btn", href: "#/problems" }, "全部", icon("chevron")),
    ),
    items.length === 0 && h("p", { class: "fine" }, icon("ok", 20), d.healthyText || "终端、SSH 和 AI 代理用的版本一致，没有发现问题"),
    rows.length > 0 && h("div", null, rows),
    mending(d),
  );
}

const fixable = (d) => d.findings.some((f) => f.fix.kind === "rescue");

/** 能自动修的就去看方案；没有要修的、只是还没接入，也说一声接入了有什么好处。 */
function mending(d) {
  if (!d.canRescue) {
    return d.env_vars ? h("div", null, h("a", { class: "btn fill md", href: "#/env" }, icon("sliders", 16), "查看环境变量")) : false;
  }
  const look = (label) => button(label, "run", { arg: "plan", look: "ink", size: "md", lead: "health", off: busy() });
  if (fixable(d)) return h("div", null, look("看看怎么修"));
  if (d.attached) return false;
  return [
    h("p", { class: "quiet" }, "还没有接入终端。接入之后，进哪个项目就自动用它声明的版本，终端、编辑器和 AI 代理都一样。"),
    h("div", null, look("看看接入会改什么")),
  ];
}

/* ---------- 包 ---------- */

/** 把各个环境里的包按名字归到一起，用得多的在前。同一个仓库里的同一个版本算一处。 */
function index(d) {
  if (app.index) return app.index;
  const projects = [...d.projects].sort((a, b) => b.root.length - a.root.length);
  const homeOf = (env) =>
    projects.find((p) => env.root === p.root || env.root.startsWith(`${p.root}/`) || env.root.startsWith(`${p.root}\\`))?.repo ?? env.root;
  const all = new Map();
  for (const env of d.envs) {
    const home = env.kind === "modules" ? homeOf(env) : env.root;
    for (const [name, version, direct] of env.pkgs) {
      const id = `${env.runtime} ${env.runtime === "Python" ? normal(name) : name}`;
      const item = all.get(id) ?? { id, name, runtime: env.runtime, places: new Map(), versions: new Set(), direct: false, global: false };
      const place = item.places.get(`${home} ${version}`) ?? { env, home, version, count: 0 };
      place.count += 1;
      item.places.set(`${home} ${version}`, place);
      item.versions.add(version);
      item.direct ||= direct;
      item.global ||= env.kind === "global";
      all.set(id, item);
    }
  }
  app.index = [...all.values()].sort((a, b) => b.places.size - a.places.size || a.name.localeCompare(b.name));
  return app.index;
}

function packageRow(item) {
  const about = ({ env, count }) =>
    [KIND[env.kind], count > 1 && `${count} 份`, env.version && `${env.runtime} ${env.version}`].filter(Boolean).join("，");
  const place = (p) =>
    h(
      "div",
      { class: "place" },
      h("div", null, h("div", null, p.home), h("div", { class: "rowDesc" }, about(p))),
      h("span", { class: "amount" }, p.version),
      p.env.exe && button("", "copy", { arg: p.env.exe, look: "", lead: "copy", tip: `复制 ${p.env.exe}` }),
    );
  const places = [...item.places.values()].sort((a, b) => b.count - a.count);
  const side = [h("span", { class: "amount" }, few([...item.versions], 2)), tag(`${places.length} 处`)];
  return fold(item.id, { lead: RUNTIME[item.runtime], title: item.name, side }, () => [
    places.slice(0, 40).map(place),
    places.length > 40 && h("p", { class: "quiet small" }, `还有 ${places.length - 40} 处`),
  ]);
}

/** 环境叫什么。 */
const called = (env) => (env.kind === "modules" ? short(env.root) : env.name);

const KIND = { venv: "虚拟环境", conda: "conda 环境", tool: "工具自用", global: "全局", modules: "node_modules" };
const inKind = (kind, runtime, global) =>
  app.kind === "all" || (app.kind === "global" ? global : RUNTIME[runtime] === app.kind);

function envRow(env) {
  const chips = () => {
    const pkgs = [...env.pkgs].sort((a, b) => Number(b[2]) - Number(a[2]) || b[3] - a[3]);
    return [
      env.exe && command(env.exe),
      h("div", { class: "chips" }, pkgs.slice(0, 200).map(([name, version]) => h("span", { class: "tag" }, name, h("i", null, version)))),
      env.count > pkgs.length && h("p", { class: "quiet small" }, `这里只列项目自己声明的，加上它们带进来的一共 ${env.count} 个`),
    ];
  };
  const note = env.waste > 10 << 20 && tag(`${size(env.waste)} 重复`);
  return fold(
    `env ${env.kind} ${env.root}`,
    {
      lead: RUNTIME[env.runtime],
      title: [called(env), tag(KIND[env.kind])],
      desc: env.root,
      side: [note, h("span", { class: "amount" }, env.own == null ? `${env.count} 个包` : `${env.count} 个包 · ${size(env.own)}`)],
    },
    chips,
  );
}

function packagesPage(d) {
  const byName = app.view === "name";
  const items = byName
    ? index(d).filter((item) => item.direct && inKind("", item.runtime, item.global))
    : d.envs.filter((env) => env.count > 0 && inKind("", env.runtime, env.kind === "global"));
  return [
    pageHead("包", "点名装过的包，和它们在哪。要用现成的 Python 包，复制那个环境的 python 路径来运行就行。"),
    h(
      "div",
      { class: "actions" },
      seg("view", "怎么排", [["name", "按包"], ["env", "按环境"]]),
      seg("kind", "看哪些", [["all", "全部"], ["python", "Python"], ["node", "Node.js"], ["global", "全局"]]),
      h("span", { class: "quiet" }, `${items.length} 个`),
    ),
    card(null, null, items.length === 0 && empty("package", "这里还没有装过包"), list(byName ? "names" : "envs", items, byName ? packageRow : envRow)),
  ];
}

/* ---------- 项目 ---------- */

/** 同一个仓库开了好几个工作树的，算一个项目，显示最近动过的那个。 */
function repos(d) {
  const all = new Map();
  for (const p of d.projects) {
    if (all.has(p.repo)) all.get(p.repo).trees += 1;
    else all.set(p.repo, { ...p, trees: 1 });
  }
  return [...all.values()];
}

function projectRow(p, d) {
  const real = p.gaps.filter((g) => g.kind !== "deps");
  const state = real.length > 0 ? tag(`缺 ${some(real.map((g) => g.what), 2)}`, "warning") : p.gaps.length > 0 && tag("依赖没装齐");
  const rest = p.uses.slice(3);
  const gap = (g) =>
    h(
      "div",
      { class: "part" },
      h("div", null, g.text, g.place !== p.root && h("div", { class: "rowDesc" }, g.place)),
      g.fix && command(g.fix),
      g.kind !== "deps" && ((d.canInstall && (g.easy || g.kind === "runtime")) || !g.fix) && h("div", null, remedy(g, short(p.repo), d)),
    );
  return fold(
    `project ${p.root}`,
    {
      title: [short(p.repo), p.uses.slice(0, 3).map((name) => tag(name)), rest.length > 0 && tag(`+${rest.length}`, "", null, rest.join("、"))],
      desc: [`${p.root} · ${ago(p.at)}`, p.trees > 1 && ` · 另有 ${p.trees - 1} 个工作树`],
      side: state || h("span", { class: "amount done" }, icon("check", 14), "齐了"),
    },
    () => (p.gaps.length > 0 ? p.gaps.map(gap) : h("p", { class: "quiet" }, "声明要用的都有了。")),
  );
}

function projectsPage(d) {
  const all = repos(d);
  const lacking = all.filter((p) => p.gaps.length > 0);
  const items = app.need === "all" ? all : lacking;
  return [
    pageHead("项目", "按最近动过的排。声明了要用、本机却没有的，会列在展开的内容里。"),
    h("div", { class: "actions" }, seg("need", "看哪些", [["all", `全部 ${all.length}`], ["lack", `缺东西的 ${lacking.length}`]])),
    card(null, null, items.length === 0 && empty("folders", app.need === "all" ? "没有找到项目" : "都齐了"), list("projects", items, (p) => projectRow(p, d))),
  ];
}

/* ---------- 环境变量（Windows） ---------- */

function envVarsPage(d) {
  const ev = d.env_vars;
  if (!ev) return overviewPage(d);
  const scopeCard = (s) =>
    h(
      "section",
      { class: "card envStat", "data-key": s.id },
      h("div", { class: "cardHead" }, h("h2", null, s.title), statusTag(s.regTypeBadge)),
      h("div", { class: "envValue" }, h("span", { class: "envLen" }, s.lengthText), statusTag(s.thresholdBadge)),
      h("div", { class: "rowDesc" }, s.thresholdDetail),
      h("div", { class: "quiet small" }, s.entryCountText),
    );
  const keyVarRow = (v) =>
    row({
      title: [h("code", null, v.name), v.scopeText && tag(v.scopeText), statusTag(v.badge)],
      desc: [h("span", { class: "mono" }, v.valueText), v.note && h("div", null, v.note)],
      side: v.rawCopy && button("", "copy", { arg: v.rawCopy, look: "", lead: "copy", tip: v.copyTip }),
      key: v.name,
    });
  const pathEntryRow = (e) =>
    h(
      "div",
      { class: "row pathRow", "data-key": e.key },
      h("span", { class: "pathIdx" }, e.indexText),
      h(
        "div",
        { class: "rowText" },
        h("div", { class: "rowTitle" }, h("code", { class: "pathRaw" }, e.rawText), e.badges.map(statusTag)),
        (e.expandedText || e.commands.length > 0 || e.notes.length > 0) &&
          h(
            "div",
            { class: "rowDesc" },
            e.expandedText && h("div", { class: "mono" }, e.expandedText),
            e.commands.length > 0 &&
              h("div", { class: "chips pathCmds" }, h("span", { class: "quiet small" }, e.commandsLead), e.commands.map((c) => tag(c))),
            e.notes.map((n) => h("div", null, n)),
          ),
      ),
      e.copyPath && h("div", { class: "rowSide" }, button("", "copy", { arg: e.copyPath, look: "", lead: "copy", tip: e.copyTip })),
    );
  const groupCard = (g) => {
    const onlyBad = app.envFilter === "bad";
    const items = onlyBad ? g.entries.filter((e) => e.abnormal) : g.entries;
    return card(
      g.title,
      h("span", { class: "quiet small" }, g.countText),
      items.length === 0 ? empty(onlyBad ? "ok" : "info", onlyBad ? g.noBadText : g.emptyText, onlyBad ? "good" : "") : items.map(pathEntryRow),
    );
  };
  return [
    pageHead("环境变量", ev.summaryText),
    ev.missingSystemAlert && alert("danger", "danger", ev.missingSystemAlert),
    h("div", { class: "envGrid" }, ev.scopes.map(scopeCard)),
    card("关键运行时环境变量", h("span", { class: "quiet small" }, ev.keyVarsHint), ev.keyVars.map(keyVarRow)),
    h("div", { class: "actions" }, seg("envFilter", "筛选 PATH 条目", [["all", ev.filterAllLabel], ["bad", ev.filterBadLabel]])),
    ev.groups.map(groupCard),
  ];
}

/* ---------- 空间 ---------- */

function spacePage(d) {
  const rows = usage(d);
  const most = Math.max(...rows.map(([, bytes]) => bytes ?? 0));
  const big = d.envs.filter((e) => e.disposable && e.own > 50 << 20).sort((a, b) => b.own - a.own);
  const cache = (c) =>
    row({
      title: c.name,
      desc: [c.place, h("div", null, c.fix)],
      side: [
        h("span", { class: "amount" }, size(c.size)),
        d.canClean ? c.safe && button("清理", "cache", { arg: c.dir, off: busy() }) : c.copyable && button("复制命令", "copy", { arg: c.fix, lead: "copy", tip: c.fix }),
      ],
      key: c.dir,
    });
  const spare = (s) =>
    row({
      title: s.spec,
      desc: [s.place, h("div", null, s.why)],
      side: [
        h("span", { class: "amount" }, size(s.size)),
        s.merge && d.canClean ? button("合并", "merge", { arg: s.dir, off: busy() }) : s.fix && button("复制命令", "copy", { arg: s.fix, lead: "copy", tip: s.fix }),
      ],
      key: s.dir,
    });
  const env = (e) => {
    const sep = e.root.includes("\\") ? "\\" : "/";
    const place = e.kind === "modules" ? `${e.root}${sep}node_modules` : e.root;
    const waste = e.waste > 10 << 20 && tag(`${size(e.waste)} 重复`);
    return row({ title: [called(e), waste], desc: place, side: h("span", { class: "amount" }, size(e.own)), key: `${e.kind} ${e.root}` });
  };
  return [
    pageHead("空间", d.weighed ? `${when(d.weighed)} 量的。几处共用的文件只算一次。` : "正在量，过一会儿就有。"),
    card(null, null, rows.map(([name, bytes, note]) => meter(name, bytes, most, note))),
    d.caches.length > 0 && card("下载缓存", h("span", { class: "quiet small" }, "清掉之后，用到时会重新下载或编译"), d.caches.map(cache)),
    d.spares.length > 0 && card("重复或闲置的运行时", null, d.spares.map(spare)),
    d.orphans.length > 0 && card("原项目已移走的虚拟环境", "移入隔离区后可以撤销。确认不再使用后，到命令行清空隔离区。", d.orphans.map(([dir, project]) =>
      row({ title: dir, desc: `原项目位置：${project}`, side: button("移入隔离区", "orphan", { arg: dir, off: busy() }), key: dir }))),
    d.quarantine > 0 &&
      d.canPurge &&
      card(
        "隔离区",
        null,
        row({
          title: "合并时换下来的副本",
          desc: "确认一切正常之后再清空，清空后就不能撤销合并了",
          side: [h("span", { class: "amount" }, size(d.quarantine)), button("清空", "purge", { off: busy() })],
        }),
      ),
    big.length > 0 && card("各个项目里装的包", h("span", { class: "quiet small" }, "删掉它能腾出这么多。不再开发的项目，可以删掉它的 node_modules 或虚拟环境"), list("big", big, env)),
  ];
}

/* ---------- 环境问题 ---------- */

function problemsPage(d) {
  // 项目缺的版本在“项目”里说，那里能直接装。
  const items = d.findings.filter((f) => f.code !== "PROJECT_UNMET");
  const one = (f) => {
    const [lead, name] = LEVEL[f.level];
    const { kind, how } = f.fix;
    return h(
      "section",
      { class: "card finding", "data-key": f.title },
      h(
        "div",
        { class: "rowTitle" },
        icon(lead, 18, f.level),
        h("span", { class: "srOnly" }, name),
        h("span", { class: "rowName" }, f.title),
        d.canRescue && kind === "rescue" && tag("可以自动修复", "success"),
      ),
      f.detail?.length > 0 && h("ul", null, f.detail.map((line) => h("li", null, line))),
      kind === "command" && command(how),
      kind === "advice" && h("p", null, how),
    );
  };
  return [
    pageHead("环境", d.problemsDesc || "终端、SSH、AI 代理各自用到的版本对不对，启动脚本有没有互相打架。"),
    d.canRescue && (fixable(d) || !d.attached) && h("section", { class: "card finding" }, mending(d)),
    items.length === 0 && card(null, null, empty("ok", "没有发现问题", "good")),
    items.map(one),
  ];
}

/* ---------- 给 AI ---------- */

function aiPage(d) {
  const toolRow = (t) =>
    row({
      title: t.name,
      desc: t.note ? [t.place, h("div", null, t.note)] : t.place,
      side: [
        t.on && t.note && button("重新写入", "run", { arg: `tell ${t.file}`, off: busy() }),
        h("button", {
          type: "button",
          class: "switch",
          role: "switch",
          "aria-checked": String(t.on),
          "aria-label": `把清单写进 ${t.name}`,
          "data-act": "run",
          "data-arg": `${t.on ? "untell" : "tell"} ${t.file}`,
          disabled: busy(),
        }),
      ],
      key: t.file,
    });
  return [
    pageHead("给 AI", "这份清单告诉 AI：本机有什么、去哪里用、哪些事不要做。"),
    card(
      "写进它的规则文件",
      h("span", { class: "quiet small" }, "只加一段，随时可以关掉"),
      d.tools.length === 0 && h("p", { class: "quiet" }, "没有找到 Claude Code、Codex 这类工具。用下面的“复制”，粘贴给任何一个 AI 都行。"),
      d.tools.map(toolRow),
      d.paste.length > 0 && row({ title: d.paste.join("、"), desc: "没有可以写的规则文件。复制下面的内容，粘贴到它设置里的规则一栏", key: "paste" }),
    ),
    card("清单内容", button("复制", "prompt", { look: "ignite", lead: "copy" }), h("div", { class: "sheet", tabindex: "0" }, d.prompt)),
    alert("", "info", ["打开的开关会在本机的环境变化时自动更新。AI 自己也能随时查：", h("code", null, `${d.me} have <包名>`)]),
  ];
}

/* ---------- 改动记录 ---------- */

function historyPage(d) {
  const state = { done: ["生效中", "success"], undone: ["已撤销", ""], applying: ["没有做完", "danger"] };
  const one = (r) => {
    const swaps = Object.entries(r.defaults).map(([name, text]) => [`${name} 的默认版本`, text]);
    const [text, look] = state[r.status];
    return fold(
      `record ${r.id}`,
      { title: [r.title, tag(text, look)], desc: when(r.id), side: h("span", { class: "amount" }, `${r.steps.length + swaps.length} 处`) },
      () => [
        [...r.steps, ...swaps].map(([place, why]) => h("div", { class: "place" }, h("div", null, place, h("div", { class: "rowDesc" }, why)))),
        r.status !== "undone" && h("div", null, button("撤销", "undo", { arg: r.id, lead: "undo", off: busy() })),
      ],
    );
  };
  return [
    pageHead("改动记录", "codamend 改过的每一处都在这里，都能撤销。"),
    card(null, null, d.history.length === 0 && empty("history", "还没有改动过任何东西"), d.history.map(one)),
  ];
}

/* ---------- 查找 ---------- */

let waiting;

/** 每次输入之后，等手停下来再去问本机。 */
function lookUp(query) {
  clearTimeout(waiting);
  app.found = null;
  if (query === "") return;
  waiting = setTimeout(async () => {
    try {
      const found = await call("have", { name: query });
      if (found.name === $("search").value.trim()) app.found = found;
    } catch (error) {
      app.found = { name: query, places: [], error: error.message };
    }
    render();
  }, 180);
}

function searchPage(d, query) {
  const wanted = normal(query);
  const near = index(d).filter((item) => normal(item.name).includes(wanted));
  near.sort((a, b) => Number(normal(b.name) === wanted) - Number(normal(a.name) === wanted));
  const found = app.found;
  const place = (p, i) =>
    row({
      title: p.place,
      desc: p.how,
      side: [h("span", { class: "amount" }, p.version), p.copy && button("", "copy", { arg: p.copy, look: "", lead: "copy", tip: `复制 ${p.copy}` })],
      key: `${i}`,
    });
  const verdict = () => {
    if (found == null) return h("p", { class: "quiet" }, "正在找……");
    if (found.error) return alert("danger", "danger", found.error);
    if (found.places.length === 0) return empty("search", [`本机没有 ${query}`, near.length > 0 ? "，下面是名字相近的" : ""]);
    return found.places.map(place);
  };
  return [
    pageHead(found?.places.length > 0 ? `本机有 ${query}` : `查找 ${query}`),
    card(null, null, verdict()),
    near.length > 0 && card(`名字里带 ${query} 的包`, h("span", { class: "quiet small" }, `${near.length} 个`), list("near", near, packageRow)),
  ];
}

/* ---------- 整个页面 ---------- */

const PAGES = {
  "": ["总览", "home", overviewPage],
  packages: ["包", "package", packagesPage],
  projects: ["项目", "folders", projectsPage],
  env: ["环境变量", "sliders", envVarsPage],
  space: ["空间", "chart", spacePage],
  problems: ["环境", "health", problemsPage],
  ai: ["给 AI", "ai", aiPage],
  history: ["改动记录", "history", historyPage],
};
const route = () => location.hash.replace(/^#\/?/, "");

function navigation(d) {
  const counts = d && {
    packages: index(d).filter((item) => item.direct).length,
    projects: repos(d).length,
    problems: serious(d).length,
  };
  const query = $("search").value.trim();
  const item = ([path, [name, lead]]) => {
    if (path === "env") {
      const badge = d.env_vars?.navBadge;
      const isAlert = Boolean(d.env_vars?.navAlert);
      return h(
        "a",
        { class: "navItem", href: "#/env", "aria-current": route() === "env" && query === "" && "page" },
        icon(lead, 18),
        name,
        badge && h("span", { class: `count ${isAlert ? "alert" : ""}` }, badge),
      );
    }
    const count = counts?.[path];
    return h(
      "a",
      { class: "navItem", href: `#/${path}`, "aria-current": route() === path && query === "" && "page" },
      icon(lead, 18),
      name,
      count > 0 && h("span", { class: `count ${path === "problems" ? "alert" : ""}` }, `${count}`),
    );
  };
  const entries = Object.entries(PAGES).filter(([path]) => path !== "env" || d?.env_vars != null);
  const items = entries.map(item);
  return [...items.slice(0, -1), h("div", { class: "navGap" }), items.at(-1)];
}

function stageLine(d) {
  const { stage, job } = app;
  if (app.lost) return [];
  const doing = working() ? job.title : stage;
  const more = !working() && app.dirs > 0 ? `已看过 ${app.dirs.toLocaleString("zh-CN")} 个目录` : "";
  if (doing) return [h("div", { class: "busy" }, h("span", { class: "orb" }), h("div", null, doing, more && h("div", { class: "quiet" }, more)))];
  const about = h("a", { class: "about", href: "licenses.txt", target: "_blank", rel: "noopener" }, `codamend ${d?.version}`);
  return d ? [h("span", null, `盘点于 ${when(d.at)}`), about] : [];
}

function currentPage(d) {
  const again = `${remember("me") || "codamend"} open`;
  const stuck = (title, why) => h("div", { class: "first" }, h("h1", null, title), h("p", { class: "quiet" }, why), command(again));
  if (app.lost === "token") return stuck("这个网址已经失效", "为了安全，每次打开都会换一个新网址。在终端里重新运行：");
  if (d == null) {
    if (app.lost) return stuck("连不上本机的 codamend", "它可能已经关了。在终端里重新运行：");
    const text = app.dirs > 0 ? `已经看过 ${app.dirs.toLocaleString("zh-CN")} 个目录` : app.stage || "正在准备";
    return h(
      "div",
      { class: "first" },
      h("span", { class: "orb" }),
      h("h1", null, "正在看这台机器上有什么"),
      h("div", { class: "progress" }),
      h("p", { class: "quiet" }, `${text}。第一次要看整块磁盘，之后就快了。`),
    );
  }
  const query = $("search").value.trim();
  const [, , page] = PAGES[route()] ?? PAGES[""];
  const gone = app.lost && alert("warning", "offline", ["codamend 已经关了，下面是之前的结果。继续用就在终端里运行 ", h("code", null, again)]);
  return h("div", { class: "page", "data-key": query ? "search" : route() }, gone, query ? searchPage(d, query) : page(d));
}

function render() {
  const d = app.data;
  fill($("nav"), navigation(d));
  fill($("stage"), stageLine(d));
  fill($("tools"), [d && button("", "scan", { look: "", size: "md", lead: "refresh", tip: "重新扫描", off: app.stage !== "" || app.lost !== "" })].filter(Boolean));
  fill($("view"), [currentPage(d)]);
  const [name] = PAGES[route()] ?? PAGES[""];
  document.title = `${name} · codamend`;
  renderDialog();
}

/* ---------- 对话框、通知、提示 ---------- */

function renderDialog() {
  const box = $("dialog");
  const { dialog } = app;
  if (!dialog) return void (box.open && box.close());
  const body = { ask: askDialog, job: jobDialog, plan: planDialog }[dialog.kind](dialog);
  box.className = dialog.kind;
  fill(box, body);
  if (!box.open) box.showModal();
}

const dialogHead = (lead, title) => h("div", { class: "dialogHead" }, lead, h("h2", null, title));
const spinner = () => icon("spinner", 20, "spinner");

/** 不能反悔的事，先问一句。 */
function askDialog({ title, text, yes, act, arg, calm, other }) {
  const go = button(yes, "run", { arg: arg ? `${act} ${arg}` : act, look: calm ? "ink" : "danger", size: "lg" });
  return [
    h("div", { class: `badge ${calm ? "calm" : ""}` }, icon(calm || "warn", 24)),
    h("h2", null, title),
    h("p", null, text),
    h("div", { class: "stack" }, go, other && button(other[0], "run", { arg: other[1], size: "lg" }), button("取消", "close", { size: "lg" })),
  ];
}

function jobDialog({ job }) {
  if (!job) return [dialogHead(spinner(), "正在准备")];
  const running = job.done == null;
  const lead = running ? spinner() : icon(job.done ? "ok" : "danger", 22, job.done ? "good" : "critical");
  const title = running ? `正在${job.title}` : job.done ? `${job.title}，完成` : `${job.title}，没有成功`;
  const lines = job.lines.filter((line, i) => line !== "" || job.lines[i - 1] !== "");
  return [
    dialogHead(lead, title),
    h(
      "div",
      { class: "dialogBody" },
      running && h("div", { class: "progress" }),
      lines.length > 0 && h("div", { class: "sheet log", tabindex: "0" }, lines.join("\n")),
      !running && job.act === "rescue" && job.done && alert("", "info", "已经打开的终端、编辑器和 AI 代理要重开才会生效。"),
    ),
    h("div", { class: "dialogFoot" }, button(running ? "放到后台" : "好", "close", { look: running ? "fill" : "ink", size: "md" })),
  ];
}

function planDialog({ job }) {
  if (job?.done == null) return [dialogHead(spinner(), "正在想怎么修"), h("div", { class: "progress" })];
  let plan;
  try {
    plan = JSON.parse(job.lines.find((line) => line.startsWith("{")));
  } catch {
    return jobDialog({ job: { ...job, done: false } });
  }
  const part = (p) =>
    h(
      "div",
      { class: "part" },
      h("h3", { class: p.tone }, p.title),
      p.rows.length > 0 && h("table", null, h("tbody", null, p.rows.map((cells) => h("tr", null, cells.map((cell) => h("td", null, cell)))))),
      p.notes.map((note) => h("p", null, note)),
    );
  const [title, yes] = fixable(app.data) || plan.attached ? ["修复方案", "执行修复"] : ["接入方案", "接入"];
  return [
    dialogHead(icon("health", 22), title),
    h("div", { class: "dialogBody" }, h("p", { class: "quiet" }, "还没有改动任何东西。执行之后会重新检查每个入口，不对就自动还原；以后也随时能撤销。"), plan.parts.map(part)),
    h("div", { class: "dialogFoot" }, button("先不改", "close", { size: "md" }), button(yes, "run", { arg: "rescue", look: "ink", size: "md" })),
  ];
}

function toast(text, look = "") {
  const box = h("div", { class: `toast ${look}` }, icon(look ? "danger" : "check", 18), text);
  $("toasts").replaceChildren(box);
  setTimeout(() => box.remove(), look ? 6000 : 3200);
}

async function copy(text, done = "已复制") {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    // 经过转发的网址不一定允许用剪贴板接口，退回老办法。
    const box = h("textarea", { class: "srOnly" });
    box.value = text;
    (app.dialog ? $("dialog") : document.body).append(box);
    box.select();
    const ok = document.execCommand("copy");
    box.remove();
    if (!ok) return toast("浏览器不让复制，请手动选中", "danger");
  }
  toast(done);
}

let tipTimer;

function showTip(target) {
  clearTimeout(tipTimer);
  const tip = $("tip");
  tip.hidden = true;
  if (!target) return;
  tipTimer = setTimeout(() => {
    if (!target.isConnected) return;
    tip.textContent = target.dataset.tip;
    tip.hidden = false;
    (target.closest("dialog") ?? document.body).append(tip);
    const [at, own] = [target.getBoundingClientRect(), tip.getBoundingClientRect()];
    const x = Math.min(Math.max(12, at.left + at.width / 2 - own.width / 2), innerWidth - own.width - 12);
    const y = at.top > own.height + 12 ? at.top - own.height - 8 : at.bottom + 8;
    tip.style.setProperty("left", `${x}px`);
    tip.style.setProperty("top", `${y}px`);
  }, 400);
}

/* ---------- 点了之后做什么 ---------- */

/** 动手之前问一句。`calm` 是不会丢东西的事用的图标，不写就按危险的来；`other` 是另一个选择。 */
const ask = (title, text, yes, act, arg, calm = "", other = null) => {
  app.dialog = { kind: "ask", title, text, yes, act, arg, calm, other };
  render();
};

const ACTS = {
  copy: (text) => copy(text),
  prompt: () => copy(app.data.prompt, "已复制，粘贴给任何一个 AI 对话就行"),
  handOver: (text) => copy(text, "已复制，粘贴给 AI 就行"),
  tell: () => run("tell", ""),
  install: (arg) => run("install", arg),
  adopt: (root, target) => {
    const rt = app.data.runtimes.find((rt) => rt.installs.some((i) => i.idle === root));
    if (!rt) return toast("这份程序有变化，请重新扫描");
    const i = rt.installs.find((i) => i.idle === root);
    const need = target ?? (rt.installs.some((i) => i.usable) ? null : rt.id);
    const text = `登记时会试运行 ${root}。请先确认来源可信。登记不会更改 PATH，也不会切换默认版本。`;
    ask(`用这份 ${rt.name} ${i.version}？`, text, "是我放的，用它", "adopt", root, "check", need && ["另外下载一份", `fresh ${need}`]);
  },
  tool: (what) => {
    const { fix } = app.data.lacks.concat(app.data.projects.flatMap((p) => p.gaps.map((gap) => ({ gap })))).find(({ gap }) => gap.what === what).gap;
    ask(`安装 ${what}？`, `会运行 ${fix}。`, "安装", "tool", what, "download");
  },
  run: (arg) => run(...arg.split(/ (.*)/, 2)),
  undo: (id) => {
    const record = app.data.history.find((r) => r.id === id);
    ask("撤销这次改动？", `“${record.title}”改过的地方会恢复成原来的样子。`, "撤销", "undo", id);
  },
  orphan: (dir) => ask("移入隔离区？", `请确认没有其他项目使用 ${dir}。移走后原路径将不可用，可在改动记录中撤销。`, "移入隔离区", "orphan", dir),
  cache: (dir) => {
    const c = app.data.caches.find((c) => c.dir === dir);
    ask(`清理 ${c.name}？`, `会运行 ${c.fix}，腾出大约 ${size(c.size)}。以后用到时会重新下载或重新编译。`, "清理", "cache", dir);
  },
  merge: (dir) => {
    const s = app.data.spares.find((s) => s.dir === dir);
    ask(`合并 ${s.spec}？`, `${s.place} ${s.why}。原位会留一个链接，照样能用；换下来的那份先放进隔离区，可以撤销。`, "合并", "merge", dir);
  },
  purge: () => ask("清空隔离区？", `会彻底删掉合并时换下来的副本，腾出 ${size(app.data.quarantine)}。之后就不能撤销那些合并了。`, "清空", "purge"),
  close: () => {
    app.dialog = null;
    render();
  },
  scan: async () => {
    await call("scan").catch((error) => toast(error.message, "danger"));
  },
  fold: (id) => {
    if (!app.open.delete(id)) app.open.add(id);
    render();
  },
  pick: (arg) => {
    const [name, value] = arg.split(" ");
    app[name] = value;
    app.more = {};
    render();
  },
  more: (name) => {
    app.more[name] = (app.more[name] ?? 60) + 200;
    render();
  },
};

document.addEventListener("click", (event) => {
  const target = event.target.closest("[data-act]");
  if (target) ACTS[target.dataset.act](target.dataset.arg ?? "", target.dataset.target);
  // 点了左边的栏目，就是不想再查了。
  else if (event.target.closest("a[href^='#']")) setQuery("");
});
document.addEventListener("pointerover", (event) => showTip(event.target.closest?.("[data-tip]")));
document.addEventListener("focusin", (event) => showTip(event.target.matches(":focus-visible") && event.target.closest("[data-tip]")));
document.addEventListener("pointerdown", () => showTip(null));

function setQuery(text) {
  const box = $("search");
  if (box.value === text) return;
  box.value = text;
  lookUp(text);
}

$("search").addEventListener("input", (event) => {
  app.more = {};
  lookUp(event.target.value.trim());
  render();
});
$("search").addEventListener("keydown", (event) => {
  if (event.key !== "Escape") return;
  setQuery("");
  event.target.blur();
  render();
});
document.addEventListener("keydown", (event) => {
  const typing = event.target.matches("input, textarea") || event.ctrlKey || event.metaKey || event.altKey;
  if (event.key !== "/" || typing || app.dialog) return;
  event.preventDefault();
  $("search").focus();
});
$("dialog").addEventListener("close", () => (app.dialog = null));
$("dialog").addEventListener("click", (event) => event.target === $("dialog") && ACTS.close());

window.addEventListener("hashchange", () => {
  // 又运行了一次 codamend open，新网址开在了同一个标签页里。
  if (/^#[0-9a-f]{32}$/.test(location.hash)) return location.reload();
  app.more = {};
  scrollTo(0, 0);
  render();
  $("view").querySelector("h1")?.focus({ preventScroll: true });
});
// 关掉网页，本机的服务过几秒也会自己结束。
window.addEventListener("pagehide", () => call("bye", {}, { keepalive: true }).catch(() => {}));

$("searchIcon").append(icon("search"));
render();
listen();
