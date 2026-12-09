use super::*;
use crate::{
    node::types::{ReadPrecompileCalls, reth_compat},
    pseudo_peer::{
        BlockStore,
        sources::{LocalBlockSource, hl_node::scan::LocalBlockAndReceipts, test_utils},
    },
};
use alloy_consensus::{BlockBody, Header};
use alloy_primitives::{Address, B64, B256, Bloom, Bytes, U256};
use std::{io::Write, time::Duration};

const DEFAULT_FALLBACK_THRESHOLD_FOR_TEST: Duration = Duration::from_millis(5000);

#[test]
fn test_datetime_from_path() {
    let path = Path::new("/home/username/hl/data/evm_block_and_receipts/hourly/20250731/4");
    let dt = TimeUtils::datetime_from_path(path).unwrap();
    println!("{dt:?}");
}

#[tokio::test]
async fn test_backfill() {
    let test_path = Path::new("/root/evm_block_and_receipts");
    if !test_path.exists() {
        return;
    }

    let cache = Arc::new(Mutex::new(LocalBlocksCache::new(CACHE_SIZE)));
    HlNodeBlockSource::try_backfill_local_blocks(test_path, &cache, 1000000).await.unwrap();

    let u_cache = cache.lock().await;
    assert_eq!(
        u_cache.get_path_for_height(9735058),
        Some(test_path.join(HOURLY_SUBDIR).join("20250729").join("22"))
    );
}

fn scan_result_from_single_block(block: BlockAndReceipts) -> scan::ScanResult {
    use crate::node::types::EvmBlock;
    let height = match &block.block {
        EvmBlock::Reth115(b) => b.header.header.number,
    };
    scan::ScanResult {
        path: PathBuf::from("/nonexistent-block"),
        next_expected_height: height + 1,
        new_blocks: vec![block],
        new_block_ranges: std::iter::once(height..=height).collect(),
    }
}

fn empty_block(number: u64, timestamp: u64, extra_data: &'static [u8]) -> LocalBlockAndReceipts {
    use crate::node::types::EvmBlock;
    LocalBlockAndReceipts(
        timestamp.to_string(),
        BlockAndReceipts {
            block: EvmBlock::Reth115(reth_compat::SealedBlock {
                header: reth_compat::SealedHeader {
                    header: Header {
                        parent_hash: B256::ZERO,
                        ommers_hash: B256::ZERO,
                        beneficiary: Address::ZERO,
                        state_root: B256::ZERO,
                        transactions_root: B256::ZERO,
                        receipts_root: B256::ZERO,
                        logs_bloom: Bloom::ZERO,
                        difficulty: U256::ZERO,
                        number,
                        gas_limit: 0,
                        gas_used: 0,
                        timestamp,
                        extra_data: Bytes::from_static(extra_data),
                        mix_hash: B256::ZERO,
                        nonce: B64::ZERO,
                        base_fee_per_gas: None,
                        withdrawals_root: None,
                        blob_gas_used: None,
                        excess_blob_gas: None,
                        parent_beacon_block_root: None,
                        requests_hash: None,
                        block_access_list_hash: None,
                        slot_number: None,
                    },
                    hash: B256::ZERO,
                },
                body: BlockBody { transactions: vec![], ommers: vec![], withdrawals: None },
            }),
            receipts: vec![],
            system_txs: vec![],
            read_precompile_calls: ReadPrecompileCalls(vec![]),
            highest_precompile_address: None,
            system_tx_receipts_hash: None,
        },
    )
}

fn setup_temp_dir_and_file() -> eyre::Result<(tempfile::TempDir, std::fs::File)> {
    let now = OffsetDateTime::now_utc();
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir
        .path()
        .join(HOURLY_SUBDIR)
        .join(TimeUtils::date_from_datetime(now))
        .join(format!("{}", now.hour()));
    std::fs::create_dir_all(path.parent().unwrap())?;
    Ok((temp_dir, std::fs::File::create(path)?))
}

#[tokio::test]
async fn appended_deep_reorg_replaces_cached_branch() -> eyre::Result<()> {
    let (temp_dir, mut file) = setup_temp_dir_and_file()?;
    let ancestor = test_utils::block(39, 9);
    let old_40 = test_utils::block_with_parent(40, 10, ancestor.hash());
    let old_41 = test_utils::block_with_parent(41, 11, old_40.hash());
    let old_42 = test_utils::block_with_parent(42, 12, old_41.hash());
    for block in [&ancestor, &old_40, &old_41, &old_42] {
        writeln!(
            &mut file,
            "{}",
            serde_json::to_string(&LocalBlockAndReceipts(
                block.number().to_string(),
                block.clone(),
            ))?
        )?;
    }
    file.flush()?;

    let fallback: BlockSourceBoxed = Arc::new(Box::new(LocalBlockSource::new("/nonexistent")));
    let source = HlNodeBlockSource::new(
        fallback,
        HlNodeBlockSourceArgs {
            root: temp_dir.path().to_path_buf(),
            fallback_threshold: DEFAULT_FALLBACK_THRESHOLD_FOR_TEST,
        },
        39,
    )
    .await;
    let store = BlockStore::new(Arc::new(Box::new(source)), None, 998);
    for height in 39..=42 {
        store.get_by_number(height).await?;
    }

    let new_40 = test_utils::block_with_parent(40, 20, ancestor.hash());
    let new_41 = test_utils::block_with_parent(41, 21, new_40.hash());
    let new_42 = test_utils::block_with_parent(42, 22, new_41.hash());
    for block in [&new_40, &new_41, &new_42] {
        writeln!(
            &mut file,
            "{}",
            serde_json::to_string(&LocalBlockAndReceipts(
                block.number().to_string(),
                block.clone(),
            ))?
        )?;
    }
    file.flush()?;

    let (refreshed, changed) = store.refresh_by_number(40).await?;
    assert!(changed);
    assert_eq!(refreshed.hash(), new_40.hash());
    assert!(store.get_by_hash(old_40.hash()).await.is_err());
    assert!(store.get_by_hash(old_41.hash()).await.is_err());
    assert!(store.get_by_hash(old_42.hash()).await.is_err());
    assert_eq!(store.get_by_number(41).await?.hash(), new_41.hash());
    assert_eq!(store.get_by_number(42).await?.hash(), new_42.hash());
    Ok(())
}

struct BlockSourceHierarchy {
    block_source: HlNodeBlockSource,
    _temp_dir: tempfile::TempDir,
    file1: std::fs::File,
    current_block: LocalBlockAndReceipts,
    future_block_hl_node: LocalBlockAndReceipts,
    future_block_fallback: LocalBlockAndReceipts,
}

async fn setup_block_source_hierarchy() -> eyre::Result<BlockSourceHierarchy> {
    // Setup fallback block source
    let block_source_fallback = HlNodeBlockSource::new(
        BlockSourceBoxed::new(Box::new(LocalBlockSource::new("/nonexistent"))),
        HlNodeBlockSourceArgs {
            root: { PathBuf::from("/nonexistent") },
            fallback_threshold: DEFAULT_FALLBACK_THRESHOLD_FOR_TEST,
        },
        1000000,
    )
    .await;
    let block_hl_node_0 = empty_block(1000000, 1722633600, b"hl-node");
    let block_hl_node_1 = empty_block(1000001, 1722633600, b"hl-node");
    let block_fallback_1 = empty_block(1000001, 1722633600, b"fallback");

    let (temp_dir1, mut file1) = setup_temp_dir_and_file()?;
    writeln!(&mut file1, "{}", serde_json::to_string(&block_hl_node_0)?)?;

    let block_source = HlNodeBlockSource::new(
        BlockSourceBoxed::new(Box::new(block_source_fallback.clone())),
        HlNodeBlockSourceArgs {
            root: temp_dir1.path().to_path_buf(),
            fallback_threshold: DEFAULT_FALLBACK_THRESHOLD_FOR_TEST,
        },
        1000000,
    )
    .await;

    block_source_fallback
        .local_blocks_cache
        .lock()
        .await
        .load_scan_result(scan_result_from_single_block(block_fallback_1.1.clone()));

    Ok(BlockSourceHierarchy {
        block_source,
        _temp_dir: temp_dir1,
        file1,
        current_block: block_hl_node_0,
        future_block_hl_node: block_hl_node_1,
        future_block_fallback: block_fallback_1,
    })
}

#[tokio::test]
async fn test_update_last_fetch_no_fallback() -> eyre::Result<()> {
    let hierarchy = setup_block_source_hierarchy().await?;
    let BlockSourceHierarchy {
        block_source, current_block, future_block_hl_node, mut file1, ..
    } = hierarchy;

    let block = block_source.collect_block(1000000).await.unwrap();
    assert_eq!(block, current_block.1);

    let block = block_source.collect_block(1000001).await;
    assert!(block.is_err());

    writeln!(&mut file1, "{}", serde_json::to_string(&future_block_hl_node)?)?;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let block = block_source.collect_block(1000001).await.unwrap();
    assert_eq!(block, future_block_hl_node.1);

    Ok(())
}

#[tokio::test]
async fn test_update_last_fetch_fallback() -> eyre::Result<()> {
    let hierarchy = setup_block_source_hierarchy().await?;
    let BlockSourceHierarchy {
        block_source, current_block, future_block_fallback, mut file1, ..
    } = hierarchy;

    let block = block_source.collect_block(1000000).await.unwrap();
    assert_eq!(block, current_block.1);

    tokio::time::sleep(DEFAULT_FALLBACK_THRESHOLD_FOR_TEST).await;

    writeln!(&mut file1, "{}", serde_json::to_string(&future_block_fallback)?)?;
    let block = block_source.collect_block(1000001).await.unwrap();
    assert_eq!(block, future_block_fallback.1);

    Ok(())
}

#[tokio::test]
async fn test_fallback_keeps_up_while_hl_node_is_behind() -> eyre::Result<()> {
    let threshold = Duration::from_millis(200);
    let block_source_fallback = HlNodeBlockSource::new(
        BlockSourceBoxed::new(Box::new(LocalBlockSource::new("/nonexistent"))),
        HlNodeBlockSourceArgs {
            root: PathBuf::from("/nonexistent"),
            fallback_threshold: threshold,
        },
        1000000,
    )
    .await;
    let block_hl_node_0 = empty_block(1000000, 1722633600, b"hl-node");
    let block_fallback_1 = empty_block(1000001, 1722633601, b"fallback");
    let block_fallback_2 = empty_block(1000002, 1722633602, b"fallback");
    for block in [&block_fallback_1, &block_fallback_2] {
        block_source_fallback
            .local_blocks_cache
            .lock()
            .await
            .load_scan_result(scan_result_from_single_block(block.1.clone()));
    }

    let (temp_dir, mut file) = setup_temp_dir_and_file()?;
    writeln!(&mut file, "{}", serde_json::to_string(&block_hl_node_0)?)?;
    let block_source = HlNodeBlockSource::new(
        BlockSourceBoxed::new(Box::new(block_source_fallback)),
        HlNodeBlockSourceArgs {
            root: temp_dir.path().to_path_buf(),
            fallback_threshold: threshold,
        },
        1000000,
    )
    .await;

    assert_eq!(block_source.collect_block(1000000).await?, block_hl_node_0.1);

    // hl-node stops writing: after the threshold, consecutive blocks come from the fallback
    // without waiting for the threshold again before each one
    tokio::time::sleep(threshold).await;
    assert_eq!(block_source.collect_block(1000001).await?, block_fallback_1.1);
    assert_eq!(block_source.collect_block(1000002).await?, block_fallback_2.1);

    Ok(())
}

fn write_hourly_file(
    root: &Path,
    dt: OffsetDateTime,
    blocks: &[&LocalBlockAndReceipts],
) -> eyre::Result<()> {
    let path = root
        .join(HOURLY_SUBDIR)
        .join(TimeUtils::date_from_datetime(dt))
        .join(format!("{}", dt.hour()));
    std::fs::create_dir_all(path.parent().unwrap())?;
    let mut file = std::fs::File::create(path)?;
    for block in blocks {
        writeln!(&mut file, "{}", serde_json::to_string(block)?)?;
    }
    Ok(())
}

#[tokio::test]
async fn ingest_loop_follows_past_an_hour_without_a_file() -> eyre::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let start = OffsetDateTime::now_utc() - Duration::from_secs(3 * 60 * 60);
    let block_0 = empty_block(1000000, 1722633600, b"hl-node");
    let block_1 = empty_block(1000001, 1722633601, b"hl-node");
    write_hourly_file(temp_dir.path(), start, &[&block_0])?;

    let block_source = HlNodeBlockSource::new(
        BlockSourceBoxed::new(Box::new(LocalBlockSource::new("/nonexistent"))),
        HlNodeBlockSourceArgs {
            root: temp_dir.path().to_path_buf(),
            fallback_threshold: DEFAULT_FALLBACK_THRESHOLD_FOR_TEST,
        },
        1000000,
    )
    .await;
    assert_eq!(block_source.collect_block(1000000).await?, block_0.1);

    // Let the ingest loop start following the first file.
    tokio::time::sleep(Duration::from_millis(200)).await;

    // hl-node writes nothing for the next hour, then resumes an hour later.
    write_hourly_file(temp_dir.path(), start + Duration::from_secs(2 * 60 * 60), &[&block_1])?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(block) = block_source.collect_block(1000001).await {
            assert_eq!(block, block_1.1);
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "ingest loop never moved past the gap");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

#[test]
fn test_hourly_files_sort() -> eyre::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    // create 20250826/9, 20250826/14
    let targets = [("20250826", "9"), ("20250826", "14")];
    for (date, hour) in targets {
        let hourly_file = temp_dir.path().join(HOURLY_SUBDIR).join(date).join(hour);
        let parent = hourly_file.parent().unwrap();
        std::fs::create_dir_all(parent)?;
        std::fs::File::create(hourly_file)?;
    }
    let files = FileOperations::all_hourly_files(temp_dir.path()).unwrap();
    let file_names: Vec<_> =
        files.into_iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();

    assert_eq!(file_names, ["9", "14"]);
    Ok(())
}

/// Fallback that records which single-block and range requests reach it.
#[derive(Debug, Default)]
struct RecordingFallback {
    single: Arc<std::sync::Mutex<Vec<u64>>>,
    ranges: Arc<std::sync::Mutex<Vec<Vec<u64>>>>,
    /// Whether range requests answer in reverse order.
    reversed: bool,
}

impl BlockSource for RecordingFallback {
    fn collect_block(&self, height: u64) -> BoxFuture<'static, eyre::Result<BlockAndReceipts>> {
        self.single.lock().unwrap().push(height);
        Box::pin(async move { Ok(test_utils::block(height, 0)) })
    }

    fn collect_blocks(
        &self,
        heights: Vec<u64>,
    ) -> BoxFuture<'static, eyre::Result<Vec<BlockAndReceipts>>> {
        self.ranges.lock().unwrap().push(heights.clone());
        let mut blocks: Vec<_> = heights.into_iter().map(|h| test_utils::block(h, 0)).collect();
        if self.reversed {
            blocks.reverse();
        }
        Box::pin(async move { Ok(blocks) })
    }

    fn find_latest_block_number(&self) -> BoxFuture<'static, Option<u64>> {
        Box::pin(async { None })
    }

    fn recommended_chunk_size(&self) -> u64 {
        1000
    }
}

/// A source over the hourly files under `root` with a recording fallback, started at 1000000.
async fn source_at_1000000(
    fallback: RecordingFallback,
    root: &Path,
    fallback_threshold: Duration,
) -> HlNodeBlockSource {
    HlNodeBlockSource::new(
        BlockSourceBoxed::new(Box::new(fallback)),
        HlNodeBlockSourceArgs { root: root.to_path_buf(), fallback_threshold },
        1000000,
    )
    .await
}

#[tokio::test]
async fn range_fetch_sends_local_misses_to_the_fallback_as_one_range() -> eyre::Result<()> {
    let fallback = RecordingFallback::default();
    let (single, ranges) = (fallback.single.clone(), fallback.ranges.clone());
    let local = empty_block(1000000, 1722633600, b"hl-node");
    let (temp_dir, mut file) = setup_temp_dir_and_file()?;
    writeln!(&mut file, "{}", serde_json::to_string(&local)?)?;
    let block_source =
        source_at_1000000(fallback, temp_dir.path(), DEFAULT_FALLBACK_THRESHOLD_FOR_TEST).await;

    let blocks = block_source.collect_blocks(vec![999998, 1000000, 999999]).await?;

    assert_eq!(
        blocks.iter().map(|block| block.number()).collect::<Vec<_>>(),
        [999998, 1000000, 999999]
    );
    assert_eq!(blocks[1], local.1);
    assert_eq!(*ranges.lock().unwrap(), [vec![999998, 999999]]);
    assert!(single.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn range_fetch_holds_back_past_hl_nodes_last_block() -> eyre::Result<()> {
    let fallback = RecordingFallback::default();
    let (single, ranges) = (fallback.single.clone(), fallback.ranges.clone());
    let local = empty_block(1000000, 1722633600, b"hl-node");
    let (temp_dir, mut file) = setup_temp_dir_and_file()?;
    writeln!(&mut file, "{}", serde_json::to_string(&local)?)?;
    let block_source = source_at_1000000(fallback, temp_dir.path(), Duration::from_secs(60)).await;

    // 1000001 is past hl-node's last block and hl-node gets time to write it, as for a single
    // block: the fallback is not asked.
    assert!(block_source.collect_blocks(vec![999999, 1000000, 1000001]).await.is_err());
    assert!(ranges.lock().unwrap().is_empty());
    assert!(single.lock().unwrap().is_empty());

    // Blocks hl-node is behind on are not held back.
    let blocks = block_source.collect_blocks(vec![999999, 1000000]).await?;
    assert_eq!(blocks.iter().map(|block| block.number()).collect::<Vec<_>>(), [999999, 1000000]);
    assert_eq!(*ranges.lock().unwrap(), [vec![999999]]);
    Ok(())
}

#[tokio::test]
async fn read_ahead_stops_at_hl_node_while_it_serves_the_poller() -> eyre::Result<()> {
    let local = empty_block(1000000, 1722633600, b"hl-node");
    let (temp_dir, mut file) = setup_temp_dir_and_file()?;
    writeln!(&mut file, "{}", serde_json::to_string(&local)?)?;
    let source =
        |threshold| source_at_1000000(RecordingFallback::default(), temp_dir.path(), threshold);

    let serving = source(Duration::from_secs(60)).await;
    // Before hl-node served a block, nothing limits read-ahead.
    assert_eq!(serving.read_ahead_limit().await, None);
    serving.collect_block(1000000).await?;
    assert_eq!(serving.read_ahead_limit().await, Some(1000000));

    // hl-node served nothing for `fallback_threshold`: the fallback is serving the poller.
    let idle = source(Duration::ZERO).await;
    idle.collect_block(1000000).await?;
    assert_eq!(idle.read_ahead_limit().await, None);
    Ok(())
}

#[tokio::test]
async fn range_fetch_matches_fallback_blocks_by_number() -> eyre::Result<()> {
    let fallback = RecordingFallback { reversed: true, ..Default::default() };
    let (single, ranges) = (fallback.single.clone(), fallback.ranges.clone());
    let block_source = source_at_1000000(fallback, Path::new("/nonexistent"), Duration::ZERO).await;

    let asked = vec![1000000, 1000001, 1000002, 1000000];
    let blocks = block_source.collect_blocks(asked.clone()).await?;

    assert_eq!(blocks.iter().map(|block| block.number()).collect::<Vec<_>>(), asked);
    // A height asked twice is fetched once.
    assert_eq!(*ranges.lock().unwrap(), [vec![1000000, 1000001, 1000002]]);
    assert!(single.lock().unwrap().is_empty());
    Ok(())
}

/// A source over the hourly files under `root`, which ingest has indexed but not cached.
/// Built without `new`, so no ingest loop reads them into the cache.
async fn source_with_unloaded_files(root: &Path) -> eyre::Result<HlNodeBlockSource> {
    let block_source = HlNodeBlockSource {
        fallback: BlockSourceBoxed::new(Box::new(RecordingFallback::default())),
        args: HlNodeBlockSourceArgs {
            root: root.to_path_buf(),
            fallback_threshold: Duration::ZERO,
        },
        local_blocks_cache: Arc::new(Mutex::new(LocalBlocksCache::new(64))),
        last_local_fetch: Arc::default(),
        file_reads: Arc::default(),
        metrics: HlNodeBlockSourceMetrics::default(),
    };
    index_files(&block_source, root).await?;
    Ok(block_source)
}

/// Indexes the heights the hourly files under `root` hold now, as ingest would.
async fn index_files(block_source: &HlNodeBlockSource, root: &Path) -> eyre::Result<()> {
    for path in FileOperations::all_hourly_files(root).expect("hourly files") {
        let ranges_only = Scanner::scan_hour_file(
            &mut LineStream::from_path(&path)?,
            ScanOptions { start_height: 0, only_load_ranges: true },
        );
        block_source.local_blocks_cache.lock().await.load_scan_result(ranges_only);
    }
    Ok(())
}

fn append_block(file: &mut std::fs::File, block: &BlockAndReceipts) -> eyre::Result<()> {
    let line = LocalBlockAndReceipts(block.number().to_string(), block.clone());
    writeln!(file, "{}", serde_json::to_string(&line)?)?;
    Ok(file.flush()?)
}

fn hash_of(height: u64, version: u8) -> alloy_primitives::B256 {
    test_utils::block(height, version).hash()
}

#[tokio::test]
async fn a_block_ingest_has_not_cached_is_read_from_its_file_once() -> eyre::Result<()> {
    // Also when ingest is to start at that block but has read nothing yet.
    for ingest_at_the_block in [false, true] {
        let (temp_dir, mut file) = setup_temp_dir_and_file()?;
        for height in 100..104 {
            append_block(&mut file, &test_utils::block(height, 1))?;
        }
        let block_source = source_with_unloaded_files(temp_dir.path()).await?;
        if ingest_at_the_block {
            let path = FileOperations::find_latest_hourly_file(temp_dir.path()).expect("file");
            block_source.local_blocks_cache.lock().await.set_ingest(Some(path), 100);
        }

        assert_eq!(block_source.collect_block(100).await?.hash(), hash_of(100, 1));

        // The read loaded the file's other blocks: they are served with the file gone.
        std::fs::remove_dir_all(temp_dir.path().join(HOURLY_SUBDIR))?;
        for height in 101..104 {
            assert_eq!(block_source.collect_block(height).await?.hash(), hash_of(height, 1));
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_refresh_reads_the_file_again_and_replaces_what_it_replaced() -> eyre::Result<()> {
    let (temp_dir, mut file) = setup_temp_dir_and_file()?;
    for height in 100..103 {
        append_block(&mut file, &test_utils::block(height, 1))?;
    }
    let block_source = source_with_unloaded_files(temp_dir.path()).await?;
    assert_eq!(block_source.collect_block(100).await?.hash(), hash_of(100, 1));

    // hl-node appends replacements for 101 and 102.
    append_block(&mut file, &test_utils::block(101, 2))?;
    append_block(&mut file, &test_utils::block(102, 2))?;

    // Cached blocks are served as they are until a refresh.
    assert_eq!(block_source.collect_block(101).await?.hash(), hash_of(101, 1));
    assert_eq!(block_source.refresh_block(101).await?.hash(), hash_of(101, 2));
    assert_eq!(block_source.collect_block(102).await?.hash(), hash_of(102, 2));
    Ok(())
}

#[tokio::test]
async fn a_cached_block_does_not_wait_on_a_file_being_read() -> eyre::Result<()> {
    let (temp_dir, mut file) = setup_temp_dir_and_file()?;
    append_block(&mut file, &test_utils::block(100, 1))?;
    let block_source = source_with_unloaded_files(temp_dir.path()).await?;
    block_source.collect_block(100).await?;

    let _reading = block_source.file_reads.lock().await;

    // Nor does a block that is in no file.
    let lookups =
        async { (block_source.collect_block(100).await, block_source.collect_block(300).await) };
    let (cached, in_no_file) = tokio::time::timeout(Duration::from_secs(10), lookups).await?;
    assert_eq!(cached?.number(), 100);
    assert_eq!(in_no_file?.number(), 300, "from the fallback");
    Ok(())
}

#[tokio::test]
async fn a_file_read_whose_caller_gave_up_is_still_loaded() -> eyre::Result<()> {
    let (temp_dir, mut file) = setup_temp_dir_and_file()?;
    append_block(&mut file, &test_utils::block(100, 1))?;
    let block_source = source_with_unloaded_files(temp_dir.path()).await?;

    // The caller gives up once its read has started.
    let cache = block_source.local_blocks_cache.clone();
    let mut lookup = Box::pin(HlNodeBlockSource::read_from_file(
        &block_source.metrics,
        cache.clone(),
        block_source.file_reads.clone(),
        100,
        false,
    ));
    assert!(futures::poll!(&mut lookup).is_pending());
    assert!(block_source.file_reads.try_lock().is_err(), "the read has its turn");
    drop(lookup);

    tokio::time::timeout(Duration::from_secs(10), async {
        while cache.lock().await.get_block(100).is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn a_caller_that_gave_up_waiting_for_a_file_read_starts_none() -> eyre::Result<()> {
    let (temp_dir, mut file) = setup_temp_dir_and_file()?;
    append_block(&mut file, &test_utils::block(100, 1))?;
    let block_source = source_with_unloaded_files(temp_dir.path()).await?;

    let reading = block_source.file_reads.lock().await;
    let lookup = block_source.collect_block(100);
    assert!(tokio::time::timeout(Duration::from_millis(50), lookup).await.is_err());
    drop(reading);

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(block_source.local_blocks_cache.lock().await.get_block(100).is_none());
    Ok(())
}

#[test]
fn a_scan_of_blocks_below_the_start_height_expects_the_start_height_next() -> eyre::Result<()> {
    let (temp_dir, mut file) = setup_temp_dir_and_file()?;
    append_block(&mut file, &test_utils::block(98, 1))?;
    append_block(&mut file, &test_utils::block(99, 1))?;
    let path = FileOperations::find_latest_hourly_file(temp_dir.path()).expect("hourly file");
    let scan = |start_height| -> eyre::Result<scan::ScanResult> {
        Ok(Scanner::scan_hour_file(
            &mut LineStream::from_path(&path)?,
            ScanOptions { start_height, only_load_ranges: false },
        ))
    };

    // hl-node is behind the node's next block, 1000: that is still the next one to read.
    let behind = scan(1000)?;
    assert_eq!(behind.next_expected_height, 1000);
    assert!(behind.new_blocks.is_empty());

    assert_eq!(scan(99)?.next_expected_height, 100);
    assert_eq!(scan(0)?.next_expected_height, 100);
    Ok(())
}
