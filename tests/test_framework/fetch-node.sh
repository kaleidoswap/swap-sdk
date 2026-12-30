#!/bin/sh
# Prints the path of a pinned bitcoind or elementsd, downloading it on first use.
# Usage: fetch-node.sh bitcoind|elementsd <cache-dir>
set -eu

node=$1
cache=$2
bitcoin=25.0
elements=22.1.1

case "$node-$(uname -s)-$(uname -m)" in
bitcoind-Linux-x86_64)
    file=bitcoin-$bitcoin-x86_64-linux-gnu.tar.gz
    sha=33930d432593e49d58a9bff4c30078823e9af5d98594d2935862788ce8a20aec ;;
bitcoind-Linux-aarch64)
    file=bitcoin-$bitcoin-aarch64-linux-gnu.tar.gz
    sha=3a7bdd959a0b426624f63f394f25e5b7769a5a2f96f8126dcc2ea53f3fa5212b ;;
bitcoind-Darwin-arm64)
    file=bitcoin-$bitcoin-arm64-apple-darwin.tar.gz
    sha=3b35075d6c1209743611c705a13575be2668bc069bc6301ce78a2e1e53ebe7cc ;;
bitcoind-Darwin-x86_64)
    file=bitcoin-$bitcoin-x86_64-apple-darwin.tar.gz
    sha=5708fc639cdfc27347cccfd50db9b73b53647b36fb5f3a4a93537cbe8828c27f ;;
elementsd-Linux-x86_64)
    file=elements-$elements-x86_64-linux-gnu.tar.gz
    sha=67aca46c12b8a81c960798502f81463b18c54d3ebd5c0804b26f1a336d148042 ;;
elementsd-Linux-aarch64)
    file=elements-$elements-aarch64-linux-gnu.tar.gz
    sha=2482ee6ec4840da17a925ecb1d3ccd93f9778bca70903611b87e676a0dac05ca ;;
elementsd-Darwin-*)
    file=elements-$elements-osx64.tar.gz
    sha=84b173367466c8c7d8f8739f6703e49641d69c5cfe2e8f75ca906baab4b8a2eb ;;
*)
    echo "no pinned $node for this platform; set BITCOIND_EXEC and ELEMENTSD_EXEC" >&2
    exit 1 ;;
esac

case $node in
bitcoind) url=https://bitcoincore.org/bin/bitcoin-core-$bitcoin/$file ;;
elementsd) url=https://github.com/ElementsProject/elements/releases/download/elements-$elements/$file ;;
esac

exe=$cache/$sha/$node
if [ ! -x "$exe" ]; then
    mkdir -p "$cache"
    tmp=$(mktemp -d "$cache/tmp.XXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    curl -fsSL --retry 3 --retry-all-errors -o "$tmp/$file" "$url"
    if command -v sha256sum >/dev/null; then
        actual=$(sha256sum "$tmp/$file" | cut -d' ' -f1)
    else
        actual=$(shasum -a 256 "$tmp/$file" | cut -d' ' -f1)
    fi
    if [ "$actual" != "$sha" ]; then
        echo "checksum mismatch for $url: expected $sha, got $actual" >&2
        exit 1
    fi
    tar -xzf "$tmp/$file" -C "$tmp"
    mkdir -p "$cache/$sha"
    # Rename within one filesystem, so parallel tests never see a partial file.
    mv -f "$tmp"/*/bin/"$node" "$exe"
fi
echo "$exe"
