//! Standard RFC 4648 base64 encoding and decoding without external dependencies.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes arbitrary bytes into standard padded base64.
pub fn encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((triple >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Decodes standard padded base64 into bytes. Returns None on invalid input.
pub fn decode(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (index, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = (index + 1) * 4 == bytes.len();
        let v0 = decode_byte(chunk[0])?;
        let v1 = decode_byte(chunk[1])?;
        out.push((v0 << 2) | (v1 >> 4));
        match (chunk[2], chunk[3]) {
            (b'=', b'=') if is_last => {
                // Trailing bits must be zero in canonical padded base64.
                if (v1 & 0x0f) != 0 {
                    return None;
                }
            }
            (b'=', _) => return None,
            (c2, b'=') if is_last => {
                let v2 = decode_byte(c2)?;
                if (v2 & 0x03) != 0 {
                    return None;
                }
                out.push((v1 << 4) | (v2 >> 2));
            }
            (_, b'=') => return None,
            (c2, c3) => {
                let v2 = decode_byte(c2)?;
                let v3 = decode_byte(c3)?;
                out.push((v1 << 4) | (v2 >> 2));
                out.push((v2 << 6) | v3);
            }
        }
    }
    Some(out)
}

fn decode_byte(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_rfc4648_vectors() {
        let vectors: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
            (&[0, 1, 2, 253, 254, 255], "AAEC/f7/"),
        ];
        for (raw, expected) in vectors {
            assert_eq!(encode(raw), *expected);
            assert_eq!(decode(expected).as_deref(), Some(*raw));
        }
    }

    #[test]
    fn rejects_malformed_base64() {
        for bad in ["abc", "====", "Zg=a", "Zm9v====", "Zm9!", "Zh=="] {
            assert_eq!(decode(bad), None, "{bad}");
        }
    }
}
