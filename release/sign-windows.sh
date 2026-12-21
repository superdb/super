#!/bin/bash
# Signs Windows executables in place with SSL.com's CodeSignTool (eSigner),
# as Go's goreleaser hook did, from SSLDOTCOM_USERNAME, SSLDOTCOM_PASSWORD,
# SSLDOTCOM_CREDENTIAL_ID and SSLDOTCOM_TOTP_SECRET:
#
#   sign-windows.sh FILE...
#
# CodeSignTool can exit 0 without signing, so each file is checked for an
# Authenticode signature afterwards.
set -euo pipefail
for v in SSLDOTCOM_USERNAME SSLDOTCOM_PASSWORD SSLDOTCOM_CREDENTIAL_ID SSLDOTCOM_TOTP_SECRET; do
    [ -n "${!v:-}" ] || { echo "sign-windows: $v is not set" >&2; exit 1; }
done
here=$(dirname "$0")
for f in "$@"; do
    echo "sign-windows: $f"
    # "y" confirms overwriting the input with the signed file.
    echo y | CodeSignTool sign \
        -username="$SSLDOTCOM_USERNAME" \
        -password="$SSLDOTCOM_PASSWORD" \
        -credential_id="$SSLDOTCOM_CREDENTIAL_ID" \
        -totp_secret="$SSLDOTCOM_TOTP_SECRET" \
        -input_file_path="$f"
    python3 -I "$here/pe-signature.py" "$f"
done
