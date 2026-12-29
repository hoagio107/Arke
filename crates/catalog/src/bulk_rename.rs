// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Pure-Rust PowerRename-style bulk rename engine with wildcard capture groups, dynamic tokens,
//! case transformation, full Windows filename validation, collision detection, and cycle-safe
//! staged execution planning.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// Case transformation applied to the renamed target text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RenameCase {
    /// Leave letter casing unchanged.
    #[default]
    Unchanged,
    /// Convert all characters to lowercase.
    Lower,
    /// Convert all characters to uppercase.
    Upper,
    /// Capitalize the first letter of each word.
    Title,
}

/// Which part of a filename the rules operate on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RenameTarget {
    /// Apply Find/Replace, Prefix/Suffix, and Case to the stem only (files keep their extension).
    #[default]
    StemOnly,
    /// Apply rules to the full file name including extension.
    FullName,
}

/// Rules describing a bulk rename transformation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenameRules {
    /// Substring or wildcard pattern (`*`, `?`) to find. Empty skips replacement.
    pub find: String,
    /// Replacement template (supports `{1}`, `{2}` captures when `use_wildcards` is set, plus
    /// standard tokens `{n}`, `{n:03}`, `{name}`, `{ext}`, `{parent}`, `{date}`).
    pub replace: String,
    /// Match letter case when searching for `find`.
    pub case_sensitive: bool,
    /// Treat `*` (0+ chars) and `?` (1 char) in `find` as wildcard captures `{1}`, `{2}`, ...
    pub use_wildcards: bool,
    /// Text prepended before the target (supports tokens `{n}`, `{name}`, `{parent}`, `{date}`).
    pub prefix: String,
    /// Text appended after the target (supports tokens `{n}`, `{name}`, `{parent}`, `{date}`).
    pub suffix: String,
    /// Optional replacement extension (without leading dot). Empty keeps original extension.
    pub ext_override: String,
    /// Starting number for `{n}`.
    pub num_start: usize,
    /// Increment step between items for `{n}`.
    pub num_step: usize,
    /// Default zero-padding width for bare `{n}`.
    pub num_pad: usize,
    /// Case transformation applied after Find/Replace and Prefix/Suffix.
    pub case_mode: RenameCase,
    /// Whether rules apply to stem only or the full name.
    pub target: RenameTarget,
}

impl Default for RenameRules {
    fn default() -> Self {
        Self {
            find: String::new(),
            replace: String::new(),
            case_sensitive: false,
            use_wildcards: false,
            prefix: String::new(),
            suffix: String::new(),
            ext_override: String::new(),
            num_start: 1,
            num_step: 1,
            num_pad: 2,
            case_mode: RenameCase::Unchanged,
            target: RenameTarget::StemOnly,
        }
    }
}

/// One input file or folder participating in a batch rename.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenameItem {
    /// Full path of the item.
    pub path: PathBuf,
    /// Original file or folder name (leaf component).
    pub original: String,
    /// Whether this entry is a folder (folders do not split extensions in [`RenameTarget::StemOnly`]).
    pub is_dir: bool,
    /// Optional modification date formatted as `YYYY-MM-DD` for the `{date}` token.
    pub modified_ymd: Option<String>,
}

/// Why a proposed filename cannot be applied safely.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenameConflict {
    /// The resulting filename is empty or whitespace-only.
    Empty,
    /// Invalid character, trailing dot/space, or Windows reserved device name.
    InvalidName,
    /// Two or more items in this batch would rename to the same name.
    DuplicateTarget,
    /// An unselected sibling already exists in the folder with that name.
    AlreadyExists,
}

/// Live preview row for a single item in the batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenamePreviewRow {
    /// Index into the input slice.
    pub index: usize,
    /// Original full path.
    pub path: PathBuf,
    /// Original leaf name.
    pub original: String,
    /// Computed target leaf name.
    pub proposed: String,
    /// `true` when `proposed != original` (byte-for-byte, so case-only renames count as changed).
    pub changed: bool,
    /// Validation or collision conflict preventing execution.
    pub conflict: Option<RenameConflict>,
}

fn collision_key(name: &str) -> String {
    if cfg!(windows) {
        name.to_lowercase()
    } else {
        name.to_owned()
    }
}

/// Computes the live preview and conflict analysis for every item in `items`.
///
/// `existing_siblings` should contain the names of every entry currently in the folder (including
/// the items being renamed, which are recognized as moving out of the way when renamed).
#[must_use]
pub fn preview_batch<S: std::hash::BuildHasher>(
    items: &[RenameItem],
    rules: &RenameRules,
    existing_siblings: &HashSet<String, S>,
) -> Vec<RenamePreviewRow> {
    let sibling_keys: HashSet<String> =
        existing_siblings.iter().map(|s| collision_key(s)).collect();

    let mut rows: Vec<RenamePreviewRow> = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let proposed = apply_rules(item, index, rules);
            let changed = proposed != item.original;
            let conflict = validate_name(&proposed);
            RenamePreviewRow {
                index,
                path: item.path.clone(),
                original: item.original.clone(),
                proposed,
                changed,
                conflict,
            }
        })
        .collect();

    // Only items that will actually move away vacate their original names; unchanged or invalid
    // items remain in place on disk and still block another item from taking their name.
    let vacated_originals: HashSet<String> = rows
        .iter()
        .filter(|r| r.changed && r.conflict.is_none())
        .map(|r| collision_key(&r.original))
        .collect();

    let mut counts: HashMap<String, usize> = HashMap::with_capacity(rows.len());
    for row in &rows {
        if row.conflict.is_none() {
            *counts.entry(collision_key(&row.proposed)).or_insert(0) += 1;
        }
    }

    for row in &mut rows {
        if row.conflict.is_some() {
            continue;
        }
        let target_key = collision_key(&row.proposed);
        let orig_key = collision_key(&row.original);
        if counts.get(&target_key).copied().unwrap_or(0) > 1 {
            row.conflict = Some(RenameConflict::DuplicateTarget);
        } else if target_key != orig_key
            && sibling_keys.contains(&target_key)
            && !vacated_originals.contains(&target_key)
        {
            row.conflict = Some(RenameConflict::AlreadyExists);
        }
    }
    rows
}

/// Previews a 1-to-1 batch rename from a pasted newline-separated list of target names (such as a
/// column copied from Excel or Google Sheets).
///
/// - Line `i` maps to `items[i]`; blank lines or missing trailing lines keep the item unchanged.
/// - When `keep_ext_when_missing` is `true`, files whose pasted line contains no extension inherit
///   their original extension automatically.
/// - Runs the same filename validation and collision checks as [`preview_batch`].
#[must_use]
pub fn preview_name_list<S: std::hash::BuildHasher>(
    items: &[RenameItem],
    raw_lines: &str,
    keep_ext_when_missing: bool,
    siblings: &HashSet<String, S>,
) -> Vec<RenamePreviewRow> {
    let lines: Vec<&str> = raw_lines.lines().collect();
    let mut rows: Vec<RenamePreviewRow> = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let candidate = lines.get(index).map_or("", |l| l.trim());
            if candidate.is_empty() {
                return RenamePreviewRow {
                    index,
                    path: item.path.clone(),
                    original: item.original.clone(),
                    proposed: item.original.clone(),
                    changed: false,
                    conflict: None,
                };
            }
            let proposed = if !item.is_dir && keep_ext_when_missing {
                let (_, orig_ext) = split_stem_ext(&item.original, false);
                let (_, cand_ext) = split_stem_ext(candidate, false);
                if cand_ext.is_empty() && !orig_ext.is_empty() {
                    format!("{candidate}.{orig_ext}")
                } else {
                    candidate.to_owned()
                }
            } else {
                candidate.to_owned()
            };
            let conflict = validate_name(&proposed);
            let changed = proposed != item.original;
            RenamePreviewRow {
                index,
                path: item.path.clone(),
                original: item.original.clone(),
                proposed,
                changed,
                conflict,
            }
        })
        .collect();

    let sibling_keys: HashSet<String> = siblings.iter().map(|s| collision_key(s)).collect();
    let vacated_originals: HashSet<String> = rows
        .iter()
        .filter(|r| r.changed && r.conflict.is_none())
        .map(|r| collision_key(&r.original))
        .collect();

    let mut counts: HashMap<String, usize> = HashMap::with_capacity(rows.len());
    for row in &rows {
        if row.conflict.is_none() {
            *counts.entry(collision_key(&row.proposed)).or_insert(0) += 1;
        }
    }

    for row in &mut rows {
        if row.conflict.is_some() {
            continue;
        }
        let target_key = collision_key(&row.proposed);
        let orig_key = collision_key(&row.original);
        if counts.get(&target_key).copied().unwrap_or(0) > 1 {
            row.conflict = Some(RenameConflict::DuplicateTarget);
        } else if target_key != orig_key
            && sibling_keys.contains(&target_key)
            && !vacated_originals.contains(&target_key)
        {
            row.conflict = Some(RenameConflict::AlreadyExists);
        }
    }
    rows
}

/// Plans a collision-free ordered sequence of `(source_path, new_name)` steps suitable for
/// `FileOp::RenameMany`.
///
/// Non-cyclic chains (e.g. `img2 -> img3`, `img1 -> img2`) are ordered reverse-topologically so
/// each file is renamed once. True swap cycles (`a -> b`, `b -> a`) hop one member through a
/// unique temporary name so no intermediate collision occurs.
#[must_use]
pub fn plan_rename_ops(rows: &[RenamePreviewRow]) -> Vec<(PathBuf, String)> {
    let changed: Vec<&RenamePreviewRow> = rows
        .iter()
        .filter(|r| r.changed && r.conflict.is_none())
        .collect();
    if changed.is_empty() {
        return Vec::new();
    }

    let mut used_names: HashSet<String> = HashSet::with_capacity(rows.len() * 2);
    for row in rows {
        used_names.insert(collision_key(&row.original));
        used_names.insert(collision_key(&row.proposed));
    }

    let mut orig_to_pos: HashMap<String, usize> = HashMap::with_capacity(changed.len());
    for (pos, row) in changed.iter().enumerate() {
        orig_to_pos.insert(collision_key(&row.original), pos);
    }

    let mut done = vec![false; changed.len()];
    let mut ops: Vec<(PathBuf, String)> = Vec::with_capacity(changed.len());
    let mut deferred_temps: Vec<(PathBuf, String)> = Vec::new();
    let mut temp_seq = 0usize;

    // Repeatedly emit any item whose destination is not currently occupied by an undone item.
    loop {
        let mut progressed = false;
        for (pos, row) in changed.iter().enumerate() {
            if done[pos] {
                continue;
            }
            let target_key = collision_key(&row.proposed);
            let blocker = orig_to_pos
                .get(&target_key)
                .copied()
                .filter(|&b| b != pos && !done[b]);
            if blocker.is_none() {
                ops.push((row.path.clone(), row.proposed.clone()));
                done[pos] = true;
                progressed = true;
            }
        }
        if !progressed {
            // Every remaining undone item sits inside a cycle: break one cycle with a short,
            // collision-checked temp hop well below filesystem NAME_MAX.
            let Some(pos) = done.iter().position(|&d| !d) else {
                break;
            };
            let row = changed[pos];
            let temp_name = loop {
                let candidate = format!(".__arke_ren_{}_{temp_seq}", row.index);
                temp_seq += 1;
                if used_names.insert(collision_key(&candidate)) {
                    break candidate;
                }
            };
            ops.push((row.path.clone(), temp_name.clone()));
            let temp_path = row
                .path
                .parent()
                .map_or_else(|| PathBuf::from(&temp_name), |p| p.join(&temp_name));
            deferred_temps.push((temp_path, row.proposed.clone()));
            done[pos] = true;
        }
    }

    ops.extend(deferred_temps);
    ops
}

fn split_stem_ext(name: &str, is_dir: bool) -> (&str, &str) {
    if is_dir {
        return (name, "");
    }
    match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot + 1..]),
        _ => (name, ""),
    }
}

fn apply_rules(item: &RenameItem, index: usize, rules: &RenameRules) -> String {
    let (stem, ext) = split_stem_ext(&item.original, item.is_dir);
    let number = rules
        .num_start
        .saturating_add(index.saturating_mul(rules.num_step.max(1)));
    let parent_name = item
        .path
        .parent()
        .and_then(|p| p.file_name())
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let ctx = TokenCtx {
        name: stem,
        ext,
        parent: &parent_name,
        date: item.modified_ymd.as_deref().unwrap_or(""),
        number,
        pad: rules.num_pad,
    };

    let base = match rules.target {
        RenameTarget::StemOnly => stem,
        RenameTarget::FullName => item.original.as_str(),
    };

    let replaced = if rules.find.is_empty() {
        base.to_owned()
    } else if rules.use_wildcards {
        replace_wildcard(
            base,
            &rules.find,
            &rules.replace,
            rules.case_sensitive,
            &ctx,
        )
    } else {
        let rep = expand_tokens(&rules.replace, &ctx, &[]);
        replace_plain(base, &rules.find, &rep, rules.case_sensitive)
    };

    let prefix = expand_tokens(&rules.prefix, &ctx, &[]);
    let suffix = expand_tokens(&rules.suffix, &ctx, &[]);
    let combined = format!("{prefix}{replaced}{suffix}");
    let cased = apply_case(&combined, rules.case_mode);

    let ext_override = rules.ext_override.trim().trim_start_matches('.');
    match rules.target {
        RenameTarget::StemOnly => {
            if !ext_override.is_empty() && !item.is_dir {
                format!("{cased}.{ext_override}")
            } else if ext.is_empty() {
                cased
            } else {
                format!("{cased}.{ext}")
            }
        }
        RenameTarget::FullName => {
            if !ext_override.is_empty() && !item.is_dir {
                let (new_stem, _) = split_stem_ext(&cased, false);
                format!("{new_stem}.{ext_override}")
            } else {
                cased
            }
        }
    }
}

struct TokenCtx<'a> {
    name: &'a str,
    ext: &'a str,
    parent: &'a str,
    date: &'a str,
    number: usize,
    pad: usize,
}

fn expand_tokens(template: &str, ctx: &TokenCtx<'_>, captures: &[String]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let token = &after[..close];
        if let Some(val) = resolve_token(token, ctx, captures) {
            out.push_str(&val);
        } else {
            out.push('{');
            out.push_str(token);
            out.push('}');
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

fn resolve_token(token: &str, ctx: &TokenCtx<'_>, captures: &[String]) -> Option<String> {
    if token.eq_ignore_ascii_case("n") {
        let width = ctx.pad.min(12);
        return Some(format!("{:0width$}", ctx.number, width = width));
    }
    if let Some(spec) = token
        .strip_prefix("n:")
        .or_else(|| token.strip_prefix("N:"))
        && let Ok(width) = spec.parse::<usize>()
    {
        let width = width.min(12);
        return Some(format!("{:0width$}", ctx.number, width = width));
    }
    if token.eq_ignore_ascii_case("name") {
        return Some(ctx.name.to_owned());
    }
    if token.eq_ignore_ascii_case("ext") {
        return Some(ctx.ext.to_owned());
    }
    if token.eq_ignore_ascii_case("parent") {
        return Some(ctx.parent.to_owned());
    }
    if token.eq_ignore_ascii_case("date") {
        return Some(ctx.date.to_owned());
    }
    if let Ok(cap_idx) = token.parse::<usize>()
        && cap_idx >= 1
    {
        return captures.get(cap_idx - 1).cloned();
    }
    None
}

fn replace_plain(input: &str, find: &str, replace: &str, case_sensitive: bool) -> String {
    if case_sensitive {
        return input.replace(find, replace);
    }
    let find_folded: Vec<char> = find.chars().flat_map(char::to_lowercase).collect();
    if find_folded.is_empty() {
        return input.to_owned();
    }
    let in_chars: Vec<char> = input.chars().collect();
    let mut folded: Vec<char> = Vec::with_capacity(in_chars.len());
    let mut offsets: Vec<usize> = Vec::with_capacity(in_chars.len() + 1);
    for &ch in &in_chars {
        offsets.push(folded.len());
        folded.extend(ch.to_lowercase());
    }
    offsets.push(folded.len());

    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < in_chars.len() {
        let start = offsets[i];
        let end = start + find_folded.len();
        if end <= folded.len()
            && folded[start..end] == find_folded[..]
            && let Ok(rel_end) = offsets[i..].binary_search(&end)
        {
            out.push_str(replace);
            i += rel_end.max(1);
        } else {
            out.push(in_chars[i]);
            i += 1;
        }
    }
    out
}

fn replace_wildcard(
    input: &str,
    pattern: &str,
    replace: &str,
    case_sensitive: bool,
    ctx: &TokenCtx<'_>,
) -> String {
    let in_chars: Vec<char> = input.chars().collect();
    let pat_chars: Vec<char> = pattern.chars().collect();
    if let Some(captures) = match_wildcard(&in_chars, &pat_chars, case_sensitive) {
        expand_tokens(replace, ctx, &captures)
    } else {
        input.to_owned()
    }
}

fn chars_equal(a: char, b: char, case_sensitive: bool) -> bool {
    if case_sensitive {
        a == b
    } else {
        a.to_lowercase().eq(b.to_lowercase())
    }
}

/// Matches the entire string `text` against `pat` (`*` and `?`), returning captured groups.
///
/// Memoizes failed `(text_idx, pat_idx)` states and records `(start, end)` ranges during search so
/// adversarial patterns like `*a*a*a*a*a*b` finish in O(N * P) with zero backtracking allocations.
fn match_wildcard(text: &[char], pat: &[char], case_sensitive: bool) -> Option<Vec<String>> {
    struct State<'a> {
        text: &'a [char],
        pat: &'a [char],
        cs: bool,
        ranges: Vec<(usize, usize)>,
        failed: HashSet<(usize, usize)>,
    }

    fn rec(st: &mut State<'_>, ti: usize, pi: usize) -> bool {
        if st.failed.contains(&(ti, pi)) {
            return false;
        }
        let matched = match st.pat.get(pi) {
            None => ti == st.text.len(),
            Some(&'*') => {
                // Longest match from left to right.
                let mut ok = false;
                for end in (ti..=st.text.len()).rev() {
                    let saved = st.ranges.len();
                    st.ranges.push((ti, end));
                    if rec(st, end, pi + 1) {
                        ok = true;
                        break;
                    }
                    st.ranges.truncate(saved);
                }
                ok
            }
            Some(&'?') => {
                if ti < st.text.len() {
                    let saved = st.ranges.len();
                    st.ranges.push((ti, ti + 1));
                    if rec(st, ti + 1, pi + 1) {
                        true
                    } else {
                        st.ranges.truncate(saved);
                        false
                    }
                } else {
                    false
                }
            }
            Some(&pc) => st
                .text
                .get(ti)
                .is_some_and(|&tc| chars_equal(tc, pc, st.cs) && rec(st, ti + 1, pi + 1)),
        };
        if !matched {
            st.failed.insert((ti, pi));
        }
        matched
    }

    let mut st = State {
        text,
        pat,
        cs: case_sensitive,
        ranges: Vec::new(),
        failed: HashSet::new(),
    };
    if rec(&mut st, 0, 0) {
        Some(
            st.ranges
                .into_iter()
                .map(|(a, b)| text[a..b].iter().collect())
                .collect(),
        )
    } else {
        None
    }
}

fn apply_case(text: &str, mode: RenameCase) -> String {
    match mode {
        RenameCase::Unchanged => text.to_owned(),
        RenameCase::Lower => text.to_lowercase(),
        RenameCase::Upper => text.to_uppercase(),
        RenameCase::Title => {
            let mut out = String::with_capacity(text.len());
            let mut start_word = true;
            for ch in text.chars() {
                if ch.is_alphanumeric() {
                    if start_word {
                        for up in ch.to_uppercase() {
                            out.push(up);
                        }
                        start_word = false;
                    } else {
                        for lo in ch.to_lowercase() {
                            out.push(lo);
                        }
                    }
                } else {
                    out.push(ch);
                    start_word = true;
                }
            }
            out
        }
    }
}

fn validate_name(name: &str) -> Option<RenameConflict> {
    match arke_core::path::validate_file_name(name) {
        Ok(()) => None,
        Err(arke_core::path::NameError::Empty) => Some(RenameConflict::Empty),
        Err(_) => Some(RenameConflict::InvalidName),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(dir: &str, name: &str, is_dir: bool) -> RenameItem {
        RenameItem {
            path: PathBuf::from(dir).join(name),
            original: name.to_owned(),
            is_dir,
            modified_ymd: Some("2026-12-14".to_owned()),
        }
    }

    #[test]
    fn find_replace_and_tokens_preserve_extension() {
        let dir = if cfg!(windows) {
            r"C:\Photos"
        } else {
            "/Photos"
        };
        let items = vec![
            item(dir, "IMG_001.jpg", false),
            item(dir, "IMG_002.jpg", false),
        ];
        let siblings: HashSet<String> = items.iter().map(|i| i.original.clone()).collect();
        let rules = RenameRules {
            find: "img_".to_owned(),
            replace: "{parent}_{date}_".to_owned(),
            suffix: "_{n:03}".to_owned(),
            num_start: 10,
            num_step: 5,
            ..RenameRules::default()
        };
        let rows = preview_batch(&items, &rules, &siblings);
        assert_eq!(rows[0].proposed, "Photos_2026-12-14_001_010.jpg");
        assert_eq!(rows[1].proposed, "Photos_2026-12-14_002_015.jpg");
        assert!(rows.iter().all(|r| r.changed && r.conflict.is_none()));
    }

    #[test]
    fn wildcard_capture_groups_rearrange_parts() {
        let dir = if cfg!(windows) { r"C:\Docs" } else { "/Docs" };
        let items = vec![item(dir, "2026-Report-Final.pdf", false)];
        let siblings: HashSet<String> = items.iter().map(|i| i.original.clone()).collect();
        let rules = RenameRules {
            find: "*-*-*".to_owned(),
            replace: "{2}_{1}_{3}".to_owned(),
            use_wildcards: true,
            case_mode: RenameCase::Lower,
            ..RenameRules::default()
        };
        let rows = preview_batch(&items, &rules, &siblings);
        assert_eq!(rows[0].proposed, "report_2026_final.pdf");
    }

    #[test]
    fn detects_duplicates_existing_siblings_and_reserved_names() {
        let items = [
            item(r"C:\Tmp", "a.txt", false),
            item(r"C:\Tmp", "b.txt", false),
            item(r"C:\Tmp", "c.txt", false),
        ];
        let siblings: HashSet<String> = ["a.txt", "b.txt", "c.txt", "taken.txt"]
            .into_iter()
            .map(str::to_owned)
            .collect();

        // All collapse to the same name.
        let dup = preview_batch(
            &items[..2],
            &RenameRules {
                find: "*".to_owned(),
                replace: "same".to_owned(),
                use_wildcards: true,
                ..RenameRules::default()
            },
            &siblings,
        );
        assert_eq!(dup[0].conflict, Some(RenameConflict::DuplicateTarget));
        assert_eq!(dup[1].conflict, Some(RenameConflict::DuplicateTarget));

        // Collides with unselected sibling.
        let exists = preview_batch(
            &items[..1],
            &RenameRules {
                find: "a".to_owned(),
                replace: "taken".to_owned(),
                ..RenameRules::default()
            },
            &siblings,
        );
        assert_eq!(exists[0].conflict, Some(RenameConflict::AlreadyExists));

        // Reserved Windows device name.
        let reserved = preview_batch(
            &items[2..],
            &RenameRules {
                find: "c".to_owned(),
                replace: "CON".to_owned(),
                ..RenameRules::default()
            },
            &siblings,
        );
        assert_eq!(reserved[0].conflict, Some(RenameConflict::InvalidName));
    }

    #[test]
    fn plans_chains_without_temps_and_breaks_swap_cycles() {
        // Chain: 1.txt -> 2.txt, 2.txt -> 3.txt (must rename 2.txt first!).
        let chain = vec![
            RenamePreviewRow {
                index: 0,
                path: PathBuf::from(r"C:\d\1.txt"),
                original: "1.txt".to_owned(),
                proposed: "2.txt".to_owned(),
                changed: true,
                conflict: None,
            },
            RenamePreviewRow {
                index: 1,
                path: PathBuf::from(r"C:\d\2.txt"),
                original: "2.txt".to_owned(),
                proposed: "3.txt".to_owned(),
                changed: true,
                conflict: None,
            },
        ];
        let ops = plan_rename_ops(&chain);
        assert_eq!(
            ops,
            vec![
                (PathBuf::from(r"C:\d\2.txt"), "3.txt".to_owned()),
                (PathBuf::from(r"C:\d\1.txt"), "2.txt".to_owned()),
            ]
        );

        // Swap cycle: a.txt <-> b.txt (needs 3 steps with temp hop).
        let swap = vec![
            RenamePreviewRow {
                index: 0,
                path: PathBuf::from(r"C:\d\a.txt"),
                original: "a.txt".to_owned(),
                proposed: "b.txt".to_owned(),
                changed: true,
                conflict: None,
            },
            RenamePreviewRow {
                index: 1,
                path: PathBuf::from(r"C:\d\b.txt"),
                original: "b.txt".to_owned(),
                proposed: "a.txt".to_owned(),
                changed: true,
                conflict: None,
            },
        ];
        let ops = plan_rename_ops(&swap);
        assert_eq!(ops.len(), 3);
        assert_eq!(ops[0].0, PathBuf::from(r"C:\d\a.txt"));
        assert!(ops[0].1.starts_with(".__arke_ren_"));
        assert!(ops[0].1.len() < 32);
        assert_eq!(ops[1], (PathBuf::from(r"C:\d\b.txt"), "a.txt".to_owned()));
        assert_eq!(ops[2].1, "b.txt");
    }

    #[test]
    fn handles_unicode_fold_adversarial_wildcards_and_unmoved_conflicts() {
        // Unicode multi-char lowercase expansion (`İ` -> `i\u{307}`).
        assert_eq!(
            replace_plain("İSTANBUL_file", "i\u{307}stanbul", "city", false),
            "city_file"
        );
        assert_eq!(
            replace_plain("İSTANBUL_file", "stan", "X", false),
            "İXBUL_file"
        );

        // Adversarial wildcard must complete fast via memoization.
        let long: Vec<char> = "a".repeat(80).chars().collect();
        let pat: Vec<char> = "*a*a*a*a*a*a*b".chars().collect();
        assert!(match_wildcard(&long, &pat, true).is_none());

        // `CON .txt` (space before dot) and >255 chars are rejected via arke_core::path::validate_file_name.
        assert_eq!(validate_name("CON .txt"), Some(RenameConflict::InvalidName));
        assert_eq!(
            validate_name(&"a".repeat(260)),
            Some(RenameConflict::InvalidName)
        );

        // If item 0 produces InvalidName, its original name is NOT vacated on disk, so item 1
        // renaming to item 0's original name must report AlreadyExists.
        let items = [
            item(r"C:\Tmp", "CONxy.txt", false),
            item(r"C:\Tmp", "CONxxyy.txt", false),
        ];
        let siblings: HashSet<String> = ["CONxy.txt", "CONxxyy.txt"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let rows = preview_batch(
            &items,
            &RenameRules {
                find: "xy".to_owned(),
                replace: String::new(),
                ..RenameRules::default()
            },
            &siblings,
        );
        assert_eq!(rows[0].proposed, "CON.txt");
        assert_eq!(rows[0].conflict, Some(RenameConflict::InvalidName));
        assert_eq!(rows[1].proposed, "CONxy.txt");
        assert_eq!(rows[1].conflict, Some(RenameConflict::AlreadyExists));
    }

    #[test]
    fn preview_name_list_maps_excel_column_and_catches_conflicts() {
        let items = [
            item(r"C:\Tmp", "IMG_001.jpg", false),
            item(r"C:\Tmp", "IMG_002.jpg", false),
            item(r"C:\Tmp", "IMG_003.jpg", false),
        ];
        let siblings: HashSet<String> = ["IMG_001.jpg", "IMG_002.jpg", "IMG_003.jpg", "taken.jpg"]
            .into_iter()
            .map(str::to_owned)
            .collect();

        // Keep original extensions when pasted lines omit them; missing trailing line stays unchanged.
        let rows = preview_name_list(&items, "Hero Banner\nProduct Shot.png\n", true, &siblings);
        assert_eq!(rows[0].proposed, "Hero Banner.jpg");
        assert!(rows[0].changed && rows[0].conflict.is_none());
        assert_eq!(rows[1].proposed, "Product Shot.png");
        assert!(rows[1].changed && rows[1].conflict.is_none());
        assert_eq!(rows[2].proposed, "IMG_003.jpg");
        assert!(!rows[2].changed && rows[2].conflict.is_none());

        // Duplicate target & existing sibling collisions are caught cleanly.
        let bad = preview_name_list(&items, "taken\nsame\nsame", true, &siblings);
        assert_eq!(bad[0].conflict, Some(RenameConflict::AlreadyExists));
        assert_eq!(bad[1].conflict, Some(RenameConflict::DuplicateTarget));
        assert_eq!(bad[2].conflict, Some(RenameConflict::DuplicateTarget));
    }
}
