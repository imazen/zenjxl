#!/usr/bin/env bash
set -euo pipefail

destination=${1:-../zenjxl-decoder}
# Match the native decoder pin in Cargo.toml.
revision=33a8f828e00461a7e2bf8fee9d5ead989eed2fb7
mkdir -- "$destination"
git init "$destination"
git -C "$destination" fetch --no-tags --depth 1 https://github.com/imazen/zenjxl-decoder "$revision"
git -C "$destination" checkout --detach FETCH_HEAD
test "$(git -C "$destination" rev-parse HEAD)" = "$revision"
