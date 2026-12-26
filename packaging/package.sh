#!/usr/bin/env bash
# Builds release binaries and packs them with the default config.
#
#   packaging/package.sh NAME TARGET [TARGET2]
#
# Two targets (macOS) are merged into one universal binary with lipo.
# Env: VERSION (default: dev), MACOS_SIGN_IDENTITY (Developer ID; ad-hoc signing without it).
# Output: dist/kotodama-$VERSION-$NAME.{tar.gz,zip}
set -euo pipefail

name=$1
shift
targets=("$@")
version=${VERSION:-dev}
bins=(kotodama kotodama-gateway kotodama-train)
exe=""
case "${targets[0]}" in *windows*) exe=".exe" ;; esac

for t in "${targets[@]}"; do
  cargo build --release --locked --target "$t" \
    -p kotodama-client -p kotodama-gateway -p kotodama-train \
    --features kotodama-client/native,kotodama-client/mic,kotodama-client/speaker,kotodama-client/overlay
done

pkg="kotodama-$version-$name"
stage="dist/$pkg"
rm -rf "$stage"
mkdir -p "$stage"

for b in "${bins[@]}"; do
  if [ ${#targets[@]} -gt 1 ]; then
    lipo -create -output "$stage/$b" $(for t in "${targets[@]}"; do echo "target/$t/release/$b"; done)
  else
    cp "target/${targets[0]}/release/$b$exe" "$stage/"
  fi
done

if [[ "$name" == macos* ]]; then
  packaging/build-speech.sh "$stage/kotodama-speech"
  bins+=(kotodama-speech)
  for b in "${bins[@]}"; do
    if [ -n "${MACOS_SIGN_IDENTITY:-}" ]; then
      codesign --force --options runtime --timestamp --sign "$MACOS_SIGN_IDENTITY" "$stage/$b"
    else
      codesign --force --sign - "$stage/$b"  # ad-hoc: required to run on Apple silicon
    fi
    codesign --verify --verbose "$stage/$b"
  done
  protocol=$("$stage/kotodama-speech" --version </dev/null)
  test "$protocol" = "kotodama-speech 1"
fi

cp config/kotodama.example.toml "$stage/kotodama.toml"
cp config/policy.example.toml README.md LICENSE THIRD-PARTY.md "$stage/"
cp packaging/INSTALL.md "$stage/"
cp -r licenses "$stage/"
cp docs/virtual-mouse.md "$stage/"
sed 's|](\.\./|](|g' docs/realtime-model-protocol.md > "$stage/realtime-model-protocol.md"
# Retain the original top-level files for existing users, and keep the
# relative links in README and the collaboration guide usable offline.
mkdir -p "$stage/docs/images" "$stage/packaging" "$stage/model_server" "$stage/config" \
  "$stage/crates/kotodama-proto/src" "$stage/crates/kotodama-gateway/examples"
cp docs/{app,architecture,memory,realtime-model-protocol,training,virtual-mouse}.md "$stage/docs/"
# Keep source-only workflow references as paths, without shipping a CI workflow.
sed -E 's@\[([^][]+)\]\(\.\./\.github/([^)]+)\)@\1 (`.github/\2`)@g' docs/development.md > "$stage/docs/development.md"
cp crates/kotodama-proto/src/{action,app,collaboration,control,media}.rs "$stage/crates/kotodama-proto/src/"
cp crates/kotodama-gateway/examples/model_server_stub.rs "$stage/crates/kotodama-gateway/examples/"
cp docs/images/hero.svg docs/images/collaboration.jpg "$stage/docs/images/"
cp config/kotodama.example.toml config/policy.example.toml "$stage/config/"
cp model_server/README.md "$stage/model_server/"
cp packaging/INSTALL.md "$stage/packaging/"

cd dist
case "$name" in
  windows*) 7z a -tzip "$pkg.zip" "$pkg" >/dev/null; echo "dist/$pkg.zip" ;;
  macos*) ditto -c -k --keepParent "$pkg" "$pkg.zip"; echo "dist/$pkg.zip" ;;
  *) tar czf "$pkg.tar.gz" "$pkg"; echo "dist/$pkg.tar.gz" ;;
esac
