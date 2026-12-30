//! Byte-safe incremental unified diff parser anchored to `StagedFileManifest`.

use crate::diff::DiffError;
use crate::diff::model::{
    DiffEvidenceKind, DiffHunk, DiffLine, DiffLineKind, DiffProvenance, HunkProvenance, LineRange,
    ParsedFileDiff, ParsedStagedDiff,
};
use crate::git::{FileChange, FileStatus, RepositorySnapshot, StagedObjectType};
use std::io::BufRead;

/// Parse a `RepositorySnapshot`'s staged diff incrementally using its authoritative manifest.
pub fn parse_snapshot_diff(snapshot: &RepositorySnapshot) -> Result<ParsedStagedDiff, DiffError> {
    let reader = snapshot.staged_diff.open_reader()?;
    parse_diff_from_reader(reader, snapshot)
}

/// Incrementally parse unified diff bytes from `reader`, associating sections with `snapshot.manifest`.
pub fn parse_diff_from_reader<R: BufRead>(
    mut reader: R,
    snapshot: &RepositorySnapshot,
) -> Result<ParsedStagedDiff, DiffError> {
    let sections = split_file_sections(&mut reader)?;

    // Track which manifest entries have been matched to a diff section.
    let mut matched: Vec<Option<RawFileSection>> =
        (0..snapshot.manifest.entries.len()).map(|_| None).collect();

    for section in sections {
        let idx = match_section_to_manifest(&section, &snapshot.manifest.entries, &matched)?;
        if let Some(existing) = matched[idx].as_mut() {
            // `TypeChanged` entries (file <-> symlink) emit two consecutive `diff --git`
            // sections (delete old mode + add new mode); merge their hunk lines into the single entry.
            existing.hunk_lines.extend(section.hunk_lines);
            existing
                .header_bytes
                .extend_from_slice(&section.header_bytes);
        } else {
            matched[idx] = Some(section);
        }
    }

    let mut parsed_files = Vec::with_capacity(snapshot.manifest.entries.len());
    let mut total_hunks = 0usize;

    for (entry, maybe_section) in snapshot.manifest.entries.iter().zip(matched) {
        let (raw_header, hunks, has_no_newline_marker) = match maybe_section {
            Some(sec) => {
                let parsed_hunks =
                    parse_hunk_lines(&sec.hunk_lines, &snapshot.fingerprint, &entry.path)?;
                let no_nl = parsed_hunks.iter().any(|h| {
                    h.lines
                        .iter()
                        .any(|l| l.kind == DiffLineKind::NoNewlineMarker)
                });
                (sec.header_bytes, parsed_hunks, no_nl)
            }
            None => (Vec::new(), Vec::new(), false),
        };

        let evidence_kind = classify_evidence_kind(entry, &hunks);
        total_hunks += hunks.len();

        parsed_files.push(ParsedFileDiff {
            change: entry.clone(),
            provenance: DiffProvenance {
                snapshot_fingerprint: snapshot.fingerprint.clone(),
                file_path: entry.path.clone(),
                file_status: entry.status,
                evidence_kind,
            },
            raw_header,
            hunks,
            has_no_newline_marker,
        });
    }

    Ok(ParsedStagedDiff {
        snapshot_fingerprint: snapshot.fingerprint.clone(),
        files: parsed_files,
        total_hunks,
        is_spooled: snapshot.staged_diff.is_spooled(),
        raw_byte_len: snapshot.staged_diff.byte_len(),
    })
}

fn classify_evidence_kind(entry: &FileChange, hunks: &[DiffHunk]) -> DiffEvidenceKind {
    match entry.object_type {
        StagedObjectType::Submodule => DiffEvidenceKind::SubmoduleGitlink,
        StagedObjectType::Symlink => DiffEvidenceKind::SymlinkChange,
        StagedObjectType::BinaryFile => DiffEvidenceKind::BinaryMetadata,
        StagedObjectType::RegularFile => {
            if !hunks.is_empty() {
                DiffEvidenceKind::TextHunks
            } else if entry.old_mode != entry.new_mode && entry.status == FileStatus::Modified {
                DiffEvidenceKind::ModeOnlyChange
            } else {
                DiffEvidenceKind::EmptyFileChange
            }
        }
    }
}

struct RawFileSection {
    header_bytes: Vec<u8>,
    hunk_lines: Vec<Vec<u8>>,
    candidate_new_path: Option<Vec<u8>>,
    candidate_old_path: Option<Vec<u8>>,
    diff_git_line: Vec<u8>,
}

fn split_file_sections<R: BufRead>(reader: &mut R) -> Result<Vec<RawFileSection>, DiffError> {
    let mut sections: Vec<RawFileSection> = Vec::new();
    let mut current: Option<RawFileSection> = None;
    let mut in_hunks = false;

    loop {
        let mut line = Vec::new();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }

        if line.starts_with(b"diff --git ") {
            if let Some(sec) = current.take() {
                sections.push(sec);
            }
            in_hunks = false;
            current = Some(RawFileSection {
                header_bytes: line.clone(),
                hunk_lines: Vec::new(),
                candidate_new_path: None,
                candidate_old_path: None,
                diff_git_line: line,
            });
            continue;
        }

        let Some(ref mut sec) = current else {
            // Unexpected non-whitespace content before any `diff --git ` header
            if !line.iter().all(|b| b.is_ascii_whitespace()) {
                return Err(DiffError::MalformedPatch(
                    "unexpected diff content outside file section".to_string(),
                ));
            }
            continue;
        };

        if line.starts_with(b"@@ ") {
            in_hunks = true;
            sec.hunk_lines.push(line);
        } else if in_hunks {
            sec.hunk_lines.push(line);
        } else {
            if let Some(rest) = line.strip_prefix(b"+++ ") {
                let p = parse_diff_path_token(rest);
                if p.as_deref() != Some(b"/dev/null".as_slice()) {
                    sec.candidate_new_path = p.map(|b| strip_prefix_b(&b, b"b/"));
                }
            } else if let Some(rest) = line.strip_prefix(b"--- ") {
                let p = parse_diff_path_token(rest);
                if p.as_deref() != Some(b"/dev/null".as_slice()) {
                    sec.candidate_old_path = p.map(|b| strip_prefix_b(&b, b"a/"));
                }
            } else if let Some(rest) = line.strip_prefix(b"rename to ") {
                sec.candidate_new_path = parse_diff_path_token(rest);
            } else if let Some(rest) = line.strip_prefix(b"rename from ") {
                sec.candidate_old_path = parse_diff_path_token(rest);
            } else if let Some(rest) = line.strip_prefix(b"copy to ") {
                sec.candidate_new_path = parse_diff_path_token(rest);
            } else if let Some(rest) = line.strip_prefix(b"copy from ") {
                sec.candidate_old_path = parse_diff_path_token(rest);
            } else if let Some(rest) = line.strip_prefix(b"Binary files ") {
                // Format: `Binary files a/... and b/... differ` or `/dev/null`
                if let Some((old_p, new_p)) = parse_binary_differ_paths(rest) {
                    if sec.candidate_old_path.is_none() {
                        sec.candidate_old_path = old_p;
                    }
                    if sec.candidate_new_path.is_none() {
                        sec.candidate_new_path = new_p;
                    }
                }
            }
            sec.header_bytes.extend_from_slice(&line);
        }
    }

    if let Some(sec) = current.take() {
        sections.push(sec);
    }

    Ok(sections)
}

fn strip_prefix_b(bytes: &[u8], prefix: &[u8]) -> Vec<u8> {
    bytes.strip_prefix(prefix).unwrap_or(bytes).to_vec()
}

fn trim_line_endings(bytes: &[u8]) -> &[u8] {
    let b = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    b.strip_suffix(b"\r").unwrap_or(b)
}

/// Unescape Git C-quoted path (`"..."`) or return raw trimmed bytes.
pub fn parse_diff_path_token(raw: &[u8]) -> Option<Vec<u8>> {
    let trimmed = trim_line_endings(raw);
    // Strip trailing tab (sometimes Git appends `\t` on paths with spaces)
    let trimmed = trimmed.strip_suffix(b"\t").unwrap_or(trimmed);
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with(b"\"") && trimmed.ends_with(b"\"") && trimmed.len() >= 2 {
        unescape_git_c_path(&trimmed[1..trimmed.len() - 1])
    } else {
        Some(trimmed.to_vec())
    }
}

fn unescape_git_c_path(inner: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        if inner[i] != b'\\' {
            out.push(inner[i]);
            i += 1;
            continue;
        }
        i += 1;
        if i >= inner.len() {
            return None;
        }
        match inner[i] {
            b'\\' => out.push(b'\\'),
            b'"' => out.push(b'"'),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'a' => out.push(0x07),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0c),
            b'v' => out.push(0x0b),
            c if (b'0'..=b'7').contains(&c) => {
                if i + 2 >= inner.len() {
                    return None;
                }
                let oct = std::str::from_utf8(&inner[i..i + 3]).ok()?;
                let val = u8::from_str_radix(oct, 8).ok()?;
                out.push(val);
                i += 2;
            }
            other => out.push(other),
        }
        i += 1;
    }
    Some(out)
}

type BinaryDiffPaths = (Option<Vec<u8>>, Option<Vec<u8>>);

fn parse_binary_differ_paths(rest: &[u8]) -> Option<BinaryDiffPaths> {
    let trimmed = trim_line_endings(rest).strip_suffix(b" differ")?;
    let sep = b" and ";
    // Try every `" and "` split (not just the first) so filenames containing `" and "` parse cleanly.
    for i in 0..=trimmed.len().saturating_sub(sep.len()) {
        if &trimmed[i..i + sep.len()] != sep {
            continue;
        }
        let Some(left) = parse_diff_path_token(&trimmed[..i]) else {
            continue;
        };
        let Some(right) = parse_diff_path_token(&trimmed[i + sep.len()..]) else {
            continue;
        };
        let left_ok = left == b"/dev/null" || left.starts_with(b"a/");
        let right_ok = right == b"/dev/null" || right.starts_with(b"b/");
        if !left_ok || !right_ok {
            continue;
        }
        let old_p = if left == b"/dev/null" {
            None
        } else {
            Some(strip_prefix_b(&left, b"a/"))
        };
        let new_p = if right == b"/dev/null" {
            None
        } else {
            Some(strip_prefix_b(&right, b"b/"))
        };
        return Some((old_p, new_p));
    }
    None
}

fn match_section_to_manifest(
    section: &RawFileSection,
    entries: &[FileChange],
    already_matched: &[Option<RawFileSection>],
) -> Result<usize, DiffError> {
    let mut matches = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        // Allow a second section for `TypeChanged` entries (file <-> symlink replacement).
        if already_matched[idx].is_some() && entry.status != FileStatus::TypeChanged {
            continue;
        }
        if section_matches_entry(section, entry) {
            matches.push(idx);
        }
    }

    match matches.len() {
        1 => Ok(matches[0]),
        0 => Err(DiffError::UnmatchedDiffSection(
            String::from_utf8_lossy(trim_line_endings(&section.diff_git_line)).into_owned(),
        )),
        _ => Err(DiffError::AmbiguousFileAssociation(
            String::from_utf8_lossy(trim_line_endings(&section.diff_git_line)).into_owned(),
        )),
    }
}

fn section_matches_entry(section: &RawFileSection, entry: &FileChange) -> bool {
    let path_b = entry.path.as_bytes();
    match entry.status {
        FileStatus::Deleted => {
            if section.candidate_old_path.as_deref() == Some(path_b) {
                return true;
            }
        }
        FileStatus::Renamed | FileStatus::Copied => {
            let old_b = entry.old_path.as_ref().map(|p| p.as_bytes());
            if section.candidate_new_path.as_deref() == Some(path_b)
                && section.candidate_old_path.as_deref() == old_b
            {
                return true;
            }
        }
        _ => {
            if section.candidate_new_path.as_deref() == Some(path_b)
                || section.candidate_old_path.as_deref() == Some(path_b)
            {
                return true;
            }
        }
    }

    // Fallback for mode-only or empty-file diffs that only have `diff --git a/<p> b/<p>`
    // (including C-quoted paths containing UTF-8, invalid bytes, tabs, quotes, or backslashes).
    if section.candidate_new_path.is_none() && section.candidate_old_path.is_none() {
        let header_line = trim_line_endings(&section.diff_git_line);
        let mut expected = Vec::with_capacity(path_b.len() * 2 + 16);
        expected.extend_from_slice(b"diff --git a/");
        expected.extend_from_slice(path_b);
        expected.extend_from_slice(b" b/");
        expected.extend_from_slice(path_b);
        if header_line == expected.as_slice() {
            return true;
        }
        if let Some(rest) = header_line.strip_prefix(b"diff --git ") {
            for i in 0..rest.len() {
                if rest[i] == b' '
                    && let (Some(tok_a), Some(tok_b)) = (
                        parse_diff_path_token(&rest[..i]),
                        parse_diff_path_token(&rest[i + 1..]),
                    )
                    && tok_a.starts_with(b"a/")
                    && tok_b.starts_with(b"b/")
                {
                    let pa = strip_prefix_b(&tok_a, b"a/");
                    let pb = strip_prefix_b(&tok_b, b"b/");
                    if pa == path_b && pb == path_b {
                        return true;
                    }
                    if matches!(entry.status, FileStatus::Renamed | FileStatus::Copied)
                        && pb == path_b
                        && entry
                            .old_path
                            .as_ref()
                            .is_some_and(|o| o.as_bytes() == pa.as_slice())
                    {
                        return true;
                    }
                }
            }
        }
    }

    false
}

fn parse_hunk_lines(
    raw_lines: &[Vec<u8>],
    snapshot_fp: &crate::git::SnapshotFingerprint,
    file_path: &crate::git::RepoPath,
) -> Result<Vec<DiffHunk>, DiffError> {
    let mut hunks = Vec::new();
    let mut i = 0;

    while i < raw_lines.len() {
        let header = &raw_lines[i];
        let (old_range, new_range) = parse_hunk_header(header)?;
        i += 1;

        let mut lines = Vec::new();
        let mut old_seen = 0u64;
        let mut new_seen = 0u64;

        while i < raw_lines.len() && !raw_lines[i].starts_with(b"@@ ") {
            let line = &raw_lines[i];
            if line.starts_with(b"\\ No newline at end of file") {
                lines.push(DiffLine {
                    kind: DiffLineKind::NoNewlineMarker,
                    bytes: line.clone(),
                });
            } else if let Some(first) = line.first().copied() {
                match first {
                    b' ' => {
                        old_seen += 1;
                        new_seen += 1;
                        lines.push(DiffLine {
                            kind: DiffLineKind::Context,
                            bytes: line[1..].to_vec(),
                        });
                    }
                    b'+' => {
                        new_seen += 1;
                        lines.push(DiffLine {
                            kind: DiffLineKind::Added,
                            bytes: line[1..].to_vec(),
                        });
                    }
                    b'-' => {
                        old_seen += 1;
                        lines.push(DiffLine {
                            kind: DiffLineKind::Removed,
                            bytes: line[1..].to_vec(),
                        });
                    }
                    _ => {
                        return Err(DiffError::MalformedHunkLine(
                            String::from_utf8_lossy(trim_line_endings(line)).into_owned(),
                        ));
                    }
                }
            } else {
                return Err(DiffError::MalformedHunkLine("<empty line>".to_string()));
            }
            i += 1;
        }

        if old_seen != old_range.count || new_seen != new_range.count {
            return Err(DiffError::TruncatedHunk {
                expected_old: old_range.count,
                actual_old: old_seen,
                expected_new: new_range.count,
                actual_new: new_seen,
            });
        }

        let hunk_index = hunks.len();
        hunks.push(DiffHunk {
            header: header.clone(),
            old_range,
            new_range,
            lines,
            provenance: HunkProvenance {
                snapshot_fingerprint: snapshot_fp.clone(),
                file_path: file_path.clone(),
                hunk_index,
                old_range,
                new_range,
            },
        });
    }

    Ok(hunks)
}

/// Parse `@@ -old_start[,old_count] +new_start[,new_count] @@...`.
///
/// Only the ASCII range prefix between the first `@@ ` and next ` @@` is parsed as UTF-8,
/// so trailing non-UTF-8 enclosing context bytes never fail parsing.
pub fn parse_hunk_header(header: &[u8]) -> Result<(LineRange, LineRange), DiffError> {
    let trimmed = trim_line_endings(header);
    let after_prefix_b = trimmed.strip_prefix(b"@@ ").ok_or_else(|| {
        DiffError::MalformedHunkHeader(String::from_utf8_lossy(trimmed).into_owned())
    })?;
    let end_marker = after_prefix_b
        .windows(3)
        .position(|w| w == b" @@")
        .ok_or_else(|| {
            DiffError::MalformedHunkHeader(String::from_utf8_lossy(trimmed).into_owned())
        })?;
    let ranges_part = std::str::from_utf8(&after_prefix_b[..end_marker])
        .map_err(|_| DiffError::MalformedHunkHeader(String::from_utf8_lossy(trimmed).into_owned()))?
        .trim();
    let header_str = String::from_utf8_lossy(trimmed).into_owned();
    let mut parts = ranges_part.split_whitespace();
    let old_tok = parts
        .next()
        .and_then(|s| s.strip_prefix('-'))
        .ok_or_else(|| DiffError::MalformedHunkHeader(header_str.clone()))?;
    let new_tok = parts
        .next()
        .and_then(|s| s.strip_prefix('+'))
        .ok_or_else(|| DiffError::MalformedHunkHeader(header_str.to_string()))?;

    if parts.next().is_some() {
        return Err(DiffError::MalformedHunkHeader(header_str.to_string()));
    }

    Ok((
        parse_range(old_tok, &header_str)?,
        parse_range(new_tok, &header_str)?,
    ))
}

fn parse_range(tok: &str, full_header: &str) -> Result<LineRange, DiffError> {
    if let Some((s, c)) = tok.split_once(',') {
        let start = s
            .parse::<u64>()
            .map_err(|_| DiffError::MalformedHunkHeader(full_header.to_string()))?;
        let count = c
            .parse::<u64>()
            .map_err(|_| DiffError::MalformedHunkHeader(full_header.to_string()))?;
        Ok(LineRange { start, count })
    } else {
        let start = tok
            .parse::<u64>()
            .map_err(|_| DiffError::MalformedHunkHeader(full_header.to_string()))?;
        Ok(LineRange { start, count: 1 })
    }
}
