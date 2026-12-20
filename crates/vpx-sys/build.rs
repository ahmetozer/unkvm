// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Builds a static libvpx (VP8 encoder only) from a pinned release tarball
//! with libvpx's own configure + make, using the C compiler cargo would use
//! (cargo-zigbuild's `zig cc` for cross builds, the host cc otherwise), then
//! the small C shim in shim.c.
//!
//! Needs: sh, make, perl (libvpx's configure/rtcd), tar, sha256sum, and on
//! x86_64 nasm or yasm. The tarball is `LIBVPX_TARBALL` if set, else
//! `~/.cache/unkvm/libvpx-<version>.tar.gz`, downloaded there (curl) when
//! missing; `scripts/fetch-libvpx.sh` fetches it ahead, e.g. for offline builds.

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const VERSION: &str = "1.17.0";
/// sha256 of https://github.com/webmproject/libvpx/archive/refs/tags/v1.17.0.tar.gz
const SHA256: &str = "1020f184046187baa2985dbde38e0691f49c44088bca7a1842b0236c6081dc0a";

fn run(cmd: &mut Command, what: &str) {
    let st = cmd.status().unwrap_or_else(|e| panic!("{what}: {e}"));
    assert!(st.success(), "{what} failed: {st}");
}

fn tarball() -> PathBuf {
    println!("cargo:rerun-if-env-changed=LIBVPX_TARBALL");
    if let Some(p) = env::var_os("LIBVPX_TARBALL") {
        return p.into();
    }
    let home = env::var_os("HOME").expect("HOME");
    Path::new(&home)
        .join(".cache/unkvm")
        .join(format!("libvpx-{VERSION}.tar.gz"))
}

fn sha256(p: &Path) -> String {
    let out = Command::new("sha256sum")
        .arg(p)
        .output()
        .expect("sha256sum");
    assert!(out.status.success(), "sha256sum {}", p.display());
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string()
}

/// A sh wrapper around `prog args...`. zig's clang driver reads `-march=` as a
/// CPU name, so libvpx's `-march=armv8.2-a+dotprod` etc. are rewritten into
/// zig `-mcpu=` feature lists.
fn wrapper(path: &Path, prog: &Path, args: &[String], zig_cpu: Option<&str>, extra: &str) {
    let q = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    let mut s = String::from("#!/bin/sh\n");
    if let Some(base) = zig_cpu {
        s += &format!(
            r#"n=$#; i=0
while [ $i -lt $n ]; do
  a=$1; shift; i=$((i+1))
  case "$a" in
    -march=armv8-a|-march=armv7-a) a="-mcpu={base}" ;;
    -march=armv8.2-a+dotprod) a="-mcpu={base}+v8_2a+dotprod" ;;
    -march=armv8.2-a+dotprod+i8mm) a="-mcpu={base}+v8_2a+dotprod+i8mm" ;;
    -march=armv8.2-a+dotprod+i8mm+sve) a="-mcpu={base}+v8_2a+dotprod+i8mm+sve" ;;
    -march=armv9-a+sve2) a="-mcpu={base}+v9a+sve2" ;;
  esac
  set -- "$@" "$a"
done
"#
        );
    }
    s += &format!("exec {}", q(&prog.to_string_lossy()));
    for a in args {
        s += " ";
        s += &q(a);
    }
    s += &format!(" {extra} \"$@\"\n");
    fs::write(path, s).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=shim.c");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap();
    assert_eq!(os, "linux", "vpx-sys: only Linux targets are wired up");

    let tar = tarball();
    if !tar.exists() {
        // Download once into the cache (scripts/fetch-libvpx.sh does the same by hand).
        let url =
            format!("https://github.com/webmproject/libvpx/archive/refs/tags/v{VERSION}.tar.gz");
        if let Some(d) = tar.parent() {
            let _ = fs::create_dir_all(d);
        }
        let part = tar.with_extension("part");
        let ok = Command::new("curl")
            .args(["-fsSL", "--retry", "3", "-o"])
            .arg(&part)
            .arg(&url)
            .status()
            .is_ok_and(|s| s.success());
        if !ok || sha256(&part) != SHA256 {
            let _ = fs::remove_file(&part);
            panic!(
                "libvpx {VERSION} source not found at {} and the download from {url} failed: \
                 run scripts/fetch-libvpx.sh or set LIBVPX_TARBALL",
                tar.display()
            );
        }
        fs::rename(&part, &tar).unwrap();
    }
    let sum = sha256(&tar);
    assert_eq!(sum, SHA256, "checksum mismatch for {}", tar.display());

    let src = out.join(format!("libvpx-{VERSION}"));
    let stamp = out.join("libvpx.a.stamp");
    let build = out.join("build");
    if !stamp.exists() {
        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&build);
        run(
            Command::new("tar").arg("xzf").arg(&tar).arg("-C").arg(&out),
            "untar libvpx",
        );
        fs::create_dir_all(&build).unwrap();

        let (vpx_target, zig_base) = match arch.as_str() {
            "aarch64" => ("arm64-linux-gcc", "generic"),
            "arm" => ("armv7-linux-gcc", "cortex_a7"),
            "x86_64" => ("x86_64-linux-gcc", "generic"),
            a => panic!("vpx-sys: unsupported arch {a}"),
        };
        let cc = cc::Build::new().get_compiler();
        let cxx = cc::Build::new().cpp(true).get_compiler();
        let ar = cc::Build::new().get_archiver();
        let is_zig = |p: &Path, args: &[String]| {
            p.to_string_lossy().contains("zig") || args.first().is_some_and(|a| a == "cc")
        };
        let cc_args: Vec<String> = cc
            .args()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .filter(|a| !a.starts_with("-O") && !a.starts_with("-g"))
            .collect();
        let cxx_args: Vec<String> = cxx
            .args()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .filter(|a| !a.starts_with("-O") && !a.starts_with("-g"))
            .collect();
        let zig = is_zig(cc.path(), &cc_args).then_some(zig_base);
        let w = out.join("wrap");
        fs::create_dir_all(&w).unwrap();
        wrapper(&w.join("cc"), cc.path(), &cc_args, zig, "");
        wrapper(&w.join("cxx"), cxx.path(), &cxx_args, zig, "");
        // libvpx calls $AS without -c for the armv7 NEON .S files.
        wrapper(&w.join("as"), cc.path(), &cc_args, zig, "-c");
        let ar_prog = ar.get_program().to_owned();
        let ar_args: Vec<String> = ar
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        wrapper(&w.join("ar"), Path::new(&ar_prog), &ar_args, None, "");

        let mut conf = Command::new(src.join("configure"));
        conf.current_dir(&build)
            .env("CC", w.join("cc"))
            .env("CXX", w.join("cxx"))
            .env("LD", w.join("cc"))
            .env("AS", w.join("as"))
            .env("AR", w.join("ar"))
            .env("STRIP", "true")
            .env_remove("CFLAGS")
            .env_remove("CXXFLAGS")
            .arg(format!("--target={vpx_target}"))
            .args([
                "--disable-vp9",
                "--disable-vp8-decoder",
                "--enable-vp8-encoder",
                "--enable-realtime-only",
                "--enable-static",
                "--disable-shared",
                "--enable-pic",
                "--disable-examples",
                "--disable-tools",
                "--disable-docs",
                "--disable-unit-tests",
                "--disable-install-bins",
                "--disable-install-docs",
                "--disable-webm-io",
                "--disable-libyuv",
            ]);
        if arch == "x86_64" {
            let have = |p: &str| {
                Command::new(p)
                    .arg("--version")
                    .output()
                    .is_ok_and(|o| o.status.success())
            };
            if have("nasm") {
                conf.arg("--as=nasm");
            } else if have("yasm") {
                conf.arg("--as=yasm");
            } else {
                panic!("vpx-sys: x86_64 needs nasm or yasm on PATH");
            }
        }
        run(&mut conf, "libvpx configure");
        let mut make = Command::new("make");
        make.current_dir(&build).arg("libvpx.a");
        if let Ok(f) = env::var("CARGO_MAKEFLAGS") {
            make.env("MAKEFLAGS", f);
        } else {
            make.arg(format!("-j{}", env::var("NUM_JOBS").unwrap_or("4".into())));
        }
        run(&mut make, "libvpx make");
        fs::write(&stamp, "").unwrap();
    }

    cc::Build::new()
        .file("shim.c")
        .include(&build)
        .include(&src)
        .opt_level(2)
        .warnings(true)
        .compile("ukvp8");
    println!("cargo:rustc-link-search=native={}", build.display());
    println!("cargo:rustc-link-lib=static=vpx");
    println!("cargo:libvpx_version={VERSION}");
}
