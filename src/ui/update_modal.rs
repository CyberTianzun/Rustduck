use std::time::Instant;

/// Structured block parsed from GitHub Release markdown notes for native rendering
/// inside the update dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseNoteBlock {
    Heading { level: u8, text: String },
    Bullet(String),
    Paragraph(String),
}

/// Parses GitHub Release notes markdown into structured blocks (`Heading`, `Bullet`, `Paragraph`),
/// safely handling empty inputs, CRLF line endings, bare `#` headings, multi-byte UTF-8, and
/// inline markdown (`**bold**`, `` `code` ``, `[label](url)`).
pub fn parse_release_notes(raw: &str) -> Vec<ReleaseNoteBlock> {
    let mut blocks = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Ignore markdown horizontal rules (`---`, `***`, `___`)
        if trimmed.len() >= 3
            && (trimmed.bytes().all(|b| b == b'-')
                || trimmed.bytes().all(|b| b == b'*')
                || trimmed.bytes().all(|b| b == b'_'))
        {
            continue;
        }

        // ATX headings (`#`, `##`, `###`, ..., `######`) and bare `#` lines
        let hash_count = trimmed.bytes().take_while(|&b| b == b'#').count();
        if hash_count > 0 {
            let rest = &trimmed[hash_count..];
            if rest.is_empty() {
                continue;
            }
            if (1..=6).contains(&hash_count)
                && (rest.starts_with(' ') || rest.starts_with('\t'))
            {
                let text = strip_inline_markdown(rest.trim());
                if !text.is_empty() {
                    blocks.push(ReleaseNoteBlock::Heading {
                        level: hash_count as u8,
                        text,
                    });
                }
                continue;
            }
        }

        // Unordered list bullets (`- item`, `* item`, `+ item`)
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
            .or_else(|| trimmed.strip_prefix("-\t"))
            .or_else(|| trimmed.strip_prefix("*\t"))
            .or_else(|| trimmed.strip_prefix("+\t"))
        {
            let text = strip_inline_markdown(rest.trim());
            if !text.is_empty() {
                blocks.push(ReleaseNoteBlock::Bullet(text));
            }
            continue;
        }

        let text = strip_inline_markdown(trimmed);
        if !text.is_empty() {
            blocks.push(ReleaseNoteBlock::Paragraph(text));
        }
    }
    blocks
}

fn strip_inline_markdown(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        if let Some(after_tick) = rest.strip_prefix('`') {
            if let Some(end) = after_tick.find('`') {
                if end > 0 {
                    out.push_str(&after_tick[..end]);
                    rest = &after_tick[end + 1..];
                    continue;
                }
            }
        }
        if let Some(after_bold) = rest.strip_prefix("**") {
            if let Some(end) = after_bold.find("**") {
                if end > 0 {
                    out.push_str(&strip_inline_markdown(&after_bold[..end]));
                    rest = &after_bold[end + 2..];
                    continue;
                }
            }
        }
        if let Some(after_strike) = rest.strip_prefix("~~") {
            if let Some(end) = after_strike.find("~~") {
                if end > 0 {
                    out.push_str(&strip_inline_markdown(&after_strike[..end]));
                    rest = &after_strike[end + 2..];
                    continue;
                }
            }
        }
        if let Some(after_open) = rest.strip_prefix('[') {
            if let Some(close_bracket) = after_open.find(']') {
                let after_bracket = &after_open[close_bracket + 1..];
                if let Some(after_paren) = after_bracket.strip_prefix('(') {
                    if let Some(close_paren) = after_paren.find(')') {
                        let label = &after_open[..close_bracket];
                        out.push_str(&strip_inline_markdown(label));
                        rest = &after_paren[close_paren + 1..];
                        continue;
                    }
                }
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

/// Extracts a `YYYY-MM-DD` release date from an RFC3339 timestamp or ISO date string.
/// Returns `None` for empty, malformed, or short strings without panicking on multi-byte UTF-8.
pub fn format_release_date(pub_date: &str) -> Option<String> {
    let trimmed = pub_date.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    let date_bytes = &bytes[..10];
    let valid_shape = date_bytes[0..4].iter().all(u8::is_ascii_digit)
        && date_bytes[4] == b'-'
        && date_bytes[5..7].iter().all(u8::is_ascii_digit)
        && date_bytes[7] == b'-'
        && date_bytes[8..10].iter().all(u8::is_ascii_digit);
    if !valid_shape {
        return None;
    }
    if bytes.len() > 10 && !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }

    // All 10 leading bytes are verified ASCII digits and '-', so slicing `&trimmed[..10]` is UTF-8 safe.
    let date_str = &trimmed[..10];
    let month: u32 = date_str[5..7].parse().ok()?;
    let day: u32 = date_str[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(date_str.to_string())
}

/// Formats a transfer rate in bytes/sec (e.g. `"1.5 MB/s"`), returning an empty string for `0`.
pub fn format_transfer_speed(bytes_per_sec: u64) -> String {
    if bytes_per_sec == 0 {
        String::new()
    } else {
        format!("{}/s", crate::models::format_bytes(bytes_per_sec))
    }
}

/// Tracks instantaneous download throughput across progress samples for the update modal.
#[derive(Debug, Clone, Default)]
pub struct UpdateDownloadSpeedTracker {
    last_sample: Option<(u64, Instant)>,
}

impl UpdateDownloadSpeedTracker {
    pub fn new() -> Self {
        Self { last_sample: None }
    }

    /// Records cumulative `downloaded` bytes at `now` and returns the transfer speed in bytes/sec.
    /// Returns `0` on the initial sample or when elapsed time is zero (never divides by zero).
    pub fn record(&mut self, downloaded: u64, now: Instant) -> u64 {
        let Some((prev_bytes, prev_time)) = self.last_sample else {
            self.last_sample = Some((downloaded, now));
            return 0;
        };

        let elapsed = now.saturating_duration_since(prev_time);
        if elapsed.is_zero() {
            return 0;
        }

        let delta_bytes = downloaded.saturating_sub(prev_bytes);
        let speed = (delta_bytes as f64 / elapsed.as_secs_f64()).round() as u64;
        self.last_sample = Some((downloaded, now));
        speed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn test_parse_release_notes_handles_headings_bullets_inline_markdown_crlf_and_empty() {
        assert!(parse_release_notes("").is_empty());
        assert!(parse_release_notes("   \r\n\t\n  ").is_empty());

        let raw = concat!(
            "# H1 标题\r\n",
            "\r\n",
            "## What's Changed\r\n",
            "### Fixes\r\n",
            "#\r\n",
            "##   \r\n",
            "---\r\n",
            "- item with **bold** and `code`\r\n",
            "* [PR #12](https://example.com) by @dev\r\n",
            "- 修复了 **中文路径** 与 `SFTP` 的 [同步问题](https://example.com/issue/42)\r\n",
            "- [WIP] keep bracketed prefix and [**bold link**](https://example.com)\r\n",
            "普通段落说明 with **emphasis** and `inline_fn()`.\r\n",
        );

        let blocks = parse_release_notes(raw);
        assert_eq!(
            blocks,
            vec![
                ReleaseNoteBlock::Heading {
                    level: 1,
                    text: "H1 标题".to_string(),
                },
                ReleaseNoteBlock::Heading {
                    level: 2,
                    text: "What's Changed".to_string(),
                },
                ReleaseNoteBlock::Heading {
                    level: 3,
                    text: "Fixes".to_string(),
                },
                ReleaseNoteBlock::Bullet("item with bold and code".to_string()),
                ReleaseNoteBlock::Bullet("PR #12 by @dev".to_string()),
                ReleaseNoteBlock::Bullet(
                    "修复了 中文路径 与 SFTP 的 同步问题".to_string()
                ),
                ReleaseNoteBlock::Bullet(
                    "[WIP] keep bracketed prefix and bold link".to_string()
                ),
                ReleaseNoteBlock::Paragraph(
                    "普通段落说明 with emphasis and inline_fn().".to_string()
                ),
            ]
        );
    }

    #[test]
    fn test_format_release_date_and_speed_tracker() {
        assert_eq!(
            format_release_date("2026-12-23T08:47:03Z"),
            Some("2026-12-23".to_string())
        );
        assert_eq!(
            format_release_date("2026-12-23"),
            Some("2026-12-23".to_string())
        );
        assert_eq!(
            format_release_date(" 2026-12-23T08:47:03+08:00 "),
            Some("2026-12-23".to_string())
        );
        assert_eq!(format_release_date(""), None);
        assert_eq!(format_release_date("invalid"), None);
        assert_eq!(format_release_date("2026-9"), None);
        assert_eq!(format_release_date("2026年12月23日"), None);
        assert_eq!(format_release_date("2026-13-01"), None);
        assert_eq!(format_release_date("2026-12-23abc"), None);

        assert_eq!(format_transfer_speed(0), "");
        assert_eq!(format_transfer_speed(1_572_864), "1.5 MB/s");

        let mut tracker = UpdateDownloadSpeedTracker::new();
        let t0 = Instant::now();
        assert_eq!(tracker.record(0, t0), 0);
        // Zero elapsed time must not divide by zero
        assert_eq!(tracker.record(1024, t0), 0);
        // 1 MiB in 1 second
        assert_eq!(
            tracker.record(1_048_576, t0 + Duration::from_secs(1)),
            1_048_576
        );
        // Another 2 MiB in 1 second -> 2 MiB/s
        assert_eq!(
            tracker.record(3_145_728, t0 + Duration::from_secs(2)),
            2_097_152
        );
        // Zero elapsed time after a non-zero sample returns 0 without dividing by zero
        assert_eq!(tracker.record(3_145_728, t0 + Duration::from_secs(2)), 0);
        // Byte count reset (e.g. retry) saturates safely to 0
        assert_eq!(tracker.record(0, t0 + Duration::from_secs(3)), 0);
    }
}
