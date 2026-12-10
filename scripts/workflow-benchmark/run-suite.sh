#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
unit=$(realpath "${1:?pass the Rust desktop unit-test executable}")
out=$(realpath -m "${2:?pass a new output directory}")
shift 2
mkdir -p "$out"
export LINUX_DESKTOP_MCP_TRACE=1
if (($# == 0)); then
  mapfile -t cases < <(/usr/bin/python3 -c 'import json;print(*[c["id"] for c in json.load(open("scripts/workflow-benchmark/cases.json"))],sep="\n")')
else
  cases=("$@")
fi
failed=0
for id in "${cases[@]}"; do
  mode=$(/usr/bin/python3 -c 'import json,sys; print(next(c for c in json.load(open("scripts/workflow-benchmark/cases.json")) if c["id"]==sys.argv[1]).get("shell","enabled"))' "$id")
  export DESKTOP_MCP_WORKFLOW_CASE="$id" DESKTOP_MCP_WORKFLOW_SHELL="$mode"
  export DESKTOP_MCP_WORKFLOW_OUTPUT="$out/$id"
  mkdir -m700 "$DESKTOP_MCP_WORKFLOW_OUTPUT"
  echo "Starting $id"
  if ! bash scripts/test-cinnamon-overview.sh "$unit" >"$out/$id/panel.log" 2>&1 ||
     ! test -s "$out/$id/result.json"; then
    echo "$id harness error (see panel.log)" >&2
    failed=1
  else
    if ! /usr/bin/python3 -c 'import json,sys; r=json.load(open(sys.argv[1])); print(r["case"],r["passed"],r["wall_s"],r["checks"]); sys.exit(0 if r["passed"] else 1)' "$out/$id/result.json"; then
      failed=1
    fi
  fi
done
exit "$failed"
