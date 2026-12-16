use qfind_core::search::Hit;

#[derive(Clone, Copy)]
struct Packed {
    len: usize,
    bits: usize,
    drive: u8,
}

#[derive(Default)]
pub struct Hits {
    words: Vec<Hit>,
    packed: Option<Packed>,
}

impl Hits {
    pub fn new(mut words: Vec<Hit>) -> Self {
        let mut packed = None;
        if words.len() >= 512 * 1024 {
            let drive = words[0].drive();
            let prefix = u32::from(drive) << Hit::DRIVE_SHIFT;
            let used_bits = words.iter().fold(0, |bits, h| bits | (h.0 ^ prefix));
            if used_bits < 1 << Hit::DRIVE_SHIFT {
                let bits = (u32::BITS - used_bits.leading_zeros()).max(1) as usize;
                let mut buffer = 0u64;
                let mut used = 0;
                let mut dest = 0;
                for i in 0..words.len() {
                    buffer |= u64::from(words[i].idx()) << used;
                    used += bits;
                    if used >= 32 {
                        words[dest] = Hit(buffer as u32);
                        buffer >>= 32;
                        used -= 32;
                        dest += 1;
                    }
                }
                if used != 0 {
                    words[dest] = Hit(buffer as u32);
                    dest += 1;
                }
                packed = Some(Packed { len: words.len(), bits, drive });
                words.truncate(dest);
            }
        }
        if packed.is_some() || words.capacity().saturating_sub(words.len()) > 256 * 1024 { words.shrink_to_fit(); }
        Self { words, packed }
    }

    pub fn len(&self) -> usize { self.packed.map_or(self.words.len(), |p| p.len) }

    pub fn is_empty(&self) -> bool { self.len() == 0 }

    pub fn get(&self, i: usize) -> Option<Hit> {
        let Some(p) = self.packed else { return self.words.get(i).copied() };
        if i >= p.len { return None; }
        let bit = i * p.bits;
        let word = bit / 32;
        let shift = bit % 32;
        let mut idx = self.words[word].0 >> shift;
        if shift + p.bits > 32 { idx |= self.words[word + 1].0 << (32 - shift); }
        Hit::new(p.drive, idx & ((1 << p.bits) - 1))
    }

    pub fn position(&self, hit: Hit) -> Option<usize> {
        if let Some(p) = self.packed {
            if hit.drive() != p.drive { return None; }
            (0..p.len).position(|i| self.get(i) == Some(hit))
        } else {
            self.words.iter().position(|&h| h == hit)
        }
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&Hit) -> bool) {
        let Some(mut p) = self.packed else { self.words.retain(keep); return };
        let mask = (1u64 << p.bits) - 1;
        let mut len = 0;
        for i in 0..p.len {
            let hit = self.get(i).unwrap();
            if !keep(&hit) { continue; }
            let bit = len * p.bits;
            let (word, shift) = (bit / 32, bit % 32);
            let value = u64::from(hit.idx()) << shift;
            let field = mask << shift;
            self.words[word].0 = (self.words[word].0 & !(field as u32)) | value as u32;
            if shift + p.bits > 32 {
                self.words[word + 1].0 = (self.words[word + 1].0 & !((field >> 32) as u32)) | (value >> 32) as u32;
            }
            len += 1;
        }
        p.len = len;
        self.packed = Some(p);
        self.words.truncate((len * p.bits).div_ceil(32));
        if self.words.capacity().saturating_sub(self.words.len()) > 256 * 1024 { self.words.shrink_to_fit(); }
    }
}

#[test]
fn packed_hits_keep_order_and_support_deletion() {
    let id = |i| Hit::new(2, 600_000 - i).unwrap();
    let n = 600_000;
    let mut hits = Hits::new((0..n).map(id).collect());
    assert!(hits.packed.is_some());
    assert_eq!(hits.len(), n as usize);
    assert_eq!(hits.position(id(410_001)), Some(410_001));
    assert_eq!(hits.get(n as usize), None);
    hits.retain(|h| h.idx() % 3 == 1);
    assert_eq!(hits.len(), 200_000);
    for i in 0..hits.len() { assert_eq!(hits.get(i), Some(id(i as u32 * 3 + 2))); }
    hits.retain(|_| false);
    assert!(hits.is_empty());
}
