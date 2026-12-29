//! Hyperliquid MRB precompile resource accounting.

use crate::{
    chainspec::{MAINNET_CHAIN_ID, TESTNET_CHAIN_ID},
    evm::spec::HlSpecId,
};
use alloy_primitives::Address;
use evm2::precompiles::PrecompileId;
use std::sync::OnceLock;

/// Mainnet MRB activation height announced by Hyperliquid.
pub const MAINNET_ACTIVATION_BLOCK: u64 = 50_988_232;
/// Testnet MRB activation height announced by Hyperliquid.
pub const TESTNET_ACTIVATION_BLOCK: u64 = 69_259_950;

static ACTIVATION_BLOCK: OnceLock<u64> = OnceLock::new();

/// Overrides the announced activation height. `None` keeps the announced height.
///
/// The height can be set once per process; setting the same height again is a no-op.
pub fn set_activation_block(block_number: Option<u64>) -> eyre::Result<()> {
    let Some(block_number) = block_number else { return Ok(()) };
    let current = *ACTIVATION_BLOCK.get_or_init(|| block_number);
    eyre::ensure!(
        current == block_number,
        "MRB activation block is already fixed at {current}, refusing replacement with {block_number}"
    );
    Ok(())
}

pub fn activation_block() -> Option<u64> {
    ACTIVATION_BLOCK.get().copied()
}

pub const fn scheduled_activation_block(chain_id: u64) -> Option<u64> {
    match chain_id {
        MAINNET_CHAIN_ID => Some(MAINNET_ACTIVATION_BLOCK),
        TESTNET_CHAIN_ID => Some(TESTNET_ACTIVATION_BLOCK),
        _ => None,
    }
}

/// The override when set, otherwise the height announced for `chain_id`.
pub fn activation_block_for_chain(chain_id: u64) -> Option<u64> {
    activation_block().or(scheduled_activation_block(chain_id))
}

/// The spec that executes `block_number` on `chain_id`.
pub fn spec_at(chain_id: u64, block_number: u64) -> HlSpecId {
    if is_active_at(block_number, activation_block_for_chain(chain_id)) {
        HlSpecId::V2
    } else {
        HlSpecId::V1
    }
}

pub const fn is_active_at(block_number: u64, activation_block: Option<u64>) -> bool {
    match activation_block {
        Some(activation_block) => block_number >= activation_block,
        None => false,
    }
}

/// `ECRECOVER`.
pub const ECRECOVER: Address = precompile_address(0x01);
/// `MODEXP`.
pub const MODEXP: Address = precompile_address(0x05);
/// BN254 `ECADD`.
pub const BN254_ADD: Address = precompile_address(0x06);
/// BN254 `ECMUL`.
pub const BN254_MUL: Address = precompile_address(0x07);
/// BN254 `ECPAIRING`.
pub const BN254_PAIR: Address = precompile_address(0x08);
/// `BLAKE2F`.
pub const BLAKE2F: Address = precompile_address(0x09);
/// KZG point evaluation.
pub const KZG_POINT_EVALUATION: Address = precompile_address(0x0a);

const fn precompile_address(last_byte: u8) -> Address {
    let mut bytes = [0u8; 20];
    bytes[19] = last_byte;
    Address::new(bytes)
}

/// The MRB price multiplier of the precompile at its Ethereum address.
pub const fn precompile_multiplier(address: Address) -> u64 {
    match address {
        ECRECOVER => 5,
        MODEXP | BN254_ADD | BN254_MUL | BN254_PAIR | BLAKE2F => 10,
        KZG_POINT_EVALUATION => 40,
        _ => 1,
    }
}

/// The MRB price multiplier of the precompile `id`, wherever it is installed.
///
/// Keyed by id rather than address so that a precompile moved by a state override keeps its price.
pub const fn precompile_id_multiplier(id: &PrecompileId) -> u64 {
    match id {
        PrecompileId::EcRec => 5,
        PrecompileId::ModExp |
        PrecompileId::Bn254Add |
        PrecompileId::Bn254Mul |
        PrecompileId::Bn254Pairing |
        PrecompileId::Blake2F => 10,
        PrecompileId::KzgPointEvaluation => 40,
        _ => 1,
    }
}

pub fn affected_precompile_addresses() -> [Address; 7] {
    [ECRECOVER, MODEXP, BN254_ADD, BN254_MUL, BN254_PAIR, BLAKE2F, KZG_POINT_EVALUATION]
}

#[cfg(test)]
pub(crate) const TEST_ACTIVATION_BLOCK: u64 = 1_000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activation_uses_an_inclusive_block_threshold() {
        assert!(!is_active_at(99, Some(100)));
        assert!(is_active_at(100, Some(100)));
        assert!(!is_active_at(u64::MAX, None));
    }

    #[test]
    fn activation_block_is_immutable_once_set() {
        set_activation_block(None).unwrap();
        set_activation_block(Some(TEST_ACTIVATION_BLOCK)).unwrap();
        set_activation_block(Some(TEST_ACTIVATION_BLOCK)).unwrap();
        set_activation_block(None).unwrap();
        assert!(set_activation_block(Some(TEST_ACTIVATION_BLOCK + 1)).is_err());
        assert_eq!(activation_block(), Some(TEST_ACTIVATION_BLOCK));
    }

    #[test]
    fn announced_heights_are_scheduled_per_chain() {
        assert_eq!(scheduled_activation_block(MAINNET_CHAIN_ID), Some(50_988_232));
        assert_eq!(scheduled_activation_block(TESTNET_CHAIN_ID), Some(69_259_950));
        assert_eq!(scheduled_activation_block(1), None);
    }

    #[test]
    fn spec_switches_at_the_chain_activation_block() {
        // Other tests may set the process-wide override, so read the effective height.
        let activation = activation_block_for_chain(TESTNET_CHAIN_ID).unwrap();
        assert_eq!(spec_at(TESTNET_CHAIN_ID, activation - 1), HlSpecId::V1);
        assert_eq!(spec_at(TESTNET_CHAIN_ID, activation), HlSpecId::V2);
    }

    #[test]
    fn multiplier_table_uses_the_ethereum_precompile_addresses() {
        let base = evm2::Precompiles::<evm2::BaseEvmTypes>::base(evm2::SpecId::CANCUN);
        for address in affected_precompile_addresses() {
            assert!(evm2::evm::precompile::PrecompileProvider::contains(&base, &address));
        }
        assert_eq!(precompile_multiplier(ECRECOVER), 5);
        assert_eq!(precompile_multiplier(MODEXP), 10);
        assert_eq!(precompile_multiplier(BN254_ADD), 10);
        assert_eq!(precompile_multiplier(BN254_MUL), 10);
        assert_eq!(precompile_multiplier(BN254_PAIR), 10);
        assert_eq!(precompile_multiplier(BLAKE2F), 10);
        assert_eq!(precompile_multiplier(KZG_POINT_EVALUATION), 40);
        assert_eq!(precompile_multiplier(Address::ZERO), 1);
    }

    #[test]
    fn id_multipliers_match_the_address_table() {
        let base = evm2::Precompiles::<evm2::BaseEvmTypes>::base(evm2::SpecId::CANCUN);
        for address in base.as_map().addresses() {
            let precompile = base.as_map().get(&address).unwrap();
            assert_eq!(
                precompile_id_multiplier(precompile.id()),
                precompile_multiplier(address),
                "{address}"
            );
        }
    }
}
