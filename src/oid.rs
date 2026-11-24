use std::fmt;

/// A Git SHA-1 object id.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Oid([u8; 20]);

impl Oid {
    /// Parses 40 hex characters (either case).
    pub fn from_hex(hex: &str) -> Option<Self> {
        let bytes = hex.as_bytes();
        if bytes.len() != 40 {
            return None;
        }
        let mut out = [0u8; 20];
        for (index, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
            out[index] = (hex_value(pair[0])? << 4) | hex_value(pair[1])?;
        }
        Some(Self(out))
    }

    /// Returns the Git blob id of `data` (`sha1("blob <len>\0" + data)`).
    pub fn for_blob(data: &[u8]) -> Self {
        let mut hasher = sha1_smol::Sha1::new();
        hasher.update(format!("blob {}\0", data.len()).as_bytes());
        hasher.update(data);
        Self(hasher.digest().bytes())
    }

    /// Returns lowercase hex.
    pub fn to_hex(self) -> String {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(40);
        for byte in self.0 {
            out.push(DIGITS[(byte >> 4) as usize] as char);
            out.push(DIGITS[(byte & 0x0f) as usize] as char);
        }
        out
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

impl fmt::Debug for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Oid({})", self.to_hex())
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// True for a full 40-character lowercase hex commit id.
pub(crate) fn is_full_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::Oid;

    #[test]
    fn hashes_blobs_like_git() {
        assert_eq!(
            Oid::for_blob(b"").to_hex(),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
        assert_eq!(
            Oid::for_blob(b"README.md").to_hex(),
            "42061c01a1c70097d1e4579f29a5adf40abdec95"
        );
    }

    #[test]
    fn round_trips_hex() {
        let hex = "df0c96712a82f809ea6a70a6af30aa30a1f06bdc";
        assert_eq!(Oid::from_hex(hex).unwrap().to_hex(), hex);
        assert!(Oid::from_hex("xyz").is_none());
    }
}
