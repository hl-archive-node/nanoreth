//! The evm2 type family HyperEVM runs on.

use crate::evm::spec::HlSpecId;
use alloy_primitives::keccak256;
use evm2::{
    Evm, EvmConfig, EvmConfigSelector, EvmTypesHost, ExecutionConfig, OpcodeConfig, SpecId,
    constants::BLOCK_HASH_HISTORY,
    ethereum::TxEnvelope,
    interpreter::{Host, Word, op},
    utils::WordExt,
};
use evm2_macros::instruction;

/// Runtime evm2 type family for HyperEVM.
#[derive(Clone, Copy, Debug, Default)]
pub struct HlEvmTypes;

impl EvmTypesHost for HlEvmTypes {
    type ConfigSelector = HlConfigSelector;
    type SpecId = HlSpecId;
    type Tx = TxEnvelope;
    type EvmExt = ();
    type MessageExt = ();
    type MessageResultExt = ();
    type TxEnvExt = ();
    type TxResultExt = ();
    type BlockEnvExt = HlBlockEnvExt;
    type Host<'a> = Evm<'a, Self>;
}

/// HL data carried by the block environment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HlBlockEnvExt {
    /// Mainnet blocks before `243_538` answer `BLOCKHASH` with a placeholder hash.
    pub placeholder_blockhash: bool,
    /// The block an RPC call reads its state from, when read precompiles may be forwarded for
    /// it. Set by `prepare_call_env` before block overrides change the block number.
    pub rpc_state_block_number: Option<u64>,
}

/// First mainnet block whose `BLOCKHASH` returns real block hashes.
pub const NON_PLACEHOLDER_BLOCK_HASH_HEIGHT: u64 = 243_538;

/// evm2 configuration for HyperEVM: the base opcode table with HL's `BLOCKHASH` and `BASEFEE`.
#[derive(Clone, Copy, Debug)]
pub struct HlConfig<const BASE_SPEC_ID: u32, const CUSTOM_SPEC_ID: u32>(());

impl<const BASE_SPEC_ID: u32, const CUSTOM_SPEC_ID: u32> EvmConfig<HlEvmTypes>
    for HlConfig<BASE_SPEC_ID, CUSTOM_SPEC_ID>
{
    const BASE_SPEC_ID: SpecId = SpecId::try_from_u32(BASE_SPEC_ID).expect("invalid spec id");
    const OPCODE_CONFIG: &'static OpcodeConfig<HlEvmTypes> =
        &hl_opcode_config::<BASE_SPEC_ID, CUSTOM_SPEC_ID>();
}

const fn hl_opcode_config<const BASE_SPEC_ID: u32, const CUSTOM_SPEC_ID: u32>()
-> OpcodeConfig<HlEvmTypes> {
    let mut config = OpcodeConfig::<HlEvmTypes>::base::<HlConfig<BASE_SPEC_ID, CUSTOM_SPEC_ID>>();
    // Keep the upstream static gas; only the results differ.
    config.set_instruction::<hl_blockhash>(op::BLOCKHASH, config.static_gas(op::BLOCKHASH));
    config.set_instruction::<hl_basefee>(op::BASEFEE, config.static_gas(op::BASEFEE));
    config
}

/// Selects [`HlConfig`] for every HL spec.
#[derive(Clone, Copy, Debug)]
pub struct HlConfigSelector(());

impl EvmConfigSelector<HlEvmTypes> for HlConfigSelector {
    type Config<const BASE_SPEC_ID: u32, const CUSTOM_SPEC_ID: u32> =
        HlConfig<BASE_SPEC_ID, CUSTOM_SPEC_ID>;

    fn execution_config(spec_id: HlSpecId) -> ExecutionConfig<HlEvmTypes> {
        match spec_id.into_eth_spec() {
            SpecId::CANCUN => ExecutionConfig::for_config::<HlConfig<{ SpecId::CANCUN as u32 }, 0>>(),
            spec => unreachable!("HL specs run on Cancun, got {spec:?}"),
        }
    }
}

/// `BLOCKHASH`, returning a placeholder for blocks the early mainnet did not hash.
///
/// Before mainnet block `243_538`, hl-node answered `BLOCKHASH(n)` for the previous 256 blocks
/// with `keccak256(n.to_string())`. Every other case matches the upstream instruction.
#[instruction(EvmTypes = HlEvmTypes)]
pub fn hl_blockhash(cx: _, [number]: [Word]) -> Result<out> {
    let block_env = cx.state.host().block_env();
    let hash = if let Some(diff) = block_env.number.checked_sub(*number) {
        if diff == 0 || diff > BLOCK_HASH_HISTORY {
            Word::ZERO
        } else if block_env.ext.placeholder_blockhash {
            let requested: u64 = number.saturating_to();
            Word::from_be_bytes(keccak256(requested.to_string().as_bytes()).0)
        } else {
            cx.state.host().block_hash(number).map_err(|error| cx.state.fail(error))?.into()
        }
    } else {
        Word::ZERO
    };
    out.write(hash);
}

/// `BASEFEE`, observing a base fee of zero in zero gas price (system) transactions.
///
/// hl-node, like geth with `NoBaseFee`, executes zero gas price transactions with a block base fee
/// of zero.
#[instruction(EvmTypes = HlEvmTypes)]
pub fn hl_basefee(cx: _) -> Result<out> {
    let host = cx.state.host();
    *out = if host.tx_env().gas_price.is_zero() { Word::ZERO } else { host.block_env().basefee };
}
