use super::fuzz::Rng;
use super::text::Alphabet;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TextEdit {
    Insert { at: u32, text: String },
    Delete { at: u32, len: u8 },
    Replace { at: u32, with: char },
    Duplicate { at: u32, len: u8 },
    Flip { at: u32, with: char, or: char },
    Size { bytes: usize },
}

fn sized(text: &str, bytes: usize) -> String {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut resized = text[..end].to_owned();
    resized.push_str(&" ".repeat(bytes - end));
    resized
}

pub(crate) fn flip_edits(alphabet: Alphabet, count: usize, repeat: usize, key: &str) -> Vec<TextEdit> {
    flips(&mut super::text::FlipCount::sweep_rng(key, count, repeat), alphabet, count)
}

pub(crate) fn flips(rng: &mut Rng, alphabet: Alphabet, count: usize) -> Vec<TextEdit> {
    (0..count)
        .map(|_| {
            let at = rng.below(1 << 30) as u32;
            let with = alphabet.pick(rng);
            let or = alphabet.replacement(rng, with);
            TextEdit::Flip { at, with, or }
        })
        .collect()
}

pub(crate) fn apply(text: &str, edits: &[TextEdit]) -> String {
    let mut chars: Vec<char> = text.chars().collect();
    let started_empty = chars.is_empty();
    let mut flipped = std::collections::HashSet::new();
    for edit in edits {
        let len = chars.len();
        match edit {
            TextEdit::Insert { at, text } => {
                let position = *at as usize % (len + 1);
                chars.splice(position..position, text.chars());
            }
            TextEdit::Flip { with, .. } if started_empty => chars.push(*with),
            TextEdit::Size { bytes } => {
                let resized = sized(&chars.iter().collect::<String>(), *bytes);
                chars = resized.chars().collect();
            }
            _ if len == 0 => {}
            TextEdit::Delete { at, len: count } => {
                let start = *at as usize % len;
                let end = (start + usize::from(*count)).min(len);
                chars.drain(start..end);
            }
            TextEdit::Replace { at, with } => {
                chars[*at as usize % len] = *with;
            }
            TextEdit::Duplicate { at, len: count } => {
                let start = *at as usize % len;
                let end = (start + usize::from(*count)).min(len);
                let piece: Vec<char> = chars[start..end].to_vec();
                chars.splice(end..end, piece);
            }
            TextEdit::Flip { .. } if flipped.len() == len => {}
            TextEdit::Flip { at, with, or } => {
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

pub(crate) fn describe(edits: &[TextEdit]) -> String {
    let count = edits.len();
    let plural = if count == 1 { "" } else { "s" };
    if edits.iter().all(|edit| matches!(edit, TextEdit::Flip { .. })) {
        format!("{count} character{plural} flipped")
    } else {
        format!("{count} random edit{plural}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_apply_by_position_modulo_length() {
        let body = r#"{"a":1}"#;
        assert_eq!(apply(body, &[TextEdit::Insert { at: 8, text: "X".into() }]), r#"X{"a":1}"#);
        assert_eq!(apply(body, &[TextEdit::Delete { at: 1, len: 3 }]), "{:1}");
        assert_eq!(apply(body, &[TextEdit::Replace { at: 0, with: '[' }]), r#"["a":1}"#);
        assert_eq!(apply(body, &[TextEdit::Duplicate { at: 5, len: 9 }]), r#"{"a":1}1}"#);
        assert_eq!(apply("", &[TextEdit::Delete { at: 3, len: 2 }, TextEdit::Insert { at: 9, text: "}".into() }]), "}");
    }

    #[test]
    fn flips_change_distinct_characters_of_any_length_and_repeat_by_name() {
        let edits = flip_edits(Alphabet::Base64Url, 3, 2, "verify/body.signature");
        assert_eq!(edits, flip_edits(Alphabet::Base64Url, 3, 2, "verify/body.signature"));
        assert_ne!(edits, flip_edits(Alphabet::Base64Url, 3, 1, "verify/body.signature"));
        let changed = |text: &str| apply(text, &edits).chars().zip(text.chars()).filter(|(left, right)| left != right).count();
        assert_eq!(changed("sig-0001.payload.c2lnbmF0dXJl"), 3);
        assert_eq!(changed("abcdefghij"), 3);
        assert_eq!(changed("ab"), 2);
    }

    #[test]
    fn flips_on_empty_text_write_one_character_each() {
        let edits = flip_edits(Alphabet::Num, 3, 1, "verify/body.signature");
        let written = apply("", &edits);
        assert_eq!(written.chars().count(), 3);
        assert!(written.chars().all(|character| character.is_ascii_digit()), "{written}");
        assert_eq!(written, apply("", &flip_edits(Alphabet::Num, 3, 1, "verify/body.signature")));
    }

    #[test]
    fn a_size_edit_pads_or_cuts_the_text_to_exactly_that_many_bytes() {
        let body = r#"{"title":"ñandú"}"#;
        for bytes in [0, 5, 13, 14, body.len(), body.len() + 1, 100] {
            let sized = apply(body, &[TextEdit::Size { bytes }]);
            assert_eq!(sized.len(), bytes, "{bytes}: {sized:?}");
        }
        assert_eq!(apply(body, &[TextEdit::Size { bytes: body.len() + 3 }]), format!("{body}   "));
        assert!(apply(body, &[TextEdit::Size { bytes: 13 }]).is_char_boundary(12));
        assert_eq!(apply("", &[TextEdit::Size { bytes: 4 }]), "    ");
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

    #[test]
    fn a_description_names_flips_or_random_edits() {
        let flip = TextEdit::Flip { at: 0, with: 'a', or: 'b' };
        assert_eq!(describe(std::slice::from_ref(&flip)), "1 character flipped");
        assert_eq!(describe(&[flip.clone(), flip.clone()]), "2 characters flipped");
        assert_eq!(describe(&[flip, TextEdit::Delete { at: 0, len: 1 }]), "2 random edits");
    }
}
