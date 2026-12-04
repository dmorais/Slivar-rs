#!/usr/bin/env bash
# Record what a slivar binary does with every expression in
# tests/golden/js-probes.txt on tests/data/review/base.vcf.
#
#   info mode:   the expression is an --info filter; output line is
#                "<exit code><TAB><positions of the records written>".
#   sample mode: the expression is a --sample-expr; output line is
#                "<exit code><TAB><per-sample counts>". Unlike --info, an
#                expression that throws does not pass here, so this mode
#                separates "true" from "raised an error".
#
# usage: scripts/make-js-probes.sh /path/to/slivar info   > tests/golden/js-probes.expected
#        scripts/make-js-probes.sh /path/to/slivar sample > tests/golden/js-probes.sample.expected
exe=$1
mode=${2:-info}
tmp=$(mktemp -d)
while IFS= read -r e; do
  if [ "$mode" = info ]; then
    SLIVAR_QUIET=1 "$exe" expr -v tests/data/review/base.vcf --info "$e" -o "$tmp/o.vcf" >/dev/null 2>&1
    code=$?
    res=$(grep -v '^#' "$tmp/o.vcf" 2>/dev/null | cut -f1,2 | tr '\t' ':' | tr '\n' ' ')
  else
    SLIVAR_QUIET=1 SLIVAR_SUMMARY_FILE="$tmp/s.txt" "$exe" expr -v tests/data/review/base.vcf --ped tests/data/review/base.ped --sample-expr "p:$e" -o "$tmp/o.vcf" >/dev/null 2>&1
    code=$?
    res=$(tail -n +2 "$tmp/s.txt" 2>/dev/null | tr '\t' '=' | tr '\n' ' ')
  fi
  [ $code -ne 0 ] && res=""
  printf '%s\t%s\n' "$code" "$res"
  rm -f "$tmp/o.vcf" "$tmp/s.txt"
done < tests/golden/js-probes.txt
rm -rf "$tmp"
