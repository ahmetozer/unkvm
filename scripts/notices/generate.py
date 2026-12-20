#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Ahmet OZER

"""Regenerate THIRD-PARTY-NOTICES (run through `make notices`).

Sources:
- Rust crates: `cargo about generate --format json` with scripts/notices/about.toml (release
  targets, default features, no build or dev dependencies). Licence texts come from the crate
  sources; identical texts are printed once, with each crate's copyright lines kept in the
  crate list.
- C code built into the binary: licence files read from the vendored sources of the -sys
  crates (cargo registry) and from zig's lib directory (musl, libunwind, compiler_rt).
  Needs zig (ZIG_DIR, default ~/toolchains/zig).
- Web UI (web/dist): the npm packages Vite bundles into it, read from web/node_modules
  (run `npm ci` in web/ first). Only svelte and clsx end up in the bundle.
- Hand-written parts: kvmd.txt, libjpeg-turbo.txt, libvpx.txt (this directory; libvpx's
  LICENSE, PATENTS and x86inc LICENSE copied from the pinned release, see crates/vpx-sys).

`generate.py --check` exits non-zero when THIRD-PARTY-NOTICES is out of date.
"""

import json
import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HERE = ROOT / "scripts" / "notices"
OUT = ROOT / "THIRD-PARTY-NOTICES"
ZIG_LIB = Path(os.environ.get("ZIG_DIR", Path.home() / "toolchains" / "zig")) / "lib"

# -sys crates whose bundled C/C++ library gets its own section below; cargo-about's scan of
# their vendored source trees (per-file headers) is replaced by that section.
# Value: (section name, licence of the crate's own Rust code when it differs from the C
# library's, printed with the common text of that licence in part 5).
NATIVE = {
    "turbojpeg-sys": ("libjpeg-turbo", "MIT"),
    "opusic-sys": ("libopus", None),
    "aws-lc-sys": ("AWS-LC", None),
}

COPYRIGHT_RE = re.compile(r"^\s*(?:[/*;#]+\s*)?(?:Copyright(?:\s|$)|\([cC]\)\s*\d|©)")
# Placeholders in licence templates (cargo-about falls back to the SPDX text when a crate ships
# no licence file). "<year> <owner>" lines are dropped; Apache's "[yyyy]" appendix line stays.
TEMPLATE_RE = re.compile(r"<(?:year|owner|copyright holders)>|\[yyyy\]|\[name of copyright owner\]", re.I)
ANGLE_TEMPLATE_RE = re.compile(r"<(?:year|owner|copyright holders)>", re.I)
TITLE_RE = re.compile(r"^\s*(?:The\s+)?MIT License(?:\s+\(MIT\))?\s*$", re.I | re.M)


def die(msg):
    sys.exit(f"generate.py: {msg}")


def read(path):
    p = Path(path)
    if not p.is_file():
        die(f"missing {p}")
    return p.read_text(encoding="utf-8")


def heading(title, ch="-"):
    return f"{title}\n{ch * len(title)}\n"


def cargo_about():
    subprocess.run(["cargo", "fetch", "--locked"], cwd=ROOT, check=True)
    # --offline: licence texts only from the crate sources, no ClearlyDefined lookups.
    cmd = ["cargo", "about", "generate", "--format", "json", "--locked", "--offline", "--fail",
           "-c", str(HERE / "about.toml"), "-m", str(ROOT / "Cargo.toml")]
    r = subprocess.run(cmd, capture_output=True, text=True, cwd=ROOT)
    if r.returncode != 0:
        sys.stderr.write(r.stderr)
        die("cargo about failed (install: cargo install --locked cargo-about --features cli)")
    return json.loads(r.stdout)


def crate_dirs():
    r = subprocess.run(["cargo", "metadata", "--format-version", "1", "--locked"],
                       capture_output=True, text=True, cwd=ROOT, check=True)
    return {(p["name"], p["version"]): Path(p["manifest_path"]).parent
            for p in json.loads(r.stdout)["packages"]}


def copyright_lines(text):
    out = []
    for line in text.splitlines():
        if COPYRIGHT_RE.match(line) and not TEMPLATE_RE.search(line):
            line = re.sub(r"^\s*[/*;#]+\s*", "", line).strip()
            if line not in out:
                out.append(line)
    return out


def strip_copyright(text):
    """The licence text without its copyright lines (they are listed per crate)."""
    lines = [l for l in text.splitlines()
             if not (COPYRIGHT_RE.match(l) and not TEMPLATE_RE.search(l))
             and not ANGLE_TEMPLATE_RE.search(l)]
    return re.sub(r"\n{3,}", "\n\n", "\n".join(lines)).strip("\n") + "\n"


def norm(text):
    """Grouping key: same words, ignoring layout and an "MIT License" title line."""
    return " ".join(TITLE_RE.sub("", text).split())


def define(path, name):
    m = re.search(rf"#\s*define\s+{name}\s+\(?\"?([^\")\s]+)", read(path))
    if not m:
        die(f"{name} not found in {path}")
    return m.group(1)


def rust_section(about, dirs):
    crates = {}
    for c in about["crates"]:
        p = c["package"]
        crates[(p["name"], p["version"])] = {
            "pkg": p, "expr": c["license"], "ids": [], "texts": [], "copyright": [],
        }
    for lic in about["licenses"]:
        for u in lic["used_by"]:
            p = u["crate"]
            e = crates[(p["name"], p["version"])]
            if lic["id"] not in e["ids"]:
                e["ids"].append(lic["id"])
            e["texts"].append((lic["id"], lic["text"]))

    groups = {}  # (id, normalised text) -> {"id", "text", "crates"}
    for key in sorted(crates, key=lambda k: (k[0].lower(), k[1])):
        e = crates[key]
        name, version = key
        if name in NATIVE:
            # cargo-about scanned the vendored C sources; the crate's licence file is the C
            # library's (part 2), except where NATIVE names another licence for the Rust code.
            e["native"], own = NATIVE[name]
            e["ids"] = [own] if own else []
            texts = []
        else:
            texts = e["texts"]
        for lid, text in texts:
            e["copyright"] += [l for l in copyright_lines(text) if l not in e["copyright"]]
            body = strip_copyright(text)
            g = groups.setdefault((lid, norm(body)), {"id": lid, "text": body, "crates": []})
            if key not in g["crates"]:
                g["crates"].append(key)
        e["groups"] = [k for k, g in groups.items() if key in g["crates"]]

    # Native crates whose Rust code has its own licence: the most used text of that licence.
    for key, e in crates.items():
        if e.get("native") and e["ids"]:
            gk = max((k for k in groups if k[0] == e["ids"][0]), key=lambda k: len(groups[k]["crates"]))
            groups[gk]["crates"].append(key)
            e["groups"] = [gk]

    # Number the texts in order of first use.
    order = {}
    for key in sorted(crates, key=lambda k: (k[0].lower(), k[1])):
        for gk in crates[key]["groups"]:
            order.setdefault(gk, len(order) + 1)

    out = []
    out.append(heading(f"4. Rust crates ({len(crates)})", "="))
    out.append(
        "Crates compiled into the release binaries (default features, all release targets).\n"
        "Where a crate offers a choice (\"A OR B\"), unkvm uses the first licence named after\n"
        "\"used:\". Licence texts are in part 5, referred to as [L<n>]; the copyright lines\n"
        "that belong to each text are listed with the crate. Crates that name no copyright\n"
        "holder in their licence files are listed with their authors from Cargo.toml. A few\n"
        "compile-time-only crates (procedural macros such as serde_derive and syn) are listed\n"
        "too.\n\n")
    for key in sorted(crates, key=lambda k: (k[0].lower(), k[1])):
        e = crates[key]
        out.append(f"{key[0]} {key[1]}\n")
        used = f" (used: {' AND '.join(e['ids'])})" if e["ids"] and e["ids"] != [e["expr"]] else ""
        out.append(f"  licence: {e['expr']}{used}\n")
        if e["copyright"]:
            for l in e["copyright"]:
                out.append(f"  {l}\n")
        else:
            authors = ", ".join(e["pkg"].get("authors") or []) or f"the {key[0]} developers"
            out.append(f"  authors: {authors}\n")
        if e.get("native"):
            out.append(f"  bundles {e['native']}: see part 2 for its copyright and licence text"
                       f"{' (also the crate licence)' if not e['ids'] else ''}\n")
        refs = " ".join(f"[L{order[g]}]" for g in sorted(e["groups"], key=order.get))
        out.append(f"  licence text: {refs}\n" if refs else "")
        out.append("\n")

    out.append("\n" + heading("5. Licence texts for the Rust crates", "="))
    for gk in sorted(order, key=order.get):
        g = groups[gk]
        users = ", ".join(dict.fromkeys(n for n, _ in sorted(g["crates"])))
        out.append("\n" + heading(f"[L{order[gk]}] {g['id']}"))
        out.append(f"Used by: {users}\n\n")
        out.append(g["text"])
    return "".join(out), crates


def native_section(dirs, crates):
    def cdir(name):
        hits = [d for (n, v), d in dirs.items() if n == name and (n, v) in crates]
        if len(hits) != 1:
            die(f"expected one {name} in the dependency graph, found {len(hits)}")
        return hits[0], next(v for (n, v) in crates if n == name)

    jt, jt_v = cdir("turbojpeg-sys")
    m = re.search(r"set\(VERSION ([0-9.]+)\)", read(jt / "libjpeg-turbo" / "CMakeLists.txt"))
    jpeg_v = m.group(1)
    op, op_v = cdir("opusic-sys")
    opus_v = re.search(r'PACKAGE_VERSION="([^"]+)"', read(op / "opus" / "package_version")).group(1)
    vpx_v = re.search(r'const VERSION: &str = "([^"]+)"', read(ROOT / "crates" / "vpx-sys" / "build.rs")).group(1)
    al, al_v = cdir("aws-lc-sys")
    awslc_v = define(al / "aws-lc" / "include" / "openssl" / "base.h", "AWSLC_VERSION_NUMBER_STRING")
    musl_v = define(ZIG_LIB / "libc" / "musl" / "src" / "internal" / "version.h", "VERSION")
    libcxx_n = int(define(ZIG_LIB / "libcxx" / "include" / "__config", "_LIBCPP_VERSION"))
    llvm_v = f"{libcxx_n // 10000}.{libcxx_n // 100 % 100}"
    zig_v = subprocess.run([str(ZIG_LIB.parent / "zig"), "version"], capture_output=True,
                           text=True, check=True).stdout.strip()
    llvm_lic = read(ZIG_LIB / "libunwind" / "LICENSE.TXT")

    out = [heading("2. C code compiled in", "=")]
    out.append(
        "Built from source by the -sys crates named below, or supplied by the zig toolchain that\n"
        "links the static musl binaries.\n")

    def part(title, lic, intro, text):
        out.append("\n\n" + heading(title))
        out.append(f"Licence: {lic}\n")
        if intro:
            out.append("\n" + intro.rstrip("\n") + "\n")
        out.append("\n" + text.rstrip("\n") + "\n")

    part(f"libjpeg-turbo {jpeg_v} (MJPEG decoding; source from the turbojpeg-sys {jt_v} crate)",
         "IJG AND BSD-3-Clause AND Zlib", "", read(HERE / "libjpeg-turbo.txt"))
    part(f"libopus {opus_v} (Opus audio encoding; source from the opusic-sys {op_v} crate)",
         "BSD-3-Clause", "https://opus-codec.org/ . Its COPYING file:", read(op / "opus" / "COPYING"))
    part(f"libvpx {vpx_v} (VP8 software video encoder; `sw-encoder` feature, on by default)",
         "BSD-3-Clause, with Google's VP8 patent grant; x86_64 builds also ISC (x86inc.asm)",
         "", read(HERE / "libvpx.txt"))
    part(f"AWS-LC {awslc_v} (TLS and WebRTC cryptography; source from the aws-lc-sys {al_v} crate)",
         "ISC AND (Apache-2.0 OR ISC) AND Apache-2.0 AND MIT AND BSD-3-Clause AND "
         "(Apache-2.0 OR ISC OR MIT) AND (Apache-2.0 OR ISC OR MIT-0)",
         "https://github.com/aws/aws-lc . Its LICENSE file, which covers the parts it\n"
         "takes from BoringSSL, OpenSSL (Apache-2.0 since OpenSSL 3.0), Fiat Cryptography,\n"
         "s2n-bignum, mlkem-native, mldsa-native and the Jitter Entropy library:",
         read(al / "aws-lc" / "LICENSE"))
    part(f"musl libc {musl_v} (C standard library, statically linked)", "MIT",
         "https://musl.libc.org/ . Its COPYRIGHT file:", read(ZIG_LIB / "libc" / "musl" / "COPYRIGHT"))
    part(f"LLVM libunwind {llvm_v} (from the Rust musl target or zig {zig_v})",
         "Apache-2.0 WITH LLVM-exception",
         "https://llvm.org/ . The unwinder used by the Rust standard library. Its LICENSE.TXT:",
         llvm_lic)
    part(f"Zig compiler_rt (compiler support routines, from zig {zig_v})", "MIT",
         "https://ziglang.org/ . Zig's LICENSE file:", read(ZIG_LIB.parent / "LICENSE"))
    return "".join(out)


def rust_std_section():
    v = subprocess.run(["rustc", "--version"], capture_output=True, text=True, check=True,
                       cwd=ROOT).stdout.split()[1]
    return (
        f"Rust standard library {v} (std, core, alloc, compiler_builtins and the crates they use)\n"
        "  licence: Apache-2.0 OR MIT (used: MIT); parts: Unicode-3.0 (core's Unicode tables),\n"
        "  Apache-2.0 WITH LLVM-exception (compiler_builtins, from LLVM compiler-rt)\n"
        "  Copyright: The Rust Project Developers (see https://thanks.rust-lang.org)\n"
        "  licence texts: MIT as in [L-MIT] of part 5 (with the copyright line above); Unicode-3.0\n"
        "  as in part 5; the LLVM licence as in part 2. Full per-file notices for the standard\n"
        "  library: share/doc/rust/COPYRIGHT-library.html in the Rust toolchain.\n")


def web_section():
    lock = json.loads(read(ROOT / "web" / "package-lock.json"))["packages"]
    out = [heading("3. Web UI (embedded in the binary, served from web/dist)", "=")]
    out.append(
        "The browser code is unkvm's own except for these npm packages, which Vite bundles into\n"
        "web/dist/assets/*.js. Other packages in web/package.json are build tools and do not\n"
        "ship.\n")
    for name, lic_file in (("svelte", "LICENSE.md"), ("clsx", "license")):
        pkg = lock[f"node_modules/{name}"]
        text = read(ROOT / "web" / "node_modules" / name / lic_file)
        out.append("\n\n" + heading(f"{name} {pkg['version']}"))
        out.append(f"Licence: {pkg['license']}\n\n")
        out.append(text.rstrip("\n") + "\n")
    return "".join(out)


def main():
    about = cargo_about()
    dirs = crate_dirs()
    rust, crates = rust_section(about, dirs)
    native = native_section(dirs, crates)
    mit_ref = re.search(r"\[(L\d+)\] MIT\n", rust)
    std = rust_std_section().replace("[L-MIT]", f"[{mit_ref.group(1)}]" if mit_ref else "MIT")
    # Put the standard library at the end of the crate list.
    marker = "\n\n" + heading("5. Licence texts for the Rust crates", "=")
    rust = rust.replace(marker, "\n" + std + marker, 1)

    text = read(HERE / "header.txt") + "\n\n" + heading("1. Code derived from PiKVM kvmd (GPL-3.0-or-later)", "=") + \
        read(HERE / "kvmd.txt") + "\n\n" + native + "\n\n" + web_section() + "\n\n" + rust
    text = re.sub(r"[ \t]+\n", "\n", text).rstrip("\n") + "\n"

    if sys.argv[1:] == ["--check"]:
        if OUT.read_text(encoding="utf-8") != text:
            die("THIRD-PARTY-NOTICES is out of date: run `make notices`")
        return
    OUT.write_text(text, encoding="utf-8")
    print(f"wrote {OUT.relative_to(ROOT)}: {len(crates)} crates, {len(text)} bytes")


if __name__ == "__main__":
    main()
