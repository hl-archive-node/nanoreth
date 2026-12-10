use alloy_primitives::{Address, address};
use evm2::evm::{AccountChanges, PendingState, StateChangeSink, StateChangeSource};

/// Applies storage patches to the state after a transaction is executed.
/// See https://github.com/hyperliquid-dex/hyper-evm-sync/commit/39047242b6260f7764527a2f5057dd9c3a75aa89 for more details.
static MAINNET_PATCHES_AFTER_TX: &[(u64, u64, bool, Address)] = &[
    (1_467_569, 0, false, address!("0x33f6fe38c55cb100ce27b3138e5d2d041648364f")),
    (1_467_631, 0, false, address!("0x33f6fe38c55cb100ce27b3138e5d2d041648364f")),
    (1_499_313, 2, false, address!("0xe27bfc0a812b38927ff646f24af9149f45deb550")),
    (1_499_406, 0, false, address!("0xe27bfc0a812b38927ff646f24af9149f45deb550")),
    (1_499_685, 0, false, address!("0xfee3932b75a87e86930668a6ab3ed43b404c8a30")),
    (1_514_843, 0, false, address!("0x723e5fbbeed025772a91240fd0956a866a41a603")),
    (1_514_936, 0, false, address!("0x723e5fbbeed025772a91240fd0956a866a41a603")),
    (1_530_529, 2, false, address!("0xa694e8fd8f4a177dd23636d838e9f1fb2138d87a")),
    (1_530_622, 2, false, address!("0xa694e8fd8f4a177dd23636d838e9f1fb2138d87a")),
    (1_530_684, 3, false, address!("0xa694e8fd8f4a177dd23636d838e9f1fb2138d87a")),
    (1_530_777, 3, false, address!("0xa694e8fd8f4a177dd23636d838e9f1fb2138d87a")),
    (1_530_839, 2, false, address!("0x692a343fc401a7755f8fc2facf61af426adaf061")),
    (1_530_901, 0, false, address!("0xfd9716f16596715ce765dabaee11787870e04b8a")),
    (1_530_994, 3, false, address!("0xfd9716f16596715ce765dabaee11787870e04b8a")),
    (1_531_056, 4, false, address!("0xdc67c2b8349ca20f58760e08371fc9271e82b5a4")),
    (1_531_149, 0, false, address!("0xdc67c2b8349ca20f58760e08371fc9271e82b5a4")),
    (1_531_211, 3, false, address!("0xdc67c2b8349ca20f58760e08371fc9271e82b5a4")),
    (1_531_366, 1, false, address!("0x9a90a517d27a9e60e454c96fefbbe94ff244ed6f")),
];

/// The accounts whose changes the transaction at `tx_index` of `block_number` must not commit.
///
/// hl-node dropped these accounts' changes, so the transaction leaves them exactly as it found
/// them, as if it had not touched them.
pub(crate) fn mainnet_patched_accounts(
    block_number: u64,
    tx_index: u64,
    is_system_tx: bool,
) -> Vec<Address> {
    let (Some(first), Some(last)) =
        (MAINNET_PATCHES_AFTER_TX.first(), MAINNET_PATCHES_AFTER_TX.last())
    else {
        return Vec::new();
    };
    if first.0 > block_number || last.0 < block_number {
        return Vec::new();
    }
    MAINNET_PATCHES_AFTER_TX
        .iter()
        .filter(|(block, idx, is_system, _)| {
            *block == block_number && *idx == tx_index && *is_system == is_system_tx
        })
        .map(|(_, _, _, address)| *address)
        .collect()
}

/// A transaction's pending state without the changes of `skipped` accounts.
pub(crate) struct WithoutAccounts<'a> {
    pub(crate) state: &'a PendingState,
    pub(crate) skipped: &'a [Address],
}

impl<'a> WithoutAccounts<'a> {
    /// The changes of every account that is not skipped.
    pub(crate) fn account_changes(&self) -> impl Iterator<Item = AccountChanges<'a>> + '_ {
        self.state.account_changes().filter(|changes| !self.skipped.contains(&changes.address))
    }
}

impl StateChangeSource for WithoutAccounts<'_> {
    fn visit<S: StateChangeSink>(&self, sink: &mut S) -> Result<(), S::Error> {
        for changes in self.account_changes() {
            changes.visit(sink)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use evm2::evm::{AccountChangeRef, AccountInfo};

    #[test]
    fn patched_accounts_are_looked_up_per_transaction() {
        let patched = address!("0x33f6fe38c55cb100ce27b3138e5d2d041648364f");
        assert_eq!(mainnet_patched_accounts(1_467_569, 0, false), vec![patched]);
        assert!(mainnet_patched_accounts(1_467_569, 1, false).is_empty());
        assert!(mainnet_patched_accounts(1_467_569, 0, true).is_empty());
        assert!(mainnet_patched_accounts(1_467_570, 0, false).is_empty());
    }

    #[derive(Default)]
    struct Seen(Vec<Address>);

    impl StateChangeSink for Seen {
        type Error = core::convert::Infallible;
        fn account(&mut self, change: AccountChangeRef<'_>) -> Result<(), Self::Error> {
            self.0.push(change.address);
            Ok(())
        }
        fn storage_wipe(&mut self, address: Address) -> Result<(), Self::Error> {
            self.0.push(address);
            Ok(())
        }
    }

    #[test]
    fn skipped_accounts_leave_no_changes() {
        let (kept, skipped) = (Address::with_last_byte(1), Address::with_last_byte(2));
        let mut state = PendingState::default();
        for address in [kept, skipped] {
            state.insert_account(address, None, Some(AccountInfo::default().with_nonce(1)));
        }
        let changes = WithoutAccounts { state: &state, skipped: &[skipped] };
        let addresses: Vec<_> = changes.account_changes().map(|changes| changes.address).collect();
        assert_eq!(addresses, vec![kept]);
        let mut seen = Seen::default();
        changes.visit(&mut seen).unwrap();
        assert_eq!(seen.0, vec![kept]);
    }
}
