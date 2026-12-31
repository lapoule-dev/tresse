# Test certificates, sourced by apps.sh: a certificate authority, and a server
# certificate it signs. One self-signed certificate for both roles is refused
# by strict verifiers (RFC 5280: a server's certificate is not an authority's),
# aioquic's among them since it relies on cryptography 51.
#
# make_certs <dir> <name>...: writes ca.pem, cert.pem and key.pem.
make_certs() {
  local dir="$1" names
  shift
  names="$(printf 'DNS:%s,' "$@")"
  {
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 2 \
      -keyout "$dir/ca-key.pem" -out "$dir/ca.pem" -subj "/CN=tresse test authority" \
      -addext "keyUsage=critical,keyCertSign" \
      && openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
        -keyout "$dir/key.pem" -out "$dir/cert.csr" -subj "/CN=$1" \
      && printf '%s\n' "basicConstraints=critical,CA:FALSE" "keyUsage=critical,digitalSignature" \
        "extendedKeyUsage=serverAuth" "subjectAltName=${names%,}" \
        "subjectKeyIdentifier=hash" "authorityKeyIdentifier=keyid" > "$dir/cert.ext" \
      && openssl x509 -req -in "$dir/cert.csr" -CA "$dir/ca.pem" -CAkey "$dir/ca-key.pem" \
        -set_serial 2 -days 2 -extfile "$dir/cert.ext" -out "$dir/cert.pem"
  } > "$dir/certs.log" 2>&1
}
