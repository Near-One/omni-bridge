use alloy::{primitives::Log, rlp::Decodable, sol, sol_types::SolEvent};

use crate::{
    prover_result::{
        DeployTokenMessage, FinTransferMessage, InitTransferMessage, LogMetadataMessage, ProofKind,
        ProverResult,
    },
    stringify, ChainKind, Fee, OmniAddress, TokenName, TokenSymbol, TransferMsg, H160,
};

sol! {
    event InitTransfer(
        address indexed sender,
        address indexed tokenAddress,
        uint64 indexed originNonce,
        uint128 amount,
        uint128 fee,
        uint128 nativeTokenFee,
        string recipient,
        string message
    );

    event FinTransfer(
        uint8 indexed originChain,
        uint64 indexed originNonce,
        address tokenAddress,
        uint128 amount,
        address recipient,
        string feeRecipient
    );

    event DeployToken(
        address indexed tokenAddress,
        string token,
        string name,
        string symbol,
        uint8 decimals,
        uint8 originDecimals
    );

    event LogMetadata(
        address indexed tokenAddress,
        string name,
        string symbol,
        uint8 decimals
    );
}

#[allow(clippy::needless_pass_by_value)]
pub fn parse_evm_event<T: SolEvent, V: TryFromLog<Log<T>>>(
    chain_kind: ChainKind,
    log_rlp: Vec<u8>,
) -> Result<V, String>
where
    <V as TryFromLog<Log<T>>>::Error: std::fmt::Display,
{
    let rlp_decoded = Log::decode(&mut log_rlp.as_slice()).map_err(stringify)?;
    V::try_from_log(
        chain_kind,
        T::decode_log_validate(&rlp_decoded).map_err(stringify)?,
    )
    .map_err(stringify)
}

/// Dispatches EVM log parsing based on `ProofKind`, returning a typed `ProverResult`.
pub fn parse_evm_proof(
    kind: ProofKind,
    chain_kind: ChainKind,
    log_entry_data: Vec<u8>,
) -> Result<ProverResult, String> {
    match kind {
        ProofKind::InitTransfer => Ok(ProverResult::InitTransfer(parse_evm_event(
            chain_kind,
            log_entry_data,
        )?)),
        ProofKind::FinTransfer => Ok(ProverResult::FinTransfer(parse_evm_event(
            chain_kind,
            log_entry_data,
        )?)),
        ProofKind::DeployToken => Ok(ProverResult::DeployToken(parse_evm_event(
            chain_kind,
            log_entry_data,
        )?)),
        ProofKind::LogMetadata => Ok(ProverResult::LogMetadata(parse_evm_event(
            chain_kind,
            log_entry_data,
        )?)),
    }
}

pub trait TryFromLog<T>: Sized {
    type Error;
    fn try_from_log(chain_kind: ChainKind, value: T) -> Result<Self, Self::Error>;
}

impl TryFromLog<Log<FinTransfer>> for FinTransferMessage {
    type Error = String;

    fn try_from_log(chain_kind: ChainKind, event: Log<FinTransfer>) -> Result<Self, Self::Error> {
        Ok(Self {
            transfer_id: crate::TransferId {
                origin_chain: event.data.originChain.try_into()?,
                origin_nonce: event.data.originNonce,
            },
            amount: near_sdk::json_types::U128(event.data.amount),
            fee_recipient: event.data.feeRecipient.parse().ok(),
            emitter_address: OmniAddress::new_from_evm_address(
                chain_kind,
                H160(event.address.into()),
            )?,
        })
    }
}

impl TryFromLog<Log<InitTransfer>> for InitTransferMessage {
    type Error = String;

    fn try_from_log(chain_kind: ChainKind, event: Log<InitTransfer>) -> Result<Self, Self::Error> {
        Ok(Self {
            emitter_address: OmniAddress::new_from_evm_address(
                chain_kind,
                H160(event.address.into()),
            )?,
            origin_nonce: event.data.originNonce,
            token: OmniAddress::new_from_evm_address(chain_kind, H160(event.tokenAddress.into()))?,
            amount: near_sdk::json_types::U128(event.data.amount),
            recipient: event.data.recipient.parse().map_err(stringify)?,
            fee: Fee {
                fee: near_sdk::json_types::U128(event.data.fee),
                native_fee: near_sdk::json_types::U128(event.data.nativeTokenFee),
            },
            sender: OmniAddress::new_from_evm_address(chain_kind, H160(event.data.sender.into()))?,
            msg: TransferMsg::new(event.data.message).map_err(stringify)?,
        })
    }
}

impl TryFromLog<Log<DeployToken>> for DeployTokenMessage {
    type Error = String;

    fn try_from_log(chain_kind: ChainKind, event: Log<DeployToken>) -> Result<Self, Self::Error> {
        Ok(Self {
            token: event.data.token.parse().map_err(stringify)?,
            token_address: OmniAddress::new_from_evm_address(
                chain_kind,
                H160(event.data.tokenAddress.into()),
            )?,
            decimals: event.data.decimals,
            origin_decimals: event.data.originDecimals,
            emitter_address: OmniAddress::new_from_evm_address(
                chain_kind,
                H160(event.address.into()),
            )?,
        })
    }
}

impl TryFromLog<Log<LogMetadata>> for LogMetadataMessage {
    type Error = String;

    fn try_from_log(chain_kind: ChainKind, event: Log<LogMetadata>) -> Result<Self, Self::Error> {
        Ok(Self {
            token_address: OmniAddress::new_from_evm_address(
                chain_kind,
                H160(event.data.tokenAddress.into()),
            )?,
            name: TokenName::new(event.data.name).map_err(stringify)?,
            symbol: TokenSymbol::new(event.data.symbol).map_err(stringify)?,
            decimals: event.data.decimals,

            emitter_address: OmniAddress::new_from_evm_address(
                chain_kind,
                H160(event.address.into()),
            )?,
        })
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::IntoLogData;

    use super::*;
    sol! {
        event TestFinTransfer(
            uint8 indexed originChain,
            uint64 indexed originNonce,
            address tokenAddress,
            uint128 amount,
            address recipient,
            string feeRecipient
        );
    }

    #[test]
    fn test_decode_log_with_same_params_with_validation() {
        let event = FinTransfer {
            originChain: 1,
            originNonce: 50,
            amount: 100,
            tokenAddress: [0; 20].into(),
            recipient: [0; 20].into(),
            feeRecipient: "some_fee_recipient".to_owned(),
        };
        let test_event = TestFinTransfer {
            originChain: event.originChain,
            originNonce: event.originNonce,
            amount: event.amount,
            tokenAddress: event.tokenAddress,
            recipient: event.recipient,
            feeRecipient: event.feeRecipient.clone(),
        };
        let log = Log {
            address: [1; 20].into(),
            data: event.to_log_data(),
        };
        let test_log = Log {
            address: log.address,
            data: test_event.to_log_data(),
        };

        assert_ne!(log, test_log);

        let decoded_log = FinTransfer::decode_log_validate(&log).unwrap();
        let decoded_test_log = TestFinTransfer::decode_log_validate(&test_log).unwrap();

        assert_ne!(FinTransfer::SIGNATURE_HASH, TestFinTransfer::SIGNATURE_HASH);
        assert_eq!(FinTransfer::SIGNATURE_HASH, decoded_log.topics().0);
        assert_eq!(TestFinTransfer::SIGNATURE_HASH, decoded_test_log.topics().0);
    }
}
