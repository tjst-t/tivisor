// collect.py config が history.config.json から書き出す。手で編集しない
window.HISTORY_CONFIG = {
 "title": "TiVisor 開発の記録",
 "project": "TiVisor",
 "timezone": "Asia/Tokyo",
 "areas": [
  {
   "key": "vm",
   "name": "VM・ホスト"
  },
  {
   "key": "vcpu",
   "name": "vCPU"
  },
  {
   "key": "io",
   "name": "装置・構成変更"
  },
  {
   "key": "irq",
   "name": "割り込み・時計・電源"
  },
  {
   "key": "pci",
   "name": "PCI・virtio"
  },
  {
   "key": "disk",
   "name": "ディスク・NIC"
  },
  {
   "key": "mem",
   "name": "メモリ"
  },
  {
   "key": "save",
   "name": "保存・実行権"
  },
  {
   "key": "fw",
   "name": "ファームウェア"
  },
  {
   "key": "api",
   "name": "管理 API・端末"
  },
  {
   "key": "spec",
   "name": "仕様・設計"
  },
  {
   "key": "base",
   "name": "開発基盤・文書"
  }
 ],
 "lines": [
  {
   "key": "rust",
   "name": "Rust（src）"
  },
  {
   "key": "rustTest",
   "name": "Rust（tests）"
  },
  {
   "key": "doc",
   "name": "文書"
  }
 ],
 "counts": [
  {
   "key": "modules",
   "name": "Rust のソースファイル"
  }
 ],
 "commands": [
  {
   "key": "tests",
   "name": "テスト関数"
  }
 ],
 "tags": [
  {
   "key": "ci",
   "name": "全体のテストの成功"
  }
 ],
 "trend": [
  {
   "title": "日ごとのコミット",
   "kind": "bar",
   "keys": [
    "commits"
   ]
  },
  {
   "title": "Rust の行数",
   "kind": "line",
   "keys": [
    "rust",
    "rustTest"
   ],
   "names": [
    "src",
    "tests"
   ]
  },
  {
   "title": "Backlog の完了（累計）",
   "kind": "step",
   "keys": [
    "backlogDone"
   ]
  }
 ]
};
