use std::io::ErrorKind;
use std::time::Duration;

use crate::bitcoin::{BlockHash, Txid};
use crate::bitcoin_slices::{bsl, EmptyVisitor, Visit};
use anyhow::{Context, Result};
use bindex::IndexedChain;

use crate::{
    config::Config,
    daemon::Daemon,
    mempool::{FeeHistogram, Mempool},
    metrics::Metrics,
    signals::ExitFlag,
    status::{Balance, ScriptHashStatus, UnspentEntry},
};

const SYNC_MAX_RETRIES: usize = 5;
const SYNC_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Electrum protocol subscriptions' tracker
pub struct Tracker {
    index: IndexedChain,
    mempool: Mempool,
    ignore_mempool: bool,
}

impl Tracker {
    pub fn new(config: &Config, metrics: Metrics) -> Result<Self> {
        let url = format!("http://{}", config.daemon_rpc_addr);
        let index = IndexedChain::open(&config.db_dir, config.network, Some(url))
            .context("failed to open index")?;
        Ok(Self {
            index,
            mempool: Mempool::new(&metrics),
            ignore_mempool: config.ignore_mempool,
        })
    }

    pub(crate) fn headers(&self) -> &bindex::Headers {
        self.index.headers()
    }

    pub(crate) fn fees_histogram(&self) -> &FeeHistogram {
        self.mempool.fees_histogram()
    }

    pub(crate) fn get_unspent(&self, status: &ScriptHashStatus) -> Vec<UnspentEntry> {
        status.get_unspent()
    }

    pub(crate) fn sync(&mut self, daemon: &Daemon, exit_flag: &ExitFlag) -> Result<bool> {
        let stats = retry_transient_sync(exit_flag, SYNC_MAX_RETRIES, SYNC_RETRY_DELAY, || {
            Ok(self.index.sync(1000)?)
        })?;
        let done = stats.indexed_blocks == 0;
        if done && !self.ignore_mempool {
            self.mempool.sync(daemon, exit_flag);
            // TODO: double check tip - and retry on diff
        }
        Ok(done)
    }

    pub(crate) fn status(&self) -> Result<()> {
        Ok(())
    }

    pub(crate) fn update_scripthash_status(&self, status: &mut ScriptHashStatus) -> Result<bool> {
        let prev_statushash = status.statushash();
        status.sync(&self.index, &self.mempool)?;
        Ok(prev_statushash != status.statushash())
    }

    pub(crate) fn get_balance(&self, status: &ScriptHashStatus) -> Balance {
        status.get_balance()
    }

    pub(crate) fn lookup_transaction(&self, txid: Txid) -> Result<Option<(BlockHash, Box<[u8]>)>> {
        // Note: there are two blocks with coinbase transactions having same txid (see BIP-30)
        for loc in self.index.locations_by_txid(&txid)? {
            let tx_bytes = self.index.get_tx_bytes(&loc)?;
            if txid == compute_txid(&tx_bytes)? {
                return Ok(Some((loc.block_hash(), tx_bytes.into_boxed_slice())));
            }
        }
        Ok(None)
    }
}

fn is_unexpected_eof(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            return io_err.kind() == ErrorKind::UnexpectedEof;
        }
        // ureq::Error does not implement std::error::Error::source(), so its inner
        // std::io::Error cannot be reached via downcast_ref; inspect its Debug output.
        let dbg = format!("{cause:?}");
        dbg.starts_with("Io(") && dbg.contains("UnexpectedEof")
    })
}

fn retry_transient_sync<T, F>(
    exit_flag: &ExitFlag,
    max_retries: usize,
    retry_delay: Duration,
    mut sync_fn: F,
) -> Result<T>
where
    F: FnMut() -> Result<T>,
{
    let mut attempt = 0;
    loop {
        exit_flag.poll()?;
        match sync_fn() {
            Ok(val) => return Ok(val),
            Err(err) if is_unexpected_eof(&err) && attempt < max_retries => {
                exit_flag.poll()?;
                attempt += 1;
                warn!(
                    "sync failed with transient UnexpectedEof (attempt {}/{}), retrying in {:?}: {:#}",
                    attempt, max_retries, retry_delay, err
                );
                std::thread::sleep(retry_delay);
            }
            Err(err) => return Err(err),
        }
    }
}

fn compute_txid(tx_bytes: &[u8]) -> Result<Txid> {
    let mut visit = EmptyVisitor {};
    let res = bsl::Transaction::visit(tx_bytes, &mut visit)
        .map_err(|err| anyhow!("invalid transaction: {:?}", err))?;
    ensure!(res.remaining().is_empty(), "non-empty remaining bytes");
    Ok(Txid::from_raw_hash(res.parsed().txid()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitcoin::{blockdata::constants::genesis_block, consensus::serialize, Network};
    use crate::signals::ExitError;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };

    #[test]
    fn test_retry_transient_sync_recovers_after_unexpected_eof() {
        let exit_flag = ExitFlag::new();
        let mut attempts = 0;

        let res = retry_transient_sync(&exit_flag, 3, Duration::ZERO, || {
            attempts += 1;
            if attempts < 3 {
                Err(std::io::Error::new(ErrorKind::UnexpectedEof, "Peer disconnected").into())
            } else {
                Ok(42)
            }
        });

        assert_eq!(res.unwrap(), 42);
        assert_eq!(attempts, 3);
    }

    #[test]
    fn test_retry_transient_sync_stops_after_max_retries() {
        let exit_flag = ExitFlag::new();
        let mut attempts = 0;

        let res: Result<()> = retry_transient_sync(&exit_flag, 2, Duration::ZERO, || {
            attempts += 1;
            Err(std::io::Error::new(ErrorKind::UnexpectedEof, "Peer disconnected").into())
        });

        assert!(res.is_err());
        assert_eq!(attempts, 3); // initial attempt + 2 retries
    }

    #[test]
    fn test_retry_transient_sync_does_not_retry_other_errors() {
        let exit_flag = ExitFlag::new();
        let mut attempts = 0;

        let res: Result<()> = retry_transient_sync(&exit_flag, 3, Duration::ZERO, || {
            attempts += 1;
            Err(std::io::Error::new(ErrorKind::ConnectionReset, "connection reset").into())
        });

        assert!(res.is_err());
        assert_eq!(attempts, 1);
    }

    #[test]
    fn test_retry_transient_sync_respects_exit_flag() {
        let exit_flag = ExitFlag::new();
        let mut attempts = 0;

        let res: Result<()> = retry_transient_sync(&exit_flag, 5, Duration::ZERO, || {
            attempts += 1;
            exit_flag.set();
            Err(std::io::Error::new(ErrorKind::UnexpectedEof, "Peer disconnected").into())
        });

        let err = res.unwrap_err();
        assert!(err.downcast_ref::<ExitError>().is_some());
        assert_eq!(attempts, 1);
    }

    #[test]
    fn test_retry_transient_sync_recovers_from_bindex_peer_disconnect() {
        let genesis = genesis_block(Network::Regtest);
        let genesis_hash_bytes = serialize(&genesis.block_hash());
        let genesis_block_bytes = serialize(&genesis);
        let genesis_header_bytes = serialize(&genesis.header);
        // Genesis block has 1 coinbase tx with 0 spent txouts.
        let genesis_spent_bytes = vec![1u8, 0u8];

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_server = stop.clone();
        let headers_calls = Arc::new(AtomicUsize::new(0));
        let headers_calls_server = headers_calls.clone();

        let server = std::thread::spawn(move || {
            while !stop_server.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if stop_server.load(Ordering::Relaxed) {
                    break;
                }
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    continue;
                }
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                        break;
                    }
                }
                let path = request_line.split_whitespace().nth(1).unwrap_or("");
                if path.starts_with("/rest/headers/")
                    && headers_calls_server.fetch_add(1, Ordering::SeqCst) == 0
                {
                    // Drop the connection immediately to simulate bitcoind disconnecting mid-request.
                    drop(stream);
                    continue;
                }
                let body: &[u8] = if path.starts_with("/rest/blockhashbyheight/0.bin") {
                    &genesis_hash_bytes
                } else if path.starts_with("/rest/block/") || path.starts_with("/rest/blockpart/") {
                    &genesis_block_bytes
                } else if path.starts_with("/rest/spenttxouts/") {
                    &genesis_spent_bytes
                } else if path.starts_with("/rest/headers/") {
                    &genesis_header_bytes
                } else {
                    &[]
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(body);
            }
        });

        let dir = tempfile::TempDir::with_prefix("electrs_sync_retry").unwrap();
        let url = format!("http://{addr}");
        let mut chain = IndexedChain::open(dir.path(), Network::Regtest, Some(url)).unwrap();
        let exit_flag = ExitFlag::new();

        let stats =
            retry_transient_sync(&exit_flag, 2, Duration::ZERO, || Ok(chain.sync(1000)?)).unwrap();

        assert_eq!(stats.indexed_blocks, 1);
        assert_eq!(headers_calls.load(Ordering::SeqCst), 2);

        stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(addr);
        server.join().unwrap();
    }
}
