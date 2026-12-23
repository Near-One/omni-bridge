//! A chain may have a fast prover, with a weaker finality than its secure prover
//! (`Contract::provers`). A payout through it is an advance: the secure prover must
//! still confirm the deposit. Each token has a limit on the advances that are not
//! confirmed, so the most that the bridge can lose is the sum of the limits.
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

/// In the smallest units of the token on NEAR.
#[near(serializers = [borsh, json])]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FastLimit {
    pub limit: U128,
    /// The sum of the open advances.
    pub used: U128,
}

#[near(serializers = [borsh])]
pub struct FastProvers {
    /// A fast prover must check that the event is in the source chain at the time
    /// of the call: a proof from before a reorg must not pass.
    pub provers: LookupMap<ChainKind, AccountId>,
    /// By the address of the token on the source chain. A token without a limit has no
    /// fast path.
    pub limits: LookupMap<OmniAddress, FastLimit>,
    /// Open advances by content hash, with the nonce that each one holds.
    pub advances: UnorderedMap<CryptoHash, TransferId>,
}

impl FastProvers {
    pub(crate) fn new() -> Self {
        Self {
            provers: LookupMap::new(StorageKey::FastProvers),
            limits: LookupMap::new(StorageKey::FastLimits),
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

        // Another deposit with the same content, or this one after a reorg.
        require!(
            self.fast_provers
                .advances
                .insert(&content_hash(&message), &message.get_transfer_id())
                .is_none(),
            BridgeError::FastTransferNotConfirmed.as_ref()
        );
        for (token, amount) in amounts(&message) {
            let mut limit = self.fast_provers.limits.get(&token).unwrap_or_default();
            limit.used.0 = limit.used.0.saturating_add(amount);
            require!(
                limit.used.0 <= limit.limit.0,
                BridgeError::FastLimitExceeded.as_ref()
            );
            self.fast_provers.limits.insert(&token, &limit);
        }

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
            if self.get_advance(&transfer_message) == Some(id) {
                self.close_advance(&transfer_message);
                self.remove_fin_transfer(&id, storage_owner);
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
    pub fn set_fast_limit(&mut self, token: OmniAddress, limit: U128) {
        let used = self.get_fast_limit(&token).used;
        self.fast_provers
            .limits
            .insert(&token, &FastLimit { limit, used });
    }

    pub fn get_fast_prover(&self, chain_kind: ChainKind) -> Option<AccountId> {
        self.fast_provers.provers.get(&chain_kind)
    }

    pub fn get_fast_limit(&self, token: &OmniAddress) -> FastLimit {
        self.fast_provers.limits.get(token).unwrap_or_default()
    }

    /// The nonces that the open advances hold: these transfers need `fin_transfer`.
    pub fn get_fast_advances(&self, from_index: u64, limit: u64) -> Vec<TransferId> {
        let ids = self.fast_provers.advances.values_as_vector();
        (from_index..ids.len().min(from_index.saturating_add(limit)))
            .filter_map(|index| ids.get(index))
            .collect()
    }
}

impl Contract {
    /// Called with a transfer proven by the secure prover. Returns whether it was
    /// already paid through the fast prover: then its nonce is finalised now.
    pub(crate) fn confirm_advance(&mut self, message: &TransferMessage) -> bool {
        let Some(held_id) = self.get_advance(message) else {
            return false;
        };

        let id = message.get_transfer_id();
        if id != held_id {
            // Panics if the nonce is used, also by another advance.
            self.add_fin_transfer(&id);
            self.finalised_transfers.remove(&held_id);
        }
        self.close_advance(message);
        true
    }

    fn get_advance(&self, message: &TransferMessage) -> Option<TransferId> {
        self.fast_provers.advances.get(&content_hash(message))
    }

    fn close_advance(&mut self, message: &TransferMessage) {
        self.fast_provers.advances.remove(&content_hash(message));
        for (token, amount) in amounts(message) {
            let mut limit = self.get_fast_limit(&token);
            limit.used.0 = limit.used.0.saturating_sub(amount);
            self.fast_provers.limits.insert(&token, &limit);
        }
    }

    fn fast_prover(&self, chain_kind: ChainKind) -> AccountId {
        self.get_fast_prover(chain_kind)
            .near_expect(BridgeError::FastProverNotSet)
    }
}

/// What the bridge pays out. The amount includes the token fee.
fn amounts(message: &TransferMessage) -> Vec<(OmniAddress, u128)> {
    let mut amounts = vec![(message.token.clone(), message.amount.0)];
    if message.fee.native_fee.0 > 0 {
        let native_token = get_native_token_address(message.get_origin_chain())
            .near_expect(BridgeError::FailedToGetNativeTokenAddress);
        amounts.push((native_token, message.fee.native_fee.0));
    }
    amounts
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
