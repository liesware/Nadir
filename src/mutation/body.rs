use super::fuzz::Rng;
use super::text::Alphabet;

const STRUCTURAL: &[char] = &['{', '}', '[', ']', ':', ',', '"', '\\'];

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum BodyEdit {
    Insert { at: u32, text: String },
    Delete { at: u32, len: u8 },
    Replace { at: u32, with: char },
    Duplicate { at: u32, len: u8 },
    Flip { at: u32, with: char, or: char },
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

pub(crate) fn generate(rng: &mut Rng, alphabet: Alphabet, plan: EditPlan) -> Vec<BodyEdit> {
    let max_edits = match plan {
        EditPlan::Mixed { max } => max,
        EditPlan::Flips(plan) => {
            let count = plan.draw(rng);
            return flips(rng, alphabet, count);
        }
    };
    let count = 1 + rng.below(max_edits.max(1));
    (0..count)
        .map(|_| {
            let at = rng.below(1 << 30) as u32;
            match rng.below(4) {
                0 => BodyEdit::Insert { at, text: (0..1 + rng.below(4)).map(|_| character(rng, alphabet)).collect() },
                1 => BodyEdit::Delete { at, len: 1 + rng.below(8) as u8 },
                2 => BodyEdit::Replace { at, with: character(rng, alphabet) },
                _ => BodyEdit::Duplicate { at, len: 1 + rng.below(16) as u8 },
            }
        })
        .collect()
}

pub(crate) fn flip_edits(alphabet: Alphabet, count: usize, repeat: usize, key: &str) -> Vec<BodyEdit> {
    flips(&mut super::text::FlipCount::sweep_rng(key, count, repeat), alphabet, count)
}

fn flips(rng: &mut Rng, alphabet: Alphabet, count: usize) -> Vec<BodyEdit> {
    (0..count)
        .map(|_| {
            let at = rng.below(1 << 30) as u32;
            let with = alphabet.pick(rng);
            let or = alphabet.replacement(rng, with);
            BodyEdit::Flip { at, with, or }
        })
        .collect()
}

pub(crate) fn apply(text: &str, edits: &[BodyEdit]) -> String {
    let mut chars: Vec<char> = text.chars().collect();
    let mut flipped = std::collections::HashSet::new();
    for edit in edits {
        let len = chars.len();
        match edit {
            BodyEdit::Insert { at, text } => {
                let position = *at as usize % (len + 1);
                chars.splice(position..position, text.chars());
            }
            _ if len == 0 => {}
            BodyEdit::Delete { at, len: count } => {
                let start = *at as usize % len;
                let end = (start + usize::from(*count)).min(len);
                chars.drain(start..end);
            }
            BodyEdit::Replace { at, with } => {
                chars[*at as usize % len] = *with;
            }
            BodyEdit::Duplicate { at, len: count } => {
                let start = *at as usize % len;
                let end = (start + usize::from(*count)).min(len);
                let piece: Vec<char> = chars[start..end].to_vec();
                chars.splice(end..end, piece);
            }
            BodyEdit::Flip { .. } if flipped.len() == len => {}
            BodyEdit::Flip { at, with, or } => {
                let mut position = *at as usize % len;
                while !flipped.insert(position) {
                    position = (position + 1) % len;
                }
                chars[position] = if chars[position] == *with { *or } else { *with };
            }
        }
    }
    chars.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_apply_by_position_modulo_length_and_regenerate_from_the_seed() {
        let body = r#"{"a":1}"#;
        assert_eq!(apply(body, &[BodyEdit::Insert { at: 8, text: "X".into() }]), r#"X{"a":1}"#);
        assert_eq!(apply(body, &[BodyEdit::Delete { at: 1, len: 3 }]), "{:1}");
        assert_eq!(apply(body, &[BodyEdit::Replace { at: 0, with: '[' }]), r#"["a":1}"#);
        assert_eq!(apply(body, &[BodyEdit::Duplicate { at: 5, len: 9 }]), r#"{"a":1}1}"#);
        assert_eq!(apply("", &[BodyEdit::Delete { at: 3, len: 2 }, BodyEdit::Insert { at: 9, text: "}".into() }]), "}");

        let first = generate(&mut Rng::for_case(5, 2), Alphabet::Raw, EditPlan::Mixed { max: 4 });
        assert_eq!(first, generate(&mut Rng::for_case(5, 2), Alphabet::Raw, EditPlan::Mixed { max: 4 }));
        assert!((1..=4).contains(&first.len()));
        let inserted: String = (0..200)
            .flat_map(|iteration| generate(&mut Rng::for_case(1, iteration), Alphabet::Alpha, EditPlan::Mixed { max: 4 }))
            .filter_map(|edit| match edit {
                BodyEdit::Insert { text, .. } => Some(text),
                BodyEdit::Replace { with, .. } => Some(with.to_string()),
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
        assert_eq!(apply("", &all), "");
    }

    #[test]
    fn swept_flip_edits_replace_exactly_their_count_and_repeat_from_their_name() {
        let text = "0123456789abcdef";
        for count in 1..=4 {
            for repeat in 1..=3 {
                let edits = flip_edits(Alphabet::Hex, count, repeat, "app/body");
                let flipped = apply(text, &edits);
                assert_eq!(flipped.chars().zip(text.chars()).filter(|(new, old)| new != old).count(), count);
                assert_eq!(edits, flip_edits(Alphabet::Hex, count, repeat, "app/body"));
            }
        }
    }
}
