use qfind_content::{extract_text, Limits};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::Path;

fn sanitize_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\t' | '\r' | '\n' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn process_requests<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
    limits: &Limits,
) -> io::Result<()> {
    let mut raw = Vec::new();
    loop {
        raw.clear();
        let n = reader.read_until(b'\n', &mut raw)?;
        if n == 0 {
            break;
        }
        while matches!(raw.last(), Some(b'\n' | b'\r')) {
            raw.pop();
        }
        if raw.is_empty() {
            continue;
        }

        let line = match std::str::from_utf8(&raw) {
            Ok(s) => s,
            Err(_) => {
                writeln!(writer, "0\tERR\tInvalidUtf8")?;
                writer.flush()?;
                continue;
            }
        };

        let Some((id, path_str)) = line.split_once('\t') else {
            let safe_id = sanitize_text(line);
            writeln!(writer, "{safe_id}\tERR\tInvalidRequest")?;
            writer.flush()?;
            continue;
        };

        match extract_text(Path::new(path_str), limits) {
            Ok(text) => {
                let sanitized = sanitize_text(&text);
                writeln!(writer, "{id}\tOK\t{sanitized}")?;
            }
            Err(err) => {
                writeln!(writer, "{id}\tERR\t{}", err.kind())?;
            }
        }
        writer.flush()?;
    }
    Ok(())
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let reader = BufReader::new(stdin.lock());
    let writer = BufWriter::new(stdout.lock());
    let limits = Limits::default();

    if let Err(err) = process_requests(reader, writer, &limits) {
        if err.kind() != io::ErrorKind::BrokenPipe {
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn worker_protocol_handles_ok_and_err_lines() {
        let dir = std::env::temp_dir().join(format!(
            "qfind-content-worker-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let txt_path = dir.join("sample.txt");
        std::fs::write(&txt_path, "가정통신문\t1행\r\n2행\n3행").unwrap();

        let hwp_path = dir.join("old.hwp");
        std::fs::write(&hwp_path, b"dummy").unwrap();

        let missing_path = dir.join("missing.txt");

        let input = format!(
            "1\t{}\r\n2\t{}\n3\t{}\n",
            txt_path.display(),
            hwp_path.display(),
            missing_path.display()
        );

        let mut output = Vec::new();
        process_requests(Cursor::new(input.as_bytes()), &mut output, &Limits::default()).unwrap();

        let _ = std::fs::remove_dir_all(&dir);

        let out_str = String::from_utf8(output).unwrap();
        let lines: Vec<&str> = out_str.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "1\tOK\t가정통신문 1행  2행 3행");
        // .hwp is supported now, so 5 junk bytes are a corrupt file.
        assert_eq!(lines[1], "2\tERR\tCorrupt");
        assert_eq!(lines[2], "3\tERR\tIo");
    }
}
