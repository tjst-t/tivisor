#!/usr/bin/env python3
"""開発の履歴の資料の材料を集める（標準ライブラリだけで動く）。

Project ごとの値は、資料のフォルダ（このスクリプトの 1 つ上）の history.config.json から読む。
リポジトリのルートは資料のフォルダを含む git のリポジトリ（環境変数 HISTORY_REPO で変えられる）。

使い方（どこで実行してもよい）:
  python3 -I docs/history/tools/collect.py config            設定から assets/config.js と assets/areas.css を書き出す
  python3 -I docs/history/tools/collect.py days              日ごとのコミット数・ページの有無・ページに載っていないコミット
  python3 -I docs/history/tools/collect.py missing YYYY-MM-DD  その日のコミットのうち、ページに載っていないもの
  python3 -I docs/history/tools/collect.py day YYYY-MM-DD    その日の材料（コミット・変更の統計・Backlog）を Markdown で出す
  python3 -I docs/history/tools/collect.py areas YYYY-MM-DD  その日の領域ごとのコミット数（JSON）
  python3 -I docs/history/tools/collect.py setday 'JSON'     assets/days.js にその日の 1 行を足す（同じ date があれば置き換える）
    JSON は {"date","title","summary","commits","features","bugs","decisions"}（"areas" は省けば変更したパスから数える）
  python3 -I docs/history/tools/collect.py stats             全体像の数値と日ごとの推移を assets/stats.js に書く（config も実行する）

日付は設定の timezone で区切り、コミットの作成日時（author date。git log の既定）で日に分ける。
Fork のブランチで書いてあとでマージしたコミットは、作成した日に入る（マージした日ではない）。
対象は設定の ref（既定 main）の履歴で、firstParent が true なら --first-parent でたどる。
"""
import fnmatch
import json
import os
import re
import subprocess
import sys
from collections import OrderedDict
from datetime import datetime, timedelta, timezone

HIST = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CONFIG_PATH = os.path.join(HIST, "history.config.json")

# 領域のキーに使えない名前（style.css の SVG の要素のクラスと重なるもの）
RESERVED = {"box", "box-soft", "ln", "ln-soft", "ln-bug", "life", "bad", "bad-ln", "ok", "grid", "tint", "fill-c",
            "stroke-c", "text-c", "bugc", "bar", "line", "line-2", "cross", "dot", "hit", "band", "card", "wire",
            "page", "entry", "bug", "feat", "partial", "num", "hash", "muted", "small"}


# ---------------------------------------------------------------- 設定

def load_config():
    if not os.path.exists(CONFIG_PATH):
        sys.exit(f"設定がない: {CONFIG_PATH}（ひな形の history.config.json をコピーして書く）")
    with open(CONFIG_PATH, encoding="utf-8") as f:
        cfg = json.load(f)
    cfg.setdefault("title", "開発の記録")
    cfg.setdefault("project", "")
    cfg.setdefault("timezone", "UTC")
    cfg.setdefault("startDate", None)
    cfg.setdefault("ref", "main")
    cfg.setdefault("firstParent", True)
    cfg.setdefault("refPattern", r"#(\d+)")
    cfg.setdefault("backlog", None)
    cfg.setdefault("stats", {})
    areas = cfg.get("areas") or []
    if not areas:
        sys.exit("設定の areas が空（領域を 1 つ以上書く）")
    seen = set()
    for a in areas:
        k = a.get("key", "")
        if not re.fullmatch(r"[a-z][a-z0-9]{0,11}", k) or k in RESERVED:
            sys.exit(f"領域のキー {k!r} は使えない（英小文字で始まる 12 字までの英小文字・数字。予約語 {sorted(RESERVED)} を除く）")
        if k in seen:
            sys.exit(f"領域のキー {k!r} が重複している")
        seen.add(k)
        a.setdefault("name", k)
        a.setdefault("color", "#5f6b78")
        a.setdefault("colorDark", a["color"])
        a.setdefault("paths", [])
        a.setdefault("weight", 1)
    default = [a["key"] for a in areas if a.get("default")]
    cfg["defaultArea"] = default[0] if default else areas[-1]["key"]
    return cfg


CFG = None
ROOT = None
TZ = None


def init():
    global CFG, ROOT, TZ
    CFG = load_config()
    ROOT = os.environ.get("HISTORY_REPO") or subprocess.run(
        ["git", "-C", HIST, "rev-parse", "--show-toplevel"], capture_output=True, text=True, check=True).stdout.strip()
    TZ = parse_tz(CFG["timezone"])


def parse_tz(name):
    m = re.fullmatch(r"([+-])(\d{2}):?(\d{2})", name)
    if m:
        sign = 1 if m.group(1) == "+" else -1
        return timezone(sign * timedelta(hours=int(m.group(2)), minutes=int(m.group(3))))
    if name.upper() == "UTC":
        return timezone.utc
    try:
        from zoneinfo import ZoneInfo
        return ZoneInfo(name)
    except Exception:
        sys.exit(f"タイムゾーン {name!r} を読めない（IANA の名前か +09:00 の形で書く。tzdata がない環境では +09:00 の形にする）")


def match_any(path, patterns):
    """パターンは「/ で終わればその前置き」「* ? [ を含めば glob」「それ以外は前置き」。"""
    for p in patterns:
        if any(ch in p for ch in "*?["):
            if fnmatch.fnmatchcase(path, p):
                return True
        elif path.startswith(p):
            return True
    return False


# ---------------------------------------------------------------- git

def rel(path):
    r = os.path.relpath(path, ROOT)
    return path if r.startswith("..") else r


def git(*args):
    return subprocess.run(["git", "-C", ROOT, *args], capture_output=True, text=True, check=True).stdout


def commits():
    """対象の ref の全コミット（古い順）。startDate より前の日は除く。"""
    args = ["log", "--reverse", "--format=%H%x1f%h%x1f%aI%x1f%s%x1f%b%x1e"]
    if CFG["firstParent"]:
        args.insert(1, "--first-parent")
    out = git(*args, CFG["ref"])
    res = []
    for rec in out.split("\x1e"):
        rec = rec.strip("\n")
        if not rec:
            continue
        full, short, date, subj, body = rec.split("\x1f", 4)
        t = datetime.fromisoformat(date).astimezone(TZ)
        day = t.strftime("%Y-%m-%d")
        if CFG["startDate"] and day < CFG["startDate"]:
            continue
        res.append({"hash": full, "short": short, "time": t, "day": day, "subject": subj, "body": body.strip()})
    return res


def by_day(cs):
    d = OrderedDict()
    for c in cs:
        d.setdefault(c["day"], []).append(c)
    return d


def local_day(iso):
    if not iso:
        return None
    return datetime.fromisoformat(iso.replace("Z", "+00:00")).astimezone(TZ).strftime("%Y-%m-%d")


# ---------------------------------------------------------------- Backlog

def backlog():
    """Backlog の項目の一覧。設定の backlog が null なら空。
    {"gitRef": "ブランチ", "path": "ファイル"}：git のブランチの中の JSON
    {"file": "リポジトリのルートからのパス"}：作業ツリーの JSON
    JSON は {"items": [...]} か項目の配列。項目は number・kind・status・title・body・doneWhen・resolution・createdAt・closedAt を使う。"""
    b = CFG["backlog"]
    if not b:
        return []
    try:
        if b.get("gitRef"):
            raw = git("show", f"{b['gitRef']}:{b.get('path', 'tasks.json')}")
        else:
            with open(os.path.join(ROOT, b["file"]), encoding="utf-8") as f:
                raw = f.read()
    except (subprocess.CalledProcessError, OSError, KeyError):
        return []
    data = json.loads(raw)
    items = data.get("items", []) if isinstance(data, dict) else data
    return [i for i in items if isinstance(i, dict)]


def num(i):
    try:
        return int(i.get("number"))
    except (TypeError, ValueError):
        return 0


# ---------------------------------------------------------------- days・missing・day

def page_path(day):
    return os.path.join(HIST, "pages", day + ".html")


def missing_in_page(day, cs):
    """その日のコミットのうち、ページ（コミットの一覧）に短いハッシュが載っていないもの。"""
    page = page_path(day)
    if not os.path.exists(page):
        return cs
    with open(page, encoding="utf-8") as f:
        text = f.read()
    return [c for c in cs if c["short"][:7] not in text]


def cmd_days():
    days = by_day(commits())
    print("日付\tコミット\tページ\tページに載っていないコミット")
    for day, cs in days.items():
        has = os.path.exists(page_path(day))
        miss = missing_in_page(day, cs) if has else []
        print(f"{day}\t{len(cs)}\t{'あり' if has else 'なし'}\t{' '.join(c['short'] for c in miss)}")


def cmd_missing(day):
    cs = by_day(commits()).get(day, [])
    for c in missing_in_page(day, cs):
        print(f"{c['short']}\t{c['time'].strftime('%H:%M')}\t{c['subject']}")


def cmd_day(day):
    cs = by_day(commits()).get(day, [])
    print(f"# {day}（{CFG['timezone']}）の材料\n")
    print(f"{CFG['ref']} に入ったコミット: {len(cs)} 件\n")
    refs = set()
    for c in cs:
        refs.update(int(n) for n in re.findall(CFG["refPattern"], c["subject"] + "\n" + c["body"]) if str(n).isdigit())
        stat = git("show", "--stat=120", "--format=", c["hash"]).strip()
        print(f"## {c['short']} {c['time'].strftime('%H:%M')} {c['subject']}\n")
        if c["body"]:
            print(c["body"] + "\n")
        print("```\n" + stat + "\n```\n")
    items = backlog()
    closed = [i for i in items if local_day(i.get("closedAt")) == day]
    created = [i for i in items if local_day(i.get("createdAt")) == day and i not in closed]
    mentioned = [i for i in items if num(i) in refs and i not in closed and i not in created]

    def show(title, lst, full):
        if not lst:
            return
        print(f"# Backlog: {title}（{len(lst)} 件）\n")
        for i in sorted(lst, key=num):
            print(f"## #{i.get('number')} [{i.get('kind', '')}・{i.get('status', '')}] {i.get('title', '')}\n")
            if full:
                for k, label in (("body", "本文"), ("doneWhen", "完了条件"), ("resolution", "結果")):
                    if i.get(k):
                        print(f"**{label}**\n\n{i[k]}\n")
            elif i.get("resolution"):
                print(f"**結果** {i['resolution']}\n")

    show("この日に閉じた項目", closed, True)
    show("この日に作られた項目", created, False)
    show("コミットが参照している項目", mentioned, False)


# ---------------------------------------------------------------- 領域

def area_of_path(path):
    """当たったパターンのうち最も長いもの（字数）の領域。同じ長さなら設定で先に書いた領域。"""
    best, best_len = CFG["defaultArea"], -1
    for a in CFG["areas"]:
        for p in a["paths"]:
            if match_any(path, [p]) and len(p) > best_len:
                best, best_len = a["key"], len(p)
    return best


def area_of_commit(h):
    """コミットの変更の行数を領域ごとに足し（重み付き）、最も多い領域をそのコミットの領域にする。"""
    weight = {a["key"]: a["weight"] for a in CFG["areas"]}
    score = {}
    for line in git("show", "--numstat", "--format=", h).splitlines():
        parts = line.split("\t")
        if len(parts) != 3:
            continue
        a, d, path = parts
        n = (int(a) if a.isdigit() else 1) + (int(d) if d.isdigit() else 1)
        area = area_of_path(path)
        score[area] = score.get(area, 0) + n * weight.get(area, 1)
    return max(score, key=score.get) if score else CFG["defaultArea"]


def areas_of_day(day):
    res = {}
    for c in by_day(commits()).get(day, []):
        a = area_of_commit(c["hash"])
        res[a] = res.get(a, 0) + 1
    return res


# ---------------------------------------------------------------- setday

def days_js_path():
    return os.path.join(HIST, "assets", "days.js")


def cmd_setday(raw):
    entry = json.loads(raw)
    if "areas" not in entry:
        entry["areas"] = areas_of_day(entry["date"])
    keys = ["date", "title", "summary", "commits", "areas", "features", "bugs", "decisions"]
    missing = [k for k in keys if k not in entry]
    if missing:
        sys.exit(f"項目が足りない: {missing}")
    entry = {k: entry[k] for k in keys}
    if sum(entry["areas"].values()) != entry["commits"]:
        print(f"注意: areas の合計 {sum(entry['areas'].values())} が commits {entry['commits']} と一致しない", file=sys.stderr)
    path = days_js_path()
    with open(path, encoding="utf-8") as f:
        src = f.read()
    marker = "window.HISTORY_DAYS = ["
    if marker not in src:
        sys.exit(f"{path} に {marker} がない")
    head, _, rest = src.partition(marker)
    body = rest.rsplit("];", 1)[0]
    rows = [json.loads(l.rstrip().rstrip(",")) for l in body.splitlines() if l.strip().startswith("{")]
    rows = [r for r in rows if r["date"] != entry["date"]] + [entry]
    rows.sort(key=lambda r: r["date"])
    lines = ",\n".join("  " + json.dumps(r, ensure_ascii=False) for r in rows)
    with open(path, "w", encoding="utf-8") as f:
        f.write(head + marker + "\n" + lines + "\n];\n")
    print(f"days.js: {entry['date']} を登録（全 {len(rows)} 日）")


# ---------------------------------------------------------------- config（config.js と areas.css）

def cmd_config(quiet=False):
    st = CFG["stats"]
    pub = {
        "title": CFG["title"],
        "project": CFG["project"],
        "timezone": CFG["timezone"],
        "areas": [{"key": a["key"], "name": a["name"]} for a in CFG["areas"]],
        "lines": [{"key": l["key"], "name": l.get("name", l["key"])} for l in st.get("lines", [])],
        "counts": [{"key": c["key"], "name": c.get("name", c["key"])} for c in st.get("counts", [])],
        "commands": [{"key": c["key"], "name": c.get("name", c["key"])} for c in st.get("commands", [])],
        "tags": [{"key": t["key"], "name": t.get("name", t["key"])} for t in st.get("tags", [])],
        "trend": st.get("trend") or default_trend(st),
    }
    js = os.path.join(HIST, "assets", "config.js")
    with open(js, "w", encoding="utf-8") as f:
        f.write("// collect.py config が history.config.json から書き出す。手で編集しない\nwindow.HISTORY_CONFIG = ")
        json.dump(pub, f, ensure_ascii=False, indent=1)
        f.write(";\n")
    light = "\n".join(f"  --a-{a['key']}: {a['color']};  /* {a['name']} */" for a in CFG["areas"])
    dark = "\n".join(f"    --a-{a['key']}: {a['colorDark']};" for a in CFG["areas"])
    alias = "\n".join(f"  --area-{i + 1}: var(--a-{a['key']});" for i, a in enumerate(CFG["areas"]))
    cls = "\n".join(f"svg .{a['key']} {{ --c: var(--a-{a['key']}); }}  .c-{a['key']} {{ --c: var(--a-{a['key']}); }}"
                    for a in CFG["areas"])
    css = os.path.join(HIST, "assets", "areas.css")
    with open(css, "w", encoding="utf-8") as f:
        f.write("/* collect.py config が history.config.json の areas から書き出す。手で編集しない。\n"
                "   --a-<キー> が領域の色、--area-<番号> は設定の並びの順の別名。\n"
                "   SVG の中は <g class=\"<キー>\">、HTML は class=\"c-<キー>\" で --c にその色が入る。 */\n"
                f":root {{\n{light}\n{alias}\n}}\n@media (prefers-color-scheme: dark) {{\n  :root {{\n{dark}\n  }}\n}}\n{cls}\n")
    if not quiet:
        print(f"wrote {rel(js)} と {rel(css)}（領域 {len(CFG['areas'])} 個）")


def default_trend(st):
    panels = [{"title": "日ごとのコミット", "kind": "bar", "keys": ["commits"]},
              {"title": "累計コミット", "kind": "line", "keys": ["cumCommits"]}]
    lines = st.get("lines", [])
    if lines:
        panels.append({"title": "行数", "kind": "line", "keys": ["lines"], "names": ["合計"]})
    if CFG["backlog"]:
        panels.append({"title": "Backlog の完了（累計）", "kind": "step", "keys": ["backlogDone"]})
    return panels


# ---------------------------------------------------------------- stats

def stats_at(rev):
    """その commit の時点の行数（設定の lines ごと）とパスの数（設定の counts ごと）。"""
    st = CFG["stats"]
    excl = st.get("exclude", [])
    s = {}
    line_rules = st.get("lines", [])
    for l in line_rules:
        s[l["key"]] = 0
    if line_rules:
        try:
            out = git("grep", "-I", "-c", "", rev)
        except subprocess.CalledProcessError:
            out = ""
        prefix = rev + ":"
        for line in out.splitlines():
            if not line.startswith(prefix):
                continue
            path, _, n = line[len(prefix):].rpartition(":")
            if not n.isdigit() or match_any(path, excl):
                continue
            for l in line_rules:
                if match_any(path, l.get("include", ["*"])) and not match_any(path, l.get("exclude", [])):
                    s[l["key"]] += int(n)
                    break
    s["lines"] = sum(s[l["key"]] for l in line_rules)
    tree = [p for p in git("ls-tree", "-r", "--name-only", rev).splitlines() if not match_any(p, excl)]
    s["files"] = len(tree)
    for c in st.get("counts", []):
        rx = re.compile(c["regex"])
        found = set()
        for p in tree:
            if match_any(p, c.get("exclude", [])):
                continue
            m = rx.search(p)
            if m:
                found.add(m.group(1) if m.groups() else p)
        s[c["key"]] = len(found)
    return s


def run_commands():
    """設定の commands を ref の最新の作業ツリー（リポジトリのルート）で実行し、出力の最初の数を取る。"""
    res = {}
    for c in CFG["stats"].get("commands", []):
        try:
            out = subprocess.run(c["command"], shell=True, cwd=ROOT, capture_output=True, text=True, timeout=c.get("timeout", 300)).stdout
            m = re.search(r"-?\d+", out)
            res[c["key"]] = int(m.group(0)) if m else None
        except (subprocess.SubprocessError, OSError):
            res[c["key"]] = None
    return res


def cmd_stats():
    cmd_config(quiet=True)
    cs = commits()
    if not cs:
        sys.exit("対象のコミットがない（ref と startDate を確認する）")
    days = by_day(cs)
    items = backlog()
    st = CFG["stats"]
    tags = {}
    for t in st.get("tags", []):
        lst = sorted(x for x in git("tag", "--list", t["pattern"]).split() if x)
        tags[t["key"]] = {"count": len(lst), "last": lst[-1] if lst else None}
    series = []
    total = 0
    for day, dcs in days.items():
        total += len(dcs)
        s = stats_at(dcs[-1]["hash"])
        done = len([i for i in items if i.get("status") == "done" and local_day(i.get("closedAt")) and local_day(i["closedAt"]) <= day])
        bugs = len([i for i in items if i.get("kind") == "bug" and i.get("status") == "done" and local_day(i.get("closedAt")) == day])
        row = {"date": day, "commits": len(dcs), "cumCommits": total, "backlogDone": done, "bugsFixed": bugs}
        row.update(s)
        series.append(row)
    head = stats_at(CFG["ref"])
    head.update({k: v for k, v in run_commands().items()})
    kinds = {}
    for i in items:
        kinds.setdefault(i.get("kind", "task"), {}).setdefault(i.get("status", "backlog"), 0)
        kinds[i.get("kind", "task")][i.get("status", "backlog")] += 1
    data = {
        "generatedAt": datetime.now(TZ).strftime("%Y-%m-%d %H:%M"),
        "head": git("rev-parse", "--short", CFG["ref"]).strip(),
        "firstDay": cs[0]["day"], "lastDay": cs[-1]["day"],
        "commits": len(cs), "activeDays": len(days),
        "tags": tags, "now": head, "backlog": kinds if CFG["backlog"] else None, "series": series,
    }
    path = os.path.join(HIST, "assets", "stats.js")
    with open(path, "w", encoding="utf-8") as f:
        f.write("// collect.py stats が書き出す。手で編集しない\nwindow.HISTORY_STATS = ")
        json.dump(data, f, ensure_ascii=False, indent=1)
        f.write(";\n")
    print(f"wrote {rel(path)}: {len(cs)} commits, {len(days)} days, head {data['head']}")


# ---------------------------------------------------------------- main

def main(argv):
    cmd = argv[1] if len(argv) >= 2 else ""
    arg = argv[2] if len(argv) >= 3 else None
    need_arg = {"setday", "missing", "areas", "day"}
    if cmd not in need_arg | {"days", "stats", "config"} or (cmd in need_arg and arg is None):
        print(__doc__)
        return 2
    init()
    if cmd == "config":
        cmd_config()
    elif cmd == "days":
        cmd_days()
    elif cmd == "missing":
        cmd_missing(arg)
    elif cmd == "day":
        cmd_day(arg)
    elif cmd == "areas":
        print(json.dumps(areas_of_day(arg), ensure_ascii=False))
    elif cmd == "setday":
        cmd_setday(arg)
    elif cmd == "stats":
        cmd_stats()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
