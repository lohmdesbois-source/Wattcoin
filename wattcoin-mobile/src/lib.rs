#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use aes_gcm::{Aes256Gcm, Key, Nonce, aead::{Aead, KeyInit}};
use rand::{RngCore, SeedableRng};
use serde::{Serialize, Deserialize};
use std::str::FromStr;
use std::fs; 
use std::path::PathBuf;
use std::collections::HashMap;
use sha2::Digest;
use unicode_normalization::UnicodeNormalization;
use once_cell::sync::Lazy;
use tokio::sync::Mutex as AsyncMutex;
use std::sync::Mutex as StdMutex;
use pqc_kyber::{keypair, decapsulate};


// 1. IMPORT DES OUTILS L1 (Depuis le Node Core)
pub use wattcoin_core::transaction::{Transaction, TransactionType, TransactionInput, TransactionOutput, SwapContract};
pub use wattcoin_core::mixnet::{OnionPacket, HopPayload};
// On importe la logique officielle du Nœud L1 !
pub use wattcoin_core::network::DhtRecord;

// 2. IMPORT DES OUTILS L2 WNS (Directement depuis le Séquenceur WNS !)
pub use wattcoin_name_service::transaction::{L2Transaction, WnsAction};

// NOS MODULES PROPRES !
pub mod app;
pub mod owner;


pub static CURRENT_WALLET: Lazy<StdMutex<String>> = Lazy::new(|| StdMutex::new("Principal".to_string()));
static CACHED_CHAIN: Lazy<AsyncMutex<(String, u64, u64, String)>> = Lazy::new(|| AsyncMutex::new((String::new(), 0, 0, String::new())));
// LE SYSTÈME DE SUIVI EN DIRECT
pub static SYNC_STATUS: Lazy<StdMutex<String>> = Lazy::new(|| StdMutex::new(String::new()));



const MATURITY_BLOCKS: u64 = 1; 
const FLAME: u64 = 1_000_000_000;
const HLTC_LOCK_TIME : u64 = 5; // 720 pour la prod (24H : 720 blocs de 2 min)
const HLTC_LOCK_BTC_TIME : i64 = 1; // 288 pour la prod (~48H). DOIT rester > délai WATT (HLTC_LOCK_TIME)
// Taille d'une dépense du HTLC (claim ≈ 138 vB, refund ≈ 130 vB) + marge
const HTLC_SPEND_VBYTES: u64 = 150;
/// Frais minimum demandés par le séquenceur WNS (route /send)
pub const WNS_MIN_FEE: u64 = 2000;

// ===================================================================
// SWITCH LOCAL / PROD WALLET (identique au node !)
// ===================================================================
const LOCAL_DEV_MODE: bool = false; // ← pour PROD : décommente celle-ci + commente la ligne du dessus
//const LOCAL_DEV_MODE: bool = true; 
// ===================================================================

#[derive(Debug)]
pub enum WattError {
    Crypto(String),
    Network(String),
    Io(std::io::Error),
    Vault(String),
    Json(serde_json::Error),
}

// État du dépôt BTC dans le HTLC
pub enum BtcDeposit {
    Absent,                           // rien sur l'adresse du HTLC
    Underfunded { got: u64 },         // dépôt inférieur au prix du swap → le vendeur ne doit PAS verrouiller
    Pending,                          // dépôt en mempool, pas encore confirmé
    Confirmed { refund_height: u64 }, // le refund peut être miné à partir de ce bloc
}

impl From<std::io::Error> for WattError {
    fn from(err: std::io::Error) -> Self { WattError::Io(err) }
}

impl From<serde_json::Error> for WattError {
    fn from(err: serde_json::Error) -> Self { WattError::Json(err) }
}

impl From<WattError> for String {
    fn from(err: WattError) -> String {
        match err {
            WattError::Crypto(msg) => format!("🔒 Erreur Cryptographique : {}", msg),
            WattError::Network(msg) => format!("🧅 Erreur Réseau Tor : {}", msg),
            WattError::Io(err) => format!("💾 Erreur Disque/Fichier : {}", err),
            WattError::Vault(msg) => format!("🏦 Erreur Coffre-Fort : {}", msg),
            WattError::Json(err) => format!("🧩 Erreur Données : {}", err),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct WalletKeys {
    pub mnemonic: String,
    pub btc_address: String,
    pub btc_pubkey_hex: String,
    pub watt_address: String, 
	#[serde(default)] // Empêche le crash sur les vieux portefeuilles
    pub watt_short_address: String, // L'adresse P2PKH légère !
    pub master_seed_hex: String,
    pub kyber_secret_hex: String,
}

#[derive(Serialize, Clone)]
pub struct HistoryItem {
    pub id: String,
    pub tx_type: String,
    pub amount: u64, // unité de base : flames si coin = "WATT", sats si coin = "BTC"
    pub coin: String,
    pub date: String,
    pub status: String,
    pub layer: String, // "L1" ou "L2"
    pub raw_timestamp: i64, // Chronologie dans l'historique
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Order {
    pub id: String,
    pub order_type: String,
    pub amount_flames: u64,
    pub price_sats: u64,
    pub btc_address: String,
    pub btc_pubkey: String, 
    pub watt_address: String,
    pub expires_at: i64,
    pub htlc_hash: Option<String>,
}
	
#[derive(Serialize)]
pub struct Balances {
    pub l1: u64, // en flames
    pub l2: u64, // en flames
}

#[derive(Deserialize)]
struct EsploraUtxo {
    txid: String,
    vout: u32,
    value: u64,
}

#[derive(Serialize)]
pub struct DataItem {
    pub id: String,
    pub layer: String,
    pub data_type: String, // "MSG" ou "POE"
    pub content: String,
    pub date: String,
    pub timestamp: i64,
}

// Évite de recalculer le déchiffrement Kyber/AES des vieux blocs
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct WalletCache {
    pub last_scanned_height: u64,
	pub last_scanned_micro_index: u64,
    pub my_decrypted_payloads: std::collections::HashMap<String, String>, 
	pub known_spent_key_images: std::collections::HashSet<String>,
	// STOCKAGE DES JETONS D'ANNULATION ORDER DEX
    #[serde(default)]
    pub my_order_secrets: std::collections::HashMap<String, String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FeeSchedule {
    pub l1_min_fee_flames: u64,
    pub l1_fee_per_kb_flames: u64,
    pub l2_min_fee_flames: u64,
    pub l2_fee_per_kb_flames: u64,
    pub description: String,
}







// ===================================================================
// MEMPOOL LOCALE (RAM) AVEC TIME-TO-LIVE
// ===================================================================
pub static PENDING_SPENDS: Lazy<StdMutex<HashMap<String, i64>>> = Lazy::new(|| StdMutex::new(HashMap::new()));

pub fn mark_tx_as_pending_in_ram(tx: &Transaction) {
    let mut pending = PENDING_SPENDS.lock().unwrap();
    let now = chrono::Utc::now().timestamp();
    
    for input in &tx.inputs {
        pending.insert(input.utxo_id.clone(), now);
    }
    
    for key in tx.one_time_keys() {
        pending.insert(key, now);
    }
}

pub fn unmark_pending(tx: &Transaction) {
    let mut pending = PENDING_SPENDS.lock().unwrap();
    for input in &tx.inputs { pending.remove(&input.utxo_id); }
    for key in tx.one_time_keys() { pending.remove(&key); }
}

// Envoi unique pour toutes les TX signées
pub async fn submit_signed_tx(tx: &Transaction) -> Result<(), String> {
    let tx_bytes = bincode::serialize(tx).map_err(|e| e.to_string())?;
    mark_tx_as_pending_in_ram(tx); // AVANT l'envoi
    match node_call("POST", "/send_tx", Some(tx_bytes)).await {
        Ok(_) => Ok(()),
        // Rejet explicite et définitif : on libère les UTXO
        Err(e) if e.starts_with("❌ Rejeté") && !e.contains("déjà") => { unmark_pending(tx); Err(e) }
        // Timeout ou erreur réseau : la TX a peut-être été acceptée, on garde le verrou
        Err(e) => Err(format!("{} — la TX a peut-être été acceptée, attends le prochain bloc avant de réessayer.", e)),
    }
}

pub async fn get_fee_schedule() -> Result<FeeSchedule, String> {
    let res_str = node_call("GET", "/fee_schedule", None).await?;
    serde_json::from_str(&res_str).map_err(|e| format!("Erreur parsing fee_schedule: {}", e))
}

// La fonction pour le calcul dynamique des frais (une seule signature : unstake, etc.)
pub fn calculate_dynamic_fee(num_inputs: usize, num_outputs: usize, is_pure_l2: bool, schedule: &FeeSchedule) -> u64 {
    calculate_fee(num_inputs, 1, num_outputs, is_pure_l2, schedule)
}

// Frais au poids RÉEL (tailles bincode, marge incluse) : une preuve hypertree par sous-adresse dépensée
pub fn calculate_fee(num_inputs: usize, num_owners: usize, num_outputs: usize, is_pure_l2: bool, schedule: &FeeSchedule) -> u64 {
    let input_size = 2_450.0;    // utxo_id (= capsule Kyber en hex) + montant + hauteur + otp + index de preuve
    let output_size = 2_700.0;   // capsule Kyber hex + stealth + coffre AES + montant
    let proof_size = 5_000.0;    // racine + signature hypertree (2 WOTS + 16 hachages)
    let base_tx_overhead = 200.0;

    let exact_bytes = (num_inputs as f64 * input_size) + (num_outputs as f64 * output_size)
        + (num_owners.max(1) as f64 * proof_size) + base_tx_overhead;
    let weight_kb = (exact_bytes / 1024.0).ceil() as u64;
    let weight_kb = if weight_kb == 0 { 1 } else { weight_kb }; // Minimum 1 Ko

    if is_pure_l2 {
        std::cmp::max(schedule.l2_min_fee_flames, weight_kb * schedule.l2_fee_per_kb_flames)
    } else {
        std::cmp::max(schedule.l1_min_fee_flames, weight_kb * schedule.l1_fee_per_kb_flames)
    }
}

pub fn set_status(msg: &str) {
    if let Ok(mut status) = SYNC_STATUS.lock() {
        *status = msg.to_string();
    }
}

pub fn get_status() -> String {
    if let Ok(status) = SYNC_STATUS.lock() {
        status.clone()
    } else {
        String::new()
    }
}

pub fn get_base_dir() -> Option<PathBuf> {
    #[cfg(target_os = "android")]
    {
        // Chemin de secours universel sur Android
        Some(PathBuf::from("/data/user/0/com.ohm.wattcoin/files"))
    }
    #[cfg(not(target_os = "android"))]
    {
        // Sur PC, on utilise le dossier de données standard du système
        dirs::data_dir()
    }
}

fn get_vault_path() -> Result<PathBuf, String> {
    let mut path = crate::get_base_dir().ok_or("Impossible de trouver le dossier système")?;
    path.push("wattcoin_wallet");
    if !path.exists() { std::fs::create_dir_all(&path).map_err(|e| e.to_string())?; }
    let name = CURRENT_WALLET.lock().unwrap().clone();
    path.push(format!("{}.vault", name));
    Ok(path)
}

pub fn set_active_wallet(name: &str) {
    *CURRENT_WALLET.lock().unwrap() = name.to_string();
}

pub fn list_wallets() -> Vec<String> {
    let mut wallets = Vec::new();
    if let Some(mut path) = crate::get_base_dir() {
        path.push("wattcoin_wallet");
        
        // MIGRATION AUTOMATIQUE : On renomme l'ancien coffre unique s'il existe
        let old_vault = path.join(".wattcoin_vault");
        let old_spends = path.join(".wattcoin_spends");
        let old_lattice = path.join(".wattcoin_lattice_index");
        
        if old_vault.exists() {
            let _ = std::fs::rename(&old_vault, path.join("Principal.vault"));
            if old_spends.exists() { let _ = std::fs::rename(&old_spends, path.join("Principal.spends")); }
            if old_lattice.exists() { let _ = std::fs::rename(&old_lattice, path.join("Principal.lattice")); }
        }
        
        // Lecture de tous les coffres disponibles
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                let file_name = entry.file_name().into_string().unwrap_or_default();
                if file_name.ends_with(".vault") {
                    wallets.push(file_name.replace(".vault", ""));
                }
            }
        }
    }
    wallets
}

pub fn get_swap_secrets_path() -> Result<PathBuf, String> {
    let mut path = crate::get_base_dir().ok_or("Impossible de trouver le dossier système")?;
    path.push("wattcoin_wallet");
    if !path.exists() { std::fs::create_dir_all(&path).map_err(|e| e.to_string())?; }
    
    // On lie le fichier au nom du wallet actif !
    let name = CURRENT_WALLET.lock().unwrap().clone();
    path.push(format!("{}_swap_secrets.json", name));
    
    Ok(path)
}

// Le client global : on désactive le recyclage des connexions TCP !
static HTTP_CLIENT: Lazy<reqwest::Client> = Lazy::new(|| {
    use reqwest::header;
    let mut headers = header::HeaderMap::new();
    
    // Un fdomaine pour satisfaire le parseur strict de Warp
    headers.insert(
        header::ORIGIN,
        header::HeaderValue::from_static("https://wattcoinnetwork.io"),
    );

    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120)) // On met 2 min (120),  on est sûr d'avoir la réponse BTC et tout.
        .default_headers(headers) // On injecte les headers par défaut
        .build()
        .unwrap()
});

async fn node_call(method: &str, endpoint: &str, body: Option<Vec<u8>>) -> Result<String, String> {
    
    // Le Wallet tente d'abord de communiquer avec le Nœud via NGINX
    let target_base = if LOCAL_DEV_MODE {
        "http://127.0.0.1:8100".to_string()
    } else {
        // En prod, on passe par le port 80 de Nginx vers le préfixe /api
        "https://wattcoinnetwork.io/api".to_string() 
    };

    // endpoint commence déjà par un "/" (ex: "/info"), donc on concatène simplement
    let original_public_url = format!("{}{}", target_base, endpoint);

    // GESTION DU TYPE (JSON vs BINAIRE) ET DU CHIFFREMENT MIXNET
    let (final_url, final_body, final_ct) = if method == "POST" && body.is_some() {
        
        crate::set_status("🔍 Demande de la clé publique au nœud relais...");

        // 1. On demande la clé publique du nœud via Nginx !
        let pubkey_url = format!("{}/pubkey", target_base);
        let pubkey_res = HTTP_CLIENT.get(&pubkey_url).send().await
            .map_err(|e| format!("Impossible de joindre le nœud pour obtenir sa clé Kyber : {}", e))?;
        
        let pubkey_json: serde_json::Value = pubkey_res.json().await.map_err(|_| "Erreur JSON Pubkey".to_string())?;
        let node_pubkey_hex = pubkey_json["pubkey"].as_str().ok_or("Clé publique introuvable sur le nœud")?;

        crate::set_status("🧅 Chiffrement Mixnet et envoi au relais...");

        // 2. On fabrique l'oignon
        let internal_target_url = format!("http://127.0.0.1:8100{}", endpoint);
        let packet = wrap_in_onion(&internal_target_url, &body.clone().unwrap(), node_pubkey_hex)?;
        let onion_bytes = bincode::serialize(&packet).map_err(|_| "Erreur bincode Onion".to_string())?;
        
        // 3. On frappe la route onion_relay via Nginx
        (format!("{}/relay_onion", target_base), Some(onion_bytes), "application/octet-stream")
    } else {
        let ct = if endpoint == "/send_tx" { "application/octet-stream" } else { "application/json" };
        (original_public_url, body.clone(), ct)
    };

    let req = match method {
        "POST" => HTTP_CLIENT.post(&final_url).header("Content-Type", final_ct).body(final_body.unwrap_or_default()),
        "DELETE" => HTTP_CLIENT.delete(&final_url), 
        _ => HTTP_CLIENT.get(&final_url),           
    };

    match req.send().await {
        Ok(resp) => {
            if resp.status().is_success() {
                Ok(resp.text().await.unwrap_or_default())
            } else {
                let error_msg = resp.text().await.unwrap_or_default(); 
                Err(format!("❌ Rejeté par le Nœud : {}", error_msg)) 
            }
        },
        Err(e) => Err(format!("⚠️ Erreur de connexion : {}", e)),
    }
}

pub fn wrap_in_onion(
    target_url: &str, 
    payload: &[u8], // On prend des bytes purs !
    node_pubkey_hex: &str
) -> Result<OnionPacket, String> {
    let pk_bytes = hex::decode(node_pubkey_hex).map_err(|_| "Clé publique du nœud invalide")?;
    
    let mut rng = rand::thread_rng();
    let (capsule, shared_secret) = pqc_kyber::encapsulate(&pk_bytes, &mut rng).map_err(|_| "Erreur Kyber")?;
    
    let hop = HopPayload {
        next_hop_address: target_url.to_string(),
        inner_data: payload.to_vec(),
    };
    // Le coeur de l'oignon en binaire
    let hop_bytes = bincode::serialize(&hop).map_err(|_| "Erreur bincode Hop")?;
    
    let aes_key = Key::<Aes256Gcm>::from_slice(&shared_secret);
    let cipher = Aes256Gcm::new(aes_key);
    
    let mut nonce_bytes = [0u8; 12];
    rng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    
    let ciphertext = cipher.encrypt(nonce, hop_bytes.as_slice()).map_err(|_| "Erreur de chiffrement AES")?;
        
    let mut encrypted_payload = nonce_bytes.to_vec();
    encrypted_payload.extend(ciphertext);
    
    Ok(OnionPacket {
        kyber_capsule: capsule.to_vec(), 
        encrypted_payload, 
    })
}

pub async fn get_network_info() -> Result<serde_json::Value, String> {
    let res_str = node_call("GET", "/info", None).await?;
    serde_json::from_str(&res_str).map_err(|e| {
        println!("❌ [JSON ERROR INFO] {} | Data: {}", e, res_str);
        e.to_string()
    })
}


pub async fn get_total_supply() -> Result<u64, String> {
    let res_str = node_call("GET", "/supply", None).await?;
    let supply: u64 = serde_json::from_str(&res_str).unwrap_or(0);
    Ok(supply)
}


pub async fn get_current_jackpot() -> Result<u64, String> {
    let res_str = node_call("GET", "/jackpot", None).await?;
    
    // On gère les deux formats pour éviter le crash JSON
    let pot: u64 = if let Ok(tuple) = serde_json::from_str::<(u64, serde_json::Value)>(&res_str) {
        tuple.0 // Si le node renvoie un tableau [10, []]
    } else if let Ok(val) = serde_json::from_str::<u64>(&res_str) {
        val // Si le node renvoie directement le chiffre
    } else {
        0
    };
    
    Ok(pot)
}

// "12.5" → 12_500_000_000 flames, en ENTIERS purs (aucun f64 : 0.3 WATT = 300 000 000 flames exactement)
// Refuse : texte non numérique, plus de 9 décimales, dépassement u64.
pub fn parse_watt_to_flames(input: &str) -> Option<u64> {
    let s = input.trim().replace(',', ".");
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s.as_str(), ""),
    };
    if int_part.is_empty() && frac_part.is_empty() { return None; }
    if frac_part.len() > 9 { return None; }
    if !int_part.chars().all(|c| c.is_ascii_digit()) || !frac_part.chars().all(|c| c.is_ascii_digit()) { return None; }
    let int_val: u64 = if int_part.is_empty() { 0 } else { int_part.parse().ok()? };
    let frac_val: u64 = if frac_part.is_empty() { 0 } else { format!("{:0<9}", frac_part).parse().ok()? };
    int_val.checked_mul(1_000_000_000)?.checked_add(frac_val)
}

// "0.0015" -> 150_000 sats, en ENTIERS purs (même principe que les flames, 8 décimales pour le BTC)
pub fn parse_btc_to_sats(input: &str) -> Option<u64> {
    let s = input.trim().replace(',', ".");
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s.as_str(), ""),
    };
    if int_part.is_empty() && frac_part.is_empty() { return None; }
    if frac_part.len() > 8 { return None; }
    if !int_part.chars().all(|c| c.is_ascii_digit()) || !frac_part.chars().all(|c| c.is_ascii_digit()) { return None; }
    let int_val: u64 = if int_part.is_empty() { 0 } else { int_part.parse().ok()? };
    let frac_val: u64 = if frac_part.is_empty() { 0 } else { format!("{:0<8}", frac_part).parse().ok()? };
    int_val.checked_mul(100_000_000)?.checked_add(frac_val)
}

// 12_500_000_000 flames → "12.500000000" : division et reste ENTIERS, on pose juste la virgule après 9 chiffres
pub fn format_flames(flames: u64) -> String {
    format!("{}.{:09}", flames / 1_000_000_000, flames % 1_000_000_000)
}

// 150_000 sats → "0.00150000" : même principe, 8 chiffres pour le BTC
pub fn format_sats(sats: u64) -> String {
    format!("{}.{:08}", sats / 100_000_000, sats % 100_000_000)
}

/// Mon adresse PUBLIQUE stable "<kyber>.<R_0>" (minage, DEX, loterie) : là où le réseau paie en clair
pub fn my_public_address(keys: &WalletKeys) -> Result<String, String> {
    owner::OwnerBook::open(&keys.master_seed_hex)?.mining_address(&keys.watt_address)
}

/// Bouton « Recevoir » : une adresse NEUVE "<kyber>.<R_i>" à chaque appel (jetable)
pub fn new_receive_address(keys: &WalletKeys) -> Result<String, String> {
    owner::OwnerBook::open(&keys.master_seed_hex)?.new_receive_address(&keys.watt_address)
}

/// Cette adresse WATT est-elle à moi ? (la clé Kyber en tête est commune à toutes mes sous-adresses)
pub fn is_my_watt_address(keys: &WalletKeys, addr: &str) -> bool {
    addr.split('.').next() == Some(keys.watt_address.as_str())
}

pub async fn submit_order(
    order_type: String, amount_flames: u64, price_sats: u64, btc_address: String,
    btc_pubkey: String, watt_address: String, htlc_hash: Option<String> 
) -> Result<(), String> {
    // ANTI IDOR DEX : Création du Jeton d'annulation
    let mut cancel_token = [0u8; 32]; 
    rand::thread_rng().fill_bytes(&mut cancel_token);
    let cancel_token_hex = hex::encode(cancel_token);
    
    // L'ID public est l'empreinte mathématique (SHA256) du jeton secret
    let id_hash = sha2::Sha256::digest(&cancel_token);
    let order_id = hex::encode(id_hash);
	
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let expires_at = now + 7200; 

    let order_data = serde_json::json!({
        "id": order_id.clone(), // L'ID est maintenant sécurisé
        "order_type": order_type,
        "amount_flames": amount_flames, 
        "price_sats": price_sats,        
        "btc_address": btc_address,
        "btc_pubkey": btc_pubkey,
        "watt_address": watt_address,
        "expires_at": expires_at,
        "htlc_hash": htlc_hash 
    });

    node_call("POST", "/order", Some(order_data.to_string().into_bytes())).await?;

    // ON SAUVEGARDE LE JETON LOCALEMENT DANS SLED
    let mut cache = load_cache();
    cache.my_order_secrets.insert(order_id, cancel_token_hex);
    save_cache(&cache);

    Ok(())
}


pub async fn get_dark_pool() -> Result<Vec<Order>, String> {
    let res_str = node_call("GET", "/pool", None).await?;
    let pool = serde_json::from_str::<Vec<Order>>(&res_str).map_err(|e| e.to_string())?;
    Ok(pool)
}


pub async fn generate_pro_wallet(phrase_option: Option<String>, password: String) -> Result<WalletKeys, String> {
    use bip39::{Mnemonic, Language};
    use bitcoin::Network as BtcNetwork;
    use bitcoin::bip32::{Xpriv, DerivationPath}; 
    use bitcoin::{PrivateKey as BtcPrivateKey, PublicKey as BtcPublicKey, Address as BtcAddress};
    use bitcoin::secp256k1::Secp256k1;
    use sha2::{Sha512, Digest};
	use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

    let mnemonic = match phrase_option {
		Some(phrase) => {
			use unicode_normalization::UnicodeNormalization;

			let phrase_clean = phrase
				.replace('\u{200B}', "")  
				.replace('\u{200E}', "")  
				.replace('\u{200F}', "")  
				.replace('\u{00A0}', " ") 
				.to_lowercase()
				.nfc() // TOUJOURS STOCKÉ EN NFC POUR L'UI
				.collect::<String>();

			let words: Vec<String> = phrase_clean
				.split_whitespace()
				.map(|w| w.to_string()) 
				.collect();
			
			if words.len() != 48 { 
				return Err(format!("La phrase doit contenir exactement 48 mots (Reçu : {}).", words.len())); 
			}
			
			let phrase1 = words[0..24].join(" ");
			let phrase2 = words[24..48].join(" ");
			
			// bip39 exige le format NFKD pour parser
			let _ = Mnemonic::parse_in(Language::French, &phrase1.nfkd().collect::<String>())
				.map_err(|_| "La première moitié (1-24) est invalide ou contient un mot inconnu.")?;
			let _ = Mnemonic::parse_in(Language::French, &phrase2.nfkd().collect::<String>())
				.map_err(|_| "La deuxième moitié (25-48) est invalide ou contient un mot inconnu.")?;
			
			words.join(" ")
		},
		None => {
			let mut ent1 = [0u8; 32]; rand::thread_rng().fill_bytes(&mut ent1);
			let mut ent2 = [0u8; 32]; rand::thread_rng().fill_bytes(&mut ent2);
			let m1 = Mnemonic::from_entropy_in(Language::French, &ent1).unwrap();
			let m2 = Mnemonic::from_entropy_in(Language::French, &ent2).unwrap();
			
			// On force le NFC dès la création pour que le coffre soit propre !
			format!("{} {}", m1, m2).nfc().collect::<String>()
		}
	};

    // On fusionne la phrase ET le mot de passe !
    let salted_entropy = format!("wattcoin_bip39_salt:{}:{}", password, mnemonic);
    let mut current_hash = Sha512::digest(salted_entropy.as_bytes()).to_vec();
    
    // Key Stretching (2048 itérations comme le standard BIP39)
    // Rend le bruteforce impossible, même avec des ASICs.
    for _ in 0..2048 {
        current_hash = Sha512::digest(&current_hash).to_vec();
    }
    
    let master_seed = current_hash; // La Master Seed dépend maintenant ABSOLUMENT du passe.

    // 1. Dérivation Bitcoin
	let secp = Secp256k1::new();
	let root = Xpriv::new_master(BtcNetwork::Testnet, &master_seed).unwrap(); 
	let path = DerivationPath::from_str("m/84'/1'/0'/0/0").unwrap();
	let child = root.derive_priv(&secp, &path).unwrap();
	let btc_priv = BtcPrivateKey::new(child.private_key, BtcNetwork::Testnet);
	let btc_pub = BtcPublicKey::from_private_key(&secp, &btc_priv);
	let compressed_pubkey = bitcoin::CompressedPublicKey::try_from(btc_pub).unwrap();
	let btc_address = BtcAddress::p2wpkh(&compressed_pubkey, BtcNetwork::Testnet).to_string();

	// 2. Dérivation Kyber 100% Déterministe
	// On prend les 32 premiers octets de ta graine maître pour amorcer le générateur
	let mut seed_array = [0u8; 32];
	seed_array.copy_from_slice(&master_seed[0..32]);
	let mut deterministic_rng = rand::rngs::StdRng::from_seed(seed_array);

	// La clé générée sera TOUJOURS la même pour ces 48 mots précis !
	let kyber_keys = keypair(&mut deterministic_rng).map_err(|_| "Erreur génération Kyber")?;
	
	// HACHAGE P2PKH (L'Adresse Courte pour le minage !)
    let kyber_pub_hash = sha2::Sha256::digest(&kyber_keys.public);
    let watt_short_address = format!("Wq{}", bs58::encode(kyber_pub_hash).into_string());

    Ok(WalletKeys {
        mnemonic, 
        btc_address,
        btc_pubkey_hex: btc_pub.to_string(),
        master_seed_hex: hex::encode(&master_seed),
        watt_address: URL_SAFE_NO_PAD.encode(&kyber_keys.public), // ON UTILISE KYBER !
		watt_short_address, // Adresse courte
        kyber_secret_hex: hex::encode(kyber_keys.secret),
    })
}


pub fn vault_exists() -> bool { 
    get_vault_path().map(|p| p.exists()).unwrap_or(false) 
}


pub fn encrypt_vault(password: String, keys_json_string: String) -> Result<(), String> {
    let vault_path = get_vault_path()?;
    let mut salt = [0u8; 16]; rand::thread_rng().fill_bytes(&mut salt);
    let mut key = [0u8; 32]; pbkdf2::pbkdf2_hmac::<sha2::Sha256>(password.as_bytes(), &salt, 100_000, &mut key);
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key));
    let mut nonce_bytes = [0u8; 12]; rand::thread_rng().fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    
    let ciphertext = cipher.encrypt(nonce, keys_json_string.as_bytes())
        .map_err(|_| WattError::Crypto("Échec du chiffrement AES-256-GCM".to_string()))?;
    
    let mut final_data = Vec::new();
    final_data.extend_from_slice(&salt); 
    final_data.extend_from_slice(&nonce_bytes); 
    final_data.extend_from_slice(&ciphertext);
    
    fs::write(vault_path, final_data).map_err(WattError::from)?;
    Ok(())
}


pub async fn unlock_vault(password: String) -> Result<WalletKeys, String> {
    use pbkdf2::pbkdf2_hmac;
    let vault_path = get_vault_path()?;
    let file_data = fs::read(vault_path).map_err(|e| WattError::Io(e))?;
    if file_data.len() < 28 { return Err(WattError::Vault("Fichier corrompu ou incomplet.".to_string()).into()); }

    let salt = &file_data[0..16];
    let nonce_bytes = &file_data[16..28];
    let ciphertext = &file_data[28..];

    let mut key = [0u8; 32];
    pbkdf2_hmac::<sha2::Sha256>(password.as_bytes(), salt, 100_000, &mut key);

    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key));
    let nonce = Nonce::from_slice(nonce_bytes);

    let plaintext = cipher.decrypt(nonce, ciphertext)
        .map_err(|_| WattError::Vault("Mot de passe incorrect ou coffre altéré.".to_string()))?;
    
    let json_string = String::from_utf8(plaintext).map_err(|_| WattError::Crypto("Erreur UTF-8".to_string()))?;
    let mut keys: WalletKeys = serde_json::from_str(&json_string).map_err(|e| WattError::Json(e))?;
    
    // MIGRATION AUTOMATIQUE : Si l'adresse courte est vide (vieux wallet), on la calcule à la volée !
    if keys.watt_short_address.is_empty() {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        if let Ok(kyber_pub) = URL_SAFE_NO_PAD.decode(&keys.watt_address) {
            let kyber_pub_hash = sha2::Sha256::digest(&kyber_pub);
            keys.watt_short_address = format!("Wq{}", bs58::encode(kyber_pub_hash).into_string());
        }
    }
    Ok(keys)
}


// Scanne uniquement les nouveautés de la blockchain en 0.01 seconde
pub fn update_spent_cache_fast(enriched: &[serde_json::Value], cache: &mut WalletCache, cache_updated: &mut bool) {
    let force_full_scan = cache.known_spent_key_images.is_empty() && cache.last_scanned_height > 0;
    
    let mut pending = PENDING_SPENDS.lock().unwrap();
    let now = chrono::Utc::now().timestamp();
    
    // PURGE DES FANTÔMES : On libère les fonds bloqués depuis plus de 2 heures !
    pending.retain(|_, timestamp| now - *timestamp < 7200);

    for item in enriched {
        let height = item["height"].as_u64().unwrap_or(0);
        let is_l2 = item["is_l2"].as_bool().unwrap_or(false);
        let micro_index = item["micro_index"].as_u64().unwrap_or(0);

        let is_new = if is_l2 { micro_index > cache.last_scanned_micro_index } else { height > cache.last_scanned_height };
        
        if is_new || height == 0 || force_full_scan {
            if let Ok(tx) = serde_json::from_value::<Transaction>(item["transaction"].clone()) {
                
                for input in &tx.inputs {
                    // TRANSFERT RAM -> DISQUE : Le billet est confirmé !
                    if cache.known_spent_key_images.insert(input.utxo_id.clone()) {
                        pending.remove(&input.utxo_id); // On le retire de la RAM
                        *cache_updated = true;
                    }
                }
                
                // MÊME CHOSE POUR LES CLÉS À USAGE UNIQUE (feuilles hypertree, caution d'unstake)
                for key in tx.one_time_keys() {
                    if cache.known_spent_key_images.insert(key.clone()) {
                        pending.remove(&key); // On la retire de la RAM
                        *cache_updated = true;
                    }
                }
            }
        }
    }
}

// ===================================================================
// SCANNER UNIQUE : mes UTXO dépensables (non dépensés, non réservés, matures).
// Sert au solde ET à toutes les dépenses : une seule règle de propriété,
// celle du nœud (can_spend), appliquée via owner.rs.
// ===================================================================
#[derive(Clone, Debug)]
pub struct MyUtxo {
    pub utxo_id: String,      // kyber_capsule de l'output
    pub amount: u64,          // montant ON-CHAIN
    pub source_height: u64,   // hauteur pour les récompenses système, sinon 0
    pub is_l2: bool,          // output L2_WATT_… (sinon L1)
    pub owned: owner::Owned,  // sous-adresse + otp pour l'ouvrir
}

impl MyUtxo {
    fn new(out: &TransactionOutput, source_height: u64, owned: owner::Owned) -> Self {
        MyUtxo {
            utxo_id: out.kyber_capsule.clone(),
            amount: out.amount,
            source_height,
            is_l2: out.stealth_address.starts_with("L2_WATT_"),
            owned,
        }
    }

    /// L'input à mettre dans la TX (son index de preuve est fixé par OwnerBook::sign)
    pub fn input(&self) -> TransactionInput {
        TransactionInput {
            utxo_id: self.utxo_id.clone(),
            amount: self.amount,
            source_height: self.source_height,
            owner_otp: self.owned.otp_hex.clone(),
            owner: 0,
        }
    }
}

pub struct Scan {
    pub utxos: Vec<MyUtxo>,
    pub used_keys: std::collections::HashSet<String>, // déjà brûlé on-chain ou en attente (RAM)
}

/// UTXO pas encore dépensable selon le consensus : récompense système < MATURITY_BLOCKS,
/// retrait L2 → L1 (UNPEG_) < UNPEG_DELAY_BLOCKS (fenêtre de contestation)
fn is_immature(out: &TransactionOutput, height: u64, current_height: u64) -> bool {
    let age = current_height.saturating_sub(height);
    let is_system_reward = out.stealth_address.starts_with("COINBASE_") || out.stealth_address.starts_with("JACKPOT_") || out.kyber_capsule.starts_with("MICRO_COINBASE_");
    (is_system_reward && height > 0 && age < MATURITY_BLOCKS)
        || (out.kyber_capsule.starts_with("UNPEG_") && age < wattcoin_core::blockchain::UNPEG_DELAY_BLOCKS)
}

/// Ma clé Kyber publique (base64), redérivée de la graine EXACTEMENT comme à la création du wallet
fn my_kyber_b64(master_seed_hex: &str) -> Option<String> {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    let seed = hex::decode(master_seed_hex).ok()?;
    let seed_array: [u8; 32] = seed.get(0..32)?.try_into().ok()?;
    let mut rng = rand::rngs::StdRng::from_seed(seed_array);
    let kp = keypair(&mut rng).ok()?;
    Some(URL_SAFE_NO_PAD.encode(&kp.public))
}

pub async fn scan_my_utxos(kyber_secret_hex: &str, master_seed_hex: &str) -> Result<Scan, String> {
    let res_str = get_all_transactions_cached().await?;
    let enriched: Vec<serde_json::Value> = serde_json::from_str(&res_str).map_err(|_| "Erreur JSON".to_string())?;
    let current_height = get_current_block_height().await.unwrap_or(0);
    let sk_bytes = hex::decode(kyber_secret_hex).unwrap_or_default();
    let book = owner::OwnerBook::open(master_seed_hex)?;

    let mut cache = load_cache();
    let mut cache_updated = false;
    update_spent_cache_fast(&enriched, &mut cache, &mut cache_updated);
    let mut used_keys = cache.known_spent_key_images.clone();
    used_keys.extend(PENDING_SPENDS.lock().unwrap().keys().cloned());

    let mut current_max_l1 = cache.last_scanned_height;
    let mut current_max_l2 = cache.last_scanned_micro_index;
    let mut utxos = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut orphans = Vec::new(); // payload valide vers une R absente du carnet (wallet restauré)
    let mut public_orphans = Vec::new(); // output public vers MA clé Kyber, R absente du carnet
    let my_kyber = my_kyber_b64(master_seed_hex);

    for item in &enriched {
        let height = item["height"].as_u64().unwrap_or(0);
        let is_l2 = item["is_l2"].as_bool().unwrap_or(false);
        let micro_index = item["micro_index"].as_u64().unwrap_or(0);
        if !is_l2 && height > current_max_l1 { current_max_l1 = height; }
        if is_l2 && micro_index > current_max_l2 { current_max_l2 = micro_index; }

        let tx: Transaction = match serde_json::from_value(item["transaction"].clone()) { Ok(t) => t, Err(_) => continue };
        for out in &tx.outputs {
            if out.amount == 0 || used_keys.contains(&out.kyber_capsule) || seen.contains(&out.kyber_capsule) { continue; }
            let is_system_reward = out.stealth_address.starts_with("COINBASE_") || out.stealth_address.starts_with("JACKPOT_") || out.kyber_capsule.starts_with("MICRO_COINBASE_");
            if is_immature(out, height, current_height) { continue; }
            let source_height = if is_system_reward { height } else { 0 };

            if let Some(owned) = book.owns_public(out) {
                seen.insert(out.kyber_capsule.clone());
                utxos.push(MyUtxo::new(out, source_height, owned));
            } else if out.stealth_address.starts_with("pq_watt_") || out.stealth_address.starts_with("L2_WATT_") {
                if let Some(payload) = try_decrypt_output(out, &sk_bytes, height, is_l2, micro_index, &mut cache, &mut cache_updated) {
                    if let Some(owned) = book.owns_hidden(out, &payload) {
                        seen.insert(out.kyber_capsule.clone());
                        utxos.push(MyUtxo::new(out, source_height, owned));
                    } else if let Some((root, _)) = owner::hidden_root(out, &payload) {
                        orphans.push((out.clone(), payload, root, source_height));
                    }
                }
            } else if let Some(root) = my_kyber.as_deref().and_then(|k| owner::public_root_for(out, k)) {
                public_orphans.push((out.clone(), root, source_height));
            }
        }
    }

    // Restauration : des paiements valides (cachés OU publics vers ma clé Kyber) visent des R_i pas encore redérivées
    if !orphans.is_empty() || !public_orphans.is_empty() {
        let wanted: std::collections::HashSet<[u8; 32]> = orphans.iter().map(|o| o.2)
            .chain(public_orphans.iter().map(|o| o.1)).collect();
        book.discover(&wanted, owner::ADDRESS_GAP)?;
        for (out, payload, _, source_height) in orphans {
            if let Some(owned) = book.owns_hidden(&out, &payload) {
                if seen.insert(out.kyber_capsule.clone()) {
                    utxos.push(MyUtxo::new(&out, source_height, owned));
                }
            }
        }
        for (out, _, source_height) in public_orphans {
            if let Some(owned) = book.owns_public(&out) {
                if seen.insert(out.kyber_capsule.clone()) {
                    utxos.push(MyUtxo::new(&out, source_height, owned));
                }
            }
        }
    }

    if current_max_l1 > cache.last_scanned_height { cache.last_scanned_height = current_max_l1; cache_updated = true; }
    if current_max_l2 > cache.last_scanned_micro_index { cache.last_scanned_micro_index = current_max_l2; cache_updated = true; }
    if cache_updated { save_cache(&cache); }

    Ok(Scan { utxos, used_keys })
}

pub async fn get_balances(keys: WalletKeys) -> Result<Balances, String> {
    crate::set_status("🔐 Déchiffrement quantique de vos fonds...");
    let scan = scan_my_utxos(&keys.kyber_secret_hex, &keys.master_seed_hex).await?;
    Ok(Balances {
        l1: scan.utxos.iter().filter(|u| !u.is_l2).map(|u| u.amount).sum(),
        l2: scan.utxos.iter().filter(|u| u.is_l2).map(|u| u.amount).sum(),
    })
}

async fn get_current_block_height() -> Result<u64, String> {
    let info_str = node_call("GET", "/info", None).await?;
    let info: serde_json::Value = serde_json::from_str(&info_str).map_err(|_| "err".to_string())?;
    Ok(info["blocks"].as_u64().unwrap_or(0))
}

// Historique : cet output m'appartient-il ? → son libellé (None = pas à moi).
// MÊME règle que le scanner (owns_public / owns_hidden, donc can_spend du nœud).
fn history_label(
    book: &owner::OwnerBook, tx: &Transaction, out: &TransactionOutput, is_l2: bool,
    decrypt: impl FnOnce() -> Option<String>,
) -> Option<String> {
    if out.amount == 0 { return None; } // messages / preuves d'existence : pas des fonds
    if book.owns_public(out).is_some() {
        let label = if out.stealth_address.starts_with("JACKPOT_") { "Jackpot gagné ! 🎰" }
            else if out.kyber_capsule.starts_with("UNPEG_") { "Retrait (Bridge L2 ➡ L1) 🌉" }
            else if out.kyber_capsule.starts_with("HTLC_CLAIM") { "Swap Atomique Réclamé ⚡" }
            else if out.kyber_capsule.starts_with("HTLC_REFUND") { "Remboursement HTLC 🔙" }
            else if out.kyber_capsule.starts_with("SHARE_") { "Part de minage (P2Pool) ⛏" }
            else if matches!(tx.tx_type, TransactionType::MicroCoinbase) { "Frais Séquenceur ⚡" }
            else { "Récompense bloc + Frais ⛏" };
        return Some(label.to_string());
    }
    if out.stealth_address.starts_with("pq_watt_") || out.stealth_address.starts_with("L2_WATT_") {
        let payload = decrypt()?;
        book.owns_hidden(out, &payload)?; // l'engagement on-chain doit s'ouvrir avec MA R
        let label = if out.stealth_address.starts_with("L2_WATT_") && !is_l2 { "Dépôt (Bridge L1 ➡ L2) 🌉" } else { "Transfert" };
        return Some(label.to_string());
    }
    None
}

pub async fn get_history(keys: WalletKeys) -> Result<Vec<HistoryItem>, String> {
    use chrono::{DateTime, Utc, Local};

    // Remplacement de l'appel réseau
    let res_str = get_all_transactions_cached().await?;
    let enriched: Vec<serde_json::Value> = serde_json::from_str(&res_str)
        .map_err(|_| "Erreur JSON history".to_string())?;

    let current_height = get_current_block_height().await.unwrap_or(0);
    let sk_bytes = hex::decode(&keys.kyber_secret_hex).unwrap_or_default();
    let book = owner::OwnerBook::open(&keys.master_seed_hex)?;
	let mut cache = load_cache();
    let mut cache_updated = false;
	
	crate::update_spent_cache_fast(&enriched, &mut cache, &mut cache_updated);
    
    let spent_keys_snapshot = cache.known_spent_key_images.clone();
	let pending_snapshot: std::collections::HashSet<String> = PENDING_SPENDS.lock().unwrap().keys().cloned().collect();
    
    let mut current_max_l1 = cache.last_scanned_height;
    let mut current_max_l2 = cache.last_scanned_micro_index;

    // On utilise directement un Vec, zéro groupement !
    let mut final_history: Vec<HistoryItem> = Vec::new();

    for item in enriched {
        let height = item["height"].as_u64().unwrap_or(0);
        let timestamp = item["timestamp"].as_i64().unwrap_or(0);
        let is_l2 = item["is_l2"].as_bool().unwrap_or(false);
        let micro_index = item["micro_index"].as_u64().unwrap_or(0); // On force en u64 directement

        if !is_l2 && height > current_max_l1 { current_max_l1 = height; }
        if is_l2 && micro_index > current_max_l2 { current_max_l2 = micro_index; }

        let tx: Transaction = match serde_json::from_value(item["transaction"].clone()) {
            Ok(t) => t,
            Err(_) => continue,
        };
		
		for out in tx.outputs.iter() {
			// Calcul déterministe : Ce billet a-t-il été dépensé (même depuis un autre appareil) ?
			let expected_key_image = out.kyber_capsule.clone();

            let is_spent = spent_keys_snapshot.contains(&expected_key_image) || pending_snapshot.contains(&expected_key_image);
            let status_text = if is_spent { "Dépensé" } else { "Disponible" };

            // Pas encore mûr (récompense système, ou retrait L2 → L1 en fenêtre de contestation)
            if is_immature(out, height, current_height) { continue; }

            let date_str = if timestamp > 0 {
                let dt: DateTime<Utc> = DateTime::from_timestamp(timestamp, 0).unwrap_or_default();
                dt.with_timezone(&Local).format("%d/%m/%Y %H:%M").to_string()
            } else {
                "En attente".to_string()
            };

            let Some(label) = history_label(&book, &tx, out, is_l2, || try_decrypt_output(out, &sk_bytes, height, is_l2, micro_index, &mut cache, &mut cache_updated)) else { continue };
            let amt_to_add = out.amount; // montant ON-CHAIN, jamais celui du payload

            // Si cet UTXO nous appartient, on l'ajoute individuellement !
            if amt_to_add > 0 {
                let current_layer = if out.stealth_address.starts_with("L2_WATT_") { "L2".to_string() } else { "L1".to_string() };
                let display_id = if is_l2 && micro_index > 0 { format!("MicroBloc #{}", micro_index) } else { format!("Bloc #{}", height) };
                let status_full = format!("{} ({})", label, status_text);

                final_history.push(HistoryItem {
                    id: display_id,
                    tx_type: "receive".to_string(),
                    amount: amt_to_add,
                    coin: "WATT".to_string(),
                    date: date_str,
                    status: status_full,
                    layer: current_layer, 
                    raw_timestamp: timestamp,
                });
            }
        }
    }
	
	if current_max_l1 > cache.last_scanned_height {
        cache.last_scanned_height = current_max_l1;
        cache_updated = true;
    }
    if current_max_l2 > cache.last_scanned_micro_index {
        cache.last_scanned_micro_index = current_max_l2;
        cache_updated = true;
    }
    if cache_updated { save_cache(&cache); }

    // On aspire l'historique BTC et on l'ajoute à la liste !
    if let Ok(mut btc_history) = get_btc_history(&keys.btc_address).await {
        final_history.append(&mut btc_history);
    }

    // Tri chronologique infaillible (Le Vec se trie directement)
    final_history.sort_by(|a, b| b.raw_timestamp.cmp(&a.raw_timestamp));

    Ok(final_history)
}

pub async fn get_messages(keys: WalletKeys) -> Result<Vec<DataItem>, String> {
    use chrono::{DateTime, Utc, Local};

    // 1. Remplacement réseau
    let res_str = get_all_transactions_cached().await?;
    let enriched: Vec<serde_json::Value> = serde_json::from_str(&res_str).map_err(|_| "Erreur JSON".to_string())?;

    let sk_bytes = hex::decode(&keys.kyber_secret_hex).unwrap_or_default();
    let mut data_items = Vec::new();
    let mut cache = load_cache();
    let mut cache_updated = false;
	
	// On met à jour le carnet des UTXOs dépensés AVANT d'avancer le curseur !
    crate::update_spent_cache_fast(&enriched, &mut cache, &mut cache_updated);
    
    let mut current_max_l1 = cache.last_scanned_height;
    let mut current_max_l2 = cache.last_scanned_micro_index;

    for item in enriched {
        let height = item["height"].as_u64().unwrap_or(0);
        let timestamp = item["timestamp"].as_i64().unwrap_or(0);
        let is_l2 = item["is_l2"].as_bool().unwrap_or(false);
        let micro_index = item["micro_index"].as_u64().unwrap_or(0); 

        if !is_l2 && height > current_max_l1 { current_max_l1 = height; }
        if is_l2 && micro_index > current_max_l2 { current_max_l2 = micro_index; }

        let tx: Transaction = match serde_json::from_value(item["transaction"].clone()) { Ok(t) => t, Err(_) => continue, };

        for out in tx.outputs.iter() {
            if out.stealth_address.starts_with("pq_watt_") || out.stealth_address.starts_with("L2_WATT_") {
                
                if let Some(payload_str) = try_decrypt_output(out, &sk_bytes, height, is_l2, micro_index, &mut cache, &mut cache_updated) {
                    let parts: Vec<&str> = payload_str.split('|').collect();
                    
                    if parts.len() >= 3 && parts[0] == "0" {
                        let data_str = parts[2..].join("|");
                        
                        let mut data_type = String::new();
                        let mut content = String::new();

                        if data_str.starts_with("MSG:") {
                            data_type = "MSG".to_string();
                            content = data_str[4..].to_string();
                        } else if data_str.starts_with("POE:") {
                            data_type = "POE".to_string();
                            content = data_str[4..].to_string();
                        }

                        if !data_type.is_empty() {
                            let current_layer = if out.stealth_address.starts_with("L2_WATT_") { "L2".to_string() } else { "L1".to_string() };
                            let display_id = if is_l2 && micro_index > 0 { format!("MicroBloc #{}", micro_index) } else { format!("Bloc #{}", height) };
                            let date_str = if timestamp > 0 {
                                let dt: DateTime<Utc> = DateTime::from_timestamp(timestamp, 0).unwrap_or_default();
                                dt.with_timezone(&Local).format("%d/%m/%Y %H:%M").to_string()
                            } else { "En attente".to_string() };

                            data_items.push(DataItem {
                                id: display_id,
                                layer: current_layer,
                                data_type,
                                content,
                                date: date_str,
                                timestamp,
                            });
                        }
                    }
                }
            }
        }
    }
    
    if current_max_l1 > cache.last_scanned_height {
        cache.last_scanned_height = current_max_l1;
        cache_updated = true;
    }
    if current_max_l2 > cache.last_scanned_micro_index {
        cache.last_scanned_micro_index = current_max_l2;
        cache_updated = true;
    }
    if cache_updated { save_cache(&cache); }

    // Tri par date décroissante
    data_items.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    Ok(data_items)
}

/// Scelle un texte pour `kyber_pk` : (capsule Kyber hex, coffre AES-256-GCM hex = nonce || chiffré)
pub fn seal_for(kyber_pk: &[u8], text: &str) -> Result<(String, String), String> {
    let (capsule, shared_secret) = pqc_kyber::encapsulate(kyber_pk, &mut rand::thread_rng())
        .map_err(|_| "❌ Clé Kyber du destinataire invalide.".to_string())?;
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let sealed = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&shared_secret))
        .encrypt(Nonce::from_slice(&nonce), text.as_bytes())
        .map_err(|_| "Erreur AES".to_string())?;
    let mut vault = nonce.to_vec();
    vault.extend_from_slice(&sealed);
    Ok((hex::encode(capsule), hex::encode(vault)))
}

/// Output chiffré pour `kyber_pk` : payload "montant|otp|R" scellé Kyber + AES-256-GCM.
/// - root = Some(R) : stealth = préfixe + engagement H(R||otp) → dépensable par R seulement
/// - root = None    : verrou HTLC (sans propriétaire, jamais dépensé) → simple identifiant aléatoire
pub fn sealed_output(prefix: &str, kyber_pk: &[u8], root: Option<&[u8; 32]>, amount: u64) -> Result<TransactionOutput, String> {
    let mut otp = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut otp);
    let (stealth_address, text) = match root {
        Some(r) => (owner::stealth_address(prefix, r, &otp), owner::payload(amount, &otp, r)),
        None => (format!("{}{}", prefix, hex::encode(&otp[0..8])), format!("{}|{}", amount, hex::encode(otp))),
    };
    let (kyber_capsule, aes_vault) = seal_for(kyber_pk, &text)?;
    Ok(TransactionOutput { stealth_address, kyber_capsule, aes_vault, amount })
}

pub async fn send_wattcoin(
    recipient_kyber_hex: String,
    amount_in_flames: u64,
    tip_flames: u64,
    sender_kyber_secret_hex: String,
    sender_kyber_public_hex: String,
    master_seed_hex: String,
    htlc_hash_hex: Option<String>,
    htlc_timeout: Option<u64>,
    spend_from_l2: bool,
    send_to_l2: bool
) -> Result<String, String> {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

    let tx_type = match (htlc_hash_hex, htlc_timeout) {
        (Some(hash), Some(timeout)) => TransactionType::HTLCLock { hash, timeout_block: timeout },
        _ => TransactionType::Standard,
    };
    let is_htlc = matches!(tx_type, TransactionType::HTLCLock { .. });

    // Destinataire : "<kyber>.<R>" (bouton « Recevoir »). Un verrou HTLC n'a pas de propriétaire
    // (jamais dépensé, le claim recrée les WATT) : seule sa clé Kyber sert, pour chiffrer le payload.
    let clean = recipient_kyber_hex.trim().replace("wattcoin:", "");
    if clean.starts_with("Wq") {
        return Err("❌ Erreur : L'adresse courte (Wq...) est réservée au minage et à l'identification. Utilisez l'adresse de réception complète.".to_string());
    }
    let (recipient_kyber, recipient_root) = if is_htlc {
        let kyber_b64 = clean.split('.').next().unwrap_or("");
        (URL_SAFE_NO_PAD.decode(kyber_b64).map_err(|_| "Adresse WATT invalide".to_string())?, None)
    } else {
        let (kyber, root) = owner::parse_recipient(&clean)?;
        (kyber, Some(root))
    };
    let my_kyber = URL_SAFE_NO_PAD.decode(&sender_kyber_public_hex).map_err(|_| "❌ Clé Kyber du wallet illisible.".to_string())?;

    let max_send = 50_000 * FLAME;
    if amount_in_flames > max_send {
        return Err("❌ Transaction trop volumineuse ! Limite de sécurité : 50 000 WATT par envoi. Veuillez faire plusieurs virements.".to_string());
    }

    let schedule = get_fee_schedule().await?;
    let is_pure_l2 = spend_from_l2 && send_to_l2;
    let scan = scan_my_utxos(&sender_kyber_secret_hex, &master_seed_hex).await?;

    // Sélection : UTXO de la bonne couche, jusqu'à couvrir montant + frais (recalculés au poids réel)
    let mut selected: Vec<MyUtxo> = Vec::new();
    let mut collected = 0u64;
    let mut fee = calculate_fee(1, 1, 2, is_pure_l2, &schedule) + tip_flames;
    for u in scan.utxos.iter().filter(|u| u.is_l2 == spend_from_l2) {
        if collected >= amount_in_flames + fee { break; }
        selected.push(u.clone());
        collected += u.amount;
        let owners = selected.iter().map(|s| s.owned.sub).collect::<std::collections::HashSet<_>>().len();
        fee = calculate_fee(selected.len(), owners, 2, is_pure_l2, &schedule) + tip_flames;
    }
    let required_total = amount_in_flames + fee;
    if collected < required_total {
        return Err(format!("❌ Fonds insuffisants ! Besoin de {} WATT.", format_flames(required_total)));
    }

    let used_keys = scan.used_keys;
    let tx_pq = tokio::task::spawn_blocking(move || -> Result<Transaction, String> {
        let book = owner::OwnerBook::open(&master_seed_hex)?;
        let change_amount = collected - required_total;
        let mut outputs = Vec::new();

        // 1. Le paiement
        let prefix = if is_htlc { "htlc_watt_" } else if send_to_l2 { "L2_WATT_" } else { "pq_watt_" };
        outputs.push(sealed_output(prefix, &recipient_kyber, recipient_root.as_ref(), amount_in_flames)?);

        // 2. La monnaie rendue : retourne d'où elle vient, sur MA R_0 (l'engagement la cache).
        // On force une monnaie L1 lors d'un passage L1 -> L2 : TX "mixte" que le Séquenceur L2 ne peut pas voler.
        if change_amount > 0 || (!spend_from_l2 && send_to_l2) {
            let change_prefix = if spend_from_l2 { "L2_WATT_" } else { "pq_watt_" };
            outputs.push(sealed_output(change_prefix, &my_kyber, Some(&book.root(0)?), change_amount)?);
        }

        let mut tx = Transaction {
            tx_type,
            inputs: selected.iter().map(|u| u.input()).collect(),
            outputs,
            fee,
            wots_signature: None,
            public_key: String::new(),
            owners: vec![],
        };
        // 3. Une preuve par sous-adresse, sur le hash COMPLET (le nœud revérifie tout)
        let subs: Vec<u64> = selected.iter().map(|u| u.owned.sub).collect();
        book.sign(&mut tx, &subs, |pk| used_keys.contains(pk))?;
        Ok(tx)
    }).await.map_err(|e| format!("Erreur du thread CPU : {}", e))??;

    crate::submit_signed_tx(&tx_pq).await?; // MÉMOIRE IMMÉDIATE et envoi
    Ok("✅ Succès".to_string())
}

pub async fn send_data(
    recipient_kyber_hex: String, 
    sender_kyber_secret_hex: String,
    sender_kyber_public_hex: String,
    master_seed_hex: String,      
    data_type: String, 
    content: String,
    use_l2: bool
) -> Result<String, String> {
    
    send_data_internal(recipient_kyber_hex, sender_kyber_secret_hex, sender_kyber_public_hex, master_seed_hex, data_type, content, use_l2).await
}

// Le Moteur Public (Testable par Cargo !)
pub async fn send_data_internal(
    recipient_kyber_hex: String,
    sender_kyber_secret_hex: String,
    sender_kyber_public_hex: String,
    master_seed_hex: String,
    data_type: String,
    content: String,
    use_l2: bool
) -> Result<String, String> {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

    // Un message n'a pas de propriétaire (montant 0, jamais dépensé) : seule la clé Kyber sert.
    // "<kyber>.<R>" (bouton « Recevoir ») comme clé nue sont acceptées.
    let clean = recipient_kyber_hex.trim().replace("wattcoin:", "");
    if clean.starts_with("Wq") {
        return Err("❌ Erreur : L'adresse courte (Wq...) ne peut pas recevoir de données/fonds. Utilisez l'adresse de réception complète.".to_string());
    }
    let recipient_kyber = URL_SAFE_NO_PAD.decode(clean.split('.').next().unwrap_or(""))
        .map_err(|_| "Adresse WATT invalide".to_string())?;
    let my_kyber = URL_SAFE_NO_PAD.decode(&sender_kyber_public_hex).map_err(|_| "❌ Clé Kyber du wallet illisible.".to_string())?;

    let schedule = get_fee_schedule().await?;
    // Le message est chiffré puis mis en hex : on paie aussi son poids
    let per_kb = if use_l2 { schedule.l2_fee_per_kb_flames } else { schedule.l1_fee_per_kb_flames };
    let data_fee = ((data_type.len() + content.len()) as u64 * 2 / 1024 + 1) * per_kb;
    let scan = scan_my_utxos(&sender_kyber_secret_hex, &master_seed_hex).await?;

    // Sélection : de quoi payer les frais, dans la couche du message
    let mut selected: Vec<MyUtxo> = Vec::new();
    let mut collected = 0u64;
    let mut fee = calculate_fee(1, 1, 2, use_l2, &schedule) + data_fee;
    for u in scan.utxos.iter().filter(|u| u.is_l2 == use_l2) {
        if collected >= fee { break; }
        selected.push(u.clone());
        collected += u.amount;
        let owners = selected.iter().map(|s| s.owned.sub).collect::<std::collections::HashSet<_>>().len();
        fee = calculate_fee(selected.len(), owners, 2, use_l2, &schedule) + data_fee;
    }
    if collected < fee { return Err("❌ Fonds insuffisants pour payer les frais réseau.".to_string()); }

    let used_keys = scan.used_keys;
    let tx_pq = tokio::task::spawn_blocking(move || -> Result<Transaction, String> {
        let book = owner::OwnerBook::open(&master_seed_hex)?;
        let prefix = if use_l2 { "L2_WATT_" } else { "pq_watt_" };

        // 1. Le message : montant 0, jamais dépensable
        let mut otp = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut otp);
        let (kyber_capsule, aes_vault) = seal_for(&recipient_kyber, &format!("0|{}|{}:{}", hex::encode(otp), data_type, content))?;
        let mut outputs = vec![TransactionOutput {
            stealth_address: format!("{}{}", prefix, hex::encode(&otp[0..8])),
            kyber_capsule,
            aes_vault,
            amount: 0,
        }];

        // 2. La monnaie rendue, sur MA R_0 (l'engagement la cache)
        let change_amount = collected - fee;
        if change_amount > 0 {
            outputs.push(sealed_output(prefix, &my_kyber, Some(&book.root(0)?), change_amount)?);
        }

        let mut tx = Transaction {
            tx_type: TransactionType::Standard,
            inputs: selected.iter().map(|u| u.input()).collect(),
            outputs,
            fee,
            wots_signature: None,
            public_key: String::new(),
            owners: vec![],
        };
        // 3. Une preuve par sous-adresse, sur le hash COMPLET (le nœud revérifie tout)
        let subs: Vec<u64> = selected.iter().map(|u| u.owned.sub).collect();
        book.sign(&mut tx, &subs, |pk| used_keys.contains(pk))?;
        Ok(tx)
    }).await.map_err(|e| format!("Erreur du thread CPU : {}", e))??;

    crate::submit_signed_tx(&tx_pq).await?; // MÉMOIRE IMMÉDIATE et envoi
    Ok("✅ Succès".to_string())
}

pub async fn buy_lottery_ticket(
    sender_kyber_secret_hex: String,
    sender_kyber_public_hex: String,
    master_seed_hex: String,
    ticket_price_flames: u64
) -> Result<String, String> {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    let my_kyber = URL_SAFE_NO_PAD.decode(&sender_kyber_public_hex).map_err(|_| "❌ Clé Kyber du wallet illisible.".to_string())?;

    let schedule = get_fee_schedule().await?; // Tarif dynamique
    let scan = scan_my_utxos(&sender_kyber_secret_hex, &master_seed_hex).await?;

    // Sélection : UTXO L1 uniquement (le ticket se joue sur le L1)
    let mut selected: Vec<MyUtxo> = Vec::new();
    let mut collected = 0u64;
    let mut fee = calculate_fee(1, 1, 2, false, &schedule);
    for u in scan.utxos.iter().filter(|u| !u.is_l2) {
        if collected >= ticket_price_flames + fee { break; }
        selected.push(u.clone());
        collected += u.amount;
        let owners = selected.iter().map(|s| s.owned.sub).collect::<std::collections::HashSet<_>>().len();
        fee = calculate_fee(selected.len(), owners, 2, false, &schedule);
    }
    let required_total = ticket_price_flames + fee;
    if collected < required_total { return Err(format!("❌ Fonds insuffisants. Besoin : {} WATT", format_flames(required_total))); }

    let info_str = node_call("GET", "/info", None).await?;
    let info: serde_json::Value = serde_json::from_str(&info_str).map_err(|_| "Erreur INFO".to_string())?;
    let current_blocks = info["blocks"].as_u64().unwrap_or(0);
    let target_block = current_blocks + (10 - (current_blocks % 10));

    let used_keys = scan.used_keys;
    let tx_pq = tokio::task::spawn_blocking(move || -> Result<Transaction, String> {
        let book = owner::OwnerBook::open(&master_seed_hex)?;
        // Le gain est payé EN CLAIR à "JACKPOT_<joueur>" : le joueur doit être "<kyber>.<R_0>",
        // sinon le nœud refusera de laisser dépenser le jackpot (can_spend lit R en fin d'adresse).
        let player = book.mining_address(&sender_kyber_public_hex)?;

        // 1. Le ticket
        let mut ticket_capsule = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut ticket_capsule);
        let mut outputs = vec![TransactionOutput {
            stealth_address: "LOTTERY_RESERVE".to_string(),
            kyber_capsule: hex::encode(ticket_capsule),
            aes_vault: ticket_price_flames.to_string(),
            amount: ticket_price_flames,
        }];

        // 2. La monnaie rendue, sur MA R_0 (l'engagement la cache)
        let change_amount = collected - required_total;
        if change_amount > 0 {
            outputs.push(sealed_output("pq_watt_", &my_kyber, Some(&book.root(0)?), change_amount)?);
        }

        let mut tx = Transaction {
            tx_type: TransactionType::HTLCLottery { target_block, player_pubkey: player },
            inputs: selected.iter().map(|u| u.input()).collect(),
            outputs,
            fee,
            wots_signature: None,
            public_key: String::new(),
            owners: vec![],
        };
        // 3. Une preuve par sous-adresse, sur le hash COMPLET (le nœud revérifie tout)
        let subs: Vec<u64> = selected.iter().map(|u| u.owned.sub).collect();
        book.sign(&mut tx, &subs, |pk| used_keys.contains(pk))?;
        Ok(tx)
    }).await.map_err(|e| format!("Erreur du thread CPU : {}", e))??;

    crate::submit_signed_tx(&tx_pq).await?; // MÉMOIRE IMMÉDIATE et envoi
    Ok("✅ Ticket de loterie acheté !".to_string())
}

pub async fn refund_wattcoin_swap(hash: String, keys: WalletKeys) -> Result<String, String> {
    // 1. Le contrat dans l'historique du DEX : montant ET adresse du vendeur (le nœud exige celle-là)
    let res_str = get_all_transactions_cached().await?;
    let enriched: Vec<serde_json::Value> = serde_json::from_str(&res_str).map_err(|_| "Erreur JSON")?;

    let mut found: Option<SwapContract> = None;
    for item in enriched {
        if let Ok(tx) = serde_json::from_value::<Transaction>(item["transaction"].clone()) {
            if let TransactionType::DexSettlement { swaps, .. } = &tx.tx_type {
                if let Some(s) = swaps.iter().find(|s| s.htlc_hash == hash) { found = Some(s.clone()); }
            }
        }
        if found.is_some() { break; }
    }
    let swap = found.ok_or("❌ Contrat introuvable")?;
    if !is_my_watt_address(&keys, &swap.seller_watt_address) {
        return Err("❌ Ce contrat n'est pas le mien (vendeur différent).".into());
    }
    if !wattcoin_core::transaction::is_owner_address(&swap.seller_watt_address) {
        return Err("❌ Contrat sans racine de propriété : les WATT remboursés seraient indépensables.".into());
    }

    // 2. L'output de refund : en CLAIR vers le vendeur "<kyber>.<R_0>" (lisible par le Tribunal L1)
    let output = TransactionOutput {
        stealth_address: swap.seller_watt_address.clone(),
        kyber_capsule: format!("HTLC_REFUND_{}", hash),   // Le drapeau officiel unique
        aes_vault: swap.watt_amount_flames.to_string(),   // Montant en clair
        amount: swap.watt_amount_flames,
    };

    // 3. Signal gratuit (ni input, ni signature, ni frais) : le nœud vérifie tout (check_htlc_tx)
    let refund_tx = Transaction {
        tx_type: TransactionType::HTLCRefund { hash: hash.clone() },
        inputs: vec![],
        outputs: vec![output],
        fee: 0,
        wots_signature: None,
        public_key: hash, // On l'associe au contrat
        owners: vec![],
    };

    let tx_bytes = bincode::serialize(&refund_tx).map_err(|e| e.to_string())?;
    node_call("POST", "/send_tx", Some(tx_bytes)).await?;

    Ok("🔙 REMBOURSEMENT WATT ENVOYÉ AU RÉSEAU !".to_string())
}

// Cache des swaps PROPRE à chaque wallet (sinon les wallets du même PC s'effacent mutuellement)
fn get_active_swaps_cache_path() -> Result<PathBuf, String> {
    let mut path = get_swap_secrets_path()?;
    let name = CURRENT_WALLET.lock().unwrap().clone();
    path.set_file_name(format!("{}_active_swaps_cache.json", name));
    Ok(path)
}

// Permet au Watchtower de nettoyer son cache une fois le travail fini
pub fn remove_swap_from_cache(hash: &str) {
    if let Ok(path) = get_active_swaps_cache_path() {
        if let Ok(cached) = std::fs::read_to_string(&path) {
            if let Ok(mut parsed) = serde_json::from_str::<Vec<SwapContract>>(&cached) {
                parsed.retain(|s| s.htlc_hash != hash);
                let _ = std::fs::write(&path, serde_json::to_string(&parsed).unwrap_or_default());
            }
        }
    }
}

// Le Wallet garde sa propre mémoire des contrats !
pub async fn get_active_swaps(btc_address: String, watt_address: String) -> Result<Vec<SwapContract>, String> {
    let res_str = match node_call("GET", "/swaps", None).await {
        Ok(s) => s,
        Err(e) => {
            println!("❌ [DEBUG] Erreur /swaps : {}", e);
            "".to_string() // On retourne vide pour utiliser le cache
        }
    };

    let mut my_swaps = Vec::new();
    if !res_str.is_empty() {
        let all_swaps: Vec<SwapContract> = serde_json::from_str(&res_str).unwrap_or_default();
        my_swaps = all_swaps.into_iter()
            .filter(|s| s.buyer_btc_address == btc_address || s.seller_watt_address.split('.').next() == Some(watt_address.as_str()))
            .collect();
    }

    // ANTI-AMNÉSIE : On sauvegarde dans le VRAI dossier sécurisé de l'OS (pas /tmp/)
    let cache_path = get_active_swaps_cache_path().unwrap_or_else(|_| PathBuf::from("swaps.json"));

    let mut final_swaps = std::collections::HashMap::new();

    // 1. On charge la mémoire locale
    if let Ok(cached) = std::fs::read_to_string(&cache_path) {
        if let Ok(parsed) = serde_json::from_str::<Vec<SwapContract>>(&cached) {
            for s in parsed { final_swaps.insert(s.htlc_hash.clone(), s); }
        }
    }

    // 2. On fusionne avec les nouveautés du Nœud
    for s in my_swaps {
        final_swaps.insert(s.htlc_hash.clone(), s);
    }

    let merged_list: Vec<SwapContract> = final_swaps.into_values().collect();

    // 3. On sauvegarde la mémoire fusionnée
    if !merged_list.is_empty() {
        let _ = std::fs::write(&cache_path, serde_json::to_string(&merged_list).unwrap_or_default());
    }

    Ok(merged_list)
}

pub async fn claim_wattcoin_swap(secret: String, hash: String, amount_flames: u64, watt_address: String) -> Result<String, String> {
    // PAS DE KYBER/AES ICI ! Le Tribunal L1 doit pouvoir lire le montant exact.
    if !wattcoin_core::transaction::is_owner_address(&watt_address) {
        return Err("❌ Contrat sans racine de propriété : les WATT réclamés seraient indépensables.".into());
    }
    let claim_output = TransactionOutput {
        stealth_address: watt_address.clone(),   // L'adresse publique brute
        kyber_capsule: format!("HTLC_CLAIM_{}", hash), // Un marqueur propre
        aes_vault: amount_flames.to_string(),    // Le montant en texte clair !
        amount: amount_flames,
    };

    let secret_bytes = hex::decode(&secret).unwrap_or_default();
    let claim_tx = Transaction {
        tx_type: TransactionType::HTLCClaim { secret },
        inputs: vec![],
        outputs: vec![claim_output],
        fee: 0, // 0 frais 
        wots_signature: None,
        public_key: hex::encode(sha2::Sha256::digest(&secret_bytes)),
        owners: vec![],
    };

    let tx_bytes = bincode::serialize(&claim_tx).map_err(|e| e.to_string())?;
    node_call("POST", "/htlc/claim", Some(tx_bytes)).await?;
    Ok("✅ Claim envoyé au node.".to_string())
}


pub async fn check_watt_lock_exists(hash: String) -> Result<bool, String> {
    let res_str = node_call("GET", &format!("/htlc/lock/exists/{}", hash), None).await
        .unwrap_or_else(|_| r#"{"exists": false}"#.to_string());
    let json: serde_json::Value = serde_json::from_str(&res_str).unwrap_or_default();
    let exists = json["exists"].as_bool().unwrap_or(false);
    Ok(exists)
}

// État d'un HTLC WATT lu sur la chaîne (le nœud est la source de vérité)
pub struct HtlcStatus {
    pub locked: bool,       // verrou WATT valide
    pub lock_timeout: u64,
    pub settled: bool,      // claimé OU remboursé
    pub refunded: bool,     // remboursé au vendeur
    pub height: u64,
}

pub async fn get_htlc_status(hash: &str) -> Result<HtlcStatus, String> {
    let res_str = node_call("GET", &format!("/htlc/status/{}", hash), None).await?;
    let json: serde_json::Value = serde_json::from_str(&res_str).map_err(|_| "Réponse /htlc/status illisible")?;
    if json.get("height").is_none() { return Err("Nœud sans route /htlc/status".into()); }
    Ok(HtlcStatus {
        locked: json["locked"].as_bool().unwrap_or(false),
        lock_timeout: json["lock_timeout"].as_u64().unwrap_or(0),
        settled: json["settled"].as_bool().unwrap_or(false),
        refunded: json["refunded"].as_bool().unwrap_or(false),
        height: json["height"].as_u64().unwrap_or(0),
    })
}

// Vrai si les BTC du HTLC ont été dépensés (claim vendeur OU refund acheteur), transaction confirmée
pub async fn is_btc_htlc_spent(swap: &SwapContract) -> Result<bool, String> {
    let script = build_htlc_script(swap)?;
    let addr = bitcoin::Address::p2wsh(&script, bitcoin::Network::Testnet).to_string();
    let res_str = node_call("GET", &format!("/btc/txs?address={}", addr), None).await?;
    let txs: Vec<serde_json::Value> = serde_json::from_str(&res_str).unwrap_or_default();
    Ok(txs.iter().any(|tx| {
        tx["status"]["confirmed"].as_bool().unwrap_or(false)
            && tx["vin"].as_array().map_or(false, |vin| {
                vin.iter().any(|i| i["prevout"]["scriptpubkey_address"].as_str() == Some(addr.as_str()))
            })
    }))
}

// Hauteur actuelle de la chaîne Bitcoin (0 = inconnue)
pub async fn get_btc_tip_height() -> u64 {
    match node_call("GET", "/btc/tip", None).await {
        Ok(s) => serde_json::from_str::<serde_json::Value>(&s).ok()
            .and_then(|j| j["height"].as_u64()).unwrap_or(0),
        Err(_) => 0,
    }
}

pub async fn get_btc_deposit(swap: &SwapContract) -> Result<BtcDeposit, String> {
    let script = build_htlc_script(swap)?;
    let addr = bitcoin::Address::p2wsh(&script, bitcoin::Network::Testnet).to_string();
    let res_str = node_call("GET", &format!("/btc/utxos?address={}", addr), None).await?;
    let utxos: Vec<serde_json::Value> = serde_json::from_str(&res_str).unwrap_or_default();
    if utxos.is_empty() { return Ok(BtcDeposit::Absent); }
    // claim et refund dépensent utxos[0] : c'est SON montant et SON délai CSV qui comptent
    let value = utxos[0]["value"].as_u64().unwrap_or(0);
    if value < swap.btc_amount_sats { return Ok(BtcDeposit::Underfunded { got: value }); }
    match utxos[0]["status"]["block_height"].as_u64() {
        Some(h) => Ok(BtcDeposit::Confirmed { refund_height: h + HLTC_LOCK_BTC_TIME as u64 }),
        None => Ok(BtcDeposit::Pending),
    }
}

pub async fn cancel_order(order_id: String) -> Result<String, String> {
    // On récupère le jeton d'annulation secret associé à cet ID
    let cache = load_cache();
    let token_to_send = cache.my_order_secrets.get(&order_id).cloned().unwrap_or(order_id.clone());
    
    node_call("DELETE", &format!("/order/{}", token_to_send), None).await?;
    Ok("Ordre annulé avec succès".to_string())
}


pub fn delete_wallet(name: &str) -> Result<String, String> {
    if let Some(mut path) = crate::get_base_dir() {
        path.push("wattcoin_wallet");
        
        let vault_path = path.join(format!("{}.vault", name));
        let spends_path = path.join(format!("{}.spends", name));
        let lattice_path = path.join(format!("{}.lattice", name));
        let cache_path = path.join(format!("{}.cache", name));
        let chain_path = path.join(format!("{}_chain.json", name));
        let swap_path = path.join(format!("{}_swap_secrets.json", name));
        let db_path = path.join(format!("{}.db", name)); // SLED DB
        
        if vault_path.exists() { let _ = std::fs::remove_file(vault_path); }
        if spends_path.exists() { let _ = std::fs::remove_file(spends_path); }
        if lattice_path.exists() { let _ = std::fs::remove_file(lattice_path); }
        if cache_path.exists() { let _ = std::fs::remove_file(cache_path); }
        if chain_path.exists() { let _ = std::fs::remove_file(chain_path); }
        if swap_path.exists() { let _ = std::fs::remove_file(swap_path); }
        // Sled génère un dossier, on supprime donc tout le dossier et son contenu :
        close_wallet_db(); // on relâche la base avant de supprimer son dossier
        if db_path.exists() { let _ = std::fs::remove_dir_all(db_path); }
        
        Ok(format!("Le portefeuille '{}' a été supprimé.", name))
    } else {
        Err("Impossible d'accéder au dossier système.".to_string())
    }
}


pub fn save_miner_script(os: String, address: String) -> Result<String, String> {
    let home = if cfg!(windows) { std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".to_string()) } else { std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string()) };
    let base_dir = std::path::PathBuf::from(&home);
    
    let mut target_dir = base_dir.join("Downloads");
    if !target_dir.exists() { target_dir = base_dir.join("Téléchargements"); }
    if !target_dir.exists() { target_dir = base_dir.join("Desktop"); }
    if !target_dir.exists() { target_dir = base_dir.join("Bureau"); }
    if !target_dir.exists() { target_dir = base_dir; }

    let filename = if os == "linux" { "start_miner.sh" } else { "start_miner.bat" };
    let file_path = target_dir.join(filename);
    let short_addr = if address.len() > 15 { &address[0..15] } else { &address };

    let content = if os == "linux" {
        format!("#!/bin/bash\n\n# Lancement du Nœud Wattcoin\necho \"🔥 Démarrage du Nœud pour {}...\"\n./wattcoin_core 8000 {} wattcoinnetwork.io:8000 --live\n", short_addr, address)
    } else {
        format!("@echo off\n:: Lancement du Nœud Wattcoin\necho 🔥 Demarrage du Noeud pour {}...\nwattcoin_core.exe 8000 {} wattcoinnetwork.io:8000 --live\npause\n", short_addr, address)
    };

    std::fs::write(&file_path, content).map_err(|e| format!("Erreur d'écriture : {}", e))?;

    #[cfg(target_family = "unix")]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(mut perms) = std::fs::metadata(&file_path).map(|m| m.permissions()) {
            perms.set_mode(0o755);
            let _ = std::fs::set_permissions(&file_path, perms);
        }
    }

    Ok(format!("Script généré avec succès dans :\n{}", file_path.display()))
}


pub async fn get_btc_balance(master_seed_hex: String, btc_address: Option<String>) -> Result<u64, String> { // en sats
    use bitcoin::bip32::{Xpriv, DerivationPath};
    use bitcoin::{Network, Address, PrivateKey};
    use bitcoin::secp256k1::Secp256k1;

    let address = btc_address.unwrap_or_else(|| {
        let seed = hex::decode(&master_seed_hex).unwrap_or_default();
        let secp = Secp256k1::new();
        let root = Xpriv::new_master(Network::Testnet, &seed).expect("Seed invalide");
        let path = DerivationPath::from_str("m/84'/1'/0'/0/0").expect("Path invalide");
        let child = root.derive_priv(&secp, &path).expect("Dérivation échouée");
        let privkey = PrivateKey::new(child.private_key, Network::Testnet);
        let pubkey = privkey.public_key(&secp);
        let compressed = bitcoin::CompressedPublicKey::try_from(pubkey).unwrap();
        Address::p2wpkh(&compressed, Network::Testnet).to_string()
    });

    let res_str = node_call("GET", &format!("/btc/balance?address={}", address), None).await?;

    let json: serde_json::Value = serde_json::from_str(&res_str).map_err(|e| e.to_string())?;
    Ok(json["sats"].as_u64().unwrap_or(0))
}

pub async fn get_btc_history(btc_address: &str) -> Result<Vec<HistoryItem>, String> {
    let res_str = node_call("GET", &format!("/btc/txs?address={}", btc_address), None).await?;
    let txs: Vec<serde_json::Value> = serde_json::from_str(&res_str).unwrap_or_default();
    
    let mut history = Vec::new();
    
    for tx in txs {
        let txid = tx["txid"].as_str().unwrap_or_default().to_string();
        let status = tx["status"].clone();
        let confirmed = status["confirmed"].as_bool().unwrap_or(false);
        // Si la TX n'est pas encore minée, on prend l'heure actuelle pour la mettre tout en haut
        let timestamp = status["block_time"].as_i64().unwrap_or_else(|| chrono::Utc::now().timestamp());
        
        let date_str = if confirmed {
            use chrono::{DateTime, Utc, Local};
            let dt: DateTime<Utc> = DateTime::from_timestamp(timestamp, 0).unwrap_or_default();
            dt.with_timezone(&Local).format("%d/%m/%Y %H:%M").to_string()
        } else {
            "En attente (Mempool)".to_string()
        };

        // Calcul du solde entrant (Ce qu'on dépense)
        let mut total_in = 0i64;
        if let Some(vin) = tx["vin"].as_array() {
            for input in vin {
                if let Some(prevout) = input.get("prevout") {
                    if prevout["scriptpubkey_address"].as_str() == Some(btc_address) {
                        total_in += prevout["value"].as_i64().unwrap_or(0);
                    }
                }
            }
        }

        // Calcul du solde sortant (Ce qu'on reçoit)
        let mut total_out = 0i64;
        if let Some(vout) = tx["vout"].as_array() {
            for output in vout {
                if output["scriptpubkey_address"].as_str() == Some(btc_address) {
                    total_out += output["value"].as_i64().unwrap_or(0);
                }
            }
        }

        let diff = total_out - total_in;
        if diff == 0 { continue; } // Cette transaction ne nous concerne pas financièrement
        
        let (tx_type, amount_sats) = if diff > 0 {
            ("receive".to_string(), diff as u64)
        } else {
            ("send".to_string(), (-diff) as u64)
        };
        
        let display_status = if confirmed { "Confirmé" } else { "En attente" };
        let prefix = if diff > 0 { "Reçu" } else { "Envoyé" };

        history.push(HistoryItem {
            id: format!("{}...", &txid[0..15]),
            tx_type,
            amount: amount_sats,
            coin: "BTC".to_string(),
            date: date_str,
            status: format!("{} ({})", prefix, display_status),
            layer: "BTC".to_string(), // onglet BTC
            raw_timestamp: timestamp,
        });
    }
    
    Ok(history)
}

fn build_htlc_script(swap: &SwapContract) -> Result<bitcoin::ScriptBuf, String> {
    use bitcoin::blockdata::script::Builder;
    use bitcoin::opcodes::all::*;
    let buyer_pk = bitcoin::PublicKey::from_str(&swap.buyer_btc_pubkey).map_err(|_| "Buyer PK invalide")?;
    let seller_pk = bitcoin::PublicKey::from_str(&swap.seller_btc_pubkey).map_err(|_| "Seller PK invalide")?;
    let hash_bytes = hex::decode(&swap.htlc_hash).map_err(|_| "Hash invalide")?;
    let push_hash = <&bitcoin::script::PushBytes>::try_from(hash_bytes.as_slice()).map_err(|_| "PushBytes")?;
    Ok(Builder::new()
        .push_opcode(OP_IF)
            .push_opcode(OP_SHA256).push_slice(push_hash).push_opcode(OP_EQUALVERIFY)
            .push_key(&seller_pk).push_opcode(OP_CHECKSIG)
        .push_opcode(OP_ELSE)
            .push_int(HLTC_LOCK_BTC_TIME).push_opcode(OP_CSV).push_opcode(OP_DROP)
            .push_key(&buyer_pk).push_opcode(OP_CHECKSIG)
        .push_opcode(OP_ENDIF)
        .into_script())
}

// Tarif BTC en sat/vB lu au nœud, +25 % de marge, borné : plancher 2, plafond 200. Secours : 3 si le nœud ne répond pas.
// (1 sat/vB = minimum de relais : la TX passe en mempool mais peut y rester des heures si le réseau est chargé)
async fn get_btc_fee_rate() -> u64 {
    let rate = match node_call("GET", "/btc/fees", None).await {
        Ok(s) => serde_json::from_str::<serde_json::Value>(&s).ok()
            .and_then(|j| j["sat_per_vb"].as_f64()).unwrap_or(0.0),
        Err(_) => 0.0,
    };
    if rate <= 0.0 { return 3; }
    ((rate * 1.25).ceil() as u64).clamp(2, 200)
}

pub async fn send_btc_to_htlc(
    swap: SwapContract,
    master_seed_hex: String
) -> Result<String, String> {
    use bitcoin::{Network, Address};

    let witness_script = build_htlc_script(&swap)?;

    let htlc_addr = Address::p2wsh(&witness_script, Network::Testnet).to_string();
    // Le contrat contient EXACTEMENT le prix, en sats : aucun aller-retour par un flottant
    let tx_result = send_btc_direct(htlc_addr, swap.btc_amount_sats, master_seed_hex).await?;

    let payload = serde_json::json!({
        "htlc_address": swap.htlc_hash,
        "amount_sats": swap.btc_amount_sats,
    });
    let _ = node_call("POST", "/btc/send/to_htlc", Some(serde_json::to_string(&payload).unwrap().into_bytes())).await;

    Ok(tx_result)
}

pub async fn auto_claim_btc_swap(
    swap: SwapContract,
    secret: String,
    master_seed_hex: String
) -> Result<String, String> {
    use bitcoin::{Network, Address, Amount, OutPoint, Sequence, TxIn, TxOut, Witness, Txid};
    use bitcoin::transaction::{Transaction as BtcTransaction, Version};
    use bitcoin::absolute::LockTime;
    use bitcoin::sighash::{SighashCache, EcdsaSighashType};
    use std::str::FromStr;
    use bitcoin::bip32::{Xpriv, DerivationPath};
    use bitcoin::secp256k1::Secp256k1;

    let seed = hex::decode(&master_seed_hex).map_err(|_| "Seed invalide")?;
    let secp = Secp256k1::new();
    let root = Xpriv::new_master(Network::Testnet, &seed).unwrap();
    let path = DerivationPath::from_str("m/84'/1'/0'/0/0").unwrap();
    let child = root.derive_priv(&secp, &path).unwrap();
    let privkey = bitcoin::PrivateKey::new(child.private_key, Network::Testnet);
    let pubkey = privkey.public_key(&secp);
    let compressed_pubkey = bitcoin::CompressedPublicKey::try_from(pubkey).unwrap();
    let my_address = Address::p2wpkh(&compressed_pubkey, Network::Testnet).to_string();
    let my_addr_obj = Address::from_str(&my_address).unwrap().require_network(Network::Testnet).unwrap();

    let witness_script = build_htlc_script(&swap)?;

    let htlc_addr = Address::p2wsh(&witness_script, Network::Testnet).to_string();
    let utxos_str = node_call("GET", &format!("/btc/utxos?address={}", htlc_addr), None).await?;
    let utxos: Vec<EsploraUtxo> = serde_json::from_str(&utxos_str).map_err(|_| "Erreur parsing UTXOs HTLC")?;

    if utxos.is_empty() {
        return Err("⏳ En attente de la confirmation des BTC sur le réseau...".to_string());
    }

    let utxo = &utxos[0]; 
    let txid = Txid::from_str(&utxo.txid).unwrap();
    let value = utxo.value;
    let fee_sats = get_btc_fee_rate().await * HTLC_SPEND_VBYTES;
    
    if value <= fee_sats + 546 { // la sortie doit rester au-dessus de la limite anti-poussière
        return Err(format!("❌ Montant HTLC ({} sats) trop faible pour payer les frais ({} sats).", value, fee_sats));
    }

    let txin = TxIn {
        previous_output: OutPoint { txid, vout: utxo.vout },
        script_sig: bitcoin::ScriptBuf::new(),
        sequence: Sequence::MAX, 
        witness: Witness::new(),
    };

    let txout = TxOut {
        value: Amount::from_sat(value - fee_sats),
        script_pubkey: my_addr_obj.script_pubkey(),
    };

    let mut tx = BtcTransaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![txin],
        output: vec![txout],
    };

    let mut sighash_cache = SighashCache::new(&mut tx);
    let sighash = sighash_cache.p2wsh_signature_hash(
        0,
        &witness_script,
        Amount::from_sat(value),
        EcdsaSighashType::All,
    ).unwrap();

    let msg = bitcoin::secp256k1::Message::from_digest_slice(sighash.as_ref()).unwrap();
    let sig = secp.sign_ecdsa(&msg, &privkey.inner);

    let mut sig_with_hashtype = sig.serialize_der().to_vec();
    sig_with_hashtype.push(EcdsaSighashType::All as u8);

    let secret_bytes = hex::decode(&secret).map_err(|_| "Secret invalide")?;

    let mut witness = Witness::new();
    witness.push(sig_with_hashtype);          
    witness.push(secret_bytes);               
    witness.push(vec![1]);                    
    witness.push(witness_script.into_bytes());

    *sighash_cache.witness_mut(0).unwrap() = witness;

    // Broadcast via le proxy Tor
    let raw_tx_hex = bitcoin::consensus::encode::serialize_hex(&tx);
    let payload = serde_json::json!({ "raw_tx": raw_tx_hex });

    match node_call("POST", "/btc/broadcast", Some(serde_json::to_string(&payload).unwrap().into_bytes())).await {
        Ok(resp) => {
            // MIXNET : On "épluche" le double encodage JSON !
            let mut json: serde_json::Value = serde_json::from_str(&resp).unwrap_or_default();
            
            if let Some(inner_str) = json.as_str() {
                if let Ok(parsed) = serde_json::from_str(inner_str) {
                    json = parsed;
                }
            }

            if json["success"].as_bool().unwrap_or(false) {
                Ok(format!("📡 CLAIM BTC DIFFUSÉ (en attente de confirmation) ! TXID : {}...", json["txid"].as_str().unwrap_or("").get(0..10).unwrap_or("?")))
            } else {
                Err(format!("❌ Erreur Nœud : {}", json["error"].as_str().unwrap_or("Rejeté")))
            }
        },
        Err(e) => Err(e),
    }
}

pub async fn refund_btc_swap(
    swap: &SwapContract, 
    master_seed_hex: String
) -> Result<String, String> {
    use bitcoin::{Network, Address, Amount, OutPoint, Sequence, TxIn, TxOut, Witness, Txid};
    use bitcoin::transaction::{Transaction as BtcTransaction, Version};
    use bitcoin::absolute::LockTime;
    use bitcoin::sighash::{SighashCache, EcdsaSighashType};
    use std::str::FromStr;
    use bitcoin::bip32::{Xpriv, DerivationPath};
    use bitcoin::secp256k1::Secp256k1;

    let seed = hex::decode(&master_seed_hex).map_err(|_| "Seed invalide")?;
    let secp = Secp256k1::new();
    let root = Xpriv::new_master(Network::Testnet, &seed).unwrap();
    let path = DerivationPath::from_str("m/84'/1'/0'/0/0").unwrap();
    let child = root.derive_priv(&secp, &path).unwrap();
    let privkey = bitcoin::PrivateKey::new(child.private_key, Network::Testnet);
    let pubkey = privkey.public_key(&secp);
    let compressed_pubkey = bitcoin::CompressedPublicKey::try_from(pubkey).unwrap();
    let my_address = Address::p2wpkh(&compressed_pubkey, Network::Testnet).to_string();
    let my_addr_obj = Address::from_str(&my_address).unwrap().require_network(Network::Testnet).unwrap();

    let witness_script = build_htlc_script(swap)?;

    let htlc_addr = Address::p2wsh(&witness_script, Network::Testnet).to_string();
    let utxos_str = node_call("GET", &format!("/btc/utxos?address={}", htlc_addr), None).await?;
    let utxos: Vec<EsploraUtxo> = serde_json::from_str(&utxos_str).map_err(|_| "Erreur parsing UTXOs HTLC")?;

    if utxos.is_empty() {
        return Err("❌ Aucun fond BTC à rembourser (déjà réclamé ou non financé).".to_string());
    }

    let utxo = &utxos[0]; 
    let txid = Txid::from_str(&utxo.txid).unwrap();
    let value = utxo.value;
    let fee_sats = get_btc_fee_rate().await * HTLC_SPEND_VBYTES;
    
    if value <= fee_sats + 546 { // la sortie doit rester au-dessus de la limite anti-poussière
        return Err(format!("❌ Montant HTLC ({} sats) trop faible pour payer les frais ({} sats).", value, fee_sats));
    }

    let txin = TxIn {
        previous_output: OutPoint { txid, vout: utxo.vout },
        script_sig: bitcoin::ScriptBuf::new(),
        // OP_CSV : la séquence porte le délai relatif (en blocs BTC)
        sequence: Sequence::from_height(HLTC_LOCK_BTC_TIME as u16),
        witness: Witness::new(),
    };

    let txout = TxOut {
        value: Amount::from_sat(value - fee_sats),
        script_pubkey: my_addr_obj.script_pubkey(),
    };

    let mut tx = BtcTransaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![txin],
        output: vec![txout],
    };

    let mut sighash_cache = SighashCache::new(&mut tx);
    let sighash = sighash_cache.p2wsh_signature_hash(
        0,
        &witness_script,
        Amount::from_sat(value),
        EcdsaSighashType::All,
    ).unwrap();

    let msg = bitcoin::secp256k1::Message::from_digest_slice(sighash.as_ref()).unwrap();
    let sig = secp.sign_ecdsa(&msg, &privkey.inner);

    let mut sig_with_hashtype = sig.serialize_der().to_vec();
    sig_with_hashtype.push(EcdsaSighashType::All as u8);

    let mut witness = Witness::new();
    witness.push(sig_with_hashtype); // Signature de l'acheteur
    witness.push(vec![]);            // Un vecteur vide (OP_0) force le contrat à prendre la branche OP_ELSE (Refund)
    witness.push(witness_script.into_bytes());

    *sighash_cache.witness_mut(0).unwrap() = witness;

    // Broadcast via le proxy Tor
    let raw_tx_hex = bitcoin::consensus::encode::serialize_hex(&tx);
    let payload = serde_json::json!({ "raw_tx": raw_tx_hex });

    match node_call("POST", "/btc/broadcast", Some(serde_json::to_string(&payload).unwrap().into_bytes())).await {
        Ok(resp) => {
            let mut json: serde_json::Value = serde_json::from_str(&resp).unwrap_or_default();
            if let Some(inner_str) = json.as_str() {
                if let Ok(parsed) = serde_json::from_str(inner_str) {
                    json = parsed;
                }
            }

            if json["success"].as_bool().unwrap_or(false) {
                Ok(format!("📡 REFUND BTC DIFFUSÉ (en attente de confirmation) ! TXID : {}...", json["txid"].as_str().unwrap_or("").get(0..10).unwrap_or("?")))
            } else {
                let err = json["error"].as_str().unwrap_or("Rejeté");
                if err.contains("non-BIP68-final") {
                    Err(format!("⏳ Délai BTC pas encore écoulé : le dépôt doit avoir {} confirmation(s). Réessaie après le prochain bloc BTC.", HLTC_LOCK_BTC_TIME))
                } else {
                    Err(format!("❌ Erreur Nœud BTC : {}", err))
                }
            }
        },
        Err(e) => Err(e),
    }
}

pub async fn send_btc_direct(
    recipient_address: String, 
    amount_sats: u64,
    master_seed_hex: String // On a besoin de la seed pour signer !
) -> Result<String, String> {
    
    use bitcoin::{Network, Address, Amount, OutPoint, Sequence, TxIn, TxOut, Witness, Txid};
    use bitcoin::transaction::{Transaction as BtcTransaction, Version};
    use bitcoin::absolute::LockTime;
    use bitcoin::sighash::{SighashCache, EcdsaSighashType};
    use std::str::FromStr;
	
    let fee_rate = get_btc_fee_rate().await;
    // Taille P2WPKH : 11 vB fixes + 68 vB par input + 31 vB par output (destinataire + monnaie)
    let fee_for = |n_inputs: u64| fee_rate * (11 + 68 * n_inputs + 31 * 2);
    let mut fee_sats = fee_for(1);

    // 1. DÉRIVATION DES CLÉS
    let seed = hex::decode(&master_seed_hex).map_err(|_| "Seed invalide")?;
    let secp = bitcoin::secp256k1::Secp256k1::new();
    let root = bitcoin::bip32::Xpriv::new_master(Network::Testnet, &seed).unwrap();
    let path = bitcoin::bip32::DerivationPath::from_str("m/84'/1'/0'/0/0").unwrap();
    let child = root.derive_priv(&secp, &path).unwrap();
    let privkey = bitcoin::PrivateKey::new(child.private_key, Network::Testnet);
    let pubkey = privkey.public_key(&secp);
    let compressed_pubkey = bitcoin::CompressedPublicKey::try_from(pubkey).unwrap();
    let my_address = Address::p2wpkh(&compressed_pubkey, Network::Testnet).to_string();
    
    let my_addr_obj = Address::from_str(&my_address).unwrap().require_network(Network::Testnet).unwrap();
    let my_script_pubkey = my_addr_obj.script_pubkey();

    // 2. RÉCUPÉRATION DES UTXOs (Via notre Nœud Proxy Tor)
    let utxos_str = node_call("GET", &format!("/btc/utxos?address={}", my_address), None).await?;
    let utxos: Vec<EsploraUtxo> = serde_json::from_str(&utxos_str).map_err(|_| "Erreur parsing UTXOs")?;

    let mut selected_utxos = Vec::new();
    let mut total_in = 0u64;
    for utxo in utxos {
        total_in += utxo.value; // On lit la valeur AVANT de déplacer l'objet
        selected_utxos.push(utxo); // Le "move" se fait ici en toute sécurité
        fee_sats = fee_for(selected_utxos.len() as u64); // chaque input ajouté alourdit la TX
        if total_in >= amount_sats + fee_sats { break; }
    }

    if total_in < amount_sats + fee_sats {
        return Err("❌ Fonds BTC insuffisants.".to_string());
    }

    // 3. CONSTRUCTION DE LA TRANSACTION
    let mut txin = Vec::new();
    let mut prevouts = Vec::new();

    for utxo in &selected_utxos {
        let txid = Txid::from_str(&utxo.txid).unwrap();
        txin.push(TxIn {
            previous_output: OutPoint { txid, vout: utxo.vout },
            script_sig: bitcoin::ScriptBuf::new(), // Vide car SegWit
            sequence: Sequence::MAX,
            witness: Witness::new(),
        });
        prevouts.push(TxOut {
            value: Amount::from_sat(utxo.value),
            script_pubkey: my_script_pubkey.clone(),
        });
    }

    let dest_addr = Address::from_str(&recipient_address)
        .map_err(|_| "❌ Adresse BTC invalide")?
        .require_network(Network::Testnet)
        .map_err(|_| "❌ Adresse non compatible Testnet")?;

    let mut txout = vec![
        TxOut {
            value: Amount::from_sat(amount_sats),
            script_pubkey: dest_addr.script_pubkey(),
        }
    ];

    let change = total_in - amount_sats - fee_sats;
    if change > 546 { // Limite anti-poussière (dust limit)
        txout.push(TxOut {
            value: Amount::from_sat(change),
            script_pubkey: my_script_pubkey.clone(),
        });
    }

    let mut tx = BtcTransaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: txin,
        output: txout,
    };

    // 4. SIGNATURE SEGWIT (P2WPKH)
    let mut sighash_cache = SighashCache::new(&mut tx);
    for (i, _) in selected_utxos.iter().enumerate() {
        let prevout = &prevouts[i];
        let sighash = sighash_cache.p2wpkh_signature_hash(
            i,
            &prevout.script_pubkey,
            prevout.value,
            EcdsaSighashType::All,
        ).unwrap();

        let msg = bitcoin::secp256k1::Message::from_digest_slice(sighash.as_ref()).unwrap();
        let sig = secp.sign_ecdsa(&msg, &privkey.inner);
        
        let mut sig_with_hashtype = sig.serialize_der().to_vec();
        sig_with_hashtype.push(EcdsaSighashType::All as u8);

        let mut witness = Witness::new();
        witness.push(sig_with_hashtype);
        witness.push(pubkey.to_bytes());
        
        *sighash_cache.witness_mut(i).unwrap() = witness;
    }

    // 5. ENVOI AU NŒUD POUR DIFFUSION
    let raw_tx_hex = bitcoin::consensus::encode::serialize_hex(&tx);
    
    let payload = serde_json::json!({ "raw_tx": raw_tx_hex });
    match node_call("POST", "/btc/broadcast", Some(serde_json::to_string(&payload).unwrap().into_bytes())).await {
        Ok(resp) => {
            // MIXNET : On "épluche" le double encodage JSON !
            let mut json: serde_json::Value = serde_json::from_str(&resp).unwrap_or_default();
            
            // Si la réponse est une chaîne de caractères (String), on la re-parse en objet JSON
            if let Some(inner_str) = json.as_str() {
                if let Ok(parsed) = serde_json::from_str(inner_str) {
                    json = parsed;
                }
            }

            if json["success"].as_bool().unwrap_or(false) {
                Ok(format!("✅ BTC envoyés ! TXID : {}...", &json["txid"].as_str().unwrap_or("")[0..10]))
            } else {
                Err(format!("❌ Erreur Nœud : {}", json["error"].as_str().unwrap_or("Rejeté")))
            }
        },
        Err(e) => Err(e),
    }
}


pub async fn get_revealed_secret(htlc_hash: String) -> Result<String, String> {
    let res_str = node_call("GET", &format!("/htlc/secret/{}", htlc_hash), None).await
        .unwrap_or_else(|_| r#"{"success":false}"#.to_string());
    let json: serde_json::Value = serde_json::from_str(&res_str).unwrap_or_default();
    if json["success"].as_bool().unwrap_or(false) {
        Ok(json["secret"].as_str().unwrap_or_default().to_string())
    } else {
        Err(json["message"].as_str().unwrap_or("Secret pas encore révélé par Alice").to_string())
    }
}

pub fn get_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

pub async fn stake_l2(
    l2_name: String,
    amount_flames: u64,
    sender_kyber_secret_hex: String,
    sender_kyber_public_hex: String,
    sequencer_pubkey_hex: String,
    master_seed_hex: String,
) -> Result<String, String> {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    let l2_name = l2_name.trim().to_uppercase(); // nom canonique : le consensus refuse "wns"
    let my_kyber = URL_SAFE_NO_PAD.decode(&sender_kyber_public_hex).map_err(|_| "❌ Clé Kyber du wallet illisible.".to_string())?;

    let schedule = get_fee_schedule().await?;
    let scan = scan_my_utxos(&sender_kyber_secret_hex, &master_seed_hex).await?;

    // Sélection : UTXO L1 uniquement (la caution est verrouillée sur le L1)
    let mut selected: Vec<MyUtxo> = Vec::new();
    let mut collected = 0u64;
    let mut fee = calculate_fee(1, 1, 2, false, &schedule);
    for u in scan.utxos.iter().filter(|u| !u.is_l2) {
        if collected >= amount_flames + fee { break; }
        selected.push(u.clone());
        collected += u.amount;
        let owners = selected.iter().map(|s| s.owned.sub).collect::<std::collections::HashSet<_>>().len();
        fee = calculate_fee(selected.len(), owners, 2, false, &schedule);
    }
    let required_total = amount_flames + fee;
    if collected < required_total { return Err("❌ Fonds insuffisants pour Staker sur le L1.".to_string()); }

    let used_keys = scan.used_keys;
    let l2_name_tx = l2_name.clone();
    let tx_pq = tokio::task::spawn_blocking(move || -> Result<Transaction, String> {
        let book = owner::OwnerBook::open(&master_seed_hex)?;

        // 1. La caution désigne SA clé de retrait (seule cette seed pourra l'unstake)
        let mut nonce = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut nonce);
        let nonce_hex = hex::encode(nonce);
        let mut unstake_seed = [0u8; 32];
        unstake_seed.copy_from_slice(&hex::decode(&master_seed_hex).unwrap_or_default()[0..32]);
        let unstake_pk = derive_unstake_keypair(&unstake_seed, &l2_name_tx, &nonce_hex).public_key().to_vec();

        let mut outputs = vec![TransactionOutput {
            stealth_address: format!("L2_STAKE_{}", hex::encode(&unstake_pk)),
            kyber_capsule: format!("L2_STAKE_LOCK_{}", nonce_hex),
            aes_vault: amount_flames.to_string(),
            amount: amount_flames,
        }];

        // 2. La monnaie rendue, sur MA R_0 (l'engagement la cache)
        let change_amount = collected - required_total;
        if change_amount > 0 {
            outputs.push(sealed_output("pq_watt_", &my_kyber, Some(&book.root(0)?), change_amount)?);
        }

        let mut tx = Transaction {
            tx_type: TransactionType::L2Stake { l2_name: l2_name_tx.clone(), sequencer_pubkey: sequencer_pubkey_hex },
            inputs: selected.iter().map(|u| u.input()).collect(),
            outputs,
            fee,
            wots_signature: None,
            public_key: String::new(),
            owners: vec![],
        };
        // 3. Une preuve par sous-adresse, sur le hash COMPLET (le nœud revérifie tout)
        let subs: Vec<u64> = selected.iter().map(|u| u.owned.sub).collect();
        book.sign(&mut tx, &subs, |pk| used_keys.contains(pk))?;
        Ok(tx)
    }).await.map_err(|e| format!("Erreur du thread CPU : {}", e))??;

    crate::submit_signed_tx(&tx_pq).await?; // MÉMOIRE IMMÉDIATE et envoi
    Ok(format!("🎉 Caution verrouillée avec succès ! La L2 '{}' est prête à être ancrée.", l2_name))
}

// Clé WOTS+ de RETRAIT d'une caution : seed + nom du L2 + nonce de la caution
// Une clé par caution → stake / unstake / restake à l'infini, et tout se recalcule depuis la seed
fn derive_unstake_keypair(seed: &[u8; 32], l2_name: &str, nonce_hex: &str) -> wots::OneTimeKey {
    let mut h = sha2::Sha256::new();
    h.update(seed);
    h.update(b"L2_UNSTAKE");
    h.update(l2_name.as_bytes());
    h.update(nonce_hex.as_bytes());
    let sub_seed: [u8; 32] = h.finalize().into();
    wots::OneTimeKey::generate(&sub_seed, 0) // sign() la CONSOMME : une seule signature possible
}

pub async fn unstake_l2(
    l2_name: String,
    sender_kyber_secret_hex: String,
    sender_kyber_public_hex: String,
    master_seed_hex: String,
) -> Result<String, String> {
    let l2_name = l2_name.trim().to_uppercase(); // nom canonique
    let schedule = get_fee_schedule().await?;
    let fee = calculate_dynamic_fee(1, 1, false, &schedule);

    let res_str = get_all_transactions_cached().await?;
    let enriched: Vec<serde_json::Value> = serde_json::from_str(&res_str).map_err(|_| "Erreur JSON".to_string())?;

    let mut cache = load_cache();
    let mut cache_updated = false;
    crate::update_spent_cache_fast(&enriched, &mut cache, &mut cache_updated);
    let spent_keys_snapshot = cache.known_spent_key_images.clone();
    let pending_snapshot: std::collections::HashSet<String> = PENDING_SPENDS.lock().unwrap().keys().cloned().collect();

    let mut current_max_l1 = cache.last_scanned_height;
    let mut current_max_l2 = cache.last_scanned_micro_index;

    let _ = &sender_kyber_secret_hex; // plus de déchiffrement : la caution se reconnaît par sa clé de retrait

    let mut seed_bytes = [0u8; 32];
    let decoded_seed = hex::decode(&master_seed_hex).unwrap_or_default();
    seed_bytes.copy_from_slice(&decoded_seed[0..32]);

    // (capsule, montant, hauteur, clé de retrait à usage unique)
    let mut selected = None;

    for item in enriched {
        let height = item["height"].as_u64().unwrap_or(0);
        let is_l2 = item["is_l2"].as_bool().unwrap_or(false);
        let micro_index = item["micro_index"].as_u64().unwrap_or(0);

        if !is_l2 && height > current_max_l1 { current_max_l1 = height; }
        if is_l2 && micro_index > current_max_l2 { current_max_l2 = micro_index; }
        let tx: Transaction = match serde_json::from_value(item["transaction"].clone()) { Ok(t) => t, Err(_) => continue, };

        // Uniquement les cautions L1 de CE L2
        let is_this_l2_stake = matches!(&tx.tx_type, TransactionType::L2Stake { l2_name: n, .. } if n == &l2_name);
        if is_l2 || !is_this_l2_stake { continue; }

        for out in tx.outputs.iter() {
            if spent_keys_snapshot.contains(&out.kyber_capsule) || pending_snapshot.contains(&out.kyber_capsule) { continue; }
            let nonce_hex = match out.kyber_capsule.strip_prefix("L2_STAKE_LOCK_") { Some(n) => n, None => continue };

            // C'est NOTRE caution si l'adresse inscrite correspond à la clé de retrait dérivée de notre seed
            let key = derive_unstake_keypair(&seed_bytes, &l2_name, nonce_hex);
            if out.stealth_address == format!("L2_STAKE_{}", hex::encode(key.public_key())) {
                selected = Some((out.kyber_capsule.clone(), out.amount, height, key));
                break;
            }
        }
        if selected.is_some() { break; }
    }

    if current_max_l1 > cache.last_scanned_height { cache.last_scanned_height = current_max_l1; cache_updated = true; }
    if current_max_l2 > cache.last_scanned_micro_index { cache.last_scanned_micro_index = current_max_l2; cache_updated = true; }
    if cache_updated { save_cache(&cache); }

    let (utxo_id, stake_amount, source_height, unstake_key) = selected
        .ok_or(format!("❌ Aucune caution (nouveau format) trouvée pour la L2 '{}'.", l2_name))?;

    if stake_amount <= fee { return Err("❌ Caution trop faible pour payer les frais de retrait.".to_string()); }
    let return_amount = stake_amount - fee;

    // Une clé WOTS ne signe JAMAIS deux messages différents (sinon : signature forgeable).
    // La TX signée est gardée AVANT l'envoi ; un nouvel essai (rejet, crash, double-clic) renvoie LA MÊME.
    let journal = wallet_db()?.open_tree("unstake").map_err(|e| e.to_string())?;
    let pk_hex = hex::encode(unstake_key.public_key());

    let tx_pq: Transaction = if let Some(saved) = journal.get(pk_hex.as_bytes()).map_err(|e| e.to_string())? {
        bincode::deserialize(&saved).map_err(|e| e.to_string())?
    } else {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        let my_pk_bytes = URL_SAFE_NO_PAD.decode(&sender_kyber_public_hex).map_err(|_| "Clé publique invalide")?;
        // Le retour arrive sur MA R_0, caché par l'engagement
        let my_root = owner::OwnerBook::open(&master_seed_hex)?.root(0)?;
        let output = sealed_output("pq_watt_", &my_pk_bytes, Some(&my_root), return_amount)?;

        let mut tx = Transaction {
            tx_type: TransactionType::L2Unstake { l2_name: l2_name.clone() },
            inputs: vec![TransactionInput { utxo_id, amount: stake_amount, source_height, owner_otp: String::new(), owner: 0 }],
            outputs: vec![output],
            fee,
            wots_signature: None,
            public_key: String::new(),
            owners: vec![], // un unstake n'a pas de preuve hypertree : c'est la clé de caution qui signe
        };
        // Signature avec LA clé de retrait inscrite dans la caution (exigée par check_unstake_tx).
        // OneTimeKey::sign CONSOMME la clé.
        let wots_sig = unstake_key.sign(&tx.hash_data());
        tx.public_key = hex::encode(&wots_sig.public_key);
        tx.wots_signature = Some(wots_sig);

        let bytes = bincode::serialize(&tx).map_err(|e| e.to_string())?;
        match journal.compare_and_swap(pk_hex.as_bytes(), None as Option<&[u8]>, Some(bytes)).map_err(|e| e.to_string())? {
            Ok(()) => { journal.flush().map_err(|e| e.to_string())?; tx }
            // Un autre clic a gagné : on envoie SA transaction, la nôtre n'est jamais publiée
            Err(cas) => bincode::deserialize(&cas.current.ok_or("Journal d'unstake incohérent.")?).map_err(|e| e.to_string())?,
        }
    };

    crate::submit_signed_tx(&tx_pq).await?; // MÉMOIRE IMMÉDIATE et envoi

    Ok(format!("🔓 Caution récupérée : {} WATT (frais de retrait : {} WATT). La L2 '{}' a été désactivée.", crate::format_flames(return_amount), crate::format_flames(fee), l2_name))
}

// Total des cautions L2 encore verrouillées par CE wallet (en flames, tous L2 confondus)
// Même reconnaissance que unstake_l2 : la caution porte la clé de retrait dérivée de notre seed
pub async fn get_staked_flames(master_seed_hex: String) -> Result<Vec<(String, u64)>, String> {
    let res_str = get_all_transactions_cached().await?;
    let enriched: Vec<serde_json::Value> = serde_json::from_str(&res_str).map_err(|_| "Erreur JSON".to_string())?;

    let mut cache = load_cache();
    let mut cache_updated = false;
    crate::update_spent_cache_fast(&enriched, &mut cache, &mut cache_updated);
    if cache_updated { save_cache(&cache); }

    let decoded_seed = hex::decode(&master_seed_hex).unwrap_or_default();
    if decoded_seed.len() < 32 { return Err("❌ Seed invalide".to_string()); }
    let mut seed_bytes = [0u8; 32];
    seed_bytes.copy_from_slice(&decoded_seed[0..32]);

    let mut per_l2: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    for item in enriched {
        if item["is_l2"].as_bool().unwrap_or(false) { continue; } // les cautions sont sur le L1
        let tx: Transaction = match serde_json::from_value(item["transaction"].clone()) { Ok(t) => t, Err(_) => continue };
        let l2_name = match &tx.tx_type { TransactionType::L2Stake { l2_name, .. } => l2_name.clone(), _ => continue };

        for out in &tx.outputs {
            if cache.known_spent_key_images.contains(&out.kyber_capsule) { continue; } // déjà unstakée
            let nonce_hex = match out.kyber_capsule.strip_prefix("L2_STAKE_LOCK_") { Some(n) => n, None => continue };
            let pk = derive_unstake_keypair(&seed_bytes, &l2_name, nonce_hex).public_key().to_vec();
                if out.stealth_address == format!("L2_STAKE_{}", hex::encode(&pk)) {
					let e = per_l2.entry(l2_name.clone()).or_insert(0);
                    *e = e.saturating_add(out.amount);
				}
        }
    }
    Ok(per_l2.into_iter().collect())
}

// 3. Ajoute cette nouvelle fonction pour lire l'API du nœud :
pub async fn get_l2_status(l2_name: &str) -> Result<serde_json::Value, String> {
    let res_str = node_call("GET", &format!("/l2/status/{}", l2_name.trim().to_uppercase()), None).await?;
    serde_json::from_str(&res_str).map_err(|e| e.to_string())
}

// ===================================================================
// OPTIMISATION : CACHE RÉSEAU & CRYPTOGRAPHIQUE (Propulsé par SLED)
// ===================================================================

pub fn get_wallet_db_path() -> Result<PathBuf, String> {
    let mut path = crate::get_base_dir().ok_or("Impossible de trouver le dossier système".to_string())?;
    path.push("wattcoin_wallet");
    let name = CURRENT_WALLET.lock().unwrap().clone();
    path.push(format!("{}.db", name)); // Base de données embarquée Sled
    Ok(path)
}


// UNE seule base Sled par wallet, partagée : sled refuse deux ouvertures du même dossier
static WALLET_DB: Lazy<StdMutex<Option<(PathBuf, sled::Db)>>> = Lazy::new(|| StdMutex::new(None));

pub fn wallet_db() -> Result<sled::Db, String> {
    let path = get_wallet_db_path()?;
    let mut slot = WALLET_DB.lock().unwrap();
    if let Some((p, db)) = slot.as_ref() {
        if *p == path { return Ok(db.clone()); }
    }
    *slot = None; // changement de wallet : l'ancienne base est relâchée avant d'ouvrir la nouvelle
    let db = sled::open(&path).map_err(|e| format!("Base du wallet indisponible : {}", e))?;
    *slot = Some((path, db.clone()));
    Ok(db)
}

pub fn close_wallet_db() {
    *WALLET_DB.lock().unwrap() = None;
}

// Évite de re-télécharger toute la chaîne sur Tor si le bloc n'a pas changé
pub async fn get_all_transactions_cached() -> Result<String, String> {
    let current_wallet_name = CURRENT_WALLET.lock().unwrap().clone();
    let info_str = node_call("GET", "/info", None).await?;
    let info: serde_json::Value = serde_json::from_str(&info_str).unwrap_or_default();
    
    let current_height = info["blocks"].as_u64().unwrap_or(0);
    let current_l2_blocks = info["l2_blocks"].as_u64().unwrap_or(0);
    let tip_hash = info["last_hash"].as_str().unwrap_or_default().to_string();
    // Clé RAM = wallet + tête de chaîne : même hauteur mais autre bloc (fourche) → pas de raccourci
    let ram_key = format!("{}#{}", current_wallet_name, tip_hash);
    
    let mut cache_ram = CACHED_CHAIN.lock().await;
    // Si la RAM est déjà à jour, on la renvoie instantanément
    if cache_ram.0 == ram_key && cache_ram.1 == current_height && cache_ram.2 == current_l2_blocks && !cache_ram.3.is_empty() {
        return Ok(cache_ram.3.clone()); 
    }
    
    // 1. Ouverture de la base Sled
    let db = wallet_db()?;
    let tx_tree = db.open_tree("transactions").unwrap();
    let meta_tree = db.open_tree("metadata").unwrap();

    // --- MIGRATION AUTOMATIQUE DE L'ANCIEN JSON VERS SLED ---
    let mut old_json_path = crate::get_base_dir().unwrap();
    old_json_path.push("wattcoin_wallet");
    old_json_path.push(format!("{}_chain.json", current_wallet_name));
    
    if old_json_path.exists() && tx_tree.is_empty() {
        println!("🔄 Migration de l'historique vers Sled en cours...");
        if let Ok(data) = std::fs::read_to_string(&old_json_path) {
            if let Ok(old_txs) = serde_json::from_str::<Vec<serde_json::Value>>(&data) {
                for tx in old_txs {
                    let key = db.generate_id().unwrap().to_be_bytes();
                    let _ = tx_tree.insert(key, serde_json::to_vec(&tx).unwrap());
                }
                let _ = std::fs::remove_file(&old_json_path); // Nettoyage de l'ancien fichier
            }
        }
    }
    // --------------------------------------------------------

    let mut last_l1 = meta_tree.get(b"last_l1").unwrap().map(|v| u64::from_be_bytes(v.as_ref().try_into().unwrap())).unwrap_or(0);
    let mut last_l2 = meta_tree.get(b"last_l2").unwrap().map(|v| u64::from_be_bytes(v.as_ref().try_into().unwrap())).unwrap_or(0);

    // Si on vient de migrer, on recalcule les curseurs
    if last_l1 == 0 && !tx_tree.is_empty() {
        for item in tx_tree.iter() {
            if let Ok((_, v)) = item {
                if let Ok(tx) = serde_json::from_slice::<serde_json::Value>(&v) {
                    let is_l2 = tx["is_l2"].as_bool().unwrap_or(false);
                    if !is_l2 {
                        let h = tx["height"].as_u64().unwrap_or(0);
                        if h > last_l1 { last_l1 = h; }
                    } else {
                        let idx = tx["micro_index"].as_u64().unwrap_or(0);
                        if idx > last_l2 { last_l2 = idx; }
                    }
                }
            }
        }
    }

    // 1 bis. RÉORGANISATION : le bloc sous mon curseur est-il toujours celui du nœud ?
    //        Sinon mon cache contient une branche abandonnée (blocs et dépenses fantômes) → on repart de zéro.
    if last_l1 > 0 {
        let node_hash = node_call("GET", &format!("/block_hash/{}", last_l1), None).await
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|j| j["hash"].as_str().map(|h| h.to_string()));
        // None = nœud sans la route (ancienne version) : on ne peut pas juger, on ne touche à rien
        if let Some(node_hash) = node_hash {
            let stored = meta_tree.get(b"last_hash").ok().flatten().map(|v| String::from_utf8_lossy(&v).to_string());
            if stored.as_deref() != Some(node_hash.as_str()) {
                crate::set_status("🔀 Réorganisation de la chaîne détectée : resynchronisation complète...");
                let _ = tx_tree.clear();
                let _ = meta_tree.remove(b"last_hash");
                last_l1 = 0;
                last_l2 = 0;
                let mut cache = load_cache();
                cache.last_scanned_height = 0;
                cache.last_scanned_micro_index = 0;
                cache.known_spent_key_images.clear(); // les dépenses d'une branche orpheline ne comptent plus
                save_cache(&cache);
            }
        }
    }

    // 2. Si on est en retard, on demande le delta au nœud
    if last_l1 < current_height || last_l2 < current_l2_blocks {
        crate::set_status(&format!("🔄 Tél. différentiel (L1: {}->{}, L2: {}->{})...", last_l1, current_height, last_l2, current_l2_blocks));
        
        let endpoint = format!("/sync_blocks?last_l1={}&last_l2={}", last_l1, last_l2);
        let new_txs_str = node_call("GET", &endpoint, None).await?;
        
        if let Ok(new_txs) = serde_json::from_str::<Vec<serde_json::Value>>(&new_txs_str) {
            if !new_txs.is_empty() {
                for tx in new_txs {
                    // Un bloc miné entre /info et /sync_blocks : pris au prochain tour (curseur et hash restent appariés)
                    let is_l2 = tx["is_l2"].as_bool().unwrap_or(false);
                    if !is_l2 && tx["height"].as_u64().unwrap_or(0) > current_height { continue; }
                    let key = db.generate_id().unwrap().to_be_bytes();
                    let _ = tx_tree.insert(key, serde_json::to_vec(&tx).unwrap());
                }
                let _ = meta_tree.insert(b"last_l1", &current_height.to_be_bytes());
                let _ = meta_tree.insert(b"last_l2", &current_l2_blocks.to_be_bytes());
                let _ = meta_tree.insert(b"last_hash", tip_hash.as_bytes()); // le bloc sous le curseur
            }
        }
    }

    // 3. Mettre en RAM et renvoyer
    let mut local_txs = Vec::new();
    for item in tx_tree.iter() {
        if let Ok((_, v)) = item {
            if let Ok(tx) = serde_json::from_slice::<serde_json::Value>(&v) {
                local_txs.push(tx);
            }
        }
    }

    let final_json = serde_json::to_string(&local_txs).unwrap_or_default();
    *cache_ram = (ram_key, current_height, current_l2_blocks, final_json.clone());
    Ok(final_json)
}

pub fn load_cache() -> WalletCache {
    if let Ok(db) = wallet_db() {
        let meta_tree = db.open_tree("metadata").unwrap();

        // --- MIGRATION DE L'ANCIEN .CACHE ---
        let mut old_cache_path = crate::get_base_dir().unwrap();
        let name = CURRENT_WALLET.lock().unwrap().clone();
        old_cache_path.push("wattcoin_wallet");
        old_cache_path.push(format!("{}.cache", name));

        if old_cache_path.exists() && meta_tree.get(b"wallet_cache").unwrap().is_none() {
            println!("🔄 Migration du Cache Kyber vers Sled en cours...");
            if let Ok(data) = std::fs::read_to_string(&old_cache_path) {
                if let Ok(cache) = serde_json::from_str::<WalletCache>(&data) {
                    let _ = meta_tree.insert(b"wallet_cache", serde_json::to_vec(&cache).unwrap());
                    let _ = std::fs::remove_file(&old_cache_path);
                }
            }
        }
        // ------------------------------------

        if let Ok(Some(data)) = meta_tree.get(b"wallet_cache") {
            if let Ok(cache) = serde_json::from_slice(&data) {
                return cache;
            }
        }
    }
    WalletCache::default()
}

pub fn save_cache(cache: &WalletCache) {
    {
        if let Ok(db) = wallet_db() {
            if let Ok(meta_tree) = db.open_tree("metadata") {
                if let Ok(data) = serde_json::to_vec(cache) {
                    let _ = meta_tree.insert(b"wallet_cache", data);
                    let _ = db.flush(); // On écrit sur le disque !
                }
            }
        }
    }
}

pub fn try_decrypt_output(
    out: &TransactionOutput, sk_bytes: &[u8], height: u64, is_l2: bool, micro_index: u64,
    cache: &mut WalletCache, cache_updated: &mut bool
) -> Option<String> {
    
    // Le L2 a son propre tempo ! On sépare les vérifications de cache :
    let is_old = if is_l2 {
        micro_index > 0 && micro_index <= cache.last_scanned_micro_index
    } else {
        height > 0 && height <= cache.last_scanned_height
    };

    // Si le bloc est vieux, on regarde dans le cache.
    // Si on le trouve, on le renvoie. Si on ne le trouve PAS, on ne fait pas de "return None" anticipé,
    // on relance la procédure de déchiffrement Kyber juste en dessous.
    if is_old {
        if let Some(cached_payload) = cache.my_decrypted_payloads.get(&out.kyber_capsule) {
            return Some(cached_payload.clone());
        }
    }
    
    // Sinon (nouveau bloc OU bloc vieux mais capsule introuvable en cache), on lance la cryptographie
    if let Ok(capsule_bytes) = hex::decode(&out.kyber_capsule) {
        if let Ok(shared_secret) = decapsulate(&capsule_bytes, sk_bytes) {
            if let Ok(vault_bytes) = hex::decode(&out.aes_vault) {
                if vault_bytes.len() > 12 {
                    let nonce = Nonce::from_slice(&vault_bytes[0..12]);
                    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&shared_secret));
                    if let Ok(plaintext) = cipher.decrypt(nonce, &vault_bytes[12..]) {
                        if let Ok(payload_str) = String::from_utf8(plaintext) {
                            
                            // On enregistre dans le cache si c'est un vrai bloc miné (L1 ou L2)
                            if (is_l2 && micro_index > 0) || (!is_l2 && height > 0) {
                                cache.my_decrypted_payloads.insert(out.kyber_capsule.clone(), payload_str.clone());
                                *cache_updated = true;
                            }
                            return Some(payload_str);
                        }
                    }
                }
            }
        }
    }
    None
}

/// Pont L1 → L2 : TOUJOURS vers MON compte L2 ("<ma clé kyber>|<ma clé WOTS L2 libre>").
/// Un compte L2 sans clé WOTS ne peut jamais être dépensé : un pont vers une autre adresse enterrerait les fonds.
pub async fn bridge_to_l2(
    l2_target_name: String,
    amount_flames: u64,
    sender_kyber_secret_hex: String,
    sender_kyber_public_hex: String,
    master_seed_hex: String,
) -> Result<String, String> {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

    let l2_target_name = l2_target_name.trim().to_uppercase(); // nom canonique : un seul pont par L2
    let my_kyber = URL_SAFE_NO_PAD.decode(&sender_kyber_public_hex).map_err(|_| "❌ Clé Kyber du wallet illisible.".to_string())?;

    let schedule = get_fee_schedule().await?;
    let scan = scan_my_utxos(&sender_kyber_secret_hex, &master_seed_hex).await?;

    // Sélection : UTXO L1 uniquement (le verrou du pont est sur le L1)
    let mut selected: Vec<MyUtxo> = Vec::new();
    let mut collected = 0u64;
    let mut fee = calculate_fee(1, 1, 2, false, &schedule);
    for u in scan.utxos.iter().filter(|u| !u.is_l2) {
        if collected >= amount_flames + fee { break; }
        selected.push(u.clone());
        collected += u.amount;
        let owners = selected.iter().map(|s| s.owned.sub).collect::<std::collections::HashSet<_>>().len();
        fee = calculate_fee(selected.len(), owners, 2, false, &schedule);
    }
    let required_total = amount_flames + fee;
    if collected < required_total { return Err("❌ Fonds insuffisants.".to_string()); }

    let used_keys = scan.used_keys;
    let name_for_tx = l2_target_name.clone();
    let tx_pq = tokio::task::spawn_blocking(move || -> Result<Transaction, String> {
        let book = owner::OwnerBook::open(&master_seed_hex)?;

        // 1. Le verrou du pont
        let mut nonce = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut nonce);
        let mut outputs = vec![TransactionOutput {
            stealth_address: format!("BRIDGE_L2_{}", name_for_tx),
            kyber_capsule: format!("L2_BRIDGE_LOCK_{}", hex::encode(nonce)),
            aes_vault: amount_flames.to_string(),
            amount: amount_flames,
        }];

        // 2. La monnaie rendue, sur MA R_0 (l'engagement la cache)
        let change_amount = collected - required_total;
        if change_amount > 0 {
            outputs.push(sealed_output("pq_watt_", &my_kyber, Some(&book.root(0)?), change_amount)?);
        }

        // 3. Destinataire L2 : MOI, avec ma prochaine clé WOTS L2 libre (clé PUBLIQUE seulement)
        let mut seed_bytes = [0u8; 32];
        seed_bytes.copy_from_slice(&hex::decode(&master_seed_hex).unwrap_or_default()[0..32]);
        let mut l2_index = 0u64;
        let l2_pk_hex = loop {
            let pk_hex = hex::encode(wots::Wots::public_key(&seed_bytes, l2_index));
            if !used_keys.contains(&pk_hex) { break pk_hex; }
            l2_index += 1;
        };
        let my_l2_account = format!("{}|{}", sender_kyber_public_hex, l2_pk_hex);

        let mut tx = Transaction {
            tx_type: TransactionType::L2BridgeLock { l2_target_name: name_for_tx.clone(), l2_receiver_pubkey: my_l2_account },
            inputs: selected.iter().map(|u| u.input()).collect(),
            outputs,
            fee,
            wots_signature: None,
            public_key: String::new(),
            owners: vec![],
        };
        // 4. Une preuve par sous-adresse, sur le hash COMPLET (le nœud revérifie tout)
        let subs: Vec<u64> = selected.iter().map(|u| u.owned.sub).collect();
        book.sign(&mut tx, &subs, |pk| used_keys.contains(pk))?;
        Ok(tx)
    }).await.map_err(|e| format!("Erreur du thread CPU : {}", e))??;

    crate::submit_signed_tx(&tx_pq).await?; // MÉMOIRE IMMÉDIATE et envoi
    Ok(format!("✅ {} WATT verrouillés : ils seront crédités sur VOTRE compte {} dès que le bloc L1 sera miné.",
        format_flames(amount_flames), l2_target_name))
}

pub async fn get_history_offline(keys: WalletKeys) -> Result<Vec<HistoryItem>, String> {
	use chrono::{DateTime, Utc, Local};
	
	let mut enriched = Vec::new();
	{
		if let Ok(db) = wallet_db() {
			if let Ok(tx_tree) = db.open_tree("transactions") {
				for item in tx_tree.iter() {
					if let Ok((_, v)) = item {
						if let Ok(tx) = serde_json::from_slice::<serde_json::Value>(&v) {
							enriched.push(tx);
						}
					}
				}
			}
		}
	}

    // On estime la hauteur actuelle au maximum local pour le calcul de maturité
    let mut current_height = 0;
    for item in &enriched {
        if let Some(h) = item.get("height").and_then(|h| h.as_u64()) {
            if h > current_height { current_height = h; }
        }
    }
	
    let sk_bytes = hex::decode(&keys.kyber_secret_hex).unwrap_or_default();
    let book = owner::OwnerBook::open(&keys.master_seed_hex)?;
	let mut cache = load_cache();
    let mut cache_updated = false;
	
	crate::update_spent_cache_fast(&enriched, &mut cache, &mut cache_updated);
    
    let spent_keys_snapshot = cache.known_spent_key_images.clone();
	let pending_snapshot: std::collections::HashSet<String> = PENDING_SPENDS.lock().unwrap().keys().cloned().collect();

    let mut current_max_l1 = cache.last_scanned_height;
    let mut current_max_l2 = cache.last_scanned_micro_index;
    
    // On utilise directement un Vec
    let mut final_history: Vec<HistoryItem> = Vec::new();

    for item in enriched {
        let height = item["height"].as_u64().unwrap_or(0);
        let timestamp = item["timestamp"].as_i64().unwrap_or(0);
        let is_l2 = item["is_l2"].as_bool().unwrap_or(false);
        let micro_index = item["micro_index"].as_u64().unwrap_or(0);

        if !is_l2 && height > current_max_l1 { current_max_l1 = height; }
        if is_l2 && micro_index > current_max_l2 { current_max_l2 = micro_index; }

        let tx: Transaction = match serde_json::from_value(item["transaction"].clone()) {
            Ok(t) => t, Err(_) => continue,
        };
        
        for out in tx.outputs.iter() {
			let expected_key_image = out.kyber_capsule.clone();

            let is_spent = spent_keys_snapshot.contains(&expected_key_image) || pending_snapshot.contains(&expected_key_image);
            let status_text = if is_spent { "Dépensé" } else { "Disponible" };

            // Pas encore mûr (récompense système, ou retrait L2 → L1 en fenêtre de contestation)
            if is_immature(out, height, current_height) { continue; }

            let date_str = if timestamp > 0 {
                let dt: DateTime<Utc> = DateTime::from_timestamp(timestamp, 0).unwrap_or_default();
                dt.with_timezone(&Local).format("%d/%m/%Y %H:%M").to_string()
            } else {
                "En attente".to_string()
            };

            let Some(label) = history_label(&book, &tx, out, is_l2, || try_decrypt_output(out, &sk_bytes, height, is_l2, micro_index, &mut cache, &mut cache_updated)) else { continue };
            let amt_to_add = out.amount; // montant ON-CHAIN, jamais celui du payload

            if amt_to_add > 0 {
                let current_layer = if out.stealth_address.starts_with("L2_WATT_") { "L2".to_string() } else { "L1".to_string() };
                let display_id = if is_l2 && micro_index > 0 { format!("MicroBloc #{}", micro_index) } else { format!("Bloc #{}", height) };
                let status_full = format!("{} ({})", label, status_text);
                
                final_history.push(HistoryItem {
                    id: display_id,
                    tx_type: "receive".to_string(),
                    amount: amt_to_add,
                    coin: "WATT".to_string(),
                    date: date_str,
                    status: status_full,
                    layer: current_layer,
                    raw_timestamp: timestamp,
                });
            }
        }
    }
    
    if current_max_l1 > cache.last_scanned_height { cache.last_scanned_height = current_max_l1; cache_updated = true; }
    if current_max_l2 > cache.last_scanned_micro_index { cache.last_scanned_micro_index = current_max_l2; cache_updated = true; }
    if cache_updated { save_cache(&cache); }

    final_history.sort_by(|a, b| b.raw_timestamp.cmp(&a.raw_timestamp));

    Ok(final_history)
}

// Dépôt d'un Alias de portefeuille
pub async fn register_wns_alias(
    domain: String,
    target_wallet: String,
    fee: u64,
    keys: WalletKeys
) -> Result<String, String> {
    // On vérifie juste qu'il ne s'agit pas de l'adresse courte de minage
    if target_wallet.starts_with("Wq") {
        return Err("❌ L'adresse cible doit être votre longue adresse de réception Kyber, pas l'adresse courte de minage.".to_string());
    }
    // Ma clé nue → mon adresse publique "<kyber>.<R_0>" : sinon l'alias serait impayable
    let target = if target_wallet == keys.watt_address { my_public_address(&keys)? } else { target_wallet };
    if !wattcoin_core::transaction::is_owner_address(&target) {
        return Err("❌ La cible de l'alias doit être une adresse complète <clé>.<racine> (bouton « Recevoir »).".to_string());
    }

    // On force l'action "Register" en dur !
    submit_wns_transaction(domain, target, fee, 0, keys, WnsAction::Register).await
}

/// Retrait L2 (WNS) → L1 : `amount` quitte le L2 ; le séquenceur DOIT le payer dans son prochain ancrage,
/// sur une adresse NEUVE à moi "<kyber>.<R_i>" (le L1 refuse tout ancrage qui l'oublie ou le détourne).
pub async fn withdraw_from_wns(amount: u64, fee: u64, keys: WalletKeys) -> Result<String, String> {
    if amount == 0 { return Err("❌ Montant de retrait nul.".to_string()); }
    let destination = new_receive_address(&keys)?;
    submit_wns_transaction(String::new(), destination, fee, amount, keys, WnsAction::Withdraw).await
}

// La vraie mécanique interne (nom de domaine, retrait)
async fn submit_wns_transaction(
    domain: String,
    record_data: String,
    fee: u64,
    amount: u64,
    keys: WalletKeys,
    action: WnsAction
) -> Result<String, String> {
    let resolver = if LOCAL_DEV_MODE { "http://127.0.0.1:8200" } else { "http://80.78.26.243/wns" };

    crate::set_status("🔍 Synchronisation avec l'état du L2 WNS...");
    let balance_url = format!("{}/balance/{}", resolver, keys.watt_address);
    let res = HTTP_CLIENT.get(&balance_url).send().await.map_err(|_| "Séquenceur WNS injoignable")?;
    let json: serde_json::Value = res.json().await.map_err(|_| "Erreur JSON WNS")?;

    let balance = json["balance"].as_u64().unwrap_or(0);
    let auth_key = json["authorized_lattice_key"].as_str().unwrap_or("").to_string();
    let nonce = json["nonce"].as_u64().unwrap_or(0);

    if balance < fee.saturating_add(amount) {
        return Err(format!("Fonds insuffisants sur le WNS (Solde : {} WATT, requis : {} WATT). Utilisez le Bridge.",
            format_flames(balance), format_flames(fee.saturating_add(amount))));
    }
    if auth_key.is_empty() {
        return Err("Votre compte WNS n'est pas initialisé. Faites un premier Bridge.".to_string());
    }

    let mut seed_bytes = [0u8; 32];
    let decoded_seed = hex::decode(&keys.master_seed_hex).unwrap_or_default();
    seed_bytes.copy_from_slice(&decoded_seed[0..32]);

    // On cherche la clé WOTS+ exacte attendue par le WNS (clé PUBLIQUE seulement)
    let mut current_index = 0u64;
    while hex::encode(wots::Wots::public_key(&seed_bytes, current_index)) != auth_key {
        current_index += 1;
        if current_index > 2000 {
            return Err("❌ Impossible de retrouver la clé WOTS+ synchronisée avec le WNS.".to_string());
        }
    }
    let pubkey_hex = auth_key.clone();
    // KEY ROLLING (la clé pour la PROCHAINE transaction)
    let next_pubkey_hex = hex::encode(wots::Wots::public_key(&seed_bytes, current_index + 1));

    // Une clé WOTS ne signe JAMAIS deux messages différents (sinon : signature forgeable).
    // La demande signée est gardée AVANT l'envoi ; une relance (refus, coupure, double-clic) renvoie LA MÊME.
    let journal = wallet_db()?.open_tree("wns").map_err(|e| e.to_string())?;
    let l2_tx: L2Transaction = if let Some(saved) = journal.get(pubkey_hex.as_bytes()).map_err(|e| e.to_string())? {
        serde_json::from_slice(&saved).map_err(|e| e.to_string())?
    } else {
        crate::set_status("🏷️ Signature et soumission de la transaction WNS...");
        let mut tx = L2Transaction {
            account_address: keys.watt_address.clone(),
            sender_pubkey: pubkey_hex.clone(),
            next_pubkey: next_pubkey_hex, // KEY ROLLING APPLIQUÉ !
            nonce: nonce + 1,
            action: action.clone(),
            domain_name: domain.clone(),
            record_data,
            amount,
            fee,
            signature: String::new(),
        };
        let hash = tx.hash_data();
        // OneTimeKey::sign CONSOMME la clé : même dérivation (seed, index) que l'ancien generate_keypair
        let wots_sig = wots::OneTimeKey::generate(&seed_bytes, current_index).sign(&hash);
        tx.signature = serde_json::to_string(&wots_sig).map_err(|e| e.to_string())?;

        let bytes = serde_json::to_vec(&tx).map_err(|e| e.to_string())?;
        match journal.compare_and_swap(pubkey_hex.as_bytes(), None as Option<&[u8]>, Some(bytes)).map_err(|e| e.to_string())? {
            Ok(()) => { journal.flush().map_err(|e| e.to_string())?; tx }
            // Un autre clic a gagné : on envoie SA demande, la nôtre n'est jamais publiée
            Err(cas) => serde_json::from_slice(&cas.current.ok_or("Journal WNS incohérent.")?).map_err(|e| e.to_string())?,
        }
    };
    let same_request = l2_tx.action == action && l2_tx.domain_name == domain && l2_tx.amount == amount;
    let note = if !same_request {
        format!(" (⚠️ demande précédente ({:?} '{}') renvoyée à l'identique : une clé WOTS ne signe qu'une fois. Recommencez ensuite.)", l2_tx.action, l2_tx.domain_name)
    } else { String::new() };

    let url = format!("{}/send", resolver);
    let res = HTTP_CLIENT.post(&url)
        .header("Content-Type", "application/json")
        .body(serde_json::to_string(&l2_tx).map_err(|e| e.to_string())?)
        .send().await.map_err(|e| format!("Erreur réseau WNS : {}", e))?;

    if res.status().is_success() {
        let mut instant_cache = load_cache();
        instant_cache.known_spent_key_images.insert(pubkey_hex);
        save_cache(&instant_cache);
        let what = if l2_tx.action == WnsAction::Withdraw {
            format!("Retrait de {} WATT vers le L1 accepté : il arrive après l'ancrage, puis {} blocs de maturation",
                format_flames(l2_tx.amount), wattcoin_core::blockchain::UNPEG_DELAY_BLOCKS)
        } else {
            format!("Réservation/Mise à jour réussie pour '{}'", l2_tx.domain_name)
        };
        Ok(format!("✅ {} !{}", what, note))
    } else {
        let err_text = res.text().await.unwrap_or_default();
        Err(format!("❌ Rejeté par le WNS : {}{}", err_text, note))
    }
}

pub async fn resolve_wns_domain_opsec(domain: &str) -> Result<String, String> {
    crate::set_status("🔍 Interrogation sécurisée du WNS...");
    
    // On pointe bien vers /wns (comme dans ton Nginx)
    let resolver = if LOCAL_DEV_MODE { "http://127.0.0.1:8200" } else { "http://80.78.26.243/wns" };
    let url = format!("{}/resolve/{}", resolver, domain);
    
    match HTTP_CLIENT.get(&url).send().await {
        Ok(res) => {
            if let Ok(json) = res.json::<serde_json::Value>().await {
                if json["success"].as_bool().unwrap_or(false) {
                    let record = json["record_data"].as_str().unwrap_or_default().to_string();
                    Ok(record)
                } else {
                    Err(format!("Le domaine '{}' n'existe pas.", domain))
                }
            } else {
                Err("Erreur JSON lors de la résolution WNS.".to_string())
            }
        },
        Err(e) => Err(format!("Serveur WNS injoignable : {}", e)),
    }
}

pub async fn estimate_tx_weight(
    amount_in_flames: u64,
    tip_flames: u64,
    sender_kyber_secret_hex: &str,
    master_seed_hex: &str,
    spend_from_l2: bool,
    send_to_l2: bool
) -> Result<(usize, f64, u64), String> { // (UTXOs, taille en Mo, frais en flames)

    let schedule = get_fee_schedule().await?;
    let is_pure_l2 = spend_from_l2 && send_to_l2;
    let scan = scan_my_utxos(sender_kyber_secret_hex, master_seed_hex).await?;

    // EXACTEMENT la sélection de send_wattcoin : l'estimation affichée = ce qui sera envoyé
    let mut selected: Vec<MyUtxo> = Vec::new();
    let mut collected = 0u64;
    let mut owners = 1usize;
    let mut fee = calculate_fee(1, 1, 2, is_pure_l2, &schedule) + tip_flames;
    for u in scan.utxos.iter().filter(|u| u.is_l2 == spend_from_l2) {
        if collected >= amount_in_flames + fee { break; }
        selected.push(u.clone());
        collected += u.amount;
        owners = selected.iter().map(|s| s.owned.sub).collect::<std::collections::HashSet<_>>().len();
        fee = calculate_fee(selected.len(), owners, 2, is_pure_l2, &schedule) + tip_flames;
    }

    // Mêmes tailles que calculate_fee : input 2 450 o, output 2 700 o, preuve hypertree 5 000 o, entête 200 o
    let exact_bytes = (selected.len().max(1) as f64 * 2_450.0) + (2.0 * 2_700.0) + (owners.max(1) as f64 * 5_000.0) + 200.0;
    let exact_size_mb = exact_bytes / (1024.0 * 1024.0);
    Ok((selected.len(), exact_size_mb, fee))
}


