// 図の文字のはみ出しと重なりを確認する。ブラウザで資料の index.html を開いた状態で、
// コンソールかブラウザの評価のツールにこのファイルの内容を貼って実行する。
// 結果は日付ごとに、図の数と問題（out：viewBox の外へはみ出した文字、ov：文字どうしの重なり）の一覧。
// 回転した文字（縦書きのラベル）は getBBox が回転を見ないため out に出ることがある。その場合は画面で確認する。
(async function () {
  var dates = ["top", "features"].concat((window.HISTORY_DAYS || []).map(function (d) { return d.date; }));
  var out = {};
  for (var k = 0; k < dates.length; k++) {
    out[dates[k]] = await new Promise(function (res) {
      var f = document.createElement("iframe");
      f.style.cssText = "position:absolute;left:-2000px;width:1100px;height:800px";
      f.src = "pages/" + dates[k] + ".html?" + Date.now();
      f.onload = function () {
        var doc = f.contentDocument, bad = [], svgs = doc.querySelectorAll("main svg");
        svgs.forEach(function (svg, i) {
          var vb = svg.viewBox && svg.viewBox.baseVal;
          if (!vb || !vb.width) return;
          var ts = Array.prototype.map.call(svg.querySelectorAll("text"), function (t) { return [t, t.getBBox()]; });
          ts.forEach(function (x) {
            var b = x[1];
            if (b.x < vb.x - 2 || b.x + b.width > vb.x + vb.width + 2 || b.y < vb.y - 2 || b.y + b.height > vb.y + vb.height + 2)
              bad.push("out " + i + ": " + x[0].textContent.slice(0, 24));
          });
          for (var a = 0; a < ts.length; a++) for (var c = a + 1; c < ts.length; c++) {
            var p = ts[a][1], q = ts[c][1];
            var ox = Math.min(p.x + p.width, q.x + q.width) - Math.max(p.x, q.x);
            var oy = Math.min(p.y + p.height, q.y + q.height) - Math.max(p.y, q.y);
            if (ox > 3 && oy > 3) bad.push("ov " + i + ": " + ts[a][0].textContent.slice(0, 14) + " / " + ts[c][0].textContent.slice(0, 14));
          }
        });
        res({ figures: svgs.length, problems: bad });
        f.remove();
      };
      document.body.appendChild(f);
    });
  }
  return out;
})();
