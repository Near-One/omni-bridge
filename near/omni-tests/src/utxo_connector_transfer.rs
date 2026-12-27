#[cfg(test)]
mod tests {
    use near_api::{types::transaction::result::ExecutionFinalResult, Contract, NearToken};
    use near_sdk::{
        json_types::U128,
        serde_json::{self, json},
        AccountId,
    };
    use omni_types::{
        BridgeOnTransferMsg, ChainKind, InitTransferMsg, OmniAddress, TransferId, TransferMessage,
    };
    use rstest::rstest;

    use crate::helpers::tests::{account_n, base_eoa_address, build_artifacts};
    use crate::{environment::*, helpers::tests::BuildArtifacts};

    struct TestEnv {
        node: Node,
        token_contract: Contract,
        bridge_contract: Contract,
        utxo_connector: Contract,
        relayer_account: AccountId,
    }

    impl TestEnv {
        async fn new(build_artifacts: &BuildArtifacts) -> anyhow::Result<Self> {
            let env_builder = TestEnvBuilder::new(build_artifacts.clone())
                .await?
                .with_utxo_token()
                .await?;

            let relayer_account = env_builder.setup_trusted_relayer(account_n(10)).await?;
            env_builder.storage_deposit(&relayer_account).await?;
            env_builder
                .omni_storage_deposit(&relayer_account, 1_000_000_000_000_000_000_000_000)
                .await?;
            env_builder
                .mint_tokens(&relayer_account, 1_000_000_000)
                .await?;
            env_builder
                .bridge_contract
                .call_function(
                    "set_locked_tokens",
                    json!({
                        "args": [
                            {
                                "chain_kind": ChainKind::Base,
                                "token_id": env_builder.token.contract.account_id(),
                                "amount": U128(0),
                            },
                            {
                                "chain_kind": ChainKind::Near,
                                "token_id": env_builder.token.contract.account_id(),
                                "amount": U128(1_000_000_000),
                            }
                        ]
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

            env_builder
                .mint_tokens(
                    env_builder.utxo_connector.as_ref().unwrap().account_id(),
                    1_000_000_000_000,
                )
                .await?;

            Ok(Self {
                node: env_builder.node,
                token_contract: env_builder.token.contract,
                bridge_contract: env_builder.bridge_contract,
                utxo_connector: env_builder.utxo_connector.unwrap(),
                relayer_account,
            })
        }
    }

    async fn get_balance(
        node: &Node,
        token_contract: &Contract,
        account_id: &AccountId,
    ) -> anyhow::Result<U128> {
        let balance: U128 = token_contract
            .call_function(
                "ft_balance_of",
                json!({
                    "account_id": account_id,
                }),
            )
            .read_only()
            .fetch_from(&node.network)
            .await?
            .data;

        Ok(balance)
    }

    fn has_error_message(result: &ExecutionFinalResult, error_msg: &str) -> bool {
        let has_failure = result.failures().into_iter().any(|outcome| {
            outcome
                .clone()
                .into_result()
                .is_err_and(|err| format!("{err:?}").contains(error_msg))
        });

        has_failure || result.logs().iter().any(|log| log.contains(error_msg))
    }

    fn init_transfer_msg(native_token_fee: u128) -> String {
        serde_json::to_string(&BridgeOnTransferMsg::InitTransfer(InitTransferMsg {
            recipient: base_eoa_address(),
            fee: U128(1000),
            native_token_fee: U128(native_token_fee),
            msg: None,
            external_id: None,
        }))
        .unwrap()
    }

    async fn get_transfer_message(
        node: &Node,
        bridge_contract: &Contract,
    ) -> Option<TransferMessage> {
        bridge_contract
            .call_function(
                "get_transfer_message",
                json!({
                    "transfer_id": TransferId {
                        origin_chain: ChainKind::Near,
                        origin_nonce: 1,
                    },
                }),
            )
            .read_only()
            .fetch_from(&node.network)
            .await
            .ok()
            .map(|message| message.data)
    }

    #[rstest]
    #[tokio::test]
    async fn connector_init_transfer_without_native_fee_succeeds(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let env = TestEnv::new(build_artifacts).await?;
        let amount: u128 = 100_000_000;

        let connector_balance_before = get_balance(
            &env.node,
            &env.token_contract,
            env.utxo_connector.account_id(),
        )
        .await?;

        let result = env
            .utxo_connector
            .call_function(
                "verify_deposit",
                json!({
                    "amount": U128(amount),
                    "msg": init_transfer_msg(0),
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(env.relayer_account.clone(), env.node.signer.clone())
            .send_to(&env.node.network)
            .await?
            .into_result()?;

        assert!(
            result.failures().is_empty(),
            "Unexpected failures: {:?}",
            result.failures()
        );

        let connector_balance_after = get_balance(
            &env.node,
            &env.token_contract,
            env.utxo_connector.account_id(),
        )
        .await?;
        assert_eq!(
            connector_balance_before.0,
            connector_balance_after.0 + amount,
            "Connector should have spent the deposited amount"
        );

        let transfer_message = get_transfer_message(&env.node, &env.bridge_contract)
            .await
            .expect("Transfer message should be created");
        assert_eq!(transfer_message.amount.0, amount);
        assert_eq!(transfer_message.recipient, base_eoa_address());
        assert_eq!(
            transfer_message.sender,
            OmniAddress::Near(env.utxo_connector.account_id().clone())
        );
        assert_eq!(transfer_message.fee.native_fee.0, 0);

        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn connector_legacy_utxo_fin_transfer_creates_init_transfer(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let env = TestEnv::new(build_artifacts).await?;
        let amount: u128 = 100_000_000;

        let connector_balance_before = get_balance(
            &env.node,
            &env.token_contract,
            env.utxo_connector.account_id(),
        )
        .await?;

        // Legacy msg format; `utxo_id` is an arbitrary string, not `tx_hash@vout`.
        let legacy_msg = json!({
            "UtxoFinTransfer": {
                "msg": "",
                "recipient": base_eoa_address(),
                "relayer_fee": "1700",
                "utxo_id": "will_be_replaced_by_the_bridge",
            }
        })
        .to_string();

        let result = env
            .utxo_connector
            .call_function(
                "verify_deposit",
                json!({
                    "amount": U128(amount),
                    "msg": legacy_msg,
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(env.relayer_account.clone(), env.node.signer.clone())
            .send_to(&env.node.network)
            .await?
            .into_result()?;

        assert!(
            result.failures().is_empty(),
            "Unexpected failures: {:?}",
            result.failures()
        );

        let connector_balance_after = get_balance(
            &env.node,
            &env.token_contract,
            env.utxo_connector.account_id(),
        )
        .await?;
        assert_eq!(
            connector_balance_before.0,
            connector_balance_after.0 + amount,
            "Connector should have spent the deposited amount"
        );

        let transfer_message = get_transfer_message(&env.node, &env.bridge_contract)
            .await
            .expect("Transfer message should be created");
        assert_eq!(transfer_message.amount.0, amount);
        assert_eq!(transfer_message.recipient, base_eoa_address());
        assert_eq!(
            transfer_message.sender,
            OmniAddress::Near(env.utxo_connector.account_id().clone())
        );
        assert_eq!(transfer_message.fee.fee.0, 1700);
        assert_eq!(transfer_message.fee.native_fee.0, 0);
        assert_eq!(transfer_message.msg, "");
        assert!(transfer_message.origin_transfer_id.is_none());

        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn connector_init_transfer_with_native_fee_fails(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let env = TestEnv::new(build_artifacts).await?;
        let amount: u128 = 100_000_000;

        let connector_balance_before = get_balance(
            &env.node,
            &env.token_contract,
            env.utxo_connector.account_id(),
        )
        .await?;
        let relayer_storage_before: serde_json::Value = env
            .bridge_contract
            .call_function(
                "storage_balance_of",
                json!({ "account_id": env.relayer_account }),
            )
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;

        let result = env
            .utxo_connector
            .call_function(
                "verify_deposit",
                json!({
                    "amount": U128(amount),
                    "msg": init_transfer_msg(1_000_000),
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(env.relayer_account.clone(), env.node.signer.clone())
            .send_to(&env.node.network)
            .await?
            .into_full()
            .unwrap();

        assert!(has_error_message(&result, "ERR_NATIVE_FEE_FOR_UTXO_CHAIN"));

        let connector_balance_after = get_balance(
            &env.node,
            &env.token_contract,
            env.utxo_connector.account_id(),
        )
        .await?;
        assert_eq!(
            connector_balance_before.0, connector_balance_after.0,
            "Tokens should be fully refunded to the connector"
        );

        let relayer_storage_after: serde_json::Value = env
            .bridge_contract
            .call_function(
                "storage_balance_of",
                json!({ "account_id": env.relayer_account }),
            )
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert_eq!(
            relayer_storage_before["available"], relayer_storage_after["available"],
            "Relayer storage balance must not be charged"
        );

        assert!(get_transfer_message(&env.node, &env.bridge_contract)
            .await
            .is_none());

        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn test_untrusted_account_cannot_call_submit_transfer_to_utxo_chain_connector(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let env = TestEnv::new(build_artifacts).await?;

        // Create a random account that has no roles
        let random_account = env
            .node
            .create_account("random-user".parse().unwrap())
            .await?;

        // Verify this account is not a trusted relayer
        let is_trusted: bool = env
            .bridge_contract
            .call_function("is_trusted_relayer", json!({"account_id": random_account}))
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert!(
            !is_trusted,
            "random account should not be a trusted relayer"
        );

        // Attempt to call submit_transfer_to_utxo_chain_connector from the random account.
        // The #[trusted_relayer] guard should reject this before the method body runs,
        // so a dummy transfer_id is sufficient.
        let err = env
            .bridge_contract
            .call_function(
                "submit_transfer_to_utxo_chain_connector",
                json!({
                    "transfer_id": TransferId {
                        origin_chain: ChainKind::Near,
                        origin_nonce: 1,
                    },
                    "msg": "{}",
                    "fee_recipient": null,
                    "fee": null,
                }),
            )
            .transaction()
            .deposit(NearToken::from_yoctonear(1))
            .max_gas()
            .with_signer(random_account.clone(), env.node.signer.clone())
            .send_to(&env.node.network)
            .await?
            .into_result()
            .expect_err("Unprivileged account should not be able to submit the transfer")
            .to_string();

        assert!(
            err.contains("Relayer is not active"),
            "unexpected error: {err}"
        );

        Ok(())
    }
}
