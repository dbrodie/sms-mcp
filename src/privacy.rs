//! Redaction for logs and terminal output. Logs never carry message bodies, full phone numbers,
//! tokens or keys: anything that might be one goes through these helpers first.

/// A phone number or other address reduced to its last two characters: `+15551234567` → `…67`.
pub fn mask_address(addr: &str) -> String {
    let chars: Vec<char> = addr.chars().filter(|c| !c.is_whitespace()).collect();
    if chars.len() <= 2 {
        return "…".into();
    }
    let tail: String = chars[chars.len() - 2..].iter().collect();
    format!("…{tail}")
}

/// An account name (e-mail or phone number) reduced to its first character and domain:
/// `jane@outlook.com` → `j…@outlook.com`; a phone number goes through [`mask_address`].
pub fn mask_account(name: &str) -> String {
    match name.split_once('@') {
        Some((user, domain)) => {
            let first = user.chars().next().map(String::from).unwrap_or_default();
            format!("{first}…@{domain}")
        }
        None => mask_address(name),
    }
}

/// A device id (`dcgClientId`, a GUID) shortened to its first 8 characters.
pub fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks() {
        assert_eq!(mask_address("+1 555 123 4567"), "…67");
        assert_eq!(mask_address("12"), "…");
        assert_eq!(mask_account("jane@outlook.com"), "j…@outlook.com");
        assert_eq!(mask_account("+447700900123"), "…23");
        assert_eq!(short_id("0123456789abcdef"), "01234567");
    }
}
