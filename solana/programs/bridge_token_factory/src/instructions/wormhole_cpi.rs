declare_program!(wormhole_post_message_shim);
use anchor_lang::{
    prelude::*,
    solana_program::{
        instruction::{AccountMeta, Instruction},
        program::invoke_signed,
    },
    system_program::{transfer, Transfer},
    InstructionData,
};
use wormhole_anchor_sdk::wormhole::{self, program::Wormhole};
use wormhole_post_message_shim::program::WormholePostMessageShim;

use crate::{constants::CONFIG_SEED, state::config::Config};

#[derive(Accounts)]
pub struct WormholeCPI<'info> {
    /// Used as an emitter
    #[account(
        seeds = [CONFIG_SEED],
        bump = config.bumps.config,
    )]
    pub config: Box<Account<'info, Config>>,

    #[account(
        mut,
        seeds = [wormhole::BridgeData::SEED_PREFIX],
        bump = config.bumps.wormhole.bridge,
        seeds::program = wormhole_program.key,
    )]
    /// Wormhole bridge data account (a.k.a. its config).
    /// [`wormhole::post_message`] requires this account be mutable.
    pub bridge: Box<Account<'info, wormhole::BridgeData>>,

    #[account(
        mut,
        seeds = [wormhole::FeeCollector::SEED_PREFIX],
        bump = config.bumps.wormhole.fee_collector,
        seeds::program = wormhole_program.key
    )]
    /// Wormhole fee collector account, which requires lamports before the
    /// program can post a message (if there is a fee).
    /// [`wormhole::post_message`] requires this account be mutable.
    pub fee_collector: Box<Account<'info, wormhole::FeeCollector>>,

    #[account(
        mut,
        seeds = [
            wormhole::SequenceTracker::SEED_PREFIX,
            config.key().as_ref()
        ],
        bump = config.bumps.wormhole.sequence,
        seeds::program = wormhole_program.key
    )]
    /// CHECK: Emitter's sequence account. This is not created until the first
    /// message is posted, so it needs to be an [`UncheckedAccount`] for the
    /// [`initialize`](crate::initialize) instruction.
    /// [`wormhole::post_message`] requires this account be mutable.
    pub sequence: Account<'info, wormhole::SequenceTracker>,

    #[account(mut, seeds = [config.key().as_ref()], bump, seeds::program = wormhole_post_message_shim::ID)]
    /// CHECK: Wormhole Message. Wormhole shim doesn't require this to be signer or mutable
    /// Seeds constraint added for IDL generation / convenience, it will be enforced by the shim.
    pub message: UncheckedAccount<'info>,

    #[account(mut)]
    pub payer: Signer<'info>,

    pub clock: Sysvar<'info, Clock>,
    pub rent: Sysvar<'info, Rent>,

    /// Wormhole program.
    pub wormhole_program: Program<'info, Wormhole>,
    pub system_program: Program<'info, System>,

    pub wormhole_post_message_shim: Program<'info, WormholePostMessageShim>,
    /// CHECK: Shim event authority
    /// TODO: An address constraint could be included if this address was published to `wormhole_solana_consts`
    /// Address will be enforced by the shim.
    pub wormhole_post_message_shim_ea: UncheckedAccount<'info>,
}

impl WormholeCPI<'_> {
    /// While Wormhole publishes, the origin nonce is the Wormhole sequence of the message.
    /// Once Wormhole is disabled the sequence stops, so the program continues from it with its
    /// own counter, which then stays in use even if Wormhole is enabled again.
    ///
    /// Saves `config` itself. Do not call it from an instruction that also holds a `mut` copy of
    /// `config` (e.g. `FinalizeTransfer`): Anchor writes that copy back at the end and undoes the
    /// increment.
    pub fn next_origin_nonce(&mut self) -> Result<u64> {
        if self.config.next_origin_nonce == 0 {
            if !self.config.wormhole_disabled {
                return Ok(self.sequence.sequence);
            }
            self.config.next_origin_nonce = self.sequence.sequence;
        }
        require!(
            self.config.to_account_info().is_writable,
            anchor_lang::error::ErrorCode::ConstraintMut
        );

        let origin_nonce = self.config.next_origin_nonce;
        self.config.next_origin_nonce = origin_nonce + 1;
        self.config.exit(&crate::ID)?;

        Ok(origin_nonce)
    }

    pub fn post_message(&self, data: Vec<u8>) -> Result<()> {
        if self.config.wormhole_disabled {
            return self.emit_message(data);
        }

        // If Wormhole requires a fee before posting a message, we need to
        // transfer lamports to the fee collector. Otherwise
        // `wormhole::post_message` will fail.
        let fee = self.bridge.fee();
        if fee > 0 {
            transfer(
                CpiContext::new(
                    self.system_program.to_account_info(),
                    Transfer {
                        from: self.payer.to_account_info(),
                        to: self.fee_collector.to_account_info(),
                    },
                ),
                fee,
            )?;
        }

        wormhole_post_message_shim::cpi::post_message(
            CpiContext::new_with_signer(
                self.wormhole_post_message_shim.to_account_info(),
                wormhole_post_message_shim::cpi::accounts::PostMessage {
                    bridge: self.bridge.to_account_info(),
                    message: self.message.to_account_info(),
                    emitter: self.config.to_account_info(),
                    sequence: self.sequence.to_account_info(),
                    payer: self.payer.to_account_info(),
                    fee_collector: self.fee_collector.to_account_info(),
                    clock: self.clock.to_account_info(),
                    system_program: self.system_program.to_account_info(),
                    wormhole_program: self.wormhole_program.to_account_info(),
                    program: self.wormhole_post_message_shim.to_account_info(),
                    event_authority: self.wormhole_post_message_shim_ea.to_account_info(),
                },
                &[
                    &[CONFIG_SEED, &[self.config.bumps.config]], // emitter
                ],
            ),
            0,
            wormhole_post_message_shim::types::Finality::Finalized,
            data,
        )
    }

    /// Self-CPI that leaves the message in the transaction's inner instructions, where the MPC
    /// network reads it. Requires the bridge program account among the instruction's accounts.
    fn emit_message(&self, payload: Vec<u8>) -> Result<()> {
        let instruction = Instruction {
            program_id: crate::ID,
            accounts: vec![AccountMeta::new_readonly(self.config.key(), true)],
            data: crate::instruction::EmitMessage { payload }.data(),
        };
        invoke_signed(
            &instruction,
            &[self.config.to_account_info()],
            &[&[CONFIG_SEED, &[self.config.bumps.config]]],
        )?;

        Ok(())
    }
}
