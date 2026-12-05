//! `neo sessions` and `neo sessions search`. Port of `cmd/neo/sessions.go`.

use neo_base::Ctx;
use neo_support::paths;
use neo_support::session::{Metadata, SearchResult, Store};

use super::io::{Output, Streams};
use super::tabwriter;

pub(crate) fn run_sessions(ctx: &Ctx, args: &[String], streams: &Streams) -> i32 {
    let Some(command) = args.first() else {
        return list_sessions(streams);
    };
    if command == "search" {
        if args.len() < 2 {
            streams.err.line("usage: neo sessions search <query>");
            return 2;
        }
        return search_sessions(ctx, &args[1..].join(" "), streams);
    }
    streams
        .err
        .line(format!("unknown sessions command: {command}"));
    streams.err.line("usage: neo sessions [search <query>]");
    2
}

fn list_sessions(streams: &Streams) -> i32 {
    let Some(store) = load_session_store(&streams.err) else {
        return 1;
    };
    let items = match store.list() {
        Ok(items) => items,
        Err(err) => {
            streams.err.line(format!("list sessions: {err}"));
            return 1;
        }
    };
    if items.is_empty() {
        streams.out.line("no saved sessions");
        return 0;
    }
    let mut table = String::from("ID\tUPDATED\tMODEL\tCWD\tTITLE\n");
    for meta in &items {
        table.push_str(&format!("{}\n", row(meta)));
    }
    streams.out.write(&tabwriter::format(&table));
    0
}

fn search_sessions(ctx: &Ctx, query: &str, streams: &Streams) -> i32 {
    let Some(store) = load_session_store(&streams.err) else {
        return 1;
    };
    let outcome = match store.search(ctx, query) {
        Ok(outcome) => outcome,
        Err(err) => {
            streams.err.line(format!("search sessions: {err}"));
            return 1;
        }
    };
    for warning in &outcome.warnings {
        streams.err.line(format!(
            "warning: skipped session {}: {}",
            warning.id, warning.err
        ));
    }
    if outcome.results.is_empty() {
        streams.out.line("no matching sessions");
        return 0;
    }
    streams.out.write(&search_table(&outcome.results));
    0
}

pub(crate) fn search_table(results: &[SearchResult]) -> String {
    let mut table = String::from("ID\tUPDATED\tMODEL\tCWD\tTITLE\tMATCH\n");
    for result in results {
        table.push_str(&format!("{}\t{}\n", row(&result.metadata), result.excerpt));
    }
    tabwriter::format(&table)
}

/// The five columns shared by both tables.
fn row(meta: &Metadata) -> String {
    let title = if meta.title.is_empty() {
        "(untitled)"
    } else {
        &meta.title
    };
    format!(
        "{}\t{}\t{}\t{}\t{}",
        meta.id,
        meta.updated_at.format_local("%Y-%m-%d %H:%M"),
        meta.model,
        short_path(&meta.cwd),
        title
    )
}

pub(crate) fn load_session_store(err_out: &Output) -> Option<Store> {
    match Store::default_store() {
        Ok(store) => Some(store),
        Err(err) => {
            err_out.line(format!("sessions: {err}"));
            None
        }
    }
}

/// Abbreviate the home directory to `~`; an empty path is `-`.
pub(crate) fn short_path(path: &str) -> String {
    if path.is_empty() {
        return "-".to_string();
    }
    if let Some(home) = paths::home_dir() {
        let home = home.to_string_lossy();
        if !home.is_empty() {
            if let Some(rest) = path.strip_prefix(home.as_ref()) {
                if rest.is_empty() || rest.starts_with('/') {
                    return format!("~{rest}");
                }
            }
        }
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::ENV_LOCK;
    use neo_support::Timestamp;

    // Go: TestPrintSessionSearchResultsIncludesMetadataAndExcerpt
    #[test]
    fn search_results_include_metadata_and_excerpt() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("TZ", "UTC");
        std::env::set_var("HOME", "/home/someone");
        let table = search_table(&[
            SearchResult {
                metadata: Metadata {
                    id: "sess_1".into(),
                    updated_at: Timestamp::parse("2026-07-05T12:00:00Z").unwrap(),
                    model: "test-model".into(),
                    cwd: "/repo".into(),
                    title: "Bug fix".into(),
                    ..Default::default()
                },
                excerpt: "fixed the token bug".into(),
            },
            SearchResult {
                metadata: Metadata {
                    id: "sess_22".into(),
                    updated_at: Timestamp::parse("2026-07-05T12:01:00Z").unwrap(),
                    cwd: "/home/someone/work".into(),
                    ..Default::default()
                },
                excerpt: "x".into(),
            },
        ]);
        assert_eq!(
            table,
            "ID       UPDATED           MODEL       CWD     TITLE       MATCH\n\
             sess_1   2026-07-05 12:00  test-model  /repo   Bug fix     fixed the token bug\n\
             sess_22  2026-07-05 12:01              ~/work  (untitled)  x\n"
        );
    }

    #[test]
    fn short_path_abbreviates_only_whole_home_prefixes() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("HOME", "/home/u");
        assert_eq!(short_path(""), "-");
        assert_eq!(short_path("/home/u"), "~");
        assert_eq!(short_path("/home/u/x"), "~/x");
        assert_eq!(short_path("/home/user2"), "/home/user2");
        assert_eq!(short_path("/etc"), "/etc");
    }
}
