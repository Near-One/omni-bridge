//! Fast provers: a chain may have provers that verify a transfer at a weaker
//! finality than its secure prover (`Contract::provers`). They are limited by
//! the USD value of the transfers finalised through them that the secure
//! prover has not confirmed yet. The limits are nested: a transfer through a
//! fast prover also uses the limits of all the fast provers after it.
//!
//! The limit is used in the receipt that pays the transfer, so a transfer the
//! bridge rejects uses no limit.
//!
//! A reorg may give the same transfer another nonce. So a fast payout does not
//! finalise its `TransferId`: it is an advance, recorded by the content of the
//! transfer without the nonce. The first secure proof of a transfer with this
//! content, whatever its nonce, settles the advance instead of paying again.
//! At most one advance per content is open, so equal transfers wait for the
//! secure prover, and the number of payouts matches the number of deposits.
//!
//! If the secure prover proves another transfer under the id of an open advance,
//! the bridge does not pay it yet. Either a reorg moved the paid transfer to
//! another nonce, and its proof will settle the advance, or this is the paid
//! transfer with changed content (a reorg, or provers that parse the event
//! differently), and paying it would be a double spend.
//!
//! Only transfers to NEAR: for other chains `pending_transfers` is keyed by the
//! nonce too.

use std::collections::BTreeSet;

use near_plugins::{access_control_any, pause, AccessControllable, Pausable};
use near_sdk::collections::{LookupMap, UnorderedMap};
use near_sdk::json_types::{Base58CryptoHash, U128};
use near_sdk::{env, near, require, AccountId, CryptoHash, NearToken, Promise, PromiseOrValue};
use omni_types::errors::BridgeError;
use omni_types::locker_args::{FinTransferArgs, StorageDepositAction};
use omni_types::near_events::OmniBridgeEvent;
use omni_types::prover_result::{InitTransferMessage, ProofMessage, ProverResult};
use omni_types::{
    get_native_token_address, ChainKind, Fee, Nonce, OmniAddress, TransferId, TransferMessage,
};
use omni_utils::macros::trusted_relayer;
use omni_utils::near_expect::NearExpect;

use crate::token_lock::LockAction;
use crate::{
    ext_omni_prover_proxy, Contract, ContractExt, Role, StorageKey, FIN_TRANSFER_CALLBACK_GAS,
    NO_DEPOSIT, VERIFY_PROOF_GAS,
};

const DEFAULT_UNCONFIRMED_TRANSFERS_LIMIT: u64 = 100;

/// In bytes. The callback of the payout logs `msg`, up to 6 times longer in JSON,
/// and must not exceed the log limit of a receipt (16 KiB): if it fails, the
/// advance stays in progress.
const MAX_FAST_TRANSFER_MSG_LEN: usize = 1024;

/// Prices: USD per smallest unit of the token on its own chain × 10^30.
/// USD values: USD × 10^6. So `usd = amount * price / 10^24`.
const PRICE_SCALE: u128 = 1_000_000_000_000_000_000_000_000;

/// Storage of one `unconfirmed_transfers` entry: three records (index, key,
/// value), each with a 2-byte prefix and 40 bytes of per-record overhead.
const UNCONFIRMED_ENTRY_OVERHEAD_BYTES: u64 = 3 * (40 + 2) + 3 * 8;
/// Storage of one `fast_transfer_ids` entry: one record with a 1-byte prefix.
const FAST_TRANSFER_ID_OVERHEAD_BYTES: u64 = 40 + 1;

#[near(serializers = [borsh, json])]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FastProverConfig {
    /// Must check that the event is in the source chain at the time of the call.
    /// If it accepts a proof made before a reorg (e.g. a signed message that never
    /// expires), a transfer that the secure prover already paid under a new nonce
    /// can be paid again under the old one.
    pub account_id: AccountId,
    /// Max USD of unconfirmed transfers through this prover and all the fast
    /// provers before it, this transfer included.
    pub usd_limit: U128,
}

/// An advance: a transfer paid through a fast prover, not yet confirmed by the
/// secure prover. Stored by the content hash of the transfer.
#[near(serializers = [borsh, json])]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnconfirmedTransfer {
    pub chain_kind: ChainKind,
    /// The id the fast prover saw. After a reorg the transfer may have another.
    pub transfer_id: TransferId,
    pub prover_account_id: AccountId,
    /// Counted in the limits. Zero after `release_fast_transfers`.
    pub usd: U128,
    /// The deposit is considered lost: see `release_fast_transfers`.
    pub released: bool,
    /// `false` while the outcome of `ft_transfer_call` is unknown. Such an
    /// advance cannot be settled yet: the recipient may still refuse the tokens.
    pub paid: bool,
    /// Paid for the storage of this entry and gets it back on release.
    pub storage_owner: AccountId,
}

/// A `TransferId` paid through a fast prover and not yet finalised.
#[near(serializers = [borsh])]
pub struct FastTransferId {
    pub content_hash: CryptoHash,
    pub storage_owner: AccountId,
}

#[near(serializers = [borsh])]
pub struct FastProvers {
    /// For each chain, fastest first.
    pub provers: UnorderedMap<ChainKind, Vec<FastProverConfig>>,
    pub token_prices: LookupMap<OmniAddress, u128>,
    /// USD of the unconfirmed transfers through each prover itself, per chain.
    pub in_flight_usd: LookupMap<(ChainKind, AccountId), u128>,
    /// By content hash.
    pub unconfirmed_transfers: UnorderedMap<CryptoHash, UnconfirmedTransfer>,
    /// So that a fast prover pays each id at most once. Removed when the id is
    /// finalised.
    pub fast_transfer_ids: LookupMap<TransferId, FastTransferId>,
    /// Chains whose transfers go through the secure prover only.
    pub paused_chains: BTreeSet<ChainKind>,
}

impl FastProvers {
    pub(crate) fn new() -> Self {
        Self {
            provers: UnorderedMap::new(StorageKey::FastProvers),
            token_prices: LookupMap::new(StorageKey::TokenPrices),
            in_flight_usd: LookupMap::new(StorageKey::FastInFlightUsd),
            unconfirmed_transfers: UnorderedMap::new(StorageKey::UnconfirmedTransfers),
            fast_transfer_ids: LookupMap::new(StorageKey::FastTransferIds),
            paused_chains: BTreeSet::new(),
        }
    }
}

#[trusted_relayer]
#[near]
impl Contract {
    /// Pays a transfer to NEAR through a fast prover of `args.chain_kind`. The
    /// transfer becomes finalised only by the usual `fin_transfer`. The relayer
    /// pays for the storage of the advance from its storage balance
    /// (see `required_balance_for_fast_transfer`). Paused together with
    /// `fin_transfer`, or alone by `pause_fast_transfers`.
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
        self.assert_fast_transfers_not_paused(args.chain_kind);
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

    /// Uses the fast prover's limits, then pays the transfer. Any failure in
    /// this receipt reverts both.
    #[private]
    #[payable]
    pub fn fin_transfer_fast_callback(
        &mut self,
        #[serializer(borsh)] storage_deposit_actions: &Vec<StorageDepositAction>,
        #[serializer(borsh)] predecessor_account_id: AccountId,
        #[serializer(borsh)] chain_kind: ChainKind,
        #[serializer(borsh)] prover_account_id: AccountId,
    ) -> PromiseOrValue<Nonce> {
        // Again, to stop the transfers whose proof was being verified.
        self.assert_fast_transfers_not_paused(chain_kind);

        let Ok(ProverResult::InitTransfer(transfer)) = Self::decode_prover_result(0) else {
            env::panic_str(BridgeError::InvalidProofMessage.to_string().as_str())
        };

        transfer
            .validate_chain(chain_kind, self.factories.get(&chain_kind).as_ref())
            .unwrap_or_else(|err| env::panic_str(err.to_string().as_str()));

        require!(
            matches!(transfer.recipient, OmniAddress::Near(_)),
            BridgeError::FastTransferRecipientNotNear.as_ref()
        );
        require!(
            transfer.msg.len() <= MAX_FAST_TRANSFER_MSG_LEN,
            BridgeError::FastTransferMsgTooLong.as_ref()
        );

        let content_hash = content_hash(&transfer);
        let storage_cost = self.open_advance(
            chain_kind,
            prover_account_id,
            &transfer,
            content_hash,
            &predecessor_account_id,
        );

        // Not `fin_transfer_callback`: a fast proof must not settle an advance.
        let result = self.finalise_init_transfer(
            transfer,
            storage_deposit_actions,
            predecessor_account_id.clone(),
            Some(content_hash),
        );

        self.update_storage_balance(predecessor_account_id, storage_cost, NO_DEPOSIT);

        result
    }

    /// `fin_transfer_send_tokens_callback` of a fast payout. If the recipient
    /// refused the tokens, there is no advance any more.
    #[allow(clippy::needless_pass_by_value)]
    #[private]
    pub fn fast_transfer_send_tokens_callback(
        &mut self,
        #[serializer(borsh)] transfer_message: TransferMessage,
        #[serializer(borsh)] fee_recipient: &AccountId,
        #[serializer(borsh)] is_ft_transfer_call: bool,
        #[serializer(borsh)] lock_actions: Vec<LockAction>,
        #[serializer(borsh)] content_hash: CryptoHash,
    ) {
        self.finish_fast_payout(
            transfer_message,
            fee_recipient,
            Self::is_refund_required(is_ft_transfer_call),
            &lock_actions,
            &content_hash,
        );
    }

    /// Finishes a fast payout whose `fast_transfer_send_tokens_callback` failed,
    /// so that the secure prover can finalise the transfer. `transfer` is the
    /// message the fast prover saw, its nonce does not matter.
    ///
    /// `paid` must be what happened on chain: whether the recipient kept the
    /// tokens. A wrong `false` lets the transfer be paid twice, a wrong `true`
    /// leaves the recipient without the tokens.
    #[access_control_any(roles(Role::DAO))]
    pub fn resolve_fast_transfer(&mut self, transfer: InitTransferMessage, paid: bool) {
        let content_hash = content_hash(&transfer);
        let unconfirmed = self
            .fast_provers
            .unconfirmed_transfers
            .get(&content_hash)
            .near_expect(BridgeError::FastTransferNotInProgress);
        require!(
            !unconfirmed.paid,
            BridgeError::FastTransferNotInProgress.as_ref()
        );

        let transfer_message = self.build_transfer_message(InitTransferMessage {
            origin_nonce: unconfirmed.transfer_id.origin_nonce,
            ..transfer
        });

        // The payout unlocked the tokens if they are tracked.
        let chain_kind = transfer_message.get_origin_chain();
        let token_id = self.get_token_id(&transfer_message.token);
        let mut lock_actions = vec![];
        if self
            .get_locked_tokens(chain_kind, token_id.clone())
            .is_some()
        {
            lock_actions.push(LockAction::Unlocked {
                chain_kind,
                token_id,
                amount: transfer_message.amount.0,
            });
        }

        // The relayer of the payout is both its storage owner and fee recipient.
        self.finish_fast_payout(
            transfer_message,
            &unconfirmed.storage_owner,
            !paid,
            &lock_actions,
            &content_hash,
        );
    }

    /// Stops fast payouts from the given chains, or from all chains that have
    /// fast provers now. The secure prover still pays, and settles the open
    /// advances.
    #[access_control_any(roles(Role::DAO, Role::FastTransferPauser))]
    pub fn pause_fast_transfers(&mut self, chain_kinds: Option<Vec<ChainKind>>) {
        let chain_kinds = chain_kinds.unwrap_or_else(|| self.fast_provers.provers.keys().collect());
        self.fast_provers.paused_chains.extend(chain_kinds);
    }

    /// Allows fast payouts from the given chains again, or from all chains.
    #[access_control_any(roles(Role::DAO))]
    pub fn unpause_fast_transfers(&mut self, chain_kinds: Option<Vec<ChainKind>>) {
        if let Some(chain_kinds) = chain_kinds {
            for chain_kind in chain_kinds {
                self.fast_provers.paused_chains.remove(&chain_kind);
            }
        } else {
            self.fast_provers.paused_chains.clear();
        }
    }

    pub fn get_paused_fast_transfer_chains(&self) -> Vec<ChainKind> {
        self.fast_provers.paused_chains.iter().copied().collect()
    }

    /// Releases the limits without a proof, for transfers a reorg dropped. Another
    /// transfer under the same id can then be paid. So first check that it is not
    /// the same deposit with changed content: finalise that one without a payout by
    /// `fin_transfer_as_dao` with the message the fast prover saw.
    ///
    /// The advances stay open: if such a transfer is proven later after all,
    /// it is not paid again. Unknown and released hashes are skipped.
    #[access_control_any(roles(Role::DAO, Role::LimitReleaser))]
    pub fn release_fast_transfers(&mut self, content_hashes: Vec<Base58CryptoHash>) {
        for content_hash in content_hashes {
            let hash = content_hash.into();
            let Some(mut unconfirmed) = self.fast_provers.unconfirmed_transfers.get(&hash) else {
                continue;
            };
            if unconfirmed.released {
                continue;
            }

            self.release_limit(&unconfirmed);
            env::log_str(
                &OmniBridgeEvent::FastTransferReleasedEvent {
                    fast_transfer_id: unconfirmed.transfer_id,
                    content_hash,
                    prover_account_id: unconfirmed.prover_account_id.clone(),
                    usd: unconfirmed.usd,
                }
                .to_log_string(),
            );
            unconfirmed.usd = U128(0);
            unconfirmed.released = true;
            self.fast_provers
                .unconfirmed_transfers
                .insert(&hash, &unconfirmed);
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
    /// the transfer fits now, or `None` for the secure prover, also if fast
    /// transfers are paused. Only transfers to NEAR with a `msg` of at most
    /// `MAX_FAST_TRANSFER_MSG_LEN` bytes can use it.
    #[allow(clippy::needless_pass_by_value)]
    pub fn get_fast_prover(
        &self,
        chain_kind: ChainKind,
        token: OmniAddress,
        amount: U128,
        native_fee: U128,
    ) -> Option<AccountId> {
        if self.fast_provers.paused_chains.contains(&chain_kind) {
            return None;
        }
        let usd = self.transfer_usd_value(chain_kind, &token, amount.0, native_fee.0)?;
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

    pub fn get_unconfirmed_transfer(
        &self,
        content_hash: Base58CryptoHash,
    ) -> Option<UnconfirmedTransfer> {
        self.fast_provers
            .unconfirmed_transfers
            .get(&content_hash.into())
    }

    /// The content hash of a transfer paid through a fast prover under this id.
    /// `None` once the id is finalised: see `is_transfer_finalised`.
    pub fn get_fast_transfer_hash(&self, transfer_id: TransferId) -> Option<Base58CryptoHash> {
        self.fast_provers
            .fast_transfer_ids
            .get(&transfer_id)
            .map(|fast| fast.content_hash.into())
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
    ) -> Vec<(Base58CryptoHash, UnconfirmedTransfer)> {
        let keys = self.fast_provers.unconfirmed_transfers.keys_as_vector();
        let values = self.fast_provers.unconfirmed_transfers.values_as_vector();
        let from = from_index.unwrap_or(0);
        let to = from
            .saturating_add(limit.unwrap_or(DEFAULT_UNCONFIRMED_TRANSFERS_LIMIT))
            .min(keys.len());

        (from..to)
            .filter_map(|index| Some((keys.get(index)?.into(), values.get(index)?)))
            .collect()
    }

    /// Upper bound of the storage balance `fin_transfer_fast` takes from the
    /// relayer, on top of the deposit `fin_transfer` needs.
    pub fn required_balance_for_fast_transfer(&self) -> NearToken {
        let max_account_id: AccountId = "a".repeat(64).parse().near_expect(BridgeError::Cast);
        let transfer_id = TransferId {
            origin_chain: ChainKind::Eth,
            origin_nonce: u64::MAX,
        };
        let hash_len = CryptoHash::default().len();
        let id_len = borsh::to_vec(&transfer_id)
            .near_expect(BridgeError::Borsh)
            .len();
        let unconfirmed_len = borsh::to_vec(&UnconfirmedTransfer {
            chain_kind: ChainKind::Eth,
            transfer_id,
            prover_account_id: max_account_id.clone(),
            usd: U128(u128::MAX),
            released: false,
            paid: false,
            storage_owner: max_account_id.clone(),
        })
        .near_expect(BridgeError::Borsh)
        .len();
        let fast_id_len = borsh::to_vec(&FastTransferId {
            content_hash: CryptoHash::default(),
            storage_owner: max_account_id,
        })
        .near_expect(BridgeError::Borsh)
        .len();
        let bytes = u64::try_from(2 * hash_len + unconfirmed_len + id_len + fast_id_len)
            .near_expect(BridgeError::Cast)
            + UNCONFIRMED_ENTRY_OVERHEAD_BYTES
            + FAST_TRANSFER_ID_OVERHEAD_BYTES;

        env::storage_byte_cost().saturating_mul(bytes.into())
    }
}

impl Contract {
    /// Called with a transfer proven by the secure prover, after its id is
    /// marked as finalised. If a transfer with this content was already paid
    /// through a fast prover, under any id, settles that advance and returns
    /// `true`: the transfer must not be paid again.
    pub(crate) fn settle_advance(&mut self, transfer: &InitTransferMessage) -> bool {
        let content_hash = content_hash(transfer);
        let Some(unconfirmed) = self.fast_provers.unconfirmed_transfers.get(&content_hash) else {
            return false;
        };
        require!(
            unconfirmed.paid,
            BridgeError::FastTransferInProgress.as_ref()
        );

        self.remove_advance(&content_hash);
        env::log_str(
            &OmniBridgeEvent::FastTransferConfirmedEvent {
                transfer_id: transfer_id_of(transfer),
                fast_transfer_id: unconfirmed.transfer_id,
                content_hash: content_hash.into(),
                prover_account_id: unconfirmed.prover_account_id,
                usd: unconfirmed.usd,
            }
            .to_log_string(),
        );
        true
    }

    /// Called before a payout through the secure prover: panics if a fast prover
    /// paid other content under this id and that advance is still open.
    pub(crate) fn assert_no_fast_transfer_conflict(&self, transfer_id: &TransferId) {
        let advance = self
            .fast_provers
            .fast_transfer_ids
            .get(transfer_id)
            .and_then(|fast| {
                self.fast_provers
                    .unconfirmed_transfers
                    .get(&fast.content_hash)
            });
        if let Some(advance) = advance {
            // With another id it is a later payout of the same content.
            require!(
                advance.released || advance.transfer_id != *transfer_id,
                BridgeError::FastTransferConflict.as_ref()
            );
        }
    }

    /// Called with a transfer proven by the secure prover: its id needs no fast
    /// record any more. Logs an event if the fast prover saw another transfer
    /// under this id, which means a reorg.
    pub(crate) fn close_fast_transfer_id(&mut self, transfer: &InitTransferMessage) {
        let transfer_id = transfer_id_of(transfer);
        let Some(fast) = self.remove_fast_transfer_id(&transfer_id) else {
            return;
        };

        let content_hash = content_hash(transfer);
        if fast.content_hash != content_hash {
            env::log_str(
                &OmniBridgeEvent::FastTransferReorgedEvent {
                    transfer_id,
                    fast_content_hash: fast.content_hash.into(),
                    content_hash: content_hash.into(),
                }
                .to_log_string(),
            );
        }
    }

    /// Uses the limits of the fast prover for `transfer` and records the
    /// advance. Returns the storage cost.
    fn open_advance(
        &mut self,
        chain_kind: ChainKind,
        prover_account_id: AccountId,
        transfer: &InitTransferMessage,
        content_hash: CryptoHash,
        storage_owner: &AccountId,
    ) -> NearToken {
        let index = self
            .fast_prover_index(chain_kind, &prover_account_id)
            .near_expect(BridgeError::FastProverNotRegistered);

        let transfer_id = transfer_id_of(transfer);
        require!(
            !self.is_transfer_finalised(transfer_id),
            BridgeError::TransferAlreadyFinalised.as_ref()
        );
        require!(
            self.fast_provers
                .fast_transfer_ids
                .get(&transfer_id)
                .is_none(),
            BridgeError::FastTransferAlreadyPaid.as_ref()
        );
        // Either an equal transfer or, after a reorg, this one with a new nonce.
        require!(
            self.fast_provers
                .unconfirmed_transfers
                .get(&content_hash)
                .is_none(),
            BridgeError::FastTransferSameContentUnconfirmed.as_ref()
        );

        let usd = self
            .transfer_usd_value(
                chain_kind,
                &transfer.token,
                transfer.amount.0,
                transfer.fee.native_fee.0,
            )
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
            &content_hash,
            &UnconfirmedTransfer {
                chain_kind,
                transfer_id,
                prover_account_id: key.1,
                usd: U128(usd),
                released: false,
                // Only `ft_transfer_call` can be refused.
                paid: transfer.msg.is_empty(),
                storage_owner: storage_owner.clone(),
            },
        );
        self.fast_provers.fast_transfer_ids.insert(
            &transfer_id,
            &FastTransferId {
                content_hash,
                storage_owner: storage_owner.clone(),
            },
        );
        env::storage_byte_cost()
            .saturating_mul(env::storage_usage().saturating_sub(storage_usage).into())
    }

    fn release_limit(&mut self, unconfirmed: &UnconfirmedTransfer) {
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
    }

    fn remove_advance(&mut self, content_hash: &CryptoHash) {
        let storage_usage = env::storage_usage();
        let Some(unconfirmed) = self.fast_provers.unconfirmed_transfers.remove(content_hash) else {
            return;
        };
        self.refund_storage(&unconfirmed.storage_owner, storage_usage);
        self.release_limit(&unconfirmed);
    }

    fn remove_fast_transfer_id(&mut self, transfer_id: &TransferId) -> Option<FastTransferId> {
        let storage_usage = env::storage_usage();
        let fast = self.fast_provers.fast_transfer_ids.remove(transfer_id)?;
        self.refund_storage(&fast.storage_owner, storage_usage);
        Some(fast)
    }

    /// Returns the cost of the storage freed since `usage_before`.
    fn refund_storage(&mut self, storage_owner: &AccountId, usage_before: u64) {
        let refund = env::storage_byte_cost()
            .saturating_mul(usage_before.saturating_sub(env::storage_usage()).into());

        if let Some(mut storage) = self.accounts_balances.get(storage_owner) {
            storage.available = storage.available.saturating_add(refund);
            self.accounts_balances.insert(storage_owner, &storage);
        }
    }

    /// The outcome of a fast payout is known. If the recipient refused the tokens,
    /// there is no advance any more.
    fn finish_fast_payout(
        &mut self,
        transfer_message: TransferMessage,
        fee_recipient: &AccountId,
        refused: bool,
        lock_actions: &[LockAction],
        content_hash: &CryptoHash,
    ) {
        self.resolve_send_tokens(&transfer_message, fee_recipient, refused, lock_actions);

        if refused {
            self.remove_advance(content_hash);
            self.remove_fast_transfer_id(&transfer_message.get_transfer_id());
            env::log_str(
                &OmniBridgeEvent::FailedFastFinTransferEvent {
                    transfer_message,
                    content_hash: (*content_hash).into(),
                }
                .to_log_string(),
            );
            return;
        }

        // Settled already if it was not an `ft_transfer_call`, and the secure proof
        // came before this callback.
        let Some(mut unconfirmed) = self.fast_provers.unconfirmed_transfers.get(content_hash)
        else {
            return;
        };
        unconfirmed.paid = true;
        self.fast_provers
            .unconfirmed_transfers
            .insert(content_hash, &unconfirmed);
        env::log_str(
            &OmniBridgeEvent::FastFinTransferEvent {
                transfer_message,
                content_hash: (*content_hash).into(),
                prover_account_id: unconfirmed.prover_account_id,
            }
            .to_log_string(),
        );
    }

    fn assert_fast_transfers_not_paused(&self, chain_kind: ChainKind) {
        require!(
            !self.fast_provers.paused_chains.contains(&chain_kind),
            BridgeError::FastTransfersPaused.as_ref()
        );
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

    /// Everything the bridge pays out: the amount, which includes the token fee,
    /// and the native fee. `None` if a price is missing.
    fn transfer_usd_value(
        &self,
        chain_kind: ChainKind,
        token: &OmniAddress,
        amount: u128,
        native_fee: u128,
    ) -> Option<u128> {
        let usd = self.token_usd_value(token, amount)?;
        if native_fee == 0 {
            return Some(usd);
        }
        let native_token = get_native_token_address(chain_kind).ok()?;
        Some(usd.saturating_add(self.token_usd_value(&native_token, native_fee)?))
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

/// Hash of the transfer without its nonce. Not unique: it only matches a fast
/// payout with a deposit. `emitter_address` is left out because it is always the
/// chain's factory. The fields are listed so that a new one is not missed.
pub(crate) fn content_hash(transfer: &InitTransferMessage) -> CryptoHash {
    let InitTransferMessage {
        origin_nonce: _,
        token,
        amount,
        recipient,
        fee: Fee { fee, native_fee },
        sender,
        msg,
        emitter_address: _,
    } = transfer;

    env::sha256_array(
        borsh::to_vec(&(token, amount, recipient, fee, native_fee, sender, msg))
            .near_expect(BridgeError::Borsh),
    )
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
