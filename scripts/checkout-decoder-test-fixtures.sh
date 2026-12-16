#!/usr/bin/env bash
set -euo pipefail

destination=${1:-../zenjxl-decoder}
# Use the fixture commit for the zenjxl-decoder version in Cargo.toml.
revision=121df16ca5d97762905b37c1bbd471e98d9bb925
mkdir -- "$destination"
git init "$destination"
git -C "$destination" fetch --no-tags --depth 1 https://github.com/imazen/zenjxl-decoder "$revision"
git -C "$destination" checkout --detach FETCH_HEAD
test "$(git -C "$destination" rev-parse HEAD)" = "$revision"
