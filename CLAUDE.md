# TiVisor 開発の決まり

TiVisor は、x86 の IaaS 向けの、セキュアで軽量な VMM です。KVM の上に Rust で実装し、Apache-2.0 で公開します。読み方は `README.md`、仕様は `docs/spec/` にあります。

開発は Skill `orchestrated-dev` に従います。Base Thread が指揮し、実装は Fork Thread が 1 つの Backlog の項目を担当します。人は方向を決めて結果を読みます。

## Project ごとに決めること

| 項目 | 値 |
|---|---|
| 仕様のマスター | `docs/spec/`（`00-scope`、`01-vm-execution`、`02-management-api`、`03-firmware-boot`） |
| 作業場所 | Fork ごとに `.worktrees/<名前>` とブランチ `<名前>`（英小文字と数字）。main の作業ツリーは Base と人のもの |
| マージ前のテスト | `cargo test`、`cargo clippy --all-targets -- -D warnings`、`cargo fmt --check`、`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps`、用語の確認。1 つでも失敗したらマージしない。作業ツリーごとに一度、先に `scripts/fetch-test-kernel.sh` で Linux の起動テスト用のカーネルを取得する（取得していないと起動テストは失敗する。このスクリプトを変えたコミットを取り込んだら、もう一度実行する）。UEFI のファームウェアの像を使うテストには、`scripts/build-firmware.sh` で `.tmp/firmware/OVMF.fd` を作る（数分かかる。ほかの作業ツリーで作った同じ像をコピーしてもよい）。このスクリプトを変えたコミットを取り込んだら、もう一度実行する。像が正しければ、すぐに `already present` と表示する。像がないとき、像を使うテストは、このスクリプトの実行を示して失敗させる。飛ばして成功にしない。ホットプラグのテストには、`busybox-static` と `acpica-tools`（`acpiexec`）のパッケージも要る。ないと、一部のテストは何も確かめずに成功する（`docs/testing.md`）。`virtio/net` か tap の処理（`src/nic.rs` を含む）を変えたら、`scripts/tap-tests.sh` も実行する（ユーザー名前空間を使えないホストでは、一時的なネットワーク名前空間を作るために sudo を使う）。`cargo` が見つからなければ、先に `. "$HOME/.cargo/env"` を実行する（Rust は rustup で入れ、バージョンは `rust-toolchain.toml` で固定） |
| マージ後のテスト | Base が 1 日 1 回まで、全体のテスト（実機 KVM を使う統合テストを含む）を実行する。長いテストは `scripts/long-tests.sh` で実行する（約 2 時間。負荷が高いと数時間）。通ればタグ `ci-pass-<日付>`、失敗したら原因のコミットを revert |
| 同時に動かす数 | 作業中の Fork は常設を除いて 3 つまで |
| 用語 | Skill `plain-it-japanese` を既定にする。TiVisor の用語はこの表に足す |
| 常設の Fork | 「開発の履歴」（`docs/history/` の毎日の更新） |
| 資料 | `docs/history/`、毎日 23:55（Asia/Tokyo）に更新 |

## コミットとアカウント

- コミットの author は、リポジトリの git config に設定した author を使う。GitHub とのやり取りも `@tjst-t` のアカウントで行う。
- コミットの題に Backlog の番号を入れる（例：`vcpu: 最小の実行ループ（#12）`）。
- マージは早送り（`git merge --ff-only`）で 1 つずつ。main の履歴は書き換えない。
- GitHub の remote 名は `github`。push するのは `main` だけで、Base がマージ後に差分を確認してから行う。Fork は push しない。

## 公開しないもの

`.gitignore` 済み。リポジトリに入れない。

- 内部資料は `.gitignore` のとおり公開しない。
- `.tmp/`、`.banto/`。

秘密（鍵・トークン・パスワード）と個人のメールアドレスを、コードにも文書にも入れません。

## 言語と前提

- 実装は Rust。KVM 呼び出しの汎用ライブラリは `kvm-bindings` と `kvm-ioctls` だけを使う。
- ホストは Linux 6.12 以上。対象ゲストは `docs/spec/00-scope.md` のとおり。
- ライセンスは Apache-2.0。
- ほかのプログラムと共有する部品は `crates/tivisor-common` に置く（外部の依存は `libc` だけ）。システムコールの一覧を変えたら、`crates/tivisor/tests/common/lists.txt` も直す。`Allowed::common` に、1 つのプログラムだけに要る呼び出しを足さない（隔離の設計の 2.5）。
- 保存データの形式か、ゲストから見える表を変えると、`a_change_of_the_format_is_noticed` が失敗する。記録を書き直す前に、版を上げるかを 04-saved-state.md の 1.3 で決める。リリースの版の名前が付いた `tests/saved_formats/` の中は書き直さない。名前の変更はテストの `RENAMED` に、廃止した機種は `REMOVED_MACHINES` に書く。リリースした後は、テスト用の例の値と、仮のホストの値（`cpuid.rs` の `HOST` と `OLD_HOST`）も変えない。
- テストで、固定の時間だけ待って「相手が次の状態に入った」と仮定しない。状態、回数、製品だけが出すメッセージを待つ。固定の時間を使うのは、起きないことの確認と、時間そのものを調べるテストだけ（`docs/testing.md` の「Waiting in tests」）
- UEFI 変数の保存先（`crates/tivisor-variables` の `store.rs` と `directory.rs`）を変えたら、`scripts/long-tests.sh variables` と、`docs/testing.md` の停電の試験も実行する。
- `crates/tivisor-launch` は root で動く。短く保ち、依存を増やさない。子プロセスは装置を開くより先に起動し、VM のユーザーが変えられる場所を root で開かない（05-isolation/03-launcher.md の 3.1）。変えたら、`docs/testing.md` にある `tivisor-launch` の root のテストもすべて実行する。普通の `cargo test` では `NOT TESTED` になる。
- 変数の処理が使う UEFI の結果の値は、`crates/tivisor-variables/src/results.rs` だけに書き、07-variable-interface.md の 3.5 の表と一緒に変える。制限の後に使うシステムコールを足したら、`the_calls_of_the_process_are_known` も直す。親プロセス `keep` の一覧は `serve` の一覧を含むので、`the_calls_of_the_parent_are_known` も直す。`keep` にスレッドを作らず、保存先のファイルと変数の要求を読ませない（05-isolation/03-launcher.md の 6.1）。ゲストの変数の名前と値は、標準エラーにも、VMM への文にも出さない。
- 製品のスレッドは `seccomp::spawn` か `seccomp::start` で作り、使うシステムコールの一覧を渡す（D-41）。標準ライブラリや `libc` の関数で作ると clippy がエラーにする。例外は、理由を書いた `expect` で示す。
- 起動の後（VM の作成とリセットを含む）に使うシステムコールや `ioctl` を足すときは、`isolation.rs` のプロセス全体の一覧にも足す。忘れると、デバッグ版ではスレッドの作成がパニックになるか、プロセスが SIGSYS（終了コード 159）で終わる。起動の後にファイルを開く処理は作れない（隔離の設計の 2 章）。

## 事故から足した決まり

- remote を `origin` という名前で登録すると、作業管理用のブランチが自動で push される。`origin` は作らず、push の後に `git ls-remote github` で `main` だけがあることを確認する。
