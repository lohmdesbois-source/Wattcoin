use crate::block::{Block, BlockHeader};
use crate::transaction::{Transaction, TransactionType, TransactionOutput};
use num_bigint::BigUint;
use std::collections::HashSet;
use randomx_rs::{RandomXFlag, RandomXCache, RandomXVM};
use crate::WattError;
use sha2::Digest;
// SLED : Import de la base de données
use sled::Db;

const FLAME: u64 = 1_000_000_000;
const MAX_BLOCK_SIZE_BYTES: usize = 32 * 1024 * 1024; // 32 Mo maximum par bloc !
const MAX_BLOCK_L2_SIZE_BYTES: usize = 2 * 1024 * 1024; // 2 Mo maximum par microbloc !
const MATURITY_BLOCKS: u64 = 1; // 12 Prod
pub const UNPEG_DELAY_BLOCKS: u64 = 10; // 720 Prod (1 jour) : fenêtre de contestation des retraits L2 → L1
pub const MAX_TRACE_STEPS: u64 = 1 << 20; // étapes max dans un ancrage (borne la longueur des chemins de contestation)
const EXPECTED_BLOCK_TIME: u64 = 120;    // 2 mins (120 s)
const INITIAL_REWARD: u64 = 15 * FLAME; // 15 Watts
const TAIL_EMISSION: u64 = 600_000_000; // 0.6 Watts
const EMISSION_DECAY_SHIFT: u32 = 18;   // Ajusté pour ~21 ans
const INITIAL_DIFFICULTY_SHIFT: u32 = 12;
pub const LOTTERY_TIME_BLOCK: u64 = 10; // 720 blocks pour un jour
pub const EPOCH_BLOCKS: u64 = 255;  // toutes les 8H30 (8,5 Heures = 255 blocks)
const MONTANT_STAKE: u64 = 100; // 10 000 Pour la prod (840 $)
const FENETRE_DIFFICULTY: usize = 720; // 720 Pour la prod (un jour)

pub struct Blockchain {
    pub db: Db,
    pub current_height: u64, 
    pub target: BigUint, 
    pub spent_key_images: HashSet<String>, 
}

pub struct HtlcState {
    pub swap: Option<crate::transaction::SwapContract>,
    pub lock_timeout: Option<u64>,
    pub locked_amount: u64,
    pub settled: bool, // déjà claimé OU remboursé
    pub refunded: bool, // remboursé au vendeurvv
}

impl Blockchain {
    pub fn new(db_path: &str) -> Result<Self, WattError> {
        let db = sled::open(db_path).map_err(|e| WattError::Io(std::io::Error::new(std::io::ErrorKind::Other, e.to_string())))?;
        
        let max_target = BigUint::from_bytes_be(&[0xFF; 32]);
        let initial_target = &max_target >> INITIAL_DIFFICULTY_SHIFT;

        let mut blockchain = Blockchain {
            db,
            current_height: 0,
            target: initial_target,
            spent_key_images: HashSet::new(),
        };

        if blockchain.get_block_by_height(0).is_none() {
            println!("🌱 Initialisation du Genesis Block dans Sled.");
            let genesis = Block::genesis();
            blockchain.push_block(&genesis)?;
        } else {
            blockchain.current_height = blockchain.get_last_height();
            println!("💾 HISTORIQUE CHARGÉ DEPUIS SLED : {} blocs retrouvés.", blockchain.current_height + 1);
            blockchain.rebuild_spent_cache();
            blockchain.recalculate_target_from_scratch();
        }

        Ok(blockchain)
    }
	
	// ==========================================
    // PREUVES BTC : Sauvegarde persistante Sled
    // ==========================================
    pub fn lock_btc_htlc(&self, hash: &str) -> Result<(), WattError> {
        let tree = self.db.open_tree("btc_locks").map_err(|e| WattError::Io(std::io::Error::new(std::io::ErrorKind::Other, e.to_string())))?;
        tree.insert(hash.as_bytes(), &[]).map_err(|e| WattError::Io(std::io::Error::new(std::io::ErrorKind::Other, e.to_string())))?;
        self.db.flush().map_err(|e| WattError::Io(std::io::Error::new(std::io::ErrorKind::Other, e.to_string())))?;
        Ok(())
    }

    pub fn is_btc_htlc_locked(&self, hash: &str) -> bool {
        if let Ok(tree) = self.db.open_tree("btc_locks") {
            return tree.contains_key(hash.as_bytes()).unwrap_or(false);
        }
        false
    }
	
	pub fn get_htlc_state(&self, hash: &str) -> HtlcState {
		let mut st = HtlcState { swap: None, lock_timeout: None, locked_amount: 0, settled: false, refunded: false };
		for i in 0..=self.current_height {
			let Some(b) = self.get_block_by_height(i) else { continue };
			for tx in &b.transactions {
				match &tx.tx_type {
					TransactionType::DexSettlement { swaps, .. } => {
						for s in swaps { if s.htlc_hash == hash { st.swap = Some(s.clone()); } }
					}
					TransactionType::HTLCLock { hash: h, timeout_block } if h == hash => {
						// Le lock réel est l'output 0 en htlc_watt_ 
						if let Some(o) = tx.outputs.first() {
							if o.stealth_address.starts_with("htlc_watt_") && o.amount > st.locked_amount {
								st.locked_amount = o.amount;
								st.lock_timeout = Some(*timeout_block);
							}
						}
					}
					TransactionType::HTLCClaim { secret } => {
						let sb = hex::decode(secret).unwrap_or_default();
						if hex::encode(sha2::Sha256::digest(&sb)) == hash { st.settled = true; }
					}
					TransactionType::HTLCRefund { hash: h } if h == hash => { st.settled = true; st.refunded = true; }
					_ => {}
				}
			}
		}
		st
	}
	
	// Règles HTLC uniques : utilisées par validate, prepare et l'API
	pub fn check_htlc_tx(&self, tx: &Transaction, height: u64, settled_in_block: &mut HashSet<String>) -> Result<(), String> {
		let (hash, is_claim) = match &tx.tx_type {
			TransactionType::HTLCClaim { secret } => (hex::encode(sha2::Sha256::digest(&hex::decode(secret).unwrap_or_default())), true),
			TransactionType::HTLCRefund { hash } => (hash.clone(), false),
			_ => return Ok(()),
		};
		let st = self.get_htlc_state(&hash);
		let swap = st.swap.ok_or("❌ HTLC : swap inexistant.")?;
		let timeout = st.lock_timeout.ok_or("❌ HTLC : aucun HTLCLock valide.")?;
		if st.locked_amount < swap.watt_amount_flames { return Err("❌ HTLC : lock sous-financé.".into()); }
		if st.settled || settled_in_block.contains(&hash) { return Err("❌ HTLC : déjà réglé (rejeu).".into()); }
		if tx.outputs.len() != 1 { return Err("❌ HTLC : exactement 1 output requis.".into()); }

		let o = &tx.outputs[0];
		if o.aes_vault.parse::<u64>().ok() != Some(o.amount) || o.amount != swap.watt_amount_flames {
			return Err("❌ HTLC : montant incorrect.".into());
		}
		if is_claim {
			if height >= timeout { return Err(format!("❌ HTLC : claim après expiration ({} >= {}).", height, timeout)); }
			if o.stealth_address != swap.buyer_watt_address { return Err("❌ HTLC : claim vers le mauvais destinataire.".into()); }
		} else {
			if height < timeout { return Err(format!("⏳ HTLC : refund prématuré ({} < {}).", height, timeout)); }
			if o.stealth_address != swap.seller_watt_address { return Err("❌ HTLC : refund vers le mauvais destinataire.".into()); }
		}
		settled_in_block.insert(hash); // seulement si tout est OK
		Ok(())
	}
	
	// Séquenceurs actifs d'un L2 : une caution (son UTXO L2_STAKE_) = une racine R.
	// Un unstake ne retire QUE la caution qu'il dépense : les autres séquenceurs restent actifs.
	pub fn active_sequencers(&self, l2_name: &str) -> Vec<String> {
		let mut stakes: std::collections::HashMap<String, String> = std::collections::HashMap::new(); // UTXO de caution -> R
		for i in 0..=self.current_height {
			let Some(b) = self.get_block_by_height(i) else { continue };
			for past_tx in &b.transactions {
				match &past_tx.tx_type {
					TransactionType::L2Stake { l2_name: name, sequencer_pubkey } if name == l2_name => {
						if let Some(o) = past_tx.outputs.iter().find(|o| o.stealth_address.starts_with("L2_STAKE_")) {
							stakes.insert(o.kyber_capsule.clone(), sequencer_pubkey.clone());
						}
					}
					TransactionType::L2Unstake { l2_name: name } if name == l2_name => {
						for input in &past_tx.inputs { stakes.remove(&input.utxo_id); }
					}
					_ => {}
				}
			}
		}
		let mut roots: Vec<String> = stakes.into_values().collect();
		roots.sort();
		roots.dedup();
		roots
	}

	// VRF : score imprévisible par séquenceur actif, le plus petit gagne (même règle pour le consensus et l'API)
	pub fn elected_sequencer(&self, l2_name: &str) -> Option<String> {
		let last_block_hash = self.get_last_block().header.hash;
		self.active_sequencers(l2_name).into_iter().min_by_key(|candidate| {
			let mut vrf_hasher = sha2::Sha256::new();
			vrf_hasher.update(last_block_hash.as_bytes());
			vrf_hasher.update(l2_name.as_bytes());
			vrf_hasher.update(candidate.as_bytes());
			let vrf_hash: [u8; 32] = vrf_hasher.finalize().into();
			vrf_hash
		})
	}

	// Dernier ancrage gravé d'un L2 : (l2_height, state_root, l1_height, l2_total).
	// Aucun ancrage : (0, L2_GENESIS_ROOT, 0, 0)
	pub fn last_anchor(&self, l2_name: &str) -> (u64, String, u64, u64) {
		for i in (0..=self.current_height).rev() {
			let Some(b) = self.get_block_by_height(i) else { continue };
			for tx in b.transactions.iter().rev() {
				if let TransactionType::L2Anchor { l2_name: name, l2_height, state_root, l1_height, l2_total, .. } = &tx.tx_type {
					if name == l2_name { return (*l2_height, state_root.clone(), *l1_height, *l2_total); }
				}
			}
		}
		(0, crate::transaction::L2_GENESIS_ROOT.to_string(), 0, 0)
	}

	// Racine de l'ARGENT du dernier ancrage d'un L2 (arbre vide avant le premier ancrage)
	pub fn last_utxo_root(&self, l2_name: &str) -> crate::l2tree::TreeRoot {
		for i in (0..=self.current_height).rev() {
			let Some(b) = self.get_block_by_height(i) else { continue };
			for tx in b.transactions.iter().rev() {
				if let TransactionType::L2Anchor { l2_name: name, utxo_root, .. } = &tx.tx_type {
					if name == l2_name { return utxo_root.clone(); }
				}
			}
		}
		crate::l2tree::L2Tree::new().root()
	}

	// Réserve du pont d'un L2 = dépôts L2BridgeLock jusqu'au bloc L1 `up_to` inclus − TOUS les retraits déjà payés
	pub fn bridge_reserve(&self, l2_name: &str, up_to: u64) -> u64 {
		let official_bridge_address = format!("BRIDGE_L2_{}", l2_name);
		let (mut deposits, mut withdrawn) = (0u64, 0u64);
		for i in 0..=self.current_height {
			let Some(b) = self.get_block_by_height(i) else { continue };
			for tx in &b.transactions {
				match &tx.tx_type {
					TransactionType::L2BridgeLock { l2_target_name, .. } if l2_target_name == l2_name && i <= up_to => {
						if let Some(o) = tx.outputs.first() {
							if o.stealth_address == official_bridge_address { deposits = deposits.saturating_add(o.amount); }
						}
					}
					TransactionType::L2Anchor { l2_name: name, unpeg, .. } if name == l2_name => {
						for o in tx.outputs.iter().take(*unpeg as usize) { withdrawn = withdrawn.saturating_add(o.amount); }
					}
					_ => {}
				}
			}
		}
		deposits.saturating_sub(withdrawn)
	}

	// Les dépôts L1 → L2 d'un L2 jusqu'au bloc `up_to` inclus, dans l'ordre de la chaîne (bloc, puis position) :
	// le k-ième est LA sortie que le séquenceur doit créer par l'étape Deposit{k}. Même filtre que bridge_reserve.
	pub fn l2_deposits(&self, l2_name: &str, up_to: u64) -> Vec<TransactionOutput> {
		let official_bridge_address = format!("BRIDGE_L2_{}", l2_name);
		let mut deposits = Vec::new();
		for i in 0..=self.current_height.min(up_to) {
			let Some(b) = self.get_block_by_height(i) else { continue };
			for tx in &b.transactions {
				let TransactionType::L2BridgeLock { l2_target_name, l2_receiver_pubkey } = &tx.tx_type else { continue };
				let Some(o) = tx.outputs.first() else { continue };
				if l2_target_name == l2_name && o.stealth_address == official_bridge_address {
					let k = deposits.len() as u64;
					deposits.push(TransactionOutput {
						stealth_address: l2_receiver_pubkey.clone(),
						kyber_capsule: crate::l2trace::deposit_id(l2_name, k),
						aes_vault: String::new(),
						amount: o.amount,
					});
				}
			}
		}
		deposits
	}

	// Ce que la chaîne sait de l'ancrage #l2_height d'un L2, pour le juge des contestations,
	// avec la hauteur du bloc L1 qui le contient. None : cet ancrage n'existe pas.
	pub fn anchor_view(&self, l2_name: &str, l2_height: u64) -> Option<(u64, crate::l2fraud::AnchorView)> {
		let mut prev: Option<(crate::l2tree::TreeRoot, u64)> = None; // (utxo_root, l1_height) de l'ancrage précédent
		for i in 0..=self.current_height {
			let Some(b) = self.get_block_by_height(i) else { continue };
			for tx in &b.transactions {
				let TransactionType::L2Anchor { l2_name: name, l2_height: h, l1_height, utxo_root, trace_root, unpeg, .. } = &tx.tx_type else { continue };
				if name != l2_name { continue; }
				if *h < l2_height { prev = Some((utxo_root.clone(), *l1_height)); continue; }
				if *h > l2_height { return None; }
				let (prev_utxo_root, prev_deposits) = match &prev {
					Some((r, l1)) => (r.clone(), self.l2_deposits(l2_name, *l1).len() as u64),
					None => (crate::l2tree::L2Tree::new().root(), 0),
				};
				return Some((i, crate::l2fraud::AnchorView {
					utxo_root: utxo_root.clone(),
					trace_root: trace_root.clone(),
					prev_utxo_root,
					prev_deposits,
					deposit_count: self.l2_deposits(l2_name, *l1_height).len() as u64,
					withdrawals: tx.outputs.iter().take(*unpeg as usize).cloned().collect(),
				}));
			}
		}
		None
	}

	// Règle ANCRAGE L2 unique : utilisée par validate, prepare, la mempool et la purge.
	// 1 ancrage par L2 et par bloc, chaîné au précédent, retraits ≤ réserve, total 1:1 avec la réserve restante,
	// signé par UNE feuille hypertree du séquenceur élu (brûlée via Transaction::one_time_keys).
	pub fn check_anchor_tx(&self, tx: &Transaction, anchored_in_block: &mut HashSet<String>) -> Result<(), String> {
		let TransactionType::L2Anchor { l2_name, l2_height, prev_root, state_root, l1_height, l2_total, utxo_root, trace_root, sequencer_signature, unpeg } = &tx.tx_type else {
			return Ok(());
		};

		// 1. Un seul ancrage par L2 et par bloc
		if anchored_in_block.contains(l2_name) {
			return Err(format!("❌ ANCRAGE : un seul ancrage de '{}' par bloc.", l2_name));
		}

		// 2. Ancrages chaînés : il prolonge EXACTEMENT le dernier ancrage gravé (ni fourche, ni rejeu)
		let (last_height, last_root, last_l1, _) = self.last_anchor(l2_name);
		if *l2_height != last_height + 1 || prev_root != &last_root {
			return Err(format!("❌ ANCRAGE : '{}' doit prolonger l'ancrage #{} (reçu #{} sur une autre racine).", l2_name, last_height, l2_height));
		}

		// 3. Les dépôts couverts ne reculent jamais et existent déjà sur le L1
		if *l1_height < last_l1 || *l1_height > self.current_height {
			return Err(format!("❌ ANCRAGE : hauteur L1 couverte invalide ({}, attendu {}..={}).", l1_height, last_l1, self.current_height));
		}

		// 4. Retraits L2 → L1 : vers une adresse propriétaire <kyber>.<R>, montant > 0, identifiant fixé par le consensus
		let withdrawals = &tx.outputs[..(*unpeg as usize).min(tx.outputs.len())];
		let mut withdrawn = 0u64;
		for (i, o) in withdrawals.iter().enumerate() {
			let owner_ok = o.stealth_address.rsplit_once('.').map_or(false, |(_, r)| crate::transaction::decode32(r).is_some());
			if !owner_ok || o.amount == 0 || o.aes_vault != o.amount.to_string()
				|| o.kyber_capsule != crate::transaction::unpeg_capsule(l2_name, *l2_height, i) {
				return Err(format!("❌ RETRAIT : sortie #{} invalide (adresse <kyber>.<R>, montant > 0, identifiant UNPEG_…).", i));
			}
			withdrawn = withdrawn.checked_add(o.amount).ok_or("❌ RETRAIT : débordement.")?;
		}

		// 5. Compteur 1:1 : jamais plus que la réserve, et le L2 garde EXACTEMENT le reste
		let reserve = self.bridge_reserve(l2_name, *l1_height);
		if withdrawn > reserve {
			return Err(format!("❌ FRAUDE : '{}' veut retirer {} Flames, la réserve du pont n'en a que {}.", l2_name, withdrawn, reserve));
		}
		if *l2_total != reserve - withdrawn {
			return Err(format!("❌ FRAUDE 1:1 : '{}' déclare {} Flames sur le L2, il doit en rester {} (réserve {} − retraits {}).",
				l2_name, l2_total, reserve - withdrawn, reserve, withdrawn));
		}

		// 5 bis. L'argent du L2 est un arbre : sa somme EST le total 1:1, et la trace qui l'a construit est bornée.
		//        Une trace VIDE n'a aucune étape à contester : elle doit laisser l'arbre strictement inchangé, sans retrait.
		if utxo_root.sum != *l2_total {
			return Err(format!("❌ ANCRAGE : l'arbre de '{}' contient {} Flames, l'ancrage en déclare {}.", l2_name, utxo_root.sum, l2_total));
		}
		if trace_root.len > MAX_TRACE_STEPS {
			return Err(format!("❌ ANCRAGE : trace trop longue ({} étapes, {} max).", trace_root.len, MAX_TRACE_STEPS));
		}
		if trace_root.len == 0
			&& (*trace_root != crate::l2trace::trace_root(&[]) || *utxo_root != self.last_utxo_root(l2_name) || *unpeg != 0) {
			return Err("❌ ANCRAGE : une trace vide doit laisser l'arbre de l'argent inchangé, sans retrait.".into());
		}

		// 6. Signé par le séquenceur élu par le VRF (une feuille de son hypertree), retraits compris
		let legit_sequencer = self.elected_sequencer(l2_name)
			.ok_or_else(|| format!("❌ FRAUDE : La L2 '{}' n'a aucun staker actif !", l2_name))?;
		let root = crate::transaction::decode32(&legit_sequencer)
			.ok_or("❌ FRAUDE VRF : le séquenceur élu n'a pas de racine hypertree valide.")?;
		let sig: wots::HyperSignature = serde_json::from_str(sequencer_signature)
			.map_err(|_| format!("❌ Signature hypertree illisible pour la L2 '{}'", l2_name))?;
		let msg = crate::transaction::anchor_message(l2_name, *l2_height, prev_root, state_root, *l1_height, *l2_total, utxo_root, trace_root, withdrawals);
		if !sig.verify(&msg, &root) {
			return Err("❌ FRAUDE VRF : l'ancrage n'est pas signé par le séquenceur élu.".into());
		}

		anchored_in_block.insert(l2_name.clone()); // seulement si tout est OK
		Ok(())
	}

	// Règle UNSTAKE unique : utilisée par validate, prepare et la mempool
	// La caution désigne elle-même la clé qui peut la retirer : sortie "L2_STAKE_<clé WOTS+ de retrait>"
	pub fn check_unstake_tx(&self, tx: &Transaction) -> Result<(), String> {
		let l2_name = match &tx.tx_type {
			TransactionType::L2Unstake { l2_name } => l2_name,
			_ => return Ok(()),
		};
		if tx.inputs.len() != 1 { return Err("❌ UNSTAKE : exactement 1 input (la caution) requis.".into()); }
		// La VRAIE clé qui signe (tx.public_key n'est pas couvert par la signature)
		let signer = match &tx.wots_signature {
			Some(sig) => hex::encode(&sig.public_key),
			None => return Err("❌ UNSTAKE : transaction non signée.".into()),
		};
		let lock_id = &tx.inputs[0].utxo_id;
		let expected_addr = format!("L2_STAKE_{}", signer);
		for i in 0..=self.current_height {
			if let Some(b) = self.get_block_by_height(i) {
				for past_tx in &b.transactions {
					if let TransactionType::L2Stake { l2_name: staked_name, .. } = &past_tx.tx_type {
						if staked_name == l2_name
							&& past_tx.outputs.iter().any(|o| &o.kyber_capsule == lock_id && o.stealth_address == expected_addr) {
							return Ok(());
						}
					}
				}
			}
		}
		Err(format!("❌ UNSTAKE : aucune caution '{}' verrouillée pour la clé {}…", l2_name, signer.get(0..16).unwrap_or(&signer)))
	}
	
	// Règle PROPRIÉTÉ unique : utilisée par validate (L1 + L2), prepare et la mempool
	// Chaque input doit appartenir à la racine de SA preuve (tx.owners[input.owner]).
	// Les signatures des preuves sont déjà vérifiées par is_valid() (hash complet, racines et feuilles distinctes).
	pub fn check_ownership(&self, tx: &Transaction) -> Result<(), String> {
		if tx.inputs.is_empty() || matches!(tx.tx_type, TransactionType::L2Unstake { .. }) { return Ok(()); }
		for input in &tx.inputs {
			let proof = tx.owners.get(input.owner as usize).ok_or("❌ PROPRIÉTÉ : input sans preuve de propriété.")?;
			let utxo = self.find_utxo(&input.utxo_id).ok_or(format!("❌ PROPRIÉTÉ : UTXO introuvable ({})", input.utxo_id))?;
			if !crate::transaction::can_spend(&utxo, &proof.root, &input.owner_otp) {
				return Err(format!("❌ PROPRIÉTÉ : l'input {}… n'appartient pas au signataire.", input.utxo_id.get(0..16).unwrap_or(&input.utxo_id)));
			}
		}
		Ok(())
	}

	// UTXO encore immatures, identifiés par leur UTXO :
	// - récompenses système (coinbase, jackpot) : MATURITY_BLOCKS
	// - retraits L2 → L1 (les `unpeg` premières sorties d'un ancrage) : UNPEG_DELAY_BLOCKS (fenêtre de contestation)
	fn immature_utxos(&self, height: u64) -> HashSet<String> {
		let mut set = HashSet::new();
		let window = MATURITY_BLOCKS.max(UNPEG_DELAY_BLOCKS);
		for i in (0..=self.current_height).rev() {
			if i + window <= height { break; }
			let Some(b) = self.get_block_by_height(i) else { continue };
			for past_tx in &b.transactions {
				match &past_tx.tx_type {
					TransactionType::Coinbase | TransactionType::LotteryPayout { .. } if i + MATURITY_BLOCKS > height => {
						for out in &past_tx.outputs { set.insert(out.kyber_capsule.clone()); }
					}
					TransactionType::L2Anchor { unpeg, .. } if i + UNPEG_DELAY_BLOCKS > height => {
						for out in past_tx.outputs.iter().take(*unpeg as usize) { set.insert(out.kyber_capsule.clone()); }
					}
					_ => {}
				}
			}
		}
		set
	}

    fn get_last_height(&self) -> u64 {
        if let Some(Ok((key, _))) = self.db.iter().rev().next() {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&key);
            return u64::from_be_bytes(bytes);
        }
        0 
    }

    pub fn get_block_by_height(&self, height: u64) -> Option<Block> {
        let key = height.to_be_bytes();
        match self.db.get(&key) {
            Ok(Some(ivec)) => bincode::deserialize(&ivec).ok(), 
            _ => None,
        }
    }

    pub fn get_last_block(&self) -> Block {
        self.get_block_by_height(self.current_height).expect("La blockchain est vide (Même pas de Genesis !)")
    }

    pub fn push_block(&mut self, block: &Block) -> Result<(), WattError> {
        let key = block.header.index.to_be_bytes();
        let value = bincode::serialize(block).map_err(|e| WattError::Io(std::io::Error::new(std::io::ErrorKind::Other, e.to_string())))?;
        
        self.db.insert(&key, value).map_err(|e| WattError::Io(std::io::Error::new(std::io::ErrorKind::Other, e.to_string())))?;
        self.db.flush().map_err(|e| WattError::Io(std::io::Error::new(std::io::ErrorKind::Other, e.to_string())))?;
        
        self.current_height = block.header.index;
        Ok(())
    }
    
    // ==========================================
    // Sauvegarde L2 propulsée par Sled
    // ==========================================
    pub fn push_microblock(&self, micro_block: &crate::block::MicroBlock) -> Result<(), WattError> {
        let l2_tree = self.db.open_tree("l2_blocks").unwrap();
        let key = micro_block.micro_index.to_be_bytes();
        
        // Anti-doublon direct via Sled (Ultra rapide)
        if !l2_tree.contains_key(&key).unwrap_or(false) {
            let value = bincode::serialize(micro_block).unwrap();
            l2_tree.insert(&key, value).unwrap();
            self.db.flush().unwrap();
        }
        Ok(())
    }

	fn rebuild_spent_cache(&mut self) {
        self.spent_key_images.clear();
        
        // Rechargement des dépenses L1
        for result in self.db.iter() {
            if let Ok((_, value)) = result {
                if let Ok(block) = bincode::deserialize::<Block>(&value) {
                    for tx in &block.transactions {
                        for input in &tx.inputs {
                            self.spent_key_images.insert(input.utxo_id.clone()); 
                        }
                        for k in tx.one_time_keys() {
                            self.spent_key_images.insert(k);
                        }
                    }
                }
            }
        }
        
        // Rechargement des MicroBlocs L2 (Anti Double-Dépense absolue)
        if let Ok(l2_tree) = self.db.open_tree("l2_blocks") {
            for result in l2_tree.iter() {
                if let Ok((_, value)) = result {
                    if let Ok(mb) = bincode::deserialize::<crate::block::MicroBlock>(&value) {
                        for tx in &mb.transactions {
                            for input in &tx.inputs {
                                self.spent_key_images.insert(input.utxo_id.clone());
                            }
                            for k in tx.one_time_keys() {
                                self.spent_key_images.insert(k);
                            }
                        }
                    }
                }
            }
        }
        println!("💾 [CACHE] Table des doubles-dépenses (UTXO/WOTS) reconstruite.");
    }
    
    pub fn get_epoch_seed(&self, height: u64) -> String {
		if height <= EPOCH_BLOCKS {
			return self.get_block_by_height(0).unwrap().header.hash.clone(); 
		}
		let epoch = (height - 1) / EPOCH_BLOCKS;
		let target_block = (epoch * EPOCH_BLOCKS).saturating_sub(11);
		
		if target_block <= self.current_height {
			self.get_block_by_height(target_block).unwrap().header.hash.clone()
		} else {
			self.get_block_by_height(0).unwrap().header.hash.clone()
		}
	}
	
    pub fn get_next_base_reward(prev_base_reward: u64) -> u64 {
        let decay = prev_base_reward >> EMISSION_DECAY_SHIFT;
        let expected = prev_base_reward.saturating_sub(decay);
        
        if expected < TAIL_EMISSION {
            TAIL_EMISSION
        } else {
            expected
        }
    }
	
    pub fn get_total_supply(&self) -> u64 {
        let mut supply = 0;
        
        for result in self.db.iter() {
            if let Ok((_, value)) = result {
                if let Ok(block) = bincode::deserialize::<Block>(&value) {
                    let mut block_fees = 0;
                    
                    for tx in &block.transactions {
                        if tx.tx_type != TransactionType::Coinbase {
                            block_fees += tx.fee;
                        }
                    }
                    
                    for tx in &block.transactions {
                        if tx.tx_type == TransactionType::Coinbase {
                            let mut coinbase_total = 0;
                            
                            for out in &tx.outputs {
                                if let Ok(val) = out.aes_vault.parse::<u64>() {
                                    coinbase_total += val;
                                }
                            }
                            supply += coinbase_total.saturating_sub(block_fees);
                        }
                    }
                }
            }
        }
        supply
    }

    // Mise à jour pour lire l'arbre Sled
    pub fn get_jackpot_info(&self, _target_height: u64) -> (u64, Vec<(String, String)>) {
        let mut tickets = Vec::new();
        let mut pot = 0u64;

        let mut valid_l1_hashes = std::collections::HashSet::new();

        'block_loop: for result in self.db.iter().rev() {
            if let Ok((_, value)) = result {
                if let Ok(block) = bincode::deserialize::<Block>(&value) {
                    valid_l1_hashes.insert(block.header.hash.clone()); 
                    
                    for tx in &block.transactions {
                        if let TransactionType::HTLCLottery { player_pubkey, .. } = &tx.tx_type {
                            if !tx.outputs.is_empty() {
                                let ticket_id = tx.outputs[0].kyber_capsule.clone();
                                tickets.push((ticket_id, player_pubkey.clone()));
                            }
                        }
                        
                        if tx.tx_type == TransactionType::Coinbase || matches!(tx.tx_type, TransactionType::HTLCLottery { .. }) {
                            for out in &tx.outputs {
                                if out.stealth_address == "LOTTERY_RESERVE" {
                                    pot += out.aes_vault.parse::<u64>().unwrap_or(0);
                                }
                            }
                        }
                        
                        if let TransactionType::LotteryPayout { .. } = &tx.tx_type {
                            break 'block_loop; 
                        }
                    }
                }
            }
        }

        // L2 Aspiré depuis l'arbre Sled
        if let Ok(l2_tree) = self.db.open_tree("l2_blocks") {
            for result in l2_tree.iter() {
                if let Ok((_, value)) = result {
                    if let Ok(mb) = bincode::deserialize::<crate::block::MicroBlock>(&value) {
                        if valid_l1_hashes.contains(&mb.l1_parent_hash) {
                            for tx in &mb.transactions {
                                if tx.tx_type == TransactionType::MicroCoinbase {
                                    for out in &tx.outputs {
                                        if out.stealth_address == "LOTTERY_RESERVE" {
                                            pot += out.aes_vault.parse::<u64>().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        tickets.sort_by(|a, b| a.0.cmp(&b.0));
        (pot, tickets)
    }

    pub fn get_current_jackpot(&self) -> (u64, Vec<(String, String)>) {
		let current_height = self.current_height + 1; 
		let next_draw = current_height + (LOTTERY_TIME_BLOCK - (current_height % LOTTERY_TIME_BLOCK));
		
		self.get_jackpot_info(next_draw)
	}

    pub fn prepare_block_template(&mut self, mut transactions: Vec<Transaction>, miner_address: &str, l2_keys: Vec<wots::OneTimeKey>) -> (Block, BigUint, Vec<wots::OneTimeKey>) {
        let current_height = self.current_height + 1; 
        println!("\n⏳ Préparation du Bloc {}...", current_height);

        // ====================================================================
        // LE MARCHÉ DES FRAIS (FEE MARKET) - ANTI-SPAM ET MAXIMISATION DES GAINS
        // ====================================================================
        transactions.sort_by(|a, b| {
            let get_score = |tx: &Transaction| -> f64 {
                let is_feeless = matches!(tx.tx_type, 
                    TransactionType::Coinbase | TransactionType::MicroCoinbase |
                    TransactionType::MiningShare { .. } | TransactionType::DexSettlement { .. } |
                    TransactionType::LotteryPayout { .. } | TransactionType::HTLCClaim { .. } | TransactionType::HTLCRefund { .. }
                );
                
                if is_feeless {
                    return std::f64::MAX; // Les transactions du consensus passent en priorité absolue
                }
                
                let weight = bincode::serialized_size(tx).unwrap_or(1) as f64;
                (tx.fee as f64) / weight // Rentabilité : Flames par Octet
            };

            let score_a = get_score(a);
            let score_b = get_score(b);
            
            // Tri décroissant : Le score le plus élevé (b) passe avant le plus faible (a)
            score_b.partial_cmp(&score_a).unwrap_or(std::cmp::Ordering::Equal)
        });
        // ====================================================================

        let mut valid_transactions = Vec::new();
        let mut l1_total_fees = 0;
        let mut temp_spent_images = self.spent_key_images.clone(); 
        
        // On garde 1 Mo de marge pour la Coinbase et les en-têtes
        let mut current_block_size = 1024 * 1024; 
		
        let immature_utxos = self.immature_utxos(current_height);
		
		let mut block_htlc_settled = HashSet::new();
		let mut block_anchored = HashSet::new();

        for tx in &transactions {
			// On ignore les parts ici, on les traitera proprement après
			if let TransactionType::MiningShare { .. } = &tx.tx_type {
				continue; 
			}
			
			if true {
                
                let is_pure_l2 = !tx.outputs.is_empty() && tx.outputs.iter().all(|out| out.stealth_address.starts_with("L2_WATT_"));
                if is_pure_l2 && tx.tx_type != TransactionType::MicroCoinbase {
                    continue; 
                }

                // ====================================================================
                // LE TRIBUNAL ÉCONOMIQUE DE PRÉPARATION (Consensus Level)
                // Empêche le mineur d'inclure des transactions gratuites spammantes
                // ====================================================================
                let is_l1_interop = matches!(tx.tx_type, 
                    TransactionType::L2Anchor { .. } | TransactionType::L2BridgeLock { .. } |
                    TransactionType::L2Stake { .. } | TransactionType::L2Unstake { .. }
                );
                let is_feeless = matches!(tx.tx_type, 
                    TransactionType::Coinbase | TransactionType::MicroCoinbase |
                    TransactionType::MiningShare { .. } | TransactionType::DexSettlement { .. } |
                    TransactionType::LotteryPayout { .. } | TransactionType::HTLCClaim { .. } | TransactionType::HTLCRefund { .. }
                );

                if !is_feeless {
                    let tx_weight_bytes = bincode::serialized_size(tx).unwrap_or(0) as usize;
                    let weight_kb = (tx_weight_bytes as f64 / 1024.0).ceil() as u64;
                    let min_fee = if is_pure_l2 && !is_l1_interop {
                        std::cmp::max(100, weight_kb * 2)
                    } else {
                        std::cmp::max(1000, weight_kb * 20)
                    };

                    if tx.fee < min_fee {
                        println!("⛔ Rejet Mempool (Consensus) : Frais insuffisants ({} Flames < {} Flames requis)", tx.fee, min_fee);
                        continue; // On ne l'inclut pas dans le bloc !
                    }
                }
                // ====================================================================
				
                let immature = tx.inputs.iter().any(|i| immature_utxos.contains(&i.utxo_id));
                if immature {
                    println!("⛔ Rejet : Tentative de dépense d'une récompense immature (Coinbase/Loto < {} blocs) !", MATURITY_BLOCKS);
                    continue; 
                }

                if matches!(tx.tx_type, TransactionType::LotteryPayout { .. }) {
                    valid_transactions.push(tx.clone()); continue;
                }
				
                // HTLC (claim + refund) : mêmes règles que le validateur
                if let Err(e) = self.check_htlc_tx(tx, current_height, &mut block_htlc_settled) {
                    println!("⛔ Rejet {}", e);
                    continue;
                }
				
				if let TransactionType::L2Stake { l2_name, .. } = &tx.tx_type {
					if tx.outputs.is_empty() {
						println!("⛔ Rejet : Un L2Stake doit contenir un output de verrouillage !");
						continue; 
					}
					let stake_amount: u64 = tx.outputs[0].aes_vault.parse().unwrap_or(0);
					let required_stake = MONTANT_STAKE * FLAME;
					
					if stake_amount < required_stake {
						println!("⛔ Rejet : Le staking pour '{}' est insuffisant (Requis: {} WATT) !", l2_name, MONTANT_STAKE);
						continue;
					}
					if !tx.outputs[0].stealth_address.starts_with("L2_STAKE_") {
						println!("⛔ Rejet : L'adresse de destination du Staking est invalide !");
						continue;
					}

					if tx.outputs[0].amount != stake_amount {
						println!("⛔ Rejet : Le montant staké ne correspond pas au montant verrouillé !");
						continue; 
					}
					
				}
				
				// Unstake - Même règle que le validateur (fonction unique)
				if let Err(e) = self.check_unstake_tx(tx) {
					println!("⛔ Rejet {}", e);
					continue;
				}

				// Ancrage L2 - Même règle que le validateur (fonction unique)
				if let Err(e) = self.check_anchor_tx(tx, &mut block_anchored) {
					println!("⛔ Rejet {}", e);
					continue;
				}
				
				// Propriété : chaque input appartient à la racine de sa preuve (tx.owners)
				if let Err(e) = self.check_ownership(tx) {
					println!("⛔ Rejet {}", e);
					continue;
				}
				
				if let TransactionType::L2BridgeLock { l2_target_name, .. } = &tx.tx_type {
					if tx.outputs.is_empty() {
						println!("⛔ Rejet : Un L2BridgeLock doit contenir un output de verrouillage !");
						continue; 
					}

					let official_bridge_address = format!("BRIDGE_L2_{}", l2_target_name.to_uppercase());
					
					if tx.outputs[0].stealth_address != official_bridge_address {
						println!("⛔ Rejet : Les fonds doivent être envoyés au contrat L2 strict : {}", official_bridge_address);
						continue;
					}

					let bridge_amount: u64 = tx.outputs[0].aes_vault.parse().unwrap_or(0);
					
					if bridge_amount == 0 {
						println!("⛔ Rejet : Le montant du bridge est invalide ou nul !");
						continue;
					}

					if tx.outputs[0].amount != bridge_amount {
						println!("⛔ Rejet : Le montant bridge ne correspond pas !");
						continue;
					}

					println!("🌉 [BRIDGE L2] {} Flames verrouillés publiquement pour le réseau {}", bridge_amount, l2_target_name);
				}

				let mut double_spend = false;
                let mut tx_inputs_valid = true;

                if tx.tx_type != TransactionType::Coinbase {
                    for input in &tx.inputs {
                        if temp_spent_images.contains(&input.utxo_id) {
                            double_spend = true; break;
                        }
                        // VÉRIFICATION D'EXISTENCE (Le réseau fait confiance à la validité de la signature WOTS+)
						match self.find_utxo(&input.utxo_id) {
							None => {
								println!("⛔ Rejet : UTXO fantôme ({})", input.utxo_id);
								tx_inputs_valid = false; break;
							}
							Some(u) if u.amount != input.amount => {
								println!("⛔ Rejet : montant d'input falsifié ({} déclaré, {} réel)", input.amount, u.amount);
								tx_inputs_valid = false; break;
							}
							_ => {}
						}
                    }
					
					// LE BOUCLIER WOTS+ DU MINEUR
                    for k in tx.one_time_keys() {
                        if temp_spent_images.contains(&k) {
                            println!("⛔ Rejet : Clé WOTS+ déjà utilisée dans ce bloc !");
                            double_spend = true;
                        }
                    }
                }

                if !double_spend && tx_inputs_valid {
                    // LE BOUCLIER DE TAILLE DU MINEUR
                    let tx_size = bincode::serialized_size(tx).unwrap_or(0) as usize;
                    if current_block_size + tx_size > MAX_BLOCK_SIZE_BYTES {
                        println!("⚠️ [MEMPOOL] Bloc plein ! (Limite de 32 Mo atteinte). Les transactions restantes attendront le prochain bloc.");
                        break; // On arrête de remplir le bloc !
                    }

                    current_block_size += tx_size; // On met à jour le poids
					//println!("⚠️ [POIDS] Le poids du bloc est de {} Ko.", current_block_size/1_024);
                    l1_total_fees += tx.fee; 
                    valid_transactions.push(tx.clone()); 
                    for k in tx.one_time_keys() {
						temp_spent_images.insert(k);
					}
					// Enregistrement des UTXOs dépensés
                    for input in &tx.inputs {
                        temp_spent_images.insert(input.utxo_id.clone());
                    }
                }
            }
        }

        let previous_block = self.get_last_block();
        
        let mut new_timestamp = chrono::Utc::now().timestamp();
        if new_timestamp <= previous_block.header.timestamp {
            new_timestamp = previous_block.header.timestamp + 1;
        }
        
        let mut time_taken = new_timestamp - previous_block.header.timestamp;
        if time_taken <= 0 { time_taken = 1; }
        
        let max_target = BigUint::from_bytes_be(&[0xFF; 32]);
        let initial_target = &max_target >> INITIAL_DIFFICULTY_SHIFT; 

        let difficulty_x100 = (&initial_target * 100u64) / &self.target;
        let diff_int = &difficulty_x100 / 100u64;
        let diff_dec = &difficulty_x100 % 100u64;

        if current_height > 1 { println!("⚙️  Dernier bloc miné en {}s", time_taken); }
        println!("🎯 Difficulté cible : {}.{:02}x", diff_int, diff_dec);

        let mut expected_subsidy = INITIAL_REWARD;
        for _ in 0..current_height {
            expected_subsidy = Blockchain::get_next_base_reward(expected_subsidy);
        }

        let mut allowed_subsidy = expected_subsidy;
		
        if allowed_subsidy < TAIL_EMISSION { allowed_subsidy = TAIL_EMISSION; }
        println!("📉 Émission monétaire : {:.9} Watts", (allowed_subsidy as f64) / (FLAME as f64));

        let mut slashed_for_jackpot = 0;

        if current_height > 17 && time_taken < 30 {
            let time_penalty_ratio = time_taken as f64 / 30.0;
            
            let penalty_subsidy = (allowed_subsidy as f64 * time_penalty_ratio) as u64;
            slashed_for_jackpot = allowed_subsidy.saturating_sub(penalty_subsidy);
            allowed_subsidy = penalty_subsidy; 
            
            println!("🚨 [ANTI-FARM] Hashrate extrême détecté ! (Bloc trouvé en {}s).", time_taken);
            println!("🎰 [ROBIN DES BOIS] Pénalité appliquée : {} WATT confisqués et envoyés au Jackpot L1 !", slashed_for_jackpot as f64 / 1_000_000_000.0);
        }

        let l1_lottery_tax = l1_total_fees / 100;
        let l1_miner_fees = l1_total_fees - l1_lottery_tax;
        let total_lottery_tax = l1_lottery_tax + slashed_for_jackpot; 

        
        println!("📉 Frais du mineur L1 : {:.9} Watts", (l1_miner_fees as f64) / (FLAME as f64));
		
        let mut coinbase_outputs = Vec::new();
        let mut valid_shares = Vec::new();

        let mut has_shares = false;
        for tx in &transactions {
            if matches!(tx.tx_type, TransactionType::MiningShare { .. }) {
                has_shares = true;
                break;
            }
        }

        if has_shares {
            let share_height = current_height.saturating_sub(1); 
			let share_prev_hash = previous_block.header.previous_hash.clone();
            let share_seed = self.get_epoch_seed(share_height);

            let flags = randomx_rs::RandomXFlag::get_recommended_flags();
            let cache = randomx_rs::RandomXCache::new(flags, share_seed.as_bytes()).unwrap();
            let vm = randomx_rs::RandomXVM::new(flags, Some(cache), None).unwrap();

            for tx in &transactions {
                if let TransactionType::MiningShare { miner_address: share_miner, nonce, hash, timestamp, .. } = &tx.tx_type {
                    let parts: Vec<&str> = tx.public_key.split('|').collect();
                    let l2_root = parts.get(0).cloned().unwrap_or("");
                    let tx_root = parts.get(1).cloned().unwrap_or("");
                    
                    let header_data = format!("{}{}{}{}{}{}{}", share_miner, share_height, timestamp, share_prev_hash, nonce, l2_root, tx_root);
                    
                    if let Ok(hash_bytes) = vm.calculate_hash(header_data.as_bytes()) {
						if hex::encode(&hash_bytes) == *hash {
							
							// SOLUTION KISS : Le mineur vérifie la difficulté du bloc précédent
							let hash_bigint = num_bigint::BigUint::parse_bytes(hash.as_bytes(), 16).unwrap_or_default();
							let share_target_hex = previous_block.header.target_hex.clone();
							let share_base_target = num_bigint::BigUint::parse_bytes(share_target_hex.as_bytes(), 16)
								.unwrap_or_else(|| self.target.clone());

							if hash_bigint <= (&share_base_target * 20u32) {
								if valid_shares.len() < 50 { valid_shares.push(tx.clone()); }
							} else {
								println!("⛔ Rejet de la part de {} : PoW insuffisant.", share_miner);
							}
						}
					}
                }
            }
        }

        if !valid_shares.is_empty() {
            let base_community_reward = allowed_subsidy * 80 / 100; 
            let share_reward = base_community_reward / valid_shares.len() as u64; 
            let exact_community_reward = share_reward * valid_shares.len() as u64; 
            let final_finder_reward = (allowed_subsidy - exact_community_reward) + l1_miner_fees;

            println!("🤝 [P2POOL] Répartition :\nMineur (Base {:.9}  + Frais {:.9}  = {:.9} Watts).\nCommunauté ({:.9} Watts).", 
                ((allowed_subsidy - exact_community_reward)  as f64) / (FLAME as f64),
				(l1_miner_fees as f64) / (FLAME as f64),
				(final_finder_reward as f64) / (FLAME as f64),
                (exact_community_reward as f64) / (FLAME as f64)
            );
            println!("🤝 [P2POOL] Il y a {} parts de minages de : {:.9} Watts", 
                valid_shares.len(), 
                (share_reward as f64) / (FLAME as f64)
            );

            coinbase_outputs.push(crate::transaction::TransactionOutput {
                stealth_address: format!("COINBASE_{}", miner_address), 
                kyber_capsule: format!("COINBASE_CAPSULE_{}", current_height),
                aes_vault: final_finder_reward.to_string(), 
                amount: final_finder_reward,
            });

			let mut aggregated_shares: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
			
			for share_tx in valid_shares.iter() {
				if let TransactionType::MiningShare { miner_address: share_addr, .. } = &share_tx.tx_type {
					*aggregated_shares.entry(share_addr.clone()).or_insert(0) += share_reward;
				}
			}

			for (i, (share_addr, total_reward)) in aggregated_shares.into_iter().enumerate() {
				coinbase_outputs.push(crate::transaction::TransactionOutput {
					stealth_address: format!("COINBASE_{}", share_addr), 
					kyber_capsule: format!("SHARE_CAPSULE_{}_{}", current_height, i),
					aes_vault: total_reward.to_string(), 
					amount: total_reward,
				});
			}
			
			// On pousse uniquement les parts qui ont réussi le test (Max 50)
			for share_tx in &valid_shares {
				valid_transactions.push(share_tx.clone());
			}
        } else {
            let total_solo_reward = allowed_subsidy + l1_miner_fees;
            coinbase_outputs.push(crate::transaction::TransactionOutput {
                stealth_address: format!("COINBASE_{}", miner_address), 
                kyber_capsule: format!("COINBASE_CAPSULE_{}", current_height),
                aes_vault: total_solo_reward.to_string(), 
                amount: total_solo_reward,
            });
        }

        if total_lottery_tax > 0 {
            coinbase_outputs.push(crate::transaction::TransactionOutput {
                stealth_address: "LOTTERY_RESERVE".to_string(), 
                kyber_capsule: format!("TAX_CAPSULE_{}", current_height),
                aes_vault: total_lottery_tax.to_string(), 
                amount: total_lottery_tax,
            });
        }
		
        if current_height % LOTTERY_TIME_BLOCK == 0 && current_height > 0 {
            let (mut jackpot_amount, mut tickets) = self.get_jackpot_info(current_height);
            
            for tx in &valid_transactions {
                if let TransactionType::HTLCLottery { target_block, player_pubkey } = &tx.tx_type {
                    if *target_block == current_height && !tx.outputs.is_empty() {
                        let ticket_id = tx.outputs[0].kyber_capsule.clone();
                        tickets.push((ticket_id, player_pubkey.clone()));
                        
                        for out in &tx.outputs {
                            if out.stealth_address == "LOTTERY_RESERVE" {
                                jackpot_amount += out.aes_vault.parse::<u64>().unwrap_or(0);
                            }
                        }
                    }
                }
            }

            tickets.sort_by(|a, b| a.0.cmp(&b.0));
            
            if !tickets.is_empty() {
                
                let last_block_hash = &previous_block.header.hash;
                
                let mut lowest_score = [0xFFu8; 32];
                let mut winner_pubkey = String::new();
                let mut winner_ticket_id = String::new();

                for ticket in &tickets {
                    let mut vrf_hasher = sha2::Sha256::new();
                    vrf_hasher.update(last_block_hash.as_bytes());
                    vrf_hasher.update(b"LOTTERY"); 
                    vrf_hasher.update(ticket.0.as_bytes()); // ID de la capsule
                    vrf_hasher.update(ticket.1.as_bytes()); // Pubkey
                    
                    let mut vrf_hash = [0u8; 32];
                    vrf_hash.copy_from_slice(&vrf_hasher.finalize());
                    
                    if vrf_hash < lowest_score {
                        lowest_score = vrf_hash;
                        winner_ticket_id = ticket.0.clone();
                        winner_pubkey = ticket.1.clone();
                    }
                }

                println!("🎰 [LOTO VRF] Le ticket {} remporte le Jackpot de {} Flames !", 
                         winner_ticket_id, jackpot_amount);

                let payout_output = crate::transaction::TransactionOutput {
                    stealth_address: format!("JACKPOT_{}", winner_pubkey),
                    kyber_capsule: format!("JACKPOT_PAYOUT_{}", current_height),
                    aes_vault: jackpot_amount.to_string(),
                    amount: jackpot_amount,
                };

                let lottery_payout_tx = Transaction {
                    tx_type: TransactionType::LotteryPayout { 
                        target_block: current_height, 
                        winner_pubkey 
                    },
                    inputs: vec![],
                    outputs: vec![payout_output],
                    fee: 0,
                    public_key: "LOTTERY_PAYOUT".to_string(), wots_signature: None, owners: vec![],
                };

                valid_transactions.push(lottery_payout_tx);
                println!("💸 LotteryPayout ajouté au template (montant : {} Flames)", jackpot_amount);
            }
        }

        let coinbase_tx = Transaction {
            tx_type: TransactionType::Coinbase,
            inputs: vec![],
            outputs: coinbase_outputs,
            fee: 0,
            public_key: "COINBASE_SIG".to_string(), 
			wots_signature: None, owners: vec![],
        };
        valid_transactions.insert(0, coinbase_tx);
		
        let mut l2_pubkeys = Vec::with_capacity(128);
        for k in &l2_keys {
            l2_pubkeys.push(hex::encode(k.public_key())); 
        }

        let l2_root = if l2_pubkeys.is_empty() {
            "NO_L2_ROOT_FOR_THIS_BLOCK".to_string()
        } else {
            let mut current_root = l2_pubkeys[0].clone();
            for i in 1..l2_pubkeys.len() {
                let mut hasher = sha2::Sha512::new();
                hasher.update(current_root.as_bytes());
                hasher.update(l2_pubkeys[i].as_bytes());
                current_root = hex::encode(hasher.finalize());
            }
            current_root
        };

        let new_header = BlockHeader {
            index: current_height,
            timestamp: new_timestamp, 
            previous_hash: previous_block.header.hash.clone(),
            hash: String::new(),
            nonce: 0,
            target_hex: format!("{:0>64}", self.target.to_str_radix(16)),
            l2_root, 
            tx_root: String::new(), 
        };

        let mut block = Block { header: new_header, transactions: valid_transactions };
		
        block.header.tx_root = block.calculate_tx_root();
		
        (block, self.target.clone(), l2_keys) 
    }
    
    pub fn resolve_fork(&mut self, new_chain: Vec<Block>) -> bool {
        self.resolve_partial_fork(new_chain)
    }
    
    pub fn resolve_partial_fork(&mut self, new_blocks: Vec<Block>) -> bool {
        if new_blocks.is_empty() {
            println!("⚠️ [FORK] Lot de blocs vide reçu, ignoré.");
            return false;
        }

        let start_index = new_blocks[0].header.index;

        // 1. VÉRIFICATIONS STRUCTURELLES GLOBALES DE LA BRANCHE (Continuité)
        for i in 1..new_blocks.len() {
            if new_blocks[i].header.index != new_blocks[i-1].header.index + 1 {
                println!("❌ [FORK] Index non séquentiels ({})", new_blocks[i].header.index);
                return false;
            }
            if new_blocks[i].header.previous_hash != new_blocks[i-1].header.hash {
                println!("❌ [FORK] Rupture de la chaîne dans la branche reçue.");
                return false;
            }
            if new_blocks[i].header.timestamp <= new_blocks[i-1].header.timestamp {
                println!("❌ [FORK] Le temps stagne ou recule dans la branche.");
                return false;
            }
        }

        // 2. TROUVER L'ANCÊTRE
        if start_index > self.current_height + 1 {
            println!("❌ [FORK] Index trop grand ({} > {})", start_index, self.current_height + 1);
            return false;
        }

        let mut ancestor_index = start_index.saturating_sub(1);
        let mut found_ancestor = false;

        if start_index == 0 {
            found_ancestor = true;
        } else {
            while ancestor_index > 0 && ancestor_index <= self.current_height {
                if let Some(b) = self.get_block_by_height(ancestor_index) {
                    if b.header.hash == new_blocks[0].header.previous_hash {
                        found_ancestor = true;
                        break;
                    }
                }
                ancestor_index = ancestor_index.saturating_sub(1);
            }
            if !found_ancestor {
                if let Some(genesis_block) = self.get_block_by_height(0) {
					if genesis_block.header.hash == new_blocks[0].header.previous_hash { found_ancestor = true; }
				}
            }
        }

        if !found_ancestor && start_index != 0 {
            println!("❌ [FORK] Impossible de trouver un ancêtre commun.");
            return false;
        }

        // Création de la chaîne théorique
        let mut theoretical_chain = Vec::new();
        for i in 0..=ancestor_index {
            if let Some(b) = self.get_block_by_height(i) {
                theoretical_chain.push(b);
            }
        }
        let mut last_verified_timestamp = theoretical_chain.last().map(|b| b.header.timestamp).unwrap_or(0);
        theoretical_chain.extend(new_blocks.clone());

        // 3. VÉRIFICATION SÉCURISÉE DES HEADERS (RandomX, TX Root, Temps)
        let get_theoretical_seed = |height: u64, t_chain: &[Block]| -> String {
            if height <= EPOCH_BLOCKS { return t_chain[0].header.hash.clone(); }
            let epoch = (height - 1) / EPOCH_BLOCKS;
            let target_block = (epoch * EPOCH_BLOCKS).saturating_sub(11);
            if (target_block as usize) < t_chain.len() { t_chain[target_block as usize].header.hash.clone() } 
            else { t_chain[0].header.hash.clone() }
        };
        
        let current_time = chrono::Utc::now().timestamp();
        let max_future_tolerance = 7200; 
        let flags = RandomXFlag::get_recommended_flags();
        let mut current_seed = get_theoretical_seed(new_blocks[0].header.index, &theoretical_chain);
        let mut cache = RandomXCache::new(flags, current_seed.as_bytes()).unwrap();
        let mut vm = RandomXVM::new(flags, Some(cache.clone()), None).unwrap(); 
        
        for block in &new_blocks {
            if block.header.timestamp > current_time + max_future_tolerance {
                println!("❌ [FORK] Bloc {} trop loin dans le futur !", block.header.index);
                return false;
            }
            if block.header.timestamp <= last_verified_timestamp {
                println!("❌ [FORK] Temps recule au bloc {}.", block.header.index);
                return false;
            }
            last_verified_timestamp = block.header.timestamp;
            if block.header.tx_root != block.calculate_tx_root() { 
                println!("❌ [FORK] Racine de Merkle invalide au bloc {}.", block.header.index);
                return false; 
            }

            let needed_seed = get_theoretical_seed(block.header.index, &theoretical_chain);
            if needed_seed != current_seed {
                current_seed = needed_seed;
                cache = RandomXCache::new(flags, current_seed.as_bytes()).unwrap();
                vm = RandomXVM::new(flags, Some(cache.clone()), None).unwrap();
            }

            // On extrait l'adresse du mineur depuis la transaction Coinbase
            let miner_address = block.transactions.get(0)
                .and_then(|tx| tx.outputs.get(0))
                .map(|out| out.stealth_address.replace("COINBASE_", ""))
                .unwrap_or_default();
			
            let header_data = format!("{}{}{}{}{}{}{}", 
                miner_address,
				block.header.index, 
				block.header.timestamp, 
				block.header.previous_hash, 
				block.header.nonce, 
				block.header.l2_root, 
				block.header.tx_root 
			);
            let hash_bytes = vm.calculate_hash(header_data.as_bytes()).unwrap();
            if hex::encode(&hash_bytes) != block.header.hash { 
                println!("❌ [FORK] Hash RandomX falsifié au bloc {}.", block.header.index);
                return false; 
            }
        }

        // 4. COMPARAISON DU TRAVAIL ET VALIDATION DU TARGET
        let mut old_chain = Vec::new();
        for i in 0..=self.current_height {
            if let Some(b) = self.get_block_by_height(i) {
                old_chain.push(b);
            }
        }

        let (my_work, _) = Blockchain::calculate_total_work(&old_chain);
        let (mut new_work, is_pow_valid) = Blockchain::calculate_total_work(&theoretical_chain);

        if !is_pow_valid {
            println!("❌ [FORK] Difficulté non respectée (Hash > Target) dans la branche.");
            return false;
        }

        let reorg_depth = self.current_height.saturating_sub(ancestor_index);
        if reorg_depth > 10 {
            let penalty_shift = std::cmp::min((reorg_depth - 10) as u32, 256); 
            println!("🛡️ [MESS] Réorganisation profonde ({}). Poids divisé par 2^{}", reorg_depth, penalty_shift);
            new_work = new_work >> penalty_shift;
        }

        if new_work <= my_work && self.current_height > 0 {
            println!("❌ [FORK] La chaîne n'est pas assez lourde.");
            return false;
        }

        println!("✅ [FORK] Poids supérieur validé. Lancement de la validation stricte des transactions...");

        // 5. BACKUP POUR ROLLBACK SÉCURISÉ
        let mut backup_blocks = Vec::new();
        for i in (ancestor_index + 1)..=self.current_height {
            if let Some(b) = self.get_block_by_height(i) {
                backup_blocks.push(b);
            }
            let _ = self.db.remove(&i.to_be_bytes());
        }
        
        self.current_height = ancestor_index;
        self.recalculate_target_from_scratch();
        self.rebuild_spent_cache();

        // 6. VALIDATION STRICTE via validate_and_add_external_block
        let mut success = true;
        for block in &new_blocks {
            if let Err(e) = self.validate_and_add_external_block(block.clone()) {
                println!("❌ [FORK] Échec validation du bloc {}: {}", block.header.index, e);
                success = false;
                break;
            }
        }

        // 7. VERDICT
        if success {
            println!("✅ [FORK] Réorganisation réussie ! Nouvelle hauteur: {}", self.current_height);
            return true;
        } else {
            println!("🔄 [FORK] Fraude détectée dans le corps des blocs. Rollback et restauration de l'ancienne chaîne...");
            
            // Destruction des blocs corrompus
            for i in (ancestor_index + 1)..=self.current_height {
                let _ = self.db.remove(&i.to_be_bytes());
            }
            self.current_height = ancestor_index;
            
            // Restauration en force
            for b in backup_blocks {
                let _ = self.push_block(&b); 
            }
            self.recalculate_target_from_scratch();
            self.rebuild_spent_cache();
            return false;
        }
    }
    
	pub fn validate_and_add_external_block(&mut self, block: Block) -> Result<(), String> {
        // LE COUPERET DU POIDS : Rejet immédiat si c'est trop lourd !
        let block_size = bincode::serialized_size(&block).unwrap_or(0) as usize;
		println!("🏋️ [POIDS] Le poids du bloc dans validate est de {} Ko.", block_size/ 1_024);
        if block_size > MAX_BLOCK_SIZE_BYTES {
            return Err(format!("❌ FRAUDE : Le bloc dépasse la limite de consensus stricte ({} Mo > 32 Mo) !", block_size / 1_024 / 1_024));
        }

		let last_block = self.get_last_block();
		
		let current_time = chrono::Utc::now().timestamp();
		let max_future_tolerance = 7200; 
		
		if block.header.timestamp > current_time + max_future_tolerance {
			return Err(format!("❌ FRAUDE TEMPORELLE : Ce bloc vient du futur ! (Timestamp: {}, Actuel: {})", block.header.timestamp, current_time));
		}
		
		if block.header.timestamp <= last_block.header.timestamp {
			return Err("❌ FRAUDE TEMPORELLE : Le temps ne peut pas reculer ou stagner par rapport au bloc précédent.".to_string());
		}

		if block.header.index != last_block.header.index + 1 { 
			return Err("Index de bloc invalide.".to_string()); 
		}
		if block.header.previous_hash != last_block.header.hash { 
			return Err("Rupture de la chaîne.".to_string()); 
		}
		
		if block.header.tx_root != block.calculate_tx_root() {
			return Err("❌ FRAUDE : La racine de Merkle (tx_root) est invalide ou falsifiée !".to_string());
		}

		let flags = randomx_rs::RandomXFlag::get_recommended_flags();
		let seed = self.get_epoch_seed(block.header.index);
		let cache = randomx_rs::RandomXCache::new(flags, seed.as_bytes()).map_err(|_| "Erreur Cache")?;
		let vm = randomx_rs::RandomXVM::new(flags, Some(cache.clone()), None).map_err(|_| "Erreur VM")?;

		// Extraction de l'adresse du mineur depuis la première TX (Coinbase)
        let miner_address = block.transactions.get(0)
            .and_then(|tx| tx.outputs.get(0))
            .map(|out| out.stealth_address.replace("COINBASE_", ""))
            .unwrap_or_default();

		let header_data = format!("{}{}{}{}{}{}{}", 
			miner_address,
			block.header.index, 
			block.header.timestamp, 
			block.header.previous_hash, 
			block.header.nonce,
			block.header.l2_root,
			block.header.tx_root 
		);
		
		let hash_bytes = vm.calculate_hash(header_data.as_bytes()).map_err(|_| "Erreur calcul")?;
		
		if block.header.hash != hex::encode(&hash_bytes) { 
			return Err("Hash frauduleux.".to_string()); 
		}
		// La difficulté est une règle de CONSENSUS : le hash doit atteindre la cible de CE bloc
		// (cible déterministe, recalculée à l'identique par tous les nœuds)
		if num_bigint::BigUint::from_bytes_be(&hash_bytes) > self.target {
			return Err("❌ FRAUDE : Preuve de travail sous la difficulté requise.".to_string());
		}

		// On parse le hash du BLOC, pas une variable "hash" inexistante
		let hash_bigint = num_bigint::BigUint::parse_bytes(block.header.hash.as_bytes(), 16).unwrap_or_default();

		// SOLUTION KISS : On utilise la difficulté gravée dans le bloc précédent !
		let share_target_hex = last_block.header.target_hex.clone();
		let share_base_target = num_bigint::BigUint::parse_bytes(share_target_hex.as_bytes(), 16)
			.unwrap_or_else(|| self.target.clone());

		// La part de minage doit être 20x plus facile que la cible de l'époque
		if hash_bigint > (&share_base_target * 20u32) { 
			return Err("❌ MiningShare: Preuve de travail insuffisante pour son époque !".into()); 
		}

		let mut coinbase_count = 0;
		let mut total_block_fees = 0u64;
		let mut block_key_images = HashSet::new();
		let current_height = block.header.index;
		
		// Accumulateur global pour TOUTE l'impression monétaire du bloc
        let mut total_coinbase_output = 0u64;
		
		let immature_utxos = self.immature_utxos(current_height);
		
        let mut expected_subsidy = INITIAL_REWARD;
        for _ in 0..current_height {
            expected_subsidy = Blockchain::get_next_base_reward(expected_subsidy);
        }
		
        let mut share_count = 0;
        let mut share_hashes = HashSet::new();

        let share_height = current_height.saturating_sub(1);
		let share_prev_hash = last_block.header.previous_hash.clone();
        let share_seed = self.get_epoch_seed(share_height);
        
        let share_vm = if seed == share_seed {
            randomx_rs::RandomXVM::new(flags, Some(cache.clone()), None).map_err(|_| "Erreur VM Part")?
        } else {
            let new_share_cache = randomx_rs::RandomXCache::new(flags, share_seed.as_bytes()).map_err(|_| "Erreur Cache Part")?;
            randomx_rs::RandomXVM::new(flags, Some(new_share_cache), None).map_err(|_| "Erreur VM Part")?
        };
		
		let mut block_htlc_settled = HashSet::new();
		let mut block_anchored = HashSet::new();

        for tx in &block.transactions {
			if tx.tx_type == TransactionType::Coinbase {
				coinbase_count += 1;
				// On additionne ABSOLUMENT TOUS les outputs de la Coinbase !
                for out in &tx.outputs {
					if out.aes_vault.parse::<u64>().ok() != Some(out.amount) {
						return Err("❌ FRAUDE : aes_vault ≠ amount dans la Coinbase.".into());
					}
					total_coinbase_output = total_coinbase_output.checked_add(out.amount).ok_or("❌ FRAUDE : overflow Coinbase.")?;
				}
				continue;
			}
			
			if tx.tx_type == TransactionType::MicroCoinbase {
				return Err("❌ FRAUDE : Présence d'une MicroCoinbase L2 dans un bloc L1 !".to_string());
			}
			
			// Signatures + maths, y compris pour les blocs reçus par synchro/fork
			if !tx.is_valid() {
				return Err("❌ FRAUDE : transaction invalide (maths ou signature).".into());
			}

			if let TransactionType::DexSettlement { clearing_price_sats, .. } = &tx.tx_type {
                crate::api::LAST_PRICE_SATS.store(*clearing_price_sats, std::sync::atomic::Ordering::Relaxed);
                // On a supprimé le 'continue;' ici. La TX doit traverser les vérifications de base !
            }

			if tx.tx_type != TransactionType::Coinbase {
                for input in &tx.inputs {
                    if self.spent_key_images.contains(&input.utxo_id) || !block_key_images.insert(input.utxo_id.clone()) {
                        return Err(format!("Double-dépense détectée sur l'UTXO : {}", input.utxo_id));
                    }
                    
                    let utxo = self.find_utxo(&input.utxo_id).ok_or(format!("UTXO fantôme inventé : {}", input.utxo_id))?;
					if utxo.amount != input.amount {
						return Err(format!("❌ FRAUDE : montant d'input falsifié ({} déclaré, {} réel)", input.amount, utxo.amount));
					}
					if immature_utxos.contains(&input.utxo_id) {
						return Err("❌ FRAUDE : dépense d'une récompense immature.".into());
					}
                }
                self.check_ownership(tx)?;
            }

            // ====================================================================
            // TRIBUNAL ÉCONOMIQUE L1/L2 (RÈGLE DE CONSENSUS)
            // ====================================================================
            let is_pure_l2 = !tx.outputs.is_empty() && tx.outputs.iter().all(|out| out.stealth_address.starts_with("L2_WATT_"));
            let is_l1_interop = matches!(tx.tx_type, 
                TransactionType::L2Anchor { .. } | TransactionType::L2BridgeLock { .. } |
                TransactionType::L2Stake { .. } | TransactionType::L2Unstake { .. }
            );
            let is_feeless = matches!(tx.tx_type, 
                TransactionType::Coinbase | TransactionType::MicroCoinbase |
                TransactionType::MiningShare { .. } | TransactionType::DexSettlement { .. } |
                TransactionType::LotteryPayout { .. } | TransactionType::HTLCClaim { .. } | TransactionType::HTLCRefund { .. }
            );

            if !is_feeless {
                let tx_weight_bytes = bincode::serialized_size(tx).unwrap_or(0) as usize;
                let weight_kb = (tx_weight_bytes as f64 / 1024.0).ceil() as u64;
                let min_fee = if is_pure_l2 && !is_l1_interop {
                    std::cmp::max(100, weight_kb * 2)
                } else {
                    std::cmp::max(1000, weight_kb * 20)
                };

                if tx.fee < min_fee {
                    return Err(format!("❌ FRAUDE ÉCONOMIQUE : Une transaction ne paie pas le minimum syndical au poids (Frais payés: {}, Requis: {}). Bloc rejeté !", tx.fee, min_fee));
                }
            }
            // ====================================================================
			
            if let TransactionType::MiningShare { miner_address: share_miner, nonce, hash, timestamp, .. } = &tx.tx_type {
            
				// Limite stricte et Dédoublonnage au niveau du consensus
				share_count += 1;
				if share_count > 50 { 
					return Err("❌ FRAUDE : Trop de parts de minage dans ce bloc (Max 50).".into()); 
				}
				if !share_hashes.insert(hash.clone()) { 
					return Err("❌ FRAUDE : Part de minage dupliquée dans le bloc.".into()); 
				}

				let parts: Vec<&str> = tx.public_key.split('|').collect();
				let l2_root = parts.get(0).cloned().unwrap_or("");
				let tx_root = parts.get(1).cloned().unwrap_or("");
				
				// L'adresse du mineur verrouille l'intégrité de la part
				let header_data = format!("{}{}{}{}{}{}{}", share_miner, share_height, timestamp, share_prev_hash, nonce, l2_root, tx_root);
				
				let hash_bytes = share_vm.calculate_hash(header_data.as_bytes()).map_err(|_| "Erreur VM P2Pool")?;
				
				if hex::encode(&hash_bytes) != *hash { 
					return Err("❌ MiningShare: Hash falsifié, identité volée ou corrompu !".into()); 
				}
				
				let hash_bigint = num_bigint::BigUint::parse_bytes(hash.as_bytes(), 16).unwrap_or_default();

				// On utilise bien la difficulté du bloc PRECEDENT (last_block)
				let share_target_hex = last_block.header.target_hex.clone();
				let share_base_target = num_bigint::BigUint::parse_bytes(share_target_hex.as_bytes(), 16)
					.unwrap_or_else(|| self.target.clone());

				if hash_bigint > (&share_base_target * 20u32) { 
					return Err("❌ MiningShare: Preuve de travail insuffisante !".into()); 
				}
			}

			for ki in tx.one_time_keys() {
				if self.spent_key_images.contains(&ki) || !block_key_images.insert(ki) {
					return Err("Tentative de double-dépense détectée !".to_string());
				}
			}
			
			// RÈGLE STRICTE 2 : HTLC (claim + refund) — règles centralisées dans check_htlc_tx
			self.check_htlc_tx(tx, current_height, &mut block_htlc_settled)?;

            // RÈGLE STRICTE 3 : Vérification mathématique de la Loterie
            if let TransactionType::LotteryPayout { target_block, winner_pubkey } = &tx.tx_type {
                if *target_block != current_height { return Err("❌ FRAUDE : LotteryPayout cible le mauvais bloc.".to_string()); }
                
                let (expected_jackpot, _) = self.get_jackpot_info(current_height);
                if tx.outputs.len() != 1 { return Err("❌ FRAUDE : LotteryPayout doit avoir 1 output.".to_string()); }
                if tx.outputs[0].aes_vault.parse::<u64>().unwrap_or(0) != expected_jackpot { return Err(format!("❌ FRAUDE : Montant du Jackpot falsifié (Attendu: {}).", expected_jackpot)); }
                if tx.outputs[0].amount != expected_jackpot { return Err("❌ FRAUDE : amount du Jackpot ≠ montant attendu.".into()); }
				if tx.outputs[0].stealth_address != format!("JACKPOT_{}", winner_pubkey) { return Err("❌ FRAUDE : Le Jackpot n'est pas envoyé au gagnant légitime.".to_string()); }
            }
			
			if let TransactionType::L2Stake { l2_name, .. } = &tx.tx_type {
				if tx.outputs.is_empty() {
					return Err("❌ FRAUDE : Un L2Stake doit contenir un output de verrouillage !".into());
				}
				let stake_amount: u64 = tx.outputs[0].aes_vault.parse().unwrap_or(0);
				let required_stake = MONTANT_STAKE * FLAME;
				
				if stake_amount < required_stake {
					return Err(format!("❌ FRAUDE : Le staking pour '{}' est insuffisant (Requis: {} WATT) !", l2_name, MONTANT_STAKE));
				}
				if !tx.outputs[0].stealth_address.starts_with("L2_STAKE_") {
					return Err("❌ FRAUDE : L'adresse de destination du Staking est invalide !".into());
				}

				if tx.outputs[0].amount != stake_amount {
					return Err("⛔ Rejet : Le montant staké ne correspond pas au montant verrouillé !".into());
				}
				
			}
			
			// Même règle que prepare_block_template (fonction unique)
			self.check_unstake_tx(&tx)?;
			
			if let TransactionType::L2BridgeLock { l2_target_name, .. } = &tx.tx_type {
				if tx.outputs.is_empty() {
					return Err("⛔ Rejet : Un L2BridgeLock doit contenir un output de verrouillage !".into());
				}

				let official_bridge_address = format!("BRIDGE_L2_{}", l2_target_name.to_uppercase());
				if tx.outputs[0].stealth_address != official_bridge_address {
					return Err(format!("⛔ Rejet : Les fonds doivent être envoyés au contrat L2 strict : {}", official_bridge_address));
				}

				let bridge_amount: u64 = tx.outputs[0].aes_vault.parse().unwrap_or(0);
				if bridge_amount == 0 {
					return Err("⛔ Rejet : Le montant du bridge est invalide ou nul !".into());
				}

				if tx.outputs[0].amount != bridge_amount {
					return Err("⛔ Rejet : Le montant bridge ne correspond pas !".into());
				}
				
				println!("🌉 [BRIDGE L2] {} Flames verrouillés publiquement pour le réseau {}", bridge_amount, l2_target_name);
			}
			
            if let TransactionType::L2Anchor { l2_name, l2_height, state_root, l2_total, .. } = &tx.tx_type {
                self.check_anchor_tx(tx, &mut block_anchored)?;
                println!("🔗 [INTEROPÉRABILITÉ] État '{}' #{} ancré par le Séquenceur VRF légitime ! (Root: {}, 1:1 = {} Flames)", l2_name, l2_height, state_root, l2_total);
            }

			total_block_fees += tx.fee;
		}

		if coinbase_count != 1 { 
			return Err("Un bloc doit contenir exactement une Coinbase.".to_string()); 
		}

		// LE VERDICT FINAL DE L'IMPRESSION MONÉTAIRE
        if total_coinbase_output > (expected_subsidy + total_block_fees) {
            return Err(format!("❌ FRAUDE : Inflation illégale dans la Coinbase ! Attendu: {}, Reçu: {}", 
                expected_subsidy + total_block_fees, total_coinbase_output));
        }

        for ki in block_key_images { self.spent_key_images.insert(ki); }
        
        let mut final_block = block;
        if final_block.header.target_hex.is_empty() {
            final_block.header.target_hex = format!("{:0>64}", self.target.to_str_radix(16));
        }
        
        let _ = self.push_block(&final_block);
        self.update_target();

        println!("✅ Bloc {} validé. Masse monétaire intègre.", current_height);
        Ok(())
	}
	
	// ====================================================================
    // LE TRIBUNAL CONSENSUS L2 (MicroBlocs)
    // ====================================================================
    pub fn validate_and_add_microblock(&mut self, micro_block: crate::block::MicroBlock) -> Result<(), String> {
        let l2_tree = self.db.open_tree("l2_blocks").map_err(|e| e.to_string())?;
        let key = micro_block.micro_index.to_be_bytes();
        
        // 0. ANTI-DOUBLON SILENCIEUX (Si on l'a déjà, on l'ignore)
        if l2_tree.contains_key(&key).unwrap_or(false) {
            return Ok(()); 
        }

        // 1. LE COUPERET DU POIDS L2 : 2 Mo Maximum !
        let mb_size = bincode::serialized_size(&micro_block).unwrap_or(0) as usize;
		println!("🏋️ [POIDS] Le poids du microbloc dans validate est de {} Ko.", mb_size/ 1_024);
        if mb_size > MAX_BLOCK_L2_SIZE_BYTES {
            return Err(format!("❌ FRAUDE L2 : Le MicroBloc dépasse la limite stricte de 2 Mo ({} Ko)", mb_size / 1024));
        }

        // 2. VÉRIFICATION DE LA SÉQUENCE STRICTE ET DE L'USAGE UNIQUE WOTS+
        if let Some(Ok((_, value))) = l2_tree.iter().rev().next() {
            if let Ok(last_mb) = bincode::deserialize::<crate::block::MicroBlock>(&value) {
                // Règle 2.A : Le micro_index doit suivre parfaitement
                if micro_block.micro_index != last_mb.micro_index + 1 {
                    return Err(format!("❌ FRAUDE L2 : Désynchronisation de l'index global (Attendu: {}, Reçu: {}) !", last_mb.micro_index + 1, micro_block.micro_index));
                }
                
                // Règle 2.B : Le key_index ne peut jamais être réutilisé (One-Time Signature)
                if micro_block.l1_parent_hash == last_mb.l1_parent_hash {
                    if micro_block.key_index != last_mb.key_index + 1 {
                        return Err(format!("❌ FRAUDE L2 : Réutilisation ou saut de clé WOTS+ détecté (Attendu: {}, Reçu: {}) !", last_mb.key_index + 1, micro_block.key_index));
                    }
                } else {
                    if micro_block.key_index != 0 {
                        return Err("❌ FRAUDE L2 : Le premier MicroBloc d'un nouveau Séquenceur doit utiliser le key_index 0 !".into());
                    }
                }
            }
        } else {
            // Tout premier MicroBloc absolu du réseau
            if micro_block.key_index != 0 {
                 return Err("❌ FRAUDE L2 : Le tout premier MicroBloc du réseau doit commencer à l'index de clé 0.".into());
            }
        }

        // 3. VÉRIFICATION DE L'ARBRE DE MERKLE (128 CLÉS OBLIGATOIRES)
        if micro_block.merkle_proof.len() != 128 {
            return Err(format!("❌ FRAUDE L2 : Le Séquenceur a fourni {} clés au lieu des 128 clés WOTS+ requises !", micro_block.merkle_proof.len()));
        }

        // 4. VÉRIFICATION DE L'ANCRAGE AU PARENT L1
        let mut parent_l1_block = None;
        for i in (0..=self.current_height).rev().take(10) {
            if let Some(b) = self.get_block_by_height(i) {
                if b.header.hash == micro_block.l1_parent_hash {
                    parent_l1_block = Some(b);
                    break;
                }
            }
        }
        let parent_block = parent_l1_block.ok_or("❌ L2 : Parent L1 introuvable ou trop vieux.")?;
        
        let mut calculated_root = micro_block.merkle_proof[0].clone();
        for i in 1..128 {
            let mut hasher = sha2::Sha512::new();
            hasher.update(calculated_root.as_bytes());
            hasher.update(micro_block.merkle_proof[i].as_bytes());
            calculated_root = hex::encode(hasher.finalize());
        }
        
        if calculated_root != parent_block.header.l2_root {
            return Err("❌ FRAUDE L2 : L'arbre de Merkle fourni a été falsifié (Ne correspond pas à la racine L1) !".into());
        }

        // Empêcher le crash "Index out of bounds"
        if micro_block.key_index >= 128 {
            return Err(format!("❌ FRAUDE L2 : key_index hors limite ({})", micro_block.key_index));
        }

        if micro_block.merkle_proof[micro_block.key_index as usize] != micro_block.sequencer_pubkey {
            return Err("❌ FRAUDE L2 : La clé publique du Séquenceur n'appartient pas à l'arbre validé !".into());
        }

        // 5. BLINDAGE DE L'USURPATION : La clé qui signe DOIT être la clé déclarée !
        let sig_pubkey_hex = hex::encode(&micro_block.sequencer_sig.public_key);
        if sig_pubkey_hex != micro_block.sequencer_pubkey {
            return Err("❌ FRAUDE L2 : La clé de la signature WOTS+ ne correspond pas à la clé Merkle déclarée (Usurpation) !".into());
        }

        // 6. SIGNATURE POST-QUANTIQUE WOTS+ DU MICROBLOC
        let mut tx_hasher = sha2::Sha512::new();
        for tx in &micro_block.transactions {
            tx_hasher.update(&tx.hash_data());
        }
        let txs_hash = hex::encode(tx_hasher.finalize());

        let mb_data = format!("{}{}{}{}{}", 
            micro_block.l1_parent_hash, 
            micro_block.micro_index, 
            micro_block.key_index, 
            micro_block.timestamp, 
            txs_hash 
        );

        let mut hasher = sha2::Sha512::new();
        hasher.update(mb_data.as_bytes());
        let mut hash_arr = [0u8; 64];
        hash_arr.copy_from_slice(&hasher.finalize());

        if !wots::Wots::verify(&micro_block.sequencer_sig, &hash_arr) {
            return Err("❌ FRAUDE L2 : Signature WOTS+ du MicroBloc invalide ou transactions altérées !".into());
        }

        // 7. STRUCTURE ET FRAIS DYNAMIQUES DES TXs INTERNES (2 Flames / Ko)
        if micro_block.transactions.is_empty() || micro_block.transactions[0].tx_type != TransactionType::MicroCoinbase {
            return Err("❌ FRAUDE L2 : La première transaction doit être la MicroCoinbase.".into());
        }

        let mut expected_fees = 0u64;
        let mut temp_spent = std::collections::HashSet::new();

        for tx in micro_block.transactions.iter().skip(1) {
            if !tx.is_valid() {
                return Err("❌ FRAUDE L2 : Transaction interne invalide (Maths ou Signature).".into());
            }
			
			// MARQUER L'UTXO COMME DÉPENSÉ
            for input in &tx.inputs {
                if self.spent_key_images.contains(&input.utxo_id) || temp_spent.contains(&input.utxo_id) {
                    return Err("❌ FRAUDE L2 : Double dépense UTXO détectée dans le MicroBloc !".into());
                }
                // EXISTENCE + MONTANT RÉEL (L1 ou L2) : pas de planche à billets via un input inventé
                match self.find_utxo(&input.utxo_id) {
                    None => return Err(format!("❌ FRAUDE L2 : UTXO fantôme ({})", input.utxo_id)),
                    Some(u) if u.amount != input.amount => return Err(format!("❌ FRAUDE L2 : montant d'input falsifié ({} déclaré, {} réel)", input.amount, u.amount)),
                    _ => {}
                }
                temp_spent.insert(input.utxo_id.clone());
            }
            self.check_ownership(tx)?;

            let is_pure_l2 = !tx.outputs.is_empty() && tx.outputs.iter().all(|out| out.stealth_address.starts_with("L2_WATT_"));
            if !is_pure_l2 {
                return Err("❌ FRAUDE L2 : Un MicroBloc ne peut contenir que des transactions L2_WATT_ pures.".into());
            }

            let tx_weight_bytes = bincode::serialized_size(tx).unwrap_or(0) as usize;
            let weight_kb = (tx_weight_bytes as f64 / 1024.0).ceil() as u64;
            let min_fee = std::cmp::max(100, weight_kb * 2); 

            if tx.fee < min_fee {
                return Err(format!("❌ FRAUDE L2 : Transaction sous-payée incluse par le Séquenceur (Frais: {}, Requis au poids: {}).", tx.fee, min_fee));
            }

            expected_fees += tx.fee;

            for ki in tx.one_time_keys() {
                if self.spent_key_images.contains(&ki) || temp_spent.contains(&ki) {
                    return Err("❌ FRAUDE L2 : Double dépense UTXO détectée dans le MicroBloc !".into());
                }
                temp_spent.insert(ki);
            }
        }

        // 8. MICRO-COINBASE : structure EXACTE, payée au mineur du bloc L1 parent (Pas de planche à billets !)
        //    L'adresse du mineur est scellée dans le PoW du parent : impossible à usurper.
        let miner_address = parent_block.transactions.get(0)
            .and_then(|tx| tx.outputs.get(0))
            .map(|out| out.stealth_address.replace("COINBASE_", ""))
            .unwrap_or_default();
        let lottery_tax = expected_fees / 100;
        let mut expected_outputs = vec![(format!("L2_WATT_PUB_{}", miner_address), expected_fees - lottery_tax)];
        if lottery_tax > 0 {
            expected_outputs.push(("LOTTERY_RESERVE".to_string(), lottery_tax));
        }

        let mc_outputs = &micro_block.transactions[0].outputs;
        if mc_outputs.len() != expected_outputs.len() {
            return Err(format!("❌ FRAUDE L2 : MicroCoinbase avec {} outputs au lieu de {} !", mc_outputs.len(), expected_outputs.len()));
        }
        for (out, (addr, amount)) in mc_outputs.iter().zip(&expected_outputs) {
            if &out.stealth_address != addr || out.amount != *amount || out.aes_vault != amount.to_string() {
                return Err(format!("❌ FRAUDE L2 : MicroCoinbase falsifiée (attendu {} Flames vers {}…) !", amount, addr.get(0..24).unwrap_or(addr)));
            }
        }

        // 9. SAUVEGARDE SLED DÉFINITIVE
        for ki in temp_spent {
            self.spent_key_images.insert(ki);
        }

        let value = bincode::serialize(&micro_block).unwrap();
        l2_tree.insert(&key, value).map_err(|e| e.to_string())?;
        self.db.flush().map_err(|e| e.to_string())?;

		println!("⚡ [L2 TRIBUNAL] MicroBloc #{} validé ! (Clé: {}/128, Taille: {} Ko, Frais légitimes: {} Flames)", 
			micro_block.micro_index, 
			micro_block.key_index + 1, 
			mb_size / 1024, 
			expected_fees);

        Ok(())
    }
    
    pub fn update_target(&mut self) {
        let current_len = self.current_height + 1; 
        if current_len < 2 { return; }

        let window_size = FENETRE_DIFFICULTY;
        
        let start_idx = if current_len > window_size as u64 { 
            current_len - window_size as u64 
        } else { 
            0 
        };
        
        let mut total_time = 0;
        let mut num_blocks = 0;
        
        for i in (start_idx + 1)..current_len {
            let prev = self.get_block_by_height(i - 1).unwrap();
            let curr = self.get_block_by_height(i).unwrap();
            let mut time_taken = curr.header.timestamp - prev.header.timestamp;
            
            if time_taken > (EXPECTED_BLOCK_TIME * 3) as i64 { time_taken = (EXPECTED_BLOCK_TIME * 3) as i64; }
            if time_taken <= 0 { time_taken = 1; } 
            
            total_time += time_taken as u64;
            num_blocks += 1;
        }
        
        if num_blocks == 0 { return; }
        let avg_time = total_time / num_blocks;

        let max_target = num_bigint::BigUint::from_bytes_be(&[0xFF; 32]);
        let dampening = 3; 
        let damped_time = (avg_time + (EXPECTED_BLOCK_TIME * (dampening - 1))) / dampening;
        
        self.target = &self.target * damped_time / EXPECTED_BLOCK_TIME;
        if self.target > max_target { self.target = max_target; }
    }
    
    pub fn recalculate_target_from_scratch(&mut self) {
        let max_target = num_bigint::BigUint::from_bytes_be(&[0xFF; 32]);
        let mut current_target = &max_target >> INITIAL_DIFFICULTY_SHIFT; 
        // MÊME fenêtre que update_target : un nœud redémarré calcule EXACTEMENT la cible d'un nœud resté allumé
        let window_size = FENETRE_DIFFICULTY as u64;
        
        for i in 2..=(self.current_height + 1) { 
            let start_idx = if i > window_size { i - window_size } else { 0 };
            let mut total_time = 0;
            let mut num_blocks = 0;
            
            for j in (start_idx + 1)..i {
                let prev = self.get_block_by_height(j - 1).unwrap();
                let curr = self.get_block_by_height(j).unwrap();
                let mut time_taken = curr.header.timestamp - prev.header.timestamp;
                if time_taken > (EXPECTED_BLOCK_TIME * 3) as i64 { time_taken = (EXPECTED_BLOCK_TIME * 3) as i64; }
                if time_taken <= 0 { time_taken = 1; } 
                total_time += time_taken as u64;
                num_blocks += 1;
            }
            
            if num_blocks > 0 {
                let avg_time = total_time / num_blocks;
                let dampening = 3; 
                let damped_time = (avg_time + (EXPECTED_BLOCK_TIME * (dampening - 1))) / dampening;
                current_target = &current_target * damped_time / EXPECTED_BLOCK_TIME;
                if current_target > max_target { current_target = max_target.clone(); }
            }
        }
        self.target = current_target;
    }
    
    pub fn calculate_total_work(chain_to_measure: &[Block]) -> (BigUint, bool) {
        let max_target = num_bigint::BigUint::from_bytes_be(&[0xFF; 32]);
        let mut current_target = &max_target >> INITIAL_DIFFICULTY_SHIFT;
        let mut total_work = num_bigint::BigUint::from(0u32);
        let window_size = FENETRE_DIFFICULTY;
        
        let mut is_pow_valid = true;

        for i in 0..chain_to_measure.len() {
            if i >= 2 {
                let start_idx = if i > window_size { i - window_size } else { 0 };
                let mut total_time = 0;
                let mut num_blocks = 0;
                
                for j in (start_idx + 1)..i {
                    let prev = &chain_to_measure[j - 1];
                    let curr = &chain_to_measure[j];
                    let mut time_taken = curr.header.timestamp - prev.header.timestamp;
                    if time_taken > (EXPECTED_BLOCK_TIME * 3) as i64 { time_taken = (EXPECTED_BLOCK_TIME * 3) as i64; }
                    if time_taken <= 0 { time_taken = 1; } 
                    total_time += time_taken as u64;
                    num_blocks += 1;
                }
                
                if num_blocks > 0 {
                    let avg_time = total_time / num_blocks;
                    let dampening = 3; 
                    let damped_time = (avg_time + (EXPECTED_BLOCK_TIME * (dampening - 1))) / dampening;
                    current_target = &current_target * damped_time / EXPECTED_BLOCK_TIME;
                    if current_target > max_target { current_target = max_target.clone(); }
                }
            }
            
            // VERIFICATION STRICTE DU POW (SAUF POUR LE GENESIS !)
            if chain_to_measure[i].header.index > 0 {
                let hash_val = num_bigint::BigUint::parse_bytes(chain_to_measure[i].header.hash.as_bytes(), 16).unwrap_or_else(|| max_target.clone());
                if hash_val > current_target {
                    is_pow_valid = false;
                }
            }

            total_work += &max_target / &current_target;
        }
        (total_work, is_pow_valid)
    }
	
	pub fn find_utxo(&self, utxo_id: &str) -> Option<TransactionOutput> {
        // 1. L1 : les blocs (y compris les sorties L2_WATT_ créées par un passage L1 → L2)
        for i in (0..=self.current_height).rev() {
            if let Some(block) = self.get_block_by_height(i) {
                for tx in &block.transactions {
                    for out in &tx.outputs {
                        if out.kyber_capsule == utxo_id {
                            return Some(out.clone());
                        }
                    }
                }
            }
        }
        // 2. L2 interne : les MicroBlocs (sorties créées sur le L2, monnaie rendue, MicroCoinbase)
        if let Ok(l2_tree) = self.db.open_tree("l2_blocks") {
            for item in l2_tree.iter().rev() {
                if let Ok((_, value)) = item {
                    if let Ok(mb) = bincode::deserialize::<crate::block::MicroBlock>(&value) {
                        for tx in &mb.transactions {
                            for out in &tx.outputs {
                                if out.kyber_capsule == utxo_id {
                                    return Some(out.clone());
                                }
                            }
                        }
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod l2_tests {
    use super::*;
    use crate::transaction::TransactionInput;
    use crate::l2tree::{L2Tree, TreeRoot};
    use crate::l2trace::{deposit_id, trace_root, trace_path, TraceBuilder, TraceRoot, EXIT_PREFIX};
    use crate::l2fraud::{judge, FraudProof, StepProof};

    fn tx(tx_type: TransactionType, inputs: Vec<TransactionInput>, outputs: Vec<TransactionOutput>) -> Transaction {
        Transaction { tx_type, inputs, outputs, fee: 0, wots_signature: None, public_key: String::new(), owners: vec![] }
    }

    fn stake(r: &str, capsule: &str) -> Transaction {
        tx(TransactionType::L2Stake { l2_name: "WNS".into(), sequencer_pubkey: r.into() }, vec![],
           vec![TransactionOutput { stealth_address: "L2_STAKE_cle".into(), kyber_capsule: capsule.into(), aes_vault: String::new(), amount: 1 }])
    }

    fn block(index: u64, transactions: Vec<Transaction>) -> Block {
        Block { header: BlockHeader { index, timestamp: 0, previous_hash: String::new(), hash: format!("h{}", index),
            nonce: 0, target_hex: String::new(), l2_root: String::new(), tx_root: String::new() }, transactions }
    }

    #[test]
    fn unstake_ne_retire_que_sa_caution() {
        let path = std::env::temp_dir().join(format!("wattcoin_l2_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();

        let (r1, r2) = (hex::encode([1u8; 32]), hex::encode([2u8; 32]));
        chain.push_block(&block(1, vec![stake(&r1, "caution_1"), stake(&r2, "caution_2")])).unwrap();
        assert_eq!(chain.active_sequencers("WNS"), vec![r1.clone(), r2.clone()]);
        assert!(chain.active_sequencers("AUTRE").is_empty());

        let unstake = tx(TransactionType::L2Unstake { l2_name: "WNS".into() },
            vec![TransactionInput { utxo_id: "caution_1".into(), amount: 1, source_height: 1, owner_otp: String::new(), owner: 0 }], vec![]);
        chain.push_block(&block(2, vec![unstake])).unwrap();
        assert_eq!(chain.active_sequencers("WNS"), vec![r2.clone()]); // R2 reste actif
        assert_eq!(chain.elected_sequencer("WNS"), Some(r2));

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    fn anchor(keys: &mut wots::HyperKeys, leaf: u64, l2_height: u64, prev_root: &str, state_root: &str, l1_height: u64, l2_total: u64,
              utxo_root: &TreeRoot, trace_root: &TraceRoot, withdrawals: Vec<TransactionOutput>) -> Transaction {
        let msg = crate::transaction::anchor_message("WNS", l2_height, prev_root, state_root, l1_height, l2_total, utxo_root, trace_root, &withdrawals);
        let sig = keys.sign(leaf, &msg, |_| false, |_| true).unwrap();
        let unpeg = withdrawals.len() as u16;
        tx(TransactionType::L2Anchor { l2_name: "WNS".into(), l2_height, prev_root: prev_root.into(), state_root: state_root.into(),
            l1_height, l2_total, utxo_root: utxo_root.clone(), trace_root: trace_root.clone(),
            sequencer_signature: serde_json::to_string(&sig).unwrap(), unpeg }, vec![], withdrawals)
    }

    #[test]
    fn ancrages_chaines_et_compteur_1_1() {
        let path = std::env::temp_dir().join(format!("wattcoin_anchor_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();

        // Un séquenceur staké + un dépôt de 5 Flames sur le pont du WNS, pour un utilisateur du L2
        let mut seq = wots::HyperKeys::new(&[9u8; 32], 0);
        let r = hex::encode(seq.root());
        let mut user = wots::HyperKeys::new(&[3u8; 32], 0);
        let user_addr = format!("kyberB64.{}", hex::encode(user.root()));
        let lock = tx(TransactionType::L2BridgeLock { l2_target_name: "WNS".into(), l2_receiver_pubkey: user_addr.clone() }, vec![],
            vec![TransactionOutput { stealth_address: "BRIDGE_L2_WNS".into(), kyber_capsule: "depot_1".into(), aes_vault: "5".into(), amount: 5 }]);
        chain.push_block(&block(1, vec![stake(&r, "caution_1"), lock])).unwrap();
        assert_eq!(chain.bridge_reserve("WNS", 1), 5);
        // Le L1 dicte la sortie du dépôt n°0 : à l'utilisateur, identifiant DEPOSIT_WNS_0, 5 Flames
        let depots = chain.l2_deposits("WNS", 1);
        assert_eq!(depots, vec![TransactionOutput { stealth_address: user_addr.clone(), kyber_capsule: deposit_id("WNS", 0), aes_vault: String::new(), amount: 5 }]);
        assert!(chain.l2_deposits("WNS", 0).is_empty() && chain.l2_deposits("AUTRE", 1).is_empty());

        // Maillon 1 : le dépôt entre dans l'arbre de l'argent, tel que le L1 le dicte
        let mut tree = L2Tree::new();
        let mut b = TraceBuilder::new(&mut tree, 0);
        b.deposit(depots[0].clone()).unwrap();
        let (u1, t1) = (b.steps.last().unwrap().root_after.clone(), trace_root(&b.steps));
        drop(b);

        let genesis = crate::transaction::L2_GENESIS_ROOT;
        let a1 = anchor(&mut seq, 0, 1, genesis, "etat_1", 1, 5, &u1, &t1, vec![]);
        assert!(chain.check_anchor_tx(&a1, &mut HashSet::new()).is_ok());

        let mut faux = a1.clone(); // le séquenceur gonfle son L2 : 6 ≠ réserve 5
        if let TransactionType::L2Anchor { l2_total, .. } = &mut faux.tx_type { *l2_total = 6; }
        assert!(chain.check_anchor_tx(&faux, &mut HashSet::new()).is_err());
        let mut faux = a1.clone(); // état modifié après signature
        if let TransactionType::L2Anchor { state_root, .. } = &mut faux.tx_type { *state_root = "etat_pirate".into(); }
        assert!(chain.check_anchor_tx(&faux, &mut HashSet::new()).is_err());
        let mut faux = a1.clone(); // dépôts "couverts" d'un bloc qui n'existe pas encore
        if let TransactionType::L2Anchor { l1_height, .. } = &mut faux.tx_type { *l1_height = 99; }
        assert!(chain.check_anchor_tx(&faux, &mut HashSet::new()).is_err());
        let mut gonfle = u1.clone(); gonfle.sum = 6; // arbre qui ne contient pas le total déclaré (même bien signé)
        let menteur = anchor(&mut seq, 2, 1, genesis, "etat_1", 1, 5, &gonfle, &t1, vec![]);
        assert!(chain.check_anchor_tx(&menteur, &mut HashSet::new()).is_err());
        let mut deja = HashSet::new(); // deux ancrages du même L2 dans un bloc
        assert!(chain.check_anchor_tx(&a1, &mut deja).is_ok());
        assert!(chain.check_anchor_tx(&a1, &mut deja).is_err());

        chain.push_block(&block(2, vec![a1.clone()])).unwrap();
        assert_eq!(chain.last_anchor("WNS"), (1, "etat_1".to_string(), 1, 5));
        assert_eq!(chain.last_utxo_root("WNS"), u1);
        assert!(chain.check_anchor_tx(&a1, &mut HashSet::new()).is_err()); // rejeu du même maillon

        // Maillon 2 : l'utilisateur retire 2 Flames vers le L1 (sortie EXIT_), garde 3 sur le L2
        let dest = format!("kyberB64.{}", hex::encode([4u8; 32]));
        let mut t = Transaction { tx_type: TransactionType::Standard,
            inputs: vec![TransactionInput { utxo_id: deposit_id("WNS", 0), amount: 5, source_height: 0, owner_otp: String::new(), owner: 0 }],
            outputs: vec![
                TransactionOutput { stealth_address: format!("{}{}", EXIT_PREFIX, dest), kyber_capsule: "sortie_l1".into(), aes_vault: String::new(), amount: 2 },
                TransactionOutput { stealth_address: user_addr.clone(), kyber_capsule: "monnaie".into(), aes_vault: String::new(), amount: 3 }],
            fee: 0, wots_signature: None, public_key: String::new(),
            owners: vec![crate::transaction::OwnerProof { root: hex::encode(user.root()), signature: None }] };
        let m = t.hash_data();
        t.owners[0].signature = Some(user.sign(0, &m, |_| false, |_| true).unwrap());
        let mut b = TraceBuilder::new(&mut tree, 1);
        b.tx(t).unwrap();
        let (u2, t2) = (b.steps.last().unwrap().root_after.clone(), trace_root(&b.steps));
        let steps2 = b.steps.clone();
        drop(b);
        assert_eq!(u2.sum, 3);

        let retrait = TransactionOutput { stealth_address: dest.clone(), kyber_capsule: crate::transaction::unpeg_capsule("WNS", 2, 0),
            aes_vault: "2".into(), amount: 2 };
        let a2 = anchor(&mut seq, 1, 2, "etat_1", "etat_2", 2, 3, &u2, &t2, vec![retrait]);
        assert!(chain.check_anchor_tx(&a2, &mut HashSet::new()).is_ok());

        let mut fourche = a2.clone(); // maillon 2 accroché à la mauvaise racine
        if let TransactionType::L2Anchor { prev_root, .. } = &mut fourche.tx_type { *prev_root = genesis.into(); }
        assert!(chain.check_anchor_tx(&fourche, &mut HashSet::new()).is_err());
        let mut faux = a2.clone(); // retrait non débité du L2 : 5 + 2 sortiraient d'une réserve de 5
        if let TransactionType::L2Anchor { l2_total, .. } = &mut faux.tx_type { *l2_total = 5; }
        assert!(chain.check_anchor_tx(&faux, &mut HashSet::new()).is_err());
        let mut faux = a2.clone(); // plus que la réserve
        faux.outputs[0].amount = 6; faux.outputs[0].aes_vault = "6".into();
        assert!(chain.check_anchor_tx(&faux, &mut HashSet::new()).is_err());
        let mut faux = a2.clone(); // R nu : output indépensable
        faux.outputs[0].stealth_address = hex::encode([4u8; 32]);
        assert!(chain.check_anchor_tx(&faux, &mut HashSet::new()).is_err());
        let mut faux = a2.clone(); // identifiant d'un autre maillon
        faux.outputs[0].kyber_capsule = crate::transaction::unpeg_capsule("WNS", 1, 0);
        assert!(chain.check_anchor_tx(&faux, &mut HashSet::new()).is_err());
        let mut faux = a2.clone(); // retrait détourné après signature
        faux.outputs[0].stealth_address = format!("kyberB64.{}", hex::encode([5u8; 32]));
        assert!(chain.check_anchor_tx(&faux, &mut HashSet::new()).is_err());

        // Gravé : la réserve tombe à 3, le retrait reste immature pendant UNPEG_DELAY_BLOCKS
        chain.push_block(&block(3, vec![a2.clone()])).unwrap();
        assert_eq!(chain.bridge_reserve("WNS", 3), 3);
        let id = crate::transaction::unpeg_capsule("WNS", 2, 0);
        assert!(chain.immature_utxos(4).contains(&id));
        assert!(!chain.immature_utxos(3 + UNPEG_DELAY_BLOCKS).contains(&id));

        // La vue du juge, lue dans la chaîne : l'ancrage honnête #2 ne peut être condamné sur aucun bord
        let (at, view) = chain.anchor_view("WNS", 2).unwrap();
        assert_eq!(at, 3);
        assert_eq!((view.prev_utxo_root.clone(), view.prev_deposits, view.deposit_count), (u1.clone(), 1, 1));
        assert_eq!(view.withdrawals.len(), 1);
        let deps = chain.l2_deposits("WNS", chain.current_height);
        let deposit_of = |k: u64| deps.get(k as usize).cloned();
        let sp = StepProof { step: steps2[0].clone(), path: trace_path(&steps2, 0) };
        for proof in [FraudProof::BadFirst { s: sp.clone() }, FraudProof::BadLast { s: sp.clone() }, FraudProof::BadExit { s: sp.clone(), j: 0 }] {
            assert!(judge(&view, &proof, &deposit_of).is_err());
        }
        let (_, v1) = chain.anchor_view("WNS", 1).unwrap();
        assert_eq!((v1.prev_utxo_root, v1.prev_deposits, v1.deposit_count), (L2Tree::new().root(), 0, 1));
        assert!(chain.anchor_view("WNS", 3).is_none() && chain.anchor_view("AUTRE", 1).is_none());

        // Maillon 3 : rien n'a bougé → trace vide et arbre inchangé : accepté
        let vide = trace_root(&[]);
        let a3 = anchor(&mut seq, 3, 3, "etat_2", "etat_3", 3, 3, &u2, &vide, vec![]);
        assert!(chain.check_anchor_tx(&a3, &mut HashSet::new()).is_ok());
        // Trace vide mais arbre modifié : rien à contester, donc refusé d'office
        let mut autre = u2.clone(); autre.next_index += 1;
        let a3_faux = anchor(&mut seq, 4, 3, "etat_2", "etat_3", 3, 3, &autre, &vide, vec![]);
        assert!(chain.check_anchor_tx(&a3_faux, &mut HashSet::new()).is_err());

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }
	
    #[test]
    fn difficulte_identique_apres_redemarrage() {
        let path = std::env::temp_dir().join(format!("wattcoin_target_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();

        // Temps de bloc irréguliers, sur plus de 17 blocs
        let mut ts = 1_791_472_320i64;
        for (i, dt) in [30i64, 400, 90, 5, 250, 120, 60, 700, 15, 180].iter().cycle().take(40).enumerate() {
            ts += dt;
            let mut b = block(i as u64 + 1, vec![]);
            b.header.timestamp = ts;
            chain.push_block(&b).unwrap();
            chain.update_target(); // un nœud qui tourne sans s'arrêter
        }
        let running = chain.target.clone();
        chain.recalculate_target_from_scratch(); // le même nœud après un redémarrage
        assert_eq!(chain.target, running);

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }
}