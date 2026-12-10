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
use near_plugins::{access_control, access_control_any, AccessControlRole, AccessControllable};
use near_sdk::collections::{LookupMap, LookupSet};
use near_sdk::serde::{Deserialize, Serialize};
use near_sdk::{
    borsh::BorshSerialize, env, ext_contract, json_types::U128, near, require, AccountId,
    BorshStorageKey, Gas, NearToken, PanicOnDefault, Promise,
};
use omni_types::{
    aptos::events::parse_aptos_proof,
    errors::ProverError,
    evm::events::parse_evm_proof,
    mpc_types::MpcFinality,
    prover_args::MpcVerifyProofArgs,
    prover_result::{ProofKind, ProverResult},
    starknet::events::parse_starknet_proof,
    ChainKind, OmniAddress, TransferId,
};
use omni_utils::near_expect::NearExpect;

mod ring;
#[cfg(test)]
mod tests;

use ring::BatchAmountRing;

const FOREIGN_TX_DOMAIN_ID: u64 = 3;

const VERIFY_FOREIGN_TX_GAS: Gas = Gas::from_tgas(15);
const VERIFY_CALLBACK_GAS: Gas = Gas::from_tgas(7);
const ONE_YOCTO: NearToken = NearToken::from_yoctonear(1);

/// Prices: USD per smallest token unit × 10^30. USD values: USD × 10^6.
/// So `usd = amount * price / 10^24`.
const PRICE_SCALE: u128 = 1_000_000_000_000_000_000_000_000;

#[ext_contract(ext_mpc_contract)]
pub trait MpcContract {
    fn verify_foreign_transaction(&mut self, request: VerifyForeignTransactionRequestArgs);
}

#[derive(AccessControlRole, Deserialize, Serialize, Copy, Clone)]
#[serde(crate = "near_sdk::serde")]
pub enum Role {
    DAO,
    PriceOperator,
}

#[derive(BorshSerialize, BorshStorageKey)]
#[borsh(crate = "near_sdk::borsh")]
enum StorageKey {
    TokenPrices,
    CountedTransfers,
}

/// A weaker finality, allowed while the USD volume stays within `usd_limit`.
#[near(serializers = [borsh, json])]
#[derive(Clone, Debug, PartialEq)]
pub struct FastFinality {
    pub finality: MpcFinality,
    pub usd_limit: U128,
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
#[access_control(role_type(Role))]
pub struct MpcOmniProver {
    pub mpc_contract_id: AccountId,
    /// The most secure finality per chain: no volume limit.
    pub finalities: HashMap<ChainKind, MpcFinality>,
    /// Fastest first.
    pub fast_finalities: HashMap<ChainKind, Vec<FastFinality>>,
    /// USD volume through fast finalities, per chain: heights of different chains do not compare.
    pub usd_volume: HashMap<ChainKind, BatchAmountRing>,
    pub token_prices: LookupMap<OmniAddress, u128>,
    /// Transfers already in `usd_volume`, so a retry is not counted twice.
    pub counted_transfers: LookupSet<TransferId>,
}

#[near]
impl MpcOmniProver {
    /// The prover account becomes the super admin and gets the DAO role.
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

        let mut contract = Self {
            mpc_contract_id,
            finalities,
            fast_finalities: HashMap::new(),
            usd_volume: HashMap::new(),
            token_prices: LookupMap::new(StorageKey::TokenPrices),
            counted_transfers: LookupSet::new(StorageKey::CountedTransfers),
        };
        contract.acl_init_super_admin(env::predecessor_account_id());
        contract.acl_grant_role(Role::DAO.into(), env::predecessor_account_id());
        contract
    }

    pub fn get_finalities(&self) -> Vec<(&ChainKind, &MpcFinality)> {
        self.finalities.iter().collect()
    }

    #[private]
    pub fn set_finality(&mut self, chain_kind: ChainKind, finality: MpcFinality) {
        self.finalities.insert(chain_kind, finality);
    }

    pub fn get_fast_finalities(&self, chain_kind: ChainKind) -> Vec<FastFinality> {
        self.fast_finalities
            .get(&chain_kind)
            .cloned()
            .unwrap_or_default()
    }

    #[access_control_any(roles(Role::DAO))]
    pub fn set_fast_finalities(
        &mut self,
        chain_kind: ChainKind,
        fast_finalities: Vec<FastFinality>,
    ) {
        require!(
            fast_finalities
                .windows(2)
                .all(|pair| pair[0].usd_limit.0 <= pair[1].usd_limit.0),
            "ERR_LIMITS_MUST_NOT_DECREASE"
        );
        self.fast_finalities.insert(chain_kind, fast_finalities);
    }

    /// `window_blocks`: blocks the source chain needs for the most secure finality.
    /// Resets the volume recorded for the chain.
    #[access_control_any(roles(Role::DAO))]
    pub fn set_volume_window(
        &mut self,
        chain_kind: ChainKind,
        batch_size: u64,
        window_blocks: u64,
    ) {
        let capacity = BatchAmountRing::capacity_for(batch_size, window_blocks);
        self.usd_volume
            .insert(chain_kind, BatchAmountRing::new(batch_size, capacity));
    }

    /// `None` removes the price.
    #[access_control_any(roles(Role::DAO, Role::PriceOperator))]
    pub fn set_token_prices(&mut self, prices: Vec<(OmniAddress, Option<U128>)>) {
        for (token, price) in prices {
            match price {
                Some(price) => self.token_prices.insert(&token, &price.0),
                None => self.token_prices.remove(&token),
            };
        }
    }

    #[allow(clippy::needless_pass_by_value)]
    pub fn get_token_price(&self, token: OmniAddress) -> Option<U128> {
        self.token_prices.get(&token).map(U128)
    }

    /// The finality the relayer should request from MPC for this transfer.
    #[allow(clippy::needless_pass_by_value)]
    pub fn get_finality(&self, token: OmniAddress, amount: U128, block_height: u64) -> MpcFinality {
        let chain_kind = token.get_chain();
        if let Some(usd) = self.usd_value(&token, amount.0) {
            for fast in self.fast_finalities.get(&chain_kind).into_iter().flatten() {
                if self.volume_window_satisfied(chain_kind, block_height, usd, fast.usd_limit.0) {
                    return fast.finality.clone();
                }
            }
        }
        self.finalities
            .get(&chain_kind)
            .near_expect(ProverError::UnsupportedChain)
            .clone()
    }

    #[allow(clippy::needless_pass_by_value)]
    pub fn verify_proof(&self, #[serializer(borsh)] input: Vec<u8>) -> Promise {
        let args = MpcVerifyProofArgs::try_from_slice(&input).near_expect(ProverError::ParseArgs);

        let sign_payload = ForeignTxSignPayload::try_from_slice(&args.sign_payload)
            .near_expect(ProverError::ParseArgs);

        let ForeignTxSignPayload::V1(ref payload_v1) = sign_payload;

        let chain_kind = Self::request_to_chain_kind(&payload_v1.request)
            .near_expect(ProverError::UnsupportedChain);

        let usd_limit = self.usd_limit_for_request(chain_kind, &payload_v1.request);

        let request_args = Self::build_request_args(&sign_payload);

        ext_mpc_contract::ext(self.mpc_contract_id.clone())
            .with_static_gas(VERIFY_FOREIGN_TX_GAS)
            .with_attached_deposit(ONE_YOCTO)
            .verify_foreign_transaction(request_args)
            .then(
                Self::ext(near_sdk::env::current_account_id())
                    .with_static_gas(VERIFY_CALLBACK_GAS)
                    .verify_callback(args.proof_kind, args.sign_payload, chain_kind, usd_limit),
            )
    }

    #[allow(clippy::needless_pass_by_value)]
    #[private]
    #[handle_result]
    #[result_serializer(borsh)]
    pub fn verify_callback(
        &mut self,
        #[serializer(borsh)] proof_kind: ProofKind,
        #[serializer(borsh)] sign_payload_bytes: Vec<u8>,
        #[serializer(borsh)] chain_kind: ChainKind,
        #[serializer(borsh)] usd_limit: Option<u128>,
        #[callback_result] call_result: Result<
            VerifyForeignTransactionResponse,
            near_sdk::PromiseError,
        >,
    ) -> Result<ProverResult, String> {
        let mpc_response = call_result.map_err(|_| ProverError::InvalidProof.to_string())?;

        let sign_payload = ForeignTxSignPayload::try_from_slice(&sign_payload_bytes)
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

        if let Some(usd_limit) = usd_limit {
            let block_height =
                Self::extract_block_height(payload_v1).ok_or("ERR_NO_BLOCK_HEIGHT")?;
            self.count_fast_transfer(chain_kind, block_height, &result, usd_limit)?;
        }

        Ok(result)
    }

    pub(crate) fn count_fast_transfer(
        &mut self,
        chain_kind: ChainKind,
        block_height: u64,
        result: &ProverResult,
        usd_limit: u128,
    ) -> Result<(), String> {
        // Other proof kinds are rare: they wait for the most secure finality.
        let ProverResult::InitTransfer(transfer) = result else {
            return Err("ERR_ONLY_INIT_TRANSFER_VIA_FAST_FINALITY".to_string());
        };
        let usd = self
            .usd_value(&transfer.token, transfer.amount.0)
            .ok_or("ERR_TOKEN_HAS_NO_PRICE")?;
        let transfer_id = TransferId {
            origin_chain: transfer.sender.get_chain(),
            origin_nonce: transfer.origin_nonce,
        };
        if self.counted_transfers.insert(&transfer_id) {
            self.bump_and_check_volume(chain_kind, block_height, usd, usd_limit);
        }
        Ok(())
    }

    fn usd_value(&self, token: &OmniAddress, amount: u128) -> Option<u128> {
        self.token_prices
            .get(token)
            .map(|price| usd_value(amount, price))
    }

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

    /// `None` for the most secure finality, the USD limit for a fast one.
    fn usd_limit_for_request(
        &self,
        chain_kind: ChainKind,
        request: &ForeignChainRpcRequest,
    ) -> Option<u128> {
        let finality = self
            .finalities
            .get(&chain_kind)
            .near_expect(ProverError::UnsupportedChain);
        if Self::request_matches_finality(request, finality) {
            return None;
        }

        let fast = self.fast_finalities.get(&chain_kind).and_then(|fast| {
            fast.iter()
                .find(|fast| Self::request_matches_finality(request, &fast.finality))
        });
        require!(fast.is_some(), ProverError::FinalityMismatch.as_ref());
        fast.map(|fast| fast.usd_limit.0)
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

/// Rounded up and saturated on overflow, so the check only gets stricter.
pub(crate) fn usd_value(amount: u128, price: u128) -> u128 {
    amount
        .checked_mul(price)
        .map_or(u128::MAX, |value| value.div_ceil(PRICE_SCALE))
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
