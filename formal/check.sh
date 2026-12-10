#!/usr/bin/env bash
# Model-checks Runway.tla, Stack.tla and Lease.tla with TLC. Each mutant config removes one guard and must fail.
# Then checks the Lean proofs in formal/lean/Runway.lean.
# Needs `tlc` on PATH, or java plus TLA2TOOLS_JAR=/path/to/tla2tools.jar, and `lean` on PATH or LEAN=/path/to/lean.
set -uo pipefail
cd "$(dirname "$0")"

tlc_run() {
  local meta
  meta="$(mktemp -d)"
  if command -v tlc >/dev/null 2>&1; then
    tlc -workers auto -noGenerateSpecTE -metadir "$meta" -config "$2" "$1.tla"
  else
    "${JAVA:-java}" -XX:+UseParallelGC -cp "${TLA2TOOLS_JAR:?set TLA2TOOLS_JAR or put tlc on PATH}" tlc2.TLC \
      -workers auto -noGenerateSpecTE -metadir "$meta" -config "$2" "$1.tla"
  fi
  rm -rf "$meta"
}

failed=0
holds() {
  local out
  out="$(tlc_run "$1" "$2" 2>&1)"
  if grep -q "Model checking completed. No error has been found." <<<"$out"; then
    echo "ok    $2: $(grep -o '[0-9]* distinct states found' <<<"$out" | tail -1)"
  else
    echo "FAIL  $2"
    echo "$out" | tail -60
    failed=1
  fi
}
breaks() {
  local out
  out="$(tlc_run "$1" "$2" 2>&1)"
  if grep -q "$3" <<<"$out"; then
    echo "ok    $2 fails as it must: $3"
  else
    echo "FAIL  $2 did not report: $3"
    echo "$out" | tail -30
    failed=1
  fi
}

holds Runway Runway.cfg
holds Runway RunwayLocal.cfg
holds Runway RunwayLive.cfg
breaks Runway MutantNoPushGuard.cfg "Invariant NoDroppedLands is violated"
breaks Runway MutantNoClaimGuard.cfg "Invariant ClaimOnFailure is violated"
breaks Runway MutantNoRecheck.cfg "Temporal property Settles was violated"
holds Stack Stack.cfg
breaks Stack MutantNoHold.cfg "Invariant ParentFirst is violated"
breaks Stack MutantNoCancelStack.cfg "Invariant StackWhole is violated"
holds Lease Lease.cfg
breaks Lease MutantNoLeaseGuard.cfg "Invariant SlotIsMine is violated"
breaks Lease MutantNoBusyGuard.cfg "Invariant NoLostWork is violated"

# Lean exits 0 on a proof with `sorry` and only warns, so any output at all is a failure.
proofs="$("${LEAN:-lean}" lean/Runway.lean 2>&1)"
if [ $? -eq 0 ] && [ -z "$proofs" ]; then
  echo "ok    lean/Runway.lean: $(grep -c '^theorem' lean/Runway.lean) theorems"
else
  echo "FAIL  lean/Runway.lean"
  echo "$proofs" | tail -30
  failed=1
fi
exit $failed
