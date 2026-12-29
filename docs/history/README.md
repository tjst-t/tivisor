# 開発の履歴の資料（docs/history/）

TiVisor の開発の開始（2026-12-24）から、main に入った変更を日ごとに説明する静的な HTML の資料。読み手はエンジニアで、「何が追加され、何が修正され、何を決めたか」を図で追えることを目的にする。

- トップページは `index.html`。ブラウザでファイルを開くだけで表示できる（`file://` でも動く。外部の CDN・フォント・スクリプトは使わない）
- 左のペインは月ごとに折りたためる日付の一覧、右のペインは選んだページ（iframe）。URL の `#YYYY-MM-DD` で日を指す（例 `index.html#2026-12-24`）。`#top` か指定なしは全体像、`#features` は機能一覧
- ライト・ダークは OS の設定（`prefers-color-scheme`）に従う
- 日付は `history.config.json` の `timezone` で区切り、コミットの作成日時（author date。`git log` の既定）で日に分ける。Fork のブランチで書いてあとでマージしたコミットは、作成した日のページに入る

## ファイルの構成

| ファイル | 内容 |
|---|---|
| `history.config.json` | Project ごとの値（題・タイムゾーン・開始日・領域・Backlog・集計）。下の「設定」 |
| `index.html` | シェル（左のインデックスと右の iframe）。日を足しても編集しない |
| `assets/style.css` | シェルと全ページの共通のスタイルと、SVG の要素のクラス |
| `assets/areas.css` | 領域の色とクラス。`collect.py config` が設定から書き出す（手で編集しない） |
| `assets/config.js` | 資料の題・領域の名前・推移のグラフの定義。`collect.py config` が書き出す（手で編集しない） |
| `assets/shell.js` | `days.js` から左のインデックスを作り、`#YYYY-MM-DD` で iframe を切り替える |
| `assets/page.js` | 各ページの先頭の領域の帯（`.strata`）・前後の日（`.pager`）・領域の凡例を作る |
| `assets/days.js` | 日ごとのページの一覧（`window.HISTORY_DAYS`）。`collect.py setday` で 1 行足す |
| `assets/stats.js` | 全体像の数値と推移。`collect.py stats` が書き出す（手で編集しない） |
| `assets/top.js` | 全体像の推移のグラフと数値を `stats.js` から描く |
| `assets/features.js` | 機能一覧のタイル・目次・件数を、ページの中の機能のカードから数えて作る |
| `pages/top.html` | 全体像（いまの構成図と数値）。数値は HTML に書かず `data-stat` で `stats.js` から埋める |
| `pages/features.html` | いま持っている機能の一覧。実装の有無は仕様ではなくコードで確認して書く。基準の commit を書き、機能が入った・変わった日に手で更新する |
| `pages/YYYY-MM-DD.html` | 日ごとのページ |
| `pages/_template.html` | 日ごとのページのひな形（図の要素の例つき） |
| `tools/collect.py` | 材料を集める・`days.js` に登録する・`stats.js` を書き出すスクリプト（標準ライブラリだけ） |
| `tools/page-brief.md` | 日ごとのページをサブエージェントに書かせるときの指示 |
| `tools/layout-check.js` | 図の文字のはみ出しと重なりを確認する、ブラウザで実行するスクリプト |

## 設定（history.config.json）

| キー | 内容 |
|---|---|
| `title`・`project` | 資料の題（インデックスの先頭と `title` 要素）と Project 名 |
| `timezone` | 日の区切り。IANA の名前（`Asia/Tokyo`）か `+09:00` の形 |
| `startDate` | この日より前のコミットを数えない（`null` なら全部） |
| `ref`・`firstParent` | 対象のブランチと、`--first-parent` でたどるか |
| `refPattern` | コミットのメッセージから Backlog の番号を拾う正規表現（グループ 1 が番号） |
| `backlog` | git のブランチ `backlog` の `tasks.json`。このブランチは公開していないので、公開リポジトリの clone では Backlog の材料と件数は出ない |
| `areas` | 領域の区分。`key`（英小文字・数字）・`name`・`color`・`colorDark`・`paths`（当たったパターンのうち最も長いものの領域）・`weight`（文書は小さく）・`default`（どれにも当たらないパスの行き先） |
| `stats.exclude` | 集計（行数・ファイル数・パスの数）から外すパス（この資料のフォルダ） |
| `stats.lines` | 行数の区分。`include`・`exclude` のパターンで、上から順に最初に当たった区分に数える |
| `stats.counts` | パスの数。`regex` のグループ 1 の異なる値の数（グループがなければ当たったパスの数） |
| `stats.commands` | リポジトリのルートで実行して、出力の最初の数を取るコマンド（テスト関数の数）。推移には入らない |
| `stats.tags` | 数えるタグ（`pattern`）。`tags.キー.count` と `.last` |
| `stats.trend` | 全体像の推移のグラフの定義（`title`・`kind`（bar・line・step）・`keys`・`names`） |

パスのパターンは「`*` `?` `[` を含めば glob、それ以外は前方一致」。設定を変えたら `collect.py config` を実行する（`stats` も最初に実行する）。

## 毎日の更新の手順

作業は worktree `.worktrees/history`（ブランチ `history`）で行う。main の作業ツリーでは編集しない。下の `YYYY-MM-DD` は対象の日付に置き換える。

1. **main に追従する**：`git -C .worktrees/history rebase main`（worktree がなければ main から作る）
2. **抜けている日を確認する**：`python3 -I docs/history/tools/collect.py days`。日付・コミット数・ページの有無と、ページに載っていないコミットが出る。ページが「なし」の日は新しく書く。載っていないコミットがある日は、`collect.py missing YYYY-MM-DD` で一覧を出してそのページに足す（本文の項目と末尾のコミットの一覧、件数の行、`days.js` の件数）
   - この資料だけを変更したコミットも一覧に出る。末尾のコミットの一覧に 1 行で書き、本文の項目にはしない。資料の更新のコミット自身は、その次の更新で載せる。それしかない日はページを作らない
3. **材料を集める**：日ごとに `python3 -I docs/history/tools/collect.py day YYYY-MM-DD`。その日のコミット（メッセージ・変更のファイルの統計）と、その日に閉じた Backlog の項目（本文・完了条件・結果）、その日に作られた項目、コミットが参照する項目が出る。詳しくは `git show` の差分と、`docs/spec/` の該当の節を読む
4. **ページを書く**（サブエージェントに任せるときは `tools/page-brief.md` を指示として渡す）：`pages/_template.html` をコピーして `pages/YYYY-MM-DD.html` にし、下の「書き方」に従って書く。その日に変更がなければページは作らない
5. **一覧に足す**：`python3 -I docs/history/tools/collect.py setday '{"date":"YYYY-MM-DD","title":"…","summary":"…","commits":0,"features":0,"bugs":0,"decisions":0}'` で `assets/days.js` にその日の 1 行を足す（同じ日付があれば置き換える。`areas` は省けばパスから計算する）
6. **全体像を現状に合わせる**：`python3 -I docs/history/tools/collect.py stats` で `assets/stats.js` を書き出す。その日に新しいコンポーネントやプロセスが増えたら `pages/top.html` の図と説明を、機能が入った・変わったなら `pages/features.html`（基準の commit と区分も）を更新する
7. **表示を確認する**：`python3 -m http.server 8765 --bind 127.0.0.1 --directory docs` で配信し、`http://127.0.0.1:8765/history/` を開く（`docs` を配信するのは、実装計画へのリンクも確認するため）。`tools/layout-check.js` を実行して図の文字のはみ出しと重なりがないことを確認する。インデックスの折りたたみ・ページの切り替え・コンソールのエラー・ライトとダークも確認する。終わったら配信を止める
8. **用語を確認する**：確認用のコマンドはない。Skill `plain-it-japanese` の言い換え表に沿って読み直す
9. **main にマージする**：`docs/history/` だけの文書のコミットにする。`git rebase main` のあと `git diff --stat main` の差分が `docs/history/` だけであることを確認し、main の作業ツリーで `git merge --ff-only history`。コミットの題には Backlog の番号を入れる（例「docs: 開発の履歴を更新（#20）」）。製品のコードと仕様は変更しない。push はしない

## 書き方

### 内容

- **事実だけを書く**。git の履歴・Backlog・文書から確認できないことは書かないか、「推定」と明記する
- できていない機能を、できたように書かない。計画は `docs/plan/index.html` へのリンクにとどめる
- 1 日を「追加された機能」「修正されたバグ」「設計の決定」に分ける。該当がない区分は見出しごと省く
  - 追加された機能：課題 → 仕組み → 理由（採らなかった案があればそれも）
  - 修正されたバグ：症状 → 原因 → 修正（再発を防ぐテストがあれば）。原因と修正は必ず図にする（シーケンス図・タイムライン・前後の比較）
  - 設計の決定：論点 → 決定 → 理由。決定の記録は `docs/spec/` と Backlog の結果から取る
- 粒度：エンジニアが仕組みを理解できる程度。型・API・フロー・状態の値・フラグは `code` で具体的に書く。コミットの多い日は重要なものを選んで詳しく書き、細かいもの（テストの整理・用語の修正など）はまとめて 1 件にする
- 各項目に関連の commit（短いハッシュ）・Backlog の番号・仕様の節を `.refs` に添える。ほかの日のページへのリンクは `<a data-day="2026-12-24">` と書く（`page.js` がシェルを切り替えるリンクにする）
- ページの末尾に、その日の全コミットの一覧（ハッシュ・時刻・自分で書いた短い要約）を置く。コミットのメッセージをそのままコピーしない
- 公開リポジトリに入る資料なので、秘密（鍵・トークン・パスワード）、個人のメールアドレス、内部のホスト名やパスを載せない。公開していない文書を材料にしない。ほかのソフトの欠陥には触れない

### 言葉づかい

Skill `plain-it-japanese` に従う。日本の IT エンジニアがふだん使う言葉で書き、定着していない和語の言い換えやその場で作った略語を使わない。画面の作りは Skill `no-ai-slop-ui` に従う。

### 領域と色

図・インデックス・見出しでは、同じ色が同じ領域を指す。領域は `history.config.json` の `areas` で決め、`days.js` の `areas` もこの区分で数える（1 コミットを、重み付きの変更の行数が最も多い領域に数える）。新しい種類のコードが増えたら、そのときに領域を足す。

| キー | 領域 | 主な対象 |
|---|---|---|
| `vm` | VM・ホスト | ホストの機能確認、VM の作成とリセット、Linux の起動、コマンド、`crates/` のそのほか |
| `vcpu` | vCPU | 実行ループ、停止と再開、CPUID、状態の取得と設定 |
| `io` | 装置・構成変更 | 装置への振り分け、全装置の停止、制御スレッド、シリアル |
| `irq` | 割り込み・時計・電源 | IOAPIC、MSI-X、ACPI の表、電源操作、RTC、PM timer、時計の取得と設定、VM Generation ID |
| `pci` | PCI・virtio | 設定空間、BAR の配置、virtqueue、virtio の共通部分、直接割り当ての部品 |
| `disk` | ディスク・NIC | virtio-blk、virtio-net、`--disk` と `--nic` |
| `mem` | メモリ | ゲスト RAM、アドレスマップ、変更したページの記録 |
| `save` | 保存・実行権 | VM の保存と復元の手順、保存データの形式、RAM のファイル、装置の状態の型、実行権の記録 |
| `fw` | ファームウェア | UEFI のファームウェアからの起動、fw_cfg、LPC ブリッジ、SMBIOS、UEFI 変数の保存 |
| `api` | 管理 API・端末 | `--api` のソケット、JSON、`tivisor status` などのコマンド、終了処理、端末の部品 |
| `spec` | 仕様・設計 | `docs/spec/`、`docs/plan/` |
| `base` | 開発基盤・文書 | 上のどれにも入らないもの |

### 図

- 図はインラインの SVG。色は `style.css` と `areas.css` のクラスで付け、`fill` や `stroke` に色の値を直に書かない（ライト・ダークで切り替わらなくなる）
  - 領域の色：`<g class="vcpu">` のようにキーをクラスにした `g` の中で `.tint`（薄い塗りと枠）、`.stroke-c`、`.text-c`、`.fill-c`。バグは `<g class="bugc">`。HTML の要素は `class="c-vcpu"`
  - 線：`.ln`（普通）、`.ln-soft`（補助・点線）、`.ln-bug`（バグの経路）、`.life`（シーケンス図の生存線）
  - 文字：`.t-s`（小さい補助）、`.t-b`（太字）、`.t-mono`（ハッシュ・識別子）
  - 矢印：ページの先頭の defs の `marker-end="url(#ah)"`・`url(#ah-bug)`・`url(#ah-soft)`
- `viewBox` の幅は 760 を基準にする（表示の最大の幅は 860px）。日本語の文字は 13px で 1 字およそ 13 単位の幅を取るので、箱からはみ出さないように字数を数える
- 前後の比較は `.fig-pair` で 2 つの図を並べる
- 図には `role="img"` と `aria-label`、必要なら `figcaption` を付ける

### デザインの考え方

- コンポーネントをレイヤーとして描き、領域ごとの色で区別する。目立たせるのは全体像の構成図と、各ページの先頭の大きな日付と領域の帯の 2 つだけにする
- 領域の色は、実装計画（`docs/plan/index.html`）と同じ系統にする
- 見出しと日付は明朝（Noto Serif CJK JP など）、本文はゴシック、等幅はハッシュと識別子だけ
- 動きは使わない（折りたたみの三角の回転だけ）。キーボードのフォーカスを見えるようにし、狭い画面ではインデックスを上に折りたたむ
