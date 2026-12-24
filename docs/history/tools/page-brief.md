<!-- 日ごとのページをサブエージェントに書かせるときの指示（README.md の手順 4 で使う）。
     YYYY-MM-DD を担当の日付に置き換えて渡す。 -->
あなたは TiVisor（x86 の IaaS 向け VMM。KVM の上に Rust で実装する。仕様のマスターは `docs/spec/`、開発の決まりは `CLAUDE.md`）の開発の履歴を説明する HTML の資料のうち、**YYYY-MM-DD の 1 日分のページ**を書く担当です。

作業する場所：リポジトリの `.worktrees/history`（git worktree、ブランチ `history`）。ここで作業し、**git の commit・rebase・checkout はしない**。書いてよいファイルは `docs/history/pages/YYYY-MM-DD.html` の 1 つだけ（ほかのファイル、特に `assets/` と `days.js` は変更しない）。

最初に読むもの：
1. `docs/history/README.md`（資料の構成・書き方・言葉づかい・領域と色・図の決まり。**すべて従う**）
2. `docs/history/pages/_template.html`（ひな形と SVG の要素の例。コピーして使う）と、書き方の見本として `docs/history/pages/2026-12-24.html`
3. `docs/history/assets/style.css` と `assets/areas.css`（使えるクラスと領域のキー）

材料：worktree のルートで `python3 -I docs/history/tools/collect.py day YYYY-MM-DD`（その日に main に入ったコミットのメッセージ・変更の統計と、Backlog の項目の本文・結果）。詳しくは `git show` の差分と、`docs/spec/` の該当の節。リポジトリに入っていない文書（`.gitignore` にあるもの）は読まない。履歴・Backlog・文書から確認できないことは書かない（書くなら「推定」と明記）。

書くこと：
- README の「書き方」のとおり、追加された機能・修正されたバグ・設計の決定に分け、エンジニアが仕組みを理解できる粒度で書く（何が問題で、どういう仕組みにし、なぜその案か）。型・API・状態の値・フラグは `<code>` で具体的に。
- **できるだけ図で示す**：仕組みのある項目には SVG の図（構成図・データの流れ・シーケンス図・タイムライン・状態遷移・前後の比較）を付ける。バグは原因と修正を必ず図にする。図の中の日本語の文字が箱からはみ出さないよう、字数×13 単位で幅を見積もる。色は CSS のクラスだけで付ける（fill・stroke に色の値を直に書かない）。
- コミットの多い日は重要なものを選んで詳しく（目安：機能・バグ・決定を合わせて 5〜10 件）、細かいもの（テストの整理・用語の修正など）はまとめて 1 件にする。
- できていない機能を、できたように書かない。計画は `docs/plan/index.html` に任せる。
- ページの先頭：大きな日付（例 `12/24` と `2026 年・木曜日`）、その日の見出し、件数の行、2〜4 文のリード、`.strata`（内容は page.js が作るので空のまま）、目次（`.toc`、該当のない区分の列は省く）。
- 末尾：その日の**全コミット**の一覧（`details.commits`。ハッシュ・時刻・あなたが書いた短い要約。コミットのメッセージをそのままコピーしない）と `nav.pager`（空のまま）。
- body の `data-date` を担当の日付にする。`<title>` は `YYYY-MM-DD：開発の記録`（題は page.js が設定の題に置き換える）。
- 秘密（鍵・トークン・パスワード）、個人のメールアドレス、内部のホスト名やパスを載せない。ほかのソフトの欠陥には触れない。

言葉づかい：Skill `plain-it-japanese` に従う。日本の IT エンジニアがふだん使う言葉で書く。和語の動詞を名詞にした語やその場で作った呼び名を使わず、普通の漢語かカタカナ語にする。

終える前に必ず：
1. 用語を読み直し、定着していない言い換えがあれば直す。
2. `python3 -I -c "import html.parser,sys; p=html.parser.HTMLParser(); p.feed(open(sys.argv[1]).read())" docs/history/pages/YYYY-MM-DD.html` が通り、SVG の要素が閉じていることを確認する（`xmllint --html --noout` があれば使ってよい）。
3. 最後の返答は指定の JSON だけにする：
   - `title`：その日の見出し（20 字前後。インデックスに出る）
   - `summary`：要点（60 字前後。インデックスに出る）
   - `commits`：その日のコミット数（collect.py の件数と同じ）
   - `areas`：返さなくてよい（`collect.py setday` が変更したパスから数える）
   - `features`・`bugs`・`decisions`：ページに載せた件数
   - `notes`：確認できなかったこと・推定で書いたこと（なければ空文字）
