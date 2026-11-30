#!/bin/sh
set -eu
cd "$(dirname "$0")/.."

fail() {
    printf 'Ошибка сборки iPodFS. %s\n' "$*" >&2
    exit 1
}

case "$#:${1:-}" in
    0:|1:--check) ;;
    *) fail "Использование: $0 [--check]" ;;
esac
check_only=${1:-}

[ "$(uname -s)" = Darwin ] || fail "Для сборки нужна macOS."

if [ -n "${IPODFS_RUST_BIN:-}" ]; then
    [ -x "$IPODFS_RUST_BIN/cargo" ] && [ -x "$IPODFS_RUST_BIN/rustc" ] ||
        fail "В IPODFS_RUST_BIN ($IPODFS_RUST_BIN) должны быть cargo и rustc."
    PATH="$IPODFS_RUST_BIN:$PATH"
elif [ -d .toolchain/bin ]; then
    [ -x .toolchain/bin/cargo ] && [ -x .toolchain/bin/rustc ] ||
        fail "Установка Rust в .toolchain неполная."
    PATH="$PWD/.toolchain/bin:$PATH"
fi
export PATH

rustc_path=$(command -v "${RUSTC:-rustc}") || fail "Не найден rustc. Нужен Rust 1.89 или новее."
rust_help="Укажи каталог bin рабочей установки Rust через IPODFS_RUST_BIN или установи Rust через rustup."
if ! rustc_info=$("$rustc_path" -vV 2>&1); then
    printf '%s\n' "$rustc_info" >&2
    fail "rustc не запускается ($rustc_path). $rust_help"
fi

release=$(printf '%s\n' "$rustc_info" | sed -n 's/^release: //p')
host=$(printf '%s\n' "$rustc_info" | sed -n 's/^host: //p')
major=${release%%.*}
minor=${release#*.}
minor=${minor%%.*}
case "$major:$minor" in
    :*|*:|*[!0-9:]*) fail "Не удалось прочитать версию Rust из $rustc_path." ;;
esac
if [ "$major" -lt 1 ] || { [ "$major" -eq 1 ] && [ "$minor" -lt 89 ]; }; then
    fail "Установлен Rust $release. Нужен Rust 1.89 или новее."
fi
case "$host" in
    *-apple-darwin) ;;
    *) fail "Компилятор Rust рассчитан на $host. Нужен Rust для macOS." ;;
esac
rust_libdir=$("$rustc_path" --print target-libdir) ||
    fail "Не удалось найти каталог стандартной библиотеки Rust."
[ -n "$rust_libdir" ] || fail "Не удалось найти каталог стандартной библиотеки Rust."
for standard_library in "$rust_libdir"/libstd-*.rlib; do
    [ -f "$standard_library" ] || fail "Не установлена стандартная библиотека Rust для $host."
    break
done
# Cargo must use the same compiler as the preflight.
export RUSTC="$rustc_path"

cargo_path=$(command -v cargo) || fail "Не найден cargo. $rust_help"
cargo_version=$("$cargo_path" --version 2>&1) || fail "cargo не запускается ($cargo_path). $cargo_version"

command -v xcrun >/dev/null 2>&1 || fail "Не найден xcrun. Установи Xcode Command Line Tools командой xcode-select --install."
sdk=$(xcrun --sdk macosx --show-sdk-path 2>&1) ||
    fail "SDK macOS недоступен. Проверь Xcode Command Line Tools. $sdk"
clang_path=$(xcrun --sdk macosx --find clang 2>&1) ||
    fail "Clang недоступен. Проверь Xcode Command Line Tools. $clang_path"
[ -d "$sdk" ] && "$clang_path" --version >/dev/null 2>&1 ||
    fail "Не удалось использовать Clang или SDK macOS."
for framework in Cocoa AudioToolbox DiskArbitration IOKit Security; do
    [ -d "$sdk/System/Library/Frameworks/$framework.framework" ] ||
        fail "В SDK macOS отсутствует фреймворк $framework."
done
command -v codesign >/dev/null 2>&1 || fail "Не найден codesign."

printf 'Rust %s (%s)\n%s (%s)\nClang %s\nSDK macOS %s\n' \
    "$release" "$rustc_path" "$cargo_version" "$cargo_path" "$clang_path" "$sdk"
if [ "$check_only" = --check ]; then
    printf 'Зависимости сборки доступны.\n'
    exit 0
fi

export MACOSX_DEPLOYMENT_TARGET=12.0
"$cargo_path" build --release --offline
build_dir=${CARGO_TARGET_DIR:-target}
app="$build_dir/iPodFS.app"
mkdir -p "$app/Contents/MacOS"
cp macos/Info.plist "$app/Contents/Info.plist"
"$clang_path" -isysroot "$sdk" -std=c11 -fobjc-arc -Wall -Wextra -Werror -O2 macos/main.m \
    "$build_dir/release/libipodfs.a" \
    -framework Cocoa -framework AudioToolbox \
    -framework DiskArbitration -framework IOKit -framework Security \
    -o "$app/Contents/MacOS/iPodFS"
codesign --force --sign - "$app"
printf '%s\n' "$app"
