use std::fmt;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use color_eyre::eyre::Report;
use serde::{Deserialize, Serialize};

use crate::transport::RpcError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AdviceKind {
    Hint,
    Next,
}

impl AdviceKind {
    fn label(self) -> &'static str {
        match self {
            Self::Hint => "Hint",
            Self::Next => "Next",
        }
    }

    fn wire_name(self) -> &'static str {
        match self {
            Self::Hint => "hint",
            Self::Next => "next",
        }
    }

    fn parse_wire(value: &str) -> Option<Self> {
        match value {
            "hint" => Some(Self::Hint),
            "next" => Some(Self::Next),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Advice {
    pub kind: AdviceKind,
    pub summary: Option<String>,
    pub commands: Vec<String>,
}

impl Advice {
    pub fn hint(summary: impl Into<String>) -> Self {
        Self {
            kind: AdviceKind::Hint,
            summary: Some(summary.into()),
            commands: Vec::new(),
        }
    }

    pub fn hint_with_commands(
        summary: impl Into<String>,
        commands: impl IntoIterator<Item = String>,
    ) -> Self {
        Self {
            kind: AdviceKind::Hint,
            summary: Some(summary.into()),
            commands: commands.into_iter().collect(),
        }
    }

    pub fn next(summary: impl Into<String>, commands: impl IntoIterator<Item = String>) -> Self {
        Self {
            kind: AdviceKind::Next,
            summary: Some(summary.into()),
            commands: commands.into_iter().collect(),
        }
    }
}

#[derive(Debug)]
struct AdvisedError {
    message: String,
    advice: Advice,
}

impl fmt::Display for AdvisedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AdvisedError {}

#[track_caller]
pub(crate) fn advised_error(message: impl Into<String>, advice: Advice) -> Report {
    Report::new(AdvisedError {
        message: message.into(),
        advice,
    })
}

#[track_caller]
pub(crate) fn wrap_with_advice(
    source: Report,
    message: impl Into<String>,
    advice: Advice,
) -> Report {
    source.wrap_err(AdvisedError {
        message: message.into(),
        advice,
    })
}

/// Quote a single shell argument so copy-pasted commands remain exact and safe.
/// Returns `None` if `value` contains control characters, which cannot be
/// safely represented as a directly copy-pasteable shell argument without
/// altering the underlying bytes.
pub(crate) fn shell_quote(value: &str) -> Option<String> {
    if value.chars().any(char::is_control) {
        return None;
    }
    if !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'.' | b'/' | b':' | b'@' | b'%' | b'+' | b'=' | b',' | b'-'
                )
        })
    {
        Some(value.to_string())
    } else {
        Some(format!("'{}'", value.replace('\'', "'\\''")))
    }
}

/// Quote a `Path` as a shell argument, returning `None` if it is not valid
/// UTF-8 or contains control characters (avoiding lossy replacement characters
/// that could refer to a different path).
pub(crate) fn shell_quote_path(path: &Path) -> Option<String> {
    path.to_str().and_then(shell_quote)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredSyncError {
    pub version: u8,
    pub side: String,
    pub operation: String,
    pub path: Option<PathBuf>,
    pub kind: String,
    pub sources: Vec<String>,
    pub advice: Option<Advice>,
    pub message: String,
}

impl StructuredSyncError {
    pub fn new(
        side: impl Into<String>,
        operation: impl Into<String>,
        path: Option<PathBuf>,
        error: impl fmt::Debug,
    ) -> Self {
        let message = format!("{:?}", error);
        Self::from_message(side, operation, path, message)
    }

    pub fn from_message(
        side: impl Into<String>,
        operation: impl Into<String>,
        path: Option<PathBuf>,
        message: impl Into<String>,
    ) -> Self {
        Self::from_message_and_sources(side, operation, path, message, Vec::new())
    }

    fn from_message_and_sources(
        side: impl Into<String>,
        operation: impl Into<String>,
        path: Option<PathBuf>,
        message: impl Into<String>,
        sources: Vec<String>,
    ) -> Self {
        Self::from_parts(side, operation, path, message, sources, None)
    }

    fn from_parts(
        side: impl Into<String>,
        operation: impl Into<String>,
        path: Option<PathBuf>,
        message: impl Into<String>,
        sources: Vec<String>,
        advice: Option<Advice>,
    ) -> Self {
        let message = message.into();
        let classification_text = if sources.is_empty() {
            message.clone()
        } else {
            format!("{}\n{}", message, sources.join("\n"))
        };
        Self {
            version: 1,
            side: side.into(),
            operation: operation.into(),
            path,
            kind: classify_error_message(&classification_text).to_string(),
            sources,
            advice,
            message,
        }
    }

    pub fn remote(operation: &str, path: Option<PathBuf>, error: impl fmt::Debug) -> Self {
        Self::new("remote", operation, path, error)
    }

    pub fn from_report(
        side: impl Into<String>,
        operation: impl Into<String>,
        path: Option<PathBuf>,
        report: Report,
    ) -> Self {
        let message = report.to_string();
        let sources = report.chain().skip(1).map(ToString::to_string).collect();
        let advice = collect_advices(&report).into_iter().next();
        Self::from_parts(side, operation, path, message, sources, advice)
    }

    pub fn parse(message: &str) -> Option<Self> {
        let mut lines = message.lines();
        let version = lines
            .next()?
            .strip_prefix("duet-sync-error-v")?
            .parse()
            .ok()?;
        let mut side = None;
        let mut operation = None;
        let mut path = None;
        let mut kind = None;
        let mut sources = Vec::new();
        let mut advice_kind = None;
        let mut advice_summary = None;
        let mut advice_commands = Vec::new();
        let mut error_message = None;

        while let Some(line) = lines.next() {
            if let Some(value) = line.strip_prefix("side: ") {
                side = Some(value.to_string());
            } else if let Some(value) = line.strip_prefix("operation: ") {
                operation = Some(value.to_string());
            } else if let Some(value) = line.strip_prefix("path: ") {
                path = Some(PathBuf::from(value));
            } else if let Some(value) = line.strip_prefix("kind: ") {
                kind = Some(value.to_string());
            } else if let Some(value) = line.strip_prefix("source: ") {
                sources.push(value.to_string());
            } else if let Some(value) = line.strip_prefix("source-cont: ") {
                if let Some(last) = sources.last_mut() {
                    last.push('\n');
                    last.push_str(value);
                }
            } else if let Some(value) = line.strip_prefix("advice-kind: ") {
                advice_kind = AdviceKind::parse_wire(value);
            } else if let Some(value) = line.strip_prefix("advice-summary: ") {
                advice_summary = Some(value.to_string());
            } else if let Some(value) = line.strip_prefix("advice-command: ") {
                advice_commands.push(value.to_string());
            } else if let Some(value) = line.strip_prefix("message: ") {
                let mut full_message = value.to_string();
                for continuation in lines {
                    full_message.push('\n');
                    full_message.push_str(continuation);
                }
                error_message = Some(full_message);
                break;
            }
        }

        let advice = advice_kind.map(|kind| Advice {
            kind,
            summary: advice_summary,
            commands: advice_commands,
        });

        Some(Self {
            version,
            side: side?,
            operation: operation?,
            path,
            kind: kind?,
            sources,
            advice,
            message: error_message?,
        })
    }

    pub fn render_for_user(&self) -> String {
        let mut rendered = format!(
            "{} {} failed",
            escape_control_chars(&self.side),
            escape_control_chars(&self.operation)
        );
        if let Some(path) = &self.path {
            rendered.push_str(&format!(" at {}", display_path(path)));
        }
        if self.kind != "other" {
            rendered.push_str(&format!(" ({})", escape_control_chars(&self.kind)));
        }
        if let Some(summary) = first_error_line(&self.message) {
            rendered.push_str(&format!(": {}", escape_control_chars(summary)));
        }
        if let Some(source) = self.sources.first() {
            rendered.push_str(&format!("; caused by: {}", escape_control_chars(source)));
        }
        rendered
    }
}

impl fmt::Display for StructuredSyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "duet-sync-error-v{}", self.version)?;
        writeln!(f, "side: {}", single_line(&self.side))?;
        writeln!(f, "operation: {}", single_line(&self.operation))?;
        if let Some(path) = &self.path {
            writeln!(f, "path: {}", single_line(&path.display().to_string()))?;
        }
        writeln!(f, "kind: {}", single_line(&self.kind))?;
        for source in &self.sources {
            let mut lines = source.split('\n');
            if let Some(first) = lines.next() {
                writeln!(f, "source: {}", single_line(first))?;
                for cont in lines {
                    writeln!(f, "source-cont: {}", single_line(cont))?;
                }
            }
        }
        if let Some(advice) = &self.advice {
            writeln!(f, "advice-kind: {}", advice.kind.wire_name())?;
            if let Some(summary) = &advice.summary {
                writeln!(f, "advice-summary: {}", single_line(summary))?;
            }
            for command in &advice.commands {
                writeln!(f, "advice-command: {}", single_line(command))?;
            }
        }
        write!(f, "message: {}", self.message)
    }
}

pub fn render_rpc_error(error: &RpcError) -> String {
    let message = error.to_string();
    if let Some(sync_error) = StructuredSyncError::parse(&message) {
        sync_error.render_for_user()
    } else {
        escape_control_chars(&message)
    }
}

/// Convert an RPC error into a `Report`, preserving the full diagnostic chain
/// and any structured advice from the server.
#[track_caller]
pub(crate) fn rpc_error_report(context: &str, error: &RpcError) -> Report {
    let raw = error.to_string();
    if let Some(sync_error) = StructuredSyncError::parse(&raw) {
        let mut header = format!(
            "{}: {} {} failed",
            context,
            escape_control_chars(&sync_error.side),
            escape_control_chars(&sync_error.operation),
        );
        if let Some(path) = &sync_error.path {
            header.push_str(&format!(" at {}", display_path(path)));
        }
        if sync_error.kind != "other" {
            header.push_str(&format!(" ({})", escape_control_chars(&sync_error.kind)));
        }
        let mut chain: Vec<String> = Vec::new();
        let message = escape_lines(&sync_error.message);
        if !message.trim().is_empty() {
            chain.push(message);
        }
        for source in &sync_error.sources {
            let escaped = escape_lines(source);
            if !escaped.trim().is_empty() {
                chain.push(escaped);
            }
        }
        let mut report = match chain.pop() {
            Some(root) => match sync_error.advice {
                Some(advice) => advised_error(root, advice),
                None => Report::msg(root),
            },
            None => match sync_error.advice {
                Some(advice) => advised_error(header.clone(), advice),
                None => Report::msg(header.clone()),
            },
        };
        while let Some(mid) = chain.pop() {
            report = report.wrap_err(mid);
        }
        if report.to_string() != header {
            report = report.wrap_err(header);
        }
        return report;
    }
    Report::msg(format!("{}: {}", context, escape_control_chars(&raw)))
}

pub fn render_error(
    side: impl Into<String>,
    operation: impl Into<String>,
    path: Option<PathBuf>,
    error: impl fmt::Debug,
) -> String {
    StructuredSyncError::new(side, operation, path, error).render_for_user()
}

pub fn render_report(
    side: impl Into<String>,
    operation: impl Into<String>,
    path: Option<PathBuf>,
    report: Report,
) -> String {
    StructuredSyncError::from_report(side, operation, path, report).render_for_user()
}

pub fn render_message(
    side: impl Into<String>,
    operation: impl Into<String>,
    path: Option<PathBuf>,
    message: impl Into<String>,
) -> String {
    StructuredSyncError::from_message(side, operation, path, message).render_for_user()
}

fn classify_error_message(message: &str) -> &'static str {
    let message = message.to_lowercase();
    if message.contains("disk quota exceeded")
        || message.contains("quota exceeded")
        || contains_os_error(&message, libc::EDQUOT)
    {
        "quota_exceeded"
    } else if message.contains("no space left on device")
        || message.contains("no space left")
        || contains_os_error(&message, libc::ENOSPC)
    {
        "no_space"
    } else if message.contains("permission denied")
        || message.contains("permissiondenied")
        || contains_os_error(&message, libc::EACCES)
    {
        "permission_denied"
    } else if message.contains("no such file or directory")
        || contains_os_error(&message, libc::ENOENT)
    {
        "not_found"
    } else if message.contains("not a directory") || contains_os_error(&message, libc::ENOTDIR) {
        "not_directory"
    } else {
        "other"
    }
}

/// Match an exact errno, so that `os error 2` is not found in `os error 20`.
fn contains_os_error(message: &str, code: i32) -> bool {
    let needle = format!("os error {code}");
    message.match_indices(&needle).any(|(start, _)| {
        !message[start + needle.len()..].starts_with(|c: char| c.is_ascii_digit())
    })
}

fn single_line(value: &str) -> String {
    escape_control_chars(value)
}

pub(crate) fn display_path(path: &Path) -> String {
    escape_control_chars(&path.display().to_string())
}

/// Keep names from the file system or from the other side from controlling the terminal.
pub(crate) fn escape_control_chars(value: &str) -> String {
    let mut escaped = String::new();
    for c in value.chars() {
        if c.is_control() {
            escaped.extend(c.escape_default());
        } else {
            escaped.push(c);
        }
    }
    escaped
}

/// Like `escape_control_chars`, but for text that has several lines on purpose.
pub(crate) fn escape_lines(text: &str) -> String {
    let lines: Vec<_> = text.split('\n').map(escape_control_chars).collect();
    lines.join("\n")
}

/// Make an error safe to print, whatever names its messages quote.
pub(crate) fn printable(report: Report) -> Report {
    let messages: Vec<_> = report.chain().map(ToString::to_string).collect();
    // Some messages have several lines.
    if !messages
        .iter()
        .any(|message| message.contains(|c: char| c.is_control() && c != '\n'))
    {
        return report;
    }
    let mut messages = messages.iter().rev().map(|message| escape_lines(message));
    let cause = Report::msg(messages.next().unwrap_or_default());
    messages.fold(cause, Report::wrap_err)
}

fn rust_backtrace_enabled() -> bool {
    std::env::var("RUST_BACKTRACE")
        .map(|value| !value.is_empty() && value != "0")
        .unwrap_or(false)
}

fn stderr_uses_color() -> bool {
    if std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()) {
        return false;
    }
    if let Some(force) = std::env::var_os("CLICOLOR_FORCE") {
        return force != "0";
    }
    std::io::stderr().is_terminal()
}

/// Whether any error in `report` carries a `Next` advice block.
pub(crate) fn has_next_advice(report: &Report) -> bool {
    collect_advices(report)
        .iter()
        .any(|advice| advice.kind == AdviceKind::Next)
}

/// Collect advices from a report chain, keeping only the outermost `Next`
/// action (so caller-specific commands override generic inner ones) alongside
/// any distinct `Hint` blocks.
fn collect_advices(report: &Report) -> Vec<Advice> {
    let mut advices = Vec::new();
    let mut has_next = false;
    let mut push = |advice: &Advice| {
        if advice.kind == AdviceKind::Next {
            if has_next {
                return;
            }
            has_next = true;
        }
        if !advices.contains(advice) {
            advices.push(advice.clone());
        }
    };
    // `Report::wrap_err(AdvisedError)` preserves the inner handler/location and
    // exposes the wrapper via `Report::downcast_ref` rather than `chain()`.
    if let Some(advised) = report.downcast_ref::<AdvisedError>() {
        push(&advised.advice);
    }
    for err in report.chain() {
        if let Some(advised) = err.downcast_ref::<AdvisedError>() {
            push(&advised.advice);
        }
    }
    advices
}

fn format_advices(advices: &[Advice], use_color: bool) -> String {
    let mut out = String::new();
    for advice in advices {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        let label = format!("{}:", advice.kind.label());
        let styled_label = if use_color {
            format!("\x1b[1;36m{label}\x1b[0m")
        } else {
            label
        };
        if let Some(summary) = advice.summary.as_deref().filter(|s| !s.trim().is_empty()) {
            let escaped = escape_lines(summary);
            let mut lines = escaped.lines();
            if let Some(first) = lines.next() {
                out.push_str(&format!("{styled_label} {first}"));
            }
            for continuation in lines {
                out.push_str("\n  ");
                out.push_str(continuation);
            }
        } else {
            out.push_str(&styled_label);
        }
        for command in &advice.commands {
            out.push_str("\n  ");
            out.push_str(&escape_control_chars(command));
        }
    }
    out
}

/// Format an error chain for human terminal output without Rust's numbered
/// crash-dump frames, source locations, or backtrace boilerplate.
pub(crate) fn format_cli_error(report: &Report, use_color: bool) -> String {
    let mut messages = Vec::new();
    for err in report.chain() {
        let text = escape_lines(&err.to_string());
        if !text.trim().is_empty() && messages.last().map(String::as_str) != Some(text.as_str()) {
            messages.push(text);
        }
    }
    let advices = collect_advices(report);

    let mut out = String::new();
    let error_label = if use_color {
        "\x1b[1;31mError:\x1b[0m"
    } else {
        "Error:"
    };

    if let Some((headline, causes)) = messages.split_first() {
        let mut lines = headline.lines();
        if let Some(first) = lines.next() {
            out.push_str(&format!("{error_label} {first}"));
        } else {
            out.push_str(error_label);
        }
        for continuation in lines {
            out.push_str("\n  ");
            out.push_str(continuation);
        }
        for cause in causes {
            for line in cause.lines() {
                out.push_str("\n  ");
                out.push_str(line);
            }
        }
    } else {
        out.push_str(error_label);
    }

    let formatted_advices = format_advices(&advices, use_color);
    if !formatted_advices.is_empty() {
        out.push_str("\n\n");
        out.push_str(&formatted_advices);
    }

    out
}

/// Print a user-facing error to stderr, falling back to the full `color_eyre`
/// report when `RUST_BACKTRACE` is enabled (still appending any structured
/// advice so debug output never drops actionable guidance).
pub(crate) fn print_cli_error(report: Report) {
    let use_color = stderr_uses_color();
    if rust_backtrace_enabled() {
        let advices = collect_advices(&report);
        eprintln!("Error: {:?}", printable(report));
        let formatted_advices = format_advices(&advices, use_color);
        if !formatted_advices.is_empty() {
            eprintln!("\n{formatted_advices}");
        }
    } else {
        eprintln!("{}", format_cli_error(&report, use_color));
    }
}

fn first_error_line(message: &str) -> Option<&str> {
    message.lines().map(str::trim).find(|line| !line.is_empty())
}

#[cfg(test)]
mod tests {
    use std::io;

    use color_eyre::eyre::{eyre, WrapErr};

    use super::*;
    use crate::transport::RpcErrorKind;

    #[test]
    fn structured_sync_error_formats_permission_context() {
        let error = StructuredSyncError::remote(
            "save remote state",
            Some(PathBuf::from("state.snp")),
            io::Error::from(io::ErrorKind::PermissionDenied),
        );
        let formatted = error.to_string();

        assert_eq!(error.side, "remote");
        assert_eq!(error.operation, "save remote state");
        assert_eq!(error.path, Some(PathBuf::from("state.snp")));
        assert_eq!(error.kind, "permission_denied");
        assert!(formatted.contains("duet-sync-error-v1"));
        assert!(formatted.contains("side: remote"));
        assert!(formatted.contains("operation: save remote state"));
        assert!(formatted.contains("path: state.snp"));
        assert!(formatted.contains("kind: permission_denied"));
    }

    #[test]
    fn structured_sync_error_parses_and_renders_for_users() {
        let rpc_error = RpcError::new(
            RpcErrorKind::Operation,
            StructuredSyncError::remote(
                "apply details",
                Some(PathBuf::from("blocked/file.txt")),
                io::Error::from(io::ErrorKind::PermissionDenied),
            )
            .to_string(),
        );

        let rendered = render_rpc_error(&rpc_error);

        assert!(rendered.contains("remote apply details failed"));
        assert!(rendered.contains("blocked/file.txt"));
        assert!(rendered.contains("permission_denied"));
    }

    #[test]
    fn setup_message_rendering_keeps_human_hint() {
        let rendered = render_message(
            "setup",
            "open SSH session",
            None,
            "Permission denied (publickey). Try chmod 600 ~/.ssh/id_ed25519.",
        );

        assert!(rendered.contains("setup open SSH session failed"));
        assert!(rendered.contains("permission_denied"));
        assert!(rendered.contains("Try chmod 600"));
        assert!(!rendered.contains("\"Permission denied"));
    }

    #[test]
    fn structured_sync_error_preserves_source_chain() {
        let report = Err::<(), _>(eyre!("inner permission denied"))
            .wrap_err("outer setup failed")
            .unwrap_err();
        let error = StructuredSyncError::from_report(
            "setup",
            "launch server",
            Some(PathBuf::from("remote.log")),
            report,
        );
        let formatted = error.to_string();
        let parsed = StructuredSyncError::parse(&formatted).unwrap();
        let rendered = parsed.render_for_user();

        assert_eq!(parsed.kind, "permission_denied");
        assert_eq!(parsed.sources, vec!["inner permission denied"]);
        assert!(formatted.contains("source: inner permission denied"));
        assert!(rendered.contains("caused by: inner permission denied"));
    }

    #[test]
    fn structured_sync_error_classifies_no_space_and_quota() {
        let no_space = StructuredSyncError::new(
            "local",
            "prepare staged output",
            None,
            io::Error::from_raw_os_error(libc::ENOSPC),
        );
        let quota = StructuredSyncError::new(
            "remote",
            "prepare staged output",
            None,
            io::Error::from_raw_os_error(libc::EDQUOT),
        );

        assert_eq!(no_space.kind, "no_space");
        assert_eq!(quota.kind, "quota_exceeded");
        assert_eq!(
            StructuredSyncError::from_message("local", "write", None, "No space left").kind,
            "no_space"
        );
        assert_eq!(
            StructuredSyncError::from_message("local", "write", None, "disk quota exceeded").kind,
            "quota_exceeded"
        );
    }

    #[test]
    fn os_error_codes_are_matched_exactly() {
        for (message, kind) in [
            ("failed (os error 2)", "not_found"),
            ("failed: os error 2", "not_found"),
            ("failed (os error 20)", "not_directory"),
            ("failed (os error 21)", "other"),
            ("failed (os error 22)", "other"),
            ("failed (os error 24)", "other"),
            ("failed (os error 13)", "permission_denied"),
            ("failed (os error 131)", "other"),
            ("failed (os error 21)\nfailed (os error 2)", "not_found"),
        ] {
            assert_eq!(classify_error_message(message), kind, "{message}");
        }
    }

    #[test]
    fn structured_sync_error_escapes_control_characters_for_users() {
        let rendered = render_message(
            "remote",
            "apply",
            Some(PathBuf::from("bad\x1b[31m\nname")),
            "failed\x1b[0m\x07 path",
        );

        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\x07'));
        assert!(rendered.contains("\\u{1b}"));
        assert!(rendered.contains("\\u{7}"));
        assert!(rendered.contains("\\nname"));
    }

    #[test]
    fn parsed_sync_error_escapes_metadata_for_users() {
        let rpc_error = RpcError::new(
            RpcErrorKind::Operation,
            "duet-sync-error-v1\nside: remote\x1b]2;pwned\x07\noperation: apply\x1b[31m\nkind: permission\x1b[0m\nmessage: failed",
        );

        let rendered = render_rpc_error(&rpc_error);

        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\x07'));
        assert!(rendered.contains("\\u{1b}"));
        assert!(rendered.contains("\\u{7}"));
    }

    #[test]
    fn printed_errors_do_not_control_the_terminal() {
        let report = Err::<(), _>(eyre!("cause \x1b[2J"))
            .wrap_err("first line\nsecond \x07line")
            .unwrap_err();

        let printed = printable(report);

        let messages: Vec<_> = printed.chain().map(ToString::to_string).collect();
        assert_eq!(
            messages,
            ["first line\nsecond \\u{7}line", "cause \\u{1b}[2J"]
        );
        let io_error = std::io::Error::from_raw_os_error(libc::ENOENT);
        let untouched = printable(Report::from(io_error).wrap_err("two\nlines"));
        assert!(untouched.downcast_ref::<std::io::Error>().is_some());
    }

    #[test]
    fn cli_error_formats_causes_and_advice_without_crash_boilerplate() {
        let inner = advised_error(
            "unsupported special file (Unix socket) in sync tree:\n  /tmp/app/admin.sock",
            Advice::hint_with_commands(
                "add a pattern to [ignore] or [prune], or exclude it:",
                [
                    "-app/admin.sock".to_string(),
                    "--exclude app/admin.sock".to_string(),
                ],
            ),
        );
        let report = inner.wrap_err("scanner failed");
        let rendered = format_cli_error(&report, false);

        assert_eq!(
            rendered,
            "Error: scanner failed\n  \
             unsupported special file (Unix socket) in sync tree:\n    \
             /tmp/app/admin.sock\n\n\
             Hint: add a pattern to [ignore] or [prune], or exclude it:\n  \
             -app/admin.sock\n  \
             --exclude app/admin.sock"
        );
        assert!(!rendered.contains("Location:"));
        assert!(!rendered.contains("RUST_BACKTRACE"));
    }

    #[test]
    fn cli_error_escapes_control_chars_in_causes_and_advice() {
        let report = wrap_with_advice(
            eyre!("bad\x1b[31m cause"),
            "outer\x07 headline",
            Advice::next("run:", ["duet bad\x1b[2Jname".to_string()]),
        );
        let rendered = format_cli_error(&report, false);

        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\x07'));
        assert!(rendered.contains("outer\\u{7} headline"), "{}", rendered);
        assert!(rendered.contains("bad\\u{1b}[31m cause"), "{}", rendered);
        assert!(rendered.contains("duet bad\\u{1b}[2Jname"), "{}", rendered);
    }

    #[test]
    fn structured_sync_error_preserves_multiline_sources_and_advice_across_rpc() {
        let inner = advised_error(
            "unsupported special file (Unix socket) in sync tree:\n  /remote/a/b.sock",
            Advice::hint_with_commands("exclude it:", ["--exclude a/b.sock".to_string()]),
        )
        .wrap_err("scanner failed");
        let wire = StructuredSyncError::from_report("remote", "scan", None, inner).to_string();
        let rpc_err = RpcError::new(RpcErrorKind::Operation, wire);
        let report = rpc_error_report("Couldn't scan remote", &rpc_err);
        let rendered = format_cli_error(&report, false);

        assert!(
            rendered.contains(
                "Error: Couldn't scan remote: remote scan failed\n  \
                 scanner failed\n  \
                 unsupported special file (Unix socket) in sync tree:\n    \
                 /remote/a/b.sock"
            ),
            "{}",
            rendered
        );
        assert!(
            rendered.contains("\n\nHint: exclude it:\n  --exclude a/b.sock"),
            "{}",
            rendered
        );
        assert!(!rendered.contains("\\n"), "{}", rendered);
    }

    #[test]
    fn shell_quote_leaves_plain_paths_unquoted_quotes_spaces_and_rejects_control_chars() {
        assert_eq!(shell_quote("cole").as_deref(), Some("cole"));
        assert_eq!(
            shell_quote("Projects/iPad/admin.sock").as_deref(),
            Some("Projects/iPad/admin.sock")
        );
        assert_eq!(
            shell_quote("my dir/file's.txt").as_deref(),
            Some("'my dir/file'\\''s.txt'")
        );
        assert_eq!(shell_quote("").as_deref(), Some("''"));
        assert_eq!(shell_quote("bad\nname"), None);
        assert_eq!(shell_quote("bad\x1bname"), None);
    }

    #[test]
    fn outer_next_advice_overrides_generic_inner_next_advice() {
        let inner = advised_error(
            "inner failure",
            Advice::next("inspect:", ["duet recover /tmp/state.snp".to_string()]),
        );
        let outer = wrap_with_advice(
            inner,
            "outer failure",
            Advice::next("inspect:", ["duet recover cole".to_string()]),
        );
        let rendered = format_cli_error(&outer, false);
        assert!(rendered.contains("\n  duet recover cole"), "{}", rendered);
        assert!(
            !rendered.contains("duet recover /tmp/state.snp"),
            "{}",
            rendered
        );
    }

    #[test]
    fn structured_sync_error_preserves_wrapped_advice_across_rpc() {
        let wrapped = wrap_with_advice(
            eyre!("journal damaged"),
            "cannot recover",
            Advice::next("inspect:", ["duet recover /tmp/state.snp".to_string()]),
        );
        let wire =
            StructuredSyncError::from_report("remote", "open state", None, wrapped).to_string();
        let rpc_err = RpcError::new(RpcErrorKind::Operation, wire);
        let report = rpc_error_report("Couldn't open remote state", &rpc_err);
        let rendered = format_cli_error(&report, false);

        assert!(
            rendered.contains("\n\nNext: inspect:\n  duet recover /tmp/state.snp"),
            "{}",
            rendered
        );
    }

    #[test]
    fn shell_quote_path_rejects_non_utf8() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let invalid = Path::new(OsStr::from_bytes(b"bad\xffpath"));
        assert_eq!(shell_quote_path(invalid), None);
        assert_eq!(
            shell_quote_path(Path::new("good/path.snp")).as_deref(),
            Some("good/path.snp")
        );
    }

    #[test]
    fn color_output_uses_direct_ansi_independent_of_stdout() {
        let report = advised_error("failed", Advice::hint("try again"));
        let colored = format_cli_error(&report, true);
        assert!(colored.starts_with("\x1b[1;31mError:\x1b[0m failed"));
        assert!(colored.contains("\x1b[1;36mHint:\x1b[0m try again"));
    }
}
