#[cfg(test)]
mod tests {
    use near_api::{types::transaction::result::TransactionResult, Contract, NearToken};
    use near_sdk::{
        borsh,
        json_types::U128,
        serde_json::{self, json},
        AccountId,
    };
    use omni_types::{
        locker_args::{FinTransferArgs, StorageDepositAction},
        prover_result::{InitTransferMessage, ProverResult},
        ChainKind, Fee, OmniAddress, TransferId, TransferMessage,
    };
    use rstest::rstest;

    use crate::{
        environment::{Node, TestEnvBuilder},
        helpers::tests::{
            account_n, base_eoa_address, build_artifacts, eth_eoa_address, eth_factory_address,
            eth_token_address, relayer_account_id, BuildArtifacts, NEP141_DEPOSIT,
        },
    };

    struct TestSetup {
        node: Node,
        token_contract: Contract,
        bridge_contract: Contract,
        dao_account: AccountId,
        relayer_account: AccountId,
        required_balance_for_fin_transfer: NearToken,
    }

    async fn setup_contracts(build_artifacts: &BuildArtifacts) -> anyhow::Result<TestSetup> {
        let env_builder = TestEnvBuilder::new(build_artifacts.clone())
            .await?
            .with_native_nep141_token(24)
            .await?;

        let relayer_account = env_builder
            .setup_trusted_relayer(relayer_account_id())
            .await?;

        // The bridge account is ACL super admin (granted in `new`), so it can
        // grant the DAO role to a dedicated account, mirroring production.
        let dao_account = env_builder.create_account(account_n(2)).await?;
        env_builder
            .bridge_contract
            .call_function(
                "acl_grant_role",
                json!({
                    "role": "DAO",
                    "account_id": dao_account,
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(
                env_builder.bridge_contract.account_id().clone(),
                env_builder.node.signer.clone(),
            )
            .send_to(&env_builder.node.network)
            .await?
            .into_result()?;

        let required_balance_for_fin_transfer: NearToken = env_builder
            .bridge_contract
            .call_function("required_balance_for_fin_transfer", ())
            .read_only()
            .fetch_from(&env_builder.node.network)
            .await?
            .data;

        Ok(TestSetup {
            node: env_builder.node,
            token_contract: env_builder.token.contract,
            bridge_contract: env_builder.bridge_contract,
            dao_account,
            relayer_account,
            required_balance_for_fin_transfer,
        })
    }

    fn init_transfer_message(
        recipient: OmniAddress,
        amount: u128,
        fee: u128,
    ) -> InitTransferMessage {
        InitTransferMessage {
            origin_nonce: 1,
            token: eth_token_address(),
            amount: U128(amount),
            recipient,
            fee: Fee {
                fee: U128(fee),
                native_fee: U128(0),
            },
            sender: eth_eoa_address(),
            msg: String::new(),
            emitter_address: eth_factory_address(),
        }
    }

    async fn fund_bridge(
        node: &Node,
        token_contract: &Contract,
        bridge_id: &AccountId,
        amount: u128,
    ) -> anyhow::Result<()> {
        token_contract
            .call_function(
                "ft_transfer",
                json!({
                    "receiver_id": bridge_id,
                    "amount": U128(amount),
                }),
            )
            .transaction()
            .deposit(NearToken::from_yoctonear(1))
            .max_gas()
            .with_signer(token_contract.account_id().clone(), node.signer.clone())
            .send_to(&node.network)
            .await?
            .into_result()?;
        Ok(())
    }

    async fn ft_balance_of(
        node: &Node,
        token_contract: &Contract,
        account_id: &AccountId,
    ) -> anyhow::Result<u128> {
        let balance: U128 = token_contract
            .call_function("ft_balance_of", json!({ "account_id": account_id }))
            .read_only()
            .fetch_from(&node.network)
            .await?
            .data;
        Ok(balance.0)
    }

    async fn is_transfer_finalised(
        node: &Node,
        bridge_contract: &Contract,
        origin_nonce: u64,
    ) -> anyhow::Result<bool> {
        Ok(bridge_contract
            .call_function(
                "is_transfer_finalised",
                json!({
                    "transfer_id": { "origin_chain": "Eth", "origin_nonce": origin_nonce },
                }),
            )
            .read_only()
            .fetch_from(&node.network)
            .await?
            .data)
    }

    /// Typed args for `fin_transfer_as_dao`. The `json!` macro goes through
    /// `serde_json::Value`, which cannot represent u128 values above
    /// `u64::MAX` (e.g. `storage_deposit_amount`) — the writer/reader paths
    /// used by `args_json` and the contract handle the full u128 range.
    #[derive(near_sdk::serde::Serialize, near_sdk::serde::Deserialize)]
    #[serde(crate = "near_sdk::serde")]
    struct FinTransferAsDaoArgs {
        init_transfer: InitTransferMessage,
        storage_deposit_actions: Vec<StorageDepositAction>,
    }

    #[test]
    fn dao_args_serialize_full_u128_range() {
        let deposit = NEP141_DEPOSIT.as_yoctonear();
        assert!(deposit > u128::from(u64::MAX));

        let args = FinTransferAsDaoArgs {
            init_transfer: init_transfer_message(OmniAddress::Near(account_n(1)), 1000, 1),
            storage_deposit_actions: vec![StorageDepositAction {
                token_id: account_n(3),
                account_id: account_n(1),
                storage_deposit_amount: Some(deposit),
            }],
        };

        let bytes = serde_json::to_vec(&args).expect("client-side serialization");
        let decoded: FinTransferAsDaoArgs =
            serde_json::from_slice(&bytes).expect("contract-side deserialization");
        assert_eq!(
            Some(deposit),
            decoded.storage_deposit_actions[0].storage_deposit_amount
        );
    }

    /// Calls the proof-based `fin_transfer` (the mock prover echoes `prover_args`).
    async fn fin_transfer_with_proof(
        node: &Node,
        bridge_contract: &Contract,
        relayer_account: &AccountId,
        init_transfer: InitTransferMessage,
        storage_deposit_actions: Vec<StorageDepositAction>,
        deposit: NearToken,
    ) -> anyhow::Result<TransactionResult> {
        Ok(bridge_contract
            .call_function_borsh(
                "fin_transfer",
                FinTransferArgs {
                    chain_kind: ChainKind::Eth,
                    storage_deposit_actions,
                    prover_args: borsh::to_vec(&ProverResult::InitTransfer(init_transfer))?,
                },
            )
            .transaction()
            .deposit(deposit)
            .max_gas()
            .with_signer(relayer_account.clone(), node.signer.clone())
            .send_to(&node.network)
            .await?)
    }

    #[rstest]
    #[tokio::test]
    async fn test_fin_transfer_as_dao_success(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let TestSetup {
            node,
            token_contract,
            bridge_contract,
            dao_account,
            required_balance_for_fin_transfer,
            ..
        } = setup_contracts(build_artifacts).await?;
        let (amount, fee) = (1000, 1);

        fund_bridge(&node, &token_contract, bridge_contract.account_id(), amount).await?;

        let storage_deposit_actions = vec![
            StorageDepositAction {
                token_id: token_contract.account_id().clone(),
                account_id: account_n(1),
                storage_deposit_amount: Some(NEP141_DEPOSIT.as_yoctonear()),
            },
            StorageDepositAction {
                token_id: token_contract.account_id().clone(),
                account_id: dao_account.clone(),
                storage_deposit_amount: Some(NEP141_DEPOSIT.as_yoctonear()),
            },
        ];
        let attached_deposit = NEP141_DEPOSIT
            .saturating_mul(2)
            .saturating_add(required_balance_for_fin_transfer);

        bridge_contract
            .call_function(
                "fin_transfer_as_dao",
                FinTransferAsDaoArgs {
                    init_transfer: init_transfer_message(
                        OmniAddress::Near(account_n(1)),
                        amount,
                        fee,
                    ),
                    storage_deposit_actions,
                },
            )
            .transaction()
            .deposit(attached_deposit)
            .max_gas()
            .with_signer(dao_account.clone(), node.signer.clone())
            .send_to(&node.network)
            .await?
            .into_result()?;

        assert_eq!(
            amount - fee,
            ft_balance_of(&node, &token_contract, &account_n(1)).await?
        );
        assert_eq!(
            fee,
            ft_balance_of(&node, &token_contract, &dao_account).await?
        );
        assert_eq!(
            0,
            ft_balance_of(&node, &token_contract, bridge_contract.account_id()).await?
        );

        assert!(is_transfer_finalised(&node, &bridge_contract, 1).await?);

        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn test_fin_transfer_as_dao_non_dao_caller_rejected(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let TestSetup {
            node,
            bridge_contract,
            relayer_account,
            ..
        } = setup_contracts(build_artifacts).await?;

        let err = bridge_contract
            .call_function(
                "fin_transfer_as_dao",
                FinTransferAsDaoArgs {
                    init_transfer: init_transfer_message(OmniAddress::Near(account_n(1)), 1000, 0),
                    storage_deposit_actions: Vec::new(),
                },
            )
            .transaction()
            .max_gas()
            .with_signer(relayer_account.clone(), node.signer.clone())
            .send_to(&node.network)
            .await?
            .into_result()
            .expect_err("non-DAO caller must be rejected")
            .to_string();

        assert!(
            err.contains("Insufficient permissions"),
            "unexpected error: {err}"
        );
        Ok(())
    }

    async fn get_locked_tokens(
        node: &Node,
        bridge_contract: &Contract,
        chain_kind: ChainKind,
        token_id: &AccountId,
    ) -> anyhow::Result<u128> {
        let locked_tokens: Option<U128> = bridge_contract
            .call_function(
                "get_locked_tokens",
                json!({
                    "chain_kind": chain_kind,
                    "token_id": token_id,
                }),
            )
            .read_only()
            .fetch_from(&node.network)
            .await?
            .data;
        Ok(locked_tokens.unwrap_or(U128(0)).0)
    }

    #[rstest]
    #[tokio::test]
    async fn test_fin_transfer_as_dao_to_other_chain_creates_pending_transfer(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let TestSetup {
            node,
            token_contract,
            bridge_contract,
            dao_account,
            required_balance_for_fin_transfer,
            ..
        } = setup_contracts(build_artifacts).await?;
        let (amount, fee) = (1000, 1);

        let locked_eth_before = get_locked_tokens(
            &node,
            &bridge_contract,
            ChainKind::Eth,
            token_contract.account_id(),
        )
        .await?;
        let locked_base_before = get_locked_tokens(
            &node,
            &bridge_contract,
            ChainKind::Base,
            token_contract.account_id(),
        )
        .await?;

        let required_balance_for_init_transfer: NearToken = bridge_contract
            .call_function(
                "required_balance_for_init_transfer",
                json!({ "msg": None::<String> }),
            )
            .read_only()
            .fetch_from(&node.network)
            .await?
            .data;

        // No token payout on NEAR happens for a routed transfer, so no
        // storage deposit actions are needed.
        bridge_contract
            .call_function(
                "fin_transfer_as_dao",
                FinTransferAsDaoArgs {
                    init_transfer: init_transfer_message(base_eoa_address(), amount, fee),
                    storage_deposit_actions: Vec::new(),
                },
            )
            .transaction()
            .deposit(
                required_balance_for_fin_transfer
                    .saturating_add(required_balance_for_init_transfer),
            )
            .max_gas()
            .with_signer(dao_account.clone(), node.signer.clone())
            .send_to(&node.network)
            .await?
            .into_result()?;

        assert!(is_transfer_finalised(&node, &bridge_contract, 1).await?);

        // The pending transfer message awaits the usual sign_transfer flow
        let transfer_message: TransferMessage = bridge_contract
            .call_function(
                "get_transfer_message",
                json!({
                    "transfer_id": TransferId {
                        origin_chain: ChainKind::Eth,
                        origin_nonce: 1,
                    },
                }),
            )
            .read_only()
            .fetch_from(&node.network)
            .await?
            .data;
        assert_eq!(base_eoa_address(), transfer_message.recipient);
        assert_eq!(amount, transfer_message.amount.0);
        assert_eq!(fee, transfer_message.fee.fee.0);

        // Locked-token lanes moved: origin unlocked, destination locked
        assert_eq!(
            locked_eth_before - amount,
            get_locked_tokens(
                &node,
                &bridge_contract,
                ChainKind::Eth,
                token_contract.account_id()
            )
            .await?
        );
        assert_eq!(
            locked_base_before + amount,
            get_locked_tokens(
                &node,
                &bridge_contract,
                ChainKind::Base,
                token_contract.account_id()
            )
            .await?
        );
        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn test_fin_transfer_as_dao_chain_mismatch_rejected(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let TestSetup {
            node,
            bridge_contract,
            dao_account,
            ..
        } = setup_contracts(build_artifacts).await?;

        // Sender on Base while token and emitter are on Eth
        let mut init_transfer = init_transfer_message(OmniAddress::Near(account_n(1)), 1000, 0);
        init_transfer.sender = base_eoa_address();

        let err = bridge_contract
            .call_function(
                "fin_transfer_as_dao",
                FinTransferAsDaoArgs {
                    init_transfer,
                    storage_deposit_actions: Vec::new(),
                },
            )
            .transaction()
            .max_gas()
            .with_signer(dao_account.clone(), node.signer.clone())
            .send_to(&node.network)
            .await?
            .into_result()
            .expect_err("chain mismatch must be rejected")
            .to_string();

        assert!(
            err.contains("ERR_CANNOT_DETERMINE_ORIGIN_CHAIN"),
            "unexpected error: {err}"
        );
        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn test_fin_transfer_as_dao_unknown_emitter_rejected(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let TestSetup {
            node,
            bridge_contract,
            dao_account,
            ..
        } = setup_contracts(build_artifacts).await?;

        // Consistent chains, but the emitter is not the registered Eth factory
        let mut init_transfer = init_transfer_message(OmniAddress::Near(account_n(1)), 1000, 0);
        init_transfer.emitter_address = eth_eoa_address();

        let err = bridge_contract
            .call_function(
                "fin_transfer_as_dao",
                FinTransferAsDaoArgs {
                    init_transfer,
                    storage_deposit_actions: Vec::new(),
                },
            )
            .transaction()
            .max_gas()
            .with_signer(dao_account.clone(), node.signer.clone())
            .send_to(&node.network)
            .await?
            .into_result()
            .expect_err("unknown emitter must be rejected")
            .to_string();

        assert!(
            err.contains("ERR_UNKNOWN_FACTORY"),
            "unexpected error: {err}"
        );

        assert!(
            !is_transfer_finalised(&node, &bridge_contract, 1).await?,
            "failed finalization must not consume the transfer id"
        );
        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn test_fin_transfer_as_dao_missing_storage_actions_rejected(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let TestSetup {
            node,
            bridge_contract,
            dao_account,
            ..
        } = setup_contracts(build_artifacts).await?;

        // A valid transfer to a NEAR recipient but WITHOUT the required
        // storage deposit action for the recipient: must fail with the
        // dedicated error (short-circuit in process_fin_transfer_to_near),
        // not an out-of-bounds panic, and must not consume the transfer id.
        let err = bridge_contract
            .call_function(
                "fin_transfer_as_dao",
                FinTransferAsDaoArgs {
                    init_transfer: init_transfer_message(OmniAddress::Near(account_n(1)), 1000, 0),
                    storage_deposit_actions: Vec::new(),
                },
            )
            .transaction()
            .max_gas()
            .with_signer(dao_account.clone(), node.signer.clone())
            .send_to(&node.network)
            .await?
            .into_result()
            .expect_err("missing recipient storage action must be rejected")
            .to_string();

        assert!(
            err.contains("ERR_STORAGE_RECIPIENT_OMITTED"),
            "unexpected error: {err}"
        );

        assert!(
            !is_transfer_finalised(&node, &bridge_contract, 1).await?,
            "failed finalization must not consume the transfer id"
        );
        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn test_fin_transfer_proof_after_dao_rejected(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let TestSetup {
            node,
            token_contract,
            bridge_contract,
            dao_account,
            relayer_account,
            required_balance_for_fin_transfer,
        } = setup_contracts(build_artifacts).await?;
        let amount = 1000;

        fund_bridge(&node, &token_contract, bridge_contract.account_id(), amount).await?;

        // 1) DAO finalizes without proof
        bridge_contract
            .call_function(
                "fin_transfer_as_dao",
                FinTransferAsDaoArgs {
                    init_transfer: init_transfer_message(
                        OmniAddress::Near(account_n(1)),
                        amount,
                        0,
                    ),
                    storage_deposit_actions: vec![StorageDepositAction {
                        token_id: token_contract.account_id().clone(),
                        account_id: account_n(1),
                        storage_deposit_amount: Some(NEP141_DEPOSIT.as_yoctonear()),
                    }],
                },
            )
            .transaction()
            .deposit(NEP141_DEPOSIT.saturating_add(required_balance_for_fin_transfer))
            .max_gas()
            .with_signer(dao_account.clone(), node.signer.clone())
            .send_to(&node.network)
            .await?
            .into_result()?;

        // 2) A proof for the same transfer id arrives later — must be rejected
        let err = fin_transfer_with_proof(
            &node,
            &bridge_contract,
            &relayer_account,
            init_transfer_message(OmniAddress::Near(account_n(1)), amount, 0),
            vec![StorageDepositAction {
                token_id: token_contract.account_id().clone(),
                account_id: account_n(1),
                storage_deposit_amount: None,
            }],
            required_balance_for_fin_transfer,
        )
        .await?
        .into_result()
        .expect_err("replay with proof must be rejected")
        .to_string();

        assert!(
            err.contains("ERR_TRANSFER_ALREADY_FINALISED"),
            "unexpected error: {err}"
        );

        // Recipient was paid exactly once
        assert_eq!(
            amount,
            ft_balance_of(&node, &token_contract, &account_n(1)).await?
        );
        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn test_fin_transfer_as_dao_after_proof_rejected(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let TestSetup {
            node,
            token_contract,
            bridge_contract,
            dao_account,
            relayer_account,
            required_balance_for_fin_transfer,
        } = setup_contracts(build_artifacts).await?;
        let amount = 1000;

        fund_bridge(&node, &token_contract, bridge_contract.account_id(), amount).await?;

        // 1) Normal proof-based finalization
        fin_transfer_with_proof(
            &node,
            &bridge_contract,
            &relayer_account,
            init_transfer_message(OmniAddress::Near(account_n(1)), amount, 0),
            vec![StorageDepositAction {
                token_id: token_contract.account_id().clone(),
                account_id: account_n(1),
                storage_deposit_amount: Some(NEP141_DEPOSIT.as_yoctonear()),
            }],
            NEP141_DEPOSIT.saturating_add(required_balance_for_fin_transfer),
        )
        .await?
        .into_result()
        .expect("proof-based finalization must succeed");

        // 2) DAO tries to finalize the same transfer id — must be rejected
        let err = bridge_contract
            .call_function(
                "fin_transfer_as_dao",
                FinTransferAsDaoArgs {
                    init_transfer: init_transfer_message(
                        OmniAddress::Near(account_n(1)),
                        amount,
                        0,
                    ),
                    storage_deposit_actions: vec![StorageDepositAction {
                        token_id: token_contract.account_id().clone(),
                        account_id: account_n(1),
                        storage_deposit_amount: None,
                    }],
                },
            )
            .transaction()
            .deposit(required_balance_for_fin_transfer)
            .max_gas()
            .with_signer(dao_account.clone(), node.signer.clone())
            .send_to(&node.network)
            .await?
            .into_result()
            .expect_err("DAO replay must be rejected")
            .to_string();

        assert!(
            err.contains("ERR_TRANSFER_ALREADY_FINALISED"),
            "unexpected error: {err}"
        );

        assert_eq!(
            amount,
            ft_balance_of(&node, &token_contract, &account_n(1)).await?
        );
        Ok(())
    }
}
