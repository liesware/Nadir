use super::edit::TextEdit;
use super::fuzz::Rng;
use super::text::Alphabet;

const STRUCTURAL: &[char] = &['{', '}', '[', ']', ':', ',', '"', '\\'];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum BodyCase {
    Flips { count: usize, repeat: usize },
    Size { bytes: usize },
}

pub(crate) fn sizes_description(byte_sizes: &[usize]) -> Option<String> {
    (!byte_sizes.is_empty()).then(|| {
        let sizes: Vec<String> = byte_sizes.iter().map(usize::to_string).collect();
        format!("sizes {} bytes", sizes.join(", "))
    })
}

pub(crate) fn plan_description(plan: EditPlan) -> String {
    match plan {
        EditPlan::Mixed { max } => format!("random edits, 1 to {max} per case"),
        EditPlan::Flips(flips) => flips.description("per case"),
    }
}

impl BodyCase {
    pub(crate) fn name(self) -> String {
        match self {
            Self::Flips { count, repeat } => super::text::sweep_case_name(count, repeat),
            Self::Size { bytes } => format!("size {bytes}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EditPlan {
    Mixed { max: usize },
    Flips(super::text::FlipCount),
}

fn character(rng: &mut Rng, alphabet: Alphabet) -> char {
    if rng.below(2) == 0 {
        STRUCTURAL[rng.below(STRUCTURAL.len())]
    } else {
        alphabet.pick(rng)
    }
}

pub(crate) fn generate(rng: &mut Rng, alphabet: Alphabet, plan: EditPlan) -> Vec<TextEdit> {
    let max_edits = match plan {
        EditPlan::Mixed { max } => max,
        EditPlan::Flips(plan) => {
            let count = plan.draw(rng);
            return super::edit::flips(rng, alphabet, count);
        }
    };
    let count = 1 + rng.below(max_edits.max(1));
    (0..count)
        .map(|_| {
            let at = rng.below(1 << 30) as u32;
            match rng.below(4) {
                0 => TextEdit::Insert { at, text: (0..1 + rng.below(4)).map(|_| character(rng, alphabet)).collect() },
                1 => TextEdit::Delete { at, len: 1 + rng.below(8) as u8 },
                2 => TextEdit::Replace { at, with: character(rng, alphabet) },
                _ => TextEdit::Duplicate { at, len: 1 + rng.below(16) as u8 },
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutation::edit::apply;

    #[test]
    fn mixed_edits_regenerate_from_the_seed_and_insert_json_structure() {
        let first = generate(&mut Rng::for_case(5, 2), Alphabet::Raw, EditPlan::Mixed { max: 4 });
        assert_eq!(first, generate(&mut Rng::for_case(5, 2), Alphabet::Raw, EditPlan::Mixed { max: 4 }));
        assert!((1..=4).contains(&first.len()));
        let inserted: String = (0..200)
            .flat_map(|iteration| generate(&mut Rng::for_case(1, iteration), Alphabet::Alpha, EditPlan::Mixed { max: 4 }))
            .filter_map(|edit| match edit {
                TextEdit::Insert { text, .. } => Some(text),
                TextEdit::Replace { with, .. } => Some(with.to_string()),
                _ => None,
            })
            .collect();
        assert!(inserted.contains('{') && inserted.contains('"') && inserted.chars().any(|c| c.is_ascii_alphabetic()));
    }

    #[test]
    fn flips_replace_exactly_that_many_distinct_characters() {
        let text = "0123456789abcdef";
        for iteration in 0..200 {
            let edits = generate(&mut Rng::for_case(3, iteration), Alphabet::Hex, EditPlan::Flips(super::super::text::FlipCount { min: 3, max: 3, each: None }));
            let flipped = apply(text, &edits);
            assert_eq!(flipped.chars().count(), text.chars().count());
            assert_eq!(flipped.chars().zip(text.chars()).filter(|(new, old)| new != old).count(), 3, "{flipped}");
            assert!(flipped.chars().all(|character| Alphabet::Hex.contains(character)));
        }
        let all = generate(&mut Rng::for_case(1, 1), Alphabet::Num, EditPlan::Flips(super::super::text::FlipCount { min: 9, max: 9, each: None }));
        assert_eq!(apply("ab", &all).chars().filter(char::is_ascii_digit).count(), 2);
    }

    #[test]
    fn body_case_records_keep_reading_the_flips_shape() {
        let flips: BodyCase = serde_json::from_value(serde_json::json!({"count": 3, "repeat": 2})).unwrap();
        assert_eq!(flips, BodyCase::Flips { count: 3, repeat: 2 });
        let size: BodyCase = serde_json::from_value(serde_json::json!({"bytes": 2097152})).unwrap();
        assert_eq!(size.name(), "size 2097152");
    }
}
