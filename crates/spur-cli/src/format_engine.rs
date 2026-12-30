// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Slurm-compatible format string engine.
//!
//! Parses format strings like `"%.18i %.9P %.8j %.8u %.2t %10M %6D %R"`
//! where each specifier is `%[flags][width][.precision]<letter>`.
//!
//! Non-specifier characters (spaces, commas, etc.) are preserved as literal
//! tokens so that `%k,%A` emits `comment,jobid` with no extra spacing.

/// A parsed format field.
#[derive(Debug, Clone)]
pub struct FormatField {
    /// The format specifier character (e.g., 'i' for job ID).
    pub spec: char,
    /// Minimum field width. 0 means no minimum.
    pub width: usize,
    /// Right-align (default) vs left-align.
    pub right_align: bool,
    /// Truncate to this width (via leading dot, e.g., %.18i).
    pub truncate: Option<usize>,
    /// The column header for this field.
    pub header: String,
}

/// A token in a parsed format string: either a field specifier or literal text.
#[derive(Debug, Clone)]
pub enum FormatToken {
    Field(FormatField),
    Literal(String),
}

/// Parse a Slurm format string into tokens (fields + literal runs).
///
/// Format: `%[.][width]<spec>` where:
/// - Leading `.` means truncate to width
/// - No `.` means pad to width
/// - Negative width means left-align
/// - `%%` produces a literal `%`
/// - Any characters between specifiers are preserved as `Literal` tokens
pub fn parse_format(fmt: &str, header_map: &dyn Fn(char) -> &'static str) -> Vec<FormatToken> {
    let mut tokens = Vec::new();
    let mut chars = fmt.chars().peekable();
    let mut literal_buf = String::new();

    while let Some(c) = chars.next() {
        if c != '%' {
            literal_buf.push(c);
            continue;
        }

        // Check for %%
        if chars.peek() == Some(&'%') {
            chars.next();
            literal_buf.push('%');
            continue;
        }

        // Flush accumulated literal text before parsing the field
        if !literal_buf.is_empty() {
            tokens.push(FormatToken::Literal(std::mem::take(&mut literal_buf)));
        }

        let mut truncate = false;
        let mut width: i32 = 0;
        let mut has_width = false;
        let mut hash_flag = false;

        // Leading # = variable-width, left-aligned (no padding/truncation)
        if chars.peek() == Some(&'#') {
            hash_flag = true;
            chars.next();
        }

        // Leading dot = truncate mode
        if chars.peek() == Some(&'.') {
            truncate = true;
            chars.next();
        }

        // Width (possibly negative for left-align)
        let mut negative = chars.peek() == Some(&'-');
        if negative {
            chars.next();
        }

        if hash_flag {
            negative = true; // # implies left-align
        }

        while let Some(&d) = chars.peek() {
            if d.is_ascii_digit() {
                has_width = true;
                width = width * 10 + (d as i32 - '0' as i32);
                chars.next();
            } else {
                break;
            }
        }

        if negative {
            width = -width;
        }

        // Spec character
        let spec = match chars.next() {
            Some(s) => s,
            None => break,
        };

        let abs_width = width.unsigned_abs() as usize;
        let right_align = if hash_flag { false } else { width >= 0 };
        let header = header_map(spec).to_string();

        tokens.push(FormatToken::Field(FormatField {
            spec,
            width: abs_width,
            right_align,
            truncate: if truncate && has_width {
                Some(abs_width)
            } else {
                None
            },
            header,
        }));
    }

    // Flush trailing literal
    if !literal_buf.is_empty() {
        tokens.push(FormatToken::Literal(literal_buf));
    }

    tokens
}

/// Parse sacct/sreport-style comma-separated field names, unlike squeue/sinfo's `%`-specifiers.
/// An unknown name is skipped. [`parse_named_format_strict`] reports it instead.
pub fn parse_named_format(
    fmt: &str,
    name_to_spec: &dyn Fn(&str) -> Option<char>,
    header_map: &dyn Fn(char) -> &'static str,
) -> Vec<FormatToken> {
    parse_named_items(fmt, &|name| {
        name_to_spec(name).map(|spec| (spec, header_map(spec)))
    })
    .0
}

/// [`parse_named_format`], but the first unknown name is `Invalid field requested: {name}`.
/// `field` maps a name to its letter and header, so several names can share one letter.
pub fn parse_named_format_strict(
    fmt: &str,
    field: &dyn Fn(&str) -> Option<(char, &'static str)>,
) -> anyhow::Result<Vec<FormatToken>> {
    let (tokens, first_unknown) = parse_named_items(fmt, field);
    if let Some(name) = first_unknown {
        anyhow::bail!("Invalid field requested: {name}");
    }
    Ok(tokens)
}

/// The tokens for the known names, and the first unknown name.
fn parse_named_items<'a>(
    fmt: &'a str,
    field: &dyn Fn(&str) -> Option<(char, &'static str)>,
) -> (Vec<FormatToken>, Option<&'a str>) {
    let mut tokens = Vec::new();
    let mut first_unknown = None;
    let items: Vec<&str> = fmt.split(',').collect();
    for (i, item) in items.iter().enumerate() {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let (name, width) = match item.split_once('%') {
            Some((n, w)) => (n.trim(), w.trim().parse::<i32>().unwrap_or(0)),
            None => (item, 0),
        };
        let Some((spec, header)) = field(name) else {
            // A bare `%width` has no name; report the token the user typed.
            let typed = if name.is_empty() { item } else { name };
            first_unknown = first_unknown.or(Some(typed));
            continue;
        };
        let abs_width = width.unsigned_abs() as usize;
        tokens.push(FormatToken::Field(FormatField {
            spec,
            width: abs_width,
            right_align: width >= 0,
            truncate: if abs_width > 0 { Some(abs_width) } else { None },
            header: header.to_string(),
        }));
        if i + 1 < items.len() {
            tokens.push(FormatToken::Literal(" ".to_string()));
        }
    }
    (tokens, first_unknown)
}

/// Parse Slurm's `-O`/`--Format` grammar: a comma-separated list of fields, each
/// `type[:[.][size][suffix]]`. `size` is a minimum width (default 20), a leading
/// `.` right-justifies (default is left), and any trailing text is a literal
/// suffix appended after the field. Unlike the `%`-form, `size` never truncates.
///
/// Unlike [`parse_named_format`] (sacct's `Name%width` form), fields are not
/// separated by an implicit space — Slurm relies on width padding — so callers
/// add separators via the suffix if they want them. An unrecognized field name
/// is an error, as in [`parse_named_format_strict`], rather than being silently dropped.
pub fn parse_format2(
    fmt: &str,
    name_to_spec: &dyn Fn(&str) -> Option<char>,
    header_map: &dyn Fn(char) -> &'static str,
) -> anyhow::Result<Vec<FormatToken>> {
    let mut tokens = Vec::new();
    for item in fmt.split(',') {
        if item.trim().is_empty() {
            continue;
        }

        // Trim only the field name; the suffix (text after size) is preserved
        // verbatim, including a trailing space used purely as a separator.
        let (name, spec_part) = match item.split_once(':') {
            Some((n, rest)) => (n.trim(), Some(rest)),
            None => (item.trim(), None),
        };

        let Some(spec) = name_to_spec(name) else {
            anyhow::bail!("Invalid field requested: {name}");
        };

        let mut right_align = false;
        let mut width = 20usize;
        let mut suffix = String::new();
        if let Some(rest) = spec_part {
            let mut chars = rest.chars().peekable();
            if chars.peek() == Some(&'.') {
                right_align = true;
                chars.next();
            }
            let digits: String =
                std::iter::from_fn(|| chars.next_if(|c| c.is_ascii_digit())).collect();
            if !digits.is_empty() {
                width = digits.parse().unwrap_or(20);
            }
            suffix = chars.collect();
        }

        tokens.push(FormatToken::Field(FormatField {
            spec,
            width,
            right_align,
            truncate: None,
            header: header_map(spec).to_string(),
        }));
        if !suffix.is_empty() {
            tokens.push(FormatToken::Literal(suffix));
        }
    }

    if !tokens.iter().any(|t| matches!(t, FormatToken::Field(_))) {
        anyhow::bail!("no recognized fields in Format='{fmt}'");
    }
    Ok(tokens)
}

/// Format a single row using parsed tokens and a value resolver.
pub fn format_row(tokens: &[FormatToken], resolver: &dyn Fn(char) -> String) -> String {
    let mut out = String::new();

    for token in tokens {
        match token {
            FormatToken::Field(field) => {
                let value = resolver(field.spec);
                out.push_str(&format_field(&value, field));
            }
            FormatToken::Literal(lit) => out.push_str(lit),
        }
    }

    out.trim_end().to_string()
}

/// Format the header row.
pub fn format_header(tokens: &[FormatToken]) -> String {
    let mut out = String::new();

    for token in tokens {
        match token {
            FormatToken::Field(field) => {
                out.push_str(&format_field(&field.header, field));
            }
            FormatToken::Literal(lit) => out.push_str(lit),
        }
    }

    out.trim_end().to_string()
}

/// Format a single field value with width/alignment/truncation.
fn format_field(value: &str, field: &FormatField) -> String {
    let mut s = value.to_string();

    // Truncate if specified
    if let Some(max) = field.truncate {
        if let Some((end, _)) = s.char_indices().nth(max) {
            s.truncate(end);
        }
    }

    // Pad to width
    if field.width > 0 {
        if field.right_align {
            format!("{:>width$}", s, width = field.width)
        } else {
            format!("{:<width$}", s, width = field.width)
        }
    } else {
        s
    }
}

/// Separator used by Slurm's `--parsable` family.
const DELIMITER: char = '|';

/// How a row's fields are separated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RowLayout {
    /// Padded to each field's width, the human-readable table.
    #[default]
    Aligned,
    /// Slurm's `-P`/`--parsable2`: delimited, no closing delimiter.
    Delimited,
    /// Slurm's `-p`/`--parsable`: delimited, with a closing delimiter.
    DelimitedTrailing,
}

/// Header visibility and row layout, resolved once from a command's flags and passed to
/// wherever it prints.
#[derive(Debug, Clone, Copy, Default)]
pub struct OutputStyle {
    noheader: bool,
    layout: RowLayout,
}

impl OutputStyle {
    pub fn new(noheader: bool, layout: RowLayout) -> Self {
        Self { noheader, layout }
    }

    /// The header block: nothing when suppressed, a single delimited line, or a padded
    /// header plus its dashed rule.
    pub fn header_lines(&self, tokens: &[FormatToken]) -> Vec<String> {
        if self.noheader {
            return Vec::new();
        }

        if let Some(trailing) = self.delimited() {
            return vec![join_fields(tokens, &|field| field.header.clone(), trailing)];
        }

        let header = format_header(tokens);
        let rule = header
            .chars()
            .map(|c| if c == ' ' { ' ' } else { '-' })
            .collect();
        vec![header, rule]
    }

    pub fn print_header(&self, tokens: &[FormatToken]) {
        for line in self.header_lines(tokens) {
            println!("{line}");
        }
    }

    /// For callers printing a fixed-width table that `format_engine` does not model.
    pub fn shows_header(&self) -> bool {
        !self.noheader
    }

    pub fn is_delimited(&self) -> bool {
        self.delimited().is_some()
    }

    pub fn row(&self, tokens: &[FormatToken], resolver: &dyn Fn(char) -> String) -> String {
        match self.delimited() {
            Some(trailing) => join_fields(tokens, &|field| resolver(field.spec), trailing),
            None => format_row(tokens, resolver),
        }
    }

    /// `Some(trailing)` when delimited, where `trailing` asks for a closing delimiter.
    fn delimited(&self) -> Option<bool> {
        match self.layout {
            RowLayout::Aligned => None,
            RowLayout::Delimited => Some(false),
            RowLayout::DelimitedTrailing => Some(true),
        }
    }
}

/// Join field values with the delimiter, unpadded and untruncated; literal spacing tokens
/// are dropped. Empty values keep their separators so the field count stays fixed.
fn join_fields(
    tokens: &[FormatToken],
    value: &dyn Fn(&FormatField) -> String,
    trailing: bool,
) -> String {
    let mut out = String::new();
    let mut seen_field = false;

    for token in tokens {
        let FormatToken::Field(field) = token else {
            continue;
        };
        if seen_field {
            out.push(DELIMITER);
        }
        out.push_str(&value(field));
        seen_field = true;
    }

    if trailing && seen_field {
        out.push(DELIMITER);
    }

    out
}

/// Resolve a `format=` parameter into tokens.
///
/// - `"all"` (case-insensitive) expands `all_format` via `parse_format`.
/// - Any other value is parsed as comma-separated field names via `parse_named_format`.
/// - Returns an error if the value contains no recognized field names (with `valid_hint`).
/// - `None` falls back to `default_format` via `parse_format`.
pub fn resolve_format(
    format_param: Option<&str>,
    default_format: &str,
    all_format: &str,
    name_to_spec: &dyn Fn(&str) -> Option<char>,
    header_map: &dyn Fn(char) -> &'static str,
    valid_hint: &str,
) -> anyhow::Result<Vec<FormatToken>> {
    match format_param {
        Some(fmt) if fmt.eq_ignore_ascii_case("all") => Ok(parse_format(all_format, header_map)),
        Some(fmt) => {
            let f = parse_named_format(fmt, name_to_spec, header_map);
            let has_fields = f.iter().any(|t| matches!(t, FormatToken::Field(_)));
            if !has_fields {
                anyhow::bail!("no recognized fields in format='{fmt}'. Valid fields: {valid_hint}");
            }
            Ok(f)
        }
        None => Ok(parse_format(default_format, header_map)),
    }
}

/// Default squeue format string (matches Slurm default).
pub const SQUEUE_DEFAULT_FORMAT: &str = "%.18i %.9P %.8j %.8u %.2t %10M %6D %R";

/// Default sinfo format string.
pub const SINFO_DEFAULT_FORMAT: &str = "%#P %5a %.10l %.6D %.6t %N";

/// sinfo `-R` / `--list-reasons` format string (matches Slurm).
pub const SINFO_LIST_REASONS_FORMAT: &str = "%20E %9u %19H %N";

/// sinfo `-R -l` / `--long --list-reasons` format string (matches Slurm).
pub const SINFO_LIST_REASONS_LONG_FORMAT: &str = "%20E %12U %19H %6t %N";

// Cluster columns use non-letter specs because every letter is a Slurm
// specifier; `-O` names map to these, and the engine accepts them after `%`.
pub const SPEC_K8S_CLUSTER: char = '@';
pub const SPEC_K8S_PHASE: char = '^';
pub const SPEC_K8S_CONTROL_PLANE: char = '&';
pub const SPEC_K8S_API: char = '~';
pub const SPEC_REQ_SWITCH: char = '<';
pub const SPEC_WAIT4SWITCH: char = '>';

/// Header names for squeue format specifiers.
pub fn squeue_header(spec: char) -> &'static str {
    match spec {
        'i' => "JOBID",
        'j' => "NAME",
        'u' => "USER",
        'P' => "PARTITION",
        't' => "ST",
        'T' => "STATE",
        'M' => "TIME",
        'l' => "TIME_LIMIT",
        'D' => "NODES",
        'R' => "NODELIST(REASON)",
        'C' => "CPUS",
        'a' => "ACCOUNT",
        'p' => "PRIORITY",
        'Q' => "PRIORITY",
        'S' => "START_TIME",
        'V' => "SUBMIT_TIME",
        'e' => "END_TIME",
        'Z' => "WORK_DIR",
        'o' => "COMMAND",
        'q' => "QOS",
        'r' => "REASON",
        'n' => "NAME",
        'N' => "NODELIST",
        'b' => "GRES",
        'L' => "TIME_LEFT",
        'v' => "RESERVATION",
        'k' => "COMMENT",
        'A' => "ARRAY_JOB_ID",
        'Y' => "SCHEDNODES",
        'W' => "BORROWED",
        SPEC_K8S_CLUSTER => "K8S_CLUSTER",
        SPEC_K8S_PHASE => "K8S_PHASE",
        SPEC_K8S_CONTROL_PLANE => "K8S_CONTROL_PLANE",
        SPEC_K8S_API => "K8S_API",
        SPEC_REQ_SWITCH => "REQ_SWITCH",
        SPEC_WAIT4SWITCH => "WAIT4SWITCH",
        _ => "?",
    }
}

/// Header names for sinfo format specifiers.
pub fn sinfo_header(spec: char) -> &'static str {
    match spec {
        'P' => "PARTITION",
        'a' => "AVAIL",
        'l' => "TIMELIMIT",
        'D' => "NODES",
        't' => "STATE",
        'T' => "STATE",
        'N' => "NODELIST",
        'C' => "CPUS(A/I/O/T)",
        'c' => "CPUS",
        'm' => "MEMORY",
        'f' => "AVAIL_FEATURES",
        'G' => "GRES",
        'R' => "PARTITION",
        'n' => "HOSTNAMES",
        'O' => "CPU_LOAD",
        'e' => "FREE_MEM",
        'E' => "REASON",
        'H' => "TIMESTAMP",
        'u' | 'U' => "USER",
        'z' => "S:C:T",
        _ => "?",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_default_squeue_format() {
        let tokens = parse_format(SQUEUE_DEFAULT_FORMAT, &squeue_header);
        let field_count = tokens
            .iter()
            .filter(|t| matches!(t, FormatToken::Field(_)))
            .count();
        assert_eq!(field_count, 8);

        let first = match &tokens[0] {
            FormatToken::Field(f) => f,
            _ => panic!("expected field"),
        };
        assert_eq!(first.spec, 'i');
        assert_eq!(first.width, 18);
        assert!(first.truncate.is_some());
    }

    #[test]
    fn test_format_row() {
        let tokens = parse_format("%.8i %.9P %.8j", &squeue_header);
        let row = format_row(&tokens, &|spec| match spec {
            'i' => "12345".into(),
            'P' => "gpu".into(),
            'j' => "train".into(),
            _ => "?".into(),
        });
        assert_eq!(row, "   12345       gpu    train");
    }

    #[test]
    fn test_truncation() {
        let tokens = parse_format("%.5j", &squeue_header);
        let row = format_row(&tokens, &|spec| match spec {
            'j' => "very_long_job_name".into(),
            _ => "?".into(),
        });
        assert_eq!(row, "very_");
    }

    #[test]
    fn test_truncation_counts_characters() {
        let tokens = parse_format("%.8j|", &squeue_header);
        let row = |name: &str| format_row(&tokens, &|_| name.to_string());

        assert_eq!(row("模型训练"), "    模型训练|");
        assert_eq!(row("entraînement"), "entraîne|");
    }

    #[test]
    fn test_left_align() {
        let tokens = parse_format("%-10j", &squeue_header);
        let row = format_row(&tokens, &|spec| match spec {
            'j' => "short".into(),
            _ => "?".into(),
        });
        assert_eq!(row, "short");
    }

    #[test]
    fn test_header() {
        let tokens = parse_format("%.18i %.9P %.8j", &squeue_header);
        let header = format_header(&tokens);
        assert!(header.contains("JOBID"));
        assert!(header.contains("PARTITION"));
        assert!(header.contains("NAME"));
    }

    #[test]
    fn test_literal_comma_preserved() {
        let tokens = parse_format("%k,%A", &squeue_header);
        assert_eq!(tokens.len(), 3);
        assert!(matches!(&tokens[0], FormatToken::Field(f) if f.spec == 'k'));
        assert!(matches!(&tokens[1], FormatToken::Literal(s) if s == ","));
        assert!(matches!(&tokens[2], FormatToken::Field(f) if f.spec == 'A'));

        let row = format_row(&tokens, &|spec| match spec {
            'k' => "mycomment".into(),
            'A' => "42".into(),
            _ => "?".into(),
        });
        assert_eq!(row, "mycomment,42");
    }

    #[test]
    fn test_percent_percent_becomes_literal() {
        let tokens = parse_format("%%done", &squeue_header);
        assert_eq!(tokens.len(), 1);
        assert!(matches!(&tokens[0], FormatToken::Literal(s) if s == "%done"));
    }

    #[test]
    fn test_default_format_spacing_unchanged() {
        let tokens = parse_format("%.8i %.9P", &squeue_header);
        let row = format_row(&tokens, &|spec| match spec {
            'i' => "1".into(),
            'P' => "gpu".into(),
            _ => "?".into(),
        });
        assert_eq!(row, "       1       gpu");
    }

    fn test_name_to_spec(name: &str) -> Option<char> {
        match name.to_lowercase().as_str() {
            "jobid" => Some('i'),
            "partition" => Some('P'),
            "jobname" => Some('j'),
            _ => None,
        }
    }

    #[test]
    fn parse_named_format_comma_separated_names() {
        let tokens = parse_named_format(
            "JobID,Partition,JobName",
            &test_name_to_spec,
            &squeue_header,
        );
        let field_count = tokens
            .iter()
            .filter(|t| matches!(t, FormatToken::Field(_)))
            .count();
        assert_eq!(field_count, 3);
        let specs: Vec<char> = tokens
            .iter()
            .filter_map(|t| match t {
                FormatToken::Field(f) => Some(f.spec),
                _ => None,
            })
            .collect();
        assert_eq!(specs, vec!['i', 'P', 'j']);
    }

    #[test]
    fn parse_named_format_applies_percent_width() {
        let tokens = parse_named_format("JobName%20", &test_name_to_spec, &squeue_header);
        let field = match &tokens[0] {
            FormatToken::Field(f) => f,
            _ => panic!("expected field"),
        };
        assert_eq!(field.width, 20);
        assert!(field.right_align);
        assert_eq!(field.truncate, Some(20));
    }

    #[test]
    fn parse_named_format_negative_width_left_aligns() {
        let tokens = parse_named_format("JobName%-20", &test_name_to_spec, &squeue_header);
        let field = match &tokens[0] {
            FormatToken::Field(f) => f,
            _ => panic!("expected field"),
        };
        assert_eq!(field.width, 20);
        assert!(!field.right_align);
    }

    #[test]
    fn parse_named_format_skips_unknown_field_names() {
        let tokens = parse_named_format(
            "JobID,NotAField,Partition",
            &test_name_to_spec,
            &squeue_header,
        );
        let field_count = tokens
            .iter()
            .filter(|t| matches!(t, FormatToken::Field(_)))
            .count();
        assert_eq!(field_count, 2);
    }

    fn test_field(name: &str) -> Option<(char, &'static str)> {
        test_name_to_spec(name).map(|spec| (spec, squeue_header(spec)))
    }

    #[test]
    fn parse_named_format_strict_names_an_unknown_field() {
        let err = parse_named_format_strict("JobID,NotAField,Partition", &test_field).unwrap_err();
        assert_eq!(err.to_string(), "Invalid field requested: NotAField");
    }

    #[test]
    fn parse_named_format_strict_names_a_bare_width() {
        let err = parse_named_format_strict("%20", &test_field).unwrap_err();
        assert_eq!(err.to_string(), "Invalid field requested: %20");
    }

    #[test]
    fn parse_named_format_strict_strips_a_width_from_an_unknown_field() {
        let err = parse_named_format_strict("NotAField%10", &test_field).unwrap_err();
        assert_eq!(err.to_string(), "Invalid field requested: NotAField");
    }

    #[test]
    fn parse_named_format_strict_takes_each_header_from_the_lookup() {
        let shared = |name: &str| match name {
            "First" => Some(('-', "First")),
            "Second" => Some(('-', "Second")),
            _ => None,
        };
        let tokens = parse_named_format_strict("First,Second", &shared).unwrap();
        let headers: Vec<&str> = only_fields(&tokens)
            .iter()
            .map(|field| field.header.as_str())
            .collect();
        assert_eq!(headers, ["First", "Second"]);
    }

    #[test]
    fn parse_named_format_strict_keeps_a_width_on_a_known_field() {
        let tokens = parse_named_format_strict("JobName%20,JobID%-8", &test_field).unwrap();
        let fields = only_fields(&tokens);
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].spec, 'j');
        assert_eq!(fields[0].width, 20);
        assert!(fields[0].right_align);
        assert_eq!(fields[1].spec, 'i');
        assert_eq!(fields[1].width, 8);
        assert!(!fields[1].right_align);
    }

    #[test]
    fn parse_named_format_is_case_insensitive() {
        let tokens = parse_named_format("jobid,PARTITION", &test_name_to_spec, &squeue_header);
        let field_count = tokens
            .iter()
            .filter(|t| matches!(t, FormatToken::Field(_)))
            .count();
        assert_eq!(field_count, 2);
    }

    fn only_fields(tokens: &[FormatToken]) -> Vec<&FormatField> {
        tokens
            .iter()
            .filter_map(|t| match t {
                FormatToken::Field(f) => Some(f),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn parse_format2_defaults_width_20_and_left_aligns() {
        let tokens = parse_format2("JobID", &test_name_to_spec, &squeue_header).unwrap();
        let fields = only_fields(&tokens);
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].spec, 'i');
        assert_eq!(fields[0].width, 20);
        assert!(!fields[0].right_align);
        assert_eq!(fields[0].truncate, None);
    }

    #[test]
    fn parse_format2_colon_size_and_dot_right_justifies() {
        let tokens =
            parse_format2("JobID:.10,Partition:8", &test_name_to_spec, &squeue_header).unwrap();
        let fields = only_fields(&tokens);
        assert_eq!(fields[0].spec, 'i');
        assert_eq!(fields[0].width, 10);
        assert!(fields[0].right_align, "leading dot must right-justify");
        assert_eq!(fields[1].spec, 'P');
        assert_eq!(fields[1].width, 8);
        assert!(!fields[1].right_align);
    }

    #[test]
    fn parse_format2_emits_suffix_as_literal() {
        let tokens = parse_format2("JobID:10|", &test_name_to_spec, &squeue_header).unwrap();
        assert!(matches!(&tokens[0], FormatToken::Field(f) if f.spec == 'i' && f.width == 10));
        assert!(matches!(&tokens[1], FormatToken::Literal(s) if s == "|"));
    }

    #[test]
    fn parse_format2_preserves_whitespace_suffix() {
        // A trailing space is a valid separator suffix and must survive parsing.
        let tokens =
            parse_format2("JobID:10 ,Partition", &test_name_to_spec, &squeue_header).unwrap();
        assert!(matches!(&tokens[0], FormatToken::Field(f) if f.spec == 'i' && f.width == 10));
        assert!(matches!(&tokens[1], FormatToken::Literal(s) if s == " "));
        assert!(matches!(&tokens[2], FormatToken::Field(f) if f.spec == 'P'));
    }

    #[test]
    fn parse_format2_is_case_insensitive_and_has_no_implicit_spacing() {
        let tokens =
            parse_format2("jobid:3,partition:3", &test_name_to_spec, &squeue_header).unwrap();
        // No literal tokens between fields (unlike parse_named_format).
        assert_eq!(only_fields(&tokens).len(), 2);
        assert!(!tokens.iter().any(|t| matches!(t, FormatToken::Literal(_))));
    }

    #[test]
    fn parse_format2_rejects_unknown_field() {
        let err = parse_format2("JobID,NotAField", &test_name_to_spec, &squeue_header).unwrap_err();
        assert!(err.to_string().contains("NotAField"));
    }

    /// Two padded columns, `JOBID` then `NAME`, with a literal space between them.
    fn styled_tokens() -> Vec<FormatToken> {
        parse_format("%.10i %.8j", &squeue_header)
    }

    fn styled_row(style: OutputStyle, name: &str) -> String {
        style.row(&styled_tokens(), &|spec| match spec {
            'i' => "42".to_string(),
            'j' => name.to_string(),
            other => panic!("unexpected spec {other}"),
        })
    }

    #[test]
    fn aligned_style_is_byte_identical_to_the_padded_helpers() {
        let tokens = styled_tokens();
        let style = OutputStyle::default();

        assert_eq!(styled_row(style, "train"), "        42    train");
        assert_eq!(
            style.header_lines(&tokens),
            vec!["     JOBID     NAME", "     -----     ----"]
        );
    }

    #[test]
    fn parsable2_joins_fields_with_a_pipe_and_no_trailing_pipe() {
        let style = OutputStyle::new(false, RowLayout::Delimited);

        assert_eq!(styled_row(style, "train"), "42|train");
        assert_eq!(style.header_lines(&styled_tokens()), vec!["JOBID|NAME"]);
    }

    #[test]
    fn parsable_appends_a_trailing_pipe() {
        let style = OutputStyle::new(false, RowLayout::DelimitedTrailing);

        assert_eq!(styled_row(style, "train"), "42|train|");
        assert_eq!(style.header_lines(&styled_tokens()), vec!["JOBID|NAME|"]);
    }

    #[test]
    fn delimited_rows_keep_an_empty_trailing_field() {
        // Trimming here would drop the last separator and change the field count a
        // script sees, which is the whole point of asking for delimited output.
        assert_eq!(
            styled_row(OutputStyle::new(false, RowLayout::Delimited), ""),
            "42|"
        );
        assert_eq!(
            styled_row(OutputStyle::new(false, RowLayout::DelimitedTrailing), ""),
            "42||"
        );
    }

    #[test]
    fn delimited_output_drops_padding_and_truncation() {
        let tokens = parse_format("%.3i", &squeue_header);
        let long = |_: char| "1234567890".to_string();

        assert_eq!(format_row(&tokens, &long), "123");
        assert_eq!(
            OutputStyle::new(false, RowLayout::Delimited).row(&tokens, &long),
            "1234567890"
        );
    }

    #[test]
    fn noheader_suppresses_the_header_in_every_layout() {
        for layout in [
            RowLayout::Aligned,
            RowLayout::Delimited,
            RowLayout::DelimitedTrailing,
        ] {
            let style = OutputStyle::new(true, layout);
            assert!(
                style.header_lines(&styled_tokens()).is_empty(),
                "{layout:?} emitted a header"
            );
        }
    }
}
