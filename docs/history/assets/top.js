// 全体像のページ（pages/top.html）専用。assets/stats.js（window.HISTORY_STATS）から数値と推移のグラフを描く。
// 数値は HTML に書かず、data-stat="キー"（ドット区切り。例 now.lines・tags.releases.count）の要素にここで入れる。
// 推移のグラフと行数の内訳は assets/config.js（window.HISTORY_CONFIG の trend・lines）に従う。
// 色は style.css の CSS 変数だけを使う（ライト・ダークで切り替わる）。
(function () {
  var S = window.HISTORY_STATS;
  var CFG = window.HISTORY_CONFIG || {};
  var NS = "http://www.w3.org/2000/svg";

  function fmt(v) { return typeof v === "number" ? v.toLocaleString("ja-JP") : String(v); }
  function get(path) {
    return path.split(".").reduce(function (o, k) { return o == null ? o : o[k]; }, S);
  }
  function svg(tag, attrs, parent, text) {
    var e = document.createElementNS(NS, tag);
    for (var k in attrs) if (attrs[k] != null) e.setAttribute(k, attrs[k]);
    if (text != null) e.textContent = text;
    if (parent) parent.appendChild(e);
    return e;
  }
  function md(date) { var p = date.split("-"); return +p[1] + "/" + +p[2]; }

  if (!S) {
    var empty = document.querySelectorAll("[data-stat-empty]");
    for (var e = 0; e < empty.length; e++) empty[e].hidden = false;
    return;
  }

  // ---- 文の中の数値 ----
  var els = document.querySelectorAll("[data-stat]");
  for (var i = 0; i < els.length; i++) {
    var v = get(els[i].dataset.stat);
    if (v != null) els[i].textContent = fmt(v);
  }

  // ---- 系列の名前（推移の表とポインタの表示に使う） ----
  var NAMES = { commits: "コミット", cumCommits: "累計", lines: "行数", files: "ファイル", backlogDone: "Backlog の完了", bugsFixed: "修正したバグ" };
  (CFG.lines || []).concat(CFG.counts || []).forEach(function (x) { NAMES[x.key] = x.name; });
  var panels = CFG.trend || [{ title: "日ごとのコミット", kind: "bar", keys: ["commits"] }, { title: "累計コミット", kind: "line", keys: ["cumCommits"] }];
  var cols = ["commits"];
  panels.forEach(function (p) { p.keys.forEach(function (k) { if (cols.indexOf(k) < 0) cols.push(k); }); });

  // ---- 日ごとの系列（コミットのない日も 1 日として埋める。累計の値は前の日のまま） ----
  function addDay(d, n) {
    var t = new Date(d + "T00:00:00Z");
    t.setUTCDate(t.getUTCDate() + n);
    return t.toISOString().slice(0, 10);
  }
  var byDate = {};
  (S.series || []).forEach(function (r) { byDate[r.date] = r; });
  var days = [];
  var prev = {};
  for (var d = S.firstDay; d && d <= S.lastDay; d = addDay(d, 1)) {
    var r = byDate[d];
    if (r) prev = r;
    var row = { date: d, has: !!r };
    cols.forEach(function (k) { row[k] = k === "commits" || k === "bugsFixed" ? (r ? r[k] || 0 : 0) : (prev[k] || 0); });
    days.push(row);
    if (days.length > 800) break;
  }

  // ---- 推移：系列ごとの小さなグラフ（縦の目盛りは別々。横は共有） ----
  var trend = document.getElementById("trend");
  if (trend && days.length) {
    var W = 760, L = 60, R = 660, PH = 62, TOP = 30, GAP = 46;
    var n = days.length;
    var step = (R - L) / n;
    var cx = function (i) { return L + step * (i + .5); };
    var H = TOP + panels.length * (PH + GAP) - GAP + 24;
    trend.setAttribute("viewBox", "0 0 " + W + " " + H);
    var yOf = [];

    function nice(m) {
      if (m <= 0) return 1;
      var p = Math.pow(10, Math.floor(Math.log10(m))), f = m / p;
      return (f <= 1 ? 1 : f <= 2 ? 2 : f <= 5 ? 5 : 10) * p;
    }

    panels.forEach(function (p, k) {
      var y0 = TOP + k * (PH + GAP);           // グラフの上端
      var yb = y0 + PH;                         // 基線
      var max = 0;
      days.forEach(function (d) { p.keys.forEach(function (key) { if (d[key] > max) max = d[key]; }); });
      var top = nice(max);
      var y = function (v) { return yb - v / top * PH; };
      yOf.push({ y: y, p: p });

      svg("text", { x: 0, y: y0 - 10, "class": "t-panel" }, trend, p.title);
      svg("line", { x1: L, x2: R, y1: y0, y2: y0, "class": "grid", "stroke-dasharray": "2 3" }, trend);
      svg("line", { x1: L, x2: R, y1: yb, y2: yb, "class": "grid" }, trend);
      svg("text", { x: L - 6, y: y0 + 4, "text-anchor": "end", "class": "t-s" }, trend, fmt(top));
      svg("text", { x: L - 6, y: yb + 4, "text-anchor": "end", "class": "t-s" }, trend, "0");

      if (p.kind === "bar") {
        var key0 = p.keys[0];
        var bw = Math.min(16, step * .62);
        var best = 0;
        days.forEach(function (d, i) {
          if (d[key0] > days[best][key0]) best = i;
          if (!d[key0]) return;
          var h = Math.max(1, yb - y(d[key0]));
          var r = Math.min(3, bw / 2, h);
          var x = cx(i) - bw / 2, yt = yb - h;
          // 上だけ角を丸めた棒（基線側は直角）
          svg("path", { "class": "bar", d: "M" + x + "," + yb + "V" + (yt + r) + "Q" + x + "," + yt + " " + (x + r) + "," + yt +
            "H" + (x + bw - r) + "Q" + (x + bw) + "," + yt + " " + (x + bw) + "," + (yt + r) + "V" + yb + "Z" }, trend);
        });
        var bd = days[best];
        // 最多の日の値は棒の右に置く（グラフの題と重ならないように）
        if (n > 1 && bd[key0]) svg("text", { x: cx(best) + bw / 2 + 4, y: y(bd[key0]) + 10, "class": "t-s" }, trend, "最多 " + bd[key0]);
        var last = days[n - 1];
        svg("text", { x: R + 10, y: yb - 2, "class": "t-s" }, trend, md(last.date) + " は " + last[key0]);
      } else {
        p.keys.forEach(function (key, j) {
          var pts = days.map(function (d, i) { return [cx(i), y(d[key])]; });
          var dd = "";
          pts.forEach(function (pt, i) {
            if (!i) dd += "M" + pt[0].toFixed(1) + "," + pt[1].toFixed(1);
            else if (p.kind === "step") dd += "H" + pt[0].toFixed(1) + "V" + pt[1].toFixed(1);
            else dd += "L" + pt[0].toFixed(1) + "," + pt[1].toFixed(1);
          });
          svg("path", { d: dd, "class": j ? "line-2" : "line" }, trend);
          // 1 日分しかないと線が描かれないので、点で示す
          if (n === 1) svg("circle", { "class": "dot", cx: pts[0][0], cy: pts[0][1], r: 4 }, trend);
          var end = days[n - 1][key];
          var ly = y(end) + 4;
          if (j && Math.abs(y(end) - y(days[n - 1][p.keys[0]])) < 14) ly += 14;
          var t = svg("text", { x: R + 10, y: ly, "class": "t-s" }, trend);
          if (p.names) svg("tspan", {}, t, p.names[j] + " ");
          svg("tspan", { "class": "t-b", fill: "var(--ink)" }, t, fmt(end));
        });
      }
    });

    // 日付の軸（最後のグラフの下）
    var yAxis = TOP + panels.length * (PH + GAP) - GAP + 16;
    var every = Math.max(1, Math.ceil(n / 9));
    days.forEach(function (d, i) {
      if (i % every && i !== n - 1) return;
      if (i !== n - 1 && n - 1 - i < every / 2) return;
      svg("text", { x: cx(i), y: yAxis, "text-anchor": "middle", "class": "t-s" }, trend, md(d.date));
    });

    // ポインタ：縦の線と、その日の値
    var cross = svg("line", { "class": "cross", y1: TOP - 4, y2: yAxis - 12, visibility: "hidden" }, trend);
    var dots = svg("g", { visibility: "hidden" }, trend);
    var hit = svg("rect", { "class": "hit", x: L, y: 0, width: R - L, height: H }, trend);
    var tip = document.getElementById("trend-tip");
    var wrap = document.getElementById("trend-wrap");
    function show(i) {
      var d = days[i];
      cross.setAttribute("x1", cx(i)); cross.setAttribute("x2", cx(i));
      cross.setAttribute("visibility", "visible");
      while (dots.firstChild) dots.removeChild(dots.firstChild);
      yOf.forEach(function (o) {
        if (o.p.kind === "bar") return;
        o.p.keys.forEach(function (key) { svg("circle", { "class": "dot", cx: cx(i), cy: o.y(d[key]), r: 4 }, dots); });
      });
      dots.setAttribute("visibility", "visible");
      tip.innerHTML = "";
      var b = document.createElement("b"); b.textContent = d.date; tip.appendChild(b);
      cols.forEach(function (k) {
        var s = document.createElement("span"); s.textContent = (NAMES[k] || k) + "　" + fmt(d[k]); tip.appendChild(s);
      });
      var box = trend.getBoundingClientRect(), wb = wrap.getBoundingClientRect();
      var px = box.left - wb.left + cx(i) / W * box.width;
      tip.style.display = "block";
      var left = px + 14;
      if (left + tip.offsetWidth > wb.width) left = px - 14 - tip.offsetWidth;
      tip.style.left = left + "px";
      tip.style.top = "8px";
    }
    function hide() { cross.setAttribute("visibility", "hidden"); dots.setAttribute("visibility", "hidden"); tip.style.display = "none"; }
    hit.addEventListener("mousemove", function (ev) {
      var box = trend.getBoundingClientRect();
      var x = (ev.clientX - box.left) / box.width * W;
      show(Math.max(0, Math.min(n - 1, Math.floor((x - L) / step))));
    });
    hit.addEventListener("mouseleave", hide);

    // 表で見る
    var tbl = document.getElementById("trend-table");
    if (tbl) {
      var t = document.createElement("table");
      var tr = document.createElement("tr");
      ["日付"].concat(cols.map(function (k) { return NAMES[k] || k; })).forEach(function (h, j) {
        var th = document.createElement("th"); th.textContent = h; if (j) th.className = "num"; tr.appendChild(th);
      });
      var thead = document.createElement("thead"); thead.appendChild(tr); t.appendChild(thead);
      var tb = document.createElement("tbody");
      days.forEach(function (d) {
        if (!d.has) return;
        var r = document.createElement("tr");
        [d.date].concat(cols.map(function (k) { return d[k]; })).forEach(function (v, j) {
          var td = document.createElement("td"); td.textContent = j ? fmt(v) : v; if (j) td.className = "num"; r.appendChild(td);
        });
        tb.appendChild(r);
      });
      t.appendChild(tb);
      tbl.appendChild(t);
    }
  }

  // ---- 帯：いまの行数の内訳（設定の lines）と Backlog ----
  var st = document.getElementById("strata");
  if (st && S.now) {
    var X0 = 170, X1 = 740, rowY = 8;
    function band(y, label, sub, segs, total) {
      svg("text", { x: 0, y: y + 15, "class": "t-b" }, st, label);
      svg("text", { x: 0, y: y + 31, "class": "t-s" }, st, sub);
      if (!total) return;
      var x = X0, small = [];
      segs.forEach(function (s) {
        var w = s.v / total * (X1 - X0);
        if (w <= 0) return;
        svg("rect", { x: x, y: y, width: w, height: 20, fill: s.fill, "fill-opacity": s.op == null ? 1 : s.op, "class": "seg-gap" }, st);
        if (s.label) {
          if (w > 56) {
            var t = svg("text", { x: x + 4, y: y + 36, "class": "t-s" }, st, s.label + " ");
            svg("tspan", { "class": "t-b", fill: "var(--ink)" }, t, fmt(s.v));
            // 帯の幅より文字が長いと隣のラベルと重なるので、右端の一覧へ回す
            var tl = 0;
            try { tl = t.getComputedTextLength(); } catch (e) { tl = 0; }
            if (tl > w - 8) { t.remove(); small.push(s.label + " " + fmt(s.v)); }
          } else small.push(s.label + " " + fmt(s.v));
        }
        x += w;
      });
      if (small.length) svg("text", { x: X1, y: y + 52, "text-anchor": "end", "class": "t-s" }, st, small.join("・"));
    }
    var N = S.now;
    var LN = CFG.lines || [];
    if (LN.length) {
      var ops = [.85, .6, .42, .28, .18, .12, .08];
      var lines = LN.map(function (l, j) { return { label: l.name, v: N[l.key] || 0, fill: "var(--ink)", op: ops[Math.min(j, ops.length - 1)] }; });
      var lt = lines.reduce(function (a, s) { return a + s.v; }, 0);
      band(rowY, "行数", fmt(lt) + " 行・" + fmt(N.files) + " ファイル", lines, lt);
      rowY += 88;
    }
    var B = S.backlog;
    if (B) {
      var k = function (kind, status) { return (B[kind] && B[kind][status]) || 0; };
      var rest = 0;
      Object.keys(B).forEach(function (kind) {
        for (var s in B[kind]) if (s !== "done" && s !== "dropped") rest += B[kind][s];
      });
      var bl = [
        { label: "story", v: k("story", "done"), fill: "var(--ink)", op: .85 },
        { label: "task", v: k("task", "done"), fill: "var(--ink)", op: .55 },
        { label: "bug", v: k("bug", "done"), fill: "var(--bug)", op: .85 },
        { label: "残り", v: rest, fill: "var(--haze)" }
      ];
      var bt = bl.reduce(function (a, s) { return a + s.v; }, 0);
      band(rowY, "Backlog", "完了 " + fmt(bt - rest) + "・残り " + fmt(rest), bl, bt);
      rowY += 88;
    }
    st.setAttribute("viewBox", "0 0 760 " + Math.max(60, rowY - 18));
  }
})();
