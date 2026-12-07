// src/block.rs
use serde::{Serialize, Deserialize};
use crate::transaction::{Transaction, TransactionOutput};
use wots::WotsSignature;
use num_bigint::BigUint;
use sha2::Digest;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Block {
    pub header: BlockHeader,
    pub transactions: Vec<Transaction>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockHeader {
    pub index: u64,
    pub timestamp: i64,
    pub previous_hash: String,
    pub hash: String,
    pub nonce: u64,
    pub target_hex: String,
    pub l2_root: String,           // La racine de l'Arbre du Séquenceur L2
	pub tx_root: String,           // La racine de Merkle des transactions L1 !
    pub miner_address: String,     // 3c-4a : l'adresse du mineur, scellée par la PoW (la coinbase DOIT la payer)
}

/// 3c-4b-0 : écriture canonique d'une cible (64 hex). Une seule définition : en-tête, validation, parts de minage.
pub fn target_hex(target: &BigUint) -> String {
    format!("{:0>64}", target.to_str_radix(16))
}

impl BlockHeader {
    /// Données hachées par RandomX : TOUT ce que la preuve de travail scelle, lisible dans l'en-tête SEUL (3c-4a).
    /// Une seule définition pour le mineur, le gossip, la synchro et la validation.
    /// 3c-4b-0 : la cible (target_hex) est scellée, et chaque champ est préfixé par sa longueur :
    /// deux en-têtes différents ne peuvent JAMAIS donner les mêmes données hachées.
    pub fn pow_data(&self) -> String {
        let fields = [self.miner_address.clone(), self.index.to_string(), self.timestamp.to_string(), self.previous_hash.clone(),
                      self.nonce.to_string(), self.target_hex.clone(), self.l2_root.clone(), self.tx_root.clone()];
        let mut data = String::from("wattcoin/header/v1");
        for f in &fields { data.push_str(&format!("|{}:{}", f.len(), f)); }
        data
    }

    /// Une part de minage est un en-tête candidat raté de peu : son hash se vérifie sur la MÊME définition.
    /// `roots` = "l2_root|tx_root|nonce" (le public_key de la MiningShare)
    pub fn share_pow_data(miner_address: &str, index: u64, timestamp: i64, previous_hash: &str, nonce: u64, target_hex: &str, roots: &str) -> String {
        let mut parts = roots.split('|');
        BlockHeader {
            index, timestamp, previous_hash: previous_hash.to_string(), hash: String::new(), nonce, target_hex: target_hex.to_string(),
            l2_root: parts.next().unwrap_or("").to_string(), tx_root: parts.next().unwrap_or("").to_string(), miner_address: miner_address.to_string(),
        }.pow_data()
    }
}

// Le MicroBloc L2 (1 seconde par bloc)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MicroBlock {
    pub l1_parent_hash: String,    // Le hash du bloc L1 qui a couronné ce séquenceur
    pub micro_index: u64,          // L'index global parfait (1, 2, 3, 4...)
    pub key_index: u32,            // L'index de la clé Séquenceur (0 à 127)
    pub timestamp: i64,
    pub transactions: Vec<Transaction>, // Les transactions instantanées
    pub sequencer_pubkey: String,       // La clé WOTS publique spécifique à ce microbloc
	pub sequencer_reward_address: String, // Pour payer le bon séquenceur !
    pub sequencer_sig: WotsSignature,   // La signature Wots+ de ce microbloc
    pub merkle_proof: Vec<String>,      // La preuve que cette clé fait partie du l2_root
}

impl Block {
    /// 3c-4a : la coinbase (1ʳᵉ TX) paie EXACTEMENT l'adresse du mineur scellée dans l'en-tête
    pub fn coinbase_matches_header(&self) -> bool {
        self.transactions.first().map_or(false, |tx| tx.tx_type == crate::transaction::TransactionType::Coinbase
            && tx.outputs.first().map_or(false, |o| o.stealth_address == format!("COINBASE_{}", self.header.miner_address)))
    }
    // Nouvelle fonction d'assistance pour calculer l'arbre de Merkle SHA-512
    pub fn calculate_tx_root(&self) -> String {
        if self.transactions.is_empty() {
            return hex::encode([0u8; 64]);
        }
        
        // On récupère le hash de chaque transaction
        let mut current_level: Vec<String> = self.transactions.iter()
            .map(|tx| hex::encode(tx.hash_data()))
            .collect();

        // On compresse l'arbre étage par étage
        while current_level.len() > 1 {
            let mut next_level = Vec::new();
            for chunk in current_level.chunks(2) {
                if chunk.len() == 2 {
                    let mut hasher = sha2::Sha512::new();
                    hasher.update(chunk[0].as_bytes());
                    hasher.update(chunk[1].as_bytes());
                    next_level.push(hex::encode(hasher.finalize()));
                } else {
                    // Si impair, le nœud remonte tel quel (règle standard Bitcoin)
                    next_level.push(chunk[0].clone());
                }
            }
            current_level = next_level;
        }
        current_level[0].clone()
    }

    pub fn genesis() -> Self {
        let max_target = BigUint::from_bytes_be(&[0xFF; 32]);
        let initial_target = max_target >> 12_u32;           
        let target_hex = format!("{:0>64}", initial_target.to_str_radix(16));

        let mut transactions = Vec::new();

        // La vraie transaction Coinbase du Genesis (Index 0)
        let coinbase_tx = Transaction {
            tx_type: crate::transaction::TransactionType::Coinbase,
            inputs: vec![],
            outputs: vec![
                TransactionOutput {
                    stealth_address: "GENESIS".to_string(),
                    kyber_capsule: "GENESIS_KEY".to_string(),
                    aes_vault: "Wattcoin Nertwork: L'énergie libre et post-quantique. 07/Septembre/2026 - Wattcoin casse les règles.".to_string(),
                    amount: 0,
                }
            ],
            fee: 0,
            public_key: "GENESIS".to_string(),
			wots_signature: None, owners: vec![],
        };
        transactions.push(coinbase_tx);

        let header = BlockHeader {
            index: 0,
            timestamp: 1791472320, 
            previous_hash: String::from("0000000000000000000000000000000000000000000000000000000000000000"),
            hash: String::from("GENESIS_HASH_WATTCOIN_000000000000000000000000000000000000000000"),
            nonce: 0,
            target_hex,
            l2_root: String::from("NO_L2_FOR_GENESIS"), 
            tx_root: String::new(), // On va le calculer juste en dessous
            miner_address: String::from("GENESIS"),
        };

        let mut genesis_block = Block { header, transactions };
        // Calcul automatique du tx_root incluant les 65 transactions
        genesis_block.header.tx_root = genesis_block.calculate_tx_root();
        genesis_block
    }
}