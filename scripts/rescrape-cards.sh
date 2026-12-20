#!/usr/bin/env bash
# Re-scrape the embedded card database (core/data/cards-full.pb) without losing cards.
#
# Usage:
#   scripts/rescrape-cards.sh [--require-set CODE]... [--resume WORK_DIR]
#
# Steps:
#   1. Copy cards-full.pb to WORK_DIR/baseline.pb. This copy never changes.
#   2. Copy it again to WORK_DIR/candidate.pb and run `scrape --resume` on that
#      copy. Every existing card stays; only missing cards are fetched.
#   3. Run `verify-cards`: no baseline card lost, no duplicate arena IDs, and
#      every required set (default: TRK) has cards.
#   4. Only if the check passes, replace cards-full.pb with candidate.pb.
#
# If the scrape stops (network, Ctrl-C, a failed set), run again with
# --resume WORK_DIR. The script prints the exact command.
#
# Environment:
#   MTGA_PATH      MTGA "Raw" folder, if auto-detection does not find it.
#   SCRYFALL_HOST  Scryfall API base URL (for tests against a mock server).
#   ARENABUDDYCTL  Use this arenabuddyctl binary instead of building one.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CANONICAL="$ROOT/core/data/cards-full.pb"
WORK=""
REQUIRED_SETS=()

while [ $# -gt 0 ]; do
  case "$1" in
    --resume) WORK="$2"; shift 2 ;;
    --require-set) REQUIRED_SETS+=("$2"); shift 2 ;;
    -h|--help) sed -n '2,21p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
[ ${#REQUIRED_SETS[@]} -eq 0 ] && REQUIRED_SETS=(TRK)

MTGA_ARGS=()
[ -n "${MTGA_PATH:-}" ] && MTGA_ARGS=(--mtga-path "$MTGA_PATH")
SCRAPE_ARGS=()
[ -n "${SCRYFALL_HOST:-}" ] && SCRAPE_ARGS=(--scryfall-host "$SCRYFALL_HOST")
REQUIRE_ARGS=()
for set in "${REQUIRED_SETS[@]}"; do REQUIRE_ARGS+=(--require-set "$set"); done

if [ -z "$WORK" ]; then
  WORK="$ROOT/target/rescrape/$(date +%Y%m%d-%H%M%S)"
fi
mkdir -p "$WORK"
BASELINE="$WORK/baseline.pb"
CANDIDATE="$WORK/candidate.pb"

step() { printf '\n==> %s\n' "$*"; }

if [ -n "${ARENABUDDYCTL:-}" ]; then
  BIN="$ARENABUDDYCTL"
else
  step "Building arenabuddyctl (release)"
  (cd "$ROOT" && SQLX_OFFLINE=true cargo build --release -p arenabuddy_cli)
  BIN="$ROOT/target/release/arenabuddyctl"
fi

if [ -f "$BASELINE" ]; then
  step "Resuming in $WORK (baseline: $(wc -c < "$BASELINE" | tr -d ' ') bytes)"
else
  step "Snapshotting $CANONICAL"
  cp "$CANONICAL" "$BASELINE"
  cp "$BASELINE" "$CANDIDATE"
fi

step "Pre-flight: does the MTGA database have ${REQUIRED_SETS[*]}?"
if preflight="$("$BIN" verify-cards --baseline "$BASELINE" --candidate "$BASELINE" \
    ${MTGA_ARGS[@]+"${MTGA_ARGS[@]}"} "${REQUIRE_ARGS[@]}" 2>&1)"; then
  echo "Baseline already has every required set."
elif printf '%s' "$preflight" | grep -q "no cards in the MTGA database"; then
  printf '%s\n' "$preflight" | grep "VERIFY FAILED" >&2
  echo "Open MTGA, let it download the new set, then run this again." >&2
  exit 1
elif ! printf '%s' "$preflight" | grep -q "none in the candidate"; then
  printf '%s\n' "$preflight" >&2
  echo "Pre-flight failed before the scrape. Fix the error above first." >&2
  exit 1
fi
printf '%s\n' "$preflight" | grep "^Required set" || true

step "Scraping into $CANDIDATE (log: $WORK/scrape.log)"
if ! "$BIN" scrape --resume --output "$CANDIDATE" \
    ${MTGA_ARGS[@]+"${MTGA_ARGS[@]}"} ${SCRAPE_ARGS[@]+"${SCRAPE_ARGS[@]}"} 2>&1 | tee -a "$WORK/scrape.log"; then
  echo >&2
  echo "Scrape did not finish. cards-full.pb is unchanged. Continue with:" >&2
  echo "  scripts/rescrape-cards.sh --resume \"$WORK\" ${REQUIRE_ARGS[*]}" >&2
  exit 1
fi

step "Verifying candidate against baseline (log: $WORK/verify.log)"
if ! "$BIN" verify-cards --baseline "$BASELINE" --candidate "$CANDIDATE" \
    ${MTGA_ARGS[@]+"${MTGA_ARGS[@]}"} "${REQUIRE_ARGS[@]}" 2>&1 | tee "$WORK/verify.log"; then
  echo >&2
  echo "Verification failed. cards-full.pb is unchanged. Files are in $WORK" >&2
  exit 1
fi

step "Promoting candidate"
if ! cmp -s "$CANONICAL" "$BASELINE"; then
  echo "cards-full.pb changed after the snapshot was taken. Not overwriting it." >&2
  echo "Candidate is at $CANDIDATE" >&2
  exit 1
fi
cp "$CANDIDATE" "$CANONICAL.tmp"
mv "$CANONICAL.tmp" "$CANONICAL"
echo "Updated $CANONICAL"
echo "Previous version kept at $BASELINE"
(cd "$ROOT" && git diff --stat -- core/data/cards-full.pb) || true
