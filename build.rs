// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Generates the key table from `src/hid/keymap.csv` (copied from kvmd, GPL-3.0).

use std::fmt::Write as _;
use std::{env, fs, path::Path};

fn main() {
    // The web UI is embedded from web/dist, which is built (npm) and not tracked.
    println!("cargo:rerun-if-changed=web/dist/index.html");
    if !Path::new("web/dist/index.html").is_file() {
        panic!(
            "\n\nweb/dist is missing: the web UI must be built before the binary.\n\
             Run `make web` (needs Node.js and npm, see README \"Build\"), or `cd web && npm ci && npm run build`.\n"
        );
    }
    // The commit this binary was built from, shown in the UI's About section.
    println!("cargo:rerun-if-changed=.git/HEAD");
    let commit = std::process::Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(c) = commit {
        println!("cargo:rustc-env=UNKVM_COMMIT={c}");
    }

    let csv = "src/hid/keymap.csv";
    println!("cargo:rerun-if-changed={csv}");
    println!("cargo:rerun-if-changed=build.rs");
    let text = fs::read_to_string(csv).expect("read keymap.csv");
    let mut rows = Vec::new();
    for (n, line) in text.lines().enumerate().skip(1) {
        if line.trim().is_empty() {
            continue;
        }
        // The first four columns never contain commas or quotes.
        let f: Vec<&str> = line.splitn(5, ',').collect();
        assert!(f.len() >= 5, "keymap.csv line {}: too few columns", n + 1);
        let mcu: u8 = f[2].parse().expect("mcu_code");
        let (is_mod, usb) = match f[3].strip_prefix('^') {
            Some(h) => (true, h),
            None => (false, f[3]),
        };
        let usb = u8::from_str_radix(usb.trim_start_matches("0x"), 16).expect("usb_key");
        rows.push((f[0].to_string(), mcu, usb, is_mod));
    }
    let mut out = String::new();
    writeln!(out, "pub(super) static KEYS: [KeyInfo; {}] = [", rows.len()).unwrap();
    for (name, mcu, usb, m) in &rows {
        writeln!(
            out,
            "    KeyInfo {{ web_name: {name:?}, mcu_code: {mcu}, usb_code: {usb:#04x}, modifier: {m} }},"
        )
        .unwrap();
    }
    writeln!(out, "];").unwrap();
    writeln!(
        out,
        "pub(super) fn index_of(name: &str) -> Option<usize> {{\n    match name {{"
    )
    .unwrap();
    for (i, (name, ..)) in rows.iter().enumerate() {
        writeln!(out, "        {name:?} => Some({i}),").unwrap();
    }
    writeln!(out, "        _ => None,\n    }}\n}}").unwrap();
    let dest = Path::new(&env::var("OUT_DIR").unwrap()).join("keymap_gen.rs");
    fs::write(dest, out).unwrap();
}
