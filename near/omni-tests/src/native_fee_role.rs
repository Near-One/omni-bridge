#[cfg(test)]
mod tests {
    use near_api::{AccountId, Contract, NearToken};
    use near_sdk::{
        json_types::U128,
        serde_json::{self, json},
    };
    use omni_types::{near_events::OmniBridgeEvent, InitTransferMsg, OmniAddress, TransferMessage};
    use rstest::rstest;

    use crate::environment::Node;
    use crate::helpers::tests::{
        account_n, eth_eoa_address, eth_factory_address, get_event_data, locker_wasm,
        mock_prover_wasm, mock_token_wasm, NEP141_DEPOSIT,
    };

    struct TestEnv {
        node: Node,
        token_contract: Contract,
        locker_contract: Contract,
        sender_account: AccountId,
    }

    impl TestEnv {
        #[allow(clippy::too_many_lines)]
        async fn new(
            mock_token_wasm: Vec<u8>,
            mock_prover_wasm: Vec<u8>,
            locker_wasm: Vec<u8>,
        ) -> anyhow::Result<Self> {
            let node = Node::start().await?;

            // Deploy and initialize FT token
            let token_contract = node.deploy("token", &mock_token_wasm).await?;
            token_contract
                .call_function(
                    "new_default_meta",
                    json!({
                        "owner_id": token_contract.account_id(),
                        "total_supply": U128(u128::MAX)
                    }),
                )
                .transaction()
                .max_gas()
                .with_signer(token_contract.account_id().clone(), node.signer.clone())
                .send_to(&node.network)
                .await?
                .into_result()?;

            // Deploy and initialize locker
            let locker_contract = node.deploy("bridge", &locker_wasm).await?;
            locker_contract
                .call_function(
                    "new",
                    json!({
                        "mpc_signer": "mpc.testnet",
                        "nonce": U128(0),
                        "wnear_account_id": "wnear.testnet",
                        "btc_connector": "brg-dev.testnet",
                    }),
                )
                .transaction()
                .max_gas()
                .with_signer(locker_contract.account_id().clone(), node.signer.clone())
                .send_to(&node.network)
                .await?
                .into_result()?;

            let prover = node.deploy("prover", &mock_prover_wasm).await?;
            locker_contract
                .call_function(
                    "add_prover",
                    json!({
                        "chain": "Eth",
                        "account_id": prover.account_id(),
                    }),
                )
                .transaction()
                .max_gas()
                .with_signer(locker_contract.account_id().clone(), node.signer.clone())
                .send_to(&node.network)
                .await?
                .into_result()?;

            // Create admin account (this will be our DAO account)
            let admin_account = node.create_account(account_n(99)).await?;

            // Grant DAO role to admin account
            locker_contract
                .call_function(
                    "acl_grant_role",
                    json!({
                        "role": "DAO",
                        "account_id": admin_account,
                    }),
                )
                .transaction()
                .max_gas()
                .with_signer(locker_contract.account_id().clone(), node.signer.clone())
                .send_to(&node.network)
                .await?
                .into_result()?;

            // Create sender account
            let sender_account = node.create_account(account_n(1)).await?;

            // Register the accounts in the token contract
            token_contract
                .call_function(
                    "storage_deposit",
                    json!({
                        "account_id": locker_contract.account_id(),
                        "registration_only": true,
                    }),
                )
                .transaction()
                .deposit(NEP141_DEPOSIT)
                .max_gas()
                .with_signer(token_contract.account_id().clone(), node.signer.clone())
                .send_to(&node.network)
                .await?
                .into_result()?;

            token_contract
                .call_function(
                    "storage_deposit",
                    json!({
                        "account_id": sender_account,
                        "registration_only": true,
                    }),
                )
                .transaction()
                .deposit(NEP141_DEPOSIT)
                .max_gas()
                .with_signer(token_contract.account_id().clone(), node.signer.clone())
                .send_to(&node.network)
                .await?
                .into_result()?;

            // Transfer initial tokens to the sender account
            token_contract
                .call_function(
                    "ft_transfer",
                    json!({
                        "receiver_id": sender_account,
                        "amount": U128(1_000_000),
                        "memo": None::<String>,
                    }),
                )
                .transaction()
                .deposit(NearToken::from_yoctonear(1))
                .max_gas()
                .with_signer(token_contract.account_id().clone(), node.signer.clone())
                .send_to(&node.network)
                .await?
                .into_result()?;

            // Add the ETH factory address to the locker contract
            let eth_factory_address = eth_factory_address();
            locker_contract
                .call_function(
                    "add_factory",
                    json!({
                        "address": eth_factory_address,
                    }),
                )
                .transaction()
                .max_gas()
                .with_signer(locker_contract.account_id().clone(), node.signer.clone())
                .send_to(&node.network)
                .await?
                .into_result()?;

            Ok(Self {
                node,
                token_contract,
                locker_contract,
                sender_account,
            })
        }

        async fn grant_native_fee_restricted_role(
            &self,
            account_id: &AccountId,
        ) -> anyhow::Result<()> {
            self.locker_contract
                .call_function(
                    "acl_grant_role",
                    json!({
                        "role": "NativeFeeRestricted",
                        "account_id": account_id,
                    }),
                )
                .transaction()
                .max_gas()
                .with_signer(
                    self.locker_contract.account_id().clone(),
                    self.node.signer.clone(),
                )
                .send_to(&self.node.network)
                .await?
                .into_result()?;

            Ok(())
        }

        async fn revoke_native_fee_restricted_role(
            &self,
            account_id: &AccountId,
        ) -> anyhow::Result<()> {
            self.locker_contract
                .call_function(
                    "acl_revoke_role",
                    json!({
                        "role": "NativeFeeRestricted",
                        "account_id": account_id,
                    }),
                )
                .transaction()
                .max_gas()
                .with_signer(
                    self.locker_contract.account_id().clone(),
                    self.node.signer.clone(),
                )
                .send_to(&self.node.network)
                .await?
                .into_result()?;

            Ok(())
        }

        async fn initialize_transfer(
            &self,
            amount: u128,
            native_fee: u128,
            token_fee: u128,
            should_succeed: bool,
        ) -> anyhow::Result<Option<TransferMessage>> {
            // Prepare storage deposit for the sender
            let required_balance_account: NearToken = self
                .locker_contract
                .call_function("required_balance_for_account", ())
                .read_only()
                .fetch_from(&self.node.network)
                .await?
                .data;

            let init_transfer_msg = InitTransferMsg {
                native_token_fee: U128(native_fee),
                fee: U128(token_fee),
                recipient: eth_eoa_address(),
                msg: None,
                external_id: None,
            };

            let required_balance_init_transfer: NearToken = self
                .locker_contract
                .call_function(
                    "required_balance_for_init_transfer",
                    json!({
                        "recipient": init_transfer_msg.recipient,
                        "sender": OmniAddress::Near(self.sender_account.clone()),
                    }),
                )
                .read_only()
                .fetch_from(&self.node.network)
                .await?
                .data;

            // Deposit to storage
            let storage_deposit_amount = required_balance_account
                .saturating_add(NearToken::from_yoctonear(native_fee))
                .saturating_add(required_balance_init_transfer);

            self.locker_contract
                .call_function(
                    "storage_deposit",
                    json!({
                        "account_id": self.sender_account,
                    }),
                )
                .transaction()
                .deposit(storage_deposit_amount)
                .max_gas()
                .with_signer(self.sender_account.clone(), self.node.signer.clone())
                .send_to(&self.node.network)
                .await?
                .into_result()?;

            // Initiate the transfer
            let transfer_result = self
                .token_contract
                .call_function(
                    "ft_transfer_call",
                    json!({
                        "receiver_id": self.locker_contract.account_id(),
                        "amount": U128(amount),
                        "memo": None::<String>,
                        "msg": serde_json::to_string(&init_transfer_msg)?,
                    }),
                )
                .transaction()
                .deposit(NearToken::from_yoctonear(1))
                .max_gas()
                .with_signer(self.sender_account.clone(), self.node.signer.clone())
                .send_to(&self.node.network)
                .await?
                .into_full()
                .unwrap();

            // For the case where we expect failure
            if !should_succeed {
                assert_eq!(U128(0), transfer_result.clone().json().unwrap());
                return Ok(None);
            }
            assert_eq!(U128(amount), transfer_result.clone().json().unwrap());

            // For successful case, extract the transfer message
            let logs = transfer_result
                .logs()
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<String>>();

            let log_refs = logs.iter().collect::<Vec<&String>>();

            let omni_bridge_event: OmniBridgeEvent = serde_json::from_value(
                get_event_data("InitTransferEvent", &log_refs)?
                    .ok_or_else(|| anyhow::anyhow!("InitTransferEvent not found"))?,
            )?;

            let OmniBridgeEvent::InitTransferEvent { transfer_message } = omni_bridge_event else {
                anyhow::bail!("InitTransferEvent is found in unexpected event")
            };

            Ok(Some(transfer_message))
        }
    }

    #[rstest]
    #[tokio::test]
    async fn test_native_fee_restriction(
        mock_token_wasm: Vec<u8>,
        mock_prover_wasm: Vec<u8>,
        locker_wasm: Vec<u8>,
    ) -> anyhow::Result<()> {
        let env = TestEnv::new(mock_token_wasm, mock_prover_wasm, locker_wasm).await?;

        // 1. Test that an account can set a native fee when not restricted
        let transfer_amount = 100;
        let native_fee = NearToken::from_near(1).as_yoctonear();
        let token_fee = 10;

        let transfer_message = env
            .initialize_transfer(
                transfer_amount,
                native_fee,
                token_fee,
                true, // Should succeed
            )
            .await?
            .unwrap();

        assert_eq!(
            transfer_message.fee.native_fee.0, native_fee,
            "Native fee was not set correctly"
        );

        // 2. Grant NativeFeeRestricted role to the sender account
        env.grant_native_fee_restricted_role(&env.sender_account)
            .await?;

        // 3. Test that the account cannot set a native fee when restricted
        let result = env
            .initialize_transfer(
                transfer_amount,
                native_fee,
                token_fee,
                false, // Should fail
            )
            .await;

        assert!(
            result.is_ok(),
            "Transfer should have failed with the expected error"
        );

        // 4. Test that the account can still transfer with zero native fee
        let transfer_message = env
            .initialize_transfer(
                transfer_amount,
                0, // Zero native fee
                token_fee,
                true, // Should succeed
            )
            .await?
            .unwrap();

        assert_eq!(
            transfer_message.fee.native_fee.0, 0,
            "Native fee should be zero"
        );

        // 5. Revoke the NativeFeeRestricted role
        env.revoke_native_fee_restricted_role(&env.sender_account)
            .await?;

        // 6. Test that the account can set a native fee after role revocation
        let transfer_message = env
            .initialize_transfer(
                transfer_amount,
                native_fee,
                token_fee,
                true, // Should succeed
            )
            .await?
            .unwrap();

        assert_eq!(
            transfer_message.fee.native_fee.0, native_fee,
            "Native fee was not set correctly after role revocation"
        );

        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn test_role_persistence(
        mock_token_wasm: Vec<u8>,
        mock_prover_wasm: Vec<u8>,
        locker_wasm: Vec<u8>,
    ) -> anyhow::Result<()> {
        let env = TestEnv::new(mock_token_wasm, mock_prover_wasm, locker_wasm).await?;

        // 1. Check role is not granted initially
        let has_role: bool = env
            .locker_contract
            .call_function(
                "acl_has_role",
                json!({
                    "role": "NativeFeeRestricted",
                    "account_id": env.sender_account
                }),
            )
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;

        assert!(
            !has_role,
            "Account should not have NativeFeeRestricted role initially"
        );

        // 2. Grant the role
        env.grant_native_fee_restricted_role(&env.sender_account)
            .await?;

        // 3. Verify role is granted
        let has_role: bool = env
            .locker_contract
            .call_function(
                "acl_has_role",
                json!({
                    "role": "NativeFeeRestricted",
                    "account_id": env.sender_account
                }),
            )
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;

        assert!(
            has_role,
            "Account should have NativeFeeRestricted role after granting"
        );

        // 4. Revoke the role
        env.revoke_native_fee_restricted_role(&env.sender_account)
            .await?;

        // 5. Verify role is revoked
        let has_role: bool = env
            .locker_contract
            .call_function(
                "acl_has_role",
                json!({
                    "role": "NativeFeeRestricted",
                    "account_id": env.sender_account
                }),
            )
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;

        assert!(
            !has_role,
            "Account should not have NativeFeeRestricted role after revoking"
        );

        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn test_admin_permissions(
        mock_token_wasm: Vec<u8>,
        mock_prover_wasm: Vec<u8>,
        locker_wasm: Vec<u8>,
    ) -> anyhow::Result<()> {
        let env = TestEnv::new(mock_token_wasm, mock_prover_wasm, locker_wasm).await?;

        // Create a new account without special permissions
        let unauthorized_account = env.node.create_account(account_n(42)).await?;

        // Try to grant NativeFeeRestricted role using unauthorized account
        let _result = env
            .locker_contract
            .call_function(
                "acl_grant_role",
                json!({
                    "role": "NativeFeeRestricted",
                    "account_id": env.sender_account,
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(unauthorized_account.clone(), env.node.signer.clone())
            .send_to(&env.node.network)
            .await;

        // Verify that the role was NOT granted, regardless of whether the call succeeded or failed
        let role_granted: bool = env
            .locker_contract
            .call_function(
                "acl_has_role",
                json!({
                    "role": "NativeFeeRestricted",
                    "account_id": env.sender_account
                }),
            )
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;

        assert!(
            !role_granted,
            "Role should not be granted by unauthorized account"
        );

        // Verify that authorized admin can grant the role
        env.grant_native_fee_restricted_role(&env.sender_account)
            .await?;

        // Verify role was successfully granted
        let has_role: bool = env
            .locker_contract
            .call_function(
                "acl_has_role",
                json!({
                    "role": "NativeFeeRestricted",
                    "account_id": env.sender_account
                }),
            )
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;

        assert!(has_role, "DAO account should be able to grant roles");

        Ok(())
    }
}
