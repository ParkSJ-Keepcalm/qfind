//! Show how qfind classifies each drive on this PC.
fn main() {
    let t = std::time::Instant::now();
    for d in qfind_win::drives::list(std::time::Duration::from_secs(5)) {
        println!(
            "{}:  {:<10} fs={:<6} type={} label={}",
            d.letter(),
            format!("{:?}", d.kind),
            d.fs,
            d.drive_type,
            d.label
        );
    }
    println!("({} ms)", t.elapsed().as_millis());
}
