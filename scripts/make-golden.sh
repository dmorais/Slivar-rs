#!/usr/bin/env bash
# Regenerate golden outputs from the upstream slivar binary.
# usage: scripts/make-golden.sh /path/to/slivar [outdir]   (run from repo root)
set -u
exe=$1; out=${2:-tests/golden/expected}
mkdir -p "$out"
# A case name may carry environment variables: name@VAR=value,VAR2=value
grep -v '^#' tests/golden/cases.txt | while IFS='|' read -r spec args; do
  [ -z "$spec" ] && continue
  name=${spec%%@*}
  envs=""
  case "$spec" in *@*) envs=$(echo "${spec#*@}" | tr ',' ' ') ;; esac
  # The subcommand follows the name: ch_* is compound-hets, tsv_* is tsv, the rest expr.
  sub=expr; ext=vcf
  case "$name" in ch_*) sub=compound-hets ;; tsv_*) sub=tsv; ext=tsv ;; esac
  rm -f "$out/$name".*
  eval "env $envs SLIVAR_SUMMARY_FILE='$out/$name.summary' \"$exe\" $sub $args -o '$out/$name.$ext'" 2> "$out/$name.stderr.raw"
  echo $? > "$out/$name.exit"
  # stderr has timings and a version line; keep only stable lines
  grep -v -E 'slivar version|evaluated [0-9]+ variants in|wrote summary table' "$out/$name.stderr.raw" > "$out/$name.stderr"
  rm -f "$out/$name.stderr.raw"
  [ -s "$out/$name.$ext" ] || rm -f "$out/$name.$ext"
done
