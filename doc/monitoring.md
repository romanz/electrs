## Monitoring

Indexing and serving metrics are exported via [Prometheus](https://github.com/tikv/rust-prometheus):

```bash
$ sudo apt install prometheus
```

Add `electrs` job to `scrape_configs` section in `/etc/prometheus/prometheus.yml`:

```
  - job_name: electrs
    static_configs:
      - targets: ['localhost:4224']
```

Restart Prometheus:

```
$ sudo systemctl restart prometheus
```

Open the [Prometheus web UI](http://localhost:9090/) and run
`up{job="electrs"}`. A value of `1` means Prometheus scraped that instance
successfully. It does not indicate whether the index has caught up to Bitcoin Core.

### Performance queries

Which Electrum RPC methods take up the most time? The following shows seconds
spent handling each method per second, averaged over five minutes. Compare the
`method` series for the same `instance`:

```promql
rate(electrs_rpc_duration_sum{job="electrs"}[5m])
```

To distinguish frequent calls from slow calls, divide by the call rate. The
result is the mean duration in seconds per observed call for each method and
instance. A method with no calls in the window has no meaningful average:

```promql
rate(electrs_rpc_duration_sum{job="electrs"}[5m])
  / rate(electrs_rpc_duration_count{job="electrs"}[5m])
```

To see where the server loop spends its time, compare the `step` series
(for example, `sync` and `notify`). These are elapsed seconds per second,
including time spent waiting:

```promql
rate(electrs_server_loop_duration_sum{job="electrs"}[5m])
```

How many transactions does each electrs instance currently see in its mempool?
Sum its transaction counts across fee-rate bands:

```promql
sum by (instance) (electrs_mempool_txs_count{job="electrs"})
```
