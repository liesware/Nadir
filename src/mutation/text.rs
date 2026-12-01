use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use sha2::{Digest, Sha256};

use super::fuzz::Rng;

pub(crate) const MAX_TEXT_CHARS: usize = 4096;
const MAX_CORPUS_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Alphabet {
    Alpha,
    Alphanum,
    Raw,
    HeaderRaw,
    Num,
    EnvRaw,
    Hex,
    Base64Url,
}

const ALPHA: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const ALPHANUM: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const DIGITS: &[u8] = b"0123456789";
const HEX: &[u8] = b"0123456789abcdef";
const BASE64URL: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

const RAW_UNICODE: &[char] = &[
    '\u{00A0}',
    '\u{00E9}',
    '\u{00F1}',
    '\u{00DF}',
    '\u{0130}',
    '\u{03A9}',
    '\u{0416}',
    '\u{05D0}',
    '\u{0627}',
    '\u{0301}',
    '\u{200B}',
    '\u{200D}',
    '\u{202E}',
    '\u{2028}',
    '\u{2029}',
    '\u{FEFF}',
    '\u{FFFD}',
    '\u{FFFF}',
    '\u{4E2D}',
    '\u{65E5}',
    '\u{D55C}',
    '\u{FF21}',
    '\u{1F600}',
    '\u{1F525}',
    '\u{1D400}',
    '\u{10FFFF}',
];

pub(crate) fn header_safe(character: char) -> bool {
    character == '\t' || !character.is_control()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transport {
    Text,
    Header,
    Env,
}

impl Alphabet {
    pub(crate) fn parse(name: &str, transport: Transport) -> Option<Self> {
        Some(match (name, transport) {
            ("alpha", _) => Self::Alpha,
            ("alphanum" | "alphanumeric", _) => Self::Alphanum,
            ("num", _) => Self::Num,
            ("hex", _) => Self::Hex,
            ("base64url", _) => Self::Base64Url,
            ("raw", Transport::Text) => Self::Raw,
            ("raw", Transport::Header) => Self::HeaderRaw,
            ("raw", Transport::Env) => Self::EnvRaw,
            _ => return None,
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Alpha => "alpha",
            Self::Alphanum => "alphanum",
            Self::Num => "num",
            Self::Raw | Self::HeaderRaw | Self::EnvRaw => "raw",
            Self::Hex => "hex",
            Self::Base64Url => "base64url",
        }
    }

    pub(crate) fn pick(self, rng: &mut Rng) -> char {
        match self {
            Self::Alpha => char::from(ALPHA[rng.below(ALPHA.len())]),
            Self::Alphanum => char::from(ALPHANUM[rng.below(ALPHANUM.len())]),
            Self::Raw => match rng.below(10) {
                0..=4 => char::from(0x20 + rng.below(0x5F) as u8),
                5 | 6 => match rng.below(33) {
                    32 => '\u{7F}',
                    control => char::from(control as u8),
                },
                _ => RAW_UNICODE[rng.below(RAW_UNICODE.len())],
            },
            Self::HeaderRaw => match rng.below(10) {
                0..=5 => char::from(0x20 + rng.below(0x5F) as u8),
                6 => '\t',
                _ => RAW_UNICODE[rng.below(RAW_UNICODE.len())],
            },
            Self::Num => char::from(DIGITS[rng.below(DIGITS.len())]),
            Self::Hex => char::from(HEX[rng.below(HEX.len())]),
            Self::Base64Url => char::from(BASE64URL[rng.below(BASE64URL.len())]),
            Self::EnvRaw => match rng.below(10) {
                0..=4 => char::from(0x20 + rng.below(0x5F) as u8),
                5 | 6 => match rng.below(32) {
                    31 => '\u{7F}',
                    control => char::from(control as u8 + 1),
                },
                _ => RAW_UNICODE[rng.below(RAW_UNICODE.len())],
            },
        }
    }

    pub(crate) fn contains(self, character: char) -> bool {
        match self {
            Self::Alpha => character.is_ascii_alphabetic(),
            Self::Alphanum => character.is_ascii_alphanumeric(),
            Self::Raw => true,
            Self::HeaderRaw => header_safe(character),
            Self::Num => character.is_ascii_digit(),
            Self::EnvRaw => character != '\0',
            Self::Hex => character.is_ascii_digit() || ('a'..='f').contains(&character),
            Self::Base64Url => character.is_ascii_alphanumeric() || character == '-' || character == '_',
        }
    }

    pub(crate) fn equivalent(self, left: char, right: char) -> bool {
        match self {
            Self::Hex => left.eq_ignore_ascii_case(&right),
            _ => left == right,
        }
    }

    pub(crate) fn replacement(self, rng: &mut Rng, original: char) -> char {
        loop {
            let candidate = self.pick(rng);
            if !self.equivalent(candidate, original) {
                return candidate;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextLength {
    Bounds { below: usize, above: usize, max: usize },
    NearBaseline,
    Short,
    Flips(FlipCount),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FlipCount {
    pub(crate) min: usize,
    pub(crate) max: usize,
    pub(crate) each: Option<usize>,
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

impl FlipCount {
    pub(crate) fn draw(self, rng: &mut Rng) -> usize {
        if self.min == self.max { self.min } else { self.min + rng.below(self.max - self.min + 1) }
    }

    pub(crate) fn sweep(self) -> Vec<(usize, usize)> {
        let Some(each) = self.each else { return Vec::new() };
        (self.min..=self.max).flat_map(|count| (1..=each).map(move |repeat| (count, repeat))).collect()
    }

    pub(crate) fn sweep_rng(key: &str, count: usize, repeat: usize) -> Rng {
        let seed = key.bytes().fold(FNV_OFFSET, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME));
        Rng::for_case(seed, ((count as u64) << 16) | repeat as u64)
    }

    pub(crate) fn description(self, scope: &str) -> String {
        let plural = if self.max == 1 { "" } else { "s" };
        let count = if self.min == self.max { self.min.to_string() } else { format!("{} to {}", self.min, self.max) };
        let replaces = format!("replaces {count} character{plural} {scope}");
        match self.each {
            Some(each) => format!("{replaces}, {each} case{} each", if each == 1 { "" } else { "s" }),
            None => replaces,
        }
    }
}

pub(crate) fn sweep_case_name(count: usize, repeat: usize) -> String {
    format!("flips {count} #{repeat}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TextGenerator {
    pub(crate) alphabet: Alphabet,
    pub(crate) length: TextLength,
}

const NEAR_BASELINE_MAX_CHARS: usize = 256;
const SHORT_MAX_CHARS: usize = 64;

impl TextGenerator {
    pub(crate) fn bounded(alphabet: Alphabet, below: usize, above: usize, max: usize) -> Self {
        Self { alphabet, length: TextLength::Bounds { below, above, max } }
    }

    pub(crate) fn bounds(self) -> Option<(usize, usize, usize)> {
        match self.length {
            TextLength::Bounds { below, above, max } => Some((below, above, max)),
            TextLength::NearBaseline | TextLength::Short | TextLength::Flips(_) => None,
        }
    }

    pub(crate) fn generate(self, rng: &mut Rng, seed_text: &str, baseline: Option<&str>) -> String {
        let length = match self.length {
            TextLength::Bounds { below, above, max } => return self.extend(rng, seed_text, below, above, max),
            TextLength::NearBaseline => {
                let baseline_length = baseline.map_or(0, |text| text.len().min(NEAR_BASELINE_MAX_CHARS));
                match rng.below(8) {
                    0 => 0,
                    1 => baseline_length.saturating_sub(1),
                    2 => baseline_length,
                    3 => (baseline_length + 1).min(NEAR_BASELINE_MAX_CHARS),
                    4 => NEAR_BASELINE_MAX_CHARS,
                    _ => rng.below(NEAR_BASELINE_MAX_CHARS + 1),
                }
            }
            TextLength::Short => 1 + rng.below(SHORT_MAX_CHARS),
            TextLength::Flips(flips) => {
                let count = flips.draw(rng);
                return self.flip(rng, baseline.unwrap_or_default(), count);
            }
        };
        (0..length).map(|_| self.alphabet.pick(rng)).collect()
    }

    pub(crate) fn max_chars(self) -> Option<usize> {
        match self.length {
            TextLength::Bounds { max, .. } => Some(max),
            TextLength::NearBaseline => Some(NEAR_BASELINE_MAX_CHARS),
            TextLength::Short => Some(SHORT_MAX_CHARS),
            TextLength::Flips(_) => None,
        }
    }

    pub(crate) fn flips(self) -> Option<FlipCount> {
        match self.length {
            TextLength::Flips(flips) => Some(flips),
            _ => None,
        }
    }

    pub(crate) fn flip_sweep(self, original: &str, key: &str) -> Vec<(usize, usize, String)> {
        let Some(flips) = self.flips() else { return Vec::new() };
        flips
            .sweep()
            .into_iter()
            .map(|(count, repeat)| (count, repeat, self.flip(&mut FlipCount::sweep_rng(key, count, repeat), original, count)))
            .collect()
    }

    fn flip(self, rng: &mut Rng, original: &str, count: usize) -> String {
        let mut chars: Vec<char> = original.chars().collect();
        if chars.is_empty() {
            return (0..count).map(|_| self.alphabet.pick(rng)).collect();
        }
        let mut positions: Vec<usize> = (0..chars.len()).collect();
        for slot in 0..count.min(chars.len()) {
            let pick = slot + rng.below(positions.len() - slot);
            positions.swap(slot, pick);
            let position = positions[slot];
            chars[position] = self.alphabet.replacement(rng, chars[position]);
        }
        chars.into_iter().collect()
    }

    fn extend(self, rng: &mut Rng, seed_text: &str, below: usize, above: usize, max: usize) -> String {
        let length = if rng.below(2) == 0 { rng.below(below) } else { above + 1 + rng.below(max - above) };
        let mut output: String = seed_text
            .chars()
            .filter(|character| self.alphabet.contains(*character))
            .take(length)
            .collect();
        for _ in output.chars().count()..length {
            output.push(self.alphabet.pick(rng));
        }
        output
    }
}

#[derive(Debug, Clone)]
pub struct Corpus {
    pub(crate) field: String,
    pub(crate) repetitions: u16,
    pub(crate) sha256: String,
    pub(crate) generator: Option<(TextGenerator, u64)>,
    lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CorpusCaseRef {
    pub step_id: String,
    pub field: String,
    pub corpus_index: usize,
    pub iteration: u16,
    pub line: usize,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
}

impl Corpus {
    pub(crate) fn load(
        path: &Path,
        field: String,
        repetitions: u16,
        generator: Option<(TextGenerator, u64)>,
    ) -> io::Result<Self> {
        if !path.metadata()?.is_file() {
            return Err(invalid("corpus must be a regular file"));
        }
        let file = File::open(path)?;
        let mut bytes = Vec::new();
        file.take((MAX_CORPUS_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_CORPUS_BYTES {
            return Err(invalid("corpus exceeds 1 MiB"));
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| invalid("corpus must be UTF-8"))?;
        let lines: Vec<_> = text.lines().map(str::to_owned).collect();
        if lines.is_empty() {
            return Err(invalid("corpus has no lines"));
        }
        for (index, line) in lines.iter().enumerate() {
            if line.chars().count() > MAX_TEXT_CHARS {
                return Err(invalid(format!(
                    "corpus line {} exceeds {MAX_TEXT_CHARS} characters",
                    index + 1
                )));
            }
            if !line
                .chars()
                .all(|character| character.is_alphanumeric() || matches!(character, ' ' | '\t'))
            {
                return Err(invalid(format!(
                    "corpus line {} requires letters, digits, or horizontal whitespace",
                    index + 1
                )));
            }
        }
        Ok(Self {
            field,
            repetitions,
            sha256: format!("{:x}", Sha256::digest(&bytes)),
            generator,
            lines,
        })
    }

    pub(crate) fn entry(&self, iteration: u16) -> (usize, String) {
        let index = usize::from(iteration) % self.lines.len();
        let line = &self.lines[index];
        let value = match self.generator {
            Some((generator, seed)) => {
                generator.generate(&mut Rng::for_case(seed, u64::from(iteration)), line, None)
            }
            None => line.clone(),
        };
        (index + 1, value)
    }

    pub(crate) fn case(
        &self,
        step_id: &str,
        corpus_index: usize,
        iteration: u16,
    ) -> (CorpusCaseRef, crate::experiment::types::ReplacementValue) {
        let (line, value) = self.entry(iteration);
        let reference = CorpusCaseRef {
            step_id: step_id.into(),
            field: self.field.clone(),
            corpus_index,
            iteration,
            line,
            sha256: self.sha256.clone(),
            seed: self.generator.map(|(_, seed)| seed),
        };
        (
            reference,
            crate::experiment::types::ReplacementValue::JsonString(value),
        )
    }
}

pub(crate) fn load_value_lines(path: &Path, allow_nul: bool) -> io::Result<(Vec<String>, String)> {
    if !path.metadata()?.is_file() {
        return Err(invalid("value file must be a regular file"));
    }
    let mut bytes = Vec::new();
    File::open(path)?.take((MAX_CORPUS_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_CORPUS_BYTES {
        return Err(invalid("value file exceeds 1 MiB"));
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| invalid("value file must be UTF-8"))?;
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    if lines.is_empty() {
        return Err(invalid("value file has no lines"));
    }
    for (index, line) in lines.iter().enumerate() {
        if line.chars().count() > MAX_TEXT_CHARS {
            return Err(invalid(format!("line {} exceeds {MAX_TEXT_CHARS} characters", index + 1)));
        }
        if !allow_nul && line.contains('\0') {
            return Err(invalid(format!("line {} contains NUL, which an environment value cannot carry", index + 1)));
        }
    }
    Ok((lines, format!("{:x}", Sha256::digest(&bytes))))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_alphabets_never_produce_nul() {
        let mut rng = Rng::for_case(7, 0);
        let raw: String = (0..20_000).map(|_| Alphabet::EnvRaw.pick(&mut rng)).collect();
        assert!(!raw.contains('\0'));
        assert!(raw.chars().any(|character| character.is_control()), "controls are still probed");
        assert!(raw.contains('\u{7F}') && raw.contains('\u{1}') && raw.contains('\u{1F}'));
        let digits: String = (0..200).map(|_| Alphabet::Num.pick(&mut rng)).collect();
        assert!(digits.chars().all(|character| character.is_ascii_digit()));
        assert_eq!((Alphabet::Num.name(), Alphabet::EnvRaw.name()), ("num", "raw"));
    }

    #[test]
    fn value_files_keep_blank_lines_and_reject_nul() {
        let dir = std::env::temp_dir().join(format!("nadir-lines-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("values.txt");
        std::fs::write(&file, "../etc\r\n\n; rm -rf /\n").unwrap();
        let (lines, sha) = load_value_lines(&file, false).unwrap();
        assert_eq!(lines, ["../etc", "", "; rm -rf /"]);
        assert_eq!(sha.len(), 64);
        std::fs::write(&file, "ok\nbad\0value\n").unwrap();
        assert!(load_value_lines(&file, false).unwrap_err().to_string().contains("line 2 contains NUL"));
        assert_eq!(load_value_lines(&file, true).unwrap().0, ["ok", "bad\0value"]);
        std::fs::write(&file, "").unwrap();
        assert!(load_value_lines(&file, false).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn seeded_text_has_equal_length_sides_and_the_selected_alphabet() {
        for alphabet in [Alphabet::Alpha, Alphabet::Alphanum] {
            let generator = TextGenerator::bounded(alphabet, 4, 8, 20);
            let shorter = (0..1000)
                .filter(|iteration| {
                    let generated = generator.generate(&mut Rng::for_case(7, *iteration), "Seed99", None);
                    let replay = generator.generate(&mut Rng::for_case(7, *iteration), "Seed99", None);
                    assert_eq!(generated, replay);
                    assert!(generated.chars().all(|character| alphabet.contains(character)));
                    assert!(generated.len() < 4 || (9..=20).contains(&generated.len()));
                    generated.len() < 4
                })
                .count();
            assert!((450..=550).contains(&shorter), "{shorter}");
        }
    }

    #[test]
    fn a_flip_range_draws_every_count_and_a_sweep_walks_them_in_order() {
        let original = "0123456789abcdef";
        let changed = |value: &str| value.chars().zip(original.chars()).filter(|(a, b)| a != b).count();
        let range = TextGenerator { alphabet: Alphabet::Hex, length: TextLength::Flips(FlipCount { min: 2, max: 4, each: None }) };
        let counts: std::collections::BTreeSet<usize> =
            (0..300).map(|iteration| changed(&range.generate(&mut Rng::for_case(5, iteration), "", Some(original)))).collect();
        assert_eq!(counts.into_iter().collect::<Vec<_>>(), [2, 3, 4]);

        let sweep = TextGenerator { alphabet: Alphabet::Hex, length: TextLength::Flips(FlipCount { min: 1, max: 3, each: Some(2) }) };
        let cases = sweep.flip_sweep(original, "step/body.token");
        let shape: Vec<(usize, usize)> = cases.iter().map(|(count, repeat, _)| (*count, *repeat)).collect();
        assert_eq!(shape, [(1, 1), (1, 2), (2, 1), (2, 2), (3, 1), (3, 2)]);
        for (count, _, value) in &cases {
            assert_eq!(changed(value), *count, "{value}");
        }
        assert_eq!(cases, sweep.flip_sweep(original, "step/body.token"));
        assert_ne!(cases, sweep.flip_sweep(original, "step/body.other"));
        assert!(range.flip_sweep(original, "k").is_empty());

        assert_eq!(FlipCount { min: 2, max: 2, each: None }.description("of the original"), "replaces 2 characters of the original");
        assert_eq!(FlipCount { min: 1, max: 1, each: None }.description("per case"), "replaces 1 character per case");
        assert_eq!(
            FlipCount { min: 1, max: 5, each: Some(3) }.description("of the original"),
            "replaces 1 to 5 characters of the original, 3 cases each"
        );
    }

    #[test]
    fn flips_replace_that_many_characters_of_the_original_with_different_ones() {
        let flip = |alphabet, count, original: &str, iteration| {
            TextGenerator { alphabet, length: TextLength::Flips(FlipCount { min: count, max: count, each: None }) }
                .generate(&mut Rng::for_case(9, iteration), "", Some(original))
        };
        let changed = |left: &str, right: &str| left.chars().zip(right.chars()).filter(|(a, b)| a != b).count();
        let original = "0123456789abcdef0123456789abcdef";
        for iteration in 0..300 {
            let flipped = flip(Alphabet::Hex, 3, original, iteration);
            assert_eq!(flipped.len(), original.len());
            assert_eq!(changed(&flipped, original), 3, "{flipped}");
            assert!(flipped.chars().all(|character| Alphabet::Hex.contains(character)));
            assert_eq!(flipped, flip(Alphabet::Hex, 3, original, iteration));
            let upper = flip(Alphabet::Hex, 1, "ABCDEF", iteration);
            let position = upper.chars().zip("ABCDEF".chars()).position(|(a, b)| a != b).unwrap();
            assert!(!upper[position..=position].eq_ignore_ascii_case(&"ABCDEF"[position..=position]), "{upper}");
            let encoded = flip(Alphabet::Base64Url, 2, "eyJhbGciOiJFZERTQSJ9", iteration);
            assert!(encoded.chars().all(|character| Alphabet::Base64Url.contains(character)));
        }
        assert_eq!(changed(&flip(Alphabet::Num, 9, "abc", 1), "abc"), 3);
        assert_eq!(flip(Alphabet::Num, 4, "", 1).chars().filter(char::is_ascii_digit).count(), 4);
    }

    #[test]
    fn raw_text_counts_characters_and_mixes_ascii_controls_and_unicode() {
        let generator = TextGenerator::bounded(Alphabet::Raw, 64, 64, 256);
        let (mut controls, mut non_ascii, mut punctuation) = (0, 0, 0);
        for iteration in 0..500 {
            let generated = generator.generate(&mut Rng::for_case(1, iteration), "", None);
            assert_eq!(generated, generator.generate(&mut Rng::for_case(1, iteration), "", None));
            let length = generated.chars().count();
            assert!(length < 64 || (65..=256).contains(&length), "{length}");
            controls += generated.chars().filter(char::is_ascii_control).count();
            non_ascii += generated.chars().filter(|character| !character.is_ascii()).count();
            punctuation += generated.chars().filter(char::is_ascii_punctuation).count();
        }
        assert!(controls > 0 && non_ascii > 0 && punctuation > 0);
        let value = serde_json::Value::String(generator.generate(&mut Rng::for_case(1, 3), "", None));
        let encoded = serde_json::to_string(&value).unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&encoded).unwrap(), value);
    }

    #[test]
    fn raw_keeps_the_whole_seed_prefix() {
        let generator = TextGenerator::bounded(Alphabet::Raw, 3, 3, 10);
        for iteration in 0..50 {
            let generated = generator.generate(&mut Rng::for_case(2, iteration), "a-b!", None);
            let prefix: String = "a-b!".chars().take(generated.chars().count()).collect();
            assert!(generated.starts_with(&prefix), "{generated:?}");
        }
    }

    #[test]
    fn header_raw_text_never_has_controls() {
        let generator = TextGenerator::bounded(Alphabet::HeaderRaw, 8, 8, 64);
        let mut non_ascii = 0;
        for iteration in 0..300 {
            let generated = generator.generate(&mut Rng::for_case(4, iteration), "", None);
            assert_eq!(generated, generator.generate(&mut Rng::for_case(4, iteration), "", None));
            assert!(generated.chars().all(header_safe), "{generated:?}");
            assert!(http::HeaderValue::from_str(&generated).is_ok(), "{generated:?}");
            let length = generated.chars().count();
            assert!(length < 8 || (9..=64).contains(&length));
            non_ascii += generated.chars().filter(|character| !character.is_ascii()).count();
        }
        assert!(non_ascii > 0);
    }
}
