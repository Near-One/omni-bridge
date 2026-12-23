use near_sdk::json_types::{Base58CryptoHash, U128};
use near_sdk::serde_json::json;
use near_sdk::{near, AccountId};

use crate::mpc_types::SignatureResponse;
use crate::{
    BasicMetadata, MetadataPayload, OmniAddress, TransferId, TransferMessage,
    TransferMessagePayload, UtxoFinTransferMsg,
};

#[near(serializers=[json])]
#[derive(Clone, Debug)]
pub enum OmniBridgeEvent {
    InitTransferEvent {
        transfer_message: TransferMessage,
    },
    SignTransferEvent {
        signature: SignatureResponse,
        message_payload: TransferMessagePayload,
    },
    FinTransferEvent {
        transfer_message: TransferMessage,
    },
    FailedFinTransferEvent {
        transfer_message: TransferMessage,
    },
    UpdateFeeEvent {
        transfer_message: TransferMessage,
    },
    LogMetadataEvent {
        signature: SignatureResponse,
        metadata_payload: MetadataPayload,
    },
    ClaimFeeEvent {
        transfer_message: TransferMessage,
    },
    DeployTokenEvent {
        token_id: AccountId,
        token_address: OmniAddress,
        metadata: BasicMetadata,
    },
    BindTokenEvent {
        token_id: AccountId,
        token_address: OmniAddress,
        decimals: u8,
        origin_decimals: u8,
    },
    UtxoTransferEvent {
        token_id: AccountId,
        amount: U128,
        utxo_transfer_message: UtxoFinTransferMsg,
        new_transfer_id: Option<TransferId>,
    },
    MigrateTokenEvent {
        old_token_id: AccountId,
        new_token_id: AccountId,
    },
    /// A transfer was paid through a fast prover. Its id is not final yet: after a
    /// reorg the transfer may get another one. `FinTransferEvent` follows when the
    /// secure prover finalises the id.
    FastFinTransferEvent {
        transfer_message: TransferMessage,
        /// The transfer without its nonce. Identifies the payout.
        content_hash: Base58CryptoHash,
        prover_account_id: AccountId,
    },
    /// The recipient refused the tokens of a fast payout, so it did not happen.
    FailedFastFinTransferEvent {
        transfer_message: TransferMessage,
        content_hash: Base58CryptoHash,
    },
    /// The secure prover proved a transfer already paid through a fast prover,
    /// so it is not paid again and its fast-prover limit is released. Comes with
    /// the `FinTransferEvent` of `transfer_id`.
    FastTransferConfirmedEvent {
        transfer_id: TransferId,
        /// Differs from `transfer_id` if a reorg changed the nonce, or if equal
        /// transfers were proven in another order.
        fast_transfer_id: TransferId,
        content_hash: Base58CryptoHash,
        prover_account_id: AccountId,
        usd: U128,
    },
    /// The secure prover finalised another transfer under an id already paid
    /// through a fast prover: the source chain had a reorg.
    FastTransferReorgedEvent {
        transfer_id: TransferId,
        fast_content_hash: Base58CryptoHash,
        content_hash: Base58CryptoHash,
    },
    /// The limit of a fast payout was released without a proof: its deposit is
    /// considered lost.
    FastTransferReleasedEvent {
        fast_transfer_id: TransferId,
        content_hash: Base58CryptoHash,
        prover_account_id: AccountId,
        usd: U128,
    },
}

impl OmniBridgeEvent {
    pub fn to_log_string(&self) -> String {
        json!(self).to_string()
    }
}
