//! Code-point positions in strings (INTERNALS 5.4).
//!
//! User-visible string positions are code-point indexes. An 8-slot round-robin cache of
//! `CharIndex` keeps `s[i]`, `len(s)`, slices and `index_of` from being O(n) per call.

use super::value::{Str, WeakStr};

/// Strings shorter than this are counted directly, without an index.
const SHORT: usize = 64;
/// One mark every this many chars.
const STEP: usize = 64;

/// `s.find(sub)`. A short text is walked: making `str::find`'s searcher takes longer.
pub fn find(s: &str, sub: &str) -> Option<usize> {
    let (text, part) = (s.as_bytes(), sub.as_bytes());
    let Some((first, rest)) = part.split_first().filter(|_| text.len() < SHORT) else { return s.find(sub) };
    let last = text.len().checked_sub(part.len())?;
    (0..=last).find(|&i| text[i] == *first && text[i + 1..].starts_with(rest))
}

/// `s.contains(sub)`, a short text walked too. In a long one `str::contains` compares 16 places at a time,
/// which `str::find` doesn't.
pub fn holds(s: &str, sub: &str) -> bool {
    if s.len() < SHORT { find(s, sub).is_some() } else { s.contains(sub) }
}

struct CharIndex {
    /// The indexed string; the `Weak` keeps the allocation, so its address can't be reused, and
    /// it stops `s += piece` from growing the string in place, which would make the entry wrong.
    s: WeakStr,
    ascii: bool,
    chars: usize,
    /// Byte offsets of chars 0, 64, 128, …
    marks: Vec<usize>,
}

#[derive(Default)]
pub struct CharCache {
    slots: [Option<CharIndex>; 8],
    next: usize,
    /// The slot last used, and how many times in a row.
    last: usize,
    again: u32,
    /// The text's address of two of the strings with an entry that are all ASCII (0: none), for machine
    /// code, and the one to replace next. While the entry is there, no other string has that address.
    ascii: [usize; 2],
    turn: usize,
}

impl CharCache {
    /// `ascii`, for machine code (stencils.c `letter`).
    pub fn known(&self) -> *const [usize; 2] {
        &self.ascii
    }

    fn index(&mut self, s: &Str) -> &CharIndex {
        let i = self.entry(s);
        let ix = self.slots[i].as_ref().expect("an entry");
        let ptr = ix.s.addr();
        if ix.ascii && !self.ascii.contains(&ptr) {
            self.ascii[self.turn] = ptr;
            self.turn ^= 1;
        }
        ix
    }

    /// The slot of the string's entry, made if there is none.
    fn entry(&mut self, s: &Str) -> usize {
        let ptr = s.addr();
        // A loop over one string finds its entry at once, all but every 64th time.
        if self.again < 64 && matches!(&self.slots[self.last], Some(ix) if ix.s.addr() == ptr) {
            self.again += 1;
            return self.last;
        }
        self.again = 0;
        // A `Weak` keeps the whole allocation, so an entry for a string no one holds any more
        // goes now, and its memory with it.
        for i in 0..self.slots.len() {
            if self.slots[i].as_ref().is_some_and(|ix| !ix.s.alive()) {
                self.forget(i);
            }
        }
        if let Some(i) = self.slots.iter().position(|slot| matches!(slot, Some(ix) if ix.s.addr() == ptr)) {
            self.last = i;
            return i;
        }
        let ascii = s.is_ascii();
        let (chars, marks) = if ascii {
            (s.len(), Vec::new())
        } else {
            let mut marks = Vec::with_capacity(s.len() / STEP + 1);
            let mut n = 0;
            for (b, _) in s.char_indices() {
                if n % STEP == 0 {
                    marks.push(b);
                }
                n += 1;
            }
            (n, marks)
        };
        let i = self.next;
        self.next = (self.next + 1) % self.slots.len();
        self.forget(i);
        self.slots[i] = Some(CharIndex { s: s.downgrade(), ascii, chars, marks });
        self.last = i;
        i
    }

    /// Slot `i` emptied: its string's address may be another's from now on.
    fn forget(&mut self, i: usize) {
        if let Some(ix) = self.slots[i].take() {
            for a in &mut self.ascii {
                if *a == ix.s.addr() {
                    *a = 0;
                }
            }
        }
    }

    /// The number of chars.
    pub fn len(&mut self, s: &Str) -> usize {
        if let Some(n) = s.grown_chars() {
            return n;
        }
        if s.len() < SHORT {
            return s.chars().count();
        }
        self.index(s).chars
    }

    /// The byte offset of char `i` (`i >= len` gives `s.len()`).
    pub fn byte_of(&mut self, s: &Str, i: usize) -> usize {
        // A grown string all ASCII: no entry, so its next append can go in place.
        if s.grown_chars() == Some(s.len()) {
            return i.min(s.len());
        }
        if s.len() < SHORT {
            return s.char_indices().nth(i).map_or(s.len(), |(b, _)| b);
        }
        let ix = self.index(s);
        if i >= ix.chars {
            return s.len();
        }
        if ix.ascii {
            return i;
        }
        let start = ix.marks[i / STEP];
        s[start..].char_indices().nth(i % STEP).map_or(s.len(), |(b, _)| start + b)
    }

    /// `s[i]`, `None` out of range.
    pub fn char_at(&mut self, s: &Str, i: i64) -> Option<Str> {
        let ascii = s.grown_chars() == Some(s.len()) || if s.len() < SHORT { s.is_ascii() } else { self.index(s).ascii };
        if ascii {
            let n = super::methods::normalize(i, s.len())?;
            return Some(Str::char(s.as_bytes()[n] as char));
        }
        let n = super::methods::normalize(i, self.len(s))?;
        s[self.byte_of(s, n)..].chars().next().map(Str::char)
    }

    /// The char index at byte offset `b` (a char boundary).
    pub fn char_of(&mut self, s: &Str, b: usize) -> usize {
        if s.grown_chars() == Some(s.len()) {
            return b;
        }
        if s.len() < SHORT {
            return s[..b].chars().count();
        }
        let ix = self.index(s);
        if ix.ascii {
            return b;
        }
        let k = ix.marks.partition_point(|&m| m <= b) - 1;
        k * STEP + s[ix.marks[k]..b].chars().count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_finds_what_str_find_does() {
        let mut texts = vec![String::new()];
        for from in 0.. {
            let Some(t) = texts.get(from).filter(|t| t.chars().count() < 5).cloned() else { break };
            texts.extend(["a", "b", "é"].map(|c| t.clone() + c));
        }
        let pad = "ab".repeat(SHORT);
        for s in &texts {
            for sub in texts.iter().filter(|t| t.chars().count() < 4) {
                assert_eq!(find(s, sub), s.find(&**sub), "{s:?} {sub:?}");
            }
            for long in [format!("{pad}{s}"), format!("{}{s}", &pad[..SHORT - 1 - s.len()]), format!("{}{s}", &pad[..SHORT - s.len()])] {
                assert_eq!(find(&long, "éb"), long.find("éb"), "{long:?}");
            }
        }
    }

    #[test]
    fn a_dropped_string_doesnt_stay_in_the_cache() {
        let mut cache = CharCache::default();
        let big: Str = "x".repeat(1000).into();
        assert_eq!(cache.len(&big), 1000);
        drop(big);
        let other: Str = "y".repeat(1000).into();
        cache.len(&other);
        // Each entry left points at a live string; the dropped one's allocation went with its entry.
        assert!(cache.slots.iter().flatten().all(|ix| ix.s.alive()));
        assert_eq!(cache.slots.iter().flatten().count(), 1);
    }

    #[test]
    fn a_grown_strings_kept_count_matches_a_plain_char_walk() {
        // 10.7: the count a grown string keeps, through in-place appends, appends that copy
        // (another holder), and a fixed string's first append.
        let mut cache = CharCache::default();
        let mut s: Str = "pré".into();
        let mut plain = String::from("pré");
        let mut held = Vec::new();
        for (i, piece) in ["a", "é", "€😀", "", "xyz", "😀"].iter().cycle().take(600).enumerate() {
            if i % 50 == 0 {
                held.push((s.clone(), plain.clone()));
            }
            s.append(piece);
            plain.push_str(piece);
            let n = plain.chars().count();
            assert_eq!((s.grown_chars(), cache.len(&s)), (Some(n), n), "{i}");
            let k = n / 2;
            let b = plain.char_indices().nth(k).map_or(plain.len(), |(b, _)| b);
            assert_eq!((cache.byte_of(&s, k), cache.char_of(&s, b), cache.byte_of(&s, n + 3)), (b, k, plain.len()), "{i}");
        }
        for (h, text) in &held {
            assert_eq!((&**h, cache.len(h)), (text.as_str(), text.chars().count()));
        }
        let mut t: Str = "".into();
        for _ in 0..300 {
            t.append("x");
        }
        assert_eq!((cache.len(&t), cache.byte_of(&t, 299), cache.byte_of(&t, 400), cache.char_of(&t, 120)), (300, 299, 300, 120));
    }

    #[test]
    fn positions_match_a_plain_char_walk() {
        let mut cache = CharCache::default();
        for text in ["", "héllo", &"aé€😀".repeat(100), &"x".repeat(300), &format!("{}é", "a".repeat(200))] {
            let s: Str = text.into();
            let chars: Vec<(usize, char)> = text.char_indices().collect();
            assert_eq!(cache.len(&s), chars.len());
            for (i, (b, _)) in chars.iter().enumerate() {
                assert_eq!(cache.byte_of(&s, i), *b, "{text:?} char {i}");
                assert_eq!(cache.char_of(&s, *b), i, "{text:?} byte {b}");
            }
            assert_eq!(cache.byte_of(&s, chars.len()), text.len());
            assert_eq!(cache.char_of(&s, text.len()), chars.len());
        }
    }

    #[test]
    fn the_cache_tells_strings_apart() {
        let mut cache = CharCache::default();
        let a: Str = "é".repeat(100).into();
        let b: Str = "aé".repeat(100).into();
        assert_eq!((cache.len(&a), cache.len(&b)), (100, 200));
        for k in 0..20 {
            let s: Str = "€".repeat(70 + k).into();
            assert_eq!(cache.len(&s), 70 + k);
        }
        assert_eq!(cache.byte_of(&a, 3), 6);
    }
}
