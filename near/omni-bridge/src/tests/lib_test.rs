use std::collections::HashMap;
use std::str::FromStr;

use near_contract_standards::storage_management::StorageBalance;
use near_plugins::AccessControllable;
use near_sdk::{
    borsh,
    json_types::{U128, U64},
    serde_json,
    test_utils::VMContextBuilder,
    test_vm_config, testing_env, AccountId, NearToken, PromiseOrValue, PromiseResult,
    RuntimeFeesConfig,
};
use omni_types::{
    locker_args::{BindTokenArgs, DeployTokenArgs, StorageDepositAction},
    prover_result::{DeployTokenMessage, FinTransferMessage, InitTransferMessage, ProverResult},
    sol_address::SolAddress,
    BridgeOnTransferMsg, ChainKind, EvmAddress, Fee, InitTransferMsg, Nonce, OmniAddress,
    TransferId, TransferMessage,
};

use crate::{
    storage::{Decimals, TransferMessageStorage, TransferMessageStorageValue},
    token_lock::LockAction,
};
use crate::{Contract, Role};

const DEFAULT_NONCE: Nonce = 0;
const DEFAULT_MPC_SIGNER_ACCOUNT: &str = "mpc_signer.testnet";
const DEFAULT_WNEAR_ACCOUNT: &str = "wnear.testnet";

const DEFAULT_NEAR_USER_ACCOUNT: &str = "user.testnet";
const DEFAULT_UNPRIVILEGED_ACCOUNT: &str = "unprivileged.testnet";
const DEFAULT_FT_CONTRACT_ACCOUNT: &str = "ft_contract.testnet";
const DEFAULT_ETH_USER_ADDRESS: &str = "0x1234567890123456789012345678901234567890";
const DEFAULT_ETH_TOKEN_ADDRESS: &str = "0x0000000000000000000000000000000000000001";
const DEFAULT_TRANSFER_AMOUNT: u128 = 100;
const DEFAULT_TRANSFER_FEE: u128 = 10;
const NEP141_DEPOSIT: NearToken = NearToken::from_yoctonear(1_250_000_000_000_000_000_000);

fn setup_test_env(
    predecessor_account_id: AccountId,
    attached_deposit: NearToken,
    promise_results: Option<Vec<PromiseResult>>,
) {
    let context = VMContextBuilder::new()
        .predecessor_account_id(predecessor_account_id)
        .attached_deposit(attached_deposit)
        .signer_account_id(DEFAULT_NEAR_USER_ACCOUNT.parse().unwrap())
        .build();

    if let Some(results) = promise_results {
        testing_env!(
            context,
            test_vm_config(),
            RuntimeFeesConfig::test(),
            HashMap::default(),
            results,
        );
    } else {
        testing_env!(context);
    }
}

fn setup_contract(mpc_signer_id: String, wnear_id: String) -> Contract {
    setup_test_env(
        AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).unwrap(),
        NearToken::from_yoctonear(0),
        None,
    );
    Contract::new(
        AccountId::try_from(mpc_signer_id).expect("Invalid default mpc signer ID"),
        AccountId::try_from(wnear_id).expect("Invalid default wnear ID"),
    )
}

fn get_default_contract() -> Contract {
    setup_contract(
        DEFAULT_MPC_SIGNER_ACCOUNT.to_string(),
        DEFAULT_WNEAR_ACCOUNT.to_string(),
    )
}

fn run_storage_deposit(
    contract: &mut Contract,
    account_id: AccountId,
    storage_deposit_balance: NearToken,
) {
    setup_test_env(account_id.clone(), storage_deposit_balance, None);
    contract.storage_deposit(Some(account_id));
}

fn get_init_transfer_msg(recipient: &str, fee: u128, native_token_fee: u128) -> InitTransferMsg {
    InitTransferMsg {
        recipient: OmniAddress::Eth(EvmAddress::from_str(recipient).unwrap()),
        fee: U128(fee),
        native_token_fee: U128(native_token_fee),
        msg: None,
        external_id: None,
    }
}

fn run_ft_on_transfer(
    contract: &mut Contract,
    sender_id: String,
    token_id: String,
    amount: U128,
    attached_deposit: Option<NearToken>,
    msg: &BridgeOnTransferMsg,
) {
    let sender_id = AccountId::try_from(sender_id).expect("Invalid sender ID");
    let token_id = AccountId::try_from(token_id).expect("Invalid token ID");

    let attached_deposit = if let Some(deplosit) = attached_deposit {
        deplosit
    } else {
        let min_storage_balance = contract.required_balance_for_account();
        let init_transfer_balance = contract.required_balance_for_init_transfer(None);
        min_storage_balance.saturating_add(init_transfer_balance)
    };

    run_storage_deposit(contract, sender_id.clone(), attached_deposit);
    setup_test_env(token_id.clone(), NearToken::from_yoctonear(0), None);

    let msg = serde_json::to_string(msg).expect("Failed to serialize transfer message");

    contract.ft_on_transfer(sender_id, amount, msg);
}

fn run_ft_on_transfer_legacy(
    contract: &mut Contract,
    sender_id: String,
    token_id: String,
    amount: U128,
    attached_deposit: Option<NearToken>,
    msg: &InitTransferMsg,
) {
    let sender_id = AccountId::try_from(sender_id).expect("Invalid sender ID");
    let token_id = AccountId::try_from(token_id).expect("Invalid token ID");

    let attached_deposit = if let Some(deposit) = attached_deposit {
        deposit
    } else {
        let min_storage_balance = contract.required_balance_for_account();
        let init_transfer_balance = contract.required_balance_for_init_transfer(None);
        min_storage_balance.saturating_add(init_transfer_balance)
    };

    run_storage_deposit(contract, sender_id.clone(), attached_deposit);
    setup_test_env(token_id.clone(), NearToken::from_yoctonear(0), None);

    let msg = serde_json::to_string(msg).expect("Failed to serialize transfer message");

    contract.ft_on_transfer(sender_id, amount, msg);
}

#[test]
fn test_initialize_contract() {
    let contract = get_default_contract();

    assert_eq!(contract.mpc_signer, DEFAULT_MPC_SIGNER_ACCOUNT);
    assert_eq!(contract.current_origin_nonce, DEFAULT_NONCE);
    assert_eq!(contract.wnear_account_id, DEFAULT_WNEAR_ACCOUNT);
}

#[test]
fn test_init_transfer_nonce_increment() {
    let mut contract = get_default_contract();

    run_ft_on_transfer(
        &mut contract,
        DEFAULT_NEAR_USER_ACCOUNT.to_string(),
        DEFAULT_FT_CONTRACT_ACCOUNT.to_string(),
        U128(100),
        None,
        &BridgeOnTransferMsg::InitTransfer(get_init_transfer_msg(DEFAULT_ETH_USER_ADDRESS, 0, 0)),
    );

    assert_eq!(contract.current_origin_nonce, DEFAULT_NONCE + 1);
}

#[test]
fn test_init_transfer_stored_transfer_message() {
    let mut contract = get_default_contract();

    let msg = get_init_transfer_msg(DEFAULT_ETH_USER_ADDRESS, 0, 0);
    run_ft_on_transfer(
        &mut contract,
        DEFAULT_NEAR_USER_ACCOUNT.to_string(),
        DEFAULT_FT_CONTRACT_ACCOUNT.to_string(),
        U128(DEFAULT_TRANSFER_AMOUNT),
        None,
        &BridgeOnTransferMsg::InitTransfer(msg.clone()),
    );

    let stored_transfer = contract.get_transfer_message(TransferId {
        origin_chain: ChainKind::Near,
        origin_nonce: contract.current_origin_nonce,
    });
    assert_eq!(
        stored_transfer.recipient, msg.recipient,
        "Incorrect stored recipient"
    );
    assert_eq!(stored_transfer.fee.fee, msg.fee, "Incorrect stored fee");
    assert_eq!(
        stored_transfer.fee.native_fee, msg.native_token_fee,
        "Incorrect stored native fee"
    );
    assert_eq!(
        stored_transfer.sender,
        OmniAddress::Near(DEFAULT_NEAR_USER_ACCOUNT.parse().unwrap()),
        "Incorrect stored sender"
    );
    assert_eq!(
        stored_transfer.token,
        OmniAddress::Near(DEFAULT_FT_CONTRACT_ACCOUNT.parse().unwrap()),
        "Incorrect stored token"
    );
    assert_eq!(
        stored_transfer.amount,
        U128(DEFAULT_TRANSFER_AMOUNT),
        "Incorrect stored amount"
    );
}

#[test]
#[should_panic(expected = "ERR_INVALID_FEE")]
fn test_init_transfer_invalid_fee() {
    let mut contract = get_default_contract();
    run_ft_on_transfer(
        &mut contract,
        DEFAULT_NEAR_USER_ACCOUNT.to_string(),
        DEFAULT_FT_CONTRACT_ACCOUNT.to_string(),
        U128(DEFAULT_TRANSFER_AMOUNT),
        None,
        &BridgeOnTransferMsg::InitTransfer(get_init_transfer_msg(
            DEFAULT_ETH_USER_ADDRESS,
            DEFAULT_TRANSFER_AMOUNT + 1,
            0,
        )),
    );
}

#[test]
fn test_init_transfer_balance_updated() {
    let mut contract = get_default_contract();

    let min_storage_balance = contract.required_balance_for_account();
    let init_transfer_balance = contract.required_balance_for_init_transfer(None);
    let total_balance = min_storage_balance.saturating_add(init_transfer_balance);

    run_ft_on_transfer(
        &mut contract,
        DEFAULT_NEAR_USER_ACCOUNT.to_string(),
        DEFAULT_FT_CONTRACT_ACCOUNT.to_string(),
        U128(DEFAULT_TRANSFER_AMOUNT),
        Some(total_balance),
        &BridgeOnTransferMsg::InitTransfer(get_init_transfer_msg(DEFAULT_ETH_USER_ADDRESS, 0, 0)),
    );

    let storage_balance = contract
        .accounts_balances
        .get(&AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).unwrap())
        .unwrap();
    assert!(
        storage_balance.available < total_balance,
        "Expected storage balance must be deducted"
    );
}

#[test]
fn test_init_transfer_locks_other_tokens_for_deployed_token() {
    let mut contract = get_default_contract();
    let token_id: AccountId = "eth-token.testnet".parse().expect("Invalid token ID");
    let locked_amount = DEFAULT_TRANSFER_AMOUNT;

    contract.deployed_tokens.insert(&token_id);
    contract
        .deployed_tokens_v2
        .insert(&token_id, &ChainKind::Eth);
    contract
        .locked_tokens
        .insert(&(ChainKind::Sol, token_id.clone()), &0);
    contract
        .locked_tokens
        .insert(&(ChainKind::Near, token_id.clone()), &locked_amount);

    let solana_address: SolAddress = "2xNweLHLqbS9YpP3UyaPrxKqgqoC6yPBFyuLxA8qtgr4"
        .parse()
        .expect("Invalid Solana address");

    run_ft_on_transfer(
        &mut contract,
        DEFAULT_NEAR_USER_ACCOUNT.to_string(),
        token_id.to_string(),
        U128(locked_amount),
        None,
        &BridgeOnTransferMsg::InitTransfer(InitTransferMsg {
            recipient: OmniAddress::Sol(solana_address),
            fee: U128(0),
            native_token_fee: U128(0),
            msg: None,
            external_id: None,
        }),
    );

    assert_eq!(
        contract.get_locked_tokens(ChainKind::Near, token_id.clone()),
        Some(U128(locked_amount))
    );
    assert_eq!(
        contract.get_locked_tokens(ChainKind::Sol, token_id),
        Some(U128(locked_amount))
    );
}

#[test]
fn test_init_transfer_skips_other_token_lock_for_origin_chain() {
    let mut contract = get_default_contract();

    let token_id: AccountId = "eth-token.testnet".parse().expect("Invalid token ID");
    let locked_amount = DEFAULT_TRANSFER_AMOUNT;

    contract.deployed_tokens.insert(&token_id);
    contract
        .deployed_tokens_v2
        .insert(&token_id, &ChainKind::Eth);
    contract
        .locked_tokens
        .insert(&(ChainKind::Near, token_id.clone()), &locked_amount);

    run_ft_on_transfer(
        &mut contract,
        DEFAULT_NEAR_USER_ACCOUNT.to_string(),
        token_id.to_string(),
        U128(locked_amount),
        None,
        &BridgeOnTransferMsg::InitTransfer(get_init_transfer_msg(DEFAULT_ETH_USER_ADDRESS, 0, 0)),
    );

    assert_eq!(
        contract.get_locked_tokens(ChainKind::Near, token_id.clone()),
        Some(U128(locked_amount))
    );
    assert_eq!(contract.get_locked_tokens(ChainKind::Eth, token_id), None);
}

fn get_default_storage_deposit_actions() -> Vec<StorageDepositAction> {
    vec![StorageDepositAction {
        token_id: AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap(),
        account_id: AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).unwrap(),
        storage_deposit_amount: Some(NEP141_DEPOSIT.as_yoctonear()),
    }]
}

fn get_prover_result(recipient: Option<OmniAddress>) -> ProverResult {
    use std::str::FromStr;
    let recipient = recipient.unwrap_or(OmniAddress::Near(
        DEFAULT_NEAR_USER_ACCOUNT.parse().unwrap(),
    ));
    ProverResult::InitTransfer(InitTransferMessage {
        origin_nonce: DEFAULT_NONCE,
        token: OmniAddress::Near(
            AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap(),
        ),
        amount: U128(DEFAULT_TRANSFER_AMOUNT),
        recipient,
        fee: Fee {
            fee: U128(DEFAULT_TRANSFER_FEE),
            native_fee: U128(5),
        },
        sender: OmniAddress::Eth(EvmAddress::from_str(DEFAULT_ETH_USER_ADDRESS).unwrap()),
        msg: String::new(),
        emitter_address: OmniAddress::Eth(EvmAddress::from_str(DEFAULT_ETH_USER_ADDRESS).unwrap()),
    })
}

fn transfer_id_of(prover_result: &ProverResult) -> TransferId {
    let ProverResult::InitTransfer(message) = prover_result else {
        panic!("not an InitTransfer");
    };
    TransferId {
        origin_chain: message.sender.get_chain(),
        origin_nonce: message.origin_nonce,
    }
}

#[test]
fn test_fin_transfer_callback_near_success() {
    let mut contract = get_default_contract();

    contract.factories.insert(
        &ChainKind::Eth,
        &OmniAddress::Eth(EvmAddress::from_str(DEFAULT_ETH_USER_ADDRESS).unwrap()),
    );

    let native_token_address = OmniAddress::new_zero(ChainKind::Eth).unwrap();
    contract.token_address_to_id.insert(
        &native_token_address,
        &DEFAULT_FT_CONTRACT_ACCOUNT.parse().unwrap(),
    );
    let locked_amount = DEFAULT_TRANSFER_AMOUNT;
    contract.locked_tokens.insert(
        &(
            ChainKind::Eth,
            AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap(),
        ),
        &locked_amount,
    );
    contract.token_decimals.insert(
        &OmniAddress::Near(AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap()),
        &Decimals {
            decimals: 24,
            origin_decimals: 24,
        },
    );

    let storage_actions = vec![
        StorageDepositAction {
            token_id: AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap(),
            account_id: AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).unwrap(),
            storage_deposit_amount: Some(NEP141_DEPOSIT.as_yoctonear()),
        },
        StorageDepositAction {
            token_id: AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap(),
            account_id: AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).unwrap(),
            storage_deposit_amount: Some(NEP141_DEPOSIT.as_yoctonear()),
        },
        StorageDepositAction {
            token_id: AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap(),
            account_id: AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).unwrap(),
            storage_deposit_amount: Some(NEP141_DEPOSIT.as_yoctonear()),
        },
    ];

    let predecessor = AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).unwrap();

    let prover_result = get_prover_result(Some(OmniAddress::Near(
        DEFAULT_NEAR_USER_ACCOUNT.parse().unwrap(),
    )));

    setup_test_env(
        predecessor.clone(),
        NearToken::from_near(1),
        Some(vec![
            PromiseResult::Successful(borsh::to_vec(&prover_result).unwrap()),
            // Storage balance result for transfer recipient
            PromiseResult::Successful(
                serde_json::to_vec(&Some(StorageBalance {
                    total: NearToken::from_near(1),
                    available: NearToken::from_near(1),
                }))
                .unwrap(),
            ),
            // Storage balance result for fee recipient
            PromiseResult::Successful(
                serde_json::to_vec(&Some(StorageBalance {
                    total: NearToken::from_near(1),
                    available: NearToken::from_near(1),
                }))
                .unwrap(),
            ),
            // Storage balance result for native fee recipient
            PromiseResult::Successful(
                serde_json::to_vec(&Some(StorageBalance {
                    total: NearToken::from_near(1),
                    available: NearToken::from_near(1),
                }))
                .unwrap(),
            ),
        ]),
    );

    let result = contract.fin_transfer_callback(
        &storage_actions,
        predecessor.clone(),
        ChainKind::Eth,
        transfer_id_of(&prover_result),
    );

    assert!(matches!(result, PromiseOrValue::Promise(_)));
    assert_eq!(
        contract.get_locked_tokens(
            ChainKind::Eth,
            AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap(),
        ),
        Some(U128(0))
    );
}

#[test]
#[should_panic(expected = "ERR_INSUFFICIENT_LOCKED_TOKENS")]
fn test_fin_transfer_callback_near_fails_without_locked_tokens() {
    let mut contract = get_default_contract();
    contract.factories.insert(
        &ChainKind::Eth,
        &OmniAddress::Eth(EvmAddress::from_str(DEFAULT_ETH_USER_ADDRESS).unwrap()),
    );

    let native_token_address = OmniAddress::new_zero(ChainKind::Eth).unwrap();
    contract.token_address_to_id.insert(
        &native_token_address,
        &DEFAULT_FT_CONTRACT_ACCOUNT.parse().unwrap(),
    );
    contract.token_decimals.insert(
        &OmniAddress::Near(AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap()),
        &Decimals {
            decimals: 24,
            origin_decimals: 24,
        },
    );

    // Only 1 token locked while the transfer requires more.
    contract.locked_tokens.insert(
        &(
            ChainKind::Eth,
            AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap(),
        ),
        &1,
    );

    let storage_actions = vec![
        StorageDepositAction {
            token_id: AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap(),
            account_id: AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).unwrap(),
            storage_deposit_amount: Some(NEP141_DEPOSIT.as_yoctonear()),
        },
        StorageDepositAction {
            token_id: AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap(),
            account_id: AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).unwrap(),
            storage_deposit_amount: Some(NEP141_DEPOSIT.as_yoctonear()),
        },
        StorageDepositAction {
            token_id: AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap(),
            account_id: AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).unwrap(),
            storage_deposit_amount: Some(NEP141_DEPOSIT.as_yoctonear()),
        },
    ];

    let predecessor = AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).unwrap();

    let prover_result = get_prover_result(Some(OmniAddress::Near(
        DEFAULT_NEAR_USER_ACCOUNT.parse().unwrap(),
    )));

    setup_test_env(
        predecessor.clone(),
        NearToken::from_near(1),
        Some(vec![
            PromiseResult::Successful(borsh::to_vec(&prover_result).unwrap()),
            // Storage balance result for transfer recipient
            PromiseResult::Successful(
                serde_json::to_vec(&Some(StorageBalance {
                    total: NearToken::from_near(1),
                    available: NearToken::from_near(1),
                }))
                .unwrap(),
            ),
            // Storage balance result for fee recipient
            PromiseResult::Successful(
                serde_json::to_vec(&Some(StorageBalance {
                    total: NearToken::from_near(1),
                    available: NearToken::from_near(1),
                }))
                .unwrap(),
            ),
            // Storage balance result for native fee recipient
            PromiseResult::Successful(
                serde_json::to_vec(&Some(StorageBalance {
                    total: NearToken::from_near(1),
                    available: NearToken::from_near(1),
                }))
                .unwrap(),
            ),
        ]),
    );

    // Should panic because locked balance is insufficient.
    let _ = contract.fin_transfer_callback(
        &storage_actions,
        predecessor.clone(),
        ChainKind::Eth,
        transfer_id_of(&prover_result),
    );
}

#[test]
#[should_panic(expected = "ERR_TRANSFER_ID_MISMATCH")]
fn test_fin_transfer_callback_transfer_id_mismatch() {
    let mut contract = get_default_contract();
    contract.factories.insert(
        &ChainKind::Eth,
        &OmniAddress::Eth(EvmAddress::from_str(DEFAULT_ETH_USER_ADDRESS).unwrap()),
    );
    contract.token_decimals.insert(
        &OmniAddress::Near(AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap()),
        &Decimals {
            decimals: 24,
            origin_decimals: 24,
        },
    );
    let predecessor = AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).unwrap();
    let prover_result = get_prover_result(None);

    setup_test_env(
        predecessor.clone(),
        NearToken::from_near(1),
        Some(vec![PromiseResult::Successful(
            borsh::to_vec(&prover_result).unwrap(),
        )]),
    );

    let other_transfer_id = TransferId {
        origin_nonce: DEFAULT_NONCE + 1,
        ..transfer_id_of(&prover_result)
    };
    contract
        .fin_transfer_callback(
            &get_default_storage_deposit_actions(),
            predecessor,
            ChainKind::Eth,
            other_transfer_id,
        )
        .detach();
}

#[test]
fn test_fin_transfer_callback_non_near_success() {
    use std::str::FromStr;

    let mut contract = get_default_contract();
    contract.factories.insert(
        &ChainKind::Eth,
        &OmniAddress::Eth(EvmAddress::from_str(DEFAULT_ETH_USER_ADDRESS).unwrap()),
    );
    let storage_actions = get_default_storage_deposit_actions();
    let predecessor = AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).unwrap();

    // Create prover result with Solana recipient
    let solana_address: SolAddress = "2xNweLHLqbS9YpP3UyaPrxKqgqoC6yPBFyuLxA8qtgr4"
        .parse()
        .expect("Invalid Solana address");
    let sol_recipient = OmniAddress::Sol(solana_address);
    let prover_result = get_prover_result(Some(sol_recipient.clone()));

    let token_id: AccountId = DEFAULT_FT_CONTRACT_ACCOUNT.parse().unwrap();
    let locked_amount = DEFAULT_TRANSFER_AMOUNT;
    contract
        .locked_tokens
        .insert(&(ChainKind::Sol, token_id.clone()), &0);
    contract
        .locked_tokens
        .insert(&(ChainKind::Eth, token_id.clone()), &locked_amount);

    contract.token_decimals.insert(
        &OmniAddress::Near(AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap()),
        &Decimals {
            decimals: 24,
            origin_decimals: 24,
        },
    );

    setup_test_env(
        predecessor.clone(),
        NearToken::from_near(1),
        Some(vec![PromiseResult::Successful(
            borsh::to_vec(&prover_result).unwrap(),
        )]),
    );

    let result = contract.fin_transfer_callback(
        &storage_actions,
        predecessor.clone(),
        ChainKind::Eth,
        transfer_id_of(&prover_result),
    );

    // For non-NEAR recipients, should return u64 value of current_destination_nonce
    match result {
        PromiseOrValue::Value(nonce) => {
            assert_eq!(
                nonce,
                contract.get_current_destination_nonce(ChainKind::Sol)
            );

            // Verify transfer was stored correctly
            let stored_transfer = contract.get_transfer_message(TransferId {
                origin_chain: ChainKind::Eth,
                origin_nonce: DEFAULT_NONCE,
            });
            assert_eq!(stored_transfer.recipient, sol_recipient);
            assert_eq!(
                contract.get_locked_tokens(ChainKind::Eth, token_id.clone()),
                Some(U128(0))
            );
            assert_eq!(
                contract.get_locked_tokens(ChainKind::Sol, token_id),
                Some(U128(locked_amount))
            );
        }
        PromiseOrValue::Promise(_) => panic!("Expected Value variant, got Promise"),
    }
}

#[test]
fn test_claim_fee_decreases_locked_tokens_for_non_deployed_token() {
    let mut contract = get_default_contract();
    let token_id = AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap();
    let fee_recipient = AccountId::try_from("relayer.testnet".to_string()).unwrap();
    let destination_chain = ChainKind::Sol;
    let fee_amount: u128 = DEFAULT_TRANSFER_FEE;

    let solana_address: SolAddress = "2xNweLHLqbS9YpP3UyaPrxKqgqoC6yPBFyuLxA8qtgr4"
        .parse()
        .expect("Invalid Solana address");
    let token_address = OmniAddress::Sol(solana_address.clone());

    contract
        .factories
        .insert(&destination_chain, &token_address);
    contract
        .token_id_to_address
        .insert(&(destination_chain, token_id.clone()), &token_address);
    contract.token_decimals.insert(
        &token_address,
        &Decimals {
            decimals: 24,
            origin_decimals: 24,
        },
    );

    let transfer_message = TransferMessage {
        origin_nonce: DEFAULT_NONCE,
        token: OmniAddress::Near(token_id.clone()),
        amount: U128(DEFAULT_TRANSFER_AMOUNT),
        recipient: token_address.clone(),
        fee: Fee {
            fee: U128(fee_amount),
            native_fee: U128(0),
        },
        sender: OmniAddress::Near(DEFAULT_NEAR_USER_ACCOUNT.parse().unwrap()),
        msg: String::new(),
        destination_nonce: 1,
        origin_transfer_id: None,
    };
    let transfer_id = transfer_message.get_transfer_id();

    contract.pending_transfers.insert(
        &transfer_id,
        &TransferMessageStorage::V2(TransferMessageStorageValue {
            message: transfer_message,
            owner: DEFAULT_NEAR_USER_ACCOUNT.parse().unwrap(),
        }),
    );

    let locked_amount = DEFAULT_TRANSFER_AMOUNT;
    contract
        .locked_tokens
        .insert(&(destination_chain, token_id.clone()), &locked_amount);
    assert_eq!(
        contract.get_locked_tokens(destination_chain, token_id.clone()),
        Some(U128(locked_amount))
    );

    setup_test_env(fee_recipient.clone(), NearToken::from_near(0), None);

    let _ = contract.claim_fee_callback(
        &fee_recipient.clone(),
        destination_chain,
        Ok(ProverResult::FinTransfer(FinTransferMessage {
            transfer_id,
            fee_recipient: Some(fee_recipient),
            amount: U128(DEFAULT_TRANSFER_AMOUNT - fee_amount),
            emitter_address: token_address,
        })),
    );

    assert_eq!(
        contract.get_locked_tokens(destination_chain, token_id),
        Some(U128(locked_amount - fee_amount))
    );
}

#[test]
#[should_panic(expected = "ERR_INVALID_PROOF")]
fn test_fin_transfer_callback_invalid_proof() {
    let mut contract = get_default_contract();
    let storage_actions = get_default_storage_deposit_actions();
    let predecessor = AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).unwrap();

    testing_env!(
        VMContextBuilder::new()
            .predecessor_account_id(predecessor.clone())
            .attached_deposit(NearToken::from_near(1))
            .build(),
        test_vm_config(),
        RuntimeFeesConfig::test(),
        HashMap::default(),
        vec![PromiseResult::Failed],
    );

    contract
        .fin_transfer_callback(
            &storage_actions,
            predecessor,
            ChainKind::Eth,
            transfer_id_of(&get_prover_result(None)),
        )
        .detach();
}

#[test]
#[should_panic(expected = "ERR_UNKNOWN_FACTORY")]
fn test_fin_transfer_callback_unknown_factory() {
    let mut contract = get_default_contract();
    let storage_actions = get_default_storage_deposit_actions();
    let predecessor = AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).unwrap();

    // Don't add factory to make it fail

    testing_env!(
        VMContextBuilder::new()
            .predecessor_account_id(predecessor.clone())
            .attached_deposit(NearToken::from_near(1))
            .build(),
        test_vm_config(),
        RuntimeFeesConfig::test(),
        HashMap::default(),
        vec![PromiseResult::Successful(
            borsh::to_vec(&get_prover_result(None)).unwrap()
        )],
    );

    contract
        .fin_transfer_callback(
            &storage_actions,
            predecessor,
            ChainKind::Eth,
            transfer_id_of(&get_prover_result(None)),
        )
        .detach();
}

#[test]
#[should_panic(expected = "ERR_PROOF_CHAIN_MISMATCH")]
fn test_fin_transfer_callback_proof_chain_mismatch() {
    let mut contract = get_default_contract();
    let storage_actions = get_default_storage_deposit_actions();
    let predecessor = AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).unwrap();

    // Both factories are registered; the proof is an Eth proof, but the prover
    // was selected for Base.
    contract.factories.insert(
        &ChainKind::Eth,
        &OmniAddress::Eth(EvmAddress::from_str(DEFAULT_ETH_USER_ADDRESS).unwrap()),
    );
    contract.factories.insert(
        &ChainKind::Base,
        &OmniAddress::Base(EvmAddress::from_str(DEFAULT_ETH_USER_ADDRESS).unwrap()),
    );

    setup_test_env(
        predecessor.clone(),
        NearToken::from_near(1),
        Some(vec![PromiseResult::Successful(
            borsh::to_vec(&get_prover_result(None)).unwrap(),
        )]),
    );

    contract
        .fin_transfer_callback(
            &storage_actions,
            predecessor,
            ChainKind::Base,
            transfer_id_of(&get_prover_result(None)),
        )
        .detach();
}

#[test]
#[should_panic(expected = "ERR_PROOF_CHAIN_MISMATCH")]
fn test_claim_fee_callback_proof_chain_mismatch() {
    let mut contract = get_default_contract();
    let fee_recipient = AccountId::try_from("relayer.testnet".to_string()).unwrap();
    let emitter = OmniAddress::Eth(EvmAddress::from_str(DEFAULT_ETH_USER_ADDRESS).unwrap());
    contract.factories.insert(&ChainKind::Eth, &emitter);

    setup_test_env(fee_recipient.clone(), NearToken::from_near(0), None);

    let _ = contract.claim_fee_callback(
        &fee_recipient.clone(),
        ChainKind::Arb,
        Ok(ProverResult::FinTransfer(FinTransferMessage {
            transfer_id: TransferId {
                origin_chain: ChainKind::Near,
                origin_nonce: DEFAULT_NONCE,
            },
            fee_recipient: Some(fee_recipient),
            amount: U128(DEFAULT_TRANSFER_AMOUNT),
            emitter_address: emitter,
        })),
    );
}

#[test]
#[should_panic(expected = "ERR_PROOF_CHAIN_MISMATCH")]
fn test_claim_fee_callback_transfer_destination_mismatch() {
    let mut contract = get_default_contract();
    let token_id = AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap();
    let fee_recipient = AccountId::try_from("relayer.testnet".to_string()).unwrap();
    let eth_factory = OmniAddress::Eth(EvmAddress::from_str(DEFAULT_ETH_USER_ADDRESS).unwrap());
    contract.factories.insert(&ChainKind::Eth, &eth_factory);

    // The stored transfer goes to Solana, but the FinTransfer proof comes from
    // the Eth factory through the Eth prover.
    let solana_address: SolAddress = "2xNweLHLqbS9YpP3UyaPrxKqgqoC6yPBFyuLxA8qtgr4"
        .parse()
        .expect("Invalid Solana address");
    let transfer_message = TransferMessage {
        origin_nonce: DEFAULT_NONCE,
        token: OmniAddress::Near(token_id.clone()),
        amount: U128(DEFAULT_TRANSFER_AMOUNT),
        recipient: OmniAddress::Sol(solana_address),
        fee: Fee {
            fee: U128(DEFAULT_TRANSFER_FEE),
            native_fee: U128(0),
        },
        sender: OmniAddress::Near(DEFAULT_NEAR_USER_ACCOUNT.parse().unwrap()),
        msg: String::new(),
        destination_nonce: 1,
        origin_transfer_id: None,
    };
    let transfer_id = transfer_message.get_transfer_id();
    contract.pending_transfers.insert(
        &transfer_id,
        &TransferMessageStorage::V2(TransferMessageStorageValue {
            message: transfer_message,
            owner: DEFAULT_NEAR_USER_ACCOUNT.parse().unwrap(),
        }),
    );

    setup_test_env(fee_recipient.clone(), NearToken::from_near(0), None);

    let _ = contract.claim_fee_callback(
        &fee_recipient.clone(),
        ChainKind::Eth,
        Ok(ProverResult::FinTransfer(FinTransferMessage {
            transfer_id,
            fee_recipient: Some(fee_recipient),
            amount: U128(DEFAULT_TRANSFER_AMOUNT - DEFAULT_TRANSFER_FEE),
            emitter_address: eth_factory,
        })),
    );
}

#[test]
fn test_fin_transfer_callback_refund_restores_locked_tokens() {
    use std::str::FromStr;

    let mut contract = get_default_contract();
    let token_id = AccountId::try_from(DEFAULT_FT_CONTRACT_ACCOUNT.to_string()).unwrap();
    contract
        .locked_tokens
        .insert(&(ChainKind::Eth, token_id.clone()), &0);
    let recipient =
        AccountId::try_from(DEFAULT_NEAR_USER_ACCOUNT.to_string()).expect("Invalid account");
    let fee_recipient = recipient.clone();

    let transfer_message = TransferMessage {
        origin_nonce: DEFAULT_NONCE,
        token: OmniAddress::Near(token_id.clone()),
        amount: U128(DEFAULT_TRANSFER_AMOUNT),
        recipient: OmniAddress::Near(recipient.clone()),
        fee: Fee {
            fee: U128(0),
            native_fee: U128(0),
        },
        sender: OmniAddress::Eth(EvmAddress::from_str(DEFAULT_ETH_USER_ADDRESS).unwrap()),
        msg: "refund".to_string(),
        destination_nonce: 1,
        origin_transfer_id: None,
    };

    setup_test_env(
        recipient.clone(),
        NearToken::from_near(0),
        Some(vec![PromiseResult::Successful(
            serde_json::to_vec(&U128(0)).unwrap(),
        )]),
    );

    let lock_actions = vec![LockAction::Unlocked {
        chain_kind: ChainKind::Eth,
        token_id: token_id.clone(),
        amount: DEFAULT_TRANSFER_AMOUNT,
    }];
    contract.fin_transfer_send_tokens_callback(
        transfer_message,
        &fee_recipient,
        true,
        &recipient,
        lock_actions,
    );

    assert_eq!(
        contract.get_locked_tokens(ChainKind::Eth, token_id),
        Some(U128(DEFAULT_TRANSFER_AMOUNT))
    );
}

fn get_eth_factory_address() -> OmniAddress {
    OmniAddress::Eth(EvmAddress::from_str(DEFAULT_ETH_USER_ADDRESS).unwrap())
}

fn get_eth_token_address() -> OmniAddress {
    OmniAddress::Eth(EvmAddress::from_str(DEFAULT_ETH_TOKEN_ADDRESS).unwrap())
}

fn run_bind_token_on_eth(contract: &mut Contract, token_id: &AccountId) {
    setup_test_env(
        DEFAULT_NEAR_USER_ACCOUNT.parse().unwrap(),
        NearToken::from_near(0),
        None,
    );
    contract.bind_token_callback(
        NearToken::from_near(1),
        ChainKind::Eth,
        Ok(ProverResult::DeployToken(DeployTokenMessage {
            token: token_id.clone(),
            token_address: get_eth_token_address(),
            decimals: 24,
            origin_decimals: 24,
            emitter_address: get_eth_factory_address(),
        })),
    );
}

fn run_fin_transfer_from_eth_to_near(contract: &mut Contract, token_id: &AccountId, amount: u128) {
    let recipient: AccountId = DEFAULT_NEAR_USER_ACCOUNT.parse().unwrap();
    let prover_result = ProverResult::InitTransfer(InitTransferMessage {
        origin_nonce: DEFAULT_NONCE,
        token: get_eth_token_address(),
        amount: U128(amount),
        recipient: OmniAddress::Near(recipient.clone()),
        fee: Fee::default(),
        sender: OmniAddress::Eth(EvmAddress::from_str(DEFAULT_ETH_USER_ADDRESS).unwrap()),
        msg: String::new(),
        emitter_address: get_eth_factory_address(),
    });
    let storage_actions = vec![StorageDepositAction {
        token_id: token_id.clone(),
        account_id: recipient.clone(),
        storage_deposit_amount: None,
    }];

    setup_test_env(
        recipient.clone(),
        NearToken::from_near(1),
        Some(vec![
            PromiseResult::Successful(borsh::to_vec(&prover_result).unwrap()),
            PromiseResult::Successful(
                serde_json::to_vec(&Some(StorageBalance {
                    total: NearToken::from_near(1),
                    available: NearToken::from_near(1),
                }))
                .unwrap(),
            ),
        ]),
    );

    let result = contract.fin_transfer_callback(
        &storage_actions,
        recipient,
        ChainKind::Eth,
        transfer_id_of(&prover_result),
    );
    assert!(matches!(result, PromiseOrValue::Promise(_)));
}

#[test]
fn test_bind_token_keeps_amount_locked_by_pre_bind_transfer() {
    let mut contract = get_default_contract();
    let token_id: AccountId = DEFAULT_FT_CONTRACT_ACCOUNT.parse().unwrap();
    contract
        .factories
        .insert(&ChainKind::Eth, &get_eth_factory_address());

    run_ft_on_transfer(
        &mut contract,
        DEFAULT_NEAR_USER_ACCOUNT.to_string(),
        token_id.to_string(),
        U128(DEFAULT_TRANSFER_AMOUNT),
        None,
        &BridgeOnTransferMsg::InitTransfer(get_init_transfer_msg(DEFAULT_ETH_USER_ADDRESS, 0, 0)),
    );
    assert_eq!(
        contract.get_locked_tokens(ChainKind::Eth, token_id.clone()),
        Some(U128(DEFAULT_TRANSFER_AMOUNT))
    );

    run_bind_token_on_eth(&mut contract, &token_id);
    assert_eq!(
        contract.get_locked_tokens(ChainKind::Eth, token_id.clone()),
        Some(U128(DEFAULT_TRANSFER_AMOUNT))
    );

    run_fin_transfer_from_eth_to_near(&mut contract, &token_id, DEFAULT_TRANSFER_AMOUNT);
    assert_eq!(
        contract.get_locked_tokens(ChainKind::Eth, token_id),
        Some(U128(0))
    );
}

#[test]
fn test_bind_token_keeps_amount_set_before_bind() {
    let mut contract = get_default_contract();
    let token_id: AccountId = DEFAULT_FT_CONTRACT_ACCOUNT.parse().unwrap();
    contract
        .factories
        .insert(&ChainKind::Eth, &get_eth_factory_address());
    contract.locked_tokens.insert(
        &(ChainKind::Eth, token_id.clone()),
        &DEFAULT_TRANSFER_AMOUNT,
    );

    run_bind_token_on_eth(&mut contract, &token_id);

    assert_eq!(
        contract.get_locked_tokens(ChainKind::Eth, token_id),
        Some(U128(DEFAULT_TRANSFER_AMOUNT))
    );
}

#[test]
fn test_bind_token_starts_locked_tokens_at_zero() {
    let mut contract = get_default_contract();
    let token_id: AccountId = DEFAULT_FT_CONTRACT_ACCOUNT.parse().unwrap();
    contract
        .factories
        .insert(&ChainKind::Eth, &get_eth_factory_address());

    run_bind_token_on_eth(&mut contract, &token_id);

    assert_eq!(
        contract.get_locked_tokens(ChainKind::Eth, token_id),
        Some(U128(0))
    );
}

#[test]
fn test_init_transfer_skips_lock_for_bound_token_without_locked_tokens() {
    let mut contract = get_default_contract();
    let token_id: AccountId = DEFAULT_FT_CONTRACT_ACCOUNT.parse().unwrap();
    contract.token_id_to_address.insert(
        &(ChainKind::Eth, token_id.clone()),
        &get_eth_token_address(),
    );

    run_ft_on_transfer(
        &mut contract,
        DEFAULT_NEAR_USER_ACCOUNT.to_string(),
        token_id.to_string(),
        U128(DEFAULT_TRANSFER_AMOUNT),
        None,
        &BridgeOnTransferMsg::InitTransfer(get_init_transfer_msg(DEFAULT_ETH_USER_ADDRESS, 0, 0)),
    );

    assert_eq!(contract.get_locked_tokens(ChainKind::Eth, token_id), None);
}

#[test]
fn test_fin_transfer_callback_non_near_locks_tokens_for_unbound_token() {
    let mut contract = get_default_contract();
    let token_id: AccountId = DEFAULT_FT_CONTRACT_ACCOUNT.parse().unwrap();
    let predecessor: AccountId = DEFAULT_NEAR_USER_ACCOUNT.parse().unwrap();
    contract
        .factories
        .insert(&ChainKind::Eth, &get_eth_factory_address());
    contract.locked_tokens.insert(
        &(ChainKind::Eth, token_id.clone()),
        &DEFAULT_TRANSFER_AMOUNT,
    );
    contract.token_decimals.insert(
        &OmniAddress::Near(token_id.clone()),
        &Decimals {
            decimals: 24,
            origin_decimals: 24,
        },
    );

    let solana_address: SolAddress = "2xNweLHLqbS9YpP3UyaPrxKqgqoC6yPBFyuLxA8qtgr4"
        .parse()
        .expect("Invalid Solana address");
    let prover_result = get_prover_result(Some(OmniAddress::Sol(solana_address)));

    setup_test_env(
        predecessor.clone(),
        NearToken::from_near(1),
        Some(vec![PromiseResult::Successful(
            borsh::to_vec(&prover_result).unwrap(),
        )]),
    );
    let result = contract.fin_transfer_callback(
        &get_default_storage_deposit_actions(),
        predecessor,
        ChainKind::Eth,
        transfer_id_of(&prover_result),
    );

    assert!(matches!(result, PromiseOrValue::Value(_)));
    assert_eq!(
        contract.get_locked_tokens(ChainKind::Eth, token_id.clone()),
        Some(U128(0))
    );
    assert_eq!(
        contract.get_locked_tokens(ChainKind::Sol, token_id),
        Some(U128(DEFAULT_TRANSFER_AMOUNT))
    );
}

#[test]
fn test_is_transfer_finalised() {
    let mut contract = get_default_contract();
    let chain = ChainKind::Eth;
    let nonce = 1;
    let transfer_id = TransferId {
        origin_chain: chain,
        origin_nonce: nonce,
    };

    assert!(!contract.is_transfer_finalised(transfer_id));

    contract.finalised_transfers.insert(&transfer_id);
    assert!(contract.is_transfer_finalised(transfer_id));
}

#[test]
fn test_normalize_amount() {
    assert_eq!(
        Contract::normalize_amount(
            u128::MAX,
            Decimals {
                decimals: 18,
                origin_decimals: 18
            }
        ),
        u128::MAX
    );

    assert_eq!(
        Contract::normalize_amount(
            u128::MAX,
            Decimals {
                decimals: 18,
                origin_decimals: 24
            }
        ),
        u128::MAX / 1_000_000
    );

    assert_eq!(
        Contract::normalize_amount(
            u128::MAX,
            Decimals {
                decimals: 9,
                origin_decimals: 24
            }
        ),
        u128::MAX / 1_000_000_000_000_000
    );
}

#[test]
fn test_denormalize_amount() {
    assert_eq!(
        Contract::denormalize_amount(
            u128::MAX,
            Decimals {
                decimals: 18,
                origin_decimals: 18
            }
        ),
        u128::MAX
    );

    assert_eq!(
        Contract::denormalize_amount(
            u64::MAX.into(),
            Decimals {
                decimals: 18,
                origin_decimals: 24
            }
        ),
        u128::from(u64::MAX) * 1_000_000_u128
    );

    assert_eq!(
        Contract::denormalize_amount(
            u64::MAX.into(),
            Decimals {
                decimals: 9,
                origin_decimals: 24
            }
        ),
        u128::from(u64::MAX) * 1_000_000_000_000_000_u128
    );
}

#[test]
fn test_get_bridged_token() {
    let mut contract = get_default_contract();

    // Set up test data
    let near_token_id: AccountId = DEFAULT_FT_CONTRACT_ACCOUNT.parse().unwrap();
    let eth_address = EvmAddress::from_str(DEFAULT_ETH_USER_ADDRESS).unwrap();
    let solana_address: SolAddress = "2xNweLHLqbS9YpP3UyaPrxKqgqoC6yPBFyuLxA8qtgr4"
        .parse()
        .expect("Invalid Solana address");

    // First insert token addresses for each chain target (NEAR token -> chain addresses)
    contract.token_id_to_address.insert(
        &(ChainKind::Eth, near_token_id.clone()),
        &OmniAddress::Eth(eth_address.clone()),
    );
    contract.token_id_to_address.insert(
        &(ChainKind::Sol, near_token_id.clone()),
        &OmniAddress::Sol(solana_address.clone()),
    );

    // Then insert reverse mappings (chain addresses -> NEAR token)
    contract.token_address_to_id.insert(
        &OmniAddress::Eth(eth_address.clone()),
        &near_token_id.clone(),
    );
    contract.token_address_to_id.insert(
        &OmniAddress::Sol(solana_address.clone()),
        &near_token_id.clone(),
    );

    // Test Case 1: NEAR to Ethereum
    let near_source = OmniAddress::Near(near_token_id.clone());
    let eth_result = contract.get_bridged_token(&near_source, ChainKind::Eth);
    assert_eq!(
        eth_result,
        Some(OmniAddress::Eth(eth_address.clone())),
        "Failed to resolve NEAR to ETH address"
    );

    // Test Case 2: NEAR to Solana
    let solana_result = contract.get_bridged_token(&near_source, ChainKind::Sol);
    assert_eq!(
        solana_result,
        Some(OmniAddress::Sol(solana_address.clone())),
        "Failed to resolve NEAR to Solana address"
    );

    // Test Case 3: Ethereum to NEAR
    let eth_source = OmniAddress::Eth(eth_address.clone());
    let near_result = contract.get_bridged_token(&eth_source, ChainKind::Near);
    assert_eq!(
        near_result,
        Some(OmniAddress::Near(near_token_id.clone())),
        "Failed to resolve ETH to NEAR address"
    );

    // Test Case 4: Ethereum to Solana (cross-chain)
    let solana_cross_result = contract.get_bridged_token(&eth_source, ChainKind::Sol);
    assert_eq!(
        solana_cross_result,
        Some(OmniAddress::Sol(solana_address.clone())),
        "Failed to resolve ETH to Solana address"
    );

    // Test Case 5: Unmapped token
    let unmapped_eth = OmniAddress::Eth(
        EvmAddress::from_str("0x9999999999999999999999999999999999999999").unwrap(),
    );
    let unmapped_result = contract.get_bridged_token(&unmapped_eth, ChainKind::Sol);
    assert_eq!(
        unmapped_result, None,
        "Expected None for unmapped token address"
    );

    // Test Case 6: Same chain resolution attempt
    let same_chain_result = contract.get_bridged_token(&eth_source, ChainKind::Eth);
    assert_eq!(
        same_chain_result,
        Some(OmniAddress::Eth(eth_address.clone())),
        "Failed to handle same chain resolution"
    );

    // Test Case 7:  NEAR -> NEAR (no storage needed)
    assert_eq!(
        contract.get_bridged_token(&near_source, ChainKind::Near),
        Some(near_source.clone()),
        "Failed to handle NEAR to NEAR resolution"
    );
}

#[test]
fn test_legacy_ft_on_transfer() {
    let mut contract = get_default_contract();

    run_ft_on_transfer_legacy(
        &mut contract,
        DEFAULT_NEAR_USER_ACCOUNT.to_string(),
        DEFAULT_FT_CONTRACT_ACCOUNT.to_string(),
        U128(100),
        None,
        &get_init_transfer_msg(DEFAULT_ETH_USER_ADDRESS, 0, 0),
    );
}

fn get_deploy_token_args() -> DeployTokenArgs {
    DeployTokenArgs {
        chain_kind: ChainKind::Eth,
        prover_args: vec![],
    }
}

fn get_bind_token_args() -> BindTokenArgs {
    BindTokenArgs {
        chain_kind: ChainKind::Eth,
        prover_args: vec![],
    }
}

fn setup_contract_with_role(account_id: &AccountId, role: Role) -> Contract {
    let mut contract = get_default_contract();
    contract
        .provers
        .insert(&ChainKind::Eth, &"prover.testnet".parse().unwrap());
    contract.acl_grant_role(role.into(), account_id.clone());
    contract
}

#[test]
#[should_panic(expected = "Insufficient permissions for method deploy_token")]
fn test_deploy_token_without_role_panics() {
    let mut contract = get_default_contract();

    setup_test_env(
        DEFAULT_UNPRIVILEGED_ACCOUNT.parse().unwrap(),
        NearToken::from_near(1),
        None,
    );
    contract.deploy_token(get_deploy_token_args()).detach();
}

#[test]
#[should_panic(expected = "Insufficient permissions for method deploy_token")]
fn test_deploy_token_by_unrestricted_relayer_panics() {
    let relayer: AccountId = DEFAULT_UNPRIVILEGED_ACCOUNT.parse().unwrap();
    let mut contract = setup_contract_with_role(&relayer, Role::UnrestrictedRelayer);

    setup_test_env(relayer, NearToken::from_near(1), None);
    contract.deploy_token(get_deploy_token_args()).detach();
}

#[test]
fn test_deploy_token_by_token_deployer_succeeds() {
    let deployer: AccountId = DEFAULT_UNPRIVILEGED_ACCOUNT.parse().unwrap();
    let mut contract = setup_contract_with_role(&deployer, Role::TokenDeployer);

    setup_test_env(deployer, NearToken::from_near(1), None);
    contract.deploy_token(get_deploy_token_args()).detach();
}

#[test]
fn test_deploy_token_by_dao_succeeds() {
    let dao: AccountId = DEFAULT_NEAR_USER_ACCOUNT.parse().unwrap();
    let mut contract = setup_contract_with_role(&dao, Role::DAO);

    setup_test_env(dao, NearToken::from_near(1), None);
    contract.deploy_token(get_deploy_token_args()).detach();
}

#[test]
#[should_panic(expected = "Relayer is not active")]
fn test_bind_token_without_role_panics() {
    let mut contract = get_default_contract();

    setup_test_env(
        DEFAULT_UNPRIVILEGED_ACCOUNT.parse().unwrap(),
        NearToken::from_near(1),
        None,
    );
    contract.bind_token(get_bind_token_args()).detach();
}

#[test]
fn test_bind_token_by_token_deployer_succeeds() {
    let deployer: AccountId = DEFAULT_UNPRIVILEGED_ACCOUNT.parse().unwrap();
    let mut contract = setup_contract_with_role(&deployer, Role::TokenDeployer);

    setup_test_env(deployer, NearToken::from_near(1), None);
    contract.bind_token(get_bind_token_args()).detach();
}

#[test]
fn test_bind_token_by_unrestricted_relayer_succeeds() {
    let relayer: AccountId = DEFAULT_UNPRIVILEGED_ACCOUNT.parse().unwrap();
    let mut contract = setup_contract_with_role(&relayer, Role::UnrestrictedRelayer);

    setup_test_env(relayer, NearToken::from_near(1), None);
    contract.bind_token(get_bind_token_args()).detach();
}

#[test]
fn test_bind_token_by_staked_relayer_succeeds() {
    let mut contract = get_default_contract();
    let relayer: AccountId = DEFAULT_UNPRIVILEGED_ACCOUNT.parse().unwrap();
    contract
        .provers
        .insert(&ChainKind::Eth, &"prover.testnet".parse().unwrap());
    contract.set_relayer_config(NearToken::from_near(1), U64(0));

    setup_test_env(relayer, NearToken::from_near(1), None);
    contract.apply_for_trusted_relayer();

    contract.bind_token(get_bind_token_args()).detach();
}

fn setup_migrate_tokens(
    contract: &mut Contract,
) -> (AccountId, AccountId, OmniAddress, OmniAddress) {
    let old_token: AccountId = "old-token.testnet".parse().unwrap();
    let new_token: AccountId = "new-token.testnet".parse().unwrap();
    let eth_address = OmniAddress::Eth(EvmAddress::from_str(DEFAULT_ETH_TOKEN_ADDRESS).unwrap());
    let sol_address = OmniAddress::Sol(
        "2xNweLHLqbS9YpP3UyaPrxKqgqoC6yPBFyuLxA8qtgr4"
            .parse()
            .unwrap(),
    );

    contract.deployed_tokens.insert(&old_token);
    contract
        .deployed_tokens_v2
        .insert(&old_token, &ChainKind::Eth);
    contract
        .token_id_to_address
        .insert(&(ChainKind::Eth, old_token.clone()), &eth_address);
    contract
        .token_id_to_address
        .insert(&(ChainKind::Sol, old_token.clone()), &sol_address);
    contract
        .token_address_to_id
        .insert(&eth_address, &old_token);
    contract
        .token_address_to_id
        .insert(&sol_address, &old_token);
    contract.locked_tokens.insert(
        &(ChainKind::Sol, old_token.clone()),
        &DEFAULT_TRANSFER_AMOUNT,
    );
    contract
        .locked_tokens
        .insert(&(ChainKind::Near, old_token.clone()), &DEFAULT_TRANSFER_FEE);

    (old_token, new_token, eth_address, sol_address)
}

#[test]
fn test_migrate_deployed_token_moves_all_routes_and_locked_tokens() {
    let dao: AccountId = DEFAULT_UNPRIVILEGED_ACCOUNT.parse().unwrap();
    let mut contract = setup_contract_with_role(&dao, Role::DAO);
    let (old_token, new_token, eth_address, sol_address) = setup_migrate_tokens(&mut contract);

    setup_test_env(dao, NEP141_DEPOSIT, None);
    contract.migrate_deployed_token(ChainKind::Eth, old_token.clone(), new_token.clone());

    assert_eq!(
        contract.get_token_address(ChainKind::Eth, new_token.clone()),
        Some(eth_address.clone())
    );
    assert_eq!(
        contract.get_token_address(ChainKind::Sol, new_token.clone()),
        Some(sol_address.clone())
    );
    assert_eq!(
        contract.get_token_address(ChainKind::Eth, old_token.clone()),
        None
    );
    assert_eq!(
        contract.get_token_address(ChainKind::Sol, old_token.clone()),
        None
    );
    assert_eq!(contract.get_token_id(&eth_address), new_token);
    assert_eq!(contract.get_token_id(&sol_address), new_token);
    assert_eq!(
        contract.get_locked_tokens(ChainKind::Sol, new_token.clone()),
        Some(U128(DEFAULT_TRANSFER_AMOUNT))
    );
    assert_eq!(
        contract.get_locked_tokens(ChainKind::Near, new_token.clone()),
        Some(U128(DEFAULT_TRANSFER_FEE))
    );
    assert_eq!(
        contract.get_locked_tokens(ChainKind::Sol, old_token.clone()),
        None
    );
    assert_eq!(
        contract.get_locked_tokens(ChainKind::Near, old_token.clone()),
        None
    );
    assert_eq!(
        contract.get_migrated_token(&old_token),
        Some(new_token.clone())
    );
    assert!(contract.deployed_tokens.contains(&new_token));
    assert!(!contract.deployed_tokens.contains(&old_token));
    assert_eq!(contract.get_token_origin_chain(&new_token), ChainKind::Eth);
}

#[test]
#[should_panic(expected = "ERR_TOKEN_EXISTS")]
fn test_migrate_deployed_token_rejects_existing_new_token_route() {
    let dao: AccountId = DEFAULT_UNPRIVILEGED_ACCOUNT.parse().unwrap();
    let mut contract = setup_contract_with_role(&dao, Role::DAO);
    let (old_token, new_token, _, _) = setup_migrate_tokens(&mut contract);

    let other_sol_address = OmniAddress::Sol(
        "3xNweLHLqbS9YpP3UyaPrxKqgqoC6yPBFyuLxA8qtgr4"
            .parse()
            .unwrap(),
    );
    contract
        .token_id_to_address
        .insert(&(ChainKind::Sol, new_token.clone()), &other_sol_address);

    setup_test_env(dao, NEP141_DEPOSIT, None);
    contract.migrate_deployed_token(ChainKind::Eth, old_token, new_token);
}

#[test]
#[should_panic(expected = "ERR_FAILED_TO_GET_TOKEN_ADDRESS")]
fn test_migrate_deployed_token_requires_origin_route() {
    let dao: AccountId = DEFAULT_UNPRIVILEGED_ACCOUNT.parse().unwrap();
    let mut contract = setup_contract_with_role(&dao, Role::DAO);
    let (old_token, new_token, _, _) = setup_migrate_tokens(&mut contract);

    setup_test_env(dao, NEP141_DEPOSIT, None);
    contract.migrate_deployed_token(ChainKind::Base, old_token, new_token);
}
