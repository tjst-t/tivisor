// 日ごとのページの一覧。左のインデックスと各ページの前後のリンクはここから作る。
// 1 日 1 件。date（設定のタイムゾーンの日付）、title（その日の見出し、20 字前後）、summary（要点、60 字前後）、
// commits（その日のコミット数）、areas（領域ごとのコミット数。キーは history.config.json の areas）、
// features・bugs・decisions（ページに載せた件数）。並びは問わない（表示のときに並べ替える）。
// 行は collect.py setday で足す・置き換える（1 行に 1 件の JSON の形を保つ）。
window.HISTORY_DAYS = [
  {"date": "2026-12-24", "title": "最初の公開と Linux の起動", "summary": "仕様書と最初のコードを公開。割り込み、複数の vCPU、PCI、virtio-rng まで進み、tivisor run で Linux を起動できる。", "commits": 53, "areas": {"vcpu": 4, "spec": 20, "base": 2, "mem": 4, "vm": 7, "irq": 6, "pci": 9, "io": 1}, "features": 14, "bugs": 5, "decisions": 7},
  {"date": "2026-12-25", "title": "ディスクとネットワーク、保存の部品", "summary": "tivisor run でディスクと NIC が使える。VM の保存と復元の部品を作り、最初の公開版の範囲と隔離の設計を決めた。", "commits": 121, "areas": {"base": 5, "spec": 16, "vm": 33, "pci": 21, "vcpu": 12, "irq": 16, "disk": 6, "save": 8, "api": 3, "mem": 1}, "features": 17, "bugs": 6, "decisions": 7},
  {"date": "2026-12-26", "title": "UEFI からの起動と管理 API の操作", "summary": "UEFI でクラウドイメージが起動し、動いている VM を API で操作できる。プロセス全体を隔離し、保存と復元もつながった。", "commits": 103, "areas": {"spec": 13, "base": 6, "fw": 8, "disk": 8, "mem": 2, "vcpu": 7, "vm": 23, "irq": 8, "save": 7, "api": 16, "pci": 2, "io": 3}, "features": 16, "bugs": 11, "decisions": 2},
  {"date": "2026-12-27", "title": "保存と復元のコマンドとコンソール", "summary": "tivisor save と restore で VM を保存して続けられる。二重の起動を断る記録、シリアルコンソール、systemd の設定例もできた。", "commits": 76, "areas": {"base": 3, "irq": 11, "api": 23, "io": 1, "vm": 15, "disk": 9, "fw": 2, "save": 11, "vcpu": 1}, "features": 13, "bugs": 9, "decisions": 1},
  {"date": "2026-12-28", "title": "容量不足での停止と公開の準備", "summary": "ホストが書き込めないときに VM を止めて待てる。保存データの案内の誤りを直し、公開の準備と、直接割り当て、UEFI 変数の設計を進めた。", "commits": 71, "areas": {"base": 8, "save": 16, "api": 6, "vm": 15, "disk": 8, "spec": 14, "pci": 3, "mem": 1}, "features": 11, "bugs": 8, "decisions": 4},
  {"date": "2026-12-29", "title": "UEFI 変数の保存と装置ごとのスレッド", "summary": "UEFI 変数が残る VM を試験段階で起動できる。忙しい装置がほかを待たせなくなり、記録を書けないときの案内を直した。", "commits": 54, "areas": {"base": 2, "vm": 7, "spec": 3, "save": 12, "pci": 6, "fw": 20, "disk": 3, "api": 1}, "features": 8, "bugs": 7, "decisions": 0},
  {"date": "2026-12-30", "title": "v0.1.0 の公開", "summary": "最初のバージョンを公開し、保存した VM を次の系列でも復元できると約束した。その後、UEFI 変数を保存する VM の保存と復元、VMM を別のユーザーで起動するプログラムが入った。", "commits": 52, "areas": {"base": 9, "save": 12, "fw": 8, "spec": 7, "vm": 13, "api": 1, "pci": 2}, "features": 7, "bugs": 8, "decisions": 2},
  {"date": "2026-12-31", "title": "別のユーザーでの起動とホットプラグの土台", "summary": "VMM と変数の処理を別々のユーザーで起動でき、systemd のサービスでも動かせる。RAM を予約済みのヒュージページに置ける。動作中に装置を足す仕組みは、ゲストへの通知と片付けまで進んだ。", "commits": 40, "areas": {"base": 3, "api": 4, "fw": 6, "vm": 9, "pci": 9, "spec": 1, "save": 2, "mem": 5, "io": 1}, "features": 8, "bugs": 8, "decisions": 1},
  {"date": "2027-01-01", "title": "変数の処理の起動し直しと強制の取り外し", "summary": "UEFI 変数の処理が故障しても、リセットで続けられる。動作中に装置を外す仕組みは、ゲストが応じない場合まで進んだ。時計を進める復元で kvm-clock が戻る不具合も直した。", "commits": 44, "areas": {"base": 5, "api": 1, "pci": 10, "fw": 14, "vm": 5, "disk": 1, "save": 4, "spec": 1, "irq": 3}, "features": 5, "bugs": 3, "decisions": 1}
];
