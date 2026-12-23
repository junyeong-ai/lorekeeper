#!/usr/bin/env bash
# The same real external-tool contract test runs locally and in CI. Runtime admits
# >=0.69 without an upper bound; the gate runs the newest release of each admitted minor,
# since a minor may change what an answer holds, and pins the floor's nearest predecessor.
set -euo pipefail

cd "$(dirname "$0")/.."

stage=""
trap 'if [ -n "$stage" ]; then rm -rf "$stage"; fi' EXIT

unsupported="${LORE_TEST_NODEX_UNSUPPORTED:-}"
if [ -n "${LORE_TEST_NODEX_SUPPORTED:-}" ] || [ -n "$unsupported" ]; then
    [ -n "${LORE_TEST_NODEX_SUPPORTED:-}" ] && [ -n "$unsupported" ] || {
        echo "Set both LORE_TEST_NODEX_SUPPORTED and LORE_TEST_NODEX_UNSUPPORTED" >&2
        exit 1
    }
    supported=("$LORE_TEST_NODEX_SUPPORTED")
else
    # The unsupported release first; each host's checksums follow the same order.
    versions=(0.68.0 0.69.4 0.70.0)
    case "$(uname -s)-$(uname -m)" in
        Darwin-*)
            target=universal-apple-darwin
            extension=tar.gz
            checksums=(
                cb50a1ac25625e0cf5c97f3728dc693d740ffc172d58f89a3c34fe22b2c1364f
                db7fb2fbefe584386536aeaf4878f674862904072639adde40c9dc0b345ffc29
                10c524dd6d885c6bbfe2555ced0d7390b9a6e3d83a7065947aefa33800dcc49b
            )
            ;;
        Linux-x86_64)
            target=x86_64-unknown-linux-musl
            extension=tar.gz
            checksums=(
                191f5d4cb89e9b02c7cddfa4d2d2dfa5a7db90e8bd7e065b820ff018faf60677
                fa35989d75126eb01e84f3229e1752ef07f28ea8928c65432e808012881cfcdc
                0c94c6e436e3724c6b316758bab9c43ff2b93fbb924773a0517e56d7caf77e0e
            )
            ;;
        MINGW*-x86_64|MSYS*-x86_64)
            target=x86_64-pc-windows-msvc
            extension=zip
            checksums=(
                44530846fe657307ee7542bd4a5c14ded9019a5814b16088793b31ec328c8f2e
                8b46add7283668ff76a7267a52d0f5b14a90e7533ec85ed8c88bbaff1c69d412
                c7cbd23b976f2cd53b636810f439b356703fa409bf741056e05dab65a8678a9a
            )
            ;;
        *)
            echo "No pinned Nodex releases for this host; supply both absolute binary paths" >&2
            exit 1
            ;;
    esac
    stage="$(mktemp -d)"
    binaries=()
    for index in "${!versions[@]}"; do
        version="${versions[$index]}"
        directory="$stage/$version"
        mkdir "$directory"
        archive="$directory/nodex.$extension"
        curl --fail --silent --show-error --location --retry 3 --output "$archive" \
            "https://github.com/junyeong-ai/nodex/releases/download/v$version/nodex-v$version-$target.$extension"
        if command -v sha256sum >/dev/null 2>&1; then
            actual="$(sha256sum "$archive" | awk '{print $1}')"
        else
            actual="$(shasum -a 256 "$archive" | awk '{print $1}')"
        fi
        [ "$actual" = "${checksums[$index]}" ] || { echo "Nodex $version checksum mismatch" >&2; exit 1; }
        if [ "$extension" = zip ]; then
            binary="$directory/nodex.exe"
            python -c 'import sys, zipfile; sys.stdout.buffer.write(zipfile.ZipFile(sys.argv[1]).read("nodex.exe"))' "$archive" > "$binary"
            binary="$(cygpath -aw "$binary")"
        else
            binary="$directory/nodex"
            tar -xzOf "$archive" nodex > "$binary"
            chmod 700 "$binary"
        fi
        binaries+=("$binary")
    done
    unsupported="${binaries[0]}"
    supported=("${binaries[@]:1}")
fi

for binary in "${supported[@]}"; do
    printf 'nodex contract against %s\n' "$binary" >&2
    LORE_TEST_NODEX_SUPPORTED="$binary" LORE_TEST_NODEX_UNSUPPORTED="$unsupported" \
        cargo nextest run --locked -p lk-source --lib --run-ignored only \
        -E 'test(selected_real_binaries_preserve_compatibility_and_content_refusal)'
done
