//! Builds the evm2 EVMs HyperEVM runs on.

use super::{
    HlEvm, ScopedReadPrecompileForwarder,
    precompiles::{HlPrecompiles, ReadPrecompiles},
};
use crate::{evm::types::HlEvmTypes, node::types::HlExtras};
use core::fmt;
use evm2::evm::DynDatabase;
use reth_evm_ethereum::EthEvmEnv;
use std::sync::Arc;

/// Read precompile data an RPC EVM runs with, looked up by block number.
///
/// Block execution takes this data from the block body (`HlBlockExecutionCtx`). RPC paths have no
/// body to hand, and reth creates many of their EVMs itself — tracers, access lists, `debug_*` —
/// so the factory installs the data at creation instead.
pub trait RpcPrecompileSource: Send + Sync + fmt::Debug {
    /// Returns the data for an EVM executing at `block_number`, or `None` if it could not be read.
    fn precompiles_at(
        &self,
        block_number: u64,
    ) -> Option<(HlExtras, Option<ScopedReadPrecompileForwarder>)>;
}

/// Factory producing [`HlEvm`]s.
#[derive(Debug, Default, Clone)]
#[non_exhaustive]
pub struct HlEvmFactory {
    /// Set only on the factory the RPC layer uses. Block execution leaves it unset: it installs
    /// precompiles from the block body, and must not pay for a lookup per block.
    rpc_precompiles: Option<Arc<dyn RpcPrecompileSource>>,
}

impl HlEvmFactory {
    /// A factory that installs read precompiles from `source` on every EVM it creates.
    pub fn with_rpc_precompiles(source: Arc<dyn RpcPrecompileSource>) -> Self {
        Self { rpc_precompiles: Some(source) }
    }

    /// Builds an EVM over `db` for `env`.
    pub fn build_evm<'a>(&self, db: impl DynDatabase + 'a, env: EthEvmEnv<HlEvmTypes>) -> HlEvm<'a> {
        let spec = env.spec;
        let config = evm2::ExecutionConfig::for_spec_and_version(spec, env.version);
        let registry = evm2::ethereum::ethereum_tx_registry::<HlEvmTypes>(spec.into());
        let mut precompiles = HlPrecompiles::new(spec);
        if let Some(read) = self.rpc_read_precompiles(&env) {
            precompiles.set_read_precompiles(read);
        }
        evm2::Evm::new_with_execution_config(config, spec, env.block, registry, db, precompiles)
    }

    /// The read precompiles an RPC EVM for `env` runs with, or `None` outside the RPC layer.
    fn rpc_read_precompiles(&self, env: &EthEvmEnv<HlEvmTypes>) -> Option<ReadPrecompiles> {
        let source = self.rpc_precompiles.as_ref()?;
        let block_number: u64 = env.block.number.saturating_to();
        // Calls read the state of the block they were made against, which block overrides may
        // have moved the environment away from.
        let state_block_number = env.block.ext.rpc_state_block_number.unwrap_or(block_number);
        Some(match source.precompiles_at(state_block_number) {
            Some((extras, forwarder)) => ReadPrecompiles::new(&extras, forwarder, block_number),
            // Running with default data would answer read precompile calls with wrong results.
            // EVM creation cannot fail, so make every read precompile fail instead: the request
            // errors only if it reads one.
            None => ReadPrecompiles::unavailable(block_number),
        })
    }
}
