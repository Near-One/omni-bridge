#[cfg(test)]
mod tests {
    use near_sdk::{
        borsh,
        json_types::U128,
        near,
        serde_json::{self, json},
        AccountId,
    };
    use near_workspaces::{network::Sandbox, types::NearToken, Contract, Worker};
    use omni_types::{
        locker_args::{FinTransferArgs, StorageDepositAction},
        prover_result::{InitTransferMessage, ProverResult},
        ChainKind, Fee, OmniAddress,
    };
    use rand::RngCore;
    use rstest::rstest;

    use crate::{
        environment::TestEnvBuilder,
        helpers::tests::{
            account_n, base_eoa_address, build_artifacts, eth_eoa_address, eth_factory_address,
            eth_token_address, relayer_account_id, BuildArtifacts, NEP141_DEPOSIT,
        },
    };

    static HEX_STRING_2000: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        use std::fmt::Write;
        let mut bytes = [0u8; 2000];
        rand::rng().fill_bytes(&mut bytes);

        bytes.iter().fold(String::new(), |mut output, b| {
            let _ = write!(output, "{b:02X}");
            output
        })
    });

    #[near(serializers=[json])]
    struct TokenReceiverMessage {
        return_value: U128,
        panic: bool,
        extra_msg: String,
    }

    struct TestSetup {
        worker: Worker<Sandbox>,
        token_contract: Contract,
        locker_contract: Contract,
        token_receiver_contract: Contract,
        relayer_account: near_workspaces::Account,
        required_balance_for_fin_transfer: NearToken,
    }

    #[allow(clippy::too_many_lines)]
    async fn setup_contracts(
        is_wnear: bool,
        deploy_minted_token: bool,
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<TestSetup> {
        let env_builder = if is_wnear {
            TestEnvBuilder::new(build_artifacts.clone())
                .await?
                .with_custom_wnear()
                .await?
        } else if deploy_minted_token {
            TestEnvBuilder::new(build_artifacts.clone())
                .await?
                .with_bridged_token()
                .await?
        } else {
            TestEnvBuilder::new(build_artifacts.clone())
                .await?
                .with_native_nep141_token(24)
                .await?
        };

        let token_receiver_contract = env_builder.deploy_mock_receiver().await?;

        let relayer_account = env_builder
            .setup_trusted_relayer(relayer_account_id())
            .await?;

        let required_balance_for_fin_transfer: NearToken = env_builder
            .bridge_contract
            .view("required_balance_for_fin_transfer")
            .await?
            .json()?;

        Ok(TestSetup {
            worker: env_builder.worker,
            token_contract: env_builder.token.contract,
            locker_contract: env_builder.bridge_contract,
            token_receiver_contract,
            relayer_account,
            required_balance_for_fin_transfer,
        })
    }

    #[rstest]
    #[case(vec![(account_n(1), true), (relayer_account_id(), true)], 1000, 1, None)]
    #[case(vec![(account_n(1), true)], 1000, 0, None)]
    #[case(
        vec![
            (account_n(1), true),
            (relayer_account_id(), true),
            (account_n(2), true),
            (account_n(2), true),
        ],
        1000,
        1,
        Some("ERR_INVALID_STORAGE_ACCOUNTS_LEN")
    )]
    #[case(
        vec![(relayer_account_id(), true), (account_n(1), true)],
        1000,
        1,
        Some("ERR_STORAGE_RECIPIENT_OMITTED")
    )]
    #[case(
        vec![(account_n(1), true)],
        1000,
        1,
        Some("ERR_STORAGE_FEE_RECIPIENT_OMITTED")
    )]
    #[case(vec![], 1000, 1, Some("ERR_STORAGE_RECIPIENT_OMITTED"))]
    #[case(
        vec![(account_n(1), false), (relayer_account_id(), false)],
        1000,
        1,
        Some("ERR_STORAGE_RECIPIENT_OMITTED")
    )]
    #[case(
        vec![(account_n(1), true), (relayer_account_id(), false)],
        1000,
        1,
        Some("ERR_STORAGE_FEE_RECIPIENT_OMITTED")
    )]
    #[case(
        vec![(account_n(1), false), (relayer_account_id(), true)],
        1000,
        1,
        Some("ERR_STORAGE_RECIPIENT_OMITTED")
    )]
    #[tokio::test]
    async fn test_storage_deposit_on_fin_transfer(
        build_artifacts: &BuildArtifacts,
        #[case] storage_deposit_accounts: Vec<(AccountId, bool)>,
        #[case] amount: u128,
        #[case] fee: u128,
        #[case] expected_error: Option<&str>,
    ) {
        let result = internal_test_fin_transfer(
            storage_deposit_accounts,
            amount,
            fee,
            String::new(),
            amount - fee,
            fee,
            0,
            false, // is_deployed_token
            build_artifacts,
        )
        .await;

        match result {
            Ok(()) => assert!(
                expected_error.is_none(),
                "Expected an error but got success"
            ),
            Err(result_error) => {
                let error = expected_error.unwrap_or_else(|| {
                    panic!("Got an error {result_error} when none was expected")
                });
                assert!(
                    result_error.to_string().contains(error),
                    "Wrong error. Got: {result_error}, Expected: {error}"
                );
            }
        }
    }

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    async fn internal_test_fin_transfer(
        mut storage_deposit_accounts: Vec<(AccountId, bool)>,
        amount: u128,
        fee: u128,
        msg: String,
        expected_recipient_balance: u128,
        expected_relayer_balance: u128,
        expected_locker_balance: u128,
        is_deployed_token: bool,
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let TestSetup {
            token_contract,
            locker_contract,
            relayer_account,
            token_receiver_contract,
            required_balance_for_fin_transfer,
            ..
        } = setup_contracts(false, is_deployed_token, build_artifacts).await?;

        if !is_deployed_token {
            token_contract
                .call("ft_transfer")
                .args_json(json!({
                    "receiver_id": locker_contract.id(),
                    "amount": U128(amount),
                }))
                .deposit(NearToken::from_yoctonear(1))
                .max_gas()
                .transact()
                .await?
                .into_result()?;
        }

        let recipient = if msg.is_empty() {
            account_n(1)
        } else {
            let receiver_contract = token_receiver_contract.id().clone();
            storage_deposit_accounts.insert(0, (receiver_contract.clone(), true));
            receiver_contract
        };

        let required_deposit_for_fin_transfer = NEP141_DEPOSIT
            .saturating_mul(u128::try_from(storage_deposit_accounts.len())?)
            .saturating_add(required_balance_for_fin_transfer);

        let storage_deposit_actions = storage_deposit_accounts
            .iter()
            .map(|(account_id, is_deposit_needed)| StorageDepositAction {
                token_id: token_contract.id().clone(),
                account_id: account_id.clone(),
                storage_deposit_amount: is_deposit_needed.then(|| NEP141_DEPOSIT.as_yoctonear()),
            })
            .collect();

        // Fin transfer
        relayer_account
            .call(locker_contract.id(), "fin_transfer")
            .args_borsh(FinTransferArgs {
                transfer_id: omni_types::TransferId {
                    origin_chain: omni_types::ChainKind::Eth,
                    origin_nonce: 1,
                },
                chain_kind: omni_types::ChainKind::Eth,
                storage_deposit_actions,
                prover_args: borsh::to_vec(&ProverResult::InitTransfer(InitTransferMessage {
                    origin_nonce: 1,
                    token: eth_token_address(),
                    recipient: OmniAddress::Near(recipient.clone()),
                    amount: U128(amount),
                    fee: Fee {
                        fee: U128(fee),
                        native_fee: U128(0),
                    },
                    sender: eth_eoa_address(),
                    msg,
                    emitter_address: eth_factory_address(),
                }))
                .unwrap(),
            })
            .deposit(required_deposit_for_fin_transfer)
            .max_gas()
            .transact()
            .await?
            .into_result()?;

        // Check balances
        let recipient_balance: U128 = token_contract
            .view("ft_balance_of")
            .args_json(json!({
                "account_id": recipient,
            }))
            .await?
            .json()?;
        assert_eq!(expected_recipient_balance, recipient_balance.0);

        let relayer_balance: U128 = token_contract
            .view("ft_balance_of")
            .args_json(json!({
                "account_id": relayer_account_id(),
            }))
            .await?
            .json()?;
        assert_eq!(expected_relayer_balance, relayer_balance.0);

        let locker_balance: U128 = token_contract
            .view("ft_balance_of")
            .args_json(json!({
                "account_id": locker_contract.id()
            }))
            .await?
            .json()?;
        assert_eq!(expected_locker_balance, locker_balance.0);

        Ok(())
    }

    async fn get_locked_tokens(
        locker_contract: &Contract,
        chain_kind: ChainKind,
        token_id: &AccountId,
    ) -> anyhow::Result<U128> {
        let locked_tokens: Option<U128> = locker_contract
            .view("get_locked_tokens")
            .args_json(json!({
                "chain_kind": chain_kind,
                "token_id": token_id,
            }))
            .await?
            .json()?;

        Ok(locked_tokens.unwrap_or(U128(0)))
    }

    #[rstest]
    #[tokio::test]
    async fn test_fin_transfer_other_chain_locks_once_for_deployed_token(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let TestSetup {
            token_contract,
            locker_contract,
            relayer_account,
            required_balance_for_fin_transfer,
            ..
        } = setup_contracts(false, true, build_artifacts).await?;

        let required_balance_for_account: NearToken = locker_contract
            .view("required_balance_for_account")
            .await?
            .json()?;
        let required_balance_for_init_transfer: NearToken = locker_contract
            .view("required_balance_for_init_transfer")
            .args_json(json!({
                "msg": None::<String>,
            }))
            .await?
            .json()?;
        relayer_account
            .call(locker_contract.id(), "storage_deposit")
            .args_json(json!({
                "account_id": relayer_account.id(),
            }))
            .deposit(
                required_balance_for_account.saturating_add(required_balance_for_init_transfer),
            )
            .max_gas()
            .transact()
            .await?
            .into_result()?;

        let recipient = base_eoa_address();
        let destination_chain = recipient.get_chain();
        let amount = 1_000;

        let locked_before =
            get_locked_tokens(&locker_contract, destination_chain, token_contract.id()).await?;

        relayer_account
            .call(locker_contract.id(), "fin_transfer")
            .args_borsh(FinTransferArgs {
                transfer_id: omni_types::TransferId {
                    origin_chain: omni_types::ChainKind::Eth,
                    origin_nonce: 1,
                },
                chain_kind: ChainKind::Eth,
                storage_deposit_actions: Vec::new(),
                prover_args: borsh::to_vec(&ProverResult::InitTransfer(InitTransferMessage {
                    origin_nonce: 1,
                    token: eth_token_address(),
                    recipient: recipient.clone(),
                    amount: U128(amount),
                    fee: Fee {
                        fee: U128(0),
                        native_fee: U128(0),
                    },
                    sender: eth_eoa_address(),
                    msg: String::new(),
                    emitter_address: eth_factory_address(),
                }))?,
            })
            .deposit(required_balance_for_fin_transfer)
            .max_gas()
            .transact()
            .await?
            .into_result()?;

        let locked_after =
            get_locked_tokens(&locker_contract, destination_chain, token_contract.id()).await?;

        assert_eq!(locked_after.0, locked_before.0 + amount);

        Ok(())
    }

    /// `fin_transfer` to Base of the transfer with `proof_nonce`, naming
    /// `transfer_id_nonce` as its transfer id.
    async fn fin_transfer_to_base(
        relayer_account: &near_workspaces::Account,
        locker_contract: &Contract,
        deposit: NearToken,
        transfer_id_nonce: u64,
        proof_nonce: u64,
    ) -> anyhow::Result<near_workspaces::result::ExecutionFinalResult> {
        Ok(relayer_account
            .call(locker_contract.id(), "fin_transfer")
            .args_borsh(FinTransferArgs {
                transfer_id: omni_types::TransferId {
                    origin_chain: ChainKind::Eth,
                    origin_nonce: transfer_id_nonce,
                },
                chain_kind: ChainKind::Eth,
                storage_deposit_actions: Vec::new(),
                prover_args: borsh::to_vec(&ProverResult::InitTransfer(InitTransferMessage {
                    origin_nonce: proof_nonce,
                    token: eth_token_address(),
                    recipient: base_eoa_address(),
                    amount: U128(1_000),
                    fee: Fee {
                        fee: U128(0),
                        native_fee: U128(0),
                    },
                    sender: eth_eoa_address(),
                    msg: String::new(),
                    emitter_address: eth_factory_address(),
                }))?,
            })
            .deposit(deposit)
            .max_gas()
            .transact()
            .await?)
    }

    async fn is_transfer_finalised(
        locker_contract: &Contract,
        origin_nonce: u64,
    ) -> anyhow::Result<bool> {
        Ok(locker_contract
            .view("is_transfer_finalised")
            .args_json(json!({
                "transfer_id": omni_types::TransferId {
                    origin_chain: ChainKind::Eth,
                    origin_nonce,
                },
            }))
            .await?
            .json()?)
    }

    #[rstest]
    #[tokio::test]
    async fn test_fin_transfer_checks_transfer_id(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let TestSetup {
            locker_contract,
            relayer_account,
            required_balance_for_fin_transfer,
            ..
        } = setup_contracts(false, true, build_artifacts).await?;

        let required_balance_for_account: NearToken = locker_contract
            .view("required_balance_for_account")
            .await?
            .json()?;
        let required_balance_for_init_transfer: NearToken = locker_contract
            .view("required_balance_for_init_transfer")
            .args_json(json!({
                "msg": None::<String>,
            }))
            .await?
            .json()?;
        relayer_account
            .call(locker_contract.id(), "storage_deposit")
            .args_json(json!({
                "account_id": relayer_account.id(),
            }))
            .deposit(
                required_balance_for_account
                    .saturating_add(required_balance_for_init_transfer.saturating_mul(3)),
            )
            .max_gas()
            .transact()
            .await?
            .into_result()?;

        let deposit = required_balance_for_fin_transfer;

        let result =
            fin_transfer_to_base(&relayer_account, &locker_contract, deposit, 1, 1).await?;
        assert!(result.is_success(), "{:?}", result.failures());
        assert!(is_transfer_finalised(&locker_contract, 1).await?);

        // A finalised transfer is rejected by `fin_transfer` itself, before the prover.
        let result =
            fin_transfer_to_base(&relayer_account, &locker_contract, deposit, 1, 1).await?;
        assert!(result.receipt_outcomes()[0].is_failure());
        assert!(format!("{:?}", result.into_result().unwrap_err())
            .contains("ERR_TRANSFER_ALREADY_FINALISED"));

        // The proof of the finalised transfer, named as a new one, fails in the callback.
        let result =
            fin_transfer_to_base(&relayer_account, &locker_contract, deposit, 2, 1).await?;
        assert!(result.receipt_outcomes()[0].is_success());
        assert!(
            format!("{:?}", result.into_result().unwrap_err()).contains("ERR_TRANSFER_ID_MISMATCH")
        );
        assert!(!is_transfer_finalised(&locker_contract, 2).await?);

        Ok(())
    }

    #[rstest]
    #[case(50)]
    #[case(1_000_000)]
    #[tokio::test]
    async fn test_near_withdrawal(
        build_artifacts: &BuildArtifacts,
        #[case] near_amount: u128,
    ) -> anyhow::Result<()> {
        let TestSetup {
            worker,
            token_contract,
            locker_contract,
            relayer_account,
            required_balance_for_fin_transfer,
            ..
        } = setup_contracts(true, false, build_artifacts).await?;

        // Provide locker contract with large wNEAR balance
        let wnear_amount = NearToken::from_near(near_amount);

        // top up wNEAR contract with NEAR
        assert!(worker
            .root_account()?
            .transfer_near(token_contract.id(), wnear_amount)
            .await?
            .is_success());

        token_contract
            .call("ft_transfer")
            .args_json(json!({
                "receiver_id": locker_contract.id(),
                "amount": U128(wnear_amount.as_yoctonear()*2),
            }))
            .deposit(NearToken::from_yoctonear(1))
            .max_gas()
            .transact()
            .await?
            .into_result()?;

        let recipient_account = worker
            .create_tla(account_n(1), worker.generate_dev_account_credentials().1)
            .await?
            .into_result()?;

        let storage_deposit_actions = vec![StorageDepositAction {
            token_id: token_contract.id().clone(),
            account_id: recipient_account.id().clone(),
            storage_deposit_amount: Some(NEP141_DEPOSIT.as_yoctonear()),
        }];

        let required_deposit_for_fin_transfer = NEP141_DEPOSIT
            .saturating_mul(u128::try_from(storage_deposit_actions.len())?)
            .saturating_add(required_balance_for_fin_transfer);

        // Try to finalize a large NEAR withdrawal
        let result = relayer_account
            .call(locker_contract.id(), "fin_transfer")
            .args_borsh(FinTransferArgs {
                transfer_id: omni_types::TransferId {
                    origin_chain: omni_types::ChainKind::Eth,
                    origin_nonce: 1,
                },
                chain_kind: omni_types::ChainKind::Eth,
                storage_deposit_actions,
                prover_args: borsh::to_vec(&ProverResult::InitTransfer(InitTransferMessage {
                    origin_nonce: 1,
                    token: eth_token_address(),
                    recipient: OmniAddress::Near(recipient_account.id().clone()),
                    amount: U128(wnear_amount.as_yoctonear()),
                    fee: Fee {
                        fee: U128(0),
                        native_fee: U128(0),
                    },
                    sender: eth_eoa_address(),
                    msg: String::default(),
                    emitter_address: eth_factory_address(),
                }))
                .unwrap(),
            })
            .deposit(required_deposit_for_fin_transfer)
            .max_gas()
            .transact()
            .await?;

        assert!(result.is_success(), "Fin transfer failed {result:?}");

        // Check that the NEAR balance of the recipient is greater or equal to 1000 NEAR
        let recipient_balance: NearToken =
            worker.view_account(recipient_account.id()).await?.balance;
        assert!(
            recipient_balance >= wnear_amount,
            "Recipient balance is {recipient_balance} while it should be at least {wnear_amount}"
        );

        Ok(())
    }

    struct FinTransferWithMsgCase {
        storage_deposit_accounts: Vec<(AccountId, bool)>,
        amount: u128,
        fee: u128,
        msg: TokenReceiverMessage,
        expected_recipient_balance: u128,
        expected_relayer_balance: u128,
        expected_locker_balance: u128,
    }

    #[rstest]
    #[case(FinTransferWithMsgCase {
        storage_deposit_accounts: vec![(relayer_account_id(), true)],
        amount: 1000,
        fee: 1,
        msg: TokenReceiverMessage {
            return_value: U128(0),
            panic: false,
            extra_msg: String::new(),
        },
        expected_recipient_balance: 999,
        expected_relayer_balance: 1,
        expected_locker_balance: 0,
    })]
    #[case(FinTransferWithMsgCase {
        storage_deposit_accounts: vec![],
        amount: 1000,
        fee: 0,
        msg: TokenReceiverMessage {
            return_value: U128(0),
            panic: false,
            extra_msg: String::new(),
        },
        expected_recipient_balance: 1000,
        expected_relayer_balance: 0,
        expected_locker_balance: 0,
    })]
    #[case(FinTransferWithMsgCase {
        storage_deposit_accounts: vec![(relayer_account_id(), true)],
        amount: 1000,
        fee: 1,
        msg: TokenReceiverMessage {
            return_value: U128(999),
            panic: false,
            extra_msg: String::new(),
        },
        expected_recipient_balance: 0,
        expected_relayer_balance: 0,
        expected_locker_balance: 1000,
    })]
    #[case(FinTransferWithMsgCase {
        storage_deposit_accounts: vec![(relayer_account_id(), true)],
        amount: 1000,
        fee: 1,
        msg: TokenReceiverMessage {
            return_value: U128(1),
            panic: false,
            extra_msg: String::new(),
        },
        expected_recipient_balance: 998,
        expected_relayer_balance: 1,
        expected_locker_balance: 1,
    })]
    #[case(FinTransferWithMsgCase {
        storage_deposit_accounts: vec![(relayer_account_id(), true)],
        amount: 1000,
        fee: 1,
        msg: TokenReceiverMessage {
            return_value: U128(0),
            panic: true,
            extra_msg: String::new(),
        },
        expected_recipient_balance: 0,
        expected_relayer_balance: 0,
        expected_locker_balance: 1000,
    })]
    #[case(FinTransferWithMsgCase {
        storage_deposit_accounts: vec![],
        amount: 1000,
        fee: 0,
        msg: TokenReceiverMessage {
            return_value: U128(0),
            panic: true,
            extra_msg: String::new(),
        },
        expected_recipient_balance: 0,
        expected_relayer_balance: 0,
        expected_locker_balance: 1000,
    })]
    #[case(FinTransferWithMsgCase {
        storage_deposit_accounts: vec![(relayer_account_id(), true)],
        amount: 1000,
        fee: 1,
        msg: TokenReceiverMessage {
            return_value: U128(0),
            panic: false,
            extra_msg: HEX_STRING_2000.clone(),
        },
        expected_recipient_balance: 999,
        expected_relayer_balance: 1,
        expected_locker_balance: 0,
    })]
    #[tokio::test]
    async fn test_fin_transfer_with_msg(
        build_artifacts: &BuildArtifacts,
        #[case] case: FinTransferWithMsgCase,
    ) {
        let msg = serde_json::to_string(&case.msg).unwrap();
        internal_test_fin_transfer(
            case.storage_deposit_accounts,
            case.amount,
            case.fee,
            msg,
            case.expected_recipient_balance,
            case.expected_relayer_balance,
            case.expected_locker_balance,
            false, // is_deployed_token
            build_artifacts,
        )
        .await
        .unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn test_untrusted_account_cannot_call_fin_transfer(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let TestSetup {
            worker,
            token_contract,
            locker_contract,
            required_balance_for_fin_transfer,
            ..
        } = setup_contracts(false, false, build_artifacts).await?;

        // Fund the locker with tokens so the call would succeed if authorization passed
        token_contract
            .call("ft_transfer")
            .args_json(json!({
                "receiver_id": locker_contract.id(),
                "amount": U128(1000),
            }))
            .deposit(NearToken::from_yoctonear(1))
            .max_gas()
            .transact()
            .await?
            .into_result()?;

        // Create a random account that has no roles
        let random_account = worker
            .create_tla(
                "random-user".parse().unwrap(),
                worker.generate_dev_account_credentials().1,
            )
            .await?
            .unwrap();

        // Verify this account is not a trusted relayer
        let is_trusted: bool = locker_contract
            .view("is_trusted_relayer")
            .args_json(json!({"account_id": random_account.id()}))
            .await?
            .json()?;
        assert!(
            !is_trusted,
            "random account should not be a trusted relayer"
        );

        // Attempt to call fin_transfer from the random account
        let result = random_account
            .call(locker_contract.id(), "fin_transfer")
            .args_borsh(FinTransferArgs {
                transfer_id: omni_types::TransferId {
                    origin_chain: omni_types::ChainKind::Eth,
                    origin_nonce: 1,
                },
                chain_kind: ChainKind::Eth,
                storage_deposit_actions: vec![StorageDepositAction {
                    token_id: token_contract.id().clone(),
                    account_id: account_n(1),
                    storage_deposit_amount: Some(NEP141_DEPOSIT.as_yoctonear()),
                }],
                prover_args: borsh::to_vec(&ProverResult::InitTransfer(InitTransferMessage {
                    origin_nonce: 1,
                    token: eth_token_address(),
                    recipient: OmniAddress::Near(account_n(1)),
                    amount: U128(1000),
                    fee: Fee {
                        fee: U128(0),
                        native_fee: U128(0),
                    },
                    sender: eth_eoa_address(),
                    msg: String::new(),
                    emitter_address: eth_factory_address(),
                }))?,
            })
            .deposit(NEP141_DEPOSIT.saturating_add(required_balance_for_fin_transfer))
            .max_gas()
            .transact()
            .await?;

        assert!(
            result.into_result().is_err(),
            "Unprivileged account should not be able to call fin_transfer"
        );

        Ok(())
    }

    #[rstest]
    #[case(FinTransferWithMsgCase {
        storage_deposit_accounts: vec![(relayer_account_id(), true)],
        amount: 1000,
        fee: 1,
        msg: TokenReceiverMessage {
            return_value: U128(0),
            panic: false,
            extra_msg: String::new(),
        },
        expected_recipient_balance: 999,
        expected_relayer_balance: 1,
        expected_locker_balance: 0,
    })]
    #[case(FinTransferWithMsgCase {
        storage_deposit_accounts: vec![],
        amount: 1000,
        fee: 0,
        msg: TokenReceiverMessage {
            return_value: U128(0),
            panic: false,
            extra_msg: String::new(),
        },
        expected_recipient_balance: 1000,
        expected_relayer_balance: 0,
        expected_locker_balance: 0,
    })]
    #[case(FinTransferWithMsgCase {
        storage_deposit_accounts: vec![(relayer_account_id(), true)],
        amount: 1000,
        fee: 1,
        msg: TokenReceiverMessage {
            return_value: U128(999),
            panic: false,
            extra_msg: String::new(),
        },
        expected_recipient_balance: 0,
        expected_relayer_balance: 0,
        expected_locker_balance: 0,
    })]
    #[case(FinTransferWithMsgCase {
        storage_deposit_accounts: vec![(relayer_account_id(), true)],
        amount: 1000,
        fee: 1,
        msg: TokenReceiverMessage {
            return_value: U128(1),
            panic: false,
            extra_msg: String::new(),
        },
        expected_recipient_balance: 998,
        expected_relayer_balance: 1,
        expected_locker_balance: 1,
    })]
    #[case(FinTransferWithMsgCase {
        storage_deposit_accounts: vec![(relayer_account_id(), true)],
        amount: 1000,
        fee: 1,
        msg: TokenReceiverMessage {
            return_value: U128(0),
            panic: true,
            extra_msg: String::new(),
        },
        expected_recipient_balance: 0,
        expected_relayer_balance: 0,
        expected_locker_balance: 0,
    })]
    #[case(FinTransferWithMsgCase {
        storage_deposit_accounts: vec![],
        amount: 1000,
        fee: 0,
        msg: TokenReceiverMessage {
            return_value: U128(0),
            panic: true,
            extra_msg: String::new(),
        },
        expected_recipient_balance: 0,
        expected_relayer_balance: 0,
        expected_locker_balance: 0,
    })]
    #[case(FinTransferWithMsgCase {
        storage_deposit_accounts: vec![(relayer_account_id(), true)],
        amount: 1000,
        fee: 1,
        msg: TokenReceiverMessage {
            return_value: U128(0),
            panic: false,
            extra_msg: HEX_STRING_2000.clone(),
        },
        expected_recipient_balance: 999,
        expected_relayer_balance: 1,
        expected_locker_balance: 0,
    })]
    #[tokio::test]
    async fn test_fin_transfer_with_msg_for_deployed_token(
        build_artifacts: &BuildArtifacts,
        #[case] case: FinTransferWithMsgCase,
    ) {
        let msg = serde_json::to_string(&case.msg).unwrap();
        internal_test_fin_transfer(
            case.storage_deposit_accounts,
            case.amount,
            case.fee,
            msg,
            case.expected_recipient_balance,
            case.expected_relayer_balance,
            case.expected_locker_balance,
            true, // is_deployed_token
            build_artifacts,
        )
        .await
        .unwrap();
    }
}
