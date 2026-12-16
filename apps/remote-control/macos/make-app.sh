#!/bin/bash
# Wraps a macOS remote-control binary into "Remote Control.app" (Info.plist,
# icon, code signature). macOS grants Screen Recording and Accessibility to
# the app, so hosting needs the bundle; viewing works from the bare binary too.
#
#   apps/remote-control/macos/make-app.sh [binary] [output dir]
#
# binary:     default target/debug/remote-control (build it first)
# output dir: default target/macos
# RC_BUILD_VERSION   the version to write (default: the workspace version)
# RC_SIGN_MODE       debug (default for local builds and existing CI artifacts)
#                    or release (requires an explicit signing certificate).
#                    This is independent of Cargo's optimization profile.
# RC_SIGN_IDENTITY   codesign identity. In debug mode, prefer the fixed
#                    dev-cert.sh identity to keep TCC grants, else ad hoc.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../.." && pwd)
bin=${1:-$root/target/debug/remote-control}
out=${2:-$root/target/macos}
version=${RC_BUILD_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)}
mode=${RC_SIGN_MODE-debug}
identity=${RC_SIGN_IDENTITY:-}
sign_args=()
case "$mode" in
    debug)
        dev_kc="$HOME/Library/Keychains/rc-dev-signing.keychain-db"
        dev_pw="$HOME/Library/Keychains/rc-dev-signing.password"
        if [ -z "$identity" ] && [ -f "$dev_kc" ] && [ -f "$dev_pw" ]; then
            security unlock-keychain -p "$(cat "$dev_pw")" "$dev_kc"
            identity="Remote Control Dev"
            sign_args=(--keychain "$dev_kc")
        fi
        identity=${identity:--}
        if [ "$identity" = - ]; then
            echo "warning: debug ad-hoc signature, not for distribution (use RC_SIGN_MODE=release with RC_SIGN_IDENTITY)" >&2
        fi
        ;;
    release)
        if [[ -z "${identity//[[:space:]]/}" || "$identity" = - || "$identity" = "Remote Control Dev" ]]; then
            echo "release signing requires a non-development certificate in RC_SIGN_IDENTITY" >&2
            exit 1
        fi
        ;;
    *) echo "RC_SIGN_MODE must be debug or release" >&2; exit 1 ;;
esac

[ -x "$bin" ] || { echo "no binary at $bin (cargo build -p remote-control first)" >&2; exit 1; }

# Build on the destination filesystem. Nothing touches the old app until
# the new bundle has passed verification.
mkdir -p "$out"
dest="$out/Remote Control.app"
if [[ -L "$dest" || ( -e "$dest" && ! -d "$dest" ) ]]; then
    echo "refusing to replace non-directory or symbolic link: $dest" >&2
    exit 1
fi
tmp=$(mktemp -d "$out/.rc-app.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
trap 'exit 1' HUP INT TERM
app="$tmp/Remote Control.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$bin" "$app/Contents/MacOS/remote-control"
sed "s/@VERSION@/$version/g" "$here/Info.plist" > "$app/Contents/Info.plist"
printf 'APPL????' > "$app/Contents/PkgInfo"

# The icon: the Windows .ico's largest picture, at every size an .icns has.
sips -s format png "$root/apps/remote-control/assets/icon.ico" --out "$tmp/icon.png" >/dev/null
mkdir "$tmp/AppIcon.iconset"
for s in 16 32 128 256 512; do
    sips -z $s $s "$tmp/icon.png" --out "$tmp/AppIcon.iconset/icon_${s}x${s}.png" >/dev/null
    d=$((s * 2))
    sips -z $d $d "$tmp/icon.png" --out "$tmp/AppIcon.iconset/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$tmp/AppIcon.iconset" -o "$app/Contents/Resources/AppIcon.icns"

codesign --force --sign "$identity" ${sign_args[@]+"${sign_args[@]}"} --identifier com.rc.remote-control "$app"
if [ "$mode" = release ]; then
    # Check the result too: a short identity can resolve to the dev certificate.
    codesign --verify --strict -R='certificate leaf[subject.CN] exists and ! (certificate leaf[subject.CN] = "Remote Control Dev")' "$app"
else
    codesign --verify --strict "$app"
fi

# A pair of mv operations leaves a gap. Darwin's RENAME_SWAP atomically
# places the old bundle inside tmp for the EXIT trap. Fail closed if the
# volume cannot exchange directories. RENAME_EXCL protects first install.
/usr/bin/swift - "$app" "$dest" <<'SWIFT'
import Darwin
let src = CommandLine.arguments[1], dst = CommandLine.arguments[2]
let flags = access(dst, F_OK) == 0 ? RENAME_SWAP : RENAME_EXCL
if renamex_np(src, dst, UInt32(flags)) != 0 {
    perror("cannot install Remote Control.app")
    exit(1)
}
SWIFT
echo "$dest ($version, mode: $mode, signed: $identity)"
