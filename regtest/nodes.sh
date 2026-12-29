#!/usr/bin/env bash
# A Bitcoin and a Liquid regtest node, each behind its own Esplora, for the
# `regtest_nodes` tests: no maker and no Lightning node.
#
#   regtest/nodes.sh up | down
#   regtest/nodes.sh <bitcoin|liquid> cli <arguments>   run the node's CLI
#   regtest/nodes.sh <bitcoin|liquid> sync              have Esplora read the node now
#   regtest/nodes.sh <bitcoin|liquid> drop-mempool      restart the node with an empty mempool
#
# ESPLORA_IMAGE is any image with Blockstream's /srv/explorer layout.
set -euo pipefail

IMAGE="${ESPLORA_IMAGE:-blockstream/esplora:latest}"
BITCOIN=swap-sdk-regtest-bitcoin
LIQUID=swap-sdk-regtest-liquid
X=/srv/explorer

BITCOIND="$X/bitcoin/bin/bitcoind -datadir=/data/bitcoin -daemonwait"
BITCOIN_CLI="$X/bitcoin/bin/bitcoin-cli -datadir=/data/bitcoin"
LIQUIDD="$X/liquid/bin/liquidd -datadir=/data/liquid -conf=/data/liquid/liquid.conf -daemonwait"
LIQUID_CLI="$X/liquid/bin/liquid-cli -datadir=/data/liquid -conf=/data/liquid/liquid.conf"

# Esplora is started again when it stops: some electrs versions panic when a
# transaction that replaced another leaves the mempool. Liquid accepts
# discounted fees, as the main network does by default.
up() {
  docker run -d --name "$BITCOIN" --memory 1g -p 127.0.0.1:43002:3000 --entrypoint sh "$IMAGE" -c "
    set -e; mkdir -p /data/bitcoin
    printf 'regtest=1\nserver=1\npersistmempool=0\nmempoolfullrbf=1\nfallbackfee=0.00001\n[regtest]\nlisten=0\n' > /data/bitcoin/bitcoin.conf
    $BITCOIND
    $BITCOIN_CLI -named createwallet wallet_name=test load_on_startup=true
    $BITCOIN_CLI generatetoaddress 110 \$($BITCOIN_CLI getnewaddress)
    while :; do $X/electrs_bitcoin/bin/electrs --http-addr 0.0.0.0:3000 --network regtest \
      --daemon-dir /data/bitcoin --db-dir /data/db || sleep 0.2; done" >/dev/null
  docker run -d --name "$LIQUID" --memory 1g -p 127.0.0.1:43003:3000 --entrypoint sh "$IMAGE" -c "
    set -e; mkdir -p /data/liquid
    printf 'chain=liquidregtest\nserver=1\npersistmempool=0\nvalidatepegin=0\ninitialfreecoins=2100000000000000\nanyonecanspendaremine=1\nacceptdiscountct=1\nfallbackfee=0.000001\nblockmintxfee=0.00000099\nminrelaytxfee=0.00000099\n[liquidregtest]\nlisten=0\n' > /data/liquid/liquid.conf
    $LIQUIDD
    $LIQUID_CLI -named createwallet wallet_name=test load_on_startup=true
    $LIQUID_CLI rescanblockchain
    $LIQUID_CLI generatetoaddress 110 \$($LIQUID_CLI getnewaddress)
    while :; do $X/electrs_liquid/bin/electrs --http-addr 0.0.0.0:3000 --network liquidregtest \
      --parent-network regtest --jsonrpc-import --daemon-dir /data/liquid --db-dir /data/db || sleep 0.2; done" >/dev/null
  for port in 43002 43003; do
    for _ in $(seq 60); do
      [ "$(curl -s -m 2 "http://127.0.0.1:$port/blocks/tip/height")" = 110 ] && continue 2
      sleep 1
    done
    echo "the Esplora on port $port did not come up; see docker logs" >&2
    exit 1
  done
}

case "${1:-}" in
up) up; exit ;;
down) docker rm -fv "$BITCOIN" "$LIQUID" >/dev/null; exit ;;
bitcoin) NAME=$BITCOIN DAEMON=$BITCOIND CLI=$BITCOIN_CLI ;;
liquid) NAME=$LIQUID DAEMON=$LIQUIDD CLI=$LIQUID_CLI ;;
*) sed -n '2,11p' "$0"; exit 2 ;;
esac
shift
case "${1:-}" in
cli)
  shift
  # shellcheck disable=SC2086
  docker exec "$NAME" $CLI "$@"
  ;;
# Esplora polls the node on this signal.
sync) docker exec "$NAME" pkill -USR1 electrs || true ;;
drop-mempool)
  docker exec "$NAME" sh -c "$CLI stop; while pgrep -f '^${DAEMON%% *}'; do sleep 0.2; done; $DAEMON" >/dev/null ;;
*) sed -n '2,11p' "$0"; exit 2 ;;
esac
