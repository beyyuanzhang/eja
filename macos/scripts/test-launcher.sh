#!/usr/bin/env bash
set -euo pipefail

FIXTURE="$(mktemp -d)"
trap 'rm -r "$FIXTURE"' EXIT
APP="$FIXTURE/eja's test.app/Contents"
MACOS="$APP/MacOS"
RESOURCES="$APP/Resources"
TEMPLATE="$RESOURCES/ui-template"
DATA="$FIXTURE/local data"
UI="$DATA/ui"
SOURCE="$UI/Sources/ejaApp"
TOOLS="$FIXTURE/tools"
mkdir -p "$MACOS" "$TOOLS" "$TEMPLATE/Sources/"{ejaApp,ejaClient,ejaLauncher} "$TEMPLATE/Tests"
cp "${1:?Provide the path to the built launcher}" "$MACOS/ejaApp"
cp "$(dirname "$0")/../Resources/"{ui-apply.sh,legacy-ui-digests.txt} "$RESOURCES/"
chmod +x "$RESOURCES/ui-apply.sh"
printf 'fresh starter\n' > "$TEMPLATE/Sources/ejaApp/version"
printf 'official\n' > "$TEMPLATE/Sources/ejaClient/interface"
touch "$TEMPLATE/Package.swift"
cat > "$APP/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>ejaApp</string>
<key>CFBundleIdentifier</key><string>ai.eja.launcher-test</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>
PLIST

build_ui() {
    printf '%s\n' '#include <stdio.h>' '#include <unistd.h>' "void eja_ui_main(void) { $2 }" |
        xcrun clang -x c -dynamiclib -o "$1" -
}

digest() {
    shasum -a 256 "$1" | cut -d' ' -f1
}

launch() {
    "$MACOS/ejaApp" --data-dir "$DATA"
}

build_ui "$MACOS/libejaUI.dylib" 'puts("factory");'
build_ui "$FIXTURE/custom.dylib" 'puts("custom");'
export EJA_FIXTURE="$FIXTURE" EJA_SOURCE="$SOURCE"
cat > "$TOOLS/swift" <<'SWIFT'
#!/bin/sh
set -eu
[ "${EJA_BUILD_FAIL:-0}" = 0 ] || exit 42
package="$3"
[ "$(cat "$package/Sources/ejaClient/interface")" = official ]
[ -f "$package/Sources/ejaApp/version" ]
mkdir -p "$package/out"
cp "$EJA_FIXTURE/custom.dylib" "$package/out/libejaUI.dylib"
if [ "${EJA_BUILD_EDIT:-0}" = 1 ]; then printf 'draft changed\n' > "$EJA_SOURCE/version"; fi
case "$*" in *--show-bin-path*) printf '%s\n' "$package/out";; esac
SWIFT
printf '#!/bin/sh\nexit 0\n' > "$TOOLS/codesign"
chmod +x "$TOOLS/"{swift,codesign}
export PATH="$TOOLS:$PATH"
CACHE="$UI/.eja-ui-$(digest "$MACOS/libejaUI.dylib").dylib"

# Launching and seeding a draft are separate from activating it.
test "$(launch)" = factory
test -x "$UI/apply.sh"
test ! -e "$SOURCE"
"$UI/apply.sh" --init >/dev/null
test "$(cat "$SOURCE/version")" = 'fresh starter'
printf 'user draft\n' > "$SOURCE/version"
"$UI/apply.sh" --init >/dev/null
test "$(cat "$SOURCE/version")" = 'user draft'
test "$(launch)" = factory
test ! -e "$CACHE"

# Even a cached legacy copy of an older factory UI uses the new default.
printf 'previous factory\n' > "$SOURCE/version"
cp "$FIXTURE/custom.dylib" "$UI/libejaUI.dylib"
(
    cd "$SOURCE"
    shasum -a 256 ./version | shasum -a 256 | cut -d' ' -f1
) >> "$RESOURCES/legacy-ui-digests.txt"
test "$(launch)" = factory
test ! -e "$UI/.custom-ui"
test "$(cat "$SOURCE/version")" = 'previous factory'

# A previously built custom UI migrates using the bundled client and keeps user files.
mkdir -p "$UI/Sources/ejaClient" "$UI/.versions/20261130/ejaApp"
printf 'stale client\n' > "$UI/Sources/ejaClient/interface"
printf 'previous edit\n' > "$UI/.versions/20261130/ejaApp/version"
printf 'user edit\n' > "$SOURCE/version"
test "$(launch)" = custom
test -f "$UI/.custom-ui"
test "$(cat "$SOURCE/version")" = 'user edit'
test "$(cat "$UI/Sources/ejaClient/interface")" = 'stale client'
test "$(cat "$UI/.versions/20261130/ejaApp/version")" = 'previous edit'

"$UI/apply.sh"
(
    exec 9>>"$UI/.swap.lock"
    /usr/bin/lockf 9
    if "$UI/apply.sh"; then exit 1; fi
)
if EJA_BUILD_FAIL=1 "$UI/apply.sh"; then exit 1; fi
if EJA_BUILD_EDIT=1 "$UI/apply.sh"; then exit 1; fi
test "$(cat "$SOURCE/version")" = 'draft changed'
test "$(launch)" = custom
test "$(eja_SAFE_MODE=1 launch)" = factory

# A new factory invalidates the cache and a failed rebuild falls back to the new default.
build_ui "$MACOS/libejaUI.dylib" 'puts("factory-v2");'
NEXT_CACHE="$UI/.eja-ui-$(digest "$MACOS/libejaUI.dylib").dylib"
test "$(EJA_BUILD_FAIL=1 launch)" = factory-v2
test -f "$CACHE"
test ! -e "$NEXT_CACHE"
test "$(launch)" = custom
test ! -e "$CACHE"

build_ui "$NEXT_CACHE" '_exit(9);'
EXIT_CODE=0
launch || EXIT_CODE=$?
test "$EXIT_CODE" = 9
test -f "$UI/.booting"
test "$(launch)" = factory-v2
test ! -e "$UI/.booting"
test -f "$NEXT_CACHE"
