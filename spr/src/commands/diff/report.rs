/*
 * Copyright (c) Radical HQ Limited
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! What `jj spr diff` prints once a run is over: one row per change, with its
//! pull request's address, then what else the run did.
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
    /// Nothing to push. Whether the pull request's title and body were
    /// rewritten is the row's `message_updated`.
    UpToDate,
    /// Nothing to push, but the stack section in the body was rewritten.
    SectionUpdated,
    /// The branch was pushed; `rebased` where the change moved onto a newer
    /// master branch rather than only being amended, `retargeted` where the
    /// pull request's base changed, and `rebuilt` where the branch had to start
    /// again as one commit, losing the review rounds it carried.
    Updated {
        rebased: bool,
        retargeted: bool,
        rebuilt: bool,
    },
    Created {
        draft: bool,
    },
    /// The run asked GitHub for this change's pull request and was refused.
    Failed,
    /// Planned, but the run stopped before pushing anything.
    NotPushed,
    WouldUpdate,
    WouldUpdateSection,
    WouldCreate {
        draft: bool,
    },
}

impl Outcome {
    fn describe(self) -> String {
        let fixed = match self {
            Self::Updated {
                rebased,
                retargeted,
                rebuilt,
            } => {
                // Rebased and rebuilt both mean the branch's commits were
                // made again, which is all the report says of either.
                let how: Vec<&str> = [(retargeted, "retargeted"), (rebased || rebuilt, "rebuilt")]
                    .into_iter()
                    .filter_map(|(done, word)| done.then_some(word))
                    .collect();

                return if how.is_empty() {
                    "updated".to_string()
                } else {
                    how.join(", ")
                };
            }
            Self::UpToDate => "up to date",
            Self::SectionUpdated => "stack section updated",
            Self::Created { draft: false } => "created",
            Self::Created { draft: true } => "created, draft",
            Self::Failed => "failed",
            Self::NotPushed => "not pushed",
            Self::WouldUpdate => "would update",
            Self::WouldUpdateSection => "would update stack section",
            Self::WouldCreate { draft: false } => "would create",
            Self::WouldCreate { draft: true } => "would create, draft",
        };

        fixed.to_string()
    }
}

/// Marks a row whose pull request had its title or body rewritten by the run,
/// or would have, on a dry run.
const MESSAGE_UPDATED: &str = "📝";

/// Heads the rows of one GitHub stack.
const STACK: &str = "☰";

/// The narrowest the table is laid out for: a terminal narrower than this, or
/// output that is not a terminal, still gets a table this wide.
const NARROWEST: usize = 120;

/// One change's line in the table.
#[derive(Debug, Clone)]
pub struct Row {
    pub change: String,
    pub commit: String,
    pub title: String,
    pub pull_request: Option<u64>,
    /// The pull request's address, filled in once the run knows its number.
    pub url: Option<String>,
    pub outcome: Outcome,
    /// Whether the run rewrote (or, on a dry run, would rewrite) the pull
    /// request's title or body from the change's message.
    pub message_updated: bool,
}

/// The report a run prints when it is over.
#[derive(Debug, Default)]
pub struct Report {
    /// Top of the stack first.
    pub rows: Vec<Row>,
    /// What else is worth saying about the run: what failed, and what a dry
    /// run could not show.
    notes: Vec<(&'static str, String)>,
    /// The GitHub stacks the run's pull requests are in, each with its pull
    /// requests, which group the rows.
    stacks: Vec<(Vec<u64>, String)>,
}

impl Report {
    pub fn note(&mut self, icon: &'static str, text: impl Into<String>) {
        self.notes.push((icon, text.into()));
    }

    pub fn stack(&mut self, pull_requests: Vec<u64>, name: String) {
        self.stacks.push((pull_requests, name));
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
            let terminal = term.size_checked().map(|(_, columns)| usize::from(columns));
            let width = terminal.unwrap_or(0).max(NARROWEST);
            term.write_line(&self.table(width))?;
        }

        if !self.notes.is_empty() {
            term.write_line("")?;
            for (icon, text) in &self.notes {
                output(icon, text)?;
            }
        }

        Ok(())
    }

    /// The table, with the descriptions cut so that it is no wider than
    /// `width` where the other columns leave them room to be, and its rows
    /// grouped under the GitHub stack each is in.
    fn table(&self, width: usize) -> String {
        let table = self.fitted(width);
        if self.stacks.is_empty() {
            return table;
        }

        // A chain is a run of consecutive rows, so a heading goes wherever the
        // stack changes from one row to the next. The heading lines sit
        // outside the table proper, which keeps one set of column widths for
        // every group.
        let stack_of = |row: &Row| {
            self.stacks.iter().position(|(pull_requests, _)| {
                row.pull_request
                    .is_some_and(|number| pull_requests.contains(&number))
            })
        };
        let mut lines = table.lines();
        let mut out: Vec<String> = lines.next().into_iter().map(str::to_string).collect();
        let mut current = None;
        for (index, (row, line)) in self.rows.iter().zip(lines).enumerate() {
            let stack = stack_of(row);
            if index == 0 || stack != current {
                let name = stack.map_or("not in a GitHub stack", |stack| &self.stacks[stack].1);
                out.push(format!(" {STACK} {name}"));
                current = stack;
            }
            out.push(line.to_string());
        }

        out.join("\n")
    }

    fn fitted(&self, width: usize) -> String {
        let full = self.build(usize::MAX);
        let excess = full.total_width().saturating_sub(width);
        if excess == 0 {
            return full.to_string();
        }

        let longest = self
            .rows
            .iter()
            .map(|row| row.title.chars().count())
            .max()
            .unwrap_or(0);
        // Never cut below the header's own width: past that, the table is wider
        // than asked for rather than one with no descriptions left.
        let room = longest.saturating_sub(excess).max(DESCRIPTION.len());
        self.build(room).to_string()
    }

    fn build(&self, description_width: usize) -> tabled::Table {
        let mut builder = Builder::default();
        builder.push_record([
            "PULL REQUEST",
            "CHANGE",
            "COMMIT",
            "RESULT",
            "MSG",
            DESCRIPTION,
        ]);

        for row in &self.rows {
            builder.push_record([
                row.url.clone().unwrap_or_else(|| match row.outcome {
                    Outcome::WouldCreate { .. } => "new".to_string(),
                    _ => "-".to_string(),
                }),
                row.change.clone(),
                row.commit.clone(),
                row.outcome.describe(),
                if row.message_updated {
                    MESSAGE_UPDATED.to_string()
                } else {
                    String::new()
                },
                truncate(&row.title, description_width),
            ]);
        }

        let mut table = builder.build();
        table.with(Style::blank());
        table
    }
}

const DESCRIPTION: &str = "DESCRIPTION";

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
            commit: format!("c{change}"),
            title: format!("the title of {change}"),
            pull_request,
            url: pull_request.map(|number| format!("https://github.com/o/r/pull/{number}")),
            outcome,
            message_updated: false,
        }
    }

    #[test]
    fn the_table_has_a_line_per_change_under_a_header() {
        let mut updated = row("qmzrnwlq", Some(12), Outcome::UpToDate);
        updated.message_updated = true;
        let report = Report {
            rows: vec![
                updated,
                row("ttotkmqz", None, Outcome::WouldCreate { draft: true }),
            ],
            ..Default::default()
        };

        let table = report.table(NARROWEST);
        let lines: Vec<&str> = table.lines().collect();

        assert_eq!(lines.len(), 3, "{table}");
        assert!(lines[0].contains("PULL REQUEST") && lines[0].contains("DESCRIPTION"));
        assert!(
            lines[1].contains("https://github.com/o/r/pull/12")
                && lines[1].contains("cqmzrnwlq")
                && lines[1].contains("up to date")
                && lines[1].contains(MESSAGE_UPDATED),
            "{table}"
        );
        assert!(lines[2].contains("new") && lines[2].contains("would create, draft"));
        assert!(!lines[2].contains(MESSAGE_UPDATED));
    }

    #[test]
    fn descriptions_are_cut_to_fit_the_width_and_no_further() {
        let mut long = row("qmzrnwlq", Some(12), Outcome::UpToDate);
        long.title = "x".repeat(400);
        let report = Report {
            rows: vec![long],
            ..Default::default()
        };

        for width in [NARROWEST, 200] {
            let table = report.table(width);
            let widest = table.lines().map(|line| line.chars().count()).max();
            assert_eq!(widest, Some(width), "{table}");
            assert!(table.contains('…'));
        }

        let short = Report {
            rows: vec![row("qmzrnwlq", Some(12), Outcome::UpToDate)],
            ..Default::default()
        };
        assert!(!short.table(NARROWEST).contains('…'));
    }

    #[test]
    fn rows_are_grouped_under_the_stack_each_is_in() {
        let mut report = Report {
            rows: vec![
                row("aaaaaaaa", Some(1), Outcome::UpToDate),
                row("bbbbbbbb", Some(2), Outcome::UpToDate),
                row("cccccccc", None, Outcome::Failed),
                row("dddddddd", Some(4), Outcome::UpToDate),
            ],
            ..Default::default()
        };
        report.stack(vec![1, 2], "https://github.com/o/r/stack/30".to_string());
        report.stack(vec![4], "https://github.com/o/r/stack/31 (new)".to_string());

        let table = report.table(NARROWEST);
        let lines: Vec<&str> = table.lines().map(str::trim).collect();

        assert_eq!(lines.len(), 8, "{table}");
        assert!(lines[0].starts_with("PULL REQUEST"));
        assert_eq!(lines[1], "☰ https://github.com/o/r/stack/30");
        assert!(lines[2].contains("aaaaaaaa") && lines[3].contains("bbbbbbbb"));
        assert_eq!(lines[4], "☰ not in a GitHub stack");
        assert!(lines[5].contains("cccccccc"));
        assert_eq!(lines[6], "☰ https://github.com/o/r/stack/31 (new)");
        assert!(lines[7].contains("dddddddd"));
    }

    #[test]
    fn a_change_is_updated_in_as_many_ways_as_happened() {
        let updated = |rebased, retargeted, rebuilt| {
            Outcome::Updated {
                rebased,
                retargeted,
                rebuilt,
            }
            .describe()
        };

        assert_eq!(updated(false, false, false), "updated");
        assert_eq!(updated(true, false, false), "rebuilt");
        assert_eq!(updated(true, false, true), "rebuilt");
        assert_eq!(updated(false, true, false), "retargeted");
        assert_eq!(updated(true, true, false), "retargeted, rebuilt");
    }

    #[test]
    fn a_long_title_is_cut_and_marked() {
        assert_eq!(truncate("short", 50), "short");
        assert_eq!(truncate("abcdef", 4), "abc…");
    }
}
