use crate::block::{Block, BlockHeader};
use crate::transaction::{Transaction, TransactionType, TransactionOutput};
use num_bigint::BigUint;
use std::collections::HashSet;
use crate::WattError;
use sha2::Digest;
// SLED : Import de la base de données
use sled::Db;

const FLAME: u64 = 1_000_000_000;
const MAX_BLOCK_SIZE_BYTES: usize = 32 * 1024 * 1024; // 32 Mo maximum par bloc !
const MAX_BLOCK_L2_SIZE_BYTES: usize = 2 * 1024 * 1024; // 2 Mo maximum par microbloc !
pub const MAX_BLOCK_L2_DATA_BYTES: usize = 32 * 1024 * 1024; // 32 Mo de données L2 (étapes des ancrages) par bloc, EN PLUS des 32 Mo du L1
const MATURITY_BLOCKS: u64 = 1; // 12 Prod
pub const UNPEG_DELAY_BLOCKS: u64 = 10; // 720 Prod (1 jour) : fenêtre de contestation des retraits L2 → L1
pub const MAX_TRACE_STEPS: u64 = 1 << 20; // étapes max dans un ancrage (borne la longueur des chemins de contestation)
pub const L2_FREEZE_BLOCKS: u64 = 30; // 5 040 Prod (7 jours) : sans ancrage valide pendant ce délai, le L2 est gelé à jamais (> UNPEG_DELAY_BLOCKS)
pub const L2_DATA_RETENTION_BLOCKS: u64 = 2 * UNPEG_DELAY_BLOCKS; // 1 440 en prod (2 jours) : au-delà, les étapes des ancrages sont élaguées
pub const FORCE_DELAY_BLOCKS: u64 = 15; // 720 Prod (1 jour) : délai du séquenceur pour satisfaire une inclusion forcée, sinon le L2 gèle
pub const MAX_FORCES_PER_BLOCK: usize = 64; // inclusions forcées par L2 et par bloc (un ancrage en liste au plus MAX_FORCED_PER_ANCHOR)
// 4b-2 : UNPEG ≤ FORCE_DELAY : un ancrage de référence annulé l'est AVANT l'échéance de ses forçages (jamais de gel puis dégel) ;
//        FORCE_DELAY < L2_FREEZE : le séquenceur ne peut pas attendre le gel ordinaire pour échapper à un forçage.
const _: () = assert!(UNPEG_DELAY_BLOCKS <= FORCE_DELAY_BLOCKS && FORCE_DELAY_BLOCKS < L2_FREEZE_BLOCKS);
const _: () = assert!(MAX_FORCES_PER_BLOCK <= crate::transaction::MAX_FORCED_PER_ANCHOR);
pub const DEPOSIT_DELAY_BLOCKS: u64 = 15; // 720 Prod (1 jour) : délai du séquenceur pour créditer un dépôt L1 → L2, sinon le L2 gèle
// 4c : DEPOSIT_DELAY < L2_FREEZE : un séquenceur qui fige l1_height ne peut pas attendre le gel ordinaire pour retenir un dépôt.
const _: () = assert!(DEPOSIT_DELAY_BLOCKS < L2_FREEZE_BLOCKS);
const EXPECTED_BLOCK_TIME: u64 = 120;    // 2 mins (120 s)
const INITIAL_REWARD: u64 = 15 * FLAME; // 15 Watts
const TAIL_EMISSION: u64 = 600_000_000; // 0.6 Watts
const EMISSION_DECAY_SHIFT: u32 = 18;   // Ajusté pour ~21 ans
const INITIAL_DIFFICULTY_SHIFT: u32 = 12;
pub const LOTTERY_TIME_BLOCK: u64 = 10; // 720 blocks pour un jour
pub const EPOCH_BLOCKS: u64 = 255;  // toutes les 8H30 (8,5 Heures = 255 blocks)
const MONTANT_STAKE: u64 = 100; // 10 000 Pour la prod (840 $)
const FENETRE_DIFFICULTY: usize = 720; // 720 Pour la prod (un jour)

/// 3c-4b-1 : RÉAJUSTEMENT DE LA DIFFICULTÉ, une seule définition (bloc suivant, redémarrage, travail d'une branche, synchro des en-têtes).
/// Cible du bloc i (i ≥ 2) = f(cible du bloc i−1, horodatages des blocs max(0, i−FENETRE_DIFFICULTY)..=i−1).
/// Chaque intervalle est borné à [1 s, 3 × EXPECTED_BLOCK_TIME], la moyenne est amortie (÷3), la cible ne dépasse jamais le maximum.
pub fn next_target(prev_target: &BigUint, window: &[i64]) -> BigUint {
    if window.len() < 2 { return prev_target.clone(); }
    let max_time = (EXPECTED_BLOCK_TIME * 3) as i64;
    let total_time: u64 = window.windows(2).map(|p| (p[1] - p[0]).clamp(1, max_time) as u64).sum();
    let avg_time = total_time / (window.len() as u64 - 1);
    let dampening = 3;
    let damped_time = (avg_time + EXPECTED_BLOCK_TIME * (dampening - 1)) / dampening;
    let max_target = BigUint::from_bytes_be(&[0xFF; 32]);
    (prev_target * damped_time / EXPECTED_BLOCK_TIME).min(max_target)
}

/// Dérive d'horloge tolérée : un en-tête daté de plus de 2 h dans le futur est refusé
pub const MAX_FUTURE_DRIFT: i64 = 7200;

/// Cible du genesis et du bloc 1 (avant tout réajustement)
pub fn initial_target() -> BigUint {
    BigUint::from_bytes_be(&[0xFF; 32]) >> INITIAL_DIFFICULTY_SHIFT
}

/// Travail d'UN bloc miné sous cette cible (même mesure que calculate_total_work)
pub fn block_work(target: &BigUint) -> BigUint {
    BigUint::from_bytes_be(&[0xFF; 32]) / target
}

/// 4a-3b : méta de l'état L2 tenu par le nœud : dernier ancrage définitif appliqué, son bloc, et l'état est-il sûr ?
/// ok = false : à récupérer (étapes manquées, arrêt brutal, réorganisation profonde) ; jamais de preuve tirée d'un état douteux.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct L2StateMeta {
    pub l2_height: u64,
    pub block_hash: String,
    pub ok: bool,
}

/// 3c-4b-2 : une entrée de l'index des en-têtes (arbre sled "headers", clé = hash) :
/// un en-tête VÉRIFIÉ et le travail cumulé de SA branche depuis le genesis. Un fait immuable : une réorganisation n'efface rien.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HeaderEntry {
    pub header: BlockHeader,
    pub work: Vec<u8>, // travail cumulé (BigUint, big-endian)
}

impl HeaderEntry {
    pub fn genesis(header: BlockHeader) -> Self {
        HeaderEntry { header, work: block_work(&initial_target()).to_bytes_be() }
    }
    pub fn work(&self) -> BigUint { BigUint::from_bytes_be(&self.work) }
    pub fn target(&self) -> Option<BigUint> { BigUint::parse_bytes(self.header.target_hex.as_bytes(), 16) }
}

/// 3c-4b-2 : VÉRIFICATION D'UN EN-TÊTE SEUL (sans son corps), contre son parent DÉJÀ vérifié.
/// Pure : ni base, ni réseau, ni RandomX imposé (testable avec une preuve de travail jouet).
///   `window` : horodatages des blocs max(0, i − FENETRE_DIFFICULTY)..=i − 1 de SA branche (le parent en dernier)
///   `pow`    : RandomX(pow_data) avec la graine de SA branche
/// Ok : l'entrée de l'index, travail cumulé compris. Err : en-tête invalide, le pair qui l'envoie ment.
/// Ce qui exige le corps (tx_root, coinbase, transactions) est jugé à la réception du bloc.
pub fn verify_header(h: &BlockHeader, parent: &HeaderEntry, window: &[i64], now: i64, pow: &dyn Fn(&BlockHeader) -> Vec<u8>) -> Result<HeaderEntry, String> {
    if h.index != parent.header.index + 1 || h.previous_hash != parent.header.hash {
        return Err("en-tête qui ne prolonge pas son parent".into());
    }
    if h.timestamp <= parent.header.timestamp { return Err("horodatage qui stagne ou recule".into()); }
    if h.timestamp > now + MAX_FUTURE_DRIFT { return Err("en-tête venu du futur".into()); }
    let parent_target = parent.target().ok_or("cible du parent illisible")?;
    let target = if h.index >= 2 { next_target(&parent_target, window) } else { initial_target() };
    if h.target_hex != crate::block::target_hex(&target) { return Err("target_hex ≠ cible du consensus".into()); }
    let hash = pow(h);
    if hex::encode(&hash) != h.hash { return Err("hash falsifié".into()); }
    if BigUint::from_bytes_be(&hash) > target { return Err("preuve de travail sous la difficulté".into()); }
    Ok(HeaderEntry { header: h.clone(), work: (parent.work() + block_work(&target)).to_bytes_be() })
}

/// 3c-4b-3a : en-têtes au plus par message Headers (≈ 2 000 × 2 Ko, loin des 65 Mo)
pub const MAX_HEADERS_PER_MSG: usize = 2_000;
/// En-têtes d'une branche gardés EN MÉMOIRE tant qu'elle n'est pas plus lourde que la nôtre (anti-spam : ≈ 14 jours de chaîne)
pub const MAX_PENDING_HEADERS: usize = 10_000;
/// 3c-4c : octets de blocs au plus par message Blocks (sous les 65 Mo d'un message ; un bloc seul, ≤ 64 Mo, passe toujours)
pub const MAX_BLOCKS_BATCH_BYTES: usize = 60 * 1024 * 1024;

/// 3c-4c : plan d'une bascule vers une branche dont les en-têtes sont DÉJÀ vérifiés (dans l'index)
pub struct BranchPlan {
    pub ancestor: u64,     // hauteur de l'ancêtre commun (sur NOTRE chaîne active)
    pub path: Vec<String>, // hashes de la branche, de ancestor + 1 jusqu'à sa tête
    pub switch: u64,       // première hauteur où la branche, pénalité comprise, pèse plus que notre chaîne
}

/// Hauteur du bloc dont le hash est la graine RandomX du bloc `height` (0 = le genesis). Une seule définition.
pub fn seed_height(height: u64) -> u64 {
    if height <= EPOCH_BLOCKS { return 0; }
    let epoch = (height - 1) / EPOCH_BLOCKS;
    (epoch * EPOCH_BLOCKS).saturating_sub(11)
}

/// Pénalité de réorganisation profonde : au-delà de 10 blocs remplacés, le travail de la branche est divisé par 2^(profondeur − 10).
/// Une seule définition (synchro des en-têtes et bascule vers une branche).
pub fn penalized_work(work: BigUint, reorg_depth: u64) -> BigUint {
    if reorg_depth > 10 { work >> std::cmp::min(reorg_depth - 10, 256) as u32 } else { work }
}

/// 3c-4b-3a : une branche d'en-têtes téléchargée auprès d'UN pair, vérifiée lot par lot.
/// Gardée en mémoire (`pending`) tant qu'elle n'est pas plus lourde que notre chaîne : jamais de disque pour une branche perdante.
pub struct HeaderSync {
    pub ancestor: u64,                              // hauteur de l'ancêtre commun (sur NOTRE chaîne active)
    pub tip: HeaderEntry,                           // dernier en-tête vérifié (au départ : l'ancêtre)
    context: std::collections::VecDeque<BlockHeader>, // ≤ FENETRE_DIFFICULTY derniers en-têtes de la branche, `tip` en dernier
    pub pending: Vec<HeaderEntry>,                  // vérifiés au-dessus de l'ancêtre, pas encore sur le disque
}

impl HeaderSync {
    /// Vérifie un lot qui prolonge la branche. Err : un en-tête invalide (le pair ment) ; rien du lot n'est gardé.
    /// `pow(graine, en-tête)` : RandomX avec la graine donnée.
    pub fn extend(&mut self, headers: &[BlockHeader], genesis_hash: &str, now: i64, pow: &dyn Fn(&str, &BlockHeader) -> Vec<u8>) -> Result<(), String> {
        let (mut tip, mut ctx) = (self.tip.clone(), self.context.clone());
        let mut verified = Vec::with_capacity(headers.len());
        for h in headers {
            let window: Vec<i64> = ctx.iter().map(|c| c.timestamp).collect();
            let s = seed_height(h.index);
            let seed = if s == 0 { genesis_hash.to_string() } else {
                ctx.iter().find(|c| c.index == s).map(|c| c.hash.clone()).ok_or("graine de la branche introuvable")?
            };
            let e = verify_header(h, &tip, &window, now, &|x| pow(&seed, x))?;
            ctx.push_back(h.clone());
            if ctx.len() > FENETRE_DIFFICULTY { ctx.pop_front(); }
            tip = e.clone();
            verified.push(e);
        }
        self.tip = tip;
        self.context = ctx;
        self.pending.extend(verified);
        Ok(())
    }
}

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
            blockchain.rebuild_header_index_if_missing(); // 3c-4b-2 : base d'avant l'index
            blockchain.sync_l2_journal();                 // I-1 : le journal L2 rattrape la chaîne (AVANT toute bascule qui le modifie)
            blockchain.recover_interrupted_switch();      // 3c-4c : bascule coupée par un arrêt brutal ?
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
		for (_, tx) in self.htlc_journal(hash) { // I-H : les TX HTLC de CE hash, dans l'ordre de la chaîne (avant : tous les blocs relus)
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
	
	// Cautions actives d'un L2 : UTXO L2_STAKE_ → (racine R du séquenceur, montant).
	// Une caution sort quand elle est dépensée : par SON unstake, ou saisie par une contestation prouvée.
	pub fn active_stakes(&self, l2_name: &str) -> std::collections::HashMap<String, (String, u64)> {
		let mut stakes = std::collections::HashMap::new();
		for (_, past_tx) in self.l2_journal(l2_name) { // I-5 : les TX de CE L2, dans l'ordre de la chaîne
			match &past_tx.tx_type {
				TransactionType::L2Stake { l2_name: name, sequencer_pubkey } if name == l2_name => {
					if let Some(o) = past_tx.outputs.iter().find(|o| o.stealth_address.starts_with("L2_STAKE_")) {
						stakes.insert(o.kyber_capsule.clone(), (sequencer_pubkey.clone(), o.amount));
					}
				}
				TransactionType::L2Unstake { l2_name: name } | TransactionType::L2Challenge { l2_name: name, .. } if name == l2_name => {
					for input in &past_tx.inputs { stakes.remove(&input.utxo_id); }
				}
				_ => {}
			}
		}
		stakes
	}

	// Séquenceurs actifs d'un L2 : une caution active = une racine R éligible.
	pub fn active_sequencers(&self, l2_name: &str) -> Vec<String> {
		let mut roots: Vec<String> = self.active_stakes(l2_name).into_values().map(|(r, _)| r).collect();
		roots.sort();
		roots.dedup();
		roots
	}

	// Racine R du séquenceur qui a SIGNÉ l'ancrage #l2_height : sa signature est vérifiée contre chaque R
	// ayant un jour cautionné ce L2 (déterministe, ne dépend pas du VRF du moment).
	pub fn anchor_signer(&self, l2_name: &str, l2_height: u64) -> Option<String> {
		let (mut roots, mut found) = (Vec::new(), None);
		for (_, tx) in self.l2_journal(l2_name) { // I-2 : les TX de CE L2, dans l'ordre de la chaîne
			match &tx.tx_type {
				TransactionType::L2Stake { l2_name: n, sequencer_pubkey } if n == l2_name => roots.push(sequencer_pubkey.clone()),
				TransactionType::L2Anchor { l2_name: n, l2_height: h, prev_root, state_root, l1_height, l2_total, utxo_root, trace_root, sequencer_signature, unpeg, forced, .. }
					if n == l2_name && *h == l2_height => {
					let withdrawals = &tx.outputs[..(*unpeg as usize).min(tx.outputs.len())];
					let msg = crate::transaction::anchor_message(n, *h, prev_root, state_root, *l1_height, *l2_total, utxo_root, trace_root, withdrawals, forced);
					found = Some((msg, sequencer_signature.clone()));
				}
				_ => {}
			}
		}
		let (msg, sig) = found?;
		let sig: wots::HyperSignature = serde_json::from_str(&sig).ok()?;
		roots.into_iter().find(|r| crate::transaction::decode32(r).map_or(false, |root| sig.verify(&msg, &root)))
	}

	// Bloc du DERNIER ancrage de ce L2 signé par la racine R (None : R n'a jamais ancré ce L2)
	pub fn last_anchor_block_by(&self, l2_name: &str, root: &[u8; 32]) -> Option<u64> {
		let mut last = None;
		for (i, tx) in self.l2_journal(l2_name) { // I-2 : i = hauteur du bloc de la TX
			if let TransactionType::L2Anchor { l2_name: n, l2_height, prev_root, state_root, l1_height, l2_total, utxo_root, trace_root, sequencer_signature, unpeg, forced, .. } = &tx.tx_type {
				if n != l2_name { continue; }
				let withdrawals = &tx.outputs[..(*unpeg as usize).min(tx.outputs.len())];
				let msg = crate::transaction::anchor_message(n, *l2_height, prev_root, state_root, *l1_height, *l2_total, utxo_root, trace_root, withdrawals, forced);
				let signed = serde_json::from_str::<wots::HyperSignature>(sequencer_signature).map_or(false, |sig| sig.verify(&msg, root));
				if signed { last = Some(i); }
			}
		}
		last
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

	// Dernier ancrage VALIDE d'un L2 (les ancrages annulés n'ont jamais existé) : (l2_height, state_root, l1_height, l2_total).
	// Aucun ancrage : (0, L2_GENESIS_ROOT, 0, 0)
	pub fn last_anchor(&self, l2_name: &str) -> (u64, String, u64, u64) {
		let voided = self.voided_anchors(l2_name);
		for (_, tx) in self.l2_journal(l2_name).iter().rev() { // I-2 : du plus récent au plus ancien
			if let TransactionType::L2Anchor { l2_name: name, l2_height, state_root, l1_height, l2_total, .. } = &tx.tx_type {
				if name == l2_name && !voided.contains(l2_height) { return (*l2_height, state_root.clone(), *l1_height, *l2_total); }
			}
		}
		(0, crate::transaction::L2_GENESIS_ROOT.to_string(), 0, 0)
	}

	// Racine de l'ARGENT du dernier ancrage VALIDE d'un L2 (arbre vide avant le premier ancrage)
	pub fn last_utxo_root(&self, l2_name: &str) -> crate::l2tree::TreeRoot {
		let voided = self.voided_anchors(l2_name);
		for (_, tx) in self.l2_journal(l2_name).iter().rev() { // I-2 : du plus récent au plus ancien
			if let TransactionType::L2Anchor { l2_name: name, l2_height, utxo_root, .. } = &tx.tx_type {
				if name == l2_name && !voided.contains(l2_height) { return utxo_root.clone(); }
			}
		}
		crate::l2tree::L2Tree::new().root()
	}

	// Numéro du prochain ancrage d'un L2 : le plus haut JAMAIS gravé + 1. Un numéro annulé ne resservira pas :
	// (L2, numéro) désigne un seul ancrage, et ses identifiants UNPEG_ restent uniques.
	pub fn next_anchor_height(&self, l2_name: &str) -> u64 {
		let mut max = 0;
		for (_, tx) in self.l2_journal(l2_name) { // I-2 : les TX de CE L2
			if let TransactionType::L2Anchor { l2_name: name, l2_height, .. } = &tx.tx_type {
				if name == l2_name { max = max.max(*l2_height); }
			}
		}
		max + 1
	}

	// Réserve du pont d'un L2 = dépôts L2BridgeLock jusqu'au bloc L1 `up_to` inclus − TOUS les retraits déjà payés
	pub fn bridge_reserve(&self, l2_name: &str, up_to: u64) -> u64 {
		let official_bridge_address = format!("BRIDGE_L2_{}", l2_name);
		let voided = self.voided_anchors(l2_name); // retraits annulés : jamais payés, l'argent reste au pont
		let (mut deposits, mut withdrawn) = (0u64, 0u64);
		for (i, tx) in self.l2_journal(l2_name) { // I-3 : i = hauteur du bloc de la TX
			match &tx.tx_type {
				TransactionType::L2BridgeLock { l2_target_name, .. } if l2_target_name == l2_name && i <= up_to => {
					if let Some(o) = tx.outputs.first() {
						if o.stealth_address == official_bridge_address { deposits = deposits.saturating_add(o.amount); }
					}
				}
				TransactionType::L2Anchor { l2_name: name, l2_height, unpeg, .. } if name == l2_name && !voided.contains(l2_height) => {
					for o in tx.outputs.iter().take(*unpeg as usize) { withdrawn = withdrawn.saturating_add(o.amount); }
				}
				// 4a-2 : une sortie de secours paie sa sortie ET ses frais avec la réserve du pont
				TransactionType::L2Exit { l2_name: name, .. } if name == l2_name => {
					withdrawn = withdrawn.saturating_add(tx.outputs.iter().fold(tx.fee, |acc, o| acc.saturating_add(o.amount)));
				}
				_ => {}
			}
		}
		deposits.saturating_sub(withdrawn)
	}

	// Les dépôts L1 → L2 d'un L2 jusqu'au bloc `up_to` inclus, dans l'ordre de la chaîne (bloc, puis position) :
	// le k-ième est LA sortie que le séquenceur doit créer par l'étape Deposit{k}. Même filtre que bridge_reserve.
	pub fn l2_deposits(&self, l2_name: &str, up_to: u64) -> Vec<TransactionOutput> {
		let official_bridge_address = format!("BRIDGE_L2_{}", l2_name);
		let mut deposits = Vec::new();
		for (_, tx) in self.l2_journal(l2_name).into_iter().take_while(|(i, _)| *i <= up_to) { // I-3 : jusqu'au bloc up_to inclus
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
		deposits
	}

	// Ce que la chaîne sait de l'ancrage #l2_height d'un L2, pour le juge des contestations,
	// avec la hauteur du bloc L1 qui le contient. None : cet ancrage n'existe pas.
	pub fn anchor_view(&self, l2_name: &str, l2_height: u64) -> Option<(u64, crate::l2fraud::AnchorView)> {
		let voided = self.voided_anchors(l2_name);
		let mut prev: Option<(crate::l2tree::TreeRoot, u64)> = None; // (utxo_root, l1_height) du dernier ancrage VALIDE en dessous
		for (i, tx) in self.l2_journal(l2_name) { // I-2 : i = hauteur du bloc de la TX
			let TransactionType::L2Anchor { l2_name: name, l2_height: h, l1_height, utxo_root, trace_root, unpeg, .. } = &tx.tx_type else { continue };
			if name != l2_name { continue; }
			if *h < l2_height {
				if !voided.contains(h) { prev = Some((utxo_root.clone(), *l1_height)); }
				continue;
			}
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
		None
	}

		// Ancrages d'un L2 annulés : celui qu'une contestation a condamné ET tous ceux déjà construits par-dessus.
	// Seules des contestations PROUVÉES entrent dans la chaîne : leur présence suffit.
	pub fn voided_anchors(&self, l2_name: &str) -> HashSet<u64> {
		self.voided_in(l2_name).into_keys().collect() // I-2 : lu dans le journal de CE L2 seulement
	}

	// Tous les ancrages annulés, tous L2 confondus : (L2, numéro) → identifiants de ses retraits UNPEG_.
	// Les ancrages d'un bloc sont comptés AVANT ses contestations : validés sans elles, ils prolongent l'ancrage condamné.
	fn voided(&self) -> std::collections::HashMap<(String, u64), Vec<String>> {
		// I-2 : une contestation n'annule que des ancrages de SON L2 : chaque L2 se juge dans son propre journal
		let mut voided = std::collections::HashMap::new();
		for name in self.l2_names() {
			for (h, ids) in self.voided_in(&name) { voided.insert((name.clone(), h), ids); }
		}
		voided
	}

	// I-2 : les ancrages annulés d'UN L2 (numéro → identifiants de ses retraits UNPEG_), même règle qu'avant,
	// lue dans son journal : les TX d'un même bloc s'y suivent, ses ancrages sont comptés AVANT ses contestations.
	fn voided_in(&self, l2_name: &str) -> std::collections::HashMap<u64, Vec<String>> {
		let journal = self.l2_journal(l2_name);
		let mut seen: Vec<((String, u64), Vec<String>)> = Vec::new();
		let mut voided = std::collections::HashMap::new();
		let mut start = 0;
		while start < journal.len() {
			let i = journal[start].0;
			let end = start + journal[start..].iter().take_while(|(h, _)| *h == i).count(); // les TX du bloc i
			for (_, tx) in &journal[start..end] {
				if let TransactionType::L2Anchor { l2_name, l2_height, unpeg, .. } = &tx.tx_type {
					let ids = tx.outputs.iter().take(*unpeg as usize).map(|o| o.kyber_capsule.clone()).collect();
					seen.push(((l2_name.clone(), *l2_height), ids));
				}
			}
			for (_, tx) in &journal[start..end] {
				if let TransactionType::L2Challenge { l2_name, l2_height, .. } = &tx.tx_type {
					for (key, ids) in &seen {
						if &key.0 == l2_name && key.1 >= *l2_height { voided.insert(key.1, ids.clone()); }
					}
				}
			}
			start = end;
		}
		voided
	}

	// 4a-1 : GEL D'UN L2, DÉFINITIF. Sans ancrage VALIDE depuis L2_FREEZE_BLOCKS blocs (depuis son premier dépôt s'il n'a jamais
	// été ancré), le L2 est gelé : plus aucun ancrage ni dépôt, ses fonds ne sortent plus que par la sortie de secours.
	// Définitif : un séquenceur qui reviendrait ancrer après des sorties ferait sortir deux fois le même argent.
	// L2_FREEZE_BLOCKS > UNPEG_DELAY_BLOCKS : au gel, le dernier ancrage n'est plus contestable, son état est final.
	pub fn l2_frozen(&self, l2_name: &str, next_height: u64) -> bool {
		let voided = self.voided_anchors(l2_name);
		let bridge = format!("BRIDGE_L2_{}", l2_name);
		let (mut last_anchor, mut first_deposit) = (None, None);
		let (mut covered_l1, mut deposits_at) = (None, Vec::new()); // 4c : l1_height du dernier ancrage VALIDE, blocs des dépôts
		for (i, tx) in self.l2_journal(l2_name) { // I-4 : i = hauteur du bloc de la TX
			match &tx.tx_type {
				TransactionType::L2Anchor { l2_name: n, l2_height, l1_height, .. } if n == l2_name && !voided.contains(l2_height) => {
					last_anchor = Some(i);
					covered_l1 = Some(*l1_height);
				}
				TransactionType::L2BridgeLock { l2_target_name, .. } if l2_target_name == l2_name
					&& tx.outputs.first().map_or(false, |o| o.stealth_address == bridge) => {
					if first_deposit.is_none() { first_deposit = Some(i); }
					deposits_at.push(i);
				}
				_ => {}
			}
		}
		let silent = last_anchor.or(first_deposit).map_or(false, |since| next_height >= since + L2_FREEZE_BLOCKS);
		// 4c : le plus ancien dépôt que le dernier ancrage VALIDE ne couvre pas (gravé après son l1_height) doit être crédité
		//      par un ancrage d'un bloc ≤ d + DEPOSIT_DELAY_BLOCKS : un séquenceur qui fige l1_height fait geler son L2.
		let deposit_due = deposits_at.into_iter().find(|d| covered_l1.map_or(true, |l1| *d > l1))
			.map_or(false, |d| next_height > d + DEPOSIT_DELAY_BLOCKS);
		// 4b-2 : une inclusion forcée gravée au bloc f doit être satisfaite par un ancrage valide d'un bloc ≤ f + FORCE_DELAY_BLOCKS
		silent || deposit_due || self.pending_forces(l2_name).iter().any(|(at, _, _)| next_height > at + FORCE_DELAY_BLOCKS)
	}

	// 4b-2 : les inclusions forcées d'un L2 encore EN ATTENTE : gravées, leur ancrage de référence non annulé (sinon leurs
	// preuves visaient un faux état : le forçage tombe), et listées par AUCUN ancrage valide.
	// (bloc du forçage, hash hex de la TX L2 forcée, identifiants de ses entrées)
	pub fn pending_forces(&self, l2_name: &str) -> Vec<(u64, String, Vec<String>)> {
		let voided = self.voided_anchors(l2_name);
		let (mut forces, mut satisfied) = (Vec::new(), HashSet::new());
		for (i, tx) in self.l2_journal(l2_name) { // I-4 : i = hauteur du bloc de la TX
			match &tx.tx_type {
				TransactionType::L2Anchor { l2_name: n, l2_height, forced, .. } if n == l2_name && !voided.contains(l2_height) => {
					satisfied.extend(forced.iter().cloned());
				}
				TransactionType::L2ForceTx { l2_name: n, l2_height, tx: inner, .. } if n == l2_name && !voided.contains(l2_height) => {
					if let Ok(t) = bincode::deserialize::<Transaction>(inner) {
						forces.push((i, hex::encode(t.hash_data()), t.inputs.iter().map(|x| x.utxo_id.clone()).collect()));
					}
				}
				_ => {}
			}
		}
		forces.retain(|(_, h, _)| !satisfied.contains(h));
		forces
	}

	// 4b-2 : règle INCLUSION FORCÉE unique (validate, prepare, la mempool et la purge). Recevable seulement si :
	//   - le L2 n'est pas gelé (gelé : ses fonds sortent par la sortie de secours)
	//   - aucun ancrage de ce L2 dans le même bloc, et au plus MAX_FORCES_PER_BLOCK forçages de ce L2 par bloc
	//   - 4b-3a : chaque entrée est prouvée dans l'utxo_root d'un ancrage VALIDE #l2_height (le wallet vise le dernier ancrage
	//     DÉFINITIF : stable, un séquenceur qui ancre à chaque bloc ne rend plus ses preuves caduques), et AUCUN ancrage valide
	//     postérieur ne l'a dépensée (lu dans leurs étapes publiées) : l'argent existe ENCORE (montant et propriétaire : is_valid).
	//     Le séquenceur peut donc TOUJOURS l'inclure (identifiants imposés FORCE_…).
	// Une seule fois par TX L2 : le marqueur L2FORCE_ passe par one_time_keys (spent_key_images, bloc, mempool).
	// `l2_in_block` : le même ensemble que check_anchor_tx / check_unstake_tx (un forçage y entre sous "FORCE:<L2>:<n>").
	pub fn check_force_tx(&self, tx: &Transaction, next_height: u64, l2_in_block: &mut HashSet<String>) -> Result<(), String> {
		self.check_force(tx, next_height, l2_in_block, true)
	}

	// `with_data = false` : UNIQUEMENT pour un forçage enterré sous L2_DATA_RETENTION_BLOCKS blocs de preuve de travail déjà
	// vérifiée (synchronisation d'un vieux bloc) : les étapes des ancrages postérieurs à #l2_height sont élaguées, le réseau a jugé.
	fn check_force(&self, tx: &Transaction, next_height: u64, l2_in_block: &mut HashSet<String>, with_data: bool) -> Result<(), String> {
		let TransactionType::L2ForceTx { l2_name, l2_height, proofs, .. } = &tx.tx_type else { return Ok(()) };
		if self.l2_frozen(l2_name, next_height) {
			return Err(format!("❌ INCLUSION FORCÉE : '{}' est gelé : ses fonds sortent par la sortie de secours.", l2_name));
		}
		if l2_in_block.contains(l2_name) {
			return Err(format!("❌ INCLUSION FORCÉE : '{}' est déjà ancré (ou unstaké) dans ce bloc : au bloc suivant.", l2_name));
		}
		let n = (0..MAX_FORCES_PER_BLOCK).take_while(|i| l2_in_block.contains(&format!("FORCE:{}:{}", l2_name, i))).count();
		if n >= MAX_FORCES_PER_BLOCK {
			return Err(format!("❌ INCLUSION FORCÉE : déjà {} forçages de '{}' dans ce bloc : au bloc suivant.", MAX_FORCES_PER_BLOCK, l2_name));
		}
		// L'ancrage visé (valide), et les entrées dépensées par les ancrages valides qui l'ont suivi
		let voided = self.voided_anchors(l2_name);
		let (mut root, mut spent_after) = (None, HashSet::new());
		for (i, t) in self.l2_journal(l2_name) { // I-4 : i = hauteur du bloc de la TX
			let TransactionType::L2Anchor { l2_name: n, l2_height: h, utxo_root, trace_root, .. } = &t.tx_type else { continue };
			if n != l2_name || voided.contains(h) { continue; }
			if h == l2_height { root = Some(utxo_root.clone()); }
			if *h <= *l2_height || !with_data { continue; }
			let elague = || format!("❌ INCLUSION FORCÉE : les étapes de '{}' #{} sont élaguées : visez un ancrage plus récent.", l2_name, h);
			// I-4 : le journal ne garde pas les étapes : on les relit dans LE bloc de cet ancrage (un seul ancrage par L2 et par bloc).
			//       Bloc élagué ou absent : étapes vides, même refus qu'avant.
			let steps = self.get_block_by_height(i).and_then(|b| b.transactions.into_iter().find_map(|bt| match bt.tx_type {
				TransactionType::L2Anchor { l2_name: bn, l2_height: bh, steps, .. } if bn == *l2_name && bh == *h => Some(steps),
				_ => None,
			})).unwrap_or_default();
			let published: Vec<crate::l2trace::Step> = if trace_root.len == 0 { Vec::new() } else {
				bincode::deserialize(&steps).map_err(|_| elague())?
			};
			if published.len() as u64 != trace_root.len { return Err(elague()); }
			for s in &published {
				if let crate::l2trace::StepKind::Tx(st) = &s.kind { spent_after.extend(st.inputs.iter().map(|x| x.utxo_id.clone())); }
			}
		}
		let root = root.ok_or_else(|| format!("❌ INCLUSION FORCÉE : aucun ancrage valide '{}' #{}.", l2_name, l2_height))?;
		for (leaf, path) in proofs {
			if !crate::l2tree::verify_member(&root, leaf, path) {
				return Err(format!("❌ INCLUSION FORCÉE : l'entrée {} n'est pas dans l'état de '{}' #{}.", leaf.id(), l2_name, l2_height));
			}
			if spent_after.contains(leaf.id()) {
				return Err(format!("❌ INCLUSION FORCÉE : l'entrée {} a déjà été dépensée par un ancrage postérieur à '{}' #{}.", leaf.id(), l2_name, l2_height));
			}
		}
		l2_in_block.insert(format!("FORCE:{}:{}", l2_name, n)); // seulement si tout est OK
		Ok(())
	}

	// 4a-1 : règle DÉPÔT unique (validate, prepare, la mempool et la purge) : jamais de dépôt vers un L2 gelé
	pub fn check_deposit_tx(&self, tx: &Transaction, next_height: u64) -> Result<(), String> {
		let TransactionType::L2BridgeLock { l2_target_name, .. } = &tx.tx_type else { return Ok(()) };
		if self.l2_frozen(l2_target_name, next_height) {
			return Err(format!("❌ DÉPÔT : '{}' est gelé, il n'accepte plus aucun dépôt.", l2_target_name));
		}
		Ok(())
	}

	// 4a-2 : règle SORTIE DE SECOURS unique (validate, prepare, la mempool et la purge).
	// Recevable seulement si le L2 est GELÉ (son dernier état est final, plus rien ne bouge), pour :
	//   - une sortie de l'arbre final : feuille + chemin dans le utxo_root du dernier ancrage valide
	//   - un dépôt en attente : fait après la hauteur L1 couverte par ce dernier ancrage (jamais entré dans le L2)
	// La sortie appartient au signataire (can_spend, même règle que partout) et paie EXACTEMENT l'unique sortie + les frais.
	// Une seule fois par sortie : le marqueur L2EXIT_ passe par one_time_keys (spent_key_images, bloc, mempool).
	pub fn check_exit_tx(&self, tx: &Transaction, next_height: u64) -> Result<(), String> {
		let TransactionType::L2Exit { l2_name, proof, deposit, owner_otp } = &tx.tx_type else { return Ok(()) };
		if !self.l2_frozen(l2_name, next_height) {
			return Err(format!("❌ SORTIE DE SECOURS : '{}' n'est pas gelé, ses retraits passent par son séquenceur.", l2_name));
		}
		let exited = match proof {
			Some((leaf, path)) => {
				if !crate::l2tree::verify_member(&self.last_utxo_root(l2_name), leaf, path) {
					return Err(format!("❌ SORTIE DE SECOURS : la sortie {} n'est pas dans l'état final de '{}'.", leaf.id(), l2_name));
				}
				leaf.output.clone()
			}
			None => {
				let (_, _, last_l1, _) = self.last_anchor(l2_name);
				let covered = self.l2_deposits(l2_name, last_l1).len() as u64;
				if *deposit < covered {
					return Err(format!("❌ SORTIE DE SECOURS : le dépôt #{} est entré dans '{}' : prouvez sa feuille.", deposit, l2_name));
				}
				self.l2_deposits(l2_name, self.current_height).get(*deposit as usize).cloned()
					.ok_or_else(|| format!("❌ SORTIE DE SECOURS : aucun dépôt #{} vers '{}'.", deposit, l2_name))?
			}
		};
		let owner = tx.owners.first().ok_or("❌ SORTIE DE SECOURS : preuve de propriété absente.")?;
		if !crate::transaction::can_spend(&exited, &owner.root, owner_otp) {
			return Err(format!("❌ SORTIE DE SECOURS : la sortie {} n'appartient pas au signataire.", exited.kyber_capsule));
		}
		if tx.outputs.first().and_then(|o| o.amount.checked_add(tx.fee)) != Some(exited.amount) {
			return Err(format!("❌ SORTIE DE SECOURS : sortie + frais doivent valoir exactement {} Flames.", exited.amount));
		}
		let reserve = self.bridge_reserve(l2_name, self.current_height);
		if exited.amount > reserve {
			return Err(format!("❌ SORTIE DE SECOURS : {} Flames demandés, la réserve de '{}' n'en a que {}.", exited.amount, l2_name, reserve));
		}
		Ok(())
	}

	// Règle CONTESTATION unique : utilisée par validate, prepare, la mempool et la purge.
	// Une révélation n'est recevable que si :
	//   1. son engagement (preuve + dénonciateur) est DÉJÀ gravé : personne n'a pu la recopier
	//   2. l'ancrage visé existe et n'est pas déjà annulé
	//   3. sa fenêtre est ouverte : ses retraits sont encore immatures
	//   4. le juge, avec ce que SA chaîne sait de l'ancrage, déclare la fraude prouvée
	// `next_height` : hauteur du bloc qui contiendra la révélation.
	pub fn check_challenge_tx(&self, tx: &Transaction, next_height: u64, challenged_in_block: &mut HashSet<(String, u64)>) -> Result<(), String> {
		let TransactionType::L2Challenge { l2_name, l2_height, proof, reporter } = &tx.tx_type else { return Ok(()) };
		let key = (l2_name.clone(), *l2_height);
		if challenged_in_block.contains(&key) {
			return Err(format!("❌ CONTESTATION : l'ancrage '{}' #{} est déjà contesté dans ce bloc.", l2_name, l2_height));
		}
		let proof: crate::l2fraud::FraudProof = bincode::deserialize(proof).map_err(|_| "❌ CONTESTATION : preuve illisible.")?;

		// 1. L'engagement est gravé AVANT la révélation
		let c = crate::l2fraud::commitment(&proof, reporter);
		let committed = self.l2_committed(&c); // I-6 : lu directement dans le journal ('~' ‖ engagement), sans relire les blocs
		if !committed {
			return Err("❌ CONTESTATION : aucun engagement gravé pour cette preuve et ce dénonciateur.".into());
		}

		// 2. et 3. Un ancrage qui existe, pas encore annulé, dans sa fenêtre
		let (at, view) = self.anchor_view(l2_name, *l2_height)
			.ok_or_else(|| format!("❌ CONTESTATION : l'ancrage '{}' #{} n'existe pas.", l2_name, l2_height))?;
		if self.voided_anchors(l2_name).contains(l2_height) {
			return Err(format!("❌ CONTESTATION : l'ancrage '{}' #{} est déjà annulé.", l2_name, l2_height));
		}
		if next_height >= at + UNPEG_DELAY_BLOCKS {
			return Err(format!("❌ CONTESTATION : fenêtre close pour '{}' #{} (ancré au bloc {}).", l2_name, l2_height, at));
		}

		// 4. Le verdict : les dépôts réels sont ceux que l'ancrage couvre
		let mut deposits = self.l2_deposits(l2_name, self.current_height);
		deposits.truncate(view.deposit_count as usize);
		crate::l2fraud::judge(&view, &proof, &|k| deposits.get(k as usize).cloned())
			.map_err(|r| format!("❌ CONTESTATION REJETÉE : {}", r))?;

		// 5. La caution du séquenceur condamné (celui qui a SIGNÉ l'ancrage) est saisie en entier :
		//    ses cautions actives sont les PREMIÈRES entrées, triées par identifiant, et aucune autre entrée n'est une caution ;
		//    sortie 0 = 1 % au dénonciateur, sortie 1 = 99 % au loto. Le reste de la TX appartient au dénonciateur.
		let signer = self.anchor_signer(l2_name, *l2_height);
		let mut seized: Vec<(String, u64)> = self.active_stakes(l2_name).into_iter()
			.filter(|(_, (r, _))| Some(r) == signer.as_ref()).map(|(id, (_, a))| (id, a)).collect();
		seized.sort();
		let stake_inputs = tx.inputs.iter()
			.filter(|i| self.find_utxo(&i.utxo_id).map_or(false, |o| o.stealth_address.starts_with("L2_STAKE_"))).count();
		if stake_inputs != seized.len() || tx.inputs.len() < seized.len()
			|| tx.inputs.iter().zip(&seized).any(|(i, (id, a))| &i.utxo_id != id || i.amount != *a) {
			return Err("❌ CONTESTATION : la caution du séquenceur condamné doit être saisie en entier (premières entrées).".into());
		}
		let total: u64 = seized.iter().map(|(_, a)| *a).sum();
		if total > 0 {
			let prime = total / 100;
			let paid = |o: Option<&TransactionOutput>, addr: &str, amount: u64|
				o.map_or(false, |o| o.stealth_address == addr && o.amount == amount && o.aes_vault == amount.to_string());
			if !paid(tx.outputs.get(0), reporter, prime) || !paid(tx.outputs.get(1), "LOTTERY_RESERVE", total - prime) {
				return Err(format!("❌ CONTESTATION : caution saisie de {} Flames → sortie 0 : {} au dénonciateur, sortie 1 : {} au loto.",
					total, prime, total - prime));
			}
		}

		challenged_in_block.insert(key); // seulement si tout est OK
		Ok(())
	}

	// Règle ANCRAGE L2 unique : utilisée par validate, prepare, la mempool et la purge.la purge.
	// 1 ancrage par L2 et par bloc, chaîné au précédent, retraits ≤ réserve, total 1:1 avec la réserve restante,
	// signé par UNE feuille hypertree du séquenceur élu (brûlée via Transaction::one_time_keys).
	pub fn check_anchor_tx(&self, tx: &Transaction, anchored_in_block: &mut HashSet<String>) -> Result<(), String> {
		self.check_anchor(tx, anchored_in_block, true)
	}

	// `with_data = false` : UNIQUEMENT pour un ancrage enterré sous L2_DATA_RETENTION_BLOCKS blocs de preuve de travail déjà
	// vérifiée, arrivé élagué (synchronisation d'un vieux bloc) : sa fenêtre de contestation est close depuis longtemps.
	fn check_anchor(&self, tx: &Transaction, anchored_in_block: &mut HashSet<String>, with_data: bool) -> Result<(), String> {
		let TransactionType::L2Anchor { l2_name, l2_height, prev_root, state_root, l1_height, l2_total, utxo_root, trace_root, sequencer_signature, unpeg, forced, steps } = &tx.tx_type else {
			return Ok(());
		};

		// 0. (4a-1) Un L2 gelé n'accepte plus jamais d'ancrage
		if self.l2_frozen(l2_name, self.current_height + 1) {
			return Err(format!("❌ ANCRAGE : '{}' est gelé (aucun ancrage valide depuis {} blocs) : ses fonds sortent par la sortie de secours.", l2_name, L2_FREEZE_BLOCKS));
		}

		// 1. Un seul ancrage par L2 et par bloc
		if anchored_in_block.contains(l2_name) {
			return Err(format!("❌ ANCRAGE : un seul ancrage de '{}' par bloc.", l2_name));
		}

		// 1 bis. (4b-2) Jamais un ancrage et une inclusion forcée du même L2 dans le même bloc : le forçage vise le DERNIER ancrage
		if anchored_in_block.contains(&format!("FORCE:{}:0", l2_name)) {
			return Err(format!("❌ ANCRAGE : '{}' a une inclusion forcée dans ce bloc : l'ancrage passe au bloc suivant.", l2_name));
		}

		// 2. Ancrages chaînés : il prolonge EXACTEMENT le dernier ancrage VALIDE (ni fourche, ni rejeu),
		//    sous le numéro qui suit le plus haut jamais gravé (un numéro annulé ne resservira pas)
		let (last_height, last_root, last_l1, _) = self.last_anchor(l2_name);
		let expected = self.next_anchor_height(l2_name);
		if *l2_height != expected || prev_root != &last_root {
			return Err(format!("❌ ANCRAGE : '{}' #{} doit prolonger l'ancrage valide #{} (reçu #{}).", l2_name, expected, last_height, l2_height));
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
		let msg = crate::transaction::anchor_message(l2_name, *l2_height, prev_root, state_root, *l1_height, *l2_total, utxo_root, trace_root, withdrawals, forced);
		if !sig.verify(&msg, &root) {
			return Err("❌ FRAUDE VRF : l'ancrage n'est pas signé par le séquenceur élu.".into());
		}

		// Ancrage enterré, étapes élaguées (3c-3) : il n'y a plus rien à publier ni à juger
		if !with_data {
			anchored_in_block.insert(l2_name.clone());
			return Ok(());
		}

		// 7. Disponibilité des données (option A) : les étapes sont PUBLIÉES avec l'ancrage, sans octet de trop,
		//    et ce sont EXACTEMENT celles que trace_root engage. Sans elles, personne ne pourrait contester : invalide.
		if steps.len() > MAX_BLOCK_L2_DATA_BYTES {
			return Err(format!("❌ ANCRAGE : {} octets d'étapes, {} max par bloc.", steps.len(), MAX_BLOCK_L2_DATA_BYTES));
		}
		let published: Vec<crate::l2trace::Step> = bincode::deserialize(steps)
			.map_err(|_| format!("❌ ANCRAGE : les étapes de '{}' #{} sont absentes ou illisibles.", l2_name, l2_height))?;
		if bincode::serialized_size(&published).ok() != Some(steps.len() as u64) {
			return Err("❌ ANCRAGE : encodage des étapes non canonique (octets en trop).".into());
		}
		if crate::l2trace::trace_root(&published) != *trace_root {
			return Err(format!("❌ ANCRAGE : les étapes publiées de '{}' #{} ne correspondent pas à trace_root.", l2_name, l2_height));
		}

		// 8. Vérifications STRUCTURELLES (3c-2) : la trace part du dernier ancrage valide, ses étapes s'enchaînent,
		//    elle arrive à cet ancrage, chaque dépôt est celui du L1 et chaque retrait celui de la trace.
		//    Seule la validité interne d'une étape (BadStep) reste aux contestations.
		let deposits = self.l2_deposits(l2_name, *l1_height);
		let view = crate::l2fraud::AnchorView {
			utxo_root: utxo_root.clone(),
			trace_root: trace_root.clone(),
			prev_utxo_root: self.last_utxo_root(l2_name),
			prev_deposits: self.l2_deposits(l2_name, last_l1).len() as u64,
			deposit_count: deposits.len() as u64,
			withdrawals: withdrawals.to_vec(),
		};
		crate::l2fraud::check_structure(&view, &published, &|k| deposits.get(k as usize).cloned())
			.map_err(|r| format!("❌ ANCRAGE '{}' #{} : trace incohérente ({}).", l2_name, l2_height, r))?;

		// 9. (4b-2) Inclusions forcées : `forced` est EXACTEMENT l'ensemble des forçages en attente dont une étape publiée dépense
		//    au moins une entrée (la TX forcée elle-même, ou une dépense du propriétaire qui la rend caduque). Ni oubli, ni invention.
		let spent: HashSet<&str> = published.iter()
			.filter_map(|s| match &s.kind { crate::l2trace::StepKind::Tx(t) => Some(t), _ => None })
			.flat_map(|t| t.inputs.iter().map(|i| i.utxo_id.as_str())).collect();
		let due: HashSet<String> = self.pending_forces(l2_name).into_iter()
			.filter(|(_, _, ins)| ins.iter().any(|id| spent.contains(id.as_str()))).map(|(_, h, _)| h).collect();
		let listed: HashSet<String> = forced.iter().cloned().collect();
		if listed != due {
			return Err(format!("❌ ANCRAGE '{}' #{} : inclusions forcées déclarées ≠ celles que ses étapes satisfont ({} déclarée(s), {} attendue(s)).",
				l2_name, l2_height, listed.len(), due.len()));
		}

		anchored_in_block.insert(l2_name.clone()); // seulement si tout est OK
		Ok(())
	}

	// Règle UNSTAKE unique : utilisée par validate, prepare et la mempool
	// La caution désigne elle-même la clé qui peut la retirer : sortie "L2_STAKE_<clé WOTS+ de retrait>"
	// `l2_in_block` : les L2 déjà ancrés OU unstakés dans ce bloc (le même ensemble que check_anchor_tx)
	pub fn check_unstake_tx(&self, tx: &Transaction, next_height: u64, l2_in_block: &mut HashSet<String>) -> Result<(), String> {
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
		// 1. La caution existe, pour ce L2 et cette clé de retrait : on en lit la racine R du séquenceur
		let mut root = None;
		for (_, past_tx) in self.l2_journal(l2_name) { // I-5 : les cautions de CE L2
			if let TransactionType::L2Stake { l2_name: staked_name, sequencer_pubkey } = &past_tx.tx_type {
				if staked_name == l2_name
					&& past_tx.outputs.iter().any(|o| &o.kyber_capsule == lock_id && o.stealth_address == expected_addr) {
					root = crate::transaction::decode32(sequencer_pubkey);
				}
			}
		}
		let root = root.ok_or_else(|| format!("❌ UNSTAKE : aucune caution '{}' verrouillée pour la clé {}…", l2_name, signer.get(0..16).unwrap_or(&signer)))?;

		// 2. Tant qu'un ancrage signé par R est contestable, sa caution reste saisissable
		if let Some(at) = self.last_anchor_block_by(l2_name, &root) {
			if next_height < at + UNPEG_DELAY_BLOCKS {
				return Err(format!("❌ UNSTAKE : un ancrage signé par ce séquenceur (bloc {}) reste contestable jusqu'au bloc {}.", at, at + UNPEG_DELAY_BLOCKS));
			}
		}

		// 3. Jamais un ancrage et un unstake du même L2 dans le même bloc (l'ancrage n'est pas encore gravé, l'étape 2 ne le voit pas)
		if l2_in_block.contains(l2_name) {
			return Err(format!("❌ UNSTAKE : '{}' est déjà ancré ou unstaké dans ce bloc.", l2_name));
		}
		l2_in_block.insert(l2_name.clone()); // seulement si tout est OK
		Ok(())
	}
	
	// L1-0b : règle IDENTIFIANT INÉDIT unique : utilisée par validate (L1 + L2), prepare et la mempool.
	// Chaque sortie porte un identifiant non vide, jamais vu sur la chaîne (find_utxo rend aussi les sorties dépensées)
	// et unique dans le bloc (`block_ids`). Sinon un attaquant recrée l'identifiant de l'UTXO d'autrui : find_utxo rend
	// SA sortie (la plus récente), la victime ne peut plus dépenser, et une fois l'identifiant dépensé ses fonds sont gelés à vie.
	pub fn check_new_outputs(&self, tx: &Transaction, block_ids: &mut HashSet<String>) -> Result<(), String> {
		for out in &tx.outputs {
			let id = &out.kyber_capsule;
			let short = id.get(0..16).unwrap_or(id);
			if id.is_empty() { return Err("❌ IDENTIFIANT : sortie sans identifiant.".into()); }
			if !block_ids.insert(id.clone()) { return Err(format!("❌ IDENTIFIANT : {}… en double dans le bloc.", short)); }
			if self.find_utxo(id).is_some() { return Err(format!("❌ IDENTIFIANT : {}… existe déjà sur la chaîne.", short)); }
		}
		Ok(())
	}

	// Règle PROPRIÉTÉ unique : utilisée par validate (L1 + L2), prepare et la mempool
	// Chaque input doit appartenir à la racine de SA preuve (tx.owners[input.owner]).
	// Les signatures des preuves sont déjà vérifiées par is_valid() (hash complet, racines et feuilles distinctes).
	pub fn check_ownership(&self, tx: &Transaction) -> Result<(), String> {
		if tx.inputs.is_empty() || matches!(tx.tx_type, TransactionType::L2Unstake { .. }) { return Ok(()); }
		for input in &tx.inputs {
			let proof = tx.owners.get(input.owner as usize).ok_or("❌ PROPRIÉTÉ : input sans preuve de propriété.")?;
			let utxo = self.find_utxo(&input.utxo_id).ok_or(format!("❌ PROPRIÉTÉ : UTXO introuvable ({})", input.utxo_id))?;
			// Contestation : la caution saisie n'appartient pas au dénonciateur. check_challenge_tx (toujours appelée avec
			// cette règle sur le L1) vérifie que c'est EXACTEMENT celle du condamné, et où va l'argent.
			if matches!(tx.tx_type, TransactionType::L2Challenge { .. }) && utxo.stealth_address.starts_with("L2_STAKE_") { continue; }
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
		// Retraits d'un ancrage annulé : JAMAIS dépensables (annulés avant maturité, la fenêtre de contestation le garantit)
		set.extend(self.voided().into_values().flatten());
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
        
        // I-1 : une hauteur réécrite sans troncature (bloc rejoué) : les entrées de l'ancien bloc quittent d'abord le journal
        if let Some(old) = self.get_block_by_height(block.header.index) { self.unindex_l2_block(&old); }
        self.db.insert(&key, value).map_err(|e| WattError::Io(std::io::Error::new(std::io::ErrorKind::Other, e.to_string())))?;
        self.index_l2_block(block).map_err(|e| WattError::Io(std::io::Error::new(std::io::ErrorKind::Other, e)))?; // I-1 : ses TX L2 entrent dans le journal
        self.prune_l2_data(block.header.index); // 3c-3 : le bloc qui sort de la rétention perd ses étapes
        self.index_header(&block.header);       // 3c-4b-2 : son en-tête entre dans l'index (avec le travail cumulé)
        self.set_hash_at(block.header.index, &block.header.hash); // 3c-4b-3a : hauteur → hash de la chaîne active
        self.advance_l2_states(block.header.index);               // 4a-3b : les ancrages devenus définitifs entrent dans l'état
        self.db.flush().map_err(|e| WattError::Io(std::io::Error::new(std::io::ErrorKind::Other, e.to_string())))?;
        
        self.current_height = block.header.index;
        Ok(())
    }
    
	// ==========================================
    // 3c-4b-2 : INDEX DES EN-TÊTES (arbre "headers", clé = hash)
    // ==========================================
    pub fn header_entry(&self, hash: &str) -> Option<HeaderEntry> {
        let v = self.db.open_tree("headers").ok()?.get(hash.as_bytes()).ok()??;
        bincode::deserialize(&v).ok()
    }

    /// Travail cumulé de NOTRE chaîne active : un seul accès (avant : toute la chaîne relue, corps compris)
    pub fn chain_work(&self) -> BigUint {
        self.header_entry(&self.get_last_block().header.hash).map(|e| e.work()).unwrap_or_default()
    }

    /// Inscrit l'en-tête d'un bloc VALIDÉ. Sans parent indexé (impossible pour un bloc validé), rien n'est écrit.
    fn index_header(&self, h: &BlockHeader) {
        let entry = if h.index == 0 {
            HeaderEntry::genesis(h.clone())
        } else {
            let Some(parent) = self.header_entry(&h.previous_hash) else { return };
            let Some(target) = BigUint::parse_bytes(h.target_hex.as_bytes(), 16) else { return };
            HeaderEntry { header: h.clone(), work: (parent.work() + block_work(&target)).to_bytes_be() }
        };
        if let (Ok(tree), Ok(v)) = (self.db.open_tree("headers"), bincode::serialize(&entry)) {
            let _ = tree.insert(h.hash.as_bytes(), v);
        }
    }

    // ==========================================
    // I-1 : JOURNAL L2 (arbre "l2_journal"). Donnée DÉRIVÉE des blocs, jamais du consensus : il se recalcule toujours.
    //   nom ‖ 0x00 ‖ hauteur ‖ position  → la TX L2 allégée (sans étapes, sans signatures de propriété)
    //   '~' ‖ engagement ‖ 0x00 ‖ hauteur → (vide) : un engagement de contestation gravé
    //   "#tip"                            → (hauteur, hash) du dernier bloc indexé : absent ou incohérent = à reconstruire
    // Les fonctions L2 y lisent les TX d'UN L2, dans l'ordre de la chaîne, au lieu de relire tous les blocs.
    // L1-1 : l'index des sorties (arbre "utxo_index", identifiant → (hauteur, sortie)) est tenu par les MÊMES fonctions,
    //        sous le MÊME repère "#tip" : les deux index dérivés sont toujours cohérents entre eux (une seule passe au démarrage).
    // I-H  : l'index HTLC (arbre "htlc_journal", hash ‖ 0x00 ‖ hauteur ‖ position ‖ rang du swap → TX allégée), même repère.
    // "#ver" : version des index dérivés, écrite quand le genesis est indexé (index construit depuis zéro).
    //          Absente ou ancienne → reconstruction complète : un index ajouté plus tard n'a qu'à incrémenter la version.
    // I-S  : l'offre cumulée (arbre "supply_index", hauteur → offre émise jusqu'à CE bloc inclus), même repère.
    //        Un cumul PAR HAUTEUR (pas un compteur unique) : un bloc réindexé après un arrêt réécrit la même valeur.
    // I-L  : le loto (arbre "lottery_index") : 'R' ‖ hauteur → (début du tour, cagnotte L1) à la fin de CE bloc ;
    //        'T' ‖ hauteur ‖ position → ticket (identifiant, joueur). Le tour commence au dernier LotteryPayout (hauteur, position).
    // I-D  : les dépenses L1 (arbre "spent_index", identifiant dépensé ou clé à usage unique → hauteur), même repère.
    //        is_spent() = le cache en RAM (microblocs) OU cet index : plus de relecture de la chaîne au démarrage ni aux bascules.
    // ==========================================
    const L2_JOURNAL_TIP: &'static [u8] = b"#tip";
    const DERIVED_INDEX_VERSION_KEY: &'static [u8] = b"#ver";
    const DERIVED_INDEX_VERSION: u32 = 4; // I-H : 1 = journal L2 + sorties + HTLC ; I-S : 2 = + offre cumulée ; I-L : 3 = + loto ; I-D : 4 = + dépenses

    /// Le nom du L2 d'une TX (None : pas une TX L2 nommée)
    fn l2_name_of(tx: &Transaction) -> Option<&str> {
        match &tx.tx_type {
            TransactionType::L2Stake { l2_name, .. } | TransactionType::L2Unstake { l2_name } | TransactionType::L2Anchor { l2_name, .. }
            | TransactionType::L2Challenge { l2_name, .. } | TransactionType::L2Exit { l2_name, .. }
            | TransactionType::L2ForceTx { l2_name, .. } => Some(l2_name),
            TransactionType::L2BridgeLock { l2_target_name, .. } => Some(l2_target_name),
            _ => None,
        }
    }

    /// Les entrées du journal d'un bloc (clé, valeur) : une seule définition pour l'écriture ET le retrait
    fn l2_journal_entries(block: &Block) -> Vec<(Vec<u8>, Vec<u8>)> {
        let h = block.header.index.to_be_bytes();
        let mut out = Vec::new();
        for (pos, tx) in block.transactions.iter().enumerate() {
            if let TransactionType::L2ChallengeCommit { commitment } = &tx.tx_type {
                let mut k = vec![b'~'];
                k.extend_from_slice(commitment.as_bytes());
                k.push(0);
                k.extend_from_slice(&h);
                out.push((k, Vec::new()));
                continue;
            }
            let Some(name) = Self::l2_name_of(tx) else { continue };
            let mut k = name.as_bytes().to_vec();
            k.push(0);
            k.extend_from_slice(&h);
            k.extend_from_slice(&(pos as u32).to_be_bytes());
            // Allégée : les étapes restent dans le bloc ; aucune fonction L2 ne relit les signatures de propriété
            // (la signature du séquenceur, elle, reste : anchor_signer et last_anchor_block_by la vérifient)
            let mut light = tx.clone();
            if let TransactionType::L2Anchor { steps, .. } = &mut light.tx_type { *steps = Vec::new(); }
            for o in light.owners.iter_mut() { o.signature = None; }
            light.wots_signature = None;
            out.push((k, bincode::serialize(&light).unwrap_or_default()));
        }
        out
    }

    /// L1-1 : les entrées de l'index des sorties d'un bloc : identifiant → (hauteur, sortie COMPLÈTE, comme l'ancien find_utxo)
    fn utxo_index_entries(block: &Block) -> Vec<(Vec<u8>, Vec<u8>)> {
        let h = block.header.index;
        block.transactions.iter().flat_map(|tx| tx.outputs.iter())
            .map(|o| (o.kyber_capsule.as_bytes().to_vec(), bincode::serialize(&(h, o)).unwrap_or_default()))
            .collect()
    }

    /// I-H : les entrées de l'index HTLC d'un bloc. Clé : hash ‖ 0x00 ‖ hauteur ‖ position ‖ rang du swap ; valeur : la TX allégée
    /// (sans signatures ; un DexSettlement ne garde QUE le swap de ce hash). Un claim est rangé sous sha256(secret).
    fn htlc_journal_entries(block: &Block) -> Vec<(Vec<u8>, Vec<u8>)> {
        let h = block.header.index.to_be_bytes();
        let mut out = Vec::new();
        for (pos, tx) in block.transactions.iter().enumerate() {
            let mut light = tx.clone();
            for o in light.owners.iter_mut() { o.signature = None; }
            light.wots_signature = None;
            let items: Vec<(String, u32, Transaction)> = match &tx.tx_type {
                TransactionType::DexSettlement { clearing_price_sats, total_volume_flames, swaps } => swaps.iter().enumerate().map(|(k, s)| {
                    let mut one = light.clone();
                    one.tx_type = TransactionType::DexSettlement { clearing_price_sats: *clearing_price_sats,
                        total_volume_flames: *total_volume_flames, swaps: vec![s.clone()] };
                    (s.htlc_hash.clone(), k as u32, one)
                }).collect(),
                TransactionType::HTLCLock { hash, .. } | TransactionType::HTLCRefund { hash } => vec![(hash.clone(), 0, light)],
                TransactionType::HTLCClaim { secret } =>
                    vec![(hex::encode(sha2::Sha256::digest(&hex::decode(secret).unwrap_or_default())), 0, light)],
                _ => continue,
            };
            for (hash, k, t) in items {
                let mut key = hash.into_bytes();
                key.push(0);
                key.extend_from_slice(&h);
                key.extend_from_slice(&(pos as u32).to_be_bytes());
                key.extend_from_slice(&k.to_be_bytes());
                out.push((key, bincode::serialize(&t).unwrap_or_default()));
            }
        }
        out
    }

    /// I-H : les TX HTLC d'un hash, dans l'ordre de la chaîne. Bornées à current_height (comme l2_journal).
    /// Un hash qui contient 0x00 peut remonter l'entrée d'un AUTRE hash par préfixe : get_htlc_state refait la comparaison exacte.
    fn htlc_journal(&self, hash: &str) -> Vec<(u64, Transaction)> {
        let Ok(t) = self.db.open_tree("htlc_journal") else { return Vec::new() };
        let mut prefix = hash.as_bytes().to_vec();
        prefix.push(0);
        t.scan_prefix(&prefix).filter_map(|r| r.ok()).filter_map(|(k, v)| {
            let h = u64::from_be_bytes(k.get(prefix.len()..prefix.len() + 8)?.try_into().ok()?);
            Some((h, bincode::deserialize::<Transaction>(&v).ok()?))
        }).filter(|(h, _)| *h <= self.current_height).collect()
    }

    /// I-D : les dépenses d'un bloc, les MÊMES que l'ancien rebuild_spent_cache (les entrées et les clés à usage unique
    /// de chaque TX) : identifiant dépensé → hauteur
    fn spent_index_entries(block: &Block) -> Vec<(Vec<u8>, Vec<u8>)> {
        let h = block.header.index.to_be_bytes().to_vec();
        let mut out = Vec::new();
        for tx in &block.transactions {
            for input in &tx.inputs { out.push((input.utxo_id.as_bytes().to_vec(), h.clone())); }
            for k in tx.one_time_keys() { out.push((k.into_bytes(), h.clone())); }
        }
        out
    }

    /// I-L : clés de l'index du loto
    fn lottery_round_key(h: u64) -> Vec<u8> {
        let mut k = vec![b'R'];
        k.extend_from_slice(&h.to_be_bytes());
        k
    }

    fn lottery_ticket_key(h: u64, pos: u32) -> Vec<u8> {
        let mut k = vec![b'T'];
        k.extend_from_slice(&h.to_be_bytes());
        k.extend_from_slice(&pos.to_be_bytes());
        k
    }

    /// I-L : ce qu'une TX verse à la cagnotte L1 (MÊMES règles que l'ancien parcours : sorties LOTTERY_RESERVE
    /// d'une Coinbase, d'un HTLCLottery ou d'une L2Challenge)
    fn lottery_reserve(tx: &Transaction) -> u64 {
        if tx.tx_type != TransactionType::Coinbase && !matches!(tx.tx_type, TransactionType::HTLCLottery { .. } | TransactionType::L2Challenge { .. }) {
            return 0;
        }
        tx.outputs.iter().filter(|o| o.stealth_address == "LOTTERY_RESERVE")
            .fold(0u64, |acc, o| acc.saturating_add(o.aes_vault.parse::<u64>().unwrap_or(0)))
    }

    /// I-L : l'état du tour à la fin d'un bloc, à partir de celui du bloc précédent. MÊME règle que l'ancien parcours
    /// (du plus récent au plus ancien, arrêt au premier LotteryPayout) : dans le bloc d'un tirage, seules les TX placées
    /// AVANT le payout comptent pour le tour suivant ; celles d'après ne comptent jamais.
    fn lottery_round(prev: (Option<(u64, u32)>, u64), block: &Block) -> (Option<(u64, u32)>, u64) {
        let txs = &block.transactions;
        match txs.iter().position(|tx| matches!(tx.tx_type, TransactionType::LotteryPayout { .. })) {
            Some(q) => (Some((block.header.index, q as u32)),
                        txs[..q].iter().fold(0u64, |acc, tx| acc.saturating_add(Self::lottery_reserve(tx)))),
            None => (prev.0, txs.iter().fold(prev.1, |acc, tx| acc.saturating_add(Self::lottery_reserve(tx)))),
        }
    }

    /// I-L : les tickets d'un bloc (un HTLCLottery avec au moins une sortie : l'identifiant de sa sortie 0, le joueur)
    fn lottery_ticket_entries(block: &Block) -> Vec<(Vec<u8>, Vec<u8>)> {
        block.transactions.iter().enumerate().filter_map(|(pos, tx)| {
            let TransactionType::HTLCLottery { player_pubkey, .. } = &tx.tx_type else { return None };
            let id = tx.outputs.first()?.kyber_capsule.clone();
            Some((Self::lottery_ticket_key(block.header.index, pos as u32), bincode::serialize(&(id, player_pubkey.clone())).ok()?))
        }).collect()
    }

    /// I-L : l'état du tour à la fin du bloc h (début du tour, cagnotte L1)
    fn lottery_round_at(&self, h: u64) -> (Option<(u64, u32)>, u64) {
        self.db.open_tree("lottery_index").ok()
            .and_then(|lo| lo.get(Self::lottery_round_key(h)).ok().flatten())
            .and_then(|v| bincode::deserialize(&v).ok())
            .unwrap_or((None, 0))
    }

    /// I-L : les tickets du tour (bloc du tirage : avant le payout ; blocs suivants : tous), dans l'ordre de l'ancien
    /// parcours (blocs du plus récent au plus ancien, TX dans l'ordre) : le tri final par identifiant reste identique
    fn lottery_round_tickets(&self, start: Option<(u64, u32)>) -> Vec<(String, String)> {
        let Ok(lo) = self.db.open_tree("lottery_index") else { return Vec::new() };
        let from = start.map_or(0, |(p, _)| p);
        let mut found: Vec<(u64, u32, String, String)> = lo.range(Self::lottery_ticket_key(from, 0)..)
            .filter_map(|r| r.ok())
            .take_while(|(k, _)| k.first() == Some(&b'T'))
            .filter_map(|(k, v)| {
                let h = u64::from_be_bytes(k.get(1..9)?.try_into().ok()?);
                let pos = u32::from_be_bytes(k.get(9..13)?.try_into().ok()?);
                let (id, pk): (String, String) = bincode::deserialize(&v).ok()?;
                Some((h, pos, id, pk))
            })
            .filter(|(h, pos, _, _)| *h <= self.current_height && start.map_or(true, |(p, q)| *h > p || *pos < q))
            .collect();
        found.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        found.into_iter().map(|(_, _, id, pk)| (id, pk)).collect()
    }

    /// I-S : ce qu'un bloc ajoute à l'offre : MÊME formule que l'ancien get_total_supply (coinbase − frais du bloc),
    /// additions saturées (un bloc hors norme ne fait jamais paniquer le nœud).
    fn block_supply(block: &Block) -> u64 {
        let mut block_fees: u64 = 0;
        for tx in &block.transactions {
            if tx.tx_type != TransactionType::Coinbase { block_fees = block_fees.saturating_add(tx.fee); }
        }
        let mut supply: u64 = 0;
        for tx in &block.transactions {
            if tx.tx_type == TransactionType::Coinbase {
                let mut coinbase_total: u64 = 0;
                for out in &tx.outputs {
                    if let Ok(val) = out.aes_vault.parse::<u64>() { coinbase_total = coinbase_total.saturating_add(val); }
                }
                supply = supply.saturating_add(coinbase_total.saturating_sub(block_fees));
            }
        }
        supply
    }

    /// Écrit les entrées d'un bloc, PUIS le repère (un arrêt entre les deux : le bloc est réindexé au démarrage)
    fn index_l2_block(&self, block: &Block) -> Result<(), String> {
        let j = self.db.open_tree("l2_journal").map_err(|e| e.to_string())?;
        for (k, v) in Self::l2_journal_entries(block) { j.insert(k, v).map_err(|e| e.to_string())?; }
        // L1-1 : l'index des sorties, écrit lui aussi AVANT le repère commun
        let u = self.db.open_tree("utxo_index").map_err(|e| e.to_string())?;
        for (k, v) in Self::utxo_index_entries(block) { u.insert(k, v).map_err(|e| e.to_string())?; }
        // I-H : l'index HTLC, écrit lui aussi AVANT le repère commun
        let x = self.db.open_tree("htlc_journal").map_err(|e| e.to_string())?;
        for (k, v) in Self::htlc_journal_entries(block) { x.insert(k, v).map_err(|e| e.to_string())?; }
        // I-S : offre cumulée = celle du bloc précédent + l'apport de CE bloc (le précédent est TOUJOURS indexé avant lui)
        let sp = self.db.open_tree("supply_index").map_err(|e| e.to_string())?;
        let h = block.header.index;
        let prev = if h == 0 { 0 } else {
            let v = sp.get((h - 1).to_be_bytes()).map_err(|e| e.to_string())?
                .ok_or(format!("offre cumulée absente au bloc {}", h - 1))?;
            u64::from_be_bytes(v.as_ref().try_into().map_err(|_| "offre cumulée illisible".to_string())?)
        };
        sp.insert(h.to_be_bytes(), prev.saturating_add(Self::block_supply(block)).to_be_bytes().to_vec()).map_err(|e| e.to_string())?;
        // I-L : les tickets du bloc, puis l'état du tour = celui du bloc précédent + CE bloc
        let lo = self.db.open_tree("lottery_index").map_err(|e| e.to_string())?;
        let prev_round: (Option<(u64, u32)>, u64) = if h == 0 { (None, 0) } else {
            let v = lo.get(Self::lottery_round_key(h - 1)).map_err(|e| e.to_string())?
                .ok_or(format!("état du loto absent au bloc {}", h - 1))?;
            bincode::deserialize(&v).map_err(|_| "état du loto illisible".to_string())?
        };
        for (k, v) in Self::lottery_ticket_entries(block) { lo.insert(k, v).map_err(|e| e.to_string())?; }
        let round = bincode::serialize(&Self::lottery_round(prev_round, block)).map_err(|e| e.to_string())?;
        lo.insert(Self::lottery_round_key(h), round).map_err(|e| e.to_string())?;
        // I-D : les dépenses du bloc, avant la version et le repère
        let sd = self.db.open_tree("spent_index").map_err(|e| e.to_string())?;
        for (k, v) in Self::spent_index_entries(block) { sd.insert(k, v).map_err(|e| e.to_string())?; }
        // I-H : le genesis indexé = index construits depuis zéro par CE code → leur version
        if block.header.index == 0 {
            j.insert(Self::DERIVED_INDEX_VERSION_KEY, Self::DERIVED_INDEX_VERSION.to_be_bytes().to_vec()).map_err(|e| e.to_string())?;
        }
        let tip = bincode::serialize(&(block.header.index, block.header.hash.clone())).map_err(|e| e.to_string())?;
        j.insert(Self::L2_JOURNAL_TIP, tip).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Retire les entrées d'un bloc (les mêmes clés, déduites du bloc lui-même)
    fn unindex_l2_block(&self, block: &Block) {
        if let Ok(j) = self.db.open_tree("l2_journal") {
            for (k, _) in Self::l2_journal_entries(block) { let _ = j.remove(k); }
        }
        // L1-1 : seulement les entrées écrites par CE bloc (même hauteur) : retirer un bloc n'efface jamais l'entrée d'un autre
        if let Ok(u) = self.db.open_tree("utxo_index") {
            for (k, _) in Self::utxo_index_entries(block) {
                let mine = u.get(&k).ok().flatten()
                    .and_then(|v| bincode::deserialize::<(u64, TransactionOutput)>(&v).ok())
                    .map_or(false, |(h, _)| h == block.header.index);
                if mine { let _ = u.remove(k); }
            }
        }
        // I-H : clés propres au bloc (hauteur et position dedans) : jamais celles d'un autre bloc
        if let Ok(x) = self.db.open_tree("htlc_journal") {
            for (k, _) in Self::htlc_journal_entries(block) { let _ = x.remove(k); }
        }
        // I-S : le cumul de CETTE hauteur
        if let Ok(sp) = self.db.open_tree("supply_index") { let _ = sp.remove(block.header.index.to_be_bytes()); }
        // I-L : l'état du tour de CETTE hauteur et ses tickets
        if let Ok(lo) = self.db.open_tree("lottery_index") {
            let _ = lo.remove(Self::lottery_round_key(block.header.index));
            for (k, _) in Self::lottery_ticket_entries(block) { let _ = lo.remove(k); }
        }
        // I-D : seulement les dépenses écrites par CE bloc (même hauteur) : jamais celles d'un autre bloc
        if let Ok(sd) = self.db.open_tree("spent_index") {
            for (k, v) in Self::spent_index_entries(block) {
                if sd.get(&k).ok().flatten().map_or(false, |cur| cur.as_ref() == v.as_slice()) { let _ = sd.remove(k); }
            }
        }
    }

    /// Au démarrage : repère au sommet → rien ; en retard sur NOTRE chaîne → on comble ;
    /// absent, au-dessus ou sur un autre bloc (arrêt pendant une bascule, base d'avant le journal) → reconstruction complète.
    fn sync_l2_journal(&self) {
        let Ok(j) = self.db.open_tree("l2_journal") else { return };
        let tip: Option<(u64, String)> = j.get(Self::L2_JOURNAL_TIP).ok().flatten().and_then(|v| bincode::deserialize(&v).ok());
        // L1-1 : un index des sorties vide (base d'avant L1-1 : le genesis a toujours une sortie) compte comme incohérent
        let utxo_ok = self.db.open_tree("utxo_index").map_or(false, |u| !u.is_empty());
        // I-H : index construits par une autre version (ou base d'avant "#ver") → reconstruction complète
        let ver_ok = j.get(Self::DERIVED_INDEX_VERSION_KEY).ok().flatten()
            .map_or(false, |v| v[..] == Self::DERIVED_INDEX_VERSION.to_be_bytes()[..]);
        let from = match tip {
            Some((h, hash)) if utxo_ok && ver_ok && h <= self.current_height && self.get_block_by_height(h).map_or(false, |b| b.header.hash == hash) => h + 1,
            _ => {
                let _ = j.clear();
                if let Ok(u) = self.db.open_tree("utxo_index") { let _ = u.clear(); } // L1-1 : les deux index repartent ensemble
                if let Ok(x) = self.db.open_tree("htlc_journal") { let _ = x.clear(); } // I-H : l'index HTLC aussi
                if let Ok(sp) = self.db.open_tree("supply_index") { let _ = sp.clear(); } // I-S : l'offre cumulée aussi
                if let Ok(lo) = self.db.open_tree("lottery_index") { let _ = lo.clear(); } // I-L : le loto aussi
                if let Ok(sd) = self.db.open_tree("spent_index") { let _ = sd.clear(); } // I-D : les dépenses aussi
                0
            }
        };
        if from > self.current_height { return; }
        println!("🗂️ [JOURNAL L2] Indexation des blocs {} à {}...", from, self.current_height);
        for h in from..=self.current_height {
            if let Some(b) = self.get_block_by_height(h) {
                if let Err(e) = self.index_l2_block(&b) { println!("⚠️ [JOURNAL L2] bloc {} : {}", h, e); return; }
            }
        }
        let _ = self.db.flush();
    }

    /// Les TX d'un L2, dans l'ordre de la chaîne (bloc, puis position) : (hauteur du bloc, TX allégée).
    /// Bornées à current_height : pendant push_block, le bloc qui entre n'est pas encore lu (comme le parcours des blocs).
    pub fn l2_journal(&self, l2_name: &str) -> Vec<(u64, Transaction)> {
        let Ok(j) = self.db.open_tree("l2_journal") else { return Vec::new() };
        let mut prefix = l2_name.as_bytes().to_vec();
        prefix.push(0);
        j.scan_prefix(&prefix).filter_map(|r| r.ok()).filter_map(|(k, v)| {
            let h = u64::from_be_bytes(k.get(prefix.len()..prefix.len() + 8)?.try_into().ok()?);
            Some((h, bincode::deserialize::<Transaction>(&v).ok()?))
        }).filter(|(h, _)| *h <= self.current_height).collect()
    }

    /// I-6 : cet engagement de contestation est-il gravé dans un bloc de NOTRE chaîne (≤ current_height) ?
    fn l2_committed(&self, commitment: &str) -> bool {
        let Ok(j) = self.db.open_tree("l2_journal") else { return false };
        let mut prefix = vec![b'~'];
        prefix.extend_from_slice(commitment.as_bytes());
        prefix.push(0);
        j.scan_prefix(&prefix).keys().filter_map(|r| r.ok()).any(|k| {
            k.get(prefix.len()..prefix.len() + 8).and_then(|b| <[u8; 8]>::try_from(b).ok())
                .map_or(false, |b| u64::from_be_bytes(b) <= self.current_height)
        })
    }

    /// I-2 : les noms des L2 présents dans le journal (les clés '#' du repère et '~' des engagements ne sont pas des L2)
    fn l2_names(&self) -> Vec<String> {
        let Ok(j) = self.db.open_tree("l2_journal") else { return Vec::new() };
        let mut names: Vec<String> = Vec::new();
        for k in j.iter().keys().filter_map(|r| r.ok()) {
            if k.first().map_or(true, |c| *c == b'#' || *c == b'~') { continue; }
            let Some(end) = k.iter().position(|c| *c == 0) else { continue };
            let name = String::from_utf8_lossy(&k[..end]).to_string();
            if names.last() != Some(&name) { names.push(name); }
        }
        names
    }

    /// Base d'avant 3c-4b-2 (ou index perdu) : on le reconstruit une fois, depuis les blocs
    fn rebuild_header_index_if_missing(&self) {
        let tip = self.get_last_block().header.hash;
        if self.header_entry(&tip).is_some() && self.hash_at(self.current_height).as_deref() == Some(tip.as_str()) { return; }
        println!("🗂️ [INDEX] Reconstruction de l'index des en-têtes ({} blocs)...", self.current_height + 1);
        for h in 0..=self.current_height {
            if let Some(b) = self.get_block_by_height(h) {
                self.index_header(&b.header);
                self.set_hash_at(h, &b.header.hash);
            }
        }
        let _ = self.db.flush();
    }

    // ==========================================
    // 3c-4b-3a : CHAÎNE ACTIVE PAR HAUTEUR (arbre "chain_hashes") ET SYNCHRO DES EN-TÊTES
    // ==========================================
    /// Au-dessus de la tête, une entrée périmée (branche abandonnée) peut traîner : on l'ignore
    fn set_hash_at(&self, height: u64, hash: &str) {
        if let Ok(t) = self.db.open_tree("chain_hashes") { let _ = t.insert(height.to_be_bytes(), hash.as_bytes()); }
    }

    /// Hash du bloc de NOTRE chaîne active à cette hauteur (sans relire le bloc)
    pub fn hash_at(&self, height: u64) -> Option<String> {
        if height > self.current_height { return None; }
        let v = self.db.open_tree("chain_hashes").ok()?.get(height.to_be_bytes()).ok()??;
        String::from_utf8(v.to_vec()).ok()
    }

    /// L'entrée d'un en-tête, s'il est sur NOTRE chaîne active
    fn on_active_chain(&self, hash: &str) -> Option<HeaderEntry> {
        let e = self.header_entry(hash)?;
        (self.hash_at(e.header.index).as_deref() == Some(hash)).then_some(e)
    }

    /// Localisateurs : 10 hashes denses depuis la tête, puis un pas qui double, et toujours le genesis
    pub fn locators(&self) -> Vec<String> {
        let (mut out, mut h, mut step) = (Vec::new(), self.current_height, 1u64);
        loop {
            if let Some(x) = self.hash_at(h) { out.push(x); }
            if h == 0 { break; }
            if out.len() >= 10 { step *= 2; }
            h = h.saturating_sub(step);
        }
        out
    }

    /// Répondeur GetHeaders : au plus `max` en-têtes de NOTRE chaîne active, après le premier localisateur qu'on y trouve
    /// (aucun : depuis le genesis). Lus dans l'index : aucun corps de bloc n'est relu.
    pub fn headers_after(&self, locators: &[String], max: usize) -> Vec<BlockHeader> {
        let start = locators.iter().take(64).find_map(|l| self.on_active_chain(l)).map_or(0, |e| e.header.index);
        ((start + 1)..=self.current_height).take(max)
            .filter_map(|h| self.hash_at(h).and_then(|x| self.header_entry(&x)))
            .map(|e| e.header).collect()
    }

    /// Ouvre une branche dont le premier en-tête a pour parent `parent_hash`. None : parent hors de notre chaîne active (on ignore).
    pub fn start_header_sync(&self, parent_hash: &str) -> Option<HeaderSync> {
        let ancestor = self.on_active_chain(parent_hash)?;
        let from = ancestor.header.index.saturating_sub(FENETRE_DIFFICULTY as u64 - 1);
        let context = (from..=ancestor.header.index)
            .map(|h| self.hash_at(h).and_then(|x| self.header_entry(&x)).map(|e| e.header))
            .collect::<Option<std::collections::VecDeque<_>>>()?;
        Some(HeaderSync { ancestor: ancestor.header.index, tip: ancestor, context, pending: Vec::new() })
    }

    /// La branche, pénalité de réorganisation comprise, pèse-t-elle plus que notre chaîne ?
    pub fn branch_is_heavier(&self, sync: &HeaderSync) -> bool {
        penalized_work(sync.tip.work(), self.current_height.saturating_sub(sync.ancestor)) > self.chain_work()
    }

    /// Branche plus lourde : ses en-têtes vérifiés passent de la mémoire à l'index (faits immuables)
    pub fn store_branch(&self, sync: &mut HeaderSync) {
        if let Ok(t) = self.db.open_tree("headers") {
            for e in sync.pending.drain(..) {
                if let Ok(v) = bincode::serialize(&e) { let _ = t.insert(e.header.hash.as_bytes(), v); }
            }
        }
        let _ = self.db.flush();
    }

    // ==========================================
    // 3c-4c : CORPS DE BLOCS PAR LOTS
    // ==========================================
    /// Répondeur GetBlocks : les blocs de NOTRE chaîne active après `from`, tant que le lot tient dans `max_bytes`
    /// (toujours au moins 1 bloc). `from` hors de notre chaîne active : rien.
    pub fn blocks_after(&self, from: &str, max_bytes: usize) -> Vec<Block> {
        let Some(start) = self.on_active_chain(from) else { return Vec::new() };
        let (mut out, mut total) = (Vec::new(), 0usize);
        for h in (start.header.index + 1)..=self.current_height {
            let Some(b) = self.get_block_by_height(h) else { break };
            let size = bincode::serialized_size(&b).unwrap_or(u64::MAX) as usize;
            if !out.is_empty() && total.saturating_add(size) > max_bytes { break; }
            total = total.saturating_add(size);
            out.push(b);
        }
        out
    }

    /// 3c-4d-3 : répondeur SyncRequest. Les microblocs APRÈS `last_index`, lus à partir de lui seulement (clé big-endian =
    /// ordre de l'index), au plus `max_bytes`, et toujours au moins un (un microbloc fait ≤ 2 Mo : la trame tient toujours)
    pub fn micro_blocks_after(&self, last_index: u64, max_bytes: usize) -> Vec<crate::block::MicroBlock> {
        let (Ok(l2), Some(start)) = (self.db.open_tree("l2_blocks"), last_index.checked_add(1)) else { return Vec::new() };
        let (mut out, mut total) = (Vec::new(), 0usize);
        for (_, v) in l2.range(start.to_be_bytes()..).filter_map(|r| r.ok()) {
            if !out.is_empty() && total.saturating_add(v.len()) > max_bytes { break; }
            let Ok(mb) = bincode::deserialize::<crate::block::MicroBlock>(&v) else { break };
            total = total.saturating_add(v.len());
            out.push(mb);
        }
        out
    }

    /// Un corps reçu en synchro est-il EXACTEMENT celui de son en-tête déjà vérifié, et prolonge-t-il `parent_hash` ?
    /// Contrôles sans état, avant toute validation des transactions : un écart est un mensonge du pair.
    pub fn check_body(&self, block: &Block, parent_hash: &str) -> Result<(), String> {
        if block.header.previous_hash != parent_hash { return Err("le corps ne prolonge pas le précédent".into()); }
        let e = self.header_entry(&block.header.hash).ok_or("en-tête absent de l'index (non vérifié)")?;
        if e.header.pow_data() != block.header.pow_data() { return Err("en-tête ≠ celui de l'index".into()); }
        if block.header.tx_root != block.calculate_tx_root() { return Err("transactions ≠ tx_root de l'en-tête".into()); }
        if !block.coinbase_matches_header() { return Err("coinbase ≠ mineur de l'en-tête".into()); }
        Ok(())
    }

    /// Plan de bascule vers la branche dont `tip_hash` est la tête (lu dans l'index, aucun corps relu).
    /// None : tête inconnue, déjà sur notre chaîne, ou branche jamais plus lourde que la nôtre.
    pub fn branch_plan(&self, tip_hash: &str) -> Option<BranchPlan> {
        let (mut path, mut cur) = (Vec::new(), self.header_entry(tip_hash)?);
        while self.hash_at(cur.header.index).as_deref() != Some(cur.header.hash.as_str()) {
            path.push(cur.header.hash.clone());
            cur = self.header_entry(&cur.header.previous_hash)?;
        }
        path.reverse();
        let ancestor = cur.header.index;
        let (depth, ours) = (self.current_height.saturating_sub(ancestor), self.chain_work());
        let switch = path.iter().find_map(|h| {
            let e = self.header_entry(h)?;
            (penalized_work(e.work(), depth) > ours).then_some(e.header.index)
        })?;
        Some(BranchPlan { ancestor, path, switch })
    }

    /// Corps d'une branche reçu AVANT la bascule : rangé sur disque (arbre "branch_bodies"), jamais en mémoire
    pub fn stash_body(&self, block: &Block) -> Result<(), String> {
        let t = self.db.open_tree("branch_bodies").map_err(|e| e.to_string())?;
        let v = bincode::serialize(block).map_err(|e| e.to_string())?;
        t.insert(block.header.hash.as_bytes(), v).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Branche abandonnée : ses corps rangés sont oubliés
    pub fn clear_branch_bodies(&self) {
        if let Ok(t) = self.db.open_tree("branch_bodies") { let _ = t.clear(); }
    }

    /// Retour à `height` : les blocs au-dessus quittent la chaîne active (cible et dépenses à recalculer par l'appelant)
    fn truncate_to(&mut self, height: u64) {
        // I-1 : le repère du journal part d'abord (un arrêt en cours de route : journal reconstruit au démarrage),
        //       chaque bloc retiré emporte ses entrées, puis le repère revient sur le nouveau sommet
        if let Ok(j) = self.db.open_tree("l2_journal") { let _ = j.remove(Self::L2_JOURNAL_TIP); }
        for h in (height + 1)..=self.current_height {
            if let Some(b) = self.get_block_by_height(h) { self.unindex_l2_block(&b); }
            let _ = self.db.remove(h.to_be_bytes());
        }
        if let (Ok(j), Some(b)) = (self.db.open_tree("l2_journal"), self.get_block_by_height(height)) {
            if let Ok(tip) = bincode::serialize(&(height, b.header.hash)) { let _ = j.insert(Self::L2_JOURNAL_TIP, tip); }
        }
        let _ = self.db.flush();
        self.current_height = height;
    }

    /// Remet notre ancienne chaîne (sauvegardée dans "stale_blocks") au-dessus de l'ancêtre, puis oublie la sauvegarde
    fn restore_stale(&mut self, ancestor: u64) {
        self.restore_stale_l2(); // 3c-4d-2 : les microblocs mis de côté reviennent AVANT les blocs (stale_l2 jamais seul)
        self.truncate_to(ancestor);
        if let Ok(t) = self.db.open_tree("stale_blocks") {
            for b in t.iter().values().filter_map(|v| v.ok()).filter_map(|v| bincode::deserialize::<Block>(&v).ok()) {
                let _ = self.push_block(&b);
            }
            let _ = t.clear();
        }
        self.recalculate_target_from_scratch();
        self.rebuild_spent_cache();
        let _ = self.db.flush();
    }

    /// 3c-4d-2 : les microblocs dont le parent L1 est au-dessus de l'ancêtre (une fin de séquence, grâce à la règle 2.C)
    /// passent dans "stale_l2" : d'abord copiés sur disque, ensuite retirés de "l2_blocks" (un arrêt brutal n'en perd aucun)
    fn stash_l2_above(&self, ancestor: u64) -> Result<Vec<crate::block::MicroBlock>, String> {
        let l2 = self.db.open_tree("l2_blocks").map_err(|e| e.to_string())?;
        let stale = self.db.open_tree("stale_l2").map_err(|e| e.to_string())?;
        let mut moved = Vec::new();
        for item in l2.iter().rev() {
            let (k, v) = item.map_err(|e| e.to_string())?;
            let Ok(mb) = bincode::deserialize::<crate::block::MicroBlock>(&v) else { break };
            if self.header_entry(&mb.l1_parent_hash).map_or(false, |e| e.header.index <= ancestor) { break; }
            stale.insert(&k, v).map_err(|e| e.to_string())?;
            moved.push(mb);
        }
        self.db.flush().map_err(|e| e.to_string())?;
        for mb in &moved { l2.remove(mb.micro_index.to_be_bytes()).map_err(|e| e.to_string())?; }
        self.db.flush().map_err(|e| e.to_string())?;
        moved.reverse();
        Ok(moved)
    }

    /// 3c-4d-2 : remet les microblocs mis de côté dans "l2_blocks", puis oublie la sauvegarde
    fn restore_stale_l2(&self) {
        if let (Ok(l2), Ok(stale)) = (self.db.open_tree("l2_blocks"), self.db.open_tree("stale_l2")) {
            for (k, v) in stale.iter().filter_map(|r| r.ok()) { let _ = l2.insert(k, v); }
            let _ = self.db.flush();
            let _ = stale.clear();
            let _ = self.db.flush();
        }
    }

    /// 3c-4d-2 : la bascule a abouti, les microblocs de l'ancienne branche sont oubliés
    fn clear_stale_l2(&self) {
        if let Ok(t) = self.db.open_tree("stale_l2") { let _ = t.clear(); }
        let _ = self.db.flush();
    }

    /// BASCULE ATOMIQUE jusqu'au point de bascule : tous les corps présents et conformes, sinon rien ne bouge ;
    /// notre chaîne au-dessus de l'ancêtre est sauvegardée sur disque, puis chaque bloc passe la validation stricte.
    /// Un seul refus : l'ancienne chaîne est restaurée à l'identique. Ok : nos blocs remplacés (orphelins, pour la mempool).
    /// 3c-4d-2 : et les microblocs rattachés à ces blocs (mis de côté avant de recharger les dépenses, rendus en cas d'échec)
    pub fn switch_to_branch(&mut self, plan: &BranchPlan) -> Result<(Vec<Block>, Vec<crate::block::MicroBlock>), String> {
        fn load(t: &sled::Tree, h: &str) -> Result<Block, String> {
            let v = t.get(h.as_bytes()).map_err(|e| e.to_string())?.ok_or("corps manquant")?;
            bincode::deserialize(&v).map_err(|_| "corps illisible".to_string())
        }
        let n = plan.switch.saturating_sub(plan.ancestor) as usize;
        if n == 0 || n > plan.path.len() { return Err("plan de bascule incohérent".into()); }
        let bodies = self.db.open_tree("branch_bodies").map_err(|e| e.to_string())?;

        // 1. Tout est là et conforme aux en-têtes vérifiés, sinon on ne touche à rien
        let mut parent = self.hash_at(plan.ancestor).ok_or("ancêtre hors de notre chaîne")?;
        for h in &plan.path[..n] {
            let b = load(&bodies, h)?;
            self.check_body(&b, &parent)?;
            parent = b.header.hash;
        }

        // Mêmes messages que l'ancienne resolve_partial_fork : tous les nœuds affichent la même chose
        let reorg_depth = self.current_height.saturating_sub(plan.ancestor);
        if reorg_depth > 10 {
            println!("🛡️ [MESS] Réorganisation profonde ({}). Poids divisé par 2^{}", reorg_depth, (reorg_depth - 10).min(256));
        }
        println!("✅ [FORK] Poids supérieur validé. Lancement de la validation stricte des transactions...");

        // 2. Sauvegarde de notre chaîne au-dessus de l'ancêtre (sur disque : survit à un arrêt brutal), puis retour à l'ancêtre
        let old_work = self.chain_work();
        let stale = self.db.open_tree("stale_blocks").map_err(|e| e.to_string())?;
        stale.clear().map_err(|e| e.to_string())?;
        let mut orphans = Vec::new();
        for h in (plan.ancestor + 1)..=self.current_height {
            if let Some(b) = self.get_block_by_height(h) {
                stale.insert(h.to_be_bytes(), bincode::serialize(&b).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                orphans.push(b);
            }
        }
        self.db.flush().map_err(|e| e.to_string())?;
        let orphan_micro = match self.stash_l2_above(plan.ancestor) {
            Ok(m) => m,
            Err(e) => { self.restore_stale_l2(); let _ = stale.clear(); return Err(format!("mise de côté des microblocs impossible : {}", e)); }
        };
        if !orphan_micro.is_empty() {
            println!("♻️ [FORK] {} MicroBloc(s) L2 rattaché(s) à notre ancienne branche mis de côté.", orphan_micro.len());
        }
        self.truncate_to(plan.ancestor);
        self.recalculate_target_from_scratch();
        self.rebuild_spent_cache();

        // 3. Validation stricte, bloc par bloc (la PoW de toute la branche est prouvée par ses en-têtes)
        let tip = plan.ancestor + plan.path.len() as u64;
        for (i, h) in plan.path[..n].iter().enumerate() {
            let r = load(&bodies, h).and_then(|b| self.validate_and_add_external_block(b, tip));
            if let Err(e) = r {
                println!("❌ [FORK] Échec validation du bloc {}: {}", plan.ancestor + 1 + i as u64, e);
                println!("🔄 [FORK] Fraude détectée dans le corps des blocs. Rollback et restauration de l'ancienne chaîne...");
                self.restore_stale(plan.ancestor);
                self.clear_branch_bodies();
                return Err(format!("bloc {} refusé, ancienne chaîne restaurée : {}", h, e));
            }
        }
        if self.chain_work() <= old_work {
            println!("❌ [FORK] La chaîne n'est pas assez lourde.");
            println!("🔄 [FORK] Rollback et restauration de l'ancienne chaîne...");
            self.restore_stale(plan.ancestor);
            self.clear_branch_bodies();
            return Err("branche moins lourde une fois appliquée, ancienne chaîne restaurée".into());
        }
        self.clear_stale_l2(); // d'abord le L2 : stale_l2 n'existe jamais sans stale_blocks
        let _ = stale.clear();
        self.clear_branch_bodies();
        let _ = self.db.flush();
        println!("✅ [FORK] Réorganisation réussie ! Nouvelle hauteur: {}", self.current_height);
        Ok((orphans, orphan_micro))
    }

    /// Au démarrage : une bascule a-t-elle été coupée par un arrêt brutal ? Si notre chaîne ne pèse pas plus que
    /// l'ancienne sauvegardée, on la remet (la synchro reprendra) ; sinon la bascule avait abouti : on oublie la sauvegarde.
    fn recover_interrupted_switch(&mut self) {
        self.clear_branch_bodies(); // corps d'une synchro d'avant le redémarrage : inutiles
        let Ok(t) = self.db.open_tree("stale_blocks") else { return };
        // Sans sauvegarde L1, une sauvegarde L2 restante vient d'une bascule ABOUTIE (stale_l2 est vidé en premier) : oubliée
        let (Ok(Some((k, _))), Ok(Some((_, v)))) = (t.first(), t.last()) else { self.clear_stale_l2(); return };
        let ancestor = u64::from_be_bytes(<[u8; 8]>::try_from(k.as_ref()).unwrap_or([0; 8])).saturating_sub(1);
        let stale_work = bincode::deserialize::<Block>(&v).ok()
            .and_then(|b| self.header_entry(&b.header.hash)).map(|e| e.work()).unwrap_or_default();
        if self.chain_work() > stale_work {
            self.clear_stale_l2();
            let _ = t.clear();
            let _ = self.db.flush();
            return;
        }
        println!("♻️ [SYNC] Bascule interrompue : restauration de notre ancienne chaîne.");
        self.restore_stale(ancestor);
    }
	
    // 3c-3 : ÉLAGAGE des données L2. Le bloc qui passe sous L2_DATA_RETENTION_BLOCKS perd les étapes de ses ancrages :
    // sa fenêtre de contestation est close depuis longtemps. Les étapes sont hors du hash : tx_root et hash du bloc ne bougent pas.
    // ==========================================
    // 4a-3b : L'ÉTAT FINAL DES L2, TENU PAR LE NŒUD (arbre sled "l2state_<nom>", une seule définition : l2tree)
    // Quand la fenêtre de contestation d'un ancrage se ferme, ses étapes publiées (encore là : rétention = 2 × fenêtre)
    // sont rejouées sur l'état, qui doit retomber EXACTEMENT sur son utxo_root. Sinon (étapes élaguées, état manqué,
    // arrêt brutal en pleine écriture, réorganisation profonde) l'état est marqué « à récupérer » : jamais de faux état.
    // ==========================================

    /// L'état L2 du nœud et sa méta (None : ce L2 n'a encore aucun ancrage définitif ici)
    pub fn l2_state(&self, l2_name: &str) -> Option<(L2StateMeta, crate::l2tree::L2Tree<crate::l2tree::SledStore>)> {
        let meta = self.l2_state_meta(l2_name)?;
        let store = crate::l2tree::SledStore(self.db.open_tree(format!("l2state_{}", l2_name)).ok()?);
        // 4a-3d : magasin vierge = état en reconstruction : une lecture n'y écrit JAMAIS (with_store y poserait la sentinelle)
        if crate::l2tree::TreeStore::next_index(&store) == 0 { return None; }
        Some((meta, crate::l2tree::L2Tree::with_store(store).ok()?))
    }

    fn l2_state_meta(&self, l2_name: &str) -> Option<L2StateMeta> {
        let v = self.db.open_tree("l2state_meta").ok()?.get(l2_name.as_bytes()).ok()??;
        bincode::deserialize(&v).ok()
    }

    fn save_l2_state_meta(&self, l2_name: &str, meta: &L2StateMeta) -> Result<(), String> {
        let v = bincode::serialize(meta).map_err(|e| e.to_string())?;
        self.db.open_tree("l2state_meta").map_err(|e| e.to_string())?.insert(l2_name.as_bytes(), v).map_err(|e| e.to_string())?;
        self.db.flush().map(|_| ()).map_err(|e| e.to_string())
    }

    /// Le bloc `tip` vient d'entrer : les ancrages du bloc tip + 1 − UNPEG_DELAY_BLOCKS ne sont plus contestables
    fn advance_l2_states(&self, tip: u64) {
        let Some(at) = (tip + 1).checked_sub(UNPEG_DELAY_BLOCKS).filter(|h| *h >= 1) else { return };
        let Some(b) = self.get_block_by_height(at) else { return };
        if !b.transactions.iter().any(|t| matches!(t.tx_type, TransactionType::L2Anchor { .. })) { return; }
        let voided = self.voided();
        for tx in &b.transactions {
            let TransactionType::L2Anchor { l2_name, l2_height, utxo_root, trace_root, steps, .. } = &tx.tx_type else { continue };
            if voided.contains_key(&(l2_name.clone(), *l2_height)) { continue; }
            match self.apply_final_anchor(l2_name, *l2_height, &b.header.hash, utxo_root, trace_root, steps) {
                Ok(true) => println!("🗃️ [L2 ÉTAT] '{}' #{} définitif : état du nœud à jour ({} Flames).", l2_name, l2_height, utxo_root.sum),
                Ok(false) => {}
                Err(e) => println!("⚠️ [L2 ÉTAT] '{}' #{} : état à récupérer auprès des pairs ({}).", l2_name, l2_height, e),
            }
        }
    }

    /// Ok(true) : appliqué ; Ok(false) : déjà appliqué (bloc rejoué) ; Err : état marqué à récupérer
    fn apply_final_anchor(&self, l2_name: &str, l2_height: u64, block_hash: &str, utxo_root: &crate::l2tree::TreeRoot,
                          trace_root: &crate::l2trace::TraceRoot, steps: &[u8]) -> Result<bool, String> {
        let bad = |why: &str| -> Result<bool, String> {
            let _ = self.save_l2_state_meta(l2_name, &L2StateMeta { l2_height, block_hash: block_hash.to_string(), ok: false });
            Err(why.to_string())
        };
        if let Some(m) = self.l2_state_meta(l2_name) {
            if m.ok && m.l2_height == l2_height && m.block_hash == block_hash { return Ok(false); }
            if !m.ok { return Err("état déjà marqué à récupérer".into()); }
            if m.l2_height >= l2_height { return bad("un ancrage définitif a été remplacé (réorganisation profonde)"); }
        }
        // En cours : un arrêt brutal pendant l'écriture laisse ok = false
        self.save_l2_state_meta(l2_name, &L2StateMeta { l2_height, block_hash: block_hash.to_string(), ok: false })?;
        let Ok(store) = self.db.open_tree(format!("l2state_{}", l2_name)) else { return bad("arbre sled inaccessible") };
        let mut tree = match crate::l2tree::L2Tree::with_store(crate::l2tree::SledStore(store)) { Ok(t) => t, Err(e) => return bad(&e) };
        let published: Vec<crate::l2trace::Step> = if trace_root.len == 0 { Vec::new() } else {
            match bincode::deserialize(steps) { Ok(s) => s, Err(_) => return bad("étapes élaguées ou illisibles") }
        };
        if published.len() as u64 != trace_root.len { return bad("étapes élaguées ou incomplètes"); }
        if let Err(e) = crate::l2trace::replay(&mut tree, &published) { return bad(&e); }
        if tree.root() != *utxo_root { return bad("racine rejouée ≠ utxo_root ancré"); }
        self.save_l2_state_meta(l2_name, &L2StateMeta { l2_height, block_hash: block_hash.to_string(), ok: true })?;
        Ok(true)
    }

    // ==========================================
    // 4a-3d : RÉCUPÉRATION D'UN ÉTAT L2 AUPRÈS D'UN PAIR. Le pair ne fait que fournir les cases : l'état n'est adopté
    // que si la racine reconstruite égale l'utxo_root de NOTRE dernier ancrage définitif (le consensus juge, jamais le pair).
    // ==========================================

    /// Dernier ancrage DÉFINITIF (fenêtre close, non annulé) d'un L2 : (l2_height, hash du bloc, utxo_root).
    /// Même borne que advance_l2_states : le bloc `at` est définitif dès que la tête atteint at + UNPEG_DELAY_BLOCKS − 1.
    fn final_anchor(&self, l2_name: &str) -> Option<(u64, String, crate::l2tree::TreeRoot)> {
        let top = (self.current_height + 1).checked_sub(UNPEG_DELAY_BLOCKS)?;
        let voided = self.voided_anchors(l2_name);
        for i in (1..=top).rev() {
            let Some(b) = self.get_block_by_height(i) else { continue };
            for tx in b.transactions.iter().rev() {
                if let TransactionType::L2Anchor { l2_name: n, l2_height, utxo_root, .. } = &tx.tx_type {
                    if n == l2_name && !voided.contains(l2_height) { return Some((*l2_height, b.header.hash.clone(), utxo_root.clone())); }
                }
            }
        }
        None
    }

    /// Un état L2 marqué « à récupérer », et l'ancrage définitif qu'il doit rejoindre : (nom, l2_height, hash du bloc, utxo_root)
    pub fn l2_state_to_recover(&self) -> Option<(String, u64, String, crate::l2tree::TreeRoot)> {
        let metas = self.db.open_tree("l2state_meta").ok()?;
        for (k, v) in metas.iter().flatten() {
            let Ok(meta) = bincode::deserialize::<L2StateMeta>(&v) else { continue };
            if meta.ok { continue; }
            let name = String::from_utf8_lossy(&k).to_string();
            if let Some((h, hash, root)) = self.final_anchor(&name) { return Some((name, h, hash, root)); }
        }
        None
    }

    /// Répondeur : les cases de NOTRE état, seulement s'il est sûr ET exactement celui demandé (même ancrage, même bloc).
    /// (next_index, cases) ; next_index = 0 : « je n'ai pas cet état ». Lot vide : plus aucune case après `from`.
    pub fn l2_state_batch(&self, l2_name: &str, l2_height: u64, block_hash: &str, from: u64, max_bytes: usize) -> (u64, Vec<(u64, crate::l2tree::Leaf)>) {
        match self.l2_state(l2_name) {
            Some((m, etat)) if m.ok && m.l2_height == l2_height && m.block_hash == block_hash => (etat.root().next_index, etat.leaves_from(from, max_bytes)),
            _ => (0, Vec::new()),
        }
    }

    /// Ouvre la reconstruction : l'arbre de cet état (déjà marqué à récupérer, donc plus sûr) est VIDÉ puis rempli par lots
    pub fn begin_l2_state_rebuild(&self, l2_name: &str, next_index: u64) -> Result<crate::l2tree::Rebuild<crate::l2tree::SledStore>, String> {
        if self.l2_state_meta(l2_name).map_or(true, |m| m.ok) { return Err("cet état n'est pas à récupérer".into()); }
        let t = self.db.open_tree(format!("l2state_{}", l2_name)).map_err(|e| e.to_string())?;
        t.clear().map_err(|e| e.to_string())?;
        crate::l2tree::Rebuild::new(crate::l2tree::SledStore(t), next_index)
    }

    /// Termine. Ok(true) : adopté (racine = NOTRE utxo_root définitif) ; Ok(false) : notre chaîne a bougé, abandon sans faute du pair ;
    /// Err : racine fausse, le pair a menti. Sauf adoption, l'arbre est vidé (la méta reste « à récupérer »).
    pub fn finish_l2_state_rebuild(&self, l2_name: &str, l2_height: u64, block_hash: &str,
                                   rebuild: crate::l2tree::Rebuild<crate::l2tree::SledStore>) -> Result<bool, String> {
        let clear = || { if let Ok(t) = self.db.open_tree(format!("l2state_{}", l2_name)) { let _ = t.clear(); } };
        let Some((h, hash, root)) = self.final_anchor(l2_name) else { clear(); return Ok(false) };
        if h != l2_height || hash != block_hash || self.l2_state_meta(l2_name).map_or(true, |m| m.ok) { clear(); return Ok(false); }
        let tree = match rebuild.finish() { Ok(t) => t, Err(e) => { clear(); return Err(e); } };
        if tree.root() != root { clear(); return Err("racine reconstruite ≠ notre utxo_root définitif".into()); }
        self.save_l2_state_meta(l2_name, &L2StateMeta { l2_height, block_hash: block_hash.to_string(), ok: true })?;
        Ok(true)
    }

    fn prune_l2_data(&self, tip: u64) {
        let Some(h) = tip.checked_sub(L2_DATA_RETENTION_BLOCKS) else { return };
        let Some(mut old) = self.get_block_by_height(h) else { return };
        if old.transactions.iter().all(|tx| tx.l2_data_len() == 0) { return; }
        for tx in &mut old.transactions {
            if let TransactionType::L2Anchor { steps, .. } = &mut tx.tx_type { *steps = Vec::new(); }
        }
        if let Ok(v) = bincode::serialize(&old) { let _ = self.db.insert(h.to_be_bytes(), v); }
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

	/// I-D : déjà dépensé ? Le cache en RAM (microblocs, et ce qui y a été ajouté depuis le dernier démarrage)
	/// OU l'index des dépenses L1, borné à current_height. LA question unique : validate, prepare, microblocs, mempool.
	pub fn is_spent(&self, k: &str) -> bool {
		self.spent_key_images.contains(k)
			|| self.db.open_tree("spent_index").ok()
				.and_then(|t| t.get(k.as_bytes()).ok().flatten())
				.and_then(|v| v.as_ref().try_into().ok().map(u64::from_be_bytes))
				.map_or(false, |h| h <= self.current_height)
	}

	fn rebuild_spent_cache(&mut self) {
        self.spent_key_images.clear();
        
        // I-D : les dépenses L1 ne sont plus rechargées ici : l'index "spent_index" (tenu avec les blocs) les donne à is_spent.
        //       Le cache en RAM ne garde que les dépenses des microblocs (jusqu'à l'étape 5).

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
		// 3c-4b-3a : une seule définition de la graine (seed_height), synchro des en-têtes comprise
		let target_block = seed_height(height);
		let h = if target_block <= self.current_height { target_block } else { 0 };
		self.get_block_by_height(h).unwrap().header.hash.clone()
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
        // I-S : une lecture dans l'offre cumulée, au sommet de NOTRE chaîne (avant : toute la base relue, bloc par bloc)
        self.db.open_tree("supply_index").ok()
            .and_then(|sp| sp.get(self.current_height.to_be_bytes()).ok().flatten())
            .and_then(|v| v.as_ref().try_into().ok().map(u64::from_be_bytes))
            .unwrap_or(0)
    }

    // Mise à jour pour lire l'arbre Sled
    pub fn get_jackpot_info(&self, _target_height: u64) -> (u64, Vec<(String, String)>) {
        let mut tickets = Vec::new();
        let mut pot = 0u64;

        let mut valid_l1_hashes = std::collections::HashSet::new();

        // I-L : le tour en cours (début + cagnotte L1) lu dans l'index, puis les tickets du tour seulement
        //       (avant : toute la base relue, du plus récent au plus ancien, jusqu'au dernier LotteryPayout)
        let (start, l1_pot) = self.lottery_round_at(self.current_height);
        pot = pot.saturating_add(l1_pot);
        tickets.extend(self.lottery_round_tickets(start));
        // Les blocs L1 du tour (parents valides des microblocs) : seulement tant que l'ancien L2 existe
        if self.db.open_tree("l2_blocks").map_or(false, |t| !t.is_empty()) {
            for h in start.map_or(0, |(p, _)| p)..=self.current_height {
                if let Some(b) = self.get_block_by_height(h) { valid_l1_hashes.insert(b.header.hash.clone()); }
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
        let mut temp_spent_images = HashSet::new(); // I-D : seulement les dépenses de CE bloc (le reste : self.is_spent, sans copie) 
        
        // On garde 1 Mo de marge pour la Coinbase et les en-têtes
        let mut current_block_size = 1024 * 1024; 
        let mut current_l2_data = 0usize; // données L2 (étapes des ancrages) : budget à part 
		
        let immature_utxos = self.immature_utxos(current_height);
		
		let mut block_htlc_settled = HashSet::new();
		let mut block_anchored = HashSet::new();
		let mut block_challenged = HashSet::new();
		let mut block_output_ids = HashSet::new(); // L1-0b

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
				if let Err(e) = self.check_unstake_tx(tx, current_height, &mut block_anchored) {
					println!("⛔ Rejet {}", e);
					continue;
				}

				// Ancrage L2 - Même règle que le validateur (fonction unique)
				if let Err(e) = self.check_anchor_tx(tx, &mut block_anchored) {
					println!("⛔ Rejet {}", e);
					continue;
				}

				// Contestation L2 - Même règle que le validateur (fonction unique)
				if let Err(e) = self.check_challenge_tx(tx, current_height, &mut block_challenged) {
					println!("⛔ Rejet {}", e);
					continue;
				}

				// Sortie de secours L2 (4a-2) - Même règle que le validateur (fonction unique)
				if let Err(e) = self.check_exit_tx(tx, current_height) {
					println!("⛔ Rejet {}", e);
					continue;
				}

				// Inclusion forcée L2 (4b-2) - Même règle que le validateur (fonction unique)
				if let Err(e) = self.check_force_tx(tx, current_height, &mut block_anchored) {
					println!("⛔ Rejet {}", e);
					continue;
				}
				
				// Propriété : chaque input appartient à la racine de sa preuve (tx.owners)
				if let Err(e) = self.check_ownership(tx) {
					println!("⛔ Rejet {}", e);
					continue;
				}

				// L1-0b : chaque sortie porte un identifiant inédit - Même règle que le validateur (fonction unique)
				if let Err(e) = self.check_new_outputs(tx, &mut block_output_ids) {
					println!("⛔ Rejet {}", e);
					continue;
				}
				
				if let TransactionType::L2BridgeLock { l2_target_name, .. } = &tx.tx_type {
					if tx.outputs.is_empty() {
						println!("⛔ Rejet : Un L2BridgeLock doit contenir un output de verrouillage !");
						continue; 
					}

					// 4a-1 : même règle que validate (fonction unique) : pas de dépôt vers un L2 gelé
					if let Err(e) = self.check_deposit_tx(tx, current_height) {
						println!("⛔ Rejet {}", e);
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
                        if self.is_spent(&input.utxo_id) || temp_spent_images.contains(&input.utxo_id) {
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
                        if self.is_spent(&k) || temp_spent_images.contains(&k) {
                            println!("⛔ Rejet : Clé WOTS+ déjà utilisée dans ce bloc !");
                            double_spend = true;
                        }
                    }
                }

                if !double_spend && tx_inputs_valid {
                    // LE BOUCLIER DE TAILLE DU MINEUR : 32 Mo de L1, et à côté 32 Mo de données L2 (étapes des ancrages)
                    let l2_data = tx.l2_data_len();
                    let tx_size = (bincode::serialized_size(tx).unwrap_or(0) as usize).saturating_sub(l2_data);
                    if current_l2_data + l2_data > MAX_BLOCK_L2_DATA_BYTES {
                        println!("⚠️ [MEMPOOL] Budget de données L2 du bloc atteint : cet ancrage attendra le prochain bloc.");
                        continue;
                    }
                    if current_block_size + tx_size > MAX_BLOCK_SIZE_BYTES {
                        println!("⚠️ [MEMPOOL] Bloc plein ! (Limite de 32 Mo atteinte). Les transactions restantes attendront le prochain bloc.");
                        break; // On arrête de remplir le bloc !
                    }

                    current_block_size += tx_size; // On met à jour le poids
                    current_l2_data += l2_data;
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
                    // 3c-4b-0 : même définition que l'en-tête, cible du bloc précédent comprise (scellée et vérifiée)
                    let header_data = BlockHeader::share_pow_data(share_miner, share_height, *timestamp, &share_prev_hash, *nonce,
                        &previous_block.header.target_hex, &tx.public_key);
                    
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
            target_hex: crate::block::target_hex(&self.target), // 3c-4b-0 : scellée par la PoW, vérifiée par le consensus
            l2_root,
            tx_root: String::new(), 
            miner_address: miner_address.to_string(), // 3c-4a : scellée par la PoW, payée par la coinbase
        };

        let mut block = Block { header: new_header, transactions: valid_transactions };
		
        block.header.tx_root = block.calculate_tx_root();
		
        (block, self.target.clone(), l2_keys) 
    }
    
    
	// `branch_tip` : hauteur de la tête de la branche dont la PoW est DÉJÀ vérifiée (un bloc isolé : sa propre hauteur).
	// Seul un ancrage enterré sous L2_DATA_RETENTION_BLOCKS blocs de cette branche peut arriver sans ses étapes.
	pub fn validate_and_add_external_block(&mut self, block: Block, branch_tip: u64) -> Result<(), String> {
        // LE COUPERET DU POIDS : 32 Mo de L1, et à côté 32 Mo de données L2 (étapes des ancrages, hors hash)
        let l2_data: usize = block.transactions.iter().map(|tx| tx.l2_data_len()).sum();
        let block_size = (bincode::serialized_size(&block).unwrap_or(0) as usize).saturating_sub(l2_data);
		println!("🏋️ [POIDS] Le poids du bloc dans validate est de {} Ko.", block_size/ 1_024);
        if block_size > MAX_BLOCK_SIZE_BYTES {
            return Err(format!("❌ FRAUDE : Le bloc dépasse la limite de consensus stricte ({} Mo > 32 Mo) !", block_size / 1_024 / 1_024));
        }
        if l2_data > MAX_BLOCK_L2_DATA_BYTES {
            return Err(format!("❌ FRAUDE : {} Mo de données L2 dans le bloc ({} Mo max) !", l2_data / 1_024 / 1_024, MAX_BLOCK_L2_DATA_BYTES / 1_024 / 1_024));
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

		// 3c-4a : la coinbase paie le mineur de l'en-tête, et la PoW se vérifie sur l'en-tête SEUL
		if !block.coinbase_matches_header() {
			return Err("❌ FRAUDE : la coinbase (1ʳᵉ TX) doit payer l'adresse du mineur scellée dans l'en-tête.".into());
		}
		// 3c-4b-0 : la cible écrite dans l'en-tête est EXACTEMENT celle du consensus (les parts du bloc suivant s'y fient)
		if block.header.target_hex != crate::block::target_hex(&self.target) {
			return Err("❌ FRAUDE : target_hex de l'en-tête ≠ cible du consensus.".into());
		}
		// 3c-4c : un en-tête DÉJÀ dans l'index a déjà prouvé son travail (l'index ne reçoit que des en-têtes vérifiés :
		// push_block d'un bloc validé, store_branch d'en-têtes passés par verify_header). On relit son hash au lieu de
		// refaire RandomX (≈ 1 s et un cache de 256 Mo par bloc). Cible et difficulté restent contrôlées ci-dessous.
		let indexed = self.header_entry(&block.header.hash).map_or(false, |e| e.header.pow_data() == block.header.pow_data());
		let hash_bytes = if indexed {
			hex::decode(&block.header.hash).map_err(|_| "Hash illisible.")?
		} else {
			let flags = randomx_rs::RandomXFlag::get_recommended_flags();
			let seed = self.get_epoch_seed(block.header.index);
			let cache = randomx_rs::RandomXCache::new(flags, seed.as_bytes()).map_err(|_| "Erreur Cache")?;
			let vm = randomx_rs::RandomXVM::new(flags, Some(cache.clone()), None).map_err(|_| "Erreur VM")?;
			vm.calculate_hash(block.header.pow_data().as_bytes()).map_err(|_| "Erreur calcul")?
		};
		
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
        
        // 3c-4c : la VM des parts n'est construite qu'à la PREMIÈRE part du bloc (un bloc sans part ne paie aucun cache RandomX)
        let mut share_vm: Option<randomx_rs::RandomXVM> = None;
		
		let mut block_htlc_settled = HashSet::new();
		let mut block_anchored = HashSet::new();
		let mut block_challenged = HashSet::new();
		let mut block_output_ids = HashSet::new(); // L1-0b

        for tx in &block.transactions {
			// L1-0b : chaque sortie (coinbase comprise) porte un identifiant inédit
			self.check_new_outputs(tx, &mut block_output_ids)?;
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
                    if self.is_spent(&input.utxo_id) || !block_key_images.insert(input.utxo_id.clone()) {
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

				// L'adresse du mineur verrouille l'intégrité de la part (3c-4b-0 : même définition que l'en-tête)
				let header_data = BlockHeader::share_pow_data(share_miner, share_height, *timestamp, &share_prev_hash, *nonce,
					&last_block.header.target_hex, &tx.public_key);
				
				if share_vm.is_none() {
					let flags = randomx_rs::RandomXFlag::get_recommended_flags();
					let share_cache = randomx_rs::RandomXCache::new(flags, share_seed.as_bytes()).map_err(|_| "Erreur Cache Part")?;
					share_vm = Some(randomx_rs::RandomXVM::new(flags, Some(share_cache), None).map_err(|_| "Erreur VM Part")?);
				}
				let hash_bytes = share_vm.as_ref().ok_or("Erreur VM Part")?.calculate_hash(header_data.as_bytes()).map_err(|_| "Erreur VM P2Pool")?;
				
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
				if self.is_spent(&ki) || !block_key_images.insert(ki) {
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
			self.check_unstake_tx(&tx, current_height, &mut block_anchored)?;
			
			if let TransactionType::L2BridgeLock { l2_target_name, .. } = &tx.tx_type {
				if tx.outputs.is_empty() {
					return Err("⛔ Rejet : Un L2BridgeLock doit contenir un output de verrouillage !".into());
				}

				// 4a-1 : même règle que prepare_block_template (fonction unique) : pas de dépôt vers un L2 gelé
				self.check_deposit_tx(&tx, current_height)?;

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
				// 4c : l'échéance du dépôt
				println!("📥 [DÉPÔT EN ATTENTE] '{}' : le séquenceur a {} blocs pour le créditer, sinon le L2 gèle.", l2_target_name, DEPOSIT_DELAY_BLOCKS);
			}
			
            if let TransactionType::L2Anchor { l2_name, l2_height, state_root, l2_total, .. } = &tx.tx_type {
                let buried = current_height + L2_DATA_RETENTION_BLOCKS <= branch_tip;
                self.check_anchor(tx, &mut block_anchored, !(buried && tx.l2_data_len() == 0))?;
                println!("🔗 [INTEROPÉRABILITÉ] État '{}' #{} ancré par le Séquenceur VRF légitime ! (Root: {}, 1:1 = {} Flames)", l2_name, l2_height, state_root, l2_total);
                // 4b-2 : les inclusions forcées que cet ancrage satisfait
                if let TransactionType::L2Anchor { forced, .. } = &tx.tx_type {
                    if !forced.is_empty() { println!("📣 [INCLUSION FORCÉE] '{}' #{} satisfait {} inclusion(s) forcée(s).", l2_name, l2_height, forced.len()); }
                }
            }

            if let TransactionType::L2Challenge { l2_name, l2_height, .. } = &tx.tx_type {
                self.check_challenge_tx(tx, current_height, &mut block_challenged)?;
                println!("⚖️ [CONTESTATION] Ancrage '{}' #{} condamné : fraude prouvée.", l2_name, l2_height);
            }

            // 4a-2 : même règle que prepare_block_template (fonction unique)
            if let TransactionType::L2Exit { l2_name, .. } = &tx.tx_type {
                self.check_exit_tx(tx, current_height)?;
                println!("🚪 [SORTIE DE SECOURS] '{}' gelé : {} Flames rendus sur le L1.", l2_name, tx.outputs.first().map_or(0, |o| o.amount));
            }

            // 4b-2 : même règle que prepare_block_template (fonction unique)
            if let TransactionType::L2ForceTx { l2_name, .. } = &tx.tx_type {
                let buried = current_height + L2_DATA_RETENTION_BLOCKS <= branch_tip; // 4b-3a : même exemption que les ancrages
                self.check_force(tx, current_height, &mut block_anchored, !buried)?;
                println!("📣 [INCLUSION FORCÉE] '{}' : une transaction L2 est gravée sur le L1, le séquenceur a {} blocs pour l'inclure.", l2_name, FORCE_DELAY_BLOCKS);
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

        // I-D : plus d'insertion en RAM : push_block (juste en dessous) inscrit ces dépenses dans "spent_index"
        
        // 3c-4b-0 : target_hex est vérifié plus haut, plus rien à compléter
        let _ = self.push_block(&block);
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
        //    3c-4d-1 : seulement s'il est IDENTIQUE. Un autre microbloc au même index est un conflit, jamais un succès.
        if let Ok(Some(existing)) = l2_tree.get(&key) {
            if bincode::serialize(&micro_block).map_or(false, |v| v == existing.to_vec()) {
                return Ok(());
            }
            return Err(format!("❌ FRAUDE L2 : Conflit à l'index {} (un autre MicroBloc y est déjà gravé) !", micro_block.micro_index));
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

                // Règle 2.C (3c-4d-1) : le parent L1 ne recule jamais (hauteur ≥ celle du parent du microbloc précédent)
                let parent_height = |h: &str| self.header_entry(h).map(|e| e.header.index);
                if let (Some(new_h), Some(last_h)) = (parent_height(&micro_block.l1_parent_hash), parent_height(&last_mb.l1_parent_hash)) {
                    if new_h < last_h {
                        return Err(format!("❌ FRAUDE L2 : Parent L1 qui recule (hauteur {} < {}) !", new_h, last_h));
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
        //    3c-4d-1 : sur NOTRE chaîne principale, à N'IMPORTE QUELLE profondeur (un nœud absent 6 mois rattrape tout le L2).
        //    La fraîcheur (10 derniers blocs) n'est plus du consensus : c'est la politique de relais du gossip.
        let parent_block = self.on_active_chain(&micro_block.l1_parent_hash).ok_or("❌ L2 : Parent L1 introuvable sur notre chaîne principale.")?;
        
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

        // L1-0b : chaque sortie (MicroCoinbase comprise) porte un identifiant inédit
        let mut mb_output_ids = HashSet::new();
        for tx in &micro_block.transactions { self.check_new_outputs(tx, &mut mb_output_ids)?; }

        let mut expected_fees = 0u64;
        let mut temp_spent = std::collections::HashSet::new();

        for tx in micro_block.transactions.iter().skip(1) {
            if !tx.is_valid() {
                return Err("❌ FRAUDE L2 : Transaction interne invalide (Maths ou Signature).".into());
            }
            // Une contestation saisit une caution : elle ne se juge que sur le L1 (check_challenge_tx), jamais ici
            if matches!(tx.tx_type, TransactionType::L2Challenge { .. }) {
                return Err("❌ FRAUDE L2 : une contestation n'a rien à faire dans un MicroBloc.".into());
            }
			
			// MARQUER L'UTXO COMME DÉPENSÉ
            for input in &tx.inputs {
                if self.is_spent(&input.utxo_id) || temp_spent.contains(&input.utxo_id) {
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
                if self.is_spent(&ki) || temp_spent.contains(&ki) {
                    return Err("❌ FRAUDE L2 : Double dépense UTXO détectée dans le MicroBloc !".into());
                }
                temp_spent.insert(ki);
            }
        }

        // 8. MICRO-COINBASE : structure EXACTE, payée au mineur du bloc L1 parent (Pas de planche à billets !)
        //    L'adresse du mineur est scellée dans le PoW du parent : impossible à usurper.
        let miner_address = parent_block.header.miner_address.clone();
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
        // Cible du PROCHAIN bloc i = current_height + 1 (3c-4b-1 : une seule définition, next_target)
        let i = self.current_height + 1;
        if i < 2 { return; }
        let start = i.saturating_sub(FENETRE_DIFFICULTY as u64);
        let window: Vec<i64> = (start..i).map(|h| self.get_block_by_height(h).unwrap().header.timestamp).collect();
        self.target = next_target(&self.target, &window);
    }
    
    pub fn recalculate_target_from_scratch(&mut self) {
        // MÊME définition que update_target (next_target) : un nœud redémarré calcule EXACTEMENT la cible d'un nœud resté allumé.
        // 3c-4b-1 : fenêtre GLISSANTE, chaque bloc n'est lu qu'UNE fois (avant : jusqu'à 2 × 720 lectures par hauteur)
        let mut target = BigUint::from_bytes_be(&[0xFF; 32]) >> INITIAL_DIFFICULTY_SHIFT;
        let mut window: std::collections::VecDeque<i64> = std::collections::VecDeque::new();
        for h in 0..=self.current_height {
            window.push_back(self.get_block_by_height(h).unwrap().header.timestamp);
            if window.len() > FENETRE_DIFFICULTY { window.pop_front(); }
            // Cible du bloc i = h + 1 : horodatages des blocs max(0, i − FENETRE)..=h
            if h + 1 >= 2 { target = next_target(&target, window.make_contiguous()); }
        }
        self.target = target;
    }
    
    pub fn calculate_total_work(chain_to_measure: &[Block]) -> (BigUint, bool) {
        let max_target = num_bigint::BigUint::from_bytes_be(&[0xFF; 32]);
        let mut current_target = &max_target >> INITIAL_DIFFICULTY_SHIFT;
        let mut total_work = num_bigint::BigUint::from(0u32);
        let mut is_pow_valid = true;
        let stamps: Vec<i64> = chain_to_measure.iter().map(|b| b.header.timestamp).collect();

        for i in 0..chain_to_measure.len() {
            // 3c-4b-1 : MÊME définition que update_target (next_target)
            if i >= 2 {
                current_target = next_target(&current_target, &stamps[i.saturating_sub(FENETRE_DIFFICULTY)..i]);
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
        //    L1-1 : une lecture dans l'index des sorties, bornée à current_height comme l'ancien parcours des blocs
        if let Ok(Some(v)) = self.db.open_tree("utxo_index").and_then(|u| u.get(utxo_id.as_bytes())) {
            if let Ok((h, out)) = bincode::deserialize::<(u64, TransactionOutput)>(&v) {
                if h <= self.current_height { return Some(out); }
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
    use crate::l2trace::{deposit_id, trace_root, trace_path, Step, StepKind, TraceBuilder, TraceRoot, EXIT_PREFIX};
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
            nonce: 0, target_hex: String::new(), l2_root: String::new(), tx_root: String::new(), miner_address: String::new() }, transactions }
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
        anchor_f(keys, leaf, l2_height, prev_root, state_root, l1_height, l2_total, utxo_root, trace_root, withdrawals, vec![])
    }

    /// 4b-2 : le même ancrage, qui déclare (et signe) les inclusions forcées qu'il satisfait
    fn anchor_f(keys: &mut wots::HyperKeys, leaf: u64, l2_height: u64, prev_root: &str, state_root: &str, l1_height: u64, l2_total: u64,
                utxo_root: &TreeRoot, trace_root: &TraceRoot, withdrawals: Vec<TransactionOutput>, forced: Vec<String>) -> Transaction {
        let msg = crate::transaction::anchor_message("WNS", l2_height, prev_root, state_root, l1_height, l2_total, utxo_root, trace_root, &withdrawals, &forced);
        let sig = keys.sign(leaf, &msg, |_| false, |_| true).unwrap();
        let unpeg = withdrawals.len() as u16;
        tx(TransactionType::L2Anchor { l2_name: "WNS".into(), l2_height, prev_root: prev_root.into(), state_root: state_root.into(),
            l1_height, l2_total, utxo_root: utxo_root.clone(), trace_root: trace_root.clone(),
            sequencer_signature: serde_json::to_string(&sig).unwrap(), unpeg, forced,
            steps: bincode::serialize(&Vec::<Step>::new()).unwrap() }, vec![], withdrawals) // trace vide publiée
    }

    /// L'ancrage publie SES étapes (option A)
    fn publish(mut a: Transaction, steps: &[Step]) -> Transaction {
        if let TransactionType::L2Anchor { steps: data, .. } = &mut a.tx_type { *data = bincode::serialize(steps).unwrap(); }
        a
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
        let caution = tx(TransactionType::L2Stake { l2_name: "WNS".into(), sequencer_pubkey: r.clone() }, vec![],
            vec![TransactionOutput { stealth_address: "L2_STAKE_cle".into(), kyber_capsule: "caution_1".into(), aes_vault: "1000".into(), amount: 1_000 }]);
        chain.push_block(&block(1, vec![caution, lock])).unwrap();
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
        let steps1 = b.steps.clone();
        drop(b);

        let genesis = crate::transaction::L2_GENESIS_ROOT;
        let a1 = publish(anchor(&mut seq, 0, 1, genesis, "etat_1", 1, 5, &u1, &t1, vec![]), &steps1);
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
        let a2 = publish(anchor(&mut seq, 1, 2, "etat_1", "etat_2", 2, 3, &u2, &t2, vec![retrait]), &steps2);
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
    fn contestation_d_un_ancrage_frauduleux() {
        let path = std::env::temp_dir().join(format!("wattcoin_challenge_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();

        let mut seq = wots::HyperKeys::new(&[9u8; 32], 0);
        let r = hex::encode(seq.root());
        let user_addr = format!("kyberB64.{}", hex::encode([3u8; 32]));
        let mut voleur_keys = wots::HyperKeys::new(&[6u8; 32], 0);
        let voleur = format!("kyberB64.{}", hex::encode(voleur_keys.root()));
        let lock = tx(TransactionType::L2BridgeLock { l2_target_name: "WNS".into(), l2_receiver_pubkey: user_addr }, vec![],
            vec![TransactionOutput { stealth_address: "BRIDGE_L2_WNS".into(), kyber_capsule: "depot_1".into(), aes_vault: "5".into(), amount: 5 }]);
        let caution = tx(TransactionType::L2Stake { l2_name: "WNS".into(), sequencer_pubkey: r.clone() }, vec![],
            vec![TransactionOutput { stealth_address: "L2_STAKE_cle".into(), kyber_capsule: "caution_1".into(), aes_vault: "1000".into(), amount: 1_000 }]);
        chain.push_block(&block(1, vec![caution, lock])).unwrap();

        // Le séquenceur détourne le dépôt vers lui : même montant, autre propriétaire (le 1:1 n'y voit rien)
        let mut detourne = chain.l2_deposits("WNS", 1)[0].clone();
        detourne.stealth_address = voleur.clone();
        let mut tree = L2Tree::new();
        let mut b = TraceBuilder::new(&mut tree, 0);
        b.deposit(detourne).unwrap();
        // … puis l'encaisse : 2 Flames retirées vers le L1, 3 gardées sur le L2
        let mut vol = Transaction { tx_type: TransactionType::Standard,
            inputs: vec![TransactionInput { utxo_id: deposit_id("WNS", 0), amount: 5, source_height: 0, owner_otp: String::new(), owner: 0 }],
            outputs: vec![
                TransactionOutput { stealth_address: format!("{}{}", EXIT_PREFIX, voleur), kyber_capsule: "sortie_vol".into(), aes_vault: String::new(), amount: 2 },
                TransactionOutput { stealth_address: voleur.clone(), kyber_capsule: "reste_vol".into(), aes_vault: String::new(), amount: 3 }],
            fee: 0, wots_signature: None, public_key: String::new(),
            owners: vec![crate::transaction::OwnerProof { root: hex::encode(voleur_keys.root()), signature: None }] };
        let m = vol.hash_data();
        vol.owners[0].signature = Some(voleur_keys.sign(0, &m, |_| false, |_| true).unwrap());
        b.tx(vol).unwrap();
        let steps = b.steps.clone();
        drop(b);
        let (u1, t1) = (steps.last().unwrap().root_after.clone(), trace_root(&steps));
        let retrait = TransactionOutput { stealth_address: voleur.clone(), kyber_capsule: crate::transaction::unpeg_capsule("WNS", 1, 0),
            aes_vault: "2".into(), amount: 2 };
        let a1 = publish(anchor(&mut seq, 0, 1, crate::transaction::L2_GENESIS_ROOT, "etat_1", 1, 3, &u1, &t1, vec![retrait]), &steps);
        assert!(chain.check_anchor_tx(&a1, &mut HashSet::new()).is_err()); // 3c-2 : le dépôt détourné est refusé dès l'ancrage
        // Le juge reste la défense de secours : on grave l'ancrage de force pour l'éprouver
        chain.push_block(&block(2, vec![a1])).unwrap();

        let reporter = format!("kyberB64.{}", hex::encode([8u8; 32]));
        let sp0 = StepProof { step: steps[0].clone(), path: trace_path(&steps, 0) };
        let proof = FraudProof::BadDeposit { s: sp0.clone() };
        // La révélation saisit la caution (1 000) : 10 au dénonciateur, 990 au loto
        let reveal = |p: &FraudProof, who: &str| tx(TransactionType::L2Challenge { l2_name: "WNS".into(), l2_height: 1,
            proof: bincode::serialize(p).unwrap(), reporter: who.into() },
            vec![TransactionInput { utxo_id: "caution_1".into(), amount: 1_000, source_height: 1, owner_otp: String::new(), owner: 0 }],
            vec![TransactionOutput { stealth_address: who.into(), kyber_capsule: "prime".into(), aes_vault: "10".into(), amount: 10 },
                 TransactionOutput { stealth_address: "LOTTERY_RESERVE".into(), kyber_capsule: "loto".into(), aes_vault: "990".into(), amount: 990 }]);
        let commit = |p: &FraudProof, who: &str| tx(TransactionType::L2ChallengeCommit {
            commitment: crate::l2fraud::commitment(p, who) }, vec![], vec![]);

        // Sans engagement gravé : refusée, même vraie
        assert!(chain.check_challenge_tx(&reveal(&proof, &reporter), 3, &mut HashSet::new()).is_err());
        chain.push_block(&block(3, vec![commit(&proof, &reporter)])).unwrap();

        // Engagement gravé : recevable, une seule fois par bloc
        let mut deja = HashSet::new();
        assert!(chain.check_challenge_tx(&reveal(&proof, &reporter), 4, &mut deja).is_ok());
        assert!(chain.check_challenge_tx(&reveal(&proof, &reporter), 4, &mut deja).is_err());
        // Recopiée par un autre, sans SON engagement : refusée
        assert!(chain.check_challenge_tx(&reveal(&proof, &voleur), 4, &mut HashSet::new()).is_err());
        // Une preuve qui ne prouve rien, même engagée : refusée
        let rien = FraudProof::BadFirst { s: sp0 };
        chain.push_block(&block(4, vec![commit(&rien, &reporter)])).unwrap();
        assert!(chain.check_challenge_tx(&reveal(&rien, &reporter), 5, &mut HashSet::new()).is_err());
        // Fenêtre close : les retraits de l'ancrage (bloc 2) seraient déjà mûrs
        assert!(chain.check_challenge_tx(&reveal(&proof, &reporter), 2 + UNPEG_DELAY_BLOCKS, &mut HashSet::new()).is_err());
        // Ancrage inexistant
        let mut ailleurs = reveal(&proof, &reporter);
        if let TransactionType::L2Challenge { l2_height, .. } = &mut ailleurs.tx_type { *l2_height = 2; }
        assert!(chain.check_challenge_tx(&ailleurs, 5, &mut HashSet::new()).is_err());

        // La caution doit être saisie en entier, et répartie 1 % / 99 %
        let mut sans_caution = reveal(&proof, &reporter); sans_caution.inputs.clear();
        assert!(chain.check_challenge_tx(&sans_caution, 5, &mut HashSet::new()).is_err());
        let mut gourmand = reveal(&proof, &reporter); gourmand.outputs[0].amount = 11; gourmand.outputs[0].aes_vault = "11".into();
        assert!(chain.check_challenge_tx(&gourmand, 5, &mut HashSet::new()).is_err());
        assert_eq!(chain.anchor_signer("WNS", 1), Some(r.clone()));

        // Gravée : l'ancrage #1 est annulé, plus personne ne peut le contester
        chain.push_block(&block(5, vec![reveal(&proof, &reporter)])).unwrap();
        assert!(chain.voided_anchors("WNS").contains(&1));
        // La caution est partie : le condamné n'est plus éligible, le loto a ses 990
        assert!(chain.active_sequencers("WNS").is_empty());
        assert_eq!(chain.get_jackpot_info(6).0, 990);
        assert!(chain.check_challenge_tx(&reveal(&proof, &reporter), 6, &mut HashSet::new()).is_err());

        // Annulé : le retrait du voleur ne mûrira jamais, la réserve garde l'argent, l'état revient au dernier ancrage valide
        let id = crate::transaction::unpeg_capsule("WNS", 1, 0);
        assert!(chain.immature_utxos(1_000).contains(&id));
        assert_eq!(chain.bridge_reserve("WNS", 5), 5);
        let genesis = crate::transaction::L2_GENESIS_ROOT;
        assert_eq!(chain.last_anchor("WNS"), (0, genesis.to_string(), 0, 0));
        assert_eq!(chain.last_utxo_root("WNS"), L2Tree::new().root());

        // Le L2 repart du dernier état valide, sous un NOUVEAU numéro (#2) : #1 ne resservira jamais
        let mut tree = L2Tree::new();
        let mut b = TraceBuilder::new(&mut tree, 0);
        b.deposit(chain.l2_deposits("WNS", 1)[0].clone()).unwrap();
        let (u2, t2) = (b.steps.last().unwrap().root_after.clone(), trace_root(&b.steps));
        let steps2 = b.steps.clone();
        drop(b);
        let mut seq2 = wots::HyperKeys::new(&[10u8; 32], 0);
        chain.push_block(&block(6, vec![stake(&hex::encode(seq2.root()), "caution_2")])).unwrap();
        assert!(chain.check_anchor_tx(&publish(anchor(&mut seq2, 0, 2, genesis, "etat_2", 1, 5, &u2, &t2, vec![]), &steps2), &mut HashSet::new()).is_ok());
        assert!(chain.check_anchor_tx(&anchor(&mut seq2, 1, 1, genesis, "etat_2", 1, 5, &u2, &t2, vec![]), &mut HashSet::new()).is_err());

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn unstake_bloque_tant_que_l_ancrage_est_contestable() {
        let path = std::env::temp_dir().join(format!("wattcoin_unstake_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();

        // Une caution, retirable par la clé WOTS+ "cle" (son adresse L2_STAKE_<cle>), pour le séquenceur R
        let mut seq = wots::HyperKeys::new(&[9u8; 32], 0);
        let cle = vec![7u8; 32];
        let caution = tx(TransactionType::L2Stake { l2_name: "WNS".into(), sequencer_pubkey: hex::encode(seq.root()) }, vec![],
            vec![TransactionOutput { stealth_address: format!("L2_STAKE_{}", hex::encode(&cle)), kyber_capsule: "caution_1".into(), aes_vault: String::new(), amount: 1 }]);
        chain.push_block(&block(1, vec![caution])).unwrap();

        let mut unstake = tx(TransactionType::L2Unstake { l2_name: "WNS".into() },
            vec![TransactionInput { utxo_id: "caution_1".into(), amount: 1, source_height: 1, owner_otp: String::new(), owner: 0 }], vec![]);
        unstake.wots_signature = Some(wots::WotsSignature { index: 0, public_key: cle.clone(), signature_bytes: vec![] });

        // Jamais ancré : libre de partir
        assert!(chain.check_unstake_tx(&unstake, 2, &mut HashSet::new()).is_ok());

        // Ancrage et unstake du même L2 dans un même bloc : refusé, dans les deux ordres
        let genesis = crate::transaction::L2_GENESIS_ROOT;
        let a1 = anchor(&mut seq, 0, 1, genesis, "etat_1", 1, 0, &L2Tree::new().root(), &trace_root(&[]), vec![]);
        let mut meme_bloc = HashSet::new();
        assert!(chain.check_anchor_tx(&a1, &mut meme_bloc).is_ok());
        assert!(chain.check_unstake_tx(&unstake, 2, &mut meme_bloc).is_err());
        let mut meme_bloc = HashSet::new();
        assert!(chain.check_unstake_tx(&unstake, 2, &mut meme_bloc).is_ok());
        assert!(chain.check_anchor_tx(&a1, &mut meme_bloc).is_err());

        // R a signé l'ancrage du bloc 2 : sa caution reste saisissable pendant toute la fenêtre de contestation
        chain.push_block(&block(2, vec![a1])).unwrap();
        assert_eq!(chain.last_anchor_block_by("WNS", &seq.root()), Some(2));
        assert!(chain.check_unstake_tx(&unstake, 3, &mut HashSet::new()).is_err());
        assert!(chain.check_unstake_tx(&unstake, 2 + UNPEG_DELAY_BLOCKS - 1, &mut HashSet::new()).is_err());
        // Fenêtre close (plus aucune contestation possible) : la caution se libère
        assert!(chain.check_unstake_tx(&unstake, 2 + UNPEG_DELAY_BLOCKS, &mut HashSet::new()).is_ok());

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn ancrage_publie_ses_etapes() {
        let path = std::env::temp_dir().join(format!("wattcoin_da_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();

        let mut seq = wots::HyperKeys::new(&[9u8; 32], 0);
        let user_addr = format!("kyberB64.{}", hex::encode([3u8; 32]));
        let lock = tx(TransactionType::L2BridgeLock { l2_target_name: "WNS".into(), l2_receiver_pubkey: user_addr }, vec![],
            vec![TransactionOutput { stealth_address: "BRIDGE_L2_WNS".into(), kyber_capsule: "depot_1".into(), aes_vault: "5".into(), amount: 5 }]);
        chain.push_block(&block(1, vec![stake(&hex::encode(seq.root()), "caution_1"), lock])).unwrap();

        let mut tree = L2Tree::new();
        let mut b = TraceBuilder::new(&mut tree, 0);
        b.deposit(chain.l2_deposits("WNS", 1)[0].clone()).unwrap();
        let steps = b.steps.clone();
        drop(b);
        let (u1, t1) = (steps[0].root_after.clone(), trace_root(&steps));
        let genesis = crate::transaction::L2_GENESIS_ROOT;
        let a1 = publish(anchor(&mut seq, 0, 1, genesis, "etat_1", 1, 5, &u1, &t1, vec![]), &steps);
        assert!(chain.check_anchor_tx(&a1, &mut HashSet::new()).is_ok());
        assert_eq!(a1.l2_data_len() as u64, bincode::serialized_size(&steps).unwrap());

        // Étapes absentes : invalide, même bien signé (personne ne pourrait le contester)
        let mut cache = a1.clone();
        if let TransactionType::L2Anchor { steps, .. } = &mut cache.tx_type { steps.clear(); }
        assert!(chain.check_anchor_tx(&cache, &mut HashSet::new()).is_err());
        // Étapes d'une AUTRE trace (dépôt gonflé) : ne correspondent pas à trace_root
        let mut autre = steps.clone();
        if let StepKind::Deposit { output, .. } = &mut autre[0].kind { output.amount = 1_000; }
        assert!(chain.check_anchor_tx(&publish(a1.clone(), &autre), &mut HashSet::new()).is_err());
        // Un octet de trop : encodage non canonique
        let mut gras = a1.clone();
        if let TransactionType::L2Anchor { steps, .. } = &mut gras.tx_type { steps.push(0); }
        assert!(chain.check_anchor_tx(&gras, &mut HashSet::new()).is_err());

        // Les étapes sont HORS du hash : sans elles (bloc élagué), même hash de TX, même tx_root
        assert_eq!(cache.hash_data(), a1.hash_data());
        assert_eq!(cache.l2_data_len(), 0);
        assert_eq!(block(2, vec![cache]).calculate_tx_root(), block(2, vec![a1]).calculate_tx_root());

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn trace_incoherente_refusee_des_l_ancrage() {
        let path = std::env::temp_dir().join(format!("wattcoin_struct_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();

        let mut seq = wots::HyperKeys::new(&[9u8; 32], 0);
        let mut user = wots::HyperKeys::new(&[3u8; 32], 0);
        let user_addr = format!("kyberB64.{}", hex::encode(user.root()));
        let lock = tx(TransactionType::L2BridgeLock { l2_target_name: "WNS".into(), l2_receiver_pubkey: user_addr.clone() }, vec![],
            vec![TransactionOutput { stealth_address: "BRIDGE_L2_WNS".into(), kyber_capsule: "depot_1".into(), aes_vault: "5".into(), amount: 5 }]);
        chain.push_block(&block(1, vec![stake(&hex::encode(seq.root()), "caution_1"), lock])).unwrap();

        // La trace honnête : le dépôt, puis 2 Flames retirées vers le L1 (3 restent sur le L2)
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
        let mut tree = L2Tree::new();
        let mut b = TraceBuilder::new(&mut tree, 0);
        b.deposit(chain.l2_deposits("WNS", 1)[0].clone()).unwrap();
        b.tx(t).unwrap();
        let steps = b.steps.clone();
        drop(b);
        let u = steps[1].root_after.clone();
        let retrait = TransactionOutput { stealth_address: dest.clone(), kyber_capsule: crate::transaction::unpeg_capsule("WNS", 1, 0),
            aes_vault: "2".into(), amount: 2 };
        let genesis = crate::transaction::L2_GENESIS_ROOT;
        // Un ancrage BIEN SIGNÉ par le séquenceur élu, étapes publiées et conformes à trace_root
        let ancre = |seq: &mut wots::HyperKeys, leaf: u64, u: &TreeRoot, s: &[Step], w: TransactionOutput|
            publish(anchor(seq, leaf, 1, genesis, "etat_1", 1, 3, u, &trace_root(s), vec![w]), s);
        assert!(chain.check_anchor_tx(&ancre(&mut seq, 0, &u, &steps, retrait.clone()), &mut HashSet::new()).is_ok());

        // Retrait payé sur le L1 ailleurs que la sortie EXIT_ de la trace
        let mut ailleurs = retrait.clone(); ailleurs.stealth_address = format!("kyberB64.{}", hex::encode([5u8; 32]));
        assert!(chain.check_anchor_tx(&ancre(&mut seq, 1, &u, &steps, ailleurs), &mut HashSet::new()).is_err());
        // Arbre déclaré ≠ arrivée de la trace (même somme : le 1:1 n'y voit rien)
        let mut autre = u.clone(); autre.next_index += 1;
        assert!(chain.check_anchor_tx(&ancre(&mut seq, 2, &autre, &steps, retrait.clone()), &mut HashSet::new()).is_err());
        // Deux étapes qui ne s'enchaînent pas
        let mut casse = steps.clone(); casse[1].root_before.next_index += 1;
        assert!(chain.check_anchor_tx(&ancre(&mut seq, 3, &u, &casse, retrait.clone()), &mut HashSet::new()).is_err());
        // Trace qui ne part pas du dernier ancrage valide
        let mut decale = steps.clone(); decale[0].root_before.next_index += 1;
        assert!(chain.check_anchor_tx(&ancre(&mut seq, 4, &u, &decale, retrait.clone()), &mut HashSet::new()).is_err());

        // Dépôt détourné : même montant, autre propriétaire (le 1:1 n'y voit rien)
        let mut detourne = chain.l2_deposits("WNS", 1)[0].clone();
        detourne.stealth_address = format!("kyberB64.{}", hex::encode([6u8; 32]));
        let mut tree = L2Tree::new();
        let mut b = TraceBuilder::new(&mut tree, 0);
        b.deposit(detourne).unwrap();
        let vol = b.steps.clone();
        drop(b);
        let a_vol = publish(anchor(&mut seq, 5, 1, genesis, "etat_1", 1, 5, &vol[0].root_after, &trace_root(&vol), vec![]), &vol);
        assert!(chain.check_anchor_tx(&a_vol, &mut HashSet::new()).is_err());

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn etapes_elaguees_apres_la_retention() {
        let path = std::env::temp_dir().join(format!("wattcoin_prune_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();

        let mut seq = wots::HyperKeys::new(&[9u8; 32], 0);
        let user_addr = format!("kyberB64.{}", hex::encode([3u8; 32]));
        let lock = tx(TransactionType::L2BridgeLock { l2_target_name: "WNS".into(), l2_receiver_pubkey: user_addr }, vec![],
            vec![TransactionOutput { stealth_address: "BRIDGE_L2_WNS".into(), kyber_capsule: "depot_1".into(), aes_vault: "5".into(), amount: 5 }]);
        chain.push_block(&block(1, vec![stake(&hex::encode(seq.root()), "caution_1"), lock])).unwrap();

        let mut tree = L2Tree::new();
        let mut b = TraceBuilder::new(&mut tree, 0);
        b.deposit(chain.l2_deposits("WNS", 1)[0].clone()).unwrap();
        let steps = b.steps.clone();
        drop(b);
        let genesis = crate::transaction::L2_GENESIS_ROOT;
        let a1 = publish(anchor(&mut seq, 0, 1, genesis, "etat_1", 1, 5, &steps[0].root_after, &trace_root(&steps), vec![]), &steps);

        // Élagué : accepté SEULEMENT comme ancrage enterré (vieux bloc), jamais à l'entrée (mempool, minage, bloc récent)
        let mut elague = a1.clone();
        if let TransactionType::L2Anchor { steps, .. } = &mut elague.tx_type { steps.clear(); }
        assert!(chain.check_anchor(&elague, &mut HashSet::new(), false).is_ok());
        assert!(chain.check_anchor_tx(&elague, &mut HashSet::new()).is_err());

        // Gravé au bloc 2 : les étapes restent pendant toute la rétention, puis sont élaguées
        chain.push_block(&block(2, vec![a1.clone()])).unwrap();
        let donnees = |chain: &Blockchain| chain.get_block_by_height(2).unwrap().transactions[0].l2_data_len();
        for h in 3..2 + L2_DATA_RETENTION_BLOCKS { chain.push_block(&block(h, vec![])).unwrap(); }
        assert!(donnees(&chain) > 0);
        chain.push_block(&block(2 + L2_DATA_RETENTION_BLOCKS, vec![])).unwrap();
        assert_eq!(donnees(&chain), 0);
        // Hors du hash : le bloc élagué garde son tx_root (donc son hash), et l'ancrage reste lisible
        assert_eq!(chain.get_block_by_height(2).unwrap().calculate_tx_root(), block(2, vec![a1]).calculate_tx_root());
        assert_eq!(chain.last_anchor("WNS"), (1, "etat_1".to_string(), 1, 5));

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn adresse_du_mineur_scellee_dans_l_en_tete() {
        let coinbase = |addr: &str| tx(TransactionType::Coinbase, vec![],
            vec![TransactionOutput { stealth_address: format!("COINBASE_{}", addr), kyber_capsule: "cb".into(), aes_vault: "1".into(), amount: 1 }]);
        let mut b = block(1, vec![coinbase("mineur_A")]);
        b.header.miner_address = "mineur_A".into();
        assert!(b.coinbase_matches_header());

        // L'en-tête seul porte tout ce que la PoW scelle : changer l'adresse change les données hachées…
        let avant = b.header.pow_data();
        b.header.miner_address = "mineur_B".into();
        assert_ne!(b.header.pow_data(), avant);
        // … et la coinbase ne paie plus le mineur de l'en-tête : bloc refusé
        assert!(!b.coinbase_matches_header());

        // Pas de coinbase, ou pas en première position : refusé
        assert!(!block(1, vec![]).coinbase_matches_header());
        let mut b2 = block(1, vec![stake("r", "c"), coinbase("mineur_A")]);
        b2.header.miner_address = "mineur_A".into();
        assert!(!b2.coinbase_matches_header());
    }

    #[test]
    fn cible_scellee_et_en_tete_canonique() {
        let mut h = block(1, vec![]).header;
        h.target_hex = crate::block::target_hex(&(BigUint::from_bytes_be(&[0xFF; 32]) >> INITIAL_DIFFICULTY_SHIFT));
        assert_eq!(h.target_hex.len(), 64);

        // La cible est scellée : la changer change les données hachées
        let avant = h.pow_data();
        let mut h2 = h.clone(); h2.target_hex = "f".repeat(64);
        assert_ne!(h2.pow_data(), avant);

        // Écriture canonique : décaler une frontière entre deux champs ne donne JAMAIS les mêmes données
        // (l'ancienne concaténation donnait "123ab" dans les deux cas)
        let (mut a, mut b) = (h.clone(), h.clone());
        a.nonce = 12; a.l2_root = "3ab".into();
        b.nonce = 123; b.l2_root = "ab".into();
        assert_ne!(a.pow_data(), b.pow_data());

        // Une part de minage se vérifie sur la MÊME définition que l'en-tête candidat qui l'a produite
        h.miner_address = "mineur_A".into(); h.previous_hash = "p".into(); h.nonce = 42;
        h.l2_root = "racine_l2".into(); h.tx_root = "racine_tx".into(); h.timestamp = 7;
        let roots = format!("{}|{}|{}", h.l2_root, h.tx_root, h.nonce);
        assert_eq!(BlockHeader::share_pow_data("mineur_A", 1, 7, "p", 42, &h.target_hex, &roots), h.pow_data());
    }

    #[test]
    fn target_hex_falsifie_refuse() {
        let path = std::env::temp_dir().join(format!("wattcoin_target_hex_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let genesis = chain.get_last_block();

        let coinbase = tx(TransactionType::Coinbase, vec![],
            vec![TransactionOutput { stealth_address: "COINBASE_mineur_A".into(), kyber_capsule: "cb".into(), aes_vault: "1".into(), amount: 1 }]);
        let mut b = block(1, vec![coinbase]);
        b.header.previous_hash = genesis.header.hash.clone();
        b.header.timestamp = genesis.header.timestamp + 120;
        b.header.miner_address = "mineur_A".into();
        b.header.tx_root = b.calculate_tx_root();

        // Cible gonflée (les parts du bloc suivant deviendraient gratuites) : refusé
        b.header.target_hex = "f".repeat(64);
        let e = chain.validate_and_add_external_block(b.clone(), 1).unwrap_err();
        assert!(e.contains("target_hex"), "{}", e);

        // Bonne cible : la règle passe (le bloc tombe ensuite sur son faux hash, pas sur la cible)
        b.header.target_hex = crate::block::target_hex(&chain.target);
        let e = chain.validate_and_add_external_block(b, 1).unwrap_err();
        assert!(!e.contains("target_hex"), "{}", e);

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn reajustement_une_seule_definition() {
        // L'ANCIENNE formule, recopiée telle quelle (calculate_total_work avant 3c-4b-1)
        let ancienne = |ts: &[i64], i: usize, prev: &BigUint| -> BigUint {
            let max_target = BigUint::from_bytes_be(&[0xFF; 32]);
            let start_idx = if i > FENETRE_DIFFICULTY { i - FENETRE_DIFFICULTY } else { 0 };
            let (mut total_time, mut num_blocks) = (0u64, 0u64);
            for j in (start_idx + 1)..i {
                let mut t = ts[j] - ts[j - 1];
                if t > (EXPECTED_BLOCK_TIME * 3) as i64 { t = (EXPECTED_BLOCK_TIME * 3) as i64; }
                if t <= 0 { t = 1; }
                total_time += t as u64;
                num_blocks += 1;
            }
            if num_blocks == 0 { return prev.clone(); }
            let damped_time = (total_time / num_blocks + EXPECTED_BLOCK_TIME * 2) / 3;
            let t = prev * damped_time / EXPECTED_BLOCK_TIME;
            if t > max_target { max_target } else { t }
        };

        // Temps irréguliers (rafales, pannes, horloge qui recule), bien au-delà de la fenêtre glissante
        let deltas = [30i64, 400, 90, 5, 250, 120, 0, 700, 15, 180, -3, 1];
        let mut ts = vec![1_791_472_320i64];
        for k in 0..(FENETRE_DIFFICULTY * 2 + 50) { ts.push(ts.last().unwrap() + deltas[k % deltas.len()]); }

        let initiale = BigUint::from_bytes_be(&[0xFF; 32]) >> INITIAL_DIFFICULTY_SHIFT;
        let (mut a, mut n) = (initiale.clone(), initiale);
        for i in 2..ts.len() {
            a = ancienne(&ts, i, &a);
            n = next_target(&n, &ts[i.saturating_sub(FENETRE_DIFFICULTY)..i]);
            assert_eq!(a, n, "cible du bloc {}", i);
        }
    }

    #[test]
    fn index_des_en_tetes_et_travail_cumule() {
        let path = std::env::temp_dir().join(format!("wattcoin_headers_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let genesis = chain.get_last_block();
        assert_eq!(chain.chain_work(), block_work(&initial_target()));

        // 30 blocs chaînés aux temps irréguliers, chacun portant la cible du consensus
        let mut blocks = vec![genesis.clone()];
        for (i, dt) in [30i64, 400, 90, 5, 250, 120].iter().cycle().take(30).enumerate() {
            let prev = blocks.last().unwrap().header.clone();
            let mut b = block(i as u64 + 1, vec![]);
            b.header.previous_hash = prev.hash.clone();
            b.header.timestamp = prev.timestamp + dt;
            b.header.target_hex = crate::block::target_hex(&chain.target);
            chain.push_block(&b).unwrap();
            chain.update_target();
            blocks.push(b);
        }
        // Le travail lu dans l'index (un accès) = celui recalculé sur toute la chaîne
        let travail = chain.chain_work();
        assert_eq!(travail, Blockchain::calculate_total_work(&blocks).0);
        let tete = blocks.last().unwrap().header.hash.clone();
        assert_eq!(chain.header_entry(&tete).unwrap().header.index, 30);

        // Index perdu (base d'avant 3c-4b-2) : il se reconstruit au démarrage, à l'identique
        chain.db.drop_tree("headers").unwrap();
        assert!(chain.header_entry(&tete).is_none());
        drop(chain);
        let chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        assert_eq!(chain.chain_work(), travail);

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn verification_pure_d_un_en_tete() {
        // Preuve de travail JOUET (SHA-256 au lieu de RandomX) : la règle testée est la même
        let pow = |h: &BlockHeader| -> Vec<u8> { sha2::Sha256::digest(h.pow_data().as_bytes()).to_vec() };
        let mine = |parent: &BlockHeader, dt: i64, window: &[i64]| -> BlockHeader {
            let parent_target = BigUint::parse_bytes(parent.target_hex.as_bytes(), 16).unwrap();
            let target = if parent.index + 1 >= 2 { next_target(&parent_target, window) } else { initial_target() };
            let mut h = BlockHeader { index: parent.index + 1, timestamp: parent.timestamp + dt, previous_hash: parent.hash.clone(),
                hash: String::new(), nonce: 0, target_hex: crate::block::target_hex(&target), l2_root: String::new(),
                tx_root: String::new(), miner_address: "mineur_A".into() };
            loop {
                let d = pow(&h);
                if BigUint::from_bytes_be(&d) <= target { h.hash = hex::encode(d); return h; }
                h.nonce += 1;
            }
        };

        // Une branche honnête de 3 en-têtes au-dessus du genesis : acceptée, le travail ne fait que croître
        let now = 1_791_472_320 + 10_000;
        let mut entries = vec![HeaderEntry::genesis(Block::genesis().header)];
        let mut window = vec![entries[0].header.timestamp];
        for dt in [100i64, 130, 90] {
            let parent = entries.last().unwrap().clone();
            let h = mine(&parent.header, dt, &window);
            let e = verify_header(&h, &parent, &window, now, &pow).unwrap();
            assert!(e.work() > parent.work());
            window.push(h.timestamp);
            entries.push(e);
        }

        // Chaque fraude, sur le dernier en-tête : refusée pour SA raison
        let (parent, w, bon) = (entries[2].clone(), &window[..3], entries[3].header.clone());
        let motif = |h: BlockHeader| verify_header(&h, &parent, w, now, &pow).unwrap_err();
        let mut h = bon.clone(); h.index += 1;                         assert!(motif(h).contains("parent"));
        let mut h = bon.clone(); h.previous_hash = "autre".into();     assert!(motif(h).contains("parent"));
        let mut h = bon.clone(); h.timestamp = parent.header.timestamp; assert!(motif(h).contains("recule"));
        let mut h = bon.clone(); h.timestamp = now + MAX_FUTURE_DRIFT + 1; assert!(motif(h).contains("futur"));
        let mut h = bon.clone(); h.target_hex = "f".repeat(64);        assert!(motif(h).contains("target_hex"));
        let mut h = bon.clone(); h.miner_address = "voleur".into();    assert!(motif(h).contains("hash falsifié"));
        // Vrai hash, mais au-dessus de la cible
        let target = BigUint::parse_bytes(bon.target_hex.as_bytes(), 16).unwrap();
        let mut h = bon.clone();
        loop { h.nonce += 1; let d = pow(&h); if BigUint::from_bytes_be(&d) > target { h.hash = hex::encode(d); break; } }
        assert!(motif(h).contains("difficulté"));
    }

    /// n blocs chaînés au-dessus de la tête (cibles du consensus, hash factices "h<i>")
    fn chaine(chain: &mut Blockchain, n: u64) -> Vec<Block> {
        let mut blocks = vec![chain.get_last_block()];
        for i in 1..=n {
            let prev = blocks.last().unwrap().header.clone();
            let mut b = block(i, vec![]);
            b.header.previous_hash = prev.hash.clone();
            b.header.timestamp = prev.timestamp + 120;
            b.header.target_hex = crate::block::target_hex(&chain.target);
            chain.push_block(&b).unwrap();
            chain.update_target();
            blocks.push(b);
        }
        blocks
    }

    #[test]
    fn localisateurs_et_reponse_en_tetes() {
        let path = std::env::temp_dir().join(format!("wattcoin_locators_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let blocks = chaine(&mut chain, 30);

        let loc = chain.locators();
        assert_eq!(loc.first(), Some(&blocks[30].header.hash)); // la tête d'abord
        assert_eq!(loc.last(), Some(&blocks[0].header.hash));   // le genesis toujours
        assert!(loc.len() < 20);                                 // dense près de la tête, puis exponentiel

        // Le répondeur part du premier localisateur qu'il trouve SUR SA chaîne active, et borne sa réponse
        let idx = |v: Vec<BlockHeader>| v.iter().map(|h| h.index).collect::<Vec<_>>();
        assert_eq!(idx(chain.headers_after(&["inconnu".into(), blocks[10].header.hash.clone()], 5)), vec![11, 12, 13, 14, 15]);
        assert!(chain.headers_after(&[blocks[30].header.hash.clone()], 5).is_empty()); // déjà à jour
        assert_eq!(idx(chain.headers_after(&[], 3)), vec![1, 2, 3]);                    // rien en commun : depuis le genesis

        // Pénalité de réorganisation : une seule définition
        assert_eq!(penalized_work(BigUint::from(1024u32), 10), BigUint::from(1024u32));
        assert_eq!(penalized_work(BigUint::from(1024u32), 12), BigUint::from(256u32));

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn synchro_des_en_tetes_d_une_branche() {
        // Preuve de travail JOUET (SHA-256 de graine ‖ pow_data) : les règles testées sont les mêmes
        let pow = |seed: &str, h: &BlockHeader| -> Vec<u8> { sha2::Sha256::digest(format!("{}{}", seed, h.pow_data()).as_bytes()).to_vec() };
        let mine = |parent: &BlockHeader, window: &mut Vec<i64>, n: usize, seed: &str| -> Vec<BlockHeader> {
            let (mut out, mut p) = (Vec::new(), parent.clone());
            for _ in 0..n {
                let parent_target = BigUint::parse_bytes(p.target_hex.as_bytes(), 16).unwrap();
                let target = if p.index + 1 >= 2 { next_target(&parent_target, window) } else { initial_target() };
                let mut h = BlockHeader { index: p.index + 1, timestamp: p.timestamp + 100, previous_hash: p.hash.clone(), hash: String::new(),
                    nonce: 0, target_hex: crate::block::target_hex(&target), l2_root: String::new(), tx_root: String::new(), miner_address: "m".into() };
                loop { let d = pow(seed, &h); if BigUint::from_bytes_be(&d) <= target { h.hash = hex::encode(d); break; } h.nonce += 1; }
                window.push(h.timestamp);
                p = h.clone();
                out.push(h);
            }
            out
        };

        let path = std::env::temp_dir().join(format!("wattcoin_headersync_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let g = chain.get_last_block().header;
        let now = g.timestamp + 100_000;
        let branche = mine(&g, &mut vec![g.timestamp], 12, &g.hash);

        // Nœud neuf (genesis seul) : la branche est vérifiée lot par lot, plus lourde dès le premier lot, puis écrite dans l'index
        assert!(chain.start_header_sync("inconnu").is_none()); // parent hors de notre chaîne : ignoré, sans bannir
        let mut sync = chain.start_header_sync(&g.hash).unwrap();
        sync.extend(&branche[..5], &g.hash, now, &pow).unwrap();
        assert!(chain.branch_is_heavier(&sync));
        chain.store_branch(&mut sync);
        assert!(sync.pending.is_empty() && chain.header_entry(&branche[4].hash).is_some());
        sync.extend(&branche[5..], &g.hash, now, &pow).unwrap(); // lot suivant
        assert_eq!(sync.tip.header.index, 12);

        // Lot frauduleux : erreur, et RIEN n'est gardé
        let mut s2 = chain.start_header_sync(&g.hash).unwrap();
        let mut faux = branche[..3].to_vec(); faux[2].nonce += 1;
        assert!(s2.extend(&faux, &g.hash, now, &pow).is_err());
        assert!(s2.pending.is_empty() && s2.tip.header.index == 0);
        assert!(s2.extend(&branche[1..3], &g.hash, now, &pow).is_err()); // ne prolonge pas la tête de la branche

        // Notre chaîne passe à 30 blocs : la même branche de 12 (fourche à 30 de profondeur, pénalisée) est plus légère
        chaine(&mut chain, 30);
        let mut s3 = chain.start_header_sync(&g.hash).unwrap();
        s3.extend(&branche, &g.hash, now, &pow).unwrap();
        assert!(!chain.branch_is_heavier(&s3));
        assert_eq!(s3.ancestor, 0);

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

    #[test]
    fn reponse_blocs_bornee_en_octets() {
        let path = std::env::temp_dir().join(format!("wattcoin_blocks_after_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let blocks = chaine(&mut chain, 30);
        let idx = |v: Vec<Block>| v.iter().map(|b| b.header.index).collect::<Vec<_>>();
        let taille = bincode::serialized_size(&blocks[11]).unwrap() as usize;
        let from = blocks[10].header.hash.clone();

        assert_eq!(idx(chain.blocks_after(&from, 3 * taille)), vec![11, 12, 13]); // le lot s'arrête avant de déborder
        assert_eq!(idx(chain.blocks_after(&from, 0)), vec![11]);                  // toujours au moins 1 bloc
        assert_eq!(chain.blocks_after(&from, usize::MAX).len(), 20);              // jusqu'à la tête
        assert!(chain.blocks_after(&blocks[30].header.hash, usize::MAX).is_empty()); // déjà à jour
        assert!(chain.blocks_after("inconnu", usize::MAX).is_empty());               // hors de notre chaîne : rien

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn corps_conforme_a_son_en_tete_verifie() {
        let path = std::env::temp_dir().join(format!("wattcoin_check_body_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let g = chain.get_last_block().header;

        let coinbase = tx(TransactionType::Coinbase, vec![],
            vec![TransactionOutput { stealth_address: "COINBASE_mineur_A".into(), kyber_capsule: "cb".into(), aes_vault: "1".into(), amount: 1 }]);
        let mut b = block(1, vec![coinbase]);
        b.header.previous_hash = g.hash.clone();
        b.header.timestamp = g.timestamp + 120;
        b.header.miner_address = "mineur_A".into();
        b.header.target_hex = crate::block::target_hex(&chain.target);
        b.header.tx_root = b.calculate_tx_root();
        b.header.hash = format!("0000{}", "a".repeat(60)); // sous la cible, mais PAS le vrai RandomX

        // En-tête non vérifié : aucun corps accepté, et la validation refait RandomX (faux hash : refusé)
        assert!(chain.check_body(&b, &g.hash).unwrap_err().contains("index"));
        let e = chain.validate_and_add_external_block(b.clone(), 1).unwrap_err();
        assert!(e.contains("Hash frauduleux"), "{}", e);

        // En-tête vérifié (dans l'index) : le corps conforme passe, chaque écart est refusé pour SA raison
        chain.index_header(&b.header);
        chain.check_body(&b, &g.hash).unwrap();
        assert!(chain.check_body(&b, "autre").unwrap_err().contains("prolonge"));
        let mut c = b.clone(); c.header.nonce += 1;                     assert!(chain.check_body(&c, &g.hash).unwrap_err().contains("index"));
        let mut c = b.clone(); c.transactions[0].outputs[0].amount = 2; assert!(chain.check_body(&c, &g.hash).unwrap_err().contains("tx_root"));
        let mut c = b.clone(); c.header.miner_address = "mineur_B".into(); c.header.hash = format!("0000{}", "b".repeat(60));
        chain.index_header(&c.header);                                  assert!(chain.check_body(&c, &g.hash).unwrap_err().contains("coinbase"));

        // Sa validation ne refait pas RandomX : le hash relu dans l'index passe, la suite des règles s'applique
        if let Err(e) = chain.validate_and_add_external_block(b, 1) {
            assert!(!e.contains("Hash frauduleux") && !e.contains("Hash illisible"), "{}", e);
        }

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    /// Bloc VALIDE au-dessus de `parent` (coinbase de `montant`), cible constante (intervalles de 120 s), hash factice sous la cible
    fn bloc_valide(parent: &BlockHeader, n: u64, montant: u64, target: &BigUint) -> Block {
        let coinbase = tx(TransactionType::Coinbase, vec![],
            vec![TransactionOutput { stealth_address: "COINBASE_m".into(), kyber_capsule: format!("cb{}", n), aes_vault: montant.to_string(), amount: montant }]);
        let mut b = block(parent.index + 1, vec![coinbase]);
        b.header.previous_hash = parent.hash.clone();
        b.header.timestamp = parent.timestamp + 120;
        b.header.miner_address = "m".into();
        b.header.target_hex = crate::block::target_hex(target);
        b.header.tx_root = b.calculate_tx_root();
        b.header.hash = format!("0000{:060x}", n);
        b
    }

    /// k blocs au-dessus de `parent`, en-têtes inscrits dans l'index (comme après la synchro des en-têtes). `mauvais` : coinbase gonflée
    fn branche(chain: &Blockchain, parent: &BlockHeader, premier: u64, k: u64, mauvais: Option<u64>) -> Vec<Block> {
        let mut out: Vec<Block> = Vec::new();
        for i in 0..k {
            let p = out.last().map(|b| b.header.clone()).unwrap_or_else(|| parent.clone());
            let montant = if Some(i) == mauvais { u64::MAX / 2 } else { 1 };
            let b = bloc_valide(&p, premier + i, montant, &chain.target);
            chain.index_header(&b.header);
            out.push(b);
        }
        out
    }

    #[test]
    fn bascule_atomique_restauration_et_reprise() {
        let path = std::env::temp_dir().join(format!("wattcoin_switch_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let g = chain.get_last_block().header;

        // Notre chaîne : 3 blocs
        let a = branche(&chain, &g, 1, 3, None);
        for b in &a { chain.validate_and_add_external_block(b.clone(), b.header.index).unwrap(); }
        let (travail, cible) = (chain.chain_work(), chain.target.clone());

        // Branche de 5 blocs depuis le genesis, plus lourde dès son 4e bloc ; son 3e bloc a une coinbase gonflée
        let mauvaise = branche(&chain, &g, 101, 5, Some(2));
        let plan = chain.branch_plan(&mauvaise[4].header.hash).unwrap();
        assert_eq!((plan.ancestor, plan.path.len(), plan.switch), (0, 5, 4));
        assert!(chain.branch_plan(&a[2].header.hash).is_none()); // déjà notre chaîne : rien à faire

        // Corps manquant : rien ne bouge
        for b in &mauvaise[..3] { chain.stash_body(b).unwrap(); }
        assert!(chain.switch_to_branch(&plan).unwrap_err().contains("manquant"));
        assert_eq!(chain.hash_at(3), Some(a[2].header.hash.clone()));

        // Corps invalide (pourtant conforme à son en-tête) : bascule tentée, puis ancienne chaîne restaurée À L'IDENTIQUE
        chain.stash_body(&mauvaise[3]).unwrap();
        assert!(chain.switch_to_branch(&plan).unwrap_err().contains("restaurée"));
        assert_eq!((chain.current_height, chain.hash_at(3)), (3, Some(a[2].header.hash.clone())));
        assert_eq!((chain.chain_work(), chain.target.clone()), (travail.clone(), cible));

        // Branche honnête : bascule réussie, nos 3 blocs reviennent en orphelins
        let bonne = branche(&chain, &g, 201, 5, None);
        let plan = chain.branch_plan(&bonne[4].header.hash).unwrap();
        for b in &bonne[..4] { chain.stash_body(b).unwrap(); }
        let (orphelins, _) = chain.switch_to_branch(&plan).unwrap();
        assert_eq!(orphelins.iter().map(|b| b.header.index).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!((chain.current_height, chain.hash_at(4)), (4, Some(bonne[3].header.hash.clone())));
        assert!(chain.chain_work() > travail);
        chain.validate_and_add_external_block(bonne[4].clone(), 5).unwrap(); // la suite : bloc par bloc

        // Arrêt brutal en pleine bascule : au redémarrage, la chaîne sauvegardée (plus lourde) revient
        let tete = chain.hash_at(5);
        let stale = chain.db.open_tree("stale_blocks").unwrap();
        for h in 1..=5u64 { stale.insert(h.to_be_bytes(), bincode::serialize(&chain.get_block_by_height(h).unwrap()).unwrap()).unwrap(); }
        chain.truncate_to(1);
        drop(stale);
        drop(chain);
        let chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        assert_eq!((chain.current_height, chain.hash_at(5)), (5, tete));
        assert!(chain.db.open_tree("stale_blocks").unwrap().is_empty());

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    /// Microbloc VRAIMENT signé (clé WOTS+ n° `key` des 128 du séquenceur), MicroCoinbase vide, sans TX
    fn microbloc(parent: &str, micro_index: u64, key: u32, timestamp: i64) -> crate::block::MicroBlock {
        use sha2::Digest;
        let graine = |i: u32| [i as u8; 32];
        let cles: Vec<String> = (0..128).map(|i| hex::encode(wots::OneTimeKey::generate(&graine(i), 0).public_key())).collect();
        let coinbase = tx(TransactionType::MicroCoinbase, vec![],
            vec![TransactionOutput { stealth_address: "L2_WATT_PUB_".into(), kyber_capsule: format!("mcb{}", micro_index), aes_vault: "0".into(), amount: 0 }]);
        let mut mb = crate::block::MicroBlock { l1_parent_hash: parent.into(), micro_index, key_index: key, timestamp, transactions: vec![coinbase],
            sequencer_pubkey: cles[key as usize].clone(), sequencer_reward_address: String::new(),
            sequencer_sig: wots::WotsSignature { index: 0, public_key: vec![], signature_bytes: vec![] }, merkle_proof: cles };
        let mut txs = sha2::Sha512::new();
        for t in &mb.transactions { txs.update(&t.hash_data()); }
        let data = format!("{}{}{}{}{}", mb.l1_parent_hash, mb.micro_index, mb.key_index, mb.timestamp, hex::encode(txs.finalize()));
        let mut h = [0u8; 64];
        h.copy_from_slice(&sha2::Sha512::digest(data.as_bytes()));
        mb.sequencer_sig = wots::OneTimeKey::generate(&graine(key), 0).sign(&h);
        mb
    }

    #[test]
    fn microblocs_parent_a_toute_profondeur_et_ordre() {
        use sha2::Digest;
        let path = std::env::temp_dir().join(format!("wattcoin_micro_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();

        // 15 blocs dont l'en-tête engage les 128 clés du séquenceur (l2_root)
        let racine = microbloc("x", 0, 0, 0).merkle_proof.iter().skip(1)
            .fold(microbloc("x", 0, 0, 0).merkle_proof[0].clone(), |r, k| hex::encode(sha2::Sha512::new().chain_update(r.as_bytes()).chain_update(k.as_bytes()).finalize()));
        let mut prev = chain.get_last_block().header;
        for i in 1..=15u64 {
            let mut b = block(i, vec![]);
            b.header.previous_hash = prev.hash.clone();
            b.header.l2_root = racine.clone();
            b.header.target_hex = crate::block::target_hex(&chain.target);
            chain.push_block(&b).unwrap();
            prev = b.header;
        }

        // Parent à 12 blocs de profondeur (refusé avant le 3c-4d-1) : accepté
        let mb1 = microbloc("h3", 1, 0, 100);
        chain.validate_and_add_microblock(mb1.clone()).unwrap();
        chain.validate_and_add_microblock(mb1.clone()).unwrap();                                  // doublon identique : ignoré
        assert!(chain.validate_and_add_microblock(microbloc("h3", 1, 0, 101)).unwrap_err().contains("Conflit")); // autre contenu, même index

        // Le parent ne recule pas, et doit être sur notre chaîne principale
        assert!(chain.validate_and_add_microblock(microbloc("h2", 2, 0, 102)).unwrap_err().contains("recule"));
        assert!(chain.validate_and_add_microblock(microbloc("inconnu", 2, 0, 102)).unwrap_err().contains("chaîne principale"));
        chain.validate_and_add_microblock(microbloc("h3", 2, 1, 102)).unwrap();                  // même parent, clé suivante
        chain.validate_and_add_microblock(microbloc("h5", 3, 0, 103)).unwrap();                  // parent plus récent, clé 0

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn bascule_emporte_ses_microblocs() {
        use sha2::Digest;
        let path = std::env::temp_dir().join(format!("wattcoin_switch_l2_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let g = chain.get_last_block().header;

        // Notre chaîne : 3 blocs dont l'en-tête engage les 128 clés du séquenceur
        let cles = microbloc("x", 0, 0, 0).merkle_proof;
        let racine = cles.iter().skip(1)
            .fold(cles[0].clone(), |r, k| hex::encode(sha2::Sha512::new().chain_update(r.as_bytes()).chain_update(k.as_bytes()).finalize()));
        let mut a: Vec<Block> = Vec::new();
        for i in 0..3u64 {
            let p = a.last().map(|b| b.header.clone()).unwrap_or_else(|| g.clone());
            let mut b = bloc_valide(&p, 101 + i, 1, &chain.target);
            b.header.l2_root = racine.clone();
            b.header.miner_address = String::new();
            chain.push_block(&b).unwrap();
            chain.update_target();
            a.push(b);
        }
        // Microbloc #1 sur le bloc 1 (sous l'ancêtre : reste), #2 sur le bloc 3 (au-dessus : part avec la branche)
        let mb2 = microbloc(&a[2].header.hash, 2, 0, 101);
        chain.validate_and_add_microblock(microbloc(&a[0].header.hash, 1, 0, 100)).unwrap();
        chain.validate_and_add_microblock(mb2.clone()).unwrap();
        let l2 = |c: &Blockchain| c.db.open_tree("l2_blocks").unwrap().iter().keys().map(|k| u64::from_be_bytes(k.unwrap().as_ref().try_into().unwrap())).collect::<Vec<_>>();
        let stale_l2 = |c: &Blockchain| c.db.open_tree("stale_l2").unwrap().len();
        assert_eq!(l2(&chain), vec![1, 2]);

        // Branche frauduleuse depuis le bloc 1 : échec, le microbloc #2 revient avec notre chaîne
        let mauvaise = branche(&chain, &a[0].header, 301, 4, Some(1));
        let plan = chain.branch_plan(&mauvaise[3].header.hash).unwrap();
        for b in &mauvaise { chain.stash_body(b).unwrap(); }
        assert!(chain.switch_to_branch(&plan).unwrap_err().contains("restaurée"));
        assert_eq!((l2(&chain), stale_l2(&chain)), (vec![1, 2], 0));

        // Branche honnête : le microbloc #2 part (rendu à l'appelant pour la mempool), le #1 reste
        let bonne = branche(&chain, &a[0].header, 201, 4, None);
        let plan = chain.branch_plan(&bonne[3].header.hash).unwrap();
        for b in &bonne { chain.stash_body(b).unwrap(); }
        let (_, micro) = chain.switch_to_branch(&plan).unwrap();
        assert_eq!(micro.iter().map(|m| m.micro_index).collect::<Vec<_>>(), vec![2]);
        assert_eq!((l2(&chain), stale_l2(&chain)), (vec![1], 0));

        // Arrêt brutal juste après une bascule aboutie (stale_l2 seul) : au redémarrage, la sauvegarde L2 est oubliée
        chain.db.open_tree("stale_l2").unwrap().insert(2u64.to_be_bytes(), bincode::serialize(&mb2).unwrap()).unwrap();
        drop(chain);
        let chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        assert_eq!((l2(&chain), stale_l2(&chain)), (vec![1], 0));

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn reponse_microblocs_bornee_en_octets() {
        let path = std::env::temp_dir().join(format!("wattcoin_micro_batch_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        for i in 1..=5u64 { chain.push_microblock(&microbloc("p", i, 0, i as i64)).unwrap(); }
        let idx = |v: Vec<crate::block::MicroBlock>| v.iter().map(|m| m.micro_index).collect::<Vec<_>>();
        let taille = bincode::serialized_size(&microbloc("p", 1, 0, 1)).unwrap() as usize;

        assert_eq!(idx(chain.micro_blocks_after(0, usize::MAX)), vec![1, 2, 3, 4, 5]);
        assert_eq!(idx(chain.micro_blocks_after(2, usize::MAX)), vec![3, 4, 5]);   // lus à partir de l'index demandé
        assert_eq!(idx(chain.micro_blocks_after(0, 2 * taille)), vec![1, 2]);      // plafond en octets
        assert_eq!(idx(chain.micro_blocks_after(3, 1)), vec![4]);                  // toujours au moins un
        assert!(chain.micro_blocks_after(5, usize::MAX).is_empty());               // à jour : réponse vide
        assert!(chain.micro_blocks_after(u64::MAX, usize::MAX).is_empty());

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn l2_gele_refuse_ancrages_et_depots() {
        let path = std::env::temp_dir().join(format!("wattcoin_gel_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let lock = tx(TransactionType::L2BridgeLock { l2_target_name: "WNS".into(), l2_receiver_pubkey: "kyber.r".into() }, vec![],
            vec![TransactionOutput { stealth_address: "BRIDGE_L2_WNS".into(), kyber_capsule: "depot_0".into(), aes_vault: "5".into(), amount: 5 }]);

        // Jamais ancré : le délai part du premier dépôt (bloc 1). Un L2 sans activité n'est jamais gelé.
        // 4c : ce dépôt jamais crédité gèle le L2 dès son échéance (DEPOSIT_DELAY_BLOCKS < L2_FREEZE_BLOCKS)
        chain.push_block(&block(1, vec![lock.clone()])).unwrap();
        assert!(!chain.l2_frozen("WNS", 1 + DEPOSIT_DELAY_BLOCKS));
        assert!(chain.l2_frozen("WNS", 2 + DEPOSIT_DELAY_BLOCKS));
        assert!(!chain.l2_frozen("AUTRE", u64::MAX / 2));

        // Un ancrage valide (bloc 2) relance le délai
        let mut seq = wots::HyperKeys::new(&[9u8; 32], 0);
        let a1 = anchor(&mut seq, 0, 1, crate::transaction::L2_GENESIS_ROOT, "etat", 1, 0, &L2Tree::new().root(), &trace_root(&[]), vec![]);
        chain.push_block(&block(2, vec![a1.clone()])).unwrap();
        assert!(!chain.l2_frozen("WNS", 1 + L2_FREEZE_BLOCKS));
        assert!(chain.l2_frozen("WNS", 2 + L2_FREEZE_BLOCKS));
        assert!(chain.check_deposit_tx(&lock, 3).is_ok());

        // Délai écoulé : plus aucun ancrage ni dépôt, pour toujours
        for i in 3..=(1 + L2_FREEZE_BLOCKS) { chain.push_block(&block(i, vec![])).unwrap(); }
        assert!(chain.check_anchor_tx(&a1, &mut HashSet::new()).unwrap_err().contains("gelé"));
        assert!(chain.check_deposit_tx(&lock, chain.current_height + 1).unwrap_err().contains("gelé"));

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    /// Sortie de secours VRAIMENT signée (feuille `leaf` de l'hypertree `keys`) vers <kyber>.<sa racine>
    fn sortie(keys: &mut wots::HyperKeys, leaf: u64, proof: Option<(crate::l2tree::Leaf, crate::l2tree::Path)>, deposit: u64, montant: u64, fee: u64) -> Transaction {
        let r = hex::encode(keys.root());
        let mut t = tx(TransactionType::L2Exit { l2_name: "WNS".into(), proof, deposit, owner_otp: String::new() }, vec![],
            vec![TransactionOutput { stealth_address: format!("kyber.{}", r), kyber_capsule: format!("sortie_{}", leaf), aes_vault: String::new(), amount: montant }]);
        t.fee = fee;
        t.owners = vec![crate::transaction::OwnerProof { root: r, signature: None }];
        let msg = t.hash_data();
        t.owners[0].signature = Some(keys.sign(leaf, &msg, |_| false, |_| true).unwrap());
        t
    }

    #[test]
    fn sortie_de_secours_d_un_l2_gele() {
        let path = std::env::temp_dir().join(format!("wattcoin_sortie_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let (mut moi, autre) = (wots::HyperKeys::new(&[3u8; 32], 0), wots::HyperKeys::new(&[4u8; 32], 0));
        let (r, r2) = (hex::encode(moi.root()), hex::encode(autre.root()));
        let depot = |montant: u64| tx(TransactionType::L2BridgeLock { l2_target_name: "WNS".into(), l2_receiver_pubkey: format!("kyber.{}", r) }, vec![],
            vec![TransactionOutput { stealth_address: "BRIDGE_L2_WNS".into(), kyber_capsule: format!("lock_{}", montant), aes_vault: montant.to_string(), amount: montant }]);

        // Bloc 1 : dépôt #0 (100 000). Bloc 2 : ancrage couvrant le bloc 1 → arbre final : "a" (50 000, à moi), "b" (50 000, à un autre).
        // Bloc 3 : dépôt #1 (7 000), jamais entré dans le L2.
        let mut arbre = L2Tree::new();
        arbre.insert(TransactionOutput { stealth_address: format!("kyber.{}", r), kyber_capsule: "a".into(), aes_vault: String::new(), amount: 50_000 }).unwrap();
        arbre.insert(TransactionOutput { stealth_address: format!("kyber.{}", r2), kyber_capsule: "b".into(), aes_vault: String::new(), amount: 50_000 }).unwrap();
        let mut seq = wots::HyperKeys::new(&[9u8; 32], 0);
        let a1 = anchor(&mut seq, 0, 1, crate::transaction::L2_GENESIS_ROOT, "etat", 1, 100_000, &arbre.root(), &trace_root(&[]), vec![]);
        chain.push_block(&block(1, vec![depot(100_000)])).unwrap();
        chain.push_block(&block(2, vec![a1])).unwrap();
        chain.push_block(&block(3, vec![depot(7_000)])).unwrap();
        assert_eq!(chain.bridge_reserve("WNS", 3), 107_000);

        let a = sortie(&mut moi, 0, arbre.prove_member("a"), 0, 48_000, 2_000);
        assert!(a.is_valid());
        assert!(a.one_time_keys().contains(&"L2EXIT_WNS_a".to_string()));
        assert!(chain.check_exit_tx(&a, 4).unwrap_err().contains("pas gelé"));   // le séquenceur a encore la main

        // Gel (bloc 2 + L2_FREEZE_BLOCKS)
        for i in 4..=(1 + L2_FREEZE_BLOCKS) { chain.push_block(&block(i, vec![])).unwrap(); }
        let next = chain.current_height + 1;
        assert!(chain.check_exit_tx(&a, next).is_ok());                                                               // ma feuille
        assert!(chain.check_exit_tx(&sortie(&mut moi, 1, arbre.prove_member("a"), 0, 48_001, 2_000), next).is_err()); // un Flame de trop
        assert!(chain.check_exit_tx(&sortie(&mut moi, 2, arbre.prove_member("b"), 0, 48_000, 2_000), next)
            .unwrap_err().contains("appartient"));                                                                    // la feuille d'un autre
        let (mut gonflee, chemin) = arbre.prove_member("a").unwrap();
        gonflee.output.amount = 90_000;
        assert!(chain.check_exit_tx(&sortie(&mut moi, 3, Some((gonflee, chemin)), 0, 88_000, 2_000), next)
            .unwrap_err().contains("état final"));                                                                    // feuille falsifiée
        assert!(chain.check_exit_tx(&sortie(&mut moi, 4, None, 1, 5_000, 2_000), next).is_ok());                     // dépôt en attente
        assert!(chain.check_exit_tx(&sortie(&mut moi, 5, None, 0, 98_000, 2_000), next).unwrap_err().contains("prouvez")); // dépôt déjà dans l'arbre
        assert!(chain.check_exit_tx(&sortie(&mut moi, 6, None, 2, 5_000, 2_000), next).is_err());                    // dépôt inexistant

        // Payée : la réserve baisse de la sortie ET des frais
        chain.push_block(&block(next, vec![a])).unwrap();
        assert_eq!(chain.bridge_reserve("WNS", chain.current_height), 57_000);

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn depot_censure_gele_le_l2() {
        let path = std::env::temp_dir().join(format!("wattcoin_depot_censure_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let mut moi = wots::HyperKeys::new(&[3u8; 32], 0);
        let r = hex::encode(moi.root());
        let depot = |montant: u64| tx(TransactionType::L2BridgeLock { l2_target_name: "WNS".into(), l2_receiver_pubkey: format!("kyber.{}", r) }, vec![],
            vec![TransactionOutput { stealth_address: "BRIDGE_L2_WNS".into(), kyber_capsule: format!("lock_{}", montant), aes_vault: montant.to_string(), amount: montant }]);
        let mut seq = wots::HyperKeys::new(&[9u8; 32], 0);
        let genesis = crate::transaction::L2_GENESIS_ROOT;

        // Honnête : dépôt #0 au bloc 1, crédité par l'ancrage du bloc 2 (l1_height = 1) : aucune échéance, aucun gel
        chain.push_block(&block(1, vec![depot(5)])).unwrap();
        chain.push_block(&block(2, vec![anchor(&mut seq, 0, 1, genesis, "etat_1", 1, 5, &L2Tree::new().root(), &trace_root(&[]), vec![])])).unwrap();
        assert!(!chain.l2_frozen("WNS", 2 + DEPOSIT_DELAY_BLOCKS));

        // Censure : dépôt #1 au bloc 3, l'ancrage du bloc 4 garde l1_height = 2 (le séquenceur ancre, mais ne le crédite pas)
        chain.push_block(&block(3, vec![depot(7)])).unwrap();
        chain.push_block(&block(4, vec![anchor(&mut seq, 1, 2, "etat_1", "etat_2", 2, 5, &L2Tree::new().root(), &trace_root(&[]), vec![])])).unwrap();
        assert!(!chain.l2_frozen("WNS", 3 + DEPOSIT_DELAY_BLOCKS));
        assert!(chain.l2_frozen("WNS", 4 + DEPOSIT_DELAY_BLOCKS));     // échéance dépassée : gel, bien avant le gel ordinaire

        // Le déposant récupère son dépôt sur le L1 par la sortie de secours (son numéro de dépôt), sans séquenceur
        let sortie_1 = sortie(&mut moi, 0, None, 1, 5, 2);
        assert!(chain.check_exit_tx(&sortie_1, 5).unwrap_err().contains("pas gelé")); // avant l'échéance : le séquenceur a la main
        for i in 5..=(3 + DEPOSIT_DELAY_BLOCKS) { chain.push_block(&block(i, vec![])).unwrap(); }
        let next = chain.current_height + 1;
        assert!(chain.l2_frozen("WNS", next));
        assert!(chain.check_exit_tx(&sortie_1, next).is_ok());                                 // dépôt censuré : rendu
        assert!(chain.check_exit_tx(&sortie(&mut moi, 1, None, 0, 3, 2), next).is_err());     // dépôt #0 : déjà crédité, il sort par l'arbre
        assert!(chain.check_deposit_tx(&depot(9), next).unwrap_err().contains("gelé"));       // et plus aucun dépôt

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn journal_l2_suit_la_chaine() {
        let path = std::env::temp_dir().join(format!("wattcoin_journal_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let depot = |l2: &str| tx(TransactionType::L2BridgeLock { l2_target_name: l2.into(), l2_receiver_pubkey: "kyber.r".into() }, vec![],
            vec![TransactionOutput { stealth_address: format!("BRIDGE_L2_{}", l2), kyber_capsule: format!("lock_{}", l2), aes_vault: "5".into(), amount: 5 }]);
        let engagement = "ab".repeat(64);
        let commit = tx(TransactionType::L2ChallengeCommit { commitment: engagement.clone() }, vec![], vec![]);
        let mut seq = wots::HyperKeys::new(&[9u8; 32], 0);
        let a1 = anchor(&mut seq, 0, 1, crate::transaction::L2_GENESIS_ROOT, "etat_1", 1, 5, &L2Tree::new().root(), &trace_root(&[]), vec![]);

        // Bloc 1 : caution + dépôt du WNS, un dépôt d'un AUTRE L2 au nom voisin, un engagement. Bloc 2 : l'ancrage.
        chain.push_block(&block(1, vec![stake(&hex::encode(seq.root()), "caution_1"), depot("WNS"), depot("WNS2"), commit])).unwrap();
        chain.push_block(&block(2, vec![a1])).unwrap();
        let hauteurs = |c: &Blockchain, n: &str| c.l2_journal(n).iter().map(|(h, _)| *h).collect::<Vec<u64>>();
        assert_eq!(hauteurs(&chain, "WNS"), vec![1, 1, 2]);              // ordre de la chaîne, sans "WNS2"
        assert_eq!(hauteurs(&chain, "WNS2"), vec![1]);
        assert!(hauteurs(&chain, "AUTRE").is_empty());
        let j = chain.db.open_tree("l2_journal").unwrap();
        assert_eq!(j.scan_prefix(format!("~{}", engagement).as_bytes()).count(), 1); // l'engagement est retrouvé sans relire les blocs
        // Allégée : l'ancrage y est sans ses étapes (elles restent dans le bloc)
        assert!(matches!(&chain.l2_journal("WNS")[2].1.tx_type, TransactionType::L2Anchor { steps, .. } if steps.is_empty()));

        // Repère perdu : reconstruction complète = journal construit bloc par bloc
        let instantane = |j: &sled::Tree| j.iter().filter_map(|r| r.ok()).collect::<Vec<_>>();
        let complet = instantane(&j);
        j.remove(Blockchain::L2_JOURNAL_TIP).unwrap();
        chain.sync_l2_journal();
        assert_eq!(instantane(&j), complet);

        // Repère en retard (arrêt avant l'indexation du bloc 2) : seul le trou est comblé
        for (k, _) in Blockchain::l2_journal_entries(&chain.get_block_by_height(2).unwrap()) { j.remove(k).unwrap(); }
        j.insert(Blockchain::L2_JOURNAL_TIP, bincode::serialize(&(1u64, "h1".to_string())).unwrap()).unwrap();
        chain.sync_l2_journal();
        assert_eq!(instantane(&j), complet);

        // Bascule : les blocs retirés emportent leurs entrées (sur le disque), le repère suit le nouveau sommet
        chain.truncate_to(1);
        assert_eq!(hauteurs(&chain, "WNS"), vec![1, 1]);
        assert_eq!(j.scan_prefix(b"WNS\0").count(), 2);
        chain.sync_l2_journal();                                          // repère au sommet : rien à refaire
        assert_eq!(j.scan_prefix(b"WNS\0").count(), 2);

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn index_utxo_suit_la_chaine() {
        let path = std::env::temp_dir().join(format!("wattcoin_index_utxo_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let sortie = |id: &str, montant: u64| tx(TransactionType::Standard, vec![],
            vec![TransactionOutput { stealth_address: "kyber.r".into(), kyber_capsule: id.into(), aes_vault: String::new(), amount: montant }]);
        chain.push_block(&block(1, vec![sortie("a", 1)])).unwrap();
        chain.push_block(&block(2, vec![sortie("b", 2), sortie("c", 3)])).unwrap();

        // find_utxo = l'ancien parcours complet des blocs
        let parcours = |c: &Blockchain, id: &str| (0..=c.current_height).rev().filter_map(|i| c.get_block_by_height(i))
            .flat_map(|b| b.transactions).flat_map(|t| t.outputs).find(|o| o.kyber_capsule == id);
        for id in ["GENESIS_KEY", "a", "b", "c", "absent"] { assert_eq!(chain.find_utxo(id), parcours(&chain, id), "{}", id); }
        assert_eq!(chain.find_utxo("c").unwrap().amount, 3);

        // Repère perdu, ou index vide (base d'avant L1-1) : reconstruction = index construit bloc par bloc
        let u = chain.db.open_tree("utxo_index").unwrap();
        let instantane = |t: &sled::Tree| t.iter().filter_map(|r| r.ok()).collect::<Vec<_>>();
        let complet = instantane(&u);
        chain.db.open_tree("l2_journal").unwrap().remove(Blockchain::L2_JOURNAL_TIP).unwrap();
        chain.sync_l2_journal();
        assert_eq!(instantane(&u), complet);
        u.clear().unwrap();
        chain.sync_l2_journal();
        assert_eq!(instantane(&u), complet);

        // Bascule : les sorties des blocs retirés quittent l'index
        chain.truncate_to(1);
        assert!(chain.find_utxo("b").is_none() && chain.find_utxo("c").is_none());
        assert_eq!(chain.find_utxo("a").unwrap().amount, 1);
        assert_eq!(u.len(), 2);                                            // GENESIS_KEY + "a"

        // Hauteur réécrite : l'ancien bloc 2 emporte ses sorties
        chain.push_block(&block(2, vec![sortie("d", 4)])).unwrap();
        chain.push_block(&block(2, vec![sortie("e", 5)])).unwrap();
        assert!(chain.find_utxo("d").is_none());
        assert_eq!(chain.find_utxo("e").unwrap().amount, 5);

        // Précaution (blocs NON validés, identifiant en double) : retirer un bloc n'efface que SES entrées
        chain.push_block(&block(3, vec![sortie("e", 6)])).unwrap();      // l'entrée "e" appartient désormais au bloc 3
        chain.push_block(&block(2, vec![sortie("f", 7)])).unwrap();      // le bloc 2 rejoué retire SES sorties, pas celle du bloc 3
        assert!(u.get("e").unwrap().is_some());

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn index_htlc_suit_la_chaine() {
        let path = std::env::temp_dir().join(format!("wattcoin_index_htlc_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let secret = hex::encode([7u8; 32]);
        let hash = hex::encode(sha2::Sha256::digest([7u8; 32]));
        let swap = crate::transaction::SwapContract { buyer_watt_address: "acheteur".into(), buyer_btc_address: String::new(),
            buyer_btc_pubkey: String::new(), seller_watt_address: "vendeur".into(), seller_btc_address: String::new(),
            seller_btc_pubkey: String::new(), watt_amount_flames: 50, btc_amount_sats: 1, htlc_hash: hash.clone() };
        let autre = crate::transaction::SwapContract { htlc_hash: "autre".into(), ..swap.clone() };
        let dex = tx(TransactionType::DexSettlement { clearing_price_sats: 1, total_volume_flames: 100, swaps: vec![swap.clone(), autre] }, vec![], vec![]);
        let lock = |montant: u64| tx(TransactionType::HTLCLock { hash: hash.clone(), timeout_block: 100 + montant }, vec![],
            vec![TransactionOutput { stealth_address: format!("htlc_watt_{}", montant), kyber_capsule: format!("lock_{}", montant), aes_vault: String::new(), amount: montant }]);
        let etat = |c: &Blockchain| { let s = c.get_htlc_state(&hash); (s.swap.map(|w| w.htlc_hash), s.lock_timeout, s.locked_amount, s.settled, s.refunded) };

        // Bloc 1 : le swap (et celui d'un AUTRE hash) ; bloc 2 : deux locks (le plus gros gagne) ; bloc 3 : le claim
        chain.push_block(&block(1, vec![dex])).unwrap();
        chain.push_block(&block(2, vec![lock(40), lock(60)])).unwrap();
        chain.push_block(&block(3, vec![tx(TransactionType::HTLCClaim { secret }, vec![], vec![])])).unwrap();
        assert_eq!(etat(&chain), (Some(hash.clone()), Some(160), 60, true, false));
        assert_eq!(chain.get_htlc_state("autre").swap.map(|w| w.htlc_hash), Some("autre".to_string()));

        // Version perdue (base d'avant "#ver") : reconstruction complète = index construit bloc par bloc
        let x = chain.db.open_tree("htlc_journal").unwrap();
        let instantane = |t: &sled::Tree| t.iter().filter_map(|r| r.ok()).collect::<Vec<_>>();
        let complet = instantane(&x);
        let j = chain.db.open_tree("l2_journal").unwrap();
        j.remove(Blockchain::DERIVED_INDEX_VERSION_KEY).unwrap();
        chain.sync_l2_journal();
        assert_eq!(instantane(&x), complet);
        assert!(j.get(Blockchain::DERIVED_INDEX_VERSION_KEY).unwrap().is_some());           // version réécrite
        assert_eq!(etat(&chain), (Some(hash.clone()), Some(160), 60, true, false));

        // Bascules : le claim part, puis les locks ; un refund rejoué à la place marque le remboursement
        chain.truncate_to(2);
        assert_eq!(etat(&chain), (Some(hash.clone()), Some(160), 60, false, false));
        chain.truncate_to(1);
        assert_eq!(etat(&chain), (Some(hash.clone()), None, 0, false, false));
        chain.push_block(&block(2, vec![tx(TransactionType::HTLCRefund { hash: hash.clone() }, vec![], vec![])])).unwrap();
        assert_eq!(etat(&chain), (Some(hash.clone()), None, 0, true, true));

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn index_supply_suit_la_chaine() {
        let path = std::env::temp_dir().join(format!("wattcoin_index_supply_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        // Coinbase de `montant` (dans aes_vault, comme le vrai mineur) ; une TX qui paie `frais`
        let cb = |n: u64, montant: u64| tx(TransactionType::Coinbase, vec![],
            vec![TransactionOutput { stealth_address: "COINBASE_r".into(), kyber_capsule: format!("cb{}", n), aes_vault: montant.to_string(), amount: montant }]);
        let paie = |n: u64, frais: u64| { let mut t = tx(TransactionType::Standard, vec![],
            vec![TransactionOutput { stealth_address: "kyber.r".into(), kyber_capsule: format!("p{}", n), aes_vault: String::new(), amount: 1 }]); t.fee = frais; t };
        // L'ancienne formule, bloc par bloc, sur NOTRE chaîne
        let formule = |c: &Blockchain| (0..=c.current_height).filter_map(|i| c.get_block_by_height(i)).map(|b| {
            let fees: u64 = b.transactions.iter().filter(|t| t.tx_type != TransactionType::Coinbase).map(|t| t.fee).sum();
            b.transactions.iter().filter(|t| t.tx_type == TransactionType::Coinbase)
                .map(|t| t.outputs.iter().filter_map(|o| o.aes_vault.parse::<u64>().ok()).sum::<u64>().saturating_sub(fees)).sum::<u64>()
        }).sum::<u64>();

        chain.push_block(&block(1, vec![cb(1, 100)])).unwrap();
        chain.push_block(&block(2, vec![cb(2, 110), paie(2, 10)])).unwrap();   // la coinbase contient les frais : 100 émis
        chain.push_block(&block(3, vec![cb(3, 100)])).unwrap();
        assert_eq!(chain.get_total_supply(), 300);
        assert_eq!(chain.get_total_supply(), formule(&chain));

        // Version perdue : reconstruction complète = même offre
        let sp = chain.db.open_tree("supply_index").unwrap();
        let instantane = |t: &sled::Tree| t.iter().filter_map(|r| r.ok()).collect::<Vec<_>>();
        let complet = instantane(&sp);
        chain.db.open_tree("l2_journal").unwrap().remove(Blockchain::DERIVED_INDEX_VERSION_KEY).unwrap();
        chain.sync_l2_journal();
        assert_eq!(instantane(&sp), complet);

        // Bascule : l'offre revient en arrière ; hauteur réécrite : l'offre suit le nouveau bloc
        chain.truncate_to(1);
        assert_eq!(chain.get_total_supply(), 100);
        chain.push_block(&block(2, vec![cb(20, 50)])).unwrap();
        chain.push_block(&block(2, vec![cb(21, 70)])).unwrap();
        assert_eq!(chain.get_total_supply(), 170);
        assert_eq!(chain.get_total_supply(), formule(&chain));

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    /// I-L : l'ANCIEN get_jackpot_info (partie L1), recopié tel quel : la référence du consensus
    fn ancien_jackpot(chain: &Blockchain) -> (u64, Vec<(String, String)>) {
        let mut tickets = Vec::new();
        let mut pot = 0u64;
        'block_loop: for result in chain.db.iter().rev() {
            if let Ok((_, value)) = result {
                if let Ok(block) = bincode::deserialize::<Block>(&value) {
                    for tx in &block.transactions {
                        if let TransactionType::HTLCLottery { player_pubkey, .. } = &tx.tx_type {
                            if !tx.outputs.is_empty() { tickets.push((tx.outputs[0].kyber_capsule.clone(), player_pubkey.clone())); }
                        }
                        if tx.tx_type == TransactionType::Coinbase || matches!(tx.tx_type, TransactionType::HTLCLottery { .. } | TransactionType::L2Challenge { .. }) {
                            for out in &tx.outputs {
                                if out.stealth_address == "LOTTERY_RESERVE" { pot += out.aes_vault.parse::<u64>().unwrap_or(0); }
                            }
                        }
                        if let TransactionType::LotteryPayout { .. } = &tx.tx_type { break 'block_loop; }
                    }
                }
            }
        }
        tickets.sort_by(|a, b| a.0.cmp(&b.0));
        (pot, tickets)
    }

    #[test]
    fn index_loto_suit_la_chaine() {
        let path = std::env::temp_dir().join(format!("wattcoin_index_loto_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let sortie = |addr: &str, id: &str, montant: u64| TransactionOutput { stealth_address: addr.into(), kyber_capsule: id.into(), aes_vault: montant.to_string(), amount: montant };
        let cb = |n: u64, taxe: u64| tx(TransactionType::Coinbase, vec![],
            vec![sortie("COINBASE_r", &format!("cb{}", n), 100), sortie("LOTTERY_RESERVE", &format!("taxe{}", n), taxe)]);
        let ticket = |id: &str, joueur: &str| tx(TransactionType::HTLCLottery { target_block: 10, player_pubkey: joueur.into() }, vec![],
            vec![sortie("LOTTERY_RESERVE", id, 5)]);
        let defi = tx(TransactionType::L2Challenge { l2_name: "WNS".into(), l2_height: 1, proof: vec![], reporter: "kyber.r".into() }, vec![],
            vec![sortie("kyber.r", "prime", 1), sortie("LOTTERY_RESERVE", "saisie", 99)]);
        let payout = |h: u64| tx(TransactionType::LotteryPayout { target_block: h, winner_pubkey: "gagnant".into() }, vec![],
            vec![sortie("JACKPOT_gagnant", &format!("JACKPOT_PAYOUT_{}", h), 1)]);
        let meme = |c: &Blockchain| { let n = c.get_jackpot_info(0); assert_eq!(n, ancien_jackpot(c)); n };
        let ids = |t: &[(String, String)]| t.iter().map(|(i, _)| i.clone()).collect::<Vec<_>>();

        // Tour 1 : taxe de coinbase, deux tickets, une caution saisie
        chain.push_block(&block(1, vec![cb(1, 10), ticket("t_a", "A")])).unwrap();
        chain.push_block(&block(2, vec![ticket("t_b", "B"), defi])).unwrap();
        let (pot, t) = meme(&chain);
        assert_eq!((pot, ids(&t)), (10 + 5 + 5 + 99, vec!["t_a".to_string(), "t_b".to_string()]));

        // Tirage au milieu du bloc 3 : ce qui est AVANT le payout ouvre le tour 2, ce qui est APRÈS ne compte jamais
        chain.push_block(&block(3, vec![cb(3, 20), ticket("t_c", "C"), payout(3), ticket("t_d", "D")])).unwrap();
        let (pot, t) = meme(&chain);
        assert_eq!((pot, ids(&t)), (20 + 5, vec!["t_c".to_string()]));
        chain.push_block(&block(4, vec![ticket("t_e", "E")])).unwrap();
        let (pot, t) = meme(&chain);
        assert_eq!((pot, ids(&t)), (20 + 5 + 5, vec!["t_c".to_string(), "t_e".to_string()]));

        // Version perdue : reconstruction complète = même index, même résultat
        let lo = chain.db.open_tree("lottery_index").unwrap();
        let instantane = |t: &sled::Tree| t.iter().filter_map(|r| r.ok()).collect::<Vec<_>>();
        let complet = instantane(&lo);
        chain.db.open_tree("l2_journal").unwrap().remove(Blockchain::DERIVED_INDEX_VERSION_KEY).unwrap();
        chain.sync_l2_journal();
        assert_eq!(instantane(&lo), complet);
        meme(&chain);

        // Bascule : le tirage disparaît, le tour 1 revient
        chain.truncate_to(2);
        let (pot, t) = meme(&chain);
        assert_eq!((pot, ids(&t)), (119, vec!["t_a".to_string(), "t_b".to_string()]));

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn index_depenses_suit_la_chaine() {
        let path = std::env::temp_dir().join(format!("wattcoin_index_depenses_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let depense = |id: &str| tx(TransactionType::Standard,
            vec![TransactionInput { utxo_id: id.into(), amount: 1, source_height: 0, owner_otp: String::new(), owner: 0 }], vec![]);
        // Une clé à usage unique sans signature : le marqueur L2EXIT_ d'une sortie de secours (one_time_keys)
        let sortie = tx(TransactionType::L2Exit { l2_name: "WNS".into(), proof: None, deposit: 3, owner_otp: String::new() }, vec![], vec![]);
        let marque = format!("L2EXIT_WNS_{}", deposit_id("WNS", 3));

        chain.push_block(&block(1, vec![depense("u1")])).unwrap();
        chain.push_block(&block(2, vec![depense("u2")])).unwrap();
        chain.push_block(&block(3, vec![sortie])).unwrap();
        assert!(chain.is_spent("u1") && chain.is_spent("u2") && chain.is_spent(&marque) && !chain.is_spent("u3"));

        // Redémarrage : le cache en RAM ne garde plus que les microblocs (aucun ici), l'index répond seul
        chain.rebuild_spent_cache();
        assert!(chain.spent_key_images.is_empty());
        assert!(chain.is_spent("u1") && chain.is_spent("u2") && chain.is_spent(&marque));

        // Version perdue : reconstruction complète = même index
        let sd = chain.db.open_tree("spent_index").unwrap();
        let instantane = |t: &sled::Tree| t.iter().filter_map(|r| r.ok()).collect::<Vec<_>>();
        let complet = instantane(&sd);
        chain.db.open_tree("l2_journal").unwrap().remove(Blockchain::DERIVED_INDEX_VERSION_KEY).unwrap();
        chain.sync_l2_journal();
        assert_eq!(instantane(&sd), complet);

        // Bascule : les dépenses des blocs retirés sont libérées, sans relire la chaîne
        chain.truncate_to(1);
        chain.rebuild_spent_cache();
        assert!(chain.is_spent("u1") && !chain.is_spent("u2") && !chain.is_spent(&marque));

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn le_noeud_tient_l_etat_final_du_l2() {
        let path = std::env::temp_dir().join(format!("wattcoin_etat_l2_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let mut user = wots::HyperKeys::new(&[5u8; 32], 0);
        let addr = format!("kyberB64.{}", hex::encode(user.root()));
        let sortie = |id: &str, montant: u64| TransactionOutput { stealth_address: addr.clone(), kyber_capsule: id.into(), aes_vault: String::new(), amount: montant };

        // Maillon 1 (bloc 2) : un dépôt de 100, puis un paiement signé qui le dépense en "a" (60) + "b" (40)
        let mut tree = L2Tree::new();
        let mut b = TraceBuilder::new(&mut tree, 0);
        b.deposit(sortie(&deposit_id("WNS", 0), 100)).unwrap();
        let mut t = tx(TransactionType::Standard,
            vec![TransactionInput { utxo_id: deposit_id("WNS", 0), amount: 100, source_height: 0, owner_otp: String::new(), owner: 0 }],
            vec![sortie("a", 60), sortie("b", 40)]);
        t.owners = vec![crate::transaction::OwnerProof { root: hex::encode(user.root()), signature: None }];
        let m = t.hash_data();
        t.owners[0].signature = Some(user.sign(0, &m, |_| false, |_| true).unwrap());
        b.tx(t).unwrap();
        let (u1, t1, steps1) = (b.steps.last().unwrap().root_after.clone(), trace_root(&b.steps), b.steps.clone());
        drop(b);
        let mut seq = wots::HyperKeys::new(&[9u8; 32], 0);
        let a1 = publish(anchor(&mut seq, 0, 1, crate::transaction::L2_GENESIS_ROOT, "e1", 1, 100, &u1, &t1, vec![]), &steps1);
        chain.push_block(&block(1, vec![])).unwrap();
        chain.push_block(&block(2, vec![a1])).unwrap();

        // Tant que l'ancrage est contestable, le nœud n'y touche pas
        for i in 3..=UNPEG_DELAY_BLOCKS { chain.push_block(&block(i, vec![])).unwrap(); }
        assert!(chain.l2_state("WNS").is_none());

        // Fenêtre close : les étapes sont rejouées, l'état retombe sur utxo_root et prouve chaque sortie
        chain.push_block(&block(UNPEG_DELAY_BLOCKS + 1, vec![])).unwrap();
        let (meta, etat) = chain.l2_state("WNS").unwrap();
        assert_eq!(meta, L2StateMeta { l2_height: 1, block_hash: "h2".into(), ok: true });
        assert_eq!(etat.root(), u1);
        let (feuille, chemin) = etat.prove_member("a").unwrap();
        assert!(crate::l2tree::verify_member(&u1, &feuille, &chemin));
        assert!(etat.get(&deposit_id("WNS", 0)).is_none()); // le dépôt a été dépensé

        // Un bloc rejoué (réorganisation courte) ne réapplique rien
        chain.push_block(&block(UNPEG_DELAY_BLOCKS + 1, vec![])).unwrap();
        assert_eq!(chain.l2_state("WNS").unwrap().0.ok, true);

        // Maillon 2 arrivé ÉLAGUÉ (étapes absentes) : à sa fin de fenêtre, l'état est marqué à récupérer
        let mut autre = L2Tree::new();
        autre.insert(sortie("x", 100)).unwrap();
        let a2 = anchor(&mut seq, 1, 2, "e1", "e2", 1, 100, &autre.root(), &t1, vec![]);
        let h2 = UNPEG_DELAY_BLOCKS + 2;
        chain.push_block(&block(h2, vec![a2])).unwrap();
        for i in (h2 + 1)..=(h2 + UNPEG_DELAY_BLOCKS - 1) { chain.push_block(&block(i, vec![])).unwrap(); }
        assert_eq!(chain.l2_state("WNS").unwrap().0, L2StateMeta { l2_height: 2, block_hash: format!("h{}", h2), ok: false });
        assert_eq!(chain.l2_state("WNS").unwrap().1.root(), u1); // l'état reste celui du maillon 1, jamais un faux

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn l_etat_se_recupere_aupres_d_un_pair() {
        let chemin = |qui: &str| std::env::temp_dir().join(format!("wattcoin_recup_l2_{}_{}", qui, std::process::id()));
        for qui in ["pair", "moi"] { let _ = std::fs::remove_dir_all(chemin(qui)); }
        let mut pair = Blockchain::new(chemin("pair").to_str().unwrap()).unwrap();
        let mut moi = Blockchain::new(chemin("moi").to_str().unwrap()).unwrap();
        let mut user = wots::HyperKeys::new(&[5u8; 32], 0);
        let addr = format!("kyberB64.{}", hex::encode(user.root()));
        let sortie = |id: &str, montant: u64| TransactionOutput { stealth_address: addr.clone(), kyber_capsule: id.into(), aes_vault: String::new(), amount: montant };

        // Maillon 1 (bloc 2) : un dépôt de 100, dépensé en "a" (60) + "b" (40)
        let mut tree = L2Tree::new();
        let mut b = TraceBuilder::new(&mut tree, 0);
        b.deposit(sortie(&deposit_id("WNS", 0), 100)).unwrap();
        let mut t = tx(TransactionType::Standard,
            vec![TransactionInput { utxo_id: deposit_id("WNS", 0), amount: 100, source_height: 0, owner_otp: String::new(), owner: 0 }],
            vec![sortie("a", 60), sortie("b", 40)]);
        t.owners = vec![crate::transaction::OwnerProof { root: hex::encode(user.root()), signature: None }];
        let m = t.hash_data();
        t.owners[0].signature = Some(user.sign(0, &m, |_| false, |_| true).unwrap());
        b.tx(t).unwrap();
        let (u1, t1, steps1) = (b.steps.last().unwrap().root_after.clone(), trace_root(&b.steps), b.steps.clone());
        drop(b);
        let mut seq = wots::HyperKeys::new(&[9u8; 32], 0);
        let a1 = anchor(&mut seq, 0, 1, crate::transaction::L2_GENESIS_ROOT, "e1", 1, 100, &u1, &t1, vec![]);
        let publie = publish(a1.clone(), &steps1);

        // Le pair a reçu les étapes ; moi, l'ancrage ÉLAGUÉ (nœud revenu après des mois) : mon état est à récupérer
        for i in 1..=(UNPEG_DELAY_BLOCKS + 1) {
            pair.push_block(&block(i, if i == 2 { vec![publie.clone()] } else { vec![] })).unwrap();
            moi.push_block(&block(i, if i == 2 { vec![a1.clone()] } else { vec![] })).unwrap();
        }
        assert!(pair.l2_state("WNS").unwrap().0.ok && pair.l2_state_to_recover().is_none());
        assert_eq!(moi.l2_state("WNS").unwrap().0.ok, false);
        assert_eq!(moi.l2_state_to_recover(), Some(("WNS".to_string(), 1, "h2".to_string(), u1.clone())));

        // Le pair ne sert que l'état EXACT demandé, et jamais un état douteux
        assert_eq!(pair.l2_state_batch("WNS", 1, "autre_bloc", 0, 1).0, 0);
        assert_eq!(moi.l2_state_batch("WNS", 1, "h2", 0, 1).0, 0);

        // Échange par lots (une case par lot). `falsifier` : le pair gonfle la sortie "a"
        let recuperer = |moi: &Blockchain, falsifier: bool| -> Result<bool, String> {
            let (n, _) = pair.l2_state_batch("WNS", 1, "h2", 0, 1);
            let mut r = moi.begin_l2_state_rebuild("WNS", n)?;
            loop {
                let (n2, mut lot) = pair.l2_state_batch("WNS", 1, "h2", r.next(), 1);
                assert_eq!(n2, n);
                if lot.is_empty() { break; }
                if falsifier && lot[0].1.id() == "a" { lot[0].1.output.amount += 1; }
                r.push(lot)?;
            }
            moi.finish_l2_state_rebuild("WNS", 1, "h2", r)
        };
        assert!(recuperer(&moi, true).unwrap_err().contains("racine"));  // pair menteur : refusé
        assert!(moi.l2_state("WNS").is_none());                            // rien d'adopté (arbre vidé, jamais servi)
        assert!(moi.l2_state_to_recover().is_some());
        assert_eq!(recuperer(&moi, false), Ok(true));                      // pair honnête : adopté
        let (meta, etat) = moi.l2_state("WNS").unwrap();
        assert_eq!(meta, L2StateMeta { l2_height: 1, block_hash: "h2".into(), ok: true });
        assert_eq!(etat.root(), u1);
        assert_eq!(etat.prove_member("a"), pair.l2_state("WNS").unwrap().1.prove_member("a"));
        assert!(moi.l2_state_to_recover().is_none());
        assert!(moi.begin_l2_state_rebuild("WNS", 3).is_err());           // un état sûr n'est jamais revidé

        drop(pair);
        drop(moi);
        for qui in ["pair", "moi"] { let _ = std::fs::remove_dir_all(chemin(qui)); }
    }

    #[test]
    fn inclusion_forcee_satisfaite_ou_gel() {
        let path = std::env::temp_dir().join(format!("wattcoin_force_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();

        // Bloc 1 : caution du séquenceur + dépôt de 5 pour l'utilisateur. Bloc 2 : ancrage #1 (le dépôt entre dans le L2).
        let mut seq = wots::HyperKeys::new(&[9u8; 32], 0);
        let mut user = wots::HyperKeys::new(&[3u8; 32], 0);
        let user_addr = format!("kyberB64.{}", hex::encode(user.root()));
        let lock = tx(TransactionType::L2BridgeLock { l2_target_name: "WNS".into(), l2_receiver_pubkey: user_addr.clone() }, vec![],
            vec![TransactionOutput { stealth_address: "BRIDGE_L2_WNS".into(), kyber_capsule: "depot_1".into(), aes_vault: "5".into(), amount: 5 }]);
        chain.push_block(&block(1, vec![stake(&hex::encode(seq.root()), "caution_1"), lock])).unwrap();
        let mut tree = L2Tree::new();
        let mut b = TraceBuilder::new(&mut tree, 0);
        b.deposit(chain.l2_deposits("WNS", 1)[0].clone()).unwrap();
        let steps1 = b.steps.clone();
        drop(b);
        let genesis = crate::transaction::L2_GENESIS_ROOT;
        let a1 = publish(anchor(&mut seq, 0, 1, genesis, "etat_1", 1, 5, &steps1[0].root_after, &trace_root(&steps1), vec![]), &steps1);
        chain.push_block(&block(2, vec![a1])).unwrap();
        // 4b-3a : bloc 3 : le séquenceur ré-ancre aussitôt (#2, trace vide) : les preuves contre #1 restent bonnes
        let u1 = steps1[0].root_after.clone();
        chain.push_block(&block(3, vec![anchor(&mut seq, 5, 2, "etat_1", "etat_2", 1, 5, &u1, &trace_root(&[]), vec![])])).unwrap();

        // La TX L2 censurée : l'utilisateur retire 2 vers le L1 et garde 3 (identifiant imposé)
        let dest = format!("kyberB64.{}", hex::encode([4u8; 32]));
        let mut l2 = Transaction { tx_type: TransactionType::Standard,
            inputs: vec![TransactionInput { utxo_id: deposit_id("WNS", 0), amount: 5, source_height: 0, owner_otp: String::new(), owner: 0 }],
            outputs: vec![
                TransactionOutput { stealth_address: format!("{}{}", EXIT_PREFIX, dest), kyber_capsule: String::new(), aes_vault: String::new(), amount: 2 },
                TransactionOutput { stealth_address: user_addr.clone(), kyber_capsule: String::new(), aes_vault: String::new(), amount: 3 }],
            fee: 0, wots_signature: None, public_key: String::new(),
            owners: vec![crate::transaction::OwnerProof { root: hex::encode(user.root()), signature: None }] };
        l2.outputs[1].kyber_capsule = crate::l2trace::force_output_id(&l2, 1);
        let m = l2.hash_data();
        l2.owners[0].signature = Some(user.sign(0, &m, |_| false, |_| true).unwrap());
        let h = hex::encode(l2.hash_data());
        let preuve = tree.prove_member(&deposit_id("WNS", 0)).unwrap();
        let force = |l2_height: u64, proofs: Vec<(crate::l2tree::Leaf, crate::l2tree::Path)>| tx(TransactionType::L2ForceTx {
            l2_name: "WNS".into(), l2_height, tx: bincode::serialize(&l2).unwrap(), proofs }, vec![], vec![]);
        let f = force(1, vec![preuve.clone()]);

        // Recevable contre un ancrage valide (#1 malgré #2 après lui), entrée prouvée ; jamais avec un ancrage dans le même bloc
        assert!(chain.check_force_tx(&f, 4, &mut HashSet::new()).is_ok());
        assert!(chain.check_force_tx(&force(2, vec![preuve.clone()]), 4, &mut HashSet::new()).is_ok());   // même argent sous #2
        assert!(chain.check_force_tx(&force(9, vec![preuve.clone()]), 4, &mut HashSet::new()).unwrap_err().contains("aucun ancrage valide"));
        let (mut faux, chemin) = preuve.clone(); faux.output.amount = 50;
        assert!(chain.check_force_tx(&force(1, vec![(faux, chemin)]), 4, &mut HashSet::new()).unwrap_err().contains("pas dans l'état"));
        assert!(chain.check_force_tx(&f, 4, &mut HashSet::from(["WNS".to_string()])).is_err());
        let mut bloc = HashSet::new();
        for _ in 0..MAX_FORCES_PER_BLOCK { chain.check_force_tx(&f, 4, &mut bloc).unwrap(); }
        assert!(chain.check_force_tx(&f, 4, &mut bloc).is_err());                     // au plus MAX_FORCES_PER_BLOCK par bloc

        // Bloc 4 : le forçage est gravé. Sans ancrage qui le satisfait, le L2 gèle après FORCE_DELAY_BLOCKS (bien avant le gel ordinaire)
        chain.push_block(&block(4, vec![f.clone()])).unwrap();
        assert_eq!(chain.pending_forces("WNS").len(), 1);
        assert!(!chain.l2_frozen("WNS", 4 + FORCE_DELAY_BLOCKS));
        assert!(chain.l2_frozen("WNS", 4 + FORCE_DELAY_BLOCKS + 1));

        // L'ancrage #3 inclut la TX forcée : il DOIT la déclarer, et rien d'autre
        let mut b = TraceBuilder::new(&mut tree, 1);
        b.tx(l2.clone()).unwrap();
        let steps2 = b.steps.clone();
        drop(b);
        let (u2, t2) = (steps2[0].root_after.clone(), trace_root(&steps2));
        let retrait = TransactionOutput { stealth_address: dest.clone(), kyber_capsule: crate::transaction::unpeg_capsule("WNS", 3, 0), aes_vault: "2".into(), amount: 2 };
        let a2 = |seq: &mut wots::HyperKeys, leaf: u64, forced: Vec<String>|
            publish(anchor_f(seq, leaf, 3, "etat_2", "etat_3", 1, 3, &u2, &t2, vec![retrait.clone()], forced), &steps2);
        assert!(chain.check_anchor_tx(&a2(&mut seq, 1, vec![]), &mut HashSet::new()).unwrap_err().contains("inclusions forcées"));            // oubli
        assert!(chain.check_anchor_tx(&a2(&mut seq, 2, vec![h.clone(), "cd".repeat(64)]), &mut HashSet::new()).unwrap_err().contains("inclusions forcées")); // invention
        assert!(chain.check_anchor_tx(&a2(&mut seq, 3, vec![h.clone()]), &mut HashSet::from(["FORCE:WNS:0".to_string()])).is_err()); // même bloc qu'un forçage
        let bon = a2(&mut seq, 4, vec![h.clone()]);
        assert!(chain.check_anchor_tx(&bon, &mut HashSet::new()).is_ok());

        // Bloc 5 : satisfait, plus rien en attente ; le gel ne vient plus que du silence ordinaire du séquenceur
        chain.push_block(&block(5, vec![bon])).unwrap();
        assert!(chain.pending_forces("WNS").is_empty());
        assert!(!chain.l2_frozen("WNS", 4 + FORCE_DELAY_BLOCKS + 1));
        assert!(chain.l2_frozen("WNS", 5 + L2_FREEZE_BLOCKS));

        // 4b-3a : l'entrée est désormais dépensée par #3 : la forcer encore contre #1 est refusé (rien qu'on puisse inclure)
        assert!(chain.check_force_tx(&f, 6, &mut HashSet::new()).unwrap_err().contains("déjà été dépensée"));

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn identifiant_inedit_contre_l_usurpation() {
        let path = std::env::temp_dir().join(format!("wattcoin_id_inedit_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let mut chain = Blockchain::new(path.to_str().unwrap()).unwrap();
        let g = chain.get_last_block().header;

        // Alice possède l'UTXO "cb1" (coinbase du bloc 1)
        let a = branche(&chain, &g, 1, 1, None);
        chain.validate_and_add_external_block(a[0].clone(), 1).unwrap();

        // Mallory recrée "cb1" : refusé. Un identifiant neuf passe, mais une seule fois par bloc ; jamais vide.
        let sortie = |id: &str| tx(TransactionType::Standard, vec![],
            vec![TransactionOutput { stealth_address: "kyber.mallory".into(), kyber_capsule: id.into(), aes_vault: String::new(), amount: 1 }]);
        let mut ids = HashSet::new();
        assert!(chain.check_new_outputs(&sortie("cb1"), &mut ids).unwrap_err().contains("existe déjà"));
        assert!(chain.check_new_outputs(&sortie("GENESIS_KEY"), &mut ids).unwrap_err().contains("existe déjà"));
        chain.check_new_outputs(&sortie("neuf"), &mut ids).unwrap();
        assert!(chain.check_new_outputs(&sortie("neuf"), &mut ids).unwrap_err().contains("en double"));
        assert!(chain.check_new_outputs(&sortie(""), &mut ids).unwrap_err().contains("sans identifiant"));

        // Le consensus : un bloc dont la coinbase reprend "cb1" est refusé ; le même bloc avec "cb2" passe
        let mut b = bloc_valide(&a[0].header, 2, 1, &chain.target);
        b.transactions[0].outputs[0].kyber_capsule = "cb1".into();
        b.header.tx_root = b.calculate_tx_root();
        chain.index_header(&b.header);
        let e = chain.validate_and_add_external_block(b.clone(), 2).unwrap_err();
        assert!(e.contains("IDENTIFIANT"), "{}", e);
        b.transactions[0].outputs[0].kyber_capsule = "cb2".into();
        b.header.tx_root = b.calculate_tx_root();
        chain.index_header(&b.header);
        chain.validate_and_add_external_block(b, 2).unwrap();

        drop(chain);
        let _ = std::fs::remove_dir_all(&path);
    }
}
