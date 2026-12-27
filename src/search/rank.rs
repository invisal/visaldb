//! How well a document matches a query, as `ts_rank` of PostgreSQL calculates it.
//!
//! The steps are those of `tsrank.c`, with numbers of the same size, so that the results
//! are the same to the last digit. A term counts more the more often the document has it,
//! and for `&` and a phrase, the closer the terms are to each other.

use super::{
    query::{Lookup, Query},
    vector::{MAX_POSITION, Vector},
};

/// What each word counts. PostgreSQL has four weights, of which all our words have the lowest.
const WEIGHT: f32 = 0.1;

/// Bits of the last argument of `ts_rank`. Each divides the rank by something.
const BY_LOG_LENGTH: i64 = 1;
const BY_LENGTH: i64 = 2;
const BY_TERMS: i64 = 8;
const BY_LOG_TERMS: i64 = 16;
const BY_ITSELF: i64 = 32;

/// Returns the rank of a document for a query. `normalization` says what to divide it by,
/// as in PostgreSQL.
pub fn rank(vector: &Vector, query: &Query, normalization: i64) -> f32 {
    if vector.count() == 0 {
        return 0.0;
    }
    let terms = query.terms();
    let mut rank = match query {
        Query::And(..) | Query::Phrase(..) if terms.len() >= 2 => rank_all(vector, &terms),
        _ => rank_any(vector, &terms),
    };
    if rank < 0.0 {
        rank = 1e-20;
    }
    let count = vector.count();
    let words = || -> usize {
        let terms = vector.terms();
        terms.map(|(_, positions)| positions.len().max(1)).sum()
    };
    let log = |number: usize| ((number + 1) as f64).ln() / 2.0_f64.ln();
    if normalization & BY_LOG_LENGTH != 0 {
        rank = (f64::from(rank) / log(words())) as f32;
    }
    if normalization & BY_LENGTH != 0 {
        rank /= words() as f32;
    }
    if normalization & BY_TERMS != 0 {
        rank /= count as f32;
    }
    if normalization & BY_LOG_TERMS != 0 {
        rank = (f64::from(rank) / log(count)) as f32;
    }
    if normalization & BY_ITSELF != 0 {
        rank /= rank + 1.0;
    }
    rank
}

/// Returns the positions of each term of the document that a term of the query finds. One
/// without positions counts as one word at no position.
fn found<'v>(vector: &'v Vector, term: &'v Lookup) -> Vec<&'v [u16]> {
    match term.is_prefix {
        true => {
            let found = vector.starting_with(&term.text);
            found.map(|(_, positions)| positions).collect()
        }
        false => vector.positions(&term.text).into_iter().collect(),
    }
}

/// The rank for terms of which any can be there: each adds what its words count.
fn rank_any(vector: &Vector, terms: &[Lookup]) -> f32 {
    let mut rank: f32 = 0.0;
    for term in terms {
        for positions in found(vector, term) {
            let words = positions.len().max(1);
            // The first word counts fully, the second a fourth, the third a ninth.
            let mut sum: f32 = 0.0;
            for number in 1..=words {
                sum += WEIGHT / (number * number) as f32;
            }
            // All have the same weight, so the first is the heaviest. Its own share is
            // taken out again, as PostgreSQL does.
            let part = WEIGHT + sum - WEIGHT / 1.0;
            rank = (f64::from(rank) + f64::from(part) / 1.64493406685) as f32;
        }
    }
    if !terms.is_empty() {
        rank /= terms.len() as f32;
    }
    rank
}

/// The rank for terms that all have to be there: each pair of words of two terms adds
/// more the closer they are.
fn rank_all(vector: &Vector, terms: &[Lookup]) -> f32 {
    const NO_POSITION: &[u16] = &[MAX_POSITION];
    let mut rank: f32 = -1.0;
    // The positions of the last term of the document that each term of the query found,
    // and whether they are known.
    let mut seen: Vec<Option<(&[u16], bool)>> = vec![None; terms.len()];
    for (number, term) in terms.iter().enumerate() {
        for positions in found(vector, term) {
            let (positions, is_known) = match positions.is_empty() {
                true => (NO_POSITION, false),
                false => (positions, true),
            };
            seen[number] = Some((positions, is_known));
            for (other, other_is_known) in seen[..number].iter().flatten() {
                for position in positions {
                    for other_position in *other {
                        let mut distance = position.abs_diff(*other_position);
                        if distance == 0 && is_known && *other_is_known {
                            continue;
                        }
                        if distance == 0 {
                            distance = MAX_POSITION + 1;
                        }
                        let product = WEIGHT * WEIGHT * closeness(distance);
                        let pair = f64::from(product).sqrt() as f32;
                        rank = match rank < 0.0 {
                            true => pair,
                            false => {
                                (1.0 - (1.0 - f64::from(rank)) * (1.0 - f64::from(pair))) as f32
                            }
                        };
                    }
                }
            }
        }
    }
    rank
}

/// Returns what two words count that are this far from each other: nearly 1 for neighbors,
/// and nothing from about 10 words on.
fn closeness(distance: u16) -> f32 {
    if distance > 100 {
        return 1e-30;
    }
    let distance = f64::from(f32::from(distance));
    (1.0 / (1.005 + 0.05 * (distance / 1.5 - 2.0).exp())) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranked(vector: &str, query: &str, normalization: i64) -> String {
        let vector = Vector::parse(vector).unwrap();
        let query = Query::parse(query).unwrap().unwrap();
        rank(&vector, &query, normalization).to_string()
    }

    #[test]
    fn ranks_are_those_of_postgresql() {
        // Each was compared with `ts_rank` of PostgreSQL 17.
        let cat = "fat:2,11 cat:3 rat:12";
        for (query, expected) in [
            ("fat & rat", "0.13493292"),
            ("dog", "0"),
            ("fat", "0.075990885"),
            ("fat | dog", "0.037995443"),
            ("fat <-> cat", "0.15717629"),
            ("!fat", "0.075990885"),
            ("fa:* & c:*", "0.15717629"),
            ("fat & cat & rat", "0.30862746"),
            ("(fat | dog) & rat", "0.13493292"),
        ] {
            assert_eq!(ranked(cat, query, 0), expected, "{query}");
        }
        assert_eq!(ranked("fat cat", "fat & cat", 0), "0.0000000000000001");
        assert_eq!(ranked("fat cat", "fat | cat", 0), "0.06079271");
        assert_eq!(ranked("", "fat", 0), "0");
    }

    #[test]
    fn a_rank_can_be_divided_by_the_size_of_the_document() {
        let cat = "fat:2,11 cat:3 rat:12";
        for (normalization, expected) in [
            (1, "0.058112446"),
            (2, "0.03373323"),
            (8, "0.04497764"),
            (16, "0.06746646"),
            (32, "0.11889066"),
            (63, "0.002415503"),
        ] {
            assert_eq!(
                ranked(cat, "fat & rat", normalization),
                expected,
                "{normalization}"
            );
        }
    }
}
