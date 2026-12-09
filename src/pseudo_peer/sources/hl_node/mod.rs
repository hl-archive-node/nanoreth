mod cache;
mod file_ops;
mod scan;
#[cfg(test)]
mod tests;
mod time_utils;

use self::{
    cache::LocalBlocksCache,
    file_ops::FileOperations,
    scan::{LineStream, ScanOptions, Scanner},
    time_utils::TimeUtils,
};
use super::{BlockSource, BlockSourceBoxed};
use crate::node::types::BlockAndReceipts;
use futures::future::BoxFuture;
use reth_metrics::{Metrics, metrics, metrics::Counter};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use time::OffsetDateTime;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

const HOURLY_SUBDIR: &str = "hourly";
/// About two hours of blocks at steady state (3600 blocks per hour). A catch-up file written after
/// an hl-node stall can hold more; see `LocalBlocksCache::load_file_read`.
const CACHE_SIZE: u32 = 8000;
const ONE_HOUR: Duration = Duration::from_secs(60 * 60);
const TAIL_INTERVAL: Duration = Duration::from_millis(25);
/// How often the ingest loop lists the hourly directory when the next hour's file is missing.
const MISSING_HOUR_RESCAN_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct HlNodeBlockSourceArgs {
    pub root: PathBuf,
    pub fallback_threshold: Duration,
}

/// Block source that monitors the local ingest directory for the HL node.
#[derive(Debug, Clone)]
pub struct HlNodeBlockSource {
    pub fallback: BlockSourceBoxed,
    pub local_blocks_cache: Arc<Mutex<LocalBlocksCache>>,
    pub last_local_fetch: Arc<Mutex<Option<(u64, OffsetDateTime)>>>,
    /// Held while an hourly file is read on demand, so one is read at a time.
    pub(crate) file_reads: Arc<Mutex<()>>,
    pub args: HlNodeBlockSourceArgs,
    pub metrics: HlNodeBlockSourceMetrics,
}

#[derive(Metrics, Clone)]
#[metrics(scope = "block_source.hl_node")]
pub struct HlNodeBlockSourceMetrics {
    /// How many times the HL node block source is polling for a block
    pub fetched_from_hl_node: Counter,
    /// How many times the HL node block source is fetched from the fallback
    pub fetched_from_fallback: Counter,
    /// How many times `try_collect_local_block` was faster than ingest loop
    pub file_read_triggered: Counter,
}

impl BlockSource for HlNodeBlockSource {
    fn collect_block(&self, height: u64) -> BoxFuture<'static, eyre::Result<BlockAndReceipts>> {
        let this = self.clone();
        Box::pin(async move {
            let local = Self::try_collect_local_block(
                &this.metrics,
                this.local_blocks_cache.clone(),
                this.file_reads.clone(),
                height,
            )
            .await;
            match local {
                Some(block) => Ok(this.served_locally(height, block).await),
                None => this.collect_from_fallback(height).await,
            }
        })
    }

    fn refresh_block(&self, height: u64) -> BoxFuture<'static, eyre::Result<BlockAndReceipts>> {
        let this = self.clone();
        Box::pin(async move {
            this.local_blocks_cache.lock().await.remove_block(height);
            // Read here, and the fallback asked if that finds nothing, rather than left to
            // `collect_block`: that would take a block loaded by a read that began before this
            // refresh was asked for.
            let read = Self::read_from_file(
                &this.metrics,
                this.local_blocks_cache.clone(),
                this.file_reads.clone(),
                height,
                true,
            )
            .await;
            match read {
                Some(block) => Ok(this.served_locally(height, block).await),
                None => this.collect_from_fallback(height).await,
            }
        })
    }

    fn find_latest_block_number(&self) -> BoxFuture<'static, Option<u64>> {
        let fallback = self.fallback.clone();
        let args = self.args.clone();
        Box::pin(async move {
            let Some(dir) = FileOperations::find_latest_hourly_file(&args.root) else {
                warn!(
                    "No EVM blocks from hl-node found at {:?}; fallback to s3/ingest-dir",
                    args.root
                );
                return fallback.find_latest_block_number().await;
            };

            match FileOperations::read_last_block_from_file(&dir) {
                Some((_, height)) => {
                    info!("Latest block number: {} with path {}", height, dir.display());
                    Some(height)
                }
                None => {
                    warn!(
                        "Failed to parse the hl-node hourly file at {:?}; fallback to s3/ingest-dir",
                        dir
                    );
                    fallback.find_latest_block_number().await
                }
            }
        })
    }

    /// Serves what hl-node has and fetches the rest from the fallback in one range request, so
    /// the fallback's own range handling (retries, concurrency limit) applies, rather than one
    /// single-block request per height. Like the single requests it replaces, it fails as a
    /// whole: on a fallback error, or while `collect_block` would hold a height back.
    fn collect_blocks(
        &self,
        heights: Vec<u64>,
    ) -> BoxFuture<'static, eyre::Result<Vec<BlockAndReceipts>>> {
        let this = self.clone();
        Box::pin(async move {
            let mut found = HashMap::with_capacity(heights.len());
            let mut missing = Vec::new();
            let mut asked = HashSet::with_capacity(heights.len());
            for &height in &heights {
                if !asked.insert(height) {
                    continue;
                }
                match Self::try_collect_local_block(
                    &this.metrics,
                    this.local_blocks_cache.clone(),
                    this.file_reads.clone(),
                    height,
                )
                .await
                {
                    Some(block) => {
                        found.insert(height, this.served_locally(height, block).await);
                    }
                    None => missing.push(height),
                }
            }

            if !missing.is_empty() {
                if let Some((last_height, last_poll_time)) = *this.last_local_fetch.lock().await
                    && missing.iter().any(|&height| last_height < height)
                    && Self::holds_back(last_poll_time, this.args.fallback_threshold)
                {
                    return Err(Self::held_back_error());
                }
                // Matched by number, not position: a fallback need not keep the order.
                let requested: HashSet<u64> = missing.iter().copied().collect();
                for block in this.fallback.collect_blocks(missing).await? {
                    if requested.contains(&block.number()) {
                        this.metrics.fetched_from_fallback.increment(1);
                        found.insert(block.number(), block);
                    }
                }
            }

            heights
                .iter()
                .map(|height| {
                    found
                        .get(height)
                        .cloned()
                        .ok_or_else(|| eyre::eyre!("Block {height} not returned by the fallback"))
                })
                .collect()
        })
    }

    fn recommended_chunk_size(&self) -> u64 {
        self.fallback.recommended_chunk_size()
    }

    /// While hl-node is serving the poller, a block past what it wrote is held back for
    /// `fallback_threshold` before the fallback is asked (see `collect_block`). Fetching ahead
    /// past it would skip that and send each block to the fallback, so read-ahead stops at
    /// hl-node's latest block. Once hl-node has served nothing for `fallback_threshold`, the
    /// fallback is serving the poller and read-ahead is not limited.
    fn read_ahead_limit(&self) -> BoxFuture<'static, Option<u64>> {
        let last_local_fetch = self.last_local_fetch.clone();
        let local_blocks_cache = self.local_blocks_cache.clone();
        let fallback_threshold = self.args.fallback_threshold;
        Box::pin(async move {
            let (served, served_at) = (*last_local_fetch.lock().await)?;
            if OffsetDateTime::now_utc() - served_at >= fallback_threshold {
                return None;
            }
            let written = local_blocks_cache.lock().await.latest_height();
            Some(written.map_or(served, |written| written.max(served)))
        })
    }
}

struct CurrentFile {
    path: PathBuf,
    line_stream: Option<LineStream>,
}

impl CurrentFile {
    fn from_datetime(dt: OffsetDateTime, root: &Path) -> Self {
        let (hour, day_str) = (dt.hour(), TimeUtils::date_from_datetime(dt));
        let path = root.join(HOURLY_SUBDIR).join(&day_str).join(format!("{}", hour));
        Self { path, line_stream: None }
    }

    fn open(&mut self) -> eyre::Result<()> {
        if self.line_stream.is_some() {
            return Ok(());
        }

        self.line_stream = Some(LineStream::from_path(&self.path)?);
        Ok(())
    }
}

/// Checks if a file has any blocks (i.e., hl-node is actively writing to it).
fn file_has_blocks(path: &Path) -> bool {
    LineStream::from_path(path).is_ok_and(|mut stream| {
        !Scanner::scan_hour_file(
            &mut stream,
            ScanOptions { start_height: 0, only_load_ranges: true },
        )
        .new_block_ranges
        .is_empty()
    })
}

/// Finds the hourly file to follow after the one for `dt`.
///
/// hl-node writes an hourly file only when it has blocks for that hour, so after a stall or a state
/// reload the next file can be several hours later. The next hour is checked first; otherwise the
/// directory is listed, at most once per `MISSING_HOUR_RESCAN_INTERVAL`.
#[derive(Default)]
struct NextFileFinder {
    last_listing: Option<OffsetDateTime>,
}

impl NextFileFinder {
    fn find(
        &mut self,
        root: &Path,
        dt: OffsetDateTime,
        now: OffsetDateTime,
    ) -> Option<(OffsetDateTime, CurrentFile)> {
        let next_hour = CurrentFile::from_datetime(dt + ONE_HOUR, root);
        if file_has_blocks(&next_hour.path) {
            return Some((dt + ONE_HOUR, next_hour));
        }

        if self.last_listing.is_some_and(|last| now - last < MISSING_HOUR_RESCAN_INTERVAL) {
            return None;
        }
        self.last_listing = Some(now);

        FileOperations::all_hourly_files(root)?
            .into_iter()
            .filter_map(|path| TimeUtils::datetime_from_path(&path).map(|file_dt| (file_dt, path)))
            .filter(|(file_dt, _)| *file_dt > dt)
            .find(|(_, path)| file_has_blocks(path))
            .map(|(file_dt, _)| (file_dt, CurrentFile::from_datetime(file_dt, root)))
    }
}

impl HlNodeBlockSource {
    /// Records that hl-node served `block` just now: after the lookup, which may have waited on
    /// a file read.
    async fn served_locally(&self, height: u64, block: BlockAndReceipts) -> BlockAndReceipts {
        let now = OffsetDateTime::now_utc();
        Self::update_last_fetch(self.last_local_fetch.clone(), height, now).await;
        self.metrics.fetched_from_hl_node.increment(1);
        block
    }

    /// Asks the fallback for a block hl-node does not have, unless it is held back.
    async fn collect_from_fallback(&self, height: u64) -> eyre::Result<BlockAndReceipts> {
        if let Some((last_height, last_poll_time)) = *self.last_local_fetch.lock().await
            && last_height < height
            && Self::holds_back(last_poll_time, self.args.fallback_threshold)
        {
            return Err(Self::held_back_error());
        }

        // Only blocks from hl-node reset the timer: resetting it here too would limit the
        // fallback to one block per `fallback_threshold`, so it could never catch up.
        let block = self.fallback.collect_block(height).await?;
        self.metrics.fetched_from_fallback.increment(1);
        Ok(block)
    }

    fn held_back_error() -> eyre::Report {
        eyre::eyre!(
            "Not found locally; limiting polling rate before fallback so that hl-node has chance to catch up"
        )
    }

    /// Whether a block past the one hl-node served at `last_poll_time` is still held back
    /// before the fallback is asked for it.
    fn holds_back(last_poll_time: OffsetDateTime, fallback_threshold: Duration) -> bool {
        let elapsed =
            Duration::try_from(OffsetDateTime::now_utc() - last_poll_time).unwrap_or_default();
        elapsed < fallback_threshold
    }

    async fn update_last_fetch(
        last_local_fetch: Arc<Mutex<Option<(u64, OffsetDateTime)>>>,
        height: u64,
        now: OffsetDateTime,
    ) {
        let mut last_fetch = last_local_fetch.lock().await;
        if last_fetch.is_none_or(|(h, _)| h < height) {
            *last_fetch = Some((height, now));
        }
    }

    async fn try_collect_local_block(
        metrics: &HlNodeBlockSourceMetrics,
        local_blocks_cache: Arc<Mutex<LocalBlocksCache>>,
        file_reads: Arc<Mutex<()>>,
        height: u64,
    ) -> Option<BlockAndReceipts> {
        if let Some(block) = local_blocks_cache.lock().await.get_block(height) {
            return Some(block);
        }
        Self::read_from_file(metrics, local_blocks_cache, file_reads, height, false).await
    }

    /// Reads a block from its hourly file: one ingest no longer has cached, or one to refresh.
    ///
    /// The file is read without the cache lock, so lookups of cached blocks (the tip poller's)
    /// don't wait behind it, and then loaded into the cache. One file is read at a time: a
    /// lookup that waited finds what the read before it loaded, unless it is a `refresh`, which
    /// needs a read that started after it was asked for.
    ///
    /// A read that has started runs in its own task: a caller that gives up (a peer request that
    /// timed out) leaves it to finish and be loaded, for the next lookup to find. A caller that
    /// gives up while waiting for its turn starts no read.
    async fn read_from_file(
        metrics: &HlNodeBlockSourceMetrics,
        local_blocks_cache: Arc<Mutex<LocalBlocksCache>>,
        file_reads: Arc<Mutex<()>>,
        height: u64,
        refresh: bool,
    ) -> Option<BlockAndReceipts> {
        // A height in no file has no read to wait for.
        local_blocks_cache.lock().await.get_path_for_height(height)?;
        let reading = file_reads.lock_owned().await;
        let metrics = metrics.clone();
        let read = tokio::spawn(async move {
            let _reading = reading;
            Self::read_file(&metrics, local_blocks_cache, height, refresh).await
        });
        read.await.unwrap_or_else(|err| {
            warn!(height, %err, "Reading the hourly file of a block failed");
            None
        })
    }

    async fn read_file(
        metrics: &HlNodeBlockSourceMetrics,
        local_blocks_cache: Arc<Mutex<LocalBlocksCache>>,
        height: u64,
        refresh: bool,
    ) -> Option<BlockAndReceipts> {
        for _ in 0..2 {
            let (path, start) = {
                let mut u_cache = local_blocks_cache.lock().await;
                if !refresh && let Some(block) = u_cache.get_block(height) {
                    return Some(block);
                }
                let path = u_cache.get_path_for_height(height)?;
                let start = u_cache.start_file_read(&path);
                (path, start)
            };
            info!("Loading block data from {:?}", path);
            metrics.file_read_triggered.increment(1);
            let file = path.clone();
            let read = tokio::task::spawn_blocking(move || {
                let mut line_stream = LineStream::from_path(&file)?;
                eyre::Ok(Scanner::scan_hour_file(
                    &mut line_stream,
                    ScanOptions { start_height: 0, only_load_ranges: false },
                ))
            });
            // A read that failed or panicked leaves the block to the fallback.
            let scan_result = match read.await {
                Ok(Ok(scan_result)) => scan_result,
                // Not a warning: a pruned file fails for each of its heights.
                Ok(Err(err)) => {
                    debug!(height, %err, "Failed to open the hourly file of a block");
                    return None;
                }
                Err(err) => {
                    warn!(height, %err, "Reading the hourly file of a block failed");
                    return None;
                }
            };
            let read =
                scan_result.new_blocks.iter().rfind(|block| block.number() == height).cloned();
            let mut u_cache = local_blocks_cache.lock().await;
            let loaded_below = u_cache.load_file_read(scan_result, height, start);
            // Indexed to another file while this one was read (hl-node replaced the block there):
            // what was read is not the block any more, so that file is read instead, once.
            if u_cache.get_path_for_height(height).as_ref() != Some(&path) {
                continue;
            }
            // A height left to ingest is served as it was read, unless ingest has cached it since.
            // A refresh takes the read, which began after it was asked for.
            let left_to_ingest = read.filter(|_| height >= loaded_below);
            return if refresh {
                left_to_ingest.or_else(|| u_cache.get_block(height))
            } else {
                u_cache.get_block(height).or(left_to_ingest)
            };
        }
        None
    }

    async fn try_backfill_local_blocks(
        root: &Path,
        cache: &Arc<Mutex<LocalBlocksCache>>,
        cutoff_height: u64,
    ) -> eyre::Result<()> {
        let mut u_cache = cache.lock().await;
        for subfile in FileOperations::all_hourly_files(root).unwrap_or_default() {
            if let Some((_, height)) = FileOperations::read_last_block_from_file(&subfile) {
                if height < cutoff_height {
                    continue;
                }
            } else {
                warn!("Failed to parse last line of file: {:?}", subfile);
            }
            let mut line_stream =
                LineStream::from_path(&subfile).expect("Failed to open line stream");
            let mut scan_result = Scanner::scan_hour_file(
                &mut line_stream,
                ScanOptions { start_height: cutoff_height, only_load_ranges: true },
            );
            scan_result.new_blocks.clear(); // Only store ranges, load data lazily
            u_cache.load_scan_result(scan_result);
        }
        u_cache.log_range_summary(root);
        Ok(())
    }

    async fn start_local_ingest_loop(&self, current_head: u64) {
        let root = self.args.root.to_owned();
        let cache = self.local_blocks_cache.clone();
        cache.lock().await.set_ingest(None, current_head);
        tokio::spawn(async move {
            let mut next_height = current_head;
            let mut dt = loop {
                if let Some(f) = FileOperations::find_latest_hourly_file(&root) {
                    break TimeUtils::datetime_from_path(&f).unwrap();
                }
                tokio::time::sleep(TAIL_INTERVAL).await;
            };
            let mut current_file = CurrentFile::from_datetime(dt, &root);
            cache.lock().await.set_ingest(Some(current_file.path.clone()), next_height);
            let mut next_file_finder = NextFileFinder::default();
            info!("Starting local ingest loop from height: {}", current_head);
            loop {
                let _ = current_file.open();
                if let Some(line_stream) = &mut current_file.line_stream {
                    let scan_result = Scanner::scan_hour_file(
                        line_stream,
                        ScanOptions { start_height: next_height, only_load_ranges: false },
                    );
                    next_height = scan_result.next_expected_height;
                    let mut u_cache = cache.lock().await;
                    u_cache.load_scan_result(scan_result);
                    u_cache.set_ingest(Some(current_file.path.clone()), next_height);
                }
                // Check if we should switch to the next hourly file
                let now = OffsetDateTime::now_utc();
                if dt + ONE_HOUR < now
                    && let Some((next_dt, next_file)) = next_file_finder.find(&root, dt, now)
                {
                    // Final scan of current file to catch any late-written blocks
                    if let Some(line_stream) = &mut current_file.line_stream {
                        let scan_result = Scanner::scan_hour_file(
                            line_stream,
                            ScanOptions { start_height: next_height, only_load_ranges: false },
                        );
                        next_height = scan_result.next_expected_height;
                        let mut u_cache = cache.lock().await;
                        u_cache.load_scan_result(scan_result);
                        u_cache.set_ingest(Some(current_file.path.clone()), next_height);
                    }
                    if next_dt != dt + ONE_HOUR {
                        warn!(
                            "hl-node wrote no file between {:?} and {:?}; skipping the gap",
                            current_file.path, next_file.path
                        );
                    }
                    dt = next_dt;
                    current_file = next_file;
                    info!("Moving to new file: {:?}", current_file.path);
                    continue; // Start reading new file immediately
                }
                tokio::time::sleep(TAIL_INTERVAL).await;
            }
        });
    }

    pub(crate) async fn run(&self, next_block_number: u64) -> eyre::Result<()> {
        let _ = Self::try_backfill_local_blocks(
            &self.args.root,
            &self.local_blocks_cache,
            next_block_number,
        )
        .await;
        self.start_local_ingest_loop(next_block_number).await;
        Ok(())
    }

    pub async fn new(
        fallback: BlockSourceBoxed,
        args: HlNodeBlockSourceArgs,
        next_block_number: u64,
    ) -> Self {
        let block_source = Self {
            fallback,
            args,
            local_blocks_cache: Arc::new(Mutex::new(LocalBlocksCache::new(CACHE_SIZE))),
            last_local_fetch: Arc::new(Mutex::new(None)),
            file_reads: Arc::default(),
            metrics: HlNodeBlockSourceMetrics::default(),
        };
        block_source.run(next_block_number).await.unwrap();
        block_source
    }
}
