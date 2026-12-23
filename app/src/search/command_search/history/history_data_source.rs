use std::sync::Arc;

use chrono::Local;
use futures_lite::future::yield_now;
use ordered_float::OrderedFloat;
use warp_core::SessionId;
use warp_features::FeatureFlag;
use warp_search_core::data_source::{Query, QueryResult};
use warp_search_core::mixer::DataSourceRunErrorWrapper;
use warpui::{AppContext, SingletonEntity};
use warpui_core::r#async::BoxFuture;

use super::HistorySearchItem;
use super::rank::{self, RankInputs};
use crate::search::async_snapshot_data_source::AsyncSnapshotDataSource;
use crate::search::command_search::searcher::CommandSearchItemAction;
use crate::settings::AISettings;
use crate::terminal;
use crate::terminal::HistoryEntry;

const CHUNK_SIZE: usize = 512;

/// `fuzzy_match`'s `element_limit` bounds the O(pattern_len * text_len) score matrix
/// `fuzzy-matcher` builds, but it still copies the whole choice string into a `Vec<char>`
/// before applying that bound, so a single pathologically long history entry (e.g. a huge
/// pasted blob or heredoc) still costs memory proportional to its length on every keystroke of
/// every search. Matches past this many characters wouldn't be useful in a single-line search
/// result row anyway, so cap the text considered for matching well above any realistic command.
const MAX_FUZZY_MATCH_CHARS: usize = 100_000;

/// Returns the longest char-aligned prefix of `text` with at most `max_chars` characters, so
/// that indices matched within it remain valid indices into the untruncated `text`.
fn truncate_for_fuzzy_match(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &text[..byte_idx],
        None => text,
    }
}

pub(crate) struct HistorySnapshot {
    commands: Arc<[Arc<HistoryEntry>]>,
    query_text: String,
    current_session_id: SessionId,
}

/// Creates an async data source for shell history commands.
#[cfg(test)]
pub fn history_data_source(
    commands: Vec<HistoryEntry>,
) -> AsyncSnapshotDataSource<HistorySnapshot, CommandSearchItemAction> {
    let commands: Arc<[Arc<HistoryEntry>]> = commands.into_iter().map(Arc::new).collect();
    AsyncSnapshotDataSource::new(
        move |query: &Query, _app: &AppContext| HistorySnapshot {
            commands: commands.clone(),
            query_text: query.text.clone(),
            current_session_id: SessionId::from(0),
        },
        fuzzy_match_history,
    )
}

pub(crate) fn history_data_source_for_session(
    session_id: SessionId,
) -> AsyncSnapshotDataSource<HistorySnapshot, CommandSearchItemAction> {
    AsyncSnapshotDataSource::new(
        move |query: &Query, app: &AppContext| {
            let include_agent_commands = *AISettings::as_ref(app).include_agent_commands_in_history;
            let commands: Arc<[Arc<HistoryEntry>]> = terminal::History::as_ref(app)
                .commands_shared(session_id)
                .unwrap_or_default()
                .into_iter()
                .filter(|entry| include_agent_commands || !entry.is_agent_executed)
                .collect();
            HistorySnapshot {
                commands,
                query_text: query.text.clone(),
                current_session_id: session_id,
            }
        },
        fuzzy_match_history,
    )
}

pub(crate) fn fuzzy_match_history(
    snapshot: HistorySnapshot,
) -> BoxFuture<'static, Result<Vec<QueryResult<CommandSearchItemAction>>, DataSourceRunErrorWrapper>>
{
    if !FeatureFlag::HistorySearchRankingV2.is_enabled() {
        return fuzzy_match_history_legacy(snapshot);
    }

    Box::pin(async move {
        let mut results = Vec::new();
        let now = Local::now();
        let is_blank_query = snapshot.query_text.trim().is_empty();
        let tokens = rank::tokenize_query(&snapshot.query_text);

        for chunk in snapshot.commands.chunks(CHUNK_SIZE) {
            for entry in chunk {
                let Some((match_result, match_quality)) =
                    rank::match_history_command(entry.command.as_str(), &tokens)
                else {
                    continue;
                };

                let Some(score) = rank::rank(RankInputs {
                    entry: entry.as_ref(),
                    match_quality,
                    now,
                    current_session_id: snapshot.current_session_id,
                    is_blank_query,
                }) else {
                    continue;
                };

                results.push(
                    HistorySearchItem {
                        entry: entry.clone(),
                        match_result,
                        score,
                    }
                    .into(),
                );
            }
            yield_now().await;
        }

        Ok(results)
    })
}

fn fuzzy_match_history_legacy(
    snapshot: HistorySnapshot,
) -> BoxFuture<'static, Result<Vec<QueryResult<CommandSearchItemAction>>, DataSourceRunErrorWrapper>>
{
    Box::pin(async move {
        let mut results = Vec::new();

        for chunk in snapshot.commands.chunks(CHUNK_SIZE) {
            for entry in chunk {
                let Some(match_result) = fuzzy_match::match_indices_case_insensitive(
                    truncate_for_fuzzy_match(entry.command.as_str(), MAX_FUZZY_MATCH_CHARS),
                    snapshot.query_text.as_str(),
                ) else {
                    continue;
                };
                let score = OrderedFloat(match_result.score as f64);

                results.push(
                    HistorySearchItem {
                        entry: entry.clone(),
                        match_result,
                        score,
                    }
                    .into(),
                );
            }
            yield_now().await;
        }

        Ok(results)
    })
}

#[cfg(test)]
#[path = "history_data_source_tests.rs"]
mod tests;
