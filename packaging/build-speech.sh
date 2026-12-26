#!/usr/bin/env bash
# Run from the repository root. The caller signs the merged executable.
set -euo pipefail

sdk=$(xcrun --sdk macosx --show-sdk-version)
if [[ ! ${sdk%%.*} =~ ^[0-9]+$ || ${sdk%%.*} -lt 26 ]]; then
  echo "kotodama-speech requires macOS SDK 26 or later (found $sdk)" >&2
  exit 1
fi
if [[ ${1:-} == --check-sdk ]]; then
  echo "Using macOS SDK $sdk for kotodama-speech"
  exit 0
fi

output=${1:?Expected output path for kotodama-speech}
src=crates/kotodama-gateway/src/model/direct/mac_speech.swift
tmp=$(mktemp -d "${TMPDIR:-/tmp}/kotodama-speech.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT
for arch in arm64 x86_64; do
  xcrun --sdk macosx swiftc -parse-as-library -O -target "$arch-apple-macosx14.0" \
    "$src" -o "$tmp/$arch"
done
lipo -create "$tmp/arm64" "$tmp/x86_64" -output "$output"
for arch in arm64 x86_64; do
  lipo "$output" -verify_arch "$arch"
done
