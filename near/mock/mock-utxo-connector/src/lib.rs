use near_sdk::json_types::U128;
use near_sdk::serde_json;
use near_sdk::{ext_contract, near, AccountId, NearToken, PanicOnDefault, Promise};
use omni_types::btc::{ChainSpecificData, TxOut};
use omni_types::{BridgeOnTransferMsg, UtxoFinTransferMsg};

const ONE_YOCTO: NearToken = NearToken::from_yoctonear(1);

#[ext_contract(ext_token)]
pub trait ExtToken {
    fn ft_transfer_call(
        &mut self,
        receiver_id: AccountId,
        amount: U128,
        memo: Option<String>,
        msg: String,
    );
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct MockUtxoConnector {
    pub bridge_account: AccountId,
    pub token_account: AccountId,
    /// JSON of the arguments of the last `withdraw_rbf` call, for tests to inspect.
    pub last_withdraw_rbf_args: Option<String>,
}

#[allow(clippy::needless_pass_by_value)]
#[near]
impl MockUtxoConnector {
    #[init]
    pub fn new(bridge_account: AccountId, token_account: AccountId) -> Self {
        Self {
            bridge_account,
            token_account,
            last_withdraw_rbf_args: None,
        }
    }

    #[allow(clippy::missing_panics_doc)]
    pub fn verify_deposit(&mut self, amount: U128, msg: UtxoFinTransferMsg) -> Promise {
        ext_token::ext(self.token_account.clone())
            .with_attached_deposit(ONE_YOCTO)
            .ft_transfer_call(
                self.bridge_account.clone(),
                amount,
                None,
                serde_json::to_string(&BridgeOnTransferMsg::UtxoFinTransfer(msg)).unwrap(),
            )
    }

    /// Records the arguments so tests can check what the bridge forwarded.
    #[payable]
    pub fn withdraw_rbf(
        &mut self,
        original_btc_pending_verify_id: String,
        output: Vec<TxOut>,
        chain_specific_data: Option<ChainSpecificData>,
    ) {
        self.last_withdraw_rbf_args = Some(
            serde_json::json!({
                "original_btc_pending_verify_id": original_btc_pending_verify_id,
                "output": output,
                "chain_specific_data": chain_specific_data,
            })
            .to_string(),
        );
    }

    #[allow(clippy::missing_panics_doc)]
    pub fn get_last_withdraw_rbf_args(&self) -> Option<serde_json::Value> {
        self.last_withdraw_rbf_args
            .as_deref()
            .map(|args| serde_json::from_str(args).unwrap())
    }
}
