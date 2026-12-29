//! HyperEVM precompiles: Ethereum's (repriced from MRB on), plus HyperCore read precompiles.

use super::{ScopedReadPrecompileForwarder, mrb};
use crate::{
    evm::{spec::HlSpecId, types::HlEvmTypes},
    node::types::{HlExtras, ReadPrecompileInput, ReadPrecompileResult},
};
use alloy_primitives::{Address, Bytes, U160, map::AddressMap};
use evm2::{
    Evm, Precompiles,
    evm::{
        PrewarmSet,
        precompile::{PrecompileOutput, PrecompileProvider},
    },
    interpreter::{GasTracker, Message},
    precompiles::{
        MovePrecompileError, PrecompileError, PrecompileHalt, PrecompileId, PrecompileResult,
    },
};
use std::{collections::HashMap, sync::Arc};

/// Read precompiles live at `0x0800..=0x08FF`.
pub const READ_PRECOMPILE_ADDRESSES: core::ops::RangeInclusive<u64> = 0x800..=0x8FF;

/// From this block on, every read precompile up to the block's highest address is installed (and
/// so warm), whether or not the block recorded a call to it. Adapted from
/// hyperliquid-dex/hyper-evm-sync#5.
const WARM_PRECOMPILES_BLOCK_NUMBER: u64 = 8_197_684;

/// Highest read precompile address when a block does not record one.
const DEFAULT_HIGHEST_PRECOMPILE_ADDRESS: u64 = 0x80D;

type RecordedCalls = HashMap<ReadPrecompileInput, ReadPrecompileResult>;

/// Read precompiles installed for one block.
#[derive(Clone, Debug, Default)]
pub struct ReadPrecompiles {
    /// Installed addresses, with the calls the block recorded for each.
    installed: AddressMap<Arc<RecordedCalls>>,
    /// Resolves inputs the block did not record. RPC only, and only from the chain head on.
    forwarder: Option<ScopedReadPrecompileForwarder>,
    /// Block the calls are made in; scopes the forwarder's cache.
    block_number: u64,
    /// The block's data could not be loaded; every read precompile fails the call.
    unavailable: bool,
}

impl ReadPrecompiles {
    /// Read precompiles for a block executing at `block_number` with `extras`.
    ///
    /// Must install exactly the addresses hl-node does: installed precompiles are warm, and
    /// warmth is gas.
    pub fn new(
        extras: &HlExtras,
        forwarder: Option<ScopedReadPrecompileForwarder>,
        block_number: u64,
    ) -> Self {
        let mut installed = AddressMap::default();
        for (address, calls) in extras.read_precompile_calls.iter().flat_map(|calls| calls.0.iter())
        {
            let calls: RecordedCalls = calls.iter().cloned().collect();
            installed.insert(*address, Arc::new(calls));
        }
        if block_number >= WARM_PRECOMPILES_BLOCK_NUMBER {
            let highest = extras
                .highest_precompile_address
                .map_or(DEFAULT_HIGHEST_PRECOMPILE_ADDRESS, address_to_u64);
            let empty = Arc::new(RecordedCalls::default());
            for address in *READ_PRECOMPILE_ADDRESSES.start()..=highest {
                installed.entry(u64_to_address(address)).or_insert_with(|| empty.clone());
            }
        }
        Self { installed, forwarder, block_number, unavailable: false }
    }

    /// Read precompiles whose data could not be loaded. Installs the whole read precompile range
    /// so that any read precompile call fails the request rather than returning wrong data.
    pub fn unavailable(block_number: u64) -> Self {
        let empty = Arc::new(RecordedCalls::default());
        let installed =
            READ_PRECOMPILE_ADDRESSES.map(|address| (u64_to_address(address), empty.clone()));
        Self { installed: installed.collect(), forwarder: None, block_number, unavailable: true }
    }

    fn execute(
        &self,
        address: &Address,
        input: &[u8],
        gas: &mut GasTracker,
    ) -> Option<PrecompileResult> {
        let calls = self.installed.get(address)?;
        if self.unavailable {
            return Some(Err(PrecompileError::Fatal(
                format!("read precompile data for block {} is unavailable", self.block_number)
                    .into(),
            )));
        }
        let gas_limit = gas.limit();
        let key = ReadPrecompileInput { input: Bytes::copy_from_slice(input), gas_limit };
        let result = match calls.get(&key) {
            Some(result) => result.clone(),
            None => match &self.forwarder {
                Some((forwarder, head_hash)) => {
                    match forwarder.call(*address, input, gas_limit, self.block_number, *head_hash)
                    {
                        Ok(result) => result,
                        Err(err) => return Some(Err(PrecompileError::Fatal(err.into()))),
                    }
                }
                // Without a forwarder an unrecorded input burns the gas limit, as it always has.
                None => ReadPrecompileResult::OutOfGas,
            },
        };
        Some(read_precompile_output(result, gas))
    }
}

/// Charges and returns a read precompile result.
fn read_precompile_output(result: ReadPrecompileResult, gas: &mut GasTracker) -> PrecompileResult {
    match result {
        ReadPrecompileResult::Ok { gas_used, bytes } => {
            gas.spend(gas_used).map_err(|_| PrecompileHalt::OutOfGas)?;
            Ok(PrecompileOutput::new(bytes))
        }
        // Both burn the whole gas limit.
        ReadPrecompileResult::OutOfGas | ReadPrecompileResult::Error => {
            Err(PrecompileHalt::OutOfGas.into())
        }
        ReadPrecompileResult::UnexpectedError => panic!("unexpected precompile error"),
    }
}

/// Precompile provider for HyperEVM.
#[derive(Clone, Debug)]
pub struct HlPrecompiles {
    /// Ethereum precompiles for the spec.
    base: Precompiles<HlEvmTypes>,
    /// From MRB on, some Ethereum precompiles cost a multiple of their price.
    mrb: bool,
    /// HyperCore read precompiles for the current block.
    read: ReadPrecompiles,
}

impl HlPrecompiles {
    /// Precompiles for `spec`, without read precompiles.
    pub fn new(spec: HlSpecId) -> Self {
        let mut base = Precompiles::base(spec.into());
        let mrb = spec == HlSpecId::V2;
        if mrb {
            // MRB also moves ModExp to its Osaka pricing.
            base.as_map_mut().insert(evm2::precompiles::MODEXP_OSAKA());
        }
        Self { base, mrb, read: ReadPrecompiles::default() }
    }

    /// Replaces the installed read precompiles.
    pub fn set_read_precompiles(&mut self, read: ReadPrecompiles) {
        self.read = read;
    }

    /// Returns the provider installed on `evm`, if it is an [`HlPrecompiles`].
    pub fn of_mut<'a>(evm: &'a mut Evm<'_, HlEvmTypes>) -> Option<&'a mut Self> {
        let provider: &mut (dyn PrecompileProvider<HlEvmTypes> + '_) = evm.precompiles_mut();
        let any: &mut dyn evm2::evm::NonStaticAny = &mut **provider;
        if evm2::evm::NonStaticAny::type_id(any) != core::any::TypeId::of::<Self>() {
            return None;
        }
        // SAFETY: the type id was checked above.
        Some(unsafe { any.downcast_mut_unchecked::<Self>() })
    }

    /// The MRB price multiplier of the Ethereum precompile installed at `address`, which a state
    /// override may have moved away from its own address.
    fn mrb_multiplier(&self, address: &Address) -> u64 {
        self.base
            .as_map()
            .get(address)
            .map_or(1, |precompile| mrb::precompile_id_multiplier(precompile.id()))
    }

    /// Runs the Ethereum precompile at `message`'s target at `multiplier` times its price.
    ///
    /// Running it with `gas_limit / multiplier` and charging `multiplier` times what it used fails
    /// exactly when `multiplier * cost > gas_limit`, since precompile costs are integers.
    fn execute_mrb(
        &mut self,
        evm: &mut Evm<'_, HlEvmTypes>,
        message: &Message<HlEvmTypes>,
        gas: &mut GasTracker,
        multiplier: u64,
    ) -> Option<PrecompileResult> {
        let precompile = self.base.as_map().get(&message.call_target)?;
        let mut inner = GasTracker::new(gas.remaining() / multiplier);
        let output = match (precompile.run())(evm, message, &mut inner) {
            Ok(output) => output,
            Err(err) => return Some(Err(err)),
        };
        let Some(cost) = inner.spent().checked_mul(multiplier) else {
            return Some(Err(PrecompileHalt::OutOfGas.into()));
        };
        if gas.spend(cost).is_err() {
            return Some(Err(PrecompileHalt::OutOfGas.into()));
        }
        Some(Ok(output))
    }
}

impl PrecompileProvider<HlEvmTypes> for HlPrecompiles {
    fn addresses(&self) -> Vec<Address> {
        let mut addresses = self.base.addresses();
        addresses.extend(self.read.installed.keys().copied());
        addresses
    }

    fn warm_addresses(&self, warm: &mut PrewarmSet) {
        self.base.warm_addresses(warm);
        for address in self.read.installed.keys() {
            warm.warm(address);
        }
    }

    fn precompile_ids(&self) -> Vec<(Address, PrecompileId)> {
        let mut ids = self.base.precompile_ids();
        ids.extend(
            self.read
                .installed
                .keys()
                .map(|address| (*address, PrecompileId::custom("hl_read_precompile"))),
        );
        ids
    }

    fn contains(&self, address: &Address) -> bool {
        self.read.installed.contains_key(address) || self.base.contains(address)
    }

    fn move_precompiles(
        &mut self,
        moves: &[(Address, Address)],
    ) -> Result<(), MovePrecompileError> {
        if let Some((source, _)) = moves
            .iter()
            .find(|(source, dest)| source != dest && self.read.installed.contains_key(source))
        {
            return Err(MovePrecompileError::NotAPrecompile(*source));
        }
        self.base.move_precompiles(moves)
    }

    fn execute(
        &mut self,
        evm: &mut Evm<'_, HlEvmTypes>,
        message: &Message<HlEvmTypes>,
        gas: &mut GasTracker,
    ) -> Option<PrecompileResult> {
        let address = message.call_target;
        if self.read.installed.contains_key(&address) {
            let input = evm.message_input(message).to_vec();
            return self.read.execute(&address, &input, gas);
        }
        if self.mrb {
            let multiplier = self.mrb_multiplier(&address);
            if multiplier != 1 {
                return self.execute_mrb(evm, message, gas, multiplier);
            }
        }
        self.base.execute(evm, message, gas)
    }
}

fn address_to_u64(address: Address) -> u64 {
    U160::from_be_bytes(address.0.0).to::<u64>()
}

fn u64_to_address(address: u64) -> Address {
    Address::from(U160::from(address))
}

#[cfg(test)]
mod tests {
    use super::*;
    use evm2::evm::precompile::PrecompileProvider;

    #[test]
    fn a_moved_precompile_keeps_its_mrb_price() {
        let moved = u64_to_address(0x1234);
        let mut precompiles = HlPrecompiles::new(HlSpecId::V2);
        // Move ecrecover to a fresh address and modexp into the slot ecrecover left.
        precompiles
            .move_precompiles(&[(mrb::ECRECOVER, moved), (mrb::MODEXP, mrb::ECRECOVER)])
            .unwrap();
        assert_eq!(precompiles.mrb_multiplier(&moved), 5);
        assert_eq!(precompiles.mrb_multiplier(&mrb::ECRECOVER), 10);
        assert_eq!(precompiles.mrb_multiplier(&mrb::MODEXP), 1);
        assert!(!precompiles.contains(&mrb::MODEXP));
    }
}
