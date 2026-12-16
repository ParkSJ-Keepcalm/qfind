use crate::segment::{room, NONE};
use std::collections::HashMap;

pub(crate) const PAGE: usize = 4096;

struct Page {
    bits: [u64; PAGE / 64],
    ranks: [u16; PAGE / 64],
    values: Vec<u32>,
}

impl Default for Page {
    fn default() -> Self { Self { bits: [0; PAGE / 64], ranks: [0; PAGE / 64], values: Vec::new() } }
}

fn indices(p: usize, words: &[u64]) -> impl Iterator<Item = usize> + '_ {
    words.iter().enumerate().flat_map(move |(word, &bits)| {
        let mut bits = bits;
        std::iter::from_fn(move || {
            if bits == 0 { return None; }
            let i = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            Some(p * PAGE + word * 64 + i)
        })
    })
}

#[derive(Default)]
pub(crate) struct Offsets(Vec<Page>);

impl Offsets {
    #[inline]
    pub fn get(&self, i: usize) -> u32 {
        let Some(page) = self.0.get(i / PAGE) else { return NONE };
        let word = i % PAGE / 64;
        let bit = 1u64 << (i % 64);
        let bits = page.bits[word];
        if bits & bit == 0 { return NONE; }
        page.values[page.ranks[word] as usize + (bits & (bit - 1)).count_ones() as usize]
    }

    pub fn set(&mut self, i: usize, value: u32) {
        let p = i / PAGE;
        if p >= self.0.len() {
            if value == NONE { return; }
            self.0.resize_with(p + 1, Page::default);
        }
        let page = &mut self.0[p];
        let word = i % PAGE / 64;
        let bit = 1u64 << (i % 64);
        let bits = page.bits[word];
        let rank = page.ranks[word] as usize + (bits & (bit - 1)).count_ones() as usize;
        match (bits & bit != 0, value == NONE) {
            (true, false) => page.values[rank] = value,
            (true, true) => {
                page.values.remove(rank);
                page.bits[word] ^= bit;
                for r in &mut page.ranks[word + 1..] { *r -= 1; }
            }
            (false, false) => {
                page.values.insert(rank, value);
                page.bits[word] |= bit;
                for r in &mut page.ranks[word + 1..] { *r += 1; }
            }
            (false, true) => {}
        }
    }

    // A batch starts at a page boundary and arrives in item order.
    pub fn append_page(&mut self, entries: &[u32]) {
        let mut page = Page { values: Vec::with_capacity(entries.iter().filter(|&&x| x != NONE).count()), ..Page::default() };
        for (word, chunk) in entries.chunks(64).enumerate() {
            page.ranks[word] = page.values.len() as u16;
            for (i, &off) in chunk.iter().enumerate() {
                if off != NONE {
                    page.bits[word] |= 1 << i;
                    page.values.push(off);
                }
            }
        }
        page.ranks[entries.len().div_ceil(64)..].fill(page.values.len() as u16);
        self.0.push(page);
    }

    pub fn entries(&self) -> impl Iterator<Item = (usize, u32)> + '_ {
        self.0.iter().enumerate().flat_map(|(p, page)| {
            indices(p, &page.bits).zip(page.values.iter().copied())
        })
    }

    pub fn entries_mut(&mut self) -> impl Iterator<Item = (usize, &mut u32)> + '_ {
        self.0.iter_mut().enumerate().flat_map(|(p, page)| indices(p, &page.bits).zip(&mut page.values))
    }

    pub fn heap_bytes(&self) -> (usize, usize) {
        let page = std::mem::size_of::<Page>();
        self.0.iter().fold((self.0.len() * page, self.0.capacity() * page), |(len, cap), p| {
            (len + p.values.len() * 4, cap + p.values.capacity() * 4)
        })
    }

    pub fn shrink_to_fit(&mut self) {
        while self.0.last().is_some_and(|p| p.values.is_empty()) { self.0.pop(); }
        self.0.shrink_to_fit();
        for p in &mut self.0 { p.values.shrink_to_fit(); }
    }
}

// The preceding end is the next name's start. Renames keep the original
// ends intact so only the changed slot needs an override.
#[derive(Default)]
struct NameBlock {
    base: u32,
    ends: [u16; 17],
    edits: u16,
}

#[derive(Default)]
pub(crate) struct Names {
    blocks: Vec<NameBlock>,
    len: usize,
    other: HashMap<usize, (u32, u16)>,
}

impl Names {
    pub fn with_capacity(n: usize) -> Self {
        Self { blocks: Vec::with_capacity(n.div_ceil(16)), ..Self::default() }
    }

    #[inline]
    pub fn get(&self, i: usize) -> (usize, usize) {
        let b = &self.blocks[i / 16];
        let slot = i % 16;
        if b.edits & (1 << slot) != 0 {
            let (off, len) = self.other[&i];
            return (off as usize, len as usize);
        }
        let start = b.ends[slot] as usize;
        (b.base as usize + start, b.ends[slot + 1] as usize - start)
    }

    pub fn set(&mut self, i: usize, off: u32, len: u16) {
        self.blocks[i / 16].edits |= 1 << (i % 16);
        self.other.insert(i, (off, len));
    }

    pub fn push(&mut self, off: u32, len: u16) {
        let i = self.len;
        let slot = i % 16;
        if slot == 0 {
            if self.blocks.len() == self.blocks.capacity() {
                self.blocks.reserve_exact((self.blocks.len() / 16).max(256));
            }
            self.blocks.push(NameBlock { base: off, ..NameBlock::default() });
        }
        let b = self.blocks.last_mut().unwrap();
        let end = (off + u32::from(len)).checked_sub(b.base).and_then(|n| u16::try_from(n).ok());
        if off.checked_sub(b.base) != Some(u32::from(b.ends[slot])) || end.is_none() {
            b.edits |= 1 << slot;
            self.other.insert(i, (off, len));
        }
        b.ends[slot + 1] = end.unwrap_or(0);
        self.len += 1;
    }

    pub fn heap_bytes(&self) -> (usize, usize) {
        let block = std::mem::size_of::<NameBlock>();
        let edit = std::mem::size_of::<(usize, (u32, u16))>();
        (self.blocks.len() * block + self.other.len() * edit,
         self.blocks.capacity() * block + self.other.capacity() * edit)
    }

    pub fn shrink_to_fit(&mut self) {
        self.blocks.shrink_to_fit();
        self.other.shrink_to_fit();
    }
}

#[derive(Default)]
pub(crate) struct Sizes {
    small: Vec<u32>,
    large: Vec<u64>,
    free: Option<u32>,
}

impl Sizes {
    // Reserve one code per possible slot so even an all-large volume fits.
    const LARGE: u32 = u32::MAX - (crate::segment::MAX_ITEMS as u32 - 1);

    pub fn with_capacity(n: usize) -> Self {
        Self { small: Vec::with_capacity(n), ..Self::default() }
    }

    #[inline]
    pub fn get(&self, i: usize) -> u64 {
        let size = self.small[i];
        if size < Self::LARGE { u64::from(size) } else { self.large[(size - Self::LARGE) as usize] }
    }

    pub fn push(&mut self, size: u64) {
        let i = self.small.len();
        room(&mut self.small, 1);
        self.small.push(0);
        self.set(i, size);
    }

    pub fn set(&mut self, i: usize, size: u64) {
        let old = self.small[i];
        if size < u64::from(Self::LARGE) {
            if old >= Self::LARGE {
                let index = old - Self::LARGE;
                self.large[index as usize] = u64::from(self.free.replace(index).unwrap_or(NONE));
            }
            self.small[i] = size as u32;
        } else {
            let index = if old >= Self::LARGE {
                old - Self::LARGE
            } else if let Some(index) = self.free {
                let next = self.large[index as usize] as u32;
                self.free = (next != NONE).then_some(next);
                index
            } else {
                let index = self.large.len() as u32;
                self.large.push(0);
                index
            };
            self.large[index as usize] = size;
            self.small[i] = Self::LARGE + index;
        }
    }

    pub fn heap_bytes(&self) -> (usize, usize) {
        (self.small.len() * 4 + self.large.len() * 8, self.small.capacity() * 4 + self.large.capacity() * 8)
    }

    pub fn shrink_to_fit(&mut self) {
        self.small.shrink_to_fit();
        self.large.shrink_to_fit();
    }
}

#[derive(Default)]
pub(crate) struct Parents {
    small: Vec<[u8; 3]>,
    wide: Vec<u32>,
}

impl Parents {
    const MISSING: u32 = 0xff_ffff;

    pub fn with_capacity(n: usize) -> Self {
        if n <= Self::MISSING as usize {
            Self { small: Vec::with_capacity(n), wide: Vec::new() }
        } else {
            Self { small: Vec::new(), wide: Vec::with_capacity(n) }
        }
    }

    #[inline]
    fn unpack([a, b, c]: [u8; 3]) -> u32 {
        let id = u32::from_le_bytes([a, b, c, 0]);
        if id == Self::MISSING { NONE } else { id }
    }

    #[inline]
    pub fn get(&self, i: usize) -> u32 {
        if self.wide.is_empty() { Self::unpack(self.small[i]) } else { self.wide[i] }
    }

    fn promote(&mut self, id: u32) {
        if id != NONE && id >= Self::MISSING && self.wide.capacity() == 0 {
            self.wide = std::mem::take(&mut self.small).into_iter().map(Self::unpack).collect();
        }
    }

    pub fn push(&mut self, id: u32) {
        self.promote(id);
        if self.wide.capacity() == 0 && (id < Self::MISSING || id == NONE) {
            room(&mut self.small, 1);
            let [a, b, c, _] = id.to_le_bytes();
            self.small.push([a, b, c]);
        } else {
            room(&mut self.wide, 1);
            self.wide.push(id);
        }
    }

    pub fn set(&mut self, i: usize, id: u32) {
        self.promote(id);
        if self.wide.is_empty() {
            let [a, b, c, _] = id.to_le_bytes();
            self.small[i] = [a, b, c];
        } else {
            self.wide[i] = id;
        }
    }

    pub fn heap_bytes(&self) -> (usize, usize) {
        (self.small.len() * 3 + self.wide.len() * 4, self.small.capacity() * 3 + self.wide.capacity() * 4)
    }

    pub fn shrink_to_fit(&mut self) {
        self.small.shrink_to_fit();
        self.wide.shrink_to_fit();
    }
}
