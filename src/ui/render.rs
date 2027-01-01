//! Drawing the picker inside its inline box: the list (projects, palette
//! actions, health issues, or the key help), an optional detail pane, the
//! input line, and a hint / status / confirmation line.

use std::collections::HashSet;
use std::path::Path;

use chrono::{DateTime, Utc};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::matcher;
use crate::output;
use crate::project::Kind;
use crate::theme::{self, Role, Theme};

use super::actions::HELP;
use super::picker::{Mode, Picker, sort_label};

/// Rows the detail pane takes from the list when it is open.
const DETAIL_ROWS: u16 = 4;

/// Draws one frame into the box ratatui sized for us; `picker` records where
/// the list landed so mouse clicks can be mapped back to rows.
pub fn draw(
    frame: &mut Frame,
    picker: &mut Picker,
    home: Option<&Path>,
    color: bool,
    border: bool,
) {
    let palette = Palette {
        color,
        theme: theme::active(),
    };
    let area = frame.area();
    // The theme's body color is the canvas every widget draws over; widgets
    // that set their own foreground override it, the rest inherit.
    if color && let Some(text) = palette.theme.tui(Role::Text) {
        frame.render_widget(Block::default().style(Style::new().fg(text)), area);
    }
    let inner = if border && area.height >= 5 && area.width >= 4 {
        let block = Block::bordered().border_style(palette.border());
        frame.render_widget(block.clone(), area);
        block.inner(area)
    } else {
        // A bordered box under five rows (or narrower than four columns)
        // cannot fit the list, the input and the status line; an invisible
        // y/N confirmation must never be armed.
        area
    };

    // The detail pane only makes sense over the project list.
    let details = picker.details_visible();
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    // A single row cannot fit input + status; show the status (which carries
    // an armed y/N confirmation) instead of hiding it.
    if inner.height < 2 {
        draw_status(frame, inner, picker, &palette);
        return;
    }
    // The box keeps its height: the pane takes rows from the list.
    let detail_rows = if details {
        DETAIL_ROWS.min(inner.height.saturating_sub(3))
    } else {
        0
    };

    let rows = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(detail_rows),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(inner);

    picker.set_viewport(rows[0].height as usize);
    draw_view(frame, rows[0], picker, home, &palette);
    if detail_rows > 0 {
        draw_details(frame, rows[1], picker, home, &palette);
    }
    draw_input(frame, rows[2], picker, &palette);
    draw_status(frame, rows[3], picker, &palette);
}

/// The list area, whichever view is active.
fn draw_view(
    frame: &mut Frame,
    area: Rect,
    picker: &mut Picker,
    home: Option<&Path>,
    palette: &Palette,
) {
    match picker.mode() {
        Mode::Palette => draw_palette(frame, area, picker, palette),
        Mode::Help => draw_help(frame, area, picker, palette),
        Mode::Health => draw_health(frame, area, picker, palette),
        Mode::Search | Mode::Nav | Mode::Prompt => {
            draw_projects(frame, area, picker, home, palette)
        }
    }
}

fn draw_projects(
    frame: &mut Frame,
    area: Rect,
    picker: &mut Picker,
    home: Option<&Path>,
    palette: &Palette,
) {
    let count = picker.total_len();
    let selected = picker.selected();

    if count == 0 {
        let text = if picker.query().trim().is_empty() {
            if picker.projects().is_empty() {
                if picker.home_enabled() {
                    "no projects indexed — type to search your home directory"
                } else {
                    "no projects indexed"
                }
            } else if !picker.show_missing() {
                "every project is missing (hidden)"
            } else {
                "no projects indexed"
            }
        } else {
            "no matches"
        };
        picker.set_list_geometry(area, 0);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(text, palette.dim()))),
            area,
        );
        return;
    }

    let (start, visible) = window(area.height as usize, count, selected);
    picker.set_list_geometry(area, start);

    let now = Utc::now();
    let project_count = picker.entries().len();
    let lines: Vec<Line> = (start..start + visible)
        .map(|position| {
            if position < project_count {
                project_row(picker, position, position == selected, home, now, palette)
            } else {
                home_row(picker, position, position == selected, home, palette)
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn project_row(
    picker: &Picker,
    position: usize,
    selected: bool,
    home: Option<&Path>,
    now: DateTime<Utc>,
    palette: &Palette,
) -> Line<'static> {
    let project = &picker.projects()[picker.entries()[position]];
    let missing = picker.is_missing(position);
    let marked = picker.marks().contains(&project.id);

    let state = if project.pinned {
        Span::styled("* ", palette.role(Role::Warn))
    } else if missing {
        Span::styled("! ", palette.role(Role::Bad))
    } else {
        Span::styled("  ", palette.dim())
    };
    let mark = if marked {
        Span::styled("▌ ", palette.role(Role::Accent))
    } else {
        Span::raw("  ")
    };

    let indices = matcher::highlight_indices(picker.query(), &project.name);
    let mut spans = vec![state, mark];
    spans.extend(highlighted(&project.name, &indices, palette.accent()));
    if project.kind != Kind::Unknown {
        spans.push(Span::styled(
            format!(" [{}]", project.kind.label()),
            palette.dim(),
        ));
    }

    let mut detail = format!("  {}", output::shorten_home(&project.path, home));
    if let Some(when) = project.last_used_at {
        detail.push_str(&format!("  ·  {}", output::relative_time(when, now)));
    }
    if missing {
        detail.push_str("  (missing)");
    }
    spans.push(Span::styled(
        detail,
        if missing {
            palette.role(Role::Bad)
        } else {
            palette.dim()
        },
    ));

    let line = Line::from(spans);
    if selected {
        line.style(Style::default().add_modifier(Modifier::REVERSED))
    } else {
        line
    }
}

/// A directory found under `$HOME`: not indexed, so the marker is `~` and
/// the row says `home`; Enter still jumps there.
fn home_row(
    picker: &Picker,
    position: usize,
    selected: bool,
    home: Option<&Path>,
    palette: &Palette,
) -> Line<'static> {
    let Some(found) = picker
        .home_matches()
        .get(position.saturating_sub(picker.entries().len()))
    else {
        return Line::default();
    };

    let indices = matcher::highlight_indices(picker.query(), &found.name);
    let mut spans = vec![Span::styled("~ ", palette.role(Role::Info))];
    spans.extend(highlighted(&found.name, &indices, palette.accent()));
    spans.push(Span::styled(
        format!("  {}  ·  home", output::shorten_home(&found.path, home)),
        palette.dim(),
    ));

    let line = Line::from(spans);
    if selected {
        line.style(Style::default().add_modifier(Modifier::REVERSED))
    } else {
        line
    }
}

fn draw_palette(frame: &mut Frame, area: Rect, picker: &mut Picker, palette: &Palette) {
    let matches = picker.palette_matches();
    let selected = picker.palette().selected;

    if matches.is_empty() {
        picker.set_list_geometry(area, 0);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "no matching action",
                palette.dim(),
            ))),
            area,
        );
        return;
    }

    let (start, visible) = window(area.height as usize, matches.len(), selected);
    picker.set_list_geometry(area, start);

    let lines: Vec<Line> = (start..start + visible)
        .map(|position| {
            let action = matches[position];
            let hint = action.hint();
            let marker = if position == selected { "▸ " } else { "  " };
            let line = Line::from(vec![
                Span::styled(marker.to_owned(), palette.accent()),
                Span::styled(action.label(), Style::default()),
                Span::styled(format!("  {hint}"), palette.dim()),
            ]);
            if position == selected {
                line.style(Style::default().add_modifier(Modifier::REVERSED))
            } else {
                line
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_help(frame: &mut Frame, area: Rect, picker: &mut Picker, palette: &Palette) {
    picker.set_list_geometry(area, 0);
    let capacity = area.height as usize;
    let start = picker
        .help_scroll()
        .min(HELP.len().saturating_sub(capacity));
    let lines: Vec<Line> = HELP
        .iter()
        .skip(start)
        .take(capacity)
        .map(|(keys, description)| {
            Line::from(vec![
                Span::styled(format!("  {keys:<14}"), palette.accent()),
                Span::styled(*description, Style::default()),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_health(frame: &mut Frame, area: Rect, picker: &mut Picker, palette: &Palette) {
    let count = picker.issues().len();
    let selected = picker.health_selected();
    if count == 0 {
        picker.set_list_geometry(area, 0);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled("no problems found", palette.dim()))),
            area,
        );
        return;
    }

    let (start, visible) = window(area.height as usize, count, selected);
    picker.set_list_geometry(area, start);
    let lines: Vec<Line> = (start..start + visible)
        .map(|position| {
            let row = &picker.issues()[position];
            let marker = if row.stale.is_some() { "! " } else { "  " };
            let mut line = Line::from(vec![
                Span::styled(
                    marker.to_owned(),
                    if row.stale.is_some() {
                        palette.role(Role::Bad)
                    } else {
                        palette.dim()
                    },
                ),
                Span::styled(crate::sanitize::text(&row.label), Style::default()),
            ]);
            if position == selected {
                line = line.style(Style::default().add_modifier(Modifier::REVERSED));
            }
            line
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_details(
    frame: &mut Frame,
    area: Rect,
    picker: &Picker,
    home: Option<&Path>,
    palette: &Palette,
) {
    let Some(project) = picker.selected_project() else {
        return;
    };
    let info = picker.details_info();

    let path = output::shorten_home(&project.path, home);
    let mut parts: Vec<String> = Vec::new();
    if !project.aliases.is_empty() {
        parts.push(format!(
            "aliases: {}",
            crate::sanitize::text(&project.aliases.join(", "))
        ));
    }
    if !project.tags.is_empty() {
        parts.push(format!(
            "tags: {}",
            crate::sanitize::text(&project.tags.join(", "))
        ));
    }
    if let Some(url) = project
        .git
        .as_ref()
        .and_then(|git| git.remote_url.as_deref())
        && let Some((owner, repo)) = crate::git::slug_from_url(url)
    {
        parts.push(crate::sanitize::text(&if owner.is_empty() {
            format!("repo: {repo}")
        } else {
            format!("repo: {owner}/{repo}")
        }));
    }
    parts.push(format!("uses: {}", project.use_count));

    let branch = info
        .filter(|info| info.id == project.id)
        .and_then(|info| info.branch.clone());
    let history = info
        .filter(|info| info.id == project.id)
        .map(|info| info.history.clone())
        .unwrap_or_default();

    let mut lines = vec![
        Line::from(Span::styled(path, palette.dim())),
        Line::from(Span::styled(parts.join("  ·  "), palette.dim())),
    ];
    // The pane keeps its fixed height: only the two newest notes fit.
    let shown_from = project.notes.len().saturating_sub(2);
    for (index, note) in project.notes.iter().enumerate().skip(shown_from) {
        lines.push(Line::from(Span::styled(
            format!("note {}: {}", index + 1, crate::sanitize::text(note)),
            palette.dim(),
        )));
    }
    // Non-git projects have no branch row: pushing an empty one only clipped
    // the notes/history below it off the fixed-height pane.
    if let Some(branch) = branch {
        lines.push(Line::from(Span::styled(
            format!("branch: {}", crate::sanitize::text(&branch)),
            palette.dim(),
        )));
    }
    if !history.is_empty() {
        let rendered = output::format_times(&history, Utc::now());
        lines.push(Line::from(Span::styled(
            format!("last jumps: {rendered}"),
            palette.dim(),
        )));
    }
    // The pane's height is fixed for the session (the inline viewport cannot
    // grow), so clip instead of letting `Paragraph` silently drop the tail,
    // and mark the clip so a hidden branch/history is not mistaken for none.
    let capacity = area.height as usize;
    if lines.len() > capacity {
        lines.truncate(capacity);
        // Only a multi-row pane can afford the marker row; a one-row pane
        // must keep its first line (the path).
        if capacity > 1
            && let Some(last) = lines.last_mut()
        {
            *last = Line::from(Span::styled("…", palette.dim()));
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_input(frame: &mut Frame, area: Rect, picker: &Picker, palette: &Palette) {
    let (prompt, text, cursor) = match picker.mode() {
        Mode::Search | Mode::Nav => (
            "> ".to_owned(),
            picker.query().to_owned(),
            picker.mode() == Mode::Search,
        ),
        Mode::Prompt => (
            picker.prompt().kind.label().to_owned(),
            picker.prompt().input.clone(),
            true,
        ),
        Mode::Palette => (": ".to_owned(), picker.palette().query.clone(), true),
        Mode::Health => ("health".to_owned(), String::new(), false),
        Mode::Help => ("help".to_owned(), String::new(), false),
    };

    // The search box and prompt inputs are renderers too.
    let text = crate::sanitize::text(&text);

    // The counter is sized to its text (a fixed 12 columns truncated
    // `created · 1/3`), and the sort label belongs to the project list only:
    // Palette, Health, and Help have no sort order.
    let count = match picker.mode() {
        Mode::Help => String::new(),
        Mode::Palette => counter_text(
            picker.palette().selected + 1,
            picker.palette_matches().len(),
            None,
        ),
        Mode::Health => counter_text(picker.health_selected() + 1, picker.issues().len(), None),
        Mode::Search | Mode::Nav | Mode::Prompt => {
            let sort =
                (picker.sort() != crate::cli::SortBy::Used).then(|| sort_label(picker.sort()));
            counter_text(picker.selected() + 1, picker.total_len(), sort)
        }
    };
    let counter_width = u16::try_from(UnicodeWidthStr::width(count.as_str())).unwrap_or(u16::MAX);
    let (input_area, counter_area) = if counter_width > 0 && counter_width < area.width {
        let columns =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(counter_width)]).split(area);
        (columns[0], Some(columns[1]))
    } else {
        (area, None)
    };

    // Long inputs scroll horizontally so the cursor stays inside the box:
    // keep the prompt and the tail of the text that fits beside it.
    let prompt_width = UnicodeWidthStr::width(prompt.as_str());
    let budget = usize::from(input_area.width).saturating_sub(prompt_width);
    let shown = visible_input(&text, budget);
    let line = Line::from(vec![
        Span::styled(prompt.clone(), palette.accent()),
        Span::raw(shown.clone()),
    ]);
    frame.render_widget(Paragraph::new(line), input_area);

    if let Some(counter_area) = counter_area {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(count, palette.dim())))
                .alignment(Alignment::Right),
            counter_area,
        );
    }

    if cursor {
        let offset = prompt_width + UnicodeWidthStr::width(shown.as_str());
        if let Some(pos) = input_cursor(input_area, offset) {
            frame.set_cursor_position(pos);
        }
    }
}

/// Renders the `position/count` counter, with the sort label in front when it
/// differs from the default order.
fn counter_text(position: usize, count: usize, sort: Option<&str>) -> String {
    if count == 0 {
        return "0/0".to_owned();
    }
    match sort {
        Some(label) => format!("{label} · {position}/{count}"),
        None => format!("{position}/{count}"),
    }
}

/// The longest suffix of `text` that fits in `budget` display columns.
fn visible_input(text: &str, budget: usize) -> String {
    if UnicodeWidthStr::width(text) <= budget {
        return text.to_owned();
    }
    let mut used = 0;
    let mut start = text.len();
    for (index, character) in text.char_indices().rev() {
        let width = UnicodeWidthChar::width(character).unwrap_or(0);
        if used + width > budget {
            break;
        }
        used += width;
        start = index;
    }
    text[start..].to_owned()
}

/// Computes the cursor position inside `column`, or `None` when the column has
/// no width (so a narrow bordered frame never places the cursor on the border).
fn input_cursor(column: Rect, offset: usize) -> Option<(u16, u16)> {
    if column.width == 0 {
        return None;
    }
    let x = column
        .x
        .saturating_add(u16::try_from(offset).unwrap_or(u16::MAX))
        .min(column.right().saturating_sub(1));
    Some((x, column.y))
}

fn draw_status(frame: &mut Frame, area: Rect, picker: &Picker, palette: &Palette) {
    if let Some(confirm) = picker.confirm() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                crate::sanitize::text(&confirm.message),
                palette.role(Role::Warn),
            ))),
            area,
        );
        return;
    }

    let line = match picker.status() {
        Some(status) => Line::from(Span::styled(
            crate::sanitize::text(&status.text),
            if status.error {
                palette.role(Role::Bad)
            } else {
                palette.role(Role::Good)
            },
        )),
        None => Line::from(Span::styled(hint(picker.mode()), palette.dim())),
    };
    frame.render_widget(Paragraph::new(line), area);
}

fn hint(mode: Mode) -> &'static str {
    match mode {
        Mode::Search => {
            "type to filter · ↑/↓ move · tab: list mode · enter jump · ^p pin · ^a add · ^x remove · ^space palette · esc cancel"
        }
        Mode::Nav => {
            "j/k move · g/G ends · m mark · enter jump · ^p pin · ^a add · ^x remove · : palette · ? help · esc cancel"
        }
        Mode::Prompt => "enter: apply · esc: back",
        Mode::Palette => "type to filter actions (no j/k) · j/k move · enter: run · esc: close",
        Mode::Help => "j/k scroll · esc: back",
        Mode::Health => "j/k move · enter: relocate · x: remove · r: re-check · esc: back",
    }
}

/// The scrolling window `(start, rows)` around `selected` for `count` rows in
/// `height` lines.
fn window(height: usize, count: usize, selected: usize) -> (usize, usize) {
    if count <= height {
        return (0, count);
    }
    let start = selected
        .saturating_sub(height / 2)
        .min(count.saturating_sub(height));
    (start, height)
}

/// Splits `text` into `(chunk, matched)` runs so the matched characters can
/// be styled without breaking the rest apart.
fn highlight_runs(text: &str, indices: &[usize]) -> Vec<(String, bool)> {
    if indices.is_empty() {
        return vec![(text.to_owned(), false)];
    }
    let matched: HashSet<usize> = indices.iter().copied().collect();
    let mut runs: Vec<(String, bool)> = Vec::new();
    let mut chunk = String::new();
    let mut is_match = false;
    for (position, ch) in text.chars().enumerate() {
        let now = matched.contains(&position);
        if now != is_match {
            if !chunk.is_empty() {
                runs.push((std::mem::take(&mut chunk), is_match));
            }
            is_match = now;
        }
        chunk.push(ch);
    }
    if !chunk.is_empty() {
        runs.push((chunk, is_match));
    }
    runs
}

fn highlighted(text: &str, indices: &[usize], accent: Style) -> Vec<Span<'static>> {
    highlight_runs(text, indices)
        .into_iter()
        .map(|(chunk, matched)| {
            // Names can come from a planted index; the highlight indices align
            // with the raw text, so escape chunk by chunk.
            let chunk = crate::sanitize::text(&chunk);
            if matched {
                Span::styled(chunk, accent)
            } else {
                Span::raw(chunk)
            }
        })
        .collect()
}

struct Palette {
    color: bool,
    theme: &'static Theme,
}

impl Palette {
    fn accent(&self) -> Style {
        if self.color {
            self.role(Role::Accent).add_modifier(Modifier::BOLD)
        } else {
            Style::new().add_modifier(Modifier::BOLD)
        }
    }

    fn dim(&self) -> Style {
        if self.color {
            self.role(Role::Dim)
        } else {
            Style::new().add_modifier(Modifier::DIM)
        }
    }

    fn border(&self) -> Style {
        if self.color {
            self.role(Role::Border)
        } else {
            Style::new().add_modifier(Modifier::DIM)
        }
    }

    /// A themed foreground; colorless output leaves the cell alone.
    fn role(&self, role: Role) -> Style {
        match (self.color, self.theme.tui(role)) {
            (true, Some(color)) => Style::new().fg(color),
            _ => Style::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlight_runs_group_matched_characters() {
        assert_eq!(
            highlight_runs("overdosecd", &[0, 2, 3]),
            vec![
                ("o".to_owned(), true),
                ("v".to_owned(), false),
                ("er".to_owned(), true),
                ("dosecd".to_owned(), false),
            ]
        );
        assert_eq!(highlight_runs("ods", &[]), vec![("ods".to_owned(), false)]);
        assert_eq!(
            highlight_runs("abc", &[0, 1, 2]),
            vec![("abc".to_owned(), true)]
        );
    }

    #[test]
    fn scrolling_window_centers_and_clamps() {
        assert_eq!(window(10, 3, 0), (0, 3), "everything fits");
        assert_eq!(window(2, 100, 0), (0, 2));
        assert_eq!(
            window(2, 100, 50),
            (49, 2),
            "height 2 cannot center; the selection stays visible"
        );
        assert_eq!(window(2, 100, 99), (98, 2), "clamped to the end");
    }

    fn test_picker() -> Picker {
        let project = crate::project::Project::for_test("alpha", "/tmp/alpha");
        Picker::new(vec![project], crate::matcher::MatcherConfig::DEFAULT)
    }

    #[test]
    fn a_normal_frame_draws_the_border_and_the_list() {
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        let mut picker = test_picker();
        terminal
            .draw(|frame| draw(frame, &mut picker, None, false, true))
            .expect("draw");
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("alpha"), "the list is drawn");
        assert!(text.contains('┌'), "the border is drawn");
    }

    #[test]
    fn a_tiny_frame_drops_the_border_but_keeps_the_status() {
        let backend = ratatui::backend::TestBackend::new(10, 4);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        let mut picker = test_picker();
        picker.set_status("remove `alpha`? y/N".to_owned(), false);
        terminal
            .draw(|frame| draw(frame, &mut picker, None, false, true))
            .expect("draw");
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(!text.contains('┌'), "the border is dropped at four rows");
        assert!(text.contains("remove"), "the status stays visible");
    }

    #[test]
    fn hints_cover_every_mode() {
        for mode in [
            Mode::Search,
            Mode::Nav,
            Mode::Prompt,
            Mode::Palette,
            Mode::Help,
            Mode::Health,
        ] {
            assert!(!hint(mode).is_empty(), "{mode:?}");
        }
    }

    fn draw_text(picker: &mut Picker, width: u16, height: u16, border: bool) -> String {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| draw(frame, picker, None, false, border))
            .expect("draw");
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn non_git_details_show_both_notes_without_a_blank_branch_row() {
        let mut project = crate::project::Project::for_test("alpha", "/tmp/alpha");
        project.notes = vec!["first note".to_owned(), "second note".to_owned()];
        let mut picker = Picker::new(vec![project], crate::matcher::MatcherConfig::DEFAULT);
        // Toggle the details pane through the palette.
        picker.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Tab,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        picker.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Char(':'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        for ch in "details".chars() {
            picker.handle_key(ratatui::crossterm::event::KeyEvent::new(
                ratatui::crossterm::event::KeyCode::Char(ch),
                ratatui::crossterm::event::KeyModifiers::NONE,
            ));
        }
        picker.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Enter,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        let text = draw_text(&mut picker, 80, 24, false);
        assert!(text.contains("note 1: first note"), "{text}");
        assert!(text.contains("note 2: second note"), "{text}");
        assert!(text.contains("uses: 0"), "{text}");
    }

    #[test]
    fn input_counter_is_sized_to_its_text_and_only_projects_show_the_sort() {
        let mut picker = test_picker();
        // Sort by created: the counter text is 13 columns wide.
        picker.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Tab,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        picker.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Char(':'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        for ch in "created".chars() {
            picker.handle_key(ratatui::crossterm::event::KeyEvent::new(
                ratatui::crossterm::event::KeyCode::Char(ch),
                ratatui::crossterm::event::KeyModifiers::NONE,
            ));
        }
        picker.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Enter,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        let text = draw_text(&mut picker, 80, 24, false);
        assert!(
            text.contains("created · 1/1"),
            "counter not truncated: {text}"
        );

        // The palette shows its own index counter without the sort label.
        picker.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Char(':'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        let text = draw_text(&mut picker, 80, 24, false);
        assert!(!text.contains("created · "), "sort label leaked: {text}");

        // Health view: same.
        picker.set_issues(vec![]);
        let text = draw_text(&mut picker, 80, 24, false);
        assert!(!text.contains("created · "), "sort label leaked: {text}");
        assert!(text.contains("0/0"), "{text}");
    }

    #[test]
    fn long_inputs_scroll_horizontally_to_show_the_tail() {
        let mut picker = test_picker();
        picker.set_query("abcdefghijklmnopqrstuvwxyz".to_owned());
        let text = draw_text(&mut picker, 20, 24, false);
        assert!(
            text.contains("lmnopqrstuvwxyz"),
            "tail must scroll into view: {text}"
        );
        assert!(!text.contains("abcdefgh"), "head scrolls off: {text}");
    }

    #[test]
    fn a_one_row_or_two_column_frame_still_shows_an_armed_confirmation() {
        let mut picker = test_picker();
        picker.ask_remove();

        // Width 2: the border is dropped instead of leaving a zero-width status.
        let text = draw_text(&mut picker, 2, 5, true);
        assert!(text.contains("re"), "confirmation must be visible: {text}");

        // Height 1: the status row is the one row drawn.
        let text = draw_text(&mut picker, 40, 1, true);
        assert!(
            text.contains("remove `alpha`? y/N"),
            "confirmation must be visible at one row: {text}"
        );
    }

    #[test]
    fn help_view_scrolls_to_the_last_lines() {
        let mut picker = test_picker();
        picker.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Tab,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        picker.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Char('?'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        let text = draw_text(&mut picker, 80, 10, false);
        assert!(text.contains("half-page moves"), "{text}");
        assert!(!text.contains("answer a confirmation"), "{text}");

        picker.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Char('G'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        let text = draw_text(&mut picker, 80, 10, false);
        assert!(text.contains("answer a confirmation"), "{text}");
    }

    #[test]
    fn narrow_bordered_frame_does_not_place_cursor_on_left_border() {
        use ratatui::backend::Backend;

        assert_eq!(input_cursor(Rect::new(1, 3, 0, 1), 2), None);
        assert_eq!(input_cursor(Rect::new(1, 3, 4, 1), 99), Some((4, 3)));

        let backend = ratatui::backend::TestBackend::new(12, 6);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        let mut picker = test_picker();
        terminal
            .draw(|frame| draw(frame, &mut picker, None, false, true))
            .expect("draw");
        let pos = terminal.backend_mut().get_cursor_position().expect("pos");
        assert_ne!(
            pos,
            ratatui::layout::Position { x: 0, y: 3 },
            "cursor must never land on the left border of the input row: {pos:?}"
        );
    }
}
