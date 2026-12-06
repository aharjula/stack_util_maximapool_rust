#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Builds the references for mp_maxima::maximalocal's comparison test: for
# every release tag of a STACK git checkout, the two PHP files the generator
# reads (orig/<tag>/) and the maximalocal.mac that STACK's own PHP writes
# from them (ref/<tag>.mac). Needs php. Then:
#
#   MP_TEST_STACK_REFS=OUT cargo test -p mp-maxima identical -- --ignored --nocapture
#
# Usage: make-refs.sh <moodle-qtype_stack git checkout> <output dir>
set -eu
STACK=$(realpath "${1:?STACK git checkout}")
OUT=$(realpath -m "${2:?output directory}")
HERE=$(dirname "$(realpath "$0")")
mkdir -p "$OUT/orig" "$OUT/ref" "$OUT/run"
for tag in $(git -C "$STACK" tag | grep -E '^v[34]\.' | sort -V) HEAD; do
    o="$OUT/orig/$tag" r="$OUT/run/$tag"
    mkdir -p "$o" "$r"
    git -C "$STACK" show "$tag:stack/cas/installhelper.class.php" > "$o/installhelper.class.php"
    git -C "$STACK" show "$tag:stack/cas/casstring.units.class.php" > "$o/casstring.units.class.php" 2>/dev/null \
        || rm -f "$o/casstring.units.class.php"
    # What PHP runs: the same files without their includes of Moodle, and
    # with implode()'s pre-PHP 8 argument order fixed.
    cp "$o"/*.php "$r/"
    sed -i -E "/^\s*(require|require_once|include|include_once)\b/d; /^\s*defined\(.MOODLE_INTERNAL.\)/d; \
        s/implode\((\\\$[A-Za-z_]+), *('[^']*'|\"[^\"]*\")\)/implode(\2, \1)/g" "$r"/*.php
    php "$HERE/harness.php" "$r" > "$OUT/ref/$tag.mac" 2>/dev/null || {
        echo "$tag: STACK's PHP did not run" >&2
        rm -f "$OUT/ref/$tag.mac"
    }
done
echo "references for $(ls "$OUT/ref" | wc -l) releases in $OUT"
