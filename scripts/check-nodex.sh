#!/usr/bin/env bash
# The same real external-tool contract test runs locally and in CI. Runtime admits
# >=0.69 without an upper bound; the gate pins the newest 0.69 release, whose command
# grammar and envelope schema nodex's contract gate finds neither breaking nor extending
# against the floor's, and the floor's nearest predecessor.
set -euo pipefail

cd "$(dirname "$0")/.."

stage=""
trap 'if [ -n "$stage" ]; then rm -rf "$stage"; fi' EXIT

supported="${LORE_TEST_NODEX_SUPPORTED:-}"
unsupported="${LORE_TEST_NODEX_UNSUPPORTED:-}"
if [ -n "$supported" ] || [ -n "$unsupported" ]; then
    [ -n "$supported" ] && [ -n "$unsupported" ] || {
        echo "Set both LORE_TEST_NODEX_SUPPORTED and LORE_TEST_NODEX_UNSUPPORTED" >&2
        exit 1
    }
else
    case "$(uname -s)-$(uname -m)" in
        Darwin-*)
            target=universal-apple-darwin
            extension=tar.gz
            supported_sha=5d8356aa16b019413187766e7be29f66ae8ca8326c885907df77bfca20a2c67c
            unsupported_sha=cb50a1ac25625e0cf5c97f3728dc693d740ffc172d58f89a3c34fe22b2c1364f
            ;;
        Linux-x86_64)
            target=x86_64-unknown-linux-musl
            extension=tar.gz
            supported_sha=7a03f96594fd85a83083bbfac7577906137572e822d4499f7802154f045dccce
            unsupported_sha=191f5d4cb89e9b02c7cddfa4d2d2dfa5a7db90e8bd7e065b820ff018faf60677
            ;;
        MINGW*-x86_64|MSYS*-x86_64)
            target=x86_64-pc-windows-msvc
            extension=zip
            supported_sha=ce33e12602f7118a9adc699b5172d058c34edec8aeb22af983ccc8b2ec8972d0
            unsupported_sha=44530846fe657307ee7542bd4a5c14ded9019a5814b16088793b31ec328c8f2e
            ;;
        *)
            echo "No pinned Nodex pair for this host; supply both absolute binary paths" >&2
            exit 1
            ;;
    esac
    stage="$(mktemp -d)"
    for version in 0.68.0 0.69.3; do
        directory="$stage/$version"
        mkdir "$directory"
        archive="$directory/nodex.$extension"
        curl --fail --silent --show-error --location --retry 3 --output "$archive" \
            "https://github.com/junyeong-ai/nodex/releases/download/v$version/nodex-v$version-$target.$extension"
        expected="$supported_sha"
        [ "$version" != 0.68.0 ] || expected="$unsupported_sha"
        if command -v sha256sum >/dev/null 2>&1; then
            actual="$(sha256sum "$archive" | awk '{print $1}')"
        else
            actual="$(shasum -a 256 "$archive" | awk '{print $1}')"
        fi
        [ "$actual" = "$expected" ] || { echo "Nodex $version checksum mismatch" >&2; exit 1; }
        if [ "$extension" = zip ]; then
            binary="$directory/nodex.exe"
            python -c 'import sys, zipfile; sys.stdout.buffer.write(zipfile.ZipFile(sys.argv[1]).read("nodex.exe"))' "$archive" > "$binary"
            binary="$(cygpath -aw "$binary")"
        else
            binary="$directory/nodex"
            tar -xzOf "$archive" nodex > "$binary"
            chmod 700 "$binary"
        fi
        if [ "$version" = 0.69.3 ]; then supported="$binary"; else unsupported="$binary"; fi
    done
fi

LORE_TEST_NODEX_SUPPORTED="$supported" LORE_TEST_NODEX_UNSUPPORTED="$unsupported" \
    cargo nextest run --locked -p lk-source --lib --run-ignored only \
    -E 'test(selected_real_binaries_preserve_compatibility_and_content_refusal)'
