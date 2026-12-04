#!/usr/bin/env bash
# Regenerate golden outputs from the upstream slivar binary.
# usage: scripts/make-golden.sh /path/to/slivar [outdir]   (run from repo root)
set -u
exe=$1; out=${2:-tests/golden/expected}
mkdir -p "$out"
grep -v '^#' tests/golden/cases.txt | while IFS='|' read -r name args; do
  [ -z "$name" ] && continue
  rm -f "$out/$name".*
  eval "SLIVAR_SUMMARY_FILE='$out/$name.summary' \"$exe\" expr $args -o '$out/$name.vcf'" 2> "$out/$name.stderr.raw"
  echo $? > "$out/$name.exit"
  # stderr has timings and a version line; keep only stable lines
  grep -v -E 'slivar version|evaluated [0-9]+ variants in|wrote summary table' "$out/$name.stderr.raw" > "$out/$name.stderr"
  rm -f "$out/$name.stderr.raw"
  [ -s "$out/$name.vcf" ] || rm -f "$out/$name.vcf"
done
