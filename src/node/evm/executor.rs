//! HyperEVM block executor.

use super::{config::HlBlockExecutionCtx, patch::{WithoutAccounts, mainnet_patched_accounts}, precompiles::HlPrecompiles};
use crate::{
    evm::types::HlEvmTypes,
    node::{
        evm::precompiles::ReadPrecompiles,
        primitives::{HlTxType, TransactionSigned},
        types::system_tx_receipts_hash,
    },
};
use alloy_consensus::{Transaction, TransactionEnvelope as _};
use alloy_eip7928::{BlockAccessIndex, BlockAccessList};
use alloy_eips::{Encodable2718, Typed2718, eip7685::Requests};
use alloy_primitives::{Address, Log, address, hex};
use evm2::{
    TxResultWithState,
    block::{
        BlockState, BlockTransactionResult,
        ethereum::execution::{
            commit_detached_transaction, commit_pending_state, execute_transaction_without_commit,
            map_transaction_error,
        },
    },
    bytecode::Bytecode,
    evm::{Bal, PendingState},
    interpreter::Host,
};
use reth_evm::{
    BlockExecutionError, BlockExecutionOutput, BlockExecutor, BlockValidationError, Evm as _,
    ExecutorTx, GasOutput, ReceiptBuilder, ReceiptBuilderCtx, RecoveredTx, StateUpdate,
};
use reth_provider::BlockExecutionResult;
use std::sync::Arc;
use tracing::warn;

/// Whether `tx` is a HyperCore system transaction: one with a zero gas price.
pub fn is_system_transaction(tx: &TransactionSigned) -> bool {
    tx.gas_price() == Some(0)
}

/// Per-transaction execution result produced by [`HlBlockExecutor`].
///
/// Carries the HL-specific bits that `commit_transaction` needs, since it does not receive the
/// transaction itself.
#[derive(Debug)]
pub struct HlTransactionResultWithState {
    /// Result of the transaction execution, with its detached state changes.
    pub result: TxResultWithState<HlEvmTypes>,
    /// Type of the transaction.
    pub tx_type: HlTxType,
    /// Whether this was a HyperCore system transaction.
    pub is_system: bool,
}

impl BlockTransactionResult<HlEvmTypes> for HlTransactionResultWithState {
    fn result(&self) -> &TxResultWithState<HlEvmTypes> {
        &self.result
    }

    fn into_result(self) -> TxResultWithState<HlEvmTypes> {
        self.result
    }
}

type StateUpdateHook = Option<Box<dyn FnMut(StateUpdate) + Send>>;

fn emit_state(hook: &mut StateUpdateHook, state: StateUpdate) {
    if let Some(hook) = hook.as_mut() {
        hook(state);
    }
}

/// Executes HyperEVM blocks.
///
/// Unlike Ethereum, HyperEVM blocks run no system calls, pay no block reward and process no
/// withdrawals or requests.
#[expect(missing_debug_implementations)]
pub struct HlBlockExecutor<'a, R: ReceiptBuilder> {
    evm: evm2::Evm<'a, HlEvmTypes>,
    ctx: HlBlockExecutionCtx<'a>,
    receipt_builder: R,
    block_state: BlockState,
    state_update_hook: StateUpdateHook,
    /// Gas used by the block's non-system transactions.
    gas_used: u64,
    receipts: Vec<R::Receipt>,
    /// Receipt fields `(tx_type, success, cumulative_gas_used, logs)` of each executed system tx,
    /// with the cumulative gas of the system txs only, recorded only when there is a commitment to
    /// check them against.
    system_tx_receipts: Vec<(u8, bool, u64, Vec<Log>)>,
}

impl<'a, R> HlBlockExecutor<'a, R>
where
    R: ReceiptBuilder<Transaction = TransactionSigned>,
{
    /// Creates an executor for the block described by `ctx`.
    pub fn new(mut evm: evm2::Evm<'a, HlEvmTypes>, ctx: HlBlockExecutionCtx<'a>, receipt_builder: R) -> Self {
        let block_number = evm.block_env().number.saturating_to();
        let read = ReadPrecompiles::new(&ctx.extras, ctx.read_precompile_forwarder(), block_number);
        HlPrecompiles::of_mut(&mut evm)
            .expect("HyperEVM EVMs run HL precompiles")
            .set_read_precompiles(read);
        let receipts = Vec::with_capacity(ctx.ctx.tx_count_hint.unwrap_or_default());
        Self {
            evm,
            ctx,
            receipt_builder,
            block_state: BlockState::new(),
            state_update_hook: None,
            gas_used: 0,
            receipts,
            system_tx_receipts: Vec::new(),
        }
    }

    /// Returns the block execution context.
    pub const fn context(&self) -> &HlBlockExecutionCtx<'a> {
        &self.ctx
    }

    fn commit_pending_state(&mut self, state: &PendingState) {
        let stream_state = self.state_update_hook.is_some();
        commit_pending_state(
            &mut self.evm,
            &mut self.block_state,
            stream_state,
            &mut |state| emit_state(&mut self.state_update_hook, state),
            state,
        );
    }

    fn deploy_corewriter_contract(&mut self) -> Result<(), BlockExecutionError> {
        const COREWRITER_ENABLED_BLOCK_NUMBER: u64 = 7578300;
        const COREWRITER_CONTRACT_ADDRESS: Address =
            address!("0x3333333333333333333333333333333333333333");
        const COREWRITER_CODE: &[u8] = &hex!(
            "608060405234801561000f575f5ffd5b5060043610610029575f3560e01c806317938e131461002d575b5f5ffd5b61004760048036038101906100429190610123565b610049565b005b5f5f90505b61019081101561006557808060010191505061004e565b503373ffffffffffffffffffffffffffffffffffffffff167f8c7f585fb295f7eb1e6aeb8fba61b23a4fe60beda405f0045073b185c74412e383836040516100ae9291906101c8565b60405180910390a25050565b5f5ffd5b5f5ffd5b5f5ffd5b5f5ffd5b5f5ffd5b5f5f83601f8401126100e3576100e26100c2565b5b8235905067ffffffffffffffff811115610100576100ff6100c6565b5b60208301915083600182028301111561011c5761011b6100ca565b5b9250929050565b5f5f60208385031215610139576101386100ba565b5b5f83013567ffffffffffffffff811115610156576101556100be565b5b610162858286016100ce565b92509250509250929050565b5f82825260208201905092915050565b828183375f83830152505050565b5f601f19601f8301169050919050565b5f6101a7838561016e565b93506101b483858461017e565b6101bd8361018c565b840190509392505050565b5f6020820190508181035f8301526101e181848661019c565b9050939250505056fea2646970667358221220f01517e1fbaff8af4bd72cb063cccecbacbb00b07354eea7dd52265d355474fb64736f6c634300081c0033"
        );

        if self.evm.block_env().number != alloy_primitives::U256::from(COREWRITER_ENABLED_BLOCK_NUMBER)
        {
            return Ok(());
        }

        let original = self.evm.account_info(&COREWRITER_CONTRACT_ADDRESS)?;
        let code = Bytecode::new_raw(COREWRITER_CODE.into());
        let mut info = original.clone().unwrap_or_default();
        info.code_hash = code.hash_slow();
        info.code = Some(code);

        let mut state = PendingState::default();
        state.insert_account(COREWRITER_CONTRACT_ADDRESS, original, Some(info));
        self.commit_pending_state(&state);
        Ok(())
    }
}

impl<'a, R> BlockExecutor for HlBlockExecutor<'a, R>
where
    R: ReceiptBuilder<Transaction = TransactionSigned>,
{
    type Transaction = TransactionSigned;
    type Receipt = R::Receipt;
    type Evm = evm2::Evm<'a, HlEvmTypes>;
    type TransactionResultWithState = HlTransactionResultWithState;
    type BlockAccessList = Bal;

    fn evm(&self) -> &Self::Evm {
        &self.evm
    }

    fn evm_mut(&mut self) -> &mut Self::Evm {
        &mut self.evm
    }

    fn set_state_hook(&mut self, hook: impl FnMut(StateUpdate) + Send + 'static) -> bool {
        self.state_update_hook = Some(Box::new(hook));
        true
    }

    fn convert_block_access_list(
        block_access_list: &BlockAccessList,
    ) -> Result<Self::BlockAccessList, BlockExecutionError> {
        Bal::try_from(block_access_list.as_slice()).map_err(BlockExecutionError::other)
    }

    fn set_block_access_list(&mut self, block_access_list: Arc<Self::BlockAccessList>) {
        self.evm.state_mut().set_bal(block_access_list);
    }

    fn set_block_access_index(&mut self, index: BlockAccessIndex) {
        self.evm.state_mut().set_bal_index(index);
    }

    fn enable_block_access_list_builder(&mut self) {
        self.evm.state_mut().enable_bal_builder();
        self.evm.state_mut().reset_bal_index();
    }

    fn take_block_access_list(&mut self) -> Option<BlockAccessList> {
        self.evm.state_mut().take_bal_builder().map(Into::into)
    }

    fn apply_pre_execution_changes(&mut self) -> Result<(), BlockExecutionError> {
        self.deploy_corewriter_contract()
    }

    fn into_state(self) -> reth_evm::BundleState {
        self.block_state.into_bundle()
    }

    fn validate_transaction_gas_limit(
        &mut self,
        transaction_gas_limit: u64,
    ) -> Result<(), BlockExecutionError> {
        // The sum of the transaction's gas limit and the gas used in this block before it must be
        // no greater than the block's gas limit.
        let block_gas_limit: u64 = self.evm.block_env().gas_limit.saturating_to();
        let block_available_gas = block_gas_limit.saturating_sub(self.gas_used);
        if transaction_gas_limit > block_available_gas {
            return Err(BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                transaction_gas_limit,
                block_available_gas,
            }
            .into());
        }
        Ok(())
    }

    fn execute_transaction_without_commit(
        &mut self,
        transaction: impl ExecutorTx<Self>,
    ) -> Result<Self::TransactionResultWithState, BlockExecutionError> {
        let (transaction, tx) = transaction.into_parts();
        let tx = tx.tx();
        self.validate_transaction_gas_limit(tx.gas_limit())?;

        let is_system = is_system_transaction(tx);
        let tx_type = tx.tx_type();
        let result = execute_transaction_without_commit(&mut self.evm, &transaction)
            .map_err(|err| map_transaction_error(err, tx.trie_hash()))?;
        Ok(HlTransactionResultWithState { result, tx_type, is_system })
    }

    fn commit_transaction(
        &mut self,
        output: Self::TransactionResultWithState,
    ) -> Result<GasOutput, BlockExecutionError> {
        let HlTransactionResultWithState { result, tx_type, is_system } = output;

        let stream_state = self.state_update_hook.is_some();
        let patched = mainnet_patched_accounts(
            self.evm.block_env().number.saturating_to(),
            self.receipts.len() as u64,
            is_system,
        );
        let outcome = if patched.is_empty() {
            commit_detached_transaction(
                &mut self.evm,
                &mut self.block_state,
                stream_state,
                &mut |state| emit_state(&mut self.state_update_hook, state),
                result,
            )
        } else {
            // Commit everything but the patched accounts, to the block state and to the EVM's own
            // state alike, so later transactions do not see the dropped changes either.
            let TxResultWithState { result, pending_state, .. } = result;
            let changes = WithoutAccounts { state: &pending_state, skipped: &patched };
            let mut update = StateUpdate::default();
            for account in changes.account_changes() {
                self.block_state.commit_account_changes(account, stream_state.then_some(&mut update));
            }
            if stream_state && !update.accounts.is_empty() {
                emit_state(&mut self.state_update_hook, update);
            }
            self.evm.state_mut().commit_source(&changes);
            result
        };

        let gas_used = outcome.tx_gas_used();
        // System transactions do not count towards the block's gas.
        if !is_system {
            self.gas_used += gas_used;
        }

        // The commitment covers the system txs the block source put at the start of the block.
        if self.ctx.extras.system_tx_receipts_hash.is_some()
            && self.receipts.len() < self.ctx.system_tx_count
        {
            let cumulative_gas_used =
                self.system_tx_receipts.last().map_or(0, |(_, _, gas, _)| *gas) + gas_used;
            self.system_tx_receipts.push((
                tx_type.ty(),
                outcome.is_success(),
                cumulative_gas_used,
                outcome.logs.clone(),
            ));
        }

        self.receipts.push(self.receipt_builder.build_receipt::<HlEvmTypes>(ReceiptBuilderCtx {
            tx_type,
            result: outcome,
            cumulative_gas_used: self.gas_used,
        }));

        Ok(GasOutput::new(gas_used, 0))
    }

    fn receipts(&self) -> &[Self::Receipt] {
        &self.receipts
    }

    fn finish_with_block_access_list(
        mut self,
    ) -> Result<(BlockExecutionOutput<Self::Receipt>, Option<BlockAccessList>), BlockExecutionError>
    {
        // System tx receipts are not committed to by the header, so check them against the block
        // source's commitment when it supplied one.
        if let Some(expected) = self.ctx.extras.system_tx_receipts_hash {
            let got = system_tx_receipts_hash(
                self.system_tx_receipts.iter().map(|(t, s, g, l)| (*t, *s, *g, l.as_slice())),
            );
            if got != expected {
                warn!(
                    receipts = ?self.system_tx_receipts,
                    %expected,
                    %got,
                    "system tx receipts mismatch"
                );
                return Err(BlockValidationError::msg(format!(
                    "system tx receipts hash mismatch: got {got}, expected {expected}"
                ))
                .into());
            }
        }
        let block_access_list = self.take_block_access_list();
        let output = BlockExecutionOutput::new(
            BlockExecutionResult {
                receipts: self.receipts,
                requests: Requests::default(),
                gas_used: self.gas_used,
                blob_gas_used: 0,
            },
            self.block_state.into_bundle(),
        );
        Ok((output, block_access_list))
    }
}
