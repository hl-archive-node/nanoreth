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
    collections::VecDeque,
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

/// Blocks fetched at once while the poller is behind the source.
const TIP_MAX_LOOKAHEAD: usize = 16;

/// A fetch spawned ahead of the poller. It keeps running while the poller waits on the import
/// channel, and is cancelled when dropped.
struct QueuedFetch {
    height: u64,
    task: JoinHandle<eyre::Result<BlockAndReceipts>>,
}

impl QueuedFetch {
    async fn result(&mut self) -> eyre::Result<BlockAndReceipts> {
        match (&mut self.task).await {
            Ok(result) => result,
            // A panic in a fetch stops the poller, as when it fetched in its own task.
            Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
            Err(err) => Err(eyre::eyre!("block fetch task: {err}")),
        }
    }
}

impl Drop for QueuedFetch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Fetches the blocks the poller asks for, in order.
///
/// A source such as S3 can be far from the node, so each request costs a long round trip and
/// fetching one block at a time caps the poller at one block per round trip. So once two
/// fetches in a row succeed (the poller is behind the source), the next blocks are fetched
/// ahead in background tasks, up to the source's `read_ahead_limit`. A miss means the poller
/// reached the tip, and it goes back to one request at a time; fetches already running are
/// kept, since a miss can also be a transient error in the middle of a catch-up. Slow requests
/// are hedged by the source itself.
struct TipFetcher {
    block_store: Arc<BlockStore>,
    max_lookahead: usize,
    /// Blocks kept in flight after a success, the next one included. 1 means none ahead.
    lookahead: usize,
    /// Whether the previous fetch succeeded. At the tip a success normally follows a miss, so
    /// read-ahead only starts on the second success in a row and sends nothing past the tip
    /// there. A source that produces blocks faster than the polling interval can still give two
    /// in a row at the tip, sending a few requests ahead that miss.
    last_ok: bool,
    /// Fetches spawned ahead, by ascending contiguous height.
    queue: VecDeque<QueuedFetch>,
    /// Height of the last block returned.
    last_returned: Option<u64>,
}

impl TipFetcher {
    fn new(block_store: Arc<BlockStore>, lookahead: bool) -> Self {
        Self {
            block_store,
            max_lookahead: if lookahead { TIP_MAX_LOOKAHEAD } else { 1 },
            lookahead: 1,
            last_ok: false,
            queue: VecDeque::new(),
            last_returned: None,
        }
    }

    fn spawn(&self, height: u64) -> QueuedFetch {
        let block_store = self.block_store.clone();
        let task = tokio::spawn(async move { block_store.get_by_number(height).await });
        QueuedFetch { height, task }
    }

    async fn fetch(&mut self, number: u64) -> eyre::Result<BlockAndReceipts> {
        // The poller moved back (a source reorg): what is queued was fetched for the old chain.
        if self.last_returned.is_some_and(|last| number <= last) {
            self.queue.clear();
        }
        while self.queue.front().is_some_and(|queued| queued.height < number) {
            self.queue.pop_front();
        }
        let queued = match self.queue.front() {
            Some(queued) if queued.height == number => self.queue.pop_front(),
            _ => None,
        };

        let result = match queued {
            // A fetch sent ahead may have missed only because the block did not exist yet when
            // it was sent, so a miss from it is asked for again before the poller backs off.
            Some(mut queued) => match queued.result().await {
                Ok(block) => Ok(block),
                Err(_) => self.spawn(number).result().await,
            },
            None => self.spawn(number).result().await,
        };
        if result.is_ok() {
            self.last_returned = Some(number);
        }

        if result.is_ok() {
            if self.last_ok {
                self.lookahead = (self.lookahead * 2).min(self.max_lookahead);
            }
            self.last_ok = true;
            if self.lookahead > 1 {
                let limit = self.block_store.read_ahead_limit().await;
                let mut next = self.queue.back().map_or(number + 1, |queued| queued.height + 1);
                while next <= number + self.lookahead as u64
                    && limit.is_none_or(|limit| next <= limit)
                {
                    let fetch = self.spawn(next);
                    self.queue.push_back(fetch);
                    next += 1;
                }
            }
        } else {
            self.lookahead = 1;
            self.last_ok = false;
        }
        result
    }
}

impl std::fmt::Debug for TipFetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TipFetcher")
            .field("lookahead", &self.lookahead)
            .field("queued", &self.queue.len())
            .field("queue_start", &self.queue.front().map(|queued| queued.height))
            .finish_non_exhaustive()
    }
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
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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

    /// Serves heights up to `latest` after `latency`, like a remote S3 bucket: whether a block
    /// exists is decided when the request is sent. The first `fail_times` requests for `fail_at`
    /// fail after `fail_after`, like a transient S3 error.
    #[derive(Debug, Default)]
    struct RemoteSource {
        latest: Arc<AtomicU64>,
        latency: Duration,
        fail_at: Option<u64>,
        fail_after: Duration,
        fail_times: usize,
        failed: Arc<AtomicUsize>,
        collected: Arc<std::sync::Mutex<Vec<u64>>>,
        in_flight: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
        read_ahead_limit: Option<u64>,
    }

    impl RemoteSource {
        fn up_to(latest: u64) -> Self {
            Self { latest: Arc::new(AtomicU64::new(latest)), ..Default::default() }
        }
    }

    impl BlockSource for RemoteSource {
        fn collect_block(
            &self,
            height: u64,
        ) -> futures::future::BoxFuture<'static, eyre::Result<BlockAndReceipts>> {
            self.collected.lock().unwrap().push(height);
            let fail = self.fail_at == Some(height)
                && self.failed.fetch_add(1, Ordering::SeqCst) < self.fail_times;
            let exists = height <= self.latest.load(Ordering::SeqCst);
            let (latency, fail_after) = (self.latency, self.fail_after);
            let (in_flight, max_in_flight) = (self.in_flight.clone(), self.max_in_flight.clone());
            async move {
                let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_in_flight.fetch_max(now, Ordering::SeqCst);
                if fail {
                    tokio::time::sleep(fail_after).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    return Err(eyre::eyre!("transient error for block {height}"));
                }
                tokio::time::sleep(latency).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                if !exists {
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

        fn read_ahead_limit(&self) -> futures::future::BoxFuture<'static, Option<u64>> {
            let limit = self.read_ahead_limit;
            async move { limit }.boxed()
        }
    }

    fn remote_store(source: RemoteSource) -> Arc<BlockStore> {
        Arc::new(BlockStore::new(Arc::new(Box::new(source)), None, MAINNET_CHAIN_ID))
    }

    fn collects_of(collected: &std::sync::Mutex<Vec<u64>>, height: u64) -> usize {
        collected.lock().unwrap().iter().filter(|&&h| h == height).count()
    }

    /// Waits until the read-ahead tasks have got as far as `done` says.
    async fn wait_for(done: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("read-ahead did not get there in time");
    }

    #[tokio::test]
    async fn tip_fetch_reads_ahead_while_behind_the_source() {
        let source =
            RemoteSource { latency: Duration::from_millis(20), ..RemoteSource::up_to(1000) };
        let max_in_flight = source.max_in_flight.clone();
        let mut fetcher = TipFetcher::new(remote_store(source), true);

        for number in 0..64 {
            assert_eq!(fetcher.fetch(number).await.unwrap().number(), number);
        }

        let max_in_flight = max_in_flight.load(Ordering::SeqCst);
        assert!(max_in_flight > 1, "fetched one block at a time");
        assert!(max_in_flight <= TIP_MAX_LOOKAHEAD, "{max_in_flight} fetches in flight");
    }

    #[tokio::test]
    async fn tip_fetch_sends_no_request_past_the_tip() {
        let source = RemoteSource::up_to(20);
        let (latest, collected) = (source.latest.clone(), source.collected.clone());
        let mut fetcher = TipFetcher::new(remote_store(source), true);

        // At the tip each block is missed once, then found after it is produced.
        for number in 21..31 {
            assert!(fetcher.fetch(number).await.is_err());
            latest.store(number, Ordering::SeqCst);
            assert_eq!(fetcher.fetch(number).await.unwrap().number(), number);
        }

        assert_eq!(collected.lock().unwrap().len(), 20);
    }

    #[tokio::test]
    async fn tip_fetch_asks_again_for_a_block_read_ahead_before_it_existed() {
        let source = RemoteSource::up_to(10);
        let latest = source.latest.clone();
        let (collected, in_flight) = (source.collected.clone(), source.in_flight.clone());
        let mut fetcher = TipFetcher::new(remote_store(source), true);
        for number in 0..=10 {
            fetcher.fetch(number).await.unwrap();
        }
        // Let the fetches read ahead past 10 miss.
        wait_for(|| collects_of(&collected, 11) >= 1 && in_flight.load(Ordering::SeqCst) == 0)
            .await;

        latest.store(12, Ordering::SeqCst);

        assert_eq!(fetcher.fetch(11).await.unwrap().number(), 11);
        assert_eq!(fetcher.fetch(12).await.unwrap().number(), 12);
    }

    #[tokio::test]
    async fn tip_fetch_drops_read_ahead_when_the_poller_moves_back() {
        let source = RemoteSource::up_to(100);
        let collected = source.collected.clone();
        let store = remote_store(source);
        let mut fetcher = TipFetcher::new(store.clone(), true);
        for number in 0..=10 {
            fetcher.fetch(number).await.unwrap();
        }
        wait_for(|| collects_of(&collected, 11) >= 1).await;

        // A source reorg drops the blocks above 9 and moves the poller back to 10; the 11 read
        // ahead belongs to the old chain and must be fetched again.
        store.invalidate_above(9);
        fetcher.fetch(10).await.unwrap();
        let before = collects_of(&collected, 11);
        fetcher.fetch(11).await.unwrap();

        assert_eq!(collects_of(&collected, 11), before + 1);
    }

    #[tokio::test]
    async fn tip_fetch_keeps_reading_ahead_past_a_transient_error() {
        // Twice: the read-ahead for 40 fails, and so does asking again for it.
        let source = RemoteSource { fail_at: Some(40), fail_times: 2, ..RemoteSource::up_to(1000) };
        let collected = source.collected.clone();
        let mut fetcher = TipFetcher::new(remote_store(source), true);

        for number in 0..40 {
            fetcher.fetch(number).await.unwrap();
        }
        assert!(fetcher.fetch(40).await.is_err());
        for number in 40..64 {
            fetcher.fetch(number).await.unwrap();
        }

        // The blocks read ahead behind the failed one are used, not fetched again.
        for height in 41..=55 {
            assert_eq!(collects_of(&collected, height), 1, "block {height}");
        }
    }

    #[tokio::test]
    async fn tip_fetch_reads_ahead_no_further_than_the_source_allows() {
        let source = RemoteSource { read_ahead_limit: Some(20), ..RemoteSource::up_to(1000) };
        let (collected, in_flight) = (source.collected.clone(), source.in_flight.clone());
        let mut fetcher = TipFetcher::new(remote_store(source), true);

        for number in 0..=10 {
            fetcher.fetch(number).await.unwrap();
        }
        wait_for(|| {
            collected.lock().unwrap().iter().max() >= Some(&20)
                && in_flight.load(Ordering::SeqCst) == 0
        })
        .await;

        assert_eq!(collected.lock().unwrap().iter().max(), Some(&20));
    }

    #[tokio::test]
    async fn tip_fetch_without_lookahead_requests_one_block_at_a_time() {
        let source = RemoteSource { latency: Duration::from_millis(1), ..RemoteSource::up_to(100) };
        let max_in_flight = source.max_in_flight.clone();
        let mut fetcher = TipFetcher::new(remote_store(source), false);

        for number in 0..32 {
            fetcher.fetch(number).await.unwrap();
        }

        assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);
    }
}
