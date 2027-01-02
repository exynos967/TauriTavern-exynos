pub(super) const KEY_CHUNK_LEN: usize = 180;
pub(super) const RECORD_SUFFIX: &str = ".lrec.zst";

const BASE32_LOWER_ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

fn base32_lower_nopad_encode(input: &[u8]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let out_len = (input.len() * 8).div_ceil(5);
    let mut out = Vec::with_capacity(out_len);
    for chunk in input.chunks(5) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        let b3 = *chunk.get(3).unwrap_or(&0);
        let b4 = *chunk.get(4).unwrap_or(&0);

        out.push(BASE32_LOWER_ALPHABET[(b0 >> 3) as usize]);
        out.push(BASE32_LOWER_ALPHABET[(((b0 & 0x07) << 2) | (b1 >> 6)) as usize]);
        if chunk.len() == 1 {
            break;
        }
        out.push(BASE32_LOWER_ALPHABET[((b1 >> 1) & 0x1f) as usize]);
        out.push(BASE32_LOWER_ALPHABET[(((b1 & 0x01) << 4) | (b2 >> 4)) as usize]);
        if chunk.len() == 2 {
            break;
        }
        out.push(BASE32_LOWER_ALPHABET[(((b2 & 0x0f) << 1) | (b3 >> 7)) as usize]);
        if chunk.len() == 3 {
            break;
        }
        out.push(BASE32_LOWER_ALPHABET[((b3 >> 2) & 0x1f) as usize]);
        out.push(BASE32_LOWER_ALPHABET[(((b3 & 0x03) << 3) | (b4 >> 5)) as usize]);
        if chunk.len() == 4 {
            break;
        }
        out.push(BASE32_LOWER_ALPHABET[(b4 & 0x1f) as usize]);
    }
    String::from_utf8(out).expect("RFC 4648 lowercase Base32 is valid ASCII")
}

#[inline]
fn decode_base32_lower_char(byte: u8) -> Option<u8> {
    match byte {
        b'a'..=b'z' => Some(byte - b'a'),
        b'2'..=b'7' => Some(byte - b'2' + 26),
        _ => None,
    }
}

fn base32_lower_nopad_decode(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    if matches!(bytes.len() % 8, 1 | 3 | 6) {
        return None;
    }

    let mut out = Vec::with_capacity((bytes.len() * 5) / 8);
    for chunk in bytes.chunks(8) {
        let mut vals = [0u8; 8];
        for (i, &ch) in chunk.iter().enumerate() {
            vals[i] = decode_base32_lower_char(ch)?;
        }

        match chunk.len() {
            2 => {
                // 10 bits -> 1 byte + 2 trailing bits (must be zero for canonical encoding)
                if (vals[1] & 0x03) != 0 {
                    return None;
                }
                out.push((vals[0] << 3) | (vals[1] >> 2));
            }
            4 => {
                // 20 bits -> 2 bytes + 4 trailing bits (must be zero)
                if (vals[3] & 0x0f) != 0 {
                    return None;
                }
                out.push((vals[0] << 3) | (vals[1] >> 2));
                out.push((vals[1] << 6) | (vals[2] << 1) | (vals[3] >> 4));
            }
            5 => {
                // 25 bits -> 3 bytes + 1 trailing bit (must be zero)
                if (vals[4] & 0x01) != 0 {
                    return None;
                }
                out.push((vals[0] << 3) | (vals[1] >> 2));
                out.push((vals[1] << 6) | (vals[2] << 1) | (vals[3] >> 4));
                out.push((vals[3] << 4) | (vals[4] >> 1));
            }
            7 => {
                // 35 bits -> 4 bytes + 3 trailing bits (must be zero)
                if (vals[6] & 0x07) != 0 {
                    return None;
                }
                out.push((vals[0] << 3) | (vals[1] >> 2));
                out.push((vals[1] << 6) | (vals[2] << 1) | (vals[3] >> 4));
                out.push((vals[3] << 4) | (vals[4] >> 1));
                out.push((vals[4] << 7) | (vals[5] << 2) | (vals[6] >> 3));
            }
            8 => {
                out.push((vals[0] << 3) | (vals[1] >> 2));
                out.push((vals[1] << 6) | (vals[2] << 1) | (vals[3] >> 4));
                out.push((vals[3] << 4) | (vals[4] >> 1));
                out.push((vals[4] << 7) | (vals[5] << 2) | (vals[6] >> 3));
                out.push((vals[6] << 5) | vals[7]);
            }
            _ => return None,
        }
    }
    Some(out)
}

fn encode_key_suffix(key_parts: &[&str]) -> String {
    let json = serde_json::to_string(key_parts).expect("string array serialization never fails");
    let encoded = base32_lower_nopad_encode(json.as_bytes());
    let mut out = String::with_capacity(
        encoded.len() + (encoded.len() / KEY_CHUNK_LEN + 1) * 3 + RECORD_SUFFIX.len(),
    );
    for (idx, chunk) in encoded.as_bytes().chunks(KEY_CHUNK_LEN).enumerate() {
        if idx > 0 {
            out.push('/');
        }
        out.push_str("k_");
        let chunk_str = std::str::from_utf8(chunk).expect("base32 is valid ASCII");
        out.push_str(chunk_str);
    }
    out.push_str(RECORD_SUFFIX);
    out
}

pub(super) fn encode_record_path(domain_prefix: &str, key_parts: &[&str]) -> String {
    let suffix = encode_key_suffix(key_parts);
    format!("{domain_prefix}/{suffix}")
}

pub(super) fn decode_record_key<const N: usize>(rest: &str) -> Option<[String; N]> {
    let body = rest.strip_suffix(RECORD_SUFFIX)?;
    if body.is_empty() {
        return None;
    }

    let segments: Vec<&str> = body.split('/').collect();
    if segments.is_empty() {
        return None;
    }

    let mut b32 = String::with_capacity(body.len());
    let last_idx = segments.len() - 1;
    for (idx, segment) in segments.iter().enumerate() {
        let chunk = segment.strip_prefix("k_")?;
        if chunk.is_empty() || chunk.len() > KEY_CHUNK_LEN {
            return None;
        }
        if idx < last_idx && chunk.len() != KEY_CHUNK_LEN {
            return None;
        }
        b32.push_str(chunk);
    }

    let decoded_bytes = base32_lower_nopad_decode(&b32)?;
    let decoded_str = std::str::from_utf8(&decoded_bytes).ok()?;
    let parts: Vec<String> = serde_json::from_str(decoded_str).ok()?;
    let array: [String; N] = parts.try_into().ok()?;

    // Enforce strict bijectivity so non-canonical base32, uppercase, or whitespace-padded JSON cannot alias.
    let part_refs: Vec<&str> = array.iter().map(String::as_str).collect();
    if encode_key_suffix(&part_refs) != rest {
        return None;
    }
    Some(array)
}
