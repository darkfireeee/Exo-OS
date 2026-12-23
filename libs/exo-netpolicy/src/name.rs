//! Host-name normalisation and Pact name patterns.

/// Longest host name in presentation form (RFC 1035 §2.3.4, without the root dot).
pub const NAME_MAX: usize = 253;
const LABEL_MAX: usize = 63;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameError {
    Empty,
    TooLong,
    BadLabel,
    BadChar,
}

/// A normalised host name: lowercase ASCII, no trailing dot, valid labels.
#[derive(Clone, Copy)]
pub struct HostName {
    buf: [u8; NAME_MAX],
    len: usize,
}

impl HostName {
    /// Normalises `input` (one trailing dot allowed, ASCII case folded).
    ///
    /// Labels are 1..=63 bytes of `[a-z0-9_-]`, never starting or ending with `-`.
    /// `_` is accepted because service names (`_dns.resolver.arpa`) use it.
    pub fn parse(input: &[u8]) -> Result<Self, NameError> {
        let input = input.strip_suffix(b".").unwrap_or(input);
        if input.is_empty() {
            return Err(NameError::Empty);
        }
        if input.len() > NAME_MAX {
            return Err(NameError::TooLong);
        }
        let mut buf = [0u8; NAME_MAX];
        let mut label_len = 0usize;
        let mut prev = b'.';
        for (i, &raw) in input.iter().enumerate() {
            let b = raw.to_ascii_lowercase();
            if b == b'.' {
                if label_len == 0 || prev == b'-' {
                    return Err(NameError::BadLabel);
                }
                label_len = 0;
            } else {
                let ok = b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_';
                if !ok {
                    return Err(NameError::BadChar);
                }
                if label_len == 0 && b == b'-' {
                    return Err(NameError::BadLabel);
                }
                label_len += 1;
                if label_len > LABEL_MAX {
                    return Err(NameError::BadLabel);
                }
            }
            buf[i] = b;
            prev = b;
        }
        if label_len == 0 || prev == b'-' {
            return Err(NameError::BadLabel);
        }
        Ok(Self {
            buf,
            len: input.len(),
        })
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// Labels from left to right.
    pub fn labels(&self) -> impl Iterator<Item = &[u8]> {
        self.as_bytes().split(|&b| b == b'.')
    }
}

impl core::fmt::Debug for HostName {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(core::str::from_utf8(self.as_bytes()).unwrap_or("<non-ascii>"))
    }
}

impl PartialEq for HostName {
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for HostName {}

/// Is `pattern` a valid Pact name pattern?
///
/// Forms: `*` (any name), `*.suffix` (any name with at least one label before
/// `suffix`, at any depth — `*.example.org` does NOT match `example.org`), or an
/// exact host name. Patterns must already be lowercase.
pub fn pattern_is_valid(pattern: &[u8]) -> bool {
    if pattern == b"*" {
        return true;
    }
    let body = pattern.strip_prefix(b"*.").unwrap_or(pattern);
    match HostName::parse(body) {
        Ok(h) => h.as_bytes() == body,
        Err(_) => false,
    }
}

/// Does normalised `name` match `pattern` (see [`pattern_is_valid`])?
pub fn pattern_matches(pattern: &[u8], name: &HostName) -> bool {
    let name = name.as_bytes();
    if pattern == b"*" {
        return true;
    }
    if let Some(suffix) = pattern.strip_prefix(b"*.") {
        return name.len() > suffix.len() + 1
            && name.ends_with(suffix)
            && name[name.len() - suffix.len() - 1] == b'.';
    }
    pattern == name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalises_case_and_trailing_dot() {
        let h = HostName::parse(b"WWW.Example.ORG.").unwrap();
        assert_eq!(h.as_bytes(), b"www.example.org");
        assert_eq!(h.labels().count(), 3);
    }

    #[test]
    fn rejects_bad_names() {
        assert_eq!(HostName::parse(b"").unwrap_err(), NameError::Empty);
        assert_eq!(HostName::parse(b".").unwrap_err(), NameError::Empty);
        assert_eq!(HostName::parse(b"a..b").unwrap_err(), NameError::BadLabel);
        assert_eq!(HostName::parse(b"-a.b").unwrap_err(), NameError::BadLabel);
        assert_eq!(HostName::parse(b"a-.b").unwrap_err(), NameError::BadLabel);
        assert_eq!(HostName::parse(b"a.b-").unwrap_err(), NameError::BadLabel);
        assert_eq!(HostName::parse(b"a b").unwrap_err(), NameError::BadChar);
        assert_eq!(HostName::parse(b"a\0b").unwrap_err(), NameError::BadChar);
        assert_eq!(
            HostName::parse(b"\xc3\xa9.fr").unwrap_err(),
            NameError::BadChar
        );
        let long_label = [b'a'; 64];
        assert_eq!(
            HostName::parse(&long_label).unwrap_err(),
            NameError::BadLabel
        );
        let mut long = [b'a'; 254];
        for i in (63..254).step_by(64) {
            long[i] = b'.';
        }
        assert_eq!(HostName::parse(&long).unwrap_err(), NameError::TooLong);
    }

    #[test]
    fn accepts_max_length_name() {
        let mut name = [b'a'; 253];
        for i in (63..253).step_by(64) {
            name[i] = b'.';
        }
        assert_eq!(HostName::parse(&name).unwrap().as_bytes().len(), 253);
    }

    #[test]
    fn wildcard_needs_a_label_before_the_suffix() {
        let n = |s: &[u8]| HostName::parse(s).unwrap();
        assert!(pattern_matches(b"*.example.org", &n(b"www.example.org")));
        assert!(pattern_matches(b"*.example.org", &n(b"a.b.example.org")));
        assert!(!pattern_matches(b"*.example.org", &n(b"example.org")));
        assert!(!pattern_matches(b"*.example.org", &n(b"badexample.org")));
        assert!(pattern_matches(b"example.org", &n(b"EXAMPLE.org")));
        assert!(!pattern_matches(b"example.org", &n(b"www.example.org")));
        assert!(pattern_matches(b"*", &n(b"anything.at.all")));
    }

    #[test]
    fn pattern_validation() {
        assert!(pattern_is_valid(b"*"));
        assert!(pattern_is_valid(b"*.example.org"));
        assert!(pattern_is_valid(b"dns.quad9.net"));
        assert!(!pattern_is_valid(b"*example.org"));
        assert!(!pattern_is_valid(b"www.*.org"));
        assert!(!pattern_is_valid(b"Example.org"));
        assert!(!pattern_is_valid(b"*."));
        assert!(!pattern_is_valid(b""));
    }
}
