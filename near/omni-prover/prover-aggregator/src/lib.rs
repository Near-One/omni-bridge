//! Prover aggregator: the bridge's prover for any number of chains. Routes a
//! proof to one of the provers of the proven event's chain. All but the last
//! prover of a chain are limited by the USD value of the transfers they
//! verified that the last (secure) prover has not confirmed yet. The limits are
//! nested: a transfer through a prover also uses the limits of all the provers
//! after it in its chain.

use std::collections::BTreeMap;

use borsh::BorshDeserialize;
use near_plugins::{access_control, access_control_any, AccessControlRole, AccessControllable};
use near_sdk::borsh::BorshSerialize;
use near_sdk::collections::{LookupMap, UnorderedMap};
use near_sdk::json_types::U128;
use near_sdk::serde::{Deserialize, Serialize};
use near_sdk::{
    env, ext_contract, near, require, AccountId, BorshStorageKey, CryptoHash, Gas, PanicOnDefault,
    Promise, PromiseError,
};
use omni_types::prover_args::AggregatorVerifyProofArgs;
use omni_types::prover_result::{InitTransferMessage, ProofMessage, ProverResult};
use omni_types::{ChainKind, OmniAddress, TransferId};

/// Minimum for the prover: the MPC prover itself attaches 15 + 7 Tgas.
/// The prover also gets all the gas left after this call.
const VERIFY_PROOF_GAS: Gas = Gas::from_tgas(25);
const VERIFY_PROOF_CALLBACK_GAS: Gas = Gas::from_tgas(10);

/// Prices: USD per smallest token unit × 10^30. USD values: USD × 10^6.
/// So `usd = amount * price / 10^24`.
const PRICE_SCALE: u128 = 1_000_000_000_000_000_000_000_000;

const DEFAULT_PENDING_TRANSFERS_LIMIT: u64 = 100;

#[derive(AccessControlRole, Deserialize, Serialize, Copy, Clone)]
#[serde(crate = "near_sdk::serde")]
pub enum Role {
    DAO,
    PriceOperator,
    /// Confirms transfers with the last prover, which releases their limits.
    TrustedRelayer,
    /// Releases limits without a proof.
    LimitReleaser,
}

#[derive(BorshSerialize, BorshStorageKey)]
#[borsh(crate = "near_sdk::borsh")]
enum StorageKey {
    TokenPrices,
    InFlightUsd,
    PendingTransfers,
}

#[ext_contract(ext_prover)]
pub trait Prover {
    fn verify_proof(&self, #[serializer(borsh)] input: Vec<u8>);
}

#[near(serializers = [borsh, json])]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProverConfig {
    pub account_id: AccountId,
    /// Max USD of unconfirmed transfers through this prover and all the
    /// provers before it in its chain, this transfer included. `None` only for
    /// the last prover.
    pub usd_limit: Option<U128>,
}

/// A transfer verified by a limited prover, not yet confirmed.
#[near(serializers = [borsh, json])]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingTransfer {
    pub chain_kind: ChainKind,
    pub prover_account_id: AccountId,
    pub usd: U128,
    /// So a different transfer with the same id (after a reorg) cannot
    /// confirm this one.
    pub message_hash: CryptoHash,
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
#[access_control(role_type(Role))]
pub struct ProverAggregator {
    pub bridge_account_id: AccountId,
    /// For each chain, fastest first.
    pub provers: BTreeMap<ChainKind, Vec<ProverConfig>>,
    pub token_prices: LookupMap<OmniAddress, u128>,
    /// USD of the pending transfers verified by each prover itself, per chain.
    pub in_flight_usd: LookupMap<(ChainKind, AccountId), u128>,
    pub pending_transfers: UnorderedMap<TransferId, PendingTransfer>,
}

#[near]
impl ProverAggregator {
    /// The caller becomes the super admin and gets the DAO role. Chains are
    /// added with `set_chain_provers`.
    #[init]
    #[must_use]
    pub fn init(bridge_account_id: AccountId) -> Self {
        let mut contract = Self {
            bridge_account_id,
            provers: BTreeMap::new(),
            token_prices: LookupMap::new(StorageKey::TokenPrices),
            in_flight_usd: LookupMap::new(StorageKey::InFlightUsd),
            pending_transfers: UnorderedMap::new(StorageKey::PendingTransfers),
        };

        contract.acl_init_super_admin(env::predecessor_account_id());
        contract.acl_grant_role(Role::DAO.into(), env::predecessor_account_id());
        contract
    }

    /// The prover's chain is checked in the callback, against the result.
    #[allow(clippy::needless_pass_by_value)]
    pub fn verify_proof(&self, #[serializer(borsh)] input: Vec<u8>) -> Promise {
        require!(
            env::predecessor_account_id() == self.bridge_account_id,
            "ERR_ONLY_BRIDGE"
        );

        let args = AggregatorVerifyProofArgs::try_from_slice(&input)
            .unwrap_or_else(|_| env::panic_str("ERR_PARSE_ARGS"));
        require!(
            self.provers
                .values()
                .flatten()
                .any(|prover| prover.account_id == args.prover_account_id),
            "ERR_UNKNOWN_PROVER"
        );

        ext_prover::ext(args.prover_account_id.clone())
            .with_static_gas(VERIFY_PROOF_GAS)
            .with_unused_gas_weight(1)
            .verify_proof(args.prover_args)
            .then(
                Self::ext(env::current_account_id())
                    .with_static_gas(VERIFY_PROOF_CALLBACK_GAS)
                    .with_unused_gas_weight(0)
                    .verify_proof_callback(args.prover_account_id),
            )
    }

    #[private]
    #[handle_result]
    #[result_serializer(borsh)]
    pub fn verify_proof_callback(
        &mut self,
        #[serializer(borsh)] prover_account_id: AccountId,
        #[callback_result]
        #[serializer(borsh)]
        call_result: Result<ProverResult, PromiseError>,
    ) -> Result<ProverResult, String> {
        let result = call_result.map_err(|_| "ERR_INNER_PROVER_FAILED".to_owned())?;

        let chain_kind = emitter_chain(&result);
        let provers = self
            .provers
            .get(&chain_kind)
            .ok_or("ERR_CHAIN_NOT_SUPPORTED")?;
        let index = provers
            .iter()
            .position(|prover| prover.account_id == prover_account_id)
            .ok_or("ERR_PROVER_NOT_FOR_CHAIN")?;
        if index == provers.len() - 1 {
            return Ok(result);
        }

        // Other proof kinds are rare: they wait for the last prover.
        let ProverResult::InitTransfer(transfer) = &result else {
            return Err("ERR_ONLY_INIT_TRANSFER_VIA_FAST_PROVER".to_owned());
        };

        let message_hash = message_hash(transfer);
        let transfer_id = transfer_id(transfer);
        if let Some(pending) = self.pending_transfers.get(&transfer_id) {
            // A retry: already counted.
            if pending.message_hash != message_hash {
                return Err("ERR_TRANSFER_MISMATCH".to_owned());
            }
            return Ok(result);
        }

        let usd = self
            .usd_value(&transfer.token, transfer.amount.0)
            .ok_or("ERR_TOKEN_HAS_NO_PRICE")?;
        if !self.fits(chain_kind, index, usd) {
            return Err("ERR_USD_LIMIT_EXCEEDED".to_owned());
        }

        let key = (chain_kind, prover_account_id);
        let in_flight = self.in_flight_usd.get(&key).unwrap_or(0);
        self.in_flight_usd
            .insert(&key, &in_flight.saturating_add(usd));
        self.pending_transfers.insert(
            &transfer_id,
            &PendingTransfer {
                chain_kind,
                prover_account_id: key.1,
                usd: U128(usd),
                message_hash,
            },
        );

        Ok(result)
    }

    /// Verifies a pending transfer with the last prover of `chain_kind` and
    /// releases its limit.
    #[access_control_any(roles(Role::TrustedRelayer))]
    pub fn confirm_transfer(
        &mut self,
        #[serializer(borsh)] chain_kind: ChainKind,
        #[serializer(borsh)] prover_args: Vec<u8>,
    ) -> Promise {
        let last_prover = self
            .provers
            .get(&chain_kind)
            .and_then(|provers| provers.last())
            .unwrap_or_else(|| env::panic_str("ERR_CHAIN_NOT_SUPPORTED"));

        ext_prover::ext(last_prover.account_id.clone())
            .with_static_gas(VERIFY_PROOF_GAS)
            .with_unused_gas_weight(1)
            .verify_proof(prover_args)
            .then(
                Self::ext(env::current_account_id())
                    .with_static_gas(VERIFY_PROOF_CALLBACK_GAS)
                    .with_unused_gas_weight(0)
                    .confirm_transfer_callback(chain_kind),
            )
    }

    #[private]
    #[handle_result]
    pub fn confirm_transfer_callback(
        &mut self,
        #[serializer(borsh)] chain_kind: ChainKind,
        #[callback_result]
        #[serializer(borsh)]
        call_result: Result<ProverResult, PromiseError>,
    ) -> Result<(), String> {
        let result = call_result.map_err(|_| "ERR_INNER_PROVER_FAILED".to_owned())?;
        // A prover may serve several chains, with a weaker finality for some.
        if emitter_chain(&result) != chain_kind {
            return Err("ERR_CHAIN_MISMATCH".to_owned());
        }
        let ProverResult::InitTransfer(transfer) = &result else {
            return Err("ERR_NOT_INIT_TRANSFER".to_owned());
        };

        let transfer_id = transfer_id(transfer);
        let pending = self
            .pending_transfers
            .get(&transfer_id)
            .ok_or("ERR_TRANSFER_NOT_PENDING")?;
        if pending.chain_kind != chain_kind || pending.message_hash != message_hash(transfer) {
            return Err("ERR_TRANSFER_MISMATCH".to_owned());
        }

        self.release(&transfer_id, &pending);
        Ok(())
    }

    /// Releases the limits without a proof, e.g. after a reorg. Unknown ids
    /// are skipped.
    #[access_control_any(roles(Role::DAO, Role::LimitReleaser))]
    pub fn release_transfers(&mut self, transfer_ids: Vec<TransferId>) {
        for transfer_id in transfer_ids {
            if let Some(pending) = self.pending_transfers.get(&transfer_id) {
                self.release(&transfer_id, &pending);
            }
        }
    }

    /// For the relayer: the first prover of the token's chain whose limits the
    /// transfer fits now, otherwise the last one.
    #[allow(clippy::needless_pass_by_value)]
    pub fn get_prover(&self, token: OmniAddress, amount: U128) -> AccountId {
        let chain_kind = token.get_chain();
        let provers = self
            .provers
            .get(&chain_kind)
            .unwrap_or_else(|| env::panic_str("ERR_CHAIN_NOT_SUPPORTED"));
        let usd = self.usd_value(&token, amount.0);
        let last = provers.len() - 1;

        let index = (0..last)
            .find(|&index| usd.is_some_and(|usd| self.fits(chain_kind, index, usd)))
            .unwrap_or(last);

        provers[index].account_id.clone()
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

    #[access_control_any(roles(Role::DAO))]
    pub fn set_chain_provers(&mut self, chain_kind: ChainKind, provers: Vec<ProverConfig>) {
        assert_valid_provers(&provers);
        self.provers.insert(chain_kind, provers);
    }

    #[access_control_any(roles(Role::DAO))]
    pub fn remove_chain_provers(&mut self, chain_kind: ChainKind) {
        self.provers.remove(&chain_kind);
    }

    #[access_control_any(roles(Role::DAO))]
    pub fn set_bridge_account_id(&mut self, bridge_account_id: AccountId) {
        self.bridge_account_id = bridge_account_id;
    }

    pub fn get_bridge_account_id(&self) -> AccountId {
        self.bridge_account_id.clone()
    }

    pub fn get_chain_provers(&self, chain_kind: ChainKind) -> Option<Vec<ProverConfig>> {
        self.provers.get(&chain_kind).cloned()
    }

    pub fn get_all_provers(&self) -> Vec<(ChainKind, Vec<ProverConfig>)> {
        self.provers
            .iter()
            .map(|(chain_kind, provers)| (*chain_kind, provers.clone()))
            .collect()
    }

    #[allow(clippy::needless_pass_by_value)]
    pub fn get_token_price(&self, token: OmniAddress) -> Option<U128> {
        self.token_prices.get(&token).map(U128)
    }

    /// USD of the pending transfers verified by this prover itself for this
    /// chain, without the provers before it.
    pub fn get_in_flight_usd(&self, chain_kind: ChainKind, prover_account_id: AccountId) -> U128 {
        U128(
            self.in_flight_usd
                .get(&(chain_kind, prover_account_id))
                .unwrap_or(0),
        )
    }

    #[allow(clippy::needless_pass_by_value)]
    pub fn get_pending_transfer(&self, transfer_id: TransferId) -> Option<PendingTransfer> {
        self.pending_transfers.get(&transfer_id)
    }

    pub fn get_pending_transfers_count(&self) -> u64 {
        self.pending_transfers.len()
    }

    /// A page of the pending transfers, `limit` 100 by default. Removing a
    /// transfer moves the last one into its place, so pages read between
    /// removals may skip or repeat a transfer.
    pub fn get_pending_transfers(
        &self,
        from_index: Option<u64>,
        limit: Option<u64>,
    ) -> Vec<(TransferId, PendingTransfer)> {
        let keys = self.pending_transfers.keys_as_vector();
        let values = self.pending_transfers.values_as_vector();
        let from = from_index.unwrap_or(0);
        let to = from
            .saturating_add(limit.unwrap_or(DEFAULT_PENDING_TRANSFERS_LIMIT))
            .min(keys.len());

        (from..to)
            .filter_map(|index| Some((keys.get(index)?, values.get(index)?)))
            .collect()
    }
}

impl ProverAggregator {
    fn usd_value(&self, token: &OmniAddress, amount: u128) -> Option<u128> {
        self.token_prices
            .get(token)
            .map(|price| usd_value(amount, price))
    }

    /// Whether `usd` more through the prover at `index` of `chain_kind` keeps
    /// every limited prover of the chain from `index` on within its limit.
    fn fits(&self, chain_kind: ChainKind, index: usize, usd: u128) -> bool {
        let Some(provers) = self.provers.get(&chain_kind) else {
            return false;
        };
        let limited = &provers[..provers.len() - 1];

        // Unconfirmed USD through the provers up to `current`.
        let mut in_flight: u128 = 0;
        for (current, prover) in limited.iter().enumerate() {
            let own = self
                .in_flight_usd
                .get(&(chain_kind, prover.account_id.clone()))
                .unwrap_or(0);
            in_flight = in_flight.saturating_add(own);
            let limit = prover.usd_limit.map_or(u128::MAX, |limit| limit.0);
            if current >= index && in_flight.saturating_add(usd) > limit {
                return false;
            }
        }
        true
    }

    fn release(&mut self, transfer_id: &TransferId, pending: &PendingTransfer) {
        let key = (pending.chain_kind, pending.prover_account_id.clone());
        let in_flight = self
            .in_flight_usd
            .get(&key)
            .unwrap_or(0)
            .saturating_sub(pending.usd.0);
        if in_flight == 0 {
            self.in_flight_usd.remove(&key);
        } else {
            self.in_flight_usd.insert(&key, &in_flight);
        }
        self.pending_transfers.remove(transfer_id);
    }
}

/// The chain of the proven event. The bridge checks it against the chain it
/// called the prover for.
fn emitter_chain(result: &ProverResult) -> ChainKind {
    match result {
        ProverResult::InitTransfer(message) => message.emitter_address(),
        ProverResult::FinTransfer(message) => message.emitter_address(),
        ProverResult::DeployToken(message) => message.emitter_address(),
        ProverResult::LogMetadata(message) => message.emitter_address(),
    }
    .get_chain()
}

fn transfer_id(transfer: &InitTransferMessage) -> TransferId {
    TransferId {
        origin_chain: transfer.sender.get_chain(),
        origin_nonce: transfer.origin_nonce,
    }
}

fn message_hash(transfer: &InitTransferMessage) -> CryptoHash {
    env::sha256_array(
        borsh::to_vec(transfer).unwrap_or_else(|_| env::panic_str("ERR_BORSH_SERIALIZE")),
    )
}

fn assert_valid_provers(provers: &[ProverConfig]) {
    let Some((last, limited)) = provers.split_last() else {
        env::panic_str("ERR_NO_PROVERS");
    };
    require!(
        last.usd_limit.is_none(),
        "ERR_LAST_PROVER_MUST_HAVE_NO_LIMIT"
    );

    // `in_flight_usd` is per account, so one account cannot be two provers.
    for (index, prover) in provers.iter().enumerate() {
        require!(
            !provers[..index]
                .iter()
                .any(|other| other.account_id == prover.account_id),
            "ERR_DUPLICATE_PROVER"
        );
    }

    let limits: Vec<u128> = limited
        .iter()
        .map(|prover| {
            prover
                .usd_limit
                .unwrap_or_else(|| env::panic_str("ERR_ONLY_LAST_PROVER_MAY_HAVE_NO_LIMIT"))
                .0
        })
        .collect();
    require!(
        limits.windows(2).all(|pair| pair[0] <= pair[1]),
        "ERR_LIMITS_MUST_NOT_DECREASE"
    );
}

/// Rounded up and saturated on overflow, so the check only gets stricter.
fn usd_value(amount: u128, price: u128) -> u128 {
    amount
        .checked_mul(price)
        .map_or(u128::MAX, |value| value.div_ceil(PRICE_SCALE))
}

#[cfg(test)]
mod tests {
    use near_sdk::json_types::U128;
    use near_sdk::test_utils::VMContextBuilder;
    use near_sdk::{testing_env, AccountId};
    use omni_types::prover_args::AggregatorVerifyProofArgs;
    use omni_types::prover_result::{InitTransferMessage, ProverResult};
    use omni_types::{ChainKind, Fee, OmniAddress, TransferId};

    use super::{assert_valid_provers, transfer_id, usd_value, ProverAggregator, ProverConfig};

    /// The USD value equals the amount.
    const PRICE_ONE_TO_ONE: u128 = 1_000_000_000_000_000_000_000_000;

    fn account(name: &str) -> AccountId {
        name.parse().unwrap()
    }

    fn prover(name: &str, usd_limit: Option<u128>) -> ProverConfig {
        ProverConfig {
            account_id: account(name),
            usd_limit: usd_limit.map(U128),
        }
    }

    fn address(chain: &str, last_digit: u8) -> OmniAddress {
        format!("{chain}:0x000000000000000000000000000000000000000{last_digit}")
            .parse()
            .unwrap()
    }

    fn token(chain: &str) -> OmniAddress {
        address(chain, 1)
    }

    /// Eth: provers `fast`, `safe`, `secure` with limits 100 and 200.
    /// Base: provers `fast`, `secure` with limit 50.
    /// The test account is the DAO.
    fn aggregator() -> ProverAggregator {
        testing_env!(VMContextBuilder::new().build());
        let mut aggregator = ProverAggregator::init(account("bridge"));
        aggregator.set_chain_provers(
            ChainKind::Eth,
            vec![
                prover("fast", Some(100)),
                prover("safe", Some(200)),
                prover("secure", None),
            ],
        );
        aggregator.set_chain_provers(
            ChainKind::Base,
            vec![prover("fast", Some(50)), prover("secure", None)],
        );
        aggregator
            .token_prices
            .insert(&token("eth"), &PRICE_ONE_TO_ONE);
        aggregator
            .token_prices
            .insert(&token("base"), &PRICE_ONE_TO_ONE);
        aggregator
    }

    fn message_on(chain: &str, origin_nonce: u64, amount: u128) -> InitTransferMessage {
        InitTransferMessage {
            origin_nonce,
            token: token(chain),
            amount: U128(amount),
            recipient: "near:alice.near".parse().unwrap(),
            fee: Fee::default(),
            sender: address(chain, 3),
            msg: String::new(),
            emitter_address: address(chain, 4),
        }
    }

    fn result_on(chain: &str, origin_nonce: u64, amount: u128) -> ProverResult {
        ProverResult::InitTransfer(message_on(chain, origin_nonce, amount))
    }

    fn result(origin_nonce: u64, amount: u128) -> ProverResult {
        result_on("eth", origin_nonce, amount)
    }

    fn id(origin_nonce: u64) -> TransferId {
        transfer_id(&message_on("eth", origin_nonce, 0))
    }

    fn verify_on(
        aggregator: &mut ProverAggregator,
        chain: &str,
        prover: &str,
        origin_nonce: u64,
        amount: u128,
    ) -> Result<ProverResult, String> {
        aggregator
            .verify_proof_callback(account(prover), Ok(result_on(chain, origin_nonce, amount)))
    }

    fn verify(
        aggregator: &mut ProverAggregator,
        prover: &str,
        origin_nonce: u64,
        amount: u128,
    ) -> Result<ProverResult, String> {
        verify_on(aggregator, "eth", prover, origin_nonce, amount)
    }

    fn in_flight(aggregator: &ProverAggregator, chain_kind: ChainKind, prover: &str) -> u128 {
        aggregator.get_in_flight_usd(chain_kind, account(prover)).0
    }

    #[test]
    #[should_panic(expected = "ERR_ONLY_BRIDGE")]
    fn verify_proof_from_other_than_the_bridge_panics() {
        let aggregator = aggregator();
        testing_env!(VMContextBuilder::new()
            .predecessor_account_id(account("relayer"))
            .build());
        let args = AggregatorVerifyProofArgs {
            prover_account_id: account("fast"),
            prover_args: vec![],
        };
        let _ = aggregator.verify_proof(borsh::to_vec(&args).unwrap());
    }

    #[test]
    #[should_panic(expected = "ERR_UNKNOWN_PROVER")]
    fn verify_proof_with_a_prover_of_no_chain_panics() {
        let aggregator = aggregator();
        testing_env!(VMContextBuilder::new()
            .predecessor_account_id(account("bridge"))
            .build());
        let args = AggregatorVerifyProofArgs {
            prover_account_id: account("stranger"),
            prover_args: vec![],
        };
        let _ = aggregator.verify_proof(borsh::to_vec(&args).unwrap());
    }

    #[test]
    fn callback_counts_a_transfer_only_once() {
        let mut aggregator = aggregator();
        assert!(verify(&mut aggregator, "fast", 1, 60).is_ok());
        // A retry passes and does not use the limit again, even via another prover.
        assert!(verify(&mut aggregator, "fast", 1, 60).is_ok());
        assert!(verify(&mut aggregator, "safe", 1, 60).is_ok());
        assert_eq!(in_flight(&aggregator, ChainKind::Eth, "fast"), 60);
        assert_eq!(in_flight(&aggregator, ChainKind::Eth, "safe"), 0);
    }

    #[test]
    fn callback_rejects_another_transfer_with_a_pending_id() {
        let mut aggregator = aggregator();
        assert!(verify(&mut aggregator, "fast", 1, 60).is_ok());
        assert_eq!(
            verify(&mut aggregator, "fast", 1, 61).unwrap_err(),
            "ERR_TRANSFER_MISMATCH"
        );
    }

    #[test]
    fn callback_over_the_limit_fails() {
        let mut aggregator = aggregator();
        assert_eq!(
            verify(&mut aggregator, "fast", 1, 101).unwrap_err(),
            "ERR_USD_LIMIT_EXCEEDED"
        );
        assert!(verify(&mut aggregator, "fast", 1, 100).is_ok());
        assert_eq!(
            verify(&mut aggregator, "fast", 2, 1).unwrap_err(),
            "ERR_USD_LIMIT_EXCEEDED"
        );
    }

    #[test]
    fn limits_are_nested() {
        let mut aggregator = aggregator();
        // 60 via `fast` uses 60 of `safe` too.
        assert!(verify(&mut aggregator, "fast", 1, 60).is_ok());
        assert_eq!(
            verify(&mut aggregator, "safe", 2, 141).unwrap_err(),
            "ERR_USD_LIMIT_EXCEEDED"
        );
        assert!(verify(&mut aggregator, "safe", 2, 130).is_ok());
        // `fast` has 40 left, but `safe` only 10.
        assert_eq!(
            verify(&mut aggregator, "fast", 3, 11).unwrap_err(),
            "ERR_USD_LIMIT_EXCEEDED"
        );
        assert!(verify(&mut aggregator, "fast", 3, 10).is_ok());
    }

    #[test]
    fn limits_are_per_chain() {
        let mut aggregator = aggregator();
        // `fast` serves both chains: Eth use does not count for Base.
        assert!(verify(&mut aggregator, "fast", 1, 100).is_ok());
        assert!(verify_on(&mut aggregator, "base", "fast", 1, 50).is_ok());
        assert_eq!(in_flight(&aggregator, ChainKind::Eth, "fast"), 100);
        assert_eq!(in_flight(&aggregator, ChainKind::Base, "fast"), 50);
        assert_eq!(
            verify_on(&mut aggregator, "base", "fast", 2, 1).unwrap_err(),
            "ERR_USD_LIMIT_EXCEEDED"
        );
    }

    #[test]
    fn callback_with_a_prover_of_another_chain_fails() {
        let mut aggregator = aggregator();
        // `safe` is an Eth prover only.
        assert_eq!(
            verify_on(&mut aggregator, "base", "safe", 1, 1).unwrap_err(),
            "ERR_PROVER_NOT_FOR_CHAIN"
        );
    }

    #[test]
    fn callback_for_a_chain_without_provers_fails() {
        let mut aggregator = aggregator();
        assert_eq!(
            verify_on(&mut aggregator, "arb", "fast", 1, 1).unwrap_err(),
            "ERR_CHAIN_NOT_SUPPORTED"
        );
    }

    #[test]
    fn the_last_prover_is_not_limited_and_counts_nothing() {
        let mut aggregator = aggregator();
        aggregator.token_prices.remove(&token("eth"));
        assert!(verify(&mut aggregator, "secure", 1, u128::MAX).is_ok());
        assert_eq!(aggregator.get_pending_transfer(id(1)), None);
    }

    #[test]
    fn callback_needs_a_token_price_for_a_limited_prover() {
        let mut aggregator = aggregator();
        aggregator.token_prices.remove(&token("eth"));
        assert_eq!(
            verify(&mut aggregator, "fast", 1, 1).unwrap_err(),
            "ERR_TOKEN_HAS_NO_PRICE"
        );
    }

    #[test]
    fn confirm_releases_the_limit() {
        let mut aggregator = aggregator();
        assert!(verify(&mut aggregator, "fast", 1, 60).is_ok());
        assert!(verify(&mut aggregator, "fast", 2, 40).is_ok());

        assert!(aggregator
            .confirm_transfer_callback(ChainKind::Eth, Ok(result(1, 60)))
            .is_ok());
        assert_eq!(in_flight(&aggregator, ChainKind::Eth, "fast"), 40);
        assert_eq!(aggregator.get_pending_transfer(id(1)), None);
        assert!(verify(&mut aggregator, "fast", 3, 60).is_ok());
    }

    #[test]
    fn confirm_fails_for_a_result_of_another_chain() {
        let mut aggregator = aggregator();
        assert!(verify_on(&mut aggregator, "base", "fast", 1, 10).is_ok());
        assert_eq!(
            aggregator
                .confirm_transfer_callback(ChainKind::Eth, Ok(result_on("base", 1, 10)))
                .unwrap_err(),
            "ERR_CHAIN_MISMATCH"
        );
    }

    #[test]
    fn confirm_fails_for_another_transfer_with_the_same_id() {
        let mut aggregator = aggregator();
        assert!(verify(&mut aggregator, "fast", 1, 60).is_ok());
        assert_eq!(
            aggregator
                .confirm_transfer_callback(ChainKind::Eth, Ok(result(1, 1)))
                .unwrap_err(),
            "ERR_TRANSFER_MISMATCH"
        );
        assert_eq!(in_flight(&aggregator, ChainKind::Eth, "fast"), 60);
    }

    #[test]
    fn confirm_fails_for_a_transfer_that_is_not_pending() {
        let mut aggregator = aggregator();
        assert_eq!(
            aggregator
                .confirm_transfer_callback(ChainKind::Eth, Ok(result(1, 60)))
                .unwrap_err(),
            "ERR_TRANSFER_NOT_PENDING"
        );
    }

    #[test]
    #[should_panic(expected = "Insufficient permissions")]
    fn confirm_transfer_needs_the_trusted_relayer_role() {
        let mut aggregator = aggregator();
        let _ = aggregator.confirm_transfer(ChainKind::Eth, vec![]);
    }

    #[test]
    fn get_pending_transfers_pages_through_all() {
        let mut aggregator = aggregator();
        assert!(verify(&mut aggregator, "fast", 1, 10).is_ok());
        assert!(verify(&mut aggregator, "fast", 2, 20).is_ok());
        assert!(verify_on(&mut aggregator, "base", "fast", 3, 30).is_ok());
        assert_eq!(aggregator.get_pending_transfers_count(), 3);

        let all = aggregator.get_pending_transfers(None, None);
        assert_eq!(
            all.iter()
                .map(|(_, pending)| pending.usd.0)
                .collect::<Vec<_>>(),
            vec![10, 20, 30]
        );
        assert_eq!(all[2].1.chain_kind, ChainKind::Base);

        let page = aggregator.get_pending_transfers(Some(1), Some(1));
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].0, id(2));
        assert!(aggregator.get_pending_transfers(Some(5), None).is_empty());

        aggregator.release_transfers(vec![id(1)]);
        assert_eq!(aggregator.get_pending_transfers_count(), 2);
        assert_eq!(aggregator.get_pending_transfers(None, None).len(), 2);
    }

    #[test]
    fn release_transfers_releases_without_a_proof() {
        let mut aggregator = aggregator();
        assert!(verify(&mut aggregator, "fast", 1, 60).is_ok());
        assert!(verify(&mut aggregator, "safe", 2, 100).is_ok());

        // The test account is the DAO. Unknown ids are skipped.
        aggregator.release_transfers(vec![id(1), id(2), id(3)]);

        assert_eq!(in_flight(&aggregator, ChainKind::Eth, "fast"), 0);
        assert_eq!(in_flight(&aggregator, ChainKind::Eth, "safe"), 0);
        assert_eq!(aggregator.get_pending_transfer(id(1)), None);
    }

    #[test]
    #[should_panic(expected = "Insufficient permissions")]
    fn release_transfers_needs_a_role() {
        let mut aggregator = aggregator();
        testing_env!(VMContextBuilder::new()
            .predecessor_account_id(account("stranger"))
            .build());
        aggregator.release_transfers(vec![id(1)]);
    }

    #[test]
    fn get_prover_picks_the_first_prover_whose_limits_fit() {
        let mut aggregator = aggregator();
        let eth = token("eth");
        assert_eq!(
            aggregator.get_prover(eth.clone(), U128(100)),
            account("fast")
        );

        assert!(verify(&mut aggregator, "fast", 1, 80).is_ok());
        assert_eq!(
            aggregator.get_prover(eth.clone(), U128(20)),
            account("fast")
        );
        assert_eq!(
            aggregator.get_prover(eth.clone(), U128(21)),
            account("safe")
        );
        assert_eq!(
            aggregator.get_prover(eth.clone(), U128(120)),
            account("safe")
        );
        assert_eq!(aggregator.get_prover(eth, U128(121)), account("secure"));
    }

    #[test]
    fn get_prover_uses_the_token_chain() {
        let aggregator = aggregator();
        assert_eq!(
            aggregator.get_prover(token("base"), U128(50)),
            account("fast")
        );
        assert_eq!(
            aggregator.get_prover(token("base"), U128(51)),
            account("secure")
        );
    }

    #[test]
    fn get_prover_gives_the_last_prover_to_a_token_without_price() {
        let aggregator = aggregator();
        assert_eq!(
            aggregator.get_prover(address("eth", 2), U128(1)),
            account("secure")
        );
    }

    #[test]
    #[should_panic(expected = "ERR_CHAIN_NOT_SUPPORTED")]
    fn get_prover_for_a_chain_without_provers_panics() {
        let aggregator = aggregator();
        let _ = aggregator.get_prover(token("arb"), U128(1));
    }

    #[test]
    fn set_and_remove_chain_provers() {
        let mut aggregator = aggregator();
        aggregator.set_chain_provers(ChainKind::Arb, vec![prover("secure", None)]);
        assert_eq!(
            aggregator.get_chain_provers(ChainKind::Arb),
            Some(vec![prover("secure", None)])
        );
        assert_eq!(aggregator.get_all_provers().len(), 3);

        aggregator.remove_chain_provers(ChainKind::Arb);
        assert_eq!(aggregator.get_chain_provers(ChainKind::Arb), None);
    }

    #[test]
    fn set_token_prices_sets_and_removes_many_at_once() {
        let mut aggregator = aggregator();
        let other_token = address("eth", 2);

        aggregator.set_token_prices(vec![
            (token("eth"), None),
            (other_token.clone(), Some(U128(5))),
        ]);

        assert_eq!(aggregator.get_token_price(token("eth")), None);
        assert_eq!(aggregator.get_token_price(other_token), Some(U128(5)));
    }

    #[test]
    fn single_prover_needs_no_limits() {
        assert_valid_provers(&[prover("secure", None)]);
    }

    #[test]
    #[should_panic(expected = "ERR_NO_PROVERS")]
    fn empty_provers_panic() {
        assert_valid_provers(&[]);
    }

    #[test]
    #[should_panic(expected = "ERR_LAST_PROVER_MUST_HAVE_NO_LIMIT")]
    fn a_limit_for_the_last_prover_panics() {
        assert_valid_provers(&[prover("fast", Some(100)), prover("secure", Some(200))]);
    }

    #[test]
    #[should_panic(expected = "ERR_ONLY_LAST_PROVER_MAY_HAVE_NO_LIMIT")]
    fn no_limit_before_the_last_prover_panics() {
        assert_valid_provers(&[prover("fast", None), prover("secure", None)]);
    }

    #[test]
    #[should_panic(expected = "ERR_LIMITS_MUST_NOT_DECREASE")]
    fn decreasing_limits_panic() {
        assert_valid_provers(&[
            prover("fast", Some(200)),
            prover("safe", Some(100)),
            prover("secure", None),
        ]);
    }

    #[test]
    #[should_panic(expected = "ERR_DUPLICATE_PROVER")]
    fn duplicate_provers_panic() {
        assert_valid_provers(&[
            prover("fast", Some(100)),
            prover("fast", Some(200)),
            prover("secure", None),
        ]);
    }

    #[test]
    fn usd_value_for_tokens_with_different_decimals() {
        // USDC, 6 decimals, $1: price = 10^-6 * 10^30.
        assert_eq!(usd_value(1_000_000, 10u128.pow(24)), 1_000_000);
        // ETH, 18 decimals, $3000: price = 3 * 10^-15 * 10^30.
        assert_eq!(usd_value(10u128.pow(18), 3 * 10u128.pow(15)), 3_000_000_000);
        // NEAR, 24 decimals, $3: price = 3 * 10^-24 * 10^30.
        assert_eq!(usd_value(10u128.pow(24), 3_000_000), 3_000_000);
    }

    #[test]
    fn usd_value_rounds_up() {
        assert_eq!(usd_value(1, 1), 1);
    }

    #[test]
    fn usd_value_saturates_on_overflow() {
        assert_eq!(usd_value(u128::MAX, 2), u128::MAX);
    }
}
