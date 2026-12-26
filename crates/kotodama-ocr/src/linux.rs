//! Offline OCR via a system Tesseract. No PATH lookup, shell, or image files.
use std::{
    io::{Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use super::Line;

const MISSING: &str = "未找到可用的 Tesseract。请安装系统 tesseract-ocr 和中文或英文语言包。";
const FAILED: &str = "Tesseract 识别失败，请检查本机语言包。";
const TIMEOUT: &str = "本机文字识别超时，请缩小识别区域后重试。";
const TOO_LARGE: &str = "本机文字识别输出过大，请缩小识别区域后重试。";

pub(super) fn recognize(jpeg: &[u8], width: u32, height: u32) -> Result<Vec<Line>, &'static str> {
    let path = ["/usr/bin/tesseract", "/usr/local/bin/tesseract"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .ok_or(MISSING)?;
    let deadline = Instant::now() + Duration::from_secs(6);
    let installed = run(path, &["--list-langs"], &[], 64 * 1024, deadline)?;
    let langs = languages(&installed)?;
    // Sparse text mode finds isolated controls. Enable TSV directly so we don't
    // depend on a separate "tsv" configuration file in the installation.
    let tsv = run(
        path,
        &[
            "stdin",
            "stdout",
            "-l",
            langs,
            "--psm",
            "11",
            "-c",
            "tessedit_create_tsv=1",
        ],
        jpeg,
        2 * 1024 * 1024,
        deadline,
    )?;
    Ok(parse_tsv(&tsv, width, height))
}

fn languages(installed: &str) -> Result<&'static str, &'static str> {
    let has = |name| installed.lines().any(|line| line.trim() == name);
    match (has("chi_sim"), has("chi_tra"), has("eng")) {
        (true, _, true) => Ok("chi_sim+eng"),
        (false, true, true) => Ok("chi_tra+eng"),
        (true, _, false) => Ok("chi_sim"),
        (false, true, false) => Ok("chi_tra"),
        (false, false, true) => Ok("eng"),
        _ => Err("Tesseract 缺少中文或英文语言包，请安装 chi_sim、chi_tra 或 eng。"),
    }
}

fn run(
    path: &str,
    args: &[&str],
    input: &[u8],
    limit: u64,
    deadline: Instant,
) -> Result<String, &'static str> {
    if Instant::now() >= deadline {
        return Err(TIMEOUT);
    }
    let mut child = Command::new(path)
        .args(args)
        .env_clear()
        .env("OMP_THREAD_LIMIT", "1")
        .current_dir("/")
        .stdin(if input.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| MISSING)?;
    let result = communicate(&mut child, input, limit, deadline);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn read_bounded(reader: impl Read, limit: u64) -> Result<String, &'static str> {
    let mut bytes = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| FAILED)?;
    if bytes.len() as u64 > limit {
        return Err(TOO_LARGE);
    }
    String::from_utf8(bytes).map_err(|_| FAILED)
}

fn communicate(
    child: &mut Child,
    input: &[u8],
    limit: u64,
    deadline: Instant,
) -> Result<String, &'static str> {
    let output = transfer(
        child.stdin.take(),
        child.stdout.take().ok_or(FAILED)?,
        input,
        limit,
        deadline,
    )?;
    // Closing the pipes does not guarantee that the process has exited.
    loop {
        if let Some(status) = child.try_wait().map_err(|_| FAILED)? {
            return if status.success() {
                Ok(output)
            } else {
                Err(FAILED)
            };
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(TIMEOUT);
        }
        thread::sleep(remaining.min(Duration::from_millis(5)));
    }
}

// Neither a blocked JPEG write nor an OCR process holding stdout open may
// prevent the caller from reaching its deadline and killing the child.
fn transfer(
    stdin: Option<impl Write + Send + 'static>,
    stdout: impl Read + Send + 'static,
    input: &[u8],
    limit: u64,
    deadline: Instant,
) -> Result<String, &'static str> {
    let pipes = 1 + usize::from(stdin.is_some());
    let (tx, rx) = mpsc::sync_channel(pipes);
    if let Some(mut stdin) = stdin {
        let tx = tx.clone();
        let bytes = input.to_owned();
        thread::Builder::new()
            .spawn(move || {
                let result = stdin.write_all(&bytes).map_err(|_| FAILED);
                drop(stdin);
                let _ = tx.send(result.map(|_| None));
            })
            .map_err(|_| FAILED)?;
    }
    thread::Builder::new()
        .spawn(move || {
            let _ = tx.send(read_bounded(stdout, limit).map(Some));
        })
        .map_err(|_| FAILED)?;

    let mut output = None;
    for _ in 0..pipes {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let result = rx.recv_timeout(remaining).map_err(|e| match e {
            mpsc::RecvTimeoutError::Timeout => TIMEOUT,
            mpsc::RecvTimeoutError::Disconnected => FAILED,
        })??;
        output = result.or(output);
    }
    output.ok_or(FAILED)
}

// Level 5 rows are words. A line number is only unique within its paragraph.
fn word(row: &str, width: u32, height: u32) -> Option<([u32; 4], Line)> {
    let mut fields = row.splitn(12, '\t');
    if fields.next()? != "5" {
        return None;
    }
    let mut number = || fields.next()?.parse::<u32>().ok();
    let key = [number()?, number()?, number()?, number()?];
    let _word_num = number()?;
    let (x, y, w, h) = (number()?, number()?, number()?, number()?);
    let confidence = fields.next()?.parse::<f32>().ok()?;
    let text = fields.next()?.trim();
    if text.is_empty()
        || text.contains(char::is_control)
        || !(0.0..=100.0).contains(&confidence)
        || w == 0
        || h == 0
        || x.checked_add(w)? > width
        || y.checked_add(h)? > height
    {
        return None;
    }
    Some((
        key,
        Line {
            text: text.to_owned(),
            x,
            y,
            w,
            h,
            confidence: confidence / 100.0,
        },
    ))
}

fn parse_tsv(tsv: &str, width: u32, height: u32) -> Vec<Line> {
    let mut lines = Vec::<Line>::new();
    let mut previous = None;
    let mut count = 0u32;
    for (key, next) in tsv.lines().filter_map(|row| word(row, width, height)) {
        if previous != Some(key) {
            previous = Some(key);
            count = 1;
            lines.push(next);
            continue;
        }
        let line = lines.last_mut().unwrap();
        // Tesseract may split a Chinese label into one word per character.
        if !line.text.ends_with(cjk) && !next.text.starts_with(cjk) {
            line.text.push(' ');
        }
        line.text.push_str(&next.text);
        let right = (line.x + line.w).max(next.x + next.w);
        let bottom = (line.y + line.h).max(next.y + next.h);
        line.x = line.x.min(next.x);
        line.y = line.y.min(next.y);
        line.w = right - line.x;
        line.h = bottom - line.y;
        count += 1;
        line.confidence += (next.confidence - line.confidence) / count as f32;
    }
    lines
}

fn cjk(ch: char) -> bool {
    matches!(ch, '\u{3000}'..='\u{303f}' | '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{ff01}'..='\u{ff60}' | '\u{20000}'..='\u{323af}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_only_installed_languages() {
        assert_eq!(
            languages("List of available languages (3):\neng\nosd\nchi_sim\n"),
            Ok("chi_sim+eng")
        );
        assert_eq!(languages("chi_tra\r\neng\r\n"), Ok("chi_tra+eng"));
        assert_eq!(languages("chi_sim\n"), Ok("chi_sim"));
        assert_eq!(languages("eng\n"), Ok("eng"));
        assert!(languages("osd\nother/eng\nchi_sim_vert\n").is_err());
    }

    #[test]
    fn groups_by_full_line_identity_and_unions_word_boxes() {
        let lines = parse_tsv(concat!(
            "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n",
            "4\t1\t1\t1\t1\t0\t1\t2\t50\t40\t-1\t\n",
            "5\t1\t1\t1\t1\t1\t8\t12\t20\t8\t90.5\tSave\n",
            "5\t1\t1\t1\t1\t2\t31\t10\t9\t12\t69.5\tas\n",
            "5\t1\t1\t1\t2\t1\t4\t40\t10\t10\t100\t设\n",
            "5\t1\t1\t1\t2\t2\t14\t40\t10\t10\t100\t置\r\n",
            "5\t1\t1\t2\t2\t1\t0\t0\t1\t1\t0\tnew paragraph\n",
            "5\t1\t2\t2\t2\t1\t0\t0\t1\t1\t95\tnew block\n",
            "5\t2\t2\t2\t2\t1\t0\t0\t1\t1\t95\tnew page\n",
        ), 40, 50);
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0].text, "Save as");
        assert_eq!(
            (lines[0].x, lines[0].y, lines[0].w, lines[0].h),
            (8, 10, 32, 12)
        );
        assert!((lines[0].confidence - 0.8).abs() < 1e-6);
        assert_eq!(lines[1].text, "设置");
        assert_eq!(lines[1].confidence, 1.0);
        assert_eq!(lines[2].confidence, 0.0);
    }

    #[test]
    fn ignores_malformed_words_before_merging() {
        let rows = concat!(
            "5\t1\t2\n",
            "5\t1\t1\t1\t1\t1\t4294967295\t0\t2\t1\t50\toverflow\n",
            "5\t1\t1\t1\t1\t1\t0\t9\t1\t2\t50\toutside\n",
            "5\t1\t1\t1\t1\t1\t0\t0\t0\t1\t50\tempty\n",
            "5\t1\t1\t1\t1\t1\t0\t0\t1\t1\tNaN\tnan\n",
            "5\t1\t1\t1\t1\t1\t0\t0\t1\t1\t-1\tnegative\n",
            "5\t1\t1\t1\t1\t1\t0\t0\t1\t1\t101\ttoo high\n",
            "5\t1\t1\t1\t1\t1\t0\t0\t1\t1\t50\t  \n",
            "5\t1\t1\t1\t1\t1\t0\t0\t1\t1\t50\tbad\tfield\n",
            "5\t1\t1\t1\t1\t1\t0\t0\t1\t1\t50\tvalid\n",
        );
        let lines = parse_tsv(rows, 10, 10);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "valid");
        assert_eq!(lines[0].confidence, 0.5);
    }

    #[test]
    fn rejects_oversize_or_non_utf8_output() {
        assert_eq!(read_bounded(&b"abc"[..], 3).as_deref(), Ok("abc"));
        assert_eq!(read_bounded(std::io::repeat(0), 3), Err(TOO_LARGE));
        assert_eq!(read_bounded(&[0xff][..], 3), Err(FAILED));
    }

    #[test]
    fn transfers_input_and_closes_stdin() {
        let (mut reader, writer) = std::io::pipe().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let result = transfer(
            Some(writer),
            &b"synthetic output"[..],
            b"input",
            64,
            deadline,
        );
        assert_eq!(result.as_deref(), Ok("synthetic output"));
        let mut input = Vec::new();
        reader.read_to_end(&mut input).unwrap();
        assert_eq!(input, b"input");
    }

    #[test]
    fn stalled_pipes_share_one_deadline() {
        // Hold both opposite ends open without reading input or producing output.
        let (_unread, stdin) = std::io::pipe().unwrap();
        let (stdout, _silent) = std::io::pipe().unwrap();
        let data = vec![0; 2 * 1024 * 1024];
        let start = Instant::now();
        let deadline = start + Duration::from_millis(50);
        assert_eq!(
            transfer(Some(stdin), stdout, &data, 64, deadline),
            Err(TIMEOUT)
        );
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
