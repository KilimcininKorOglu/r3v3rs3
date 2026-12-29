#!/usr/bin/env python3
"""Writes THIRD_PARTY_LICENSES.txt, the license texts of the third-party code in the releases.

The file holds the crates of the server, the command line client and the WebUI for every release
target, the Rust standard library, musl, and the browser code that the WebUI embeds. The run fails
and names the component when one has no full license text, so a release never ships without it.

Usage: third-party-licenses.py <output file>

A crate without a license text in its package gets one from .github/licenses, see CRATE_TEXTS.
"""

import hashlib
import html
import json
import os
import re
import subprocess
import sys
from pathlib import Path
from typing import NoReturn

ROOT = Path(__file__).resolve().parents[2]
TEXTS = ROOT / ".github" / "licenses"
VENDOR = ROOT / "r3v3rs3-webui" / "assets" / "vendor"

# The targets of release.yml and release-macos.sh, and the target of the WebUI.
TARGETS = [
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "x86_64-pc-windows-msvc",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "wasm32-unknown-unknown",
]

# Crates whose package has no full license text, by name prefix. Each text comes from the source
# repository of the crate. implicit-clone has no text there either; it is "MIT OR Apache-2.0", and
# the text of the Apache License is the same for every project.
CRATE_TEXTS = {
    "alloc-stdlib": "rust-alloc-no-stdlib.txt",
    "asn1-rs-impl": "asn1-rs.txt",
    "dispatch2": "objc2.txt",
    "gloo-": "gloo.txt",
    "governor": "governor.txt",
    "implicit-clone": "Apache-2.0.txt",
    "include_dir": "include_dir.txt",
    "objc2": "objc2.txt",
    "sailfish": "sailfish.txt",
    "yamux": "yamux.txt",
    "yewdux": "yewdux.txt",
    "yew": "yew.txt",
}

# Third-party code that is no crate: the name and the files with its texts.
COMPONENTS = [
    ("Taxy (r3v3rs3 is a fork of it)", [ROOT / "LICENSE"]),
    ("Zig compiler runtime (Linux builds)", [TEXTS / "zig.txt"]),
    ("LLVM libunwind (Linux builds)", [TEXTS / "llvm-libunwind.txt"]),
    ("musl libc (static Linux builds of r3)", [TEXTS / "musl.txt"]),
    ("Ionicons (WebUI icons)", [TEXTS / "ionicons.txt"]),
    ("SweetAlert2 11.26.25 (WebUI)", [VENDOR / "sweetalert2" / "LICENSE"]),
    ("Swagger UI 5.32.6 (API documentation)", [TEXTS / "swagger-ui.txt", TEXTS / "swagger-ui-NOTICE.txt"]),
    ("Tailwind CSS 3.3.5 (WebUI styles)", [TEXTS / "tailwindcss.txt"]),
    ("xterm.js 5.3.0 (WebUI terminal)", [VENDOR / "xterm" / "LICENSE"]),
    ("xterm.js fit addon 0.8.0 (WebUI terminal)", [VENDOR / "xterm" / "LICENSE-fit"]),
]

LICENSE_FILE = re.compile(r"^(li[cs]en[cs]e|copying|copyright|notice|unlicense)", re.IGNORECASE)
SOURCE_FILE = re.compile(r"\.(rs|py|sh|json|toml|html)$", re.IGNORECASE)

# A phrase from the body of each license. A file that only names a license has none of them.
LICENSE_BODIES = [
    "permission is hereby granted, free of charge",
    "permission to use, copy, modify, and",
    "redistribution and use in source and binary forms",
    "terms and conditions for use, reproduction, and distribution",
    "mozilla public license version 2.0",
    "this software is provided 'as-is'",
    "creative commons legal code",
    "this is free and unencumbered software",
    "community data license agreement",
    "boost software license",
]


def fail(message: str) -> NoReturn:
    sys.exit(f"third-party-licenses: {message}")


def run(*command: str) -> str:
    return subprocess.run(command, cwd=ROOT, check=True, stdout=subprocess.PIPE, encoding="utf-8").stdout


def read(path: Path) -> str:
    text = path.read_bytes().decode("utf-8", errors="replace")
    return text.replace("\r\n", "\n").strip("\n\f")


def has_license_body(text: str) -> bool:
    plain = " ".join(text.lower().replace("\u2018", "'").replace("\u2019", "'").split())
    return any(body in plain for body in LICENSE_BODIES)


def shipped_ids(metadata: dict) -> set[str]:
    """The packages that the workspace needs without its dev-dependencies."""
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    found: set[str] = set()
    queue = list(metadata["workspace_members"])
    while queue:
        package = queue.pop()
        if package in found:
            continue
        found.add(package)
        for dep in nodes[package]["deps"]:
            if any(kind["kind"] != "dev" for kind in dep["dep_kinds"]):
                queue.append(dep["pkg"])
    return found


def third_party_crates() -> list[dict]:
    crates: dict[str, dict] = {}
    for target in TARGETS:
        metadata = json.loads(
            run("cargo", "metadata", "--format-version", "1", "--locked", "--all-features", "--filter-platform", target)
        )
        shipped = shipped_ids(metadata)
        for package in metadata["packages"]:
            if package["id"] in shipped and package["source"] is not None:
                crates[package["id"]] = package
    return sorted(crates.values(), key=lambda package: (package["name"], package["version"]))


def package_texts(package: dict) -> list[tuple[str, str]]:
    """The license and notice files of a package, also those of the code that it bundles."""
    root = Path(package["manifest_path"]).parent
    texts = []
    for directory, folders, files in os.walk(root):
        folders.sort()
        in_license_folder = Path(directory).name.lower() in ("licenses", "license")
        for name in sorted(files):
            if (in_license_folder or LICENSE_FILE.match(name)) and not SOURCE_FILE.search(name):
                path = Path(directory) / name
                texts.append((path.relative_to(root).as_posix(), read(path)))
    return texts


def fallback_text(name: str) -> list[tuple[str, str]]:
    for prefix, file in CRATE_TEXTS.items():
        if name.startswith(prefix):
            return [("LICENSE", read(TEXTS / file))]
    return []


def crate_texts(package: dict) -> list[tuple[str, str]]:
    texts = package_texts(package)
    if not any(has_license_body(text) for _, text in texts):
        texts += fallback_text(package["name"])
    return texts


def strip_html(page: str) -> str:
    body = page[page.index("<body>") :]
    text = html.unescape(re.sub(r"<[^>]+>", "", body))
    lines = [line.rstrip() for line in text.splitlines()]
    return re.sub(r"\n{3,}", "\n\n", "\n".join(lines)).strip("\n")


def rust_library() -> tuple[str, list[tuple[str, str]]]:
    """The standard library is part of every binary. Its notices come with the toolchain."""
    docs = Path(run("rustc", "--print", "sysroot").strip()) / "share" / "doc" / "rust"
    notices = strip_html(read(docs / "COPYRIGHT-library.html"))
    texts = [("COPYRIGHT-library", notices)]
    for path in sorted((docs / "licenses").glob("*.txt")):
        if path.stem in notices:
            texts.append((path.name, read(path)))
    version = run("rustc", "--version").split()[1]
    return f"Rust standard library {version}", texts


def collect() -> list[tuple[str, list[tuple[str, str]]]]:
    components = [rust_library()]
    components += [(name, [(path.name, read(path)) for path in paths]) for name, paths in COMPONENTS]
    for package in third_party_crates():
        title = f"{package['name']} {package['version']} ({package['license'] or 'see the text'})"
        components.append((title, crate_texts(package)))
    missing = [name for name, texts in components if not any(has_license_body(text) for _, text in texts)]
    if missing:
        fail("no license text for: " + ", ".join(missing) + ". Add it to .github/licenses and CRATE_TEXTS.")
    return components


def render(components: list[tuple[str, list[tuple[str, str]]]]) -> str:
    """Each text appears once. A component names its texts by number."""
    numbers: dict[str, int] = {}
    bodies: list[str] = []
    listing: list[str] = []
    for name, texts in components:
        listing.append(name)
        for file, text in texts:
            digest = hashlib.sha256(" ".join(text.split()).encode()).hexdigest()
            if digest not in numbers:
                numbers[digest] = len(numbers) + 1
                bodies.append(text)
            listing.append(f"    {file}: text {numbers[digest]}")
    rule = "=" * 80
    parts = [
        "Third-party licenses of r3v3rs3",
        "",
        "The releases of r3v3rs3 contain the components below. Each one names its license texts,",
        "which follow the list by number.",
        "",
        *listing,
    ]
    for number, text in enumerate(bodies, start=1):
        parts += ["", rule, f"Text {number}", rule, "", text]
    return "\n".join(parts) + "\n"


def main() -> None:
    if len(sys.argv) != 2:
        fail("usage: third-party-licenses.py <output file>")
    output = Path(sys.argv[1])
    components = collect()
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(render(components), encoding="utf-8", newline="\n")
    print(f"wrote {output}: {len(components)} components")


if __name__ == "__main__":
    main()
