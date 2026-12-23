//! A chain may have a fast prover, with a weaker finality than its secure prover
//! (`Contract::provers`). A payout through it is an advance: the secure prover must
//! still confirm the deposit. One USD limit bounds all the advances that are not
//! confirmed, on all chains: this is the most that the bridge can lose.
//!
//! A reorg may give the same deposit another nonce, so an advance is recorded by the
//! content of the transfer without the nonce. It also holds the nonce that the fast
//! prover saw: the nonce is finalised, and nothing else can be paid under it. The
//! secure proof of the same content closes the advance without a payout, and if the
//! nonce has changed, finalises the new one and frees the old one.
//!
//! What the contract cannot sort out is not paid, and the DAO resolves it by
//! `fin_transfer_as_dao`, e.g. with the message that the fast prover saw.

use near_plugins::{access_control_any, pause, AccessControllable, Pausable};
use near_sdk::collections::{LookupMap, UnorderedMap};
use near_sdk::json_types::U128;
use near_sdk::{env, near, require, AccountId, CryptoHash, Promise, PromiseOrValue};
use omni_types::errors::BridgeError;
use omni_types::locker_args::{FinTransferArgs, StorageDepositAction};
use omni_types::near_events::OmniBridgeEvent;
use omni_types::prover_result::{ProofMessage, ProverResult};
use omni_types::{
    get_native_token_address, ChainKind, Nonce, OmniAddress, TransferId, TransferMessage,
};
use omni_utils::macros::trusted_relayer;
use omni_utils::near_expect::NearExpect;

use crate::token_lock::LockAction;
use crate::{
    ext_omni_prover_proxy, Contract, ContractExt, Role, StorageKey, FIN_TRANSFER_CALLBACK_GAS,
    NO_DEPOSIT, VERIFY_PROOF_GAS,
};

/// `usd = amount * price / PRICE_SCALE`, where `usd` is USD * 10^6 and `amount` is
/// in the smallest units of the token on NEAR.
const PRICE_SCALE: u128 = 1_000_000_000_000_000_000_000_000;

#[near(serializers = [borsh])]
pub struct Advance {
    /// The nonce that the fast prover saw, held by this advance.
    pub transfer_id: TransferId,
    pub usd: u128,
}

#[near(serializers = [borsh])]
pub struct FastProvers {
    /// A fast prover must check that the event is in the source chain at the time
    /// of the call: a proof from before a reorg must not pass.
    pub provers: LookupMap<ChainKind, AccountId>,
    /// By the token on its origin chain. A token without a price has no fast path.
    pub prices: LookupMap<OmniAddress, u128>,
    pub usd_limit: u128,
    /// The sum of the open advances.
    pub usd_used: u128,
    /// Open advances by content hash.
    pub advances: UnorderedMap<CryptoHash, Advance>,
}

impl FastProvers {
    pub(crate) fn new() -> Self {
        Self {
            provers: LookupMap::new(StorageKey::FastProvers),
            prices: LookupMap::new(StorageKey::FastPrices),
            usd_limit: 0,
            usd_used: 0,
            advances: UnorderedMap::new(StorageKey::FastAdvances),
        }
    }
}

#[trusted_relayer]
#[near]
impl Contract {
    /// Pays a transfer to NEAR through the fast prover. The usual `fin_transfer`
    /// must follow, to close the advance.
    #[payable]
    #[trusted_relayer]
    #[pause(name = "fin_transfer", except(roles(Role::DAO)))]
    pub fn fin_transfer_fast(&mut self, #[serializer(borsh)] args: FinTransferArgs) -> Promise {
        require!(
            args.storage_deposit_actions.len() <= 3,
            BridgeError::InvalidStorageAccountsLen.as_ref()
        );
        let mut main_promise = ext_omni_prover_proxy::ext(self.fast_prover(args.chain_kind))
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
                ),
        )
    }

    #[private]
    #[payable]
    #[allow(clippy::needless_pass_by_value)]
    pub fn fin_transfer_fast_callback(
        &mut self,
        #[serializer(borsh)] storage_deposit_actions: &Vec<StorageDepositAction>,
        #[serializer(borsh)] predecessor_account_id: AccountId,
        #[serializer(borsh)] chain_kind: ChainKind,
    ) -> PromiseOrValue<Nonce> {
        // It may have been disabled while the proof was being verified.
        self.fast_prover(chain_kind);

        let Ok(ProverResult::InitTransfer(transfer)) = Self::decode_prover_result(0) else {
            env::panic_str(BridgeError::InvalidProofMessage.to_string().as_str())
        };
        transfer
            .validate_chain(chain_kind, self.factories.get(&chain_kind).as_ref())
            .unwrap_or_else(|err| env::panic_str(err.to_string().as_str()));

        let message = self.build_transfer_message(transfer);
        let OmniAddress::Near(recipient) = message.recipient.clone() else {
            env::panic_str(
                BridgeError::FastTransferRecipientNotNear
                    .to_string()
                    .as_str(),
            )
        };

        let usd = self.usd_value(&message);
        self.fast_provers.usd_used = self.fast_provers.usd_used.saturating_add(usd);
        require!(
            self.fast_provers.usd_used <= self.fast_provers.usd_limit,
            BridgeError::FastLimitExceeded.as_ref()
        );
        let advance = Advance {
            transfer_id: message.get_transfer_id(),
            usd,
        };
        // Another deposit with the same content, or this one after a reorg.
        require!(
            self.fast_provers
                .advances
                .insert(&content_hash(&message), &advance)
                .is_none(),
            BridgeError::FastTransferNotConfirmed.as_ref()
        );

        self.process_fin_transfer_to_near(
            recipient,
            &predecessor_account_id,
            message,
            storage_deposit_actions,
            true,
        )
        .into()
    }

    /// `fin_transfer_send_tokens_callback` of a payout through the fast prover.
    #[private]
    #[allow(clippy::ptr_arg)]
    pub fn fast_transfer_send_tokens_callback(
        &mut self,
        #[serializer(borsh)] transfer_message: TransferMessage,
        #[serializer(borsh)] fee_recipient: &AccountId,
        #[serializer(borsh)] is_ft_transfer_call: bool,
        #[serializer(borsh)] storage_owner: &AccountId,
        #[serializer(borsh)] lock_actions: &Vec<LockAction>,
    ) {
        let refused = Self::is_refund_required(is_ft_transfer_call);
        self.resolve_send_tokens(&transfer_message, fee_recipient, refused, lock_actions);

        let event = if refused {
            // If the advance is closed already, the nonce is not ours to free.
            let id = transfer_message.get_transfer_id();
            let hash = content_hash(&transfer_message);
            if let Some(advance) = self.fast_provers.advances.get(&hash) {
                if advance.transfer_id == id {
                    self.close_advance(&hash, &advance);
                    self.remove_fin_transfer(&id, storage_owner);
                }
            }
            OmniBridgeEvent::FailedFinTransferEvent { transfer_message }
        } else {
            OmniBridgeEvent::FastFinTransferEvent { transfer_message }
        };
        env::log_str(&event.to_log_string());
    }

    #[access_control_any(roles(Role::DAO))]
    pub fn set_fast_prover(&mut self, chain_kind: ChainKind, account_id: AccountId) {
        self.fast_provers.provers.insert(&chain_kind, &account_id);
    }

    /// Stops fast payouts. The secure prover still pays and closes the advances.
    #[access_control_any(roles(Role::DAO, Role::FastTransferPauser))]
    pub fn disable_fast_prover(&mut self, chain_kind: ChainKind) {
        self.fast_provers.provers.remove(&chain_kind);
    }

    #[access_control_any(roles(Role::DAO))]
    pub fn set_fast_limit(&mut self, usd_limit: U128) {
        self.fast_provers.usd_limit = usd_limit.0;
    }

    /// Without a price the token has no fast path. A price that is too low makes the
    /// limit weaker, so it is better to set it with a margin.
    #[access_control_any(roles(Role::DAO))]
    pub fn set_fast_price(&mut self, token: OmniAddress, price: Option<U128>) {
        match price {
            Some(price) => self.fast_provers.prices.insert(&token, &price.0),
            None => self.fast_provers.prices.remove(&token),
        };
    }

    pub fn get_fast_prover(&self, chain_kind: ChainKind) -> Option<AccountId> {
        self.fast_provers.provers.get(&chain_kind)
    }

    /// The USD limit and how much of it is used.
    pub fn get_fast_limit(&self) -> (U128, U128) {
        (
            self.fast_provers.usd_limit.into(),
            self.fast_provers.usd_used.into(),
        )
    }

    pub fn get_fast_price(&self, token: &OmniAddress) -> Option<U128> {
        self.fast_provers.prices.get(token).map(U128)
    }

    /// The nonces that the open advances hold: these transfers need `fin_transfer`.
    pub fn get_fast_advances(&self, from_index: u64, limit: u64) -> Vec<TransferId> {
        let advances = self.fast_provers.advances.values_as_vector();
        (from_index..advances.len().min(from_index.saturating_add(limit)))
            .filter_map(|index| Some(advances.get(index)?.transfer_id))
            .collect()
    }
}

impl Contract {
    /// Called with a transfer proven by the secure prover. Returns whether it was
    /// already paid through the fast prover: then its nonce is finalised now.
    pub(crate) fn confirm_advance(&mut self, message: &TransferMessage) -> bool {
        let hash = content_hash(message);
        let Some(advance) = self.fast_provers.advances.get(&hash) else {
            return false;
        };

        let id = message.get_transfer_id();
        if id != advance.transfer_id {
            // Panics if the nonce is used, also by another advance.
            self.add_fin_transfer(&id);
            self.finalised_transfers.remove(&advance.transfer_id);
        }
        self.close_advance(&hash, &advance);
        true
    }

    fn close_advance(&mut self, hash: &CryptoHash, advance: &Advance) {
        self.fast_provers.advances.remove(hash);
        self.fast_provers.usd_used = self.fast_provers.usd_used.saturating_sub(advance.usd);
    }

    /// Of all that the bridge pays out: the amount, which includes the token fee, and
    /// the native fee. Rounded up, and an overflow exceeds any limit.
    fn usd_value(&self, message: &TransferMessage) -> u128 {
        let usd = |token: &OmniAddress, amount: u128| {
            let price = self.fast_provers.prices.get(token);
            amount
                .checked_mul(price.near_expect(BridgeError::FastPriceNotSet))
                .map_or(u128::MAX, |usd| usd.div_ceil(PRICE_SCALE))
        };

        let mut total = usd(&message.token, message.amount.0);
        if message.fee.native_fee.0 > 0 {
            let native_token = get_native_token_address(message.get_origin_chain())
                .near_expect(BridgeError::FailedToGetNativeTokenAddress);
            total = total.saturating_add(usd(&native_token, message.fee.native_fee.0));
        }
        total
    }

    fn fast_prover(&self, chain_kind: ChainKind) -> AccountId {
        self.get_fast_prover(chain_kind)
            .near_expect(BridgeError::FastProverNotSet)
    }
}

/// Everything but the nonces. Not unique: it only matches an advance with a deposit.
fn content_hash(message: &TransferMessage) -> CryptoHash {
    let content = (
        &message.token,
        message.amount.0,
        &message.recipient,
        message.fee.fee.0,
        message.fee.native_fee.0,
        &message.sender,
        &message.msg,
    );
    env::sha256_array(borsh::to_vec(&content).near_expect(BridgeError::Borsh))
}
