use super::{
    ScopedReadPrecompileForwarder,
    executor::{HlBlockExecutor, is_system_transaction},
    factory::{HlEvmFactory, RpcPrecompileSource},
};
use crate::{
    HlBlock, HlBlockBody, HlHeader, HlPrimitives,
    chainspec::{HlChainSpec, MAINNET_CHAIN_ID},
    evm::{
        spec::HlSpecId,
        types::{HlBlockEnvExt, HlEvmTypes, NON_PLACEHOLDER_BLOCK_HASH_HEIGHT},
    },
    hardforks::HlHardforks,
    node::{
        evm::{HlEvm, receipt_builder::RethReceiptBuilder},
        primitives::{BlockBody, TransactionSigned},
        rpc::engine_api::validator::HlExecutionData,
        types::HlExtras,
    },
};
use alloy_consensus::{BlockHeader, EMPTY_OMMER_ROOT_HASH, Header, Transaction as _, TxReceipt};
use alloy_eips::{Encodable2718, eip4895::Withdrawals, eip7840::BlobParams, merge::BEACON_NONCE};
use alloy_primitives::{B256, U256};
use evm2::{EvmFeatures, env::BlockEnvExt, evm::DynDatabase};
use reth_chainspec::{EthChainSpec, EthereumHardforks};
use reth_ethereum_primitives::Receipt;
use reth_evm::{
    BlockAssembler, BlockAssemblerInput, BlockExecutionError, BlockExecutorFactory,
    ConfigureEngineEvm, ConfigureEvm, EvmEnv, EvmEnvFor, ExecutableTxIterator, ExecutionCtxFor,
    NextBlockEnvAttributes,
};
use reth_evm_ethereum::{EthBlockExecutionCtx, EthEvmEnv};
use reth_payload_primitives::NewPayloadError;
use reth_primitives_traits::{
    BlockTy, HeaderTy, SealedBlock, SealedHeader, SignerRecoverable, WithEncoded, logs_bloom,
    proofs,
};
use reth_provider::BlockExecutionResult;
use std::{borrow::Cow, convert::Infallible, sync::Arc};

#[derive(Debug, Clone)]
pub struct HlBlockAssembler {
    chain_spec: Arc<HlChainSpec>,
}

impl<F> BlockAssembler<F> for HlBlockAssembler
where
    F: for<'a> BlockExecutorFactory<
            ExecutionCtx<'a> = HlBlockExecutionCtx<'a>,
            Transaction = TransactionSigned,
            Receipt = Receipt,
        > + 'static,
{
    type Block = HlBlock;

    fn assemble_block(
        &self,
        input: BlockAssemblerInput<'_, '_, F, HlHeader>,
    ) -> Result<Self::Block, BlockExecutionError> {
        // Adapted from `EthBlockAssembler::assemble_block`.
        let chain_spec = &self.chain_spec;
        let BlockAssemblerInput {
            evm_env,
            execution_ctx: ctx,
            parent,
            transactions,
            output: BlockExecutionResult { receipts, requests, gas_used, blob_gas_used: _ },
            state_root,
            block_access_list_hash,
            ..
        } = input;
        let block = evm_env.block_env();

        let timestamp: u64 = block.timestamp.saturating_to();

        // System transactions and their receipts are not committed to by the roots.
        let transactions_for_root: Vec<_> =
            transactions.iter().filter(|t| !is_system_transaction(t)).cloned().collect();
        let receipts_for_root: Vec<_> =
            receipts.iter().filter(|r| r.cumulative_gas_used() != 0).cloned().collect();

        let transactions_root = proofs::calculate_transaction_root(&transactions_for_root);
        let receipts_root = Receipt::calculate_receipt_root_no_memo(&receipts_for_root);
        let logs_bloom = logs_bloom(receipts.iter().flat_map(|r| r.logs()));

        let withdrawals = chain_spec
            .is_shanghai_active_at_timestamp(timestamp)
            .then(|| ctx.ctx.withdrawals.map(|w| w.into_owned()).unwrap_or_default());

        let withdrawals_root = withdrawals.as_deref().map(proofs::calculate_withdrawals_root);
        let requests_hash =
            chain_spec.is_prague_active_at_timestamp(timestamp).then(|| requests.requests_hash());

        let mut excess_blob_gas = None;
        let mut blob_gas_used = None;

        // only determine cancun fields when active
        if chain_spec.is_cancun_active_at_timestamp(timestamp) {
            blob_gas_used =
                Some(transactions.iter().map(|tx| tx.blob_gas_used().unwrap_or_default()).sum());
            excess_blob_gas = if chain_spec.is_cancun_active_at_timestamp(parent.timestamp) {
                parent.maybe_next_block_excess_blob_gas(
                    chain_spec.blob_params_at_timestamp(timestamp),
                )
            } else {
                // for the first post-fork block, both parent.blob_gas_used and
                // parent.excess_blob_gas are evaluated as 0
                Some(BlobParams::cancun().next_block_excess_blob_gas_osaka(0, 0, 0))
            };
        }

        let header = Header {
            parent_hash: ctx.ctx.parent_hash,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            beneficiary: block.beneficiary,
            state_root,
            transactions_root,
            receipts_root,
            withdrawals_root,
            logs_bloom,
            timestamp,
            mix_hash: B256::from(block.prevrandao),
            nonce: BEACON_NONCE.into(),
            base_fee_per_gas: Some(block.basefee.saturating_to()),
            number: block.number.saturating_to(),
            gas_limit: block.gas_limit.saturating_to(),
            difficulty: block.difficulty,
            gas_used: *gas_used,
            extra_data: ctx.ctx.extra_data.clone(),
            parent_beacon_block_root: ctx.ctx.parent_beacon_block_root,
            blob_gas_used,
            excess_blob_gas,
            requests_hash,
            block_access_list_hash,
            slot_number: ctx.ctx.slot_number,
        };
        let system_tx_count =
            transactions.iter().filter(|t| is_system_transaction(t)).count() as u64;
        let header = HlHeader::from_ethereum_header(header, receipts, system_tx_count);

        Ok(Self::Block {
            header,
            body: HlBlockBody {
                inner: BlockBody {
                    transactions,
                    ommers: Default::default(),
                    withdrawals: withdrawals.map(Withdrawals::new),
                },
                sidecars: None,
                read_precompile_calls: ctx.extras.read_precompile_calls.clone(),
                highest_precompile_address: ctx.extras.highest_precompile_address,
                system_tx_receipts_hash: None,
            },
        })
    }
}

impl HlBlockAssembler {
    pub const fn new(chain_spec: Arc<HlChainSpec>) -> Self {
        Self { chain_spec }
    }
}

/// HyperEVM EVM configuration.
#[derive(Debug, Clone)]
pub struct HlEvmConfig {
    /// Inner [`HlBlockExecutorFactory`].
    pub executor_factory: HlBlockExecutorFactory,
    /// HyperEVM block assembler.
    pub block_assembler: HlBlockAssembler,
}

impl HlEvmConfig {
    /// Creates a new HyperEVM EVM configuration with the given chain spec.
    pub fn new(chain_spec: Arc<HlChainSpec>) -> Self {
        Self::hl(chain_spec)
    }

    /// Creates a new HyperEVM EVM configuration.
    pub fn hl(chain_spec: Arc<HlChainSpec>) -> Self {
        Self::new_with_evm_factory(chain_spec, HlEvmFactory::default())
    }

    /// Creates a new HyperEVM EVM configuration with the given chain spec and EVM factory.
    pub fn new_with_evm_factory(chain_spec: Arc<HlChainSpec>, evm_factory: HlEvmFactory) -> Self {
        Self {
            block_assembler: HlBlockAssembler::new(chain_spec.clone()),
            executor_factory: HlBlockExecutorFactory::new(
                RethReceiptBuilder::default(),
                chain_spec,
                evm_factory,
            ),
        }
    }

    /// Returns the chain spec associated with this configuration.
    pub const fn chain_spec(&self) -> &Arc<HlChainSpec> {
        self.executor_factory.spec()
    }

    /// A copy of this configuration whose EVMs come with read precompiles from `source`; for the
    /// RPC layer. See [`RpcPrecompileSource`].
    pub fn with_rpc_precompiles(&self, source: Arc<dyn RpcPrecompileSource>) -> Self {
        Self::new_with_evm_factory(
            self.chain_spec().clone(),
            HlEvmFactory::with_rpc_precompiles(source),
        )
    }

    /// Builds the EVM environment for a block at `number` with the given header fields.
    fn hl_evm_env(&self, header: &impl BlockHeader) -> EthEvmEnv<HlEvmTypes> {
        let chain_spec = self.chain_spec();
        let number = header.number();
        let spec = hl_spec_by_block_number(chain_spec.clone(), number);
        let blob_params = chain_spec.blob_params_at_timestamp(header.timestamp());

        let mut version = evm2::Version::new(spec.into());
        version.chain_id = chain_spec.chain().id();
        if let Some(blob_params) = &blob_params {
            version.max_blobs_per_tx = blob_params.max_blobs_per_tx as usize;
        }
        // System transactions pay no gas and are sent from system addresses.
        version.features.remove(EvmFeatures::BASE_FEE_CHECK);
        version.features.remove(EvmFeatures::EIP3607);

        let blob_basefee = header
            .excess_blob_gas()
            .zip(blob_params)
            .map_or(0, |(excess_blob_gas, params)| params.calc_blob_fee(excess_blob_gas));

        let block = BlockEnvExt {
            number: U256::from(number),
            beneficiary: header.beneficiary(),
            timestamp: U256::from(header.timestamp()),
            gas_limit: U256::from(header.gas_limit()),
            basefee: U256::from(header.base_fee_per_gas().unwrap_or_default()),
            // HL specs are all post-merge.
            difficulty: U256::ZERO,
            prevrandao: header
                .mix_hash()
                .map(|hash| U256::from_be_bytes(hash.0))
                .unwrap_or_default(),
            blob_basefee: U256::from(blob_basefee),
            slot_num: U256::ZERO,
            ext: HlBlockEnvExt {
                placeholder_blockhash: chain_spec.chain().id() == MAINNET_CHAIN_ID &&
                    number < NON_PLACEHOLDER_BLOCK_HASH_HEIGHT,
                rpc_state_block_number: None,
            },
            _non_exhaustive: (),
        };
        EthEvmEnv::new_with_version(spec, block, version)
    }
}

/// HyperEVM block executor factory.
#[derive(Debug, Clone, Default)]
pub struct HlBlockExecutorFactory {
    /// Receipt builder.
    receipt_builder: RethReceiptBuilder,
    /// Chain specification.
    spec: Arc<HlChainSpec>,
    /// EVM factory.
    evm_factory: HlEvmFactory,
}

impl HlBlockExecutorFactory {
    /// Creates a new [`HlBlockExecutorFactory`].
    pub const fn new(
        receipt_builder: RethReceiptBuilder,
        spec: Arc<HlChainSpec>,
        evm_factory: HlEvmFactory,
    ) -> Self {
        Self { receipt_builder, spec, evm_factory }
    }

    /// Exposes the receipt builder.
    pub const fn receipt_builder(&self) -> &RethReceiptBuilder {
        &self.receipt_builder
    }

    /// Exposes the chain specification.
    pub const fn spec(&self) -> &Arc<HlChainSpec> {
        &self.spec
    }
}

#[derive(Debug, Clone)]
pub struct HlBlockExecutionCtx<'a> {
    pub(crate) ctx: EthBlockExecutionCtx<'a>,
    pub extras: HlExtras,
    /// Resolves read precompile inputs that `extras` did not record.
    ///
    /// Only the RPC simulation path sets this, and only for blocks that were never mined.
    /// Executing a real block must leave it `None`: there the recorded calls are consensus data,
    /// and an input missing from them means the block itself is wrong.
    read_precompile_forwarder: Option<ScopedReadPrecompileForwarder>,
    /// System txs at the start of the block, the ones `extras.system_tx_receipts_hash` commits to.
    pub(super) system_tx_count: usize,
}

impl HlBlockExecutionCtx<'_> {
    pub(crate) fn enable_rpc_read_precompile_forwarding(
        &mut self,
        forwarder: Option<ScopedReadPrecompileForwarder>,
    ) {
        self.read_precompile_forwarder = forwarder;
    }

    pub(super) fn read_precompile_forwarder(&self) -> Option<ScopedReadPrecompileForwarder> {
        self.read_precompile_forwarder.clone()
    }
}

impl BlockExecutorFactory for HlBlockExecutorFactory {
    type EvmFactory = HlEvmFactory;
    type EvmTypes = HlEvmTypes;
    type Transaction = TransactionSigned;
    type Receipt = Receipt;
    type Evm<'a> = HlEvm<'a>;
    type EvmEnv = EthEvmEnv<HlEvmTypes>;
    type ExecutionCtx<'a> = HlBlockExecutionCtx<'a>;
    type Executor<'a> = HlBlockExecutor<'a, &'a RethReceiptBuilder>;

    fn create_executor<'a>(
        &'a self,
        evm: Self::Evm<'a>,
        ctx: Self::ExecutionCtx<'a>,
    ) -> Self::Executor<'a>
    where
        Self: 'a,
    {
        HlBlockExecutor::new(evm, ctx, &self.receipt_builder)
    }

    fn evm_factory(&self) -> &Self::EvmFactory {
        &self.evm_factory
    }

    fn evm_with_env<'a, DB>(&self, db: DB, evm_env: Self::EvmEnv) -> Self::Evm<'a>
    where
        DB: DynDatabase + 'a,
    {
        self.evm_factory.build_evm(db, evm_env)
    }
}

static EMPTY_OMMERS: [Header; 0] = [];

impl ConfigureEvm for HlEvmConfig
where
    Self: Send + Sync + Unpin + Clone + 'static,
{
    type Primitives = HlPrimitives;
    type Error = Infallible;
    type NextBlockEnvCtx = NextBlockEnvAttributes;
    type BlockExecutorFactory = HlBlockExecutorFactory;
    type BlockAssembler = HlBlockAssembler;

    fn block_executor_factory(&self) -> &Self::BlockExecutorFactory {
        &self.executor_factory
    }

    fn block_assembler(&self) -> &Self::BlockAssembler {
        &self.block_assembler
    }

    fn evm_env(&self, header: &HlHeader) -> Result<EvmEnvFor<Self>, Self::Error> {
        Ok(self.hl_evm_env(header))
    }

    fn next_evm_env(
        &self,
        parent: &HlHeader,
        attributes: &Self::NextBlockEnvCtx,
    ) -> Result<EvmEnvFor<Self>, Self::Error> {
        let base_fee = parent.next_block_base_fee(
            self.chain_spec().base_fee_params_at_timestamp(attributes.timestamp),
        );
        let header = Header {
            beneficiary: attributes.suggested_fee_recipient,
            timestamp: attributes.timestamp,
            number: parent.number() + 1,
            gas_limit: attributes.gas_limit,
            base_fee_per_gas: base_fee,
            mix_hash: attributes.prev_randao,
            ..Default::default()
        };
        // HyperEVM carries no blobs; the next block's blob fee is zero.
        let mut env = self.hl_evm_env(&header);
        // A locally built block holds no system transactions, so it keeps the checks that
        // `hl_evm_env` lifts for them.
        env.version.features.insert(EvmFeatures::BASE_FEE_CHECK | EvmFeatures::EIP3607);
        Ok(env)
    }

    fn context_for_block<'a>(
        &self,
        block: &'a SealedBlock<BlockTy<Self::Primitives>>,
    ) -> Result<ExecutionCtxFor<'a, Self>, Self::Error>
    where
        Self: 'a,
    {
        let block_body = block.body();
        Ok(HlBlockExecutionCtx {
            ctx: EthBlockExecutionCtx {
                parent_hash: block.header().parent_hash,
                parent_beacon_block_root: block.header().parent_beacon_block_root,
                ommers: &EMPTY_OMMERS,
                withdrawals: block.body().withdrawals.as_ref().map(|w| Cow::Borrowed(w.as_slice())),
                extra_data: block.header().extra_data.clone(),
                slot_number: block.header().slot_number(),
                tx_count_hint: Some(block.body().transactions.len()),
            },
            extras: HlExtras {
                read_precompile_calls: block_body.read_precompile_calls.clone(),
                highest_precompile_address: block_body.highest_precompile_address,
                system_tx_receipts_hash: block_body.system_tx_receipts_hash,
            },
            read_precompile_forwarder: None,
            system_tx_count: block.header().extras.system_tx_count as usize,
        })
    }

    fn context_for_next_block(
        &self,
        parent: &SealedHeader<HeaderTy<Self::Primitives>>,
        attributes: Self::NextBlockEnvCtx,
    ) -> Result<ExecutionCtxFor<'_, Self>, Self::Error> {
        Ok(HlBlockExecutionCtx {
            ctx: EthBlockExecutionCtx {
                parent_hash: parent.hash(),
                parent_beacon_block_root: attributes.parent_beacon_block_root,
                ommers: &[],
                withdrawals: attributes.withdrawals.map(|w| Cow::Owned(w.into_inner())),
                // The block assembler takes extraData from here, so keep the configured value.
                extra_data: attributes.extra_data,
                slot_number: None,
                tx_count_hint: None,
            },
            // A block that has not been mined has no recorded calls of its own. The RPC
            // simulation path overwrites this with the head's precompile address range and a
            // forwarder; see `HlEthApi::simulate_v1`.
            extras: HlExtras::default(),
            read_precompile_forwarder: None,
            system_tx_count: 0,
        })
    }
}

impl ConfigureEngineEvm<HlExecutionData> for HlEvmConfig {
    fn evm_env_for_payload(
        &self,
        payload: &HlExecutionData,
    ) -> Result<EvmEnvFor<Self>, Self::Error> {
        self.evm_env(&payload.0.header)
    }

    fn context_for_payload<'a>(
        &self,
        payload: &'a HlExecutionData,
    ) -> Result<ExecutionCtxFor<'a, Self>, Self::Error> {
        let block = &payload.0;
        Ok(HlBlockExecutionCtx {
            ctx: EthBlockExecutionCtx {
                parent_hash: block.header.parent_hash,
                parent_beacon_block_root: block.header.parent_beacon_block_root,
                ommers: &EMPTY_OMMERS,
                withdrawals: block.body.withdrawals.as_ref().map(|w| Cow::Borrowed(w.as_slice())),
                extra_data: block.header.extra_data.clone(),
                slot_number: block.header.slot_number(),
                tx_count_hint: Some(block.body.transactions.len()),
            },
            extras: HlExtras {
                read_precompile_calls: block.body.read_precompile_calls.clone(),
                highest_precompile_address: block.body.highest_precompile_address,
                system_tx_receipts_hash: block.body.system_tx_receipts_hash,
            },
            read_precompile_forwarder: None,
            system_tx_count: block.header.extras.system_tx_count as usize,
        })
    }

    fn tx_iterator_for_payload(
        &self,
        payload: &HlExecutionData,
    ) -> Result<impl ExecutableTxIterator<Self>, Self::Error> {
        let txs = payload.0.body.transactions.clone();
        let convert = |tx: TransactionSigned| {
            let recovered = tx.try_into_recovered().map_err(NewPayloadError::other)?;
            Ok::<_, NewPayloadError>(WithEncoded::new(recovered.encoded_2718().into(), recovered))
        };

        Ok((txs, convert))
    }
}

/// Map the latest active hardfork at the given block number to a [`HlSpecId`].
pub fn hl_spec_by_block_number(chain_spec: impl HlHardforks, block_number: u64) -> HlSpecId {
    if chain_spec.is_hl_v2_active_at_block(block_number) { HlSpecId::V2 } else { HlSpecId::V1 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chainspec::parser::chain_value_parser,
        node::evm::mrb::{self, TEST_ACTIVATION_BLOCK},
    };
    use alloy_consensus::TxLegacy;
    use alloy_primitives::{Address, Bytes, Signature, TxKind, address, bytes, hex};
    use evm2::{
        bytecode::Bytecode,
        ethereum::TxEnvelope,
        evm::{AccountInfo, InMemoryDB},
    };
    use reth_evm::Evm;
    use reth_primitives_traits::Recovered;

    const CALLER: Address = address!("0x00000000000000000000000000000000000c0de1");
    const VERIFIER: Address = address!("0x00000000000000000000000000000000000c0de2");

    /// Copies calldata to memory, STATICCALLs ECRECOVER with a fixed 10,000 gas, and returns
    /// the call's success flag as a 32-byte word.
    const FIXED_GAS_ECRECOVER_CALLER: Bytes = bytes!("365f5f3760205f365f6001612710fa5f5260205ff3");

    /// Runs the verifier in a block at `block_number`. Returns the inner ECRECOVER success flag
    /// and the transaction's gas used.
    fn run_at(block_number: u64) -> (bool, u64) {
        let evm_config = HlEvmConfig::new(chain_value_parser("mainnet").unwrap());
        let header = HlHeader {
            inner: Header {
                number: block_number,
                gas_limit: 3_000_000,
                excess_blob_gas: Some(0),
                ..Default::default()
            },
            extras: Default::default(),
        };
        let env = evm_config.evm_env(&header).unwrap();

        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &VERIFIER,
            AccountInfo::default().with_code(Bytecode::new_raw(FIXED_GAS_ECRECOVER_CALLER)),
        );
        let mut evm = evm_config.evm_with_env(db, env);
        let input = hex!(
            "456e9aea5e197a1f1af7a3e85a3212fa4049a3ba34c2289b4c860fc0b0c64ef3000000000000000000000000000000000000000000000000000000000000001c9242685bf161793cc25603c231bc2f568eb630ea16aa137d2664ac80388256084f8ae3bd7535248d0bd448298cc2e2071e56992d0774dc340c368ae950852ada"
        );
        let tx = TxLegacy {
            chain_id: Some(evm_config.chain_spec().chain().id()),
            to: TxKind::Call(VERIFIER),
            input: Bytes::copy_from_slice(&input),
            gas_limit: 1_000_000,
            ..Default::default()
        };
        let tx: TxEnvelope = reth_ethereum_primitives::TransactionSigned::from(
            alloy_consensus::Signed::new_unhashed(tx, Signature::test_signature()),
        )
        .into();
        let result = evm.transact_result(&Recovered::new_unchecked(tx, CALLER)).unwrap();
        assert!(result.status, "outer call must succeed: {result:?}");
        (result.output[31] == 1, result.tx_gas_used())
    }

    #[test]
    fn mrb_reprices_execution_exactly_from_the_activation_block() {
        mrb::set_activation_block(Some(TEST_ACTIVATION_BLOCK)).unwrap();

        let (before_ok, before_gas) = run_at(TEST_ACTIVATION_BLOCK - 1);
        let (at_ok, at_gas) = run_at(TEST_ACTIVATION_BLOCK);
        let (after_ok, _) = run_at(TEST_ACTIVATION_BLOCK + 1);

        // 10,000 forwarded gas covers ECRECOVER at 3,000 but not at 5x = 15,000.
        assert!(before_ok, "V1 block must still pay the old ECRECOVER price");
        assert!(!at_ok, "the activation block itself must use the MRB price");
        assert!(!after_ok);
        // A failed precompile call consumes everything it was given.
        assert_eq!(at_gas - before_gas, 10_000 - 3_000);
    }
}
