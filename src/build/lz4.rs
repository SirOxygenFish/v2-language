//! LZ4's block format, both ways: how packed files stand in a program (INTERNALS 23.7). A block is
//! sequences: a token (two lengths of 4 bits; at 15 a length goes on in bytes, until one that isn't
//! 255), literals, and a match: how far back it is (u16) and how long, 4 at least. The last sequence
//! has literals only.

/// The format's rules for a block's end: a match starts this far from it, and the last bytes are literals.
const MATCHES_END: usize = 12;
const LITERALS_END: usize = 5;
const MIN_MATCH: usize = 4;
const FARTHEST: usize = 0xffff;
/// How many earlier places are tried for a match: with 16 Node's program takes 0.42 of its size.
const TRIES: usize = 16;
const NONE: u32 = u32::MAX;

/// The places of a block seen by now, by their next 4 bytes.
struct Seen<'a> {
    from: &'a [u8],
    newest: Vec<u32>,
    /// For each place, the one before it with the same hash.
    before: Vec<u32>,
}

impl Seen<'_> {
    // Here and in the loops around it nothing of std is called for a byte: a debug build, which the
    // tests pack Node with, wouldn't inline it.
    fn hash(&self, at: usize) -> usize {
        let b = self.from;
        let word = b[at] as u32 | (b[at + 1] as u32) << 8 | (b[at + 2] as u32) << 16 | (b[at + 3] as u32) << 24;
        (word.wrapping_mul(2_654_435_761) >> 16) as usize
    }

    fn add(&mut self, at: usize) {
        let h = self.hash(at);
        self.before[at] = self.newest[h];
        self.newest[h] = at as u32;
    }

    /// The longest match for what is at `at`, over `than` bytes: its place and length.
    fn longest(&self, at: usize, than: usize) -> Option<(usize, usize)> {
        let here = &self.from[at..self.from.len() - LITERALS_END];
        let (mut best, mut found) = (than, None);
        let mut place = self.newest[self.hash(at)];
        let mut tries = 0;
        while tries < TRIES && place != NONE && at - place as usize <= FARTHEST && best < here.len() {
            tries += 1;
            let there = &self.from[place as usize..];
            if there[best] == here[best] {
                let n = same(there, here);
                if n > best {
                    (best, found) = (n, Some((place as usize, n)));
                }
            }
            place = self.before[place as usize];
        }
        found
    }
}

/// How many bytes `a` and `b` have in common at their start.
fn same(a: &[u8], b: &[u8]) -> usize {
    let mut n = 0;
    for (x, y) in a.as_chunks().0.iter().zip(b.as_chunks().0) {
        let differ = u64::from_le_bytes(*x) ^ u64::from_le_bytes(*y);
        if differ != 0 {
            return n + differ.trailing_zeros() as usize / 8;
        }
        n += 8;
    }
    n + a[n..].iter().zip(&b[n..]).take_while(|(x, y)| x == y).count()
}

/// `from` (under 4 GB) as a block.
pub fn compress(from: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(from.len() / 2 + 16);
    let mut seen = Seen { from, newest: vec![NONE; 1 << 16], before: vec![NONE; from.len()] };
    let end = (from.len() + 1).saturating_sub(MATCHES_END);
    let (mut at, mut literals) = (0, 0);
    while at < end {
        let mut found = seen.longest(at, MIN_MATCH - 1);
        seen.add(at);
        // A longer one from the next byte on is worth a literal.
        while let Some((_, n)) = found {
            let next = if at + 1 < end { seen.longest(at + 1, n) } else { None };
            if next.is_none() {
                break;
            }
            at += 1;
            seen.add(at);
            found = next;
        }
        let Some((place, n)) = found else {
            at += 1;
            continue;
        };
        sequence(&mut out, &from[literals..at], Some((at - place, n)));
        literals = at + n;
        at += 1;
        let last = literals.min(end);
        while at < last {
            seen.add(at);
            at += 1;
        }
        at = literals;
    }
    sequence(&mut out, &from[literals..], None);
    out
}

/// One sequence; `found` is how far back its match is, and its length.
fn sequence(out: &mut Vec<u8>, literals: &[u8], found: Option<(usize, usize)>) {
    let more = found.map_or(0, |(_, n)| n - MIN_MATCH);
    out.push((literals.len().min(15) << 4 | more.min(15)) as u8);
    let length = |out: &mut Vec<u8>, n: usize| {
        if n >= 15 {
            out.resize(out.len() + (n - 15) / 255, 255);
            out.push(((n - 15) % 255) as u8);
        }
    };
    length(out, literals.len());
    out.extend_from_slice(literals);
    if let Some((back, _)) = found {
        out.extend_from_slice(&(back as u16).to_le_bytes());
        length(out, more);
    }
}

/// The block `from` put into `to`, whose size it has to have. `None`: it isn't such a block.
pub fn expand(from: &[u8], to: &mut [u8]) -> Option<()> {
    let (mut i, mut o) = (0, 0);
    let length = |i: &mut usize, first: u8| {
        let mut n = usize::from(first);
        if n == 15 {
            loop {
                let more = *from.get(*i)?;
                *i += 1;
                n += usize::from(more);
                if more != 255 {
                    break;
                }
            }
        }
        Some(n)
    };
    loop {
        let token = *from.get(i)?;
        i += 1;
        let n = length(&mut i, token >> 4)?;
        to.get_mut(o..o + n)?.copy_from_slice(from.get(i..i + n)?);
        (i, o) = (i + n, o + n);
        if i == from.len() {
            return (o == to.len()).then_some(());
        }
        let back = *from.get(i)? as usize | (*from.get(i + 1)? as usize) << 8;
        i += 2;
        let n = length(&mut i, token & 15)? + MIN_MATCH;
        if back == 0 || back > o || n > to.len() - o {
            return None;
        }
        // A match may go on into itself: what is there of it, copied, doubles it.
        let mut done = 0;
        while done < n {
            let k = (back + done).min(n - done);
            to.copy_within(o - back..o - back + k, o + done);
            done += k;
        }
        o += n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn back(block: &[u8], size: usize) -> Option<Vec<u8>> {
        let mut to = vec![0; size];
        expand(block, &mut to).map(|()| to)
    }

    #[test]
    fn a_block_gives_its_bytes_back() {
        let mut x = 1u32;
        let mut noise = |n: usize, kinds: u32| -> Vec<u8> {
            (0..n).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; (x % kinds) as u8 }).collect()
        };
        // Around each length's limit: a block's end, 15 and 255 in a token's lengths, how far back a match is.
        for n in (0..40).chain(265..295).chain([65_535, 65_536, 65_540, 65_547, 65_560, 200_000]) {
            let unlike = noise(n, 256);
            let far = [&unlike[..], &unlike].concat();
            for data in [vec![7; n], noise(n, 3), (0..n).map(|i| (i % 5) as u8).collect(), far, unlike] {
                assert!(back(&compress(&data), data.len()).as_deref() == Some(&data[..]), "{n}");
            }
        }
        assert!(compress(&[0; 100_000]).len() < 500);
        let unlike = noise(30_000, 256);
        assert!(compress(&unlike).len() > 30_000, "nothing in it repeats");
        assert!(compress(&[&unlike[..], &unlike].concat()).len() < 31_000);
    }

    #[test]
    fn blocks_are_lz4s() {
        // By hand, from the format's description: 1 literal and 19 more of it, then 5 literals.
        let block = [0x1f, b'a', 1, 0, 0, 0x50, b'b', b'c', b'd', b'e', b'f'];
        assert_eq!(back(&block, 25).as_deref(), Some(&b"aaaaaaaaaaaaaaaaaaaabcdef"[..]));
        assert_eq!(compress(b"aaaaaaaaaaaaaaaaaaaabcdef"), block);
        // The last match starts 12 bytes before the end at the latest, and 5 literals end the block.
        assert_eq!(compress(b"abcdabcdefghijk"), [&[0xf0, 0][..], b"abcdabcdefghijk"].concat());
        assert_eq!(compress(b"abcdabcdefghijkl"), [&b"\x40abcd\x04\x00\x80"[..], b"efghijkl"].concat());
        assert_eq!(compress(b"aaaaaaaaaaaaa"), [0x13, b'a', 1, 0, 0x50, b'a', b'a', b'a', b'a', b'a']);
    }

    #[test]
    fn what_is_not_a_block_is_refused() {
        let good = [0x1f, b'a', 1, 0, 0, 0x50, b'b', b'c', b'd', b'e', b'f'];
        for n in 0..good.len() {
            assert_eq!(back(&good[..n], 25), None, "cut at {n}");
        }
        for size in [0, 1, 24, 26] {
            assert_eq!(back(&good, size), None, "{size}");
        }
        for (at, byte) in [(2, 0), (2, 2), (3, 1), (4, 255), (5, 0xf0)] {
            let mut bad = good;
            bad[at] = byte;
            assert_eq!(back(&bad, 25), None, "{at}");
        }
        assert_eq!(back(&[], 0), None);
        assert_eq!(back(&[0], 0), Some(Vec::new()));
    }
}
