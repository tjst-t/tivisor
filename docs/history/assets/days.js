// 日ごとのページの一覧。左のインデックスと各ページの前後のリンクはここから作る。
// 1 日 1 件。date（設定のタイムゾーンの日付）、title（その日の見出し、20 字前後）、summary（要点、60 字前後）、
// commits（その日のコミット数）、areas（領域ごとのコミット数。キーは history.config.json の areas）、
// features・bugs・decisions（ページに載せた件数）。並びは問わない（表示のときに並べ替える）。
// 行は collect.py setday で足す・置き換える（1 行に 1 件の JSON の形を保つ）。
window.HISTORY_DAYS = [
  {"date": "2026-12-24", "title": "最初の公開と Linux の起動", "summary": "仕様書と最初のコードを公開。割り込み、複数の vCPU、PCI、virtio-rng まで進み、tivisor run で Linux を起動できる。", "commits": 53, "areas": {"vcpu": 4, "spec": 20, "base": 2, "mem": 4, "vm": 7, "irq": 6, "pci": 9, "io": 1}, "features": 14, "bugs": 5, "decisions": 7},
  {"date": "2026-12-25", "title": "ディスクとネットワーク、保存の部品", "summary": "tivisor run でディスクと NIC が使える。VM の保存と復元の部品を作り、最初の公開版の範囲と隔離の設計を決めた。", "commits": 121, "areas": {"base": 5, "spec": 16, "vm": 33, "pci": 21, "vcpu": 12, "irq": 16, "disk": 6, "save": 8, "api": 3, "mem": 1}, "features": 17, "bugs": 6, "decisions": 7},
  {"date": "2026-12-26", "title": "UEFI からの起動と管理 API の操作", "summary": "UEFI でクラウドイメージが起動し、動いている VM を API で操作できる。プロセス全体を隔離し、保存と復元もつながった。", "commits": 93, "areas": {"spec": 11, "base": 6, "fw": 8, "disk": 8, "mem": 2, "vcpu": 7, "vm": 19, "irq": 6, "save": 6, "api": 15, "pci": 2, "io": 3}, "features": 14, "bugs": 9, "decisions": 2}
];
