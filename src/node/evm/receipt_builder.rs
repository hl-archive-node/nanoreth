use crate::node::primitives::{HlTxType, TransactionSigned};
use evm2::{EvmTypes, TxResult};
use reth_ethereum_primitives::Receipt;
use reth_evm::{ReceiptBuilder, ReceiptBuilderCtx};

/// A builder that operates on Reth primitive types, specifically [`TransactionSigned`] and
/// [`Receipt`].
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct RethReceiptBuilder;

impl ReceiptBuilder for RethReceiptBuilder {
    type Transaction = TransactionSigned;
    type Receipt = Receipt;

    fn build_receipt<T: EvmTypes>(
        &self,
        ctx: ReceiptBuilderCtx<HlTxType, TxResult<T>>,
    ) -> Self::Receipt {
        let ReceiptBuilderCtx { tx_type, result, cumulative_gas_used } = ctx;
        let HlTxType::Default(tx_type) = tx_type;
        Receipt {
            tx_type,
            // Success flag was added in `EIP-658: Embedding transaction status code in
            // receipts`.
            success: result.status,
            cumulative_gas_used,
            logs: result.logs,
        }
    }
}
