use std::collections::HashSet;

/// Normalize a needle string for platform-specific path matching.
pub fn normalize_needle(needle: &str, files: bool) -> String {
    if cfg!(windows) && files {
        needle.replace('/', "\\")
    } else {
        needle.to_string()
    }
}

/// Rank strings by fuzzy match score, with optional recents-first ordering.
pub fn rank_strings(
    items: Vec<String>,
    needle: &str,
    files: bool,
    recents: &[String],
    limit: Option<usize>,
) -> Vec<String> {
    let needle = normalize_needle(needle, files);
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if needle.is_empty() {
        for recent in recents {
            if seen.insert(recent.clone()) {
                out.push(recent.clone());
            }
        }
    }

    let mut ranked: Vec<(String, i64)> = items
        .into_iter()
        .filter_map(|item| {
            crate::editor::common::fuzzy_match(&item, &needle, files).map(|score| (item, score))
        })
        .collect();
    ranked.sort_by(|a, b| match b.1.cmp(&a.1) {
        std::cmp::Ordering::Equal => a.0.cmp(&b.0),
        other => other,
    });

    for (item, _) in ranked {
        if seen.insert(item.clone()) {
            out.push(item);
            if let Some(limit) = limit {
                if out.len() >= limit {
                    break;
                }
            }
        }
    }

    out
}

// ── Affordance model ─────────────────────────────────────────────────────────

/// Indentation level of a line (tabs count as 4 spaces).
pub fn indent_of(text: &str) -> usize {
    text.chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .map(|ch| if ch == '\t' { 4 } else { 1 })
        .sum()
}

/// Find the last line of a foldable block starting at `line` (1-based).
pub fn get_fold_end(lines: &[String], line: usize) -> Option<usize> {
    let idx = line.checked_sub(1)?;
    let line_text = lines.get(idx)?;
    if line_text.trim().is_empty() {
        return None;
    }
    let base = indent_of(line_text);
    let mut next_indent = None;
    let mut end_line = None;
    for (offset, text) in lines.iter().enumerate().skip(line) {
        if text.trim().is_empty() {
            continue;
        }
        let indent = indent_of(text);
        if next_indent.is_none() {
            if indent <= base {
                return None;
            }
            next_indent = Some(indent);
        } else if indent <= base {
            return end_line;
        }
        end_line = Some(offset + 1);
    }
    end_line
}

/// Count visible (non-folded) lines.
pub fn visible_line_count(line_count: usize, folds: &[(usize, usize)]) -> usize {
    line_count.saturating_sub(
        folds
            .iter()
            .map(|(start, end_line)| end_line.saturating_sub(*start))
            .sum::<usize>(),
    )
}

/// Convert an actual line number to its visible position, accounting for folds.
pub fn actual_to_visible(line: usize, folds: &[(usize, usize)]) -> usize {
    let mut visible = line;
    for (start, end_line) in folds {
        if line > *end_line {
            visible = visible.saturating_sub(end_line - start);
        } else if line > *start {
            visible = visible.saturating_sub(line - start);
        }
    }
    visible.max(1)
}

/// Convert a visible line position to its actual line number.
pub fn visible_to_actual(visible: usize, line_count: usize, folds: &[(usize, usize)]) -> usize {
    let mut actual = 1usize;
    let mut seen = 0usize;
    while actual <= line_count {
        let mut hidden = None;
        for (start, end_line) in folds {
            if actual > *start && actual <= *end_line {
                hidden = Some(*end_line);
                break;
            }
        }
        if hidden.is_none() {
            seen += 1;
            if seen >= visible {
                return actual;
            }
        }
        actual = hidden.map(|end_line| end_line + 1).unwrap_or(actual + 1);
    }
    line_count.max(1)
}

/// Next visible line after `line`, skipping folded regions.
pub fn next_visible_line(line: usize, folds: &[(usize, usize)]) -> usize {
    for (start, end_line) in folds {
        if line >= *start && line < *end_line {
            return end_line + 1;
        }
    }
    line + 1
}

/// Find matching bracket pair from a position (1-based).
/// Return the identifier word around a 1-based (line, col) caret position,
/// or an empty string when the caret is not on a word. Word characters are
/// alphanumerics and underscore.
pub fn word_at(lines: &[String], line: usize, col: usize) -> String {
    let Some(text) = line.checked_sub(1).and_then(|i| lines.get(i)) else {
        return String::new();
    };
    let chars: Vec<char> = text.trim_end_matches('\n').chars().collect();
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let idx = col.saturating_sub(1).min(chars.len());
    let mut start = idx;
    while start > 0 && is_word(chars[start - 1]) {
        start -= 1;
    }
    let mut end = idx;
    while end < chars.len() && is_word(chars[end]) {
        end += 1;
    }
    chars[start..end].iter().collect()
}

pub fn bracket_pair(
    lines: &[String],
    start_line: usize,
    start_col: usize,
) -> Option<(usize, usize, usize, usize)> {
    const LIMIT: usize = 2000;
    let line_idx = start_line.checked_sub(1)?;
    let text = lines.get(line_idx)?;
    let col_idx = start_col.checked_sub(1)?;
    let ch = text.chars().nth(col_idx)?;
    let (open, close, dir) = match ch {
        '(' => ('(', ')', 1isize),
        ')' => ('(', ')', -1isize),
        '[' => ('[', ']', 1),
        ']' => ('[', ']', -1),
        '{' => ('{', '}', 1),
        '}' => ('{', '}', -1),
        _ => return None,
    };
    let mut depth = 1isize;
    if dir > 0 {
        let end = (start_line + LIMIT).min(lines.len());
        for line in start_line..=end {
            let start = if line == start_line { start_col + 1 } else { 1 };
            for (index, cur) in lines[line - 1].chars().enumerate().skip(start - 1) {
                let col = index + 1;
                if cur == open {
                    depth += 1;
                } else if cur == close {
                    depth -= 1;
                    if depth == 0 {
                        return Some((start_line, start_col, line, col));
                    }
                }
            }
        }
    } else {
        let start = start_line.saturating_sub(LIMIT);
        for line in (start.max(1)..=start_line).rev() {
            let text = &lines[line - 1];
            let end_col = if line == start_line {
                start_col.saturating_sub(1).min(text.chars().count())
            } else {
                text.chars().count().saturating_sub(1)
            };
            let mut col = text.chars().count();
            for cur in text.chars().rev() {
                if col > end_col {
                    col -= 1;
                    continue;
                }
                if cur == close {
                    depth += 1;
                } else if cur == open {
                    depth -= 1;
                    if depth == 0 {
                        return Some((start_line, start_col, line, col));
                    }
                }
                col -= 1;
            }
        }
    }
    None
}

/// Trim trailing whitespace, but preserve up to `caret_col` characters.
pub fn trim_line(text: &str, caret_col: Option<usize>) -> String {
    let trimmed = text.trim_end_matches(char::is_whitespace);
    if let Some(caret_col) = caret_col {
        if caret_col > trimmed.chars().count() {
            return text.chars().take(caret_col.saturating_sub(1)).collect();
        }
    }
    trimmed.to_string()
}

/// Count consecutive empty lines at the end of a document.
pub fn count_empty_end_lines(lines: &[String]) -> usize {
    let mut count = 0usize;
    for line in lines.iter().rev() {
        if line == "\n" {
            count += 1;
        } else {
            break;
        }
    }
    count
}

/// Indentation a document's content settles on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedIndent {
    Tabs,
    Spaces(usize),
}

/// Detect the indentation style of the first `max_lines` non-blank lines, or
/// `None` when they carry too little indentation to decide.
pub fn detect_indent(lines: &[String], max_lines: usize) -> Option<DetectedIndent> {
    use std::collections::HashMap;
    let mut counts: HashMap<usize, usize> = HashMap::new();
    let mut tabs = 0usize;
    for text in lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .take(max_lines)
    {
        if text.starts_with('\t') {
            tabs += 1;
            continue;
        }
        let spaces = text.chars().take_while(|ch| *ch == ' ').count();
        // Single-space leads are almost always accidental (continuations,
        // stray spaces); only widths >= 2 count as real indentation.
        if spaces > 1 {
            *counts.entry(spaces).or_insert(0) += 1;
        }
    }
    let mut widths: Vec<usize> = counts.keys().copied().collect();
    widths.sort_by(|a, b| b.cmp(a));
    // Try each observed width as a candidate, largest first. A candidate's
    // score is the count of OTHER occurrences whose width is a multiple of
    // it. A smaller width that occurs more than once (or is the smallest
    // observed width) and is not a multiple of the candidate vetoes it —
    // this keeps alignment-style continuations (e.g. 19-space wraps in a
    // 4-space-indented file) from pulling the winner down to 1.
    let smallest = widths.last().copied();
    let mut best_size = 0usize;
    let mut best_score = 0usize;
    for &candidate in &widths {
        let mut score = 0usize;
        let mut vetoed = false;
        for &w in &widths {
            let c = counts[&w];
            if w == candidate {
                score += c.saturating_sub(1);
            } else if w % candidate == 0 {
                score += c;
            } else if candidate > w && (c > 1 || Some(w) == smallest) {
                vetoed = true;
                break;
            }
        }
        if vetoed {
            continue;
        }
        if score > best_score {
            best_score = score;
            best_size = candidate;
        }
        if score > 0 {
            break;
        }
    }
    if tabs > best_score {
        Some(DetectedIndent::Tabs)
    } else if best_score > 0 {
        Some(DetectedIndent::Spaces(best_size))
    } else {
        None
    }
}

/// Check if a file should trigger editor auto-restart on save.
pub fn should_autorestart(
    abs_filename: &str,
    userdir: &str,
    pathsep: &str,
    project_path: Option<&str>,
) -> bool {
    let user_init = format!("{userdir}{pathsep}init.lua");
    let user_config = format!("{userdir}{pathsep}config.lua");
    if abs_filename == user_init || abs_filename == user_config {
        return true;
    }
    if let Some(project_path) = project_path {
        let project_file = format!("{project_path}{pathsep}.lite_project");
        return abs_filename == project_file;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_strings_recents_first() {
        let ranked = rank_strings(
            vec![
                "src/main.rs".into(),
                "README.md".into(),
                "Cargo.toml".into(),
            ],
            "",
            true,
            &["README.md".into()],
            None,
        );
        assert_eq!(ranked.first().map(String::as_str), Some("README.md"));
    }

    #[test]
    fn rank_strings_matching_only() {
        let ranked = rank_strings(
            vec!["alpha".into(), "beta".into(), "gamma".into()],
            "bt",
            false,
            &[],
            None,
        );
        assert_eq!(ranked, vec!["beta"]);
    }

    #[test]
    fn folds_and_visibility() {
        let lines = vec![
            "fn main()\n".into(),
            "    let x = 1;\n".into(),
            "    let y = 2;\n".into(),
            "println!(\"hi\");\n".into(),
        ];
        assert_eq!(get_fold_end(&lines, 1), Some(3));
        let folds = vec![(1, 3)];
        assert_eq!(visible_line_count(lines.len(), &folds), 2);
        assert_eq!(actual_to_visible(3, &folds), 1);
        assert_eq!(visible_to_actual(2, lines.len(), &folds), 4);
    }

    #[test]
    fn bracket_pairs_match() {
        let lines = vec!["fn(a[0])\n".into()];
        assert_eq!(bracket_pair(&lines, 1, 3), Some((1, 3, 1, 8)));
    }

    #[test]
    fn indent_detection_prefers_tabs() {
        let lines = vec!["\tfoo\n".into(), "\tbar\n".into(), "  baz\n".into()];
        assert_eq!(detect_indent(&lines, 150), Some(DetectedIndent::Tabs));
    }

    #[test]
    fn indent_detection_uniform_four_spaces() {
        // testy.py shape: every indented line uses 4 spaces, no deeper nesting.
        let lines = vec![
            "import sys\n".into(),
            "for a in sys.argv:\n".into(),
            "    print(a)\n".into(),
            "    print(a)\n".into(),
        ];
        assert_eq!(detect_indent(&lines, 150), Some(DetectedIndent::Spaces(4)));
    }

    #[test]
    fn indent_detection_uniform_two_spaces() {
        let lines = vec![
            "function foo()\n".into(),
            "  return 1\n".into(),
            "  return 2\n".into(),
        ];
        assert_eq!(detect_indent(&lines, 150), Some(DetectedIndent::Spaces(2)));
    }

    #[test]
    fn indent_detection_nested_four_spaces() {
        let lines = vec![
            "def f():\n".into(),
            "    if x:\n".into(),
            "        return 1\n".into(),
            "    return 0\n".into(),
        ];
        assert_eq!(detect_indent(&lines, 150), Some(DetectedIndent::Spaces(4)));
    }

    #[test]
    fn indent_detection_four_spaces_with_alignment_continuation() {
        // get_xkcd.py shape: bulk 4-space indents (and 8-space nested), plus a few
        // 19-space alignment-continuation lines from
        //   p.add_argument("-n", ...,
        //                  help="...")
        // The alignment widths used to drag the winner down to 1.
        let mut lines: Vec<String> = Vec::new();
        for _ in 0..33 {
            lines.push("    body\n".into());
        }
        for _ in 0..14 {
            lines.push("        nested\n".into());
        }
        lines.push("                   help=\"x\"\n".into());
        lines.push("                   metavar=\"y\"\n".into());
        assert_eq!(detect_indent(&lines, 150), Some(DetectedIndent::Spaces(4)));
    }

    #[test]
    fn indent_detection_undecided_without_repeated_indentation() {
        let flat = vec!["println(\"hi\")\n".into(), "\n".into()];
        assert_eq!(detect_indent(&flat, 150), None);
        let single = vec!["fn main() {\n".into(), "    run()\n".into(), "}\n".into()];
        assert_eq!(detect_indent(&single, 150), None);
    }

    #[test]
    fn trim_line_basic() {
        assert_eq!(trim_line("hello   ", None), "hello");
    }

    #[test]
    fn trim_line_with_caret() {
        assert_eq!(trim_line("hello   ", Some(7)), "hello ");
    }

    #[test]
    fn count_empty_end_lines_basic() {
        let lines = vec!["hello\n".into(), "\n".into(), "\n".into()];
        assert_eq!(count_empty_end_lines(&lines), 2);
    }

    #[test]
    fn should_autorestart_user_config() {
        assert!(should_autorestart(
            "/home/user/.config/lite-anvil/init.lua",
            "/home/user/.config/lite-anvil",
            "/",
            None,
        ));
    }
}
