#!/usr/bin/env bash
# Run from the repository root. Build for this host, then check the packaged files.
set -euo pipefail

version=$(cargo metadata --locked --format-version 1 --no-deps |
  jq -ej '.packages[] | select(.name == "kotodama-client").version')
if ! cargo metadata --locked --format-version 1 --no-deps --manifest-path app/Cargo.toml |
  jq -e --arg v "$version" --slurpfile nsh app/nsh.json \
    '.packages[0].version == $v and $nsh[0].version == $v' >/dev/null ||
  [[ ${VERSION:-dev} != dev && $VERSION != "v$version" ]]; then
  echo "app/Cargo.toml, app/nsh.json and the release tag must match workspace version $version" >&2
  exit 1
fi
[[ $(nsh --version) == "nsh 0.11.0 "* ]] || { echo "Expected nsh 0.11.0" >&2; exit 1; }

suffix=
case "$(uname -s)" in
  Darwin) platform=macos; targets=(aarch64-apple-darwin x86_64-apple-darwin) ;;
  MINGW*|MSYS*) platform=windows; targets=(x86_64-pc-windows-msvc); suffix=.exe ;;
  Linux) platform=linux; targets=(x86_64-unknown-linux-gnu) ;;
  *) echo "Unsupported platform" >&2; exit 1 ;;
esac

# Same targets and client features as package.sh.
for t in "${targets[@]}"; do
  cargo build --release --locked --target "$t" -p kotodama-client -p kotodama-gateway \
    --features kotodama-client/native,kotodama-client/mic,kotodama-client/speaker,kotodama-client/overlay
done

mkdir -p dist target
out=$(mktemp -d "$PWD/target/app.XXXXXXXX")
staged=
cleanup() {
  rm -rf "$out"
  if [[ $staged ]]; then
    rm -f "app/bin/kotodama$suffix" "app/bin/kotodama-gateway$suffix"
    rmdir app/bin
  fi
}
trap cleanup EXIT
if [[ $platform != macos ]]; then
  # NSH copies the two assets, relative to nsh.json, into nsh/assets/bin.
  mkdir app/bin
  staged=1
  for b in kotodama kotodama-gateway; do
    cp "target/${targets[0]}/release/$b$suffix" app/bin/
  done
fi

config="$out/test.toml"
printf '[client]\nscreen="synthetic"\nlive=false\nmic=false\nspeaker=false\nkill_switch=false\n[gateway]\nmodel="mock"\n' > "$config"
check_children() {
  local b result
  for b in kotodama kotodama-gateway; do
    result=$("$1/$b$suffix" --config "$config" --version)
    echo "$result"
    test "${result%$'\r'}" = "$b $version"
  done
}

check_macos() {
  local app="$1" bin arch ent details
  local contents="$1/Contents"
  test -s "$contents/Resources/AppIcon.icns"
  test -s "$contents/Resources/nsh/app.json"
  test -s "$contents/Resources/en.lproj/InfoPlist.strings"
  test -s "$contents/Resources/zh-Hans.lproj/InfoPlist.strings"
  plutil -convert json -o - "$contents/Info.plist" |
    jq -e --arg v "$version" '.CFBundleShortVersionString == $v and .LSUIElement == true
      and .LSMinimumSystemVersion == "14.0" and (.NSMicrophoneUsageDescription | length > 0)' >/dev/null
  codesign --verify --deep --strict "$app"
  for bin in "$contents/MacOS/Kotodama" "$contents/Helpers/kotodama" \
    "$contents/Helpers/kotodama-gateway" "$contents/Helpers/kotodama-speech"; do
    codesign --verify --strict "$bin"
    for arch in arm64 x86_64; do
      lipo "$bin" -verify_arch "$arch"
      details=$(codesign -dv --arch "$arch" "$bin" 2>&1)
      grep -q 'flags=.*runtime' <<<"$details"
      if [[ $identity != - ]]; then
        grep -q '^Timestamp=' <<<"$details"
      fi
      ent=$(codesign -d --arch "$arch" --entitlements - --xml "$bin" 2>/dev/null)
      if [[ $bin == */kotodama-gateway || $bin == */kotodama-speech ]]; then
        test -z "$ent"
      else
        plutil -convert json -o - - <<<"$ent" |
          jq -e '. == {"com.apple.security.device.audio-input":true}' >/dev/null
      fi
    done
  done
  check_children "$contents/Helpers"
  local protocol
  protocol=$("$contents/Helpers/kotodama-speech" --version </dev/null)
  test "$protocol" = "kotodama-speech 1"
}

check_linux() {
  local dir="$1/usr/lib/dev.kotodama.app"
  test -x "$dir/Kotodama"
  test -s "$dir/nsh/app.json"
  test -s "$1/usr/share/applications/dev.kotodama.app.desktop"
  test -s "$1/usr/share/icons/hicolor/256x256/apps/dev.kotodama.app.png"
  check_children "$dir/nsh/assets/bin"
}

pkg="$PWD/dist/kotodama-app-v$version"
case "$platform" in
  macos)
    nsh package app --target macos --arch universal --out "$out"
    app="$out/Kotodama.app"
    bin="$app/Contents/Helpers"
    mkdir "$bin"
    for b in kotodama kotodama-gateway; do
      lipo -create "target/${targets[0]}/release/$b" "target/${targets[1]}/release/$b" -output "$bin/$b"
    done
    packaging/build-speech.sh "$bin/kotodama-speech"
    # NSH writes the app's entitlements alongside the unsigned bundle.
    identity=${MACOS_SIGN_IDENTITY:--}
    sign=(codesign --force --options runtime --sign "$identity")
    if [[ $identity == - ]]; then sign+=(--timestamp=none); else sign+=(--timestamp); fi
    "${sign[@]}" "$bin/kotodama-gateway"
    "${sign[@]}" "$bin/kotodama-speech"
    "${sign[@]}" --entitlements "$out/Kotodama.entitlements" "$bin/kotodama"
    "${sign[@]}" --entitlements "$out/Kotodama.entitlements" "$app"
    zip="$pkg-macos-universal.zip"
    ditto -c -k --keepParent "$app" "$zip"
    ditto -x -k "$zip" "$out/check"
    check_macos "$out/check/Kotodama.app"
    echo "$zip"
    ;;
  windows)
    nsh package app --target windows --out "$out"
    setup="$pkg-windows-x86_64-setup.exe"
    cp "$out/Kotodama-setup.exe" "$setup"
    (cd "$out" && innounp -x -b -y -dcheck "$setup")
    dir="$out/check/{app}"
    test -s "$dir/Kotodama.exe"
    test -s "$dir/nsh/app.json"
    test -s "$dir/nsh/icon.ico"
    check_children "$dir/nsh/assets/bin"
    echo "$setup"
    ;;
  linux)
    nsh package app --target linux --format appimage --out "$out"
    image="$pkg-linux-x86_64.AppImage"
    cp "$out/Kotodama-x86_64.AppImage" "$image"
    (cd "$out" && "$image" --appimage-extract >/dev/null)
    test -x "$out/squashfs-root/AppRun"
    check_linux "$out/squashfs-root"

    # NSH's .deb would own the package name kotodama and omit the client's libraries.
    # Reuse its AppDir layout with a separate package and launcher.
    root="$out/deb"
    mkdir -p "$root/DEBIAN"
    cp -a "$out/Kotodama.AppDir/usr" "$root/"
    mv "$root/usr/bin/Kotodama" "$root/usr/bin/kotodama-app"
    sed -i 's/^Exec=Kotodama$/Exec=kotodama-app/' "$root/usr/share/applications/dev.kotodama.app.desktop"
    cat > "$root/DEBIAN/control" <<CONTROL
Package: kotodama-app
Version: ${version/-/\~}
Architecture: amd64
Maintainer: Kotodama
Description: Kotodama desktop app, client and gateway
Depends: libc6 (>= 2.39), libgtk-4-1 (>= 4.14), libxcb1, libxcb-randr0, libx11-6, libasound2t64, libpipewire-0.3-0t64, libdbus-1-3, libgbm1, libegl1, libwayland-client0
CONTROL
    deb="$pkg-linux-amd64.deb"
    dpkg-deb --build --root-owner-group "$root" "$deb"
    dpkg-deb --extract "$deb" "$out/check"
    test "$(dpkg-deb --field "$deb" Package)" = kotodama-app
    test -x "$out/check/usr/bin/kotodama-app"
    test ! -e "$out/check/usr/bin/kotodama"
    grep -qx 'Exec=kotodama-app' "$out/check/usr/share/applications/dev.kotodama.app.desktop"
    check_linux "$out/check"
    echo "$image"
    echo "$deb"
    ;;
esac
