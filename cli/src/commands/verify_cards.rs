//! Compare a freshly scraped card database against the one it replaces.
//!
//! The check fails when the candidate is missing any card from the baseline,
//! when it holds the same arena ID twice, or when a required set has no cards.
//! It also reports which MTGA cards are still missing so a later
//! `scrape --resume` can fill them in.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

use arenabuddy_core::models::{Card, CardCollection};
use prost::Message;

use super::scrape::{MtgaCard, extract_mtga_cards, find_mtga_database};
use crate::{Error, Result};

/// How many missing cards to list per set before summarizing the rest
const LIST_LIMIT: usize = 25;

/// Coverage of one set that must be present in the candidate
#[derive(Debug, PartialEq, Eq)]
struct RequiredSet {
    code: String,
    in_mtga: usize,
    in_candidate: usize,
    missing: Vec<(i64, String)>,
}

impl RequiredSet {
    fn failure(&self) -> Option<String> {
        if self.in_mtga == 0 {
            Some(format!(
                "set {} has no cards in the MTGA database; open MTGA and let it finish updating",
                self.code
            ))
        } else if self.in_candidate == 0 {
            Some(format!(
                "set {} has {} cards in MTGA but none in the candidate",
                self.code, self.in_mtga
            ))
        } else {
            None
        }
    }
}

#[derive(Debug, Default)]
struct Report {
    baseline: usize,
    candidate: usize,
    lost: Vec<(i64, String, String)>,
    duplicate_ids: Vec<i64>,
    renamed: Vec<(i64, String, String)>,
    added_by_set: BTreeMap<String, usize>,
    mtga_missing_by_set: BTreeMap<String, Vec<(i64, String)>>,
    required: Vec<RequiredSet>,
}

impl Report {
    fn failures(&self) -> Vec<String> {
        let mut failures = Vec::new();
        if !self.lost.is_empty() {
            failures.push(format!(
                "{} baseline cards are missing from the candidate",
                self.lost.len()
            ));
        }
        if !self.duplicate_ids.is_empty() {
            failures.push(format!(
                "{} arena IDs appear more than once in the candidate",
                self.duplicate_ids.len()
            ));
        }
        failures.extend(self.required.iter().filter_map(RequiredSet::failure));
        failures
    }
}

fn build_report(baseline: &[Card], candidate: &[Card], mtga: &[MtgaCard], required_sets: &[String]) -> Report {
    let mut candidate_by_id: HashMap<i64, &Card> = HashMap::with_capacity(candidate.len());
    let mut duplicate_ids = Vec::new();
    for card in candidate {
        if candidate_by_id.insert(card.id, card).is_some() {
            duplicate_ids.push(card.id);
        }
    }
    duplicate_ids.sort_unstable();
    duplicate_ids.dedup();

    let baseline_ids: HashSet<i64> = baseline.iter().map(|card| card.id).collect();

    let mut lost = Vec::new();
    let mut renamed = Vec::new();
    for card in baseline {
        match candidate_by_id.get(&card.id) {
            None => lost.push((card.id, card.set.clone(), card.name.clone())),
            Some(new) if new.name != card.name => renamed.push((card.id, card.name.clone(), new.name.clone())),
            Some(_) => {}
        }
    }
    lost.sort_unstable();
    renamed.sort_unstable();

    let mut added_by_set: BTreeMap<String, usize> = BTreeMap::new();
    for card in candidate_by_id.values().filter(|card| !baseline_ids.contains(&card.id)) {
        *added_by_set.entry(card.set.to_uppercase()).or_default() += 1;
    }

    let mut mtga_missing_by_set: BTreeMap<String, Vec<(i64, String)>> = BTreeMap::new();
    for card in mtga.iter().filter(|card| !candidate_by_id.contains_key(&card.grp_id)) {
        mtga_missing_by_set
            .entry(card.expansion_code.to_uppercase())
            .or_default()
            .push((card.grp_id, card.name.clone()));
    }

    let required = required_sets
        .iter()
        .map(|code| {
            let code = code.to_uppercase();
            let in_set: Vec<&MtgaCard> = mtga
                .iter()
                .filter(|card| card.expansion_code.eq_ignore_ascii_case(&code))
                .collect();
            let in_candidate = in_set
                .iter()
                .filter(|card| candidate_by_id.contains_key(&card.grp_id))
                .count();
            RequiredSet {
                in_mtga: in_set.len(),
                in_candidate,
                missing: mtga_missing_by_set.get(&code).cloned().unwrap_or_default(),
                code,
            }
        })
        .collect();

    Report {
        baseline: baseline.len(),
        candidate: candidate.len(),
        lost,
        duplicate_ids,
        renamed,
        added_by_set,
        mtga_missing_by_set,
        required,
    }
}

fn print_report(report: &Report, mtga_total: usize) {
    println!("Baseline cards:  {}", report.baseline);
    println!("Candidate cards: {}", report.candidate);
    let added: usize = report.added_by_set.values().sum();
    println!("Added cards:     {added}");
    for (set, count) in &report.added_by_set {
        println!("  {set:<8} +{count}");
    }

    println!("\nLost cards (in baseline, not in candidate): {}", report.lost.len());
    for (id, set, name) in report.lost.iter().take(LIST_LIMIT) {
        println!("  {id:>7}  {:<8} {name}", set.to_uppercase());
    }
    print_more(report.lost.len());

    if !report.duplicate_ids.is_empty() {
        println!("\nDuplicate arena IDs in candidate: {:?}", report.duplicate_ids);
    }

    if !report.renamed.is_empty() {
        println!("\nCards whose name changed (check these): {}", report.renamed.len());
        for (id, old, new) in report.renamed.iter().take(LIST_LIMIT) {
            println!("  {id:>7}  {old} -> {new}");
        }
        print_more(report.renamed.len());
    }

    for set in &report.required {
        println!(
            "\nRequired set {}: {}/{} MTGA cards present",
            set.code, set.in_candidate, set.in_mtga
        );
        for (id, name) in &set.missing {
            println!("  missing {id:>7}  {name}");
        }
    }

    let missing_total: usize = report.mtga_missing_by_set.values().map(Vec::len).sum();
    println!("\nMTGA cards not in candidate: {missing_total} of {mtga_total} (by set)");
    let mut by_count: Vec<_> = report.mtga_missing_by_set.iter().collect();
    by_count.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(b.0)));
    for (set, cards) in by_count.iter().take(LIST_LIMIT) {
        println!("  {set:<8} {}", cards.len());
    }
    print_more(by_count.len());
}

fn print_more(total: usize) {
    if total > LIST_LIMIT {
        println!("  ... and {} more", total - LIST_LIMIT);
    }
}

fn read_collection(path: &Path) -> Result<Vec<Card>> {
    let bytes = std::fs::read(path)?;
    let collection = CardCollection::decode(bytes.as_slice())
        .map_err(|err| Error::Invalid(format!("Could not decode {}: {err}", path.display())))?;
    Ok(collection.cards)
}

/// Execute the `VerifyCards` command
pub fn execute(baseline: &Path, candidate: &Path, mtga_path: Option<&PathBuf>, required_sets: &[String]) -> Result<()> {
    let baseline_cards = read_collection(baseline)?;
    let candidate_cards = read_collection(candidate)?;

    let db_path = find_mtga_database(mtga_path)?;
    println!("MTGA database: {}", db_path.display());
    let mtga = extract_mtga_cards(&db_path)?;

    let report = build_report(&baseline_cards, &candidate_cards, &mtga, required_sets);
    print_report(&report, mtga.len());

    let failures = report.failures();
    if failures.is_empty() {
        println!("\nVERIFY PASSED");
        Ok(())
    } else {
        Err(Error::Invalid(format!("VERIFY FAILED: {}", failures.join("; "))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(id: i64, set: &str, name: &str) -> Card {
        Card::new(id, set, name)
    }

    fn mtga(id: i64, set: &str, name: &str) -> MtgaCard {
        MtgaCard {
            grp_id: id,
            expansion_code: set.into(),
            collector_number: "1".into(),
            name: name.into(),
        }
    }

    #[test]
    fn superset_with_new_set_passes() {
        let baseline = vec![card(1, "fdn", "Llanowar Elves"), card(2, "fdn", "Shock")];
        let candidate = vec![
            card(1, "fdn", "Llanowar Elves"),
            card(2, "fdn", "Shock"),
            card(10, "trk", "Kirk"),
        ];
        let mtga_cards = vec![
            mtga(1, "FDN", "Llanowar Elves"),
            mtga(2, "FDN", "Shock"),
            mtga(10, "TRK", "Kirk"),
            mtga(11, "TRK", "Spock"),
        ];
        let report = build_report(&baseline, &candidate, &mtga_cards, &["trk".into()]);

        assert_eq!(report.failures(), Vec::<String>::new());
        assert_eq!(report.added_by_set.get("TRK"), Some(&1));
        assert_eq!(
            report.required,
            vec![RequiredSet {
                code: "TRK".into(),
                in_mtga: 2,
                in_candidate: 1,
                missing: vec![(11, "Spock".into())],
            }]
        );
    }

    #[test]
    fn lost_and_duplicate_cards_fail() {
        let baseline = vec![card(1, "fdn", "Llanowar Elves"), card(2, "fdn", "Shock")];
        let candidate = vec![card(1, "fdn", "Llanowar Elves"), card(1, "fdn", "Llanowar Elves")];
        let report = build_report(&baseline, &candidate, &[], &[]);

        assert_eq!(report.lost, vec![(2, "fdn".into(), "Shock".into())]);
        assert_eq!(report.duplicate_ids, vec![1]);
        assert_eq!(report.failures().len(), 2);
    }

    #[test]
    fn required_set_fails_when_mtga_or_candidate_lacks_it() {
        let baseline = vec![card(1, "fdn", "Shock")];
        let not_downloaded = build_report(&baseline, &baseline, &[mtga(1, "FDN", "Shock")], &["TRK".into()]);
        assert!(not_downloaded.failures()[0].contains("no cards in the MTGA database"));

        let not_scraped = build_report(&baseline, &baseline, &[mtga(10, "TRK", "Kirk")], &["TRK".into()]);
        assert!(not_scraped.failures()[0].contains("none in the candidate"));
    }

    #[test]
    fn renamed_cards_are_reported_but_do_not_fail() {
        let baseline = vec![card(1, "fdn", "Shock")];
        let candidate = vec![card(1, "fdn", "Lightning Bolt")];
        let report = build_report(&baseline, &candidate, &[], &[]);

        assert_eq!(report.renamed, vec![(1, "Shock".into(), "Lightning Bolt".into())]);
        assert_eq!(report.failures(), Vec::<String>::new());
    }
}
