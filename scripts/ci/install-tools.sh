#!/usr/bin/env bash
# Installs the named gate tools into <bin-dir> as prebuilt x86_64 Linux musl binaries, each checked against the sha256
# pinned here (the digest GitHub lists for the release asset). Versions and checksums are bumped together, on purpose.
# Usage: scripts/ci/install-tools.sh <bin-dir> just|cargo-deny|cargo-llvm-cov...
set -euo pipefail

JUST=1.59.0
JUST_SHA256=409044617b6f06517c1035e55ca38c8c856ff8b650e41bc2aa1ef82d5903a23e
CARGO_DENY=0.22.3
CARGO_DENY_SHA256=f035cdae94653ba549241b4ef9e442b35649e9f7f5c1ee462381571763a9ff8c
CARGO_LLVM_COV=0.9.2
CARGO_LLVM_COV_SHA256=8d863ab2df1fb53d4f41052b3fa4627ac003d00c46a6388ce037d17472c504ef

[ $# -ge 2 ] || { echo "usage: $0 <bin-dir> just|cargo-deny|cargo-llvm-cov..." >&2; exit 2; }
bin="$1"
shift
mkdir -p "$bin"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# install <url> <sha256> <path of the binary inside the tarball>
install_tarball() {
  curl --proto '=https' --tlsv1.2 -fsSL --retry 5 --retry-delay 3 -o "$tmp/tool.tar.gz" "$1"
  echo "$2  $tmp/tool.tar.gz" | sha256sum -c --quiet -
  tar -xzf "$tmp/tool.tar.gz" -C "$tmp" "$3"
  install -m 0755 "$tmp/$3" "$bin/"
  rm -rf "${tmp:?}/"*
}

for tool in "$@"; do
  case $tool in
    just)
      install_tarball "https://github.com/casey/just/releases/download/$JUST/just-$JUST-x86_64-unknown-linux-musl.tar.gz" \
        "$JUST_SHA256" just
      "$bin/just" --version
      ;;
    cargo-deny)
      install_tarball "https://github.com/EmbarkStudios/cargo-deny/releases/download/$CARGO_DENY/cargo-deny-$CARGO_DENY-x86_64-unknown-linux-musl.tar.gz" \
        "$CARGO_DENY_SHA256" "cargo-deny-$CARGO_DENY-x86_64-unknown-linux-musl/cargo-deny"
      "$bin/cargo-deny" --version
      ;;
    cargo-llvm-cov)
      install_tarball "https://github.com/taiki-e/cargo-llvm-cov/releases/download/v$CARGO_LLVM_COV/cargo-llvm-cov-x86_64-unknown-linux-musl.tar.gz" \
        "$CARGO_LLVM_COV_SHA256" cargo-llvm-cov
      "$bin/cargo-llvm-cov" llvm-cov --version
      ;;
    *) echo "install-tools.sh: unknown tool '$tool' (just, cargo-deny, cargo-llvm-cov)" >&2; exit 2 ;;
  esac
done
