# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Ahmet OZER

.PHONY: web web-check ensure-web notices notices-check build test lint fmt run build-aarch64 build-armv7 device-aarch64 device-armv7 cross-check check-cmake

# Cross builds use cargo-zigbuild (zig as the C/C++ cross compiler, bundles musl and libc++).
# See README "Cross builds". Put zig on PATH or set ZIG_DIR.
ZIG_DIR ?= $(HOME)/toolchains/zig
export PATH := $(ZIG_DIR):$(PATH)
CARGO_FEATURES ?=
# libjpeg-turbo (MJPEG decoder) is built from source by cmake, for every build and test.
# cmake on PATH is used. If there is none, CMAKE_PIP_DIR (a `pip install --target` directory
# holding the cmake wheel, default $(HOME)/.cache/pytools) is tried: its bin/ goes on PATH and
# the directory on PYTHONPATH (without that the wheel's cmake fails with a misleading
# "aeabi_unaligned.c: FileNotFound"). See README "Build".
CMAKE_PIP_DIR ?= $(HOME)/.cache/pytools
ifeq ($(shell command -v cmake 2>/dev/null),)
ifneq ($(wildcard $(CMAKE_PIP_DIR)/bin/cmake),)
export PATH := $(CMAKE_PIP_DIR)/bin:$(PATH)
export PYTHONPATH := $(CMAKE_PIP_DIR)$(if $(PYTHONPATH),:$(PYTHONPATH))
endif
endif
# Shared build cache: when this directory exists (and CARGO_TARGET_DIR is not set) every worktree
# builds into it, so a new worktree reuses all compiled dependencies.
SHARED_TARGET_DIR ?= $(HOME)/.cache/unkvm-target
ifeq ($(origin CARGO_TARGET_DIR),undefined)
ifneq ($(wildcard $(SHARED_TARGET_DIR)),)
export CARGO_TARGET_DIR := $(SHARED_TARGET_DIR)
endif
endif
# OPT=speed (default): cargo profile release, opt-level 3, faster MJPEG decode, larger binary.
# OPT=size: profile release-small, opt-level "z", about 30% smaller binary, slower decode.
# Applies to build, run, build-aarch64, build-armv7 and cross-check.
OPT ?= speed
ifeq ($(OPT),speed)
PROFILE := release
else ifeq ($(OPT),size)
PROFILE := release-small
else
$(error OPT must be speed or size, got '$(OPT)')
endif

# web/dist is not tracked: the binary embeds it, so cargo fails (build.rs) without it.
# `make web` always rebuilds it (run it after changing web/src); the build, test and lint
# targets build it only when it is missing (ensure-web). `make web-check` type-checks and
# unit-tests the front end.
ensure-web:
	@test -f web/dist/index.html || $(MAKE) web

web:
	cd web && npm ci && npm run build

web-check:
	cd web && npm ci && npm run check && npm test

# Regenerate THIRD-PARTY-NOTICES (printed by `unkvm licenses`) after changing dependencies.
# Needs cargo-about (cargo install --locked cargo-about --features cli), zig (ZIG_DIR) and
# web/node_modules (npm ci). See scripts/notices/generate.py. notices-check only compares.
notices:
	cd web && npm ci
	ZIG_DIR=$(ZIG_DIR) python3 scripts/notices/generate.py

notices-check:
	cd web && npm ci
	ZIG_DIR=$(ZIG_DIR) python3 scripts/notices/generate.py --check

# Fails early, with the fix, when cmake is missing or broken.
check-cmake:
	@cmake --version >/dev/null 2>&1 || { \
	  echo "error: cmake not found (needed to build libjpeg-turbo, the MJPEG decoder)."; \
	  echo "  install it (apt install cmake / apk add cmake), or without root:"; \
	  echo "    pip install --target $(CMAKE_PIP_DIR) cmake"; \
	  echo "  and run make again (CMAKE_PIP_DIR=<dir> if you used another directory)."; \
	  exit 1; }

build: ensure-web check-cmake
	cargo build --profile $(PROFILE)

test: ensure-web check-cmake
	cargo test

lint: ensure-web check-cmake
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings

fmt:
	cargo fmt

run: ensure-web check-cmake
	cargo run --profile $(PROFILE)

build-aarch64: ensure-web check-cmake
	cargo zigbuild --profile $(PROFILE) --target aarch64-unknown-linux-musl $(CARGO_FEATURES)

build-armv7: ensure-web check-cmake
	cargo zigbuild --profile $(PROFILE) --target armv7-unknown-linux-musleabihf $(CARGO_FEATURES)

# Fast single-target builds for trial deploys: cargo profile devrel (no LTO, 16 codegen units,
# incremental). Binary: $(CARGO_TARGET_DIR or target)/<triple>/devrel/unkvm. Use build-* to ship.
device-aarch64: ensure-web check-cmake
	cargo zigbuild --profile devrel --target aarch64-unknown-linux-musl $(CARGO_FEATURES)

device-armv7: ensure-web check-cmake
	cargo zigbuild --profile devrel --target armv7-unknown-linux-musleabihf $(CARGO_FEATURES)

# Build the targets, print sizes and `file` output, static check and smoke runs.
# TARGETS=armv7|aarch64 limits it to one target (default both). CROSS=fast (default) builds with
# profile devrel (no LTO: same compile errors, link, static and SIMD checks, about half the time);
# CROSS=release, or OPT=size, builds the shipped profile. Pass
# CARGO_FEATURES="--no-default-features" to drop sw-encoder (the VP8 software encoder, libvpx).
CROSS ?= fast
ifeq ($(CROSS)-$(OPT),fast-speed)
CROSS_PROFILE := devrel
else
CROSS_PROFILE := $(PROFILE)
endif
cross-check: ensure-web check-cmake
	PROFILE=$(CROSS_PROFILE) TARGETS=$(or $(TARGETS),both) ./scripts/cross-check.sh $(CARGO_FEATURES)
