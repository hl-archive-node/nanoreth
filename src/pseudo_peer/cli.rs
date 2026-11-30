use std::{path::PathBuf, time::Duration};

use crate::pseudo_peer::HlNodeBlockSourceArgs;

use super::{config::BlockSourceConfig, patch::load_gap_files};
use clap::{Args, Parser};
use reth_node_core::args::LogArgs;

#[derive(Debug, Clone, Args)]
pub struct BlockSourceArgs {
    /// Block source to use for the benchmark.
    /// Example: s3://hl-mainnet-evm-blocks
    /// Example: /home/user/personal/evm-blocks
    ///
    /// For S3, you can use environment variables like AWS_PROFILE, etc.
    #[arg(long, alias = "ingest-dir")]
    block_source: Option<String>,

    #[arg(long, alias = "local-ingest-dir")]
    local_ingest_dir: Option<String>,

    /// Shorthand of --block-source=s3://hl-mainnet-evm-blocks
    #[arg(long, default_value_t = false)]
    s3: bool,

    /// Shorthand of --block-source-from-node=~/hl/data/evm_blocks_and_receipts
    #[arg(long)]
    local: bool,

    /// Interval for polling new blocks in S3 in milliseconds.
    #[arg(id = "s3.polling-interval", long = "s3.polling-interval", default_value = "25")]
    s3_polling_interval: u64,

    /// Maximum number of concurrent S3 requests when fetching a range of blocks.
    /// Lower it on slow or congested links, where many parallel downloads stall.
    /// Must be at least 1.
    #[arg(id = "s3.concurrency", long = "s3.concurrency", default_value = "1000")]
    s3_concurrency: std::num::NonZeroUsize,

    /// Interval for polling new blocks from RPC source in milliseconds.
    #[arg(id = "rpc.polling-interval", long = "rpc.polling-interval", default_value = "100")]
    rpc_polling_interval: u64,

    /// Maximum allowed delay for the hl-node block source in milliseconds.
    /// If this threshold is exceeded, the client falls back to other sources.
    #[arg(
        id = "local.fallback-threshold",
        long = "local.fallback-threshold",
        default_value = "5000"
    )]
    local_fallback_threshold: u64,

    /// File of blocks to serve in place of the block source, for heights missing from it.
    /// Same format as the gap files built into nanoreth: a JSON array of blocks, optionally
    /// lz4-compressed. The blocks must be one consecutive range linked by parent hash.
    /// Repeat the flag to load several files.
    #[arg(long = "gap-blocks", value_name = "FILE")]
    gap_blocks: Vec<PathBuf>,
}

impl BlockSourceArgs {
    pub async fn parse(&self) -> eyre::Result<Option<BlockSourceConfig>> {
        let Some(config) = self.create_base_config().await? else {
            eyre::ensure!(self.gap_blocks.is_empty(), "--gap-blocks requires a block source");
            return Ok(None);
        };
        let config = self.apply_node_source_config(config);
        Ok(Some(config.with_gap_blocks(load_gap_files(&self.gap_blocks)?)))
    }

    async fn create_base_config(&self) -> eyre::Result<Option<BlockSourceConfig>> {
        if self.s3 {
            return Ok(Some(
                BlockSourceConfig::s3_default(
                    Duration::from_millis(self.s3_polling_interval),
                    self.s3_concurrency.get(),
                )
                .await,
            ));
        }

        if self.local {
            return Ok(Some(BlockSourceConfig::local_default()));
        }

        let Some(value) = self.block_source.as_ref() else {
            // No block source specified - node will sync from P2P peers only
            return Ok(None);
        };

        if let Some(bucket) = value.strip_prefix("s3://") {
            Ok(Some(
                BlockSourceConfig::s3(
                    bucket.to_string(),
                    Duration::from_millis(self.s3_polling_interval),
                    self.s3_concurrency.get(),
                )
                .await,
            ))
        } else if let Some(url) = value.strip_prefix("rpc://") {
            let url = if url.starts_with("http://") || url.starts_with("https://") {
                url.to_string()
            } else {
                format!("http://{url}")
            };
            Ok(Some(BlockSourceConfig::rpc(url, Duration::from_millis(self.rpc_polling_interval))))
        } else {
            Ok(Some(BlockSourceConfig::local(value.into())))
        }
    }

    fn apply_node_source_config(&self, config: BlockSourceConfig) -> BlockSourceConfig {
        let Some(local_ingest_dir) = self.local_ingest_dir.as_ref() else {
            return config;
        };

        config.with_block_source_from_node(HlNodeBlockSourceArgs {
            root: local_ingest_dir.into(),
            fallback_threshold: Duration::from_millis(self.local_fallback_threshold),
        })
    }
}

#[derive(Debug, Parser)]
pub struct PseudoPeerCommand {
    #[command(flatten)]
    pub logs: LogArgs,

    #[command(flatten)]
    pub source: BlockSourceArgs,

    /// Destination peer to connect to.
    /// Example: enode://412...1a@0.0.0.0:30304
    #[arg(long)]
    pub destination_peer: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: BlockSourceArgs,
    }

    #[test]
    fn s3_concurrency_must_be_positive() {
        // Zero used to be accepted and hung range fetches through the hl-node source forever.
        assert!(Cli::try_parse_from(["test", "--s3.concurrency", "0"]).is_err());
        let cli = Cli::try_parse_from(["test", "--s3.concurrency", "8"]).unwrap();
        assert_eq!(cli.args.s3_concurrency.get(), 8);
        let cli = Cli::try_parse_from(["test"]).unwrap();
        assert_eq!(cli.args.s3_concurrency.get(), 1000);
    }

    /// `--gap-blocks` files are loaded and checked at startup, and need a block source to serve.
    #[tokio::test]
    async fn gap_blocks_flag() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.json");
        let missing = missing.to_str().unwrap();
        let blocks = dir.path().join("blocks");
        let blocks = blocks.to_str().unwrap();

        let cli = Cli::try_parse_from(["test", "--gap-blocks", missing]).unwrap();
        let err = cli.args.parse().await.unwrap_err();
        assert!(err.to_string().contains("requires a block source"), "{err}");

        let cli =
            Cli::try_parse_from(["test", "--ingest-dir", blocks, "--gap-blocks", missing]).unwrap();
        let err = format!("{:#}", cli.args.parse().await.unwrap_err());
        assert!(err.contains("missing.json"), "{err}");

        let cli = Cli::try_parse_from(["test", "--ingest-dir", blocks]).unwrap();
        assert!(cli.args.parse().await.unwrap().unwrap().gap_blocks.is_empty());
    }
}
