use solana_account_info::AccountInfo;
use solana_cpi::invoke_signed;
use solana_instruction::{AccountMeta, Instruction};
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;

solana_program_entrypoint::entrypoint!(process_instruction);

const INVOKE: u8 = 0;
const ASSERT_ONLY_SIGNER: u8 = 1;

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], ProgramError> {
        if self.0.len() < n {
            return Err(ProgramError::InvalidInstructionData);
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, ProgramError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, ProgramError> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }
}

fn account<'a, 'b>(
    accounts: &'a [AccountInfo<'b>],
    index: u8,
) -> Result<&'a AccountInfo<'b>, ProgramError> {
    accounts
        .get(index as usize)
        .ok_or(ProgramError::NotEnoughAccountKeys)
}

pub fn process_instruction(
    _program_id: &Pubkey,
    accounts: &[AccountInfo],
    data: &[u8],
) -> ProgramResult {
    let mut reader = Reader(data);
    while !reader.0.is_empty() {
        match reader.u8()? {
            INVOKE => {
                let program = *account(accounts, reader.u8()?)?.key;
                let signs_as_pool = reader.u8()? == 1;
                let bump = [reader.u8()?];
                let count = reader.u8()?;
                let mut metas = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    let key = *account(accounts, reader.u8()?)?.key;
                    let flags = reader.u8()?;
                    let is_signer = flags & 1 == 1;
                    metas.push(if flags & 2 == 2 {
                        AccountMeta::new(key, is_signer)
                    } else {
                        AccountMeta::new_readonly(key, is_signer)
                    });
                }
                let len = reader.u16()? as usize;
                let ix_data = reader.take(len)?.to_vec();
                let instruction = Instruction {
                    program_id: program,
                    accounts: metas,
                    data: ix_data,
                };
                let seeds: &[&[u8]] = &[b"pool", &bump];
                let signers: &[&[&[u8]]] = if signs_as_pool { &[seeds] } else { &[] };
                invoke_signed(&instruction, accounts, signers)?;
            }
            ASSERT_ONLY_SIGNER => {
                let expected = account(accounts, reader.u8()?)?;
                if !expected.is_signer || !expected.is_writable {
                    return Err(ProgramError::MissingRequiredSignature);
                }
                if accounts
                    .iter()
                    .any(|info| info.is_signer && info.key != expected.key)
                {
                    return Err(ProgramError::InvalidAccountData);
                }
            }
            _ => return Err(ProgramError::InvalidInstructionData),
        }
    }
    Ok(())
}
