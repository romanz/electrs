#!/bin/bash
set -euo pipefail

rm -rf data/
mkdir -p data/{bitcoin,electrum,electrs,electrs-once}

cleanup() {
  trap - SIGTERM SIGINT
  set +e +o pipefail
  jobs
  for j in `jobs -rp`
  do
  	kill $j
  	wait $j
  done
}
trap cleanup SIGINT SIGTERM EXIT

wait_for() {
  local cmd=$1 attempt result
  shift
  for attempt in {1..10}; do
    if (( attempt > 1 )); then
      sleep 2
    fi
    if result=$($cmd | jq -c .) && test "$result" "$@"; then
      return 0
    fi
  done
  echo "Timed out waiting for '$cmd' $* (last output: $result)" >&2
  return 1
}

BTC="bitcoin-cli -regtest -datadir=data/bitcoin"
ELECTRUM="electrum --regtest"
EL="$ELECTRUM --wallet=data/electrum/wallet"

tail_log() {
	tail -n +0 -F $1 || true
}

electrs_rpc() {
  local method=$1
  local params=${2:-[]}
  local response

  exec 3<>/dev/tcp/127.0.0.1/60401
  printf '{"jsonrpc":"2.0","id":1,"method":"%s","params":%s}\n' "$method" "$params" >&3

  IFS= read -r response <&3

  exec 3>&-
  exec 3<&-

  echo "$response"
}

echo "Starting $(bitcoind -version | head -n1)..."
bitcoind -rest -regtest -datadir=data/bitcoin -printtoconsole=0 &
BITCOIND_PID=$!

$BTC -rpcwait getblockcount > /dev/null

echo "Creating Electrum `electrum version --offline` wallet..."
WALLET=`$EL --offline create --seed_type=segwit`
MINING_ADDR=`$EL --offline getunusedaddress`

$BTC generatetoaddress 110 $MINING_ADDR > /dev/null
echo `$BTC getblockchaininfo | jq -r '"Generated \(.blocks) regtest blocks (\(.size_on_disk/1e3) kB)"'` to $MINING_ADDR

TIP=`$BTC getbestblockhash`

export RUST_LOG=electrs=debug
electrs \
  --skip-default-conf-files \
  --db-dir=data/electrs \
  --daemon-dir=data/bitcoin \
  --network=regtest \
  2> data/electrs/regtest-debug.log &
ELECTRS_PID=$!
tail_log data/electrs/regtest-debug.log | grep -m1 "serving Electrum RPC"
curl localhost:24224 -o metrics.txt

echo "Testing --sync-once while the Electrum port is in use..."
electrs \
  --sync-once \
  --db-dir=data/electrs-once \
  --daemon-dir=data/bitcoin \
  --network=regtest \
  --monitoring-addr=127.0.0.1:0

$ELECTRUM daemon --server localhost:60401:t -1 -vDEBUG 2> data/electrum/regtest-debug.log &
ELECTRUM_PID=$!
tail_log data/electrum/regtest-debug.log | grep -m1 "connection established"
$EL getinfo | jq .

echo "Loading Electrum wallet..."
$EL load_wallet

echo "Running integration tests:"

echo " * server.features"
GENESIS_HASH=`$BTC getblockhash 0`
test "`electrs_rpc server.features | jq -cer --arg genesis_hash \"$GENESIS_HASH\" \
  '[.result.genesis_hash == $genesis_hash,
    .result.hosts["127.0.0.1"].tcp_port == 60401,
    (.result.server_version | startswith(\"electrs/\")),
    ((.result.protocol_min | tostring) == \"1.4\"),
    ((.result.protocol_max | tostring) == \"1.4\"),
    (.result.hash_function == \"sha256\")] | all'`" == "true"

echo " * getbalance"
wait_for "$EL getbalance" == '{"confirmed":"550","unmatured":"4950"}'

echo " * getunusedaddress"
NEW_ADDR=`$EL getunusedaddress`

echo " * payto & broadcast"
TXID=$($EL broadcast $($EL payto $NEW_ADDR 123 --fee 0.001 --password=''))

echo " * get_tx_status"
wait_for "$EL get_tx_status $TXID" == '{"confirmations":0}'

echo " * getaddresshistory"
test "`$EL getaddresshistory $NEW_ADDR | jq -c .`" == "[{\"fee\":100000,\"height\":0,\"tx_hash\":\"$TXID\"}]"

echo " * getbalance"
test "`$EL getbalance | jq -c .`" == '{"confirmed":"549.999","unmatured":"4950"}'

echo "Generating bitcoin block..."
$BTC generatetoaddress 1 $MINING_ADDR > /dev/null
$BTC getblockcount > /dev/null

echo " * wait for new block"
kill -USR1 $ELECTRS_PID  # notify server to index new block
tail_log data/electrum/regtest-debug.log | grep -m1 "verified $TXID" > /dev/null

echo " * get_tx_status"
test "`$EL get_tx_status $TXID | jq -c .`" == '{"confirmations":1}'

echo " * getaddresshistory"
test "`$EL getaddresshistory $NEW_ADDR | jq -c .`" == "[{\"height\":111,\"tx_hash\":\"$TXID\"}]"

echo " * getbalance"
test "`$EL getbalance | jq -c .`" == '{"confirmed":"599.999","unmatured":"4950.001"}'

echo "Electrum `$EL stop`"  # disconnect wallet
wait $ELECTRUM_PID

kill -INT $ELECTRS_PID  # close server
tail_log data/electrs/regtest-debug.log | grep -m1 "electrs stopped"
wait $ELECTRS_PID

$BTC stop # stop bitcoind
wait $BITCOIND_PID

echo "=== PASSED ==="
