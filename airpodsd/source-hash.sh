#!/bin/sh
# Print a hash of everything the helper binary is built from. CI records it
# next to the prebuilt binaries and fails when they fall behind the source.
cd "$(dirname -- "$0")" || exit 1
find Cargo.toml Cargo.lock src -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum | cut -d' ' -f1
