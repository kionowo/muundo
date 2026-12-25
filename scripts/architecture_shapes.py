#!/usr/bin/env python3
"""Sixteen ways of writing one forbidden dependency, and what the check saw.

    scripts/architecture_shapes.py <muundo binary> core/tests/fixtures/architecture/shop

Each shape is written into a fresh copy of the reference shop as
`shop/web/mut.py`, a dependency of `web` on `store`, which `shop.toml`
forbids. The copy is analysed with `--boundary-contracts` and checked; a
shape is `violated` when the rule lists evidence in `mut.py`, `possible`
when only an unplaced call there may cross, `MISSED` otherwise. Nothing is
executed: muundo reads the copy, it does not run it.

The October 17 result is in docs/MEASUREMENTS.md.
"""
import json, os, shutil, subprocess, sys, tempfile

MUUNDO, FIXTURE = sys.argv[1], sys.argv[2]

# Added to the store, so shapes that need a class have one.
STORE_EXTRA = '''

class Repo:
    def fetch_all(self):
        return "SELECT id FROM orders"
'''

SHAPES = {
    "from-import at top": "from shop.api.store.orders import load_orders\n\n\ndef f():\n    return load_orders()\n",
    "from-import in the function": "def f():\n    from shop.api.store.orders import load_orders\n\n    return load_orders()\n",
    "import as alias": "import shop.api.store.orders as o\n\n\ndef f():\n    return o.load_orders()\n",
    "import dotted, called dotted": "import shop.api.store.orders\n\n\ndef f():\n    return shop.api.store.orders.load_orders()\n",
    "from package import module": "from shop.api.store import orders\n\n\ndef f():\n    return orders.load_orders()\n",
    "relative import": "from ..api.store.orders import load_orders\n\n\ndef f():\n    return load_orders()\n",
    "function aliased": "from shop.api.store.orders import load_orders as lo\n\n\ndef f():\n    return lo()\n",
    "class constructed, method called": "from shop.api.store.orders import Repo\n\n\ndef f():\n    return Repo().fetch_all()\n",
    "instance in a local": "from shop.api.store.orders import Repo\n\n\ndef f():\n    repo = Repo()\n    return repo.fetch_all()\n",
    "instance passed in, annotated": "from shop.api.store.orders import Repo\n\n\ndef f(repo: Repo):\n    return repo.fetch_all()\n",
    "instance passed in, untyped": "def f(repo):\n    return repo.fetch_all()\n",
    "import guarded by try": "try:\n    from shop.api.store.orders import load_orders\nexcept ImportError:\n    load_orders = None\n\n\ndef f():\n    return load_orders()\n",
    "star import": "from shop.api.store.orders import *\n\n\ndef f():\n    return load_orders()\n",
    "type-checking import only": "from typing import TYPE_CHECKING\n\nif TYPE_CHECKING:\n    from shop.api.store.orders import Repo\n\n\ndef f(repo: \"Repo\"):\n    return repo\n",
    "importlib at run time": "import importlib\n\n\ndef f():\n    return importlib.import_module(\"shop.api.store.orders\").load_orders()\n",
    "function looked up by getattr": "import shop.api.store.orders as o\n\n\ndef f():\n    return getattr(o, \"load_orders\")()\n",
}

rows = []
for name, body in SHAPES.items():
    tmp = tempfile.mkdtemp(prefix="muundo-mutate-", dir=os.environ.get("TMPDIR_FOR_MUTATIONS"))
    try:
        shutil.copytree(os.path.join(FIXTURE, "shop"), os.path.join(tmp, "shop"))
        with open(os.path.join(tmp, "shop/api/store/orders.py"), "a", encoding="utf-8") as f:
            f.write(STORE_EXTRA)
        with open(os.path.join(tmp, "shop/web/mut.py"), "w", encoding="utf-8") as f:
            f.write('"""One injected dependency."""\n' + body)
        report = os.path.join(tmp, "report.json")
        with open(report, "wb") as out:
            subprocess.run([MUUNDO, "--no-parse-cache", "analyze", "-r", tmp, "--boundary-contracts", "-o", "compact"], stdout=out, stderr=subprocess.DEVNULL, check=True)
        res = subprocess.run([MUUNDO, "architecture", "--report", report, "--declared", os.path.join(FIXTURE, "shop.toml")], capture_output=True, text=True)
        data = json.loads(res.stdout)["data"]
        rule = next(r for r in data["rules"] if r["to"] == "store")
        mine = [e for e in rule["violations"] if e["file"] == "shop/web/mut.py"]
        poss = [e for e in rule["possible"] if e["file"] == "shop/web/mut.py"]
        kinds = sorted({e["kind"] for e in mine})
        verdict = "violated" if mine else ("possible" if poss else "MISSED")
        rows.append((name, verdict, ",".join(kinds), len(poss)))
    finally:
        shutil.rmtree(tmp, ignore_errors=True)

w = max(len(r[0]) for r in rows)
for name, verdict, kinds, poss in rows:
    print(f"{name:<{w}}  {verdict:<9} {kinds:<12} possible={poss}")
