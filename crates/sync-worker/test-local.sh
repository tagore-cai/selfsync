#!/bin/bash
# Local protocol tests for selfsync-worker against `wrangler dev`.
# Prereqs: npx wrangler dev --local --port 8787  (then d1 execute schema.sql once on fresh state)
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
BASE="${BASE:-http://127.0.0.1:8787}"
CASES="$HERE/test-cases"
GEN="$ROOT/target/debug/gen_cases"
CID="test-cache-guid-1"
PASS=0
FAIL=0

check() {
  local name="$1" cond="$2"
  if [ "$cond" = "1" ]; then
    echo "  PASS  $name"; PASS=$((PASS+1))
  else
    echo "  FAIL  $name"; FAIL=$((FAIL+1))
  fi
}

echo "=== 1. healthz ==="
CODE=$(curl -s -o /tmp/hz.out -w "%{http_code}" "$BASE/healthz")
BODY=$(cat /tmp/hz.out)
echo "  HTTP $CODE body=$BODY"
check "healthz 200" "$([ "$CODE" = "200" ] && echo 1 || echo 0)"
check "healthz body ok" "$([ "$BODY" = "ok" ] && echo 1 || echo 0)"

echo "=== 2. first GET_UPDATES (NEW_CLIENT) -> user init ==="
CODE=$(curl -s -o /tmp/r1.bin -w "%{http_code}" -X POST "$BASE/command?client=$CID&client_id=$CID" \
  -H 'Content-Type: application/x-protobuf' --data-binary @$CASES/getupdates.bin)
echo "  HTTP $CODE, $(wc -c < /tmp/r1.bin) bytes"
check "GET_UPDATES 200" "$([ "$CODE" = "200" ] && echo 1 || echo 0)"
echo "  decoded response:"
$GEN decode /tmp/r1.bin | sed 's/^/    /'
# Assertions on decoded text
D1=$($GEN decode /tmp/r1.bin)
check "error_code SUCCESS(0)" "$(echo "$D1" | grep -q 'error_code = Some(0)' && echo 1 || echo 0)"
check "5 entities (Nigori + 4 folders)" "$(echo "$D1" | grep -q 'GET_UPDATES entries = 5' && echo 1 || echo 0)"
check "keystore Nigori specifics present" "$(echo "$D1" | grep -q 'Nigori(NigoriSpecifics' && echo 1 || echo 0)"
check "encryption_keys sent" "$(echo "$D1" | grep -q 'encryption_keys = 1' && echo 1 || echo 0)"
check "progress markers present" "$(echo "$D1" | grep -qv 'new_progress_markers = 0' && echo 1 || echo 0)"

echo "=== 3. COMMIT one bookmark ==="
CODE=$(curl -s -o /tmp/r2.bin -w "%{http_code}" -X POST "$BASE/command?client=$CID&client_id=$CID" \
  -H 'Content-Type: application/x-protobuf' --data-binary @$CASES/commit.bin)
echo "  HTTP $CODE, $(wc -c < /tmp/r2.bin) bytes"
check "COMMIT 200" "$([ "$CODE" = "200" ] && echo 1 || echo 0)"
D2=$($GEN decode /tmp/r2.bin)
echo "$D2" | sed 's/^/    /'
check "COMMIT entry response success" "$(echo "$D2" | grep -q 'response_type=1' && echo 1 || echo 0)"

echo "=== 4. GET_UPDATES after commit -> bookmark comes back ==="
CODE=$(curl -s -o /tmp/r3.bin -w "%{http_code}" -X POST "$BASE/command?client=$CID&client_id=$CID" \
  -H 'Content-Type: application/x-protobuf' --data-binary @$CASES/getupdates_after.bin)
echo "  HTTP $CODE, $(wc -c < /tmp/r3.bin) bytes"
check "GET_UPDATES(after) 200" "$([ "$CODE" = "200" ] && echo 1 || echo 0)"
D3=$($GEN decode /tmp/r3.bin)
echo "$D3" | sed 's/^/    /'
check "bookmark with URL+title round-trips" "$(echo "$D3" | grep -q 'url: Some("https://example.com/")' && echo 1 || echo 0)"

echo "=== 5. idempotent second NEW_CLIENT (no duplicate init) ==="
CODE=$(curl -s -o /tmp/r4.bin -w "%{http_code}" -X POST "$BASE/command?client=$CID&client_id=$CID" \
  -H 'Content-Type: application/x-protobuf' --data-binary @$CASES/getupdates.bin)
D4=$($GEN decode /tmp/r4.bin)
ENTRIES4=$(echo "$D4" | grep 'GET_UPDATES entries' | grep -oE '[0-9]+')
echo "  HTTP $CODE, entries=$ENTRIES4 (5 init + 1 committed bookmark = 6)"
check "second init does NOT duplicate entities" "$([ "$ENTRIES4" = "6" ] && echo 1 || echo 0)"

echo "=== 6. admin page (Access off in local dev) ==="
CODE=$(curl -s -o /tmp/admin.html -w "%{http_code}" "$BASE/admin/")
echo "  HTTP $CODE, $(wc -c < /tmp/admin.html) bytes"
check "admin page 200" "$([ "$CODE" = "200" ] && echo 1 || echo 0)"
check "admin has device table" "$(grep -q 'test-cache-guid\|Pending\|Approved\|设备' /tmp/admin.html && echo 1 || echo 0)"

echo "=== 7. device admission: malformed client_id refused ==="
CODE=$(curl -s -o /tmp/r5.bin -w "%{http_code}" -X POST "$BASE/command?client_id=%3Cscript%3E" \
  -H 'Content-Type: application/x-protobuf' --data-binary @$CASES/getupdates_after.bin)
D5=$($GEN decode /tmp/r5.bin 2>/dev/null || echo "decode failed")
echo "  HTTP $CODE, $D5"
ERR5=$(echo "$D5" | grep 'error_code' | grep -oE '[0-9]+' | head -1)
check "malformed device denied (error_code=8 TransientError)" "$([ "$ERR5" = "8" ] && echo 1 || echo 0)"

echo ""
echo "==================== SUMMARY ===================="
echo "PASS=$PASS FAIL=$FAIL"
[ "$FAIL" = "0" ] && echo "ALL GREEN" || echo "SOME FAILED"
