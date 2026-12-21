use boreal_common::wire::{CandidateRow, candidate_control};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::style::{Attribute, Attributes};

use crate::form::{Screen, cells, clip, edit, paste, plain, quit, text_line};

const QUERY_LIMIT: usize = 256;

pub enum Pick {
    Selected(String),
    Back,
    Abort,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Exact,
    Prefix,
    Substring,
    Subsequence(usize),
}

fn rank(text: &str, query: &str) -> Option<Rank> {
    if text == query {
        return Some(Rank::Exact);
    }
    if text.starts_with(query) {
        return Some(Rank::Prefix);
    }
    if text.contains(query) {
        return Some(Rank::Substring);
    }
    let text: Vec<_> = text.chars().collect();
    let mut keys = query.chars();
    let first = keys.next()?;
    // Try every possible beginning; greedily matching the rest minimizes
    // that beginning's span, not the span across all beginnings.
    text.iter()
        .enumerate()
        .filter(|&(_, c)| *c == first)
        .filter_map(|(start, _)| {
            let mut tail = text.iter().enumerate().skip(start + 1);
            let mut end = start;
            for key in keys.clone() {
                end = tail.find(|&(_, c)| *c == key)?.0;
            }
            Some(Rank::Subsequence(end - start))
        })
        .min()
}

fn matches(rows: &[CandidateRow], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return (0..rows.len()).collect();
    }
    let query = query.to_lowercase();
    let mut scored: Vec<_> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, row)| {
            let value = rank(&row.value.to_lowercase(), &query);
            let label = row
                .label
                .as_ref()
                .and_then(|label| rank(&label.to_lowercase(), &query));
            Some((value.into_iter().chain(label).min()?, i))
        })
        .collect();
    scored.sort_unstable(); // The second key keeps provider order on ties.
    scored.into_iter().map(|(_, i)| i).collect()
}

fn viewport(selected: usize, top: usize, visible: usize, len: usize) -> usize {
    top.min(selected)
        .max((selected + 1).saturating_sub(visible))
        .min(len.saturating_sub(visible))
}

fn thumb(top: usize, visible: usize, len: usize) -> std::ops::Range<usize> {
    let length = (visible * visible / len).max(1);
    let start = top * (visible - length) / (len - visible);
    start..start + length
}

pub fn pick(screen: &Screen, rows: Vec<CandidateRow>) -> Result<Pick, String> {
    let mut query = Some(String::new());
    let mut found = matches(&rows, "");
    let (mut selected, mut top) = (0, 0);
    let mut notice = None;
    loop {
        let (width, height) = screen.size();
        let visible = height.saturating_sub(1 + usize::from(height > 2)).max(1);
        top = viewport(selected, top, visible, found.len());
        let mut lines = Vec::new();
        // On a one-line screen show a match (or no-match) if a query exists.
        if height > 1 {
            lines.push(text_line(
                "Search candidates",
                query.as_deref(),
                None,
                width,
            ));
        }
        if found.is_empty() {
            lines.push(plain("No matches"));
        } else {
            let bar =
                (found.len() > visible && width >= 3).then(|| thumb(top, visible, found.len()));
            for (row, &i) in found.iter().enumerate().skip(top).take(visible) {
                let active = row == selected;
                let style = if active {
                    Attribute::Reverse.into()
                } else {
                    Attributes::default()
                };
                let display = rows[i].label.as_deref().unwrap_or(&rows[i].value);
                let budget = width.saturating_sub(usize::from(bar.is_some()));
                let mut text = clip(
                    &format!("{}{display}", if active { "› " } else { "  " }),
                    budget,
                    false,
                );
                let mut line = Vec::new();
                if let Some(bar) = &bar {
                    text.push_str(&" ".repeat(budget.saturating_sub(cells(&text))));
                    line.push((style, text));
                    line.push((
                        Attribute::Dim.into(),
                        if bar.contains(&(row - top)) {
                            "█"
                        } else {
                            "│"
                        }
                        .into(),
                    ));
                } else {
                    line.push((style, text));
                }
                lines.push(line);
            }
        }
        if height > 2 {
            lines.push(plain(notice.as_deref().unwrap_or(
                "↑/Ctrl+P ↓/Ctrl+N · Enter fill · Esc back · Ctrl+C cancel",
            )));
        }
        screen.draw(&lines, width)?;

        let before = query.clone();
        match event::read().map_err(|e| e.to_string())? {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                if quit(key) {
                    return Ok(Pick::Abort);
                }
                match key.code {
                    KeyCode::Esc => return Ok(Pick::Back),
                    KeyCode::Enter if key.kind == KeyEventKind::Press => {
                        if let Some(&i) = found.get(selected) {
                            return Ok(Pick::Selected(rows[i].value.clone()));
                        }
                    }
                    code if code == KeyCode::Up
                        || (ctrl && matches!(code, KeyCode::Char('p' | 'P'))) =>
                    {
                        selected = selected.saturating_sub(1);
                    }
                    code if code == KeyCode::Down
                        || (ctrl && matches!(code, KeyCode::Char('n' | 'N'))) =>
                    {
                        selected = (selected + 1).min(found.len().saturating_sub(1));
                    }
                    KeyCode::Char(c) if candidate_control(c) => {}
                    _ => edit(key, &mut query, QUERY_LIMIT),
                }
                notice = None;
            }
            Event::Paste(text) => {
                notice = if text.chars().any(candidate_control) {
                    Some("Search paste must be one line without controls".into())
                } else {
                    paste(&text, &mut query, QUERY_LIMIT).err()
                };
            }
            _ => {}
        }
        if query != before {
            found = matches(&rows, query.as_deref().unwrap_or(""));
            selected = 0;
            top = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranking_searches_labels_and_values_preserving_stable_order() {
        let rows = [
            (None, "f---b---r"),
            (Some("f-bar"), "not matching"),
            (None, "pre FBR"),
            (Some("unrelated"), "FBR extra"),
            (Some("fBr"), "exact-by-label"),
            (None, "FBR"),
            (None, "f-foo-b-r"),
        ]
        .map(|(label, value)| CandidateRow {
            label: label.map(str::to_owned),
            value: value.to_owned(),
        });
        assert_eq!(matches(&rows, ""), [0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(matches(&rows, "Fbr"), [4, 5, 3, 2, 1, 6, 0]);
        assert!(matches(&rows, "missing").is_empty());
        assert_eq!(rank("a-------a-x-z", "axz"), Some(Rank::Subsequence(4)));
    }

    #[test]
    fn scrolling_survives_tiny_and_large_viewports() {
        assert_eq!(viewport(127, 0, 1, 128), 127);
        assert_eq!(viewport(127, 127, 10, 128), 118);
        assert_eq!(viewport(127, 118, 130, 128), 0);
        assert_eq!(viewport(0, 118, 10, 0), 0);
        assert_eq!(thumb(0, 20, 40), 0..10);
        assert_eq!(thumb(20, 20, 40), 10..20);
    }
}
