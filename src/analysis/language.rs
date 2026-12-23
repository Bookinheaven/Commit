//! Extension-based language detection operating safely on raw path bytes.

use crate::analysis::model::Language;
use crate::git::RepoPath;

/// Detect a supported Tree-sitter language strictly from known file extensions.
///
/// Never guesses or falls back to a wrong language; unknown extensions return
/// `Language::Unsupported`. Operates on raw bytes so non-UTF-8 paths never panic.
pub fn detect_language(path: &RepoPath) -> Language {
    let bytes = path.as_bytes();
    let filename = bytes
        .rsplit(|&b| b == b'/' || b == b'\\')
        .next()
        .unwrap_or(bytes);

    let Some(dot_pos) = filename.iter().rposition(|&b| b == b'.') else {
        return Language::Unsupported;
    };

    // Ignore dotfiles without an additional extension (e.g., `.gitignore`, `.env`)
    if dot_pos == 0 {
        return Language::Unsupported;
    }

    let ext = &filename[dot_pos + 1..];
    match ext.to_ascii_lowercase().as_slice() {
        b"rs" => Language::Rust,
        b"js" | b"mjs" | b"cjs" | b"jsx" => Language::JavaScript,
        b"ts" | b"mts" | b"cts" => Language::TypeScript,
        b"tsx" => Language::Tsx,
        b"py" | b"pyi" => Language::Python,
        _ => Language::Unsupported,
    }
}
