#!/usr/bin/env bash
# One-time: create a stable self-signed code-signing identity for lan-mouse.
#
# Why: `cargo build` ad-hoc signs the binary, and ad-hoc signatures are keyed
# to the cdhash (a hash of the code), so it changes on every rebuild and macOS
# voids the Accessibility / Input Monitoring (TCC) grants. Signing with a
# stable identity + fixed identifier makes TCC key on the designated
# requirement instead, so grants survive rebuilds. The cert does NOT need to be
# trusted by the system (it's not for Gatekeeper) — codesign just needs it in
# the keychain.
#
# Idempotent: does nothing if the identity already exists.
set -euo pipefail

IDENTITY="LanMouse Dev"

if security find-identity -p codesigning | grep -q "$IDENTITY"; then
  echo "identity \"$IDENTITY\" already present — nothing to do"
  security find-identity -p codesigning | grep "$IDENTITY"
  exit 0
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
cd "$TMP"

cat > codesign.cnf <<'EOF'
[req]
distinguished_name = dn
x509_extensions = v3
prompt = no
[dn]
CN = LanMouse Dev
[v3]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
EOF

echo "==> generating self-signed code-signing cert"
openssl req -x509 -newkey rsa:2048 -keyout key.pem -out cert.pem \
  -days 3650 -nodes -config codesign.cnf >/dev/null 2>&1

# Legacy PKCS12 encoding + a password: macOS `security import` chokes on
# OpenSSL 3.x defaults and on empty passwords.
echo "==> packaging (legacy PKCS12)"
openssl pkcs12 -export -legacy -inkey key.pem -in cert.pem \
  -out id.p12 -name "$IDENTITY" -passout pass:lanmouse \
  -keypbe PBE-SHA1-3DES -certpbe PBE-SHA1-3DES -macalg sha1 >/dev/null 2>&1

echo "==> importing into login keychain (usable by codesign)"
security import id.p12 -k "$HOME/Library/Keychains/login.keychain-db" \
  -P "lanmouse" -T /usr/bin/codesign -A

echo
echo "done. \"$IDENTITY\" is now available to codesign:"
security find-identity -p codesigning | grep "$IDENTITY"
echo
echo "The 'CSSMERR_TP_NOT_TRUSTED' note is expected and harmless — the cert is"
echo "for a stable signature, not for Gatekeeper trust."
