use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;

const PREFIX: &str = "\0bytes:";

pub fn non_unicode() -> String {
    encode(b"nadir-nonutf8\xff\xfe")
}

pub fn encode(bytes: &[u8]) -> String {
    let mut out = String::from(PREFIX);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn bytes(value: &str) -> Option<Vec<u8>> {
    let hex = value.strip_prefix(PREFIX)?;
    if hex.len() % 2 != 0 {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(hex.get(index..index + 2)?, 16).ok())
        .collect()
}

pub fn decode(value: &str) -> OsString {
    match bytes(value) {
        Some(raw) => OsString::from_vec(raw),
        None => OsString::from(value),
    }
}

pub fn display(value: &str) -> String {
    match bytes(value) {
        Some(raw) => raw.utf8_chunks().fold(String::new(), |mut out, chunk| {
            out.push_str(chunk.valid());
            for byte in chunk.invalid() {
                out.push_str(&format!("\\x{byte:02x}"));
            }
            out
        }),
        None => value.to_owned(),
    }
}

pub fn echo_token(value: &str) -> String {
    match bytes(value) {
        Some(raw) => raw.utf8_chunks().next().map(|chunk| chunk.valid().to_owned()).unwrap_or_default(),
        None => value.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoded_values_round_trip_and_display_their_invalid_bytes() {
        let value = non_unicode();
        assert!(value.starts_with('\0'));
        assert_eq!(decode(&value).into_vec(), b"nadir-nonutf8\xff\xfe");
        assert_eq!(display(&value), "nadir-nonutf8\\xff\\xfe");
        assert_eq!(echo_token(&value), "nadir-nonutf8");
        assert_eq!(decode("dev"), OsString::from("dev"));
        assert_eq!((display("dev"), echo_token("dev")), ("dev".into(), "dev".into()));
        assert_eq!(decode("\0bytes:zz"), OsString::from("\0bytes:zz"));
    }
}
