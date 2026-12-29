use super::{
    HlEthApi, HlRpcNodeCore,
    call::{hl_after_block_overrides, pin_rpc_state_block, request_gas_price},
    rpc_gas_ceiling,
};
use crate::node::evm::config::HlEvmConfig;
use alloy_network::TransactionBuilder;
use alloy_primitives::{TxKind, U256};
use alloy_rpc_types_eth::state::EvmOverrides;
use evm2::{
    EvmFeatures, TxResult,
    evm::{CacheDB, Db, DynDatabase},
    interpreter::InstrStop,
};
use reth_chainspec::MIN_TRANSACTION_GAS;
use reth_evm::{
    ConfigureEvm, Evm, EvmEnv, EvmEnvFor, EvmTypesFor, TransactionEnvMut,
    database::StateProviderDatabase,
};
use reth_rpc_convert::{RpcConvert, RpcTxReq};
use reth_rpc_eth_api::{
    FromEthApiError, IntoEthApiError, RpcNodeCore,
    helpers::{
        Call,
        estimate::{EstimateCall, update_estimated_gas_range},
    },
};
use reth_rpc_eth_types::{
    EthApiError, RpcInvalidTransactionError,
    cache::db::{apply_block_overrides, apply_state_overrides},
    error::{
        FromEvmError,
        api::{FromEvmHalt, FromRevert},
    },
};
use reth_rpc_server_types::constants::gas_oracle::{CALL_STIPEND_GAS, ESTIMATE_GAS_ERROR_RATIO};
use reth_storage_api::EvmStateProvider;
use reth_tasks::cancel::is_cancelled;
use tracing::trace;

impl<N, Rpc> EstimateCall for HlEthApi<N, Rpc>
where
    N: HlRpcNodeCore<Evm = HlEvmConfig>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = EthApiError, Evm = HlEvmConfig>,
{
    /// Upstream reth's `estimate_gas_with`, plus HL additions: the search may go up to a big
    /// block's gas, and an overridden block number selects its precompile spec.
    fn estimate_gas_with<S>(
        &self,
        mut evm_env: EvmEnvFor<Self::Evm>,
        mut request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        state: S,
        overrides: EvmOverrides,
    ) -> Result<U256, Self::Error>
    where
        S: EvmStateProvider,
    {
        let version = evm_env.version_mut();
        version.features.remove(EvmFeatures::EIP3607);
        version.features.remove(EvmFeatures::BASE_FEE_CHECK);
        version.features.remove(
            EvmFeatures::FEE_CHARGE | EvmFeatures::BALANCE_CHECK | EvmFeatures::BALANCE_TOP_UP,
        );
        // The gas ceiling can be above the gas limit of a small block.
        version.features.remove(EvmFeatures::BLOCK_GAS_LIMIT_CHECK);
        version.memory_limit = self.evm_memory_limit();

        request.as_mut().take_nonce();

        let tx_request_gas_limit = request.as_ref().gas_limit();
        let tx_request_gas_price = request.as_ref().gas_price();
        let block_gas_limit_override = overrides.block.as_ref().and_then(|block| block.gas_limit);

        let mut db = CacheDB::new(Db::new(StateProviderDatabase::new(state)));

        let state_block_number: u64 = evm_env.block.number.saturating_to();
        pin_rpc_state_block(&mut evm_env, state_block_number);
        if let Some(block_overrides) = overrides.block {
            apply_block_overrides(*block_overrides, &mut db, &mut evm_env);
            hl_after_block_overrides(&mut evm_env);
        }

        if let Some(state_override) = overrides.state {
            apply_state_overrides(state_override, &mut db).map_err(Self::Error::from_eth_err)?;
        }

        // An explicit block gas limit override stays the ceiling.
        let block_gas_ceiling = block_gas_limit_override.unwrap_or_else(|| {
            rpc_gas_ceiling(evm_env.block.gas_limit.saturating_to(), self.call_gas_limit())
        });
        let mut max_gas_limit = evm_env.version().tx_gas_caps().0.min(block_gas_ceiling);

        // Bound the search by the RPC gas cap as well, as upstream does. Zero means unlimited.
        let gas_cap = self.call_gas_limit();
        if gas_cap != 0 {
            max_gas_limit = max_gas_limit.min(gas_cap);
        }

        let mut highest_gas_limit =
            tx_request_gas_limit.unwrap_or(max_gas_limit).min(max_gas_limit);

        let is_basic_transfer = if request.as_ref().input().is_none_or(|input| input.is_empty())
            && let Some(TxKind::Call(to)) = request.as_ref().kind()
        {
            match db.get_account(&to) {
                Ok(Some(account)) => account.is_empty_code_hash(),
                Ok(None) => true,
                Err(_) => false,
            }
        } else {
            false
        };

        let request_gas_price = request_gas_price(request.as_ref(), evm_env.block_base_fee());
        let mut tx_env = self.create_txn_env(&evm_env, request, &mut db)?;

        if request_gas_price > 0 {
            let allowance = self.caller_gas_allowance(&mut db, &evm_env, &tx_env)?;
            highest_gas_limit = highest_gas_limit.min(allowance);
        }

        trace!(target: "rpc::eth::estimate", ?tx_env, gas_limit = highest_gas_limit, is_basic_transfer, "Starting gas estimation");

        // The RPC EVM factory installs the call's read precompiles.
        let mut evm = self.evm_config().evm_with_env(&mut db, evm_env);
        let mut execute = move |gas_limit| {
            tx_env.inner_mut().set_gas_limit(gas_limit);
            evm.transact_result(&tx_env)
                .map_err(<EthApiError as FromEvmError<HlEvmConfig>>::from_evm_err)
        };

        if is_basic_transfer
            && let Ok(res) = execute(MIN_TRANSACTION_GAS.min(max_gas_limit))
            && res.status
        {
            return Ok(U256::from(res.tx_gas_used()));
        }

        let mut res = match execute(highest_gas_limit) {
            Err(err)
                if err.is_gas_too_high()
                    && (tx_request_gas_limit.is_some() || tx_request_gas_price.is_some()) =>
            {
                let retry = execute(max_gas_limit)?;
                return map_out_of_gas_result::<_, EvmTypesFor<Self::Evm>>(retry, highest_gas_limit);
            }
            Err(err) if err.is_gas_too_low() => {
                return Err(RpcInvalidTransactionError::GasRequiredExceedsAllowance {
                    gas_limit: highest_gas_limit,
                }
                .into_eth_err());
            }
            ethres => ethres?,
        };

        let gas_refund = if res.status {
            res.final_refunded()
        } else if res.stop == InstrStop::Revert {
            return if tx_request_gas_limit.is_some() || tx_request_gas_price.is_some() {
                let retry = execute(max_gas_limit)?;
                map_out_of_gas_result::<_, EvmTypesFor<Self::Evm>>(retry, highest_gas_limit)
            } else {
                Err(Self::Error::from_revert(res.output))
            };
        } else {
            return Err(Self::Error::from_evm_halt(res.stop, highest_gas_limit));
        };

        let mut gas_used = res.tx_gas_used();
        let mut lowest_gas_limit = gas_used.saturating_sub(1);

        let optimistic_gas_limit = (gas_used + gas_refund + CALL_STIPEND_GAS) * 64 / 63;
        if optimistic_gas_limit < highest_gas_limit {
            res = execute(optimistic_gas_limit)?;

            gas_used = res.tx_gas_used();
            update_estimated_gas_range::<EvmTypesFor<Self::Evm>>(
                res,
                optimistic_gas_limit,
                &mut highest_gas_limit,
                &mut lowest_gas_limit,
            )?;
        };

        let mut mid_gas_limit = std::cmp::min(
            gas_used * 3,
            ((highest_gas_limit as u128 + lowest_gas_limit as u128) / 2) as u64,
        );

        trace!(target: "rpc::eth::estimate", ?highest_gas_limit, ?lowest_gas_limit, ?mid_gas_limit, "Starting binary search for gas");

        while lowest_gas_limit + 1 < highest_gas_limit {
            let ratio = (highest_gas_limit - lowest_gas_limit) as f64 / (highest_gas_limit as f64);
            if ratio < ESTIMATE_GAS_ERROR_RATIO {
                break;
            };

            if is_cancelled() {
                return Err(EthApiError::InternalEthError);
            }
            match execute(mid_gas_limit) {
                Err(err) if err.is_gas_too_high() => {
                    highest_gas_limit = mid_gas_limit;
                }
                Err(err) if err.is_gas_too_low() => {
                    lowest_gas_limit = mid_gas_limit;
                }
                ethres => {
                    update_estimated_gas_range::<EvmTypesFor<Self::Evm>>(
                        ethres?,
                        mid_gas_limit,
                        &mut highest_gas_limit,
                        &mut lowest_gas_limit,
                    )?;
                }
            }

            mid_gas_limit = ((highest_gas_limit as u128 + lowest_gas_limit as u128) / 2) as u64;
        }

        Ok(U256::from(highest_gas_limit))
    }
}

fn map_out_of_gas_result<Error, EvmTypes>(
    result: TxResult<EvmTypes>,
    requested_gas_limit: u64,
) -> Result<U256, Error>
where
    Error: FromEvmHalt<InstrStop> + FromRevert + FromEthApiError,
    EvmTypes: evm2::EvmTypes,
{
    if result.status {
        Err(RpcInvalidTransactionError::BasicOutOfGas(requested_gas_limit).into_eth_err())
    } else if result.stop == InstrStop::Revert {
        Err(Error::from_revert(result.output))
    } else {
        Err(Error::from_evm_halt(result.stop, requested_gas_limit))
    }
}
