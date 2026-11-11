#!/bin/bash
# Generate test certificates for mTLS prototype testing

set -euo pipefail

CERT_DIR="crates/flowd-proto-grpc/certs"
mkdir -p "$CERT_DIR"

# Generate CA
openssl req -x509 -newkey rsa:2048 -nodes -keyout "$CERT_DIR/ca.key" \
    -out "$CERT_DIR/ca.crt" -subj "/CN=flowd-test-ca" -days 365

# Generate server cert
openssl req -newkey rsa:2048 -nodes -keyout "$CERT_DIR/server.key" \
    -out "$CERT_DIR/server.csr" -subj "/CN=localhost"

cat > "$CERT_DIR/server.conf" <<EOF
[req]
distinguished_name = req_distinguished_name
req_extensions = v3_req
[req_distinguished_name]
[v3_req]
subjectAltName = @alt_names
[alt_names]
DNS.1 = localhost
IP.1 = 127.0.0.1
EOF

openssl x509 -req -in "$CERT_DIR/server.csr" -CA "$CERT_DIR/ca.crt" -CAkey "$CERT_DIR/ca.key" \
    -CAcreateserial -out "$CERT_DIR/server.crt" -days 365 -sha256 \
    -extfile "$CERT_DIR/server.conf" -extensions v3_req

# Generate client cert
openssl req -newkey rsa:2048 -nodes -keyout "$CERT_DIR/client.key" \
    -out "$CERT_DIR/client.csr" -subj "/CN=test-client"

cat > "$CERT_DIR/client.conf" <<EOF
[req]
distinguished_name = req_distinguished_name
req_extensions = v3_req
[req_distinguished_name]
[v3_req]
extendedKeyUsage = clientAuth
EOF

openssl x509 -req -in "$CERT_DIR/client.csr" -CA "$CERT_DIR/ca.crt" -CAkey "$CERT_DIR/ca.key" \
    -CAcreateserial -out "$CERT_DIR/client.crt" -days 365 -sha256 \
    -extfile "$CERT_DIR/client.conf" -extensions v3_req

# Create client.pem for reqwest (cert + key)
cat "$CERT_DIR/client.crt" "$CERT_DIR/client.key" > "$CERT_DIR/client.pem"

# SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) REMOVE: this copy targets the deleted flowd-proto-http crate.
# Copy to HTTP proto crate
cp -r "$CERT_DIR" ../flowd-proto-http/

echo "Certificates generated in $CERT_DIR"
ls -la "$CERT_DIR"