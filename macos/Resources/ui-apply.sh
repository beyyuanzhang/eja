#!/bin/bash
set -euo pipefail

UI_DIR="$1"
shift
RESOURCES="$(cd "$(dirname "$0")" && pwd)"
TEMPLATE="$RESOURCES/ui-template"
SOURCE="$UI_DIR/Sources/ejaApp"
FACTORY_DIGEST="$(shasum -a 256 "$RESOURCES/../MacOS/libejaUI.dylib" | cut -d' ' -f1)"
CACHE="$UI_DIR/.eja-ui-$FACTORY_DIGEST.dylib"
ENABLED="$UI_DIR/.custom-ui"

mkdir -p "$UI_DIR"
exec 9>>"$UI_DIR/.swap.lock"
if ! /usr/bin/lockf -s -t 0 9; then
    echo "界面正在构建，请稍后重试。" >&2
    exit 1
fi

WORK=""
trap 'if [ -n "$WORK" ]; then rm -rf "$WORK"; fi' EXIT
trap 'exit 1' HUP INT TERM

stage() {
    if [ -z "$WORK" ]; then WORK="$(mktemp -d "$UI_DIR/.apply.XXXXXX")"; fi
}

legacy_custom_ui() {
    [ -d "$SOURCE" ] || return 1
    local snapshot
    if [ ! -f "$UI_DIR/libejaUI.dylib" ]; then
        for snapshot in "$UI_DIR"/.versions/[0-9]*/ejaApp; do
            if [ -d "$snapshot" ]; then break; fi
        done
        [ -d "$snapshot" ] || return 1
    fi
    if diff -qr -x .DS_Store "$TEMPLATE/Sources/ejaApp" "$SOURCE" >/dev/null; then
        return 1
    fi
    if [ -n "$(find "$SOURCE"/. -type l -print -quit)" ]; then return 0; fi
    local digest
    digest="$(cd "$SOURCE" && find . -type f ! -name .DS_Store -print0 |
        LC_ALL=C sort -z | xargs -0 shasum -a 256 | shasum -a 256 | cut -d' ' -f1)"
    ! grep -qFx "$digest" "$RESOURCES/legacy-ui-digests.txt"
}

case "${1-}" in
    --prepare|--safe)
        wrapper="$(printf '#!/bin/bash\nexec %q %q "$@"\n' "$0" "$UI_DIR")"
        if [ ! -x "$UI_DIR/apply.sh" ] || [ "$(cat "$UI_DIR/apply.sh")" != "$wrapper" ]; then
            stage
            printf '%s\n' "$wrapper" > "$WORK/apply.sh"
            chmod 755 "$WORK/apply.sh"
            mv -f "$WORK/apply.sh" "$UI_DIR/apply.sh"
        fi
        [ "$1" != "--safe" ] && [ -d "$SOURCE" ] || exit 0
        [ -f "$ENABLED" ] || legacy_custom_ui || exit 0
        [ ! -f "$CACHE" ] || exit 0
        ;;
    --init)
        [ "$#" -eq 1 ] || exit 2
        if [ ! -e "$SOURCE" ] && [ ! -L "$SOURCE" ]; then
            stage
            cp -R "$TEMPLATE/Sources/ejaApp" "$WORK/ejaApp"
            mkdir -p "$(dirname "$SOURCE")"
            mv "$WORK/ejaApp" "$SOURCE"
        fi
        printf '%s\n' "$SOURCE"
        exit 0
        ;;
    "")
        [ "$#" -eq 0 ] || exit 2
        ;;
    *)
        echo '用法：apply.sh [--init]' >&2
        exit 2
        ;;
esac

if [ ! -d "$SOURCE" ]; then
    echo '先运行 apply.sh --init 创建界面源码。' >&2
    exit 1
fi
stage
PACKAGE="$WORK/package"
mkdir -p "$PACKAGE/Sources"
cp "$TEMPLATE/Package.swift" "$PACKAGE/"
cp -R "$TEMPLATE/Sources/ejaClient" "$TEMPLATE/Sources/ejaLauncher" "$PACKAGE/Sources/"
mkdir "$PACKAGE/Sources/ejaApp"
cp -R "$SOURCE/." "$PACKAGE/Sources/ejaApp/"
cp -R "$TEMPLATE/Tests" "$PACKAGE/"
swift build --package-path "$PACKAGE" --product ejaUI --disable-sandbox
BIN="$(swift build --package-path "$PACKAGE" --product ejaUI --disable-sandbox --show-bin-path)/libejaUI.dylib"
cp "$BIN" "$WORK/libejaUI.dylib"
codesign --force --sign - "$WORK/libejaUI.dylib"
if ! diff -qr -x .DS_Store "$SOURCE" "$PACKAGE/Sources/ejaApp" >/dev/null; then
    echo "构建期间界面源码已变化，请重新应用。" >&2
    exit 1
fi
touch "$ENABLED"
mv -f "$WORK/libejaUI.dylib" "$CACHE"
for old in "$UI_DIR"/.eja-ui-*.dylib; do
    if [ "$old" != "$CACHE" ]; then rm -f "$old"; fi
done
