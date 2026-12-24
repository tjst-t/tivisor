// 各ページの共通の処理：body の data-date から、先頭の領域の帯（.strata）と前後の日（.pager）を作る。
// 日ごとのデータは assets/days.js（window.HISTORY_DAYS）、領域の名前は assets/config.js（window.HISTORY_CONFIG）。
// ページの中のリンク（a[data-day]）は iframe の外（シェル）を切り替える。
(function () {
  var CFG = window.HISTORY_CONFIG || {};
  var AREAS = (CFG.areas || []).map(function (a) { return [a.key, a.name]; });
  var days = (window.HISTORY_DAYS || []).slice().sort(function (a, b) { return a.date < b.date ? -1 : 1; });
  var date = document.body.dataset.date;
  var i = -1;
  for (var k = 0; k < days.length; k++) if (days[k].date === date) i = k;
  var d = days[i];

  function el(tag, cls, text) {
    var e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  }

  // <title> の「：開発の記録」を設定の題にそろえる
  if (CFG.title && document.title.indexOf("：") >= 0) {
    document.title = document.title.slice(0, document.title.lastIndexOf("：") + 1) + CFG.title;
  }

  var strata = document.querySelector(".strata");
  if (strata && d && d.areas) {
    var tot = 0;
    AREAS.forEach(function (a) { tot += d.areas[a[0]] || 0; });
    var legend = el("div", "strata-legend");
    AREAS.forEach(function (a) {
      var v = d.areas[a[0]] || 0;
      if (!v) return;
      var s = el("span");
      s.style.width = (v / tot * 100) + "%";
      s.style.background = "var(--a-" + a[0] + ")";
      s.title = a[1] + " " + v;
      strata.appendChild(s);
      var l = el("span");
      var sw = el("i");
      sw.style.background = "var(--a-" + a[0] + ")";
      l.appendChild(sw);
      l.appendChild(document.createTextNode(a[1] + " " + v));
      legend.appendChild(l);
    });
    strata.parentNode.insertBefore(legend, strata.nextSibling);
  }

  // 領域の名前のタグ（<span class="area-tag" data-area="キー"></span>）に名前を入れる
  var tags = document.querySelectorAll(".area-tag[data-area]");
  for (var t = 0; t < tags.length; t++) {
    for (var a = 0; a < AREAS.length; a++) if (AREAS[a][0] === tags[t].dataset.area && !tags[t].textContent) tags[t].textContent = AREAS[a][1];
  }

  // 領域の凡例（data-area-legend の要素）を設定の領域から作る
  var lgs = document.querySelectorAll("[data-area-legend]");
  for (var g = 0; g < lgs.length; g++) {
    AREAS.forEach(function (a) {
      var l = el("span"), sw = el("i");
      sw.style.background = "var(--a-" + a[0] + ")";
      l.appendChild(sw);
      l.appendChild(document.createTextNode(a[1]));
      lgs[g].appendChild(l);
    });
  }

  var pager = document.querySelector(".pager");
  if (pager && i >= 0) {
    var prev = days[i - 1], next = days[i + 1];
    var a1 = el("span"), a2 = el("span");
    if (prev) { a1 = el("a", null, "← " + prev.date + "　" + prev.title); a1.href = "../index.html#" + prev.date; a1.target = "_top"; }
    if (next) { a2 = el("a", null, next.date + "　" + next.title + " →"); a2.href = "../index.html#" + next.date; a2.target = "_top"; }
    pager.appendChild(a1);
    pager.appendChild(a2);
  }

  // ページの中のほかの日へのリンク（data-day）もシェルを切り替える
  var links = document.querySelectorAll("a[data-day]");
  for (var j = 0; j < links.length; j++) {
    links[j].href = "../index.html#" + links[j].dataset.day;
    links[j].target = "_top";
  }
})();
