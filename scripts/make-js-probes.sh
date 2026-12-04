#!/usr/bin/env bash
# Record, for every expression in tests/golden/js-probes.txt, what a slivar
# binary does with it as an --info filter on tests/data/review/base.vcf:
# "<exit code><TAB><positions of the records written>".
# usage: scripts/make-js-probes.sh /path/to/slivar > tests/golden/js-probes.expected
exe=$1
tmp=$(mktemp -d)
while IFS= read -r e; do
  SLIVAR_QUIET=1 "$exe" expr -v tests/data/review/base.vcf --info "$e" -o "$tmp/o.vcf" >/dev/null 2>&1
  code=$?
  pos=$(grep -v '^#' "$tmp/o.vcf" 2>/dev/null | cut -f1,2 | tr '\t' ':' | tr '\n' ' ')
  [ $code -ne 0 ] && pos=""
  printf '%s\t%s\n' "$code" "$pos"
  rm -f "$tmp/o.vcf"
done < tests/golden/js-probes.txt
rm -rf "$tmp"
