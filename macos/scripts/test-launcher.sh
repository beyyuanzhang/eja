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
SURFACE="$UI/Sources/ejaSurface"
BASE="$UI/.base"
OLD="$UI/Sources/ejaApp"
TOOLS="$FIXTURE/tools"
EXPECT="$FIXTURE/expect-surface"
mkdir -p "$MACOS" "$TOOLS" \
    "$TEMPLATE/Sources/ejaApp/Shell" "$TEMPLATE/Sources/ejaApp/Surface" \
    "$TEMPLATE/Sources/ejaClient" "$TEMPLATE/Sources/ejaLauncher" "$TEMPLATE/Tests"
cp "${1:?Provide the path to the built launcher}" "$MACOS/ejaApp"
cp "$(dirname "$0")/../Resources/"{ui-apply.sh,legacy-ui-digests.txt} "$RESOURCES/"
chmod +x "$RESOURCES/ui-apply.sh"
printf 'shell-v1\n' > "$TEMPLATE/Sources/ejaApp/Shell/shell"
printf 'fresh starter\n' > "$TEMPLATE/Sources/ejaApp/Surface/version"
printf 'note-v1\n' > "$TEMPLATE/Sources/ejaApp/Surface/note"
printf 'factory content\n' > "$TEMPLATE/Sources/ejaApp/Surface/ContentView.swift"
printf 'factory root\n' > "$TEMPLATE/Sources/ejaApp/Surface/Root.swift"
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

stage_expect() {
    local version="$1" note="$2" extra="${3-}" mine="${4-}"
    rm -rf "$EXPECT"
    mkdir -p "$EXPECT"
    cp -R "$TEMPLATE/Sources/ejaApp/Surface/." "$EXPECT/"
    printf '%s\n' "$version" > "$EXPECT/version"
    printf '%s\n' "$note" > "$EXPECT/note"
    if [ -n "$extra" ]; then
        printf '%s\n' "$extra" > "$EXPECT/extra"
    fi
    if [ -n "$mine" ]; then
        printf '%s\n' "$mine" > "$EXPECT/mine"
    fi
    export EJA_EXPECT_SURFACE="$EXPECT"
}

build_ui "$MACOS/libejaUI.dylib" 'puts("factory");'
build_ui "$FIXTURE/custom.dylib" 'puts("custom");'
export EJA_FIXTURE="$FIXTURE" EJA_SOURCE="$SURFACE" EJA_TEMPLATE="$TEMPLATE"
export EJA_SWIFT_FORBIDDEN=0 EJA_BUILD_FAIL=0 EJA_BUILD_EDIT=0
cat > "$TOOLS/swift" <<'SWIFT'
#!/bin/sh
set -eu
if [ "${EJA_SWIFT_FORBIDDEN:-0}" = 1 ]; then
    echo "swift invoked during conflict" >&2
    exit 3
fi
package="$3"
[ "$(cat "$package/Sources/ejaClient/interface")" = official ]
if ! diff -qr "$EJA_TEMPLATE/Sources/ejaApp/Shell" "$package/Sources/ejaApp/Shell" >&2; then
    echo "shell mismatch" >&2
    exit 1
fi
if ! diff -qr "${EJA_EXPECT_SURFACE:?missing expect surface}" "$package/Sources/ejaApp/Surface" >&2; then
    echo "surface mismatch" >&2
    exit 1
fi
[ ! -e "$package/Sources/ejaApp/ejaApp.swift" ]
if [ "${EJA_BUILD_FAIL:-0}" != 0 ]; then
    exit 42
fi
mkdir -p "$package/out"
cp "$EJA_FIXTURE/custom.dylib" "$package/out/libejaUI.dylib"
if [ "${EJA_BUILD_EDIT:-0}" = 1 ]; then
    printf 'draft changed\n' > "$EJA_SOURCE/version"
fi
case "$*" in
    *--show-bin-path*) printf '%s\n' "$package/out" ;;
esac
SWIFT
printf '#!/bin/sh\nexit 0\n' > "$TOOLS/codesign"
chmod +x "$TOOLS/"{swift,codesign}
export PATH="$TOOLS:$PATH"
CACHE="$UI/.eja-ui-$(digest "$MACOS/libejaUI.dylib").dylib"

# Launching and seeding a draft are separate from activating it.
test "$(launch)" = factory
test -x "$UI/apply.sh"
test ! -e "$SURFACE"
test ! -e "$OLD"
test "$("$UI/apply.sh" --init)" = "$SURFACE"
test "$(cat "$SURFACE/version")" = 'fresh starter'
test "$(cat "$SURFACE/note")" = 'note-v1'
test "$(cat "$SURFACE/ContentView.swift")" = 'factory content'
test "$(cat "$SURFACE/Root.swift")" = 'factory root'
test "$(cat "$BASE/version")" = 'fresh starter'
test "$(cat "$BASE/note")" = 'note-v1'
test ! -e "$SURFACE/Shell"
test ! -e "$UI/Sources/ejaApp"
printf 'user draft\n' > "$SURFACE/version"
test "$("$UI/apply.sh" --init)" = "$SURFACE"
test "$(cat "$SURFACE/version")" = 'user draft'
test "$(cat "$BASE/version")" = 'fresh starter'
test "$(launch)" = factory
test ! -e "$CACHE"
test ! -e "$UI/.custom-ui"

# An old factory snapshot stays on the factory UI. The new surface is absent here.
rm -rf "$SURFACE" "$BASE"
mkdir -p "$OLD"
printf 'previous factory\n' > "$OLD/version"
cp "$FIXTURE/custom.dylib" "$UI/libejaUI.dylib"
(
    cd "$OLD"
    shasum -a 256 ./version | shasum -a 256 | cut -d' ' -f1
) >> "$RESOURCES/legacy-ui-digests.txt"
test "$(launch)" = factory
test ! -e "$UI/.custom-ui"
test "$(cat "$OLD/version")" = 'previous factory'
test ! -e "$SURFACE"

# A previously built custom UI migrates onto the factory surface and keeps user files.
printf 'user edit\n' > "$OLD/version"
printf 'shell hack\n' > "$OLD/ejaApp.swift"
printf 'old content\n' > "$OLD/ContentView.swift"
printf 'old root\n' > "$OLD/Root.swift"
mkdir -p "$OLD/Shell"
printf 'shell hack\n' > "$OLD/Shell/shell"
mkdir -p "$UI/Sources/ejaClient" "$UI/.versions/20261130/ejaApp"
printf 'stale client\n' > "$UI/Sources/ejaClient/interface"
printf 'previous edit\n' > "$UI/.versions/20261130/ejaApp/version"
stage_expect "user edit" "note-v1"
test "$(launch)" = custom
test -f "$UI/.custom-ui"
test "$(cat "$SURFACE/version")" = 'user edit'
test "$(cat "$SURFACE/note")" = 'note-v1'
test "$(cat "$SURFACE/ContentView.swift")" = 'factory content'
test "$(cat "$SURFACE/Root.swift")" = 'factory root'
test ! -e "$SURFACE/ejaApp.swift"
test ! -e "$SURFACE/Shell"
test ! -e "$OLD"
test "$(cat "$UI/Sources/ejaApp.previous/version")" = 'user edit'
test "$(cat "$UI/Sources/ejaApp.previous/ejaApp.swift")" = 'shell hack'
test "$(cat "$UI/Sources/ejaApp.previous/ContentView.swift")" = 'old content'
test "$(cat "$UI/Sources/ejaApp.previous/Root.swift")" = 'old root'
test "$(cat "$UI/Sources/ejaApp.previous/Shell/shell")" = 'shell hack'
test "$(cat "$BASE/version")" = 'fresh starter'
test "$(cat "$BASE/note")" = 'note-v1'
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
test "$(cat "$SURFACE/version")" = 'draft changed'
test "$(cat "$BASE/version")" = 'fresh starter'
test "$(launch)" = custom
test "$(eja_SAFE_MODE=1 launch)" = factory

# A factory-only edit is inherited. A user-only edit stays. A factory shell replaces nothing local.
printf 'note-v2\n' > "$TEMPLATE/Sources/ejaApp/Surface/note"
printf 'shell-v2\n' > "$TEMPLATE/Sources/ejaApp/Shell/shell"
printf 'only factory\n' > "$TEMPLATE/Sources/ejaApp/Surface/extra"
printf 'only user\n' > "$SURFACE/mine"
stage_expect "draft changed" "note-v2" "only factory" "only user"
"$UI/apply.sh"
test "$(cat "$SURFACE/version")" = 'draft changed'
test "$(cat "$SURFACE/note")" = 'note-v2'
test "$(cat "$SURFACE/extra")" = 'only factory'
test "$(cat "$SURFACE/mine")" = 'only user'
test "$(cat "$BASE/note")" = 'note-v2'
test "$(cat "$BASE/extra")" = 'only factory'
test "$(cat "$BASE/version")" = 'fresh starter'
test ! -e "$BASE/mine"
test ! -e "$SURFACE/Shell"

rm -f "$TEMPLATE/Sources/ejaApp/Surface/extra"
stage_expect "draft changed" "note-v2" "" "only user"
"$UI/apply.sh"
test ! -e "$SURFACE/extra"
test ! -e "$BASE/extra"
test "$(cat "$SURFACE/mine")" = 'only user'
test "$(cat "$SURFACE/note")" = 'note-v2'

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

# Both sides changed the same file: keep the source and parent, drop the cache, use the factory UI.
cp "$SURFACE/version" "$FIXTURE/version.before"
cp "$BASE/version" "$FIXTURE/base-version.before"
cp "$BASE/note" "$FIXTURE/base-note.before"
printf 'factory rewrote version\n' > "$TEMPLATE/Sources/ejaApp/Surface/version"
export EJA_SWIFT_FORBIDDEN=1
if "$UI/apply.sh"; then
    echo "conflict should fail" >&2
    exit 1
fi
test "$(cat "$SURFACE/version")" = "$(cat "$FIXTURE/version.before")"
test "$(cat "$BASE/version")" = "$(cat "$FIXTURE/base-version.before")"
test "$(cat "$BASE/note")" = "$(cat "$FIXTURE/base-note.before")"
test "$(cat "$SURFACE/mine")" = 'only user'
grep -qx 'version' "$UI/conflicts"
test "$(wc -l < "$UI/conflicts" | tr -d ' ')" = 1
test ! -e "$NEXT_CACHE"
test "$(launch)" = factory-v2
test "$(cat "$SURFACE/version")" = "$(cat "$FIXTURE/version.before")"
test -f "$UI/conflicts"

# Adopting an old tree skips its shell. A symlink is refused without changing the source.
SIDE="$FIXTURE/side data"
mkdir -p "$SIDE/Sources/ejaApp/Shell" "$SIDE/Sources/ejaApp/Surface"
printf 'old shell\n' > "$SIDE/Sources/ejaApp/ejaApp.swift"
printf 'old shell\n' > "$SIDE/Sources/ejaApp/Shell/shell"
printf 'old version\n' > "$SIDE/Sources/ejaApp/version"
printf 'old root\n' > "$SIDE/Sources/ejaApp/Root.swift"
printf 'old content\n' > "$SIDE/Sources/ejaApp/Surface/ContentView.swift"
printf 'nested\n' > "$SIDE/Sources/ejaApp/Surface/note"
test "$("$RESOURCES/ui-apply.sh" "$SIDE" --init)" = "$SIDE/Sources/ejaSurface"
test "$(cat "$SIDE/Sources/ejaSurface/version")" = 'old version'
test "$(cat "$SIDE/Sources/ejaSurface/note")" = 'nested'
test "$(cat "$SIDE/Sources/ejaSurface/Root.swift")" = 'factory root'
test "$(cat "$SIDE/Sources/ejaSurface/ContentView.swift")" = 'factory content'
test ! -e "$SIDE/Sources/ejaSurface/ejaApp.swift"
test ! -e "$SIDE/Sources/ejaSurface/Shell"
test "$(cat "$SIDE/Sources/ejaApp.previous/ejaApp.swift")" = 'old shell'
test "$(cat "$SIDE/Sources/ejaApp.previous/Root.swift")" = 'old root'
test "$(cat "$SIDE/Sources/ejaApp.previous/Surface/ContentView.swift")" = 'old content'
test "$(cat "$SIDE/.base/version")" = "$(cat "$TEMPLATE/Sources/ejaApp/Surface/version")"
test "$(cat "$SIDE/.base/note")" = "$(cat "$TEMPLATE/Sources/ejaApp/Surface/note")"
printf 'edited\n' > "$SIDE/Sources/ejaSurface/version"
test "$("$RESOURCES/ui-apply.sh" "$SIDE" --init)" = "$SIDE/Sources/ejaSurface"
test "$(cat "$SIDE/Sources/ejaSurface/version")" = 'edited'

LINK="$FIXTURE/link data"
mkdir -p "$LINK/Sources/ejaSurface" "$LINK/.base"
printf 'keep\n' > "$LINK/Sources/ejaSurface/version"
ln -s version "$LINK/Sources/ejaSurface/alias"
cp -R "$TEMPLATE/Sources/ejaApp/Surface/." "$LINK/.base/"
if "$RESOURCES/ui-apply.sh" "$LINK"; then
    echo "symlink should fail" >&2
    exit 1
fi
test "$(cat "$LINK/Sources/ejaSurface/version")" = keep
test -L "$LINK/Sources/ejaSurface/alias"
test ! -e "$LINK/.custom-ui"
