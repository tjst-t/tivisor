// 機能一覧のページ（pages/features.html）専用。領域の節（section[data-area]）の中の機能のカード（.feat、一部だけなら .feat.partial）
// を数えて、上の領域ごとのタイル（#tiles）と目次（#area-toc）、各節の見出しの件数（[data-feat-count]）を作る。
// 領域の名前は assets/config.js（window.HISTORY_CONFIG）から、見出しが空（[data-area-name]）なら名前も入れる。
(function () {
  var CFG = window.HISTORY_CONFIG || {};
  var NAMES = {};
  (CFG.areas || []).forEach(function (a) { NAMES[a.key] = a.name; });
  var NS = "http://www.w3.org/2000/svg";
  function svg(tag, attrs, parent, text) {
    var e = document.createElementNS(NS, tag);
    for (var k in attrs) if (attrs[k] != null) e.setAttribute(k, attrs[k]);
    if (text != null) e.textContent = text;
    if (parent) parent.appendChild(e);
    return e;
  }

  var secs = Array.prototype.slice.call(document.querySelectorAll("section[data-area]"));
  var rows = secs.map(function (s) {
    var key = s.dataset.area;
    var all = s.querySelectorAll(".feat").length, part = s.querySelectorAll(".feat.partial").length;
    var h = s.querySelector("[data-area-name]");
    if (h && !h.firstChild) h.insertBefore(document.createTextNode(NAMES[key] || key), h.firstChild);
    else if (h && h.firstChild.nodeType !== 3) h.insertBefore(document.createTextNode(NAMES[key] || key), h.firstChild);
    var c = s.querySelector("[data-feat-count]");
    if (c) c.textContent = all + " 機能" + (part ? "（うち一部 " + part + "）" : "");
    return { key: key, id: s.id, name: NAMES[key] || key, all: all, part: part };
  });
  var total = rows.reduce(function (a, r) { return a + r.all; }, 0);
  var parts = rows.reduce(function (a, r) { return a + r.part; }, 0);

  var tiles = document.getElementById("tiles");
  if (tiles) {
    var y = 14;
    rows.forEach(function (r) {
      var g = svg("g", { "class": r.key }, tiles);
      svg("text", { x: 150, y: y + 13, "text-anchor": "end" }, g, r.name);
      for (var i = 0; i < r.all; i++) {
        var x = 164 + (i % 28) * 20, yy = y + Math.floor(i / 28) * 20;
        var full = i < r.all - r.part;
        svg("rect", { "class": full ? "fill-c" : "tint", x: x, y: yy, width: 16, height: 16, rx: 3, "stroke-dasharray": full ? null : "3 2" }, g);
      }
      var lastX = 164 + Math.min(r.all, 28) * 20 + 6;
      svg("text", { x: lastX, y: y + 13, "class": "text-c t-b" }, g, r.all + (r.part ? "（うち一部 " + r.part + "）" : ""));
      y += 28 + Math.max(0, Math.ceil(r.all / 28) - 1) * 20;
    });
    tiles.setAttribute("viewBox", "0 0 760 " + (y + 4));
    tiles.setAttribute("aria-label", "領域ごとの機能の数。合計 " + total + (parts ? "、うち一部 " + parts : ""));
    var sum = document.getElementById("tiles-total");
    if (sum) sum.textContent = "合計 " + total + (parts ? "（うち一部 " + parts + "）" : "");
  }

  var toc = document.getElementById("area-toc");
  if (toc) {
    rows.forEach(function (r) {
      var a = document.createElement("a");
      a.href = "#" + r.id;
      a.className = "c-" + r.key;
      a.textContent = r.name;
      var n = document.createElement("span");
      n.textContent = r.all;
      a.appendChild(n);
      toc.insertBefore(a, toc.querySelector("[data-toc-last]"));
    });
  }
})();
