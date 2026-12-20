//! Minimal, self-contained JSONC support.
//!
//! The canonical registry is JSONC: JSON with `//` line comments, `/* */` block
//! comments and trailing commas (spec §9.3). Parsing must therefore tolerate all
//! of these; we do that with a small, string-literal-aware stripper before
//! handing the result to `serde_json`.
//!
//! Saving preserves comments by extracting them into a [`JsoncComments`] map
//! keyed by JSON path, then re-inserting them while serialising the value with
//! [`stringify_jsonc_with_comments`]. Comments whose anchors no longer exist are
//! dropped cleanly; all remaining comments and the original trailing-comma style
//! survive a save round-trip.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

/// Remove `//` line comments, `/* */` block comments and trailing commas from a
/// JSONC document, returning equivalent (parseable) JSON text.
///
/// String literals are respected: a `//` or `"}` inside a string is not treated
/// as a comment or terminator, so registry values such as URLs are safe.
pub fn strip_jsonc(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(n);
    let mut in_string = false;
    let mut i = 0;
    while i < n {
        let c = chars[i];
        if in_string {
            out.push(c);
            if c == '\\' {
                // Copy the escaped character verbatim.
                if i + 1 < n {
                    out.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
            } else if c == '"' {
                in_string = false;
            }
            i += 1;
        } else if c == '"' {
            in_string = true;
            out.push(c);
            i += 1;
        } else if c == '/' && i + 1 < n && chars[i + 1] == '/' {
            // Line comment: skip to end of line.
            i += 2;
            while i < n && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && i + 1 < n && chars[i + 1] == '*' {
            // Block comment: skip to the closing `*/`, keep a separator space.
            i += 2;
            while i + 1 < n && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
            out.push(' ');
        } else {
            out.push(c);
            i += 1;
        }
    }
    strip_trailing_commas(&out)
}

/// Remove commas that are immediately followed (ignoring whitespace) by `]` or
/// `}`, which plain JSON does not allow.
fn strip_trailing_commas(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(n);
    let mut i = 0;
    while i < n {
        if chars[i] == ',' {
            let mut j = i + 1;
            while j < n && chars[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < n && (chars[j] == ']' || chars[j] == '}') {
                i += 1; // drop the comma
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Parse JSONC text into a [`serde_json::Value`].
pub fn parse_jsonc(text: &str) -> Result<Value, String> {
    let cleaned = strip_jsonc(text);
    serde_json::from_str(&cleaned).map_err(|e| format!("invalid JSONC: {e}"))
}

/// Serialize a [`serde_json::Value`] to JSON text using the given indent.
pub fn stringify_jsonc(value: &Value, indent: &str) -> Result<String, String> {
    use serde::Serialize;
    let mut buf: Vec<u8> = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(indent.as_bytes());
    {
        let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
        value
            .serialize(&mut ser)
            .map_err(|e| format!("failed to serialize: {e}"))?;
    }
    String::from_utf8(buf).map_err(|e| format!("failed to serialize: {e}"))
}

/// A single step in a JSON path used to anchor comments.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PathSegment {
    /// An object member key.
    Key(String),
    /// An array element index.
    Index(usize),
}

/// Comments and trailing-comma style extracted from a JSONC document.
///
/// Comments are anchored to the JSON path of the value they describe:
/// - **leading** comments appear on lines before a key/element and are emitted
///   before that member on save;
/// - **trailing** comments appear on the same line after a value/comma/opening
///   brace and are emitted after that value on save;
/// - **header** comments are file-level comments before the root value (or
///   comments that could not be associated with a path) and are emitted at the
///   top of the document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JsoncComments {
    header: Vec<String>,
    leading: HashMap<Vec<PathSegment>, Vec<String>>,
    trailing: HashMap<Vec<PathSegment>, Vec<String>>,
    trailing_commas: HashSet<Vec<PathSegment>>,
}

impl JsoncComments {
    /// Create an empty comment set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether no comments and no trailing-comma markers were extracted.
    pub fn is_empty(&self) -> bool {
        self.header.is_empty()
            && self.leading.is_empty()
            && self.trailing.is_empty()
            && self.trailing_commas.is_empty()
    }

    /// File-level header comments, in document order.
    pub fn header_comments(&self) -> &[String] {
        &self.header
    }

    /// Leading comments anchored at `path`, in document order.
    pub fn leading_comments(&self, path: &[PathSegment]) -> &[String] {
        self.leading.get(path).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Trailing comments anchored at `path`, in document order.
    pub fn trailing_comments(&self, path: &[PathSegment]) -> &[String] {
        self.trailing.get(path).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Whether the container at `path` originally had a trailing comma.
    pub fn has_trailing_comma(&self, path: &[PathSegment]) -> bool {
        self.trailing_commas.contains(path)
    }

    fn add_leading(&mut self, path: Vec<PathSegment>, comment: String) {
        self.leading.entry(path).or_default().push(comment);
    }

    fn add_trailing(&mut self, path: Vec<PathSegment>, comment: String) {
        self.trailing.entry(path).or_default().push(comment);
    }

    fn mark_trailing_comma(&mut self, path: &[PathSegment]) {
        self.trailing_commas.insert(path.to_vec());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokKind {
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Colon,
    Comma,
    StringLit,
    Literal,
    LineComment,
    BlockComment,
}

impl TokKind {
    fn is_comment(self) -> bool {
        matches!(self, TokKind::LineComment | TokKind::BlockComment)
    }
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokKind,
    text: String,
    line: usize,
}

fn tokenize(text: &str) -> Vec<Token> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut line = 1usize;
    while i < n {
        let c = chars[i];
        if c == '\n' {
            line += 1;
            i += 1;
            continue;
        }
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < n && chars[i + 1] == '/' {
            let start = i;
            i += 2;
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            let raw: String = chars[start..i].iter().collect();
            tokens.push(Token {
                kind: TokKind::LineComment,
                text: raw.trim_end().to_string(),
                line,
            });
            continue;
        }
        if c == '/' && i + 1 < n && chars[i + 1] == '*' {
            let start = i;
            let start_line = line;
            i += 2;
            while i < n {
                if chars[i] == '\n' {
                    line += 1;
                }
                if chars[i] == '*' && i + 1 < n && chars[i + 1] == '/' {
                    i += 2;
                    break;
                }
                i += 1;
            }
            let raw: String = chars[start..i].iter().collect();
            tokens.push(Token {
                kind: TokKind::BlockComment,
                text: raw,
                line: start_line,
            });
            continue;
        }
        if c == '"' {
            let start = i;
            let start_line = line;
            i += 1;
            while i < n {
                let ch = chars[i];
                if ch == '\\' {
                    if i + 1 < n {
                        if chars[i + 1] == '\n' {
                            line += 1;
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                } else if ch == '"' {
                    i += 1;
                    break;
                } else {
                    if ch == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
            let raw: String = chars[start..i].iter().collect();
            tokens.push(Token {
                kind: TokKind::StringLit,
                text: raw,
                line: start_line,
            });
            continue;
        }
        let punct = match c {
            '{' => Some(TokKind::LBrace),
            '}' => Some(TokKind::RBrace),
            '[' => Some(TokKind::LBracket),
            ']' => Some(TokKind::RBracket),
            ':' => Some(TokKind::Colon),
            ',' => Some(TokKind::Comma),
            _ => None,
        };
        if let Some(kind) = punct {
            tokens.push(Token {
                kind,
                text: c.to_string(),
                line,
            });
            i += 1;
            continue;
        }
        // Primitive literal (number/true/false/null). Consume until a
        // structural delimiter, quote, whitespace or comment start.
        let start = i;
        let start_line = line;
        while i < n {
            let ch = chars[i];
            if ch.is_whitespace() || matches!(ch, '{' | '}' | '[' | ']' | ',' | ':' | '"') {
                break;
            }
            if ch == '/' && i + 1 < n && (chars[i + 1] == '/' || chars[i + 1] == '*') {
                break;
            }
            i += 1;
        }
        if i == start {
            // Unknown stray character: consume it so we always make progress.
            i += 1;
            continue;
        }
        let raw: String = chars[start..i].iter().collect();
        tokens.push(Token {
            kind: TokKind::Literal,
            text: raw,
            line: start_line,
        });
    }
    tokens
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SigKind {
    None,
    Open,
    Comma,
    Colon,
    Key,
    ValueEnd,
    Other,
}

struct Extractor {
    tokens: Vec<Token>,
    pos: usize,
    comments: JsoncComments,
    last_sig_line: usize,
    last_sig_kind: SigKind,
    last_value_path: Option<Vec<PathSegment>>,
}

impl Extractor {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next_sig_kind_after(&self, mut idx: usize) -> Option<TokKind> {
        while idx < self.tokens.len() {
            let kind = self.tokens[idx].kind;
            if !kind.is_comment() {
                return Some(kind);
            }
            idx += 1;
        }
        None
    }

    fn classify_comment(
        &mut self,
        tok: &Token,
        context_path: &[PathSegment],
        leading: &mut Vec<String>,
    ) {
        if tok.line == self.last_sig_line {
            let anchor = match self.last_sig_kind {
                SigKind::ValueEnd | SigKind::Comma => self
                    .last_value_path
                    .clone()
                    .unwrap_or_else(|| context_path.to_vec()),
                _ => context_path.to_vec(),
            };
            self.comments.add_trailing(anchor, tok.text.clone());
        } else {
            leading.push(tok.text.clone());
        }
    }

    fn parse_value(&mut self, path: &[PathSegment]) -> Option<usize> {
        // Comments between a key/colon (or array start) and its value.
        while let Some(tok) = self.peek() {
            if tok.kind.is_comment() {
                let text = tok.text.clone();
                self.pos += 1;
                self.comments.add_leading(path.to_vec(), text);
            } else {
                break;
            }
        }
        let tok = self.peek()?.clone();
        match tok.kind {
            TokKind::LBrace => {
                self.pos += 1;
                self.last_sig_line = tok.line;
                self.last_sig_kind = SigKind::Open;
                self.parse_object(path)
            }
            TokKind::LBracket => {
                self.pos += 1;
                self.last_sig_line = tok.line;
                self.last_sig_kind = SigKind::Open;
                self.parse_array(path)
            }
            TokKind::StringLit | TokKind::Literal => {
                self.pos += 1;
                self.last_sig_line = tok.line;
                self.last_sig_kind = SigKind::ValueEnd;
                self.last_value_path = Some(path.to_vec());
                Some(tok.line)
            }
            _ => {
                self.pos += 1;
                self.last_sig_line = tok.line;
                self.last_sig_kind = SigKind::Other;
                Some(tok.line)
            }
        }
    }

    fn consume_until_colon(&mut self, member_path: &[PathSegment]) {
        while let Some(tok) = self.peek() {
            match tok.kind {
                TokKind::LineComment | TokKind::BlockComment => {
                    let text = tok.text.clone();
                    self.pos += 1;
                    self.comments.add_leading(member_path.to_vec(), text);
                }
                TokKind::Colon => {
                    let line = tok.line;
                    self.pos += 1;
                    self.last_sig_line = line;
                    self.last_sig_kind = SigKind::Colon;
                    break;
                }
                _ => break,
            }
        }
    }

    fn parse_object(&mut self, path: &[PathSegment]) -> Option<usize> {
        let mut leading: Vec<String> = Vec::new();
        loop {
            while let Some(tok) = self.peek() {
                if tok.kind.is_comment() {
                    let tok = tok.clone();
                    self.pos += 1;
                    self.classify_comment(&tok, path, &mut leading);
                } else {
                    break;
                }
            }
            let tok = self.peek()?.clone();
            match tok.kind {
                TokKind::RBrace => {
                    for c in leading.drain(..) {
                        self.comments.add_trailing(path.to_vec(), c);
                    }
                    self.pos += 1;
                    self.last_sig_line = tok.line;
                    self.last_sig_kind = SigKind::ValueEnd;
                    self.last_value_path = Some(path.to_vec());
                    return Some(tok.line);
                }
                TokKind::Comma => {
                    if matches!(
                        self.next_sig_kind_after(self.pos + 1),
                        Some(TokKind::RBrace)
                    ) {
                        self.comments.mark_trailing_comma(path);
                    }
                    self.pos += 1;
                    self.last_sig_line = tok.line;
                    self.last_sig_kind = SigKind::Comma;
                }
                TokKind::StringLit => {
                    let key = unquote(&tok.text);
                    let mut member_path = path.to_vec();
                    member_path.push(PathSegment::Key(key));
                    for c in leading.drain(..) {
                        self.comments.add_leading(member_path.clone(), c);
                    }
                    self.pos += 1;
                    self.last_sig_line = tok.line;
                    self.last_sig_kind = SigKind::Key;
                    self.consume_until_colon(&member_path);
                    if let Some(line) = self.parse_value(&member_path) {
                        self.last_sig_line = line;
                        self.last_sig_kind = SigKind::ValueEnd;
                        self.last_value_path = Some(member_path);
                    }
                }
                _ => {
                    self.pos += 1;
                    self.last_sig_line = tok.line;
                }
            }
        }
    }

    fn parse_array(&mut self, path: &[PathSegment]) -> Option<usize> {
        let mut leading: Vec<String> = Vec::new();
        let mut index = 0usize;
        loop {
            while let Some(tok) = self.peek() {
                if tok.kind.is_comment() {
                    let tok = tok.clone();
                    self.pos += 1;
                    self.classify_comment(&tok, path, &mut leading);
                } else {
                    break;
                }
            }
            let tok = self.peek()?.clone();
            match tok.kind {
                TokKind::RBracket => {
                    for c in leading.drain(..) {
                        self.comments.add_trailing(path.to_vec(), c);
                    }
                    self.pos += 1;
                    self.last_sig_line = tok.line;
                    self.last_sig_kind = SigKind::ValueEnd;
                    self.last_value_path = Some(path.to_vec());
                    return Some(tok.line);
                }
                TokKind::Comma => {
                    if matches!(
                        self.next_sig_kind_after(self.pos + 1),
                        Some(TokKind::RBracket)
                    ) {
                        self.comments.mark_trailing_comma(path);
                    }
                    self.pos += 1;
                    self.last_sig_line = tok.line;
                    self.last_sig_kind = SigKind::Comma;
                }
                _ => {
                    let mut elem_path = path.to_vec();
                    elem_path.push(PathSegment::Index(index));
                    index += 1;
                    for c in leading.drain(..) {
                        self.comments.add_leading(elem_path.clone(), c);
                    }
                    if let Some(line) = self.parse_value(&elem_path) {
                        self.last_sig_line = line;
                        self.last_sig_kind = SigKind::ValueEnd;
                        self.last_value_path = Some(elem_path);
                    }
                }
            }
        }
    }
}

fn unquote(token_text: &str) -> String {
    serde_json::from_str::<String>(token_text)
        .unwrap_or_else(|_| token_text.trim_matches('"').to_string())
}

/// Extract comments and trailing-comma style from JSONC text without touching
/// the filesystem.
///
/// The scanner skips string literals (including escaped quotes), so `//` or
/// `/*` inside a URL or string value is never mistaken for a comment. Every
/// comment is anchored to a JSON path; any comment that cannot be associated
/// with a value is kept as a top-level header comment rather than dropped.
pub fn extract_comments(text: &str) -> JsoncComments {
    let tokens = tokenize(text);
    let mut extractor = Extractor {
        tokens,
        pos: 0,
        comments: JsoncComments::new(),
        last_sig_line: 0,
        last_sig_kind: SigKind::None,
        last_value_path: None,
    };

    // File header comments before the root value.
    while let Some(tok) = extractor.peek() {
        if tok.kind.is_comment() {
            let text = tok.text.clone();
            extractor.comments.header.push(text);
            extractor.pos += 1;
        } else {
            break;
        }
    }
    if extractor.peek().is_some() {
        if let Some(line) = extractor.parse_value(&[]) {
            extractor.last_sig_line = line;
            extractor.last_sig_kind = SigKind::ValueEnd;
            extractor.last_value_path = Some(Vec::new());
        }
    }
    // Any comments left after the root value (or malformed remainder) are
    // preserved as trailing root comments rather than lost.
    while let Some(tok) = extractor.peek() {
        if tok.kind.is_comment() {
            let text = tok.text.clone();
            extractor.comments.add_trailing(Vec::new(), text);
        }
        extractor.pos += 1;
    }
    extractor.comments
}

struct CommentWriter<'a> {
    out: String,
    indent: &'a str,
    comments: &'a JsoncComments,
}

impl<'a> CommentWriter<'a> {
    fn push_indent(&mut self, depth: usize) {
        for _ in 0..depth {
            self.out.push_str(self.indent);
        }
    }

    fn write_leading(&mut self, path: &[PathSegment], depth: usize) {
        let list = self.comments.leading_comments(path).to_vec();
        for c in list {
            self.push_indent(depth);
            self.out.push_str(&c);
            self.out.push('\n');
        }
    }

    fn write_trailing(&mut self, list: &[String], depth: usize) {
        for (i, c) in list.iter().enumerate() {
            if c.starts_with("//") {
                self.out.push(' ');
                self.out.push_str(c);
                // A line comment must end its line; push any remaining
                // comments onto following lines so they cannot be swallowed.
                for rest in &list[i + 1..] {
                    self.out.push('\n');
                    self.push_indent(depth);
                    self.out.push_str(rest);
                }
                return;
            }
            self.out.push(' ');
            self.out.push_str(c);
        }
    }

    fn write_value(
        &mut self,
        value: &Value,
        path: &[PathSegment],
        depth: usize,
    ) -> Result<(), String> {
        match value {
            Value::Null => self.out.push_str("null"),
            Value::Bool(b) => self.out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => self.out.push_str(&n.to_string()),
            Value::String(s) => {
                let encoded =
                    serde_json::to_string(s).map_err(|e| format!("failed to serialize: {e}"))?;
                self.out.push_str(&encoded);
            }
            Value::Array(arr) => {
                if arr.is_empty() {
                    self.out.push_str("[]");
                    return Ok(());
                }
                self.out.push_str("[\n");
                let len = arr.len();
                for (i, item) in arr.iter().enumerate() {
                    let mut elem_path = path.to_vec();
                    elem_path.push(PathSegment::Index(i));
                    self.write_leading(&elem_path, depth + 1);
                    self.push_indent(depth + 1);
                    self.write_value(item, &elem_path, depth + 1)?;
                    if i + 1 < len || self.comments.has_trailing_comma(path) {
                        self.out.push(',');
                    }
                    let trailing = self.comments.trailing_comments(&elem_path).to_vec();
                    self.write_trailing(&trailing, depth + 1);
                    self.out.push('\n');
                }
                self.push_indent(depth);
                self.out.push(']');
            }
            Value::Object(map) => {
                if map.is_empty() {
                    self.out.push_str("{}");
                    return Ok(());
                }
                self.out.push_str("{\n");
                let len = map.len();
                for (idx, (k, v)) in map.iter().enumerate() {
                    let mut member_path = path.to_vec();
                    member_path.push(PathSegment::Key(k.clone()));
                    self.write_leading(&member_path, depth + 1);
                    self.push_indent(depth + 1);
                    let encoded_key = serde_json::to_string(k)
                        .map_err(|e| format!("failed to serialize: {e}"))?;
                    self.out.push_str(&encoded_key);
                    self.out.push_str(": ");
                    self.write_value(v, &member_path, depth + 1)?;
                    if idx + 1 < len || self.comments.has_trailing_comma(path) {
                        self.out.push(',');
                    }
                    let trailing = self.comments.trailing_comments(&member_path).to_vec();
                    self.write_trailing(&trailing, depth + 1);
                    self.out.push('\n');
                }
                self.push_indent(depth);
                self.out.push('}');
            }
        }
        Ok(())
    }
}

/// Serialize a [`serde_json::Value`] to JSONC, re-inserting the comments from
/// `comments`.
///
/// The emitted text parses back (via [`parse_jsonc`]) to a value equal to
/// `value`. Comments whose anchor path no longer exists in `value` are dropped
/// cleanly. Trailing commas are emitted only for containers that originally had
/// them in `comments`.
pub fn stringify_jsonc_with_comments(
    value: &Value,
    indent: &str,
    comments: &JsoncComments,
) -> Result<String, String> {
    let mut writer = CommentWriter {
        out: String::new(),
        indent,
        comments,
    };
    for c in comments.header_comments() {
        writer.out.push_str(c);
        writer.out.push('\n');
    }
    writer.write_value(value, &[], 0)?;
    let root_trailing = comments.trailing_comments(&[]);
    if !root_trailing.is_empty() {
        writer.write_trailing(root_trailing, 0);
    }
    Ok(writer.out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const JSONC: &str = r#"
    {
      // A comment before the version key
      "version": 1,   // trailing comment
      "url": "https://example.com/path", // URL must survive
      "settings": {
        "defaultProfile": "coding",
        "autoSync": false,
      },
      "providers": {
        /* block comment */
        "openrouter": { "name": "OpenRouter" }
      },
    }
    "#;

    #[test]
    fn parses_comments_and_trailing_commas() {
        let v = parse_jsonc(JSONC).expect("should parse JSONC");
        assert_eq!(v["version"], 1);
        assert_eq!(v["settings"]["defaultProfile"], "coding");
        assert_eq!(v["settings"]["autoSync"], false);
        assert_eq!(v["providers"]["openrouter"]["name"], "OpenRouter");
        // A "//" inside a string must NOT be treated as a comment.
        assert_eq!(v["url"], "https://example.com/path");
    }

    #[test]
    fn roundtrip_value_is_stable() {
        let v = parse_jsonc(JSONC).unwrap();
        let out = stringify_jsonc(&v, "  ").unwrap();
        let rebuilt = parse_jsonc(&out).unwrap();
        assert_eq!(rebuilt, v);
    }

    #[test]
    fn numbers_survive_roundtrip() {
        let v = parse_jsonc(r#"{"x": 200000, "y": -1.5e3}"#).unwrap();
        let out = stringify_jsonc(&v, "  ").unwrap();
        assert!(out.contains("200000"));
        let back = parse_jsonc(&out).unwrap();
        assert_eq!(back, v);
    }

    #[test]
    fn extract_anchors_comments_by_path() {
        let comments = extract_comments(JSONC);
        assert!(!comments.is_empty());
        let version = vec![PathSegment::Key("version".into())];
        assert_eq!(
            comments.leading_comments(&version),
            ["// A comment before the version key"]
        );
        assert_eq!(
            comments.trailing_comments(&version),
            ["// trailing comment"]
        );
        let url = vec![PathSegment::Key("url".into())];
        assert_eq!(comments.trailing_comments(&url), ["// URL must survive"]);
        let provider = vec![
            PathSegment::Key("providers".into()),
            PathSegment::Key("openrouter".into()),
        ];
        assert_eq!(
            comments.leading_comments(&provider),
            ["/* block comment */"]
        );
        assert!(comments.has_trailing_comma(&[]));
    }

    #[test]
    fn stringify_with_comments_preserves_comments_and_value() {
        let comments = extract_comments(JSONC);
        let value = parse_jsonc(JSONC).unwrap();
        let out = stringify_jsonc_with_comments(&value, "  ", &comments).unwrap();
        assert!(out.contains("// A comment before the version key"));
        assert!(out.contains("// trailing comment"));
        assert!(out.contains("// URL must survive"));
        assert!(out.contains("/* block comment */"));
        assert!(out.contains("https://example.com/path"));
        // Value semantics are identical and the text re-extracts identically for
        // the standard leading/trailing anchors.
        let reparsed = parse_jsonc(&out).unwrap();
        assert_eq!(reparsed, value);
        let comments_after = extract_comments(&out);
        assert_eq!(comments_after, comments);
    }

    #[test]
    fn header_and_removed_key_comments_are_handled() {
        let source = r#"
        // file header comment
        {
          // comment for kept
          "kept": "https://example.com/v1",
          // comment for removed
          "removed": 42, // trailing removed
        }
        "#;
        let comments = extract_comments(source);
        assert_eq!(comments.header_comments(), ["// file header comment"]);
        let mut value = parse_jsonc(source).unwrap();
        value.as_object_mut().unwrap().remove("removed");
        let out = stringify_jsonc_with_comments(&value, "  ", &comments).unwrap();
        assert!(out.starts_with("// file header comment\n"));
        assert!(out.contains("// comment for kept"));
        assert!(!out.contains("// comment for removed"));
        assert!(!out.contains("// trailing removed"));
        assert!(out.contains("https://example.com/v1"));
        assert_eq!(parse_jsonc(&out).unwrap(), value);
    }

    #[test]
    fn urls_and_escaped_quotes_do_not_produce_spurious_comments() {
        let source = r#"{
          // real comment
          "url": "https://example.com/a//b",
          "quote": "he said \"// not a comment\" and /* nope */",
          "blockish": "/* also not a comment */"
        }"#;
        let comments = extract_comments(source);
        let all: Vec<String> = comments
            .header_comments()
            .iter()
            .chain(comments.leading.values().flatten())
            .chain(comments.trailing.values().flatten())
            .cloned()
            .collect();
        assert_eq!(all, ["// real comment"]);
        let value = parse_jsonc(source).unwrap();
        let out = stringify_jsonc_with_comments(&value, "  ", &comments).unwrap();
        assert_eq!(out.matches("// real comment").count(), 1);
        let reparsed = parse_jsonc(&out).unwrap();
        assert_eq!(reparsed["url"], "https://example.com/a//b");
        assert_eq!(
            reparsed["quote"],
            "he said \"// not a comment\" and /* nope */"
        );
        assert_eq!(reparsed["blockish"], "/* also not a comment */");
    }

    #[test]
    fn trailing_comma_style_is_preserved_per_container() {
        let with = r#"{
          "a": [1, 2,],
          "b": { "c": 3 }
        }"#;
        let comments = extract_comments(with);
        let value = parse_jsonc(with).unwrap();
        let out = stringify_jsonc_with_comments(&value, "  ", &comments).unwrap();
        assert!(out.contains("2,"));
        assert!(!out.contains("3,"));
        assert_eq!(parse_jsonc(&out).unwrap(), value);

        let without = r#"{"a": [1, 2], "b": {"c": 3}}"#;
        let comments = extract_comments(without);
        let value = parse_jsonc(without).unwrap();
        let out = stringify_jsonc_with_comments(&value, "  ", &comments).unwrap();
        assert_eq!(parse_jsonc(&out).unwrap(), value);
        assert!(!out.contains("2,"));
        assert!(!out.contains("3,"));
    }
}
