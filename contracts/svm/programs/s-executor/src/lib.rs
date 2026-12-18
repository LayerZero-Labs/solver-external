use anchor_lang::{
    prelude::*,
    solana_program::{instruction::Instruction, program::invoke_signed},
    system_program,
};
use anchor_spl::{
    associated_token::{self, get_associated_token_address_with_program_id, AssociatedToken},
    token::spl_token::native_mint,
    token_interface::{
        self,
        spl_token_2022::{
            extension::{
                transfer_fee::TransferFeeAmount, BaseStateWithExtensions, StateWithExtensions,
            },
            state::Account as TokenState,
        },
        CloseAccount, Mint, SyncNative, TokenInterface, TransferChecked,
    },
};

declare_id!("2CYqD1rAjnT9J5AM8FduDCkZnNaS4v8BzhaN1g4T4JqU");

pub const NATIVE_SOL: Pubkey = pubkey!("So11111111111111111111111111111111111111111");

type Seeds<'a> = &'a [&'a [&'a [u8]]];

#[program]
pub mod s_executor {
    use super::*;

    pub fn deposit(ctx: Context<UserPayment>, quote: Quote, amount: u64) -> Result<()> {
        let accounts = &ctx.accounts;
        let from = Holding::parse(
            &accounts.user_account,
            &accounts.mint,
            &accounts.token_program,
        )?;
        let to = Holding::parse(
            &accounts.vault_account,
            &accounts.mint,
            &accounts.token_program,
        )?;
        let amount = from.send(&to, accounts.user.as_ref(), amount, &[])?;
        emit_cpi!(Deposited {
            depositor: accounts.user.key(),
            vault: to.holder(),
            quote,
            token: to.token(),
            amount,
        });
        Ok(())
    }

    pub fn forward(ctx: Context<Forward>, quote: Quote, min_deposit_amount: u64) -> Result<()> {
        let accounts = &ctx.accounts;
        let forwarder = accounts.forwarder.as_ref();
        let user = accounts.user.as_ref();
        let seeds: Seeds = &[&[b"forwarder", &[ctx.bumps.forwarder]]];
        let from = Holding::parse(
            &accounts.forwarder_account,
            &accounts.mint,
            &accounts.token_program,
        )?;
        let to = Holding::parse(
            &accounts.vault_account,
            &accounts.mint,
            &accounts.token_program,
        )?;
        let balance = from.balance()?;
        require!(
            balance > 0 && balance >= min_deposit_amount,
            SExecutorError::InsufficientDepositAmount
        );
        let amount = from.send(&to, forwarder, balance, seeds)?;
        close(from.account(), user, forwarder, seeds)?;
        sweep(forwarder, user, seeds)?;
        emit_cpi!(Deposited {
            depositor: user.key(),
            vault: to.holder(),
            quote,
            token: to.token(),
            amount,
        });
        Ok(())
    }

    pub fn swap_fee(
        ctx: Context<UserPayment>,
        quote_id: [u8; 32],
        fee_amount: u64,
        fee_token: Pubkey,
    ) -> Result<()> {
        let accounts = &ctx.accounts;
        let (mint, token_program) = (&accounts.mint, &accounts.token_program);
        let from = Holding::of(fee_token, &accounts.user_account, mint, token_program)?;
        let to = Holding::of(fee_token, &accounts.vault_account, mint, token_program)?;
        let fee_amount = from.send(&to, accounts.user.as_ref(), fee_amount, &[])?;
        emit_cpi!(Swapped {
            quote_id,
            sender: accounts.user.key(),
            fee_token,
            fee_amount,
            vault: to.holder(),
        });
        Ok(())
    }

    pub fn swap_fee_and_forward(
        ctx: Context<SwapFeeAndForward>,
        quote_id: [u8; 32],
        fee_amount: u64,
        min_amount: u64,
        destination_token: Pubkey,
    ) -> Result<()> {
        let accounts = &ctx.accounts;
        let user = accounts.user.as_ref();
        let swapper = accounts.swapper.as_ref();
        let seeds: Seeds = &[&[b"swap", user.key.as_ref(), &[ctx.bumps.swapper]]];
        let (mint, token_program) = (&accounts.mint, &accounts.token_program);
        let of = |account| Holding::of(destination_token, account, mint, token_program);
        let from = Holding::parse(&accounts.swapper_account, mint, token_program)?;
        let vault = of(&accounts.vault_account)?;
        let recipient = of(&accounts.recipient_account)?;
        if let Holding::Token { holder, .. } = recipient {
            require_keys_eq!(
                accounts.recipient_account.key(),
                get_associated_token_address_with_program_id(
                    &holder,
                    &mint.key(),
                    &token_program.key(),
                )
            );
        }
        let rest = from
            .balance()?
            .checked_sub(fee_amount)
            .ok_or(SExecutorError::InsufficientDestinationAmount)?;
        let fee_amount = from.send(&vault, swapper, fee_amount, seeds)?;
        let amount = from.send(&recipient, swapper, rest, seeds)?;
        require!(
            amount > 0 && amount >= min_amount,
            SExecutorError::InsufficientDestinationAmount
        );
        if is_closable(from.account(), swapper.key) {
            close(from.account(), user, swapper, seeds)?;
        }
        sweep(swapper, user, seeds)?;
        emit_cpi!(Swapped {
            quote_id,
            sender: user.key(),
            fee_token: vault.token(),
            fee_amount,
            vault: vault.holder(),
        });
        Ok(())
    }

    pub fn withdraw_and_swap<'info>(
        ctx: Context<'info, WithdrawAndSwap<'info>>,
        quote_id: [u8; 32],
        delivery_id: [u8; 32],
        delivery_token: Pubkey,
        destination_token: Pubkey,
        delivery_amount: u64,
        destination_min_amount: u64,
        swap_instructions: Vec<SwapInstruction>,
    ) -> Result<()> {
        let accounts = &ctx.accounts;
        let vault = accounts.vault.as_ref();
        let sandbox = accounts.sandbox.as_ref();
        let seeds: Seeds = &[&[
            b"sandbox",
            vault.key.as_ref(),
            &quote_id,
            &[ctx.bumps.sandbox],
        ]];
        let swaps = swap_calls(ctx.remaining_accounts, swap_instructions, sandbox.key)?;
        for (account, mint, token_program) in [
            (
                &accounts.sandbox_input_account,
                &accounts.delivery_mint,
                &accounts.delivery_token_program,
            ),
            (
                &accounts.sandbox_output_account,
                &accounts.destination_mint,
                &accounts.destination_token_program,
            ),
        ] {
            associated_token::create_idempotent(CpiContext::new(
                accounts.associated_token_program.key(),
                associated_token::Create {
                    payer: vault.clone(),
                    associated_token: account.to_account_info(),
                    authority: sandbox.clone(),
                    mint: mint.to_account_info(),
                    system_program: accounts.system_program.to_account_info(),
                    token_program: token_program.to_account_info(),
                },
            ))?;
        }
        let source = Holding::of(
            delivery_token,
            &accounts.source_account,
            &accounts.delivery_mint,
            &accounts.delivery_token_program,
        )?;
        let input = Holding::parse(
            &accounts.sandbox_input_account,
            &accounts.delivery_mint,
            &accounts.delivery_token_program,
        )?;
        let output = Holding::parse(
            &accounts.sandbox_output_account,
            &accounts.destination_mint,
            &accounts.destination_token_program,
        )?;
        let recipient = Holding::of(
            destination_token,
            &accounts.recipient_account,
            &accounts.destination_mint,
            &accounts.destination_token_program,
        )?;
        let recipient_account = match recipient {
            Holding::Native(_) => accounts.recipient.key(),
            Holding::Token { holder, .. } => {
                require_keys_eq!(holder, accounts.recipient.key());
                get_associated_token_address_with_program_id(
                    accounts.recipient.key,
                    &accounts.destination_mint.key(),
                    &accounts.destination_token_program.key(),
                )
            }
        };
        require_keys_eq!(accounts.recipient_account.key(), recipient_account);

        source.send(&input, vault, delivery_amount, seeds)?;
        for (instruction, account_infos) in swaps {
            invoke_signed(&instruction, account_infos, seeds)?;
        }
        let amount = output.send(&recipient, sandbox, output.balance()?, seeds)?;
        require_gte!(
            amount,
            destination_min_amount,
            SExecutorError::InsufficientDestinationAmount
        );
        input.send(&source, sandbox, input.balance()?, seeds)?;
        close(input.account(), vault, sandbox, seeds)?;
        close(output.account(), vault, sandbox, seeds)?;
        for account in ctx.remaining_accounts {
            if is_closable(account, sandbox.key) {
                close(account, vault, sandbox, seeds)?;
            }
        }
        sweep(sandbox, vault, seeds)?;

        emit_cpi!(SwapWithdrawn {
            delivery_id,
            vault: vault.key(),
            delivery_token,
            delivery_amount,
            destination_token,
            recipient: accounts.recipient.key(),
            amount,
        });
        Ok(())
    }
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone)]
pub struct Quote {
    pub id: [u8; 32],
    pub destination_chain: u32,
    pub recipient: [u8; 32],
    pub refund_address: Pubkey,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone)]
pub struct SwapInstruction {
    pub data: Vec<u8>,
    pub account_count: u8,
}

#[event]
pub struct Deposited {
    pub depositor: Pubkey,
    pub vault: Pubkey,
    pub quote: Quote,
    pub token: Pubkey,
    pub amount: u64,
}

#[event]
pub struct Swapped {
    pub quote_id: [u8; 32],
    pub sender: Pubkey,
    pub fee_token: Pubkey,
    pub fee_amount: u64,
    pub vault: Pubkey,
}

#[event]
pub struct SwapWithdrawn {
    pub delivery_id: [u8; 32],
    pub vault: Pubkey,
    pub delivery_token: Pubkey,
    pub delivery_amount: u64,
    pub destination_token: Pubkey,
    pub recipient: Pubkey,
    pub amount: u64,
}

#[error_code]
pub enum SExecutorError {
    InsufficientDepositAmount,
    InsufficientDestinationAmount,
    ProgramIsSExecutor,
    TokenMismatch,
    SwapAccountsMismatch,
    SandboxNotEmpty,
}

#[event_cpi]
#[derive(Accounts)]
pub struct UserPayment<'info> {
    #[account(mut)]
    pub user: Signer<'info>,
    /// CHECK: parsed by `Holding::parse`.
    #[account(mut)]
    pub user_account: UncheckedAccount<'info>,
    /// CHECK: parsed by `Holding::parse`.
    #[account(mut)]
    pub vault_account: UncheckedAccount<'info>,
    #[account(mint::token_program = token_program)]
    pub mint: InterfaceAccount<'info, Mint>,
    pub token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

#[event_cpi]
#[derive(Accounts)]
pub struct Forward<'info> {
    #[account(mut)]
    pub user: Signer<'info>,
    /// CHECK: a System account at the forwarder PDA.
    #[account(mut, seeds = [b"forwarder"], bump)]
    pub forwarder: UncheckedAccount<'info>,
    /// CHECK: the associated token account of the forwarder, parsed by `Holding::parse`.
    #[account(
        mut,
        address = get_associated_token_address_with_program_id(&forwarder.key(), &mint.key(), &token_program.key())
    )]
    pub forwarder_account: UncheckedAccount<'info>,
    /// CHECK: parsed by `Holding::parse`.
    #[account(mut)]
    pub vault_account: UncheckedAccount<'info>,
    #[account(mint::token_program = token_program)]
    pub mint: InterfaceAccount<'info, Mint>,
    pub token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

#[event_cpi]
#[derive(Accounts)]
pub struct SwapFeeAndForward<'info> {
    #[account(mut)]
    pub user: Signer<'info>,
    /// CHECK: a System account at the swapper PDA of the user.
    #[account(mut, seeds = [b"swap", user.key().as_ref()], bump)]
    pub swapper: UncheckedAccount<'info>,
    /// CHECK: the associated token account of the swapper, parsed by `Holding::parse`.
    #[account(
        mut,
        address = get_associated_token_address_with_program_id(&swapper.key(), &mint.key(), &token_program.key())
    )]
    pub swapper_account: UncheckedAccount<'info>,
    /// CHECK: parsed by `Holding::of`.
    #[account(mut)]
    pub vault_account: UncheckedAccount<'info>,
    /// CHECK: parsed by `Holding::of`, and a token account is checked as the associated token account of its owner.
    #[account(mut)]
    pub recipient_account: UncheckedAccount<'info>,
    #[account(mint::token_program = token_program)]
    pub mint: InterfaceAccount<'info, Mint>,
    pub token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

#[event_cpi]
#[derive(Accounts)]
#[instruction(quote_id: [u8; 32])]
pub struct WithdrawAndSwap<'info> {
    #[account(mut)]
    pub vault: Signer<'info>,
    /// CHECK: a System account at the sandbox PDA, swept by `sweep`.
    #[account(mut, seeds = [b"sandbox", vault.key().as_ref(), quote_id.as_ref()], bump)]
    pub sandbox: UncheckedAccount<'info>,
    /// CHECK: parsed by `Holding::parse`.
    #[account(mut)]
    pub source_account: UncheckedAccount<'info>,
    /// CHECK: the associated token program checks the address.
    #[account(mut)]
    pub sandbox_input_account: UncheckedAccount<'info>,
    /// CHECK: the associated token program checks the address.
    #[account(mut)]
    pub sandbox_output_account: UncheckedAccount<'info>,
    /// CHECK: parsed by `Holding::of`.
    #[account(mut)]
    pub recipient_account: UncheckedAccount<'info>,
    #[account(mint::token_program = delivery_token_program)]
    pub delivery_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mint::token_program = destination_token_program)]
    pub destination_mint: Box<InterfaceAccount<'info, Mint>>,
    pub delivery_token_program: Interface<'info, TokenInterface>,
    pub destination_token_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
    /// CHECK: any account; the recipient account is checked against it.
    pub recipient: UncheckedAccount<'info>,
}

enum Holding<'a, 'info> {
    Native(&'a AccountInfo<'info>),
    Token {
        account: &'a AccountInfo<'info>,
        holder: Pubkey,
        mint: &'a InterfaceAccount<'info, Mint>,
    },
}

impl<'a, 'info> Holding<'a, 'info> {
    fn parse(
        account: &'a AccountInfo<'info>,
        mint: &'a InterfaceAccount<'info, Mint>,
        token_program: &Interface<'info, TokenInterface>,
    ) -> Result<Self> {
        require_keys_eq!(*account.owner, token_program.key());
        let state = StateWithExtensions::<TokenState>::unpack(&account.try_borrow_data()?)?.base;
        require_keys_eq!(state.mint, mint.key());
        Ok(Self::Token {
            account,
            holder: state.owner,
            mint,
        })
    }

    fn of(
        token: Pubkey,
        account: &'a AccountInfo<'info>,
        mint: &'a InterfaceAccount<'info, Mint>,
        token_program: &Interface<'info, TokenInterface>,
    ) -> Result<Self> {
        if token != NATIVE_SOL {
            require_keys_eq!(token, mint.key(), SExecutorError::TokenMismatch);
            return Self::parse(account, mint, token_program);
        }
        require!(
            mint.key() == native_mint::ID && token_program.key() == anchor_spl::token::ID,
            SExecutorError::TokenMismatch
        );
        require_keys_eq!(*account.owner, system_program::ID);
        Ok(Self::Native(account))
    }

    fn account(&self) -> &'a AccountInfo<'info> {
        match self {
            Self::Native(account) | Self::Token { account, .. } => account,
        }
    }

    fn holder(&self) -> Pubkey {
        match self {
            Self::Native(account) => account.key(),
            Self::Token { holder, .. } => *holder,
        }
    }

    fn token(&self) -> Pubkey {
        match self {
            Self::Native(_) => NATIVE_SOL,
            Self::Token { mint, .. } => mint.key(),
        }
    }

    fn balance(&self) -> Result<u64> {
        match self {
            Self::Native(account) => Ok(account.lamports()),
            Self::Token { account, .. } if account.lamports() == 0 => Ok(0),
            Self::Token { account, .. } => Ok(StateWithExtensions::<TokenState>::unpack(
                &account.try_borrow_data()?,
            )?
            .base
            .amount),
        }
    }

    fn send(
        &self,
        to: &Holding<'_, 'info>,
        authority: &AccountInfo<'info>,
        amount: u64,
        seeds: Seeds,
    ) -> Result<u64> {
        if amount == 0 {
            return Ok(0);
        }
        let before = to.balance()?;
        match (self, to) {
            (Self::Native(from), Holding::Native(to)) => pay(from, to, amount, seeds)?,
            (Self::Native(from), Holding::Token { account: to, .. }) => {
                pay(from, to, amount, seeds)?;
                token_interface::sync_native(CpiContext::new(
                    *to.owner,
                    SyncNative {
                        account: (*to).clone(),
                    },
                ))?;
            }
            (
                Self::Token {
                    account: from,
                    mint,
                    ..
                },
                Holding::Token { account: to, .. },
            ) => {
                token_interface::transfer_checked(
                    CpiContext::new_with_signer(
                        *from.owner,
                        TransferChecked {
                            from: (*from).clone(),
                            mint: mint.to_account_info(),
                            to: (*to).clone(),
                            authority: authority.clone(),
                        },
                        seeds,
                    ),
                    amount,
                    mint.decimals,
                )?;
            }
            (Self::Token { account: from, .. }, Holding::Native(to)) => {
                close(from, authority, authority, seeds)?;
                pay(authority, to, amount, seeds)?;
            }
        }
        to.balance()?
            .checked_sub(before)
            .ok_or_else(|| ProgramError::ArithmeticOverflow.into())
    }
}

fn pay<'info>(
    from: &AccountInfo<'info>,
    to: &AccountInfo<'info>,
    lamports: u64,
    seeds: Seeds,
) -> Result<()> {
    system_program::transfer(
        CpiContext::new_with_signer(
            system_program::ID,
            system_program::Transfer {
                from: from.clone(),
                to: to.clone(),
            },
            seeds,
        ),
        lamports,
    )
}

fn close<'info>(
    account: &AccountInfo<'info>,
    destination: &AccountInfo<'info>,
    authority: &AccountInfo<'info>,
    seeds: Seeds,
) -> Result<()> {
    if account.lamports() == 0 {
        return Ok(());
    }
    token_interface::close_account(CpiContext::new_with_signer(
        *account.owner,
        CloseAccount {
            account: account.clone(),
            destination: destination.clone(),
            authority: authority.clone(),
        },
        seeds,
    ))
}

fn sweep<'info>(pda: &AccountInfo<'info>, to: &AccountInfo<'info>, seeds: Seeds) -> Result<()> {
    let lamports = pda.lamports();
    if lamports == 0 {
        return Ok(());
    }
    require!(
        pda.owner == &system_program::ID && pda.data_is_empty(),
        SExecutorError::SandboxNotEmpty
    );
    pay(pda, to, lamports, seeds)
}

fn swap_calls<'a, 'info>(
    remaining_accounts: &'a [AccountInfo<'info>],
    swap_instructions: Vec<SwapInstruction>,
    sandbox: &Pubkey,
) -> Result<Vec<(Instruction, &'a [AccountInfo<'info>])>> {
    let mut rest = remaining_accounts;
    let mut calls = Vec::with_capacity(swap_instructions.len());
    for swap in swap_instructions {
        let count = 1 + usize::from(swap.account_count);
        require_gte!(rest.len(), count, SExecutorError::SwapAccountsMismatch);
        let (call, tail) = rest.split_at(count);
        rest = tail;
        let program = call[0].key;
        require_keys_neq!(*program, crate::ID, SExecutorError::ProgramIsSExecutor);
        let accounts = call[1..]
            .iter()
            .map(|info| AccountMeta {
                pubkey: *info.key,
                is_signer: info.key == sandbox,
                is_writable: info.is_writable || info.key == sandbox,
            })
            .collect();
        calls.push((
            Instruction {
                program_id: *program,
                accounts,
                data: swap.data,
            },
            call,
        ));
    }
    require!(rest.is_empty(), SExecutorError::SwapAccountsMismatch);
    Ok(calls)
}

fn is_closable(account: &AccountInfo, holder: &Pubkey) -> bool {
    if !account.is_writable
        || account.lamports() == 0
        || !(account.owner == &token_interface::ID || account.owner == &anchor_spl::token::ID)
    {
        return false;
    }
    let Ok(data) = account.try_borrow_data() else {
        return false;
    };
    let Ok(state) = StateWithExtensions::<TokenState>::unpack(&data) else {
        return false;
    };
    state.base.owner == *holder
        && state.base.amount == 0
        && Option::<Pubkey>::from(state.base.close_authority)
            .is_none_or(|authority| authority == *holder)
        && state
            .get_extension::<TransferFeeAmount>()
            .map_or(true, |fee| fee.closable().is_ok())
}
