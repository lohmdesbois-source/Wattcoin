// src/l2fraud.rs
// =====================================================================
// LE JUGE DES L2 : une preuve démontre-t-elle une fraude contre un ancrage ?
//
// Pur et sans état : le nœud L1 lui donne ce qu'il sait de l'ancrage
// (AnchorView) et la façon de retrouver le k-ième dépôt réel. Le juge
// rend Ok(motif) si la fraude est PROUVÉE, Err(raison) sinon.
// Une preuve qui ne prouve rien est simplement refusée : un ancrage
// honnête ne peut jamais être condamné.
//
//   BadStep    (C1/C2) une étape viole les règles de l'argent
//   BadLink    (C3)    deux étapes voisines ne se suivent pas
//   BadFirst   (C3)    la trace ne part pas de l'ancrage précédent
//   BadLast    (C3)    la trace n'arrive pas à ce que l'ancrage déclare
//   BadDeposit (C4)    un dépôt inventé, gonflé ou détourné
//   BadExit            un retrait payé sur le L1 qui n'est pas celui de la trace
// =====================================================================
use serde::{Serialize, Deserialize};
use sha2::{Digest, Sha512};
use crate::transaction::TransactionOutput;
use crate::l2tree::TreeRoot;
use crate::l2trace::{self, OpWitness, Step, StepKind, TraceRoot, Verdict, EXIT_PREFIX};

/// Ce que le L1 sait d'un ancrage contesté (lu dans SA chaîne, jamais fourni par le contestataire)
#[derive(Debug, Clone)]
pub struct AnchorView {
    pub utxo_root: TreeRoot,               // racine de l'argent déclarée par l'ancrage
    pub trace_root: TraceRoot,             // trace déclarée par l'ancrage
    pub prev_utxo_root: TreeRoot,          // racine de l'ancrage précédent (arbre vide avant le 1er)
    pub prev_deposits: u64,                // dépôts couverts par l'ancrage précédent
    pub deposit_count: u64,                // dépôts L1 → L2 jusqu'à l1_height de cet ancrage
    pub withdrawals: Vec<TransactionOutput>, // retraits payés sur le L1 par cet ancrage (les `unpeg` premières sorties)
}

/// Une étape de la trace, avec son chemin dans trace_root
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepProof {
    pub step: Step,
    pub path: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FraudProof {
    BadStep { s: StepProof, witnesses: Vec<OpWitness> },
    BadLink { a: StepProof, b: StepProof },
    BadFirst { s: StepProof },
    BadLast { s: StepProof },
    BadDeposit { s: StepProof },
    BadExit { s: StepProof, j: u64 },
}

/// Engagement de la contestation (engagement → révélation) : personne ne peut recopier
/// la preuve d'un autre et toucher la prime, car l'adresse du dénonciateur est dedans.
pub fn commitment(proof: &FraudProof, reporter: &str) -> String {
    let mut h = Sha512::new();
    h.update(b"wattcoin/l2/challenge");
    h.update(bincode::serialize(proof).unwrap_or_default());
    h.update((reporter.len() as u64).to_be_bytes());
    h.update(reporter.as_bytes());
    hex::encode(h.finalize())
}

/// Vérifications STRUCTURELLES à l'ancrage (3c-2) : ce que BadFirst / BadLink / BadLast / BadDeposit / BadExit
/// condamneraient, appliqué d'office sur la trace PUBLIÉE (le nœud a toutes les étapes : inutile d'attendre un contestataire).
/// Seule la validité interne d'une étape (BadStep : signatures, soldes, preuves Merkle) reste aux contestations.
pub fn check_structure(view: &AnchorView, steps: &[Step], deposit_of: &dyn Fn(u64) -> Option<TransactionOutput>) -> Result<(), String> {
    // Trace vide : rien à enchaîner (l'ancrage exige déjà un arbre inchangé, sans retrait)
    let (Some(first), Some(last)) = (steps.first(), steps.last()) else { return Ok(()) };
    l2trace::check_first(first, &view.prev_utxo_root, view.prev_deposits).map_err(|r| format!("début : {}", r))?;
    for p in steps.windows(2) {
        l2trace::check_link(&p[0], &p[1]).map_err(|r| format!("étapes #{} → #{} : {}", p[0].index, p[1].index, r))?;
    }
    l2trace::check_last(last, steps.len() as u64, &view.utxo_root, view.deposit_count, view.withdrawals.len() as u64)
        .map_err(|r| format!("fin : {}", r))?;
    for s in steps {
        // Chaque dépôt est LE k-ième dépôt réel du L1, à sa place dans l'ordre
        if let StepKind::Deposit { k, output } = &s.kind {
            if *k != s.deposits_before || deposit_of(*k).as_ref() != Some(output) {
                return Err(format!("dépôt #{} inventé, falsifié ou hors de l'ordre", k));
            }
        }
        // Chaque retrait payé sur le L1 est EXACTEMENT la sortie EXIT_ de la trace (adresse et montant)
        for (i, exit) in s.exits().into_iter().enumerate() {
            let j = s.exits_before + i as u64;
            let dest = exit.stealth_address.strip_prefix(EXIT_PREFIX).unwrap_or_default();
            match view.withdrawals.get(j as usize) {
                Some(w) if w.stealth_address == dest && w.amount == exit.amount => {}
                _ => return Err(format!("retrait #{} payé sur le L1 ≠ sortie de la trace", j)),
            }
        }
    }
    Ok(())
}

/// Juge une preuve. `deposit_of(k)` : la sortie que le k-ième dépôt réel vers ce L2 DOIT créer (lue dans la chaîne L1).
pub fn judge(view: &AnchorView, proof: &FraudProof, deposit_of: &dyn Fn(u64) -> Option<TransactionOutput>) -> Result<String, String> {
    // Toute étape invoquée doit être DANS la trace ancrée, à son index
    let in_trace = |s: &StepProof| -> Result<(), String> {
        if l2trace::verify_trace(&view.trace_root, &s.step, &s.path) { Ok(()) } else { Err("étape absente de la trace ancrée".into()) }
    };

    match proof {
        FraudProof::BadStep { s, witnesses } => {
            in_trace(s)?;
            match l2trace::verify_step(&s.step, witnesses) {
                Verdict::Fraud(r) => Ok(r),
                Verdict::Valid => Err("étape valide".into()),
                Verdict::BadWitness(r) => Err(format!("témoins invalides : {}", r)),
            }
        }
        FraudProof::BadLink { a, b } => {
            in_trace(a)?;
            in_trace(b)?;
            if b.step.index != a.step.index + 1 { return Err("étapes non voisines".into()); }
            match l2trace::check_link(&a.step, &b.step) { Err(r) => Ok(r), Ok(()) => Err("les étapes se suivent".into()) }
        }
        FraudProof::BadFirst { s } => {
            in_trace(s)?;
            if s.step.index != 0 { return Err("ce n'est pas la première étape".into()); }
            match l2trace::check_first(&s.step, &view.prev_utxo_root, view.prev_deposits) {
                Err(r) => Ok(r), Ok(()) => Err("la trace part bien de l'ancrage précédent".into()),
            }
        }
        FraudProof::BadLast { s } => {
            in_trace(s)?;
            if s.step.index + 1 != view.trace_root.len { return Err("ce n'est pas la dernière étape".into()); }
            match l2trace::check_last(&s.step, view.trace_root.len, &view.utxo_root, view.deposit_count, view.withdrawals.len() as u64) {
                Err(r) => Ok(r), Ok(()) => Err("la trace arrive bien à l'ancrage".into()),
            }
        }
        FraudProof::BadDeposit { s } => {
            in_trace(s)?;
            let StepKind::Deposit { k, output } = &s.step.kind else { return Err("ce n'est pas un dépôt".into()) };
            if deposit_of(*k).as_ref() == Some(output) { Err("dépôt conforme au L1".into()) }
            else { Ok(format!("dépôt #{} inventé ou falsifié", k)) }
        }
        FraudProof::BadExit { s, j } => {
            in_trace(s)?;
            if *j < s.step.exits_before || *j >= s.step.exits_after() { return Err("ce retrait n'est pas dans cette étape".into()); }
            let exit = s.step.exits()[(*j - s.step.exits_before) as usize];
            let dest = exit.stealth_address.strip_prefix(EXIT_PREFIX).unwrap_or_default();
            match view.withdrawals.get(*j as usize) {
                Some(w) if w.stealth_address == dest && w.amount == exit.amount => Err("retrait conforme à la trace".into()),
                _ => Ok(format!("retrait #{} payé sur le L1 ≠ sortie de la trace", j)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::l2tree::L2Tree;
    use crate::l2trace::{deposit_id, trace_path, trace_root, TraceBuilder};
    use crate::transaction::{OwnerProof, Transaction, TransactionInput, TransactionType};

    fn keys(name: &str) -> wots::HyperKeys { wots::HyperKeys::new(&[name.as_bytes()[1]; 32], 0) }
    fn root(name: &str) -> String { hex::encode(keys(name).root()) }

    fn out(id: &str, owner: &str, amount: u64) -> TransactionOutput {
        TransactionOutput { stealth_address: format!("kyber.{}", root(owner)), kyber_capsule: id.into(), aes_vault: String::new(), amount }
    }

    fn exit(id: &str, owner: &str, amount: u64) -> TransactionOutput {
        TransactionOutput { stealth_address: format!("{}kyber.{}", EXIT_PREFIX, root(owner)), kyber_capsule: id.into(), aes_vault: String::new(), amount }
    }

    fn tx(owner: &str, inputs: &[(&str, u64)], outputs: Vec<TransactionOutput>) -> Transaction {
        let mut k = keys(owner);
        let mut t = Transaction {
            tx_type: TransactionType::Standard,
            inputs: inputs.iter().map(|(id, a)| TransactionInput { utxo_id: id.to_string(), amount: *a, source_height: 0, owner_otp: String::new(), owner: 0 }).collect(),
            outputs, fee: 0, wots_signature: None, public_key: String::new(),
            owners: vec![OwnerProof { root: hex::encode(k.root()), signature: None }],
        };
        let msg = t.hash_data();
        t.owners[0].signature = Some(k.sign(0, &msg, |_| false, |_| true).unwrap());
        t
    }

    /// Les dépôts RÉELS sur le L1 (ce que la chaîne dirait)
    fn deposit_of(k: u64) -> Option<TransactionOutput> {
        match k {
            0 => Some(out(&deposit_id("WNS", 0), "R1", 100)),
            1 => Some(out(&deposit_id("WNS", 1), "R2", 50)),
            _ => None,
        }
    }

    /// Un ancrage honnête : 2 dépôts, 1 paiement, 1 retrait de 30 vers R2
    fn honest() -> (Vec<Step>, Vec<Vec<OpWitness>>, AnchorView) {
        let mut tree = L2Tree::new();
        let genesis = tree.root();
        let mut b = TraceBuilder::new(&mut tree, 0);
        b.deposit(deposit_of(0).unwrap()).unwrap();
        b.deposit(deposit_of(1).unwrap()).unwrap();
        b.tx(tx("R1", &[("DEPOSIT_WNS_0", 100)], vec![out("a", "R2", 60), out("b", "R1", 40)])).unwrap();
        b.tx(tx("R2", &[("DEPOSIT_WNS_1", 50)], vec![exit("x", "R2", 30), out("c", "R2", 20)])).unwrap();
        let withdrawals = vec![TransactionOutput { stealth_address: format!("kyber.{}", root("R2")), kyber_capsule: "UNPEG_WNS_1_0".into(), aes_vault: "30".into(), amount: 30 }];
        let view = AnchorView {
            utxo_root: b.steps.last().unwrap().root_after.clone(), trace_root: trace_root(&b.steps),
            prev_utxo_root: genesis, prev_deposits: 0, deposit_count: 2, withdrawals,
        };
        (b.steps.clone(), b.witnesses.clone(), view)
    }

    fn sp(steps: &[Step], i: usize) -> StepProof { StepProof { step: steps[i].clone(), path: trace_path(steps, i as u64) } }

    /// Remplace les étapes d'un ancrage par celles d'un tricheur : nouvelle trace, nouvelle racine
    fn cheat(view: &AnchorView, steps: &[Step]) -> AnchorView {
        let mut v = view.clone();
        v.trace_root = trace_root(steps);
        v.utxo_root = steps.last().unwrap().root_after.clone();
        v
    }

    #[test]
    fn un_ancrage_honnete_ne_peut_pas_etre_condamne() {
        let (steps, wits, view) = honest();
        for i in 0..steps.len() {
            assert!(judge(&view, &FraudProof::BadStep { s: sp(&steps, i), witnesses: wits[i].clone() }, &deposit_of).is_err());
            assert!(judge(&view, &FraudProof::BadDeposit { s: sp(&steps, i) }, &deposit_of).is_err());
        }
        for i in 0..steps.len() - 1 {
            assert!(judge(&view, &FraudProof::BadLink { a: sp(&steps, i), b: sp(&steps, i + 1) }, &deposit_of).is_err());
        }
        assert!(judge(&view, &FraudProof::BadFirst { s: sp(&steps, 0) }, &deposit_of).is_err());
        assert!(judge(&view, &FraudProof::BadLast { s: sp(&steps, 3) }, &deposit_of).is_err());
        assert!(judge(&view, &FraudProof::BadExit { s: sp(&steps, 3), j: 0 }, &deposit_of).is_err());

        // Une étape qui n'est pas dans la trace ne prouve rien, même fausse
        let mut ailleurs = sp(&steps, 2); ailleurs.step.root_after.sum += 1;
        assert!(judge(&view, &FraudProof::BadStep { s: ailleurs, witnesses: wits[2].clone() }, &deposit_of).is_err());
    }

    #[test]
    fn chaque_fraude_est_prouvee() {
        let (steps, wits, view) = honest();

        // Racine d'arrivée gonflée dans une étape : jugée par l'étape elle-même
        let mut s = steps.clone(); s[2].root_after.sum += 1;
        let v = cheat(&view, &s);
        assert!(judge(&v, &FraudProof::BadStep { s: sp(&s, 2), witnesses: wits[2].clone() }, &deposit_of).is_ok());
        assert!(judge(&v, &FraudProof::BadLink { a: sp(&s, 2), b: sp(&s, 3) }, &deposit_of).is_ok());

        // Dépôt gonflé : 100 réels sur le L1, 1 000 crédités sur le L2
        let mut s = steps.clone();
        if let StepKind::Deposit { output, .. } = &mut s[0].kind { output.amount = 1_000; }
        assert!(judge(&cheat(&view, &s), &FraudProof::BadDeposit { s: sp(&s, 0) }, &deposit_of).is_ok());

        // Trace qui ne part pas de l'ancrage précédent
        let mut v = view.clone(); v.prev_deposits = 1;
        assert!(judge(&v, &FraudProof::BadFirst { s: sp(&steps, 0) }, &deposit_of).is_ok());

        // Ancrage qui déclare un autre arbre, ou un dépôt oublié, que la dernière étape
        let mut v = view.clone(); v.utxo_root.next_index += 1;
        assert!(judge(&v, &FraudProof::BadLast { s: sp(&steps, 3) }, &deposit_of).is_ok());
        let mut v = view.clone(); v.deposit_count = 3;
        assert!(judge(&v, &FraudProof::BadLast { s: sp(&steps, 3) }, &deposit_of).is_ok());

        // Retrait payé sur le L1 vers une autre adresse, ou un retrait de trop
        let mut v = view.clone(); v.withdrawals[0].stealth_address = format!("kyber.{}", root("R1"));
        assert!(judge(&v, &FraudProof::BadExit { s: sp(&steps, 3), j: 0 }, &deposit_of).is_ok());
        let mut v = view.clone(); v.withdrawals.push(v.withdrawals[0].clone());
        assert!(judge(&v, &FraudProof::BadLast { s: sp(&steps, 3) }, &deposit_of).is_ok());
    }

    #[test]
    fn l_engagement_lie_la_preuve_au_denonciateur() {
        let (steps, _, _) = honest();
        let p = FraudProof::BadFirst { s: sp(&steps, 0) };
        assert_ne!(commitment(&p, "kyber.moi"), commitment(&p, "kyber.voleur"));
        assert_eq!(commitment(&p, "kyber.moi"), commitment(&p, "kyber.moi"));
    }
}
