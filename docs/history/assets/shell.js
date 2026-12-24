// シェル：assets/days.js（window.HISTORY_DAYS）から左のインデックスを作り、
// URL の #YYYY-MM-DD に合わせて右の iframe のページを切り替える。fetch を使わないので file:// でも動く。
// 資料の題と領域の名前は assets/config.js（window.HISTORY_CONFIG。collect.py config が書き出す）から読む。
(function () {
  var CFG = window.HISTORY_CONFIG || {};
  var TITLE = CFG.title || "開発の記録";
  var AREAS = (CFG.areas || []).map(function (a) { return [a.key, a.name]; });
  var WD = ["日", "月", "火", "水", "木", "金", "土"];
  var days = (window.HISTORY_DAYS || []).slice().sort(function (a, b) { return a.date < b.date ? 1 : -1; });
  var months = document.getElementById("months");
  var viewer = document.getElementById("viewer");
  var index = document.getElementById("index");
  var menu = document.getElementById("menu");

  function el(tag, cls, text) {
    var e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  }

  document.getElementById("wordmark").textContent = TITLE;

  var byMonth = {};
  var order = [];
  days.forEach(function (d) {
    var m = d.date.slice(0, 7);
    if (!byMonth[m]) { byMonth[m] = []; order.push(m); }
    byMonth[m].push(d);
  });
  var max = Math.max.apply(null, [1].concat(days.map(function (d) { return d.commits || 1; })));

  order.forEach(function (m, i) {
    var det = el("details", "month");
    if (i === 0) det.open = true;
    det.dataset.month = m;
    var sum = el("summary");
    sum.appendChild(document.createTextNode(m.slice(0, 4) + "年" + Number(m.slice(5)) + "月"));
    var n = byMonth[m].reduce(function (a, d) { return a + (d.commits || 0); }, 0);
    sum.appendChild(el("span", "month-count", byMonth[m].length + " 日・" + n + " コミット"));
    det.appendChild(sum);
    var ul = el("ul", "days");
    byMonth[m].forEach(function (d) {
      var li = el("li");
      var a = el("a", "day");
      a.href = "#" + d.date;
      a.dataset.target = d.date;
      var wd = new Date(Date.UTC(+d.date.slice(0, 4), +d.date.slice(5, 7) - 1, +d.date.slice(8))).getUTCDay();
      var date = el("span", "day-date", Number(d.date.slice(5, 7)) + "/" + Number(d.date.slice(8)));
      date.appendChild(el("span", "day-wd", WD[wd]));
      a.appendChild(date);
      var body = el("span");
      body.appendChild(el("span", "day-title", d.title));
      if (d.summary) body.appendChild(el("span", "day-sum", d.summary));
      a.appendChild(body);
      // コミット数の長さの棒を、領域ごとの割合で塗り分ける
      var bar = el("span", "day-bar");
      bar.title = d.commits + " コミット";
      var outer = el("span");
      outer.style.display = "flex";
      outer.style.width = Math.max(6, Math.round((d.commits || 0) / max * 100)) + "%";
      var tot = 0;
      AREAS.forEach(function (ar) { tot += (d.areas && d.areas[ar[0]]) || 0; });
      AREAS.forEach(function (ar) {
        var v = (d.areas && d.areas[ar[0]]) || 0;
        if (!v || !tot) return;
        var s = el("span");
        s.style.width = (v / tot * 100) + "%";
        s.style.background = "var(--a-" + ar[0] + ")";
        outer.appendChild(s);
      });
      bar.appendChild(outer);
      a.appendChild(bar);
      var meta = [d.commits + " コミット"];
      if (d.features) meta.push("機能 " + d.features);
      if (d.bugs) meta.push("バグ " + d.bugs);
      if (d.decisions) meta.push("決定 " + d.decisions);
      a.appendChild(el("span", "day-meta", meta.join("、")));
      li.appendChild(a);
      ul.appendChild(li);
    });
    det.appendChild(ul);
    months.appendChild(det);
  });

  var legend = document.getElementById("legend");
  AREAS.forEach(function (ar) {
    var s = el("span");
    var i = el("i");
    i.style.background = "var(--a-" + ar[0] + ")";
    s.appendChild(i);
    s.appendChild(document.createTextNode(ar[1]));
    legend.appendChild(s);
  });
  if (days.length) {
    document.getElementById("span").textContent = days[days.length - 1].date + " から " + days[0].date + " まで";
  }

  function show() {
    var h = decodeURIComponent(location.hash.replace(/^#/, ""));
    var target = /^\d{4}-\d{2}-\d{2}$/.test(h) && days.some(function (d) { return d.date === h; }) ? h : (h === "features" ? "features" : "top");
    var src = "pages/" + target + ".html";
    if (viewer.getAttribute("src") !== src) viewer.setAttribute("src", src);
    var links = document.querySelectorAll("[data-target]");
    for (var i = 0; i < links.length; i++) {
      if (links[i].dataset.target === target) {
        links[i].setAttribute("aria-current", "page");
        var det = links[i].closest("details");
        if (det) det.open = true;
      } else {
        links[i].removeAttribute("aria-current");
      }
    }
    document.title = (target === "top" ? "全体像" : target === "features" ? "機能の一覧" : target) + "：" + TITLE;
    setMenu(false);
  }
  // 狭い画面の「日付」のボタン：一覧を開く・閉じる
  function setMenu(open) {
    index.classList.toggle("open", open);
    menu.setAttribute("aria-expanded", open ? "true" : "false");
    menu.textContent = open ? "閉じる" : "日付";
    if (open) {
      var cur = index.querySelector("[aria-current=page]");
      index.scrollTop = 0;
      if (cur && cur.scrollIntoView) cur.scrollIntoView({ block: "center" });
    }
  }
  menu.addEventListener("click", function () {
    setMenu(!index.classList.contains("open"));
  });
  // いま開いている日をもう一度押したとき（hash が変わらない）も閉じる
  index.addEventListener("click", function (e) {
    var a = e.target.closest && e.target.closest("a[href^='#']");
    if (a && index.classList.contains("open")) setMenu(false);
  });
  document.addEventListener("keydown", function (e) {
    if (e.key === "Escape" && index.classList.contains("open")) { setMenu(false); menu.focus(); }
  });
  window.addEventListener("hashchange", show);
  show();
})();
