//! Percent-encoding of the values that go into a URL.

/// Encodes every byte but the unreserved characters (RFC 3986 section 2.3), so the value fits a
/// query value and a path segment.
pub fn encode(value: &str) -> String {
    let mut escaped = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                escaped.push(byte as char)
            }
            _ => escaped.push_str(&format!("%{byte:02X}")),
        }
    }
    escaped
}
