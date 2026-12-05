//! `neo run`: one headless prompt. Port of `runHeadless` in `cmd/neo/main.go`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use neo_base::Ctx;
use neo_llm::Provider;
use neo_support::config::Config;
use neo_support::{gojson, workspace};
use serde::Serialize;

use super::args::{parse_headless_args, HeadlessOptions};
use super::io::Streams;
use super::prompt::{chat_system, getwd, new_registry};
use super::provider::checked_provider;
use super::{load_config, load_profile};
use crate::agent::{self, Agent, Event};
use crate::compact::Summarizer;

const USAGE: &str = "usage: neo run [--json] [--timeout 10m] <prompt> [-]";

/// The JSON summary printed by `neo run --json`. Field order is part of the
/// output format.
#[derive(Debug, Default, Serialize)]
pub(crate) struct HeadlessResult {
    pub(crate) ok: bool,
    pub(crate) elapsed_ms: u64,
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) tool_calls: u64,
    pub(crate) tool_errors: u64,
    #[serde(rename = "final", skip_serializing_if = "String::is_empty")]
    pub(crate) final_text: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) error: String,
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub(crate) async fn run_headless(
    ctx: &Ctx,
    args: &[String],
    agent_name: &str,
    streams: Streams,
) -> i32 {
    let Streams { stdin, out, err } = streams;
    let streams = Streams {
        stdin: super::io::Stdin::Unavailable,
        out,
        err,
    };
    let (options, prompt) = match parse_headless_args(args, stdin) {
        Ok(parsed) => parsed,
        Err(message) => {
            streams.err.line(message);
            streams.err.line(USAGE);
            return 2;
        }
    };
    let ctx = match options.timeout {
        Some(timeout) => ctx.with_timeout(timeout),
        None => ctx.clone(),
    };
    let started = Instant::now();
    let Some(cfg) = load_config(&streams.err) else {
        return 1;
    };
    let provider = match checked_provider(&ctx, &cfg, &cfg.provider).await {
        Ok(provider) => provider,
        Err(error) => {
            let result = HeadlessResult {
                elapsed_ms: elapsed_ms(started),
                provider: cfg.provider.clone(),
                model: cfg.model.clone(),
                error,
                ..Default::default()
            };
            finish(options, &result, &streams);
            return 1;
        }
    };
    let cwd = getwd();
    let cwd_path = cwd.clone().unwrap_or_default();
    let root = match &cwd {
        Some(cwd) => workspace::root(cwd),
        None => PathBuf::new(),
    };
    let Some(profile) = load_profile(&cwd_path, agent_name, &streams.err) else {
        return 1;
    };
    // Skills are not advertised in headless runs: /name and $name invocation
    // are interactive, so the catalog would only spend prompt tokens.
    let registry = new_registry(&cwd_path, &root, Vec::new());
    let (system, system_blocks) = chat_system(
        &cfg,
        cwd.as_deref(),
        &[],
        &profile,
        Some(&registry),
        &streams.err,
    );

    let tool_calls = Arc::new(AtomicU64::new(0));
    let tool_errors = Arc::new(AtomicU64::new(0));
    let (calls, errors) = (tool_calls.clone(), tool_errors.clone());
    let mut config = agent::Config::new(provider.clone(), cfg.model.clone());
    config.system = system;
    config.system_blocks = system_blocks;
    config.tools = registry;
    config.compactor = Some(Arc::new(chat_compactor(provider.clone(), &cfg.model, &cfg)));
    config.on_event = Some(Arc::new(move |event| match event {
        Event::ToolCall(_) => {
            calls.fetch_add(1, Ordering::Relaxed);
        }
        Event::ToolResult { is_error: true, .. } => {
            errors.fetch_add(1, Ordering::Relaxed);
        }
        Event::ToolResult {
            is_error: false, ..
        }
        | Event::AssistantText(_)
        | Event::AssistantCommentary(_)
        | Event::ParallelStart { .. }
        | Event::SteeringApplied(_)
        | Event::Done
        | Event::Error(_)
        | Event::MaxTurnsReached { .. } => {}
    }));
    let agent = Agent::new(config);

    let outcome = agent.send(&ctx, &prompt).await;
    let (final_text, error) = match outcome {
        Ok(text) => (text, String::new()),
        Err(failure) => (failure.text, failure.error.to_string()),
    };
    let ok = error.is_empty();
    let result = HeadlessResult {
        ok,
        elapsed_ms: elapsed_ms(started),
        provider: provider.name(),
        model: cfg.model.clone(),
        tool_calls: tool_calls.load(Ordering::Relaxed),
        tool_errors: tool_errors.load(Ordering::Relaxed),
        final_text,
        error,
    };
    finish(options, &result, &streams);
    i32::from(!ok)
}

fn finish(options: HeadlessOptions, result: &HeadlessResult, streams: &Streams) {
    if options.json {
        match gojson::to_vec_indent(result) {
            Ok(bytes) => streams.out.line(String::from_utf8_lossy(&bytes)),
            Err(err) => streams.err.line(format!("encode result: {err}")),
        }
        return;
    }
    if !result.final_text.is_empty() {
        streams.out.line(&result.final_text);
    }
    if !result.error.is_empty() {
        streams.err.line(&result.error);
    }
}

/// The compactor every chat-style agent uses: summarise once the transcript
/// reaches 70% of the configured (or default) context window.
pub(crate) fn chat_compactor(provider: Arc<dyn Provider>, model: &str, cfg: &Config) -> Summarizer {
    Summarizer::for_context_window(provider, model, cfg.compaction.context_window_tokens)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::prompt::tests::config;
    use crate::testutil::FakeProvider;

    // Go: TestHeadlessResultOmitsPermissionField
    #[test]
    fn result_json_shape() {
        let ok = HeadlessResult {
            ok: true,
            elapsed_ms: 12,
            provider: "anthropic".into(),
            model: "m".into(),
            tool_calls: 2,
            tool_errors: 1,
            final_text: "a <b> & c".into(),
            error: String::new(),
        };
        let text = String::from_utf8(gojson::to_vec_indent(&ok).unwrap()).unwrap();
        assert_eq!(
            text,
            "{\n  \"ok\": true,\n  \"elapsed_ms\": 12,\n  \"provider\": \"anthropic\",\n  \"model\": \"m\",\n  \"tool_calls\": 2,\n  \"tool_errors\": 1,\n  \"final\": \"a \\u003cb\\u003e \\u0026 c\"\n}"
        );
        assert!(!text.contains("permission"));
        let failed = HeadlessResult {
            error: "boom".into(),
            ..Default::default()
        };
        let text = String::from_utf8(gojson::to_vec_indent(&failed).unwrap()).unwrap();
        assert!(text.ends_with("\"tool_errors\": 0,\n  \"error\": \"boom\"\n}"));
        assert!(!text.contains("final"));
    }

    // Go: TestChatCompactorUsesContextWindowOverride
    #[test]
    fn chat_compactor_uses_context_window_override() {
        let cfg = config("compaction:\n  context_window_tokens: 1000000\n");
        let compactor = chat_compactor(FakeProvider::new(vec![]), "m", &cfg);
        assert_eq!(compactor.trigger_tokens, 700_000);
        let default = chat_compactor(FakeProvider::new(vec![]), "m", &config(""));
        assert_eq!(default.trigger_tokens, 0);
    }
}
