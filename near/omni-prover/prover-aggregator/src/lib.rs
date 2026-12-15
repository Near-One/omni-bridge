//! Prover aggregator: the bridge's prover for a chain. Routes a proof to one of
//! `provers`. All but the last are limited by the USD value of the transfers
//! they verified that the last (secure) prover has not confirmed yet. The
//! limits are nested: a transfer through a prover also uses the limits of all
//! the provers after it.

use borsh::BorshDeserialize;
use near_plugins::{access_control, access_control_any, AccessControlRole, AccessControllable};
use near_sdk::borsh::BorshSerialize;
use near_sdk::collections::LookupMap;
use near_sdk::json_types::U128;
use near_sdk::serde::{Deserialize, Serialize};
use near_sdk::{
    env, ext_contract, near, require, AccountId, BorshStorageKey, CryptoHash, Gas, PanicOnDefault,
    Promise, PromiseError,
};
use omni_types::prover_args::AggregatorVerifyProofArgs;
use omni_types::prover_result::{InitTransferMessage, ProverResult};
use omni_types::{OmniAddress, TransferId};

/// Minimum for the prover: the MPC prover itself attaches 15 + 7 Tgas.
/// The prover also gets all the gas left after this call.
const VERIFY_PROOF_GAS: Gas = Gas::from_tgas(25);
const VERIFY_PROOF_CALLBACK_GAS: Gas = Gas::from_tgas(10);

/// Prices: USD per smallest token unit × 10^30. USD values: USD × 10^6.
/// So `usd = amount * price / 10^24`.
const PRICE_SCALE: u128 = 1_000_000_000_000_000_000_000_000;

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
    /// provers before it, this transfer included. `None` only for the last
    /// prover.
    pub usd_limit: Option<U128>,
}

/// A transfer verified by a limited prover, not yet confirmed.
#[near(serializers = [borsh, json])]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingTransfer {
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
    /// Fastest first.
    pub provers: Vec<ProverConfig>,
    pub token_prices: LookupMap<OmniAddress, u128>,
    /// USD of the pending transfers verified by each prover itself.
    pub in_flight_usd: LookupMap<AccountId, u128>,
    pub pending_transfers: LookupMap<TransferId, PendingTransfer>,
}

#[near]
impl ProverAggregator {
    /// The caller becomes the super admin and gets the DAO role.
    #[init]
    #[must_use]
    pub fn init(bridge_account_id: AccountId, provers: Vec<ProverConfig>) -> Self {
        assert_valid_provers(&provers);

        let mut contract = Self {
            bridge_account_id,
            provers,
            token_prices: LookupMap::new(StorageKey::TokenPrices),
            in_flight_usd: LookupMap::new(StorageKey::InFlightUsd),
            pending_transfers: LookupMap::new(StorageKey::PendingTransfers),
        };

        contract.acl_init_super_admin(env::predecessor_account_id());
        contract.acl_grant_role(Role::DAO.into(), env::predecessor_account_id());
        contract
    }

    #[allow(clippy::needless_pass_by_value)]
    pub fn verify_proof(&self, #[serializer(borsh)] input: Vec<u8>) -> Promise {
        require!(
            env::predecessor_account_id() == self.bridge_account_id,
            "ERR_ONLY_BRIDGE"
        );

        let args = AggregatorVerifyProofArgs::try_from_slice(&input)
            .unwrap_or_else(|_| env::panic_str("ERR_PARSE_ARGS"));
        require!(
            self.prover_index(&args.prover_account_id).is_some(),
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

        let index = self
            .prover_index(&prover_account_id)
            .ok_or("ERR_UNKNOWN_PROVER")?;
        if index == self.provers.len() - 1 {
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
        if !self.fits(index, usd) {
            return Err("ERR_USD_LIMIT_EXCEEDED".to_owned());
        }

        let in_flight = self.in_flight_usd(&prover_account_id);
        self.in_flight_usd
            .insert(&prover_account_id, &in_flight.saturating_add(usd));
        self.pending_transfers.insert(
            &transfer_id,
            &PendingTransfer {
                prover_account_id,
                usd: U128(usd),
                message_hash,
            },
        );

        Ok(result)
    }

    /// Verifies a pending transfer with the last prover and releases its limit.
    #[access_control_any(roles(Role::TrustedRelayer))]
    pub fn confirm_transfer(&mut self, #[serializer(borsh)] input: Vec<u8>) -> Promise {
        let last_prover = self
            .provers
            .last()
            .unwrap_or_else(|| env::panic_str("ERR_NO_PROVERS"));

        ext_prover::ext(last_prover.account_id.clone())
            .with_static_gas(VERIFY_PROOF_GAS)
            .with_unused_gas_weight(1)
            .verify_proof(input)
            .then(
                Self::ext(env::current_account_id())
                    .with_static_gas(VERIFY_PROOF_CALLBACK_GAS)
                    .with_unused_gas_weight(0)
                    .confirm_transfer_callback(),
            )
    }

    #[private]
    #[handle_result]
    pub fn confirm_transfer_callback(
        &mut self,
        #[callback_result]
        #[serializer(borsh)]
        call_result: Result<ProverResult, PromiseError>,
    ) -> Result<(), String> {
        let result = call_result.map_err(|_| "ERR_INNER_PROVER_FAILED".to_owned())?;
        let ProverResult::InitTransfer(transfer) = &result else {
            return Err("ERR_NOT_INIT_TRANSFER".to_owned());
        };

        let transfer_id = transfer_id(transfer);
        let pending = self
            .pending_transfers
            .get(&transfer_id)
            .ok_or("ERR_TRANSFER_NOT_PENDING")?;
        if pending.message_hash != message_hash(transfer) {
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

    /// For the relayer: the first prover whose limits the transfer fits now,
    /// otherwise the last one.
    #[allow(clippy::needless_pass_by_value)]
    pub fn get_prover(&self, token: OmniAddress, amount: U128) -> AccountId {
        let usd = self.usd_value(&token, amount.0);
        let last = self.provers.len() - 1;

        let index = (0..last)
            .find(|&index| usd.is_some_and(|usd| self.fits(index, usd)))
            .unwrap_or(last);

        self.provers[index].account_id.clone()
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
    pub fn set_provers(&mut self, provers: Vec<ProverConfig>) {
        assert_valid_provers(&provers);
        self.provers = provers;
    }

    #[access_control_any(roles(Role::DAO))]
    pub fn set_bridge_account_id(&mut self, bridge_account_id: AccountId) {
        self.bridge_account_id = bridge_account_id;
    }

    pub fn get_bridge_account_id(&self) -> AccountId {
        self.bridge_account_id.clone()
    }

    pub fn get_provers(&self) -> Vec<ProverConfig> {
        self.provers.clone()
    }

    #[allow(clippy::needless_pass_by_value)]
    pub fn get_token_price(&self, token: OmniAddress) -> Option<U128> {
        self.token_prices.get(&token).map(U128)
    }

    /// USD of the pending transfers verified by this prover itself, without
    /// the provers before it.
    #[allow(clippy::needless_pass_by_value)]
    pub fn get_in_flight_usd(&self, prover_account_id: AccountId) -> U128 {
        U128(self.in_flight_usd(&prover_account_id))
    }

    #[allow(clippy::needless_pass_by_value)]
    pub fn get_pending_transfer(&self, transfer_id: TransferId) -> Option<PendingTransfer> {
        self.pending_transfers.get(&transfer_id)
    }
}

impl ProverAggregator {
    fn usd_value(&self, token: &OmniAddress, amount: u128) -> Option<u128> {
        self.token_prices
            .get(token)
            .map(|price| usd_value(amount, price))
    }

    fn prover_index(&self, account_id: &AccountId) -> Option<usize> {
        self.provers
            .iter()
            .position(|prover| &prover.account_id == account_id)
    }

    fn in_flight_usd(&self, account_id: &AccountId) -> u128 {
        self.in_flight_usd.get(account_id).unwrap_or(0)
    }

    /// Whether `usd` more through the prover at `index` keeps every limited
    /// prover from `index` on within its limit.
    fn fits(&self, index: usize, usd: u128) -> bool {
        let limited = &self.provers[..self.provers.len() - 1];

        // Unconfirmed USD through the provers up to `current`.
        let mut in_flight: u128 = 0;
        for (current, prover) in limited.iter().enumerate() {
            in_flight = in_flight.saturating_add(self.in_flight_usd(&prover.account_id));
            let limit = prover.usd_limit.map_or(u128::MAX, |limit| limit.0);
            if current >= index && in_flight.saturating_add(usd) > limit {
                return false;
            }
        }
        true
    }

    fn release(&mut self, transfer_id: &TransferId, pending: &PendingTransfer) {
        let in_flight = self
            .in_flight_usd(&pending.prover_account_id)
            .saturating_sub(pending.usd.0);
        if in_flight == 0 {
            self.in_flight_usd.remove(&pending.prover_account_id);
        } else {
            self.in_flight_usd
                .insert(&pending.prover_account_id, &in_flight);
        }
        self.pending_transfers.remove(transfer_id);
    }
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
    use omni_types::{Fee, OmniAddress, TransferId};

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

    fn token() -> OmniAddress {
        "eth:0x0000000000000000000000000000000000000001"
            .parse()
            .unwrap()
    }

    /// Provers `fast`, `safe`, `secure` with limits 100 and 200. The test
    /// account is the DAO.
    fn aggregator() -> ProverAggregator {
        testing_env!(VMContextBuilder::new().build());
        let mut aggregator = ProverAggregator::init(
            account("bridge"),
            vec![
                prover("fast", Some(100)),
                prover("safe", Some(200)),
                prover("secure", None),
            ],
        );
        aggregator.token_prices.insert(&token(), &PRICE_ONE_TO_ONE);
        aggregator
    }

    fn message(origin_nonce: u64, amount: u128) -> InitTransferMessage {
        InitTransferMessage {
            origin_nonce,
            token: token(),
            amount: U128(amount),
            recipient: "near:alice.near".parse().unwrap(),
            fee: Fee::default(),
            sender: "eth:0x0000000000000000000000000000000000000003"
                .parse()
                .unwrap(),
            msg: String::new(),
            emitter_address: "eth:0x0000000000000000000000000000000000000004"
                .parse()
                .unwrap(),
        }
    }

    fn result(origin_nonce: u64, amount: u128) -> ProverResult {
        ProverResult::InitTransfer(message(origin_nonce, amount))
    }

    fn id(origin_nonce: u64) -> TransferId {
        transfer_id(&message(origin_nonce, 0))
    }

    fn verify(
        aggregator: &mut ProverAggregator,
        prover: &str,
        origin_nonce: u64,
        amount: u128,
    ) -> Result<ProverResult, String> {
        aggregator.verify_proof_callback(account(prover), Ok(result(origin_nonce, amount)))
    }

    fn in_flight(aggregator: &ProverAggregator, prover: &str) -> u128 {
        aggregator.get_in_flight_usd(account(prover)).0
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
    fn callback_counts_a_transfer_only_once() {
        let mut aggregator = aggregator();
        assert!(verify(&mut aggregator, "fast", 1, 60).is_ok());
        // A retry passes and does not use the limit again, even via another prover.
        assert!(verify(&mut aggregator, "fast", 1, 60).is_ok());
        assert!(verify(&mut aggregator, "safe", 1, 60).is_ok());
        assert_eq!(in_flight(&aggregator, "fast"), 60);
        assert_eq!(in_flight(&aggregator, "safe"), 0);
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
    fn the_last_prover_is_not_limited_and_counts_nothing() {
        let mut aggregator = aggregator();
        aggregator.token_prices.remove(&token());
        assert!(verify(&mut aggregator, "secure", 1, u128::MAX).is_ok());
        assert_eq!(aggregator.get_pending_transfer(id(1)), None);
    }

    #[test]
    fn callback_needs_a_token_price_for_a_limited_prover() {
        let mut aggregator = aggregator();
        aggregator.token_prices.remove(&token());
        assert_eq!(
            verify(&mut aggregator, "fast", 1, 1).unwrap_err(),
            "ERR_TOKEN_HAS_NO_PRICE"
        );
    }

    #[test]
    fn callback_for_an_unknown_prover_fails() {
        let mut aggregator = aggregator();
        assert_eq!(
            verify(&mut aggregator, "removed", 1, 1).unwrap_err(),
            "ERR_UNKNOWN_PROVER"
        );
    }

    #[test]
    fn confirm_releases_the_limit() {
        let mut aggregator = aggregator();
        assert!(verify(&mut aggregator, "fast", 1, 60).is_ok());
        assert!(verify(&mut aggregator, "fast", 2, 40).is_ok());

        assert!(aggregator
            .confirm_transfer_callback(Ok(result(1, 60)))
            .is_ok());
        assert_eq!(in_flight(&aggregator, "fast"), 40);
        assert_eq!(aggregator.get_pending_transfer(id(1)), None);
        assert!(verify(&mut aggregator, "fast", 3, 60).is_ok());
    }

    #[test]
    fn confirm_fails_for_another_transfer_with_the_same_id() {
        let mut aggregator = aggregator();
        assert!(verify(&mut aggregator, "fast", 1, 60).is_ok());
        assert_eq!(
            aggregator
                .confirm_transfer_callback(Ok(result(1, 1)))
                .unwrap_err(),
            "ERR_TRANSFER_MISMATCH"
        );
        assert_eq!(in_flight(&aggregator, "fast"), 60);
    }

    #[test]
    fn confirm_fails_for_a_transfer_that_is_not_pending() {
        let mut aggregator = aggregator();
        assert_eq!(
            aggregator
                .confirm_transfer_callback(Ok(result(1, 60)))
                .unwrap_err(),
            "ERR_TRANSFER_NOT_PENDING"
        );
    }

    #[test]
    #[should_panic(expected = "Insufficient permissions")]
    fn confirm_transfer_needs_the_trusted_relayer_role() {
        let mut aggregator = aggregator();
        let _ = aggregator.confirm_transfer(vec![]);
    }

    #[test]
    fn release_transfers_releases_without_a_proof() {
        let mut aggregator = aggregator();
        assert!(verify(&mut aggregator, "fast", 1, 60).is_ok());
        assert!(verify(&mut aggregator, "safe", 2, 100).is_ok());

        // The test account is the DAO. Unknown ids are skipped.
        aggregator.release_transfers(vec![id(1), id(2), id(3)]);

        assert_eq!(in_flight(&aggregator, "fast"), 0);
        assert_eq!(in_flight(&aggregator, "safe"), 0);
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
        assert_eq!(aggregator.get_prover(token(), U128(100)), account("fast"));

        assert!(verify(&mut aggregator, "fast", 1, 80).is_ok());
        assert_eq!(aggregator.get_prover(token(), U128(20)), account("fast"));
        assert_eq!(aggregator.get_prover(token(), U128(21)), account("safe"));
        assert_eq!(aggregator.get_prover(token(), U128(120)), account("safe"));
        assert_eq!(aggregator.get_prover(token(), U128(121)), account("secure"));
    }

    #[test]
    fn get_prover_gives_the_last_prover_to_a_token_without_price() {
        let aggregator = aggregator();
        let other_token: OmniAddress = "eth:0x0000000000000000000000000000000000000002"
            .parse()
            .unwrap();
        assert_eq!(
            aggregator.get_prover(other_token, U128(1)),
            account("secure")
        );
    }

    #[test]
    fn set_token_prices_sets_and_removes_many_at_once() {
        let mut aggregator = aggregator();
        let other_token: OmniAddress = "eth:0x0000000000000000000000000000000000000002"
            .parse()
            .unwrap();

        aggregator.set_token_prices(vec![(token(), None), (other_token.clone(), Some(U128(5)))]);

        assert_eq!(aggregator.get_token_price(token()), None);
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
