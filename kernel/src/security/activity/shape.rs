//! What the content of a file looks like: a text, a known format, or noise.
//!
//! A program that takes files hostage turns them into noise. Three small pieces tell it, two of them at places that a program
//! cannot guess: whoever only spoils a part of each file, to be quick or not to be seen, must not know which parts are safe.

/// Bytes of each piece. Fewer do not tell noise from the rest.
pub const PIECE: usize = 256;
const LEAST: usize = 128;

/// Bytes at the end of the file, where most formats say that they are complete.
pub const END: usize = 64;

/// Bits 0 to 2: which pieces are noise. Bits 3 to 8: what the file begins like. Bit 9: it ends as its format does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape(u16);

/// Nothing, or too little to say.
const NOTHING: u16 = 0;
const TEXT: u16 = 1;
/// Letters and digits without a single space: noise that was written as text (base64).
const CODED: u16 = 2;
const OTHER: u16 = 3;
/// The same byte everywhere.
const BLANK: u16 = 4;
/// From here on, a format that says its name: its place in `FORMATS`. Compressed ones are noise after that name, and nobody
/// has done any harm.
const NAMED: u16 = 5;

const FORMATS: [(usize, &[u8]); 33] = [
    // Archives.
    (0, b"\x1f\x8b\x08"),
    (0, b"PK\x03\x04"),
    (0, b"BZh"),
    (0, b"\xfd7zXZ\0"),
    (0, b"\x28\xb5\x2f\xfd"),
    (0, b"7z\xbc\xaf\x27\x1c"),
    (0, b"Rar!\x1a\x07"),
    (0, b"\x04\x22\x4d\x18"),
    // Pictures.
    (0, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"),
    (0, b"\xff\xd8\xff\xe0"),
    (0, b"\xff\xd8\xff\xe1"),
    (0, b"\xff\xd8\xff\xdb"),
    (0, b"GIF8"),
    (0, b"BM"),
    (0, b"II*\0"),
    (0, b"MM\0*"),
    (8, b"WEBP"),
    (0, b"\x00\x00\x01\x00"),
    // Sound and film.
    (8, b"WAVE"),
    (8, b"AVI "),
    (0, b"ID3"),
    (0, b"OggS"),
    (0, b"fLaC"),
    (4, b"ftyp"),
    (0, b"\x1a\x45\xdf\xa3"),
    // Documents.
    (0, b"%PDF-"),
    (0, b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"),
    (0, b"SQLite format 3\0"),
    (0, b"wOF2"),
    (0, b"\x7fELF"),
    // What people use to protect their own files.
    (0, b"age-encryption.org/v1"),
    (0, b"-----BEGIN PGP MESSAGE-----"),
    (0, b"Salted__"),
];

const IS_COMPLETE: u16 = 1 << 9;

/// What is at the end of a file of these formats. Whoever turns a compressed file into noise and leaves its beginning alone does
/// not change what it looks like, except there.
const ENDS: [(&[u8], &[u8]); 6] = [
    (b"\xff\xd8\xff", b"\xff\xd9"),
    (b"\x89PNG", b"IEND\xae\x42\x60\x82"),
    (b"GIF8", b"\0\x3b"),
    (b"PK\x03\x04", b"PK\x05\x06"),
    (b"%PDF-", b"%%EOF"),
    (b"-----BEGIN PGP MESSAGE-----", b"-----END PGP MESSAGE-----"),
];

fn is_complete(first: &[u8], end: &[u8]) -> bool {
    ENDS.iter().any(|(name, last)| first.starts_with(name) && end.windows(last.len()).any(|bytes| bytes == *last))
}

/// How far from noise: about 255 for noise, thousands for a text or a program. Compressed data without its name is as noise.
fn unevenness(piece: &[u8]) -> u32 {
    let mut seen = [0u16; 256];
    for &byte in piece {
        seen[usize::from(byte)] += 1;
    }
    let squares: u32 = seen.iter().map(|&count| u32::from(count) * u32::from(count)).sum();
    (squares * 256 / piece.len() as u32).saturating_sub(piece.len() as u32)
}

fn is_noise(piece: &[u8]) -> bool {
    // Noise has two bytes out of three that no text has. A coded text has none, and is as even as noise when it is short.
    let strange = piece.iter().filter(|byte| !(b' '..=b'~').contains(byte)).count();
    piece.len() >= LEAST && strange * 3 >= piece.len() && unevenness(piece) < 512
}

fn head_of(piece: &[u8]) -> u16 {
    if let Some(format) = FORMATS.iter().position(|(at, name)| piece.get(*at..).is_some_and(|rest| rest.starts_with(name))) {
        return NAMED + format as u16;
    }
    if piece.len() < LEAST {
        return NOTHING;
    }
    let is_code = |byte: &u8| byte.is_ascii_alphanumeric() || b"+/=-_\n\r".contains(byte);
    if piece.iter().all(is_code) {
        return CODED;
    }
    let controls = piece.iter().filter(|&&byte| byte < b' ' && !b"\n\r\t\x0c\x1b".contains(&byte)).count();
    if controls * 50 <= piece.len() && !is_noise(piece) { TEXT } else { OTHER }
}

impl Shape {
    pub const NOTHING: Self = Self(0);

    /// `pieces`: the beginning of the file, then two others. The same one again for a small file.
    /// `end`: its last bytes.
    pub fn of(pieces: [&[u8]; 3], end: &[u8]) -> Self {
        let noise = pieces.iter().enumerate().fold(0, |bits, (i, piece)| bits | u16::from(is_noise(piece)) << i);
        let first = pieces[0].first();
        let is_blank = pieces.iter().all(|piece| piece.len() >= LEAST && piece.iter().all(|byte| Some(byte) == first));
        let complete = if is_complete(pieces[0], end) { IS_COMPLETE } else { 0 };
        Self(noise | if is_blank { BLANK } else { head_of(pieces[0]) } << 3 | complete)
    }

    fn noise(self) -> u16 {
        self.0 & 7
    }

    fn head(self) -> u16 {
        self.0 >> 3 & 0x3F
    }

    fn says_its_name(self) -> bool {
        self.head() >= NAMED
    }

    /// Nothing in there makes sense any more.
    pub fn is_noise(self) -> bool {
        !self.says_its_name() && (self.noise() == 7 || self.head() == CODED)
    }

    /// A file that made sense has become one that does not.
    pub fn is_spoiled_by(self, now: Self) -> bool {
        if self.head() == NOTHING {
            return false;
        }
        let new_noise = (now.noise() & !self.noise()).count_ones();
        if now.says_its_name() {
            // A format that does not compress has kept its beginning, and nothing else.
            return now.head() == self.head() && self.noise() == 0 && new_noise >= 2;
        }
        let has_lost_its_name = self.says_its_name() && now.noise() & 1 != 0;
        let is_coded = now.head() == CODED && self.head() != CODED;
        let was_clear = self.noise() == 0 && new_noise != 0;
        new_noise >= 2 || was_clear || has_lost_its_name || is_coded
    }

    /// It begins as before, and it is not complete any more. Only said of a file that nobody is writing.
    pub fn is_broken_by(self, now: Self) -> bool {
        self.0 & IS_COMPLETE != 0 && now.0 & IS_COMPLETE == 0 && now.head() == self.head()
    }

    /// Nothing is left of a file that made sense: it is empty, or full of zeros.
    pub fn is_erased_by(self, now: Self) -> bool {
        ![NOTHING, BLANK].contains(&self.head()) && (now == Self::NOTHING || now.head() == BLANK)
    }

    /// Another format in its place: a tool that compresses does it, and a hostage that wears a mask too.
    pub fn is_converted_to(self, now: Self) -> bool {
        self.head() != NOTHING && now.says_its_name() && now.head() != self.head()
    }

    pub fn as_number(self) -> u16 {
        self.0
    }

    pub fn from_number(number: u16) -> Self {
        Self(number)
    }
}

/// Where the two other pieces of a file of `size` bytes are. `secret`: the same for the same file, before and after.
pub fn places(size: usize, secret: u64) -> [usize; 2] {
    let room = size.saturating_sub(PIECE);
    // One in each half, so that they are never both in the part that was left alone.
    let half = room / 2;
    let at = |part: u64| if half == 0 { 0 } else { (part % half as u64) as usize };
    [at(secret >> 32), half + at(secret & 0xFFFF_FFFF)]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Good noise, the same at each run.
    fn noise(size: usize, seed: u64) -> Vec<u8> {
        let mut out = vec![0; size];
        blake3::Hasher::new().update(&seed.to_le_bytes()).finalize_xof().fill(&mut out);
        out
    }

    fn shape(content: &[u8]) -> Shape {
        let piece = |at: usize| &content[at..content.len().min(at + PIECE)];
        let [second, third] = places(content.len(), 0x0123_4567_89AB_CDEF);
        Shape::of([piece(0), piece(second), piece(third)], &content[content.len().saturating_sub(END)..])
    }

    fn text(size: usize) -> Vec<u8> {
        b"The train of 8:42 was late again, so I walked along the river; nobody was there.\n".iter().copied().cycle().take(size).collect()
    }

    fn table(size: usize) -> Vec<u8> {
        (0..).flat_map(|i: u32| [i.to_le_bytes(), (i * 37).to_le_bytes()].concat()).take(size).collect()
    }

    fn as_text(bytes: &[u8]) -> Vec<u8> {
        const CODE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        bytes.iter().map(|byte| CODE[usize::from(byte & 63)]).collect()
    }

    const PICTURE: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    fn named(name: &[u8], size: usize, seed: u64) -> Vec<u8> {
        [name, &noise(size, seed)].concat()
    }

    #[test]
    fn noise_is_told_from_everything_else() {
        for seed in 0..500 {
            for size in [LEAST, 200, 256, 700, 5000] {
                assert!(shape(&noise(size, seed)).is_noise(), "{seed} {size}");
            }
        }
        for content in [text(5000), table(5000), vec![0; 5000], named(b"\x1f\x8b\x08", 5000, 1), named(b"\xff\xd8\xff\xe0", 5000, 2), "日本語の文章です。今日は雨。".repeat(50).into()] {
            assert!(!shape(&content).is_noise(), "{:?}", &content[..20]);
        }
    }

    #[test]
    fn a_hostage_is_seen_whatever_it_was() {
        let files = [text(3000), text(300), table(9000), named(PICTURE, 9000, 1), named(b"%PDF-1.7\n", 9000, 2), named(b"PK\x03\x04", 9000, 3)];
        for (i, file) in files.iter().enumerate() {
            let was = shape(file);
            for seed in 0..100 {
                let hostage = noise(file.len(), 1000 + seed);
                assert!(was.is_spoiled_by(shape(&hostage)), "{i}");
                // Written as text, not to look like noise.
                assert!(was.is_spoiled_by(shape(&as_text(&hostage))), "{i}, coded");
            }
            assert!(!was.is_spoiled_by(was));
        }
        // Only the second half, or all but the beginning: it is enough to lose a file.
        for start in [256, 1500] {
            let mut half = text(300_000);
            let end = half.len();
            half[start..].copy_from_slice(&noise(end - start, 7));
            assert!(shape(&text(300_000)).is_spoiled_by(shape(&half)));
        }
        // The first quarter is left alone: whatever the places, one of them is in the rest.
        for (i, file) in [text(9000), table(9000), [&b"BM"[..], &table(9000)].concat()].iter().enumerate() {
            let mut part = file.clone();
            part[2300..].copy_from_slice(&noise(file.len() - 2300, 8));
            let seen = (0..200u64).filter(|&i| {
                let secret = i.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let look = |content: &[u8]| {
                    let [second, third] = places(content.len(), secret);
                    Shape::of([&content[..PIECE], &content[second..second + PIECE], &content[third..third + PIECE]], &content[content.len() - END..])
                };
                look(file).is_spoiled_by(look(&part))
            });
            assert!(seen.count() >= if i < 2 { 200 } else { 80 }, "{i}");
        }
        // Noise that becomes another noise: only its end tells.
        let whole = [named(b"\xff\xd8\xff\xe0", 9000, 1), b"\xff\xd9".to_vec()].concat();
        let mut part = whole.clone();
        part[2300..].copy_from_slice(&noise(whole.len() - 2300, 0x71));
        assert!(!shape(&whole).is_spoiled_by(shape(&part)) && shape(&whole).is_broken_by(shape(&part)));
        assert!(!shape(&whole).is_broken_by(shape(&whole)) && !shape(&part).is_broken_by(shape(&whole)) && !shape(&whole).is_broken_by(shape(&text(3000))));
        // Zeros, or nothing at all: it is lost too, and nobody will give it back.
        assert!(files.iter().all(|file| [&vec![0; file.len()][..], &[]].iter().all(|now| shape(file).is_erased_by(shape(now)) && !shape(file).is_spoiled_by(shape(now)))));
        assert!(!shape(&[0; 900]).is_erased_by(shape(&[])) && !shape(&[]).is_erased_by(shape(&[])) && !shape(&text(3000)).is_erased_by(shape(&text(10_000))));
        // With the name of a picture in front, it is a picture for whoever looks quickly: that counts too, for less.
        for file in [text(3000), table(3000), named(b"\xff\xd8\xff\xe0", 3000, 1)] {
            assert!(shape(&file).is_converted_to(shape(&named(PICTURE, 3000, 9))));
        }
        // A name that is not followed by what always follows it is not one.
        assert!(shape(&text(3000)).is_spoiled_by(shape(&named(b"\x89PNG\r\n\x1a\n", 3000, 9))));
    }

    #[test]
    fn work_as_usual_spoils_nothing() {
        let new_text = [text(400), b"One more line, and a number: 42.\n".to_vec(), text(2000)].concat();
        for (was, now) in [
            (text(3000), new_text.clone()), (text(3000), Vec::new()), (Vec::new(), noise(3000, 1)), (table(3000), text(3000)), (text(3000), table(3000)),
            (named(b"\xff\xd8\xff\xe0", 3000, 1), named(b"\xff\xd8\xff\xe0", 2500, 2)), (noise(3000, 1), noise(3000, 2)), (b"short".to_vec(), b"shorter".to_vec()),
        ] {
            assert!(!shape(&was).is_spoiled_by(shape(&now)), "{:?} {:?}", shape(&was), shape(&now));
        }
        assert!(!shape(&text(3000)).is_converted_to(shape(&new_text)));
    }

    #[test]
    fn the_pieces_are_inside_the_file() {
        for size in [0, 1, 255, 256, 257, 511, 512, 513, 4096, usize::MAX / 2] {
            for secret in [0, 1, u64::MAX, 0xFFFF_FFFF, 0xDEAD_BEEF_0BAD_F00D] {
                for at in places(size, secret) {
                    assert!(at == 0 || at + PIECE <= size, "{size} {secret:#x}: {at}");
                }
            }
        }
    }
}
