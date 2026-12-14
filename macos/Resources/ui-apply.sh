#!/bin/bash
# The shell always comes from the installed app. Custom code is the surface.
# ui/.base is the parent: keep a file one side changed, and stop if both did.
set -euo pipefail

UI_DIR="$1"
shift
RESOURCES="$(cd "$(dirname "$0")" && pwd)"
TEMPLATE="$RESOURCES/ui-template"
FACTORY_APP="$TEMPLATE/Sources/ejaApp"
FACTORY_SHELL="$FACTORY_APP/Shell"
FACTORY_SURFACE="$FACTORY_APP/Surface"
SURFACE="$UI_DIR/Sources/ejaSurface"
BASE="$UI_DIR/.base"
OLD="$UI_DIR/Sources/ejaApp"
FACTORY_DIGEST="$(shasum -a 256 "$RESOURCES/../MacOS/libejaUI.dylib" | cut -d' ' -f1)"
CACHE="$UI_DIR/.eja-ui-$FACTORY_DIGEST.dylib"
ENABLED="$UI_DIR/.custom-ui"
CONFLICTS="$UI_DIR/conflicts"

mkdir -p "$UI_DIR"
exec 9>>"$UI_DIR/.swap.lock"
if ! /usr/bin/lockf -s -t 0 9; then
    echo "界面正在构建，请稍后重试。" >&2
    exit 1
fi

WORK=""
trap 'if [ -n "$WORK" ]; then rm -rf "$WORK"; fi' EXIT
trap 'exit 1' HUP INT TERM

die() {
    echo "$1" >&2
    exit 1
}

stage() {
    if [ -z "$WORK" ]; then
        WORK="$(mktemp -d "$UI_DIR/.apply.XXXXXX")"
    fi
}

reject_symlink() {
    local path="$1" label="$2"
    if [ -L "$path" ]; then
        die "拒绝符号链接：$label"
    fi
    if [ -d "$path" ] && [ -n "$(find "$path" -type l -print -quit)" ]; then
        die "拒绝符号链接：$label"
    fi
}

require_template() {
    if [ ! -d "$FACTORY_SHELL" ] || [ ! -d "$FACTORY_SURFACE" ]; then
        die "应用模板缺少壳层或界面。"
    fi
    reject_symlink "$FACTORY_SHELL" "Shell"
    reject_symlink "$FACTORY_SURFACE" "Surface"
}

list_rel() {
    local root="$1"
    if [ ! -d "$root" ]; then
        return 0
    fi
    (
        cd "$root"
        find . \( -name .DS_Store \) -prune -o -mindepth 1 -print
    ) | sed 's|^\./||' | LC_ALL=C sort
}

same_path() {
    local a="$1" b="$2"
    if [ ! -e "$a" ] && [ ! -e "$b" ]; then
        return 0
    fi
    if [ ! -e "$a" ] || [ ! -e "$b" ]; then
        return 1
    fi
    if [ -d "$a" ] && [ -d "$b" ]; then
        return 0
    fi
    if [ -f "$a" ] && [ -f "$b" ]; then
        if cmp -s "$a" "$b"; then
            return 0
        fi
        return 1
    fi
    return 1
}

place_entry() {
    local src="$1" dest="$2"
    if [ ! -e "$src" ]; then
        return 0
    fi
    if [ -d "$src" ]; then
        mkdir -p "$dest"
        return 0
    fi
    if [ -f "$src" ]; then
        mkdir -p "$(dirname "$dest")"
        cp "$src" "$dest"
        return 0
    fi
    die "无法复制：$src"
}

tree_digest() {
    local root="$1"
    (
        cd "$root"
        find . -type f ! -name .DS_Store -print0 | LC_ALL=C sort -z | xargs -0 shasum -a 256 | shasum -a 256 | cut -d' ' -f1
    )
}

legacy_tree_is_custom() {
    local tree="$1" snapshot="" found=1 digest=""
    [ -d "$tree" ] || return 1
    if [ ! -f "$UI_DIR/libejaUI.dylib" ]; then
        for snapshot in "$UI_DIR"/.versions/[0-9]*/ejaApp; do
            if [ -d "$snapshot" ]; then
                found=0
                break
            fi
        done
        [ "$found" -eq 0 ] || return 1
    fi
    if diff -qr -x .DS_Store "$FACTORY_APP" "$tree" >/dev/null; then
        return 1
    fi
    if [ -n "$(find "$tree" -type l -print -quit)" ]; then
        return 0
    fi
    digest="$(tree_digest "$tree")"
    if grep -qFx "$digest" "$RESOURCES/legacy-ui-digests.txt"; then
        return 1
    fi
    return 0
}

legacy_custom_ui() {
    if [ -d "$SURFACE" ]; then
        return 1
    fi
    legacy_tree_is_custom "$OLD"
}

refresh_wrapper() {
    local wrapper
    wrapper="$(printf '#!/bin/bash\nexec %q %q "$@"\n' "$0" "$UI_DIR")"
    if [ ! -x "$UI_DIR/apply.sh" ] || [ "$(cat "$UI_DIR/apply.sh")" != "$wrapper" ]; then
        stage
        printf '%s\n' "$wrapper" > "$WORK/apply.sh"
        chmod 755 "$WORK/apply.sh"
        mv -f "$WORK/apply.sh" "$UI_DIR/apply.sh"
    fi
}

replace_dir() {
    local src="$1" dest="$2" backup
    mkdir -p "$(dirname "$dest")"
    backup="$WORK/replaced-$(basename "$dest")"
    rm -rf "$backup"
    if [ -e "$dest" ] || [ -L "$dest" ]; then
        mv "$dest" "$backup"
    fi
    if ! mv "$src" "$dest"; then
        if [ -e "$backup" ] || [ -L "$backup" ]; then
            mv "$backup" "$dest"
        fi
        die "无法更新界面源码。"
    fi
}

publish_trees() {
    mkdir -p "$WORK/new-base"
    cp -R "$FACTORY_SURFACE/." "$WORK/new-base/"
    replace_dir "$WORK/merged" "$SURFACE"
    replace_dir "$WORK/new-base" "$BASE"
}

retire_old() {
    local dest
    if [ -e "$OLD" ] || [ -L "$OLD" ]; then
        reject_symlink "$OLD" "Sources/ejaApp"
        dest="$UI_DIR/Sources/ejaApp.previous"
        if [ -e "$dest" ] || [ -L "$dest" ]; then
            dest="$UI_DIR/Sources/ejaApp.previous.$$"
        fi
        mv "$OLD" "$dest"
    fi
}

overlay_mapped() {
    local src="$1" dest="$2" rel mapped
    list_rel "$src" > "$WORK/legacy-paths"
    while IFS= read -r rel; do
        [ -n "$rel" ] || continue
        case "$rel" in
            Shell|Shell/*|ejaApp.swift|Root.swift|ContentView.swift|Surface|Surface/*) continue ;;
        esac
        place_entry "$src/$rel" "$dest/$rel"
    done < "$WORK/legacy-paths"
    while IFS= read -r rel; do
        [ -n "$rel" ] || continue
        case "$rel" in
            Surface/*) mapped="${rel#Surface/}" ;;
            *) continue ;;
        esac
        [ -n "$mapped" ] || continue
        case "$mapped" in
            Shell|Shell/*|ejaApp.swift|Root.swift|ContentView.swift) continue ;;
        esac
        place_entry "$src/$rel" "$dest/$mapped"
    done < "$WORK/legacy-paths"
}

overlay_direct() {
    local src="$1" dest="$2" rel
    list_rel "$src" > "$WORK/direct-paths"
    while IFS= read -r rel; do
        [ -n "$rel" ] || continue
        place_entry "$src/$rel" "$dest/$rel"
    done < "$WORK/direct-paths"
}

adopt_into() {
    local dest="$1"
    mkdir -p "$dest"
    cp -R "$FACTORY_SURFACE/." "$dest/"
    if [ -d "$SURFACE" ]; then
        overlay_direct "$SURFACE" "$dest"
    elif [ -d "$OLD" ]; then
        overlay_mapped "$OLD" "$dest"
    else
        die "先运行 apply.sh --init 创建界面源码。"
    fi
}

merge_trees() {
    local dest="$1" rel base_p ours_p theirs_p
    : > "$WORK/conflict-list"
    {
        list_rel "$BASE"
        list_rel "$SURFACE"
        list_rel "$FACTORY_SURFACE"
    } | LC_ALL=C sort -u > "$WORK/paths"
    while IFS= read -r rel; do
        [ -n "$rel" ] || continue
        base_p="$BASE/$rel"
        ours_p="$SURFACE/$rel"
        theirs_p="$FACTORY_SURFACE/$rel"
        if same_path "$ours_p" "$base_p"; then
            place_entry "$theirs_p" "$dest/$rel"
        elif same_path "$theirs_p" "$base_p"; then
            place_entry "$ours_p" "$dest/$rel"
        elif same_path "$ours_p" "$theirs_p"; then
            place_entry "$ours_p" "$dest/$rel"
        else
            printf '%s\n' "$rel" >> "$WORK/conflict-list"
        fi
    done < "$WORK/paths"
}

fail_conflict() {
    reject_symlink "$CONFLICTS" "conflicts"
    cp "$WORK/conflict-list" "$CONFLICTS"
    if [ -L "$CACHE" ] || [ -e "$CACHE" ]; then
        rm -f "$CACHE"
    fi
    echo "界面与当前版本冲突，已保留本地源码并改用出厂界面：" >&2
    local rel
    while IFS= read -r rel; do
        printf '  %s\n' "$rel" >&2
    done < "$WORK/conflict-list"
    exit 1
}

prepare_sources() {
    stage
    mkdir -p "$WORK/merged"
    if [ -L "$BASE" ] || [ -L "$SURFACE" ] || [ -L "$OLD" ]; then
        die "拒绝符号链接：界面源码"
    fi
    if [ -d "$BASE" ]; then
        if [ ! -d "$SURFACE" ]; then
            die "界面源码缺失。"
        fi
        reject_symlink "$BASE" "ui/.base"
        reject_symlink "$SURFACE" "Sources/ejaSurface"
        merge_trees "$WORK/merged"
        if [ -s "$WORK/conflict-list" ]; then
            fail_conflict
        fi
    else
        if [ -e "$BASE" ]; then
            die "界面父本损坏。"
        fi
        if [ -d "$SURFACE" ]; then
            reject_symlink "$SURFACE" "Sources/ejaSurface"
        elif [ -d "$OLD" ]; then
            reject_symlink "$OLD" "Sources/ejaApp"
        elif [ -e "$SURFACE" ] || [ -e "$OLD" ]; then
            die "界面源码损坏。"
        else
            die "先运行 apply.sh --init 创建界面源码。"
        fi
        adopt_into "$WORK/merged"
    fi
    publish_trees
}

assemble_and_compile() {
    local package="$WORK/package" name bin old
    mkdir -p "$package/Sources/ejaApp/Surface"
    cp "$TEMPLATE/Package.swift" "$package/"
    for name in ejaClient ejaLauncher ejaDigest; do
        if [ -d "$TEMPLATE/Sources/$name" ]; then
            cp -R "$TEMPLATE/Sources/$name" "$package/Sources/$name"
        fi
    done
    cp -R "$FACTORY_SHELL" "$package/Sources/ejaApp/Shell"
    cp -R "$SURFACE/." "$package/Sources/ejaApp/Surface/"
    cp -R "$TEMPLATE/Tests" "$package/"
    swift build --package-path "$package" --product ejaUI --disable-sandbox
    bin="$(swift build --package-path "$package" --product ejaUI --disable-sandbox --show-bin-path)/libejaUI.dylib"
    if ! diff -qr -x .DS_Store "$SURFACE" "$package/Sources/ejaApp/Surface" >/dev/null; then
        die "构建期间界面源码已变化，请重新应用。"
    fi
    cp "$bin" "$WORK/libejaUI.dylib"
    codesign --force --sign - "$WORK/libejaUI.dylib"
    rm -f "$CONFLICTS"
    retire_old
    if [ -L "$ENABLED" ]; then
        die "拒绝符号链接：.custom-ui"
    fi
    touch "$ENABLED"
    if [ -L "$CACHE" ]; then
        rm -f "$CACHE"
    fi
    mv -f "$WORK/libejaUI.dylib" "$CACHE"
    for old in "$UI_DIR"/.eja-ui-*.dylib; do
        if [ -e "$old" ] && [ "$old" != "$CACHE" ]; then
            rm -f "$old"
        fi
    done
}

build_enabled() {
    require_template
    if [ ! -f "$ENABLED" ] && legacy_custom_ui; then
        if [ -L "$ENABLED" ]; then
            die "拒绝符号链接：.custom-ui"
        fi
        touch "$ENABLED"
    fi
    prepare_sources
    assemble_and_compile
}

init_surface() {
    require_template
    if [ -L "$SURFACE" ] || { [ -e "$SURFACE" ] && [ ! -d "$SURFACE" ]; }; then
        die "界面源码损坏。"
    fi
    if [ -d "$SURFACE" ]; then
        printf '%s\n' "$SURFACE"
        return 0
    fi
    stage
    mkdir -p "$WORK/merged"
    if [ -d "$OLD" ] || [ -L "$OLD" ]; then
        reject_symlink "$OLD" "Sources/ejaApp"
        adopt_into "$WORK/merged"
        publish_trees
        retire_old
    else
        cp -R "$FACTORY_SURFACE/." "$WORK/merged/"
        publish_trees
    fi
    printf '%s\n' "$SURFACE"
}

case "${1-}" in
    --prepare|--safe)
        refresh_wrapper
        if [ "$1" = "--safe" ]; then
            exit 0
        fi
        if [ ! -f "$ENABLED" ] && ! legacy_custom_ui; then
            exit 0
        fi
        if [ -f "$CACHE" ]; then
            exit 0
        fi
        ;;
    --init)
        [ "$#" -eq 1 ] || exit 2
        init_surface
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

build_enabled
