//! Phase 0: measure real file names from EFU lists.
//! Usage: measure_names <file.efu>...

use qfind_core::text::{chosung_shadow, fold};
use std::io::{BufRead, BufReader};
use unicode_normalization::{is_nfc, UnicodeNormalization};

fn main() {
    for path in std::env::args().skip(1) {
        let file = std::fs::File::open(&path).expect("open");
        let mut items = 0u64;
        let (mut u16_units, mut utf8_bytes, mut shadow_units) = (0u64, 0u64, 0u64);
        let (mut hangul, mut not_nfc, mut changed_by_nfc) = (0u64, 0u64, 0u64);
        let mut samples = Vec::new();
        let (mut differs, mut differs_bytes) = (0u64, 0u64);
        for line in BufReader::new(file).lines().skip(1) {
            let Ok(line) = line else { continue };
            let Some(rest) = line.strip_prefix('"') else { continue };
            let Some(end) = rest.find('"') else { continue };
            let full = rest[..end].trim_end_matches('\\');
            let name = full.rsplit('\\').next().unwrap_or(full);
            items += 1;
            let folded = fold(name);
            u16_units += folded.encode_utf16().count() as u64;
            utf8_bytes += folded.len() as u64;
            if folded != name {
                differs += 1;
                differs_bytes += name.len() as u64;
            }
            if let Some(sh) = chosung_shadow(&folded) {
                hangul += 1;
                shadow_units += sh.len() as u64;
            }
            if !is_nfc(name) {
                not_nfc += 1;
                if name.nfc().collect::<String>() != name {
                    changed_by_nfc += 1;
                }
                if samples.len() < 3 {
                    samples.push(full.to_string());
                }
            }
        }
        let n = items.max(1) as f64;
        println!("{path}");
        println!("  items            {items}");
        println!("  avg UTF-16 units {:.1}  (bytes {:.1})", u16_units as f64 / n, 2.0 * u16_units as f64 / n);
        println!("  avg UTF-8 bytes  {:.1}", utf8_bytes as f64 / n);
        println!("  hangul names     {hangul} ({:.1}%)", 100.0 * hangul as f64 / n);
        println!("  shadow bytes/all {:.1}", 2.0 * shadow_units as f64 / n);
        println!("  folded != orig   {differs} ({:.1}%), extra bytes/all {:.1}", 100.0 * differs as f64 / n, differs_bytes as f64 / n);
        println!("  not NFC         {not_nfc} (changed by NFC {changed_by_nfc})");
        for s in &samples {
            println!("    e.g. {s}");
        }
    }
}
