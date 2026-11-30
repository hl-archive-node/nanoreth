use crate::chainspec::HlChainSpec;

use super::{
    block_store::{BlockStore, DbBlockNumberFn},
    patch::GapBlocks,
    sources::{
        BlockSourceBoxed, HlNodeBlockSource, HlNodeBlockSourceArgs, LocalBlockSource,
        RpcBlockSource, S3BlockSource,
    },
};
use aws_config::{BehaviorVersion, timeout::TimeoutConfig};
use std::{env::home_dir, path::PathBuf, sync::Arc, time::Duration};
use tracing::info;

/// Bounds each S3 request attempt up to the response headers. The SDK sets no read or
/// operation timeout by default, so a request whose response never arrives waits forever
/// and stalls the sequential block poller. A timed-out attempt is a transient error the
/// SDK retries. Response bodies are bounded by the SDK's stalled-stream protection.
const S3_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct BlockSourceConfig {
    pub source_type: BlockSourceType,
    pub block_source_from_node: Option<HlNodeBlockSourceArgs>,
    /// Blocks served in place of the source, loaded from `--gap-blocks` files.
    pub gap_blocks: GapBlocks,
}

#[derive(Debug, Clone)]
pub enum BlockSourceType {
    S3Default { polling_interval: Duration, concurrency: usize },
    S3 { bucket: String, polling_interval: Duration, concurrency: usize },
    Local { path: PathBuf },
    Rpc { url: String, polling_interval: Duration },
}

impl BlockSourceConfig {
    fn new(source_type: BlockSourceType) -> Self {
        Self { source_type, block_source_from_node: None, gap_blocks: GapBlocks::default() }
    }

    pub async fn s3_default(polling_interval: Duration, concurrency: usize) -> Self {
        Self::new(BlockSourceType::S3Default { polling_interval, concurrency })
    }

    pub async fn s3(bucket: String, polling_interval: Duration, concurrency: usize) -> Self {
        Self::new(BlockSourceType::S3 { bucket, polling_interval, concurrency })
    }

    pub fn local(path: PathBuf) -> Self {
        Self::new(BlockSourceType::Local { path })
    }

    pub fn rpc(url: String, polling_interval: Duration) -> Self {
        Self::new(BlockSourceType::Rpc { url, polling_interval })
    }

    pub fn local_default() -> Self {
        Self::local(
            home_dir()
                .expect("home dir not found")
                .join("hl")
                .join("data")
                .join("evm_block_and_receipts"),
        )
    }

    pub fn with_block_source_from_node(
        mut self,
        block_source_from_node: HlNodeBlockSourceArgs,
    ) -> Self {
        self.block_source_from_node = Some(block_source_from_node);
        self
    }

    pub fn with_gap_blocks(mut self, gap_blocks: GapBlocks) -> Self {
        self.gap_blocks = gap_blocks;
        self
    }

    pub async fn create_block_source(&self, chain_spec: HlChainSpec) -> BlockSourceBoxed {
        match &self.source_type {
            BlockSourceType::S3Default { polling_interval, concurrency } => {
                s3_block_source(chain_spec.official_s3_bucket(), *polling_interval, *concurrency)
                    .await
            }
            BlockSourceType::S3 { bucket, polling_interval, concurrency } => {
                s3_block_source(bucket, *polling_interval, *concurrency).await
            }
            BlockSourceType::Local { path } => {
                Arc::new(Box::new(LocalBlockSource::new(path.clone())))
            }
            BlockSourceType::Rpc { url, polling_interval } => {
                Arc::new(Box::new(RpcBlockSource::new(url.clone(), *polling_interval)))
            }
        }
    }

    pub async fn create_block_source_from_node(
        &self,
        next_block_number: u64,
        fallback_block_source: BlockSourceBoxed,
    ) -> BlockSourceBoxed {
        let Some(block_source_from_node) = self.block_source_from_node.as_ref() else {
            return fallback_block_source;
        };

        Arc::new(Box::new(
            HlNodeBlockSource::new(
                fallback_block_source,
                block_source_from_node.clone(),
                next_block_number,
            )
            .await,
        ))
    }

    pub async fn create_block_store(
        &self,
        chain_spec: HlChainSpec,
        next_block_number: u64,
        db_block_number: Option<DbBlockNumberFn>,
    ) -> Arc<BlockStore> {
        let chain_id = chain_spec.inner.chain().id();
        let block_source = self.create_block_source(chain_spec).await;
        let block_source =
            self.create_block_source_from_node(next_block_number, block_source).await;
        Arc::new(
            BlockStore::new(block_source, db_block_number, chain_id)
                .with_gap_blocks(self.gap_blocks.blocks().cloned()),
        )
    }
}

async fn s3_block_source(
    bucket: impl AsRef<str>,
    polling_interval: Duration,
    concurrency: usize,
) -> BlockSourceBoxed {
    let config = aws_config::defaults(BehaviorVersion::latest())
        .region("ap-northeast-1")
        .timeout_config(
            TimeoutConfig::builder().operation_attempt_timeout(S3_ATTEMPT_TIMEOUT).build(),
        )
        .load()
        .await;
    let mut s3_config = aws_sdk_s3::config::Builder::from(&config);

    // Optional read-through cache (see the `s3-proxy` tool). Block objects are immutable, so a
    // local mirror serves repeated syncs without re-paying S3 latency or requester-pays egress.
    // Path-style addressing is required: the proxy is reached by address, not by bucket hostname.
    if let Ok(endpoint) = std::env::var("HL_S3_ENDPOINT_URL") {
        info!("Using S3 endpoint override: {endpoint}");
        s3_config = s3_config.endpoint_url(endpoint).force_path_style(true);
    }

    let client = aws_sdk_s3::Client::from_conf(s3_config.build());
    Arc::new(Box::new(S3BlockSource::new(
        client,
        bucket.as_ref().to_string(),
        polling_interval,
        concurrency,
    )))
}
