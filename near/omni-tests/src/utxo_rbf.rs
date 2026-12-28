#[cfg(test)]
mod tests {
    use near_api::{types::transaction::result::TransactionResult, NearGas};
    use near_sdk::serde_json::{json, Value};
    use omni_types::ChainKind;
    use rstest::rstest;

    use crate::environment::{TestEnvBuilder, TestEnvBuilderWithToken};
    use crate::helpers::tests::{build_artifacts, BuildArtifacts};

    const ORIGINAL_BTC_PENDING_VERIFY_ID: &str = "pending-verify-id";

    fn rbf_output() -> Value {
        json!([
            {
                "value": 10_000,
                "script_pubkey": "0014d85c2b71d0060b09c9886aeb815e50991dda124d",
            },
        ])
    }

    async fn call_rbf_increase_gas_fee(
        env: &TestEnvBuilderWithToken,
        chain_specific_data: &Option<Value>,
    ) -> anyhow::Result<TransactionResult> {
        call_rbf_increase_gas_fee_with_gas(env, chain_specific_data, NearGas::from_tgas(300)).await
    }

    async fn call_rbf_increase_gas_fee_with_gas(
        env: &TestEnvBuilderWithToken,
        chain_specific_data: &Option<Value>,
        gas: NearGas,
    ) -> anyhow::Result<TransactionResult> {
        // The bridge account is the DAO in the test environment.
        Ok(env
            .bridge_contract
            .call_function(
                "rbf_increase_gas_fee",
                json!({
                    "chain_kind": ChainKind::Btc,
                    "original_btc_pending_verify_id": ORIGINAL_BTC_PENDING_VERIFY_ID,
                    "output": rbf_output(),
                    "chain_specific_data": chain_specific_data,
                }),
            )
            .transaction()
            .gas(gas)
            .with_signer(
                env.bridge_contract.account_id().clone(),
                env.node.signer.clone(),
            )
            .send_to(&env.node.network)
            .await?)
    }

    #[rstest]
    #[case::without_chain_specific_data(None)]
    #[case::with_chain_specific_data(Some(json!({
        "orchard_bundle_bytes": "CgsMDQ==",
        "expiry_height": 3_000_000,
    })))]
    #[tokio::test]
    async fn rbf_increase_gas_fee_forwards_args_to_connector(
        build_artifacts: &BuildArtifacts,
        #[case] chain_specific_data: Option<Value>,
    ) -> anyhow::Result<()> {
        let env = TestEnvBuilder::new(build_artifacts.clone())
            .await?
            .with_utxo_token()
            .await?;

        call_rbf_increase_gas_fee(&env, &chain_specific_data)
            .await?
            .into_result()?;

        let forwarded: Option<Value> = env
            .utxo_connector
            .as_ref()
            .unwrap()
            .call_function("get_last_withdraw_rbf_args", ())
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;

        assert_eq!(
            forwarded,
            Some(json!({
                "original_btc_pending_verify_id": ORIGINAL_BTC_PENDING_VERIFY_ID,
                "output": rbf_output(),
                "chain_specific_data": chain_specific_data,
            }))
        );

        Ok(())
    }

    #[rstest]
    #[case::missing_expiry_height(
        json!({ "orchard_bundle_bytes": "CgsMDQ==" }),
        "missing field `expiry_height`"
    )]
    #[case::bundle_not_base64(
        json!({ "orchard_bundle_bytes": "not base64!", "expiry_height": 1 }),
        "Invalid symbol"
    )]
    #[tokio::test]
    async fn rbf_increase_gas_fee_rejects_malformed_chain_specific_data(
        build_artifacts: &BuildArtifacts,
        #[case] chain_specific_data: Value,
        #[case] expected_error: &str,
    ) -> anyhow::Result<()> {
        let env = TestEnvBuilder::new(build_artifacts.clone())
            .await?
            .with_utxo_token()
            .await?;

        let err = call_rbf_increase_gas_fee(&env, &Some(chain_specific_data))
            .await?
            .into_result()
            .expect_err("malformed data must be rejected")
            .to_string();

        assert!(err.contains(expected_error), "unexpected error: {err}");

        let forwarded: Option<Value> = env
            .utxo_connector
            .as_ref()
            .unwrap()
            .call_function("get_last_withdraw_rbf_args", ())
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert_eq!(
            forwarded, None,
            "malformed data must not reach the connector"
        );

        Ok(())
    }

    // The connector's Zcash `withdraw_rbf` reserves 138 TGas on its own, so a call with
    // too little gas must fail in the bridge, where the caller keeps the attached deposit.
    #[rstest]
    #[tokio::test]
    async fn rbf_increase_gas_fee_with_too_little_gas_fails_in_bridge(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let env = TestEnvBuilder::new(build_artifacts.clone())
            .await?
            .with_utxo_token()
            .await?;

        let err = call_rbf_increase_gas_fee_with_gas(&env, &None, NearGas::from_tgas(150))
            .await?
            .into_result()
            .expect_err("150 TGas must not be enough")
            .to_string();

        assert!(
            err.contains("Exceeded the prepaid gas"),
            "unexpected error: {err}"
        );

        let forwarded: Option<Value> = env
            .utxo_connector
            .as_ref()
            .unwrap()
            .call_function("get_last_withdraw_rbf_args", ())
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert_eq!(forwarded, None, "the call must not reach the connector");

        Ok(())
    }
}
