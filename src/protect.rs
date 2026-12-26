use thiserror::Error;

use crate::adapter::{TranslateRequest, Translator};

const PLACEHOLDER_PREFIX: &str = "ZXQ";
const PLACEHOLDER_SUFFIX: &str = "QXZ";

// ponytail: prefix-list covers common unambiguous dev CLIs without a full shell parser;
// inline backticks handle arbitrary commands.
const UNAMBIGUOUS_CLIS: &[&str] = &[
    "cargo", "git", "rustc", "rustup", "npm", "pnpm", "yarn", "bun", "npx", "pytest", "pip",
    "pip3", "python3", "uv", "ruff", "docker", "kubectl", "helm", "rtk", "gh", "brew", "laam",
];

const AMBIGUOUS_CLIS: &[&str] = &[
    "go", "make", "node", "python", "curl", "ssh", "scp", "chmod", "chown", "mkdir", "rm", "cp",
    "mv", "ls", "cat", "grep", "rg", "fd", "jq", "sed", "awk",
];

const KNOWN_EXTENSIONS: &[&str] = &[
    "rs", "toml", "lock", "md", "json", "jsonl", "yaml", "yml", "js", "cjs", "mjs", "ts", "tsx",
    "jsx", "py", "go", "sh", "zsh", "bash", "txt", "html", "css", "scss", "sql", "env", "example",
    "bak", "log", "xml", "csv", "proto", "c", "cc", "cpp", "h", "hpp", "java", "kt", "swift", "rb",
    "php", "lua", "zig", "wasm", "sqlite",
];

/// Prompt text with code, paths, commands, URLs, numbers, and quoted literals masked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedText {
    masked: String,
    literals: Vec<String>,
}

/// Validation failure while restoring protected literals into translated output.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RestoreError {
    #[error("missing placeholder for literal #{index}")]
    MissingPlaceholder { index: usize },

    #[error("duplicate placeholder for literal #{index}")]
    DuplicatePlaceholder { index: usize },
}

/// Reason why translation fell back to the original input text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallbackReason {
    Adapter(String),
    Validation(RestoreError),
}

/// Result of a fail-open translation pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafeTranslateOutcome {
    pub text: String,
    pub detected_source_language: Option<String>,
    pub fallback: Option<FallbackReason>,
}

impl ProtectedText {
    pub fn masked(&self) -> &str {
        &self.masked
    }

    pub fn literals(&self) -> &[String] {
        &self.literals
    }

    /// Returns `true` if `masked` still contains alphabetic or non-ASCII prose outside placeholders.
    pub fn has_translatable_text(&self) -> bool {
        let bytes = self.masked.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if let Some((_, next)) = match_placeholder(&self.masked, i) {
                i = next;
                continue;
            }
            let ch = self.masked[i..].chars().next().unwrap();
            if ch.is_alphabetic() {
                return true;
            }
            i += ch.len_utf8();
        }
        false
    }

    /// Restores all masked literals and validates that every placeholder survived once.
    pub fn restore(&self, translated: &str) -> Result<String, RestoreError> {
        if self.literals.is_empty() {
            return Ok(translated.to_string());
        }

        let mut counts = vec![0usize; self.literals.len()];
        let mut out = String::with_capacity(translated.len() + 32);
        let bytes = translated.as_bytes();
        let mut i = 0;

        while i < bytes.len() {
            if let Some((index, next)) = match_placeholder(translated, i)
                && index < self.literals.len()
            {
                counts[index] += 1;
                if counts[index] > 1 {
                    return Err(RestoreError::DuplicatePlaceholder { index });
                }
                out.push_str(&self.literals[index]);
                i = next;
                continue;
            }

            let ch = translated[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }

        if let Some(index) = counts.iter().position(|&c| c == 0) {
            return Err(RestoreError::MissingPlaceholder { index });
        }

        Ok(out)
    }
}

/// Returns `true` if `text` contains any Thai script character (`U+0E00..=U+0E7F`).
pub fn contains_thai(text: &str) -> bool {
    text.chars().any(is_thai_char)
}

fn is_thai_char(ch: char) -> bool {
    ('\u{0E00}'..='\u{0E7F}').contains(&ch)
}

/// Translates `req` while protecting literals, falling back to `req.text` on any error.
pub async fn translate_preserving_literals(
    translator: &dyn Translator,
    req: &TranslateRequest,
) -> SafeTranslateOutcome {
    let protected = protect(&req.text);

    let skip_no_prose = !protected.has_translatable_text();
    let skip_no_thai = req
        .source
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("th"))
        && req.target.eq_ignore_ascii_case("en")
        && !contains_thai(protected.masked());

    if skip_no_prose || skip_no_thai {
        return SafeTranslateOutcome {
            text: req.text.clone(),
            detected_source_language: req.source.clone(),
            fallback: None,
        };
    }

    let masked_req = TranslateRequest::new(protected.masked(), req.source.clone(), &req.target);
    let response = match translator.translate(&masked_req).await {
        Ok(res) => res,
        Err(err) => {
            return SafeTranslateOutcome {
                text: req.text.clone(),
                detected_source_language: None,
                fallback: Some(FallbackReason::Adapter(err.to_string())),
            };
        }
    };

    match protected.restore(&response.translated_text) {
        Ok(restored) => SafeTranslateOutcome {
            text: restored,
            detected_source_language: response.detected_source_language,
            fallback: None,
        },
        Err(err) => SafeTranslateOutcome {
            text: req.text.clone(),
            detected_source_language: response.detected_source_language,
            fallback: Some(FallbackReason::Validation(err)),
        },
    }
}

/// Masks code blocks, inline code, quotes, URLs, commands, paths, numbers, and identifiers.
pub fn protect(input: &str) -> ProtectedText {
    let mut masked = String::with_capacity(input.len());
    let mut literals = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if let Some(end) = try_literal_span(input, i) {
            // ponytail: fixed ASCII token ZXQ<n>QXZ avoids NMT transliteration and punctuation splitting.
            let idx = literals.len();
            literals.push(input[i..end].to_string());
            masked.push_str(PLACEHOLDER_PREFIX);
            masked.push_str(&idx.to_string());
            masked.push_str(PLACEHOLDER_SUFFIX);
            i = end;
            continue;
        }

        let ch = input[i..].chars().next().unwrap();
        masked.push(ch);
        i += ch.len_utf8();
    }

    ProtectedText { masked, literals }
}

fn match_placeholder(text: &str, start: usize) -> Option<(usize, usize)> {
    let rest = &text.as_bytes()[start..];
    let p_len = PLACEHOLDER_PREFIX.len();
    let s_len = PLACEHOLDER_SUFFIX.len();

    if rest.len() < p_len + 1 + s_len {
        return None;
    }
    if !rest[..p_len].eq_ignore_ascii_case(PLACEHOLDER_PREFIX.as_bytes()) {
        return None;
    }

    let mut d_end = p_len;
    while d_end < rest.len() && rest[d_end].is_ascii_digit() {
        d_end += 1;
    }
    if d_end == p_len || rest.len() < d_end + s_len {
        return None;
    }
    if !rest[d_end..d_end + s_len].eq_ignore_ascii_case(PLACEHOLDER_SUFFIX.as_bytes()) {
        return None;
    }

    let digits = std::str::from_utf8(&rest[p_len..d_end]).ok()?;
    let index = digits.parse::<usize>().ok()?;
    Some((index, start + d_end + s_len))
}

fn try_literal_span(input: &str, i: usize) -> Option<usize> {
    try_fenced_code(input, i)
        .or_else(|| try_inline_code(input, i))
        .or_else(|| try_quoted(input, i))
        .or_else(|| try_url(input, i))
        .or_else(|| try_operator(input, i))
        .or_else(|| try_command(input, i))
        .or_else(|| try_token_literal(input, i))
}

fn prev_char(input: &str, i: usize) -> Option<char> {
    if i == 0 {
        None
    } else {
        input[..i].chars().next_back()
    }
}

fn is_ascii_word_boundary_before(input: &str, i: usize) -> bool {
    !prev_char(input, i).is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn count_byte_run(bytes: &[u8], start: usize, target: u8) -> usize {
    let mut n = 0;
    while start + n < bytes.len() && bytes[start + n] == target {
        n += 1;
    }
    n
}

fn try_fenced_code(input: &str, i: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let fence = bytes[i];
    if fence != b'`' && fence != b'~' {
        return None;
    }
    if fence == b'~' && i > 0 && bytes[i - 1] != b'\n' {
        return None;
    }

    let run = count_byte_run(bytes, i, fence);
    if run < 3 {
        return None;
    }

    let mut j = i + run;
    while j < bytes.len() {
        if bytes[j] == fence {
            let close = count_byte_run(bytes, j, fence);
            if close >= run {
                return Some(j + close);
            }
            j += close;
        } else {
            j += 1;
        }
    }
    Some(bytes.len())
}

fn try_inline_code(input: &str, i: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    if bytes[i] != b'`' {
        return None;
    }
    let run = count_byte_run(bytes, i, b'`');
    if run == 0 || run >= 3 {
        return None;
    }

    let mut j = i + run;
    while j < bytes.len() {
        if bytes[j] == b'\n' && j + 1 < bytes.len() && bytes[j + 1] == b'\n' {
            return None;
        }
        if bytes[j] == b'`' {
            let close = count_byte_run(bytes, j, b'`');
            if close == run {
                return Some(j + close);
            }
            j += close;
        } else {
            j += 1;
        }
    }
    None
}

fn try_quoted(input: &str, i: usize) -> Option<usize> {
    let rest = &input[i..];
    if rest.starts_with('\u{201C}') {
        let open_len = '\u{201C}'.len_utf8();
        for (offset, ch) in rest[open_len..].char_indices() {
            if ch == '\n' {
                return None;
            }
            if ch == '\u{201D}' {
                return Some(i + open_len + offset + ch.len_utf8());
            }
        }
        return None;
    }

    let bytes = input.as_bytes();
    let quote = bytes[i];
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    if quote == b'\'' && !is_ascii_word_boundary_before(input, i) {
        return None;
    }

    let mut j = i + 1;
    while j < bytes.len() {
        let b = bytes[j];
        if b == b'\n' {
            return None;
        }
        if b == b'\\' {
            j += 2;
            continue;
        }
        if b == quote {
            // A closing single quote is never preceded by whitespace or followed by a word char
            // (prevents `'static ใน 'บันทึก'` from pairing across two opening quotes).
            if quote == b'\'' {
                let preceded_by_ws = bytes[j - 1].is_ascii_whitespace();
                let followed_by_word = input[j + 1..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_');
                if preceded_by_ws || followed_by_word || j == i + 1 {
                    return None;
                }
            }
            return Some(j + 1);
        }
        j += 1;
    }
    None
}

fn try_url(input: &str, i: usize) -> Option<usize> {
    if !is_ascii_word_boundary_before(input, i) {
        return None;
    }
    let rest = &input[i..];
    let schemes = [
        "https://", "http://", "file://", "ssh://", "git://", "ws://", "wss://",
    ];
    let scheme = schemes.iter().find(|s| rest.starts_with(*s))?;

    let mut end = i + scheme.len();
    let mut open_parens = 0usize;
    while end < input.len() {
        let ch = input[end..].chars().next().unwrap();
        if ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\'' | '`') || is_thai_char(ch) {
            break;
        }
        if ch == '(' {
            open_parens += 1;
        } else if ch == ')' {
            if open_parens == 0 {
                break;
            }
            open_parens -= 1;
        }
        end += ch.len_utf8();
    }

    while end > i + scheme.len() {
        let last = input[..end].chars().next_back().unwrap();
        if matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | ']') {
            end -= last.len_utf8();
        } else {
            break;
        }
    }

    (end > i + scheme.len()).then_some(end)
}

fn try_operator(input: &str, i: usize) -> Option<usize> {
    let rest = &input.as_bytes()[i..];
    for op in [b"&&".as_slice(), b"||", b"->", b"=>"] {
        if rest.starts_with(op) {
            return Some(i + op.len());
        }
    }
    if rest[0] == b'&' {
        // Protect `&str` / `&mut` together, or bare `&` so MT does not rewrite it to "and".
        let mut end = i + 1;
        while end < input.len()
            && (input.as_bytes()[end].is_ascii_alphanumeric() || input.as_bytes()[end] == b'_')
        {
            end += 1;
        }
        return Some(end);
    }
    None
}

fn try_command(input: &str, i: usize) -> Option<usize> {
    if !is_ascii_word_boundary_before(input, i) {
        return None;
    }
    if prev_char(input, i).is_some_and(|c| matches!(c, '/' | '.' | '-')) {
        return None;
    }

    let (head, mut cursor) = read_ascii_word(input, i)?;
    let is_unambiguous = UNAMBIGUOUS_CLIS.contains(&head);
    let is_ambiguous = AMBIGUOUS_CLIS.contains(&head);
    if !is_unambiguous && !is_ambiguous {
        return None;
    }

    let mut matched_args = 0usize;
    let mut prev_was_flag = false;
    let bytes = input.as_bytes();

    loop {
        let ws_start = cursor;
        while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
            cursor += 1;
        }
        if cursor == ws_start || cursor >= bytes.len() || bytes[cursor] == b'\n' {
            break;
        }

        if let Some(q_end) = try_quoted(input, cursor) {
            if is_ambiguous && matched_args == 0 {
                return None;
            }
            matched_args += 1;
            prev_was_flag = false;
            cursor = q_end;
            continue;
        }

        let arg_start = cursor;
        while cursor < bytes.len() {
            let ch = input[cursor..].chars().next().unwrap();
            if ch.is_whitespace() || is_thai_char(ch) || matches!(ch, '"' | '\'' | '`' | ')' | ']')
            {
                break;
            }
            cursor += ch.len_utf8();
        }
        if cursor == arg_start {
            cursor = ws_start;
            break;
        }

        let raw_arg = &input[arg_start..cursor];
        let arg = if raw_arg == "--" {
            raw_arg
        } else {
            trim_trailing_punct(raw_arg)
        };
        if arg.is_empty() {
            cursor = ws_start;
            break;
        }

        let is_flag = arg.starts_with('-');
        if is_ambiguous && matched_args == 0 && !is_flag {
            return None;
        }
        let allow_bare_word = (matched_args == 0 && is_unambiguous) || prev_was_flag;
        if !looks_like_cli_arg(arg, allow_bare_word) {
            cursor = ws_start;
            break;
        }

        cursor = arg_start + arg.len();
        matched_args += 1;
        prev_was_flag = is_flag && arg != "--" && !arg.contains('=');
    }

    (matched_args > 0).then_some(cursor)
}

fn looks_like_cli_arg(arg: &str, allow_subcommand: bool) -> bool {
    if arg.starts_with('-')
        || arg.contains('/')
        || arg.contains('=')
        || arg.contains('_')
        || arg.contains(':')
        || arg.bytes().any(|b| b.is_ascii_digit())
        || has_known_extension(arg)
    {
        return true;
    }
    allow_subcommand && arg.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
}

fn read_ascii_word(input: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = input.as_bytes();
    if start >= bytes.len() || !bytes[start].is_ascii_alphabetic() {
        return None;
    }
    let mut end = start + 1;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'-') {
        end += 1;
    }
    Some((&input[start..end], end))
}

fn try_token_literal(input: &str, i: usize) -> Option<usize> {
    let bytes = input.as_bytes();

    // Environment variables: `$VAR` or `${VAR}`
    if bytes[i] == b'$' && is_ascii_word_boundary_before(input, i) {
        if i + 2 < bytes.len() && bytes[i + 1] == b'{' {
            let mut j = i + 2;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j > i + 2 && j < bytes.len() && bytes[j] == b'}' {
                return Some(j + 1);
            }
        } else if i + 1 < bytes.len()
            && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_')
        {
            let mut j = i + 2;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            return Some(j);
        }
    }

    // Rust lifetime like `'static` or `'a` (unclosed single quote)
    if bytes[i] == b'\''
        && is_ascii_word_boundary_before(input, i)
        && i + 1 < bytes.len()
        && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_')
    {
        let mut j = i + 2;
        while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
            j += 1;
        }
        if j >= bytes.len() || bytes[j] != b'\'' {
            return Some(j);
        }
    }

    // Issue / PR numbers like `#123`
    if bytes[i] == b'#'
        && is_ascii_word_boundary_before(input, i)
        && i + 1 < bytes.len()
        && bytes[i + 1].is_ascii_digit()
    {
        let mut j = i + 2;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        return Some(j);
    }

    // Root/home/relative path starters: `/foo`, `~/foo`, `./foo`, `../foo`
    if is_path_prefix_at(input, i) {
        let end = scan_path_chars(input, i);
        let trimmed = trim_trailing_punct(&input[i..end]);
        if trimmed.len() > 1 {
            return Some(i + trimmed.len());
        }
    }

    // CLI flags: `--source`, `--adapter=google`, `-D`
    if bytes[i] == b'-'
        && prev_char(input, i).is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '['))
    {
        if i + 2 < bytes.len() && bytes[i + 1] == b'-' && bytes[i + 2].is_ascii_alphanumeric() {
            let mut j = i + 3;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric()
                    || matches!(bytes[j], b'-' | b'_' | b'=' | b'.' | b'/' | b':'))
            {
                j += 1;
            }
            let trimmed = trim_trailing_punct(&input[i..j]);
            return Some(i + trimmed.len());
        }
        if i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphanumeric() {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j >= bytes.len()
                || input[j..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_whitespace() || matches!(c, ',' | ')' | ']'))
            {
                return Some(j);
            }
        }
    }

    if !is_ascii_word_boundary_before(input, i) {
        return None;
    }

    // Dotfiles: `.env`, `.env.example`, `.gitignore`
    if bytes[i] == b'.'
        && prev_char(input, i).is_none_or(|c| {
            c.is_whitespace() || matches!(c, '(' | '[' | ':' | '=' | ',') || is_thai_char(c)
        })
        && i + 1 < bytes.len()
        && bytes[i + 1].is_ascii_alphabetic()
    {
        let end = scan_path_chars(input, i);
        let trimmed = trim_trailing_punct(&input[i..end]);
        if trimmed.len() > 1 {
            return Some(i + trimmed.len());
        }
    }

    // Numbers, versions, percentages, multipliers (`42`, `0.1.0`, `2.7×`, `100%`)
    if bytes[i].is_ascii_digit() {
        let mut j = i + 1;
        while j < bytes.len()
            && (bytes[j].is_ascii_alphanumeric()
                || matches!(bytes[j], b'.' | b'_' | b':' | b'%' | b'/' | b'-'))
        {
            j += 1;
        }
        if input[j..].starts_with('\u{00D7}') {
            j += '\u{00D7}'.len_utf8();
        }
        let trimmed = trim_trailing_number_punct(&input[i..j]);
        if !trimmed.is_empty() {
            return Some(i + trimmed.len());
        }
    }

    // General ASCII token: paths (`src/main.rs`), filenames (`Cargo.toml`), macros (`println!`),
    // calls (`foo()`), snake_case, camelCase/PascalCase, UPPER_CASE acronyms, tokens with digits.
    if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
        let mut j = i + 1;
        while j < bytes.len()
            && (bytes[j].is_ascii_alphanumeric()
                || matches!(
                    bytes[j],
                    b'_' | b'/' | b'.' | b':' | b'#' | b'-' | b'+' | b'@'
                ))
        {
            j += 1;
        }

        // Rust macro suffix `println!`
        if j < bytes.len()
            && bytes[j] == b'!'
            && input[i..j]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':'))
        {
            let macro_end = j + 1;
            if let Some(call_end) = try_balanced_parens(input, macro_end) {
                return Some(call_end);
            }
            return Some(macro_end);
        }

        let trimmed = trim_trailing_punct(&input[i..j]);
        let token_end = i + trimmed.len();
        if trimmed.is_empty() {
            return None;
        }

        // Function / method call `foo(...)` (skip English plural `file(s)` / `box(es)`)
        if token_end == j
            && let Some(call_end) = try_balanced_parens(input, token_end)
        {
            let parens = &input[token_end..call_end];
            if !parens.eq_ignore_ascii_case("(s)") && !parens.eq_ignore_ascii_case("(es)") {
                return Some(call_end);
            }
        }

        if is_code_like_token(trimmed) {
            return Some(token_end);
        }
    }

    None
}

fn is_path_prefix_at(input: &str, i: usize) -> bool {
    let prev_ok = prev_char(input, i).is_none_or(|c| {
        c.is_whitespace() || matches!(c, '(' | '[' | ':' | '=' | ',') || is_thai_char(c)
    });
    if !prev_ok {
        return false;
    }
    let rest = &input.as_bytes()[i..];
    if rest.starts_with(b"~/") || rest.starts_with(b"./") || rest.starts_with(b"../") {
        return true;
    }
    rest.len() >= 2
        && rest[0] == b'/'
        && (rest[1].is_ascii_alphanumeric() || matches!(rest[1], b'_' | b'.' | b'-'))
}

fn scan_path_chars(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
    let mut j = start;
    while j < bytes.len()
        && (bytes[j].is_ascii_alphanumeric()
            || matches!(
                bytes[j],
                b'_' | b'/' | b'.' | b':' | b'#' | b'-' | b'+' | b'~' | b'@'
            ))
    {
        j += 1;
    }
    j
}

fn try_balanced_parens(input: &str, open_idx: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    if open_idx >= bytes.len() || bytes[open_idx] != b'(' {
        return None;
    }
    let mut depth = 0usize;
    let mut j = open_idx;
    while j < bytes.len() {
        let b = bytes[j];
        if b == b'\n' {
            return None;
        }
        if b == b'\\' {
            j += 2;
            continue;
        }
        if b == b'(' {
            depth += 1;
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                return Some(j + 1);
            }
        }
        j += 1;
    }
    None
}

fn trim_trailing_punct(s: &str) -> &str {
    let mut end = s.len();
    while end > 0 {
        let b = s.as_bytes()[end - 1];
        if b == b':' && end >= 2 && s.as_bytes()[end - 2] == b':' {
            break;
        }
        if matches!(b, b'.' | b',' | b';' | b':' | b'-' | b'+') {
            end -= 1;
        } else {
            break;
        }
    }
    &s[..end]
}

fn trim_trailing_number_punct(s: &str) -> &str {
    let mut end = s.len();
    while end > 0 {
        let b = s.as_bytes()[end - 1];
        if matches!(b, b'.' | b',' | b':' | b'/' | b'-') {
            end -= 1;
        } else {
            break;
        }
    }
    &s[..end]
}

fn has_known_extension(token: &str) -> bool {
    let base = token
        .split(['#', ':'])
        .next()
        .unwrap_or(token)
        .rsplit('/')
        .next()
        .unwrap_or(token);
    let Some((stem, ext)) = base.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() || ext.is_empty() {
        return false;
    }
    let lower = ext.to_ascii_lowercase();
    KNOWN_EXTENSIONS.contains(&lower.as_str())
}

fn is_code_like_token(token: &str) -> bool {
    if token.contains('/')
        || token.contains("::")
        || token.contains('_')
        || token.contains('#')
        || token.bytes().any(|b| b.is_ascii_digit())
        || has_known_extension(token)
    {
        return true;
    }

    // UPPER_CASE acronym (`LLM`, `API`, `MCP`, `JSON`), excluding 1-letter English `"I"` / `"A"`.
    if token.len() >= 2
        && token.bytes().any(|b| b.is_ascii_uppercase())
        && token.bytes().all(|b| b.is_ascii_uppercase() || b == b'-')
    {
        return true;
    }

    // camelCase or PascalCase: any uppercase letter after index 0 alongside a lowercase letter.
    let has_lower = token.bytes().any(|b| b.is_ascii_lowercase());
    let has_inner_upper = token.bytes().skip(1).any(|b| b.is_ascii_uppercase());
    has_lower && has_inner_upper
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{AdapterError, TranslateResponse};
    use async_trait::async_trait;

    struct StubTranslator<F>(F);

    #[async_trait]
    impl<F> Translator for StubTranslator<F>
    where
        F: Fn(&TranslateRequest) -> Result<TranslateResponse, AdapterError> + Send + Sync,
    {
        fn name(&self) -> &'static str {
            "stub"
        }

        async fn translate(
            &self,
            req: &TranslateRequest,
        ) -> Result<TranslateResponse, AdapterError> {
            (self.0)(req)
        }
    }

    #[test]
    fn protects_all_planned_literal_categories() {
        let input = "ช่วยแก้ `AdapterError::Api` ใน src/main.rs:60 & .env.example รัน cargo clippy --all-targets -- -D warnings เช็ก \"บันทึก\" 2.7× ที่ https://example.com/a?b=1&c=2\n```rust\nfn main() {}\n```";
        let p = protect(input);

        assert!(p.literals().contains(&"`AdapterError::Api`".to_string()));
        assert!(p.literals().contains(&"src/main.rs:60".to_string()));
        assert!(p.literals().contains(&"&".to_string()));
        assert!(p.literals().contains(&".env.example".to_string()));
        assert!(
            p.literals()
                .contains(&"cargo clippy --all-targets -- -D warnings".to_string())
        );
        assert!(p.literals().contains(&"\"บันทึก\"".to_string()));
        assert!(p.literals().contains(&"2.7×".to_string()));
        assert!(
            p.literals()
                .contains(&"https://example.com/a?b=1&c=2".to_string())
        );
        assert!(
            p.literals()
                .contains(&"```rust\nfn main() {}\n```".to_string())
        );

        assert_eq!(p.restore(p.masked()).unwrap(), input);
    }

    #[test]
    fn does_not_overmask_english_prose_for_en_to_th() {
        let input = "Fix the trailing newline bug in src/main.rs when I don't pass file(s) to TranslateRequest.";
        let p = protect(input);

        assert_eq!(
            p.literals(),
            &["src/main.rs".to_string(), "TranslateRequest".to_string()]
        );
    }

    #[test]
    fn handles_rust_lifetimes_without_swallowing_thai_between_them() {
        let input = "แก้ lifetime 'a กับ 'b และ 'static ใน 'บันทึก'";
        let p = protect(input);

        assert_eq!(
            p.literals(),
            &[
                "'a".to_string(),
                "'b".to_string(),
                "'static".to_string(),
                "'บันทึก'".to_string()
            ]
        );
        assert!(p.masked().contains("กับ"));
    }

    #[test]
    fn restores_case_folded_placeholders_and_rejects_missing_or_duplicate() {
        let p = protect("แก้ src/main.rs และ Cargo.toml");

        let restored = p.restore("Fix zxq0qxz and ZXQ1QXZ").unwrap();
        assert_eq!(restored, "Fix src/main.rs and Cargo.toml");

        let missing = p.restore("Fix ZXQ0QXZ only").unwrap_err();
        assert_eq!(missing, RestoreError::MissingPlaceholder { index: 1 });

        let dup = p
            .restore("Fix ZXQ0QXZ and ZXQ0QXZ and ZXQ1QXZ")
            .unwrap_err();
        assert_eq!(dup, RestoreError::DuplicatePlaceholder { index: 0 });
    }

    #[tokio::test]
    async fn short_circuits_without_calling_adapter_when_no_thai_in_th_to_en() {
        let translator = StubTranslator(|_: &TranslateRequest| panic!("should not invoke adapter"));
        let req = TranslateRequest::new("cargo test && git status", Some("th".into()), "en");

        let out = translate_preserving_literals(&translator, &req).await;
        assert_eq!(out.text, "cargo test && git status");
        assert!(out.fallback.is_none());
    }

    #[tokio::test]
    async fn fails_open_on_adapter_error_or_missing_placeholder() {
        let failing = StubTranslator(|_: &TranslateRequest| {
            Err(AdapterError::Api {
                status: 503,
                message: "unavailable".into(),
            })
        });
        let req = TranslateRequest::new("ช่วยแก้ src/main.rs", Some("th".into()), "en");
        let out = translate_preserving_literals(&failing, &req).await;
        assert_eq!(out.text, "ช่วยแก้ src/main.rs");
        assert!(matches!(out.fallback, Some(FallbackReason::Adapter(_))));

        let dropping = StubTranslator(|_: &TranslateRequest| {
            Ok(TranslateResponse {
                translated_text: "Please fix the file".into(),
                detected_source_language: Some("th".into()),
            })
        });
        let out2 = translate_preserving_literals(&dropping, &req).await;
        assert_eq!(out2.text, "ช่วยแก้ src/main.rs");
        assert_eq!(
            out2.fallback,
            Some(FallbackReason::Validation(
                RestoreError::MissingPlaceholder { index: 0 }
            ))
        );
    }
}
