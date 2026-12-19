//! Subtitles of a YouTube video through `yt-dlp`: URL check, download of the `.vtt`, parser.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::Serialize;

/// Where a GUI app looks for `yt-dlp` after the bundled copy: `PATH` first, then the Homebrew
/// directories, which a GUI app's `PATH` often lacks.
const YT_DLP_PATHS: [&str; 3] = [
    "yt-dlp",
    "/opt/homebrew/bin/yt-dlp",
    "/usr/local/bin/yt-dlp",
];
const ID_LEN: usize = 11;
/// Enough of yt-dlp's stderr to see the reason, not a whole log.
const STDERR_LIMIT: usize = 400;
/// A hung network must not hang the app: the whole yt-dlp run is cut off after this.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// How often a running yt-dlp is checked for exit.
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Per-connection network timeout passed to yt-dlp, in seconds.
const SOCKET_TIMEOUT: &str = "15";
const STDERR_FILE: &str = "yt-dlp.stderr";

/// One subtitle line with its time in seconds.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Cue {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

fn is_id(s: &str) -> bool {
    s.len() == ID_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The 11-character video id from a watch, `youtu.be`, shorts, embed or live URL, or a bare id.
///
/// # Errors
/// A message for anything that is not a YouTube video address.
pub fn video_id(input: &str) -> Result<String, String> {
    let input = input.trim();
    if is_id(input) {
        return Ok(input.to_owned());
    }
    let bad = || format!("Не похоже на ссылку YouTube: {input}");
    let rest = input
        .strip_prefix("https://")
        .or_else(|| input.strip_prefix("http://"))
        .ok_or_else(bad)?;
    let rest = rest.split('#').next().unwrap_or(rest);
    let (location, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (host, path) = location.split_once('/').unwrap_or((location, ""));
    let host = host.to_ascii_lowercase();
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let candidate = match host.as_str() {
        "youtu.be" | "www.youtu.be" => segments.first().copied(),
        "youtube.com"
        | "www.youtube.com"
        | "m.youtube.com"
        | "music.youtube.com"
        | "youtube-nocookie.com"
        | "www.youtube-nocookie.com" => match segments.as_slice() {
            ["watch"] => query.split('&').find_map(|kv| kv.strip_prefix("v=")),
            ["shorts" | "embed" | "live" | "v", id] => Some(*id),
            _ => None,
        },
        _ => None,
    };
    candidate
        .filter(|id| is_id(id))
        .map(str::to_owned)
        .ok_or_else(bad)
}

/// `00:01.500` or `01:02:03.250` to seconds. Only digits, `:` and one `.` are accepted.
fn timestamp(s: &str) -> Option<f64> {
    let mut seconds = 0.0;
    for part in s.trim().split(':') {
        let (whole, fraction) = part.split_once('.').unwrap_or((part, "0"));
        let digits = |d: &str| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit());
        if !digits(whole) || !digits(fraction) {
            return None;
        }
        seconds = seconds * 60.0 + part.parse::<f64>().ok()?;
    }
    seconds.is_finite().then_some(seconds)
}

/// Text without `<c>`-style tags and inline timestamps, with the common entities decoded.
fn clean(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_tag = false;
    for c in line.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Cues of a WebVTT file. Rolling lines of YouTube auto captions are collapsed.
pub fn parse_vtt(vtt: &str) -> Vec<Cue> {
    let vtt = vtt
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    // Blocks are separated by blank lines, whitespace-only ones included.
    let mut blocks: Vec<Vec<&str>> = vec![Vec::new()];
    for line in vtt.lines() {
        if line.trim().is_empty() {
            if blocks.last().is_some_and(|b| !b.is_empty()) {
                blocks.push(Vec::new());
            }
        } else if let Some(block) = blocks.last_mut() {
            block.push(line);
        }
    }
    // (start, end, lines) of every block that has a timing line.
    let mut raw: Vec<(f64, f64, Vec<String>)> = Vec::new();
    for block in blocks {
        let mut lines = block.into_iter();
        let Some((start, end)) = lines.by_ref().find_map(|l| {
            let (a, b) = l.split_once("-->")?;
            // The end is followed by settings such as `align:start position:0%`.
            let b = b.split_whitespace().next()?;
            Some((timestamp(a)?, timestamp(b)?))
        }) else {
            continue;
        };
        let text: Vec<String> = lines
            .map(|l| clean(l).split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|l| !l.is_empty())
            .collect();
        if !text.is_empty() {
            raw.push((start, end, text));
        }
    }

    let mut cues: Vec<Cue> = Vec::new();
    let mut previous: Vec<String> = Vec::new();
    for (start, end, lines) in raw {
        let fresh: Vec<&String> = if lines.len() == 1 {
            // A short repeat of the last line of the previous cue.
            lines
                .iter()
                .filter(|l| previous.last() != Some(*l))
                .collect()
        } else {
            // The leading lines that the previous cue already showed are rolled over.
            let skip = lines.iter().take_while(|l| previous.contains(l)).count();
            lines.iter().skip(skip).collect()
        };
        if !fresh.is_empty() {
            let text = fresh
                .iter()
                .map(|l| l.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            cues.push(Cue { start, end, text });
        }
        previous = lines;
    }
    // A cue that the next one repeats and extends. Trade-off: a speaker who really repeats
    // a phrase and continues it ("no" then "no way") is merged too; accepted, since the
    // rolling auto captions are far more common than such repeats.
    let mut result: Vec<Cue> = Vec::with_capacity(cues.len());
    for cue in cues {
        if let Some(last) = result.last()
            && cue.text.starts_with(&last.text)
        {
            result.pop();
        }
        result.push(cue);
    }
    result
}

/// Lower is better: plain `en`, then `en-en`, other English variants, and the `-orig` track last.
fn rank(file: &str) -> u8 {
    let lang = file
        .trim_end_matches(".vtt")
        .rsplit('.')
        .next()
        .unwrap_or("");
    match lang {
        "en" => 0,
        "en-en" => 1,
        l if l.ends_with("-orig") => 3,
        _ => 2,
    }
}

/// Lookup order: the sidecar next to the executable, then `PATH`, then the Homebrew directories.
fn yt_dlp_candidates(exe: Option<&Path>) -> Vec<PathBuf> {
    let sidecar = exe.and_then(Path::parent).map(|dir| dir.join("yt-dlp"));
    sidecar
        .into_iter()
        .chain(YT_DLP_PATHS.iter().map(PathBuf::from))
        .collect()
}

/// The first candidate that `works`.
fn pick_yt_dlp(candidates: &[PathBuf], works: impl Fn(&Path) -> bool) -> Option<&Path> {
    candidates.iter().map(PathBuf::as_path).find(|p| works(p))
}

fn runs(program: &Path) -> bool {
    Command::new(program)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn find_yt_dlp() -> Result<&'static Path, String> {
    static FOUND: OnceLock<PathBuf> = OnceLock::new();
    if let Some(path) = FOUND.get() {
        return Ok(path);
    }
    let candidates = yt_dlp_candidates(std::env::current_exe().ok().as_deref());
    let path = pick_yt_dlp(&candidates, runs)
        .ok_or_else(|| {
            "yt-dlp не найден: встроенная копия рядом с приложением отсутствует; \
             в режиме разработки установите его командой `brew install yt-dlp`"
                .to_owned()
        })?
        .to_path_buf();
    // Only a found path is cached: installing yt-dlp while the app runs still works.
    Ok(FOUND.get_or_init(|| path))
}

fn best_vtt(dir: &Path) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "vtt"))
        .min_by_key(|p| rank(&p.file_name().unwrap_or_default().to_string_lossy()))
}

/// The last stderr line that is not a warning, cut to a readable length.
fn last_useful_line(stderr: &str) -> String {
    stderr
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty() && !l.starts_with("WARNING"))
        .unwrap_or("")
        .chars()
        .take(STDERR_LIMIT)
        .collect()
}

fn download(id: &str, dir: &Path) -> Result<Vec<Cue>, String> {
    let program = find_yt_dlp()?;
    let stderr_path = dir.join(STDERR_FILE);
    let stderr = File::create(&stderr_path)
        .map_err(|e| format!("не удалось создать временный файл: {e}"))?;
    let mut child = Command::new(program)
        .args([
            "--skip-download",
            "--write-subs",
            "--write-auto-subs",
            "--sub-langs",
            "en.*",
            "--sub-format",
            "vtt",
            "--socket-timeout",
            SOCKET_TIMEOUT,
            "-o",
        ])
        .arg(dir.join("%(id)s"))
        .arg(format!("https://www.youtube.com/watch?v={id}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
        .map_err(|e| format!("не удалось запустить yt-dlp: {e}"))?;

    let deadline = Instant::now() + DOWNLOAD_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "yt-dlp не ответил за {} с, попробуйте ещё раз",
                    DOWNLOAD_TIMEOUT.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(POLL_INTERVAL),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("не удалось дождаться yt-dlp: {e}"));
            }
        }
    };
    // A non-zero exit with a usable file (one of several tracks failed) is still a success.
    let Some(file) = best_vtt(dir) else {
        let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
        let reason = last_useful_line(&stderr);
        return Err(format!(
            "yt-dlp не вернул английских субтитров ({status}): {reason}"
        ));
    };
    let vtt =
        fs::read_to_string(&file).map_err(|e| format!("не удалось прочитать субтитры: {e}"))?;
    Ok(parse_vtt(&vtt))
}

/// English subtitles of the video. Blocking: runs `yt-dlp` and needs the network.
///
/// # Errors
/// A message when the URL is not YouTube, `yt-dlp` is missing or fails, or there are no subtitles.
pub fn subtitles(url: &str) -> Result<Vec<Cue>, String> {
    let id = video_id(url)?;
    let dir = std::env::temp_dir().join(format!("eng-yt-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).map_err(|e| format!("не удалось создать временную папку: {e}"))?;
    let result = download(&id, &dir);
    let _ = fs::remove_dir_all(&dir);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_comes_first_then_path_and_homebrew() {
        let exe = Path::new("/App/Contents/MacOS/eng");
        let list = yt_dlp_candidates(Some(exe));
        assert_eq!(list[0], Path::new("/App/Contents/MacOS/yt-dlp"));
        assert_eq!(&list[1..], YT_DLP_PATHS.map(PathBuf::from));
        assert_eq!(yt_dlp_candidates(None).len(), YT_DLP_PATHS.len());
    }

    #[test]
    fn sidecar_wins_over_other_candidates() {
        let dir = std::env::temp_dir().join(format!("eng-ytdlp-{}", uuid::Uuid::new_v4()));
        let other = dir.join("other");
        fs::create_dir_all(&other).unwrap();
        fs::write(dir.join("yt-dlp"), "").unwrap();
        fs::write(other.join("yt-dlp"), "").unwrap();
        let mut list = yt_dlp_candidates(Some(&dir.join("eng")));
        list.push(other.join("yt-dlp"));
        let found = pick_yt_dlp(&list, Path::is_file).map(Path::to_path_buf);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(found, Some(dir.join("yt-dlp")));
    }

    #[test]
    fn missing_sidecar_falls_through() {
        let dir = std::env::temp_dir().join(format!("eng-ytdlp-{}", uuid::Uuid::new_v4()));
        let other = dir.join("other");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("yt-dlp"), "").unwrap();
        let sidecar = yt_dlp_candidates(Some(&dir.join("eng")))[0].clone();
        let list = [sidecar, other.join("yt-dlp")];
        let found = pick_yt_dlp(&list, Path::is_file).map(Path::to_path_buf);
        let none = pick_yt_dlp(&list[..1], Path::is_file).is_none();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(found, Some(other.join("yt-dlp")));
        assert!(none);
    }

    #[test]
    fn ids_from_urls() {
        let id = "dQw4w9WgXcQ";
        for url in [
            id,
            " dQw4w9WgXcQ ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch?feature=share&v=dQw4w9WgXcQ&t=5s",
            "http://youtube.com/watch?v=dQw4w9WgXcQ",
            "https://m.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ?si=abc",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/embed/dQw4w9WgXcQ?start=3",
            "https://www.youtube.com/live/dQw4w9WgXcQ#x",
        ] {
            assert_eq!(video_id(url).as_deref(), Ok(id), "{url}");
        }
    }

    #[test]
    fn rejects_other_input() {
        for url in [
            "",
            "hello",
            "https://example.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=short",
            "https://www.youtube.com/watch",
            "https://www.youtube.com/playlist?list=PL1234567890",
            "https://www.youtube.com.evil.com/watch?v=dQw4w9WgXcQ",
            "dQw4w9WgXc; rm",
            "dQw4w9WgXcQ extra",
        ] {
            assert!(video_id(url).is_err(), "{url}");
        }
    }

    #[test]
    fn manual_captions() {
        let vtt = "WEBVTT\nKind: captions\nLanguage: en\n\n1\n00:00:01.000 --> 00:00:02.500\nHello there.\n\n00:00:03.000 --> 00:01:04.000\nHow are\nyou?\n";
        assert_eq!(
            parse_vtt(vtt),
            vec![
                Cue {
                    start: 1.0,
                    end: 2.5,
                    text: "Hello there.".into()
                },
                Cue {
                    start: 3.0,
                    end: 64.0,
                    text: "How are you?".into()
                },
            ]
        );
    }

    #[test]
    fn tags_and_settings() {
        let vtt = "WEBVTT\n\nNOTE a comment\n\n00:01.000 --> 00:02.000 align:start position:0%\n<c.colorE5E5E5>so</c><00:00:01.500><c> it &amp; goes</c>\n\n00:02.000 --> 00:03.000\n   \n";
        assert_eq!(
            parse_vtt(vtt),
            vec![Cue {
                start: 1.0,
                end: 2.0,
                text: "so it & goes".into()
            }]
        );
    }

    #[test]
    fn rolling_auto_captions() {
        let vtt = "WEBVTT\n\n\
00:00:00.000 --> 00:00:02.000 align:start position:0%\nhello there\n\n\
00:00:02.000 --> 00:00:02.010 align:start position:0%\nhello there\n\n\
00:00:02.010 --> 00:00:04.000 align:start position:0%\nhello there\nhow are you\n\n\
00:00:04.000 --> 00:00:04.010 align:start position:0%\nhow are you\n\n\
00:00:04.010 --> 00:00:06.000 align:start position:0%\nhow are you\nfine\n";
        let texts: Vec<String> = parse_vtt(vtt).into_iter().map(|c| c.text).collect();
        assert_eq!(texts, ["hello there", "how are you", "fine"]);
    }

    #[test]
    fn growing_cue_replaces_its_prefix() {
        let vtt =
            "WEBVTT\n\n00:00.000 --> 00:01.000\nhello\n\n00:01.000 --> 00:02.000\nhello world\n";
        let cues = parse_vtt(vtt);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "hello world");
    }

    #[test]
    fn timestamps_accept_only_digits() {
        assert_eq!(timestamp("01:02:03.250"), Some(3723.25));
        assert_eq!(timestamp("00:01.500"), Some(1.5));
        assert_eq!(timestamp("12"), Some(12.0));
        for bad in [
            "NaN", "inf", "1e3", "-1", "+1", "1.", ".5", "1.2.3", "", "0:x", "00:1_0",
        ] {
            assert_eq!(timestamp(bad), None, "{bad}");
        }
        assert!(parse_vtt("WEBVTT\n\n00:00.000 --> inf\nhi\n").is_empty());
    }

    #[test]
    fn cr_and_whitespace_blank_lines_separate_cues() {
        let cr = "WEBVTT\r\r00:01.000 --> 00:02.000\rone\r\r00:03.000 --> 00:04.000\rtwo\r";
        let ws = "WEBVTT\n \n00:01.000 --> 00:02.000\none\n\t\n00:03.000 --> 00:04.000\ntwo\n";
        for vtt in [cr, ws] {
            let texts: Vec<String> = parse_vtt(vtt).into_iter().map(|c| c.text).collect();
            assert_eq!(texts, ["one", "two"], "{vtt:?}");
        }
    }

    #[test]
    fn stderr_reason_skips_warnings() {
        let log = "ERROR: first\nERROR: Video unavailable\nWARNING: later noise\n\n";
        assert_eq!(last_useful_line(log), "ERROR: Video unavailable");
        assert_eq!(last_useful_line("WARNING: x\n"), "");
    }

    #[test]
    fn empty_input() {
        assert!(parse_vtt("").is_empty());
        assert!(parse_vtt("WEBVTT\n\n").is_empty());
    }

    #[test]
    fn plain_track_beats_orig() {
        let mut files = [
            "abc.en-orig.vtt",
            "abc.en-en.vtt",
            "abc.en.vtt",
            "abc.en-US.vtt",
        ];
        files.sort_by_key(|f| rank(f));
        assert_eq!(
            files,
            [
                "abc.en.vtt",
                "abc.en-en.vtt",
                "abc.en-US.vtt",
                "abc.en-orig.vtt"
            ]
        );
    }
}
