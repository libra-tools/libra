#!/usr/bin/env bash
# plan-20260921 VG-09 CDN gate (in-repo, versioned — see the VG-09 write set).
#
# Verifies the *published* release objects for one tag, fail-closed:
#   1. the signed stable manifest verifies            (`libra upgrade --check`)
#   2. each of the four platform artifacts is reachable and matches the
#      manifest's `size` + `sha256` byte counts exactly
#   3. windows amd64: the suffixless object and its `.exe` twin are identical
#   4. the bucket-root installers pin this tag as their default version
#
# Usage: bash tests/harness/release_cdn_gate.sh <tag>      (e.g. v0.23.60)
#
# `LIBRA_CDN_BASE` redirects this script's own fetches (the manifest text, the
# four artifacts, the installers), and `LIBRA_BIN` selects the CLI binary. The
# signature check in step 1 (`libra upgrade --check`) deliberately uses that
# CLI's *configured* release channel, so it always validates the real signed
# manifest; pointing `LIBRA_CDN_BASE` at a mirror does not redirect it.
#
# Exit codes: 0 = all gates pass; 1 = a gate failed; 2 = usage error.
set -euo pipefail

V="${1:-}"
if [ -z "$V" ]; then
  echo "usage: release_cdn_gate.sh <tag> (e.g. v0.23.46)" >&2
  exit 2
fi
case "$V" in
  v[0-9]*.[0-9]*.[0-9]*) ;;
  *) echo "FAIL: tag must look like vX.Y.Z, got '$V'" >&2; exit 2 ;;
esac

# This harness fetches the *stable* manifest and the *stable* artifact paths
# (steps 1-4). Comparing those bytes against beta approval records would be a
# category error, so a beta selection is refused up front — before any network
# access — instead of silently producing a misleading verdict.
case "${SQR74_CHANNEL:-stable}" in
  stable) ;;
  *) echo "usage: SQR74_CHANNEL must be unset or 'stable'; this harness only cold-fetches stable objects" >&2; exit 2 ;;
esac

BASE="${LIBRA_CDN_BASE:-https://download.libra.tools}"
REPO="$(cd "$(dirname "$0")/../.." && pwd)"   # tests/harness/<script> -> repo root
MANIFEST_URL="$BASE/libra/releases/stable/manifest-v1.json"
VERSION="${V#v}"
RELEASES="$BASE/libra/releases/$V"
PLATFORMS="linux-amd64 linux-arm64 darwin-arm64 windows-amd64"
LIBRA_BIN="${LIBRA_BIN:-libra}"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

# The stable manifest is a *signed envelope*:
#   {"schema_version":1,"payload":"<base64 JSON>","signatures":[...]}
# `libra upgrade --check` verifies the signature and the payload semantics; the
# checks below need the version/artifact rows, which live inside the base64
# payload, so decode it with the first available decoder (GNU coreutils, BSD
# base64, openssl, python3).
decode_base64() {
  if base64 -d </dev/null >/dev/null 2>&1; then base64 -d
  elif base64 -D </dev/null >/dev/null 2>&1; then base64 -D
  elif command -v openssl >/dev/null 2>&1; then openssl base64 -d -A
  elif command -v python3 >/dev/null 2>&1; then
    python3 -c 'import base64,sys; sys.stdout.buffer.write(base64.b64decode(sys.stdin.read()))'
  else return 1; fi
}

echo "== 1. signed stable manifest =="
curl -fsSL --connect-timeout 10 --max-time 60 "$MANIFEST_URL" -o "$WORK/manifest.json" \
  || fail "manifest unreachable: $MANIFEST_URL"
"$LIBRA_BIN" upgrade --check >"$WORK/upgrade-check.log" 2>&1 \
  || { cat "$WORK/upgrade-check.log" >&2; fail "libra upgrade --check rejected the release channel"; }
# Envelope-level sanity: the file really is a signed manifest.
jq -e '.schema_version == 1' "$WORK/manifest.json" >/dev/null \
  || fail "unexpected manifest schema_version (want 1)"
jq -e '.signatures | type == "array" and length > 0' "$WORK/manifest.json" >/dev/null \
  || fail "the manifest carries no signatures"
jq -r '.payload' "$WORK/manifest.json" >"$WORK/payload.b64" \
  || fail "the manifest envelope has no payload field"
[ -s "$WORK/payload.b64" ] && [ "$(cat "$WORK/payload.b64")" != "null" ] \
  || fail "the manifest payload is empty"
decode_base64 <"$WORK/payload.b64" >"$WORK/payload.json" \
  || fail "no usable base64 decoder (tried base64/openssl/python3)"
jq -e . "$WORK/payload.json" >/dev/null 2>&1 || fail "the manifest payload is not JSON"
jq -e --arg v "$VERSION" '.version == $v' "$WORK/payload.json" >/dev/null \
  || fail "the stable manifest does not name version $VERSION"
jq -e --arg v "$VERSION" '.artifacts | type == "array" and length == 4' "$WORK/payload.json" >/dev/null \
  || fail "the manifest must carry exactly four artifacts"
echo "OK: manifest verifies and names $VERSION"

echo "== 2. four artifacts: URL, size, sha256 =="
for platform in $PLATFORMS; do
  url="$RELEASES/libra-$platform"
  curl -fsSL --connect-timeout 10 --max-time 300 "$url" -o "$WORK/libra-$platform" \
    || fail "artifact unreachable: $url"

  want_sha="$(jq -r --arg p "$platform" '.artifacts[] | select(.platform == $p) | .sha256' "$WORK/payload.json")"
  want_size="$(jq -r --arg p "$platform" '.artifacts[] | select(.platform == $p) | .size' "$WORK/payload.json")"
  [ -n "$want_sha" ] && [ "$want_sha" != "null" ] || fail "manifest has no sha256 for $platform"
  [ -n "$want_size" ] && [ "$want_size" != "null" ] || fail "manifest has no size for $platform"

  got_size="$(wc -c < "$WORK/libra-$platform" | tr -d '[:space:]')"
  [ "$got_size" = "$want_size" ] \
    || fail "$platform size mismatch: published $got_size, manifest $want_size"

  if command -v sha256sum >/dev/null 2>&1; then
    got_sha="$(sha256sum "$WORK/libra-$platform" | awk '{print $1}')"
  else
    got_sha="$(shasum -a 256 "$WORK/libra-$platform" | awk '{print $1}')"
  fi
  [ "$got_sha" = "$want_sha" ] \
    || fail "$platform sha256 mismatch: published $got_sha, manifest $want_sha"
  echo "OK: $platform size+sha256 match the signed manifest"
done

echo "== 3. windows amd64: suffixless object == .exe twin =="
# The twin keeps its canonical object name so that step 5 can cross-check both
# Windows names against the approved SQR-74 bundle.
curl -fsSL --connect-timeout 10 --max-time 300 "$RELEASES/libra-windows-amd64.exe" -o "$WORK/libra-windows-amd64.exe" \
  || fail "the windows .exe twin is unreachable: $RELEASES/libra-windows-amd64.exe"
cmp -s "$WORK/libra-windows-amd64" "$WORK/libra-windows-amd64.exe" \
  || fail "the windows .exe twin differs from the suffixless manifest object"
echo "OK: windows amd64 objects are byte-identical"

echo "== 4. installers pin this tag =="
curl -fsSL --connect-timeout 10 --max-time 60 "$BASE/install.sh" -o "$WORK/install.sh" \
  || fail "installer unreachable: $BASE/install.sh"
grep -Fq "DEFAULT_VERSION=\"$V\"" "$WORK/install.sh" \
  || fail "install.sh does not default to $V"
curl -fsSL --connect-timeout 10 --max-time 60 "$BASE/install.ps1" -o "$WORK/install.ps1" \
  || fail "installer unreachable: $BASE/install.ps1"
grep -Fq "\$DefaultVersion = \"$V\"" "$WORK/install.ps1" \
  || fail "install.ps1 does not default to $V"
echo "OK: installers default to $V"

echo "== 5. SQR-74 cold-fetch cross-check =="
# Fail-closed when requested: the bytes actually fetched from the public CDN
# must equal the digests approved for this round, and the round itself must
# still evaluate cleanly. The CDN's own dual-name comparison in step 3 is
# preserved unchanged; this step only adds the approval cross-check.
#
# Every input is explicit and authenticated. There is deliberately no fallback
# to the checked-in replay fixtures: production admission refuses them, and it
# additionally requires the external protected controller approval reference
# plus that reference's out-of-band attestation.
if [ -n "${SQR74_APPROVAL_BUNDLE:-}" ]; then
  command -v python3 >/dev/null 2>&1 \
    || fail "python3 is required for the SQR-74 cold-fetch cross-check"
  for var in SQR74_APPROVAL_BUNDLE SQR74_APPROVAL_MANIFEST SQR74_MANAGED_GAP SQR74_CONTROLLER_APPROVAL; do
    eval "value=\${$var:-}"
    [ -n "$value" ] || fail "$var must be set; the SQR-74 cross-check has no fixture fallback"
    [ -f "$value" ] || fail "$var=$value is not a readable file"
  done
  # The protected environment must publish BOTH the controller approval
  # reference and its canonical SHA-256 digest; the reference alone never
  # authenticates the approval's contents.
  [ -n "${SQR74_CONTROLLER_APPROVAL_REF:-}" ] \
    || fail "SQR74_CONTROLLER_APPROVAL_REF must be set; the guard refuses an unattested controller approval"
  [ -n "${SQR74_CONTROLLER_APPROVAL_DIGEST:-}" ] \
    || fail "SQR74_CONTROLLER_APPROVAL_DIGEST must be set; the guard refuses an approval whose contents are not digest-pinned"
  # Production admission evaluates every expiry against the trusted system UTC
  # clock; a caller-selected instant is refused instead of being forwarded.
  [ -z "${SQR74_NOW:-}" ] \
    || fail "SQR74_NOW must be unset: production admission refuses a caller-selected observation instant"
  python3 -B "$REPO/tests/check_storage_release.py" --verify-objects \
    --mode production \
    --bundle "$SQR74_APPROVAL_BUNDLE" \
    --approval-manifest "$SQR74_APPROVAL_MANIFEST" \
    --managed-gap "$SQR74_MANAGED_GAP" \
    --controller-approval "$SQR74_CONTROLLER_APPROVAL" \
    --object-dir "$WORK" \
    --channel "${SQR74_CHANNEL:-stable}" \
    --expect-tag "$V" \
    || fail "SQR-74 cold-fetch cross-check rejected $V"
  echo "OK: cold-fetched objects match the approved SQR-74 bundle"
else
  echo "SKIP: SQR74_APPROVAL_BUNDLE is unset; the SQR-74 cold-fetch cross-check did not run"
fi

echo "PASS: CDN gate for $V"
