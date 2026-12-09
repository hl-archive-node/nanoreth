use crate::node::types::BlockAndReceipts;
use auto_impl::auto_impl;
use futures::{FutureExt, StreamExt, future::BoxFuture};
use std::{sync::Arc, time::Duration};

// Module declarations
mod hl_node;
mod local;
mod rpc;
mod s3;
#[cfg(test)]
pub(super) mod test_utils;
mod utils;

// Public exports
pub use hl_node::{HlNodeBlockSource, HlNodeBlockSourceArgs};
pub use local::LocalBlockSource;
pub use rpc::RpcBlockSource;
pub use s3::S3BlockSource;

const DEFAULT_POLLING_INTERVAL: Duration = Duration::from_millis(25);

/// The source answered that it has no block at this height, as opposed to failing to answer.
#[derive(Debug, thiserror::Error)]
#[error("Block {0} not found in the source")]
pub struct BlockNotFound(pub u64);

/// Trait for block sources that can retrieve blocks from various sources
#[auto_impl(&, &mut, Box, Arc)]
pub trait BlockSource: Send + Sync + std::fmt::Debug + Unpin + 'static {
    /// Retrieves a block at the specified height
    fn collect_block(&self, height: u64) -> BoxFuture<'static, eyre::Result<BlockAndReceipts>>;

    /// Retrieves a block without trusting any source-local content cache.
    fn refresh_block(&self, height: u64) -> BoxFuture<'static, eyre::Result<BlockAndReceipts>> {
        self.collect_block(height)
    }

    /// Finds the latest block number available from this source
    fn find_latest_block_number(&self) -> BoxFuture<'static, Option<u64>>;

    /// Returns the recommended chunk size for batch operations
    fn recommended_chunk_size(&self) -> u64;

    /// Retrieves multiple blocks by height. Default implementation uses
    /// buffered concurrent calls to `collect_block`. Sources like RPC
    /// can override this to use batch endpoints for better performance.
    fn collect_blocks(
        &self,
        heights: Vec<u64>,
    ) -> BoxFuture<'static, eyre::Result<Vec<BlockAndReceipts>>> {
        let chunk_size = self.recommended_chunk_size() as usize;
        let futs: Vec<_> = heights.into_iter().map(|h| self.collect_block(h)).collect();
        async move {
            futures::stream::iter(futs)
                .buffered(chunk_size)
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .collect()
        }
        .boxed()
    }

    /// Highest block the poller may fetch ahead of the one it needs, if the source limits it.
    fn read_ahead_limit(&self) -> BoxFuture<'static, Option<u64>> {
        Box::pin(async { None })
    }

    /// Returns the polling interval
    fn polling_interval(&self) -> Duration {
        DEFAULT_POLLING_INTERVAL
    }
}

/// Type alias for a boxed block source
pub type BlockSourceBoxed = Arc<Box<dyn BlockSource>>;
