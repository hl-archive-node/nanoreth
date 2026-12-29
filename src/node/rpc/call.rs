use super::{HlEthApi, HlExtrasProvider, HlRpcNodeCore, rpc_gas_ceiling};
use crate::{
    HlBlock,
    chainspec::MAINNET_CHAIN_ID,
    evm::types::{HlEvmTypes, NON_PLACEHOLDER_BLOCK_HASH_HEIGHT},
    node::evm::{config::HlEvmConfig, mrb, read_precompile_forwarder::read_precompile_forwarder},
};
use alloy_eips::eip1559::calc_effective_gas_price;
use alloy_network::TransactionBuilder;
use alloy_primitives::U256;
use alloy_rpc_types_eth::{TransactionRequest, state::EvmOverrides};
use evm2::{
    EvmFeatures,
    evm::{CacheDB, DynDatabase},
};
use reth::rpc::server_types::eth::EthApiError;
use reth_evm::{EvmEnv, EvmEnvFor, TransactionEnvMut, TxEnvFor};
use reth_evm_ethereum::EthEvmEnv;
use reth_primitives_traits::NodePrimitives;
use reth_rpc_convert::RpcTxReq;
use reth_rpc_eth_api::{RpcConvert, RpcNodeCore, helpers::Call};
use reth_rpc_eth_types::cache::db::{apply_block_overrides, apply_state_overrides};
use tracing::{debug, trace};

impl<N> HlRpcNodeCore for N where
    N: RpcNodeCore<Primitives: NodePrimitives<Block = HlBlock>, Provider: HlExtrasProvider>
{
}

/// Re-derives the HL parts of an environment whose block number block overrides changed.
///
/// Precompile prices and the `BLOCKHASH` placeholder follow the block number, so an overridden
/// number selects its own.
pub(crate) fn hl_after_block_overrides(evm_env: &mut EthEvmEnv<HlEvmTypes>) {
    let chain_id = evm_env.version.chain_id;
    let number: u64 = evm_env.block.number.saturating_to();
    evm_env.spec = mrb::spec_at(chain_id, number);
    evm_env.block.ext.placeholder_blockhash =
        chain_id == MAINNET_CHAIN_ID && number < NON_PLACEHOLDER_BLOCK_HASH_HEIGHT;
}

/// Records the block a call reads its state from, so that with read precompile forwarding on
/// the RPC EVM factory installs that block's read precompile data even when block overrides
/// moved the environment to another number.
pub(crate) fn pin_rpc_state_block(evm_env: &mut EthEvmEnv<HlEvmTypes>, state_block_number: u64) {
    if read_precompile_forwarder().is_some() {
        evm_env.block.ext.rpc_state_block_number = Some(state_block_number);
    }
}

/// Price a call request pays per gas, as upstream reth computes it.
pub(crate) fn request_gas_price(request: &TransactionRequest, block_base_fee: u64) -> u128 {
    if let Some(gas_price) = request.gas_price {
        return gas_price;
    }

    match (request.max_fee_per_gas, request.max_priority_fee_per_gas) {
        (None, None) => 0,
        (max_fee, priority_fee) => calc_effective_gas_price(
            max_fee.unwrap_or(u128::MAX),
            priority_fee.unwrap_or_default(),
            Some(block_base_fee),
        ),
    }
}

impl<N, Rpc> Call for HlEthApi<N, Rpc>
where
    N: HlRpcNodeCore<Evm = HlEvmConfig>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = EthApiError, Evm = HlEvmConfig>,
{
    /// Mirrors upstream reth's `prepare_call_env`, plus HL additions: a call without a gas limit
    /// may use up to a big block's gas, an overridden block number selects its precompile spec,
    /// and the env records the state block so read precompiles can be forwarded for it.
    ///
    /// Keep this in step with upstream: it is where the RPC gas cap and the EVM memory limit are
    /// applied, and an override that drops either lets a single call run unbounded.
    fn prepare_call_env<DB>(
        &self,
        mut evm_env: EvmEnvFor<Self::Evm>,
        mut request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        db: &mut CacheDB<DB>,
        overrides: EvmOverrides,
    ) -> Result<(EvmEnvFor<Self::Evm>, TxEnvFor<Self::Evm>), Self::Error>
    where
        DB: DynDatabase,
    {
        let rpc_state_block_number: u64 = evm_env.block.number.saturating_to();
        let block_gas_limit_override = overrides.block.as_ref().and_then(|block| block.gas_limit);
        let requested_gas = request.as_ref().gas_limit();

        let version = evm_env.version_mut();
        version.features.remove(EvmFeatures::BLOCK_GAS_LIMIT_CHECK);
        version.features.remove(EvmFeatures::EIP3607);
        version.features.remove(EvmFeatures::BASE_FEE_CHECK);
        if !version.feature(EvmFeatures::EIP8037) {
            version.tx_gas_limit_cap = u64::MAX;
        }
        version.features.remove(EvmFeatures::FEE_CHARGE);
        version.features.remove(EvmFeatures::BALANCE_CHECK | EvmFeatures::BALANCE_TOP_UP);
        version.memory_limit = self.evm_memory_limit();

        request.as_mut().take_nonce();

        pin_rpc_state_block(&mut evm_env, rpc_state_block_number);
        if let Some(block_overrides) = overrides.block {
            apply_block_overrides(*block_overrides, db, &mut evm_env);
            hl_after_block_overrides(&mut evm_env);
        }
        if let Some(state_overrides) = overrides.state {
            apply_state_overrides(state_overrides, db)
                .map_err(EthApiError::from_state_overrides_err)?;
        }

        let gas_price = request_gas_price(request.as_ref(), evm_env.block_base_fee());
        let mut tx_env = self.create_txn_env(&evm_env, request, &mut *db)?;

        if let Some(requested_gas) = requested_gas {
            let global_gas_cap = self.call_gas_limit();
            if global_gas_cap != 0 && global_gas_cap < requested_gas {
                debug!(target: "rpc::eth::call", requested_gas, global_gas_cap, "Capping gas limit to global gas cap");
                tx_env.inner_mut().set_gas_limit(global_gas_cap);
            }
        } else {
            tx_env
                .inner_mut()
                .set_gas_limit(self.call_gas_limit().min(evm_env.version().tx_gas_caps().0));
        }

        if gas_price == 0 {
            evm_env.block.basefee = U256::ZERO;
        }

        if requested_gas.is_none() && gas_price > 0 {
            trace!(target: "rpc::eth::call", ?tx_env, "Applying gas limit cap with caller allowance");
            let mut cap = self.caller_gas_allowance(&mut *db, &evm_env, &tx_env)?;
            // The allowance must not raise the already applied RPC gas cap.
            if self.call_gas_limit() != 0 {
                cap = cap.min(alloy_consensus::Transaction::gas_limit(tx_env.inner()));
            }
            // An explicit block gas limit override stays the ceiling.
            let ceiling = block_gas_limit_override.unwrap_or_else(|| {
                rpc_gas_ceiling(evm_env.block.gas_limit.saturating_to(), self.call_gas_limit())
            });
            tx_env.inner_mut().set_gas_limit(cap.min(ceiling));
        }

        Ok((evm_env, tx_env))
    }
}
