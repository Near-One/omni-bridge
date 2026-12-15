//! Fast provers: a chain may have provers that verify a transfer at a weaker
//! finality than its secure prover (`Contract::provers`). They are limited by
//! the USD value of the transfers finalised through them that the secure
//! prover has not confirmed yet. The limits are nested: a transfer through a
//! fast prover also uses the limits of all the fast provers after it.
//!
//! The limit is used in the receipt that finalises the transfer, so a transfer
//! the bridge rejects uses no limit.

use near_plugins::{access_control_any, pause, AccessControllable, Pausable};
use near_sdk::collections::{LookupMap, UnorderedMap};
use near_sdk::json_types::U128;
use near_sdk::{env, near, require, AccountId, CryptoHash, NearToken, Promise, PromiseOrValue};
use omni_types::errors::BridgeError;
use omni_types::locker_args::{FinTransferArgs, StorageDepositAction};
use omni_types::near_events::OmniBridgeEvent;
use omni_types::prover_result::{InitTransferMessage, ProofMessage, ProverResult};
use omni_types::{ChainKind, Nonce, OmniAddress, TransferId};
use omni_utils::macros::trusted_relayer;
use omni_utils::near_expect::NearExpect;

use crate::{
    ext_omni_prover_proxy, Contract, ContractExt, Role, StorageKey, FIN_TRANSFER_CALLBACK_GAS,
    NO_DEPOSIT, VERIFY_PROOF_GAS,
};

const DEFAULT_UNCONFIRMED_TRANSFERS_LIMIT: u64 = 100;

/// Prices: USD per smallest unit of the token on its own chain × 10^30.
/// USD values: USD × 10^6. So `usd = amount * price / 10^24`.
const PRICE_SCALE: u128 = 1_000_000_000_000_000_000_000_000;

/// Storage of one `unconfirmed_transfers` entry: three records (index, key,
/// value), each with a 2-byte prefix and 40 bytes of per-record overhead.
const UNCONFIRMED_ENTRY_OVERHEAD_BYTES: u64 = 3 * (40 + 2) + 3 * 8;

#[near(serializers = [borsh, json])]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FastProverConfig {
    pub account_id: AccountId,
    /// Max USD of unconfirmed transfers through this prover and all the fast
    /// provers before it, this transfer included.
    pub usd_limit: U128,
}

/// A transfer finalised through a fast prover, not yet confirmed by the
/// secure prover.
#[near(serializers = [borsh, json])]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnconfirmedTransfer {
    pub chain_kind: ChainKind,
    pub prover_account_id: AccountId,
    pub usd: U128,
    /// So a different transfer with the same id (after a reorg) cannot
    /// confirm this one.
    pub message_hash: CryptoHash,
    /// Paid for the storage of this entry and gets it back on release.
    pub storage_owner: AccountId,
}

#[near(serializers = [borsh])]
pub struct FastProvers {
    /// For each chain, fastest first.
    pub provers: UnorderedMap<ChainKind, Vec<FastProverConfig>>,
    pub token_prices: LookupMap<OmniAddress, u128>,
    /// USD of the unconfirmed transfers through each prover itself, per chain.
    pub in_flight_usd: LookupMap<(ChainKind, AccountId), u128>,
    pub unconfirmed_transfers: UnorderedMap<TransferId, UnconfirmedTransfer>,
}

impl FastProvers {
    pub(crate) fn new() -> Self {
        Self {
            provers: UnorderedMap::new(StorageKey::FastProvers),
            token_prices: LookupMap::new(StorageKey::TokenPrices),
            in_flight_usd: LookupMap::new(StorageKey::FastInFlightUsd),
            unconfirmed_transfers: UnorderedMap::new(StorageKey::UnconfirmedTransfers),
        }
    }
}

#[trusted_relayer]
#[near]
impl Contract {
    /// `fin_transfer` through a fast prover of `args.chain_kind`. The relayer
    /// pays for the `unconfirmed_transfers` entry from its storage balance
    /// (see `required_balance_for_fast_transfer`). Paused together with
    /// `fin_transfer`.
    #[payable]
    #[trusted_relayer]
    #[pause(name = "fin_transfer", except(roles(Role::DAO)))]
    pub fn fin_transfer_fast(
        &mut self,
        #[serializer(borsh)] args: FinTransferArgs,
        #[serializer(borsh)] prover_account_id: AccountId,
    ) -> Promise {
        require!(
            args.storage_deposit_actions.len() <= 3,
            BridgeError::InvalidStorageAccountsLen.as_ref()
        );
        require!(
            self.fast_prover_index(args.chain_kind, &prover_account_id)
                .is_some(),
            BridgeError::FastProverNotRegistered.as_ref()
        );

        let mut main_promise = ext_omni_prover_proxy::ext(prover_account_id.clone())
            .with_static_gas(VERIFY_PROOF_GAS)
            .with_attached_deposit(NO_DEPOSIT)
            .verify_proof(args.prover_args);

        let mut attached_deposit = env::attached_deposit();
        for action in &args.storage_deposit_actions {
            main_promise =
                main_promise.and(Self::check_or_pay_ft_storage(action, &mut attached_deposit));
        }

        main_promise.then(
            Self::ext(env::current_account_id())
                .with_attached_deposit(attached_deposit)
                .with_static_gas(FIN_TRANSFER_CALLBACK_GAS)
                .fin_transfer_fast_callback(
                    &args.storage_deposit_actions,
                    env::predecessor_account_id(),
                    args.chain_kind,
                    prover_account_id,
                ),
        )
    }

    /// Uses the fast prover's limits, then finalises the transfer. Any
    /// failure reverts both.
    #[private]
    #[payable]
    pub fn fin_transfer_fast_callback(
        &mut self,
        #[serializer(borsh)] storage_deposit_actions: &Vec<StorageDepositAction>,
        #[serializer(borsh)] predecessor_account_id: AccountId,
        #[serializer(borsh)] chain_kind: ChainKind,
        #[serializer(borsh)] prover_account_id: AccountId,
    ) -> PromiseOrValue<Nonce> {
        let Ok(ProverResult::InitTransfer(transfer)) = Self::decode_prover_result(0) else {
            env::panic_str(BridgeError::InvalidProofMessage.to_string().as_str())
        };

        transfer
            .validate_chain(chain_kind, self.factories.get(&chain_kind).as_ref())
            .unwrap_or_else(|err| env::panic_str(err.to_string().as_str()));

        let storage_cost = self.use_fast_limit(
            chain_kind,
            prover_account_id,
            &transfer,
            &predecessor_account_id,
        );

        // Not `fin_transfer_callback`: a fast proof must not confirm a transfer.
        let result = self.finalise_init_transfer(
            transfer,
            storage_deposit_actions,
            predecessor_account_id.clone(),
        );

        if !storage_cost.is_zero() {
            self.update_storage_balance(predecessor_account_id, storage_cost, NO_DEPOSIT);
        }

        result
    }

    /// Releases the limits without a proof, e.g. after a reorg. Unknown ids
    /// are skipped.
    #[access_control_any(roles(Role::DAO, Role::LimitReleaser))]
    pub fn release_fast_transfers(&mut self, transfer_ids: Vec<TransferId>) {
        for transfer_id in transfer_ids {
            if let Some(unconfirmed) = self.fast_provers.unconfirmed_transfers.get(&transfer_id) {
                self.release_unconfirmed_transfer(&transfer_id, &unconfirmed);
            }
        }
    }

    /// Fastest first. An empty list removes the chain's fast provers. A
    /// prover with unconfirmed USD cannot be removed.
    #[access_control_any(roles(Role::DAO))]
    pub fn set_fast_provers(&mut self, chain_kind: ChainKind, provers: Vec<FastProverConfig>) {
        assert_valid_fast_provers(&provers);

        for old in self
            .fast_provers
            .provers
            .get(&chain_kind)
            .unwrap_or_default()
        {
            if !provers
                .iter()
                .any(|prover| prover.account_id == old.account_id)
            {
                require!(
                    self.fast_in_flight_usd(chain_kind, &old.account_id) == 0,
                    BridgeError::FastProverHasUnconfirmedUsd.as_ref()
                );
            }
        }

        if provers.is_empty() {
            self.fast_provers.provers.remove(&chain_kind);
        } else {
            self.fast_provers.provers.insert(&chain_kind, &provers);
        }
    }

    /// `None` removes the price: the token then goes through the secure
    /// prover only.
    #[access_control_any(roles(Role::DAO, Role::PriceOperator))]
    pub fn set_token_prices(&mut self, prices: Vec<(OmniAddress, Option<U128>)>) {
        for (token, price) in prices {
            match price {
                Some(price) => {
                    require!(price.0 > 0, BridgeError::TokenPriceInvalid.as_ref());
                    self.fast_provers.token_prices.insert(&token, &price.0);
                }
                None => {
                    self.fast_provers.token_prices.remove(&token);
                }
            }
        }
    }

    pub fn get_fast_provers(&self, chain_kind: ChainKind) -> Vec<FastProverConfig> {
        self.fast_provers
            .provers
            .get(&chain_kind)
            .unwrap_or_default()
    }

    pub fn get_all_fast_provers(&self) -> Vec<(ChainKind, Vec<FastProverConfig>)> {
        self.fast_provers.provers.iter().collect()
    }

    /// For the relayer: the first fast prover of `chain_kind` whose limits
    /// the transfer fits now, or `None` for the secure prover.
    #[allow(clippy::needless_pass_by_value)]
    pub fn get_fast_prover(
        &self,
        chain_kind: ChainKind,
        token: OmniAddress,
        amount: U128,
    ) -> Option<AccountId> {
        let usd = self.token_usd_value(&token, amount.0)?;
        let provers = self.fast_provers.provers.get(&chain_kind)?;

        (0..provers.len())
            .find(|&index| self.fast_limit_fits(chain_kind, index, usd))
            .map(|index| provers[index].account_id.clone())
    }

    #[allow(clippy::needless_pass_by_value)]
    pub fn get_token_price(&self, token: OmniAddress) -> Option<U128> {
        self.fast_provers.token_prices.get(&token).map(U128)
    }

    /// USD of the unconfirmed transfers through this prover itself, without
    /// the fast provers before it.
    #[allow(clippy::needless_pass_by_value)]
    pub fn get_fast_in_flight_usd(
        &self,
        chain_kind: ChainKind,
        prover_account_id: AccountId,
    ) -> U128 {
        U128(self.fast_in_flight_usd(chain_kind, &prover_account_id))
    }

    pub fn get_unconfirmed_transfer(&self, transfer_id: TransferId) -> Option<UnconfirmedTransfer> {
        self.fast_provers.unconfirmed_transfers.get(&transfer_id)
    }

    /// Finalised, and confirmed by the secure prover if it went through a
    /// fast prover. The relayer is done with such a transfer.
    pub fn is_transfer_confirmed(&self, transfer_id: TransferId) -> bool {
        self.is_transfer_finalised(transfer_id)
            && self
                .fast_provers
                .unconfirmed_transfers
                .get(&transfer_id)
                .is_none()
    }

    pub fn get_unconfirmed_transfers_count(&self) -> u64 {
        self.fast_provers.unconfirmed_transfers.len()
    }

    /// A page of the unconfirmed transfers, `limit` 100 by default. Removing
    /// a transfer moves the last one into its place, so pages read between
    /// removals may skip or repeat a transfer.
    pub fn get_unconfirmed_transfers(
        &self,
        from_index: Option<u64>,
        limit: Option<u64>,
    ) -> Vec<(TransferId, UnconfirmedTransfer)> {
        let keys = self.fast_provers.unconfirmed_transfers.keys_as_vector();
        let values = self.fast_provers.unconfirmed_transfers.values_as_vector();
        let from = from_index.unwrap_or(0);
        let to = from
            .saturating_add(limit.unwrap_or(DEFAULT_UNCONFIRMED_TRANSFERS_LIMIT))
            .min(keys.len());

        (from..to)
            .filter_map(|index| Some((keys.get(index)?, values.get(index)?)))
            .collect()
    }

    /// Upper bound of the storage balance `fin_transfer_fast` takes from the
    /// relayer, on top of the deposit `fin_transfer` needs.
    pub fn required_balance_for_fast_transfer(&self) -> NearToken {
        let max_account_id: AccountId = "a".repeat(64).parse().near_expect(BridgeError::Cast);
        let key_len = borsh::to_vec(&TransferId {
            origin_chain: ChainKind::Eth,
            origin_nonce: u64::MAX,
        })
        .near_expect(BridgeError::Borsh)
        .len();
        let value_len = borsh::to_vec(&UnconfirmedTransfer {
            chain_kind: ChainKind::Eth,
            prover_account_id: max_account_id.clone(),
            usd: U128(u128::MAX),
            message_hash: CryptoHash::default(),
            storage_owner: max_account_id,
        })
        .near_expect(BridgeError::Borsh)
        .len();
        let bytes = u64::try_from(2 * key_len + value_len).near_expect(BridgeError::Cast)
            + UNCONFIRMED_ENTRY_OVERHEAD_BYTES;

        env::storage_byte_cost().saturating_mul(bytes.into())
    }
}

impl Contract {
    /// Called with a transfer proven by the secure prover. Releases its limit
    /// if it was finalised through a fast prover. A different message with the
    /// same id (a reorg) releases nothing. Returns whether it released.
    pub(crate) fn confirm_fast_transfer(&mut self, transfer: &InitTransferMessage) -> bool {
        let transfer_id = transfer_id_of(transfer);
        let Some(unconfirmed) = self.fast_provers.unconfirmed_transfers.get(&transfer_id) else {
            return false;
        };
        if unconfirmed.message_hash != message_hash(transfer) {
            return false;
        }

        self.release_unconfirmed_transfer(&transfer_id, &unconfirmed);
        env::log_str(
            &OmniBridgeEvent::FastTransferConfirmedEvent {
                transfer_id,
                prover_account_id: unconfirmed.prover_account_id,
                usd: unconfirmed.usd,
            }
            .to_log_string(),
        );
        true
    }

    /// Uses the limits of the fast prover for `transfer` and records it as
    /// unconfirmed. Returns the storage cost of the new entry.
    fn use_fast_limit(
        &mut self,
        chain_kind: ChainKind,
        prover_account_id: AccountId,
        transfer: &InitTransferMessage,
        storage_owner: &AccountId,
    ) -> NearToken {
        let index = self
            .fast_prover_index(chain_kind, &prover_account_id)
            .near_expect(BridgeError::FastProverNotRegistered);

        let transfer_id = transfer_id_of(transfer);
        let message_hash = message_hash(transfer);
        if let Some(unconfirmed) = self.fast_provers.unconfirmed_transfers.get(&transfer_id) {
            // A retry after a failed finalisation: already counted.
            require!(
                unconfirmed.message_hash == message_hash,
                BridgeError::UnconfirmedTransferMismatch.as_ref()
            );
            return NearToken::from_yoctonear(0);
        }

        let usd = self
            .token_usd_value(&transfer.token, transfer.amount.0)
            .near_expect(BridgeError::TokenPriceNotSet);
        require!(
            self.fast_limit_fits(chain_kind, index, usd),
            BridgeError::FastProverLimitExceeded.as_ref()
        );

        // The bridge pays for the few `in_flight_usd` entries.
        let key = (chain_kind, prover_account_id);
        let in_flight = self.fast_provers.in_flight_usd.get(&key).unwrap_or(0);
        self.fast_provers
            .in_flight_usd
            .insert(&key, &in_flight.saturating_add(usd));

        let storage_usage = env::storage_usage();
        self.fast_provers.unconfirmed_transfers.insert(
            &transfer_id,
            &UnconfirmedTransfer {
                chain_kind,
                prover_account_id: key.1,
                usd: U128(usd),
                message_hash,
                storage_owner: storage_owner.clone(),
            },
        );
        env::storage_byte_cost()
            .saturating_mul(env::storage_usage().saturating_sub(storage_usage).into())
    }

    fn release_unconfirmed_transfer(
        &mut self,
        transfer_id: &TransferId,
        unconfirmed: &UnconfirmedTransfer,
    ) {
        let key = (
            unconfirmed.chain_kind,
            unconfirmed.prover_account_id.clone(),
        );
        let in_flight = self
            .fast_provers
            .in_flight_usd
            .get(&key)
            .unwrap_or(0)
            .saturating_sub(unconfirmed.usd.0);
        self.fast_provers.in_flight_usd.insert(&key, &in_flight);

        let storage_usage = env::storage_usage();
        self.fast_provers.unconfirmed_transfers.remove(transfer_id);
        let refund = env::storage_byte_cost()
            .saturating_mul(storage_usage.saturating_sub(env::storage_usage()).into());

        if let Some(mut storage) = self.accounts_balances.get(&unconfirmed.storage_owner) {
            storage.available = storage.available.saturating_add(refund);
            self.accounts_balances
                .insert(&unconfirmed.storage_owner, &storage);
        }
    }

    fn fast_prover_index(&self, chain_kind: ChainKind, account_id: &AccountId) -> Option<usize> {
        self.fast_provers
            .provers
            .get(&chain_kind)?
            .iter()
            .position(|prover| &prover.account_id == account_id)
    }

    fn fast_in_flight_usd(&self, chain_kind: ChainKind, account_id: &AccountId) -> u128 {
        self.fast_provers
            .in_flight_usd
            .get(&(chain_kind, account_id.clone()))
            .unwrap_or(0)
    }

    /// Whether `usd` more through the fast prover at `index` keeps every fast
    /// prover of the chain from `index` on within its limit.
    fn fast_limit_fits(&self, chain_kind: ChainKind, index: usize, usd: u128) -> bool {
        let Some(provers) = self.fast_provers.provers.get(&chain_kind) else {
            return false;
        };

        // Unconfirmed USD through the provers up to `current`.
        let mut in_flight: u128 = 0;
        for (current, prover) in provers.iter().enumerate() {
            in_flight =
                in_flight.saturating_add(self.fast_in_flight_usd(chain_kind, &prover.account_id));
            if current >= index && in_flight.saturating_add(usd) > prover.usd_limit.0 {
                return false;
            }
        }
        true
    }

    fn token_usd_value(&self, token: &OmniAddress, amount: u128) -> Option<u128> {
        self.fast_provers
            .token_prices
            .get(token)
            .map(|price| usd_value(amount, price))
    }
}

pub(crate) fn transfer_id_of(transfer: &InitTransferMessage) -> TransferId {
    TransferId {
        origin_chain: transfer.sender.get_chain(),
        origin_nonce: transfer.origin_nonce,
    }
}

fn message_hash(transfer: &InitTransferMessage) -> CryptoHash {
    env::sha256_array(borsh::to_vec(transfer).near_expect(BridgeError::Borsh))
}

fn assert_valid_fast_provers(provers: &[FastProverConfig]) {
    for (index, prover) in provers.iter().enumerate() {
        require!(
            !provers[..index]
                .iter()
                .any(|other| other.account_id == prover.account_id),
            BridgeError::FastProversDuplicate.as_ref()
        );
    }
    require!(
        provers
            .windows(2)
            .all(|pair| pair[0].usd_limit.0 <= pair[1].usd_limit.0),
        BridgeError::FastProversLimitsDecrease.as_ref()
    );
}

/// Rounded up and saturated on overflow, so the check only gets stricter.
fn usd_value(amount: u128, price: u128) -> u128 {
    amount
        .checked_mul(price)
        .map_or(u128::MAX, |value| value.div_ceil(PRICE_SCALE))
}
