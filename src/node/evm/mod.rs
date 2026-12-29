use crate::{evm::types::HlEvmTypes, node::HlNode};
use config::HlEvmConfig;
use reth::{
    api::FullNodeTypes,
    builder::{BuilderContext, components::ExecutorBuilder},
};
use std::sync::Arc;

pub mod config;
mod executor;
pub mod factory;
pub mod mrb;
mod patch;
pub mod precompiles;
pub mod read_precompile_forwarder;
pub mod receipt_builder;

pub use executor::{HlBlockExecutor, HlTransactionResultWithState, is_system_transaction};

/// A read precompile forwarder scoped to the chain head it answers for.
pub type ScopedReadPrecompileForwarder =
    (Arc<read_precompile_forwarder::ReadPrecompileForwarder>, alloy_primitives::B256);

/// The EVM HyperEVM blocks and RPC calls run on.
pub type HlEvm<'a> = evm2::Evm<'a, HlEvmTypes>;

/// A regular hl evm and executor builder.
#[derive(Debug, Default, Clone, Copy)]
#[non_exhaustive]
pub struct HlExecutorBuilder;

impl<Node> ExecutorBuilder<Node> for HlExecutorBuilder
where
    Node: FullNodeTypes<Types = HlNode>,
{
    type EVM = HlEvmConfig;

    async fn build_evm(self, ctx: &BuilderContext<Node>) -> eyre::Result<Self::EVM> {
        Ok(HlEvmConfig::hl(ctx.chain_spec()))
    }
}
