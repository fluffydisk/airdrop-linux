use std::fmt::Write as _;

use sha2::{Digest, Sha256};

pub(crate) fn valid_device_key(value: &str) -> bool {
    value.len() == 43
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(crate) fn device_id(secret: &str) -> String {
    hex(&Sha256::digest(secret)[..16])
}

pub(crate) fn valid_request_id(value: &str) -> bool {
    value.len() == 48
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

pub(crate) fn hex(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut encoded, "{byte:02x}").expect("formatting a string cannot fail");
    }
    encoded
}
