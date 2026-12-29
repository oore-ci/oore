#!/usr/bin/env bash
# Links a hello-world crate for both Linux CLI targets with the versions of
# Rust, Zig and cargo-zigbuild that release.yml uses. A new Rust can pass linker
# options that Zig refuses, which would otherwise first show in a failed release.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

pin() {
  local value
  value="$(sed -n "s/^ *$1: *//p" .github/workflows/release.yml)"
  [[ "$value" =~ ^[0-9a-f.]+$ ]] || {
    echo "release.yml has no single $1" >&2
    exit 1
  }
  printf '%s' "$value"
}
zig_version="$(pin ZIG_VERSION)"
zig_sha256="$(pin ZIG_SHA256)"
zigbuild_version="$(pin CARGO_ZIGBUILD_VERSION)"
toolchain="$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml)"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
curl -fsSL -o "$work/zig.tar.xz" \
  "https://ziglang.org/download/$zig_version/zig-x86_64-linux-$zig_version.tar.xz"
printf '%s  %s\n' "$zig_sha256" "$work/zig.tar.xz" | sha256sum --check --strict
tar -xJf "$work/zig.tar.xz" -C "$work"
unset CARGO_TARGET_DIR
export RUSTUP_TOOLCHAIN="$toolchain"
cargo install --quiet --locked --root "$work/cargo" "cargo-zigbuild@$zigbuild_version"
export PATH="$work/zig-x86_64-linux-$zig_version:$work/cargo/bin:$PATH"

cargo init --quiet --vcs none --name hello "$work/hello"
cd "$work/hello"
cargo zigbuild --release --target aarch64-unknown-linux-musl --target x86_64-unknown-linux-musl
for target in aarch64-unknown-linux-musl x86_64-unknown-linux-musl; do
  file "target/$target/release/hello" | grep -Eq 'static(ally|-pie) linked' || {
    echo "The $target build is not statically linked." >&2
    exit 1
  }
done
