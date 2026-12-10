//! Prover aggregator.
//!
//! Registered in the bridge as the prover for a chain. Sends a proof to one of
//! `provers`, ordered from the fastest and least secure to the most secure.
//! The last prover is the secure one: its result is returned as is.
//! The others are limited by volume. One ring (see `ring.rs`) holds the USD
//! value bridged through all of them from recent source blocks, and each of
//! them has its own threshold for that total (`ProverConfig::usd_limit`),
//! growing towards the secure end of the list.

use borsh::BorshDeserialize;
use near_plugins::{access_control, access_control_any, AccessControlRole, AccessControllable};
use near_sdk::borsh::BorshSerialize;
use near_sdk::collections::{LookupMap, LookupSet};
use near_sdk::json_types::U128;
use near_sdk::serde::{Deserialize, Serialize};
use near_sdk::{
    env, ext_contract, near, require, AccountId, BorshStorageKey, Gas, PanicOnDefault, Promise,
    PromiseError,
};
use omni_types::prover_args::AggregatorVerifyProofArgs;
use omni_types::prover_result::{ProverResult, ProverResultWithHeight};
use omni_types::{OmniAddress, TransferId};

use crate::ring::BatchAmountRing;

mod ring;

// TODO: tune.
const VERIFY_PROOF_GAS: Gas = Gas::from_tgas(30);
const VERIFY_PROOF_CALLBACK_GAS: Gas = Gas::from_tgas(10);

/// A token price is the USD value of one smallest unit of the token, × 10^30.
/// USD values (the ring and the limits) are USD × 10^6.
/// So `usd = amount * price / 10^24`.
const PRICE_SCALE: u128 = 1_000_000_000_000_000_000_000_000;

#[derive(AccessControlRole, Deserialize, Serialize, Copy, Clone)]
#[serde(crate = "near_sdk::serde")]
pub enum Role {
    DAO,
    /// May set token prices.
    PriceOperator,
}

#[derive(BorshSerialize, BorshStorageKey)]
#[borsh(crate = "near_sdk::borsh")]
enum StorageKey {
    TokenPrices,
    CountedTransfers,
}

/// Like `verify_proof`, but returns `ProverResultWithHeight`.
// TODO: wormhole has no `verify_proof_v2` yet (it would return `None`).
#[ext_contract(ext_prover)]
pub trait Prover {
    fn verify_proof_v2(&self, #[serializer(borsh)] input: Vec<u8>);
}

#[near(serializers = [borsh, json])]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProverConfig {
    pub account_id: AccountId,
    /// Max USD value (× 10^6) in the window of `usd_volume`, this transfer
    /// included, for this prover to be used. `None` only for the last,
    /// secure prover, which is not limited by volume.
    pub usd_limit: Option<U128>,
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
#[access_control(role_type(Role))]
pub struct ProverAggregator {
    /// The only account allowed to call `verify_proof`, so nobody else can use
    /// up the volume limits.
    pub bridge_account_id: AccountId,
    /// From the fastest and least secure to the most secure, with
    /// non-decreasing limits. The last one has no limit.
    pub provers: Vec<ProverConfig>,
    /// See `PRICE_SCALE`. A token without a price goes only through the last
    /// prover.
    pub token_prices: LookupMap<OmniAddress, u128>,
    /// USD value (× 10^6) bridged through the non-last provers, per batch of
    /// source blocks.
    pub usd_volume: BatchAmountRing,
    /// Transfers whose volume is already in `usd_volume`, so a retry of the
    /// same transfer does not use the limit again. Same key as the bridge's
    /// `finalised_transfers`. Grows with every transfer through a non-last
    /// prover; the storage is paid from this contract's balance.
    pub counted_transfers: LookupSet<TransferId>,
    // TODO: per-token limits.
}

#[near]
impl ProverAggregator {
    /// The caller becomes the super admin and gets the DAO role, as in the bridge.
    #[init]
    #[must_use]
    pub fn init(
        bridge_account_id: AccountId,
        provers: Vec<ProverConfig>,
        batch_size: u64,
        window_blocks: u64,
    ) -> Self {
        assert_valid_provers(&provers);

        let mut contract = Self {
            bridge_account_id,
            provers,
            token_prices: LookupMap::new(StorageKey::TokenPrices),
            usd_volume: BatchAmountRing::new(
                batch_size,
                BatchAmountRing::capacity_for(batch_size, window_blocks),
            ),
            counted_transfers: LookupSet::new(StorageKey::CountedTransfers),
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

        let usd_limit = self
            .provers
            .iter()
            .find(|prover| prover.account_id == args.prover_account_id)
            .unwrap_or_else(|| env::panic_str("ERR_UNKNOWN_PROVER"))
            .usd_limit
            .map(|limit| limit.0);

        ext_prover::ext(args.prover_account_id)
            .with_static_gas(VERIFY_PROOF_GAS)
            .verify_proof_v2(args.prover_args)
            .then(
                Self::ext(env::current_account_id())
                    .with_static_gas(VERIFY_PROOF_CALLBACK_GAS)
                    .verify_proof_callback(usd_limit),
            )
    }

    #[private]
    #[handle_result]
    #[result_serializer(borsh)]
    pub fn verify_proof_callback(
        &mut self,
        #[serializer(borsh)] usd_limit: Option<u128>,
        #[callback_result]
        #[serializer(borsh)]
        call_result: Result<ProverResultWithHeight, PromiseError>,
    ) -> Result<ProverResult, String> {
        let ProverResultWithHeight {
            result,
            block_height,
        } = call_result.map_err(|_| "ERR_INNER_PROVER_FAILED".to_owned())?;

        if let Some(usd_limit) = usd_limit {
            let block_height = block_height.ok_or("ERR_NO_BLOCK_HEIGHT")?;

            // TODO: decide whether other proof kinds may go through a fast prover.
            let ProverResult::InitTransfer(transfer) = &result else {
                return Err("ERR_ONLY_INIT_TRANSFER_VIA_FAST_PROVER".to_owned());
            };

            let usd = self
                .usd_value(&transfer.token, transfer.amount.0)
                .ok_or("ERR_TOKEN_HAS_NO_PRICE")?;

            let transfer_id = TransferId {
                origin_chain: transfer.sender.get_chain(),
                origin_nonce: transfer.origin_nonce,
            };
            // Counted only the first time. If the check below panics, the
            // insert is reverted together with everything else.
            if self.counted_transfers.insert(&transfer_id) {
                self.bump_and_check_volume(block_height, usd, usd_limit);
            }
        }

        // The bridge gets the plain `ProverResult`, as from any other prover.
        Ok(result)
    }

    /// Tells the relayer which prover to use for a transfer: the first one
    /// whose limit the transfer fits right now, otherwise the last one.
    /// Only a hint: the real check is in `verify_proof_callback`.
    #[allow(clippy::needless_pass_by_value)]
    pub fn get_prover(&self, token: OmniAddress, amount: U128, block_height: u64) -> AccountId {
        let usd = self.usd_value(&token, amount.0);

        let prover = self
            .provers
            .iter()
            .find(|prover| match (prover.usd_limit, usd) {
                (Some(limit), Some(usd)) => {
                    self.volume_window_satisfied(block_height, usd, limit.0)
                }
                (Some(_), None) => false,
                // The last prover takes everything.
                (None, _) => true,
            })
            .unwrap_or_else(|| env::panic_str("ERR_NO_PROVERS"));

        prover.account_id.clone()
    }

    /// Sets the prices of many tokens at once. `None` removes the price: the
    /// token then goes only through the last prover.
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

    // TODO: change `batch_size` / `window_blocks`. The recorded volume cannot
    // be moved to new batches exactly, and dropping it would free the limit.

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
}

impl ProverAggregator {
    fn usd_value(&self, token: &OmniAddress, amount: u128) -> Option<u128> {
        self.token_prices
            .get(token)
            .map(|price| usd_value(amount, price))
    }
}

fn assert_valid_provers(provers: &[ProverConfig]) {
    let Some((last, limited)) = provers.split_last() else {
        env::panic_str("ERR_NO_PROVERS");
    };
    require!(
        last.usd_limit.is_none(),
        "ERR_LAST_PROVER_MUST_HAVE_NO_LIMIT"
    );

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

/// Rounded up, and saturated on overflow: either way the check only gets
/// stricter.
fn usd_value(amount: u128, price: u128) -> u128 {
    amount
        .checked_mul(price)
        .map_or(u128::MAX, |value| value.div_ceil(PRICE_SCALE))
}

#[cfg(test)]
pub(crate) mod tests {
    use near_sdk::json_types::U128;
    use near_sdk::test_utils::VMContextBuilder;
    use near_sdk::{testing_env, AccountId};
    use omni_types::prover_result::{InitTransferMessage, ProverResult, ProverResultWithHeight};
    use omni_types::{Fee, OmniAddress};

    use omni_types::prover_args::AggregatorVerifyProofArgs;

    use super::{assert_valid_provers, usd_value, ProverAggregator, ProverConfig};

    /// USD × 10^6 per smallest unit: one unit of the token is $10^-6, so the
    /// USD value equals the amount.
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

    /// Provers `fast`, `safe`, `secure` with limits 100 and 200; batches of 10
    /// blocks, window of 30 blocks.
    pub(crate) fn aggregator() -> ProverAggregator {
        testing_env!(VMContextBuilder::new().build());
        let mut aggregator = ProverAggregator::init(
            account("bridge"),
            vec![
                prover("fast", Some(100)),
                prover("safe", Some(200)),
                prover("secure", None),
            ],
            10,
            30,
        );
        aggregator.token_prices.insert(&token(), &PRICE_ONE_TO_ONE);
        aggregator
    }

    /// What a prover returns for a transfer of `amount` of `token()` from block 1000.
    fn prover_result(origin_nonce: u64, amount: u128) -> ProverResultWithHeight {
        ProverResultWithHeight {
            result: ProverResult::InitTransfer(InitTransferMessage {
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
            }),
            block_height: Some(1000),
        }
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
        assert!(aggregator
            .verify_proof_callback(Some(100), Ok(prover_result(1, 60)))
            .is_ok());
        // A retry of the same transfer passes and does not use the limit again.
        assert!(aggregator
            .verify_proof_callback(Some(100), Ok(prover_result(1, 60)))
            .is_ok());
        // So 40 more still fit into 100.
        assert!(aggregator
            .verify_proof_callback(Some(100), Ok(prover_result(2, 40)))
            .is_ok());
        assert!(!aggregator.volume_window_satisfied(1000, 1, 100));
    }

    #[test]
    #[should_panic(expected = "Volume limit exceeded for the batch window")]
    fn callback_over_the_limit_panics() {
        let mut aggregator = aggregator();
        let _ = aggregator.verify_proof_callback(Some(100), Ok(prover_result(1, 101)));
    }

    #[test]
    fn callback_needs_a_token_price_only_for_a_limited_prover() {
        let mut aggregator = aggregator();
        aggregator.token_prices.remove(&token());

        let err = aggregator
            .verify_proof_callback(Some(100), Ok(prover_result(1, 1)))
            .unwrap_err();
        assert_eq!(err, "ERR_TOKEN_HAS_NO_PRICE");

        assert!(aggregator
            .verify_proof_callback(None, Ok(prover_result(1, 1)))
            .is_ok());
    }

    #[test]
    fn get_prover_picks_the_first_prover_whose_limit_fits() {
        let mut aggregator = aggregator();
        assert_eq!(
            aggregator.get_prover(token(), U128(100), 1000),
            account("fast")
        );

        aggregator.bump_and_check_volume(1000, 80, 100);
        assert_eq!(
            aggregator.get_prover(token(), U128(20), 1000),
            account("fast")
        );
        assert_eq!(
            aggregator.get_prover(token(), U128(21), 1000),
            account("safe")
        );
        assert_eq!(
            aggregator.get_prover(token(), U128(120), 1000),
            account("safe")
        );
        assert_eq!(
            aggregator.get_prover(token(), U128(121), 1000),
            account("secure")
        );
    }

    #[test]
    fn get_prover_gives_the_last_prover_to_a_token_without_price() {
        let aggregator = aggregator();
        let other_token: OmniAddress = "eth:0x0000000000000000000000000000000000000002"
            .parse()
            .unwrap();
        assert_eq!(
            aggregator.get_prover(other_token, U128(1), 1000),
            account("secure")
        );
    }

    #[test]
    fn get_prover_gives_the_last_prover_to_a_block_older_than_the_window() {
        let mut aggregator = aggregator();
        aggregator.bump_and_check_volume(1000, 1, 100);
        assert_eq!(
            aggregator.get_prover(token(), U128(1), 970),
            account("fast")
        );
        assert_eq!(
            aggregator.get_prover(token(), U128(1), 969),
            account("secure")
        );
    }

    #[test]
    fn set_token_prices_sets_and_removes_many_at_once() {
        let mut aggregator = aggregator();
        let other_token: OmniAddress = "eth:0x0000000000000000000000000000000000000002"
            .parse()
            .unwrap();

        // The caller of `init` has the DAO role.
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
