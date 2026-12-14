#![allow(dead_code)]
use serde::{Serialize, Deserialize};
use sha2::{Sha256, Sha512, Digest};
use wots::WotsSignature;

/// Nombre maximal de sous-adresses dépensées dans UNE transaction (borne anti-DoS de la vérification)
pub const MAX_OWNERS: usize = 16;

/// Taille maximale d'une preuve de fraude révélée (une étape, ses témoins et ses chemins)
pub const MAX_CHALLENGE_BYTES: usize = 8 * 1024 * 1024;

/// 4b-1 : inclusions forcées qu'un seul ancrage peut déclarer satisfaites
pub const MAX_FORCED_PER_ANCHOR: usize = 1024;


// ==================== WNS (LAYER 2) ====================
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum WnsAction {
    Register,
    Update,
    Transfer,
    Withdraw, // Pour l'Unpeg (Brûler sur L2, Récupérer sur L1)
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct L2Transaction {
    pub sender_pubkey: String,   // La clé WOTS+ de l'expéditeur
    pub next_pubkey: String,     // KEY ROLLING : La nouvelle clé pour le reste du solde
    pub action: WnsAction,       // L'action à effectuer
    pub domain_name: String,     // Le domaine, ex: "felps.watt"
    pub record_data: String,     // L'adresse Mixnet, IP, ou pubkey du nouveau proprio
    pub amount: u64,             // Montant à retirer/brûler (0 pour les autres actions)
    pub fee: u64,                // Frais = Prix d'enchère pour le domaine
    pub signature: String,       // Preuve cryptographique WOTS+
}

impl L2Transaction {
    // Hache les données pour vérifier la signature
    pub fn hash_data(&self) -> [u8; 64] {
        let mut hasher = sha2::Sha512::new();
        hasher.update(self.sender_pubkey.as_bytes());
        hasher.update(self.next_pubkey.as_bytes());
        
        let action_byte = match self.action {
            WnsAction::Register => 0u8,
            WnsAction::Update => 1u8,
            WnsAction::Transfer => 2u8,
            WnsAction::Withdraw => 3u8,
        };
        hasher.update(&[action_byte]);
        hasher.update(self.domain_name.as_bytes());
        hasher.update(self.record_data.as_bytes());
        hasher.update(&self.amount.to_be_bytes()); 
        hasher.update(&self.fee.to_be_bytes());
        
        let mut result = [0u8; 64];
        result.copy_from_slice(&hasher.finalize());
        result
    }
}

// ==================== SWAP CONTRACT ====================
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwapContract {
    pub buyer_watt_address: String,   
    pub buyer_btc_address: String,
    pub buyer_btc_pubkey: String,
    pub seller_watt_address: String,
    pub seller_btc_address: String,   
    pub seller_btc_pubkey: String,
    pub watt_amount_flames: u64,
    pub btc_amount_sats: u64,
    pub htlc_hash: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TransactionType {
    Coinbase,
	MicroCoinbase,
    Standard,
    HTLCLock { hash: String, timeout_block: u64 },
    HTLCClaim { secret: String },
    HTLCRefund { hash: String },
    DexSettlement { clearing_price_sats: u64, total_volume_flames: u64, swaps: Vec<SwapContract> },
    HTLCLottery { target_block: u64, player_pubkey: String },
    LotteryPayout { target_block: u64, winner_pubkey: String },
	MiningShare { miner_address: String, nonce: u64, hash: String, timestamp: i64 },
	// POUR L'OUVERTURE AUX L2 EXTERNES :
    // Le Séquenceur verrouille ses propres fonds pour prouver sa légitimité (Skin in the game)
    L2Stake { l2_name: String, sequencer_pubkey: String },
    // Le Séquenceur ferme sa chaîne et récupère ses fonds (après un délai de sécurité)
    L2Unstake { l2_name: String },
    // Le Séquenceur grave l'état de sa chaîne sur le L1. Les ancrages sont CHAÎNÉS (l2_height, prev_root)
    // et l2_total (somme de TOUS les soldes du L2, portée par la racine) doit égaler la réserve du pont
    // pour les dépôts L1 jusqu'au bloc l1_height (compteur 1:1).
    // Les `unpeg` PREMIÈRES sorties de la TX sont les retraits L2 → L1, payés par la réserve du pont.
    // v4 : utxo_root = arbre de l'ARGENT du L2 (sa somme EST l2_total), trace_root = les étapes qui l'ont fait bouger (contestables)
    L2Anchor { l2_name: String, l2_height: u64, prev_root: String, state_root: String, l1_height: u64, l2_total: u64,
               utxo_root: crate::l2tree::TreeRoot, trace_root: crate::l2trace::TraceRoot, sequencer_signature: String, unpeg: u16,
               // 4b-1 : les inclusions forcées que cet ancrage SATISFAIT (hash hex des TX forcées). Dans le hash ET signé :
               // un nœud revenu après l'élagage des étapes relit la liste sans elles.
               forced: Vec<String>,
               // 3c (option A) : les étapes de la trace (bincode de Vec<l2trace::Step>), PUBLIÉES avec l'ancrage.
               // Hors du hash de la TX (élagables après la rétention) : trace_root, signé par le séquenceur, les engage.
               steps: Vec<u8> },
	// L'utilisateur verrouille ses WATT pour lui-même sur le L2 !
    L2BridgeLock { 
        l2_target_name: String,       // ex: "WNS"
        l2_receiver_pubkey: String,   // La clé WOTS+ de l'utilisateur sur le L2 WNS
    },
    // CONTESTATION D'UN ANCRAGE L2, en deux temps (deux TX payées comme les autres) :
    // 1. l'engagement c = l2fraud::commitment(preuve, dénonciateur) : la preuve reste cachée
    L2ChallengeCommit { commitment: String },
    // 2. la révélation, recevable seulement si son engagement est gravé dans un bloc ANTÉRIEUR :
    //    personne ne peut recopier la preuve et toucher la prime. `proof` = l2fraud::FraudProof (bincode)
    L2Challenge { l2_name: String, l2_height: u64, proof: Vec<u8>, reporter: String },
    // SORTIE DE SECOURS (4a-2) : un L2 GELÉ rend son argent sur le L1, sans séquenceur. Aucune entrée L1 : la sortie prouvée
    // (feuille + chemin dans le utxo_root du dernier ancrage valide, ou None = le dépôt en attente n° `deposit`) paie
    // l'unique sortie + les frais. UNE preuve de propriété (owners[0]) signe toute la TX ; `owner_otp` ouvre les adresses cachées.
    L2Exit { l2_name: String, proof: Option<(crate::l2tree::Leaf, crate::l2tree::Path)>, deposit: u64, owner_otp: String },
    // INCLUSION FORCÉE (4b-1) : contre la censure. Le propriétaire grave sur le L1 (TX payée comme les autres) sa transaction L2
    // `tx` (bincode d'une Transaction Standard forçable), avec la preuve de CHAQUE entrée (feuille + chemin, même ordre)
    // dans l'utxo_root de l'ancrage valide #l2_height. Le séquenceur doit la satisfaire dans FORCE_DELAY_BLOCKS, sinon le L2 gèle.
    L2ForceTx { l2_name: String, l2_height: u64, tx: Vec<u8>, proofs: Vec<(crate::l2tree::Leaf, crate::l2tree::Path)> },
}

// L'Input
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransactionInput {
    pub utxo_id: String, // Identifiant strict (kyber_capsule d'origine)
    pub amount: u64, // On ne cache pas le montant, amount direct
    pub source_height: u64,
    #[serde(default)]
    pub owner_otp: String, // hex : révélé pour ouvrir l'engagement pq_watt_/L2_WATT_ (vide pour un output public)
    #[serde(default)]
    pub owner: u8,         // index de la preuve (dans tx.owners) qui couvre cet input — SIGNÉ
}

// Une preuve de propriété : une racine R_i + sa signature hypertree sur le hash COMPLET de la TX
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnerProof {
    pub root: String,                               // hex R_i (signé)
    pub signature: Option<wots::HyperSignature>,    // exclue du hash
}

// L'Output
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TransactionOutput {
    pub stealth_address: String,      
    pub kyber_capsule: String,        
    pub aes_vault: String, // Contient potentiellement l'OTP/Message chiffré pour le destinataire
    pub amount: u64,       // LE MONTANT EN CLAIR, LA FIN DE L'USINE À GAZ
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transaction {
    pub tx_type: TransactionType,
    pub inputs: Vec<TransactionInput>,
    pub outputs: Vec<TransactionOutput>,
    pub fee: u64, 
    pub wots_signature: Option<WotsSignature>, // réservée à l'unstake (clé de caution unique)
    pub public_key: String, 
    #[serde(default)]
    pub owners: Vec<OwnerProof>,               // une preuve par sous-adresse dépensée (max MAX_OWNERS)
}

impl Transaction {
	pub fn hash_data(&self) -> [u8; 64] {
        let mut hasher = Sha512::new();
        
        // SPLIT CONSENSUS : Sérialisation binaire canonique pure
        let mut temp_tx = self.clone();
        temp_tx.wots_signature = None; // On exclut la signature...
        temp_tx.public_key = String::new(); // On exclut la clé publique du hash !
        for proof in temp_tx.owners.iter_mut() { proof.signature = None; } // les racines restent signées
        // Données L2 d'un ancrage : engagées par trace_root (signé), donc hors du hash → un bloc élagué garde son tx_root
        if let TransactionType::L2Anchor { steps, .. } = &mut temp_tx.tx_type { steps.clear(); }
        
        if let Ok(bytes) = bincode::serialize(&temp_tx) {
            hasher.update(&bytes);
        }
        
        let result = hasher.finalize();
        let mut hash_arr = [0u8; 64];
        hash_arr.copy_from_slice(&result);
        hash_arr
    }
	
	// Clés à usage unique consommées par cette TX (anti-réutilisation) :
    // une feuille hypertree par preuve, ou la clé de caution d'un unstake.
    pub fn one_time_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.owners.iter()
            .filter_map(|o| o.signature.as_ref())
            .map(|s| s.one_time_key_hex())
            .collect();
        if let Some(s) = &self.wots_signature { keys.push(hex::encode(&s.public_key)); }
        // Ancrage L2 : la feuille hypertree du séquenceur est brûlée comme toute clé à usage unique
        if let TransactionType::L2Anchor { sequencer_signature, .. } = &self.tx_type {
            if let Ok(s) = serde_json::from_str::<wots::HyperSignature>(sequencer_signature) { keys.push(s.one_time_key_hex()); }
        }
        // Sortie de secours (4a-2) : chaque sortie d'un L2 ne sort qu'UNE fois (marqueur brûlé comme une clé à usage unique)
        if let Some((l2, id)) = self.l2_exit_id() { keys.push(format!("L2EXIT_{}_{}", l2, id)); }
        // Inclusion forcée (4b-1) : une TX L2 n'est forcée qu'UNE fois
        if let Some((l2, h)) = self.l2_force_id() { keys.push(format!("L2FORCE_{}_{}", l2, h)); }
        keys
    }

    /// 4a-2 : (L2, identifiant) de la sortie que fait sortir un L2Exit : la feuille prouvée, ou le dépôt en attente
    pub fn l2_exit_id(&self) -> Option<(String, String)> {
        let TransactionType::L2Exit { l2_name, proof, deposit, .. } = &self.tx_type else { return None };
        let id = match proof { Some((leaf, _)) => leaf.id().to_string(), None => crate::l2trace::deposit_id(l2_name, *deposit) };
        Some((l2_name.clone(), id))
    }

    /// 4b-1 : (L2, hash hex de la TX L2 forcée) d'un L2ForceTx : l'identifiant que l'ancrage liste dans `forced`
    pub fn l2_force_id(&self) -> Option<(String, String)> {
        let TransactionType::L2ForceTx { l2_name, tx, .. } = &self.tx_type else { return None };
        let inner: Transaction = bincode::deserialize(tx).ok()?;
        Some((l2_name.clone(), hex::encode(inner.hash_data())))
    }

    /// Octets de données L2 publiés par cette TX (les étapes d'un ancrage) : budget à part dans le bloc, hors du hash
    pub fn l2_data_len(&self) -> usize {
        if let TransactionType::L2Anchor { steps, .. } = &self.tx_type { steps.len() } else { 0 }
    }

    pub fn is_valid(&self) -> bool {
		let is_consensus_mint = matches!(self.tx_type, TransactionType::Coinbase | TransactionType::MicroCoinbase | TransactionType::LotteryPayout { .. });
		
		// Transactions sans frais (Certaines, comme HTLCClaim, ont besoin d'un output)
		let is_feeless = matches!(self.tx_type, 
			TransactionType::DexSettlement { .. } | 
			TransactionType::MiningShare { .. } |
			TransactionType::HTLCClaim { .. } | 
			TransactionType::HTLCRefund { .. }
		);

		// Signaux purs (Strictement 0 input et 0 output)
		let is_strictly_empty = matches!(self.tx_type, 
			TransactionType::DexSettlement { .. } | 
			TransactionType::MiningShare { .. }
		);

		// Sortie de secours (4a-2) : sans entrée L1, payée par la sortie prouvée (vérifiée par check_exit_tx)
		let is_l2_exit = matches!(self.tx_type, TransactionType::L2Exit { .. });

		// 1. Bloquer les transactions sans input (SAUF consensus/mint, feeless et sortie de secours)
		if !is_consensus_mint && !is_feeless && !is_l2_exit && self.inputs.is_empty() {
			println!("⛔ Rejet : Transaction standard sans input.");
			return false;
		}

		// 2. Empêcher la création d'outputs fantômes sur les signaux P2P
		if is_strictly_empty && (!self.outputs.is_empty() || !self.inputs.is_empty()) {
			println!("⛔ Rejet : Les DexSettlement et MiningShare ne peuvent avoir ni input ni output.");
			return false;
		}

		// 3. Règle structurelle stricte pour HTLCClaim
		if let TransactionType::HTLCClaim { .. } = self.tx_type {
			if !self.inputs.is_empty() || self.outputs.len() != 1 {
				println!("⛔ Rejet : HTLCClaim doit avoir 0 input et exactement 1 output.");
				return false;
			}
		}
		
		// 3.5 POUR LE REFUND
		if let TransactionType::HTLCRefund { .. } = self.tx_type {
			if !self.inputs.is_empty() || self.outputs.len() != 1 {
				println!("⛔ Rejet : HTLCRefund doit avoir 0 input et exactement 1 output.");
				return false;
			}
		}

		// 4. Bloquer l'underflow sur les frais
		let max_supply_flames = 10_000_000_000_u64 * 1_000_000_000_u64;
		if self.fee > max_supply_flames {
			println!("⛔ Rejet : Frais aberrants.");
			return false;
		}

        // 5. Signatures
        //    - Unstake : UNE clé de caution WOTS, aucune preuve hypertree
        //    - Sans input (mint, feeless) : ni signature ni preuve
        //    - Toute autre dépense : une preuve par sous-adresse, chacune signant TOUTE la TX
        let hash = self.hash_data();
        let reject = |msg: &str| { println!("⛔ Rejet : {}", msg); false };
        if matches!(self.tx_type, TransactionType::L2Unstake { .. }) {
            let Some(sig) = &self.wots_signature else { return reject("unstake sans signature de caution."); };
            if !self.owners.is_empty() || !wots::Wots::verify(sig, &hash) { return reject("signature WOTS+ (unstake) invalide."); }
        } else if is_l2_exit {
            // Sortie de secours : aucune entrée L1, UNE preuve de propriété qui signe toute la TX (destination comprise)
            if !self.inputs.is_empty() || self.wots_signature.is_some() || self.owners.len() != 1 { return reject("L2Exit : 0 input et exactement 1 preuve de propriété."); }
            let (Some(root), Some(sig)) = (decode32(&self.owners[0].root), self.owners[0].signature.as_ref()) else { return reject("L2Exit : preuve de propriété invalide ou non signée."); };
            if !sig.verify(&hash, &root) { return reject("L2Exit : signature hypertree invalide."); }
        } else if self.inputs.is_empty() {
            if self.wots_signature.is_some() || !self.owners.is_empty() { return reject("signature sur une transaction sans input."); }
        } else {
            if self.wots_signature.is_some() { return reject("signature WOTS simple interdite pour une dépense."); }
            if self.owners.is_empty() || self.owners.len() > MAX_OWNERS { return reject("nombre de preuves de propriété invalide."); }
            // a) Chaque input désigne une preuve existante, et chaque preuve couvre au moins un input
            let mut used = vec![false; self.owners.len()];
            for input in &self.inputs {
                match used.get_mut(input.owner as usize) {
                    Some(u) => *u = true,
                    None => return reject("input rattaché à une preuve inexistante."),
                }
            }
            if used.contains(&false) { return reject("preuve de propriété inutilisée."); }
            // b) Racines distinctes, feuilles distinctes, chaque preuve signe le hash complet
            let mut roots = std::collections::HashSet::new();
            let mut leaves = std::collections::HashSet::new();
            for proof in &self.owners {
                let Some(root) = decode32(&proof.root) else { return reject("racine de propriété invalide."); };
                let Some(sig) = &proof.signature else { return reject("preuve de propriété non signée."); };
                if !roots.insert(root) { return reject("racine de propriété en double."); }
                if !leaves.insert(sig.one_time_key_hex()) { return reject("feuille hypertree réutilisée dans la transaction."); }
                if !sig.verify(&hash, &root) { return reject("signature hypertree invalide."); }
            }
        }
		
        // 5 bis. L2 : le séquenceur s'identifie par une racine hypertree R ; l'ancrage porte une signature hypertree
        if let TransactionType::L2Stake { sequencer_pubkey, .. } = &self.tx_type {
            if decode32(sequencer_pubkey).is_none() { return reject("L2Stake : sequencer_pubkey doit être une racine hypertree (64 hex)."); }
        }
        if let TransactionType::L2Anchor { sequencer_signature, .. } = &self.tx_type {
            if serde_json::from_str::<wots::HyperSignature>(sequencer_signature).is_err() { return reject("L2Anchor : signature hypertree illisible."); }
        }
        // Nom de L2 canonique (A-Z, 0-9, _) : "wns" et "WNS" ne peuvent pas être deux L2 sur le même pont
        let l2_name = match &self.tx_type {
            TransactionType::L2Stake { l2_name, .. } | TransactionType::L2Unstake { l2_name } | TransactionType::L2Anchor { l2_name, .. }
            | TransactionType::L2Challenge { l2_name, .. } | TransactionType::L2Exit { l2_name, .. }
            | TransactionType::L2ForceTx { l2_name, .. } => Some(l2_name),
            TransactionType::L2BridgeLock { l2_target_name, .. } => Some(l2_target_name),
            _ => None,
        };
        if let Some(n) = l2_name {
            if n.is_empty() || n.len() > 32 || !n.bytes().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_') {
                return reject("nom de L2 invalide (A-Z, 0-9, _ ; 32 caractères max).");
            }
        }
        // Dépôt L1 → L2 : le destinataire est une adresse propriétaire <kyber>.<R> (sa sortie L2 lui appartiendra),
        // jamais un retrait ni un R nu. Un destinataire que l'arbre refuse bloquerait le L2 : refusé dès l'entrée.
        if let TransactionType::L2BridgeLock { l2_receiver_pubkey: r, .. } = &self.tx_type {
            if !is_kyber_owner_address(r) || r.starts_with(crate::l2trace::EXIT_PREFIX) {
                return reject("L2BridgeLock : destinataire attendu <kyber>.<R> (ni retrait, ni R nu).");
            }
        }
        // Sortie de secours : UNE sortie, vers une adresse propriétaire <kyber>.<R> (ni retrait L2, ni R nu)
        if is_l2_exit && (self.outputs.len() != 1 || !is_kyber_owner_address(&self.outputs[0].stealth_address)
            || self.outputs[0].stealth_address.starts_with(crate::l2trace::EXIT_PREFIX)) {
            return reject("L2Exit : exactement 1 sortie, vers une adresse <kyber>.<R>.");
        }
        // Contestation L2 : l'engagement est un SHA-512 ; la révélation porte une preuve lisible et bornée,
        // et une adresse <kyber>.<R> où verser la prime (un R nu la rendrait indépensable)
        if let TransactionType::L2ChallengeCommit { commitment } = &self.tx_type {
            if commitment.len() != 128 || hex::decode(commitment).is_err() { return reject("L2ChallengeCommit : engagement attendu (SHA-512, 128 hex)."); }
        }
        if let TransactionType::L2Challenge { proof, reporter, .. } = &self.tx_type {
            if !is_kyber_owner_address(reporter) { return reject("L2Challenge : dénonciateur attendu <kyber>.<R>."); }
            if proof.len() > MAX_CHALLENGE_BYTES || bincode::deserialize::<crate::l2fraud::FraudProof>(proof).is_err() {
                return reject("L2Challenge : preuve illisible ou trop lourde.");
            }
        }
        // Inclusion forcée (4b-1) : une TX L2 forçable, lisible et bornée, et UNE preuve par entrée (même identifiant, même montant,
        // et l'entrée appartient bien au signataire). L'appartenance des feuilles à la racine ancrée : check_force_tx (la chaîne).
        if let TransactionType::L2ForceTx { tx, proofs, .. } = &self.tx_type {
            if tx.len() > MAX_CHALLENGE_BYTES { return reject("L2ForceTx : transaction L2 trop lourde."); }
            let Ok(inner) = bincode::deserialize::<Transaction>(tx) else { return reject("L2ForceTx : transaction L2 illisible."); };
            if let Err(e) = crate::l2trace::check_forceable(&inner) { return reject(&format!("L2ForceTx : {}.", e)); }
            if proofs.len() != inner.inputs.len() { return reject("L2ForceTx : une preuve par entrée."); }
            for (input, (leaf, _)) in inner.inputs.iter().zip(proofs) {
                let owner_ok = inner.owners.get(input.owner as usize).map_or(false, |o| can_spend(&leaf.output, &o.root, &input.owner_otp));
                if leaf.id() != input.utxo_id || leaf.output.amount != input.amount || !owner_ok {
                    return reject("L2ForceTx : preuve d'une autre entrée, d'un autre montant ou d'un autre propriétaire.");
                }
            }
        }
        // Ancrage (4b-1) : la liste des inclusions forcées satisfaites est bornée, sans doublon, en hash hex (SHA-512)
        if let TransactionType::L2Anchor { forced, .. } = &self.tx_type {
            let mut seen = std::collections::HashSet::new();
            if forced.len() > MAX_FORCED_PER_ANCHOR
                || forced.iter().any(|h| h.len() != 128 || hex::decode(h).is_err() || !seen.insert(h.as_str())) {
                return reject("L2Anchor : liste des inclusions forcées invalide.");
            }
        }
        // Retraits L2 → L1 : les `unpeg` premières sorties d'un ancrage. L'identifiant UNPEG_… leur est RÉSERVÉ
        // (personne ne peut fabriquer un faux UTXO du même identifiant pour bloquer un retrait).
        let unpeg_count = if let TransactionType::L2Anchor { unpeg, .. } = &self.tx_type { *unpeg as usize } else { 0 };
        if unpeg_count > self.outputs.len() { return reject("L2Anchor : plus de retraits que de sorties."); }
        if self.outputs.iter().skip(unpeg_count).any(|o| o.kyber_capsule.starts_with("UNPEG_")) {
            return reject("identifiant UNPEG_ réservé aux retraits L2 → L1.");
        }
        // L1-0a : identifiants SYSTÈME réservés aux créations monétaires du consensus. Sinon, avec la règle
        // « identifiant inédit », un squatteur créerait d'avance COINBASE_CAPSULE_<h> et rendrait le bloc honnête h invalide.
        if !is_consensus_mint && self.outputs.iter().any(|o| SYSTEM_ID_PREFIXES.iter().any(|p| o.kyber_capsule.starts_with(p))) {
            return reject("identifiant de sortie réservé au système (coinbase, parts, taxe, jackpot, dépôt).");
        }

        // 6. Validation de la Preuve de Secret (HTLC)
        if let TransactionType::HTLCClaim { secret } = &self.tx_type {
            if secret.is_empty() { return false; }
            let secret_bytes = hex::decode(secret).unwrap_or_default();
            let real_hash = hex::encode(sha2::Sha256::digest(&secret_bytes));
            if real_hash != self.public_key { return false; }
        }

        if self.inputs.len() > 256 || self.outputs.len() > 256 { return false; }

        let mut total_vault_size = 0;
        for out in &self.outputs { total_vault_size += out.aes_vault.len(); }
        if total_vault_size > 8_388_608 { return false; }

        // VÉRIFICATION MATHÉMATIQUE CLASSIQUE ET INFAILLIBLE
        // (L2Exit : équilibrée par check_exit_tx, le montant prouvé n'est connu que de la chaîne)
        if !is_consensus_mint && !is_feeless && !is_l2_exit {
            let mut sum_in = 0u64;
            let mut sum_out = 0u64;
            
            for input in &self.inputs {
                sum_in = match sum_in.checked_add(input.amount) {
                    Some(s) => s,
                    None => return false, // Anti-Overflow
                };
            }
            
            for out in &self.outputs {
                sum_out = match sum_out.checked_add(out.amount) {
                    Some(s) => s,
                    None => return false, // Anti-Overflow
                };
            }
            
            let expected_in = match sum_out.checked_add(self.fee) {
                Some(s) => s,
                None => return false,
            };

            // Ancrage L2 : les retraits sont payés par la réserve du pont (vérifiée par check_anchor_tx), pas par les inputs
            let Some(unpegged) = self.outputs.iter().take(unpeg_count).try_fold(0u64, |acc, o| acc.checked_add(o.amount)) else { return false };
            let Some(sum_in) = sum_in.checked_add(unpegged) else { return false };

            if sum_in != expected_in {
                println!("⛔ Rejet : Les montants ne s'équilibrent pas (Entrée: {}, Sortie+Frais: {}).", sum_in, expected_in);
                return false;
            }
        }
        
        true
    }
}

// =====================================================================
// PROPRIÉTÉ DES OUTPUTS : un output appartient à une racine hypertree R
// =====================================================================
/// Racine "précédente" du tout premier ancrage d'un L2
pub const L2_GENESIS_ROOT: &str = "L2_GENESIS";

/// Message signé par le séquenceur pour ancrer un état L2.
/// Couvre le nom du L2 (pas de rejeu entre L2), le maillon (l2_height, prev_root),
/// l'état, la hauteur L1 des dépôts couverts, le total 1:1 et CHAQUE retrait (adresse, identifiant, montant).
/// 4b-1 : et la liste des inclusions forcées que l'ancrage déclare satisfaites.
pub fn anchor_message(l2_name: &str, l2_height: u64, prev_root: &str, state_root: &str, l1_height: u64, l2_total: u64,
                      utxo_root: &crate::l2tree::TreeRoot, trace_root: &crate::l2trace::TraceRoot, withdrawals: &[TransactionOutput],
                      forced: &[String]) -> [u8; 64] {
    let mut h = Sha512::new();
    h.update(b"wattcoin/l2anchor/v5"); // 4b-1 : v5 = + les inclusions forcées satisfaites
    for s in [l2_name, prev_root, state_root, utxo_root.hash.as_str(), trace_root.hash.as_str()] {
        h.update((s.len() as u64).to_be_bytes());
        h.update(s.as_bytes());
    }
    h.update(l2_height.to_be_bytes());
    h.update(l1_height.to_be_bytes());
    h.update(l2_total.to_be_bytes());
    h.update(utxo_root.sum.to_be_bytes());
    h.update(utxo_root.next_index.to_be_bytes());
    h.update(trace_root.len.to_be_bytes());
    h.update((withdrawals.len() as u64).to_be_bytes());
    for w in withdrawals {
        for s in [&w.stealth_address, &w.kyber_capsule] {
            h.update((s.len() as u64).to_be_bytes());
            h.update(s.as_bytes());
        }
        h.update(w.amount.to_be_bytes());
    }
    // 4b-1 : chaque inclusion forcée satisfaite (le séquenceur s'y engage par sa signature)
    h.update((forced.len() as u64).to_be_bytes());
    for f in forced {
        h.update((f.len() as u64).to_be_bytes());
        h.update(f.as_bytes());
    }
    let mut out = [0u8; 64];
    out.copy_from_slice(&h.finalize());
    out
}

/// Identifiant (UTXO) du i-ème retrait de l'ancrage #l2_height : unique, car un maillon n'existe qu'une fois
/// L1-0a : préfixes d'identifiants que seules les créations monétaires du consensus (Coinbase, MicroCoinbase, LotteryPayout) emploient
pub const SYSTEM_ID_PREFIXES: [&str; 7] = ["COINBASE_CAPSULE_", "SHARE_CAPSULE_", "TAX_CAPSULE_", "JACKPOT_PAYOUT_",
    "MICRO_COINBASE_", "L2_TAX_CAPSULE_", "DEPOSIT_"];

pub fn unpeg_capsule(l2_name: &str, l2_height: u64, i: usize) -> String {
    format!("UNPEG_{}_{}_{}", l2_name, l2_height, i)
}

/// Engagement caché d'un output : H("wattcoin/owner" || R || otp)
pub fn owner_commit(root: &[u8; 32], otp: &[u8; 32]) -> String {
    let mut h = Sha256::new();
    h.update(b"wattcoin/owner");
    h.update(root);
    h.update(otp);
    hex::encode(h.finalize())
}

pub fn decode32(hex_str: &str) -> Option<[u8; 32]> {
    hex::decode(hex_str).ok()?.try_into().ok()
}

/// La racine `root_hex` peut-elle dépenser cet output ?
/// - pq_watt_<C> / L2_WATT_<C>               : C == owner_commit(R, otp)  (caché)
/// - COINBASE_… / JACKPOT_… / <kyber>.<R>    : R public en fin d'adresse
/// - tout le reste (htlc_watt_, LOTTERY_RESERVE, BRIDGE_L2_, L2_STAKE_…) : jamais par cette voie
pub fn can_spend(out: &TransactionOutput, root_hex: &str, otp_hex: &str) -> bool {
    let Some(root) = decode32(root_hex) else { return false };
    let addr = &out.stealth_address;

    // Récompense de séquenceur : L2 mais PUBLIQUE (testé AVANT "L2_WATT_", qui est son préfixe)
    if let Some(rest) = addr.strip_prefix("L2_WATT_PUB_") {
        return rest.rsplit('.').next() == Some(hex::encode(root).as_str());
    }

    for prefix in ["pq_watt_", "L2_WATT_"] {
        if let Some(commit) = addr.strip_prefix(prefix) {
            let Some(otp) = decode32(otp_hex) else { return false };
            return commit == owner_commit(&root, &otp);
        }
    }

    let public_owner = if let Some(rest) = addr.strip_prefix("COINBASE_").or_else(|| addr.strip_prefix("JACKPOT_")) {
        rest.rsplit('.').next().unwrap_or(rest)
    } else if let Some((_, r)) = addr.rsplit_once('.') {
        r
    } else {
        return false;
    };
    public_owner == hex::encode(root)
}

/// Adresse de propriétaire valide : "<kyber>.<R_hex>" ou "<R_hex>" (R = 32 octets)
pub fn is_owner_address(addr: &str) -> bool {
    decode32(addr.rsplit('.').next().unwrap_or(addr)).is_some()
}

/// Adresse complète "<kyber>.<R_hex>" : clé Kyber non vide (le wallet retrouve sa sortie) et R valide (dépensable)
pub fn is_kyber_owner_address(addr: &str) -> bool {
    addr.len() <= 4096 && addr.rsplit_once('.').map_or(false, |(k, r)| !k.is_empty() && decode32(r).is_some())
}

#[cfg(test)]
mod owner_tests {
    use super::*;

    fn out(addr: &str) -> TransactionOutput {
        TransactionOutput { stealth_address: addr.to_string(), kyber_capsule: String::new(), aes_vault: String::new(), amount: 1 }
    }

    #[test]
    fn engagement_cache() {
        let (r, otp) = ([1u8; 32], [2u8; 32]);
        let o = out(&format!("pq_watt_{}", owner_commit(&r, &otp)));
        assert!(can_spend(&o, &hex::encode(r), &hex::encode(otp)));
        assert!(!can_spend(&o, &hex::encode([9u8; 32]), &hex::encode(otp))); // autre racine
        assert!(!can_spend(&o, &hex::encode(r), &hex::encode([3u8; 32])));   // autre otp
    }

    #[test]
    fn proprietaire_public() {
        let r = hex::encode([1u8; 32]);
        assert!(can_spend(&out(&format!("COINBASE_{}", r)), &r, ""));
        assert!(can_spend(&out(&format!("JACKPOT_kyberB64.{}", r)), &r, ""));
        assert!(can_spend(&out(&format!("kyberB64.{}", r)), &r, ""));
        assert!(!can_spend(&out(&format!("COINBASE_{}", r)), &hex::encode([2u8; 32]), ""));
    }

    #[test]
    fn jamais_depensables() {
        let r = hex::encode([1u8; 32]);
        for a in ["htlc_watt_abc", "LOTTERY_RESERVE", "BRIDGE_L2_WNS", "L2_STAKE_abc"] {
            assert!(!can_spend(&out(a), &r, &r));
        }
    }
	
    #[test]
    fn l2_public() {
        let r = hex::encode([1u8; 32]);
        assert!(can_spend(&out(&format!("L2_WATT_PUB_kyberB64.{}", r)), &r, ""));
        assert!(can_spend(&out(&format!("L2_WATT_PUB_{}", r)), &r, ""));
        assert!(!can_spend(&out(&format!("L2_WATT_PUB_{}", r)), &hex::encode([2u8; 32]), ""));
        assert!(is_owner_address(&format!("kyberB64.{}", r)));
        assert!(!is_owner_address("adresse_bidon"));
    }
	
    // subs[j] = sous-adresse de la preuve j ; owner_of[i] = preuve qui couvre l'input i
    fn signed_tx(subs: &[u64], owner_of: &[u8]) -> Transaction {
        let mut tx = Transaction { tx_type: TransactionType::Standard, inputs: vec![], outputs: vec![], fee: 0,
            wots_signature: None, public_key: String::new(), owners: vec![] };
        for (i, o) in owner_of.iter().enumerate() {
            tx.inputs.push(TransactionInput { utxo_id: format!("u{}", i), amount: 1, source_height: 0, owner_otp: String::new(), owner: *o });
        }
        tx.outputs.push(TransactionOutput { stealth_address: "pq_watt_x".into(), kyber_capsule: String::new(), aes_vault: String::new(), amount: owner_of.len() as u64 });
        let mut keys: Vec<wots::HyperKeys> = subs.iter().map(|s| wots::HyperKeys::new(&[7u8; 32], *s)).collect();
        for k in &keys { tx.owners.push(OwnerProof { root: hex::encode(k.root()), signature: None }); }
        let msg = tx.hash_data();
        for (j, k) in keys.iter_mut().enumerate() {
            tx.owners[j].signature = Some(k.sign(j as u64, &msg, |_| false, |_| true).unwrap());
        }
        tx
    }

    #[test]
    fn multi_proprietaires() {
        let tx = signed_tx(&[0, 1], &[0, 1, 1]);
        assert!(tx.is_valid());
        assert_eq!(tx.one_time_keys().len(), 2);

        let mut t = tx.clone(); t.inputs[0].owner = 1;          // input réattribué après signature
        assert!(!t.is_valid());
        let mut t = tx.clone(); t.owners.swap(0, 1);            // preuves permutées
        assert!(!t.is_valid());
        let mut t = tx.clone(); t.owners[1].signature = None;   // preuve non signée
        assert!(!t.is_valid());
        let mut t = tx.clone(); t.owners.pop();                 // input sans preuve
        assert!(!t.is_valid());

        assert!(!signed_tx(&[0, 1], &[0, 0]).is_valid());       // preuve inutile, pourtant bien signée
        assert!(!signed_tx(&[0, 0], &[0, 1]).is_valid());       // même racine deux fois
    }
	
	#[test]
    fn ancrage_l2_feuille_brulee() {
        let mut seq = wots::HyperKeys::new(&[9u8; 32], 0);
        let root = seq.root();
        let (u, t) = (crate::l2tree::L2Tree::new().root(), crate::l2trace::trace_root(&[]));
        let retrait = TransactionOutput { stealth_address: format!("kyberB64.{}", hex::encode([4u8; 32])),
            kyber_capsule: unpeg_capsule("WNS", 1, 0), aes_vault: "200".into(), amount: 200 };
        let w = vec![retrait.clone()];
        let msg = anchor_message("WNS", 1, L2_GENESIS_ROOT, "racine_etat", 5, 1_000, &u, &t, &w, &[]);
        let sig = seq.sign(0, &msg, |_| false, |_| true).unwrap();
        assert!(sig.verify(&msg, &root));
        assert!(!sig.verify(&anchor_message("WNS", 1, L2_GENESIS_ROOT, "autre_racine", 5, 1_000, &u, &t, &w, &[]), &root)); // état falsifié
        assert!(!sig.verify(&anchor_message("AUTRE", 1, L2_GENESIS_ROOT, "racine_etat", 5, 1_000, &u, &t, &w, &[]), &root)); // rejeu sur un autre L2
        assert!(!sig.verify(&anchor_message("WNS", 2, L2_GENESIS_ROOT, "racine_etat", 5, 1_000, &u, &t, &w, &[]), &root));  // autre maillon
        assert!(!sig.verify(&anchor_message("WNS", 1, L2_GENESIS_ROOT, "racine_etat", 5, 9_999, &u, &t, &w, &[]), &root));  // total 1:1 falsifié
        let mut u_faux = u.clone(); u_faux.sum = 1;
        assert!(!sig.verify(&anchor_message("WNS", 1, L2_GENESIS_ROOT, "racine_etat", 5, 1_000, &u_faux, &t, &w, &[]), &root)); // arbre de l'argent falsifié
        let mut t_faux = t.clone(); t_faux.len = 7;
        assert!(!sig.verify(&anchor_message("WNS", 1, L2_GENESIS_ROOT, "racine_etat", 5, 1_000, &u, &t_faux, &w, &[]), &root)); // trace falsifiée
        let mut detourne = retrait.clone(); detourne.stealth_address = format!("kyberB64.{}", hex::encode([5u8; 32]));
        assert!(!sig.verify(&anchor_message("WNS", 1, L2_GENESIS_ROOT, "racine_etat", 5, 1_000, &u, &t, &[detourne], &[]), &root)); // retrait détourné
        assert!(!sig.verify(&anchor_message("WNS", 1, L2_GENESIS_ROOT, "racine_etat", 5, 1_000, &u, &t, &[], &[]), &root));     // retrait supprimé
        assert!(!sig.verify(&anchor_message("WNS", 1, L2_GENESIS_ROOT, "racine_etat", 5, 1_000, &u, &t, &w, &["ab".repeat(64)]), &root)); // 4b-1 : forçage ajouté

        let leaf = sig.one_time_key_hex();
        let tx = Transaction {
            tx_type: TransactionType::L2Anchor { l2_name: "WNS".into(), l2_height: 1, prev_root: L2_GENESIS_ROOT.into(),
                state_root: "racine_etat".into(), l1_height: 5, l2_total: 1_000, utxo_root: u.clone(), trace_root: t.clone(),
                sequencer_signature: serde_json::to_string(&sig).unwrap(), unpeg: 1, forced: vec![], steps: vec![] },
            inputs: vec![], outputs: w, fee: 0, wots_signature: None, public_key: String::new(), owners: vec![],
        };
        assert_eq!(tx.one_time_keys(), vec![leaf]); // la feuille de l'ancrage part dans spent_key_images
    }

    #[test]
    fn depot_vers_une_adresse_proprietaire() {
        let lock = |receiver: &str| {
            let mut k = wots::HyperKeys::new(&[7u8; 32], 0);
            let mut tx = Transaction {
                tx_type: TransactionType::L2BridgeLock { l2_target_name: "WNS".into(), l2_receiver_pubkey: receiver.into() },
                inputs: vec![TransactionInput { utxo_id: "u0".into(), amount: 5, source_height: 0, owner_otp: String::new(), owner: 0 }],
                outputs: vec![TransactionOutput { stealth_address: "BRIDGE_L2_WNS".into(), kyber_capsule: "depot".into(), aes_vault: "5".into(), amount: 5 }],
                fee: 0, wots_signature: None, public_key: String::new(),
                owners: vec![OwnerProof { root: hex::encode(k.root()), signature: None }] };
            let msg = tx.hash_data();
            tx.owners[0].signature = Some(k.sign(0, &msg, |_| false, |_| true).unwrap());
            tx
        };
        let r = hex::encode([4u8; 32]);
        assert!(lock(&format!("kyberB64.{}", r)).is_valid());
        assert!(!lock(&r).is_valid());                              // R nu : indépensable sur le L2
        assert!(!lock(&format!(".{}", r)).is_valid());              // clé Kyber vide
        assert!(!lock(&format!("EXIT_kyberB64.{}", r)).is_valid()); // un dépôt n'est jamais un retrait
        assert!(!lock("kyberB64.pas_une_racine").is_valid());
    }

    /// Une TX payée (1 input de 5, VRAIMENT signé) d'un type donné
    fn paid(tx_type: TransactionType, outputs: Vec<TransactionOutput>, fee: u64) -> Transaction {
        let mut k = wots::HyperKeys::new(&[7u8; 32], 0);
        let mut tx = Transaction { tx_type,
            inputs: vec![TransactionInput { utxo_id: "u0".into(), amount: 5, source_height: 0, owner_otp: String::new(), owner: 0 }],
            outputs, fee, wots_signature: None, public_key: String::new(),
            owners: vec![OwnerProof { root: hex::encode(k.root()), signature: None }] };
        let msg = tx.hash_data();
        tx.owners[0].signature = Some(k.sign(0, &msg, |_| false, |_| true).unwrap());
        tx
    }

    #[test]
    fn contestation_engagement_puis_revelation() {
        let r = hex::encode([4u8; 32]);
        let reporter = format!("kyberB64.{}", r);
        let monnaie = TransactionOutput { stealth_address: reporter.clone(), kyber_capsule: "monnaie".into(), aes_vault: String::new(), amount: 4 };
        let vide = crate::l2tree::L2Tree::new().root();
        let proof = crate::l2fraud::FraudProof::BadFirst { s: crate::l2fraud::StepProof {
            step: crate::l2trace::Step { index: 0, kind: crate::l2trace::StepKind::Deposit { k: 0, output: monnaie.clone() },
                root_before: vide.clone(), root_after: vide, deposits_before: 0, exits_before: 0 },
            path: vec![] } };
        let bytes = bincode::serialize(&proof).unwrap();

        // 1. Engagement : un SHA-512, payé comme toute transaction
        let c = crate::l2fraud::commitment(&proof, &reporter);
        assert!(paid(TransactionType::L2ChallengeCommit { commitment: c }, vec![monnaie.clone()], 1).is_valid());
        assert!(!paid(TransactionType::L2ChallengeCommit { commitment: "abc".into() }, vec![monnaie.clone()], 1).is_valid());

        // 2. Révélation : preuve lisible, dénonciateur <kyber>.<R>, L2 canonique, payée elle aussi
        let reveal = |name: &str, reporter: &str, proof: Vec<u8>| paid(
            TransactionType::L2Challenge { l2_name: name.into(), l2_height: 1, proof, reporter: reporter.into() }, vec![monnaie.clone()], 1);
        assert!(reveal("WNS", &reporter, bytes.clone()).is_valid());
        assert!(!reveal("WNS", &r, bytes.clone()).is_valid());          // R nu : la prime serait indépensable
        assert!(!reveal("WNS", &reporter, vec![1, 2, 3]).is_valid());   // preuve illisible
        assert!(!reveal("wns", &reporter, bytes.clone()).is_valid());   // nom de L2 non canonique
    }

    #[test]
    fn inclusion_forcee_regles_statiques() {
        // La TX L2 censurée : R (graine 8) dépense "a" (60) et en retire 30 vers le L1, identifiant imposé pour la monnaie
        let mut moi = wots::HyperKeys::new(&[8u8; 32], 0);
        let addr = format!("kyberB64.{}", hex::encode(moi.root()));
        let feuille = crate::l2tree::Leaf { output: TransactionOutput { stealth_address: addr.clone(), kyber_capsule: "a".into(), aes_vault: String::new(), amount: 60 }, next_id: String::new() };
        let mut arbre = crate::l2tree::L2Tree::new();
        arbre.insert(feuille.output.clone()).unwrap();
        let mut l2 = Transaction { tx_type: TransactionType::Standard,
            inputs: vec![TransactionInput { utxo_id: "a".into(), amount: 60, source_height: 0, owner_otp: String::new(), owner: 0 }],
            outputs: vec![TransactionOutput { stealth_address: format!("{}{}", crate::l2trace::EXIT_PREFIX, addr), kyber_capsule: String::new(), aes_vault: String::new(), amount: 30 },
                          TransactionOutput { stealth_address: addr.clone(), kyber_capsule: String::new(), aes_vault: String::new(), amount: 30 }],
            fee: 0, wots_signature: None, public_key: String::new(), owners: vec![OwnerProof { root: hex::encode(moi.root()), signature: None }] };
        l2.outputs[1].kyber_capsule = crate::l2trace::force_output_id(&l2, 1);
        let m = l2.hash_data();
        l2.owners[0].signature = Some(moi.sign(0, &m, |_| false, |_| true).unwrap());
        let preuve = arbre.prove_member("a").unwrap();

        let force = |l2: &Transaction, proofs: Vec<(crate::l2tree::Leaf, crate::l2tree::Path)>| paid(
            TransactionType::L2ForceTx { l2_name: "WNS".into(), l2_height: 1, tx: bincode::serialize(l2).unwrap(), proofs },
            vec![TransactionOutput { stealth_address: addr.clone(), kyber_capsule: "monnaie".into(), aes_vault: String::new(), amount: 4 }], 1);
        let ok = force(&l2, vec![preuve.clone()]);
        assert!(ok.is_valid());
        assert_eq!(ok.l2_force_id(), Some(("WNS".to_string(), hex::encode(l2.hash_data()))));
        assert!(ok.one_time_keys().contains(&format!("L2FORCE_WNS_{}", hex::encode(l2.hash_data()))));

        assert!(!force(&l2, vec![]).is_valid());                                                 // preuve manquante
        let mut gonflee = preuve.clone(); gonflee.0.output.amount = 61;
        assert!(!force(&l2, vec![gonflee]).is_valid());                                          // autre montant
        let mut autre = preuve.clone(); autre.0.output.stealth_address = format!("kyberB64.{}", hex::encode([3u8; 32]));
        assert!(!force(&l2, vec![autre]).is_valid());                                            // pas à moi
        let mut libre = l2.clone(); libre.outputs[1].kyber_capsule = "libre".into();
        let m = libre.hash_data();
        libre.owners[0].signature = Some(moi.sign(1, &m, |_| false, |_| true).unwrap());
        assert!(!force(&libre, vec![preuve.clone()]).is_valid());                                // identifiant non imposé : pas forçable
    }

    #[test]
    fn identifiants_systeme_reserves() {
        let addr = format!("kyberB64.{}", hex::encode([4u8; 32]));
        let sortie = |id: &str| paid(TransactionType::Standard,
            vec![TransactionOutput { stealth_address: addr.clone(), kyber_capsule: id.into(), aes_vault: String::new(), amount: 4 }], 1);
        assert!(sortie("ma_capsule").is_valid());                                                // identifiant libre
        for p in SYSTEM_ID_PREFIXES {
            assert!(!sortie(&format!("{}1000", p)).is_valid(), "{} doit être réservé", p);       // squat refusé
        }
    }
}