//! Screen reader support for interactive search, through [molerat](https://github.com/orhun/molerat).
//!
//! When atuin runs in a pane of the Box terminal, every frame is also published as an
//! accessibility tree whose semantic focus follows atuin's own selection. Box forwards
//! VoiceOver's actions back here: focusing a result selects it, and clicking a result accepts
//! it exactly like Enter does (running or returning it, depending on `enter_accept`).
//!
//! Set `ATUIN_A11Y_DUMP=/path` to write an outline of each published tree to that file.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use atuin_client::history::History;
use atuin_client::settings::{FilterMode, SearchMode, Settings};
use jiff::{SignedDuration, Timestamp};
use molerat::Molerat;
use molerat::accesskit::{Action, ActionData, NodeId, TreeUpdate};
use tokio::sync::Notify;

use super::super::inspector::Stats as InspectorStats;
use super::super::inspector::browser::{View as InspectorView, spoken_guide};
use super::State;

/// What a screen reader asked for, applied by the interactive loop on its own thread.
#[derive(Debug)]
pub enum Request {
    /// Select the result at this index.
    Select(usize),
    /// Accept the result at this index, as Enter would.
    Accept(usize),
    /// Replace the search query; `None` for a malformed request, which is ignored.
    SetQuery(Option<String>),
}

pub struct A11y {
    molerat: Molerat<Request>,
    wake: Arc<Notify>,
    dump: Option<PathBuf>,
}

impl A11y {
    pub fn new() -> Self {
        let molerat = Molerat::new_box("Atuin history search");
        let wake = Arc::new(Notify::new());
        let waker = Arc::clone(&wake);
        molerat.set_waker(move || waker.notify_one());
        Self {
            molerat,
            wake,
            dump: std::env::var_os("ATUIN_A11Y_DUMP").map(PathBuf::from),
        }
    }

    /// Notified whenever a screen reader request is waiting in [`A11y::requests`].
    pub fn wake(&self) -> Arc<Notify> {
        Arc::clone(&self.wake)
    }

    pub fn requests(&mut self) -> Vec<Request> {
        self.molerat.messages().collect()
    }

    pub fn publish(
        &mut self,
        app: &State,
        results: &[History],
        stats: Option<&InspectorStats>,
        inspecting: Option<&History>,
        settings: &Settings,
    ) {
        self.molerat.publish(|ui| {
            let now = (app.now)();
            let selected = app.results_state.selected();
            let searching = app.tab_index == 0;

            ui.text("help", help(app, settings));

            let label = format!(
                "Search history, filter: {}, mode: {}",
                filter_name(app.search.filter_mode),
                search_mode_name(app.search_mode()),
            );
            ui.text_input("search", label, app.search.input.as_str())
                .focused(searching && results.is_empty())
                .on_action(Action::SetValue, |request| {
                    Request::SetQuery(match request.data.as_ref() {
                        Some(ActionData::Value(value)) => Some(value.to_string()),
                        _ => None,
                    })
                });

            ui.status("count", count(results.len()));

            if searching {
                let start = app.results_state.offset();
                let end = (start + app.results_state.max_entries()).min(results.len());
                let total = results.len();
                ui.list_box("results", "Results", |ui| {
                    for (index, entry) in results.iter().enumerate().take(end).skip(start) {
                        ui.list_box_option(entry.id.to_string(), describe(entry, now))
                            .with_accesskit(|node| node.set_position_in_set(index + 1))
                            .selected(index == selected)
                            .focused(index == selected)
                            .on_focus(move || Request::Select(index))
                            .on_click(move || Request::Accept(index));
                    }
                })
                .with_accesskit(|node| node.set_size_of_set(total));
            } else {
                inspector(ui, app, results, stats, inspecting, now);
            }
        });

        if let Some(path) = &self.dump
            && let Some(update) = self.molerat.last_update()
        {
            let _ = fs_err::write(path, outline(update));
        }
    }
}

fn inspector(
    ui: &mut molerat::Ui<'_, Request>,
    app: &State,
    results: &[History],
    stats: Option<&InspectorStats>,
    inspecting: Option<&History>,
    now: Timestamp,
) {
    let browser = &app.inspecting_state.browser;
    let view = match browser.view {
        InspectorView::Runs => "runs",
        InspectorView::Session => "session",
        InspectorView::Stats => "stats",
        InspectorView::Output => "output",
    };
    let entry = inspecting.or_else(|| results.get(app.results_state.selected()));
    let (position, runs) = browser.list_position();
    let has_runs =
        entry.is_some() && matches!(browser.view, InspectorView::Runs | InspectorView::Session);

    ui.group("inspector", format!("Inspector, {view}"), |ui| {
        let Some(entry) = entry else {
            ui.text("empty", "Nothing to inspect");
            return;
        };
        ui.text("command", describe(entry, now));
        match browser.view {
            InspectorView::Stats => {
                for (label, value) in stats.into_iter().flat_map(InspectorStats::metrics) {
                    ui.text(label, format!("{label}: {value}"));
                }
            }
            InspectorView::Runs | InspectorView::Session => {
                let label = if browser.view == InspectorView::Runs {
                    "Runs of this command"
                } else {
                    "Commands in this session"
                };
                ui.list_box("runs", label, |ui| {
                    for (index, run) in browser.spoken_runs(home_relative).enumerate() {
                        ui.list_box_option(index.to_string(), run)
                            .selected(index == position)
                            .focused(index == position);
                    }
                });
            }
            InspectorView::Output => {
                ui.text("output", format!("Output, line {} of {runs}", position + 1));
            }
        }
    })
    .focused(!has_runs || runs == 0);
}

fn help(app: &State, settings: &Settings) -> String {
    if app.tab_index == 0 {
        let enter = if settings.enter_accept {
            "run"
        } else {
            "edit"
        };
        format!("Escape: exit, Tab: edit, Enter: {enter}, Control O: inspect")
    } else {
        spoken_guide(app.inspecting_state.browser.view, &app.inspecting_state.bindings)
    }
}

fn count(len: usize) -> String {
    match len {
        0 => "No results".to_string(),
        1 => "1 result".to_string(),
        n => format!("{n} results"),
    }
}

/// A result as one sentence, e.g. "cargo build, 2 minutes ago, took 3 seconds, in ~/box, exit 0".
fn describe(entry: &History, now: Timestamp) -> String {
    let mut text = entry.command.trim().to_string();
    let _ = write!(text, ", {}", ago(now.duration_since(entry.timestamp)));
    if entry.duration >= 0 {
        let _ = write!(text, ", took {}", amount(SignedDuration::from_nanos(entry.duration)));
    }
    if !entry.cwd.is_empty() {
        let _ = write!(text, ", in {}", home_relative(&entry.cwd));
    }
    match entry.exit {
        0 => text.push_str(", exit 0"),
        n if n < 0 => text.push_str(", exit unknown"),
        n => {
            let _ = write!(text, ", failed, exit {n}");
        }
    }
    text
}

fn ago(elapsed: SignedDuration) -> String {
    if elapsed.as_secs() < 1 {
        "just now".to_string()
    } else {
        format!("{} ago", amount(elapsed))
    }
}

/// The largest whole unit of a duration, spelled out.
fn amount(duration: SignedDuration) -> String {
    let secs = duration.as_secs().max(0);
    let (n, unit) = match secs {
        0 => (duration.subsec_millis().max(0).into(), "millisecond"),
        1..60 => (secs, "second"),
        60..3_600 => (secs / 60, "minute"),
        3_600..86_400 => (secs / 3_600, "hour"),
        86_400..2_592_000 => (secs / 86_400, "day"),
        2_592_000..31_536_000 => (secs / 2_592_000, "month"),
        _ => (secs / 31_536_000, "year"),
    };
    if n == 1 {
        format!("1 {unit}")
    } else {
        format!("{n} {unit}s")
    }
}

fn home_relative(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && path.starts_with(&home) => {
            format!("~{}", &path[home.len()..])
        }
        _ => path.to_string(),
    }
}

fn filter_name(mode: FilterMode) -> &'static str {
    match mode {
        FilterMode::Global => "global",
        FilterMode::Host => "this host",
        FilterMode::Session => "this session",
        FilterMode::Directory => "this directory",
        FilterMode::Workspace => "this workspace",
        FilterMode::SessionPreload => "this session and earlier",
    }
}

fn search_mode_name(mode: SearchMode) -> &'static str {
    match mode {
        SearchMode::Prefix => "prefix",
        SearchMode::FullText => "full text",
        SearchMode::Fuzzy => "fuzzy",
        SearchMode::DaemonFuzzy => "daemon fuzzy",
    }
}

/// An indented outline of a published tree, for debugging without a screen reader.
fn outline(update: &TreeUpdate) -> String {
    fn walk(update: &TreeUpdate, id: NodeId, depth: usize, out: &mut String) {
        let Some((_, node)) = update.nodes.iter().find(|(node_id, _)| *node_id == id) else {
            return;
        };
        let _ = write!(out, "{:indent$}{:?}", "", node.role(), indent = depth * 2);
        if let Some(label) = node.label() {
            let _ = write!(out, " label={label:?}");
        }
        if let Some(value) = node.value() {
            let _ = write!(out, " value={value:?}");
        }
        if let Some(position) = node.position_in_set() {
            let _ = write!(out, " pos={position}");
        }
        if let Some(size) = node.size_of_set() {
            let _ = write!(out, " size={size}");
        }
        if node.is_selected() == Some(true) {
            out.push_str(" [selected]");
        }
        if update.focus == id {
            out.push_str(" [FOCUS]");
        }
        if node.live().is_some() {
            out.push_str(" [live]");
        }
        out.push('\n');
        for child in node.children() {
            walk(update, *child, depth + 1, out);
        }
    }

    let mut out = String::new();
    if let Some(tree) = &update.tree {
        walk(update, tree.root, 0, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_are_spoken() {
        assert_eq!(amount(SignedDuration::from_millis(120)), "120 milliseconds");
        assert_eq!(amount(SignedDuration::from_secs(1)), "1 second");
        assert_eq!(amount(SignedDuration::from_secs(150)), "2 minutes");
        assert_eq!(amount(SignedDuration::from_hours(49)), "2 days");
    }
}
