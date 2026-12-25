# VM の起動と実行

QEMU v11.2.0、Cloud Hypervisor v55.0、Firecracker v1.19.0 を解析し、新しい VMM である TiVisor の仕様と設計案にまとめたもの。

| 文書 | 内容 | 状態 |
|---|---|---|
| [01-behavior.md](01-behavior.md) | 満たすべき動作 | 読解による。実機での確認は一部だけ |
| [02-classification.md](02-classification.md) | 機能ごとの分類（A 本質、B 外部との約束、C 運用要件、D 実装の都合）と採否 | 採否は提案 |
| [03-design.md](03-design.md) | 前提になる決定、設計の選択肢、推奨案、試作の項目 | 提案 |
| [04-saved-state.md](04-saved-state.md) | 保存データの形式 | 実装に合わせて書いている。装置と vCPU の状態は未記載 |
| [05-host-kernels.md](05-host-kernels.md) | 動作を確かめたホストのカーネルと、テストの結果 | 6.12 と 6.18 は入れ子の VM だけで確認 |

製品全体の範囲は [00-scope.md](../00-scope.md) にある。

仕様書と設計案はレビューの指摘を反映している。反映した後の再レビューは行っていない。

既存 VMM のソースを読む担当と、仕様書と設計案を書く担当を分けた。どの文書にもソースコードは引用していない。
