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
    versions=(0.68.0 0.69.4 0.70.1 0.71.0 0.72.0 0.73.0 0.74.0 0.75.0 0.76.0 0.77.1 0.78.1 0.79.2 0.80.0)
    case "$(uname -s)-$(uname -m)" in
        Darwin-*)
            target=universal-apple-darwin
            extension=tar.gz
            checksums=(
                cb50a1ac25625e0cf5c97f3728dc693d740ffc172d58f89a3c34fe22b2c1364f
                db7fb2fbefe584386536aeaf4878f674862904072639adde40c9dc0b345ffc29
                e2a4f99499eda662fd4d5f532322554ee8c3b81644bb026dc0d07a5a8ed6239b
                4a5e018482152d056ff06df21d33023f922b9736261bfc31c4d021e854c03c75
                dc3c6c028966dd119f72483b3256d573b712beac306b7db78c1770fb50c8a3cb
                d90b200ef0b73cf8c9a45ca0ee158facacd321c05564a1237cf023281a977b36
                4f23e3259a3255d00e0d00f060d0bc37d1b779fea49f2ec05cd271baca98e728
                53bed0f8854f21c675bf4f552f95866aed9025ca63dcb7e4d34ceec597c4a305
                48d8a8d6495278cf93b45d684eff392496611f42f44a3458db590023229a666c
                3c1a646d49e94ed3ccf6a3acafb9dc5fe81d31a8042be159af499cd039139a97
                32e17a74315b94a6b1505abb3e237101f43194c269c784a7d1d4b6044056e46e
                dbf3c228037fd9d9fd4185966e1695931faad36c63f661c8ba7bde20a18ae54e
                11cab9a49c75387dd382506da073bd49cc5afda7be28be380faa323249840974
            )
            ;;
        Linux-x86_64)
            target=x86_64-unknown-linux-musl
            extension=tar.gz
            checksums=(
                191f5d4cb89e9b02c7cddfa4d2d2dfa5a7db90e8bd7e065b820ff018faf60677
                fa35989d75126eb01e84f3229e1752ef07f28ea8928c65432e808012881cfcdc
                8d42b2e597a3e9de3942a949f03bc46a424353ccaaf820f181bd3d458990dfde
                a713fa65667bae6c9c5ef3d16aab9aff99caae74f86b162331c7aee0172d2660
                f8fa2d0fd46c2b94d4fdc9cb7d8654ce6645f0aa99526bbba253f9b23937147c
                e15c970691e529c6a02e0fa9e82534c7a830f667ff3249fbf57221b899654965
                42c9b53c62a6090124972eb647ce8fa7f80d9682a3e85db8f4e08ce36dc65e8f
                b45c60e8857ed9f30235ef313244aae6f10029a5c5d4cce64b4bba45ab8fd51a
                56ce6811bf163647ea7e2267b18315f3ca971953b2b3c1cc3bc8f363188f3485
                59ba277bce34053b20156d5b6faf38f85285b068ef5ed02976de52437b24cf6b
                cb3431f6e2d144e55304a2e05482e2f6f763c3c1ea7e0c412f0bd1ff2159bfaa
                77a9976a59fb9e0954fefb035dcf4d27e50eff88d7c2278a763b552e74b7821c
                b7cb5d77c9957ead94bb13c3772ad32ff8e826069b8851a2f29982520e044b17
            )
            ;;
        MINGW*-x86_64|MSYS*-x86_64)
            target=x86_64-pc-windows-msvc
            extension=zip
            checksums=(
                44530846fe657307ee7542bd4a5c14ded9019a5814b16088793b31ec328c8f2e
                8b46add7283668ff76a7267a52d0f5b14a90e7533ec85ed8c88bbaff1c69d412
                209d96b1958a7adebf9a1f5e350b6dea18d25bcf7a6a4ea4abc177a43ad7b5d2
                6e487a4cbf5728e8959b43934182333ec2ac9caaadd01f63a3d42fe6ac625e9f
                0da3e6db47124e6e54b5cca719bdd50893c84a6b2e4f32300bb71df401177457
                346d8c90f01c2cac4ec81ad1b3a4c72d9ba0629a1f8510b2efd891c2d93b400b
                f1b981033fb355e5b8e92671791b7d2e40b6721563971be7ba6716e77ddcbe4a
                d0f0986693c2473e199d1af7f64feddd3b919e13f7beb0cb28dd5279fa1c90d2
                8fcc1c49602f634f4c2ee9903e7228d8265169832fa9d37a571f8fb6b3c86db6
                07a6ed1d9b17dc8c6383b72ee6e1fcfb091acb50bd58c7ae6401f57b0129216d
                ede9b1e8f8066a55b7e3c03c243392162f3e3b82f5aac3381b5c58765301e571
                62f35a5696fe0d90567d0a6c74f728738d3003a159e5d29c768ceddfeb308ec1
                a9a5d473b975188f03513c365939d97a7f64530a416031ea065cd6df478fad4d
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
