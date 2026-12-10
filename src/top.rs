use crate::cmd;
use crate::git::{short, Repo};
use anyhow::{bail, Result};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, List, ListState, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use serde_json::Value;
use std::io::IsTerminal;
use std::time::Duration;

const KEYS: &str = "j/k move  c claim  r retry  f fixer  x cancel  p pause/resume  q quit";

#[derive(Default)]
struct View {
    status: Value,
    /// `status <id>` of the selected row.
    detail: Value,
    selected: usize,
    message: String,
    /// The item `x` was pressed on: the next key decides.
    confirm_cancel: Option<String>,
}

struct Row {
    id: String,
    failed: bool,
    text: String,
}

#[derive(Debug, PartialEq)]
enum Request {
    Quit,
    Claim(String),
    Retry(String),
    Fix(String),
    Cancel(String),
    Pause,
    Resume,
}

/// The queue for a person: live, with the selected item's failure card and keys to act on it.
pub fn top(repo: &Repo) -> Result<()> {
    if !std::io::stdout().is_terminal() {
        bail!("top needs a terminal: use git runway status");
    }
    let mut terminal = ratatui::init();
    let result = run(repo, &mut terminal);
    ratatui::restore();
    result
}

fn run(repo: &Repo, terminal: &mut DefaultTerminal) -> Result<()> {
    let mut view = View::default();
    loop {
        refresh(repo, &mut view)?;
        terminal.draw(|frame| draw(frame, &view))?;
        if !event::poll(Duration::from_secs(1))? {
            continue;
        }
        let Event::Key(key) = event::read()? else { continue };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        view.message = match on_key(&mut view, key) {
            None => continue,
            Some(Request::Quit) => return Ok(()),
            Some(request) => act(repo, request).unwrap_or_else(|error| format!("{error:#}")),
        };
    }
}

fn refresh(repo: &Repo, view: &mut View) -> Result<()> {
    let before = rows(&view.status).into_iter().nth(view.selected).map(|row| row.id);
    view.status = cmd::status(repo, None)?;
    let rows = rows(&view.status);
    // The list moves under the cursor as items land: stay on the same item, not the same line.
    let same_item = rows.iter().position(|row| Some(&row.id) == before.as_ref());
    view.selected = same_item.unwrap_or(view.selected).min(rows.len().saturating_sub(1));
    view.detail = match rows.get(view.selected) {
        // It may have landed between the two reads: the next refresh drops the row.
        Some(row) => cmd::status(repo, Some(row.id.clone())).unwrap_or_default(),
        None => Value::Null,
    };
    Ok(())
}

fn act(repo: &Repo, request: Request) -> Result<String> {
    Ok(match request {
        Request::Claim(id) => format!("claimed {id} as {}", cmd::claim(repo, Some(&id))?["claimed_by"].as_str().unwrap_or_default()),
        Request::Retry(id) => {
            cmd::retry(repo, &id)?;
            format!("queued {id} again")
        }
        Request::Fix(id) => format!("fixer started on {id}, log: {}", cmd::fix(repo, &id)?["log"].as_str().unwrap_or_default()),
        Request::Cancel(id) => {
            cmd::cancel(repo, &id)?;
            format!("cancelled {id}")
        }
        Request::Pause => {
            cmd::pause(repo, None)?;
            "paused".into()
        }
        Request::Resume => {
            cmd::resume(repo)?;
            "resumed".into()
        }
        Request::Quit => unreachable!("handled by the caller"),
    })
}

fn on_key(view: &mut View, key: KeyEvent) -> Option<Request> {
    if let Some(id) = view.confirm_cancel.take() {
        return (key.code == KeyCode::Char('y')).then_some(Request::Cancel(id));
    }
    let rows = rows(&view.status);
    let selected = rows.get(view.selected);
    let failed = selected.filter(|row| row.failed).map(|row| row.id.clone());
    match key.code {
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Some(Request::Quit),
        KeyCode::Char('q') | KeyCode::Esc => Some(Request::Quit),
        KeyCode::Down | KeyCode::Char('j') => {
            view.selected = (view.selected + 1).min(rows.len().saturating_sub(1));
            None
        }
        KeyCode::Up | KeyCode::Char('k') => {
            view.selected = view.selected.saturating_sub(1);
            None
        }
        KeyCode::Char('c') => failed.map(Request::Claim),
        KeyCode::Char('r') => failed.map(Request::Retry),
        KeyCode::Char('f') => failed.map(Request::Fix),
        KeyCode::Char('x') => {
            view.confirm_cancel = selected.map(|row| row.id.clone());
            None
        }
        KeyCode::Char('p') if view.status["paused"].is_null() => Some(Request::Pause),
        KeyCode::Char('p') => Some(Request::Resume),
        _ => None,
    }
}

fn draw(frame: &mut Frame, view: &View) {
    let status = &view.status;
    let heights = [Constraint::Length(1), Constraint::Min(4), Constraint::Length(7), Constraint::Length(2)];
    let [header, body, recent, footer] = Layout::vertical(heights).areas(frame.area());
    let [items, detail] = Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)]).areas(body);

    let state = match (status["paused"].as_str(), status["draining"] == true) {
        (Some(reason), _) => format!("PAUSED: {reason}"),
        (None, true) => "draining".to_string(),
        (None, false) => "idle".to_string(),
    };
    let title = format!("git-runway  {} @ {}  {state}", text(&status["target"]), short(&text(&status["tip"])));
    frame.render_widget(Paragraph::new(title).style(Style::new().add_modifier(Modifier::BOLD)), header);

    let rows = rows(status);
    let list = List::new(rows.iter().map(|row| row.text.as_str()))
        .block(Block::bordered().title(format!("Items ({})", rows.len())))
        .highlight_symbol("> ")
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    let mut cursor = ListState::default().with_selected((!rows.is_empty()).then_some(view.selected));
    frame.render_stateful_widget(list, items, &mut cursor);

    let card = Paragraph::new(detail_lines(&view.detail).join("\n")).wrap(Wrap { trim: false });
    frame.render_widget(card.block(Block::bordered().title("Selected")), detail);
    frame.render_widget(Paragraph::new(recent_lines(status).join("\n")).block(Block::bordered().title("Recent")), recent);

    let prompt = match &view.confirm_cancel {
        Some(id) => format!("cancel {id}? y cancels it, any other key keeps it"),
        None => view.message.clone(),
    };
    frame.render_widget(Paragraph::new(format!("{KEYS}\n{prompt}")), footer);
}

/// The selectable rows: the queue in landing order, then the failures.
fn rows(status: &Value) -> Vec<Row> {
    let mut rows = vec![];
    for row in status["queue"].as_array().into_iter().flatten() {
        let on = row["blocked_on"].as_str().map(|on| format!(" on {on}")).unwrap_or_default();
        let line = format!("{}  {}{on}  {}s  {}", text(&row["id"]), text(&row["state"]), row["age_s"], text(&row["by"]));
        rows.push(Row { id: text(&row["id"]), failed: false, text: line });
    }
    for row in status["failed"].as_array().into_iter().flatten() {
        let owner = row["claimed_by"].as_str().map(|by| format!("  claimed by {by}")).unwrap_or_default();
        let line = format!("{}  failed: {}{owner}", text(&row["id"]), text(&row["reason"]));
        rows.push(Row { id: text(&row["id"]), failed: true, text: line });
    }
    rows
}

fn detail_lines(detail: &Value) -> Vec<String> {
    if detail.is_null() {
        return vec!["nothing queued, nothing failed".into()];
    }
    let (card, item) = (&detail["card"], &detail["item"]);
    let mut lines = vec![format!("{}  {}", text(&detail["id"]), text(&detail["state"]))];
    let fields = [
        ("summary", &card["summary"]),
        ("fix", &card["fix"]),
        ("log", &card["log"]),
        ("claimed by", &detail["claimed_by"]),
        ("blocked on", &detail["blocked_on"]),
        ("head", &item["head"]),
        ("by", &item["by"]),
    ];
    for (label, value) in fields {
        if let Some(value) = value.as_str() {
            lines.push(format!("{label}: {value}"));
        }
    }
    if let Some(tail) = card["tail"].as_str() {
        lines.push(String::new());
        lines.extend(tail.lines().map(String::from));
    }
    lines
}

fn recent_lines(status: &Value) -> Vec<String> {
    let mut lines = vec![];
    for event in status["recent"].as_array().into_iter().flatten() {
        let landed: Vec<String> = event["landed"].as_array().into_iter().flatten().map(text).collect();
        let failed = event["failed"].as_str().map(|id| format!("  failed: {id} ({})", text(&event["reason"]))).unwrap_or_default();
        lines.push(format!("landed: [{}]{failed}  {} gate runs", landed.join(", "), event["runs"]));
    }
    lines
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or("-").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use serde_json::json;

    fn view() -> View {
        View {
            status: json!({
                "target": "main",
                "tip": "0123456789abcdef",
                "paused": "main is red",
                "draining": false,
                "queue": [{ "id": "child", "state": "blocked", "blocked_on": "parent", "by": "a1", "age_s": 7 }],
                "failed": [{ "id": "parent", "reason": "gate_failed", "summary": "gate `test` exited with code 1", "claimed_by": "a2" }],
                "recent": [{ "landed": ["x", "y"], "failed": "parent", "reason": "gate:test", "runs": 3 }],
            }),
            detail: json!({
                "id": "parent",
                "state": "failed",
                "card": { "summary": "gate `test` exited with code 1", "fix": "commit a fix", "tail": "line one\n\u{1b}[31mBROKEN is present" },
            }),
            selected: 1,
            ..Default::default()
        }
    }

    fn screen(view: &View) -> String {
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| draw(frame, view)).unwrap();
        let cells = &terminal.backend().buffer().content;
        let lines: Vec<String> = cells.chunks(120).map(|line| line.iter().map(|cell| cell.symbol()).collect()).collect();
        lines.join("\n")
    }

    fn press(view: &mut View, key: char) -> Option<Request> {
        on_key(view, KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE))
    }

    #[test]
    fn shows_the_pause_the_items_the_selected_card_and_the_keys() {
        let screen = screen(&view());
        for expected in [
            "main @ 01234567  PAUSED: main is red",
            "child  blocked on parent  7s  a1",
            "> parent  failed: gate_failed  claimed by a2",
            "summary: gate `test` exited with code 1",
            "fix: commit a fix",
            "line one",
            "landed: [x, y]  failed: parent (gate:test)  3 gate runs",
            "x cancel",
        ] {
            assert!(screen.contains(expected), "missing {expected:?} in:\n{screen}");
        }
        assert!(!screen.contains('\u{1b}'), "an escape code from gate output reached the terminal");
    }

    #[test]
    fn keys_act_on_the_selected_row_and_cancel_asks_first() {
        let mut view = view();
        assert_eq!(press(&mut view, 'c'), Some(Request::Claim("parent".into())));
        assert_eq!(press(&mut view, 'r'), Some(Request::Retry("parent".into())));
        assert_eq!(press(&mut view, 'f'), Some(Request::Fix("parent".into())));
        assert_eq!(press(&mut view, 'p'), Some(Request::Resume));

        assert_eq!((press(&mut view, 'j'), view.selected), (None, 1), "moved past the last row");
        assert_eq!((press(&mut view, 'k'), view.selected), (None, 0));
        assert_eq!(press(&mut view, 'r'), None, "retry is only for a failed item");

        assert_eq!(press(&mut view, 'x'), None);
        assert!(screen(&view).contains("cancel child? y cancels it"));
        assert_eq!(press(&mut view, 'n'), None);
        assert_eq!(press(&mut view, 'y'), None, "a stale y must not cancel");
        press(&mut view, 'x');
        assert_eq!(press(&mut view, 'y'), Some(Request::Cancel("child".into())));

        view.status["paused"] = Value::Null;
        assert_eq!(press(&mut view, 'p'), Some(Request::Pause));
        assert_eq!(press(&mut view, 'q'), Some(Request::Quit));
        assert_eq!(on_key(&mut view, KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)), Some(Request::Quit));
    }
}
