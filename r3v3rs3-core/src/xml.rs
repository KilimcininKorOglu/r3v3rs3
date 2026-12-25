//! The character references of the XML answers that the AWS compatible APIs send.

/// Replaces the predefined entities and the numeric character references of a text. An unknown
/// reference stays as it is.
pub fn unescape(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp_pos) = rest.find('&') {
        out.push_str(&rest[..amp_pos]);
        let after_amp = &rest[amp_pos + 1..];
        if let Some(semi_pos) = after_amp.find(';') {
            let entity = &after_amp[..semi_pos];
            if decode_entity(entity, &mut out) {
                rest = &after_amp[semi_pos + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn decode_entity(entity: &str, out: &mut String) -> bool {
    match entity {
        "amp" => out.push('&'),
        "lt" => out.push('<'),
        "gt" => out.push('>'),
        "quot" => out.push('"'),
        "apos" => out.push('\''),
        _ if entity.starts_with('#') => return decode_numeric_entity(&entity[1..], out),
        _ => return false,
    }
    true
}

fn decode_numeric_entity(num_str: &str, out: &mut String) -> bool {
    let code_point = if let Some(hex) = num_str
        .strip_prefix('x')
        .or_else(|| num_str.strip_prefix('X'))
    {
        u32::from_str_radix(hex, 16).ok()
    } else {
        num_str.parse::<u32>().ok()
    };
    if let Some(ch) = code_point.and_then(char::from_u32) {
        out.push(ch);
        true
    } else {
        false
    }
}
