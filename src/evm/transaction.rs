use crate::node::primitives::TransactionSigned;
use evm2::ethereum::TxEnvelope;

/// HyperEVM transactions execute as their Ethereum envelope.
///
/// The sender is carried separately by `Recovered` and is used as given. A system transaction
/// (gas price zero) encodes its sender in a synthetic signature, so its sender must come from
/// `TransactionSigned`'s `SignerRecoverable` impl, which decodes it, and not from the inner
/// envelope's signature.
impl From<TransactionSigned> for TxEnvelope {
    fn from(tx: TransactionSigned) -> Self {
        tx.into_inner().into()
    }
}
