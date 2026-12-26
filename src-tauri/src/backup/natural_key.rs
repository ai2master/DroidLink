use sha2::{Digest, Sha256};

pub fn normalize_number(input: &str) -> String {
    input.chars().filter(|c| c.is_ascii_digit() || *c == '+').collect()
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    format!("{:x}", hasher.finalize())
}

pub fn contact_natural_key(display_name: &str, phone_numbers_json: &str) -> String {
    let raw: Vec<String> = serde_json::from_str(phone_numbers_json).unwrap_or_default();
    let mut numbers: Vec<String> = raw
        .iter()
        .map(|n| normalize_number(n))
        .filter(|n| !n.is_empty())
        .collect();
    numbers.sort();
    numbers.dedup();
    if numbers.is_empty() {
        format!("name:{}", display_name.trim())
    } else {
        numbers.join(",")
    }
}

pub fn message_natural_key(
    address: &str,
    date: &str,
    date_sent: &str,
    msg_type: i32,
    body: &str,
) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        normalize_number(address),
        date,
        date_sent,
        msg_type,
        sha256_hex(body)
    )
}

pub fn call_log_natural_key(number: &str, date: &str, duration: i64, call_type: i32) -> String {
    format!(
        "{}|{}|{}|{}",
        normalize_number(number),
        date,
        duration,
        call_type
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_to_digits_and_plus() {
        assert_eq!(normalize_number("+86 (138) 0013-8000"), "+8613800138000");
        assert_eq!(normalize_number("abc"), "");
    }

    #[test]
    fn contact_key_uses_sorted_unique_numbers_then_name_fallback() {
        assert_eq!(
            contact_natural_key("Alice", "[\"+86 138-0000-0000\", \"+86 138 0000 0000\", \"010-1234\"]"),
            "+8613800000000,0101234"
        );
        assert_eq!(contact_natural_key("  Bob  ", "[]"), "name:Bob");
    }

    #[test]
    fn message_and_call_log_keys_are_stable() {
        let body_hash = sha256_hex("hello");
        assert_eq!(
            message_natural_key("+86 138-0000-0000", "1000", "900", 1, "hello"),
            format!("+8613800000000|1000|900|1|{}", body_hash)
        );
        assert_eq!(
            call_log_natural_key("+86 138-0000-0000", "1000", 42, 2),
            "+8613800000000|1000|42|2"
        );
    }
}
