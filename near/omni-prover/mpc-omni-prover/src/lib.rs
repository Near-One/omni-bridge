use std::collections::HashMap;

use alloy::{
    primitives::{Address, Bytes, Log, B256},
    rlp::Encodable,
};
use borsh::BorshDeserialize;
use near_mpc_sdk::{
    foreign_chain::ForeignTxPayloadVersion,
    near_mpc_contract_interface::types::{
        AptosExtractedValue, AptosFinality, EvmExtractedValue, EvmFinality, ExtractedValue,
        ForeignChainRpcRequest, ForeignTxSignPayload, ForeignTxSignPayloadV1,
        StarknetExtractedValue, StarknetFinality, VerifyForeignTransactionRequestArgs,
        VerifyForeignTransactionResponse,
    },
    sign::DomainId,
};
use near_sdk::{ext_contract, near, require, AccountId, Gas, NearToken, PanicOnDefault, Promise};
use omni_types::{
    aptos::events::parse_aptos_proof,
    errors::ProverError,
    evm::events::parse_evm_proof,
    mpc_types::MpcFinality,
    prover_args::MpcVerifyProofArgs,
    prover_result::{ProofKind, ProverResult, ProverResultWithHeight},
    starknet::events::parse_starknet_proof,
    ChainKind,
};
use omni_utils::near_expect::NearExpect;

#[cfg(test)]
mod tests;

const FOREIGN_TX_DOMAIN_ID: u64 = 3;

const VERIFY_FOREIGN_TX_GAS: Gas = Gas::from_tgas(15);
const VERIFY_CALLBACK_GAS: Gas = Gas::from_tgas(7);
const ONE_YOCTO: NearToken = NearToken::from_yoctonear(1);

#[ext_contract(ext_mpc_contract)]
pub trait MpcContract {
    fn verify_foreign_transaction(&mut self, request: VerifyForeignTransactionRequestArgs);
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct MpcOmniProver {
    pub mpc_contract_id: AccountId,
    pub finalities: HashMap<ChainKind, MpcFinality>,
}

#[near]
impl MpcOmniProver {
    #[init]
    #[private]
    #[must_use]
    pub fn init(mpc_contract_id: AccountId) -> Self {
        let mut finalities = HashMap::new();
        finalities.insert(ChainKind::Abs, MpcFinality::Evm(EvmFinality::Latest));
        finalities.insert(ChainKind::Avax, MpcFinality::Evm(EvmFinality::Finalized));
        finalities.insert(ChainKind::Arb, MpcFinality::Evm(EvmFinality::Safe));
        finalities.insert(ChainKind::Pol, MpcFinality::Evm(EvmFinality::Finalized));
        finalities.insert(ChainKind::Base, MpcFinality::Evm(EvmFinality::Safe));
        finalities.insert(ChainKind::Bnb, MpcFinality::Evm(EvmFinality::Finalized));
        finalities.insert(
            ChainKind::HyperEvm,
            MpcFinality::Evm(EvmFinality::Finalized),
        );
        finalities.insert(
            ChainKind::Strk,
            MpcFinality::Starknet(StarknetFinality::AcceptedOnL2),
        );
        finalities.insert(
            ChainKind::Aptos,
            MpcFinality::Aptos(AptosFinality::Committed),
        );

        Self {
            mpc_contract_id,
            finalities,
        }
    }

    pub fn get_finalities(&self) -> Vec<(&ChainKind, &MpcFinality)> {
        self.finalities.iter().collect()
    }

    #[private]
    pub fn set_finality(&mut self, chain_kind: ChainKind, finality: MpcFinality) {
        self.finalities.insert(chain_kind, finality);
    }

    #[allow(clippy::needless_pass_by_value)]
    pub fn verify_proof(&self, #[serializer(borsh)] input: Vec<u8>) -> Promise {
        let (mpc_promise, args, chain_kind) = self.start_mpc_verification(&input);

        mpc_promise.then(
            Self::ext(near_sdk::env::current_account_id())
                .with_static_gas(VERIFY_CALLBACK_GAS)
                .verify_callback(args.proof_kind, args.sign_payload, chain_kind),
        )
    }

    /// Same as `verify_proof`, but also returns the height of the block with the
    /// event (`ProverResultWithHeight`). Used by the prover aggregator.
    #[allow(clippy::needless_pass_by_value)]
    pub fn verify_proof_v2(&self, #[serializer(borsh)] input: Vec<u8>) -> Promise {
        let (mpc_promise, args, chain_kind) = self.start_mpc_verification(&input);

        mpc_promise.then(
            Self::ext(near_sdk::env::current_account_id())
                .with_static_gas(VERIFY_CALLBACK_GAS)
                .verify_callback_v2(args.proof_kind, args.sign_payload, chain_kind),
        )
    }

    #[allow(clippy::needless_pass_by_value)]
    #[private]
    #[handle_result]
    #[result_serializer(borsh)]
    pub fn verify_callback(
        &self,
        #[serializer(borsh)] proof_kind: ProofKind,
        #[serializer(borsh)] sign_payload_bytes: Vec<u8>,
        #[serializer(borsh)] chain_kind: ChainKind,
        #[callback_result] call_result: Result<
            VerifyForeignTransactionResponse,
            near_sdk::PromiseError,
        >,
    ) -> Result<ProverResult, String> {
        Self::check_response_and_parse(proof_kind, &sign_payload_bytes, chain_kind, call_result)
            .map(|(result, _block_height)| result)
    }

    #[allow(clippy::needless_pass_by_value)]
    #[private]
    #[handle_result]
    #[result_serializer(borsh)]
    pub fn verify_callback_v2(
        &self,
        #[serializer(borsh)] proof_kind: ProofKind,
        #[serializer(borsh)] sign_payload_bytes: Vec<u8>,
        #[serializer(borsh)] chain_kind: ChainKind,
        #[callback_result] call_result: Result<
            VerifyForeignTransactionResponse,
            near_sdk::PromiseError,
        >,
    ) -> Result<ProverResultWithHeight, String> {
        Self::check_response_and_parse(proof_kind, &sign_payload_bytes, chain_kind, call_result)
            .map(|(result, block_height)| ProverResultWithHeight {
                result,
                block_height,
            })
    }

    /// Validates the request and starts its verification by MPC.
    fn start_mpc_verification(&self, input: &[u8]) -> (Promise, MpcVerifyProofArgs, ChainKind) {
        let args = MpcVerifyProofArgs::try_from_slice(input).near_expect(ProverError::ParseArgs);

        let sign_payload = ForeignTxSignPayload::try_from_slice(&args.sign_payload)
            .near_expect(ProverError::ParseArgs);

        let ForeignTxSignPayload::V1(ref payload_v1) = sign_payload;

        let chain_kind = Self::request_to_chain_kind(&payload_v1.request)
            .near_expect(ProverError::UnsupportedChain);

        let finality = self
            .finalities
            .get(&chain_kind)
            .near_expect(ProverError::UnsupportedChain);

        require!(
            Self::request_matches_finality(&payload_v1.request, finality),
            ProverError::FinalityMismatch.as_ref()
        );

        let request_args = Self::build_request_args(&sign_payload);

        let mpc_promise = ext_mpc_contract::ext(self.mpc_contract_id.clone())
            .with_static_gas(VERIFY_FOREIGN_TX_GAS)
            .with_attached_deposit(ONE_YOCTO)
            .verify_foreign_transaction(request_args);

        (mpc_promise, args, chain_kind)
    }

    /// Checks the MPC response against the payload and parses the event.
    /// Also returns the height of the block with the event, if the chain's
    /// extracted value has one.
    fn check_response_and_parse(
        proof_kind: ProofKind,
        sign_payload_bytes: &[u8],
        chain_kind: ChainKind,
        call_result: Result<VerifyForeignTransactionResponse, near_sdk::PromiseError>,
    ) -> Result<(ProverResult, Option<u64>), String> {
        let mpc_response = call_result.map_err(|_| ProverError::InvalidProof.to_string())?;

        let sign_payload = ForeignTxSignPayload::try_from_slice(sign_payload_bytes)
            .map_err(|_| ProverError::ParseArgs.to_string())?;

        let expected_hash = sign_payload
            .compute_msg_hash()
            .map_err(|_| ProverError::InvalidPayloadHash.to_string())?;

        if expected_hash != mpc_response.payload_hash {
            return Err(ProverError::InvalidPayloadHash.to_string());
        }

        let ForeignTxSignPayload::V1(ref payload_v1) = sign_payload;

        let result = match chain_kind {
            ChainKind::Strk => Self::parse_starknet_result(proof_kind, chain_kind, payload_v1),
            ChainKind::Aptos => Self::parse_aptos_result(proof_kind, payload_v1),
            _ => {
                let log_entry_data = Self::extract_evm_log(payload_v1)?;
                parse_evm_proof(proof_kind, chain_kind, log_entry_data)
            }
        }?;

        Ok((result, Self::extract_block_height(payload_v1)))
    }

    /// Height of the block with the event. The parsers above have already
    /// checked that the payload holds exactly one value of the expected type.
    /// Aptos events carry no block height, so it is `None` for them.
    fn extract_block_height(payload: &ForeignTxSignPayloadV1) -> Option<u64> {
        match payload.values.first()? {
            ExtractedValue::EvmExtractedValue(EvmExtractedValue::Log(evm_log)) => {
                Some(evm_log.block_number)
            }
            ExtractedValue::StarknetExtractedValue(StarknetExtractedValue::Log(starknet_log)) => {
                Some(starknet_log.block_number)
            }
            _ => None,
        }
    }

    fn build_request_args(
        sign_payload: &ForeignTxSignPayload,
    ) -> VerifyForeignTransactionRequestArgs {
        let ForeignTxSignPayload::V1(payload_v1) = sign_payload;

        // Lets the MPC contract reject a response for a different payload before it
        // reaches us. `verify_callback` still checks the hash independently.
        let expected_payload_hash = sign_payload
            .compute_msg_hash()
            .near_expect(ProverError::InvalidPayloadHash);

        VerifyForeignTransactionRequestArgs {
            request: payload_v1.request.clone(),
            domain_id: DomainId(FOREIGN_TX_DOMAIN_ID),
            payload_version: ForeignTxPayloadVersion::V1,
            expected_payload_hash: Some(expected_payload_hash),
        }
    }

    fn request_to_chain_kind(request: &ForeignChainRpcRequest) -> Option<ChainKind> {
        match request {
            ForeignChainRpcRequest::Abstract(_) => Some(ChainKind::Abs),
            ForeignChainRpcRequest::Ethereum(_) => Some(ChainKind::Eth),
            ForeignChainRpcRequest::Starknet(_) => Some(ChainKind::Strk),
            ForeignChainRpcRequest::Aptos(_) => Some(ChainKind::Aptos),
            ForeignChainRpcRequest::Avalanche(_) => Some(ChainKind::Avax),
            ForeignChainRpcRequest::Arbitrum(_) => Some(ChainKind::Arb),
            ForeignChainRpcRequest::Polygon(_) => Some(ChainKind::Pol),
            ForeignChainRpcRequest::HyperEvm(_) => Some(ChainKind::HyperEvm),
            ForeignChainRpcRequest::Base(_) => Some(ChainKind::Base),
            ForeignChainRpcRequest::Bnb(_) => Some(ChainKind::Bnb),
            _ => None,
        }
    }

    fn request_matches_finality(request: &ForeignChainRpcRequest, finality: &MpcFinality) -> bool {
        match (request, finality) {
            (
                ForeignChainRpcRequest::Ethereum(args)
                | ForeignChainRpcRequest::Abstract(args)
                | ForeignChainRpcRequest::Avalanche(args)
                | ForeignChainRpcRequest::Arbitrum(args)
                | ForeignChainRpcRequest::Polygon(args)
                | ForeignChainRpcRequest::HyperEvm(args)
                | ForeignChainRpcRequest::Base(args)
                | ForeignChainRpcRequest::Bnb(args),
                MpcFinality::Evm(finality),
            ) => args.finality == *finality,
            (ForeignChainRpcRequest::Starknet(args), MpcFinality::Starknet(finality)) => {
                args.finality == *finality
            }
            (ForeignChainRpcRequest::Aptos(args), MpcFinality::Aptos(finality)) => {
                args.finality == *finality
            }
            _ => false,
        }
    }

    fn extract_evm_log(payload: &ForeignTxSignPayloadV1) -> Result<Vec<u8>, String> {
        if payload.values.len() != 1 {
            return Err(ProverError::InvalidPayloadValuesLength.to_string());
        }

        let Some(ExtractedValue::EvmExtractedValue(EvmExtractedValue::Log(evm_log))) =
            payload.values.first()
        else {
            return Err(ProverError::InvalidProof.to_string());
        };

        evm_log_to_rlp(evm_log)
    }

    fn parse_starknet_result(
        kind: ProofKind,
        chain_kind: ChainKind,
        payload: &ForeignTxSignPayloadV1,
    ) -> Result<ProverResult, String> {
        if payload.values.len() != 1 {
            return Err(ProverError::InvalidPayloadValuesLength.to_string());
        }

        let Some(ExtractedValue::StarknetExtractedValue(StarknetExtractedValue::Log(starknet_log))) =
            payload.values.first()
        else {
            return Err(ProverError::InvalidProof.to_string());
        };

        let keys: Vec<[u8; 32]> = starknet_log.keys.iter().map(|k| k.0).collect();
        let data: Vec<[u8; 32]> = starknet_log.data.iter().map(|d| d.0).collect();

        parse_starknet_proof(kind, chain_kind, &starknet_log.from_address.0, &keys, &data)
    }

    fn parse_aptos_result(
        kind: ProofKind,
        payload: &ForeignTxSignPayloadV1,
    ) -> Result<ProverResult, String> {
        if payload.values.len() != 1 {
            return Err(ProverError::InvalidPayloadValuesLength.to_string());
        }

        let Some(ExtractedValue::AptosExtractedValue(AptosExtractedValue::Event(event))) =
            payload.values.first()
        else {
            return Err(ProverError::InvalidProof.to_string());
        };

        parse_aptos_proof(kind, ChainKind::Aptos, &event.type_tag, &event.data)
    }
}

fn evm_log_to_rlp(
    evm_log: &near_mpc_sdk::near_mpc_contract_interface::types::EvmLog,
) -> Result<Vec<u8>, String> {
    let address = Address::from_slice(&evm_log.address.0);

    let topics: Vec<B256> = evm_log
        .topics
        .iter()
        .map(|t| B256::from_slice(&t.0))
        .collect();

    let data_str = evm_log.data.strip_prefix("0x").unwrap_or(&evm_log.data);
    let data_bytes = hex::decode(data_str).map_err(|_| ProverError::InvalidProof.to_string())?;

    let log = Log::new_unchecked(address, topics, Bytes::from(data_bytes));

    let mut buf = Vec::new();
    log.encode(&mut buf);

    Ok(buf)
}
