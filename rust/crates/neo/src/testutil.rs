//! Test doubles shared by the unit tests. Port of `internal/llm/llmtest`.

use std::sync::{Arc, Mutex, PoisonError};

use neo_base::{BoxFuture, Ctx};
use neo_llm::{ContentBlock, Error, Input, Provider, Request, Response};

/// Returns scripted responses in order and records every request.
pub(crate) struct FakeProvider {
    name: String,
    responses: Mutex<std::collections::VecDeque<Response>>,
    calls: Mutex<Vec<Request>>,
}

impl FakeProvider {
    pub(crate) fn new(responses: Vec<Response>) -> Arc<Self> {
        Self::named("fake", responses)
    }

    pub(crate) fn named(name: &str, responses: Vec<Response>) -> Arc<Self> {
        Arc::new(FakeProvider {
            name: name.to_string(),
            responses: Mutex::new(responses.into()),
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn calls(&self) -> Vec<Request> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Provider for FakeProvider {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn complete<'a>(
        &'a self,
        _ctx: &'a Ctx,
        req: Request,
    ) -> BoxFuture<'a, Result<Response, Error>> {
        Box::pin(async move {
            let call = {
                let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
                calls.push(req);
                calls.len()
            };
            self.responses
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front()
                .ok_or_else(|| Error::msg(format!("fake: no scripted response for call {call}")))
        })
    }
}

/// A single-text-block response that ends the turn.
pub(crate) fn text(s: &str) -> Response {
    Response {
        content: vec![ContentBlock::text(s)],
        stop_reason: "end_turn".to_string(),
        ..Default::default()
    }
}

/// A response with one tool_use block.
pub(crate) fn tool_use(id: &str, name: &str, input: Input) -> Response {
    Response {
        content: vec![ContentBlock::tool_use(id, name, input)],
        stop_reason: "tool_use".to_string(),
        ..Default::default()
    }
}

/// Build a tool input from a JSON object literal.
pub(crate) fn input(value: serde_json::Value) -> Input {
    match value {
        serde_json::Value::Object(map) => map,
        _ => Input::new(),
    }
}

/// Serialises tests that change process-wide state (HOME, cwd, env vars).
pub(crate) static ENV_LOCK: Mutex<()> = Mutex::new(());
