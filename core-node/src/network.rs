use tokio::net::{TcpListener, TcpStream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::time::Duration;
use serde::{Serialize, Deserialize};
use rand::Rng;
use once_cell::sync::Lazy;
use crate::block::{Block, BlockHeader};
use crate::blockchain::{Blockchain, BranchPlan, HeaderSync, MAX_BLOCKS_BATCH_BYTES, MAX_HEADERS_PER_MSG, MAX_PENDING_HEADERS};
use crate::transaction::{Transaction, TransactionType};
use crate::api::{Order, SharedPool};
use crate::mixnet::OnionPacket;

// Le channel gère du binaire pur (Vec<u8>)
pub type ActivePeers = Arc<Mutex<HashMap<String, mpsc::Sender<Vec<u8>>>>>;
pub static HIGHEST_KNOWN_BLOCK: AtomicU64 = AtomicU64::new(0);
// BOUCLIER ANTI-DOS & BAN LIST
pub static BANNED_PEERS: Lazy<Mutex<HashMap<String, i64>>> = Lazy::new(|| Mutex::new(HashMap::new()));
// Ordres DEX clos (annulés OU entièrement exécutés) : id -> date d'oubli. Empêche leur résurrection via la synchro P2P
pub static CLOSED_ORDERS: Lazy<Mutex<HashMap<String, i64>>> = Lazy::new(|| Mutex::new(HashMap::new()));
// Parts de minage acceptées : hash de la part -> hauteur du tour vérifié (seuls le bloc en cours et le suivant sont gardés)
pub static SHARE_ROUNDS: Lazy<Mutex<HashMap<String, u64>>> = Lazy::new(|| Mutex::new(HashMap::new()));
// 4a-3d : LA reconstruction d'état L2 du nœud (une seule à la fois) : (jeton de la connexion, date de son dernier lot)
pub static L2_STATE_SYNC: Lazy<Mutex<Option<(u32, i64)>>> = Lazy::new(|| Mutex::new(None));
const L2_STATE_SYNC_TIMEOUT_SECS: i64 = 120; // connexion muette depuis 2 min : une autre peut reprendre (l'arbre est revidé)
// Mempool
pub const MAX_MEMPOOL_TXS: usize = 2000;
pub const MAX_DEX_ORDERS: usize = 1000;
// DEX
pub const ORDER_LIFETIME_SECS: i64 = 7200; // Un ordre vit 2 h
// Network
const MAX_PEERS: usize = 50;
const BAN_DURATION_SECS: i64 = 3600; // Banni pour 1 heure


#[derive(Serialize, Deserialize, Debug)]
pub enum P2PMessage {
    Handshake { genesis_hash: String, current_height: u64, sender_port: String },
    // AJOUT DU DERNIER INDEX L2 DANS LA REQUÊTE
    SyncRequest { locator_hashes: Vec<String>, last_l2_index: u64, sender_port: String },
    // AJOUT DES MICROBLOCS L2 DANS LA RÉPONSE
    SyncResponse { blocks: Vec<Block>, micro_blocks: Vec<crate::block::MicroBlock> },
    NewBlock { block: Block, sender_port: String }, 
    WhisperTransaction { tx: Transaction },    
    BroadcastTransaction { tx: Transaction },  
    BroadcastOrder { order: Order },
    GetMempool,
    MempoolSync { txs: Vec<Transaction> },
	BroadcastMicroBlock { micro_block: crate::block::MicroBlock },
	RelayOnion { packet: OnionPacket },
    NodeAnnouncement { 
        kyber_pubkey: String, 
        ip_port: String, 
        is_lighthouse: bool,
        timestamp: i64,
        pow_hash: String,     // Le hash RandomX
        nonce: u64,           // Le sel pour trouver le PoW
    },
    // Annulation d'un ordre DEX : on transmet le jeton, chaque nœud recalcule l'id
    CancelOrder { token: String },
    // 3c-4b-3b : synchro des en-têtes. Localisateurs → au plus MAX_HEADERS_PER_MSG en-têtes de la chaîne active du pair
    GetHeaders { locators: Vec<String> },
    Headers { headers: Vec<BlockHeader> },
    // 3c-4c : corps de blocs par lots (≤ MAX_BLOCKS_BATCH_BYTES), après `from` sur la chaîne active du pair
    GetBlocks { from: String },
    Blocks { blocks: Vec<Block> },
    // 4a-3d : l'état FINAL d'un L2 (ses cases), pour UN ancrage définitif précis (l2_height + hash de son bloc), à partir de la case `from`
    GetL2State { l2_name: String, l2_height: u64, block_hash: String, from: u64 },
    // next_index = 0 : « je n'ai pas cet état ». Lot vide : plus aucune case après `from` (fin de l'instantané)
    L2State { l2_name: String, l2_height: u64, next_index: u64, leaves: Vec<(u64, crate::l2tree::Leaf)> },
}

// Le profil enregistré dans la base de données Sled
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DhtRecord {
    pub kyber_pubkey: String,
    pub ip_port: String,      // L'adresse IP et le port (vide si le nœud est caché)
    pub is_lighthouse: bool,  // Vrai si le nœud a passé le test TCP
    pub last_seen: i64,       // Timestamp de la dernière validation
}






// ====================================================================
// HYGIÈNE MEMPOOL & DEX : règles uniques (P2P, API, mineur)
// ====================================================================

// Clé HTLC d'un claim/refund (le hash du secret)
fn htlc_key(tx: &Transaction) -> Option<String> {
    use sha2::Digest;
    match &tx.tx_type {
        TransactionType::HTLCClaim { secret } => Some(hex::encode(sha2::Sha256::digest(&hex::decode(secret).unwrap_or_default()))),
        TransactionType::HTLCRefund { hash } => Some(hash.clone()),
        _ => None,
    }
}

// Clés consommées par une TX : ses UTXO + sa clé à usage unique (feuille hypertree ou clé de caution)
fn tx_spent_keys(tx: &Transaction) -> Vec<String> {
    let mut keys: Vec<String> = tx.inputs.iter().map(|i| i.utxo_id.clone()).collect();
    for k in tx.one_time_keys() { keys.push(k); }
    keys
}

// PORTE D'ENTRÉE UNIQUE de la mempool (hors parts de minage, vérifiées par RandomX)
pub fn check_tx_admission(chain: &Blockchain, pool: &[Transaction], tx: &Transaction) -> Result<(), String> {
    // 1. Les transactions système ne circulent jamais
    if matches!(tx.tx_type, TransactionType::Coinbase | TransactionType::MicroCoinbase
        | TransactionType::DexSettlement { .. } | TransactionType::LotteryPayout { .. }
        | TransactionType::MiningShare { .. }) {
        return Err("❌ Transaction système interdite en mempool".into());
    }
    // 2. Doublon exact
    let h = tx.hash_data();
    if pool.iter().any(|m| m.hash_data() == h) { return Err("✅ TX déjà en mempool".into()); }
    // 3. Mempool pleine
    if pool.len() >= MAX_MEMPOOL_TXS { return Err("❌ Réseau saturé".into()); }
    // 4. Maths + signature
    if !tx.is_valid() { return Err("❌ Math ou signature invalide".into()); }
    // 5. Frais minimum (mêmes règles que prepare_block_template)
    let is_pure_l2 = !tx.outputs.is_empty() && tx.outputs.iter().all(|o| o.stealth_address.starts_with("L2_WATT_"));
    if !matches!(tx.tx_type, TransactionType::HTLCClaim { .. } | TransactionType::HTLCRefund { .. }) {
        let is_l1_interop = matches!(tx.tx_type, TransactionType::L2Anchor { .. } | TransactionType::L2BridgeLock { .. }
            | TransactionType::L2Stake { .. } | TransactionType::L2Unstake { .. });
        let weight_kb = (bincode::serialized_size(tx).unwrap_or(0) as f64 / 1024.0).ceil() as u64;
        let min_fee = if is_pure_l2 && !is_l1_interop { std::cmp::max(100, weight_kb * 2) } else { std::cmp::max(1000, weight_kb * 20) };
        if tx.fee < min_fee { return Err(format!("❌ Frais insuffisants ({} < {} Flames)", tx.fee, min_fee)); }
    }
    // 6. UTXO / clé WOTS+ : pas de doublon interne, pas dépensés on-chain, pas réservés en mempool
    let keys = tx_spent_keys(tx);
    let mut uniq: std::collections::HashSet<String> = std::collections::HashSet::new();
    if !keys.iter().all(|k| uniq.insert(k.clone())) { return Err("❌ Input dupliqué dans la transaction".into()); }
    if let Some(k) = keys.iter().find(|k| chain.spent_key_images.contains(*k)) {
        return Err(format!("❌ UTXO ou clé WOTS+ déjà dépensé on-chain ({}…)", k.get(0..16).unwrap_or(k)));
    }
    for m in pool {
        if tx_spent_keys(m).iter().any(|k| uniq.contains(k)) { return Err("❌ UTXO déjà en cours de dépense dans la mempool".into()); }
    }
    // 7. Existence et montant réel des inputs (L1 ET L2 : find_utxo couvre les deux couches)
    for input in &tx.inputs {
        match chain.find_utxo(&input.utxo_id) {
            None => return Err(format!("❌ UTXO fantôme ({})", input.utxo_id)),
            Some(u) if u.amount != input.amount => return Err("❌ Montant d'input falsifié".into()),
            _ => {}
        }
    }
    // 8. HTLC : règles du consensus + un seul règlement par hash en mempool
    if let Some(k) = htlc_key(tx) {
        chain.check_htlc_tx(tx, chain.current_height + 1, &mut std::collections::HashSet::new())?;
        if pool.iter().any(|m| htlc_key(m).as_ref() == Some(&k)) { return Err("❌ HTLC : règlement déjà en mempool".into()); }
    }
    // 9. UNSTAKE : même règle que le consensus (seul le détenteur de la clé de retrait, et pas tant qu'il reste contestable)
    chain.check_unstake_tx(tx, chain.current_height + 1, &mut std::collections::HashSet::new())?;
    // 9 bis. ANCRAGE L2 : même règle que le consensus (séquenceur élu, maillon suivant, total 1:1)
    //        + un seul ancrage par L2 en mempool
    if let TransactionType::L2Anchor { l2_name, .. } = &tx.tx_type {
        if pool.iter().any(|m| matches!(&m.tx_type, TransactionType::L2Anchor { l2_name: n, .. } if n == l2_name)) {
            return Err("❌ ANCRAGE : un ancrage de ce L2 est déjà en mempool".into());
        }
    }
    chain.check_anchor_tx(tx, &mut std::collections::HashSet::new())?;
    // 9 bis-bis. DÉPÔT L2 (4a-1) : même règle que le consensus (jamais vers un L2 gelé)
    chain.check_deposit_tx(tx, chain.current_height + 1)?;
    // 9 bis-ter. SORTIE DE SECOURS (4a-2) : même règle que le consensus (L2 gelé, sortie prouvée, une seule fois)
    chain.check_exit_tx(tx, chain.current_height + 1)?;
    // 9 bis-quater. INCLUSION FORCÉE (4b-3b) : même règle que le consensus (L2 non gelé, entrées prouvées et encore là).
    //               Une seule fois par TX L2 : son marqueur L2FORCE_ passe par tx_spent_keys (étape 6)
    chain.check_force_tx(tx, chain.current_height + 1, &mut std::collections::HashSet::new())?;
    // 9 ter. CONTESTATION L2 : même règle que le consensus + une seule contestation par ancrage en mempool
    if let TransactionType::L2Challenge { l2_name, l2_height, .. } = &tx.tx_type {
        if pool.iter().any(|m| matches!(&m.tx_type, TransactionType::L2Challenge { l2_name: n, l2_height: h, .. } if n == l2_name && h == l2_height)) {
            return Err("❌ CONTESTATION : cet ancrage est déjà contesté en mempool".into());
        }
    }
    chain.check_challenge_tx(tx, chain.current_height + 1, &mut std::collections::HashSet::new())?;
    // 10. PROPRIÉTÉ : chaque input appartient au signataire (même règle que le consensus)
    chain.check_ownership(tx)?;
    // 11. IDENTIFIANT INÉDIT (L1-0b) : chaque sortie porte un identifiant jamais vu sur la chaîne (même règle que le consensus).
    //     Deux TX de la mempool avec le même identifiant : la purge garde la plus ancienne, le mineur n'en met qu'une par bloc.
    chain.check_new_outputs(tx, &mut std::collections::HashSet::new())?;
    Ok(())
}

// PURGE UNIQUE : à appeler après chaque changement de la chaîne (bloc reçu, bloc miné, synchro, fork)
pub fn purge_mempool(chain: &Blockchain, pool: &mut Vec<Transaction>) {
    let tip = chain.current_height;
    let before = pool.len();
    let mut seen = std::collections::HashSet::new();
    let mut reserved: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut htlc_reserved = std::collections::HashSet::new();
    let mut anchored = std::collections::HashSet::new();
    let mut challenged = std::collections::HashSet::new();
    let mut output_ids = std::collections::HashSet::new(); // L1-0b
    let mut rounds = SHARE_ROUNDS.lock().unwrap();
    // Parts : on ne garde que le tour du bloc en cours (tip, incluses dans tip+1) et le suivant (tip+1)
    rounds.retain(|_, h| *h >= tip);

    pool.retain(|tx| {
        // 1. Doublon exact
        if !seen.insert(tx.hash_data()) { return false; }
        match &tx.tx_type {
            // 2. Jamais de transaction système en mempool
            TransactionType::Coinbase | TransactionType::MicroCoinbase
            | TransactionType::DexSettlement { .. } | TransactionType::LotteryPayout { .. } => return false,
            // 3. Parts de minage : uniquement les tours vérifiés et encore utiles
            TransactionType::MiningShare { hash, .. } => return rounds.contains_key(hash),
            // 4. HTLC : déjà réglé, expiré ou en double → dehors
            TransactionType::HTLCClaim { .. } | TransactionType::HTLCRefund { .. } => {
                if chain.check_htlc_tx(tx, tip + 1, &mut std::collections::HashSet::new()).is_err() { return false; }
                if let Some(k) = htlc_key(tx) { if !htlc_reserved.insert(k) { return false; } }
            }
            // 4 bis. Ancrage L2 : maillon dépassé, séquenceur plus élu, ou doublon pour ce L2 → dehors
            TransactionType::L2Anchor { .. } => {
                if chain.check_anchor_tx(tx, &mut anchored).is_err() { return false; }
            }
            // 4 bis-bis. Dépôt L2 (4a-1) : vers un L2 désormais gelé → dehors
            TransactionType::L2BridgeLock { .. } => {
                if chain.check_deposit_tx(tx, tip + 1).is_err() { return false; }
            }
            // 4 bis-ter. Sortie de secours (4a-2) : plus recevable (déjà sortie, réserve…) → dehors
            TransactionType::L2Exit { .. } => {
                if chain.check_exit_tx(tx, tip + 1).is_err() { return false; }
            }
            // 4 bis-quater. Inclusion forcée (4b-3b) : L2 gelé, entrée dépensée depuis, ancrage visé annulé → dehors.
            //               Ensemble VIERGE : un ancrage en attente ne doit pas l'expulser (le mineur tranche au bloc)
            TransactionType::L2ForceTx { .. } => {
                if chain.check_force_tx(tx, tip + 1, &mut std::collections::HashSet::new()).is_err() { return false; }
            }
            // 4 ter. Contestation L2 : engagement absent, ancrage annulé, fenêtre close ou doublon → dehors
            TransactionType::L2Challenge { .. } => {
                if chain.check_challenge_tx(tx, tip + 1, &mut challenged).is_err() { return false; }
            }
            _ => {}
        }
        // 4 quater. IDENTIFIANT INÉDIT (L1-0b) : identifiant pris par un bloc, ou déjà réservé par une TX plus ancienne → dehors
        if chain.check_new_outputs(tx, &mut output_ids).is_err() { return false; }
        // 5. UTXO / clé WOTS+ : minée, en conflit avec le bloc, ou déjà réservée par une TX plus ancienne
        let keys = tx_spent_keys(tx);
        let mut uniq: std::collections::HashSet<String> = std::collections::HashSet::new();
        if !keys.iter().all(|k| uniq.insert(k.clone())) { return false; }
        if keys.iter().any(|k| chain.spent_key_images.contains(k) || reserved.contains(k)) { return false; }
        reserved.extend(keys);
        true
    });

    let removed = before - pool.len();
    if removed > 0 {
        println!("🧹 [MEMPOOL] {} transaction(s) purgée(s) (minées, conflits, périmées). Restantes : {}", removed, pool.len());
    }
}

// Ordre clos (annulé ou exécuté) : mémorisé 2 h, puis oublié automatiquement
pub fn close_order(id: &str) -> bool {
    let now = chrono::Utc::now().timestamp();
    let mut closed = CLOSED_ORDERS.lock().unwrap();
    closed.retain(|_, until| *until > now);
    closed.insert(id.to_string(), now + ORDER_LIFETIME_SECS + 300).is_none()
}

pub fn is_order_closed(id: &str) -> bool {
    let now = chrono::Utc::now().timestamp();
    CLOSED_ORDERS.lock().unwrap().get(id).map_or(false, |until| *until > now)
}

// Contrôle d'un ordre DEX (API et P2P)
pub fn check_order(o: &Order) -> Result<(), String> {
    let now = chrono::Utc::now().timestamp();
    if o.order_type != "buy" && o.order_type != "sell" { return Err("❌ Type d'ordre inconnu".into()); }
    if o.amount_flames == 0 || o.price_sats == 0 { return Err("❌ Montant ou prix nul".into()); }
    if o.expires_at <= now { return Err("❌ Ordre expiré".into()); }
    if o.expires_at > now + ORDER_LIFETIME_SECS + 300 { return Err("❌ Durée de vie supérieure à 2 h".into()); }
    if o.order_type == "buy" && o.htlc_hash.as_ref().map_or(true, |h| h.len() != 64) { return Err("❌ Achat sans HTLC hash valide".into()); }
    if is_order_closed(&o.id) { return Err("❌ Ordre annulé ou déjà exécuté".into()); }
    Ok(())
}

// Applique les swaps d'un bloc au Dark Pool (bloc reçu, bloc miné, synchro)
pub fn apply_block_to_dex(dp: &mut Vec<Order>, block: &Block) {
    for tx in &block.transactions {
        if let TransactionType::DexSettlement { swaps, .. } = &tx.tx_type {
            for swap in swaps {
                // Achat : un hash HTLC ne sert qu'à UN swap → l'ordre d'achat est clos
                if let Some(buy) = dp.iter_mut().find(|o| o.order_type == "buy" && o.htlc_hash.as_ref() == Some(&swap.htlc_hash)) {
                    buy.amount_flames = 0;
                }
                // Vente : on déduit le volume exécuté
                if let Some(sell) = dp.iter_mut().find(|o| o.order_type == "sell" && o.watt_address == swap.seller_watt_address && o.amount_flames >= swap.watt_amount_flames) {
                    sell.amount_flames -= swap.watt_amount_flames;
                }
            }
        }
    }
    let now = chrono::Utc::now().timestamp();
    dp.retain(|o| {
        if o.amount_flames == 0 { close_order(&o.id); return false; } // exécuté → ne ressuscitera pas
        o.expires_at > now
    });
}

// 3c-4c : corps d'une branche plus lourde, téléchargés auprès d'UN pair
struct BodySync {
    plan: BranchPlan,
    next: usize,    // index dans plan.path du prochain corps attendu
    switched: bool, // bascule faite : la suite s'applique bloc par bloc
}

// 3c-4c : issue d'un lot de corps
enum BodiesOutcome {
    More(String),    // lot suivant à demander après ce hash
    Done,            // tête de la branche atteinte
    Lied(String),    // un corps ne correspond pas à son en-tête vérifié : le pair ment
    Abandon(String), // bloc refusé par le consensus, ou notre chaîne a bougé : on arrête, sans bannir
}

// 3c-4c : applique un lot de corps (verrou de la chaîne tenu). Jusqu'au point de bascule : contrôlés puis rangés sur disque ;
// au point de bascule : bascule atomique ; ensuite : validation stricte bloc par bloc. Puis mempool et DEX remis en ordre.
fn apply_bodies(chain: &mut Blockchain, bs: &mut BodySync, blocks: Vec<Block>, mempool: &Arc<Mutex<Vec<Transaction>>>, dex_pool: &SharedPool) -> BodiesOutcome {
    if blocks.is_empty() { chain.clear_branch_bodies(); return BodiesOutcome::Abandon("le pair n'a plus la branche".into()); }
    let tip = bs.plan.ancestor + bs.plan.path.len() as u64;
    let (mut applied, mut orphans, mut orphan_micro, mut stop) = (Vec::new(), Vec::new(), Vec::new(), None);
    for b in blocks {
        let Some(expected) = bs.plan.path.get(bs.next) else { break }; // au-delà de la tête annoncée : ignoré
        if &b.header.hash != expected { stop = Some(BodiesOutcome::Lied("bloc hors de la branche annoncée".into())); break; }
        let parent = if bs.next == 0 { chain.hash_at(bs.plan.ancestor) } else { Some(bs.plan.path[bs.next - 1].clone()) };
        let Some(parent) = parent else { stop = Some(BodiesOutcome::Abandon("ancêtre hors de notre chaîne".into())); break };
        if let Err(e) = chain.check_body(&b, &parent) { stop = Some(BodiesOutcome::Lied(e)); break; }
        let h = b.header.index;
        if !bs.switched {
            if let Err(e) = chain.stash_body(&b) { stop = Some(BodiesOutcome::Abandon(e)); break; }
            bs.next += 1;
            if h == bs.plan.switch {
                match chain.switch_to_branch(&bs.plan) {
                    Ok((o, mo)) => {
                        bs.switched = true;
                        orphans = o;
                        orphan_micro = mo; // 3c-4d-2 : microblocs de l'ancienne branche
                        applied.extend(((bs.plan.ancestor + 1)..=h).filter_map(|x| chain.get_block_by_height(x)));
                    }
                    Err(e) => { stop = Some(BodiesOutcome::Abandon(e)); break; }
                }
            }
        } else {
            if let Err(e) = chain.validate_and_add_external_block(b.clone(), tip) { stop = Some(BodiesOutcome::Abandon(e)); break; }
            bs.next += 1;
            applied.push(b);
        }
    }
    if !bs.switched && stop.is_some() { chain.clear_branch_bodies(); }

    // Mempool : les TX des blocs remplacés y reviennent si elles sont encore valides ; DEX : seuls les blocs neufs
    if !applied.is_empty() || !orphans.is_empty() {
        let mut mp = mempool.lock().unwrap();
        let mut reinjected = 0;
        for t in orphans.iter().flat_map(|b| b.transactions.iter()).chain(orphan_micro.iter().flat_map(|m| m.transactions.iter())) {
            if check_tx_admission(chain, &mp, t).is_ok() { mp.push(t.clone()); reinjected += 1; }
        }
        if reinjected > 0 { println!("♻️ [FORK] {} transaction(s) des blocs orphelins remises en mempool.", reinjected); }
        purge_mempool(chain, &mut mp);
        drop(mp);
        let mut dp = dex_pool.lock().unwrap();
        for b in &applied { apply_block_to_dex(&mut dp, b); }
    }

    match stop {
        Some(s) => s,
        None if bs.next >= bs.plan.path.len() => BodiesOutcome::Done,
        None => BodiesOutcome::More(bs.plan.path[bs.next - 1].clone()),
    }
}

// 4a-3d : état L2 en reconstruction auprès d'UN pair
struct L2StateSync {
    l2_name: String,
    l2_height: u64,
    block_hash: String,
    target: crate::l2tree::TreeRoot, // NOTRE utxo_root définitif : le seul juge
    rebuild: Option<crate::l2tree::Rebuild<crate::l2tree::SledStore>>, // ouvert au premier lot
}

// 4a-3d : issue d'un lot de cases
enum L2StateOutcome {
    More(u64),       // lot suivant à demander à partir de cette case
    Adopted(u64),    // état adopté (son total en Flames)
    Lied(String),    // cases incohérentes ou racine fausse : le pair ment
    Abandon(String), // le pair n'a pas cet état, ou notre chaîne a bougé : on arrête, sans bannir
}

// 4a-3d : un état L2 à récupérer ? On réserve LA reconstruction du nœud pour cette connexion, et on prépare la 1ʳᵉ demande
fn start_l2_state_sync(chain: &Blockchain, token: u32, peer_ip: &str) -> Option<(L2StateSync, P2PMessage)> {
    let (l2_name, l2_height, block_hash, target) = chain.l2_state_to_recover()?;
    let now = chrono::Utc::now().timestamp();
    {
        let mut slot = L2_STATE_SYNC.lock().unwrap();
        if matches!(*slot, Some((t, last)) if t != token && now < last + L2_STATE_SYNC_TIMEOUT_SECS) { return None; }
        *slot = Some((token, now));
    }
    println!("🗃️ [L2 ÉTAT] '{}' à récupérer : demande de l'état définitif #{} au pair {}.", l2_name, l2_height, peer_ip);
    let req = P2PMessage::GetL2State { l2_name: l2_name.clone(), l2_height, block_hash: block_hash.clone(), from: 0 };
    Some((L2StateSync { l2_name, l2_height, block_hash, target, rebuild: None }, req))
}

fn release_l2_state_sync(token: u32) {
    let mut slot = L2_STATE_SYNC.lock().unwrap();
    if matches!(*slot, Some((t, _)) if t == token) { *slot = None; }
}

// 4a-3d : applique un lot de cases (verrou de la chaîne tenu : aucune écriture ne se croise avec une reprise)
fn apply_l2_state(chain: &Blockchain, s: &mut L2StateSync, token: u32, next_index: u64, leaves: Vec<(u64, crate::l2tree::Leaf)>) -> L2StateOutcome {
    {
        let mut slot = L2_STATE_SYNC.lock().unwrap();
        match slot.as_mut() {
            Some((t, last)) if *t == token => *last = chrono::Utc::now().timestamp(),
            _ => return L2StateOutcome::Abandon("reconstruction reprise par une autre connexion".into()),
        }
    }
    if next_index == 0 { return L2StateOutcome::Abandon(format!("le pair n'a pas l'état définitif #{}", s.l2_height)); }
    // La racine engage next_index : un autre nombre de cases ne peut pas être notre état
    if next_index != s.target.next_index { return L2StateOutcome::Lied("prochain index ≠ celui de notre utxo_root".into()); }
    if s.rebuild.is_none() {
        match chain.begin_l2_state_rebuild(&s.l2_name, next_index) {
            Ok(r) => s.rebuild = Some(r),
            Err(e) => return L2StateOutcome::Abandon(e),
        }
    }
    let Some(mut r) = s.rebuild.take() else { return L2StateOutcome::Abandon("reconstruction absente".into()) };
    if leaves.is_empty() {
        return match chain.finish_l2_state_rebuild(&s.l2_name, s.l2_height, &s.block_hash, r) {
            Ok(true) => L2StateOutcome::Adopted(s.target.sum),
            Ok(false) => L2StateOutcome::Abandon("notre chaîne a bougé pendant la récupération".into()),
            Err(e) => L2StateOutcome::Lied(e),
        };
    }
    match r.push(leaves) {
        Ok(()) => { let from = r.next(); s.rebuild = Some(r); L2StateOutcome::More(from) }
        Err(e) => L2StateOutcome::Lied(e),
    }
}

// 3c-4c : relaie un bloc à tous nos pairs, sauf `except`
fn relay_block(active_peers: &ActivePeers, except: &str, block: &Block, my_port: &str) {
    let env = P2PMessage::NewBlock { block: block.clone(), sender_port: my_port.to_string() };
    if let Ok(payload) = bincode::serialize(&env) {
        let mut framed = (payload.len() as u32).to_be_bytes().to_vec();
        framed.extend_from_slice(&payload);
        let ap = active_peers.lock().unwrap().clone();
        for (peer_id, sender) in ap.iter() {
            if peer_id != except { let _ = sender.try_send(framed.clone()); }
        }
    }
}

// 3c-4b-3b : dernier index L2 de notre base (0 : aucun microbloc)
fn last_l2_index(chain: &Blockchain) -> u64 {
    chain.db.open_tree("l2_blocks").ok()
        .and_then(|t| t.iter().rev().next())
        .and_then(|r| r.ok())
        .and_then(|(_, v)| bincode::deserialize::<crate::block::MicroBlock>(&v).ok())
        .map_or(0, |mb| mb.micro_index)
}

// Lecture avec préfixe de taille (TCP Framing)
async fn read_p2p_message<R: AsyncReadExt + std::marker::Unpin>(reader: &mut R, peer_ip: &str) -> Option<P2PMessage> {
    let mut len_buf = [0u8; 4];
    
    // 1. On lit exactement 4 octets pour connaître la taille
    if reader.read_exact(&mut len_buf).await.is_err() { return None; }
    let length = u32::from_be_bytes(len_buf) as usize;
    
    // 2. Limite stricte à 65 Mo (32 Mo de bloc L1 + 32 Mo de données L2 + 1 Mo de marge Bincode) = 68_157_440 octets
    const MAX_MESSAGE_SIZE: usize = 68_157_440;
    
    if length > MAX_MESSAGE_SIZE {
        println!("🚨 [SÉCURITÉ] Flux TCP ignoré : Message binaire trop volumineux ({} octets).", length);
        ban_peer(peer_ip, "Spam Mémoire (Payload géant)");
        return None; // Coupe la connexion instantanément
    }
    
    // 3. On lit exactement le reste du message
    let mut payload = vec![0u8; length];
    if reader.read_exact(&mut payload).await.is_err() { return None; }
    
    bincode::deserialize(&payload).ok()
}

// Écriture Binaire avec préfixe
async fn send_message_to_channel(sender: &mpsc::Sender<Vec<u8>>, message: P2PMessage) {
    if let Ok(payload) = bincode::serialize(&message) {
        let length = (payload.len() as u32).to_be_bytes();
        let mut framed = Vec::with_capacity(4 + payload.len());
        framed.extend_from_slice(&length);
        framed.extend_from_slice(&payload);
        let _ = sender.send(framed).await;
    }
}

pub async fn start_p2p_server(host_ip: &str, port: &str, blockchain: Arc<Mutex<Blockchain>>, mempool: Arc<Mutex<Vec<Transaction>>>, dex_pool: SharedPool, known_peers: crate::SharedPeers, active_peers: ActivePeers) {
    let address = format!("{}:{}", host_ip, port);
    let listener = TcpListener::bind(&address).await.unwrap();
    println!("📡 Serveur P2P (Tunnels Persistants) à l'écoute sur TCP/{}...", port);
    
    let my_port = port.to_string(); 

    loop {
        let (socket, peer_addr) = listener.accept().await.unwrap();
        let peer_ip = peer_addr.ip().to_string();
        
        // --- BOUCLIER ANTI-DOS : LIMITES ET BAN LIST ---
        let current_time = chrono::Utc::now().timestamp();
        
        let is_banned = {
            let mut bans = BANNED_PEERS.lock().unwrap();
            bans.retain(|_, &mut unban_time| current_time < unban_time); // Purge des vieux bans
            bans.contains_key(&peer_ip)
        };

        if is_banned {
            println!("🚫 Rejet de la connexion : IP {} est actuellement bannie.", peer_ip);
            continue; // On ferme la socket sans répondre
        }

        let current_peers = active_peers.lock().unwrap().len();
        if current_peers >= MAX_PEERS {
            println!("⚠️ Nœud saturé ({} peers max). Rejet de {}.", MAX_PEERS, peer_ip);
            continue;
        }
        // -----------------------------------------------

        let now = chrono::Local::now().format("%d-%m-%Y %H:%M:%S");
        println!("🤝 [{}] Nouvelle connexion P2P entrante depuis {} !", now, peer_ip);
        
        start_peer_connection(
            socket, peer_ip, my_port.clone(), 
            Arc::clone(&blockchain), Arc::clone(&mempool), Arc::clone(&dex_pool), 
            Arc::clone(&known_peers), Arc::clone(&active_peers)
        );
    }
}

pub fn start_peer_connection(
    socket: TcpStream, peer_ip: String, my_port: String,
    blockchain: Arc<Mutex<Blockchain>>, mempool: Arc<Mutex<Vec<Transaction>>>, dex_pool: SharedPool,
    known_peers: crate::SharedPeers, active_peers: ActivePeers
) {
    let (mut read_half, mut write_half) = socket.into_split();
    // Le channel transite du Vec<u8> !
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(10_000);

    let random_id: u32 = rand::random();
    let temp_peer_id = format!("{}:incoming_{}", peer_ip, random_id);
    active_peers.lock().unwrap().insert(temp_peer_id.clone(), tx.clone());

    tokio::spawn(async move {
        while let Some(msg_bytes) = rx.recv().await {
            if write_half.write_all(&msg_bytes).await.is_err() { break; }
        }
    });

    tokio::spawn(async move {
        let mut actual_peer_id = temp_peer_id.clone();

        // Le "Hello" immédiat ! Dès qu'on se connecte, on annonce notre hauteur.
        let (my_height, my_genesis) = {
            let chain = blockchain.lock().unwrap();
            (chain.current_height + 1, chain.get_block_by_height(0).unwrap().header.hash.clone())
        };
        send_message_to_channel(&tx, P2PMessage::Handshake { 
            genesis_hash: my_genesis, 
            current_height: my_height, 
            sender_port: my_port.clone() 
        }).await;

        // 3c-4b-3b : branche d'en-têtes en cours de téléchargement auprès de CE pair (une seule à la fois)
        let mut header_sync: Option<HeaderSync> = None;
        // 3c-4c : corps de la branche plus lourde en cours de téléchargement auprès de CE pair
        let mut body_sync: Option<BodySync> = None;
        // 4a-3d : état L2 en reconstruction auprès de CE pair
        let mut l2_state_sync: Option<L2StateSync> = None;

        // La boucle d'écoute existante...
        // On lit directement sur read_half
        while let Some(message) = read_p2p_message(&mut read_half, &peer_ip).await {
            match message {
                P2PMessage::Handshake { genesis_hash, current_height, sender_port } => {
                    actual_peer_id = format!("{}:{}_{}", peer_ip, sender_port, random_id);
                    known_peers.lock().unwrap().insert(actual_peer_id.clone());
                    
                    {
                        let mut ap = active_peers.lock().unwrap();
                        if let Some(sender) = ap.remove(&temp_peer_id) {
                            ap.insert(actual_peer_id.clone(), sender);
                        }
                    } 

                    let (is_behind, i_am_ahead, my_height, genesis_valid, locators) = {
                        let chain = blockchain.lock().unwrap(); 
                        let my_h = chain.current_height + 1;
                        let genesis_ok = genesis_hash == chain.get_block_by_height(0).unwrap().header.hash;
                        // 3c-4b-3b : localisateurs lus dans l'index (une seule définition)
                        (current_height > my_h, my_h > current_height, my_h, genesis_ok, chain.locators())
                    }; 

                    if !genesis_valid { break; }

                    // 3c-4b-3b : en retard OU même hauteur → les EN-TÊTES d'abord (aucun corps de bloc avant leur vérification).
                    // Lot vide (même chaîne) : la suite demande le L2 puis la mempool.
                    if is_behind || current_height == my_height {
                        send_message_to_channel(&tx, P2PMessage::GetHeaders { locators }).await;
                    } else if i_am_ahead {
                        send_message_to_channel(&tx, P2PMessage::Handshake { genesis_hash, current_height: my_height, sender_port: my_port.clone() }).await;
                    } else {
						// Nous sommes à la même hauteur, on demande directement la mempool !
						send_message_to_channel(&tx, P2PMessage::GetMempool).await;
					}
                },

                // 3c-4b-3b : répondeur. Nos en-têtes après le premier localisateur connu, lus dans l'index (aucun corps relu)
                P2PMessage::GetHeaders { locators } => {
                    let headers = blockchain.lock().unwrap().headers_after(&locators, MAX_HEADERS_PER_MSG);
                    send_message_to_channel(&tx, P2PMessage::Headers { headers }).await;
                },

                // 3c-4c : répondeur. Nos blocs après `from` (chaîne active), lot borné en octets, lu hors de la boucle réseau
                P2PMessage::GetBlocks { from } => {
                    let bc = Arc::clone(&blockchain);
                    let blocks = tokio::task::spawn_blocking(move || {
                        let chain = bc.lock().unwrap();
                        let blocks = chain.blocks_after(&from, MAX_BLOCKS_BATCH_BYTES);
                        blocks
                    }).await.unwrap_or_default();
                    send_message_to_channel(&tx, P2PMessage::Blocks { blocks }).await;
                },

                // 3c-4c : un lot de corps de la branche en cours (non demandé : ignoré)
                P2PMessage::Blocks { blocks } => {
                    let Some(mut bs) = body_sync.take() else { continue; };
                    if let Some(last) = blocks.last() { println!("📥 [SYNC] Bloc téléchargé ! (Index {})", last.header.index); }
                    let (bc, mp, dp) = (Arc::clone(&blockchain), Arc::clone(&mempool), Arc::clone(&dex_pool));
                    let (bs, outcome) = tokio::task::spawn_blocking(move || {
                        let mut chain = bc.lock().unwrap();
                        let o = apply_bodies(&mut chain, &mut bs, blocks, &mp, &dp);
                        (bs, o)
                    }).await.unwrap();
                    match outcome {
                        BodiesOutcome::More(from) => {
                            body_sync = Some(bs);
                            send_message_to_channel(&tx, P2PMessage::GetBlocks { from }).await;
                        }
                        BodiesOutcome::Lied(e) => {
                            println!("❌ [SÉCURITÉ] Corps de bloc falsifié : {}", e);
                            ban_peer(&peer_ip, "Corps de blocs falsifiés");
                            break;
                        }
                        BodiesOutcome::Abandon(e) => println!("❌ [SYNC] Échec de la fusion ! ({})", e),
                        BodiesOutcome::Done => {
                            let (tip, size, l2) = { let chain = blockchain.lock().unwrap(); (chain.get_last_block(), chain.current_height + 1, last_l2_index(&chain)) };
                            println!("✅ [SYNC] Rattrapage réussi ! La blockchain locale est à jour (Taille: {}).", size);

                            let now = chrono::Local::now().format("%d-%m-%Y %H:%M:%S");
                            let tx_count = tip.transactions.len();
                            let tx_detail = if tx_count == 1 {
                                "1 Coinbase".to_string()
                            } else {
                                format!("1 Coinbase + {} Publique/Swap/Loto", tx_count - 1)
                            };
                            println!("\n====================================================================");
                            println!("🔄 [SYNC] BLOC {} RATTRAPÉ ET REDIFFUSÉ !", tip.header.index);
                            println!("🕒 Synchronisé le : {}", now);
                            println!("🔗 Hash           : {}", tip.header.hash);
                            println!("📝 Contenu        : {} transactions incluses ({})", tx_count, tx_detail);
                            println!("====================================================================");

                            // On relaie la bonne nouvelle au reste du réseau !
                            relay_block(&active_peers, &actual_peer_id, &tip, &my_port);
                            // Puis le L2 (microblocs) et la mempool, par l'ancienne voie jusqu'au 3c-4d
                            send_message_to_channel(&tx, P2PMessage::SyncRequest { locator_hashes: vec![tip.header.hash.clone()], last_l2_index: l2, sender_port: my_port.clone() }).await;
                        }
                    }
                },

                // 3c-4b-3b : un lot d'en-têtes, vérifié en entier AVANT tout corps de bloc. Un seul en-tête faux = bannissement.
                P2PMessage::Headers { headers } => {
                    if headers.len() > MAX_HEADERS_PER_MSG {
                        ban_peer(&peer_ip, "Lot d'en-têtes géant");
                        break;
                    }
                    let full = headers.len() == MAX_HEADERS_PER_MSG;

                    // 1. Ouverture ou suite de la branche (lectures seules sous le verrou)
                    let (sync, fresh, genesis_hash) = {
                        let chain = blockchain.lock().unwrap();
                        // Préfixe déjà sur NOTRE chaîne active : rien à vérifier (localisateurs espacés, ou rejeu)
                        let known = headers.iter().take_while(|h| chain.hash_at(h.index).as_deref() == Some(h.hash.as_str())).count();
                        let fresh = headers[known..].to_vec();
                        let sync = match (header_sync.take(), fresh.first()) {
                            (_, None) => None,
                            (Some(s), Some(f)) if s.tip.header.hash == f.previous_hash => Some(s),
                            (_, Some(f)) => chain.start_header_sync(&f.previous_hash),
                        };
                        (sync, fresh, chain.hash_at(0).unwrap_or_default())
                    };

                    // 2. Rien de neuf : lot plein → on continue après lui ; sinon même chaîne → L2 puis mempool
                    if fresh.is_empty() {
                        if let (true, Some(last)) = (full, headers.last()) {
                            send_message_to_channel(&tx, P2PMessage::GetHeaders { locators: vec![last.hash.clone()] }).await;
                        } else {
                            let (locator_hashes, l2) = { let chain = blockchain.lock().unwrap(); (chain.locators(), last_l2_index(&chain)) };
                            send_message_to_channel(&tx, P2PMessage::SyncRequest { locator_hashes, last_l2_index: l2, sender_port: my_port.clone() }).await;
                        }
                        continue;
                    }
                    // Parent hors de notre chaîne active : on ignore, sans bannir (notre chaîne a pu bouger entre-temps)
                    let Some(mut sync) = sync else { continue; };

                    // 3. Vérification hors verrou : une VM RandomX (mode light) pour la seule graine courante
                    let (sync_back, result, local_failure) = tokio::task::spawn_blocking(move || {
                        let vm: std::cell::RefCell<Option<(String, randomx_rs::RandomXVM)>> = std::cell::RefCell::new(None);
                        let failed = std::cell::Cell::new(false);
                        let pow = |seed: &str, h: &BlockHeader| -> Vec<u8> {
                            let mut slot = vm.borrow_mut();
                            if slot.as_ref().map(|(s, _)| s.as_str()) != Some(seed) {
                                let flags = randomx_rs::RandomXFlag::get_recommended_flags();
                                *slot = randomx_rs::RandomXCache::new(flags, seed.as_bytes()).ok()
                                    .and_then(|c| randomx_rs::RandomXVM::new(flags, Some(c), None).ok())
                                    .map(|v| (seed.to_string(), v));
                            }
                            match slot.as_ref().map(|(_, v)| v.calculate_hash(h.pow_data().as_bytes())) {
                                Some(Ok(hash)) => hash,
                                _ => { failed.set(true); Vec::new() }
                            }
                        };
                        let r = sync.extend(&fresh, &genesis_hash, chrono::Utc::now().timestamp(), &pow);
                        (sync, r, failed.get())
                    }).await.unwrap();
                    sync = sync_back;

                    if let Err(e) = result {
                        // Panne RandomX locale : le pair n'y est pour rien
                        if local_failure {
                            println!("⚠️ [SYNC] RandomX indisponible : synchro des en-têtes interrompue.");
                            break;
                        }
                        println!("❌ [SÉCURITÉ] En-tête invalide : {}", e);
                        ban_peer(&peer_ip, "En-têtes invalides");
                        break;
                    }

                    // 4. Plus lourde que notre chaîne : les en-têtes passent dans l'index. Sinon ils restent en mémoire.
                    let heavier = {
                        let chain = blockchain.lock().unwrap();
                        let heavier = chain.branch_is_heavier(&sync);
                        if heavier { chain.store_branch(&mut sync); }
                        heavier
                    };
                    if !heavier && sync.pending.len() > MAX_PENDING_HEADERS {
                        println!("⚠️ [SYNC] Branche d'en-têtes trop longue sans dépasser notre travail : abandonnée.");
                        break;
                    }

                    // 5. Lot plein : la suite. Branche complète et plus lourde : ses CORPS, par lots, depuis l'ancêtre (3c-4c).
                    //    Pas plus lourde : depuis la tête du pair (seuls les microblocs reviennent).
                    if full {
                        let tip_hash = sync.tip.header.hash.clone();
                        header_sync = Some(sync);
                        send_message_to_channel(&tx, P2PMessage::GetHeaders { locators: vec![tip_hash] }).await;
                    } else if heavier {
                        let start = {
                            let chain = blockchain.lock().unwrap();
                            let start = chain.branch_plan(&sync.tip.header.hash).and_then(|p| chain.hash_at(p.ancestor).map(|from| (p, from)));
                            start
                        };
                        // None : notre chaîne a bougé entre-temps, plus rien à télécharger
                        if let Some((plan, from)) = start {
                            body_sync = Some(BodySync { plan, next: 0, switched: false });
                            send_message_to_channel(&tx, P2PMessage::GetBlocks { from }).await;
                        }
                    } else {
                        let l2 = last_l2_index(&blockchain.lock().unwrap());
                        send_message_to_channel(&tx, P2PMessage::SyncRequest { locator_hashes: vec![sync.tip.header.hash.clone()], last_l2_index: l2, sender_port: my_port.clone() }).await;
                    }
                },

                // 3c-4c : le L1 passe par GetHeaders/GetBlocks. Ici, seuls les microblocs L2 : localisateurs ignorés
                // 3c-4d-3 : lus à partir de last_l2_index seulement, par lots bornés en octets (le demandeur redemande la suite)
                P2PMessage::SyncRequest { locator_hashes: _, last_l2_index, sender_port: _ } => {
                    let micro_blocks = blockchain.lock().unwrap().micro_blocks_after(last_l2_index, MAX_BLOCKS_BATCH_BYTES);
					// On répond TOUJOURS pour ne pas bloquer la machine à états de l'autre nœud
					send_message_to_channel(&tx, P2PMessage::SyncResponse { blocks: Vec::new(), micro_blocks }).await;
                },
                
                // 3c-4c : le L1 arrive par GetHeaders/GetBlocks (rattrapage affiché à la fin des corps). Ici : le L2.
                P2PMessage::SyncResponse { blocks: _, micro_blocks } => {
                    if micro_blocks.is_empty() {
                        println!("✅ [SYNC] Nœud parfaitement à jour (L1 et L2). Récupération de la Mempool...");
                        send_message_to_channel(&tx, P2PMessage::GetMempool).await;
                        // 4a-3d : un état L2 à récupérer ? On le demande à CE pair (une seule reconstruction à la fois sur le nœud)
                        if l2_state_sync.is_none() {
                            let start = start_l2_state_sync(&blockchain.lock().unwrap(), random_id, &peer_ip);
                            if let Some((s, req)) = start { l2_state_sync = Some(s); send_message_to_channel(&tx, req).await; }
                        }
                        continue;
                    }
                    
                    // ===================================
                    // 2. SYNCHRONISATION DU L2
                    // ===================================
                    // 3c-4d-3 : la séquence est stricte : au premier refus, les suivants échoueraient aussi (on s'arrête, sans bannir)
                    let (before_l2, after_l2) = {
                        let mut chain = blockchain.lock().unwrap();
                        let before_l2 = last_l2_index(&chain);
                        let mut added_l2 = 0;
                        
                        for mb in micro_blocks {
                            let idx = mb.micro_index;
                            // Le tribunal L2 s'occupe de valider l'ancre parent L1 et la signature
                            match chain.validate_and_add_microblock(mb) {
                                Ok(_) => added_l2 += 1,
                                Err(e) => { println!("❌ [SYNC] MicroBloc L2 #{} refusé, arrêt du lot : {}", idx, e); break; }
                            }
                        }
                        if added_l2 > 0 {
                            println!("✅ [SYNC] {} MicroBlocs L2 synchronisés avec succès via P2P !", added_l2);
                        }
                        (before_l2, last_l2_index(&chain))
                    };

                    // 3c-4d-3 : on a avancé → on redemande la suite (lots bornés) ; sinon on passe à la mempool
                    if after_l2 > before_l2 {
                        send_message_to_channel(&tx, P2PMessage::SyncRequest { locator_hashes: Vec::new(), last_l2_index: after_l2, sender_port: my_port.clone() }).await;
                        continue;
                    }

                    // ===================================
                    // 3. CONTINUITÉ
                    // ===================================
                    // La blockchain est totalement synchronisée (L1 et L2 à jour), on aspire la mempool !
                    send_message_to_channel(&tx, P2PMessage::GetMempool).await;
                    // 4a-3d : un état L2 à récupérer ? On le demande à CE pair (une seule reconstruction à la fois sur le nœud)
                    if l2_state_sync.is_none() {
                        let start = start_l2_state_sync(&blockchain.lock().unwrap(), random_id, &peer_ip);
                        if let Some((s, req)) = start { l2_state_sync = Some(s); send_message_to_channel(&tx, req).await; }
                    }
                },

                // 4a-3d : répondeur. Les cases de NOTRE état L2 (s'il est sûr et exactement celui demandé), lot borné en octets
                P2PMessage::GetL2State { l2_name, l2_height, block_hash, from } => {
                    let (bc, name) = (Arc::clone(&blockchain), l2_name.clone());
                    let (next_index, leaves) = tokio::task::spawn_blocking(move || {
                        let chain = bc.lock().unwrap();
                        let batch = chain.l2_state_batch(&name, l2_height, &block_hash, from, MAX_BLOCKS_BATCH_BYTES);
                        batch
                    }).await.unwrap_or_default();
                    send_message_to_channel(&tx, P2PMessage::L2State { l2_name, l2_height, next_index, leaves }).await;
                },

                // 4a-3d : un lot de cases de l'état L2 demandé (non demandé : ignoré). Adopté SEULEMENT si la racine = NOTRE utxo_root
                P2PMessage::L2State { l2_name, l2_height, next_index, leaves } => {
                    let Some(mut s) = l2_state_sync.take() else { continue; };
                    if l2_name != s.l2_name || l2_height != s.l2_height { l2_state_sync = Some(s); continue; }
                    let count = leaves.len();
                    let bc = Arc::clone(&blockchain);
                    let (s, outcome) = tokio::task::spawn_blocking(move || {
                        let chain = bc.lock().unwrap();
                        let o = apply_l2_state(&chain, &mut s, random_id, next_index, leaves);
                        (s, o)
                    }).await.unwrap();
                    match outcome {
                        L2StateOutcome::More(from) => {
                            println!("📥 [L2 ÉTAT] '{}' : {} case(s) reçue(s) (suite à partir de la case {} / {}).", s.l2_name, count, from, s.target.next_index);
                            let req = P2PMessage::GetL2State { l2_name: s.l2_name.clone(), l2_height: s.l2_height, block_hash: s.block_hash.clone(), from };
                            l2_state_sync = Some(s);
                            send_message_to_channel(&tx, req).await;
                        }
                        L2StateOutcome::Adopted(total) => {
                            release_l2_state_sync(random_id);
                            println!("✅ [L2 ÉTAT] '{}' #{} récupéré auprès d'un pair, vérifié contre NOTRE utxo_root ({} Flames).", s.l2_name, s.l2_height, total);
                        }
                        L2StateOutcome::Lied(e) => {
                            release_l2_state_sync(random_id);
                            println!("❌ [SÉCURITÉ] État L2 '{}' falsifié : {}", s.l2_name, e);
                            ban_peer(&peer_ip, "État L2 falsifié");
                            break;
                        }
                        L2StateOutcome::Abandon(e) => {
                            release_l2_state_sync(random_id);
                            println!("⚠️ [L2 ÉTAT] Récupération de '{}' abandonnée : {}", s.l2_name, e);
                        }
                    }
                },

                P2PMessage::NewBlock { block, sender_port } => {
					// DÉCLENCHEMENT DU KILL SWITCH
					crate::network::HIGHEST_KNOWN_BLOCK.fetch_max(block.header.index, Ordering::Relaxed);
                    // Clones pour envoyer dans le thread d'arrière-plan
                    let bc_clone = Arc::clone(&blockchain);
                    let block_clone = block.clone();
                    let my_port_clone = my_port.clone();
                    let tx_clone = tx.clone();
                    let mempool_clone = Arc::clone(&mempool);
                    let dex_pool_clone = Arc::clone(&dex_pool);
                    let active_peers_clone = Arc::clone(&active_peers);
                    let actual_peer_id_clone = actual_peer_id.clone();
					let peer_ip_task = peer_ip.clone();

                    // On libère IMMÉDIATEMENT le port TCP (le réseau respire)
                    tokio::spawn(async move {
                        // BOUCLIER ANTI-DOS : VÉRIFICATION PoW *AVANT* LE RESTE ET *HORS MUTEX*
                        let (seed, target, next_index) = {
                            let chain = bc_clone.lock().unwrap();
                            (chain.get_epoch_seed(block_clone.header.index), chain.target.clone(), chain.current_height + 1)
                        };

                        // (hash vraiment calculé ?, cible atteinte ?)
                        let (hash_ok, meets_target) = tokio::task::spawn_blocking({
                            let b_clone = block_clone.clone();
                            let s = seed.clone();
                            move || {
                                let flags = randomx_rs::RandomXFlag::get_recommended_flags();
                                if let Ok(cache) = randomx_rs::RandomXCache::new(flags, s.as_bytes()) {
                                    if let Ok(vm) = randomx_rs::RandomXVM::new(flags, Some(cache), None) {
                                        // 3c-4a : la PoW se vérifie sur l'en-tête SEUL
                                        let header_data = b_clone.header.pow_data();

                                        if let Ok(hash_bytes) = vm.calculate_hash(header_data.as_bytes()) {
                                            let hash_ok = hex::encode(&hash_bytes) == b_clone.header.hash;
                                            let meets_target = num_bigint::BigUint::from_bytes_be(&hash_bytes) <= target;
                                            return (hash_ok, meets_target);
                                        }
                                    }
                                }
                                (false, false)
                            }
                        }).await.unwrap();

                        // Hash FALSIFIÉ = fraude : bannissement
                        if !hash_ok {
                            println!("❌ [SÉCURITÉ] Bloc rejeté : Preuve de Travail (PoW) falsifiée ! Spam détecté.");
                            crate::network::ban_peer(&peer_ip_task, "Faux PoW (Spam CPU)");
                            return; 
                        }
                        // Vrai hash sous NOTRE cible : désaccord de difficulté possible, on ignore sans bannir.
                        // (Un bloc en retard ou de fourche n'est pas jugé sur la cible actuelle : la synchro s'en charge.)
                        if block_clone.header.index == next_index && !meets_target {
                            println!("⚠️ [P2P] Bloc {} sous la difficulté attendue : ignoré (pas de bannissement).", block_clone.header.index);
                            return;
                        }

                        // BOUCLIER ZKP : VÉRIFICATION DES TX SEULEMENT SI LE POW EST BON !
                        let mut all_math_valid = true;
                        for tx in &block_clone.transactions {
                            if tx.tx_type != TransactionType::Coinbase && tx.tx_type != TransactionType::MicroCoinbase {
                                if !tx.is_valid() {
                                    all_math_valid = false;
                                    break;
                                }
                            }
                        }
                        
                        if !all_math_valid {
                            println!("❌ [SÉCURITÉ] Bloc frauduleux ! Cryptographie invalide (Rejeté).");
                            crate::network::ban_peer(&peer_ip_task, "Cryptographie falsifiée");
                            return; 
                        }

                        // INSERTION SÉCURISÉE (Le bloc est 100% sûr, on peut verrouiller)
                        let bc_clone_blocking = Arc::clone(&bc_clone); 
                        let validation_result = tokio::task::spawn_blocking(move || {
							let mut chain = bc_clone_blocking.lock().unwrap();
							let current_height = chain.current_height + 1;
							
							// Anti-doublon ultra-rapide avant la grosse validation
							if block_clone.header.index < current_height {
								let our_hash = &chain.get_block_by_height(block_clone.header.index).unwrap().header.hash;
								if our_hash == &block_clone.header.hash {
									return Ok(false); // FAUX : Bloc déjà connu, on arrête les frais.
								}
							}

							let tip = block_clone.header.index; // bloc isolé : sa propre hauteur, ses étapes sont exigées
							if let Err(_) = chain.validate_and_add_external_block(block_clone, tip) {
                                // 3c-4b-3b : rejet → synchro des en-têtes, localisateurs lus dans l'index
                                Err((chain.get_block_by_height(0).unwrap().header.hash.clone(), chain.current_height + 1, chain.locators()))
                            } else {
								Ok(true) // VRAI : C'est un vrai nouveau bloc validé !
							}
                        }).await.unwrap();

                        // 4. Gestion du résultat réseau
                        match validation_result {
                            Err((_, my_height, locators)) => {
                                // SI LE BLOC EST INVALIDE, ON RELÂCHE LE KILL SWITCH POUR LE MINEUR !
                                crate::network::HIGHEST_KNOWN_BLOCK.store(my_height.saturating_sub(1), Ordering::Relaxed);

                                // 3c-4b-3b : les en-têtes d'abord (la réponse arrive dans la boucle de CETTE connexion)
                                send_message_to_channel(&tx_clone, P2PMessage::GetHeaders { locators }).await;
                            },
                            Ok(is_new) => {
								// BOUCLIER ANTI-TEMPÊTE
								if !is_new {
									return; // On coupe la propagation instantanément !
								}
								
								let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
                                let tx_count = block.transactions.len();
                                let tx_detail = if tx_count == 1 { "1 Coinbase".to_string() } else { format!("1 Coinbase + {} Publique/Swap", tx_count - 1) };

                                println!("\n====================================================================");
                                println!("🌍 [RÉSEAU] NOUVEAU BLOC {} REÇU VIA P2P ! (Source: {})", block.header.index, sender_port);
                                println!("🕒 Reçu le : {}", now);
                                println!("🔗 Hash    : {}", block.header.hash);
                                println!("📝 Contenu : {} transactions incluses ({})", tx_count, tx_detail);
                                println!("====================================================================");
								println!("✅ Bloc {} validé et ajouté à la chaîne locale.", block.header.index);
                                
                                // PURGE UNIQUE : minées, conflits, HTLC réglés/expirés, parts périmées
                                {
                                    let chain = bc_clone.lock().unwrap();
                                    let mut mp = mempool_clone.lock().unwrap();
                                    crate::network::purge_mempool(&chain, &mut mp);
                                }
                                
                                {
									let mut dp = dex_pool_clone.lock().unwrap();
									crate::network::apply_block_to_dex(&mut dp, &block);
									println!("🧹 [DEX] Bloc reçu : Dark Pool synchronisé (ordres restants: {}).", dp.len());
								}
                                
                                let env = P2PMessage::NewBlock { block: block.clone(), sender_port: my_port_clone };
								if let Ok(payload) = bincode::serialize(&env) {
									let length = (payload.len() as u32).to_be_bytes();
									let mut framed = Vec::with_capacity(4 + payload.len());
									framed.extend_from_slice(&length);
									framed.extend_from_slice(&payload);

									let ap = active_peers_clone.lock().unwrap().clone();
									for (peer_id, sender) in ap.iter() {
										// Utilisation des bonnes variables du scope
										if peer_id != &actual_peer_id_clone {
											let _ = sender.try_send(framed.clone());
										}
									}
								}
                            }
                        }
                    });
                },

                P2PMessage::WhisperTransaction { tx: in_tx } => {
					// SÉCURITÉ P2P : On drop les Coinbase volantes !
					if in_tx.tx_type == TransactionType::Coinbase || in_tx.tx_type == TransactionType::MicroCoinbase {
						println!("🚨 [SÉCURITÉ] Drop d'une transaction Coinbase ou MicroCoinbase illégale reçue via P2P.");
						continue; 
					}
                    let mut rng = rand::thread_rng();
                    if rng.gen_range(1..=10) <= 2 {
                        let chain = blockchain.lock().unwrap();
                        let mut pool = mempool.lock().unwrap();
                        if check_tx_admission(&chain, &pool, &in_tx).is_ok() {
                            pool.push(in_tx);
                        }
                    }
                },

                P2PMessage::BroadcastTransaction { tx: in_tx } => {
					// 1. REJET DES TRANSACTIONS SYSTÈMES EN P2P
					if matches!(in_tx.tx_type, TransactionType::Coinbase | TransactionType::MicroCoinbase | TransactionType::DexSettlement { .. } | TransactionType::LotteryPayout { .. }) {
						println!("🚨 [SÉCURITÉ] Tentative d'injection d'une transaction système via P2P. Bloquée.");
						continue; 
					}

					// 2. LE BOUCLIER QUALITATIF (P2Pool Mining Share)
					if let TransactionType::MiningShare { miner_address, nonce, hash, timestamp, .. } = in_tx.tx_type.clone() {
						
						let (target, current_height, previous_hash, seed) = {
							let chain = blockchain.lock().unwrap();
							let height = chain.current_height + 1;
							let prev_hash = if height > 0 { chain.get_last_block().header.hash.clone() } else { String::new() };
							(chain.target.clone(), height, prev_hash, chain.get_epoch_seed(height))
						};

						// KILL SWITCH 1 : Si la part appartient à un vieux bloc, on la jette sans calcul !
						let highest_known = crate::network::HIGHEST_KNOWN_BLOCK.load(Ordering::Relaxed);
						if current_height < highest_known {
							continue; 
						}

						// Filtre Mathématique ultra-rapide (Instant Kill)
						let hash_bigint = num_bigint::BigUint::parse_bytes(hash.as_bytes(), 16).unwrap_or_default();
						if hash_bigint > (&target * 20u32) {
							continue;
						}

						// Filtre Anti-Exhaustion CPU
						{
							let pool = mempool.lock().unwrap();
							if pool.iter().filter(|t| matches!(t.tx_type, TransactionType::MiningShare { .. })).count() > 500 {
								continue; 
							}
						}

						let tx_clone = in_tx.clone();
						let mp_clone_bg = Arc::clone(&mempool);
						let ap_clone_bg = Arc::clone(&active_peers);
						let actual_peer_id_clone = actual_peer_id.clone();

						tokio::task::spawn_blocking(move || {
							// KILL SWITCH 2 : Juste avant de lancer le hachage lourd, on revérifie si le bloc a changé !
							if crate::network::HIGHEST_KNOWN_BLOCK.load(Ordering::Relaxed) > current_height {
								return; // On avorte la tâche pour libérer le CPU
							}

							// 3c-4b-0 : même définition que l'en-tête candidat (cible courante comprise)
							let header_data = crate::block::BlockHeader::share_pow_data(&miner_address, current_height, timestamp, &previous_hash, nonce,
								&crate::block::target_hex(&target), &tx_clone.public_key);
							
							let flags = randomx_rs::RandomXFlag::get_recommended_flags();
							if let Ok(cache) = randomx_rs::RandomXCache::new(flags, seed.as_bytes()) {
								if let Ok(vm) = randomx_rs::RandomXVM::new(flags, Some(cache), None) {
									if let Ok(hash_bytes) = vm.calculate_hash(header_data.as_bytes()) {
										if hex::encode(&hash_bytes) == *hash {
											let mut pool = mp_clone_bg.lock().unwrap();
											let tx_hash = in_tx.hash_data();
											if !pool.iter().any(|t| t.hash_data() == tx_hash) {
												println!("⛏️ [P2POOL] Nouvelle part de minage relayée !");
												let tx_to_propagate = in_tx.clone();
												pool.push(in_tx);
												// On mémorise le tour vérifié : la purge ne garde que le bloc en cours et le suivant
												crate::network::SHARE_ROUNDS.lock().unwrap().insert(hash.clone(), current_height);

												let envelope = P2PMessage::BroadcastTransaction { tx: tx_to_propagate };
												if let Ok(payload) = bincode::serialize(&envelope) {
													let length = (payload.len() as u32).to_be_bytes();
													let mut framed = Vec::with_capacity(4 + payload.len());
													framed.extend_from_slice(&length);
													framed.extend_from_slice(&payload);
													
													let ap = ap_clone_bg.lock().unwrap().clone();
													for (peer_id, sender) in ap.iter() {
														if peer_id != &actual_peer_id_clone {
															let _ = sender.try_send(framed.clone());
														}
													}
												}
											}
										}
									}
								}
							}
						});
						
						continue;
					}

					// 3. TRAITEMENT CLASSIQUE POUR LES AUTRES TRANSACTIONS (HTLC, Envoi Classique...)
					let admitted = {
						let chain = blockchain.lock().unwrap();
						let mut pool = mempool.lock().unwrap();
						match check_tx_admission(&chain, &pool, &in_tx) {
							Ok(()) => { pool.push(in_tx.clone()); true }
							Err(e) => {
								if !e.starts_with("✅") { println!("⛔ [P2P] TX refusée : {}", e); }
								false
							}
						}
					};
					if admitted {
						println!("📥 [MEMPOOL] Nouvelle TX reçue via P2P !"); 
						let envelope = P2PMessage::BroadcastTransaction { tx: in_tx };
						if let Ok(payload) = bincode::serialize(&envelope) {
							let length = (payload.len() as u32).to_be_bytes();
							let mut framed = Vec::with_capacity(4 + payload.len());
							framed.extend_from_slice(&length);
							framed.extend_from_slice(&payload);

							let ap = active_peers.lock().unwrap().clone();
							for (peer_id, sender) in ap.iter() {
								if peer_id != &actual_peer_id {
									let _ = sender.try_send(framed.clone());
								}
							}
						}
					}
				},

                P2PMessage::GetMempool => {
                    // Les parts de minage ne sont pas envoyées : le receveur ne pourrait pas vérifier leur tour
                    let pool: Vec<Transaction> = mempool.lock().unwrap().iter()
                        .filter(|t| !matches!(t.tx_type, TransactionType::MiningShare { .. })).cloned().collect();
                    send_message_to_channel(&tx, P2PMessage::MempoolSync { txs: pool }).await;
                    // DEX : on transmet aussi les ordres actifs (sinon un nœud qui arrive ne les voit jamais)
                    let now = chrono::Utc::now().timestamp();
                    let orders: Vec<Order> = dex_pool.lock().unwrap().iter()
                        .filter(|o| o.expires_at > now).cloned().collect();
                    for order in orders {
                        send_message_to_channel(&tx, P2PMessage::BroadcastOrder { order }).await;
                    }
                },

                P2PMessage::MempoolSync { txs } => {
                    // Ordre strict (Chain -> Mempool) pour éviter le deadlock !
                    let chain = blockchain.lock().unwrap(); 
                    let mut local_mp = mempool.lock().unwrap(); 
                    let mut added = 0;
                    for t in txs {
                        // Même porte d'entrée que le reste (parts de minage refusées : tour invérifiable ici)
                        if check_tx_admission(&chain, &local_mp, &t).is_ok() {
                            local_mp.push(t);
                            added += 1;
                        }
                    }
                    if added > 0 { println!("📥 [PULL] {} transaction(s) aspirée(s) !", added); }
                },

				P2PMessage::CancelOrder { token } => {
                    use sha2::Digest;
                    let id = hex::encode(sha2::Sha256::digest(&hex::decode(&token).unwrap_or_default()));
                    // Déjà connue → on s'arrête (anti-boucle)
                    if !close_order(&id) { continue; }
                    dex_pool.lock().unwrap().retain(|o| o.id != id);
                    println!("🗑️ [P2P DEX] Ordre annulé par le réseau : {}...", &id[..16]);
                    let envelope = P2PMessage::CancelOrder { token };
                    if let Ok(payload) = bincode::serialize(&envelope) {
                        let length = (payload.len() as u32).to_be_bytes();
                        let mut framed = Vec::with_capacity(4 + payload.len());
                        framed.extend_from_slice(&length);
                        framed.extend_from_slice(&payload);
                        let ap = active_peers.lock().unwrap().clone();
                        for (peer_id, sender) in ap.iter() {
                            if peer_id != &actual_peer_id {
                                let _ = sender.try_send(framed.clone());
                            }
                        }
                    }
                },

                P2PMessage::BroadcastOrder { order } => {
                    // Ordre invalide, expiré, > 2 h, annulé ou déjà exécuté → ignoré
                    if check_order(&order).is_err() { continue; }
                    // ANTI DOUBLE-MATCH : un achat dont le hash a déjà un swap on-chain est périmé
                    if let Some(h) = &order.htlc_hash {
                        if blockchain.lock().unwrap().get_htlc_state(h).swap.is_some() { continue; }
                    }
                    let is_new = {
                        let mut pool = dex_pool.lock().unwrap();
                        if pool.len() >= MAX_DEX_ORDERS || pool.iter().any(|o| o.id == order.id) {
                            false
                        } else {
							println!("🌊 [P2P DEX] Ordre reçu du réseau : {} {} FLAME ( {} WATT)", order.order_type, order.amount_flames, order.amount_flames as f64 / 1_000_000_000.0);
							pool.push(order.clone());
                            true
                        }
                    };
                    // RELAIS : on propage aux autres pairs (le dédoublonnage par id empêche les boucles)
                    if is_new {
                        let envelope = P2PMessage::BroadcastOrder { order };
                        if let Ok(payload) = bincode::serialize(&envelope) {
                            let length = (payload.len() as u32).to_be_bytes();
                            let mut framed = Vec::with_capacity(4 + payload.len());
                            framed.extend_from_slice(&length);
                            framed.extend_from_slice(&payload);
                            let ap = active_peers.lock().unwrap().clone();
                            for (peer_id, sender) in ap.iter() {
                                if peer_id != &actual_peer_id {
                                    let _ = sender.try_send(framed.clone());
                                }
                            }
                        }
                    }
                },
				
				P2PMessage::BroadcastMicroBlock { micro_block } => {
                    let bc_clone = Arc::clone(&blockchain);
                    let mp_clone = Arc::clone(&mempool);
                    let ap_clone = Arc::clone(&active_peers);
                    let actual_peer_id_clone = actual_peer_id.clone();

                    tokio::spawn(async move {
                        // 1. BOUCLIER DE LATENCE : On attend l'arrivée du parent L1 si besoin (Max 60 sec)
                        let mut parent_l1_ready = false;
                        for _ in 0..120 {
                            {
                                let chain = bc_clone.lock().unwrap();
                                for i in (0..=chain.current_height).rev().take(10) {
                                    if let Some(b) = chain.get_block_by_height(i) {
                                        if b.header.hash == micro_block.l1_parent_hash {
                                            parent_l1_ready = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            if parent_l1_ready { break; }
                            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                        }

                        if !parent_l1_ready {
                            println!("⚠️ [L2] Microbloc orphelin rejeté (Parent L1 '{}' inconnu).", micro_block.l1_parent_hash);
                            return;
                        }

                        // 2. LE TRIBUNAL CONSENSUS L2 (Dans un thread dédié pour ne pas bloquer le P2P)
                        let mb_clone = micro_block.clone();
                        let validation_result = tokio::task::spawn_blocking(move || {
                            let mut chain = bc_clone.lock().unwrap();
                            chain.validate_and_add_microblock(mb_clone)
                        }).await.unwrap();

                        match validation_result {
							Ok(()) => {
								{
									let mut mp = mp_clone.lock().unwrap();
									mp.retain(|tx| !micro_block.transactions.iter().any(|m_tx| m_tx.hash_data() == tx.hash_data()));
								}
								
								let envelope = P2PMessage::BroadcastMicroBlock { micro_block: micro_block.clone() };
								if let Ok(payload) = bincode::serialize(&envelope) {
									let length = (payload.len() as u32).to_be_bytes();
									let mut framed = Vec::with_capacity(4 + payload.len());
									framed.extend_from_slice(&length);
									framed.extend_from_slice(&payload);

									let ap = ap_clone.lock().unwrap().clone();
									for (peer_id, sender) in ap.iter() {
										if peer_id != &actual_peer_id_clone { 
											let _ = sender.try_send(framed.clone()); 
										}
									}
								}
							},
                            Err(e) => {
                                // Le Tribunal L2 a parlé. Le bloc est une fraude.
                                println!("{}", e); 
                            }
                        }
                    });
                },
				
				P2PMessage::RelayOnion { packet } => {
                    // Le code du Nœud Relais
                    let my_secret = "HEX_SECRET_KYBER_DU_NOEUD"; // Plus tard on chargera la vraie clé
                    match packet.peel(my_secret) {
                        Ok(hop_payload) => {
                            if hop_payload.next_hop_address.is_empty() {
                                println!("🎯 [MIXNET] Destination finale atteinte. Traitement de la requête.");
                            } else {
                                println!("🧅 [MIXNET] Couche épluchée. Transfert aveugle vers : {}", hop_payload.next_hop_address);
                                
                                // Décodage Binaire
                                if let Ok(next_packet) = bincode::deserialize::<OnionPacket>(&hop_payload.inner_data) {
                                    let target_ip = hop_payload.next_hop_address.clone();
                                    tokio::spawn(async move {
                                        if let Ok(mut stream) = tokio::net::TcpStream::connect(&target_ip).await {
                                            use tokio::io::AsyncWriteExt;
                                            let envelope = P2PMessage::RelayOnion { packet: next_packet };
                                            let mut json_str = serde_json::to_string(&envelope).unwrap();
                                            json_str.push('\n');
                                            let _ = stream.write_all(json_str.as_bytes()).await;
                                        }
                                    });
                                }
                            }
                        },
                        Err(e) => { println!("❌ [MIXNET] Rejet du paquet en oignon : {}", e); }
                    }
                },
				
				P2PMessage::NodeAnnouncement { kyber_pubkey, ip_port, is_lighthouse, timestamp, pow_hash, nonce } => {
					// A. Filtre temporel (Anti-Rejeu) : On refuse les annonces qui ont plus de 2 heures
					// On ne les "périme" pas de la base une fois entrées, c'est juste pour l'admission.
					let now = chrono::Utc::now().timestamp();
					if timestamp < now - 7200 || timestamp > now + 3600 {
						println!("🚨 [DHT] Annonce ignorée (Timestamp invalide/rejeu).");
						continue;
					}

					// B. Validation du PoW RandomX (Mode Light, 0 RAM)
					let header_data = format!("{}{}{}{}", kyber_pubkey, ip_port, timestamp, nonce);
					let flags = randomx_rs::RandomXFlag::get_recommended_flags();
					
					let is_pow_valid = {
						let chain = blockchain.lock().unwrap();
						let seed = chain.get_epoch_seed(chain.current_height);
						
						if let Ok(cache) = randomx_rs::RandomXCache::new(flags, seed.as_bytes()) {
							if let Ok(vm) = randomx_rs::RandomXVM::new(flags, Some(cache), None) {
								if let Ok(hash_bytes) = vm.calculate_hash(header_data.as_bytes()) {
									let calculated_hash = hex::encode(&hash_bytes);
									// On vérifie que le hash correspond ET qu'il respecte la difficulté (les 12 premiers bits à zéro) !
									calculated_hash == pow_hash && hash_bytes[0] == 0 && hash_bytes[1] < 16
								} else { false }
							} else { false }
						} else { false }
					};

					if !is_pow_valid {
						println!("🚨 [DHT] Annonce ignorée (PoW Invalide). Spam détecté !");
						continue;
					}

					// C. Validation TCP Asynchrone & Écriture dans Sled
					// On clone les variables nécessaires pour le thread d'arrière-plan
					let kp_clone = kyber_pubkey.clone();
					let ip_clone = ip_port.clone();
					let chain_arc = Arc::clone(&blockchain); // On utilise la db de la blockchain
					
					tokio::spawn(async move {
						let mut is_valid = true;

						// Si le nœud se déclare "Phare", on le teste IMMÉDIATEMENT
						if is_lighthouse {
							// Timeout ultra court (2 secondes) pour ne pas engorger le réseau
							match tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(&ip_clone)).await {
								Ok(Ok(_stream)) => {
									println!("📡 [DHT] Ping réussi ! Nœud Phare validé : {}", ip_clone);
									// (La connexion se coupe toute seule à la fin du bloc)
								}
								_ => {
									println!("🚨 [DHT] Échec Ping TCP sur {}. Le nœud ment sur son statut de Phare.", ip_clone);
									is_valid = false;
								}
							}
						} else {
							println!("📡 [DHT] Annonce de Nœud Caché valide reçue : {}", kp_clone);
						}

						// Si tout est bon, on l'écrit de manière persistante
						if is_valid {
							let record = DhtRecord {
								kyber_pubkey: kp_clone.clone(),
								ip_port: ip_clone,
								is_lighthouse,
								last_seen: chrono::Utc::now().timestamp(),
							};

							// On récupère l'instance Sled depuis l'Arc de la Blockchain
							let db = { chain_arc.lock().unwrap().db.clone() }; 
							if let Ok(dht_tree) = db.open_tree("dht_nodes") {
								if let Ok(bincode_data) = bincode::serialize(&record) {
									let _ = dht_tree.insert(kp_clone.as_bytes(), bincode_data);
									let _ = dht_tree.flush(); // Force l'écriture sur le disque
									println!("💾 [DHT] Identité {} sauvegardée sur le disque.", kp_clone);
								}
							}
						}
					});
				},
                
            }
        }
        
        println!("🔌 [P2P] Connexion perdue avec {}.", actual_peer_id);
        active_peers.lock().unwrap().remove(&actual_peer_id);
    });
}

pub async fn broadcast_mined_block(my_port: &str, block: Block, active_peers: ActivePeers) {
    let envelope = P2PMessage::NewBlock { block, sender_port: my_port.to_string() };
    if let Ok(payload) = bincode::serialize(&envelope) {
        let length = (payload.len() as u32).to_be_bytes();
        let mut framed = Vec::with_capacity(4 + payload.len());
        framed.extend_from_slice(&length);
        framed.extend_from_slice(&payload);

        let peers = active_peers.lock().unwrap().clone();
        for (_peer_id, sender) in peers.iter() {
            let _ = sender.try_send(framed.clone());
        }
    }
}

pub async fn broadcast_transaction(tx: Transaction, active_peers: ActivePeers) {
    let envelope = P2PMessage::BroadcastTransaction { tx };
    if let Ok(payload) = bincode::serialize(&envelope) {
        let length = (payload.len() as u32).to_be_bytes();
        let mut framed = Vec::with_capacity(4 + payload.len());
        framed.extend_from_slice(&length);
        framed.extend_from_slice(&payload);

        let peers = active_peers.lock().unwrap().clone();
        for (_peer_id, sender) in peers.iter() {
            let _ = sender.try_send(framed.clone());
        }
    }
}

pub async fn broadcast_order(order: Order, active_peers: ActivePeers) {
    let envelope = P2PMessage::BroadcastOrder { order };
    if let Ok(payload) = bincode::serialize(&envelope) {
        let length = (payload.len() as u32).to_be_bytes();
        let mut framed = Vec::with_capacity(4 + payload.len());
        framed.extend_from_slice(&length);
        framed.extend_from_slice(&payload);

        let peers = active_peers.lock().unwrap().clone();
        for (_peer_id, sender) in peers.iter() {
            let _ = sender.try_send(framed.clone());
        }
    }
}

pub async fn broadcast_cancel_order(token: String, active_peers: ActivePeers) {
    let envelope = P2PMessage::CancelOrder { token };
    if let Ok(payload) = bincode::serialize(&envelope) {
        let length = (payload.len() as u32).to_be_bytes();
        let mut framed = Vec::with_capacity(4 + payload.len());
        framed.extend_from_slice(&length);
        framed.extend_from_slice(&payload);

        let peers = active_peers.lock().unwrap().clone();
        for (_peer_id, sender) in peers.iter() {
            let _ = sender.try_send(framed.clone());
        }
    }
}

pub async fn broadcast_micro_block(micro_block: crate::block::MicroBlock, active_peers: ActivePeers) {
    let envelope = P2PMessage::BroadcastMicroBlock { micro_block };
    if let Ok(payload) = bincode::serialize(&envelope) {
        let length = (payload.len() as u32).to_be_bytes();
        let mut framed = Vec::with_capacity(4 + payload.len());
        framed.extend_from_slice(&length);
        framed.extend_from_slice(&payload);

        let peers = active_peers.lock().unwrap().clone();
        for (_peer_id, sender) in peers.iter() {
            let _ = sender.try_send(framed.clone());
        }
    }
}

pub fn setup_upnp(port: u16) {
    std::thread::spawn(move || {
        println!("🔌 [UPnP] Tentative de communication avec la box internet...");
        match igd::search_gateway(Default::default()) {
            Ok(gateway) => {
                // Astuce pour trouver notre propre IP locale sur le réseau
                let local_addr = match std::net::UdpSocket::bind("0.0.0.0:0") {
                    Ok(s) => {
                        if s.connect("8.8.8.8:53").is_ok() {
                            s.local_addr().ok().map(|a| a.ip())
                        } else { None }
                    },
                    Err(_) => None,
                };

                if let Some(std::net::IpAddr::V4(ipv4)) = local_addr {
                    let local_socket = std::net::SocketAddrV4::new(ipv4, port);
                    match gateway.add_port(igd::PortMappingProtocol::TCP, port, local_socket, 0, "Wattcoin Node") {
                        Ok(_) => println!("✅ [UPnP] Port TCP/{} ouvert automatiquement sur la box ! Votre nœud est joignable de l'extérieur.", port),
                        Err(e) => println!("⚠️ [UPnP] La box a refusé d'ouvrir le port (Erreur: {:?}). Les autres mineurs ne pourront pas initier la connexion vers vous.", e),
                    }
                }
            },
            Err(e) => println!("⚠️ [UPnP] Routeur introuvable ou UPnP désactivé ({:?}).", e),
        }
    });
}

pub fn ban_peer(ip: &str, reason: &str) {
    println!("🛑 [SÉCURITÉ] IP bannie ({}): {}", ip, reason);
    let unban_time = chrono::Utc::now().timestamp() + BAN_DURATION_SECS;
    BANNED_PEERS.lock().unwrap().insert(ip.to_string(), unban_time);
}