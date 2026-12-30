use pqcrypto_falcon::falcon512;
use pqcrypto_traits::sign::DetachedSignature;
use solana_client::rpc_client::RpcClient;
use solana_sdk::{
    pubkey::Pubkey,
    signature::Signer,
    signer::keypair::read_keypair_file,
};
use spl_associated_token_account::get_associated_token_address;
use crate::vector::{
    advance_vector_digest, create_advance_instruction, create_passthrough_instruction,
    FALCON512, FALCON512_SIGNATURE_LEN, VectorAccount,
};

use ore_mint_api::consts::{MINT_ADDRESS, TOKEN_DECIMALS};
use ore_stake_api::instruction::OreStakeInstruction;
use ore_stake_api::state::{stake_pda, treasury_pda, vesting_pda};
use ore_stake_api::ID as ORE_STAKE_PROGRAM;

use crate::config::OreConfig;
use crate::init::to_sdk_instruction;
use crate::keypair::{load_keypair, falcon_identity, vector_pda};

fn format_ore(amount: u64) -> String {
    let whole = amount / 10u64.pow(TOKEN_DECIMALS as u32);
    let frac = amount % 10u64.pow(TOKEN_DECIMALS as u32);
    if frac == 0 {
        format!("{whole} ORE")
    } else {
        let frac_str = format!("{frac:0>width$}", width = TOKEN_DECIMALS as usize);
        let trimmed = frac_str.trim_end_matches('0');
        format!("{whole}.{trimmed} ORE")
    }
}

/// Convert a solana_sdk::Pubkey to a solana_address::Address (for vector-core).
fn to_addr(pubkey: &Pubkey) -> solana_address::Address {
    solana_address::Address::new_from_array(pubkey.to_bytes())
}

/// Parse a human-readable ORE amount into base units.
fn parse_ore_amount(s: &str) -> anyhow::Result<u64> {
    let parts: Vec<&str> = s.split('.').collect();
    match parts.len() {
        1 => {
            let whole: u64 = parts[0].parse()?;
            Ok(whole * 10u64.pow(TOKEN_DECIMALS as u32))
        }
        2 => {
            let whole: u64 = parts[0].parse()?;
            let frac_str = parts[1];
            if frac_str.len() > TOKEN_DECIMALS as usize {
                anyhow::bail!("too many decimal places (max {TOKEN_DECIMALS})");
            }
            let frac: u64 = if frac_str.is_empty() {
                0
            } else {
                let padded = format!("{:0<width$}", frac_str, width = TOKEN_DECIMALS as usize);
                padded.parse()?
            };
            Ok(whole * 10u64.pow(TOKEN_DECIMALS as u32) + frac)
        }
        _ => anyhow::bail!("invalid amount format: {s}"),
    }
}

/// Sign an advance+passthrough transaction and submit it using a v0 transaction
/// with an Address Lookup Table for size compression.
fn sign_and_send(
    cfg: &OreConfig,
    identity: &[u8; 32],
    sk: &falcon512::SecretKey,
    sub_ix: solana_instruction::Instruction,
) -> anyhow::Result<()> {
    let fee_payer = read_keypair_file(cfg.fee_payer_path())
        .map_err(|e| anyhow::anyhow!("failed to read fee payer keypair: {e}"))?;
    let rpc = RpcClient::new(cfg.rpc_url());

    let (vector_addr, _bump) = crate::vector::find_vector_pda(&FALCON512, identity);
    let vector_pubkey = Pubkey::new_from_array(vector_addr.to_bytes());

    // Fetch current nonce
    let vector_account_data = rpc.get_account_data(&vector_pubkey)?;
    if vector_account_data.len() < VectorAccount::HEADER_LEN {
        anyhow::bail!("Smart wallet not initialized — run `ore init` first.");
    }
    let header: [u8; VectorAccount::HEADER_LEN] =
        vector_account_data[..VectorAccount::HEADER_LEN].try_into()?;
    let nonce = VectorAccount::from_header_bytes(&header).nonce;

    // Build passthrough
    let passthrough_ix = create_passthrough_instruction(&FALCON512, identity, &[sub_ix]);

    // Compute digest and sign
    let digest = advance_vector_digest(
        &FALCON512,
        &nonce,
        identity,
        &[],
        std::slice::from_ref(&passthrough_ix),
    );
    let raw_sig = falcon512::detached_sign(&digest, sk);
    let sig_bytes = raw_sig.as_bytes();
    let mut signature = [0u8; FALCON512_SIGNATURE_LEN];
    if sig_bytes.len() > FALCON512_SIGNATURE_LEN {
        anyhow::bail!("Falcon-512 signature too long");
    }
    signature[..sig_bytes.len()].copy_from_slice(sig_bytes);

    let advance_ix = create_advance_instruction(&FALCON512, identity, &signature);

    let sdk_advance = to_sdk_instruction(advance_ix);
    let sdk_passthrough = to_sdk_instruction(passthrough_ix);

    // Load the ALT for v0 transaction compression
    let alt_address_str = cfg.lookup_table.as_ref()
        .ok_or_else(|| anyhow::anyhow!("No lookup table configured — run `ore init` first."))?;
    let alt_address: Pubkey = alt_address_str.parse()?;
    let alt = crate::lookup_table::fetch_alt(&rpc, &alt_address)?;

    let recent_blockhash = rpc.get_latest_blockhash()?;
    let versioned_msg = compile_message(
        &fee_payer.pubkey(),
        sdk_advance,
        sdk_passthrough,
        alt,
        recent_blockhash,
    )?;
    let tx = solana_sdk::transaction::VersionedTransaction::try_new(versioned_msg, &[&fee_payer])?;

    crate::tx::send_and_confirm_versioned(&rpc, &tx, "Submitting transaction...")?;
    Ok(())
}

/// Compile the `[advance, passthrough]` pair into a v0 message. Accounts that
/// are missing from `alt` stay in the static key list.
#[allow(deprecated)] // solana_sdk::address_lookup_table is deprecated but functional
fn compile_message(
    fee_payer: &Pubkey,
    advance_ix: solana_sdk::instruction::Instruction,
    passthrough_ix: solana_sdk::instruction::Instruction,
    alt: solana_sdk::address_lookup_table::AddressLookupTableAccount,
    recent_blockhash: solana_sdk::hash::Hash,
) -> anyhow::Result<solana_sdk::message::VersionedMessage> {
    let msg = solana_sdk::message::v0::Message::try_compile(
        fee_payer,
        &[advance_ix, passthrough_ix],
        &[alt],
        recent_blockhash,
    )?;
    Ok(solana_sdk::message::VersionedMessage::V0(msg))
}

// The builders below mirror `ore_stake_api::sdk` but produce the
// `solana_instruction::Instruction` type that the passthrough builder takes.
// The unit tests compare each one with its SDK counterpart.

/// Build the ore-stake deposit instruction as a solana_instruction::Instruction
/// with the Vector PDA as authority (is_signer: false for passthrough).
fn build_deposit_ix(
    wallet: &Pubkey,
    fee_payer: &Pubkey,
    amount: u64,
    compound_fee: u64,
    compound_fee_deposit: u64,
) -> solana_instruction::Instruction {
    let ore_mint = Pubkey::new_from_array(MINT_ADDRESS.to_bytes());
    let stake = stake_pda(*wallet).0;
    let stake_tokens = get_associated_token_address(&stake, &ore_mint);
    let sender_ata = get_associated_token_address(wallet, &ore_mint);
    let treasury = treasury_pda().0;
    let vesting = vesting_pda().0;
    let program_id = ORE_STAKE_PROGRAM;

    // Data: [disc(1), amount(8), compound_fee(8), compound_fee_deposit(8)]
    let mut data = Vec::with_capacity(25);
    data.push(OreStakeInstruction::Deposit as u8);
    data.extend_from_slice(&amount.to_le_bytes());
    data.extend_from_slice(&compound_fee.to_le_bytes());
    data.extend_from_slice(&compound_fee_deposit.to_le_bytes());

    solana_instruction::Instruction {
        program_id: to_addr(&program_id),
        accounts: vec![
            solana_instruction::AccountMeta::new(to_addr(wallet), false),     // signer/authority (via PDA CPI)
            solana_instruction::AccountMeta::new(to_addr(fee_payer), true),   // payer (tx-level signer, propagates through CPI)
            solana_instruction::AccountMeta::new_readonly(to_addr(&ore_mint), false),
            solana_instruction::AccountMeta::new(to_addr(&sender_ata), false),
            solana_instruction::AccountMeta::new(to_addr(&stake), false),
            solana_instruction::AccountMeta::new(to_addr(&stake_tokens), false),
            solana_instruction::AccountMeta::new(to_addr(&treasury), false),
            solana_instruction::AccountMeta::new(to_addr(&vesting), false),
            solana_instruction::AccountMeta::new_readonly(to_addr(&solana_sdk::system_program::id()), false),
            solana_instruction::AccountMeta::new_readonly(to_addr(&spl_token::id()), false),
            solana_instruction::AccountMeta::new_readonly(to_addr(&spl_associated_token_account::id()), false),
            solana_instruction::AccountMeta::new_readonly(to_addr(&program_id), false),
        ],
        data,
    }
}

/// Build the ore-stake withdraw instruction as a solana_instruction::Instruction.
fn build_withdraw_ix(wallet: &Pubkey, amount: u64) -> solana_instruction::Instruction {
    let ore_mint = Pubkey::new_from_array(MINT_ADDRESS.to_bytes());
    let stake = stake_pda(*wallet).0;
    let stake_tokens = get_associated_token_address(&stake, &ore_mint);
    let recipient_ata = get_associated_token_address(wallet, &ore_mint);
    let treasury = treasury_pda().0;
    let vesting = vesting_pda().0;
    let program_id = ORE_STAKE_PROGRAM;

    // Data: [disc(1), amount(8)]
    let mut data = Vec::with_capacity(9);
    data.push(OreStakeInstruction::Withdraw as u8);
    data.extend_from_slice(&amount.to_le_bytes());

    solana_instruction::Instruction {
        program_id: to_addr(&program_id),
        accounts: vec![
            solana_instruction::AccountMeta::new(to_addr(wallet), false),  // signer (via CPI)
            solana_instruction::AccountMeta::new_readonly(to_addr(&ore_mint), false),
            solana_instruction::AccountMeta::new(to_addr(&recipient_ata), false),
            solana_instruction::AccountMeta::new(to_addr(&stake), false),
            solana_instruction::AccountMeta::new(to_addr(&stake_tokens), false),
            solana_instruction::AccountMeta::new(to_addr(&treasury), false),
            solana_instruction::AccountMeta::new(to_addr(&vesting), false),
            solana_instruction::AccountMeta::new_readonly(to_addr(&solana_sdk::system_program::id()), false),
            solana_instruction::AccountMeta::new_readonly(to_addr(&spl_token::id()), false),
            solana_instruction::AccountMeta::new_readonly(to_addr(&spl_associated_token_account::id()), false),
            solana_instruction::AccountMeta::new_readonly(to_addr(&program_id), false),
        ],
        data,
    }
}

/// Build the ore-stake claim instruction.
fn build_claim_ix(wallet: &Pubkey, amount: u64) -> solana_instruction::Instruction {
    let ore_mint = Pubkey::new_from_array(MINT_ADDRESS.to_bytes());
    let stake = stake_pda(*wallet).0;
    let recipient_ata = get_associated_token_address(wallet, &ore_mint);
    let treasury = treasury_pda().0;
    let treasury_tokens = ore_stake_api::state::treasury_tokens_address();
    let vesting = vesting_pda().0;
    let program_id = ORE_STAKE_PROGRAM;

    let mut data = Vec::with_capacity(9);
    data.push(OreStakeInstruction::Claim as u8);
    data.extend_from_slice(&amount.to_le_bytes());

    solana_instruction::Instruction {
        program_id: to_addr(&program_id),
        accounts: vec![
            solana_instruction::AccountMeta::new(to_addr(wallet), false),
            solana_instruction::AccountMeta::new_readonly(to_addr(&ore_mint), false),
            solana_instruction::AccountMeta::new(to_addr(&recipient_ata), false),
            solana_instruction::AccountMeta::new(to_addr(&stake), false),
            solana_instruction::AccountMeta::new(to_addr(&treasury), false),
            solana_instruction::AccountMeta::new(to_addr(&treasury_tokens), false),
            solana_instruction::AccountMeta::new(to_addr(&vesting), false),
            solana_instruction::AccountMeta::new_readonly(to_addr(&solana_sdk::system_program::id()), false),
            solana_instruction::AccountMeta::new_readonly(to_addr(&spl_token::id()), false),
            solana_instruction::AccountMeta::new_readonly(to_addr(&spl_associated_token_account::id()), false),
            solana_instruction::AccountMeta::new_readonly(to_addr(&program_id), false),
        ],
        data,
    }
}

pub fn run_claim() -> anyhow::Result<()> {
    let cfg = OreConfig::load();
    let kp_path = cfg.keypair_path();
    if !kp_path.exists() {
        anyhow::bail!("No keypair found at {}. Run `ore init` first.", kp_path.display());
    }

    let (pk, sk) = load_keypair(&kp_path)?;
    let identity = falcon_identity(&pk);
    let (vector_addr, _bump) = vector_pda(&pk);
    let wallet = Pubkey::new_from_array(vector_addr.to_bytes());

    println!("Claiming all yield...");
    let sub_ix = build_claim_ix(&wallet, u64::MAX);
    sign_and_send(&cfg, &identity, &sk, sub_ix)?;

    Ok(())
}

pub fn run_deposit(amount_str: &str) -> anyhow::Result<()> {
    let cfg = OreConfig::load();
    let kp_path = cfg.keypair_path();
    if !kp_path.exists() {
        anyhow::bail!("No keypair found at {}. Run `ore init` first.", kp_path.display());
    }

    let amount = parse_ore_amount(amount_str)?;
    if amount == 0 {
        anyhow::bail!("amount must be greater than 0");
    }

    let (pk, sk) = load_keypair(&kp_path)?;
    let identity = falcon_identity(&pk);
    let (vector_addr, _bump) = vector_pda(&pk);
    let wallet = Pubkey::new_from_array(vector_addr.to_bytes());

    let fee_payer = read_keypair_file(cfg.fee_payer_path())
        .map_err(|e| anyhow::anyhow!("failed to read fee payer keypair: {e}"))?;

    println!("Depositing {amount_str} ORE to stake...");
    let sub_ix = build_deposit_ix(&wallet, &fee_payer.pubkey(), amount, 0, 0);
    sign_and_send(&cfg, &identity, &sk, sub_ix)?;

    Ok(())
}

pub fn run_balance() -> anyhow::Result<()> {
    use ore_stake_api::prelude::*;
    use steel::AccountDeserialize;

    let cfg = OreConfig::load();
    let kp_path = cfg.keypair_path();
    if !kp_path.exists() {
        anyhow::bail!("No keypair found at {}. Run `ore init` first.", kp_path.display());
    }

    let (pk, _sk) = load_keypair(&kp_path)?;
    let (vector_addr, _bump) = vector_pda(&pk);
    let wallet = Pubkey::new_from_array(vector_addr.to_bytes());
    let stake_addr = ore_stake_api::state::stake_pda(wallet).0;

    let rpc = RpcClient::new(cfg.rpc_url());

    // Fetch stake account
    let stake_account = match rpc.get_account(&stake_addr) {
        Ok(a) => a,
        Err(_) => {
            println!("No stake account found. Use `ore stake deposit` to get started.");
            return Ok(());
        }
    };
    let mut stake = *Stake::try_from_bytes(&stake_account.data)?;

    // Fetch treasury, vesting, and clock for real-time reward calculation
    let treasury_addr = ore_stake_api::state::treasury_pda().0;
    let vesting_addr = ore_stake_api::state::vesting_pda().0;
    let treasury_account = rpc.get_account(&treasury_addr)?;
    let vesting_account = rpc.get_account(&vesting_addr)?;
    let clock_data = rpc.get_account_data(&solana_sdk::sysvar::clock::ID)?;

    let mut treasury = *Treasury::try_from_bytes(&treasury_account.data)?;
    let vesting = Vesting::try_from_bytes(&vesting_account.data)?;
    let clock: steel::Clock = bincode::deserialize(&clock_data)?;

    // Simulate update_rewards to get real-time yield
    let mut vesting = *vesting;
    stake.update_rewards(&clock, &mut treasury, &mut vesting);

    println!("Stake: {}", format_ore(stake.balance));
    println!("Yield: {}", format_ore(stake.rewards));

    Ok(())
}

pub fn run_withdraw(amount_str: &str) -> anyhow::Result<()> {
    let cfg = OreConfig::load();
    let kp_path = cfg.keypair_path();
    if !kp_path.exists() {
        anyhow::bail!("No keypair found at {}. Run `ore init` first.", kp_path.display());
    }

    let amount = parse_ore_amount(amount_str)?;
    if amount == 0 {
        anyhow::bail!("amount must be greater than 0");
    }

    let (pk, sk) = load_keypair(&kp_path)?;
    let identity = falcon_identity(&pk);
    let (vector_addr, _bump) = vector_pda(&pk);
    let wallet = Pubkey::new_from_array(vector_addr.to_bytes());

    println!("Withdrawing {amount_str} ORE from stake...");
    let sub_ix = build_withdraw_ix(&wallet, amount);
    sign_and_send(&cfg, &identity, &sk, sub_ix)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ore_stake_api::sdk;
    use solana_sdk::hash::Hash;
    use solana_sdk::message::{AddressLookupTableAccount, VersionedMessage};
    use solana_sdk::packet::PACKET_DATA_SIZE;
    use solana_sdk::signature::Signature;
    use solana_sdk::transaction::VersionedTransaction;

    const CURRENT_PROGRAM: &str = "stakecNP3FpiExZPCgZfqRgumVzi6dNqnfrjwXyTgeH";
    const LEGACY_PROGRAM: &str = "STkEAu2cEyQp5ktgUauRVq8es6mEP2w6ixw4NEd5tDJ";
    const IDENTITY: [u8; 32] = [7; 32];
    // Distinct, multi-byte values catch swapped fields and wrong byte order.
    const AMOUNT: u64 = 0x0102_0304_0506_0708;
    const COMPOUND_FEE: u64 = 0x1112_1314_1516_1718;
    const COMPOUND_DEPOSIT: u64 = 0x2122_2324_2526_2728;

    fn key(s: &str) -> Pubkey {
        s.parse().unwrap()
    }

    fn wallet() -> Pubkey {
        Pubkey::new_from_array(crate::vector::find_vector_pda(&FALCON512, &IDENTITY).0.to_bytes())
    }

    fn fee_payer() -> Pubkey {
        Pubkey::new_from_array([9; 32])
    }

    fn derive(seeds: &[&[u8]], program: &str) -> Pubkey {
        Pubkey::find_program_address(seeds, &key(program)).0
    }

    /// Each builder's output paired with the SDK instruction it mirrors.
    fn cases() -> Vec<(
        &'static str,
        solana_instruction::Instruction,
        solana_sdk::instruction::Instruction,
    )> {
        let (w, p) = (wallet(), fee_payer());
        vec![
            (
                "deposit",
                build_deposit_ix(&w, &p, AMOUNT, COMPOUND_FEE, COMPOUND_DEPOSIT),
                sdk::deposit(w, p, AMOUNT, COMPOUND_FEE, COMPOUND_DEPOSIT),
            ),
            ("withdraw", build_withdraw_ix(&w, AMOUNT), sdk::withdraw(w, AMOUNT)),
            ("claim", build_claim_ix(&w, u64::MAX), sdk::claim(w, u64::MAX)),
        ]
    }

    #[test]
    fn program_id_and_pdas_are_current() {
        assert_eq!(ORE_STAKE_PROGRAM, key(CURRENT_PROGRAM));
        let w = wallet();
        // `ore wallet` and `ore stake balance` read through these crate helpers.
        assert_eq!(stake_pda(w).0, derive(&[b"stake", w.as_ref()], CURRENT_PROGRAM));
        assert_eq!(treasury_pda().0, derive(&[b"treasury"], CURRENT_PROGRAM));
        assert_eq!(vesting_pda().0, derive(&[b"vesting"], CURRENT_PROGRAM));
        for (name, ix, _) in cases() {
            assert_eq!(to_sdk_instruction(ix).program_id, key(CURRENT_PROGRAM), "{name}");
        }
    }

    #[test]
    fn builders_match_sdk_except_passthrough_signer() {
        for (name, built, mut expected) in cases() {
            // The Vector program signs for the wallet PDA through CPI, so the
            // wallet must not be a transaction-level signer.
            assert_eq!(expected.accounts[0].pubkey, wallet(), "{name}");
            assert!(expected.accounts[0].is_signer, "{name}");
            expected.accounts[0].is_signer = false;
            assert_eq!(to_sdk_instruction(built), expected, "{name}");
        }
    }

    fn table(addresses: Vec<Pubkey>) -> AddressLookupTableAccount {
        AddressLookupTableAccount { key: Pubkey::new_from_array([5; 32]), addresses }
    }

    /// The table that `ore init` created before the stake program moved.
    fn legacy_table() -> AddressLookupTableAccount {
        let w = wallet();
        let stake = derive(&[b"stake", w.as_ref()], LEGACY_PROGRAM);
        table(vec![
            w,
            key("Sysvar1nstructions1111111111111111111111111"),
            MINT_ADDRESS,
            get_associated_token_address(&w, &MINT_ADDRESS),
            key(LEGACY_PROGRAM),
            stake,
            get_associated_token_address(&stake, &MINT_ADDRESS),
            derive(&[b"treasury"], LEGACY_PROGRAM),
            derive(&[b"vesting"], LEGACY_PROGRAM),
            key("11111111111111111111111111111111"),
            spl_token::id(),
            spl_associated_token_account::id(),
        ])
    }

    /// Wire size of the signed transaction that `sign_and_send` submits.
    fn tx_size(sub_ix: solana_instruction::Instruction, alt: AddressLookupTableAccount) -> usize {
        let signature = [0u8; FALCON512_SIGNATURE_LEN];
        let advance = create_advance_instruction(&FALCON512, &IDENTITY, &signature);
        let passthrough = create_passthrough_instruction(&FALCON512, &IDENTITY, &[sub_ix]);
        let message = compile_message(
            &fee_payer(),
            to_sdk_instruction(advance),
            to_sdk_instruction(passthrough),
            alt,
            Hash::default(),
        )
        .unwrap();
        let VersionedMessage::V0(v0) = &message else {
            panic!("expected a v0 message");
        };
        assert_eq!(v0.header.num_required_signatures, 1);
        assert_eq!(v0.address_table_lookups.len(), 1);
        let tx = VersionedTransaction { signatures: vec![Signature::default()], message };
        bincode::serialized_size(&tx).unwrap() as usize
    }

    #[test]
    fn transactions_fit_with_legacy_lookup_table() {
        for (name, ix, _) in cases() {
            let size = tx_size(ix, legacy_table());
            assert!(size <= PACKET_DATA_SIZE, "{name}: {size} > {PACKET_DATA_SIZE} bytes");
        }
    }

    #[test]
    fn transactions_fit_with_current_lookup_table() {
        for (name, ix, _) in cases() {
            let addresses = crate::init::lookup_table_addresses(&wallet());
            let current = tx_size(ix.clone(), table(addresses));
            let legacy = tx_size(ix, legacy_table());
            assert!(current <= PACKET_DATA_SIZE, "{name}: {current} > {PACKET_DATA_SIZE} bytes");
            assert!(current < legacy, "{name}: new table does not compress stake accounts");
        }
    }
}
