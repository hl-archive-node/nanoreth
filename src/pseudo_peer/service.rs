use super::block_store::BlockStore;
use crate::{
    chainspec::{HlChainSpec, TESTNET_CHAIN_ID},
    node::{
        network::{HlNetworkPrimitives, HlNewBlock},
        types::BlockAndReceipts,
    },
};
use alloy_eips::HashOrNumber;
use alloy_primitives::U128;
use alloy_rlp::Encodable;
use futures::{
    FutureExt, StreamExt,
    future::BoxFuture,
    stream::{FuturesOrdered, FuturesUnordered},
};
use rayon::prelude::*;
use reth_eth_wire::{
    BlockBodies, BlockHeaders, GetBlockBodies, GetBlockHeaders, HeadersDirection, NewBlock,
};
use reth_network::{
    eth_requests::{IncomingEthRequest, SOFT_RESPONSE_LIMIT},
    import::{BlockImport, BlockImportEvent, BlockValidation, NewBlockEvent},
    message::NewBlockMessage,
};
use reth_network_peers::PeerId;
use std::time::{Duration, Instant};
use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::{sync::mpsc, task::JoinHandle};
use tracing::{debug, info, warn};

const BODY_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const fn source_reorgs_enabled(chain_id: u64) -> bool {
    chain_id == TESTNET_CHAIN_ID
}

/// A block poller that polls blocks from `BlockStore` and sends them to the `block_tx`
#[derive(Debug)]
pub struct BlockPoller {
    chain_id: u64,
    block_rx: mpsc::Receiver<(u64, BlockAndReceipts)>,
    task: JoinHandle<eyre::Result<()>>,
    block_store: Arc<BlockStore>,
}

impl BlockPoller {
    pub fn new_suspended(
        chain_id: u64,
        block_store: Arc<BlockStore>,
        debug_cutoff_height: Option<u64>,
    ) -> (Self, mpsc::Sender<()>) {
        let (start_tx, start_rx) = mpsc::channel(1);
        let (block_tx, block_rx) = mpsc::channel(100);
        let store = block_store.clone();
        let task = tokio::spawn(Self::task(
            start_rx,
            store,
            block_tx,
            debug_cutoff_height,
            source_reorgs_enabled(chain_id),
        ));
        (Self { chain_id, block_rx, task, block_store }, start_tx)
    }

    #[allow(unused)]
    pub fn task_handle(&self) -> &JoinHandle<eyre::Result<()>> {
        &self.task
    }

    async fn task(
        mut start_rx: mpsc::Receiver<()>,
        block_store: Arc<BlockStore>,
        block_tx: mpsc::Sender<(u64, BlockAndReceipts)>,
        debug_cutoff_height: Option<u64>,
        source_reorgs_enabled: bool,
    ) -> eyre::Result<()> {
        start_rx.recv().await.ok_or(eyre::eyre!("Failed to receive start signal"))?;
        info!("Starting block poller");

        let polling_interval = block_store.polling_interval();
        let mut next_reorg_check = Instant::now();
        let mut next_block_number = block_store
            .find_latest_block_number()
            .await
            .ok_or(eyre::eyre!("Failed to find latest block number"))?;
        // Fetching ahead would cache blocks past a debug cutoff or across a source reorg.
        let mut tip_fetcher = TipFetcher::new(
            block_store.clone(),
            !source_reorgs_enabled && debug_cutoff_height.is_none(),
        );

        loop {
            if let Some(debug_cutoff_height) = debug_cutoff_height
                && next_block_number > debug_cutoff_height
            {
                next_block_number = debug_cutoff_height;
            }

            if source_reorgs_enabled && next_block_number > 0 && Instant::now() >= next_reorg_check
            {
                next_reorg_check = Instant::now() + Duration::from_secs(1);
                let previous = next_block_number - 1;
                if let Ok((refreshed, changed)) = block_store.refresh_by_number(previous).await {
                    let expected_parent = if previous > 0 {
                        block_store.get_by_number(previous - 1).await.ok().map(|block| block.hash())
                    } else {
                        None
                    };
                    if changed
                        || expected_parent.is_some_and(|hash| hash != refreshed.parent_hash())
                    {
                        block_store.invalidate_above(previous.saturating_sub(1));
                        next_block_number = previous;
                        tokio::time::sleep(polling_interval).await;
                        continue;
                    }
                }
            }

            match tip_fetcher.fetch(next_block_number).await {
                Ok(block) => {
                    if source_reorgs_enabled
                        && next_block_number > 0
                        && block_store
                            .get_by_number(next_block_number - 1)
                            .await
                            .is_ok_and(|parent| parent.hash() != block.parent_hash())
                    {
                        block_store.invalidate_above(next_block_number.saturating_sub(2));
                        next_block_number -= 1;
                        // Back off: a source that keeps serving a mismatched parent would
                        // otherwise be refetched in a tight loop.
                        tokio::time::sleep(polling_interval).await;
                        continue;
                    }
                    block_tx.send((next_block_number, block)).await?;
                    next_block_number += 1;
                }
                Err(_) => tokio::time::sleep(polling_interval).await,
            }
        }
    }
}

/// How long a tip fetch may run before a parallel request for the same block is sent.
const TIP_HEDGE_DELAY: Duration = Duration::from_secs(1);
/// Requests for one block that may run at once, the first included.
const TIP_MAX_HEDGED_REQUESTS: usize = 3;
/// Blocks fetched ahead of the poller while it is behind the source.
const TIP_MAX_LOOKAHEAD: usize = 16;

type TipFetch = BoxFuture<'static, eyre::Result<BlockAndReceipts>>;

/// Fetches the blocks the poller asks for, in order.
///
/// A source such as S3 can be far from the node, so each request costs a long round trip and
/// one request now and then never answers until the client times out. Fetching one block at a
/// time turns both into lag: the poller can't go faster than one block per round trip, and a
/// hung request stops it for as long as the client's timeout and retries take. So a request that
/// is slow to answer gets a parallel copy, and while every fetch succeeds (the poller is behind
/// the source) the next blocks are fetched ahead. The first miss means the poller reached the
/// tip, and it goes back to one request at a time.
struct TipFetcher {
    block_store: Arc<BlockStore>,
    hedge_delay: Duration,
    max_lookahead: usize,
    lookahead: usize,
    queue: FuturesOrdered<TipFetch>,
    /// Height of the block at the front of `queue`.
    queue_start: u64,
}

impl TipFetcher {
    fn new(block_store: Arc<BlockStore>, lookahead: bool) -> Self {
        Self {
            block_store,
            hedge_delay: TIP_HEDGE_DELAY,
            max_lookahead: if lookahead { TIP_MAX_LOOKAHEAD } else { 1 },
            lookahead: 1,
            queue: FuturesOrdered::new(),
            queue_start: 0,
        }
    }

    #[cfg(test)]
    fn with_hedge_delay(mut self, hedge_delay: Duration) -> Self {
        self.hedge_delay = hedge_delay;
        self
    }

    async fn fetch(&mut self, number: u64) -> eyre::Result<BlockAndReceipts> {
        if self.queue_start != number {
            self.queue = FuturesOrdered::new();
            self.queue_start = number;
        }
        while self.queue.len() < self.lookahead {
            let height = self.queue_start + self.queue.len() as u64;
            self.queue.push_back(hedged_fetch(self.block_store.clone(), height, self.hedge_delay));
        }

        let result = self.queue.next().await.expect("queue holds at least one fetch");
        self.queue_start = number + 1;
        match result {
            Ok(_) => self.lookahead = (self.lookahead * 2).min(self.max_lookahead),
            Err(_) => {
                self.queue = FuturesOrdered::new();
                self.lookahead = 1;
            }
        }
        result
    }
}

impl std::fmt::Debug for TipFetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TipFetcher")
            .field("lookahead", &self.lookahead)
            .field("queued", &self.queue.len())
            .field("queue_start", &self.queue_start)
            .finish_non_exhaustive()
    }
}

/// Fetches one block, sending another request for it every `hedge_delay` it goes unanswered (up
/// to `TIP_MAX_HEDGED_REQUESTS`), and returns whichever answers first.
fn hedged_fetch(block_store: Arc<BlockStore>, height: u64, hedge_delay: Duration) -> TipFetch {
    async move {
        let request = || {
            let block_store = block_store.clone();
            async move { block_store.get_by_number(height).await }.boxed()
        };
        let mut requests = FuturesUnordered::new();
        requests.push(request());
        loop {
            tokio::select! {
                Some(result) = requests.next() => return result,
                _ = tokio::time::sleep(hedge_delay), if requests.len() < TIP_MAX_HEDGED_REQUESTS => {
                    debug!(height, "Block fetch is slow, sending a parallel request");
                    requests.push(request());
                }
            }
        }
    }
    .boxed()
}

impl BlockImport<HlNewBlock> for BlockPoller {
    fn poll(&mut self, _cx: &mut Context<'_>) -> Poll<BlockImportEvent<HlNewBlock>> {
        debug!("(receiver) Polling");
        loop {
            match Pin::new(&mut self.block_rx).poll_recv(_cx) {
                Poll::Ready(Some((number, block))) => {
                    if source_reorgs_enabled(self.chain_id)
                        && !self.block_store.is_cached_canonical_hash(block.hash())
                    {
                        debug!(number, hash = %block.hash(), "Dropping stale queued block");
                        continue;
                    }
                    debug!("Polled block: {}", number);
                    self.block_store.index_block(&block);
                    let reth_block = block.to_reth_block(self.chain_id);
                    let hash = reth_block.header.hash_slow();
                    let td = U128::from(reth_block.header.difficulty);
                    return Poll::Ready(BlockImportEvent::Announcement(
                        BlockValidation::ValidHeader {
                            block: NewBlockMessage {
                                block: HlNewBlock(NewBlock { block: reth_block, td }).into(),
                                hash,
                            },
                        },
                    ));
                }
                Poll::Ready(None) | Poll::Pending => return Poll::Pending,
            }
        }
    }

    fn on_new_block(&mut self, _peer_id: PeerId, _incoming_block: NewBlockEvent<HlNewBlock>) {}
}

/// A pseudo peer that can process eth requests and feed blocks to reth
pub struct PseudoPeer {
    chain_spec: Arc<HlChainSpec>,
    block_store: Arc<BlockStore>,
}

impl PseudoPeer {
    pub fn new(chain_spec: Arc<HlChainSpec>, block_store: Arc<BlockStore>) -> Self {
        Self { chain_spec, block_store }
    }

    async fn collect_blocks(
        &self,
        block_numbers: impl IntoIterator<Item = u64>,
    ) -> eyre::Result<Vec<BlockAndReceipts>> {
        let block_numbers = block_numbers.into_iter().collect::<Vec<_>>();
        self.block_store.get_by_numbers(block_numbers).await
    }

    pub async fn process_eth_request(
        &mut self,
        eth_req: IncomingEthRequest<HlNetworkPrimitives>,
    ) -> eyre::Result<()> {
        let chain_id = self.chain_spec.inner.chain().id();
        match eth_req {
            IncomingEthRequest::GetBlockHeaders {
                peer_id: _,
                request: GetBlockHeaders { start_block, limit, skip, direction },
                response,
            } => {
                debug!(
                    "GetBlockHeaders request: {start_block:?}, {limit:?}, {skip:?}, {direction:?}"
                );
                let requested_hash = match start_block {
                    HashOrNumber::Hash(hash) => Some(hash),
                    HashOrNumber::Number(_) => None,
                };
                let number = match start_block {
                    HashOrNumber::Hash(hash) => match self.block_store.hash_to_number(hash) {
                        Ok(n) => n,
                        Err(e) => {
                            warn!("Failed to resolve block hash {hash:?}: {e}");
                            let _ = response.send(Ok(BlockHeaders(vec![])));
                            return Ok(());
                        }
                    },
                    HashOrNumber::Number(number) => number,
                };

                // Serve the whole requested range. The only peer is this node's own downloader, which
                // treats a shorter response as invalid and re-requests the same range forever, so
                // the size caps reth applies to untrusted peers must not be copied here.
                let step = skip as u64 + 1;
                let mut next_number = Some(number);
                let mut block_numbers = Vec::new();
                for _ in 0..limit {
                    let Some(block_number) = next_number else { break };
                    block_numbers.push(block_number);
                    next_number = match direction {
                        HeadersDirection::Rising => block_number.checked_add(step),
                        HeadersDirection::Falling => block_number.checked_sub(step),
                    };
                }
                let blocks = self.collect_blocks(block_numbers).await?;

                if requested_hash
                    .is_some_and(|hash| blocks.first().is_none_or(|block| block.hash() != hash))
                {
                    let _ = response.send(Ok(BlockHeaders(vec![])));
                    return Ok(());
                }

                // collect_blocks auto-indexes hashes via BlockStore
                let encoded_headers: Vec<_> = blocks
                    .into_par_iter()
                    .map(|block| {
                        let reth_block = block.to_reth_block(chain_id);
                        reth_block.header.clone()
                    })
                    .collect();

                let _ = response.send(Ok(BlockHeaders(encoded_headers)));
            }
            IncomingEthRequest::GetBlockBodies { peer_id: _, request, response } => {
                let GetBlockBodies(hashes) = request;
                debug!("GetBlockBodies request: {}", hashes.len());

                let requested_hashes = hashes.clone();
                let recoveries = self.block_store.get_by_hashes(hashes);
                let results = match tokio::time::timeout(BODY_REQUEST_TIMEOUT, recoveries).await {
                    Ok(results) => results,
                    Err(_) => {
                        warn!("Timed out processing GetBlockBodies request");
                        Vec::new()
                    }
                };
                // reth pairs bodies with the requested headers by position, so answer with the
                // resolved prefix only; a gap would shift every later body onto the wrong header.
                let mut blocks = Vec::new();
                for (hash, result) in requested_hashes.into_iter().zip(results) {
                    match result {
                        Ok(block) => blocks.push(block),
                        Err(e) => {
                            warn!("Failed to resolve block hash {hash:?}: {e}");
                            break;
                        }
                    }
                }

                // Unlike headers, bodies are capped like reth's own request handler does: the
                // downloader buffers a shorter prefix and re-requests the rest, while a response
                // over the 10 MiB eth message cap is a protocol breach that drops the session
                // before the downloader sees anything, so it would retry the same range forever.
                let mut block_bodies = Vec::new();
                let mut total_bytes = 0;
                for block in blocks {
                    let body = block.to_reth_block(chain_id).body;
                    total_bytes += body.length();
                    block_bodies.push(body);
                    if total_bytes > SOFT_RESPONSE_LIMIT {
                        break;
                    }
                }

                let _ = response.send(Ok(BlockBodies(block_bodies)));
            }
            IncomingEthRequest::GetNodeData { .. } => debug!("GetNodeData request: {eth_req:?}"),
            eth_req => debug!("New eth protocol request: {eth_req:?}"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chainspec::MAINNET_CHAIN_ID,
        pseudo_peer::sources::{BlockSource, test_utils},
    };
    use futures::FutureExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    #[derive(Debug)]
    struct CountingSource {
        refreshes: Arc<AtomicUsize>,
        collected: Arc<Notify>,
        refreshed: Arc<Notify>,
    }

    impl BlockSource for CountingSource {
        fn collect_block(
            &self,
            height: u64,
        ) -> futures::future::BoxFuture<'static, eyre::Result<BlockAndReceipts>> {
            self.collected.notify_one();
            async move { Ok(test_utils::block(height, height as u8)) }.boxed()
        }

        fn refresh_block(
            &self,
            height: u64,
        ) -> futures::future::BoxFuture<'static, eyre::Result<BlockAndReceipts>> {
            self.refreshes.fetch_add(1, Ordering::SeqCst);
            self.refreshed.notify_one();
            async move { Ok(test_utils::block(height, height as u8)) }.boxed()
        }

        fn find_latest_block_number(&self) -> futures::future::BoxFuture<'static, Option<u64>> {
            async { Some(2) }.boxed()
        }

        fn recommended_chunk_size(&self) -> u64 {
            1
        }
    }

    fn counting_store() -> (Arc<BlockStore>, Arc<AtomicUsize>, Arc<Notify>, Arc<Notify>) {
        let refreshes = Arc::new(AtomicUsize::new(0));
        let collected = Arc::new(Notify::new());
        let refreshed = Arc::new(Notify::new());
        let source = CountingSource {
            refreshes: refreshes.clone(),
            collected: collected.clone(),
            refreshed: refreshed.clone(),
        };
        let store = Arc::new(BlockStore::new(Arc::new(Box::new(source)), None, MAINNET_CHAIN_ID));
        (store, refreshes, collected, refreshed)
    }

    #[test]
    fn source_reorg_handling_is_testnet_only() {
        assert!(source_reorgs_enabled(TESTNET_CHAIN_ID));
        assert!(!source_reorgs_enabled(MAINNET_CHAIN_ID));
        assert!(!source_reorgs_enabled(1));
    }

    #[tokio::test]
    async fn mainnet_poller_never_refreshes_source_blocks() {
        let (store, refreshes, collected, _) = counting_store();
        let (poller, start) = BlockPoller::new_suspended(MAINNET_CHAIN_ID, store, None);

        start.send(()).await.unwrap();
        collected.notified().await;

        assert_eq!(refreshes.load(Ordering::SeqCst), 0);
        poller.task.abort();
    }

    #[tokio::test]
    async fn testnet_poller_refreshes_source_blocks() {
        let (store, refreshes, _, refreshed) = counting_store();
        let (poller, start) = BlockPoller::new_suspended(TESTNET_CHAIN_ID, store, None);

        start.send(()).await.unwrap();
        refreshed.notified().await;

        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
        poller.task.abort();
    }

    /// Serves block 3 with a parent hash that never matches block 2.
    #[derive(Debug)]
    struct BrokenParentSource {
        collects: Arc<AtomicUsize>,
    }

    impl BlockSource for BrokenParentSource {
        fn collect_block(
            &self,
            height: u64,
        ) -> futures::future::BoxFuture<'static, eyre::Result<BlockAndReceipts>> {
            self.collects.fetch_add(1, Ordering::SeqCst);
            async move {
                match height {
                    3 => Ok(test_utils::block_with_parent(
                        3,
                        3,
                        alloy_primitives::B256::repeat_byte(0xee),
                    )),
                    h if h > 3 => Err(eyre::eyre!("not produced yet")),
                    h => Ok(test_utils::block(h, h as u8 + 1)),
                }
            }
            .boxed()
        }

        fn find_latest_block_number(&self) -> futures::future::BoxFuture<'static, Option<u64>> {
            async { Some(1) }.boxed()
        }

        fn recommended_chunk_size(&self) -> u64 {
            1
        }

        fn polling_interval(&self) -> Duration {
            Duration::from_millis(50)
        }
    }

    #[tokio::test]
    async fn parent_mismatch_backs_off_instead_of_spinning() {
        let collects = Arc::new(AtomicUsize::new(0));
        let source = Arc::new(
            Box::new(BrokenParentSource { collects: collects.clone() }) as Box<dyn BlockSource>
        );
        let store = Arc::new(BlockStore::new(source, None, TESTNET_CHAIN_ID));
        let (mut poller, start) = BlockPoller::new_suspended(TESTNET_CHAIN_ID, store, None);

        start.send(()).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while let Ok(Some(_)) = tokio::time::timeout_at(deadline, poller.block_rx.recv()).await {}
        poller.task.abort();

        // Roughly one rewind per 50ms interval; without the back-off this ran into the tens of
        // thousands.
        let collects = collects.load(Ordering::SeqCst);
        assert!(collects < 100, "source fetched {collects} times in 500ms");
    }

    /// Serves every requested height, each block with a distinct hash.
    #[derive(Debug)]
    struct NumberedSource;

    impl BlockSource for NumberedSource {
        fn collect_block(
            &self,
            height: u64,
        ) -> futures::future::BoxFuture<'static, eyre::Result<BlockAndReceipts>> {
            async move {
                let mut block = test_utils::block(height, 1);
                let crate::node::types::EvmBlock::Reth115(sealed) = &mut block.block;
                sealed.header.hash =
                    alloy_primitives::B256::from(alloy_primitives::U256::from(height));
                Ok(block)
            }
            .boxed()
        }

        fn find_latest_block_number(&self) -> futures::future::BoxFuture<'static, Option<u64>> {
            async { None }.boxed()
        }

        fn recommended_chunk_size(&self) -> u64 {
            1000
        }
    }

    #[tokio::test]
    async fn header_request_is_served_in_full_above_reth_peer_limits() {
        // Nanoreth's own downloader asks for up to `downloader_request_limit` headers at once
        // (10000 in shipped configs); a shorter answer stalls header sync.
        let source = Arc::new(Box::new(NumberedSource) as Box<dyn BlockSource>);
        let store = Arc::new(BlockStore::new(source, None, TESTNET_CHAIN_ID));
        let chain_spec = crate::chainspec::parser::chain_value_parser("testnet").unwrap();
        let mut peer = PseudoPeer::new(chain_spec, store);
        let (tx, rx) = tokio::sync::oneshot::channel();

        peer.process_eth_request(IncomingEthRequest::GetBlockHeaders {
            peer_id: PeerId::random(),
            request: GetBlockHeaders {
                start_block: HashOrNumber::Number(20_000),
                limit: 10_000,
                skip: 0,
                direction: HeadersDirection::Falling,
            },
            response: tx,
        })
        .await
        .unwrap();

        let headers = rx.await.unwrap().unwrap().0;
        assert_eq!(headers.len(), 10_000);
        assert_eq!(headers.first().unwrap().number, 20_000);
        assert_eq!(headers.last().unwrap().number, 10_001);
    }

    /// Serves blocks whose bodies each carry `BODY_PAYLOAD` bytes of precompile output.
    #[derive(Debug)]
    struct HeavySource;

    const BODY_PAYLOAD: usize = 1024 * 1024;

    impl BlockSource for HeavySource {
        fn collect_block(
            &self,
            height: u64,
        ) -> futures::future::BoxFuture<'static, eyre::Result<BlockAndReceipts>> {
            async move {
                let mut block = NumberedSource.collect_block(height).await?;
                block.read_precompile_calls = crate::node::types::ReadPrecompileCalls(vec![(
                    alloy_primitives::Address::ZERO,
                    vec![(
                        crate::node::types::ReadPrecompileInput {
                            input: Default::default(),
                            gas_limit: 0,
                        },
                        crate::node::types::ReadPrecompileResult::Ok {
                            gas_used: 0,
                            bytes: vec![0xab; BODY_PAYLOAD].into(),
                        },
                    )],
                )]);
                Ok(block)
            }
            .boxed()
        }

        fn find_latest_block_number(&self) -> futures::future::BoxFuture<'static, Option<u64>> {
            async { None }.boxed()
        }

        fn recommended_chunk_size(&self) -> u64 {
            1000
        }
    }

    #[tokio::test]
    async fn body_response_stops_at_the_soft_response_limit() {
        // 20 x 1 MiB bodies would exceed the 10 MiB eth message cap and drop the session.
        let source = Arc::new(Box::new(HeavySource) as Box<dyn BlockSource>);
        let store = Arc::new(BlockStore::new(source, None, TESTNET_CHAIN_ID));
        let hashes = store
            .get_by_numbers((1..=20).collect())
            .await
            .unwrap()
            .iter()
            .map(|block| block.hash())
            .collect::<Vec<_>>();
        let chain_spec = crate::chainspec::parser::chain_value_parser("testnet").unwrap();
        let mut peer = PseudoPeer::new(chain_spec, store);
        let (tx, rx) = tokio::sync::oneshot::channel();

        peer.process_eth_request(IncomingEthRequest::GetBlockBodies {
            peer_id: PeerId::random(),
            request: GetBlockBodies(hashes),
            response: tx,
        })
        .await
        .unwrap();

        let bodies = rx.await.unwrap().unwrap().0;
        let sizes = bodies.iter().map(Encodable::length).collect::<Vec<_>>();
        assert!(sizes.iter().all(|&size| size > BODY_PAYLOAD));
        // Stops at the first body that crosses the limit, like reth's own handler.
        assert_eq!(bodies.len(), SOFT_RESPONSE_LIMIT / BODY_PAYLOAD);
        assert!(sizes[..sizes.len() - 1].iter().sum::<usize>() <= SOFT_RESPONSE_LIMIT);
    }

    /// Serves heights up to `latest` after `latency`, like a remote S3 bucket. The first request
    /// for `hang_at` never completes, like a GET whose response is lost on a congested link.
    #[derive(Debug, Default)]
    struct RemoteSource {
        latest: u64,
        latency: Duration,
        hang_at: Option<u64>,
        hung: Arc<std::sync::atomic::AtomicBool>,
        collects: Arc<AtomicUsize>,
        in_flight: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
    }

    impl BlockSource for RemoteSource {
        fn collect_block(
            &self,
            height: u64,
        ) -> futures::future::BoxFuture<'static, eyre::Result<BlockAndReceipts>> {
            self.collects.fetch_add(1, Ordering::SeqCst);
            let hang = self.hang_at == Some(height) && !self.hung.swap(true, Ordering::SeqCst);
            let (latest, latency) = (self.latest, self.latency);
            let (in_flight, max_in_flight) = (self.in_flight.clone(), self.max_in_flight.clone());
            async move {
                let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_in_flight.fetch_max(now, Ordering::SeqCst);
                if hang {
                    futures::future::pending::<()>().await;
                }
                tokio::time::sleep(latency).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                if height > latest {
                    return Err(eyre::eyre!("block {height} not produced yet"));
                }
                Ok(test_utils::block(height, height as u8))
            }
            .boxed()
        }

        fn find_latest_block_number(&self) -> futures::future::BoxFuture<'static, Option<u64>> {
            async { Some(1) }.boxed()
        }

        fn recommended_chunk_size(&self) -> u64 {
            1
        }
    }

    fn remote_store(source: RemoteSource) -> Arc<BlockStore> {
        Arc::new(BlockStore::new(Arc::new(Box::new(source)), None, MAINNET_CHAIN_ID))
    }

    #[tokio::test]
    async fn tip_fetch_retries_a_hung_request_in_parallel() {
        let source = RemoteSource { latest: 10, hang_at: Some(5), ..Default::default() };
        let mut fetcher =
            TipFetcher::new(remote_store(source), true).with_hedge_delay(Duration::from_millis(20));

        let block = tokio::time::timeout(Duration::from_secs(2), fetcher.fetch(5)).await;

        assert_eq!(block.expect("fetch stayed stuck on the hung request").unwrap().number(), 5);
    }

    #[tokio::test]
    async fn tip_fetch_sends_one_request_when_the_source_answers_quickly() {
        let collects = Arc::new(AtomicUsize::new(0));
        let source = RemoteSource { latest: 10, collects: collects.clone(), ..Default::default() };
        let mut fetcher = TipFetcher::new(remote_store(source), false)
            .with_hedge_delay(Duration::from_millis(200));

        fetcher.fetch(5).await.unwrap();

        assert_eq!(collects.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn tip_fetch_reads_ahead_while_behind_the_source() {
        let latency = Duration::from_millis(20);
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let source = RemoteSource {
            latest: 1000,
            latency,
            max_in_flight: max_in_flight.clone(),
            ..Default::default()
        };
        let mut fetcher = TipFetcher::new(remote_store(source), true);

        let started = Instant::now();
        for number in 0..64 {
            assert_eq!(fetcher.fetch(number).await.unwrap().number(), number);
        }

        // One request at a time needs 64 round trips (~1.3s); reading ahead overlaps them.
        assert!(max_in_flight.load(Ordering::SeqCst) > 1);
        assert!(started.elapsed() < latency * 64 / 4, "took {:?}", started.elapsed());
    }

    #[tokio::test]
    async fn tip_fetch_goes_back_to_one_request_at_the_tip() {
        let collects = Arc::new(AtomicUsize::new(0));
        let source = RemoteSource { latest: 20, collects: collects.clone(), ..Default::default() };
        let mut fetcher = TipFetcher::new(remote_store(source), true);
        for number in 0..=20 {
            fetcher.fetch(number).await.unwrap();
        }
        assert!(fetcher.fetch(21).await.is_err());

        let before = collects.load(Ordering::SeqCst);
        assert!(fetcher.fetch(21).await.is_err());

        assert_eq!(collects.load(Ordering::SeqCst) - before, 1);
    }

    #[tokio::test]
    async fn tip_fetch_without_lookahead_requests_one_block_at_a_time() {
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let source = RemoteSource {
            latest: 100,
            latency: Duration::from_millis(1),
            max_in_flight: max_in_flight.clone(),
            ..Default::default()
        };
        let mut fetcher = TipFetcher::new(remote_store(source), false);

        for number in 0..32 {
            fetcher.fetch(number).await.unwrap();
        }

        assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn mainnet_poller_keeps_importing_past_a_hung_request() {
        let source = RemoteSource { latest: 100, hang_at: Some(3), ..Default::default() };
        let (mut poller, start) =
            BlockPoller::new_suspended(MAINNET_CHAIN_ID, remote_store(source), None);

        start.send(()).await.unwrap();
        let reached_tip = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some((number, _)) = poller.block_rx.recv().await {
                if number == 100 {
                    return;
                }
            }
        })
        .await;
        poller.task.abort();

        assert!(reached_tip.is_ok(), "poller stalled behind the hung request");
    }
}
