// 衡 · 设置 —— 前端（原生 JS，无框架）

const PAGES = [
  { id: "profile", name: "个人中心" },
  { id: "schemas", name: "输入方案" },
  { id: "look",    name: "外观" },
  { id: "cand",    name: "候选" },
  ...(window.__hengPersonal ? [{ id: "personal", name: "个人信息" }] : []),
  { id: "keys",    name: "快捷键" },
  { id: "punct",   name: "标点符号" },
  { id: "dict",    name: "词库" },
  { id: "service", name: "服务" },
  { id: "about",   name: "关于" },
];

// 默认打开第一页（输入方案）；菜单可用 --page 指定落到某一页
let pageId = PAGES[0].id;
let S = null;          // 最近一次 state
let lastRuntime = "";   // 上次看到的运行时状态（选项/同步），用来判断要不要刷新页面
let seq = 0;
const pending = new Map();

function ipc(cmd, args) {
  const id = ++seq;
  if (window.__hengHttp) {
    // 浏览器模式：没有 window.ipc，走本机 HTTP（同一套 {id,cmd,args} 协议）
    //
    // 必须带超时：输入法重启后旧端口可能被别的进程占着，连接会一直挂着，
    // Promise 永不 settle —— 表现就是「点了没反应」，加载遮罩也一直不消失。
    const ctl = new AbortController();
    const ms = cmd === "dict.upload" ? 60000 : 15000;
    const timer = setTimeout(() => ctl.abort(), ms);
    return fetch("/api", {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        "X-Heng-Token": window.__hengToken || "",
      },
      body: JSON.stringify({ id, cmd, args: args || null }),
      signal: ctl.signal,
    })
      .then((r) => r.json())
      .then((j) => (j && j.payload) || { ok: false, error: "bad reply" })
      .catch(() => ({ ok: false, error: "本地接口不可用（设置助手可能已退出，请重新打开设置）" }))
      .finally(() => clearTimeout(timer));
  }
  return new Promise((resolve) => {
    pending.set(id, resolve);
    window.ipc.postMessage(JSON.stringify({ id, cmd, args: args || null }));
  });
}

window.__reply = (id, payload) => {
  const fn = pending.get(id);
  pending.delete(id);
  if (fn) fn(payload);
};

// ---------- 通用 UI ----------

let toastTimer = 0;
function setToast(text, isErr) {
  const t = document.getElementById("toast");
  t.textContent = text || "";
  t.className = text ? "show" + (isErr ? " err" : "") : "";
  clearTimeout(toastTimer);
  if (text) {
    toastTimer = setTimeout(() => { t.className = ""; }, 3200);
  }
}

let loadingSince = 0, loadingTimer = 0;
function showLoading(text) {
  const el = document.getElementById("loading");
  el.querySelector(".text").textContent = text || "加载中…";
  el.classList.add("show");
  loadingSince = Date.now();
  clearTimeout(loadingTimer);
}
function hideLoading() {
  const el = document.getElementById("loading");
  const wait = Math.max(0, 250 - (Date.now() - loadingSince));
  clearTimeout(loadingTimer);
  loadingTimer = setTimeout(() => el.classList.remove("show"), wait);
}

let confirmResolve = null;
function confirmDialog(title, msg, okText) {
  const el = document.getElementById("confirm");
  el.querySelector(".title").textContent = title;
  el.querySelector(".msg").textContent = msg;
  el.querySelector("#c-ok").textContent = okText || "确定";
  el.classList.add("show");
  return new Promise((r) => { confirmResolve = r; });
}
function closeConfirm(v) {
  document.getElementById("confirm").classList.remove("show");
  const fn = confirmResolve; confirmResolve = null;
  if (fn) fn(v);
}
document.getElementById("c-cancel").onclick = () => closeConfirm(false);
document.getElementById("c-ok").onclick = () => closeConfirm(true);
document.getElementById("confirm").onclick = (e) => {
  if (e.target.id === "confirm") closeConfirm(false);
};

function el(tag, cls, text) {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text != null) n.textContent = text;
  return n;
}

function copyText(text, okMsg) {
  if (!text) return;
  const fallback = () => {
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    try {
      document.execCommand("copy");
      setToast(okMsg || "已复制", false);
    } catch {
      setToast("复制失败，请手动选中复制", true);
    }
    ta.remove();
  };
  if (navigator.clipboard && navigator.clipboard.writeText) {
    navigator.clipboard.writeText(text)
      .then(() => setToast(okMsg || "已复制", false))
      .catch(fallback);
  } else {
    fallback();
  }
}

function row(title, sub, opts) {
  opts = opts || {};
  const r = el("div", "row" + (opts.click ? " click" : ""));
  const name = el("span", "name", title);
  r.appendChild(name);
  if (opts.tag) r.appendChild(el("span", "tag", opts.tag));
  r.appendChild(el("div", "spacer"));
  if (sub) r.appendChild(el("span", "sub", sub));
  if (opts.pill != null) {
    const p = el("div", "pill" + (opts.pill ? " on" : ""), opts.pill ? "已开启" : "已关闭");
    p.onclick = (e) => { e.stopPropagation(); opts.onPill && opts.onPill(); };
    r.appendChild(p);
  }
  if (opts.extra) r.appendChild(opts.extra);
  if (opts.click) r.onclick = opts.click;
  return r;
}

function actions(btns) {
  const box = document.getElementById("actions");
  box.innerHTML = "";
  for (const b of btns) {
    const n = el("button", b.danger ? "danger" : "", b.text);
    n.onclick = b.onClick;
    box.appendChild(n);
  }
}

// ---------- 导航 ----------

function openPersonalPage() {
  pageId = "personal";
  renderNav();
  render();
}

function renderNav() {
  const nav = document.getElementById("nav");
  nav.innerHTML = "";
  for (const p of PAGES) {
    const n = el("div", "item" + (p.id === pageId ? " active" : ""), p.name);
    n.onclick = () => { pageId = p.id; renderNav(); render(); };
    nav.appendChild(n);
  }
}

// ---------- 各页 ----------

function pageSchemas() {
  head("输入方案 · 点击设为默认（排到最前）");
  const rows = document.getElementById("rows");
  rows.innerHTML = "";
  if (!S.schemas.length) { rows.appendChild(el("div", "empty", "没有可用方案")); return; }
  S.schemas.forEach((s, i) => {
    rows.appendChild(row(s.name, s.name === s.id ? "" : s.id, {
      tag: i === 0 ? "默认" : null,
      click: async () => {
        if (i === 0) return;
        const r = await ipc("schema.default", { id: s.id });
        if (!r.ok) return setToast("切换失败：" + r.error, true);
        setToast("默认方案已改为「" + s.name + "」（后台部署中）", false);
        load({ quiet: true });
      },
    }));
  });
  actions([]);
}

/// 带刻度的滑块块：字号、粗细共用
function sliderBlock(opts) {
  const box = el("div", "sblock");
  const head = el("div", "shead");
  head.appendChild(el("span", "", opts.title));
  const val = el("span", "val", opts.format(opts.value));
  head.appendChild(val);

  const srow = el("div", "srow");
  const input = document.createElement("input");
  input.type = "range";
  input.min = String(opts.min);
  input.max = String(opts.max);
  input.step = String(opts.step);
  input.value = String(opts.value);
  input.oninput = () => { val.textContent = opts.format(Number(input.value)); };
  input.onchange = () => opts.onChange(Number(input.value));
  srow.appendChild(input);

  // 手柄宽 14px：轨道可用区间是 [7px, 100%-7px]，刻度和标签都按这个算，
  // 否则刻度落在两端、手柄中心却偏移半个手柄宽
  const THUMB = 14;
  const posAt = (t) => "calc(" + (THUMB / 2) + "px + (100% - " + THUMB + "px) * " + t + ")";

  const count = Math.round((opts.max - opts.min) / opts.step);
  for (let i = 0; i <= count; i++) {
    const t = el("div", "tick" + (i === 0 || i === count ? " major" : ""));
    t.style.left = posAt(i / count);
    t.style.transform = "translateX(-50%)";
    srow.appendChild(t);
  }
  box.appendChild(head);
  box.appendChild(srow);

  if (opts.labels) {
    const lab = el("div", "slabels");
    for (const item of opts.labels) {
      const sp = el("span", "", item.text);
      if (item.at <= 0) {
        sp.style.left = "0";
      } else if (item.at >= 1) {
        sp.style.left = "100%";
        sp.style.transform = "translateX(-100%)";
      } else {
        sp.style.left = posAt(item.at);
        sp.style.transform = "translateX(-50%)";
      }
      lab.appendChild(sp);
    }
    box.appendChild(lab);
  }
  return box;
}

function pageLook() {
  head("外观 · 改动即时生效");
  const rows = document.getElementById("rows");
  rows.innerHTML = "";
  const a = S.appearance;
  const pick = (obj, camel, snake, def) =>
    (obj[camel] != null ? obj[camel] : (obj[snake] != null ? obj[snake] : def));

  // 1. 内置主题预设
  const presets = a.presets || [];
  if (presets.length) {
    const sbar = el("div", "section-bar");
    sbar.style.marginTop = "0";
    sbar.appendChild(el("span", "", "内置主题预设"));
    rows.appendChild(sbar);

    const grid = el("div", "theme-grid");
    for (const p of presets) {
      const same = Array.isArray(p.colors) && p.colors.length === 4 &&
        p.colors.every((c, idx) => (a.colors[idx] || "").toLowerCase() === c.toLowerCase());
      const card = el("div", "theme-card" + (same ? " active" : ""));
      const prev = el("div", "theme-preview");
      prev.style.background = p.colors[0];
      const hi = el("span", "hi", "衡");
      hi.style.background = p.colors[1];
      hi.style.color = p.colors[2];
      const tx = el("span", "", "字");
      tx.style.color = p.colors[3];
      prev.appendChild(hi);
      prev.appendChild(tx);
      card.appendChild(prev);
      card.appendChild(el("span", "theme-name", p.name));
      card.onclick = async () => {
        const r = await ipc("appearance.preset", { id: p.id });
        if (!r.ok) return setToast("切换主题失败：" + r.error, true);
        setToast("已应用主题「" + p.name + "」", false);
        load({ quiet: true });
      };
      grid.appendChild(card);
    }
    rows.appendChild(grid);
  }

  // 2. 跟随系统深浅色
  const followSys = !!pick(a, "followSystem", "follow_system", false);
  rows.appendChild(row("跟随系统深浅色",
    followSys ? "随系统浅色/深色自动切换底色与字色（保留强调色）" : "固定使用下方自定义配色", {
    pill: followSys,
    onPill: async () => {
      const r = await ipc("appearance.followSystem", { on: !followSys });
      if (!r.ok) return setToast("保存失败：" + r.error, true);
      setToast(!followSys ? "已开启跟随系统深浅色" : "已关闭跟随系统深浅色", false);
      load({ quiet: true });
    },
  }));

  // 3. 候选窗排布（默认横排最优兼容，竖排按需切换）
  const horizontal = pick(a, "horizontal", "horizontal", true) !== false;
  rows.appendChild(row("候选窗横排显示",
    horizontal ? "当前：横排候选条（默认推荐）" : "当前：竖排候选列表", {
    pill: horizontal,
    onPill: async () => {
      const r = await ipc("appearance.horizontal", { on: !horizontal });
      if (!r.ok) return setToast("保存失败：" + r.error, true);
      setToast(!horizontal ? "已切换为横排候选窗" : "已切换为竖排候选窗", false);
      load({ quiet: true });
    },
  }));

  // 4. 每页候选数（0 = 自动铺满 / 3–9 = 固定条数）
  const rawPageSize = Number(pick(a, "pageSize", "page_size", 0));
  const psBox = sliderBlock({
    title: "每页候选数",
    min: 3, max: 9, step: 1, value: rawPageSize >= 3 ? rawPageSize : 5,
    format: (v) => v + " 个",
    labels: [
      { at: 0, text: "3" },
      { at: 2 / 6, text: "5" },
      { at: 1, text: "9" },
    ],
    onChange: async (v) => {
      const r = await ipc("appearance.pageSize", { n: v });
      if (!r.ok) return setToast("保存失败：" + r.error, true);
      setToast("每页候选数已设为 " + v + " 个", false);
      load({ quiet: true });
    },
  });
  if (rawPageSize <= 0) {
    const valSpan = psBox.querySelector(".val");
    if (valSpan) valSpan.textContent = "自动（横排铺满）";
  } else {
    const headEl = psBox.querySelector(".shead");
    if (headEl) {
      const autoBtn = el("button", "mini-btn", "恢复自动");
      autoBtn.style.marginLeft = "8px";
      autoBtn.onclick = async () => {
        const r = await ipc("appearance.pageSize", { n: 0 });
        if (!r.ok) return setToast("保存失败：" + r.error, true);
        setToast("已恢复自动（横排按宽度铺满）", false);
        load({ quiet: true });
      };
      headEl.appendChild(autoBtn);
    }
  }
  rows.appendChild(psBox);

  rows.appendChild(row("内嵌编码（inline preedit）", a.inline ? "候选直接显示在输入框内" : "候选在浮窗显示", {
    pill: a.inline,
    onPill: async () => {
      const r = await ipc("appearance.inline", { on: !a.inline });
      if (!r.ok) return setToast("保存失败：" + r.error, true);
      setToast("已切换内嵌编码", false);
      load({ quiet: true });
    },
  }));

  rows.appendChild(sliderBlock({
    title: "候选字号",
    min: 14, max: 20, step: 1, value: a.font,
    format: (v) => v + " px",
    labels: [
      { at: 0, text: "最小" },
      { at: 2 / 6, text: "默认" },
      { at: 1, text: "最大" },
    ],
    onChange: async (v) => {
      const r = await ipc("appearance.font", { n: v });
      if (!r.ok) return setToast("保存失败：" + r.error, true);
      setToast("字号已保存", false);
      load({ quiet: true });
    },
  }));

  // 文字粗细：滚轴（400 常规 / 500 中黑 / 600 半粗 / 700 加粗）
  const WEIGHT_NAMES = { 400: "常规", 500: "中黑", 600: "半粗", 700: "加粗" };
  const weightRow = (title, which, cur) => {
    rows.appendChild(sliderBlock({
      title,
      min: 400, max: 700, step: 100, value: cur,
      format: (v) => WEIGHT_NAMES[v] || String(v),
      labels: [
        { at: 0, text: "常规" },
        { at: 1 / 3, text: "中黑" },
        { at: 2 / 3, text: "半粗" },
        { at: 1, text: "加粗" },
      ],
      onChange: async (v) => {
        const res = await ipc("appearance.weight", { which, value: v });
        if (!res.ok) return setToast("保存失败：" + res.error, true);
        setToast(title + "：" + (WEIGHT_NAMES[v] || v), false);
        load({ quiet: true });
      },
    }));
  };
  weightRow("默认文字粗细", "text", pick(a, "weightText", "weight_text", 400));
  weightRow("选中文字粗细", "hilite", pick(a, "weightHilite", "weight_hilite", 600));

  const KEYS = ["back", "hilite_back", "hilite_text", "text"];
  a.colors.forEach((c, i) => {
    const r = row(a.labels[i] || KEYS[i], c || "默认");
    const sw = document.createElement("button");
    sw.className = "swatch";
    sw.title = "点击选色";
    if (c === "transparent") {
      // 显式「不填充」才画棋盘格
      sw.style.background =
        "repeating-conic-gradient(#ddd 0% 25%, #fff 0% 50%) 50% / 8px 8px";
    } else if (c && c.startsWith("#")) {
      sw.style.background = c;
    } else {
      sw.style.background = "#f0f1f4";   // 未自定义：中性灰，表示用主题默认
    }
    sw.onclick = () => openPicker(i);
    r.appendChild(sw);
    rows.appendChild(r);
  });
  actions([]);
}

function pageKeys() {
  head("快捷键 · 点击切换下一档");
  const rows = document.getElementById("rows");
  rows.innerHTML = "";
  const k = S.keys;
  const defs = [
    ["简繁切换键", "simp", k.simpLabels],
    ["标点切换键", "punct", k.punctLabels],
    ["全半角切换键", "full", k.fullLabels],
  ];
  for (const [title, key, labels] of defs) {
    const cur = k[key];
    rows.appendChild(row(title, labels[cur] || "—", {
      click: async () => {
        const next = (cur + 1) % labels.length;
        const payload = { simp: k.simp, punct: k.punct, full: k.full };
        payload[key] = next;
        const r = await ipc("keys.set", payload);
        if (!r.ok) return setToast("保存失败：" + r.error, true);
        setToast(title + "：" + labels[next] + "（输入法后台部署中）", false);
        load({ quiet: true });
      },
    }));
  }
  actions([]);
}

function pagePunct() {
  head("标点符号 · 立即生效");
  const rows = document.getElementById("rows");
  rows.innerHTML = "";
  const on = runtimeOn("ascii_punct", S.asciiPunct);
  rows.appendChild(row("半角标点模式", on ? "当前输出半角标点" : "当前输出全角标点", {
    pill: on,
    onPill: async () => {
      showLoading("正在切换…");
      const r = await ipc("punct.set", { on: !on });
      hideLoading();
      if (!r.ok) return setToast("切换失败：" + r.error, true);
      setToast(on ? "已切到全角标点" : "已切到半角标点", false);
      // 选项由输入法进程应用，稍等再刷新
      setTimeout(() => load({ quiet: true }), 600);
    },
  }));
  actions([]);
}

function pageCand() {
  head("候选 · 显示策略与模糊音，改完立即生效");
  const rows = document.getElementById("rows");
  rows.innerHTML = "";
  if (window.__hengPersonal) {
    const open = el("button", "mini-btn", "管理信息");
    open.onclick = openPersonalPage;
    rows.appendChild(row("个人信息补全", "手机号、邮箱、QQ 号和自定义内容", { extra: open }));
  }
  // [显示名, state.json 里的键, 默认值, 开启时的说明, 关闭时的说明]
  const defs = [
    ["英文词优先", "english_priority", true,
      "整串是英文单词时排到第一个候选", "按原始拼音词序（英文可能在后几页）"],
    ["表情候选", "emoji_candidates", true,
      "命中的候选词后面跟一个对应表情", "不插入表情候选"],
    ["快打拼写纠错", "typo_correction", false,
      "自动纠正相邻字母误敲（如 wozneme → 我怎么）",
      "仅保留常规纠错（如 qui→qiu、hoa→hao）"],
  ];
  for (const [name, key, defOn, onText, offText] of defs) {
    const on = runtimeOn(key, defOn);
    rows.appendChild(row(name, on ? onText : offText, {
      pill: on,
      onPill: async () => {
        const r = await ipc("feature.set", { key, on: !on });
        if (!r.ok) return setToast("切换失败：" + r.error, true);
        if (!S.runtime) S.runtime = {};
        S.runtime[key] = !on;
        render();
        setToast(name + (on ? "已关闭" : "已开启"), false);
        setTimeout(() => load({ quiet: true }), 1500);
      },
    }));
  }

  // ---- 模糊音配置（8 组即时生效） ----
  const FUZZY_ITEMS = [
    ["zh_z", "z ↔ zh", "平翘舌", true],
    ["ch_c", "c ↔ ch", "平翘舌", true],
    ["sh_s", "s ↔ sh", "平翘舌", true],
    ["l_n", "l ↔ n", "鼻边音", true],
    ["f_h", "f ↔ h", "唇齿/舌根", false],
    ["an_ang", "an ↔ ang", "前后鼻音", true],
    ["en_eng", "en ↔ eng", "前后鼻音", true],
    ["in_ing", "in ↔ ing", "前后鼻音", true],
  ];
  const fuzzyState = (key, defOn) => {
    if (S.runtime && S.runtime.fuzzy && typeof S.runtime.fuzzy[key] === "boolean") {
      return S.runtime.fuzzy[key];
    }
    if (S.fuzzy && typeof S.fuzzy[key] === "boolean") return S.fuzzy[key];
    return defOn;
  };
  const applyFuzzyAll = async (map, msg) => {
    const r = await ipc("fuzzy.set", { all: map });
    if (!r.ok) return setToast("保存失败：" + r.error, true);
    if (!S.runtime) S.runtime = {};
    S.runtime.fuzzy = Object.assign({}, S.runtime.fuzzy || {}, map);
    S.fuzzy = Object.assign({}, S.fuzzy || {}, map);
    render();
    setToast(msg, false);
    setTimeout(() => load({ quiet: true }), 1200);
  };

  const sbar = el("div", "section-bar");
  sbar.appendChild(el("span", "", "模糊音（即时生效，无需重新部署）"));
  const mbtns = el("div", "mini-btns");
  const btnAllOn = el("button", "mini-btn", "全开");
  btnAllOn.onclick = () => {
    const m = {};
    FUZZY_ITEMS.forEach(([k]) => { m[k] = true; });
    applyFuzzyAll(m, "已开启全部模糊音");
  };
  const btnAllOff = el("button", "mini-btn", "全关");
  btnAllOff.onclick = () => {
    const m = {};
    FUZZY_ITEMS.forEach(([k]) => { m[k] = false; });
    applyFuzzyAll(m, "已关闭全部模糊音");
  };
  const btnDef = el("button", "mini-btn", "恢复默认");
  btnDef.onclick = () => {
    const m = {};
    FUZZY_ITEMS.forEach(([k, , , d]) => { m[k] = d; });
    applyFuzzyAll(m, "已恢复默认模糊音");
  };
  mbtns.appendChild(btnAllOn);
  mbtns.appendChild(btnAllOff);
  mbtns.appendChild(btnDef);
  sbar.appendChild(mbtns);
  rows.appendChild(sbar);

  const fgrid = el("div", "fuzzy-grid");
  for (const [key, pair, desc, defOn] of FUZZY_ITEMS) {
    const on = fuzzyState(key, defOn);
    const item = el("div", "fuzzy-item");
    const left = el("div");
    left.appendChild(el("span", "fuzzy-pair", pair));
    left.appendChild(el("span", "fuzzy-sub", desc));
    const pill = el("div", "pill" + (on ? " on" : ""), on ? "已开启" : "已关闭");
    item.appendChild(left);
    item.appendChild(pill);
    item.onclick = async () => {
      const next = !on;
      const r = await ipc("fuzzy.set", { key, on: next });
      if (!r.ok) return setToast("保存失败：" + r.error, true);
      if (!S.runtime) S.runtime = {};
      if (!S.runtime.fuzzy) S.runtime.fuzzy = {};
      S.runtime.fuzzy[key] = next;
      if (!S.fuzzy) S.fuzzy = {};
      S.fuzzy[key] = next;
      render();
      setToast("模糊音 " + pair + (next ? " 已开启" : " 已关闭"), false);
      setTimeout(() => load({ quiet: true }), 1200);
    };
    fgrid.appendChild(item);
  }
  rows.appendChild(fgrid);

  rows.appendChild(el("div", "hint",
    "以上选项与模糊音全部即时生效，并随账号自动备份同步。"));
  actions([]);
}

/// 运行时状态优先（真实生效值），没有就退回配置文件
function runtimeOn(key, fallback) {
  const rt = S.runtime;
  if (rt && typeof rt[key] === "boolean") return rt[key];
  return !!fallback;
}

let dictTab = "packs"; // "packs" | "phrases"
let phraseListCache = null;
let phraseQuery = "";
let phraseEditing = null; // null | { id: number|null, code, text, weight }

async function loadPhrases() {
  const r = await ipc("phrase.list", {});
  if (r.ok && r.data && Array.isArray(r.data.phrases)) {
    phraseListCache = r.data.phrases;
    if (pageId === "dict" && dictTab === "phrases") pageDict();
  }
}

function pageDict() {
  const enabled = S.packs.filter((p) => p.enabled).length;
  const pCount = phraseListCache != null
    ? phraseListCache.length
    : (S.phrase ? S.phrase.entries : 0);
  head(dictTab === "packs"
    ? "词库 · " + enabled + " 个行业词库，点击胶囊启用/停用"
    : "自定义短语 · 共 " + pCount + " 条（custom_phrase.txt，增删改毫秒级生效）");
  const rows = document.getElementById("rows");
  rows.innerHTML = "";

  // 分段切换：行业词库 | 自定义短语
  const tabs = el("div", "seg-tabs");
  const tPacks = el("div", "seg-tab" + (dictTab === "packs" ? " active" : ""),
    "行业词库 (" + S.packs.length + ")");
  tPacks.onclick = () => { dictTab = "packs"; phraseEditing = null; pageDict(); };
  const tPhrases = el("div", "seg-tab" + (dictTab === "phrases" ? " active" : ""),
    "自定义短语 (" + pCount + ")");
  tPhrases.onclick = () => {
    dictTab = "phrases";
    pageDict();
    loadPhrases();
  };
  tabs.appendChild(tPacks);
  tabs.appendChild(tPhrases);
  rows.appendChild(tabs);

  if (dictTab === "phrases") {
    renderPhrasesTab(rows);
    return;
  }

  if (!S.packs.length) rows.appendChild(el("div", "empty", "还没有行业词库，点下方「导入词库」添加"));

  for (const p of S.packs) {
    const pill = el("div", "pill" + (p.enabled ? " on" : ""), p.enabled ? "已启用" : "已停用");
    pill.onclick = async () => {
      pill.style.opacity = .5;
      showLoading(p.enabled ? "正在停用…" : "正在启用…");
      const r = await ipc("dict.toggle", { name: p.name, on: !p.enabled });
      hideLoading();
      if (!r.ok) return setToast("切换失败：" + r.error, true);
      setToast(p.name + (p.enabled ? " 已停用" : " 已启用"), false);
      load({ quiet: true });
    };
    const del = el("button", "row-del", "删除");
    del.onclick = async (e) => {
      e.stopPropagation();
      const msg = p.enabled
        ? "「" + p.name + "」正在启用，删除会先停用它，然后移除词库文件。此操作不可撤销。"
        : "「" + p.name + "」的词库文件将被移除，此操作不可撤销。";
      if (!(await confirmDialog("删除词库", msg, "删除"))) return;
      showLoading("正在删除…");
      const r = await ipc("dict.remove", { name: p.name });
      hideLoading();
      if (!r.ok) return setToast("删除失败：" + r.error, true);
      setToast("已删除：" + p.name, false);
      load({ quiet: true });
    };
    const ren = el("button", "row-del", "改名");
    ren.onclick = (e) => {
      e.stopPropagation();
      startRenameDict(r, p.name);
    };
    const r = row(p.name, p.entries + " 条 · " + (p.bytes / 1024).toFixed(0) + " KB");
    r.appendChild(pill);
    r.appendChild(ren);
    r.appendChild(del);
    rows.appendChild(r);
  }

  actions([{ text: "导入词库", onClick: pickAndImportDict }]);
}

function renderPhrasesTab(rows) {
  actions([]);
  if (phraseListCache === null) {
    rows.appendChild(el("div", "empty", "正在加载自定义短语…"));
    loadPhrases();
    return;
  }

  // 搜索栏 + 新增按钮
  const bar = el("div", "phrase-bar");
  const search = document.createElement("input");
  search.placeholder = "搜索编码或短语内容…";
  search.value = phraseQuery;
  search.oninput = () => {
    phraseQuery = search.value;
    renderPhraseRows(listWrap);
  };
  const addBtn = el("button", "primary", "+ 新增短语");
  addBtn.onclick = () => {
    phraseEditing = { id: null, code: "", text: "", weight: 100 };
    pageDict();
  };
  bar.appendChild(search);
  bar.appendChild(addBtn);
  rows.appendChild(bar);

  // 新增/编辑表单
  if (phraseEditing) {
    const form = el("div", "phrase-form");
    const grid = el("div", "phrase-form-grid");

    const mkField = (label, val, placeholder, type) => {
      const lab = el("label", "", label);
      const inp = document.createElement("input");
      inp.type = type || "text";
      inp.value = String(val ?? "");
      inp.placeholder = placeholder || "";
      lab.appendChild(inp);
      return { lab, inp };
    };
    const fCode = mkField("输入编码", phraseEditing.code, "如 yx / dz");
    const fText = mkField("短语内容", phraseEditing.text, "如 name@example.com");
    const fWeight = mkField("权重", phraseEditing.weight, "100", "number");
    grid.appendChild(fCode.lab);
    grid.appendChild(fText.lab);
    grid.appendChild(fWeight.lab);
    form.appendChild(grid);

    const foot = el("div", "phrase-form-foot");
    const btnCancel = el("button", "", "取消");
    btnCancel.onclick = () => { phraseEditing = null; pageDict(); };
    const btnSave = el("button", "primary", phraseEditing.id === null ? "添加" : "保存");
    const doSave = async () => {
      const code = fCode.inp.value.trim();
      const text = fText.inp.value.trim();
      const weight = parseInt(fWeight.inp.value, 10) || 100;
      if (!code || !text) return setToast("编码和短语内容都要填写", true);
      const payload = { code, text, weight };
      if (phraseEditing.id !== null) payload.id = phraseEditing.id;
      const r = await ipc("phrase.save", payload);
      if (!r.ok) return setToast("保存失败：" + r.error, true);
      phraseListCache = (r.data && r.data.phrases) || [];
      phraseEditing = null;
      setToast("自定义短语已保存并即时生效", false);
      pageDict();
    };
    btnSave.onclick = doSave;
    fText.inp.onkeydown = (e) => { if (e.key === "Enter") { e.preventDefault(); doSave(); } };
    fCode.inp.onkeydown = (e) => { if (e.key === "Enter") { e.preventDefault(); fText.inp.focus(); } };
    foot.appendChild(btnCancel);
    foot.appendChild(btnSave);
    form.appendChild(foot);
    rows.appendChild(form);
    setTimeout(() => fCode.inp.focus(), 0);
  }

  const listWrap = el("div");
  rows.appendChild(listWrap);
  renderPhraseRows(listWrap);
}

function renderPhraseRows(wrap) {
  wrap.innerHTML = "";
  const q = phraseQuery.trim().toLowerCase();
  const list = (phraseListCache || []).filter((item) =>
    !q || item.code.toLowerCase().includes(q) || item.text.toLowerCase().includes(q)
  );
  if (!list.length) {
    wrap.appendChild(el("div", "empty",
      q ? "没有匹配的自定义短语" : "还没有自定义短语。点右上角「+ 新增短语」可添加邮箱、地址、常用模板等。"));
    return;
  }
  for (const item of list) {
    const r = el("div", "row");
    r.appendChild(el("span", "phrase-code", item.code));
    const txt = el("span", "phrase-text", item.text);
    txt.title = item.text;
    r.appendChild(txt);
    r.appendChild(el("span", "phrase-w", "权重 " + item.weight));
    const btnEdit = el("button", "row-del", "编辑");
    btnEdit.onclick = () => {
      phraseEditing = { id: item.id, code: item.code, text: item.text, weight: item.weight };
      pageDict();
    };
    const btnDel = el("button", "row-del", "删除");
    btnDel.onclick = async () => {
      if (!(await confirmDialog("删除短语", "确定删除「" + item.code + " → " + item.text + "」？", "删除"))) return;
      const r2 = await ipc("phrase.delete", { id: item.id });
      if (!r2.ok) return setToast("删除失败：" + r2.error, true);
      phraseListCache = (r2.data && r2.data.phrases) || [];
      setToast("已删除短语", false);
      pageDict();
    };
    r.appendChild(btnEdit);
    r.appendChild(btnDel);
    wrap.appendChild(r);
  }
}

/// 行内改名（窗口里没有 window.prompt，wry 没实现），回车提交、Esc 取消
function startRenameDict(rowEl, oldName) {
  const span = rowEl.querySelector(".name");
  if (!span || rowEl.querySelector(".rename-input")) return;
  const input = document.createElement("input");
  input.className = "rename-input";
  input.value = oldName;
  input.style.cssText = "font:inherit;padding:2px 6px;border:1px solid #c9ced6;border-radius:6px;width:200px";
  span.replaceWith(input);
  input.focus();
  input.select();

  let done = false;
  const restore = () => {
    if (input.parentNode) input.replaceWith(span);
  };
  const commit = async () => {
    if (done) return;
    done = true;
    const v = input.value.trim();
    if (!v || v === oldName) return restore();
    const r = await ipc("dict.rename", { from: oldName, to: v });
    if (!r.ok) {
      setToast("改名失败：" + r.error, true);
      return restore();
    }
    setToast("已改名为 " + v, false);
    load({ quiet: true });
  };
  input.onkeydown = (e) => {
    if (e.key === "Enter") { e.preventDefault(); commit(); }
    else if (e.key === "Escape") { e.preventDefault(); done = true; restore(); }
  };
  input.onblur = () => commit();
}

/// 选词库文件 → base64 上传。窗口和浏览器都走这条路，不再弹系统文件框。
function pickAndImportDict() {
  const input = document.createElement("input");
  input.type = "file";
  input.accept = ".scel,.qcel";
  // 必须挂进 DOM：WKWebView 里游离的 <input type=file> 能弹出面板，
  // 但选完文件后 change 事件不触发（浏览器里没这问题），表现就是「选完没反应」。
  input.style.cssText = "position:fixed;left:-9999px;top:0;width:1px;height:1px;opacity:0";
  document.body.appendChild(input);
  const cleanup = () => { try { input.remove(); } catch (e) {} };
  input.onchange = async () => {
    const f = input.files && input.files[0];
    if (!f) { cleanup(); return; }
    // 文件选择框的 accept 只是提示，用户仍可选「所有文件」：这里先挡一道，
    // 别把任意文件传上去再等后端报错（大文件还要白传一遍）。
    const lower = (f.name || "").toLowerCase();
    const dot = lower.lastIndexOf(".");
    const ext = dot >= 0 ? lower.slice(dot + 1) : "";
    if (ext !== "scel" && ext !== "qcel") {
      cleanup();
      setToast("导入失败：只支持 .scel / .qcel 词库", true);
      return;
    }
    // 搜狗细胞词库第 5–8 字节是 DCS 标记；先看 8 字节，格式不对直接拒绝。
    // .qcel 的容器格式不同，交给后端解析，不在这里判 DCS。
    if (ext === "scel") {
      const head = new Uint8Array(await f.slice(0, 8).arrayBuffer());
      const magic = head.length >= 8
        ? String.fromCharCode(head[4], head[5], head[6], head[7])
        : "";
      if (magic !== "DCS") {
        cleanup();
        setToast("导入失败：不是搜狗细胞词库（缺少 DCS 头）", true);
        return;
      }
    }
    showLoading("导入中…");
    try {
      const bytes = new Uint8Array(await f.arrayBuffer());
      let bin = "";
      const chunk = 0x8000;
      for (let i = 0; i < bytes.length; i += chunk) {
        bin += String.fromCharCode.apply(null, bytes.subarray(i, i + chunk));
      }
      const r = await ipc("dict.upload", { name: f.name, data: btoa(bin) });
      hideLoading();
      if (!r.ok) return setToast("导入失败：" + r.error, true);
      // 重复文件：后端会返回「xx（之前导入过，已跳过）」，不要再套「已导入：」
      if (String(r.data).indexOf("已跳过") >= 0) {
        setToast(String(r.data), false);
      } else {
        // 转换完成 ≠ 部署完成：部署在输入法进程后台跑，词库可用要等它结束
        setToast("已导入：" + r.data + "（输入法后台部署中，稍等几秒可用）", false);
      }
      load({ quiet: true });
    } catch (e) {
      hideLoading();
      setToast("导入失败：" + e, true);
    } finally {
      cleanup();
    }
  };
  input.addEventListener("cancel", cleanup);
  input.click();
}

function pageService() {
  head("服务 · 进程运维与数据部署");
  const rows = document.getElementById("rows");
  rows.innerHTML = "";
  rows.appendChild(row("核心引擎", "纯 Rust heng-engine（零 C++ 依赖）", {
    tag: "已启用",
  }));
  // 设置窗口的打开方式：默认自有窗口，窗口起不来时无论开关都会退回浏览器
  const browser = (S && S.openMode) === "browser";
  rows.appendChild(row("设置打开方式", browser
    ? "当前：浏览器标签页"
    : "当前：自有窗口（窗口打不开时自动用浏览器）", {
    tag: "点击切换",
    click: async () => {
      const mode = browser ? "window" : "browser";
      const r = await ipc("shell.setOpenMode", { mode });
      if (!r.ok) return setToast("切换失败：" + r.error, true);
      if (S) S.openMode = mode;
      setToast(mode === "browser" ? "下次打开设置会用浏览器" : "下次打开设置会用窗口", false);
      pageService();
    },
  }));
  actions([
    { text: "重新部署", onClick: () => svc("redeploy", "已请求重新部署") },
    { text: "备份用户词典", onClick: () => svc("backup", "已请求备份") },
    { text: "打开用户目录", onClick: () => ipc("service", { action: "open-user" }) },
    { text: "打开程序目录", onClick: () => svc("open-install", "已请求打开程序目录") },
    { text: "打开日志目录", onClick: () => svc("open-log", "已请求打开日志目录") },
    { text: "重启算法服务", onClick: () => svc("restart", "已请求重启算法服务") },
    { text: "退出算法服务", danger: true, onClick: () => svc("quit", "已请求退出算法服务") },
  ]);
}

async function svc(action, okMsg) {
  const r = await ipc("service", { action });
  setToast(r.ok ? okMsg : "失败：" + r.error, !r.ok);
}

// 与 core 的 sync_state_label 逐字一致：两端各写一份，文案改一处必须改两处
const SYNC_LABEL = {
  idle: "待同步", running: "同步中…", ok: "正常", error: "失败",
  deferred: "等待空闲", skipped: "已跳过", not_configured: "未配置",
  // 服务端把这台设备断开了（管理页「断开」）：令牌已清，重新登录即恢复绑定
  revoked: "已被服务端断开",
};

function timeAgo(unix) {
  if (!unix) return "—";
  const d = Math.max(0, Math.floor(Date.now() / 1000 - unix));
  if (d < 60) return "刚刚";
  if (d < 3600) return Math.floor(d / 60) + " 分钟前";
  if (d < 86400) return Math.floor(d / 3600) + " 小时前";
  return Math.floor(d / 86400) + " 天前";
}

function fmtBytes(n) {
  n = n || 0;
  if (n >= 1048576) return (n / 1048576).toFixed(1) + " MB";
  if (n >= 1024) return (n / 1024).toFixed(1) + " KB";
  return n + " B";
}

// 配置备份列表：每台设备一份，重装后从这里挑一台恢复
async function loadProfiles(box) {
  if (!box) return;
  box.innerHTML = "";
  const r = await ipc("profile.list");
  if (!r.ok) {
    box.appendChild(row("备份不可用", r.error));
    return;
  }
  const list = (r.data && r.data.profiles) || [];
  if (!list.length) {
    box.appendChild(row("还没有任何备份", "点上方「立即备份」创建第一份"));
    return;
  }
  const sync = (S.runtime && S.runtime.sync) || {};
  for (const p of list) {
    const isSelf = p.installation_id === sync.installation_id;
    const btn = el("button", "", "恢复");
    btn.onclick = async (e) => {
      e.stopPropagation();
      const name = p.display_name || p.installation_id;
      const yes = await confirmDialog(
        "恢复配置",
        "用「" + name + "」的备份覆盖本机的方案顺序、外观、快捷键、标点与选项？",
        "恢复"
      );
      if (!yes) return;
      const rr = await ipc("profile.restore", { id: p.installation_id });
      if (!rr.ok) { setToast("恢复失败：" + rr.error, true); return; }
      setToast("配置已恢复，正在重新部署…", false);
      load({ quiet: true });
    };
    const sub = [p.platform || "", timeAgo(p.updated_at), fmtBytes(p.size)]
      .filter(Boolean).join(" · ");
    box.appendChild(row(name + (isSelf ? "（本机）" : ""), sub, { extra: btn }));
  }
}
function pageProfile() {
  head("个人中心 · 账号与同步");
  const rows = document.getElementById("rows");
  rows.innerHTML = "";
  const s = (S.runtime && S.runtime.sync) || {};
  // 判据是「令牌还在不在」而不是「用户名还记不记得」：服务端断开设备后会
  // 清掉本地令牌，但 server/账号留着供重新登录回显 —— 那时应该显示未登录
  const logged = !!s.configured;

  // 账号卡
  const card = el("div", "pcard");
  card.appendChild(el("div", "avatar", logged ? s.account.slice(0, 1).toUpperCase() : "未"));
  const who = el("div", "who");
  who.appendChild(el("div", "who-name", logged ? s.account : "未登录"));
  who.appendChild(el("div", "who-sub", logged ? (s.server || "") : "登录后可同步词库、设置"));
  card.appendChild(who);
  const btn = el("button", logged ? "" : "primary", logged ? "退出登录" : "登录");
  btn.onclick = async () => {
    if (!logged) return openLogin();
    const yes = await confirmDialog("退出登录", "退出后自动同步会停用，本机词库与设置不受影响。", "退出");
    if (!yes) return;
    const r = await ipc("sync", { action: "logout" });
    setToast(r.ok ? "已退出登录" : "失败：" + r.error, !r.ok);
    if (r.ok) load({ quiet: true });
  };
  card.appendChild(btn);
  rows.appendChild(card);

  // 本机设备 ID（基于硬件稳定派生，未登录同样展示，支持一键复制核对）
  const deviceId = s.installation_id || S.deviceId || "";
  if (deviceId) {
    const wrap = el("div", "dev-id-wrap");
    wrap.appendChild(el("code", "dev-id-code", deviceId));
    const cp = el("button", "dev-id-copy", "复制");
    cp.onclick = () => copyText(deviceId, "已复制设备 ID");
    wrap.appendChild(cp);
    rows.appendChild(row("本机设备 ID", "", { extra: wrap }));
  }

  // 同步状态
  // 未知状态原样透出（与 core 一致）：写错值要看得见，而不是一律显示「未配置」
  rows.appendChild(row("同步状态", SYNC_LABEL[s.state] || s.state || "未配置", {}));
  rows.appendChild(row("自动同步", s.enabled ? "已启用" : "已停用", {
    pill: !!s.enabled,
    onPill: async () => {
      const r = await ipc("sync", { action: s.enabled ? "off" : "on" });
      setToast(r.ok ? (s.enabled ? "已停用自动同步" : "已启用自动同步") : "失败：" + r.error, !r.ok);
      if (r.ok) load({ quiet: true });
    },
  }));
  if (logged) rows.appendChild(row("上次同步", timeAgo(s.last_sync_at), {}));
  if (s.last_error) rows.appendChild(row("上次错误", s.last_error, {}));

  // 管理后台：先用同步令牌换一枚后台令牌（不绑设备），浏览器打开即已登录
  if (logged) rows.appendChild(row("管理后台", "浏览器打开 · 免口令（含云剪贴板）", {
    click: async () => {
      const r = await ipc("sync.openAdmin");
      setToast(r.ok ? "已在浏览器里打开管理后台" : "打开失败：" + r.error, !r.ok);
    },
  }));

  // 跨设备剪贴板同步（端到端加密 AES-256-GCM，口令仅存本机）
  const clipOn = !!s.clipboard_enabled;
  const clipHasPass = !!s.clipboard_has_passphrase;
  rows.appendChild(row(
    "跨设备剪贴板同步",
    clipOn
      ? (clipHasPass ? "已开启 · 端到端加密（手机/网页复制自动写入本机剪贴板）" : "已开启 · 请先在下方设置本地加密口令")
      : "端到端加密纯文本同步 · 24h 自动过期 · 最多 50 条",
    {
      pill: clipOn,
      onPill: async () => {
        if (!logged) return openLogin();
        if (!clipOn && !clipHasPass) {
          return setToast("请先在下方设置本地加密口令并点击保存", true);
        }
        const next = !clipOn;
        const r = await ipc("sync.clipboard", { enabled: next });
        if (!r.ok) return setToast("切换失败：" + r.error, true);
        if (S.runtime && S.runtime.sync) S.runtime.sync.clipboard_enabled = next;
        render();
        setToast(next ? "已开启跨设备剪贴板同步" : "已关闭跨设备剪贴板同步", false);
      },
    }
  ));
  {
    const wrap = el("div", "apikey");
    const inp = el("input");
    inp.type = "password";
    inp.placeholder = clipHasPass
      ? "已保存本地口令（输入新口令可更换）"
      : "与 Android / Web 一致的端到端加密口令";
    inp.spellcheck = false;
    const show = el("label", "apikey-show");
    const cb = el("input");
    cb.type = "checkbox";
    cb.onchange = () => { inp.type = cb.checked ? "text" : "password"; };
    show.appendChild(cb);
    show.appendChild(document.createTextNode("显示"));
    const save = el("button", "", "保存并开启");
    save.onclick = async () => {
      const pass = inp.value;
      if (!pass) return setToast("请输入剪贴板端到端加密口令", true);
      const r = await ipc("sync.clipboard", { enabled: true, passphrase: pass });
      if (!r.ok) return setToast("保存失败：" + r.error, true);
      inp.value = "";
      if (S.runtime && S.runtime.sync) {
        S.runtime.sync.clipboard_enabled = true;
        S.runtime.sync.clipboard_has_passphrase = true;
      }
      render();
      setToast("剪贴板加密口令已保存在本机并开启同步", false);
    };
    wrap.appendChild(inp);
    wrap.appendChild(show);
    wrap.appendChild(save);
    rows.appendChild(row("剪贴板加密口令", "", { extra: wrap }));
  }


  // 配置备份：每台设备一份；改设置后自动上传，重装后从这里挑一台恢复
  if (logged) {
    const listBox = el("div");
    const saveBtn = el("button", "", "立即备份");
    saveBtn.onclick = async (e) => {
      e.stopPropagation();
      saveBtn.disabled = true;
      const r = await ipc("profile.save");
      saveBtn.disabled = false;
      setToast(r.ok ? "已备份到账号" : "备份失败：" + r.error, !r.ok);
      if (r.ok) loadProfiles(listBox);
    };
    rows.appendChild(row("配置备份", "每台设备一份 · 改动后自动上传", { extra: saveBtn }));
    rows.appendChild(listBox);
    loadProfiles(listBox);
  }


  // 斗图搜索 API Key：单独存 .heng/memecub.key，不进配置文件
  {
    const wrap = el("div", "apikey");
    const inp = el("input");
    inp.type = "password";
    inp.placeholder = "mb_...";
    inp.spellcheck = false;
    const show = el("label", "apikey-show");
    const cb = el("input");
    cb.type = "checkbox";
    cb.onchange = () => { inp.type = cb.checked ? "text" : "password"; };
    show.appendChild(cb);
    show.appendChild(document.createTextNode("显示"));
    const save = el("button", "", "保存");
    save.onclick = async () => {
      const r = await ipc("meme.key.set", { key: inp.value.trim() });
      setToast(r.ok ? "API Key 已保存" : "保存失败：" + r.error, !r.ok);
    };
    wrap.appendChild(inp);
    wrap.appendChild(show);
    wrap.appendChild(save);
    rows.appendChild(row("图片表情接口API Key", "", { extra: wrap }));
    ipc("meme.key.get").then((r) => {
      if (r.ok) inp.value = r.data.key || "";
    });
  }

  // 快捷入口
  const packCount = (S.packs || []).length;
  rows.appendChild(row("我的词库", packCount + " 个词库 · " + ((S.phrase && S.phrase.entries) || 0) + " 条短语", {
    click: () => { pageId = "dict"; renderNav(); render(); },
  }));
  rows.appendChild(row("外观与配色", "候选窗配色、字号、取色", {
    click: () => { pageId = "look"; renderNav(); render(); },
  }));

  actions([
    { text: "立即同步", onClick: async () => {
        if (!logged) return openLogin();
        const r = await ipc("sync", { action: "now" });
        setToast(r.ok ? "已触发同步" : "失败：" + r.error, !r.ok);
      } },
  ]);
}

// ---------- 登录弹窗 ----------

function loginMsg(text) {
  document.getElementById("lg-msg").textContent = text || "";
}

function openLogin() {
  const s = (S.runtime && S.runtime.sync) || {};
  document.getElementById("lg-server").value = s.server || "http://127.0.0.1:8080";
  document.getElementById("lg-user").value = s.account || "";
  document.getElementById("lg-pass").value = "";
  loginMsg("");
  document.getElementById("login").classList.add("show");
  setTimeout(() => document.getElementById("lg-user").focus(), 30);
}

function closeLogin() {
  document.getElementById("login").classList.remove("show");
}

async function submitLogin() {
  const val = (id) => document.getElementById(id).value;
  const server = val("lg-server").trim();
  const username = val("lg-user").trim();
  const password = val("lg-pass");
  if (!server || !username || !password) {
    loginMsg("服务器、账号、密码都要填");
    return;
  }
  const btn = document.getElementById("lg-ok");
  btn.disabled = true;
  loginMsg("登录中…");
  const r = await ipc("sync.login", { server, username, password });
  if (!r.ok) {
    btn.disabled = false;
    loginMsg("登录失败：" + r.error);
    return;
  }
  // 由输入法进程真正发请求，结果落在 .heng/sync_login_result，轮询取回
  for (let i = 0; i < 60; i++) {
    await new Promise((res) => setTimeout(res, 300));
    const st = await ipc("state.poll");
    if (!st.ok) continue;
    S.runtime = st.data.runtime;
    const lg = st.data.login;
    if (!lg) continue;
    await ipc("sync.loginAck");
    btn.disabled = false;
    if (lg.ok) {
      closeLogin();
      setToast("登录成功，已启用自动同步", false);
      load({ quiet: true });
    } else {
      loginMsg("登录失败：" + (lg.error || "未知错误"));
    }
    return;
  }
  btn.disabled = false;
  loginMsg("登录超时，检查服务器地址后重试");
}

document.getElementById("lg-cancel").onclick = closeLogin;
document.getElementById("lg-ok").onclick = submitLogin;
document.getElementById("login").onclick = (e) => {
  if (e.target.id === "login") closeLogin();
};
for (const id of ["lg-server", "lg-user", "lg-pass"]) {
  document.getElementById(id).addEventListener("keydown", (e) => {
    if (e.key === "Enter") submitLogin();
    if (e.key === "Escape") closeLogin();
  });
}

function pageAbout() {
  head("关于");
  const rows = document.getElementById("rows");
  rows.innerHTML = "";
  const s = (S.runtime && S.runtime.sync) || {};
  const deviceId = s.installation_id || S.deviceId || "";
  const lines = [
    "衡输入法 · HengIME",
    "设置助手版本：" + S.version,
    "用户目录：" + S.user,
  ];
  if (deviceId) lines.push("本机设备 ID：" + deviceId);
  const kv = el("div", "kv");
  for (const line of lines) kv.appendChild(el("div", "", line));
  rows.appendChild(kv);
  actions([]);
}

// ---------- 个人信息补全（内嵌设置页） ----------

const PI_KINDS = [
  { id: "phone",  title: "手机号", hint: "11 位手机号码" },
  { id: "email",  title: "邮箱",   hint: "name@example.com" },
  { id: "qq",     title: "QQ 号",  hint: "QQ 号码" },
  { id: "custom", title: "自定义", hint: "以字母或数字开头的内容" },
];

let piState = null;
let piFilter = "all"; // "all" | "phone" | "email" | "qq" | "custom"
let piShowOptions = false;
let piForm = null; // null | { mode: "single"|"batch", editing, id, auto, kind, value, note, allowSuffix, lines, err }
let piPreviewQuery = "";
let piPreviewItems = [];

function piDetectKind(val) {
  const v = (val || "").trim();
  if (v.includes("@")) return "email";
  if (/^\d+$/.test(v)) {
    if (v.length === 11 && v.startsWith("1")) return "phone";
    if (v.length >= 5 && v.length <= 12) return "qq";
  }
  return "custom";
}

function piKindTitle(id) {
  const found = PI_KINDS.find((k) => k.id === id);
  return found ? found.title : "自定义";
}

function piKindHint(id) {
  const found = PI_KINDS.find((k) => k.id === id);
  return found ? found.hint : "以字母或数字开头的内容";
}

async function piLoad() {
  const r = await ipc("personal.load");
  if (r.ok && r.data) {
    piState = r.data;
    if (pageId === "personal") renderPersonal();
  } else {
    piState = { entries: [], options: { enabled: true, prefix: true, suffix: true, ignoreCase: true, mask: false, minimum: 3, tailLength: 4 }, available: false, error: r.error || "读取失败" };
    if (pageId === "personal") renderPersonal();
  }
}

async function piUpdateOptions(patch, msg) {
  const r = await ipc("personal.options", patch);
  if (!r.ok) return setToast(r.error || "保存失败", true);
  piState = r.data;
  renderPersonal();
  if (piPreviewQuery) piRunPreview(piPreviewQuery);
  if (msg) setToast(msg, false);
}

async function piRunPreview(query) {
  piPreviewQuery = query;
  const listEl = document.getElementById("pi-preview-list");
  if (!query) {
    piPreviewItems = [];
    if (listEl) listEl.innerHTML = "";
    return;
  }
  const r = await ipc("personal.preview", { query });
  if (query !== piPreviewQuery) return;
  piPreviewItems = (r.ok && r.data && r.data.items) || [];
  piFillPreviewList();
}

function piFillPreviewList() {
  const listEl = document.getElementById("pi-preview-list");
  if (!listEl) return;
  listEl.innerHTML = "";
  if (!piPreviewQuery) return;
  if (!piPreviewItems.length) {
    listEl.appendChild(el("div", "empty", "没有匹配的信息"));
    return;
  }
  for (const item of piPreviewItems) {
    const line = el("div", "pi-preview-item");
    line.appendChild(el("span", "tag", item.suffix ? "尾号" : "前缀"));
    line.appendChild(el("span", "pi-val", item.display));
    if (item.note) line.appendChild(el("span", "pi-note", item.note));
    listEl.appendChild(line);
  }
}

function pagePersonal() {
  if (!piState) {
    head("个人信息补全 · 正在读取…");
    document.getElementById("rows").innerHTML = "";
    actions([]);
    piLoad();
    return;
  }
  renderPersonal();
}

function renderPersonal() {
  const opts = (piState && piState.options) || {
    enabled: true, prefix: true, suffix: true, ignoreCase: true, mask: false, minimum: 3, tailLength: 4,
  };
  const entries = (piState && piState.entries) || [];

  let desc = "";
  if (!opts.enabled) {
    desc = "补全已关闭，已保存的信息仍可管理";
  } else {
    const parts = [];
    if (opts.prefix) parts.push("至少 " + opts.minimum + " 位前缀");
    if (opts.suffix) parts.push(opts.tailLength + " 位数字尾号");
    desc = parts.length
      ? "输入" + parts.join("或") + "，按空格或 Tab 补全"
      : "请在「匹配与隐私」中开启前缀或尾号匹配";
  }
  head("个人信息补全 · " + desc);

  const rows = document.getElementById("rows");
  rows.innerHTML = "";
  actions([]);

  // 错误条
  if (piState && piState.error) {
    const bar = el("div", "pi-err-bar");
    bar.appendChild(el("span", "", piState.error));
    const retry = el("button", "", "重新读取");
    retry.onclick = async () => {
      const r = await ipc("personal.reload");
      if (r.ok && r.data) { piState = r.data; renderPersonal(); }
      else setToast(r.error || "读取失败", true);
    };
    bar.appendChild(retry);
    rows.appendChild(bar);
  }

  // 总开关
  rows.appendChild(row("启用个人信息补全", opts.enabled ? "跨设备同步（沿用词库同步周期，设剪贴板口令后自动端到端加密）" : "当前已暂停触发补全", {
    pill: !!opts.enabled,
    onPill: () => piUpdateOptions({ enabled: !opts.enabled }, opts.enabled ? "已关闭个人信息补全" : "已启用个人信息补全"),
  }));

  // 折叠区：匹配与隐私
  const optPanel = el("div", "pi-panel");
  const optHead = el("div", "pi-opt-head");
  optHead.appendChild(el("span", "", "匹配与隐私设置"));
  optHead.appendChild(el("span", "", piShowOptions ? "收起 ▴" : "展开 ▾"));
  optHead.onclick = () => { piShowOptions = !piShowOptions; renderPersonal(); };
  optPanel.appendChild(optHead);

  if (piShowOptions) {
    const body = el("div", "pi-opt-body");

    const mkStepper = (val, min, max, disabled, onSet) => {
      const wrap = el("div", "pi-stepper");
      const minus = el("button", "", "−");
      minus.disabled = disabled || val <= min;
      minus.onclick = () => onSet(val - 1);
      const plus = el("button", "", "+");
      plus.disabled = disabled || val >= max;
      plus.onclick = () => onSet(val + 1);
      wrap.appendChild(minus);
      wrap.appendChild(el("span", "pi-num", val + " 位"));
      wrap.appendChild(plus);
      return wrap;
    };

    const r1 = el("div", "pi-opt-row");
    const r1l = el("div", "pi-opt-left");
    const pPrefix = el("div", "pill" + (opts.prefix ? " on" : ""), opts.prefix ? "已开启" : "已关闭");
    pPrefix.onclick = () => piUpdateOptions({ prefix: !opts.prefix });
    r1l.appendChild(el("span", "", "前缀匹配"));
    r1l.appendChild(pPrefix);
    r1.appendChild(r1l);
    r1.appendChild(mkStepper(opts.minimum, 2, 8, !opts.prefix, (v) => piUpdateOptions({ minimum: v })));
    body.appendChild(r1);

    const r2 = el("div", "pi-opt-row");
    const r2l = el("div", "pi-opt-left");
    const pSuffix = el("div", "pill" + (opts.suffix ? " on" : ""), opts.suffix ? "已开启" : "已关闭");
    pSuffix.onclick = () => piUpdateOptions({ suffix: !opts.suffix });
    r2l.appendChild(el("span", "", "数字尾号匹配"));
    r2l.appendChild(pSuffix);
    r2.appendChild(r2l);
    r2.appendChild(mkStepper(opts.tailLength, 2, 8, !opts.suffix, (v) => piUpdateOptions({ tailLength: v })));
    body.appendChild(r2);

    const r3 = el("div", "pi-opt-row");
    r3.appendChild(el("span", "", "匹配时忽略英文大小写"));
    const pCase = el("div", "pill" + (opts.ignoreCase ? " on" : ""), opts.ignoreCase ? "已开启" : "已关闭");
    pCase.onclick = () => piUpdateOptions({ ignoreCase: !opts.ignoreCase });
    r3.appendChild(pCase);
    body.appendChild(r3);

    const r4 = el("div", "pi-opt-row");
    r4.appendChild(el("span", "", "隐藏候选和列表中的部分字符"));
    const pMask = el("div", "pill" + (opts.mask ? " on" : ""), opts.mask ? "已开启" : "已关闭");
    pMask.onclick = () => piUpdateOptions({ mask: !opts.mask });
    r4.appendChild(pMask);
    body.appendChild(r4);

    optPanel.appendChild(body);
  }
  rows.appendChild(optPanel);

  // 分类筛选 + 添加/批量添加工具条
  const toolbar = el("div", "pi-toolbar");
  const tabs = el("div", "seg-tabs");
  const tabDefs = [{ id: "all", title: "全部 " + entries.length }, ...PI_KINDS];
  for (const t of tabDefs) {
    const tab = el("div", "seg-tab" + (piFilter === t.id ? " active" : ""), t.title);
    tab.onclick = () => { piFilter = t.id; renderPersonal(); };
    tabs.appendChild(tab);
  }
  toolbar.appendChild(tabs);

  const btns = el("div", "pi-btns");
  const btnBatch = el("button", "", "批量添加");
  btnBatch.onclick = () => {
    piForm = { mode: "batch", lines: "", err: "" };
    renderPersonal();
  };
  const btnAdd = el("button", "primary", "+ 添加信息");
  btnAdd.onclick = () => {
    const isAll = piFilter === "all";
    piForm = {
      mode: "single",
      editing: false,
      id: null,
      auto: isAll,
      kind: isAll ? "phone" : piFilter,
      value: "",
      note: "",
      allowSuffix: false,
      err: "",
    };
    renderPersonal();
  };
  btns.appendChild(btnBatch);
  btns.appendChild(btnAdd);
  toolbar.appendChild(btns);
  rows.appendChild(toolbar);

  // 内联添加/编辑表单
  if (piForm) {
    rows.appendChild(buildPersonalForm());
  }

  // 条目列表
  const visible = entries.filter((e) => piFilter === "all" || e.kind === piFilter);
  if (!visible.length) {
    const emptyMsg = piFilter === "all"
      ? "还没有保存个人信息，直接填写号码或邮箱即可，无需设置快捷编码"
      : "还没有保存" + piKindTitle(piFilter);
    rows.appendChild(el("div", "empty", emptyMsg));
  } else {
    for (const item of visible) {
      const r = el("div", "row");
      r.appendChild(el("span", "tag", item.kindTitle || piKindTitle(item.kind)));
      const valSpan = el("span", "pi-val", item.display || item.value);
      valSpan.style.marginLeft = "10px";
      r.appendChild(valSpan);
      if (item.note) r.appendChild(el("span", "pi-note", item.note));
      r.appendChild(el("div", "spacer"));
      const editBtn = el("button", "row-del", "编辑");
      editBtn.onclick = () => {
        piForm = {
          mode: "single",
          editing: true,
          id: item.id,
          auto: false,
          kind: item.kind,
          value: item.value,
          note: item.note || "",
          allowSuffix: !!item.allowSuffix,
          err: "",
        };
        renderPersonal();
      };
      const delBtn = el("button", "row-del", "删除");
      delBtn.onclick = async () => {
        if (!(await confirmDialog("删除这条信息？", "同时清除这条信息的使用记录。", "删除"))) return;
        const res = await ipc("personal.delete", { id: item.id });
        if (!res.ok) return setToast(res.error || "删除失败", true);
        piState = res.data;
        if (piForm && piForm.id === item.id) piForm = null;
        renderPersonal();
        if (piPreviewQuery) piRunPreview(piPreviewQuery);
        setToast("已删除", false);
      };
      r.appendChild(editBtn);
      r.appendChild(delBtn);
      rows.appendChild(r);
    }
  }

  // 试一试实时预览
  const prevBox = el("div", "pi-preview");
  const prevBar = el("div", "pi-preview-bar");
  prevBar.appendChild(el("span", "", "试一试"));
  const prevInput = document.createElement("input");
  prevInput.placeholder = "输入前缀或尾号预览匹配结果";
  prevInput.spellcheck = false;
  prevInput.value = piPreviewQuery;
  prevInput.oninput = () => piRunPreview(prevInput.value);
  prevBar.appendChild(prevInput);
  prevBox.appendChild(prevBar);
  const prevList = el("div", "pi-preview-list");
  prevList.id = "pi-preview-list";
  prevBox.appendChild(prevList);
  rows.appendChild(prevBox);
  piFillPreviewList();

  rows.appendChild(el("div", "hint", "信息保存在 <user_dir>/.heng/personal.json（0600 权限，不写入拼音词库），沿用词库同步定时任务跨设备同步；已设云剪贴板口令时自动端到端加密，并可在服务端控制台查看和配置。"));
}

function buildPersonalForm() {
  const f = piForm;
  const box = el("div", "pi-form");
  const headRow = el("div", "pi-form-title");
  headRow.appendChild(el("span", "", f.mode === "batch" ? "批量添加信息" : (f.editing ? "编辑信息" : "添加信息")));
  box.appendChild(headRow);

  if (f.mode === "batch") {
    const fld = el("div", "pi-field");
    fld.appendChild(el("label", "", "每行一条，自动识别类型；可在内容后用 Tab 分隔备注"));
    const ta = document.createElement("textarea");
    ta.placeholder = "13800138000\t工作号\nname@example.com\t个人邮箱";
    ta.spellcheck = false;
    ta.value = f.lines || "";
    ta.oninput = () => { f.lines = ta.value; };
    fld.appendChild(ta);
    box.appendChild(fld);
  } else {
    // 类型切换
    const seg = el("div", "seg-tabs");
    if (!f.editing) {
      const autoTab = el("div", "seg-tab" + (f.auto ? " active" : ""), "自动识别");
      autoTab.onclick = () => { f.auto = true; renderPersonal(); };
      seg.appendChild(autoTab);
    }
    for (const k of PI_KINDS) {
      const t = el("div", "seg-tab" + (!f.auto && f.kind === k.id ? " active" : ""), k.title);
      t.onclick = () => { f.auto = false; f.kind = k.id; renderPersonal(); };
      seg.appendChild(t);
    }
    box.appendChild(seg);

    const curKind = () => (f.auto ? piDetectKind(f.value) : f.kind);

    const fVal = el("div", "pi-field");
    fVal.appendChild(el("label", "", "内容"));
    const inpVal = document.createElement("input");
    inpVal.spellcheck = false;
    inpVal.placeholder = f.auto ? "输入手机号、邮箱、QQ 号或自定义内容" : piKindHint(f.kind);
    inpVal.value = f.value || "";
    const detectEl = el("div", "pi-detect", "");
    const suffixWrap = el("label", "pi-check");
    const suffixCb = document.createElement("input");
    suffixCb.type = "checkbox";
    suffixCb.checked = !!f.allowSuffix;
    suffixCb.onchange = () => { f.allowSuffix = suffixCb.checked; };
    suffixWrap.appendChild(suffixCb);
    suffixWrap.appendChild(document.createTextNode("允许通过末尾数字匹配"));

    const refreshHints = () => {
      const k = curKind();
      detectEl.textContent = (f.auto && f.value.trim()) ? ("将保存为：" + piKindTitle(k)) : "";
      suffixWrap.style.display = k === "custom" ? "inline-flex" : "none";
    };
    inpVal.oninput = () => { f.value = inpVal.value; refreshHints(); };
    fVal.appendChild(inpVal);
    fVal.appendChild(detectEl);
    box.appendChild(fVal);

    const fNote = el("div", "pi-field");
    fNote.appendChild(el("label", "", "备注（选填）"));
    const inpNote = document.createElement("input");
    inpNote.placeholder = "例如：工作号、常用邮箱";
    inpNote.value = f.note || "";
    inpNote.oninput = () => { f.note = inpNote.value; };
    fNote.appendChild(inpNote);
    box.appendChild(fNote);

    box.appendChild(suffixWrap);
    refreshHints();
  }

  if (f.err) box.appendChild(el("div", "pi-err", f.err));

  const foot = el("div", "phrase-form-foot");
  const cancel = el("button", "", "取消");
  cancel.onclick = () => { piForm = null; renderPersonal(); };
  const save = el("button", "primary", "保存");
  save.onclick = async () => {
    f.err = "";
    if (f.mode === "batch") {
      if (!(f.lines || "").trim()) { f.err = "请至少填写一条信息"; renderPersonal(); return; }
      const r = await ipc("personal.batch", { lines: f.lines });
      if (!r.ok) { f.err = r.error || "保存失败"; renderPersonal(); return; }
      piState = r.data.state || piState;
      piForm = null;
      renderPersonal();
      if (piPreviewQuery) piRunPreview(piPreviewQuery);
      setToast("已添加 " + (r.data.added || 0) + " 条信息", false);
    } else {
      if (!(f.value || "").trim()) { f.err = "请填写内容"; renderPersonal(); return; }
      const payload = {
        id: f.id || null,
        auto: !!f.auto,
        kind: f.auto ? piDetectKind(f.value) : f.kind,
        value: f.value,
        note: f.note || "",
        allowSuffix: !!f.allowSuffix,
      };
      const r = await ipc("personal.save", payload);
      if (!r.ok) { f.err = r.error || "保存失败"; renderPersonal(); return; }
      piState = r.data;
      piForm = null;
      renderPersonal();
      if (piPreviewQuery) piRunPreview(piPreviewQuery);
      setToast(f.editing ? "已更新信息" : "已添加信息", false);
    }
  };
  foot.appendChild(cancel);
  foot.appendChild(save);
  box.appendChild(foot);
  return box;
}

// ---------- 渲染入口 ----------

function head(text) {
  document.getElementById("head").textContent = text;
}

function render() {
  if (!S) return;
  const fn = { profile: pageProfile, schemas: pageSchemas, look: pageLook, cand: pageCand,
               personal: pagePersonal, keys: pageKeys, punct: pagePunct, dict: pageDict,
               service: pageService, about: pageAbout }[pageId];
  (fn || pageDict)();
}

async function load(opts) {
  if (!opts || !opts.quiet) showLoading("加载中…");
  try {
    const r = await ipc("state.load");
    if (!r.ok) { setToast("读取失败：" + r.error, true); return; }
    S = r.data;
    lastRuntime = JSON.stringify(S.runtime || null);
    renderNav();
    render();
  } finally {
    hideLoading();
  }
}

window.__reload = () => load({ quiet: true });

// 运行时状态轮询：快捷键在输入框里切的选项（半角标点/全半角/简繁）以及同步进度。
// 输入法进程每秒写回 .heng/state.json，这里变了才重绘（只在标点/个人中心两页）。
let pollTimer = 0;

async function pollStep() {
  if (!S) return;
  if (document.getElementById("login").classList.contains("show")) return;
  if (document.getElementById("loading").classList.contains("show")) return;
  const r = await ipc("state.poll");
  if (!r.ok) return;
  // 登录态巡检：问一句「我还能不能注册设备」，令牌被作废或设备被管理端
  // 断开时输入法进程会清令牌、把 state 写成 revoked，下一秒轮询就变成未登录。
  // 节流在 Rust 侧（15 秒），这里每次都问，代价只是一次本地 IPC。
  const sy = (r.data.runtime && r.data.runtime.sync) || {};
  if (sy.configured) ipc("sync.check");
  const rt = JSON.stringify(r.data.runtime || null);
  if (rt === lastRuntime) return;
  lastRuntime = rt;
  S.runtime = r.data.runtime;
  // 只在「看选项的页」重绘，避免打字时把正在拖滑块的外观页重置掉
  if (pageId === "punct" || pageId === "cand" || pageId === "profile") render();
}

// 定时任务只跟页面同生命周期：关窗保活期间继续跑（重建比空转更麻烦），
// 进程退出时随页面一起销毁。
function startPolling() {
  if (pollTimer) return;
  pollTimer = setInterval(pollStep, 1000);
}

// 供外壳指定初始页（--page）
window.__setPage = (id) => {
  if (!PAGES.some((p) => p.id === id)) return;
  pageId = id;
  renderNav();
  render();
};

renderNav();
load();
startPolling();
// ---------- 自绘取色器 ----------

const PK = { index: 0, h: 210, s: 0, v: 100, transparent: false, key: "" };

function hsv2rgb(h, s, v) {
  s /= 100; v /= 100;
  const c = v * s;
  const x = c * (1 - Math.abs(((h / 60) % 2) - 1));
  const m = v - c;
  let r = 0, g = 0, b = 0;
  if (h < 60) [r, g, b] = [c, x, 0];
  else if (h < 120) [r, g, b] = [x, c, 0];
  else if (h < 180) [r, g, b] = [0, c, x];
  else if (h < 240) [r, g, b] = [0, x, c];
  else if (h < 300) [r, g, b] = [x, 0, c];
  else [r, g, b] = [c, 0, x];
  return [Math.round((r + m) * 255), Math.round((g + m) * 255), Math.round((b + m) * 255)];
}

function rgb2hsv(r, g, b) {
  r /= 255; g /= 255; b /= 255;
  const max = Math.max(r, g, b), min = Math.min(r, g, b);
  const d = max - min;
  let h = 0;
  if (d !== 0) {
    if (max === r) h = 60 * (((g - b) / d) % 6);
    else if (max === g) h = 60 * ((b - r) / d + 2);
    else h = 60 * ((r - g) / d + 4);
  }
  if (h < 0) h += 360;
  return [h, max === 0 ? 0 : (d / max) * 100, max * 100];
}

function toHex(r, g, b) {
  return "#" + [r, g, b].map((n) => n.toString(16).padStart(2, "0")).join("").toUpperCase();
}

function parseHex(hex) {
  const m = /^#?([0-9a-f]{6})$/i.exec(hex.trim());
  if (!m) return null;
  const n = parseInt(m[1], 16);
  return [(n >> 16) & 255, (n >> 8) & 255, n & 255];
}

// 预选色：两排，必含黑白红
const PRESETS = [
  "#FFFFFF", "#000000", "#E5484D", "#F59E0B",
  "#FACC15", "#22C55E", "#06B6D4", "#2164F1",
  "#8B5CF6", "#EC4899", "#4A5058", "#9AA0A8",
  "#E5E7EB", "#F5F0E6", "#1E3A8A", "#065F46",
];

function pkBuildPresets() {
  const box = document.getElementById("pk-presets");
  box.innerHTML = "";
  for (const hex of PRESETS) {
    const d = document.createElement("div");
    d.className = "preset";
    d.style.background = hex;
    d.dataset.hex = hex;
    d.onclick = () => {
      const rgb = parseHex(hex);
      if (!rgb) return;
      const [h, s, v] = rgb2hsv(rgb[0], rgb[1], rgb[2]);
      PK.h = h; PK.s = s; PK.v = v;
      PK.transparent = false;
      document.getElementById("pk-nofill").checked = false;
      pkRefresh();
    };
    box.appendChild(d);
  }
}

function pkMarkPreset() {
  const cur = document.getElementById("pk-hex").value.toUpperCase();
  for (const d of document.querySelectorAll("#pk-presets .preset")) {
    d.classList.toggle("sel", d.dataset.hex === cur && !PK.transparent);
  }
}

function pkRefresh() {
  const [r, g, b] = hsv2rgb(PK.h, PK.s, PK.v);
  const hex = toHex(r, g, b);
  const sv = document.getElementById("pk-sv");
  sv.style.background = "hsl(" + PK.h + ", 100%, 50%)";
  document.getElementById("pk-cursor").style.left = PK.s + "%";
  document.getElementById("pk-cursor").style.top = (100 - PK.v) + "%";
  document.getElementById("pk-hue-cursor").style.left = (PK.h / 360 * 100) + "%";
  document.getElementById("pk-hex-label").textContent = PK.transparent ? "不填充" : hex;
  document.getElementById("pk-hex").value = hex;
  pkMarkPreset();
}

function openPicker(i) {
  const a = S.appearance;
  PK.index = i;
  // 键名由后端给（core 的 COLOR_KEYS），前端不再自己写一份
  PK.key = (a.keys || ["container_back", "hilite_back", "hilite_text", "cand_text"])[i];
  const cur = a.colors[i];
  PK.transparent = cur === "transparent";
  let rgb = parseHex(cur || "#ffffff") || [255, 255, 255];
  const [h, s, v] = rgb2hsv(rgb[0], rgb[1], rgb[2]);
  PK.h = h; PK.s = s; PK.v = v;
  // 首次打开且无自定义值时，给个中性起点
  if (!cur || !parseHex(cur)) { PK.h = 216; PK.s = 70; PK.v = 95; }

  document.getElementById("pk-title").textContent = (a.labels[i] || PK.key);
  const wrap = document.getElementById("pk-nofill-wrap");
  const box = document.getElementById("pk-nofill");
  // 四项都允许「不填充」（与 core 的 COLOR_ALLOW_TRANSPARENT 一致）
  const allow = true;
  wrap.classList.toggle("hidden", !allow);
  box.checked = PK.transparent;
  document.getElementById("picker").classList.add("show");
  pkRefresh();
}

function closePicker() {
  document.getElementById("picker").classList.remove("show");
}

function bindDrag(el, onMove) {
  let dragging = false;
  const apply = (e) => {
    const r = el.getBoundingClientRect();
    const x = Math.min(Math.max(e.clientX - r.left, 0), r.width);
    const y = Math.min(Math.max(e.clientY - r.top, 0), r.height);
    onMove(x / r.width, y / r.height);
  };
  el.addEventListener("pointerdown", (e) => {
    dragging = true;
    el.setPointerCapture(e.pointerId);
    apply(e);
  });
  el.addEventListener("pointermove", (e) => { if (dragging) apply(e); });
  el.addEventListener("pointerup", (e) => {
    dragging = false;
    try { el.releasePointerCapture(e.pointerId); } catch (_) {}
  });
}

pkBuildPresets();

bindDrag(document.getElementById("pk-sv"), (fx, fy) => {
  PK.s = fx * 100;
  PK.v = (1 - fy) * 100;
  PK.transparent = false;
  document.getElementById("pk-nofill").checked = false;
  pkRefresh();
});

bindDrag(document.getElementById("pk-hue"), (fx) => {
  PK.h = fx * 360;
  pkRefresh();
});

document.getElementById("pk-hex").oninput = (e) => {
  const rgb = parseHex(e.target.value);
  if (!rgb) return;
  const [h, s, v] = rgb2hsv(rgb[0], rgb[1], rgb[2]);
  PK.h = h; PK.s = s; PK.v = v;
  PK.transparent = false;
  document.getElementById("pk-nofill").checked = false;
  pkRefresh();
};

document.getElementById("pk-nofill").onchange = (e) => {
  PK.transparent = e.target.checked;
  pkRefresh();
};

document.getElementById("pk-cancel").onclick = closePicker;
document.getElementById("pk-ok").onclick = async () => {
  const value = PK.transparent ? "transparent" : document.getElementById("pk-hex").value;
  if (!PK.transparent && !parseHex(value)) return setToast("颜色格式不对", true);
  closePicker();
  showLoading("正在保存…");
  const r = await ipc("appearance.color", { key: PK.key, hex: value });
  hideLoading();
  if (!r.ok) return setToast("保存失败：" + r.error, true);
  setToast("颜色已保存", false);
  load({ quiet: true });
};
