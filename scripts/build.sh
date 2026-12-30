#!/bin/sh
# Multi-target build driver for RIX.
#
#   ./scripts/build.sh                                  # host target, debug
#   ./scripts/build.sh --release                        # host target, release
#   ./scripts/build.sh --all --release                  # every known target
#   ./scripts/build.sh --targets "x86_64-unknown-linux-musl aarch64-unknown-linux-gnu"
#   ./scripts/build.sh --targets x86_64-unknown-linux-musl --no-install
#
# Every target is built into dist/<target>/:
#   xrix[.exe]
#   modules/librix_mod_hello.so|dylib  (rix_mod_hello.dll on Windows)
#   modules/librix_mod_autossl.so|dylib (rix_mod_autossl.dll on Windows)
#   examples/
#
# Cross-compiling needs the usual toolchain/linker for the target:
#   * linux-musl   -> musl-gcc (or `cargo install cross` then use `cross build`)
#   * apple-darwin -> osxcross or a macOS host
#   * windows-gnu  -> mingw-w64
# Missing targets are installed with `rustup target add` unless --no-install is
# given; a missing linker only fails that target.
set -eu

MODE=debug
ALL=0
TARGETS=""
DIST="dist"
INSTALL_TARGETS=1

usage() {
    sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
}

while [ $# -gt 0 ]; do
    case "$1" in
        --release) MODE=release ;;
        --debug) MODE=debug ;;
        --all) ALL=1 ;;
        --targets) shift; TARGETS="${1:-}" ;;
        --dist) shift; DIST="${1:-dist}" ;;
        --no-install) INSTALL_TARGETS=0 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "unknown option: $1" >&2; usage >&2; exit 2 ;;
    esac
    shift
done

HOST=$(rustc -vV | sed -n 's/^host: //p')
[ -n "$HOST" ] || { echo "cannot determine host triple" >&2; exit 1; }

CARGO_FLAGS=""
[ "$MODE" = release ] && CARGO_FLAGS="--release"

if [ "$ALL" = 1 ]; then
    TARGETS="x86_64-unknown-linux-gnu x86_64-unknown-linux-musl aarch64-unknown-linux-gnu x86_64-apple-darwin aarch64-apple-darwin x86_64-pc-windows-gnu"
fi
TARGETS=$(printf '%s' "$TARGETS" | tr ',' ' ')
[ -n "$(printf '%s' "$TARGETS" | tr -d ' ')" ] || TARGETS="$HOST"

os_of() {
    case "$1" in
        *windows*) echo windows ;;
        *apple-darwin*) echo macos ;;
        *) echo linux ;;
    esac
}

bin_name() {
    if [ "$(os_of "$1")" = windows ]; then echo "xrix.exe"; else echo "xrix"; fi
}

plugin_name() {
    module=$1
    target=$2
    case "$(os_of "$target")" in
        windows) echo "rix_mod_${module}.dll" ;;
        macos) echo "librix_mod_${module}.dylib" ;;
        *) echo "librix_mod_${module}.so" ;;
    esac
}

failed=""
for target in $TARGETS; do
    echo "==> $target ($MODE)"

    if [ "$target" != "$HOST" ] && [ "$INSTALL_TARGETS" = 1 ] && command -v rustup >/dev/null 2>&1; then
        if ! rustup target list --installed | grep -qx "$target"; then
            echo "    installing rust target $target"
            rustup target add "$target" || {
                echo "!! cannot install target $target" >&2
                failed="$failed $target"
                continue
            }
        fi
    fi

    if ! cargo build $CARGO_FLAGS --target "$target" \
        -p xrix -p rix-mod-hello -p rix-mod-autossl; then
        echo "!! build failed for $target (missing cross linker?)" >&2
        failed="$failed $target"
        continue
    fi

    out="target/$target/$MODE"
    dest="$DIST/$target"
    rm -rf "$dest"
    mkdir -p "$dest/modules"

    cp "$out/$(bin_name "$target")" "$dest/"

    for module in hello autossl; do
        name=$(plugin_name "$module" "$target")
        if [ -f "$out/$name" ]; then
            cp "$out/$name" "$dest/modules/"
        elif [ -f "$out/lib$name" ]; then
            # MinGW may keep the `lib` prefix for cdylib outputs.
            cp "$out/lib$name" "$dest/modules/$name"
        else
            echo "!! missing plugin library $out/$name" >&2
            failed="$failed $target"
        fi
    done

    if [ -d examples ]; then
        cp -R examples "$dest/examples"
        rm -rf "$dest/examples/logs" "$dest/examples/acme" "$dest/examples/certs"
        # Point sample configs at the packaged modules/ directory and use the
        # platform's dynamic library suffix.
        ext_sed=""
        case "$(os_of "$target")" in
            windows)
                ext_sed="s#librix_mod_hello\.so#rix_mod_hello.dll#g;s#librix_mod_autossl\.so#rix_mod_autossl.dll#g"
                ;;
            macos)
                ext_sed="s#librix_mod_hello\.so#librix_mod_hello.dylib#g;s#librix_mod_autossl\.so#librix_mod_autossl.dylib#g"
                ;;
        esac
        for conf in "$dest"/examples/*.conf; do
            [ -f "$conf" ] || continue
            if [ -n "$ext_sed" ]; then
                sed -e 's#\.\./target/debug/#../modules/#g' \
                    -e 's#\.\./target/release/#../modules/#g' \
                    -e "$ext_sed" "$conf" > "$conf.tmp" && mv "$conf.tmp" "$conf"
            else
                sed -e 's#\.\./target/debug/#../modules/#g' \
                    -e 's#\.\./target/release/#../modules/#g' "$conf" > "$conf.tmp" && mv "$conf.tmp" "$conf"
            fi
        done
    fi

    echo "    -> $dest"
    echo "    $(du -sh "$dest" 2>/dev/null | cut -f1) packaged"
done

if [ -n "$failed" ]; then
    echo "failed targets:$failed" >&2
    exit 1
fi
echo "all targets built"
