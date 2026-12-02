use near_sdk::json_types::{Base64VecU8, U128};
use near_sdk::serde::{Deserialize, Serialize};
use near_sdk::{near, AccountId};

type OutPoint = String;

#[derive(Debug, Serialize, Deserialize)]
pub enum TokenReceiverMessage {
    DepositProtocolFee,
    Withdraw {
        target_btc_address: String,
        input: Vec<OutPoint>,
        output: Vec<TxOut>,
        max_gas_fee: Option<U128>,
        chain_specific_data: Option<ChainSpecificData>,
    },
}

/// Chain-specific withdrawal data, mirroring `ChainSpecificData` of the Zcash connector.
/// Bitcoin takes no such data, so callers pass `None` there.
#[near(serializers=[json])]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainSpecificData {
    pub orchard_bundle_bytes: Base64VecU8,
    pub expiry_height: u32,
}

#[near(serializers=[borsh, json])]
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct UTXOChainConfig {
    pub connector: AccountId,
    pub token_id: AccountId,
}

#[near(serializers=[json])]
#[derive(Debug)]
pub struct TxOut {
    pub value: u64,
    pub script_pubkey: String,
}
