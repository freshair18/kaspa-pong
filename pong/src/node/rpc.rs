//! Native Kaspa gRPC and Borsh wRPC, pinned with the covenant's consensus types.
use super::super::engine::*;
use super::{
    Config,
    tracker::{AcceptedTx, ChainBlock, same_utxo},
};
use kaspa_addresses::{Address, Prefix};
use kaspa_consensus_core::{
    Hash,
    constants::{SEQUENCE_LOCK_TIME_DISABLED, SEQUENCE_LOCK_TIME_MASK, UNACCEPTED_DAA_SCORE},
    network::{NetworkId, NetworkType},
    tx::{Transaction, UtxoEntry},
};
use kaspa_grpc_client::GrpcClient;
use kaspa_notify::{
    connection::{ChannelConnection, ChannelType},
    listener::ListenerId,
    scope::{Scope, VirtualChainChangedScope},
};
use kaspa_rpc_core::{
    GetBlockDagInfoResponse, GetServerInfoResponse, Notification, RpcDataVerbosityLevel, RpcTransaction, api::rpc::RpcApi,
};
use kaspa_txscript::extract_script_pub_key_address;
use kaspa_wrpc_client::{
    KaspaRpcClient, Resolver, WrpcEncoding,
    client::{ConnectOptions, ConnectStrategy},
};
use std::{
    collections::VecDeque,
    ops::Deref,
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};

pub mod broadcast;
pub mod startup;

pub const DNS_RETRY_STATUS: &str = "Couldn’t resolve node addresses. Retrying…";

fn host_for(endpoint: &str) -> Option<String> {
    url::Url::parse(endpoint).ok()?.host_str().map(|host| host.trim_end_matches('.').to_ascii_lowercase())
}

fn observer_candidate_order(endpoints: &[&str], first: usize, failed_host: Option<&str>) -> Vec<usize> {
    let mut order: Vec<_> = (0..endpoints.len()).map(|offset| (first % endpoints.len() + offset) % endpoints.len()).collect();
    if let Some(host) = failed_host {
        order.sort_by_key(|&i| match endpoints[i] {
            "resolver" => 1,
            endpoint if host_for(endpoint).as_deref() == Some(host) => 2,
            _ => 0,
        });
    }
    order
}

fn observer_attempt_order(endpoints: &[&str], first: usize, failed_host: Option<&str>) -> impl Iterator<Item = (usize, usize)> {
    let candidates = observer_candidate_order(endpoints, first, failed_host);
    let retries = candidates
        .iter()
        .copied()
        .find(|&i| endpoints[i] == "resolver")
        .into_iter()
        .flat_map(|candidate| (2..=3).map(move |attempt| (candidate, attempt)));
    candidates.into_iter().map(|candidate| (candidate, 1)).chain(retries)
}

fn is_dns_failure(error: &dyn std::error::Error) -> bool {
    std::iter::successors(Some(error), |error| error.source()).any(|error| {
        let error = error.to_string().to_ascii_lowercase();
        [
            "no such host is known",
            "no such host is found",
            "failed to lookup address",
            "name or service not known",
            "temporary failure in name resolution",
            "nodename nor servname provided",
        ]
        .iter()
        .any(|reason| error.contains(reason))
    })
}

#[cfg(test)]
mod reconnect_tests {
    use super::*;

    #[test]
    fn failover_prefers_a_different_host_and_keeps_the_failed_peer_as_a_fallback() {
        let peers = ["resolver", "wss://vector.example/path", "wss://electron.example/path", "grpc://VECTOR.EXAMPLE:16610"];
        assert_eq!(observer_candidate_order(&peers, 1, None), [1, 2, 3, 0]);
        assert_eq!(observer_candidate_order(&peers, 1, Some("vector.example")), [2, 0, 1, 3]);
    }

    #[test]
    fn observer_tries_fallbacks_before_retrying_discovery() {
        let peers = ["resolver", "wss://vector.example/path", "wss://electron.example/path"];
        assert_eq!(observer_attempt_order(&peers, 0, None).collect::<Vec<_>>(), [(0, 1), (1, 1), (2, 1), (0, 2), (0, 3)]);
        assert_eq!(
            observer_attempt_order(&peers, 0, Some("vector.example")).collect::<Vec<_>>(),
            [(2, 1), (0, 1), (1, 1), (0, 2), (0, 3)]
        );
        assert_eq!(observer_attempt_order(&peers[..1], 0, None).collect::<Vec<_>>(), [(0, 1), (0, 2), (0, 3)]);
    }

    #[test]
    fn dns_failures_are_distinguished_from_rpc_timeouts() {
        for (message, is_dns) in [
            ("Os { code: 11001, message: \"No such host is known.\" }", true),
            ("Temporary failure in name resolution", true),
            ("node RPC request timed out", false),
        ] {
            let error: Box<dyn std::error::Error> = message.into();
            assert_eq!(is_dns_failure(error.as_ref()), is_dns);
        }
    }
}

#[derive(Default)]
struct ConnectionTimings {
    stage: &'static str,
    peer: Option<String>,
    resolver_ms: Option<u64>,
    transport_ms: Option<u64>,
    handshake_ms: Option<u64>,
    chain_probe_ms: Option<u64>,
    broadcast_setup_ms: Option<u64>,
}

impl ConnectionTimings {
    fn record(&self, config: &Config, candidate: usize, attempt: usize, resolver: bool, started: Instant, ok: bool) {
        startup::diagnostic(
            &serde_json::json!({
                "type": "startup_timing",
                "phase": "connection_attempt",
                "observed_unix_ms": super::client::now_ms(),
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "network": config.network,
                "candidate_index": candidate,
                "attempt": attempt,
                "via_resolver": resolver,
                "peer_host": self.peer,
                "ok": ok,
                "failed_at": (!ok).then_some(self.stage),
                "resolver_ms": self.resolver_ms,
                "transport_ms": self.transport_ms,
                "handshake_ms": self.handshake_ms,
                "chain_probe_ms": self.chain_probe_ms,
                "broadcast_setup_ms": self.broadcast_setup_ms,
            })
            .to_string(),
        );
    }
}

async fn resolve_observer(config: &Config, timings: &mut ConnectionTimings) -> Result<String> {
    timings.stage = "resolver";
    let network = NetworkId::from_str(&config.network)?;
    let started = Instant::now();
    let resolver =
        Resolver::new((!config.resolver_urls.is_empty()).then(|| config.resolver_urls.iter().cloned().map(Arc::new).collect()), true);
    let resolved = tokio::time::timeout(Duration::from_secs(5), resolver.get_url(WrpcEncoding::Borsh, network)).await;
    timings.resolver_ms = Some(started.elapsed().as_millis() as u64);
    let url = resolved.map_err(|_| "public-node discovery timed out")??;
    if !url.starts_with("wss://") {
        return Err("Resolver returned a non-TLS node URL".into());
    }
    Ok(url)
}

async fn request<T>(future: impl std::future::Future<Output = kaspa_rpc_core::RpcResult<T>>) -> Result<T> {
    Ok(tokio::time::timeout(Duration::from_secs(5), future).await.map_err(|_| "node RPC request timed out")??)
}

// A recent parent can appear at many levels. Limit distinct hashes
// so duplicate levels cannot hide older candidates.
fn history_parents(levels: &[Vec<Hash>]) -> Vec<Hash> {
    let mut unique = std::collections::HashSet::new();
    levels.iter().filter_map(|level| level.first().copied()).filter(|hash| unique.insert(*hash)).take(16).collect()
}
#[test]
fn history_looks_past_duplicate_low_level_parents() {
    let tip = Hash::from_bytes([1; 32]);
    let older = Hash::from_bytes([2; 32]);
    let mut levels = vec![vec![tip]; 23];
    levels.extend([vec![], vec![older]]);
    assert_eq!(history_parents(&levels), [tip, older]);
}

pub enum RpcTransport {
    Grpc(GrpcClient),
    Wrpc(KaspaRpcClient),
}
impl Deref for RpcTransport {
    type Target = dyn RpcApi;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Grpc(c) => c,
            Self::Wrpc(c) => c,
        }
    }
}
impl RpcTransport {
    pub async fn disconnect(&self) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(2), async {
            match self {
                Self::Grpc(c) => c.disconnect().await?,
                Self::Wrpc(c) => c.disconnect().await?,
            }
            Ok::<(), Box<dyn std::error::Error>>(())
        })
        .await
        .map_err(|_| "node disconnect timed out")?
    }
}

#[derive(Clone)]
pub struct Node {
    pub rpc: Arc<RpcTransport>,
    pub endpoint: String,
    pub network: NetworkId,
    pub prefix: Prefix,
    pub candidate: usize,
    pub broadcast: Option<Arc<broadcast::Pool>>,
}
pub struct Delta {
    pub removed: Vec<Hash>,
    pub added: Vec<ChainBlock>,
    pub common: Option<Hash>,
}
pub struct VirtualChainFeed {
    receiver: async_channel::Receiver<Notification>,
    listener: Option<(Arc<RpcTransport>, ListenerId)>,
}
impl VirtualChainFeed {
    pub async fn changed(&self) -> Result<()> {
        loop {
            match self.receiver.recv().await? {
                Notification::VirtualChainChanged(_) => {
                    // A burst may contain several selected-chain updates while
                    // one Full delta request is in flight. They all lead to
                    // the same fresh cursor read, so coalesce them.
                    while self.receiver.try_recv().is_ok() {}
                    return Ok(());
                }
                _ => continue,
            }
        }
    }
}
impl Drop for VirtualChainFeed {
    fn drop(&mut self) {
        if let Some((rpc, id)) = self.listener.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                let _ = rpc.unregister_listener(id).await;
            });
        }
    }
}
impl Node {
    /// Subscribe before tracking so a new selected-chain block wakes the
    /// follower immediately. The follower still periodically checks its cursor
    /// in case a notification is lost by a remote node.
    pub async fn virtual_chain_feed(&self) -> Result<VirtualChainFeed> {
        let scope = Scope::VirtualChainChanged(VirtualChainChangedScope::new(false));
        let feed = match self.rpc.as_ref() {
            RpcTransport::Grpc(client) => VirtualChainFeed { receiver: client.notification_channel_receiver(), listener: None },
            RpcTransport::Wrpc(client) => {
                let (sender, receiver) = async_channel::unbounded();
                let id = client.register_new_listener(ChannelConnection::new("Pong chain follower", sender, ChannelType::Closable));
                VirtualChainFeed { receiver, listener: Some((self.rpc.clone(), id)) }
            }
        };
        let id = feed.listener.as_ref().map_or(0, |(_, id)| *id);
        request(self.rpc.start_notify(id, scope)).await?;
        Ok(feed)
    }
    pub async fn qualify(&self, config: &Config, full: bool) -> Result<()> {
        if !self.is_usable() {
            return Err("node broadcast pool has been closed".into());
        }
        if self.network.to_string() != config.network {
            return Err("connection configuration network changed".into());
        }
        let info = self.server_info().await?;
        if !config.allow_unsynced && !info.is_synced {
            return Err("node is not synchronized".into());
        }
        if full {
            self.recent_delta().await?;
        }
        Ok(())
    }
    pub(super) fn is_usable(&self) -> bool {
        self.broadcast.as_ref().is_none_or(|pool| !pool.is_closed())
    }
    pub async fn connect(config: &Config) -> Result<Self> {
        Self::connect_from(config, 0).await
    }
    /// Start after a failed candidate, then try the configured list once around.
    pub async fn connect_from(config: &Config, first: usize) -> Result<Self> {
        Self::connect_with_indexed_peer(config, first, None, |_| {}).await
    }

    async fn connect_with_indexed_peer(
        config: &Config,
        first: usize,
        failed_host: Option<&str>,
        indexed: impl Fn(Option<Self>) + Send,
    ) -> Result<Self> {
        config.validate()?;
        let endpoints: Vec<_> =
            std::iter::once(config.endpoint.as_str()).chain(config.fallback_endpoints.iter().map(String::as_str)).collect();
        // Give configured fallbacks a chance before repeating public discovery.
        let mut attempts = observer_attempt_order(&endpoints, first, failed_host)
            .map(|(candidate, attempt)| (candidate, attempt, None))
            .collect::<VecDeque<_>>();
        let mut deferred_resolver_peer = false;
        let mut errors = Vec::new();
        let mut dns_failure = false;
        let mut other_peer_failure = false;
        while let Some((candidate, attempt, deferred)) = attempts.pop_front() {
            let endpoint = endpoints[candidate];
            let started = Instant::now();
            let mut timings = ConnectionTimings::default();
            let resolver = endpoint == "resolver";
            let target = match deferred {
                Some(url) => url,
                None if resolver => {
                    let url = match resolve_observer(config, &mut timings).await {
                        Ok(url) => url,
                        Err(error) => {
                            dns_failure |= is_dns_failure(error.as_ref());
                            errors.push(format!("{endpoint}: {error}"));
                            timings.record(config, candidate, attempt, true, started, false);
                            continue;
                        }
                    };
                    if failed_host.is_some_and(|host| host_for(&url).as_deref() == Some(host)) {
                        startup::diagnostic(
                            &serde_json::json!({
                                "type": "startup_timing",
                                "phase": "connection_peer_deferred",
                                "observed_unix_ms": super::client::now_ms(),
                                "network": config.network,
                                "peer_host": failed_host,
                                "resolver_ms": timings.resolver_ms,
                            })
                            .to_string(),
                        );
                        if !deferred_resolver_peer && !endpoints.contains(&url.as_str()) {
                            attempts.push_back((candidate, attempt, Some(url)));
                            deferred_resolver_peer = true;
                        }
                        continue;
                    }
                    url
                }
                None => endpoint.to_string(),
            };
            let connected = Self::connect_one(config, &target, true, &mut timings).await.map_err(|error| {
                let dns = timings.stage == "transport" && is_dns_failure(error.as_ref());
                (error.to_string(), dns)
            });
            match connected {
                Ok(mut node) => {
                    node.candidate = candidate;
                    indexed(Some(node.clone()));
                    timings.stage = "chain_probe";
                    let probe_started = Instant::now();
                    let probe = node.recent_delta().await.map_err(|e| e.to_string());
                    timings.chain_probe_ms = Some(probe_started.elapsed().as_millis() as u64);
                    startup::phase(
                        if probe.is_ok() { "connection_chain_probe_ready" } else { "connection_chain_probe_failed" },
                        probe_started,
                    );
                    indexed(None);
                    if let Err(error) = probe {
                        other_peer_failure = true;
                        errors.push(format!("{endpoint}: accepted-chain Full API check failed: {error}"));
                        let _ = node.rpc.disconnect().await;
                        timings.record(config, candidate, attempt, resolver, started, false);
                        continue;
                    }
                    timings.stage = "broadcast_setup";
                    let setup_started = Instant::now();
                    let pool = broadcast::Pool::start(config, &node).map_err(|e| e.to_string());
                    timings.broadcast_setup_ms = Some(setup_started.elapsed().as_millis() as u64);
                    match pool {
                        Ok(pool) => node.broadcast = pool,
                        Err(error) => {
                            let _ = node.rpc.disconnect().await;
                            timings.record(config, candidate, attempt, resolver, started, false);
                            return Err(format!("cannot initialize RPC broadcaster: {error}").into());
                        }
                    }
                    timings.record(config, candidate, attempt, resolver, started, true);
                    return Ok(node);
                }
                Err((error, dns)) => {
                    dns_failure |= dns;
                    other_peer_failure |= !dns;
                    timings.record(config, candidate, attempt, resolver, started, false);
                    errors.push(format!("{endpoint}: {error}"));
                }
            }
        }
        if dns_failure && !other_peer_failure {
            return Err(format!("{DNS_RETRY_STATUS} {}", errors.join("; ")).into());
        }
        Err(format!("unable to connect to a compatible node: {}", errors.join("; ")).into())
    }
    async fn connect_one(config: &Config, endpoint: &str, observer: bool, timings: &mut ConnectionTimings) -> Result<Self> {
        timings.stage = "network_config";
        let network = NetworkId::from_str(&config.network)?;
        if observer {
            timings.peer = host_for(endpoint);
        }
        let (rpc, endpoint) = if endpoint.starts_with("grpc://") {
            timings.stage = "transport";
            let started = Instant::now();
            let connected = tokio::time::timeout(
                Duration::from_secs(10),
                GrpcClient::connect_with_args(
                    kaspa_rpc_core::notify::mode::NotificationMode::Direct,
                    endpoint.to_string(),
                    None,
                    false,
                    None,
                    false,
                    Some(5000),
                    Default::default(),
                ),
            )
            .await;
            timings.transport_ms = Some(started.elapsed().as_millis() as u64);
            let rpc = connected.map_err(|_| "gRPC connection timed out")??;
            (RpcTransport::Grpc(rpc), endpoint.to_string())
        } else {
            let url = endpoint.to_string();
            // Pin this connection to the qualified URL. A later rediscovery
            // must go through the network/index/Full checks again.
            timings.stage = "transport";
            let started = Instant::now();
            let client = KaspaRpcClient::new(WrpcEncoding::Borsh, Some(&url), None, Some(network), None);
            if client.is_err() {
                timings.transport_ms = Some(started.elapsed().as_millis() as u64);
            }
            let client = client?;
            let options = ConnectOptions {
                strategy: ConnectStrategy::Fallback,
                block_async_connect: true,
                connect_timeout: Some(Duration::from_secs(5)),
                ..Default::default()
            };
            let connected = tokio::time::timeout(Duration::from_secs(10), client.connect(Some(options))).await;
            timings.transport_ms = Some(started.elapsed().as_millis() as u64);
            match connected {
                Ok(Ok(_)) => {}
                result => {
                    let _ = tokio::time::timeout(Duration::from_secs(2), client.disconnect()).await;
                    return Err(format!("Borsh wRPC connection failed: {result:?}").into());
                }
            }
            let resolved = client.url().unwrap_or(url);
            (RpcTransport::Wrpc(client), resolved)
        };
        timings.stage = "server_info";
        let started = Instant::now();
        let handshake = tokio::time::timeout(Duration::from_secs(5), rpc.get_server_info()).await;
        timings.handshake_ms = Some(started.elapsed().as_millis() as u64);
        let info = match handshake {
            Ok(Ok(info)) => info,
            result => {
                let _ = rpc.disconnect().await;
                return Err(format!("node handshake failed: {result:?}").into());
            }
        };
        if info.network_id != network {
            timings.stage = "network_mismatch";
            let _ = rpc.disconnect().await;
            return Err(format!("node network {} differs from configured {}", info.network_id, network).into());
        }
        if observer && !info.has_utxo_index {
            timings.stage = "missing_utxo_index";
            let _ = rpc.disconnect().await;
            return Err("node must be started with --utxoindex".into());
        }
        if !config.allow_unsynced && !info.is_synced {
            timings.stage = "unsynced";
            let _ = rpc.disconnect().await;
            return Err("node is not synchronized".into());
        }
        let prefix = match network.network_type {
            NetworkType::Mainnet => Prefix::Mainnet,
            NetworkType::Testnet => Prefix::Testnet,
            NetworkType::Devnet => Prefix::Devnet,
            NetworkType::Simnet => Prefix::Simnet,
        };
        Ok(Self { rpc: Arc::new(rpc), endpoint, network, prefix, candidate: 0, broadcast: None })
    }
    pub fn current_endpoint(&self) -> String {
        match self.rpc.as_ref() {
            RpcTransport::Wrpc(c) => c.url().unwrap_or_else(|| self.endpoint.clone()),
            _ => self.endpoint.clone(),
        }
    }
    pub async fn server_info(&self) -> Result<GetServerInfoResponse> {
        let info = request(self.rpc.get_server_info()).await?;
        // The SDK can reconnect in the background. Recheck peer identity before
        // allowing a synchronized snapshot to authorize another transaction.
        if info.network_id != self.network || !info.has_utxo_index {
            return Err("reconnected node has a different network or no UTXO index".into());
        }
        Ok(info)
    }
    pub async fn info(&self) -> Result<GetBlockDagInfoResponse> {
        request(self.rpc.get_block_dag_info()).await
    }
    pub(super) async fn block_daa(&self, hash: Hash) -> Result<u64> {
        Ok(request(self.rpc.get_block(hash, false)).await?.header.daa_score)
    }
    pub async fn synced(&self) -> Result<bool> {
        Ok(self.server_info().await?.is_synced)
    }
    pub async fn recent_delta(&self) -> Result<(GetBlockDagInfoResponse, Delta)> {
        let dag = self.probe_rpc(true, "getBlockDagInfo", self.info()).await?;
        let cursor = self.probe_rpc(true, "getBlock (sink)", self.accepted_cursor_for(&dag)).await?;
        Ok((dag, self.read_delta(cursor, true).await?))
    }
    async fn probe_rpc<T>(&self, enabled: bool, method: &str, call: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        if !enabled {
            return call.await;
        }
        let started = Instant::now();
        let result = call.await;
        startup::diagnostic(
            &serde_json::json!({
                "type": "startup_timing",
                "phase": "connection_chain_probe_rpc",
                "observed_unix_ms": super::client::now_ms(),
                "network": self.network.to_string(),
                "peer_host": host_for(&self.endpoint),
                "method": method,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "ok": result.is_ok(),
                "error": result.as_ref().err().map(ToString::to_string),
            })
            .to_string(),
        );
        result
    }
    /// Snapshot the selected-chain cursor before an inbound code is displayed.
    /// Later Full deltas then contain only games created in response to it.
    pub async fn accepted_cursor(&self) -> Result<Hash> {
        Ok(self.accepted_anchor().await?.0)
    }
    pub(super) async fn accepted_anchor(&self) -> Result<(Hash, u64)> {
        let dag = self.info().await?;
        Ok((self.accepted_cursor_for(&dag).await?, dag.virtual_daa_score))
    }
    async fn accepted_cursor_for(&self, dag: &GetBlockDagInfoResponse) -> Result<Hash> {
        let block = request(self.rpc.get_block(dag.sink, false)).await?;
        Ok(if block.header.parents_by_level.is_empty() {
            dag.sink
        } else {
            block.verbose_data.ok_or("sink lacks selected parent")?.selected_parent_hash
        })
    }
    pub(super) async fn matchmaking_recent_cursor(&self, target_daa: u64) -> Result<Hash> {
        // A higher-level parent may be on a side chain. Find a candidate
        // strictly before the window and walk back to its selected-chain fork.
        let find = async {
            let mut cursor = self.info().await?.sink;
            for _ in 0..6 {
                let block = request(self.rpc.get_block(cursor, false)).await?;
                let candidates = history_parents(&block.header.parents_by_level);
                let measured = futures::future::join_all(
                    candidates.into_iter().map(|hash| async move { self.block_daa(hash).await.ok().map(|daa| (hash, daa)) }),
                )
                .await;
                let (candidate, daa) = measured
                    .into_iter()
                    .flatten()
                    .filter(|&(_, daa)| daa < block.header.daa_score && daa >= target_daa.saturating_sub(10000))
                    .min_by_key(|&(_, daa)| (daa >= target_daa, daa.abs_diff(target_daa)))
                    .ok_or("no reachable history parent")?;
                cursor = candidate;
                if daa >= target_daa {
                    continue;
                }
                let path = request(self.rpc.get_virtual_chain_from_block(cursor, false, None)).await?;
                if let Some(removed) = path.removed_chain_block_hashes.last() {
                    cursor = request(self.rpc.get_block(*removed, false))
                        .await?
                        .verbose_data
                        .ok_or("removed block lacks selected parent")?
                        .selected_parent_hash;
                }
                let anchor = self.block_daa(cursor).await?;
                if anchor >= target_daa {
                    continue;
                }
                let added = &path.added_chain_block_hashes;
                if target_daa - anchor > 300
                    && let Some(last) = added.last()
                    && self.block_daa(*last).await? >= target_daa
                {
                    return self.cursor_before_daa(cursor, added, target_daa).await;
                }
                return Ok(cursor);
            }
            Err("history parents did not reach the requested window".into())
        };
        if let Ok(Ok(cursor)) = tokio::time::timeout(Duration::from_secs(8), find).await {
            return Ok(cursor);
        }
        self.matchmaking_cursor(target_daa).await
    }

    pub(super) async fn matchmaking_cursor(&self, first_daa: u64) -> Result<Hash> {
        let mut cursor = self.info().await?.pruning_point_hash;
        if self.block_daa(cursor).await? >= first_daa {
            return Err("the node does not retain the complete offer window".into());
        }
        // Locate the old window without downloading unrelated accepted transactions.
        loop {
            let page = request(self.rpc.get_virtual_chain_from_block(cursor, false, None)).await?;
            if !page.removed_chain_block_hashes.is_empty() {
                return Err("accepted chain changed while finding the offer window".into());
            }
            let hashes = &page.added_chain_block_hashes;
            let last = *hashes.last().ok_or("node has no accepted blocks for the offer window")?;
            if self.block_daa(last).await? >= first_daa {
                return self.cursor_before_daa(cursor, hashes, first_daa).await;
            }
            cursor = last;
        }
    }

    async fn cursor_before_daa(&self, cursor: Hash, hashes: &[Hash], daa: u64) -> Result<Hash> {
        let mut low = 0;
        let mut high = hashes.len() - 1;
        while low < high {
            let mid = low + (high - low) / 2;
            if self.block_daa(hashes[mid]).await? < daa {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        Ok(low.checked_sub(1).map_or(cursor, |index| hashes[index]))
    }

    pub async fn delta(&self, cursor: Hash) -> Result<Delta> {
        self.read_delta(cursor, false).await
    }
    async fn read_delta(&self, cursor: Hash, probe: bool) -> Result<Delta> {
        // Historical Full batches can contain thousands of blocks. Give catch-up
        // more time than a small live query; the UI/quit thread stays responsive.
        let accepted_chain = async {
            Ok(tokio::time::timeout(
                Duration::from_secs(30),
                self.rpc.get_virtual_chain_from_block_v2(cursor, Some(RpcDataVerbosityLevel::Full), None),
            )
            .await
            .map_err(|_| "accepted-chain history request timed out after 30 seconds")??)
        };
        let response = self.probe_rpc(probe, "getVirtualChainFromBlockV2 (Full)", accepted_chain).await?;
        if response.added_chain_block_hashes.len() != response.chain_block_accepted_transactions.len() {
            return Err("incomplete accepted-chain RPC batch".into());
        }
        let mut added = Vec::new();
        for (hash, data) in response.added_chain_block_hashes.iter().zip(response.chain_block_accepted_transactions.iter()) {
            if data.chain_block_header.hash != Some(*hash) {
                return Err("accepting header hash mismatch".into());
            }
            let daa = data.chain_block_header.daa_score.ok_or("accepting header lacks DAA")?;
            let mut transactions = Vec::new();
            for raw in &data.accepted_transactions {
                let mut inputs = Vec::new();
                for input in &raw.inputs {
                    let u = input
                        .verbose_data
                        .as_ref()
                        .and_then(|v| v.utxo_entry.as_ref())
                        .ok_or("RPC Full response lacks historical input UTXO")?;
                    inputs.push(UtxoEntry::new(
                        u.amount.ok_or("missing source value")?,
                        u.script_public_key.clone().ok_or("missing source script")?,
                        u.block_daa_score.ok_or("missing consensus acceptance DAA")?,
                        u.is_coinbase.ok_or("missing source coinbase flag")?,
                        u.covenant_id,
                    ));
                }
                transactions.push(AcceptedTx { tx: Transaction::try_from(raw.clone())?, inputs });
            }
            added.push(ChainBlock { hash: *hash, daa, transactions });
        }
        let common = if let Some(last) = response.removed_chain_block_hashes.last() {
            Some(
                self.probe_rpc(probe, "getBlock (removed chain)", request(self.rpc.get_block(*last, false)))
                    .await?
                    .verbose_data
                    .ok_or("removed block lacks selected parent")?
                    .selected_parent_hash,
            )
        } else {
            None
        };
        Ok(Delta { removed: response.removed_chain_block_hashes.as_ref().clone(), added, common })
    }
    /// Recovery needs the complete route to a fixed accepted head. Full RPC
    /// responses are bounded by the node's mergeset batch limit.
    pub(super) async fn delta_until(&self, cursor: Hash, target: Hash) -> Result<Delta> {
        recovery_delta_from(cursor, target, |at| async move {
            let page = self.delta(at).await?;
            if !page.added.iter().any(|block| block.hash == target) && !self.delta(target).await?.removed.is_empty() {
                return Err("selected recovery head reorganized; retrying".into());
            }
            Ok(page)
        })
        .await
    }
    pub(super) async fn recovery_head(&self) -> Result<Hash> {
        let cursor = self.accepted_cursor().await?;
        Ok(self.delta(cursor).await?.added.last().map_or(cursor, |block| block.hash))
    }
    pub async fn submit(&self, tx: &Transaction) -> Result<Hash> {
        self.submit_with_stale_spends(tx, vec![], false, None).await.map_err(Into::into)
    }
    pub(super) async fn submit_with_stale_spends(
        &self,
        tx: &Transaction,
        stale_spends: Vec<broadcast::ReplacementCandidate>,
        timeout: bool,
        transaction_rpcs: Option<&startup::TransactionRpcs>,
    ) -> broadcast::SubmissionResult {
        if let Some(pool) = &self.broadcast {
            return pool.submit(self, tx, stale_spends, timeout, transaction_rpcs).await;
        }
        let _transaction_rpc = transaction_rpcs.map(startup::TransactionRpcs::start).transpose()?;
        let returned = if stale_spends.is_empty() && !timeout {
            request(self.rpc.submit_transaction(RpcTransaction::from(tx), false)).await.map_err(|error| error.to_string())?
        } else {
            broadcast::submit_to_peer(&self.rpc, &RpcTransaction::from(tx), tx.id(), &stale_spends, timeout).await?
        };
        if returned != tx.id() {
            return Err("RPC returned a different submitted transaction ID".into());
        }
        Ok(returned)
    }
    pub async fn disconnect(&self) -> Result<()> {
        if let Some(pool) = &self.broadcast {
            pool.close().await;
        }
        self.rpc.disconnect().await
    }
    pub fn address(&self, script: &kaspa_consensus_core::tx::ScriptPublicKey) -> Result<Address> {
        Ok(extract_script_pub_key_address(script, self.prefix)?)
    }
    pub async fn utxos(&self, scripts: &[kaspa_consensus_core::tx::ScriptPublicKey]) -> Result<Vec<Funding>> {
        let addresses = scripts.iter().map(|s| self.address(s)).collect::<Result<Vec<_>>>()?;
        Ok(request(self.rpc.get_utxos_by_addresses(addresses))
            .await?
            .into_iter()
            .map(|e| Funding { outpoint: e.outpoint.into(), utxo: e.utxo_entry.into() })
            .collect())
    }
    /// Return eligible coins in deterministic order; callers with a transaction
    /// shape can select by its actual storage mass instead of smallest amount.
    pub async fn funding_candidates(
        &self,
        public: &[u8],
        minimum: u64,
        maturity: u64,
        reserved: &[kaspa_consensus_core::tx::TransactionOutpoint],
    ) -> Result<Vec<Funding>> {
        let scripts = [p2pk(public)];
        let (info, mut found) = tokio::try_join!(async { self.info().await.map_err(|e| e.to_string()) }, async {
            self.utxos(&scripts).await.map_err(|e| e.to_string())
        })?;
        let daa = info.virtual_daa_score;
        found.retain(|f| {
            !reserved.contains(&f.outpoint) && f.utxo.amount >= minimum && super::wallet::mature_wallet_coin(f, Some(daa), maturity)
        });
        found.sort_by_key(|f| f.utxo.amount);
        Ok(found)
    }
    pub async fn pending_exists(&self, txid: Hash, payer: &[u8]) -> Result<bool> {
        let address = self.address(&p2pk(payer))?;
        let entries = request(self.rpc.get_mempool_entries_by_addresses(vec![address], true, false)).await?;
        for entry in entries {
            for pending in entry.sending.iter().chain(entry.receiving.iter()) {
                if Transaction::try_from(pending.transaction.clone())?.id() == txid {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
    pub(super) async fn mempool_spends(
        &self,
        scripts: &[kaspa_consensus_core::tx::ScriptPublicKey],
    ) -> Result<Vec<(Transaction, u64)>> {
        let addresses = scripts.iter().map(|script| self.address(script)).collect::<Result<Vec<_>>>()?;
        let entries = request(self.rpc.get_mempool_entries_by_addresses(addresses, false, false)).await?;
        let mut seen = std::collections::HashSet::new();
        let mut found = vec![];
        for entry in entries {
            for pending in entry.sending {
                if pending.is_orphan {
                    continue;
                }
                let tx = Transaction::try_from(pending.transaction)?;
                if seen.insert(tx.id()) {
                    found.push((tx, pending.fee));
                }
            }
        }
        Ok(found)
    }
    pub async fn sources_unspent(&self, tx: &Transaction, entries: &[UtxoEntry]) -> Result<bool> {
        let scripts = entries.iter().map(|u| u.script_public_key.clone()).collect::<Vec<_>>();
        let found = self.utxos(&scripts).await?;
        Ok(tx
            .inputs
            .iter()
            .zip(entries)
            .all(|(i, u)| found.iter().any(|f| f.outpoint == i.previous_outpoint && same_utxo(u, &f.utxo))))
    }
    /// Accepted covenant metadata must match exactly, except for a pending output
    /// of a supplied parent. Covenant parents are a caller-provided proof: for
    /// this child, include only validated, attempted, unchanged contact resolves
    /// whose replacement queue has no unresolved timestamp and is spent by
    /// Player.command, or an authorized Bank restoration of an exact collection.
    /// Ordinary submitted fee-change parents may also be listed.
    /// Never pass all pending covenant transactions without this validation.
    /// If the parent has already left the cache, an exact accepted output may
    /// supply a different DAA after acceptance or a reorg only if both metadata
    /// versions pass input execution and the input has no relative sequence lock.
    pub async fn sources_available(&self, tx: &Transaction, entries: &[UtxoEntry], parents: &[Transaction]) -> Result<bool> {
        Ok(self.check_sources(tx, entries, parents, false).await?.is_none())
    }
    pub(super) async fn retry_source_wait(
        &self,
        tx: &Transaction,
        entries: &[UtxoEntry],
        parents: &[Transaction],
    ) -> Result<Option<&'static str>> {
        self.check_sources(tx, entries, parents, true).await
    }
    async fn check_sources(
        &self,
        tx: &Transaction,
        entries: &[UtxoEntry],
        parents: &[Transaction],
        retry: bool,
    ) -> Result<Option<&'static str>> {
        if tx.inputs.len() != entries.len() {
            return Ok(Some("input metadata count mismatch"));
        }
        let scripts = entries.iter().map(|u| u.script_public_key.clone()).collect::<Vec<_>>();
        let found = self.utxos(&scripts).await?;
        let mut refreshed = entries.to_vec();
        let mut retimed = false;
        if retry {
            for (index, (input, old)) in tx.inputs.iter().zip(entries).enumerate() {
                if let Some(actual) = found.iter().find(|f| f.outpoint == input.previous_outpoint)
                    && super::queue_book::same_source(old, &actual.utxo)
                {
                    refreshed[index] = actual.utxo.clone();
                    retimed |= old.covenant_id.is_some()
                        && old.block_daa_score != UNACCEPTED_DAA_SCORE
                        && old.block_daa_score != actual.utxo.block_daa_score;
                }
            }
        }
        let retry_valid = if retimed {
            let daa = self.info().await?.virtual_daa_score;
            if !relative_locks_mature(tx, &refreshed, daa) {
                return Ok(Some("retimed input relative lock is not mature"));
            }
            if !retimed_retry_executes(tx, entries, &refreshed, daa) {
                return Ok(Some("transaction is invalid with retimed input metadata"));
            }
            true
        } else {
            false
        };
        for (index, (input, entry)) in tx.inputs.iter().zip(entries).enumerate() {
            if found.iter().any(|f| {
                f.outpoint == input.previous_outpoint
                    && if entry.covenant_id.is_some() {
                        same_utxo(entry, &f.utxo)
                    } else {
                        f.utxo.amount == entry.amount
                            && f.utxo.script_public_key == entry.script_public_key
                            && f.utxo.covenant_id.is_none()
                            && f.utxo.is_coinbase == entry.is_coinbase
                    }
            }) {
                continue;
            }
            // The exact indexed outpoint proves provenance. Check that the
            // signed input remains valid with the node's acceptance DAA.
            if found.iter().any(|f| {
                f.outpoint == input.previous_outpoint
                    && (accepted_source_executes(tx, entries, index, &f.utxo)
                        || (retry_valid && same_utxo(&refreshed[index], &f.utxo)))
            }) {
                continue;
            }
            let Some(parent) = parents.iter().find(|p| p.id() == input.previous_outpoint.transaction_id) else {
                return Ok(Some("exact input has no accepted output or authorized pending parent"));
            };
            if !submitted_output_matches(parent, input.previous_outpoint, entry) {
                return Ok(Some("pending parent output differs from authorization"));
            }
            // Only this exact submitted output may cross pending -> accepted.
            if found.iter().any(|f| f.outpoint == input.previous_outpoint && accepted_parent_matches(entry, &f.utxo)) {
                continue;
            }
            // Query by ID, not covenant/P2PK address. Exclude the orphan pool;
            // also check the response because RPC peers need not honor filters.
            let pending = match request(self.rpc.get_mempool_entry(parent.id(), false, false)).await.ok() {
                Some(pending) => pending,
                None => {
                    // The parent may have been accepted after the first UTXO
                    // snapshot but before this mempool read. Require its real,
                    // still-unspent output, never infer acceptance from absence.
                    let refreshed = self.utxos(std::slice::from_ref(&entry.script_public_key)).await?;
                    if refreshed.iter().any(|f| f.outpoint == input.previous_outpoint && accepted_parent_matches(entry, &f.utxo)) {
                        continue;
                    }
                    return Ok(Some("authorized parent is neither accepted nor in mempool"));
                }
            };
            let actual = Transaction::try_from(pending.transaction)?;
            if !pending_parent_matches(parent, &actual, pending.is_orphan, input.previous_outpoint.index as usize) {
                return Ok(Some("pending parent is orphaned or differs from authorization"));
            }
        }
        Ok(None)
    }
}

pub(super) async fn recovery_delta_from<F, Fut>(cursor: Hash, target: Hash, mut read: F) -> Result<Delta>
where
    F: FnMut(Hash) -> Fut,
    Fut: std::future::Future<Output = Result<Delta>>,
{
    let mut result = Delta { removed: vec![], added: vec![], common: None };
    let mut next = cursor;
    let mut visited = std::collections::HashSet::from([cursor]);
    while next != target {
        let mut page = read(next).await?;
        if !result.added.is_empty() && !page.removed.is_empty() {
            return Err("chain reorganized between recovery history batches; retrying".into());
        }
        if result.added.is_empty() {
            result.removed = page.removed;
            result.common = page.common;
        }
        if let Some(index) = page.added.iter().position(|b| b.hash == target) {
            page.added.truncate(index + 1);
        }
        let end = page.added.last().map(|b| b.hash).ok_or("recovery history stopped before the selected head; retrying")?;
        if !visited.insert(end) {
            return Err("recovery history did not advance; retrying".into());
        }
        next = end;
        result.added.extend(page.added);
    }
    Ok(result)
}

pub(crate) fn accepted_source_executes(tx: &Transaction, entries: &[UtxoEntry], index: usize, actual: &UtxoEntry) -> bool {
    if actual.block_daa_score == UNACCEPTED_DAA_SCORE
        || actual.is_coinbase
        || !super::queue_book::same_source(&entries[index], actual)
        || tx.inputs[index].sequence != 0
    {
        return false;
    }
    let mut accepted = entries.to_vec();
    accepted[index] = actual.clone();
    argent_runtime::execute_input_with_covenants(tx, entries.to_vec(), index).is_ok()
        && argent_runtime::execute_input_with_covenants(tx, accepted, index).is_ok()
}

/// Retry the same signed bytes only after checking the complete refreshed
/// source vector, including Court reads of other inputs' acceptance DAAs.
pub(super) fn retimed_retry_executes(tx: &Transaction, original: &[UtxoEntry], actual: &[UtxoEntry], daa: u64) -> bool {
    if original.len() != tx.inputs.len() || actual.len() != original.len() {
        return false;
    }
    if original.iter().zip(actual).any(|(old, new)| !super::queue_book::same_source(old, new)) {
        return false;
    }
    if actual.iter().any(|source| source.covenant_id.is_some() && source.block_daa_score == UNACCEPTED_DAA_SCORE) {
        return false;
    }
    if !relative_locks_mature(tx, actual, daa) {
        return false;
    }
    (0..tx.inputs.len()).all(|index| {
        argent_runtime::execute_input_with_covenants(tx, original.to_vec(), index).is_ok()
            && argent_runtime::execute_input_with_covenants(tx, actual.to_vec(), index).is_ok()
    })
}

fn relative_locks_mature(tx: &Transaction, actual: &[UtxoEntry], daa: u64) -> bool {
    // Consensus requires source DAA + masked sequence - 1 < virtual DAA.
    tx.inputs.len() == actual.len()
        && !tx.inputs.iter().zip(actual).any(|(input, source)| {
            let relative = input.sequence & SEQUENCE_LOCK_TIME_MASK;
            input.sequence & SEQUENCE_LOCK_TIME_DISABLED == 0
                && relative > 0
                && (source.block_daa_score == UNACCEPTED_DAA_SCORE
                    || source.block_daa_score.checked_add(relative).is_none_or(|mature| daa < mature))
        })
}

fn pending_parent_matches(parent: &Transaction, actual: &Transaction, is_orphan: bool, index: usize) -> bool {
    !is_orphan
        && actual.id() == parent.id()
        && parent.outputs.get(index).is_some_and(|output| actual.outputs.get(index) == Some(output))
}

pub(super) fn submitted_output_matches(
    parent: &Transaction,
    outpoint: kaspa_consensus_core::tx::TransactionOutpoint,
    entry: &UtxoEntry,
) -> bool {
    if parent.id() != outpoint.transaction_id {
        return false;
    }
    let Some(output) = parent.outputs.get(outpoint.index as usize) else {
        return false;
    };
    output.value == entry.amount
        && output.script_public_key == entry.script_public_key
        && output.covenant.map(|c| c.covenant_id) == entry.covenant_id
        && output.covenant.is_none_or(|c| usize::from(c.authorizing_input) < parent.inputs.len())
        && !entry.is_coinbase
        && entry.block_daa_score == UNACCEPTED_DAA_SCORE
}

fn accepted_parent_matches(expected: &UtxoEntry, actual: &UtxoEntry) -> bool {
    expected.block_daa_score == UNACCEPTED_DAA_SCORE
        && !expected.is_coinbase
        && actual.block_daa_score != UNACCEPTED_DAA_SCORE
        && actual.amount == expected.amount
        && actual.script_public_key == expected.script_public_key
        && actual.covenant_id == expected.covenant_id
        && !actual.is_coinbase
}
