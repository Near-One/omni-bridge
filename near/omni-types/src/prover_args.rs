use near_sdk::{near, AccountId};

use crate::prover_result::ProofKind;

/// Input of the prover aggregator's `verify_proof`.
#[near(serializers=[borsh])]
#[derive(Debug, Clone)]
pub struct AggregatorVerifyProofArgs {
    /// One of the aggregator's provers. An account, not an index, so the list
    /// can change without changing the relayer.
    pub prover_account_id: AccountId,
    /// Passed as is to that prover's `verify_proof_v2`.
    pub prover_args: Vec<u8>,
}

#[near(serializers=[borsh])]
#[derive(Debug, Clone)]
pub struct EvmVerifyProofArgs {
    pub proof_kind: ProofKind,
    pub proof: EvmProof,
}

#[near(serializers=[borsh])]
#[derive(Debug, Clone)]
pub struct WormholeVerifyProofArgs {
    pub proof_kind: ProofKind,
    pub vaa: String,
}

#[near(serializers=[borsh])]
#[derive(Debug, Clone)]
pub struct MpcVerifyProofArgs {
    pub proof_kind: ProofKind,
    pub sign_payload: Vec<u8>,
}

#[near(serializers=[borsh, json])]
#[derive(Default, Debug, Clone)]
pub struct EvmProof {
    pub log_index: u64,
    pub log_entry_data: Vec<u8>,
    pub receipt_index: u64,
    pub receipt_data: Vec<u8>,
    pub header_data: Vec<u8>,
    pub proof: Vec<Vec<u8>>,
}
