#!/bin/bash
# Signs macOS binaries in place with a Developer ID certificate and
# notarizes them with Apple, using quill (as Go's goreleaser notarize
# did), from QUILL_SIGN_P12 and QUILL_SIGN_PASSWORD (the certificate, as a
# path or base64, and its password) and QUILL_NOTARY_ISSUER,
# QUILL_NOTARY_KEY_ID and QUILL_NOTARY_KEY (the App Store Connect API key,
# the key as a path or base64):
#
#   sign-macos.sh FILE...
#
# Each run waits for Apple's notarization to finish.  (A bare binary can't
# have its ticket stapled; Gatekeeper looks the ticket up online.)
set -euo pipefail
for v in QUILL_SIGN_P12 QUILL_SIGN_PASSWORD QUILL_NOTARY_ISSUER QUILL_NOTARY_KEY_ID QUILL_NOTARY_KEY; do
    [ -n "${!v:-}" ] || { echo "sign-macos: $v is not set" >&2; exit 1; }
done
for f in "$@"; do
    echo "sign-macos: $f"
    quill sign-and-notarize "$f" -vv
    quill describe "$f" | head -40
done
