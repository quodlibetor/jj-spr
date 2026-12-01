/*
 * Copyright (c) Radical HQ Limited
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! What `jj spr diff` prints once a run is over: one row per change, then what
//! else the run did, then the links to the pull requests it opened.
//!
//! A run plans every change before it pushes anything and then talks to GitHub
//! in a few rounds for the whole stack, so a line per change as it happened
//! would arrive all at once and out of the order the stack reads in. What is
//! printed while the run works is a line per phase, and anything that needs
//! reading before the run goes on — a warning, a prompt; everything else is
//! gathered here and printed together.

use tabled::{builder::Builder, settings::Style};

use crate::{error::Result, output::output};

/// What became of one change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing to push and nothing to change on GitHub.
    UpToDate,
    /// Nothing to push, but the pull request's title and body were rewritten.
    MessageUpdated,
    /// Nothing to push, but the stack section in the body was rewritten.
    SectionUpdated,
    /// The branch was pushed; `rebased` where the change moved onto a newer
    /// master branch rather than only being amended.
    Updated {
        rebased: bool,
    },
    Created {
        draft: bool,
    },
    /// The run asked GitHub for this change's pull request and was refused.
    Failed,
    /// Planned, but the run stopped before pushing anything.
    NotPushed,
    WouldUpdate,
    WouldUpdateMessage,
    WouldUpdateSection,
    WouldCreate {
        draft: bool,
    },
}

impl Outcome {
    fn describe(self) -> &'static str {
        match self {
            Self::UpToDate => "up to date",
            Self::MessageUpdated => "message updated",
            Self::SectionUpdated => "stack section updated",
            Self::Updated { rebased: false } => "updated",
            Self::Updated { rebased: true } => "updated (rebased)",
            Self::Created { draft: false } => "created",
            Self::Created { draft: true } => "created, draft",
            Self::Failed => "failed",
            Self::NotPushed => "not pushed",
            Self::WouldUpdate => "would update",
            Self::WouldUpdateMessage => "would update message",
            Self::WouldUpdateSection => "would update stack section",
            Self::WouldCreate { draft: false } => "would create",
            Self::WouldCreate { draft: true } => "would create, draft",
        }
    }
}

/// One change's line in the table.
#[derive(Debug, Clone)]
pub struct Row {
    pub change: String,
    pub title: String,
    pub pull_request: Option<u64>,
    pub outcome: Outcome,
    /// The branch the pull request is (or would be) based on.
    pub base: String,
}

/// The report a run prints when it is over.
#[derive(Debug, Default)]
pub struct Report {
    pub rows: Vec<Row>,
    /// What else the run did, or would do, worth saying: a retarget, a deleted
    /// branch, a GitHub stack registered.
    notes: Vec<(&'static str, String)>,
    /// The pull requests the run opened.
    links: Vec<String>,
}

impl Report {
    pub fn note(&mut self, icon: &'static str, text: impl Into<String>) {
        self.notes.push((icon, text.into()));
    }

    pub fn link(&mut self, url: String) {
        self.links.push(url);
    }

    pub fn row_for(&mut self, number: u64) -> Option<&mut Row> {
        self.rows
            .iter_mut()
            .find(|row| row.pull_request == Some(number))
    }

    pub fn print(&self) -> Result<()> {
        let term = console::Term::stdout();
        term.write_line("")?;

        if !self.rows.is_empty() {
            term.write_line(&self.table())?;
        }

        if !self.notes.is_empty() {
            term.write_line("")?;
            for (icon, text) in &self.notes {
                output(icon, text)?;
            }
        }

        if !self.links.is_empty() {
            term.write_line("")?;
            for link in &self.links {
                term.write_line(&format!("  {link}"))?;
            }
        }

        Ok(())
    }

    fn table(&self) -> String {
        let mut builder = Builder::default();
        builder.push_record(["CHANGE", "PR", "RESULT", "BASE", "TITLE"]);

        for row in &self.rows {
            builder.push_record([
                row.change.clone(),
                row.pull_request
                    .map(|number| format!("#{number}"))
                    .unwrap_or_else(|| "new".to_string()),
                row.outcome.describe().to_string(),
                row.base.clone(),
                truncate(&row.title, 50),
            ]);
        }

        let mut table = builder.build();
        table.with(Style::blank());

        table.to_string()
    }
}

/// `text` cut to `width` characters, marked where it was cut.
fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }

    let mut cut: String = text.chars().take(width - 1).collect();
    cut.push('…');
    cut
}

/// Say that a phase of the run is starting. Its end needs no line of its own:
/// the next phase, or the report, says it is over.
pub fn phase(icon: &str, text: &str) -> Result<()> {
    output(icon, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(change: &str, pull_request: Option<u64>, outcome: Outcome) -> Row {
        Row {
            change: change.to_string(),
            title: format!("the title of {change}"),
            pull_request,
            outcome,
            base: "main".to_string(),
        }
    }

    #[test]
    fn the_table_has_a_line_per_change_under_a_header() {
        let report = Report {
            rows: vec![
                row("qmzrnwlq", Some(12), Outcome::UpToDate),
                row("ttotkmqz", None, Outcome::WouldCreate { draft: true }),
            ],
            ..Default::default()
        };

        let table = report.table();
        let lines: Vec<&str> = table.lines().collect();

        assert_eq!(lines.len(), 3, "{table}");
        assert!(lines[0].contains("CHANGE") && lines[0].contains("RESULT"));
        assert!(lines[1].contains("#12") && lines[1].contains("up to date"));
        assert!(lines[2].contains("new") && lines[2].contains("would create, draft"));
    }

    #[test]
    fn a_long_title_is_cut_and_marked() {
        assert_eq!(truncate("short", 50), "short");
        assert_eq!(truncate("abcdef", 4), "abc…");
    }
}
