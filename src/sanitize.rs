//! Text cleanup shared by output capture (pipeline) and template
//! interpolation. AI CLIs and other tools can emit ANSI escape sequences,
//! carriage returns, and stray control characters; none of those belong in
//! commit messages or shell commands.

/// Strip ANSI escape sequences: CSI (`ESC [ ... final`), OSC
/// (`ESC ] ... BEL/ST`), charset designators (`ESC ( X` / `ESC ) X`), and
/// other two-character `ESC X` escapes.
pub fn strip_ansi_sequences(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        match chars.peek() {
            // CSI: parameter/intermediate bytes are 0x20-0x3F, final byte 0x40-0x7E
            Some('[') => {
                chars.next();
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            // OSC: terminated by BEL or ST (ESC \)
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\u{07}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            // Charset designators consume a designator plus one charset byte
            Some('(') | Some(')') => {
                chars.next();
                chars.next();
            }
            // Any other simple ESC X escape
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

/// Normalize line endings (CRLF and lone CR become LF) and drop every other
/// control character except newline and tab.
pub fn normalize_control_chars(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .collect()
}

/// Full cleanup pass: strip ANSI sequences, then normalize control chars.
pub fn clean_text(text: &str) -> String {
    normalize_control_chars(&strip_ansi_sequences(text))
}

/// Terminal diagnostics may contain a transport URL or a provider's
/// credential label. Generation output is suppressed at the source.
pub fn redact(text: &str) -> String {
    use std::sync::LazyLock;
    static SECRETS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)([a-z][a-z0-9+.-]*://)[^\s/]+@|",
            r#"((?:token|password|passwd|api[_-]?key|secret|authorization)["']?[ \t]*[=:][ \t]*"#,
            r"(?:(?:bearer|basic)[ \t]+)?|bearer[ \t]+)",
            r#"(?:"[^"\n]*"|'[^'\n]*'|[^\s&]+)"#,
        ))
        .expect("static credential pattern")
    });
    SECRETS
        .replace_all(&clean_text(text), "$1$2[redacted]")
        .into_owned()
}

/// Preserve multiline test, hook and Git diagnostics, including tools that
/// put the failure on stdout. Provider output must never reach this helper.
pub fn print_failure(output: &std::process::Output) {
    for bytes in [&output.stdout, &output.stderr] {
        if !bytes.is_empty() {
            eprintln!("{}", redact(&String::from_utf8_lossy(bytes)).trim_end());
        }
    }
}

/// Keep only the first diagnostic line. Never include a prompt, patch hunk
/// or a quoted source line in a failed command's summary.
pub fn diagnostic(bytes: &[u8]) -> String {
    let clean = redact(&String::from_utf8_lossy(bytes));
    let line = clean.lines().next().unwrap_or_default().trim();
    if line.is_empty()
        || line.starts_with(['+', '-', '@', '>'])
        || line.contains("diff --git")
        || line.to_ascii_lowercase().contains("prompt")
    {
        return String::new();
    }
    format!(": {}", line.chars().take(180).collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_diagnostic_redacts_credentials_and_skips_patch_text() {
        let text = diagnostic(b"failed https://test:private@host/repo?token=secret\n+staged data");
        assert!(
            !text.contains("private") && !text.contains("secret") && !text.contains("staged data")
        );
        assert!(diagnostic(b"diff --git a/foo b/foo").is_empty());
    }

    #[test]
    fn redacts_quoted_secrets_and_authorization_headers_in_multiline_output() {
        let text = redact(
            r#"tests failed
Authorization: Basic PRIVATE
{"api_key": "PRIVATE VALUE"}
token='PRIVATE VALUE'
more details"#,
        );
        assert!(
            !text.contains("PRIVATE") && !text.contains("VALUE"),
            "{text}"
        );
        assert!(text.starts_with("tests failed") && text.ends_with("more details"));
        assert_eq!(text.matches("[redacted]").count(), 3);
    }

    #[test]
    fn test_plain_text_untouched() {
        let s = "feat: plain message\n\nwith body\tand tab";
        assert_eq!(clean_text(s), s);
    }

    #[test]
    fn test_strips_color_codes() {
        assert_eq!(
            strip_ansi_sequences("\u{1b}[31mred\u{1b}[0m normal \u{1b}[1;42mbold\u{1b}[m"),
            "red normal bold"
        );
    }

    #[test]
    fn test_strips_cursor_and_erase_codes() {
        assert_eq!(
            strip_ansi_sequences("progress\u{1b}[2K\u{1b}[1Gdone"),
            "progressdone"
        );
    }

    #[test]
    fn test_strips_osc_title_bel_terminated() {
        assert_eq!(
            strip_ansi_sequences("\u{1b}]0;window title\u{07}text"),
            "text"
        );
    }

    #[test]
    fn test_strips_osc_st_terminated() {
        assert_eq!(
            strip_ansi_sequences("\u{1b}]8;;http://x\u{1b}\\link"),
            "link"
        );
    }

    #[test]
    fn test_strips_charset_designator() {
        assert_eq!(strip_ansi_sequences("\u{1b}(Bhello"), "hello");
    }

    #[test]
    fn test_bare_esc_at_end_dropped() {
        assert_eq!(strip_ansi_sequences("text\u{1b}"), "text");
    }

    #[test]
    fn test_crlf_and_lone_cr_become_lf() {
        assert_eq!(normalize_control_chars("a\r\nb\rc"), "a\nb\nc");
    }

    #[test]
    fn test_control_chars_dropped_keeps_tab_newline() {
        assert_eq!(
            normalize_control_chars("a\u{0}b\u{8}c\u{b}d\te\nf\u{7f}g"),
            "abcd\te\nfg"
        );
    }

    #[test]
    fn test_unicode_preserved() {
        let s = "提交信息 héllo 🚀";
        assert_eq!(clean_text(s), s);
    }

    #[test]
    fn test_clean_text_combined() {
        assert_eq!(
            clean_text("\u{1b}[32mfix: done\u{1b}[0m\r\n\r\nbody\u{0}"),
            "fix: done\n\nbody"
        );
    }
}
