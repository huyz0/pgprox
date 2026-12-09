rm -f /tmp/bench/sidecar.sock
PGPROX_MOCK_PRIMARY=127.0.0.1:15432 PGPROX_MOCK_REPLICAS= PGPROX_MOCK_DATABASE=tenant_acme PGPROX_MOCK_USER=acme_app PGPROX_MOCK_PASSWORD=acme-password PGPROX_MOCK_TLS=disabled nohup /home/user/bins/mock_sidecar /tmp/bench/sidecar.sock >/tmp/bench/sidecar.log 2>&1 &
