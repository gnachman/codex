//! OSC 21337 tab-status output helpers for the TUI.
//!
//! This module owns the low-level write path: callers decide *when* the tab
//! status changes, this only knows how to write the sequence. The
//! `IsTerminal` gate matches the terminal-title module so non-TTY stdout
//! (e.g. piped `codex exec`) doesn't get escape sequences in captured output.
//!
//! OSC 21337 is an iTerm2 extension; other terminals ignore it. The payload
//! is a semicolon-separated list of `key=value` pairs (values escape `;` and
//! `\`). We emit `status` (label), `indicator` (dot color), `status-color`
//! (label color), and `detail` (optional secondary string). All are emitted
//! on every transition (empty when unset) so iTerm clears stale fields.

use std::fmt;
use std::io;
use std::io::IsTerminal;
use std::io::stdout;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_protocol::parse_command::ParsedCommand;
use crossterm::Command;
use ratatui::crossterm::execute;

/// Whether this process has ever written an OSC 21337 sequence. Gates the
/// shutdown-time `clear_tab_status` so that, when we never emitted, we don't
/// clobber a status set by another tool sharing the tab.
static EMITTED: AtomicBool = AtomicBool::new(false);

/// Bound on detail text length, measured in Rust `char`s.
///
/// 200 is long enough for a one-line tool summary and short enough that the
/// OSC write stays well under typical terminal payload limits.
const MAX_TAB_STATUS_DETAIL_CHARS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TabStatus {
    Working,
    Waiting,
    Idle,
}

impl TabStatus {
    fn label(self) -> &'static str {
        match self {
            TabStatus::Working => "Working",
            TabStatus::Waiting => "Waiting",
            TabStatus::Idle => "Idle",
        }
    }

    /// Dot color. Matches the palette other agent CLIs emit so multiple
    /// tools read consistently in the tab bar.
    fn indicator(self) -> &'static str {
        match self {
            TabStatus::Working => "#ff9500",
            TabStatus::Waiting => "#5f87ff",
            TabStatus::Idle => "#00d75f",
        }
    }

    /// Status-text color. Working/Waiting match the dot; Idle dims so the
    /// colored dot stays the active affordance once codex is done.
    fn text_color(self) -> &'static str {
        match self {
            TabStatus::Working => "#ff9500",
            TabStatus::Waiting => "#5f87ff",
            TabStatus::Idle => "#888888",
        }
    }
}

/// Render a command argv as a short display string for OSC 21337 detail,
/// reusing codex's `strip_bash_lc_and_escape` to strip the shell wrapper.
pub(crate) fn format_command_for_tab_status(argv: &[String]) -> String {
    crate::exec_command::strip_bash_lc_and_escape(argv)
}

/// Render a list of `ParsedCommand`s as a short, human-readable OSC 21337
/// detail string. Same vocabulary the visible exec history cells use:
/// "Read foo.rs", "List src/", "Search query", "Run python3 …".
///
/// Returns None when the parsed list is empty or wouldn't yield a useful
/// summary; callers should fall back to `format_command_for_tab_status` on
/// the raw argv.
pub(crate) fn format_parsed_command_for_tab_status(parsed: &[ParsedCommand]) -> Option<String> {
    if parsed.is_empty() {
        return None;
    }

    // All Reads collapse to "Read a, b, c" (codex's TUI does the same).
    if parsed
        .iter()
        .all(|p| matches!(p, ParsedCommand::Read { .. }))
    {
        let names: Vec<&str> = parsed
            .iter()
            .filter_map(|p| match p {
                ParsedCommand::Read { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        // Cap to first 3 to keep the OSC line short.
        let (head, rest) = names.split_at(names.len().min(3));
        let mut summary = format!("Read {}", head.join(", "));
        if !rest.is_empty() {
            summary.push_str(", …");
        }
        return Some(summary);
    }

    // Otherwise summarize the first parsed command (one-line summary for
    // multi-action execs, as codex's inline status row does).
    match &parsed[0] {
        ParsedCommand::Read { name, .. } => Some(format!("Read {name}")),
        ParsedCommand::ListFiles { path, .. } => {
            Some(format!("List {}", path.as_deref().unwrap_or(".")))
        }
        ParsedCommand::Search { query, path, cmd } => Some(match (query, path) {
            (Some(q), Some(p)) => format!("Search \"{q}\" in {p}"),
            (Some(q), None) => format!("Search \"{q}\""),
            (None, Some(p)) => format!("Search in {p}"),
            _ => format!("Run {}", oneline_truncated(cmd)),
        }),
        // Trust parse_command's output as-is; don't second-guess by sniffing
        // shell names here.
        ParsedCommand::Unknown { cmd } => Some(format!("Run {}", oneline_truncated(cmd))),
    }
}

/// Collapse newlines/whitespace runs to single spaces and truncate to a
/// readable length suitable for a tab status line.
fn oneline_truncated(s: &str) -> String {
    const MAX: usize = 80;
    let mut collapsed = String::new();
    let mut last_was_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !last_was_space && !collapsed.is_empty() {
                collapsed.push(' ');
                last_was_space = true;
            }
        } else {
            collapsed.push(ch);
            last_was_space = false;
        }
    }
    let collapsed = collapsed.trim_end().to_string();
    if collapsed.chars().count() <= MAX {
        return collapsed;
    }
    let truncated: String = collapsed.chars().take(MAX).collect();
    format!("{truncated}…")
}

pub(crate) fn set_tab_status(status: TabStatus, detail: Option<&str>) -> io::Result<()> {
    if !stdout().is_terminal() {
        return Ok(());
    }
    execute!(stdout(), SetTabStatus(status, detail.map(sanitize_detail)))?;
    EMITTED.store(true, Ordering::Relaxed);
    Ok(())
}

pub(crate) fn clear_tab_status() -> io::Result<()> {
    if !stdout().is_terminal() || !EMITTED.load(Ordering::Relaxed) {
        return Ok(());
    }
    execute!(stdout(), ClearTabStatus)?;
    EMITTED.store(false, Ordering::Relaxed);
    Ok(())
}

/// Normalizes detail text into a single-line escaped payload safe for the
/// OSC 21337 `detail=` field.
///
/// The detail is assembled from untrusted sources (model-generated argv, MCP
/// server messages, file paths), so this drops every codepoint the shared
/// `osc_text` rule disallows: control characters that could terminate or
/// reshape the escape sequence, plus the Trojan-Source bidi/invisible
/// formatting characters that could visually reorder or spoof the label.
/// It then collapses any whitespace run to a single ASCII space, escapes `;`
/// and `\` for the OSC parser, and truncates to
/// [`MAX_TAB_STATUS_DETAIL_CHARS`] visible characters with a trailing `…`
/// so a mid-word cut is visually marked.
///
/// The cap counts visible characters, not emitted bytes: escaping doubles `;`
/// and `\`, so a pathological all-`;` input can emit up to ~2x the cap. That
/// is still well under any terminal's OSC payload limit, so we don't bound the
/// byte length separately.
fn sanitize_detail(detail: &str) -> String {
    let mut out = String::with_capacity(detail.len());
    let mut chars_written = 0;
    let mut pending_space = false;
    let mut truncated = false;
    for ch in detail.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if crate::osc_text::is_disallowed_osc_text_char(ch) {
            continue;
        }
        if pending_space {
            if chars_written >= MAX_TAB_STATUS_DETAIL_CHARS {
                truncated = true;
                break;
            }
            out.push(' ');
            chars_written += 1;
            pending_space = false;
        }
        if chars_written >= MAX_TAB_STATUS_DETAIL_CHARS {
            truncated = true;
            break;
        }
        match ch {
            ';' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
        chars_written += 1;
    }
    if truncated {
        out.push('…');
    }
    out
}

#[derive(Debug, Clone)]
struct SetTabStatus(TabStatus, Option<String>);

impl Command for SetTabStatus {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        // Emit every field on every transition (empty when unset): an omitted
        // key leaves iTerm's prior value in place, so this is how we clear.
        let detail = self.1.as_deref().unwrap_or("");
        write!(
            f,
            "\x1b]21337;status={};indicator={};status-color={};detail={}\x07",
            self.0.label(),
            self.0.indicator(),
            self.0.text_color(),
            detail
        )
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        Err(std::io::Error::other(
            "tried to execute SetTabStatus using WinAPI; use ANSI instead",
        ))
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        true
    }
}

#[derive(Debug, Clone, Copy)]
struct ClearTabStatus;

impl Command for ClearTabStatus {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        // Explicit empty values for every managed field so iTerm clears
        // them rather than leaving stale content visible.
        write!(f, "\x1b]21337;status=;indicator=;status-color=;detail=\x07")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        Err(std::io::Error::other(
            "tried to execute ClearTabStatus using WinAPI; use ANSI instead",
        ))
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::Command;
    use pretty_assertions::assert_eq;

    #[test]
    fn working_without_detail_emits_empty_detail_field() {
        let mut out = String::new();
        SetTabStatus(TabStatus::Working, None)
            .write_ansi(&mut out)
            .expect("encode tab status");
        assert_eq!(
            out,
            "\x1b]21337;status=Working;indicator=#ff9500;status-color=#ff9500;detail=\x07"
        );
    }

    #[test]
    fn working_with_detail_includes_detail_field() {
        let mut out = String::new();
        SetTabStatus(TabStatus::Working, Some("exec cargo build".to_string()))
            .write_ansi(&mut out)
            .expect("encode tab status");
        assert_eq!(
            out,
            "\x1b]21337;status=Working;indicator=#ff9500;status-color=#ff9500;detail=exec cargo build\x07"
        );
    }

    #[test]
    fn idle_uses_dim_text_color() {
        // Idle dims the status text (#888888) so the
        // colored dot stays the active affordance.
        let mut out = String::new();
        SetTabStatus(TabStatus::Idle, None)
            .write_ansi(&mut out)
            .expect("encode tab status");
        assert_eq!(
            out,
            "\x1b]21337;status=Idle;indicator=#00d75f;status-color=#888888;detail=\x07"
        );
    }

    #[test]
    fn detail_escapes_semicolons_and_backslashes() {
        assert_eq!(sanitize_detail("a;b"), "a\\;b");
        assert_eq!(sanitize_detail("a\\b"), "a\\\\b");
        assert_eq!(sanitize_detail("a\\;b"), "a\\\\\\;b");
    }

    #[test]
    fn detail_strips_control_chars_and_collapses_whitespace() {
        assert_eq!(
            sanitize_detail("  hello\tworld\n\x1b!\x07 "),
            "hello world !"
        );
    }

    #[test]
    fn detail_strips_bidi_and_invisible_format_chars() {
        // Untrusted detail (e.g. a prompt-injected filename or hostile MCP
        // message) must not smuggle Trojan-Source bidi overrides or zero-width
        // characters into the tab label, matching terminal_title's guarantee.
        assert_eq!(
            sanitize_detail("Run \u{202E}rm -rf\u{2066} \u{200B}foo\u{FEFF}bar"),
            "Run rm -rf foobar"
        );
    }

    #[test]
    fn detail_truncates_to_max_chars_with_ellipsis() {
        let input = "a".repeat(MAX_TAB_STATUS_DETAIL_CHARS + 50);
        let sanitized = sanitize_detail(&input);
        // Cut at MAX content chars; the trailing `…` flags the truncation.
        assert_eq!(sanitized.chars().count(), MAX_TAB_STATUS_DETAIL_CHARS + 1);
        assert!(sanitized.ends_with('…'));
    }

    #[test]
    fn detail_under_limit_does_not_add_ellipsis() {
        let sanitized = sanitize_detail("touch /tmp/foo");
        assert_eq!(sanitized, "touch /tmp/foo");
    }

    #[test]
    fn format_command_strips_shell_wrapper_with_quoted_inner() {
        // shlex-split form: codex's protocol command was
        //   /opt/homebrew/bin/zsh -lc "touch /tmp/foo"
        // splitting yields 3 elements.
        assert_eq!(
            format_command_for_tab_status(&[
                "/opt/homebrew/bin/zsh".to_string(),
                "-lc".to_string(),
                "touch /tmp/foo".to_string(),
            ]),
            "touch /tmp/foo"
        );
    }

    #[test]
    fn format_command_strips_wrapper_for_flattened_argv() {
        // Flattened argv (4+ tokens) still strips the wrapper via
        // strip_bash_lc_and_escape's joined fallback, like the 3-element path.
        let stripped = format_command_for_tab_status(&[
            "/opt/homebrew/bin/zsh".to_string(),
            "-lc".to_string(),
            "touch".to_string(),
            "/tmp/foo".to_string(),
        ]);
        assert!(!stripped.contains("zsh"), "got {stripped}");
        assert!(!stripped.contains("-lc"), "got {stripped}");
        assert!(stripped.contains("touch"), "got {stripped}");
    }

    #[test]
    fn parsed_command_summary_strips_wrapper_for_typical_approval() {
        // This exercises the exact path used by `ApprovalRequest::Exec`'s
        // `tab_status_summary`: parse the raw argv codex sends, then format.
        let command = vec![
            "/opt/homebrew/bin/zsh".to_string(),
            "-lc".to_string(),
            "touch /tmp/codex_approval_test".to_string(),
        ];
        let parsed = codex_shell_command::parse_command::parse_command(&command);
        let summary = format_parsed_command_for_tab_status(&parsed)
            .expect("parsed-command summary should produce a string");
        assert!(!summary.contains("zsh"), "got {summary}");
        assert!(!summary.contains("-lc"), "got {summary}");
        assert!(
            summary.contains("touch /tmp/codex_approval_test"),
            "got {summary}"
        );
    }

    #[test]
    fn format_command_plain_argv_unchanged() {
        // Non-shell-wrapped commands fall through to escape_command, which
        // re-quotes args that need it; bare alphanumerics round-trip.
        assert_eq!(
            format_command_for_tab_status(&[
                "ls".to_string(),
                "-la".to_string(),
                "/tmp".to_string(),
            ]),
            "ls -la /tmp"
        );
    }

    #[test]
    fn clear_emits_empty_fields() {
        let mut out = String::new();
        ClearTabStatus.write_ansi(&mut out).expect("encode clear");
        assert_eq!(
            out,
            "\x1b]21337;status=;indicator=;status-color=;detail=\x07"
        );
    }
}
