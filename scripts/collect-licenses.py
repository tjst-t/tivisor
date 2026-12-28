#!/usr/bin/env python3
"""Copies the licenses of the crates that the program contains. scripts/build-release.sh uses this.

Reads the output of `cargo metadata`. The argument is a directory, which this creates. It gets a file
README with a list, and one directory for each crate. This fails if a crate has a license that is
not in the list below, or no text of its license: somebody then has to decide what to do.
"""

import json
import pathlib
import shutil
import sys

# As the crates write them. All of these allow a program under Apache-2.0, if it comes with the texts.
KNOWN = {
    "Apache-2.0",
    "Apache-2.0 OR MIT",
    "BSD-3-Clause",
    "MIT OR Apache-2.0",
    "MIT/Apache-2.0",
}
NAMES = ("license", "licence", "copying", "copyright", "notice", "third-party", "third_party", "thirdparty")

metadata = json.load(sys.stdin)
packages = {package["id"]: package for package in metadata["packages"]}
nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}

# What the program needs, without what is only for the tests or for building.
found = set()
waiting = [id for id in metadata["workspace_members"] if packages[id]["name"] == "tivisor"]
while waiting:
    id = waiting.pop()
    if id not in found:
        found.add(id)
        for dependency in nodes[id]["deps"]:
            if any(kind["kind"] is None for kind in dependency["dep_kinds"]):
                waiting.append(dependency["pkg"])

target = pathlib.Path(sys.argv[1])
target.mkdir()
lines = [
    "TiVisor has the license Apache-2.0, see ../LICENSE. The program also contains the standard",
    "library of Rust, see rust-standard-library.html, and these crates:",
    "",
]
# The others in this workspace are parts of TiVisor.
crates = [packages[id] for id in found if id not in metadata["workspace_members"]]
for package in sorted(crates, key=lambda package: (package["name"], package["version"])):
    name = f"{package['name']}-{package['version']}"
    if package["license"] not in KNOWN:
        sys.exit(f"error: the license of {name} is new: {package['license']}")
    source = pathlib.Path(package["manifest_path"]).parent
    texts = [file for file in sorted(source.iterdir()) if file.name.lower().startswith(NAMES)]
    if not texts:
        sys.exit(f"error: {name} has no text of its license")
    (target / name).mkdir()
    for text in texts:
        shutil.copyfile(text, target / name / text.name)
    lines.append(f"{name}: {package['license']}, {package['repository']}")
(target / "README").write_text("\n".join(lines) + "\n")
